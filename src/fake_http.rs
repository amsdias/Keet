//! A tiny HTTP/1.1 server on 127.0.0.1 for tests: no test touches the real
//! network. One thread per connection, `Connection: close` on every answer.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A request as the handler sees it.
#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// `Range: bytes=a-b` (b None for `a-`).
    pub range: Option<(u64, Option<u64>)>,
    /// By name in lower case.
    pub headers: HashMap<String, String>,
    pub body: String,
}

/// An answer. `stall_after` sends that many body bytes and then goes silent
/// (the connection stays open until the server is dropped); `close_after`
/// sends that many and drops the connection.
#[derive(Debug, Clone, Default)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub stall_after: Option<usize>,
    pub close_after: Option<usize>,
}

impl Resp {
    pub fn ok(body: impl Into<Vec<u8>>) -> Resp {
        Resp { status: 200, body: body.into(), ..Default::default() }
    }

    /// A Subsonic error: JSON with HTTP 200, whatever was asked for.
    pub fn refused(code: i64) -> Resp {
        let mut r = Resp::ok(format!(r#"{{"subsonic-response":{{"status":"failed","error":{{"code":{code},"message":"no"}}}}}}"#));
        r.headers.push(("Content-Type".into(), "application/json; charset=utf-8".into()));
        r
    }

    pub fn status(status: u16) -> Resp {
        Resp { status, ..Default::default() }
    }
}

pub struct FakeServer {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl FakeServer {
    pub fn start(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        let stop_accept = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop_accept.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let (handler, stop) = (Arc::clone(&handler), Arc::clone(&stop_accept));
                        std::thread::spawn(move || serve(conn, &*handler, &stop));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        FakeServer { port, stop }
    }

    /// `http://127.0.0.1:<port>`, no trailing slash.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

/// What a fake Jellyfin did, and how it is to behave.
#[derive(Default)]
pub struct JellyfinCtl {
    /// A device's good token. Cleared, every sign-in has ended.
    pub tokens: Mutex<HashMap<String, String>>,
    pub sign_ins: AtomicUsize,
    /// Answer a sign-in with this instead.
    pub sign_in_answer: Mutex<Option<Resp>>,
    /// Every request, in order.
    pub seen: Mutex<Vec<Req>>,
}

/// A Jellyfin server for `bob` / `pw-secret`: signing in, and a 401 without a
/// good token; the rest is `rest`'s. Signing in again on the same device ends
/// its last token, as the real one does (measured on 12.4).
pub fn jellyfin(ctl: &Arc<JellyfinCtl>, rest: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> FakeServer {
    let ctl = Arc::clone(ctl);
    FakeServer::start(move |r| {
        ctl.seen.lock().unwrap().push(r.clone());
        let auth = r.headers.get("authorization").cloned().unwrap_or_default();
        let field = |name: &str| Some(auth.split_once(&format!("{name}=\""))?.1.split_once('"')?.0.to_string());
        if r.path == "/Users/AuthenticateByName" {
            if let Some(answer) = ctl.sign_in_answer.lock().unwrap().clone() {
                return answer;
            }
            let asked: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
            if r.method != "POST" || asked["Username"] != "bob" || asked["Pw"] != "pw-secret" {
                return Resp::status(401);
            }
            let token = format!("t{}", ctl.sign_ins.fetch_add(1, Ordering::SeqCst) + 1);
            ctl.tokens.lock().unwrap().insert(field("DeviceId").unwrap_or_default(), token.clone());
            return Resp::ok(format!(r#"{{"AccessToken":"{token}"}}"#));
        }
        let token = field("Token").or_else(|| r.query.get("ApiKey").cloned());
        if !token.is_some_and(|t| ctl.tokens.lock().unwrap().values().any(|good| *good == t)) {
            return Resp::status(401);
        }
        rest(r)
    })
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(conn: TcpStream, handler: &(dyn Fn(&Req) -> Resp + Send + Sync), stop: &AtomicBool) {
    let _ = conn.set_nonblocking(false);
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let mut body = vec![0; headers.get("content-length").and_then(|n| n.parse().ok()).unwrap_or(0)];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let method = first.split_whitespace().next().unwrap_or("").to_string();
    let target = first.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (decode(k), decode(v))
        })
        .collect();
    let range = headers.get("range").and_then(|v| parse_range(v));
    let body = String::from_utf8_lossy(&body).into_owned();
    let resp = handler(&Req { method, path: path.to_string(), query, range, headers, body });

    let mut conn = conn;
    let mut head = format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n", resp.status, resp.body.len());
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    if conn.write_all(head.as_bytes()).is_err() {
        return;
    }
    let cut = resp.stall_after.or(resp.close_after).unwrap_or(resp.body.len()).min(resp.body.len());
    let _ = conn.write_all(&resp.body[..cut]);
    let _ = conn.flush();
    if resp.stall_after.is_some() {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()))
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).ok_or(()) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
