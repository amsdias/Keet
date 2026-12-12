//! An opt-in trace for device problems: with `KEET_TRACE` set, `trace!`
//! appends a timestamped line (seconds since start, thread name) to
//! `<config>/trace.log`. Off, it costs one cached check. Never from the
//! audio callback (file I/O): recovery, device listing and the reservation
//! steps are where a stall can hide.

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
        std::env::var_os("KEET_TRACE")?;
        let dir = crate::playlist::keet_config_dir()?;
        std::fs::create_dir_all(&dir).ok()?;
        let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("trace.log")).ok()?;
        Some(Sink { start: Instant::now(), file: Mutex::new(file) })
    })
    .as_ref()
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

/// `trace!("…", args)`: a line in trace.log when `KEET_TRACE` is set.
macro_rules! trace {
    ($($arg:tt)*) => {
        if $crate::trace::on() {
            $crate::trace::line(format_args!($($arg)*));
        }
    };
}
pub(crate) use trace;
