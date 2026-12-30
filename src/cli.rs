//! Command-line arguments, parsed by hand (no clap dependency).

use std::ffi::OsString;
use std::path::PathBuf;

use crate::state::RgMode;
use crate::theme::ThemeKind;

/// The version this binary was built from: `git describe --tags --always`
/// (`v2.0.0`, or `v2.0.0-3-gabc1234` past the tag), else Cargo.toml's (build.rs).
pub const VERSION: &str = env!("GIT_VERSION");

/// What the command line asked for.
#[derive(Debug, PartialEq)]
pub struct Options {
    /// `--help`: print usage and exit.
    pub help: bool,
    /// `--version`: print the version and exit.
    pub version: bool,
    /// `--whats-new`: print what changed in each version and exit.
    pub whats_new: bool,
    /// `--list-servers`: print the configured servers and their playlists, and exit.
    pub list_servers: bool,
    /// `--list-devices` (with `--verbose`): print the output devices and exit.
    pub list_devices: bool,
    pub verbose: bool,
    /// No files or folders given: resume the saved session (or ask for a
    /// source). Options still apply, and win over the session's settings.
    pub resume: bool,
    /// Files, folders and M3U playlists to play.
    pub sources: Vec<PathBuf>,
    pub shuffle: bool,
    pub repeat: bool,
    pub hq_resampler: bool,
    pub eq: Option<String>,
    pub fx: Option<String>,
    pub crossfade_secs: u32,
    pub rg_mode: Option<RgMode>,
    pub device: Option<String>,
    pub exclusive: bool,
    /// `--dop`: the device played on takes DoP, for this run only (never
    /// saved: a DAC swapped later must not inherit it).
    pub dop: bool,
    /// `--asio` (Windows): play the device through its ASIO driver in
    /// exclusive mode, for this run only (never saved, like `--dop`).
    pub asio: bool,
    pub cover: bool,
    pub theme: Option<ThemeKind>,
    /// Options whose value names nothing, each said on the screen.
    pub ignored: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            help: false,
            version: false,
            whats_new: false,
            list_devices: false,
            list_servers: false,
            verbose: false,
            resume: false,
            sources: Vec::new(),
            shuffle: false,
            repeat: false,
            hq_resampler: false,
            eq: None,
            fx: None,
            crossfade_secs: 0,
            rg_mode: None,
            device: None,
            exclusive: false,
            dop: false,
            asio: false,
            cover: true,
            theme: None,
            ignored: Vec::new(),
        }
    }
}

/// The longest crossfade: its tail is held in memory (an hour was 1.4 GB).
const MAX_CROSSFADE_SECS: u32 = 30;

/// Parse `args` (including the program name at index 0). Sequential: an
/// option's value is consumed with it and never read as a flag itself.
/// `--help`, `--version`, `--whats-new`, `--list-devices` and `--list-servers` win wherever they appear,
/// mistakes and all.
pub fn parse(args: &[OsString]) -> Result<Options, String> {
    let rest = args.get(1..).unwrap_or_default();
    let mut o = Options {
        help: rest.iter().any(|a| a == "--help" || a == "-h"),
        version: rest.iter().any(|a| a == "--version" || a == "-V"),
        whats_new: rest.iter().any(|a| a == "--whats-new"),
        list_devices: rest.iter().any(|a| a == "--list-devices"),
        list_servers: rest.iter().any(|a| a == "--list-servers"),
        verbose: rest.iter().any(|a| a == "--verbose"),
        ..Options::default()
    };
    if o.help || o.version || o.whats_new || o.list_devices || o.list_servers {
        return Ok(o);
    }

    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        // A name that is not valid UTF-8 (Unix) is a file's, never an option.
        let Some(text) = arg.to_str() else {
            o.sources.push(arg.into());
            continue;
        };
        let mut value = || it.next().map(|v| v.to_string_lossy().into_owned());
        match text {
            "--shuffle" | "-s" => o.shuffle = true,
            "--repeat" | "-r" => o.repeat = true,
            "--quality" | "-q" => o.hq_resampler = true,
            "--exclusive" => o.exclusive = true,
            "--dop" => o.dop = true,
            "--asio" => o.asio = true,
            "--no-cover" => o.cover = false,
            "--verbose" => {}
            "--eq" | "-e" => o.eq = value(),
            "--fx" => o.fx = value(),
            "--crossfade" | "-x" => {
                let v = value().unwrap_or_default();
                o.crossfade_secs = v.parse().ok().filter(|s| *s <= MAX_CROSSFADE_SECS)
                    .ok_or_else(|| format!("--crossfade takes a whole number of seconds from 0 to {MAX_CROSSFADE_SECS}, not {v:?}"))?;
            }
            "--rg-mode" => {
                if let Some(v) = value() {
                    o.rg_mode = RgMode::from_str(&v);
                    if o.rg_mode.is_none() {
                        o.ignored.push(format!("--rg-mode {v:?} (not track, album or off)"));
                    }
                }
            }
            "--device" => o.device = value(),
            "--theme" => {
                if let Some(v) = value() {
                    match ThemeKind::from_str(&v) {
                        Some(t) => o.theme = Some(t),
                        None => o.ignored.push(format!("--theme {v:?} (not classic, minimal or hifi)")),
                    }
                }
            }
            a if a.starts_with("--") || (a.starts_with('-') && a.len() == 2) => {
                return Err(format!("Unknown option: {a}"));
            }
            a => o.sources.push(PathBuf::from(a)),
        }
    }
    o.resume = o.sources.is_empty();
    Ok(o)
}

/// Every key, by view: the one list `--help` prints and the `?` screen shows,
/// so the two cannot drift apart (the help said `E` cycled EQ presets long
/// after it had come to open the EQ editor).
pub const KEYS: &[(&str, &[(&str, &str)])] = &[
    ("PLAYER", &[
        ("Space", "Pause / resume"),
        ("Up / Down", "Next / previous track"),
        ("Right / Left", "Seek forward / backward 10 s"),
        ("+ / -", "Volume up / down (5% steps, 0–150%)"),
        ("v / Shift+V", "Next / previous visualization"),
        ("b", "Visualization style (dots / bars)"),
        ("u", "VU meter: Dorrough / VU / K-14"),
        ("Shift+F", "Full-window visualization"),
        ("Shift+L", "More detail (VU history, legend)"),
        ("f", "Pre/post-fader metering"),
        ("e", "EQ editor"),
        ("x", "Next effects preset"),
        ("c", "Next crossfeed preset"),
        ("[ / ]", "Balance left / right (5% steps)"),
        ("l", "Playlist"),
        ("y", "Lyrics"),
        ("g", "Guitar tab"),
        ("?", "This list"),
        ("n", "What's new in each version"),
        ("z", "Shuffle on / off"),
        ("Shift+R", "Repeat (off → all → one)"),
        ("s", "Save the playlist as M3U"),
        ("r", "Rescan the folders for new files"),
        ("o", "Open a new source (type a path)"),
        ("p", "Pick a source (folder dialog)"),
        ("t", "Next theme"),
        ("i", "CPU / memory stats"),
        ("m", "Mouse on / off"),
        ("k", "Dock / float playlist, lyrics, tab"),
        ("Shift+K", "Close a docked panel"),
        ("Shift+W", "Save these settings as defaults"),
        ("q", "Quit (or Esc twice)"),
    ]),
    ("PLAYLIST  (l)", &[
        ("Up / Down", "Move the cursor"),
        ("Home / End", "Top / bottom (also g / G)"),
        ("PgUp / PgDn", "Page up / down (also Ctrl+U/D)"),
        ("Enter", "Play the selected track"),
        ("a", "Queue it (plays next)"),
        ("d / Delete", "Remove the selected track"),
        ("/", "Search"),
        ("Shift+S", "Sort by artist, album, track"),
        ("Tab", "Artist / album tree"),
        ("Esc / l", "Close / unfocus"),
    ]),
    ("LYRICS  (y)", &[
        ("w / s", "Scroll (stops following the song)"),
        ("Enter", "Follow the song again"),
        ("a / d", "Sync −/+ 0.5 s (kept per track)"),
        ("0", "Reset the sync offset"),
        ("Esc / y", "Close / unfocus"),
    ]),
    ("TAB  (g)", &[
        ("Up / Down", "Part (Left / Right still seek)"),
        ("Enter", "This bar starts now (first: bar 1)"),
        ("Backspace", "Undo the last mark"),
        (", / .", "Last mark a bar earlier / later"),
        ("a / d", "Nudge −/+ 0.05 s (kept per track)"),
        ("0", "Clear the marks"),
        ("n", "Fret numbers / note names"),
        ("r", "Loop: first bar, last bar, off"),
        ("Esc / g", "Close / unfocus"),
    ]),
    ("EQ EDITOR  (e)", &[
        ("Left / Right", "Select a band"),
        ("Up / Down", "Gain ±0.5 dB (Shift: ±0.1 dB)"),
        ("t / T", "Filter type"),
        (", / .", "Q broader / narrower"),
        ("< / >", "Frequency down / up"),
        ("[ / ]", "Previous / next preset"),
        ("0", "Reset the band"),
        ("a", "Preamp the headroom row suggests"),
        ("Esc / e", "Close"),
    ]),
];

/// `--dop` in the help: what it is, and how to find out whether a DAC
/// takes it (Keet cannot ask: no OS reports DoP support).
pub const DOP_HELP: &str = "      --dop              With --exclusive: this DAC takes DSD over DoP (this run only;
                         config.json dop_devices for good). Try it at a low volume:
                         a DAC that takes DoP shows DSD and plays music; one that does not plays a steady hiss";

/// `--asio` in the help (Windows only).
pub const ASIO_HELP: &str = "      --asio             With --exclusive: play this device through its ASIO driver (this run only;
                         config.json asio_devices names devices for good)";

/// The `--help` text.
pub fn print_help() {
    println!("\x1B[1mKeet\x1B[0m {VERSION} — Terminal audio player with real-time visualization and parametric EQ");
    println!();
    println!("\x1B[1mUSAGE\x1B[0m");
    println!("  keet <file|folder|playlist>... [options]");
    println!("  keet home: | home:<playlist>       A server from config.json, or one of its playlists");
    println!("  keet [options]                    Resume last session (options given win)");
    println!();
    println!("\x1B[1mOPTIONS\x1B[0m");
    println!("  -s, --shuffle          Randomize playlist order (re-shuffles on each repeat)");
    println!("  -r, --repeat           Loop playlist (rescans sources for new files each cycle)");
    println!("  -q, --quality          HQ resampler (higher CPU, inaudible difference)");
    println!("  -e, --eq <name|path>   Start with EQ preset by name or JSON file path");
    println!("      --fx <name|path>   Start with effects preset by name or JSON file path");
    println!("  -x, --crossfade <secs> Crossfade between tracks (0–30, 0 = off)");
    println!("      --rg-mode <mode>   ReplayGain: track (default), album, or off");
    println!("      --device <name>    Output device: its id (--list-devices), else its name");
    println!("                         (exact before part of it, any case)");
    println!("      --exclusive        Exclusive mode: bit-perfect, per-track sample rate, device lock");
    println!("                         (macOS: any device; Linux: a card's hw: device, see --list-devices)");
    println!("{DOP_HELP}");
    if cfg!(target_os = "windows") {
        println!("{ASIO_HELP}");
    }
    println!("      --no-cover         Disable album cover display (and the iTunes lookup)");
    println!("      --theme <name>     UI theme: classic (default), minimal, hifi");
    println!("      --list-devices     List available output devices and exit");
    println!("      --verbose          With --list-devices: every device, with its formats");
    println!("      --list-servers     List the servers in config.json and their playlists, and exit");
    println!("  -h, --help             Show this help");
    println!("  -V, --version          Show the version");
    println!("      --whats-new        Show what changed in each version");
    println!();
    println!("\x1B[1mFORMATS\x1B[0m  MP3, FLAC, WAV, OGG, AAC/M4A, ALAC, AIFF, DSF/DFF (DSD)");
    println!();
    for (title, keys) in KEYS {
        println!("\x1B[1m{title}\x1B[0m");
        for (key, what) in *keys {
            println!("  {key:<14} {what}");
        }
        println!();
    }
    println!("\x1B[1mCUSTOM PRESETS\x1B[0m");
    println!("  EQ:      ~/.config/keet/eq/*.json");
    println!("  Effects: ~/.config/keet/effects/*.json");
    println!("  Crossfeed: ~/.config/keet/crossfeed/*.json");
    println!();
    println!("\x1B[1mCONFIG\x1B[0m");
    println!("  ~/.config/keet/config.json — persistent defaults, e.g. {{\"theme\": \"minimal\"}}");
    println!("  {{\"classic_use_truecolor\": true, \"classic_colors\": {{\"highlight\": \"#7DD3B8\"}}}}");
    println!("               Classic in your own colours (also \"warning\", \"error\"); default ANSI");
    println!("  NO_COLOR=1   No colour (symbols, bold and reverse video carry every state)");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(line: &str) -> Result<Options, String> {
        let args: Vec<OsString> = std::iter::once("keet").chain(line.split_whitespace()).map(OsString::from).collect();
        parse(&args)
    }

    #[test]
    fn no_arguments_resumes_the_saved_session() {
        let o = opts("").unwrap();
        assert!(o.resume && o.sources.is_empty());
        assert_eq!(o.rg_mode, None);
        assert!(o.cover && !o.exclusive && !o.shuffle);
    }

    #[test]
    fn options_without_sources_resume_with_those_options() {
        let o = opts("--theme hifi --no-cover").unwrap();
        assert!(o.resume, "no sources: resume");
        assert_eq!(o.theme, Some(ThemeKind::HiFi));
        assert!(!o.cover);
        assert!(!opts("--exclusive a.mp3").unwrap().resume);
    }

    #[test]
    fn sources_and_flags_in_any_order() {
        let o = opts("~/A -s --exclusive ~/B list.m3u --repeat -q --no-cover").unwrap();
        assert_eq!(o.sources, ["~/A", "~/B", "list.m3u"].map(PathBuf::from));
        assert!(o.shuffle && o.repeat && o.hq_resampler && o.exclusive && !o.cover && !o.resume);
    }

    /// `keet /music/*.mp3` panicked on the first such name.
    #[cfg(unix)]
    #[test]
    fn a_file_name_that_is_not_utf8_is_a_source() {
        use std::os::unix::ffi::OsStringExt;
        let name = OsString::from_vec(b"caf\xe9.mp3".to_vec());
        let o = parse(&["keet".into(), name.clone(), "-s".into(), "--eq".into(), name.clone()]).unwrap();
        assert_eq!(o.sources, [PathBuf::from(name)]);
        assert!(o.shuffle && o.eq.is_some());
    }

    #[test]
    fn value_options_take_the_next_argument() {
        let o = opts("--eq Rock --fx Hall -x 5 --rg-mode ALBUM --device FiiO --theme hifi song.flac").unwrap();
        assert_eq!(o.eq.as_deref(), Some("Rock"));
        assert_eq!(o.fx.as_deref(), Some("Hall"));
        assert_eq!(o.crossfade_secs, 5);
        assert_eq!(o.rg_mode, Some(RgMode::Album));
        assert_eq!(o.device.as_deref(), Some("FiiO"));
        assert_eq!(o.theme, Some(ThemeKind::HiFi));
        assert_eq!(o.sources, [PathBuf::from("song.flac")]);
    }

    #[test]
    fn a_value_is_never_also_read_as_a_flag() {
        // Every flag used to be found by scanning the whole line, so this
        // named a device "--exclusive" AND turned exclusive mode on.
        let o = opts("--device --exclusive song.flac").unwrap();
        assert_eq!(o.device.as_deref(), Some("--exclusive"));
        assert!(!o.exclusive);
    }

    #[test]
    fn lenient_values_fall_back_to_defaults() {
        let o = opts("--rg-mode loud --theme neon a.mp3").unwrap();
        assert_eq!((o.rg_mode, o.theme), (None, None));
        // Both are said on the screen: a plain message there was wiped by the
        // first frame, and `loud` said nothing at all.
        assert_eq!(o.ignored, ["--rg-mode \"loud\" (not track, album or off)", "--theme \"neon\" (not classic, minimal or hifi)"]);
        let o = opts("--rg-mode off a.mp3").unwrap();
        assert_eq!((o.rg_mode, o.ignored.len()), (Some(RgMode::Off), 0));
    }

    #[test]
    fn mistakes_are_reported() {
        assert_eq!(opts("--shufle a.mp3").unwrap_err(), "Unknown option: --shufle");
        assert_eq!(opts("-z a.mp3").unwrap_err(), "Unknown option: -z");
        // A trailing option with its value missing is not a source.
        assert_eq!(opts("a.mp3 --eq").unwrap().eq, None);
    }

    #[test]
    fn help_and_device_listing_win_wherever_they_appear() {
        assert!(opts("a.mp3 -h").unwrap().help);
        assert!(opts("--bogus --help").unwrap().help, "help even beside a mistake");
        let o = opts("--list-devices --verbose").unwrap();
        assert!(o.list_devices && o.verbose);
        assert!(opts("--bogus --list-servers").unwrap().list_servers);
    }

    #[test]
    fn version_wins_wherever_it_appears() {
        assert!(opts("--version").unwrap().version);
        assert!(opts("a.mp3 -V").unwrap().version);
        assert!(opts("--bogus --version").unwrap().version, "version even beside a mistake");
        assert!(!opts("-v").is_ok_and(|o| o.version), "-v is not -V");
    }

    #[test]
    fn dop_is_a_flag_for_this_run_only() {
        assert!(opts("--exclusive --dop a.dsf").unwrap().dop);
        assert!(!opts("--exclusive a.dsf").unwrap().dop);
        let rs: crate::resume::ResumeState = serde_json::from_str("{}").unwrap();
        let saved = serde_json::to_string(&rs).unwrap();
        assert!(!saved.contains("dop"), "{saved}");
    }

    #[test]
    fn asio_is_a_flag_for_this_run_only() {
        assert!(opts("--exclusive --asio a.flac").unwrap().asio);
        assert!(!opts("--exclusive a.flac").unwrap().asio);
        let rs: crate::resume::ResumeState = serde_json::from_str("{}").unwrap();
        let saved = serde_json::to_string(&rs).unwrap();
        assert!(!saved.contains("asio"), "{saved}");
        assert!(ASIO_HELP.contains("--asio"));
    }

    #[test]
    fn dop_help_says_how_to_test_a_dac() {
        assert!(DOP_HELP.contains("--dop"));
        assert!(DOP_HELP.contains("a DAC that takes DoP shows DSD and plays music; one that does not plays a steady hiss"));
    }

    #[test]
    fn a_crossfade_is_a_whole_number_of_seconds_up_to_30() {
        let cross = |v: &[&str]| parse(&[&["keet", "-x"], v].concat().iter().map(OsString::from).collect::<Vec<_>>()).map(|o| o.crossfade_secs);
        assert_eq!((cross(&["0"]), cross(&["30"])), (Ok(0), Ok(30)));
        for bad in [["2.5"].as_slice(), &["3s"], &["31"], &["3600"], &["-1"], &[]] {
            assert!(cross(bad).is_err_and(|e| e.contains("--crossfade")), "{bad:?}");
        }
    }
}
