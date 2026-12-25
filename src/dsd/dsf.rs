//! DSF (Sony's DSD Stream File): `DSD ` / `fmt ` / `data` chunks,
//! little-endian, LSB-first bits, block-interleaved per channel; ID3v2 at
//! the metadata offset.

use symphonia::core::errors::Result;
use symphonia::core::formats::probe::{ProbeDataMatchSpec, ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia::core::formats::{FormatId, FormatInfo, FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadBytes, ScopedStream};

use super::{go_to, refuse, DsdReader, Interleave, Layout, MAX_ID3};

const INFO: FormatInfo = FormatInfo {
    format: FormatId::new(symphonia::core::common::FourCc::new(*b"DSF ")),
    short_name: "dsf",
    long_name: "DSD Stream File",
};

/// The DSF reader (registered in `codecs::probe`).
pub struct DsfReader<'s>(DsdReader<'s>);

impl<'s> DsfReader<'s> {
    pub fn try_new(mut mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        let file_len = mss.byte_len();
        // Where the DSF itself starts: behind a tag someone put in front of it.
        let base = mss.pos();
        if mss.read_quad_bytes()? != *b"DSD " {
            return refuse("dsf: not a DSF file");
        }
        let dsd_size = mss.read_u64()?;
        let _total = mss.read_u64()?;
        let meta_at = mss.read_u64()?;
        if dsd_size != 28 || mss.read_quad_bytes()? != *b"fmt " {
            return refuse("dsf: damaged header");
        }
        let fmt_size = mss.read_u64()?;
        let _version = mss.read_u32()?;
        let format_id = mss.read_u32()?;
        let channel_type = mss.read_u32()?;
        let channels = mss.read_u32()?;
        let rate = mss.read_u32()?;
        let bits = mss.read_u32()?;
        let samples = mss.read_u64()?;
        let block = mss.read_u32()?;
        let _reserved = mss.read_u32()?;
        if format_id != 0 || bits != 1 {
            return refuse(&format!("dsf: format {format_id}, {bits} bits per sample (only raw 1-bit DSD)"));
        }
        if fmt_size != 52 {
            return refuse("dsf: damaged fmt chunk");
        }
        if mss.read_quad_bytes()? != *b"data" {
            return refuse("dsf: no data chunk");
        }
        let data_size = mss.read_u64()?;
        let layout = Layout {
            channels,
            centre_bass: channel_type == 5,
            rate,
            samples,
            data_start: base + 28 + 52 + 12,
            data_len: data_size.checked_sub(12).ok_or(symphonia::core::errors::Error::DecodeError("dsf: damaged data chunk"))?,
            interleave: Interleave::Block { block },
        };
        layout.check(file_len, "dsf")?;
        // The ID3 tag at the metadata offset, if it is inside the file (and
        // there is a way back from it to the audio).
        let tag_at = base.saturating_add(meta_at);
        let id3 = match file_len {
            Some(len) if meta_at > 0 && tag_at < len && len - tag_at <= MAX_ID3 && mss.is_seekable() => {
                go_to(&mut mss, tag_at)?;
                let mut tag = vec![0u8; (len - tag_at) as usize];
                mss.read_buf_exact(&mut tag).ok().map(|_| tag)
            }
            _ => None,
        };
        let metadata = opts.external_data.metadata.unwrap_or_default();
        Ok(Self(DsdReader::new(mss, &INFO, layout, metadata, id3)?))
    }
}

super::delegate_reader!(DsfReader);

impl Scoreable for DsfReader<'_> {
    fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for DsfReader<'_> {
    fn try_probe_new(mss: MediaSourceStream<'_>, opts: FormatOptions) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(DsfReader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[ProbeFormatData {
            spec: ProbeDataMatchSpec { extensions: &["dsf"], mime_types: &["audio/dsf", "audio/x-dsf"], markers: &[b"DSD "] },
            info: INFO,
        }]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use symphonia::core::errors::{Error, SeekErrorKind};
    use symphonia::core::formats::{SeekMode, SeekTo};
    use symphonia::core::units::Timestamp;

    /// A DSF file: `samples` per channel, channel c's bytes all `fill(c)`
    /// (as stored: LSB-first), blocks padded as the format does.
    pub(crate) fn make_dsf(channels: u32, rate: u32, samples: u64, block: u32, fill: impl Fn(u32, u64) -> u8, id3: Option<&[u8]>) -> Vec<u8> {
        let bytes_per_ch = samples.div_ceil(8);
        let blocks = bytes_per_ch.div_ceil(u64::from(block));
        let mut data = Vec::new();
        for b in 0..blocks {
            for c in 0..channels {
                for i in 0..u64::from(block) {
                    let at = b * u64::from(block) + i;
                    data.push(if at < bytes_per_ch { fill(c, at) } else { 0 });
                }
            }
        }
        let data_chunk = 12 + data.len() as u64;
        let meta_at = if id3.is_some() { 28 + 52 + data_chunk } else { 0 };
        let total = 28 + 52 + data_chunk + id3.map_or(0, |t| t.len() as u64);
        let mut f = Vec::new();
        f.extend_from_slice(b"DSD ");
        f.extend_from_slice(&28u64.to_le_bytes());
        f.extend_from_slice(&total.to_le_bytes());
        f.extend_from_slice(&meta_at.to_le_bytes());
        f.extend_from_slice(b"fmt ");
        f.extend_from_slice(&52u64.to_le_bytes());
        for v in [1u32, 0, if channels == 2 { 2 } else { channels }, channels, rate, 1] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&samples.to_le_bytes());
        f.extend_from_slice(&block.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(b"data");
        f.extend_from_slice(&data_chunk.to_le_bytes());
        f.extend_from_slice(&data);
        if let Some(t) = id3 {
            f.extend_from_slice(t);
        }
        f
    }

    /// An ID3v2.3 tag holding only TIT2 = `title`.
    pub(crate) fn id3_title(title: &str) -> Vec<u8> {
        let mut frame = vec![0u8]; // ISO-8859-1
        frame.extend_from_slice(title.as_bytes());
        let mut body = Vec::new();
        body.extend_from_slice(b"TIT2");
        body.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&frame);
        let n = body.len() as u32;
        let mut t = b"ID3\x03\x00\x00".to_vec();
        t.extend_from_slice(&[(n >> 21 & 0x7f) as u8, (n >> 14 & 0x7f) as u8, (n >> 7 & 0x7f) as u8, (n & 0x7f) as u8]);
        t.extend_from_slice(&body);
        t
    }

    pub(crate) fn open(bytes: Vec<u8>) -> Result<DsfReader<'static>> {
        let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(bytes)), Default::default());
        DsfReader::try_new(mss, FormatOptions::default())
    }

    /// A stream that only goes forward: a server that takes no ranges.
    struct OneWay(std::io::Cursor<Vec<u8>>);
    impl std::io::Read for OneWay {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl std::io::Seek for OneWay {
        fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "one way"))
        }
    }
    impl symphonia::core::io::MediaSource for OneWay {
        fn is_seekable(&self) -> bool {
            false
        }
        fn byte_len(&self) -> Option<u64> {
            Some(self.0.get_ref().len() as u64)
        }
    }

    /// `file` opened through Keet's probe, as a track is.
    pub(crate) fn probed(file: Vec<u8>, ext: &str, one_way: bool) -> Result<Box<dyn FormatReader>> {
        let cursor = std::io::Cursor::new(file);
        let source: Box<dyn MediaSource> = if one_way { Box::new(OneWay(cursor)) } else { Box::new(cursor) };
        let mut hint = symphonia::core::formats::probe::Hint::new();
        hint.with_extension(ext);
        crate::codecs::probe().probe(&hint, MediaSourceStream::new(source, Default::default()), Default::default(), Default::default())
    }

    /// Every packet's bytes, one after another.
    pub(crate) fn audio(r: &mut dyn FormatReader) -> Vec<u8> {
        std::iter::from_fn(|| r.next_packet().unwrap()).flat_map(|p| p.data.to_vec()).collect()
    }

    pub(crate) fn titles(r: &mut dyn FormatReader) -> Vec<String> {
        crate::metadata::revisions_newest_first(r)
            .iter()
            .flat_map(|r| r.media.tags.iter())
            .filter_map(|t| match &t.std {
                Some(symphonia::core::meta::StandardTag::TrackTitle(s)) => Some(s.to_string()),
                _ => None,
            })
            .collect()
    }

    fn params(r: &DsfReader) -> symphonia::core::codecs::audio::AudioCodecParameters {
        r.tracks()[0].codec_params.as_ref().and_then(|c| c.audio()).cloned().unwrap()
    }

    #[test]
    fn dsf_header_reads_rate_channels_and_length() {
        let r = open(make_dsf(2, 2_822_400, 10_000, 4096, |_, _| 0x69, None)).unwrap();
        let p = params(&r);
        assert_eq!(p.codec, super::super::CODEC_DSD);
        assert_eq!(p.sample_rate, Some(2_822_400));
        assert_eq!(p.channels.as_ref().map(|c| c.count()), Some(2));
        assert_eq!(p.bits_per_sample, Some(1));
        assert_eq!(r.tracks()[0].num_frames, Some(10_000));
    }

    #[test]
    fn dsf_block_interleave_becomes_planar_msb_first() {
        let mut r = open(make_dsf(2, 2_822_400, 4096 * 8, 4096, |c, _| if c == 0 { 0x01 } else { 0xF0 }, None)).unwrap();
        let p = r.next_packet().unwrap().unwrap();
        let n = p.data.len() / 2;
        assert_eq!(n, 4096);
        assert!(p.data[..n].iter().all(|&b| b == 0x80), "channel 0 bit-reversed");
        assert!(p.data[n..].iter().all(|&b| b == 0x0F), "channel 1 bit-reversed");
    }

    #[test]
    fn dsf_last_block_padding_is_trimmed() {
        let mut r = open(make_dsf(2, 2_822_400, 10_000, 4096, |_, _| 0x69, None)).unwrap();
        let mut total = 0;
        while let Some(p) = r.next_packet().unwrap() {
            total += p.dur.get();
        }
        assert_eq!(total, 10_000);
    }

    #[test]
    fn lying_sizes_are_refused() {
        // Data size beyond the file.
        let mut f = make_dsf(2, 2_822_400, 10_000, 4096, |_, _| 0, None);
        f.truncate(f.len() - 100);
        assert!(open(f).is_err());
        // No channels; block size 0; not a DSD rate.
        assert!(open(make_dsf(0, 2_822_400, 10_000, 4096, |_, _| 0, None)).is_err());
        let zero_block: Vec<u8> = make_dsf(2, 2_822_400, 10_000, 4096, |_, _| 0, None).into_iter().enumerate().map(|(i, b)| if (72..76).contains(&i) { 0 } else { b }).collect();
        assert!(open(zero_block).is_err());
        assert!(open(make_dsf(2, 96_000, 10_000, 4096, |_, _| 0, None)).is_err());
        // Too short to hold a header.
        assert!(open(b"DSD ".to_vec()).is_err());
    }

    #[test]
    fn seek_lands_on_the_sample() {
        let mut r = open(make_dsf(2, 2_822_400, 100_000, 4096, |_, at| at as u8, None)).unwrap();
        let s = r.seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(70_000), track_id: 0 }).unwrap();
        assert_eq!(s.actual_ts.get(), 70_000);
        let p = r.next_packet().unwrap().unwrap();
        assert_eq!(p.pts.get(), 70_000);
        // Byte 8750 of channel 0, as stored then bit-reversed.
        assert_eq!(p.data[0], (8750u64 as u8).reverse_bits());
    }

    #[test]
    fn id3_reaches_the_metadata() {
        let tag = id3_title("Aria");
        let mut r = open(make_dsf(2, 2_822_400, 10_000, 4096, |_, _| 0x69, Some(&tag))).unwrap();
        let revs = crate::metadata::revisions_newest_first(&mut r);
        let title = revs.iter().flat_map(|r| r.media.tags.iter()).find_map(|t| match &t.std {
            Some(symphonia::core::meta::StandardTag::TrackTitle(s)) => Some(s.to_string()),
            _ => None,
        });
        assert_eq!(title.as_deref(), Some("Aria"));
    }

    /// Some taggers put an ID3v2 tag before the format's own header: read from
    /// the start of the file, the tag played as noise.
    #[test]
    fn a_tag_in_front_moves_the_audio_and_the_end_tag() {
        let file = make_dsf(2, 2_822_400, 100_000, 4096, |c, at| (at * 7) as u8 ^ c as u8, Some(&id3_title("Aria")));
        let plain = audio(&mut open(file.clone()).unwrap());
        let mut r = probed([id3_title("Front"), file].concat(), "dsf", false).unwrap();
        assert!(audio(r.as_mut()) == plain, "the same audio");
        assert!(titles(r.as_mut()).contains(&"Aria".to_string()), "{:?}", titles(r.as_mut()));
    }

    /// The tag at the end is read only where the way back is open: looking
    /// for it on a server that takes no ranges refused the whole file.
    #[test]
    fn a_one_way_stream_plays_without_its_end_tag() {
        let file = make_dsf(2, 2_822_400, 8 * 300_000, 4096, |c, at| (at * 7) as u8 ^ c as u8, Some(&id3_title("Aria")));
        let plain = audio(&mut open(file.clone()).unwrap());
        assert!(audio(probed(file.clone(), "dsf", true).unwrap().as_mut()) == plain);
        // A seek goes forward by reading on; back is refused, not taken and
        // then failed on by the next read.
        let mut r = probed(file, "dsf", true).unwrap();
        let mut to = |byte: i64| r.seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(byte * 8), track_id: 0 }).map(|_| r.next_packet());
        assert_eq!(to(200_000).unwrap().unwrap().unwrap().data[0], ((200_000u32 * 7) as u8).reverse_bits());
        assert!(matches!(to(0), Err(Error::SeekError(SeekErrorKind::ForwardOnly))));
    }

    /// Two four-channel layouts: 4 is quad, 5 is L R C LFE.
    #[test]
    fn the_channel_type_tells_quad_from_centre_and_bass() {
        use symphonia::core::audio::{Channels, Position};
        let front = Position::FRONT_LEFT | Position::FRONT_RIGHT;
        for (kind, rest) in [(4, Position::REAR_LEFT | Position::REAR_RIGHT), (5, Position::FRONT_CENTER | Position::LFE1)] {
            let mut f = make_dsf(4, 2_822_400, 10_000, 4096, |_, _| 0x69, None);
            f[48] = kind;
            assert_eq!(params(&open(f).unwrap()).channels, Some(Channels::Positioned(front | rest)), "type {kind}");
        }
    }

    /// The real files (`KEET_DSD_DIR=~/Music/local cargo test real_files_open -- --ignored`).
    #[test]
    #[ignore]
    fn real_files_open() {
        let dir = std::env::var("KEET_DSD_DIR").expect("KEET_DSD_DIR");
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase();
            if ext != "dsf" && ext != "dff" {
                continue;
            }
            let mss = MediaSourceStream::new(Box::new(std::fs::File::open(&p).unwrap()), Default::default());
            let mut hint = symphonia::core::formats::probe::Hint::new();
            hint.with_extension(&ext);
            let mut f = crate::codecs::probe().probe(&hint, mss, FormatOptions::default(), Default::default()).unwrap();
            let mut packets = 0;
            while f.next_packet().unwrap().is_some() {
                packets += 1;
            }
            println!("{}: {packets} packets", p.display());
            assert!(packets > 0);
        }
    }

    #[test]
    fn a_seek_lands_on_a_whole_payload_frame() {
        // DoP and native DSD frames are two bytes.
        let mut r = open(make_dsf(2, 2_822_400, 100_000, 4096, |_, at| at as u8, None)).unwrap();
        let s = r.seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(70_008), track_id: 0 }).unwrap();
        assert_eq!(s.actual_ts.get(), 70_000);
        assert_eq!(r.next_packet().unwrap().unwrap().data.len() % 4, 0);
    }

    /// A source counting the reads that reach it.
    struct Counted(std::io::Cursor<Vec<u8>>, std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl std::io::Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.read(buf)
        }
    }
    impl std::io::Seek for Counted {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }
    impl symphonia::core::io::MediaSource for Counted {
        fn is_seekable(&self) -> bool {
            true
        }
        fn byte_len(&self) -> Option<u64> {
            Some(self.0.get_ref().len() as u64)
        }
    }

    #[test]
    fn reading_on_keeps_the_read_buffer() {
        let file = make_dsf(2, 2_822_400, 8 * 4096 * 256, 4096, |_, at| at as u8, None);
        let (len, reads) = (file.len(), std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let mss = MediaSourceStream::new(Box::new(Counted(std::io::Cursor::new(file), reads.clone())), Default::default());
        let mut r = DsfReader::try_new(mss, FormatOptions::default()).unwrap();
        while r.next_packet().unwrap().is_some() {}
        let reads = reads.load(std::sync::atomic::Ordering::Relaxed);
        assert!(reads < len / 16_384, "{reads} reads for {len} bytes");
    }
}
