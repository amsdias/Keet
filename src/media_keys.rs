use std::sync::Arc;
use std::time::Duration;

use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata,
    MediaPlayback, MediaPosition, PlatformConfig, SeekDirection,
};

use crate::state::PlayerState;

pub fn setup(state: Arc<PlayerState>) -> Option<MediaControls> {
    // Before the window below: the ID is taken when a window is made.
    set_app_id();
    let config = PlatformConfig {
        dbus_name: "keet",
        display_name: "Keet",
        hwnd: platform_hwnd(),
    };

    let mut controls = MediaControls::new(config).ok()?;

    controls.attach(move |event: MediaControlEvent| handle_event(&state, event)).ok()?;

    Some(controls)
}

/// What a media key (or the OS now-playing widget) does to the player. Kept
/// apart from the OS callback so it can be tested.
fn handle_event(state: &PlayerState, event: MediaControlEvent) {
    match event {
        // Play and Pause name a STATE: setting it outright means a repeat
        // press, or one racing a keyboard toggle, cannot invert it.
        MediaControlEvent::Play => state.set_paused(false),
        MediaControlEvent::Pause => state.set_paused(true),
        MediaControlEvent::Toggle => state.toggle_pause(),
        MediaControlEvent::Next => state.next(),
        MediaControlEvent::Previous => state.prev(),
        MediaControlEvent::Stop => state.quit(),
        MediaControlEvent::Seek(dir) => {
            state.seek(match dir {
                SeekDirection::Forward => 10,
                SeekDirection::Backward => -10,
            });
        }
        MediaControlEvent::SeekBy(dir, dur) => {
            let ms = dur.as_millis() as i64;
            state.seek_request.fetch_add(match dir {
                SeekDirection::Forward => ms,
                SeekDirection::Backward => -ms,
            }, std::sync::atomic::Ordering::Relaxed);
        }
        // A position is absolute: it replaces any seek still pending.
        MediaControlEvent::SetPosition(pos) => {
            state.seek_to_offset(pos.0.as_secs_f64() - state.time_secs());
        }
        _ => return,
    }
    // The screen changes (▶/‖, the clock): a frame at once, not at the idle
    // rate. (This runs inside the OS event pump, or on D-Bus's thread.)
    state.note_remote_change();
}

pub fn update_metadata(
    controls: &mut MediaControls,
    title: &str,
    artist: Option<&str>,
    album: Option<&str>,
    duration_secs: f64,
    cover_url: Option<&str>,
) {
    // Always set, empty when untagged: Windows keeps any field not given, and
    // showed the last track's artist and album under an untagged one.
    let metadata = |cover_url| MediaMetadata {
        title: Some(title),
        artist: Some(artist.unwrap_or("")),
        album: Some(album.unwrap_or("")),
        cover_url,
        duration: if duration_secs > 0.0 {
            Some(Duration::from_secs_f64(duration_secs))
        } else {
            None
        },
    };
    // On Windows a cover that fails ends the call before anything is shown:
    // the title matters more than the picture.
    if controls.set_metadata(metadata(cover_url)).is_err() && cover_url.is_some() {
        let _ = controls.set_metadata(metadata(None));
    }
}

pub fn update_playback(controls: &mut MediaControls, paused: bool, position_secs: f64) {
    let progress = Some(MediaPosition(Duration::from_secs_f64(position_secs.max(0.0))));
    let playback = if paused {
        MediaPlayback::Paused { progress }
    } else {
        MediaPlayback::Playing { progress }
    };
    let _ = controls.set_playback(playback);
}

/// Pump the platform event loop so media control callbacks get dispatched.
/// Must be called periodically from the main thread.
#[cfg(target_os = "macos")]
pub fn poll() {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source_handled: u8) -> i32;
    }
    // kCFRunLoopDefaultMode
    extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
    }
    unsafe {
        let _main_loop = CFRunLoopGetMain();
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.001, 1);
    }
}

#[cfg(target_os = "windows")]
pub fn poll() {
    use std::ffi::c_void;
    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)] // mirrors the Win32 type name
    struct MSG {
        hwnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }
    extern "system" {
        fn PeekMessageW(msg: *mut MSG, hwnd: *mut c_void, filter_min: u32, filter_max: u32, remove: u32) -> i32;
        fn TranslateMessage(msg: *const MSG) -> i32;
        fn DispatchMessageW(msg: *const MSG) -> isize;
    }
    const PM_REMOVE: u32 = 0x0001;
    let mut msg = std::mem::MaybeUninit::<MSG>::zeroed();
    unsafe {
        while PeekMessageW(msg.as_mut_ptr(), std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            let msg = msg.assume_init_ref();
            TranslateMessage(msg);
            DispatchMessageW(msg);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn poll() {
    // No-op on Linux — MPRIS uses D-Bus background threads
}

#[cfg(target_os = "windows")]
fn platform_hwnd() -> Option<*mut std::ffi::c_void> {
    // SMTC requires a window owned by our process. Console windows belong to
    // conhost.exe/Windows Terminal, so GetConsoleWindow() doesn't work.
    // Create a hidden message-only window instead.
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        wnd_proc: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize,
        cls_extra: i32,
        wnd_extra: i32,
        instance: *mut c_void,
        icon: *mut c_void,
        cursor: *mut c_void,
        background: *mut c_void,
        menu_name: *const u16,
        class_name: *const u16,
        icon_sm: *mut c_void,
    }

    extern "system" {
        fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            ex_style: u32, class_name: *const u16, window_name: *const u16,
            style: u32, x: i32, y: i32, w: i32, h: i32,
            parent: *mut c_void, menu: *mut c_void, instance: *mut c_void, param: *mut c_void,
        ) -> *mut c_void;
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    unsafe extern "system" fn wnd_proc(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    // Encode "KeetSMTC" as UTF-16
    let class_name: Vec<u16> = "KeetSMTC\0".encode_utf16().collect();
    let instance = unsafe { GetModuleHandleW(ptr::null()) };

    let wc = WndClassExW {
        cb_size: std::mem::size_of::<WndClassExW>() as u32,
        style: 0,
        wnd_proc,
        cls_extra: 0,
        wnd_extra: 0,
        instance,
        icon: ptr::null_mut(),
        cursor: ptr::null_mut(),
        background: ptr::null_mut(),
        menu_name: ptr::null(),
        class_name: class_name.as_ptr(),
        icon_sm: ptr::null_mut(),
    };

    unsafe { RegisterClassExW(&wc) };

    extern "system" {
        fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
    }

    // Create a real top-level window (SMTC rejects message-only windows).
    // WS_OVERLAPPEDWINDOW = 0x00CF0000, but never shown — invisible to user.
    const WS_OVERLAPPEDWINDOW: u32 = 0x00CF0000;
    let hwnd = unsafe {
        CreateWindowExW(
            0, class_name.as_ptr(), class_name.as_ptr(),
            WS_OVERLAPPEDWINDOW, 0, 0, 0, 0,
            ptr::null_mut(), ptr::null_mut(), instance, ptr::null_mut(),
        )
    };

    // Ensure it stays hidden (SW_HIDE = 0)
    if !hwnd.is_null() {
        unsafe { ShowWindow(hwnd, 0); }
    }

    if hwnd.is_null() { None } else { Some(hwnd) }
}

#[cfg(not(target_os = "windows"))]
fn platform_hwnd() -> Option<*mut std::ffi::c_void> {
    None
}

/// Give the process an app ID, so Windows's media flyout can name it: without
/// one it says "Unknown app". The name comes from a Start menu shortcut carrying
/// the ID (`HKCU\Software\Classes\AppUserModelId`'s `DisplayName` is not read:
/// tried); winget's portable install makes none.
/// The console window is the terminal's, so taskbar grouping is unaffected.
#[cfg(target_os = "windows")]
fn set_app_id() {
    #[link(name = "shell32")]
    extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
    }
    // As winget names the package.
    let id: Vec<u16> = "amsdias.Keet".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { SetCurrentProcessExplicitAppUserModelID(id.as_ptr()) };
}

#[cfg(not(target_os = "windows"))]
fn set_app_id() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_media_key_asks_for_a_frame() {
        // Its change (▶/‖, the clock after a seek) showed up to 250 ms late
        // on a still screen.
        let state = PlayerState::new();
        assert!(!state.take_remote_change());
        handle_event(&state, MediaControlEvent::Toggle);
        assert!(state.take_remote_change(), "noted");
        assert!(!state.take_remote_change(), "taken once");
        handle_event(&state, MediaControlEvent::SetPosition(souvlaki::MediaPosition(std::time::Duration::from_secs(5))));
        assert!(state.take_remote_change());
    }

    #[test]
    fn play_and_pause_set_a_state_toggle_flips_it() {
        let st = PlayerState::new();
        handle_event(&st, MediaControlEvent::Pause);
        assert!(st.is_paused());
        // Pause again stays paused (a check-then-toggle could flip it back).
        handle_event(&st, MediaControlEvent::Pause);
        assert!(st.is_paused());
        handle_event(&st, MediaControlEvent::Play);
        handle_event(&st, MediaControlEvent::Play);
        assert!(!st.is_paused());
        handle_event(&st, MediaControlEvent::Toggle);
        assert!(st.is_paused());
    }

    #[test]
    fn track_keys_skip_and_stop_quits() {
        let st = PlayerState::new();
        handle_event(&st, MediaControlEvent::Next);
        assert!(st.take_skip_next());
        handle_event(&st, MediaControlEvent::Previous);
        assert!(st.take_skip_prev());
        assert!(!st.should_quit());
        handle_event(&st, MediaControlEvent::Stop);
        assert!(st.should_quit(), "Stop quits (a deliberate choice: Pause covers stopping)");
    }

    #[test]
    fn seeks_are_relative_and_accumulate() {
        let st = PlayerState::new();
        handle_event(&st, MediaControlEvent::Seek(SeekDirection::Forward));
        handle_event(&st, MediaControlEvent::Seek(SeekDirection::Backward));
        handle_event(&st, MediaControlEvent::Seek(SeekDirection::Backward));
        assert_eq!(st.take_seek(), -10.0);
        handle_event(&st, MediaControlEvent::SeekBy(SeekDirection::Forward, Duration::from_secs(25)));
        assert_eq!(st.take_seek(), 25.0);
        handle_event(&st, MediaControlEvent::SeekBy(SeekDirection::Backward, Duration::from_millis(2500)));
        assert_eq!(st.take_seek(), -2.5);
        // An absolute position becomes a seek relative to the clock (0 here).
        handle_event(&st, MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs_f64(42.4))));
        assert_eq!(st.take_seek(), 42.4, "a position keeps its fraction");
        // Two drags before the first lands: the second position wins, it is
        // not added to the first (that overshot to 72 s).
        handle_event(&st, MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(42))));
        handle_event(&st, MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(30))));
        assert_eq!(st.take_seek(), 30.0);
    }
}
