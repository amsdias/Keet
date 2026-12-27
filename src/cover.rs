//! Album cover resolution and rendering.
//!
//! Priority: embedded tag → sidecar file → cached remote → remote fetch.
//! Remote fetches are cached to the track's folder as
//! `{artist} - {album}.cover.jpg` so the mix of albums in a single folder
//! doesn't collide with standard `cover.jpg` sidecar conventions.
//!
//! Rendering picks between the Kitty graphics protocol (native pixel
//! resolution on Ghostty/Kitty/WezTerm) and half-block truecolor Unicode
//! (20×20 pixel fallback for everything else).

use std::path::{Path, PathBuf};
use std::fs::File;
use std::fmt::Write as _;
use std::io::Cursor;
use std::sync::OnceLock;

use ratatui::text::Line;

use image::ImageEncoder;

use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardVisualKey};
use symphonia::core::formats::probe::Hint;

/// Cell footprint of the banner cover slot (Classic). Each terminal column is
/// 1 pixel wide and each row covers 2 pixels tall (upper/lower half-block), so
/// a slot of C×R cells decodes to C×2R pixels — see `CoverSize`.
pub const COVER_COLS: u32 = 20;
pub const COVER_ROWS: u32 = 10;
/// Square target for Kitty-protocol transmissions. Chosen large enough for
/// good quality on high-DPI terminals but small enough to keep PNG/base64
/// transmission cost trivial.
const KITTY_SIZE: u32 = 320;
/// Kitty image ID we reserve. Re-transmitting with the same ID replaces.
const KITTY_IMAGE_ID: u32 = 1;
/// Separate Kitty image id for the viz (cover uses id 1; avoid clobbering it).
const VIZ_IMAGE_ID: u32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GraphicsProtocol {
    Kitty,
    Iterm2,
    Sixel,
    HalfBlock,
}

/// Running in Windows Terminal: `WT_SESSION`, which it sets in its own tabs,
/// or (Windows) a console window owned by `WindowsTerminal.exe`. A program
/// started outside it — the Start menu shortcut, a double-click — reaches it
/// through the default-terminal handoff, which sets no `WT_SESSION`
/// (microsoft/terminal#13392), and drew half-blocks. Cached.
pub fn in_windows_terminal() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os("WT_SESSION").is_some() || console_owned_by_windows_terminal())
}

#[cfg(windows)]
fn console_owned_by_windows_terminal() -> bool {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "user32")]
    extern "system" {
        fn GetAncestor(hwnd: *mut c_void, flags: u32) -> *mut c_void;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    }
    extern "system" {
        fn GetConsoleWindow() -> *mut c_void;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(process: *mut c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const GA_ROOTOWNER: u32 = 3;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    // Under ConPTY the console window is a hidden pseudo window that Windows
    // Terminal makes its own (owner) window — after the default-terminal
    // handoff, a moment AFTER Keet starts: checked once, every few launches
    // drew half-blocks. So a hidden window nobody owns yet is asked again for
    // up to `WAIT`. A visible one is the old console host's own (nothing to
    // wait for), and a terminal that names itself (TERM, TERM_PROGRAM: VS
    // Code, WezTerm, ssh) is not waited for either.
    const WAIT: std::time::Duration = std::time::Duration::from_millis(300);
    let named = std::env::var_os("TERM").is_some() || std::env::var_os("TERM_PROGRAM").is_some();
    let start = std::time::Instant::now();
    unsafe {
        let console = GetConsoleWindow();
        if console.is_null() { return false; }
        let owner = loop {
            let owner = GetAncestor(console, GA_ROOTOWNER);
            if !owner.is_null() && owner != console { break owner; }
            if named || IsWindowVisible(console) != 0 || start.elapsed() >= WAIT { return false; }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut pid = 0u32;
        if GetWindowThreadProcessId(owner, &mut pid) == 0 || pid == 0 { return false; }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() { return false; }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        ok && is_windows_terminal_exe(&std::ffi::OsString::from_wide(&buf[..len as usize]).to_string_lossy())
    }
}

#[cfg(not(windows))]
fn console_owned_by_windows_terminal() -> bool { false }

/// The image path is Windows Terminal's (release, Preview and Canary alike).
#[cfg_attr(not(windows), allow(dead_code))]
fn is_windows_terminal_exe(path: &str) -> bool {
    path.rsplit(['\\', '/']).next().is_some_and(|f| f.eq_ignore_ascii_case("WindowsTerminal.exe"))
}

/// Detect once per process. Cheap env var reads, cached for later.
pub fn detect_protocol() -> GraphicsProtocol {
    static CACHED: OnceLock<GraphicsProtocol> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let term_program = std::env::var("TERM_PROGRAM").ok();
        let term = std::env::var("TERM").ok();
        let lc_terminal = std::env::var("LC_TERMINAL").ok();
        if in_multiplexer(
            std::env::var_os("TMUX").is_some(),
            std::env::var_os("STY").is_some(),
            term.as_deref(),
        ) {
            return GraphicsProtocol::HalfBlock;
        }
        protocol_from_env(
            term_program.as_deref(),
            term.as_deref(),
            std::env::var("KITTY_WINDOW_ID").is_ok(),
            lc_terminal.as_deref(),
            in_windows_terminal(),
            cfg!(windows),
        )
    })
}

/// Running inside tmux or GNU screen. The outer terminal's hints
/// (KITTY_WINDOW_ID, LC_TERMINAL, WT_SESSION) are inherited into the session,
/// but the multiplexer does not pass image escapes through by default — Kitty,
/// iTerm2 or Sixel then drew blank covers. Half-block is plain text and
/// survives any multiplexer.
fn in_multiplexer(tmux: bool, sty: bool, term: Option<&str>) -> bool {
    tmux || sty || term.is_some_and(|t| t.starts_with("tmux") || t.starts_with("screen"))
}

/// Pure decision core of `detect_protocol`, parameterized for testability.
///
/// Kitty is NEVER returned on Windows, whatever the environment claims. ConPTY
/// drops the APC sequences the protocol rides on, and the Kitty hints all
/// survive into a Windows session: `TERM=xterm-kitty` and `KITTY_WINDOW_ID` are
/// forwarded by `ssh` into Windows OpenSSH, and Ghostty sets TERM_PROGRAM. The
/// rule is applied once, here, rather than per hint (only WezTerm was guarded).
fn protocol_from_env(
    term_program: Option<&str>,
    term: Option<&str>,
    has_kitty_window_id: bool,
    lc_terminal: Option<&str>,
    has_wt_session: bool,
    is_windows: bool,
) -> GraphicsProtocol {
    let p = protocol_from_env_hints(term_program, term, has_kitty_window_id, lc_terminal, has_wt_session, is_windows);
    if is_windows && p == GraphicsProtocol::Kitty {
        return if has_wt_session { GraphicsProtocol::Sixel } else { GraphicsProtocol::HalfBlock };
    }
    p
}

fn protocol_from_env_hints(
    term_program: Option<&str>,
    term: Option<&str>,
    has_kitty_window_id: bool,
    lc_terminal: Option<&str>,
    has_wt_session: bool,
    is_windows: bool,
) -> GraphicsProtocol {
    if let Some(tp) = term_program {
        let lower = tp.to_ascii_lowercase();
        // On Windows, locally spawned processes talk to the terminal through
        // ConPTY, which drops the APC sequences the Kitty protocol rides on —
        // WezTerm itself supports Kitty graphics but never sees the bytes.
        // Half-block is plain SGR and survives any ConPTY version.
        if lower == "wezterm" && is_windows {
            return GraphicsProtocol::HalfBlock;
        }
        // WezTerm speaks Kitty too, prefer it for image-id-based replacement.
        if lower == "ghostty" || lower == "wezterm" {
            return GraphicsProtocol::Kitty;
        }
        if lower == "iterm.app" {
            return GraphicsProtocol::Iterm2;
        }
    }
    if let Some(term) = term {
        if term.contains("kitty") {
            return GraphicsProtocol::Kitty;
        }
        if term == "foot" || term == "foot-extra" || term == "mlterm" {
            return GraphicsProtocol::Sixel;
        }
    }
    if has_kitty_window_id {
        return GraphicsProtocol::Kitty;
    }
    if let Some(lc) = lc_terminal {
        if lc.eq_ignore_ascii_case("iterm2") {
            return GraphicsProtocol::Iterm2;
        }
    }
    // Windows Terminal sets WT_SESSION; v1.22+ supports sixel natively.
    if has_wt_session {
        return GraphicsProtocol::Sixel;
    }
    GraphicsProtocol::HalfBlock
}

/// Cell footprint of a cover slot.
///
/// Half-block and Sixel bake the target size in at DECODE time (raw pixels /
/// pre-encoded escape data), while Kitty and iTerm2 carry a PNG and state the
/// footprint at placement time. Carrying one value from decode through render
/// is what stops those two ever disagreeing — a mismatch paints the image
/// outside its reserved rows and the frame below it gets overwritten.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CoverSize {
    pub cols: u32,
    pub rows: u32,
}

impl CoverSize {
    /// Classic's banner slot.
    pub const CLASSIC: Self = Self { cols: COVER_COLS, rows: COVER_ROWS };
    /// Minimal's slot, vertically aligned with the SIGNAL column (label row
    /// through `mem` = 8 rows).
    pub const MINIMAL: Self = Self { cols: 18, rows: 8 };

    /// The slot a theme reserves. Minimal keeps its cover beside the identity
    /// block; Classic and Hi-Fi use the banner slot.
    pub fn for_theme(kind: crate::theme::ThemeKind) -> Self {
        match kind {
            crate::theme::ThemeKind::Minimal => Self::MINIMAL,
            _ => Self::CLASSIC,
        }
    }

    /// Sixel is pixel-exact, so its target is derived from the cell box at
    /// `viz::sixel_cell()` — the configured size, Windows Terminal's virtual
    /// 10×20, else the SMALLEST plausible cell (8×16 px) — the same cell the
    /// analysis spectrogram uses. Sizing for 10×20 cells (the
    /// old choice) is the opposite of conservative: on any terminal with
    /// smaller cells (foot, a smaller Windows Terminal font) the cover spilled
    /// out of its slot, got overwritten by the text beside it, and could scroll
    /// the screen near the bottom. Underfilling a big-cell terminal is only
    /// cosmetic. Height is trimmed to whole 6-px sixel bands: a partial band
    /// still advances a full six pixels.
    fn sixel_px(&self) -> (u32, u32) {
        let (cw, ch) = crate::viz::sixel_cell();
        let h = (self.rows * ch as u32) / 6 * 6;
        (self.cols * cw as u32, h.max(6))
    }
}

/// Decoded cover, shape depending on the detected rendering protocol.
/// Every variant remembers the slot it was sized for.
pub enum CoverImage {
    /// Raw RGB pixels at exactly `size.cols` × `size.rows * 2`.
    HalfBlock { width: u32, height: u32, pixels: Vec<u8>, size: CoverSize },
    /// PNG bytes ready for Kitty-protocol transmission (base64-encoded at render time).
    Kitty { png: Vec<u8>, size: CoverSize },
    /// PNG bytes ready for iTerm2 inline image protocol (OSC 1337).
    Iterm2 { png: Vec<u8>, size: CoverSize },
    /// Pre-encoded Sixel escape data, ready to print verbatim.
    Sixel { data: String, size: CoverSize },
}

impl CoverImage {
    pub fn size(&self) -> CoverSize {
        match self {
            CoverImage::HalfBlock { size, .. }
            | CoverImage::Kitty { size, .. }
            | CoverImage::Iterm2 { size, .. }
            | CoverImage::Sixel { size, .. } => *size,
        }
    }
}

/// What a cover slot draws this frame.
pub enum CoverDraw {
    /// Cells: the half-block picture, or blanks when there is no artwork.
    Cells(Vec<Line<'static>>),
    /// An image placed over the slot's blank cells: its escape sequence, or
    /// None when the one already on screen is unchanged.
    Image(Option<String>),
}

/// The slot's content: `img` drawn at `size`, re-sent only when `repaint`
/// (an image that stays put is not sent again: re-transmitting a PNG or
/// Sixel blob 20×/s is the cost the analysis spectrogram's emit-on-change
/// rule exists to avoid).
///
/// No artwork draws blank cells and places no image. A Kitty image is an
/// overlay bound to an image id — painting the cells under it does not
/// remove it — so it is deleted here; a Sixel or iTerm2 image is cell
/// content, and the frame clears the screen when one goes away
/// (`tui::stale_image_cells`).
pub fn draw(img: Option<&CoverImage>, size: CoverSize, repaint: bool) -> CoverDraw {
    match img {
        Some(CoverImage::HalfBlock { width, height, pixels, .. }) => {
            CoverDraw::Cells(half_block_lines(*width, *height, pixels))
        }
        Some(_) if !repaint => CoverDraw::Image(None),
        Some(img) => CoverDraw::Image(Some(image_payload(img))),
        None => {
            if repaint && matches!(detect_protocol(), GraphicsProtocol::Kitty) {
                crate::term::out!("{}", kitty_clear_escape());
            }
            CoverDraw::Cells(vec![Line::default(); size.rows as usize])
        }
    }
}

/// Escape sequence that removes any placement of our reserved image ID.
/// Safe to emit even when no image is currently on screen.
pub fn kitty_clear_escape() -> String {
    format!("\x1B_Ga=d,d=i,i={},q=2\x1B\\", KITTY_IMAGE_ID)
}

/// Remove any placement of the viz image id (analysis spectrogram). Safe to emit
/// unconditionally, even when no such image is on screen.
pub fn viz_image_clear_escape() -> String {
    format!("\x1B_Ga=d,d=i,i={},q=2\x1B\\", VIZ_IMAGE_ID)
}

/// What the cover worker found: the picture for the terminal and, when asked
/// for, the file the OS's now-playing widget reads it from.
pub struct Resolved {
    pub image: CoverImage,
    pub art_url: Option<String>,
}

fn resolved(bytes: &[u8], size: CoverSize, os_art: bool) -> Option<Resolved> {
    let img = decode_image(bytes)?;
    let image = fit_to_slot(&img, size)?;
    Some(Resolved { image, art_url: if os_art { os_artwork(&img) } else { None } })
}

/// Longest side of the picture the OS gets. Small on purpose as well as being
/// plenty: souvlaki never releases the image on macOS, so each cover costs what it costs.
const OS_ART_PX: u32 = 600;

/// The cover as the JPEG the OS gets: one format every OS's widget reads, and
/// never the 3000-px scan a tag can hold.
fn encode_os_art(img: &image::DynamicImage) -> Option<Vec<u8>> {
    let small = if img.width().max(img.height()) > OS_ART_PX { img.thumbnail(OS_ART_PX, OS_ART_PX) } else { img.clone() };
    let mut jpeg = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85);
    small.to_rgb8().write_with_encoder(encoder).ok()?;
    Some(jpeg)
}

/// How long an old picture stays. By age, not "all but the latest": a file another
/// running Keet just named could go before its OS read it (an empty picture in a
/// release build; in a debug build souvlaki's nil image aborts the process).
const OS_ART_KEEP: std::time::Duration = std::time::Duration::from_secs(3600);

/// Keep `jpeg` in `dir`, named by its content: a Linux desktop caches a cover by
/// its URL, so another picture must have another name, and the same picture
/// (the next track of the album) is not written again.
fn write_os_art(dir: &Path, jpeg: &[u8]) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    jpeg.hash(&mut hash);
    let path = dir.join(format!("{:016x}.jpg", hash.finish()));
    if !path.exists() {
        std::fs::create_dir_all(dir).ok()?;
        crate::playlist::write_atomic(&path, jpeg).ok()?;
        for old in std::fs::read_dir(dir).ok()?.flatten() {
            let age = old.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a > OS_ART_KEEP) {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
    Some(path)
}

/// A path as the URL souvlaki wants: a real, percent-encoded file URL for Linux's
/// desktops and macOS's NSURL; on Windows souvlaki strips `file://` and hands the
/// rest to the OS as a plain path, so it must stay one.
fn file_url(path: &Path, windows: bool) -> String {
    if windows {
        return format!("file://{}", path.display());
    }
    let mut url = String::from("file://");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

/// The URL of this cover's file for the OS's widget.
fn os_artwork(img: &image::DynamicImage) -> Option<String> {
    os_art_url(&encode_os_art(img)?)
}

fn os_art_url(jpeg: &[u8]) -> Option<String> {
    let dir = crate::playlist::keet_config_dir()?.join("covers").join("now-playing");
    Some(file_url(&write_os_art(&dir, jpeg)?, cfg!(target_os = "windows")))
}

/// What to give the OS for a track with no cover. macOS and Linux clear theirs
/// when given none; souvlaki leaves Windows's thumbnail alone, and the last
/// album's would stay on a track it does not belong to, so it gets a blank.
pub fn no_art_url() -> Option<String> {
    if !cfg!(target_os = "windows") {
        return None;
    }
    os_art_url(&encode_os_art(&image::DynamicImage::new_rgb8(1, 1))?)
}

/// Try local sources only: embedded tag, sidecar file, on-disk cache (the
/// config-dir cache, then any legacy cache an older Keet wrote next to the
/// music). Returns None if no local cover exists (callers can then fall back
/// to `resolve_remote`, which is gated by track-change generation counters).
pub fn resolve_local(
    track_path: &Path,
    artist: Option<&str>,
    album: Option<&str>,
    size: CoverSize,
    os_art: bool,
) -> Option<Resolved> {
    // The first one that DECODES: a damaged picture, or one in a format not
    // read here (GIF, BMP), hid a good `cover.jpg` and the cache, and iTunes was
    // asked on every play.
    let shown = |bytes: Vec<u8>| resolved(&bytes, size, os_art);
    let caches = [
        cache_path_for(artist, album),
        legacy_cache_path_for(track_path, artist, album),
    ];
    embedded_pictures(track_path)
        .into_iter()
        .find_map(shown)
        .or_else(|| sidecars(track_path).chain(caches.into_iter().flatten()).filter_map(|p| read_cover_file(&p)).find_map(shown))
}

/// The largest cover file read from disk (a sidecar or the cache): room for a
/// 3000-px PNG scan, far short of trouble. A folder can hold anything called
/// `cover.png`; read whole, a multi-gigabyte one would go straight into
/// memory before the decoder's own limit sees it.
const COVER_MAX_FILE: u64 = 32 * 1024 * 1024;

/// A cover file's bytes, or None if it is missing or over `COVER_MAX_FILE`.
fn read_cover_file(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let f = std::fs::File::open(path).ok()?;
    if f.metadata().ok()?.len() > COVER_MAX_FILE {
        return None;
    }
    let mut bytes = Vec::new();
    // `take` as well: the file can grow between the size check and the read.
    f.take(COVER_MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= COVER_MAX_FILE).then_some(bytes)
}

/// Fetch the album's cover from iTunes and save it to the on-disk cover cache
/// (which `resolve_local` reads first next time).
pub fn resolve_remote(artist: &str, album: &str, size: CoverSize, os_art: bool) -> crate::lyrics::Lookup<Resolved> {
    use crate::lyrics::Lookup;
    let bytes = match fetch_itunes(artist, album) {
        Lookup::Found(b) => b,
        Lookup::NotFound => return Lookup::NotFound,
        Lookup::Failed | Lookup::Busy(_) => return Lookup::Failed,
    };
    if let Some(p) = cache_path_for(Some(artist), Some(album)) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = crate::playlist::write_atomic(&p, &bytes);
    }
    match resolved(&bytes, size, os_art) {
        Some(found) => Lookup::Found(found),
        None => Lookup::NotFound,
    }
}

/// Where server covers are kept for this session (`<config>/covers/session`):
/// emptied when Keet starts and when it quits, so nothing outlives a run (a
/// coverArt id says nothing of artist or album to keep it by).
pub fn session_covers_dir() -> Option<PathBuf> {
    Some(crate::playlist::keet_config_dir()?.join("covers").join("session"))
}

/// Empty the session's cover folder (startup, quit).
pub fn clear_session_covers(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// A server's cover `key` (server and coverArt id): this session's copy in
/// `dir`, else fetched from `url` and kept there.
pub fn resolve_server_cover(dir: &Path, key: &str, url: &str, size: CoverSize, os_art: bool) -> crate::lyrics::Lookup<Resolved> {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hash);
    let path = dir.join(format!("{:016x}", hash.finish()));
    if let Some(found) = read_cover_file(&path).and_then(|b| resolved(&b, size, os_art)) {
        return crate::lyrics::Lookup::Found(found);
    }
    match fetch_url(url) {
        crate::lyrics::Lookup::Found(bytes) => match resolved(&bytes, size, os_art) {
            Some(found) => {
                if std::fs::create_dir_all(dir).is_ok() {
                    let _ = crate::playlist::write_atomic(&path, &bytes);
                }
                crate::lyrics::Lookup::Found(found)
            }
            // An answer that is no picture (a Subsonic error body) is no cover.
            None => crate::lyrics::Lookup::NotFound,
        },
        crate::lyrics::Lookup::NotFound => crate::lyrics::Lookup::NotFound,
        _ => crate::lyrics::Lookup::Failed,
    }
}

/// A picture's bytes from `url` (8 MB at most).
fn fetch_url(url: &str) -> crate::lyrics::Lookup<Vec<u8>> {
    use crate::lyrics::Lookup;
    match crate::lyrics::http_agent().get(url).config().http_status_as_error(false).build().call() {
        Ok(r) if r.status() == 200 => match r.into_body().with_config().limit(8 * 1024 * 1024).read_to_vec() {
            Ok(b) => Lookup::Found(b),
            Err(_) => Lookup::Failed,
        },
        Ok(r) if r.status() == 404 => Lookup::NotFound,
        _ => Lookup::Failed,
    }
}

/// The pictures in the track's tags, best first: the ones marked as the front
/// cover, then the rest (an icon, the back, the artist) as they come.
fn embedded_pictures(track_path: &Path) -> Vec<Vec<u8>> {
    let Ok(file) = File::open(track_path) else { return Vec::new() };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = track_path.extension() {
        hint.with_extension(ext.to_str().unwrap_or(""));
    }
    let Ok(mut format) = crate::codecs::probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()) else {
        return Vec::new();
    };
    // Every block, newest first: the oldest one (symphonia's `current()`) is
    // a trailing ID3v1/APE on an MP3 tagged both ways, which carries no
    // picture — the ID3v2 APIC is in a newer block.
    let revisions = crate::metadata::revisions_newest_first(format.as_mut());
    let mut pictures: Vec<_> = revisions.iter().flat_map(|rev| &rev.media.visuals).collect();
    pictures.sort_by_key(|v| v.usage != Some(StandardVisualKey::FrontCover));
    pictures.into_iter().map(|v| v.data.to_vec()).collect()
}

/// The cover files that may lie beside a track, best first.
fn sidecars(track_path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    const NAMES: &[&str] = &[
        "cover.jpg", "cover.jpeg", "cover.png", "cover.webp",
        "folder.jpg", "folder.jpeg", "folder.png",
        "front.jpg", "front.jpeg", "front.png",
        "album.jpg", "album.jpeg", "album.png",
        "Cover.jpg", "Folder.jpg", "Front.jpg",
    ];
    track_path.parent().into_iter().flat_map(|parent| NAMES.iter().map(move |name| parent.join(name)))
}

/// Cache path for a remote-fetched cover: `<config>/covers/{artist} - {album}
/// .cover.jpg`. Lives in the keet config dir — writing next to the music
/// polluted the user's library folders.
fn cache_path_for(artist: Option<&str>, album: Option<&str>) -> Option<PathBuf> {
    let a = sanitize_fs(artist?);
    let al = sanitize_fs(album?);
    if a.is_empty() || al.is_empty() { return None; }
    let dir = crate::playlist::keet_config_dir()?.join("covers");
    let mut name = format!("{a} - {al}");
    // File systems take 255 bytes: a longer name was never saved, and the
    // cover fetched again at every play.
    if name.len() > 200 {
        let hash = crate::lyrics::name_hash(&name);
        name = format!("{} {hash:08x}", crate::lyrics::cut_bytes(&name, 190));
    }
    Some(dir.join(name + ".cover.jpg"))
}

/// Where older Keet versions cached covers: next to the track. Still read
/// (saves a refetch for existing users) but never written anymore.
fn legacy_cache_path_for(track_path: &Path, artist: Option<&str>, album: Option<&str>) -> Option<PathBuf> {
    let parent = track_path.parent()?;
    let a = sanitize_fs(artist?);
    let al = sanitize_fs(album?);
    if a.is_empty() || al.is_empty() { return None; }
    Some(parent.join(format!("{} - {}.cover.jpg", a, al)))
}

/// A tag made safe as a file name. Control characters too: Windows refuses
/// them, and a title with a tab was never cached (looked up every launch).
pub(crate) fn sanitize_fs(s: &str) -> String {
    let mut out: String = s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    // Windows trims trailing dots/spaces from filenames; mirror that here.
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    out.trim().to_string()
}

fn fetch_itunes(artist: &str, album: &str) -> crate::lyrics::Lookup<Vec<u8>> {
    use crate::lyrics::Lookup;
    let query = format!("{} {}", artist, album);
    let url = format!(
        "https://itunes.apple.com/search?term={}&media=music&entity=album&limit=10",
        urlencoded(&query),
    );

    // Shared process-wide agent (native TLS, split timeouts — never
    // `timeout_global`, see lyrics::http_agent).
    let agent = crate::lyrics::http_agent();

    let json: Option<serde_json::Value> = match agent.get(&url).call() {
        Ok(r) if r.status() == 200 => r
            .into_body()
            .read_to_string()
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok()),
        _ => return Lookup::Failed,
    };
    let Some(json) = json else { return Lookup::Failed };
    // No result: iTunes does not know the album.
    let Some(art_url) = itunes_artwork(&json, artist, album) else { return Lookup::NotFound };

    // Upgrade thumbnail URL to the largest standard size iTunes serves.
    let big_url = art_url.replacen("100x100", "600x600", 1);
    match agent.get(&big_url).call() {
        Ok(r) if r.status() == 200 => match r.into_body().with_config().limit(8 * 1024 * 1024).read_to_vec() {
            Ok(b) => Lookup::Found(b),
            Err(_) => Lookup::Failed,
        },
        _ => Lookup::Failed,
    }
}

/// The picture of the answer that is this album. iTunes answers something for
/// almost anything, and the first of it was kept for good: another album's
/// cover. The artists match when one name holds the other ("Beck & Friends").
fn itunes_artwork<'a>(json: &'a serde_json::Value, artist: &str, album: &str) -> Option<&'a str> {
    let (artist, album) = (name_key(artist), name_key(album_name(album)));
    json.get("results")?.as_array()?.iter().find_map(|r| {
        let field = |k: &str| r.get(k).and_then(|v| v.as_str());
        let by = name_key(field("artistName")?);
        let same = name_key(album_name(field("collectionName")?)) == album && (by.contains(&artist) || artist.contains(&by));
        same.then(|| field("artworkUrl100")).flatten()
    })
}

/// A name to compare: its letters and digits in lower case (a name with none,
/// "( )", as it is).
fn name_key(s: &str) -> String {
    let key: String = s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    if key.is_empty() { s.trim().to_string() } else { key }
}

/// An album's name without what says which edition it is: "(Remastered)",
/// "[Deluxe]", " - EP", " - Single".
fn album_name(s: &str) -> &str {
    let mut s = s.trim();
    loop {
        let open = if s.ends_with(')') { s.rfind('(') } else if s.ends_with(']') { s.rfind('[') } else { None };
        let cut = open.map(|i| s[..i].trim_end()).or_else(|| s.strip_suffix(" - EP")).or_else(|| s.strip_suffix(" - Single"));
        match cut {
            Some(short) if !short.is_empty() => s = short,
            _ => return s,
        }
    }
}

/// Percent-encode a URL query value (the one encoder: LRCLIB uses it too).
pub(crate) fn urlencoded(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                out.push('%');
                let _ = write!(out, "{:02X}", b);
            }
        }
    }
    out
}

/// Largest decode a cover may cost. A terminal cover is a few hundred pixels
/// across; image's default ceiling is 512 MiB, so a 10000x10000 embedded JPEG
/// (~400 MB as RGBA) decoded — once per cover worker. 4096x4096 RGBA fits.
const COVER_MAX_ALLOC: u64 = 64 * 1024 * 1024;

fn decode_image(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(COVER_MAX_ALLOC);
    reader.limits(limits);
    reader.decode().ok()
}

fn fit_to_slot(img: &image::DynamicImage, size: CoverSize) -> Option<CoverImage> {
    // `thumbnail_exact` uses nearest-neighbor and allocates only the output
    // buffer. `resize_exact(_, _, Lanczos3)` allocates two intermediate f32
    // RGBA planes sized `dst × src` and `src × dst` — together ~5–8 MB for a
    // 1000×1000 source going to 320×320. At terminal cover sizes the visual
    // difference is invisible, but the peak heap drops by an order of
    // magnitude.
    match detect_protocol() {
        GraphicsProtocol::Kitty => {
            // The PNG is slot-independent — the terminal scales it into the
            // c=/r= cell box at placement time.
            let resized = img.thumbnail_exact(KITTY_SIZE, KITTY_SIZE);
            let mut png: Vec<u8> = Vec::new();
            resized.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
            Some(CoverImage::Kitty { png, size })
        }
        GraphicsProtocol::Iterm2 => {
            let resized = img.thumbnail_exact(KITTY_SIZE, KITTY_SIZE);
            let mut png: Vec<u8> = Vec::new();
            resized.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
            Some(CoverImage::Iterm2 { png, size })
        }
        GraphicsProtocol::Sixel => {
            // Pixel-exact: encode to the slot's pixel box, or the image spills
            // past its reserved rows.
            let (px_w, px_h) = size.sixel_px();
            let resized = img.thumbnail_exact(px_w, px_h);
            let rgba = resized.to_rgba8();
            let opts = icy_sixel::EncodeOptions::default();
            let data = icy_sixel::sixel_encode(
                rgba.as_raw(),
                px_w as usize,
                px_h as usize,
                &opts,
            ).ok()?;
            Some(CoverImage::Sixel { data, size })
        }
        GraphicsProtocol::HalfBlock => {
            // Two pixel rows per cell row (upper/lower half-block).
            let (w, h) = (size.cols, size.rows * 2);
            let resized = img.thumbnail_exact(w, h);
            let rgb = resized.to_rgb8();
            Some(CoverImage::HalfBlock { width: w, height: h, pixels: rgb.into_raw(), size })
        }
    }
}

/// An RGB image as half-block cells: each cell's upper half the foreground
/// of `▀`, its lower half the background, two pixel rows per cell row. One
/// line per cell row, `width` cells wide.
pub fn half_block_lines(width: u32, height: u32, pixels: &[u8]) -> Vec<Line<'static>> {
    use ratatui::style::{Color, Style};
    let w = width as usize;
    let h = height as usize;
    let px = |x: usize, y: usize| {
        let i = (y * w + x) * 3;
        Color::Rgb(pixels[i], pixels[i + 1], pixels[i + 2])
    };
    let mut lines = Vec::with_capacity(h.div_ceil(2));
    let mut y = 0;
    while y < h {
        let mut line = crate::tui::LineBuf::new();
        for x in 0..w {
            let mut style = Style::new().fg(px(x, y));
            // An odd last row has no lower half: the terminal's background.
            if y + 1 < h {
                style = style.bg(px(x, y + 1));
            }
            line.style(style).push('▀');
        }
        lines.push(line.into_line());
        y += 2;
    }
    lines
}

/// A raw RGB image (`w`×`h` px) as an image over `cols`×`rows` cells in the
/// detected graphics protocol: the escape sequence to write with the cursor
/// at the block's top left, or None when the protocol draws no images
/// (half-block takes `half_block_lines` instead, Sixel
/// `sixel_encode_indexed`: a per-frame quantizer shimmers) or encoding failed.
pub fn viz_image_payload(rgb: &[u8], w: u32, h: u32, cols: u32, rows: u32) -> Option<String> {
    match detect_protocol() {
        // p=1 pins a single placement: re-transmitting each frame with the
        // same image id + placement id REPLACES it in place rather than
        // spawning a new placement every frame (which otherwise piles up and
        // slows the terminal).
        GraphicsProtocol::Kitty => {
            encode_png_rgb(rgb, w, h).map(|png| kitty_transmit_with(&png, VIZ_IMAGE_ID, Some(1), cols, rows))
        }
        GraphicsProtocol::Iterm2 => encode_png_rgb(rgb, w, h).map(|png| iterm2_payload(&png, cols, rows)),
        GraphicsProtocol::Sixel | GraphicsProtocol::HalfBlock => None,
    }
}

/// PNG-encode a raw RGB8 buffer directly — no intermediate `RgbImage` allocation
/// or per-frame copy of the borrowed pixels.
fn encode_png_rgb(rgb: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(rgb, w, h, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(png)
}

/// Encode an indexed-color image as a sixel blob with a caller-supplied FIXED
/// palette (same DCS framing icy_sixel emits, which Windows Terminal renders:
/// `\x1bP9;1;0q`, `#i;2;r;g;b` in percent, per-color RLE bands). Bypassing the
/// quantizer matters for animated content: re-quantizing a scrolling image
/// lands a slightly different palette every emission, so even unchanged
/// pixels get re-colored — visible shimmer. With a fixed palette, unchanged
/// content encodes to byte-identical output.
pub(crate) fn sixel_encode_indexed(indices: &[u8], palette: &[(u8, u8, u8)], w: usize, h: usize) -> String {
    let mut out = String::with_capacity(indices.len() / 4 + palette.len() * 16 + 32);
    out.push_str("\x1BP9;1;0q");
    for (i, &(r, g, b)) in palette.iter().enumerate() {
        let _ = write!(out, "#{};2;{};{};{}",
            i, r as u32 * 100 / 255, g as u32 * 100 / 255, b as u32 * 100 / 255);
    }
    let mut col_bits: Vec<u8> = vec![0; w];
    for y0 in (0..h).step_by(6) {
        let y_max = (y0 + 6).min(h);
        // Colors present in this band (rows y0..y_max are contiguous memory).
        let mut used = [false; 256];
        for &px in &indices[y0 * w..y_max * w] {
            used[px as usize] = true;
        }
        for (c, used_c) in used.iter().enumerate().take(palette.len()) {
            if !used_c { continue; }
            // Build this color's per-column sixel bits, then run-length encode.
            col_bits.iter_mut().for_each(|b| *b = 0);
            for (bit, y) in (y0..y_max).enumerate() {
                let row = &indices[y * w..(y + 1) * w];
                for (b, &px) in col_bits.iter_mut().zip(row) {
                    if px as usize == c {
                        *b |= 1 << bit;
                    }
                }
            }
            let _ = write!(out, "#{}", c);
            let mut x = 0;
            while x < w {
                let bits = col_bits[x];
                let mut run = 1;
                while x + run < w && col_bits[x + run] == bits {
                    run += 1;
                }
                let ch = (63 + bits) as char;
                if run > 3 {
                    let _ = write!(out, "!{}{}", run, ch);
                } else {
                    for _ in 0..run {
                        out.push(ch);
                    }
                }
                x += run;
            }
            out.push('$'); // back to band start for the next color overlay
        }
        out.push('-'); // next band
    }
    out.push_str("\x1B\\");
    out
}

/// A cover's escape sequence, written with the cursor at the slot's top
/// left (half-block is cells: see `draw`).
fn image_payload(img: &CoverImage) -> String {
    let size = img.size();
    match img {
        CoverImage::HalfBlock { .. } => String::new(),
        CoverImage::Kitty { png, .. } => kitty_transmit(png, size),
        CoverImage::Iterm2 { png, .. } => iterm2_payload(png, size.cols, size.rows),
        // Sixel draws from the cursor down and right.
        CoverImage::Sixel { data, .. } => data.clone(),
    }
}

/// An iTerm2 inline image (OSC 1337) fitted to a cols x rows cell block.
/// One encoder for the cover and the analysis spectrogram.
fn iterm2_payload(png: &[u8], cols: u32, rows: u32) -> String {
    let b64 = base64_encode(png);
    let mut out = String::with_capacity(b64.len() + 128);
    out.push_str("\x1B]1337;File=size=");
    let _ = write!(out, "{}", png.len());
    let _ = write!(out, ";width={};height={};inline=1;preserveAspectRatio=1:", cols, rows);
    out.push_str(&b64);
    out.push('\x07');
    out
}

fn kitty_transmit(png: &[u8], size: CoverSize) -> String {
    kitty_transmit_with(png, KITTY_IMAGE_ID, None, size.cols, size.rows)
}

/// The Kitty graphics transmit for a PNG, chunked at 4096 base64 bytes:
/// a=T transmit+display, f=100 PNG, i=<id> so a re-send replaces the image,
/// p=<placement> when given, c/r fit it to the cell block, C=1 don't move the
/// cursor, q=2 suppress the terminal's responses (which would arrive on
/// stdin). One encoder for the cover and the analysis spectrogram.
fn kitty_transmit_with(png: &[u8], id: u32, placement: Option<u32>, cols: u32, rows: u32) -> String {
    let b64 = base64_encode(png);
    let chunk_size = 4096;
    let total = b64.len();
    let mut out = String::with_capacity(total + 256);
    let mut pos = 0;
    let mut first = true;
    while pos < total {
        let end = (pos + chunk_size).min(total);
        let more = if end == total { 0 } else { 1 };
        out.push_str("\x1B_G");
        if first {
            let _ = write!(out, "a=T,f=100,i={id}");
            if let Some(p) = placement {
                let _ = write!(out, ",p={p}");
            }
            let _ = write!(out, ",c={cols},r={rows},C=1,q=2,m={more}");
            first = false;
        } else {
            let _ = write!(out, "m={more}");
        }
        out.push(';');
        out.push_str(&b64[pos..end]);
        out.push_str("\x1B\\");
        pos = end;
    }
    out
}

const B64: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let b0 = bytes[i];
        let b1 = bytes[i + 1];
        let b2 = bytes[i + 2];
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(B64[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        out.push(B64[(b2 & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let b0 = bytes[i];
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[((b0 & 0x03) << 4) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let b0 = bytes[i];
        let b1 = bytes[i + 1];
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(B64[((b1 & 0x0F) << 2) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    #[test]
    fn an_empty_slot_is_blank_and_exactly_the_reserved_height() {
        for size in [CoverSize::MINIMAL, CoverSize::CLASSIC] {
            for repaint in [false, true] {
                match draw(None, size, repaint) {
                    CoverDraw::Cells(lines) => {
                        assert_eq!(lines.len(), size.rows as usize);
                        assert!(lines.iter().all(|l| crate::tui::plain(l).trim().is_empty()));
                    }
                    CoverDraw::Image(_) => panic!("no artwork places no image"),
                }
            }
        }
    }

    #[test]
    fn half_block_covers_are_cells_two_pixel_rows_each() {
        let (w, h) = (3, 5);
        let pixels: Vec<u8> = (0..w * h * 3).map(|i| i as u8).collect();
        let lines = half_block_lines(w as u32, h as u32, &pixels);
        assert_eq!(lines.len(), 3, "an odd last row still takes a cell row");
        for l in &lines {
            assert_eq!(crate::tui::Cols::cols(l), w);
            assert!(crate::tui::plain(l).chars().all(|c| c == '▀'));
        }
        // The last row has no lower half: no background.
        assert!(lines[2].spans.iter().all(|s| s.style.bg.is_none()));
        assert!(lines[0].spans.iter().all(|s| s.style.bg.is_some()));
    }
}

#[cfg(test)]
mod cache_path_tests {
    use super::*;

    #[test]
    fn long_names_fit_the_file_system_and_stay_apart() {
        let name = |album: &str| cache_path_for(Some("Ludwig van Beethoven"), Some(album)).unwrap().file_name().unwrap().to_string_lossy().into_owned();
        let long = "Sämtliche Werke für Klavier ".repeat(12);
        // 255 bytes, with what `write_atomic` adds to the name of its temporary file.
        assert!(name(&long).len() <= 220, "{}", name(&long).len());
        assert_ne!(name(&format!("{long} I")), name(&format!("{long} II")));
        let short = "x".repeat(150);
        assert_eq!(name(&short), format!("Ludwig van Beethoven - {short}.cover.jpg"), "as earlier versions saved it");
    }

    #[test]
    fn cover_cache_lives_in_config_dir_not_music_folder() {
        // Remote-fetch caches used to be written next to the music as
        // `{artist} - {album}.cover.jpg`, polluting the user's library folders.
        let path = cache_path_for(Some("AC/DC"), Some("Back in Black."))
            .expect("cache path resolvable when HOME is set");
        let covers = crate::playlist::keet_config_dir()
            .expect("config dir resolvable in tests")
            .join("covers");
        assert!(
            path.starts_with(&covers),
            "cache must live under {covers:?}, got {path:?}"
        );
        // Filename sanitized: '/' replaced, trailing dot trimmed.
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "AC_DC - Back in Black.cover.jpg"
        );
        // Unusable without both tags.
        assert!(cache_path_for(None, Some("X")).is_none());
        assert!(cache_path_for(Some("X"), None).is_none());
    }

    #[test]
    fn legacy_cache_path_stays_next_to_the_track_for_reads() {
        let track = std::path::Path::new("/music/rock/song.flac");
        let path = legacy_cache_path_for(track, Some("A"), Some("B")).unwrap();
        assert_eq!(path, std::path::Path::new("/music/rock/A - B.cover.jpg"));
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn wezterm_on_unix_uses_kitty() {
        let p = protocol_from_env(Some("WezTerm"), None, false, None, false, false);
        assert_eq!(p, GraphicsProtocol::Kitty);
    }

    #[test]
    fn wezterm_on_windows_falls_back_to_half_block() {
        // ConPTY drops the APC sequences the Kitty protocol rides on, so a
        // locally spawned process must not pick Kitty under Windows-WezTerm.
        let p = protocol_from_env(Some("WezTerm"), None, false, None, false, true);
        assert_eq!(p, GraphicsProtocol::HalfBlock);
    }

    #[test]
    fn windows_terminal_uses_sixel() {
        let p = protocol_from_env(None, Some("xterm-256color"), false, None, true, true);
        assert_eq!(p, GraphicsProtocol::Sixel);
    }

    #[test]
    fn plain_terminal_uses_half_block() {
        let p = protocol_from_env(None, Some("xterm-256color"), false, None, false, false);
        assert_eq!(p, GraphicsProtocol::HalfBlock);
    }

    #[test]
    fn ghostty_uses_kitty_and_iterm_uses_osc1337() {
        let g = protocol_from_env(Some("ghostty"), None, false, None, false, false);
        assert_eq!(g, GraphicsProtocol::Kitty);
        let i = protocol_from_env(Some("iTerm.app"), None, false, None, false, false);
        assert_eq!(i, GraphicsProtocol::Iterm2);
    }
}

#[cfg(test)]
mod viz_sixel_tests {
    use super::*;

    #[test]
    fn an_oversized_cover_file_is_refused_not_read_whole() {
        let dir = std::env::temp_dir().join(format!("keet-cover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.jpg");
        std::fs::write(&small, b"jpeg bytes").unwrap();
        let big = dir.join("big.png");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(COVER_MAX_FILE + 1).unwrap(); // sparse: no real disk use
        let (s, b) = (read_cover_file(&small), read_cover_file(&big));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(s.as_deref(), Some(&b"jpeg bytes"[..]));
        assert_eq!(b, None);
    }

    #[test]
    fn sixel_indexed_emits_fixed_palette_and_rle() {
        // 8×6 image, all palette index 0 → one band, every column has all six
        // bits set (char 63+63='~'), run of 8 (>3) uses RLE: "!8~".
        let idx = vec![0u8; 48];
        let s = sixel_encode_indexed(&idx, &[(0, 0, 0), (255, 255, 255)], 8, 6);
        assert!(s.starts_with("\x1BP9;1;0q"), "proven-on-WT DCS header");
        assert!(s.contains("#0;2;0;0;0"), "palette entry 0 in percent scale");
        assert!(s.contains("#1;2;100;100;100"), "palette entry 1 in percent scale");
        assert!(s.contains("#0!8~"), "RLE band for color 0");
        assert!(s.ends_with("\x1B\\"), "string terminator");
    }

    #[test]
    fn sixel_indexed_partial_band_overlays_colors() {
        // 2×3 image: column 0 = color 0, column 1 = color 1. Three rows fill
        // only the low 3 sixel bits (char 63+7='F'); empty columns are '?'.
        let idx = vec![0, 1, 0, 1, 0, 1];
        let s = sixel_encode_indexed(&idx, &[(0, 0, 0), (255, 0, 0)], 2, 3);
        assert!(s.contains("#0F?"), "color 0 paints column 0 only");
        assert!(s.contains("#1?F"), "color 1 paints column 1 only");
        assert!(s.contains('$'), "carriage return between color overlays");
        assert!(s.contains('-'), "band terminator");
    }

    #[test]
    fn sixel_cover_never_outgrows_its_slot() {
        // The cover must fit the slot at the cell it is sized for, and end on
        // a whole sixel band so the cursor lands inside the slot.
        let (cw, ch) = crate::viz::sixel_cell();
        for size in [CoverSize::CLASSIC, CoverSize::MINIMAL] {
            let (w, h) = size.sixel_px();
            assert!(w as usize <= size.cols as usize * cw, "width {w} overflows {} cols", size.cols);
            assert!(h as usize <= size.rows as usize * ch, "height {h} overflows {} rows", size.rows);
            assert_eq!(h % 6, 0, "height {h} ends on a partial sixel band");
        }
    }

    #[test]
    fn a_huge_cover_is_refused_instead_of_decoded() {
        // 5000x5000 RGB = 75 MB decoded: past the cover budget.
        let mut png = Vec::new();
        let big = image::RgbImage::new(5000, 5000);
        image::DynamicImage::ImageRgb8(big)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert!(decode_image(&png).is_none());
        let mut small = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(600, 600))
            .write_to(&mut std::io::Cursor::new(&mut small), image::ImageFormat::Png)
            .unwrap();
        let img = decode_image(&small).unwrap();
        assert!(fit_to_slot(&img, CoverSize::for_theme(crate::theme::ThemeKind::Classic)).is_some());
    }

    #[test]
    fn the_os_gets_a_small_jpeg_whatever_the_cover_is() {
        let shape = |w, h| {
            let jpeg = encode_os_art(&image::DynamicImage::new_rgba8(w, h)).unwrap();
            assert_eq!(image::guess_format(&jpeg).unwrap(), image::ImageFormat::Jpeg);
            let back = image::load_from_memory(&jpeg).unwrap();
            (back.width(), back.height())
        };
        assert_eq!(shape(3000, 3000), (600, 600), "a scan comes down");
        assert_eq!(shape(2000, 1000), (600, 300), "keeping its shape");
        assert_eq!(shape(300, 300), (300, 300), "a small one is left its size");
    }

    #[test]
    fn the_os_art_file_is_named_by_its_content_and_old_ones_go() {
        let dir = std::env::temp_dir().join(format!("keet-os-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = write_os_art(&dir, b"one").unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        // The same picture: the same file, not written again.
        std::fs::write(&first, b"untouched").unwrap();
        assert_eq!(write_os_art(&dir, b"one").unwrap(), first);
        assert_eq!(std::fs::read(&first).unwrap(), b"untouched");
        // Another: another name (a Linux desktop caches by URL). The first
        // stays for now: another running Keet may have just named it.
        let second = write_os_art(&dir, b"two").unwrap();
        assert_ne!(second, first);
        assert!(first.exists());
        // Once it is old, the next new picture clears it.
        let long_ago = std::time::SystemTime::now() - OS_ART_KEEP - std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&first).unwrap().set_modified(long_ago).unwrap();
        let third = write_os_art(&dir, b"three").unwrap();
        assert!(!first.exists() && second.exists() && third.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_url_is_encoded_except_for_what_windows_takes_as_a_path() {
        let unix = std::path::Path::new("/Users/a b/Café/x.jpg");
        assert_eq!(file_url(unix, false), "file:///Users/a%20b/Caf%C3%A9/x.jpg");
        let win = std::path::Path::new(r"C:\Users\a b\x.jpg");
        assert_eq!(file_url(win, true), r"file://C:\Users\a b\x.jpg");
    }

    #[test]
    fn kitty_transmits_keep_their_exact_bytes() {
        // The cover and the spectrogram share one encoder; their escapes must
        // stay exactly what each sent before (the spectrogram pins placement 1).
        assert_eq!(
            kitty_transmit_with(b"abc", 2, Some(1), 10, 5),
            "\x1B_Ga=T,f=100,i=2,p=1,c=10,r=5,C=1,q=2,m=0;YWJj\x1B\\"
        );
        assert_eq!(
            kitty_transmit_with(b"abc", 1, None, 20, 10),
            "\x1B_Ga=T,f=100,i=1,c=20,r=10,C=1,q=2,m=0;YWJj\x1B\\"
        );
        // Chunked: the first chunk carries the keys, the rest only m=.
        let big = kitty_transmit_with(&[0u8; 4000], 1, None, 1, 1);
        assert!(big.contains("m=1;") && big.ends_with("\x1B\\") && big.matches("\x1B_Gm=").count() == 1);
    }

    #[test]
    fn multiplexers_get_half_block() {
        assert!(in_multiplexer(true, false, Some("xterm-256color")));
        assert!(in_multiplexer(false, true, None));
        assert!(in_multiplexer(false, false, Some("tmux-256color")));
        assert!(in_multiplexer(false, false, Some("screen-256color")));
        assert!(!in_multiplexer(false, false, Some("xterm-kitty")));
        assert!(!in_multiplexer(false, false, None));
    }

    #[test]
    fn kitty_is_never_chosen_on_windows_whatever_the_env_says() {
        // ssh from kitty into Windows OpenSSH forwards TERM; KITTY_WINDOW_ID
        // and TERM_PROGRAM=ghostty can leak the same way. ConPTY eats the APCs.
        let kitty_term = protocol_from_env(None, Some("xterm-kitty"), false, None, false, true);
        assert_eq!(kitty_term, GraphicsProtocol::HalfBlock);
        let window_id = protocol_from_env(None, None, true, None, false, true);
        assert_eq!(window_id, GraphicsProtocol::HalfBlock);
        let ghostty = protocol_from_env(Some("ghostty"), None, false, None, false, true);
        assert_eq!(ghostty, GraphicsProtocol::HalfBlock);
        // Inside Windows Terminal the fallback is its native sixel.
        let in_wt = protocol_from_env(None, Some("xterm-kitty"), false, None, true, true);
        assert_eq!(in_wt, GraphicsProtocol::Sixel);
        // Off Windows the same hints still mean Kitty.
        assert_eq!(protocol_from_env(None, Some("xterm-kitty"), false, None, false, false), GraphicsProtocol::Kitty);
    }


    #[test]
    fn windows_terminal_is_known_by_its_image_name() {
        assert!(is_windows_terminal_exe(r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.22.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe"));
        assert!(is_windows_terminal_exe(r"C:\x\windowsterminal.EXE"));
        assert!(!is_windows_terminal_exe(r"C:\Windows\System32\conhost.exe"));
        assert!(!is_windows_terminal_exe(r"C:\x\NotWindowsTerminal.exe"));
        assert!(!is_windows_terminal_exe(""));
    }
}

#[cfg(test)]
mod server_cover_tests {
    use super::*;
    use crate::fake_http::{FakeServer, Req, Resp};

    #[test]
    fn a_remote_cover_comes_from_get_cover_art() {
        let img = image::RgbImage::from_pixel(32, 32, image::Rgb([200, 40, 40]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png).write_image(img.as_raw(), 32, 32, image::ExtendedColorType::Rgb8).unwrap();
        let fake = FakeServer::start(move |r: &Req| match (r.path.as_str(), r.query.get("id").map(String::as_str)) {
            ("/rest/getCoverArt", Some("al-1")) => Resp::ok(png.clone()),
            _ => Resp::status(404),
        });
        let url = |id| format!("{}/rest/getCoverArt?id={id}&size=600", fake.url());
        let dir = std::env::temp_dir().join(format!("keet_server_cover_{}", std::process::id()));
        let get = |id| resolve_server_cover(&dir, id, &url(id), CoverSize::CLASSIC, false);
        assert!(matches!(get("al-1"), crate::lyrics::Lookup::Found(_)));
        assert!(matches!(get("none"), crate::lyrics::Lookup::NotFound));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_server_cover_is_kept_for_the_session_only() {
        let img = image::RgbImage::from_pixel(32, 32, image::Rgb([40, 200, 40]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png).write_image(img.as_raw(), 32, 32, image::ExtendedColorType::Rgb8).unwrap();
        let served = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let on = std::sync::Arc::clone(&served);
        let fake = FakeServer::start(move |_: &Req| if on.load(std::sync::atomic::Ordering::SeqCst) { Resp::ok(png.clone()) } else { Resp::status(404) });
        let dir = std::env::temp_dir().join(format!("keet_session_covers_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("{}/rest/getCoverArt?id=al-1&size=600", fake.url());
        let found = |s| matches!(resolve_server_cover(&dir, "0/al-1", &url, s, false), crate::lyrics::Lookup::Found(_));
        assert!(found(CoverSize::CLASSIC));
        // The server says no more; the session's copy still answers, at
        // another theme's size too.
        served.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(found(CoverSize::MINIMAL));
        // Startup and quit empty it.
        clear_session_covers(&dir);
        assert!(!found(CoverSize::CLASSIC));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fixture MP3 behind an ID3v2.3 tag holding `pictures`
    /// (APIC type, bytes).
    fn mp3_with_pictures(path: &Path, pictures: &[(u8, &[u8])]) {
        let mut frames = Vec::new();
        for (kind, data) in pictures {
            let body = [b"\0image/png\0".as_slice(), &[*kind, 0], data].concat();
            frames.extend(b"APIC");
            frames.extend((body.len() as u32).to_be_bytes());
            frames.extend([0, 0]);
            frames.extend(body);
        }
        let n = frames.len() as u32;
        let mut file = b"ID3\x03\0\0".to_vec();
        file.extend([(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]);
        file.extend(frames);
        file.extend(std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sine_lr.mp3")).unwrap());
        std::fs::write(path, file).unwrap();
    }

    fn png(rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb(rgb));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png).write_image(img.as_raw(), 4, 4, image::ExtendedColorType::Rgb8).unwrap();
        png
    }

    #[test]
    fn the_front_cover_comes_before_the_other_pictures() {
        let f = std::env::temp_dir().join(format!("keet_front_{}.mp3", std::process::id()));
        let (back, front) = (png([200, 0, 0]), png([0, 0, 200]));
        mp3_with_pictures(&f, &[(4, &back), (3, &front)]);
        let got = embedded_pictures(&f);
        let _ = std::fs::remove_file(&f);
        assert_eq!(got, [front, back]);
    }

    /// A picture no decoder here reads (a GIF, a damaged one) gives way to
    /// the next source instead of hiding it.
    #[test]
    fn an_unreadable_embedded_picture_does_not_hide_the_sidecar() {
        let d = std::env::temp_dir().join(format!("keet_badpic_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.mp3");
        mp3_with_pictures(&f, &[(3, b"GIF89a not a picture")]);
        let none = resolve_local(&f, None, None, CoverSize::CLASSIC, false).is_some();
        std::fs::write(d.join("cover.jpg"), b"not one either").unwrap();
        std::fs::write(d.join("folder.png"), png([0, 200, 0])).unwrap();
        let found = resolve_local(&f, None, None, CoverSize::CLASSIC, false).is_some();
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!((none, found), (false, true));
    }

    /// iTunes answers something for almost anything: only the album asked for
    /// is taken, whatever edition it is listed as.
    #[test]
    fn only_the_album_asked_for_is_taken_from_itunes() {
        let answer = serde_json::json!({"results": [
            {"artistName": "Queen", "collectionName": "Greatest Hits II", "artworkUrl100": "2"},
            {"artistName": "ABBA", "collectionName": "Greatest Hits", "artworkUrl100": "abba"},
            {"artistName": "Queen", "collectionName": "Greatest Hits (Remastered) [Deluxe]", "artworkUrl100": "1"},
            {"artistName": "Sigur Rós", "collectionName": "( )", "artworkUrl100": "sr"},
            {"artistName": "Beck & Friends", "collectionName": "Sea Change - EP", "artworkUrl100": "beck"},
        ]});
        let art = |artist, album| itunes_artwork(&answer, artist, album);
        assert_eq!(art("queen", "Greatest Hits"), Some("1"));
        assert_eq!(art("Queen", "Greatest Hits II (2011 Remaster)"), Some("2"));
        assert_eq!(art("Queen", "Jazz"), None);
        assert_eq!(art("Sigur Rós", "( )"), Some("sr"));
        assert_eq!(art("Beck", "Sea Change"), Some("beck"));
        assert_eq!(art("Blur", "Sea Change"), None);
    }
}
