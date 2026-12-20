//! One worker owns the QUIC connection and all HTTP/3 streams for a pooled connection.
//!
//! It sleeps until a datagram, a request or a deadline is there. Every exchange hands its response
//! over in parts as they arrive. A caller that pulls the body returns flow-control credit with
//! what it takes, so the peer sends no further ahead than the stream's window.
#![forbid(unsafe_code)]
use super::{client::H3_REQUEST_REJECTED, error::REQUEST_CANCELLED, path::Path, H3Connection, H3Event};
use makepad_os_net::tls13::{TlsSessionCache, TlsSessionKey};
use crate::timing::{header_bytes, micros};
use crate::{CancelToken, Headers, HttpProtocol, NetError, NetLimits, NetTiming, RawHttpRequest};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind};
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering}, mpsc, Arc};
use std::time::{Duration, Instant};

const IDLE_FOR: Duration = Duration::from_secs(60);
const MIN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
/// A reader returns credit for this much at once, or whenever it has to wait.
const CREDIT_BATCH: u64 = 64 * 1024;

/// Where a connection's session tickets go.
pub(super) type TicketStore = (Arc<TlsSessionCache>, TlsSessionKey);

/// What a failed exchange has done at the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing: the request never reached its application.
    None,
    /// The request may have taken effect, and no answer came.
    Unknown,
    /// The answer had begun, or had the time it was given.
    Settled,
}

#[derive(Debug)]
pub(super) struct ExchangeError {
    pub effect: Effect,
    pub err: NetError,
}

impl ExchangeError {
    fn new(answered: bool, err: impl Into<NetError>) -> Self {
        Self { effect: if answered { Effect::Settled } else { Effect::Unknown }, err: err.into() }
    }

    fn unprocessed(err: impl Into<io::Error>) -> Self {
        Self { effect: Effect::None, err: NetError::Io(err.into()) }
    }

    fn late(what: &'static str) -> Self {
        Self::new(true, io::Error::new(ErrorKind::TimedOut, what))
    }
}

/// What wakes the worker, but for its deadlines.
pub(super) enum Event {
    /// The socket has something to read.
    Readable,
    Open(Exchange),
    /// The reader of stream `id` took this much of its body.
    Taken { id: u64, bytes: u64 },
    /// Nobody waits for the exchange any more; `id` is its stream, for whoever learned it.
    Left { tag: u64, id: Option<u64> },
    /// The last handle of the session is gone, or a caller gave up on the handshake.
    Gone,
}

/// A response on its way from the worker to its caller.
enum Part {
    /// A `103 Early Hints` head, for a caller that asked for them.
    EarlyHints(Headers),
    Head { id: u64, status: u16, headers: Headers, timing: NetTiming },
    Data(Vec<u8>),
    End { trailers: Headers, timing: NetTiming },
    Failed(ExchangeError),
}

pub(super) struct Exchange {
    tag: u64,
    req: RawHttpRequest,
    limits: NetLimits,
    /// The longest wait for the response head.
    patience: Duration,
    /// The caller pulls the body and returns its credit. Otherwise it collects all of it, which
    /// `limits.max_body_bytes` bounds.
    pulled: bool,
    /// The caller takes `103` heads.
    hints: bool,
    queued: Instant,
    cancel: Option<CancelToken>,
    opened: bool,
    parts: Option<mpsc::Sender<Part>>,
}

impl Exchange {
    /// Cancellation may arrive while the worker is in poll, before it
    /// sees Left. Don't start a cancelled request (including a POST).
    fn waiting(&mut self, now: Instant) -> bool {
        let error = if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            ExchangeError::new(true, NetError::Aborted)
        } else if now.duration_since(self.queued) >= self.patience {
            ExchangeError::late("no HTTP/3 stream available in time")
        } else {
            return true;
        };
        if let Some(parts) = self.parts.take() { let _ = parts.send(Part::Failed(error)); }
        false
    }

    /// A caller that has left hears nothing, and says so with [`Event::Left`].
    fn send(&self, part: Part) {
        if let Some(parts) = &self.parts { let _ = parts.send(part); }
    }

    fn finish(mut self, part: Part) {
        if let Some(parts) = self.parts.take() { let _ = parts.send(part); }
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        // Covers senders racing receiver teardown, including a worker unwind after transmission.
        if let Some(parts) = self.parts.take() {
            let _ = parts.send(Part::Failed(if self.opened {
                // A worker unwind can lose response events. Conservatively forbid replay.
                ExchangeError::new(true, io::Error::from(ErrorKind::ConnectionAborted))
            } else {
                ExchangeError::unprocessed(ErrorKind::NotConnected)
            }));
        }
    }
}

/// A handle to the worker, which ends the connection with the last of them.
#[derive(Clone)]
pub(super) struct H3Session(Arc<Link>);

struct Link {
    peer_ip: std::net::IpAddr,
    events: mpsc::Sender<Event>,
    accepting: Arc<AtomicBool>,
    tags: AtomicU64,
}
impl Drop for Link {
    fn drop(&mut self) { let _ = self.events.send(Event::Gone); }
}

/// The buffered receiver enforces the request's body limit. A pull reader
/// returns flow control credit as it consumes the (possibly larger) body.
#[derive(Clone, Copy)]
pub(super) enum Delivery<'a> {
    Buffered(Option<&'a CancelToken>),
    Pull(&'a CancelToken),
}

impl<'a> Delivery<'a> {
    pub fn cancel(self) -> Option<&'a CancelToken> {
        match self { Self::Buffered(token) => token, Self::Pull(token) => Some(token) }
    }
}

/// The head of a response, and its body still to come.
pub(super) struct Answer {
    pub status: u16,
    pub headers: Headers,
    pub body: Body,
    pub timing: NetTiming,
}

pub(super) struct Body {
    session: H3Session,
    tag: u64,
    id: u64,
    parts: mpsc::Receiver<Part>,
    /// The first part that did not fit in the last pull, including a
    /// terminal error that must follow all previously received bytes.
    pending: Option<Part>,
    pulled: bool,
    /// Taken by the reader, and not yet returned as credit.
    taken: u64,
    /// The trailers and the measurements, once all of the body is out.
    pub end: Option<(Headers, NetTiming)>,
    /// Keeps the cancellation connected.
    _hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Body {
    /// The next bytes, never none of them; `None` at the end.
    pub fn next(&mut self) -> Result<Option<Vec<u8>>, NetError> {
        if self.end.is_some() { return Ok(None); }
        let part = if let Some(part) = self.pending.take() {
            Ok(part)
        } else {
            self.parts.try_recv().or_else(|_| {
                self.return_credit();
                self.parts.recv()
            })
        };
        match part {
            Ok(Part::Data(bytes)) => Ok(Some(bytes)),
            Ok(Part::End { trailers, timing }) => {
                self.end = Some((trailers, timing));
                Ok(None)
            }
            Ok(Part::Failed(e)) => Err(e.err),
            Ok(Part::Head { .. } | Part::EarlyHints(_)) | Err(_) => Err(io::Error::from(ErrorKind::ConnectionAborted).into()),
        }
    }

    /// A busy consumer may have a queue of short DATA frames waiting.
    /// Return them in one pull without delaying the first available byte.
    pub fn next_window(&mut self, window: usize) -> Result<Option<Vec<u8>>, NetError> {
        let Some(mut bytes) = self.next()? else { return Ok(None) };
        while bytes.len() < window {
            match self.parts.try_recv() {
                Ok(Part::Data(more)) if more.len() <= window - bytes.len() => bytes.extend(more),
                Ok(part) => { self.pending = Some(part); break; }
                Err(_) => break,
            }
        }
        Ok(Some(bytes))
    }

    /// Lets the peer send as much as the reader has taken.
    pub fn took(&mut self, bytes: usize) {
        self.taken += bytes as u64;
        if self.taken >= CREDIT_BATCH { self.return_credit(); }
    }

    fn return_credit(&mut self) {
        let bytes = std::mem::take(&mut self.taken);
        if self.pulled && bytes != 0 { let _ = self.session.0.events.send(Event::Taken { id: self.id, bytes }); }
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        let _ = self.session.0.events.send(Event::Left { tag: self.tag, id: Some(self.id) });
    }
}

impl H3Session {
    /// The dialing thread can become the long-lived session owner.
    pub(super) fn prepare(
        path: Path, events: mpsc::Sender<Event>, h3: H3Connection, key: Option<TicketStore>,
    ) -> (Self, Worker) {
        let peer_ip = path.peer.ip();
        let c = &path.conn;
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
        let silence = Duration::from_millis(effective_idle_ms);
        let accepting = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&accepting);
        let worker = Worker {
            path, h3, conn_id, tls_cipher, key, idle_for: IDLE_FOR, keepalive, silence, accepting: flag, gone: false,
            pending: VecDeque::new(), in_flight: BTreeMap::new(),
        };
        (Self(Arc::new(Link { events, accepting, peer_ip, tags: AtomicU64::new(0) })), worker)
    }

    pub(super) fn same_session(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub fn peer_ip(&self) -> std::net::IpAddr { self.0.peer_ip }
    pub fn accepting(&self) -> bool { self.0.accepting.load(Ordering::Acquire) }
    pub fn retire(&self) { self.0.accepting.store(false, Ordering::Release); }

    /// Sends `req` and waits for the response head, for `patience` at most.
    /// The cancellation hook lives as long as the body.
    /// `hints` takes each `103` head on this thread, before the final one.
    pub fn exchange(
        &self, req: &RawHttpRequest, limits: &NetLimits, patience: Duration, delivery: Delivery<'_>,
        hints: Option<&crate::stream::EarlyHints>,
    ) -> Result<Answer, ExchangeError> {
        if !self.accepting() { return Err(ExchangeError::unprocessed(ErrorKind::NotConnected)); }
        let tag = self.0.tags.fetch_add(1, Ordering::Relaxed);
        let (sender, parts) = mpsc::channel();
        let pulled = matches!(delivery, Delivery::Pull(_));
        let exchange = Exchange {
            tag, req: req.clone(), limits: limits.clone(), patience, pulled, hints: hints.is_some(), queued: Instant::now(),
            cancel: delivery.cancel().cloned(), opened: false, parts: Some(sender),
        };
        self.0.events.send(Event::Open(exchange)).map_err(|_| ExchangeError::unprocessed(ErrorKind::NotConnected))?;
        let hook = delivery.cancel().map(|cancel| {
            let events = self.0.events.clone();
            cancel.on_cancel(move || { let _ = events.send(Event::Left { tag, id: None }); })
        });
        loop {
            match parts.recv() {
                Ok(Part::EarlyHints(fields)) => { if let Some(hints) = hints { hints(&fields); } }
                Ok(Part::Head { id, status, headers, timing }) => {
                    let body = Body { session: self.clone(), tag, id, parts, pending: None, pulled, taken: 0, end: None, _hook: hook };
                    return Ok(Answer { status, headers, body, timing });
                }
                Ok(Part::Failed(e)) => return Err(e),
                Ok(_) | Err(_) => return Err(ExchangeError::new(true, io::Error::from(ErrorKind::ConnectionAborted))),
            }
        }
    }
}

struct Stream {
    exchange: Exchange,
    has_upload: bool,
    sent: Instant,
    head_at: Option<Instant>,
    /// When the exchange last made progress.
    moved: Instant,
    timing: NetTiming,
    received: usize,
    /// Handed to a reader that has not taken it yet.
    untaken: u64,
    trailers: Headers,
}

impl Stream {
    /// The instant to give up at. A reader that is behind leaves the peer nothing to do.
    fn deadline(&self) -> Option<Instant> {
        match self.head_at {
            None => self.moved.checked_add(self.exchange.patience),
            Some(_) if self.untaken == 0 => self.moved.checked_add(self.exchange.limits.idle_progress_timeout),
            Some(_) => None,
        }
    }

    fn fail(self, err: impl Into<NetError>) {
        let error = ExchangeError::new(self.head_at.is_some(), err);
        self.exchange.finish(Part::Failed(error));
    }
}

pub(super) struct Worker {
    key: Option<TicketStore>,
    conn_id: u64,
    tls_cipher: u16,
    idle_for: Duration,
    keepalive: Duration,
    /// How long the peer may be silent, keepalives notwithstanding, before the path is dead.
    silence: Duration,
    path: Path,
    h3: H3Connection,
    accepting: Arc<AtomicBool>,
    gone: bool,
    pending: VecDeque<Exchange>,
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
                    if *id >= last && stream.head_at.is_none() {
                        stream.exchange.opened = false; // RFC 9114: peer did not process this stream
                        return false;
                    }
                    true
                });
            }
            H3Event::Headers { id, fields } => {
                let Some(stream) = self.in_flight.get_mut(&id) else { return Ok(()) };
                stream.moved = Instant::now();
                if stream.head_at.is_some() {
                    stream.trailers = fields;
                    return Ok(());
                }
                match fields.iter().find(|(k, _)| k == ":status").and_then(|(_, v)| v.parse::<u16>().ok()) {
                    Some(status @ 200..=599) => {
                        let headers: Headers = fields.into_iter().filter(|(k, _)| !k.starts_with(':')).collect();
                        stream.head_at = Some(stream.moved);
                        stream.timing = NetTiming {
                            conn_id: self.conn_id, tls_version: 0x0304, tls_cipher: self.tls_cipher,
                            ttfb_us: micros(stream.moved.duration_since(stream.sent)),
                            protocol: HttpProtocol::Http3, transfer_bytes: header_bytes(&headers),
                            ..NetTiming::default()
                        };
                        stream.exchange.send(Part::Head { id, status, headers, timing: stream.timing });
                    }
                    Some(103) if stream.exchange.hints => {
                        stream.exchange.send(Part::EarlyHints(fields.into_iter().filter(|(k, _)| !k.starts_with(':')).collect()));
                    }
                    Some(100..=199) => {}
                    _ => self.cancel(id, ExchangeError::new(false, NetError::InvalidHttp("invalid HTTP/3 status"))),
                }
            }
            H3Event::Data { id, bytes } => {
                if let Some(stream) = self.in_flight.get_mut(&id) {
                    let (pulled, limit) = (stream.exchange.pulled, stream.exchange.limits.max_body_bytes);
                    if !pulled && bytes.len() > limit.saturating_sub(stream.received) {
                        self.cancel(id, ExchangeError::new(true, NetError::ResponseTooLarge));
                    } else {
                        stream.moved = Instant::now();
                        stream.received += bytes.len();
                        if pulled { stream.untaken += bytes.len() as u64; }
                        stream.exchange.send(Part::Data(bytes));
                    }
                }
            }
            H3Event::Finished(id) => {
                if let Some(stream) = self.in_flight.remove(&id) {
                    let Some(head_at) = stream.head_at else {
                        stream.fail(NetError::InvalidHttp("HTTP/3 response without head"));
                        return Ok(());
                    };
                    let mut timing = stream.timing;
                    timing.download_us = micros(head_at.elapsed());
                    timing.transfer_bytes += stream.received;
                    stream.exchange.finish(Part::End { trailers: stream.trailers, timing });
                }
            }
            H3Event::MessageError { id, reason } => {
                if let Some(stream) = self.in_flight.remove(&id) { stream.fail(NetError::InvalidHttp(reason)); }
            }
            H3Event::HeadersTooLarge(id) => {
                if let Some(stream) = self.in_flight.remove(&id) { stream.fail(NetError::HeadersTooLarge); }
            }
            H3Event::Reset(id, code) => {
                if let Some(stream) = self.in_flight.remove(&id) {
                    let reset = io::Error::new(ErrorKind::ConnectionReset, "HTTP/3 stream reset");
                    if stream.head_at.is_none() && code == H3_REQUEST_REJECTED {
                        stream.exchange.finish(Part::Failed(ExchangeError::unprocessed(reset)));
                    } else {
                        stream.fail(reset);
                    }
                }
            }
            H3Event::Closed(_) => return Err(ErrorKind::ConnectionAborted.into()),
            _ => {}
        }
        Ok(())
    }

    /// Ends a stream on the wire (`RESET_STREAM`, `STOP_SENDING`) and for its caller.
    fn cancel(&mut self, id: u64, error: ExchangeError) {
        if let Some(stream) = self.in_flight.remove(&id) {
            self.h3.cancel_stream(&mut self.path.conn, id, REQUEST_CANCELLED);
            stream.exchange.finish(Part::Failed(error));
        }
    }

    fn order(&mut self, event: Event) {
        match event {
            Event::Open(exchange) => crate::http::queue_request(&mut self.pending, exchange, |e| &e.req),
            Event::Taken { id, bytes } => {
                self.h3.taken(&mut self.path.conn, id, bytes);
                if let Some(stream) = self.in_flight.get_mut(&id) {
                    stream.untaken = stream.untaken.saturating_sub(bytes);
                    stream.moved = Instant::now();
                }
            }
            Event::Left { tag, id } => {
                self.pending.retain(|exchange| exchange.tag != tag);
                let open = self.in_flight.iter().find(|(_, stream)| stream.exchange.tag == tag).map(|(&id, _)| id);
                if let Some(id) = open {
                    self.cancel(id, ExchangeError::new(true, NetError::Aborted));
                } else if let Some(id) = id {
                    // All of the body had come. What the reader left of it holds credit still.
                    self.h3.taken(&mut self.path.conn, id, u64::MAX);
                }
            }
            Event::Gone => self.gone = true,
            Event::Readable => {}
        }
    }

    /// Takes in what has arrived, for the streams that it is for; true when there may be more.
    fn poll(&mut self) -> io::Result<bool> {
        let read = self.path.read();
        Self::store_tickets(&mut self.path.conn, &self.key);
        let h3 = self.h3.poll(&mut self.path.conn);
        while let Some(event) = self.h3.next_event() { self.event(event)?; }
        let more = read?;
        h3?;
        if self.path.conn.closed() { return Err(ErrorKind::ConnectionAborted.into()); }
        Ok(more)
    }

    fn store_tickets(c: &mut crate::quic::Connection, key: &Option<TicketStore>) {
        let tickets = c.take_session_tickets();
        if let Some((cache, key)) = key {
            for ticket in tickets { cache.put(key.clone(), ticket); }
        }
    }

    fn open_pending(&mut self) {
        while let Some(mut exchange) = self.pending.pop_front() {
            if !exchange.waiting(Instant::now()) { continue; }
            match self.h3.send_request_with_limits(&mut self.path.conn, &exchange.req, &exchange.limits) {
                Ok(id) => {
                    if exchange.pulled { self.h3.pace(id); }
                    exchange.opened = true;
                    // Request bytes are owned by QUIC now.
                    let has_upload = !std::mem::take(&mut exchange.req.body).is_empty();
                    let now = Instant::now();
                    self.in_flight.insert(id, Stream {
                        exchange, has_upload, sent: now, head_at: None, moved: now, timing: NetTiming::default(), received: 0, untaken: 0,
                        trailers: Vec::new(),
                    });
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    // A later request can have a shorter deadline.
                    let now = Instant::now();
                    self.pending.retain_mut(|other| other.waiting(now));
                    self.pending.push_front(exchange);
                    break;
                }
                Err(e) => {
                    let error = match unwrap_validation_error(e) {
                        Ok(net_err) => ExchangeError::new(false, net_err),
                        Err(io_err) => ExchangeError::unprocessed(io_err),
                    };
                    exchange.finish(Part::Failed(error));
                }
            }
        }
    }

    /// Cancels the streams that stood still for too long.
    fn expire(&mut self, now: Instant) {
        let uploading = self.path.conn.recovery().bytes_in_flight > 0;
        let mut expired = Vec::new();
        for (&id, stream) in &mut self.in_flight {
            // The time for the head begins once the request is out whole.
            if uploading && stream.has_upload && stream.head_at.is_none() { stream.moved = now; }
            if stream.deadline().is_some_and(|at| at <= now) { expired.push((id, stream.head_at.is_some())); }
        }
        for (id, answered) in expired {
            self.cancel(id, ExchangeError::late(if answered { "the response stalled" } else { "no response head in time" }));
        }
    }

    pub(super) fn spawn(self) -> io::Result<()> {
        std::thread::Builder::new().name("http3-session".into()).spawn(move || self.run())?;
        Ok(())
    }

    pub(super) fn run(mut self) {
        let result = self.serve();
        self.accepting.store(false, Ordering::Release);
        self.pending.clear();
        while let Some(event) = self.path.next() { drop(event); }
        if let Err(e) = result {
            for (_, stream) in std::mem::take(&mut self.in_flight) { stream.fail(io::Error::new(e.kind(), e.to_string())); }
        }
        let _ = self.path.conn.close(0x0100, &[]);
        let _ = self.path.flush();
        Self::store_tickets(&mut self.path.conn, &self.key);
    }

    fn serve(&mut self) -> io::Result<()> {
        let mut active = Instant::now();
        let mut pinged = active;
        loop {
            while let Some(event) = self.path.next() { self.order(event); }
            // Reading comes before opening: a GOAWAY may have been waiting.
            let more = self.poll()?;
            if !self.accepting.load(Ordering::Acquire) {
                self.pending.clear();
                if self.in_flight.is_empty() { return Ok(()); }
            }
            if self.gone { return Ok(()); }
            self.open_pending();
            let now = Instant::now();
            self.expire(now);
            let idle = self.pending.is_empty() && self.in_flight.is_empty();
            if !idle {
                active = now;
            } else if now.duration_since(active) >= self.idle_for {
                if crate::diag::diag_enabled() {
                    crate::diag::emit(format_args!("h3-idle-close conn=#{} idle_ms={} wakes={}",
                        self.conn_id, active.elapsed().as_millis(), self.path.wakes));
                }
                return Ok(());
            }
            // Whatever arrives shows that the path lives. A slow answer does not, but for this.
            if now.duration_since(self.path.heard) >= self.silence {
                return Err(io::Error::new(ErrorKind::TimedOut, "the HTTP/3 peer fell silent"));
            }
            if now.duration_since(self.path.heard.max(pinged)) >= self.keepalive {
                self.path.conn.send_ping()?;
                pinged = now;
            }
            self.path.flush()?;
            if more { continue; }
            let next = self.in_flight.values().filter_map(Stream::deadline)
                .chain(self.pending.iter().filter_map(|exchange| exchange.queued.checked_add(exchange.patience)))
                .chain(idle.then(|| active + self.idle_for))
                .chain([self.path.heard.max(pinged) + self.keepalive, self.path.heard + self.silence])
                .min();
            if let Some(event) = self.path.wait(next)? { self.order(event); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic::{QuicEndpoint, TlsClientConfig, TlsServerConfig, TransportParams};
    use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
    use std::net::UdpSocket;

    const TICK: Duration = Duration::from_millis(1);
    const TIMEOUT: Duration = Duration::from_secs(3);

    #[test]
    fn one_pull_combines_queued_data_without_waiting_or_swallowing_the_next_error() {
        let (sender, parts) = mpsc::channel();
        let (events, credit) = mpsc::channel();
        let session = H3Session(Arc::new(Link {
            peer_ip: "192.0.2.1".parse().unwrap(), events,
            accepting: Arc::new(AtomicBool::new(true)), tags: AtomicU64::new(0),
        }));
        let mut body = Body {
            session, tag: 9, id: 8, parts, pending: None, pulled: true, taken: 0, end: None, _hook: None,
        };
        for bytes in [b"ab", b"cd", b"ef"] { sender.send(Part::Data(bytes.to_vec())).unwrap(); }
        assert_eq!(body.next_window(5).unwrap().unwrap(), b"abcd");
        body.took(4);
        assert_eq!(body.next_window(5).unwrap().unwrap(), b"ef");
        body.took(2);
        body.return_credit();
        assert!(matches!(credit.try_recv(), Ok(Event::Taken { id: 8, bytes: 6 })));
        sender.send(Part::Data(vec![1])).unwrap();
        sender.send(Part::Failed(ExchangeError::new(true, NetError::PrematureEof))).unwrap();
        assert_eq!(body.next_window(5).unwrap().unwrap(), [1]);
        assert!(matches!(body.next_window(5), Err(NetError::PrematureEof)));
    }

    fn identity() -> (TlsClientConfig, TlsServerConfig) {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        (TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert)), TlsServerConfig { cert_der: cert, key_x963: key })
    }

    fn get() -> RawHttpRequest {
        RawHttpRequest { method: "GET".into(), url: crate::Url::parse("https://localhost/").unwrap(), headers: vec![], body: vec![] }
    }

    #[test]
    fn cancelled_or_expired_requests_leave_the_queue_without_opening_a_stream() {
        let now = Instant::now();
        for cancel in [true, false] {
            let token = CancelToken::new();
            let (sender, parts) = mpsc::channel();
            let mut exchange = Exchange {
                tag: 0, req: RawHttpRequest { method: "POST".into(), ..get() }, limits: NetLimits::default(),
                patience: TICK, pulled: false, queued: now, cancel: Some(token.clone()), opened: false, parts: Some(sender), hints: false,
            };
            assert!(exchange.waiting(now));
            if cancel { token.cancel(); }
            assert!(!exchange.waiting(if cancel { now } else { now + TICK }));
            let Part::Failed(error) = parts.try_recv().unwrap() else { panic!("opened") };
            assert_eq!(error.effect, Effect::Settled);
            match error.err {
                NetError::Aborted => assert!(cancel),
                NetError::Io(err) => assert!(!cancel && err.kind() == ErrorKind::TimedOut),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_reader_that_pauses_holds_the_peer_back_and_is_not_late() -> io::Result<()> {
        const WINDOW: usize = 64 * 1024;
        const TOTAL: usize = 16 * WINDOW;
        let (client_tls, server_tls) = identity();
        let mut server = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0")?, server_tls, Default::default(), TIMEOUT)?;
        let addr = server.local_addr()?;
        let server = std::thread::spawn(move || -> io::Result<()> {
            let mut h3 = H3Connection::default();
            loop {
                server.poll()?;
                if let Some(c) = server.connection().filter(|c| c.connected() || c.closed()) {
                    if c.closed() { return Ok(()); }
                    h3.start(c)?;
                    h3.poll(c)?;
                    while let Some(event) = h3.next_event() {
                        if let H3Event::Finished(id) = event {
                            h3.respond(c, id, 200, &vec![], false)?;
                            h3.data(c, id, &[7; TOTAL], true)?;
                        }
                    }
                }
                std::thread::sleep(TICK);
            }
        });
        let params = TransportParams { bidi_local: WINDOW as u64, ..TransportParams::browser() };
        let (mut path, events, ()) = Path::connect([(addr, client_tls, params, ())], Instant::now() + TIMEOUT, None)?;
        let mut h3 = H3Connection::default();
        h3.start(&mut path.conn)?;
        let (session, worker) = H3Session::prepare(path, events, h3, None);
        worker.spawn()?;
        let pause = Duration::from_millis(400);
        let limits = NetLimits { idle_progress_timeout: pause / 2, ..NetLimits::default() };
        let mut body = session.exchange(&get(), &limits, TIMEOUT, Delivery::Pull(&CancelToken::new()), None).map_err(|e| io::Error::other(e.err))?.body;
        let mut seen = 0;
        while seen < WINDOW {
            let Ok(Part::Data(bytes)) = body.parts.recv_timeout(TIMEOUT) else { panic!("the first window") };
            seen += bytes.len();
        }
        assert_eq!(seen, WINDOW);
        assert!(body.parts.recv_timeout(pause).is_err(), "nothing beyond the window, and no end");
        body.took(seen);
        while let Some(bytes) = body.next().map_err(io::Error::other)? {
            body.took(bytes.len());
            seen += bytes.len();
        }
        assert_eq!(seen, TOTAL);
        drop((body, session));
        server.join().unwrap()
    }

    #[test]
    fn h3_session_stays_alive_across_idle_via_ping_and_closes_after_idle_for() -> io::Result<()> {
        let (client_tls, server_tls) = identity();
        let timeout = TIMEOUT;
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
                std::thread::sleep(TICK);
            }
            Err(ErrorKind::TimedOut.into())
        });
        let (result, lines) = crate::diag::capture_diag(|| -> io::Result<u64> {
            let (mut path, events, ()) = Path::connect([(addr, client_tls, TransportParams::browser(), ())], Instant::now() + timeout, None)?;
            let mut h3 = H3Connection::default();
            assert_eq!(path.conn.peer_max_idle_timeout_ms(), 200);
            h3.start(&mut path.conn)?;
            let (session, mut worker) = H3Session::prepare(path, events, h3, None);
            worker.idle_for = Duration::from_millis(500);
            worker.spawn()?;
            let fetch = || -> io::Result<NetTiming> {
                let mut res = session.exchange(&get(), &NetLimits::default(), timeout, Delivery::Buffered(None), None).map_err(|e| io::Error::other(e.err))?;
                assert_eq!(res.status, 200);
                assert!(res.body.next().map_err(io::Error::other)?.is_none());
                Ok(res.body.end.take().unwrap().1)
            };
            let first = fetch()?;
            std::thread::sleep(Duration::from_millis(300));
            let second = fetch()?;
            assert_ne!(first.conn_id, 0);
            assert_eq!(first.conn_id, second.conn_id);
            assert_eq!(second.tls_version, 0x0304);
            assert_ne!(second.tls_cipher, 0);
            let deadline = Instant::now() + timeout;
            while session.accepting() && Instant::now() < deadline { std::thread::sleep(TICK); }
            assert!(!session.accepting());
            Ok(first.conn_id)
        });
        let closed = server_thread.join().unwrap();
        let id = result?;
        closed?;
        let line = lines.iter().find(|l| l.contains(&format!("h3-idle-close conn=#{id} idle_ms="))).unwrap_or_else(|| panic!("{lines:?}"));
        // The connection was there for 800 ms, with a keepalive every 100 ms.
        let wakes: u32 = line.rsplit_once("wakes=").unwrap().1.parse().unwrap();
        assert!(wakes < 50, "{line}");
        Ok(())
    }
}
