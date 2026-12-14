//! DSD → PCM conversion, in f64.
//!
//! Stage 1 is Sebastian Gesemann's `dsd2pcm` (BSD-2-Clause): a 96-tap
//! symmetric FIR applied per byte through lookup tables, decimating 8:1
//! (DSD64 → 352.8 kHz). Ported by way of mycophonic/saprobe-dsd
//! (Apache-2.0). Then 2:1 halfband stages down to the output rate.
//!
//! dsd2pcm — Copyright 2009, 2011 Sebastian Gesemann. All rights reserved.
//! Redistribution and use in source and binary forms, with or without
//! modification, are permitted provided that the following conditions are
//! met: (1) Redistributions of source code must retain the above copyright
//! notice, this list of conditions and the following disclaimer. (2)
//! Redistributions in binary form must reproduce the above copyright notice,
//! this list of conditions and the following disclaimer in the documentation
//! and/or other materials provided with the distribution. THIS SOFTWARE IS
//! PROVIDED BY THE AUTHOR "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES ARE
//! DISCLAIMED (full text in THIRD_PARTY_LICENSES).

/// Which filters convert DSD to PCM (`config.json` `dsd_filter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DsdFilter {
    Standard,
    /// The default: the best measured filter, and the cheapest.
    #[default]
    Precise,
    Minimum,
}

use std::sync::OnceLock;

/// The second half of dsd2pcm's 96-tap symmetric lowpass (at 64 × 44.1 kHz:
/// 17 µs delay, flat to 48 kHz, about 160 dB stopband rejection).
#[allow(clippy::excessive_precision)] // the published values, verbatim
const HTAPS: [f64; 48] = [
    0.09950731974056658, 0.09562845727714668, 0.08819647126516944, 0.07782552527068175,
    0.06534876523171299, 0.05172629311427257, 0.0379429484910187, 0.02490921351762261,
    0.0133774746265897, 0.003883043418804416, -0.003284703416210726, -0.008080250212687497,
    -0.01067241812471033, -0.01139427235000863, -0.0106813877974587, -0.009007905078766049,
    -0.006828859761015335, -0.004535184322001496, -0.002425035959059578, -0.0006922187080790708,
    0.0005700762133516592, 0.001353838005269448, 0.001713709169690937, 0.001742046839472948,
    0.001545601648013235, 0.001226696225277855, 0.0008704322683580222, 0.0005381636200535649,
    0.000266446345425276, 7.002968738383528e-05, -5.279407053811266e-05, -0.0001140625650874684,
    -0.0001304796361231895, -0.0001189970287491285, -9.396247155265073e-05, -6.577634378272832e-05,
    -4.07492895872535e-05, -2.17407957554587e-05, -9.163058931391722e-06, -2.017460145032201e-06,
    1.249721855219005e-06, 2.166655190537392e-06, 1.930520892991082e-06, 1.319400334374195e-06,
    7.410039764949091e-07, 3.423230509967409e-07, 1.244182214744588e-07, 3.130441005359396e-08,
];
const CTABLES: usize = 6; // 48 taps, 8 per byte
/// DSD silence: equal ones and zeros, no audible tone.
pub(crate) const SILENCE: u8 = 0x69;

/// Each byte's contribution to the filter, per group of 8 taps.
fn ctables() -> &'static [[f64; 256]; CTABLES] {
    static T: OnceLock<[[f64; 256]; CTABLES]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[0.0; 256]; CTABLES];
        for table in 0..CTABLES {
            for (entry, slot) in t[CTABLES - 1 - table].iter_mut().enumerate() {
                *slot = (0..8)
                    .map(|bit| (((entry >> (7 - bit)) & 1) as f64 * 2.0 - 1.0) * HTAPS[table * 8 + bit])
                    .sum();
            }
        }
        t
    })
}

/// Stage 1 for one channel: 8 DSD samples (one byte) in, one value out.
/// The 96-tap filter is symmetric, so the 12 bytes it spans are read as 6
/// newest and 6 oldest, the oldest bit-reversed, through the same 6 tables.
/// Both halves live in shift registers: `recent` holds the newest bytes
/// (age k at bits 8k), `old` the reversed ones from age 6 on.
#[derive(Clone)]
struct Stage8 {
    recent: u64,
    old: u64,
    /// Looked up once here, not per byte (a `OnceLock` check each time).
    tables: &'static [[f64; 256]; CTABLES],
}

impl Stage8 {
    fn new() -> Self {
        // Silence everywhere; reversed as each byte reaches age 6, as
        // dsd2pcm's FIFO does (so the first outputs match it exactly).
        let silence = u64::from_ne_bytes([SILENCE; 8]);
        Self { recent: silence, old: silence, tables: ctables() }
    }

    #[inline(always)]
    fn push(&mut self, byte: u8) -> f64 {
        let t = self.tables;
        self.recent = (self.recent << 8) | u64::from(byte);
        let aged = (self.recent >> (8 * CTABLES)) as u8;
        self.old = (self.old << 8) | u64::from(aged.reverse_bits());
        let mut acc = 0.0;
        for (i, table) in t.iter().enumerate() {
            let b1 = (self.recent >> (8 * i)) as u8;
            let b2 = (self.old >> (8 * (CTABLES - 1 - i))) as u8;
            acc += table[b1 as usize] + table[b2 as usize];
        }
        acc
    }
}

/// An FIR decimating 2:1, split into its two phases: the even taps meet
/// only every second input, the odd taps the others. Each phase keeps only
/// the span of its taps that is not zero (a halfband's odd phase is its one
/// centre tap). Folding a symmetric phase (one multiply per mirrored pair)
/// was measured and dropped: the default filter's phases are short, and the
/// second ring it needs cost more than the multiplies it saved.
#[derive(Clone)]
struct Halve {
    /// [odd taps, fed the first of each pair; even taps, fed the second].
    phases: [Phase; 2],
    odd: bool,
}

/// How the sums are computed: the same arithmetic, built for the CPU's
/// widest vectors (checked once per filter, at run time).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kernel {
    Plain,
    /// x86-64 with AVX2 and FMA: four f64 at a time, fused multiply-add.
    #[cfg(target_arch = "x86_64")]
    Avx2,
}

impl Kernel {
    fn best() -> Self {
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return Self::Avx2;
        }
        Self::Plain
    }

    /// Every kernel this CPU runs (for the tests).
    #[cfg(test)]
    fn available() -> Vec<Self> {
        let mut k = vec![Self::Plain];
        if Self::best() != Self::Plain {
            k.push(Self::best());
        }
        k
    }
}

#[derive(Clone)]
struct Phase {
    /// The non-zero span of the phase's taps, oldest first.
    taps: Vec<f64>,
    /// Kept twice over (`2 * span`), so the window is one contiguous slice.
    ring: Vec<f64>,
    /// Samples kept: the span plus the newest ones that meet zero taps.
    span: usize,
    pos: usize,
}

impl Phase {
    /// `taps[j]` meets the sample `j` places back in this phase.
    fn new(taps: Vec<f64>) -> Self {
        let lead = taps.iter().take_while(|&&h| h == 0.0).count();
        let end = taps.iter().rposition(|&h| h != 0.0).map_or(lead, |i| i + 1);
        // Zero taps added at the oldest end make the span whole vectors of
        // 8: the sum then has no scalar tail, whose multiply-adds each wait
        // for the last (a 21-tap phase spent most of its time there).
        let len = end - lead;
        let padded = len.next_multiple_of(8);
        let span = (lead + padded).max(1);
        let mut padded_taps = vec![0.0; padded - len];
        padded_taps.extend(taps[lead..end].iter().rev());
        Self { taps: padded_taps, ring: vec![0.0; span * 2], span, pos: 0 }
    }

    fn push(&mut self, x: f64) {
        self.ring[self.pos] = x;
        self.ring[self.pos + self.span] = x;
        self.pos = if self.pos + 1 == self.span { 0 } else { self.pos + 1 };
    }

    #[inline(always)]
    fn output<const FMA: bool>(&self) -> f64 {
        // ring[pos .. pos + span] runs oldest → newest; the taps' span ends
        // `lead` samples before the newest, i.e. it starts at the oldest.
        dot::<FMA>(&self.taps, &self.ring[self.pos..self.pos + self.taps.len()])
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::Chain;

    /// The whole channel loop compiled for AVX2 + FMA, so every stage
    /// inlines into it (a call per output kept the vector code apart).
    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn run(chain: &mut Chain, bytes: &[u8], gain: f64, out: &mut Vec<f64>) {
        super::run::<true>(chain, bytes, gain, out);
    }

    #[cfg(test)]
    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn push(h: &mut super::Halve, x: f64) -> Option<f64> {
        h.push::<true>(x)
    }
}

/// One channel's bytes through every stage, appended to `out`.
#[inline(always)]
fn run<const FMA: bool>(chain: &mut Chain, bytes: &[u8], gain: f64, out: &mut Vec<f64>) {
    'byte: for &b in bytes {
        let mut v = chain.stage8.push(b);
        for h in &mut chain.halves {
            match h.push::<FMA>(v) {
                Some(y) => v = y,
                None => continue 'byte,
            }
        }
        out.push(v * gain);
    }
}

/// `acc + x·y`, fused where the CPU has it (one rounding, not two).
#[inline(always)]
fn mac<const FMA: bool>(acc: f64, x: f64, y: f64) -> f64 {
    if FMA { x.mul_add(y, acc) } else { acc + x * y }
}

/// Σ a·b over equal-length slices, in eight running sums so the compiler
/// can keep them in vectors (one sum in order cannot be).
#[inline(always)]
fn dot<const FMA: bool>(a: &[f64], b: &[f64]) -> f64 {
    let ((ac, ar), (bc, br)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let mut acc = [0.0f64; 8];
    for (x, y) in ac.iter().zip(bc) {
        for i in 0..8 {
            acc[i] = mac::<FMA>(acc[i], x[i], y[i]);
        }
    }
    let rest = ar.iter().zip(br).fold(0.0, |s, (x, y)| mac::<FMA>(s, *x, *y));
    sum8(acc) + rest
}

#[inline(always)]
fn sum8(a: [f64; 8]) -> f64 {
    ((a[0] + a[4]) + (a[1] + a[5])) + ((a[2] + a[6]) + (a[3] + a[7]))
}

impl Halve {
    fn new(taps: &'static [f64]) -> Self {
        let phase = |first: usize| Phase::new(taps.iter().skip(first).step_by(2).copied().collect());
        Self { phases: [phase(1), phase(0)], odd: false }
    }

    fn reset(&mut self) {
        for p in &mut self.phases {
            p.ring.fill(0.0);
            p.pos = 0;
        }
        self.odd = false;
    }

    /// Two samples in, one out (`None` after the first of a pair).
    #[inline(always)]
    fn push<const FMA: bool>(&mut self, x: f64) -> Option<f64> {
        self.odd = !self.odd;
        if self.odd {
            self.phases[0].push(x);
            return None;
        }
        self.phases[1].push(x);
        Some(self.phases[1].output::<FMA>() + self.phases[0].output::<FMA>())
    }
}

/// The standard halfband: a Kaiser-windowed sinc, 127 taps, β 10.
fn standard_halfband_ref() -> &'static [f64] {
    static H: OnceLock<Vec<f64>> = OnceLock::new();
    H.get_or_init(|| {
        const N: usize = 127;
        const BETA: f64 = 10.0;
        let i0 = |x: f64| {
            // Modified Bessel function of the first kind, order 0.
            let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
            while term > 1e-12 * sum {
                term *= (x / (2.0 * k)).powi(2);
                sum += term;
                k += 1.0;
            }
            sum
        };
        let mid = (N - 1) as f64 / 2.0;
        let mut h: Vec<f64> = (0..N)
            .map(|i| {
                let n = i as f64 - mid;
                let sinc = if n == 0.0 { 0.5 } else { (std::f64::consts::PI * n / 2.0).sin() / (std::f64::consts::PI * n) };
                let w = i0(BETA * (1.0 - (n / mid).powi(2)).max(0.0).sqrt()) / i0(BETA);
                sinc * w
            })
            .collect();
        let sum: f64 = h.iter().sum();
        h.iter_mut().for_each(|v| *v /= sum);
        h
    })
}

/// The input rate of each halving stage from `dsd_rate / 8` down to
/// `out_rate` (`dsd/8, dsd/16, …, 2·out`).
fn stage_rates(dsd_rate: u32, out_rate: u32) -> Vec<u32> {
    let mut v = Vec::new();
    let mut fs = dsd_rate / 8;
    while fs > out_rate {
        v.push(fs);
        fs /= 2;
    }
    v
}

/// The taps of the halving stage whose input is `fs` (Precise/Minimum are
/// designed per stage by tools/dsd_filters.py; Standard is one halfband).
fn halving_taps(filter: DsdFilter, fs: u32) -> &'static [f64] {
    let designed = match filter {
        DsdFilter::Standard => None,
        DsdFilter::Precise => super::filters_generated::precise(fs),
        DsdFilter::Minimum => super::filters_generated::minimum(fs),
    };
    designed.unwrap_or_else(|| standard_halfband_ref())
}

/// One channel's whole chain.
#[derive(Clone)]
struct Chain {
    stage8: Stage8,
    halves: Vec<Halve>,
}

/// DSD → PCM for every channel of a stream.
pub struct DsdToPcm {
    chains: Vec<Chain>,
    gain: f64,
    kernel: Kernel,
    /// Scratch: one channel's output before interleaving. (Running each
    /// stage over the whole block in turn was measured: slower, more memory
    /// traffic than one byte through every stage.)
    tmp: Vec<f64>,
}

impl DsdToPcm {
    /// `dsd_rate / out_rate` must be a power of two, at least 8.
    pub fn new(dsd_rate: u32, out_rate: u32, channels: usize, filter: DsdFilter, gain_db: f32) -> Result<Self, String> {
        if out_rate == 0 || !dsd_rate.is_multiple_of(out_rate) {
            return Err(format!("DSD {dsd_rate} Hz cannot convert to {out_rate} Hz"));
        }
        let ratio = dsd_rate / out_rate;
        if ratio < 8 || !ratio.is_power_of_two() {
            return Err(format!("DSD {dsd_rate} Hz to {out_rate} Hz is a {ratio}:1 ratio (8:1 or more, a power of two)"));
        }
        let chain = Chain {
            stage8: Stage8::new(),
            halves: stage_rates(dsd_rate, out_rate).into_iter().map(|fs| Halve::new(halving_taps(filter, fs))).collect(),
        };
        Ok(Self { chains: vec![chain; channels.max(1)], gain: 10f64.powf(f64::from(gain_db) / 20.0), kernel: Kernel::best(), tmp: Vec::new() })
    }

    /// Convert `planar` (`bytes_per_channel` bytes of each channel in turn,
    /// MSB-first in time) and append interleaved f32 frames to `out`.
    pub fn process(&mut self, planar: &[u8], bytes_per_channel: usize, out: &mut Vec<f32>) {
        let ch = self.chains.len();
        let base = out.len();
        for (c, chain) in self.chains.iter_mut().enumerate() {
            self.tmp.clear();
            let Some(bytes) = planar.get(c * bytes_per_channel..(c + 1) * bytes_per_channel) else { break };
            match self.kernel {
                Kernel::Plain => run::<false>(chain, bytes, self.gain, &mut self.tmp),
                // SAFETY: Avx2 is only chosen when the CPU has AVX2 and FMA.
                #[cfg(target_arch = "x86_64")]
                Kernel::Avx2 => unsafe { avx2::run(chain, bytes, self.gain, &mut self.tmp) },
            }
            let frames = self.tmp.len();
            if c == 0 {
                out.resize(base + frames * ch, 0.0);
            }
            for (i, &v) in self.tmp.iter().enumerate() {
                if let Some(slot) = out.get_mut(base + i * ch + c) {
                    *slot = v as f32;
                }
            }
        }
    }

    /// Back to silence (the 0x69 pattern), as after a seek.
    pub fn reset(&mut self) {
        for chain in &mut self.chains {
            chain.stage8 = Stage8::new();
            chain.halves.iter_mut().for_each(Halve::reset);
        }
    }
}

/// The PCM rate a DSD stream converts to: `wanted` (88.2, 176.4 or 352.8 kHz)
/// in the stream's family (44.1 or 48 kHz), never above `dsd_rate / 8`.
pub fn pcm_rate_for(dsd_rate: u32, wanted: u32) -> u32 {
    let base = if dsd_rate.is_multiple_of(44_100) { 44_100 } else { 48_000 };
    let mult = match wanted {
        w if w >= 352_800 => 8,
        w if w >= 176_400 => 4,
        _ => 2,
    };
    (base * mult).min(dsd_rate / 8)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A DSD stream of a sine (2nd-order sigma-delta modulator), MSB-first
    /// bytes, one channel.
    pub(crate) fn sdm_sine(freq: f64, amp: f64, secs: f64, dsd_rate: u32) -> Vec<u8> {
        let n = (secs * f64::from(dsd_rate)) as usize / 8 * 8;
        let (mut i1, mut i2, mut y) = (0.0f64, 0.0f64, 1.0f64);
        let mut out = vec![0u8; n / 8];
        for k in 0..n {
            let x = amp * (2.0 * std::f64::consts::PI * freq * k as f64 / f64::from(dsd_rate)).sin();
            i1 += x - y;
            i2 += i1 - y;
            y = if i2 >= 0.0 { 1.0 } else { -1.0 };
            if y > 0.0 {
                out[k / 8] |= 0x80 >> (k % 8);
            }
        }
        out
    }

    fn convert_mono(bytes: &[u8], dsd_rate: u32, out_rate: u32, gain_db: f32) -> Vec<f32> {
        let mut c = DsdToPcm::new(dsd_rate, out_rate, 1, DsdFilter::Standard, gain_db).unwrap();
        let mut out = Vec::new();
        for chunk in bytes.chunks(4096) {
            c.process(chunk, chunk.len(), &mut out);
        }
        out
    }

    fn peak_after(pcm: &[f32], rate: u32, skip_secs: f64) -> f32 {
        pcm[(skip_secs * f64::from(rate)) as usize..].iter().fold(0.0f32, |m, &s| m.max(s.abs()))
    }

    /// The strongest frequency, by a plain DFT over 1 Hz steps around `near`.
    fn dominant(pcm: &[f32], rate: u32, near: f64) -> f64 {
        let n = pcm.len().min(rate as usize / 2);
        let s = &pcm[pcm.len() - n..];
        let mut best = (0.0, 0.0);
        let mut f = near - 50.0;
        while f <= near + 50.0 {
            let (mut re, mut im) = (0.0, 0.0);
            for (k, &v) in s.iter().enumerate() {
                let ph = 2.0 * std::f64::consts::PI * f * k as f64 / f64::from(rate);
                re += f64::from(v) * ph.cos();
                im += f64::from(v) * ph.sin();
            }
            let m = re * re + im * im;
            if m > best.1 {
                best = (f, m);
            }
            f += 1.0;
        }
        best.0
    }

    #[test]
    fn a_dsd_sine_converts_at_its_level() {
        let pcm = convert_mono(&sdm_sine(1000.0, 0.5, 0.5, 2_822_400), 2_822_400, 88_200, 0.0);
        let peak = peak_after(&pcm, 88_200, 0.01);
        let (lo, hi) = (0.5 * 10f32.powf(-0.5 / 20.0), 0.5 * 10f32.powf(0.5 / 20.0));
        assert!((lo..=hi).contains(&peak), "peak {peak}");
        assert!((dominant(&pcm, 88_200, 1000.0) - 1000.0).abs() <= 10.0);
    }

    #[test]
    fn silence_converts_to_near_zero() {
        let pcm = convert_mono(&vec![0x69u8; 352_800 / 8 * 2], 2_822_400, 88_200, 0.0);
        let tail = &pcm[pcm.len() / 2..];
        let rms = (tail.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
        assert!(rms < 1e-4, "rms {rms}");
    }

    #[test]
    fn gain_is_applied() {
        let pcm = convert_mono(&sdm_sine(1000.0, 0.25, 0.5, 2_822_400), 2_822_400, 88_200, 6.0);
        let peak = peak_after(&pcm, 88_200, 0.01);
        let want = 0.25 * 1.995;
        assert!((f64::from(peak) / want).log10().abs() * 20.0 <= 0.5, "peak {peak}");
    }

    #[test]
    fn every_rate_pair_converts() {
        for (dsd, out) in [(2_822_400, 176_400), (5_644_800, 88_200), (11_289_600, 352_800), (3_072_000, 96_000)] {
            let pcm = convert_mono(&sdm_sine(1000.0, 0.5, 0.2, dsd), dsd, out, 0.0);
            assert_eq!(pcm.len(), (0.2 * f64::from(dsd)) as usize / 8 * 8 / (dsd / out) as usize, "{dsd} → {out}");
            let peak = peak_after(&pcm, out, 0.02);
            assert!((0.44..=0.56).contains(&peak), "{dsd} → {out}: peak {peak}");
        }
    }

    #[test]
    fn stereo_is_interleaved() {
        let l = sdm_sine(1000.0, 0.5, 0.1, 2_822_400);
        let r = vec![0x69u8; l.len()];
        let mut planar = l.clone();
        planar.extend_from_slice(&r);
        let mut c = DsdToPcm::new(2_822_400, 88_200, 2, DsdFilter::Standard, 0.0).unwrap();
        let mut out = Vec::new();
        c.process(&planar, l.len(), &mut out);
        let (left, right): (Vec<f32>, Vec<f32>) = out.chunks(2).map(|f| (f[0], f[1])).unzip();
        assert!(peak_after(&left, 88_200, 0.01) > 0.4);
        assert!(peak_after(&right, 88_200, 0.01) < 0.01);
    }

    /// |H(f)| of an FIR at sample rate `fs`, in dB.
    fn response_db(taps: &[f64], fs: f64, f: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (k, &h) in taps.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * f * k as f64 / fs;
            re += h * ph.cos();
            im -= h * ph.sin();
        }
        20.0 * (re * re + im * im).sqrt().max(1e-30).log10()
    }

    /// Stage 1's full 96-tap response (the half mirrored).
    fn stage1_taps() -> Vec<f64> {
        HTAPS.iter().rev().chain(HTAPS.iter()).copied().collect()
    }

    /// Every DSD rate and every output rate it converts to.
    fn pairs() -> Vec<(u32, u32)> {
        let mut v = Vec::new();
        for base in [44_100u32, 48_000] {
            for m in [64u32, 128, 256, 512] {
                for out_m in [2u32, 4, 8] {
                    let (dsd, out) = (base * m, base * out_m);
                    if dsd / out >= 8 {
                        v.push((dsd, out));
                    }
                }
            }
        }
        v
    }

    fn check_spec(filter: DsdFilter) {
        let s1 = stage1_taps();
        for (dsd, out) in pairs() {
            let stages = stage_rates(dsd, out);
            // The passband, through the whole cascade, within ±0.01 dB to 20 kHz.
            let dc = response_db(&s1, f64::from(dsd), 0.0)
                + stages.iter().map(|&fs| response_db(halving_taps(filter, fs), f64::from(fs), 0.0)).sum::<f64>();
            let mut f = 0.0;
            while f <= 20_000.0 {
                let h = response_db(&s1, f64::from(dsd), f)
                    + stages.iter().map(|&fs| response_db(halving_taps(filter, fs), f64::from(fs), f)).sum::<f64>();
                assert!((h - dc).abs() <= 0.01, "{filter:?} {dsd}→{out}: {f} Hz is {:.4} dB", h - dc);
                f += 250.0;
            }
            // Each halving stage rejects ≥ 140 dB above its output's Nyquist.
            for &fs in &stages {
                let mut f = f64::from(fs) / 4.0;
                while f <= f64::from(fs) / 2.0 {
                    let h = response_db(halving_taps(filter, fs), f64::from(fs), f);
                    assert!(h <= -140.0, "{filter:?} stage at {fs}: {f} Hz only {h:.1} dB");
                    f += f64::from(fs) / 400.0;
                }
            }
        }
    }

    #[test]
    fn precise_response_meets_the_spec() {
        check_spec(DsdFilter::Precise);
    }

    #[test]
    fn minimum_meets_the_spec_with_its_energy_early() {
        check_spec(DsdFilter::Minimum);
        for fs in [176_400u32, 192_000, 352_800] {
            let h = halving_taps(DsdFilter::Minimum, fs);
            let peak = h.iter().enumerate().fold((0, 0.0f64), |b, (i, &v)| if v.abs() > b.1 { (i, v.abs()) } else { b }).0;
            // Linear phase peaks at the centre (len / 2); minimum phase near the start.
            assert!(peak * 5 <= h.len(), "stage {fs}: peak tap {peak} of {}", h.len());
        }
    }

    /// The conversion's cost, every filter, DSD rate and output rate, release build:
    /// `cargo test --release convert -- --ignored cost --nocapture`.
    #[test]
    #[ignore]
    fn cost() {
        let secs = 4.0;
        for dsd in [2_822_400, 5_644_800, 11_289_600] {
            let bytes = sdm_sine(1000.0, 0.5, secs, dsd);
            let mut planar = bytes.clone();
            planar.extend_from_slice(&bytes);
            for filter in [DsdFilter::Standard, DsdFilter::Precise, DsdFilter::Minimum] {
                for out_rate in [88_200, 176_400, 352_800] {
                    let mut c = DsdToPcm::new(dsd, out_rate, 2, filter, 0.0).unwrap();
                    let mut out = Vec::new();
                    let t = std::time::Instant::now();
                    c.process(&planar, bytes.len(), &mut out);
                    let used = t.elapsed().as_secs_f64() / secs * 100.0;
                    println!("{filter:?} DSD{} → {:.1} kHz stereo: {used:.2}% of one core", dsd / 44_100, f64::from(out_rate) / 1000.0);
                }
            }
        }
    }

    /// Plain 2:1 FIR decimation: the output at every second input.
    fn direct_form(taps: &[f64], input: &[f64]) -> Vec<f64> {
        (1..input.len())
            .step_by(2)
            .map(|n| taps.iter().enumerate().map(|(k, h)| h * if k <= n { input[n - k] } else { 0.0 }).sum())
            .collect()
    }

    /// dsd2pcm's stage as first written: a byte FIFO, the older half
    /// bit-reversed in place.
    struct ReferenceStage8 {
        fifo: [u8; 16],
        pos: usize,
    }

    impl ReferenceStage8 {
        fn push(&mut self, byte: u8) -> f64 {
            let t = ctables();
            let p = self.pos;
            self.fifo[p] = byte;
            let q = p.wrapping_sub(CTABLES) & 15;
            self.fifo[q] = self.fifo[q].reverse_bits();
            let mut acc = 0.0;
            for (i, table) in t.iter().enumerate() {
                let b1 = self.fifo[p.wrapping_sub(i) & 15];
                let b2 = self.fifo[p.wrapping_sub(CTABLES * 2 - 1).wrapping_add(i) & 15];
                acc += table[b1 as usize] + table[b2 as usize];
            }
            self.pos = (p + 1) & 15;
            acc
        }
    }

    #[test]
    fn stage8_is_dsd2pcm_exactly() {
        let mut seed = 7u64;
        let mut reference = ReferenceStage8 { fifo: [SILENCE; 16], pos: 0 };
        let mut stage = Stage8::new();
        for n in 0..100_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let byte = (seed >> 56) as u8;
            assert_eq!(stage.push(byte).to_bits(), reference.push(byte).to_bits(), "byte {n}");
        }
    }

    impl Kernel {
        fn push(self, h: &mut Halve, x: f64) -> Option<f64> {
            match self {
                Kernel::Plain => h.push::<false>(x),
                // SAFETY: only listed by `available` when the CPU has them.
                #[cfg(target_arch = "x86_64")]
                Kernel::Avx2 => unsafe { avx2::push(h, x) },
            }
        }
    }

    #[test]
    fn every_kernel_converts_alike() {
        let bytes = sdm_sine(1000.0, 0.5, 0.2, 11_289_600);
        let run = |kernel| {
            let mut c = DsdToPcm::new(11_289_600, 88_200, 1, DsdFilter::Precise, 0.0).unwrap();
            c.kernel = kernel;
            let mut out = Vec::new();
            c.process(&bytes, bytes.len(), &mut out);
            out
        };
        let plain = run(Kernel::Plain);
        for k in Kernel::available() {
            let got = run(k);
            assert_eq!(got.len(), plain.len());
            assert!(got.iter().zip(&plain).all(|(a, b)| (a - b).abs() < 1e-6), "{k:?}");
        }
    }

    #[test]
    fn halving_is_the_plain_fir() {
        let mut seed = 1u64;
        let input: Vec<f64> = (0..2001)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5
            })
            .collect();
        let tap_sets = [standard_halfband_ref(), halving_taps(DsdFilter::Precise, 352_800), halving_taps(DsdFilter::Minimum, 1_411_200)];
        for (taps, kernel) in tap_sets.into_iter().flat_map(|t| Kernel::available().into_iter().map(move |k| (t, k))) {
            let mut h = Halve::new(taps);
            let got: Vec<f64> = input.iter().filter_map(|&x| kernel.push(&mut h, x)).collect();
            let want = direct_form(taps, &input);
            assert_eq!(got.len(), want.len());
            for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                assert!((g - w).abs() < 1e-12, "{kernel:?}, {} taps, output {i}: {g} vs {w}", taps.len());
            }
        }
    }

    #[test]
    fn bad_ratio_is_refused() {
        assert!(DsdToPcm::new(2_822_400, 96_000, 2, DsdFilter::Standard, 0.0).is_err());
        assert!(DsdToPcm::new(2_822_400, 705_600, 2, DsdFilter::Standard, 0.0).is_err(), "4:1 is below the first stage");
    }

    #[test]
    fn pcm_rate_for_picks_the_family() {
        assert_eq!(pcm_rate_for(2_822_400, 176_400), 176_400);
        assert_eq!(pcm_rate_for(3_072_000, 88_200), 96_000);
        assert_eq!(pcm_rate_for(2_822_400, 352_800), 352_800);
        assert_eq!(pcm_rate_for(6_144_000, 176_400), 192_000);
    }
}
