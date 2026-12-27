//! What Keet needs of a music server, whatever its kind: the songs it lists,
//! what can go wrong with it, and one `Client` for every kind.

use crate::config::{ServerConfig, ServerKind};
use crate::remote_reader::Stream;

/// A playlist of 50,000 songs is about 40 MB of JSON; ureq stops at 10 MB.
pub const BODY_LIMIT: u64 = 64 << 20;

/// One song as the server lists it (unknown fields ignored). Text is kept as
/// `Box<str>` (no spare capacity, 16 bytes a field): a library lists every
/// song, 50,000 on a large one.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Song {
    #[serde(deserialize_with = "text_or_number")]
    pub id: Box<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    #[serde(rename = "discNumber", skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    pub suffix: Box<str>,
    #[serde(rename = "coverArt", skip_serializing_if = "Option::is_none")]
    pub cover_art: Option<Box<str>>,
    /// OpenSubsonic: the file's own format, so a stream opens at its rate.
    #[serde(rename = "samplingRate", skip_serializing_if = "Option::is_none")]
    pub sampling_rate: Option<u32>,
    #[serde(rename = "channelCount", skip_serializing_if = "Option::is_none")]
    pub channel_count: Option<u32>,
}

impl Song {
    /// Whether the list shows both the same. The length only roughly: one read
    /// back from a saved copy can differ in its last digit.
    pub fn same_tags(&self, o: &Song) -> bool {
        let secs = |s: &Song| s.duration.unwrap_or(0.0);
        (&self.title, &self.artist, &self.album, self.track, self.disc) == (&o.title, &o.artist, &o.album, o.track, o.disc)
            && (secs(self) - secs(o)).abs() < 0.5
    }
}

/// Some servers send ids as numbers.
pub(crate) fn text_or_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Box<str>, D::Error> {
    use serde::Deserialize;
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => s,
        v => v.to_string(),
    }
    .into_boxed_str())
}

#[derive(Debug, Clone, PartialEq)]
pub enum ServerError {
    /// The base URL (never a full request URL: those hold credentials).
    Unreachable(String),
    Auth,
    NotFound,
    Protocol(String),
    Other { code: i64, message: String },
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerError::Unreachable(base) => write!(f, "cannot reach {base}"),
            ServerError::Auth => write!(f, "wrong user or password"),
            ServerError::NotFound => write!(f, "not found on the server"),
            ServerError::Protocol(why) => write!(f, "{why}"),
            ServerError::Other { message, .. } => write!(f, "{message}"),
        }
    }
}

/// `url` as it may be shown: without a `user:password@` part.
pub fn shown_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").map_or(("", url), |(s, r)| (s, r));
    let host_end = rest.find('/').unwrap_or(rest.len());
    let rest = match rest[..host_end].rfind('@') {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    if scheme.is_empty() { rest.to_string() } else { format!("{scheme}://{rest}") }
}

/// Lyric lines as LRC text when they are timed (in seconds), else as plain
/// lines, for `lyrics::parse_lyrics`: it cleans the text and takes the offset
/// off (positive shows the lyrics earlier, for LRC and servers alike).
/// None when no line has a word.
pub(crate) fn lrc(offset_ms: f64, lines: &[(Option<f64>, &str)]) -> Option<String> {
    if lines.iter().all(|(_, text)| text.trim().is_empty()) {
        return None;
    }
    let line = |text: &str| text.replace(['\r', '\n'], " ");
    let timed: Vec<String> = lines
        .iter()
        .filter_map(|(at, text)| {
            let ms = (at.as_ref()? * 1000.0).round() as u64;
            Some(format!("[{:02}:{:02}.{:03}]{}", ms / 60_000, ms / 1000 % 60, ms % 1000, line(text)))
        })
        .collect();
    if timed.is_empty() {
        return Some(lines.iter().map(|(_, text)| line(text)).collect::<Vec<_>>().join("\n"));
    }
    let offset = if offset_ms == 0.0 { String::new() } else { format!("[offset:{offset_ms}]\n") };
    Some(offset + &timed.join("\n"))
}

/// A configured server, of any kind.
#[derive(Clone)]
pub enum Client {
    Subsonic(crate::subsonic::Client),
    Jellyfin(crate::jellyfin::Client),
}

impl Client {
    pub fn new(c: &ServerConfig) -> Client {
        match c.kind {
            ServerKind::Subsonic => Client::Subsonic(crate::subsonic::Client::new(c)),
            ServerKind::Jellyfin => Client::Jellyfin(crate::jellyfin::Client::new(c)),
        }
    }

    /// The server's name, as configured (for messages: `home: …`).
    pub fn name(&self) -> &str {
        match self {
            Client::Subsonic(c) => c.name(),
            Client::Jellyfin(c) => c.name(),
        }
    }

    /// What tells this server and user from any other, across starts (a saved
    /// list's owner). Never the password.
    pub fn identity(&self) -> String {
        match self {
            Client::Subsonic(c) => format!("subsonic|{}", c.key()),
            Client::Jellyfin(c) => format!("jellyfin|{}", c.key()),
        }
    }

    /// See [`crate::jellyfin::Client::try_password_again`] (Subsonic sends the login
    /// with every request).
    pub fn try_password_again(&self) {
        if let Client::Jellyfin(c) = self {
            c.try_password_again();
        }
    }

    /// Whether the server answers, and takes the user and password.
    pub fn ping(&self) -> Result<(), ServerError> {
        match self {
            Client::Subsonic(c) => c.ping(),
            Client::Jellyfin(c) => c.ping(),
        }
    }

    /// Every song on the server, in its order.
    pub fn songs(&self) -> Result<Vec<Song>, ServerError> {
        match self {
            Client::Subsonic(c) => c.songs(),
            Client::Jellyfin(c) => c.songs(),
        }
    }

    /// The server's playlists: (id, name), as listed.
    pub fn playlists(&self) -> Result<Vec<(String, String)>, ServerError> {
        match self {
            Client::Subsonic(c) => c.playlists(),
            Client::Jellyfin(c) => c.playlists(),
        }
    }

    /// A playlist's songs, in its order.
    pub fn playlist(&self, id: &str) -> Result<Vec<Song>, ServerError> {
        match self {
            Client::Subsonic(c) => c.playlist(id),
            Client::Jellyfin(c) => c.playlist(id),
        }
    }

    /// The song's own file, never a transcode. Holds credentials: never shown.
    pub fn stream(&self, id: &str) -> Stream {
        match self {
            Client::Subsonic(c) => Stream { url: c.stream_url(id), auth: None },
            Client::Jellyfin(c) => c.stream(id),
        }
    }

    /// The same after the server refused the sign-in in `refused`; None when
    /// there is no other (Subsonic's carries the password's own proof). May
    /// wait for the network.
    pub fn fresh_stream(&self, id: &str, refused: &Stream) -> Option<Stream> {
        match self {
            Client::Subsonic(_) => None,
            Client::Jellyfin(c) => c.fresh_stream(id, refused),
        }
    }

    pub fn cover_url(&self, cover_id: &str, size: u32) -> String {
        match self {
            Client::Subsonic(c) => c.cover_url(cover_id, size),
            Client::Jellyfin(c) => c.cover_url(cover_id, size),
        }
    }

    /// The lyrics the server has for a song (in its tags or beside its file),
    /// as text for `lyrics::parse_lyrics`; None when it has none.
    pub fn lyrics(&self, id: &str) -> Result<Option<String>, ServerError> {
        match self {
            Client::Subsonic(c) => c.lyrics(id),
            Client::Jellyfin(c) => c.lyrics(id),
        }
    }

    /// Tell the server a song is playing (`submission` false) or was played.
    /// A failure is not worth a word: the song plays either way.
    pub fn scrobble(&self, id: &str, submission: bool) {
        match self {
            Client::Subsonic(c) => c.scrobble(id, submission),
            Client::Jellyfin(c) => c.scrobble(id, submission),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    /// A server at home for the ignored tests: `url=`, `user=` and `password=`
    /// lines in `~/.config/keet-test/<file>.txt`.
    pub(crate) fn home_config(file: &str, kind: ServerKind) -> ServerConfig {
        let path = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap().join(format!(".config/keet-test/{file}.txt"));
        let text = std::fs::read_to_string(path).unwrap();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap().trim().to_string();
        ServerConfig { name: "home".into(), url: get("url"), user: get("user"), password: get("password"), kind }
    }

    /// The first of `songs` with each suffix, from a real server: opened,
    /// decoded, sought to its middle and decoded from there to its end.
    pub(crate) fn stream_one_of_each(server: Client, songs: &[Song], suffixes: &[&str]) {
        use symphonia::core::formats::{SeekMode, SeekTo, TrackType};
        let _guard = crate::catalog::test_lock();
        crate::catalog::set_servers(vec![server]);
        for suffix in suffixes {
            let Some(song) = songs.iter().find(|s| s.suffix.eq_ignore_ascii_case(suffix)) else { continue };
            let track = crate::catalog::track_of(crate::track::ServerId(0), song);
            let t = std::time::Instant::now();
            let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (source, hint) = crate::track::open_track(&track, Arc::new(|| false), waiting).unwrap();
            let mss = symphonia::core::io::MediaSourceStream::new(source, Default::default());
            let mut format = crate::codecs::probe().probe(&hint, mss, Default::default(), Default::default()).unwrap();
            let tr = format.default_track(TrackType::Audio).unwrap().clone();
            let params = tr.codec_params.as_ref().and_then(|p| p.audio()).unwrap().clone();
            let mut dec = crate::codecs::codecs().make_audio_decoder(&params, &Default::default()).unwrap();
            let pk = format.next_packet().unwrap().unwrap();
            dec.decode(&pk).unwrap();
            println!("{suffix}: first audio after {:?}", t.elapsed());
            // The file's own length: the test library's songs are short, and
            // the server may report no duration.
            let secs = tr.num_frames.map(|n| n as f64 / params.sample_rate.unwrap_or(44_100) as f64);
            let mid = secs.or(song.duration).unwrap_or(1.0) / 2.0;
            let t = std::time::Instant::now();
            let seeked = format.seek(SeekMode::Coarse, SeekTo::Time { time: symphonia::core::units::Time::try_from_secs_f64(mid).unwrap(), track_id: Some(tr.id) });
            assert!(seeked.is_ok(), "{suffix}: seek to {mid} s failed: {:?}", seeked.err());
            dec.reset();
            let mut decoded = 0;
            while let Ok(Some(pk)) = format.next_packet() {
                dec.decode(&pk).unwrap();
                decoded += 1;
            }
            println!("{suffix}: {:.1} s long; seek to {mid:.2} s and the {decoded} packets after it in {:?}", secs.unwrap_or(0.0), t.elapsed());
        }
    }

    #[test]
    fn lines_become_lrc_or_plain_text() {
        assert_eq!(lrc(0.0, &[(Some(20.18), "one"), (Some(71.5), "two\nmore"), (None, "x")]).unwrap(), "[00:20.180]one\n[01:11.500]two more");
        assert_eq!(lrc(500.0, &[(Some(1.0), "one")]).unwrap(), "[offset:500]\n[00:01.000]one");
        assert_eq!(lrc(0.0, &[(None, "one"), (None, "two")]).unwrap(), "one\ntwo");
        assert_eq!(lrc(0.0, &[(Some(1.0), " ")]), None);
        // A line of silence between two sung ones takes the last one off the screen.
        assert_eq!(lrc(0.0, &[(Some(1.0), "one"), (Some(2.0), "")]).unwrap(), "[00:01.000]one\n[00:02.000]");
        // What the player reads back, past the hour and with the offset taken off.
        let crate::lyrics::Lyrics::Synced(l) = crate::lyrics::parse_lyrics(&lrc(500.0, &[(Some(3661.25), "[Chorus]")]).unwrap()) else { panic!("not timed") };
        assert_eq!((l[0].time, &*l[0].text), (3660.75, "[Chorus]"));
    }
}
