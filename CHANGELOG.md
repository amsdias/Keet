# What's new in Keet

https://github.com/amsdias/Keet

## 2.5.1

A release of fixes, after a design review of the three themes and a second review of the program.

### Themes

- Minimal and Hi-Fi paint their own dark background, so they can be read in a light terminal too. Classic keeps the terminal's.
- The key list (`?`) scrolls with the arrows and the mouse wheel. In a small window some keys could not be seen.
- The key bars of Minimal and Hi-Fi name `?`, the volume and `q`, also in an 80-column window.
- Minimal and Hi-Fi show the output device.
- Minimal shows shuffle and repeat, and `i` now turns its CPU and memory numbers on and off.
- Hi-Fi has its signal lamps in an 80x24 window too, and shows lyrics as they are written, no longer in capitals.
- The current line of the lyrics has a mark in Minimal too.
- The EQ window spreads its faders over its width, and `a`, which sets the right preamp, is offered first. It could be cut off.
- The list of songs is called "playlist" in every theme.
- Classic names the artist after each title in the playlist, as Minimal does.
- An artist tag with only spaces in it shows as "Unknown Artist".

### Playback

- With repeat on, a drive that was away for a moment no longer leaves only the first song playing: each new round tries every file again.
- A new round waits at most 5 seconds for a server that does not answer.
- No theme says "track 3 of 2" between two rounds any more.
- A saved volume above 150% is brought back to 150%.

### Starting Keet

- When the last session cannot be opened, because its server is off or its folder is empty, Keet shows the folder picker and says why. It used to close.
- A theme, preset or mode name that Keet does not know, in `config.json` or in an option, is said on screen. It used to be ignored in silence.

## 2.5.0

### New

- Jellyfin: `keet home:` plays the music on a Jellyfin server, and `keet home:Workout` one of its playlists. Add `"type": "jellyfin"` to the server in `config.json`.
- A server's list that takes more than 2 seconds is kept on this computer. The next start opens it at once and updates it while the music plays.
- Lyrics stored on the server are shown, from Jellyfin and from Subsonic servers such as Navidrome. When the server has only plain ones, LRCLIB is asked for synced ones.

### Playback

- The arrow keys work in the last song's final seconds also when the file after it is broken or was removed from the list.
- On repeat-one, a seek past the end starts the song again. It used to go on to the next one.
- A broken file at the end of the list is named, like any other.

### Playlists and library

- A folder is sorted by artist and album once its tags are read. The songs that landed before the first one were never played: now the first one stays on top, and all of them play.
- A song chosen just as the list was being sorted could play a different one.
- A folder that cannot be read for a while, such as one on a network drive, no longer loses its songs at `r` or when the list repeats.
- With several folders or servers, `r` says when one of them could not be read, also when another one had new songs.
- `r` always says what it found. In a folder or a server's list, "Sorted by tags" could replace the answer at once.
- Songs you removed from the list are back when you open their folder again. The next `r` used to hide them once more.
- With a song in the list twice, turning shuffle off gives the list its own order back. It used to be sorted by file name.
- A song played from a search keeps the list's cursor. It went to the top, where a second Enter played the first song.
- In the library tree, removing a song leaves the cursor where it was.
- A file that crashes the tag reader costs only its own tags. A few of them could leave the rest of the library without any.
- A damaged value in the saved session costs only that value, not the whole session.
- Covers of albums with very long names are kept. They used to be downloaded at every play.

### Servers

- With a server switched off, the message about it kept disappearing. It now stays until the server is back, and the wait between tries grows as it should.
- A good song could be skipped when its server had just come back, or at a short dropout after an earlier one.
- A song that the server never manages to send is skipped, with a message. When each try took long, Keet went on trying it forever.
- A seek made while the server is away counts: the song goes on from there. The clock follows every press at once, also while Keet still waits for the server.
- With a crossfade set, a server lost during a pause could freeze Keet.
- Quitting while a server's song was still connecting lost the place in it.
- A song resumed after its middle was counted as played a second time.
- The lyrics in a server song's own tags were never shown, only those from LRCLIB.
- `keet home:Workout` left out the second time a song is in the playlist.
- Tags edited on a music server show after `r`. They used to wait for the next start.
- A list opened with `o` while a song waits for a silent server appears at once. It could take 15 seconds.

### Devices

- Windows, with four speakers: quad songs play on all four, and the centre channel no longer comes from a back one.
- Linux: exclusive mode refuses names such as `hdmi:...`, which do not say which output of the card they are, and could open another one. Use the card's `hw:...` name. With the others Keet plays in shared mode on that card.
- Linux: an HDMI output that another program is using is recognised as busy, and Keet plays on the default output, also when that is on the same card.
- Linux: a seek from the desktop, such as `playerctl position 2.5+`, keeps its fraction of a second.

## 2.4.1

A release of fixes: about 70, after a review of the whole program and tests with real DACs on Windows, macOS and Linux.

### New

- What's new, in Keet itself: after an update a line says so. Press `n` to read these notes, or run `keet --whats-new`.

### Playback

- Pause, volume and balance no longer click: they fade over 10 ms, too short to notice.
- A track shorter than the crossfade no longer cuts off the end of the one before it.
- The arrow keys work in a song's last seconds, also in the list's last song and when the next one needs another rate.
- A seek or a resumed session starts exactly where it should, and the clock no longer steps back a second.
- A list on repeat starts again without the extra 0.2 seconds of silence.
- A file that crashes the decoder as it is opened is skipped. It used to end Keet.
- Damaged DFF and M4A files no longer hang Keet, and a damaged length tag no longer silences an M4A file.
- Some M4A files were cut 1 to 2 ms too early or too late at the end. They now join exactly.
- `--crossfade` takes whole seconds from 0 to 30 and says so for anything else. `2.5` used to mean 0.

### DSD

- Mono and multichannel DSD files no longer come out as noise on a DAC playing native DSD.
- Windows: after ASIO gives way to WASAPI exclusive, DSD plays as music, not hiss.
- Files with a tag in front of the audio no longer play as noise, and DSD plays from servers that cannot seek.
- Files with left, right, centre and bass channels play each on its own speaker.
- A seek, or a skip as the next song is about to start, can no longer add a small tick.
- Linux: dropouts in native DSD are counted, and a DAC in use elsewhere is reported at once.

### Surround

- EQ changes, seeks and gapless joins no longer interrupt the filters.
- Files with more than 8 channels play at the right speed, and a file that changes its channels halfway keeps them in place.
- Linux: surround plays on every speaker when you name the card (`--device hw:...`).
- macOS: surround follows when the default output changes to one with other speakers.
- Windows: a change of the default output between a stereo and a surround song no longer leaves silence.
- The clip lamp works for surround, and a crossfade that does not run there no longer counts against bit-perfect.

### Devices

- A device chosen with `--device` is gone back to in shared mode too: unplugged, Keet plays on the default output, and returns once it is there again.
- A DAC in exclusive mode comes back in one switch when it is plugged in again, and nothing is called bit-perfect while it is away.
- Linux: a card another program is using no longer ends Keet or leaves it silent. It plays on the default output.
- Linux: a card named as `hw:...` plays in shared mode too.
- macOS: exclusive mode can no longer give the DAC away by asking for it twice.
- ASIO: `asio_devices` finds the driver from the device's name, as the README shows, and `--asio` no longer picks another maker's driver over a word like "USB".
- ASIO: a driver that is slow to start is not taken for a lost one, and 16-bit drivers get rounded samples, as through WASAPI.

### Session and playlists

- The session is saved at every track, every 30 seconds and when the window is closed, so a closed window resumes where it was.
- A list played to its end starts again from the top at the next launch. Keet used to open and close at once.
- Resuming with shuffle on no longer leaves out part of the library, and turning shuffle off gives the list its own order back.
- Saved playlists open again wherever Keet was started, and saving "Vol. 2" no longer overwrites "Vol. 1".
- "Saved 12 tracks" counts what was saved, and says how many songs from a server were left out.
- Windows: a playlist with `..` in its paths resumes at the right song.
- macOS and Linux: file names that are not valid UTF-8 no longer stop Keet from starting.
- `Shift+W` keeps the permissions of `config.json`, which can hold a server's password.
- A `config.json` that cannot be read is reported. Files with lyrics offsets or tab marks that cannot be read are never overwritten.

### Servers

- One song Keet cannot read no longer hides the rest of the library.
- A server's error is shown as one. It used to look like a damaged song.
- A server that answers late no longer replaces the folder you opened in the meantime.
- Control codes in a server's messages or in file names no longer reach the terminal.

### Interface

- The folder picker, a slow folder and a slow server no longer hold up the keys or the music.
- The library tree, the list and the search keep their place while tags load and after an edit.
- Covers: the front cover is shown when a file has several pictures, a picture that cannot be read no longer hides the `cover.jpg` beside it, and an iTunes cover is used only when artist and album match.
- With one dialog over another, a click outside or a paste acts on the top one.
- `NO_COLOR` keeps bold and highlighted rows.
- Spectrum bands above the audio's range stay dark, and left and right no longer swap in the meters at 22.05 kHz.
- Classic: with shuffle and repeat on, the last song no longer announces a wrong next one.
- Minimal: the cover no longer runs past the bottom of a short window.
- HiFi: `Shift+F` and `i` no longer change settings that this theme does not show.

### Guitar tabs

- `Enter` marks the bar where you press it, also with a nudge set.
- A short title no longer loads another song's tab: "One" matched `Someone.gp`.
- A loop that ends after the recording does repeats.
- Closing and opening the panel no longer starts the beat analysis again.

### Building

- Built inside another project's repository, as the AUR does, Keet reports its own version.

## 2.4.0

### Music servers

Keet plays a Subsonic / OpenSubsonic server (Navidrome, Gonic, Airsonic-Advanced, Ampache) as a source, alongside or instead of folders. Add it to `config.json` under `servers`, with `name`, `url`, `user` and `password`.

- `keet home:` plays every song on the server named home, `keet home:Workout` one of its playlists, and `keet --list-servers` lists the servers and their playlists.
- Files stream as they are, with no transcoding, so gapless playback, the DSP chain, ReplayGain, exclusive mode and bit-perfect output work as they do for local files.
- Covers come from the server, lyrics from the stream's tags or LRCLIB. "Now playing" and play counts go back to the server (a song under 30 s never counts as a play).
- A server that drops out mid-song doesn't skip the song: Keet holds it and retries, then carries on where it stopped. A slow link pauses with `buffering…` instead of stuttering.
- Listings are compact: 50,000 songs take about 55 MB.

### Track changes

- Each title, format, verdict and clock changes when the track's first sound plays, not about half a second early.
- Next and seeks in a track's last seconds act on the song you hear.
- A seek near the end stays on the same song, without counting a new play.
- Exclusive mode and ASIO: every move to another track switches to the rate it needs, including after a broken file and after a quick double skip. Two quick presses are one clock change.
- Repeat-one switched on or off in a track's last seconds takes effect on that track.
- Short tracks after an ASIO clock change play instead of being dropped.
- LRCLIB and iTunes are asked only once a track has played 1.5 s, so skipping through songs no longer runs into LRCLIB's rate limit.

### Other

- Linux: memory freed after a server listing goes back to the system.

## 2.3.0

### New: ASIO output (Windows)

- Exclusive mode can play through the DAC's own ASIO driver instead of WASAPI exclusive: `--exclusive --asio` for one run, or name the device in `config.json` under `asio_devices` to keep it. `keet --list-devices` lists the installed drivers.
- Rate switching on interfaces that lock WASAPI exclusive to one rate. A Focusrite Scarlett, for example, now follows each track's rate, bit-perfect.
- Native DSD at every rate the driver offers, shown as `✓ bit-perfect · native DSD`.
- A missing or refusing driver falls back to WASAPI exclusive, with a notice. A driver that keeps another program's rate plays at that rate, resampled, and says so once.
- The README has a new section, "Exclusive Mode, DoP and ASIO", on which flags to use on each system.

### Focusrite and other interfaces that re-create their device

- Keet follows the device when its driver re-creates it on a rate change. Before, Keet lost the device and dropped to shared mode.
- Slow clock changes are waited for, and the status line says `ASIO: switching to 96000 Hz` meanwhile.
- Track starts are no longer clipped after a rate change.
- Starting while another program plays through the interface works.
- A resumed session reopens its saved exclusive device, not whatever the Windows default has become.

### Unplugging and recovery

- An unplugged exclusive DAC is looked for every half second for 2.5 s. Then Keet plays in shared mode on the default output, and returns to the DAC, exclusively, when it is back.
- Windows' own default-output changes no longer interrupt a shared stream that is still playing.
- A resume or recovery restarts the track exactly where it was.

### Fixes

- Windows: memory levels off at about 10 MB instead of creeping up over long sessions.
- Windows media flyout: an untagged track no longer shows the previous track's artist and album.
- DSD tracks show their own rate (`DSF DSD64 · 2.8 MHz`) instead of the stream's.
- The screen before an output opens shows the track being opened, not the previous track's format and verdict.
- `KEET_TRACE=0` (or off, false, no) turns tracing off.

## 2.2.0

### New: DSD playback (DSF and DFF)

- Linux: native, bit-perfect DSD in exclusive mode, up to DSD512, whenever the DAC's driver offers it. There is nothing to set up: just `--exclusive`.
- macOS and Windows: DSD over DoP, up to DSD256, to the DACs you name in `config.json` under `dop_devices`, or with `--dop` for a single run. No system reports whether a DAC accepts DoP, so Keet sends it only where you ask.
- Everywhere else DSD is converted to PCM, gapless across tracks. `dsd_filter` (`precise`, `minimum` or `standard`), `dsd_pcm_rate` (88.2, 176.4 or 352.8 kHz) and `dsd_gain_db` (0 to 6 dB) set how.
- Keet says why a track is converted in exclusive mode, and the screen shows the path: native DSD, DoP or `DSD → PCM`.
- Visualizations work with DSD, including DoP and native DSD.

### New: discrete surround (5.1, 7.1, quad)

- On an output with the channels, each channel plays on its own speaker, routed by position. On a stereo output, surround is downmixed. Set `"downmix": true` to always play it as stereo.
- The track info shows what is happening, for example `5.1 → 5.1` or `5.1 → stereo`.
- EQ, ReplayGain, balance and the limiter work on every channel. Crossfeed and the effects stay stereo-only, and Keet says so when it turns them off.

### Fixes

- Linux: memory no longer grows after DSD.
- Skipping back across a stream change (from DSD to PCM, for example) no longer cuts off the start of the track.
- Linux, exclusive mode: `--device` finds a DAC by its name (`--device "Fiio"`), not only by its `hw:` ID.
- macOS: extra outputs without a speaker label are no longer taken as surround speakers.

## 2.1.4

- Unplugging an exclusive DAC no longer leaves you in silence: Keet plays on in shared mode on the default output, then returns to the DAC as soon as it is plugged back in.
- Starting without the DAC connected plays in shared mode, with a notice. The next launch with it connected is exclusive again.
- Linux: exclusive mode works with PipeWire and PulseAudio running. Before, the card was always "busy".
- Linux: `--device` with a card works without `--exclusive` too, and the DAC is recognised by its card name, not its number.
- `KEET_TRACE=1 keet` writes device and recovery steps to `trace.log` in Keet's config folder, for reporting device problems.

## 2.1.3

- Windows installer: it shows its steps instead of closing silently, and the last page says how to start Keet. Running it again offers Repair and Remove.
- macOS: the cover in "now playing" no longer flickers.

## 2.1.2

- Windows: opened from the Start menu or by double-clicking `keet.exe`, Keet draws the cover and the spectrogram as real images (Sixel) in Windows Terminal, not in half-blocks.

## 2.1.1

- Resuming works from anywhere: a session started with a relative path (`keet .`) used to resume against the folder of the next launch.
- A missing music folder (an unplugged drive, a moved folder) opens the folder picker instead of ending Keet. Your settings are kept.
- Windows installer: the Start menu shortcut runs `keet.exe` directly.

## 2.1.0

### Guitar tabs

`g` opens the tab panel. It shows the guitar or bass part of a Guitar Pro 7/8 file (`.gp`) as tablature that scrolls with the song.

- Put the `.gp` file beside the track, named like it (`song.flac`, `song.gp`), or anywhere in the same folder with the song's title in its name. Keet never downloads tabs.
- Press `Enter` as bar 1 starts. From then on the tab follows the recording's beat. If it drifts, press `Enter` again on a later bar, move the last mark a bar with `,` and `.`, or nudge the timing with `a` and `d`. Marks are remembered for each track.
- `r` loops bars for practice: first press the start bar, second the end bar, third stops.
- Hammer-ons, slides, bends, vibrato, harmonics, palm muting and more are drawn, with a lyrics row under the rhythm. `n` switches between fret numbers and note names.
- Up and Down switch parts, Left and Right still seek, and `k` docks the panel.

### Windows installer

- Each release has an `.msi` next to the zip: per user, no admin prompt, `keet` on your PATH and a Start menu entry.
- Windows' media controls show Keet by name and icon instead of "Unknown app".

### Visualizations

- `Shift+V` steps back through the visualizations. Click one to go to the next, right-click to go back.

## 2.0.4

- Windows: pasting or dropping a folder onto Keet opens it. It used to be typed as key commands.
- Opening a file that isn't audio, or a folder with none, says so and keeps the dialog open. It used to end the session.
- Windows: the folder picker returns names with accents and other non-ASCII characters correctly.
- `Shift+W` asks before saving your settings as defaults.
- Windows: Caps Lock no longer turns plain keys into Shift commands.
- The galaxy visualization uses much less CPU while paused, and cymatics stops moving.
- Welcome screen: `--shuffle` and `--repeat` apply to the folder you choose, and quitting exits cleanly.

## 2.0.3

- Windows: Keet starts on a PC without the Visual C++ Redistributable.

## 2.0.2

- Keet is licensed under the GNU Affero General Public License v3.0 or later (AGPL-3.0-or-later).
- `keet --version` (or `-V`) prints the version.
- Every download includes the licence texts of the open-source crates Keet is built with.

## 2.0.0

The biggest update so far. The interface is rebuilt from the ground up, Hi-Fi is redesigned, and the library and lyrics become panels you can float or dock.

### New interface

- Only what changed is sent to the terminal: redraws are smoother, with no flicker.
- The library (`l`) and the lyrics (`y`) float over the running player. `k` docks one into the layout, `Shift+K` closes a docked one, and `Esc` hands the keys back.
- Mouse support: click or drag the progress bar to seek, click rows to select and double-click to play. Key hints, tabs, EQ bands and presets are clickable too. `m` turns the mouse on and off.

### Hi-Fi, redesigned

- An amber hi-fi stack: a transport with a seven-segment clock, a peak meter with signal lamps and a ten-octave spectrum, the graphic EQ always on screen, and a library that docks by itself when there is room.
- `b` switches every level display between an LED dot matrix and segmented bars.

### Lyrics

- `.lrc` files beside your tracks are read first, then embedded lyrics, then LRCLIB, whose answers are kept on disk.
- `save_lyrics_lrc` in `config.json` (off by default) saves synced lyrics from LRCLIB beside the track.
- The panel follows the song with the current line centred, and long lines wrap. `Enter` follows again after scrolling.

### More

- `Shift+W` saves the current settings as defaults in `config.json`.
- New `config.json` keys: `viz_fps`, `mouse`, `viz_style`, `docked`, `sixel_cell`, `save_lyrics_lrc`.
- The EQ editor shows effects, crossfeed, balance and ReplayGain beneath the bands, in every theme.
