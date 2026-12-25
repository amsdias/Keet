//! ASIO output (Windows): one thread owns the driver for as long as Keet
//! uses it. It initialises COM (apartment-threaded, as Steinberg's host
//! sample does), loads and `init`s the driver, and runs the commands sent to
//! it, pumping window messages between them (some drivers post to the thread
//! that created them). Every call from outside waits a bounded time.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer};

use crate::asio_logic::{self, AsioChoice, PcmKind};
use crate::state::StreamLoss;
use crate::asio_sys::{self as sys, Driver, K_ASIO_DSD_FORMAT, K_ASIO_PCM_FORMAT};
use crate::audio::OutputRenderer;
use crate::dsd::{NativeDsdCap, NativeDsdFormat, PlayMode};
use crate::state::{PlayerState, RateCaps};

/// How long a command may take before the driver counts as stuck.
const COMMAND_WAIT: Duration = Duration::from_secs(2);
/// Opening a stream: it can change the driver's clock, which took a
/// Scarlett 2i2 over 2 s (`COMMAND_WAIT`), and Keet gave up on a switch
/// that then completed. An open at the same rate answers at once.
const OPEN_WAIT: Duration = Duration::from_secs(10);
/// Loading and `init` (a USB driver may wake the device).
const LOAD_WAIT: Duration = Duration::from_secs(5);
/// How often the thread looks for window messages and commands.
const PUMP_EVERY: Duration = Duration::from_millis(10);
/// How often the watchdog looks, and how long a driver may go without a
/// buffer switch before its stream counts as lost.
const WATCH_EVERY: Duration = Duration::from_millis(250);
const SILENT_LIMIT_MS: u64 = 1_000;
/// Silence played after the driver's rate changed, while the interface
/// relocks its clock: audio sent then was lost (a Scarlett clipped the
/// start of every track that switched rate). The ring is not read meanwhile.
const RELOCK_MS: u64 = 150;

/// What a driver offers, read before any stream opens.
#[derive(Debug, Clone, PartialEq)]
pub struct AsioProbe {
    pub outputs: i32,
    /// The first output's PCM sample type (`asio_logic::ST_*`).
    pub pcm_type: i32,
    /// The standard rates it accepts in PCM.
    pub rates: Vec<u32>,
    /// Native DSD: one cap per DSD rate it accepts, at the byte rate.
    pub dsd: Vec<NativeDsdCap>,
}

impl AsioProbe {
    pub fn rate_caps(&self) -> Option<RateCaps> {
        let max = self.rates.iter().copied().max()?;
        Some(RateCaps { ranges: self.rates.iter().map(|&r| (r, r)).collect(), max, fixed: false, any: false })
    }
}

/// `asio_devices` (config.json) and `--asio`, set once at startup.
static CONFIG: Mutex<(Vec<String>, bool)> = Mutex::new((Vec::new(), false));
/// The driver exclusive mode plays through, and what its probe found.
static IN_USE: Mutex<Option<(Arc<AsioDriver>, AsioProbe)>> = Mutex::new(None);
/// The device name `take_device` was last given.
static LAST_DEVICE: Mutex<String> = Mutex::new(String::new());

pub fn configure(entries: Vec<String>, flag: bool) {
    if let Ok(mut c) = CONFIG.lock() {
        *c = (entries, flag);
    }
}

/// `--list-devices`: the installed drivers, and with `verbose` what each
/// offers (each loaded and probed in turn; a failure is its reason).
pub fn report(verbose: bool) -> Vec<String> {
    let drivers = sys::installed_drivers();
    if drivers.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["ASIO drivers (config.json asio_devices, or --asio):".to_string()];
    for (name, _) in drivers {
        if !verbose {
            out.push(format!("  {name}"));
            continue;
        }
        let line = AsioDriver::load(&name).and_then(|d| d.probe()).map(|p| {
            let bits = asio_logic::pcm_kind(p.pcm_type).map_or(0, |k| k.exact_bits());
            let dsd: Vec<u32> = p.dsd.iter().map(|c| c.word_rate * 8).collect();
            asio_logic::report_line(&name, p.outputs, u32::from(bits), &p.rates, &dsd)
        });
        out.push(format!("  {}", line.unwrap_or_else(|e| format!("ASIO driver: {name} — {e}"))));
    }
    out
}

/// The driver in use, if exclusive mode plays through ASIO.
pub fn in_use() -> Option<(Arc<AsioDriver>, AsioProbe)> {
    IN_USE.lock().ok().and_then(|d| d.clone())
}

/// What the status line says while the driver in use opens a stream of
/// `rate` in `mode` (`asio_logic::switch_note`); None without ASIO, or
/// when its clock stays.
pub fn switch_note(mode: PlayMode, rate: u32) -> Option<String> {
    let (driver, _) = in_use()?;
    asio_logic::switch_note(driver.clock(), asio_logic::driver_clock(mode, rate))
}

/// Let the driver go (its last stream already dropped): exclusive mode left
/// the device, the device is gone, or Keet quits.
pub fn release(state: &PlayerState) {
    state.asio_device.store(false, Ordering::Relaxed);
    // Its DSD formats go with it: WASAPI took them for PCM and played hiss.
    if let Ok(mut native) = state.native_dsd.lock() {
        native.clear();
    }
    let old = IN_USE.lock().ok().and_then(|mut d| d.take());
    drop(old);
}

/// Exclusive mode on the device named `device`: through its ASIO driver
/// when `asio_devices`/`--asio` ask for one. The driver is loaded (again,
/// after a reset) and probed; its rates and DSD become the state's
/// exclusive caps. A note when ASIO was asked for and cannot be used —
/// exclusive mode then goes through WASAPI, probed by the caller.
pub fn take_device(device: &str, state: &PlayerState) -> Option<String> {
    release(state);
    // A device Windows is re-creating has no name for a moment: the one it
    // had (recovery reloads the driver of the device it was playing on).
    let last = if device.is_empty() { LAST_DEVICE.lock().map(|d| d.clone()).unwrap_or_default() } else { String::new() };
    let device = if device.is_empty() { last.as_str() } else { device };
    if let Ok(mut d) = LAST_DEVICE.lock() {
        device.clone_into(&mut d);
    }
    let (entries, flag) = CONFIG.lock().map(|c| c.clone()).unwrap_or_default();
    if entries.is_empty() && !flag {
        return None; // no registry read for the common case
    }
    let drivers: Vec<String> = sys::installed_drivers().into_iter().map(|(n, _)| n).collect();
    let name = match asio_logic::driver_for(&entries, flag, device, &drivers) {
        AsioChoice::NotAsio => return None,
        AsioChoice::NoDriver { drivers, .. } if drivers.is_empty() => {
            return Some(format!("no ASIO driver is installed for {device}: WASAPI exclusive"));
        }
        AsioChoice::NoDriver { drivers, .. } => {
            return Some(format!("no ASIO driver for {device} (installed: {}): WASAPI exclusive", drivers.join(", ")));
        }
        AsioChoice::Driver(name) => name,
    };
    let loaded = AsioDriver::load(&name).and_then(|d| {
        let p = d.probe()?;
        if p.outputs < 2 {
            return Err("it has no stereo output".into());
        }
        asio_logic::pcm_kind(p.pcm_type)?;
        Ok((d, p))
    });
    match loaded {
        Ok((d, p)) => {
            if let Ok(mut caps) = state.exclusive_caps.lock() {
                *caps = p.rate_caps();
            }
            if let Ok(mut native) = state.native_dsd.lock() {
                native.clone_from(&p.dsd);
            }
            if let Ok(mut u) = IN_USE.lock() {
                *u = Some((Arc::new(d), p));
            }
            state.asio_device.store(true, Ordering::Relaxed);
            None
        }
        Err(e) => Some(format!("ASIO driver {name}: {e} — WASAPI exclusive")),
    }
}

type Make = Box<dyn FnOnce() -> Result<Driver, String> + Send>;
type Reply<T> = Sender<T>;

/// What a stream needs; the mode is the state's (`stream_mode`).
struct OpenReq {
    rate: u32,
    consumer: Consumer<f32>,
    viz_producer: Producer<f32>,
    state: Arc<PlayerState>,
}

enum Cmd {
    Probe(Reply<Result<AsioProbe, String>>),
    /// Reply: the bits that reach the DAC exactly.
    /// Replies with the bits and the stream's rate.
    Open(Box<OpenReq>, Reply<Result<(u16, u32), String>>),
    Stop(Reply<()>),
    Release,
}

/// The driver thread, and the driver it holds.
pub struct AsioDriver {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
    /// A call went unanswered: the thread is stuck in the driver's code.
    hung: AtomicBool,
    /// The driver's clock in Hz as the thread last read it; 0 = not known.
    clock: Arc<AtomicU32>,
}

impl AsioDriver {
    /// Load the installed driver `name` (as listed under `HKLM\SOFTWARE\ASIO`).
    pub fn load(name: &str) -> Result<AsioDriver, String> {
        let (_, clsid) = sys::installed_drivers()
            .into_iter()
            .find(|(n, _)| n == name)
            .ok_or_else(|| format!("no ASIO driver named {name}"))?;
        // SAFETY: loads the driver the registry names, on the driver thread.
        Self::spawn(Box::new(move || unsafe { Driver::create(&clsid) }))
    }

    /// The tests' fake driver, on a real driver thread.
    #[cfg(test)]
    pub(crate) fn load_fake(make: impl FnOnce() -> Driver + Send + 'static) -> Result<AsioDriver, String> {
        Self::spawn(Box::new(move || Ok(make())))
    }

    fn spawn(make: Make) -> Result<AsioDriver, String> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let clock = Arc::new(AtomicU32::new(0));
        let thread_clock = Arc::clone(&clock);
        let thread = std::thread::Builder::new()
            .name("keet-asio".into())
            .spawn(move || driver_thread(make, rx, ready_tx, thread_clock))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(LOAD_WAIT) {
            Ok(Ok(())) => Ok(AsioDriver { tx, thread: Some(thread), hung: AtomicBool::new(false), clock }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            // Left to finish on its own: joining could wait for ever.
            Err(_) => Err("the ASIO driver did not answer".into()),
        }
    }

    fn call<T>(&self, cmd: impl FnOnce(Reply<T>) -> Cmd, wait: Duration) -> Result<T, String> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(cmd(tx)).map_err(|_| "the ASIO driver thread has ended".to_string())?;
        rx.recv_timeout(wait).map_err(|e| {
            if e == RecvTimeoutError::Timeout {
                self.hung.store(true, Ordering::Relaxed);
            }
            "the ASIO driver did not answer".to_string()
        })
    }

    /// The driver's clock as last read (after loading, probing, opening).
    pub fn clock(&self) -> Option<u32> {
        Some(self.clock.load(Ordering::Relaxed)).filter(|&r| r > 0)
    }

    /// Rates, sample format and DSD, read through the driver.
    pub fn probe(&self) -> Result<AsioProbe, String> {
        self.call(Cmd::Probe, COMMAND_WAIT)?
    }
}

impl Drop for AsioDriver {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Release);
        // Joined only once it has ended; a driver stuck in its own code is
        // left behind rather than freezing Keet — at once when a call already
        // went unanswered (it still lets the driver go once that call returns:
        // `Release` is queued).
        if self.hung.load(Ordering::Relaxed) {
            return;
        }
        let Some(t) = self.thread.take() else { return };
        let since = Instant::now();
        while !t.is_finished() && since.elapsed() < COMMAND_WAIT {
            std::thread::sleep(Duration::from_millis(5));
        }
        if t.is_finished() {
            let _ = t.join();
        }
    }
}

fn driver_thread(make: Make, rx: Receiver<Cmd>, ready: Sender<Result<(), String>>, clock: Arc<AtomicU32>) {
    let note_clock = |d: &Driver| clock.store(d.sample_rate().map_or(0, |r| r.round() as u32), Ordering::Relaxed);
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    // SAFETY: this thread's own COM initialisation, undone before it ends.
    unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let driver = match make() {
        Ok(d) if d.init() => d,
        Ok(d) => {
            let m = d.error_message();
            let _ = ready.send(Err(if m.is_empty() { "the ASIO driver did not start".into() } else { m }));
            drop(d);
            // SAFETY: matches the initialisation above.
            unsafe { CoUninitialize() };
            return;
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            // SAFETY: matches the initialisation above.
            unsafe { CoUninitialize() };
            return;
        }
    };
    note_clock(&driver);
    let _ = ready.send(Ok(()));
    let mut current: Option<Held> = None;
    let mut watched = Instant::now();
    let mut first_traced = false;
    loop {
        pump_messages();
        if watched.elapsed() >= WATCH_EVERY {
            watched = Instant::now();
            if let Some(cb) = &current {
                watchdog(cb);
                let first = cb.first_switch.load(Ordering::Relaxed);
                if !first_traced && first != u64::MAX {
                    first_traced = true;
                    crate::trace::trace!(
                        "asio: first buffer switch {first} ms into the stream (started at {} ms)",
                        cb.started.load(Ordering::Relaxed)
                    );
                }
            }
        }
        match rx.recv_timeout(PUMP_EVERY) {
            Ok(Cmd::Probe(reply)) => {
                close_stream(&driver, &mut current);
                let probed = probe(&driver);
                note_clock(&driver);
                let _ = reply.send(probed);
            }
            Ok(Cmd::Open(req, reply)) => {
                close_stream(&driver, &mut current);
                let asked = req.rate;
                let t = Instant::now();
                let opened = open(&driver, *req);
                note_clock(&driver);
                crate::trace::trace!(
                    "asio: open at {asked} Hz took {} ms ({})",
                    t.elapsed().as_millis(),
                    match &opened {
                        Ok(_) => "ok".to_string(),
                        Err(e) => format!("error: {e}"),
                    }
                );
                match opened {
                    Ok((cb, rate)) => {
                        let bits = cb.bits;
                        current = Some(cb);
                        first_traced = false;
                        // The caller gave up waiting (`NoAnswer`): nobody owns
                        // this stream, and it must not play on.
                        if reply.send(Ok((bits, rate))).is_err() {
                            close_stream(&driver, &mut current);
                        }
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Ok(Cmd::Stop(reply)) => {
                close_stream(&driver, &mut current);
                let _ = reply.send(());
            }
            Ok(Cmd::Release) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    close_stream(&driver, &mut current);
    drop(driver);
    // SAFETY: matches the initialisation above.
    unsafe { CoUninitialize() };
}

/// Deliver the window messages waiting for this thread.
fn pump_messages() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE};
    // SAFETY: the standard message loop on this thread's own queue.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn probe(d: &Driver) -> Result<AsioProbe, String> {
    let (_, outputs) = d.channels().map_err(|e| format!("the ASIO driver reports no channels ({e})"))?;
    // PCM first: a driver left in DSD mode by another program.
    let _ = d.set_io_format(K_ASIO_PCM_FORMAT);
    let pcm_type = d.channel_info(0, false).map(|i| i.sample_type).unwrap_or(-1);
    let rates = crate::wasapi_logic::RATES.into_iter().filter(|&r| d.can_sample_rate(f64::from(r))).collect();
    let mut dsd = Vec::new();
    if d.can_do_io_format(K_ASIO_DSD_FORMAT) && d.set_io_format(K_ASIO_DSD_FORMAT) == sys::ASE_SUCCESS {
        let format = d.channel_info(0, false).ok().and_then(|i| asio_logic::dsd_format(i.sample_type));
        if let Some(format) = format {
            for r in crate::dsd::DSD_RATES {
                let word_rate = r / 8;
                if d.can_sample_rate(asio_logic::dsd_driver_rate(word_rate)) {
                    dsd.push(NativeDsdCap { format, word_rate });
                }
            }
        }
        let _ = d.set_io_format(K_ASIO_PCM_FORMAT);
    }
    Ok(AsioProbe { outputs, pcm_type, rates, dsd })
}

/// The driver did not answer an open in time: asking again would only
/// queue behind the first request, on the same driver thread.
#[derive(Debug)]
pub struct NoAnswer;

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the ASIO driver did not answer")
    }
}

impl std::error::Error for NoAnswer {}

/// Whether an open failed because the driver did not answer (`NoAnswer`).
pub fn is_no_answer(e: &(dyn std::error::Error + 'static)) -> bool {
    e.is::<NoAnswer>()
}

/// One playing stream, open on the driver; dropped (or `stop`ped) = the
/// driver stopped and its buffers disposed. The driver itself stays loaded.
pub struct AsioOutput {
    driver: Arc<AsioDriver>,
    bits: u16,
    rate: u32,
}

impl AsioOutput {
    /// Open a stream at `rate` in the state's stream mode (PCM, or native DSD
    /// in an ASIO format) and start it.
    pub fn start(
        driver: &Arc<AsioDriver>,
        rate: u32,
        consumer: Consumer<f32>,
        viz_producer: Producer<f32>,
        state: Arc<PlayerState>,
    ) -> Result<AsioOutput, Box<dyn std::error::Error>> {
        Self::start_within(driver, rate, consumer, viz_producer, state, OPEN_WAIT)
    }

    /// `start`, waiting at most `wait` for the driver; past it, `NoAnswer`.
    fn start_within(
        driver: &Arc<AsioDriver>,
        rate: u32,
        consumer: Consumer<f32>,
        viz_producer: Producer<f32>,
        state: Arc<PlayerState>,
        wait: Duration,
    ) -> Result<AsioOutput, Box<dyn std::error::Error>> {
        let req = Box::new(OpenReq { rate, consumer, viz_producer, state });
        let (tx, rx) = mpsc::channel();
        driver.tx.send(Cmd::Open(req, tx)).map_err(|_| "the ASIO driver thread has ended")?;
        let (bits, rate) = match rx.recv_timeout(wait) {
            Ok(opened) => opened?,
            Err(RecvTimeoutError::Timeout) => {
                driver.hung.store(true, Ordering::Relaxed);
                return Err(Box::new(NoAnswer));
            }
            Err(RecvTimeoutError::Disconnected) => return Err("the ASIO driver thread has ended".into()),
        };
        Ok(AsioOutput { driver: Arc::clone(driver), bits, rate })
    }

    /// The stream's rate: the one asked for, or the driver's own when it
    /// refused to switch (the caller resamples to it).
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Bits that reach the DAC exactly (1 for DSD).
    pub fn bits(&self) -> u16 {
        self.bits
    }

    pub fn stop(&self) {
        let _ = self.driver.call(Cmd::Stop, COMMAND_WAIT);
    }
}

impl Drop for AsioOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How the callback lays samples out.
#[derive(Clone, Copy)]
enum Kind {
    Pcm(PcmKind),
    Dsd(NativeDsdFormat),
}

/// Everything the buffer callback touches. Reached through `ACTIVE`: ASIO's
/// callbacks carry no pointer of their own, and a process loads one driver.
struct Callback {
    /// Used only by the callback (ASIO calls it one half at a time).
    renderer: UnsafeCell<OutputRenderer>,
    /// `[channel][half]`, each `half_bytes` long.
    bufs: [[*mut u8; 2]; 2],
    half_bytes: usize,
    kind: Kind,
    scratch_i: UnsafeCell<Vec<i32>>,
    scratch_f: UnsafeCell<Vec<f32>>,
    /// The rate the driver was set to (`sampleRateDidChange` compares).
    rate: f64,
    bits: u16,
    epoch: Instant,
    /// Milliseconds from `epoch` to the last buffer switch (the watchdog).
    last_switch: AtomicU64,
    /// The watchdog has raised `stream_error` for this stream.
    tripped: AtomicBool,
    /// Halves still to play as silence (`RELOCK_MS` after a rate change).
    relock_halves: AtomicUsize,
    state: Arc<PlayerState>,
    /// Buffer switches so far, the first one's time from `epoch` (`u64::MAX`
    /// until it comes) and when `start` returned: traced by the driver thread.
    switches: AtomicU64,
    first_switch: AtomicU64,
    started: AtomicU64,
}

/// A stream's `Callback`, owned as the raw pointer `ACTIVE` hands to the
/// driver's threads, and a box again only to be freed. Never held as a `Box`:
/// moving one tells the compiler that nothing else reaches what it owns.
struct Held(NonNull<Callback>);

impl Held {
    fn new(cb: Callback) -> Held {
        Held(NonNull::from(Box::leak(Box::new(cb))))
    }
}

impl std::ops::Deref for Held {
    type Target = Callback;
    fn deref(&self) -> &Callback {
        // SAFETY: alive until `drop`; only ever shared, here and in `with_active`.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: from a box (`new`), freed once. Dropped only where no callback
        // can reach it: never put in `ACTIVE`, or taken out by `close_stream`,
        // which then waits for the callbacks inside.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

static ACTIVE: AtomicPtr<Callback> = AtomicPtr::new(std::ptr::null_mut());
/// Callbacks between taking `ACTIVE` and done with it — a COUNT: a driver can
/// send a message from one thread while a buffer switch runs on another.
/// Raised BEFORE `ACTIVE` is read (SeqCst both sides), so the stopper that
/// cleared `ACTIVE` and then sees zero knows no callback holds the old one.
static IN_CALLBACK: AtomicUsize = AtomicUsize::new(0);
/// The driver's last message, selector << 32 | value (for the trace).
static LAST_MESSAGE: AtomicU64 = AtomicU64::new(0);

fn enter_callback() {
    IN_CALLBACK.fetch_add(1, Ordering::SeqCst);
}

fn leave_callback() {
    IN_CALLBACK.fetch_sub(1, Ordering::SeqCst);
}

fn callbacks_inside() -> bool {
    IN_CALLBACK.load(Ordering::SeqCst) > 0
}

static CALLBACKS: sys::AsioCallbacks = sys::AsioCallbacks {
    buffer_switch,
    sample_rate_did_change,
    asio_message,
    buffer_switch_time_info,
};

/// Run `f` on the active stream, if there is one.
fn with_active(f: impl FnOnce(&Callback)) {
    enter_callback();
    let p = ACTIVE.load(Ordering::SeqCst);
    if !p.is_null() {
        // SAFETY: the stopper frees it only after seeing no callback inside.
        f(unsafe { &*p });
    }
    leave_callback();
}

extern "C" fn buffer_switch(index: i32, _direct: i32) {
    with_active(|cb| fill(cb, (index & 1) as usize));
}

extern "C" fn buffer_switch_time_info(params: *mut c_void, index: i32, direct: i32) -> *mut c_void {
    buffer_switch(index, direct);
    params
}

extern "C" fn sample_rate_did_change(rate: f64) {
    with_active(|cb| {
        if (rate - cb.rate).abs() > 1.0 {
            cb.state.lose_stream(StreamLoss::AsioRateChanged);
        }
    });
}

extern "C" fn asio_message(selector: i32, value: i32, _message: *mut c_void, _opt: *mut f64) -> i32 {
    LAST_MESSAGE.store(((selector as u32 as u64) << 32) | value as u32 as u64, Ordering::Relaxed);
    match asio_logic::on_message(selector, value) {
        asio_logic::MessageAction::Reply(v) => v,
        asio_logic::MessageAction::StreamError => {
            with_active(|cb| cb.state.lose_stream(StreamLoss::AsioReset));
            1
        }
        asio_logic::MessageAction::Xrun => {
            with_active(|cb| {
                cb.state.xrun_count.fetch_add(1, Ordering::Relaxed);
            });
            1
        }
    }
}

/// A driver that stopped calling: its stream is lost (once per open).
fn watchdog(cb: &Callback) {
    let now = cb.epoch.elapsed().as_millis() as u64;
    let silent = asio_logic::silent_ms(now, cb.started.load(Ordering::Relaxed), cb.last_switch.load(Ordering::Relaxed));
    if silent > SILENT_LIMIT_MS && !cb.tripped.swap(true, Ordering::Relaxed) {
        cb.state.lose_stream(StreamLoss::AsioSilent);
        let message = LAST_MESSAGE.load(Ordering::Relaxed);
        crate::trace::trace!(
            "asio: no buffer switch for {silent} ms: {} switches, the first at {} ms, started at {} ms, last message {} ({})",
            cb.switches.load(Ordering::Relaxed),
            cb.first_switch.load(Ordering::Relaxed) as i64,
            cb.started.load(Ordering::Relaxed),
            message >> 32,
            message as u32 as i32
        );
    }
}

/// Fill half `index` of every output buffer from the ring.
fn fill(cb: &Callback, index: usize) {
    if cb.switches.fetch_add(1, Ordering::Relaxed) == 0 {
        cb.first_switch.store(cb.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    // SAFETY: only the callback touches these, one half at a time; the
    // buffers are the driver's, `half_bytes` each, alive until disposed.
    unsafe {
        let renderer = &mut *cb.renderer.get();
        let (l, r) = (cb.bufs[0][index], cb.bufs[1][index]);
        let mut outs =
            [std::slice::from_raw_parts_mut(l, cb.half_bytes), std::slice::from_raw_parts_mut(r, cb.half_bytes)];
        let relocking = cb.relock_halves.load(Ordering::Relaxed);
        if relocking > 0 {
            cb.relock_halves.store(relocking - 1, Ordering::Relaxed);
            // Zero is silence in every PCM type; 0x69 is DSD's idle pattern.
            let silence = if matches!(cb.kind, Kind::Dsd(_)) { 0x69 } else { 0 };
            for o in &mut outs {
                o.fill(silence);
            }
            cb.last_switch.store(cb.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
            return;
        }
        match cb.kind {
            Kind::Pcm(PcmKind::Float32) => {
                let s = &mut *cb.scratch_f.get();
                renderer.render_f32(s);
                asio_logic::pack_planar_f32(s, 2, &mut outs);
            }
            Kind::Pcm(kind) => {
                let s = &mut *cb.scratch_i.get();
                renderer.render(s);
                asio_logic::pack_planar_i32(s, 2, kind, &mut outs);
            }
            Kind::Dsd(format) => {
                let s = &mut *cb.scratch_f.get();
                renderer.render_f32(s);
                asio_logic::pack_dsd_planar(s, 2, format, &mut outs);
            }
        }
    }
    cb.last_switch.store(cb.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
}

/// Stop the stream and free what the callback used, once no callback holds it.
fn close_stream(d: &Driver, current: &mut Option<Held>) {
    let Some(cb) = current.take() else { return };
    d.stop();
    // Only this stream's: a driver left behind (it did not answer) can
    // finish its open while another driver's stream holds ACTIVE.
    let _ = ACTIVE.compare_exchange(cb.0.as_ptr(), std::ptr::null_mut(), Ordering::SeqCst, Ordering::SeqCst);
    let t = Instant::now();
    while callbacks_inside() {
        if t.elapsed() > Duration::from_millis(100) {
            // A callback that never returns: leaking beats freeing under it.
            std::mem::forget(cb);
            d.dispose_buffers();
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    d.dispose_buffers();
    drop(cb);
}

fn open(d: &Driver, req: OpenReq) -> Result<(Held, u32), String> {
    let dsd = match req.state.stream_mode() {
        PlayMode::NativeDsd(c) if matches!(c.format, NativeDsdFormat::Asio8Msb | NativeDsdFormat::Asio8Lsb) => Some(c),
        _ => None,
    };
    let r = d.set_io_format(if dsd.is_some() { K_ASIO_DSD_FORMAT } else { K_ASIO_PCM_FORMAT });
    if dsd.is_some() && r != sys::ASE_SUCCESS {
        return Err("the ASIO driver refused DSD mode".into());
    }
    let result = open_in_format(d, req, dsd);
    if result.is_err() && dsd.is_some() {
        // Left in PCM, ready for the fallback.
        let _ = d.set_io_format(K_ASIO_PCM_FORMAT);
    }
    result
}

fn open_in_format(d: &Driver, req: OpenReq, dsd: Option<NativeDsdCap>) -> Result<(Held, u32), String> {
    let mut rate = dsd.map_or(f64::from(req.rate), |c| asio_logic::dsd_driver_rate(c.word_rate));
    let mut stream_rate = req.rate;
    let current = d.sample_rate();
    let mut changed = false;
    if current != Some(rate) {
        let t = Instant::now();
        let r = d.set_sample_rate(rate);
        crate::trace::trace!("asio: set_sample_rate {rate} took {} ms (result {r})", t.elapsed().as_millis());
        if r == sys::ASE_OK {
            changed = true;
        } else {
            // PCM plays on at the rate the driver keeps (its clock may be
            // held while another program plays through it), resampled.
            match (dsd, current) {
                (None, Some(now)) if now >= 1.0 => {
                    rate = now;
                    stream_rate = now.round() as u32;
                }
                _ => return Err(format!("the ASIO driver refused {rate} Hz")),
            }
        }
    }
    let info = d.channel_info(0, false).map_err(|e| format!("the ASIO driver gave no output format ({e})"))?;
    let kind = match dsd {
        Some(_) => Kind::Dsd(
            asio_logic::dsd_format(info.sample_type)
                .ok_or_else(|| format!("the ASIO driver's DSD format {} is not supported", info.sample_type))?,
        ),
        None => Kind::Pcm(asio_logic::pcm_kind(info.sample_type)?),
    };
    let (_, _, preferred, _) = d.buffer_size().map_err(|e| format!("the ASIO driver gave no buffer size ({e})"))?;
    let (half_bytes, frames, bits) = match kind {
        Kind::Pcm(k) => (preferred as usize * k.bytes(), preferred as usize, k.exact_bits()),
        Kind::Dsd(_) => {
            let bytes = asio_logic::dsd_buffer_bytes(preferred, asio_logic::DSD_BUFFER_UNIT);
            (bytes, bytes / 2, 1)
        }
    };
    // Samples per channel in one half: PCM frames, or DSD bits.
    let per_half = if matches!(kind, Kind::Dsd(_)) { half_bytes * 8 } else { frames }.max(1);
    let relock_halves = if changed { (rate as u64 * RELOCK_MS / 1000).div_ceil(per_half as u64) as usize } else { 0 };
    let renderer = OutputRenderer::new(req.consumer, req.viz_producer, Arc::clone(&req.state), 2);
    let mut cb = Callback {
        renderer: UnsafeCell::new(renderer),
        bufs: [[std::ptr::null_mut(); 2]; 2],
        half_bytes,
        kind,
        scratch_i: UnsafeCell::new(vec![0; frames * 2]),
        scratch_f: UnsafeCell::new(vec![0.0; frames * 2]),
        rate,
        bits,
        epoch: Instant::now(),
        last_switch: AtomicU64::new(0),
        tripped: AtomicBool::new(false),
        relock_halves: AtomicUsize::new(relock_halves),
        state: req.state,
        switches: AtomicU64::new(0),
        first_switch: AtomicU64::new(u64::MAX),
        started: AtomicU64::new(0),
    };
    let mut infos = [0, 1].map(|ch| sys::AsioBufferInfo { is_input: 0, channel_num: ch, buffers: [std::ptr::null_mut(); 2] });
    // SAFETY: CALLBACKS is static; the buffers are disposed before `cb` is freed.
    let r = unsafe { d.create_buffers(&mut infos, preferred, &CALLBACKS) };
    if r != sys::ASE_OK {
        let m = d.error_message();
        return Err(if m.is_empty() { format!("the ASIO driver could not create its buffers ({r})") } else { m });
    }
    for (c, info) in infos.iter().enumerate() {
        cb.bufs[c] = info.buffers.map(|b| b.cast::<u8>());
    }
    let cb = Held::new(cb);
    // Another driver's stream already plays (this open finished after Keet
    // stopped waiting for it and went on): leave that one alone.
    if ACTIVE.compare_exchange(std::ptr::null_mut(), cb.0.as_ptr(), Ordering::SeqCst, Ordering::SeqCst).is_err() {
        d.dispose_buffers();
        return Err("another ASIO stream is playing".into());
    }
    if d.start() != sys::ASE_OK {
        let mut held = Some(cb);
        close_stream(d, &mut held);
        return Err("the ASIO driver would not start".into());
    }
    cb.started.store(cb.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    Ok((cb, stream_rate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake::{Fake, FakeCfg, Seen};

    #[test]
    fn probe_reads_rates_and_dsd() {
        let cfg = FakeCfg {
            rates: vec![44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0],
            dsd_rates: vec![2_822_400.0, 5_644_800.0, 11_289_600.0],
            ..FakeCfg::default()
        };
        let (driver, seen) = Fake::driver(cfg);
        let d = AsioDriver::load_fake(driver).unwrap();
        let p = d.probe().unwrap();
        assert_eq!(p.rates, vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000]);
        let f = crate::dsd::NativeDsdFormat::Asio8Msb;
        assert_eq!(
            p.dsd,
            vec![
                NativeDsdCap { format: f, word_rate: 2_822_400 / 8 },
                NativeDsdCap { format: f, word_rate: 5_644_800 / 8 },
                NativeDsdCap { format: f, word_rate: 11_289_600 / 8 },
            ]
        );
        assert_eq!(seen.log.lock().unwrap().iter().rfind(|l| l.starts_with("format")).map(String::as_str), Some("format 0"));
    }

    #[test]
    fn a_driver_without_dsd_probes_pcm_only() {
        let (driver, _) = Fake::driver(FakeCfg { dsd_rates: Vec::new(), ..FakeCfg::default() });
        let p = AsioDriver::load_fake(driver).unwrap().probe().unwrap();
        assert!(p.dsd.is_empty());
        assert!(!p.rates.is_empty());
    }

    #[test]
    fn a_driver_that_refuses_init_is_an_error() {
        let (driver, _) = Fake::driver(FakeCfg { init_ok: false, error: "device not connected".into(), ..FakeCfg::default() });
        let e = AsioDriver::load_fake(driver).err().unwrap();
        assert!(e.contains("device not connected"), "{e}");
    }

    /// `ACTIVE` is one per process: streaming tests take turns.
    static STREAMING: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        STREAMING.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 24-bit test values, as the ring carries them.
    fn ring_of(frames: &[(i32, i32)]) -> (Consumer<f32>, Producer<f32>) {
        let (mut p, c) = rtrb::RingBuffer::<f32>::new(frames.len() * 2 + 64);
        for &(l, r) in frames {
            let _ = p.push(l as f32 / 8_388_608.0);
            let _ = p.push(r as f32 / 8_388_608.0);
        }
        let (vp, _vc) = rtrb::RingBuffer::<f32>::new(1 << 16);
        (c, vp)
    }

    fn wait_for(cond: impl Fn() -> bool) {
        let t = Instant::now();
        while !cond() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cond(), "timed out");
    }

    /// What a channel played after the silence a rate switch starts with
    /// (`unit`-byte samples, all bytes `silence`).
    fn after_relock(ch: &[u8], unit: usize, silence: u8) -> &[u8] {
        let n = ch.chunks(unit).take_while(|c| c.iter().all(|&b| b == silence)).count();
        &ch[n * unit..]
    }

    fn pcm_out(kind_type: i32) -> (Vec<(i32, i32)>, Seen) {
        let frames: Vec<(i32, i32)> = (0..1024).map(|i| (i * 1000 + 1, -(i * 1000 + 1))).collect();
        let (driver, seen) = Fake::driver(FakeCfg { pcm_type: kind_type, ..FakeCfg::default() });
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&frames);
        let st = Arc::new(PlayerState::new());
        let bytes = match kind_type {
            17 => 3,
            _ => 4,
        };
        let out = AsioOutput::start(&d, 48_000, c, vp, st).unwrap();
        // 48 kHz on a driver at 44.1: the relock silence comes first.
        wait_for(|| seen.played_bytes() >= 1024 * bytes + 48_000 * bytes / 4);
        drop(out);
        (frames, seen)
    }

    #[test]
    fn pcm_reaches_the_driver_bit_exact() {
        let _serial = one_at_a_time();
        let (frames, seen) = pcm_out(crate::asio_logic::ST_INT32_LSB);
        let p = seen.played.lock().unwrap();
        let p = [after_relock(&p[0], 4, 0), after_relock(&p[1], 4, 0)];
        for (i, &(l, r)) in frames.iter().enumerate() {
            let at = |c: usize| i32::from_le_bytes(p[c][i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!((at(0), at(1)), (l << 8, r << 8), "frame {i}");
        }
    }

    #[test]
    fn int24_and_float32_drivers_get_their_format() {
        let _serial = one_at_a_time();
        let (frames, seen) = pcm_out(crate::asio_logic::ST_INT24_LSB);
        let p = seen.played.lock().unwrap();
        let p0 = after_relock(&p[0], 3, 0);
        for (i, &(l, _)) in frames.iter().enumerate() {
            let b = &p0[i * 3..i * 3 + 3];
            assert_eq!(i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8, l, "frame {i}");
        }
        drop(p);
        let (frames, seen) = pcm_out(crate::asio_logic::ST_FLOAT32_LSB);
        let p = seen.played.lock().unwrap();
        let p0 = after_relock(&p[0], 4, 0);
        for (i, &(l, _)) in frames.iter().enumerate() {
            let v = f32::from_le_bytes(p0[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(v, l as f32 / 8_388_608.0, "frame {i}");
        }
    }

    #[test]
    fn a_rate_change_reconfigures_the_same_driver() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg::default());
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        for rate in [44_100, 96_000] {
            let (c, vp) = ring_of(&[(1, 1); 64]);
            drop(AsioOutput::start(&d, rate, c, vp, Arc::new(PlayerState::new())).unwrap());
        }
        assert_eq!(seen.count("init"), 1);
        assert!(seen.log.lock().unwrap().contains(&"rate 96000".to_string()));
        assert_eq!(seen.count("create_buffers"), 2);
    }

    #[test]
    fn a_rate_switch_starts_with_silence_and_loses_no_audio() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg::default()); // at 44.1k
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&d, 96_000, c, vp, Arc::new(PlayerState::new())).unwrap();
        wait_for(|| seen.played_bytes() >= (96_000 / 5 + 64) * 4);
        drop(out);
        let p = seen.played.lock().unwrap();
        let silent = p[0].len() - after_relock(&p[0], 4, 0).len();
        assert!(silent >= 96_000 * 4 * RELOCK_MS as usize / 1000, "{silent} bytes of silence");
        assert_eq!(&after_relock(&p[0], 4, 0)[..4], &(5i32 << 8).to_le_bytes(), "the first frame after it is the track's");
    }

    #[test]
    fn the_same_rate_starts_at_once() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg::default()); // at 44.1k
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&d, 44_100, c, vp, Arc::new(PlayerState::new())).unwrap();
        wait_for(|| seen.played_bytes() >= 4);
        drop(out);
        assert_eq!(&seen.played.lock().unwrap()[0][..4], &(5i32 << 8).to_le_bytes());
    }

    #[test]
    fn a_refused_rate_plays_at_the_drivers_own() {
        let _serial = one_at_a_time();
        let (driver, _) = Fake::driver(FakeCfg { refuse_rates: true, ..FakeCfg::default() }); // at 44.1k
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&d, 96_000, c, vp, Arc::new(PlayerState::new())).unwrap();
        assert_eq!(out.rate(), 44_100, "the stream runs, resampled, at the rate the driver keeps");
    }

    #[test]
    fn a_slow_clock_change_is_waited_for() {
        let _serial = one_at_a_time();
        // The Scarlett took over COMMAND_WAIT (2 s) to change its clock.
        let slow = COMMAND_WAIT + Duration::from_millis(500);
        let (driver, seen) = Fake::driver(FakeCfg { rate_delay: slow, ..FakeCfg::default() }); // at 44.1k
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&d, 96_000, c, vp, Arc::new(PlayerState::new())).expect("a slow clock change still opens");
        assert_eq!(out.rate(), 96_000);
        assert_eq!(seen.count("rate 96000"), 1, "asked once");
    }

    #[test]
    fn an_open_nobody_waits_for_is_closed() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg { rate_delay: Duration::from_millis(300), ..FakeCfg::default() });
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let e = AsioOutput::start_within(&d, 96_000, c, vp, Arc::new(PlayerState::new()), Duration::from_millis(50))
            .err()
            .expect("gave up waiting");
        assert!(is_no_answer(e.as_ref()), "{e}");
        // The driver finishes the open after the caller left: it must not play on.
        wait_for(|| seen.count("dispose_buffers") == 1);
        assert_eq!(seen.count("stop"), 1);
        assert!(ACTIVE.load(Ordering::SeqCst).is_null(), "no stream left for the callbacks");
    }

    #[test]
    fn a_hung_driver_is_let_go_at_once() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg { rate_delay: Duration::from_millis(1_500), ..FakeCfg::default() });
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let e = AsioOutput::start_within(&d, 96_000, c, vp, Arc::new(PlayerState::new()), Duration::from_millis(50))
            .err()
            .expect("gave up waiting");
        assert!(is_no_answer(e.as_ref()), "{e}");
        let t = Instant::now();
        drop(d);
        assert!(t.elapsed() < Duration::from_millis(300), "waited {:?} for a driver that did not answer", t.elapsed());
        // Left behind, its thread still closes the stream and lets the driver go.
        wait_for(|| seen.count("release") == 1);
        assert_eq!(seen.count("dispose_buffers"), 1);
        assert!(ACTIVE.load(Ordering::SeqCst).is_null());
    }

    #[test]
    fn a_hung_open_that_finishes_late_leaves_the_new_stream_alone() {
        let _serial = one_at_a_time();
        // Driver A hangs in its clock change; Keet gives up on it and opens
        // driver B. A's open, finishing after, must not take B's place.
        let (slow, seen_a) = Fake::driver(FakeCfg { rate_delay: Duration::from_millis(400), ..FakeCfg::default() });
        let a = Arc::new(AsioDriver::load_fake(slow).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let e = AsioOutput::start_within(&a, 96_000, c, vp, Arc::new(PlayerState::new()), Duration::from_millis(50))
            .err()
            .expect("gave up waiting");
        assert!(is_no_answer(e.as_ref()), "{e}");
        let (fast, seen_b) = Fake::driver(FakeCfg::default());
        let b = Arc::new(AsioDriver::load_fake(fast).unwrap());
        let (c, vp) = ring_of(&[(7, 7); 4096]);
        let out = AsioOutput::start(&b, 44_100, c, vp, Arc::new(PlayerState::new())).unwrap();
        let mine = ACTIVE.load(Ordering::SeqCst);
        assert!(!mine.is_null());
        wait_for(|| seen_a.count("dispose_buffers") == 1); // A finished and gave up its stream
        assert_eq!(ACTIVE.load(Ordering::SeqCst), mine, "B's stream is still the one the callbacks reach");
        let before = seen_b.played_bytes();
        wait_for(|| seen_b.played_bytes() > before);
        drop(out);
        assert!(ACTIVE.load(Ordering::SeqCst).is_null());
    }

    #[test]
    fn the_driver_clock_is_known_after_loading_and_opening() {
        let _serial = one_at_a_time();
        let (driver, _) = Fake::driver(FakeCfg::default()); // at 44.1k
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        assert_eq!(d.clock(), Some(44_100), "read when loaded");
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&d, 96_000, c, vp, Arc::new(PlayerState::new())).unwrap();
        assert_eq!(d.clock(), Some(96_000));
        drop(out);
    }

    #[test]
    fn a_late_callback_after_stop_is_harmless() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg { late_callback: true, ..FakeCfg::default() });
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&d, 48_000, c, vp, Arc::new(PlayerState::new())).unwrap();
        wait_for(|| seen.played_bytes() > 0);
        drop(out);
        assert_eq!(seen.count("dispose_buffers"), 1);
        assert!(ACTIVE.load(Ordering::SeqCst).is_null());
    }

    /// The callback's memory is freed by hand (`Held`): what it holds goes with
    /// a stream that closed, and with an open that found another one playing.
    #[test]
    fn a_stream_frees_what_its_callback_held() {
        let _serial = one_at_a_time();
        let load = || Arc::new(AsioDriver::load_fake(Fake::driver(FakeCfg::default()).0).unwrap());
        let (a, b) = (load(), load());
        let (first, second) = (Arc::new(PlayerState::new()), Arc::new(PlayerState::new()));
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let out = AsioOutput::start(&a, 48_000, c, vp, Arc::clone(&first)).unwrap();
        assert!(Arc::strong_count(&first) > 1, "the playing stream holds it");
        let (c, vp) = ring_of(&[(5, 5); 64]);
        let refused = AsioOutput::start(&b, 48_000, c, vp, Arc::clone(&second)).err().expect("one stream at a time");
        assert!(refused.to_string().contains("another ASIO stream"), "{refused}");
        assert_eq!(Arc::strong_count(&second), 1, "the refused open let go of it");
        drop(out);
        assert_eq!(Arc::strong_count(&first), 1, "the closed stream let go of it");
    }

    #[test]
    fn pause_resume_quit_calls_the_driver_once_each() {
        let _serial = one_at_a_time();
        let (driver, seen) = Fake::driver(FakeCfg::default());
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(1, 1); 64]);
        let out = crate::audio::Output::Asio(AsioOutput::start(&d, 48_000, c, vp, Arc::new(PlayerState::new())).unwrap());
        out.pause().unwrap();
        drop(out);
        let (c, vp) = ring_of(&[(1, 1); 64]);
        drop(AsioOutput::start(&d, 48_000, c, vp, Arc::new(PlayerState::new())).unwrap());
        drop(d);
        assert_eq!(seen.count("create_buffers"), 2);
        assert_eq!(seen.count("dispose_buffers"), 2, "pause then drop disposes once");
        assert_eq!(seen.count("release"), 1);
    }

    /// Stream through a fake set up by `cfg` until `cond` holds on the state.
    fn stream_until(cfg: FakeCfg, wait: Duration, cond: impl Fn(&PlayerState) -> bool) -> (bool, Arc<PlayerState>) {
        let (driver, _) = Fake::driver(cfg);
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(1, 1); 64]);
        let st = Arc::new(PlayerState::new());
        let out = AsioOutput::start(&d, 48_000, c, vp, Arc::clone(&st)).unwrap();
        let t = Instant::now();
        while !cond(&st) && t.elapsed() < wait {
            std::thread::sleep(Duration::from_millis(5));
        }
        let held = cond(&st);
        drop(out);
        (held, st)
    }

    #[test]
    fn a_reset_request_raises_a_stream_error() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg { messages: vec![(crate::asio_logic::RESET_REQUEST, 0)], ..FakeCfg::default() };
        let (raised, _) = stream_until(cfg, Duration::from_millis(100), |s| s.stream_error.load(Ordering::Relaxed));
        assert!(raised);
    }

    #[test]
    fn an_overload_counts_an_xrun() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg { messages: vec![(crate::asio_logic::OVERLOAD, 0)], ..FakeCfg::default() };
        let (counted, st) = stream_until(cfg, Duration::from_millis(100), |s| s.xrun_count.load(Ordering::Relaxed) == 1);
        assert!(counted);
        assert!(!st.stream_error.load(Ordering::Relaxed), "an xrun is not a lost stream");
    }

    #[test]
    fn a_silent_driver_trips_the_watchdog() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg { stop_after: Some(10), ..FakeCfg::default() };
        let (driver, _) = Fake::driver(cfg);
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(1, 1); 64]);
        let st = Arc::new(PlayerState::new());
        let out = AsioOutput::start(&d, 48_000, c, vp, Arc::clone(&st)).unwrap();
        wait_for(|| st.stream_error.load(Ordering::Relaxed));
        // Once per open: cleared, it stays cleared.
        st.stream_error.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(600));
        assert!(!st.stream_error.load(Ordering::Relaxed));
        drop(out);
    }

    #[test]
    fn a_slow_start_is_no_silence() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg {
            start_takes: Duration::from_millis(1_200),
            first_switch_after: Duration::from_millis(300),
            ..FakeCfg::default()
        };
        let (driver, seen) = Fake::driver(cfg);
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(1, 1); 64]);
        let st = Arc::new(PlayerState::new());
        let out = AsioOutput::start(&d, 48_000, c, vp, Arc::clone(&st)).unwrap();
        wait_for(|| seen.played_bytes() > 0);
        std::thread::sleep(WATCH_EVERY * 2);
        assert!(!st.stream_error.load(Ordering::Relaxed), "lost while it was starting");
        drop(out);
    }

    #[test]
    fn a_rate_changed_under_us_is_a_stream_error() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg { rate_change: Some(44_100.0), ..FakeCfg::default() };
        let (raised, _) = stream_until(cfg, Duration::from_millis(100), |s| s.stream_error.load(Ordering::Relaxed));
        assert!(raised);
        let cfg = FakeCfg { rate_change: Some(48_000.0), ..FakeCfg::default() };
        let (raised, _) = stream_until(cfg, Duration::from_millis(100), |s| s.stream_error.load(Ordering::Relaxed));
        assert!(!raised, "the rate we set is no change");
    }

    fn dsd_state(format: NativeDsdFormat) -> Arc<PlayerState> {
        let st = Arc::new(PlayerState::new());
        st.set_stream_mode(PlayMode::NativeDsd(NativeDsdCap { format, word_rate: 5_644_800 / 8 }));
        st
    }

    /// DSD128 payload frames: one 16-bit word per channel, as the ring carries them.
    fn dsd_ring(words: &[(u16, u16)]) -> (Consumer<f32>, Producer<f32>) {
        let frames: Vec<(i32, i32)> = words.iter().map(|&(l, r)| (i32::from(l), i32::from(r))).collect();
        ring_of(&frames)
    }

    #[test]
    fn dsd_reaches_the_driver_bit_exact() {
        let _serial = one_at_a_time();
        let words: Vec<(u16, u16)> = (0..64u16).map(|i| (0x1234u16.wrapping_mul(i + 1), 0xF00Du16 ^ i)).collect();
        for (format, st_type) in [
            (NativeDsdFormat::Asio8Msb, crate::asio_logic::ST_DSD_INT8_MSB1),
            (NativeDsdFormat::Asio8Lsb, crate::asio_logic::ST_DSD_INT8_LSB1),
        ] {
            // 8192 bits = 1 KB a half, as the PCM tests' halves: at the default
            // 256 (32 bytes) the fake's ~2 ms switches need ~11 s to play
            // the relock silence, past `wait_for`'s 3 s.
            let cfg = FakeCfg { dsd_rates: vec![5_644_800.0], dsd_type: st_type, buffer: 8192, ..FakeCfg::default() };
            let (driver, seen) = Fake::driver(cfg);
            let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
            let (c, vp) = dsd_ring(&words);
            let out = AsioOutput::start(&d, 5_644_800 / 16, c, vp, dsd_state(format)).unwrap();
            assert_eq!(out.bits(), 1);
            // Relock silence first: 0.15 s of 5.6 MHz is ~106 KB a channel.
            wait_for(|| seen.played_bytes() >= words.len() * 2 + 5_644_800 / 8 / 4);
            drop(out);
            assert!(seen.log.lock().unwrap().contains(&"rate 5644800".to_string()), "the driver runs at the DSD bit rate");
            let p = seen.played.lock().unwrap();
            let p = [after_relock(&p[0], 1, 0x69), after_relock(&p[1], 1, 0x69)];
            for (i, &(l, r)) in words.iter().enumerate() {
                let word = |c: usize| {
                    let b = [p[c][i * 2], p[c][i * 2 + 1]];
                    let b = if format == NativeDsdFormat::Asio8Lsb { b.map(u8::reverse_bits) } else { b };
                    u16::from_be_bytes(b)
                };
                assert_eq!((word(0), word(1)), (l, r), "{format:?} frame {i}");
            }
        }
    }

    #[test]
    fn dsd_then_pcm_switches_format_on_the_same_driver() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg { dsd_rates: vec![5_644_800.0], ..FakeCfg::default() };
        let (driver, seen) = Fake::driver(cfg);
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = dsd_ring(&[(0x6969, 0x6969); 8]);
        drop(AsioOutput::start(&d, 5_644_800 / 16, c, vp, dsd_state(NativeDsdFormat::Asio8Msb)).unwrap());
        let (c, vp) = ring_of(&[(1, 1); 8]);
        let out = AsioOutput::start(&d, 48_000, c, vp, Arc::new(PlayerState::new())).unwrap();
        assert_eq!(out.bits(), 32);
        drop(out);
        let log = seen.log.lock().unwrap();
        let formats: Vec<&str> = log.iter().filter(|l| l.starts_with("format")).map(String::as_str).collect();
        assert_eq!(formats, ["format 1", "format 0"]);
        assert_eq!(log.iter().filter(|l| *l == "init").count(), 1, "one driver");
    }

    #[test]
    fn dsd_open_failure_falls_back() {
        let _serial = one_at_a_time();
        let cfg = FakeCfg {
            dsd_rates: vec![5_644_800.0],
            dsd_buffers_fail: true,
            error: "DSD buffers refused".into(),
            ..FakeCfg::default()
        };
        let (driver, seen) = Fake::driver(cfg);
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = dsd_ring(&[(0x6969, 0x6969); 8]);
        let e = AsioOutput::start(&d, 5_644_800 / 16, c, vp, dsd_state(NativeDsdFormat::Asio8Msb)).err().unwrap();
        assert!(e.to_string().contains("DSD buffers refused"), "{e}");
        let last_format = seen.log.lock().unwrap().iter().rfind(|l| l.starts_with("format")).cloned();
        assert_eq!(last_format.as_deref(), Some("format 0"), "left in PCM");
        let (c, vp) = ring_of(&[(1, 1); 8]);
        assert!(AsioOutput::start(&d, 48_000, c, vp, Arc::new(PlayerState::new())).is_ok(), "usable for PCM next");
    }

    #[test]
    fn a_callback_still_inside_keeps_the_stream_held() {
        let _serial = one_at_a_time();
        let (inside_tx, inside_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            with_active(|_| {});
            enter_callback();
            inside_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            leave_callback();
        });
        inside_rx.recv().unwrap();
        // A message from another driver thread comes and goes meanwhile.
        with_active(|_| {});
        assert!(callbacks_inside(), "the first callback is still inside");
        go_tx.send(()).unwrap();
        first.join().unwrap();
        assert!(!callbacks_inside());
    }

    #[test]
    fn an_unsupported_sample_type_refuses_the_open() {
        let _serial = one_at_a_time();
        let (driver, _) = Fake::driver(FakeCfg { pcm_type: 27, ..FakeCfg::default() });
        let d = Arc::new(AsioDriver::load_fake(driver).unwrap());
        let (c, vp) = ring_of(&[(1, 1); 8]);
        let e = AsioOutput::start(&d, 48_000, c, vp, Arc::new(PlayerState::new())).err().unwrap();
        assert!(e.to_string().contains("not supported"), "{e}");
    }

    /// A driver object with the IASIO layout, configurable, logging its calls.
    pub(super) mod fake {
        use std::ffi::c_void;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        use crate::asio_sys::*;

        #[derive(Clone)]
        pub struct FakeCfg {
            pub outputs: i32,
            pub rates: Vec<f64>,
            /// Empty: the driver does not do DSD.
            pub dsd_rates: Vec<f64>,
            pub pcm_type: i32,
            pub dsd_type: i32,
            pub buffer: i32,
            pub init_ok: bool,
            pub error: String,
            /// `create_buffers` fails in DSD mode.
            pub dsd_buffers_fail: bool,
            /// One `buffer_switch` from inside `dispose_buffers`.
            pub late_callback: bool,
            /// Sent through `asio_message` after the first buffer switch.
            pub messages: Vec<(i32, i32)>,
            /// Reported through `sample_rate_did_change` after the first switch.
            pub rate_change: Option<f64>,
            /// Goes silent after this many buffer switches.
            pub stop_after: Option<usize>,
            /// `set_sample_rate` fails (a driver whose clock is held elsewhere).
            pub refuse_rates: bool,
            /// `set_sample_rate` takes this long (a Scarlett changing its clock).
            pub rate_delay: std::time::Duration,
            /// `start` takes this long, and the first buffer switch comes
            /// this long after it.
            pub start_takes: std::time::Duration,
            pub first_switch_after: std::time::Duration,
        }

        impl Default for FakeCfg {
            fn default() -> Self {
                FakeCfg {
                    outputs: 2,
                    rates: vec![44_100.0, 48_000.0, 96_000.0],
                    dsd_rates: vec![2_822_400.0],
                    pcm_type: crate::asio_logic::ST_INT32_LSB,
                    dsd_type: crate::asio_logic::ST_DSD_INT8_MSB1,
                    buffer: 256,
                    init_ok: true,
                    error: String::new(),
                    dsd_buffers_fail: false,
                    late_callback: false,
                    messages: Vec::new(),
                    rate_change: None,
                    stop_after: None,
                    refuse_rates: false,
                    rate_delay: std::time::Duration::ZERO,
                    start_takes: std::time::Duration::ZERO,
                    first_switch_after: std::time::Duration::ZERO,
                }
            }
        }

        pub type Log = Arc<Mutex<Vec<String>>>;

        /// What the test reads back: the calls, and every half the host filled
        /// (left, right), in the order the fake played them.
        #[derive(Clone, Default)]
        pub struct Seen {
            pub log: Log,
            pub played: Arc<Mutex<[Vec<u8>; 2]>>,
        }

        impl Seen {
            pub fn count(&self, call: &str) -> usize {
                self.log.lock().unwrap().iter().filter(|l| *l == call).count()
            }

            pub fn played_bytes(&self) -> usize {
                self.played.lock().unwrap()[0].len()
            }
        }

        #[derive(Default)]
        struct Inner {
            dsd: bool,
            rate: f64,
            /// `[channel][half]`.
            bufs: Vec<[Vec<u8>; 2]>,
            callbacks: usize,
            running: Arc<AtomicBool>,
            thread: Option<std::thread::JoinHandle<()>>,
        }

        #[repr(C)]
        pub struct Fake {
            vtbl: *const AsioVtbl,
            cfg: FakeCfg,
            seen: Seen,
            inner: Mutex<Inner>,
        }

        impl Fake {
            /// A driver to hand to `AsioDriver::load_fake`, and what it saw.
            pub fn driver(cfg: FakeCfg) -> (impl FnOnce() -> Driver + Send + 'static, Seen) {
                let seen = Seen::default();
                let s = seen.clone();
                let make = move || {
                    let inner = Mutex::new(Inner { rate: 44_100.0, ..Inner::default() });
                    let f = Box::new(Fake { vtbl: &VTBL, cfg, seen: s, inner });
                    // SAFETY: a Fake starts with its vtable pointer; `release` frees it.
                    unsafe { Driver::from_raw(Box::into_raw(f).cast()) }
                };
                (make, seen)
            }
        }

        fn me<'a>(this: *mut c_void) -> &'a Fake {
            // SAFETY: every vtable entry is called with the Fake it belongs to.
            unsafe { &*this.cast::<Fake>() }
        }

        fn log(this: *mut c_void, s: String) {
            me(this).seen.log.lock().unwrap().push(s);
        }

        fn copy_text(out: *mut u8, text: &str) {
            let b = text.as_bytes();
            // SAFETY: callers pass buffers of at least 64 bytes; text is shorter.
            unsafe {
                std::ptr::copy_nonoverlapping(b.as_ptr(), out, b.len().min(63));
                *out.add(b.len().min(63)) = 0;
            }
        }

        unsafe extern "system" fn query_interface(_: *mut c_void, _: *const windows_sys::core::GUID, _: *mut *mut c_void) -> i32 {
            -1
        }
        unsafe extern "system" fn add_ref(_: *mut c_void) -> u32 {
            2
        }
        unsafe extern "system" fn release(this: *mut c_void) -> u32 {
            log(this, "release".into());
            // SAFETY: created by `Fake::new` with Box::into_raw.
            drop(unsafe { Box::from_raw(this.cast::<Fake>()) });
            0
        }
        unsafe extern "system" fn init(this: *mut c_void, _: *mut c_void) -> i32 {
            log(this, "init".into());
            me(this).cfg.init_ok as i32
        }
        unsafe extern "system" fn get_driver_name(_: *mut c_void, out: *mut u8) {
            copy_text(out, "Fake ASIO");
        }
        unsafe extern "system" fn get_driver_version(_: *mut c_void) -> i32 {
            1
        }
        unsafe extern "system" fn get_error_message(this: *mut c_void, out: *mut u8) {
            copy_text(out, &me(this).cfg.error);
        }
        unsafe extern "system" fn start(this: *mut c_void) -> i32 {
            log(this, "start".into());
            let f = me(this);
            std::thread::sleep(f.cfg.start_takes);
            let first_switch_after = f.cfg.first_switch_after;
            let mut inner = f.inner.lock().unwrap();
            inner.running.store(true, Ordering::SeqCst);
            let running = Arc::clone(&inner.running);
            // SAFETY of the raw parts below: the buffers and callbacks stay
            // alive until `stop` has joined this thread.
            let ptrs: Vec<[usize; 2]> = inner.bufs.iter().map(|b| [b[0].as_ptr() as usize, b[1].as_ptr() as usize]).collect();
            let len = inner.bufs.first().map_or(0, |b| b[0].len());
            let cbs = inner.callbacks;
            let played = Arc::clone(&f.seen.played);
            let (messages, rate_change, stop_after) = (f.cfg.messages.clone(), f.cfg.rate_change, f.cfg.stop_after);
            inner.thread = Some(std::thread::spawn(move || {
                // SAFETY: set by create_buffers from the host's static callbacks.
                let cbs = unsafe { &*(cbs as *const AsioCallbacks) };
                std::thread::sleep(first_switch_after);
                let mut half = 0;
                let mut switches = 0;
                while running.load(Ordering::SeqCst) {
                    if stop_after.is_some_and(|n| switches >= n) {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    (cbs.buffer_switch)(half as i32, 1);
                    switches += 1;
                    if switches == 1 {
                        for &(sel, val) in &messages {
                            (cbs.asio_message)(sel, val, std::ptr::null_mut(), std::ptr::null_mut());
                        }
                        if let Some(r) = rate_change {
                            (cbs.sample_rate_did_change)(r);
                        }
                    }
                    let mut p = played.lock().unwrap();
                    for (c, chan) in ptrs.iter().enumerate().take(2) {
                        // SAFETY: a buffer of `len` bytes owned by the fake.
                        p[c].extend_from_slice(unsafe { std::slice::from_raw_parts(chan[half] as *const u8, len) });
                    }
                    drop(p);
                    half ^= 1;
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }));
            ASE_OK
        }
        unsafe extern "system" fn stop(this: *mut c_void) -> i32 {
            log(this, "stop".into());
            let f = me(this);
            let t = {
                let mut inner = f.inner.lock().unwrap();
                inner.running.store(false, Ordering::SeqCst);
                inner.thread.take()
            };
            if let Some(t) = t {
                let _ = t.join();
            }
            ASE_OK
        }
        unsafe extern "system" fn get_channels(this: *mut c_void, i: *mut i32, o: *mut i32) -> i32 {
            // SAFETY: out-pointers from the binding.
            unsafe {
                *i = 0;
                *o = me(this).cfg.outputs;
            }
            ASE_OK
        }
        unsafe extern "system" fn get_latencies(_: *mut c_void, i: *mut i32, o: *mut i32) -> i32 {
            // SAFETY: out-pointers from the binding.
            unsafe {
                *i = 0;
                *o = 0;
            }
            ASE_OK
        }
        unsafe extern "system" fn get_buffer_size(this: *mut c_void, a: *mut i32, b: *mut i32, c: *mut i32, d: *mut i32) -> i32 {
            let n = me(this).cfg.buffer;
            // SAFETY: out-pointers from the binding.
            unsafe {
                *a = n;
                *b = n;
                *c = n;
                *d = 0;
            }
            ASE_OK
        }
        unsafe extern "system" fn can_sample_rate(this: *mut c_void, r: f64) -> i32 {
            let f = me(this);
            let dsd = f.inner.lock().unwrap().dsd;
            let list = if dsd { &f.cfg.dsd_rates } else { &f.cfg.rates };
            if list.contains(&r) { ASE_OK } else { ASE_NOT_PRESENT }
        }
        unsafe extern "system" fn get_sample_rate(this: *mut c_void, r: *mut f64) -> i32 {
            // SAFETY: out-pointer from the binding.
            unsafe { *r = me(this).inner.lock().unwrap().rate };
            ASE_OK
        }
        unsafe extern "system" fn set_sample_rate(this: *mut c_void, r: f64) -> i32 {
            if me(this).cfg.refuse_rates {
                return ASE_NOT_PRESENT;
            }
            std::thread::sleep(me(this).cfg.rate_delay);
            log(this, format!("rate {r}"));
            me(this).inner.lock().unwrap().rate = r;
            ASE_OK
        }
        unsafe extern "system" fn get_clock_sources(_: *mut c_void, _: *mut c_void, n: *mut i32) -> i32 {
            // SAFETY: out-pointer from the binding.
            unsafe { *n = 0 };
            ASE_OK
        }
        unsafe extern "system" fn set_clock_source(_: *mut c_void, _: i32) -> i32 {
            ASE_OK
        }
        unsafe extern "system" fn get_sample_position(_: *mut c_void, _: *mut i64, _: *mut i64) -> i32 {
            ASE_NOT_PRESENT
        }
        unsafe extern "system" fn get_channel_info(this: *mut c_void, info: *mut AsioChannelInfo) -> i32 {
            let f = me(this);
            let dsd = f.inner.lock().unwrap().dsd;
            // SAFETY: the binding's struct.
            unsafe { (*info).sample_type = if dsd { f.cfg.dsd_type } else { f.cfg.pcm_type } };
            ASE_OK
        }
        unsafe extern "system" fn create_buffers(
            this: *mut c_void,
            infos: *mut AsioBufferInfo,
            n: i32,
            size: i32,
            callbacks: *const AsioCallbacks,
        ) -> i32 {
            log(this, "create_buffers".into());
            let f = me(this);
            let mut inner = f.inner.lock().unwrap();
            if inner.dsd && f.cfg.dsd_buffers_fail {
                return -998; // ASE_InvalidParameter, as the Mytek report
            }
            let bytes = if inner.dsd {
                size as usize / 8
            } else {
                size as usize
                    * match f.cfg.pcm_type {
                        16 => 2,
                        17 => 3,
                        _ => 4,
                    }
            };
            inner.bufs = (0..n).map(|_| [vec![0u8; bytes], vec![0u8; bytes]]).collect();
            inner.callbacks = callbacks as usize;
            // SAFETY: `n` infos from the host.
            let infos = unsafe { std::slice::from_raw_parts_mut(infos, n as usize) };
            for (i, b) in infos.iter_mut().zip(inner.bufs.iter_mut()) {
                i.buffers = [b[0].as_mut_ptr().cast(), b[1].as_mut_ptr().cast()];
            }
            ASE_OK
        }
        unsafe extern "system" fn dispose_buffers(this: *mut c_void) -> i32 {
            log(this, "dispose_buffers".into());
            let f = me(this);
            let cbs = f.inner.lock().unwrap().callbacks;
            if f.cfg.late_callback && cbs != 0 {
                // One more switch after the host stopped us (some drivers do).
                // SAFETY: the host's static callbacks.
                (unsafe { &*(cbs as *const AsioCallbacks) }.buffer_switch)(0, 1);
            }
            let mut inner = f.inner.lock().unwrap();
            inner.bufs.clear();
            inner.callbacks = 0;
            ASE_OK
        }
        unsafe extern "system" fn control_panel(_: *mut c_void) -> i32 {
            ASE_NOT_PRESENT
        }
        unsafe extern "system" fn future(this: *mut c_void, selector: i32, opt: *mut c_void) -> i32 {
            let f = me(this);
            if f.cfg.dsd_rates.is_empty() {
                return ASE_NOT_PRESENT;
            }
            // SAFETY: every IO-format selector passes an AsioIoFormat.
            let format = unsafe { (*opt.cast::<AsioIoFormat>()).format_type };
            match selector {
                K_ASIO_CAN_DO_IO_FORMAT => ASE_SUCCESS,
                K_ASIO_SET_IO_FORMAT => {
                    log(this, format!("format {format}"));
                    f.inner.lock().unwrap().dsd = format == K_ASIO_DSD_FORMAT;
                    ASE_SUCCESS
                }
                _ => ASE_NOT_PRESENT,
            }
        }
        unsafe extern "system" fn output_ready(_: *mut c_void) -> i32 {
            ASE_NOT_PRESENT
        }

        static VTBL: AsioVtbl = AsioVtbl {
            query_interface,
            add_ref,
            release,
            init,
            get_driver_name,
            get_driver_version,
            get_error_message,
            start,
            stop,
            get_channels,
            get_latencies,
            get_buffer_size,
            can_sample_rate,
            get_sample_rate,
            set_sample_rate,
            get_clock_sources,
            set_clock_source,
            get_sample_position,
            get_channel_info,
            create_buffers,
            dispose_buffers,
            control_panel,
            future,
            output_ready,
        };
    }
}
