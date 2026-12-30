# Keet

A high-performance, low-CPU terminal audio player with real-time spectrum visualization, an interactive parametric EQ, synced lyrics, and switchable themes.

## Features

- **Switchable themes**: Three UI themes — **Classic** (the terminal's own colours, or truecolor ones of your choice), **Minimal** (warm-cyan editorial), **Hi-Fi** (an amber hi-fi stack: transport, peak meters, graphic EQ and tape-deck playlist, one unit above the other) — cycled at runtime with `T`, with a launch default via `--theme` or `~/.config/keet/config.json`. Every screen (Player, Playlist, Lyrics, EQ) is themed
- **Multi-format support**: MP3, FLAC, WAV, OGG, AAC/M4A, ALAC, AIFF — decoded by symphonia 0.6 with SIMD enabled — and DSD (DSF, DFF)
- **DSD**: native in exclusive mode, bit-perfect — on Linux in ALSA's own DSD formats when the DAC's driver offers them (no setup), on Windows through the DAC's ASIO driver (`asio_devices`), else over DoP for a DAC you name in `config.json` `dop_devices` (or `--dop` for one run); everywhere else converted to PCM (`dsd_filter`, `dsd_pcm_rate`, `dsd_gain_db`), gapless across tracks
- **Any channel layout**: mono, stereo, quad, 5.1 and 7.1 sources all play correctly. On an output with the channels (a 5.1/7.1 system, a virtual surround headset), surround plays discrete, each channel to its own speaker, routed by position; on a stereo output it is downmixed (ITU-style: centre at -3 dB into both sides, LFE dropped). On Linux, name the card itself to get discrete surround (`--device hw:…`, see `--list-devices`): PipeWire and PulseAudio do not say how many speakers they play to, so through them surround is downmixed. The track info says which: `5.1 → 5.1` or `5.1 → stereo`. EQ, ReplayGain, balance and the limiter work on every channel; crossfeed and the effects are stereo-only
- **Low CPU usage**: <0.5% total system CPU (release mode)
- **64-bit filter math**: EQ and crossfeed biquads run in f64 internally. f32 coefficients disintegrate at low centre frequencies — a 20 Hz Q=10 +12 dB band at 192 kHz lands at +2.4 dB in f32 and +12.0 dB in f64
- **Synced lyrics**: `.lrc` files beside the tracks, embedded lyrics, a music server's lyrics, and automatic fetching from LRCLIB (~3M songs, optionally saved beside the track), with an adjustable sync offset kept per track
- **10-band parametric EQ**: A full-screen interactive editor (`E`) — every band has filter type (peak / shelves / cuts), frequency, Q, and gain, adjusted live; starts out as a classic ISO-centre graphic EQ; built-in preset shapes (Flat, Bass Boost, Treble Boost, Vocal, Loudness) + custom JSON presets, including AutoEq-style parametric headphone corrections
- **Audio effects**: Reverb, chorus, delay with built-in environment presets + custom JSON presets
- **Gapless playback**: Sample-accurate track transitions with continuous audio stream
- **ReplayGain**: Loudness normalization with peak-based clipping prevention (`--rg-mode track|album|off`)
- **Crossfade**: Smooth equal-power crossfade between tracks, up to 30 seconds (`--crossfade`)
- **Pre/post-fader metering**: Toggle between raw signal and volume-adjusted visualization
- **Media controls**: AirPods stalk controls, Bluetooth headphone buttons, keyboard media keys, OS seek bar / skip-by seeking, and the album art in the OS's now-playing widget (macOS/Windows/Linux)
- **Real-time visualizations**: VU meter, horizontal/vertical spectrum, oscilloscope, lissajous (vector scope), polar spectrum (each channel's bands round a circle), spectrogram, a high-resolution pixel-image analysis spectrogram (Kitty graphics / Sixel), a galaxy that moves with the music, and cymatics (Chladni sand patterns of the dominant frequency) — toggleable bars/dots styles
- **Album cover art**: Auto-decoded from embedded tags or sidecar files. For a track with neither, Keet asks Apple's iTunes Search API, which receives the artist and album names (`--no-cover` turns covers off, this lookup included). Rendered via Kitty / iTerm2 / Sixel graphics protocols, with truecolor half-block fallback (used automatically for WezTerm on Windows, where ConPTY drops Kitty graphics)
- **Metadata display**: Reads artist/title/album/track number from ID3, Vorbis, and MP4 tags
- **Format-colored icons**: File type indicated by icon color (green=MP3, cyan=FLAC, yellow=WAV, etc.)
- **Output device selection**: `--device` selects by name, `--list-devices` enumerates. If the device you named is unplugged, Keet plays on the default output and goes back to it once it is there again
- **Exclusive mode**: Per-track sample rate matching and bit-perfect playback on macOS (hog mode), Linux (ALSA `hw:`) and Windows (WASAPI exclusive or ASIO) (`--exclusive`; see [Exclusive Mode, DoP and ASIO](#exclusive-mode-dop-and-asio))
- **Headphone crossfeed**: Meier-style frequency-dependent crossfeed — three built-in presets plus custom JSON presets controlling level, corner frequency and interaural delay
- **Balance control**: Stereo balance with `[`/`]` keys (5% steps, -100 to +100)
- **Clipping indicator**: Persistent dot that turns red when signal exceeds 0dBFS, with peak safety limiter
- **Smart audio processing**: Automatic sample rate switching (macOS), Bluetooth detection, conditional resampling, seamless device switching
- **Volume control**: Adjustable 0-150% with per-sample gain
- **Floating and docked panels**: The playlist (`L`), the lyrics (`Y`) and the guitar tab (`G`) float over the running player, or dock into its layout with `K` (`Shift+K` closes a docked one); Hi-Fi docks the playlist by itself when the window has room under its EQ
- **Guitar tabs**: A tab panel (`G`) draws the guitar or bass part of a Guitar Pro 7/8 file beside the track and scrolls it with the song, following the recording's beat once you mark bar 1; bar loops for practice
- **Music servers**: plays a Jellyfin or a Subsonic / OpenSubsonic server (Navidrome, Gonic, Airsonic, Ampache …) or one of its playlists as a source, with the same gapless playback, DSP chain and bit-perfect output as local files; covers, lyrics and play counts come from the server (see [Music Servers](#music-servers-subsonic-jellyfin))
- **Playlist and library tree**: The playlist (`L`) has a flat track list *and* an artist → album → track **tree** (`Tab` to switch) with live filtering (`/`), play-node (`Enter` plays a track / album / artist), and remove; folder sources auto-sort into artist → album order once tags load (when not shuffling; files you list keep your order)
- **Playlist features**: Shuffle (toggling off restores the previous order — M3U order survives), repeat (all/one), recursive folder scanning, playlist view with search/sort/track durations/album column, page navigation (Home/End/PgUp/PgDn + vim `g`/`G`/Ctrl+U/D), tag-based sort (artist → album → disc → track), play queue (enqueue tracks after current), M3U import/export, folder rescan, multiple source paths with deduplication
- **Resume playback**: Save and restore last session (track, position, volume, EQ — including an edited Custom parametric EQ, effects, crossfeed, balance, theme, device, exclusive) automatically: at every track, every 30 seconds while playing, on quitting and when the window is closed
- **HQ resampler mode**: Optional `--quality` flag for audiophile-grade resampling
- **Resilient playback**: Skips missing/corrupt files with a status message, recovers from device disconnection (including USB DAC unplug)
- **Mouse support**: Click or drag the progress bar to seek, click rows, key hints, tabs, EQ bands and presets, double-click to play, click / right-click the visualization to switch it, scroll with the wheel (`M` toggles it)
- **Terminal-safe UI**: Output adapts to terminal width, handles terminal resize gracefully
- **Process stats**: Lightweight CPU/memory monitoring via direct platform syscalls (toggle with `I`)

## Installation

**Windows** ([winget](https://learn.microsoft.com/windows/package-manager/)):

```powershell
winget install amsdias.Keet
```

Or the `.msi` from the [releases page](https://github.com/amsdias/Keet/releases) (from 2.1.0). It installs for your user only (no admin prompt), puts `keet` on your PATH and adds Keet to the Start menu. The Start menu entry is also what lets Windows's media controls show Keet by name rather than "Unknown app". Uninstalling removes all three.

**macOS and Linux** ([Homebrew](https://brew.sh)):

```bash
brew install amsdias/tap/keet-player
```

**With Cargo**, from [crates.io](https://crates.io/crates/keet) (a stable Rust toolchain from [rustup.rs](https://rustup.rs)):

```bash
cargo install keet
```

On Linux/WSL, building needs the ALSA, D-Bus and OpenSSL headers first (see [Building](#building)):

```bash
sudo apt install pkg-config libasound2-dev libdbus-1-dev libssl-dev
```

Every package installs the same `keet` command. The packages are named `keet-player` where `keet` is already taken by an unrelated chat app. Ready-made binaries for every platform are also on the [releases page](https://github.com/amsdias/Keet/releases).

After an update, Keet says so on its status line: `N` shows what's new. The same notes are in [CHANGELOG.md](CHANGELOG.md).

**From a clone of this repository:**

```bash
git clone https://github.com/amsdias/Keet.git
cd Keet
cargo install --path .
```

That puts a release-optimized `keet` on your `PATH` (in `~/.cargo/bin`), so you can run it from anywhere:

```bash
keet ~/Music/
```

To update later, `git pull` and re-run `cargo install --path .`. To remove it, `cargo uninstall keet`. Prefer not to install system-wide? `cargo build --release` leaves the binary at `target/release/keet`.

## Quick Start

```bash
# Play a single file
cargo run --release -- song.flac

# Play a folder (recursive)
cargo run --release -- ~/Music/

# Multiple folders
cargo run --release -- ~/Music/Jazz ~/Music/Rock

# Mix M3U playlist with a folder
keet ~/Music/favorites.m3u ~/Music/NewAlbum

# Multiple files and folders (duplicates removed automatically)
keet song.flac ~/Music/Jazz ~/Music/Rock

# With shuffle, repeat, and HQ resampler
cargo run --release -- ~/Music/ --shuffle --repeat --quality

# Start with Bass Boost EQ
cargo run --release -- ~/Music/ --eq "Bass Boost"

# Launch in the Hi-Fi theme (or set a permanent default in config.json)
cargo run --release -- ~/Music/ --theme hifi

# With Concert Hall reverb and 3-second crossfade
cargo run --release -- ~/Music/ --fx "Concert Hall" --crossfade 3

# List available output devices
keet --list-devices

# Play on a specific device with exclusive mode
keet ~/Music/ --device "USB Audio DAC" --exclusive

# DSD natively over DoP, on a DAC that takes it (try it at a low volume first:
# a DAC that does not take DoP plays a steady hiss)
keet ~/Music/DSD --device "FIIO KA17" --exclusive --dop

# On Linux, a DAC whose driver lists DSD formats (cat /proc/asound/card*/stream0)
# plays DSD natively in exclusive mode, no --dop needed
keet ~/Music/DSD --device "FIIO KA17" --exclusive

# On Windows, exclusive mode through the DAC's ASIO driver: rate switching where
# WASAPI exclusive cannot, and native DSD (keet --list-devices names the drivers)
keet ~/Music/DSD --device "FIIO KA17" --exclusive --asio

# Resume last session (no files or folders; options given win over the saved ones).
# With no session yet, a welcome screen asks for a folder: pick it in the system
# dialog, or type, paste or drop its path
keet
keet --theme hifi

# Play an M3U playlist
keet ~/Music/favorites.m3u
```

**Note**: Release mode (`--release`) is required for acceptable performance.

## Exclusive Mode, DoP and ASIO

All three flags matter only in exclusive mode. Without `--exclusive`, Keet plays shared through the system mixer, every DSD file is converted to PCM, and `--dop` and `--asio` do nothing. For a DSD track, Keet takes the first of these that works: native DSD, then DoP, then conversion to PCM.

### Which to use

- **Bit-perfect PCM:** `--exclusive` on any system.
- **DSD on Linux:** `--exclusive` alone first; add `--dop` only if the track info does not say `native DSD (ALSA)`.
- **DSD on Windows:** `--exclusive --asio` if the DAC has an ASIO driver (`keet --list-devices` lists them), else `--exclusive --dop`.
- **A Focusrite or other rate-locked interface on Windows:** `--exclusive --asio`.

In detail, per system:

### macOS

| You run | What you get |
|---|---|
| `--exclusive` | Hog mode on the chosen device, the rate switched per track, and the DAC set to its highest bit depth: bit-perfect PCM. DSD is converted to PCM (CoreAudio has no native DSD) |
| `--exclusive --dop` | The same, plus DSD over DoP to a DAC that takes it: stereo, at a DoP rate the DAC offers (DSD256 needs 705.6 kHz), with at least 24 bits |
| `--asio` | No effect (Windows only) |

### Linux

| You run | What you get |
|---|---|
| `--exclusive` | The card's raw `hw:` device, reserved from PipeWire/PulseAudio, the rate switched per track, and the integer format with the most bits. **Native DSD needs no flag**: it is used whenever the DAC's ALSA driver lists DSD formats. Needs a `--device` that names a card; `default` or `pipewire` falls back to shared mode with a notice |
| `--exclusive --dop` | For a DAC whose ALSA driver lists no native DSD formats but takes DoP. Where the driver does list them, native wins |
| `--asio` | No effect |

### Windows

| You run | What you get |
|---|---|
| `--exclusive` | WASAPI exclusive. The rate switches per track where the driver allows it (a FiiO KA17 does); drivers that lock the rate (Focusrite, NVIDIA HDMI) stay at their control-panel rate, with a notice. DSD is converted to PCM (WASAPI has no native DSD) |
| `--exclusive --dop` | DoP over WASAPI exclusive, up to the highest rate the DAC takes: on a DAC that takes 768 kHz, up to DSD256; DSD512 is converted |
| `--exclusive --asio` | Playback through the DAC's ASIO driver: rate switching even on drivers that lock WASAPI exclusive, and native DSD at every rate the driver offers (DSD512 on a FiiO KA17). A missing or refusing driver falls back to WASAPI exclusive, with a notice |
| `--exclusive --asio --dop` | Only for a driver that does PCM over ASIO but not native DSD: DoP then goes through ASIO |

Some ASIO drivers mix Windows sounds in with the ASIO stream (Focusrite's does), so "exclusive" does not silence other apps on those interfaces; Keet's stream is still untouched. Focusrite's driver also re-creates the interface's Windows device when the rate changes, and Windows may then move apps that follow the default output (a browser) onto or off it: give such an app its own output in Windows' volume mixer.

`--exclusive` is saved with the session, so a bare `keet` keeps it. `--dop` and `--asio` apply to one run only; to set them for good per device, name the device in `config.json` `dop_devices` and `asio_devices` — better than the flags when you switch DACs, since they apply only to the devices they name. Sending DoP to a DAC that does not take it plays a steady hiss, so try `--dop` at a low volume the first time.

## Keyboard Controls

| Key | Action |
|-----|--------|
| `Space` | Pause/Resume |
| `Up` | Next track |
| `Down` | Previous track |
| `Right` | Seek forward 10s |
| `Left` | Seek backward 10s |
| `L` | Playlist (opens it, or gives a docked one the keys) |
| `Y` | Lyrics (opens them, or gives docked ones the keys) |
| `G` | Guitar tab (opens it, or gives a docked one the keys) |
| `K` | Dock / float the playlist, lyrics or tab that has the keys |
| `Shift+K` | Close a docked panel |
| `T` | Cycle UI theme (Classic → Minimal → Hi-Fi) |
| `V` / `Shift+V` | Next / previous visualization mode (or left / right click on it) |
| `B` | Toggle visualization style (bars/dots) |
| `Shift+F` | Toggle full-window visualization (drops the header, gives the viz every spare row) |
| `Shift+L` | Toggle per-visualization detail: level history on the VU meter, frequency legend on either spectrum |
| `u` | VU meter's type: Dorrough (RMS bar and peak dot on full scale's dB), VU (average, 0 VU at -8 dBFS), K-14 (RMS and peak, 0 at -14 dBFS) |
| `E` | EQ editor (in Hi-Fi, the EQ unit in its stack takes the keys) |
| `X` | Cycle effects presets |
| `Shift+R` | Cycle repeat mode (Off → All → One) |
| `Z` | Toggle shuffle |
| `R` | Rescan folders for changes |
| `S` | Save playlist as M3U |
| `O` | Open a new source (type a path) |
| `P` | Open a new source (native folder picker) |
| `F` | Toggle pre/post-fader metering |
| `C` | Cycle crossfeed presets (Off/Light/Medium/Strong + custom) |
| `I` | Toggle CPU/memory stats display |
| `M` | Mouse on / off |
| `Shift+W` | Save the current settings as defaults in `config.json` |
| `[` | Balance left (5% steps) |
| `]` | Balance right (5% steps) |
| `+` / `=` | Volume up (5%) |
| `-` | Volume down (5%) |
| `?` | Every key, by view (`↑` `↓` scroll; `?` or `Esc` closes it) |
| `N` | What's new in each version (`↑` `↓` scroll) |
| `Q` | Quit (`Esc` asks first; a second `Esc` within 2 s quits) |

### Playlist View Controls

Press `L` to open the playlist, a panel floating over the running player; `K` docks it into the player's layout (`K` again floats it, `Shift+K` closes it). A docked panel stays on screen when you hand the keys back (`Esc`, or `L` again); `L` or a click gives it the keys again. `Tab` switches between two presentations of the same songs — a **flat list** and an **artist → album → track tree** — each keeping its own position; in a wide panel both show side by side and `Tab` moves the keys between them.

**Flat list:**

| Key | Action |
|-----|--------|
| `Tab` | Switch to the tree |
| `Up` / `Down` | Move cursor |
| `Home` / `End` (or `g` / `G`) | Jump to top / bottom |
| `PgUp` / `PgDn` (or `Ctrl+U` / `Ctrl+D`) | Page up / down |
| `Enter` | Jump to selected track |
| `A` | Enqueue selected track (move it to play next) |
| `Shift+S` | Sort by tags (artist → album → disc → track → title → filename) |
| `/` | Search/filter by filename or tags |
| `D` / `Delete` | Remove selected track |
| `S` | Save playlist as M3U |
| `Esc` / `L` | Close the playlist (docked: hand the keys back) |

Album and track durations are shown in right-aligned columns. The cursor follows the currently playing track on transitions. Folder sources auto-sort into artist → album order once tags load (unless shuffling; files listed by hand and M3U playlists keep their order); `Shift+S` re-sorts on demand. Sorting turns shuffle off. Untagged tracks fall to the bottom.

**Tree** (`Tab`): the same tracks grouped by artist → album, independent of the play-queue order (so shuffle doesn't scramble it).

| Key | Action |
|-----|--------|
| `Tab` | Switch to the flat list |
| `Up` / `Down` | Move cursor |
| `←` / `→` | Collapse / expand the node |
| `Enter` | Play — a track plays itself; an album/artist plays from its first track |
| `/` | Filter (matches artist, album, or track names at any level; `Esc` clears) |
| `D` | Remove — a track immediately; an album/artist after a `[y/n]` confirm |
| `PgUp` / `PgDn` (or `Ctrl+U` / `Ctrl+D`) | Page up / down |
| `Esc` / `L` | Close the playlist (docked: hand the keys back) |

### Lyrics View Controls

Press `Y` to open the lyrics, a panel floating over the running player (`K` docks it, as for the playlist). Synced lyrics follow the song, the current line centred; plain lyrics show as static text. Long lines wrap.

| Key | Action |
|-----|--------|
| `W` / `S` | Scroll up/down (stops following the song for synced lyrics) |
| `Enter` | Follow the song again |
| `A` / `D` | Adjust sync offset -/+0.5s (synced lyrics only; remembered for each track) |
| `0` | Reset the sync offset |
| `Up` / `Down` | Next/previous track (global) |
| `Left` / `Right` | Seek +/-10s (global) |
| `Esc` / `Y` | Close the lyrics (docked: hand the keys back) |

Lyrics are loaded from a `.lrc` file beside the track first (`song.flac` → `song.lrc`; UTF-8, UTF-16 or Windows-1252), then from embedded tags (USLT/ID3v2, Vorbis comments, iTunes atoms), then fetched from [LRCLIB](https://lrclib.net) if not found. LRCLIB's answers are kept in `~/.config/keet/lyrics` (found lyrics for good, "none" for a day), so a track is not looked up again on every launch; set `save_lyrics_lrc` in `config.json` to also save synced ones beside the track, for other players too. A busy LRCLIB (rate limit) is retried once and shown as "lyrics unavailable", never as "no lyrics". LRCLIB matches by artist, title, and duration for accurate results. Synced lyrics (LRC format) are preferred over plain text. For a song on a [music server](#music-servers-subsonic-jellyfin) the server is asked first, and LRCLIB when the server has none or only plain ones.

### Guitar Tabs

Press `G` to open the tab panel: the guitar (or bass) part of a Guitar Pro file, drawn as tablature that scrolls with the song. Put the `.gp` file beside the track, named like it (`song.flac` → `song.gp`), or anywhere in the same folder with the song's title in its name (`Arctic_Monkeys_-_Do_I_Wanna_Know.gp`; the artist breaks ties). Only Guitar Pro 7/8 `.gp` files are read — what Songsterr Plus downloads. Keet never downloads tabs.

The tab does not know where the recording's first bar falls: listen, and press `Enter` as bar 1 starts. From then on it follows the song, keeping to the recording's beat. If it drifts, press `Enter` again as a later bar starts (the nearest bar is marked); `Backspace` undoes the last mark. Marks, the nudge and the part are remembered for each track. Bluetooth and other output delay shows as a tab that runs early: `A`/`D` nudge it.

| Key | Action |
|-----|--------|
| `Enter` | The bar starts now (the first press marks bar 1) |
| `Backspace` | Undo the last mark |
| `,` / `.` | Move the last mark a bar earlier / later |
| `A` / `D` | Nudge the tab -/+0.05s |
| `0` | Drop every mark and the nudge (`Backspace` brings them back) |
| `Up` / `Down` | Previous/next part (guitar, bass…); `Left` / `Right` still seek |
| `R` | Loop bars: first press the start bar, second the end bar, third stops |
| `N` | Fret numbers / note names |
| `Esc` / `G` | Close the tab (docked: hand the keys back) |

`K` docks it, as for the playlist and the lyrics. In Hi-Fi the lyrics and the tab share the place beside the playlist: the one used last shows.

## Themes

Three UI themes, cycled at runtime with `T`:

| Theme | Look |
|-------|------|
| **Classic** | The original green-on-terminal-default look |
| **Minimal** | Editorial monochrome with a warm-cyan (`#9adcd0`) accent |
| **Hi-Fi** | An amber hi-fi stack as wide as the window (see below) |

All screens (Player, Playlist, Lyrics, EQ) render in each theme. Minimal and Hi-Fi paint their own dark background, so they look the same in a light terminal; Classic keeps the terminal's. On truecolor terminals the palettes land exactly; 256-color terminals get the nearest colors.

### Hi-Fi

Hi-Fi lays the player out as a vintage hi-fi stack, one unit above the other:

- **Transport** — the play modes and track counter in its frame, a big seven-segment clock (`h:mm:ss` for tracks of an hour or more), the title, artist · album, format, a progress bar, the output device and, in exclusive mode, the bit-perfect verdict.
- **Meter unit** — a peak meter of fixed length (amber, orange from −6 dB, red from −3 dB, with a held peak and its own slow fall), the signal lamps (output rate, bit depth, FX, crossfeed, ReplayGain, balance, buffer), a ten-octave spectrum, and a vertical volume gauge (100% fills two of its three segments). In an 80-column window the lamps and the spectrum are a unit of their own below, when there is no room for the EQ.
- **Graphic EQ** — the EQ editor itself, always on screen when the window has the rows: `E` gives it the keys, `Esc` hands them back; click a band to select it. On a wide window the preset list sits beside it (click to choose).
- **Key bar** — the key you just pressed lights up.
- **Playlist** — under the EQ, docked by itself when the window has room for five tracks (more as it grows taller): a table of `# TITLE ARTIST ALBUM TIME`, with the artist tree down its left on a wide window. `K` floats it and `Shift+K` closes it, and it then stays out of the dock for the session. Docked lyrics go beside it on the right, or under it (the playlist back to five tracks) when the window is narrow, or in its place when the window is short; on their own they need only four rows, the current line.

`B` switches every level display — meter, spectrum, volume, buffer and the EQ's faders — between an LED dot matrix (the default) and segmented bars.

### Defaults and `config.json`

Set a launch default in priority order — `--theme` flag → config file → last-session (resume) → Classic:

```bash
keet ~/Music --theme hifi          # this launch only
```

For a *persistent* default that applies on every launch (including with explicit paths), create `~/.config/keet/config.json` (`%APPDATA%\keet\config.json` on Windows). Every key is optional and applies on top of the resumed session (an explicit CLI flag still wins). One exception: a session that ended on a **Custom** EQ keeps it, and `eq` is ignored until you pick a preset again:

```json
{
  "theme": "minimal",
  "viz": "analysis",
  "rg_mode": "track",
  "eq": "Bass Boost",
  "crossfeed": "off"
}
```

| Key | Values |
|-----|--------|
| `theme` | `classic` \| `minimal` \| `hifi` |
| `viz` | `none` \| `vu` \| `spectrum` \| `spectrum-vertical` \| `oscilloscope` \| `lissajous` \| `polar` \| `spectrogram` \| `analysis` \| `galaxy` \| `cymatics` |
| `viz_fps` | frames per second while a visualization moves, `10`–`60` (default `30`); still screens redraw only when something changes |
| `mouse` | `true` (default: click or drag the progress bar to seek, click a list row to select it and double-click to play it, click the visualization to switch it (right click: back), the wheel scrolls lists and lyrics, a click outside a dialog closes it; Shift+drag still selects text in most terminals) \| `false`; `m` toggles it |
| `viz_style` | `dots` (braille, default) \| `bars`; in Hi-Fi it picks the LED dot matrix or the segmented bars |
| `vu_meter` | The VU visualization's meter: `dorrough` (default) \| `vu` \| `k14` |
| `sixel_cell` | your terminal's cell size in pixels, `[width, height]`, for Sixel images (the analysis spectrogram, the cover). Keet never asks the terminal, so it assumes `[10, 20]` in Windows Terminal (which scales Sixel to its font) and `[8, 16]` elsewhere; set this when an image fills only part of its space. Never set it larger than the real cell: an image taller than its space makes the screen scroll on every frame |
| `docked` | the panels docked into the player at startup: a list of `playlist` and/or `lyrics` (each shows only where the window has room for it; Hi-Fi docks the playlist by itself anyway) |
| `rg_mode` | `track` \| `album` \| `off` |
| `eq` | any preset name (built-in or custom). A Custom EQ saved with the session wins over it |
| `crossfeed` | `off` \| `light` \| `medium` \| `strong` \| any custom preset name |
| `classic_use_truecolor` | `false` (default: Classic uses the terminal's ANSI green / yellow / red, which follow its colour scheme) \| `true` (use `classic_colors`) |
| `classic_colors` | `{"highlight": "#7DD3B8", "warning": "#E9B65C", "error": "#F07A78"}` — any left out keep these defaults |
| `save_lyrics_lrc` | `false` (default) \| `true`: save synced lyrics found on LRCLIB as a `.lrc` beside the track (`song.flac` → `song.lrc`), for other players too; never over a file already there |
| `dop_devices` | the devices that take DSD over DoP, e.g. `["FIIO KA17"]` (matched like `--device`). In exclusive mode a DSD track on one of them plays natively, bit-perfect; anywhere else it is converted. No system reports DoP support, so Keet only sends it where you say |
| `asio_devices` | Windows: the devices exclusive mode plays through their ASIO driver, e.g. `["FIIO KA17"]` (matched like `--device`; the installed driver whose name has the most words in common with it is used), or `--asio` for one run. ASIO switches rates on drivers that lock WASAPI exclusive to one, and plays DSD natively where the driver offers it. A driver that is missing or refuses falls back to WASAPI exclusive, with a notice |
| `dsd_filter` | `precise` (default: flat to 20 kHz within ±0.01 dB, ≥ 140 dB rejection) \| `minimum` (the same, minimum phase: no pre-ringing) \| `standard` (one Kaiser halfband at every stage: about 120 dB, and three times the work) — for converted DSD |
| `dsd_pcm_rate` | `88.2` (default) \| `176.4` \| `352.8` (kHz; 96/192/384 for 48 kHz-family DSD) — the rate converted DSD plays at |
| `dsd_gain_db` | `0` (default) to `6`, in 0.5 dB steps — converted DSD's reference level is about −6 dBFS; overs go to the limiter |
| `downmix` | `true` to always play surround as stereo, even on an output with the channels (a system set to 5.1, listened to on headphones). Default `false` |

`Shift+W` writes the current theme, visualization and style, docked panels, EQ preset, crossfeed and ReplayGain mode into `config.json` as the defaults, keeping every other key (a Custom EQ is not a preset and is left out). A file that is not valid JSON is never overwritten: fix or remove it first.

A value of the wrong type is ignored on its own (and named on the status line at startup); the other keys still apply.

## EQ Editor

Press `E` to open the EQ editor — a **10-band parametric EQ** floating over the running player (in Hi-Fi, the EQ unit in its stack, when the window has room for it). The current effects, crossfeed, balance and ReplayGain are shown beneath the bands (in Hi-Fi's stack, in the EQ unit's bottom border when the window is too narrow for the signal lamps). Every band has four parameters:

| Parameter | Range | Keys |
|-----------|-------|------|
| Gain | ±12 dB — 0.5 dB per press, 0.1 dB with Shift | `↑` / `↓` |
| Filter type | Peak → Low Shelf → High Shelf → Low Cut → High Cut | `t` / `T` |
| Frequency | 20 Hz – 20 kHz, ⅓-octave steps | `<` / `>` |
| Q (bandwidth) | 0.3 – 10, √2 steps | `,` / `.` |

Plus: `←` / `→` select a band, `[` / `]` cycle presets, `0` reset the selected band to its graphic default, `a` set the preamp the headroom row suggests, `E` / `Esc` close. All changes apply live, delayed by the audio buffer depth (a few seconds).

Bands start out as the classic graphic-EQ layout — peaking filters at the ISO octave centres (31 62 125 250 500 1k 2k 4k 8k 16k Hz) — so until you reach for the parametric keys it behaves exactly like a 10-band graphic EQ. The filters are standard RBJ-cookbook biquads. **Low Cut** (high-pass) and **High Cut** (low-pass) ignore gain: they filter by frequency and resonance (Q above 0.7 adds a resonant bump at the corner — a Low Cut at 20–30 Hz makes a clean subsonic/rumble filter). The response curve drawn in the editor is the exact summed magnitude response of the active filters, so shelves and cuts render truthfully.

Editing any band switches the EQ to **Custom** (starting from the active preset); a Custom EQ persists across sessions, parametric settings included.

### Built-in Presets

10-band gain shapes:

| Preset | Description |
|--------|-------------|
| Flat | No EQ (passthrough) |
| Bass Boost | +6 dB at 31 Hz, tapering to +1 dB by 250 Hz |
| Treble Boost | +2 dB at 4 kHz rising to +5 dB at 16 kHz |
| Vocal | Slight bass cut, +3–4 dB through 1–4 kHz |
| Loudness | Boosts lows and highs (smiley curve) |

### Custom Presets

Drop JSON files into `~/.config/keet/eq/` (macOS/Linux) or `%APPDATA%\keet\eq\` (Windows). Custom presets appear alongside the built-ins when cycling with `[` / `]` in the editor. Two formats:

**Graphic** — one gain (dB) per band, at the 10 fixed ISO centres:

```json
{
  "name": "My Preset",
  "gains": [4.0, 3.0, 1.0, 0.0, 0.0, 0.0, 2.0, 3.0, 4.0, 2.0]
}
```

Short lists are zero-padded and long lists truncated to 10 bands; gains clamp to ±12 dB.

**Parametric** — up to 10 bands of `{type, freq, gain, q}`:

```json
{
  "name": "My Headphones",
  "preamp": -5.5,
  "bands": [
    { "type": "low_cut",    "freq": 20,   "q": 0.71 },
    { "type": "low_shelf",  "freq": 105,  "gain": 5.5,  "q": 0.71 },
    { "type": "peak",       "freq": 3300, "gain": -2.0, "q": 2.0 },
    { "type": "peak",       "freq": 5500, "gain": -4.5, "q": 4.0 },
    { "type": "high_shelf", "freq": 9500, "gain": 1.5,  "q": 0.71 }
  ]
}
```

Types: `peak`, `low_shelf`, `high_shelf`, `low_cut` (high-pass), `high_cut` (low-pass). `gain` defaults to 0 and `q` to 1.41 when omitted; unused slots stay flat. Frequency clamps to 20 Hz–20 kHz, gain to ±12 dB, Q to 0.3–10. When both `gains` and `bands` are present, `bands` wins. The optional `preamp` (dB, default 0, clamped ±12) is a flat gain applied ahead of the filters — set it negative to give boosted bands clipping headroom, exactly like AutoEq's preamp line.

This is the same shape as [AutoEq](https://github.com/jaakkopasanen/AutoEq) parametric exports — to correct your headphones, find their ParametricEQ profile in the AutoEq results and transcribe its rows (LSC → `low_shelf`, PK → `peak`, HSC → `high_shelf`, with the same Fc/gain/Q values) into a preset file. AutoEq's **FixedBandEQ** export matches too, even more directly: it targets the same 10 ISO centres at Q 1.41, so its ten gain values drop straight into the `gains` form. (The GraphicEQ/Wavelet export is a 127-point drawn curve — that one can't be represented.) Copy the AutoEq profile's preamp line into the `preamp` field so boosted bands can't clip. Pairs well with the crossfeed filter.

Example presets are included in `assets/` -- copy them to the presets folders as a starting point:

```bash
# macOS/Linux
mkdir -p ~/.config/keet/eq ~/.config/keet/effects ~/.config/keet/crossfeed
cp assets/eq-example.json assets/eq-parametric-example.json ~/.config/keet/eq/
cp assets/fx-example.json ~/.config/keet/effects/
cp assets/crossfeed-example.json ~/.config/keet/crossfeed/
cp assets/config-example.json ~/.config/keet/config.json   # default theme etc.

# Windows
copy assets\eq-example.json %APPDATA%\keet\eq\
copy assets\eq-parametric-example.json %APPDATA%\keet\eq\
copy assets\fx-example.json %APPDATA%\keet\effects\
copy assets\crossfeed-example.json %APPDATA%\keet\crossfeed\
copy assets\config-example.json %APPDATA%\keet\config.json
```

## Effects Presets

### Built-in Presets

| Preset | Description |
|--------|-------------|
| None | No effects (passthrough) |
| Small Room | Subtle room ambience |
| Concert Hall | Large hall reverb |
| Cathedral | Long, spacious reverb |
| Studio | Tight reverb + light chorus |
| Chorus | Stereo chorus effect |
| Echo | Rhythmic delay with feedback |

### Custom Presets

Drop JSON files into `~/.config/keet/effects/` (macOS/Linux) or `%APPDATA%\keet\effects\` (Windows):

```json
{
  "name": "My Environment",
  "reverb": {
    "wet": 0.5,
    "room_size": 0.7,
    "damping": 0.5
  },
  "chorus": {
    "wet": 0.3,
    "rate": 1.5,
    "depth": 3.0
  },
  "delay": {
    "wet": 0.2,
    "delay_ms": 400.0,
    "feedback": 0.3
  }
}
```

All effect sections are optional -- omit any to disable that effect. Custom presets appear when cycling with `X`.

Processing order: chorus -> delay -> reverb.

## Headphone Crossfeed

Press `C` to cycle crossfeed presets. Crossfeed blends a low-passed, slightly delayed copy of each channel into the other, so hard-panned material stops sounding like it's inside your head — a Meier-style approximation of listening to speakers in a room.

| Preset | Level | Corner | ITD |
|--------|-------|--------|-----|
| Off | — | — | — |
| Light | −6 dB | 700 Hz | 300 µs |
| Medium | −4.5 dB | 700 Hz | 300 µs |
| Strong | −3 dB | 700 Hz | 300 µs |

### Custom Presets

Drop JSON files into `~/.config/keet/crossfeed/` (macOS/Linux) or `%APPDATA%\keet\crossfeed\` (Windows) to control all three parameters:

```json
{
  "name": "Wide Soft",
  "level_db": -5.0,
  "cutoff_hz": 900.0,
  "delay_us": 350.0
}
```

- `level_db` — how loud the crossfed channel is. Lower is subtler; around −3 dB is a strong blend.
- `cutoff_hz` *(optional, default 700)* — the corner of the crossfeed low-pass. Higher values cross more of the midrange over and make the effect more aggressive.
- `delay_us` *(optional, default 300)* — the interaural time difference, i.e. how long sound takes to reach the far ear. Roughly 250–400 µs is the natural range.

Custom presets appear alongside the built-ins when cycling with `C`.

## Crossfade

Use `--crossfade <seconds>` (or `-x`), a whole number from 0 to 30, to enable smooth crossfade between tracks:

```bash
cargo run --release -- ~/Music/ --crossfade 3
```

Uses an equal-power crossfade curve for natural-sounding transitions. The previous track's tail is captured and mixed into the next track's beginning.

## Network Libraries (NAS)

Keet has no UPnP/DLNA client, and doesn't need one: point it at a mounted network share and everything works exactly as it does locally — the library tree, seeking, the metadata scan, gapless, ReplayGain, and the full DSP chain. To Keet a mounted share is just a folder of files.

```bash
# macOS — Finder mounts appear under /Volumes
keet /Volumes/nas/Music

# Linux — mount an SMB share, then play it
sudo mount -t cifs //nas.local/Music /mnt/music -o username=you,uid=$UID
keet /mnt/music

# Linux — NFS
sudo mount -t nfs nas.local:/volume1/Music /mnt/music
keet /mnt/music

# Windows — map the drive, or use the UNC path directly
keet \\nas\Music
```

Add the mount to `/etc/fstab` (or macOS login items) to make it persistent, then resume works across reboots like any local folder.

**Performance note:** the metadata scan reads tags from every file, so the first scan of a large library over a slow link takes a while — it runs in the background on up to 4 threads and the UI stays responsive. Playback itself is undemanding: the decode thread stays ~4 seconds ahead, so ordinary Wi-Fi is comfortably fast enough even for hi-res FLAC.

## Music Servers (Subsonic, Jellyfin)

Keet plays a Jellyfin server, or a Subsonic-compatible one — Navidrome, Gonic, Airsonic-Advanced, Ampache and the like — as a source, beside or instead of folders. Name the servers in `~/.config/keet/config.json`:

```json
{
  "servers": [
    { "name": "home", "url": "http://192.168.1.20:4533", "user": "me", "password": "secret" },
    { "name": "jelly", "type": "jellyfin", "url": "http://192.168.1.20:8096", "user": "me", "password": "secret" }
  ]
}
```

`type` is `subsonic` when left out. Jellyfin 10.10 and later should work; only 12.4 has been tested.

Then play a whole server, or one of its playlists, by name:

```bash
keet home:                 # every song on the server
keet home:Workout          # one of its playlists (exact name first, then any case)
keet home: ~/Music         # a server and a folder together
keet --list-servers        # the servers in config.json and their playlists
```

`home:` works in the `o` dialog too, and a session that played from a server resumes from it. The files stream as they are (no transcoding), so gapless playback, ReplayGain, the DSP chain, exclusive mode and bit-perfect output all work as they do for local files. Unless shuffled, a whole server sorts by artist and album like a folder, while a playlist keeps its order.

**How long the song list takes** depends on the server. With 50,000 songs on the same computer, Navidrome needed 1.2 seconds and Jellyfin 65. A list that took more than 2 seconds is saved in `~/.config/keet/lists` (song details only, no password), so the next start opens it at once, even with the server off. Keet then asks the server in the background while the music plays, and says what changed: `jelly: +3 added, -1 removed`. `R` asks the server too.

Covers come from the server, and so do lyrics (from the song's tags or a file beside it, whichever the server reads), else they come from LRCLIB. Plain lyrics from the server show at once and give way to synced ones if LRCLIB has them. The sync offset is kept per song. A server song has no guitar tab. Keet tells the server what is playing and counts a play once half the song (or four minutes) has played, so the server's "now playing" and play counts follow Keet.

If the server goes away mid-song, Keet plays what it already has, then holds on that song and tries again (after 1, 2, 4, then every 8 seconds), carrying on where it stopped once the server is back; `↑` moves on. On a link too slow for the file, playback pauses with `buffering…` until a few seconds are in, rather than stuttering.

**The password is stored in plain text** in `config.json`. Anyone who can read the file can read the password: keep the file private (`chmod 600 ~/.config/keet/config.json`), and prefer a server account made for Keet over your admin login. A Subsonic server gets only a salted hash of it. Jellyfin gets the password itself when Keet signs in, so use `https://` for a server outside your home. Keet stays signed in to Jellyfin: the sign-in is kept in `~/.config/keet/jellyfin.json`, readable by you only.

Not in this version: favourites and ratings, random or newest lists, internet radio, play-queue sync, offline downloads, transcoding, Quick Connect, being controlled from Jellyfin's apps, and UPnP or Plex. Jellyfin's Last.fm and ListenBrainz plugins have not been tested with Keet.

## Visualization Modes

Press `V` to cycle through:

1. **None** - Minimal UI, lower CPU
2. **VU Meter** - Stereo level meters with peak hold dots
3. **Spectrum Horizontal** - Stereo butterfly display (L channel up, R channel down)
4. **Spectrum Vertical** - 31-band analyzer with peak dots and height-based color gradient (green -> yellow -> red)
5. **Oscilloscope** - Mono waveform; `Bars` style uses quadrant blocks for 2x sub-cell resolution
6. **Lissajous** - Stereo vector scope (L vs R); detects mono/stereo/anti-phase imbalance
7. **Polar Spectrum** - The 31 bands round a circle: left channel on the left half, right on the right, bass at the bottom and treble at the top. A mix that leans to one side at some frequencies shows as a lopsided shape there. `Bars` fills each band; `Dots` draws its outline with trails of the last half second inside it, drifting toward the centre as they fade. Both are painted from a palette running from dark blue at the centre through teal and green to a pastel coral at full scale, so a loud band glows at its tip; the faint outer ring is the peak hold; `Shift+L` labels the halves and 100 Hz / 1 kHz / 10 kHz
8. **Spectrogram** - Scrolling time-frequency heatmap, dense colormap palette
9. **Analysis Spectrogram** - High-resolution time × frequency spectrogram with a magma colormap, rendered as a true pixel image — fine enough to reveal detail like images encoded into audio. On Kitty-protocol terminals (Kitty, Ghostty, WezTerm) it uses Kitty graphics with in-place image replacement; on Windows Terminal it uses a custom fixed-palette Sixel encoder that only re-transmits when the image changes, so scrolling stays smooth and shimmer-free even through ConPTY. Falls back to half-block truecolor elsewhere (iTerm2, WezTerm on Windows, plain terminals). The block auto-sizes to fit the window height. Linear frequency axis by default (`B` toggles linear/log); scroll cadence is matched to the sample rate for smooth motion. A frequency legend runs down the left edge, labelled to suit the axis: octave anchors (C1, C2, … — log spacing puts octaves at even intervals, so pitch can be read straight off the image) on the log axis, and Hz landmarks on the linear one. It is dropped below 60 columns so narrow windows keep their width for the image.
10. **Galaxy** - Just for looks: a spiral of dust that turns faster as the music gets louder. The 31 bands are split as an equalizer splits them: every bass hit (20–250 Hz: sub-bass and bass, a kick drum) flashes it and sends a shockwave out from the core, every mid-range hit (250 Hz–4 kHz: low, middle and upper mids — snare, chord, voice) sends a streak of a new colour out along one of its arms, every treble hit (4–20 kHz: presence and brilliance — hi-hat, cymbal) bursts the stars round it (stars come in real star colours: blue, white, yellow, orange, red), and its colours warm as the sound gets brighter. In silence or on pause it keeps turning slowly, dimmed. `Bars` draws dust glyphs, `Dots` finer braille dust. Inspired by the animated splash screen of [nebula](https://github.com/agentSystemLabs/nebula)
11. **Cymatics** - Sand on a vibrating plate, as in Chladni's experiment — square, or 2:1 or 3:1 when the window is wide enough to show more that way: the loudest frequency picks one of the plate's resonances, low notes drawing a few broad lines and high ones a dense lattice. When the dominant frequency changes (and stays changed for a moment) the pattern morphs into the next, the sand sliding into place. Louder music puts more sand on the plate, makes it shimmer and warms its colours, which also follow the frequency, spread from the plate's centre to its corners and cycle slowly round the colour wheel. `Dots` draws fine braille sand, `Bars` bold shaded lines; `Shift+L` shows the frequency and the mode under the plate

Press `B` to toggle between two visualization styles:
- **Dots** - Braille characters for sub-cell precision (used by VU/oscilloscope/lissajous/spectrogram)
- **Bars** - Block characters; oscilloscope uses 2x2 quadrant blocks for smoother edges

(In **Analysis Spectrogram** mode, `B` instead toggles the frequency axis between linear and logarithmic.)

Press `F` to toggle between post-fader (shows volume-adjusted levels) and pre-fader (shows raw signal levels) metering.

The spectrum analyzer features:
- 31-band ISO 1/3-octave analysis (20Hz - 20kHz)
- Per-channel L/R FFT processing (4096-point)
- Unweighted display (no A-weighting -- accurate for spectrum analysis)
- Fractional bin edge weighting for accurate low-frequency bands
- Hann window correction and dBFS-calibrated scale
- Spectral tilt correction (+3dB/octave relative to 1kHz)
- Peak hold dots with gravity

## Architecture

```
+-----------+    +------------------+   Ring Buffer   +------------------+
| Main      |    | Producer Thread  | --------------> | Audio Callback   |
| Thread    |    | (decode/resample)|   (lock-free)   | (playback/gain)  |
|           |    | (EQ/FX/RG/CF/BAL/xfade)|           +--------+---------+
| UI/input  |    | (gapless loop)  |                          |
| viz/stats |    +------------------+  Viz Ring Buffer         |
|           | <------------------------------------------------+
+-----------+
              All shared state via atomics (Release/Acquire for transitions)
```

DSP chain: `decode -> to-stereo -> resample -> EQ -> effects -> RG gain -> crossfeed -> balance -> crossfade -> peak limiter -> clipping check -> ring buffer -> volume -> output`

Playback position is tracked on the consumer side (audio callback) for accurate time display and lyrics sync.

### Source Layout

```
src/
├── main.rs         Entry point, startup (device, first stream), shared output helpers
├── player.rs       The playback loop (track starts, transitions, recovery, frames)
├── cli.rs          Command-line parsing, --help, the key list (also the ? screen)
├── state.rs        PlayerState, UiState, ViewMode, constants
├── theme.rs        Theme palettes (Classic/Minimal/Hi-Fi), theme resolution
├── config.rs       User preferences from config.json, read key by key
├── audio.rs        Audio stream, sample rate switching, CoreAudio FFI
├── wasapi_out.rs   Windows exclusive-mode output (WASAPI)
├── wasapi_logic.rs Its decisions (layouts, error codes), tested on every OS
├── asio_out.rs     Windows ASIO output, one thread per driver
├── asio_logic.rs   Its decisions, tested on every OS
├── asio_sys.rs     The ASIO binding
├── alsa_dsd_out.rs Linux native DSD output (ALSA)
├── reserve.rs      Linux: asks the sound server for a card (D-Bus)
├── channels.rs     Channel layouts, and where each channel goes
├── decode.rs       Continuous decoder thread, gapless playback, ReplayGain, resampling
├── gapless.rs      AAC-in-MP4 encoder delay and padding (iTunSMPB, edit list)
├── codecs.rs       Every file format reader and decoder, in one place
├── dsd/            DSD: DSF and DFF readers, conversion to PCM, DoP, native
├── signal.rs       The bit-perfect verdict (which stages alter the samples)
├── eq.rs           10-band parametric EQ (RBJ biquads: peak/shelf/cut), response curve, headroom
├── eq_ui.rs        EQ editor renderer (the dialog, and Hi-Fi's EQ unit)
├── effects.rs      Reverb, chorus, delay effects with preset loading
├── crossfeed.rs    Meier-style headphone crossfeed (level/cutoff/ITD, JSON presets)
├── fade.rs         Click-free preset changes for the DSP stages
├── wide_dsp.rs     EQ, ReplayGain and limiter for multichannel streams
├── playlist.rs     Playlist builder, M3U reader/writer, rescan, shuffle
├── track.rs        A playlist entry (a file or a server's song), the sources
├── server.rs       What Keet asks of a music server, whichever kind it is
├── subsonic.rs     The Subsonic client
├── jellyfin.rs     The Jellyfin client
├── catalog.rs      The configured servers and the songs they listed
├── saved_list.rs   Saved copies of slow servers' song lists
├── remote_reader.rs  Streaming a server's song (read-ahead, seeks, resuming)
├── fake_http.rs    A small web server for the tests
├── playlist_panel.rs  The playlist panel: list + library tree, floating or docked
├── library.rs      Artist→album→track tree (build/filter/navigation) + shared renderer
├── metadata.rs     Tag reading (artist, title, album, track #, lyrics, ReplayGain), background scan
├── lyrics.rs       LRC parser, LRCLIB API client, per-track sync offsets
├── lyrics_panel.rs  The lyrics panel, floating or docked
├── gp.rs           Guitar Pro 7/8 reader (zip + GPIF XML), every limit a refusal
├── tab.rs          The tab's score model, finding the .gp beside a track
├── tab_sync.rs     Score time to song time (tempo map, bar marks, beat tracking)
├── tab_panel.rs    The tab panel, floating or docked
├── cover.rs        Album cover decoding, Kitty/iTerm2/Sixel/half-block rendering
├── resume.rs       Resume state persistence (save/restore sessions)
├── welcome.rs      First-launch screen (animated ripples, folder prompt)
├── whats_new.rs    The release notes in the app
├── trace.rs        KEET_TRACE's log file
├── viz.rs          VizAnalyser, StatsMonitor, spectrum/oscilloscope/lissajous/spectrogram rendering
├── viz_polar.rs    Polar spectrum (each channel's bands round a circle)
├── viz_galaxy.rs   Galaxy visualization (motion driven by loudness, bass, beats)
├── viz_cymatics.rs Cymatics visualization (Chladni plate patterns of the dominant frequency)
├── media_keys.rs   OS media transport controls (souvlaki)
├── term.rs         Batched terminal output (one write per frame), NO_COLOR
├── tui.rs          ratatui plumbing: backend, styled-line building, image placement
├── hints.rs        Key bars whose keys the mouse can press
├── text_input.rs   The one-line text field (search, save as, open path)
├── input.rs        Reading keys; puts a paste back together on Windows
├── ansi.rs         Display width, cutting and fitting lines, sanitising text
├── ui.rs           Render dispatch, dialogs, docking, keyboard and mouse input, playlist editing
├── ui_classic.rs   Classic theme: the player view
├── ui_minimal.rs   Minimal theme: the player view
└── ui_hifi.rs      Hi-Fi theme: the player view
```

### Resampler Modes

| Mode | sinc_len | Interpolation | Use case |
|------|----------|---------------|----------|
| Default | 64 | Linear | Low CPU, transparent quality |
| `--quality` | 256 | Cubic | Negligible difference, peace of mind |

## Command Line

```
keet <file-or-folder>... [options]
keet home: | home:<playlist> [options]   # a server in config.json, or one of its playlists

Options:
  --shuffle, -s     Randomize playlist order (re-shuffles on each repeat)
  --repeat, -r      Loop playlist (rescans sources for new files each cycle)
  --quality, -q     HQ resampler (higher CPU, inaudible difference)
  --eq, -e <name>   Start with EQ preset by name or JSON file path
  --fx <name>       Start with effects preset by name or JSON file path
  --crossfade, -x <secs>  Crossfade duration between tracks (0-30, 0 = disabled)
  --rg-mode <mode>  ReplayGain mode: track (default), album, or off
  --device <name>   Select output device by name (substring match)
  --list-devices    List available output devices and exit
  --list-servers    List the servers in config.json and their playlists, and exit
  --exclusive       Exclusive mode: per-track rate matching, bit-perfect output
  --dop             With --exclusive: this DAC takes DSD over DoP (this run only)
  --asio            With --exclusive: play through the device's ASIO driver (Windows, this run only)
  --no-cover        Disable album cover display (and the iTunes lookup)
  --theme <name>    UI theme: classic (default), minimal, hifi
  --help, -h        Show the help (options and keys)
  --version, -V     Show the version
  --whats-new       Show what changed in each version
```

Multiple files, folders, and M3U playlists can be passed as arguments. Duplicates are removed automatically. Running `keet` with no arguments resumes the last session; on the very first run it opens a welcome screen that asks for a folder (its animation is inspired by [nebula](https://github.com/agentSystemLabs/nebula)'s splash screen).

## Dependencies

| Crate | Purpose |
|-------|---------|
| cpal 0.18 | Cross-platform audio I/O (native PipeWire + PulseAudio hosts on Linux) |
| symphonia 0.6 | Audio decoding (MP3, FLAC, WAV, OGG, AAC, ALAC, AIFF, isomp4), SIMD by default |
| rubato 4.0 | Sample rate conversion |
| crossterm 0.29 | Terminal input and control |
| ratatui 0.30 | Terminal UI: cell buffer (only changed cells are sent), layout, blocks |
| rtrb 0.3 | Lock-free ring buffer |
| realfft 3.4 | FFT for spectrum analysis |
| serde 1.0 | JSON deserialization for EQ/effects/crossfeed presets |
| souvlaki 0.8 | OS media transport controls (media keys, AirPods, Bluetooth) |
| ureq 3 | HTTP client for LRCLIB lyrics fetching (native-tls, no rustls bloat) |
| image 0.25 | Album cover decoding/resizing (jpeg/png/webp) |
| icy_sixel 0.5 | Sixel encoder for album covers on terminals without Kitty/iTerm2 graphics (the analysis spectrogram uses a built-in fixed-palette sixel encoder instead) |

## Platform Notes

- **macOS**: Automatic sample rate switching via CoreAudio; exclusive (hog) mode for bit-perfect playback with per-track rate matching; Bluetooth devices (AirPods etc.) detected and locked to native 48kHz; seamless device switching when audio output changes mid-playback; media keys via MPRemoteCommandCenter
- **Linux**: Works with PipeWire/PulseAudio/ALSA; falls back to device default rate if unsupported; media keys via MPRIS/D-Bus
- **Windows**: WASAPI shared mode with larger buffer (2048 samples) for lower CPU overhead; exclusive mode through WASAPI exclusive, or the DAC's ASIO driver (`asio_devices`, `--asio`); media keys via SMTC
- **WSL**: Auto-detected via `/proc/version`; uses larger buffer (2048 samples) to reduce crackling from PulseAudio virtualization

## Building

### Linux/WSL Dependencies

```bash
sudo apt install pkg-config libasound2-dev libdbus-1-dev libssl-dev
```

- `libasound2-dev` -- ALSA headers (required by cpal)
- `libasound2-plugins` -- ALSA-to-PulseAudio plugin (automatic ALSA apps routing)
- `libdbus-1-dev` -- D-Bus headers (required by souvlaki for MPRIS media keys)
- `libssl-dev`, `pkg-config` -- OpenSSL, the system TLS library the LRCLIB lyrics lookup uses

Create/edit ~/.asoundrc:

```bash
cat > ~/.asoundrc << 'EOF'
pcm.default pulse
ctl.default pulse
EOF
```

### Compile

```bash
cargo build --release          # binary at target/release/keet
cargo install --path .         # or install it onto your PATH
```

Release mode is not optional — a debug build cannot keep the decode thread ahead of the audio callback and will glitch.

Version is embedded automatically from git tags via `build.rs`.

### macOS .app Bundle

```bash
bash scripts/bundle-macos.sh
```

Creates `Keet.app` with the app icon, ready to drag to `/Applications`.

Since Keet is a terminal app, launch it from Terminal after installing:

```bash
/Applications/Keet.app/Contents/MacOS/keet ~/Music/ --shuffle --repeat
```

### Windows

The `.exe` automatically includes the app icon and version metadata (from git tags) when built on Windows.

## License

Copyright (C) 2026 Angelo Dias

Keet is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version.

Keet is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the [LICENSE](LICENSE) file for the full terms.

`SPDX-License-Identifier: AGPL-3.0-or-later`

Keet's ASIO interface is written from Steinberg's ASIO SDK, used under the GNU GPL v3. ASIO is a registered trademark of Steinberg Media Technologies GmbH.

Keet is built on open-source Rust crates under their own licences (MIT, Apache-2.0, MPL-2.0 and others); their licence texts are in [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES), which every release archive includes.
