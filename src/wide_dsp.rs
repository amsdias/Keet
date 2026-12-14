//! The DSP chain for a discrete multichannel track (the ring as wide as the
//! file). The stereo chain (`decode::apply_chain_and_push`) is untouched;
//! this one runs EQ on channel pairs, ReplayGain on every channel, balance
//! by side and a limiter whose gain is linked across all channels.
//! Crossfeed (a headphone idea) and the effects are not applied to
//! multichannel; the verdict says so.

use crate::channels::Pos;
use crate::eq::EqChain;

/// The limiter's release, as the stereo limiter's (effects.rs).
const LIMITER_RELEASE_SECS: f32 = 2000.0 / 44_100.0;

pub struct WideDsp {
    channels: usize,
    positions: Vec<Pos>,
    /// One EQ per pair of channels (the last pair padded with silence).
    eqs: Vec<EqChain>,
    pair: Vec<f32>,
    limiter_gain: f32,
    limiter_release: f32,
}

impl WideDsp {
    /// For `positions.len()` channels at `rate`, with `eq` as the EQ is now.
    pub fn new(positions: Vec<Pos>, rate: u32, eq: &EqChain) -> Self {
        let channels = positions.len().max(1);
        Self {
            channels,
            eqs: vec![eq.clone(); channels.div_ceil(2)],
            positions,
            pair: Vec::new(),
            limiter_gain: 1.0,
            limiter_release: 1.0 - (-1.0 / (LIMITER_RELEASE_SECS * rate.max(1) as f32)).exp(),
        }
    }

    /// The EQ changed: every pair takes it (its filters start fresh).
    pub fn resync_eq(&mut self, eq: &EqChain) {
        for e in &mut self.eqs {
            *e = eq.clone();
        }
    }

    /// Run the chain in place over interleaved frames.
    pub fn process(&mut self, frames: &mut [f32], rg_linear: f32, balance: i32) {
        let ch = self.channels;
        let n = frames.len() / ch;
        // EQ, pair by pair (channel 2k with 2k+1, the last padded).
        for (k, eq) in self.eqs.iter_mut().enumerate() {
            if !eq.is_active() {
                eq.idle();
                continue;
            }
            let (a, b) = (2 * k, 2 * k + 1);
            self.pair.clear();
            for f in 0..n {
                self.pair.push(frames[f * ch + a]);
                self.pair.push(if b < ch { frames[f * ch + b] } else { 0.0 });
            }
            eq.process_stereo(&mut self.pair);
            for f in 0..n {
                frames[f * ch + a] = self.pair[2 * f];
                if b < ch {
                    frames[f * ch + b] = self.pair[2 * f + 1];
                }
            }
        }
        if rg_linear != 1.0 {
            frames.iter_mut().for_each(|s| *s *= rg_linear);
        }
        if balance != 0 {
            let left = ((100 - balance) as f32 / 100.0).clamp(0.0, 1.0);
            let right = ((100 + balance) as f32 / 100.0).clamp(0.0, 1.0);
            for (c, pos) in self.positions.iter().enumerate() {
                let g = match pos {
                    Pos::FL | Pos::BL | Pos::SL => left,
                    Pos::FR | Pos::BR | Pos::SR => right,
                    _ => continue,
                };
                for f in 0..n {
                    frames[f * ch + c] *= g;
                }
            }
        }
        // The limiter: one gain for the whole frame, never clipping.
        for frame in frames.chunks_mut(ch) {
            for s in frame.iter_mut() {
                if !s.is_finite() {
                    *s = 0.0;
                }
            }
            let peak = frame.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
            let target = if peak > 1.0 { 1.0 / peak } else { 1.0 };
            if target < self.limiter_gain {
                self.limiter_gain = target;
            } else {
                self.limiter_gain += (target - self.limiter_gain) * self.limiter_release;
            }
            if self.limiter_gain < 1.0 {
                frame.iter_mut().for_each(|s| *s *= self.limiter_gain);
            }
        }
        if self.limiter_gain > 0.9999 {
            self.limiter_gain = 1.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Pos::*;

    const FIVE_ONE: [Pos; 6] = [FL, FR, FC, Lfe, BL, BR];

    fn flat() -> EqChain {
        EqChain::new()
    }

    #[test]
    fn everything_off_is_bit_exact() {
        let mut d = WideDsp::new(FIVE_ONE.to_vec(), 48_000, &flat());
        let input: Vec<f32> = (0..600).map(|i| ((i % 37) as f32 / 40.0) - 0.4).collect();
        let mut x = input.clone();
        d.process(&mut x, 1.0, 0);
        assert!(x.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    #[test]
    fn limiter_gain_is_linked() {
        let mut d = WideDsp::new(FIVE_ONE.to_vec(), 48_000, &flat());
        let mut x = vec![0.5, 0.5, 2.0, 0.5, 0.5, 0.5];
        d.process(&mut x, 1.0, 0);
        assert!((x[2] - 1.0).abs() < 1e-6, "the over is held to full scale");
        for c in [0, 1, 3, 4, 5] {
            assert!((x[c] - 0.25).abs() < 1e-6, "channel {c} scaled with it: {}", x[c]);
        }
    }

    #[test]
    fn replaygain_reaches_every_channel() {
        let mut d = WideDsp::new(FIVE_ONE.to_vec(), 48_000, &flat());
        let mut x = vec![0.4; 6];
        d.process(&mut x, 0.5, 0);
        assert!(x.iter().all(|&v| (v - 0.2).abs() < 1e-6), "{x:?}");
    }

    #[test]
    fn balance_moves_every_side() {
        let mut d = WideDsp::new(vec![FL, FR, FC, Lfe, BL, BR, SL, SR], 48_000, &flat());
        let mut x = vec![0.5; 8];
        d.process(&mut x, 1.0, -50);
        // -50: the left side stays, the right side at half; centre and LFE as they were.
        assert_eq!(x, vec![0.5, 0.25, 0.5, 0.5, 0.5, 0.25, 0.5, 0.25]);
    }

    #[test]
    fn the_eq_reaches_every_pair() {
        let mut eq = EqChain::new();
        eq.load_preset(&crate::eq::builtin_presets()[1], 48_000.0);
        assert!(eq.is_active(), "a non-flat preset");
        let mut d = WideDsp::new(FIVE_ONE.to_vec(), 48_000, &eq);
        let tone: Vec<f32> = (0..4800).flat_map(|i| [(i as f32 * 0.05).sin() * 0.3; 6]).collect();
        let mut x = tone.clone();
        d.process(&mut x, 1.0, 0);
        for c in 0..6 {
            let changed = (0..4800).any(|f| (x[f * 6 + c] - tone[f * 6 + c]).abs() > 1e-4);
            assert!(changed, "channel {c} equalised");
        }
    }
}
