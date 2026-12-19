//! What this process knows of each configured server: its client and the
//! songs it listed, by `ServerId`. Filled as sources are loaded; read by the
//! decoder (to open a stream), the metadata scan (tags) and the workers
//! (covers, scrobbles).

use crate::subsonic::{Client, Song};
use crate::track::{RemoteTrack, ServerId};
use std::collections::HashMap;
use std::sync::RwLock;

pub struct ServerEntry {
    pub client: Client,
    pub songs: HashMap<Box<str>, Song>,
}

static SERVERS: RwLock<Vec<ServerEntry>> = RwLock::new(Vec::new());

/// The configured servers, in `ServerId` order (forgets every listed song).
pub fn set_servers(clients: Vec<Client>) {
    if let Ok(mut s) = SERVERS.write() {
        *s = clients.into_iter().map(|client| ServerEntry { client, songs: HashMap::new() }).collect();
    }
}

pub fn add_songs(server: ServerId, songs: Vec<Song>) {
    if let Ok(mut s) = SERVERS.write() {
        if let Some(entry) = s.get_mut(server.0 as usize) {
            entry.songs.extend(songs.into_iter().map(|song| (song.id.clone(), song)));
        }
    }
}

pub fn song(track: &RemoteTrack) -> Option<Song> {
    SERVERS.read().ok()?.get(track.server.0 as usize)?.songs.get(&track.id).cloned()
}

pub fn client(server: ServerId) -> Option<Client> {
    SERVERS.read().ok()?.get(server.0 as usize).map(|e| e.client.clone())
}

/// The track a listed song plays as.
pub fn track_of(server: ServerId, song: &Song) -> crate::track::Track {
    crate::track::Track::Remote(RemoteTrack {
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
