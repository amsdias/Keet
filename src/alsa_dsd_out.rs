//! Native DSD on Linux: Keet's own output on a `hw:` device in one of ALSA's
//! DSD formats (DSD_U8/U16/U32), which cpal does not open. The render thread
//! reads payload frames through the shared `OutputRenderer` (native mode: no
//! gain, DSD silence when paused, empty or drained), packs them into the
//! device's words (`dsd::native_pack`) and writes them; any error or panic
//! raises `stream_error`, so recovery works as for every other output. The
//! card is already held through `reserve.rs` (exclusive mode prepared it).

use crate::audio::{DeviceBusyError, OutputRenderer};
use crate::dsd::native_pack::{pack_native, silence_native};
use crate::dsd::{NativeDsdCap, NativeDsdFormat};
use crate::state::PlayerState;
use alsa::pcm::{Access, Format, HwParams};
use alsa::{Direction, ValueOr, PCM};
use rtrb::{Consumer, Producer};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// EBUSY: another program holds the device.
const EBUSY: i32 = 16;
/// EPIPE: the device ran out of audio (an underrun).
const EPIPE: i32 = 32;

pub struct AlsaDsdOutput {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl AlsaDsdOutput {
    /// Open `hw` in `cap`'s format and word rate, stereo, and start playing
    /// from `consumer`. Returns once the device is open (or failed to open).
    pub fn start(
        hw: &str,
        cap: NativeDsdCap,
        consumer: Consumer<f32>,
        viz_producer: Producer<f32>,
        state: Arc<PlayerState>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (tx, rx) = mpsc::channel::<Result<(), (String, bool)>>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let hw = hw.to_string();
        let handle = std::thread::Builder::new().name("keet-alsa-dsd".into()).spawn(move || {
            let mut renderer = OutputRenderer::new(consumer, viz_producer, Arc::clone(&state), 2);
            match open(&hw, cap) {
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
                Ok((pcm, period)) => {
                    let _ = tx.send(Ok(()));
                    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(&pcm, period, cap.format, &mut renderer, &stop_thread, &state.xrun_count)
                    }));
                    if !matches!(ran, Ok(Ok(()))) && !stop_thread.load(Ordering::Relaxed) {
                        state.lose_stream(crate::state::StreamLoss::RenderThread);
                    }
                }
            }
        })?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self { stop, thread: Mutex::new(Some(handle)) }),
            Ok(Err((e, busy))) => {
                let _ = handle.join();
                if busy { Err(Box::new(DeviceBusyError(e))) } else { Err(e.into()) }
            }
            Err(_) => {
                // Left to finish on its own (stuck in the driver's open);
                // it sees `stop` and lets the device go.
                stop.store(true, Ordering::Relaxed);
                Err("timed out opening the device for native DSD".into())
            }
        }
    }

    /// Stop the stream and wait for the render thread to finish.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.lock().ok().and_then(|mut t| t.take()) {
            let _ = h.join();
        }
    }
}

impl Drop for AlsaDsdOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

fn alsa_format(f: NativeDsdFormat) -> Format {
    match f {
        NativeDsdFormat::U32Be => Format::DSDU32BE,
        NativeDsdFormat::U32Le => Format::DSDU32LE,
        NativeDsdFormat::U16Be => Format::DSDU16BE,
        NativeDsdFormat::U16Le => Format::DSDU16LE,
        // ASIO's formats are never offered by ALSA's probe.
        NativeDsdFormat::U8 | NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb => Format::DSDU8,
    }
}

/// Bytes in one channel's word.
fn word_bytes(f: NativeDsdFormat) -> usize {
    match f {
        NativeDsdFormat::U32Be | NativeDsdFormat::U32Le => 4,
        NativeDsdFormat::U16Be | NativeDsdFormat::U16Le => 2,
        NativeDsdFormat::U8 | NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb => 1,
    }
}

/// Open and configure the device; returns it and its period in ALSA frames
/// (one word per channel). Err: a message, and whether the device was busy.
fn open(hw: &str, cap: NativeDsdCap) -> Result<(PCM, usize), (String, bool)> {
    let fail = |what: &str, e: alsa::Error| (format!("{what}: {e}"), e.errno() == EBUSY);
    // Asked without waiting first: a blocking open of a busy device waits for
    // it, and "busy" came out as a timeout. The writes need a blocking one.
    drop(PCM::new(hw, Direction::Playback, true).map_err(|e| fail(hw, e))?);
    let pcm = PCM::new(hw, Direction::Playback, false).map_err(|e| fail(hw, e))?;
    {
        let p = HwParams::any(&pcm).map_err(|e| fail("hw params", e))?;
        p.set_access(Access::RWInterleaved).map_err(|e| fail("access", e))?;
        p.set_format(alsa_format(cap.format)).map_err(|e| fail("DSD format", e))?;
        p.set_channels(2).map_err(|e| fail("channels", e))?;
        p.set_rate(cap.word_rate, ValueOr::Nearest).map_err(|e| fail("rate", e))?;
        // 20 ms periods in a 100 ms buffer, as near as the device allows.
        let _ = p.set_period_size_near((cap.word_rate / 50) as alsa::pcm::Frames, ValueOr::Nearest);
        let _ = p.set_buffer_size_near((cap.word_rate / 10) as alsa::pcm::Frames);
        pcm.hw_params(&p).map_err(|e| fail("hw params", e))?;
    }
    let period = pcm
        .hw_params_current()
        .and_then(|p| p.get_period_size())
        .map_err(|e| fail("period", e))?
        .max(2) as usize;
    pcm.prepare().map_err(|e| fail("prepare", e))?;
    Ok((pcm, period))
}

/// The render loop: a period of payload at a time, packed and written
/// (blocking: ALSA paces it). Allocates its buffers once, before the loop.
fn run(
    pcm: &PCM,
    period: usize,
    format: NativeDsdFormat,
    renderer: &mut OutputRenderer,
    stop: &AtomicBool,
    xruns: &AtomicU64,
) -> Result<(), alsa::Error> {
    let wb = word_bytes(format);
    // Payload frames (2 bytes per channel) per period, whole words only:
    // a U32 word holds 2 frames, a U8 word half of one.
    let frames = (period * wb / 2) & !1;
    let mut payload = vec![0.0f32; frames * 2];
    let mut bytes = vec![0u8; frames * 2 * 2];
    let frame_bytes = 2 * wb; // one ALSA frame: a word per channel
    let io = pcm.io_bytes();
    // `until_stop`: give up when asked to stop (the closing silence does not).
    let write = |data: &[u8], until_stop: bool| -> Result<(), alsa::Error> {
        let mut off = 0;
        while off < data.len() && !(until_stop && stop.load(Ordering::Relaxed)) {
            match io.writei(&data[off..]) {
                Ok(n) => off += n * frame_bytes,
                Err(e) => {
                    if e.errno() == EPIPE {
                        xruns.fetch_add(1, Ordering::Relaxed);
                    }
                    pcm.try_recover(e, true)?;
                }
            }
        }
        Ok(())
    };
    while !stop.load(Ordering::Relaxed) {
        renderer.render_f32(&mut payload);
        let n = pack_native(&payload, 2, format, &mut bytes);
        write(&bytes[..n], true)?;
    }
    // End on DSD silence, not mid-stream: a cut there can pop.
    silence_native(format, 2, frames, &mut bytes);
    let _ = write(&bytes, false);
    let _ = pcm.drain();
    Ok(())
}
