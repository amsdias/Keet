//! Multichannel routing: which file channel feeds which device channel, by
//! speaker POSITION — every platform orders its channels differently
//! (WASAPI follows the WAVE order, ALSA's 5.1 puts the rears before the
//! centre, CoreAudio reports a layout). None means the device lacks a
//! position the file has: the caller downmixes to stereo instead.

use symphonia::core::audio::{Channels, Position};

/// A speaker position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pos {
    FL,
    FR,
    FC,
    Lfe,
    BL,
    BR,
    SL,
    SR,
    BC,
}

impl Pos {
    /// Its share of a stereo downmix (as `decode::downmix_to_stereo`):
    /// centres at -3 dB to both sides, surrounds at -3 dB to their own,
    /// the LFE dropped.
    pub fn stereo_weights(self) -> (f32, f32) {
        const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
        match self {
            Pos::FL => (1.0, 0.0),
            Pos::FR => (0.0, 1.0),
            Pos::Lfe => (0.0, 0.0),
            Pos::BL | Pos::SL => (G, 0.0),
            Pos::BR | Pos::SR => (0.0, G),
            Pos::FC | Pos::BC => (G, G),
        }
    }
}

/// A stereo ring's layout.
pub const STEREO: [Pos; 2] = [Pos::FL, Pos::FR];

/// How a device orders its channels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceOrder {
    /// WAVE / WAVEFORMATEXTENSIBLE: FL FR FC Lfe BL BR SL SR (Windows).
    Wave,
    /// ALSA's default: FL FR BL BR FC Lfe SL SR.
    Alsa,
    /// An explicit layout (CoreAudio's).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Layout(Vec<Pos>),
}

/// The positions of a file's `count` channels, in their order: from
/// symphonia's channel set (its bits run in WAVE order), else the usual
/// layout for the count.
pub fn file_positions(ch: Option<&Channels>, count: usize) -> Vec<Pos> {
    if let Some(Channels::Positioned(set)) = ch {
        let map = [
            (Position::FRONT_LEFT, Pos::FL),
            (Position::FRONT_RIGHT, Pos::FR),
            (Position::FRONT_CENTER, Pos::FC),
            (Position::LFE1, Pos::Lfe),
            (Position::REAR_LEFT, Pos::BL),
            (Position::REAR_RIGHT, Pos::BR),
            (Position::REAR_CENTER, Pos::BC),
            (Position::SIDE_LEFT, Pos::SL),
            (Position::SIDE_RIGHT, Pos::SR),
        ];
        // symphonia's bit order (REAR_CENTER before the sides), as WAVE.
        let v: Vec<Pos> = map.iter().filter(|(p, _)| set.contains(*p)).map(|&(_, q)| q).collect();
        if v.len() == count {
            return v;
        }
    }
    use Pos::*;
    match count {
        1 => vec![FC],
        2 => vec![FL, FR],
        3 => vec![FL, FR, FC],
        4 => vec![FL, FR, BL, BR],
        5 => vec![FL, FR, FC, BL, BR],
        6 => vec![FL, FR, FC, Lfe, BL, BR],
        7 => vec![FL, FR, FC, Lfe, BC, SL, SR],
        8 => vec![FL, FR, FC, Lfe, BL, BR, SL, SR],
        // More than a layout names: folded to stereo.
        _ => vec![FL, FR],
    }
}

impl DeviceOrder {
    /// The platform's default order (CoreAudio's own layout replaces it on
    /// macOS once the device is open).
    pub fn platform() -> Self {
        if cfg!(target_os = "linux") { DeviceOrder::Alsa } else { DeviceOrder::Wave }
    }

    /// The positions of a device's first `n` channels.
    pub fn positions(&self, n: usize) -> Vec<Pos> {
        use Pos::*;
        let all: Vec<Pos> = match self {
            DeviceOrder::Wave if n == 4 => vec![FL, FR, BL, BR], // shortcut: quad; Windows' rarer FL FR FC BC needs the device's channel mask
            DeviceOrder::Wave => vec![FL, FR, FC, Lfe, BL, BR, SL, SR],
            DeviceOrder::Alsa => vec![FL, FR, BL, BR, FC, Lfe, SL, SR],
            DeviceOrder::Layout(v) => v.clone(),
        };
        all.into_iter().take(n).collect()
    }
}

/// The surround that may stand in for `p` (side ↔ back).
fn alternate(p: Pos) -> Option<Pos> {
    match p {
        Pos::SL => Some(Pos::BL),
        Pos::SR => Some(Pos::BR),
        Pos::BL => Some(Pos::SL),
        Pos::BR => Some(Pos::SR),
        _ => None,
    }
}

/// Per device slot, the file channel that feeds it (None = silent); None
/// overall when the device has fewer channels or lacks a position the file
/// has (side and back surrounds stand in for each other).
pub fn route(file: &[Pos], device: &DeviceOrder, device_channels: usize) -> Option<Vec<Option<usize>>> {
    if device_channels < file.len() {
        return None;
    }
    let dev = device.positions(device_channels);
    let mut slots: Vec<Option<usize>> = vec![None; device_channels];
    // Exact positions first, then a missing surround onto its alternate
    // (only if the file does not use that one itself).
    for (i, &p) in file.iter().enumerate() {
        if let Some(d) = dev.iter().position(|&q| q == p) {
            slots[d] = Some(i);
        }
    }
    for (i, &p) in file.iter().enumerate() {
        if slots.contains(&Some(i)) {
            continue;
        }
        let alt = alternate(p).filter(|a| !file.contains(a))?;
        let d = dev.iter().position(|&q| q == alt)?;
        if slots[d].is_some() {
            return None;
        }
        slots[d] = Some(i);
    }
    Some(slots)
}

/// How many channels the ring carries for a file with `file` positions on a
/// device with `device_channels` channels in `order`: the file's own count
/// when every position has a place (discrete), else 2 (downmixed, as for
/// any file on a stereo device). `downmix` (config.json) forces 2.
pub fn width_for(file: &[Pos], device_channels: usize, order: &DeviceOrder, downmix: bool) -> usize {
    if file.len() <= 2 || downmix || route(file, order, device_channels).is_none() {
        2
    } else {
        file.len()
    }
}

/// A CoreAudio device's speaker layout from its channel labels
/// (`kAudioDevicePropertyPreferredChannelLayout`'s descriptions). None when
/// a label names no speaker Keet routes to (discrete outputs, unknown).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn from_coreaudio_labels(labels: &[u32]) -> Option<Vec<Pos>> {
    labels
        .iter()
        .map(|l| match l {
            1 => Some(Pos::FL),
            2 => Some(Pos::FR),
            3 => Some(Pos::FC),
            4 => Some(Pos::Lfe),
            5 | 10 => Some(Pos::SL), // left surround, left surround direct
            6 | 11 => Some(Pos::SR),
            9 => Some(Pos::BC), // centre surround
            33 => Some(Pos::BL), // rear surround left
            34 => Some(Pos::BR),
            _ => None,
        })
        .collect()
}

/// A CoreAudio device's order: its labelled layout, or — when its outputs
/// are not labelled as speakers (an audio interface's numbered outputs) —
/// only a front pair, so surround is downmixed instead of sent to outputs
/// that may lead nowhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn coreaudio_order(labels: &[u32], channels: usize) -> DeviceOrder {
    match from_coreaudio_labels(labels) {
        Some(layout) if layout.len() >= channels => DeviceOrder::Layout(layout),
        _ => DeviceOrder::Layout(STEREO.to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Pos::*;

    const SURROUND_51: [Pos; 6] = [FL, FR, FC, Lfe, BL, BR];

    #[test]
    fn file_positions_from_symphonia_and_by_count() {
        let ch = Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER | Position::LFE1 | Position::REAR_LEFT | Position::REAR_RIGHT);
        assert_eq!(file_positions(Some(&ch), 6), SURROUND_51.to_vec());
        let side = Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT | Position::FRONT_CENTER | Position::LFE1 | Position::SIDE_LEFT | Position::SIDE_RIGHT);
        assert_eq!(file_positions(Some(&side), 6), vec![FL, FR, FC, Lfe, SL, SR]);
        assert_eq!(file_positions(None, 6), SURROUND_51.to_vec());
        assert_eq!(file_positions(None, 8), vec![FL, FR, FC, Lfe, BL, BR, SL, SR]);
        assert_eq!(file_positions(None, 4), vec![FL, FR, BL, BR]);
        assert_eq!(file_positions(None, 3), vec![FL, FR, FC]);
    }

    #[test]
    fn coreaudio_labels_name_positions() {
        // L R C LFE Ls Rs Rls Rrs (7.1): Ls/Rs are the sides, Rls/Rrs the back.
        assert_eq!(
            from_coreaudio_labels(&[1, 2, 3, 4, 5, 6, 33, 34]),
            Some(vec![FL, FR, FC, Lfe, SL, SR, BL, BR])
        );
        assert_eq!(from_coreaudio_labels(&[1, 2]), Some(vec![FL, FR]));
        assert_eq!(from_coreaudio_labels(&[1, 2, 0x1_0000]), None, "a discrete output");
        // A 5.1 file (back surrounds) still routes onto Ls/Rs.
        let order = DeviceOrder::Layout(from_coreaudio_labels(&[1, 2, 3, 4, 5, 6]).unwrap());
        assert!(route(&SURROUND_51, &order, 6).is_some());
    }

    #[test]
    fn unlabelled_outputs_are_not_speakers() {
        let unknown = [u32::MAX; 8];
        let order = coreaudio_order(&unknown, 8);
        assert_eq!(width_for(&SURROUND_51, 8, &order, false), 2, "an 8-out interface downmixes");
        let labelled = coreaudio_order(&[1, 2, 3, 4, 5, 6], 6);
        assert_eq!(width_for(&SURROUND_51, 6, &labelled, false), 6, "a labelled 5.1 device plays discrete");
    }

    #[test]
    fn the_ring_is_wide_only_when_the_device_takes_the_channels() {
        assert_eq!(width_for(&SURROUND_51, 8, &DeviceOrder::Wave, false), 6);
        assert_eq!(width_for(&SURROUND_51, 6, &DeviceOrder::Alsa, false), 6);
        assert_eq!(width_for(&SURROUND_51, 2, &DeviceOrder::Wave, false), 2, "stereo device");
        assert_eq!(width_for(&SURROUND_51, 8, &DeviceOrder::Wave, true), 2, "downmix forced");
        assert_eq!(width_for(&[FL, FR], 8, &DeviceOrder::Wave, false), 2);
    }

    /// Windows' four speakers are front and back (KSAUDIO_SPEAKER_QUAD).
    #[test]
    fn quad_on_windows_has_its_back_pair_and_no_centre() {
        assert_eq!(route(&[FL, FR, BL, BR], &DeviceOrder::Wave, 4), Some((0..4).map(Some).collect()));
        assert_eq!(width_for(&[FL, FR, FC], 4, &DeviceOrder::Wave, false), 2, "a centre is folded, not sent to the back");
    }

    #[test]
    fn surround_to_a_wave_device_is_identity() {
        assert_eq!(route(&SURROUND_51, &DeviceOrder::Wave, 6), Some((0..6).map(Some).collect()));
    }

    #[test]
    fn surround_to_alsa_is_reordered() {
        // ALSA slots: FL FR BL BR FC Lfe.
        assert_eq!(route(&SURROUND_51, &DeviceOrder::Alsa, 6), Some(vec![Some(0), Some(1), Some(4), Some(5), Some(2), Some(3)]));
    }

    #[test]
    fn too_few_device_channels_downmix() {
        assert_eq!(route(&SURROUND_51, &DeviceOrder::Wave, 2), None);
    }

    #[test]
    fn stereo_to_a_wide_device_fills_the_front_pair() {
        assert_eq!(route(&[FL, FR], &DeviceOrder::Wave, 8), Some(vec![Some(0), Some(1), None, None, None, None, None, None]));
    }

    #[test]
    fn side_and_back_stand_in_for_each_other() {
        // A 5.1 (side) file on a 5.1 (back) device: SL/SR go to BL/BR.
        let side = [FL, FR, FC, Lfe, SL, SR];
        assert_eq!(route(&side, &DeviceOrder::Wave, 6), Some((0..6).map(Some).collect()));
    }

    #[test]
    fn a_layout_is_followed_by_position() {
        let order = DeviceOrder::Layout(vec![FL, FR, FC, Lfe, SL, SR, BL, BR]);
        let file = [FL, FR, FC, Lfe, BL, BR, SL, SR];
        assert_eq!(route(&file, &order, 8), Some(vec![Some(0), Some(1), Some(2), Some(3), Some(6), Some(7), Some(4), Some(5)]));
        // A layout without a centre: the 5.1 file cannot be placed.
        assert_eq!(route(&SURROUND_51, &DeviceOrder::Layout(vec![FL, FR, BL, BR, SL, SR]), 6), None);
    }
}
