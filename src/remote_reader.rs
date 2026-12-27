//! A seekable byte source over an HTTP stream (a server's song), for
//! symphonia.
//!
//! A fetch thread reads the body into a window that runs at most `2 × CHUNK`
//! ahead of the reader; `read` waits for it in `WAIT_SLICE` slices, marking
//! `waiting` meanwhile and giving up as soon as `cancel()` says so (quit, a
//! skip, a jump: the producer's join must not wait on a silent server). A seek
//! inside the window moves in it, anywhere else restarts the fetch with
//! `Range: bytes=N-`. A body that stops early is resumed from where it
//! stopped, `RESUME_TRIES` times in a row before the read fails.
//!
//! URLs here carry credentials: nothing in this file logs one.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const CHUNK: usize = 512 * 1024;
pub const RESUME_TRIES: u32 = 3;
pub const WAIT_SLICE: Duration = Duration::from_millis(100);
/// Between a failed fetch and its resume.
const RESUME_PAUSE: Duration = Duration::from_secs(1);
/// A connection that sends nothing for this long is dropped and resumed.
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Kept behind the reader, so a format's small step back is no new request.
const KEEP_BEHIND: usize = 64 * 1024;

/// What the reader raises for a failure of the network (not of the file).
#[derive(Debug)]
pub struct NetworkError(pub String);

impl std::fmt::Display for NetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NetworkError {}

fn network(why: impl Into<String>) -> io::Error {
    io::Error::other(NetworkError(why.into()))
}

/// Connect, timeout, reset, a 5xx, resumes run out, a cancelled wait — not a
/// 404, which is the file's absence.
pub fn is_network_error(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<NetworkError>())
}

/// How a stream is asked for: its URL, and the `Authorization` header of a
/// server that takes the sign-in there (Subsonic's is in the URL).
#[derive(Clone, PartialEq)]
#[cfg_attr(test, derive(Debug))]
pub struct Stream {
    pub url: String,
    pub auth: Option<String>,
}

/// Where the stream is: `None` asks for it now, `Some(stream)` for another
/// one after the server refused the sign-in in that one (None: there is none).
/// Called on the threads that wait for the network, and may wait for it too.
pub type Address = Arc<dyn Fn(Option<&Stream>) -> Option<Stream> + Send + Sync>;

#[derive(Clone)]
enum Failure {
    NotFound,
    /// The sign-in is not good.
    Refused,
    Network(String),
}

impl Failure {
    fn to_io(&self) -> io::Error {
        match self {
            Failure::NotFound => io::Error::new(io::ErrorKind::NotFound, "not on the server"),
            Failure::Refused => network("the server answered HTTP 401"),
            Failure::Network(why) => network(why.clone()),
        }
    }
}

/// The bytes fetched so far, from file offset `start`.
struct Window {
    start: u64,
    data: VecDeque<u8>,
    /// Where the reader is.
    pos: u64,
    /// The fetch reached the end of the file.
    done: bool,
    failed: Option<Failure>,
    /// Bumped by every restart (a seek out of the window, the reader dropped):
    /// a fetch thread of an older generation stops.
    gen: u64,
}

impl Window {
    fn end(&self) -> u64 {
        self.start + self.data.len() as u64
    }
}

struct Shared {
    window: Mutex<Window>,
    moved: Condvar,
}

pub struct RemoteReader {
    address: Address,
    shared: Arc<Shared>,
    len: Option<u64>,
    seekable: bool,
    cancel: Arc<dyn Fn() -> bool + Send + Sync>,
    waiting: Arc<AtomicBool>,
}

/// The stream from `at`, asked for anew when its sign-in is refused:
/// the first may be one another Keet saved, no longer good either.
fn request(address: &Address, at: u64) -> Result<ureq::http::Response<ureq::Body>, Failure> {
    let mut stream = address(None).ok_or(Failure::NotFound)?;
    for _ in 0..2 {
        match get(&stream, at) {
            Err(Failure::Refused) => stream = address(Some(&stream)).ok_or(Failure::Refused)?,
            answer => return answer,
        }
    }
    get(&stream, at)
}

/// GET `stream` from `at` (a Range request past 0).
fn get(stream: &Stream, at: u64) -> Result<ureq::http::Response<ureq::Body>, Failure> {
    let mut req = crate::lyrics::http_agent()
        .get(&stream.url)
        // Ranges index the file itself, never a compressed body.
        .header("Accept-Encoding", "identity");
    if let Some(auth) = &stream.auth {
        req = req.header("Authorization", auth);
    }
    if at > 0 {
        req = req.header("Range", format!("bytes={at}-"));
    }
    let resp = req
        .config()
        .http_status_as_error(false)
        // A track's body can take minutes (it is read as it plays): no total
        // budget, a silent connection is what fails.
        .timeout_recv_body(None)
        .timeout_per_read(Some(READ_TIMEOUT))
        .build()
        .call()
        .map_err(|_| Failure::Network("the server does not answer".into()))?;
    match resp.status().as_u16() {
        200 | 206 if is_message(&resp) => Err(refusal(resp)),
        200 | 206 => Ok(resp),
        401 => Err(Failure::Refused),
        404 => Err(Failure::NotFound),
        s => Err(Failure::Network(format!("the server answered HTTP {s}"))),
    }
}

/// JSON or XML where a song was asked for: Subsonic sends its errors so, with
/// HTTP 200. Only these two: servers name audio in all sorts of ways.
fn is_message(resp: &ureq::http::Response<ureq::Body>) -> bool {
    let kind = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    kind.split(';').next().is_some_and(|t| t.contains("json") || t.contains("xml"))
}

/// What such an answer says: the song is not there, or the server is in
/// trouble (asked again, as when it is gone).
fn refusal(resp: ureq::http::Response<ureq::Body>) -> Failure {
    use crate::{server::ServerError, subsonic::parse_response};
    let text = resp.into_body().with_config().limit(64 * 1024).read_to_string().unwrap_or_default();
    match parse_response(&text) {
        Err(ServerError::NotFound) => Failure::NotFound,
        Err(e) => Failure::Network(e.to_string()),
        Ok(_) => Failure::Network("the server sent no audio".into()),
    }
}

pub fn open(address: Address, cancel: Arc<dyn Fn() -> bool + Send + Sync>, waiting: Arc<AtomicBool>) -> Result<RemoteReader, io::Error> {
    // Asked on a thread of its own, so a server that takes the connection and
    // never answers cannot hold the producer (and main's join) for the
    // request's timeouts: a cancel lets go at once, the thread ends by itself.
    let (tx, rx) = std::sync::mpsc::channel();
    let asked = Arc::clone(&address);
    std::thread::spawn(move || {
        let _ = tx.send(request(&asked, 0));
    });
    let resp = loop {
        match rx.recv_timeout(WAIT_SLICE) {
            Ok(r) => break r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !cancel() => waiting.store(true, Ordering::Relaxed),
            Err(_) => break Err(Failure::Network("cancelled".into())),
        }
    };
    waiting.store(false, Ordering::Relaxed);
    let resp = resp.map_err(|f| f.to_io())?;
    let header = |k: &str| resp.headers().get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
    let len = header("content-length").and_then(|v| v.trim().parse().ok());
    let seekable = header("accept-ranges").is_some_and(|v| v.split(',').any(|r| r.trim().eq_ignore_ascii_case("bytes")));
    let shared = Arc::new(Shared {
        window: Mutex::new(Window { start: 0, data: VecDeque::new(), pos: 0, done: false, failed: None, gen: 0 }),
        moved: Condvar::new(),
    });
    let reader = RemoteReader { address, shared, len, seekable, cancel, waiting };
    reader.spawn_fetch(0, 0, Some(resp.into_body().into_reader()));
    Ok(reader)
}

impl RemoteReader {
    fn spawn_fetch(&self, gen: u64, from: u64, body: Option<ureq::BodyReader<'static>>) {
        let (address, shared, len, seekable) = (Arc::clone(&self.address), Arc::clone(&self.shared), self.len, self.seekable);
        std::thread::spawn(move || fetch(&address, &shared, gen, from, len, seekable, body));
    }
}

/// The fetch thread: fill the window from `from` until the end, a failure,
/// or a newer generation.
fn fetch(address: &Address, shared: &Shared, gen: u64, from: u64, len: Option<u64>, seekable: bool, mut body: Option<ureq::BodyReader<'static>>) {
    let stale = |w: &Window| w.gen != gen;
    let fail = |f: Failure| {
        if let Ok(mut w) = shared.window.lock() {
            if !stale(&w) {
                w.failed = Some(f);
                shared.moved.notify_all();
            }
        }
    };
    let mut at = from;
    let mut tries = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut reader = match body.take() {
            Some(b) => b,
            None => match request(address, at) {
                Ok(resp) => {
                    let skip = if resp.status().as_u16() == 200 { at } else { 0 };
                    let mut r = resp.into_body().into_reader();
                    // A server that ignored the range sent the file from 0.
                    if skip > 0 && io::copy(&mut (&mut r).take(skip), &mut io::sink()).ok() != Some(skip) {
                        return fail(Failure::Network("the server stopped sending".into()));
                    }
                    r
                }
                Err(Failure::NotFound) => return fail(Failure::NotFound),
                Err(f) => {
                    tries += 1;
                    if tries > RESUME_TRIES || !seekable {
                        return fail(f);
                    }
                    if !pause(shared, gen) {
                        return;
                    }
                    continue;
                }
            },
        };
        let mut got = 0usize;
        let ended = loop {
            // Wait for room: the window runs at most 2 × CHUNK ahead.
            {
                let Ok(mut w) = shared.window.lock() else { return };
                while !stale(&w) && w.end().saturating_sub(w.pos) > (2 * CHUNK) as u64 {
                    w = match shared.moved.wait(w) {
                        Ok(w) => w,
                        Err(_) => return,
                    };
                }
                if stale(&w) {
                    return;
                }
            }
            match reader.read(&mut buf) {
                Ok(0) => break len.is_none_or(|l| at >= l),
                Ok(n) => {
                    let Ok(mut w) = shared.window.lock() else { return };
                    if stale(&w) {
                        return;
                    }
                    w.data.extend(&buf[..n]);
                    at += n as u64;
                    got += n;
                    shared.moved.notify_all();
                }
                Err(_) => break false,
            }
        };
        if ended {
            if let Ok(mut w) = shared.window.lock() {
                if !stale(&w) {
                    w.done = true;
                    shared.moved.notify_all();
                }
            }
            return;
        }
        // Stopped early: resume where it stopped. A run that brought real
        // progress starts the count again (a long track over a flaky link
        // may drop more than three times in all).
        if got >= CHUNK {
            tries = 0;
        }
        tries += 1;
        if tries > RESUME_TRIES || !seekable {
            return fail(Failure::Network("the server stopped sending".into()));
        }
        if !pause(shared, gen) {
            return;
        }
    }
}

/// Wait `RESUME_PAUSE` unless the generation moves on; false if it did.
fn pause(shared: &Shared, gen: u64) -> bool {
    let Ok(w) = shared.window.lock() else { return false };
    match shared.moved.wait_timeout_while(w, RESUME_PAUSE, |w| w.gen == gen) {
        Ok((w, _)) => w.gen == gen,
        Err(_) => false,
    }
}

impl Read for RemoteReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut w = self.shared.window.lock().map_err(|_| network("reader poisoned"))?;
        let result = loop {
            if w.pos < w.end() {
                let from = (w.pos - w.start) as usize;
                let n = out.len().min(w.data.len() - from);
                for (o, b) in out[..n].iter_mut().zip(w.data.range(from..from + n)) {
                    *o = *b;
                }
                w.pos += n as u64;
                // Drop what is well behind the reader.
                let behind = (w.pos - w.start) as usize;
                if behind > KEEP_BEHIND {
                    let drop = behind - KEEP_BEHIND;
                    w.data.drain(..drop);
                    w.start += drop as u64;
                }
                self.shared.moved.notify_all();
                break Ok(n);
            }
            if w.done || self.len.is_some_and(|l| w.pos >= l) {
                break Ok(0);
            }
            if let Some(f) = &w.failed {
                break Err(f.to_io());
            }
            if (self.cancel)() {
                break Err(network("cancelled"));
            }
            self.waiting.store(true, Ordering::Relaxed);
            w = match self.shared.moved.wait_timeout(w, WAIT_SLICE) {
                Ok((w, _)) => w,
                Err(_) => break Err(network("reader poisoned")),
            };
        };
        self.waiting.store(false, Ordering::Relaxed);
        result
    }
}

impl Seek for RemoteReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let mut w = self.shared.window.lock().map_err(|_| network("reader poisoned"))?;
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => w.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.len.and_then(|l| l.checked_add_signed(d)),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        if (w.start..=w.end()).contains(&target) || self.len.is_some_and(|l| target >= l) {
            // In the window, or at/past the end (reads give 0): no request.
            w.pos = target;
            return Ok(target);
        }
        if !self.seekable {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the server cannot seek in this stream"));
        }
        w.gen += 1;
        let gen = w.gen;
        w.start = target;
        w.pos = target;
        w.data.clear();
        w.done = false;
        w.failed = None;
        self.shared.moved.notify_all();
        drop(w);
        self.spawn_fetch(gen, target, None);
        Ok(target)
    }
}

impl Drop for RemoteReader {
    fn drop(&mut self) {
        // The fetch thread stops at its next look (a read in flight ends by
        // READ_TIMEOUT at the latest).
        if let Ok(mut w) = self.shared.window.lock() {
            w.gen += 1;
            self.shared.moved.notify_all();
        }
    }
}

impl symphonia::core::io::MediaSource for RemoteReader {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::io::MediaSource;
    use crate::fake_http::{FakeServer, Req, Resp};
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    fn body(len: usize) -> Vec<u8> {
        let mut x = 0x2545_f491_u32;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    type RangeLog = Arc<Mutex<Vec<Option<(u64, Option<u64>)>>>>;

    /// A server of `data` that honours ranges; `tweak` may change each answer
    /// (by request number), and every request's range is logged.
    fn serve(data: Vec<u8>, ranges: bool, tweak: impl Fn(usize, Resp) -> Resp + Send + Sync + 'static) -> (FakeServer, RangeLog) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        let fake = FakeServer::start(move |r: &Req| {
            let n = {
                let mut l = seen.lock().unwrap();
                l.push(r.range);
                l.len() - 1
            };
            let mut resp = match r.range.filter(|_| ranges) {
                Some((a, _)) => Resp { status: 206, body: data[a as usize..].to_vec(), ..Default::default() },
                None => Resp::ok(data.clone()),
            };
            if ranges {
                resp.headers.push(("Accept-Ranges".into(), "bytes".into()));
            }
            tweak(n, resp)
        });
        (fake, log)
    }

    fn never() -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(|| false)
    }

    /// An address that stays as it is, refused or not.
    fn fixed(url: String) -> Address {
        Arc::new(move |refused| refused.is_none().then(|| Stream { url: url.clone(), auth: None }))
    }

    fn reader(url: &str) -> io::Result<RemoteReader> {
        open(fixed(format!("{url}/rest/stream?id=1")), never(), Arc::new(AtomicBool::new(false)))
    }

    /// `k=a`, and `k=b` once an address was refused.
    fn renewed(url: String) -> Address {
        let refused_once = AtomicBool::new(false);
        Arc::new(move |refused| {
            refused_once.fetch_or(refused.is_some(), Ordering::SeqCst);
            let k = if refused_once.load(Ordering::SeqCst) { "b" } else { "a" };
            Some(Stream { url: format!("{url}/s?k={k}"), auth: None })
        })
    }

    /// `data` with ranges, to `takes(request number, k)` only; the rest get 401.
    fn guarded(data: Vec<u8>, takes: impl Fn(usize, &str) -> bool + Send + Sync + 'static) -> (FakeServer, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let fake = FakeServer::start(move |r: &Req| {
            if !takes(count.fetch_add(1, Ordering::SeqCst), &r.query["k"]) {
                return Resp::status(401);
            }
            let from = r.range.map_or(0, |(a, _)| a as usize);
            let headers = vec![("Accept-Ranges".into(), "bytes".into())];
            Resp { status: if from > 0 { 206 } else { 200 }, headers, body: data[from..].to_vec(), ..Default::default() }
        });
        (fake, asked)
    }

    #[test]
    fn a_refused_stream_is_opened_with_a_new_address() {
        let data = body(100_000);
        let (fake, _) = guarded(data.clone(), |_, k| k == "b");
        let mut r = open(renewed(fake.url()), never(), Arc::new(AtomicBool::new(false))).unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert!(got == data);
    }

    #[test]
    fn a_seek_refused_mid_song_goes_on() {
        let data = body(3 << 20);
        let (fake, _) = guarded(data.clone(), |n, k| if n == 0 { k == "a" } else { k == "b" });
        let mut r = open(renewed(fake.url()), never(), Arc::new(AtomicBool::new(false))).unwrap();
        r.read_exact(&mut [0u8; 1000]).unwrap();
        r.seek(SeekFrom::Start(2_500_000)).unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert!(got == data[2_500_000..], "{} bytes", got.len());
    }

    #[test]
    fn a_stream_refused_every_time_is_the_servers_trouble() {
        let (fake, asked) = guarded(Vec::new(), |_, _| false);
        let e = open(renewed(fake.url()), never(), Arc::new(AtomicBool::new(false))).err().unwrap();
        assert!(is_network_error(&e) && e.to_string().contains("HTTP 401"), "{e}");
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn reads_the_whole_body_byte_identical() {
        let data = body(3 << 20);
        let (fake, _) = serve(data.clone(), true, |_, r| r);
        let mut r = reader(&fake.url()).unwrap();
        assert_eq!(r.byte_len(), Some(data.len() as u64));
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert!(got == data, "{} bytes read of {}", got.len(), data.len());
    }

    #[test]
    fn a_seek_reads_from_the_new_offset() {
        let data = body(3 << 20);
        let (fake, log) = serve(data.clone(), true, |_, r| r);
        let mut r = reader(&fake.url()).unwrap();
        assert!(r.is_seekable());
        assert_eq!(r.seek(SeekFrom::Start(2_000_000)).unwrap(), 2_000_000);
        let mut got = [0u8; 100];
        r.read_exact(&mut got).unwrap();
        assert_eq!(got[..], data[2_000_000..2_000_100]);
        assert!(log.lock().unwrap().contains(&Some((2_000_000, None))), "{:?}", log.lock().unwrap());
        // Back to the start and a little forward: still the right bytes.
        r.seek(SeekFrom::Start(10)).unwrap();
        r.read_exact(&mut got).unwrap();
        assert_eq!(got[..], data[10..110]);
        r.seek(SeekFrom::End(-50)).unwrap();
        let mut tail = Vec::new();
        r.read_to_end(&mut tail).unwrap();
        assert_eq!(tail[..], data[data.len() - 50..]);
    }

    #[test]
    fn no_ranges_means_not_seekable() {
        let data = body(100_000);
        let (fake, _) = serve(data.clone(), false, |_, r| r);
        let r = reader(&fake.url()).unwrap();
        assert!(!r.is_seekable());
        assert_eq!(r.byte_len(), Some(100_000));
    }

    #[test]
    fn an_error_sent_in_place_of_a_song_is_an_error() {
        for (code, gone) in [(70, true), (40, false), (0, false)] {
            let fake = FakeServer::start(move |_: &Req| Resp::refused(code));
            let e = reader(&fake.url()).err().unwrap_or_else(|| panic!("error {code} opened as a song"));
            assert_eq!((e.kind() == io::ErrorKind::NotFound, is_network_error(&e)), (gone, !gone), "error {code}: {e}");
        }
    }

    #[test]
    fn an_error_on_a_resume_is_asked_again() {
        let data = body(3 << 20);
        let (fake, _) = serve(data.clone(), true, |n, mut r| match n {
            0 => {
                r.close_after = Some(1 << 20);
                r
            }
            1 => Resp::refused(0),
            _ => r,
        });
        let mut got = Vec::new();
        reader(&fake.url()).unwrap().read_to_end(&mut got).unwrap();
        assert!(got == data, "{} bytes read of {}", got.len(), data.len());
    }

    #[test]
    fn a_dropped_connection_resumes_where_it_stopped() {
        let data = body(3 << 20);
        let (fake, log) = serve(data.clone(), true, |n, mut r| {
            if n == 0 {
                r.close_after = Some(1 << 20);
            }
            r
        });
        let mut r = reader(&fake.url()).unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert!(got == data, "{} bytes read of {}", got.len(), data.len());
        assert_eq!(log.lock().unwrap()[1], Some((1 << 20, None)));
    }

    #[test]
    fn retries_run_out_as_a_network_error() {
        let (fake, _) = serve(body(100_000), true, |_, mut r| {
            r.close_after = Some(10);
            r
        });
        let mut r = reader(&fake.url()).unwrap();
        let e = r.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(is_network_error(&e), "{e:?}");
    }

    #[test]
    fn a_404_is_not_a_network_error() {
        let fake = FakeServer::start(|_: &Req| Resp::status(404));
        let e = reader(&fake.url()).err().unwrap();
        assert!(!is_network_error(&e) && e.kind() == io::ErrorKind::NotFound, "{e:?}");
        // Nothing listening: a network error.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(is_network_error(&reader(&format!("http://127.0.0.1:{port}")).err().unwrap()));
    }

    #[test]
    fn stalled_read_returns_when_cancelled() {
        let (fake, _) = serve(body(100_000), true, |_, mut r| {
            r.stall_after = Some(1000);
            r
        });
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let waiting = Arc::new(AtomicBool::new(false));
        let mut r = open(fixed(format!("{}/rest/stream?id=1", fake.url())), Arc::new(move || flag.load(Ordering::Relaxed)), Arc::clone(&waiting)).unwrap();
        let watch = Arc::clone(&waiting);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let was_waiting = watch.load(Ordering::Relaxed);
            cancelled.store(true, Ordering::Relaxed);
            (Instant::now(), was_waiting)
        });
        let e = r.read_to_end(&mut Vec::new()).unwrap_err();
        let done = Instant::now();
        let (at, was_waiting) = setter.join().unwrap();
        assert!(is_network_error(&e));
        assert!(was_waiting, "waiting is set while the read waits");
        assert!(done.duration_since(at) < Duration::from_millis(500));
        assert!(!waiting.load(Ordering::Relaxed), "and cleared when it returns");
    }

    #[test]
    fn a_silent_open_returns_when_cancelled() {
        // A server that takes the connection and never answers.
        let fake = FakeServer::start(|_: &Req| {
            std::thread::sleep(Duration::from_secs(5));
            Resp::status(503)
        });
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&flag);
        let waiting = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            setter.store(true, Ordering::Relaxed);
        });
        let asked = std::time::Instant::now();
        let r = open(fixed(format!("{}/rest/stream?id=1", fake.url())), Arc::new(move || cancel.load(Ordering::Relaxed)), Arc::clone(&waiting));
        assert!(asked.elapsed() < Duration::from_secs(1), "open waited {:?}", asked.elapsed());
        assert!(r.is_err_and(|e| is_network_error(&e)));
        assert!(!waiting.load(Ordering::Relaxed));
    }
}
