//! A QUIC connection over a UDP socket of its own.
//!
//! Whoever drives the connection waits on one channel. A watcher thread puts a word there when the
//! socket has something to read, next to the requests of other threads, so an idle connection
//! costs two sleeping threads and nothing polls.
#![forbid(unsafe_code)]
use super::session::Event;
use crate::quic::{Connection, TlsClientConfig, TransportParams};
use crate::CancelToken;
use crate::tls_stream::IPV6;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// How long the watcher of a connection that is gone may go on waiting for its socket.
const WATCH: Duration = Duration::from_secs(10);
/// How many datagrams are read before the acknowledgments go out.
const BATCH: usize = 64;
/// Leave the other family a chance before a cold TCP fallback starts.
const STAGGER: Duration = Duration::from_millis(150);

enum Arm {
    Dial(usize, mpsc::Sender<Option<usize>>),
    Session,
}

pub(super) struct Path {
    pub conn: Connection,
    pub peer: SocketAddr,
    /// Connected to `peer`: no other address is heard.
    socket: UdpSocket,
    events: mpsc::Receiver<Event>,
    rearm: mpsc::Sender<Arm>,
    watching: bool,
    open: Arc<AtomicBool>,
    buf: Vec<u8>,
    start: Instant,
    /// The next recovery or pacing deadline, in milliseconds since `start`.
    deadline: Option<u64>,
    /// When one last arrived.
    pub heard: Instant,
    /// How often a timer ended a wait, rather than something that happened.
    pub wakes: u64,
}

impl Path {
    /// A connection to `peer`, which the caller has admitted, and where to send its events.
    fn open(peer: SocketAddr, tls: TlsClientConfig, params: TransportParams) -> io::Result<(Self, mpsc::Sender<Event>)> {
        let bound = UdpSocket::bind(if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" });
        IPV6.observe(&peer, &bound);
        let socket = bound?;
        // Absorb a burst while the HTTP/3 worker is returning stream credit.
        // On Darwin the UDP send setting limits a single datagram, for which
        // the default is ample. Linux accounts queued datagrams there.
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        {
            let send = if cfg!(target_vendor = "apple") { 0 } else { 1024 * 1024 };
            use makepad_core_util::udp::reserve_udp_buffers;
            let initial = crate::diag::diag_enabled().then(|| reserve_udp_buffers(&socket, 0, 0));
            let sizes = reserve_udp_buffers(&socket, 4 * 1024 * 1024, send);
            if let Some(initial) = initial {
                crate::diag::emit(format_args!("h3-socket initial={initial:?} queues={sizes:?}"));
            }
        }
        let connected = socket.connect(peer);
        IPV6.observe(&peer, &connected);
        connected?;
        socket.set_read_timeout(Some(STAGGER))?;
        let conn = Connection::client(tls, params)?;
        let (sender, events) = mpsc::channel();
        let (rearm, armed) = mpsc::channel();
        let open = Arc::new(AtomicBool::new(true));
        let (watched, notify, watch) = (socket.try_clone()?, sender.clone(), open.clone());
        std::thread::Builder::new().name("http3-readiness".into()).spawn(move || watch_socket(&watched, armed, notify, &watch))?;
        let start = Instant::now();
        let path = Self {
            conn, peer, socket, events, rearm, watching: false, open, buf: vec![0; 65535], start, deadline: None, heard: start, wakes: 0,
        };
        Ok((path, sender))
    }

    fn now(&self) -> u64 { self.start.elapsed().as_millis() as u64 }

    /// Race the candidates with one driver and one notification channel. The
    /// same watcher and socket continue into the winning multiplexed session.
    pub fn connect<K>(
        candidates: impl IntoIterator<Item = (SocketAddr, TlsClientConfig, TransportParams, K)>,
        until: Instant, cancel: Option<&CancelToken>,
    ) -> io::Result<(Self, mpsc::Sender<Event>, K)> {
        let (notify, ready) = mpsc::channel();
        let _hook = cancel.map(|token| {
            let notify = notify.clone();
            token.on_cancel(move || { let _ = notify.send(None); })
        });
        let mut candidates = candidates.into_iter().filter(|(addr, ..)| IPV6.allows(addr));
        let mut paths = Vec::new();
        let stagger = STAGGER.min(until.saturating_duration_since(Instant::now()) / 2);
        let mut next = Some(Instant::now());
        let mut last = io::Error::new(ErrorKind::NotFound, "no address for HTTP/3 alternative");
        let mut readable = None;
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) { return Err(ErrorKind::Interrupted.into()); }
            let now = Instant::now();
            if now >= until { return Err(io::Error::new(ErrorKind::TimedOut, "QUIC handshake timed out")); }
            let mut opened = None;
            if next.is_some_and(|at| at <= now) {
                if let Some((addr, tls, params, key)) = candidates.next() {
                    match Self::open(addr, tls, params) {
                        Ok((path, events)) => {
                            opened = Some(paths.len());
                            paths.push(Some((path, events, key)));
                            next = Some(now + stagger);
                        }
                        Err(e) if e.kind() == ErrorKind::InvalidData => return Err(e),
                        Err(e) => { last = e; continue; }
                    }
                } else {
                    next = None;
                }
            }
            let mut active = false;
            let mut wait = next.unwrap_or(until).min(until).saturating_duration_since(Instant::now());
            for (index, slot) in paths.iter_mut().enumerate() {
                let Some((path, ..)) = slot else { continue };
                let result = (|| -> io::Result<()> {
                    if readable == Some(index) { path.read()?; }
                    path.flush()?;
                    if path.conn.closed() { return Err(ErrorKind::ConnectionAborted.into()); }
                    if !path.conn.connected() && (readable == Some(index) || opened == Some(index)) {
                        path.rearm.send(Arm::Dial(index, notify.clone())).map_err(|_| ErrorKind::BrokenPipe)?;
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    if e.kind() == ErrorKind::InvalidData { return Err(e); }
                    last = e;
                    *slot = None;
                    continue;
                }
                if path.conn.connected() {
                    path.socket.set_read_timeout(Some(WATCH))?;
                    return Ok(slot.take().unwrap());
                }
                active = true;
                if let Some(timer) = path.timer() { wait = wait.min(timer); }
            }
            if !active {
                readable = None;
                if next.is_none() { return Err(last); }
                next = Some(Instant::now());
                continue;
            }
            readable = match ready.recv_timeout(wait) {
                Ok(Some(index)) => Some(index),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                _ => return Err(ErrorKind::Interrupted.into()),
            };
        }
    }

    /// Takes in what has arrived; true when that may not have been all.
    pub fn read(&mut self) -> io::Result<bool> {
        let now = self.now();
        self.socket.set_nonblocking(true)?;
        let mut result = Ok(true);
        for _ in 0..BATCH {
            result = match self.socket.recv(&mut self.buf) {
                Ok(n) => {
                    self.heard = Instant::now();
                    self.conn.receive(now, &self.buf[..n]).map(|()| true)
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
                Err(e) if e.kind() == ErrorKind::Interrupted || self.lost(&e) => Ok(true),
                Err(e) => Err(e),
            };
            if !matches!(result, Ok(true)) { break; }
        }
        self.socket.set_nonblocking(false)?;
        result
    }

    /// Sends all that may go now.
    pub fn flush(&mut self) -> io::Result<()> {
        let now = self.now();
        while let Some(packet) = self.conn.transmit(now)? {
            if let Err(e) = self.socket.send(&packet) {
                if !self.lost(&e) { return Err(e); }
            }
        }
        self.deadline = self.conn.next_deadline(now);
        Ok(())
    }

    /// A refusal once there was a connection is no more than a lost packet: anyone can forge one
    /// (RFC 9000 §21.5).
    fn lost(&self, e: &io::Error) -> bool {
        e.kind() == ErrorKind::ConnectionRefused && self.conn.connected()
    }

    fn timer(&self) -> Option<Duration> {
        self.deadline.map(|at| Duration::from_millis(at).saturating_sub(self.start.elapsed()))
    }

    /// Waits for the next event, until `until` or the connection's own timer.
    pub fn wait(&mut self, until: Option<Instant>) -> io::Result<Option<Event>> {
        if !std::mem::replace(&mut self.watching, true) {
            self.rearm.send(Arm::Session).map_err(|_| io::Error::from(ErrorKind::BrokenPipe))?;
        }
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        let event = match left.into_iter().chain(self.timer()).min() {
            Some(wait) => self.events.recv_timeout(wait),
            None => self.events.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match event {
            Ok(Event::Readable) => {
                self.watching = false;
                Ok(None)
            }
            Ok(event) => Ok(Some(event)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.wakes += 1;
                Ok(None)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ErrorKind::BrokenPipe.into()),
        }
    }

    /// An event that is there already.
    pub fn next(&mut self) -> Option<Event> {
        loop {
            match self.events.try_recv().ok()? {
                Event::Readable => self.watching = false,
                event => return Some(event),
            }
        }
    }
}

impl Drop for Path {
    fn drop(&mut self) { self.open.store(false, Ordering::Release); }
}

/// Peeking leaves the datagram to the worker. One notice at a time is outstanding.
fn watch_socket(socket: &UdpSocket, armed: mpsc::Receiver<Arm>, events: mpsc::Sender<Event>, open: &AtomicBool) {
    while let Ok(arm) = armed.recv() {
        while let Err(e) = socket.peek(&mut [0]) {
            // Any other error is for the worker to read.
            if !matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::TimedOut | ErrorKind::WouldBlock) { break; }
            if !open.load(Ordering::Acquire) { return; }
        }
        let sent = match arm {
            Arm::Session => events.send(Event::Readable).is_ok(),
            Arm::Dial(index, notify) => notify.send(Some(index)).is_ok(),
        };
        if !sent { return; }
    }
}
