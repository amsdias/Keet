use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::SeekErrorKind;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::common::Limit;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use rubato::{Async, FixedAsync, Indexing, SincInterpolationType, SincInterpolationParameters, WindowFunction, Resampler};
use audioadapter_buffers::direct::{InterleavedSlice, SequentialSliceOfVecs};

use rtrb::Producer;

use crate::state::{Pick, PlayerState, TrackDetails};
use crate::state::RgMode;

/// Append `input` (interleaved, `channels`-channel) to `out` as interleaved
/// stereo. The ring buffer, DSP chain, and audio callback all assume stereo;
/// every decoded layout must pass through here. Mono is duplicated to L/R,
/// quad and SMPTE-ordered surround layouts are downmixed (center and surrounds
/// at -3 dB, LFE dropped).
pub(crate) fn interleaved_to_stereo(input: &[f32], channels: usize, out: &mut Vec<f32>) {
    const G: f32 = std::f32::consts::FRAC_1_SQRT_2; // -3 dB
    match channels {
        0 => {}
        2 => out.extend_from_slice(input),
        1 => {
            out.reserve(input.len() * 2);
            for &s in input {
                out.push(s);
                out.push(s);
            }
        }
        4 => {
            // Quad: FL FR BL BR — rears fold into their own sides.
            out.reserve(input.len() / 2);
            for frame in input.as_chunks::<4>().0 {
                out.push(frame[0] + G * frame[2]);
                out.push(frame[1] + G * frame[3]);
            }
        }
        n => {
            // SMPTE order: FL FR FC [LFE] BL BR [SL SR]. Center feeds both
            // sides; LFE (index 3, present from 6ch up) is dropped; remaining
            // surrounds alternate left/right, which matches BL/BR (and SL/SR)
            // pair ordering.
            out.reserve(input.len() / n * 2);
            for frame in input.chunks_exact(n) {
                let mut l = frame[0] + G * frame[2];
                let mut r = frame[1] + G * frame[2];
                let rest = if n >= 6 { &frame[4..] } else { &frame[3..] };
                for (i, &s) in rest.iter().enumerate() {
                    if i % 2 == 0 { l += G * s; } else { r += G * s; }
                }
                out.push(l);
                out.push(r);
            }
        }
    }
}

/// Most channels a declared layout is folded by position; wider ones (and any
/// layout without positions) use the count-based fold.
const MAX_POSITIONED_CHANNELS: usize = 32;

/// Append `input` (interleaved) to `out` as interleaved stereo, using the
/// buffer's declared speaker positions when it has them. The count-based fold
/// (`interleaved_to_stereo`) has to guess a layout from the channel count, and
/// guessed wrong for 2.1 (its LFE taken for a centre and mixed into both
/// sides) and 6.1 (rear centre and side surrounds alternated left/right). Mono
/// and stereo always take the direct paths, which leave samples untouched.
fn downmix_to_stereo(input: &[f32], channels: &symphonia::core::audio::Channels, out: &mut Vec<f32>) {
    use symphonia::core::audio::Channels;
    let count = channels.count();
    let mask = match channels {
        Channels::Positioned(mask) if count > 2 && count <= MAX_POSITIONED_CHANNELS => *mask,
        _ => return interleaved_to_stereo(input, count.max(1), out),
    };
    let mut weights = [(0.0f32, 0.0f32); MAX_POSITIONED_CHANNELS];
    let mut n = 0;
    for bit in 0..64 {
        if mask.bits() & (1u64 << bit) != 0 {
            weights[n] = position_weights(bit);
            n += 1;
        }
    }
    out.reserve(input.len() / n * 2);
    for frame in input.chunks_exact(n) {
        let (mut l, mut r) = (0.0, 0.0);
        for (&s, &(wl, wr)) in frame.iter().zip(&weights[..n]) {
            l += wl * s;
            r += wr * s;
        }
        out.push(l);
        out.push(r);
    }
}

/// (left, right) weight of the speaker at `bit` of symphonia's `Position`
/// mask (WAVEFORMATEXTENSIBLE order for the first 18): front left/right at
/// unity, everything else that has a side at -3 dB on that side, centred
/// speakers at -3 dB on both, LFE dropped (as in the count-based fold).
fn position_weights(bit: u32) -> (f32, f32) {
    const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match bit {
        0 => (1.0, 0.0),                       // front left
        1 => (0.0, 1.0),                       // front right
        3 | 18 => (0.0, 0.0),                  // LFE 1, LFE 2
        4 | 6 | 9 | 12 | 15 | 19 | 22 | 24 => (G, 0.0), // rear/left-of-centre/side/top/bottom/wide left
        5 | 7 | 10 | 14 | 17 | 20 | 23 | 25 => (0.0, G), // their right-hand counterparts
        _ => (G, G),                           // centre, rear/top/bottom centre, unknown
    }
}

fn deinterleave_into(samples: &[f32], ch: usize, out: &mut Vec<Vec<f32>>) {
    out.resize_with(ch, Vec::new);
    for plane in out.iter_mut() { plane.clear(); }
    for (i, &s) in samples.iter().enumerate() {
        out[i % ch].push(s);
    }
}

/// Append `input` (interleaved, as `channels` says) to `out` as frames of a
/// ring laid out as `layout`: as they are when their number fits, else folded
/// to stereo on its front pair (the stereo link of a 5.1 stream, a server's
/// listing that was wrong).
fn fit_to_layout(input: &[f32], channels: &symphonia::core::audio::Channels, layout: &[crate::channels::Pos], out: &mut Vec<f32>) {
    use crate::channels::Pos;
    if channels.count() == layout.len() {
        return out.extend_from_slice(input);
    }
    let mut stereo = Vec::new();
    downmix_to_stereo(input, channels, &mut stereo);
    let at = |pos: Pos| layout.iter().position(|&p| p == pos).unwrap_or(0);
    let (l, r) = (at(Pos::FL), at(Pos::FR));
    for frame in stereo.as_chunks::<2>().0 {
        let start = out.len();
        out.resize(start + layout.len(), 0.0);
        out[start + l] = frame[0];
        out[start + r] = frame[1];
    }
}

/// Where playback is within a chained stream (concatenated Ogg files,
/// internet-radio rips): each link's packets are timed from its own start, and
/// the container reports only the first link's length.
#[derive(Default)]
struct Links {
    /// Where the current link starts in the file.
    start_secs: f64,
    /// The current link (0 = first).
    index: usize,
    /// The furthest link whose length is already in `total_samples`.
    counted: usize,
    /// The end of the furthest packet read in the current link (link time):
    /// its length where the container gives none (a damaged last page).
    end_secs: f64,
}

impl Links {
    /// Note a packet of the current link as read.
    fn read(&mut self, packet: &symphonia::core::packet::Packet, track: &symphonia::core::formats::Track) {
        if let Some(t) = track.time_base.and_then(|tb| tb.calc_time(packet.pts.saturating_add(packet.dur))) {
            self.end_secs = self.end_secs.max(t.as_secs_f64());
        }
    }

    /// The current link's length: the container's, else as far as it was read.
    fn len_secs(&self, track: &symphonia::core::formats::Track, sample_rate: u32) -> f64 {
        track.num_frames.map_or(self.end_secs, |n| n as f64 / sample_rate as f64)
    }
}

/// Move onto the next link of a chained stream (the demuxer returned
/// ResetRequired): re-select the audio track and rebuild the decoder. The
/// track grows by each link the first time it is reached, so the progress bar
/// and seek range cover the whole file. False when the link cannot continue
/// the track (no audio, a different sample rate — that would need a new
/// resampler — or no decoder).
fn enter_next_link(
    format: &mut dyn symphonia::core::formats::FormatReader,
    track: &mut symphonia::core::formats::Track,
    decoder: &mut Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    links: &mut Links,
    sample_rate: u32,
    state: &PlayerState,
) -> bool {
    let Some(next) = format.default_track(TrackType::Audio).cloned() else { return false };
    let Some(params) = next.codec_params.as_ref().and_then(|c| c.audio()).cloned() else { return false };
    if params.sample_rate.unwrap_or(sample_rate) != sample_rate {
        return false;
    }
    let Ok(d) = crate::codecs::codecs().make_audio_decoder(&params, &AudioDecoderOptions::default()) else {
        return false;
    };
    let len_secs = links.len_secs(track, sample_rate);
    links.start_secs += len_secs;
    links.index += 1;
    if links.index > links.counted {
        links.counted = links.index;
        // A link with no length was left out of the total when it began:
        // counted now, as far as it was read.
        if track.num_frames.is_none() {
            state.grow_track_total((len_secs * sample_rate as f64) as u64);
        }
        if let Some(n) = next.num_frames {
            state.grow_track_total(n);
        }
    }
    links.end_secs = 0.0;
    *decoder = d;
    *track = next;
    true
}

/// The reader, track and decoder of a file's FIRST link, for a seek back
/// past the link playing. None if the file no longer opens as before.
#[allow(clippy::type_complexity)]
fn open_first_link(
    path: &crate::track::Track,
    state: &Arc<PlayerState>,
    sample_rate: u32,
) -> Option<(
    Box<dyn symphonia::core::formats::FormatReader>,
    symphonia::core::formats::Track,
    Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
)> {
    let (source, hint) = crate::track::open_track(path, unstick(state), Arc::clone(&state.net_waiting)).ok()?;
    let mss = MediaSourceStream::new(source, Default::default());
    let meta_opts = MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0));
    let format = crate::codecs::probe().probe(&hint, mss, FormatOptions::default(), meta_opts).ok()?;
    let track = format.default_track(TrackType::Audio)?.clone();
    let params = track.codec_params.as_ref()?.audio()?.clone();
    if params.sample_rate.unwrap_or(sample_rate) != sample_rate {
        return None;
    }
    let decoder = crate::codecs::codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .ok()?;
    Some((format, track, decoder))
}

/// A track that cannot be opened or decoded is skipped. Only when nothing is
/// playing yet (the producer's first track) does that change what is on
/// screen now. Otherwise the previous track still has up to a ring's depth
/// (~4 s) to play, and signalling here moved the title, clock and lyrics on
/// that early; the next playable track's own transition — which waits for the
/// ring to drain — signals instead, and shows the stored skip error with it.
///
/// The failed file is marked unplayable (`PlayerState::mark_unplayable`)
/// before the producer asks what follows it: main's answer depends on it.
fn signal_unplayable(state: &PlayerState, first_iteration: bool, next: &Pick) {
    if first_iteration {
        state.signal_next_track(next);
    }
}

/// Where the producer gets its next track. The playlist is the UI thread's,
/// edited under the producer's feet, so the producer keeps no copy of it: at
/// every track boundary it ASKS (`MainLineup`). A copy goes stale with every
/// edit, and then every handler has to notice and correct for it — the
/// design behind most of the queue and playlist bugs this replaced. Tests
/// answer from a fixed list.
pub(crate) trait Lineup {
    /// The track after `after`, or None where the list ends (the repeat-all
    /// wrap and the end of playback are main's). None also when the producer
    /// must unwind (`producer_should_unstick`); callers check that.
    fn next_after(&mut self, state: &PlayerState, after: &Pick) -> Option<Pick>;
    /// The playlist's edit generation now. A pick made at another one may
    /// name a track the user has since moved, removed or queued past.
    fn generation(&self, state: &PlayerState) -> u64;
}

/// The production lineup: asks the UI thread, which answers from the live
/// playlist in `poll_input` (`ui::serve_producer`) — every main-thread wait
/// polls input, so an answer takes at most one UI frame, against the ~4 s
/// the producer runs ahead of playback. The cost of the design: playback now
/// depends on the UI thread answering. A UI stall longer than the ring's
/// lead (~4 s at a track's end, ~0.5 s for the question asked again after an
/// edit) would be heard as a gap. Nothing on the main thread blocks that
/// long; keep it that way (disk and network work stays on workers).
pub(crate) struct MainLineup;

impl Lineup for MainLineup {
    fn next_after(&mut self, state: &PlayerState, after: &Pick) -> Option<Pick> {
        state.ask_next(after.clone());
        loop {
            if let Some(answer) = state.take_next_answer() {
                return answer;
            }
            if producer_should_unstick(state) {
                state.cancel_next_question();
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn generation(&self, state: &PlayerState) -> u64 {
        state.playlist_gen.load(Ordering::Acquire)
    }
}

/// The rate an exclusive-mode stream must be rebuilt at for `path`, or None
/// when the current one serves (shared mode, or the device cannot follow —
/// then a rebuild would land on the same rate and only cost a gap).
///
/// Also when the track needs another MODE at the same rate (DoP after PCM
/// at 176.4 kHz, or the reverse): the output frames DoP, so a PCM track on
/// a DoP stream would play as noise, and the reverse would lose the DSD.
///
/// And when its WIDTH differs (a discrete 5.1 track after a stereo one, or
/// the reverse) — in shared mode too: the ring carries one width.
fn rate_change_for(
    state: &PlayerState,
    path: &crate::track::Track,
    output_rate: u32,
) -> Option<(u32, crate::dsd::PlayMode, Vec<crate::channels::Pos>)> {
    let (next_rate, mode, layout) = crate::audio::track_playback(state, path)?;
    let exclusive = state.exclusive.load(Ordering::Relaxed);
    let rate_or_mode = exclusive
        && (state.target_rate(next_rate, mode, output_rate) != output_rate || mode != state.stream_mode());
    (rate_or_mode || layout != state.ring_layout()).then_some((next_rate, mode, layout))
}

/// True when the producer must stop waiting and unwind: main sets one of these
/// signals and then JOINS the producer thread (quit/shutdown, skip-prev or
/// jump respawn, stream-error recovery). Every producer wait loop must check
/// this — a loop that waits only on ring space deadlocks the join when the
/// audio callback is dead and the ring never drains (frozen UI, raw mode eats
/// Ctrl+C). Add new join-preceding signals HERE, not at individual wait sites.
/// A reader's cancel: a read waiting on a server gives up when the producer
/// is wanted elsewhere (`producer_should_unstick`) or the user skips on (`↑`,
/// taken where the read gave up: `cancelled_by_user`).
fn unstick(state: &Arc<PlayerState>) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let state = Arc::clone(state);
    Arc::new(move || producer_should_unstick(&state) || state.skip_next.load(Ordering::Relaxed))
}

/// Lets a seek end a read that waits on the server: it is asked for
/// somewhere else then, and the clock follows every press at once.
#[derive(Default)]
struct SeekBreak {
    /// The producer is in the packet loop, whose top takes a seek. A track
    /// still opening goes on: the seek can be meant for the one heard.
    on: AtomicBool,
    /// A read was ended so. Remembered, because `→` then `←` leave no seek to
    /// tell it from a server that went away.
    broke: AtomicBool,
}

impl SeekBreak {
    /// `unstick`, and this.
    fn cancel(self: &Arc<Self>, state: &Arc<PlayerState>) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let (this, state, unstick) = (Arc::clone(self), Arc::clone(state), unstick(state));
        Arc::new(move || {
            let seek = this.on.load(Ordering::Relaxed) && state.seek_request.load(Ordering::Relaxed) != 0;
            if seek {
                this.broke.store(true, Ordering::Relaxed);
            }
            seek || unstick()
        })
    }

    fn broke(&self) -> bool {
        self.broke.load(Ordering::Relaxed)
    }
}

/// A server track's source that remembers a read the network failed (or a
/// cancel ended): symphonia swallows one while it looks for the format, and
/// calls the file one it does not know.
struct NotedSource {
    source: Box<dyn symphonia::core::io::MediaSource>,
    failed: Arc<AtomicBool>,
}

impl NotedSource {
    fn note<T>(&self, result: std::io::Result<T>) -> std::io::Result<T> {
        if result.as_ref().is_err_and(crate::remote_reader::is_network_error) {
            self.failed.store(true, Ordering::Relaxed);
        }
        result
    }
}

impl std::io::Read for NotedSource {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let got = self.source.read(out);
        self.note(got)
    }
}

impl std::io::Seek for NotedSource {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let at = self.source.seek(to);
        self.note(at)
    }
}

impl symphonia::core::io::MediaSource for NotedSource {
    fn is_seekable(&self) -> bool {
        self.source.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.source.byte_len()
    }
}

/// Whether a network error is the user's doing (the reader was cancelled for
/// a quit, jump, skip back or `↑`), not the server going away.
fn cancelled_by_user(state: &PlayerState) -> bool {
    producer_should_unstick(state) || state.skip_next.load(Ordering::Relaxed)
}

pub(crate) fn producer_should_unstick(state: &PlayerState) -> bool {
    state.should_quit()
        || state.skip_prev.load(Ordering::Relaxed)
        || state.jump_to_track.load(Ordering::Relaxed) >= 0
}

/// Wait (bounded) until the audio callback has consumed a drain request set via
/// `reset_consumer_counter`. The producer must not push new samples while the
/// flag is pending: the callback drains *everything* in the ring when it sees
/// the flag, so samples pushed in between would be silently discarded —
/// clipping the start of post-seek/skip audio. Bounded so a dead stream
/// (device error) can't hang the producer; 250 ms is many callback periods.
pub(crate) fn await_consumer_drain(state: &PlayerState) {
    for _ in 0..50 {
        if !state.reset_consumer_counter.load(Ordering::Acquire) || producer_should_unstick(state) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Push the whole slice into the ring, waiting briefly when full.
/// `push_entire_slice` alone is all-or-nothing — on a full ring it pushes
/// NOTHING and the chunk would be silently dropped (the EOF flush runs without
/// the buffer-space throttle, so it can actually hit that).
///
/// Must also bail on the unstick signals (see `producer_should_unstick`) —
/// dropping the rest of the chunk is fine; the track is being abandoned anyway.
fn push_all(producer: &mut Producer<f32>, state: &PlayerState, mut data: &[f32]) {
    while !data.is_empty() && !producer_should_unstick(state) {
        let n = producer.slots().min(data.len());
        if n > 0 && producer.push_entire_slice(&data[..n]).is_ok() {
            data = &data[n..];
            continue;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Scratch buffers for `apply_chain_and_push`, cleared (capacity retained) on
/// each chunk so the steady-state producer path stays allocation-free.
struct ChainBufs {
    eq_buf: Vec<f32>,
    fx_buf: Vec<f32>,
    rg_buf: Vec<f32>,
    xfeed_buf: Vec<f32>,
    bal_buf: Vec<f32>,
    // Only touched while a crossfade tail is being mixed in; steady-state
    // playback reads the balance stage's output directly and skips this.
    final_buf: Vec<f32>,
}

impl ChainBufs {
    fn with_capacity(cap: usize) -> Self {
        Self {
            eq_buf: Vec::with_capacity(cap),
            fx_buf: Vec::with_capacity(cap),
            rg_buf: Vec::with_capacity(cap),
            xfeed_buf: Vec::with_capacity(cap),
            bal_buf: Vec::with_capacity(cap),
            final_buf: Vec::with_capacity(cap),
        }
    }
}

/// Packets after a track start or a seek whose decode errors are not
/// reported as damage (see `settling` in the packet loop).
const SETTLE_PACKETS: usize = 8;

/// Damaged packets in a row a track survives before it is ended: past this
/// the stream is unreadable from here on, not just a bad frame.
const MAX_BAD_PACKETS: usize = 64;

/// Whether a packet-read error is a damaged packet to skip (true) or the end
/// of what can be read (false): a malformed packet is skipped while fewer
/// than `MAX_BAD_PACKETS` have failed in a row; I/O errors and anything else
/// end the track.
fn skip_bad_packet(e: &symphonia::core::errors::Error, bad_in_a_row: usize) -> bool {
    matches!(e, symphonia::core::errors::Error::DecodeError(_)) && bad_in_a_row < MAX_BAD_PACKETS
}

/// The chunk's peak for the clip flag and the limiter. A non-finite sample
/// counts as infinitely loud: `f32::max` skips NaN, so a NaN chunk would
/// read as quiet, the limiter (which zeroes non-finite samples) would not
/// engage, and the NaN would reach the output.
pub(crate) fn chain_peak(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0f32, |m, &s| if s.is_finite() { m.max(s.abs()) } else { f32::INFINITY })
}

/// Clipping detection — flag for the UI when the DSP output (`peak`, before
/// the limiter) times volume would exceed 0 dBFS. That is the useful signal:
/// "the limiter is working, lower the EQ preamp". The audio callback still
/// clamps post-gain, since volume can change between this scan and consumption
/// (~ring-buffer-depth latency).
fn flag_clipping(state: &PlayerState, peak: f32) {
    if peak * state.volume.load(Ordering::Relaxed) as f32 / 100.0 > 1.0 {
        state.clipping.store(true, Ordering::Relaxed);
    }
}

/// `apply_chain_and_push` for a discrete multichannel ring.
fn push_wide(w: &mut crate::wide_dsp::WideDsp, frames: &mut [f32], rg_linear: f32, producer: &mut Producer<f32>, state: &PlayerState) {
    let peak = w.process(frames, rg_linear, state.balance_value());
    flag_clipping(state, peak);
    push_all(producer, state, frames);
}

/// The gain of the track before, `pos` samples into a crossfade of `len`.
fn fade_out(pos: usize, len: usize) -> f32 {
    ((1.0 - pos as f32 / len as f32) * std::f32::consts::FRAC_PI_2).sin()
}

/// Everything downstream of decode+resample for one stereo chunk:
/// EQ → effects → ReplayGain → crossfeed → balance → crossfade mix →
/// clipping flag → ring push (+ crossfade tail capture).
///
/// Both the packet loop AND the resampler EOF flush MUST route through here:
/// samples pushed around it skip the whole chain (an audible ReplayGain/EQ
/// step in the last ~20 ms of a resampled track) and miss the crossfade tail.
#[allow(clippy::too_many_arguments)] // producer-thread chain context; a struct adds no clarity
fn apply_chain_and_push(
    input: &[f32],
    producer: &mut Producer<f32>,
    state: &PlayerState,
    eq: &mut crate::eq::EqChain,
    effects: &mut crate::effects::EffectsChain,
    crossfeed: &mut crate::crossfeed::CrossfeedFilter,
    rg_linear: f32,
    xfade_in: Option<&std::collections::VecDeque<f32>>,
    crossfade_pos: &mut usize,
    crossfade_samples: usize,
    tail_buf: Option<&mut std::collections::VecDeque<f32>>,
    bufs: &mut ChainBufs,
) {
    if input.is_empty() {
        return;
    }

    // EQ processing
    let eq_output = if eq.is_active() {
        bufs.eq_buf.clear();
        bufs.eq_buf.extend_from_slice(input);
        eq.process_stereo(&mut bufs.eq_buf);
        &bufs.eq_buf[..]
    } else {
        // Off, but the audio flowed: switching it on fades in (fade.rs).
        eq.idle();
        input
    };

    // Effects processing
    let fx_output = if effects.is_active() {
        bufs.fx_buf.clear();
        bufs.fx_buf.extend_from_slice(eq_output);
        effects.process_stereo(&mut bufs.fx_buf);
        &bufs.fx_buf[..]
    } else {
        effects.idle();
        eq_output
    };

    // ReplayGain
    let rg_output = if rg_linear != 1.0 {
        bufs.rg_buf.clear();
        bufs.rg_buf.extend_from_slice(fx_output);
        for sample in bufs.rg_buf.iter_mut() {
            *sample *= rg_linear;
        }
        &bufs.rg_buf[..]
    } else {
        fx_output
    };

    // Crossfeed processing (after RG, before balance)
    let cf_output = if crossfeed.is_active() {
        bufs.xfeed_buf.clear();
        bufs.xfeed_buf.extend_from_slice(rg_output);
        crossfeed.process_stereo(&mut bufs.xfeed_buf);
        &bufs.xfeed_buf[..]
    } else {
        crossfeed.idle();
        rg_output
    };

    // Balance processing (after crossfeed, before crossfade)
    let rate = state.output_rate.load(Ordering::Relaxed) as f32;
    let bal_output = if effects.balance.aim(state.balance_value(), rate) {
        bufs.bal_buf.clear();
        bufs.bal_buf.extend_from_slice(cf_output);
        for frame in bufs.bal_buf.as_chunks_mut::<2>().0 {
            let (left, right) = effects.balance.next();
            frame[0] *= left;
            frame[1] *= right;
        }
        &bufs.bal_buf[..]
    } else {
        cf_output
    };

    // Crossfade mixing with the previous track's tail. Only populate final_buf
    // when we actually need to mutate samples.
    let mut using_final_buf = false;
    if let Some(tail) = xfade_in {
        if *crossfade_pos < crossfade_samples && crossfade_samples > 0 {
            bufs.final_buf.clear();
            bufs.final_buf.extend_from_slice(bal_output);
            for sample in bufs.final_buf.iter_mut() {
                if *crossfade_pos < crossfade_samples {
                    let pos_f = *crossfade_pos as f32 / crossfade_samples as f32;
                    let fade_in = (pos_f * std::f32::consts::FRAC_PI_2).sin();

                    let tail_sample = if *crossfade_pos < tail.len() { tail[*crossfade_pos] } else { 0.0 };
                    *sample = *sample * fade_in + tail_sample * fade_out(*crossfade_pos, crossfade_samples);
                    *crossfade_pos += 1;
                }
            }
            using_final_buf = true;
        }
    }

    let peak = chain_peak(if using_final_buf { &bufs.final_buf } else { bal_output });
    flag_clipping(state, peak);

    // Output limiter: the LAST DSP stage, so EQ, effects, ReplayGain,
    // crossfeed and crossfade boosts are all caught before the callback's
    // hard clamp. Zero-copy while idle: it only touches samples when engaged.
    if effects.limiter_engaged(peak) {
        if !using_final_buf {
            bufs.final_buf.clear();
            bufs.final_buf.extend_from_slice(bal_output);
            using_final_buf = true;
        }
        effects.limit_output(&mut bufs.final_buf);
    }

    let out: &[f32] = if using_final_buf { &bufs.final_buf } else { bal_output };

    // With crossfade on, the newest `crossfade_samples` are HELD BACK in
    // `tail_buf` instead of being pushed: they are the part of this track that
    // will play underneath the next one. Only what falls off the front of the
    // hold is pushed, so the tail plays once, under the next track (pushing
    // everything and keeping a copy plays it twice). Whoever ends the track
    // and does NOT hand the tail on must push it (`push_held_tail`).
    match tail_buf {
        Some(tb) => {
            tb.extend(out.iter().copied());
            if tb.len() > crossfade_samples {
                let excess = tb.len() - crossfade_samples;
                push_deque_front(producer, state, tb, excess);
            }
        }
        None => push_all(producer, state, out),
    }
}

/// Push the first `n` samples of `dq` to the ring and remove them. `n` is even
/// (the deque only ever grows by whole stereo frames), so the ring's L/R
/// alignment survives.
fn push_deque_front(
    producer: &mut Producer<f32>,
    state: &PlayerState,
    dq: &mut std::collections::VecDeque<f32>,
    n: usize,
) {
    let (a, b) = dq.as_slices();
    let from_a = n.min(a.len());
    push_all(producer, state, &a[..from_a]);
    push_all(producer, state, &b[..n - from_a]);
    dq.drain(..n);
}

/// Play a held-back crossfade tail unmixed: the track ended and nothing is
/// going to fade in over it (last track, repeat-one, a rate-change rebuild).
/// It can be longer than the ring: `↑` drops the rest of it (and is still
/// there for whoever takes it).
fn push_held_tail(
    producer: &mut Producer<f32>,
    state: &PlayerState,
    tail: &mut std::collections::VecDeque<f32>,
) {
    while !tail.is_empty() && !producer_should_unstick(state) && !state.skip_next.load(Ordering::Relaxed) {
        if push_what_fits(producer, state, tail) == 0 {
            wait_for_room(state, 5);
        }
    }
}

/// Push as much of a held stereo tail as the ring takes now.
fn push_what_fits(producer: &mut Producer<f32>, state: &PlayerState, tail: &mut std::collections::VecDeque<f32>) -> usize {
    let n = producer.slots().min(tail.len()) & !1;
    push_deque_front(producer, state, tail, n);
    n
}

/// Frames queued in a ring of `ring_capacity` samples with `free` slots,
/// `width` samples a frame.
fn queued_frames(ring_capacity: usize, free: usize, width: usize) -> u64 {
    ((ring_capacity - free) / width.max(1)) as u64
}

/// Take a pending seek that targets a track whose decode has already finished
/// (its audio still draining from the ring). `None` = no seek pending.
/// `Some(Some(t))` = reopen that track at `t` seconds; `Some(None)` = the target
/// lies past its end, so just drop the rest of it.
fn take_seek_for_finished_track(state: &PlayerState) -> Option<Option<f64>> {
    let rel = state.take_seek();
    if rel == 0.0 {
        return None;
    }
    Some(audible_seek_target(state, rel))
}

/// A seek by `rel` seconds on the track you hear (the one shown: its clock and
/// length): its target there, or None past its end.
pub(crate) fn audible_seek_target(state: &PlayerState, rel: f64) -> Option<f64> {
    let target = (state.time_secs() + rel).max(0.0);
    let len = state.total_secs();
    (len <= 0.0 || target < len).then_some(target)
}

/// The track you hear while the producer runs ahead of it: the one shown
/// (`reported_pick`), else `own`.
fn audible_track(state: &PlayerState, own: &Option<Pick>) -> Option<Pick> {
    state.reported_pick().or_else(|| own.clone())
}

/// Sleep while the ring plays down: the producer has given it all it takes for
/// now, which ends buffering (`player::Buffering`: the output it holds would
/// never play it down).
fn wait_for_room(state: &PlayerState, ms: u64) {
    state.ring_fed.store(true, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(ms));
    state.ring_fed.store(false, Ordering::Relaxed);
}

/// How waiting on the final track ended.
enum TailEnd {
    /// The ring is down to the level waited for (or the producer must unwind).
    Done,
    /// A seek past its end dropped the rest; the track queued after the one
    /// heard, if any (it plays from its start).
    Dropped(Option<Pick>),
    /// A seek landed inside it: reopen it there.
    Reopen(f64),
    /// The playlist was edited while it played (a track queued after it?).
    Edited,
}

/// Wait while the final track plays, until no more than `down_to` samples of
/// it are left in the ring, or something changes what comes after it: a seek
/// (it is reopened, or the rest dropped), `↑` (the rest dropped), or an edit
/// (`edited`), such as a track queued while it plays.
fn wait_out_final_tail(
    producer: &mut Producer<f32>,
    state: &PlayerState,
    ring_capacity: usize,
    down_to: usize,
    edited: impl Fn() -> bool,
) -> TailEnd {
    loop {
        if producer_should_unstick(state) || ring_capacity - producer.slots() <= down_to {
            return TailEnd::Done;
        }
        if state.take_skip_next() {
            let front = state.pending_track_after_heard();
            state.reset_consumer_counter.store(true, Ordering::Release);
            await_consumer_drain(state);
            return TailEnd::Dropped(front);
        }
        if let Some(target) = take_seek_for_finished_track(state) {
            // Read before the drain, which retires what was pending.
            let front = state.pending_track();
            state.reset_consumer_counter.store(true, Ordering::Release);
            await_consumer_drain(state);
            return target.map_or(TailEnd::Dropped(front), TailEnd::Reopen);
        }
        if edited() {
            return TailEnd::Edited;
        }
        wait_for_room(state, 10);
    }
}

/// What a DSD converter is built for: the DSD rate and the channels.
type DsdKey = (u32, Option<symphonia::core::audio::Channels>);

/// Whether the DSD converter carried from the last track (built for
/// `carried`) continues this one (`key`).
/// After a skip its filters hold the end of audio that was thrown away.
fn dsd_carry_fits(carried: &DsdKey, key: &DsdKey, is_dsd: bool, payload: bool, after_skip: bool) -> bool {
    is_dsd && !payload && !after_skip && carried == key
}

/// A resampler handed from one track to the next so a gapless join stays
/// continuous. A fresh resampler per track starts from an empty delay line, so
/// every boundary of a resampled album (44.1 kHz on a 48 kHz device — the most
/// common setup) would get the filter's start-up latency as a burst of
/// near-silence and a discontinuity. Carrying the resampler AND its unconsumed input across
/// the boundary makes a split file play back identical to the unsplit one.
struct ResamplerCarry {
    resampler: Async<f32>,
    /// Source rate the resampler was built for; the next track reuses it only
    /// at the same rate.
    src_rate: u32,
    /// Input frames not yet consumed (less than one chunk).
    pending: Vec<f32>,
    /// ReplayGain of the track `pending` came from. Gain commutes with the
    /// (linear) resampler and EQ, so the next track rescales `pending` by
    /// old/new to keep these frames at their own track's gain.
    rg_linear: f32,
}

/// Drain a resampler at the end of its input: feed the final partial chunk
/// with `partial_len` (rubato pads internally), pump zeros to empty the sinc
/// delay line, and emit exactly ceil(ratio·pending) + output_delay frames.
/// Zero-padding `pending` to a full chunk and pushing everything instead
/// appended ~23 ms of resampled silence per track — a gap in gapless albums.
/// Runs even when `pending` is empty: the delay line still holds the real
/// last few ms of the track (skipping it would drop them whenever a track's
/// length is an exact multiple of the chunk size).
#[allow(clippy::too_many_arguments)] // producer-thread chain context, as apply_chain_and_push
fn flush_resampler(
    resampler: &mut Async<f32>,
    pending: &[f32],
    src_rate: u32,
    output_rate: u32,
    resamp_out: &mut Vec<f32>,
    flush_planes: &mut Vec<Vec<f32>>,
    producer: &mut Producer<f32>,
    state: &PlayerState,
    eq: &mut crate::eq::EqChain,
    effects: &mut crate::effects::EffectsChain,
    crossfeed: &mut crate::crossfeed::CrossfeedFilter,
    rg_linear: f32,
    xfade_in: Option<&std::collections::VecDeque<f32>>,
    crossfade_pos: &mut usize,
    crossfade_samples: usize,
    mut tail_buf: Option<&mut std::collections::VecDeque<f32>>,
    chain_bufs: &mut ChainBufs,
    channels: usize,
    mut wide_dsp: Option<&mut crate::wide_dsp::WideDsp>,
) {
    let chunk_size = resampler.input_frames_next();
    let pending_frames = pending.len() / channels;
    let ratio = output_rate as f64 / src_rate as f64;
    let mut frames_wanted =
        (pending_frames as f64 * ratio).ceil() as usize + resampler.output_delay();
    if resamp_out.len() < resampler.output_frames_max() * channels {
        resamp_out.resize(resampler.output_frames_max() * channels, 0.0);
    }
    deinterleave_into(pending, channels, flush_planes);
    // The adapter needs full chunk geometry; rubato only reads the first
    // `partial_len` frames of it.
    for plane in flush_planes.iter_mut() {
        plane.resize(chunk_size, 0.0);
    }
    let mut partial = Some(pending_frames);
    while frames_wanted > 0 {
        let Ok(adapter_in) = SequentialSliceOfVecs::new(&*flush_planes, channels, chunk_size) else {
            break;
        };
        let indexing = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(partial.take().unwrap_or(0)),
            active_channels_mask: None,
        };
        let out_frames = resampler.output_frames_next();
        let Ok(mut out_buf) = InterleavedSlice::new_mut(&mut resamp_out[..], channels, out_frames) else {
            break;
        };
        match resampler.process_into_buffer(&adapter_in, &mut out_buf, Some(&indexing)) {
            Ok((_, nbr_out)) => {
                if nbr_out == 0 {
                    break;
                }
                let take = frames_wanted.min(nbr_out);
                // Through the full DSP chain, same as the packet loop — pushing
                // raw here skipped EQ/RG/etc. for the final ~20 ms of every
                // resampled track.
                let block = &mut resamp_out[..take * channels];
                if let Some(w) = wide_dsp.as_deref_mut() {
                    push_wide(w, block, rg_linear, producer, state);
                } else {
                    apply_chain_and_push(
                        block, producer, state,
                        eq, effects, crossfeed, rg_linear,
                        xfade_in, crossfade_pos, crossfade_samples,
                        tail_buf.as_deref_mut(),
                        chain_bufs,
                    );
                }
                frames_wanted -= take;
            }
            Err(_) => break,
        }
    }
}

/// Flush a carried resampler that no track is going to continue (the next
/// track is at another rate, the playlist ended, or the stream is about to be
/// rebuilt). Rare path, so it allocates its own scratch.
#[allow(clippy::too_many_arguments)] // as flush_resampler
fn flush_carry(
    mut c: ResamplerCarry,
    output_rate: u32,
    producer: &mut Producer<f32>,
    state: &PlayerState,
    eq: &mut crate::eq::EqChain,
    effects: &mut crate::effects::EffectsChain,
    crossfeed: &mut crate::crossfeed::CrossfeedFilter,
    wide_dsp: Option<&mut crate::wide_dsp::WideDsp>,
) {
    let channels = wide_dsp.as_ref().map_or(2, |w| w.channels);
    let mut out = Vec::new();
    let mut planes = Vec::with_capacity(channels);
    let mut bufs = ChainBufs::with_capacity(c.resampler.output_frames_max() * 2);
    let mut pos = 0;
    flush_resampler(
        &mut c.resampler, &c.pending, c.src_rate, output_rate, &mut out, &mut planes,
        producer, state, eq, effects, crossfeed, c.rg_linear, None, &mut pos, 0, None, &mut bufs, channels, wide_dsp,
    );
}

/// ReplayGain tag values parsed from a single track.
pub struct RgTags {
    pub track_gain: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain: Option<f32>,
    pub album_peak: Option<f32>,
}

/// Extract ReplayGain tags from a Symphonia MetadataRevision.
fn extract_rg_from_tags(tags: &[symphonia::core::meta::Tag], rg: &mut RgTags) {
    use symphonia::core::meta::StandardTag;
    for tag in tags {
        // 0.6 maps ReplayGain to standard tags; the raw-key pass below still
        // runs for readers/containers that leave them unmapped.
        match &tag.std {
            Some(StandardTag::ReplayGainTrackGain(s)) if rg.track_gain.is_none() => {
                rg.track_gain = crate::metadata::parse_rg_gain_value(s);
            }
            Some(StandardTag::ReplayGainTrackPeak(s)) if rg.track_peak.is_none() => {
                rg.track_peak = crate::metadata::parse_rg_peak_value(s);
            }
            Some(StandardTag::ReplayGainAlbumGain(s)) if rg.album_gain.is_none() => {
                rg.album_gain = crate::metadata::parse_rg_gain_value(s);
            }
            Some(StandardTag::ReplayGainAlbumPeak(s)) if rg.album_peak.is_none() => {
                rg.album_peak = crate::metadata::parse_rg_peak_value(s);
            }
            _ => {}
        }
        if let symphonia::core::meta::RawValue::String(ref s) = tag.raw.value {
            let key_lower = tag.raw.key.to_lowercase();
            match key_lower.as_str() {
                "replaygain_track_gain" if rg.track_gain.is_none() => {
                    rg.track_gain = crate::metadata::parse_rg_gain_value(s);
                }
                "replaygain_track_peak" if rg.track_peak.is_none() => {
                    rg.track_peak = crate::metadata::parse_rg_peak_value(s);
                }
                "replaygain_album_gain" if rg.album_gain.is_none() => {
                    rg.album_gain = crate::metadata::parse_rg_gain_value(s);
                }
                "replaygain_album_peak" if rg.album_peak.is_none() => {
                    rg.album_peak = crate::metadata::parse_rg_peak_value(s);
                }
                _ => {}
            }
        }
    }
}

/// The frames of a decoded buffer to keep, as (first, end) offsets into it:
/// the buffer holds `n` frames starting at stream frame `first`, and only
/// [delay, delay + length) is the track's real audio.
fn gapless_keep(g: crate::gapless::Gapless, first: u64, n: u64) -> (usize, usize) {
    let start = g.delay;
    let end = g.length.map_or(u64::MAX, |l| start.saturating_add(l));
    let lo = start.saturating_sub(first).min(n);
    let hi = end.saturating_sub(first).min(n).max(lo);
    (lo as usize, hi as usize)
}

/// Largest ReplayGain adjustment applied, either way, in dB.
const RG_GAIN_LIMIT_DB: f32 = 24.0;

/// Compute the linear gain multiplier from RG tags and mode.
fn compute_rg_gain(mode: RgMode, tags: &RgTags) -> f32 {
    if mode == RgMode::Off { return 1.0; }

    let (gain_db, peak) = match mode {
        RgMode::Album => {
            let g = tags.album_gain.or(tags.track_gain);
            let p = tags.album_peak.or(tags.track_peak);
            (g, p)
        }
        _ => {
            // ReplayGain spec: fall back to the album values when track tags
            // are missing (mirrors the Album→Track fallback above).
            let g = tags.track_gain.or(tags.album_gain);
            let p = tags.track_peak.or(tags.album_peak);
            (g, p)
        }
    };

    let gain_db = match gain_db {
        Some(db) => db,
        None => return 1.0,
    };

    // A sane range: real ReplayGain values sit within about ±20 dB, and a
    // corrupt tag must not turn into a 60 dB boost (the limiter would then
    // flatten the whole track) or a near-mute.
    let mut linear = 10.0_f32.powf(gain_db.clamp(-RG_GAIN_LIMIT_DB, RG_GAIN_LIMIT_DB) / 20.0);

    // Peak-based clipping prevention
    if let Some(peak) = peak {
        if peak > 0.0 && linear * peak > 1.0 {
            linear = 1.0 / peak;
        }
    }

    linear
}

/// Exclusive mode: stop here so main can rebuild the stream at `rate` for
/// `next`. Nothing can fade or carry across the rebuild, so the held tail is
/// played out plain and a carried resampler flushed first. `heard_to_end`:
/// see `PlayerState::rate_change_after_end`.
#[allow(clippy::too_many_arguments)]
fn request_rate_change(
    state: &PlayerState,
    producer: &mut Producer<f32>,
    crossfade_tail: &mut Option<std::collections::VecDeque<f32>>,
    carry: &mut Option<ResamplerCarry>,
    output_rate: u32,
    eq: &mut crate::eq::EqChain,
    effects: &mut crate::effects::EffectsChain,
    crossfeed: &mut crate::crossfeed::CrossfeedFilter,
    wide_dsp: Option<&mut crate::wide_dsp::WideDsp>,
    rate: u32,
    mode: crate::dsd::PlayMode,
    layout: Vec<crate::channels::Pos>,
    next: Pick,
    heard_to_end: bool,
) {
    if let Some(mut t) = crossfade_tail.take() {
        push_held_tail(producer, state, &mut t);
    }
    if let Some(c) = carry.take() {
        flush_carry(c, output_rate, producer, state, eq, effects, crossfeed, wide_dsp);
    }
    state.next_track_rate.store(rate, Ordering::Relaxed);
    if let Ok(mut m) = state.next_track_mode.lock() {
        *m = mode;
    }
    if let Ok(mut l) = state.next_track_layout.lock() {
        *l = layout;
    }
    if let Ok(mut p) = state.rate_change_to.lock() {
        *p = Some(next);
    }
    state.rate_change_after_end.store(heard_to_end, Ordering::Relaxed);
    state.rate_change_needed.store(true, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)] // producer thread entry point; args are the full decode context
pub fn decode_playlist(
    start: Pick,
    start_at: Option<f64>,
    lineup: &mut dyn Lineup,
    producer: &mut Producer<f32>,
    state: &Arc<PlayerState>,
    output_rate: u32,
    hq_resampler: bool,
    eq: &mut crate::eq::EqChain,
    eq_presets: &[crate::eq::EqPreset],
    effects: &mut crate::effects::EffectsChain,
    effects_presets: &[crate::effects::EffectsPreset],
    crossfade_secs: u32,
    crossfeed: &mut crate::crossfeed::CrossfeedFilter,
    crossfeed_presets: &[crate::crossfeed::CrossfeedPreset],
) {
    let crossfade_samples = crossfade_secs as usize * output_rate as usize * 2; // stereo
    let mut crossfade_tail: Option<std::collections::VecDeque<f32>> = None;
    // The track being decoded, as main named it (see `Lineup`).
    let mut pick = start;
    // True until the first track this producer decodes is set up. Distinct from
    // "the pick is the start track", which matches again on repeat-one.
    let mut first_iteration = true;
    // Resampler handed from the previous track across a gapless join.
    let mut carry: Option<ResamplerCarry> = None;
    // A DSD→PCM decoder carried across a gapless join (its filters hold the
    // last track's final microseconds): the next DSD track at the same rate
    // and channels continues it instead of starting from silence, which
    // dipped at every join of a DSD album.
    let mut dsd_carry: Option<(DsdKey, Box<dyn symphonia::core::codecs::audio::AudioDecoder>)> = None;
    // The previous track ended by a user skip rather than running out. Only a
    // jump in the audio (skip, seek, a new producer) should reset the DSP
    // filters; a natural track change is continuous audio and must not.
    let mut prev_track_skipped = false;
    // The last track whose audio reached the ring, and an absolute seek target
    // to apply when a track is reopened (see `drain_or_seek`).
    let mut last_track: Option<Pick> = None;
    // The track the current pick was asked for after: a pick that went
    // stale while it waited for the ring is asked for again (see below).
    let mut asked_after: Option<Pick> = None;
    // Where the first track starts (a resume): applied before anything of it
    // is pushed, as a reopen's target is (see the seek handling below).
    let mut initial_seek: Option<f64> = start_at;
    // The track about to open is the one on screen, reopened at a seek: not
    // news to main (announced, it counted a new play and reloaded its lyrics).
    let mut reopen_shown = false;
    // The track about to open is the one heard, once more (repeat-one): until
    // it starts it can still make way for the track after it.
    let mut repeat_pass = false;
    // No track follows `pick`, whose audio is still playing out.
    let mut nothing_follows = false;
    // The last track played to its end (see `request_rate_change`).
    let mut heard_to_end = false;
    // The track held on a lost server, and where in it. Told to main last:
    // it joins this thread, and with the output held (a pause) what is still
    // to be pushed below would wait for good.
    let mut server_lost: Option<(Pick, f64)> = None;
    // The size of the ring this producer actually writes to, read from the
    // ring itself: `state.ring_capacity` can describe a different ring (after
    // a failed reopen at another rate), and `ring_capacity - producer.slots()`
    // would underflow.
    let ring_capacity = producer.buffer().capacity();
    // Discrete multichannel: the stream was opened as wide as its tracks (see
    // `rate_change_for`); otherwise everything runs stereo, downmixed right
    // after decode. Its DSP (EQ by pairs, ReplayGain, balance by side, a
    // linked limiter; crossfeed and the effects are stereo ideas, left out)
    // lives as long as the producer, so an album has no break at its joins.
    let layout = state.ring_layout();
    let wide = layout.len() > 2;
    let channels = if wide { layout.len() } else { 2 };
    let mut wide_dsp = wide.then(|| crate::wide_dsp::WideDsp::new(layout.clone(), output_rate, eq));

    // The stream cannot play `$next` as it is (another rate, mode or width):
    // main rebuilds it and starts a producer there. Asked before EVERY move to
    // another track: after a broken file, or a `↑` while a track opened, it
    // was not, and the one after played at the wrong rate (PCM on a DSD
    // stream: noise).
    macro_rules! rebuild_for {
        ($next:ident) => {
            if let Some((rate, mode, layout)) = rate_change_for(state, &$next.track, output_rate) {
                request_rate_change(state, producer, &mut crossfade_tail, &mut carry,
                    output_rate, eq, effects, crossfeed, wide_dsp.as_mut(), rate, mode, layout, $next, heard_to_end);
                break;
            }
        };
    }

    // An unplayable track: say so (only the first track's failure changes
    // the screen, see signal_unplayable) and move on to the one after it.
    macro_rules! skip_track {
        () => {
            state.mark_unplayable(&pick.track, first_iteration);
            // A start position (a resume, a reopen for a seek) was this
            // track's: the next one starts at its own beginning, and is news.
            initial_seek = None;
            reopen_shown = false;
            // Asked after the last track that played, not the broken one: a
            // track queued after the playing one meanwhile sits before the
            // broken file, and "what follows the broken file" passed it by
            // for good. (Main skips the broken file in its answer.) The
            // producer's first track has nothing before it to ask after.
            let after = match &asked_after {
                Some(prev) if !first_iteration => prev.clone(),
                _ => pick.clone(),
            };
            match lineup.next_after(state, &after) {
                Some(next) => {
                    rebuild_for!(next); // before main is told: it moves on with the change
                    signal_unplayable(state, first_iteration, &next);
                    // What the next track is asked again after, on an edit:
                    // the last track that played, kept as it was (main skips
                    // the broken file in its answer) — dropped, an edit during
                    // the hand-over became a jump that cut that track's end.
                    // Not when the broken file is the one shown as playing:
                    // "what follows a track that never played" means nothing
                    // once the list is reordered (the transition check covers
                    // edits there).
                    if first_iteration {
                        asked_after = None;
                    }
                    pick = next;
                    continue;
                }
                None if first_iteration => break,
                // The last one played is still to be heard: stay for its keys.
                None => {
                    pick = last_track.clone().unwrap_or(after);
                    nothing_follows = true;
                    continue;
                }
            }
        };
    }

    // `↑` while a track opens (never heard, so not unplayable).
    macro_rules! skip_unopened {
        ($repeated:expr) => {
            state.take_skip_next();
            // A seek still pending was for the track you hear.
            state.take_seek();
            // Tracks queued but not heard yet: `↑` goes one past the track
            // you hear, the first of them (read before the drain retires them).
            let front = state.pending_track_after_heard();
            state.reset_consumer_counter.store(true, Ordering::Release);
            await_consumer_drain(state);
            initial_seek = None;
            reopen_shown = false;
            // Opening behind a track that ran to its end, it is the next one
            // itself: asked for again, and passed over only if `↑` comes once
            // more (a server may never send it). Not a repeat pass: what
            // follows that.
            let is_next = !first_iteration && !prev_track_skipped && !$repeated;
            prev_track_skipped = true;
            heard_to_end = false;
            // What the track left behind held back is not played either.
            crossfade_tail = None;
            carry = None;
            if let Some(front) = front {
                asked_after = None;
                pick = front;
                continue;
            }
            if is_next {
                continue;
            }
            match lineup.next_after(state, &pick) {
                Some(next) => {
                    rebuild_for!(next);
                    // The producer's first track was never shown playing:
                    // main moves on with this one (as for a broken file).
                    signal_unplayable(state, first_iteration, &next);
                    if first_iteration {
                        asked_after = None;
                    }
                    pick = next;
                    continue;
                }
                None => break,
            }
        };
    }

    loop {
        // Non-destructive peek: main.rs is the single consumer of skip_prev / jump_to_track
        // (via take_skip_prev / take_jump). If producer consumed these here, a race would
        // let main.rs miss the signal and wrongly advance to the next track.
        if state.should_quit()
            || state.skip_prev.load(Ordering::Relaxed)
            || state.jump_to_track.load(Ordering::Relaxed) >= 0
        {
            break;
        }
        // Read once: every other way round the loop opens a track anew.
        let repeated = std::mem::take(&mut repeat_pass);

        if std::mem::take(&mut nothing_follows) {
            // Last track: its decode is done but its audio is still
            // playing. Stay until it has, so a seek in those seconds
            // reaches this track instead of lingering until a respawned
            // producer applies it to another one, and so a track queued
            // meanwhile follows it.
            if producer_should_unstick(state) {
                break;
            }
            // Until ~0.5 s is left the held crossfade tail and the carried
            // resampler stay held, so a track queued meanwhile gets the
            // join any next track gets: crossfaded, or gapless through the
            // same resampler. Letting go of them at once gave it a fresh
            // resampler's start-up dip and no crossfade. Past that point
            // they are played out, and a later queue simply follows.
            let hold_level = (output_rate as usize).min(ring_capacity / 2); // ~0.5 s stereo, as the drain wait
            let mut held = crossfade_tail.is_some() || carry.is_some();
            // Edits are looked for against the generation the producer
            // last knew of (its pick's), not the one when the wait began:
            // a track queued between "nothing follows" and this point was
            // already counted then, never seen, and followed only once the
            // ring had run dry. An edit the answer already covered costs
            // one more question, answered "nothing" again.
            let mut seen_gen = pick.gen;
            let mut reopen_last = false;
            let next = loop {
                let down_to = if held { hold_level } else { 0 };
                // Repeat-one pressed while it plays out counts as an edit.
                let repeat_now = || state.repeat_mode() == crate::state::RepeatMode::One && state.pending_track().is_none();
                match wait_out_final_tail(producer, state, ring_capacity, down_to, || lineup.generation(state) != seen_gen || repeat_now()) {
                    TailEnd::Done if held && !producer_should_unstick(state) => {
                        // By the ringful, so a long one holds up no key.
                        if let Some(t) = crossfade_tail.as_mut() {
                            push_what_fits(producer, state, t);
                            if !t.is_empty() {
                                continue;
                            }
                            crossfade_tail = None;
                        }
                        if let Some(c) = carry.take() {
                            flush_carry(c, output_rate, producer, state, eq, effects, crossfeed, wide_dsp.as_mut());
                        }
                        held = false;
                    }
                    TailEnd::Done => {
                        // An edit in the very last moment still counts.
                        break if lineup.generation(state) != seen_gen && !producer_should_unstick(state) {
                            lineup.next_after(state, &pick)
                        } else {
                            None
                        };
                    }
                    TailEnd::Dropped(front) => {
                        crossfade_tail = None;
                        carry = None;
                        // Queued but not heard: it plays from its start.
                        if let Some(front) = front {
                            pick = front;
                            asked_after = None;
                            initial_seek = None;
                            prev_track_skipped = true;
                            reopen_last = true;
                        }
                        break None;
                    }
                    TailEnd::Reopen(target) => {
                        // The held audio is pre-seek audio. The track
                        // heard is reopened, which is the one shown.
                        crossfade_tail = None;
                        carry = None;
                        pick = audible_track(state, &last_track).unwrap_or(pick);
                        reopen_shown = true;
                        asked_after = None;
                        initial_seek = Some(target);
                        prev_track_skipped = true;
                        reopen_last = true;
                        break None;
                    }
                    TailEnd::Edited if repeat_now() => {
                        asked_after = None;
                        initial_seek = None;
                        repeat_pass = true;
                        reopen_last = true;
                        break None;
                    }
                    TailEnd::Edited => {
                        seen_gen = lineup.generation(state);
                        if let Some(next) = lineup.next_after(state, &pick) {
                            break Some(next);
                        }
                    }
                }
            };
            if reopen_last {
                continue; // at the seek target, or again from the top
            }
            match next {
                Some(next) => {
                    rebuild_for!(next);
                    asked_after = Some(std::mem::replace(&mut pick, next));
                }
                None => break,
            }
        }

        let path_buf = pick.track.clone();
        let path = &path_buf;
        if let Ok(mut d) = state.producer_decoding.lock() {
            *d = Some(pick.clone());
        }

        // --- Open file and probe format ---
        // Where this track starts: where it is taken up again if its server
        // goes away before any of it is decoded.
        let opened_at = initial_seek.unwrap_or(0.0);
        let seek_break = Arc::new(SeekBreak::default());
        let (source, hint) = match crate::track::open_track(path, seek_break.cancel(state), Arc::clone(&state.net_waiting)) {
            Ok(opened) => opened,
            // The server went away, not the song: hold here (see `lost`).
            Err(e) if crate::remote_reader::is_network_error(&e) => {
                if producer_should_unstick(state) {
                    break;
                }
                if cancelled_by_user(state) {
                    skip_unopened!(repeated);
                }
                server_lost = Some((pick, opened_at));
                break;
            }
            Err(e) => {
                state.report_skip_error(path, &e);
                skip_track!();
            }
        };
        let net_failed = Arc::new(AtomicBool::new(false));
        let source = match path {
            crate::track::Track::Remote(_) => Box::new(NotedSource { source, failed: Arc::clone(&net_failed) }),
            crate::track::Track::Local(_) => source,
        };
        let mss = MediaSourceStream::new(source, Default::default());

        // Skip embedded picture (cover art) reads in the decoder thread —
        // covers are loaded by a dedicated worker (`spawn_cover_worker`) that
        // re-opens the file. Letting symphonia load a 1 MB+ FLAC PICTURE block
        // here is just allocator churn we throw away. `Limit::Maximum(0)`
        // makes the demuxer skip the visual entirely.
        let meta_opts = MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0));
        // symphonia can panic on a malformed file. Caught here it is a "Skip:"
        // like any broken one; by the thread's own guard, main starts a new
        // producer, which cuts the end of the song still playing.
        let probed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::codecs::probe().probe(&hint, mss, FormatOptions::default(), meta_opts)
        }));
        let Ok(probed) = probed else {
            state.report_skip_error(path, "crashed the decoder");
            skip_track!();
        };
        let mut format = match probed {
            Ok(p) => p,
            // The network, whatever symphonia makes of it: not a broken file.
            Err(_) if net_failed.load(Ordering::Relaxed) => {
                if producer_should_unstick(state) {
                    break;
                }
                if cancelled_by_user(state) {
                    skip_unopened!(repeated);
                }
                server_lost = Some((pick, opened_at));
                break;
            }
            Err(e) => {
                state.report_skip_error(path, &e);
                skip_track!();
            }
        };

        let mut track = match format.default_track(TrackType::Audio) {
            Some(t) => t.clone(),
            None => {
                state.report_skip_error(path, "No audio track");
                skip_track!();
            }
        };

        let mut track_id = track.id;
        // 0.6: codec_params is Option and splits per media type, so the audio
        // parameters come out of .audio(); track length moved onto Track.
        let audio_params = match track.codec_params.as_ref().and_then(|c| c.audio()) {
            Some(a) => a.clone(),
            None => {
                state.report_skip_error(path, "No audio codec parameters");
                skip_track!();
            }
        };
        let sample_rate = audio_params.sample_rate.unwrap_or(44100);
        // Source layout, kept for the UI. Everything downstream of decode —
        // resampler, DSP chain, ring buffer, audio callback — runs on stereo;
        // interleaved_to_stereo converts right after each packet is decoded.
        let src_channels = audio_params.channels.as_ref().map(|c| c.count()).unwrap_or(2);
        // 0 = no bit depth: lossy codecs (AAC, MP3, Vorbis, Opus) have none,
        // and showing "16-bit" for them (a guess) put it on every .m4a.
        let bits_per_sample = audio_params.bits_per_sample.unwrap_or(0);
        let total = track.num_frames.unwrap_or(0);

        // DSD on a DoP or native-DSD stream decodes to payload frames that
        // nothing may touch (no resampler, DSP, crossfade or limiter: see
        // `payload` below); any other DSD converts to PCM like a PCM file.
        let is_dsd = audio_params.codec == crate::dsd::CODEC_DSD;
        let payload = is_dsd && state.stream_mode().is_payload();
        let dsd_key: DsdKey = (audio_params.sample_rate.unwrap_or(0), audio_params.channels.clone());
        let made = if payload {
            crate::dsd::decoder::DsdDecoder::with_output(&audio_params, crate::dsd::decoder::DsdOutput::Payload)
                .map(|d| Box::new(d) as Box<dyn symphonia::core::codecs::audio::AudioDecoder>)
                .map_err(|e| e.to_string())
        } else {
            crate::codecs::codecs()
                .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
                .map_err(|e| e.to_string())
        };
        let mut decoder = match made {
            Ok(d) => d,
            Err(e) => {
                state.report_skip_error(path, &e);
                skip_track!();
            }
        };
        // A DSD decoder outputs its own rate (PCM, or DSD / 16): that is the
        // track's rate from here on, and its length is counted in it.
        let (sample_rate, total) = match decoder.codec_params().sample_rate {
            Some(out) if is_dsd && out > 0 => (out, total / u64::from((sample_rate / out).max(1))),
            _ => (sample_rate, total),
        };
        if wide && (effects.is_active() || crossfeed.is_active()) {
            if let Ok(mut n) = state.decode_notice.lock() {
                *n = Some("crossfeed and effects are off for multichannel".to_string());
            }
        }
        if payload && sample_rate != output_rate {
            state.report_skip_error(path, format!("native DSD needs the output at {sample_rate} Hz, it runs at {output_rate} Hz"));
            skip_track!();
        }

        // --- Read ReplayGain tags ---
        // 0.6 unifies probe-side and container metadata into the format reader,
        // so this is one pass instead of two (same as metadata.rs).
        let mut rg_tags = RgTags {
            track_gain: None, track_peak: None,
            album_gain: None, album_peak: None,
        };
        let revisions = crate::metadata::revisions_newest_first(format.as_mut());
        for rev in &revisions {
            extract_rg_from_tags(&rev.media.tags, &mut rg_tags);
        }
        let rg_linear = compute_rg_gain(state.rg_mode(), &rg_tags);

        // AAC in MP4: the real audio inside the decoded stream, in frames at
        // the track's sample rate (see gapless.rs).
        let gapless = crate::gapless::for_mp4(path.ext_hint(), &revisions, sample_rate, Some(track.id), || {
            crate::track::open_track(path, unstick(state), Arc::clone(&state.net_waiting)).ok().map(|(s, _)| s)
        })
        .map(|g| g.with_length_from(total));
        let total = gapless.and_then(|g| g.length).unwrap_or(total);
        // Priming frames are not part of the track's time: the clock and seek
        // targets are shifted by them.
        let priming_secs = gapless.map_or(0.0, |g| g.delay as f64 / sample_rate as f64);

        let mut broke_for_skip = false;
        let mut skipped = false;
        let mut sought_past_end = false;
        // A skip or seek aimed at the track you hear, not this one: reopen
        // that pick at the target (None: from its start).
        let mut reopen: Option<(Pick, Option<f64>)> = None;

        // Wait for buffer to drain so display update matches audio playback.
        // Gated on "not the first decoded track of this producer" rather than
        // "the pick is the start track": repeat-one re-enters with the same one,
        // and skipping the wait there would reset samples_played up to a full
        // ring (~4 s) before the restart is audible.
        if !first_iteration {
            let drain_threshold = output_rate as usize; // ~0.5s stereo
            let mut pass_dropped = false;
            loop {
                // Repeat-one switched off before this pass started (Shift+R
                // goes through it on the way to off): it is not played.
                if repeated && state.repeat_mode() != crate::state::RepeatMode::One {
                    pass_dropped = true;
                    break;
                }
                let buffered = ring_capacity - producer.slots();
                if buffered <= drain_threshold {
                    // A repeat pass starts without a crossfade: the tail held
                    // for one plays out plain, from where the fade would begin.
                    match crossfade_tail.take_if(|_| repeated) {
                        Some(mut t) => {
                            push_held_tail(producer, state, &mut t);
                            continue;
                        }
                        None => break,
                    }
                }
                if producer_should_unstick(state) {
                    broke_for_skip = true;
                    break;
                }
                if state.take_skip_next() {
                    // With tracks queued but not heard (short ones), the next
                    // after the track you hear is the first of them, not this.
                    reopen = state.pending_track_after_heard().map(|front| (front, None));
                    heard_to_end = false;
                    state.reset_consumer_counter.store(true, Ordering::Release);
                    await_consumer_drain(state);
                    // The held tail and any carried resampler input belong to
                    // the track being skipped; neither may reach the next one.
                    crossfade_tail = None;
                    carry = None;
                    prev_track_skipped = true;
                    // `↑` moves on from a repeated track, as it does earlier
                    // in it.
                    pass_dropped = repeated && reopen.is_none();
                    break;
                }
                // A seek here is aimed at the PREVIOUS track: its decode has
                // finished, but its last seconds are still playing and it is
                // still the track on screen. Applied to this track's clock
                // (about to be zeroed), it would jump the next track ahead or
                // drop a backward seek.
                if let Some(target) = take_seek_for_finished_track(state) {
                    let front = state.pending_track();
                    heard_to_end = false;
                    state.reset_consumer_counter.store(true, Ordering::Release);
                    await_consumer_drain(state);
                    crossfade_tail = None;
                    carry = None;
                    prev_track_skipped = true;
                    // Past the heard track's end: the next after it from its
                    // start (with none queued, this one, as it is).
                    reopen = match target {
                        Some(t) => audible_track(state, &last_track).map(|p| (p, Some(t))),
                        None => front.map(|f| (f, None)),
                    };
                    break;
                }
                // Repeat-one pressed after this track was picked: the track
                // that just ended plays again instead (nothing of this one
                // has been pushed). Not with tracks queued unheard: the one
                // to repeat is the one heard, and that would take a drain.
                if let Some(prev) = asked_after.as_ref().filter(|_| {
                    state.repeat_mode() == crate::state::RepeatMode::One && state.pending_track().is_none()
                }) {
                    reopen = Some((prev.clone(), None));
                    repeat_pass = true;
                    break;
                }
                wait_for_room(state, if state.is_paused() { 50 } else { 10 });
            }
            if broke_for_skip { break; }
            // What follows the track heard, as if it had never been repeated.
            if pass_dropped {
                match lineup.next_after(state, &pick) {
                    Some(next) => {
                        rebuild_for!(next);
                        asked_after = Some(std::mem::replace(&mut pick, next));
                    }
                    None => nothing_follows = true,
                }
                continue;
            }
            if let Some((a, t)) = reopen.take() {
                reopen_shown = t.is_some();
                pick = a;
                asked_after = None;
                initial_seek = t;
                continue;
            }
            // The list was edited while this track waited (a queued track, a
            // removal, a sort): ask again. Nothing of it has been pushed, so
            // another answer just opens that track instead — no drain, and
            // the join stays gapless.
            if let Some(prev) = asked_after.as_ref().filter(|_| lineup.generation(state) != pick.gen) {
                match lineup.next_after(state, prev) {
                    Some(fresh) if fresh.track == pick.track => pick = fresh,
                    Some(fresh) => {
                        rebuild_for!(fresh);
                        pick = fresh;
                        continue;
                    }
                    None => {
                        pick = prev.clone();
                        nothing_follows = true;
                        continue;
                    }
                }
            }
        }

        // The DSD converter carried from the last track: taken after the drain
        // wait too, once this track is certain to play and what was skipped
        // meanwhile is known.
        if let Some((_, d)) = dsd_carry.take().filter(|c| dsd_carry_fits(&c.0, &dsd_key, is_dsd, payload, prev_track_skipped)) {
            decoder = d;
        }

        // --- Create resampler if needed ---
        // A failure skips the track like the decoder-creation failures above.
        // Falling back to "no resampler" here would silently play the track
        // at the wrong pitch. Set up after the drain wait: the carry is not
        // touched until this track is certain to play (a stale pick is
        // swapped for another track there). A carried resampler at this track's rate continues the stream; one
        // at any other rate is flushed here, before this track pushes anything.
        let mut carried_pending: Option<Vec<f32>> = None;
        let reuse = match carry.take() {
            Some(c) if sample_rate != output_rate && c.src_rate == sample_rate => Some(c),
            Some(c) => {
                flush_carry(c, output_rate, producer, state, eq, effects, crossfeed, wide_dsp.as_mut());
                None
            }
            None => None,
        };
        let mut resampler: Option<Async<f32>> = if let Some(c) = reuse {
            let mut p = c.pending;
            if rg_linear > 0.0 && c.rg_linear != rg_linear {
                let k = c.rg_linear / rg_linear;
                for x in p.iter_mut() {
                    *x *= k;
                }
            }
            carried_pending = Some(p);
            Some(c.resampler)
        } else if sample_rate != output_rate {
            let params = if hq_resampler {
                SincInterpolationParameters {
                    sinc_len: 256,
                    f_cutoff: Some(0.95),
                    interpolation: SincInterpolationType::Cubic,
                    oversampling_factor: 128,
                    window: WindowFunction::BlackmanHarris2,
                }
            } else {
                SincInterpolationParameters {
                    sinc_len: 64,
                    f_cutoff: Some(0.95),
                    interpolation: SincInterpolationType::Linear,
                    oversampling_factor: 128,
                    window: WindowFunction::BlackmanHarris2,
                }
            };
            match Async::new_sinc(
                output_rate as f64 / sample_rate as f64,
                2.0,
                &params,
                1024,
                channels,
                FixedAsync::Input,
            ) {
                Ok(r) => Some(r),
                Err(e) => {
                    state.report_skip_error(path, format!("resampler: {}", e));
                    skip_track!();
                }
            }
        } else {
            None
        };

        // --- Track info: shown when this track's first frame PLAYS ---
        // What is still queued belongs to the tracks before it (about 0.5 s:
        // published now, the title, format and clock switched that early).
        // A producer's first track and a track opened at a target (the ring
        // drained) have nothing ahead and are shown at once — a target from
        // the start: until the seek below had drained the ring and clocked
        // it, 0 showed 00:00 for up to the drain's 250 ms with no stream open.
        // Every later track is news to main, repeat-one passes included (the
        // UI resets lyrics scroll and position for the restarted track).
        last_track = Some(pick.clone());
        let rg_db = if rg_linear == 1.0 { 0.0 } else { 20.0 * rg_linear.log10() };
        let details = TrackDetails {
            sample_rate: sample_rate as u64,
            dsd_rate: if is_dsd { dsd_key.0 } else { 0 },
            total_samples: total,
            channels: src_channels,
            bits_per_sample: bits_per_sample as usize,
            rg_gain_db: rg_db,
        };
        let queued = if first_iteration || initial_seek.is_some() {
            0
        } else {
            queued_frames(ring_capacity, producer.slots(), state.ring_layout().len())
        };
        let clock_from = initial_seek.map_or(0, |t| (t.max(0.0) * output_rate as f64).round() as u64);
        state.queue_track_start(pick.clone(), details, !first_iteration && !reopen_shown, queued, clock_from);
        reopen_shown = false;
        // Reset the DSP filters only where the audio actually jumps: the first
        // track of a producer (it follows a skip-back, a jump, a respawn) or
        // after a skip. A natural track change is continuous audio — resetting
        // there restarted the biquads from zero state (a step right at the
        // join, audible on bass-heavy EQ) and cut reverb/delay tails dead.
        if first_iteration || prev_track_skipped {
            eq.reset();
            effects.reset();
            crossfeed.reset();
            if let Some(w) = wide_dsp.as_mut() { w.reset(); }
        }
        first_iteration = false;

        // --- Crossfade setup for this track ---
        // A payload track never crossfades: mixing would destroy the DSD
        // bits. A tail held from the track before plays out in full first.
        let xfade_in = match crossfade_tail.take() {
            Some(mut t) if payload => {
                push_held_tail(producer, state, &mut t);
                None
            }
            t => t,
        };
        let mut crossfade_pos: usize = 0;
        let capture_tail = crossfade_samples > 0 && !payload && !wide;
        let mut tail_buf: std::collections::VecDeque<f32> = if capture_tail { std::collections::VecDeque::with_capacity(crossfade_samples) } else { std::collections::VecDeque::new() };

        let chunk_size = resampler.as_ref().map(|r| r.input_frames_next()).unwrap_or(1024);
        // Start time of the last decoded packet — where decoding resumes if a
        // seek fails after the ring has been drained.
        let mut decode_pos_secs = 0.0f64;
        // Where a seek that landed before its target really starts: what is
        // decoded before it is dropped.
        let mut skip_until: Option<f64> = None;
        // The end of the last packet decoded: where the track is taken up
        // again if its server goes away (`lost`).
        let mut decoded_end_secs = opened_at;
        let mut lost: Option<f64> = None;
        // Damaged packets: skipped, said once per track, and only a long run
        // of them (the stream is unreadable from here) ends the track.
        let mut bad_in_a_row = 0usize;
        // Whether the track gave any audio at all, and whether it was reopened
        // at a seek target (see the end of the track).
        let mut had_audio = false;
        let mut reopened = false;
        // Packets after the track start or a seek during which a decode error
        // is expected, not damage: a decoder restarting mid-stream (an MP3's
        // bit reservoir) fails its first frames on an intact file.
        let mut settling = SETTLE_PACKETS;
        let mut damage_reported = false;
        let mut report_damage = |state: &PlayerState| {
            if !damage_reported {
                damage_reported = true;
                let name = path.display_fallback();
                if let Ok(mut n) = state.decode_notice.lock() {
                    *n = Some(format!("{name}: damaged audio skipped"));
                }
            }
        };
        // Where playback is in a chained stream (concatenated Ogg).
        let mut links = Links::default();
        let chained_capable = path
            .ext_hint()
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ogg" | "oga" | "opus"));
        let mut pending: Vec<f32> = Vec::with_capacity(chunk_size * channels * 2);
        if let Some(p) = carried_pending.take() {
            pending.extend_from_slice(&p);
        }

        // Persistent resampler output, sized once to the worst case. Both the
        // packet loop and the EOF flush process into this via InterleavedSlice —
        // `resampler.process()` returned a freshly allocated buffer per chunk
        // (~40 mallocs/s during resampled playback on the producer thread).
        let mut resamp_out: Vec<f32> = resampler
            .as_ref()
            .map(|r| vec![0.0; r.output_frames_max() * channels])
            .unwrap_or_default();

        // Reusable buffers
        let mut deinterleaved: Vec<Vec<f32>> =
            (0..channels).map(|_| Vec::with_capacity(chunk_size)).collect();
        let mut interleaved_out: Vec<f32> = Vec::with_capacity(chunk_size * channels * 2);
        let mut decoded_buf: Vec<f32> = Vec::with_capacity(chunk_size * channels * 2);
        // Scratch for per-packet symphonia → interleaved f32 conversion. Retained across
        // iterations so we don't malloc on every packet.
        let mut raw_buf: Vec<f32> = Vec::with_capacity(chunk_size * channels * 2);
        // Scratch for resampler flush deinterleave on EOF.
        let mut flush_planes: Vec<Vec<f32>> = Vec::with_capacity(channels);
        // DSP-chain scratch (EQ/FX/RG/crossfeed/balance/crossfade), shared by
        // the packet loop and the EOF flush via apply_chain_and_push.
        let mut chain_bufs = ChainBufs::with_capacity(chunk_size * channels * 2);

        // --- Packet decode loop ---
        loop {
            // Quit, skip-prev, jump — all require the producer to exit entirely
            // (main is about to join us).
            if producer_should_unstick(state) {
                broke_for_skip = true;
                break;
            }
            // Check skip-next — flush buffer and advance to next track
            if state.take_skip_next() {
                // This track is queued but not heard yet: `↑` goes one past
                // the track you hear, the first queued after it (with only
                // repeat passes of it queued, what follows this track).
                reopen = state.pending_track_after_heard().map(|front| (front, None));
                if reopen.is_some() || ring_capacity - producer.slots() > 0 {
                    state.reset_consumer_counter.store(true, Ordering::Release);
                    await_consumer_drain(state);
                }
                skipped = true;
                break;
            }

            // Handle seek. `initial_seek` is an absolute target carried in by a
            // reopen; relative requests made meanwhile stack on top of it.
            // `broke`: one ended the read below. It counts even when the
            // presses add up to nothing, the reader being between two packets.
            seek_break.on.store(true, Ordering::Relaxed);
            let broke = seek_break.broke.swap(false, Ordering::Relaxed);
            let rel = state.take_seek();
            // A seek while this track is queued but not heard is the heard
            // track's: reopen that at its target (past its end: the first
            // queued track from its start).
            if (rel != 0.0 || broke) && initial_seek.is_none() {
                if let Some(front) = state.pending_track() {
                    reopen = match audible_seek_target(state, rel) {
                        Some(t) => Some((audible_track(state, &last_track).unwrap_or(front), Some(t))),
                        None => Some((front, None)),
                    };
                    state.reset_consumer_counter.store(true, Ordering::Release);
                    await_consumer_drain(state);
                    skipped = true;
                    break;
                }
            }
            let seek_to = match initial_seek.take() {
                Some(t) => {
                    reopened = true;
                    Some((t + rel).max(0.0))
                }
                None if rel != 0.0 || broke => Some((state.time_secs() + rel).max(0.0)),
                None => None,
            };
            if let Some(new_time) = seek_to {
                let mut in_link = false;
                // A chained stream's demuxer seeks within ONE link: bring the
                // reader to the link that holds the target first. Before the
                // current link, start over from the first; past it, skip
                // through packets (no decoding) link by link.
                if chained_capable {
                    if new_time < links.start_secs {
                        if let Some((f, t, d)) = open_first_link(path, state, sample_rate) {
                            (format, track, decoder) = (f, t, d);
                            track_id = track.id;
                            links.start_secs = 0.0;
                            links.index = 0;
                            links.end_secs = 0.0;
                        }
                    }
                    // Past damage too (as playing does), and through a link
                    // with no length, measured by its packets as it goes.
                    let mut bad = 0;
                    loop {
                        if new_time < links.start_secs + links.len_secs(&track, sample_rate) {
                            in_link = true;
                            break;
                        }
                        match format.next_packet() {
                            Ok(Some(p)) => {
                                bad = 0;
                                if p.track_id == track_id {
                                    links.read(&p, &track);
                                }
                            }
                            Err(symphonia::core::errors::Error::ResetRequired) => {
                                if !enter_next_link(format.as_mut(), &mut track, &mut decoder, &mut links, sample_rate, state) {
                                    break;
                                }
                                track_id = track.id;
                            }
                            Err(e) if skip_bad_packet(&e, bad) => bad += 1,
                            _ => break, // no further link: past the end, below
                        }
                    }
                    if seek_break.broke() {
                        initial_seek = Some(new_time); // the next one goes on from it
                        continue;
                    }
                }
                let track_len = state.total_secs();
                // Within a link found by the walk it is not past the end,
                // though a link with no length is not in the total yet.
                if !in_link && track_len > 0.0 && new_time >= track_len {
                    // Past the end: move on to the next track (draining and
                    // letting the seek fail with OutOfRange would drop a
                    // ring's worth of audio and leave the clock behind).
                    if ring_capacity - producer.slots() > 0 {
                        state.reset_consumer_counter.store(true, Ordering::Release);
                        await_consumer_drain(state);
                    }
                    skipped = true;
                    sought_past_end = true;
                    break;
                }
                pending.clear();
                // Held-back crossfade audio is pre-seek audio: drop it, and
                // stop fading the previous track's tail into the new position.
                tail_buf.clear();
                crossfade_pos = crossfade_samples;
                if let Some(ref mut r) = resampler { r.reset(); }
                eq.reset();
                effects.reset();
                crossfeed.reset();
                if let Some(w) = wide_dsp.as_mut() { w.reset(); }

                state.reset_consumer_counter.store(true, Ordering::Release);
                await_consumer_drain(state);

                // The clock moves now: the seek below can wait on a server.
                let set_clock = |secs: f64| {
                    state.samples_played.store((secs * output_rate as f64).round() as u64, Ordering::Relaxed);
                    // Drawn now, not at the next idle frame (up to 250 ms later).
                    state.note_remote_change();
                };
                set_clock(new_time);
                net_failed.store(false, Ordering::Relaxed); // of this seek, below

                // 0.6 replaced the infallible From<f64> with a checked
                // constructor; an unrepresentable target just skips the seek.
                // A chained stream seeks within its current link only (the
                // demuxer has no view of earlier links): a target before the
                // link starts lands on its start.
                let link_time = (new_time - links.start_secs + priming_secs).max(0.0);
                let landed = Time::try_from_secs_f64(link_time)
                    .map(|time| format.seek(SeekMode::Coarse, SeekTo::Time { time, track_id: Some(track_id) }));
                let mut past_end = false;
                skip_until = None;
                let clock_at = match landed {
                    Some(Ok(seeked)) => {
                        // Codec state (MP3 bit reservoir, AAC/Vorbis overlap)
                        // belongs to the old position; symphonia requires a
                        // reset after a seek.
                        decoder.reset();
                        settling = SETTLE_PACKETS;
                        // A coarse seek lands on the packet at or before the
                        // target (up to ~80 ms early in a FLAC): the rest is
                        // decoded and dropped, so it plays, and the clock
                        // reads, exactly from there. One that lands after it
                        // (the target before this link) is clocked where it is.
                        let reached = track
                            .time_base
                            .and_then(|tb| tb.calc_time(seeked.actual_ts))
                            .map(|t| (links.start_secs + t.as_secs_f64() - priming_secs).max(0.0));
                        skip_until = reached.filter(|r| *r < new_time).map(|_| new_time);
                        reached.map_or(new_time, |r| r.max(new_time))
                    }
                    // The link's last moments: its timestamps can start below
                    // zero (Vorbis: one block), so they end before its length
                    // does. The next link's start is as near; carrying on from
                    // here played the whole link again.
                    Some(Err(symphonia::core::errors::Error::SeekError(SeekErrorKind::OutOfRange))) if chained_capable => {
                        loop {
                            match format.next_packet() {
                                Ok(Some(_)) => {}
                                Err(symphonia::core::errors::Error::ResetRequired)
                                    if enter_next_link(format.as_mut(), &mut track, &mut decoder, &mut links, sample_rate, state) =>
                                {
                                    track_id = track.id;
                                    settling = SETTLE_PACKETS;
                                    break;
                                }
                                Ok(None) | Err(symphonia::core::errors::Error::ResetRequired) => {
                                    past_end = true;
                                    break;
                                }
                                Err(_) => break, // the read below meets it again
                            }
                        }
                        links.start_secs
                    }
                    // Another seek ended this one: it goes on from here.
                    _ if seek_break.broke() => {
                        initial_seek = Some(new_time);
                        continue;
                    }
                    // The server went away: held at the target (`lost`).
                    _ if net_failed.load(Ordering::Relaxed) => new_time,
                    // The seek failed after the ring was already drained: the
                    // decoder carries on from where it was, and so does the
                    // clock (not a ring's depth behind the audio).
                    _ => decode_pos_secs,
                };
                if past_end {
                    skipped = true;
                    sought_past_end = true;
                    break;
                }
                decoded_end_secs = clock_at;
                set_clock(clock_at);
            }

            // Throttle when buffer is full
            let free = producer.slots();
            if free < ring_capacity / 4 {
                wait_for_room(state, 20);
                continue;
            }

            // Pause handling
            if state.is_paused() {
                thread::sleep(Duration::from_millis(50));
                continue;
            }

            // Check for live EQ change: Custom → the edited live bands, else
            // the selected named preset's bands.
            if state.take_eq_changed() {
                let load = |eq: &mut crate::eq::EqChain| {
                    if state.is_eq_custom() {
                        eq.load_bands(&state.eq_bands_array(), state.eq_preamp_db(), output_rate as f32);
                    } else if let Some(preset) = eq_presets.get(state.eq_index()) {
                        eq.load_preset(preset, output_rate as f32);
                    }
                };
                load(eq);
                if let Some(w) = wide_dsp.as_mut() {
                    w.load_eq(load);
                }
            }

            // Check for live effects preset change
            if state.take_effects_changed() {
                let idx = state.effects_index();
                if idx < effects_presets.len() {
                    effects.load_preset(&effects_presets[idx], output_rate as f32);
                }
            }

            // Check for live crossfeed preset change
            if state.take_crossfeed_changed() {
                let idx = state.crossfeed_index();
                if idx < crossfeed_presets.len() {
                    crossfeed.load_preset(&crossfeed_presets[idx], output_rate as f32);
                }
            }

            // Decode next packet. 0.6 signals end-of-stream with Ok(None)
            // rather than an error, so both arms end the track.
            let next = format.next_packet();
            if seek_break.broke() {
                continue; // whatever symphonia made of it: the loop's top takes the seek
            }
            let packet = match next {
                Ok(Some(p)) => p,
                Ok(None) => break,  // end of stream
                // A chained stream (concatenated Ogg files, many internet-radio
                // rips) began a new logical stream: the track list changed.
                // Re-select the audio track and rebuild the decoder, then carry
                // on. A link at a different sample rate would need a new
                // resampler, so that case ends the track.
                Err(symphonia::core::errors::Error::ResetRequired) => {
                    if !enter_next_link(format.as_mut(), &mut track, &mut decoder, &mut links, sample_rate, state) {
                        break;
                    }
                    track_id = track.id;
                    settling = SETTLE_PACKETS; // a fresh decoder, as after a seek
                    continue;
                }
                // A malformed packet: the demuxer can carry on past it. Ending
                // the track here cut it short at the first damaged frame.
                Err(e) if skip_bad_packet(&e, bad_in_a_row) => {
                    bad_in_a_row += 1;
                    if settling == 0 {
                        report_damage(state);
                    }
                    continue;
                }
                // The server went away mid-track: everything decoded plays
                // out, then main starts the track again here once it is back.
                Err(symphonia::core::errors::Error::IoError(e)) if crate::remote_reader::is_network_error(&e) => {
                    // A quit, jump or `↑`: the loop's top takes it.
                    if cancelled_by_user(state) {
                        continue;
                    }
                    lost = Some(decoded_end_secs);
                    break;
                }
                Err(_) => break,    // I/O error, or too much damage in a row
            };

            if packet.track_id != track_id { continue; }
            links.read(&packet, &track);
            let packet_secs = track.time_base.and_then(|tb| tb.calc_time(packet.pts)).map(|t| t.as_secs_f64());
            if let Some(t) = packet_secs {
                decode_pos_secs = (links.start_secs + t - priming_secs).max(0.0);
            }

            settling = settling.saturating_sub(1);
            let decoded = match decoder.decode(&packet) {
                Ok(d) => {
                    bad_in_a_row = 0;
                    // (Not from the packet's duration: a WAV packet's is 0.)
                    if let Some(t) = packet_secs {
                        decoded_end_secs = (links.start_secs + t - priming_secs).max(0.0) + d.frames() as f64 / sample_rate as f64;
                    }
                    d
                }
                Err(_) => {
                    // Skipped, and said once per track — unless it is the
                    // decoder restarting after a seek (see `settling`).
                    if settling == 0 {
                        report_damage(state);
                    }
                    continue;
                }
            };

            // 0.6's generic audio buffer converts and interleaves in one call,
            // replacing the hand-written per-sample-format planar walk.
            raw_buf.clear();
            raw_buf.resize(decoded.samples_interleaved(), 0.0);
            decoded.copy_to_slice_interleaved(&mut raw_buf);
            let ch = decoded.spec().channels().count().max(1);
            // Cut the encoder's priming and padding (AAC in MP4).
            let mut cut = 0;
            if let (Some(g), Some(t)) = (gapless, packet_secs) {
                let first = (t * sample_rate as f64).round() as u64;
                let (lo, hi) = gapless_keep(g, first, (raw_buf.len() / ch) as u64);
                raw_buf.truncate(hi * ch);
                raw_buf.drain(..lo * ch);
                cut = lo;
            }
            // Before a seek's target (see `skip_until`).
            if let (Some(target), Some(t)) = (skip_until, packet_secs) {
                let before = ((target - (links.start_secs + t - priming_secs)) * sample_rate as f64).round() as i64 - cut as i64;
                let before = (before.max(0) as usize * ch).min(raw_buf.len());
                raw_buf.drain(..before);
                if !raw_buf.is_empty() {
                    skip_until = None;
                }
            }
            if raw_buf.is_empty() { continue; }
            if !had_audio {
                had_audio = true;
                state.produced_audio.store(true, Ordering::Relaxed);
            }
            // DSD payload: straight to the ring, untouched.
            if payload {
                push_all(producer, state, &raw_buf);
                continue;
            }

            // Convert the source layout to interleaved stereo (appends to pending).
            // The layout comes from THIS buffer, not the codec parameters: a
            // stream can change channel count mid-file (concatenated MP3s going
            // mono -> stereo), and reading it with the old count misreads the
            // interleave — half- or double-speed playback.
            if wide {
                fit_to_layout(&raw_buf, decoded.spec().channels(), &layout, &mut pending);
            } else {
                downmix_to_stereo(&raw_buf, decoded.spec().channels(), &mut pending);
            }

            // Resample if needed
            decoded_buf.clear();
            if let Some(ref mut resampler) = resampler {
                // Walk fixed-size chunks out of `pending` with a read cursor, then drop
                // the consumed prefix in a single move. Draining each chunk off the
                // front would memmove the trailing samples on every iteration.
                let mut consumed = 0usize;
                while pending.len() - consumed >= chunk_size * channels {
                    let chunk = &pending[consumed..consumed + chunk_size * channels];

                    for ch_buf in deinterleaved.iter_mut() { ch_buf.clear(); }
                    for (i, &s) in chunk.iter().enumerate() {
                        deinterleaved[i % channels].push(s);
                    }
                    consumed += chunk_size * channels;

                    let frames_in = chunk_size;
                    if let Ok(adapter_in) = SequentialSliceOfVecs::new(&deinterleaved, channels, frames_in) {
                        let out_frames = resampler.output_frames_next();
                        if let Ok(mut adapter_out) =
                            InterleavedSlice::new_mut(&mut resamp_out, channels, out_frames)
                        {
                            if let Ok((_, nbr_out)) =
                                resampler.process_into_buffer(&adapter_in, &mut adapter_out, None)
                            {
                                interleaved_out.extend_from_slice(&resamp_out[..nbr_out * channels]);
                            }
                        }
                    }
                }
                if consumed > 0 {
                    pending.drain(..consumed);
                }

                if interleaved_out.is_empty() {
                    continue;
                }

                decoded_buf.extend_from_slice(&interleaved_out);
                interleaved_out.clear();
            } else {
                decoded_buf.extend_from_slice(&pending);
                pending.clear();
            };
            if let Some(w) = wide_dsp.as_mut() {
                push_wide(w, &mut decoded_buf, rg_linear, producer, state);
            } else {
                apply_chain_and_push(
                    &decoded_buf, producer, state, eq, effects, crossfeed, rg_linear,
                    xfade_in.as_ref(), &mut crossfade_pos, crossfade_samples,
                    if capture_tail { Some(&mut tail_buf) } else { None },
                    &mut chain_bufs,
                );
            }
        }

        // A skip or seek aimed at the track you hear (see above): nothing of
        // this track was heard, and what was queued is gone.
        if let Some((a, t)) = reopen.take() {
            crossfade_tail = None;
            carry = None;
            prev_track_skipped = true;
            reopen_shown = t.is_some();
            pick = a;
            asked_after = None;
            initial_seek = t;
            continue;
        }

        // What comes next: the same track (repeat-one), or main's answer
        // for the track after this one (see `Lineup`) — asked now, at the
        // end of the track's input, because the carry, the held tail and an
        // exclusive-mode rate switch all depend on it.
        // A track that gave no audio at all (a header and tags but no frames)
        // was never heard, though main shows it as playing: it is reported
        // like a file that would not open, and the track after it is taken
        // as named (see `PlayerState::mark_unplayable`) — not checked against
        // this one, which an auto-sort may have moved since (to the end of
        // the list, which ended playback). Never repeated, either.
        // Only a track decoded from its start counts: reopened at a seek near
        // the end, a good one can give nothing but packets that fail. (A seek
        // during the track does not count: a track that played before it has
        // audio, and a broken one stays broken whatever is pressed.)
        if !had_audio && !reopened && !skipped && !broke_for_skip && lost.is_none() {
            state.report_skip_error(path, "no audio");
            state.mark_unplayable(path, true);
        }
        heard_to_end = !skipped && (had_audio || reopened);
        // A seek past the end is an end too, as in the track's last seconds.
        let repeat_one = state.repeat_mode() == crate::state::RepeatMode::One && (heard_to_end || sought_past_end && had_audio);
        let next: Option<Pick> = if broke_for_skip || repeat_one || lost.is_some() {
            None
        } else {
            lineup.next_after(state, &pick)
        };
        if producer_should_unstick(state) {
            broke_for_skip = true;
        }

        // End of the track's input. If the next thing to play continues this
        // audio gaplessly (no crossfade, a next track exists), hand the
        // resampler and its unconsumed input across instead of flushing — the
        // next track reuses them at the same source rate, or flushes them first
        // at any other. Otherwise drain it now. A skip or producer exit
        // discards it: that audio is being thrown away.
        if is_dsd && !payload && !skipped && !broke_for_skip {
            dsd_carry = Some((dsd_key, decoder));
        }
        if let Some(mut r) = resampler.take() {
            if !skipped && !broke_for_skip {
                // Kept with no next track too: one queued while this one plays
                // out continues it (see the final wait below), and the carry
                // is flushed there if none comes.
                if !capture_tail {
                    carry = Some(ResamplerCarry {
                        resampler: r,
                        src_rate: sample_rate,
                        pending: std::mem::take(&mut pending),
                        rg_linear,
                    });
                } else {
                    flush_resampler(
                        &mut r, &pending, sample_rate, output_rate,
                        &mut resamp_out, &mut flush_planes, producer, state,
                        eq, effects, crossfeed, rg_linear,
                        xfade_in.as_ref(), &mut crossfade_pos, crossfade_samples,
                        if capture_tail { Some(&mut tail_buf) } else { None },
                        &mut chain_bufs,
                        channels,
                        wide_dsp.as_mut(),
                    );
                }
            }
        }
        prev_track_skipped = skipped;

        // Hand the held-back tail to the next track to fade under it. A skip
        // or a producer exit discards it: the user asked for this audio to
        // stop, and the ring has been (or is about to be) drained anyway.
        // A track shorter than the crossfade leaves the rest of the one before
        // it fading on, under the next (all of it, when it gave no audio).
        if capture_tail && !skipped && !broke_for_skip {
            match xfade_in {
                Some(before) if crossfade_pos == 0 => tail_buf = before,
                Some(before) => tail_buf.extend(
                    before.iter().enumerate().take(crossfade_samples).skip(crossfade_pos)
                        .map(|(i, s)| s * fade_out(i, crossfade_samples)),
                ),
                None => {}
            }
            crossfade_tail = Some(tail_buf).filter(|t| !t.is_empty());
        }

        if broke_for_skip {
            break; // Exit entire function
        }
        // Held on a lost server: what was decoded is played out (the tail and
        // the carried resampler after the loop), then main takes over.
        if let Some(at) = lost {
            server_lost = Some((pick, at));
            break;
        }

        // Repeat-one: the same track again, without a crossfade (the tail held
        // back for one is played out plain in the wait for its start).
        if repeat_one {
            repeat_pass = true;
            // The same track again, not an answer: nothing to ask again about
            // (the transition check still catches an edit that moved it).
            asked_after = None;
            continue;
        }

        match next {
            Some(next) => {
                rebuild_for!(next);
                let finished = std::mem::replace(&mut pick, next);
                // After a track that gave no audio, not asked again (see
                // skip_track!).
                asked_after = had_audio.then_some(finished);
            }
            None => {
                // Nothing follows: its audio plays out first (the loop's top).
                nothing_follows = true;
            }
        }
    }

    // The playlist ran out with a tail still held for a next track that never
    // came: play it, or the last N seconds of the final track vanish. Not on
    // a quit/skip exit — that audio is being thrown away on purpose.
    if let Some(mut t) = crossfade_tail.take() {
        if !producer_should_unstick(state) {
            push_held_tail(producer, state, &mut t);
        }
    }
    // Same for a resampler carried toward a next track that failed to open.
    if let Some(c) = carry.take() {
        if !producer_should_unstick(state) {
            flush_carry(c, output_rate, producer, state, eq, effects, crossfeed, wide_dsp.as_mut());
        }
    }

    if let Some((pick, at)) = server_lost {
        state.set_server_lost(pick, at);
    } else if !state.rate_change_needed.load(Ordering::Relaxed) {
        state.producer_done.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_passes_through_appending() {
        let mut out = vec![9.0, 9.0]; // pre-existing content must be kept
        interleaved_to_stereo(&[0.1, 0.2, 0.3, 0.4], 2, &mut out);
        assert_eq!(out, vec![9.0, 9.0, 0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn mono_duplicates_to_both_channels() {
        let mut out = Vec::new();
        interleaved_to_stereo(&[0.5, -0.25], 1, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.25, -0.25]);
    }

    #[test]
    fn five_one_downmix_center_and_surrounds_minus_3db_lfe_dropped() {
        // SMPTE order: FL FR FC LFE BL BR
        let mut out = Vec::new();
        interleaved_to_stereo(&[0.2, 0.4, 0.6, 1.0, 0.1, 0.3], 6, &mut out);
        let g = std::f32::consts::FRAC_1_SQRT_2;
        let want_l = 0.2 + g * 0.6 + g * 0.1;
        let want_r = 0.4 + g * 0.6 + g * 0.3;
        assert_eq!(out.len(), 2);
        assert!((out[0] - want_l).abs() < 1e-6, "L: got {} want {}", out[0], want_l);
        assert!((out[1] - want_r).abs() < 1e-6, "R: got {} want {}", out[1], want_r);
    }

    #[test]
    fn declared_speaker_positions_decide_the_downmix() {
        use symphonia::core::audio::{Channels, Position};
        let g = std::f32::consts::FRAC_1_SQRT_2;
        // 2.1 (FL FR LFE): the third channel is the LFE, not a centre. The
        // count-based guess took it for FC and mixed the sub into both sides.
        let two_one = Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::LFE1);
        let mut out = Vec::new();
        downmix_to_stereo(&[0.2, 0.4, 1.0], &two_one, &mut out);
        assert_eq!(out, vec![0.2, 0.4]);

        // 6.1 (FL FR FC LFE RC SL SR): the guess alternated the surrounds
        // left/right in order, sending RC left, SL right and SR left.
        let six_one = Channels::Positioned(
            Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER | Position::LFE1
                | Position::REAR_CENTER | Position::SIDE_LEFT | Position::SIDE_RIGHT,
        );
        let mut out = Vec::new();
        downmix_to_stereo(&[0.1, 0.2, 0.3, 1.0, 0.4, 0.5, 0.6], &six_one, &mut out);
        let want_l = 0.1 + g * 0.3 + g * 0.4 + g * 0.5;
        let want_r = 0.2 + g * 0.3 + g * 0.4 + g * 0.6;
        assert!((out[0] - want_l).abs() < 1e-6 && (out[1] - want_r).abs() < 1e-6, "{out:?}");

        // Undeclared layouts keep the count-based fold.
        let mut a = Vec::new();
        let mut b = Vec::new();
        let frame = [0.2, 0.4, 0.6, 1.0, 0.1, 0.3];
        downmix_to_stereo(&frame, &Channels::Discrete(6), &mut a);
        interleaved_to_stereo(&frame, 6, &mut b);
        assert_eq!(a, b);
    }

    #[test]
    fn quad_downmix_routes_rears_to_their_sides() {
        // Quad order: FL FR BL BR
        let mut out = Vec::new();
        interleaved_to_stereo(&[0.2, 0.4, 0.1, 0.3], 4, &mut out);
        let g = std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0] - (0.2 + g * 0.1)).abs() < 1e-6);
        assert!((out[1] - (0.4 + g * 0.3)).abs() < 1e-6);
    }

    #[test]
    fn rg_track_mode_falls_back_to_album_tags() {
        let tags = RgTags {
            track_gain: None,
            track_peak: None,
            album_gain: Some(-6.0),
            album_peak: Some(0.9),
        };
        let gain = compute_rg_gain(RgMode::Track, &tags);
        let want = 10.0f32.powf(-6.0 / 20.0);
        assert!((gain - want).abs() < 1e-6, "got {} want {}", gain, want);
    }

    #[test]
    fn rg_track_mode_prefers_track_tags_when_present() {
        let tags = RgTags {
            track_gain: Some(-3.0),
            track_peak: None,
            album_gain: Some(-6.0),
            album_peak: None,
        };
        let gain = compute_rg_gain(RgMode::Track, &tags);
        let want = 10.0f32.powf(-3.0 / 20.0);
        assert!((gain - want).abs() < 1e-6);
    }

    /// Spawn `push_all` against a full ring nobody drains (dead-callback
    /// scenario) and report whether it returned within ~500 ms.
    fn push_all_returns(state: std::sync::Arc<PlayerState>) -> bool {
        let (mut producer, _consumer) = rtrb::RingBuffer::<f32>::new(8);
        producer.push_entire_slice(&[0.0; 8]).unwrap();
        let handle = thread::spawn(move || push_all(&mut producer, &state, &[0.0; 4]));
        for _ in 0..100 {
            if handle.is_finished() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn push_all_unsticks_on_jump_signal() {
        let state = std::sync::Arc::new(PlayerState::new());
        state.jump_to(0);
        assert!(
            push_all_returns(state),
            "push_all must exit when jump_to_track is set — main joins the \
             producer after setting it, and a dead stream never drains the ring"
        );
    }

    #[test]
    fn push_all_unsticks_on_skip_prev_signal() {
        let state = std::sync::Arc::new(PlayerState::new());
        state.prev();
        assert!(
            push_all_returns(state),
            "push_all must exit when skip_prev is set — main joins the \
             producer after setting it, and a dead stream never drains the ring"
        );
    }

    #[test]
    fn unstick_predicate_fires_on_each_join_signal() {
        let s = PlayerState::new();
        assert!(!producer_should_unstick(&s), "fresh state must not unstick");
        s.quit();
        assert!(producer_should_unstick(&s), "quit must unstick");

        let s = PlayerState::new();
        s.prev();
        assert!(producer_should_unstick(&s), "skip-prev must unstick");

        let s = PlayerState::new();
        s.jump_to(0);
        assert!(producer_should_unstick(&s), "jump must unstick");
    }

    #[test]
    fn push_all_unsticks_on_quit_signal() {
        let state = std::sync::Arc::new(PlayerState::new());
        state.quit();
        assert!(push_all_returns(state), "push_all must exit on quit");
    }

    #[test]
    fn await_consumer_drain_unsticks_promptly_on_jump() {
        // With the drain flag pending and a dead callback, the wait is bounded
        // at 250 ms — but a pending join (jump set) must end it promptly, not
        // ride out the full bound.
        let state = std::sync::Arc::new(PlayerState::new());
        state.reset_consumer_counter.store(true, Ordering::Release);
        state.jump_to(0);
        let handle = thread::spawn(move || await_consumer_drain(&state));
        for _ in 0..24 {
            if handle.is_finished() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            handle.is_finished(),
            "await_consumer_drain must return well before its 250 ms bound \
             when a join-preceding signal is set"
        );
    }

    #[test]
    fn push_all_delivers_full_chunk_when_ring_has_space() {
        let state = PlayerState::new();
        let (mut producer, consumer) = rtrb::RingBuffer::<f32>::new(64);
        push_all(&mut producer, &state, &[1.0; 48]);
        assert_eq!(consumer.slots(), 48);
    }
}

/// DSP-chain integration tests: decode real files through the full producer
/// chain (decode → to-stereo → resample → EQ → effects → ReplayGain →
/// crossfeed → balance → limiter) with the test draining the ring in place of
/// the audio callback. No audio device involved. WAV fixtures are synthesized
/// into a temp dir; compressed fixtures live in tests/fixtures (see
/// generate.sh there).
#[cfg(test)]
mod chain_tests {
    use super::*;
    use crate::track::Track;
    use std::fs::File;
    use symphonia::core::formats::probe::Hint;

    /// The producer's lineup in tests: a fixed list, never edited.
    struct FixedLineup(Vec<Track>);

    impl FixedLineup {
        fn start<T: Clone + Into<Track>>(list: &[T]) -> Pick {
            Pick { index: 0, track: list[0].clone().into(), gen: 0 }
        }

        fn of<T: Clone + Into<Track>>(list: &[T]) -> FixedLineup {
            FixedLineup(list.iter().cloned().map(Into::into).collect())
        }
    }

    impl Lineup for FixedLineup {
        /// Files found unplayable are passed over, as main does.
        fn next_after(&mut self, state: &PlayerState, after: &Pick) -> Option<Pick> {
            let i = (after.index + 1..self.0.len()).find(|&i| !state.is_unplayable(&self.0[i]))?;
            Some(Pick { index: i, track: self.0[i].clone(), gen: 0 })
        }

        fn generation(&self, _: &PlayerState) -> u64 {
            0
        }
    }
    use crate::state::{AfterPlayOut, RgMode};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;

    /// A DoP stream at 176.4 kHz followed by a 176.4 kHz PCM file: the rate
    /// is the same, the mode is not — the stream must be rebuilt, or PCM
    /// would be framed as DoP.
    #[test]
    fn a_mode_change_at_the_same_rate_rebuilds() {
        let dir = std::env::temp_dir().join(format!("keet_mode_change_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pcm_176k.wav");
        write_wav(&path, 176_400, 2, WavFmt::Pcm16, &vec![0.0; 2 * 1764]);
        let state = PlayerState::new();
        state.exclusive.store(true, std::sync::atomic::Ordering::Relaxed);
        *state.exclusive_caps.lock().unwrap() = Some(crate::state::RateCaps { ranges: vec![(44_100, 352_800)], ..Default::default() });
        state.set_stream_mode(crate::dsd::PlayMode::Dop);
        assert_eq!(super::rate_change_for(&state, &path.clone().into(), 176_400), Some((176_400, crate::dsd::PlayMode::Pcm, crate::channels::STEREO.to_vec())));
        state.set_stream_mode(crate::dsd::PlayMode::Pcm);
        assert_eq!(super::rate_change_for(&state, &path.clone().into(), 176_400), None, "same rate, same mode");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A rate change after a short track: the producer asks for it the moment
    /// that track's input ends, while the track is still pending (not heard).
    /// The request must not stand in for the shown track: overwriting it, the
    /// short track was never shown, or the rate-change handler restarted it.
    #[test]
    fn a_rate_change_request_leaves_the_pending_track_to_be_shown() {
        let dir = std::env::temp_dir().join(format!("keet_rate_pending_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str, rate: u32, secs: f32| {
            let path = dir.join(name);
            let s = sine(rate, secs, 440.0, 0.3);
            write_wav(&path, rate, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
            path
        };
        let list = vec![mk("a.wav", 44_100, 1.0), mk("b.wav", 44_100, 0.5), mk("c.wav", 96_000, 0.5)];
        let rate = 44_100u32;
        let state = Arc::new(PlayerState::new());
        state.exclusive.store(true, Ordering::Relaxed);
        *state.exclusive_caps.lock().unwrap() = Some(crate::state::RateCaps { ranges: vec![(44_100, 96_000)], ..Default::default() });
        let cap = crate::state::ring_capacity(rate, 2);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let first = FixedLineup::start(&list);
        *state.producer_pick.lock().unwrap() = Some(first.clone());
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let st = Arc::clone(&state);
        let lineup_list = list.clone();
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) = (crate::eq::EqChain::new(), crate::effects::EffectsChain::new(rate as f32), crate::crossfeed::CrossfeedFilter::new());
            decode_playlist(first, None, &mut FixedLineup::of(&lineup_list), &mut producer, &st, rate, true,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                0, &mut cf, &crate::crossfeed::builtin_presets());
        });
        // A paced consumer until the producer asks for the rate change.
        let t0 = Instant::now();
        while !state.rate_change_needed.load(Ordering::Relaxed) {
            assert!(t0.elapsed() < Duration::from_secs(10), "no rate change asked for");
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            for _ in 0..441 {
                let (Ok(_), Ok(_)) = (consumer.pop(), consumer.pop()) else { break };
                state.samples_played.fetch_add(1, Ordering::Relaxed);
            }
            state.promote_due();
            thread::sleep(Duration::from_millis(10));
        }
        let _ = handle.join();
        assert_eq!(state.rate_change_to.lock().unwrap().as_ref().map(|p| p.index), Some(2), "the rate change is for c");
        assert_eq!(state.reported_pick().map(|p| p.index), Some(0), "a is still shown: b is pending, not overwritten");
        assert_eq!(state.pending_track().map(|p| p.index), Some(1), "b is shown when it plays");
        // Main takes `↑` from here on: b, queued at this rate, is the next.
        state.next();
        assert!(matches!(state.after_play_out(), AfterPlayOut::Play(p) if p.index == 1), "`↑` goes to b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What to press, once that many seconds have played.
    type Press = (f64, fn(&PlayerState));

    /// A producer on a 44.1 kHz track of `secs` with a 96 kHz one after it,
    /// in exclusive mode, until it asks for the rate change.
    fn until_rate_change(tag: &str, secs: f32, repeat: crate::state::RepeatMode, press: Option<Press>) -> Arc<PlayerState> {
        let dir = std::env::temp_dir().join(format!("keet_rate_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str, rate: u32, secs: f32| {
            let path = dir.join(name);
            let s = if secs > 0.0 { sine(rate, secs, 440.0, 0.3) } else { Vec::new() };
            write_wav(&path, rate, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
            path
        };
        let list = vec![mk("a.wav", 44_100, secs), mk("b.wav", 96_000, 0.5)];
        let rate = 44_100u32;
        let state = Arc::new(PlayerState::new());
        state.exclusive.store(true, Ordering::Relaxed);
        state.repeat_mode.store(repeat as u8, Ordering::Relaxed);
        *state.exclusive_caps.lock().unwrap() = Some(crate::state::RateCaps { ranges: vec![(44_100, 96_000)], ..Default::default() });
        let cap = crate::state::ring_capacity(rate, 2);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let (st, first, tracks) = (Arc::clone(&state), FixedLineup::start(&list), list.clone());
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) = (crate::eq::EqChain::new(), crate::effects::EffectsChain::new(rate as f32), crate::crossfeed::CrossfeedFilter::new());
            decode_playlist(first, None, &mut FixedLineup::of(&tracks), &mut producer, &st, rate, true,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                0, &mut cf, &crate::crossfeed::builtin_presets());
        });
        let t0 = Instant::now();
        let (mut played, mut press) = (0usize, press);
        while !state.rate_change_needed.load(Ordering::Relaxed) {
            assert!(t0.elapsed() < Duration::from_secs(10), "no rate change asked for");
            if let Some((_, key)) = press.take_if(|(at, _)| played as f64 >= *at * rate as f64) {
                key(&state);
            }
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            for _ in 0..441 {
                let (Ok(_), Ok(_)) = (consumer.pop(), consumer.pop()) else { break };
                state.samples_played.fetch_add(1, Ordering::Relaxed);
                played += 1;
            }
            state.promote_due();
            thread::sleep(Duration::from_millis(10));
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(state.rate_change_to.lock().unwrap().as_ref().map(|p| p.index), Some(1), "the rate change is for b");
        state
    }

    fn set_repeat(state: &PlayerState, mode: crate::state::RepeatMode) {
        state.repeat_mode.store(mode as u8, Ordering::Relaxed);
    }

    /// Repeat-one before a rate change: the producer has ended, so main
    /// replays the track heard.
    #[test]
    fn repeat_one_pressed_before_a_rate_change_repeats_the_track() {
        use crate::state::RepeatMode;
        let state = until_rate_change("late", 1.0, RepeatMode::Off, None);
        assert!(!state.repeats_before_rate_change(), "repeat is off");
        set_repeat(&state, RepeatMode::One);
        assert!(state.repeats_before_rate_change());
        // Off while the next pass waited to start, then on again.
        let state = until_rate_change("back-on", 2.0, RepeatMode::One, Some((0.5, |s| set_repeat(s, RepeatMode::Off))));
        set_repeat(&state, RepeatMode::One);
        assert!(state.repeats_before_rate_change(), "the track was heard to its end");
    }

    /// `↑` leaves a repeated track whatever the next one's rate: replayed
    /// whenever repeat-one was on, the track could not be left at all.
    #[test]
    fn next_leaves_a_repeated_track_for_one_at_another_rate() {
        use crate::state::RepeatMode;
        let state = until_rate_change("next-mid", 8.0, RepeatMode::One, Some((0.5, |s| s.next())));
        assert!(!state.repeats_before_rate_change(), "pressed in the middle of it");
        let state = until_rate_change("next-late", 2.0, RepeatMode::One, Some((0.5, |s| s.next())));
        assert!(!state.repeats_before_rate_change(), "pressed with the next pass waiting to start");
        let state = until_rate_change("next-after", 1.0, RepeatMode::Off, None);
        set_repeat(&state, RepeatMode::One);
        state.next();
        assert!(!state.repeats_before_rate_change(), "pressed after the rate change was asked for");
    }

    /// A file with no audio is never repeated: it would be opened for ever.
    #[test]
    fn a_track_without_audio_is_not_repeated_before_a_rate_change() {
        let state = until_rate_change("no-audio", 0.0, crate::state::RepeatMode::One, None);
        assert!(!state.repeats_before_rate_change());
    }

    /// `←` and `→` in the last seconds before a rate change: the producer has
    /// ended, and the key did nothing. They act on the track heard, as they do
    /// where the next track needs no other rate.
    #[test]
    fn a_seek_before_a_rate_change_acts_on_the_track_heard() {
        use crate::state::RepeatMode;
        let state = until_rate_change("seek-back", 2.0, RepeatMode::Off, None);
        let heard = state.time_secs();
        state.seek(-1);
        match state.after_play_out() {
            AfterPlayOut::Seek(t) => assert!((t - (heard - 1.0).max(0.0)).abs() < 0.05, "{t} from {heard}"),
            other => panic!("{other:?}: the seek was dropped"),
        }
        assert_eq!(state.after_play_out(), AfterPlayOut::Switch, "taken once");
        state.seek(10);
        assert_eq!(state.after_play_out(), AfterPlayOut::Leave { again: false }, "past its end: on to the next track");
        set_repeat(&state, RepeatMode::One);
        state.seek(10);
        assert_eq!(state.after_play_out(), AfterPlayOut::Repeat, "past the end of a repeated one: once more");
        set_repeat(&state, RepeatMode::Off);
        state.seek(-1);
        state.next();
        assert_eq!(state.after_play_out(), AfterPlayOut::Leave { again: false }, "`↑` leaves the track, whatever else was pressed");
    }

    /// `↑` with a repeat pass queued before a rate change (a short track,
    /// repeat-one switched off since) leaves the track: it played once more.
    #[test]
    fn next_before_a_rate_change_passes_over_a_queued_repeat() {
        use crate::state::RepeatMode;
        // Heard: the second pass. Queued: the third.
        let state = until_rate_change("queued-pass", 1.0, RepeatMode::One, Some((1.6, |s| set_repeat(s, RepeatMode::Off))));
        assert_eq!(state.pending_track().map(|p| p.index), Some(0), "a pass is queued");
        state.next();
        assert_eq!(state.after_play_out(), AfterPlayOut::Leave { again: false }, "on to the track at the other rate");
    }

    /// A rate change and the title on the screen: a track that ended keeps
    /// its title while the output is reopened, so `↑` then is for the track
    /// about to start. One that `↑` left makes way at once, and `↑` once more
    /// is for the track after that.
    #[test]
    fn a_track_left_for_one_at_another_rate_makes_way_at_once() {
        use crate::state::RepeatMode;
        let ended = until_rate_change("ended", 1.0, RepeatMode::Off, None);
        assert_eq!(ended.after_play_out(), AfterPlayOut::Switch, "heard to its end");
        ended.next();
        assert_eq!(ended.after_play_out(), AfterPlayOut::Leave { again: false }, "left in its last seconds");
        let left = until_rate_change("left", 8.0, RepeatMode::Off, Some((0.5, |s| s.next())));
        assert_eq!(left.after_play_out(), AfterPlayOut::Leave { again: false }, "left in the middle");
        left.next();
        assert_eq!(left.after_play_out(), AfterPlayOut::Leave { again: true }, "and the next one too");
    }

    /// The producer over `list` on an exclusive stream at `rate` in `mode`,
    /// until it ends. With `next`, `↑` is pressed once it waits on a server.
    /// The track a rate change is for (index, rate, mode), the frames that
    /// reached the ring, and the state.
    fn run_exclusive(list: &[Track], rate: u32, mode: crate::dsd::PlayMode, next: bool) -> (Option<(usize, u32, crate::dsd::PlayMode)>, usize, Arc<PlayerState>) {
        let state = Arc::new(PlayerState::new());
        state.exclusive.store(true, Ordering::Relaxed);
        *state.exclusive_caps.lock().unwrap() = Some(crate::state::RateCaps { ranges: vec![(44_100, 192_000)], ..Default::default() });
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        state.set_stream_mode(mode);
        let (handle, mut consumer) = spawn_on_output(list, &state, 1 << 18, rate, 0);
        if next {
            until_waiting(&state, &mut consumer);
            state.next();
        }
        let (from, mut samples) = (Instant::now(), 0);
        loop {
            let finished = handle.is_finished();
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            while consumer.pop().is_ok() {
                samples += 1;
            }
            if finished {
                break;
            }
            assert!(from.elapsed() < Duration::from_secs(10), "the producer never ended");
            thread::sleep(Duration::from_millis(1));
        }
        handle.join().unwrap();
        let change = state.rate_change_needed.load(Ordering::Relaxed).then(|| {
            let to = state.rate_change_to.lock().unwrap().as_ref().unwrap().index;
            (to, state.next_track_rate.load(Ordering::Relaxed), *state.next_track_mode.lock().unwrap())
        });
        (change, samples / 2, state)
    }

    fn half_second(tag: &str, rate: u32) -> Track {
        let path = tmp_wav(&format!("half_{tag}_{rate}"));
        let s = sine(rate, 0.5, 440.0, 0.3);
        write_wav(&path, rate, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
        Track::Local(path)
    }

    fn broken_file(tag: &str, ext: &str) -> Track {
        let path = tmp_wav(&format!("broken_{tag}")).with_extension(ext);
        std::fs::write(&path, b"not audio at all").unwrap();
        Track::Local(path)
    }

    /// A file that will not open has no rate to check the one after it by:
    /// that one played at the old rate.
    #[test]
    fn the_track_after_a_broken_one_gets_its_own_rate() {
        use crate::dsd::PlayMode;
        let (a, broken, c) = (half_second("a", 44_100), broken_file("rate", "wav"), half_second("c", 96_000));
        for (what, list, heard) in [("second", vec![a, broken.clone(), c.clone()], 22_050), ("first", vec![broken.clone(), c], 0)] {
            let (change, frames, state) = run_exclusive(&list, 44_100, PlayMode::Pcm, false);
            assert_eq!(change, Some((list.len() - 1, 96_000, PlayMode::Pcm)), "broken {what}");
            assert_eq!(frames, heard, "broken {what}: nothing of the next one at the old rate");
            assert!(state.is_unplayable(&broken));
            // Main moves on with the rate change: told of the track as well,
            // it would count it twice. (The producer's first is not told.)
            assert_eq!(state.track_transition_count.load(Ordering::Relaxed), 0, "broken {what}");
        }
    }

    /// The same with a DSD stream: PCM on it plays as noise at full level.
    #[test]
    fn pcm_after_a_broken_dsd_file_never_reaches_a_dsd_stream() {
        use crate::dsd::PlayMode;
        let list = [broken_file("dsd", "dsf"), half_second("pcm", 176_400)];
        let (change, frames, _) = run_exclusive(&list, 176_400, PlayMode::Dop, false);
        assert_eq!(frames, 0, "PCM frames on a DoP stream");
        assert_eq!(change, Some((1, 176_400, PlayMode::Pcm)));
    }

    /// `↑` while a server's song opens (pressed during the clock change for
    /// it): the one after it played at that song's rate.
    #[test]
    fn next_while_a_track_opens_gives_the_one_after_it_its_own_rate() {
        use crate::dsd::PlayMode;
        let (paths, _) = three_songs("nextrate");
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((1, 20));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let list = [remote[1].clone(), Track::Local(paths[2].clone())];
        let (change, frames, state) = run_exclusive(&list, 96_000, PlayMode::Pcm, true);
        assert_eq!(change, Some((1, 44_100, PlayMode::Pcm)));
        assert_eq!(frames, 0, "nothing of it at the old rate");
        assert!(!state.is_unplayable(&list[0]));
        assert_eq!(state.track_transition_count.load(Ordering::Relaxed), 0, "main moves on with the rate change");
    }

    /// A producer started at `start_at` on a 6 s stereo WAV that holds +0.25
    /// before 3 s and -0.25 from 3 s: anything positive that reaches the
    /// ring was audio from before the start.
    fn start_marked_producer(start_at: Option<f64>) -> (Arc<PlayerState>, rtrb::Consumer<f32>, thread::JoinHandle<()>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("keet_start_at_{}_{}", std::process::id(), NEXT_DIR.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("marked.wav");
        let rate = 48_000u32;
        let s: Vec<f32> = (0..rate as usize * 6).flat_map(|i| { let v = if i < rate as usize * 3 { 0.25 } else { -0.25 }; [v, v] }).collect();
        write_wav(&path, rate, 2, WavFmt::F32, &s);
        let state = Arc::new(PlayerState::new());
        let cap = crate::state::ring_capacity(rate, 2);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (mut producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let st = Arc::clone(&state);
        let list = vec![path];
        let handle = thread::spawn(move || {
            let mut eq_chain = crate::eq::EqChain::new();
            let eq_presets = crate::eq::builtin_presets();
            let mut fx_chain = crate::effects::EffectsChain::new(rate as f32);
            let fx_presets = crate::effects::builtin_presets();
            let mut cf_filter = crate::crossfeed::CrossfeedFilter::new();
            let cf_presets = crate::crossfeed::builtin_presets();
            decode_playlist(
                FixedLineup::start(&list), start_at, &mut FixedLineup::of(&list), &mut producer, &st, rate, false,
                &mut eq_chain, &eq_presets, &mut fx_chain, &fx_presets,
                0, &mut cf_filter, &cf_presets,
            );
        });
        (state, consumer, handle, dir)
    }

    static NEXT_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// The lowest the clock reads over `span` from the moment track info is ready.
    fn lowest_clock_from_ready(state: &PlayerState, span: Duration) -> f64 {
        let t0 = Instant::now();
        while !state.track_info_ready.load(Ordering::Acquire) {
            assert!(t0.elapsed() < Duration::from_secs(10), "no track info");
            thread::sleep(Duration::from_millis(1));
        }
        let ready = Instant::now();
        let mut lowest = f64::MAX;
        while ready.elapsed() < span {
            lowest = lowest.min(state.time_secs());
            thread::sleep(Duration::from_millis(1));
        }
        lowest
    }

    /// A resume (session start, every recovery) starts the producer at the
    /// saved position. Sent as a seek once the track was open, it came after
    /// the producer had pushed the track's start — a running stream played
    /// 2.5–5 ms of it — and the clock read 00:00 until the seek's drain was
    /// done: up to its 250 ms bound with no stream open, as while recovery
    /// waits for a device.
    #[test]
    fn a_producer_started_at_a_position_plays_and_shows_nothing_before_it() {
        // A running stream: 120 frames every 2.5 ms, counting what it plays.
        let (state, mut consumer, handle, dir) = start_marked_producer(Some(3.0));
        let cons_state = Arc::clone(&state);
        let callback = thread::spawn(move || {
            let (mut before, mut after) = (0usize, 0usize);
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(600) {
                cons_state.take_drain_request(|| while consumer.pop().is_ok() {});
                for _ in 0..120 {
                    let (Ok(l), Ok(_)) = (consumer.pop(), consumer.pop()) else { break };
                    if l > 0.0 { before += 1 } else { after += 1 }
                    cons_state.samples_played.fetch_add(1, Ordering::Relaxed);
                }
                thread::sleep(Duration::from_micros(2500));
            }
            (before, after)
        });
        let lowest = lowest_clock_from_ready(&state, Duration::from_millis(400));
        let (before, after) = callback.join().unwrap();
        state.quit();
        let _ = handle.join();
        assert_eq!(before, 0, "{before} frames from before the start were played ({after} after)");
        assert!(after > 0, "nothing played");
        assert!(lowest >= 2.9, "the clock read {lowest:.3} s");

        // No stream open (recovery waiting for its device): nothing drains.
        let (state, _consumer, handle, dir2) = start_marked_producer(Some(3.0));
        let lowest = lowest_clock_from_ready(&state, Duration::from_millis(400));
        state.quit();
        let _ = handle.join();
        assert!(lowest >= 2.9, "with no stream the clock read {lowest:.3} s");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// A start position (a resume, a recovery) and a seek land on the packet
    /// at or before it (26 ms before in a WAV, up to 80 in a FLAC): what came
    /// before it was played, and the clock, set to the position and then to
    /// the packet, stepped back a second (0:19, 0:18, 0:19).
    #[test]
    fn a_track_started_at_a_position_starts_exactly_there() {
        let (state, _consumer, handle, dir) = start_marked_producer(Some(3.01));
        let lowest = lowest_clock_from_ready(&state, Duration::from_millis(400));
        state.quit();
        let _ = handle.join();
        assert!(lowest >= 3.01 - 1e-6, "the clock stepped back to {lowest:.4} s");

        let wav = dir.join("sine.wav");
        let s = sine(44_100, 2.0, 440.0, 0.3);
        write_wav(&wav, 44_100, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
        for (path, at) in [(wav, 1.01), (fixture("sine_lr.flac"), 0.31)] {
            let list = [Track::Local(path.clone())];
            let (whole, _) = run_from(&list, 0, None);
            let (from, _) = run_from(&list, 0, Some(at));
            let first = (at * 44_100.0f64).round() as usize * 2;
            assert_eq!(from.len(), whole.len() - first, "{path:?}: length");
            assert!(from == whole[first..], "{path:?}: other samples");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A seek's new position must be drawn when it lands, not at the next
    /// idle frame (up to 250 ms later): the producer says so as it lands.
    #[test]
    fn a_landed_seek_asks_for_a_frame() {
        let (state, mut consumer, handle, dir) = start_marked_producer(None);
        let cons_state = Arc::clone(&state);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop);
        let callback = thread::spawn(move || {
            while !stop_cb.load(Ordering::Relaxed) {
                cons_state.take_drain_request(|| while consumer.pop().is_ok() {});
                for _ in 0..120 {
                    let (Ok(_), Ok(_)) = (consumer.pop(), consumer.pop()) else { break };
                    cons_state.samples_played.fetch_add(1, Ordering::Relaxed);
                }
                thread::sleep(Duration::from_micros(2500));
            }
        });
        thread::sleep(Duration::from_millis(200));
        let _ = state.take_remote_change();
        state.seek_to_offset(2.0);
        let t0 = Instant::now();
        while state.time_secs() < 2.0 && t0.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(1));
        }
        let asked = state.take_remote_change();
        stop.store(true, Ordering::Relaxed);
        let _ = callback.join();
        state.quit();
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(state.time_secs() >= 2.0, "the seek landed");
        assert!(asked, "a frame was asked for when it landed");
    }

    #[test]
    fn repeat_one_pressed_during_the_last_tracks_tail_repeats_it() {
        let run = run_player("repeat-late-last", &[("a", 3.0)], 0, vec![
            (1.0, Edit::Repeat(crate::state::RepeatMode::One)),
            (4.0, Edit::Repeat(crate::state::RepeatMode::Off)),
        ]);
        assert_eq!(run.played, ["a", "a"], "{run:?}");
        assert_switches(&run, &[3.0]);
    }

    #[test]
    fn repeat_one_pressed_after_the_next_track_opened_repeats_this_one() {
        // a (3 s) is all in the ring at once and b waits open behind it:
        // repeat-one pressed at 1 s applied from b. It is a's now (a twice),
        // and off again at 4 s, in the second pass, lets b follow it.
        let run = run_player("repeat-late", &[("a", 3.0), ("b", 3.0)], 0, vec![
            (1.0, Edit::Repeat(crate::state::RepeatMode::One)),
            (4.0, Edit::Repeat(crate::state::RepeatMode::Off)),
        ]);
        assert_eq!(run.played, ["a", "a", "b"], "{run:?}");
        assert_switches(&run, &[3.0, 6.0]);
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    /// Shift+R goes off, all, one, off: repeat-one passed through in a song's
    /// last seconds is no request to hear it again.
    #[test]
    fn repeat_one_passed_through_late_plays_the_next_song() {
        use crate::state::RepeatMode::{Off, One};
        let run = run_player("repeat-through", &[("a", 3.0), ("b", 1.0)], 0,
            vec![(1.0, Edit::Repeat(One)), (1.5, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert_switches(&run, &[3.0]);
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    #[test]
    fn repeat_one_passed_through_on_the_last_song_changes_nothing() {
        use crate::state::RepeatMode::{Off, One};
        let run = run_player("repeat-through-last", &[("a", 3.0)], 0,
            vec![(1.0, Edit::Repeat(One)), (1.5, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a"], "{run:?}");
        assert!((run.secs - 3.0).abs() < 0.01, "played once, to its end: {run:?}");
        // And a track queued after that still follows it.
        let run = run_player("repeat-through-queue", &[("b", 1.0), ("a", 3.0)], 1,
            vec![(0.5, Edit::Repeat(One)), (1.0, Edit::Repeat(Off)), (1.5, Edit::Queue("b"))]);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    /// The pass after this one opens seconds ahead too: switched off before it
    /// starts, it does not play.
    #[test]
    fn repeat_one_switched_off_ends_with_the_pass_heard() {
        use crate::state::RepeatMode::{Off, One};
        let run = run_player("repeat-off-late", &[("a", 3.0), ("b", 1.0)], 0,
            vec![(f64::NEG_INFINITY, Edit::Repeat(One)), (4.0, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a", "a", "b"], "{run:?}");
        assert_switches(&run, &[3.0, 6.0]);
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    #[test]
    fn repeat_one_passed_through_keeps_the_crossfade() {
        use crate::state::RepeatMode::{Off, One};
        let setup = Setup { crossfade_secs: 1, ..Setup::default() };
        let run = run_player_with("repeat-through-fade", &[("a", 4.0), ("b", 3.0)], 0,
            vec![(1.0, Edit::Repeat(One)), (1.5, Edit::Repeat(Off))], setup);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert_switches(&run, &[3.0]);
        assert!((run.secs - 6.0).abs() < 0.01, "b fades in under a's last second: {run:?}");
    }

    /// A repeat pass starts without a crossfade: the end held back for one is
    /// heard plain, whole, before it.
    #[test]
    fn a_repeat_pass_plays_the_held_tail_first() {
        use crate::state::RepeatMode::{Off, One};
        let setup = Setup { crossfade_secs: 1, ..Setup::default() };
        let run = run_player_with("repeat-fade", &[("a", 3.0)], 0,
            vec![(1.0, Edit::Repeat(One)), (4.0, Edit::Repeat(Off))], setup);
        assert_eq!(run.played, ["a", "a"], "{run:?}");
        assert_switches(&run, &[3.0]);
        assert!((run.secs - 6.0).abs() < 0.01, "both passes whole: {run:?}");
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    /// `↑` leaves a repeated song at any moment: in its last seconds, with
    /// the next pass open already, it started the song again.
    #[test]
    fn next_late_in_a_repeated_song_moves_on() {
        use crate::state::RepeatMode::{Off, One};
        let run = run_player("repeat-skip", &[("a", 3.0), ("b", 1.0)], 0,
            vec![(f64::NEG_INFINITY, Edit::Repeat(One)), (1.0, Edit::Skip), (1.2, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert_eq!(run.jumps, 0, "{run:?}");
        // In its last half-second the next pass is queued already, not heard.
        let run = run_player("repeat-skip-end", &[("a", 2.0), ("b", 2.0)], 0,
            vec![(f64::NEG_INFINITY, Edit::Repeat(One)), (1.7, Edit::Skip), (1.9, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        // Short songs: two passes queued ahead of the one heard.
        let run = run_player("repeat-skip-short", &[("a", 0.5), ("b", 2.0)], 0,
            vec![(f64::NEG_INFINITY, Edit::Repeat(One)), (0.7, Edit::Skip), (0.9, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a", "a", "b"], "{run:?}");
    }

    /// A resume whose track will not open: the saved position was that
    /// track's, and the next one starts at its own beginning (it started at
    /// the broken track's position, or was skipped whole when shorter).
    #[test]
    fn a_resume_position_does_not_pass_to_the_track_after_a_broken_one() {
        let dir = std::env::temp_dir().join(format!("keet_start_at_{}_{}", std::process::id(), NEXT_DIR.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let broken = dir.join("broken.wav");
        std::fs::write(&broken, b"RIFF not a wave at all").unwrap();
        let path = dir.join("marked.wav");
        let rate = 48_000u32;
        let s: Vec<f32> = (0..rate as usize * 6).flat_map(|i| { let v = if i < rate as usize * 3 { 0.25 } else { -0.25 }; [v, v] }).collect();
        write_wav(&path, rate, 2, WavFmt::F32, &s);
        let state = Arc::new(PlayerState::new());
        let cap = crate::state::ring_capacity(rate, 2);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let st = Arc::clone(&state);
        let list = vec![broken, path];
        let handle = thread::spawn(move || {
            let mut eq_chain = crate::eq::EqChain::new();
            let mut fx_chain = crate::effects::EffectsChain::new(rate as f32);
            let mut cf_filter = crate::crossfeed::CrossfeedFilter::new();
            decode_playlist(
                FixedLineup::start(&list), Some(3.0), &mut FixedLineup::of(&list), &mut producer, &st, rate, false,
                &mut eq_chain, &crate::eq::builtin_presets(), &mut fx_chain, &crate::effects::builtin_presets(),
                0, &mut cf_filter, &crate::crossfeed::builtin_presets(),
            );
        });
        let t0 = Instant::now();
        let first = loop {
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            if let Ok(v) = consumer.pop() { break v }
            assert!(t0.elapsed() < Duration::from_secs(10), "nothing reached the ring");
            thread::sleep(Duration::from_millis(1));
        };
        state.quit();
        while consumer.pop().is_ok() {}
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(first > 0.0, "the track after the broken one started at the broken one's 3 s ({first})");
    }

    // ---- WAV synthesis -----------------------------------------------------

    #[derive(Clone, Copy)]
    enum WavFmt {
        Pcm16,
        Pcm24,
        F32,
    }

    fn write_wav(path: &PathBuf, rate: u32, channels: u16, fmt: WavFmt, interleaved: &[f32]) {
        let (tag, bits): (u16, u16) = match fmt {
            WavFmt::Pcm16 => (1, 16),
            WavFmt::Pcm24 => (1, 24),
            WavFmt::F32 => (3, 32),
        };
        let bytes_per = (bits / 8) as u32;
        let mut data: Vec<u8> = Vec::with_capacity(interleaved.len() * bytes_per as usize);
        for &s in interleaved {
            let s = s.clamp(-1.0, 1.0);
            match fmt {
                WavFmt::Pcm16 => {
                    data.extend_from_slice(&((s * 32767.0).round() as i16).to_le_bytes());
                }
                WavFmt::Pcm24 => {
                    let v = (s * 8_388_607.0).round() as i32;
                    data.extend_from_slice(&v.to_le_bytes()[..3]);
                }
                WavFmt::F32 => data.extend_from_slice(&s.to_le_bytes()),
            }
        }
        let block_align = channels as u32 * bytes_per;
        // IEEE-float WAVs carry a `fact` chunk (sample count) per spec.
        let fact_len: u32 = if matches!(fmt, WavFmt::F32) { 12 } else { 0 };
        let mut out: Vec<u8> = Vec::with_capacity(data.len() + 64);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(4 + 24 + fact_len + 8 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * block_align).to_le_bytes());
        out.extend_from_slice(&(block_align as u16).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        if fact_len > 0 {
            out.extend_from_slice(b"fact");
            out.extend_from_slice(&4u32.to_le_bytes());
            out.extend_from_slice(&((interleaved.len() / channels as usize) as u32).to_le_bytes());
        }
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        std::fs::write(path, out).expect("write wav fixture");
    }

    fn sine(rate: u32, secs: f32, freq: f32, amp: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin())
            .collect()
    }

    fn interleave(chs: &[Vec<f32>]) -> Vec<f32> {
        let n = chs[0].len();
        let mut out = Vec::with_capacity(n * chs.len());
        for i in 0..n {
            for ch in chs {
                out.push(ch[i]);
            }
        }
        out
    }

    fn tmp_wav(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("keet_chain_tests");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("{}_{}.wav", name, std::process::id()))
    }

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    // ---- harness -----------------------------------------------------------

    /// Run files through the real producer chain with the test acting as the
    /// audio callback: drain the ring, collect every output sample.
    fn run_chain(paths: &[PathBuf], output_rate: u32, rg: RgMode) -> Vec<f32> {
        run_chain_with(paths, output_rate, rg, 0, false, None)
    }

    /// `run_chain` with the crossfade length (seconds) and resampler quality
    /// exposed, for the tests that exercise track boundaries.
    fn run_chain_with(
        paths: &[PathBuf], output_rate: u32, rg: RgMode, crossfade_secs: u32, hq: bool,
        eq_preset: Option<usize>,
    ) -> Vec<f32> {
        run_chain_state(paths, output_rate, rg, crossfade_secs, hq, eq_preset).0
    }

    /// `run_chain_with`, also returning the player state as the run left it.
    fn run_chain_state(
        paths: &[PathBuf], output_rate: u32, rg: RgMode, crossfade_secs: u32, hq: bool,
        eq_preset: Option<usize>,
    ) -> (Vec<f32>, Arc<PlayerState>) {
        let tracks: Vec<Track> = paths.iter().cloned().map(Into::into).collect();
        run_tracks_state(&tracks, output_rate, rg, crossfade_secs, hq, eq_preset)
    }

    /// `run_chain_state` for any tracks, server songs included.
    fn run_tracks_state(
        paths: &[Track], output_rate: u32, rg: RgMode, crossfade_secs: u32, hq: bool,
        eq_preset: Option<usize>,
    ) -> (Vec<f32>, Arc<PlayerState>) {
        let state = Arc::new(PlayerState::new());
        let cap = 1 << 16;
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.rg_mode.store(rg as u8, Ordering::Relaxed);
        if let Some(width) = WIDE_FOR_TEST.with(|w| w.get()) {
            state.set_ring(&crate::channels::DeviceOrder::Wave.positions(width));
            state.device_channels.store(8, Ordering::Relaxed);
        }
        if let Some(balance) = DOP_MODE_FOR_TEST.with(|m| m.get()) {
            state.set_stream_mode(crate::dsd::PlayMode::Dop);
            state.balance.store(balance, Ordering::Relaxed);
        }
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let st = Arc::clone(&state);
        let list = paths.to_vec();
        let handle = thread::spawn(move || {
            let mut eq_chain = crate::eq::EqChain::new();
            let eq_presets = crate::eq::builtin_presets();
            if let Some(i) = eq_preset {
                eq_chain.load_preset(&eq_presets[i], output_rate as f32);
            }
            let mut fx_chain = crate::effects::EffectsChain::new(output_rate as f32);
            let fx_presets = crate::effects::builtin_presets();
            let mut cf_filter = crate::crossfeed::CrossfeedFilter::new();
            let cf_presets = crate::crossfeed::builtin_presets();
            decode_playlist(
                FixedLineup::start(&list), None, &mut FixedLineup::of(&list), &mut producer, &st, output_rate, hq,
                &mut eq_chain, &eq_presets, &mut fx_chain, &fx_presets,
                crossfade_secs, &mut cf_filter, &cf_presets,
            );
        });
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            while let Ok(s) = consumer.pop() {
                out.push(s);
            }
            if state.producer_done.load(Ordering::Relaxed) && consumer.slots() == 0 {
                break;
            }
            if Instant::now() > deadline {
                state.quit();
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let _ = handle.join();
        if let Ok(mut e) = state.decode_error.lock() {
            if let Some(err) = e.take() {
                panic!("decode error: {}", err.full());
            }
        }
        (out, state)
    }

    /// A DSF test file, channel `c`'s byte `i` = `fill(c, i)` (as stored).
    fn tmp_dsf(name: &str, samples: u64, fill: impl Fn(u32, u64) -> u8) -> PathBuf {
        let p = std::env::temp_dir().join(format!("keet_chain_{name}_{}.dsf", std::process::id()));
        std::fs::write(&p, crate::dsd::dsf::tests::make_dsf(2, 2_822_400, samples, 4096, fill, None)).unwrap();
        p
    }

    /// The payload frames a file decodes to, straight from the decoder.
    fn direct_payload(path: &PathBuf) -> Vec<f32> {
        let mss = MediaSourceStream::new(Box::new(std::fs::File::open(path).unwrap()), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("dsf");
        let mut f = crate::codecs::probe().probe(&hint, mss, Default::default(), Default::default()).unwrap();
        let p = f.default_track(TrackType::Audio).unwrap().codec_params.as_ref().and_then(|c| c.audio()).unwrap().clone();
        let mut d = crate::dsd::decoder::DsdDecoder::with_output(&p, crate::dsd::decoder::DsdOutput::Payload).unwrap();
        let mut out = Vec::new();
        while let Some(pk) = f.next_packet().unwrap() {
            let buf = symphonia::core::codecs::audio::AudioDecoder::decode(&mut d, &pk).unwrap();
            let mut v = vec![0.0f32; buf.samples_interleaved()];
            buf.copy_to_slice_interleaved(&mut v);
            out.extend(v);
        }
        out
    }

    /// `run_chain_state` on a DoP stream (the producer reads the mode).
    fn run_chain_dop(paths: &[PathBuf], eq_preset: Option<usize>, crossfade_secs: u32, balance: i32) -> Vec<f32> {
        DOP_MODE_FOR_TEST.with(|m| m.set(Some(balance)));
        let out = run_chain_state(paths, 176_400, RgMode::Track, crossfade_secs, false, eq_preset).0;
        DOP_MODE_FOR_TEST.with(|m| m.set(None));
        out
    }

    thread_local! {
        /// Set by `run_chain_dop`: the next `run_chain_state` runs on a DoP
        /// stream with this balance.
        static DOP_MODE_FOR_TEST: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn dop_payload_reaches_the_ring_unchanged() {
        let path = tmp_dsf("dop_payload", 4096 * 8 * 6, |c, i| (i as u8).wrapping_mul(31).wrapping_add(c as u8));
        let want = direct_payload(&path);
        let got = run_chain_dop(&[path], Some(1), 3, -20);
        assert_eq!(got.len(), want.len(), "every frame, nothing added or lost");
        assert!(got.iter().zip(&want).all(|(a, b)| a.to_bits() == b.to_bits()), "bit for bit");
    }

    #[test]
    fn a_skip_starts_the_dsd_converter_afresh() {
        // The converter carries across a natural join only: after a skip its
        // filters held the end of audio that was thrown away (a click at the
        // start, as EQ and effects are reset there for the same reason).
        let key = |rate: u32, channels: u32, bass: bool| (rate, Some(crate::dsd::dsd_channels(channels, bass)));
        let stereo = &key(2_822_400, 2, false);
        assert!(super::dsd_carry_fits(stereo, stereo, true, false, false), "a natural join");
        assert!(!super::dsd_carry_fits(stereo, stereo, true, false, true), "after a skip");
        assert!(!super::dsd_carry_fits(stereo, &key(5_644_800, 2, false), true, false, false), "another rate");
        assert!(!super::dsd_carry_fits(&key(2_822_400, 4, false), &key(2_822_400, 4, true), true, false, false), "other speakers");
        assert!(!super::dsd_carry_fits(stereo, stereo, true, true, false), "payload");
        assert!(!super::dsd_carry_fits(stereo, stereo, false, false, false), "not DSD");
    }

    /// Converted DSD is gapless too: the converter's filters carry across the
    /// join, as the resampler does, so a DSD album split into tracks plays
    /// as one stream.
    #[test]
    fn converted_dsd_split_vs_whole() {
        let fill = |c: u32, i: u64| (i as u8).wrapping_mul(13) ^ ((c as u8) << 4);
        let whole = tmp_dsf("pcm_whole", 4096 * 8 * 4, fill);
        let a = tmp_dsf("pcm_a", 4096 * 8 * 2, fill);
        let b = tmp_dsf("pcm_b", 4096 * 8 * 2, move |c, i| fill(c, i + 4096 * 2));
        let split = run_chain(&[a, b], 88_200, RgMode::Off);
        let one = run_chain(&[whole], 88_200, RgMode::Off);
        assert_eq!(split.len(), one.len());
        assert!(max_abs_diff(&split, &one) < 1e-6, "join differs by {}", max_abs_diff(&split, &one));
    }

    /// ...also when the list was edited while the next track waited: the one
    /// opened first took the converter, and the one that played had none.
    #[test]
    fn an_edit_during_the_wait_keeps_the_dsd_converter() {
        /// `stale` follows, until it is open: then `fresh` does.
        struct Edited { stale: Track, fresh: Track, asked: u64 }
        impl Lineup for Edited {
            fn next_after(&mut self, _: &PlayerState, _: &Pick) -> Option<Pick> {
                self.asked += 1;
                let track = [&self.stale, &self.fresh].get(self.asked as usize - 1).copied()?.clone();
                Some(Pick { index: 1, track, gen: self.asked - 1 })
            }
            fn generation(&self, _: &PlayerState) -> u64 {
                self.asked.min(1)
            }
        }
        let fill = |c: u32, i: u64| (i as u8).wrapping_mul(13) ^ ((c as u8) << 4);
        let song = |name: &str, blocks: u64, from: u64| tmp_dsf(name, 4096 * 8 * blocks, move |c, i| fill(c, i + 4096 * from));
        let (a, b) = (song("edit_a", 2, 0), song("edit_b", 2, 2));
        let whole = run_chain(&[song("edit_whole", 4, 0)], 88_200, RgMode::Off);
        let state = Arc::new(PlayerState::new());
        let lineup = Edited { stale: Track::Local(song("edit_stale", 3, 0)), fresh: Track::Local(b), asked: 0 };
        let (handle, mut consumer) = spawn_lineup(FixedLineup::start(&[a]), lineup, &state, 1 << 18, 88_200, 0);
        let mut out = Vec::new();
        while !handle.is_finished() || !consumer.is_empty() {
            while let Ok(s) = consumer.pop() {
                out.push(s);
            }
        }
        handle.join().unwrap();
        assert_eq!(out.len(), whole.len());
        assert!(max_abs_diff(&out, &whole) < 1e-6, "join differs by {}", max_abs_diff(&out, &whole));
    }

    /// `↑` in that wait throws the last track's audio away: the converter that
    /// holds its end must not start the next one with it (a click).
    #[test]
    fn a_skip_during_the_wait_drops_the_dsd_converter() {
        let first = tmp_dsf("skip_a", 2_822_400, |_, i| (i as u8).wrapping_mul(13)); // 1 s: B waits behind it
        let second = tmp_dsf("skip_b", 4096 * 8 * 8, |_, i| (i as u8).wrapping_mul(29));
        let first_of = |list: &[PathBuf]| {
            let list: Vec<Track> = list.iter().cloned().map(Track::Local).collect();
            let state = Arc::new(PlayerState::new());
            let (handle, mut consumer) = spawn_on_output(&list, &state, 1 << 18, 88_200, 0);
            let mut out = Vec::new();
            if list.len() > 1 {
                until(|| state.producer_decoding.lock().unwrap().as_ref().is_some_and(|p| p.index == 1));
                thread::sleep(Duration::from_millis(100)); // opened, and waiting
                state.next();
                // Nothing is read until the key is seen: emptied first, the
                // ring let B start as if A had run out.
                until(|| state.take_drain_request(|| while consumer.pop().is_ok() {}));
            }
            until(|| {
                while let Ok(s) = consumer.pop() {
                    out.push(s);
                }
                out.len() >= 10_000
            });
            let_go(&state, consumer, handle);
            out.truncate(10_000);
            out
        };
        let (alone, after) = (first_of(std::slice::from_ref(&second)), first_of(&[first, second.clone()]));
        assert!(max_abs_diff(&after, &alone) < 1e-6, "the last track is in the next one's start ({})", max_abs_diff(&after, &alone));
    }

    #[test]
    fn dop_split_vs_whole() {
        let fill = |c: u32, i: u64| (i as u8).wrapping_mul(7) ^ (c as u8);
        let whole = tmp_dsf("dop_whole", 4096 * 8 * 4, fill);
        let a = tmp_dsf("dop_a", 4096 * 8 * 2, fill);
        let b = tmp_dsf("dop_b", 4096 * 8 * 2, move |c, i| fill(c, i + 4096 * 2));
        let split = run_chain_dop(&[a, b], None, 0, 0);
        let one = run_chain_dop(&[whole], None, 0, 0);
        assert_eq!(split.len(), one.len());
        assert!(split.iter().zip(&one).all(|(x, y)| x.to_bits() == y.to_bits()), "a split DoP stream plays as the whole");
    }

    thread_local! {
        /// Set by `run_chain_wide`: the next `run_chain_state` runs on a ring
        /// this many channels wide.
        static WIDE_FOR_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    fn run_chain_wide(paths: &[PathBuf], rate: u32, width: usize) -> Vec<f32> {
        WIDE_FOR_TEST.with(|w| w.set(Some(width)));
        let out = run_chain_state(paths, rate, RgMode::Off, 0, false, None).0;
        WIDE_FOR_TEST.with(|w| w.set(None));
        out
    }

    /// Six channels, each its own ramp (channel c, frame i = c/10 + i/1e5).
    fn six_channel_wav(name: &str, frames: usize, rate: u32) -> (PathBuf, Vec<f32>) {
        let data: Vec<f32> = (0..frames).flat_map(|i| (0..6).map(move |c| c as f32 / 10.0 + i as f32 / 100_000.0)).collect();
        let p = tmp_wav(name);
        write_wav(&p, rate, 6, WavFmt::F32, &data);
        (p, data)
    }

    #[test]
    fn a_six_channel_wav_fills_a_six_wide_ring() {
        let (p, data) = six_channel_wav("wide6", 4800, 48_000);
        let out = run_chain_wide(&[p], 48_000, 6);
        assert_eq!(out.len(), data.len(), "six wide, every frame");
        assert!(out.iter().zip(&data).all(|(a, b)| a.to_bits() == b.to_bits()), "sample-exact with everything off");
    }

    #[test]
    fn the_channel_id_file_plays_each_burst_in_its_own_channel() {
        let out = run_chain_wide(&[fixture("channel_id_7_1.flac")], 48_000, 8);
        assert_eq!(out.len(), 8 * 48_000 * 8, "8 s, 8 channels wide");
        for burst in 0..8 {
            // The middle of the burst: the energy per channel.
            let frames = burst * 48_000 + 10_000..burst * 48_000 + 30_000;
            let energy: Vec<f32> = (0..8).map(|c| frames.clone().map(|f| out[f * 8 + c].powi(2)).sum()).collect();
            let loudest = (0..8).max_by(|&a, &b| energy[a].total_cmp(&energy[b])).unwrap();
            assert_eq!(loudest, burst, "burst {burst}: {energy:?}");
            assert!(energy.iter().enumerate().all(|(c, &e)| c == burst || e == 0.0), "only its channel");
        }
    }

    #[test]
    fn a_stereo_ring_still_downmixes_six_channels() {
        let (p, _) = six_channel_wav("wide6_down", 4800, 48_000);
        let out = run_chain_wide(&[p], 48_000, 2);
        assert_eq!(out.len(), 4800 * 2, "stereo, as today");
    }

    #[test]
    fn a_change_of_width_rebuilds_the_stream() {
        let (six, _) = six_channel_wav("width_six", 480, 48_000);
        let stereo = tmp_wav("width_stereo");
        write_wav(&stereo, 48_000, 2, WavFmt::F32, &vec![0.0; 960]);
        let state = PlayerState::new();
        state.device_channels.store(8, std::sync::atomic::Ordering::Relaxed);
        state.set_ring(&crate::channels::DeviceOrder::Wave.positions(6));
        // Shared mode too: an 8-channel device in shared mode is just as wide.
        assert_eq!(super::rate_change_for(&state, &stereo.clone().into(), 48_000).map(|c| c.2.len()), Some(2));
        assert_eq!(super::rate_change_for(&state, &six.clone().into(), 48_000), None, "same layout, same rate");
        state.set_ring(&crate::channels::STEREO);
        assert_eq!(super::rate_change_for(&state, &six.clone().into(), 48_000).map(|c| c.2.len()), Some(6));
    }

    // ---- analysis ----------------------------------------------------------

    fn channels(out: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let l = out.iter().step_by(2).copied().collect();
        let r = out.iter().skip(1).step_by(2).copied().collect();
        (l, r)
    }

    /// Goertzel amplitude of a tone, measured over the middle of the signal
    /// (away from edge transients). The window is trimmed to a whole number
    /// of cycles of the target frequency — an off-bin tone suffers up to
    /// ~3.9 dB of rectangular-window scalloping loss, which read as a fake
    /// 17% level drop in the resampler test before this trim.
    fn tone_amplitude(samples: &[f32], rate: f32, freq: f32) -> f32 {
        let total = samples.len();
        assert!(total > 8192, "not enough samples to analyze: {}", total);
        let win = &samples[2048..total - 2048];
        let cycles = (freq as f64 * win.len() as f64 / rate as f64).floor();
        let n = ((cycles * rate as f64 / freq as f64).round() as usize).min(win.len());
        let win = &win[..n];
        let n = n as f64;
        let k = cycles;
        let w = 2.0 * std::f64::consts::PI * k / n;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for &x in win {
            let s0 = x as f64 + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
        (2.0 * power.max(0.0).sqrt() / n) as f32
    }

    // ---- tests ---------------------------------------------------------

    #[test]
    fn chain_preserves_stereo_identity_pitch_amplitude_and_duration() {
        let path = tmp_wav("stereo");
        let l = sine(44100, 1.0, 440.0, 0.5);
        let r = sine(44100, 1.0, 1000.0, 0.5);
        write_wav(&path, 44100, 2, WavFmt::Pcm16, &interleave(&[l, r]));
        let out = run_chain(&[path], 44100, RgMode::Off);
        let frames = out.len() / 2;
        assert!((frames as i64 - 44100).unsigned_abs() < 1024, "duration: {} frames", frames);
        let (l, r) = channels(&out);
        assert!((tone_amplitude(&l, 44100.0, 440.0) - 0.5).abs() < 0.05, "L tone level");
        assert!(tone_amplitude(&l, 44100.0, 1000.0) < 0.05, "R leaked into L");
        assert!((tone_amplitude(&r, 44100.0, 1000.0) - 0.5).abs() < 0.05, "R tone level");
        assert!(tone_amplitude(&r, 44100.0, 440.0) < 0.05, "L leaked into R");
    }

    #[test]
    fn chain_plays_mono_at_correct_speed_into_both_channels() {
        // The historical bug: mono played at 2x speed (interleave assumed
        // stereo). Duration alone catches it — 1 s of mono must come out as
        // ~44100 stereo frames, not ~22050.
        let path = tmp_wav("mono");
        write_wav(&path, 44100, 1, WavFmt::Pcm16, &sine(44100, 1.0, 440.0, 0.5));
        let out = run_chain(&[path], 44100, RgMode::Off);
        let frames = out.len() / 2;
        assert!((frames as i64 - 44100).unsigned_abs() < 1024, "duration: {} frames", frames);
        let (l, r) = channels(&out);
        assert!((tone_amplitude(&l, 44100.0, 440.0) - 0.5).abs() < 0.05);
        let max_diff = l.iter().zip(&r).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_diff < 1e-3, "mono must duplicate identically: max L-R diff {}", max_diff);
    }

    #[test]
    fn chain_resamples_preserving_duration_and_pitch() {
        // 44.1 kHz file on a 48 kHz output: engages the resampler including
        // its EOF flush (the class that appended ~23 ms of silence).
        let path = tmp_wav("resample");
        let l = sine(44100, 1.0, 440.0, 0.5);
        let r = sine(44100, 1.0, 1000.0, 0.5);
        write_wav(&path, 44100, 2, WavFmt::Pcm16, &interleave(&[l, r]));
        let out = run_chain(&[path], 48000, RgMode::Off);
        let frames = out.len() / 2;
        assert!(
            (frames as i64 - 48000).unsigned_abs() < 1500,
            "resampled duration: {} frames (want ~48000)",
            frames
        );
        let (l, r) = channels(&out);
        let al = tone_amplitude(&l, 48000.0, 440.0);
        let ar = tone_amplitude(&r, 48000.0, 1000.0);
        assert!((al - 0.5).abs() < 0.06, "440 Hz level through resampler: {}", al);
        assert!((ar - 0.5).abs() < 0.06, "1000 Hz level through resampler: {}", ar);
    }

    #[test]
    fn chain_decodes_24bit_and_float_wavs() {
        // The convert_samples fallthrough class: non-16-bit sources used to
        // produce silence or clicks.
        for (name, fmt) in [("s24", WavFmt::Pcm24), ("f32", WavFmt::F32)] {
            let path = tmp_wav(name);
            write_wav(&path, 44100, 1, fmt, &sine(44100, 1.0, 440.0, 0.5));
            let out = run_chain(&[path], 44100, RgMode::Off);
            let frames = out.len() / 2;
            assert!((frames as i64 - 44100).unsigned_abs() < 1024, "{}: {} frames", name, frames);
            let (l, _) = channels(&out);
            let amp = tone_amplitude(&l, 44100.0, 440.0);
            assert!((amp - 0.5).abs() < 0.05, "{}: tone level {}", name, amp);
        }
    }

    #[test]
    fn chain_downmixes_5_1_itu_style() {
        // SMPTE order FL FR FC LFE BL BR. FL carries 440, FC carries 1000,
        // LFE carries 330 (must be DROPPED). Expect: L = 440 at full level +
        // 1000 at -3 dB; R = 1000 at -3 dB only; 330 nowhere.
        let rate = 44100;
        let silent = vec![0.0f32; rate as usize];
        let chs = [
            sine(rate, 1.0, 440.0, 0.4),  // FL
            silent.clone(),                // FR
            sine(rate, 1.0, 1000.0, 0.4), // FC
            sine(rate, 1.0, 330.0, 0.8),  // LFE
            silent.clone(),                // BL
            silent,                        // BR
        ];
        let path = tmp_wav("five_one");
        write_wav(&path, rate, 6, WavFmt::Pcm16, &interleave(&chs));
        let out = run_chain(&[path], rate, RgMode::Off);
        let (l, r) = channels(&out);
        let g = std::f32::consts::FRAC_1_SQRT_2;
        assert!((tone_amplitude(&l, 44100.0, 440.0) - 0.4).abs() < 0.05, "FL into L");
        assert!(tone_amplitude(&r, 44100.0, 440.0) < 0.05, "FL must not reach R");
        assert!((tone_amplitude(&l, 44100.0, 1000.0) - 0.4 * g).abs() < 0.05, "center at -3 dB into L");
        assert!((tone_amplitude(&r, 44100.0, 1000.0) - 0.4 * g).abs() < 0.05, "center at -3 dB into R");
        assert!(tone_amplitude(&l, 44100.0, 330.0) < 0.05, "LFE must be dropped (L)");
        assert!(tone_amplitude(&r, 44100.0, 330.0) < 0.05, "LFE must be dropped (R)");
    }

    #[test]
    fn chain_decodes_flac_fixture_losslessly() {
        let out = run_chain(&[fixture("sine_lr.flac")], 44100, RgMode::Off);
        let frames = out.len() / 2;
        assert!((frames as i64 - 44100).unsigned_abs() < 1024, "duration: {} frames", frames);
        let (l, r) = channels(&out);
        assert!((tone_amplitude(&l, 44100.0, 440.0) - 0.5).abs() < 0.05);
        assert!(tone_amplitude(&l, 44100.0, 1000.0) < 0.05);
        assert!((tone_amplitude(&r, 44100.0, 1000.0) - 0.5).abs() < 0.05);
        assert!(tone_amplitude(&r, 44100.0, 440.0) < 0.05);
    }

    #[test]
    fn chain_decodes_mp3_fixture_within_lossy_tolerances() {
        // MP3 has encoder delay/padding, so duration is loose; joint stereo
        // and psychoacoustics smear levels a little.
        let out = run_chain(&[fixture("sine_lr.mp3")], 44100, RgMode::Off);
        let frames = out.len() / 2;
        assert!(
            (frames as i64 - 44100).unsigned_abs() < 4410,
            "mp3 duration: {} frames (want 44100 +/- 10%)",
            frames
        );
        let (l, r) = channels(&out);
        assert!(tone_amplitude(&l, 44100.0, 440.0) > 0.35, "L tone survived encoding");
        assert!(tone_amplitude(&l, 44100.0, 1000.0) < 0.1, "stereo separation");
        assert!(tone_amplitude(&r, 44100.0, 1000.0) > 0.35, "R tone survived encoding");
    }

    #[test]
    fn a_damaged_packet_is_skipped_and_only_a_long_run_ends_the_track() {
        use symphonia::core::errors::Error;
        // symphonia's readers resync past most damage on their own (FLAC
        // drops the frame, MP3 decodes through it), so this is the rule for
        // the errors that do surface.
        assert!(skip_bad_packet(&Error::DecodeError("bad frame"), 0));
        assert!(skip_bad_packet(&Error::DecodeError("bad frame"), MAX_BAD_PACKETS - 1));
        assert!(!skip_bad_packet(&Error::DecodeError("bad frame"), MAX_BAD_PACKETS));
        let io = Error::IoError(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof"));
        assert!(!skip_bad_packet(&io, 0), "an I/O error is the end, not damage");
    }

    #[test]
    fn lossy_tracks_report_no_bit_depth() {
        let (_, aac) = run_chain_state(&[fixture("sine_aac_editlist.m4a")], 44100, RgMode::Off, 0, false, None);
        assert_eq!(aac.bits_per_sample.load(Ordering::Relaxed), 0, "AAC has no bit depth");
        let (_, flac) = run_chain_state(&[fixture("sine_lr.flac")], 44100, RgMode::Off, 0, false, None);
        assert_eq!(flac.bits_per_sample.load(Ordering::Relaxed), 16);
    }

    #[test]
    fn turning_the_eq_on_mid_signal_fades_in_through_the_real_chain() {
        // A stage only runs while it is on, so one that was off never became
        // "live" and switched on with a step — the commonest case (Flat to a
        // preset) was the one left unfaded. Through apply_chain_and_push, as
        // the producer runs it.
        let state = PlayerState::new();
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(1 << 16);
        let mut eq = crate::eq::EqChain::new();
        let mut fx = crate::effects::EffectsChain::new(48000.0);
        let mut cf = crate::crossfeed::CrossfeedFilter::new();
        let mut bufs = ChainBufs::with_capacity(4096);
        let mut pos = 0usize;
        let tone = |i: usize| 0.4 * (2.0 * std::f32::consts::PI * 55.0 * i as f32 / 48000.0).sin();
        let mut chunk = |eq: &mut crate::eq::EqChain, producer: &mut Producer<f32>, start: usize| {
            let input: Vec<f32> = (start..start + 1024).flat_map(|i| [tone(i), tone(i)]).collect();
            apply_chain_and_push(&input, producer, &state, eq, &mut fx, &mut cf, 1.0, None, &mut pos, 0, None, &mut bufs);
        };
        chunk(&mut eq, &mut producer, 0); // EQ off: passes untouched
        let boost = crate::eq::builtin_presets().into_iter().find(|p| p.name == "Bass Boost").unwrap();
        eq.load_preset(&boost, 48000.0);
        chunk(&mut eq, &mut producer, 1024);
        let mut out = Vec::new();
        while let Ok(s) = consumer.pop() {
            out.push(s);
        }
        // The first sample after the switch is still the dry signal (the fade
        // starts at the old setting), not the boosted one.
        let (before, after) = (out[2 * 1023], out[2 * 1024]);
        assert!((after - tone(1024)).abs() < 1e-3, "jumped to {after}, dry is {}", tone(1024));
        assert!((after - before).abs() < 0.01, "step of {}", (after - before).abs());
    }

    #[test]
    fn a_balance_change_moves_without_a_step() {
        let state = PlayerState::new(); // 44.1 kHz
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(1 << 16);
        let mut eq = crate::eq::EqChain::new();
        let mut fx = crate::effects::EffectsChain::new(44100.0);
        let mut cf = crate::crossfeed::CrossfeedFilter::new();
        let mut pos = 0usize;
        // Off, one key press, off again: a new track's buffers each time (a
        // press can land on a gapless join).
        for balance in [0, -5, 0] {
            state.balance.store(balance, Ordering::Relaxed);
            apply_chain_and_push(&[0.5; 2048], &mut producer, &state, &mut eq, &mut fx, &mut cf, 1.0, None, &mut pos, 0, None, &mut ChainBufs::with_capacity(0));
        }
        let right: Vec<f32> = std::iter::from_fn(|| consumer.pop().ok()).skip(1).step_by(2).collect();
        assert_eq!((right[1023], right[2047], right[3071]), (0.5, 0.5 * 0.95, 0.5));
        let step = right.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(step < 0.001, "a step of {step}");
    }

    #[test]
    fn a_nan_sample_engages_the_limiter_instead_of_reading_as_silence() {
        assert_eq!(chain_peak(&[0.1, -0.2]), 0.2);
        assert!(chain_peak(&[0.1, f32::NAN, 0.0]).is_infinite());
        assert!(chain_peak(&[f32::INFINITY]).is_infinite());
        let fx = crate::effects::EffectsChain::new(48000.0);
        assert!(fx.limiter_engaged(chain_peak(&[0.0, f32::NAN])));
    }

    #[test]
    fn the_producer_sizes_the_ring_from_the_ring_not_from_state() {
        // A reopen at another rate that FAILED stored the new rate's size on
        // state but kept the old ring; with a smaller size on state,
        // `ring_capacity - producer.slots()` underflowed (a panic in debug, a
        // wrapped clock and buffer level in release).
        let state = Arc::new(PlayerState::new());
        state.ring_capacity.store(1024, Ordering::Relaxed); // the lie
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(1 << 16);
        let st = Arc::clone(&state);
        let list = vec![fixture("sine_lr.flac")];
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) = (
                crate::eq::EqChain::new(),
                crate::effects::EffectsChain::new(44100.0),
                crate::crossfeed::CrossfeedFilter::new(),
            );
            decode_playlist(
                FixedLineup::start(&list), None, &mut FixedLineup::of(&list), &mut producer, &st, 44100, false,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                0, &mut cf, &crate::crossfeed::builtin_presets(),
            );
        });
        let mut got = 0usize;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !(state.producer_done.load(Ordering::Relaxed) && consumer.slots() == 0) && Instant::now() < deadline {
            while consumer.pop().is_ok() {
                got += 1;
            }
            thread::sleep(Duration::from_millis(1));
        }
        state.quit();
        assert!(handle.join().is_ok(), "the producer panicked");
        assert!(got > 44100, "only {got} samples came out");
    }

    #[test]
    fn chain_applies_replaygain_track_gain() {
        // Fixture is tagged REPLAYGAIN_TRACK_GAIN=-6.02 dB: 0.5 amplitude in,
        // ~0.25 out when rg-mode is Track.
        let out = run_chain(&[fixture("sine_lr_rg.flac")], 44100, RgMode::Track);
        let (l, _) = channels(&out);
        let amp = tone_amplitude(&l, 44100.0, 440.0);
        assert!((amp - 0.25).abs() < 0.04, "rg-adjusted level: {} (want ~0.25)", amp);
    }

    #[test]
    fn chain_applies_replaygain_from_id3v2_on_an_mp3_that_also_has_id3v1() {
        // ReplayGain sits in the leading ID3v2 (TXXX); the trailing ID3v1 has
        // none. Reading only symphonia's oldest metadata block (the ID3v1)
        // played the file at full level.
        let out = run_chain(&[fixture("sine_lr_id3v1v2.mp3")], 44100, RgMode::Track);
        let (l, _) = channels(&out);
        let amp = tone_amplitude(&l, 44100.0, 440.0);
        assert!((amp - 0.25).abs() < 0.05, "rg-adjusted level: {amp} (want ~0.25)");
    }

    #[test]
    fn chain_applies_replaygain_to_resampler_flush_tail() {
        // 44.1 kHz RG-tagged file on a 48 kHz output engages the resampler's
        // EOF flush. The flush used to push raw resampled samples straight to
        // the ring — skipping EQ/FX/ReplayGain/crossfeed/balance — so the last
        // ~20 ms of every resampled track stepped back up to unprocessed level
        // (+6 dB here: 0.5 instead of 0.25).
        let out = run_chain(&[fixture("sine_lr_rg.flac")], 48000, RgMode::Track);
        assert!(out.len() > 2048, "not enough output to inspect: {}", out.len());
        let tail = &out[out.len() - 600..];
        let peak = tail.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(
            peak < 0.35,
            "flush tail must be ReplayGain-attenuated (~0.25 peak), got {peak}"
        );
    }

    #[test]
    fn crossfade_overlaps_the_tail_instead_of_replaying_it() {
        // A (440 Hz) and B (1 kHz), 2 s each, 1 s crossfade. A true overlap is
        // 3 s long: A alone, then A fading under B, then B alone. The old code
        // pushed A in full and then mixed A's last second under B again — 4 s,
        // with A audible a second time inside B.
        let (a, b) = (tmp_wav("xfade_a"), tmp_wav("xfade_b"));
        let sa = sine(44100, 2.0, 440.0, 0.5);
        let sb = sine(44100, 2.0, 1000.0, 0.5);
        write_wav(&a, 44100, 2, WavFmt::Pcm16, &interleave(&[sa.clone(), sa]));
        write_wav(&b, 44100, 2, WavFmt::Pcm16, &interleave(&[sb.clone(), sb]));
        let out = run_chain_with(&[a, b], 44100, RgMode::Off, 1, false, None);
        let (l, _) = channels(&out);
        assert_eq!(l.len(), 132_300, "3 s of output for 2 s + 2 s with a 1 s overlap");
        // After the overlap only B remains: A must not come back.
        let after = &l[88_200..132_300];
        assert!(tone_amplitude(after, 44100.0, 440.0) < 0.01, "A replayed after the crossfade");
        assert!(tone_amplitude(after, 44100.0, 1000.0) > 0.4, "B missing after the crossfade");
        // Before the overlap only A plays.
        let before = &l[..44_100];
        assert!(tone_amplitude(before, 44100.0, 1000.0) < 0.01, "B leaked before the crossfade");
    }

    #[test]
    fn crossfade_tail_is_played_when_no_track_follows() {
        // With crossfade on, the last N seconds are held back to be mixed into
        // the next track. On the last track nothing follows, and the held tail
        // must still reach the output rather than being dropped.
        let a = tmp_wav("xfade_last");
        let sa = sine(44100, 2.0, 440.0, 0.5);
        write_wav(&a, 44100, 2, WavFmt::Pcm16, &interleave(&[sa.clone(), sa]));
        let out = run_chain_with(&[a], 44100, RgMode::Off, 1, false, None);
        assert_eq!(out.len() / 2, 88_200, "the whole track, tail included");
    }

    /// Split one continuous signal into two files at `split` frames, run both
    /// and the unsplit original through the chain, and return (split, whole).
    fn split_vs_whole(
        tag: &str, full: &[f32], split: usize, src_rate: u32, out_rate: u32, hq: bool,
        eq_preset: Option<usize>,
    ) -> (Vec<f32>, Vec<f32>) {
        let (h1, h2) = full.split_at(split);
        let (a, b, w) = (
            tmp_wav(&format!("{tag}_a")), tmp_wav(&format!("{tag}_b")), tmp_wav(&format!("{tag}_w")),
        );
        write_wav(&a, src_rate, 2, WavFmt::F32, &interleave(&[h1.to_vec(), h1.to_vec()]));
        write_wav(&b, src_rate, 2, WavFmt::F32, &interleave(&[h2.to_vec(), h2.to_vec()]));
        write_wav(&w, src_rate, 2, WavFmt::F32, &interleave(&[full.to_vec(), full.to_vec()]));
        let split_out = run_chain_with(&[a, b], out_rate, RgMode::Off, 0, hq, eq_preset);
        let whole_out = run_chain_with(&[w], out_rate, RgMode::Off, 0, hq, eq_preset);
        (split_out, whole_out)
    }

    fn max_abs_diff(x: &[f32], y: &[f32]) -> f32 {
        x.iter().zip(y).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()))
    }

    fn assert_gapless_resampled(hq: bool) {
        // A continuous sine cut mid-cycle, 44.1 kHz source on a 48 kHz output.
        // Gapless means the join is inaudible: the split playback must match
        // the unsplit file sample for sample. A fresh resampler per track put
        // its start-up delay (tens to a hundred-odd frames of near-silence) at
        // every boundary.
        let full = sine(44100, 2.0, 441.0, 0.5);
        let (split, whole) =
            split_vs_whole(&format!("gapless_{hq}"), &full, 44100 + 123, 44100, 48000, hq, None);
        assert_eq!(split.len(), whole.len(), "hq={hq}: split playback is a different length");
        let err = max_abs_diff(&split, &whole);
        assert!(err < 1e-4, "hq={hq}: split differs from whole by {err} at the join");
    }

    #[test]
    fn gapless_join_survives_resampling() {
        assert_gapless_resampled(false);
    }

    #[test]
    fn gapless_join_survives_hq_resampling() {
        assert_gapless_resampled(true);
    }

    #[test]
    fn eq_state_carries_across_a_gapless_boundary() {
        // Same rate (no resampler), bass-boost EQ on a 60 Hz tone. Resetting
        // the biquads at the track change restarted them from zero state — a
        // step in the output exactly at the join.
        let full = sine(44100, 2.0, 60.0, 0.4);
        let (split, whole) = split_vs_whole("eq_join", &full, 44100 + 300, 44100, 44100, false, Some(1));
        assert_eq!(split.len(), whole.len());
        let err = max_abs_diff(&split, &whole);
        assert!(err < 1e-4, "EQ output steps by {err} at the track change");
    }

    #[test]
    fn resampler_tail_is_flushed_when_no_input_is_left_over() {
        // A track whose length is an exact multiple of the 1024-frame chunk
        // leaves nothing in `pending` at EOF. The flush was skipped then, so
        // the resampler's delay line — the real last few ms — was dropped.
        // One frame longer must yield roughly one output frame more, not one
        // plus the whole delay line.
        let n = 43 * 1024;
        let run = |frames: usize, tag: &str| {
            let p = tmp_wav(tag);
            let s = sine(44100, frames as f32 / 44100.0, 441.0, 0.5);
            let s = s[..frames].to_vec();
            write_wav(&p, 44100, 2, WavFmt::F32, &interleave(&[s.clone(), s]));
            run_chain_with(&[p], 48000, RgMode::Off, 0, false, None).len() / 2
        };
        let exact = run(n, "flush_exact");
        let plus_one = run(n + 1, "flush_plus1");
        let d = plus_one as i64 - exact as i64;
        assert!((0..=2).contains(&d), "one extra input frame changed the output by {d} frames");
    }

    /// A harness closer to the real callback than `run_chain`: it consumes at a
    /// fixed multiple of real time (so the producer runs a full ring ahead, as
    /// in playback), advances `samples_played`, honours drain requests, and
    /// fires `seeks` — (seconds of audio consumed, relative seek) — on cue.
    fn run_chain_paced(paths: &[PathBuf], rate: u32, seeks: &[(f64, i64)]) -> Vec<f32> {
        // Faster than real time, but not by so much that the producer's own
        // real-time waits (its 20 ms full-ring sleep, the 250 ms drain wait)
        // turn into seconds of audio, or that a slow runner's debug build
        // (what CI runs) falls behind: at 10x a CI runner's oversleeping
        // decided the outcome, and 4x still failed now and then on slow cores.
        const SPEEDUP: f64 = 2.0;
        let state = Arc::new(PlayerState::new());
        let cap = crate::state::ring_capacity(rate, 2);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let st = Arc::clone(&state);
        let list = paths.to_vec();
        let handle = thread::spawn(move || {
            let mut eq_chain = crate::eq::EqChain::new();
            let eq_presets = crate::eq::builtin_presets();
            let mut fx_chain = crate::effects::EffectsChain::new(rate as f32);
            let fx_presets = crate::effects::builtin_presets();
            let mut cf_filter = crate::crossfeed::CrossfeedFilter::new();
            let cf_presets = crate::crossfeed::builtin_presets();
            decode_playlist(
                FixedLineup::start(&list), None, &mut FixedLineup::of(&list), &mut producer, &st, rate, false,
                &mut eq_chain, &eq_presets, &mut fx_chain, &fx_presets,
                0, &mut cf_filter, &cf_presets,
            );
        });
        let mut out = Vec::new();
        let mut next_seek = 0;
        let mut last = Instant::now();
        let deadline = last + Duration::from_secs(30);
        let mut due = 0.0;
        loop {
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            let played_frames = out.len() / 2;
            if next_seek < seeks.len() && played_frames as f64 >= seeks[next_seek].0 * rate as f64 {
                state.seek(seeks[next_seek].1);
                next_seek += 1;
            }
            // What a pass plays, and time lost to a stall (a loaded CI runner)
            // is lost, as at a real callback. Made up for in one go, it went
            // straight through the next seek point, or played a second of
            // the audio a seek just made was about to drop.
            let now = Instant::now();
            due += (now - last).min(Duration::from_millis(20)).as_secs_f64() * rate as f64 * SPEEDUP;
            last = now;
            let mut frames = due as usize;
            due -= frames as f64;
            // Never past the next seek point, so each goes in on time.
            if let Some(&(at, _)) = seeks.get(next_seek) {
                // Rounded UP, as the trigger above compares: rounded down,
                // 0.7 s at 44.1 kHz (30869.999… frames) capped play one frame
                // short of the trigger and the test stalled to its timeout.
                let seek_frame = (at * rate as f64).ceil() as usize;
                frames = frames.min(seek_frame.saturating_sub(played_frames));
            }
            state.buffer_level.store(consumer.slots(), Ordering::Relaxed);
            while frames > 0 {
                let (Ok(l), Ok(r)) = (consumer.pop(), consumer.pop()) else { break };
                out.push(l);
                out.push(r);
                state.samples_played.fetch_add(1, Ordering::Relaxed);
                frames -= 1;
            }
            if state.producer_done.load(Ordering::Relaxed) && consumer.slots() == 0 {
                break;
            }
            if Instant::now() > deadline {
                state.quit();
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let _ = handle.join();
        out
    }

    fn secs(out: &[f32], rate: u32) -> f64 {
        out.len() as f64 / 2.0 / rate as f64
    }

    #[test]
    fn a_seek_into_a_later_link_of_a_chained_ogg_lands_there() {
        // chained.ogg: 1 s of 440 Hz, then a second link of 1 kHz. The
        // demuxer seeks within ONE link, so a target in the second link (1.2 s)
        // was handed to the first, which cannot reach it.
        let out = run_chain_paced(&[fixture("chained.ogg")], 44100, &[(0.2, 1)]);
        let t = secs(&out, 44100);
        assert!((0.8..1.3).contains(&t), "expected ~0.2 s + the last 0.8 s, got {t:.2} s");
        let (l, _) = channels(&out);
        let after = &l[l.len() - 22_050..];
        assert!(tone_amplitude(after, 44100.0, 1000.0) > 0.3, "not in the second link after the seek");
        assert!(tone_amplitude(after, 44100.0, 440.0) < 0.05, "still in the first link");
    }

    #[test]
    fn a_seek_back_into_an_earlier_link_of_a_chained_ogg_lands_there() {
        // Twelve links (440 Hz / 1 kHz alternating, 1 s each), far longer than
        // the ring, so the producer is still in a late link when the seek comes:
        // the demuxer cannot go back across links, the file is reopened.
        let one = std::fs::read(fixture("chained.ogg")).unwrap();
        let path = std::env::temp_dir().join(format!("keet_chain6_{}.ogg", std::process::id()));
        std::fs::write(&path, one.repeat(6)).unwrap();
        // At 5.0 s (the producer ~4 s ahead, in link 10) jump back 3 s to
        // 2.0 s: link 3, 440 Hz.
        let out = run_chain_paced(std::slice::from_ref(&path), 44100, &[(5.0, -3)]);
        let _ = std::fs::remove_file(&path);
        // The length is what tells the two apart: from ~2 s the rest of the
        // file (~10 s) still plays. Unfixed, the target fell before the link
        // playing and the seek only reached that link's start (~3 s left).
        // Where exactly the seek lands is left to the coarse demuxer seek, and
        // when the harness applies the drain varies under load.
        let t = secs(&out, 44100);
        assert!((14.0..16.0).contains(&t), "expected 5 s + the last ~10 s, got {t:.2} s");
    }

    /// A link's timestamps can start below zero (Vorbis: one block), so the
    /// demuxer refuses a seek to its last ~20 ms though its length covers
    /// them. The refusal was ignored and the whole link played again, the
    /// clock elsewhere: here 1 s, in a radio rip a song.
    #[test]
    fn a_seek_to_the_last_moments_of_a_link_lands_there() {
        let one = std::fs::read(fixture("chained.ogg")).unwrap();
        let path = std::env::temp_dir().join(format!("keet_linkend_{}.ogg", std::process::id()));
        std::fs::write(&path, one.repeat(2)).unwrap();
        let after = tmp_wav("linkend");
        let tone = sine(44100, 1.0, 300.0, 0.3);
        write_wav(&after, 44100, 2, WavFmt::F32, &interleave(&[tone.clone(), tone]));
        // Four links of just over 1 s each, then a file of exactly 1 s.
        let list = [Track::Local(path.clone()), Track::Local(after.clone())];
        for target in [0.97, 0.99, 1.0, 1.99, 2.0, 2.5, 3.0, 3.99] {
            let (out, _) = run_from(&list, 0, Some(target));
            let landed = 5.0 - secs(&out, 44100);
            assert!((landed - target).abs() < 0.06, "asked for {target:.2} s, it played from {landed:.2} s");
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&after);
    }

    #[test]
    fn a_seek_past_a_damaged_link_lands_where_it_was_asked() {
        // Three copies of the two-link fixture, the second link's audio and
        // last page damaged (15 bytes each: crc mismatch, and no length).
        // Played through, the file goes on past the damage; a seek past it
        // ended the track. Targets are output time, as the clock counts it.
        let mut bytes = std::fs::read(fixture("chained.ogg")).unwrap().repeat(3);
        for page in [10_809usize, 14_999] {
            let body = page + 27 + bytes[page + 26] as usize;
            for b in &mut bytes[body + 40..body + 55] {
                *b ^= 0x5a;
            }
        }
        let path = std::env::temp_dir().join(format!("keet_damaged_link_{}.ogg", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let after = tmp_wav("damaged_link_after");
        let tone = sine(44100, 1.0, 300.0, 0.3);
        write_wav(&after, 44100, 2, WavFmt::F32, &interleave(&[tone.clone(), tone]));
        let list = [Track::Local(path.clone()), Track::Local(after.clone())];
        let whole = secs(&run_from(&list, 0, None).0, 44100);
        assert!(whole > 4.5, "played through, the file goes on past the damage: {whole:.2} s");
        for target in [0.5, 1.5, 2.5, 3.5] {
            let (out, _) = run_from(&list, 0, Some(target));
            let landed = whole - secs(&out, 44100);
            assert!((landed - target).abs() < 0.06, "asked for {target:.2} s, it played from {landed:.2} s ({whole:.2} s in all)");
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&after);
    }

    #[test]
    fn seeking_past_the_end_moves_on_to_the_next_track() {
        // 1 s into an 8 s track, seek +10 s: that lands past the end, so the
        // player should move on to B. It used to drain the ring, have the seek
        // fail (OutOfRange), and carry on decoding A from wherever the producer
        // was — dropping ~4 s and leaving the clock ~4 s wrong.
        let (a, b) = (tmp_wav("seekend_a"), tmp_wav("seekend_b"));
        let sa = sine(44100, 8.0, 440.0, 0.5);
        let sb = sine(44100, 2.0, 1000.0, 0.5);
        write_wav(&a, 44100, 2, WavFmt::Pcm16, &interleave(&[sa.clone(), sa]));
        write_wav(&b, 44100, 2, WavFmt::Pcm16, &interleave(&[sb.clone(), sb]));
        let out = run_chain_paced(&[a, b], 44100, &[(1.0, 10)]);
        let t = secs(&out, 44100);
        // Upper bound is the regression check (unfixed: ~7.2 s). The lower
        // bound is loose on purpose: under a loaded parallel test run the
        // harness thread can miss the 250 ms drain window, and the late drain
        // then eats some of B — a harness artifact the real-time callback
        // does not share.
        assert!((2.0..3.6).contains(&t), "expected ~1 s of A then 2 s of B, got {t:.2} s");
        let (l, _) = channels(&out);
        // Only the final 0.3 s: B's end is always the last audio out, while a
        // late (starved-harness) drain can shorten B enough that a wider
        // window reaches back into A's first second.
        let tail = &l[l.len() - 13_230..];
        assert!(tone_amplitude(tail, 44100.0, 440.0) < 0.01, "A still playing after the seek");
    }

    #[test]
    fn seeking_in_the_last_seconds_seeks_the_track_you_hear() {
        // The producer finishes decoding A seconds before A finishes playing.
        // A seek pressed in that window belongs to A (A is what is on screen
        // and in your ears); it used to wait for B and be applied to B's clock.
        // Here: at 2.0 s of a 3 s track, seek back 1 s -> A again from ~1 s.
        let (a, b) = (tmp_wav("seektail_a"), tmp_wav("seektail_b"));
        let sa = sine(44100, 3.0, 440.0, 0.5);
        let sb = sine(44100, 3.0, 1000.0, 0.5);
        write_wav(&a, 44100, 2, WavFmt::Pcm16, &interleave(&[sa.clone(), sa]));
        write_wav(&b, 44100, 2, WavFmt::Pcm16, &interleave(&[sb.clone(), sb]));
        let out = run_chain_paced(&[a, b], 44100, &[(2.0, -1)]);
        let t = secs(&out, 44100);
        // Unfixed: ~5.6 s (the seek was spent on B). Lower bound loose for the
        // same harness-starvation reason as the test above.
        assert!((6.2..7.3).contains(&t), "expected 2 s + A from 1 s (2 s) + B (3 s) = 7 s, got {t:.2} s");
        let (l, _) = channels(&out);
        let replay = &l[(2.2 * 44100.0) as usize..(3.8 * 44100.0) as usize];
        assert!(tone_amplitude(replay, 44100.0, 440.0) > 0.4, "A was not replayed after the seek");
    }

    #[test]
    fn dsp_boosts_are_limited_not_left_to_clip() {
        // Bass-boost EQ on a hot 60 Hz tone pushes peaks past full scale. The
        // only limiter lived inside the effects chain (so it ran only with an
        // effect on, and before ReplayGain/crossfeed); everything else reached
        // the callback's hard clamp — i.e. clipped. The chain's own output must
        // stay within 0 dBFS.
        let a = tmp_wav("hot_eq");
        let t = sine(44100, 1.5, 60.0, 0.95);
        write_wav(&a, 44100, 2, WavFmt::F32, &interleave(&[t.clone(), t]));
        let out = run_chain_with(&[a], 44100, RgMode::Off, 0, false, Some(1));
        let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= 1.0 + 1e-6, "chain output peaks at {peak}, past 0 dBFS");
    }

    #[test]
    fn chained_ogg_plays_every_link() {
        // Two Ogg Vorbis streams concatenated in one file. At the join the
        // demuxer returns ResetRequired (new logical stream); that used to be
        // treated as end of track, so only the first link ever played.
        let out = run_chain(&[fixture("chained.ogg")], 44100, RgMode::Off);
        let (l, _) = channels(&out);
        let t = l.len() as f64 / 44100.0;
        assert!(t > 1.8, "only {t:.2} s played of a 2 s chained file");
        let second = &l[l.len() - 30_000..];
        assert!(tone_amplitude(second, 44100.0, 1000.0) > 0.3, "second link's 1 kHz missing");
    }

    #[test]
    fn aac_plays_exactly_its_real_length() {
        // AAC decodes to priming + audio + padding: 47104 frames for a 1 s
        // Apple file (2112 + 44100 + 892), 46080 for ffmpeg's (1024 + 44100 +
        // padding). Played untrimmed, each track started ~25-50 ms late and
        // ended in silence — a gap between gapless tracks.
        for f in ["sine_aac_itunsmpb.m4a", "sine_aac_editlist.m4a"] {
            let (out, state) = run_chain_state(&[fixture(f)], 44100, RgMode::Off, 0, false, None);
            assert_eq!(out.len() / 2, 44100, "{f}: frames played");
            assert_eq!(state.total_samples.load(Ordering::Relaxed), 44100, "{f}: reported length");
            // The tone starts at once: no priming silence at the front.
            let head = out[..2 * 2048].iter().step_by(2).fold(0.0f32, |m, s| m.max(s.abs()));
            assert!(head > 0.3, "{f}: silent start (peak {head})");
        }
    }

    #[test]
    fn chained_ogg_length_covers_every_link() {
        // The container reports only the FIRST link's length, so a 2 s file
        // showed 1 s: the progress bar ran past its end and a seek beyond
        // 1 s counted as "past the end" and skipped the rest.
        let (_, state) = run_chain_state(&[fixture("chained.ogg")], 44100, RgMode::Off, 0, false, None);
        let secs = state.total_secs();
        assert!(secs > 1.9, "length after both links: {secs:.2} s");
    }

    // ---- bit-perfect ------------------------------------------------------
    //
    // With every DSP stage off, no resampling (output rate = file rate) and
    // volume at 100%, Keet must hand the device the file's samples UNCHANGED:
    // each f32 equal to `integer / 2^(bits-1)`, which a DAC's float->int
    // conversion maps straight back to the original integer. These tests pin
    // Keet's side of the bit-perfect claim, file on disk to the samples the
    // audio callback writes; CoreAudio's own conversion is outside them.

    /// A WAV written from exact integers (the float writer above rounds).
    fn write_wav_int(path: &PathBuf, rate: u32, channels: u16, bits: u16, samples: &[i32]) {
        let bytes_per = (bits / 8) as usize;
        let mut data = Vec::with_capacity(samples.len() * bytes_per);
        for &v in samples {
            data.extend_from_slice(&v.to_le_bytes()[..bytes_per]);
        }
        let block_align = channels as u32 * bytes_per as u32;
        let mut out = Vec::with_capacity(data.len() + 44);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * block_align).to_le_bytes());
        out.extend_from_slice(&(block_align as u16).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        std::fs::write(path, out).expect("write int wav");
    }

    /// Full-range integers at `bits`: both extremes, zero, +-1 and their
    /// neighbours first, then a deterministic spread over the whole range.
    fn full_range_ints(n: usize, bits: u32) -> Vec<i32> {
        let max = (1i64 << (bits - 1)) - 1;
        let min = -(1i64 << (bits - 1));
        let mut v: Vec<i32> = [min, max, 0, 1, -1, min + 1, max - 1]
            .iter().map(|&x| x as i32).collect();
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        while v.len() < n {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let span = (max - min + 1) as u64;
            v.push((min + ((x >> 11) % span) as i64) as i32);
        }
        v
    }

    /// Push samples through the REAL output callback (`OutputRenderer`) at
    /// 100% volume on a stereo device, rendering to sample type T.
    fn through_callback<T: crate::audio::OutputSample>(samples: &[f32]) -> Vec<T> {
        let st = Arc::new(PlayerState::new());
        st.volume.store(100, Ordering::Relaxed);
        let (mut p, c) = rtrb::RingBuffer::<f32>::new(samples.len().max(2));
        let (vp, _vc) = rtrb::RingBuffer::<f32>::new(samples.len().max(2));
        p.push_entire_slice(samples).unwrap();
        let mut r = crate::audio::OutputRenderer::new(c, vp, st, 2);
        let mut out = vec![T::EQUILIBRIUM; samples.len()];
        r.render(&mut out);
        out
    }

    fn assert_output_stage_is_identity(out: &[f32]) {
        let st = PlayerState::new();
        st.volume.store(100, Ordering::Relaxed);
        let gain = st.volume_gain();
        assert_eq!(gain.to_bits(), 1.0f32.to_bits(), "100% volume must be a gain of exactly 1.0");
        for &o in out {
            let played = crate::audio::output_sample(o, gain);
            assert_eq!(played.to_bits(), o.to_bits(), "callback changed {o} at 100% volume");
        }
    }

    #[test]
    fn bit_perfect_pcm_reaches_the_callback_unchanged() {
        for (bits, rate) in [(16u16, 44_100u32), (24, 96_000)] {
            let scale = (1u64 << (bits - 1)) as f64;
            for channels in [1u16, 2] {
                let frames = 12_000;
                let src = full_range_ints(frames * channels as usize, bits as u32);
                let path = tmp_wav(&format!("bitperfect_{bits}_{channels}"));
                write_wav_int(&path, rate, channels, bits, &src);
                // Output rate = file rate: no resampler; RG off; DSP at defaults (off).
                let out = run_chain(&[path], rate, RgMode::Off);
                assert_eq!(out.len(), frames * 2, "{bits}-bit/{channels}ch: sample count changed");
                for (frame, pair) in out.as_chunks::<2>().0.iter().enumerate() {
                    for (ch, &o) in pair.iter().enumerate() {
                        // Mono is duplicated into both channels.
                        let v = src[frame * channels as usize + if channels == 1 { 0 } else { ch }];
                        let back = o as f64 * scale;
                        assert!(
                            back == v as f64,
                            "{bits}-bit/{channels}ch frame {frame} ch {ch}: source {v}, delivered {o} (= {back} at {bits} bits)"
                        );
                    }
                    if channels == 1 {
                        // A mono device folds the frame back: must be exact too.
                        assert_eq!(crate::audio::mono_fold(pair[0], pair[1]).to_bits(), pair[0].to_bits());
                    }
                }
                assert_output_stage_is_identity(&out);

                // Through the real callback: the float output is untouched, and
                // a 32-bit integer output (an ALSA hw: / WASAPI exclusive
                // device) receives the source integers exactly, shifted up.
                let delivered: Vec<f32> = through_callback(&out);
                assert!(delivered.iter().zip(&out).all(|(a, b)| a.to_bits() == b.to_bits()),
                    "{bits}-bit/{channels}ch: the callback changed float samples");
                let as_i32: Vec<i32> = through_callback(&out);
                for (i, &o) in out.iter().enumerate() {
                    let v = (o as f64 * scale) as i32;
                    assert_eq!(as_i32[i], v << (32 - bits as u32),
                        "{bits}-bit/{channels}ch sample {i}: integer output is not the source value");
                }
            }
        }
    }

    #[test]
    fn bit_perfect_24_bit_flac_matches_a_direct_decode() {
        // The hi-res format people actually play: the chain's output must be
        // exactly the decoder's output, and sit on the 24-bit integer grid.
        let path = fixture("hires_24_96.flac");
        let out = run_chain(std::slice::from_ref(&path), 96_000, RgMode::Off);

        let file = File::open(&path).unwrap();
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("flac");
        let mut format = crate::codecs::probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .unwrap();
        let track = format.default_track(TrackType::Audio).unwrap().clone();
        let params = track.codec_params.as_ref().and_then(|c| c.audio()).unwrap().clone();
        assert_eq!(params.bits_per_sample, Some(24));
        let mut dec = crate::codecs::codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .unwrap();
        let mut direct: Vec<f32> = Vec::new();
        while let Ok(Some(pkt)) = format.next_packet() {
            let buf = dec.decode(&pkt).unwrap();
            let mut tmp = vec![0.0f32; buf.samples_interleaved()];
            buf.copy_to_slice_interleaved(&mut tmp);
            direct.extend_from_slice(&tmp);
        }
        assert_eq!(out.len(), direct.len(), "sample count changed");
        for (i, (&o, &d)) in out.iter().zip(&direct).enumerate() {
            assert_eq!(o.to_bits(), d.to_bits(), "sample {i}: decoded {d}, delivered {o}");
            let back = o as f64 * 8_388_608.0;
            assert!(back == back.round(), "sample {i} ({o}) is off the 24-bit grid");
        }
        assert_output_stage_is_identity(&out);
    }

    /// `files` served by a fake Subsonic server (ranges honoured), each the
    /// song of its index; the catalogue holds them as server 0's songs. Hold
    /// the returned guard for as long as the tracks are played.
    fn serve_songs(files: &[PathBuf]) -> (std::sync::MutexGuard<'static, ()>, crate::fake_http::FakeServer, Vec<Track>) {
        serve_songs_with(files, Arc::new(ServerCtl::default()))
    }

    /// What a test does to the fake server: down answers every request with
    /// 503; `cut` stops song `id`'s bodies at byte `bytes` and takes the
    /// server down when asked to go on from there; `stall` makes song
    /// `id`'s bodies go silent at byte `bytes` (those asked from before it);
    /// `refuse` answers song `id` with Subsonic error `code`; `one_way` takes
    /// no ranges; `mute` answers with a body that never comes.
    #[derive(Default)]
    struct ServerCtl {
        refuse: std::sync::Mutex<Option<(usize, i64)>>,
        one_way: std::sync::atomic::AtomicBool,
        mute: std::sync::atomic::AtomicBool,
        down: std::sync::atomic::AtomicBool,
        cut: std::sync::Mutex<Option<(usize, usize)>>,
        stall: std::sync::Mutex<Option<(usize, usize)>>,
    }

    fn serve_songs_with(files: &[PathBuf], ctl: Arc<ServerCtl>) -> (std::sync::MutexGuard<'static, ()>, crate::fake_http::FakeServer, Vec<Track>) {
        use crate::fake_http::{FakeServer, Req, Resp};
        let guard = crate::catalog::test_lock();
        let bodies: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
        let fake = FakeServer::start(move |r: &Req| {
            if ctl.down.load(Ordering::SeqCst) {
                return Resp::status(503);
            }
            let id = r.query.get("id").and_then(|id| id.parse::<usize>().ok());
            let Some(body) = id.and_then(|i| bodies.get(i)) else {
                return Resp::status(404);
            };
            if let Some((_, code)) = ctl.refuse.lock().unwrap().filter(|(i, _)| Some(*i) == id) {
                return Resp::refused(code);
            }
            if ctl.one_way.load(Ordering::SeqCst) {
                return Resp::ok(body.clone());
            }
            let mut resp = match r.range {
                Some((a, _)) => Resp { status: 206, body: body[a as usize..].to_vec(), ..Default::default() },
                None => Resp::ok(body.clone()),
            };
            resp.headers.push(("Accept-Ranges".into(), "bytes".into()));
            if ctl.mute.load(Ordering::SeqCst) {
                resp.stall_after = Some(0);
                return resp;
            }
            // Every body that reaches byte `bytes` stops there; asked to go
            // on from there, the server is gone.
            let cut = *ctl.cut.lock().unwrap();
            if let Some((_, bytes)) = cut.filter(|(i, _)| Some(*i) == id) {
                let from = r.range.map_or(0, |(a, _)| a as usize);
                if from == bytes {
                    ctl.down.store(true, Ordering::SeqCst);
                    return Resp::status(503);
                }
                if from < bytes {
                    resp.close_after = Some(bytes - from);
                }
            }
            // Every body of the song that runs through byte `bytes` goes
            // silent there (one asked from past it, a probe's look at the
            // file's end, is answered).
            let stall = *ctl.stall.lock().unwrap();
            if let Some((_, bytes)) = stall.filter(|(i, _)| Some(*i) == id) {
                let from = r.range.map_or(0, |(a, _)| a as usize);
                if from <= bytes {
                    resp.stall_after = Some(bytes - from);
                }
            }
            resp
        });
        let config = crate::config::ServerConfig { name: "home".into(), url: fake.url(), user: "u".into(), password: "p".into(), ..Default::default() };
        let tracks = catalogued(files, &config);
        (guard, fake, tracks)
    }

    /// `files` served by a fake Jellyfin server, as `serve_songs` does.
    fn serve_jellyfin_songs(files: &[PathBuf]) -> (std::sync::MutexGuard<'static, ()>, crate::fake_http::FakeServer, Arc<crate::fake_http::JellyfinCtl>, Vec<Track>) {
        use crate::fake_http::{jellyfin, JellyfinCtl, Resp};
        let guard = crate::catalog::test_lock();
        let bodies: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
        let ctl = Arc::new(JellyfinCtl::default());
        let fake = jellyfin(&ctl, move |r| {
            if r.path == "/Users/Me" {
                return Resp::ok("{}");
            }
            let id = r.path.strip_prefix("/Audio/").and_then(|p| p.strip_suffix("/stream")).and_then(|id| id.parse::<usize>().ok());
            match (id.and_then(|i| bodies.get(i)), r.range) {
                (None, _) => Resp::status(404),
                (Some(body), Some((a, _))) => Resp { status: 206, body: body[a as usize..].to_vec(), ..Default::default() },
                (Some(body), None) => Resp::ok(body.clone()),
            }
        });
        let config = crate::config::ServerConfig {
            name: "home".into(), url: fake.url(), user: "bob".into(), password: "pw-secret".into(), kind: crate::config::ServerKind::Jellyfin,
        };
        let tracks = catalogued(files, &config);
        (guard, fake, ctl, tracks)
    }

    /// The catalogue holds `files` as the songs of `server`, the only one.
    fn catalogued(files: &[PathBuf], server: &crate::config::ServerConfig) -> Vec<Track> {
        crate::catalog::set_servers(vec![crate::server::Client::new(server)]);
        let songs: Vec<crate::server::Song> = files
            .iter()
            .enumerate()
            .map(|(i, f)| crate::server::Song {
                id: i.to_string().into(),
                suffix: f.extension().unwrap().to_string_lossy().into(),
                ..Default::default()
            })
            .collect();
        let tracks = songs.iter().map(|s| crate::catalog::track_of(crate::track::ServerId(0), s)).collect();
        crate::catalog::add_songs(crate::track::ServerId(0), songs);
        tracks
    }

    #[test]
    fn a_remote_flac_plays_bit_identical_to_the_file() {
        let path = fixture("hires_24_96.flac");
        let local = run_chain(std::slice::from_ref(&path), 96_000, RgMode::Off);
        let (_guard, _server, tracks) = serve_songs(std::slice::from_ref(&path));
        let (remote, _) = run_tracks_state(&tracks, 96_000, RgMode::Off, 0, false, None);
        assert_eq!(remote.len(), local.len(), "sample count changed");
        assert!(remote.iter().zip(&local).all(|(a, b)| a.to_bits() == b.to_bits()), "a sample changed");
    }

    /// Main joins the producer once it hears of a lost server, with nobody
    /// else watching the keys: whatever is still held back must be out by then.
    #[test]
    fn a_lost_server_is_told_once_nothing_is_left_to_push() {
        let song = |tag: &str, secs: f32| {
            let p = tmp_wav(tag);
            let s = sine(44100, secs, 300.0, 0.3);
            write_wav(&p, 44100, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
            p
        };
        let ctl = Arc::new(ServerCtl::default());
        ctl.down.store(true, Ordering::SeqCst);
        let (_guard, _server, remote) = serve_songs_with(&[song("lost_tail_b", 1.0)], Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        // 5 s, of which 2 are held for the crossfade: the ring takes 4.
        let list = [Track::Local(song("lost_tail_a", 5.0)), remote[0].clone()];
        let (handle, mut consumer) = spawn_on_output(&list, &state, crate::state::ring_capacity(44100, 2), 44100, 2);
        let t = Instant::now();
        let mut read = 0;
        while !state.server_lost_pending() && t.elapsed() < Duration::from_secs(10) {
            while read < (t.elapsed().as_secs_f64() * 88200.0) as usize && consumer.pop().is_ok() {
                read += 1;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let told = state.server_lost_pending();
        thread::sleep(Duration::from_millis(300)); // the output held: nothing more is read
        let ended = handle.is_finished();
        state.quit();
        handle.join().unwrap();
        assert!(told && ended, "told {told}, ended {ended}: the join would freeze the keys");
        assert!(!state.producer_done.load(Ordering::Relaxed));
        assert_eq!(read + consumer.slots(), 5 * 88200, "all of the first song is played");
    }

    #[test]
    fn a_server_lost_at_a_seek_is_taken_up_at_its_target() {
        let a = tmp_wav("seek_then_lost");
        let s = sine(44100, 60.0, 300.0, 0.3);
        write_wav(&a, 44100, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
        let ctl = Arc::new(ServerCtl::default());
        let (_guard, _server, remote) = serve_songs_with(&[a], Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let (handle, mut consumer) = spawn_on_output(&remote, &state, crate::state::ring_capacity(44100, 2), 44100, 0);
        let mut read = 0;
        while read < 88200 {
            if consumer.pop().is_ok() { read += 1 }
        }
        ctl.down.store(true, Ordering::SeqCst);
        state.seek(50);
        let t = Instant::now();
        while !handle.is_finished() && t.elapsed() < Duration::from_secs(30) {
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            while consumer.pop().is_ok() {}
            thread::sleep(Duration::from_millis(5));
        }
        state.quit();
        handle.join().unwrap();
        let (_, at) = state.take_server_lost().expect("held");
        assert!((50.0..52.0).contains(&at), "held at {at}");
        assert!((state.time_secs() - at).abs() < 0.01, "the clock reads it too: {}", state.time_secs());
    }

    /// With the server silent, the clock stood still at `→` until it was back:
    /// the first press waited in the seek, the next ones behind it.
    #[test]
    fn every_seek_moves_the_clock_at_once_while_the_server_is_silent() {
        let path = tmp_wav("silent_seeks");
        let ramp: Vec<f32> = (0..44100 * 60).map(|i| i as f32 / (44100.0 * 120.0)).collect();
        write_wav(&path, 44100, 2, WavFmt::F32, &interleave(&[ramp.clone(), ramp.clone()]));
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((0, 8 * 44100 * 4));
        let (_guard, _server, remote) = serve_songs_with(&[path], Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (handle, mut consumer) = spawn_on_ring(&remote, &state, crate::state::ring_capacity(44100, 2));
        until_waiting(&state, &mut consumer);
        let clock_reaches = |consumer: &mut rtrb::Consumer<f32>, secs: f64| {
            let t = Instant::now();
            while (state.time_secs() - secs).abs() > 0.01 && t.elapsed() < Duration::from_secs(2) {
                state.take_drain_request(|| while consumer.pop().is_ok() {});
                thread::sleep(Duration::from_millis(5));
            }
            state.time_secs()
        };
        ctl.mute.store(true, Ordering::SeqCst);
        // The first ends a read, the next two a seek.
        let clocks = [(20, 20.0), (10, 30.0), (-5, 25.0)].map(|(by, to)| {
            state.seek(by);
            (clock_reaches(&mut consumer, to), to)
        });
        let held = state.server_lost_pending() || handle.is_finished();
        // Back: the song goes on from exactly there.
        ctl.mute.store(false, Ordering::SeqCst);
        *ctl.stall.lock().unwrap() = None;
        state.seek(10);
        let last = clock_reaches(&mut consumer, 35.0);
        let mut heard = Vec::new();
        let t = Instant::now();
        while heard.len() < 2000 && t.elapsed() < Duration::from_secs(10) {
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            match consumer.pop() {
                Ok(s) => heard.push(s),
                Err(_) => thread::sleep(Duration::from_millis(1)),
            }
        }
        state.quit();
        handle.join().unwrap();
        assert!(clocks.iter().all(|(at, to)| (at - to).abs() < 0.01), "clock, asked: {clocks:?}");
        assert!(!held, "a key press is no lost server");
        assert!((last - 35.0).abs() < 0.01, "clock {last}");
        let first = ramp[35 * 44100];
        assert!((heard[0] - first).abs() < 1e-6 && heard.len() == 2000, "{} samples from {} s", heard.len(), heard[0] * 120.0);
    }

    /// `→` then `←` while the read waits: ended for a seek of nothing, it is
    /// neither a lost server nor a gap in the song.
    #[test]
    fn a_seek_taken_back_while_the_server_is_silent_loses_nothing() {
        let state = Arc::new(PlayerState::new());
        let brk = Arc::new(SeekBreak::default());
        let cancel = brk.cancel(&state);
        state.seek(10);
        assert!(!cancel() && !brk.broke(), "a track still opening goes on");
        brk.on.store(true, Ordering::Relaxed);
        assert!(cancel());
        state.seek(-10);
        assert!(!cancel() && brk.broke(), "the ended read is remembered");
        state.quit();
        assert!(cancel(), "and every other reason still counts");
    }

    #[test]
    fn a_jellyfin_flac_plays_bit_identical_to_the_file() {
        let path = fixture("hires_24_96.flac");
        let local = run_chain(std::slice::from_ref(&path), 96_000, RgMode::Off);
        let (_guard, _server, ctl, tracks) = serve_jellyfin_songs(std::slice::from_ref(&path));
        crate::catalog::client(crate::track::ServerId(0)).unwrap().ping().unwrap();
        let (remote, _) = run_tracks_state(&tracks, 96_000, RgMode::Off, 0, false, None);
        assert!(remote.len() == local.len() && remote.iter().zip(&local).all(|(a, b)| a.to_bits() == b.to_bits()), "not the file's samples");
        let seen = ctl.seen.lock().unwrap();
        let asked = seen.iter().find(|r| r.path == "/Audio/0/stream").unwrap();
        assert!(asked.query.len() == 1 && asked.query["static"] == "true", "no token in the address, which servers log");
    }

    #[test]
    fn a_jellyfin_sign_in_that_ended_costs_no_song() {
        let (paths, tones) = three_songs("signin");
        let (_guard, _server, ctl, tracks) = serve_jellyfin_songs(&paths[..2]);
        crate::catalog::client(crate::track::ServerId(0)).unwrap().ping().unwrap();
        ctl.tokens.lock().unwrap().clear();
        let (out, state) = run_from(&tracks, 0, None);
        assert!(state.decode_error.lock().unwrap().is_none(), "a song was skipped");
        let whole: Vec<f32> = tones[..2].iter().flat_map(|t| interleave(&[t.clone(), t.clone()])).collect();
        assert!(out == whole, "{} samples of {}", out.len(), whole.len());
        assert_eq!(ctl.sign_ins.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_remote_and_a_local_track_join_gaplessly() {
        // As `split_vs_whole`, the second half from the server.
        let full = sine(44100, 2.0, 441.0, 0.5);
        let (h1, h2) = full.split_at(44100 + 123);
        let (a, b, w) = (tmp_wav("remote_join_a"), tmp_wav("remote_join_b"), tmp_wav("remote_join_w"));
        write_wav(&a, 44100, 2, WavFmt::F32, &interleave(&[h1.to_vec(), h1.to_vec()]));
        write_wav(&b, 44100, 2, WavFmt::F32, &interleave(&[h2.to_vec(), h2.to_vec()]));
        write_wav(&w, 44100, 2, WavFmt::F32, &interleave(&[full.clone(), full.clone()]));
        let whole = run_chain_with(&[w], 48000, RgMode::Off, 0, false, None);
        let (_guard, _server, tracks) = serve_songs(&[b]);
        let (split, _) = run_tracks_state(&[Track::Local(a), tracks[0].clone()], 48000, RgMode::Off, 0, false, None);
        assert_eq!(split.len(), whole.len(), "split playback is a different length");
        let err = max_abs_diff(&split, &whole);
        assert!(err < 1e-4, "split differs from whole by {err} at the join");
    }

    /// The producer from `start` (at `start_at`) over `list`, the ring read
    /// as fast as it fills, until it returns: done, or holding on a lost
    /// server. Its output and state.
    fn run_from(list: &[Track], start: usize, start_at: Option<f64>) -> (Vec<f32>, Arc<PlayerState>) {
        let state = Arc::new(PlayerState::new());
        let cap = 1 << 16;
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let (st, tracks) = (Arc::clone(&state), list.to_vec());
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) =
                (crate::eq::EqChain::new(), crate::effects::EffectsChain::new(44100.0), crate::crossfeed::CrossfeedFilter::new());
            let first = Pick { index: start, track: tracks[start].clone(), gen: 0 };
            decode_playlist(
                first, start_at, &mut FixedLineup::of(&tracks), &mut producer, &st, 44100, false,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                0, &mut cf, &crate::crossfeed::builtin_presets(),
            );
        });
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let finished = handle.is_finished();
            while let Ok(s) = consumer.pop() {
                out.push(s);
            }
            if finished {
                break;
            }
            assert!(Instant::now() < deadline, "the producer never returned");
            thread::sleep(Duration::from_millis(1));
        }
        handle.join().unwrap();
        (out, state)
    }

    fn three_songs(tag: &str) -> (Vec<PathBuf>, Vec<Vec<f32>>) {
        let tones: Vec<Vec<f32>> = [(1.0, 300.0), (2.0, 450.0), (1.0, 600.0)].iter().map(|(len, hz)| sine(44100, *len, *hz, 0.3)).collect();
        let paths = tones.iter().enumerate().map(|(i, t)| {
            let p = tmp_wav(&format!("hold_{tag}_{i}"));
            write_wav(&p, 44100, 2, WavFmt::F32, &interleave(&[t.clone(), t.clone()]));
            p
        }).collect();
        (paths, tones)
    }

    #[test]
    fn a_lost_server_holds_on_the_track_and_resumes_where_it_stopped() {
        let (paths, tones) = three_songs("mid");
        let ctl = Arc::new(ServerCtl::default());
        // Song 1 (2 s) stops 40% in and the server goes down.
        let bytes = std::fs::metadata(&paths[1]).unwrap().len() as usize;
        *ctl.cut.lock().unwrap() = Some((1, bytes * 2 / 5));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let list = vec![Track::Local(paths[0].clone()), remote[1].clone(), Track::Local(paths[2].clone())];
        let (before, state) = run_from(&list, 0, None);
        let (pick, at) = state.take_server_lost().expect("held on the lost song");
        assert_eq!((pick.index, &pick.track), (1, &list[1]));
        assert!((at - 0.8).abs() < 0.5, "held at {at} s, the cut was at 0.8 s");
        assert!(!state.producer_done.load(Ordering::Relaxed), "a hold is not the end of the list");
        assert!(!state.is_unplayable(&list[1]), "a lost server is not a broken song");
        assert!(state.decode_error.lock().unwrap().is_none(), "nor a skip");
        // The server is back: the producer starts again where it stopped.
        *ctl.cut.lock().unwrap() = None;
        ctl.down.store(false, Ordering::SeqCst);
        let (after, state) = run_from(&list, pick.index, Some(at));
        assert!(state.take_server_lost().is_none());
        let heard = (before.len() + after.len()) / 2;
        let whole: usize = tones.iter().map(Vec::len).sum();
        assert!(heard.abs_diff(whole) < 44100 / 2, "{heard} frames played, {whole} in the songs");
        // A coarse seek lands up to a packet early: that much is heard twice.
        let rest = after.len() / 2 - 44100;
        let expected = 44100 * 2 - (at * 44100.0) as usize;
        assert!(rest.abs_diff(expected) < 44100 / 20, "the rest of song 1 ({rest} frames, {expected} expected), then song 2");
    }

    #[test]
    fn server_lost_at_the_next_track_holds_after_the_current_one() {
        let (paths, tones) = three_songs("next");
        let ctl = Arc::new(ServerCtl::default());
        ctl.down.store(true, Ordering::SeqCst);
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let list = vec![Track::Local(paths[0].clone()), remote[1].clone()];
        let (out, state) = run_from(&list, 0, None);
        assert_eq!(out.len() / 2, tones[0].len(), "the local song plays to its end");
        assert_eq!(state.take_server_lost().map(|(p, at)| (p.index, at)), Some((1, 0.0)));
        assert_eq!(state.track_transition_count.load(Ordering::Acquire), 0, "the screen stays on the song that played");
        assert!(!state.is_unplayable(&list[1]));
    }

    #[test]
    fn quit_while_server_stalls_does_not_hang_the_join() {
        let (paths, _) = three_songs("stall");
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((1, 100_000));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(1 << 16);
        let (st, track) = (Arc::clone(&state), remote[1].clone());
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) =
                (crate::eq::EqChain::new(), crate::effects::EffectsChain::new(44100.0), crate::crossfeed::CrossfeedFilter::new());
            decode_playlist(
                Pick { index: 0, track: track.clone(), gen: 0 }, None, &mut FixedLineup::of(&[track]), &mut producer, &st, 44100, false,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                0, &mut cf, &crate::crossfeed::builtin_presets(),
            );
        });
        // Until the stall: the reader is waiting on the server.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !state.net_waiting.load(Ordering::Relaxed) {
            while consumer.pop().is_ok() {}
            assert!(Instant::now() < deadline, "never waited on the server");
            thread::sleep(Duration::from_millis(5));
        }
        let asked = Instant::now();
        state.quit();
        while !handle.is_finished() {
            assert!(asked.elapsed() < Duration::from_secs(1), "the producer did not let go");
            thread::sleep(Duration::from_millis(5));
        }
        handle.join().unwrap();
    }

    /// The producer on `list` from its first track, unpaced; its ring's other end.
    fn spawn_on(list: &[Track], state: &Arc<PlayerState>) -> (thread::JoinHandle<()>, rtrb::Consumer<f32>) {
        spawn_on_ring(list, state, 1 << 16)
    }

    fn spawn_on_ring(list: &[Track], state: &Arc<PlayerState>, cap: usize) -> (thread::JoinHandle<()>, rtrb::Consumer<f32>) {
        spawn_on_output(list, state, cap, 44100, 0)
    }

    fn spawn_on_output(list: &[Track], state: &Arc<PlayerState>, cap: usize, out_rate: u32, crossfade_secs: u32) -> (thread::JoinHandle<()>, rtrb::Consumer<f32>) {
        spawn_lineup(FixedLineup::start(list), FixedLineup::of(list), state, cap, out_rate, crossfade_secs)
    }

    fn spawn_lineup(first: Pick, mut lineup: impl Lineup + Send + 'static, state: &Arc<PlayerState>, cap: usize, out_rate: u32, crossfade_secs: u32) -> (thread::JoinHandle<()>, rtrb::Consumer<f32>) {
        let (mut producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        let st = Arc::clone(state);
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) =
                (crate::eq::EqChain::new(), crate::effects::EffectsChain::new(out_rate as f32), crate::crossfeed::CrossfeedFilter::new());
            decode_playlist(
                first, None, &mut lineup, &mut producer, &st, out_rate, false,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                crossfade_secs, &mut cf, &crate::crossfeed::builtin_presets(),
            );
        });
        (handle, consumer)
    }

    /// Drain `consumer` until the reader has waited on the server for 300 ms
    /// on end (the stall, not a moment's wait for the first bytes).
    fn until_waiting(state: &PlayerState, consumer: &mut rtrb::Consumer<f32>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut since = None;
        loop {
            while consumer.pop().is_ok() {}
            since = if state.net_waiting.load(Ordering::Relaxed) { since.or(Some(Instant::now())) } else { None };
            if since.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
                return;
            }
            assert!(Instant::now() < deadline, "never waited on the server");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Buffering holds the output, so the ring plays nothing down. A producer
    /// that waits for it to (half-second songs, queued ~1 s ahead; a ring too
    /// small for `BUFFER_RESUME_SECS`) has given all it can: the output starts
    /// then, not half a second later.
    #[test]
    fn buffering_ends_once_the_ring_takes_no_more() {
        let song = |tag: &str, secs: f32| {
            let p = tmp_wav(&format!("buffered_{tag}"));
            let s = sine(44100, secs, 440.0, 0.3);
            write_wav(&p, 44100, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
            Track::Local(p)
        };
        let short: Vec<Track> = (0..6).map(|i| song(&format!("short{i}"), 0.5)).collect();
        let whole = crate::state::ring_capacity(44100, 2);
        for (what, list, cap) in [("short songs", short, whole), ("a small ring", vec![song("long", 6.0)], 44100 * 2 * 2)] {
            let state = Arc::new(PlayerState::new());
            let (handle, consumer) = spawn_on_ring(&list, &state, cap);
            let mut buffering = crate::player::Buffering::default();
            let from = Instant::now();
            assert!(buffering.update(0.0, true, false, from), "the server was slow");
            let queued = || consumer.slots() as f64 / (44100 * 2) as f64;
            // Its clock stands still, so only the producer's word ends it, not
            // `BUFFER_DONE_AFTER` (nor a slow machine).
            while buffering.update(queued(), state.net_waiting.load(Ordering::Relaxed), state.ring_fed.load(Ordering::Relaxed), from) {
                assert!(from.elapsed() < Duration::from_secs(10), "{what}: held with {:.2} s queued", queued());
                thread::sleep(Duration::from_millis(1));
            }
            // Read now: the level the loop saw is from before that word.
            let secs = queued();
            state.quit();
            handle.join().unwrap();
            assert!(secs >= 0.5, "{what}: started with only {secs:.2} s");
        }
    }

    #[test]
    fn a_jump_while_a_track_opens_is_no_lost_server() {
        let (paths, _) = three_songs("jumpopen");
        let ctl = Arc::new(ServerCtl::default());
        // The probe's first read stalls.
        *ctl.stall.lock().unwrap() = Some((1, 20));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let (handle, mut consumer) = spawn_on(&[remote[1].clone()], &state);
        until_waiting(&state, &mut consumer);
        let asked = Instant::now();
        state.jump_to_track.store(0, Ordering::Relaxed);
        while !handle.is_finished() {
            assert!(asked.elapsed() < Duration::from_secs(1), "the producer did not let go");
            thread::sleep(Duration::from_millis(5));
        }
        handle.join().unwrap();
        assert!(!state.server_lost_pending(), "a jump is no lost server: main would join the next producer");
    }

    #[test]
    fn n_while_the_server_stalls_moves_on() {
        let (paths, _) = three_songs("nstall");
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((1, 100_000));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let (handle, mut consumer) = spawn_on(&[remote[1].clone(), Track::Local(paths[2].clone())], &state);
        until_waiting(&state, &mut consumer);
        let before = state.track_transition_count.load(Ordering::Acquire);
        let asked = Instant::now();
        state.skip_next.store(true, Ordering::Relaxed);
        while state.track_transition_count.load(Ordering::Acquire) == before {
            while consumer.pop().is_ok() {}
            assert!(asked.elapsed() < Duration::from_secs(2), "n did not move on while the server was silent (finished {}, done {}, lost {}, err {:?})",
                handle.is_finished(), state.producer_done.load(Ordering::Relaxed), state.server_lost_pending(), state.decode_error.lock().unwrap());
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!state.server_lost_pending(), "n is no lost server");
        state.quit();
        while consumer.pop().is_ok() || !handle.is_finished() {}
        handle.join().unwrap();
    }

    #[test]
    fn n_while_a_track_opens_moves_on() {
        let (paths, _) = three_songs("nopen");
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((1, 20));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let (handle, mut consumer) = spawn_on(&[remote[1].clone(), Track::Local(paths[2].clone())], &state);
        until_waiting(&state, &mut consumer);
        let before = state.track_transition_count.load(Ordering::Acquire);
        let asked = Instant::now();
        state.skip_next.store(true, Ordering::Relaxed);
        while state.track_transition_count.load(Ordering::Acquire) == before {
            while consumer.pop().is_ok() {}
            assert!(asked.elapsed() < Duration::from_secs(2), "n did not move on while the server was silent (finished {}, done {}, lost {}, err {:?})",
                handle.is_finished(), state.producer_done.load(Ordering::Relaxed), state.server_lost_pending(), state.decode_error.lock().unwrap());
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!state.server_lost_pending(), "n is no lost server");
        state.quit();
        while consumer.pop().is_ok() || !handle.is_finished() {}
        handle.join().unwrap();
    }

    /// The next track's number, once one is shown (within 5 s): what main does
    /// each pass, with a callback that plays everything at once. What played
    /// since the last drain is left in `out`.
    fn next_shown(state: &PlayerState, consumer: &mut rtrb::Consumer<f32>, out: &mut Vec<f32>) -> usize {
        let before = state.track_transition_count.load(Ordering::Acquire);
        let asked = Instant::now();
        loop {
            if state.take_drain_request(|| while consumer.pop().is_ok() {}) {
                out.clear();
            }
            let had = out.len();
            while let Ok(s) = consumer.pop() {
                out.push(s);
            }
            state.samples_played.fetch_add(((out.len() - had) / 2) as u64, Ordering::Relaxed);
            state.promote_due();
            if state.track_transition_count.load(Ordering::Acquire) != before {
                return state.reported_pick().expect("a transition reports its track").index;
            }
            assert!(asked.elapsed() < Duration::from_secs(5), "no track was shown");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Wait for `cond`, 10 s at most.
    fn until(mut cond: impl FnMut() -> bool) {
        let from = Instant::now();
        while !cond() {
            assert!(from.elapsed() < Duration::from_secs(10), "never came");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn let_go(state: &PlayerState, mut consumer: rtrb::Consumer<f32>, handle: thread::JoinHandle<()>) {
        state.quit();
        while consumer.pop().is_ok() || !handle.is_finished() {}
        handle.join().unwrap();
    }

    /// Next, pressed while a slow server opens the track after the one you
    /// hear, plays that track: it was passed over for the one after it.
    #[test]
    fn next_while_the_following_track_opens_plays_it() {
        let (paths, _) = three_songs("nextopen");
        let len = std::fs::metadata(&paths[1]).unwrap().len() as usize;
        // Waiting for its first byte, inside its header, and where the probe
        // looks for tags at its end: symphonia swallows a failed read while it
        // looks for the format, and the song was taken for a broken file.
        for at in [0, 20, len - 160] {
            let ctl = Arc::new(ServerCtl::default());
            *ctl.stall.lock().unwrap() = Some((1, at));
            let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
            let state = Arc::new(PlayerState::new());
            let list = [Track::Local(paths[0].clone()), remote[1].clone(), Track::Local(paths[2].clone())];
            let (handle, mut consumer) = spawn_on(&list, &state);
            until_waiting(&state, &mut consumer);
            *ctl.stall.lock().unwrap() = None;
            state.next();
            let shown = next_shown(&state, &mut consumer, &mut Vec::new());
            assert!(!state.is_unplayable(&list[1]), "stalled at {at}: a good song marked broken");
            assert_eq!(shown, 1, "stalled at {at}: the track that was opening plays");
            let_go(&state, consumer, handle);
        }
    }

    /// A seek pressed before it was for the track you were hearing.
    #[test]
    fn next_while_a_track_opens_forgets_a_seek_for_the_last_one() {
        let (paths, tones) = three_songs("nextseek");
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((1, 20));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let list = [Track::Local(paths[0].clone()), remote[1].clone(), Track::Local(paths[2].clone())];
        let (handle, mut consumer) = spawn_on(&list, &state);
        until_waiting(&state, &mut consumer);
        *ctl.stall.lock().unwrap() = None;
        state.seek_to_offset(1.0);
        state.next();
        let mut out = Vec::new();
        assert_eq!(next_shown(&state, &mut consumer, &mut out), 1);
        assert_eq!(next_shown(&state, &mut consumer, &mut out), 2);
        assert!(out.len() / 2 >= tones[1].len(), "it plays from its start: {} of {} frames", out.len() / 2, tones[1].len());
        let_go(&state, consumer, handle);
    }

    /// A server that goes away while a song's format is looked for is a lost
    /// server (held, tried again), never a broken song.
    #[test]
    fn a_server_lost_during_the_probe_is_no_broken_song() {
        let (paths, _) = three_songs("probelost");
        // Before the format is found, and inside its header.
        for at in [1, 20] {
            let ctl = Arc::new(ServerCtl::default());
            *ctl.cut.lock().unwrap() = Some((1, at));
            let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
            let list = vec![Track::Local(paths[0].clone()), remote[1].clone(), Track::Local(paths[2].clone())];
            let (_, state) = run_from(&list, 0, None);
            assert!(!state.is_unplayable(&list[1]), "cut at {at}: a lost server is not a broken song");
            assert_eq!(state.take_server_lost().map(|(p, at)| (p.index, at)), Some((1, 0.0)), "cut at {at}");
        }
    }

    /// And pressed again while it still opens, it moves past it: a track the
    /// server never sends must not hold you.
    #[test]
    fn next_twice_moves_past_a_track_that_does_not_open() {
        let (paths, _) = three_songs("nexttwice");
        let ctl = Arc::new(ServerCtl::default());
        *ctl.stall.lock().unwrap() = Some((1, 20));
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        let state = Arc::new(PlayerState::new());
        let list = [Track::Local(paths[0].clone()), remote[1].clone(), Track::Local(paths[2].clone())];
        let (handle, mut consumer) = spawn_on(&list, &state);
        until_waiting(&state, &mut consumer);
        state.next();
        // Taken, and the track asked for again.
        while state.skip_next.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(300));
        assert_eq!(state.track_transition_count.load(Ordering::Acquire), 0, "still opening");
        state.next();
        assert_eq!(next_shown(&state, &mut consumer, &mut Vec::new()), 2);
        let_go(&state, consumer, handle);
    }

    /// A seek in a track's last seconds reopens it, unannounced (it is the one
    /// shown). Left before it opens, or gone from the disk, the track that
    /// plays instead is news: it played under the old title.
    #[test]
    fn the_track_after_a_reopened_one_is_announced() {
        for gone in [false, true] {
            let (paths, _) = three_songs("reopened");
            let ctl = Arc::new(ServerCtl::default());
            let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
            let first = if gone { Track::Local(paths[0].clone()) } else { remote[0].clone() };
            let state = Arc::new(PlayerState::new());
            // The whole of it is queued, and the next track waits open.
            let (handle, mut consumer) = spawn_on_ring(&[first, Track::Local(paths[2].clone())], &state, 1 << 18);
            let from = Instant::now();
            while !state.ring_fed.load(Ordering::Relaxed) {
                assert!(from.elapsed() < Duration::from_secs(5), "never waited for the ring");
                thread::sleep(Duration::from_millis(1));
            }
            if gone {
                std::fs::remove_file(&paths[0]).unwrap();
            } else {
                *ctl.stall.lock().unwrap() = Some((0, 20));
            }
            state.seek_to_offset(-5.0);
            while state.seek_request.load(Ordering::Relaxed) != 0 {
                thread::sleep(Duration::from_millis(1));
            }
            if !gone {
                until_waiting(&state, &mut consumer);
                state.next();
            }
            assert_eq!(next_shown(&state, &mut consumer, &mut Vec::new()), 1, "gone: {gone}");
            let_go(&state, consumer, handle);
        }
    }

    /// What the track left behind held back (its crossfade tail, the carried
    /// resampler's input) goes with it: the next one starts clean.
    #[test]
    fn next_while_a_track_opens_drops_what_the_last_one_held() {
        for (what, out_rate, crossfade_secs) in [("crossfade tail", 44100, 1), ("resampler", 48000, 0)] {
            let (paths, _) = three_songs("nextclean");
            let ctl = Arc::new(ServerCtl::default());
            let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
            let first_of = |list: &[Track], stalled: bool| {
                *ctl.stall.lock().unwrap() = stalled.then_some((1, 20));
                let state = Arc::new(PlayerState::new());
                let (handle, mut consumer) = spawn_on_output(list, &state, 1 << 16, out_rate, crossfade_secs);
                let mut out = Vec::new();
                if stalled {
                    until_waiting(&state, &mut consumer);
                    *ctl.stall.lock().unwrap() = None;
                    state.next();
                    assert_eq!(next_shown(&state, &mut consumer, &mut out), 1, "{what}");
                }
                let from = Instant::now();
                while out.len() < 30_000 {
                    assert!(from.elapsed() < Duration::from_secs(5), "{what}: no audio");
                    while let Ok(s) = consumer.pop() {
                        out.push(s);
                    }
                }
                let_go(&state, consumer, handle);
                out.truncate(30_000);
                out
            };
            let song = remote[1].clone();
            let alone = first_of(&[song.clone(), Track::Local(paths[2].clone())], false);
            let after = first_of(&[Track::Local(paths[0].clone()), song, Track::Local(paths[2].clone())], true);
            let err = max_abs_diff(&after, &alone);
            assert!(err < 1e-6, "{what}: the last track is still heard under the next one ({err})");
        }
    }

    #[test]
    fn a_missing_song_is_still_a_skip() {
        let (paths, tones) = three_songs("gone");
        let (_guard, _server, _) = serve_songs(&paths[..1]);
        let gone = crate::catalog::track_of(crate::track::ServerId(0), &crate::server::Song { id: "7".into(), suffix: "wav".into(), ..Default::default() });
        let list = vec![gone.clone(), Track::Local(paths[2].clone())];
        let (out, state) = run_from(&list, 0, None);
        assert!(state.take_server_lost().is_none(), "a 404 is the song's absence, not the server's");
        assert!(state.is_unplayable(&gone));
        assert!(state.decode_error.lock().unwrap().is_some(), "said as a skip");
        assert_eq!(out.len() / 2, tones[2].len(), "the next song plays");
    }

    /// Subsonic errors come as JSON with HTTP 200: read as audio, a server's
    /// trouble marked every song it was asked for as broken.
    #[test]
    fn a_servers_error_reply_is_no_broken_song() {
        let (paths, tones) = three_songs("refused");
        let ctl = Arc::new(ServerCtl::default());
        let (_guard, _server, remote) = serve_songs_with(&paths, Arc::clone(&ctl));
        // 70, not on the server: a skip, as a 404 is.
        *ctl.refuse.lock().unwrap() = Some((0, 70));
        let (out, state) = run_from(&remote[..2], 0, None);
        assert!(state.take_server_lost().is_none());
        assert_eq!(state.decode_error.lock().unwrap().as_ref().map(|e| e.reason.clone()).as_deref(), Some("not on the server"));
        assert_eq!(out.len() / 2, tones[1].len(), "the next song plays");
        // Any other is the server's trouble: held, not skipped.
        *ctl.refuse.lock().unwrap() = Some((1, 0));
        let (out, state) = run_from(&remote, 0, None);
        assert_eq!(state.take_server_lost().map(|(p, at)| (p.index, at)), Some((1, 0.0)));
        assert!(remote.iter().all(|t| !state.is_unplayable(t)));
        assert_eq!(out.len() / 2, tones[0].len());
    }

    #[test]
    fn a_dsf_plays_from_a_server_that_takes_no_ranges() {
        let path = std::env::temp_dir().join(format!("keet_chain_one_way_{}.dsf", std::process::id()));
        let tag = crate::dsd::dsf::tests::id3_title("Aria");
        std::fs::write(&path, crate::dsd::dsf::tests::make_dsf(2, 2_822_400, 2_822_400, 4096, |_, at| at as u8, Some(&tag))).unwrap();
        let (want, _) = run_from(&[Track::Local(path.clone())], 0, None);
        let ctl = Arc::new(ServerCtl::default());
        ctl.one_way.store(true, Ordering::SeqCst);
        let (_guard, _server, remote) = serve_songs_with(&[path], ctl);
        let (got, state) = run_from(&remote, 0, None);
        assert!(!state.is_unplayable(&remote[0]));
        assert!(!want.is_empty() && got == want, "{} of {} samples", got.len(), want.len());
    }

    #[test]
    fn the_bit_perfect_checks_notice_a_change() {
        // Negative control: the identity check must fail for any real change.
        let x = 12_345.0f32 / 8_388_608.0;
        assert_ne!(crate::audio::output_sample(x, 0.99).to_bits(), x.to_bits(), "99% volume");
        assert_ne!(crate::audio::output_sample(x, 1.0 + f32::EPSILON).to_bits(), x.to_bits());
    }

    // ----- The producer and the player's track-change logic, together -----

    enum Edit {
        Queue(&'static str),
        Remove(&'static str),
        /// A reorder that moves the track to the end, as the auto-sort does
        /// with an untagged file.
        MoveToEnd(&'static str),
        /// The repeat mode set (repeat-one passes, then off to end the run).
        Repeat(crate::state::RepeatMode),
        /// `↑`, and a seek by this many seconds, as the keys send them.
        Skip,
        Seek(f64),
    }

    /// A `run_player` track's name: its file is player-<tag>-<name>_<pid>.wav.
    fn name_of(p: &std::path::Path) -> String {
        let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
        stem.rsplit_once('_').unwrap().0.rsplit('-').next().unwrap().to_string()
    }

    /// An edit through the functions the keys call.
    fn apply_edit(state: &PlayerState, ui: &mut crate::state::UiState, playlist: &mut Vec<crate::track::Track>, edit: Edit) {
        let n = match edit {
            Edit::Repeat(mode) => {
                ui.repeat_mode = mode;
                state.repeat_mode.store(mode as u8, Ordering::Relaxed);
                return;
            }
            Edit::Skip => {
                state.next();
                return;
            }
            Edit::Seek(by) => {
                state.seek_to_offset(by);
                return;
            }
            Edit::Queue(n) | Edit::Remove(n) | Edit::MoveToEnd(n) => n,
        };
        let i = playlist.iter().position(|p| name_of(p.local_path().unwrap()) == n).expect("a track by that name");
        match edit {
            Edit::Queue(_) => {
                ui.cursor = i;
                crate::ui::enqueue_track(state, ui, playlist);
            }
            Edit::Remove(_) => {
                assert!(crate::ui::remove_indices(state, ui, playlist, &[i]));
            }
            Edit::Repeat(_) | Edit::Skip | Edit::Seek(_) => unreachable!(),
            Edit::MoveToEnd(_) => {
                let old = playlist.clone();
                let playing = playlist[ui.current].clone();
                let moved = playlist.remove(i);
                playlist.push(moved);
                ui.current = playlist.iter().position(|p| *p == playing).unwrap();
                crate::ui::reindex_and_restart_scan(ui, playlist, &old);
            }
        }
    }

    /// What a `run_player` main loop saw.
    #[derive(Default)]
    struct PlayerRun {
        /// Tracks in the order they started, by name.
        played: Vec<String>,
        /// Reports that had to be corrected with a jump (a drained ring).
        jumps: usize,
        /// Seconds of audio played, and of silence while more was coming.
        secs: f64,
        /// The left channel as played (skipped in Debug: long).
        left: Vec<f32>,
        gap_secs: f64,
        /// The output rate, and the frames played when each reported track was
        /// shown (`promote_due`): where its title appeared.
        rate: u32,
        switched_at: Vec<usize>,
    }

    impl std::fmt::Debug for PlayerRun {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PlayerRun")
                .field("played", &self.played)
                .field("jumps", &self.jumps)
                .field("secs", &self.secs)
                .field("gap_secs", &self.gap_secs)
                .field("switched_at", &self.switched_at)
                .finish()
        }
    }

    /// The real producer — `decode_playlist` on its own thread, asking for
    /// each next track through `MainLineup`, the production lineup — against
    /// a main loop doing what the player's does at each step, with the
    /// player's own functions: answer the producer (`ui::serve_producer`, as
    /// `poll_input` does), check each reported track (`ui::resolve_report`,
    /// then `ui::advance_to`, as `handle_transition` does), and at the
    /// producer's end ask once more (`ui::next_after_end`, as
    /// `handle_producer_done` does). Edits go through the functions the keys
    /// call. The audio callback is a paced consumer; silence while the ring
    /// is empty and more is coming counts as a gap. What it leaves out is the
    /// Player struct itself (a device, a terminal) and the jump respawn: a
    /// jump ends the run, and the tests require none. An edit at a negative
    /// time goes in right after main's first answer to the producer — the
    /// moment an auto-sort can land between an answer and its report.
    /// `tag` keeps each test's files apart (tests run in parallel).
    fn run_player(tag: &str, tracks: &[(&'static str, f32)], start: usize, edits: Vec<(f64, Edit)>) -> PlayerRun {
        run_player_with(tag, tracks, start, edits, Setup::default())
    }

    /// The files' rate, the output's (a difference means resampling) and the
    /// crossfade.
    #[derive(Clone, Copy)]
    struct Setup {
        file_rate: u32,
        out_rate: u32,
        crossfade_secs: u32,
    }

    impl Default for Setup {
        fn default() -> Self {
            Setup { file_rate: 44100, out_rate: 44100, crossfade_secs: 0 }
        }
    }

    /// Track lengths: 0 s is a file that opens but has no audio; a negative
    /// one is a file that does not open at all. An edit at `f64::NEG_INFINITY`
    /// goes in after the producer was named its first track but before it
    /// starts — the auto-sort landing before the producer's first question.
    fn run_player_with(
        tag: &str,
        tracks: &[(&'static str, f32)],
        start: usize,
        mut edits: Vec<(f64, Edit)>,
        setup: Setup,
    ) -> PlayerRun {
        let Setup { file_rate, out_rate: rate, crossfade_secs } = setup;
        // Real time, as a listener hears it. Faster, a debug build (what
        // `cargo test` and CI run) on a slow runner could not keep ahead of
        // the consumer: gaps no listener would hear, and drains landing late
        // enough to eat the next track's start.
        let speedup = 1.0;
        let paths: Vec<PathBuf> = tracks
            .iter()
            .enumerate()
            .map(|(i, (name, len))| {
                let path = tmp_wav(&format!("player-{tag}-{name}"));
                if *len < 0.0 {
                    std::fs::write(&path, b"not audio at all").unwrap();
                    return path;
                }
                let s = if *len > 0.0 { sine(file_rate, *len, 300.0 + 150.0 * i as f32, 0.3) } else { Vec::new() };
                write_wav(&path, file_rate, 2, WavFmt::Pcm16, &interleave(&[s.clone(), s]));
                path
            })
            .collect();
        let mut playlist: Vec<crate::track::Track> = paths.iter().cloned().map(Into::into).collect();
        let mut ui = crate::state::UiState::new(Vec::new(), crate::metadata::MetadataCache::new(playlist.len()));
        ui.current = start;

        let state = Arc::new(PlayerState::new());
        let cap = crate::state::ring_capacity(rate, 2);
        state.ring_capacity.store(cap, Ordering::Relaxed);
        state.output_rate.store(rate as u64, Ordering::Relaxed);
        state.rg_mode.store(RgMode::Off as u8, Ordering::Relaxed);
        let first = Pick { index: start, track: playlist[start].clone(), gen: ui.playlist_gen };
        *state.producer_pick.lock().unwrap() = Some(first.clone());
        while edits.first().is_some_and(|(at, _)| *at == f64::NEG_INFINITY) {
            let (_, edit) = edits.remove(0);
            apply_edit(&state, &mut ui, &mut playlist, edit);
        }
        let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let (mut eq, mut fx, mut cf) = (
                crate::eq::EqChain::new(),
                crate::effects::EffectsChain::new(rate as f32),
                crate::crossfeed::CrossfeedFilter::new(),
            );
            decode_playlist(
                first, None, &mut MainLineup, &mut producer, &st, rate, false,
                &mut eq, &crate::eq::builtin_presets(), &mut fx, &crate::effects::builtin_presets(),
                crossfade_secs, &mut cf, &crate::crossfeed::builtin_presets(),
            );
        });

        let mut run = PlayerRun { played: vec![name_of(playlist[start].local_path().unwrap())], rate, ..Default::default() };
        let mut transitions = 0;
        let (mut played, mut silent, mut starved) = (0usize, 0usize, 0usize);
        let mut begin = Instant::now();
        // Playback starts once ~0.5 s is buffered (or the producer is done),
        // as the player's start-of-track wait has it: started at once, a
        // stall of the producer thread right after its first chunk (a loaded
        // test run) read as a gap.
        let mut started = false;
        let deadline = begin + Duration::from_secs(30);
        let mut answered = false;
        loop {
            answered |= state.next_question().is_some();
            crate::ui::serve_producer(&state, &ui, &playlist);
            while edits.first().is_some_and(|(at, _)| if *at < 0.0 { answered } else { played as f64 >= at * rate as f64 }) {
                let (_, edit) = edits.remove(0);
                apply_edit(&state, &mut ui, &mut playlist, edit);
            }
            // As the player's loop does: a track is shown once its audio plays.
            state.promote_due();
            let count = state.track_transition_count.load(Ordering::Acquire);
            if count != transitions {
                transitions = count;
                run.switched_at.push(played);
                let pick = state.reported_pick().expect("a transition reports its track");
                let after_unplayable = state.shown_track_unplayable.swap(false, Ordering::AcqRel);
                match crate::ui::resolve_report(&state, &ui, &playlist, &pick, after_unplayable) {
                    crate::ui::Move::Advance(i) => {
                        crate::ui::advance_to(&mut ui, &state, i);
                        run.played.push(name_of(playlist[i].local_path().unwrap()));
                    }
                    crate::ui::Move::Jump(_) => {
                        run.jumps += 1;
                        state.quit();
                        break;
                    }
                }
            }

            // The audio callback, paced, counting silence while starved.
            state.take_drain_request(|| while consumer.pop().is_ok() {});
            // ...and, with an edit due right after the producer's first answer,
            // once that edit is in: the scenario is "queued while the last
            // track still has most of its audio to play", which a slow build
            // otherwise only reaches with the ring already near empty (the
            // CI failure: a debug build on Windows queued past the hold).
            if !started {
                let edit_pending = edits.iter().any(|(at, _)| *at < 0.0);
                started = !edit_pending
                    && (consumer.slots() >= rate as usize || state.producer_done.load(Ordering::Relaxed));
                begin = Instant::now();
            }
            let due = if started { (begin.elapsed().as_secs_f64() * rate as f64 * speedup) as usize } else { 0 };
            let mut frames = due.saturating_sub(played + silent + starved);
            state.buffer_level.store(consumer.slots(), Ordering::Relaxed);
            while frames > 0 {
                let (Ok(l), Ok(_)) = (consumer.pop(), consumer.pop()) else { break };
                run.left.push(l);
                played += 1;
                state.samples_played.fetch_add(1, Ordering::Relaxed);
                frames -= 1;
                // Audio again after silence: that silence was a gap (silence
                // after the last sample is just the end).
                silent += std::mem::take(&mut starved);
            }
            if frames > 0 && played > 0 {
                starved += frames;
            }
            let done = state.producer_done.load(Ordering::Relaxed);
            if done && consumer.slots() == 0 {
                assert_eq!(crate::ui::next_after_end(&state, &ui, &playlist, state.reported_pick().as_ref()), None,
                    "the producer ended with a track still to play");
                break;
            }
            if Instant::now() > deadline {
                state.quit();
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let _ = handle.join();
        run.secs = played as f64 / rate as f64;
        run.gap_secs = silent as f64 / rate as f64;
        run
    }

    /// Each switch in `run` against the seconds where its track's audio starts.
    fn assert_switches(run: &PlayerRun, starts: &[f64]) {
        assert_eq!(run.switched_at.len(), starts.len(), "{run:?}");
        let rate = run.rate as f64;
        for (got, secs) in run.switched_at.iter().zip(starts) {
            let want = (secs * rate) as usize;
            assert!(got.abs_diff(want) <= (rate * 0.05) as usize,
                "a title appeared at {:.3} s, its track starts at {secs} s: {run:?}", *got as f64 / rate);
        }
    }

    #[test]
    fn each_title_appears_when_its_track_starts() {
        // The producer opens a track with ~0.5 s of the last still queued:
        // shown then, every title came early, and half-second tracks were
        // never on screen while they played.
        let run = run_player("on-time", &[("a", 0.5), ("b", 0.5), ("c", 2.0), ("d", 0.5), ("e", 2.0), ("f", 0.5)], 0, vec![]);
        assert_eq!(run.played, ["a", "b", "c", "d", "e", "f"], "every title shown once: {run:?}");
        assert_switches(&run, &[0.5, 1.0, 3.0, 3.5, 5.5]);
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    #[test]
    fn repeat_one_announces_each_pass_on_time() {
        use crate::state::RepeatMode;
        let run = run_player("repeat-on-time", &[("a", 1.0)], 0,
            // Off midway between two decisions (each pass is decided ~0.5 s
            // before it plays): passes 1–4 play.
            vec![(f64::NEG_INFINITY, Edit::Repeat(RepeatMode::One)), (3.0, Edit::Repeat(RepeatMode::Off))]);
        assert_eq!(run.played, ["a", "a", "a", "a"], "{run:?}");
        assert_switches(&run, &[1.0, 2.0, 3.0]);
    }

    #[test]
    fn crossfade_switches_at_the_overlap() {
        // With a 1 s crossfade the second track enters under the first's last
        // second: its title appears there, as its clock always started.
        let setup = Setup { crossfade_secs: 1, ..Setup::default() };
        let run = run_player_with("xfade-on-time", &[("a", 3.0), ("b", 3.0)], 0, vec![], setup);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert_switches(&run, &[2.0]);
    }

    #[test]
    fn a_skip_moves_one_past_the_audible_track() {
        // Half-second tracks: with b playing, the producer is already past c.
        // `↑` skipped from where the producer was, two or three tracks on.
        let run = run_player("skip-audible", &[("a", 0.5), ("b", 0.5), ("c", 0.5), ("d", 0.5), ("e", 0.5), ("f", 0.5)], 0,
            vec![(0.6, Edit::Skip)]);
        assert_eq!(run.played, ["a", "b", "c", "d", "e", "f"], "b was playing: c comes next, nothing passed over: {run:?}");
        assert_eq!(run.jumps, 0, "{run:?}");
    }

    #[test]
    fn a_seek_in_the_last_half_second_stays_on_the_audible_track() {
        // At 2.8 s of a, b is open and queued: a seek back 1 s is a's, which
        // plays again from 1.8 s (not b from 1.8 s), not announced as new.
        let run = run_player("seek-audible", &[("a", 3.0), ("b", 3.0)], 0, vec![(2.8, Edit::Seek(-1.0))]);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert!((run.secs - 7.0).abs() < 0.1, "2.8 s, a again from 1.8 s, then all of b: {run:?}");
        assert_switches(&run, &[4.0]);
    }

    #[test]
    fn a_seek_past_the_audible_tracks_end_is_a_skip() {
        let run = run_player("seek-past-audible", &[("a", 3.0), ("b", 3.0)], 0, vec![(2.8, Edit::Seek(5.0))]);
        assert_eq!(run.played, ["a", "b"], "{run:?}");
        assert!((run.secs - 5.8).abs() < 0.1, "2.8 s of a, then all of b from its start: {run:?}");
    }

    /// The producer stays for the keys until the last song that plays has
    /// played out, whatever became of the ones after it.
    #[test]
    fn a_seek_near_the_end_works_with_nothing_playable_left() {
        let run = run_player("broken-last", &[("a", 3.0), ("bad", -1.0)], 0, vec![(2.0, Edit::Seek(-1.0))]);
        assert_eq!(run.played, ["a"], "{run:?}");
        assert!((run.secs - 4.0).abs() < 0.1, "the next file does not open: {run:?}");
        let run = run_player("removed-last", &[("a", 3.0), ("b", 1.0)], 0,
            vec![(1.0, Edit::Remove("b")), (2.8, Edit::Seek(-1.0))]);
        assert_eq!(run.played, ["a"], "{run:?}");
        assert!((run.secs - 4.0).abs() < 0.1, "the next song was removed: {run:?}");
    }

    /// As in its last seconds (the pass after it is open by then).
    #[test]
    fn a_seek_past_the_end_of_a_repeated_track_repeats_it() {
        use crate::state::RepeatMode::{Off, One};
        let run = run_player("repeat-past-end", &[("a", 6.0), ("b", 1.0)], 0,
            vec![(f64::NEG_INFINITY, Edit::Repeat(One)), (0.5, Edit::Seek(10.0)), (2.0, Edit::Repeat(Off))]);
        assert_eq!(run.played, ["a", "a", "b"], "{run:?}");
        assert!((run.secs - 7.5).abs() < 0.2, "{run:?}");
    }

    #[test]
    fn a_wide_ring_counts_queued_frames_by_its_width() {
        // 0.5 s queued in a 5.1 ring at 48 kHz: 24,000 frames, not the
        // 72,000 a stereo count made of it (the clock started 1.5 s late).
        let cap = 6 * 96_000;
        assert_eq!(super::queued_frames(cap, cap - 6 * 24_000, 6), 24_000);
        assert_eq!(super::queued_frames(cap, cap, 2), 0);
    }

    #[test]
    fn a_track_queued_mid_track_plays_next_without_a_jump_or_a_gap() {
        // The old producer kept its own copy of the list: a queue meant a
        // jump at the next track change (a drained ring, the end of a cut).
        let run = run_player("midqueue", &[("a", 1.0), ("b", 1.0), ("c", 1.0)], 0, vec![(0.2, Edit::Queue("c"))]);
        assert_eq!(run.played, ["a", "c", "b"], "{run:?}");
        assert_eq!(run.jumps, 0);
        assert!((run.secs - 3.0).abs() < 0.01, "nothing cut: {run:?}");
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    #[test]
    fn a_track_queued_while_the_last_one_plays_follows_it_gaplessly() {
        // The list had ended for the producer; the queue reaches it while the
        // last track plays out, not after the ring has run dry.
        // Queued right after the producer was told nothing follows (its
        // first answer), with most of a 2 s last track still to play: room
        // even on a loaded runner. Without the edit check in the final wait,
        // the queued track came after the ring ran dry (20-40 ms of silence).
        let run = run_player("lastqueue", &[("a", 1.0), ("b", 2.0)], 1, vec![(-1.0, Edit::Queue("a"))]);
        assert_eq!(run.played, ["b", "a"], "{run:?}");
        assert_eq!(run.jumps, 0);
        assert!((run.secs - 3.0).abs() < 0.01, "{run:?}");
        assert!(run.gap_secs < 0.005, "gapless: {run:?}");
    }

    #[test]
    fn removing_the_playing_track_with_a_queue_plays_the_queue_in_order() {
        let run = run_player(
            "removeplaying",
            &[("a", 1.0), ("b", 1.0), ("c", 1.0), ("d", 1.0)],
            0,
            vec![(0.1, Edit::Queue("c")), (0.3, Edit::Remove("a"))],
        );
        assert_eq!(run.played, ["a", "c", "b", "d"], "{run:?}");
        assert_eq!(run.jumps, 0);
        // a stops where it was removed (about 0.3 s in); the rest plays whole.
        assert!(run.secs > 3.0 && run.secs < 3.6, "{run:?}");
    }

    #[test]
    fn a_first_track_with_no_audio_is_skipped_even_when_a_sort_moves_it() {
        // A file with a header and tags but no audio, first in the list. The
        // tag scan's auto-sort moved it to the end between main's answer
        // ("a comes next") and a's start: checked against "the track after
        // the playing one" (past the end), playback stopped before playing
        // anything. It is reported as unplayable and a plays.
        let run = run_player(
            "noaudio",
            &[("bad", 0.0), ("a", 1.0), ("b", 1.0)],
            0,
            vec![(-1.0, Edit::MoveToEnd("bad"))],
        );
        assert_eq!(run.jumps, 0, "{run:?}");
        assert_eq!(run.played, ["bad", "a", "b"], "{run:?}");
        assert!((run.secs - 2.0).abs() < 0.01, "{run:?}");
    }

    #[test]
    fn a_broken_first_track_moved_by_a_sort_before_the_first_question_is_skipped() {
        // The sort lands before the producer asks what follows the broken
        // file, which is then last: "past the end" ended the session
        // unheard. Nothing has played, so the answer is the first playable
        // track. Both kinds of broken file: one with no audio, one that does
        // not open.
        for (tag, len) in [("sortfirst-noaudio", 0.0), ("sortfirst-noopen", -1.0)] {
            let run = run_player(
                tag,
                &[("bad", len), ("a", 1.0), ("b", 1.0)],
                0,
                vec![(f64::NEG_INFINITY, Edit::MoveToEnd("bad"))],
            );
            assert_eq!(run.jumps, 0, "{tag}: {run:?}");
            assert_eq!(&run.played[1..], ["a", "b"], "{tag}: {run:?}");
            assert!((run.secs - 2.0).abs() < 0.01, "{tag}: {run:?}");
        }
    }

    #[test]
    fn a_first_track_that_does_not_open_is_skipped() {
        let run = run_player("noopen", &[("bad", -1.0), ("a", 1.0), ("b", 1.0)], 0, Vec::new());
        assert_eq!(run.jumps, 0, "{run:?}");
        assert_eq!(&run.played[1..], ["a", "b"], "{run:?}");
        assert!((run.secs - 2.0).abs() < 0.01, "{run:?}");
    }

    /// The shortest stretch of near-silence in `left` between its first and
    /// last 20 ms, as the quietest 24-sample window: a sine at 0.3 never
    /// drops below ~0.13 there, while a fresh resampler starts with ~30
    /// samples of near-silence.
    fn quietest_window(left: &[f32], rate: u32) -> f32 {
        let edge = rate as usize / 50;
        left[edge..left.len() - edge]
            .windows(24)
            .map(|w| w.iter().fold(0.0f32, |m, x| m.max(x.abs())))
            .fold(f32::INFINITY, f32::min)
    }

    #[test]
    fn a_track_queued_while_the_last_one_plays_keeps_the_resampled_join() {
        // 44.1 kHz files on a 48 kHz output. The resampler used to be
        // flushed as soon as the list ran out, so a track queued while the
        // last one played out started with a fresh resampler: its start-up
        // latency is a dip of near-silence at the join. Held until ~0.5 s is
        // left, the queued track continues through the same resampler.
        let setup = Setup { file_rate: 44100, out_rate: 48000, crossfade_secs: 0 };
        let run = run_player_with("resampledqueue", &[("a", 1.0), ("b", 2.0)], 1, vec![(-1.0, Edit::Queue("a"))], setup);
        assert_eq!(run.played, ["b", "a"], "{run:?}");
        assert_eq!(run.jumps, 0);
        assert!(run.gap_secs < 0.005, "{run:?}");
        let quiet = quietest_window(&run.left, 48000);
        assert!(quiet > 0.05, "a dip at the join: {quiet}");
    }

    #[test]
    fn a_track_queued_while_the_last_one_plays_is_crossfaded_into() {
        // With crossfade on, the last track's held tail used to be played out
        // plain as soon as the list ran out: a queued track then came after
        // it with no overlap. Held, it fades under the queued track — the
        // two play 1 s overlapped, so 3 s of tracks take 2 s.
        let setup = Setup { crossfade_secs: 1, ..Setup::default() };
        let run = run_player_with("xfadequeue", &[("a", 1.0), ("b", 2.0)], 1, vec![(-1.0, Edit::Queue("a"))], setup);
        assert_eq!(run.played, ["b", "a"], "{run:?}");
        assert_eq!(run.jumps, 0);
        assert!((run.secs - 2.0).abs() < 0.02, "overlapped by the crossfade: {run:?}");
    }

    #[test]
    fn a_track_queued_while_a_broken_file_is_skipped_still_plays_next() {
        // a plays; the producer was told b (broken) comes next, and d is
        // queued meanwhile: d now sits right after a, before b. Asked "what
        // follows b?", the producer was sent on to c and d never played.
        let run = run_player(
            "brokenqueue",
            &[("a", 1.0), ("b", -1.0), ("c", 1.0), ("d", 1.0)],
            0,
            vec![(-1.0, Edit::Queue("d"))],
        );
        assert_eq!(run.jumps, 0, "{run:?}");
        assert_eq!(run.played, ["a", "d", "c"], "{run:?}");
        assert!((run.secs - 3.0).abs() < 0.01, "{run:?}");
    }

    #[test]
    fn a_trim_length_past_the_end_of_counting_keeps_the_track() {
        let g = crate::gapless::Gapless { delay: 10, length: Some(u64::MAX), padding: 0 };
        assert_eq!(gapless_keep(g, 0, 100), (10, 100));
    }

    #[test]
    fn more_channels_than_a_layout_names_play_in_stereo_at_their_speed() {
        let frames = 4800;
        let p = tmp_wav("twelve");
        write_wav(&p, 48_000, 12, WavFmt::F32, &vec![0.1; frames * 12]);
        // The width Keet picks for it on a 7.1 device.
        let pos = crate::channels::file_positions(None, 12);
        let width = crate::channels::width_for(&pos, 8, &crate::channels::DeviceOrder::Wave, false);
        assert_eq!(width, 2);
        assert_eq!(run_chain_wide(&[p], 48_000, width).len(), frames * 2);
    }

    #[test]
    fn a_file_that_does_not_fit_the_wide_ring_plays_from_the_front_pair() {
        // Stereo in a ring opened six wide (a server's listing that was wrong,
        // the stereo link of a 5.1 stream).
        let p = tmp_wav("stereo_in_six");
        write_wav(&p, 48_000, 2, WavFmt::F32, &interleave(&[vec![0.25; 4800], vec![-0.5; 4800]]));
        let out = run_chain_wide(&[p], 48_000, 6);
        assert_eq!(out.len(), 4800 * 6, "at its own speed");
        assert!(out.chunks(6).all(|f| f == [0.25, -0.5, 0.0, 0.0, 0.0, 0.0]), "{:?}", &out[..6]);
    }

    #[test]
    fn a_multichannel_album_has_no_break_at_its_joins() {
        // One tone cut in two, resampled and equalised: as the whole file.
        let full = sine(44100, 1.0, 60.0, 0.2);
        let wide = |name: &str, s: &[f32]| {
            let p = tmp_wav(name);
            write_wav(&p, 44_100, 6, WavFmt::F32, &interleave(&vec![s.to_vec(); 6]));
            p
        };
        let (a, b) = full.split_at(22_050 + 123);
        let run = |paths: &[PathBuf]| {
            WIDE_FOR_TEST.with(|w| w.set(Some(6)));
            let out = run_chain_state(paths, 48_000, RgMode::Off, 0, false, Some(1)).0;
            WIDE_FOR_TEST.with(|w| w.set(None));
            out
        };
        let split = run(&[wide("wide_join_a", a), wide("wide_join_b", b)]);
        let whole = run(&[wide("wide_join_w", &full)]);
        assert_eq!(split.len(), whole.len());
        let err = max_abs_diff(&split, &whole);
        assert!(err < 1e-4, "the join differs by {err}");
    }

    #[test]
    fn a_limited_multichannel_track_lights_the_clip_lamp() {
        let p = tmp_wav("wide_clip");
        write_wav(&p, 48_000, 6, WavFmt::F32, &interleave(&vec![sine(48_000, 0.5, 60.0, 0.95); 6]));
        WIDE_FOR_TEST.with(|w| w.set(Some(6)));
        let (_, state) = run_chain_state(&[p], 48_000, RgMode::Off, 0, false, Some(1)); // Bass Boost
        WIDE_FOR_TEST.with(|w| w.set(None));
        assert!(state.clipping.load(Ordering::Relaxed));
    }

    #[test]
    fn a_track_shorter_than_the_crossfade_leaves_the_last_fade_whole() {
        // 3 s of 0.5, then 1 s of silence, crossfaded over 2 s: 1 s alone, a
        // fade of 2 s, the silence ending halfway through it.
        let dc = |name: &str, secs: f32, v: f32| {
            let p = tmp_wav(name);
            write_wav(&p, 44_100, 2, WavFmt::F32, &vec![v; (44_100.0 * secs) as usize * 2]);
            p
        };
        let (a, b) = (dc("xf_short_a", 3.0, 0.5), dc("xf_short_b", 1.0, 0.0));
        let out = run_chain_with(&[a.clone(), b.clone()], 44_100, RgMode::Off, 2, false, None);
        assert_eq!(out.len(), 3 * 88_200, "the fade runs its 2 s");
        let jump = out.windows(3).map(|w| (w[2] - w[0]).abs()).fold(0.0, f32::max);
        assert!(jump < 0.001, "cut off by {jump}");
        // Under the track after the short one too (as quiet at the end).
        let out = run_chain_with(&[a, b, dc("xf_short_c", 3.0, 0.0)], 44_100, RgMode::Off, 2, false, None);
        assert_eq!(out.len(), (1 + 3) * 88_200);
        assert!(out[88_200 + 88_200 + 4_410] > 0.05, "a is still fading when b has ended");
        // A track with no audio takes nothing of it.
        let run = run_player_with("xf-none", &[("a", 3.0), ("b", 0.0)], 0, vec![], Setup { crossfade_secs: 2, ..Setup::default() });
        assert!((run.secs - 3.0).abs() < 0.05, "{run:?}");
    }

    #[test]
    fn a_file_that_crashes_symphonia_is_a_skip() {
        let good = |name: &str| {
            let p = tmp_wav(name);
            write_wav(&p, 44_100, 2, WavFmt::F32, &vec![0.1; 9600]);
            p
        };
        let bad = tmp_wav("crasher");
        std::fs::write(&bad, crate::dsd::crasher::FILE).unwrap();
        // Asked by the main thread, where a panic ends Keet.
        assert_eq!(crate::audio::track_playback(&PlayerState::new(), &bad.clone().into()), None);
        // Asked and opened by the producer: the songs round it play whole.
        let (out, state) = run_from(&[good("crash_a").into(), bad.clone().into(), good("crash_b").into()], 0, None);
        assert_eq!(out.len(), 2 * 9600);
        assert!(state.is_unplayable(&bad.into()));
    }

    #[test]
    fn a_skip_late_in_the_last_track_ends_it() {
        // Decoded to its end by then, its audio still in the ring.
        let run = run_player("skip-last", &[("a", 3.0)], 0, vec![(1.5, Edit::Skip)]);
        assert!((run.secs - 1.5).abs() < 0.1, "{run:?}");
    }

    #[test]
    fn a_skip_is_not_held_up_by_a_long_crossfade_tail() {
        // The last track's held 6 s, more than the ring takes.
        let run = run_player_with("skip-tail", &[("a", 9.0)], 0, vec![(5.0, Edit::Skip)], Setup { crossfade_secs: 6, ..Setup::default() });
        assert!((run.secs - 5.0).abs() < 0.2, "{run:?}");
        // One pushed before a rate change: `↑` ends it, main takes the key.
        let state = Arc::new(PlayerState::new());
        state.next();
        let (mut producer, _consumer) = rtrb::RingBuffer::<f32>::new(8);
        let st = Arc::clone(&state);
        let t = thread::spawn(move || push_held_tail(&mut producer, &st, &mut vec![0.0; 64].into()));
        thread::sleep(Duration::from_millis(200));
        let done = t.is_finished();
        state.quit();
        t.join().unwrap();
        assert!(done, "waited for a ring nobody empties");
    }
}
