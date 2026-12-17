//! An opt-in trace for device problems: with `KEET_TRACE` on, `trace!`
//! appends a timestamped line (seconds since start, thread name) to
//! `<config>/trace.log`. Off, it costs one cached check. Never from the
//! audio callback (file I/O): recovery, device listing and the reservation
//! steps are where a stall can hide. Any value turns it on but an empty one
//! and `0`, `false`, `off`, `no` (any case, `wanted`): it can stay set.

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Sink {
    start: Instant,
    file: Mutex<std::fs::File>,
}

fn sink() -> Option<&'static Sink> {
    static SINK: OnceLock<Option<Sink>> = OnceLock::new();
    SINK.get_or_init(|| {
        if !wanted(std::env::var_os("KEET_TRACE").as_deref()) {
            return None;
        }
        let dir = crate::playlist::keet_config_dir()?;
        std::fs::create_dir_all(&dir).ok()?;
        let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("trace.log")).ok()?;
        Some(Sink { start: Instant::now(), file: Mutex::new(file) })
    })
    .as_ref()
}

/// Whether `KEET_TRACE`'s value asks for the trace.
fn wanted(value: Option<&std::ffi::OsStr>) -> bool {
    let Some(v) = value else { return false };
    let v = v.to_string_lossy();
    let v = v.trim();
    !(v.is_empty() || ["0", "false", "off", "no"].iter().any(|off| v.eq_ignore_ascii_case(off)))
}

/// Whether tracing is on (to skip building a message nobody reads).
pub fn on() -> bool {
    sink().is_some()
}

pub fn line(msg: std::fmt::Arguments) {
    let Some(s) = sink() else { return };
    let t = s.start.elapsed().as_secs_f64();
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("?");
    if let Ok(mut f) = s.file.lock() {
        let _ = writeln!(f, "{t:10.3} [{name}] {msg}");
    }
}

/// `trace!("…", args)`: a line in trace.log when `KEET_TRACE` is on.
macro_rules! trace {
    ($($arg:tt)*) => {
        if $crate::trace::on() {
            $crate::trace::line(format_args!($($arg)*));
        }
    };
}
pub(crate) use trace;

#[cfg(test)]
mod tests {
    #[test]
    fn keet_trace_is_on_only_when_its_value_says_so() {
        use std::ffi::OsStr;
        for on in ["1", "yes", "true", "on", "TRUE", "2", "verbose"] {
            assert!(super::wanted(Some(OsStr::new(on))), "{on:?} should turn it on");
        }
        for off in ["", "0", "false", "off", "no", "FALSE", "Off", " 0 "] {
            assert!(!super::wanted(Some(OsStr::new(off))), "{off:?} should leave it off");
        }
        assert!(!super::wanted(None));
    }
}
