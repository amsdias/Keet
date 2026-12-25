//! The signal path verdict: does exclusive mode deliver the file bit-perfect,
//! and if not, which stage changes the samples. The conditions are the ones
//! the `chain_tests::bit_perfect_*` tests pin (see CLAUDE.md, "Bit-Perfect
//! Output"); every theme shows the same verdict.

use std::sync::atomic::Ordering;

use crate::state::PlayerState;

/// Everything on the path from the file to the DAC that can alter a sample.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PathInputs {
    pub exclusive: bool,
    /// The output is lost (unplugged, being looked for): nothing plays.
    pub lost: bool,
    pub src_rate: u32,
    pub out_rate: u32,
    pub src_bits: u32,
    /// The DAC format's exact bits (0 = unknown).
    pub out_bits: u32,
    pub src_channels: u32,
    pub volume: u32,
    pub eq: bool,
    pub fx: bool,
    pub crossfeed: bool,
    /// The ReplayGain actually applied to this track (0 = none).
    pub rg_db: f32,
    pub balance: i32,
    pub crossfade_secs: u32,
    /// A DSD track, and how it plays (None for PCM).
    pub dsd: Option<DsdPath>,
    /// Discrete multichannel: the ring as wide as the file (no downmix;
    /// crossfeed and effects are not applied to it).
    pub wide: bool,
}

/// How a DSD track reaches the DAC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsdPath {
    /// DoP or native DSD: the bits untouched.
    Native,
    /// Converted to PCM (an alteration).
    ToPcm,
}

/// The track info's DSD part: `DSD64 · 2.8 MHz`, then how it plays.
pub fn dsd_info(dsd_rate: u32, mode: crate::dsd::PlayMode, pcm_rate: u32) -> String {
    use crate::dsd::{NativeDsdFormat, PlayMode};
    let path = match mode {
        PlayMode::Dop => "native DSD (DoP)".to_string(),
        PlayMode::NativeDsd(c) if matches!(c.format, NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb) => {
            "native DSD (ASIO)".to_string()
        }
        PlayMode::NativeDsd(_) => "native DSD (ALSA)".to_string(),
        PlayMode::Pcm => format!("→ PCM {} kHz", f64::from(pcm_rate) / 1000.0),
    };
    format!("{} · {} · {path}", crate::dsd::decoder::dsd_label(dsd_rate), dsd_mhz(dsd_rate))
}

/// A DSD bit rate as it is named. The 44.1k family doubles 2.8 MHz
/// (2.8, 5.6, 11.2, 22.4: DSD512 is "22.4 MHz", not its 22.58 cut or
/// rounded); the 48k family, one decimal cut (3.0, 6.1).
pub fn dsd_mhz(dsd_rate: u32) -> String {
    let tenths = if dsd_rate.is_multiple_of(44_100) {
        28 * crate::dsd::decoder::dsd_multiple(dsd_rate) / 64
    } else {
        dsd_rate / 100_000
    };
    format!("{}.{} MHz", tenths / 10, tenths % 10)
}

impl PathInputs {
    /// Read the live path. `fx_name`/`cf_name` are the active preset names
    /// ("None"/"Off" = bypassed), as every renderer already holds them.
    pub fn from_state(state: &PlayerState, fx_name: &str, cf_name: &str) -> Self {
        let eq = state.eq_preamp_db().abs() >= 0.01
            || state.eq_bands_array().iter().any(|b| b.is_effective());
        Self {
            exclusive: state.exclusive.load(Ordering::Relaxed),
            lost: state.stream_error.load(Ordering::Relaxed),
            src_rate: state.sample_rate.load(Ordering::Relaxed) as u32,
            out_rate: state.output_rate.load(Ordering::Relaxed) as u32,
            src_bits: state.bits_per_sample.load(Ordering::Relaxed) as u32,
            out_bits: state.output_bits.load(Ordering::Relaxed),
            src_channels: state.channels.load(Ordering::Relaxed) as u32,
            volume: state.volume.load(Ordering::Relaxed),
            eq,
            fx: fx_name != "None",
            crossfeed: cf_name != "Off",
            rg_db: state.rg_gain_db(),
            balance: state.balance_value(),
            crossfade_secs: state.crossfade_secs.load(Ordering::Relaxed),
            wide: state.ring_channels.load(Ordering::Relaxed) > 2,
            dsd: (state.dsd_rate.load(Ordering::Relaxed) > 0).then(|| {
                if state.stream_mode().is_payload() { DsdPath::Native } else { DsdPath::ToPcm }
            }),
        }
    }
}

/// What the screen says about the path.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Nothing to claim either way: shared mode (the system mixer owns the
    /// output), no track open yet (its format is not known), or the output
    /// lost.
    Shared,
    BitPerfect,
    /// Native DSD (DoP or ALSA): every stage is bypassed by construction.
    BitPerfectDsd,
    /// Exclusive mode, but these stages change the samples (in path order).
    Altered(Vec<String>),
}

fn khz(rate: u32) -> String {
    let k = rate as f32 / 1000.0;
    if k.fract() == 0.0 { format!("{k:.0}k") } else { format!("{k:.1}k") }
}

pub fn verdict(i: &PathInputs) -> Verdict {
    if !i.exclusive || i.lost || i.src_rate == 0 {
        return Verdict::Shared;
    }
    if i.dsd == Some(DsdPath::Native) {
        return Verdict::BitPerfectDsd;
    }
    let mut why = Vec::new();
    if i.dsd == Some(DsdPath::ToPcm) {
        why.push("DSD → PCM".to_string());
    }
    if i.src_channels > 2 && !i.wide {
        why.push("downmixed to stereo".to_string());
    }
    if i.src_rate != i.out_rate {
        why.push(format!("resampled {}→{}", khz(i.src_rate), khz(i.out_rate)));
    }
    if i.eq {
        why.push("EQ".to_string());
    }
    if i.fx && !i.wide {
        why.push("effects".to_string());
    }
    if i.rg_db.abs() >= 0.01 {
        why.push(format!("ReplayGain {:+.1} dB", i.rg_db));
    }
    if i.crossfeed && !i.wide {
        why.push("crossfeed".to_string());
    }
    if i.balance != 0 {
        why.push("balance".to_string());
    }
    if i.crossfade_secs > 0 && !i.wide {
        why.push(format!("crossfade {} s", i.crossfade_secs));
    }
    if i.volume != 100 {
        why.push(format!("volume {}%", i.volume));
    }
    // The f32 path is exact up to 24 bits; a 32-bit integer source loses its
    // low bits, and a DAC format narrower than the file drops them too.
    //
    // A 32-bit FLOAT source (float WAV) is also reported, deliberately: it
    // passes the f32 path untouched, but its values are not on any integer
    // grid (a float carries 24 significant bits at every level, so quiet
    // samples hold detail below a 24-bit DAC's last step), and every integer
    // DAC format rounds it. Only a float source into a float device format is
    // bit-perfect, and nothing here knows either side is float: `src_bits`
    // and `out_bits` are 32 and 24 for both kinds. Saying "bit-perfect" for
    // it would be wrong on every integer DAC, so the verdict stays
    // conservative until both formats are tracked.
    if i.src_bits > 24 {
        why.push(format!("{}-bit source", i.src_bits));
    } else if i.out_bits != 0 && i.out_bits < i.src_bits {
        why.push(format!("DAC {}-bit", i.out_bits));
    }
    if why.is_empty() { Verdict::BitPerfect } else { Verdict::Altered(why) }
}

/// The two halves of the line every theme draws: the verdict ("bit-perfect" /
/// "not bit-perfect") and the stages responsible. None in shared mode.
pub fn summary(v: &Verdict) -> Option<(bool, &'static str, &[String])> {
    match v {
        Verdict::Shared => None,
        Verdict::BitPerfect => Some((true, "✓ bit-perfect", &[])),
        Verdict::BitPerfectDsd => Some((true, "✓ bit-perfect · native DSD", &[])),
        Verdict::Altered(why) => Some((false, "▲ not bit-perfect", why)),
    }
}

/// The verdict as one line of at most `width` columns: the head, then as many
/// stages as fit, joined with `sep`. `ok` picks the colour. None in shared
/// mode, or when even the head does not fit (half a verdict misleads).
pub fn fitted(v: &Verdict, sep: &str, width: usize) -> Option<(bool, String)> {
    let (ok, head, why) = summary(v)?;
    if crate::ansi::visible_len(head) > width {
        return None;
    }
    let mut segments = vec![head.to_string()];
    segments.extend(why.iter().cloned());
    Some((ok, crate::ansi::fit_segments(&segments, sep, width)))
}

/// The channels as heard: "stereo", or for multichannel where they go —
/// "5.1 → 5.1" (discrete) or "5.1 → stereo" (downmixed).
pub fn channel_label(src: usize, ring: usize) -> String {
    let name = |n: usize| match n {
        1 => "mono".to_string(),
        2 => "stereo".to_string(),
        6 => "5.1".to_string(),
        7 => "6.1".to_string(),
        8 => "7.1".to_string(),
        n => format!("{n}ch"),
    };
    if src <= 2 { name(src) } else { format!("{} → {}", name(src), name(ring)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean() -> PathInputs {
        PathInputs {
            exclusive: true,
            src_rate: 96_000,
            out_rate: 96_000,
            src_bits: 24,
            out_bits: 24,
            src_channels: 2,
            volume: 100,
            ..Default::default()
        }
    }

    #[test]
    fn a_track_not_open_yet_claims_nothing() {
        // While a new track waits for its output (an ASIO clock change) its
        // format is not known: no verdict, rather than one about rate 0.
        let i = PathInputs { src_rate: 0, ..clean() };
        assert_eq!(summary(&verdict(&i)), None);
    }

    /// The 2.5 s in which exclusive mode looks for an unplugged device read
    /// "bit-perfect", with nothing playing.
    #[test]
    fn a_lost_output_claims_nothing() {
        assert_eq!(summary(&verdict(&PathInputs { lost: true, ..clean() })), None);
        assert_eq!(summary(&verdict(&PathInputs { lost: true, dsd: Some(DsdPath::Native), ..clean() })), None);
        let state = PlayerState::new();
        state.exclusive.store(true, Ordering::Relaxed);
        assert!(!PathInputs::from_state(&state, "None", "Off").lost);
        state.lose_stream(crate::state::StreamLoss::Stalled);
        assert!(PathInputs::from_state(&state, "None", "Off").lost);
    }

    #[test]
    fn channels_say_where_they_go() {
        assert_eq!(channel_label(1, 2), "mono");
        assert_eq!(channel_label(2, 2), "stereo");
        assert_eq!(channel_label(6, 6), "5.1 → 5.1");
        assert_eq!(channel_label(6, 2), "5.1 → stereo");
        assert_eq!(channel_label(8, 8), "7.1 → 7.1");
        assert_eq!(channel_label(4, 2), "4ch → stereo");
    }

    #[test]
    fn discrete_multichannel_is_not_a_downmix() {
        // Crossfeed and effects are not applied to it: not alterations.
        let i = PathInputs { src_channels: 6, wide: true, crossfeed: true, fx: true, ..clean() };
        assert_eq!(verdict(&i), Verdict::BitPerfect);
        let downmixed = PathInputs { src_channels: 6, ..clean() };
        let Verdict::Altered(why) = verdict(&downmixed) else { panic!() };
        assert_eq!(why[0], "downmixed to stereo");
    }

    #[test]
    fn native_dsd_is_bit_perfect_whatever_is_set() {
        // DoP/native bypass every stage by construction: nothing can alter it.
        let i = PathInputs { dsd: Some(DsdPath::Native), eq: true, volume: 40, crossfade_secs: 3, ..clean() };
        assert_eq!(verdict(&i), Verdict::BitPerfectDsd);
        assert_eq!(summary(&verdict(&i)).map(|s| s.1), Some("✓ bit-perfect · native DSD"));
        assert_eq!(verdict(&PathInputs { exclusive: false, ..i }), Verdict::Shared);
    }

    #[test]
    fn converted_dsd_says_so_first() {
        let i = PathInputs { dsd: Some(DsdPath::ToPcm), eq: true, ..clean() };
        let Verdict::Altered(why) = verdict(&i) else { panic!() };
        assert_eq!(why.first().map(String::as_str), Some("DSD → PCM"));
        assert!(why.iter().any(|w| w == "EQ"));
    }

    #[test]
    fn dsd_track_info() {
        use crate::dsd::{NativeDsdCap, NativeDsdFormat, PlayMode};
        assert_eq!(dsd_info(2_822_400, PlayMode::Dop, 176_400), "DSD64 · 2.8 MHz · native DSD (DoP)");
        let n = NativeDsdCap { format: NativeDsdFormat::U32Be, word_rate: 88_200 };
        assert_eq!(dsd_info(5_644_800, PlayMode::NativeDsd(n), 88_200), "DSD128 · 5.6 MHz · native DSD (ALSA)");
        assert_eq!(dsd_info(2_822_400, PlayMode::Pcm, 88_200), "DSD64 · 2.8 MHz · → PCM 88.2 kHz");
        let a = NativeDsdCap { format: NativeDsdFormat::Asio8Msb, word_rate: 22_579_200 / 8 };
        assert_eq!(dsd_info(22_579_200, PlayMode::NativeDsd(a), 88_200), "DSD512 · 22.4 MHz · native DSD (ASIO)");
    }

    #[test]
    fn a_dsd_rate_reads_as_it_is_named() {
        // One decimal, cut: DSD256's 11.2896 MHz is "11.2 MHz" everywhere.
        assert_eq!(dsd_mhz(2_822_400), "2.8 MHz");
        assert_eq!(dsd_mhz(5_644_800), "5.6 MHz");
        assert_eq!(dsd_mhz(11_289_600), "11.2 MHz");
        assert_eq!(dsd_mhz(22_579_200), "22.4 MHz", "as DSD512 is named: double 11.2");
        assert_eq!(dsd_mhz(45_158_400), "44.8 MHz");
        assert_eq!(dsd_mhz(6_144_000), "6.1 MHz", "the 48k family: one decimal, cut");
        assert_eq!(dsd_mhz(3_072_000), "3.0 MHz");
    }

    #[test]
    fn exclusive_with_every_stage_off_is_bit_perfect() {
        assert_eq!(verdict(&clean()), Verdict::BitPerfect);
        // Mono is duplicated, not mixed; a wider DAC format pads exactly.
        let i = PathInputs { src_channels: 1, src_bits: 16, ..clean() };
        assert_eq!(verdict(&i), Verdict::BitPerfect);
    }

    #[test]
    fn shared_mode_claims_nothing() {
        let i = PathInputs { exclusive: false, ..clean() };
        assert_eq!(verdict(&i), Verdict::Shared);
        assert_eq!(summary(&verdict(&i)), None);
    }

    #[test]
    fn every_altering_stage_is_named_in_path_order() {
        let i = PathInputs {
            src_rate: 44_100,
            src_channels: 6,
            eq: true,
            fx: true,
            rg_db: -6.4,
            crossfeed: true,
            balance: -10,
            crossfade_secs: 4,
            volume: 82,
            ..clean()
        };
        let Verdict::Altered(why) = verdict(&i) else { panic!() };
        assert_eq!(
            why,
            [
                "downmixed to stereo", "resampled 44.1k→96k", "EQ", "effects",
                "ReplayGain -6.4 dB", "crossfeed", "balance", "crossfade 4 s", "volume 82%",
            ]
        );
    }

    #[test]
    fn bit_depth_limits_are_reported() {
        let wide = PathInputs { src_bits: 32, out_bits: 24, ..clean() };
        assert_eq!(verdict(&wide), Verdict::Altered(vec!["32-bit source".into()]));
        let narrow_dac = PathInputs { out_bits: 16, ..clean() };
        assert_eq!(verdict(&narrow_dac), Verdict::Altered(vec!["DAC 16-bit".into()]));
        // Unknown DAC depth is not a fault.
        assert_eq!(verdict(&PathInputs { out_bits: 0, ..clean() }), Verdict::BitPerfect);
    }

    #[test]
    fn a_track_without_replaygain_tags_stays_bit_perfect_in_track_mode() {
        // Only the gain actually applied counts, not the mode setting.
        assert_eq!(verdict(&PathInputs { rg_db: 0.0, ..clean() }), Verdict::BitPerfect);
    }

    #[test]
    fn the_line_drops_stages_whole_and_never_half_a_verdict() {
        let v = Verdict::Altered(vec!["EQ".into(), "volume 82%".into()]);
        assert_eq!(fitted(&v, " · ", 80), Some((false, "▲ not bit-perfect · EQ · volume 82%".into())));
        assert_eq!(fitted(&v, " · ", 22), Some((false, "▲ not bit-perfect · EQ".into())));
        assert_eq!(fitted(&v, " · ", 10), None);
        assert_eq!(fitted(&Verdict::BitPerfect, " · ", 20), Some((true, "✓ bit-perfect".into())));
        assert_eq!(fitted(&Verdict::Shared, " · ", 80), None);
    }

    #[test]
    fn the_live_state_reads_as_the_stages_it_runs() {
        let st = PlayerState::new();
        st.exclusive.store(true, Ordering::Relaxed);
        st.sample_rate.store(48_000, Ordering::Relaxed);
        st.output_rate.store(48_000, Ordering::Relaxed);
        let i = PathInputs::from_state(&st, "None", "Off");
        assert!(!i.eq && !i.fx && !i.crossfeed);
        assert_eq!(verdict(&i), Verdict::BitPerfect);
        st.set_eq_preamp_db(-3.0);
        let i = PathInputs::from_state(&st, "Hall", "Light");
        assert!(i.eq && i.fx && i.crossfeed, "a preamp alone runs the EQ stage");
    }

    /// A discrete multichannel stream is never crossfaded: nothing to report.
    #[test]
    fn a_crossfade_that_never_runs_is_not_a_reason() {
        let wide = PathInputs { src_channels: 6, wide: true, crossfade_secs: 4, ..clean() };
        assert_eq!(verdict(&wide), Verdict::BitPerfect);
        assert_eq!(verdict(&PathInputs { crossfade_secs: 4, ..clean() }), Verdict::Altered(vec!["crossfade 4 s".into()]));
    }
}
