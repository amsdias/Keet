//! The playback loop. `main` sets everything up and hands it to a [`Player`];
//! the loop is then `start_track` once per track start (a skip, a jump, a
//! respawn after a rate change or a device recovery) and `tick` once per pass
//! of the steady-state loop. Each step answers with a [`Flow`] saying whether
//! playback goes on, starts the next track, or ends.

use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait};

use crate::audio;
use crate::cover;
use crate::crossfeed::{self, CrossfeedPreset};
use crate::decode::{self, await_consumer_drain, decode_playlist, Lineup as _};
use crate::effects::{self, EffectsPreset};
use crate::eq::{self, EqPreset};
use crate::media_keys;
use crate::playlist::{next_cycle, shuffle_list};
use crate::resume::ResumeState;
use crate::state::{self, PlayerState, UiState, ViewMode, VizMode, VIZ_BUFFER_SIZE};
use crate::theme;
use crate::ui::{self, arm_auto_sort, format_time, poll_auto_sort, poll_input, poll_library_tree};
use crate::viz::{StatsMonitor, VizAnalyser};
use crate::{
    build_resume_state, locked_rate_note, open_output, output_failed, rate_label, retry_at, schedule_retry,
    OUTPUT_PROVEN_AFTER,
    repaint_if_needed, spawn_cover_worker, spawn_lyrics_worker, PRODUCER_THREAD,
};

/// What the loop does next.
pub enum Flow {
    /// Carry on with the current track.
    Continue,
    /// (Re)start playback at `ui.current` — `start_track` runs again.
    NextTrack,
    /// Stop: quit, the end of the playlist, or a thread that died.
    Quit,
}

/// Everything the playback loop works with.
///
/// Field order matters for drop order (first declared, first dropped): the
/// stream goes BEFORE `device_restore`, so a DAC's format is only ever put
/// back with no stream open (see audio::DeviceRestore).
pub struct Player {
    // --- output ---
    pub stream: Option<audio::Output>,
    pub device_restore: audio::DeviceRestore,
    pub device: cpal::Device,
    /// The ring's producer end. The producer thread owns it while it runs and
    /// hands it back when joined.
    pub prod: Option<rtrb::Producer<f32>>,
    pub viz_cons: rtrb::Consumer<f32>,
    pub stream_rate: u32,
    pub out_channels: u16,
    pub buffer_size: cpal::BufferSize,
    pub host: cpal::Host,

    // --- the session ---
    pub state: Arc<PlayerState>,
    pub ui: UiState,
    pub playlist: Vec<crate::track::Track>,
    pub eq_presets: Arc<Vec<EqPreset>>,
    pub fx_presets: Arc<Vec<EffectsPreset>>,
    pub cf_presets: Arc<Vec<CrossfeedPreset>>,
    pub hq_resampler: bool,
    pub crossfade_secs: u32,
    /// `--device` (or the resumed one): the output does not follow the
    /// system default then.
    pub device_arg: Option<String>,
    /// Resume-state writes go to a saver thread; None once closed for exit.
    pub save_tx: Option<Sender<ResumeState>>,
    pub media_controls: Option<souvlaki::MediaControls>,
    pub stats: StatsMonitor,
    /// Where to start the next track (seconds): a resumed session, or the
    /// point a device recovery interrupted.
    pub resume_position: i64,
    /// Whether any audio has played, and the files skipped as unplayable —
    /// for the line printed on exit when nothing could be played.
    heard_any: bool,
    skipped: Vec<String>,

    // --- frame state ---
    /// The terminal the frames are drawn on.
    pub term: crate::tui::Term,
    /// Clear the screen before the next draw (a resize, a theme or layout
    /// change): ratatui then redraws every cell and every image is sent again.
    pub full_repaint: bool,
    /// The window size the last frame was drawn for. ratatui clears the
    /// screen itself when it changes, which takes the images with it, so a
    /// change is a full repaint even before the resize event arrives.
    pub drawn_size: (u16, u16),
    /// A dialog was open over the last frame (see `ui::overlay_open`).
    pub overlay_shown: bool,
    /// The Kitty analysis-spectrogram image was placed last frame (so it can
    /// be deleted, by id, when the user switches away from that mode).
    pub prev_viz_image_shown: bool,
    pub last_transition_count: usize,
    pub last_device_poll: Instant,
    /// Started in shared mode because last session's exclusive device was
    /// missing: its id, saved so the next launch is exclusive again.
    exclusive_away: Option<String>,
    /// Whether a device takes DoP (see `PlayerSetup`).
    dop_devices: Vec<String>,
    dop_flag: bool,
    /// The device exclusive mode is pinned to, by id, noted while it plays:
    /// once it is gone its handle cannot say who it was (CoreAudio).
    exclusive_id: Option<String>,
    /// Exclusive mode's device was unplugged: its id and name, while Keet
    /// plays on in shared mode on the default and watches for it
    /// (`watch_exclusive_home`), and the last look.
    exclusive_home: Option<(String, String)>,
    last_home_poll: Instant,
    /// When the session was last saved (`SAVE_EVERY`).
    last_save: Instant,
    /// When recovery first missed the exclusive device (see `HOME_GRACE`).
    home_missing_since: Option<Instant>,
    /// The ASIO driver of the exclusive device would not reload (`home_look`).
    asio_lost: bool,
    /// The endpoint the output was last opened on (`audio::device_key`, read
    /// as it opened): a default-device handle names whatever the default is
    /// NOW (cpal resolves it on every call), so only this says where the
    /// stream plays.
    stream_endpoint: Option<String>,
    /// A stream kept after an invalidation, watched (`on_invalidated`).
    liveness: Liveness,
    /// The device came back: the next recovery opens it exclusively.
    returning_home: Option<cpal::Device>,
    /// Shared mode and the device `--device` names.
    named: Named,
    /// When to look whether an ASIO open re-created the device's endpoint
    /// (`follow_recreated_device`).
    device_check_at: Option<Instant>,
    /// A track held on a lost server (`handle_server_lost`).
    server_hold: ServerHold,
    /// The output waiting for a slow server (`update_buffering`).
    buffering: Buffering,
    /// Plays started from the top (`update_scrobble` tells them apart).
    play_starts: u64,
    /// The play being told to its server: (transition, start) key, track, counted.
    scrobble: Option<ToldPlay>,
    /// Where the next producer starts, to the sample (a held track taken up
    /// again); `resume_position` is whole seconds.
    start_exact: Option<f64>,
    /// When the last producer's ring had played out (`let_tail_out`).
    ended_at: Option<Instant>,
    /// Media-key now-playing throttle (see `render_frame`).
    pub last_mk_push: Instant,
    pub last_mk_paused: bool,

    // --- the track playing ---
    producer: Option<JoinHandle<rtrb::Producer<f32>>>,
    filename: String,
    track_ext: String,
    track_info: String,
    /// The track whose format the screen shows (`track_info` and the
    /// producer's atomics): another one starting forgets it first.
    format_for: Option<crate::track::Track>,
    viz_analyser: VizAnalyser,
    viz_scratch: Vec<f32>,
    last_ui: Instant,
    /// When playback was last seen running (see `VIZ_SETTLE`).
    last_playing: Instant,
}

/// What `main` hands over to start playback.
pub struct PlayerSetup {
    pub stream: audio::Output,
    pub device_restore: audio::DeviceRestore,
    pub device: cpal::Device,
    pub prod: rtrb::Producer<f32>,
    pub viz_cons: rtrb::Consumer<f32>,
    pub stream_rate: u32,
    pub out_channels: u16,
    pub buffer_size: cpal::BufferSize,
    pub host: cpal::Host,
    pub state: Arc<PlayerState>,
    pub ui: UiState,
    pub playlist: Vec<crate::track::Track>,
    pub eq_presets: Arc<Vec<EqPreset>>,
    pub fx_presets: Arc<Vec<EffectsPreset>>,
    pub cf_presets: Arc<Vec<CrossfeedPreset>>,
    pub hq_resampler: bool,
    pub crossfade_secs: u32,
    pub device_arg: Option<String>,
    pub save_tx: Sender<ResumeState>,
    pub media_controls: Option<souvlaki::MediaControls>,
    pub resume_position: i64,
    /// `config.json` `dop_devices` and `--dop`: whether a device takes DoP.
    pub dop_devices: Vec<String>,
    pub dop_flag: bool,
    /// Exclusive mode wanted, its device missing at startup: shared mode,
    /// and the session saved as exclusive (`Player::save`).
    pub exclusive_away: Option<String>,
}

/// How long repeat-all waits before the next round when the last one found
/// nothing it could play.
const ROUND_PAUSE: Duration = Duration::from_secs(2);

/// How long the music waits for the sources to be read again between two
/// rounds. Longer (a silent server, a big library on a slow drive), the round
/// starts with the list as it is and the reading goes on behind it.
const REREAD_WAIT: Duration = Duration::from_secs(5);

/// A new round of repeat-all tries every file again (one that would not open
/// may be on a drive that is back). Returns how long to wait before it: a
/// round that played nothing would spin.
fn new_round(state: &PlayerState, playlist: &[crate::track::Track]) -> Duration {
    let none_played = playlist.iter().all(|t| state.is_unplayable(t));
    state.forget_unplayable(false);
    if none_played { ROUND_PAUSE } else { Duration::ZERO }
}

impl Player {
    pub fn new(s: PlayerSetup) -> Self {
        let stream_rate = s.stream_rate;
        let exclusive_id = if s.state.exclusive.load(Ordering::Relaxed) { audio::device_key(&s.device) } else { None };
        let stream_endpoint = audio::device_key(&s.device);
        let named = match &s.device_arg {
            Some(name) if audio::is_named(&s.device, name) => Named::Playing,
            _ => Named::No,
        };
        // Startup's open may have changed an ASIO driver's clock too.
        let device_check_at = (s.state.exclusive.load(Ordering::Relaxed) && s.state.asio_device.load(Ordering::Relaxed))
            .then(|| Instant::now() + DEVICE_SETTLE);
        Self {
            stream: Some(s.stream),
            device_restore: s.device_restore,
            device: s.device,
            prod: Some(s.prod),
            viz_cons: s.viz_cons,
            stream_rate,
            out_channels: s.out_channels,
            buffer_size: s.buffer_size,
            host: s.host,
            state: s.state,
            ui: {
                let mut ui = s.ui;
                ui.eq_preset_names = s.eq_presets.iter().map(|p| p.name.clone()).collect();
                ui
            },
            playlist: s.playlist,
            eq_presets: s.eq_presets,
            fx_presets: s.fx_presets,
            cf_presets: s.cf_presets,
            hq_resampler: s.hq_resampler,
            crossfade_secs: s.crossfade_secs,
            device_arg: s.device_arg,
            save_tx: Some(s.save_tx),
            media_controls: s.media_controls,
            stats: StatsMonitor::new(),
            resume_position: s.resume_position,
            heard_any: false,
            skipped: Vec::new(),
            term: crate::tui::terminal().expect("the backend's size never fails"),
            full_repaint: true,
            drawn_size: (0, 0),
            overlay_shown: false,
            prev_viz_image_shown: false,
            last_transition_count: 0,
            last_device_poll: Instant::now(),
            exclusive_id,
            exclusive_away: s.exclusive_away,
            dop_devices: s.dop_devices,
            dop_flag: s.dop_flag,
            exclusive_home: None,
            last_home_poll: Instant::now(),
            last_save: Instant::now(),
            home_missing_since: None,
            asio_lost: false,
            stream_endpoint,
            liveness: Liveness::default(),
            returning_home: None,
            named,
            device_check_at,
            server_hold: ServerHold::default(),
            buffering: Buffering::default(),
            play_starts: 0,
            scrobble: None,
            start_exact: None,
            ended_at: None,
            last_mk_push: Instant::now() - Duration::from_secs(2),
            last_mk_paused: false,
            producer: None,
            filename: String::new(),
            track_ext: String::new(),
            track_info: String::new(),
            format_for: None,
            viz_analyser: VizAnalyser::new(stream_rate),
            viz_scratch: Vec::with_capacity(VIZ_BUFFER_SIZE),
            last_ui: Instant::now(),
            last_playing: Instant::now(),
        }
    }

    /// Run until quit or the end of the playlist.
    pub fn run(&mut self) {
        'playlist: loop {
            match self.start_track() {
                Flow::Quit => break,
                Flow::NextTrack => continue,
                Flow::Continue => {}
            }
            loop {
                match self.tick() {
                    Flow::Continue => {}
                    Flow::NextTrack => continue 'playlist,
                    Flow::Quit => break 'playlist,
                }
            }
        }
    }

    /// Why nothing played, when nothing did: the files skipped as unplayable
    /// (the error the producer left last included). None once anything played.
    pub fn nothing_played_note(&mut self) -> Option<String> {
        if self.heard_any || self.state.produced_audio.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(err) = self.state.decode_error.lock().ok().and_then(|mut e| e.take()) {
            self.skipped.push(err.full());
        }
        (!self.skipped.is_empty()).then(|| self.skipped.join("; "))
    }

    /// Show a skipped file on the status line, and keep it for the exit note.
    fn report_skip(&mut self, err: state::SkipError) {
        // Queued, not a routine status: "Sorted by tags" replaced that within
        // 2 s, and a startup notice on screen kept it from showing at all.
        self.ui.queue_notice(format!("Skip: {}", err.short()), Duration::from_secs(4));
        if !self.heard_any && self.skipped.len() < 5 {
            self.skipped.push(err.full());
        }
    }

    /// Queue a resume-state save (written off the main thread).
    fn save(&mut self) {
        self.last_save = Instant::now();
        if let Some(tx) = &self.save_tx {
            let mut rs = build_resume_state(
                &self.ui, &self.playlist, &self.state,
                &self.eq_presets, &self.fx_presets, &self.cf_presets, &self.device_arg,
            );
            // Away from its unplugged device, the session is still an
            // exclusive one: the next launch opens the DAC exclusively.
            if let Some((id, _)) = &self.exclusive_home {
                rs.exclusive = Some(true);
                rs.exclusive_device = Some(id.clone());
            } else if self.state.exclusive.load(Ordering::Relaxed) {
                rs.exclusive_device = self.exclusive_id.clone();
            } else if let Some(id) = &self.exclusive_away {
                rs.exclusive = Some(true);
                rs.exclusive_device = (!id.is_empty()).then(|| id.clone());
            }
            let _ = tx.send(rs);
        }
    }

    /// Stop queueing saves, so the saver thread can finish and be joined.
    pub fn close_saves(&mut self) {
        self.save_tx = None;
    }

    /// Give the output back: close the stream, then restore every device
    /// format exclusive mode changed and release hog mode — in that order.
    pub fn release_output(&mut self) {
        self.stream = None;
        #[cfg(target_os = "windows")]
        crate::asio_out::release(&self.state);
        self.device_restore.restore();
    }

    /// Join the producer thread, taking its ring end back. False if the
    /// thread died (nothing to recover: quit).
    fn join_producer(&mut self) -> bool {
        match self.producer.take().map(JoinHandle::join) {
            Some(Ok(p)) => {
                self.prod = Some(p);
                true
            }
            Some(Err(_)) => false,
            None => true,
        }
    }

    /// Repaint the whole screen when the layout changed (resize, theme, full
    /// window), or show the too-small screen.
    fn repaint_screen(&mut self) {
        // A dialog opening or closing repaints when an image is involved: no
        // image goes under one, so they go and come back (see
        // `tui::withhold_images_under`).
        let overlay = ui::overlay_open(&self.ui);
        if overlay != self.overlay_shown {
            self.overlay_shown = overlay;
            if ui::overlay_change_repaints(&self.ui) {
                self.ui.terminal_resized = true;
            }
        }
        // The size the frame is drawn at (`tui::window`: a 0×0 pty reads as
        // 80×24). The raw size made such a pty the too-small screen for good.
        let (w, h) = crate::tui::window();
        let (w, h) = (w as usize, h as usize);
        if crate::ui::window_too_small(w, h) {
            if !self.ui.too_small {
                // Entering: wipe the frame and every image, and forget that
                // any image block is still in place.
                self.ui.too_small = true;
                if matches!(cover::detect_protocol(), cover::GraphicsProtocol::Kitty) {
                    crate::term::out!("{}{}", cover::kitty_clear_escape(), cover::viz_image_clear_escape());
                }
                self.full_repaint = true;
                self.ui.cover_block_intact = false;
                self.ui.cover_dirty_frame = true;
                self.ui.spectro_block_intact = false;
                self.prev_viz_image_shown = false;
            }
            return;
        }
        if self.ui.too_small {
            // Leaving: a full repaint.
            self.ui.too_small = false;
            self.ui.terminal_resized = true;
        }
        if repaint_if_needed(&mut self.ui) {
            self.full_repaint = true;
            self.prev_viz_image_shown = false; // the repaint cleared any viz image
        }
    }

    /// The status block, drawn as one frame: ratatui writes the cells that
    /// changed, then the images placed over blank cells go out after them.
    /// A Sixel or iTerm2 image that moved or went away may still show where
    /// ratatui thinks the cells are blank; then the screen is cleared and the
    /// frame drawn again (see `tui::stale_image_cells`).
    fn draw_status(&mut self) {
        let mut repaint = std::mem::take(&mut self.full_repaint);
        let size = crate::tui::window();
        if size != self.drawn_size {
            self.drawn_size = size;
            repaint = true;
            // Windows Terminal keeps Sixel pixels in cells a clear does not
            // reach (they passed the console layer as an image, so to it the
            // cells were blank all along): after a zoom the old spectrogram
            // stuck out past the new one until the window was resized. A
            // fresh alternate screen holds no images. Inside the frame's
            // synchronized update, so the switch does not show.
            if crate::tui::sixel_survives_clear() {
                crate::term::out!("\x1B[?1049l\x1B[?1049h");
            }
        }
        // Where this frame's draw begins: a pass thrown away for a repaint is
        // dropped from the output (sent, it doubled the frame's bytes through
        // ConPTY each time a Sixel image moved).
        let start = crate::term::mark();
        let once = ui::DrawOnce::of(&self.ui);
        loop {
            if repaint {
                let _ = self.term.clear();
                crate::tui::forget_images();
            }
            let current_eq = &self.eq_presets[self.state.eq_index()];
            let current_fx = &self.fx_presets[self.state.effects_index()].name;
            let current_cf = &self.cf_presets[self.state.crossfeed_index()].name;
            let mut cx = ui::Ctx {
                state: &self.state,
                ui: &mut self.ui,
                name: &self.filename,
                track_info: &self.track_info,
                ext: &self.track_ext,
                eq_preset: current_eq,
                fx_name: current_fx,
                cf_name: current_cf,
                stats: &mut self.stats,
                playlist: &self.playlist,
                analyser: &self.viz_analyser,
                repaint,
            };
            let _ = self.term.draw(|f| ui::draw(f, &mut cx));
            if !repaint && crate::tui::stale_image_cells() {
                crate::tui::discard_images();
                crate::term::rewind(start);
                once.restore(&mut self.ui);
                repaint = true;
                continue;
            }
            // Delete the Kitty analysis-spectrogram image (by id) when this
            // frame no longer draws it — leaving the mode, a panel docked
            // into its slot, a dialog over it. The image is a graphics
            // overlay, so unlike the text viz it isn't painted over. Judged
            // by what THIS draw placed: judged before it, by the last frame,
            // a docked panel's first frame (then the idle rate's 250 ms)
            // stayed under the old image.
            let kitty = matches!(cover::detect_protocol(), cover::GraphicsProtocol::Kitty);
            if kitty_viz_gone(&mut self.prev_viz_image_shown, kitty) {
                crate::term::out!("{}", cover::viz_image_clear_escape());
            }
            crate::tui::emit_images();
            break;
        }
    }

    /// One frame for the wait loops (startup buffering, rate change): a full
    /// repaint if one is due, then the status block, as one synchronized
    /// update (DEC mode 2026: presented atomically, so terminals — notably
    /// Windows Terminal — don't show the erase-then-repaint as flicker).
    fn paint_wait_frame(&mut self) {
        // Media keys are pumped here too, so a pause pressed during a wait
        // (start-of-track buffering, a rate change, the repeat-all rebuild)
        // takes effect then, not after it.
        pump_media_keys(&self.state, &mut self.ui);
        // Keys edit the list in a wait too: its tree is drawn as it is now.
        poll_library_tree(&mut self.ui, &self.playlist);
        crate::term::out!("\x1B[?2026h");
        self.repaint_screen();
        self.draw_status();
        crate::term::out!("\x1B[?2026l");
        crate::term::flush();
    }

    /// A theme switch changes the cover slot's cell size, and half-block and
    /// Sixel bake that in at decode time — so re-decode rather than stretch.
    /// Cheap: local sources are hit first and the worker is generation-counted
    /// like any other cover load.
    fn reload_cover_if_resized(&mut self) {
        if self.ui.cover_resize_pending {
            self.ui.cover_resize_pending = false;
            if let Some(path) = self.playlist.get(self.ui.current).cloned() {
                spawn_cover_worker(&mut self.ui, path, cover::CoverSize::for_theme(self.state.theme_kind()));
            }
        }
    }

    /// A DSD track converted in exclusive mode says why, once per reason
    /// per session ("DSD → PCM" alone left the fix unsaid).
    fn note_dsd_conversion(&mut self) {
        let state = &self.state;
        let dsd = state.dsd_rate.load(Ordering::Relaxed);
        if dsd == 0 {
            return;
        }
        let caps = state.exclusive_caps.lock().ok().and_then(|c| c.clone());
        let Some(note) = crate::dsd::pcm_reason(
            dsd,
            state.channels.load(Ordering::Relaxed),
            state.exclusive.load(Ordering::Relaxed),
            state.dop_device.load(Ordering::Relaxed),
            state.asio_device.load(Ordering::Relaxed),
            caps.as_ref(),
            state.stream_mode(),
        ) else {
            return;
        };
        if !self.ui.dsd_notes_shown.contains(&note) {
            self.ui.queue_notice(note.clone(), Duration::from_secs(8));
            self.ui.dsd_notes_shown.push(note);
        }
    }

    /// "03:42 • 16bit stereo • 44100Hz" for the track the producer published.
    fn build_track_info(&self) -> String {
        let state = &self.state;
        let src_rate = state.sample_rate.load(Ordering::Relaxed) as u32;
        let channels = state.channels.load(Ordering::Relaxed);
        let bits = state.bits_per_sample.load(Ordering::Relaxed);
        let ch_str = crate::signal::channel_label(channels, state.ring_channels.load(Ordering::Relaxed));
        let dsd = state.dsd_rate.load(Ordering::Relaxed);
        let rate_str = if dsd > 0 {
            crate::signal::dsd_info(dsd, state.stream_mode(), src_rate)
        } else {
            rate_label(src_rate, self.stream_rate, state)
        };
        // 0 = a lossy codec: it has no bit depth to show.
        let depth = if bits > 0 && dsd == 0 { format!("{bits}bit ") } else { String::new() };
        format!("{} • {depth}{ch_str} • {rate_str}", format_time(state.total_secs()))
    }

    /// Push the current track's title/artist/album to the OS now-playing
    /// widget. The cache supplies them once the scan has reached this track;
    /// until then the display name stands in for the title (the same fallback
    /// the UI itself uses).
    fn publish_now_playing(&mut self, position_secs: f64) {
        if let Some(ref mut mc) = self.media_controls {
            let (mk_artist, mk_album) = self.ui.metadata_cache.artist_album(self.ui.current);
            let mk_title = self.ui.metadata_cache.title(self.ui.current).unwrap_or_else(|| self.filename.clone());
            media_keys::update_metadata(mc, &mk_title, mk_artist.as_deref(), mk_album.as_deref(), self.state.total_secs(), self.ui.art_url.as_deref());
            media_keys::update_playback(mc, self.state.is_paused(), position_secs);
        }
    }

    // ------------------------------------------------------------------------
    // Track start
    // ------------------------------------------------------------------------

    /// Start playback at `ui.current`: the repeat cycle at the end of the
    /// list, the device rate for the track (exclusive mode), a new producer,
    /// then the wait for its first audio.
    fn start_track(&mut self) -> Flow {
        if self.state.should_quit() {
            return Flow::Quit;
        }
        if self.ui.current >= self.playlist.len() && !self.repeat_cycle() {
            self.let_tail_out();
            // Played to its end: the next launch starts at the top.
            self.save();
            return Flow::Quit;
        }

        // Reset state for new producer
        let state = Arc::clone(&self.state);
        state.current_track.store(self.ui.current, Ordering::Relaxed);
        state.producer_done.store(false, Ordering::Relaxed);
        // A seek still pending here was aimed at audio a finished producer no
        // longer plays (pressed during a rate-change drain, or just before a
        // skip/jump). Left in place, the new producer would apply it to a
        // different track. A resume position is re-issued below, after this.
        state.take_seek();
        state.track_info_ready.store(false, Ordering::Relaxed);
        state.skip_next.store(false, Ordering::Relaxed);
        state.skip_prev.store(false, Ordering::Relaxed);
        state.buffer_level.store(0, Ordering::Relaxed);
        if let Ok(mut err) = state.decode_error.lock() { *err = None; }

        // Another track than the one whose format is shown (a jump, the
        // repeat-all wrap): nothing of the last one stays with its title. The
        // output may switch first — an ASIO clock change, seconds on a
        // Scarlett — and that frame showed the new title over the last
        // track's format, verdict, clock, cover and lyrics. Its cover is
        // looked for now, its lyrics once it is open (the lookup needs its
        // length); the same track (a recovery) keeps all of it.
        let track_path = self.playlist[self.ui.current].clone();
        let new_track = self.format_for.as_ref() != Some(&track_path);
        if new_track {
            state.forget_track_format();
            self.track_info.clear();
            self.ui.await_lyrics();
            self.ui.art_url = None;
            spawn_cover_worker(&mut self.ui, track_path.clone(), cover::CoverSize::for_theme(state.theme_kind()));
        }
        self.filename = self.ui.metadata_cache.display_name(self.ui.current, &track_path);
        self.track_ext = track_path.ext_hint().unwrap_or_default().to_lowercase();

        if let Some(output) = self.output_for_track() {
            // Exclusive mode: the open can take seconds, and nothing is read
            // from the keyboard meanwhile.
            if state.exclusive.load(Ordering::Relaxed) {
                if let Some(flow) = self.settle_skip() {
                    return flow;
                }
            }
            let (target, mode, layout) = output;
            self.let_tail_out();
            state.set_stream_mode(mode);
            state.set_ring(&layout);
            // Stream first, then the rate (see handle_rate_change): no stream
            // may be alive while the rate changes.
            self.stream = None;
            self.reopen_output(self.stream_rate, target, false);
        }

        self.ended_at = None;

        // Resume (the saved session, every recovery): the producer opens the
        // track there. Sent as a seek once it was open, it came after the
        // producer had pushed the track's start (a playing stream played a few
        // ms of it) and the clock read 00:00 until the seek's drain was done.
        let start_at = self.start_exact.take().or((self.resume_position > 0).then_some(self.resume_position as f64));
        self.resume_position = 0;
        // The clock now, not once the track is open: a session saved before
        // that (quitting while a server's song connects) kept its place at 0.
        if let Some(at) = start_at {
            state.samples_played.store((at * self.stream_rate as f64) as u64, Ordering::Relaxed);
        }
        self.stop_buffering();
        // A play from the top is a new play; one taken up where it stopped
        // (a resume, a recovery, a held server) goes on counting as before.
        if start_at.is_none() {
            self.play_starts += 1;
        }
        let transitions = state.track_transition_count.load(Ordering::Acquire);
        self.spawn_producer(start_at);

        // Stage 1: wait for the producer to open the file and publish track info.
        // Once this is set, sample rate / bits / duration are available so we can
        // build track_info and show the new status line while the buffer fills
        // underneath us. A file on disk usually takes < 50 ms: nothing is drawn.
        // A slow server (or disk) takes seconds, and the screen must follow the
        // keys meanwhile: a second Esc quit with "Quit?" never shown.
        let opening = Instant::now();
        let remote = track_path.local_path().is_none();
        while awaiting_open(&state) {
            poll_input(&state, &mut self.ui, &mut self.playlist);
            // A list opened meanwhile jumps to its first song, which ends this
            // wait: a silent server's song held it back for 15 s.
            ui::poll_source(&state, &mut self.ui, &mut self.playlist);
            if opening.elapsed() < OPEN_UNSEEN {
                pump_media_keys(&state, &mut self.ui); // every wait pumps them (see paint_wait_frame)
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            if remote && self.ui.status_idle() && self.ui.standing.is_none() {
                self.ui.set_status_brief("connecting…".to_string(), Duration::from_millis(300));
            }
            self.reload_cover_if_resized();
            self.paint_wait_frame();
            thread::sleep(Duration::from_millis(20));
        }

        if unopened_for_the_loop(&state) {
            return Flow::Continue;
        }

        // If producer failed before track info, skip
        if state.producer_done.load(Ordering::Relaxed)
           && !state.track_info_ready.load(Ordering::Relaxed)
        {
            if !self.join_producer() {
                return Flow::Quit;
            }
            let err_msg = state.decode_error.lock().ok().and_then(|mut e| e.take());
            if let Some(msg) = err_msg {
                self.report_skip(msg);
            }
            // Through advance_to: when the failed track was the first queued
            // one, the next queued track starts and leaves the queue. Past
            // the files this producer already found unplayable: it tried
            // them all before giving up, and a new one would only fail again.
            let next = (self.ui.current + 1..self.playlist.len())
                .find(|&i| !state.is_unplayable(&self.playlist[i]))
                .unwrap_or(self.playlist.len());
            ui::advance_to(&mut self.ui, &state, next);
            // Force a full redraw so the next track's status line starts clean
            // instead of leaving orphan lines from the previous render.
            self.ui.terminal_resized = true;
            return Flow::NextTrack;
        }

        self.track_info = self.build_track_info();
        self.format_for = Some(track_path.clone());
        self.note_dsd_conversion();
        self.save();

        // Load lyrics off the main thread so skip stays responsive.
        let dur = { let t = state.total_secs(); if t > 0.0 { Some(t as u32) } else { None } };
        spawn_lyrics_worker(&mut self.ui, track_path.clone(), dur);
        if !new_track {
            self.ui.art_url = None;
            spawn_cover_worker(&mut self.ui, track_path, cover::CoverSize::for_theme(state.theme_kind()));
        }

        // Visualization analyzer (created before the startup wait so the frame
        // can draw the waveform/lissajous/spectrogram viz modes during buffering).
        self.viz_analyser = VizAnalyser::new(self.stream_rate);
        self.viz_scratch.clear();

        // Stage 2: wait for the ring buffer to fill enough that the audio callback
        // won't underrun, while refreshing the status line so the user sees the new
        // track name immediately instead of staring at the old one.
        //
        // Wait for ~1 second of audio in the ring before entering the
        // steady-state loop, so the already-running callback can't underrun
        // right after the track starts. Using stream_rate (rather than a
        // fraction of the raw ring size) keeps the cushion consistent
        // across output rates.
        let startup_threshold = self.stream_rate as usize * 2;
        // Also stop on a rate-change request: that exit does not set
        // producer_done, so a track shorter than the 1 s threshold followed
        // by one at another rate never fills the ring and would stall here —
        // the loop that acts on the request is the one this wait gates.
        // And on a stream error: a dead (or unopened) output never drains
        // the ring, so the buffer level never rises and this would wait
        // forever — the recovery block that acts on it is below.
        while awaiting_first_audio(&state, startup_threshold, transitions) {
            // Short tracks queued meanwhile are shown as they play; the first
            // one ends this wait and the loop takes it.
            state.promote_due();
            poll_input(&state, &mut self.ui, &mut self.playlist);
            ui::poll_source(&state, &mut self.ui, &mut self.playlist);
            // A theme switch here must re-decode the cover for the new slot
            // (Minimal drew the 20x10 Classic cover into its 18-col slot).
            self.reload_cover_if_resized();
            self.paint_wait_frame();
            thread::sleep(Duration::from_millis(20));
        }
        if !state.server_lost_pending() {
            self.ui.set_standing(None);
        }

        self.publish_now_playing(0.0);
        self.last_ui = Instant::now();
        Flow::Continue
    }

    /// The end of the playlist was reached. With repeat on, rebuild the list
    /// (folders are rescanned for new files) and start over; false = stop.
    /// The rebuild is disk I/O and runs on a worker; the UI keeps taking
    /// input and painting meanwhile, and quit still works.
    fn repeat_cycle(&mut self) -> bool {
        if self.ui.repeat_mode == state::RepeatMode::Off {
            return false;
        }
        // The queue belonged to the list that just ended; what is queued from
        // here on is queued during the rebuild (see below).
        self.ui.enqueue_count = 0;
        let (sources, current, removed) =
            (self.ui.sources.clone(), self.playlist.clone(), self.ui.removed_paths.clone());
        let (sources_then, playlist_then, removed_then) = (sources.clone(), current.clone(), removed.len());
        let (tx, rx) = std::sync::mpsc::channel();
        let pause = new_round(&self.state, &self.playlist);
        thread::spawn(move || {
            thread::sleep(pause);
            let _ = tx.send(next_cycle(&sources, &current, &removed));
        });
        let give_up = Instant::now() + pause + REREAD_WAIT;
        let mut next = loop {
            match rx.try_recv() {
                Ok(list) => break list,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break self.playlist.clone(),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    poll_input(&self.state, &mut self.ui, &mut self.playlist);
                    if self.state.should_quit() {
                        return false;
                    }
                    ui::poll_source(&self.state, &mut self.ui, &mut self.playlist);
                    // A new source was opened meanwhile: it already replaced
                    // the playlist, and this rebuild is of the old one.
                    if self.ui.sources != sources_then {
                        return true;
                    }
                    // A track picked meanwhile plays now, from this list.
                    if self.state.jump_to_track.load(Ordering::Relaxed) >= 0 {
                        break self.playlist.clone();
                    }
                    if Instant::now() >= give_up {
                        if self.ui.rescan_receiver.is_none() {
                            ui::update_in_background(&mut self.ui, &self.playlist, &sources_then);
                        }
                        break self.playlist.clone();
                    }
                    self.paint_wait_frame();
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };
        // Edited while the rebuild ran (a reorder, a queued track, a removal),
        // or a track picked (a pending jump is an index into THIS list): the
        // user's list wins, as it is — replacing or reshuffling it would
        // throw the edits away and send the jump to another track.
        // Only a new removal costs a lookup per path, and only then.
        let jump_pending = self.state.jump_to_track.load(Ordering::Relaxed) >= 0;
        // A queued track counts even when the list did not change: queueing
        // the track already last leaves the order as it was.
        let user_acted = self.playlist != playlist_then || jump_pending || self.ui.enqueue_count > 0;
        // Tracks queued during the wait start the new cycle (queued_to_front).
        // Not with a jump pending: it is an index into the list as it is.
        let mut queued = 0;
        if user_acted {
            next = self.playlist.clone();
            if !jump_pending {
                queued = ui::queued_to_front(&mut next, self.ui.enqueue_count);
            }
        } else if self.ui.removed_paths.len() != removed_then {
            next.retain(|p| {
                !self.ui.removed_paths.contains(&crate::playlist::canonical(p))
            });
        }

        // Everything gone (in-app removals + files deleted on disk): nothing
        // left to play. Without this guard the track fetch would index into
        // an empty playlist and panic.
        if next.is_empty() {
            return false;
        }
        if self.ui.shuffle && !user_acted {
            shuffle_list(&mut next);
        }
        let keep = ui::cursor_track(&self.ui, &self.playlist);
        let old_playlist = std::mem::replace(&mut self.playlist, next);
        self.state.total_tracks.store(self.playlist.len(), Ordering::Relaxed);

        // Reindex metadata cache
        ui::reindex_and_restart_scan(&mut self.ui, &self.playlist, &old_playlist);
        // A live search's hits pointed into the old list (they showed, and
        // played, other tracks, or ran past the end): re-run, cursor kept.
        ui::refilter_to(&mut self.ui, &self.playlist, keep);
        // Re-arm the artist→album auto-sort: the rebuild above is
        // path-ordered, so without this a folder played on repeat-all
        // reverts to filename order instead of staying tag-sorted. Not for
        // the user's own list (no rebuild happened): sorting it would undo
        // their edits and scatter the tracks just moved to the front.
        if !user_acted {
            arm_auto_sort(&mut self.ui);
        }

        // A new cycle: the queue belonged to the list that just ended, except
        // for tracks queued during the rebuild (moved to the front above:
        // the first plays now, `queued` is the rest).
        self.ui.current = 0;
        self.ui.enqueue_count = queued;
        true
    }

    /// The output the track about to start needs, when it is not the one open
    /// (rate, mode, ring layout). A producer checks each track it moves on to,
    /// never the one it starts with: after a skip back, a playlist jump or a
    /// recovery that one played at the previous track's rate — resampled, e.g.
    /// song B at song C's rate after skipping back. The ring is empty here
    /// (every respawn path drains it first), so the stream can be rebuilt.
    fn output_for_track(&self) -> Option<(u32, crate::dsd::PlayMode, Vec<crate::channels::Pos>)> {
        self.stream.as_ref()?;
        let exclusive = self.state.exclusive.load(Ordering::Relaxed);
        let (track_rate, mode, layout) = audio::track_playback(&self.state, &self.playlist[self.ui.current])?;
        // Shared mode keeps the device's rate; the ring's width follows the
        // track in both modes.
        let target = if exclusive { self.state.target_rate(track_rate, mode, self.stream_rate) } else { self.stream_rate };
        (target != self.stream_rate || mode != self.state.stream_mode() || layout != self.state.ring_layout())
            .then_some((target, mode, layout))
    }

    /// The output is about to be reopened for the track at `ui.current`, on the
    /// screen since `↑` or `↓` a moment ago: wait for another key that leaves it too
    /// (`SKIP_SETTLE`). What to do instead of the open, if one came.
    fn settle_skip(&mut self) -> Option<Flow> {
        let state = Arc::clone(&self.state);
        // As named before an edit made meanwhile (removing the track moves
        // `ui.current` to its successor by itself).
        let here = state::Pick {
            index: self.ui.current,
            track: self.playlist[self.ui.current].clone(),
            gen: self.ui.playlist_gen,
        };
        while state.skip_settles_in(Instant::now()).is_some() && !state.stream_error.load(Ordering::Relaxed) {
            poll_input(&state, &mut self.ui, &mut self.playlist);
            self.paint_wait_frame();
            let mut flow = Flow::Continue;
            if state.should_quit() {
                self.quit();
                flow = Flow::Quit;
            } else if self.jump_asked() {
                flow = self.handle_jump();
            } else if state.take_skip_next() {
                self.move_past(&here);
                flow = Flow::NextTrack;
            }
            if !matches!(flow, Flow::Continue) {
                // Where to start was this track's.
                self.start_exact = None;
                self.resume_position = 0;
                return Some(flow);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// Open the output at `target` (see `open_output`); on failure say so and
    /// leave recovery to retry. `by_recovery`: this open replaces an output
    /// that failed, so it is on probation (OUTPUT_PROVEN_AFTER) — dying at
    /// once counts as a failed attempt. A rate switch reopens a device that
    /// was working: an unplug right after it is an ordinary loss, recovered
    /// at once, not a failed open retried after a backoff.
    fn reopen_output(&mut self, current_rate: u32, target: u32, by_recovery: bool) {
        let shown = self.announce_reopen(self.state.stream_mode(), target, by_recovery);
        self.open_announced(current_rate, target, by_recovery, shown);
    }

    /// The frame before an open at `target` in `mode`; what the screen said of
    /// the output before it. At a natural track change this comes before the
    /// new mode is stored: the frame still shows the track that ended, and a
    /// DSD one read "DSD → PCM".
    fn announce_reopen(&mut self, mode: crate::dsd::PlayMode, target: u32, by_recovery: bool) -> Shown {
        // The open blocks this thread while an ASIO driver changes its clock
        // (seconds on a Scarlett): say why the screen stands still. Brief,
        // so a slow switch has outlived it when it ends, and routine, so a
        // notice still up ("… is back: exclusive mode") is not wiped. Judged
        // by the driver's own clock: `current_rate` is the shared mix rate
        // in a recovery, and a native DSD stream counts payload frames.
        #[cfg(target_os = "windows")]
        let note = if self.state.exclusive.load(Ordering::Relaxed) {
            crate::asio_out::switch_note(mode, target)
        } else {
            None
        };
        #[cfg(not(target_os = "windows"))]
        let note: Option<String> = {
            let _ = mode;
            None
        };
        let shown = Shown::of(&self.state);
        if announce_open(&self.state, target, by_recovery, note.is_some()) {
            if let Some(note) = note {
                self.ui.set_status_brief(note, Duration::from_secs(1));
            }
            self.paint_wait_frame();
        }
        shown
    }

    fn open_announced(&mut self, current_rate: u32, target: u32, by_recovery: bool, shown: Shown) {
        self.stream_endpoint = audio::device_key(&self.device);
        let opened = open_output(&self.device, current_rate, target, self.out_channels, self.buffer_size, &self.state);
        // DoP the device refused, or that does not run at the DoP rate
        // exactly: DoP is off for this device, and the track converts.
        let bits = self.state.output_bits.load(Ordering::Relaxed);
        if !crate::dsd::dsd_open_ok(self.state.stream_mode(), opened.as_ref().ok().map(|o| o.3), target, bits) {
            drop(opened);
            self.state.dop_device.store(false, Ordering::Relaxed);
            if let Ok(mut native) = self.state.native_dsd.lock() {
                native.clear();
            }
            self.state.set_stream_mode(crate::dsd::PlayMode::Pcm);
            self.ui.queue_notice(crate::DOP_REFUSED.to_string(), Duration::from_secs(6));
            let pcm = self.playlist.get(self.ui.current)
                .and_then(|p| audio::track_playback(&self.state, p))
                .map_or(target, |(r, m, _)| self.state.target_rate(r, m, current_rate));
            shown.restore(&self.state); // the PCM open announces itself
            return self.reopen_output(current_rate, pcm, by_recovery);
        }
        match opened {
            Ok((p, v, s, rate)) => {
                self.prod = Some(p);
                self.viz_cons = v;
                self.stream = Some(s);
                self.stream_rate = rate;
                self.liveness = Liveness::default();
                if self.state.exclusive.load(Ordering::Relaxed) {
                    self.exclusive_id = audio::device_key(&self.device);
                    if self.state.asio_device.load(Ordering::Relaxed) {
                        self.device_check_at = Some(Instant::now() + DEVICE_SETTLE);
                    }
                }
                if by_recovery {
                    self.ui.output_opened_at = Some(Instant::now());
                }
            }
            Err(e) => {
                shown.restore(&self.state);
                output_failed(&mut self.ui, &self.state, e.as_ref());
            }
        }
    }

    /// Spawn the producer thread (continuous — decodes multiple tracks).
    /// `start_at`: where the first track starts, in seconds (a resume).
    fn spawn_producer(&mut self, start_at: Option<f64>) {
        self.state.forget_last_producer();
        // It starts at ui.current, which is already a removed playing track's
        // successor: that successor is reached. Left set, it would outlive
        // the repeat-all wrap and send a later stale report past the end.
        self.ui.removed_current_next = None;
        let start = state::Pick {
            index: self.ui.current,
            track: self.playlist[self.ui.current].clone(),
            gen: self.ui.playlist_gen,
        };
        // What it reports is about its own tracks; until its first report,
        // the track it starts with (named at this generation).
        if let Ok(mut p) = self.state.producer_pick.lock() {
            *p = Some(start.clone());
        }
        let state_clone = Arc::clone(&self.state);
        let eq_presets_clone = Arc::clone(&self.eq_presets);
        let fx_presets_clone = Arc::clone(&self.fx_presets);
        let cf_presets_clone = Arc::clone(&self.cf_presets);
        let hq = self.hq_resampler;
        let sr = self.stream_rate;
        let xfade = self.crossfade_secs;
        let mut prod_for_thread = self.prod.take().expect("the ring's producer end is home between producers");

        let handle = thread::Builder::new().name(PRODUCER_THREAD.into()).spawn(move || {
            let mut eq_chain = eq::EqChain::new();
            if state_clone.is_eq_custom() {
                eq_chain.load_bands(&state_clone.eq_bands_array(), state_clone.eq_preamp_db(), sr as f32);
            } else {
                eq_chain.load_preset(&eq_presets_clone[state_clone.eq_index()], sr as f32);
            }
            let mut fx_chain = effects::EffectsChain::new(sr as f32);
            fx_chain.load_preset(&fx_presets_clone[state_clone.effects_index()], sr as f32);
            let mut cf_filter = crossfeed::CrossfeedFilter::new();
            cf_filter.load_preset(&cf_presets_clone[state_clone.crossfeed_index()], sr as f32);

            // A malformed file can panic inside symphonia. Uncaught, the thread
            // died without setting producer_done and main sat in silence
            // forever. Caught, the file is reported and playback moves on to
            // the next track (main's jump handler respawns the producer there).
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                decode_playlist(
                    start, start_at, &mut decode::MainLineup,
                    &mut prod_for_thread, &state_clone, sr, hq,
                    &mut eq_chain, &eq_presets_clone,
                    &mut fx_chain, &fx_presets_clone,
                    xfade,
                    &mut cf_filter, &cf_presets_clone,
                );
            }));
            if run.is_err() {
                let crashed = state_clone.producer_decoding.lock().ok().and_then(|d| d.clone());
                if let Some(c) = &crashed {
                    state_clone.report_skip_error(&c.track, "decoder crashed, skipped");
                }
                // Main names the track after it, as for any other boundary.
                let next = crashed.and_then(|c| decode::MainLineup.next_after(&state_clone, &c));
                match next {
                    Some(next) => state_clone.jump_to(next.index),
                    None => state_clone.producer_done.store(true, Ordering::Relaxed),
                }
            }
            prod_for_thread // Return producer ownership
        }).expect("spawn producer thread");
        self.producer = Some(handle);
    }

    // ------------------------------------------------------------------------
    // Steady state
    // ------------------------------------------------------------------------

    /// `Shift+W`: write the current settings to `config.json` as defaults.
    fn save_defaults(&mut self) {
        let eq = (!self.state.is_eq_custom()).then(|| self.eq_presets[self.state.eq_index()].name.as_str());
        let cf = self.cf_presets[self.state.crossfeed_index()].name.as_str();
        let values = default_values(&self.state, &self.ui, eq, cf);
        let msg = match crate::config::save_defaults(values) {
            Ok(_) if eq.is_none() => "Saved as defaults to config.json (a Custom EQ is not a preset: EQ not saved)".to_string(),
            Ok(_) => "Saved as defaults to config.json".to_string(),
            Err(e) => format!("Not saved: {e}"),
        };
        self.ui.set_status(msg);
    }

    /// One pass of the playback loop: input, background results, then the
    /// events that end or restart the track, then a frame.
    fn tick(&mut self) -> Flow {
        // Input. Also honor a quit that was raised while this loop wasn't
        // watching (the stage-1/2 buffering waits poll input but discard
        // the quit return) — otherwise Q during buffering keeps playing
        // until the ring drains, or hangs entirely when paused.
        if poll_input(&self.state, &mut self.ui, &mut self.playlist) || self.state.should_quit() {
            self.quit();
            return Flow::Quit;
        }

        self.heard_any |= self.state.produced_audio.load(Ordering::Relaxed);

        // Fire the one-shot artist→album auto-sort once the metadata scan
        // has loaded tags (no-op until armed + scan finished + not shuffling).
        poll_auto_sort(&self.state, &mut self.ui, &mut self.playlist);
        // Apply a background rescan (R) once its disk scan has finished.
        ui::poll_rescan(&self.state, &mut self.ui, &mut self.playlist);
        ui::poll_source(&self.state, &mut self.ui, &mut self.playlist);
        // Keep the library tree fresh while it's showing (no-op otherwise).
        poll_library_tree(&mut self.ui, &self.playlist);
        self.reload_cover_if_resized();

        // A track whose first frame has played is shown now (one per pass:
        // each is checked by handle_transition).
        self.state.promote_due();
        self.handle_transition();
        for handler in [Self::handle_jump, Self::handle_server_lost, Self::handle_rate_change, Self::handle_recovery, Self::handle_producer_done] {
            match handler(self) {
                Flow::Continue => {}
                other => return other,
            }
        }
        self.update_buffering();
        self.update_scrobble();
        if self.last_save.elapsed() >= SAVE_EVERY && !self.state.is_paused() {
            self.save();
        }

        self.collect_background();
        if std::mem::take(&mut self.ui.save_defaults) {
            self.save_defaults();
        }

        // UI update: right away when something changed, at the visualization
        // frame rate while one moves, and slowly otherwise (the clock, status
        // messages) — a still screen is not redrawn 20 times a second.
        let now = Instant::now();
        // "Quit?" ran out: its box goes now (and its images come back), not
        // up to 250 ms later on a still screen.
        if self.ui.esc_quit_until.is_some_and(|t| t <= now) {
            self.ui.esc_quit_until = None;
            self.ui.dirty = true;
        }
        if !self.state.is_paused() {
            self.last_playing = now;
        }
        // HiFi's peak meter falls for several seconds after a pause, longer
        // than `VIZ_SETTLE`: at the idle rate it fell in visible steps.
        let meter_falling = self.state.theme_kind() == crate::theme::ThemeKind::HiFi && !self.ui.hifi_meter.settled();
        let interval = frame_interval(
            &self.state,
            self.ui.viz_on_screen(),
            now.duration_since(self.last_playing) < VIZ_SETTLE || meter_falling,
            crate::tab_panel::moving(&self.ui),
        );
        // A tab loop (`r`) seeks back at its end.
        if let Some(by) = crate::tab_panel::loop_seek(&mut self.ui, self.state.time_secs(), self.state.total_secs()) {
            self.state.seek_to_offset(by);
            self.ui.dirty = true;
        }
        // The tab steps a cell at a time: drawn when it steps, not on the
        // next frame after (by turns 2 or 3 frames a cell: uneven).
        if self.tab_step() == Some(Duration::ZERO) {
            self.ui.dirty = true;
        }
        if self.ui.dirty || self.ui.terminal_resized || self.full_repaint || self.last_ui.elapsed() >= interval {
            self.ui.dirty = false;
            self.render_frame();
            self.last_ui = Instant::now();
        }

        pump_media_keys(&self.state, &mut self.ui);
        // A new synced lyric line is drawn at once (see `lyrics_line_moved`).
        if ui::lyrics_line_moved(&mut self.ui, &self.state) {
            self.ui.dirty = true;
        }
        // Wait for the next frame — or input, which is handled at once. The
        // loop's own work (the producer's questions, track changes, media
        // keys) still runs at least every TICK.
        // Not while Keet holds input of its own (a clicked hint's key, the
        // event kept after an Esc): the terminal's poll does not see it, and
        // it sat out the wait.
        // Nor when something already asks for a frame (a media key just
        // pumped above).
        let wait = if ui::input_waiting(&self.ui) || self.ui.dirty {
            Duration::ZERO
        } else {
            let frame_left = interval.saturating_sub(self.last_ui.elapsed());
            loop_wait(self.tab_step().map_or(frame_left, |t| frame_left.min(t)), self.ui.esc_quit_until, self.state.next_start_in(), Instant::now())
        };
        let _ = crate::input::poll(wait);
        Flow::Continue
    }

    /// Time until a tab moving with the song steps a cell (the frame drawn
    /// last says when), while playing.
    fn tab_step(&self) -> Option<Duration> {
        let next = [self.ui.tab_next_step, crate::tab_panel::loop_end(&self.ui, self.state.total_secs())].into_iter().flatten().reduce(f64::min);
        let t = next.filter(|_| crate::tab_panel::moving(&self.ui) && !self.state.is_paused())?;
        Some(Duration::from_secs_f64((t - self.state.time_secs()).max(0.0)))
    }

    /// The quit key: clear the frame, save the session, and — in exclusive
    /// mode — give the DAC back as it was found.
    fn quit(&mut self) {
        // Wipe the frame (the alternate screen is left on the way out).
        let _ = self.term.clear();
        crate::term::out!("\x1B[?25h");
        crate::term::flush();
        self.save();
        // Stop the stream BEFORE giving the device back. Releasing hog mode
        // under running IO buzzed, and a format change under a live stream is
        // what StreamInvalidated reports; restore the format while hog mode is
        // still ours (no other app sees the in-between state), then release
        // it. Also taken when hog mode was refused but the rate/bit depth
        // were still changed.
        if self.device_restore.pending() {
            if let Some(s) = self.stream.take() {
                let _ = s.pause();
            }
            self.device_restore.restore();
        }
        // The producer exits once it sees the quit flag.
        if let Some(h) = self.producer.take() {
            let _ = h.join();
        }
    }

    /// Every queued track whose audio has played, each through
    /// `handle_transition` (a wait the tick does not run).
    fn show_due_tracks(&mut self) {
        while self.state.promote_due() {
            self.handle_transition();
        }
    }

    /// Check for track transitions from the producer.
    fn handle_transition(&mut self) {
        let state = Arc::clone(&self.state);
        let current_count = state.track_transition_count.load(Ordering::Acquire);
        if current_count == self.last_transition_count {
            return;
        }
        self.last_transition_count = current_count;
        let Some(pick) = state.reported_pick() else { return };

        // Surface mid-playlist decode failures. The producer skips a
        // bad file and signals the next track; this is where the error it
        // stored is shown.
        let skip_err = state.decode_error.lock().ok().and_then(|mut e| e.take());
        if let Some(msg) = skip_err {
            self.report_skip(msg);
        }

        // The producer started the track main named, but main named it
        // before the list was last edited and it is no longer the one that
        // follows: jump there instead (the jump handler respawns the producer
        // and drains what it queued), and show nothing for the wrong file.
        // Rare: the producer asks again after any edit while it waits for the
        // ring (decode::Lineup), so this is an edit in the last moment.
        let after_unplayable = state.shown_track_unplayable.swap(false, Ordering::AcqRel);
        let new_index = match ui::resolve_report(&state, &self.ui, &self.playlist, &pick, after_unplayable) {
            ui::Move::Jump(target) => {
                state.jump_to(target);
                return;
            }
            ui::Move::Advance(i) => i,
        };
        ui::advance_to(&mut self.ui, &state, new_index);
        let ui = &mut self.ui;

        ui::follow_playing(ui);

        // Update display info for new track
        let new_path = self.playlist[ui.current].clone();
        self.filename = ui.metadata_cache.display_name(ui.current, &new_path);
        self.track_ext = new_path.ext_hint().unwrap_or_default().to_lowercase();

        let dur = { let t = state.total_secs(); if t > 0.0 { Some(t as u32) } else { None } };
        spawn_lyrics_worker(ui, new_path.clone(), dur);
        ui.art_url = None;
        spawn_cover_worker(ui, new_path, cover::CoverSize::for_theme(state.theme_kind()));

        self.track_info = self.build_track_info();
        self.format_for = Some(self.playlist[self.ui.current].clone());
        self.note_dsd_conversion();
        self.publish_now_playing(0.0);
        self.save();
    }

    /// Whether `↓` or a jump is pending.
    fn jump_asked(&self) -> bool {
        self.state.skip_prev.load(Ordering::Relaxed) || self.state.jump_to_track.load(Ordering::Relaxed) >= 0
    }

    /// Whether the ring (its producer end home) holds audio not played yet.
    fn ring_used(&self) -> bool {
        self.prod.as_ref().is_some_and(|p| p.slots() < p.buffer().capacity())
    }

    /// Before the output closes: the last of a finished list is still in the
    /// device's own buffer. An output that plays on needs no wait (a repeated
    /// list paused for it every time round).
    fn let_tail_out(&mut self) {
        if let Some(t) = self.ended_at.take() {
            thread::sleep(DEVICE_TAIL.saturating_sub(t.elapsed()));
        }
    }

    /// Discard what the ring still holds (the producer has ended).
    fn drop_ring(&self) {
        if self.ring_used() {
            self.state.reset_consumer_counter.store(true, Ordering::Release);
            await_consumer_drain(&self.state);
        }
    }

    /// Skip-prev or jump: join the producer, drain the ring, restart there.
    fn handle_jump(&mut self) -> Flow {
        let state = Arc::clone(&self.state);
        if !self.jump_asked() {
            return Flow::Continue;
        }
        if !self.join_producer() {
            return Flow::Quit;
        }
        // A track held on a lost server is left for the one asked for (on
        // the same server, it holds there instead).
        self.let_go_of_held();
        // Flush ring buffer, and wait for the callback to actually
        // consume the drain request before the respawned producer can
        // push — otherwise the drain may fire late and discard the new
        // track's first samples.
        let target = take_jump_and_drain(&state, self.ui.current, self.ring_used());
        // The respawn clears decode_error, so show it first — a producer that
        // caught a decoder crash jumps here to skip.
        if let Some(msg) = state.decode_error.lock().ok().and_then(|mut e| e.take()) {
            self.report_skip(msg);
        }
        if let Some(target) = target {
            ui::advance_to(&mut self.ui, &state, target);
        }
        Flow::NextTrack
    }

    /// Let the output play: a wait outside the loop (a rate change, a track
    /// start, a held server) must never find it waiting on a buffer.
    fn stop_buffering(&mut self) {
        self.buffering = Buffering::default();
        self.state.buffering.store(false, Ordering::Relaxed);
    }

    /// Tell a server what of its music plays: "now playing" as a play starts,
    /// a play once `scrobble_due`, once per play. On a worker: a slow server
    /// never holds up the loop.
    fn update_scrobble(&mut self) {
        let key = (self.last_transition_count, self.play_starts);
        let track = self.playlist.get(self.ui.current).cloned();
        let remote = match &track {
            Some(crate::track::Track::Remote(r)) => Some(r),
            _ => None,
        };
        let total = self.state.total_secs();
        let duration = || remote.and_then(crate::catalog::song).and_then(|s| s.duration).or((total > 0.0).then_some(total));
        let told = scrobble_step(&mut self.scrobble, key, &track, self.state.time_secs(), self.state.is_paused(), duration);
        if let (Some(counts), Some(r)) = (told, remote) {
            scrobble(r.clone(), counts);
        }
    }

    /// A slow server: the output waits while the ring refills, and says so.
    fn update_buffering(&mut self) {
        let waiting = self.state.net_waiting.load(Ordering::Relaxed);
        let was = self.state.buffering.load(Ordering::Relaxed);
        if !waiting && !was {
            return; // a local track, or a server keeping up: nothing to read
        }
        let per_sec = (self.stream_rate as usize * self.state.ring_layout().len()).max(1);
        let ring_secs = self.state.buffer_level.load(Ordering::Relaxed) as f64 / per_sec as f64;
        let fed = self.state.ring_fed.load(Ordering::Relaxed);
        let on = self.buffering.update(ring_secs, waiting, fed, Instant::now());
        self.state.buffering.store(on, Ordering::Relaxed);
        if let Some(note) = buffering_note(on, self.state.is_paused()) {
            self.ui.set_status_brief(note.to_string(), Duration::from_millis(500));
        } else if was {
            self.ui.dirty = true;
        }
    }

    /// The producer stopped on a lost server: hold the track (not a skip),
    /// let what was decoded play out, then start it again where it stopped,
    /// backing off while the server stays away. `↑` moves on.
    fn handle_server_lost(&mut self) -> Flow {
        let now = Instant::now();
        if let Some((pick, at)) = self.state.take_server_lost() {
            if !self.join_producer() {
                return Flow::Quit;
            }
            self.stop_buffering();
            let wait = self.server_hold.lose(pick.clone(), at, now);
            self.say_unreachable(&pick.track, &format!("retrying in {} s", wait.as_secs()));
            // The same track lost again and again: if its server answers,
            // the fault is the track's (a file the server fails to send).
            if let (true, None, crate::track::Track::Remote(r)) = (self.server_hold.should_check(), &self.server_hold.check, &pick.track) {
                if let Some(client) = crate::catalog::client(r.server) {
                    let (tx, rx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let _ = tx.send(client.ping().is_ok());
                    });
                    self.server_hold.check = Some(rx);
                }
            }
            return Flow::Continue;
        }
        if !self.server_hold.holding() {
            self.server_hold.check = None;
            return Flow::Continue;
        }
        let server_up = match self.server_hold.check.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(up)) => {
                self.server_hold.check = None;
                up
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.server_hold.check = None;
                false
            }
            _ => false,
        };
        if server_up && self.server_hold.server_answered() {
            if let Some((pick, _)) = self.let_go_of_held() {
                let name = self.ui.metadata_cache.display_name(pick.index, &pick.track);
                self.state.mark_unplayable(&pick.track, false);
                self.ui.queue_notice(format!("Skip: {name}: the server answers but cannot send this track"), Duration::from_secs(5));
                return self.skip_held(pick);
            }
        }
        if self.state.take_skip_next() {
            let Some((pick, _)) = self.let_go_of_held() else { return Flow::Continue };
            return self.skip_held(pick);
        }
        // A seek while held: restart the track on screen at its target (the
        // held one, or the one still playing out before it).
        let offset = self.state.take_seek();
        if offset != 0.0 {
            let target = (self.state.time_secs() + offset).max(0.0);
            self.let_go_of_held();
            self.state.reset_consumer_counter.store(true, Ordering::Release);
            await_consumer_drain(&self.state);
            self.start_exact = Some(target);
            return Flow::NextTrack;
        }
        let empty = self.state.buffer_level.load(Ordering::Relaxed) == 0;
        let Some((pick, at)) = self.server_hold.take_due(now, empty) else { return Flow::Continue };
        self.say_unreachable(&pick.track, "trying again…");
        self.take_up_held(pick, at);
        Flow::NextTrack
    }

    /// The held track is left: what is said about its server goes with it.
    fn let_go_of_held(&mut self) -> Option<(state::Pick, f64)> {
        self.ui.set_standing(None);
        self.server_hold.clear()
    }

    /// Up through the wait, the ring's last seconds and the try, which can
    /// take a silent host's 5 s: `start_track` ends it once audio comes.
    fn say_unreachable(&mut self, track: &crate::track::Track, what: &str) {
        let names = crate::track::server_names();
        let name = match track {
            crate::track::Track::Remote(r) => names.name(r.server),
            crate::track::Track::Local(_) => None,
        };
        self.ui.set_standing(Some(format!("{} unreachable, {what}", name.unwrap_or("the server"))));
    }

    /// Leave the held track `pick` for what comes after it.
    fn skip_held(&mut self, pick: state::Pick) -> Flow {
        self.state.reset_consumer_counter.store(true, Ordering::Release);
        await_consumer_drain(&self.state);
        self.move_past(&pick);
        Flow::NextTrack
    }

    /// The next `start_track` is for what comes after `pick`, a track that was
    /// never heard (the end of the list: the repeat cycle, or the end).
    fn move_past(&mut self, pick: &state::Pick) {
        match ui::next_pick(&self.state, &self.ui, &self.playlist, pick) {
            Some(next) => ui::advance_to(&mut self.ui, &self.state, next.index),
            None => self.ui.current = self.playlist.len(),
        }
    }

    /// Start the held track again where it stopped: the next `start_track`
    /// plays it (or, removed meanwhile, what came after it).
    fn take_up_held(&mut self, pick: state::Pick, at: f64) {
        // Where the held track is now (the list may have been edited).
        let index = if self.playlist.get(pick.index) == Some(&pick.track) {
            Some(pick.index)
        } else {
            self.playlist.iter().position(|t| *t == pick.track)
        };
        match index {
            Some(i) => {
                if i != self.ui.current {
                    ui::advance_to(&mut self.ui, &self.state, i);
                }
                self.start_exact = Some(at);
            }
            // Removed meanwhile: what comes after it.
            None => self.move_past(&pick),
        }
    }

    /// Recovery restarts what plays: during a hold that is the held track, at
    /// its own point, not the clock's (still the last track's, or its end).
    fn recovery_restarts(&mut self, resume_at: i64) -> Flow {
        self.resume_position = resume_at;
        if let Some((pick, at)) = self.server_hold.clear() {
            self.take_up_held(pick, at);
        }
        Flow::NextTrack
    }

    /// Exclusive mode: the producer reached a track at another sample rate.
    fn handle_rate_change(&mut self) -> Flow {
        let state = Arc::clone(&self.state);
        if !state.rate_change_needed.swap(false, Ordering::Relaxed) {
            return Flow::Continue;
        }
        self.stop_buffering();
        // The request is the producer's last act: joined now, its end of the
        // ring says what is left to play (see `played_out`). Kept: if the new
        // stream cannot be opened, the next producer still needs a ring to
        // fill while recovery retries.
        if !self.join_producer() {
            return Flow::Quit;
        }
        // Wait for the buffer to drain so the current track finishes before we
        // tear the stream down. A paused stream never drains, so wait out the
        // pause instead of bailing — bailing here would truncate the buffered
        // tail and click. The rate switch simply defers until playback resumes.
        //
        // The wait keeps the UI alive: it polls input (so pause/unpause
        // and quit work; raw mode swallows Ctrl+C) and keeps painting.
        // It also bails on a stream error: a dead callback never drains
        // the ring, so an unplug during the tail would hang here forever.
        // Either bail falls through WITHOUT the rate switch —
        // quit is handled at the top of the next pass, and the stream
        // error by the recovery handler, which restarts the current track
        // where it was.
        // `↑`, `↓`, a seek and a jump end it too: the producer that would
        // have taken them has ended.
        while playing_out(&state, self.prod.as_ref()) {
            // Tracks queued before the one at the new rate (short ones) are
            // shown as they play out.
            self.show_due_tracks();
            poll_input(&state, &mut self.ui, &mut self.playlist);
            ui::poll_source(&state, &mut self.ui, &mut self.playlist);
            self.paint_wait_frame();
            thread::sleep(Duration::from_millis(20));
        }
        if state.should_quit() || state.stream_error.load(Ordering::Relaxed) {
            // Asked for again: recovery may keep the stream as it is
            // (`Invalidated::PlayOn`), and with the producer ended nothing
            // else would start the next track. A restart of the track
            // forgets it (`forget_last_producer`).
            state.rate_change_needed.store(true, Ordering::Relaxed);
            return Flow::Continue;
        }
        self.show_due_tracks();
        // A broken file before the track the switch is for: said now, the
        // next start clears it.
        if let Some(msg) = state.decode_error.lock().ok().and_then(|mut e| e.take()) {
            self.report_skip(msg);
        }
        let change_to = state.rate_change_to.lock().ok().and_then(|mut p| p.take());
        if self.jump_asked() {
            return self.handle_jump();
        }
        match state.after_play_out() {
            // `↑`: one past the track heard. A short track queued before the
            // switch is that one: it plays from its start at this rate (read
            // before the drain retires it).
            state::AfterPlayOut::Play(front) => {
                state.reset_consumer_counter.store(true, Ordering::Release);
                await_consumer_drain(&state);
                let (ui::Move::Advance(i) | ui::Move::Jump(i)) = ui::resolve_report(&state, &self.ui, &self.playlist, &front, false);
                if i < self.playlist.len() {
                    ui::advance_to(&mut self.ui, &state, i);
                }
                return Flow::NextTrack;
            }
            // Repeat-one switched on by now, the track heard played to its
            // end: it plays again, at the rate it played at. The producer had
            // ended when it asked for the change, so nothing else could take
            // the key.
            // (A seek past its end is one too, with some of it left.)
            state::AfterPlayOut::Repeat => {
                self.drop_ring();
                return Flow::NextTrack; // ui.current is the track heard
            }
            // `←`/`→`: the track heard goes on from there, at the rate it
            // played at; the switch comes when it ends.
            state::AfterPlayOut::Seek(target) => {
                self.drop_ring();
                self.start_exact = Some(target);
                return Flow::NextTrack;
            }
            // The track heard was left: the one the change is for goes on the
            // screen first, and `start_track` opens the output for it. Opened
            // here, under the old title, `↑` meant the track about to start
            // and went past it. The stream may be kept (`settle_skip`), so
            // what is left in the ring is drained.
            state::AfterPlayOut::Leave { again } => {
                self.drop_ring();
                self.advance_to_change(change_to);
                if again {
                    if let Some(track) = self.playlist.get(self.ui.current).cloned() {
                        self.move_past(&state::Pick { index: self.ui.current, track, gen: self.ui.playlist_gen });
                    }
                }
                return Flow::NextTrack;
            }
            state::AfterPlayOut::Switch => {}
        }

        // Drop the old stream BEFORE changing the device rate: a stream alive
        // during the change gets StreamInvalidated from cpal's rate listener,
        // which ran a full recovery ("output moved", restart at the last
        // whole second) on every switch.
        self.stream = None;
        // The same rule the producer used to predict this switch
        // (state::RateCaps::resolve): the file's rate, else a whole-number
        // ratio of it, else the next rate up — never just capped to the
        // device maximum (352.8k -> 192k).
        let new_rate = state.next_track_rate.load(Ordering::Relaxed);
        // Shared mode keeps the device's rate (a rebuild there is for the
        // ring's width).
        let mode = state.next_track_mode.lock().map(|m| *m).unwrap_or_default();
        let target_rate = if state.exclusive.load(Ordering::Relaxed) {
            state.target_rate(new_rate, mode, self.stream_rate)
        } else {
            self.stream_rate
        };
        let shown = self.announce_reopen(mode, target_rate, false);
        state.set_stream_mode(mode);
        let layout = state.next_track_layout.lock().map(|l| l.clone()).unwrap_or_else(|_| crate::channels::STEREO.to_vec());
        state.set_ring(&layout);
        self.open_announced(self.stream_rate, target_rate, false, shown);

        // The keys pressed while the open held this thread, with the track
        // that ended still on the screen: `↑` is for the one about to start,
        // so there is nothing more to do (`start_track` drops it). Read only
        // once that one had started, it went past it, through another switch.
        poll_input(&state, &mut self.ui, &mut self.playlist);
        pump_media_keys(&state, &mut self.ui);
        if self.jump_asked() {
            return self.handle_jump();
        }
        self.advance_to_change(change_to);
        if state.should_quit() {
            // The session is saved at the new track's start: the clock is
            // still the last one's.
            state.forget_track_format();
            self.quit();
            return Flow::Quit;
        }
        Flow::NextTrack
    }

    /// Continue the playlist from the track that needs the new rate — or,
    /// after a late edit, from the track the edit leaves next (`start_track`
    /// then matches the rate to whichever track that is). The ring is drained
    /// either way, so a jump and an advance are the same here.
    fn advance_to_change(&mut self, change_to: Option<state::Pick>) {
        let new_idx = match change_to {
            Some(pick) => match ui::resolve_report(&self.state, &self.ui, &self.playlist, &pick,
                self.state.shown_track_unplayable.swap(false, Ordering::AcqRel)) {
                ui::Move::Advance(i) | ui::Move::Jump(i) => i,
            },
            None => self.ui.current,
        };
        if new_idx < self.playlist.len() {
            ui::advance_to(&mut self.ui, &self.state, new_idx);
        } else {
            self.ui.current = self.playlist.len(); // the repeat cycle or the end
        }
    }

    /// Look for the missing exclusive-mode device again at `at`, saying so.
    fn wait_for_home(&mut self, at: Instant) {
        retry_at(&mut self.ui, &self.state, at);
        self.ui.set_status(format!("waiting for {}", self.ui.device_name));
    }

    /// Stream error recovery (device disconnected, AirPods removed, etc.). A
    /// failed attempt to open the output schedules the next one a second out
    /// (output_failed) rather than hammering the device.
    fn handle_recovery(&mut self) -> Flow {
        let state = Arc::clone(&self.state);
        // A stream kept after an invalidation must still be calling back.
        if self.liveness.stalled(state.callback_runs.load(Ordering::Relaxed), Instant::now()) {
            crate::trace::trace!("recovery: the stream kept after an invalidation stopped");
            state.lose_stream(state::StreamLoss::Stalled);
        }
        let retry_due = self.ui.recovery_retry_at.is_none_or(|t| Instant::now() >= t);
        let just_opened = self.ui.output_opened_at.is_some_and(|t| t.elapsed() < OUTPUT_PROVEN_AFTER);
        if !(retry_due && state.stream_error.swap(false, Ordering::Relaxed)) {
            // Playing fine long enough: the device works, the backoff starts over.
            if !just_opened && !state.stream_error.load(Ordering::Relaxed) {
                self.ui.recovery_failures = 0;
            }
            return Flow::Continue;
        }
        // Invalidated on Windows: the default output changed, or was said to
        // (`on_invalidated`). Still the default, the stream plays on; else
        // playback follows the default at once — not a failed open, so not
        // "stopped right after opening" (seen 10 ms after Sonar opened).
        let mut follow = false;
        if cfg!(target_os = "windows")
            && !state.exclusive.load(Ordering::Relaxed)
            && state.stream_loss_is(state::StreamLoss::StreamInvalidated)
        {
            let default_now = self.host.default_output_device().and_then(|d| audio::device_key(&d));
            let away = self.exclusive_home.as_ref().map(|(id, _)| id.as_str());
            match on_invalidated(self.stream_endpoint.as_deref(), default_now.as_deref(), away) {
                Invalidated::PlayOn => {
                    let _ = state.take_stream_loss();
                    crate::trace::trace!("recovery: stream invalidated, playing on (default {default_now:?}, away {:?})", self.exclusive_home);
                    self.liveness.arm(state.callback_runs.load(Ordering::Relaxed), Instant::now());
                    return Flow::Continue;
                }
                // Not for a device of its own (`--device`): that one really
                // lost its stream, a failed open included.
                Invalidated::Follow => follow = self.named != Named::Playing,
            }
        }
        // Died right after it opened: a failed attempt, retried after its
        // backoff — not on the next frame, over and over.
        if just_opened && !follow && self.ui.recovery_retry_at.is_none() {
            let after = self.ui.output_opened_at.take().map_or(0, |t| t.elapsed().as_millis());
            crate::trace::trace!("recovery: the output stopped {after} ms after opening ({})", state.take_stream_loss());
            let wait = schedule_retry(&mut self.ui, &state);
            self.ui.set_status_for(format!("{STOPPED_EARLY} — retrying in {} s", wait.as_secs()), Duration::from_secs(3));
            return Flow::Continue;
        }
        self.ui.recovery_retry_at = None;
        // The retry it announced is now: still up, it hid "output moved to …".
        self.ui.end_notice(STOPPED_EARLY);
        self.liveness = Liveness::default();
        crate::trace::trace!(
            "recovery: start ({}; exclusive {}, ASIO {}, returning {})",
            state.take_stream_loss(),
            state.exclusive.load(Ordering::Relaxed),
            state.asio_device.load(Ordering::Relaxed),
            self.returning_home.is_some()
        );
        // Normal mode follows the current default output device. Exclusive
        // mode stays on ITS device while that device exists (chasing the
        // default is what split the stream from the hogged device); only if
        // it is gone does it move to the new default, pinned again.
        //
        // Gone, exclusive mode does NOT move to the new default: taking
        // whatever device that is exclusively is rarely wanted, and a virtual
        // one (SteelSeries Sonar, Voicemeeter) accepted the stream and played
        // nothing. Playback goes on in shared mode on the default, and Keet
        // returns to the device, exclusively, when it is back
        // (`watch_exclusive_home`).
        let mut left_home = None;
        // The device to play on is there, but another program has it.
        let mut busy = None;
        // Its ASIO driver was in use (reloaded below; see `driver_lost`).
        let mut asio_was_in_use = false;
        let returned = self.returning_home.is_some();
        let replacement = if let Some(home) = self.returning_home.take() {
            state.exclusive.store(true, Ordering::Relaxed);
            // Still marked as gone, it was reopened every 2 s.
            self.named = self.named.after_return();
            Some(home)
        } else if state.exclusive.load(Ordering::Relaxed) {
            // Still there? By its lasting key: by cpal's id, a card number the
            // device lost could already belong to another one.
            let found = match &self.exclusive_id {
                Some(key) => audio::find_by_key(&self.host, key),
                None => audio::pin_device(&self.host, &self.device),
            };
            // Listed but taken by another program meanwhile: as good as gone.
            busy = found.as_ref().filter(|d| audio::held_elsewhere(d)).map(|_| self.ui.device_name.clone());
            let found = found.filter(|_| busy.is_none());
            // Playing through ASIO, the driver is the device: a Focusrite's
            // driver re-creates the Windows device when its clock changes, so
            // the device can be missing for a moment while the interface is
            // there. The driver is reloaded below (once the old stream lets
            // it go); one that will not load means the device is unplugged
            // (`driver_lost`), and it is looked for like any other.
            let asio = state.asio_device.load(Ordering::Relaxed);
            // Not there: look again for a moment before leaving it (a device
            // being re-created, or a USB hub re-enumerating).
            match home_look(&mut self.home_missing_since, found.is_some(), asio, self.asio_lost, Instant::now()) {
                Home::Open => {
                    asio_was_in_use = asio || self.asio_lost;
                    Some(found.unwrap_or_else(|| self.device.clone()))
                }
                Home::LookAt(at) => {
                    crate::trace::trace!("recovery: exclusive device missing, looking again");
                    self.wait_for_home(at);
                    return Flow::Continue;
                }
                Home::Leave => {
                    self.home_missing_since = None;
                    self.asio_lost = false;
                    let name = self.ui.device_name.clone();
                    if let Some(id) = self.exclusive_id.clone() {
                        self.exclusive_home = Some((id, name.clone()));
                        self.last_home_poll = Instant::now();
                    }
                    left_home = Some(name);
                    state.exclusive.store(false, Ordering::Relaxed);
                    if let Ok(mut caps) = state.exclusive_caps.lock() {
                        *caps = None;
                    }
                    if let Ok(mut native) = state.native_dsd.lock() {
                        native.clear();
                    }
                    // Its ASIO driver goes with it (the stream is dropped below,
                    // the driver with its last stream).
                    #[cfg(target_os = "windows")]
                    crate::asio_out::release(&state);
                    if let Some(old_id) = self.device_restore.hog.take() {
                        audio::release_exclusive_mode(old_id);
                    }
                    // The card's reservation goes too: the sound server may take
                    // it back (shared mode can play on it once it is replugged).
                    #[cfg(target_os = "linux")]
                    crate::reserve::release();
                    crate::trace::trace!("recovery: asking for the default device");
                    self.host.default_output_device()
                }
            }
        } else {
            // The device `--device` names while it is there; the default when
            // it is gone, until it is back. Not while exclusive mode's device
            // is away: that one comes back on its own (`watch_exclusive_home`).
            // Not while another program has it either: every retry went back
            // to it, in silence, with a default output that worked.
            let named = self.device_arg.as_deref().filter(|_| self.exclusive_home.is_none())
                .and_then(|name| audio::find_device_by_name(&self.host, name, self.stream_endpoint.as_deref()));
            busy = named.as_ref().filter(|d| audio::held_elsewhere(d))
                .map(|d| d.description().map(|d| crate::ansi::sanitize_display(d.name())).unwrap_or_default());
            let named = named.filter(|_| busy.is_none());
            self.named = self.named.after_loss(named.is_some());
            self.last_home_poll = Instant::now();
            named.or_else(|| self.host.default_output_device())
        };
        crate::trace::trace!("recovery: replacement chosen ({}, left home: {})", replacement.is_some(), left_home.is_some());
        let Some(new_device) = replacement else {
            // No default device right now — Windows can report none for a
            // while after a USB DAC is yanked. The swap above already consumed
            // the flag; put it back so we retry on the next frame instead of
            // abandoning recovery forever. The loop keeps polling input, so
            // quit stays responsive.
            // With a backoff: retrying every frame enumerated devices 20×/s.
            schedule_retry(&mut self.ui, &state);
            self.ui.set_status("audio device lost — waiting for an output device".to_string());
            return Flow::Continue;
        };

        // Recovery tears down the producer and restarts the track from 0:00.
        // Capture where we were so it can seek back: changing output device
        // should not lose your place in the song. Read before the teardown —
        // the producer zeroes samples_played on restart.
        let resume_at = state.time_secs().floor().max(0.0) as i64;
        // Signal the producer to exit — it may be stuck in the buffer-full
        // sleep loop since the audio callback stopped draining the ring.
        state.jump_to(self.ui.current);
        // Kept for the next producer should this attempt fail.
        crate::trace::trace!("recovery: joining the producer");
        if !self.join_producer() {
            return Flow::Quit;
        }
        crate::trace::trace!("recovery: producer joined");
        // Consume the unstick signal: it was only set to break the old
        // producer out of its buffer-full sleep. Leaving it set would make the
        // producer respawned next peek jump_to_track >= 0 and exit
        // immediately, wasting a spawn/join cycle before playback resumes.
        state.take_jump();
        crate::trace::trace!("recovery: dropping the old stream");
        self.stream = None;
        crate::trace::trace!("recovery: old stream dropped");

        // By the endpoint the last stream opened on: a default-device handle
        // names the default as it is now, so the old one compared equal to
        // the new one and "output moved to …" was never said on Windows.
        let moved = self.stream_endpoint != audio::device_key(&new_device);
        self.device = new_device;
        // DoP is the user's statement about a device: asked again for this one.
        let name = self.device.description().map(|d| d.name().to_string()).unwrap_or_default();
        state.dop_device.store(self.dop_flag || crate::dsd::dop_matches(&self.dop_devices, &name), Ordering::Relaxed);
        // Shared mode on a device that names a card holds that card, and one
        // through the sound server holds none (exclusive mode's card is taken
        // by prepare_exclusive_device).
        if !state.exclusive.load(Ordering::Relaxed) {
            audio::claim_card_for(&self.device);
        }

        // Re-label the header: recovery has moved playback to a different
        // endpoint, and it still names the one that was unplugged.
        if let Ok(desc) = self.device.description() {
            let new_name = desc.name().to_string();
            let shown = crate::ansi::sanitize_display(&new_name);
            let say_moved = says_output_moved(moved, returned, &self.ui.device_name, &shown);
            self.ui.device_name = shown;
            if let Some(gone) = &left_home {
                let (is, back) = if busy.is_some() { ("busy", "free") } else { ("gone", "back") };
                let back = if self.exclusive_home.is_some() { format!("; exclusive again when it is {back}") } else { String::new() };
                self.ui.set_status_for(format!("{gone} is {is}: shared mode on {new_name}{back}"), Duration::from_secs(8));
            } else if let Some(asked) = &busy {
                self.ui.set_status_for(crate::refused_note(false, asked, &new_name, true, ""), Duration::from_secs(8));
            } else if say_moved {
                self.ui.set_status(format!("output moved to {new_name}"));
            }
        }
        // The new device's own channel count: the old one's can make a
        // shared-mode WASAPI stream on a device with another layout fail to
        // open.
        self.out_channels = self.device
            .default_output_config()
            .map(|c| c.channels())
            .unwrap_or(2)
            .max(1);
        audio::note_device_layout(&self.state, &self.device, self.out_channels);
        let device_rate = self.device.default_output_config()
            .map(|c| c.sample_rate())
            .unwrap_or(48000);

        // Re-acquire exclusive (hog) mode on the new device if it was active
        // before the disconnect. The old hog refers to the (likely gone)
        // previous device — release is best-effort and harmless if the device
        // no longer exists.
        let target_rate = if state.exclusive.load(Ordering::Relaxed) {
            if let Some(old_id) = self.device_restore.hog.take() {
                audio::release_exclusive_mode(old_id);
            }
            // Its format is about to change: remember it first, so quitting
            // puts THIS device back too.
            self.device_restore.capture(&self.device);
            if let Ok(Some(id)) = audio::set_exclusive_mode(&self.device) {
                self.device_restore.hog = Some(id);
            }
            // A new device means new reachable rates. The same device (a retry
            // after a failed open) keeps the ones already probed: probing is
            // slow, on this thread, and ran again on every retry. An ASIO
            // driver is loaded afresh each time: a reset request or a silent
            // driver is what brought recovery here, and the SDK's answer to a
            // reset is a new driver (exit, then init).
            let unprobed = state.exclusive_caps.lock().map_or(true, |c| c.is_none());
            if moved || unprobed || asio_was_in_use || state.asio_device.load(Ordering::Relaxed) {
                let note = audio::probe_exclusive(&self.device, &state);
                // Its ASIO driver was in use and will not load again: the
                // device is unplugged, not being re-created — even while its
                // endpoint is still listed. WASAPI exclusive on it can only
                // fail (0x88890004, on screen): look for it again.
                if driver_lost(asio_was_in_use, state.asio_device.load(Ordering::Relaxed)) {
                    crate::trace::trace!("recovery: the ASIO driver did not load: looking for the device again");
                    self.asio_lost = true;
                    let at = match home_check(&mut self.home_missing_since, false, false, Instant::now()) {
                        Home::LookAt(at) => at,
                        _ => Instant::now(), // the next pass leaves it
                    };
                    self.wait_for_home(at);
                    return self.recovery_restarts(resume_at);
                }
                if let Some(note) = note {
                    self.ui.set_status_for(note, Duration::from_secs(8));
                }
            }
            if let Some(note) = locked_rate_note(&state, &self.device) {
                self.ui.set_status_for(note, Duration::from_secs(10));
            }
            // Straight to the current track's rate: opening at the device's
            // default first meant a second reopen at the track start a moment
            // later.
            match self.playlist.get(self.ui.current).and_then(|p| audio::track_playback(&state, p)) {
                Some((r, mode, layout)) => {
                    state.set_stream_mode(mode);
                    state.set_ring(&layout);
                    state.target_rate(r, mode, device_rate)
                }
                None => device_rate,
            }
        } else {
            state.set_stream_mode(crate::dsd::PlayMode::Pcm);
            let layout = self
                .playlist
                .get(self.ui.current)
                .and_then(|p| audio::track_playback(&state, p))
                .map_or_else(|| crate::channels::STEREO.to_vec(), |t| t.2);
            state.set_ring(&layout);
            device_rate
        };

        crate::trace::trace!("recovery: opening {} Hz (device {} Hz)", target_rate, device_rate);
        self.reopen_output(device_rate, target_rate, true);
        crate::trace::trace!("recovery: open done (stream: {})", self.stream.is_some());
        if self.stream.is_some() {
            // Whatever was missing is found (an ASIO driver opened while its
            // endpoint was being re-created): the next loss has its own grace.
            self.home_missing_since = None;
            self.asio_lost = false;
        }
        // Resume the current track where it left off. After a failed attempt
        // nothing plays, so the clock stays here and the next attempt resumes
        // at the same point.
        self.recovery_restarts(resume_at)
    }

    /// Producer done (playlist exhausted or error) and the ring played out.
    fn handle_producer_done(&mut self) -> Flow {
        if !self.state.producer_done.load(Ordering::Relaxed) {
            return Flow::Continue;
        }
        // Done is its last act: joined now, its end of the ring says what is
        // left to play (see `played_out`).
        if !self.join_producer() {
            return Flow::Quit;
        }
        if !played_out(self.prod.as_ref(), self.state.buffer_level.load(Ordering::Relaxed)) {
            return Flow::Continue;
        }
        // A broken last file: said now, the next start clears it.
        if let Some(msg) = self.state.decode_error.lock().ok().and_then(|mut e| e.take()) {
            self.report_skip(msg);
        }
        self.ended_at = Some(Instant::now());
        match ui::next_after_end(&self.state, &self.ui, &self.playlist, self.state.reported_pick().as_ref()) {
            Some(next) => ui::advance_to(&mut self.ui, &self.state, next),
            None => self.ui.current = self.playlist.len(), // Will trigger repeat-cycle or exit
        }
        Flow::NextTrack
    }

    /// Results from the background and notes from other threads, every
    /// pass of the loop; whatever changes what the screen shows asks for a
    /// frame.
    fn collect_background(&mut self) {
        self.watch_exclusive_home();
        self.watch_named_device();
        self.follow_recreated_device();
        self.follow_default_device();

        // A damaged stretch the producer skipped, or a device note.
        // Queued: on the first frame these meet the startup notices.
        if let Some(msg) = self.state.decode_notice.lock().ok().and_then(|mut n| n.take()) {
            self.ui.queue_notice(msg, Duration::from_secs(4));
            self.ui.dirty = true;
        }
        if let Some(msg) = crate::lyrics::take_save_note() {
            self.ui.queue_notice(msg, Duration::from_secs(4));
            self.ui.dirty = true;
        }
        if let Some(msg) = audio::take_notice() {
            self.ui.queue_notice(msg, Duration::from_secs(5));
            self.ui.dirty = true;
        }

        self.ui.poll_lyrics();

        // The tab panel: a tab to look for (opened, or another track), and
        // the worker's answer.
        if crate::tab_panel::step(&mut self.ui, &self.playlist) {
            self.ui.dirty = true;
        }

        // Check if background cover fetch has completed
        let cover = self.ui.cover_receiver.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(cover) = cover {
            let art = match &cover {
                Some(found) => found.art_url.clone(),
                None if self.ui.os_art => cover::no_art_url(),
                None => None,
            };
            self.ui.cover = cover.map(|found| found.image);
            self.ui.cover_receiver = None;
            // The renderers draw the cover per frame, emit-on-change:
            // a newly arrived image needs exactly one repaint.
            self.ui.cover_dirty_frame = true;
            self.ui.dirty = true;
            // The OS's widget has had the track since it started; a theme
            // switch re-decoding the same cover sends it nothing new.
            if art != self.ui.art_url {
                self.ui.art_url = art;
                self.publish_now_playing(self.state.time_secs());
            }
        }

        // OS now-playing refresh: pushing one every UI frame (~20 Hz) is
        // needless objc/D-Bus traffic. Pause-state changes go out immediately;
        // the position otherwise syncs at ~1 Hz.
        if let Some(ref mut mc) = self.media_controls {
            let paused_now = self.state.is_paused();
            if paused_now != self.last_mk_paused
                || self.last_mk_push.elapsed() >= Duration::from_secs(1)
            {
                media_keys::update_playback(mc, paused_now, self.state.time_secs());
                self.last_mk_paused = paused_now;
                self.last_mk_push = Instant::now();
            }
        }
    }

    /// One UI frame: feed the analyser, draw.
    fn render_frame(&mut self) {
        let state = Arc::clone(&self.state);
        // The analyser only matters to a frame that shows a visualization:
        // elsewhere its samples are dropped (the FFT is most of a frame's
        // cost). HiFi's VU panel is its player view's visualization.
        if state.shown_viz() != VizMode::None && self.ui.viz_on_screen() {
            let viz_available = self.viz_cons.slots();
            if viz_available > 0 {
                if let Ok(chunk) = self.viz_cons.read_chunk(viz_available) {
                    let (first, second) = chunk.as_slices();
                    self.viz_scratch.clear();
                    self.viz_scratch.extend_from_slice(first);
                    self.viz_scratch.extend_from_slice(second);
                    chunk.commit_all();
                    self.viz_analyser.process(&self.viz_scratch, 2, &state);
                }
            }
        } else {
            let viz_available = self.viz_cons.slots();
            if viz_available > 0 {
                if let Ok(chunk) = self.viz_cons.read_chunk(viz_available) {
                    chunk.commit_all();
                }
            }
        }

        // Minimal keeps cpu/mem in its SIGNAL panel permanently, so the
        // sampler has to run there regardless of the `I` toggle.
        if state.show_stats() || state.theme_kind() == theme::ThemeKind::Minimal {
            self.stats.update();
        }

        // Begin synchronized update (DEC mode 2026) before any frame output —
        // including the full repaint below, which also runs on every viz
        // mode/style key — so the erase-then-repaint is presented atomically.
        // Closed after the status block. Ignored by terminals that don't
        // support it.
        crate::term::out!("\x1B[?2026h");
        self.repaint_screen();

        // Refresh filename from the metadata cache once the background
        // scan has caught up (replaces the raw filename fallback shown
        // right after a skip).
        if self.ui.current < self.playlist.len() {
            let fresh = self.ui.metadata_cache.display_name(self.ui.current, &self.playlist[self.ui.current]);
            if fresh != self.filename {
                self.filename = fresh;
            }
        }

        self.draw_status();
        crate::term::out!("\x1B[?2026l");
        crate::term::flush();
    }

    /// While exclusive mode's device is unplugged, look for it every 2 s by
    /// its id (not its name, nor the system default, which need not come
    /// back to it); found, a recovery reopens it exclusively and playback
    /// carries on where it was.
    fn watch_exclusive_home(&mut self) {
        if self.exclusive_home.is_none() || self.last_home_poll.elapsed() < HOME_POLL {
            return;
        }
        self.last_home_poll = Instant::now();
        let Some((id, name)) = self.exclusive_home.clone() else { return };
        crate::trace::trace!("watch: listing devices");
        let found = audio::find_by_key(&self.host, &id);
        crate::trace::trace!("watch: listed ({})", if found.is_some() { "found" } else { "not there" });
        // Busy, it waits: going back would only end the music on the default.
        let Some(found) = found.filter(|d| !audio::held_elsewhere(d)) else {
            return;
        };
        let Ok(home) = audio::prepare_exclusive_device(&self.host, &found) else { return };
        self.exclusive_home = None;
        self.returning_home = Some(home);
        self.ui.recovery_retry_at = None;
        self.ui.recovery_failures = 0;
        self.ui.output_opened_at = None;
        self.ui.set_status_for(format!("{name} is back: exclusive mode"), Duration::from_secs(4));
        self.state.lose_stream(crate::state::StreamLoss::HomeBack);
    }

    /// The same in shared mode for the device `--device` names: back, a
    /// recovery takes playback to it ("output moved to …"). It stayed on the
    /// default for the rest of the session.
    fn watch_named_device(&mut self) {
        let exclusive = self.state.exclusive.load(Ordering::Relaxed);
        if !looks_for_named(self.named, exclusive, self.exclusive_home.is_some()) || self.last_home_poll.elapsed() < HOME_POLL {
            return;
        }
        self.last_home_poll = Instant::now();
        let Some(name) = &self.device_arg else { return };
        // Back, but another program has it: not yet.
        if audio::find_device_by_name(&self.host, name, None).is_none_or(|d| audio::held_elsewhere(&d)) {
            return;
        }
        self.ui.recovery_retry_at = None;
        self.ui.recovery_failures = 0;
        self.ui.output_opened_at = None;
        self.state.lose_stream(crate::state::StreamLoss::HomeBack);
    }

    /// Focusrite's driver re-creates the device's Windows endpoint under
    /// another id when ASIO changes its clock. A moment after such an open,
    /// the device handle and the id the session saves follow it: a WASAPI
    /// fallback then opens the live endpoint, and the next launch finds the
    /// device by its own id instead of by `wasapi_logic::successor`.
    fn follow_recreated_device(&mut self) {
        let Some(at) = self.device_check_at else { return };
        if Instant::now() < at {
            return;
        }
        self.device_check_at = None;
        if !self.state.exclusive.load(Ordering::Relaxed) {
            return;
        }
        let Some(key) = self.exclusive_id.clone() else { return };
        let Some(found) = audio::find_by_key(&self.host, &key) else { return };
        if found.id().ok() != self.device.id().ok() {
            self.exclusive_id = audio::device_key(&found);
            crate::trace::trace!("device: {key} is now {:?}", self.exclusive_id);
            // The same hardware, playing on: its new endpoint is the stream's.
            self.stream_endpoint = self.exclusive_id.clone();
            self.device = found;
        }
    }

    /// Detect an endpoint change the stream never reported.
    ///
    /// Unplugging a device does not always raise a stream error: WASAPI
    /// shared mode reroutes the stream to the new default endpoint
    /// transparently, so playback carries on and the error callback never
    /// fires — leaving the header naming a device that is no longer producing
    /// sound. Only meaningful when we follow the default (an explicit
    /// --device stays put), and polled at ~1 Hz because enumerating endpoints
    /// is a COM call.
    fn follow_default_device(&mut self) {
        // The OS rerouted our default-device stream (cpal DeviceChanged, e.g.
        // AirPods connecting). The stream is STILL PLAYING on the new output
        // — rebuilding it would restart the track at the last whole second.
        // Only our device handle and the header's label follow;
        // the poll below runs now rather than after its 1 s throttle.
        // Exclusive mode never gets here: its reroutes are classified as a
        // rebuild (see classify_stream_error).
        let rerouted = self.state.device_rerouted.swap(false, Ordering::Relaxed);
        if rerouted {
            if let Some(d) = self.host.default_output_device() {
                // The stream moved with the default (CoreAudio reroutes it).
                self.stream_endpoint = audio::device_key(&d);
                self.device = d;
                self.follow_layout();
            }
        }
        // Exclusive mode is pinned to its device, so the system default moving
        // (which Keet's own hog mode causes) is not our output moving —
        // relabelling to it announced "output now on MacBook speakers" while
        // playback stayed on the DAC.
        if self.named != Named::Playing
            && !self.state.exclusive.load(Ordering::Relaxed)
            && (rerouted || self.last_device_poll.elapsed() >= Duration::from_secs(1))
        {
            self.last_device_poll = Instant::now();
            // Not exclusive mode's device, back and the default again: Windows
            // leaves the stream where it is until exclusive mode takes that
            // one (`on_invalidated`).
            let away = self.exclusive_home.as_ref().filter(|_| cfg!(target_os = "windows")).map(|(id, _)| id);
            let current = self.host
                .default_output_device()
                .filter(|d| away.is_none() || audio::device_key(d).as_ref() != away)
                .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));
            if let Some(name) = current {
                if default_renamed(&self.ui.device_name, &name) {
                    self.ui.device_name = crate::ansi::sanitize_display(&name);
                    self.ui.set_status(format!("output now on {name}"));
                }
            }
        }
    }

    /// The stream moved to another device by itself: that one's channels and
    /// speaker order from now on, and a new stream when the surround one
    /// playing no longer fits it.
    fn follow_layout(&mut self) {
        let layout = |state: &PlayerState| {
            let order = state.device_order.lock().map(|o| o.clone()).unwrap_or(crate::channels::DeviceOrder::Wave);
            (order, state.device_channels.load(Ordering::Relaxed))
        };
        let was = layout(&self.state);
        self.out_channels = self.device.default_output_config().map_or(2, |c| c.channels()).max(1);
        audio::note_device_layout(&self.state, &self.device, self.out_channels);
        if misrouted(&self.state.ring_layout(), &was, &layout(&self.state)) {
            self.state.lose_stream(state::StreamLoss::Device);
        }
    }
}

/// The output as the screen described it before `announce_open`: a failed
/// open puts it back, since the player keeps the old stream's rate and the
/// next producer runs at it (left at the target, the clock and the resume
/// position read through the wrong rate, further off with every retry).
#[derive(Clone, Copy)]
struct Shown {
    rate: u32,
    bits: u32,
}

impl Shown {
    fn of(state: &PlayerState) -> Self {
        Shown {
            rate: state.output_rate.load(Ordering::Relaxed) as u32,
            bits: state.output_bits.load(Ordering::Relaxed),
        }
    }

    fn restore(self, state: &PlayerState) {
        if self.rate > 0 {
            describe_reopen(state, self.rate);
        }
        state.output_bits.store(self.bits, Ordering::Relaxed);
    }
}

/// Before an open: whether a frame is painted first (true), and what it says
/// of the output it is about to open. `switching`: an ASIO clock change,
/// whose note says why the screen stands still.
///
/// A recovery's open always paints one, at the rate it opens: the Scarlett
/// coming back at the clock it kept has no note, and the gone shared stream's
/// header ("Sonar · shared", "resampled") stayed up through its 0.35 s open.
/// A switch for a track not open yet (a jump, the repeat-all wrap: the header
/// shows that track) paints at the rate it opens; a switch at a natural track
/// change keeps the stream the last track played through, which the header
/// still shows. A quick open paints nothing: the frame after shows it.
fn announce_open(state: &PlayerState, target: u32, by_recovery: bool, switching: bool) -> bool {
    if by_recovery || (switching && !state.track_format_known()) {
        describe_reopen(state, target);
    }
    by_recovery || switching
}

/// Before recovery's open, the header describes the stream being opened:
/// the stream it replaces is gone (a device's return: the shared one at
/// 96 kHz), and the frame painted while an ASIO driver changes its clock
/// showed "ASIO · 96 kHz" and "resampled 192k→96k" for a second. Recovery
/// keeps the track, so `target` is its rate; the open stores what it got.
/// For a track not open yet too (see `announce_open`), not for a switch
/// at a natural track change: the header still shows the track that ended.
///
/// The clock is samples over the output rate (`PlayerState::time_secs`), so
/// the count is rescaled to the new rate with it: left as
/// the shared stream's, the same frame read 00:13 for 00:26. Nothing else
/// writes them now — recovery has joined the producer and dropped the old
/// stream — and the new producer starts its own count.
fn describe_reopen(state: &PlayerState, target: u32) {
    let new = u64::from(target);
    let old = state.output_rate.swap(new, Ordering::Relaxed);
    if old > 0 && old != new {
        let rescale = |n: u64| (u128::from(n) * u128::from(new) / u128::from(old)) as u64;
        state.samples_played.store(rescale(state.samples_played.load(Ordering::Relaxed)), Ordering::Relaxed);
    }
    state.output_bits.store(0, Ordering::Relaxed);
    // Counted against the old rate, and the old producer's: the new one queues its own.
    state.clear_pending();
}

/// Whether recovery says "output moved to …": the stream is on another
/// endpoint, not exclusive mode's device coming back (said on its own), and
/// the user can see the difference.
fn says_output_moved(moved: bool, returned: bool, shown_before: &str, shown_now: &str) -> bool {
    // A re-created endpoint (the same device under a new id: Focusrite's
    // driver on every clock change) keeps its name: nothing moved.
    moved && !returned && shown_before != shown_now
}

/// Whether the default output (`default_now`, as the OS names it) is another
/// device than the header names (`shown`, cleaned for display): a shared
/// stream on the default plays there now ("output now on …"). Compared with
/// what the header shows, which recovery relabels as it moves: a copy of the
/// name that recovery never updated said every move a second time.
fn default_renamed(shown: &str, default_now: &str) -> bool {
    crate::ansi::sanitize_display(default_now) != shown
}

/// How long after an ASIO open its device's endpoint is looked for again:
/// a re-created one is in place well within it (seen: about 1 s).
const DEVICE_SETTLE: Duration = Duration::from_secs(3);

/// How often an unplugged exclusive-mode device is looked for.
const HOME_POLL: Duration = Duration::from_secs(2);

/// How long a device may still play once the ring has played out.
const DEVICE_TAIL: Duration = Duration::from_millis(200);

/// How the notice of an output lost within `OUTPUT_PROVEN_AFTER` begins.
const STOPPED_EARLY: &str = "the output stopped right after opening";

/// Where shared mode stands with the device `--device` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named {
    /// None named, or it was not there at startup: the default output.
    No,
    Playing,
    /// Unplugged, or taken by another program: on the default until it is
    /// back and free (`watch_named_device`).
    Gone,
}

impl Named {
    /// After a lost stream: `found`, whether the named device is listed and
    /// no other program has it.
    fn after_loss(self, found: bool) -> Named {
        match self {
            _ if found => Named::Playing,
            Named::No => Named::No,
            _ => Named::Gone,
        }
    }

    /// Exclusive mode took its device back.
    fn after_return(self) -> Named {
        match self {
            Named::Gone => Named::Playing,
            _ => self,
        }
    }
}

/// Whether shared mode looks for the device `--device` names
/// (`watch_named_device`).
fn looks_for_named(named: Named, exclusive: bool, home_away: bool) -> bool {
    named == Named::Gone && !exclusive && !home_away
}

/// Whether a surround stream the system moved to another device (`was` →
/// `now`: speaker order, channel count) sends its channels to the wrong
/// speakers, or to none.
fn misrouted(ring: &[crate::channels::Pos], was: &(crate::channels::DeviceOrder, usize), now: &(crate::channels::DeviceOrder, usize)) -> bool {
    let route = |(order, channels): &(crate::channels::DeviceOrder, usize)| crate::channels::route(ring, order, *channels);
    ring.len() > 2 && route(was) != route(now)
}

/// What recovery does about its exclusive-mode device (`home_check`).
#[derive(Debug, PartialEq, Eq)]
enum Home {
    /// Open it: its endpoint is there, or its ASIO driver is in use — the
    /// driver is the device (a Focusrite re-creates its endpoint on every
    /// clock change), and one that will not load sends recovery back here.
    Open,
    /// Not there: look again then ("waiting for …").
    LookAt(Instant),
    /// Gone for `HOME_GRACE`: play on in shared mode on the default (the
    /// caller clears `missing_since` as it leaves).
    Leave,
}

/// Whether recovery opens its exclusive-mode device, looks for it again or
/// leaves it. `missing_since` is when its endpoint was first missed: set by
/// that miss even while the ASIO driver keeps the device, so a driver that
/// will not load (the device really is unplugged) has spent that time from
/// the grace; cleared when the endpoint is found (and by the caller once a
/// stream opens, or as it leaves).
fn home_check(missing_since: &mut Option<Instant>, endpoint: bool, driver: bool, now: Instant) -> Home {
    if endpoint {
        *missing_since = None;
        return Home::Open;
    }
    let since = *missing_since.get_or_insert(now);
    if driver {
        return Home::Open;
    }
    let deadline = since + HOME_GRACE;
    if now < deadline {
        Home::LookAt((now + HOME_LOOK).min(deadline))
    } else {
        Home::Leave
    }
}

/// `home_check` for recovery: `found`, whether Windows lists the device's
/// endpoint; `asio_lost`, whether its driver would not reload last time.
/// Then a listed endpoint is no proof the device is there (the Scarlett's
/// stays listed up to 0.9 s after its driver goes): the driver is tried
/// again while the grace lasts, which the listing does not restart.
fn home_look(missing_since: &mut Option<Instant>, found: bool, asio_in_use: bool, asio_lost: bool, now: Instant) -> Home {
    if !asio_lost {
        return home_check(missing_since, found, asio_in_use, now);
    }
    match home_check(missing_since, false, false, now) {
        Home::LookAt(_) if found => Home::Open,
        h => h,
    }
}

/// Whether recovery's reload of an ASIO driver that was in use failed: the
/// device is gone even while Windows still lists its endpoint (the
/// Scarlett's driver asked for a reset 0.3–0.9 s before its endpoint went),
/// and WASAPI exclusive on it can only fail.
fn driver_lost(was_in_use: bool, loaded: bool) -> bool {
    was_in_use && !loaded
}

/// What a shared-mode stream does when cpal says it was invalidated.
#[derive(Debug, PartialEq, Eq)]
enum Invalidated {
    /// Its device is still the default: play on (`Liveness` watches it).
    PlayOn,
    /// The default is another device now, or nobody knows: rebuild on it.
    Follow,
}

/// On Windows cpal tells a default-device stream of every change of the
/// default output as StreamInvalidated — also of one that changes nothing
/// (SteelSeries GG setting its own default again after an unplug) — and the
/// stream plays on its own device: WASAPI never rebinds it. `stream_device`
/// is the endpoint the stream opened on, `default_now` the default's.
///
/// `away`: the exclusive-mode device being waited for. Back, Windows can make
/// it the default at once; the stream plays on where it is until exclusive
/// mode takes the device (`watch_exclusive_home`), or it moved twice.
fn on_invalidated(stream_device: Option<&str>, default_now: Option<&str>, away: Option<&str>) -> Invalidated {
    match (stream_device, default_now) {
        (Some(ours), Some(now)) if ours == now || away == Some(now) => Invalidated::PlayOn,
        _ => Invalidated::Follow,
    }
}

/// A stream kept after an invalidation must still be calling back: armed
/// with the callback count, it is alive once the count moves and stalled
/// after `STALL_AFTER` without a move (said once; a stalled stream is
/// rebuilt). A paused stream calls back too (it plays silence).
#[derive(Default)]
struct Liveness {
    armed: Option<(u64, Instant)>,
}

impl Liveness {
    fn arm(&mut self, runs: u64, now: Instant) {
        self.armed = Some((runs, now));
    }

    fn stalled(&mut self, runs: u64, now: Instant) -> bool {
        let Some((at, since)) = self.armed else { return false };
        if runs != at {
            self.armed = None;
            return false;
        }
        if now.saturating_duration_since(since) < STALL_AFTER {
            return false;
        }
        self.armed = None;
        true
    }
}

/// How long a kept stream may go without a callback (WASAPI's shared-mode
/// period is 10 ms).
const STALL_AFTER: Duration = Duration::from_millis(500);

/// How often recovery looks for a missing exclusive-mode device during the
/// grace: its own pace, not the retry backoff's, which doubles (1, 2, 4 s)
/// and made the first look past the grace come 6.1 s after an unplug.
const HOME_LOOK: Duration = Duration::from_millis(500);

/// How long recovery keeps looking for a missing exclusive-mode device
/// before playing on in shared mode.
const HOME_GRACE: Duration = Duration::from_millis(2_500);

/// The loop's longest wait: the producer's questions, track changes and
/// media keys are answered at least this often.
const TICK: Duration = Duration::from_millis(50);

/// A still screen (no visualization moving) is redrawn this often: enough
/// for the clock and for status messages to come and go on time.
const IDLE_FRAME: Duration = Duration::from_millis(250);

/// A track opening for longer than this shows its title meanwhile; quicker,
/// it would only flash without its format.
const OPEN_UNSEEN: Duration = Duration::from_millis(100);

/// While playing, the session is saved this often (and at every track start):
/// what a crash or a power cut can lose of it.
const SAVE_EVERY: Duration = Duration::from_secs(30);

/// After a pause the visualization keeps its frame rate this long, so bars
/// and peaks fall smoothly to rest.
const VIZ_SETTLE: Duration = Duration::from_secs(2);

/// The galaxy's frame interval while paused (when the setting is faster):
/// it turns on its own, but a pause need not cost a playing frame rate.
const PAUSED_GALAXY_FRAME: Duration = Duration::from_millis(100);

/// Pump the media keys and, when one changed something (play/pause, a
/// skip, a seek), ask for a frame at once. Every loop pumps through here:
/// the main loop used to pump without taking the change, so a media key
/// showed up to `IDLE_FRAME` late.
fn pump_media_keys(state: &PlayerState, ui: &mut UiState) {
    media_keys::poll();
    if state.take_remote_change() {
        ui.dirty = true;
    }
}

/// Whether the Kitty spectrogram image went away in this draw (`shown`:
/// whether the last one placed it, updated to this one).
fn kitty_viz_gone(shown: &mut bool, kitty: bool) -> bool {
    let now = kitty && crate::tui::placed(crate::tui::ImageSlot::Viz);
    let gone = *shown && !now;
    *shown = now;
    gone
}

/// How long the loop waits for input: until the next frame is due, never
/// past a TICK, never past "Quit?" running out (`quit_until`): its box
/// must go when it does, and never past the next track's first frame
/// (`track_start`, `PlayerState::next_start_in`): its title shows then.
fn loop_wait(frame_left: Duration, quit_until: Option<Instant>, track_start: Option<Duration>, now: Instant) -> Duration {
    let wait = frame_left.min(TICK).min(track_start.unwrap_or(TICK));
    match quit_until {
        Some(t) => wait.min(t.saturating_duration_since(now)),
        None => wait,
    }
}

/// Time between frames when nothing asked for one: the visualization's frame
/// rate while one moves on screen — playing, or settling after a pause —
/// otherwise `IDLE_FRAME`. The galaxy turns on its own, so a paused one
/// keeps moving, at `PAUSED_GALAXY_FRAME` at most; the cymatics plate
/// stands still when paused (its shimmer runs on playing time). The
/// analysis spectrogram keeps its own cadence, one column per frame, which
/// keeps its scrolling even. A tab moving with the song (`tab_moving`) is
/// drawn at the visualization's rate too, or it jumps 4 times a second.
fn frame_interval(state: &PlayerState, viz_on_screen: bool, playing_recently: bool, tab_moving: bool) -> Duration {
    let still = frame_interval_viz(state, viz_on_screen, playing_recently);
    if tab_moving && playing_recently && still == IDLE_FRAME { state.viz_frame() } else { still }
}

fn frame_interval_viz(state: &PlayerState, viz_on_screen: bool, playing_recently: bool) -> Duration {
    // What is on screen, not the setting: HiFi's slot is always the VU panel
    // (a galaxy chosen in another theme kept a paused HiFi at full rate).
    let mode = state.shown_viz();
    let shown = viz_on_screen && mode != VizMode::None;
    if shown && !playing_recently && mode == VizMode::Galaxy {
        state.viz_frame().max(PAUSED_GALAXY_FRAME)
    } else if !(shown && playing_recently) {
        IDLE_FRAME
    } else if mode == VizMode::SpectrogramAnalysis {
        Duration::from_millis(state::spectro_frame_ms(state.output_rate.load(Ordering::Relaxed)))
    } else {
        state.viz_frame()
    }
}

/// The settings `Shift+W` saves, as `config.json` keys: the docked panels,
/// the look and the sound. `eq` is None for a Custom EQ (not a preset; the
/// saved EQ is left as it was).
fn default_values(
    state: &PlayerState,
    ui: &UiState,
    eq: Option<&str>,
    crossfeed: &str,
) -> Vec<(&'static str, serde_json::Value)> {
    use serde_json::json;
    let docked: Vec<&str> = ui
        .docked
        .iter()
        .filter(|&&v| !(v == ViewMode::Playlist && ui.library_auto_docked))
        .filter_map(|v| match v {
            ViewMode::Playlist => Some("playlist"),
            ViewMode::Lyrics => Some("lyrics"),
            ViewMode::Tab => Some("tab"),
            _ => None,
        })
        .collect();
    let mut out = vec![
        ("docked", json!(docked)),
        ("theme", json!(state.theme_kind().name())),
        ("viz", json!(state.viz_mode().config_name())),
        ("viz_style", json!(state.viz_style().name())),
        ("vu_meter", json!(state.vu_kind().name())),
        ("crossfeed", json!(crossfeed)),
        ("rg_mode", json!(state.rg_mode().name().to_ascii_lowercase())),
        ("mouse", json!(state.mouse.load(Ordering::Relaxed))),
    ];
    if let Some(eq) = eq {
        out.push(("eq", json!(eq)));
    }
    out
}

/// After the producer is joined: the track a jump or a skip back goes to,
/// then the ring drained. The signal is taken FIRST: while it is pending
/// `await_consumer_drain` returns at once (it unsticks a producer), the drain
/// request outlived the wait, and the next stream's first callback threw the
/// new track's opening away (a skip back from DSD to PCM rebuilds the stream).
fn take_jump_and_drain(state: &PlayerState, current: usize, ring_used: bool) -> Option<usize> {
    let target = state.take_jump().or_else(|| state.take_skip_prev().then(|| current.saturating_sub(1)));
    if ring_used {
        state.reset_consumer_counter.store(true, Ordering::Release);
        await_consumer_drain(state);
    }
    target
}

/// Whether a play counts: half the song heard, or four minutes (the
/// Last.fm rule servers follow), whichever comes first; never a song under
/// 30 s (Last.fm's rule too: a library of half-second files counted each).
pub(crate) fn scrobble_due(played_secs: f64, duration_secs: Option<f64>) -> bool {
    played_secs >= 240.0 || duration_secs.is_some_and(|d| d >= 30.0 && played_secs >= d / 2.0)
}

/// What the status line says about buffering: nothing while the user has
/// paused (the screen says paused; the ring fills meanwhile).
pub(crate) fn buffering_note(on: bool, paused: bool) -> Option<&'static str> {
    (on && !paused).then_some("buffering…")
}

/// The play last told to a server: its key, its track, and whether it counted.
type ToldPlay = ((usize, u64), Option<crate::track::Track>, bool);

/// What to tell a server now: a new play (false), or that the play counts
/// (true). One taken up past the point where it counts (a resumed session)
/// has counted already.
/// (A held next track restarts with neither count of `key` moving: the track
/// tells.)
fn scrobble_step(
    last: &mut Option<ToldPlay>,
    key: (usize, u64),
    track: &Option<crate::track::Track>,
    clock: f64,
    paused: bool,
    duration: impl Fn() -> Option<f64>,
) -> Option<bool> {
    if last.as_ref().is_none_or(|p| p.0 != key || p.1 != *track) {
        *last = Some((key, track.clone(), scrobble_due(clock, duration())));
        return Some(false);
    }
    let done = &mut last.as_mut()?.2;
    if *done || paused || !scrobble_due(clock, duration()) {
        return None;
    }
    *done = true;
    Some(true)
}

fn scrobble(track: crate::track::RemoteTrack, submission: bool) {
    if let Some(client) = crate::catalog::client(track.server) {
        std::thread::spawn(move || client.scrobble(&track.id, submission));
    }
}

/// Below this much in the ring, with the reader waiting on the server, the
/// output waits too (`Buffering`): a pause, not a run of gaps.
pub const BUFFER_LOW_SECS: f64 = 0.5;
/// ...until this much is in.
pub const BUFFER_RESUME_SECS: f64 = 3.0;
/// The reader no longer waiting for this long: the track's input is in, and
/// what is buffered plays out.
const BUFFER_DONE_AFTER: Duration = Duration::from_millis(500);

/// Whether the output waits for a slow server (`PlayerState::buffering`).
#[derive(Default)]
pub(crate) struct Buffering {
    on: bool,
    /// When the reader last stopped waiting.
    idle_since: Option<Instant>,
}

impl Buffering {
    /// `ring_secs` buffered, the reader waiting on the network or not: on or off.
    pub(crate) fn update(&mut self, ring_secs: f64, net_waiting: bool, ring_fed: bool, now: Instant) -> bool {
        self.idle_since = if net_waiting { None } else { self.idle_since.or(Some(now)) };
        self.on = if self.on {
            let done = self.idle_since.is_some_and(|t| now.saturating_duration_since(t) >= BUFFER_DONE_AFTER);
            ring_secs < BUFFER_RESUME_SECS && !ring_fed && !done
        } else {
            ring_secs < BUFFER_LOW_SECS && net_waiting
        };
        self.on
    }
}

/// Whether `start_track` still waits for the producer to open its track.
fn awaiting_open(state: &PlayerState) -> bool {
    !state.track_info_ready.load(Ordering::Relaxed)
        && !state.producer_done.load(Ordering::Relaxed)
        && !state.server_lost_pending()
        && !state.rate_change_needed.load(Ordering::Relaxed)
        && !state.should_quit()
}

/// Whether the track `start_track` waited for is not open, and what to do is
/// the loop's: its server is gone (`handle_server_lost`); it is broken, or `↑`
/// left it, and the track after it needs another rate (`handle_rate_change`);
/// or `↓`, a jump or quit ended its producer (`tick`). Taken for a file that
/// will not open, `↓` during a clock change went on to the next track.
fn unopened_for_the_loop(state: &PlayerState) -> bool {
    !state.track_info_ready.load(Ordering::Relaxed)
        && (state.server_lost_pending()
            || state.rate_change_needed.load(Ordering::Relaxed)
            || decode::producer_should_unstick(state))
}

/// Whether `start_track` still waits for its first second of audio
/// (`threshold`, in samples). Over as well once the producer reports another
/// track (`transitions`: the count before it was spawned): it lets the ring run
/// down to 0.5 s before each one, so with tracks of half a second the second is
/// never reached, and the screen stood on the first at 00:00 while the rest
/// played (71 s and 142 tracks of a server's library).
fn awaiting_first_audio(state: &PlayerState, threshold: usize, transitions: usize) -> bool {
    state.track_transition_count.load(Ordering::Acquire) == transitions
        && state.buffer_level.load(Ordering::Relaxed) < threshold
        && !state.producer_done.load(Ordering::Relaxed)
        && !state.server_lost_pending()
        && !state.rate_change_needed.load(Ordering::Relaxed)
        && !state.stream_error.load(Ordering::Relaxed)
        && !state.should_quit()
}

/// Whether what a finished producer queued has been played: its end of the ring
/// (home once its thread is joined) sees nothing left, and the output has since
/// looked and found nothing (`buffer_level`, written before each read, so the
/// last samples have reached the device). `buffer_level` alone is not enough: it
/// is `start_track`'s 0 until the output's first pass, and an ASIO driver
/// relocking its clock reads nothing for 150 ms — a track short enough to fit in
/// the ring (3 s) was decoded by then, taken for played, and never heard, and a
/// run of them at different rates was one clock change after another.
fn played_out(producer: Option<&rtrb::Producer<f32>>, buffer_level: usize) -> bool {
    buffer_level == 0 && producer.is_none_or(|p| p.slots() == p.buffer().capacity())
}

/// Whether the wait before a rate change goes on: the track heard has not
/// played out, and no key has left it. Paused in its last seconds, it waits
/// for the pause to end; one `↑` left while paused has nothing to wait for
/// (it stood on the screen until the pause ended, as if nothing was pressed).
fn playing_out(state: &PlayerState, producer: Option<&rtrb::Producer<f32>>) -> bool {
    let paused_in_it = state.is_paused() && state.rate_change_after_end.load(Ordering::Relaxed);
    !decode::producer_should_unstick(state) // quit, `↓`, a jump
        && !state.stream_error.load(Ordering::Relaxed)
        && !state.skip_next.load(Ordering::Relaxed)
        && !state.seek_before_rate_change()
        && (paused_in_it || !played_out(producer, state.buffer_level.load(Ordering::Relaxed)))
}

/// Losses in a row of one track before Keet asks whether its server is up.
const SERVER_CHECK_AFTER: u32 = 3;

/// A track held because its server went away (`PlayerState::set_server_lost`):
/// tried again once the ring has played out, after 1, 2, 4, then every 8 s
/// (`recovery_backoff`), the count starting afresh once a retry has brought
/// `OUTPUT_PROVEN_AFTER` more of the song.
#[derive(Default)]
pub(crate) struct ServerHold {
    lost: Option<(state::Pick, f64)>,
    retry_at: Option<Instant>,
    /// The track last lost, and where in it.
    last: Option<(crate::track::Track, f64)>,
    /// Its losses in a row: the wait grows with them (see also `should_check`).
    losses: u32,
    /// Its server answered during them (see `server_answered`).
    answered: bool,
    /// Whether its server is up, being asked (see `should_check`).
    check: Option<std::sync::mpsc::Receiver<bool>>,
}

impl ServerHold {
    /// Hold `pick` at `at` seconds; the wait before the next try.
    pub(crate) fn lose(&mut self, pick: state::Pick, at: f64, now: Instant) -> Duration {
        // Whether it has played on goes by the place, not the time: a try can
        // sit out the server's timeouts, longer than `OUTPUT_PROVEN_AFTER`.
        let stuck = self.last.as_ref().is_some_and(|(track, was)| {
            *track == pick.track && (at - was).abs() < OUTPUT_PROVEN_AFTER.as_secs_f64()
        });
        if !stuck {
            self.last = Some((pick.track.clone(), at));
            self.losses = 0;
            self.answered = false;
        }
        let wait = crate::recovery_backoff(self.losses);
        self.losses = self.losses.saturating_add(1);
        self.lost = Some((pick, at));
        self.retry_at = Some(now + wait);
        wait
    }

    pub(crate) fn holding(&self) -> bool {
        self.lost.is_some()
    }

    /// The held track failed `SERVER_CHECK_AFTER` times in a row: time to ask
    /// whether its server is up (then the fault is the track's: skip it).
    pub(crate) fn should_check(&self) -> bool {
        self.lost.is_some() && self.losses >= SERVER_CHECK_AFTER
    }

    /// Its server answered a ping: whether the track is at fault. Not at the
    /// first answer: a server just back gets one more try.
    pub(crate) fn server_answered(&mut self) -> bool {
        std::mem::replace(&mut self.answered, true)
    }

    /// The track to try again, once its wait is over and the ring has run dry.
    pub(crate) fn take_due(&mut self, now: Instant, ring_empty: bool) -> Option<(state::Pick, f64)> {
        if !ring_empty || self.retry_at.is_none_or(|t| now < t) {
            return None;
        }
        self.retry_at = None;
        self.lost.take()
    }

    /// Let go of the held track (a skip, a jump), its losses forgotten.
    pub(crate) fn clear(&mut self) -> Option<(state::Pick, f64)> {
        std::mem::take(self).lost
    }
}

#[cfg(test)]
mod tests {
    use super::{scrobble_due, Buffering};

    /// A drive that dropped out for a few seconds: its songs stayed passed
    /// over for good, and repeat-all played the one song it still had.
    #[test]
    fn a_new_round_tries_every_file_again() {
        let state = crate::state::PlayerState::new();
        let list = ["/a", "/b"].map(|p| crate::track::Track::from(std::path::PathBuf::from(p)));
        state.mark_unplayable(&list[1], false);
        assert_eq!(super::new_round(&state, &list), super::Duration::ZERO);
        assert!(!state.is_unplayable(&list[1]));
        // Nothing in the list played: a breath first, or the rounds spin.
        list.iter().for_each(|t| state.mark_unplayable(t, false));
        assert_eq!(super::new_round(&state, &list), super::ROUND_PAUSE);
        assert!(!list.iter().any(|t| state.is_unplayable(t)));
    }

    #[test]
    fn a_play_is_told_once_and_counted_once() {
        use crate::track::{RemoteTrack, ServerId, Track};
        let song = |id: &str| Some(Track::Remote(RemoteTrack { server: ServerId(0), id: id.into(), suffix: "flac".into() }));
        let (a, b) = (song("1"), song("2"));
        let mut last = None;
        let mut step = |key, track: &Option<Track>, at| super::scrobble_step(&mut last, key, track, at, false, || Some(240.0));
        assert_eq!(step((0, 0), &a, 0.0), Some(false));
        assert_eq!(step((0, 0), &a, 119.0), None);
        assert_eq!(step((0, 0), &a, 120.0), Some(true));
        assert_eq!(step((0, 0), &a, 121.0), None);
        assert_eq!(step((0, 0), &a, 5.0), None, "a restart where it stopped is the same play");
        // The next track held and restarted: same transition and start counts,
        // another track.
        assert_eq!(step((0, 0), &b, 0.0), Some(false));
        assert_eq!(step((1, 0), &b, 0.0), Some(false), "repeat-one: a new play");
        // A session resumed past the half: the last one counted it.
        assert_eq!(step((1, 1), &a, 180.0), Some(false));
        assert_eq!(step((1, 1), &a, 181.0), None);
    }

    /// A broken first file with one at another rate after it: the producer
    /// asks for the rate change with nothing opened, and ends.
    #[test]
    fn the_wait_for_a_track_to_open_ends_on_a_rate_change() {
        use std::sync::atomic::Ordering;
        let state = crate::state::PlayerState::new();
        assert!(super::awaiting_open(&state));
        state.rate_change_needed.store(true, Ordering::Relaxed);
        assert!(!super::awaiting_open(&state), "only the loop answers it: Keet would hang here");
    }

    /// A key that leaves the track while it opens ends its producer with
    /// nothing opened: that is no broken file.
    #[test]
    fn a_track_left_while_it_opens_is_not_taken_for_a_broken_one() {
        use std::sync::atomic::Ordering;
        let unopened = |key: fn(&crate::state::PlayerState)| {
            let state = crate::state::PlayerState::new();
            key(&state);
            state.producer_done.store(true, Ordering::Relaxed);
            super::unopened_for_the_loop(&state)
        };
        assert!(!unopened(|_| {}), "a file that will not open: the next one");
        assert!(unopened(|s| s.prev()), "`↓` went on to the next track");
        assert!(unopened(|s| s.jump_to(5)), "a jump started the next track first");
        assert!(unopened(|s| s.quit()), "Keet ended without saving the session");
        // Open: the loop takes the key once the track has started.
        let state = crate::state::PlayerState::new();
        state.track_info_ready.store(true, Ordering::Relaxed);
        state.prev();
        assert!(!super::unopened_for_the_loop(&state));
    }

    /// The last seconds before a rate change: the producer has ended, so main
    /// takes every key that leaves the track.
    #[test]
    fn the_wait_before_a_rate_change_ends_on_any_key_that_leaves_the_track() {
        use std::sync::atomic::Ordering;
        let (mut producer, _consumer) = rtrb::RingBuffer::<f32>::new(64);
        assert!(producer.push_entire_slice(&[0.25; 12]).is_ok());
        let pressed = |key: fn(&crate::state::PlayerState)| {
            let state = crate::state::PlayerState::new();
            state.rate_change_after_end.store(true, Ordering::Relaxed);
            key(&state);
            super::playing_out(&state, Some(&producer))
        };
        assert!(pressed(|_| {}), "the track plays to its end");
        assert!(!pressed(|s| s.next()));
        assert!(!pressed(|s| s.prev()), "`↓` was forgotten: the next track came anyway");
        assert!(!pressed(|s| s.jump_to(5)), "a jump waited for the track's end and the switch");
        assert!(!pressed(|s| s.quit()));
        assert!(!pressed(|s| s.seek(-10)), "`←` did nothing: the track played on to its end");
    }

    /// `↑` while paused, the next track at another rate: the track is left at
    /// once. Only one that still plays waits for the pause to end.
    #[test]
    fn a_track_left_while_paused_is_not_waited_for() {
        use std::sync::atomic::Ordering;
        let state = crate::state::PlayerState::new();
        let (mut producer, _consumer) = rtrb::RingBuffer::<f32>::new(64);
        state.set_paused(true);
        // Left: the producer had the ring drained.
        state.rate_change_after_end.store(false, Ordering::Relaxed);
        assert!(!super::playing_out(&state, Some(&producer)), "nothing happened until the pause ended");
        // Paused in its last seconds.
        state.rate_change_after_end.store(true, Ordering::Relaxed);
        assert!(producer.push_entire_slice(&[0.25; 12]).is_ok());
        assert!(super::playing_out(&state, Some(&producer)), "its end is heard after the pause");
    }

    #[test]
    fn the_wait_for_first_audio_ends_once_the_next_track_plays() {
        use std::sync::atomic::Ordering;
        let state = crate::state::PlayerState::new();
        let before = state.track_transition_count.load(Ordering::Acquire);
        let threshold = 44_100 * 2; // 1 s
        state.buffer_level.store(threshold * 7 / 10, Ordering::Relaxed);
        assert!(super::awaiting_first_audio(&state, threshold, before));
        // Half-second tracks: the producer lets the ring run down to 0.5 s
        // before each, so a second is never queued however long this waits.
        state.track_transition_count.fetch_add(1, Ordering::Release);
        assert!(!super::awaiting_first_audio(&state, threshold, before), "the first track is over: the loop has to show the next");
    }

    #[test]
    fn a_short_track_the_output_has_not_reached_is_not_played_out() {
        use std::sync::atomic::Ordering;
        let state = std::sync::Arc::new(crate::state::PlayerState::new());
        let (mut producer, consumer) = rtrb::RingBuffer::<f32>::new(64);
        let (viz, _viz) = rtrb::RingBuffer::<f32>::new(64);
        let mut output = crate::audio::OutputRenderer::new(consumer, viz, std::sync::Arc::clone(&state), 2);
        let done = |p: &rtrb::Producer<f32>| super::played_out(Some(p), state.buffer_level.load(Ordering::Relaxed));
        // A whole track queued before the output's first pass (an ASIO driver
        // relocking its clock): `buffer_level` still holds `start_track`'s 0.
        assert!(producer.push_entire_slice(&[0.25; 12]).is_ok());
        assert!(!done(&producer), "none of it has been heard");
        let mut out = [0.0; 8];
        output.render_f32(&mut out);
        assert!(!done(&producer), "a part is left");
        output.render_f32(&mut out);
        assert!(!done(&producer), "the last part was only now handed to the device");
        output.render_f32(&mut out);
        assert!(done(&producer));
    }

    #[test]
    fn scrobble_is_due_at_half_or_four_minutes() {
        assert!(!scrobble_due(29.9, Some(60.0)));
        assert!(scrobble_due(30.0, Some(60.0)));
        assert!(scrobble_due(240.0, Some(900.0)));
        assert!(!scrobble_due(239.0, Some(900.0)));
        assert!(scrobble_due(240.0, None));
    }

    #[test]
    fn a_song_under_thirty_seconds_never_counts_as_a_play() {
        assert!(!scrobble_due(0.25, Some(0.5)), "half of a half-second track");
        assert!(!scrobble_due(29.0, Some(29.9)));
        assert!(scrobble_due(15.0, Some(30.0)), "thirty seconds is long enough");
    }
    use std::time::{Duration, Instant};

    #[test]
    fn a_slow_server_buffers_and_resumes() {
        let t = Instant::now();
        let mut b = Buffering::default();
        assert!(!b.update(2.0, true, false, t), "enough buffered: plays on while the reader waits");
        assert!(b.update(0.4, true, false, t), "low, and the reader waits on the server");
        assert!(b.update(1.5, true, false, t + Duration::from_secs(1)), "still filling");
        assert!(!b.update(3.0, true, false, t + Duration::from_secs(2)), "3 s buffered: plays");
        // Half-second songs: the producer stops at ~1 s until it plays down.
        assert!(b.update(0.0, true, false, t + Duration::from_secs(3)));
        assert!(!b.update(1.0, false, true, t + Duration::from_secs(3)), "no more fits: plays");
    }

    #[test]
    fn the_last_track_ending_is_not_buffering() {
        let t = Instant::now();
        let mut b = Buffering::default();
        assert!(!b.update(0.0, false, false, t), "an empty ring with nothing to fetch is the end");
        // Buffering, then the track's input is all in: it plays out what it has.
        assert!(b.update(0.2, true, false, t));
        assert!(b.update(0.2, false, false, t + Duration::from_millis(100)), "a brief gap in the waiting");
        assert!(!b.update(0.2, false, false, t + Duration::from_millis(700)), "not waiting for 0.5 s: done");
    }

    #[test]
    fn buffering_is_not_said_while_the_user_has_paused() {
        assert_eq!(super::buffering_note(true, false), Some("buffering…"));
        assert_eq!(super::buffering_note(true, true), None, "paused is what the screen says");
        assert_eq!(super::buffering_note(false, false), None);
    }

    #[test]
    fn a_user_pause_outlasts_buffering() {
        let st = crate::state::PlayerState::new();
        st.paused.store(true, std::sync::atomic::Ordering::Relaxed);
        st.buffering.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(st.output_held());
        st.buffering.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(st.is_paused() && st.output_held(), "the pause is the user's");
        // An unpause while buffering leaves the output held.
        st.paused.store(false, std::sync::atomic::Ordering::Relaxed);
        st.buffering.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(st.output_held());
    }

    #[test]
    fn a_lost_server_is_tried_again_backing_off_and_counts_afresh_after_playing() {
        use std::time::{Duration, Instant};
        let pick = |i| crate::state::Pick { index: i, track: crate::track::Track::Local("/a.flac".into()), gen: 0 };
        let t0 = Instant::now();
        let mut hold = super::ServerHold::default();
        let mut waits = Vec::new();
        // A host that is off answers nothing: each try takes 5 s to fail, and
        // was taken for 5 s of playing.
        for now in (0..5).map(|i| t0 + Duration::from_secs(i * (9 + 5))) {
            waits.push(hold.lose(pick(1), 3.5, now).as_secs());
            assert!(hold.holding());
            // Not before the wait, nor while the ring still plays.
            assert!(hold.take_due(now, true).is_none());
            assert!(hold.take_due(now + Duration::from_secs(9), false).is_none());
            let (p, at) = hold.take_due(now + Duration::from_secs(9), true).expect("due");
            assert_eq!((p.index, at), (1, 3.5));
            assert!(!hold.holding());
        }
        assert_eq!(waits, [1, 2, 4, 8, 8]);
        // Lost again 5 s further into the song: the count starts again.
        let later = t0 + Duration::from_secs(90);
        assert_eq!(hold.lose(pick(1), 8.5, later), Duration::from_secs(1));
        // A skip or a jump lets go of it.
        hold.clear();
        assert!(!hold.holding() && hold.take_due(later + Duration::from_secs(9), true).is_none());
    }

    /// Left after three losses, the counts stayed: at the next dropout, minutes
    /// later, a server that answered got the good song skipped.
    #[test]
    fn letting_go_of_a_held_song_forgets_its_losses() {
        let pick = crate::state::Pick { index: 1, track: crate::track::Track::Local("/a.flac".into()), gen: 0 };
        let t0 = Instant::now();
        let mut hold = super::ServerHold::default();
        for i in 0..3 {
            hold.lose(pick.clone(), 10.0, t0 + Duration::from_secs(i * 20));
            if i < 2 {
                hold.take_due(t0 + Duration::from_secs(i * 20 + 9), true).expect("due");
            }
        }
        assert!(hold.should_check());
        hold.check = Some(std::sync::mpsc::channel().1); // the server is being asked
        hold.clear(); // `←`, or Enter on the same song
        assert!(hold.check.is_none(), "its answer was about the song held then");
        let wait = hold.lose(pick, 610.0, t0 + Duration::from_secs(660));
        assert_eq!((wait, hold.should_check()), (Duration::from_secs(1), false));
    }

    #[test]
    fn a_track_lost_three_times_in_a_row_asks_whether_the_server_is_up() {
        use std::time::Instant;
        let song = |id: &str| crate::state::Pick {
            index: 0,
            track: crate::track::Track::Remote(crate::track::RemoteTrack { server: crate::track::ServerId(0), id: id.into(), suffix: "flac".into() }),
            gen: 0,
        };
        let t0 = Instant::now();
        let mut hold = super::ServerHold::default();
        hold.lose(song("1"), 0.0, t0);
        assert!(!hold.should_check());
        hold.lose(song("1"), 0.0, t0);
        assert!(!hold.should_check());
        hold.lose(song("1"), 0.0, t0);
        assert!(hold.should_check(), "the third loss of one track");
        // Another track starts the count again.
        hold.lose(song("2"), 0.0, t0);
        assert!(!hold.should_check());
        // So does a track that played on for a while.
        hold.lose(song("2"), 0.0, t0);
        hold.lose(song("2"), 0.0, t0);
        assert!(hold.should_check());
        // The first answer may be a server just back: one more try, then the
        // track is at fault.
        assert!(!hold.server_answered());
        hold.lose(song("2"), 4.0, t0);
        assert!(hold.server_answered());
        hold.lose(song("2"), 9.0, t0);
        assert!(!hold.should_check(), "it played 5 s on");
    }

    #[test]
    fn a_track_the_server_never_sends_is_found_out_however_long_each_try_takes() {
        use std::time::{Duration, Instant};
        let pick = crate::state::Pick { index: 0, track: crate::track::Track::Local("/a.flac".into()), gen: 0 };
        let mut hold = super::ServerHold::default();
        let mut now = Instant::now();
        for _ in 0..3 {
            now += hold.lose(pick.clone(), 0.0, now);
            assert!(hold.holding());
            if hold.should_check() {
                return;
            }
            hold.take_due(now, true);
            now += Duration::from_secs(15); // the answer's timeout
        }
        panic!("the server is never asked");
    }

    #[test]
    fn a_default_the_header_already_names_is_not_announced_again() {
        // Recovery followed the new default and relabelled the header
        // ("output moved to …"); the once-a-second look at the default said
        // it again ("output now on …"), comparing with a copy of the name
        // recovery never updated.
        let scarlett = "Speakers (2- Focusrite USB Audio)";
        assert!(!super::default_renamed(scarlett, scarlett));
        assert!(super::default_renamed(scarlett, "Headphones (2- Arctis Nova 7)"));
        // The header holds the name cleaned for display.
        let raw = "Odd\u{1b}Name";
        assert!(!super::default_renamed(&crate::ansi::sanitize_display(raw), raw));
    }

    #[test]
    fn a_recreated_endpoint_is_not_announced_as_a_move() {
        // Focusrite's driver re-creates the endpoint on every clock change: same name, new id.
        let scarlett = "Speakers (2- Focusrite USB Audio)";
        assert!(!super::says_output_moved(true, false, scarlett, scarlett));
        assert!(super::says_output_moved(true, false, scarlett, "SteelSeries Sonar - Media"));
        assert!(!super::says_output_moved(true, true, scarlett, "SteelSeries Sonar - Media"), "coming back is said on its own");
        assert!(!super::says_output_moved(false, false, scarlett, "SteelSeries Sonar - Media"));
    }

    #[test]
    fn the_frame_painted_during_a_recovery_open_describes_the_stream_being_opened() {
        use crate::signal::{verdict, PathInputs, Verdict};
        // Back on the Scarlett: exclusive again, a 192 kHz track, the shared
        // stream it played through meanwhile at 96 kHz.
        let st = PlayerState::new();
        st.exclusive.store(true, Ordering::Relaxed);
        st.sample_rate.store(192_000, Ordering::Relaxed);
        st.bits_per_sample.store(24, Ordering::Relaxed);
        st.channels.store(2, Ordering::Relaxed);
        st.output_rate.store(96_000, Ordering::Relaxed);
        st.output_bits.store(16, Ordering::Relaxed);
        describe_reopen(&st, 192_000);
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 192_000);
        assert_eq!(st.output_bits.load(Ordering::Relaxed), 0, "not known until it opens");
        assert_eq!(verdict(&PathInputs::from_state(&st, "None", "Off")), Verdict::BitPerfect);
    }

    #[test]
    fn a_recovery_open_is_shown_at_the_rate_it_opens_before_it_opens() {
        // The Scarlett coming back at the clock it kept (192 kHz): no switch
        // note, and the shared stream's header ("Sonar · shared · 96 kHz",
        // "resampled") stayed up through its 0.35 s open.
        let st = PlayerState::new();
        st.exclusive.store(true, Ordering::Relaxed);
        st.sample_rate.store(192_000, Ordering::Relaxed);
        st.output_rate.store(96_000, Ordering::Relaxed);
        st.output_bits.store(16, Ordering::Relaxed);
        assert!(announce_open(&st, 192_000, true, false), "a frame before the open");
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 192_000);
        assert_eq!(st.output_bits.load(Ordering::Relaxed), 0, "not known until it opens");
    }

    #[test]
    fn a_new_track_waiting_for_its_output_is_shown_at_the_rate_it_opens() {
        // The repeat-all wrap: track 01 (44.1 kHz) after 06 (88.2 kHz), the
        // ASIO clock changing. The header shows 01, so the stream it waits for.
        let st = PlayerState::new();
        st.exclusive.store(true, Ordering::Relaxed);
        st.output_rate.store(88_200, Ordering::Relaxed);
        st.output_bits.store(32, Ordering::Relaxed);
        st.forget_track_format();
        assert!(announce_open(&st, 44_100, false, true));
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 44_100);
    }

    #[test]
    fn a_natural_rate_change_shows_the_track_that_played_until_it_opens() {
        // The ring has played out and the header still shows that track: the
        // stream it played through stays with it while the switch note shows.
        let st = PlayerState::new();
        st.exclusive.store(true, Ordering::Relaxed);
        st.sample_rate.store(88_200, Ordering::Relaxed);
        st.output_rate.store(88_200, Ordering::Relaxed);
        st.output_bits.store(32, Ordering::Relaxed);
        assert!(announce_open(&st, 44_100, false, true), "the switch note is painted");
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 88_200);
        assert_eq!(st.output_bits.load(Ordering::Relaxed), 32);
        // A quick open (no clock change) paints nothing: the next frame shows it.
        assert!(!announce_open(&st, 44_100, false, false));
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 88_200);
    }

    #[test]
    fn the_clock_keeps_its_time_through_a_recovery_open() {
        // 26 s into the track on the shared stream at 96 kHz; back on the
        // DAC, recovery opens 192 kHz. The clock
        // is samples over the output rate: the count must follow the rate,
        // or the switching frame read 00:13.
        let st = PlayerState::new();
        st.output_rate.store(96_000, Ordering::Relaxed);
        st.samples_played.store(26_500 * 96, Ordering::Relaxed);
        let before = st.time_secs();
        describe_reopen(&st, 192_000);
        assert!((st.time_secs() - before).abs() < 1e-3, "{} s, was {before} s", st.time_secs());
        // The same rate changes nothing, and no known rate is no ratio.
        describe_reopen(&st, 192_000);
        assert!((st.time_secs() - before).abs() < 1e-3);
        let unknown = PlayerState::new();
        unknown.output_rate.store(0, Ordering::Relaxed);
        unknown.samples_played.store(1_000, Ordering::Relaxed);
        describe_reopen(&unknown, 48_000);
        assert_eq!(unknown.samples_played.load(Ordering::Relaxed), 1_000);
        assert_eq!(unknown.output_rate.load(Ordering::Relaxed), 48_000);
        // Tracks queued against the old count are the old producer's.
        let path = std::path::PathBuf::from("/t/1.flac");
        let details = crate::state::TrackDetails { sample_rate: 96_000, total_samples: 1, dsd_rate: 0, channels: 2, bits_per_sample: 16, rg_gain_db: 0.0 };
        st.queue_track_start(crate::state::Pick { index: 1, track: path.into(), gen: 0 }, details, true, 4_800, 0);
        describe_reopen(&st, 96_000);
        assert!(st.pending_track().is_none(), "nothing queued survives the rescale");
    }

    #[test]
    fn a_failed_recovery_open_leaves_the_clock_at_the_rate_still_in_use() {
        // A shared stream at 48k is lost; recovery shows the new default's
        // 44.1k before opening it, and the open fails. The next producer runs
        // at 48k (the rate the player still holds) and resumes from the clock:
        // read at 44.1k it said 28.3 s for 26 s, and every failed retry moved
        // the track further on.
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.output_bits.store(24, Ordering::Relaxed);
        st.samples_played.store(26 * 48_000, Ordering::Relaxed);
        let shown = Shown::of(&st);
        assert!(announce_open(&st, 44_100, true, false));
        shown.restore(&st);
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 48_000);
        assert_eq!(st.output_bits.load(Ordering::Relaxed), 24);
        assert!((st.time_secs() - 26.0).abs() < 1e-3, "{} s", st.time_secs());
    }

    #[test]
    fn a_jump_waits_for_the_drain() {
        let state = Arc::new(PlayerState::new());
        state.skip_prev.store(true, Ordering::Relaxed);
        // The audio callback, acknowledging a drain request 30 ms later.
        let cb = {
            let state = Arc::clone(&state);
            thread::spawn(move || {
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(300) {
                    if t.elapsed() > Duration::from_millis(30) && state.take_drain_request(|| ()) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            })
        };
        assert_eq!(take_jump_and_drain(&state, 5, true), Some(4), "a skip back goes one track back");
        assert!(!state.reset_consumer_counter.load(Ordering::Acquire), "returned before the callback drained");
        cb.join().unwrap();
        state.jump_to_track.store(9, Ordering::Relaxed);
        assert_eq!(take_jump_and_drain(&state, 5, false), Some(9));
        assert_eq!(take_jump_and_drain(&state, 5, false), None);
    }

    use super::*;

    #[test]
    fn a_missing_exclusive_device_is_looked_for_on_a_steady_pace() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut since = None;
        assert_eq!(home_check(&mut since, false, false, t0), Home::LookAt(t0 + HOME_LOOK), "first miss: look again soon");
        // The same pace each time: the retry backoff (1, 2, 4 s) made the
        // first look past the grace come 6.1 s after the device went.
        assert_eq!(home_check(&mut since, false, false, t0 + ms(500)), Home::LookAt(t0 + ms(1000)));
        assert_eq!(
            home_check(&mut since, false, false, t0 + ms(2200)),
            Home::LookAt(t0 + HOME_GRACE),
            "the last look is when the grace ends"
        );
        assert_eq!(home_check(&mut since, false, false, t0 + HOME_GRACE), Home::Leave, "still gone: leave it");
        assert_eq!(home_check(&mut since, false, false, t0 + HOME_GRACE + ms(100)), Home::Leave, "until it is left");
    }

    #[test]
    fn a_device_kept_for_its_asio_driver_is_on_the_grace_clock() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut since = None;
        // Its endpoint is missing but its ASIO driver is in use: the driver
        // is tried (a Focusrite re-creates its endpoint on a clock change)…
        assert_eq!(home_check(&mut since, false, true, t0), Home::Open);
        // …and when it will not load (the device is unplugged), the time
        // that took counts against the grace.
        assert_eq!(home_check(&mut since, false, false, t0 + ms(1200)), Home::LookAt(t0 + ms(1700)));
        assert_eq!(home_check(&mut since, false, false, t0 + HOME_GRACE), Home::Leave);
    }

    #[test]
    fn a_device_found_again_starts_the_next_loss_afresh() {
        let t0 = Instant::now();
        let mut since = None;
        assert_eq!(home_check(&mut since, false, false, t0), Home::LookAt(t0 + HOME_LOOK));
        assert_eq!(home_check(&mut since, true, false, t0 + Duration::from_secs(1)), Home::Open, "back: open it");
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(home_check(&mut since, false, false, t1), Home::LookAt(t1 + HOME_LOOK), "a new loss, a new grace");
    }

    #[test]
    fn a_lost_driver_is_tried_again_only_within_the_grace_whatever_windows_lists() {
        // The Scarlett unplugged: its driver would not reload at t0 while its
        // endpoint stayed listed for up to 0.9 s more. Seen as "device here",
        // the next look restarted the grace and tried WASAPI exclusive on it
        // (a raw 0x88890004 on screen).
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut since = Some(t0);
        assert_eq!(home_look(&mut since, true, false, true, t0 + ms(500)), Home::Open, "listed: try the driver again");
        assert_eq!(since, Some(t0), "the grace is not restarted");
        assert_eq!(home_look(&mut since, false, false, true, t0 + ms(1000)), Home::LookAt(t0 + ms(1500)), "gone from the list too");
        assert_eq!(home_look(&mut since, true, false, true, t0 + HOME_GRACE), Home::Leave, "still listed after the grace: leave it");
        // Without a lost driver, a listed endpoint is the device, found.
        let mut since = Some(t0);
        assert_eq!(home_look(&mut since, true, false, false, t0 + ms(500)), Home::Open);
        assert_eq!(since, None);
    }

    #[test]
    fn a_driver_that_will_not_load_again_has_lost_its_device() {
        // The Scarlett's driver asked for a reset 0.3–0.9 s before Windows
        // removed its endpoint: still listed, the device was already gone.
        assert!(driver_lost(true, false));
        assert!(!driver_lost(true, true), "reloaded: the device is there");
        assert!(!driver_lost(false, false), "no ASIO: nothing to lose");
    }

    #[test]
    fn an_invalidated_stream_plays_on_while_its_device_is_the_default() {
        let sonar = Some("wasapi:{sonar}");
        let arctis = Some("wasapi:{arctis}");
        assert_eq!(on_invalidated(sonar, sonar, None), Invalidated::PlayOn);
        assert_eq!(on_invalidated(sonar, arctis, None), Invalidated::Follow, "the default moved: follow it");
        assert_eq!(on_invalidated(sonar, None, None), Invalidated::Follow, "no default: recovery waits for one");
        assert_eq!(on_invalidated(None, sonar, None), Invalidated::Follow, "unknown: rebuild, as before");
        // Exclusive mode's device is back and the default again: exclusive
        // mode takes it in a moment, so shared mode does not move there first.
        let ka17 = Some("wasapi:{ka17}");
        assert_eq!(on_invalidated(sonar, ka17, ka17), Invalidated::PlayOn, "two switches for one return");
        assert_eq!(on_invalidated(sonar, arctis, ka17), Invalidated::Follow, "another default while it is away");
        assert_eq!(on_invalidated(sonar, None, ka17), Invalidated::Follow);
    }

    #[test]
    fn a_stream_kept_after_an_invalidation_is_rebuilt_only_if_it_stops() {
        let t0 = Instant::now();
        let mut watch = Liveness::default();
        assert!(!watch.stalled(5, t0 + STALL_AFTER * 2), "not armed: says nothing");
        watch.arm(5, t0);
        assert!(!watch.stalled(5, t0 + STALL_AFTER / 2), "too soon to tell");
        assert!(!watch.stalled(6, t0 + STALL_AFTER), "the callback ran: alive");
        assert!(!watch.stalled(6, t0 + STALL_AFTER * 3), "and no longer watched");
        watch.arm(6, t0);
        assert!(watch.stalled(6, t0 + STALL_AFTER), "no callback for STALL_AFTER: stopped");
        assert!(!watch.stalled(6, t0 + STALL_AFTER * 2), "said once");
    }

    #[test]
    fn the_kitty_spectrogram_goes_in_the_frame_that_stops_drawing_it() {
        let mut shown = false;
        crate::tui::place_image(crate::tui::ImageSlot::Viz, ratatui::layout::Rect::new(0, 0, 10, 5), None);
        assert!(!kitty_viz_gone(&mut shown, true));
        crate::tui::emit_images();
        // This frame drew a docked panel in its slot: it goes now.
        assert!(kitty_viz_gone(&mut shown, true), "deleted in the frame that dropped it");
        assert!(!kitty_viz_gone(&mut shown, true), "once");
        // Not Kitty: nothing to delete by id.
        crate::tui::place_image(crate::tui::ImageSlot::Viz, ratatui::layout::Rect::new(0, 0, 10, 5), None);
        let mut shown = false;
        assert!(!kitty_viz_gone(&mut shown, false));
        crate::tui::emit_images();
        assert!(!kitty_viz_gone(&mut shown, false));
    }

    #[test]
    fn a_media_key_pumped_by_any_loop_asks_for_a_frame() {
        let st = PlayerState::new();
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.dirty = false;
        pump_media_keys(&st, &mut ui);
        assert!(!ui.dirty, "nothing changed");
        st.note_remote_change();
        pump_media_keys(&st, &mut ui);
        assert!(ui.dirty, "a media key's change is drawn at once");
    }

    #[test]
    fn a_library_hifi_docked_by_itself_is_not_saved_as_docked() {
        let st = PlayerState::new();
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.docked = vec![ViewMode::Lyrics, ViewMode::Playlist];
        ui.library_auto_docked = true;
        let values = default_values(&st, &ui, None, "Medium");
        let docked = values.iter().find(|(k, _)| *k == "docked").map(|(_, v)| v.clone());
        assert_eq!(docked, Some(serde_json::json!(["lyrics"])));
    }

    #[test]
    fn the_saved_defaults_read_back_as_the_same_settings() {
        let st = PlayerState::new();
        st.viz_mode.store(VizMode::Galaxy as u8, Ordering::Relaxed);
        st.toggle_viz_style();
        st.cycle_vu_kind();
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.docked = vec![ViewMode::Lyrics, ViewMode::Playlist, ViewMode::Tab];
        let values = default_values(&st, &ui, None, "Medium");
        assert!(!values.iter().any(|(k, _)| k.contains("asio") || k.contains("dop")), "device lists are never saved");
        let text = serde_json::Value::Object(values.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
        let c = crate::config::parse_for_tests(&text.to_string());
        assert!(c.problems.is_empty(), "{:?}", c.problems);
        assert_eq!(c.viz.as_deref().and_then(VizMode::from_str), Some(VizMode::Galaxy));
        assert_eq!(c.viz_style.as_deref().and_then(state::VizStyle::from_str), Some(st.viz_style()));
        assert_eq!(c.vu_meter.as_deref().and_then(state::VuKind::from_str), Some(st.vu_kind()));
        assert_eq!(c.theme.as_deref().and_then(theme::ThemeKind::from_str), Some(st.theme_kind()));
        assert_eq!(c.rg_mode.as_deref().and_then(state::RgMode::from_str), Some(st.rg_mode()));
        assert_eq!(c.docked, Some(vec!["lyrics".to_string(), "playlist".to_string(), "tab".to_string()]));
        assert_eq!(c.crossfeed.as_deref(), Some("Medium"));
        assert_eq!(c.eq, None, "a Custom EQ is not saved");
        // Mouse reporting, which `m` turns off (to select text): saved too,
        // or the next launch turned it back on.
        st.mouse.store(false, Ordering::Relaxed);
        let values = default_values(&st, &ui, None, "Medium");
        let text = serde_json::Value::Object(values.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
        assert_eq!(crate::config::parse_for_tests(&text.to_string()).mouse, Some(false));
    }

    #[test]
    fn the_loop_wakes_when_the_next_track_starts() {
        // A track's title is shown when its first frame plays: the loop wakes
        // then, not up to a tick later.
        let now = Instant::now();
        assert_eq!(loop_wait(Duration::from_millis(250), None, Some(Duration::from_millis(15)), now), Duration::from_millis(15));
        assert_eq!(loop_wait(Duration::from_millis(5), None, Some(Duration::from_millis(15)), now), Duration::from_millis(5), "the frame comes first");
    }

    #[test]
    fn the_loop_wakes_when_quit_runs_out() {
        // "Quit?" stayed up to 250 ms past its 2 s on a still screen: the
        // loop now wakes when it runs out.
        let now = Instant::now();
        let soon = now + Duration::from_millis(30);
        assert_eq!(loop_wait(Duration::from_millis(250), Some(soon), None, now), Duration::from_millis(30));
        assert_eq!(loop_wait(Duration::from_millis(20), Some(soon), None, now), Duration::from_millis(20), "the frame comes first");
        assert_eq!(loop_wait(Duration::from_millis(250), None, None, now), TICK, "never past a tick");
        assert_eq!(loop_wait(Duration::from_millis(250), Some(now - Duration::from_millis(5)), None, now), Duration::ZERO, "already out");
    }

    #[test]
    fn a_still_screen_draws_slowly_and_a_moving_one_at_the_viz_rate() {
        let st = PlayerState::new();
        st.viz_mode.store(VizMode::SpectrumVertical as u8, Ordering::Relaxed);
        assert_eq!(frame_interval(&st, true, true, false), st.viz_frame());
        // Paused long enough to have settled, or another view: still.
        assert_eq!(frame_interval(&st, true, false, false), IDLE_FRAME);
        assert_eq!(frame_interval(&st, false, true, false), IDLE_FRAME);
        assert_eq!(frame_interval(&st, false, true, false), IDLE_FRAME);
        // No visualization: still.
        st.viz_mode.store(VizMode::None as u8, Ordering::Relaxed);
        assert_eq!(frame_interval(&st, true, true, false), IDLE_FRAME);
        // Paused, the galaxy keeps turning, at 10 fps at most (at the full
        // rate it took a fifth of a core at 200x60); the plate settles and
        // stands still like the rest.
        st.viz_mode.store(VizMode::Galaxy as u8, Ordering::Relaxed);
        assert_eq!(frame_interval(&st, true, false, false), PAUSED_GALAXY_FRAME);
        assert_eq!(frame_interval(&st, true, true, false), st.viz_frame(), "playing: the full rate");
        st.set_viz_fps(5);
        assert_eq!(frame_interval(&st, true, false, false), st.viz_frame(), "a rate under the cap is kept");
        st.set_viz_fps(state::DEFAULT_VIZ_FPS);
        st.viz_mode.store(VizMode::Cymatics as u8, Ordering::Relaxed);
        assert_eq!(frame_interval(&st, true, false, false), IDLE_FRAME);
        assert_eq!(frame_interval(&st, true, true, false), st.viz_frame());
        // HiFi never draws them (its slot is the VU panel): paused, still.
        st.set_theme(crate::theme::ThemeKind::HiFi);
        for mode in [VizMode::Galaxy, VizMode::Cymatics] {
            st.viz_mode.store(mode as u8, Ordering::Relaxed);
            assert_eq!(frame_interval(&st, true, false, false), IDLE_FRAME, "HiFi, {mode:?}");
            assert_eq!(frame_interval(&st, true, true, false), st.viz_frame(), "HiFi playing, {mode:?}: the VU moves");
        }
    }

    #[test]
    fn a_moving_tab_keeps_the_frame_rate() {
        let st = PlayerState::new();
        st.viz_mode.store(VizMode::None as u8, Ordering::Relaxed);
        assert_eq!(frame_interval(&st, false, true, true), st.viz_frame(), "playing: it scrolls smoothly");
        assert_eq!(frame_interval(&st, false, false, true), IDLE_FRAME, "paused: it stands still");
        assert_eq!(frame_interval(&st, false, true, false), IDLE_FRAME);
    }

    #[test]
    fn the_viz_frame_rate_follows_the_setting_within_its_range() {
        let st = PlayerState::new();
        assert_eq!(st.viz_frame(), Duration::from_micros(1_000_000 / state::DEFAULT_VIZ_FPS as u64));
        st.set_viz_fps(60);
        assert_eq!(st.viz_frame(), Duration::from_micros(16_666));
        st.set_viz_fps(500);
        assert_eq!(st.viz_frame(), Duration::from_micros(16_666), "capped at 60");
        st.set_viz_fps(0);
        assert_eq!(st.viz_frame(), Duration::from_millis(100), "at least 10");
    }

    #[test]
    fn a_named_device_is_left_only_while_it_is_gone() {
        use super::Named::*;
        assert_eq!(Playing.after_loss(true), Playing, "a format change: it is still there");
        assert_eq!(Playing.after_loss(false), Gone);
        assert_eq!(Gone.after_loss(false), Gone, "the default lost too: still looked for");
        assert_eq!(Gone.after_loss(true), Playing);
        assert_eq!(No.after_loss(false), No, "never there: nothing to go back to");
        assert_eq!(No.after_loss(true), Playing);
    }

    /// `--device KA17 --exclusive`, the KA17 being Windows' default too:
    /// unplugged and back, it was reopened every 2 s for good. (Back, it is
    /// the default again, and shared mode moved to it first, which left it
    /// marked as gone.)
    #[test]
    fn a_device_back_in_exclusive_mode_is_no_longer_looked_for() {
        use super::{looks_for_named, Named::*};
        let away = Playing.after_loss(false);
        assert!(!looks_for_named(away, false, true), "exclusive mode looks for it itself");
        assert!(!looks_for_named(away.after_return(), false, false), "back: nothing is missing");
        assert!(!looks_for_named(away, true, false), "never while exclusive mode plays");
        assert!(looks_for_named(away, false, false), "shared mode goes back to it");
        assert_eq!(No.after_return(), No, "none was named");
    }

    /// AirPods connecting while 5.1 plays on eight speakers: macOS moves the
    /// stream, and only the front pair was heard.
    #[test]
    fn a_surround_stream_moved_to_other_speakers_is_reopened() {
        use crate::channels::{DeviceOrder::*, Pos::*, STEREO};
        let ring = [FL, FR, FC, Lfe, BL, BR];
        let was = (Wave, 8);
        assert!(super::misrouted(&ring, &was, &(Wave, 2)), "the centre and the surrounds are lost");
        assert!(super::misrouted(&ring, &was, &(Alsa, 8)), "other places");
        assert!(!super::misrouted(&ring, &was, &(Wave, 8)), "the same places");
        assert!(!super::misrouted(&STEREO, &was, &(Wave, 2)), "stereo plays on");
    }
}
