use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, AtomicU8, AtomicU32, AtomicU64, AtomicI32, AtomicI64, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;
use std::path::PathBuf;

pub const SUPPORTED_EXTENSIONS: &[&str] = &["mp3", "flac", "wav", "ogg", "aac", "m4a", "mp4", "m4b", "aiff", "aif", "dsf", "dff"];
pub const VIZ_BUFFER_SIZE: usize = 8192; // The viz tap's smallest ring

/// The viz tap's ring at an output rate: the analyser drains it once a
/// drawn frame, so it holds a quarter-second of stereo — 2.5 frames at the
/// slowest `viz_fps`. A fixed 8192 samples was under one frame at 10 fps
/// (48 kHz: 9600) or a 192 kHz stream at 30 (12 800), and the tap dropped
/// the rest every frame: everything timed by audio ran slow. Whole frames:
/// at 22.05 kHz the half is odd, and left and right swapped.
pub fn viz_capacity_for(output_rate: u32) -> usize {
    (output_rate as usize / 4 * 2).max(VIZ_BUFFER_SIZE)
}

/// The most samples a ring holds (16 MB): native DSD512 runs its ring at
/// 1.41 MHz, where 4 s was 45 MB — and on Linux, glibc kept the heap that
/// size once it had been. Still 1.5 s of DSD512, 3 s of DSD256.
pub const RING_MAX_SAMPLES: usize = 1 << 22;

/// Ring capacity in samples: ~4 s of `channels` at `rate`, at most
/// `RING_MAX_SAMPLES`, always whole frames.
pub fn ring_capacity(rate: u32, channels: usize) -> usize {
    let ch = channels.max(1);
    (rate as usize * 4 * ch).min(RING_MAX_SAMPLES / ch * ch)
}

// Visualization constants
pub const FFT_SIZE: usize = 4096;
pub const SPECTRUM_BANDS: usize = 31;

// Analysis-spectrogram scroll cadence. Columns are produced at the FFT hop rate
// (output_rate / FFT_SIZE/2), which is ~21/s at 44.1k but ~94/s at 192k — far
// faster than a terminal can smoothly re-draw a full image. To keep scrolling
// even, we aggregate several hops into one column so the column rate stays ~one
// per target frame at any sample rate, and the render loop ticks at the same
// period. Both the aggregation and the render cadence derive from this constant.
pub const SPECTRO_TARGET_FRAME_MS: f32 = 45.0; // ~22 columns/frames per second

/// Number of FFT hops aggregated into one analysis-spectrogram column at the
/// given output rate, so the column-production rate is ~constant across rates.
pub fn spectro_hops_per_col(output_rate: u64) -> usize {
    if output_rate == 0 { return 1; }
    let hop_ms = (FFT_SIZE as f32 / 2.0) * 1000.0 / output_rate as f32;
    ((SPECTRO_TARGET_FRAME_MS / hop_ms).round() as usize).max(1)
}

/// Render/column period (ms) for the analysis spectrogram at the given output
/// rate. Equals the time to produce one aggregated column, so exactly one column
/// lands per frame and the scroll advances evenly.
pub fn spectro_frame_ms(output_rate: u64) -> u64 {
    if output_rate == 0 { return SPECTRO_TARGET_FRAME_MS as u64; }
    let hop_ms = (FFT_SIZE as f32 / 2.0) * 1000.0 / output_rate as f32;
    (spectro_hops_per_col(output_rate) as f32 * hop_ms).round().max(1.0) as u64
}
// Display smoothing for spectrum bars, applied asymmetrically (fast attack / slow
// release): VIZ_ATTACK governs the rise so beats land on time, VIZ_DECAY the fall
// so it stays smooth. A symmetric low-pass here delayed the onset ~150 ms.
pub const VIZ_ATTACK: f32 = 0.3; // Rise smoothing (lower = snappier, more on-beat)
pub const VIZ_DECAY: f32 = 0.70; // Fall smoothing (higher = smoother decay)

// Spectrum bars fall proportionally so tall bars don't crawl down and look
// sluggish during loud passages: BAR_DECAY is the fraction of height kept per
// frame, GRAVITY a small linear floor so a band still settles fully to silence.
pub const BAR_DECAY: f32 = 0.85;    // Proportional fall: lower = faster decay
pub const GRAVITY: f32 = 0.012;     // Linear floor added to the proportional fall
pub const DOT_GRAVITY: f32 = 0.025; // Slower fall for the peak dots
pub const ATTACK: f32 = 0.7;       // Snappiness of the rise
pub const HOLD_TIME: u8 = 10;      // Frames for the dot to "hang"

// ANSI color codes
/// Moving visualizations draw at this many frames per second unless
/// `config.json` says otherwise, within `VIZ_FPS_RANGE`.
pub const DEFAULT_VIZ_FPS: u32 = 30;
pub const VIZ_FPS_RANGE: (u32, u32) = (10, 60);


/// Why a stream was lost: recovery's trace says which.
#[derive(Clone, Copy)]
// The render threads and ASIO raising most of them are Windows (and Linux) code.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum StreamLoss {
    /// cpal's error callback (a device unplugged, invalidated…).
    Device = 1,
    /// A render thread (WASAPI exclusive, ALSA DSD) failed or panicked.
    RenderThread,
    /// The ASIO driver asked for a reset (or a new buffer size).
    AsioReset,
    /// The ASIO driver's rate was changed under the stream.
    AsioRateChanged,
    /// The ASIO driver stopped calling.
    AsioSilent,
    /// A failed open or a missing device, retried.
    Retry,
    /// The exclusive-mode device is back.
    HomeBack,
    /// cpal: the device is not available (unplugged, or no default left).
    DeviceGone,
    /// cpal: the stream was invalidated — on Windows also every change of
    /// the default output under a default-device stream, which plays on.
    StreamInvalidated,
    /// A stream kept after an invalidation stopped calling back.
    Stalled,
}

impl StreamLoss {
    fn name(v: u8) -> &'static str {
        const NAMES: [&str; 11] = [
            "unknown", "device error", "render thread failed", "ASIO reset request",
            "ASIO rate changed", "ASIO driver silent", "retry", "exclusive device back",
            "device not available", "stream invalidated", "stream stalled",
        ];
        NAMES.get(usize::from(v)).copied().unwrap_or("unknown")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RepeatMode {
    Off = 0,
    All = 1,
    One = 2,
}

impl RepeatMode {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => RepeatMode::All,
            2 => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }

    pub fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }

}

// Visualization style
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum VizStyle {
    Bars = 0,
    Dots = 1,
}

/// What the VU visualization reads and how its scale is drawn (`u`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VuKind {
    /// RMS bar and peak dot, on full scale's dB.
    Dorrough = 0,
    /// A real VU: rectified average, no dot, 0 at -8 dBFS.
    Vu = 1,
    /// RMS bar and peak dot, 0 at -14 dBFS.
    K14 = 2,
}

impl VuKind {
    /// From a `config.json` value.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "dorrough" => Some(VuKind::Dorrough),
            "vu" => Some(VuKind::Vu),
            "k14" | "k-14" => Some(VuKind::K14),
            _ => None,
        }
    }

    /// Its `config.json` name.
    pub fn name(self) -> &'static str {
        match self {
            VuKind::Dorrough => "dorrough",
            VuKind::Vu => "vu",
            VuKind::K14 => "k14",
        }
    }

    /// As it reads on screen.
    pub fn label(self) -> &'static str {
        match self {
            VuKind::Dorrough => "Dorrough",
            VuKind::Vu => "VU",
            VuKind::K14 => "K-14",
        }
    }

    pub fn next(self) -> Self {
        match self {
            VuKind::Dorrough => VuKind::Vu,
            VuKind::Vu => VuKind::K14,
            VuKind::K14 => VuKind::Dorrough,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => VuKind::Vu,
            2 => VuKind::K14,
            _ => VuKind::Dorrough,
        }
    }
}

impl VizStyle {
    /// From a `config.json` value: `dots` or `bars`.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "dots" | "braille" => Some(VizStyle::Dots),
            "bars" | "blocks" => Some(VizStyle::Bars),
            _ => None,
        }
    }

    /// Its `config.json` name.
    pub fn name(self) -> &'static str {
        match self {
            VizStyle::Dots => "dots",
            VizStyle::Bars => "bars",
        }
    }

    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => VizStyle::Dots,
            _ => VizStyle::Bars,
        }
    }

}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum RgMode {
    Track = 0,
    Album = 1,
    Off = 2,
}

/// The loudest the volume goes, in percent.
pub const MAX_VOLUME: u32 = 150;

impl RgMode {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => RgMode::Album,
            2 => RgMode::Off,
            _ => RgMode::Track,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RgMode::Track => "Track",
            RgMode::Album => "Album",
            RgMode::Off => "Off",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "track" => Some(RgMode::Track),
            "album" => Some(RgMode::Album),
            "off" => Some(RgMode::Off),
            _ => None,
        }
    }
}

// Visualization modes
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum VizMode {
    None = 0,
    VuMeter = 1,
    SpectrumHorizontal = 2,
    SpectrumVertical = 3,
    Oscilloscope = 4,
    Lissajous = 5,
    Spectrogram = 6,
    SpectrogramAnalysis = 7,
    Polar = 8,
    Galaxy = 9,
    Cymatics = 10,
}

impl VizMode {
    /// Its `config.json` name (what `from_str` reads back).
    pub fn config_name(self) -> &'static str {
        match self {
            VizMode::None => "none",
            VizMode::VuMeter => "vu",
            VizMode::SpectrumHorizontal => "spectrum",
            VizMode::SpectrumVertical => "spectrum-vertical",
            VizMode::Oscilloscope => "oscilloscope",
            VizMode::Lissajous => "lissajous",
            VizMode::Spectrogram => "spectrogram",
            VizMode::SpectrogramAnalysis => "analysis",
            VizMode::Polar => "polar",
            VizMode::Galaxy => "galaxy",
            VizMode::Cymatics => "cymatics",
        }
    }

    pub fn next(self) -> Self {
        match self {
            VizMode::None => VizMode::VuMeter,
            VizMode::VuMeter => VizMode::SpectrumHorizontal,
            VizMode::SpectrumHorizontal => VizMode::SpectrumVertical,
            VizMode::SpectrumVertical => VizMode::Oscilloscope,
            VizMode::Oscilloscope => VizMode::Lissajous,
            VizMode::Lissajous => VizMode::Polar,
            VizMode::Polar => VizMode::Spectrogram,
            VizMode::Spectrogram => VizMode::SpectrogramAnalysis,
            VizMode::SpectrogramAnalysis => VizMode::Galaxy,
            VizMode::Galaxy => VizMode::Cymatics,
            VizMode::Cymatics => VizMode::None,
        }
    }

    /// The mode `next` came from (Shift+V, a right click on the visualization).
    pub fn prev(self) -> Self {
        let mut m = self;
        while m.next() != self {
            m = m.next();
        }
        m
    }

    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => VizMode::VuMeter,
            2 => VizMode::SpectrumHorizontal,
            3 => VizMode::SpectrumVertical,
            4 => VizMode::Oscilloscope,
            5 => VizMode::Lissajous,
            6 => VizMode::Spectrogram,
            7 => VizMode::SpectrogramAnalysis,
            8 => VizMode::Polar,
            9 => VizMode::Galaxy,
            10 => VizMode::Cymatics,
            _ => VizMode::None,
        }
    }

    /// Parse a config/default viz name. Accepts a few friendly aliases.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" | "off" => Some(VizMode::None),
            "vu" | "vumeter" | "vu-meter" => Some(VizMode::VuMeter),
            "spectrum" | "spectrum-horizontal" => Some(VizMode::SpectrumHorizontal),
            "spectrum-vertical" | "vertical" => Some(VizMode::SpectrumVertical),
            "oscilloscope" | "scope" => Some(VizMode::Oscilloscope),
            "lissajous" | "vector" => Some(VizMode::Lissajous),
            "spectrogram" => Some(VizMode::Spectrogram),
            "analysis" | "analysis-spectrogram" => Some(VizMode::SpectrogramAnalysis),
            "polar" | "polar-spectrum" => Some(VizMode::Polar),
            "galaxy" => Some(VizMode::Galaxy),
            "cymatics" | "chladni" => Some(VizMode::Cymatics),
            _ => None,
        }
    }

}

/// What an exclusive-mode sample-rate switch can actually reach on an output
/// device, captured on the main thread so the producer can predict a switch.
#[derive(Clone, Debug, Default)]
pub struct RateCaps {
    /// Supported sample-rate ranges, inclusive.
    pub ranges: Vec<(u32, u32)>,
    /// The device never switches (Bluetooth, or a platform that does not).
    pub fixed: bool,
}

impl RateCaps {
    /// The one rate the device offers, when it offers exactly one — a driver
    /// that locks its clock to its control panel's setting (Focusrite and
    /// NVIDIA HDMI under WASAPI exclusive), so every other rate is resampled.
    /// None for several rates, unknown caps and forced devices (`fixed`:
    /// Bluetooth).
    pub fn locked_rate(&self) -> Option<u32> {
        if self.fixed {
            return None;
        }
        match self.ranges.as_slice() {
            [(lo, hi)] if lo == hi => Some(*lo),
            _ => None,
        }
    }

    /// The device can run at exactly `rate` (a device that never switches,
    /// Bluetooth, offers none).
    pub fn offers(&self, rate: u32) -> bool {
        !self.fixed && self.supports(rate)
    }

    /// The rate a track at `desired` should play at on this device. Chosen from
    /// the device's rates alone — never from what played before, or the result
    /// would depend on history (keeping the current rate when the file's is not
    /// offered plays 44.1 kHz at 48 on an HDA until a 96 kHz track comes along,
    /// then at 96 for good).
    pub fn resolve(&self, desired: u32, current: u32) -> u32 {
        if self.fixed {
            return current;
        }
        self.best_rate(desired).unwrap_or(current)
    }

    fn supports(&self, rate: u32) -> bool {
        self.ranges.iter().any(|&(lo, hi)| lo <= rate && rate <= hi)
    }

    /// In order: the file's own rate; a whole-number ratio of it (x2, /2, x4,
    /// /4, x8, /8) — resampling 352.8k to 176.4k is a clean 2:1 where capping
    /// to 192k was not; the lowest offered rate above the file's; the highest
    /// offered at all.
    fn best_rate(&self, desired: u32) -> Option<u32> {
        if self.supports(desired) {
            return Some(desired);
        }
        for k in [2u32, 4, 8] {
            if let Some(up) = desired.checked_mul(k).filter(|r| self.supports(*r)) {
                return Some(up);
            }
            if desired.is_multiple_of(k) && self.supports(desired / k) {
                return Some(desired / k);
            }
        }
        let offered = self.ranges.iter().flat_map(|&(lo, hi)| [lo, hi]);
        offered.clone().filter(|&r| r > desired).min().or_else(|| offered.max())
    }
}

/// Why the producer skipped a file. Shown on the status line by file name
/// (the full path pushed the reason off the end of the line), and in full in
/// the note printed when nothing could be played.
#[derive(Clone, Debug)]
pub(crate) struct SkipError {
    pub track: crate::track::Track,
    pub reason: String,
}

impl SkipError {
    pub(crate) fn short(&self) -> String {
        format!("{}: {}", self.track.display_fallback(), self.reason)
    }

    pub(crate) fn full(&self) -> String {
        match self.track.local_path() {
            Some(p) => format!("{}: {}", p.display(), self.reason),
            None => self.short(),
        }
    }
}

/// How long after `↑` or `↓` main waits before it reopens the output for another
/// track (exclusive mode). A change of an ASIO driver's clock holds Keet for a
/// second or more (a Scarlett: 1 to 4 s): two quick presses were two of them,
/// the first for a track already left. About as long as a double press takes,
/// and counted from the press: most of it passes while the track opens.
pub(crate) const SKIP_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

/// What main does when the wait before a rate change ends
/// (`PlayerState::after_play_out`).
#[derive(Debug, PartialEq)]
pub(crate) enum AfterPlayOut {
    /// The track heard has ended: the output is reopened under its title,
    /// then the track the change is for starts.
    Switch,
    /// The track heard was left (`↑`, a seek past its end) or never sounded:
    /// the track the change is for is shown, then the output reopened for it.
    /// `again`: `↑` came once more since, for the one after it.
    Leave { again: bool },
    /// `↑`: this track, queued at the old rate, from its start.
    Play(Pick),
    /// Repeat-one: the track heard once more.
    Repeat,
    /// `←`/`→`: the track heard goes on from here, in seconds.
    Seek(f64),
}

/// A track as main named it to the producer: its position in the playlist at
/// edit generation `gen`, and its path (which survives an edit; the index may
/// not). See `decode::Lineup`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pick {
    pub index: usize,
    pub track: crate::track::Track,
    pub gen: u64,
}

/// What the screen shows of a track (`PlayerState`'s fields of the same
/// names): published when the track starts PLAYING, not when it opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TrackDetails {
    pub sample_rate: u64,
    pub dsd_rate: u32,
    pub total_samples: u64,
    pub channels: usize,
    pub bits_per_sample: usize,
    pub rg_gain_db: f32,
}

/// A track the producer has opened, waiting for its audio to be reached
/// (`PlayerState::queue_track_start`, `promote_due`).
#[derive(Clone, Debug)]
pub(crate) struct TrackStart {
    pub pick: Pick,
    pub details: TrackDetails,
    /// Main has not been told of this track (a producer's first track and a
    /// reopen of the track on screen are not news).
    pub announce: bool,
    /// The `samples_played` (the shown track's clock) at which its first frame plays.
    pub at: u64,
    /// Its own clock at that frame: a seek or resume target, else 0.
    pub clock_from: u64,
    /// `drain_epoch` when queued: a drain since discarded its audio.
    epoch: u64,
}

/// The producer's next-track question and main's answer.
enum NextSlot {
    Idle,
    Asked(Pick),
    Answered(Option<Pick>),
}

/// A source and the worker listing it.
pub type SourceListing = (crate::track::Source, std::sync::mpsc::Receiver<Result<crate::playlist::Loaded, String>>);

pub struct PlayerState {
    // Control flags
    pub(crate) paused: AtomicBool,
    pub(crate) quit: AtomicBool,
    pub(crate) skip_next: AtomicBool,
    /// When `↑` or `↓` was last pressed (`skip_settles_in`).
    skip_pressed: Mutex<Option<std::time::Instant>>,
    pub(crate) skip_prev: AtomicBool,
    pub(crate) seek_request: AtomicI64,
    pub(crate) jump_to_track: AtomicI64,
    /// Set while the producer's read waits on a server (a stream stalled).
    pub(crate) net_waiting: std::sync::Arc<AtomicBool>,
    /// Set while the producer waits for the ring to play down: it can queue
    /// no more until then (`decode::wait_for_room`).
    pub(crate) ring_fed: AtomicBool,
    /// The output waits for a slow server to fill the ring (`player::Buffering`):
    /// silence, the clock still, the ring untouched. Never the user's pause.
    pub(crate) buffering: AtomicBool,
    /// The producer stopped because the server went away: the track it was
    /// on and where in it (see `set_server_lost`).
    server_lost: Mutex<Option<(Pick, f64)>>,

    // Track info
    pub(crate) current_track: AtomicUsize,
    pub(crate) total_tracks: AtomicUsize,
    pub(crate) sample_rate: AtomicU64,      // Source file sample rate
    pub(crate) output_rate: AtomicU64,      // Output stream sample rate
    pub(crate) total_samples: AtomicU64,    // Total samples in source file
    pub(crate) samples_played: AtomicU64,   // Frames of the shown track played (at output rate)
    /// Tracks opened whose audio has not been reached (`queue_track_start`):
    /// the producer runs ~0.5 s ahead, and published at the open the title,
    /// format and clock switched that early. Never touched by the callback.
    pending_starts: Mutex<std::collections::VecDeque<TrackStart>>,
    /// The track a rate change was asked for. Its own slot: written into
    /// `producer_pick`, it stood in for the track shown while the tracks
    /// before it were still pending (a short track before it never showed).
    pub(crate) rate_change_to: Mutex<Option<Pick>>,
    /// The track before that one played to its end: not left by `↑` or a
    /// seek past its end, and not a file without audio.
    pub(crate) rate_change_after_end: AtomicBool,
    /// Counts the callback's drains (`take_drain_request`): a pending track
    /// queued before one had its audio discarded and is never shown.
    drain_epoch: AtomicU64,
    pub(crate) channels: AtomicUsize,
    pub(crate) bits_per_sample: AtomicUsize,

    // Producer status
    pub(crate) producer_done: AtomicBool,
    pub(crate) track_info_ready: AtomicBool,

    // Buffer level (updated by producer, read by UI)
    pub(crate) buffer_level: AtomicUsize,

    // Ring buffer capacity in samples — sized per output rate, so decode.rs and UI
    // can compute fill percentage / drain thresholds without a hard-coded constant.
    pub(crate) ring_capacity: AtomicUsize,

    // Signal consumer to drain the ring buffer (for seek/skip).
    // Triggers an immediate full drain in the audio callback.
    // Release on set / AcqRel on the callback's swap / Acquire on the wait:
    // the samples pushed before the request must be visible to the drain that
    // answers it, or a sliver of pre-seek audio can survive it (weakly ordered
    // CPUs — ARM, i.e. Apple Silicon — can reorder Relaxed accesses).
    pub(crate) reset_consumer_counter: AtomicBool,

    // Visualization state
    pub(crate) viz_mode: AtomicU8,
    pub(crate) peak_left: AtomicU32,
    pub(crate) peak_right: AtomicU32,
    /// The raw peaks since HiFi's meter last read them (`note_raw_peaks`,
    /// `take_raw_peaks`): its own ballistics, not the VU's smoothed ones.
    raw_peak_left: AtomicU32,
    raw_peak_right: AtomicU32,
    pub(crate) spectrum: [AtomicU32; SPECTRUM_BANDS],   // L channel (or mono for vertical)
    pub(crate) spectrum_r: [AtomicU32; SPECTRUM_BANDS], // R channel
    pub(crate) peak_dots: [AtomicU32; SPECTRUM_BANDS],

    pub(crate) vu_peak_dot_l: AtomicU32,
    pub(crate) vu_peak_dot_r: AtomicU32,

    // Volume (0-150, stored as percentage, 100 = unity gain)
    pub(crate) volume: AtomicU32,

    // EQ preset index and count
    pub(crate) eq_preset_index: AtomicUsize,
    pub(crate) eq_preset_count: AtomicUsize,
    pub(crate) eq_changed: AtomicBool,
    // Live parametric-EQ bands — the producer's source of truth. Gain/freq/Q
    // as f32-as-bits, filter type as a BandType u8. Fixed-size atomic arrays
    // keep the whole EQ lock-free (hence the hard 10-band cap). `eq_custom` =
    // the bands were edited away from the named preset.
    pub(crate) eq_gains: [AtomicU32; crate::eq::EQ_BANDS],
    pub(crate) eq_types: [AtomicU8; crate::eq::EQ_BANDS],
    pub(crate) eq_freqs: [AtomicU32; crate::eq::EQ_BANDS],
    pub(crate) eq_qs: [AtomicU32; crate::eq::EQ_BANDS],
    /// Flat pre-filter gain in dB (f32-as-bits) — the active preset's preamp,
    /// carried into Custom so editing a band doesn't jump the loudness.
    pub(crate) eq_preamp: AtomicU32,
    pub(crate) eq_custom: AtomicBool,

    // Effects preset index and count
    pub(crate) effects_preset_index: AtomicUsize,
    pub(crate) effects_preset_count: AtomicUsize,
    pub(crate) effects_changed: AtomicBool,

    // Pre/post-fader metering (false = post-fader, true = pre-fader)
    pub(crate) pre_fader: AtomicBool,
    /// A media key or the OS now-playing widget changed something (pause, a
    /// seek, a skip): the frame loop draws at once (`take_remote_change`).
    remote_change: AtomicBool,

    // Show CPU/memory stats in status line
    pub(crate) show_stats: AtomicBool,

    // Crossfade duration in seconds (0 = disabled)
    pub(crate) crossfade_secs: AtomicU32,

    // Visualization style (bars vs dots)
    pub(crate) viz_style: AtomicU8,
    /// The VU visualization's meter (`VuKind`).
    pub(crate) vu_kind: AtomicU8,
    /// Full-window viz: the header is dropped and the visualization takes every
    /// row the frame can spare. Relaxed — UI-thread state with no ordering
    /// relationship to anything else.
    pub(crate) viz_fullscreen: AtomicBool,
    /// Per-mode optional detail, toggled by Shift+L: the level-history strip on
    /// the VU meter, the frequency legend on either spectrum. One flag because
    /// it is one key — each mode decides what "more detail" means for it, and
    /// the modes with nothing useful to add ignore it.
    pub(crate) viz_extras: AtomicBool,
    /// Frames per second while a visualization moves (`config.json`
    /// `viz_fps`).
    pub(crate) viz_fps: AtomicU32,
    /// Mouse support wanted (`config.json` `mouse`, `m` toggles).
    pub(crate) mouse: AtomicBool,

    // Decode error from producer thread (None = no error)
    pub(crate) decode_error: Mutex<Option<SkipError>>,
    /// A non-fatal decode notice ("damaged audio skipped"), shown once on the
    /// status line by the UI thread.
    pub(crate) decode_notice: Mutex<Option<String>>,

    // Track transition signaling (gapless playback)
    pub(crate) track_transition_count: AtomicUsize,
    /// The track the producer last reported: the one now starting (with a
    /// transition), or the one an exclusive-mode rate switch is for.
    pub(crate) producer_pick: Mutex<Option<Pick>>,
    /// The producer's question for its next track, and main's answer (see
    /// `decode::Lineup`).
    next_slot: Mutex<NextSlot>,
    /// Files the producer found unplayable (would not open, or gave no
    /// audio), for the "next" line; and whether the track main shows as
    /// playing was one — the next report is then taken as named.
    pub(crate) unplayable: Mutex<std::collections::HashSet<crate::track::Track>>,
    pub(crate) shown_track_unplayable: AtomicBool,
    /// Some track has produced audio this session (set by the producer).
    pub(crate) produced_audio: AtomicBool,
    /// The playlist's edit generation, published by the UI thread
    /// (`ui::serve_producer`): a pick made at an older one may be stale.
    pub(crate) playlist_gen: AtomicU64,

    // ReplayGain mode
    pub(crate) rg_mode: AtomicU8,
    /// The ReplayGain the producer applies to the current track, in dB as f32
    /// bits (0 = none: mode off, or no tags). For the bit-perfect verdict.
    pub(crate) rg_gain_db: AtomicU32,

    // Clipping indicator
    pub(crate) clipping: AtomicBool,

    // Crossfeed preset index and count
    pub(crate) crossfeed_preset_index: AtomicUsize,
    pub(crate) crossfeed_preset_count: AtomicUsize,
    pub(crate) crossfeed_changed: AtomicBool,

    // Stereo balance (-100 to +100, 0 = center)
    pub(crate) balance: AtomicI32,

    // Exclusive mode
    pub(crate) exclusive: AtomicBool,
    /// What an exclusive-mode rate switch can reach on the current device.
    /// Set by main (which owns the device); read by the producer at a track
    /// boundary to decide whether a stream rebuild would change anything.
    pub(crate) exclusive_caps: Mutex<Option<RateCaps>>,
    /// The device in use takes DSD over DoP (`--dop`, or `dop_devices`
    /// names it): set by main for every device it opens.
    pub dop_device: AtomicBool,
    /// Exclusive mode plays through the device's ASIO driver (Windows:
    /// `asio_out`), whose probe set the exclusive caps and native DSD.
    pub asio_device: AtomicBool,
    /// The playing track's DSD rate (0 = a PCM track), set by the producer
    /// with the rest of the track info.
    pub dsd_rate: AtomicU32,
    /// How many channels the ring carries (2, or a discrete multichannel
    /// track's count), set before every open like the mode.
    pub ring_channels: AtomicUsize,
    /// The ring's speaker layout (`ring_channels` long): two files of one
    /// width can still route differently (5.1 with side or back surrounds).
    ring_layout: Mutex<Vec<crate::channels::Pos>>,
    /// The layout the next track needs (with `next_track_rate`).
    pub next_track_layout: Mutex<Vec<crate::channels::Pos>>,
    /// The output device's channel count and order (set at every open).
    pub device_channels: AtomicUsize,
    pub device_order: Mutex<crate::channels::DeviceOrder>,
    /// The channel counts above two a card's own ALSA device takes (Linux;
    /// empty elsewhere, and for a sound-server route, which takes any).
    pub device_widths: Mutex<Vec<usize>>,
    /// `config.json` `downmix`: always stereo.
    pub downmix: AtomicBool,
    /// Native DSD formats the exclusive device offers (Linux, part 3).
    pub native_dsd: Mutex<Vec<crate::dsd::NativeDsdCap>>,
    /// How the open stream plays (PCM, DoP, native DSD): set right before
    /// every open, read by the producer and the output.
    stream_mode: Mutex<crate::dsd::PlayMode>,
    /// The mode the next track needs (with `next_track_rate`).
    pub next_track_mode: Mutex<crate::dsd::PlayMode>,
    /// The track the producer is opening/decoding right now. Unlike
    /// producer_pick (updated once a track's audio is about to play), this is
    /// current the moment decoding starts — what a crash report needs.
    pub(crate) producer_decoding: Mutex<Option<Pick>>,
    /// Buffer underruns/overruns the output stream reported (cpal ErrorKind::Xrun),
    /// cumulative for the session. Shown in the stats so real dropouts are
    /// visible; they are glitches, never a reason to rebuild the stream.
    pub(crate) xrun_count: AtomicU64,
    /// The OS rerouted a default-device stream to a new output (cpal
    /// ErrorKind::DeviceChanged). The stream is still playing; main only
    /// refreshes its device handle and label.
    pub(crate) device_rerouted: AtomicBool,
    /// Exclusive mode: the bits per sample the DAC's physical format carries
    /// exactly (set by `audio::set_max_bit_depth`), for display. 0 = unknown
    /// or not in exclusive mode.
    pub(crate) output_bits: AtomicU32,
    pub(crate) rate_change_needed: AtomicBool,
    pub(crate) next_track_rate: AtomicU32,

    // Stream error (device disconnected etc.)
    pub(crate) stream_error: AtomicBool,
    /// Why `stream_error` was last raised (`StreamLoss`), for the trace.
    stream_error_why: AtomicU8,
    /// Render passes so far (`OutputRenderer::render_f32`, one or more per
    /// callback): whether a stream still runs (`player::Liveness`).
    pub callback_runs: AtomicU64,

    // Repeat mode (Off/All/One) — readable by producer for repeat-one
    pub(crate) repeat_mode: AtomicU8,

    // Active UI theme (ThemeKind as u8). UI-thread only; cheap to read each
    // frame. Cycled at runtime via the T key.
    pub(crate) theme: AtomicU8,
}

impl PlayerState {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            skip_next: AtomicBool::new(false),
            skip_pressed: Mutex::new(None),
            skip_prev: AtomicBool::new(false),
            seek_request: AtomicI64::new(0),
            jump_to_track: AtomicI64::new(-1),
            net_waiting: std::sync::Arc::new(AtomicBool::new(false)),
            server_lost: Mutex::new(None),
            ring_fed: AtomicBool::new(false),
            buffering: AtomicBool::new(false),
            current_track: AtomicUsize::new(0),
            total_tracks: AtomicUsize::new(0),
            sample_rate: AtomicU64::new(44100),
            output_rate: AtomicU64::new(44100),
            total_samples: AtomicU64::new(0),
            samples_played: AtomicU64::new(0),
            pending_starts: Mutex::new(std::collections::VecDeque::new()),
            rate_change_to: Mutex::new(None),
            rate_change_after_end: AtomicBool::new(false),
            drain_epoch: AtomicU64::new(0),
            channels: AtomicUsize::new(2),
            bits_per_sample: AtomicUsize::new(16),
            producer_done: AtomicBool::new(false),
            track_info_ready: AtomicBool::new(false),
            buffer_level: AtomicUsize::new(0),
            ring_capacity: AtomicUsize::new(ring_capacity(48_000, 2)),
            reset_consumer_counter: AtomicBool::new(false),
            viz_mode: AtomicU8::new(VizMode::None as u8),
            peak_left: AtomicU32::new(0),
            peak_right: AtomicU32::new(0),
            raw_peak_left: AtomicU32::new(0),
            raw_peak_right: AtomicU32::new(0),
            spectrum: std::array::from_fn(|_| AtomicU32::new(0)),
            spectrum_r: std::array::from_fn(|_| AtomicU32::new(0)),
            peak_dots: std::array::from_fn(|_| AtomicU32::new(0)),
            vu_peak_dot_l: AtomicU32::new(0),
            vu_peak_dot_r: AtomicU32::new(0),
            volume: AtomicU32::new(100),
            eq_preset_index: AtomicUsize::new(0),
            eq_preset_count: AtomicUsize::new(0),
            eq_changed: AtomicBool::new(false),
            eq_gains: std::array::from_fn(|_| AtomicU32::new(0)),
            eq_types: std::array::from_fn(|_| AtomicU8::new(0)),
            eq_freqs: std::array::from_fn(|i| AtomicU32::new(crate::eq::EQ_FREQS[i].to_bits())),
            eq_qs: std::array::from_fn(|_| AtomicU32::new(crate::eq::EQ_Q.to_bits())),
            eq_preamp: AtomicU32::new(0f32.to_bits()),
            eq_custom: AtomicBool::new(false),
            effects_preset_index: AtomicUsize::new(0),
            effects_preset_count: AtomicUsize::new(0),
            effects_changed: AtomicBool::new(false),
            pre_fader: AtomicBool::new(false),
            remote_change: AtomicBool::new(false),
            show_stats: AtomicBool::new(false),
            crossfade_secs: AtomicU32::new(0),
            viz_style: AtomicU8::new(VizStyle::Dots as u8),
            vu_kind: AtomicU8::new(VuKind::Dorrough as u8),
            viz_fullscreen: AtomicBool::new(false),
            viz_extras: AtomicBool::new(false),
            viz_fps: AtomicU32::new(DEFAULT_VIZ_FPS),
            mouse: AtomicBool::new(true),
            decode_error: Mutex::new(None),
            decode_notice: Mutex::new(None),
            track_transition_count: AtomicUsize::new(0),
            producer_pick: Mutex::new(None),
            next_slot: Mutex::new(NextSlot::Idle),
            unplayable: Mutex::new(std::collections::HashSet::new()),
            shown_track_unplayable: AtomicBool::new(false),
            produced_audio: AtomicBool::new(false),
            playlist_gen: AtomicU64::new(0),
            rg_mode: AtomicU8::new(RgMode::Track as u8),
            rg_gain_db: AtomicU32::new(0f32.to_bits()),
            clipping: AtomicBool::new(false),
            crossfeed_preset_index: AtomicUsize::new(0),
            crossfeed_preset_count: AtomicUsize::new(0),
            crossfeed_changed: AtomicBool::new(false),
            balance: AtomicI32::new(0),
            exclusive: AtomicBool::new(false),
            exclusive_caps: Mutex::new(None),
            dop_device: AtomicBool::new(false),
            asio_device: AtomicBool::new(false),
            dsd_rate: AtomicU32::new(0),
            ring_channels: AtomicUsize::new(2),
            ring_layout: Mutex::new(crate::channels::STEREO.to_vec()),
            next_track_layout: Mutex::new(crate::channels::STEREO.to_vec()),
            device_channels: AtomicUsize::new(2),
            device_order: Mutex::new(crate::channels::DeviceOrder::platform()),
            device_widths: Mutex::new(Vec::new()),
            downmix: AtomicBool::new(false),
            native_dsd: Mutex::new(Vec::new()),
            stream_mode: Mutex::new(crate::dsd::PlayMode::Pcm),
            next_track_mode: Mutex::new(crate::dsd::PlayMode::Pcm),
            producer_decoding: Mutex::new(None),
            xrun_count: AtomicU64::new(0),
            device_rerouted: AtomicBool::new(false),
            output_bits: AtomicU32::new(0),
            rate_change_needed: AtomicBool::new(false),
            next_track_rate: AtomicU32::new(0),
            stream_error: AtomicBool::new(false),
            stream_error_why: AtomicU8::new(0),
            callback_runs: AtomicU64::new(0),
            repeat_mode: AtomicU8::new(RepeatMode::Off as u8),
            theme: AtomicU8::new(crate::theme::ThemeKind::Classic as u8),
        }
    }

    pub fn theme_kind(&self) -> crate::theme::ThemeKind {
        crate::theme::ThemeKind::from_u8(self.theme.load(Ordering::Relaxed))
    }

    pub fn set_theme(&self, kind: crate::theme::ThemeKind) {
        // HiFi's VU panel is fed whatever the mode (`shown_viz`).
        self.theme.store(kind as u8, Ordering::Relaxed);
    }

    /// The visualization on screen: HiFi's slot is always its VU panel,
    /// whatever the mode (none included); the other themes show the mode.
    /// The analyser feed and the frame rate go by this. The SETTING is left
    /// alone — rewriting `"viz": "none"` to the VU meter for HiFi followed
    /// the user into Classic, and Shift+W saved it.
    pub fn shown_viz(&self) -> VizMode {
        if self.theme_kind() == crate::theme::ThemeKind::HiFi { VizMode::VuMeter } else { self.viz_mode() }
    }

    pub fn cycle_theme(&self) -> crate::theme::ThemeKind {
        let next = self.theme_kind().next();
        self.set_theme(next);
        next
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        RepeatMode::from_u8(self.repeat_mode.load(Ordering::Relaxed))
    }

    /// Whether the track heard plays again (repeat-one) instead of the one a
    /// rate change was asked for: the producer has ended by then, main takes
    /// the key. Only a track heard to its end, and not one `↑` has left since.
    pub(crate) fn repeats_before_rate_change(&self) -> bool {
        self.repeat_mode() == RepeatMode::One
            && self.rate_change_after_end.load(Ordering::Relaxed)
            && !self.skip_next.load(Ordering::Relaxed)
    }

    /// A seek pressed while a track heard to its end plays out before a rate
    /// change: the producer has ended, main takes it. (One on a track `↑` has
    /// left is dropped, as at any track start.)
    pub(crate) fn seek_before_rate_change(&self) -> bool {
        self.rate_change_after_end.load(Ordering::Relaxed) && self.seek_request.load(Ordering::Relaxed) != 0
    }

    /// Main, once the wait before a rate change is over: what comes next.
    /// The producer has ended, so the keys pressed since are taken here.
    pub(crate) fn after_play_out(&self) -> AfterPlayOut {
        let ended = self.rate_change_after_end.load(Ordering::Relaxed);
        let seek = if self.seek_before_rate_change() { self.take_seek() } else { 0.0 };
        if self.take_skip_next() {
            self.pending_track_after_heard().map_or(AfterPlayOut::Leave { again: !ended }, AfterPlayOut::Play)
        } else if seek != 0.0 {
            match crate::decode::audible_seek_target(self, seek) {
                Some(target) => AfterPlayOut::Seek(target),
                // Past its end: what follows it, at once.
                None => match self.pending_track() {
                    Some(front) => AfterPlayOut::Play(front),
                    None if self.repeats_before_rate_change() => AfterPlayOut::Repeat,
                    None => AfterPlayOut::Leave { again: false },
                },
            }
        } else if self.repeats_before_rate_change() {
            AfterPlayOut::Repeat
        } else if ended {
            AfterPlayOut::Switch
        } else {
            AfterPlayOut::Leave { again: false }
        }
    }

    pub fn toggle_pause(&self) { self.paused.fetch_xor(true, Ordering::Relaxed); }
    /// Set the pause state outright. Media keys' Play and Pause mean a state,
    /// not a toggle: checking then toggling could invert a keypress landing
    /// in between (Play pausing).
    pub fn set_paused(&self, paused: bool) { self.paused.store(paused, Ordering::Relaxed); }
    pub fn is_paused(&self) -> bool { self.paused.load(Ordering::Relaxed) }
    /// Whether the output plays nothing: paused, or buffering.
    pub fn output_held(&self) -> bool { self.is_paused() || self.buffering.load(Ordering::Relaxed) }
    pub fn quit(&self) { self.quit.store(true, Ordering::Relaxed); }
    pub fn should_quit(&self) -> bool { self.quit.load(Ordering::Relaxed) }
    pub fn next(&self) {
        self.skip_next.store(true, Ordering::Relaxed);
        self.note_skip();
    }
    /// Before the output is reopened for another track: how much longer to
    /// wait for another `↑` or `↓`, which would leave that track too
    /// (`SKIP_SETTLE` after the last one; None: no longer).
    pub(crate) fn skip_settles_in(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        let pressed = (*self.skip_pressed.lock().ok()?)?;
        SKIP_SETTLE.checked_sub(now.saturating_duration_since(pressed)).filter(|left| !left.is_zero())
    }
    pub fn prev(&self) {
        self.skip_prev.store(true, Ordering::Relaxed);
        self.note_skip();
    }
    fn note_skip(&self) {
        if let Ok(mut t) = self.skip_pressed.lock() {
            *t = Some(std::time::Instant::now());
        }
    }
    pub fn jump_to(&self, index: usize) {
        self.jump_to_track.store(index as i64, Ordering::Relaxed);
    }

    pub fn take_jump(&self) -> Option<usize> {
        let val = self.jump_to_track.swap(-1, Ordering::Relaxed);
        if val >= 0 { Some(val as usize) } else { None }
    }
    /// Raise `stream_error`, saying why (lock- and allocation-free: audio
    /// threads and callbacks call it).
    pub fn lose_stream(&self, why: StreamLoss) {
        self.stream_error_why.store(why as u8, Ordering::Relaxed);
        self.stream_error.store(true, Ordering::Relaxed);
    }

    /// Whether the stream was last lost for `why` (not taken).
    pub fn stream_loss_is(&self, why: StreamLoss) -> bool {
        self.stream_error_why.load(Ordering::Relaxed) == why as u8
    }

    /// Why the stream was last lost, once (recovery traces it).
    pub fn take_stream_loss(&self) -> &'static str {
        StreamLoss::name(self.stream_error_why.swap(0, Ordering::Relaxed))
    }

    /// The producer lost the server at `at` seconds into `pick` and stopped
    /// there: not a broken track, a track to start again when it is back.
    pub fn set_server_lost(&self, pick: Pick, at: f64) {
        if let Ok(mut l) = self.server_lost.lock() {
            *l = Some((pick, at));
        }
    }

    pub fn take_server_lost(&self) -> Option<(Pick, f64)> {
        self.server_lost.lock().ok().and_then(|mut l| l.take())
    }

    /// Whether the producer stopped on a lost server (not yet taken).
    pub fn server_lost_pending(&self) -> bool {
        self.server_lost.lock().is_ok_and(|l| l.is_some())
    }

    pub fn take_skip_next(&self) -> bool { self.skip_next.swap(false, Ordering::Relaxed) }
    pub fn take_skip_prev(&self) -> bool { self.skip_prev.swap(false, Ordering::Relaxed) }
    // fetch_add, not store: rapid presses inside one producer-loop iteration
    // must accumulate (a store would let the second press overwrite the
    // first). Kept in MILLISECONDS: an OS seek-bar position is fractional,
    // and whole seconds would round it by up to half a second. Keys seek in whole seconds.
    pub fn seek(&self, secs: i64) { self.seek_request.fetch_add(secs * 1000, Ordering::Relaxed); }
    /// The pending relative seek, in seconds (0 = none), and clear it.
    pub fn take_seek(&self) -> f64 { self.seek_request.swap(0, Ordering::Relaxed) as f64 / 1000.0 }
    /// A seek to an absolute position, given as its offset from the clock
    /// now: it REPLACES any seek still pending. The OS seek bar sends
    /// positions; added up like relative seeks, two quick drags measured from
    /// the same clock overshot by the first one's distance.
    pub fn seek_to_offset(&self, secs: f64) {
        self.seek_request.store((secs * 1000.0).round() as i64, Ordering::Relaxed);
    }

    /// "Track N of M" as every theme says it. Between two rounds of repeat-all
    /// the index is one past the end.
    pub fn place(&self) -> (usize, usize) {
        let total = self.total_tracks.load(Ordering::Relaxed);
        ((self.current_track.load(Ordering::Relaxed) + 1).min(total.max(1)), total)
    }

    pub fn volume_up(&self) {
        let cur = self.volume.load(Ordering::Relaxed);
        self.volume.store((cur + 5).min(MAX_VOLUME), Ordering::Relaxed);
    }
    pub fn volume_down(&self) {
        let cur = self.volume.load(Ordering::Relaxed);
        self.volume.store(cur.saturating_sub(5), Ordering::Relaxed);
    }
    pub fn volume_gain(&self) -> f32 {
        self.volume.load(Ordering::Relaxed) as f32 / 100.0
    }

    /// Set the ring's layout (and width) before an open.
    pub fn set_ring(&self, layout: &[crate::channels::Pos]) {
        if let Ok(mut l) = self.ring_layout.lock() {
            *l = layout.to_vec();
        }
        self.ring_channels.store(layout.len().max(2), Ordering::Relaxed);
    }

    pub fn ring_layout(&self) -> Vec<crate::channels::Pos> {
        self.ring_layout.lock().map(|l| l.clone()).unwrap_or_else(|_| crate::channels::STEREO.to_vec())
    }

    pub fn stream_mode(&self) -> crate::dsd::PlayMode {
        self.stream_mode.lock().map(|m| *m).unwrap_or_default()
    }

    pub fn set_stream_mode(&self, mode: crate::dsd::PlayMode) {
        if let Ok(mut m) = self.stream_mode.lock() {
            *m = mode;
        }
    }

    /// The rate a stream for a track in `mode` opens at: native DSD runs at
    /// its payload rate whatever the device's PCM rates are (the device
    /// opens at the word rate); everything else by `exclusive_target_rate`.
    pub fn target_rate(&self, desired: u32, mode: crate::dsd::PlayMode, current: u32) -> u32 {
        if matches!(mode, crate::dsd::PlayMode::NativeDsd(_)) { desired } else { self.exclusive_target_rate(desired, current) }
    }

    /// A stream opened at `got` when `asked` was asked for (an ASIO driver
    /// keeping the clock another program set). Everything goes by the real
    /// rate: the clock, the verdict, and the exclusive caps, narrowed to it
    /// so the next tracks predict no switch (each predicted one drained and
    /// rebuilt the stream at the same rate, gaplessness lost). The notice
    /// to show, the first time only. Lasts until the driver is probed again
    /// (recovery, the next launch).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn driver_kept_rate(&self, asked: u32, got: u32) -> Option<String> {
        if asked == got {
            return None;
        }
        self.output_rate.store(u64::from(got), Ordering::Relaxed);
        let mut caps = self.exclusive_caps.lock().ok()?;
        if caps.as_ref().and_then(RateCaps::locked_rate) == Some(got) {
            return None;
        }
        *caps = Some(RateCaps { ranges: vec![(got, got)], ..Default::default() });
        Some(format!("the ASIO driver kept {got} Hz (another program may be playing through it): resampling"))
    }

    /// The rate an exclusive-mode switch toward `desired` would actually land
    /// on, starting from `current`. Without captured caps, assume the switch
    /// succeeds.
    pub fn exclusive_target_rate(&self, desired: u32, current: u32) -> u32 {
        self.exclusive_caps
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|c| c.resolve(desired, current)))
            .unwrap_or(desired)
    }

    pub fn time_secs(&self) -> f64 {
        let s = self
            .samples_played
            .load(Ordering::Relaxed) as f64;
        let r = self.output_rate.load(Ordering::Relaxed) as f64;
        if r > 0.0 { s / r } else { 0.0 }
    }

    pub fn total_secs(&self) -> f64 {
        let s = self.total_samples.load(Ordering::Relaxed) as f64;
        let r = self.sample_rate.load(Ordering::Relaxed) as f64;
        if r > 0.0 { s / r } else { 0.0 }
    }

    /// Whether the track on screen has been opened: its format (rate,
    /// depth, length) is the producer's, published at the open. A file
    /// never has rate 0, so 0 means none yet (`forget_track_format`).
    pub fn track_format_known(&self) -> bool {
        self.sample_rate.load(Ordering::Relaxed) > 0
    }

    /// A track other than the one on screen is about to open (a jump, the
    /// repeat-all wrap): what the screen shows of the last one goes now —
    /// its format, length and clock. The output may change first (an ASIO
    /// clock change: seconds on a Scarlett), and the frame painted then
    /// showed the new title over the last track's format, verdict and time.
    /// Only with no producer running: the producer writes these.
    pub fn forget_track_format(&self) {
        self.sample_rate.store(0, Ordering::Relaxed);
        self.dsd_rate.store(0, Ordering::Relaxed);
        self.total_samples.store(0, Ordering::Relaxed);
        self.samples_played.store(0, Ordering::Relaxed);
        self.clear_pending();
    }

    pub fn viz_mode(&self) -> VizMode {
        VizMode::from_u8(self.viz_mode.load(Ordering::Relaxed))
    }

    pub fn cycle_viz_mode(&self, forward: bool) {
        let current = self.viz_mode();
        let to = if forward { current.next() } else { current.prev() };
        self.viz_mode.store(to as u8, Ordering::Relaxed);
    }

    /// Move the selected preset by `dir` (+1/-1), wrapping. Selecting a preset
    /// drops out of Custom (its gains become the live EQ again).
    pub fn step_eq_preset(&self, dir: i32) {
        let count = self.eq_preset_count.load(Ordering::Relaxed);
        if count == 0 { return; }
        let cur = self.eq_preset_index.load(Ordering::Relaxed) as i32;
        self.select_eq_preset((cur + dir).rem_euclid(count as i32) as usize);
    }

    /// Select preset `index` (out of range: nothing): the `[`/`]` keys and
    /// a click on HiFi's preset list.
    pub fn select_eq_preset(&self, index: usize) {
        if index < self.eq_preset_count.load(Ordering::Relaxed) {
            self.eq_preset_index.store(index, Ordering::Relaxed);
            self.eq_custom.store(false, Ordering::Relaxed);
            self.eq_changed.store(true, Ordering::Relaxed);
        }
    }

    pub fn eq_index(&self) -> usize {
        self.eq_preset_index.load(Ordering::Relaxed)
    }

    pub fn take_eq_changed(&self) -> bool {
        self.eq_changed.swap(false, Ordering::Relaxed)
    }

    // --- Live parametric-EQ bands ---

    pub fn eq_gains_array(&self) -> [f32; crate::eq::EQ_BANDS] {
        std::array::from_fn(|i| f32::from_bits(self.eq_gains[i].load(Ordering::Relaxed)))
    }

    /// Snapshot of the live band set (type/freq/gain/Q per band).
    pub fn eq_bands_array(&self) -> [crate::eq::BandSettings; crate::eq::EQ_BANDS] {
        std::array::from_fn(|i| crate::eq::BandSettings {
            kind: crate::eq::BandType::from_u8(self.eq_types[i].load(Ordering::Relaxed)),
            freq: f32::from_bits(self.eq_freqs[i].load(Ordering::Relaxed)),
            gain: f32::from_bits(self.eq_gains[i].load(Ordering::Relaxed)),
            q: f32::from_bits(self.eq_qs[i].load(Ordering::Relaxed)),
        })
    }

    pub fn set_eq_bands(&self, bands: &[crate::eq::BandSettings; crate::eq::EQ_BANDS]) {
        for (i, b) in bands.iter().enumerate() {
            self.eq_types[i].store(b.kind.as_u8(), Ordering::Relaxed);
            self.eq_freqs[i].store(b.freq.to_bits(), Ordering::Relaxed);
            self.eq_gains[i].store(b.gain.to_bits(), Ordering::Relaxed);
            self.eq_qs[i].store(b.q.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn is_eq_custom(&self) -> bool {
        self.eq_custom.load(Ordering::Relaxed)
    }

    pub fn eq_preamp_db(&self) -> f32 {
        f32::from_bits(self.eq_preamp.load(Ordering::Relaxed))
    }

    pub fn set_eq_preamp_db(&self, db: f32) {
        self.eq_preamp.store(db.to_bits(), Ordering::Relaxed);
    }

    /// Nudge one band's gain by `delta` dB (clamped ±limit), mark the EQ Custom,
    /// and signal the producer. Returns the new gain.
    pub fn nudge_eq_gain(&self, band: usize, delta: f32) -> f32 {
        if band >= crate::eq::EQ_BANDS {
            return 0.0;
        }
        let cur = f32::from_bits(self.eq_gains[band].load(Ordering::Relaxed));
        let next = (cur + delta).clamp(-crate::eq::EQ_GAIN_LIMIT, crate::eq::EQ_GAIN_LIMIT);
        self.eq_gains[band].store(next.to_bits(), Ordering::Relaxed);
        self.mark_eq_edited();
        next
    }

    /// Step one band's filter type by `dir` (+1/-1), wrapping through the five
    /// types. Returns the new type.
    pub fn cycle_eq_type(&self, band: usize, dir: i32) -> crate::eq::BandType {
        if band >= crate::eq::EQ_BANDS {
            return crate::eq::BandType::Peak;
        }
        let next = crate::eq::BandType::from_u8(self.eq_types[band].load(Ordering::Relaxed))
            .cycled(dir);
        self.eq_types[band].store(next.as_u8(), Ordering::Relaxed);
        self.mark_eq_edited();
        next
    }

    /// Step one band's Q by √2 in `dir` (+1 narrower / -1 broader), clamped.
    /// Returns the new Q.
    pub fn nudge_eq_q(&self, band: usize, dir: i32) -> f32 {
        if band >= crate::eq::EQ_BANDS {
            return crate::eq::EQ_Q;
        }
        let cur = f32::from_bits(self.eq_qs[band].load(Ordering::Relaxed));
        let next = (cur * crate::eq::EQ_Q_STEP.powi(dir))
            .clamp(crate::eq::EQ_Q_MIN, crate::eq::EQ_Q_MAX);
        self.eq_qs[band].store(next.to_bits(), Ordering::Relaxed);
        self.mark_eq_edited();
        next
    }

    /// Step one band's frequency by ⅓ octave in `dir` (+1 up / -1 down),
    /// clamped to the audible range. Returns the new frequency.
    pub fn nudge_eq_freq(&self, band: usize, dir: i32) -> f32 {
        if band >= crate::eq::EQ_BANDS {
            return 0.0;
        }
        let cur = f32::from_bits(self.eq_freqs[band].load(Ordering::Relaxed));
        let next = (cur * crate::eq::EQ_FREQ_STEP.powi(dir))
            .clamp(crate::eq::EQ_FREQ_MIN, crate::eq::EQ_FREQ_MAX);
        self.eq_freqs[band].store(next.to_bits(), Ordering::Relaxed);
        self.mark_eq_edited();
        next
    }

    /// Restore one band to its graphic default: peak at the slot's ISO centre,
    /// 0 dB, default Q.
    pub fn reset_eq_band(&self, band: usize) {
        if band >= crate::eq::EQ_BANDS {
            return;
        }
        let d = crate::eq::BandSettings::inert(band);
        self.eq_types[band].store(d.kind.as_u8(), Ordering::Relaxed);
        self.eq_freqs[band].store(d.freq.to_bits(), Ordering::Relaxed);
        self.eq_gains[band].store(d.gain.to_bits(), Ordering::Relaxed);
        self.eq_qs[band].store(d.q.to_bits(), Ordering::Relaxed);
        self.mark_eq_edited();
    }

    /// Set the preamp from the editor (the headroom suggestion): the EQ
    /// becomes Custom like any other edit.
    pub fn set_eq_preamp_edited(&self, db: f32) {
        self.set_eq_preamp_db(db.clamp(-crate::eq::EQ_GAIN_LIMIT, crate::eq::EQ_GAIN_LIMIT));
        self.mark_eq_edited();
    }

    fn mark_eq_edited(&self) {
        self.eq_custom.store(true, Ordering::Relaxed);
        self.eq_changed.store(true, Ordering::Relaxed);
    }

    pub fn cycle_effects(&self) {
        let count = self.effects_preset_count.load(Ordering::Relaxed);
        if count == 0 { return; }
        let cur = self.effects_preset_index.load(Ordering::Relaxed);
        self.effects_preset_index.store((cur + 1) % count, Ordering::Relaxed);
        self.effects_changed.store(true, Ordering::Relaxed);
    }

    pub fn effects_index(&self) -> usize {
        self.effects_preset_index.load(Ordering::Relaxed)
    }

    pub fn take_effects_changed(&self) -> bool {
        self.effects_changed.swap(false, Ordering::Relaxed)
    }

    /// A media key acted (see `remote_change`).
    pub fn note_remote_change(&self) {
        self.remote_change.store(true, Ordering::Relaxed);
    }

    /// Whether a media key acted since the last call.
    pub fn take_remote_change(&self) -> bool {
        self.remote_change.swap(false, Ordering::Relaxed)
    }

    pub fn toggle_pre_fader(&self) {
        self.pre_fader.fetch_xor(true, Ordering::Relaxed);
    }

    pub fn is_pre_fader(&self) -> bool {
        self.pre_fader.load(Ordering::Relaxed)
    }

    pub fn toggle_stats(&self) {
        self.show_stats.fetch_xor(true, Ordering::Relaxed);
    }

    pub fn show_stats(&self) -> bool {
        self.show_stats.load(Ordering::Relaxed)
    }

    pub fn viz_extras(&self) -> bool {
        self.viz_extras.load(Ordering::Relaxed)
    }

    /// Set the moving-visualization frame rate, kept within `VIZ_FPS_RANGE`.
    pub fn set_viz_fps(&self, fps: u32) {
        let (lo, hi) = VIZ_FPS_RANGE;
        self.viz_fps.store(fps.clamp(lo, hi), Ordering::Relaxed);
    }

    /// Time between frames while a visualization moves.
    pub fn viz_frame(&self) -> std::time::Duration {
        std::time::Duration::from_micros(1_000_000 / self.viz_fps.load(Ordering::Relaxed).max(1) as u64)
    }

    /// Returns the new state. Like the full-window toggle, this changes the
    /// frame's height, so callers must force a layout repaint.
    pub fn toggle_viz_extras(&self) -> bool {
        let next = !self.viz_extras();
        self.viz_extras.store(next, Ordering::Relaxed);
        next
    }

    pub fn viz_fullscreen(&self) -> bool {
        self.viz_fullscreen.load(Ordering::Relaxed)
    }

    /// Returns the new state. Callers must also force a layout repaint: the
    /// frame changes height by many rows, and letting it grow in place scrolls
    /// the screen instead of re-anchoring it.
    pub fn toggle_viz_fullscreen(&self) -> bool {
        let next = !self.viz_fullscreen();
        self.viz_fullscreen.store(next, Ordering::Relaxed);
        next
    }

    pub fn vu_kind(&self) -> VuKind {
        VuKind::from_u8(self.vu_kind.load(Ordering::Relaxed))
    }

    pub fn cycle_vu_kind(&self) -> VuKind {
        let next = self.vu_kind().next();
        self.vu_kind.store(next as u8, Ordering::Relaxed);
        next
    }

    pub fn viz_style(&self) -> VizStyle {
        VizStyle::from_u8(self.viz_style.load(Ordering::Relaxed))
    }

    pub fn toggle_viz_style(&self) {
        let cur = self.viz_style.load(Ordering::Relaxed);
        self.viz_style.store(if cur == 0 { 1 } else { 0 }, Ordering::Relaxed);
    }

    /// The consumer's one way to take a drain request (`reset_consumer_counter`):
    /// `discard` what is in the ring, if asked to (true). Counts the drain, so
    /// every track queued before it — its audio discarded — is dropped unseen
    /// (`promote_due`).
    pub(crate) fn take_drain_request(&self, discard: impl FnOnce()) -> bool {
        // The epoch moves BEFORE the flag clears: the producer queues its next
        // track once it sees the flag clear, and that track must land in the
        // new epoch (bumped after, it was retired with the audio it follows).
        // The ring is emptied before too, or a callback held up between the
        // two threw away what the producer had pushed since.
        // Safe as load-then-clear: the one consumer takes it, and whoever set
        // it waits for it to clear before setting it again.
        if !self.reset_consumer_counter.load(Ordering::Acquire) {
            return false;
        }
        self.drain_epoch.fetch_add(1, Ordering::AcqRel);
        discard();
        self.reset_consumer_counter.store(false, Ordering::Release);
        true
    }

    /// Producer: a track is open; its first frame plays after `queued_frames`
    /// more frames of what is in the ring. With nothing ahead of it (a
    /// producer's first track, a reopen after a drain) it is published at once;
    /// otherwise when playback reaches it (`promote_due`).
    pub(crate) fn queue_track_start(&self, pick: Pick, details: TrackDetails, announce: bool, queued_frames: u64, clock_from: u64) {
        let Ok(mut pending) = self.pending_starts.lock() else { return };
        // A drain asked for and not yet taken (it missed the producer's wait):
        // everything in the ring goes, this track plays first after it.
        let queued_frames = if self.reset_consumer_counter.load(Ordering::Acquire) {
            pending.clear();
            0
        } else {
            queued_frames
        };
        let epoch = self.drain_epoch.load(Ordering::Acquire);
        pending.retain(|s| s.epoch == epoch);
        let at = self.samples_played.load(Ordering::Relaxed) + queued_frames;
        let start = TrackStart { pick, details, announce, at, clock_from, epoch };
        if pending.is_empty() && queued_frames == 0 {
            self.start_shown(&start, &mut pending);
        } else {
            pending.push_back(start);
        }
    }

    /// Main: publish the tracks whose first frame has played — every one that
    /// is not news, and at most ONE that is (each goes through
    /// `handle_transition`, which judges a report against the track shown).
    /// Whether anything was published.
    pub(crate) fn promote_due(&self) -> bool {
        let Ok(mut pending) = self.pending_starts.lock() else { return false };
        let epoch = self.drain_epoch.load(Ordering::Acquire);
        pending.retain(|s| s.epoch == epoch);
        let mut any = false;
        while pending.front().is_some_and(|s| self.samples_played.load(Ordering::Relaxed) >= s.at) {
            let Some(start) = pending.pop_front() else { break };
            self.start_shown(&start, &mut pending);
            any = true;
            if start.announce {
                break;
            }
        }
        any
    }

    /// `start` becomes the track shown: its clock starts at `clock_from` (one
    /// atomic add: the callback counts concurrently), what is still pending is
    /// rebased onto that clock, and its details are published.
    fn start_shown(&self, start: &TrackStart, pending: &mut std::collections::VecDeque<TrackStart>) {
        let shift = start.clock_from.wrapping_sub(start.at);
        self.samples_played.fetch_add(shift, Ordering::Relaxed);
        for s in pending.iter_mut() {
            s.at = s.at.wrapping_add(shift);
        }
        let d = start.details;
        self.sample_rate.store(d.sample_rate, Ordering::Relaxed);
        self.dsd_rate.store(d.dsd_rate, Ordering::Relaxed);
        self.total_samples.store(d.total_samples, Ordering::Relaxed);
        self.channels.store(d.channels, Ordering::Relaxed);
        self.bits_per_sample.store(d.bits_per_sample, Ordering::Relaxed);
        self.rg_gain_db.store(d.rg_gain_db.to_bits(), Ordering::Relaxed);
        self.track_info_ready.store(true, Ordering::Release);
        // A reopen at a seek target is no news, but its clock moved: draw it.
        self.note_remote_change();
        if start.announce {
            self.signal_next_track(&start.pick);
        }
    }

    /// How long until the next pending track starts playing (the main loop
    /// wakes then); None with nothing pending, or while the clock stands
    /// still (paused, held, no stream): the gap would never shrink.
    pub(crate) fn next_start_in(&self) -> Option<std::time::Duration> {
        if self.output_held() || self.stream_error.load(Ordering::Relaxed) {
            return None;
        }
        let pending = self.pending_starts.lock().ok()?;
        let epoch = self.drain_epoch.load(Ordering::Acquire);
        let at = pending.iter().find(|s| s.epoch == epoch)?.at;
        let rate = self.output_rate.load(Ordering::Relaxed);
        if rate == 0 {
            return None;
        }
        let left = at.saturating_sub(self.samples_played.load(Ordering::Relaxed));
        Some(std::time::Duration::from_secs_f64(left as f64 / rate as f64))
    }

    /// The first track opened but not yet heard, if any.
    pub(crate) fn pending_track(&self) -> Option<Pick> {
        let pending = self.pending_starts.lock().ok()?;
        let epoch = self.drain_epoch.load(Ordering::Acquire);
        pending.iter().find(|s| s.epoch == epoch).map(|s| s.pick.clone())
    }

    /// Where `↑` goes with tracks queued but not heard: the first of them that
    /// is not the one heard again (a repeat-one pass, which `↑` leaves).
    pub(crate) fn pending_track_after_heard(&self) -> Option<Pick> {
        let heard = self.reported_pick();
        let pending = self.pending_starts.lock().ok()?;
        let epoch = self.drain_epoch.load(Ordering::Acquire);
        pending.iter().find(|s| s.epoch == epoch && Some(&s.pick) != heard.as_ref()).map(|s| s.pick.clone())
    }

    /// Forget every pending track (a new producer starts its own).
    pub(crate) fn clear_pending(&self) {
        if let Ok(mut pending) = self.pending_starts.lock() {
            pending.clear();
        }
    }

    /// Producer: a chained Ogg link added `frames` to its track: the pending
    /// one (the last queued, the producer's own), else the one shown.
    pub(crate) fn grow_track_total(&self, frames: u64) {
        let Ok(mut pending) = self.pending_starts.lock() else { return };
        let epoch = self.drain_epoch.load(Ordering::Acquire);
        pending.retain(|s| s.epoch == epoch);
        match pending.back_mut() {
            Some(own) => own.details.total_samples += frames,
            None => {
                self.total_samples.fetch_add(frames, Ordering::Relaxed);
            }
        }
    }

    pub fn signal_next_track(&self, pick: &Pick) {
        if let Ok(mut p) = self.producer_pick.lock() {
            *p = Some(pick.clone());
        }
        self.track_transition_count.fetch_add(1, Ordering::Release);
    }

    /// Producer: `path` cannot be played. `shown`: it is the track main
    /// shows as playing (the producer's first, or one that opened but gave no
    /// audio) — never heard, so the report that follows is not checked
    /// against it.
    pub(crate) fn mark_unplayable(&self, track: &crate::track::Track, shown: bool) {
        if let Ok(mut u) = self.unplayable.lock() {
            u.insert(track.clone());
        }
        if shown {
            self.shown_track_unplayable.store(true, Ordering::Release);
        }
    }

    /// Forget which files were unplayable (a rescan: a repaired file plays
    /// again) and, with `new_source`, that anything has played: the "nothing
    /// heard yet" rule then holds for the new source's first file as it did
    /// for the session's first.
    pub(crate) fn forget_unplayable(&self, new_source: bool) {
        if let Ok(mut u) = self.unplayable.lock() {
            u.clear();
        }
        if new_source {
            self.produced_audio.store(false, Ordering::Relaxed);
        }
    }

    pub(crate) fn is_unplayable(&self, track: &crate::track::Track) -> bool {
        self.unplayable.lock().is_ok_and(|u| u.contains(track))
    }

    /// Producer: `path` was skipped, for `reason` (shown by main).
    pub(crate) fn report_skip_error(&self, track: &crate::track::Track, reason: impl std::fmt::Display) {
        if let Ok(mut err) = self.decode_error.lock() {
            *err = Some(SkipError { track: track.clone(), reason: reason.to_string() });
        }
    }

    /// The track the producer last reported (see `producer_pick`).
    pub(crate) fn reported_pick(&self) -> Option<Pick> {
        self.producer_pick.lock().ok().and_then(|p| p.clone())
    }

    /// Producer: ask for the track after `after` (answered by main).
    pub(crate) fn ask_next(&self, after: Pick) {
        if let Ok(mut slot) = self.next_slot.lock() {
            *slot = NextSlot::Asked(after);
        }
    }

    /// Producer: main's answer, once there is one.
    pub(crate) fn take_next_answer(&self) -> Option<Option<Pick>> {
        let mut slot = self.next_slot.lock().ok()?;
        match std::mem::replace(&mut *slot, NextSlot::Idle) {
            NextSlot::Answered(a) => Some(a),
            other => {
                *slot = other;
                None
            }
        }
    }

    /// Producer: it is unwinding and will not read an answer; and main,
    /// before a new producer starts (an old question or answer is not its).
    pub(crate) fn cancel_next_question(&self) {
        if let Ok(mut slot) = self.next_slot.lock() {
            *slot = NextSlot::Idle;
        }
    }

    /// Main, before a new producer starts: nothing the last one left is this
    /// one's.
    pub(crate) fn forget_last_producer(&self) {
        // Its question about what comes next, and main's answer.
        self.cancel_next_question();
        // The tracks it queued.
        self.clear_pending();
        self.shown_track_unplayable.store(false, Ordering::Relaxed);
        // Its hold on a lost server, and a rate change it asked for as `↓` or
        // a jump was taken: main would join this producer for them, which
        // plays on and then waits for main's answer to what comes next (the
        // two wait for each other for good, the UI frozen).
        self.take_server_lost();
        self.rate_change_needed.store(false, Ordering::Relaxed);
    }

    /// Main: the producer's open question, if any.
    pub(crate) fn next_question(&self) -> Option<Pick> {
        match &*self.next_slot.lock().ok()? {
            NextSlot::Asked(after) => Some(after.clone()),
            _ => None,
        }
    }

    /// Main: answer `question` — only if it is still the one asked.
    pub(crate) fn answer_next(&self, question: &Pick, answer: Option<Pick>) {
        if let Ok(mut slot) = self.next_slot.lock() {
            if matches!(&*slot, NextSlot::Asked(q) if q == question) {
                *slot = NextSlot::Answered(answer);
            }
        }
    }

    pub fn rg_mode(&self) -> RgMode {
        RgMode::from_u8(self.rg_mode.load(Ordering::Relaxed))
    }

    pub fn rg_gain_db(&self) -> f32 {
        f32::from_bits(self.rg_gain_db.load(Ordering::Relaxed))
    }

    pub fn is_clipping(&self) -> bool {
        self.clipping.swap(false, Ordering::Relaxed)
    }

    pub fn cycle_crossfeed(&self) {
        let count = self.crossfeed_preset_count.load(Ordering::Relaxed);
        if count == 0 { return; }
        let cur = self.crossfeed_preset_index.load(Ordering::Relaxed);
        self.crossfeed_preset_index.store((cur + 1) % count, Ordering::Relaxed);
        self.crossfeed_changed.store(true, Ordering::Relaxed);
    }

    pub fn crossfeed_index(&self) -> usize {
        self.crossfeed_preset_index.load(Ordering::Relaxed)
    }

    pub fn take_crossfeed_changed(&self) -> bool {
        self.crossfeed_changed.swap(false, Ordering::Relaxed)
    }

    pub fn balance_left(&self) {
        let cur = self.balance.load(Ordering::Relaxed);
        self.balance.store((cur - 5).max(-100), Ordering::Relaxed);
    }

    pub fn balance_right(&self) {
        let cur = self.balance.load(Ordering::Relaxed);
        self.balance.store((cur + 5).min(100), Ordering::Relaxed);
    }

    pub fn balance_value(&self) -> i32 {
        self.balance.load(Ordering::Relaxed)
    }

    pub fn set_peaks(&self, left: f32, right: f32) {
        self.peak_left.store(left.to_bits(), Ordering::Relaxed);
        self.peak_right.store(right.to_bits(), Ordering::Relaxed);
    }

    /// Raise the raw peaks HiFi's meter takes next (several analyser calls
    /// can fall between two of its reads: the loudest counts). Peaks are
    /// magnitudes: for a float > 0 the bits order as the values, so
    /// `fetch_max` on them is the max (a non-finite one is left out, and
    /// -0.0, whose sign bit beats every positive float).
    pub fn note_raw_peaks(&self, left: f32, right: f32) {
        for (a, v) in [(&self.raw_peak_left, left), (&self.raw_peak_right, right)] {
            if v.is_finite() && v > 0.0 {
                a.fetch_max(v.to_bits(), Ordering::Relaxed);
            }
        }
    }

    /// The raw peaks since the last call, reset to zero.
    pub fn take_raw_peaks(&self) -> (f32, f32) {
        let take = |a: &AtomicU32| f32::from_bits(a.swap(0, Ordering::Relaxed));
        (take(&self.raw_peak_left), take(&self.raw_peak_right))
    }

    pub fn get_peaks(&self) -> (f32, f32) {
        let left = f32::from_bits(self.peak_left.load(Ordering::Relaxed));
        let right = f32::from_bits(self.peak_right.load(Ordering::Relaxed));
        (left, right)
    }

    pub fn set_spectrum(&self, bands: &[f32; SPECTRUM_BANDS]) {
        for (i, &val) in bands.iter().enumerate() {
            self.spectrum[i].store(val.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn get_spectrum(&self) -> [f32; SPECTRUM_BANDS] {
        std::array::from_fn(|i| f32::from_bits(self.spectrum[i].load(Ordering::Relaxed)) )
    }

    pub fn set_spectrum_r(&self, bands: &[f32; SPECTRUM_BANDS]) {
        for (i, &val) in bands.iter().enumerate() {
            self.spectrum_r[i].store(val.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn get_spectrum_r(&self) -> [f32; SPECTRUM_BANDS] {
        std::array::from_fn(|i| f32::from_bits(self.spectrum_r[i].load(Ordering::Relaxed)))
    }

    pub fn set_dots(&self, dots: &[f32; SPECTRUM_BANDS]) {
        for (i, &val) in dots.iter().enumerate() {
            self.peak_dots[i].store(val.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn get_dots(&self) -> [f32; SPECTRUM_BANDS] {
        std::array::from_fn(|i| f32::from_bits(self.peak_dots[i].load(Ordering::Relaxed)))
    }

    pub fn set_vu_dots(&self, left: f32, right: f32) {
        self.vu_peak_dot_l.store(left.to_bits(), Ordering::Relaxed);
        self.vu_peak_dot_r.store(right.to_bits(), Ordering::Relaxed);
    }

    pub fn get_vu_dots(&self) -> (f32, f32) {
        let left = f32::from_bits(self.vu_peak_dot_l.load(Ordering::Relaxed));
        let right = f32::from_bits(self.vu_peak_dot_r.load(Ordering::Relaxed));
        (left, right)
    }
}

/// An item of the library tree by name, to find it again in a rebuilt one.
pub struct TreeItem {
    pub artist: String,
    pub album: Option<String>,
    /// A track's row: its place in the playlist, and the track.
    pub track: Option<(usize, crate::track::Track)>,
}

/// The tab worker's answer: its load's generation, and the file and its
/// score, or why not (empty: no file).
pub type TabAnswer = (u64, Result<(PathBuf, crate::tab::Score), String>);
/// The beat worker's answer: the track's onset curve.
pub type BeatAnswer = Result<Vec<f32>, String>;
/// A track being decoded for its onset curve. Dropped, the worker sees `_live`
/// gone and stops.
pub struct BeatJob {
    pub audio: PathBuf,
    pub answer: std::sync::mpsc::Receiver<BeatAnswer>,
    pub _live: std::sync::Arc<()>,
}
/// The beat tracker's corrections (`tab_sync::track_beats`), still to come.
pub type TrackerAnswer = std::sync::mpsc::Receiver<Vec<(f64, f64)>>;
/// What the tracker's corrections were worked out from: the tab load's
/// generation, the marks, and whether the onsets were in.
pub type TrackerKey = (u64, Vec<(usize, f64)>, bool);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    Player,
    Playlist,
    Lyrics,
    Eq,
    /// Every key, by view (`?`).
    Help,
    /// What changed in each version (`n`).
    News,
    /// The guitar tab (`g`).
    Tab,
}

impl ViewMode {
    /// A dialog over the view in `UiState::help_return`, and closed to it.
    pub fn is_over(self) -> bool {
        matches!(self, ViewMode::Help | ViewMode::News)
    }

    /// A panel (floating, or docked), as opposed to the player or a dialog.
    pub fn is_panel(self) -> bool {
        matches!(self, ViewMode::Playlist | ViewMode::Lyrics | ViewMode::Tab)
    }
}

/// Something on screen the mouse acts on (`UiState::hits`, rebuilt by every
/// frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// A progress bar: a click or drag seeks to that point of the track.
    Seek,
    /// The flat playlist's rows, the first showing list position `first`.
    List { first: usize },
    /// The library tree's rows, the first showing visible row `first`.
    Tree { first: usize },
    /// A dialog: clicks inside it do nothing, a click outside closes it.
    Dialog,
    /// A tab naming a view: a click opens it.
    Tab(ViewMode),
    /// A docked panel: a click in it gives it the keys.
    Panel(ViewMode),
    /// A key hint: a click presses that key.
    Key(crossterm::event::KeyCode, crossterm::event::KeyModifiers),
    /// A band of HiFi's EQ unit: a click selects it (and gives the EQ the
    /// keys).
    EqBand(usize),
    /// A preset in HiFi's EQ unit's list: a click selects it.
    EqPreset(usize),
    /// The visualization's space, drawn or off (empty): a click is `v`, a
    /// right click Shift+V.
    Viz,
}

#[derive(Clone, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Search(crate::text_input::TextInput),
    SavePlaylist(crate::text_input::TextInput),
    /// The `o` dialog: a folder, file or playlist to open.
    OpenPath(crate::text_input::TextInput),
}

impl InputMode {
    /// The mode's text field, if it has one.
    pub fn field(&self) -> Option<&crate::text_input::TextInput> {
        match self {
            InputMode::Search(t) | InputMode::SavePlaylist(t) | InputMode::OpenPath(t) => Some(t),
            InputMode::Normal => None,
        }
    }

    /// Whether this mode floats a dialog over the view.
    pub(crate) fn is_overlay(&self) -> bool {
        matches!(self, InputMode::OpenPath(_))
    }

    /// A search with something typed in it.
    pub fn searching(&self) -> bool {
        matches!(self, InputMode::Search(q) if !q.is_empty())
    }
}

/// What a click landed on, for telling a double click: a list's or tree's
/// ITEM (its position), else the screen row. By screen row alone, a first
/// click that scrolled the list made the second one a double click on the
/// track scrolled under the pointer, which played.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClickSpot {
    ListItem(usize),
    TreeItem(usize),
    Row(u16),
}

pub struct UiState {
    pub view_mode: ViewMode,
    pub input_mode: InputMode,
    pub scroll_offset: usize,
    pub cursor: usize,
    pub filtered_indices: Vec<usize>,
    pub current: usize,
    pub sources: Vec<crate::track::Source>,
    pub shuffle: bool,
    /// Playlist order snapshot taken when shuffle is toggled ON, so toggling it
    /// OFF can restore the real prior order (an M3U's curated order isn't
    /// reconstructible by sorting).
    pub pre_shuffle_order: Option<Vec<crate::track::Track>>,
    pub repeat_mode: RepeatMode,
    pub enqueue_count: usize,
    pub status_message: Option<(String, Instant)>,
    /// How long `status_message` stays up (2 s unless set_status_for).
    pub status_hold: std::time::Duration,
    /// Notices waiting for the one held one on screen to expire
    /// (`queue_notice`), each with its own hold.
    pub notice_queue: std::collections::VecDeque<(String, std::time::Duration)>,
    /// The message up is a routine one (`set_status`): anything replaces it.
    /// Told apart by this flag, not by its length, so a notice held 2 s or
    /// less is still protected.
    pub status_routine: bool,
    /// See [`UiState::set_standing`].
    pub standing: Option<String>,
    pub metadata_cache: std::sync::Arc<crate::metadata::MetadataCache>,
    pub scan_handle: Option<JoinHandle<()>>,
    /// One-shot flag: when the background scan finishes and we're not shuffling,
    /// auto-sort a folder-sourced playlist into artist→album order. Armed at
    /// each folder rebuild (startup / rescan / source-switch); the sort can't
    /// run at build time because tags load asynchronously.
    pub auto_sort_pending: bool,
    /// The sort armed is for songs a background update added: not worth the
    /// queue it would scatter.
    pub auto_sort_unasked: bool,
    /// Library view presentation: false = flat list, true = artist→album tree.
    pub library_tree_mode: bool,
    /// The artist→album→track tree (a projection of the playlist by tags) and its
    /// own navigation state, independent of the flat list's cursor/scroll so the
    /// two presentations don't fight (esp. when the play queue is shuffled).
    pub library_tree: crate::library::LibraryTree,
    pub tree_fold: crate::library::FoldState,
    /// Cached on-screen rows (fold/filter projection of `library_tree`).
    /// Refreshed by `ui::refresh_tree_rows` whenever the tree, fold state, or
    /// filter changes — navigation and rendering read this instead of
    /// re-materializing the projection on every keypress and frame.
    pub tree_rows: Vec<crate::library::VisibleRow>,
    pub tree_cursor: usize,
    pub tree_scroll: usize,
    /// Last rendered tree body height, so PageUp/Down can step by a viewport.
    pub tree_view_height: usize,
    /// The tree needs rebuilding (playlist changed, or tags still loading).
    pub tree_dirty: bool,
    /// When the tree was last rebuilt due to a running scan (throttles the
    /// while-scanning refresh to ~2/s instead of every frame).
    pub tree_scan_refreshed_at: Option<Instant>,
    /// Whether the scan was running last frame — a true→false edge triggers one
    /// final rebuild so the last-loaded tags settle into the tree.
    pub tree_scan_was_running: bool,
    /// Selected band (0..EQ_BANDS) in the EQ editor view.
    pub eq_band: usize,
    /// Active tree filter (from `/`). Empty = show the full fold-based tree.
    pub tree_filter: String,
    /// A pending bulk remove awaiting `[y/n]` confirmation: (label, playlist indices).
    /// Held as PATHS: the tag scan can re-sort the list while the prompt is up,
    /// and positions staged before that pointed at other tracks.
    pub tree_pending_remove: Option<(String, Vec<crate::track::Track>)>,
    pub removed_paths: std::collections::HashSet<crate::track::Track>,
    /// Bumped by every playlist edit (`ui::reindex_and_restart_scan`, the
    /// one path they all take). The producer's picks carry the generation
    /// they were made at; a different one means the list moved under them.
    pub playlist_gen: u64,
    /// The playing track was removed: where its successor now sits (may be
    /// the playlist length = past the end). Cleared by the next track change.
    pub removed_current_next: Option<usize>,
    pub terminal_resized: bool,
    /// Whether the previous frame left the analysis-spectrogram image on
    /// screen untouched. Cleared at the top of every frame and re-asserted by
    /// the analysis branch — any other frame (playlist/lyrics view, another
    /// viz mode) leaves it false, forcing a full re-emit when the spectrogram
    /// next renders over whatever that frame drew.
    pub spectro_block_intact: bool,
    /// Where the viz block the last frame drew sat. A block that moved or
    /// resized must send its image again (a status line replacing Minimal's
    /// 4-row command tray moves it up 2 rows).
    pub last_viz_block: ratatui::layout::Rect,
    /// The track's lyrics. Private: every change goes through `set_lyrics`,
    /// which drops `lyrics_wrap` with them (kept, the old song's rows showed
    /// under the new song's line numbers).
    lyrics: Option<crate::lyrics::Lyrics>,
    /// config.json `save_lyrics_lrc`: LRCLIB's lyrics saved beside the track.
    pub save_lyrics_lrc: bool,
    pub lyrics_receiver: Option<std::sync::mpsc::Receiver<crate::lyrics::LyricsAnswer>>,
    /// Why the lyrics could not be looked up (LRCLIB busy or unreachable),
    /// shown instead of "no lyrics for this track", which it is not.
    pub lyrics_unavailable: Option<&'static str>,
    /// The synced lyric line the last check saw (`ui::lyrics_line_moved`).
    pub lyrics_line_seen: Option<usize>,
    /// Where `lyrics` came from (None while there are none).
    pub lyrics_source: Option<crate::lyrics::LyricsSource>,
    /// The window is below ui::MIN_WINDOW and shows the too-small screen.
    pub too_small: bool,
    /// The view the key list (`?`) or the notes (`n`) were opened from, and
    /// close back to.
    pub help_return: ViewMode,
    /// The first row of the notes (`n`) shown.
    pub news_scroll: usize,
    /// The view the EQ editor (`e`) was opened from, and closes back to.
    pub eq_return: ViewMode,
    /// A first Esc in the player view asked "press Esc again to quit" and
    /// waits until then for the second.
    pub esc_quit_until: Option<Instant>,
    /// The reasons for converting DSD already shown this session (each once).
    pub dsd_notes_shown: Vec<String>,
    /// The output device's name, for Classic's header (kept current by
    /// recovery and the default-device poll).
    pub device_name: String,
    /// `--quality`: the HQ resampler, shown on Classic's mode row.
    pub hq_resampler: bool,
    /// Saved per-track sync offsets (see lyrics::OffsetStore).
    pub lyrics_offsets: crate::lyrics::OffsetStore,
    /// LRCLIB answers this session (see lyrics::LookupCache).
    pub lyrics_lookups: crate::lyrics::LookupCache,
    /// Albums iTunes has no cover for, this session. A found cover is in the
    /// on-disk cover cache instead.
    pub cover_misses: crate::lyrics::LookupCache<()>,
    /// After a failed attempt to open the output, the next try waits until then.
    pub recovery_retry_at: Option<Instant>,
    /// Failed attempts to open the output since the last success (the
    /// retry backoff, see main::recovery_backoff).
    pub recovery_failures: u32,
    /// When the output last opened (see main::OUTPUT_PROVEN_AFTER).
    pub output_opened_at: Option<Instant>,
    /// A rescan in progress on a worker thread (see `ui::poll_rescan`).
    pub rescan_receiver: Option<std::sync::mpsc::Receiver<crate::playlist::RescanResult>>,
    /// That rescan was not asked for: it brings a list opened from its saved
    /// copy up to date (`ui::update_in_background`). The copied sources' names.
    pub rescan_quiet: Option<String>,
    /// A source being read on a worker thread (`ui::poll_source`).
    pub source_receiver: Option<SourceListing>,
    /// The native folder picker (`p`), open on a thread of its own.
    pub picker_receiver: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    /// The `playlist_gen` the library tree was built for (its rows hold
    /// positions in that list), and what its highlight was on when an edit
    /// moved the list on from it.
    pub tree_gen: u64,
    pub tree_keep: Option<TreeItem>,
    /// The lyrics panel's first screen row, as the last frame drew it.
    pub lyrics_scroll: usize,
    /// Rows the user scrolled (w/s, the wheel) since the last frame, applied
    /// by the draw: only it knows where following the song puts the panel
    /// (right after `y` that is not row 0) and where its last row is. A frame
    /// that does not draw the panel drops it (`ui::draw`).
    pub lyrics_step: isize,
    /// The lyrics wrapped for the panel (`lyrics_panel`), kept until the
    /// width or theme change; `set_lyrics` drops it with the lyrics.
    lyrics_wrap: Option<crate::lyrics_panel::Wrapped>,
    pub lyrics_auto_scroll: bool,
    pub lyrics_offset: f64, // seconds added to the playback clock: positive = lyrics EARLIER. Per track, saved in lyrics_offsets
    /// Monotonic counter incremented on each lyrics spawn. Workers capture a snapshot
    /// and abort their slow LRCLIB fetch if the counter has advanced (i.e. user skipped).
    pub lyrics_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,

    /// The playing track's guitar tab (`tab_panel`), read by `spawn_tab_worker`.
    pub tab: Option<std::sync::Arc<crate::tab::Score>>,
    /// Its file.
    pub tab_path: Option<PathBuf>,
    /// Why it could not be read (None: read, looking, or no file).
    pub tab_error: Option<String>,
    /// The track the tab above was looked for (another one playing: look again).
    pub tab_audio: Option<PathBuf>,
    /// The user's part, marks and nudge for this track and tab file.
    pub tab_sync: crate::tab_sync::TrackSync,
    /// Score time to song time, rebuilt when the score or the sync changes.
    pub tab_map: Option<crate::tab_sync::TimeMap>,
    pub tab_syncs: crate::tab_sync::SyncStore,
    /// What `0` cleared: the next Backspace puts it back; a new mark or another track forgets it.
    pub tab_cleared: Option<crate::tab_sync::TrackSync>,
    /// `n`: note names instead of fret numbers.
    pub tab_names: bool,
    /// The bars `r` loops (`tab_panel::TabLoop`); not kept between tabs.
    pub tab_loop: crate::tab_panel::TabLoop,
    /// Song seconds at which the tab drawn last moves a cell (`tab_panel::next_step`);
    /// None when no tab was drawn.
    pub tab_next_step: Option<f64>,
    pub tab_receiver: Option<std::sync::mpsc::Receiver<TabAnswer>>,
    /// Bumped by every load: an answer for an older one is dropped.
    pub tab_gen: u64,
    /// The kick-drum onsets of a track (`tab_sync::onset_curve`), with the
    /// track they belong to: decoded once, tracked again on every mark change.
    pub tab_onsets: Option<(PathBuf, Vec<f32>)>,
    pub tab_beats: Option<BeatJob>,
    /// The tracker's corrections with what they came from: a nudge or a part
    /// switch reuses them, a mark change or the onsets' arrival does not.
    pub tab_corrections: Option<(TrackerKey, Vec<(f64, f64)>)>,
    /// The tracker at work, and on what (the corrections above serve meanwhile).
    pub tab_tracker: Option<(TrackerKey, TrackerAnswer)>,

    /// Currently-resolved album cover (half-block pre-rendered lines if decoded).
    pub cover: Option<crate::cover::CoverImage>,
    /// Emit-on-change bookkeeping for the cover slot, mirroring
    /// `spectro_block_intact`: false means another view drew over the slot,
    /// so the image must be sent again rather than left in place.
    pub cover_block_intact: bool,
    /// Set when the cover itself changed (new track, load completed, theme
    /// switch re-decoded it at a different size) — forces one repaint.
    pub cover_dirty_frame: bool,
    /// Theme changed, so the cover must be re-decoded for the new slot size.
    /// Main consumes this and respawns the cover worker.
    pub cover_resize_pending: bool,
    pub cover_receiver: Option<std::sync::mpsc::Receiver<Option<crate::cover::Resolved>>>,
    /// Whether the OS has a now-playing widget to give the cover to.
    pub os_art: bool,
    /// The file the OS's widget shows for this track (`cover::Resolved`).
    pub art_url: Option<String>,
    pub cover_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub cover_enabled: bool,
    /// Visible playlist rows from the last render — used by PageUp/PageDown.
    pub last_visible_rows: usize,
    /// Something the screen shows changed (a key, a resize, a background
    /// result): draw now rather than at the next scheduled frame.
    pub dirty: bool,
    /// The settings are to be written as defaults: `y` to `Shift+W`'s
    /// question (`save_defaults_asked`). The player does it (it has the
    /// preset names it takes).
    pub save_defaults: bool,
    /// `Shift+W` asked "Save these settings as the defaults?": `y` sets
    /// `save_defaults`, anything else keeps the saved ones (it rewrote
    /// config.json at once, and a slip — or Caps Lock `w` on a Unix
    /// terminal, which cannot be told from Shift+W — lost them).
    pub save_defaults_asked: bool,
    /// Why the `o` dialog's path was not opened ("Not found: …"), shown in
    /// the dialog until the path is edited.
    pub open_error: Option<String>,
    /// Where the last frame drew things a click or the wheel acts on.
    pub hits: Vec<(ratatui::layout::Rect, Hit)>,
    /// The last left click (when, the target it hit, row): a second on the
    /// same row of the same target soon after is a double click.
    pub last_click: Option<(Instant, Option<ratatui::layout::Rect>, ClickSpot)>,
    /// An event read right behind an Esc (to tell a lone Esc from a key
    /// sequence) that was not a key: handled next, after the Esc. Thrown
    /// away, a click or a dropped folder within the tick was lost.
    pub deferred_event: Option<crossterm::event::Event>,
    /// The list's / the tree's cursor was put by a click: the next draw
    /// keeps the scroll while the row is visible (the margin's scroll moved
    /// it from under the pointer, and the second click of a double click
    /// landed on another row).
    /// (The cursor the click put: a key that moved it since scrolls as ever.)
    pub list_clicked: Option<usize>,
    pub tree_clicked: Option<usize>,
    /// Keys a click pressed (a key hint), handled by the next `poll_input`
    /// pass as if typed.
    pub pressed: std::collections::VecDeque<crossterm::event::KeyEvent>,
    /// The panels (`ViewMode::Playlist`, `ViewMode::Lyrics`) docked into the
    /// player's layout rather than floating (`k`).
    pub docked: Vec<ViewMode>,
    /// The library is in `docked` because HiFi docked it by itself (room
    /// under its EQ), not by `k`: it leaves when the room goes, and is not
    /// saved as a default.
    pub library_auto_docked: bool,
    /// The user floated or closed the library HiFi docked by itself: it is
    /// not docked by itself again this session.
    pub library_auto_declined: bool,
    /// The library docked by itself once this session: set up then (the
    /// cursor on the playing track), as found after that, as a hand-docked
    /// panel is after a resize took its room for a while.
    pub library_auto_set_up: bool,
    /// The panels, the one used last first: the order docked panels keep
    /// their room in when the window is short of it.
    pub panel_recent: Vec<ViewMode>,
    /// The docked panels the last frame found room for (the rest float when
    /// opened).
    pub docked_shown: Vec<ViewMode>,
    /// The panel the last frame drew floating, if any. With `docked_shown`,
    /// what was on screen: `ui::open_view` focuses such a panel as it was
    /// and sets up only one that was not.
    pub floating_shown: Option<ViewMode>,
    /// The last frame showed HiFi's EQ unit in its stack: `e` then gives it
    /// the keys there instead of opening the EQ dialog.
    pub eq_in_stack: bool,
    /// HiFi's peak meter (its own ballistics, `ui_hifi::PeakMeter`).
    pub hifi_meter: crate::ui_hifi::PeakMeter,
    /// The EQ's headroom row (HiFi's unit, the dialog), worked out when
    /// the EQ changes.
    pub headroom_cache: crate::eq::HeadroomCache,
    /// The EQ presets' names, in their order (`state.eq_index`), for HiFi's
    /// preset list. Set once by the player.
    pub eq_preset_names: Vec<String>,
    /// The last command key pressed, the view that had the keys, and when:
    /// HiFi lights its hint for a moment (`ui_hifi::KEY_FLASH`), on that
    /// view's bar only (↓ in a focused list lit the player's `↑↓ TRACK`).
    pub key_flash: Option<(crossterm::event::KeyCode, ViewMode, std::time::Instant)>,
    /// This frame's status message, read ONCE by `ui::draw` (`active_status`
    /// advances the notice queue: a second reader in a frame could show
    /// another message), for the theme's status line and a panel's border.
    pub frame_status: Option<String>,
    /// Where the theme drew its status line this frame (`ui::note_status`):
    /// a floating panel repeats the message in its border only when it
    /// covers that line.
    pub status_drawn_at: Option<ratatui::layout::Rect>,
    /// A panel's border showed the status this frame (`ui::border_status`).
    pub status_in_border: bool,
    /// The view with the keys while the player is being drawn (the themes
    /// draw it with `view_mode` set to the player): a docked panel's border
    /// is lit when it is this one.
    pub focus: ViewMode,
    /// Where this draw put the visualization (`ui::draw_viz`), if anywhere.
    pub viz_drawn_at: Option<ratatui::layout::Rect>,
    /// Whether the last draw showed the visualization, not hidden under a
    /// dialog (`viz_on_screen`).
    pub viz_shown: bool,
    /// The images a dialog covered in the last frame (`ui::draw`): one
    /// newly covered is deleted (Kitty) and marked to be sent again, once;
    /// one no dialog covers stays on screen.
    pub images_withheld: Vec<crate::tui::ImageSlot>,
}

impl UiState {
    /// New lyrics (or none): they open at the top, following the song, with
    /// the last song's wrap gone. Every change of the lyrics goes through
    /// here.
    pub fn set_lyrics(&mut self, lyrics: Option<crate::lyrics::Lyrics>) {
        self.lyrics = lyrics;
        self.lyrics_wrap = None;
        // A failed lookup belongs to the lyrics it was for.
        self.lyrics_unavailable = None;
        self.reset_lyrics_view();
    }

    /// A track other than the one on screen is about to open (see
    /// `PlayerState::forget_track_format`); its lyrics are looked for once
    /// it is open, since the lookup needs its length. The last track's go now
    /// — during an ASIO clock change they stayed up under the new title — and
    /// the panel says the new ones are being looked for. A lookup still
    /// answering for the last track is out of date (the generation) and no
    /// longer heard (its receiver is dropped).
    pub fn await_lyrics(&mut self) {
        self.lyrics_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.set_lyrics(None);
        self.lyrics_source = None;
        // Nobody sends on it: "looking for lyrics…" until the lookup's own
        // receiver replaces it (`spawn_lyrics_worker`).
        self.lyrics_receiver = Some(std::sync::mpsc::channel().1);
    }

    /// The lyrics worker's next answer, once it is there.
    pub fn poll_lyrics(&mut self) {
        use crate::lyrics::LyricsAnswer;
        let Some(answer) = self.lyrics_receiver.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        if !matches!(answer, LyricsAnswer::Meanwhile(..)) {
            self.lyrics_receiver = None;
        }
        match answer {
            LyricsAnswer::Found(parsed, source) | LyricsAnswer::Meanwhile(parsed, source) => {
                self.set_lyrics(Some(parsed));
                self.lyrics_source = Some(source);
            }
            LyricsAnswer::Missing => {}
            LyricsAnswer::Unavailable(why) => self.lyrics_unavailable = Some(why),
        }
        self.dirty = true;
    }

    pub fn lyrics(&self) -> Option<&crate::lyrics::Lyrics> {
        self.lyrics.as_ref()
    }

    /// The lyrics and their wrap, for the panel that draws them.
    pub fn lyrics_and_wrap(&mut self) -> (Option<&crate::lyrics::Lyrics>, &mut Option<crate::lyrics_panel::Wrapped>) {
        (self.lyrics.as_ref(), &mut self.lyrics_wrap)
    }

    /// The lyrics panel as it opens: at the top, following the song (new
    /// lyrics, or the panel opened when it was not on screen).
    pub fn reset_lyrics_view(&mut self) {
        self.lyrics_scroll = 0;
        self.lyrics_step = 0;
        self.lyrics_auto_scroll = true;
    }

    /// Scroll the lyrics by `rows` screen rows (down when positive), from
    /// wherever the next frame finds them; with no lyrics, nothing.
    pub fn scroll_lyrics(&mut self, rows: isize) {
        if self.lyrics.is_some() {
            self.lyrics_step += rows;
        }
    }

    /// Whether the visualization is on screen: the last draw drew it and no
    /// dialog covers it whole. Panels and the EQ editor float over the
    /// running player, so this is a question about the last frame, not the
    /// view: a docked panel can take the visualization's slot, a big floating
    /// one can hide it. While it is off screen the analyser is not fed and
    /// frames come at the idle rate.
    pub fn viz_on_screen(&self) -> bool {
        self.viz_shown
    }

    pub fn new(sources: Vec<crate::track::Source>, metadata_cache: std::sync::Arc<crate::metadata::MetadataCache>) -> Self {
        Self {
            view_mode: ViewMode::Player,
            input_mode: InputMode::Normal,
            scroll_offset: 0,
            cursor: 0,
            filtered_indices: Vec::new(),
            current: 0,
            sources,
            shuffle: false,
            pre_shuffle_order: None,
            repeat_mode: RepeatMode::Off,
            enqueue_count: 0,
            status_message: None,
            notice_queue: std::collections::VecDeque::new(),
            status_routine: false,
            standing: None,
            status_hold: std::time::Duration::from_secs(2),
            metadata_cache,
            scan_handle: None,
            auto_sort_pending: false,
            auto_sort_unasked: false,
            library_tree_mode: false,
            library_tree: crate::library::LibraryTree::default(),
            tree_fold: crate::library::FoldState::default(),
            tree_rows: Vec::new(),
            tree_cursor: 0,
            tree_scroll: 0,
            tree_view_height: 0,
            tree_dirty: true,
            tree_scan_refreshed_at: None,
            tree_scan_was_running: false,
            eq_band: 0,
            tree_filter: String::new(),
            tree_pending_remove: None,
            removed_paths: std::collections::HashSet::new(),
            playlist_gen: 0,
            removed_current_next: None,
            terminal_resized: false,
            spectro_block_intact: false,
            last_viz_block: ratatui::layout::Rect::ZERO,
            lyrics: None,
            save_lyrics_lrc: false,
            lyrics_receiver: None,
            lyrics_line_seen: None,
            lyrics_unavailable: None,
            lyrics_source: None,
            too_small: false,
            esc_quit_until: None,
            dsd_notes_shown: Vec::new(),
            help_return: ViewMode::Player,
            news_scroll: 0,
            eq_return: ViewMode::Player,
            device_name: String::new(),
            hq_resampler: false,
            lyrics_offsets: Default::default(),
            rescan_receiver: None,
            rescan_quiet: None,
            source_receiver: None,
            picker_receiver: None,
            tree_gen: 0,
            tree_keep: None,
            recovery_retry_at: None,
            recovery_failures: 0,
            output_opened_at: None,
            lyrics_lookups: Default::default(),
            cover_misses: Default::default(),
            lyrics_scroll: 0,
            lyrics_step: 0,
            lyrics_wrap: None,
            lyrics_auto_scroll: true,
            lyrics_offset: 0.0,
            lyrics_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            tab: None,
            tab_path: None,
            tab_error: None,
            tab_audio: None,
            tab_sync: Default::default(),
            tab_map: None,
            // Loaded here, before anything can save over the file.
            tab_syncs: crate::tab_sync::SyncStore::load(),
            tab_names: false,
            tab_loop: Default::default(),
            tab_next_step: None,
            tab_receiver: None,
            tab_gen: 0,
            tab_onsets: None,
            tab_cleared: None,
            tab_beats: None,
            tab_corrections: None,
            tab_tracker: None,
            cover: None,
            cover_block_intact: false,
            cover_dirty_frame: true,
            cover_resize_pending: false,
            cover_receiver: None,
            os_art: false,
            art_url: None,
            cover_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cover_enabled: true,
            last_visible_rows: 20,
            dirty: true,
            save_defaults: false,
            save_defaults_asked: false,
            open_error: None,
            hits: Vec::new(),
            last_click: None,
            deferred_event: None,
            list_clicked: None,
            tree_clicked: None,
            pressed: std::collections::VecDeque::new(),
            docked: Vec::new(),
            library_auto_docked: false,
            library_auto_declined: false,
            library_auto_set_up: false,
            panel_recent: vec![ViewMode::Playlist, ViewMode::Lyrics, ViewMode::Tab],
            docked_shown: Vec::new(),
            eq_in_stack: false,
            hifi_meter: Default::default(),
            headroom_cache: Default::default(),
            eq_preset_names: Vec::new(),
            key_flash: None,
            floating_shown: None,
            frame_status: None,
            status_drawn_at: None,
            status_in_border: false,
            focus: ViewMode::Player,
            viz_drawn_at: None,
            viz_shown: true,
            images_withheld: Vec::new(),
        }
    }

    /// Show a status message for 2 s. The text is sanitised here, once for
    /// every caller: messages carry file names and error text, and a control
    /// character in a frame line adds an uncounted row (newline) or is
    /// executed by the terminal (ESC — a query's reply arrives on stdin as
    /// keystrokes).
    /// A routine message (a key's confirmation, "Sorted by tags"), up for 2 s.
    /// It does not replace a held notice that is still up: there is one
    /// status slot, and the folder auto-sort's message would otherwise wipe
    /// a notice meant to be read (exclusive mode falling back, a bad config
    /// colour) before the first frame is even drawn.
    pub fn set_status(&mut self, msg: String) {
        self.set_status_brief(msg, std::time::Duration::from_secs(2));
    }

    /// A routine message up for `hold` (`set_status`'s rule: a notice
    /// still up stays). For a note about something happening right now,
    /// such as an ASIO clock change, that must not outlive it.
    pub fn set_status_brief(&mut self, msg: String, hold: std::time::Duration) {
        // A message is a change on screen: a frame now, also from a worker.
        self.dirty = true;
        if !self.notice_up() {
            self.set_status_for(msg, hold);
            self.status_routine = true;
        }
    }

    /// A notice (not a routine message) is on screen and has time left.
    fn notice_up(&self) -> bool {
        !self.status_routine && matches!(self.status_message, Some((_, when)) if when.elapsed() < self.status_hold)
    }

    /// A status message that stays up for `hold` — for notices that matter
    /// more than a key's confirmation (e.g. exclusive mode falling back).
    pub fn set_status_for(&mut self, msg: String, hold: std::time::Duration) {
        // A message is a change on screen: a frame now, also from a worker.
        self.dirty = true;
        self.status_message = Some((crate::ansi::sanitize_display(&msg), Instant::now()));
        self.status_hold = hold;
        self.status_routine = false;
    }

    /// What is so until it is taken back (a server that is away), shown
    /// whenever no other message is up.
    pub fn set_standing(&mut self, msg: Option<String>) {
        self.standing = msg.map(|m| crate::ansi::sanitize_display(&m));
        self.dirty = true;
    }

    /// A notice that must be read but must not wipe another one still up:
    /// it waits its turn. Startup produces several at once (a skipped source,
    /// a config problem, a device warning, exclusive mode refused …) and the
    /// first audio notice lands on the first frame; with one slot, each
    /// replaced the last and only the final one was ever seen.
    pub fn queue_notice(&mut self, msg: String, hold: std::time::Duration) {
        // A message is a change on screen: a frame now, also from a worker.
        self.dirty = true;
        // No size limit needed: repeats are dropped, and only a handful of
        // kinds exist. A queued notice can show late (behind a 10 s startup
        // one); each names what it is about (a file, the device), so it
        // still reads right after the track has changed.
        if self.notice_up() || !self.notice_queue.is_empty() {
            let msg = crate::ansi::sanitize_display(&msg);
            let shown = matches!(&self.status_message, Some((m, _)) if *m == msg);
            if !shown && !self.notice_queue.iter().any(|(m, _)| *m == msg) {
                self.notice_queue.push_back((msg, hold));
            }
        } else {
            self.set_status_for(msg, hold);
        }
    }

    /// No message is up or waiting.
    pub fn status_idle(&self) -> bool {
        self.notice_queue.is_empty() && !matches!(self.status_message, Some((_, when)) if when.elapsed() < self.status_hold)
    }

    /// The notice with `part` in it is over, if it is the one up: what happens
    /// next can be said.
    pub fn end_notice(&mut self, part: &str) {
        if matches!(&self.status_message, Some((m, _)) if m.contains(part)) {
            self.status_message = None;
            self.dirty = true;
        }
    }

    /// A notice the frame just drawn did not show (HiFi's status row is off
    /// a short window): its time starts again, so it runs only while it can
    /// be read — it ran out unseen. A routine message just goes.
    pub fn hold_unseen_notice(&mut self) {
        if !self.status_routine {
            if let Some((_, when)) = &mut self.status_message {
                *when = Instant::now();
            }
        }
    }

    /// The status message up now (advancing the notice queue when it is
    /// over: read once a frame, by `ui::draw`). Not cut here: where it is
    /// drawn cuts it to its row (`ui::draw_status_line`, `border_status`);
    /// cutting here too asked the terminal its size every frame, and could
    /// cut to another width than the frame's during a resize.
    pub fn active_status(&mut self) -> Option<String> {
        if let Some((ref msg, when)) = self.status_message {
            if when.elapsed() < self.status_hold {
                return Some(msg.clone());
            }
            self.status_message = None;
        }
        // The next waiting notice, timed from now (when it first shows).
        if let Some((msg, hold)) = self.notice_queue.pop_front() {
            self.set_status_for(msg, hold);
            return self.active_status();
        }
        self.standing.clone()
    }
}

#[cfg(test)]
mod state_tests {
    #[test]
    fn a_lost_stream_says_why_once() {
        let st = PlayerState::new();
        st.lose_stream(StreamLoss::AsioReset);
        assert!(st.stream_error.load(Ordering::Relaxed));
        assert_eq!(st.take_stream_loss(), "ASIO reset request");
        assert_eq!(st.take_stream_loss(), "unknown", "taken once");
        st.lose_stream(StreamLoss::HomeBack);
        assert_eq!(st.take_stream_loss(), "exclusive device back");
        st.lose_stream(StreamLoss::StreamInvalidated);
        assert!(st.stream_loss_is(StreamLoss::StreamInvalidated), "looked at…");
        assert_eq!(st.take_stream_loss(), "stream invalidated", "…and still there to take");
        st.lose_stream(StreamLoss::Stalled);
        assert_eq!(st.take_stream_loss(), "stream stalled", "the last variant has its name");
    }

    #[test]
    fn the_ring_holds_four_seconds_up_to_a_cap() {
        assert_eq!(ring_capacity(48_000, 2), 384_000);
        assert_eq!(ring_capacity(44_100, 6), 1_058_400);
        // Native DSD512 runs its ring at 1.41 MHz: 4 s was 45 MB.
        assert_eq!(ring_capacity(1_411_200, 2), RING_MAX_SAMPLES);
        let six = ring_capacity(192_000, 6);
        assert!(six <= RING_MAX_SAMPLES && six.is_multiple_of(6) && six > RING_MAX_SAMPLES - 6, "whole frames: {six}");
    }

    #[test]
    fn the_raw_peaks_keep_the_loudest_until_taken() {
        let st = PlayerState::new();
        st.note_raw_peaks(0.5, 0.2);
        st.note_raw_peaks(0.3, 0.9);
        assert_eq!(st.take_raw_peaks(), (0.5, 0.9), "two analyser calls between reads");
        assert_eq!(st.take_raw_peaks(), (0.0, 0.0), "taken");
    }

    use super::*;

    #[test]
    fn the_viz_ring_holds_a_frame_of_audio_at_any_rate_and_frame_rate() {
        for rate in [44_100, 48_000, 96_000, 192_000, 384_000] {
            let frame = rate as usize * 2 / VIZ_FPS_RANGE.0 as usize;
            assert!(viz_capacity_for(rate) >= frame * 2, "{rate} Hz at {} fps", VIZ_FPS_RANGE.0);
        }
        assert!(viz_capacity_for(8_000) >= VIZ_BUFFER_SIZE);
    }

    /// The DAC unplugged within 5 s of its open: the retry played on the
    /// default output under "retrying in 1 s", the move never said.
    #[test]
    fn a_retry_that_moves_the_output_says_so() {
        use std::time::Duration;
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.set_status_for("the output stopped, retrying in 1 s".into(), Duration::from_secs(3));
        ui.end_notice("the output stopped");
        ui.set_status("output moved to Sonar".into());
        assert_eq!(ui.active_status().as_deref(), Some("output moved to Sonar"));
        // Any other notice stays up.
        ui.set_status_for("KA17 is gone".into(), Duration::from_secs(3));
        ui.end_notice("the output stopped");
        ui.set_status("output moved to Sonar".into());
        assert_eq!(ui.active_status().as_deref(), Some("KA17 is gone"));
    }

    /// Keet started with its server off: both are said in the same moment.
    #[test]
    fn a_lost_server_does_not_wipe_that_the_list_was_not_updated() {
        use std::time::Duration;
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.queue_notice("list not updated".into(), Duration::from_secs(5));
        ui.set_standing(Some("home unreachable, retrying in 1 s".into()));
        assert_eq!(ui.active_status().as_deref(), Some("list not updated"));
        ui.end_notice("list");
        assert_eq!(ui.active_status().as_deref(), Some("home unreachable, retrying in 1 s"));
        // A key is answered meanwhile: for the whole outage nothing was.
        ui.set_status("Repeat ALL".into());
        assert_eq!(ui.active_status().as_deref(), Some("Repeat ALL"));
        ui.end_notice("Repeat");
        assert_eq!(ui.active_status().as_deref(), Some("home unreachable, retrying in 1 s"));
        ui.set_standing(None);
        assert_eq!(ui.active_status(), None);
    }

    #[test]
    fn a_routine_message_does_not_wipe_a_notice_meant_to_be_read() {
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.set_status_for("exclusive mode unavailable".into(), std::time::Duration::from_secs(10));
        ui.set_status("Sorted by tags".into());
        assert_eq!(ui.active_status().as_deref(), Some("exclusive mode unavailable"));
        // Another held notice still replaces it, and routine ones replace routine ones.
        ui.set_status_for("output moved".into(), std::time::Duration::from_secs(5));
        assert_eq!(ui.active_status().as_deref(), Some("output moved"));
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.set_status("Shuffle ON".into());
        ui.set_status("Shuffle OFF".into());
        assert_eq!(ui.active_status().as_deref(), Some("Shuffle OFF"));
    }

    #[test]
    fn a_brief_message_does_not_wipe_a_notice_and_goes_in_its_own_time() {
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.set_status_for("Speakers is back: exclusive mode".into(), std::time::Duration::from_secs(4));
        ui.set_status_brief("ASIO: switching to 44100 Hz".into(), std::time::Duration::from_secs(1));
        assert_eq!(ui.active_status().as_deref(), Some("Speakers is back: exclusive mode"));
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.set_status_brief("ASIO: switching to 44100 Hz".into(), std::time::Duration::from_secs(1));
        assert_eq!(ui.active_status().as_deref(), Some("ASIO: switching to 44100 Hz"));
        ui.status_message = Some(("ASIO: switching to 44100 Hz".into(), Instant::now() - std::time::Duration::from_millis(1_100)));
        assert_eq!(ui.active_status(), None, "gone after its own hold, not set_status's 2 s");
    }

    #[test]
    fn startup_notices_wait_their_turn_instead_of_replacing_each_other() {
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.queue_notice("skipped /x".into(), std::time::Duration::from_secs(10));
        ui.queue_notice("exclusive mode off".into(), std::time::Duration::from_millis(1));
        ui.queue_notice("exclusive mode off".into(), std::time::Duration::from_millis(1));
        assert_eq!(ui.active_status().as_deref(), Some("skipped /x"), "the first stays up");
        assert_eq!(ui.notice_queue.len(), 1, "the same notice is queued once");
        // The first one's time runs out: the next shows, timed from then.
        ui.status_message = Some(("skipped /x".into(), Instant::now() - std::time::Duration::from_secs(11)));
        assert_eq!(ui.active_status().as_deref(), Some("exclusive mode off"));
        assert!(ui.notice_queue.is_empty());
        // A short notice is still a notice: the next one waits for it, and
        // a routine message does not replace it.
        let mut ui = UiState::new(Vec::new(), crate::metadata::MetadataCache::new(0));
        ui.queue_notice("short".into(), std::time::Duration::from_secs(1));
        ui.queue_notice("next".into(), std::time::Duration::from_secs(5));
        ui.set_status("Shuffle ON".into());
        assert_eq!(ui.active_status().as_deref(), Some("short"));
        assert_eq!(ui.notice_queue.len(), 1);
    }

    #[test]
    fn rate_caps_predict_what_a_switch_can_reach() {
        let dac = RateCaps { ranges: vec![(44_100, 44_100), (48_000, 192_000)], ..Default::default() };
        assert_eq!(dac.resolve(96_000, 44_100), 96_000, "supported rate switches");
        // Too high for the device: the whole-number ratio (2:1), not the max.
        assert_eq!(dac.resolve(352_800, 48_000), 176_400, "352.8k -> 176.4k, not 192k");
        let only48 = RateCaps { ranges: vec![(48_000, 48_000)], ..Default::default() };
        assert_eq!(only48.resolve(44_100, 48_000), 48_000, "unsupported rate: no switch");
        let bt = RateCaps { fixed: true, ..Default::default() };
        assert_eq!(bt.resolve(44_100, 48_000), 48_000, "Bluetooth never switches");
    }

    #[test]
    fn an_unsupported_rate_resolves_the_same_way_whatever_played_before() {
        // Intel HDA as ALSA lists it: 48/96/192 only. A 44.1 kHz track used to
        // stay at whatever rate the device last had — 48 until a 96 kHz track
        // came along, then 96 for good. The answer must not depend on history.
        let hda = RateCaps {
            ranges: vec![(48_000, 48_000), (96_000, 96_000), (192_000, 192_000)],
            ..Default::default()
        };
        for current in [48_000, 96_000, 192_000] {
            assert_eq!(hda.resolve(44_100, current), 48_000, "44.1k from {current}");
            assert_eq!(hda.resolve(88_200, current), 96_000, "88.2k from {current}");
            assert_eq!(hda.resolve(48_000, current), 48_000);
        }
        // A family multiple beats the next rate up: 22.05k -> 44.1k (2:1).
        let dac = RateCaps { ranges: vec![(44_100, 44_100), (48_000, 48_000)], ..Default::default() };
        assert_eq!(dac.resolve(22_050, 48_000), 44_100);
        // Nothing at or above: the highest the device has.
        assert_eq!(dac.resolve(384_000, 44_100), 48_000);
    }

    #[test]
    fn a_driver_that_keeps_its_clock_is_believed_once() {
        // Another program holds the Scarlett at 88.2k; a 44.1k track asked
        // for 44.1k and the stream runs at 88.2k.
        let st = PlayerState::new();
        *st.exclusive_caps.lock().unwrap() =
            Some(RateCaps { ranges: vec![(44_100, 192_000)], ..Default::default() });
        st.output_rate.store(44_100, Ordering::Relaxed);
        assert!(st.driver_kept_rate(44_100, 88_200).is_some(), "said the first time");
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 88_200, "the clock and verdict go by the real rate");
        // The next track at 96k, or another at 44.1k: no switch predicted,
        // so no drain and rebuild at every track boundary.
        assert_eq!(st.exclusive_target_rate(96_000, 88_200), 88_200);
        assert_eq!(st.exclusive_target_rate(44_100, 88_200), 88_200);
        assert!(st.driver_kept_rate(96_000, 88_200).is_none(), "said once");
        // A rate the driver did reach changes nothing.
        let st = PlayerState::new();
        assert!(st.driver_kept_rate(96_000, 96_000).is_none());
        assert!(st.exclusive_caps.lock().unwrap().is_none());
    }

    #[test]
    fn unknown_rate_caps_do_not_block_a_switch() {
        // A failed capability probe must not read as "only the current rate":
        // with no caps, the requested rate goes through (the switch itself
        // then verifies it with the device).
        let st = PlayerState::new();
        assert_eq!(st.exclusive_target_rate(96_000, 48_000), 96_000);
        *st.exclusive_caps.lock().unwrap() =
            Some(RateCaps { ranges: vec![(44_100, 192_000)], ..Default::default() });
        assert_eq!(st.exclusive_target_rate(96_000, 48_000), 96_000);
    }

    #[test]
    fn status_messages_cannot_carry_terminal_escapes() {
        // Status text includes file names (a failed open shows the path). A
        // name holding ESC [6n made the terminal answer on stdin — where the
        // reply is read as keystrokes.
        let mut ui = UiState::new(vec![], crate::metadata::MetadataCache::new(0));
        ui.set_status("Skip: /music/evil\x1B[6n.mp3: not found".to_string());
        assert!(!ui.active_status().unwrap().contains('\x1B'));
        ui.set_status_for("bad\nname".to_string(), std::time::Duration::from_secs(5));
        assert!(!ui.active_status().unwrap().contains('\n'));
    }

    #[test]
    fn a_driver_offering_one_rate_is_reported_as_locked() {
        // Focusrite's WASAPI driver (and NVIDIA HDMI) accept exclusive mode
        // only at the rate set in their control panel: say so, since every
        // other rate is resampled.
        let one = RateCaps { ranges: vec![(96_000, 96_000)], ..Default::default() };
        assert_eq!(one.locked_rate(), Some(96_000));
        let many = RateCaps { ranges: vec![(44_100, 44_100), (96_000, 96_000)], ..Default::default() };
        assert_eq!(many.locked_rate(), None);
        let span = RateCaps { ranges: vec![(44_100, 192_000)], ..Default::default() };
        assert_eq!(span.locked_rate(), None);
        // Unknown and forced (Bluetooth) are not a driver lock worth a message.
        assert_eq!(RateCaps::default().locked_rate(), None);
        assert_eq!(RateCaps { fixed: true, ..one }.locked_rate(), None);
    }

    fn pick(index: usize) -> Pick {
        Pick { index, track: std::path::PathBuf::from(format!("/t/{index}.flac")).into(), gen: 0 }
    }

    fn details(sample_rate: u64, total_samples: u64) -> TrackDetails {
        TrackDetails { sample_rate, total_samples, dsd_rate: 0, channels: 2, bits_per_sample: 16, rg_gain_db: 0.0 }
    }

    #[test]
    fn a_track_queued_with_nothing_ahead_is_published_at_once() {
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.queue_track_start(pick(0), details(44_100, 441_000), false, 0, 0);
        assert_eq!(st.sample_rate.load(Ordering::Relaxed), 44_100);
        assert!(st.track_info_ready.load(Ordering::Relaxed));
        assert_eq!(st.track_transition_count.load(Ordering::Acquire), 0, "a first track is not announced");
    }

    #[test]
    fn nothing_is_promoted_before_its_frame() {
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.samples_played.store(96_000, Ordering::Relaxed); // 2 s into the shown track
        st.queue_track_start(pick(1), details(96_000, 9_600), true, 24_000, 0); // starts 0.5 s from now
        assert!(!st.promote_due());
        assert_eq!(st.time_secs(), 2.0, "the shown track's clock runs on");
        st.samples_played.fetch_add(24_000, Ordering::Relaxed);
        assert!(st.promote_due());
        assert_eq!(st.sample_rate.load(Ordering::Relaxed), 96_000);
        assert_eq!(st.time_secs(), 0.0);
        assert_eq!(st.track_transition_count.load(Ordering::Acquire), 1);
        assert_eq!(st.reported_pick().unwrap().index, 1);
    }

    #[test]
    fn a_drain_drops_what_was_pending() {
        let st = PlayerState::new();
        st.queue_track_start(pick(1), details(44_100, 1), true, 24_000, 0);
        st.reset_consumer_counter.store(true, Ordering::Release);
        assert!(st.take_drain_request(|| ()));
        st.samples_played.fetch_add(48_000, Ordering::Relaxed);
        assert!(!st.promote_due(), "its audio was discarded: never shown");
        assert!(st.pending_track().is_none());
    }

    #[test]
    fn one_announced_track_is_promoted_per_call() {
        let st = PlayerState::new();
        st.queue_track_start(pick(1), details(44_100, 1), true, 100, 0);
        st.queue_track_start(pick(2), details(44_100, 1), true, 200, 0);
        st.samples_played.fetch_add(1_000, Ordering::Relaxed);
        assert!(st.promote_due());
        assert_eq!(st.reported_pick().unwrap().index, 1);
        assert_eq!(st.samples_played.load(Ordering::Relaxed), 900, "1000 heard, 100 of them the last track's");
        assert!(st.promote_due());
        assert_eq!(st.reported_pick().unwrap().index, 2);
        assert_eq!(st.samples_played.load(Ordering::Relaxed), 800, "the second was rebased with the first: 100 more of track 1");
    }

    #[test]
    fn a_reopen_starts_at_its_target() {
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.queue_track_start(pick(0), details(48_000, 480_000), false, 0, 48_000 * 3);
        assert_eq!(st.time_secs(), 3.0);
    }

    #[test]
    fn the_next_start_is_known_and_a_chained_link_grows_the_pending_track() {
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.queue_track_start(pick(0), details(48_000, 1_000), false, 0, 0);
        st.queue_track_start(pick(1), details(48_000, 1_000), true, 24_000, 0);
        assert_eq!(st.next_start_in(), Some(std::time::Duration::from_millis(500)));
        st.grow_track_total(500);
        assert_eq!(st.total_samples.load(Ordering::Relaxed), 1_000, "the shown track is not the one that grew");
        st.samples_played.fetch_add(24_000, Ordering::Relaxed);
        assert!(st.promote_due());
        assert_eq!(st.total_samples.load(Ordering::Relaxed), 1_500);
        st.grow_track_total(500);
        assert_eq!(st.total_samples.load(Ordering::Relaxed), 2_000, "nothing pending: the shown track grows");
        assert_eq!(st.next_start_in(), None);
    }

    #[test]
    fn a_track_queued_before_a_late_drain_survives_it() {
        // A reopen whose drain the callback has not taken yet (it missed
        // await_consumer_drain's bound): what was pending is stale, and the
        // reopened track starts right after the drain. Queued behind the stale
        // ones, it went with them when the drain came.
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.queue_track_start(pick(0), details(48_000, 1_000), false, 0, 0);
        st.queue_track_start(pick(1), details(48_000, 1_000), true, 24_000, 0);
        st.reset_consumer_counter.store(true, Ordering::Release);
        st.queue_track_start(pick(2), details(48_000, 1_000), true, 30_000, 0);
        assert!(st.take_drain_request(|| ()));
        assert_eq!(st.reported_pick().map(|p| p.index), Some(2), "shown once the drain is due");
        assert!(st.pending_track().is_none());
    }

    #[test]
    fn a_still_clock_wakes_nobody_for_the_next_start() {
        // Paused (or held, or a dead stream) 3 ms before the next track: the
        // gap never shrinks, and waking at it spun the loop for the whole pause.
        let st = PlayerState::new();
        st.output_rate.store(48_000, Ordering::Relaxed);
        st.queue_track_start(pick(0), details(48_000, 1_000), false, 0, 0);
        st.queue_track_start(pick(1), details(48_000, 1_000), true, 144, 0);
        assert!(st.next_start_in().is_some());
        st.paused.store(true, Ordering::Relaxed);
        assert_eq!(st.next_start_in(), None, "paused");
        st.paused.store(false, Ordering::Relaxed);
        st.buffering.store(true, Ordering::Relaxed);
        assert_eq!(st.next_start_in(), None, "buffering");
        st.buffering.store(false, Ordering::Relaxed);
        st.stream_error.store(true, Ordering::Relaxed);
        assert_eq!(st.next_start_in(), None, "no stream");
    }

    /// `↑` and a clock change: main waits a moment for another `↑`, which
    /// would leave the track before its output opened.
    #[test]
    fn an_output_switch_waits_a_moment_after_the_last_next() {
        let st = PlayerState::new();
        let now = std::time::Instant::now();
        assert_eq!(st.skip_settles_in(now), None, "nobody pressed it: switch at once");
        st.next();
        let now = std::time::Instant::now();
        let left = st.skip_settles_in(now).expect("just pressed");
        assert!(left <= SKIP_SETTLE, "{left:?}");
        assert!(st.skip_settles_in(now + SKIP_SETTLE / 2).is_some_and(|l| l < left), "it runs down");
        assert_eq!(st.skip_settles_in(now + SKIP_SETTLE), None, "over");
        // Taken (the track was left): the wait is for the one after it.
        assert!(st.take_skip_next());
        assert!(st.skip_settles_in(now).is_some());
    }

    /// Two quick `↓` were two clock changes as two `↑` were. A jump names
    /// its track: nothing to wait for.
    #[test]
    fn an_output_switch_waits_a_moment_after_a_skip_back_too() {
        let st = PlayerState::new();
        st.jump_to(3);
        assert_eq!(st.skip_settles_in(std::time::Instant::now()), None, "a jump switches at once");
        st.prev();
        let now = std::time::Instant::now();
        assert!(st.skip_settles_in(now).is_some(), "the first of two presses opened the output");
        assert_eq!(st.skip_settles_in(now + SKIP_SETTLE), None, "over");
    }

    /// A rate change asked for just before `↓` or a jump is not the new
    /// producer's: taken as its own, main joined it while it played on, and
    /// the screen and every key, `q` too, froze for good.
    #[test]
    fn nothing_the_last_producer_left_is_the_next_ones() {
        let st = PlayerState::new();
        st.rate_change_needed.store(true, Ordering::Relaxed);
        st.shown_track_unplayable.store(true, Ordering::Relaxed);
        st.set_server_lost(pick(0), 1.0);
        st.ask_next(pick(0));
        st.forget_last_producer();
        assert!(!st.rate_change_needed.load(Ordering::Relaxed), "the rate change went with its producer");
        assert!(!st.shown_track_unplayable.load(Ordering::Relaxed));
        assert!(!st.server_lost_pending());
        assert!(st.next_question().is_none());
    }

    #[test]
    fn a_track_not_open_yet_has_no_format_and_no_time() {
        // A track other than the one on screen is about to open (a jump, the
        // repeat-all wrap): nothing of the last one may be shown with it.
        let st = PlayerState::new();
        st.sample_rate.store(88_200, Ordering::Relaxed);
        st.output_rate.store(88_200, Ordering::Relaxed);
        st.total_samples.store(88_200 * 3, Ordering::Relaxed);
        st.samples_played.store(88_200 * 3, Ordering::Relaxed);
        st.queue_track_start(pick(1), details(88_200, 1), true, 4_410, 0);
        st.dsd_rate.store(2_822_400, Ordering::Relaxed);
        assert!(st.track_format_known());
        st.forget_track_format();
        assert!(!st.track_format_known());
        assert_eq!((st.time_secs(), st.total_secs()), (0.0, 0.0));
        assert_eq!(st.dsd_rate.load(Ordering::Relaxed), 0);
        assert_eq!(st.output_rate.load(Ordering::Relaxed), 88_200, "the output is the device's, not the track's");
        assert!(st.pending_track().is_none(), "nor a track queued after it");
    }

    #[test]
        fn seek_requests_accumulate_until_taken() {
        // Two quick ←/→ presses inside one producer-loop iteration (~20 ms when
        // the ring is full) must both apply. A plain store made the second
        // press overwrite the first: +10 then +10 seeked only 10 s.
        let s = PlayerState::new();
        s.seek(10);
        s.seek(10);
        s.seek(-5);
        assert_eq!(s.take_seek(), 15.0, "seeks must accumulate, not overwrite");
        assert_eq!(s.take_seek(), 0.0, "take_seek must consume the request");
    }

    #[test]
    fn parametric_band_nudges_step_mark_custom_and_signal() {
        use crate::eq::{BandType, EQ_FREQS, EQ_FREQ_STEP, EQ_Q, EQ_Q_STEP};
        let s = PlayerState::new();
        assert!(!s.is_eq_custom());

        // Type cycles forward and wraps; marks custom + signals the producer.
        assert_eq!(s.cycle_eq_type(3, 1), BandType::LowShelf);
        assert!(s.is_eq_custom() && s.take_eq_changed());
        assert_eq!(s.cycle_eq_type(3, -1), BandType::Peak);
        assert_eq!(s.cycle_eq_type(3, -1), BandType::HighCut);

        // Q steps by √2 and clamps at the range ends.
        let q1 = s.nudge_eq_q(0, 1);
        assert!((q1 - EQ_Q * EQ_Q_STEP).abs() < 1e-3, "one step up from default: {q1}");
        for _ in 0..20 {
            s.nudge_eq_q(0, 1);
        }
        assert_eq!(s.eq_bands_array()[0].q, crate::eq::EQ_Q_MAX, "Q clamps high");

        // Freq steps by ⅓ octave and clamps.
        let f1 = s.nudge_eq_freq(5, 1);
        assert!((f1 - EQ_FREQS[5] * EQ_FREQ_STEP).abs() < 1.0, "⅓ octave up from 1k: {f1}");
        for _ in 0..60 {
            s.nudge_eq_freq(5, -1);
        }
        assert_eq!(s.eq_bands_array()[5].freq, crate::eq::EQ_FREQ_MIN, "freq clamps low");

        // Reset restores the slot's graphic default entirely.
        s.nudge_eq_gain(5, 4.0);
        s.reset_eq_band(5);
        let b = s.eq_bands_array()[5];
        assert_eq!(b.kind, BandType::Peak);
        assert_eq!(b.freq, EQ_FREQS[5]);
        assert_eq!(b.gain, 0.0);
        assert_eq!(b.q, EQ_Q);

        // Out-of-range band indices are ignored, not a panic.
        s.cycle_eq_type(99, 1);
        s.nudge_eq_q(99, 1);
        s.nudge_eq_freq(99, 1);
        s.reset_eq_band(99);
    }

    /// The tap writes stereo frames: an odd ring split one at 22.05 kHz, and
    /// left and right swapped in the meters.
    #[test]
    fn the_viz_ring_holds_whole_stereo_frames() {
        for rate in [22_050, 44_100, 48_000, 176_400] {
            assert_eq!(viz_capacity_for(rate) % 2, 0, "{rate} Hz");
        }
    }

    #[test]
    fn a_drain_is_confirmed_once_it_is_done() {
        // The producer pushes the new audio as soon as the request is gone.
        let st = PlayerState::new();
        st.reset_consumer_counter.store(true, Ordering::Release);
        assert!(st.take_drain_request(|| assert!(st.reset_consumer_counter.load(Ordering::Acquire))));
        assert!(!st.reset_consumer_counter.load(Ordering::Acquire));
        assert!(!st.take_drain_request(|| panic!("asked once")));
    }
}
