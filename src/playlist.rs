use std::fs;
use std::path::{Path, PathBuf};

use crate::state::SUPPORTED_EXTENSIONS;
use crate::track::Track;

pub fn shuffle_list<T>(list: &mut [T]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    // A monotonic counter ensures two shuffles within the same clock tick still
    // get distinct seeds (wall-clock nanos alone isn't enough when called back-to-back).
    static SEED_COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E3779B97F4A7C15);
    let counter = SEED_COUNTER.fetch_add(1, Ordering::Relaxed);
    // SplitMix64 finalizer — scrambles correlated inputs into uncorrelated 64-bit states.
    let mut seed = nanos ^ counter.wrapping_mul(0x9E3779B97F4A7C15);
    seed = (seed ^ (seed >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    seed = (seed ^ (seed >> 27)).wrapping_mul(0x94D049BB133111EB);
    seed ^= seed >> 31;

    let mut rng = seed;
    for i in (1..list.len()).rev() {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        list.swap(i, (rng >> 32) as usize % (i + 1));
    }
}

/// Shuffle `list` (`first`, a resumed session's track, at its front) and give
/// back its own order, for when shuffle is switched off.
pub fn shuffle_from(list: &mut [Track], first: Option<usize>) -> Vec<Track> {
    let order = list.to_vec();
    match first {
        Some(i) => {
            list.swap(0, i);
            shuffle_list(&mut list[1..]);
        }
        None => shuffle_list(list),
    }
    order
}

/// What a source holds.
#[derive(Debug, PartialEq)]
pub struct Loaded {
    pub tracks: Vec<Track>,
    /// A server's list as it was saved, not as it is now.
    pub from_copy: bool,
}

/// The tracks of one source; Err is the line to show (`reason: path`). With
/// `use_copy`, a server's list may be the saved one (`saved_list`).
pub fn load_source(src: &crate::track::Source, use_copy: bool) -> Result<Loaded, String> {
    load_with(src, crate::saved_list::Lists::in_config().as_ref(), use_copy)
}

fn load_with(src: &crate::track::Source, copies: Option<&crate::saved_list::Lists>, use_copy: bool) -> Result<Loaded, String> {
    use crate::track::Source;
    match src {
        Source::Local(p) => {
            let tracks = build_playlist(p).map_err(|e| format!("{e}: {}", p.display()))?;
            Ok(Loaded { tracks, from_copy: false })
        }
        Source::Server(id) | Source::ServerPlaylist(id, _) => {
            let Some(client) = crate::catalog::client(*id) else {
                return Err(format!("{}: not in config.json", src.key(&crate::track::server_names())));
            };
            let said = |e: crate::server::ServerError| format!("{}: {e}", client.name());
            let owner = client.identity();
            let list = if let Source::ServerPlaylist(_, name) = src { name.as_str() } else { "" };
            let copy = copies.filter(|_| use_copy).and_then(|c| c.load(&owner, list));
            let from_copy = copy.is_some();
            let asked = std::time::Instant::now();
            client.try_password_again();
            let songs = match (copy, src) {
                (Some(songs), _) => songs,
                (None, Source::ServerPlaylist(_, name)) => {
                    let lists = client.playlists().map_err(said)?;
                    // The name as typed first, then any case.
                    let found = lists.iter().find(|(_, n)| n == name)
                        .or_else(|| lists.iter().find(|(_, n)| n.to_lowercase() == name.to_lowercase()));
                    let Some((list_id, _)) = found else {
                        return Err(format!("{}: no playlist named {name}", client.name()));
                    };
                    client.playlist(list_id).map_err(said)?
                }
                (None, _) => {
                    client.ping().map_err(said)?;
                    client.songs().map_err(said)?
                }
            };
            if songs.is_empty() {
                return Err(format!("{}: no songs", client.name()));
            }
            if let Some(c) = copies.filter(|_| !from_copy) {
                c.keep(&owner, list, &songs, asked.elapsed());
            }
            let tracks: Vec<Track> = songs.iter().map(|s| crate::catalog::track_of(*id, s)).collect();
            crate::catalog::add_songs(*id, songs);
            crate::release_freed_memory();
            Ok(Loaded { tracks, from_copy })
        }
    }
}

pub fn build_playlist(path: &Path) -> Result<Vec<Track>, Box<dyn std::error::Error>> {
    Ok(build_paths(path)?.into_iter().map(Track::Local).collect())
}

fn has_audio_extension(path: &Path) -> bool {
    path.extension().is_some_and(|e| SUPPORTED_EXTENSIONS.contains(&e.to_string_lossy().to_lowercase().as_str()))
}

/// The audio files under a folder, and what in it could not be read (a
/// subfolder on a drive that is away: its files are unknown, not gone).
fn scan_folder(path: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // Track visited directories by canonical path so a symlink pointing back up
    // the tree can't drive scan_dir into unbounded (stack-overflowing) recursion.
    fn scan_dir(dir: &Path, list: &mut Vec<PathBuf>, unread: &mut Vec<PathBuf>, visited: &mut std::collections::HashSet<PathBuf>) {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !visited.insert(canonical) {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else { return unread.push(dir.to_path_buf()) };
        for entry in entries {
            let Ok(p) = entry.map(|e| e.path()) else {
                unread.push(dir.to_path_buf());
                continue;
            };
            match fs::metadata(&p) {
                Ok(m) if m.is_dir() => scan_dir(&p, list, unread, visited),
                Ok(m) => if m.is_file() && has_audio_extension(&p) { list.push(p) },
                // A link to nothing: a song that is gone, or a folder that may be back.
                Err(_) => if !has_audio_extension(&p) { unread.push(p) },
            }
        }
    }
    let (mut list, mut unread) = (Vec::new(), Vec::new());
    scan_dir(path, &mut list, &mut unread, &mut std::collections::HashSet::new());
    list.sort();
    (list, unread)
}

/// The files a folder, an M3U or a single file names.
fn build_paths(path: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    // Check for M3U playlist file
    if let Some(ext) = path.extension() {
        let ext_lower = ext.to_string_lossy().to_lowercase();
        if ext_lower == "m3u" || ext_lower == "m3u8" {
            return parse_m3u(path);
        }
    }

    let mut list = Vec::new();

    if path.is_file() {
        // A supported extension is taken as it is (a damaged file is a
        // "Skip:" when it plays); another is looked into. Taken whatever it
        // was, README.md became the playlist, played nothing, and Keet ended.
        if !has_audio_extension(path) && !crate::metadata::is_audio_file(path) {
            return Err("Not an audio file".into());
        }
        list.push(path.to_path_buf());
    } else if path.is_dir() {
        list = scan_folder(path).0;
    }

    if list.is_empty() {
        return Err("No audio files found".into());
    }
    Ok(list)
}

/// Returns the platform-aware Keet config directory.
pub fn keet_config_dir() -> Option<PathBuf> {
    if cfg!(target_os = "windows") {
        std::env::var("APPDATA").ok().map(|p| PathBuf::from(p).join("keet"))
    } else {
        std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".config").join("keet"))
    }
}

/// Parse an M3U/M3U8 playlist file into a list of audio file paths.
pub fn parse_m3u(path: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    // Bytes, not a String: plain .m3u files are often Windows-1252/Latin-1,
    // and reading them as UTF-8 failed the whole playlist.
    let bytes = fs::read(path)?;
    // Windows editors commonly prepend a UTF-8 BOM, which would otherwise glue
    // itself to the first entry's path and make it unresolvable.
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut list = Vec::new();

    for line in bytes.split(|&b| b == b'\n') {
        let line = line.trim_ascii();
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let resolve = |entry: PathBuf| if entry.is_absolute() { entry } else { parent.join(entry) };
        let Some(track_path) = m3u_entry_candidates(line).into_iter().map(resolve).find(|p| p.is_file()) else {
            continue;
        };
        if let Some(ext) = track_path.extension() {
            if SUPPORTED_EXTENSIONS.contains(&ext.to_string_lossy().to_lowercase().as_str()) {
                list.push(track_path);
            }
        }
    }

    if list.is_empty() {
        return Err("No audio files found in playlist".into());
    }
    Ok(list)
}

/// The paths an M3U line may name, best guess first: the line as UTF-8; or,
/// when it is not valid UTF-8, its raw bytes as the path (Unix stores names
/// as bytes, so this is exact for a playlist written on the same system) and
/// then the line read as Windows-1252 (what Windows tools write in "ANSI").
///
/// Only 1252 among the ANSI code pages, deliberately. "ANSI" is whatever the
/// writing PC's locale was (1250 Central European, 1251 Cyrillic, 932
/// Japanese …), and the file does not say which. 1252 is a 32-entry table
/// here; the others need full code-page tables (932 alone is thousands of
/// entries — in practice the `encoding_rs` crate, a sizeable share of a
/// binary kept small on purpose, see native-tls in CLAUDE.md) for playlists
/// that are rarer every year: Windows tools write `.m3u8`/UTF-8 now. 1252
/// covers the Western-European playlists that were the common case.
fn m3u_entry_candidates(line: &[u8]) -> Vec<PathBuf> {
    if let Ok(s) = std::str::from_utf8(line) {
        return vec![PathBuf::from(s)];
    }
    let ansi = PathBuf::from(line.iter().map(|&b| windows_1252(b)).collect::<String>());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        vec![PathBuf::from(std::ffi::OsStr::from_bytes(line)), ansi]
    }
    #[cfg(not(unix))]
    vec![ansi]
}

/// One Windows-1252 byte as a char. It is Latin-1 except for 0x80–0x9F,
/// where it keeps its punctuation (’ “ ” – — … €): read as Latin-1 those
/// are control characters, and the entry would silently miss its file. The five
/// unassigned bytes keep their Latin-1 meaning.
pub(crate) fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}',
        '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

/// Write `bytes` to `path` whole or not at all: into a temporary file beside
/// it, then renamed over it (atomic on the same filesystem, POSIX and
/// Windows alike), so a failed or interrupted write never leaves a
/// truncated file. The temporary name is unique per call, so two workers
/// saving the same file cannot trample each other's half-written copy.
///
/// The file keeps its permissions on Unix (`config.json` holds server
/// passwords, and `chmod 600` was undone by the next save), and a symlink
/// stays one: what it points at is rewritten.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let linked = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let target = if linked { fs::canonicalize(path)? } else { path.to_path_buf() };
    let path = target.as_path();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{}.keet-tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    write_like(path, &tmp, bytes).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    // On Windows a rename over a file that another process has open (a
    // virus scanner or the search indexer reading the file just written)
    // fails for a moment; a few short retries ride
    // that out. Elsewhere a rename replaces an open file, so one try.
    let tries = if cfg!(windows) { 5 } else { 1 };
    let mut result = fs::rename(&tmp, path);
    for _ in 1..tries {
        match &result {
            // Access denied (os error 5), or a sharing violation (32: the
            // file open without delete sharing), which is not PermissionDenied.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32) => {
                std::thread::sleep(std::time::Duration::from_millis(20));
                result = fs::rename(&tmp, path);
            }
            _ => break,
        }
    }
    // A temp file is left behind only if the process dies between the write
    // and the rename (a crash or power loss mid-save). It is a dot-file next
    // to the target, a few KB, and the next save of that file does not need
    // it; scanning for and deleting such leftovers at startup would be more
    // code (and more deleting of files) than the rare leftover is worth.
    result.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Write `bytes` to the new file `tmp` with the permissions `path` has, from
/// its first moment (never readable by more users than `path` is).
fn write_like(path: &Path, tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Ok(m) = fs::metadata(path) {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = m.permissions().mode() & 0o777;
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(tmp)?;
        // The umask took bits away from `mode`: the file's own are put back.
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        return std::io::Write::write_all(&mut f, bytes);
    }
    let _ = path;
    fs::write(tmp, bytes)
}

/// Save a playlist as an M3U file. Returns its path and the tracks written:
/// a server's song has no path to write, so it is left out.
/// If `name` contains a path separator, treat it as a full path.
/// Otherwise, save to ~/.config/keet/playlists/<name>.m3u.
pub fn save_m3u(playlist: &[Track], name: &str) -> Result<(PathBuf, usize), Box<dyn std::error::Error>> {
    // ".M3U" is an M3U too: a case-sensitive check made "Mix.M3U" into
    // "Mix.m3u" beside it (on a case-sensitive file system) or "Mix.M3U.m3u".
    let is_m3u = |n: &str| {
        let lower = n.to_ascii_lowercase();
        lower.ends_with(".m3u") || lower.ends_with(".m3u8")
    };
    let path = if name.contains('/') || name.contains('\\') {
        let p = PathBuf::from(name);
        match p.file_name() {
            // Appended: `with_extension` cut "Vol. 1" and "Vol. 2" to the
            // same "Vol.m3u", and the second save took the first's place.
            Some(n) if !is_m3u(&n.to_string_lossy()) => {
                let mut n = n.to_os_string();
                n.push(".m3u");
                p.with_file_name(n)
            }
            _ => p,
        }
    } else {
        let dir = keet_config_dir()
            .ok_or("Could not determine config directory")?
            .join("playlists");
        fs::create_dir_all(&dir)?;
        let filename = if is_m3u(name) {
            name.to_string()
        } else {
            format!("{}.m3u", name)
        };
        dir.join(&filename)
    };

    let tracks: Vec<&Path> = playlist.iter().filter_map(Track::local_path).collect();
    if tracks.is_empty() && !playlist.is_empty() {
        return Err("a server's songs have no file to list in an M3U".into());
    }

    // Ensure parent directory exists for arbitrary paths
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut content: Vec<u8> = b"#EXTM3U\n".to_vec();
    for track in &tracks {
        // Absolute: tracks opened as `keet .` are relative to that folder, and
        // an entry is read against the PLAYLIST's (none of them loaded back).
        let track = std::path::absolute(track).unwrap_or_else(|_| track.to_path_buf());
        // Unix paths are bytes: written as they are, a name that is not valid
        // UTF-8 still resolves when the playlist is read back.
        #[cfg(unix)]
        content.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(track.as_os_str()));
        #[cfg(not(unix))]
        content.extend_from_slice(track.to_string_lossy().as_bytes());
        content.push(b'\n');
    }
    // Whole or not at all: a write failing half-way (a full disk, a network
    // share dropping out) must not leave a truncated playlist.
    write_atomic(&path, &content)?;
    Ok((path, tracks.len()))
}

/// A track as edits and rescans compare it: a local file by its canonical
/// path (a symlink and its target are one track), a remote one as it is.
pub fn canonical(t: &Track) -> Track {
    match t {
        Track::Local(p) => Track::Local(fs::canonicalize(p).unwrap_or_else(|_| p.clone())),
        Track::Remote(_) => t.clone(),
    }
}

/// The playlist for the next repeat-all cycle (before any shuffle). With a
/// folder among the sources, every source is read again so new files join the
/// cycle; otherwise (M3U or single files) the current list is kept. Either way
/// tracks the user removed stay out (`removed` holds canonical paths) and
/// duplicates collapse. All of it is I/O — directory walks and one path lookup
/// per track — so it runs off the UI thread (on a big or network library it
/// would freeze the UI at every wrap).
pub fn next_cycle(
    sources: &[crate::track::Source],
    current: &[Track],
    removed: &std::collections::HashSet<Track>,
) -> Vec<Track> {
    use crate::track::Source;
    // A whole server is read again like a folder; a server playlist is kept
    // like an M3U.
    if keeps_repeats(sources) {
        return current.to_vec();
    }
    let changes = |s: &Source| match s {
        Source::Local(p) => p.is_dir(),
        Source::Server(_) => true,
        Source::ServerPlaylist(..) => false,
    };
    if sources.iter().any(changes) {
        // A slow server's saved list, or every round would wait for it.
        let read = read_sources(sources, current, true);
        // Something not readable this time (a share gone offline): what there
        // was stays, with what is new.
        let mut list = if read.errors.is_empty() { read.fresh.clone() } else { current.to_vec() };
        apply_rescan(&mut list, &read, None, removed);
        return list;
    }
    let mut list = current.to_vec();
    let mut seen = std::collections::HashSet::new();
    list.retain(|t| {
        let key = canonical(t);
        !removed.contains(&key) && seen.insert(key)
    });
    list
}

/// Whether a song may be in the list twice: a server's playlist, alone, is as
/// it is there. Any other list holds each track once.
pub fn keeps_repeats(sources: &[crate::track::Source]) -> bool {
    matches!(sources, [crate::track::Source::ServerPlaylist(..)])
}

/// What a rescan found on disk. Built off the UI thread by [`scan_sources`]
/// (directory walks and path canonicalisation can take seconds on a large or
/// network library) and applied on it by [`apply_rescan`].
#[derive(Default)]
pub struct RescanResult {
    /// Every track the sources hold now, in source order.
    pub fresh: Vec<Track>,
    /// Canonical form of each track seen (fresh tracks and the playlist
    /// snapshot) where it is not the track itself, so applying needs no
    /// filesystem access.
    pub canon: std::collections::HashMap<Track, Track>,
    /// Why each source, or a folder in one, could not be read: its tracks are
    /// then unknown, not gone.
    pub errors: Vec<String>,
    /// See [`keeps_repeats`].
    pub repeats: bool,
}

/// Read every source (folder or M3U) and canonicalise the paths. Pure I/O;
/// `snapshot` is the playlist at the time, canonicalised here too.
pub fn scan_sources(sources: &[crate::track::Source], snapshot: &[Track]) -> RescanResult {
    read_sources(sources, snapshot, false)
}

/// `use_copy`: see [`load_source`].
fn read_sources(sources: &[crate::track::Source], snapshot: &[Track], use_copy: bool) -> RescanResult {
    let mut fresh = Vec::new();
    let mut errors = Vec::new();
    for src in sources {
        if let Some(dir) = src.local().filter(|p| p.is_dir()) {
            let (files, unread) = scan_folder(dir);
            // Only a folder the list has songs from: a drive's `.Trashes` or
            // `lost+found` can never be read, and no deleted song would go.
            let ours = |d: &&PathBuf| snapshot.iter().any(|t| t.local_path().is_some_and(|p| p.starts_with(d)));
            if files.is_empty() {
                errors.push(format!("No audio files found: {}", dir.display()));
            } else if let Some(d) = unread.iter().find(ours) {
                errors.push(format!("cannot read {}", d.display()));
            }
            fresh.extend(files.into_iter().map(Track::Local));
            continue;
        }
        match load_source(src, use_copy) {
            Ok(list) => fresh.extend(list.tracks),
            Err(why) => errors.push(why),
        }
    }
    let canon = fresh
        .iter()
        .chain(snapshot)
        .map(|t| (t, canonical(t)))
        .filter(|(t, c)| *t != c)
        .map(|(t, c)| (t.clone(), c))
        .collect();
    RescanResult { fresh, canon, errors, repeats: keeps_repeats(sources) }
}

/// Diff the playlist against what is on disk, across ALL sources at once.
/// Tracks no longer found are dropped (except the one playing), new ones are
/// appended in source order, duplicates collapse, and tracks the user removed
/// (`removed`, canonical paths) are never brought back. One diff for all
/// sources: diffed one by one, the second folder's pass would drop
/// everything the first kept. When a source could not be read nothing is dropped:
/// its tracks are unknown, not gone. Returns (added, removed).
pub fn apply_rescan(
    playlist: &mut Vec<Track>,
    r: &RescanResult,
    current_track: Option<&Track>,
    removed: &std::collections::HashSet<Track>,
) -> (usize, usize) {
    use std::collections::HashSet;
    let key = |t: &Track| r.canon.get(t).cloned().unwrap_or_else(|| t.clone());
    let fresh_keys: HashSet<Track> = r.fresh.iter().map(key).filter(|k| !removed.contains(k)).collect();

    let before = playlist.len();
    if r.errors.is_empty() {
        playlist.retain(|t| fresh_keys.contains(&key(t)) || current_track == Some(t));
    }
    let dropped = before - playlist.len();

    let mut have: HashSet<Track> = playlist.iter().map(key).collect();
    let mut added = 0;
    for f in &r.fresh {
        let k = key(f);
        if !removed.contains(&k) && have.insert(k) {
            playlist.push(f.clone());
            added += 1;
        }
    }
    // Collapse duplicates already in the list (the same file reached through
    // two sources or a symlink), keeping the first — except for the playing
    // file, whose PLAYING entry stays: keeping an earlier copy instead moved
    // playback to that position, replaying or skipping a stretch.
    let current_key = current_track.map(key);
    let mut seen = HashSet::new();
    let mut kept_current = false;
    playlist.retain(|p| {
        let k = key(p);
        if current_key.as_ref() == Some(&k) {
            let keep = !kept_current && current_track == Some(p);
            kept_current |= keep;
            keep
        } else {
            seen.insert(k)
        }
    });
    (added, dropped)
}

/// What [`apply_update`] changed, and where the playing track and its queue
/// are now.
pub struct Update {
    pub added: usize,
    pub removed: usize,
    pub current: usize,
    pub queued: usize,
}

/// [`apply_rescan`] for a rescan nobody asked for (a server's list opened from
/// its saved copy, now read from the server): what the user sees changes only
/// where the server did. Repeated entries stay, and so do the entry at
/// `current` and the `queued` ones after it that still exist. None, the list
/// untouched, when there is nothing new.
pub fn apply_update(
    playlist: &mut Vec<Track>,
    r: &RescanResult,
    current: usize,
    queued: usize,
    removed: &std::collections::HashSet<Track>,
) -> Option<Update> {
    use std::collections::HashSet;
    let key = |t: &Track| r.canon.get(t).cloned().unwrap_or_else(|| t.clone());
    let mut update = Update { added: 0, removed: 0, current, queued };
    if r.errors.is_empty() {
        let fresh: HashSet<Track> = r.fresh.iter().map(key).collect();
        let mut i = 0;
        playlist.retain(|t| {
            let keep = i == current || fresh.contains(&key(t));
            if !keep {
                update.removed += 1;
                if i < current {
                    update.current -= 1;
                } else if i <= current + queued {
                    update.queued -= 1;
                }
            }
            i += 1;
            keep
        });
    }
    let mut have: HashSet<Track> = playlist.iter().map(key).collect();
    for f in &r.fresh {
        let k = key(f);
        if !removed.contains(&k) && have.insert(k) {
            playlist.push(f.clone());
            update.added += 1;
        }
    }
    (update.added + update.removed > 0).then_some(update)
}

#[cfg(test)]
mod m3u_tests {
    use super::*;
    use crate::track::Track;

    fn t(p: impl Into<PathBuf>) -> Track {
        Track::Local(p.into())
    }

    fn tmp_lib(name: &str, files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("keet_rescan_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for f in files {
            fs::write(dir.join(f), b"").unwrap();
        }
        dir
    }

    #[test]
    fn a_file_that_is_not_audio_is_not_a_playlist() {
        // `o`, README.md, Enter: the playlist became [README.md], nothing
        // played, and Keet exited.
        let dir = tmp_lib("not_audio", &[]);
        fs::write(dir.join("README.md"), b"# Keet\n").unwrap();
        let err = build_playlist(&dir.join("README.md")).unwrap_err().to_string();
        assert_eq!(err, "Not an audio file");
        // A supported extension is taken as it is (a damaged one is a
        // "Skip:" when it plays, as before), and an audio file with another
        // extension is found by its content.
        fs::write(dir.join("x.mp3"), b"").unwrap();
        assert_eq!(build_playlist(&dir.join("x.mp3")).unwrap(), [t(dir.join("x.mp3"))]);
        let flac = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sine_lr.flac");
        fs::copy(&flac, dir.join("song.audio")).unwrap();
        assert_eq!(build_playlist(&dir.join("song.audio")).unwrap(), [t(dir.join("song.audio"))]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_next_repeat_cycle_rereads_folders_without_removed_tracks() {
        let a = tmp_lib("cycle_a", &["a1.flac", "a2.flac"]);
        fs::write(a.join("a3.flac"), b"").unwrap(); // added since the last cycle
        let current = vec![t(a.join("a1.flac")), t(a.join("a2.flac"))];
        let removed: std::collections::HashSet<Track> =
            [t(fs::canonicalize(a.join("a2.flac")).unwrap())].into_iter().collect();
        let next = next_cycle(&[a.clone().into()], &current, &removed);
        let _ = fs::remove_dir_all(&a);
        assert_eq!(next, vec![t(a.join("a1.flac")), t(a.join("a3.flac"))]);
    }

    #[test]
    fn the_next_repeat_cycle_of_a_playlist_file_keeps_its_order_minus_removals() {
        // Not a folder: nothing to rescan, the list stays as it was.
        let current = vec![t("/m/x.flac"), t("/m/y.flac")];
        let removed: std::collections::HashSet<Track> = [t("/m/x.flac")].into_iter().collect();
        let next = next_cycle(&[PathBuf::from("/m/list.m3u").into()], &current, &removed);
        assert_eq!(next, vec![t("/m/y.flac")]);
    }

    /// Dropped at the first wrap, a song listed twice played once from then on;
    /// one copy removed by the user took the other with it.
    #[test]
    fn the_next_repeat_cycle_of_a_server_playlist_keeps_its_repeats() {
        let list = |s: &str| s.chars().map(|c| t(format!("/{c}"))).collect::<Vec<_>>();
        let source = crate::track::Source::ServerPlaylist(crate::track::ServerId(0), "Workout".into());
        assert_eq!(next_cycle(&[source], &list("abca"), &list("b").into_iter().collect()), list("abca"));
    }

    #[test]
    fn rescan_keeps_every_source_folder() {
        // Each source used to be diffed on its own: the pass for ~/A removed
        // every track not under ~/A, then the pass for ~/B removed all of A's.
        let a = tmp_lib("multi_a", &["a1.flac", "a2.flac"]);
        let b = tmp_lib("multi_b", &["b1.flac"]);
        let sources = vec![a.clone().into(), b.clone().into()];
        let mut playlist = vec![t(a.join("a1.flac")), t(a.join("a2.flac")), t(b.join("b1.flac"))];
        fs::remove_file(a.join("a2.flac")).unwrap();
        fs::write(b.join("b2.flac"), b"").unwrap();

        let r = scan_sources(&sources, &playlist);
        let (added, removed) =
            apply_rescan(&mut playlist, &r, None, &std::collections::HashSet::new());
        let _ = (fs::remove_dir_all(&a), fs::remove_dir_all(&b));
        assert_eq!((added, removed), (1, 1));
        assert_eq!(playlist, vec![t(a.join("a1.flac")), t(b.join("b1.flac")), t(b.join("b2.flac"))]);
    }

    #[test]
    fn an_update_keeps_the_playing_song_the_queue_and_the_repeats() {
        let list = |s: &str| s.chars().map(|c| t(format!("/{c}"))).collect::<Vec<_>>();
        let found = |s: &str| RescanResult { fresh: list(s), ..Default::default() };
        // c plays, d and e are queued; the server lost a, c and d and has g.
        let mut p = list("abcdef");
        let u = apply_update(&mut p, &found("befg"), 2, 2, &Default::default()).unwrap();
        assert_eq!(p, list("bcefg"));
        assert_eq!((u.added, u.removed, u.current, u.queued), (1, 2, 1, 1));
        // The same songs in another order: nothing happens.
        let mut p = list("xyx");
        assert!(apply_update(&mut p, &found("yx"), 2, 0, &Default::default()).is_none());
        assert_eq!(p, list("xyx"));
        // A song the user removed does not come back, and a failed source takes nothing.
        assert!(apply_update(&mut p, &found("xyz"), 0, 0, &list("z").into_iter().collect()).is_none());
        let failed = RescanResult { errors: vec!["home: cannot reach http://h".into()], ..found("x") };
        assert!(apply_update(&mut p, &failed, 0, 0, &Default::default()).is_none());
        // What the other sources gave still joins.
        let u = apply_update(&mut p, &RescanResult { errors: vec!["home: no songs".into()], ..found("n") }, 0, 0, &Default::default()).unwrap();
        assert_eq!((u.added, u.removed, p), (1, 0, list("xyxn")));
    }

    #[test]
    fn rescan_does_not_bring_back_removed_tracks_or_drop_an_unreadable_source() {
        let a = tmp_lib("removed_a", &["a1.flac", "a2.flac"]);
        let gone = a.join("no-such-folder");
        let mut playlist = vec![t(a.join("a1.flac")), t("/elsewhere/x.flac")];
        let r = scan_sources(&[a.clone().into(), gone.into()], &playlist);
        assert_eq!(r.errors.len(), 1);
        // a2 was removed by the user: it must stay out.
        let removed: std::collections::HashSet<Track> =
            [t(fs::canonicalize(a.join("a2.flac")).unwrap())].into_iter().collect();
        let (added, dropped) = apply_rescan(&mut playlist, &r, None, &removed);
        let _ = fs::remove_dir_all(&a);
        // A source that failed to read says nothing about its tracks, so
        // nothing is dropped on its account (/elsewhere/x.flac stays).
        assert_eq!((added, dropped), (0, 0));
        assert_eq!(playlist, vec![t(a.join("a1.flac")), t("/elsewhere/x.flac")]);
    }

    #[test]
    fn parse_m3u_strips_utf8_bom_from_first_entry() {
        let dir = std::env::temp_dir().join(format!("keet_m3u_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let track = dir.join("song.mp3");
        fs::write(&track, b"").unwrap();
        let m3u = dir.join("list.m3u");
        // Windows editors commonly prepend a UTF-8 BOM.
        fs::write(&m3u, format!("\u{feff}{}\n", track.display())).unwrap();

        let parsed = parse_m3u(&m3u).expect("BOM-prefixed first entry should parse");
        assert_eq!(parsed, vec![track.clone()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_latin1_playlist_still_finds_its_tracks() {
        let dir = std::env::temp_dir().join(format!("keet_m3u_latin1_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let track = dir.join("café.mp3"); // UTF-8 on disk
        fs::write(&track, b"").unwrap();
        let m3u = dir.join("old.m3u");
        // "café.mp3" in Latin-1: é is the single byte 0xE9, not valid UTF-8.
        fs::write(&m3u, b"#EXTM3U\r\ncaf\xE9.mp3\r\n").unwrap();
        let parsed = parse_m3u(&m3u).expect("a Latin-1 playlist used to fail as a whole");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(parsed, vec![track]);
    }

    #[test]
    fn a_rescan_keeps_the_playing_copy_of_a_duplicated_file() {
        // The same file under two names (a symlink, two sources): dedup kept
        // the FIRST, dropping the entry actually playing.
        let first = t("/lib/link/song.flac");
        let playing = t("/lib/real/song.flac");
        let other = t("/lib/real/other.flac");
        let mut playlist = vec![first.clone(), other.clone(), playing.clone()];
        let canon: std::collections::HashMap<Track, Track> =
            [(first.clone(), playing.clone()), (playing.clone(), playing.clone()), (other.clone(), other.clone())].into();
        let r = RescanResult { fresh: vec![playing.clone(), other.clone()], canon, ..Default::default() };
        apply_rescan(&mut playlist, &r, Some(&playing), &Default::default());
        assert_eq!(playlist, [other, playing], "the playing entry stays, the other copy goes");
    }

    #[test]
    fn a_windows_ansi_playlist_keeps_its_quotes_and_dashes() {
        assert_eq!(windows_1252(0x92), '’');
        assert_eq!(windows_1252(0x96), '–');
        assert_eq!(windows_1252(0x80), '€');
        assert_eq!(windows_1252(0xE9), 'é');
        let dir = std::env::temp_dir().join(format!("keet_m3u_1252_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let track = dir.join("Don’t Stop – Live.mp3");
        fs::write(&track, b"").unwrap();
        let m3u = dir.join("ansi.m3u");
        fs::write(&m3u, b"Don\x92t Stop \x96 Live.mp3\r\n").unwrap();
        let parsed = parse_m3u(&m3u).expect("the entry was skipped: its quote and dash read as controls");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(parsed, vec![track]);
    }

    /// A folder on a drive that is not there now, linked into the library.
    #[test]
    fn a_folder_that_cannot_be_read_costs_no_songs() {
        let dir = scratch("unread");
        fs::write(dir.join("a.flac"), b"x").unwrap();
        let (link, away) = (dir.join("nas"), dir.join("away"));
        fs::create_dir_all(&away).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&away, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&away).output().unwrap().status.success());
        fs::write(away.join("b.flac"), b"x").unwrap();
        let sources = [crate::track::Source::Local(dir.clone())];
        let mut list = vec![t(dir.join("a.flac")), t(link.join("b.flac"))];
        let whole = scan_sources(&sources, &list).errors.is_empty();
        fs::remove_dir_all(&away).unwrap();
        let r = scan_sources(&sources, &list);
        let removed = apply_rescan(&mut list, &r, None, &Default::default()).1;
        let next = next_cycle(&sources, &list, &Default::default());
        let unrelated = scan_sources(&sources, &list[..1]).errors;
        fs::remove_dir_all(&dir).unwrap();
        assert!(whole && r.errors == [format!("cannot read {}", link.display())], "{:?}", r.errors);
        assert_eq!((removed, list.len(), next.len()), (0, 2, 2));
        assert!(unrelated.is_empty(), "a folder no song in the list is from (a drive's .Trashes, lost+found)");
    }

    #[test]
    fn the_next_repeat_cycle_keeps_the_songs_of_a_source_gone_offline() {
        let dir = scratch("cycle_offline");
        for f in ["a.flac", "new.flac"] {
            fs::write(dir.join(f), b"x").unwrap();
        }
        let current = vec![t(dir.join("a.flac")), t("/keet-gone-share/b.flac")];
        let next = next_cycle(&[dir.clone().into(), PathBuf::from("/keet-gone-share").into()], &current, &Default::default());
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(next, [t(dir.join("a.flac")), t("/keet-gone-share/b.flac"), t(dir.join("new.flac"))]);
    }

    #[test]
    fn write_atomic_replaces_whole_files_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("keet_atomic_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("offsets.json");
        fs::write(&f, b"a much longer old content").unwrap();
        write_atomic(&f, b"new").unwrap();
        let (text, n) = (fs::read(&f).unwrap(), fs::read_dir(&dir).unwrap().count());
        let _ = fs::remove_dir_all(&dir);
        assert_eq!((text.as_slice(), n), (&b"new"[..], 1));
    }

    #[test]
    fn saving_replaces_the_file_whole_and_leaves_no_temporary_behind() {
        let dir = std::env::temp_dir().join(format!("keet_m3u_save_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("mix.m3u");
        fs::write(&target, b"old contents that are longer than the new ones").unwrap();
        let saved = save_m3u(&[t("/music/a.flac")], target.to_str().unwrap()).unwrap().0;
        let text = fs::read_to_string(&saved).unwrap();
        let leftovers = fs::read_dir(&dir).unwrap().count();
        let _ = fs::remove_dir_all(&dir);
        // Absolute: on Windows "/music" has no drive yet.
        assert_eq!(text, format!("#EXTM3U\n{}\n", std::path::absolute("/music/a.flac").unwrap().display()));
        assert_eq!(leftovers, 1, "only the playlist itself");
    }

    /// A fresh folder for one test.
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("keet_pl_{name}_{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn two_dotted_names_are_two_files() {
        let d = scratch("dots");
        let save = |track: &str, name: &str| save_m3u(&[Track::Local(track.into())], d.join(name).to_str().unwrap()).unwrap().0;
        let (a, b) = (save("/m/one.flac", "Vol. 1"), save("/m/two.flac", "Vol. 2"));
        let first = fs::read_to_string(&a).unwrap();
        let _ = fs::remove_dir_all(&d);
        assert_eq!((a, b), (d.join("Vol. 1.m3u"), d.join("Vol. 2.m3u")));
        assert!(first.contains("one.flac"));
    }

    /// `keet .` holds relative tracks; the playlist is saved somewhere else.
    #[test]
    fn a_playlist_of_relative_tracks_loads_back() {
        let d = scratch("relative");
        let tracks = build_playlist(Path::new("tests/fixtures")).unwrap();
        let (saved, _) = save_m3u(&tracks, d.join("mix.m3u").to_str().unwrap()).unwrap();
        let back = parse_m3u(&saved).map(|l| l.len()).map_err(|e| e.to_string());
        let _ = fs::remove_dir_all(&d);
        assert_eq!(back, Ok(tracks.len()));
    }

    /// A server's song has no path to write: it is counted as left out, and a
    /// playlist of nothing else is refused, not written empty.
    #[test]
    fn a_saved_playlist_counts_what_it_wrote() {
        let d = scratch("counted");
        let song = Track::Remote(crate::track::RemoteTrack { server: crate::track::ServerId(0), id: "s1".into(), suffix: "flac".into() });
        let name = d.join("mix.m3u");
        let name = name.to_str().unwrap();
        let mixed = save_m3u(&[Track::Local("/m/one.flac".into()), song.clone()], name).unwrap().1;
        let _ = fs::remove_file(name);
        let only = save_m3u(&[song], name);
        let written = Path::new(name).exists();
        let _ = fs::remove_dir_all(&d);
        assert_eq!(mixed, 1);
        assert!(only.is_err() && !written, "{only:?}");
    }

    /// `config.json` holds server passwords: `chmod 600` and a link to a
    /// dotfiles folder both survive a save.
    #[cfg(unix)]
    #[test]
    fn a_rewritten_file_keeps_its_mode_and_its_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("mode");
        let (real, link) = (d.join("real.json"), d.join("config.json"));
        fs::write(&real, b"{}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"{1}").unwrap();
        let mode = fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        let (is_link, text) = (fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), fs::read_to_string(&real).unwrap());
        let _ = fs::remove_dir_all(&d);
        assert_eq!((format!("{mode:o}").as_str(), is_link, text.as_str()), ("600", true, "{1}"));
    }
}

#[cfg(test)]
mod server_source_tests {
    use super::*;
    use crate::fake_http::{FakeServer, Req, Resp};
    use crate::track::{ServerId, Source, Track};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn ok(inner: &str) -> Resp {
        Resp::ok(format!(r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1",{inner}}}}}"#))
    }

    fn song(id: &str) -> String {
        format!(r#"{{"id":"{id}","title":"T{id}","suffix":"flac"}}"#)
    }

    /// A fake server named home holding `library` (song ids) and one
    /// playlist, "Road trip", of `list`; `up` false answers every request
    /// with 503. Made server 0 of the catalogue.
    fn home(library: Arc<Mutex<Vec<String>>>, list: Vec<&'static str>, up: Arc<AtomicBool>) -> FakeServer {
        let fake = FakeServer::start(move |r: &Req| {
            if !up.load(Ordering::Relaxed) {
                return Resp::status(503);
            }
            match r.path.as_str() {
                "/rest/ping" => ok(r#""x":0"#),
                "/rest/search3" => {
                    let off: usize = r.query["songOffset"].parse().unwrap();
                    let count: usize = r.query["songCount"].parse().unwrap();
                    let lib = library.lock().unwrap();
                    let page: Vec<String> = lib.iter().skip(off).take(count).map(|s| song(s)).collect();
                    ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, page.join(",")))
                }
                "/rest/getPlaylists" => ok(r#""playlists":{"playlist":[{"id":"p9","name":"Road trip"}]}"#),
                "/rest/getPlaylist" => {
                    let entries: Vec<String> = list.iter().map(|s| song(s)).collect();
                    ok(&format!(r#""playlist":{{"id":"p9","entry":[{}]}}"#, entries.join(",")))
                }
                _ => Resp::status(404),
            }
        });
        let config = crate::config::ServerConfig { name: "home".into(), url: fake.url(), user: "u".into(), password: "p".into(), ..Default::default() };
        crate::catalog::set_servers(vec![crate::server::Client::new(&config)]);
        fake
    }

    fn ids(tracks: &[Track]) -> Vec<String> {
        tracks.iter().map(|t| match t {
            Track::Remote(r) => r.id.to_string(),
            Track::Local(p) => p.display().to_string(),
        }).collect()
    }

    fn library(n: usize) -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new((0..n).map(|i| format!("s{i}")).collect()))
    }

    #[test]
    fn a_server_source_lists_the_library() {
        let _guard = crate::catalog::test_lock();
        let _fake = home(library(1100), vec![], Arc::new(AtomicBool::new(true)));
        let tracks = load_source(&Source::Server(ServerId(0)), false).unwrap().tracks;
        assert_eq!(tracks.len(), 1100);
        assert_eq!(ids(&tracks)[..3], ["s0", "s1", "s2"]);
        let Track::Remote(r) = &tracks[1099] else { panic!("a server song") };
        assert_eq!(&*r.suffix, "flac");
        assert_eq!(crate::catalog::song(r).unwrap().title.as_deref(), Some("Ts1099"), "the catalogue holds it");
    }

    #[test]
    fn a_server_playlist_keeps_its_order_and_is_not_sorted() {
        let _guard = crate::catalog::test_lock();
        let _fake = home(library(3), vec!["s2", "s0", "s1"], Arc::new(AtomicBool::new(true)));
        let src = Source::ServerPlaylist(ServerId(0), "road TRIP".into());
        let tracks = load_source(&src, false).unwrap().tracks;
        assert_eq!(ids(&tracks), ["s2", "s0", "s1"]);
        assert!(!crate::ui::source_is_sortable(&[src]));
        let err = load_source(&Source::ServerPlaylist(ServerId(0), "Nope".into()), false).unwrap_err();
        assert_eq!(err, "home: no playlist named Nope");
    }

    #[test]
    fn a_whole_server_is_sorted_like_a_folder() {
        assert!(crate::ui::source_is_sortable(&[Source::Server(ServerId(0))]));
    }

    #[test]
    fn a_failed_server_is_said_in_plain_words() {
        let _guard = crate::catalog::test_lock();
        let _fake = home(library(3), vec![], Arc::new(AtomicBool::new(false)));
        let err = load_source(&Source::Server(ServerId(0)), false).unwrap_err();
        assert!(err.starts_with("home: cannot reach http://127.0.0.1:"), "{err}");
        let err = load_source(&Source::Server(ServerId(5)), false).unwrap_err();
        assert!(err.contains("not in config.json"), "{err}");
    }

    fn copies(name: &str) -> crate::saved_list::Lists {
        let d = std::env::temp_dir().join(format!("keet-copies-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        crate::saved_list::Lists::at(d, std::time::Duration::ZERO)
    }

    #[test]
    fn a_copy_opens_with_the_server_away() {
        let _guard = crate::catalog::test_lock();
        let up = Arc::new(AtomicBool::new(true));
        let lib = library(3);
        let _fake = home(Arc::clone(&lib), vec!["s2", "s0", "s2"], Arc::clone(&up));
        let copies = copies("away");
        let (all, list) = (Source::Server(ServerId(0)), Source::ServerPlaylist(ServerId(0), "Road trip".into()));
        let load = |s: &Source, use_copy| load_with(s, Some(&copies), use_copy);
        let (first, first_list) = (load(&all, true).unwrap(), load(&list, true).unwrap());
        assert!(!first.from_copy && !first_list.from_copy, "nothing was saved yet");
        // Emptied on the server (its disk not mounted), then gone altogether.
        lib.lock().unwrap().clear();
        assert_eq!(load(&all, false).unwrap_err(), "home: no songs");
        up.store(false, Ordering::Relaxed);
        crate::catalog::set_servers(vec![crate::catalog::client(ServerId(0)).unwrap()]); // forgets every song
        assert_eq!(load(&all, true).unwrap(), Loaded { tracks: first.tracks.clone(), from_copy: true });
        let Track::Remote(r) = &first.tracks[1] else { panic!("a server song") };
        assert_eq!(crate::catalog::song(r).unwrap().title.as_deref(), Some("Ts1"));
        assert_eq!(ids(&load(&list, true).unwrap().tracks), ["s2", "s0", "s2"]);
        assert!(load(&all, false).unwrap_err().starts_with("home: cannot reach"));
        assert!(load(&all, true).is_ok(), "a failed listing leaves the copy");
    }

    #[test]
    fn a_copy_is_renewed_by_a_listing() {
        let _guard = crate::catalog::test_lock();
        let lib = library(2);
        let _fake = home(Arc::clone(&lib), vec![], Arc::new(AtomicBool::new(true)));
        let copies = copies("renewed");
        let load = |use_copy| ids(&load_with(&Source::Server(ServerId(0)), Some(&copies), use_copy).unwrap().tracks);
        load(false);
        lib.lock().unwrap().push("s9".into());
        assert_eq!((load(true), load(false), load(true)), (vec!["s0".into(), "s1".into()], vec!["s0".into(), "s1".into(), "s9".into()], vec!["s0".into(), "s1".into(), "s9".into()]));
    }

    #[test]
    fn a_rescan_refetches_a_server_and_keeps_the_playing_track() {
        let _guard = crate::catalog::test_lock();
        let lib = library(3);
        let _fake = home(Arc::clone(&lib), vec![], Arc::new(AtomicBool::new(true)));
        let sources = [Source::Server(ServerId(0))];
        let mut playlist = load_source(&sources[0], false).unwrap().tracks;
        let playing = playlist[1].clone();
        *lib.lock().unwrap() = vec!["s0".into(), "s2".into(), "s3".into()]; // s1 gone, s3 new
        let r = scan_sources(&sources, &playlist);
        assert_eq!(r.errors, [""; 0]);
        apply_rescan(&mut playlist, &r, Some(&playing), &Default::default());
        assert_eq!(ids(&playlist), ["s0", "s1", "s2", "s3"], "the playing song stays, the new one joins");
        let removed_elsewhere = r.fresh.iter().find(|t| ids(&[(*t).clone()]) == ["s0"]).unwrap().clone();
        apply_rescan(&mut playlist, &r, None, &[removed_elsewhere].into_iter().collect());
        assert_eq!(ids(&playlist), ["s2", "s3"], "s1 no longer plays; a removed song is not re-added");
    }

    #[test]
    fn a_failed_server_drops_nothing_on_rescan() {
        let _guard = crate::catalog::test_lock();
        let up = Arc::new(AtomicBool::new(true));
        let _fake = home(library(3), vec![], Arc::clone(&up));
        let sources = [Source::Server(ServerId(0))];
        let mut playlist = load_source(&sources[0], false).unwrap().tracks;
        up.store(false, Ordering::Relaxed);
        let r = scan_sources(&sources, &playlist);
        assert!(r.errors[0].starts_with("home: cannot reach"), "{:?}", r.errors);
        apply_rescan(&mut playlist, &r, None, &Default::default());
        assert_eq!(ids(&playlist), ["s0", "s1", "s2"]);
    }

    /// Left where the shuffle put it, the tracks before it never played.
    #[test]
    fn a_resumed_track_leads_the_shuffled_list() {
        let order: Vec<Track> = (0..100).map(|i| Track::Local(format!("/{i}.mp3").into())).collect();
        let mut list = order.clone();
        assert_eq!(shuffle_from(&mut list, Some(40)), order, "the order to go back to");
        assert_eq!(list[0], order[40]);
        assert_ne!(list, order);
        let mut sorted = list.clone();
        sorted.sort();
        let mut all = order.clone();
        all.sort();
        assert_eq!(sorted, all, "every track once");
    }
}
