//! A Subsonic / OpenSubsonic client (Navidrome, Gonic, Airsonic …): list a
//! server's songs and playlists, and name the URLs a song streams and its
//! cover from. Blocking `ureq` through the shared agent, on worker threads.
//!
//! Every request carries token auth (`t = md5(password + salt)`, a fresh salt
//! each time). Full URLs hold credentials, so none is logged or shown: an
//! error names the server's base URL only.

use crate::config::ServerConfig;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Songs per `search3` page, and pages asked for at once.
const PAGE: usize = 500;
const IN_FLIGHT: usize = 4;
/// A playlist of 50,000 songs is about 40 MB of JSON; ureq stops at 10 MB.
const BODY_LIMIT: u64 = 64 << 20;

/// One song as the server lists it (unknown fields ignored). Text is kept as
/// `Box<str>` (no spare capacity, 16 bytes a field): a library lists every
/// song, 50,000 on a large one.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct Song {
    #[serde(deserialize_with = "text_or_number")]
    pub id: Box<str>,
    pub title: Option<Box<str>>,
    pub artist: Option<Box<str>>,
    pub album: Option<Box<str>>,
    pub track: Option<u32>,
    #[serde(rename = "discNumber")]
    pub disc: Option<u32>,
    pub duration: Option<f64>,
    pub suffix: Box<str>,
    #[serde(rename = "coverArt")]
    pub cover_art: Option<Box<str>>,
    /// OpenSubsonic: the file's own format, so a stream opens at its rate.
    #[serde(rename = "samplingRate")]
    pub sampling_rate: Option<u32>,
    #[serde(rename = "channelCount")]
    pub channel_count: Option<u32>,
}

/// Some servers send ids as numbers.
fn text_or_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Box<str>, D::Error> {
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

#[derive(Clone)]
pub struct Client {
    base: String,
    user: String,
    password: String,
    name: String,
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

/// The Subsonic token: md5 of the password and the salt, in hex.
pub fn token(password: &str, salt: &str) -> String {
    use md5::{Digest, Md5};
    format!("{:x}", Md5::digest(format!("{password}{salt}").as_bytes()))
}

/// 12 hex characters, different on every call (no `rand` crate: a hasher
/// seeded per process, fed the time and a counter).
fn salt() -> String {
    use std::hash::{BuildHasher, Hasher};
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let mut h = std::hash::RandomState::new().build_hasher();
    h.write_usize(COUNT.fetch_add(1, Ordering::Relaxed));
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

impl Client {
    pub fn new(c: &ServerConfig) -> Client {
        Client { base: c.url.clone(), user: c.user.clone(), password: c.password.clone(), name: c.name.clone() }
    }

    /// The server's name, as configured (for messages: `home: …`).
    pub fn name(&self) -> &str {
        &self.name
    }

    fn url(&self, endpoint: &str, params: &[(&str, &str)]) -> String {
        use crate::cover::urlencoded;
        let salt = salt();
        let mut u = format!(
            "{}/rest/{endpoint}?u={}&t={}&s={salt}&v=1.16.1&c=keet&f=json",
            self.base,
            urlencoded(&self.user),
            token(&self.password, &salt),
        );
        for (k, v) in params {
            u.push_str(&format!("&{k}={}", urlencoded(v)));
        }
        u
    }

    /// The `subsonic-response` of an answer that says `ok`.
    fn call(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<serde_json::Value, ServerError> {
        parse_response(&self.fetch(endpoint, params)?)
    }

    /// The songs of a listing (`search3`, `getPlaylist`), read straight from
    /// the answer's text one song at a time: a 500-song page parsed whole
    /// carries every field the server sends (path, genre, dates …), and its
    /// leftovers held tens of MB after listing a large library. An answer
    /// that is not `ok`, or not shaped as expected, goes the general way.
    ///
    /// Also how many entries were LISTED: one that does not read as a song is
    /// left out, and a page is the last one by what it listed, not by that.
    fn song_list(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<(Vec<Song>, usize), ServerError> {
        #[derive(serde::Deserialize)]
        struct Envelope {
            #[serde(rename = "subsonic-response")]
            r: Body,
        }
        #[derive(serde::Deserialize)]
        struct Body {
            #[serde(default)]
            status: String,
            #[serde(rename = "searchResult3", default)]
            search: Option<Songs>,
            #[serde(default)]
            playlist: Option<Entries>,
        }
        #[derive(serde::Deserialize)]
        struct Songs {
            #[serde(default)]
            song: Vec<Lenient>,
        }
        #[derive(serde::Deserialize)]
        struct Entries {
            #[serde(default)]
            entry: Vec<Lenient>,
        }
        let text = self.fetch(endpoint, params)?;
        match serde_json::from_str::<Envelope>(&text) {
            Ok(Envelope { r }) if r.status == "ok" => {
                let list = r.search.map(|s| s.song).or(r.playlist.map(|p| p.entry)).unwrap_or_default();
                let listed = list.len();
                Ok((list.into_iter().filter_map(|s| s.0).collect(), listed))
            }
            _ => parse_response(&text).map(|r| songs_at(&r, &[if endpoint == "search3" { "searchResult3" } else { "playlist" }, if endpoint == "search3" { "song" } else { "entry" }])),
        }
    }

    /// An answer's text, the HTTP status checked.
    fn fetch(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<String, ServerError> {
        let unreachable = || ServerError::Unreachable(shown_url(&self.base));
        let response = crate::lyrics::http_agent()
            .get(&self.url(endpoint, params))
            // ureq's `gzip` feature asks for gzip and decodes it.
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .map_err(|_| unreachable())?;
        match response.status().as_u16() {
            200 => {}
            s if s >= 500 => return Err(unreachable()),
            s => return Err(ServerError::Protocol(format!("the server answered HTTP {s}"))),
        }
        response.into_body().with_config().limit(BODY_LIMIT).read_to_string().map_err(|_| unreachable())
    }
}

/// The `subsonic-response` of an answer's text, if it says `ok`.
pub(crate) fn parse_response(text: &str) -> Result<serde_json::Value, ServerError> {
    let mut v: serde_json::Value =
        serde_json::from_str(text).map_err(|_| ServerError::Protocol("not a Subsonic server".into()))?;
    let r = v.get_mut("subsonic-response").map(serde_json::Value::take)
        .ok_or_else(|| ServerError::Protocol("not a Subsonic server".into()))?;
    if r.get("status").and_then(|s| s.as_str()) == Some("ok") {
        return Ok(r);
    }
    let Some(e) = r.get("error") else {
        return Err(ServerError::Protocol("the server refused without saying why".into()));
    };
    let code = e.get("code").and_then(|c| c.as_i64());
    let message = e.get("message").and_then(|m| m.as_str()).unwrap_or("").to_string();
    Err(match code {
        Some(40 | 41) => ServerError::Auth,
        Some(70) => ServerError::NotFound,
        Some(code) => ServerError::Other { code, message },
        None => ServerError::Protocol("the server refused without saying why".into()),
    })
}

impl Client {
    pub fn ping(&self) -> Result<(), ServerError> {
        self.call("ping", &[]).map(|_| ())
    }

    /// Every song on the server, `search3` with an empty query page by page,
    /// `IN_FLIGHT` pages at once, in the server's order.
    pub fn songs(&self) -> Result<Vec<Song>, ServerError> {
        let next = AtomicUsize::new(0);
        // The first page that came back short: nothing lies past it.
        let end = AtomicUsize::new(usize::MAX);
        let pages: Mutex<BTreeMap<usize, Result<Vec<Song>, ServerError>>> = Mutex::new(BTreeMap::new());
        std::thread::scope(|scope| {
            for _ in 0..IN_FLIGHT {
                scope.spawn(|| loop {
                    let page = next.fetch_add(1, Ordering::Relaxed);
                    if page > end.load(Ordering::Relaxed) {
                        break;
                    }
                    let (offset, count) = ((page * PAGE).to_string(), PAGE.to_string());
                    let got = self
                        .song_list("search3", &[("query", ""), ("songCount", &count), ("songOffset", &offset), ("artistCount", "0"), ("albumCount", "0")]);
                    if got.as_ref().map_or(true, |(_, listed)| *listed < PAGE) {
                        end.fetch_min(page, Ordering::Relaxed);
                    }
                    if let Ok(mut p) = pages.lock() {
                        p.insert(page, got.map(|(songs, _)| songs));
                    }
                });
            }
        });
        let end = end.into_inner();
        let mut out = Vec::new();
        for (page, got) in pages.into_inner().unwrap_or_default() {
            if page <= end {
                out.extend(got?);
            }
        }
        Ok(out)
    }

    /// The server's playlists: (id, name), as listed.
    pub fn playlists(&self) -> Result<Vec<(String, String)>, ServerError> {
        let r = self.call("getPlaylists", &[])?;
        let list = r.pointer("/playlists/playlist").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|p| {
                let id = text_or_number(p.get("id")?.clone()).ok()?.into();
                Some((id, p.get("name")?.as_str()?.to_string()))
            })
            .collect())
    }

    /// A playlist's songs, in its order.
    pub fn playlist(&self, id: &str) -> Result<Vec<Song>, ServerError> {
        self.song_list("getPlaylist", &[("id", id)]).map(|(songs, _)| songs)
    }

    /// The song's own file, never a transcode.
    pub fn stream_url(&self, id: &str) -> String {
        self.url("stream", &[("id", id), ("format", "raw")])
    }

    pub fn cover_url(&self, cover_id: &str, size: u32) -> String {
        self.url("getCoverArt", &[("id", cover_id), ("size", &size.to_string())])
    }

    /// Tell the server a song is playing (`submission` false) or was played.
    /// A failure is not worth a word: the song plays either way.
    pub fn scrobble(&self, id: &str, submission: bool) {
        let _ = self.call("scrobble", &[("id", id), ("submission", if submission { "true" } else { "false" })]);
    }
}

/// The songs under `path` in a response (one that does not read is left out),
/// and how many entries were listed there.
fn songs_at(r: &serde_json::Value, path: &[&str]) -> (Vec<Song>, usize) {
    let list = path.iter().try_fold(r, |v, k| v.get(*k)).and_then(|v| v.as_array());
    list.map(|l| (l.iter().filter_map(song_of).collect(), l.len())).unwrap_or_default()
}

/// A song from one listed entry: an object that reads as one, else nothing
/// (serde would take an array as a song's fields in order).
fn song_of(v: &serde_json::Value) -> Option<Song> {
    use serde::Deserialize;
    v.is_object().then(|| Song::deserialize(v).ok()).flatten()
}

/// One listed entry: a song, or nothing when it does not read as one (a
/// damaged entry costs only itself, never its page).
struct Lenient(Option<Song>);

impl<'de> serde::Deserialize<'de> for Lenient {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
        Ok(Lenient(song_of(&v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http::{FakeServer, Req, Resp};
    use std::sync::{Arc, Mutex};

    fn client(url: &str) -> Client {
        Client::new(&ServerConfig { name: "home".into(), url: url.into(), user: "bob".into(), password: "pw-secret".into() })
    }

    fn ok(inner: &str) -> Resp {
        let comma = if inner.is_empty() { "" } else { "," };
        Resp::ok(format!(r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1"{comma}{inner}}}}}"#))
    }

    fn song_json(id: usize) -> String {
        format!(r#"{{"id":"{id}","title":"T{id}","artist":"A","album":"B","track":1,"discNumber":2,"duration":180,"suffix":"flac","coverArt":"al-1","size":5}}"#)
    }

    #[test]
    fn the_token_is_md5_of_password_and_salt() {
        assert_eq!(token("sesame", "c19b2d"), "26719a1196d2a940705a59634eb18eab"); // the Subsonic API doc's example
    }

    #[test]
    fn every_page_is_listed_in_order() {
        let offsets = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&offsets);
        let fake = FakeServer::start(move |r: &Req| {
            assert_eq!(r.path, "/rest/search3");
            assert_eq!(r.query.get("query").map(String::as_str), Some(""));
            assert_eq!(r.query.get("u").map(String::as_str), Some("bob"));
            assert!(r.query.contains_key("t") && r.query.contains_key("s") && !r.query.contains_key("p"));
            let off: usize = r.query["songOffset"].parse().unwrap();
            let count: usize = r.query["songCount"].parse().unwrap();
            seen.lock().unwrap().push(off);
            // The last page and those past it answer late: every worker has
            // asked for one by then, the most there can be.
            if off >= 1000 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let songs: Vec<String> = (off..(off + count).min(1234)).map(song_json).collect();
            ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, songs.join(",")))
        });
        let songs = client(&fake.url()).songs().unwrap();
        assert_eq!(songs.len(), 1234);
        assert!(songs.iter().enumerate().all(|(i, s)| *s.id == *i.to_string()), "in offset order");
        assert_eq!(songs[0].disc, Some(2));
        assert_eq!(songs[0].cover_art.as_deref(), Some("al-1"));
        let mut seen = offsets.lock().unwrap().clone();
        seen.sort();
        // The two full pages, and no more than one request per worker after them.
        assert!(seen.starts_with(&[0, 500, 1000]) && seen.len() <= 2 + IN_FLIGHT, "{seen:?}");
    }

    #[test]
    fn wrong_password_is_an_auth_error() {
        let fake = FakeServer::start(|_: &Req| {
            Resp::ok(r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":40,"message":"Wrong username or password"}}}"#)
        });
        let e = client(&fake.url()).ping().unwrap_err();
        assert_eq!(e, ServerError::Auth);
        let said = e.to_string();
        assert!(said.contains("wrong user or password") && !said.contains("pw-secret"), "{said}");
    }

    #[test]
    fn a_dead_server_is_unreachable() {
        // A port bound and released: nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let e = client(&url).ping().unwrap_err();
        assert_eq!(e, ServerError::Unreachable(url.clone()));
        assert_eq!(e.to_string(), format!("cannot reach {url}"));
    }

    #[test]
    fn a_password_in_the_url_is_never_shown() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let e = client(&format!("http://me:pw-secret@127.0.0.1:{port}")).ping().unwrap_err();
        assert_eq!(e.to_string(), format!("cannot reach http://127.0.0.1:{port}"));
        assert_eq!(shown_url("https://me@host/music"), "https://host/music");
        assert_eq!(shown_url("host:4533"), "host:4533");
        let config = crate::config::ServerConfig { name: "home".into(), url: "http://a:b@h".into(), user: "u".into(), password: "pw-secret".into() };
        let said = format!("{config:?}");
        assert!(!said.contains("pw-secret") && !said.contains("a:b@"), "{said}");
    }

    #[test]
    fn a_server_error_status_is_unreachable_and_a_missing_song_not_found() {
        let fake = FakeServer::start(|r: &Req| match r.path.as_str() {
            "/rest/ping" => Resp::status(503),
            _ => Resp::ok(r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"Playlist not found"}}}"#),
        });
        assert!(matches!(client(&fake.url()).ping(), Err(ServerError::Unreachable(_))));
        assert_eq!(client(&fake.url()).playlist("9"), Err(ServerError::NotFound));
    }

    #[test]
    fn playlists_are_listed_and_read_in_order() {
        let fake = FakeServer::start(|r: &Req| match r.path.as_str() {
            "/rest/getPlaylists" => ok(r#""playlists":{"playlist":[{"id":"p1","name":"Road trip"},{"id":"p2","name":"Mix: B"}]}"#),
            "/rest/getPlaylist" if r.query.get("id").map(String::as_str) == Some("p1") => {
                ok(&format!(r#""playlist":{{"id":"p1","name":"Road trip","entry":[{},{},{}]}}"#, song_json(7), song_json(3), song_json(5)))
            }
            _ => Resp::status(404),
        });
        let c = client(&fake.url());
        assert_eq!(c.playlists().unwrap(), [("p1".to_string(), "Road trip".to_string()), ("p2".to_string(), "Mix: B".to_string())]);
        let ids: Vec<Box<str>> = c.playlist("p1").unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["7".into(), "3".into(), "5".into()]);
    }

    #[test]
    fn a_damaged_song_entry_costs_only_itself() {
        let fake = FakeServer::start(|r: &Req| match r.path.as_str() {
            "/rest/search3" => ok(r#""searchResult3":{"song":[{"id":"1","suffix":"mp3"},{"id":"2","track":"two"},{"id":"3","suffix":"flac","title":"T"}]}"#),
            _ => ok(r#""playlist":{"name":"P","entry":[{"id":"9","suffix":"mp3"},["not a song"],{"id":"8","suffix":"ogg"}]}"#),
        });
        let c = client(&fake.url());
        let ids = |songs: Vec<Song>| songs.into_iter().map(|s| s.id.to_string()).collect::<Vec<_>>();
        assert_eq!(ids(c.songs().unwrap()), ["1", "3"]);
        assert_eq!(ids(c.playlist("p").unwrap()), ["9", "8"]);
    }

    #[test]
    fn a_refused_listing_is_an_error_not_an_empty_library() {
        let fake = FakeServer::start(|_: &Req| Resp::ok(r#"{"subsonic-response":{"status":"failed","error":{"code":40,"message":"Wrong username or password"}}}"#));
        assert_eq!(client(&fake.url()).songs(), Err(ServerError::Auth));
        assert_eq!(client(&fake.url()).playlist("p"), Err(ServerError::Auth));
    }

    #[test]
    fn a_numeric_id_is_read_as_text() {
        let fake = FakeServer::start(|_: &Req| ok(r#""searchResult3":{"song":[{"id":42,"suffix":"mp3"}]}"#));
        assert_eq!(&*client(&fake.url()).songs().unwrap()[0].id, "42");
    }

    #[test]
    fn stream_and_cover_urls_carry_auth_and_ask_for_the_raw_file() {
        let c = client("http://h:4533");
        let u = c.stream_url("s 1");
        assert!(u.starts_with("http://h:4533/rest/stream?") && u.contains("id=s%201") && u.contains("format=raw"), "{u}");
        assert!(u.contains("u=bob") && u.contains("t=") && u.contains("s=") && !u.contains("pw-secret"));
        assert!(c.cover_url("al-1", 600).contains("/rest/getCoverArt?") && c.cover_url("al-1", 600).contains("size=600"));
        assert_ne!(c.stream_url("1"), c.stream_url("1"), "a fresh salt each time");
    }

    #[test]
    fn a_scrobble_says_whether_the_song_was_played() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let fake = FakeServer::start(move |r: &Req| {
            log.lock().unwrap().push((r.path.clone(), r.query["id"].clone(), r.query["submission"].clone()));
            ok("")
        });
        let c = client(&fake.url());
        c.scrobble("7", false);
        c.scrobble("7", true);
        let want = [("/rest/scrobble", "7", "false"), ("/rest/scrobble", "7", "true")].map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()));
        assert_eq!(*seen.lock().unwrap(), want);
    }

    /// The home server (`~/.config/keet-test/navidrome.txt`: url=, user=,
    /// password= lines).
    fn home_client() -> Client {
        let path = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap().join(".config/keet-test/navidrome.txt");
        let text = std::fs::read_to_string(path).unwrap();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap().trim().to_string();
        Client::new(&ServerConfig { name: "home".into(), url: get("url"), user: get("user"), password: get("password") })
    }

    /// Prints counts and timings only.
    #[test]
    #[ignore]
    fn subsonic_home() {
        let c = home_client();
        let t = std::time::Instant::now();
        c.ping().unwrap();
        println!("ping {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let songs = c.songs().unwrap();
        println!("{} songs in {:?}", songs.len(), t.elapsed());
        let lists = c.playlists().unwrap();
        println!("{} playlists", lists.len());
    }

    /// The home server counts a play Keet reports, and shows it playing.
    #[test]
    #[ignore]
    fn subsonic_home_scrobbles() {
        let c = home_client();
        let r = c.call("search3", &[("query", ""), ("songCount", "1"), ("artistCount", "0"), ("albumCount", "0")]).unwrap();
        let id = songs_at(&r, &["searchResult3", "song"]).0[0].id.clone();
        let plays = || c.call("getSong", &[("id", &id)]).unwrap()["song"]["playCount"].as_i64().unwrap_or(0);
        let before = plays();
        c.scrobble(&id, false);
        let now = c.call("getNowPlaying", &[]).unwrap();
        println!("now playing: {}", now["nowPlaying"]);
        assert!(now["nowPlaying"].to_string().contains(&format!("\"id\":\"{id}\"")));
        c.scrobble(&id, true);
        println!("plays {before} -> {}", plays());
        assert_eq!(plays(), before + 1);
    }

    /// Run with the home server's Navidrome service STOPPED: opening a song
    /// must read as the server gone (a hold), never the song missing (a skip).
    #[test]
    #[ignore]
    fn subsonic_home_down() {
        let _guard = crate::catalog::test_lock();
        crate::catalog::set_servers(vec![home_client()]);
        let song = Song { id: "x".into(), suffix: "mp3".into(), ..Default::default() };
        let track = crate::catalog::track_of(crate::track::ServerId(0), &song);
        let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err = crate::track::open_track(&track, Arc::new(|| false), waiting).err().expect("the server is down");
        println!("open failed in kind {:?}", err.kind());
        assert!(crate::remote_reader::is_network_error(&err));
    }

    /// A real song from the home server: opened, decoded, sought to its
    /// middle and decoded there. Prints suffix, timings and counts only.
    #[test]
    #[ignore]
    fn subsonic_home_streams() {
        use symphonia::core::formats::{SeekMode, SeekTo, TrackType};
        let _guard = crate::catalog::test_lock();
        let c = home_client();
        crate::catalog::set_servers(vec![c.clone()]);
        let songs = c.songs().unwrap();
        for suffix in ["flac", "mp3", "m4a"] {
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

    /// 1234 songs, one of them (in the first page) with a track number that is
    /// not one: only that song is lost, not every page after it.
    #[test]
    fn one_damaged_entry_does_not_end_the_listing() {
        let fake = FakeServer::start(|r: &Req| {
            let off: usize = r.query["songOffset"].parse().unwrap();
            let count: usize = r.query["songCount"].parse().unwrap();
            let songs: Vec<String> = (off..(off + count).min(1234))
                .map(|i| format!(r#"{{"id":"{i}","suffix":"flac","track":{}}}"#, if i == 7 { -1 } else { 1 }))
                .collect();
            Resp::ok(format!(r#"{{"subsonic-response":{{"status":"ok","searchResult3":{{"song":[{}]}}}}}}"#, songs.join(",")))
        });
        assert_eq!(client(&fake.url()).songs().unwrap().len(), 1233, "only the damaged song is lost");
    }
}
