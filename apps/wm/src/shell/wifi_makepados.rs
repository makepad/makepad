//! The Wi-Fi dropdown's backend on MakepadOS: the same panel, link and commands as over iwd
//! (`wifi_linux.rs`), answered by the system's own Wi-Fi. Its host symbols (`__mkp_wifi_*`) give
//! one status text and take four requests, none of which waits for the radio, and the system
//! keeps the saved networks: what any app changes there shows here with the next reading.
//!
//! One worker reads the status, often while someone looks or the radio is busy and seldom
//! otherwise, and wakes the desktop only when it changed. A network's `path` is its name. A
//! passphrase moves into the worker in its `Secret`, goes to the system once and is wiped.

use super::wifi_linux::{
    notify, IfAddr, RadioState, Secret, Security, StationState, WifiEvent, WifiLink, WifiNetwork, WifiSnapshot, WorkerCommand,
};
use makepad_strict_json::Value;
use makepad_widgets::makepad_platform::thread::ThreadSpawner;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

const EPERM: i32 = -1;
const EAGAIN: i32 = -11;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const ENOSPC: isize = -28;
/// The first room for the status text, and the most it may ask for.
const ROOM: usize = 32 << 10;
const ROOM_MAX: usize = 256 << 10;

const BUSY_POLL: Duration = Duration::from_millis(400);
const REST_POLL: Duration = Duration::from_secs(4);
/// A command means someone looks. The open dropdown sends one every other second.
const ATTENTION: Duration = Duration::from_secs(5);
/// How long an accepted connection may take to show in the status, and to be made.
const START_GRACE: Duration = Duration::from_secs(5);
const CONNECT_LIMIT: Duration = Duration::from_secs(45);

/// The system's calls. A request answers 0 once it is accepted, or a negative errno.
pub trait Calls: Send {
    /// Writes the status and returns its length.
    fn status(&self, out: &mut [u8]) -> isize;
    fn scan(&self) -> i32;
    /// No passphrase asks for the saved one, or an open network.
    fn connect(&self, ssid: &[u8], passphrase: &[u8], save: bool) -> i32;
    fn disconnect(&self) -> i32;
    fn forget(&self, ssid: &[u8]) -> i32;
}

/// The system's Wi-Fi, or `None` where there is no such system.
pub fn calls() -> Option<Box<dyn Calls>> {
    system::calls()
}

pub fn start(spawner: &ThreadSpawner, calls: Box<dyn Calls>) -> Result<WifiLink, String> {
    WifiLink::spawn(spawner, None, move |rx, tx, stop| Worker::new(calls, tx).run(rx, &stop))
}

fn refusal(code: i32) -> &'static str {
    match code {
        EPERM => "The desktop may not manage Wi-Fi",
        EAGAIN => "Wi-Fi is busy: try again in a moment",
        ENODEV => "The Wi-Fi adapter is not ready",
        EINVAL => "This network's name or password cannot be used",
        _ => "The system could not answer",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State { NoAdapter, UnsupportedHw, MissingFirmware, MissingPhyProfile, Ready, Scanning, Connecting, Connected, Error }

impl State {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "no_adapter" => Self::NoAdapter,
            "unsupported_hw" => Self::UnsupportedHw,
            "missing_firmware" => Self::MissingFirmware,
            "missing_phy_profile" => Self::MissingPhyProfile,
            "ready" => Self::Ready,
            "scanning" => Self::Scanning,
            "connecting" => Self::Connecting,
            "connected" => Self::Connected,
            "error" => Self::Error,
            _ => return None,
        })
    }
    /// Whether the radio takes requests.
    fn is_operational(self) -> bool {
        matches!(self, Self::Ready | Self::Scanning | Self::Connecting | Self::Connected)
    }
}

fn security(name: &str) -> Security {
    match name {
        "Open" => Security::Open,
        "WPA2" | "WPA3" | "WPA2/WPA3" => Security::Psk,
        _ => Security::Unsupported,
    }
}

/// One status text, read.
#[derive(Clone, Debug, PartialEq)]
struct Reading {
    state: State,
    /// The network joined, or being joined.
    ssid: String,
    error: String,
    snapshot: WifiSnapshot,
}

impl Reading {
    /// `None` for a text this desktop does not know how to read.
    fn parse(text: &[u8]) -> Option<Self> {
        let json = makepad_strict_json::parse(text).ok()?;
        let word = |key: &str| json.get(key).and_then(Value::as_str).unwrap_or("");
        let dbm = |of: &Value| of.get("rssi_dbm").and_then(Value::as_i64).and_then(|v| i16::try_from(v).ok());
        let state = State::parse(word("state"))?;
        let (ssid, error) = (word("ssid"), word("error"));
        let joined = (state == State::Connected && !ssid.is_empty()).then_some(ssid);

        let mut networks: Vec<WifiNetwork> = Vec::new();
        for found in json.get("networks").and_then(Value::as_arr).unwrap_or(&[]) {
            let flag = |key: &str| found.get(key).and_then(Value::as_bool).unwrap_or(false);
            let name = found.get("ssid").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() { continue; }
            let found = WifiNetwork {
                path: name.into(),
                name: name.into(),
                security: security(found.get("security").and_then(Value::as_str).unwrap_or("")),
                signal_dbm: dbm(found),
                known: flag("saved").then(|| name.into()),
                connected: flag("connected") && joined == Some(name),
            };
            // The system joins by name, so a name is one row: the network it is on, else a protected
            // one before an open one before an unsupported one of the same name, else the strongest.
            let rank = |n: &WifiNetwork| {
                let sec = match n.security {
                    Security::Psk => 2u8,
                    Security::Open => 1,
                    _ => 0,
                };
                (n.connected, sec, n.signal_dbm)
            };
            match networks.iter_mut().find(|n| n.path == name) {
                Some(row) if rank(&found) > rank(row) => *row = found,
                Some(_) => {}
                None => networks.push(found),
            }
        }
        if let Some(name) = joined.filter(|_| !networks.iter().any(|n| n.connected)) {
            // Joined, and left out of the last scan.
            match networks.iter_mut().find(|n| n.path == name) {
                Some(row) => row.connected = true,
                None => networks.push(WifiNetwork {
                    path: name.into(), name: name.into(), security: Security::Unknown, signal_dbm: dbm(&json), known: None, connected: true,
                }),
            }
        }
        networks.sort_by_key(|n| (!n.connected, std::cmp::Reverse(n.signal_dbm)));
        for name in json.get("saved_ssids").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(Value::as_str).filter(|n| !n.is_empty()) {
            match networks.iter_mut().find(|n| n.path == name) {
                Some(row) => row.known = Some(name.into()),
                None => networks.push(WifiNetwork {
                    path: name.into(), name: name.into(), security: Security::OutOfRange, signal_dbm: None, known: Some(name.into()), connected: false,
                }),
            }
        }

        let address = |name: &str, wireless, key| {
            let ipv4 = word(key);
            (!ipv4.is_empty()).then(|| IfAddr { name: name.into(), wireless, ipv4: ipv4.into() })
        };
        let because = |what: &str| if error.is_empty() { what.to_string() } else { format!("{what}: {error}") };
        // A file that is there and does not work has its own reason.
        let file = |what: &str, path: &str| if error.is_empty() || error.ends_with("missing") { format!("Missing {what} ({path})") } else { because(path) };
        let unavailable = match state {
            State::UnsupportedHw => Some(because("Unsupported USB Wi-Fi adapter")),
            State::MissingFirmware => Some(file("firmware", word("fw_path"))),
            State::MissingPhyProfile => Some(file("PHY profile", word("phy_path"))),
            State::Error => Some(because("Adapter fault")),
            _ => None,
        };
        let radio = if state.is_operational() {
            RadioState::On
        } else if state == State::Error {
            RadioState::Off
        } else {
            RadioState::NoDevice
        };
        let snapshot = WifiSnapshot {
            unavailable,
            radio,
            device: (radio != RadioState::NoDevice).then(|| "wlan0".into()),
            state: match state {
                State::Connected => StationState::Connected,
                State::Connecting => StationState::Connecting,
                State::Ready | State::Scanning => StationState::Disconnected,
                _ => StationState::Unknown,
            },
            scanning: state == State::Scanning,
            connected: joined.map(str::to_string),
            networks,
            addresses: [address("eth0", false, "eth_ipv4"), address("wlan0", true, "ipv4")].into_iter().flatten().collect(),
            agent: true,
            online: Some(!matches!(word("active_uplink"), "" | "none")),
            ..Default::default()
        };
        Some(Self { state, ssid: ssid.into(), error: error.into(), snapshot })
    }
}

/// The connection asked for here, until the status shows what came of it.
struct Attempt {
    ssid: String,
    since: Instant,
    started: bool,
    /// What the status said before: the outcome of something else.
    old_error: String,
}

struct Worker {
    calls: Box<dyn Calls>,
    tx: Sender<WifiEvent>,
    room: Vec<u8>,
    scratch: Vec<u8>,
    /// How much of `room` is the last status text.
    len: usize,
    reading: Option<Reading>,
    published: Option<WifiSnapshot>,
    attempt: Option<Attempt>,
    attended: Option<Instant>,
}

impl Worker {
    fn new(calls: Box<dyn Calls>, tx: Sender<WifiEvent>) -> Self {
        Self { calls, tx, room: Vec::new(), scratch: Vec::new(), len: 0, reading: None, published: None, attempt: None, attended: None }
    }

    fn run(mut self, rx: Receiver<WorkerCommand>, stop: &AtomicBool) {
        loop {
            if stop.load(Ordering::Acquire) { return; }
            self.look(Instant::now());
            let command = match rx.recv_timeout(self.pause(Instant::now())) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if stop.load(Ordering::Acquire) { return; }
            if let Some(command) = command { self.handle(command, Instant::now()); }
        }
    }

    /// How long until the next reading.
    fn pause(&self, now: Instant) -> Duration {
        let looked_at = self.attended.is_some_and(|at| now.saturating_duration_since(at) < ATTENTION);
        let busy = self.reading.as_ref().is_some_and(|r| matches!(r.state, State::Scanning | State::Connecting));
        if looked_at || busy || self.attempt.is_some() { BUSY_POLL } else { REST_POLL }
    }

    fn send(&self, event: WifiEvent) {
        notify(&self.tx, event);
    }

    fn read(&mut self) -> Result<(), String> {
        let mut size = self.room.len().max(self.scratch.len()).max(ROOM);
        loop {
            if self.scratch.len() < size { self.scratch.resize(size, 0); }
            let code = self.calls.status(&mut self.scratch[..size]);
            if code == ENOSPC && size < ROOM_MAX { size *= 2; continue; }
            let len = usize::try_from(code).map_err(|_| refusal(code as i32))?;
            let text = self.scratch.get(..len).ok_or("The Wi-Fi status cannot be read")?;
            if self.reading.is_none() || self.room.get(..self.len) != Some(text) {
                self.reading = Some(Reading::parse(text).ok_or("The Wi-Fi status cannot be read")?);
                std::mem::swap(&mut self.room, &mut self.scratch);
                self.len = len;
            }
            return Ok(());
        }
    }

    /// Reads the status, and tells the desktop what changed.
    fn look(&mut self, now: Instant) {
        let snapshot = match self.read() {
            Ok(()) => self.reading.as_ref().map(|r| r.snapshot.clone()).unwrap_or_default(),
            Err(why) => {
                self.reading = None;
                WifiSnapshot { unavailable: Some(why), ..Default::default() }
            }
        };
        if self.published.as_ref() != Some(&snapshot) {
            self.published = Some(snapshot.clone());
            self.send(WifiEvent::Snapshot(snapshot));
        }
        self.follow(now);
    }

    /// Reports the end of the connection asked for.
    fn follow(&mut self, now: Instant) {
        let Some(mut attempt) = self.attempt.take() else { return };
        let Some(reading) = &self.reading else { return self.failed(attempt.ssid, refusal(ENODEV).into(), false) };
        let ours = reading.ssid == attempt.ssid;
        let waited = now.saturating_duration_since(attempt.since);
        match reading.state {
            State::Connected if ours => return self.send(WifiEvent::Connected { path: attempt.ssid }),
            State::Connecting if ours => {
                if waited >= CONNECT_LIMIT { return self.failed(attempt.ssid, "The network does not answer".into(), false); }
                attempt.started = true;
                self.attempt = Some(attempt);
                return;
            }
            state if !state.is_operational() => return self.failed(attempt.ssid, refusal(ENODEV).into(), false),
            _ => {}
        }
        let news = !reading.error.is_empty() && reading.error != attempt.old_error;
        if !attempt.started && !news && waited < START_GRACE {
            self.attempt = Some(attempt);
            return;
        }
        let prefix = format!("{}: ", attempt.ssid);
        let raw_why = if attempt.started || news || reading.error.starts_with(&prefix) {
            reading.error.as_str()
        } else {
            ""
        };
        let why = raw_why.strip_prefix(&prefix).unwrap_or(raw_why);
        // The system names the passphrase where another one could help.
        let protected = self.network(&attempt.ssid).is_some_and(|n| n.security == Security::Psk);
        let wrong_password = protected && why.contains("passphrase") && !why.contains("without a passphrase");
        let mut letters = why.chars();
        let message = match letters.next() {
            Some(first) => first.to_uppercase().chain(letters).collect(),
            None => "Could not join the network".to_string(),
        };
        self.failed(attempt.ssid, message, wrong_password);
    }

    fn failed(&self, path: String, message: String, wrong_password: bool) {
        self.send(WifiEvent::ConnectFailed { path, message, wrong_password });
    }

    fn network(&self, path: &str) -> Option<&WifiNetwork> {
        self.reading.as_ref()?.snapshot.networks.iter().find(|n| n.path == path)
    }

    fn handle(&mut self, command: WorkerCommand, now: Instant) {
        self.attended = Some(now);
        let code = match command {
            // Shows the state again even when it did not change.
            WorkerCommand::Refresh => { self.published = None; 0 }
            WorkerCommand::RefreshAddresses => 0,
            WorkerCommand::Scan => return self.scan(),
            WorkerCommand::Connect { path, secret } => return self.connect(path, secret, now),
            WorkerCommand::Disconnect => { self.attempt = None; self.calls.disconnect() }
            WorkerCommand::CancelConnect => {
                let attempt = self.attempt.take();
                // One that ended meanwhile, well or not, has nothing to cancel; a freshly queued connect
                // that has not yet published `State::Connecting` still needs a FIFO disconnect behind it.
                if self.read().is_ok()
                    && self.reading.as_ref().is_some_and(|r| {
                        r.state == State::Connecting
                            || attempt.as_ref().is_some_and(|a| {
                                !a.started && !(r.state == State::Connected && r.ssid == a.ssid)
                            })
                    })
                {
                    self.calls.disconnect()
                } else {
                    0
                }
            }
            WorkerCommand::Forget { known } => self.calls.forget(known.as_bytes()),
            WorkerCommand::SetPowered(_) => return self.send(WifiEvent::Notice { text: "This adapter has no switch".into(), error: true }),
            WorkerCommand::HotspotSet(_) | WorkerCommand::HotspotRegenerate => {
                return self.send(WifiEvent::Notice { text: "This system has no hotspot".into(), error: true });
            }
        };
        if code != 0 { self.send(WifiEvent::Notice { text: refusal(code).into(), error: true }); }
    }

    fn scan(&mut self) {
        // Opening the dropdown asks too: without a radio its state already says why nothing is found.
        let ready = self.read().is_ok() && self.reading.as_ref().is_some_and(|r| matches!(r.state, State::Ready | State::Scanning | State::Connected));
        let code = if ready { self.calls.scan() } else { 0 };
        if !ready || code != 0 { self.send(WifiEvent::ScanDone { error: (code != 0).then(|| refusal(code).into()) }); }
    }

    fn connect(&mut self, ssid: String, secret: Option<Secret>, now: Instant) {
        self.attempt = None;
        let refused = match self.network(&ssid).map(|n| (n.security, n.known.is_some())) {
            None | Some((Security::OutOfRange, _)) => Some("The network is not in range"),
            Some((Security::Open, _)) => None,
            Some((Security::Psk, known)) if known || secret.is_some() => None,
            Some((Security::Psk, _)) => return self.send(WifiEvent::PasswordNeeded { path: ssid }),
            Some(_) => Some("The network's security is not supported"),
        };
        if let Some(why) = refused { return self.failed(ssid, why.into(), false); }
        let code = self.calls.connect(ssid.as_bytes(), secret.as_ref().map_or(&[], Secret::as_bytes), true);
        drop(secret);
        if code != 0 { return self.failed(ssid, refusal(code).into(), false); }
        self.send(WifiEvent::Connecting { path: ssid.clone() });
        let old_error = self.reading.as_ref().map_or(String::new(), |r| r.error.clone());
        self.attempt = Some(Attempt { ssid, since: now, started: false, old_error });
    }
}

#[cfg(makepad_os)]
mod system {
    use super::Calls;
    use std::ffi::{c_char, c_void, CStr};

    struct Host {
        status: unsafe extern "C" fn(*mut u8, usize) -> isize,
        scan: unsafe extern "C" fn() -> i32,
        connect: unsafe extern "C" fn(*const u8, usize, *const u8, usize, u8) -> i32,
        disconnect: unsafe extern "C" fn() -> i32,
        forget: unsafe extern "C" fn(*const u8, usize) -> i32,
    }

    /// Looked up by name, so the desktop also runs on an image from before Wi-Fi.
    fn symbol(name: &CStr) -> Option<*mut c_void> {
        extern "C" { fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void; }
        // SAFETY: dlsym takes any handle on MakepadOS and a C string.
        let entry = unsafe { dlsym(std::ptr::null_mut(), name.as_ptr()) };
        (!entry.is_null()).then_some(entry)
    }

    pub(super) fn calls() -> Option<Box<dyn Calls>> {
        let (status, scan) = (symbol(c"__mkp_wifi_status")?, symbol(c"__mkp_wifi_scan")?);
        let (connect, disconnect) = (symbol(c"__mkp_wifi_connect")?, symbol(c"__mkp_wifi_disconnect")?);
        let forget = symbol(c"__mkp_wifi_forget")?;
        // SAFETY: relax_host's wifi_host registers these names only for functions of these types.
        let host = unsafe {
            Host {
                status: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut u8, usize) -> isize>(status),
                scan: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(scan),
                connect: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const u8, usize, *const u8, usize, u8) -> i32>(connect),
                disconnect: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(disconnect),
                forget: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const u8, usize) -> i32>(forget),
            }
        };
        Some(Box::new(host))
    }

    impl Calls for Host {
        fn status(&self, out: &mut [u8]) -> isize {
            // SAFETY: `out` is valid for its whole length.
            unsafe { (self.status)(out.as_mut_ptr(), out.len()) }
        }
        fn scan(&self) -> i32 {
            // SAFETY: takes nothing.
            unsafe { (self.scan)() }
        }
        fn connect(&self, ssid: &[u8], passphrase: &[u8], save: bool) -> i32 {
            // SAFETY: both slices are valid for their lengths, and the host copies them.
            unsafe { (self.connect)(ssid.as_ptr(), ssid.len(), passphrase.as_ptr(), passphrase.len(), u8::from(save)) }
        }
        fn disconnect(&self) -> i32 {
            // SAFETY: takes nothing.
            unsafe { (self.disconnect)() }
        }
        fn forget(&self, ssid: &[u8]) -> i32 {
            // SAFETY: the slice is valid for its length, and the host copies it.
            unsafe { (self.forget)(ssid.as_ptr(), ssid.len()) }
        }
    }
}

/// Another system has its own Wi-Fi service. `MAKEPAD_WM_WIFI_MOCK` names a state to show this one in.
#[cfg(not(makepad_os))]
mod system {
    pub(super) fn calls() -> Option<Box<dyn super::Calls>> {
        let scene = std::env::var("MAKEPAD_WM_WIFI_MOCK").ok()?;
        Some(Box::new(super::mock::Mock::scene(&scene)?))
    }
}

/// An adapter that exists only in memory, for the tests and for a look at the dropdown.
#[cfg(not(makepad_os))]
mod mock {
    use super::{Calls, EINVAL, ENODEV, ENOSPC};
    use makepad_strict_json::{obj, s, Value};
    use std::sync::{Arc, Mutex};

    const SEEN: [(&str, i64, &str); 9] = [
        ("Workshop", -51, "WPA2/WPA3"), ("Bench 2", -58, "WPA2"), ("Lab guest", -63, "Open"), ("Upstairs", -66, "WPA3"),
        ("Printer hall with a very long na", -71, "WPA2"), ("Office", -74, "Unsupported"), ("Workshop", -80, "WPA2/WPA3"),
        ("Garden", -86, "WPA2"), ("Garden", -60, "Open"),
    ];
    /// The passphrase every network of the mock refuses.
    pub(super) const WRONG: &[u8] = b"wrong password";

    #[derive(Clone)]
    pub(super) struct Radio {
        pub state: &'static str,
        pub ssid: String,
        pub saved: Vec<String>,
        pub error: String,
        pub ethernet: bool,
        /// Readings until a scan or a connection ends.
        pub left: u32,
        pub refuses: bool,
        /// Each request, a passphrase as its length.
        pub asked: Vec<String>,
        /// What every call answers instead, if not 0.
        pub code: i32,
    }

    #[derive(Clone)]
    pub(super) struct Mock(pub(super) Arc<Mutex<Radio>>);

    impl Mock {
        /// The names `MAKEPAD_WM_WIFI_MOCK` takes.
        pub(super) fn scene(name: &str) -> Option<Self> {
            let (state, error) = match name {
                "connected" | "both" => ("connected", ""),
                "ready" | "ethernet" => ("ready", ""),
                "no_adapter" => ("no_adapter", ""),
                "unsupported" => ("unsupported_hw", ""),
                "missing_firmware" => ("missing_firmware", ""),
                "missing_phy" => ("missing_phy_profile", "the PHY profile file is missing"),
                "error" => ("error", "the chip does not answer: power on"),
                _ => return None,
            };
            Some(Self(Arc::new(Mutex::new(Radio {
                state, error: error.into(), left: 0, refuses: false, asked: Vec::new(), code: 0,
                ssid: if state == "connected" { "Workshop".into() } else { String::new() },
                saved: ["Workshop", "Upstairs", "Field van"].map(String::from).to_vec(),
                ethernet: !matches!(name, "connected" | "ready"),
            }))))
        }

        pub(super) fn radio(&self) -> std::sync::MutexGuard<'_, Radio> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn ask(&self, what: String, needs_radio: bool, then: impl FnOnce(&mut Radio)) -> i32 {
            let mut radio = self.radio();
            if radio.code != 0 { return radio.code; }
            if needs_radio && !radio.works() { return ENODEV; }
            radio.asked.push(what);
            then(&mut radio);
            0
        }
    }

    impl Radio {
        fn works(&self) -> bool { matches!(self.state, "ready" | "scanning" | "connecting" | "connected") }

        /// A scan and a connection take a few readings, as they take a while on the radio.
        fn advance(&mut self) {
            self.left = self.left.saturating_sub(1);
            if self.left > 0 { return; }
            match self.state {
                "scanning" => self.state = if self.ssid.is_empty() { "ready" } else { "connected" },
                "connecting" if self.refuses => {
                    self.error = format!("{}: wrong passphrase", std::mem::take(&mut self.ssid));
                    self.state = "ready";
                }
                "connecting" => {
                    self.state = "connected";
                    if !self.saved.contains(&self.ssid) { self.saved.push(self.ssid.clone()); }
                }
                _ => {}
            }
        }

        fn json(&self) -> String {
            let on = self.state == "connected";
            let networks = SEEN.iter().enumerate().filter(|_| self.works()).map(|(i, (ssid, dbm, security))| obj(vec![
                ("ssid", s(*ssid)), ("rssi_dbm", Value::Int(*dbm)), ("security", s(*security)),
                ("saved", Value::Bool(self.saved.iter().any(|n| n == ssid))),
                ("connected", Value::Bool(on && SEEN.iter().position(|n| n.0 == self.ssid) == Some(i))),
            ]));
            obj(vec![
                ("state", s(self.state)), ("fw_path", s("/firmware/rtw88/rtw8822b_fw.bin")), ("phy_path", s("/firmware/rtw88/rtw8822b_phy.bin")),
                ("ssid", s(&self.ssid)), ("rssi_dbm", if on { Value::Int(-51) } else { Value::Null }),
                ("ipv4", s(if on { "192.0.2.7" } else { "" })), ("eth_ipv4", s(if self.ethernet { "198.51.100.7" } else { "" })),
                ("active_uplink", s(match (self.ethernet, on) { (true, true) => "both", (true, _) => "ethernet", (_, true) => "wifi", _ => "none" })),
                ("error", s(&self.error)), ("saved_ssids", Value::Arr(self.saved.iter().map(s).collect())),
                ("networks", Value::Arr(networks.collect())),
            ]).to_json()
        }
    }

    impl Calls for Mock {
        fn status(&self, out: &mut [u8]) -> isize {
            let mut radio = self.radio();
            if radio.code != 0 { return radio.code as isize; }
            radio.advance();
            let text = radio.json();
            let Some(room) = out.get_mut(..text.len()) else { return ENOSPC };
            room.copy_from_slice(text.as_bytes());
            text.len() as isize
        }
        fn scan(&self) -> i32 {
            self.ask("scan".into(), true, |r| (r.state, r.left) = ("scanning", 4))
        }
        fn connect(&self, ssid: &[u8], passphrase: &[u8], save: bool) -> i32 {
            let Ok(name) = std::str::from_utf8(ssid) else { return EINVAL };
            if !(1..=32).contains(&ssid.len()) || !matches!(passphrase.len(), 0 | 8..=63) { return EINVAL; }
            self.ask(format!("connect {name} {} {save}", passphrase.len()), true, |r| {
                (r.state, r.left, r.refuses) = ("connecting", 4, passphrase == WRONG);
                (r.ssid, r.error) = (name.into(), String::new());
            })
        }
        fn disconnect(&self) -> i32 {
            self.ask("disconnect".into(), true, |r| { r.state = "ready"; r.ssid.clear(); })
        }
        fn forget(&self, ssid: &[u8]) -> i32 {
            let name = String::from_utf8_lossy(ssid).into_owned();
            self.ask(format!("forget {name}"), false, |r| {
                r.saved.retain(|n| *n != name);
                if r.ssid == name { r.state = "ready"; r.ssid.clear(); }
            })
        }
    }
}

#[cfg(all(test, not(makepad_os)))]
mod tests {
    use super::super::wifi_linux::{WifiCommand, WifiPhase, WifiUi};
    use super::mock::{Mock, WRONG};
    use super::*;
    use std::sync::mpsc::channel;

    /// The worker over a mock, and the dropdown's state as the desktop feeds it.
    struct Desk { mock: Mock, worker: Worker, rx: Receiver<WifiEvent>, ui: WifiUi, now: Instant }

    impl Desk {
        fn new(scene: &str) -> Self {
            let (tx, rx) = channel();
            let mock = Mock::scene(scene).unwrap();
            let mut desk = Self { worker: Worker::new(Box::new(mock.clone()), tx), mock, rx, ui: WifiUi::default(), now: Instant::now() };
            desk.look();
            desk
        }
        fn look(&mut self) {
            self.now += self.worker.pause(self.now);
            self.worker.look(self.now);
            while let Ok(event) = self.rx.try_recv() { self.ui.apply(event); }
        }
        fn send(&mut self, command: WorkerCommand) {
            self.worker.handle(command, self.now);
            self.look();
        }
        fn tap(&mut self, ssid: &str) {
            let row = self.ui.snapshot.networks.iter().position(|n| n.name == ssid).unwrap();
            match self.ui.activate_row(row) {
                Some(WifiCommand::Connect { path }) => self.send(WorkerCommand::Connect { path, secret: None }),
                None => {}
                other => panic!("{other:?}"),
            }
        }
        fn password(&mut self, text: &[u8]) {
            assert!(self.ui.text_input(std::str::from_utf8(text).unwrap()));
            let Some(WifiCommand::ConnectWithPassphrase { path }) = self.ui.submit() else { panic!("not submitted") };
            let secret = self.ui.take_secret(&path);
            self.send(WorkerCommand::Connect { path, secret });
        }
        fn settle(&mut self) { for _ in 0..6 { self.look(); } }
        fn asked(&self) -> Vec<String> { std::mem::take(&mut self.mock.radio().asked) }
        fn row(&self, ssid: &str) -> &WifiNetwork { self.ui.snapshot.networks.iter().find(|n| n.name == ssid).unwrap() }
        fn notice(&self) -> &str { match &self.ui.phase { WifiPhase::Notice { text, .. } => text, _ => "" } }
    }

    #[test]
    fn every_state_reads_as_what_it_is_and_keeps_the_wired_address() {
        let fw = "Missing firmware (/firmware/rtw88/rtw8822b_fw.bin)";
        let phy = "Missing PHY profile (/firmware/rtw88/rtw8822b_phy.bin)";
        for (scene, radio, unavailable, state) in [
            ("no_adapter", RadioState::NoDevice, None, StationState::Unknown),
            ("unsupported", RadioState::NoDevice, Some("Unsupported USB Wi-Fi adapter"), StationState::Unknown),
            ("missing_firmware", RadioState::NoDevice, Some(fw), StationState::Unknown),
            ("missing_phy", RadioState::NoDevice, Some(phy), StationState::Unknown),
            ("error", RadioState::Off, Some("Adapter fault: the chip does not answer: power on"), StationState::Unknown),
            ("ethernet", RadioState::On, None, StationState::Disconnected),
            ("both", RadioState::On, None, StationState::Connected),
        ] {
            let snap = Desk::new(scene).ui.snapshot;
            assert_eq!((snap.radio, snap.unavailable.as_deref(), &snap.state), (radio, unavailable, &state), "{scene}");
            assert_eq!((snap.addresses[0].name.as_str(), snap.addresses[0].wireless, snap.addresses[0].ipv4.as_str()), ("eth0", false, "198.51.100.7"));
            assert!(snap.online == Some(true) && !snap.can_power && !snap.is_unmanaged());
        }
        let both = Desk::new("both").ui.snapshot;
        assert_eq!((both.addresses.len(), both.addresses[1].kind(), both.addresses[1].ipv4.as_str()), (2, "Wi-Fi", "192.0.2.7"));
        assert_eq!((both.connected_name(), both.agent), (Some("Workshop"), true));
        let off = Desk::new("ready").ui.snapshot;
        assert_eq!((off.addresses.len(), off.online), (0, Some(false)));
        // A firmware file that is there and is wrong has another reason than a missing one.
        let text = br#"{"state":"missing_firmware","fw_path":"/f","error":"the chip refuses this firmware"}"#;
        assert_eq!(Reading::parse(text).unwrap().snapshot.unavailable.unwrap(), "/f: the chip refuses this firmware");
        assert!(Mock::scene("asleep").is_none());
    }

    #[test]
    fn a_system_from_before_the_wired_address_still_reads() {
        let text = br#"{"state":"connecting","ssid":"A","ipv4":"","active_uplink":"ethernet","error":"","saved_ssids":[],"networks":[],"later":[1.5,{}]}"#;
        let snap = Reading::parse(text).unwrap().snapshot;
        assert!(snap.addresses.is_empty() && snap.online == Some(true) && snap.state == StationState::Connecting && snap.connected.is_none());
        for bad in ["", "{}", "[]", r#"{"state":"asleep"}"#] { assert!(Reading::parse(bad.as_bytes()).is_none(), "{bad}"); }
    }

    #[test]
    fn a_name_is_one_row_and_a_saved_network_out_of_range_stays() {
        let desk = Desk::new("both");
        let rows: Vec<_> = desk.ui.snapshot.networks.iter().map(|n| (n.name.as_str(), n.security, n.signal_dbm, n.known.is_some())).collect();
        assert_eq!(rows, [
            ("Workshop", Security::Psk, Some(-51), true), ("Bench 2", Security::Psk, Some(-58), false), ("Lab guest", Security::Open, Some(-63), false),
            ("Upstairs", Security::Psk, Some(-66), true), ("Printer hall with a very long na", Security::Psk, Some(-71), false),
            ("Office", Security::Unsupported, Some(-74), false),
            // An open network with a protected one's name does not take its row, however strong.
            ("Garden", Security::Psk, Some(-86), false),
            ("Field van", Security::OutOfRange, None, true),
        ]);
        assert!(desk.row("Workshop").connected && desk.row("Workshop").path == "Workshop");
        let text = br#"{"state":"connected","ssid":"Quiet","rssi_dbm":-70,"networks":[]}"#;
        let snap = Reading::parse(text).unwrap().snapshot;
        assert_eq!((snap.connected_name(), snap.networks[0].signal_dbm), (Some("Quiet"), Some(-70)));
    }

    #[test]
    fn a_new_network_asks_for_its_password_and_a_wrong_one_asks_again() {
        let mut desk = Desk::new("ethernet");
        desk.tap("Bench 2");
        assert!(desk.ui.entering() && desk.asked().is_empty());
        desk.password(WRONG);
        assert!(!desk.ui.entering() && desk.ui.snapshot.state == StationState::Connecting);
        desk.settle();
        assert_eq!(desk.ui.entry.as_ref().unwrap().hint.as_deref(), Some("Wrong passphrase"));
        assert_eq!(desk.asked(), ["connect Bench 2 14 true"]);
        // The same mistake twice gives the same error text, which is news again.
        desk.password(WRONG);
        desk.settle();
        assert!(desk.ui.entering());
        desk.password(b"correct horse");
        desk.settle();
        assert_eq!((desk.notice(), desk.ui.snapshot.connected_name()), ("Connected to Bench 2", Some("Bench 2")));
        assert!(desk.row("Bench 2").known.is_some() && desk.ui.snapshot.addresses.len() == 2);
        // Without the dropdown's own prompt the worker asks for one.
        desk.send(WorkerCommand::Connect { path: "Printer hall with a very long na".into(), secret: None });
        assert!(desk.ui.entering());
    }

    #[test]
    fn a_passphrase_is_never_shown_and_leaves_with_its_command() {
        let mut secret = Secret::new();
        for c in "correct horse".chars() { secret.push(c); }
        let command = WorkerCommand::Connect { path: "Bench 2".into(), secret: Some(secret) };
        assert!(!format!("{command:?}").contains("horse"));
        let mut desk = Desk::new("ready");
        desk.worker.handle(command, desk.now);
        let events: Vec<_> = desk.rx.try_iter().collect();
        assert!(matches!(&events[..], [WifiEvent::Connecting { path }] if path == "Bench 2"));
        assert!(!format!("{events:?}").contains("horse"));
        // `Secret::clear` is what its drop runs.
        let mut secret = Secret::new();
        for c in "correct horse".chars() { secret.push(c); }
        let (start, len) = (secret.as_bytes().as_ptr(), secret.as_bytes().len());
        secret.clear();
        // SAFETY: the text's buffer is still the secret's, which `clear` filled with zeros.
        assert_eq!(unsafe { std::slice::from_raw_parts(start, len) }, vec![0; len]);
    }

    #[test]
    fn open_and_saved_networks_connect_at_once() {
        let mut desk = Desk::new("ready");
        for ssid in ["Lab guest", "Upstairs"] {
            desk.tap(ssid);
            assert_eq!(desk.asked(), [format!("connect {ssid} 0 true")]);
            desk.settle();
            assert_eq!(desk.ui.snapshot.connected_name(), Some(ssid));
        }
        desk.send(WorkerCommand::Disconnect);
        assert!(desk.ui.snapshot.connected.is_none() && desk.ui.snapshot.state == StationState::Disconnected);
        for known in ["Upstairs", "Field van"] { desk.send(WorkerCommand::Forget { known: known.into() }); }
        assert!(desk.row("Upstairs").known.is_none() && !desk.ui.snapshot.networks.iter().any(|n| n.name == "Field van"));
        assert_eq!(desk.asked(), ["disconnect", "forget Upstairs", "forget Field van"]);
        // Neither can be joined, and each says why.
        desk.tap("Office");
        assert!(desk.notice().contains("not supported"));
        desk.tap("Workshop");
        desk.settle();
        desk.mock.radio().saved.push("Attic".into());
        desk.look();
        desk.tap("Attic");
        assert_eq!(desk.notice(), "Attic is saved, but not in range");
        assert_eq!(desk.asked(), ["connect Workshop 0 true"]);
    }

    #[test]
    fn cancel_stops_only_a_connection_that_still_runs() {
        let mut desk = Desk::new("ready");
        desk.tap("Upstairs");
        desk.send(WorkerCommand::CancelConnect);
        assert_eq!(desk.asked(), ["connect Upstairs 0 true", "disconnect"]);
        desk.tap("Upstairs");
        desk.settle();
        desk.send(WorkerCommand::CancelConnect);
        assert_eq!(desk.asked(), ["connect Upstairs 0 true"]);
        assert_eq!(desk.ui.snapshot.connected_name(), Some("Upstairs"));
    }

    #[test]
    fn an_adapter_pulled_out_and_a_refusal_end_the_attempt() {
        let mut desk = Desk::new("ready");
        desk.tap("Upstairs");
        desk.mock.radio().state = "no_adapter";
        desk.look();
        assert_eq!(desk.notice(), refusal(ENODEV));
        let mut desk = Desk::new("ready");
        // Accepted, and never begun: the wait has an end.
        desk.tap("Upstairs");
        { let mut radio = desk.mock.radio(); radio.state = "ready"; radio.ssid.clear(); }
        desk.worker.attempt.as_mut().unwrap().started = false;
        desk.look();
        assert!(desk.worker.attempt.is_some());
        desk.now += START_GRACE;
        desk.look();
        assert_eq!(desk.notice(), "Could not join the network");
        desk.mock.radio().code = EAGAIN;
        desk.worker.handle(WorkerCommand::Connect { path: "Upstairs".into(), secret: None }, desk.now);
        desk.look();
        assert_eq!(desk.notice(), refusal(EAGAIN));
    }

    #[test]
    fn a_scan_shows_and_without_a_radio_says_nothing() {
        let mut desk = Desk::new("both");
        desk.ui.scan_requested_at = Some(0.0);
        desk.send(WorkerCommand::Scan);
        assert!(desk.ui.snapshot.scanning && desk.ui.scan_requested_at.is_none());
        desk.settle();
        assert!(!desk.ui.scanning());
        for scene in ["no_adapter", "missing_firmware", "error"] {
            let mut desk = Desk::new(scene);
            desk.ui.scan_requested_at = Some(0.0);
            desk.send(WorkerCommand::Scan);
            assert!(!desk.ui.scanning() && desk.notice().is_empty() && desk.asked().is_empty(), "{scene}");
        }
        desk.send(WorkerCommand::SetPowered(false));
        assert_eq!(desk.notice(), "This adapter has no switch");
        assert!(desk.ui.snapshot.connected.is_some() && !desk.ui.hotspot_shown());
    }

    #[test]
    fn it_reads_seldom_at_rest_and_wakes_the_desktop_only_for_news() {
        let mut desk = Desk::new("both");
        assert_eq!(desk.worker.pause(desk.now), REST_POLL);
        desk.worker.look(desk.now);
        assert!(desk.rx.try_recv().is_err());
        desk.worker.handle(WorkerCommand::RefreshAddresses, desk.now);
        assert_eq!(desk.worker.pause(desk.now), BUSY_POLL);
        assert_eq!(desk.worker.pause(desk.now + ATTENTION), REST_POLL);
        desk.send(WorkerCommand::Scan);
        assert_eq!(desk.worker.pause(desk.now + ATTENTION), BUSY_POLL);
        desk.settle();
        // A dropdown that just opened gets the state though nothing changed.
        desk.worker.handle(WorkerCommand::Refresh, desk.now);
        desk.worker.look(desk.now);
        assert!(matches!(desk.rx.try_recv(), Ok(WifiEvent::Snapshot(_))));
    }

    #[test]
    fn a_system_that_does_not_answer_says_so_and_recovers() {
        let mut desk = Desk::new("both");
        desk.mock.radio().code = EPERM;
        desk.look();
        assert_eq!(desk.ui.snapshot.unavailable.as_deref(), Some(refusal(EPERM)));
        desk.mock.radio().code = 0;
        // More names than the first room holds.
        desk.mock.radio().saved.extend((0..2000).map(|i| format!("A long network name {i}")));
        desk.look();
        assert!(desk.ui.snapshot.unavailable.is_none() && desk.ui.snapshot.networks.len() > 2000);
        // Off MakepadOS nothing answers, and the desktop keeps its own Wi-Fi service.
        assert!(std::env::var_os("MAKEPAD_WM_WIFI_MOCK").is_some() || calls().is_none());
    }

    #[test]
    fn open_beats_unsupported_and_errors_and_early_cancel_stay_isolated() {
        let json = br#"{"state":"ready","networks":[
            {"ssid":"Shared","rssi_dbm":-42,"security":"Unsupported","saved":false,"connected":false},
            {"ssid":"Shared","rssi_dbm":-68,"security":"Open","saved":false,"connected":false}
        ]}"#;
        let reading = Reading::parse(json).unwrap();
        assert_eq!(reading.snapshot.networks.len(), 1);
        assert_eq!(reading.snapshot.networks[0].security, Security::Open);

        // A stale passphrase error on another network does not reopen the prompt for a new attempt.
        let mut desk = Desk::new("ready");
        {
            let mut r = desk.mock.radio();
            r.error = "Bench 2: wrong passphrase".into();
        }
        desk.look();
        desk.tap("Upstairs");
        {
            let mut r = desk.mock.radio();
            r.state = "ready";
            r.ssid.clear();
        }
        desk.worker.attempt.as_mut().unwrap().started = false;
        desk.now += START_GRACE;
        desk.look();
        assert_eq!(desk.notice(), "Could not join the network");
        assert!(!desk.ui.entering());

        // "without a passphrase" must not ask the user for another passphrase.
        let mut desk = Desk::new("ready");
        desk.tap("Upstairs");
        {
            let mut r = desk.mock.radio();
            r.state = "ready";
            r.ssid.clear();
            r.error = "Upstairs: the network is open, without a passphrase".into();
        }
        desk.look();
        assert!(!desk.ui.entering());
        assert!(desk.notice().contains("without a passphrase"));

        // Early cancel before the host enters `State::Connecting` still sends FIFO disconnect.
        let mut desk = Desk::new("ready");
        desk.tap("Upstairs");
        {
            let mut r = desk.mock.radio();
            r.state = "ready";
            r.ssid.clear();
        }
        desk.worker.attempt.as_mut().unwrap().started = false;
        desk.send(WorkerCommand::CancelConnect);
        assert_eq!(desk.asked(), ["connect Upstairs 0 true", "disconnect"]);
    }
}
