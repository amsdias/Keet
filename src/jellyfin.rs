//! A Jellyfin client: signing in, listing a server's songs and playlists, the
//! URLs a song streams and its cover from, play counts and lyrics. Blocking
//! `ureq` through the shared agent, on worker threads.
//!
//! Requests carry a token in their header, never in the URL, which servers and
//! proxies log. It is never logged or shown. An error names the server's base URL only.

use crate::config::{ServerConfig, ServerKind};
use crate::cover::urlencoded;
use crate::remote_reader::Stream;
use crate::server::{shown_url, ServerError, Song, BODY_LIMIT};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Songs per page, and pages asked for at once: with 50,000 songs a page takes
/// 2.5 s, and neither bigger ones nor more at once made the list any faster.
const PAGE: usize = 1000;
const IN_FLIGHT: usize = 2;
/// The fields Keet reads, and nothing more.
const FIELDS: &str = "Fields=MediaSources&EnableUserData=false&EnableImageTypes=Primary";
/// A big library's page takes Jellyfin seconds, and longer while it scans.
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Client(Arc<Inner>);

struct Inner {
    base: String,
    user: String,
    password: String,
    name: String,
    /// Where the sign-in is kept between starts (None: nowhere).
    file: Option<PathBuf>,
    /// Held only to read or set it, never while the network is asked: the
    /// producer takes a stream's URL through it.
    sign_in: Mutex<SignIn>,
    /// Held through a sign-in, so that there is one at a time.
    signing: Mutex<()>,
    /// The server refused the password: it is not sent again until a list is
    /// asked for. Sent with every play and lyric, it could lock the user out.
    refused: AtomicBool,
}

/// Jellyfin keeps one sign-in per device: another one with the same `device`
/// ends the last one's token. Two Keets on one computer therefore share both,
/// through the file.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct SignIn {
    device: String,
    token: Option<String>,
}

fn sign_in_file() -> Option<PathBuf> {
    crate::playlist::keet_config_dir().map(|d| d.join("jellyfin.json"))
}

/// Delete the sign-ins of servers that are none of `servers`.
pub fn forget_others(servers: &[ServerConfig]) {
    if let Some(file) = sign_in_file() {
        forget_others_in(&file, servers);
    }
}

fn forget_others_in(file: &Path, servers: &[ServerConfig]) {
    let ours: Vec<String> = servers.iter().filter(|c| c.kind == ServerKind::Jellyfin).map(|c| Client::at(c, None).key()).collect();
    let (mut all, writable) = crate::config::read_store::<SignIn>(file);
    let before = all.len();
    all.retain(|key, _| ours.contains(key));
    if writable && all.len() < before {
        write_sign_ins(file, &all);
    }
}

/// Best effort: unsaved, the next start signs in again.
fn write_sign_ins(file: &Path, all: &std::collections::HashMap<String, SignIn>) {
    if let Ok(text) = serde_json::to_string_pretty(all) {
        if private(file).is_ok() {
            let _ = crate::playlist::write_atomic(file, text.as_bytes());
        }
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Client {
    pub fn new(c: &ServerConfig) -> Client {
        // Tests must never read or write the user's real file.
        Client::at(c, if cfg!(test) { None } else { sign_in_file() })
    }

    fn at(c: &ServerConfig, file: Option<PathBuf>) -> Client {
        let client = Client(Arc::new(Inner {
            base: c.url.clone(),
            user: c.user.clone(),
            password: c.password.clone(),
            name: c.name.clone(),
            file,
            sign_in: Mutex::default(),
            signing: Mutex::default(),
            refused: AtomicBool::new(false),
        }));
        if let Some(saved) = client.saved() {
            *locked(&client.0.sign_in) = saved;
        }
        client
    }

    /// The server's name, as configured (for messages: `home: …`).
    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn ping(&self) -> Result<(), ServerError> {
        self.send("GET", "/Users/Me", None).map(|_| ())
    }

    /// A list was asked for (a start, `o`, `r`): a refused password may be sent
    /// once more.
    pub fn try_password_again(&self) {
        self.0.refused.store(false, Ordering::Relaxed);
    }

    /// An answer's text. A token that is no longer good is renewed: once with
    /// the one another Keet saved, once more by signing in.
    fn send(&self, method: &str, path: &str, body: Option<&serde_json::Value>) -> Result<String, ServerError> {
        let mut token = locked(&self.0.sign_in).token.clone();
        for _ in 0..2 {
            if let Some(t) = &token {
                match self.ask(method, path, body, Some(t), 10)? {
                    (401, _) => {}
                    answer => return good(answer),
                }
            }
            token = Some(self.renew(token.as_deref())?);
        }
        good(self.ask(method, path, body, token.as_deref(), 10)?)
    }

    /// The `Authorization` header.
    fn auth(&self, token: Option<&str>) -> String {
        let mut auth = format!(
            r#"MediaBrowser Client="Keet", Device="Keet", DeviceId="{}", Version="{}""#,
            locked(&self.0.sign_in).device,
            env!("CARGO_PKG_VERSION"),
        );
        if let Some(t) = token {
            auth.push_str(&format!(r#", Token="{t}""#));
        }
        auth
    }

    /// One request: the answer's status and text. A server that cannot be
    /// reached, or has trouble of its own (5xx: still starting), is an error.
    fn ask(&self, method: &str, path: &str, body: Option<&serde_json::Value>, token: Option<&str>, redirects: u32) -> Result<(u16, String), ServerError> {
        let unreachable = || ServerError::Unreachable(shown_url(&self.0.base));
        let url = format!("{}{path}", self.0.base);
        let auth = self.auth(token);
        let agent = crate::lyrics::http_agent();
        // The two kinds of request are two types in ureq.
        macro_rules! with_config {
            ($request:expr) => {
                $request
                    .header("Authorization", &auth)
                    .config()
                    .http_status_as_error(false)
                    .max_redirects(redirects)
                    .timeout_recv_response(Some(TIMEOUT))
                    .timeout_recv_body(Some(TIMEOUT))
                    .build()
            };
        }
        let response = match (method, body) {
            ("GET", _) => with_config!(agent.get(&url)).call(),
            (_, Some(b)) => with_config!(agent.post(&url)).header("Content-Type", "application/json").send(b.to_string()),
            (_, None) => with_config!(agent.post(&url)).send_empty(),
        }
        .map_err(|_| unreachable())?;
        let status = response.status().as_u16();
        if status >= 500 {
            return Err(unreachable());
        }
        let text = response.into_body().with_config().limit(BODY_LIMIT).read_to_string().map_err(|_| unreachable())?;
        Ok((status, text))
    }

    /// The token to use now that `refused` is not one: what another thread or
    /// another Keet got meanwhile, else a new sign-in's.
    fn renew(&self, refused: Option<&str>) -> Result<String, ServerError> {
        let _one_at_a_time = locked(&self.0.signing);
        let other = |t: &Option<String>| t.clone().filter(|t| Some(t.as_str()) != refused);
        if let Some(t) = other(&locked(&self.0.sign_in).token) {
            return Ok(t);
        }
        if let Some(saved) = self.saved() {
            if let Some(t) = other(&saved.token) {
                *locked(&self.0.sign_in) = saved;
                return Ok(t);
            }
        }
        if self.0.refused.load(Ordering::Relaxed) {
            return Err(ServerError::Auth);
        }
        {
            let mut s = locked(&self.0.sign_in);
            if s.device.is_empty() {
                s.device = (0..3).map(|_| crate::subsonic::salt()).collect::<String>()[..32].to_string();
            }
        }
        let body = serde_json::json!({"Username": self.0.user, "Pw": self.0.password});
        let text = match self.ask("POST", "/Users/AuthenticateByName", Some(&body), None, 0)? {
            (300..=399, _) => return Err(ServerError::Protocol(r#"the server sends on to another address: use that one as "url""#.into())),
            (404 | 405, _) => return Err(not_jellyfin()),
            answer => {
                self.0.refused.store(matches!(answer.0, 401 | 403), Ordering::Relaxed);
                good(answer)?
            }
        };
        let answer: serde_json::Value = read(&text)?;
        let token = answer["AccessToken"].as_str().ok_or_else(not_jellyfin)?.to_string();
        let signed_in = {
            let mut s = locked(&self.0.sign_in);
            s.token = Some(token.clone());
            s.clone()
        };
        self.save(&signed_in);
        Ok(token)
    }

    /// The server's address and user: the sign-in's name in the file.
    pub fn key(&self) -> String {
        format!("{}|{}", shown_url(&self.0.base), self.0.user)
    }

    fn saved(&self) -> Option<SignIn> {
        let file = self.0.file.as_deref()?;
        crate::config::read_store::<SignIn>(file).0.remove(&self.key())
    }

    fn save(&self, s: &SignIn) {
        let Some(file) = self.0.file.as_deref() else { return };
        let (mut all, writable) = crate::config::read_store::<SignIn>(file);
        if !writable {
            return;
        }
        all.insert(self.key(), s.clone());
        write_sign_ins(file, &all);
    }
}

impl Client {
    /// Every song on the server, by name.
    ///
    /// Jellyfin gives songs of the same name no fixed order, and a scan moves
    /// songs from page to page while they are listed: one can come twice and
    /// another not at all. Each is kept once, and a list shorter than the
    /// server's own count is asked for once more.
    pub fn songs(&self) -> Result<Vec<Song>, ServerError> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for _ in 0..2 {
            let (songs, total) = self.library()?;
            out.extend(songs.into_iter().filter(|s| seen.insert(s.id.clone())));
            if out.len() >= total {
                break;
            }
        }
        Ok(out)
    }

    /// The library as listed once, and how many songs it should hold.
    fn library(&self) -> Result<(Vec<Song>, usize), ServerError> {
        let page = |n: usize| {
            self.page(&format!(
                "/Items?IncludeItemTypes=Audio&Recursive=true&SortBy=SortName&{FIELDS}&Limit={PAGE}&StartIndex={}&EnableTotalRecordCount={}",
                n * PAGE,
                n == 0,
            ))
        };
        let first = page(0)?;
        let count = first.total.div_ceil(PAGE);
        // Entries that do not read as a song are in the server's count too.
        let mut total = first.total.saturating_sub(first.unread());
        let mut out: Vec<Song> = first.songs().collect();
        let next = AtomicUsize::new(1);
        let pages: Mutex<BTreeMap<usize, Result<Page, ServerError>>> = Mutex::default();
        std::thread::scope(|scope| {
            for _ in 0..IN_FLIGHT.min(count.saturating_sub(1)) {
                scope.spawn(|| loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= count {
                        break;
                    }
                    let got = page(n);
                    if got.as_ref().map_or(true, |p| p.items.is_empty()) {
                        // Without it there is no list, or this was its end,
                        // whatever the server's count says: ask for no more.
                        next.fetch_max(count, Ordering::Relaxed);
                    }
                    locked(&pages).insert(n, got);
                });
            }
        });
        for page in pages.into_inner().unwrap_or_else(PoisonError::into_inner).into_values() {
            let page = page?;
            total = total.saturating_sub(page.unread());
            out.extend(page.songs());
        }
        Ok((out, total))
    }

    /// The server's playlists: (id, name), as listed.
    pub fn playlists(&self) -> Result<Vec<(String, String)>, ServerError> {
        let v: serde_json::Value = read(&self.send("GET", "/Items?IncludeItemTypes=Playlist&Recursive=true&SortBy=SortName", None)?)?;
        let list = v["Items"].as_array().cloned().unwrap_or_default();
        Ok(list.iter().filter_map(|p| Some((p["Id"].as_str()?.to_string(), p["Name"].as_str()?.to_string()))).collect())
    }

    /// A playlist's songs, in its order; its films and episodes left out.
    pub fn playlist(&self, id: &str) -> Result<Vec<Song>, ServerError> {
        let (mut out, mut start) = (Vec::new(), 0);
        loop {
            let page = self.page(&format!("/Playlists/{}/Items?{FIELDS}&Limit={PAGE}&StartIndex={start}", urlencoded(id)))?;
            start += page.items.len();
            let last = page.items.is_empty() || start >= page.total;
            out.extend(page.songs());
            if last {
                return Ok(out);
            }
        }
    }

    fn page(&self, path: &str) -> Result<Page, ServerError> {
        read(&self.send("GET", path, None)?)
    }
}

impl Client {
    /// The song's own file, never a transcode. Never waits for the network:
    /// without a sign-in yet it has no token (12.4 sends the file even so, and
    /// a server that refuses it gets `fresh_stream`).
    pub fn stream(&self, id: &str) -> Stream {
        let token = locked(&self.0.sign_in).token.clone();
        self.stream_with(id, token.as_deref())
    }

    /// The stream after the server refused the sign-in in `refused`: None when
    /// there is no other to be had.
    pub fn fresh_stream(&self, id: &str, refused: &Stream) -> Option<Stream> {
        let token = locked(&self.0.sign_in).token.clone();
        let now = self.stream_with(id, token.as_deref());
        if now != *refused {
            return Some(now);
        }
        self.renew(token.as_deref()).ok().map(|t| self.stream_with(id, Some(&t)))
    }

    fn stream_with(&self, id: &str, token: Option<&str>) -> Stream {
        Stream {
            url: format!("{}/Audio/{}/stream?static=true", self.0.base, urlencoded(id)),
            auth: token.map(|t| self.auth(Some(t))),
        }
    }

    pub fn cover_url(&self, cover_id: &str, size: u32) -> String {
        format!("{}/Items/{}/Images/Primary?maxWidth={size}", self.0.base, urlencoded(cover_id))
    }

    /// The song's lyrics as text (`server::lrc`); None when it has none.
    pub fn lyrics(&self, id: &str) -> Result<Option<String>, ServerError> {
        let v: serde_json::Value = match self.send("GET", &format!("/Audio/{}/Lyrics", urlencoded(id)), None) {
            Err(ServerError::NotFound) => return Ok(None),
            answer => read(&answer?)?,
        };
        let lines: Vec<(Option<f64>, &str)> = v["Lyrics"].as_array().into_iter().flatten()
            .map(|l| (l["Start"].as_f64().map(|t| t / 1e7), l["Text"].as_str().unwrap_or("")))
            .collect();
        Ok(crate::server::lrc(0.0, &lines))
    }

    /// Tell the server a song is playing (`submission` false) or was played.
    /// A failure is not worth a word: the song plays either way.
    ///
    /// "Now playing" goes as progress at position 0, which counts nothing:
    /// `/Sessions/Playing` counts a play at once, a skipped song's too, and a
    /// position is counted as a play when the session ends (measured on 12.4).
    ///
    /// A session keeps the song as it was when it became "now playing", play
    /// count included, and writes that back with every later message about it:
    /// the play just counted was gone again. So the session lets go of the song
    /// first (`Failed`: it writes nothing) and reads it anew afterwards.
    pub fn scrobble(&self, id: &str, submission: bool) {
        if submission {
            let _ = self.send("POST", "/Sessions/Playing/Stopped", Some(&serde_json::json!({"ItemId": id, "Failed": true})));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let _ = self.send("POST", &format!("/UserPlayedItems/{}?datePlayed={}", urlencoded(id), urlencoded(&utc(now))), None);
        }
        // Again with the play: Jellyfin forgets one it heard nothing of for 5 minutes.
        let _ = self.send("POST", "/Sessions/Playing/Progress", Some(&serde_json::json!({"ItemId": id, "PositionTicks": 0})));
    }
}

/// A Unix time as `2026-12-25T18:30:05Z`.
fn utc(secs: u64) -> String {
    let (days, s) = (secs / 86_400, secs % 86_400);
    // Days to a date by the 400-year cycle, years starting in March so that
    // the leap day is a year's last (Howard Hinnant's `civil_from_days`).
    let z = days + 719_468;
    let (era, day) = (z / 146_097, z % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let in_year = day - (365 * year + year / 4 - year / 100);
    let m = (5 * in_year + 2) / 153;
    let month = if m < 10 { m + 3 } else { m - 9 };
    format!(
        "{:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        era * 400 + year + u64::from(month <= 2),
        in_year - (153 * m + 2) / 5 + 1,
        s / 3600,
        s / 60 % 60,
        s % 60,
    )
}

/// One page of a list, read straight from the answer's text one entry at a
/// time: a page parsed whole holds every field the server sends.
#[derive(serde::Deserialize)]
struct Page {
    #[serde(rename = "Items")]
    items: Vec<Entry>,
    #[serde(rename = "TotalRecordCount", default)]
    total: usize,
}

impl Page {
    fn unread(&self) -> usize {
        self.items.iter().filter(|e| e.0.is_none()).count()
    }

    fn songs(self) -> impl Iterator<Item = Song> {
        self.items.into_iter().filter_map(|e| e.0)
    }
}

/// One listed entry: a song, or nothing when it does not read as one.
struct Entry(Option<Song>);

impl<'de> serde::Deserialize<'de> for Entry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        <serde_json::Value as serde::Deserialize>::deserialize(d).map(|v| Entry(song_of(&v)))
    }
}

fn read<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, ServerError> {
    serde_json::from_str(text).map_err(|_| not_jellyfin())
}

fn not_jellyfin() -> ServerError {
    ServerError::Protocol("not a Jellyfin server".into())
}

/// A song from one listed entry. One whose tags the server has not read yet
/// has little more than an id and a name.
fn song_of(v: &serde_json::Value) -> Option<Song> {
    let text = |v: &serde_json::Value| v.as_str().filter(|s| !s.is_empty()).map(Box::<str>::from);
    let number = |v: &serde_json::Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    if v["Type"].as_str().is_some_and(|t| t != "Audio") {
        return None;
    }
    let id = text(&v["Id"])?;
    let artists: Vec<&str> = v["Artists"].as_array().into_iter().flatten().filter_map(|a| a.as_str()).filter(|a| !a.is_empty()).collect();
    let source = &v["MediaSources"][0];
    let sound = source["MediaStreams"].as_array().into_iter().flatten().find(|s| s["Type"] == "Audio");
    // The server's own path, so either kind of separator.
    let extension = source["Path"].as_str()
        .and_then(|p| p.rsplit(['/', '\\']).next()?.rsplit_once('.'))
        .map(|(_, e)| e)
        .filter(|e| (1..=5).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    let suffix = extension.or(source["Container"].as_str().filter(|c| !c.contains(','))).unwrap_or("");
    Some(Song {
        title: text(&v["Name"]),
        artist: if artists.is_empty() { text(&v["AlbumArtist"]) } else { Some(artists.join(", ").into()) },
        album: text(&v["Album"]),
        track: number(&v["IndexNumber"]),
        disc: number(&v["ParentIndexNumber"]),
        duration: v["RunTimeTicks"].as_f64().filter(|t| *t > 0.0).map(|t| t / 1e7),
        suffix: suffix.into(),
        cover_art: if v["ImageTags"]["Primary"].is_string() {
            Some(id.clone())
        } else {
            text(&v["AlbumPrimaryImageTag"]).and_then(|_| text(&v["AlbumId"]))
        },
        sampling_rate: sound.and_then(|s| number(&s["SampleRate"])),
        channel_count: sound.and_then(|s| number(&s["Channels"])),
        id,
    })
}

/// The text of an answer that says yes.
fn good((status, text): (u16, String)) -> Result<String, ServerError> {
    match status {
        200..=299 => Ok(text),
        401 => Err(ServerError::Auth),
        404 => Err(ServerError::NotFound),
        _ => Err(ServerError::Protocol(format!("the server answered HTTP {status}"))),
    }
}

/// Make sure `file` is there and, when it was not, that only the user can read
/// it: `write_atomic` keeps a file's permissions.
fn private(file: &Path) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    match o.open(file) {
        Ok(mut f) => std::io::Write::write_all(&mut f, b"{}"),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http::{jellyfin, FakeServer, JellyfinCtl, Resp};
    use serde_json::{json, Value};
    use std::sync::atomic::Ordering::SeqCst;

    fn config(url: &str) -> ServerConfig {
        ServerConfig { name: "home".into(), url: url.into(), user: "bob".into(), password: "pw-secret".into(), kind: ServerKind::Jellyfin }
    }

    /// The sign-in file in a fresh folder.
    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("keet-jf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("jellyfin.json")
    }

    fn fake() -> (Arc<JellyfinCtl>, FakeServer) {
        let ctl = Arc::new(JellyfinCtl::default());
        let server = jellyfin(&ctl, |_| Resp::ok("{}"));
        (ctl, server)
    }

    #[test]
    fn signs_in_once_and_sends_the_token() {
        let (ctl, fake) = fake();
        let c = Client::at(&config(&fake.url()), None);
        c.ping().unwrap();
        c.ping().unwrap();
        assert_eq!(ctl.sign_ins.load(SeqCst), 1);
        let seen = ctl.seen.lock().unwrap();
        assert_eq!((&*seen[0].method, &*seen[0].path), ("POST", "/Users/AuthenticateByName"));
        assert_eq!(serde_json::from_str::<Value>(&seen[0].body).unwrap(), json!({"Username": "bob", "Pw": "pw-secret"}));
        assert!(seen[0].headers["authorization"].starts_with(r#"MediaBrowser Client="Keet", Device="Keet", DeviceId=""#));
        assert_eq!((&*seen[1].method, &*seen[1].path), ("GET", "/Users/Me"));
        assert!(seen[1].headers["authorization"].contains(r#"Token="t1""#));
    }

    #[test]
    fn the_next_start_uses_the_saved_sign_in() {
        let (ctl, fake) = fake();
        let file = tmp("saved");
        Client::at(&config(&fake.url()), Some(file.clone())).ping().unwrap();
        Client::at(&config(&fake.url()), Some(file.clone())).ping().unwrap();
        assert_eq!(ctl.sign_ins.load(SeqCst), 1);
        assert!(!std::fs::read_to_string(&file).unwrap().contains("pw-secret"));
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
    }

    #[test]
    fn two_keets_share_one_sign_in() {
        let (ctl, fake) = fake();
        let file = tmp("shared");
        let a = Client::at(&config(&fake.url()), Some(file.clone()));
        a.ping().unwrap();
        let b = Client::at(&config(&fake.url()), Some(file));
        b.ping().unwrap();
        ctl.tokens.lock().unwrap().clear(); // the server ended the sign-in
        a.ping().unwrap(); // signs in again
        b.ping().unwrap(); // takes a's from the file
        a.ping().unwrap(); // still good: b did not sign in over it
        assert_eq!(ctl.sign_ins.load(SeqCst), 2);
    }

    /// A server taken out of config.json leaves no sign-in behind.
    #[test]
    fn the_sign_in_of_a_removed_server_goes() {
        let file = tmp("removed");
        let two = r#"{"http://gone|bob":{"device":"d","token":"t"},"http://h|bob":{"device":"e","token":"u"}}"#;
        std::fs::write(&file, two).unwrap();
        let keys = || {
            let mut k: Vec<String> = crate::config::read_store::<SignIn>(&file).0.into_keys().collect();
            k.sort();
            k
        };
        let gone = config("http://gone");
        forget_others_in(&file, &[config("http://h"), gone.clone()]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), two, "nothing to forget: not written");
        // The same address as a Subsonic server has no use for it either.
        forget_others_in(&file, &[config("http://h"), ServerConfig { kind: ServerKind::Subsonic, ..gone }]);
        assert_eq!(keys(), ["http://h|bob"]);
        std::fs::write(&file, "not json").unwrap();
        forget_others_in(&file, &[]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not json");
        std::fs::remove_file(&file).unwrap();
        forget_others_in(&file, &[]);
        assert!(!file.exists());
    }

    /// Two servers in one file: signing in to one keeps the other's sign-in,
    /// and a file that is no JSON is not written over.
    #[test]
    fn the_file_keeps_what_is_not_ours() {
        let (_, fake) = fake();
        let file = tmp("others");
        std::fs::write(&file, r#"{"http://x|amy":{"device":"d","token":"t"}}"#).unwrap();
        Client::at(&config(&fake.url()), Some(file.clone())).ping().unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!((v["http://x|amy"]["token"].as_str(), v[format!("{}|bob", fake.url())]["token"].as_str()), (Some("t"), Some("t1")));
        // A write cut short on the first save leaves the empty list, not a file
        // that reads as damaged for good.
        assert!(private(&file.with_file_name("new.json")).is_ok_and(|_| crate::config::read_store::<SignIn>(&file.with_file_name("new.json")).1));
        std::fs::write(&file, "not json").unwrap();
        Client::at(&config(&fake.url()), Some(file.clone())).ping().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not json");
    }

    #[test]
    fn a_wrong_password_is_tried_once() {
        let (ctl, fake) = fake();
        let c = Client::at(&ServerConfig { password: "no".into(), ..config(&fake.url()) }, None);
        assert_eq!(c.ping(), Err(ServerError::Auth));
        assert_eq!(ctl.seen.lock().unwrap().len(), 1);
    }

    /// A password changed on the server while Keet plays from its saved list:
    /// sent again with every play and lyric, it could lock the user out.
    #[test]
    fn a_refused_password_is_sent_again_only_when_a_list_is_asked_for() {
        use crate::track::{ServerId, Source};
        let _guard = crate::catalog::test_lock();
        for refusal in [401, 403] {
            let (ctl, fake) = fake();
            let file = tmp(&format!("refused-{refusal}"));
            let c = Client::at(&config(&fake.url()), Some(file.clone()));
            c.ping().unwrap();
            ctl.tokens.lock().unwrap().clear();
            *ctl.sign_in_answer.lock().unwrap() = Some(Resp::status(refusal));
            let asked = || ctl.seen.lock().unwrap().iter().filter(|r| r.path == "/Users/AuthenticateByName").count() - 1;
            c.scrobble("s1", false);
            c.scrobble("s1", true);
            assert!(c.lyrics("s1").is_err() && c.fresh_stream("s1", &c.stream("s1")).is_none());
            let _ = c.ping(); // a held song asking whether its server is there
            assert_eq!(asked(), 1, "{refusal}: by itself");
            crate::catalog::set_servers(vec![crate::server::Client::Jellyfin(c.clone())]);
            crate::playlist::load_source(&Source::Server(ServerId(0)), false).unwrap_err();
            assert_eq!(asked(), 2, "{refusal}: `r`, `o` and a start ask anew");
            // Another Keet, given the new password, signs in: its token is taken.
            *ctl.sign_in_answer.lock().unwrap() = None;
            Client::at(&config(&fake.url()), Some(file)).ping().unwrap();
            assert_eq!((c.ping(), asked()), (Ok(()), 3), "{refusal}");
        }
    }

    #[test]
    fn a_server_starting_up_is_away_not_refusing() {
        let (ctl, fake) = fake();
        *ctl.sign_in_answer.lock().unwrap() = Some(Resp::status(503));
        assert_eq!(Client::at(&config(&fake.url()), None).ping(), Err(ServerError::Unreachable(fake.url())));
    }

    #[test]
    fn a_redirect_says_to_use_the_other_address() {
        let (ctl, fake) = fake();
        let mut r = Resp::status(301);
        r.headers.push(("Location".into(), "https://example.test/".into()));
        *ctl.sign_in_answer.lock().unwrap() = Some(r);
        let e = Client::at(&config(&fake.url()), None).ping().unwrap_err();
        assert_eq!(e.to_string(), r#"the server sends on to another address: use that one as "url""#);
    }

    #[test]
    fn another_kind_of_server_is_named_as_such() {
        let (ctl, fake) = fake();
        for answer in [Resp::status(404), Resp::status(405), Resp::ok("<html></html>"), Resp::ok("{}")] {
            *ctl.sign_in_answer.lock().unwrap() = Some(answer);
            assert_eq!(Client::at(&config(&fake.url()), None).ping().unwrap_err().to_string(), "not a Jellyfin server");
        }
    }
    #[test]
    fn an_entry_gives_every_detail_keet_uses() {
        let e = json!({"Id": "s1", "Name": "Song", "Artists": ["A", "B"], "AlbumArtist": "A", "Album": "Al", "IndexNumber": 3,
            "ParentIndexNumber": 2, "RunTimeTicks": 1_815_000_000u64, "AlbumId": "al1", "AlbumPrimaryImageTag": "x", "ImageTags": {},
            "MediaSources": [{"Path": "D:\\Music\\a.b\\Song.FLAC", "Container": "flac",
                "MediaStreams": [{"Type": "EmbeddedImage"}, {"Type": "Audio", "SampleRate": 96000, "Channels": 2}]}]});
        let s = song_of(&e).unwrap();
        assert_eq!((&*s.id, s.title.as_deref(), s.artist.as_deref(), s.album.as_deref()), ("s1", Some("Song"), Some("A, B"), Some("Al")));
        assert_eq!((s.track, s.disc, s.duration, &*s.suffix), (Some(3), Some(2), Some(181.5), "FLAC"));
        assert_eq!((s.sampling_rate, s.channel_count, s.cover_art.as_deref()), (Some(96_000), Some(2), Some("al1")));
        let mut own = e.clone();
        own["ImageTags"] = json!({"Primary": "y"});
        assert_eq!(song_of(&own).unwrap().cover_art.as_deref(), Some("s1"));
        // A name with a dot is no extension; a container of several names is none either.
        for (container, suffix) in [("mp3", "mp3"), ("mov,mp4,m4a", "")] {
            let e = json!({"Id": "s1", "MediaSources": [{"Path": "/m/Mr. Brightside", "Container": container}]});
            assert_eq!(&*song_of(&e).unwrap().suffix, suffix);
        }
    }

    #[test]
    fn a_song_not_yet_read_by_the_server_is_still_listed() {
        let s = song_of(&json!({"Id": "s1", "Name": "01 - Track", "Artists": [], "MediaSources": [{"Path": "/m/01 - Track.mp3", "MediaStreams": []}]})).unwrap();
        assert_eq!((s.title.as_deref(), s.artist, s.duration, s.sampling_rate, &*s.suffix), (Some("01 - Track"), None, None, None, "mp3"));
        assert!(song_of(&json!({"Name": "no id"})).is_none() && song_of(&json!("text")).is_none());
    }

    /// A server whose `/Items` (or a playlist's) answer `page` gives, by
    /// `StartIndex` and how often that one was asked before; and those asked.
    fn library(page: impl Fn(usize, usize) -> Resp + Send + Sync + 'static) -> (Arc<JellyfinCtl>, FakeServer, Client) {
        let ctl = Arc::new(JellyfinCtl::default());
        let asked = Mutex::new(std::collections::HashMap::<usize, usize>::new());
        let server = jellyfin(&ctl, move |r| {
            let start = r.query["StartIndex"].parse().unwrap();
            let before = {
                let mut a = asked.lock().unwrap();
                let n = a.entry(start).or_default();
                *n += 1;
                *n - 1
            };
            page(start, before)
        });
        let client = Client::at(&config(&server.url()), None);
        (ctl, server, client)
    }

    fn items(ids: impl IntoIterator<Item = String>, total: usize) -> Resp {
        let list: Vec<Value> = ids.into_iter().map(|id| json!({"Id": id, "Type": "Audio"})).collect();
        Resp::ok(json!({"Items": list, "TotalRecordCount": total, "StartIndex": 0}).to_string())
    }

    fn ids(songs: &[Song]) -> Vec<&str> {
        songs.iter().map(|s| &*s.id).collect()
    }

    fn starts(ctl: &JellyfinCtl) -> Vec<String> {
        ctl.seen.lock().unwrap().iter().filter_map(|r| r.query.get("StartIndex").cloned()).collect()
    }

    #[test]
    fn the_library_comes_in_pages_two_at_once() {
        use std::sync::atomic::AtomicUsize;
        let (now, most) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
        let peak = Arc::clone(&most);
        let (ctl, _server, c) = library(move |start, _| {
            peak.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            now.fetch_sub(1, SeqCst);
            items((start..(start + 1000).min(4500)).map(|i| format!("s{i}")), 4500)
        });
        let songs = c.songs().unwrap();
        assert_eq!(ids(&songs), (0..4500).map(|i| format!("s{i}")).collect::<Vec<_>>());
        let mut asked = starts(&ctl);
        asked.sort();
        assert_eq!((asked, most.load(SeqCst)), (["0", "1000", "2000", "3000", "4000"].map(String::from).to_vec(), 2));
        for r in ctl.seen.lock().unwrap().iter().filter(|r| r.path == "/Items") {
            assert_eq!(r.query["EnableTotalRecordCount"], (r.query["StartIndex"] == "0").to_string());
            assert_eq!((&*r.query["IncludeItemTypes"], &*r.query["Recursive"], &*r.query["Limit"], &*r.query["SortBy"], &*r.query["Fields"]),
                ("Audio", "true", "1000", "SortName", "MediaSources"));
        }
    }

    /// Page 2 starts with page 1's last song, so `s1000` is on neither.
    #[test]
    fn a_song_listed_twice_is_kept_once_and_a_missing_one_found() {
        let (ctl, _server, c) = library(|start, before| {
            let shift = usize::from(start == 1000 && before == 0);
            items((start..start + 1000).map(|i| if i == 1000 && shift == 1 { "s999".into() } else { format!("s{i}") }), 2000)
        });
        let songs = c.songs().unwrap();
        assert_eq!(songs.len(), 2000);
        assert_eq!(ids(&songs).into_iter().collect::<std::collections::HashSet<_>>().len(), 2000);
        assert_eq!(starts(&ctl).iter().filter(|s| *s == "0").count(), 2);
    }

    #[test]
    fn a_list_still_short_the_second_time_is_taken() {
        let (ctl, _server, c) = library(|_, _| items((0..4).map(|i| format!("s{i}")), 5));
        assert_eq!(c.songs().unwrap().len(), 4);
        assert_eq!(starts(&ctl), ["0", "0"]);
    }

    /// An entry that does not read as a song is not a missing one: looking for
    /// it would list the whole library twice, every time.
    #[test]
    fn a_damaged_entry_costs_only_itself() {
        let (ctl, _server, c) = library(|_, _| Resp::ok(r#"{"Items":[{"Id":"a"},{"Name":"no id"},7,{"Id":"b"}],"TotalRecordCount":4}"#));
        assert_eq!(ids(&c.songs().unwrap()), ["a", "b"]);
        assert_eq!(starts(&ctl), ["0"]);
    }

    /// The server's count decides how many pages are asked for: a wrong one
    /// must not ask for ever.
    #[test]
    fn a_count_far_too_high_does_not_ask_for_ever() {
        let (ctl, _server, c) = library(|start, _| items((start..3).map(|i| format!("s{i}")), 200_000));
        assert_eq!(ids(&c.songs().unwrap()), ["s0", "s1", "s2"]);
        assert!(starts(&ctl).len() <= 8, "{} pages", starts(&ctl).len());
    }

    #[test]
    fn a_page_that_fails_fails_the_list() {
        let (_ctl, server, c) = library(|start, _| if start == 1000 { Resp::status(503) } else { items((start..start + 1000).map(|i| format!("s{i}")), 3000) });
        assert_eq!(c.songs(), Err(ServerError::Unreachable(server.url())));
    }

    #[test]
    fn an_answer_that_is_no_list_is_named() {
        let (_ctl, _server, c) = library(|_, _| Resp::ok("<html>"));
        assert_eq!(c.songs().unwrap_err().to_string(), "not a Jellyfin server");
    }

    #[test]
    fn a_playlist_keeps_its_order_and_repeats_and_leaves_films_out() {
        let (ctl, _server, c) = library(|start, _| {
            let all = [json!({"Id": "b", "Type": "Audio"}), json!({"Id": "m", "Type": "Movie"}), json!({"Id": "a", "Type": "Audio"}), json!({"Id": "b", "Type": "Audio"})];
            // A short page is not the last one: only the total ends the list.
            Resp::ok(json!({"Items": all[start..(start + 3).min(4)], "TotalRecordCount": 4}).to_string())
        });
        assert_eq!(ids(&c.playlist("p1").unwrap()), ["b", "a", "b"]);
        assert_eq!(starts(&ctl), ["0", "3"]);
        assert_eq!(ctl.seen.lock().unwrap()[1].path, "/Playlists/p1/Items");
    }

    #[test]
    fn playlists_are_listed_by_name() {
        let ctl = Arc::new(JellyfinCtl::default());
        let server = jellyfin(&ctl, |r| {
            assert_eq!((&*r.path, &*r.query["IncludeItemTypes"]), ("/Items", "Playlist"));
            Resp::ok(r#"{"Items":[{"Id":"p1","Name":"Workout"},{"Id":"p2"}]}"#)
        });
        assert_eq!(Client::at(&config(&server.url()), None).playlists().unwrap(), [("p1".to_string(), "Workout".to_string())]);
    }
    #[test]
    fn the_addresses_name_the_song() {
        let (_, fake) = fake();
        let c = Client::at(&config(&fake.url()), None);
        let url = format!("{}/Audio/s1/stream?static=true", fake.url());
        assert_eq!(c.stream("s1"), Stream { url: url.clone(), auth: None });
        c.ping().unwrap();
        let signed_in = c.stream("s1");
        assert_eq!(signed_in.url, url, "the token stays out of it");
        assert!(signed_in.auth.unwrap().ends_with(r#", Token="t1""#));
        assert_eq!(c.cover_url("al1", 600), format!("{}/Items/al1/Images/Primary?maxWidth=600", fake.url()));
    }

    #[test]
    fn a_refused_address_is_made_new_once() {
        let (ctl, fake) = fake();
        let c = Client::at(&config(&fake.url()), None);
        c.ping().unwrap();
        let old = c.stream("s1");
        ctl.tokens.lock().unwrap().clear();
        let new = c.fresh_stream("s1", &old).unwrap();
        assert!(new.auth.as_ref().unwrap().ends_with(r#", Token="t2""#));
        assert_eq!(c.fresh_stream("s1", &old), Some(new));
        assert_eq!(ctl.sign_ins.load(SeqCst), 2);
        *ctl.sign_in_answer.lock().unwrap() = Some(Resp::status(503));
        assert_eq!(c.fresh_stream("s1", &c.stream("s1")), None);
    }

    /// The producer asks for it, and main joins the producer.
    #[test]
    fn a_silent_sign_in_does_not_hold_the_address() {
        let (ctl, fake) = fake();
        *ctl.sign_in_answer.lock().unwrap() = Some(Resp { stall_after: Some(0), ..Resp::ok("{}") });
        let c = Client::at(&config(&fake.url()), None);
        let asking = c.clone();
        let ping = std::thread::spawn(move || asking.ping());
        std::thread::sleep(Duration::from_millis(200));
        let t = std::time::Instant::now();
        assert_eq!(c.stream("s1").auth, None);
        assert!(t.elapsed() < Duration::from_millis(50) && !ping.is_finished());
    }

    #[test]
    fn plays_are_reported_without_counting_a_skipped_song() {
        let (ctl, fake) = fake();
        let c = Client::at(&config(&fake.url()), None);
        let asked = || ctl.seen.lock().unwrap().iter().skip(1).map(|r| format!("{} {}", r.method, r.path)).collect::<Vec<_>>();
        c.scrobble("s1", false);
        assert_eq!(asked(), ["POST /Sessions/Playing/Progress"]);
        c.scrobble("s1", true);
        assert_eq!(asked()[1..], ["POST /Sessions/Playing/Stopped", "POST /UserPlayedItems/s1", "POST /Sessions/Playing/Progress"]);
        let seen = ctl.seen.lock().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&seen[1].body).unwrap(), json!({"ItemId": "s1", "PositionTicks": 0}));
        assert_eq!(serde_json::from_str::<Value>(&seen[2].body).unwrap(), json!({"ItemId": "s1", "Failed": true}));
        assert!(seen[3].query["datePlayed"].ends_with('Z') && seen[3].query["datePlayed"].len() == 20);
    }

    #[test]
    fn lyrics_come_with_their_times() {
        let ctl = Arc::new(JellyfinCtl::default());
        let server = jellyfin(&ctl, |r| match &*r.path {
            "/Audio/timed/Lyrics" => Resp::ok(r#"{"Metadata":{},"Lyrics":[{"Text":"one","Start":201800000},{"Text":"two","Start":319500000}]}"#),
            "/Audio/plain/Lyrics" => Resp::ok(r#"{"Metadata":{},"Lyrics":[{"Text":"one"},{"Text":"two","Start":null}]}"#),
            _ => Resp::status(404),
        });
        let c = Client::at(&config(&server.url()), None);
        assert_eq!(c.lyrics("timed"), Ok(Some("[00:20.180]one\n[00:31.950]two".into())));
        assert_eq!(c.lyrics("plain"), Ok(Some("one\ntwo".into())));
        assert_eq!(c.lyrics("none"), Ok(None));
    }

    #[test]
    fn a_date_is_written_in_utc() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_798_223_405), "2026-12-25T18:30:05Z");
        assert_eq!(utc(1_835_395_200), "2028-02-29T00:00:00Z");
    }

    /// Jellyfin at home (`~/.config/keet-test/jellyfin.txt`), one device for
    /// every run. It is a household's: nothing changes there but this user's
    /// play counts. These tests print counts and times only.
    fn home_client() -> Client {
        let config = crate::server::tests::home_config("jellyfin", ServerKind::Jellyfin);
        let file = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".config/keet-test/jellyfin-sign-in.json");
        Client::at(&config, Some(file))
    }

    /// The songs of the library named Music: real ones, few.
    fn home_songs(c: &Client) -> Vec<Song> {
        let views: Value = read(&c.send("GET", "/UserViews", None).unwrap()).unwrap();
        let music = views["Items"].as_array().unwrap().iter().find(|v| v["Name"] == "Music").unwrap()["Id"].as_str().unwrap().to_string();
        c.page(&format!("/Items?ParentId={music}&IncludeItemTypes=Audio&Recursive=true&SortBy=SortName&{FIELDS}&Limit={PAGE}")).unwrap().songs().collect()
    }

    #[test]
    #[ignore]
    fn jellyfin_home() {
        let c = home_client();
        let timed = |what: &str, t: std::time::Instant| println!("{what} in {:?}", t.elapsed());
        let t = std::time::Instant::now();
        c.ping().unwrap();
        timed("ping", t);
        let t = std::time::Instant::now();
        let songs = c.songs().unwrap();
        timed(&format!("{} songs", songs.len()), t);
        assert_eq!(songs.iter().map(|s| &s.id).collect::<HashSet<_>>().len(), songs.len());
        println!("without a suffix {}, a rate {}, a title {}, an artist {}",
            songs.iter().filter(|s| s.suffix.is_empty()).count(),
            songs.iter().filter(|s| s.sampling_rate.is_none()).count(),
            songs.iter().filter(|s| s.title.is_none()).count(),
            songs.iter().filter(|s| s.artist.is_none()).count());
        for (id, _) in c.playlists().unwrap() {
            let t = std::time::Instant::now();
            timed(&format!("a playlist of {}", c.playlist(&id).unwrap().len()), t);
        }
    }

    #[test]
    #[ignore]
    fn jellyfin_home_streams() {
        let c = home_client();
        let songs = home_songs(&c);
        println!("{} songs in Music", songs.len());
        crate::server::tests::stream_one_of_each(crate::server::Client::Jellyfin(c), &songs, &["flac", "mp3", "aiff", "aif"]);
    }

    #[test]
    #[ignore]
    fn jellyfin_home_plays() {
        let c = home_client();
        let id = home_songs(&c)[0].id.clone();
        let plays = || read::<Value>(&c.send("GET", &format!("/UserItems/{id}/UserData"), None).unwrap()).unwrap()["PlayCount"].as_i64().unwrap();
        let before = plays();
        c.scrobble(&id, false);
        assert_eq!(plays(), before, "a song that starts is no play");
        c.scrobble(&id, true);
        println!("plays {before} -> {}", plays());
        assert_eq!(plays(), before + 1);
    }

    /// Eleven minutes: Jellyfin ends a "now playing" it hears nothing of for 5,
    /// looking every 5, and writes its play state then. One song only started,
    /// one played.
    #[test]
    #[ignore]
    fn jellyfin_home_plays_after_idle() {
        let config = crate::server::tests::home_config("jellyfin", ServerKind::Jellyfin);
        let dir = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".config/keet-test");
        let started = home_client();
        let played = Client::at(&config, Some(dir.join("jellyfin-sign-in-2.json")));
        let songs = home_songs(&started);
        let state = |n: usize| {
            let v: Value = read(&started.send("GET", &format!("/UserItems/{}/UserData", songs[n].id), None).unwrap()).unwrap();
            (v["PlayCount"].as_i64().unwrap(), v["Played"].as_bool().unwrap())
        };
        let before = (state(1), state(2));
        started.scrobble(&songs[1].id, false);
        played.scrobble(&songs[2].id, false);
        played.scrobble(&songs[2].id, true);
        std::thread::sleep(Duration::from_secs(660));
        println!("started {:?} -> {:?}, played {:?} -> {:?}", before.0, state(1), before.1, state(2));
        assert_eq!((state(1).0, state(2).0), (before.0.0, before.1.0 + 1));
    }

    #[test]
    #[ignore]
    fn jellyfin_home_lyrics() {
        let c = home_client();
        let songs = home_songs(&c);
        let t = std::time::Instant::now();
        let found: Vec<String> = songs.iter().filter_map(|s| c.lyrics(&s.id).unwrap()).collect();
        let timed = found.iter().filter(|l| matches!(crate::lyrics::parse_lyrics(l), crate::lyrics::Lyrics::Synced(_))).count();
        println!("{} songs asked in {:?}: {} with lyrics, {timed} of them timed", songs.len(), t.elapsed(), found.len());
        assert_eq!(timed, 2);
    }
}
