//! Saved copies of servers' song lists. Jellyfin takes over a minute to list
//! 50,000 songs: a list that took long is kept, the next start opens from it at
//! once, and the server is asked again in the background.
//!
//! Song details only, no sign-in: the server and user are hashed in the name.

use crate::server::Song;
use std::path::PathBuf;
use std::time::Duration;

/// A listing that took longer than this is kept. By time, not by songs:
/// Navidrome lists 50,000 in 1.2 s and needs no copy.
const KEEP_OVER: Duration = Duration::from_secs(2);
/// Another format's copy is ignored.
const FORMAT: u32 = 1;

pub struct Lists {
    dir: PathBuf,
    over: Duration,
}

/// The first 16 hex digits of `text`'s MD5.
fn hash(text: &str) -> String {
    use md5::{Digest, Md5};
    format!("{:x}", Md5::digest(text.as_bytes()))[..16].to_string()
}

impl Lists {
    pub fn in_config() -> Option<Lists> {
        // Tests must never read or write the user's real files.
        if cfg!(test) {
            return None;
        }
        crate::playlist::keet_config_dir().map(|d| Lists::at(d.join("lists"), KEEP_OVER))
    }

    pub fn at(dir: PathBuf, over: Duration) -> Lists {
        Lists { dir, over }
    }

    fn file(&self, owner: &str, list: &str) -> PathBuf {
        self.dir.join(format!("{}-{}.json", hash(owner), hash(list)))
    }

    /// The copy of `owner`'s `list` (a playlist's name, empty for the whole
    /// server). None when there is none that reads.
    pub fn load(&self, owner: &str, list: &str) -> Option<Vec<Song>> {
        #[derive(serde::Deserialize)]
        struct Copy {
            format: u32,
            songs: Vec<Song>,
        }
        let text = std::fs::read(self.file(owner, list)).ok()?;
        serde_json::from_slice::<Copy>(&text).ok().filter(|c| c.format == FORMAT).map(|c| c.songs)
    }

    /// Keep what a listing gave when it `took` long, else drop the copy there
    /// was. Best effort: without a copy the next start waits for the server.
    pub fn keep(&self, owner: &str, list: &str, songs: &[Song], took: Duration) {
        #[derive(serde::Serialize)]
        struct Copy<'a> {
            format: u32,
            songs: &'a [Song],
        }
        let file = self.file(owner, list);
        if took <= self.over {
            let _ = std::fs::remove_file(file);
            return;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        if let Ok(text) = serde_json::to_vec(&Copy { format: FORMAT, songs }) {
            let _ = crate::playlist::write_atomic(&file, &text);
        }
    }

    /// Delete the copies of servers that are none of `owners`.
    pub fn forget_others(&self, owners: &[String]) {
        let ours: Vec<String> = owners.iter().map(|o| hash(o)).collect();
        let is_hash = |s: &str| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit());
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((owner, list)) = name.strip_suffix(".json").and_then(|n| n.split_once('-')) else { continue };
            // Only a file this module can have written.
            if is_hash(owner) && is_hash(list) && !ours.iter().any(|o| o == owner) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("keet-lists-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn some_songs() -> Vec<Song> {
        vec![Song { id: "s1".into(), title: Some("T".into()), sampling_rate: Some(96_000), suffix: "flac".into(), ..Default::default() }]
    }

    #[test]
    fn a_slow_list_is_kept_and_a_quick_one_deletes_the_copy() {
        let l = Lists::at(tmp_dir("keep"), Duration::from_secs(2));
        let songs = some_songs();
        l.keep("me", "", &songs, Duration::from_millis(2001));
        assert_eq!(l.load("me", "").as_ref(), Some(&songs));
        assert_eq!((l.load("me", "Workout"), l.load("you", "")), (None, None), "another list or user has its own");
        l.keep("me", "", &songs, Duration::from_secs(2));
        assert_eq!(l.load("me", ""), None);
    }

    #[test]
    fn a_damaged_or_foreign_copy_is_no_copy() {
        let l = Lists::at(tmp_dir("damaged"), Duration::ZERO);
        l.keep("me", "", &some_songs(), Duration::from_secs(1));
        let file = l.file("me", "");
        let text = std::fs::read_to_string(&file).unwrap();
        for bad in [&text[..text.len() / 2], &text.replace(r#""format":1"#, r#""format":2"#)] {
            assert_ne!(bad, text);
            std::fs::write(&file, bad).unwrap();
            assert_eq!(l.load("me", ""), None);
        }
    }

    #[test]
    fn copies_of_other_servers_are_deleted() {
        let l = Lists::at(tmp_dir("others"), Duration::ZERO);
        for (owner, list) in [("me", ""), ("me", "Workout"), ("you", "")] {
            l.keep(owner, list, &some_songs(), Duration::from_secs(1));
        }
        // Not one of ours: left alone.
        std::fs::write(l.dir.join("notes.json"), "x").unwrap();
        l.forget_others(&["me".into()]);
        assert!(l.load("me", "").is_some() && l.load("me", "Workout").is_some() && l.load("you", "").is_none());
        assert_eq!(std::fs::read_dir(&l.dir).unwrap().count(), 3);
    }
}
