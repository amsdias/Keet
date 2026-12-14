//! DFF (Philips DSDIFF): IFF `FRM8`/`DSD `, big-endian, MSB-first,
//! byte-interleaved; `PROP` holds `FS`, `CHNL`, `CMPR` (only uncompressed
//! `DSD `; DST is refused); an `ID3 ` chunk carries tags.

use std::io::{Seek, SeekFrom};

use symphonia::core::errors::{Error, Result};
use symphonia::core::formats::probe::{ProbeDataMatchSpec, ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia::core::formats::{FormatId, FormatInfo, FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadBytes, ScopedStream};

use super::{refuse, DsdReader, Interleave, Layout, MAX_ID3};

const INFO: FormatInfo = FormatInfo {
    format: FormatId::new(symphonia::core::common::FourCc::new(*b"DFF ")),
    short_name: "dff",
    long_name: "DSD Interchange File Format",
};

/// The DFF reader (registered in `codecs::probe`).
pub struct DffReader<'s>(DsdReader<'s>);

impl<'s> DffReader<'s> {
    pub fn try_new(mut mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        let file_len = mss.byte_len();
        if mss.read_quad_bytes()? != *b"FRM8" {
            return refuse("dff: not a DFF file");
        }
        let frm_size = mss.read_be_u64()?;
        if mss.read_quad_bytes()? != *b"DSD " {
            return refuse("dff: not a DSD file");
        }
        // Never past the file: some files overstate FRM8 (the dff crate's
        // own 1kHz.dff) while every chunk inside is whole.
        let end = 12u64.saturating_add(frm_size).min(file_len.unwrap_or(u64::MAX));
        let (mut rate, mut channels, mut compressed) = (None, None, None);
        let (mut data, mut id3) = (None, None);
        // Top-level chunks, then PROP's.
        let mut pos = 16u64;
        while pos + 12 <= end {
            mss.seek(SeekFrom::Start(pos))?;
            let id = mss.read_quad_bytes()?;
            let size = mss.read_be_u64()?;
            let body = pos + 12;
            let next = body.checked_add(size).and_then(|n| n.checked_add(size & 1)).ok_or(Error::DecodeError("dff: chunk size"))?;
            match &id {
                b"PROP" => {
                    if mss.read_quad_bytes()? != *b"SND " {
                        return refuse("dff: PROP is not SND");
                    }
                    let mut p = body + 4;
                    while p + 12 <= body + size {
                        mss.seek(SeekFrom::Start(p))?;
                        let sid = mss.read_quad_bytes()?;
                        let ssize = mss.read_be_u64()?;
                        match &sid {
                            b"FS  " => rate = Some(mss.read_be_u32()?),
                            b"CHNL" => channels = Some(u32::from(mss.read_be_u16()?)),
                            b"CMPR" => compressed = Some(mss.read_quad_bytes()?),
                            _ => {}
                        }
                        p = p.checked_add(12 + ssize + (ssize & 1)).ok_or(Error::DecodeError("dff: chunk size"))?;
                    }
                }
                b"DSD " => data = Some((body, size)),
                b"DST " => compressed = Some(*b"DST "),
                b"ID3 " if size <= MAX_ID3 => {
                    let mut tag = vec![0u8; size as usize];
                    if mss.read_buf_exact(&mut tag).is_ok() {
                        id3 = Some(tag);
                    }
                }
                _ => {}
            }
            pos = next;
        }
        match compressed {
            Some(c) if c == *b"DSD " => {}
            Some(c) if c == *b"DST " => return refuse("dff: DST-compressed DFF is not supported"),
            Some(c) => return refuse(&format!("dff: compression {}", String::from_utf8_lossy(&c))),
            None => return refuse("dff: no CMPR chunk"),
        }
        let (Some(rate), Some(channels), Some((data_start, data_len))) = (rate, channels, data) else {
            return refuse("dff: missing FS, CHNL or the DSD data");
        };
        let samples = if channels == 0 { 0 } else { data_len / u64::from(channels) * 8 };
        let layout = Layout { channels, rate, samples, data_start, data_len, interleave: Interleave::Byte };
        layout.check(file_len, "dff")?;
        let metadata = opts.external_data.metadata.unwrap_or_default();
        Ok(Self(DsdReader::new(mss, &INFO, layout, metadata, id3)?))
    }
}

super::delegate_reader!(DffReader);

impl Scoreable for DffReader<'_> {
    fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for DffReader<'_> {
    fn try_probe_new(mss: MediaSourceStream<'_>, opts: FormatOptions) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(DffReader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[ProbeFormatData {
            spec: ProbeDataMatchSpec { extensions: &["dff"], mime_types: &["audio/dff", "audio/x-dff"], markers: &[b"FRM8"] },
            info: INFO,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::formats::{SeekMode, SeekTo};
    use symphonia::core::units::Timestamp;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = id.to_vec();
        c.extend_from_slice(&(body.len() as u64).to_be_bytes());
        c.extend_from_slice(body);
        if body.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    /// A DFF file: `bytes_per_ch` bytes per channel, byte `i` of channel `c`
    /// = `fill(c, i)`, byte-interleaved.
    fn make_dff(channels: u16, rate: u32, bytes_per_ch: usize, cmpr: &[u8; 4], fill: impl Fn(u16, usize) -> u8, id3: Option<&[u8]>) -> Vec<u8> {
        let mut prop = b"SND ".to_vec();
        prop.extend(chunk(b"FS  ", &rate.to_be_bytes()));
        let mut chnl = channels.to_be_bytes().to_vec();
        for i in 0..channels {
            chnl.extend_from_slice(if i == 0 { b"SLFT" } else { b"SRGT" });
        }
        prop.extend(chunk(b"CHNL", &chnl));
        let mut c = cmpr.to_vec();
        c.extend_from_slice(&[0, 0]);
        prop.extend(chunk(b"CMPR", &c));
        let mut data = Vec::new();
        for i in 0..bytes_per_ch {
            for ch in 0..channels {
                data.push(fill(ch, i));
            }
        }
        let mut body = b"DSD ".to_vec();
        body.extend(chunk(b"FVER", &0x0105_0000u32.to_be_bytes()));
        body.extend(chunk(b"PROP", &prop));
        body.extend(chunk(if cmpr == b"DST " { b"DST " } else { b"DSD " }, &data));
        if let Some(t) = id3 {
            body.extend(chunk(b"ID3 ", t));
        }
        chunk(b"FRM8", &body)
    }

    fn open(bytes: Vec<u8>) -> Result<DffReader<'static>> {
        let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(bytes)), Default::default());
        DffReader::try_new(mss, FormatOptions::default())
    }

    #[test]
    fn dff_reads_props_and_byte_interleave() {
        let mut r = open(make_dff(2, 5_644_800, 5000, b"DSD ", |c, i| if c == 0 { i as u8 } else { 0xF0 }, None)).unwrap();
        let p = r.tracks()[0].codec_params.as_ref().and_then(|c| c.audio()).cloned().unwrap();
        assert_eq!(p.sample_rate, Some(5_644_800));
        assert_eq!(r.tracks()[0].num_frames, Some(40_000));
        let pk = r.next_packet().unwrap().unwrap();
        let n = pk.data.len() / 2;
        assert_eq!(pk.data[..4], [0, 1, 2, 3], "channel 0 kept MSB-first");
        assert!(pk.data[n..].iter().all(|&b| b == 0xF0));
    }

    /// Seen in the wild (the dff crate's 1kHz.dff): FRM8 claims more than
    /// the file holds while every chunk inside is whole.
    #[test]
    fn an_overstated_frm8_size_still_opens() {
        let mut f = make_dff(2, 2_822_400, 1000, b"DSD ", |_, _| 0x69, None);
        let claimed = (f.len() as u64) * 2;
        f[4..12].copy_from_slice(&claimed.to_be_bytes());
        let mut r = open(f).expect("opens");
        assert!(r.next_packet().unwrap().is_some());
    }

    #[test]
    fn dff_dst_is_refused() {
        let e = open(make_dff(2, 2_822_400, 100, b"DST ", |_, _| 0, None)).err().expect("refused");
        assert!(e.to_string().contains("DST"), "{e}");
    }

    #[test]
    fn dff_lying_sizes_are_refused() {
        let mut f = make_dff(2, 2_822_400, 1000, b"DSD ", |_, _| 0, None);
        f.truncate(f.len() - 300);
        assert!(open(f).is_err(), "data chunk past the end");
        assert!(open(make_dff(0, 2_822_400, 1000, b"DSD ", |_, _| 0, None)).is_err(), "no channels");
        assert!(open(b"FRM8".to_vec()).is_err());
    }

    #[test]
    fn dff_seek_lands_on_the_byte() {
        let mut r = open(make_dff(2, 2_822_400, 20_000, b"DSD ", |_, i| (i % 251) as u8, None)).unwrap();
        let s = r.seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(80_000), track_id: 0 }).unwrap();
        assert_eq!(s.actual_ts.get(), 80_000);
        assert_eq!(r.next_packet().unwrap().unwrap().data[0], (10_000 % 251) as u8);
    }

    #[test]
    fn dff_id3_reaches_the_metadata() {
        let tag = super::super::dsf::tests::id3_title("Goldberg");
        let mut r = open(make_dff(2, 2_822_400, 1000, b"DSD ", |_, _| 0x69, Some(&tag))).unwrap();
        let revs = crate::metadata::revisions_newest_first(&mut r);
        let title = revs.iter().flat_map(|r| r.media.tags.iter()).find_map(|t| match &t.std {
            Some(symphonia::core::meta::StandardTag::TrackTitle(s)) => Some(s.to_string()),
            _ => None,
        });
        assert_eq!(title.as_deref(), Some("Goldberg"));
    }
}
