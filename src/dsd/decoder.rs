//! The DSD decoder: DSD packets (planar bytes, MSB-first — see `dsd`) in,
//! either converted PCM or 16-bit DSD "payload" frames out.
//!
//! Payload frames carry the DSD bits untouched for DoP and native output:
//! per channel per frame, the next 16 DSD bits (the earliest in bit 15) as
//! an integer divided by 2^23 — exact in f32 — at DSD rate / 16. The marker
//! byte DoP adds is the output's job, never the decoder's.
//!
//! Its codec parameters report the rate it OUTPUTS (the PCM rate, or DSD
//! rate / 16), not the file's DSD rate.

use std::sync::OnceLock;

use symphonia::core::audio::{AsGenericAudioBufferRef, AudioBuffer, AudioMut, AudioSpec, GenericAudioBufferRef};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult};
use symphonia::core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::errors::Result as SymResult;
use symphonia::core::packet::PacketRef;

use super::convert::{DsdFilter, DsdToPcm};

/// What the decoder outputs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DsdOutput {
    Pcm { rate: u32, filter: DsdFilter, gain_db: f32 },
    Payload,
}

/// The conversion settings registry-made decoders use (`config.json`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcmSettings {
    /// The wanted PCM rate (88_200, 176_400 or 352_800; mapped to the
    /// stream's family by `convert::pcm_rate_for`).
    pub rate: u32,
    pub filter: DsdFilter,
    pub gain_db: f32,
}

static SETTINGS: OnceLock<PcmSettings> = OnceLock::new();

/// Set once at startup, before anything decodes.
pub fn set_pcm_settings(rate: u32, filter: DsdFilter, gain_db: f32) {
    let _ = SETTINGS.set(PcmSettings { rate, filter, gain_db });
}

/// The settings in force (defaults until set: 88.2 kHz, standard, 0 dB).
pub fn pcm_settings() -> PcmSettings {
    *SETTINGS.get_or_init(|| PcmSettings { rate: 88_200, filter: DsdFilter::Precise, gain_db: 0.0 })
}

/// 64, 128, … for a DSD rate: its multiple of 44.1 or 48 kHz.
pub fn dsd_multiple(rate: u32) -> u32 {
    if rate.is_multiple_of(44_100) { rate / 44_100 } else { rate / 48_000 }
}

/// `"DSD64"`, `"DSD128"`, … for a DSD rate (either family).
pub fn dsd_label(rate: u32) -> String {
    format!("DSD{}", dsd_multiple(rate))
}

pub struct DsdDecoder {
    /// What it outputs: the rate is the OUTPUT rate.
    params: AudioCodecParameters,
    channels: usize,
    pcm: Option<DsdToPcm>,
    buf: AudioBuffer<f32>,
    /// Scratch: interleaved PCM before it is split into planes.
    inter: Vec<f32>,
}

const INFO: CodecInfo = CodecInfo { short_name: "dsd", long_name: "DSD (1-bit)", profiles: &[] };

impl DsdDecoder {
    pub fn with_output(params: &AudioCodecParameters, out: DsdOutput) -> Result<Self, String> {
        let dsd_rate = params.sample_rate.ok_or("DSD: no sample rate")?;
        let chans = params.channels.clone().ok_or("DSD: no channels")?;
        let channels = chans.count();
        if channels == 0 {
            return Err("DSD: no channels".into());
        }
        let (rate, pcm) = match out {
            DsdOutput::Pcm { rate, filter, gain_db } => {
                let rate = super::convert::pcm_rate_for(dsd_rate, rate);
                (rate, Some(DsdToPcm::new(dsd_rate, rate, channels, filter, gain_db)?))
            }
            DsdOutput::Payload => (dsd_rate / 16, None),
        };
        let mut p = params.clone();
        p.with_sample_rate(rate).with_bits_per_sample(if pcm.is_some() { 32 } else { 16 });
        Ok(Self {
            params: p,
            channels,
            pcm,
            buf: AudioBuffer::new(AudioSpec::new(rate, chans), PACKET_FRAMES),
            inter: Vec::new(),
        })
    }

    fn decode_inner(&mut self, data: &[u8]) {
        let ch = self.channels;
        let n = data.len() / ch;
        self.buf.clear();
        match &mut self.pcm {
            Some(conv) => {
                self.inter.clear();
                conv.process(data, n, &mut self.inter);
                let frames = self.inter.len() / ch;
                self.fill(frames, |inter, c, i| inter[i * ch + c]);
            }
            None => {
                let frames = n.div_ceil(2);
                let byte = |c: usize, i: usize| data.get(c * n + i).copied().filter(|_| i < n).unwrap_or(super::convert::SILENCE);
                self.inter.clear();
                for i in 0..frames {
                    for c in 0..ch {
                        let word = u32::from(byte(c, 2 * i)) << 8 | u32::from(byte(c, 2 * i + 1));
                        self.inter.push(word as f32 / 8_388_608.0);
                    }
                }
                self.fill(frames, |inter, c, i| inter[i * ch + c]);
            }
        }
    }

    /// Put `frames` frames from `inter` into the planar buffer.
    fn fill(&mut self, frames: usize, at: impl Fn(&[f32], usize, usize) -> f32) {
        if self.buf.capacity() < frames {
            self.buf.grow_capacity(frames);
        }
        self.buf.render_uninit(Some(frames));
        for c in 0..self.channels {
            if let Some(plane) = self.buf.plane_mut(c) {
                for (i, slot) in plane.iter_mut().enumerate().take(frames) {
                    *slot = at(&self.inter, c, i);
                }
            }
        }
    }
}

/// Frames a packet decodes to at most (4096 bytes per channel, PCM at 8:1).
const PACKET_FRAMES: usize = 4096;

impl AudioDecoder for DsdDecoder {
    fn reset(&mut self) {
        if let Some(c) = &mut self.pcm {
            c.reset();
        }
    }

    fn codec_info(&self) -> &CodecInfo {
        &INFO
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> SymResult<GenericAudioBufferRef<'_>> {
        self.decode_inner(packet.data);
        Ok(self.buf.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for DsdDecoder {
    fn try_registry_new(params: &AudioCodecParameters, _opts: &AudioDecoderOptions) -> SymResult<Box<dyn AudioDecoder>> {
        let s = pcm_settings();
        let out = DsdOutput::Pcm { rate: s.rate, filter: s.filter, gain_db: s.gain_db };
        DsdDecoder::with_output(params, out)
            .map(|d| Box::new(d) as Box<dyn AudioDecoder>)
            .map_err(|e| symphonia::core::errors::Error::DecodeError(Box::leak(e.into_boxed_str())))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[SupportedAudioCodec { id: super::CODEC_DSD, info: INFO }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::audio::Audio;
    use symphonia::core::packet::Packet;
    use symphonia::core::units::{Duration, Timestamp};

    fn params(rate: u32, channels: u32) -> AudioCodecParameters {
        let mut p = AudioCodecParameters::new();
        p.for_codec(super::super::CODEC_DSD)
            .with_sample_rate(rate)
            .with_bits_per_sample(1)
            .with_channels(super::super::dsd_channels(channels, false));
        p
    }

    fn decode_f32(dec: &mut dyn AudioDecoder, planar: Vec<u8>, n: usize) -> (u32, Vec<Vec<f32>>) {
        let pk = Packet::new(0, Timestamp::new(0), Duration::new(n as u64 * 8), planar);
        let buf = dec.decode(&pk).unwrap();
        let rate = buf.spec().rate();
        let mut planes = Vec::new();
        let symphonia::core::audio::GenericAudioBufferRef::F32(b) = buf else { panic!("f32 output") };
        for c in 0..b.num_planes() {
            planes.push(b.plane(c).unwrap().to_vec());
        }
        (rate, planes)
    }

    #[test]
    fn payload_frames_hold_sixteen_bits_exactly() {
        let mut d = DsdDecoder::with_output(&params(2_822_400, 2), DsdOutput::Payload).unwrap();
        let (_, planes) = decode_f32(&mut d, vec![0xAB, 0xCD, 0x12, 0x34], 2);
        assert_eq!(planes[0], vec![0xABCD as f32 / 8_388_608.0]);
        assert_eq!(planes[1], vec![0x1234 as f32 / 8_388_608.0]);
    }

    #[test]
    fn payload_rate_is_dsd_rate_over_16() {
        let mut d = DsdDecoder::with_output(&params(2_822_400, 2), DsdOutput::Payload).unwrap();
        assert_eq!(d.codec_params().sample_rate, Some(176_400));
        let (rate, _) = decode_f32(&mut d, vec![0x69; 8], 4);
        assert_eq!(rate, 176_400);
    }

    #[test]
    fn an_odd_last_byte_is_padded_with_silence() {
        let mut d = DsdDecoder::with_output(&params(2_822_400, 1), DsdOutput::Payload).unwrap();
        let (_, planes) = decode_f32(&mut d, vec![0xAB, 0xCD, 0xEF], 3);
        assert_eq!(planes[0], vec![0xABCD as f32 / 8_388_608.0, 0xEF69 as f32 / 8_388_608.0]);
    }

    #[test]
    fn pcm_output_converts_at_the_rate_asked() {
        let mut d = DsdDecoder::with_output(
            &params(2_822_400, 1),
            DsdOutput::Pcm { rate: 176_400, filter: DsdFilter::Standard, gain_db: 0.0 },
        )
        .unwrap();
        assert_eq!(d.codec_params().sample_rate, Some(176_400));
        let (rate, planes) = decode_f32(&mut d, vec![0x69; 4096], 4096);
        assert_eq!(rate, 176_400);
        assert_eq!(planes[0].len(), 4096 * 8 / 16);
    }

    #[test]
    fn a_dsf_plays_through_the_registries() {
        let file = super::super::dsf::tests::make_dsf(2, 2_822_400, 80_000, 4096, |_, i| (i as u8).wrapping_mul(37), None);
        let mss = symphonia::core::io::MediaSourceStream::new(Box::new(std::io::Cursor::new(file)), Default::default());
        let mut hint = symphonia::core::formats::probe::Hint::new();
        hint.with_extension("dsf");
        let mut f = crate::codecs::probe().probe(&hint, mss, Default::default(), Default::default()).unwrap();
        let track = f.default_track(symphonia::core::formats::TrackType::Audio).unwrap().clone();
        let p = track.codec_params.as_ref().and_then(|c| c.audio()).unwrap().clone();
        let mut dec = crate::codecs::codecs().make_audio_decoder(&p, &Default::default()).unwrap();
        let mut energy = 0.0f64;
        while let Some(pk) = f.next_packet().unwrap() {
            let buf = dec.decode(&pk).unwrap();
            let mut v = vec![0.0f32; buf.samples_interleaved()];
            buf.copy_to_slice_interleaved(&mut v);
            energy += v.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
        }
        assert!(energy > 0.0, "decoded PCM");
    }

    #[test]
    fn labels() {
        assert_eq!(dsd_label(2_822_400), "DSD64");
        assert_eq!(dsd_label(11_289_600), "DSD256");
        assert_eq!(dsd_label(3_072_000), "DSD64");
    }
}
