//! The engine behind the page's `WebTransport` sessions: one network thread per session owns its
//! UDP socket, `QuicEndpoint`, `H3Connection` and WebTransport session.
//!
//! Script talks to a session through a command channel (`Cmd`, never blocking: an unbounded
//! `mpsc` send). The thread answers with `Note`s in the session's inbox and rings a doorbell, one
//! `MessagePort` message whenever the inbox turns non-empty, so the page's event loop wakes and
//! the bindings drain every note at once (`webtransport_js.rs`). The UI thread never waits on the
//! thread, except to join it at teardown, which is bounded by one poll interval.
//!
//! Cost per live session: one thread polling its socket every 1 ms while traffic flows, backing
//! off to 10 ms when idle; nothing runs per frame on the UI thread. Stream bytes are copied once
//! into a note and once into the script's `Uint8Array`.
#![forbid(unsafe_code)]

use crate::messaging_js::{PortEnvelope, PortHub};
use crate::structured_wire::{PortId, WirePayload, WireValue};
use crate::WakeFn;
use makepad_web_net::h3::{webtransport, H3Connection, H3Event};
use makepad_web_net::quic::{QuicEndpoint, TlsClientConfig, TransportParams};
use makepad_web_net::{reachable_addrs, AddressSpace, NetLimits};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The QUIC handshake and Extended CONNECT budget before `ready` rejects.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a closed session waits for its CONNECT stream to finish before closing QUIC.
const LINGER: Duration = Duration::from_secs(1);
/// The largest datagram payload that fits a minimum-size (1200 byte) QUIC packet with the
/// longest connection ID, a quarter stream ID and frame overhead.
pub(crate) const MAX_DATAGRAM: usize = 1100;
/// HTTP/3 `H3_NO_ERROR`, for the CONNECTION_CLOSE after the session ends.
const H3_NO_ERROR: u64 = 0x100;
/// The first HTTP/3 error code of the WebTransport application error range.
const WT_ERROR_FIRST: u64 = 0x52e4_a40f_a8db;

/// A WebTransport application error code as an HTTP/3 stream error code.
pub(crate) fn to_h3_code(n: u32) -> u64 {
    WT_ERROR_FIRST + u64::from(n) + u64::from(n) / 0x1e
}

/// An HTTP/3 stream error code as a WebTransport application error code, when in range.
pub(crate) fn from_h3_code(code: u64) -> Option<u32> {
    let shifted = code.checked_sub(WT_ERROR_FIRST)?;
    if shifted % 0x1f == 0x1e {
        return None;
    }
    u32::try_from(shifted - shifted / 0x1f).ok()
}

/// Where and how a session connects.
#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub host: String,
    pub port: u16,
    pub authority: String,
    pub path: String,
    pub origin: String,
    /// Where the document that connects came from.
    pub initiator: AddressSpace,
    /// `serverCertificateHashes`: SHA-256 pins of the leaf; empty means Web PKI verification.
    pub hashes: Vec<[u8; 32]>,
}

pub(crate) enum Cmd {
    Open { token: u64, uni: bool },
    Send { stream: u64, bytes: Vec<u8>, fin: bool },
    Reset { stream: u64, code: u32 },
    Stop { stream: u64, code: u32 },
    Datagram(Vec<u8>),
    Close { code: u32, reason: String },
    Shutdown,
}

#[derive(Debug)]
pub(crate) enum Note {
    Ready,
    Failed(String),
    Opened { token: u64, stream: u64 },
    OpenFailed { token: u64, message: String },
    Incoming { stream: u64, uni: bool },
    Data { stream: u64, bytes: Vec<u8>, fin: bool },
    Reset { stream: u64, code: u32 },
    Stopped { stream: u64, code: u32 },
    Datagram(Vec<u8>),
    Closed { code: u32, reason: String, clean: bool },
}

/// Notes waiting for the page, and the doorbell that wakes it.
struct Inbox {
    notes: Mutex<VecDeque<Note>>,
    rung: AtomicBool,
    /// The thread is in a blocking DNS lookup and cannot hear `Shutdown` until it returns.
    resolving: AtomicBool,
    hub: Arc<PortHub>,
    port: PortId,
}

impl Inbox {
    fn push(&self, note: Note) {
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).push_back(note);
        if !self.rung.swap(true, Ordering::AcqRel) {
            let payload = WirePayload { root: WireValue::Int(0), nodes: Vec::new(), ports: Vec::new(), stream_ports: 0 };
            self.hub.post(self.port, PortEnvelope::new(payload, String::new()));
        }
    }

    fn drain(&self) -> Vec<Note> {
        self.rung.store(false, Ordering::Release);
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect()
    }
}

struct Session {
    cmd: Sender<Cmd>,
    inbox: Arc<Inbox>,
    thread: Option<JoinHandle<()>>,
}

impl Session {
    fn stop(&mut self) {
        let _ = self.cmd.send(Cmd::Shutdown);
        if let Some(t) = self.thread.take() {
            // A thread stuck resolving a name is left to finish on its own: it reads `Shutdown`
            // first thing after the lookup and exits. Any other thread exits within one poll.
            if !self.inbox.resolving.load(Ordering::Acquire) || t.is_finished() {
                let _ = t.join();
            }
        }
        self.inbox.hub.close(self.inbox.port);
    }
}

/// The document's live sessions, by the id the bindings hold.
#[derive(Default)]
pub(crate) struct WebTransportHost {
    sessions: HashMap<u64, Session>,
    /// Sessions script has finished with whose threads may still be closing the connection.
    retiring: Vec<Session>,
    next_id: u64,
}

impl WebTransportHost {
    /// Starts a session's thread, or (with `fail`) a session that fails at once. Returns its id
    /// and the page end of its doorbell port.
    pub(crate) fn open(&mut self, hub: Arc<PortHub>, wake: Option<WakeFn>, target: Target, fail: Option<String>) -> (u64, PortId) {
        self.reap();
        self.next_id += 1;
        let id = self.next_id;
        let (page, worker) = hub.create_entangled_pair(wake, None);
        let inbox = Arc::new(Inbox {
            notes: Mutex::default(),
            rung: AtomicBool::new(false),
            resolving: AtomicBool::new(false),
            hub,
            port: worker,
        });
        let (tx, rx) = channel();
        let thread = match fail {
            Some(message) => {
                inbox.push(Note::Failed(message));
                inbox.hub.close(inbox.port);
                None
            }
            None => {
                let own = inbox.clone();
                std::thread::Builder::new()
                    .name("webtransport".into())
                    .spawn(move || {
                        run(target, rx, &own);
                        own.hub.close(own.port);
                    })
                    .map_err(|e| e.to_string())
                    .map_or_else(|e| { inbox.push(Note::Failed(e)); None }, Some)
            }
        };
        self.sessions.insert(id, Session { cmd: tx, inbox, thread });
        (id, page)
    }

    pub(crate) fn drain(&mut self, id: u64) -> Vec<Note> {
        self.sessions.get(&id).map(|s| s.inbox.drain()).unwrap_or_default()
    }

    /// Queues a command; false when the session is gone.
    pub(crate) fn send(&mut self, id: u64, cmd: Cmd) -> bool {
        self.sessions.get(&id).is_some_and(|s| s.cmd.send(cmd).is_ok())
    }

    /// The bindings saw the session end. Its thread finishes closing the connection on its own
    /// (at most `LINGER`); it is joined once finished, never waited for here.
    pub(crate) fn release(&mut self, id: u64) {
        if let Some(s) = self.sessions.remove(&id) {
            self.retiring.push(s);
        }
        self.reap();
    }

    fn reap(&mut self) {
        for mut s in std::mem::take(&mut self.retiring) {
            if s.thread.as_ref().is_none_or(JoinHandle::is_finished) {
                s.stop();
            } else {
                self.retiring.push(s);
            }
        }
    }

    /// Whether script still has a session.
    pub(crate) fn has_open(&self) -> bool { !self.sessions.is_empty() }

    /// Navigation or host drop: close every session and join its thread, each bounded by one
    /// poll interval. Idempotent.
    pub(crate) fn shutdown(&mut self) {
        let all: Vec<Session> = self.sessions.drain().map(|(_, s)| s).chain(self.retiring.drain(..)).collect();
        for s in &all {
            let _ = s.cmd.send(Cmd::Shutdown);
        }
        for mut s in all {
            s.stop();
        }
    }
}

impl Drop for WebTransportHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A connected session on the thread.
struct Live {
    ep: QuicEndpoint,
    h3: H3Connection,
    session: u64,
    streams: BTreeSet<u64>,
    closed: bool,
    /// The server finished the CONNECT stream.
    peer_done: bool,
}

enum Step {
    Continue,
    Exit,
}

fn run(target: Target, rx: Receiver<Cmd>, inbox: &Inbox) {
    let mut deferred = VecDeque::new();
    inbox.resolving.store(true, Ordering::Release);
    let addr = resolve(&target);
    inbox.resolving.store(false, Ordering::Release);
    let addr = match addr {
        Ok(addr) => addr,
        Err(message) => return inbox.push(Note::Failed(message)),
    };
    let mut live = match connect(&target, addr, &rx, &mut deferred) {
        Ok(Some(live)) => live,
        Ok(None) => return,
        Err(message) => return inbox.push(Note::Failed(message)),
    };
    inbox.push(Note::Ready);
    for cmd in deferred {
        if let Step::Exit = live.command(cmd, inbox) {
            return;
        }
    }
    let mut wait = 1;
    let mut linger: Option<Instant> = None;
    loop {
        let busy = match live.pump(inbox) {
            Ok(busy) => busy,
            Err(e) => {
                if !live.closed {
                    inbox.push(Note::Closed { code: 0, reason: e.to_string(), clean: false });
                }
                return;
            }
        };
        if live.closed {
            let since = *linger.get_or_insert_with(Instant::now);
            let done = live.linger_done() || since.elapsed() >= LINGER;
            if done {
                return live.close_quic();
            }
        }
        wait = if busy { 1 } else { (wait * 2).min(10) };
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(cmd) => {
                wait = 1;
                if let Step::Exit = live.command(cmd, inbox) {
                    return;
                }
                while let Ok(cmd) = rx.try_recv() {
                    if let Step::Exit = live.command(cmd, inbox) {
                        return;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return live.shutdown(),
        }
    }
}

fn resolve(target: &Target) -> Result<SocketAddr, String> {
    let host = target.host.trim_start_matches('[').trim_end_matches(']');
    reachable_addrs(host, target.port, target.initiator)
        .map_err(|e| format!("cannot connect to {host}: {e}"))?
        .first()
        .copied()
        .ok_or_else(|| format!("no address for {host}"))
}

/// Handshake and Extended CONNECT. `Ok(None)`: script closed or the page went away first.
fn connect(target: &Target, addr: SocketAddr, rx: &Receiver<Cmd>, deferred: &mut VecDeque<Cmd>) -> Result<Option<Live>, String> {
    let name = target.host.trim_start_matches('[').trim_end_matches(']').to_owned();
    let configs: Vec<TlsClientConfig> = if target.hashes.is_empty() {
        vec![TlsClientConfig::webpki(name)]
    } else {
        target.hashes.iter().map(|h| TlsClientConfig::pinned(Some(name.clone()), *h)).collect()
    };
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut last = String::from("no certificate hash");
    // Each pinned hash is tried in turn; the handshake fails fast at a certificate that is not it.
    for cfg in configs {
        match attempt(target, addr, cfg, deadline, rx, deferred) {
            Ok(found) => return Ok(found),
            Err(e) => last = e,
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Err(last)
}

/// Waits one poll interval for a command; `Err` when script closed or the page went away.
fn wait_command(rx: &Receiver<Cmd>, deferred: &mut VecDeque<Cmd>) -> Result<(), ()> {
    match rx.recv_timeout(Duration::from_millis(1)) {
        Ok(Cmd::Shutdown | Cmd::Close { .. }) | Err(RecvTimeoutError::Disconnected) => Err(()),
        Ok(cmd) => {
            deferred.push_back(cmd);
            Ok(())
        }
        Err(RecvTimeoutError::Timeout) => Ok(()),
    }
}

fn attempt(
    target: &Target,
    addr: SocketAddr,
    cfg: TlsClientConfig,
    deadline: Instant,
    rx: &Receiver<Cmd>,
    deferred: &mut VecDeque<Cmd>,
) -> Result<Option<Live>, String> {
    let bind = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = UdpSocket::bind(bind).map_err(|e| e.to_string())?;
    let budget = deadline.saturating_duration_since(Instant::now());
    let mut ep = QuicEndpoint::client(socket, addr, cfg, TransportParams::default(), budget).map_err(|e| e.to_string())?;
    let mut h3 = H3Connection::new(NetLimits::default());
    let mut started = false;
    let mut session = None;
    loop {
        ep.poll().map_err(|e| format!("QUIC connection failed: {e}"))?;
        let c = ep.connection().ok_or("QUIC connection lost")?;
        if c.closed() {
            return Err("QUIC connection closed during the handshake".into());
        }
        if c.connected() {
            if !started {
                h3.start(c).map_err(|e| e.to_string())?;
                started = true;
            }
            h3.poll(c).map_err(|e| format!("HTTP/3 error: {e}"))?;
            if session.is_none() && h3.peer_settings.is_some() {
                let headers = webtransport::connect_headers(&target.authority, &target.path, &target.origin);
                session = Some(h3.request(c, &headers, false).map_err(|e| format!("server does not support WebTransport: {e}"))?);
            }
            while let Some(event) = h3.next_event() {
                match event {
                    H3Event::SessionReady(s) if Some(s.id()) == session => {
                        return Ok(Some(Live { ep, h3, session: s.id(), streams: BTreeSet::new(), closed: false, peer_done: false }));
                    }
                    H3Event::Headers { id, fields } if Some(id) == session => {
                        let status = fields.iter().find(|(n, _)| n == ":status").map_or("", |(_, v)| v.as_str());
                        if !status.starts_with('1') && !status.starts_with('2') {
                            return Err(format!("WebTransport session refused with status {status}"));
                        }
                    }
                    H3Event::SessionClosed { id, .. } | H3Event::Reset(id, _) if Some(id) == session => {
                        return Err("WebTransport session refused".into());
                    }
                    H3Event::Closed(_) => return Err("QUIC connection closed".into()),
                    _ => {}
                }
            }
        }
        if Instant::now() >= deadline {
            return Err("WebTransport connection timed out".into());
        }
        if wait_command(rx, deferred).is_err() {
            if let Some(c) = ep.connection().filter(|c| c.connected()) {
                let _ = c.close(H3_NO_ERROR, b"");
                let _ = ep.poll();
            }
            return Ok(None);
        }
    }
}

impl Live {
    /// Moves packets and turns HTTP/3 events into notes. True when anything arrived.
    fn pump(&mut self, inbox: &Inbox) -> std::io::Result<bool> {
        self.ep.poll()?;
        let c = self.ep.connection().ok_or(std::io::ErrorKind::NotConnected)?;
        if !c.closed() {
            self.h3.poll(c)?;
        }
        let mut busy = false;
        while let Some(event) = self.h3.next_event() {
            busy = true;
            self.event(event, inbox);
        }
        let c = self.ep.connection().ok_or(std::io::ErrorKind::NotConnected)?;
        if c.closed() && !self.closed {
            self.closed = true;
            inbox.push(Note::Closed { code: 0, reason: "QUIC connection closed".into(), clean: false });
        }
        Ok(busy)
    }

    fn event(&mut self, event: H3Event, inbox: &Inbox) {
        match event {
            H3Event::WebTransportStream { session, id, bytes, fin } if session == self.session => {
                if self.streams.insert(id) {
                    inbox.push(Note::Incoming { stream: id, uni: id & 2 != 0 });
                }
                if !bytes.is_empty() || fin {
                    inbox.push(Note::Data { stream: id, bytes, fin });
                }
            }
            H3Event::Datagram { session, bytes } if session == self.session => inbox.push(Note::Datagram(bytes)),
            H3Event::Reset(id, code) if self.streams.contains(&id) => {
                inbox.push(Note::Reset { stream: id, code: from_h3_code(code).unwrap_or(0) });
            }
            H3Event::Stopped(id, code) if self.streams.contains(&id) => {
                inbox.push(Note::Stopped { stream: id, code: from_h3_code(code).unwrap_or(0) });
            }
            H3Event::SessionClosed { id, code, reason } if id == self.session && !self.closed => {
                self.closed = true;
                inbox.push(Note::Closed { code, reason, clean: true });
            }
            H3Event::Reset(id, _) if id == self.session && !self.closed => {
                self.closed = true;
                inbox.push(Note::Closed { code: 0, reason: "session stream reset".into(), clean: false });
            }
            H3Event::Finished(id) if id == self.session => self.peer_done = true,
            H3Event::Closed(_) if !self.closed => {
                self.closed = true;
                inbox.push(Note::Closed { code: 0, reason: "QUIC connection closed".into(), clean: false });
            }
            _ => {}
        }
    }

    fn linger_done(&mut self) -> bool {
        self.peer_done || self.ep.connection().is_none_or(|c| c.closed())
    }

    fn command(&mut self, cmd: Cmd, inbox: &Inbox) -> Step {
        let session = self.session;
        let Some(c) = self.ep.connection() else { return Step::Exit };
        match cmd {
            Cmd::Open { token, uni } => match self.h3.open_session_stream(c, session, uni) {
                Ok(stream) => {
                    self.streams.insert(stream);
                    inbox.push(Note::Opened { token, stream });
                }
                Err(e) => inbox.push(Note::OpenFailed { token, message: e.to_string() }),
            },
            Cmd::Send { stream, bytes, fin } => {
                if c.send_stream(stream, &bytes, fin).is_err() {
                    inbox.push(Note::Stopped { stream, code: 0 });
                }
            }
            Cmd::Reset { stream, code } => {
                let _ = c.reset_stream(stream, to_h3_code(code));
            }
            Cmd::Stop { stream, code } => {
                let _ = c.stop_sending(stream, to_h3_code(code));
            }
            // Datagrams are unreliable: one that does not fit is dropped, as the API specifies.
            Cmd::Datagram(bytes) => {
                let _ = self.h3.session_datagram(c, session, &bytes);
            }
            Cmd::Close { code, reason } => {
                if !self.closed && self.h3.close_session(c, session, code, &reason).is_err() {
                    self.closed = true;
                    inbox.push(Note::Closed { code, reason, clean: true });
                }
            }
            Cmd::Shutdown => {
                self.shutdown();
                return Step::Exit;
            }
        }
        Step::Continue
    }

    /// The page went away: end the session and the connection without waiting.
    fn shutdown(&mut self) {
        if !self.closed {
            self.closed = true;
            if let Some(c) = self.ep.connection() {
                let _ = self.h3.close_session(c, self.session, 0, "");
            }
        }
        self.close_quic();
    }

    fn close_quic(&mut self) {
        if let Some(c) = self.ep.connection().filter(|c| c.connected()) {
            let _ = c.close(H3_NO_ERROR, b"");
        }
        let _ = self.ep.poll();
    }
}

#[cfg(test)]
mod tests {
    use super::{from_h3_code, to_h3_code, WT_ERROR_FIRST};
    use crate::webtransport_js::utf8_prefix;

    #[test]
    fn webtransport_error_codes_and_close_reason_limits() {
        // The application range skips every 0x1f-th HTTP/3 code, which is reserved for greasing.
        assert_eq!(to_h3_code(0), WT_ERROR_FIRST);
        assert_eq!(to_h3_code(0x1d), WT_ERROR_FIRST + 0x1d);
        assert_eq!(to_h3_code(0x1e), WT_ERROR_FIRST + 0x1f, "0x1e skips the reserved code");
        assert_eq!(from_h3_code(WT_ERROR_FIRST + 0x1e), None, "a reserved code is no application code");
        for n in [0, 1, 0x1d, 0x1e, 0x1f, 0x3c, 1000, u32::MAX - 1, u32::MAX] {
            assert_eq!(from_h3_code(to_h3_code(n)), Some(n), "code {n} round-trips");
        }
        assert_eq!(from_h3_code(WT_ERROR_FIRST - 1), None, "codes below the range are not WebTransport's");
        assert_eq!(from_h3_code(0x10c), None);
        // A close reason is cut to 1024 UTF-8 bytes at a character boundary.
        let reason = "é".repeat(600);
        assert_eq!(utf8_prefix(&reason, 1024).len(), 1024);
        assert_eq!(utf8_prefix(&format!("a{reason}"), 1024).len(), 1023, "a two-byte character never splits");
        assert_eq!(utf8_prefix("done", 1024), "done");
    }
}
