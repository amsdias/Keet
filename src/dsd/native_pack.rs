//! Payload frames (16 DSD bits per channel per frame, `integer / 2^23`,
//! earlier bits first) packed into ALSA's native DSD formats. DSD_U32 holds
//! 32 bits per channel, so two consecutive frames; DSD_U16 one; DSD_U8 half
//! of one. Every ALSA DSD format is MSB-first in time within a byte; the
//! U16/U32 ones differ in byte order.

use super::NativeDsdFormat;

/// DSD silence, one byte.
const SILENCE: u8 = 0x69;

/// Pack whole payload frames from `payload` (interleaved, `channels` wide)
/// into `out`; returns the bytes written. U32 packs frames in pairs: an odd
/// last frame is not packed (it goes in the next call, with the frame after
/// it) — `bytes / (2 * channels)` is the frames consumed in every format.
pub fn pack_native(payload: &[f32], channels: usize, format: NativeDsdFormat, out: &mut [u8]) -> usize {
    if matches!(format, NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb) {
        // ASIO's buffers are planar: `asio_logic::pack_dsd_planar` packs them.
        return 0;
    }
    let ch = channels.max(1);
    let bits = |v: f32| (v * 8_388_608.0) as u32 as u16;
    let frames = payload.len() / ch;
    // Bytes one frame takes in every format; U32 moves two frames at a time.
    let step = if matches!(format, NativeDsdFormat::U32Be | NativeDsdFormat::U32Le) { 2 } else { 1 };
    let fit = (out.len() / (2 * ch)).min(frames) / step * step;
    let mut o = 0;
    for f in (0..fit).step_by(step) {
        match format {
            NativeDsdFormat::U32Be | NativeDsdFormat::U32Le => {
                for c in 0..ch {
                    let w = u32::from(bits(payload[f * ch + c])) << 16 | u32::from(bits(payload[(f + 1) * ch + c]));
                    let b = if format == NativeDsdFormat::U32Be { w.to_be_bytes() } else { w.to_le_bytes() };
                    out[o..o + 4].copy_from_slice(&b);
                    o += 4;
                }
            }
            NativeDsdFormat::U16Be | NativeDsdFormat::U16Le => {
                for c in 0..ch {
                    let w = bits(payload[f * ch + c]);
                    let b = if format == NativeDsdFormat::U16Be { w.to_be_bytes() } else { w.to_le_bytes() };
                    out[o..o + 2].copy_from_slice(&b);
                    o += 2;
                }
            }
            NativeDsdFormat::U8 | NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb => {
                // Two samples in time: every channel's first byte, then its second.
                for half in 0..2 {
                    for c in 0..ch {
                        out[o] = bits(payload[f * ch + c]).to_be_bytes()[half];
                        o += 1;
                    }
                }
            }
        }
    }
    o
}

/// `frames` payload frames' worth of DSD silence for `channels` channels.
pub fn silence_native(_format: NativeDsdFormat, channels: usize, frames: usize, out: &mut [u8]) {
    // 0x69 in every byte: the same in every format and byte order.
    let n = (frames * channels * 2).min(out.len());
    out[..n].fill(SILENCE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use NativeDsdFormat::*;

    fn p(v: u16) -> f32 {
        f32::from(v) / 8_388_608.0
    }

    /// Two frames, two channels: ch0 0xABCD then 0x5678, ch1 0x1234 then 0x9ABC.
    fn two_frames() -> [f32; 4] {
        [p(0xABCD), p(0x1234), p(0x5678), p(0x9ABC)]
    }

    #[test]
    fn u32_packs_two_frames_per_word() {
        let mut out = [0u8; 8];
        assert_eq!(pack_native(&two_frames(), 2, U32Be, &mut out), 8);
        assert_eq!(out, [0xAB, 0xCD, 0x56, 0x78, 0x12, 0x34, 0x9A, 0xBC]);
        assert_eq!(pack_native(&two_frames(), 2, U32Le, &mut out), 8);
        assert_eq!(out, [0x78, 0x56, 0xCD, 0xAB, 0xBC, 0x9A, 0x34, 0x12]);
    }

    #[test]
    fn u16_packs_one_frame_per_word() {
        let mut out = [0u8; 8];
        assert_eq!(pack_native(&two_frames(), 2, U16Be, &mut out), 8);
        assert_eq!(out, [0xAB, 0xCD, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC]);
        assert_eq!(pack_native(&two_frames(), 2, U16Le, &mut out), 8);
        assert_eq!(out, [0xCD, 0xAB, 0x34, 0x12, 0x78, 0x56, 0xBC, 0x9A]);
    }

    #[test]
    fn u8_splits_a_frame_in_time_order() {
        let mut out = [0u8; 8];
        assert_eq!(pack_native(&two_frames(), 2, U8, &mut out), 8);
        assert_eq!(out, [0xAB, 0x12, 0xCD, 0x34, 0x56, 0x9A, 0x78, 0xBC]);
    }

    #[test]
    fn u32_keeps_an_odd_last_frame_for_the_next_call() {
        let three = [p(0xABCD), p(0x1234), p(0x5678), p(0x9ABC), p(0x1111), p(0x2222)];
        let mut out = [0u8; 16];
        let n = pack_native(&three, 2, U32Be, &mut out);
        assert_eq!(n, 8, "one word per channel: frames 0 and 1");
        assert_eq!(n / (2 * 2), 2, "two frames consumed");
    }

    #[test]
    fn out_too_small_packs_what_fits() {
        let mut out = [0u8; 4];
        assert_eq!(pack_native(&two_frames(), 2, U16Be, &mut out), 4, "one frame");
        assert_eq!(out, [0xAB, 0xCD, 0x12, 0x34]);
    }

    #[test]
    fn silence_is_0x69() {
        let mut out = [0u8; 12];
        silence_native(U32Le, 2, 3, &mut out);
        assert!(out.iter().all(|&b| b == 0x69));
    }
}
