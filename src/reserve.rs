//! Linux: ask the sound server (PipeWire, PulseAudio) to let go of a card
//! before exclusive mode opens its raw `hw:` device. They hold every card
//! while they run, so the open failed with "device busy" every time.
//!
//! The standard way is the D-Bus device reservation (`org.freedesktop.
//! ReserveDevice1`, the one JACK uses): the card's name on the session bus,
//! `org.freedesktop.ReserveDevice1.Audio<N>`, belongs to whoever uses card N.
//! Keet asks its owner to release it, takes the name, and holds it while
//! exclusive mode plays; the sound server takes the card back when the name
//! is released (`release`, or Keet's exit closing the connection).
//!
//! Best effort: no session bus, no sound server, or a refusal leaves the
//! open to say what is wrong ("busy" in plain words, as before).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::RequestNameReply;
use dbus::blocking::SyncConnection;
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::{MatchRule, MessageType};
use dbus::Message;

/// The card reserved now.
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// A reservation: the connection owning the card's name, and the thread
/// answering on it. The protocol expects the owner to answer: WirePlumber,
/// having let the card go, asks for it back at once, and while that call
/// waits for a reply (25 s) it ignores the name being freed — a Keet that
/// never answered and quit sooner left the card with nobody, the system on
/// its Dummy Output until something else took and freed the name.
struct Held {
    card: u32,
    name: String,
    conn: Arc<SyncConnection>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        // The answering thread stops FIRST: while it reads the connection it
        // takes the bus's reply to ReleaseName as any incoming message, and
        // the release waited for a reply it never saw — 105 s on the main
        // thread, the player frozen, after unplugging an exclusive-mode DAC
        // (trace.log, CachyOS). Its loop wakes every 200 ms.
        crate::trace::trace!("reserve: stopping the answering thread");
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // Freed explicitly, so the sound server takes the card back now.
        crate::trace::trace!("reserve: releasing {}", self.name);
        let r = self.conn.release_name(self.name.as_str());
        crate::trace::trace!("reserve: released ({:?})", r.map(|_| ()));
    }
}

/// How long the release may take, and the wait for the card to close.
const TIMEOUT: Duration = Duration::from_secs(3);

/// Keet's priority: the highest, as JACK asks — a player opening a card
/// exclusively at the user's request outranks the sound server.
const PRIORITY: i32 = i32::MAX;

const IFACE: &str = "org.freedesktop.ReserveDevice1";

/// Reserve the card of `hw_id` (`hw:CARD=KA17,DEV=0`) for Keet. Holding
/// another card's name already, that one is released first.
pub fn hold(hw_id: &str) -> Result<(), String> {
    let (card, dev) = card_and_device(hw_id).ok_or_else(|| format!("no ALSA card for {hw_id}"))?;
    let Ok(mut held) = HELD.lock() else { return Err("reservation lock poisoned".into()) };
    if held.as_ref().is_some_and(|h| h.card == card) {
        return Ok(());
    }
    *held = None; // another card's name: let it go
    crate::trace::trace!("reserve: asking for card {card}");
    let conn = Arc::new(SyncConnection::new_session().map_err(|e| format!("D-Bus session bus: {e}"))?);
    let name = format!("{IFACE}.Audio{card}");
    let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
    // Answer from the moment the name is ours: calls that arrive before the
    // thread runs wait in the connection's queue.
    answer_calls(&conn, path.clone(), hw_id.to_string());
    let first = conn.request_name(name.as_str(), false, false, true).map_err(|e| e.to_string())?;
    if first == RequestNameReply::Exists {
        let (released,): (bool,) = conn
            .with_proxy(name.as_str(), path.as_str(), TIMEOUT)
            .method_call(IFACE, "RequestRelease", (PRIORITY,))
            .map_err(|e| format!("the sound server did not release card {card}: {e}"))?;
        if !released {
            return Err(format!("the sound server refused to release card {card}"));
        }
        let again = conn.request_name(name.as_str(), false, true, true).map_err(|e| e.to_string())?;
        if !matches!(again, RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) {
            return Err(format!("card {card} is reserved by another program"));
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let (conn, stop) = (Arc::clone(&conn), Arc::clone(&stop));
        std::thread::Builder::new()
            .name("keet-reserve".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if conn.process(Duration::from_millis(200)).is_err() {
                        break;
                    }
                }
            })
            .ok()
    };
    crate::trace::trace!("reserve: card {card} is ours; waiting for it to close");
    if wait_closed(card, dev) {
        crate::trace::trace!("reserve: card {card} closed");
    } else {
        crate::trace::trace!("reserve: card {card} still open after {} s: another program has it", TIMEOUT.as_secs());
    }
    *held = Some(Held { card, name, conn, stop, thread });
    Ok(())
}

/// Give the card back to the sound server (exclusive mode ending).
pub fn release() {
    let taken = HELD.lock().ok().and_then(|mut h| h.take());
    drop(taken); // outside the lock: dropping joins the answering thread
}

/// Answer the protocol's calls on our object: `RequestRelease` is refused
/// (Keet keeps the card while it plays; it gives it back itself), and the
/// properties say who holds the card.
fn answer_calls(conn: &SyncConnection, path: String, device: String) {
    conn.start_receive(
        MatchRule::new_method_call(),
        Box::new(move |msg: Message, conn: &SyncConnection| {
            if msg.msg_type() == MessageType::MethodCall {
                let _ = conn.send(reply(&msg, &path, &device));
            }
            true
        }),
    );
}

fn reply(msg: &Message, path: &str, device: &str) -> Message {
    let props = || -> PropMap {
        let mut m = PropMap::new();
        m.insert("Priority".into(), Variant(Box::new(PRIORITY) as Box<dyn RefArg>));
        m.insert("ApplicationName".into(), Variant(Box::new("Keet".to_string()) as Box<dyn RefArg>));
        m.insert("ApplicationDeviceName".into(), Variant(Box::new(device.to_string()) as Box<dyn RefArg>));
        m
    };
    let ours = msg.path().is_some_and(|p| &*p == path);
    let iface = msg.interface().map(|i| i.to_string()).unwrap_or_default();
    let member = msg.member().map(|m| m.to_string()).unwrap_or_default();
    match (ours, iface.as_str(), member.as_str()) {
        (true, IFACE, "RequestRelease") => msg.method_return().append1(false),
        (true, "org.freedesktop.DBus.Properties", "GetAll") => msg.method_return().append1(props()),
        (true, "org.freedesktop.DBus.Properties", "Get") => match msg.read2::<&str, &str>() {
            Ok((_, prop)) => match props().remove(prop) {
                Some(v) => msg.method_return().append1(v),
                None => error(msg, "org.freedesktop.DBus.Error.UnknownProperty"),
            },
            Err(_) => error(msg, "org.freedesktop.DBus.Error.InvalidArgs"),
        },
        _ => error(msg, "org.freedesktop.DBus.Error.UnknownMethod"),
    }
}

fn error(msg: &Message, name: &'static str) -> Message {
    let name = dbus::strings::ErrorName::from(name);
    msg.error(&name, c"not supported")
}

/// The server closes the card after answering, not always before: the
/// open would meet it still busy. Wait (bounded) for its playback stream to
/// read "closed"; false when it never did.
fn wait_closed(card: u32, dev: Option<u32>) -> bool {
    let start = Instant::now();
    while start.elapsed() < TIMEOUT {
        if statuses(card, dev).iter().all(|s| s.trim() == "closed") {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// What /proc says of the card's playback device `dev`, or of each it has.
fn statuses(card: u32, dev: Option<u32>) -> Vec<String> {
    dev.map_or(0..32, |d| d..d + 1)
        .filter_map(|d| std::fs::read_to_string(format!("/proc/asound/card{card}/pcm{d}p/sub0/status")).ok())
        .collect()
}

/// Whether a program other than Keet and the sound server has the card of
/// `hw_id` open. The sound server gives it up when asked (`hold`); any other
/// program keeps it until it is done.
pub fn held_by_another(hw_id: &str) -> bool {
    let Some((card, dev)) = card_and_device(hw_id) else { return false };
    statuses(card, dev).iter().any(|status| another_holds(status, std::process::id(), |tid| {
        // The status names the THREAD that opened the card.
        let of = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
        let pid = of.lines().find_map(|l| l.strip_prefix("Tgid:"))?.trim().parse().ok()?;
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        Some((pid, name.trim().to_string()))
    }))
}

/// `held_by_another` on a card's `status` text; `process`: the process (id,
/// name) a thread belongs to. An open card whose holder cannot be read is
/// another program's.
fn another_holds(status: &str, me: u32, process: impl Fn(u32) -> Option<(u32, String)>) -> bool {
    if status.trim() == "closed" {
        return false;
    }
    let owner = status.lines().find_map(|l| l.strip_prefix("owner_pid")?.trim_start().strip_prefix(':')?.trim().parse().ok());
    match owner.and_then(process) {
        Some((pid, name)) => pid != me && name != "pipewire" && name != "pulseaudio",
        None => true,
    }
}

/// Card index and device number (None: not named) of a `hw:` id:
/// `hw:CARD=KA17,DEV=0` (the card's name, found through /proc/asound's link
/// to `cardN`) or `hw:2,0`.
fn card_and_device(hw_id: &str) -> Option<(u32, Option<u32>)> {
    let (card, dev) = parse_hw(hw_id)?;
    let index = card.parse().ok().or_else(|| {
        let link = std::fs::read_link(format!("/proc/asound/{card}")).ok()?;
        link.to_str()?.strip_prefix("card")?.parse().ok()
    })?;
    Some((index, dev))
}

/// The card (name or number) and device of a `hw:` id.
fn parse_hw(hw_id: &str) -> Option<(String, Option<u32>)> {
    let rest = hw_id.strip_prefix("hw:")?;
    let mut card = None;
    let mut dev = None;
    for (i, part) in rest.split(',').map(str::trim).enumerate() {
        match part.split_once('=') {
            Some(("CARD", v)) => card = Some(v.to_string()),
            Some(("DEV", v)) => dev = Some(v.parse().ok()?),
            Some(_) => {}
            None if i == 0 => card = Some(part.to_string()),
            None if i == 1 => dev = Some(part.parse().ok()?),
            None => {}
        }
    }
    card.filter(|c| !c.is_empty()).map(|c| (c, dev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_program_keeps_a_card_from_keet() {
        let open = "state: RUNNING\nowner_pid   : 1768\ntrigger_time: 2385.98\n";
        let by = |pid: u32, name: &str| {
            let name = name.to_string();
            another_holds(open, 42, move |tid| (tid == 1768).then(|| (pid, name.clone())))
        };
        assert!(by(1768, "aplay"));
        assert!(by(1700, "keet"), "another Keet");
        assert!(!by(42, "keet"), "Keet's own stream, opened on one of its threads");
        assert!(!by(1768, "pipewire") && !by(1768, "pulseaudio"), "given up when asked");
        assert!(another_holds(open, 42, |_| None), "open, by nobody we can read");
        assert!(!another_holds("closed\n", 42, |_| None));
    }

    #[test]
    fn a_hw_id_names_its_card_and_device() {
        assert_eq!(parse_hw("hw:CARD=KA17,DEV=0"), Some(("KA17".into(), Some(0))));
        assert_eq!(parse_hw("hw:CARD=PCH,DEV=3"), Some(("PCH".into(), Some(3))));
        assert_eq!(parse_hw("hw:CARD=PCH"), Some(("PCH".into(), None)), "its HDMI: any of its devices");
        assert_eq!(parse_hw("hw:2,1"), Some(("2".into(), Some(1))));
        assert_eq!(parse_hw("hw:1"), Some(("1".into(), None)));
        assert_eq!(parse_hw("front:CARD=KA17,DEV=0"), None);
        assert_eq!(parse_hw("hw:"), None);
    }
}
