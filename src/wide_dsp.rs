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
    pub channels: usize,
    positions: Vec<Pos>,
    /// One EQ per pair of channels (the last pair padded with silence).
    eqs: Vec<EqChain>,
    pair: Vec<f32>,
    balance: crate::fade::Balance,
    rate: f32,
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
            balance: Default::default(),
            rate: rate as f32,
            limiter_gain: 1.0,
            limiter_release: 1.0 - (-1.0 / (LIMITER_RELEASE_SECS * rate.max(1) as f32)).exp(),
        }
    }

    /// The EQ changed: `load` it into every pair's (which fades to it, as the
    /// stereo one does).
    pub fn load_eq(&mut self, load: impl Fn(&mut EqChain)) {
        self.eqs.iter_mut().for_each(load);
    }

    /// The audio jumps (a seek, a skip): nothing of what came before stays.
    pub fn reset(&mut self) {
        self.eqs.iter_mut().for_each(EqChain::reset);
        self.limiter_gain = 1.0;
    }

    /// Run the chain in place over interleaved frames. Returns the peak before
    /// the limiter (for the clip lamp).
    pub fn process(&mut self, frames: &mut [f32], rg_linear: f32, balance: i32) -> f32 {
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
        if self.balance.aim(balance, self.rate) {
            for frame in frames.chunks_exact_mut(ch) {
                let (left, right) = self.balance.next();
                for (s, pos) in frame.iter_mut().zip(&self.positions) {
                    match pos {
                        Pos::FL | Pos::BL | Pos::SL => *s *= left,
                        Pos::FR | Pos::BR | Pos::SR => *s *= right,
                        _ => {}
                    }
                }
            }
        }
        let peak_in = crate::decode::chain_peak(frames);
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
        peak_in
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
    fn a_balance_change_moves_without_a_step() {
        let mut d = WideDsp::new(FIVE_ONE.to_vec(), 48_000, &flat());
        let mut right = Vec::new();
        for balance in [0, -50, 0] {
            let mut x = [0.5f32; 6 * 1024];
            d.process(&mut x, 1.0, balance);
            right.extend(x.chunks(6).map(|f| f[1]));
        }
        assert_eq!((right[1023], right[2047], right[3071]), (0.5, 0.25, 0.5));
        let step = right.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(step < 0.001, "a step of {step}");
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

    #[test]
    fn an_eq_change_goes_on_from_the_filters_as_they_are() {
        let rate = 48_000u32;
        let bass = &crate::eq::builtin_presets()[1];
        let mut eq = EqChain::new();
        eq.load_preset(bass, rate as f32);
        // Stopped at the crest of a 40 Hz tone (300 frames = a quarter wave).
        let tone = |from: usize, n: usize| -> Vec<f32> {
            (from..from + n).flat_map(|i| [0.2 * (std::f32::consts::TAU * 40.0 * i as f32 / rate as f32).sin(); 6]).collect()
        };
        let run = |after: &dyn Fn(&mut WideDsp)| {
            let mut dsp = WideDsp::new(FIVE_ONE.to_vec(), rate, &eq);
            dsp.process(&mut tone(0, rate as usize + 300), 1.0, 0);
            after(&mut dsp);
            let mut next = tone(rate as usize + 300, 480);
            dsp.process(&mut next, 1.0, 0);
            next
        };
        let on = run(&|_| {});
        let same = run(&|d| d.load_eq(|e| e.load_preset(bass, rate as f32)));
        let worst = on.iter().zip(&same).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(worst < 1e-4, "the same EQ moved the output by {worst}");
        // A jump in the audio, on the other hand, starts it afresh.
        let mut fresh = tone(rate as usize + 300, 480);
        WideDsp::new(FIVE_ONE.to_vec(), rate, &eq).process(&mut fresh, 1.0, 0);
        assert_eq!(run(&|d| d.reset()), fresh);
    }
}
