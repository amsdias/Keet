//! What the playlist holds: a track on disk, or a song on a server.
//!
//! Every place that names a TRACK holds a `Track`; anything that needs a file
//! (a sidecar `.lrc`, a tab, a folder rescan) asks `local_path()`, which a
//! remote track answers with None.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// A configured server, by its position in `config.json`'s `servers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServerId(pub u16);

/// The configured servers' names, by `ServerId`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerNames(pub Vec<String>);

impl ServerNames {
    pub fn name(&self, id: ServerId) -> Option<&str> {
        self.0.get(id.0 as usize).map(String::as_str)
    }

    pub fn id_of(&self, name: &str) -> Option<ServerId> {
        self.0.iter().position(|n| n == name).map(|i| ServerId(i as u16))
    }
}

/// The configured servers' names for this process, set once the config is
/// read (empty until then, and in tests that set none).
static NAMES: std::sync::RwLock<ServerNames> = std::sync::RwLock::new(ServerNames(Vec::new()));

pub fn server_names() -> ServerNames {
    NAMES.read().map(|n| n.clone()).unwrap_or_default()
}

pub fn set_server_names(names: ServerNames) {
    if let Ok(mut n) = NAMES.write() {
        *n = names;
    }
}

impl From<&[crate::config::ServerConfig]> for ServerNames {
    fn from(servers: &[crate::config::ServerConfig]) -> Self {
        ServerNames(servers.iter().map(|s| s.name.clone()).collect())
    }
}

/// Where a playlist comes from: a file, folder or M3U on disk, a whole
/// server, or one of a server's playlists (by NAME: its id is looked up when
/// it is listed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Local(PathBuf),
    Server(ServerId),
    ServerPlaylist(ServerId, String),
}

/// `home:` is the server named home, `home:Favourites` its playlist; text
/// whose part before the first `:` names no configured server is a path
/// (`C:\Music`, `/a:b`), since a one-letter name is refused at config load.
pub fn parse_source(text: &str, names: &ServerNames) -> Source {
    if let Some((name, rest)) = text.split_once(':') {
        if let Some(id) = names.id_of(name) {
            return if rest.is_empty() { Source::Server(id) } else { Source::ServerPlaylist(id, rest.to_string()) };
        }
    }
    Source::Local(PathBuf::from(text))
}

impl Source {
    /// How `state.json` stores it: as typed (`home:`, `home:Favourites`),
    /// a path as its text.
    pub fn key(&self, names: &ServerNames) -> String {
        match self {
            Source::Local(p) => p.to_string_lossy().into_owned(),
            Source::Server(id) => format!("{}:", names.name(*id).unwrap_or_default()),
            Source::ServerPlaylist(id, list) => format!("{}:{list}", names.name(*id).unwrap_or_default()),
        }
    }

    /// Its key as shown on screen: `home`, not `home:`.
    pub fn label(&self, names: &ServerNames) -> String {
        let key = self.key(names);
        key.strip_suffix(':').unwrap_or(&key).to_string()
    }

    pub fn from_key(key: &str, names: &ServerNames) -> Source {
        parse_source(key, names)
    }

    pub fn local(&self) -> Option<&Path> {
        match self {
            Source::Local(p) => Some(p),
            _ => None,
        }
    }
}

impl From<PathBuf> for Source {
    fn from(p: PathBuf) -> Self {
        Source::Local(p)
    }
}

/// Whether `text` is written as a server source (`name:` or `name:list`, a
/// name of two or more characters with no path separator in it) — for a
/// saved source whose server is no longer configured.
pub fn names_a_server(text: &str) -> bool {
    text.split_once(':').is_some_and(|(name, _)| name.chars().count() > 1 && !name.contains(['/', '\\']))
}

/// A song on a server. Equal (and hashed) by server and id only: the suffix
/// is the probe's hint, and a track rebuilt from a saved key has none.
#[derive(Clone, Debug)]
pub struct RemoteTrack {
    pub server: ServerId,
    pub id: Box<str>,
    pub suffix: Box<str>,
}

impl PartialEq for RemoteTrack {
    fn eq(&self, other: &Self) -> bool {
        self.server == other.server && self.id == other.id
    }
}
impl Eq for RemoteTrack {}
impl Hash for RemoteTrack {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.server.hash(h);
        self.id.hash(h);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Track {
    Local(PathBuf),
    Remote(RemoteTrack),
}

/// Prefix of a remote track's saved key, so no path is ever read as one.
const REMOTE_KEY: &str = "keet-remote:";

impl Track {
    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Track::Local(p) => Some(p),
            Track::Remote(_) => None,
        }
    }

    /// What to show before tags are known: the file name, or the song id.
    pub fn display_fallback(&self) -> String {
        match self {
            Track::Local(p) => p.file_name().map_or_else(|| p.to_string_lossy(), |n| n.to_string_lossy()).into_owned(),
            Track::Remote(r) => r.id.to_string(),
        }
    }

    /// The probe's format hint: the file's extension, or the server's suffix.
    pub fn ext_hint(&self) -> Option<&str> {
        match self {
            Track::Local(p) => p.extension().and_then(|e| e.to_str()),
            Track::Remote(r) => (!r.suffix.is_empty()).then_some(&*r.suffix),
        }
    }

    /// How stores that outlive the session (state.json, lyrics offsets) name
    /// the track: a local track's path exactly as older versions wrote it.
    pub fn key(&self, names: &ServerNames) -> String {
        match self {
            Track::Local(p) => p.to_string_lossy().into_owned(),
            Track::Remote(r) => format!("{REMOTE_KEY}{}:{}", names.name(r.server).unwrap_or(""), r.id),
        }
    }

    /// `key` with this process's configured servers.
    pub fn saved_key(&self) -> String {
        self.key(&server_names())
    }

    /// The track a saved key names; None for a server no longer configured.
    pub fn from_key(key: &str, names: &ServerNames) -> Option<Track> {
        let Some(rest) = key.strip_prefix(REMOTE_KEY) else {
            return Some(Track::Local(PathBuf::from(key)));
        };
        let (name, id) = rest.split_once(':')?;
        let server = names.id_of(name)?;
        Some(Track::Remote(RemoteTrack { server, id: id.into(), suffix: "".into() }))
    }
}

impl From<PathBuf> for Track {
    fn from(p: PathBuf) -> Self {
        Track::Local(p)
    }
}

impl Ord for Track {
    /// Local tracks by path, then remote ones by server and id.
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Track::Local(a), Track::Local(b)) => a.cmp(b),
            (Track::Local(_), Track::Remote(_)) => Ordering::Less,
            (Track::Remote(_), Track::Local(_)) => Ordering::Greater,
            (Track::Remote(a), Track::Remote(b)) => (a.server, &a.id).cmp(&(b.server, &b.id)),
        }
    }
}
impl PartialOrd for Track {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The bytes of a track, for symphonia, and the hint its name gives: a
/// file, or the server's stream of the song (`cancel` ends a read waiting on
/// the network; `waiting` is set while one does).
pub fn open_track(
    track: &Track,
    cancel: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<(Box<dyn symphonia::core::io::MediaSource>, symphonia::core::formats::probe::Hint)> {
    let mut hint = symphonia::core::formats::probe::Hint::new();
    if let Some(ext) = track.ext_hint() {
        hint.with_extension(ext);
    }
    let source: Box<dyn symphonia::core::io::MediaSource> = match track {
        Track::Local(path) => Box::new(std::fs::File::open(path)?),
        Track::Remote(r) => {
            let client = crate::catalog::client(r.server)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no such server in config.json"))?;
            let id = r.id.clone();
            let address = std::sync::Arc::new(move |refused: Option<&crate::remote_reader::Stream>| match refused {
                None => Some(client.stream(&id)),
                Some(stream) => client.fresh_stream(&id, stream),
            });
            Box::new(crate::remote_reader::open(address, cancel, waiting)?)
        }
    };
    Ok((source, hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_sources_are_named_by_configured_servers_only() {
        let n = ServerNames(vec!["home".into()]);
        assert_eq!(parse_source("home:", &n), Source::Server(ServerId(0)));
        assert_eq!(parse_source("home:Road trip", &n), Source::ServerPlaylist(ServerId(0), "Road trip".into()));
        assert_eq!(parse_source("work:", &n), Source::Local("work:".into()));
        assert_eq!(parse_source(r"C:\Music", &n), Source::Local(r"C:\Music".into()));
        assert_eq!(parse_source("/a:b", &n), Source::Local("/a:b".into()));
    }

    #[test]
    fn a_source_is_shown_without_its_colon() {
        let n = ServerNames(vec!["home".into()]);
        assert_eq!(parse_source("home:", &n).label(&n), "home");
        assert_eq!(parse_source("home:Road trip", &n).label(&n), "home:Road trip");
    }

    #[test]
    fn a_source_key_round_trips() {
        let n = ServerNames(vec!["home".into()]);
        for s in [Source::Server(ServerId(0)), Source::ServerPlaylist(ServerId(0), "Mix: B".into()), Source::Local("/music".into())] {
            assert_eq!(Source::from_key(&s.key(&n), &n), s);
        }
    }
    use std::collections::hash_map::DefaultHasher;

    fn remote(id: &str, suffix: &str) -> Track {
        Track::Remote(RemoteTrack { server: ServerId(0), id: id.into(), suffix: suffix.into() })
    }

    #[test]
    fn a_local_key_is_its_path() {
        let t = Track::Local(PathBuf::from("/m/a b.flac"));
        assert_eq!(t.key(&ServerNames::default()), "/m/a b.flac");
        assert_eq!(Track::from_key("/m/a b.flac", &ServerNames::default()), Some(t));
    }

    #[test]
    fn a_remote_key_round_trips_by_server_name() {
        let names = ServerNames(vec!["home".into()]);
        let t = remote("a1:b2", "flac");
        assert_eq!(t.key(&names), "keet-remote:home:a1:b2");
        assert!(matches!(Track::from_key("keet-remote:home:a1:b2", &names), Some(Track::Remote(r)) if &*r.id == "a1:b2"));
        assert_eq!(Track::from_key("keet-remote:home:a1:b2", &names), Some(t));
        assert_eq!(Track::from_key("keet-remote:gone:x", &names), None);
    }

    #[test]
    fn only_a_local_track_has_a_path() {
        let l = Track::Local(PathBuf::from("/m/x.FLAC"));
        assert_eq!(l.local_path(), Some(Path::new("/m/x.FLAC")));
        assert_eq!(l.ext_hint(), Some("FLAC"));
        let r = remote("7", "flac");
        assert_eq!(r.local_path(), None);
        assert_eq!(r.ext_hint(), Some("flac"));
        assert_eq!(remote("7", "").ext_hint(), None);
    }

    #[test]
    fn remote_equality_ignores_the_suffix() {
        let (a, b) = (remote("9", "flac"), remote("9", ""));
        assert_eq!(a, b);
        let h = |t: &Track| {
            let mut s = DefaultHasher::new();
            t.hash(&mut s);
            s.finish()
        };
        assert_eq!(h(&a), h(&b));
    }
}
