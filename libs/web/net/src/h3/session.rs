//! One worker owns the UDP endpoint and all HTTP/3 streams for a pooled connection.
#![forbid(unsafe_code)]
use super::{client::H3_REQUEST_REJECTED, error::REQUEST_CANCELLED, H3Connection, H3Event};
use crate::quic::QuicEndpoint;
use makepad_os_net::tls13::TlsSessionKey;
use crate::timing::{header_bytes, micros};
use crate::{Headers, HttpProtocol, NetError, NetLimits, NetTiming, RawHttpRequest, RawHttpResponse};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind};
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc};
use std::time::{Duration, Instant};

const IDLE_FOR: Duration = Duration::from_secs(60);
const MIN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const POLL_DELAY: Duration = Duration::from_millis(1);

pub(super) struct ExchangeError {
    pub head_received: bool,
    pub unprocessed: bool,
    pub err: NetError,
}

impl ExchangeError {
    fn new(head_received: bool, err: impl Into<NetError>) -> Self {
        Self { head_received, unprocessed: false, err: err.into() }
    }

    fn unprocessed(err: impl Into<io::Error>) -> Self {
        Self { head_received: false, unprocessed: true, err: NetError::Io(err.into()) }
    }
}

type Reply = Result<(RawHttpResponse, NetTiming), ExchangeError>;

struct SessionReq {
    req: RawHttpRequest,
    max_body: usize,
    timeout: Duration,
    queued: Instant,
    timed: bool,
    reply: Option<mpsc::Sender<Reply>>,
    opened: bool,
}

impl SessionReq {
    fn finish(mut self, result: Reply) {
        if let Some(tx) = self.reply.take() { let _ = tx.send(result); }
    }
}

impl Drop for SessionReq {
    fn drop(&mut self) {
        // Covers senders racing receiver teardown, including a worker unwind after transmission.
        if let Some(tx) = self.reply.take() {
            let error = if self.opened {
                // A worker unwind can lose response events. Conservatively forbid replay.
                ExchangeError::new(true, io::Error::from(ErrorKind::ConnectionAborted))
            } else {
                ExchangeError::unprocessed(ErrorKind::NotConnected)
            };
            let _ = tx.send(Err(error));
        }
    }
}

#[derive(Clone)]
pub(super) struct H3Session {
    conn_id: u64,
    tls_cipher: u16,
    tx: mpsc::Sender<SessionReq>,
    accepting: Arc<AtomicBool>,
}

impl H3Session {
    pub fn start(ep: QuicEndpoint, h3: H3Connection, key: Option<TlsSessionKey>) -> io::Result<Self> {
        Self::start_with_idle_for(ep, h3, IDLE_FOR, key)
    }

    pub(super) fn start_with_idle_for(mut ep: QuicEndpoint, h3: H3Connection, idle_for: Duration, key: Option<TlsSessionKey>) -> io::Result<Self> {
        let c = ep.connection().ok_or(ErrorKind::NotConnected)?;
        let tls_cipher = c.negotiated_tls_suite().unwrap_or(0);
        let conn_id = crate::diag::next_conn_id();
        let effective_idle_ms = match (c.local_max_idle_timeout_ms(), c.peer_max_idle_timeout_ms()) {
            (0, 0) => 60_000,
            (n, 0) | (0, n) => n,
            (a, b) => a.min(b),
        };
        let keepalive = if effective_idle_ms >= 10_000 {
            Duration::from_millis(effective_idle_ms / 2).clamp(MIN_KEEPALIVE_INTERVAL, MAX_KEEPALIVE_INTERVAL)
        } else {
            Duration::from_millis((effective_idle_ms / 2).max(20))
        };
        let (tx, rx) = mpsc::channel();
        let accepting = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&accepting);
        std::thread::Builder::new().name("http3-session".into()).spawn(move || {
            Worker { ep, h3, rx, conn_id, tls_cipher, key, idle_for, keepalive, accepting: flag, pending: VecDeque::new(), in_flight: BTreeMap::new() }.run();
        })?;
        Ok(Self { tx, accepting, conn_id, tls_cipher })
    }

    pub fn accepting(&self) -> bool { self.accepting.load(Ordering::Acquire) }
    pub fn retire(&self) { self.accepting.store(false, Ordering::Release); }

    pub fn exchange(&self, req: &RawHttpRequest, limits: &NetLimits, timeout: Duration, timing: Option<&mut NetTiming>)
        -> Result<RawHttpResponse, ExchangeError>
    {
        if !self.accepting() { return Err(ExchangeError::unprocessed(ErrorKind::NotConnected)); }
        let (tx, rx) = mpsc::channel();
        let msg = SessionReq {
            req: req.clone(), max_body: limits.max_body_bytes, timeout, queued: Instant::now(),
            timed: timing.is_some(), reply: Some(tx), opened: false,
        };
        self.tx.send(msg).map_err(|_| ExchangeError::unprocessed(ErrorKind::NotConnected))?;
        let (response, measured) = rx.recv()
            .map_err(|_| ExchangeError::new(true, io::Error::from(ErrorKind::ConnectionAborted)))??;
        if let Some(timing) = timing {
            debug_assert_eq!((measured.conn_id, measured.tls_cipher), (self.conn_id, self.tls_cipher));
            *timing = measured;
        }
        Ok(response)
    }
}

struct Stream {
    req: SessionReq,
    sent: Instant,
    head: Option<(u16, Headers)>,
    head_at: Option<Instant>,
    body: Vec<u8>,
}

struct Worker {
    key: Option<TlsSessionKey>,
    conn_id: u64,
    tls_cipher: u16,
    idle_for: Duration,
    keepalive: Duration,
    ep: QuicEndpoint,
    h3: H3Connection,
    rx: mpsc::Receiver<SessionReq>,
    accepting: Arc<AtomicBool>,
    pending: VecDeque<SessionReq>,
    in_flight: BTreeMap<u64, Stream>,
}

fn unwrap_validation_error(e: io::Error) -> Result<NetError, io::Error> {
    if e.get_ref().and_then(|inner| inner.downcast_ref::<NetError>())
        .is_some_and(|err| !matches!(err, NetError::Io(_)))
    {
        Ok(*e.into_inner().unwrap().downcast::<NetError>().unwrap())
    } else {
        Err(e)
    }
}

impl Worker {
    fn event(&mut self, event: H3Event) -> io::Result<()> {
        match event {
            H3Event::Goaway(last) => {
                self.accepting.store(false, Ordering::Release);
                self.pending.clear();
                self.in_flight.retain(|id, stream| {
                    if *id >= last && stream.head.is_none() {
                        stream.req.opened = false; // RFC 9114: peer did not process this stream
                        return false;
                    }
                    true
                });
            }
            H3Event::Headers { id, fields } => {
                let Some(stream) = self.in_flight.get_mut(&id) else { return Ok(()) };
                if stream.head.is_some() { return Ok(()); }
                match fields.iter().find(|(k, _)| k == ":status").and_then(|(_, v)| v.parse::<u16>().ok()) {
                    Some(status @ 200..=599) => {
                        let headers = fields.into_iter().filter(|(k, _)| !k.starts_with(':')).collect();
                        stream.head = Some((status, headers));
                        stream.head_at = stream.req.timed.then(Instant::now);
                    }
                    Some(100..=199) => {}
                    _ => self.cancel(id, NetError::InvalidHttp("invalid HTTP/3 status")),
                }
            }
            H3Event::Data { id, bytes } => {
                if let Some(stream) = self.in_flight.get_mut(&id) {
                    if bytes.len() > stream.req.max_body.saturating_sub(stream.body.len()) {
                        self.cancel(id, NetError::ResponseTooLarge);
                    } else { stream.body.extend(bytes); }
                }
            }
            H3Event::Finished(id) => {
                if let Some(stream) = self.in_flight.remove(&id) {
                    let result = stream.head.map(|(status, headers)| {
                        let mut timing = NetTiming::default();
                        if let Some(head_at) = stream.head_at {
                            timing.conn_id = self.conn_id;
                            timing.tls_version = 0x0304;
                            timing.tls_cipher = self.tls_cipher;
                            timing.ttfb_us = micros(head_at.duration_since(stream.sent));
                            timing.download_us = micros(head_at.elapsed());
                            timing.protocol = HttpProtocol::Http3;
                            timing.transfer_bytes = header_bytes(&headers) + stream.body.len();
                        }
                        (RawHttpResponse { status, headers, body: stream.body }, timing)
                    }).ok_or_else(|| ExchangeError::new(false, NetError::InvalidHttp("HTTP/3 response without head")));
                    stream.req.finish(result);
                }
            }
            H3Event::MessageError { id, reason } => {
                if let Some(stream) = self.in_flight.remove(&id) {
                    stream.req.finish(Err(ExchangeError::new(stream.head.is_some(), NetError::InvalidHttp(reason))));
                }
            }
            H3Event::HeadersTooLarge(id) => {
                if let Some(stream) = self.in_flight.remove(&id) {
                    stream.req.finish(Err(ExchangeError::new(stream.head.is_some(), NetError::HeadersTooLarge)));
                }
            }
            H3Event::Reset(id, code) => {
                if let Some(stream) = self.in_flight.remove(&id) {
                    let seen = stream.head.is_some();
                    let reset = io::Error::new(ErrorKind::ConnectionReset, "HTTP/3 stream reset");
                    let error = if !seen && code == H3_REQUEST_REJECTED {
                        ExchangeError::unprocessed(reset)
                    } else { ExchangeError::new(seen, reset) };
                    stream.req.finish(Err(error));
                }
            }
            H3Event::Closed(_) => return Err(ErrorKind::ConnectionAborted.into()),
            _ => {}
        }
        Ok(())
    }

    fn cancel(&mut self, id: u64, err: NetError) {
        if let Some(stream) = self.in_flight.remove(&id) {
            if let Some(c) = self.ep.connection() { self.h3.cancel_stream(c, id, REQUEST_CANCELLED); }
            stream.req.finish(Err(ExchangeError::new(stream.head.is_some(), err)));
        }
    }

    fn poll(&mut self) -> io::Result<()> {
        let udp = self.ep.poll();
        let c = self.ep.connection().ok_or(ErrorKind::NotConnected)?;
        Self::store_tickets(c, &self.key);
        let h3 = self.h3.poll(c);
        while let Some(event) = self.h3.next_event() { self.event(event)?; }
        udp?;
        h3?;
        if self.ep.connection().is_none_or(|c| c.closed()) { return Err(ErrorKind::ConnectionAborted.into()); }
        Ok(())
    }

    fn store_tickets(c: &mut crate::quic::Connection, key: &Option<TlsSessionKey>) {
        let tickets = c.take_session_tickets();
        if let Some(key) = key {
            for ticket in tickets { super::transport::h3_session_cache().put(key.clone(), ticket); }
        }
    }

    fn open_pending(&mut self) -> io::Result<()> {
        let c = self.ep.connection().ok_or(ErrorKind::NotConnected)?;
        let mut opened = false;
        while let Some(mut req) = self.pending.pop_front() {
            if !self.accepting.load(Ordering::Acquire) { break; }
            if req.queued.elapsed() >= req.timeout {
                req.finish(Err(ExchangeError::unprocessed(ErrorKind::TimedOut)));
                continue;
            }
            match self.h3.send_request(c, &req.req) {
                Ok(id) => {
                    req.opened = true;
                    // Request bytes are owned by QUIC now.
                    req.req.body = Vec::new();
                    self.in_flight.insert(id, Stream { req, sent: Instant::now(), head: None, head_at: None, body: Vec::new() });
                    opened = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => { self.pending.push_front(req); break; }
                Err(e) => {
                    let error = match unwrap_validation_error(e) {
                        Ok(net_err) => ExchangeError::new(false, net_err),
                        Err(io_err) => ExchangeError::unprocessed(io_err),
                    };
                    req.finish(Err(error));
                }
            }
        }
        if opened { self.poll()?; }
        Ok(())
    }

    fn run(mut self) {
        let mut active = Instant::now();
        let mut last_keepalive = active;
        let result = loop {
            self.pending.extend(self.rx.try_iter());
            if let Err(e) = self.poll() { break Err(e); }
            if !self.accepting.load(Ordering::Acquire) {
                self.pending.clear();
                if self.in_flight.is_empty() { break Ok(()); }
            }
            if !self.pending.is_empty() || !self.in_flight.is_empty() {
                active = Instant::now();
                last_keepalive = active;
            }
            if let Err(e) = self.open_pending() { break Err(e); }
            let now = Instant::now();
            let expired: Vec<_> = self.in_flight.iter().filter(|(_, s)| now.duration_since(s.sent) >= s.req.timeout)
                .map(|(&id, _)| id).collect();
            for id in expired { self.cancel(id, io::Error::from(ErrorKind::TimedOut).into()); }
            if self.in_flight.is_empty() && self.pending.is_empty() {
                if active.elapsed() >= self.idle_for {
                    if crate::diag::diag_enabled() {
                        crate::diag::emit(format_args!("h3-idle-close conn=#{} idle_ms={}", self.conn_id, active.elapsed().as_millis()));
                    }
                    break Ok(());
                }
                if last_keepalive.elapsed() >= self.keepalive {
                    let ping = self.ep.connection().ok_or_else(|| io::Error::from(ErrorKind::NotConnected))
                        .and_then(|c| c.send_ping()).and_then(|()| self.poll());
                    if let Err(e) = ping { break Err(e); }
                    last_keepalive = Instant::now();
                }
            }
            match self.rx.recv_timeout(POLL_DELAY) {
                Ok(req) => self.pending.push_back(req),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.accepting.store(false, Ordering::Release);
                    break Err(io::Error::from(ErrorKind::ConnectionAborted));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        self.accepting.store(false, Ordering::Release);
        self.pending.clear();
        for req in self.rx.try_iter() { drop(req); }
        if let Err(e) = result {
            for (_, stream) in std::mem::take(&mut self.in_flight) {
                stream.req.finish(Err(ExchangeError::new(stream.head.is_some(), io::Error::new(e.kind(), e.to_string()))));
            }
        }
        if let Some(c) = self.ep.connection() { let _ = c.close(0x0100, &[]); }
        let _ = self.ep.poll();
        if let Some(c) = self.ep.connection() { Self::store_tickets(c, &self.key); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic::{TlsClientConfig, TlsServerConfig, TransportParams};
    use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
    use std::net::UdpSocket;

    #[test]
    fn h3_session_stays_alive_across_idle_via_ping_and_closes_after_idle_for() -> io::Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let client_tls = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
        let server_tls = TlsServerConfig { cert_der: cert, key_x963: key };
        let timeout = Duration::from_secs(3);
        let peer_idle = Duration::from_millis(200);
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        let addr = socket.local_addr()?;
        let incoming = socket.try_clone()?;
        let params = TransportParams { max_idle_timeout: 200, ..TransportParams::browser() };
        let mut server = QuicEndpoint::server(socket, server_tls, params, timeout)?;
        let server_thread = std::thread::spawn(move || -> io::Result<()> {
            let mut last_packet = Instant::now();
            let mut answered = 0;
            let mut h3 = H3Connection::default();
            let deadline = Instant::now() + timeout + timeout;
            while Instant::now() < deadline {
                if incoming.peek_from(&mut [0]).is_ok() { last_packet = Instant::now(); }
                if answered > 0 && last_packet.elapsed() >= peer_idle {
                    return Err(io::Error::new(ErrorKind::TimedOut, "peer idle timeout"));
                }
                server.poll()?;
                if let Some(c) = server.connection() {
                    if c.closed() && answered == 2 { return Ok(()); }
                    if c.connected() {
                        h3.start(c)?;
                        h3.poll(c)?;
                        while let Some(event) = h3.next_event() {
                            if let H3Event::Finished(id) = event {
                                h3.respond(c, id, 200, &vec![], true)?;
                                answered += 1;
                            }
                        }
                    }
                }
                std::thread::sleep(POLL_DELAY);
            }
            Err(ErrorKind::TimedOut.into())
        });
        let (result, lines) = crate::diag::capture_diag(|| -> io::Result<u64> {
            let mut ep = QuicEndpoint::client(UdpSocket::bind("127.0.0.1:0")?, addr, client_tls, TransportParams::browser(), timeout)?;
            while !crate::h3::connect_or_fallback(&mut ep).map_err(|e| e.cause)? {
                std::thread::sleep(POLL_DELAY);
            }
            let mut h3 = H3Connection::default();
            let c = ep.connection().unwrap();
            assert_eq!(c.peer_max_idle_timeout_ms(), 200);
            h3.start(c)?;
            let session = H3Session::start_with_idle_for(ep, h3, Duration::from_millis(500), None)?;
            let req = RawHttpRequest { method: "GET".into(), url: crate::Url::parse("https://localhost/").unwrap(), headers: vec![], body: vec![] };
            let fetch = || -> io::Result<NetTiming> {
                let mut timing = NetTiming::default();
                let res = session.exchange(&req, &NetLimits::default(), timeout, Some(&mut timing)).map_err(|e| io::Error::other(e.err))?;
                assert_eq!(res.status, 200);
                Ok(timing)
            };
            let first = fetch()?;
            std::thread::sleep(Duration::from_millis(300));
            let second = fetch()?;
            assert_ne!(first.conn_id, 0);
            assert_eq!(first.conn_id, second.conn_id);
            assert_eq!(second.tls_version, 0x0304);
            assert_ne!(second.tls_cipher, 0);
            let deadline = Instant::now() + timeout;
            while session.accepting() && Instant::now() < deadline { std::thread::sleep(POLL_DELAY); }
            assert!(!session.accepting());
            Ok(first.conn_id)
        });
        let closed = server_thread.join().unwrap();
        let id = result?;
        closed?;
        assert!(lines.iter().any(|l| l.contains(&format!("h3-idle-close conn=#{id} idle_ms="))), "{lines:?}");
        Ok(())
    }
}
