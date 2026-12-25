//! DSD: the DSF and DFF readers (`dsf`, `dff`), registered in Keet's probe
//! (`codecs`), and the shared reader behind them.
//!
//! Packet layout, which the DSD decoder relies on: **planar bytes, MSB-first
//! in time** — a packet holds `n` bytes of channel 0, then `n` of channel 1,
//! …; each byte is 8 DSD samples, the earliest in bit 7. `packet.dur` is
//! `n * 8` DSD samples. DSF's LSB-first bytes are bit-reversed here.

pub mod convert;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // the ALSA DSD output's
pub mod native_pack;
pub mod decoder;
pub mod dff;
mod filters_generated;
pub mod dsf;

use std::io::{Seek, SeekFrom};

use symphonia::core::codecs::audio::{AudioCodecId, AudioCodecParameters};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::common::FourCc;
use symphonia::core::errors::{Error, Result, SeekErrorKind};
use symphonia::core::formats::{FormatInfo, SeekTo, SeekedTo, Track};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadBytes};
use symphonia::core::meta::MetadataLog;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, TimeBase, Timestamp};

/// Keet's codec id for DSD (1-bit) audio.
pub const CODEC_DSD: AudioCodecId = AudioCodecId::new(FourCc::new(*b"DSD "));

/// Bytes per channel in one packet.
const PACKET_BYTES: usize = 4096;
/// The largest DSF block size accepted.
const MAX_BLOCK: u32 = 1 << 20;
/// The largest ID3 tag read (a cover is in it).
pub(crate) const MAX_ID3: u64 = 16 << 20;
/// The most channels accepted (SACD multichannel is 6).
pub const MAX_CHANNELS: u32 = 6;

/// A DSD rate Keet plays: 64, 128, 256 or 512 times 44.1 or 48 kHz.
pub fn is_dsd_rate(rate: u32) -> bool {
    [44_100u32, 48_000].iter().any(|base| [64u32, 128, 256, 512].iter().any(|m| base * m == rate))
}

/// How the audio bytes are laid out in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interleave {
    /// DSF: `block` bytes of channel 0, then of channel 1, …; LSB-first.
    Block { block: u32 },
    /// DFF: one byte per channel in turn; MSB-first.
    Byte,
}

/// What a header says, checked: where the audio is and how it is laid out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub channels: u32,
    /// Four channels are L R C LFE (DSF's channel type 5), not quad.
    pub centre_bass: bool,
    pub rate: u32,
    /// DSD samples per channel.
    pub samples: u64,
    pub data_start: u64,
    /// Bytes of audio data in the file (padding included).
    pub data_len: u64,
    pub interleave: Interleave,
}

impl Layout {
    /// Refuse what cannot be played or does not fit the file.
    pub(crate) fn check(&self, file_len: Option<u64>, what: &str) -> Result<()> {
        if self.channels == 0 || self.channels > MAX_CHANNELS {
            return refuse(&format!("{what}: {} channels (1–{MAX_CHANNELS} are played)", self.channels));
        }
        if !is_dsd_rate(self.rate) {
            return refuse(&format!("{what}: {} Hz is not a DSD rate", self.rate));
        }
        if let Interleave::Block { block } = self.interleave {
            if block == 0 || block > MAX_BLOCK {
                return refuse(&format!("{what}: block size {block}"));
            }
        }
        let needed = self.samples.div_ceil(8) * u64::from(self.channels);
        if self.samples == 0 || needed > self.data_len {
            return refuse(&format!("{what}: {} samples do not fit {} bytes of data", self.samples, self.data_len));
        }
        if let Some(len) = file_len {
            if self.data_start.checked_add(self.data_len).is_none_or(|end| end > len) {
                return refuse(&format!("{what}: the audio data runs past the end of the file"));
            }
        }
        Ok(())
    }
}

pub(crate) fn refuse<T>(why: &str) -> Result<T> {
    Err(Error::DecodeError(Box::leak(why.to_string().into_boxed_str())))
}

/// The reader both formats share once their header is read.
pub(crate) struct DsdReader<'s> {
    reader: MediaSourceStream<'s>,
    info: &'static FormatInfo,
    media_info: symphonia::core::formats::MediaInfo,
    tracks: Vec<Track>,
    metadata: MetadataLog,
    layout: Layout,
    /// Bytes per channel delivered so far (the next packet's start).
    pos: u64,
    /// Bytes per channel in the track (`samples / 8`, rounded up).
    total: u64,
    /// Scratch for one read.
    raw: Vec<u8>,
}

impl<'s> DsdReader<'s> {
    pub(crate) fn new(
        mut reader: MediaSourceStream<'s>,
        info: &'static FormatInfo,
        layout: Layout,
        mut metadata: MetadataLog,
        id3: Option<Vec<u8>>,
    ) -> Result<Self> {
        if let Some(bytes) = id3 {
            let mut side = Vec::new();
            let mut cursor = symphonia::core::io::BufReader::new(&bytes);
            if let Ok(rev) = symphonia::default::meta::embedded::riff::read_riff_id3_chunk(&mut cursor, &mut side) {
                metadata.push(rev);
            }
        }
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_DSD)
            .with_sample_rate(layout.rate)
            .with_bits_per_sample(1)
            .with_channels(dsd_channels(layout.channels, layout.centre_bass))
            .with_max_frames_per_packet(PACKET_BYTES as u64 * 8);
        let mut track = Track::new(0);
        track
            .with_codec_params(CodecParameters::Audio(params))
            .with_time_base(TimeBase::try_from_recip(layout.rate).ok_or(Error::DecodeError("dsd: rate 0"))?)
            .with_num_frames(layout.samples)
            .with_duration(Duration::new(layout.samples));
        go_to(&mut reader, layout.data_start)?;
        Ok(Self {
            reader,
            info,
            media_info: symphonia::core::formats::MediaInfo::from_track(&track),
            tracks: vec![track],
            metadata,
            total: layout.samples.div_ceil(8),
            layout,
            pos: 0,
            raw: Vec::new(),
        })
    }

    fn next(&mut self) -> Result<Option<Packet>> {
        if self.pos >= self.total {
            return Ok(None);
        }
        let ch = self.layout.channels as usize;
        let (n, planar) = match self.layout.interleave {
            Interleave::Block { block } => {
                let block = u64::from(block);
                // A packet is the rest of the current block group.
                let in_block = self.pos % block;
                let n = (block - in_block).min(self.total - self.pos) as usize;
                let group_start = self.layout.data_start + (self.pos - in_block) * ch as u64;
                let mut planar = vec![0u8; n * ch];
                for c in 0..ch {
                    let at = group_start + c as u64 * block + in_block;
                    go_to(&mut self.reader, at)?;
                    self.reader.read_buf_exact(&mut planar[c * n..(c + 1) * n])?;
                }
                for b in &mut planar {
                    *b = b.reverse_bits();
                }
                (n, planar)
            }
            Interleave::Byte => {
                let n = (PACKET_BYTES as u64).min(self.total - self.pos) as usize;
                self.raw.resize(n * ch, 0);
                go_to(&mut self.reader, self.layout.data_start + self.pos * ch as u64)?;
                self.reader.read_buf_exact(&mut self.raw)?;
                let mut planar = vec![0u8; n * ch];
                for (i, b) in self.raw.iter().enumerate() {
                    planar[(i % ch) * n + i / ch] = *b;
                }
                (n, planar)
            }
        };
        let pts = Timestamp::new((self.pos * 8) as i64);
        self.pos += n as u64;
        Ok(Some(Packet::new(0, pts, Duration::new(n as u64 * 8), planar)))
    }

    fn seek_to(&mut self, to: SeekTo) -> Result<SeekedTo> {
        let required = match to {
            SeekTo::Timestamp { ts, .. } => ts,
            SeekTo::Time { time, .. } => self.tracks[0]
                .time_base
                .and_then(|tb| tb.calc_timestamp(time))
                .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?,
        };
        let want = required.get();
        if want < 0 || want as u64 > self.layout.samples {
            return Err(Error::SeekError(SeekErrorKind::OutOfRange));
        }
        // To the byte holding the sample (8 a byte), or the one before it: a
        // DoP or native DSD frame is two, and half of one would be filled up.
        let at = (want as u64 / 8).min(self.total) & !1;
        if at < self.pos && !self.reader.is_seekable() {
            return Err(Error::SeekError(SeekErrorKind::ForwardOnly));
        }
        self.pos = at;
        Ok(SeekedTo { track_id: 0, required_ts: required, actual_ts: Timestamp::new((self.pos * 8) as i64) })
    }
}

/// Seek only when not there already: a seek throws the read buffer away. A
/// stream that cannot seek (a server that takes no ranges) reads on to `at`.
pub(crate) fn go_to(reader: &mut MediaSourceStream<'_>, at: u64) -> std::io::Result<()> {
    match at.checked_sub(reader.pos()) {
        Some(0) => Ok(()),
        Some(ahead) if !reader.is_seekable() => reader.ignore_bytes(ahead),
        _ => reader.seek(SeekFrom::Start(at)).map(drop),
    }
}

/// The channel set for `n` DSD channels (DSF/DFF order: L R, then C LFE Ls Rs).
/// Four are quad, or with `centre_bass` L R C LFE.
pub(crate) fn dsd_channels(n: u32, centre_bass: bool) -> symphonia::core::audio::Channels {
    use symphonia::core::audio::{Channels, Position};
    let positions = match n {
        1 => Position::FRONT_CENTER,
        2 => Position::FRONT_LEFT | Position::FRONT_RIGHT,
        3 => Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER,
        4 if centre_bass => Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER | Position::LFE1,
        4 => Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::REAR_LEFT | Position::REAR_RIGHT,
        5 => Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER | Position::REAR_LEFT | Position::REAR_RIGHT,
        _ => Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER | Position::LFE1 | Position::REAR_LEFT | Position::REAR_RIGHT,
    };
    Channels::Positioned(positions)
}

/// The native DSD sample formats ALSA offers (part 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeDsdFormat {
    U32Be,
    U32Le,
    U16Be,
    U16Le,
    U8,
    /// ASIO (Windows): one DSD byte per channel, planar, MSB first in time
    /// (`ASIOSTDSDInt8MSB1`); packed by `asio_logic`, never by ALSA's path.
    Asio8Msb,
    /// The same, LSB first in time (`ASIOSTDSDInt8LSB1`).
    Asio8Lsb,
}

/// One native DSD format a device offers, at its word rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeDsdCap {
    pub format: NativeDsdFormat,
    pub word_rate: u32,
}

impl NativeDsdFormat {
    /// DSD bits per channel in one word of this format.
    pub fn word_bits(self) -> u32 {
        match self {
            NativeDsdFormat::U32Be | NativeDsdFormat::U32Le => 32,
            NativeDsdFormat::U16Be | NativeDsdFormat::U16Le => 16,
            NativeDsdFormat::U8 | NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb => 8,
        }
    }
}

impl NativeDsdCap {
    /// The DSD bit rate this format and word rate carry: what the screen
    /// names a native stream by. Not the stream's rate × 16 — the mode is
    /// set before its stream opens, and the frame painted meanwhile still
    /// holds the old stream's rate (192 kHz read as "DSD64 · 3.0 MHz").
    pub fn bit_rate(self) -> u32 {
        self.word_rate * self.format.word_bits()
    }
}

/// How a track plays on the stream it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PlayMode {
    #[default]
    Pcm,
    Dop,
    NativeDsd(NativeDsdCap),
}

impl PlayMode {
    /// DSD bits reach the output untouched (DoP or native).
    pub fn is_payload(self) -> bool {
        !matches!(self, PlayMode::Pcm)
    }
}

/// The native format to send `dsd_rate` as: U32 (word rate `dsd_rate / 32`),
/// else U16 (`/ 16`), else U8 (`/ 8`), among those offered.
pub fn pick_native(caps: &[NativeDsdCap], dsd_rate: u32) -> Option<NativeDsdCap> {
    use NativeDsdFormat::*;
    let want = |f: NativeDsdFormat| match f {
        U32Be | U32Le => dsd_rate / 32,
        U16Be | U16Le => dsd_rate / 16,
        U8 | Asio8Msb | Asio8Lsb => dsd_rate / 8,
    };
    [U32Be, U32Le, U16Be, U16Le, U8, Asio8Msb, Asio8Lsb]
        .into_iter()
        .find_map(|f| caps.iter().copied().find(|c| c.format == f && c.word_rate == want(f)))
}

/// Why a DSD track plays converted in exclusive mode, for a notice: None
/// when it does not convert, or in shared mode (where converting is all
/// there is).
#[allow(clippy::too_many_arguments)]
pub fn pcm_reason(
    dsd_rate: u32,
    channels: usize,
    exclusive: bool,
    dop_device: bool,
    asio_device: bool,
    caps: Option<&crate::state::RateCaps>,
    mode: PlayMode,
) -> Option<String> {
    if !exclusive || mode.is_payload() {
        return None;
    }
    if channels != 2 {
        return Some("multichannel DSD is converted to PCM (DoP is stereo)".into());
    }
    if asio_device && !dop_device {
        return Some(format!("DSD converted to PCM: the ASIO driver offers no {}", decoder::dsd_label(dsd_rate)));
    }
    if !dop_device {
        return Some("DSD converted to PCM: for native DSD, add this DAC to dop_devices in config.json (or use --dop)".into());
    }
    let Some(caps) = caps else {
        return Some("DSD converted to PCM: this DAC's rates could not be read".into());
    };
    let label = decoder::dsd_label(dsd_rate);
    let dop = dsd_rate / 16;
    (!caps.offers(dop)).then(|| {
        if caps.max < dop {
            format!("{label} is above the DoP rates this DAC takes: converting")
        } else {
            format!("{label}'s DoP rate ({} kHz) is not one this DAC takes: converting", f64::from(dop) / 1000.0)
        }
    })
}

/// DSD64 to DSD512 in both rate families.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DSD_RATES: [u32; 8] = [2_822_400, 3_072_000, 5_644_800, 6_144_000, 11_289_600, 12_288_000, 22_579_200, 24_576_000];

/// Every native format and word rate `offers(format, word_rate)` accepts,
/// for the DSD rates Keet plays (the probe behind it is ALSA's on Linux).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn native_caps_from(offers: impl Fn(NativeDsdFormat, u32) -> bool) -> Vec<NativeDsdCap> {
    use NativeDsdFormat::*;
    let mut caps = Vec::new();
    for format in [U32Be, U32Le, U16Be, U16Le, U8] {
        for word_rate in DSD_RATES.map(|r| r / format.word_bits()) {
            if offers(format, word_rate) {
                caps.push(NativeDsdCap { format, word_rate });
            }
        }
    }
    caps
}

/// The rate a DSD track opens the output at, and how it plays: native when
/// the device offers it and the track is stereo; else DoP — exclusive mode, a
/// device the user said takes DoP, stereo, and the DoP rate (`dsd_rate / 16`) among the device's
/// exclusive rates (unknown rates: no DoP); else PCM at `pcm`. Whether the
/// opened stream really runs at that rate with ≥ 24 exact bits is checked
/// after the open (`after_failed_open`).
#[allow(clippy::too_many_arguments)]
pub fn choose(
    dsd_rate: u32,
    channels: usize,
    exclusive: bool,
    dop_device: bool,
    caps: Option<&crate::state::RateCaps>,
    native: &[NativeDsdCap],
    pcm: u32,
) -> (u32, PlayMode) {
    // Payload streams are stereo (their ring, the native outputs): a mono or
    // surround file's interleave would play as noise.
    if exclusive && channels == 2 {
        if let Some(n) = pick_native(native, dsd_rate) {
            // The stream's rate is the payload's (every clock in Keet counts
            // payload frames); the device opens at `n.word_rate`.
            return (dsd_rate / 16, PlayMode::NativeDsd(n));
        }
        let dop = dsd_rate / 16;
        if dop_device && caps.is_some_and(|c| c.offers(dop)) {
            return (dop, PlayMode::Dop);
        }
    }
    (pcm, PlayMode::Pcm)
}

/// The device named `device` takes DoP per `dop_devices` (matched like
/// `--device`: exact, then a part of the name, any case).
pub fn dop_matches(dop_devices: &[String], device: &str) -> bool {
    let dev = device.trim().to_lowercase();
    !dev.is_empty()
        && dop_devices.iter().any(|n| {
            let n = n.trim().to_lowercase();
            !n.is_empty() && (n == dev || dev.contains(&n))
        })
}

/// Whether a stream in `mode` can only be opened by an ASIO driver.
pub fn needs_asio(mode: PlayMode) -> bool {
    use NativeDsdFormat::{Asio8Lsb, Asio8Msb};
    matches!(mode, PlayMode::NativeDsd(NativeDsdCap { format: Asio8Msb | Asio8Lsb, .. }))
}

/// A DoP/native open that did what DSD needs: the stream runs at exactly
/// `target`, with at least 24 exact bits (fewer would cut the markers or
/// the DSD bits; 0 = unknown, never trusted). PCM opens always pass.
pub fn dsd_open_ok(mode: PlayMode, opened_rate: Option<u32>, target: u32, exact_bits: u32) -> bool {
    !mode.is_payload()
        || (opened_rate == Some(target) && (matches!(mode, PlayMode::NativeDsd(_)) || exact_bits >= 24))
}


/// One `FormatReader` impl for both formats' wrapper types.
macro_rules! delegate_reader {
    ($t:ident) => {
        impl symphonia::core::formats::FormatReader for $t<'_> {
            fn format_info(&self) -> &symphonia::core::formats::FormatInfo {
                self.0.info
            }
            fn media_info(&self) -> &symphonia::core::formats::MediaInfo {
                &self.0.media_info
            }
            fn metadata(&mut self) -> symphonia::core::meta::Metadata<'_> {
                self.0.metadata.metadata()
            }
            fn seek(
                &mut self,
                _mode: symphonia::core::formats::SeekMode,
                to: symphonia::core::formats::SeekTo,
            ) -> symphonia::core::errors::Result<symphonia::core::formats::SeekedTo> {
                self.0.seek_to(to)
            }
            fn tracks(&self) -> &[symphonia::core::formats::Track] {
                &self.0.tracks
            }
            fn next_packet(&mut self) -> symphonia::core::errors::Result<Option<symphonia::core::packet::Packet>> {
                self.0.next()
            }
            fn into_inner<'s>(self: Box<Self>) -> symphonia::core::io::MediaSourceStream<'s>
            where
                Self: 's,
            {
                self.0.reader
            }
        }
    };
}
pub(crate) use delegate_reader;

#[cfg(test)]
mod choose_tests {
    use super::*;
    use crate::state::RateCaps;

    fn caps(rates: &[u32]) -> RateCaps {
        RateCaps { ranges: rates.iter().map(|&r| (r, r)).collect(), max: rates.iter().copied().max().unwrap_or(0), ..Default::default() }
    }

    #[test]
    fn dop_only_for_a_dop_device_in_exclusive_mode() {
        let c = caps(&[44_100, 88_200, 176_400, 352_800]);
        assert_eq!(choose(2_822_400, 2, true, false, Some(&c), &[], 88_200), (88_200, PlayMode::Pcm));
        assert_eq!(choose(2_822_400, 2, false, true, Some(&c), &[], 88_200), (88_200, PlayMode::Pcm));
        assert_eq!(choose(2_822_400, 2, true, true, Some(&c), &[], 88_200), (176_400, PlayMode::Dop));
    }

    #[test]
    fn dop_needs_the_rate() {
        let c = caps(&[44_100, 176_400, 352_800]);
        assert_eq!(choose(11_289_600, 2, true, true, Some(&c), &[], 88_200).1, PlayMode::Pcm, "705.6k not offered");
        assert_eq!(choose(2_822_400, 2, true, true, None, &[], 88_200).1, PlayMode::Pcm, "unknown rates");
    }

    #[test]
    fn multichannel_dsd_is_never_dop() {
        let c = caps(&[176_400]);
        assert_eq!(choose(2_822_400, 6, true, true, Some(&c), &[], 88_200).1, PlayMode::Pcm);
    }

    #[test]
    fn pick_native_prefers_wider_words() {
        use NativeDsdFormat::*;
        let cap = |format, word_rate| NativeDsdCap { format, word_rate };
        let all = [cap(U8, 352_800), cap(U16Le, 176_400), cap(U32Le, 88_200)];
        assert_eq!(pick_native(&all, 2_822_400), Some(cap(U32Le, 88_200)));
        assert_eq!(pick_native(&all[..2], 2_822_400), Some(cap(U16Le, 176_400)));
        assert_eq!(pick_native(&all[..1], 2_822_400), Some(cap(U8, 352_800)));
        assert_eq!(pick_native(&all, 5_644_800), None, "DSD128 is not offered at those word rates");
        assert_eq!(pick_native(&[], 2_822_400), None);
    }

    #[test]
    fn native_caps_are_every_offered_format_and_rate() {
        use NativeDsdFormat::*;
        // A device with DSD_U32_LE up to 352.8 kHz words (DSD512 is 705.6k).
        let caps = native_caps_from(|f, r| f == U32Le && r <= 384_000);
        assert!(caps.contains(&NativeDsdCap { format: U32Le, word_rate: 88_200 }));
        assert!(caps.contains(&NativeDsdCap { format: U32Le, word_rate: 352_800 }));
        assert!(!caps.iter().any(|c| c.word_rate == 705_600 || c.format != U32Le));
        assert_eq!(pick_native(&caps, 11_289_600).map(|c| c.word_rate), Some(352_800));
        assert!(native_caps_from(|_, _| false).is_empty());
    }

    #[test]
    fn a_converted_track_says_why() {
        let c = caps(&[176_400, 352_800, 705_600]);
        let pcm = PlayMode::Pcm;
        let why = |rate, ch, dop| pcm_reason(rate, ch, true, dop, false, Some(&c), pcm);
        assert_eq!(
            why(2_822_400, 2, false).as_deref(),
            Some("DSD converted to PCM: for native DSD, add this DAC to dop_devices in config.json (or use --dop)")
        );
        assert_eq!(
            why(22_579_200, 2, true).as_deref(),
            Some("DSD512 is above the DoP rates this DAC takes: converting")
        );
        assert_eq!(why(2_822_400, 6, true).as_deref(), Some("multichannel DSD is converted to PCM (DoP is stereo)"));
        assert_eq!(pcm_reason(2_822_400, 2, true, true, false, Some(&c), PlayMode::Dop), None, "not converted");
        assert_eq!(pcm_reason(2_822_400, 2, false, false, false, Some(&c), pcm), None, "shared mode converts by design");
        assert_eq!(
            pcm_reason(2_822_400, 2, true, true, false, None, pcm).as_deref(),
            Some("DSD converted to PCM: this DAC's rates could not be read"),
        );
    }

    #[test]
    fn native_wins_over_dop() {
        let c = caps(&[176_400]);
        let n = NativeDsdCap { format: NativeDsdFormat::U32Be, word_rate: 88_200 };
        // The stream runs at the payload rate (DSD / 16); only the device
        // opens at the word rate.
        assert_eq!(choose(2_822_400, 2, true, true, Some(&c), &[n], 88_200), (176_400, PlayMode::NativeDsd(n)));
        assert!(dsd_open_ok(PlayMode::NativeDsd(n), Some(176_400), 176_400, 0), "native needs no PCM bit depth");
        assert!(!dsd_open_ok(PlayMode::NativeDsd(n), Some(88_200), 176_400, 32));
        assert_eq!(choose(2_822_400, 2, false, true, Some(&c), &[n], 88_200).1, PlayMode::Pcm, "native is exclusive too");
    }

    #[test]
    fn dop_devices_match_like_device() {
        let list = vec!["FIIO KA17".to_string()];
        assert!(dop_matches(&list, "FIIO KA17"));
        assert!(dop_matches(&list, "fiio ka17, USB Audio"));
        assert!(!dop_matches(&list, "MacBook Pro Speakers"));
        assert!(!dop_matches(&[String::new()], "anything"), "an empty entry matches nothing");
    }

    #[test]
    fn a_dop_open_needs_the_rate_and_24_bits() {
        assert!(dsd_open_ok(PlayMode::Dop, Some(176_400), 176_400, 24));
        assert!(!dsd_open_ok(PlayMode::Dop, Some(176_400), 176_400, 16), "16-bit format");
        assert!(!dsd_open_ok(PlayMode::Dop, Some(176_400), 176_400, 0), "unknown depth");
        assert!(!dsd_open_ok(PlayMode::Dop, Some(88_200), 176_400, 24), "another rate");
        assert!(!dsd_open_ok(PlayMode::Dop, None, 176_400, 24), "the open failed");
        assert!(dsd_open_ok(PlayMode::Pcm, None, 176_400, 0));
    }


    #[test]
    fn asio_dsd_is_picked_at_its_byte_rate() {
        let c = NativeDsdCap { format: NativeDsdFormat::Asio8Msb, word_rate: 22_579_200 / 8 };
        assert_eq!(pick_native(&[c], 22_579_200), Some(c)); // DSD512
        assert_eq!(pick_native(&[c], 11_289_600), None);
    }

    #[test]
    fn an_asio_device_without_dsd_at_the_rate_says_so() {
        let c = caps(&[44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000]);
        assert_eq!(
            pcm_reason(22_579_200, 2, true, false, true, Some(&c), PlayMode::Pcm).as_deref(),
            Some("DSD converted to PCM: the ASIO driver offers no DSD512")
        );
        assert_eq!(pcm_reason(22_579_200, 2, false, false, true, Some(&c), PlayMode::Pcm), None, "shared mode");
    }

    #[test]
    fn a_native_cap_knows_the_dsd_rate_it_carries() {
        use NativeDsdFormat::*;
        let dsd64 = 2_822_400;
        for (format, word_rate) in [(Asio8Msb, dsd64 / 8), (Asio8Lsb, dsd64 / 8), (U8, dsd64 / 8), (U16Le, dsd64 / 16), (U16Be, dsd64 / 16), (U32Le, dsd64 / 32), (U32Be, dsd64 / 32)] {
            assert_eq!(NativeDsdCap { format, word_rate }.bit_rate(), dsd64, "{format:?}");
        }
        // Every cap the probe lists names the DSD rate it was listed for.
        let caps = native_caps_from(|_, _| true);
        assert!(caps.iter().all(|c| DSD_RATES.contains(&c.bit_rate())), "{caps:?}");
    }

    /// The ring and both native outputs are stereo: any other DSD file is
    /// converted. Its interleave played as stereo payload is noise.
    #[test]
    fn native_dsd_is_stereo_only() {
        let caps = [NativeDsdCap { format: NativeDsdFormat::U32Le, word_rate: 88_200 }];
        assert_eq!(choose(2_822_400, 2, true, false, None, &caps, 88_200).1, PlayMode::NativeDsd(caps[0]), "stereo: native");
        for ch in [1, 6] {
            assert_eq!(choose(2_822_400, ch, true, false, None, &caps, 88_200).1, PlayMode::Pcm, "{ch} channels");
        }
    }

    /// After ASIO gave way to WASAPI, native DSD in ASIO's formats was opened
    /// there and played as PCM: hiss.
    #[test]
    fn asio_dsd_formats_open_only_through_asio() {
        use super::{needs_asio, NativeDsdCap, NativeDsdFormat::*, PlayMode};
        let native = |format| PlayMode::NativeDsd(NativeDsdCap { format, word_rate: 88_200 });
        for f in [Asio8Msb, Asio8Lsb] {
            assert!(needs_asio(native(f)), "{f:?}");
        }
        for f in [U32Be, U32Le, U16Be, U16Le, U8] {
            assert!(!needs_asio(native(f)), "{f:?}: ALSA's");
        }
        assert!(!needs_asio(PlayMode::Pcm) && !needs_asio(PlayMode::Dop));
    }
}

/// A format whose reader panics, as symphonia's do on some malformed files
/// (built on `DsdReader` only for its reader methods).
#[cfg(test)]
pub(crate) mod crasher {
    use symphonia::core::errors::Result;
    use symphonia::core::formats::probe::{ProbeDataMatchSpec, ProbeFormatData, ProbeableFormat, Score, Scoreable};
    use symphonia::core::formats::{FormatInfo, FormatOptions, FormatReader};
    use symphonia::core::io::{MediaSourceStream, ScopedStream};

    pub(crate) const FILE: &[u8] = b"KEETCRSH and nothing else of use, long enough for the probe to look at";

    /// Never made: the probe panics first.
    pub struct Crasher<'s>(#[allow(dead_code)] super::DsdReader<'s>);
    super::delegate_reader!(Crasher);

    const INFO: FormatInfo = FormatInfo {
        format: symphonia::core::formats::FormatId::new(symphonia::core::common::FourCc::new(*b"crsh")),
        short_name: "crsh",
        long_name: "a crashing reader",
    };

    impl Scoreable for Crasher<'_> {
        fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
            Ok(Score::Supported(255))
        }
    }

    impl ProbeableFormat<'_> for Crasher<'_> {
        fn try_probe_new(_mss: MediaSourceStream<'_>, _opts: FormatOptions) -> Result<Box<dyn FormatReader + '_>> {
            panic!("malformed")
        }

        fn probe_data() -> &'static [ProbeFormatData] {
            &[ProbeFormatData {
                spec: ProbeDataMatchSpec { extensions: &[], mime_types: &[], markers: &[b"KEETCRSH"] },
                info: INFO,
            }]
        }
    }
}
