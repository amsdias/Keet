//! ASIO decisions that never touch a driver: which driver plays a device,
//! how samples are laid out for it, what a driver message means. Built and
//! tested on every platform; the driver itself is `asio_sys`/`asio_out`
//! (Windows).
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

/// Whether a device plays through ASIO, and through which driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsioChoice {
    /// Not named in `asio_devices`, and no `--asio`.
    NotAsio,
    /// The installed driver to load.
    Driver(String),
    /// Named (by `entry`, or by `--asio` when None) but no installed driver
    /// matches: the notice lists `drivers`.
    NoDriver { entry: Option<String>, drivers: Vec<String> },
}

/// The driver for `device`. An `asio_devices` entry that names the device
/// (as `dop_devices` does) names a driver too, or the driver is the one
/// sharing the most words with the device ("FIIO KA17" is played by "FiiO ASIO
/// Driver"); `--asio` alone takes the only driver, else that one.
pub fn driver_for(entries: &[String], flag: bool, device: &str, drivers: &[String]) -> AsioChoice {
    let entry = entries.iter().find(|e| crate::dsd::dop_matches(std::slice::from_ref(*e), device));
    let key = match (entry, flag) {
        (Some(e), _) => e.trim().to_string(),
        (None, true) if drivers.len() == 1 => return AsioChoice::Driver(drivers[0].clone()),
        (None, true) => return by_shared_words(device, drivers),
        (None, false) => return AsioChoice::NotAsio,
    };
    let lower = key.to_lowercase();
    let found = drivers
        .iter()
        .filter(|d| crate::dsd::dop_matches(std::slice::from_ref(&key), d))
        // An exact name first, else the shortest: "FiiO ASIO Driver" before
        // "FiiO ASIO Driver (legacy)".
        .min_by_key(|d| (d.trim().to_lowercase() != lower, d.len()));
    if let Some(d) = found {
        return AsioChoice::Driver(d.clone());
    }
    match by_shared_words(device, drivers) {
        AsioChoice::NoDriver { drivers, .. } => AsioChoice::NoDriver { entry: entry.cloned(), drivers },
        driver => driver,
    }
}

/// Words any device or driver has in its name: they say nothing of whose it is.
const COMMON_WORDS: [&str; 9] = ["usb", "audio", "asio", "driver", "device", "speakers", "headphones", "output", "digital"];

/// The driver sharing the most words with the device name (Windows names
/// endpoints "Speakers (FiiO KA17)", so any word counts, not the first, but
/// `COMMON_WORDS`: "USB Audio Device" took Focusrite's), the shortest on a
/// tie; none shared, no driver.
fn by_shared_words(device: &str, drivers: &[String]) -> AsioChoice {
    let words = |t: &str| -> Vec<String> {
        t.split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 3)
            .map(str::to_lowercase)
            .filter(|w| !COMMON_WORDS.contains(&w.as_str()))
            .collect()
    };
    let dev = words(device);
    let shared = |d: &String| words(d).iter().filter(|w| dev.contains(w)).count();
    match drivers.iter().filter(|d| shared(d) > 0).max_by_key(|d| (shared(d), std::cmp::Reverse(d.len()))) {
        Some(d) => AsioChoice::Driver(d.clone()),
        None => AsioChoice::NoDriver { entry: None, drivers: drivers.to_vec() },
    }
}

/// ASIO sample types (`ASIOSampleType`, asio.h, SDK 2.3.3).
pub const ST_INT16_LSB: i32 = 16;
pub const ST_INT24_LSB: i32 = 17;
pub const ST_INT32_LSB: i32 = 18;
pub const ST_FLOAT32_LSB: i32 = 19;
pub const ST_DSD_INT8_LSB1: i32 = 32;
pub const ST_DSD_INT8_MSB1: i32 = 33;

/// The PCM layouts Keet sends exactly (little-endian, MSB-aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmKind {
    Int16,
    Int24,
    Int32,
    Float32,
}

impl PcmKind {
    pub fn bytes(self) -> usize {
        match self {
            PcmKind::Int16 => 2,
            PcmKind::Int24 => 3,
            PcmKind::Int32 | PcmKind::Float32 => 4,
        }
    }

    /// Bits that reach the DAC exactly (a 32-bit float carries 24).
    pub fn exact_bits(self) -> u16 {
        match self {
            PcmKind::Int16 => 16,
            PcmKind::Int24 | PcmKind::Float32 => 24,
            PcmKind::Int32 => 32,
        }
    }
}

/// The layout for a driver's sample type, or why Keet will not use it.
pub fn pcm_kind(sample_type: i32) -> Result<PcmKind, String> {
    match sample_type {
        ST_INT16_LSB => Ok(PcmKind::Int16),
        ST_INT24_LSB => Ok(PcmKind::Int24),
        ST_INT32_LSB => Ok(PcmKind::Int32),
        ST_FLOAT32_LSB => Ok(PcmKind::Float32),
        t => {
            let what = match t {
                0..=15 => "big-endian",
                24..=27 => "32-bit LSB-aligned",
                _ => "unknown",
            };
            Err(format!("the driver's sample format {t} ({what}) is not supported"))
        }
    }
}

/// Interleaved integer samples (the renderer's convention: a 24-bit sample
/// is `v << 8`) into one little-endian buffer per channel. Stops at the
/// shortest buffer.
pub fn pack_planar_i32(interleaved: &[i32], channels: usize, kind: PcmKind, outs: &mut [&mut [u8]]) {
    let n = kind.bytes();
    for (c, out) in outs.iter_mut().enumerate().take(channels) {
        for (frame, o) in interleaved.chunks_exact(channels).zip(out.chunks_exact_mut(n)) {
            let s = if kind == PcmKind::Int16 { i32::from(crate::audio::round_to_i16(frame[c])) << 16 } else { frame[c] };
            let b = s.to_le_bytes();
            // The top `n` bytes: MSB-aligned, as the renderer produced them.
            o.copy_from_slice(&b[4 - n..]);
        }
    }
}

/// Interleaved floats into one little-endian `f32` buffer per channel.
pub fn pack_planar_f32(interleaved: &[f32], channels: usize, outs: &mut [&mut [u8]]) {
    for (c, out) in outs.iter_mut().enumerate().take(channels) {
        for (frame, o) in interleaved.chunks_exact(channels).zip(out.as_chunks_mut::<4>().0) {
            *o = frame[c].to_le_bytes();
        }
    }
}

/// A driver's DSD sample type as Keet's native format.
pub fn dsd_format(sample_type: i32) -> Option<crate::dsd::NativeDsdFormat> {
    match sample_type {
        ST_DSD_INT8_MSB1 => Some(crate::dsd::NativeDsdFormat::Asio8Msb),
        ST_DSD_INT8_LSB1 => Some(crate::dsd::NativeDsdFormat::Asio8Lsb),
        _ => None,
    }
}

/// The rate an ASIO driver is set to in DSD mode: the DSD bit rate
/// (2 822 400 for DSD64), from the cap's byte rate.
pub fn dsd_driver_rate(word_rate: u32) -> f64 {
    f64::from(word_rate) * 8.0
}

/// What ASIO's buffer size counts in DSD mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DsdBufferUnit {
    Bits,
    // The other reading of the SDK: kept so a driver that proves it is one line.
    #[allow(dead_code)]
    Bytes,
}

/// Per the ASIO SDK's DSD note; confirm on the FiiO KA17 (Angelo) and change here only.
pub const DSD_BUFFER_UNIT: DsdBufferUnit = DsdBufferUnit::Bits;

/// Bytes per channel in one buffer half of `size` (the driver's count).
pub fn dsd_buffer_bytes(size: i32, unit: DsdBufferUnit) -> usize {
    let size = usize::try_from(size).unwrap_or(0);
    match unit {
        DsdBufferUnit::Bits => size / 8,
        DsdBufferUnit::Bytes => size,
    }
}

/// Payload frames (16 DSD bits per channel, `integer / 2^23`, earlier bits
/// first) into one byte buffer per channel, two bytes a frame; `Asio8Lsb`
/// reverses each byte's bits. Returns the frames packed.
pub fn pack_dsd_planar(
    payload: &[f32],
    channels: usize,
    format: crate::dsd::NativeDsdFormat,
    outs: &mut [&mut [u8]],
) -> usize {
    let ch = channels.max(1);
    let lsb = format == crate::dsd::NativeDsdFormat::Asio8Lsb;
    let room = outs.iter().take(ch).map(|o| o.len() / 2).min().unwrap_or(0);
    let frames = (payload.len() / ch).min(room);
    for (c, out) in outs.iter_mut().enumerate().take(ch) {
        for (f, o) in out.as_chunks_mut::<2>().0.iter_mut().take(frames).enumerate() {
            let b = ((payload[f * ch + c] * 8_388_608.0) as u32 as u16).to_be_bytes();
            *o = if lsb { b.map(u8::reverse_bits) } else { b };
        }
    }
    frames
}

// asioMessage selectors (asio.h).
pub const SELECTOR_SUPPORTED: i32 = 1;
pub const ENGINE_VERSION: i32 = 2;
pub const RESET_REQUEST: i32 = 3;
pub const BUFFER_SIZE_CHANGE: i32 = 4;
pub const RESYNC_REQUEST: i32 = 5;
pub const LATENCIES_CHANGED: i32 = 6;
pub const SUPPORTS_TIME_INFO: i32 = 7;
pub const OVERLOAD: i32 = 15;

/// What a driver's `asioMessage` calls for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageAction {
    /// Answer with this value.
    Reply(i32),
    /// The driver needs a fresh stream (reset, new buffer size): recovery reopens it.
    StreamError,
    /// A dropout the driver noticed: counted, nothing reopened.
    Xrun,
}

/// The host's answer to one driver message.
pub fn on_message(selector: i32, value: i32) -> MessageAction {
    use MessageAction::*;
    match selector {
        SELECTOR_SUPPORTED => Reply(i32::from(matches!(value, 1..=7 | OVERLOAD))),
        ENGINE_VERSION => Reply(2),
        RESET_REQUEST | BUFFER_SIZE_CHANGE => StreamError,
        RESYNC_REQUEST | OVERLOAD => Xrun,
        LATENCIES_CHANGED | SUPPORTS_TIME_INFO => Reply(1),
        _ => Reply(0),
    }
}

/// `--list-devices --verbose`: what one driver offers, on one line
/// ("ASIO driver: FiiO ASIO Driver · 2 outputs · 32-bit · 44.1k–768k · DSD64–DSD512").
pub fn report_line(name: &str, outputs: i32, bits: u32, rates: &[u32], dsd_rates: &[u32]) -> String {
    let khz = |r: u32| format!("{}k", f64::from(r) / 1000.0);
    let span = |v: &[u32], f: &dyn Fn(u32) -> String| match (v.iter().min(), v.iter().max()) {
        (Some(&lo), Some(&hi)) if lo == hi => f(lo),
        (Some(&lo), Some(&hi)) => format!("{}–{}", f(lo), f(hi)),
        _ => String::new(),
    };
    let pcm = if rates.is_empty() { "no rates".to_string() } else { span(rates, &khz) };
    let dsd = if dsd_rates.is_empty() { "no DSD".to_string() } else { span(dsd_rates, &crate::dsd::decoder::dsd_label) };
    format!("ASIO driver: {name} · {outputs} outputs · {bits}-bit · {pcm} · {dsd}")
}

/// What `rebuild_stream` does once an ASIO open has failed for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AfterFailedOpen {
    /// Let the driver go: WASAPI exclusive takes the device from here.
    pub release: bool,
    /// Open through WASAPI exclusive at once; else the error goes back to
    /// the caller (a refused native DSD open: the track converts to PCM).
    pub wasapi_now: bool,
}

/// After an ASIO open failed (tried twice for PCM, once for native DSD):
/// PCM goes on through WASAPI exclusive. Native DSD goes back to its caller,
/// which converts the track and opens again — through the same driver when
/// it only refused DSD, but not when it did not answer: that open would
/// queue behind the one still hanging on the driver thread.
pub fn after_failed_open(native_dsd: bool, no_answer: bool) -> AfterFailedOpen {
    AfterFailedOpen { release: !native_dsd || no_answer, wasapi_now: !native_dsd }
}

/// Whether `rebuild_stream` asks the driver for a stream again after
/// `tries` failed opens: PCM twice, native DSD once (refused, the track
/// converts), and never after no answer (it would queue behind the open
/// still hanging on the driver thread).
pub fn open_again(native_dsd: bool, tries: u32, no_answer: bool) -> bool {
    !no_answer && tries < if native_dsd { 1 } else { 2 }
}

/// How long a stream has gone without a buffer switch (the watchdog), all in
/// milliseconds from when it was made: since the last one (0: none yet), or
/// since the driver's `start` returned. Saturating: a switch can land between
/// the reads, newer than `now`.
pub fn silent_ms(now: u64, started: u64, last_switch: u64) -> u64 {
    now.saturating_sub(last_switch.max(started))
}

/// The clock a driver runs at for a stream of `rate` frames in `mode`:
/// the rate itself, or for native DSD (whose stream counts payload frames,
/// DSD/16) the DSD bit rate (`asio_out::open`'s rule).
pub fn driver_clock(mode: crate::dsd::PlayMode, rate: u32) -> u32 {
    use crate::dsd::{NativeDsdFormat, PlayMode};
    match mode {
        PlayMode::NativeDsd(c) if matches!(c.format, NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb) => {
            dsd_driver_rate(c.word_rate) as u32
        }
        _ => rate,
    }
}

/// The status line while an open moves the driver's clock from `clock`
/// (None: not known) to `next`; None when it stays.
pub fn switch_note(clock: Option<u32>, next: u32) -> Option<String> {
    if clock == Some(next) {
        return None;
    }
    let to = match next {
        n if n >= 2_822_400 && n % 44_100 == 0 => format!("DSD{}", n / 44_100),
        n if n >= 2_822_400 && n % 48_000 == 0 => format!("DSD{}", n / 48_000),
        n => format!("{n} Hz"),
    };
    Some(format!("ASIO: switching to {to}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn an_entry_names_both_the_device_and_the_driver() {
        let d = s(&["Focusrite USB ASIO", "FiiO ASIO Driver"]);
        assert_eq!(driver_for(&s(&["FiiO"]), false, "FiiO KA17", &d), AsioChoice::Driver("FiiO ASIO Driver".into()));
        assert_eq!(driver_for(&s(&["FiiO"]), false, "Speakers (Realtek)", &d), AsioChoice::NotAsio);
        assert_eq!(driver_for(&[], false, "FiiO KA17", &d), AsioChoice::NotAsio);
    }

    #[test]
    fn a_listed_device_without_a_driver_says_so() {
        let r = driver_for(&s(&["Topping"]), false, "Topping E30", &s(&["FiiO ASIO Driver"]));
        assert!(matches!(r, AsioChoice::NoDriver { entry: Some(e), .. } if e == "Topping"));
    }

    #[test]
    fn two_matching_drivers_pick_the_closest() {
        let d = s(&["FiiO ASIO Driver (legacy)", "FiiO ASIO Driver"]);
        assert_eq!(driver_for(&s(&["FiiO"]), false, "FiiO KA17", &d), AsioChoice::Driver("FiiO ASIO Driver".into()));
    }

    #[test]
    fn the_flag_finds_the_driver_from_the_device_name() {
        assert_eq!(driver_for(&[], true, "FiiO KA17", &s(&["ASIO4ALL v2"])), AsioChoice::Driver("ASIO4ALL v2".into()));
        assert_eq!(
            driver_for(&[], true, "Focusrite USB", &s(&["ASIO4ALL v2", "Focusrite USB ASIO"])),
            AsioChoice::Driver("Focusrite USB ASIO".into())
        );
        // Windows names endpoints "Speakers (FiiO KA17)": any word counts.
        assert_eq!(
            driver_for(&[], true, "Speakers (FiiO KA17)", &s(&["ASIO4ALL v2", "FiiO ASIO Driver"])),
            AsioChoice::Driver("FiiO ASIO Driver".into())
        );
        assert!(matches!(
            driver_for(&[], true, "Topping E30", &s(&["ASIO4ALL v2", "Focusrite USB ASIO"])),
            AsioChoice::NoDriver { entry: None, .. }
        ));
    }
    #[test]
    fn pcm_types_kept_and_refused() {
        assert_eq!(pcm_kind(16), Ok(PcmKind::Int16));
        assert_eq!(pcm_kind(17), Ok(PcmKind::Int24));
        assert_eq!(pcm_kind(18), Ok(PcmKind::Int32));
        assert_eq!(pcm_kind(19), Ok(PcmKind::Float32));
        for t in (0..=15).chain(20..=27) {
            let e = pcm_kind(t).unwrap_err();
            assert!(e.contains(&t.to_string()) && e.contains("not supported"), "{t}: {e}");
        }
        assert_eq!((PcmKind::Int16.bytes(), PcmKind::Int24.bytes(), PcmKind::Int32.bytes(), PcmKind::Float32.bytes()), (2, 3, 4, 4));
        assert_eq!((PcmKind::Int16.exact_bits(), PcmKind::Int24.exact_bits(), PcmKind::Int32.exact_bits(), PcmKind::Float32.exact_bits()), (16, 24, 32, 24));
    }

    #[test]
    fn integers_go_planar_in_each_width() {
        let x = [0x1234_5600, -0x100, 0x7FFF_FF00, i32::MIN];
        let (mut l, mut r) = ([0u8; 8], [0u8; 8]);
        pack_planar_i32(&x, 2, PcmKind::Int32, &mut [&mut l, &mut r]);
        assert_eq!(l, [0x00, 0x56, 0x34, 0x12, 0x00, 0xFF, 0xFF, 0x7F]);
        assert_eq!(r, [0x00, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x80]);
        let (mut l, mut r) = ([0u8; 6], [0u8; 6]);
        pack_planar_i32(&x, 2, PcmKind::Int24, &mut [&mut l, &mut r]);
        assert_eq!(l, [0x56, 0x34, 0x12, 0xFF, 0xFF, 0x7F]);
        let (mut l, mut r) = ([0u8; 4], [0u8; 4]);
        pack_planar_i32(&x, 2, PcmKind::Int16, &mut [&mut l, &mut r]);
        assert_eq!(l, [0x34, 0x12, 0xFF, 0x7F]);
        // Shorter buffers: stops, no panic.
        let (mut l, mut r) = ([0u8; 4], [0u8; 4]);
        pack_planar_i32(&x, 2, PcmKind::Int32, &mut [&mut l, &mut r]);
        assert_eq!(l, [0x00, 0x56, 0x34, 0x12]);
    }

    /// The time a driver spends in `createBuffers` and `start` is no silence:
    /// one that took over a second there was lost at once, and at every reopen.
    #[test]
    fn silence_counts_from_when_the_driver_has_started() {
        assert_eq!(silent_ms(1_300, 1_200, 0), 100, "a slow start, no switch yet");
        assert_eq!(silent_ms(2_300, 1_200, 0), 1_100, "started, and never called");
        assert_eq!(silent_ms(2_300, 1_200, 1_250), 1_050, "stopped calling");
        assert_eq!(silent_ms(1_300, 1_200, 700), 100, "called while it started");
        assert_eq!(silent_ms(500, 40, 501), 0, "a switch newer than now");
    }

    /// Cut off instead of rounded, 24-bit and processed audio got twice the
    /// error on a 16-bit driver, and all of it downwards.
    #[test]
    fn sixteen_bits_round_as_through_wasapi() {
        let x = [0x1234_7FFF, 0x1234_8000, -0x100, -0x8001, i32::MAX, i32::MIN, 0x5678_0000, 0];
        let (mut asio, mut wasapi) = ([0u8; 16], [0u8; 16]);
        pack_planar_i32(&x, 1, PcmKind::Int16, &mut [&mut asio]);
        crate::audio::pack_samples(&x, 16, 16, &mut wasapi);
        assert_eq!(asio, wasapi);
        assert_eq!(asio[..6], [0x34, 0x12, 0x35, 0x12, 0, 0]);
    }

    #[test]
    fn floats_go_planar_unchanged() {
        let (mut l, mut r) = ([0u8; 4], [0u8; 4]);
        pack_planar_f32(&[0.5, -0.25], 2, &mut [&mut l, &mut r]);
        assert_eq!((f32::from_le_bytes(l), f32::from_le_bytes(r)), (0.5, -0.25));
    }


    #[test]
    fn a_payload_frame_is_two_bytes_per_channel() {
        use crate::dsd::NativeDsdFormat;
        // L bits 0xA5C3, R bits 0x0F69 in one frame
        let p = [0xA5C3 as f32 / 8_388_608.0, 0x0F69 as f32 / 8_388_608.0];
        let (mut l, mut r) = ([0u8; 2], [0u8; 2]);
        assert_eq!(pack_dsd_planar(&p, 2, NativeDsdFormat::Asio8Msb, &mut [&mut l, &mut r]), 1);
        assert_eq!((l, r), ([0xA5, 0xC3], [0x0F, 0x69]));
        pack_dsd_planar(&p, 2, NativeDsdFormat::Asio8Lsb, &mut [&mut l, &mut r]);
        assert_eq!((l, r), ([0xA5, 0xC3], [0xF0, 0x96]));
        // Room for one frame of two: one packed.
        let two = [p[0], p[1], p[0], p[1]];
        assert_eq!(pack_dsd_planar(&two, 2, NativeDsdFormat::Asio8Msb, &mut [&mut l, &mut r]), 1);
    }

    #[test]
    fn dsd_rates_types_and_buffer_units() {
        use crate::dsd::NativeDsdFormat;
        assert_eq!(dsd_driver_rate(2_822_400 / 8), 2_822_400.0);
        assert_eq!(dsd_buffer_bytes(4096, DsdBufferUnit::Bits), 512);
        assert_eq!(dsd_buffer_bytes(4096, DsdBufferUnit::Bytes), 4096);
        assert_eq!(dsd_format(ST_DSD_INT8_MSB1), Some(NativeDsdFormat::Asio8Msb));
        assert_eq!(dsd_format(ST_DSD_INT8_LSB1), Some(NativeDsdFormat::Asio8Lsb));
        assert_eq!(dsd_format(ST_INT32_LSB), None);
    }

    #[test]
    fn driver_messages_get_their_answers() {
        use MessageAction::*;
        for v in [1, 2, 3, 4, 5, 6, 7, 15] {
            assert_eq!(on_message(1, v), Reply(1), "selector {v} supported");
        }
        assert_eq!(on_message(1, 8), Reply(0));
        assert_eq!(on_message(1, 99), Reply(0));
        assert_eq!(on_message(2, 0), Reply(2));
        assert_eq!(on_message(3, 0), StreamError);
        assert_eq!(on_message(4, 512), StreamError);
        assert_eq!(on_message(5, 0), Xrun);
        assert_eq!(on_message(6, 0), Reply(1));
        assert_eq!(on_message(7, 0), Reply(1));
        assert_eq!(on_message(15, 0), Xrun);
        assert_eq!(on_message(42, 0), Reply(0));
    }

    #[test]
    fn a_driver_reports_on_one_line() {
        let rates = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000];
        let dsd = [2_822_400, 5_644_800, 11_289_600, 22_579_200];
        assert_eq!(
            report_line("FiiO ASIO Driver", 2, 32, &rates, &dsd),
            "ASIO driver: FiiO ASIO Driver · 2 outputs · 32-bit · 44.1k–768k · DSD64–DSD512"
        );
        assert_eq!(
            report_line("Focusrite USB ASIO", 4, 24, &[48_000], &[]),
            "ASIO driver: Focusrite USB ASIO · 4 outputs · 24-bit · 48k · no DSD"
        );
    }

    #[test]
    fn a_driver_that_did_not_answer_is_let_go_even_for_dsd() {
        // PCM, refused or silent: WASAPI exclusive takes over at once.
        assert_eq!(after_failed_open(false, false), AfterFailedOpen { release: true, wasapi_now: true });
        assert_eq!(after_failed_open(false, true), AfterFailedOpen { release: true, wasapi_now: true });
        // Native DSD refused: the driver stays, and the track converts to PCM through it.
        assert_eq!(after_failed_open(true, false), AfterFailedOpen { release: false, wasapi_now: false });
        // Native DSD, no answer: the converted track must not queue behind the hung open.
        assert_eq!(after_failed_open(true, true), AfterFailedOpen { release: true, wasapi_now: false });
    }

    #[test]
    fn rebuild_asks_again_only_for_a_refused_pcm_open() {
        assert!(open_again(false, 1, false), "PCM: a second try");
        assert!(!open_again(false, 2, false), "PCM: two at most");
        assert!(!open_again(true, 1, false), "native DSD: once, then the track converts");
        assert!(!open_again(false, 1, true), "no answer: never queue behind it");
    }

    #[test]
    fn the_switch_note_names_the_clock_the_driver_moves_to() {
        use crate::dsd::{NativeDsdCap, NativeDsdFormat, PlayMode};
        let dsd64 = PlayMode::NativeDsd(NativeDsdCap { format: NativeDsdFormat::Asio8Msb, word_rate: 352_800 });
        assert_eq!(driver_clock(PlayMode::Pcm, 96_000), 96_000);
        assert_eq!(driver_clock(dsd64, 176_400), 2_822_400, "the DSD bit rate, not the payload rate");
        assert_eq!(switch_note(Some(44_100), 96_000).as_deref(), Some("ASIO: switching to 96000 Hz"));
        assert_eq!(switch_note(Some(96_000), 96_000), None);
        // PCM at 176.4k to DSD64: the stream's rate stays, the clock does not.
        assert_eq!(switch_note(Some(176_400), driver_clock(dsd64, 176_400)).as_deref(), Some("ASIO: switching to DSD64"));
        assert_eq!(switch_note(None, 48_000).as_deref(), Some("ASIO: switching to 48000 Hz"), "not known: it may switch");
    }

    /// The README's example: the entry names the device, the driver goes by
    /// the maker's name alone.
    #[test]
    fn an_entry_naming_only_the_device_finds_the_makers_driver() {
        let d = s(&["Focusrite USB ASIO", "FiiO ASIO Driver"]);
        assert_eq!(driver_for(&s(&["FIIO KA17"]), false, "Speakers (FIIO KA17)", &d), AsioChoice::Driver("FiiO ASIO Driver".into()));
    }

    /// "usb", "audio" and the like say nothing about whose driver it is.
    #[test]
    fn a_word_every_device_has_does_not_pick_a_driver() {
        let d = s(&["Focusrite USB ASIO", "FiiO ASIO Driver"]);
        assert!(matches!(driver_for(&[], true, "Speakers (USB Audio Device)", &d), AsioChoice::NoDriver { .. }));
    }
}
