// Keet - Low-CPU audio player with producer/consumer architecture
// - Lock-free ring buffer (no mutex in audio callback)
// - SincFixedIn resampler (high quality)
// - Batched atomic updates with Relaxed ordering
// - Separate decode thread
//
// Usage: cargo run --release -- <file-or-folder> [--shuffle] [--repeat] [--quality]
// Controls: Space=Pause, ↑↓=Tracks, ←→=Seek ±10s, V=Viz, +/-=Vol, Q=Quit

mod ansi;
mod asio_logic;
#[cfg(target_os = "linux")]
mod alsa_dsd_out;
mod channels;
mod cli;
mod codecs;
mod state;
mod theme;
mod player;
mod config;
mod library;
mod eq_ui;
mod viz;
mod wide_dsp;
mod viz_cymatics;
mod viz_galaxy;
mod viz_polar;
mod audio;
mod decode;
mod dsd;
mod playlist;
mod ui;
mod ui_hifi;
mod ui_minimal;
mod ui_classic;
mod eq;
mod effects;
mod media_keys;
mod resume;
#[cfg(target_os = "linux")]
mod reserve;
mod crossfeed;
mod metadata;
mod lyrics;
mod cover;
mod gapless;
mod gp;
mod tab;
mod tab_sync;
mod fade;
mod signal;
mod term;
mod trace;
mod tui;
mod text_input;
mod input;
mod hints;
mod playlist_panel;
mod lyrics_panel;
mod tab_panel;
mod welcome;
mod whats_new;
mod track;
mod jellyfin;
mod saved_list;
mod server;
mod subsonic;
mod remote_reader;
mod catalog;
#[cfg(test)]
mod fake_http;
#[cfg(target_os = "windows")]
mod wasapi_out;
#[cfg(target_os = "windows")]
mod asio_sys;
#[cfg(target_os = "windows")]
mod asio_out;
mod wasapi_logic;

use std::env;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::StreamConfig;
use crossterm::terminal;
use rtrb::RingBuffer;

use state::{PlayerState, UiState, RgMode};
use audio::{build_stream, set_output_sample_rate, fix_bluetooth_sample_rate};
use playlist::build_playlist;
use ui::arm_auto_sort;
use resume::{ResumeState, save_state, load_state};

/// Exclusive mode on a device whose driver offers a single rate (Focusrite and
/// NVIDIA HDMI under WASAPI lock their clock to the control panel's setting):
/// say so, or every other rate is resampled with no hint why.
fn locked_rate_note(state: &PlayerState, device: &cpal::Device) -> Option<String> {
    let rate = state.exclusive_caps.lock().ok()?.as_ref()?.locked_rate()?;
    let name = device
        .description()
        .map(|d| d.name().trim().to_string())
        .unwrap_or_else(|_| "the device".into());
    let khz = format!("{:.1}", rate as f64 / 1000.0);
    let khz = khz.trim_end_matches(".0");
    Some(format!(
        "{name}: rate locked at {khz} kHz by its driver — other rates are resampled (set it in the device's control panel)"
    ))
}

/// Exclusive mode: put the DAC at its most precise physical format for `rate`
/// (setting only the rate would leave a DAC at 16-bit in Audio MIDI Setup
/// truncating 24-bit files) and record the result for display. Must run
/// with no stream open, like the rate change it follows.
fn apply_exclusive_bit_depth(state: &PlayerState, device: &cpal::Device, rate: u32) {
    if state.exclusive.load(Ordering::Relaxed) {
        let bits = audio::set_max_bit_depth(device, rate).unwrap_or(0);
        state.output_bits.store(bits, Ordering::Relaxed);
    }
}

/// The output device chosen by `--device` (an exact id, then an exact name,
/// then a substring — see audio::find_device_by_name), or the default. A name
/// that matches nothing falls back to the default with a warning, returned
/// for the status line (printed to stderr, the UI's first frame would wipe
/// it before anyone could read it). Called once at startup.
fn select_device(
    host: &cpal::Host,
    wanted: Option<&str>,
) -> Result<(cpal::Device, Option<String>), Box<dyn std::error::Error>> {
    let mut warning = None;
    if let Some(name) = wanted {
        if let Some(d) = audio::find_device_by_name(host, name, None) {
            return Ok((d, None));
        }
        warning = Some(format!("device \"{name}\" not found — playing on the default output"));
    }
    Ok((host.default_output_device().ok_or("No output device")?, warning))
}

/// The output's rate before Keet opens it. Reading the rate of an ALSA device
/// that names a `card` opens the card, so one held by another program fails
/// here already: that is no reason to end Keet. `open_startup_output` meets
/// the same refusal and plays on the default output. The rate assumed until
/// then is the fixed one cpal gives such a device.
fn startup_rate<E>(bluetooth: Option<u32>, default: Result<u32, E>, card: bool) -> Result<u32, E> {
    let default = match default {
        Err(_) if card => 48_000,
        other => other?,
    };
    Ok(bluetooth.unwrap_or(default))
}

/// How long the sound server may take to have its output back once Keet has
/// given it the card (0.13 s measured on PipeWire).
const CARD_BACK_WAIT: Duration = Duration::from_secs(3);

/// `open`, tried again while it fails, for `wait` at most: the last failure
/// then. Tried once with no wait.
fn retry_for<T, E: std::fmt::Display>(wait: Duration, mut open: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let start = std::time::Instant::now();
    loop {
        match open() {
            Err(e) if start.elapsed() < wait => {
                trace::trace!("startup: the default output did not open ({e}), trying again");
                thread::sleep(Duration::from_millis(100));
            }
            done => return done,
        }
    }
}

/// What startup says when the output asked for was refused and it plays on
/// `now` instead. What happens comes first and the reason last: the line is
/// cut to the window.
fn refused_note(exclusive: bool, asked: &str, now: &str, busy: bool, reason: &str) -> String {
    match (exclusive, busy) {
        (true, true) => format!("exclusive mode failed (device busy): shared mode on {now}"),
        (true, false) => format!("exclusive mode failed: shared mode on {now} ({reason})"),
        (false, true) => format!("{asked} is busy: playing on {now}"),
        (false, false) => format!("{asked} did not open: playing on {now} ({reason})"),
    }
}

/// The output as startup opened it.
struct StartupOutput {
    device: cpal::Device,
    /// A notice to show once the UI is up (exclusive mode off, a locked rate).
    note: Option<String>,
    out_channels: u16,
    stream_rate: u32,
    buffer_size: cpal::BufferSize,
    prod: rtrb::Producer<f32>,
    viz_cons: rtrb::Consumer<f32>,
    stream: audio::Output,
    /// The device asked for could not be opened (exclusive mode refused, or
    /// its card held by another program): `device` plays in shared mode. The
    /// session keeps what was asked for, for the next launch.
    refused: bool,
}

/// Open the output for the first track: resolve the exclusive-mode device,
/// read its rates, set its rate and bit depth (exclusive mode only), open and
/// start the stream, then take hog mode. Everything changed on the device is
/// recorded in `restore` first. `selected`: the device before exclusive mode
/// made a raw one of it, which shared mode goes back to when that is refused.
#[allow(clippy::too_many_arguments)]
fn open_startup_output(
    host: &cpal::Host,
    mut device: cpal::Device,
    selected: &cpal::Device,
    mut exclusive: bool,
    first_track: &crate::track::Track,
    current_output_rate: u32,
    state: &Arc<PlayerState>,
    restore: &mut audio::DeviceRestore,
    probe: bool,
) -> Result<StartupOutput, Box<dyn std::error::Error>> {
    // Exclusive mode binds to ONE device: the stream, hog mode and every rate
    // switch must all be the same hardware. macOS pins the device (hogging the
    // default makes macOS move the default away); Linux resolves the card's raw
    // hw: device. If that is impossible — a sound-server route on Linux, an
    // unsupported platform — say why and continue in normal mode, with state
    // agreeing (everything downstream reads state.exclusive).
    let mut startup_note: Option<String> = None;
    if exclusive {
        match audio::prepare_exclusive_device(host, &device) {
            Ok(d) => device = d,
            Err(e) => {
                // On the status line (set just before playback starts), not
                // stderr: the first frame wipes stderr.
                startup_note = Some(format!("exclusive mode off: {e}"));
                exclusive = false;
                state.exclusive.store(false, Ordering::Relaxed);
            }
        }
    }

    // Exclusive mode changes the DAC's rate and bit depth; remember how it was
    // so quitting can put it back (before the first change, below).
    if exclusive {
        restore.capture(&device);
    }
    // Only exclusive mode may change the device. Normal mode plays at whatever
    // rate the device is set to and resamples every track the same way:
    // switching the DAC's system-wide rate to the first track's would spare
    // one track, resample every other app on the DAC, and never be undone.
    // Exclusive mode's rate capabilities are read first — before the startup
    // rate is chosen (it goes through the same rule as every later switch)
    // and BEFORE any stream opens: a Linux raw hw: device admits a single
    // client, and listing its rates opens it — probed while our own stream had
    // it, the query failed with EBUSY and read as "only 48 kHz", so no track
    // ever switched rate.
    // `probe` is false on the retry after a refused DoP/native open: probing
    // again would bring back the DSD caps just cleared, and the open would be
    // refused again, for ever (an ASIO driver reloaded each time).
    if exclusive && probe {
        let asio_note = audio::probe_exclusive(&device, state);
        if startup_note.is_none() {
            startup_note = asio_note.or_else(|| locked_rate_note(state, &device));
        }
    }
    // The first track's rate and mode, now that the device's rates are
    // known (DoP needs its rate among them).
    audio::note_device_layout(state, &device, device.default_output_config().map_or(2, |c| c.channels()));
    let (source_rate, mode, layout) =
        audio::track_playback(state, first_track).unwrap_or((44_100, dsd::PlayMode::Pcm, channels::STEREO.to_vec()));
    state.set_stream_mode(mode);
    state.set_ring(&layout);
    let persistent_output_rate = if exclusive && matches!(mode, dsd::PlayMode::NativeDsd(_)) {
        source_rate // the payload rate; the ALSA DSD output opens at the word rate
    } else if exclusive {
        let target = state.target_rate(source_rate, mode, current_output_rate);
        set_output_sample_rate(target, current_output_rate, &device)
    } else {
        current_output_rate
    };
    apply_exclusive_bit_depth(state, &device, persistent_output_rate);
    // Exclusive mode opens at the rate it chose. On macOS the device's default
    // config reflects that rate (Keet set it); a Linux raw hw: device has no
    // device-wide rate, and its default config is a fixed one (48 kHz) — so
    // reading the rate back from there opened every session at 48 kHz.
    let actual_device_rate = if exclusive {
        persistent_output_rate
    } else {
        match device.default_output_config() {
            Ok(config) => config.sample_rate(),
            Err(_) => persistent_output_rate,
        }
    };
    // Output channel count comes from the device, not an assumption. WASAPI
    // shared mode only accepts the mixer's own format, so a non-stereo device
    // rejects a hardcoded 2 outright. The ring stays stereo either way — the
    // callback fans it out.
    let out_channels: u16 = device
        .default_output_config()
        .map(|c| c.channels())
        .unwrap_or(2)
        .max(1);
    let stream_rate = {
        let rate_supported = device.supported_output_configs()
            .map(|configs| {
                configs.into_iter().any(|c| {
                    c.channels() == out_channels
                        && c.min_sample_rate() <= actual_device_rate
                        && actual_device_rate <= c.max_sample_rate()
                })
            })
            .unwrap_or(false);
        // Exclusive mode already checked the rate against the device itself.
        // cpal's list is the SHARED-mode one — on Windows just the mixer's
        // format — and would send a 44.1 kHz file back to 48 kHz here.
        if exclusive || rate_supported { actual_device_rate } else {
            device.default_output_config()
                .map(|c| c.sample_rate())
                .unwrap_or(48000)
        }
    };
    state.output_rate.store(stream_rate as u64, Ordering::Relaxed);

    let is_wsl = cfg!(target_os = "linux") && std::fs::read_to_string("/proc/version")
        .map(|v| v.contains("microsoft") || v.contains("WSL"))
        .unwrap_or(false);
    let buffer_size = if cfg!(target_os = "windows") || is_wsl {
        cpal::BufferSize::Fixed(2048)
    } else {
        cpal::BufferSize::Default
    };

    let built = rebuild_stream(&device, stream_rate, out_channels, buffer_size, state);
    // A DoP open the device refused, or that does not run at the DoP rate
    // exactly: DoP is off for this device, and the track converts.
    let bits = state.output_bits.load(Ordering::Relaxed);
    if !dsd::dsd_open_ok(mode, built.as_ref().ok().map(|b| b.3), source_rate, bits) {
        drop(built);
        state.dop_device.store(false, Ordering::Relaxed);
        if let Ok(mut native) = state.native_dsd.lock() {
            native.clear();
        }
        state.set_stream_mode(dsd::PlayMode::Pcm);
        let mut out = open_startup_output(host, device, selected, exclusive, first_track, current_output_rate, state, restore, false)?;
        out.note = Some(DOP_REFUSED.to_string());
        return Ok(out);
    }
    let (prod, viz_cons, stream, built_rate) = match built {
        Ok(b) => b,
        // Refused at startup: exclusive mode (a device busy, or one whose
        // driver is re-creating it: a Focusrite does when its clock
        // changes), or an ALSA card in shared mode. Play shared, on the
        // default output for a card, rather than end Keet. That default names
        // no card: refused as well, it ends here.
        Err(e) if exclusive || audio::names_card(&device) => {
            state.exclusive.store(false, Ordering::Relaxed);
            if let Ok(mut caps) = state.exclusive_caps.lock() {
                *caps = None;
            }
            if let Ok(mut native) = state.native_dsd.lock() {
                native.clear();
            }
            #[cfg(target_os = "windows")]
            crate::asio_out::release(state);
            state.set_stream_mode(dsd::PlayMode::Pcm);
            let shared = audio::shared_instead(host, selected);
            audio::claim_card_for(&shared);
            // The default can be on the very card just given back: the sound
            // server lists its output again a moment later.
            let wait = if cfg!(target_os = "linux") { CARD_BACK_WAIT } else { Duration::ZERO };
            let mut out = retry_for(wait, || {
                open_startup_output(host, shared.clone(), selected, false, first_track, current_output_rate, state, restore, false)
            })?;
            let name = |d: &cpal::Device| {
                d.description().map(|d| ansi::sanitize_display(d.name().trim())).unwrap_or_else(|_| "the device".into())
            };
            out.note = Some(refused_note(
                exclusive, &name(selected), &name(&out.device), audio::is_device_busy(e.as_ref()), &e.to_string(),
            ));
            out.refused = true;
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    stream.play()?;

    // Set exclusive mode if requested (macOS only: hog mode + per-track rate switching)
    if exclusive {
        match audio::set_exclusive_mode(&device) {
            Ok(Some(id)) => {
                restore.hog = Some(id);
                crate::term::out!("Exclusive mode: hog + per-track rate switching\r\n");
            }
            Ok(None) => {
                if cfg!(target_os = "windows") {
                    crate::term::out!("Exclusive mode: WASAPI exclusive + per-track rate switching\r\n");
                } else {
                    crate::term::out!("Exclusive mode: raw hardware device + per-track rate switching\r\n");
                }
            }
            // On the status line, not stderr: the first frame wipes stderr.
            Err(e) => {
                if cfg!(target_os = "macos") {
                    // macOS: hog mode failed but rate switching still works via CoreAudio
                    startup_note = Some(format!("hog mode unavailable ({e}) — per-track rate switching still on"));
                } else {
                    // Other platforms: exclusive mode is not supported at all
                    startup_note = Some(format!("exclusive mode off: {e}"));
                    state.exclusive.store(false, Ordering::Relaxed);
                }
            }
        }
    }

    Ok(StartupOutput {
        device,
        note: startup_note,
        out_channels,
        stream_rate: built_rate,
        buffer_size,
        prod,
        viz_cons,
        stream,
        refused: false,
    })
}

/// Restore the terminal on a panic (main thread only) and log it to
/// ~/.config/keet/crash.log.
fn install_panic_hook() {
    // Restore terminal on panic so it doesn't stay in raw mode
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Only a panic on the main (UI) thread ends the program, so only that
        // one restores the terminal. Any other thread's panic — the producer
        // (caught there: the bad file is skipped), a cover, lyrics or scan
        // worker — leaves the UI running, and restoring cooked mode under it
        // broke the terminal for the rest of the session. It is still logged.
        let ends_program = thread::current().name() == Some("main");
        if ends_program {
            // The frame being built when the panic hit is half a frame: drop
            // it (TerminalGuard would flush it on the way down), close a
            // synchronized update it may have opened, and start a clean line.
            term::discard();
            let _ = io::stdout().write_all(b"\x1B[?2026l");
            let _ = terminal::disable_raw_mode();
            // Back on the user's screen, where the panic message stays.
            leave_alternate_screen(&mut io::stdout());
            restore_cursor(&mut io::stdout());
        }

        // Write crash log to ~/.config/keet/crash.log
        let info_str = info.to_string();
        if should_log_crash(&info_str) {
            if let Some(config_dir) = playlist::keet_config_dir() {
                let _ = std::fs::create_dir_all(&config_dir);
                let log_path = config_dir.join("crash.log");
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let entry = format!("[{}] {}\n", timestamp, info_str);
                // Append to log file
                use std::io::Write as _;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
                    let _ = f.write_all(entry.as_bytes());
                }
            }
        }

        // The default handler prints to stderr — over the running UI, for any
        // thread but main. Those are in the crash log.
        if ends_program {
            default_panic(info);
        }
    }));
}

/// A resumed session's sources: those still there, the local paths missing
/// (an unplugged drive), and a note for each server no longer configured.
fn saved_sources(
    saved: &[String],
    names: &crate::track::ServerNames,
    exists: impl Fn(&std::path::Path) -> bool,
) -> (Vec<crate::track::Source>, Vec<String>, Vec<String>) {
    let (mut sources, mut missing, mut gone) = (Vec::new(), Vec::new(), Vec::new());
    for key in saved {
        match crate::track::Source::from_key(key, names) {
            // Local sources are saved as absolute paths, so `name:` read as
            // a path is a server that is no longer configured.
            crate::track::Source::Local(_) if crate::track::names_a_server(key) => {
                gone.push(format!("{}: not in config.json", key.strip_suffix(':').unwrap_or(key)));
            }
            crate::track::Source::Local(p) if !exists(&p) => missing.push(p.display().to_string()),
            src => sources.push(src),
        }
    }
    (sources, missing, gone)
}

/// A local path as state.json holds it: text, and absolute, or a session
/// started as `keet .` resumes against whatever folder the next launch runs
/// in (a Start menu shortcut's is not it). Keet never changes its working
/// directory, so this is the folder typed.
fn saved_path(p: &std::path::Path) -> String {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().into_owned()
}

/// A resumed session's saved track in the list; None when it is no longer
/// there (the session starts at the top). Compared as saved: by the paths as
/// they are, a name that is not UTF-8 and (Windows) an M3U entry with `..` in
/// it never matched.
fn resume_start(playlist: &[crate::track::Track], saved: &str, names: &crate::track::ServerNames) -> Option<usize> {
    let text = |t: &crate::track::Track| t.local_path().map_or_else(|| t.key(names), saved_path);
    let saved = text(&crate::track::Track::from_key(saved, names)?);
    playlist.iter().position(|t| text(t) == saved)
}

/// Where in a track of `total` seconds (0: not known) a session saved
/// `played` seconds in resumes: from the top when it had played to its end.
fn resume_position(played: f64, total: f64) -> f64 {
    if total > 0.0 && played > total - 1.0 { 0.0 } else { played }
}

/// `load_source` for a server source at startup: still listing after a
/// second, it says so (on the user's screen: the alternate screen is not
/// entered yet), once.
fn load_server_source(src: &crate::track::Source) -> Result<playlist::Loaded, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let job = src.clone();
    std::thread::spawn(move || {
        let _ = tx.send(playlist::load_source(&job, true));
    });
    match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(result) => result,
        Err(_) => {
            let name = src.label(&crate::track::server_names());
            eprintln!("listing {name}…");
            rx.recv().unwrap_or_else(|_| Err(format!("{name}: listing failed")))
        }
    }
}

/// `--list-servers`: each configured server, reached or not, and its
/// playlists. Never the password, nor a request URL (they carry the token).
fn list_servers(servers: &[config::ServerConfig]) {
    if servers.is_empty() {
        println!("No servers in config.json (\"servers\": [{{\"name\", \"url\", \"user\", \"password\"}}], with \"type\": \"jellyfin\" for a Jellyfin one).");
        return;
    }
    for server in servers {
        let client = server::Client::new(server);
        let found = client.ping().and_then(|()| client.playlists());
        match found {
            Ok(lists) => {
                let names: Vec<String> = lists.into_iter().map(|(_, n)| ansi::sanitize_display(&n)).collect();
                println!("{}  {}  {} playlists{}{}", server.name, server::shown_url(&server.url), names.len(),
                    if names.is_empty() { "" } else { ": " }, names.join(", "));
            }
            // A server's own words, like its playlists' names.
            Err(e) => println!("{}  {}  {}", server.name, server::shown_url(&server.url), ansi::sanitize_display(&e.to_string())),
        }
    }
}

/// The tracks of every source (folders, files, M3U, servers), deduplicated by
/// canonical path. One unreadable source among several is
/// skipped with a warning (returned, for the status line: printed to stderr
/// the first frame would wipe it); a lone one is an error. Last, the sources
/// that opened from a saved copy (`ui::update_in_background`).
#[allow(clippy::type_complexity)]
fn load_initial_playlist(source_paths: &[crate::track::Source])
    -> Result<(Vec<crate::track::Track>, Option<String>, Vec<crate::track::Source>), Box<dyn std::error::Error>>
{
    let mut copied = Vec::new();
    let mut combined = Vec::new();
    let mut skipped = Vec::new();
    for src in source_paths {
        let Some(path) = src.local() else {
            match load_server_source(src) {
                Ok(list) => {
                    combined.extend(list.tracks);
                    if list.from_copy {
                        copied.push(src.clone());
                    }
                }
                Err(e) if source_paths.len() == 1 => return Err(e.into()),
                Err(e) => skipped.push(e),
            }
            continue;
        };
        match build_playlist(path) {
            Ok(tracks) => combined.extend(tracks),
            Err(e) => {
                if source_paths.len() == 1 {
                    return Err(format!("{e}: {}", path.display()).into());
                }
                skipped.push(format!("{}: {}", path.display(), e));
            }
        }
    }
    if combined.is_empty() {
        return Err(if skipped.is_empty() { "No audio files found".into() } else { skipped.join("; ").into() });
    }
    // Deduplicate by canonical path (a server's playlist, alone, is as it is there)
    if !crate::playlist::keeps_repeats(source_paths) {
        let mut seen = std::collections::HashSet::new();
        combined.retain(|t| seen.insert(crate::playlist::canonical(t)));
    }
    let note = (!skipped.is_empty()).then(|| format!("skipped {}", skipped.join("; ")));
    Ok((combined, note, copied))
}

/// `--eq`/`--fx`: a preset by name (any case), or else a JSON preset file at
/// that path, which joins the list. Its index; None when neither works.
fn pick_preset<T: serde::de::DeserializeOwned>(presets: &mut Vec<T>, wanted: &str, name: fn(&mut T) -> &mut String) -> Option<usize> {
    if let Some(i) = presets.iter_mut().position(|p| name(p).eq_ignore_ascii_case(wanted)) {
        return Some(i);
    }
    let mut preset = serde_json::from_str::<T>(&config::read_json_text(wanted.as_ref())?).ok()?;
    // Shown on screen like any preset name: cleaned the same way as the ones
    // loaded from the preset folders (an ESC in it would be executed).
    let n = name(&mut preset);
    *n = crate::ansi::sanitize_display(n);
    presets.push(preset);
    Some(presets.len() - 1)
}

/// Put a resumed session's settings back (volume, presets, a custom EQ,
/// ReplayGain mode, crossfeed, balance). Returns where to resume, in seconds.
fn apply_resume_state(
    state: &PlayerState,
    rs: &ResumeState,
    eq_presets: &[eq::EqPreset],
    fx_presets: &[effects::EffectsPreset],
    cf_presets: &[crossfeed::CrossfeedPreset],
) -> i64 {
    state.volume.store(rs.volume.min(state::MAX_VOLUME), Ordering::Relaxed);

    // Restore EQ preset by name
    if let Some(idx) = eq_presets.iter().position(|p| p.name == rs.eq_preset) {
        state.eq_preset_index.store(idx, Ordering::Relaxed);
    }
    // Restore a Custom (edited) EQ, if that's what was saved. Older
    // state.json files carry gains only — the parametric fields then fall
    // back per band to the graphic defaults (peak at the ISO centre, Q 1.41).
    if rs.eq_custom == Some(true) {
        if let Some(ref g) = rs.eq_gains {
            let bands: [eq::BandSettings; eq::EQ_BANDS] = std::array::from_fn(|i| {
                let d = eq::BandSettings::inert(i);
                eq::BandSettings {
                    kind: rs.eq_types.as_ref()
                        .and_then(|t| t.get(i))
                        .and_then(|n| eq::BandType::from_name(n))
                        .unwrap_or(d.kind),
                    freq: rs.eq_freqs.as_ref()
                        .and_then(|f| f.get(i).copied())
                        .unwrap_or(d.freq),
                    gain: g.get(i).copied().unwrap_or(0.0),
                    q: rs.eq_qs.as_ref()
                        .and_then(|q| q.get(i).copied())
                        .unwrap_or(d.q),
                }
                .clamped()
            });
            state.set_eq_bands(&bands);
            state.set_eq_preamp_db(rs.eq_preamp.unwrap_or(0.0));
            state.eq_custom.store(true, Ordering::Relaxed);
        }
    }
    // Restore FX preset by name
    if let Some(idx) = fx_presets.iter().position(|p| p.name == rs.effects_preset) {
        state.effects_preset_index.store(idx, Ordering::Relaxed);
    }
    // Restore RG mode by name
    if let Some(ref rg_str) = rs.rg_mode {
        let rg = match rg_str.as_str() {
            "album" => RgMode::Album,
            "off" => RgMode::Off,
            _ => RgMode::Track,
        };
        state.rg_mode.store(rg as u8, Ordering::Relaxed);
    }
    // Restore crossfeed preset by name
    if let Some(ref cf_name) = rs.crossfeed_preset {
        if let Some(idx) = cf_presets.iter().position(|p| p.name.eq_ignore_ascii_case(cf_name)) {
            state.crossfeed_preset_index.store(idx, Ordering::Relaxed);
        }
    }
    // Restore balance
    if let Some(bal) = rs.balance {
        state.balance.store(bal.clamp(-100, 100), Ordering::Relaxed);
    }
    rs.position_secs.round() as i64
}

/// config.json defaults: viz mode, ReplayGain mode, EQ and crossfeed preset.
/// Each overrides the resumed value but yields to an explicit flag for the
/// same setting (`rg_mode_flag`, `eq_flag`).
fn apply_config(
    state: &PlayerState,
    config: &config::Config,
    rg_mode_flag: bool,
    eq_flag: bool,
    eq_presets: &[eq::EqPreset],
    cf_presets: &[crossfeed::CrossfeedPreset],
) {
    if let Some(v) = config.viz.as_deref().and_then(state::VizMode::from_str) {
        state.viz_mode.store(v as u8, Ordering::Relaxed);
    }
    if let Some(fps) = config.viz_fps {
        state.set_viz_fps(fps);
    }
    if let Some(on) = config.mouse {
        state.mouse.store(on, Ordering::Relaxed);
    }
    if let Some(style) = config.viz_style.as_deref().and_then(state::VizStyle::from_str) {
        state.viz_style.store(style as u8, Ordering::Relaxed);
    }
    if let Some(meter) = config.vu_meter.as_deref().and_then(state::VuKind::from_str) {
        state.vu_kind.store(meter as u8, Ordering::Relaxed);
    }
    if !rg_mode_flag {
        if let Some(m) = config.rg_mode.as_deref().and_then(RgMode::from_str) {
            state.rg_mode.store(m as u8, Ordering::Relaxed);
        }
    }
    if !eq_flag {
        if let Some(name) = config.eq.as_deref() {
            if let Some(idx) = eq_presets.iter().position(|p| p.name.eq_ignore_ascii_case(name)) {
                state.eq_preset_index.store(idx, Ordering::Relaxed);
            }
        }
    }
    if let Some(name) = config.crossfeed.as_deref() {
        if let Some(idx) = cf_presets.iter().position(|p| p.name.eq_ignore_ascii_case(name)) {
            state.crossfeed_preset_index.store(idx, Ordering::Relaxed);
        }
    }
}

/// The names in config.json that mean nothing: each is passed over, and said
/// at startup.
fn unknown_names(config: &config::Config, eq_presets: &[eq::EqPreset], cf_presets: &[crossfeed::CrossfeedPreset]) -> Vec<String> {
    let mut bad = Vec::new();
    let mut check = |key: &str, value: &Option<String>, known: &dyn Fn(&str) -> bool, what: &str| {
        if let Some(name) = value.as_deref().filter(|n| !known(n)) {
            bad.push(format!("{key} ({name:?} is {what})"));
        }
    };
    check("theme", &config.theme, &|n| theme::ThemeKind::from_str(n).is_some(), "not classic, minimal or hifi");
    check("viz", &config.viz, &|n| state::VizMode::from_str(n).is_some(), "not a visualization");
    check("viz_style", &config.viz_style, &|n| state::VizStyle::from_str(n).is_some(), "not dots or bars");
    check("vu_meter", &config.vu_meter, &|n| state::VuKind::from_str(n).is_some(), "not dorrough, vu or k14");
    check("rg_mode", &config.rg_mode, &|n| RgMode::from_str(n).is_some(), "not track, album or off");
    check("eq", &config.eq, &|n| eq_presets.iter().any(|p| p.name.eq_ignore_ascii_case(n)), "not a preset");
    check("crossfeed", &config.crossfeed, &|n| cf_presets.iter().any(|p| p.name.eq_ignore_ascii_case(n)), "not a preset");
    bad
}

/// Open the output at `target_rate`: in exclusive mode switch the device to it
/// and set its bit depth first, then build and start the stream. Call with NO
/// stream open — a stream alive during a rate change reports
/// StreamInvalidated. The returned rate is the one the stream really runs at
/// (a fallback can differ); spawn the producer with it. One sequence for every
/// switch: the track-start rate match, the rate-change handler and device
/// recovery each had their own copy.
fn open_output(
    device: &cpal::Device,
    current_rate: u32,
    target_rate: u32,
    channels: u16,
    buffer_size: cpal::BufferSize,
    state: &Arc<PlayerState>,
) -> Result<StreamParts, Box<dyn std::error::Error>> {
    // Native DSD's rate is the payload's, not a PCM rate of the device (its
    // ALSA output opens at the word rate itself).
    let native = matches!(state.stream_mode(), dsd::PlayMode::NativeDsd(_));
    let rate = if state.exclusive.load(Ordering::Relaxed) && !native {
        set_output_sample_rate(target_rate, current_rate, device)
    } else {
        target_rate
    };
    apply_exclusive_bit_depth(state, device, rate);
    // Anything the old stream reported on its way out is about that stream.
    state.stream_error.store(false, Ordering::Relaxed);
    let parts = rebuild_stream(device, rate, channels, buffer_size, state)?;
    parts.2.play()?;
    state.output_rate.store(parts.3 as u64, Ordering::Relaxed);
    Ok(parts)
}

/// No output could be opened. Say so and hand over to the recovery block,
/// which retries with a backoff (input keeps working, so quit stays possible).
/// Never a quit: that would leave the terminal in raw mode.
fn output_failed(ui: &mut state::UiState, state: &PlayerState, e: &dyn std::error::Error) {
    let wait = schedule_retry(ui, state);
    ui.set_status_for(format!("can't open the output: {e} — retrying in {} s", wait.as_secs()), Duration::from_secs(3));
}

/// Count a failed attempt and schedule the next one after its backoff
/// (recovery picks it up from `stream_error`). Returns the wait.
fn schedule_retry(ui: &mut state::UiState, state: &PlayerState) -> Duration {
    let wait = recovery_backoff(ui.recovery_failures);
    ui.recovery_failures = ui.recovery_failures.saturating_add(1);
    retry_at(ui, state, Instant::now() + wait);
    wait
}

/// Run recovery again at `at` (it picks it up from `stream_error`), counting
/// no failed attempt: looking for a missing device keeps its own pace.
fn retry_at(ui: &mut state::UiState, state: &PlayerState, at: Instant) {
    state.lose_stream(state::StreamLoss::Retry);
    ui.recovery_retry_at = Some(at);
}

/// An output that dies within this long of opening counted as working: the
/// failure count was reset on the open, so a device that opens and fails at
/// once was retried every frame. It is a failed attempt, and only this long
/// of healthy playback resets the count.
const OUTPUT_PROVEN_AFTER: Duration = Duration::from_secs(5);

/// How long to wait before the next attempt after `failures` failed ones:
/// 1, 2, 4, then 8 s. Each attempt opens (and in exclusive mode can probe) a
/// device on the UI thread; a fixed second would hammer a device that stays
/// unavailable and stall the UI each time.
pub(crate) fn recovery_backoff(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(3))
}

/// "44100Hz", "44100→48000Hz" when resampling, plus the DAC's format in
/// exclusive mode once known ("96000Hz • out 24-bit").
fn rate_label(src_rate: u32, stream_rate: u32, state: &PlayerState) -> String {
    let rate = if src_rate != stream_rate {
        format!("{}→{}Hz", src_rate, stream_rate)
    } else {
        format!("{}Hz", src_rate)
    };
    let asio = if state.asio_device.load(Ordering::Relaxed) { "ASIO · " } else { "" };
    match state.output_bits.load(Ordering::Relaxed) {
        0 => rate,
        bits => format!("{rate} • {asio}out {bits}-bit"),
    }
}

/// Name of the producer (decode) thread. The panic hook uses it to tell a
/// caught decoder panic apart from one that is really taking Keet down.
const PRODUCER_THREAD: &str = "keet-producer";

/// Take a pending full-screen repaint (resize, theme or viz-layout change).
/// Returns true when the next frame must clear the screen and draw every
/// cell again (`Player::full_repaint`; the clear itself goes through the
/// terminal, so ratatui forgets what it had drawn). Must run after the DEC
/// 2026 sync-begin.
///
/// Every loop that draws frames calls this — the steady-state loop, the
/// start-of-track buffering wait and the exclusive-mode rate-change wait —
/// one without it draws a Shift+F or resize in that time over the old layout.
fn repaint_if_needed(ui: &mut state::UiState) -> bool {
    if !ui.terminal_resized {
        return false;
    }
    ui.terminal_resized = false;
    // Remove any placed Kitty graphic: the frame redraws (and re-places) it.
    // No-op on terminals that don't speak the protocol.
    if matches!(cover::detect_protocol(), cover::GraphicsProtocol::Kitty) {
        crate::term::out!("{}{}", cover::kitty_clear_escape(), cover::viz_image_clear_escape());
    }
    ui.cover_block_intact = false;
    true
}

/// Said when a device refuses a DoP stream.
pub(crate) const DOP_REFUSED: &str = "native DSD refused by the device: converting";

/// `--dop` without `--exclusive` does nothing: said once at startup.
fn dop_notice(dop: bool, exclusive: bool) -> Option<String> {
    (dop && !exclusive).then(|| "--dop needs --exclusive".to_string())
}

/// The startup notices for config.json's unreadable values: the ignored
/// keys, and the Classic colours that fell back to their defaults.
fn config_notices(problems: &[String], colours: &[&str]) -> Vec<String> {
    let mut notes = Vec::new();
    if !problems.is_empty() {
        notes.push(format!("config.json: ignored {}", problems.join(", ")));
    }
    // Both when both: `queue_notice` shows them one after another (an
    // `else` swallowed the colours whenever another key was bad).
    if !colours.is_empty() {
        notes.push(format!("config.json: classic_colors.{} is not a #RRGGBB colour — using the default", colours.join(", ")));
    }
    notes
}

/// Decode `audio` on a background thread for the tab's beat tracking: the
/// answer is its onset curve. One still decoding another track stops. At most
/// 30 minutes are decoded.
fn spawn_beat_worker(ui: &mut state::UiState, audio: std::path::PathBuf) {
    let (tx, answer) = std::sync::mpsc::channel();
    let live = Arc::new(());
    let wanted = Arc::downgrade(&live);
    ui.tab_beats = Some(state::BeatJob { audio: audio.clone(), answer, _live: live });
    std::thread::spawn(move || {
        let stopped = || wanted.strong_count() == 0;
        let answer = tab_sync::decode_mono(&audio, 30.0 * 60.0, &stopped).map(|(mono, rate)| tab_sync::onset_curve(&mono, rate));
        let _ = tx.send(answer);
    });
}

/// Look for the playing track's guitar tab on a background thread (find the
/// file, read it) and install its receiver on `ui`; the answer carries the
/// load's generation, so one for an earlier track is dropped
/// (`tab_panel::take_answer`). No file answers an empty reason.
fn spawn_tab_worker(ui: &mut state::UiState, path: std::path::PathBuf, title: Option<String>, artist: Option<String>) {
    ui.tab_gen += 1;
    let gen = ui.tab_gen;
    ui.tab = None;
    ui.tab_map = None;
    ui.tab_path = None;
    ui.tab_error = None;
    ui.tab_audio = Some(path.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    ui.tab_receiver = Some(rx);
    std::thread::spawn(move || {
        let answer = match tab::find_tab(&path, title.as_deref(), artist.as_deref()) {
            None => Err(String::new()),
            Some(file) => gp::read_score(&file).map(|score| (file, score)),
        };
        let _ = tx.send((gen, answer));
    });
}

/// Kick off the lyrics loader on a background thread and install its receiver on `ui`.
/// Reads embedded tags from the file if not already cached, then falls back to LRCLIB.
/// The main thread never blocks on disk or HTTP.
fn spawn_lyrics_worker(ui: &mut state::UiState, track: crate::track::Track, dur: Option<u32>) {
    // A manual sync fix belongs to the track it was made for, and is kept.
    ui.lyrics_offset = ui.lyrics_offsets.get(&track);
    // A server track has no file: no `.lrc` beside it, no tags to read here;
    // its server is asked instead.
    let remote = match &track {
        crate::track::Track::Remote(r) => catalog::client(r.server).map(|c| (c, r.id.clone())),
        crate::track::Track::Local(_) => None,
    };
    let path: Option<std::path::PathBuf> = track.local_path().map(std::path::Path::to_path_buf);
    // Bump the generation first, whatever comes next; each worker snapshots
    // it and bails out of the slow LRCLIB fetch if the user has skipped to
    // another track in the meantime (a backlog of blocked HTTP threads
    // during rapid skipping). Bumped only on the way to a new worker, the
    // last one stayed current when this track had embedded lyrics, and
    // asked LRCLIB again after its retry wait for a track gone.
    let gen_snap = ui.lyrics_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if let Some(l) = ui.metadata_cache.lyrics(ui.current) {
        // Shown at once; a `.lrc` beside the track still wins, looked for on
        // a worker (a file system call, on a network share perhaps).
        ui.set_lyrics(Some(lyrics::parse_lyrics(&l)));
        ui.lyrics_source = Some(lyrics::LyricsSource::Embedded);
        let (tx, rx) = std::sync::mpsc::channel();
        ui.lyrics_receiver = Some(rx);
        std::thread::spawn(move || {
            // The same lyrics in the file (tools write both) change nothing:
            // taken, they reset a view the user had already scrolled.
            // Compared parsed: header tags or spaces at line ends are no change.
            let answer = match path.as_deref().and_then(lyrics::read_sidecar) {
                Some(text) if !lyrics::same_lyrics(&text, &l) => lyrics::LyricsAnswer::Found(lyrics::parse_lyrics(&text), lyrics::LyricsSource::File),
                _ => lyrics::LyricsAnswer::Missing,
            };
            let _ = tx.send(answer);
        });
        return;
    }
    let (cached_artist, cached_title) = ui.metadata_cache.artist_title(ui.current);
    ui.set_lyrics(None);
    ui.lyrics_source = None;
    ui.lyrics_unavailable = None;
    let (tx, rx) = std::sync::mpsc::channel();
    ui.lyrics_receiver = Some(rx);
    let gen_ref = std::sync::Arc::clone(&ui.lyrics_gen);
    let net_cache = ui.lyrics_lookups.clone();
    let save_lrc = ui.save_lyrics_lrc;
    std::thread::spawn(move || {
        use lyrics::{Lookup, LyricsAnswer, LyricsSource};
        // The file beside the track first: it wins, and the tag read below
        // (slow on a share) is then not needed.
        if let Some(text) = path.as_deref().and_then(lyrics::read_sidecar) {
            let _ = tx.send(LyricsAnswer::Found(lyrics::parse_lyrics(&text), LyricsSource::File));
            return;
        }
        // At once, unlike LRCLIB: it is the user's own server. One that has
        // none, or does not know the question, leaves it to LRCLIB; so does
        // one with untimed ones only, which stay unless LRCLIB's are timed.
        let mut untimed = false;
        if let Some(Ok(Some(text))) = remote.map(|(client, id)| client.lyrics(&id)) {
            let parsed = lyrics::parse_lyrics(&text);
            if parsed.is_synced() {
                let _ = tx.send(LyricsAnswer::Found(parsed, LyricsSource::Server));
                return;
            }
            let _ = tx.send(LyricsAnswer::Meanwhile(parsed, LyricsSource::Server));
            untimed = true;
        }
        let (artist, title, embedded) = if cached_artist.is_some() || cached_title.is_some() {
            (cached_artist, cached_title, path.as_deref().and_then(metadata::read_lyrics))
        } else {
            path.as_deref().map_or((None, None, None), metadata::read_artist_title_lyrics)
        };
        let current = || gen_ref.load(std::sync::atomic::Ordering::Relaxed) == gen_snap;
        let found = |s: &str| LyricsAnswer::Found(lyrics::parse_lyrics(s), LyricsSource::Lrclib);
        let answer = if let Some(l) = embedded {
            LyricsAnswer::Found(lyrics::parse_lyrics(&l), LyricsSource::Embedded)
        } else if let (Some(a), Some(t)) = (artist, title) {
            // Asked once more after a wait when busy or failed; the wait ends
            // early if the track changes.
            let wait = |d: std::time::Duration| lyrics::wait_while_current(d, current);
            let disk = lyrics::LyricsDisk::in_config();
            // Skip the network round-trip if a newer request has already
            // been issued (what is already known is still read).
            // Only an answer fresh from LRCLIB is saved beside the track: one
            // from the caches put back a `.lrc` the user had deleted.
            let fresh = std::cell::Cell::new(false);
            let fetch = || {
                // Not before the track has played a moment (ONLINE_DELAY).
                let r = if lyrics::wait_while_current(lyrics::ONLINE_DELAY, current) {
                    lyrics::fetch_lrclib(&a, &t, dur)
                } else {
                    Lookup::Failed
                };
                fresh.set(matches!(r, Lookup::Found(_)));
                r
            };
            match lyrics::lookup_lrclib(&net_cache, disk.as_ref(), (&a, &t, dur), fetch, wait) {
                Lookup::Found(text) => {
                    if let Some(p) = path.as_deref().filter(|_| save_lrc && fresh.get()) {
                        lyrics::save_sidecar(p, &text);
                    }
                    found(&text)
                }
                Lookup::NotFound => LyricsAnswer::Missing,
                Lookup::Busy(_) => LyricsAnswer::Unavailable("LRCLIB busy, try again later"),
                Lookup::Failed => LyricsAnswer::Unavailable("LRCLIB unreachable"),
            }
        } else {
            LyricsAnswer::Missing
        };
        let better = !untimed || matches!(&answer, LyricsAnswer::Found(l, _) if l.is_synced());
        let _ = tx.send(if better { answer } else { LyricsAnswer::Missing });
    });
}

/// Kick off the album-cover loader on a background thread. Tries embedded,
/// sidecar, on-disk cache, then iTunes Search (saving result back to cache).
/// Exits early (before HTTP) if a newer track has been selected.
fn spawn_cover_worker(ui: &mut state::UiState, track: crate::track::Track, size: cover::CoverSize) {
    // Any older worker is out of date, whatever comes next.
    let gen_snap = ui.cover_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if !ui.cover_enabled {
        ui.cover = None;
        ui.cover_receiver = None;
        ui.cover_dirty_frame = true;
        return;
    }
    let (cached_artist, cached_album) = ui.metadata_cache.artist_album(ui.current);
    ui.cover = None;
    ui.cover_dirty_frame = true;
    let (tx, rx) = std::sync::mpsc::channel();
    ui.cover_receiver = Some(rx);
    let gen_ref = std::sync::Arc::clone(&ui.cover_gen);
    let misses = ui.cover_misses.clone();
    let os_art = ui.os_art;
    std::thread::spawn(move || {
        // Local sources are cheap — always try them regardless of generation.
        let local = track.local_path().and_then(|path| cover::resolve_local(
            path,
            cached_artist.as_deref(),
            cached_album.as_deref(),
            size,
            os_art,
        ));
        if let Some(img) = local {
            let _ = tx.send(Some(img));
            return;
        }
        // A server's song: its cover is the server's, if it has one.
        if let crate::track::Track::Remote(r) = &track {
            let cover = crate::catalog::song(r)
                .and_then(|song| song.cover_art)
                .zip(crate::catalog::client(r.server))
                .map(|(id, client)| (format!("{}/{id}", r.server.0), client.cover_url(&id, 600)));
            if let (Some((key, url)), Some(dir)) = (cover, cover::session_covers_dir()) {
                if let lyrics::Lookup::Found(img) = cover::resolve_server_cover(&dir, &key, &url, size, os_art) {
                    let _ = tx.send(Some(img));
                    return;
                }
            }
        }
        // iTunes only once the track has played a moment (ONLINE_DELAY), and
        // not for a track skipped past meanwhile.
        let current = || gen_ref.load(std::sync::atomic::Ordering::Relaxed) == gen_snap;
        // A found cover lands in the on-disk cache (resolve_local above);
        // what is remembered here is an album iTunes does not have, so it is
        // not searched for again on every play.
        let remote = match (cached_artist, cached_album) {
            (Some(a), Some(al)) => {
                let key = format!("{a}\0{al}");
                if misses.known(&key).is_some() || !lyrics::wait_while_current(lyrics::ONLINE_DELAY, current) {
                    None
                } else {
                    match cover::resolve_remote(&a, &al, size, os_art) {
                        lyrics::Lookup::Found(img) => Some(img),
                        lyrics::Lookup::NotFound => {
                            misses.remember(key, None);
                            None
                        }
                        // A FAILED lookup (offline, a timeout, an HTTP error)
                        // is deliberately not remembered: it says nothing
                        // about the album, and remembering it would keep the
                        // cover away for the session after the network came
                        // back. The next play of the album simply asks again.
                        lyrics::Lookup::Failed | lyrics::Lookup::Busy(_) => None,
                    }
                }
            }
            _ => None,
        };
        let _ = tx.send(remote);
    });
}

/// Restores the terminal when dropped (see its use in main): cooked mode,
/// the cursor, and the screen the user had before Keet started.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        crate::term::flush();
        let _ = terminal::disable_raw_mode();
        leave_alternate_screen(&mut io::stdout());
        restore_cursor(&mut io::stdout());
    }
}

/// The TUI draws on the terminal's alternate screen (like vim or htop): the
/// user's shell screen and scrollback are left as they were, and come back on
/// exit. Entering also resets what a crashed run may have left (attributes,
/// an unfinished synchronized update) without the full terminal reset (ESC c)
/// that wiped the user's screen.
fn enter_alternate_screen(w: &mut impl Write) {
    crate::term::flush();
    let _ = w.write_all(ALT_SCREEN_ENTER.as_bytes());
    let _ = w.flush();
    ON_ALTERNATE_SCREEN.store(true, Ordering::Relaxed);
}

/// The bytes that enter the alternate screen. Bracketed paste (?2004): a
/// paste — or a folder dropped on the terminal — arrives as one Paste event
/// instead of keystrokes, so it goes into a text field whole and can never
/// trigger keys. On Windows too: crossterm never makes a Paste event there
/// (it reads console input records, and the markers `ESC[200~` … `ESC[201~`
/// arrive as keystrokes), so `input::read` puts the paste back together.
/// Without the markers a drop was typed as commands (its Shift+Q quit).
const ALT_SCREEN_ENTER: &str = "\x1B[?1049h\x1B[?2026l\x1B[?2004h\x1B[0m\x1B[H\x1B[J";

/// The bytes that leave it, bracketed paste off.
const ALT_SCREEN_LEAVE: &str = "\x1B[0m\x1B[?2004l\x1B[?1049l";

/// Leave it only when in it: `?1049l` also restores a cursor position saved
/// on entry, and with none saved some terminals jump to the top left.
fn leave_alternate_screen(w: &mut impl Write) {
    if ON_ALTERNATE_SCREEN.swap(false, Ordering::Relaxed) {
        crate::tui::release_mouse(w);
        let _ = w.write_all(ALT_SCREEN_LEAVE.as_bytes());
        let _ = w.flush();
    }
}

static ON_ALTERNATE_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Show the terminal cursor again, ignoring write errors.
///
/// **Must not panic.** The panic hook calls this, and `print!` panics when the
/// underlying write fails. With stdout closed (`keet --help | head`) the
/// original panic would trigger a second panic here — and panicking while
/// panicking aborts the process instead of exiting cleanly. Writing through a
/// handle and discarding the `Result` keeps this total.
fn restore_cursor(w: &mut impl Write) {
    let _ = w.write_all(b"\x1B[?25h");
    let _ = w.flush();
}

/// Whether a panic deserves a `crash.log` entry.
///
/// `println!` panics when stdout goes away, so `keet --help | head` panics with
/// "failed printing to stdout: Broken pipe". That's the shell hanging up on us,
/// not a crash — logging it would fill the file with noise from ordinary piping.
fn should_log_crash(info: &str) -> bool {
    const PIPE_CLOSED: [&str; 3] = [
        "Broken pipe",              // Unix
        "The pipe has been ended",  // Windows
        "The pipe is being closed", // Windows
    ];
    !PIPE_CLOSED.iter().any(|m| info.contains(m))
}

/// Told to end from outside — `kill`, a closed terminal, Windows closing the
/// console — Keet quits as `q` does: the session saved, the terminal and the
/// DAC given back.
fn quit_when_told(state: &Arc<PlayerState>) {
    static STATE: std::sync::OnceLock<Arc<PlayerState>> = std::sync::OnceLock::new();
    let _ = STATE.set(Arc::clone(state));
    #[cfg(unix)]
    {
        use std::ffi::c_int;
        use std::io::IsTerminal;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        extern "C" {
            fn signal(signum: c_int, handler: usize) -> usize;
            fn dup2(from: c_int, to: c_int) -> c_int;
        }
        // Stands in for a keyboard whose terminal is gone: nothing to read,
        // ever. (Both ends are kept, or reading one says "end of input".)
        static NO_KEYS: std::sync::OnceLock<(UnixStream, UnixStream)> = std::sync::OnceLock::new();
        const SIGHUP: c_int = 1;
        const SIGTERM: c_int = 15;
        const SIG_DFL: usize = 0;
        extern "C" fn told(signum: c_int) {
            // Atomics and system calls only, as a signal handler must.
            if let Some(state) = STATE.get() {
                state.quit();
            }
            // crossterm reads a closed terminal in an endless loop, and main
            // with it: it never got to quitting.
            if let (SIGHUP, Some((none, _))) = (signum, NO_KEYS.get()) {
                // SAFETY: both descriptors are open for as long as Keet runs.
                unsafe { dup2(none.as_raw_fd(), 0) };
            }
            // Told again (Keet hangs), it ends at once.
            // SAFETY: `signal` may be called from a handler.
            unsafe { signal(signum, SIG_DFL) };
        }
        // Keys not read from standard input (it is a file or a pipe): crossterm
        // opened the terminal itself, out of reach, so SIGHUP ends Keet as is.
        let keys = io::stdin().is_terminal().then(UnixStream::pair).and_then(Result::ok)
            .filter(|(none, _)| none.set_nonblocking(true).is_ok());
        let hup = keys.is_some_and(|k| NO_KEYS.set(k).is_ok());
        for s in [Some(SIGTERM), hup.then_some(SIGHUP)].into_iter().flatten() {
            // SAFETY: a plain libc call with a handler that lives for good.
            unsafe { signal(s, told as extern "C" fn(c_int) as usize) };
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT};
        unsafe extern "system" fn told(event: u32) -> windows_sys::core::BOOL {
            if ![CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT].contains(&event) {
                return 0;
            }
            if let Some(state) = STATE.get() {
                state.quit();
            }
            // On a thread of Windows' own. It ends the process as this
            // returns (or after 5 s): main ends it first.
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        // SAFETY: a handler that lives for good.
        unsafe { SetConsoleCtrlHandler(Some(told), 1) };
    }
}

fn build_resume_state(
    ui: &state::UiState,
    playlist: &[crate::track::Track],
    player_state: &state::PlayerState,
    eq_presets: &[eq::EqPreset],
    fx_presets: &[effects::EffectsPreset],
    cf_presets: &[crossfeed::CrossfeedPreset],
    device_name: &Option<String>,
) -> ResumeState {
    let repeat_mode_str = match ui.repeat_mode {
        state::RepeatMode::Off => "off",
        state::RepeatMode::All => "all",
        state::RepeatMode::One => "one",
    };
    let eq_bands = player_state.eq_bands_array();
    let track = playlist.get(ui.current); // None: the list played to its end
    ResumeState {
        source_paths: ui.sources.iter()
            .map(|s| s.local().map_or_else(|| s.key(&crate::track::server_names()), saved_path))
            .collect(),
        track_path: track
            .map(|t| t.local_path().map_or_else(|| t.saved_key(), saved_path))
            .unwrap_or_default(),
        position_secs: track.map_or(0.0, |_| resume_position(player_state.time_secs(), player_state.total_secs())),
        shuffle: ui.shuffle,
        repeat: false, // skipped during serialization; see resume.rs
        repeat_mode: Some(repeat_mode_str.to_string()),
        volume: player_state.volume.load(std::sync::atomic::Ordering::Relaxed),
        eq_preset: eq_presets[player_state.eq_index()].name.clone(),
        effects_preset: fx_presets[player_state.effects_index()].name.clone(),
        rg_mode: Some(player_state.rg_mode().name().to_lowercase()),
        device: device_name.clone(),
        exclusive: Some(player_state.exclusive.load(std::sync::atomic::Ordering::Relaxed)),
        exclusive_device: None, // the Player's: it knows the device (Player::save)
        crossfeed_preset: Some(cf_presets[player_state.crossfeed_index()].name.clone()),
        balance: Some(player_state.balance_value()),
        theme: Some(player_state.theme_kind().name().to_string()),
        eq_gains: Some(player_state.eq_gains_array().to_vec()),
        eq_custom: Some(player_state.is_eq_custom()),
        eq_types: Some(eq_bands.iter().map(|b| b.kind.name().to_string()).collect()),
        eq_freqs: Some(eq_bands.iter().map(|b| b.freq).collect()),
        eq_qs: Some(eq_bands.iter().map(|b| b.q).collect()),
        eq_preamp: Some(player_state.eq_preamp_db()),
        notes_seen: Some(whats_new::latest().to_string()),
    }
}

/// Audio producer, viz consumer, output stream, and the rate the stream
/// ACTUALLY runs at, returned by `rebuild_stream`. The rate is part of the
/// result because the fallback path can land on a different rate than the one
/// requested — a caller that kept its own copy then spawned the producer
/// resampling for the rejected rate, playing everything off-speed.
type StreamParts = (rtrb::Producer<f32>, rtrb::Consumer<f32>, audio::Output, u32);

/// Build a fresh audio + viz ring-buffer pair and output stream sized for
/// `stream_rate`, updating `state.ring_capacity` to match. Used at initial setup
/// and for every stream rebuild (exclusive rate switch, stream-error device swap)
/// so those paths can't drift apart. Returns the audio producer, viz consumer, and
/// stream; the caller calls `stream.play()`.
fn rebuild_stream(
    device: &cpal::Device,
    stream_rate: u32,
    channels: u16,
    buffer_size: cpal::BufferSize,
    state: &Arc<PlayerState>,
) -> Result<StreamParts, Box<dyn std::error::Error>> {
    // `state.ring_capacity` (the UI's buffer gauge) is stored only once a
    // stream has opened: a failed open keeps the old ring, and the size has
    // to stay the old ring's. The producer reads the size from its own ring.
    // A discrete multichannel ring holds the same ~4 s as a stereo one.
    let ring_cap = state::ring_capacity(stream_rate, state.ring_channels.load(Ordering::Relaxed).max(2));
    // A new ring holds nothing to drain: a request left by the old stream
    // would throw away the first audio pushed here.
    state.reset_consumer_counter.store(false, Ordering::Release);

    // Windows exclusive mode through the device's ASIO driver. A PCM open
    // is tried twice; still refused, the driver goes and WASAPI exclusive
    // takes over (said in a notice). A driver that did not answer is not
    // asked again: the second open would queue behind the first, on the
    // same driver thread. A refused native DSD open is an error:
    // the caller converts the track instead (`dsd_open_ok`), through the
    // same driver unless it did not answer (`asio_logic::after_failed_open`).
    #[cfg(target_os = "windows")]
    if let Some((driver, _)) = crate::asio_out::in_use().filter(|_| state.exclusive.load(Ordering::Relaxed)) {
        let native = matches!(state.stream_mode(), dsd::PlayMode::NativeDsd(_));
        let mut tries = 0;
        let e = loop {
            tries += 1;
            let (prod, cons) = RingBuffer::<f32>::new(ring_cap);
            let (viz_prod, viz_cons) = RingBuffer::<f32>::new(state::viz_capacity_for(stream_rate));
            match crate::asio_out::AsioOutput::start(&driver, stream_rate, cons, viz_prod, Arc::clone(state)) {
                Ok(out) => {
                    state.output_bits.store(u32::from(out.bits()), Ordering::Relaxed);
                    state.ring_capacity.store(ring_cap, Ordering::Relaxed);
                    if let Some(note) = state.driver_kept_rate(stream_rate, out.rate()) {
                        audio::notice(note);
                    }
                    let rate = out.rate();
                    return Ok((prod, viz_cons, audio::Output::Asio(out), rate));
                }
                Err(e) if !crate::asio_logic::open_again(native, tries, crate::asio_out::is_no_answer(e.as_ref())) => break e,
                Err(_) => {}
            }
        };
        let next = crate::asio_logic::after_failed_open(native, crate::asio_out::is_no_answer(e.as_ref()));
        if next.release {
            drop(driver);
            audio::notice(format!("ASIO: {e} — WASAPI exclusive"));
            crate::asio_out::release(state);
            if let Ok(mut caps) = state.exclusive_caps.lock() {
                *caps = audio::probe_rate_caps(device);
            }
        }
        if !next.wasapi_now {
            return Err(e);
        }
    }
    // The caller then converts the track (`dsd_open_ok`).
    if dsd::needs_asio(state.stream_mode()) {
        return Err("native DSD needs the device's ASIO driver".into());
    }

    let (prod, cons) = RingBuffer::<f32>::new(ring_cap);
    let (viz_prod, viz_cons) = RingBuffer::<f32>::new(state::viz_capacity_for(stream_rate));

    // Windows exclusive mode: Keet's own WASAPI exclusive stream (cpal only
    // opens shared mode), in the most precise layout the device accepts at
    // this rate. A device in use comes back as DeviceBusyError.
    #[cfg(target_os = "windows")]
    if state.exclusive.load(Ordering::Relaxed) {
        let id = device.id().map(|i| i.id().to_string())?;
        // No layout found usually means another program holds the device (the
        // probe cannot tell); opening anyway reports THAT, or the device's own
        // reason if the rate really is unsupported.
        //
        // `set_output_sample_rate` already ran this probe for the same rate
        // a moment ago (on a rate switch). Probing again is deliberate: it is
        // a handful of IsFormatSupported calls, once per stream open, and a
        // layout carried over from that call would be one more piece of
        // state to go stale between the two (another program can take the
        // device in between, which this probe is there to notice).
        let layout = crate::wasapi_out::best_layout(&id, stream_rate, channels).unwrap_or((32, 24));
        let out = crate::wasapi_out::WasapiOutput::start(
            &id, stream_rate, channels, layout, cons, viz_prod, Arc::clone(state),
        )
        .map_err(|e| -> Box<dyn std::error::Error> {
            if audio::is_device_busy(e.as_ref()) {
                Box::new(audio::DeviceBusyError(format!(
                    "the output device is busy: another program is using it exclusively. \
                     Close it (or turn off \"Allow applications to take exclusive control\" for it), \
                     then try again ({e})"
                )))
            } else {
                e
            }
        })?;
        state.output_bits.store(layout.1 as u32, Ordering::Relaxed);
        state.ring_capacity.store(ring_cap, Ordering::Relaxed);
        return Ok((prod, viz_cons, audio::Output::Wasapi(out), stream_rate));
    }

    // Linux native DSD: Keet's own ALSA output in the device's DSD format
    // (cpal opens PCM only), at the format's word rate; the stream itself
    // runs at the payload rate (`stream_rate`).
    #[cfg(target_os = "linux")]
    if let dsd::PlayMode::NativeDsd(cap) = state.stream_mode() {
        let id = device.id().map(|i| i.id().to_string())?;
        let hw = audio::hw_pcm_id_for(&id).ok_or("native DSD needs a hw: device")?;
        let out = crate::alsa_dsd_out::AlsaDsdOutput::start(&hw, cap, cons, viz_prod, Arc::clone(state))
            .map_err(|e| -> Box<dyn std::error::Error> {
                if audio::is_device_busy(e.as_ref()) {
                    Box::new(audio::DeviceBusyError(format!("the output device is busy: another program is using it ({e})")))
                } else {
                    e
                }
            })?;
        state.ring_capacity.store(ring_cap, Ordering::Relaxed);
        return Ok((prod, viz_cons, audio::Output::AlsaDsd(out), stream_rate));
    }

    // `channels` is the DEVICE's channel count, not the ring's. The ring is
    // always stereo; the audio callback fans it out to however many channels
    // the device wants (mono duplicates, >2 leaves the extras silent).
    //
    // Not a hardcoded 2: WASAPI shared mode only accepts the mixer's own
    // format, so on a device whose shared format isn't stereo
    // `IsFormatSupported` returns S_FALSE → "Stream configuration is not
    // supported in shared mode" (cpal 0.18 checks; 0.17's check was a stub).
    // A card's own ALSA device is opened as wide as a surround file needs.
    let width = audio::open_channels(state, channels);
    let config = StreamConfig {
        channels: width,
        sample_rate: stream_rate,
        buffer_size,
    };
    // Float everywhere except on Linux, where a raw hw: device is opened in
    // the integer format that carries the most bits exactly.
    let exclusive = state.exclusive.load(Ordering::Relaxed);
    let (format, bits) = audio::output_format(device, stream_rate, width);
    if exclusive && cfg!(target_os = "linux") {
        state.output_bits.store(bits, Ordering::Relaxed);
        if bits == 16 {
            // cpal cannot open packed 24-bit (S24_3LE), so a DAC offering only
            // that and 16-bit is left with 16: say so rather than truncate
            // 24-bit files in silence.
            if let Ok(mut n) = state.decode_notice.lock() {
                *n = Some("device accepts only 16-bit here — 24-bit files are rounded to 16".to_string());
            }
        }
    }
    let stream = match build_stream(device, &config, format, cons, viz_prod, Arc::clone(state)) {
        Ok(s) => s,
        // A busy device (another program — usually PipeWire or PulseAudio —
        // holds the ALSA hw: device) cannot be fixed by a fallback config: say
        // what is wrong and what to do instead.
        Err(e) if audio::is_device_busy(e.as_ref()) => {
            return Err(Box::new(audio::DeviceBusyError(format!(
                "the output device is busy: another program is using it (on Linux usually \
                 PipeWire or PulseAudio holding the card). Exclusive mode needs the card to \
                 itself — use a card no sound server is using, or free it first ({e})"
            ))));
        }
        // ALSA lists its channel counts and its rates apart: not every pair
        // opens (6 channels at 96 kHz on a USB card). Folded to stereo then,
        // on this device for good.
        Err(e) if width != channels => {
            if let Ok(mut w) = state.device_widths.lock() {
                w.clear();
            }
            state.set_ring(&channels::STEREO);
            if let Ok(mut n) = state.decode_notice.lock() {
                *n = Some(format!("the device refused {width} channels at {stream_rate} Hz ({e}): stereo"));
            }
            return rebuild_stream(device, stream_rate, channels, buffer_size, state);
        }
        Err(e) => {
            // Last resort: take the device's default config verbatim. Rebuilds
            // the rings because the rate may differ from what we asked for.
            //
            // Surfaced in the status line rather than swallowed: if this fires,
            // the config we derived from the device was wrong, and we want to
            // hear about it instead of silently running on different settings.
            let fallback = device.default_output_config()?;
            let note = format!(
                "audio config {}ch/{}Hz rejected ({}) — fell back to {}ch/{}Hz",
                channels, stream_rate, e, fallback.channels(), fallback.sample_rate()
            );
            // On the status line, held for seconds (decode_notice). Not on
            // stderr: this also runs during playback (recovery, rate
            // switches), where stderr lands on top of the frame. Not
            // decode_error either: that one is shown as "Skip: …".
            if let Ok(mut n) = state.decode_notice.lock() {
                *n = Some(note);
            }
            if fallback.channels() == channels && fallback.sample_rate() == stream_rate {
                return Err(e);
            }
            let rate = fallback.sample_rate();
            let ring_cap = state::ring_capacity(rate, state.ring_channels.load(Ordering::Relaxed).max(2));
            state.output_rate.store(rate as u64, Ordering::Relaxed);
            let (p, c) = RingBuffer::<f32>::new(ring_cap);
            let (vp, vc) = RingBuffer::<f32>::new(state::viz_capacity_for(rate));
            let cfg = StreamConfig {
                channels: fallback.channels(),
                sample_rate: rate,
                buffer_size: cpal::BufferSize::Default,
            };
            let (format, _) = audio::output_format(device, rate, cfg.channels);
            let s = build_stream(device, &cfg, format, c, vp, Arc::clone(state))?;
            state.ring_capacity.store(ring_cap, Ordering::Relaxed);
            return Ok((p, vc, audio::Output::Cpal(s), rate));
        }
    };
    state.ring_capacity.store(ring_cap, Ordering::Relaxed);
    Ok((prod, viz_cons, audio::Output::Cpal(stream), stream_rate))
}

/// Linux (glibc): large buffers always get their own mapping, so freeing
/// one gives the memory back. By default glibc raises that size limit each
/// time such a block is freed (up to 32 MB): after a big ring (native DSD) was
/// freed, every smaller ring came from the heap, which keeps what it held —
/// the process grew with each track and never shrank. A fixed limit turns
/// that adjustment off.
fn pin_large_allocations() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
        }
        const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
        // SAFETY: a plain glibc call, made before any other thread exists.
        unsafe {
            mallopt(M_MMAP_THRESHOLD, 256 * 1024);
        }
    }
}

/// Hand memory freed after a big job back to the system. glibc keeps what a
/// thread frees in that thread's arena: a server listing parses on 4 threads,
/// and on Linux the process stayed ~25 MB larger than on Windows after it.
pub(crate) fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: a plain glibc call; it locks each arena itself.
        unsafe {
            malloc_trim(0);
        }
    }
}

/// Errors that end startup are printed plainly (`keet: No audio files
/// found`) with exit code 1 — returned from `main` they came out in Debug
/// form, quotes and all.
fn main() {
    pin_large_allocations();
    if let Err(e) = run() {
        // It can quote a file's name or a server's answer: an escape sequence
        // in one would run.
        eprintln!("keet: {}", ansi::sanitize_display(&e.to_string()));
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Ensure terminal is in normal mode (cleanup from previous crashed runs)
    let _ = terminal::disable_raw_mode();
    // On Windows, legacy conhost/cmd.exe don't enable VT processing by default, which
    // would leave the entire TUI as raw escape codes. supports_ansi() has the side
    // effect of calling SetConsoleMode with ENABLE_VIRTUAL_TERMINAL_PROCESSING.
    #[cfg(target_os = "windows")]
    {
        let _ = crossterm::ansi_support::supports_ansi();
    }

    install_panic_hook();
    #[cfg(target_os = "linux")]
    audio::trace_alsa_messages();
    // Server covers are kept for one run: a crash's leftovers go now.
    if let Some(dir) = cover::session_covers_dir() {
        cover::clear_session_covers(&dir);
    }

    let args: Vec<std::ffi::OsString> = env::args_os().collect();

    let opts = match cli::parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            eprintln!("Run with --help for usage information");
            std::process::exit(1);
        }
    };

    if opts.help {
        cli::print_help();
        return Ok(());
    }
    if opts.version {
        println!("keet {}", cli::VERSION);
        return Ok(());
    }
    if opts.whats_new {
        whats_new::print();
        return Ok(());
    }
    if opts.list_devices {
        let host = cpal::default_host();
        audio::list_output_devices(&host, opts.verbose);
        return Ok(());
    }
    // Persistent user preferences (config.json) — applies on every launch.
    // Read before the sources: `home:` is a source only once `home` is a
    // configured server.
    let app_config = config::load();
    crate::track::set_server_names(crate::track::ServerNames::from(&app_config.servers[..]));
    catalog::set_servers(app_config.servers.iter().map(server::Client::new).collect());
    let names = crate::track::server_names();
    if opts.list_servers {
        list_servers(&app_config.servers);
        return Ok(());
    }
    // Not while config.json has a fault that is noticed: a server is then
    // perhaps only missing by a typo, and its list takes a minute to get back.
    if app_config.problems.is_empty() {
        if let Some(lists) = saved_list::Lists::in_config() {
            lists.forget_others(&app_config.servers.iter().map(|s| server::Client::new(s).identity()).collect::<Vec<_>>());
        }
        jellyfin::forget_others(&app_config.servers);
    }
    // Loaded once and reused for the volume/EQ/device restore further down.
    let resume_state_loaded = if opts.resume { load_state() } else { None };
    // Saved sources gone from disk: said on the status line once the UI runs
    // (stderr printed here is wiped by the first frame).
    let mut missing_saved: Vec<String> = Vec::new();
    // Saved server sources whose server is no longer configured.
    let mut gone_servers: Vec<String> = Vec::new();
    // The picker comes up with no session, and when the session's sources are
    // gone or cannot be read (a drive unplugged, a server off): exiting closed
    // a Start menu shortcut's window before the error could be read.
    let mut picked = false;
    // The folder chosen there, with what was typed. The configured theme
    // colours the screen (the session's is restored later, with its other
    // settings). None: quit, a choice and not an error.
    let repeat_typed = if opts.repeat { state::RepeatMode::All } else { state::RepeatMode::Off };
    let pick = |why: Option<String>| {
        let kind = opts.theme
            .or_else(|| app_config.theme.as_deref().and_then(theme::ThemeKind::from_str))
            .unwrap_or(theme::ThemeKind::Classic);
        let why = why.map(|w| ansi::sanitize_display(&format!("Last session: {w}")));
        ui::run_first_launch_picker(kind, why.as_deref())
            .map(|p| (vec![crate::track::Source::from(p)], opts.shuffle, repeat_typed))
    };
    let (mut source_paths, mut shuffle, mut repeat_mode) = if opts.resume {
        let resumed = resume_state_loaded.as_ref().and_then(|rs| {
            let (paths, missing, gone) = saved_sources(&rs.source_paths, &names, |p| p.exists());
            missing_saved = missing;
            gone_servers = gone;
            if paths.is_empty() { return None; }
            let rm = match rs.repeat_mode.as_deref() {
                Some("one") => state::RepeatMode::One,
                Some("all") => state::RepeatMode::All,
                Some("off") => state::RepeatMode::Off,
                _ => if rs.repeat { state::RepeatMode::All } else { state::RepeatMode::Off },
            };
            // Typed --shuffle / --repeat win over the session's.
            let rm = if opts.repeat { state::RepeatMode::All } else { rm };
            Some((paths, rs.shuffle || opts.shuffle, rm))
        });
        match resumed {
            Some(r) => r,
            None => {
                picked = true;
                let missing = std::mem::take(&mut missing_saved).into_iter().map(|p| format!("not found: {p}"));
                let why = missing.chain(std::mem::take(&mut gone_servers)).collect::<Vec<_>>();
                match pick((!why.is_empty()).then(|| why.join("; "))) {
                    Some(chosen) => chosen,
                    None => return Ok(()),
                }
            }
        }
    } else {
        // A path that is not valid UTF-8 cannot spell a server name.
        let sources = opts.sources.iter()
            .map(|p| p.to_str().map_or_else(|| p.clone().into(), |t| crate::track::parse_source(t, &names)))
            .collect::<Vec<crate::track::Source>>();
        (sources, opts.shuffle, repeat_typed)
    };
    let mut ignored = opts.ignored.clone();
    let hq_resampler = opts.hq_resampler;
    let eq_arg = opts.eq.clone();
    let fx_arg = opts.fx.clone();
    let crossfade_secs = opts.crossfade_secs;
    let rg_mode = opts.rg_mode;
    let device_arg: Option<String> = opts.device.clone();
    let exclusive = opts.exclusive;
    // A half-block cover is nothing but colour: with NO_COLOR it would be a
    // slab of identical blocks. Image protocols are pictures, not text colour.
    let cover_enabled = opts.cover
        && !(term::no_color()
            && matches!(cover::detect_protocol(), cover::GraphicsProtocol::HalfBlock));
    let theme_arg: Option<theme::ThemeKind> = opts.theme;
    // DSD conversion settings, before anything decodes (the metadata scan,
    // the producer, the tab panel's onset decode all make DSD decoders).
    dsd::decoder::set_pcm_settings(app_config.dsd_pcm_rate(), app_config.dsd_filter(), app_config.dsd_gain_db());

    let loaded = match load_initial_playlist(&source_paths) {
        Err(why) if opts.resume && !picked => {
            picked = true;
            let Some(chosen) = pick(Some(why.to_string())) else { return Ok(()) };
            (source_paths, shuffle, repeat_mode) = chosen;
            load_initial_playlist(&source_paths)
        }
        loaded => loaded,
    };
    let (mut playlist, skipped_sources, copied_sources) = loaded?;
    let mut resume_at = resume_state_loaded.as_ref().and_then(|rs| resume_start(&playlist, &rs.track_path, &names));
    // Shuffled with the resumed track first: left where the shuffle put it,
    // the tracks before it never played.
    let pre_shuffle_order = shuffle.then(|| playlist::shuffle_from(&mut playlist, resume_at));
    if shuffle {
        resume_at = resume_at.map(|_| 0);
    }
    let state = Arc::new(PlayerState::new());
    state.downmix.store(app_config.downmix.unwrap_or(false), Ordering::Relaxed);
    state.total_tracks.store(playlist.len(), Ordering::Relaxed);

    // Load EQ presets (built-in + custom from ~/.config/keet/eq/)
    let mut eq_presets = eq::builtin_presets();
    eq_presets.extend(eq::load_custom_presets());
    state.eq_preset_count.store(eq_presets.len(), Ordering::Relaxed);

    // Set initial EQ preset from --eq argument
    let eq_arg_index = eq_arg.as_deref().and_then(|n| pick_preset(&mut eq_presets, n, |p| &mut p.name));
    if let Some(idx) = eq_arg_index {
        state.eq_preset_count.store(eq_presets.len(), Ordering::Relaxed);
        state.eq_preset_index.store(idx, Ordering::Relaxed);
    }

    // Load effects presets (built-in + custom from ~/.config/keet/effects/)
    let mut fx_presets = effects::builtin_presets();
    fx_presets.extend(effects::load_custom_presets());
    state.effects_preset_count.store(fx_presets.len(), Ordering::Relaxed);

    let fx_arg_index = fx_arg.as_deref().and_then(|n| pick_preset(&mut fx_presets, n, |p| &mut p.name));
    if let Some(idx) = fx_arg_index {
        state.effects_preset_count.store(fx_presets.len(), Ordering::Relaxed);
        state.effects_preset_index.store(idx, Ordering::Relaxed);
    }

    for (option, wanted, found) in [("--eq", &eq_arg, eq_arg_index), ("--fx", &fx_arg, fx_arg_index)] {
        if let Some(name) = wanted.as_deref().filter(|_| found.is_none()) {
            ignored.push(format!("{option} {name:?} (no such preset, nor a preset file)"));
        }
    }

    state.crossfade_secs.store(crossfade_secs, Ordering::Relaxed);
    state.rg_mode.store(rg_mode.unwrap_or(RgMode::Track) as u8, Ordering::Relaxed);
    state.exclusive.store(exclusive, Ordering::Relaxed);

    // Load crossfeed presets: built-ins plus any custom JSON in the config dir.
    let mut cf_presets = crossfeed::builtin_presets();
    cf_presets.extend(crossfeed::load_custom_presets());
    state.crossfeed_preset_count.store(cf_presets.len(), Ordering::Relaxed);
    let cf_presets = Arc::new(cf_presets);

    // Restore resume state if resuming
    let resume_position = resume_state_loaded
        .as_ref()
        .map_or(0, |rs| apply_resume_state(&state, rs, &eq_presets, &fx_presets, &cf_presets));
    // A folder from the picker does not start at the old session's place.
    // Not in the list any more (a deleted file, a song gone from its
    // server): the list plays from the top, not at the saved position in
    // another track.
    let resume_position = if picked || resume_at.is_none() { 0 } else { resume_position };
    // Resolve the launch theme: --theme flag → config.json default → resumed
    // last-session theme → Classic. The config default applies on every launch
    // (including with explicit source paths), unlike the resume theme.
    let config_theme = app_config.theme.as_deref().and_then(theme::ThemeKind::from_str);
    let resume_theme = resume_state_loaded
        .as_ref()
        .and_then(|rs| rs.theme.as_deref())
        .and_then(theme::ThemeKind::from_str);
    state.set_theme(theme::resolve_theme(theme_arg, config_theme, resume_theme));
    // Classic in truecolor, when config.json asks; set before the first frame.
    let classic_colour_problems = if app_config.classic_use_truecolor {
        let ([hl, warn, err], bad) = app_config.classic_colors.resolve();
        theme::use_classic_truecolor(hl, warn, err);
        bad
    } else {
        Vec::new()
    };

    // Apply remaining config.json defaults. Each overrides the resumed value but
    // yields to an explicit CLI flag for the same setting.
    apply_config(&state, &app_config, rg_mode.is_some(), eq_arg_index.is_some(), &eq_presets, &cf_presets);
    // The Sixel cell size, settled before the first image is sized; a bad
    // value is named with the other config problems.
    let sixel_problem = match config::sixel_cell(app_config.sixel_cell.as_deref()) {
        Ok(cell) => {
            viz::set_sixel_cell(cell);
            None
        }
        Err(e) => {
            viz::set_sixel_cell(None);
            Some(e)
        }
    };
    // An option typed with a resume (`keet --eq Rock`) wins over the saved
    // session, which apply_resume_state just restored over it.
    if resume_state_loaded.is_some() {
        if let Some(idx) = eq_arg_index {
            state.eq_preset_index.store(idx, Ordering::Relaxed);
            state.eq_custom.store(false, Ordering::Relaxed);
        }
        if let Some(idx) = fx_arg_index {
            state.effects_preset_index.store(idx, Ordering::Relaxed);
        }
        if let Some(m) = rg_mode {
            state.rg_mode.store(m as u8, Ordering::Relaxed);
        }
    }

    // Device and exclusive mode from the resumed session, unless typed.
    let mut device_arg = device_arg;
    let mut exclusive = exclusive;
    if opts.resume {
        if let Some(ref rs) = resume_state_loaded {
            if device_arg.is_none() {
                device_arg = rs.device.clone();
            }
            if !exclusive {
                exclusive = rs.exclusive.unwrap_or(false);
            }
        }
    }
    // The resumed value must reach state too: it was stored earlier from the
    // command-line flag only, so a bare `keet` resuming an exclusive session
    // took hog mode (the local) while rate switching, the bit depth and error
    // handling (all reading state) ran as non-exclusive — and the next save
    // wrote exclusive: false, dropping it from the resume for good.
    state.exclusive.store(exclusive, Ordering::Relaxed);

    let eq_presets = Arc::new(eq_presets);
    let fx_presets = Arc::new(fx_presets);

    // Create UI state first so shuffle/repeat have a single home (ui.*). The
    // parsed `shuffle`/`repeat_mode` locals feed it once here and are not read
    // again — every later reader uses ui.shuffle / ui.repeat_mode.
    let metadata_cache = metadata::MetadataCache::new(playlist.len());
    let mut ui = UiState::new(source_paths, std::sync::Arc::clone(&metadata_cache));
    ui.shuffle = shuffle;
    ui.pre_shuffle_order = pre_shuffle_order;
    ui.repeat_mode = repeat_mode;
    ui.hq_resampler = hq_resampler;
    // Startup notices queue (queue_notice): there are several at once, and
    // with set_status_for each replaced the one before.
    if !missing_saved.is_empty() {
        ui.queue_notice(format!("saved source not found: {}", missing_saved.join("; ")), Duration::from_secs(10));
    }
    if !gone_servers.is_empty() {
        ui.queue_notice(format!("skipped {}", gone_servers.join("; ")), Duration::from_secs(10));
    }
    if let Some(note) = skipped_sources {
        ui.queue_notice(note, Duration::from_secs(10));
    }
    // Panels docked at startup; a name that is not a panel is ignored and
    // named, like any other bad value.
    let mut problems = app_config.problems.clone();
    problems.extend(sixel_problem);
    ui.save_lyrics_lrc = app_config.save_lyrics_lrc;
    let (docked, bad) = ui::docked_from_config(app_config.docked.as_deref().unwrap_or_default());
    ui.docked = docked;
    problems.extend(bad);
    problems.extend(unknown_names(&app_config, &eq_presets, &cf_presets));
    if !ignored.is_empty() {
        ui.queue_notice(format!("ignored {}", ignored.join(", ")), Duration::from_secs(8));
    }
    // Unreadable config values: each was skipped on its own (config::parse).
    for adjusted in &app_config.adjusted {
        ui.queue_notice(format!("config.json: {adjusted}"), std::time::Duration::from_secs(8));
    }
    for note in config_notices(&problems, &classic_colour_problems) {
        ui.queue_notice(note, std::time::Duration::from_secs(8));
    }
    if let Some(note) = dop_notice(opts.dop, exclusive) {
        ui.queue_notice(note, std::time::Duration::from_secs(8));
    }
    // Read here whatever is played: an update is news with a folder given too.
    if let Some(note) = whats_new::notice(load_state().as_ref()) {
        ui.queue_notice(note, Duration::from_secs(10));
    }
    state.repeat_mode.store(repeat_mode as u8, Ordering::Relaxed);

    // Audio setup
    let host = cpal::default_host();
    let (mut device, device_warning) = select_device(&host, device_arg.as_deref())?;
    // Exclusive mode on a device that is not here (a named one not found, or
    // last session's exclusive device unplugged) starts in SHARED mode on
    // the default: taking the default exclusively instead was silent on a
    // virtual device (SteelSeries Sonar). No switching back when the device
    // turns up — a change nobody asked for mid-session; the session stays
    // exclusive for the next launch (`exclusive_away`).
    let mut exclusive_away = None;
    if exclusive {
        let saved = resume_state_loaded.as_ref().and_then(|rs| rs.exclusive_device.clone());
        let untyped = opts.resume && opts.device.is_none();
        // The saved exclusive device, found by its key (or, on Windows, the
        // endpoint that replaced it), is THE device to open: not the name
        // match, nor the default — a session saved without --device resumed
        // exclusively on whatever the default had become, a virtual
        // SteelSeries Sonar that plays nothing exclusively.
        let away = match exclusive_start(device_warning.is_some(), untyped, saved, |id| audio::find_by_key(&host, id)) {
            ExclusiveStart::AsSelected => None,
            ExclusiveStart::Saved(found) => {
                device = found;
                None
            }
            ExclusiveStart::Away(id) => Some(id),
        };
        if let Some(id) = away {
            exclusive = false;
            state.exclusive.store(false, Ordering::Relaxed);
            exclusive_away = Some(id);
            let default = device.description().map(|d| d.name().to_string()).unwrap_or_default();
            ui.queue_notice(format!("exclusive-mode device not connected: shared mode on {default}"), std::time::Duration::from_secs(8));
        }
    }
    if let Some(w) = device_warning {
        ui.queue_notice(w, std::time::Duration::from_secs(8));
    }
    // Linux: the card is reserved from the sound server (reserve.rs) before
    // anything opens it — reading a raw hw: device's default config below
    // opens it, and with PipeWire holding the card that failed as "busy"
    // and ended Keet before the reservation was asked for. A device that
    // cannot be exclusive is left as it is: open_startup_output says why.
    let selected = device.clone();
    if exclusive && cfg!(target_os = "linux") {
        match audio::prepare_exclusive_device(&host, &device) {
            Ok(d) => device = d,
            // It plays shared, and may name a card all the same (`iec958:`):
            // unasked for, a card PipeWire has open is "busy".
            Err(_) => audio::claim_card_for(&device),
        }
    } else {
        // Not exclusive, the card a named device plays on is reserved too.
        audio::claim_card_for(&device);
    }
    let current_output_rate = {
        let device_name = device.description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Unknown device".to_string());
        // Device names come from drivers: cleaned like any other outside text.
        ui.device_name = ansi::sanitize_display(&device_name);

        // Fix stale sample rate on Bluetooth devices (CoreAudio can get stuck at wrong rate)
        let bt_rate = fix_bluetooth_sample_rate(&device);
        if let Some(rate) = bt_rate {
            ui.queue_notice(
                format!("Bluetooth device: using its native {rate} Hz"),
                std::time::Duration::from_secs(5),
            );
        }

        let default_rate = device.default_output_config().map(|c| c.sample_rate());
        startup_rate(bt_rate, default_rate, audio::names_card(&device))?
    };

    // OS media transport controls (media keys, AirPods, Bluetooth headphones)
    let media_controls = media_keys::setup(Arc::clone(&state));

    terminal::enable_raw_mode()?;
    // From here on, ANY way out of main — an error returned through `?` (a
    // device busy at startup), a panic on this thread — must hand the terminal
    // back: raw mode left on eats Ctrl+C and echo in the user's shell.
    let _terminal_guard = TerminalGuard;
    // Only now, with every startup check done: a missing source, a busy
    // device or a bad option is reported on the user's own screen, which
    // nothing has touched.
    enter_alternate_screen(&mut io::stdout());
    // Clicks and the wheel (config.json `mouse`, `m` toggles).
    crate::tui::set_mouse(state.mouse.load(Ordering::Relaxed));

    // Hide cursor to prevent flickering
    crate::term::out!("\x1B[?25l");
    crate::term::flush();

    ui.cover_enabled = cover_enabled;
    ui.os_art = media_controls.is_some();
    ui.terminal_resized = false;
    ui.scan_handle = Some(metadata::spawn_metadata_scan(
        playlist.clone(),
        std::sync::Arc::clone(&metadata_cache),
    ));
    // Arm the one-shot artist→album auto-sort for folder sources; it fires once
    // the scan above loads tags (see poll_auto_sort in the main loop).
    arm_auto_sort(&mut ui);
    if !copied_sources.is_empty() {
        ui::update_in_background(&mut ui, &playlist, &copied_sources);
    }

    // Set starting track for resume
    if let Some(idx) = resume_at {
        ui.current = idx;
    }

    // --- Persistent audio setup (created once, reused across all tracks) ---
    // Declared before the stream, so the stream always drops first (see
    // audio::DeviceRestore).
    let mut device_restore = audio::DeviceRestore::default();
    // DoP for this device: --dop, or config.json dop_devices names it.
    let dop_devices = app_config.dop_devices.clone().unwrap_or_default();
    state.dop_device.store(
        opts.dop || dsd::dop_matches(&dop_devices, &device.description().map(|d| d.name().to_string()).unwrap_or_default()),
        Ordering::Relaxed,
    );
    #[cfg(target_os = "windows")]
    crate::asio_out::configure(app_config.asio_devices.clone().unwrap_or_default(), opts.asio);
    let asked_key = audio::device_key(&device);
    let StartupOutput {
        device, note: mut startup_note, out_channels, stream_rate,
        buffer_size, prod, viz_cons, stream: first_stream, refused,
    } = open_startup_output(&host, device, &selected, exclusive, &playlist[ui.current], current_output_rate, &state, &mut device_restore, true)?;

    // Persist resume state off the main thread: serializing + writing JSON on a
    // slow/network $HOME could otherwise stall the UI at every track transition.
    // A single saver thread serializes the writes (so the temp-file rename can't
    // race), and the channel is drained + joined at shutdown so the final save
    // is never lost.
    let (save_tx, save_rx) = std::sync::mpsc::channel::<ResumeState>();
    let saver_handle = thread::spawn(move || {
        while let Ok(rs) = save_rx.recv() {
            save_state(&rs);
        }
    });

    if let Some(note) = startup_note.take() {
        ui.queue_notice(note, Duration::from_secs(10));
    }
    if refused {
        if exclusive {
            exclusive_away = Some(asked_key.unwrap_or_default());
        }
        // It can be another device now (`shared_instead`).
        if let Ok(d) = device.description() {
            ui.device_name = ansi::sanitize_display(d.name());
        }
    }

    let mut player = player::Player::new(player::PlayerSetup {
        stream: first_stream,
        device_restore,
        device,
        prod,
        viz_cons,
        stream_rate,
        out_channels,
        buffer_size,
        host,
        state: Arc::clone(&state),
        ui,
        playlist,
        eq_presets,
        fx_presets,
        cf_presets,
        hq_resampler,
        crossfade_secs,
        device_arg,
        save_tx,
        media_controls,
        resume_position,
        exclusive_away,
        dop_devices,
        dop_flag: opts.dop,
    });
    quit_when_told(&state);
    player.run();

    // Flush any queued resume-state writes before exit.
    player.close_saves();
    let _ = saver_handle.join();

    // The terminal may be gone (closed: `quit_when_told`): no step of the way
    // out may fail on it, and `println!` panics when it cannot write.
    let _ = terminal::disable_raw_mode();

    crate::term::out!("\x1B[?25h");

    // Wipe the whole frame (header + status + viz + playlist/lyrics) and any
    // kitty graphic, leaving only the goodbye line.
    if matches!(cover::detect_protocol(), cover::GraphicsProtocol::Kitty) {
        crate::term::out!("{}{}", cover::kitty_clear_escape(), cover::viz_image_clear_escape());
    }
    crate::term::flush();
    leave_alternate_screen(&mut io::stdout());
    // Nothing was heard (every file unplayable): say why, on the user's own
    // screen. A lone broken file used to open the UI and leave with "Done".
    let exit_code = match player.nothing_played_note() {
        Some(note) => {
            let _ = writeln!(io::stdout(), "keet: nothing could be played — {}", ansi::sanitize_display(&note));
            1
        }
        None => {
            let _ = writeln!(io::stdout(), "✓ Done");
            0
        }
    };

    // Release exclusive mode and restore the DAC's format. Normally already
    // done (and taken) by the quit key, which silences the stream first; this
    // covers the rarer exits, most of which have already dropped the stream.
    player.release_output();
    if let Some(dir) = cover::session_covers_dir() {
        cover::clear_session_covers(&dir);
    }

    // Exit immediately — implicit drops of cpal::Stream (ALSA backend) and
    // souvlaki::MediaControls (D-Bus) can block indefinitely on Linux, hanging
    // the process after the user presses Q.
    std::process::exit(exit_code);
}

/// How startup treats a resumed exclusive session's device.
#[derive(Debug, PartialEq)]
enum ExclusiveStart<D> {
    /// Open the device selected by name, or the default, as it is.
    AsSelected,
    /// Open this one: the saved exclusive device, found by its key (on
    /// Windows, or the endpoint that replaced it).
    Saved(D),
    /// Not here: shared mode on the default, the session still exclusive
    /// for the next launch, with this id (`exclusive_away`).
    Away(String),
}

/// `device_warning`: a device named by `--device` or the session was not
/// found. `untyped`: a resumed session, no `--device` typed. `saved`: its
/// exclusive device's key; `find` looks a key up among the listed devices.
fn exclusive_start<D>(
    device_warning: bool,
    untyped: bool,
    saved: Option<String>,
    find: impl FnOnce(&str) -> Option<D>,
) -> ExclusiveStart<D> {
    if device_warning {
        return ExclusiveStart::Away(saved.unwrap_or_default());
    }
    match saved {
        Some(id) if untyped => match find(&id) {
            Some(d) => ExclusiveStart::Saved(d),
            None => ExclusiveStart::Away(id),
        },
        _ => ExclusiveStart::AsSelected,
    }
}

#[cfg(test)]
mod main_tests {
    use super::*;
    use crate::track::{RemoteTrack, ServerId, ServerNames, Source, Track};

    fn home() -> ServerNames {
        ServerNames(vec!["home".into()])
    }

    #[test]
    fn resume_on_a_removed_server_is_a_skipped_source() {
        let saved = ["gone:".to_string(), "gone:Mix".into(), "/m".into(), "/unplugged".into(), "home:".into()];
        let (sources, missing, notes) = saved_sources(&saved, &home(), |p| p != std::path::Path::new("/unplugged"));
        assert_eq!(sources, [Source::Local("/m".into()), Source::Server(ServerId(0))]);
        assert_eq!(missing, ["/unplugged"]);
        assert_eq!(notes, ["gone: not in config.json", "gone:Mix: not in config.json"]);
    }

    #[test]
    fn resume_on_a_missing_song_starts_at_the_top() {
        let song = |id: &str| Track::Remote(RemoteTrack { server: ServerId(0), id: id.into(), suffix: "flac".into() });
        let playlist = [song("a"), song("b")];
        assert_eq!(resume_start(&playlist, "keet-remote:home:b", &home()), Some(1));
        assert_eq!(resume_start(&playlist, "keet-remote:home:zzz", &home()), None, "not its position in another song");
        assert_eq!(resume_start(&[Track::Local("/a.flac".into())], "/gone.flac", &home()), None);
    }

    /// state.json holds text: a name that is not UTF-8 is saved with its bad
    /// bytes replaced, and compared by its bytes it never matched its own file.
    #[cfg(unix)]
    #[test]
    fn a_track_whose_name_is_not_utf8_is_resumed() {
        use std::os::unix::ffi::OsStrExt;
        let track = |b: &[u8]| Track::Local(std::path::Path::new(std::ffi::OsStr::from_bytes(b)).into());
        let playlist = [track(b"/m/a.mp3"), track(b"/m/caf\xe9.mp3")];
        assert_eq!(resume_start(&playlist, &playlist[1].saved_key(), &home()), Some(1));
    }

    /// The saved path is absolute and without `..`; an M3U's entry is as written.
    #[cfg(windows)]
    #[test]
    fn a_track_listed_through_a_parent_folder_is_resumed() {
        let playlist = [Track::Local(r"D:\Playlists\b.flac".into()), Track::Local(r"D:\Playlists\..\Music\a.flac".into())];
        assert_eq!(resume_start(&playlist, r"D:\Music\a.flac", &home()), Some(1));
    }

    fn saved_session(played: f64, total: f64, current: usize) -> ResumeState {
        let state = state::PlayerState::new();
        for rate in [&state.output_rate, &state.sample_rate] {
            rate.store(1_000, Ordering::Relaxed);
        }
        state.total_samples.store((total * 1_000.0) as _, Ordering::Relaxed);
        state.samples_played.store((played * 1_000.0) as _, Ordering::Relaxed);
        let mut ui = UiState::new(Vec::new(), metadata::MetadataCache::new(1));
        ui.current = current;
        build_resume_state(&ui, &[Track::Local("/a.flac".into())], &state,
            &eq::builtin_presets(), &effects::builtin_presets(), &crossfeed::builtin_presets(), &None)
    }

    /// Resumed at its end, a track plays nothing, and with nothing after it
    /// Keet ended at once — at every launch, a finished album's for good.
    #[test]
    fn a_session_saved_at_a_tracks_end_starts_it_over() {
        assert_eq!(saved_session(200.0, 200.0, 0).position_secs, 0.0);
        assert_eq!(saved_session(199.6, 200.0, 0).position_secs, 0.0, "rounded to 200 when read back");
        assert_eq!(saved_session(120.0, 200.0, 0).position_secs, 120.0);
        assert_eq!(saved_session(120.0, 0.0, 0).position_secs, 120.0, "a length not known");
    }

    /// The line about an update shows once: the session it saves has them.
    #[test]
    fn a_saved_session_has_seen_this_versions_notes() {
        let rs = saved_session(1.0, 200.0, 0);
        assert_eq!(rs.notes_seen.as_deref(), Some(whats_new::latest()));
        assert_eq!(whats_new::notice(Some(&rs)), None);
    }

    #[test]
    fn a_list_played_to_its_end_resumes_at_its_top() {
        let rs = saved_session(120.0, 200.0, 1); // past the last track
        assert_eq!((rs.track_path.as_str(), rs.position_secs), ("", 0.0));
    }

    #[test]
    fn a_resumed_exclusive_session_opens_its_saved_device_not_the_default() {
        // Saved without --device: startup selects the default (Sonar), but
        // the saved key (or the endpoint that replaced it) names the DAC.
        let found = exclusive_start(false, true, Some("wasapi:dac".into()), |k| (k == "wasapi:dac").then_some("Scarlett"));
        assert_eq!(found, ExclusiveStart::Saved("Scarlett"));
        let gone = exclusive_start(false, true, Some("wasapi:gone".into()), |_| None::<&str>);
        assert_eq!(gone, ExclusiveStart::Away("wasapi:gone".into()));
    }

    #[test]
    fn a_typed_or_missing_device_is_not_overruled_by_the_saved_one() {
        let never = |_: &str| -> Option<&str> { panic!("not looked up") };
        assert_eq!(exclusive_start(false, false, Some("wasapi:dac".into()), never), ExclusiveStart::AsSelected, "--device typed");
        assert_eq!(exclusive_start(false, true, None, never), ExclusiveStart::AsSelected, "nothing saved");
        assert_eq!(
            exclusive_start(true, true, Some("wasapi:dac".into()), never),
            ExclusiveStart::Away("wasapi:dac".into()),
            "the named device is not here"
        );
        assert_eq!(exclusive_start(true, false, None, never), ExclusiveStart::Away(String::new()));
    }

    #[test]
    fn the_rate_label_names_asio() {
        let st = PlayerState::new();
        st.output_bits.store(32, Ordering::Relaxed);
        assert_eq!(rate_label(96_000, 96_000, &st), "96000Hz • out 32-bit");
        st.asio_device.store(true, Ordering::Relaxed);
        assert_eq!(rate_label(96_000, 96_000, &st), "96000Hz • ASIO · out 32-bit");
    }

    #[test]
    fn a_bad_classic_colour_is_reported_beside_other_config_problems() {
        let notes = config_notices(&["docked (\"lyric\" is not a panel)".into()], &["highlight"]);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[1].contains("classic_colors.highlight"));
        assert_eq!(config_notices(&[], &[]).len(), 0);
    }

    #[test]
    fn a_lrc_beside_the_track_replaces_embedded_lyrics_only_when_it_differs() {
        let dir = std::env::temp_dir().join(format!("keet-sidecar-worker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("t.flac");
        let answer = |sidecar: &str| {
            std::fs::write(lyrics::sidecar_path(&audio), sidecar).unwrap();
            let mut ui = UiState::new(Vec::new(), metadata::MetadataCache::new(1));
            ui.metadata_cache.set_lyrics_for_test(0, "[00:01.00]hello\n[00:02.00]world");
            spawn_lyrics_worker(&mut ui, audio.clone().into(), None);
            assert!(ui.lyrics().is_some(), "the embedded lyrics show at once");
            ui.lyrics_receiver.take().unwrap().recv_timeout(std::time::Duration::from_secs(5)).unwrap()
        };
        // The same text (CRLF and a trailing newline aside): nothing to do,
        // or the view the user scrolled is reset.
        assert!(matches!(answer("[00:01.00]hello\r\n[00:02.00]world\r\n"), lyrics::LyricsAnswer::Missing));
        assert!(matches!(answer("[00:01.00]other"), lyrics::LyricsAnswer::Found(_, lyrics::LyricsSource::File)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Asked by its id: no title or artist is needed, as LRCLIB needs them.
    #[test]
    fn a_server_songs_lyrics_come_from_the_server() {
        use fake_http::{FakeServer, Resp};
        let _guard = catalog::test_lock();
        let fake = FakeServer::start(|r| {
            let list = if r.query["id"] == "sung" { r#"{"structuredLyrics":[{"synced":true,"line":[{"start":1500,"value":"hello"}]}]}"# } else { "{}" };
            Resp::ok(format!(r#"{{"subsonic-response":{{"status":"ok","lyricsList":{list}}}}}"#))
        });
        catalog::set_servers(vec![server::Client::new(&config::ServerConfig { name: "home".into(), url: fake.url(), ..Default::default() })]);
        let answer = |id: &str| {
            let track = catalog::track_of(track::ServerId(0), &server::Song { id: id.into(), ..Default::default() });
            let mut ui = UiState::new(Vec::new(), metadata::MetadataCache::new(1));
            spawn_lyrics_worker(&mut ui, track, None);
            ui.lyrics_receiver.take().unwrap().recv_timeout(std::time::Duration::from_secs(5)).unwrap()
        };
        assert!(matches!(answer("sung"), lyrics::LyricsAnswer::Found(lyrics::Lyrics::Synced(_), lyrics::LyricsSource::Server)));
        assert!(matches!(answer("silent"), lyrics::LyricsAnswer::Missing));
    }

    /// Every lyrics the panel shows for a song whose server has untimed ones.
    #[test]
    fn a_servers_untimed_lyrics_show_until_lrclib_has_timed_ones() {
        use fake_http::{FakeServer, Resp};
        use lyrics::LyricsSource::{Lrclib, Server};
        let _guard = catalog::test_lock();
        let fake = FakeServer::start(|_| {
            Resp::ok(r#"{"subsonic-response":{"status":"ok","lyricsList":{"structuredLyrics":[{"synced":false,"line":[{"value":"hello"}]}]}}}"#.to_string())
        });
        catalog::set_servers(vec![server::Client::new(&config::ServerConfig { name: "home".into(), url: fake.url(), ..Default::default() })]);
        let song = server::Song { id: "a".into(), title: Some("T".into()), artist: Some("A".into()), ..Default::default() };
        let track = catalog::track_of(track::ServerId(0), &song);
        catalog::add_songs(track::ServerId(0), vec![song]);
        let shown = |lrclib: Option<&str>| {
            let mut ui = UiState::new(Vec::new(), metadata::MetadataCache::new(1));
            metadata::spawn_metadata_scan(vec![track.clone()], ui.metadata_cache.clone()).join().unwrap();
            // Known already, so nothing is asked of the real one.
            ui.lyrics_lookups.remember("A\0T\x000".into(), lrclib.map(str::to_string));
            spawn_lyrics_worker(&mut ui, track.clone(), None);
            let mut shown = Vec::new();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while ui.lyrics_receiver.is_some() {
                assert!(std::time::Instant::now() < until, "the lookup never ended");
                ui.poll_lyrics();
                let now = ui.lyrics().map(|l| l.is_synced()).zip(ui.lyrics_source);
                if now != shown.last().copied() {
                    shown.extend(now);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(ui.lyrics_unavailable.is_none());
            shown
        };
        assert_eq!(shown(Some("[00:01.00]hello")), [(false, Server), (true, Lrclib)]);
        assert_eq!(shown(Some("hello")), [(false, Server)], "LRCLIB's untimed ones are no better");
        assert_eq!(shown(None), [(false, Server)]);
    }

    /// As `o` opens it, and as it is on the server.
    #[test]
    fn a_server_playlist_starts_with_its_repeated_songs() {
        use fake_http::{FakeServer, Resp};
        let _guard = catalog::test_lock();
        let fake = FakeServer::start(|r| {
            let song = |id: &str| format!(r#"{{"id":"{id}","title":"T","suffix":"flac"}}"#);
            let answer = if r.path == "/rest/getPlaylists" { r#""playlists":{"playlist":[{"id":"p","name":"Mix"}]}"#.to_string() }
                else { format!(r#""playlist":{{"id":"p","entry":[{},{},{}]}}"#, song("a"), song("b"), song("a")) };
            Resp::ok(format!(r#"{{"subsonic-response":{{"status":"ok",{answer}}}}}"#))
        });
        catalog::set_servers(vec![server::Client::new(&config::ServerConfig { name: "home".into(), url: fake.url(), ..Default::default() })]);
        let mix = track::Source::ServerPlaylist(track::ServerId(0), "Mix".into());
        assert_eq!(load_initial_playlist(std::slice::from_ref(&mix)).unwrap().0.len(), 3);
    }

    #[test]
    fn embedded_lyrics_call_off_the_last_tracks_lookup() {
        let mut ui = UiState::new(Vec::new(), metadata::MetadataCache::new(2));
        ui.metadata_cache.set_lyrics_for_test(1, "[00:01.00]hello");
        // Track 0's lookup is out (waiting out a 429, say)...
        let before = ui.lyrics_gen.load(Ordering::Relaxed);
        // ...and the next track has its own lyrics.
        ui.current = 1;
        spawn_lyrics_worker(&mut ui, std::path::PathBuf::from("/b.flac").into(), None);
        assert!(ui.lyrics().is_some(), "the embedded lyrics show");
        assert_ne!(ui.lyrics_gen.load(Ordering::Relaxed), before, "the old lookup is no longer current");
    }

    #[test]
    fn hifi_shows_its_vu_meter_without_rewriting_the_setting() {
        // `"viz": "none"` with HiFi: the meter shows and is fed, and the
        // setting stays none (rewritten to the VU meter, it followed the
        // user to Classic, and Shift+W saved it).
        let state = PlayerState::new();
        state.set_theme(theme::ThemeKind::HiFi);
        let config = config::Config { viz: Some("none".into()), ..Default::default() };
        apply_config(&state, &config, false, false, &[], &[]);
        assert_eq!(state.viz_mode(), state::VizMode::None, "the setting as configured");
        assert_eq!(state.shown_viz(), state::VizMode::VuMeter, "what HiFi shows");
        state.set_theme(theme::ThemeKind::Classic);
        assert_eq!(state.shown_viz(), state::VizMode::None, "and back in Classic, none");
        // Entering HiFi with none set leaves it set too.
        state.set_theme(theme::ThemeKind::HiFi);
        assert_eq!(state.viz_mode(), state::VizMode::None);
    }

    /// Only a damaged state.json holds such a value; 5000 played as noise.
    #[test]
    fn a_saved_volume_stays_within_what_the_keys_allow() {
        let state = PlayerState::new();
        let rs: ResumeState = serde_json::from_str(r#"{"volume": 5000}"#).unwrap();
        apply_resume_state(&state, &rs, &[], &[], &[]);
        assert_eq!(state.volume.load(Ordering::Relaxed), state::MAX_VOLUME);
    }

    #[test]
    fn a_name_in_config_json_that_means_nothing_is_said() {
        let (eq, cf) = (eq::builtin_presets(), crossfeed::builtin_presets());
        let named = |[theme, viz, viz_style, vu_meter, rg_mode, eq_name, crossfeed]: [&str; 7]| {
            let some = |s: &str| Some(s.to_string());
            let c = config::Config {
                theme: some(theme), viz: some(viz), viz_style: some(viz_style), vu_meter: some(vu_meter),
                rg_mode: some(rg_mode), eq: some(eq_name), crossfeed: some(crossfeed), ..Default::default()
            };
            unknown_names(&c, &eq, &cf).iter().map(|n| n.split(' ').next().unwrap().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(named(["hi-fi", "spectrun", "dot", "k15", "albun", "Nope", "loud"]),
            ["theme", "viz", "viz_style", "vu_meter", "rg_mode", "eq", "crossfeed"]);
        let preset = eq[1].name.to_uppercase();
        assert!(named(["hifi", "polar", "bars", "k14", "album", &preset, "LIGHT"]).is_empty());
        assert!(unknown_names(&config::Config::default(), &eq, &cf).is_empty());
    }

    #[test]
    fn the_alternate_screen_turns_bracketed_paste_on_and_off() {
        // On every platform: on Windows `input::read` rebuilds the paste
        // from its markers (without them a drop was typed as commands).
        assert!(ALT_SCREEN_ENTER.starts_with("\x1B[?1049h") && ALT_SCREEN_ENTER.contains("\x1B[?2004h"));
        assert!(ALT_SCREEN_LEAVE.contains("\x1B[?2004l") && ALT_SCREEN_LEAVE.ends_with("\x1B[?1049l"));
    }

    #[test]
    fn output_retries_back_off_to_eight_seconds() {
        let secs: Vec<u64> = (0..6).map(|n| recovery_backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 8, 8]);
    }

    /// A stdout whose every write fails, like the read end of a pipe that the
    /// other process already closed (`keet --help | head`).
    struct DeadPipe;

    impl Write for DeadPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
    }

    #[test]
    fn restore_cursor_survives_a_dead_stdout() {
        // The panic hook calls this. `print!` panics when the write fails, so
        // on a closed pipe the original panic triggered a SECOND panic here —
        // and a panic while panicking aborts the process instead of exiting.
        // This must return normally no matter what stdout does.
        restore_cursor(&mut DeadPipe);
    }

    #[test]
    fn eq_and_fx_flags_take_a_preset_name_or_a_json_file() {
        let mut presets = eq::builtin_presets();
        let n = presets.len();
        let bass = presets.iter().position(|p| p.name == "Bass Boost").unwrap();
        assert_eq!(pick_preset(&mut presets, "bass BOOST", |p| &mut p.name), Some(bass), "any case");
        let file = std::env::temp_dir().join(format!("keet_pick_{}.json", std::process::id()));
        std::fs::write(&file, r#"{"name":"Mine","gains":[1,2,3,4,5,6,7,8,9,10]}"#).unwrap();
        let got = pick_preset(&mut presets, file.to_str().unwrap(), |p| &mut p.name);
        let _ = std::fs::remove_file(&file);
        assert_eq!(got, Some(n), "a file joins the list");
        assert_eq!(presets[n].name, "Mine");
        assert_eq!(pick_preset(&mut presets, "no-such-preset", |p| &mut p.name), None);
        // A name from a file is shown on screen: control characters go.
        let file = std::env::temp_dir().join(format!("keet_pick_esc_{}.json", std::process::id()));
        std::fs::write(&file, "{\"name\":\"Bad\\u001b[2Jname\",\"gains\":[0]}").unwrap();
        let got = pick_preset(&mut presets, file.to_str().unwrap(), |p| &mut p.name).unwrap();
        let _ = std::fs::remove_file(&file);
        assert!(!presets[got].name.contains('\x1B'), "{:?}", presets[got].name);
    }

    #[test]
    fn restore_cursor_emits_the_show_cursor_sequence() {
        let mut buf: Vec<u8> = Vec::new();
        restore_cursor(&mut buf);
        assert_eq!(buf, b"\x1B[?25h");
    }

    #[test]
    fn closed_pipe_panics_are_not_logged_as_crashes() {
        // Now that the hook survives a dead stdout it actually reaches the
        // logging step, so ordinary piping must not accumulate crash.log noise.
        assert!(!should_log_crash(
            "panicked at 'failed printing to stdout: Broken pipe (os error 32)'"
        ));
        assert!(!should_log_crash("failed printing to stdout: The pipe has been ended. (os error 109)"));
        // Real crashes still get logged.
        assert!(should_log_crash("panicked at 'index out of bounds: len is 3'"));
        assert!(should_log_crash("called `Option::unwrap()` on a `None` value"));
    }

    #[test]
    fn a_refused_device_is_said_within_a_small_window() {
        let long = "x".repeat(300);
        let (dac, out) = ("FIIO KA17, USB Audio", "Default Audio Device");
        assert_eq!(refused_note(true, dac, out, true, &long), "exclusive mode failed (device busy): shared mode on Default Audio Device");
        assert_eq!(refused_note(false, dac, out, true, &long), "FIIO KA17, USB Audio is busy: playing on Default Audio Device");
        // Any other reason comes last, where the window may cut it.
        assert!(refused_note(true, dac, out, false, &long).starts_with("exclusive mode failed: shared mode on Default Audio Device ("));
        assert!(refused_note(false, dac, out, false, &long).starts_with("FIIO KA17, USB Audio did not open: playing on Default Audio Device ("));
    }

    #[test]
    fn a_busy_card_does_not_end_startup() {
        // An ALSA card: on to `open_startup_output`, which plays on the default.
        assert_eq!(startup_rate(None, Err("busy"), true), Ok(48_000));
        // Any other device: there is nothing to go to, and Keet says so.
        assert_eq!(startup_rate(None, Err("busy"), false), Err("busy"));
        assert_eq!(startup_rate(None, Ok::<_, &str>(44_100), true), Ok(44_100));
        assert_eq!(startup_rate(Some(48_000), Ok::<_, &str>(16_000), false), Ok(48_000));
    }

    /// The default output on the card just given back is gone for a moment:
    /// Keet ended on the first failure.
    #[test]
    fn an_output_that_comes_back_is_waited_for() {
        let mut tries = 0;
        let mut back_on = |n: i32, wait| {
            tries = 0;
            let out = retry_for(wait, || {
                tries += 1;
                if tries >= n { Ok(tries) } else { Err("not available") }
            });
            (out, tries)
        };
        assert_eq!(back_on(3, Duration::from_secs(60)), (Ok(3), 3));
        assert_eq!(back_on(1, Duration::ZERO), (Ok(1), 1));
        assert_eq!(back_on(2, Duration::ZERO), (Err("not available"), 1));
        assert_eq!(back_on(i32::MAX, Duration::from_millis(150)).0, Err("not available"));
    }

    #[test]
    fn dop_without_exclusive_is_said() {
        assert_eq!(dop_notice(true, false).as_deref(), Some("--dop needs --exclusive"));
        assert_eq!(dop_notice(true, true), None);
        assert_eq!(dop_notice(false, false), None);
    }
}
