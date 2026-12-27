//! What this process knows of each configured server: its client and the
//! songs it listed, by `ServerId`. Filled as sources are loaded; read by the
//! decoder (to open a stream), the metadata scan (tags) and the workers
//! (covers, scrobbles).

use crate::server::{Client, Song};
use crate::track::{RemoteTrack, ServerId, Track};
use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

pub struct ServerEntry {
    pub client: Client,
    pub songs: HashMap<Box<str>, Song>,
    /// Songs a later listing gave other tags, until the playlist shows them
    /// ([`take_retagged`]).
    retagged: HashSet<Box<str>>,
}

static SERVERS: RwLock<Vec<ServerEntry>> = RwLock::new(Vec::new());

/// The configured servers, in `ServerId` order (forgets every listed song).
pub fn set_servers(clients: Vec<Client>) {
    if let Ok(mut s) = SERVERS.write() {
        *s = clients.into_iter().map(|client| ServerEntry { client, songs: HashMap::new(), retagged: HashSet::new() }).collect();
    }
}

pub fn add_songs(server: ServerId, songs: Vec<Song>) {
    if let Ok(mut s) = SERVERS.write() {
        if let Some(entry) = s.get_mut(server.0 as usize) {
            for song in songs {
                if entry.songs.get(&song.id).is_some_and(|old| !old.same_tags(&song)) {
                    entry.retagged.insert(song.id.clone());
                }
                entry.songs.insert(song.id.clone(), song);
            }
        }
    }
}

/// How many of `tracks` still show the tags they had before a listing.
pub fn retagged(tracks: &[Track]) -> usize {
    let Ok(s) = SERVERS.read() else { return 0 };
    if s.iter().all(|e| e.retagged.is_empty()) {
        return 0;
    }
    let is_retagged = |t: &&Track| matches!(t, Track::Remote(r) if s.get(r.server.0 as usize).is_some_and(|e| e.retagged.contains(&r.id)));
    tracks.iter().filter(is_retagged).count()
}

/// Those tracks' songs as they are now, for the playlist to show; asked for
/// once.
pub fn take_retagged(tracks: &[Track]) -> HashMap<Track, Song> {
    if retagged(tracks) == 0 {
        return HashMap::new(); // every playlist edit asks
    }
    let Ok(mut s) = SERVERS.write() else { return HashMap::new() };
    let mut taken = HashMap::new();
    for t in tracks {
        let Track::Remote(r) = t else { continue };
        let Some(e) = s.get_mut(r.server.0 as usize) else { continue };
        if e.retagged.remove(&r.id) {
            taken.extend(e.songs.get(&r.id).map(|song| (t.clone(), song.clone())));
        }
    }
    taken
}

pub fn song(track: &RemoteTrack) -> Option<Song> {
    SERVERS.read().ok()?.get(track.server.0 as usize)?.songs.get(&track.id).cloned()
}

pub fn client(server: ServerId) -> Option<Client> {
    SERVERS.read().ok()?.get(server.0 as usize).map(|e| e.client.clone())
}

/// The track a listed song plays as.
pub fn track_of(server: ServerId, song: &Song) -> Track {
    Track::Remote(RemoteTrack {
        server,
        id: song.id.clone(),
        suffix: song.suffix.to_ascii_lowercase().into_boxed_str(),
    })
}

/// Tests share the process-wide list: each takes it in turn and sets what it
/// needs.
#[cfg(test)]
pub fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
