//! Encoder delay and padding for AAC in MP4 (M4A/M4B).
//!
//! An AAC decoder emits "priming" samples before the real audio (2112 for
//! Apple's encoder, 1024 for ffmpeg's) and pads the last frame out to a whole
//! 1024. Played as decoded, every track starts ~25-50 ms late and ends with
//! up to 23 ms of silence — an audible gap between the tracks of a live album.
//! The container records the real extent in one of two ways, and symphonia
//! applies neither: its MP4 reader never sets the packets' trim values.
//!
//! - iTunSMPB, Apple's tag: hex fields " 00000000 DELAY PADDING LENGTH …"
//! - an edit list (`moov/trak/edts/elst`), which ffmpeg writes: the media time
//!   where playback starts, and how long it runs.

use symphonia::core::io::MediaSource;

/// The real audio inside the decoded stream, in frames at the track's rate:
/// skip `delay` frames, then play `length` (when known). `padding` is the
/// encoder's trailing fill, when the tag says (iTunSMPB does; 0 otherwise).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gapless {
    pub delay: u64,
    pub length: Option<u64>,
    pub padding: u64,
}

impl Gapless {
    /// With no recorded length, work it out from the container's frame count:
    /// what is left after the priming and the padding. An iTunSMPB with a
    /// length field of 0 left the priming inside the track's duration; one
    /// longer than the file itself is corrupt, and counts as none.
    pub fn with_length_from(self, container_frames: u64) -> Self {
        let derived = (container_frames > 0)
            .then(|| container_frames.checked_sub(self.delay + self.padding))
            .flatten()
            .filter(|&l| l > 0);
        let recorded = self.length.filter(|&l| container_frames == 0 || l <= container_frames);
        Self { length: recorded.or(derived), ..self }
    }
}

/// Encoder delay and padding for an MP4 file, in frames at `sample_rate`:
/// Apple's iTunSMPB tag first (already in frames), then the edit list
/// (converted from the track's media timescale). None for any other
/// container. The two came back in different units and were both converted
/// from the timescale, which trimmed iTunSMPB files wrongly whenever the
/// timescale was not the sample rate.
///
/// `ext` is the track's extension (or a server song's suffix); `open` gives
/// its bytes again, for the edit list, only when there is no iTunSMPB.
pub fn for_mp4(
    ext: Option<&str>,
    revisions: &[symphonia::core::meta::MetadataRevision],
    sample_rate: u32,
    track_id: Option<u32>,
    open: impl FnOnce() -> Option<Box<dyn MediaSource>>,
) -> Option<Gapless> {
    let ext = ext?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "m4a" | "m4b" | "mp4" | "m4p") {
        return None;
    }
    revisions
        .iter()
        .flat_map(|r| &r.media.tags)
        .find(|t| t.raw.key.to_ascii_lowercase().ends_with("itunsmpb"))
        .and_then(|t| match &t.raw.value {
            symphonia::core::meta::RawValue::String(s) => from_itunsmpb(s),
            _ => None,
        })
        .or_else(|| from_mp4_edit_list(open()?.as_mut(), sample_rate, track_id))
}

/// Parse an iTunSMPB value. None for a malformed one or one saying nothing.
pub fn from_itunsmpb(value: &str) -> Option<Gapless> {
    let fields: Vec<u64> = value
        .split_whitespace()
        .take(4)
        .map(|f| u64::from_str_radix(f, 16).ok())
        .collect::<Option<_>>()?;
    let [_, delay, padding, length] = fields[..] else { return None };
    if delay == 0 && length == 0 && padding == 0 {
        return None;
    }
    // No encoder adds a second or more: a corrupt value trimmed the whole track.
    if delay.max(padding) > 0xFFFF {
        return None;
    }
    Some(Gapless { delay, length: (length > 0).then_some(length), padding })
}

/// Read the first audio track's edit list from an MP4 file, in frames at
/// `sample_rate` (the edit list counts in the track's media timescale, which
/// is usually but not always the sample rate). Only the common single-segment
/// form is used: an empty edit (a leading gap) or several segments are left
/// alone rather than half-applied. `track_id` (symphonia's, which is the
/// `tkhd` track ID) picks the track being played; None takes the first audio
/// track — it always did, so a file whose played track was not the first got
/// another track's trim.
pub fn from_mp4_edit_list(f: &mut dyn MediaSource, sample_rate: u32, track_id: Option<u32>) -> Option<Gapless> {
    let len = f.byte_len()?;
    let moov = find(&mut *f, 0, len, b"moov")?;
    let mvhd = find(&mut *f, moov.0, moov.1, b"mvhd")?;
    let movie_ts = timescale(&mut *f, mvhd)?;
    for trak in children(&mut *f, moov.0, moov.1).into_iter().filter(|a| &a.0 == b"trak") {
        let (start, end) = (trak.1, trak.2);
        let Some(mdia) = find(&mut *f, start, end, b"mdia") else { continue };
        let Some(hdlr) = find(&mut *f, mdia.0, mdia.1, b"hdlr") else { continue };
        if read_at(&mut *f, hdlr.0 + 8, 4)? != b"soun" {
            continue;
        }
        if let Some(wanted) = track_id {
            // tkhd: version, flags, then two timestamps (4 bytes each in
            // version 0, 8 in version 1), then the track ID.
            let Some(tkhd) = find(&mut *f, start, end, b"tkhd") else { continue };
            let version = read_at(&mut *f, tkhd.0, 1)?[0];
            let at = tkhd.0 + if version == 1 { 20 } else { 12 };
            if u32::from_be_bytes(read_at(&mut *f, at, 4)?.try_into().ok()?) != wanted {
                continue;
            }
        }
        let mdhd = find(&mut *f, mdia.0, mdia.1, b"mdhd")?;
        let media_ts = timescale(&mut *f, mdhd)?;
        // No edit list on THIS track ends the search on purpose (`?`, not
        // `continue`): this is the played track (or, with no id, the first
        // audio track — the one played), and another track's edit list is
        // not its trim. That mix-up is the bug the track-ID match fixed.
        let edts = find(&mut *f, start, end, b"edts")?;
        let elst = find(&mut *f, edts.0, edts.1, b"elst")?;
        let head = read_at(&mut *f, elst.0, 8)?;
        let (version, count) = (head[0], u32::from_be_bytes(head[4..8].try_into().ok()?));
        if count != 1 {
            return None;
        }
        let (segment, media_time) = if version == 1 {
            let e = read_at(&mut *f, elst.0 + 8, 16)?;
            (u64::from_be_bytes(e[..8].try_into().ok()?), i64::from_be_bytes(e[8..].try_into().ok()?))
        } else {
            let e = read_at(&mut *f, elst.0 + 8, 8)?;
            (u32::from_be_bytes(e[..4].try_into().ok()?) as u64, i32::from_be_bytes(e[4..].try_into().ok()?) as i64)
        };
        if media_time < 0 || movie_ts == 0 {
            return None; // an empty edit: a gap before the audio, not a trim
        }
        // The segment's duration is in the MOVIE's timescale, the start in
        // the media's; both become frames at the sample rate.
        if media_ts == 0 {
            return None;
        }
        let frames = |units: u128, ts: u32| (units * sample_rate as u128 / ts as u128) as u64;
        // That timescale is often coarse (600 or 1000 a second: up to 1.7 ms
        // gained or lost at a join). The media header counts samples: within
        // one movie tick of the edit it is the same length, exactly.
        let from_media = duration(&mut *f, mdhd).and_then(|d| d.checked_sub(media_time as u64));
        let tick = |media: u64| (media as u128 * movie_ts as u128).abs_diff(segment as u128 * media_ts as u128) <= media_ts as u128;
        let length = match from_media.filter(|&m| tick(m)) {
            Some(media) => frames(media as u128, media_ts),
            None => frames(segment as u128, movie_ts),
        };
        return Some(Gapless { delay: frames(media_time as u128, media_ts), length: (length > 0).then_some(length), padding: 0 });
    }
    None
}

/// (body start, body end) of the first `kind` atom among the children of the
/// byte range.
fn find(f: &mut dyn MediaSource, start: u64, end: u64, kind: &[u8; 4]) -> Option<(u64, u64)> {
    children(f, start, end).into_iter().find(|a| &a.0 == kind).map(|a| (a.1, a.2))
}

/// The atoms directly inside a byte range: (type, body start, body end).
fn children(f: &mut dyn MediaSource, start: u64, end: u64) -> Vec<([u8; 4], u64, u64)> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let Some(h) = read_at(f, pos, 8) else { break };
        let kind: [u8; 4] = h[4..8].try_into().unwrap_or_default();
        let (size, header) = match u32::from_be_bytes(h[..4].try_into().unwrap_or_default()) {
            0 => (end - pos, 8),
            1 => match read_at(f, pos + 8, 8) {
                Some(b) => (u64::from_be_bytes(b[..].try_into().unwrap_or_default()), 16),
                None => break,
            },
            n => (n as u64, 8),
        };
        // Corrupt: stop rather than wander (a size that wraps went back to
        // atoms already read, for ever).
        let Some(next) = pos.checked_add(size).filter(|&n| size >= header && n <= end) else { break };
        out.push((kind, pos + header, next));
        pos = next;
    }
    out
}

/// The timescale field of an mvhd/mdhd body (after version, flags and the
/// creation/modification times, which are 32- or 64-bit by version).
fn timescale(f: &mut dyn MediaSource, body: (u64, u64)) -> Option<u32> {
    let version = read_at(f, body.0, 1)?[0];
    let at = if version == 1 { body.0 + 20 } else { body.0 + 12 };
    let b = read_at(f, at, 4)?;
    Some(u32::from_be_bytes(b[..].try_into().ok()?))
}

/// The duration field after that timescale (64-bit in version 1).
fn duration(f: &mut dyn MediaSource, body: (u64, u64)) -> Option<u64> {
    if read_at(f, body.0, 1)?[0] == 1 {
        return Some(u64::from_be_bytes(read_at(f, body.0 + 24, 8)?[..].try_into().ok()?));
    }
    Some(u32::from_be_bytes(read_at(f, body.0 + 16, 4)?[..].try_into().ok()?).into())
}

/// `n` bytes at `pos`. Unbuffered on purpose: the walk reads a few 8-byte headers per level
/// (moov, its traks, their mdia/edts) — a few dozen small reads once per
/// track open, and each read SEEKS, which would throw a BufReader's buffer
/// away every time anyway. The large atoms (mdat) are skipped, never read.
fn read_at(f: &mut dyn MediaSource, pos: u64, n: usize) -> Option<Vec<u8>> {
    use std::io::SeekFrom;
    f.seek(SeekFrom::Start(pos)).ok()?;
    let mut buf = vec![0; n];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(name: &str) -> Box<dyn MediaSource> {
        Box::new(std::fs::File::open(fixture(name)).unwrap())
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
    }

    #[test]
    fn itunsmpb_gives_delay_and_length() {
        let v = " 00000000 00000840 0000037C 000000000000AC44 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000";
        assert_eq!(from_itunsmpb(v), Some(Gapless { delay: 2112, length: Some(44100), padding: 892 }));
        assert_eq!(from_itunsmpb("garbage"), None);
        // A length field of 0: the length comes from the container, minus
        // the priming and the padding.
        let no_len = from_itunsmpb(" 00000000 00000840 0000037C 0000000000000000").unwrap();
        assert_eq!(no_len.length, None);
        assert_eq!(no_len.with_length_from(2112 + 44100 + 892).length, Some(44100));
        assert_eq!(no_len.with_length_from(0).length, None, "no container length: still unknown");
        assert_eq!(from_itunsmpb(" 00000000 00000000 00000000 0000000000000000"), None, "says nothing");
    }

    #[test]
    fn edit_list_gives_delay_and_length() {
        // ffmpeg's AAC: 1024 priming frames, 1 s at 44.1 kHz.
        assert_eq!(
            from_mp4_edit_list(&mut *open("sine_aac_editlist.m4a"), 44_100, None),
            Some(Gapless { delay: 1024, length: Some(44100), padding: 0 })
        );
        // The list counts in the file's own timescale (44.1 kHz here), so a
        // decoder running at another rate gets it converted.
        assert_eq!(
            from_mp4_edit_list(&mut *open("sine_aac_editlist.m4a"), 88_200, None),
            Some(Gapless { delay: 2048, length: Some(88200), padding: 0 })
        );
        assert_eq!(from_mp4_edit_list(&mut *open("sine_lr.flac"), 44_100, None), None, "not an MP4");
        // By track: the fixture's one track is ID 1; any other ID matches nothing.
        let one = from_mp4_edit_list(&mut *open("sine_aac_editlist.m4a"), 44_100, Some(1));
        assert_eq!(one.map(|g| g.delay), Some(1024));
        assert_eq!(from_mp4_edit_list(&mut *open("sine_aac_editlist.m4a"), 44_100, Some(2)), None);
    }

    /// Fails after 5,000 seeks, so an endless walk ends the test (and its memory) early.
    struct Counted(std::io::Cursor<Vec<u8>>, usize);
    impl std::io::Read for Counted {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> { self.0.read(b) }
    }
    impl std::io::Seek for Counted {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            self.1 += 1;
            if self.1 > 5_000 { return Err(std::io::Error::other("endless walk")); }
            self.0.seek(to)
        }
    }
    impl MediaSource for Counted {
        fn is_seekable(&self) -> bool { true }
        fn byte_len(&self) -> Option<u64> { Some(self.0.get_ref().len() as u64) }
    }

    #[test]
    fn a_wrapping_atom_size_stops_the_walk() {
        let mut f = Vec::new();
        for kind in [b"ftyp", b"mdat"] {
            f.extend(16u32.to_be_bytes());
            f.extend(kind);
            f.extend([0; 8]);
        }
        f.extend(1u32.to_be_bytes()); // a 64-bit size follows
        f.extend(b"free");
        f.extend(0xFFFF_FFFF_FFFF_FFF0u64.to_be_bytes()); // 32 + size wraps to 16: back at mdat
        let mut src = Counted(std::io::Cursor::new(f), 0);
        assert_eq!(from_mp4_edit_list(&mut src, 44_100, None), None);
        assert!(src.1 < 100, "{} seeks for three atoms", src.1);
    }

    /// An atom around `body`.
    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut a = (body.len() as u32 + 8).to_be_bytes().to_vec();
        a.extend(kind);
        a.extend(body);
        a
    }

    /// One audio track: movie timescale 1000, media 44,100, an edit of
    /// `segment` ms from `delay`, `media` samples in the media header.
    fn mp4(segment: u32, delay: u32, media: u32) -> Vec<u8> {
        let head = |ts: u32, dur: u32| [[0; 12].as_slice(), &ts.to_be_bytes(), &dur.to_be_bytes()].concat();
        let hdlr = atom(b"hdlr", &[[0; 8].as_slice(), b"soun"].concat());
        let mdia = atom(b"mdia", &[atom(b"mdhd", &head(44_100, media)), hdlr].concat());
        let elst = [[0, 0, 0, 0, 0, 0, 0, 1].as_slice(), &segment.to_be_bytes(), &delay.to_be_bytes(), &[0, 1, 0, 0]].concat();
        let trak = atom(b"trak", &[atom(b"edts", &atom(b"elst", &elst)), mdia].concat());
        atom(b"moov", &[atom(b"mvhd", &head(1000, segment)), trak].concat())
    }

    /// The edit's length counts the movie's milliseconds, 44 samples each:
    /// the media header's, within one of them, is the exact one.
    #[test]
    fn a_coarse_edit_length_takes_the_media_headers_exact_one() {
        let read = |m: Vec<u8>| from_mp4_edit_list(&mut std::io::Cursor::new(m), 44_100, None);
        let exact = 100_017; // 2267.96 ms: the edit says 2267 or 2268
        for ms in [2267, 2268] {
            assert_eq!(read(mp4(ms, 1024, 1024 + exact)), Some(Gapless { delay: 1024, length: Some(100_017), padding: 0 }), "{ms} ms");
        }
        // A media header that counts the padding too is no better: the edit's.
        assert_eq!(read(mp4(2000, 1024, 1024 + 88_200 + 700)).unwrap().length, Some(88_200));
    }

    /// Values no file can mean are not the track's extent.
    #[test]
    fn a_corrupt_itunsmpb_is_held_to_the_files_own_length() {
        let long = from_itunsmpb(" 00000000 00000840 0000037C FFFFFFFFFFFFFFFF").unwrap();
        assert_eq!(long.with_length_from(100_000).length, Some(100_000 - 2112 - 892));
        // No encoder delays the audio by a second or more.
        assert_eq!(from_itunsmpb(" 00000000 FFFFFFFFFFFFFFFF 00000002 0000000000000100"), None);
        assert_eq!(from_itunsmpb(" 00000000 00000840 FFFFFFFFFFFFFFFF 0000000000000100"), None);
    }
}
