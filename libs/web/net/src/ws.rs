#![forbid(unsafe_code)]
//! RFC 6455 client. One worker owns the entire stream, including TLS state.
//!
//! `wss://` runs over the browser's own pure-Rust TLS 1.3 (`BrowserStream`) offering only
//! `http/1.1` in ALPN: the RFC 6455 opening handshake is an HTTP/1.1 Upgrade.
use crate::h3::TlsForHost;
use crate::tls_stream::BrowserStream;
use crate::{Host, Origin, Url};
use makepad_network::digest::{base64_encode, Sha1};
use makepad_os_net::tls13::TlsClientConfig;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct WsLimits {
    pub max_head_bytes: usize,
    pub max_headers: usize,
    pub max_message_bytes: usize,
    pub max_fragments: usize,
    pub connect_timeout: Duration,
    pub io_poll_interval: Duration,
}
impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_head_bytes: 64 * 1024,
            max_headers: 256,
            max_message_bytes: 16 * 1024 * 1024,
            max_fragments: 4096,
            connect_timeout: Duration::from_secs(15),
            io_poll_interval: Duration::from_millis(15),
        }
    }
}

#[derive(Debug)]
pub enum WsError {
    InvalidUrl(&'static str),
    InvalidProtocol(&'static str),
    HandshakeFailed(String),
    ProtocolError(u16, &'static str),
    MessageTooLarge,
    InvalidUtf8,
    Io(io::Error),
}
impl From<io::Error> for WsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for WsError {}
impl WsError {
    fn close_code(&self) -> u16 {
        match self {
            Self::ProtocolError(code, _) => *code,
            Self::MessageTooLarge => 1009,
            Self::InvalidUtf8 => 1007,
            _ => 1006,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WsHandshakeRequest {
    pub url: Url,
    pub origin: Option<Origin>,
    pub protocols: Vec<String>,
    pub cookie: Option<String>,
    pub user_agent: String,
    pub random_bytes: fn(&mut [u8]) -> io::Result<()>,
}
#[derive(Clone, Debug)]
pub struct WsHandshakeResponse {
    pub protocol: String,
    pub extensions: String,
    pub set_cookies: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
}
impl WsMessage {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(s) => s.as_bytes(),
            Self::Binary(b) => b,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsEvent {
    Open { protocol: String, extensions: String, set_cookies: Vec<String> },
    Message(WsMessage),
    Error(String),
    Closed { code: u16, reason: String, was_clean: bool },
}
#[derive(Clone, Debug)]
pub enum WsCmd {
    Send(WsMessage),
    Close { code: Option<u16>, reason: String },
    Abort,
}

pub trait WsStream: Read + Write + Send {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn shutdown(&mut self);
}
impl WsStream for BrowserStream {
    fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        BrowserStream::set_read_timeout(self, t)
    }
    fn shutdown(&mut self) {
        BrowserStream::shutdown(self)
    }
}
pub trait WsTransport: Send + Sync {
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError>;
}
/// TCP for `ws://`, pure-Rust TLS 1.3 with Web PKI verification for `wss://`.
#[derive(Default)]
pub struct SocketWsTransport;
impl SocketWsTransport {
    /// A transport that takes each `wss` host's TLS client config (its verification) from
    /// `tls`; ALPN is always `http/1.1` alone.
    pub fn with_tls(tls: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> impl WsTransport {
        TlsWsTransport(Box::new(tls))
    }
}
impl WsTransport for SocketWsTransport {
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
        connect_ws(url, None, timeout)
    }
}
struct TlsWsTransport(TlsForHost);
impl WsTransport for TlsWsTransport {
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
        connect_ws(url, Some(&self.0), timeout)
    }
}
/// The one protocol a WebSocket over TLS may negotiate (RFC 6455 §4.1; never `h2`).
const WS_ALPN: [&[u8]; 1] = [b"http/1.1"];
fn connect_ws(url: &Url, tls: Option<&TlsForHost>, timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
    let host = match url.host().ok_or(WsError::InvalidUrl("missing host"))? {
        Host::Ipv6(addr) => addr.to_string(),
        h => h.to_string(),
    };
    let port = url.effective_port().ok_or(WsError::InvalidUrl("missing port"))?;
    let socket = match (url.scheme() == "wss", tls) {
        (true, None) => BrowserStream::connect_https(&host, port, &WS_ALPN, timeout)?,
        (true, Some(tls)) => {
            let mut cfg = tls(&host);
            cfg.alpn = WS_ALPN.iter().map(|p| p.to_vec()).collect();
            BrowserStream::connect_tls(&host, port, cfg, timeout)?
        }
        (false, _) => BrowserStream::connect_plain(&host, port, timeout)?,
    };
    if socket.negotiated_alpn().is_some_and(|p| p != b"http/1.1") {
        return Err(WsError::HandshakeFailed("the server chose a protocol other than http/1.1".into()));
    }
    socket.set_write_timeout(Some(Duration::from_millis(15)))?;
    Ok(Box::new(socket))
}

pub struct WsConnection {
    cmd_tx: mpsc::Sender<WsCmd>,
    event_rx: mpsc::Receiver<WsEvent>,
    aborted: Arc<AtomicBool>,
    buffered: Arc<AtomicUsize>,
    limit: usize,
    worker: Cell<Option<JoinHandle<()>>>,
}

impl WsConnection {
    pub fn spawn<T: WsTransport + 'static>(
        transport: T,
        req: WsHandshakeRequest,
        limits: WsLimits,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, WsError> {
        validate(&req)?;
        let (cmd_tx, commands) = mpsc::channel();
        let (events, event_rx) = mpsc::sync_channel(16);
        let aborted = Arc::new(AtomicBool::new(false));
        let buffered = Arc::new(AtomicUsize::new(0));
        let limit = limits.max_message_bytes;
        let worker =
            Worker { limits, req, commands, events, aborted: aborted.clone(), buffered: buffered.clone(), wake };
        let worker = thread::Builder::new().name("websocket".into()).spawn(move || worker.run(transport))?;
        Ok(Self { cmd_tx, event_rx, aborted, buffered, limit, worker: Cell::new(Some(worker)) })
    }

    pub fn send(&self, msg: WsMessage) -> Result<(), WsError> {
        let size = msg.bytes().len();
        let mut cur = self.buffered.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(size).filter(|&n| n <= self.limit).ok_or(WsError::MessageTooLarge)?;
            match self.buffered.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        if self.cmd_tx.send(WsCmd::Send(msg)).is_err() {
            self.buffered.fetch_sub(size, Ordering::AcqRel);
            return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
        }
        Ok(())
    }
    pub fn close(&self, code: Option<u16>, reason: String) {
        let _ = self.cmd_tx.send(WsCmd::Close { code, reason });
    }
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(WsCmd::Abort);
        drop(self.worker.take());
    }
    pub fn buffered_amount(&self) -> usize {
        self.buffered.load(Ordering::Acquire)
    }
    pub fn try_recv(&self) -> Option<WsEvent> {
        if self.aborted.load(Ordering::Acquire) {
            None
        } else {
            self.event_rx.try_recv().ok()
        }
    }
}
impl Drop for WsConnection {
    fn drop(&mut self) {
        self.abort();
    }
}

pub fn valid_protocol(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(&b))
}
fn validate(req: &WsHandshakeRequest) -> Result<(), WsError> {
    if !matches!(req.url.scheme(), "ws" | "wss") || req.url.host().is_none() || req.url.fragment().is_some() {
        return Err(WsError::InvalidUrl("expected a ws or wss URL without a fragment"));
    }
    if crate::fetch::is_blocked_port(&req.url) {
        return Err(WsError::InvalidUrl("blocked port"));
    }
    let mut seen = std::collections::HashSet::new();
    if req.protocols.iter().any(|p| !valid_protocol(p) || !seen.insert(p)) {
        return Err(WsError::InvalidProtocol("invalid or duplicate subprotocol"));
    }
    let invalid_header = |s: &str| s.bytes().any(|b| b < 32 || b == 127);
    if invalid_header(&req.user_agent)
        || req.cookie.as_deref().is_some_and(invalid_header)
        || req.origin.as_ref().is_some_and(|origin| invalid_header(&origin.to_string()))
    {
        return Err(WsError::InvalidProtocol("invalid header value"));
    }
    Ok(())
}

pub fn accept_key(key: &str) -> String {
    let mut hash = Sha1::new();
    hash.update(key.as_bytes());
    hash.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64_encode(&hash.finalise())
}
fn upgrade(req: &WsHandshakeRequest, key: &str) -> String {
    let mut host = req.url.host().unwrap().to_string();
    if let Some(port) = req.url.port() {
        host.push_str(&format!(":{port}"));
    }
    let path = req.url.path();
    let query = req.url.query().map_or_else(String::new, |q| format!("?{q}"));
    let mut head = format!("GET {path}{query} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n");
    if let Some(origin) = &req.origin {
        head.push_str(&format!("Origin: {origin}\r\n"));
    }
    if !req.user_agent.is_empty() {
        head.push_str(&format!("User-Agent: {}\r\n", req.user_agent));
    }
    if let Some(c) = req.cookie.as_ref().filter(|c| !c.is_empty()) {
        head.push_str(&format!("Cookie: {c}\r\n"));
    }
    if !req.protocols.is_empty() {
        head.push_str(&format!("Sec-WebSocket-Protocol: {}\r\n", req.protocols.join(", ")));
    }
    head.push_str("\r\n");
    head
}

fn verify(head: &[u8], key: &str, req: &WsHandshakeRequest, limit: usize) -> Result<WsHandshakeResponse, WsError> {
    let invalid = || WsError::HandshakeFailed("invalid HTTP Upgrade response".into());
    let mut lines = std::str::from_utf8(head).map_err(|_| invalid())?.split("\r\n");
    let status = lines.next().unwrap_or_default().split_ascii_whitespace().take(2).collect::<Vec<_>>();
    if status != ["HTTP/1.1", "101"] {
        return Err(invalid());
    }
    let (mut upgrade, mut connection, mut accept, mut protocol) = (false, false, None, None);
    let mut set_cookies = Vec::new();
    for (i, line) in lines.take_while(|line| !line.is_empty()).enumerate() {
        if i >= limit {
            return Err(invalid());
        }
        let (name, value) = line.split_once(':').ok_or_else(invalid)?;
        if !valid_protocol(name) {
            return Err(invalid());
        }
        let value = value.trim_matches([' ', '\t']);
        match name.to_ascii_lowercase().as_str() {
            "upgrade" => upgrade |= value.eq_ignore_ascii_case("websocket"),
            "connection" => connection |= value.split(',').any(|v| v.trim().eq_ignore_ascii_case("upgrade")),
            "sec-websocket-accept" if accept.replace(value).is_some() => return Err(invalid()),
            "sec-websocket-protocol" => {
                if protocol.replace(value).is_some() || !req.protocols.iter().any(|p| p == value) {
                    return Err(invalid());
                }
            }
            "sec-websocket-extensions" => return Err(invalid()),
            "set-cookie" => set_cookies.push(value.to_owned()),
            _ => {}
        }
    }
    if !upgrade || !connection || accept != Some(accept_key(key).as_str()) {
        return Err(invalid());
    }
    Ok(WsHandshakeResponse { protocol: protocol.unwrap_or_default().to_owned(), extensions: String::new(), set_cookies })
}

// A peer may consume a large frame slowly without timing out an individual
// write. Check cancellation between partial writes as well as between frames.
fn retry_write<T>(aborted: &AtomicBool, deadline: Option<Instant>, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        if aborted.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::ConnectionAborted));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match op() {
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            result => return result,
        }
    }
}
fn write_bytes(stream: &mut dyn WsStream, mut bytes: &[u8], aborted: &AtomicBool, deadline: Option<Instant>) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = retry_write(aborted, deadline, || stream.write(bytes))?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}
fn flush_stream(stream: &mut dyn WsStream, aborted: &AtomicBool, deadline: Option<Instant>) -> io::Result<()> {
    retry_write(aborted, deadline, || stream.flush())
}
fn violation(message: &'static str) -> WsError {
    WsError::ProtocolError(1002, message)
}

struct Frame<'a> {
    op: u8,
    fin: bool,
    payload: &'a [u8],
    consumed: usize,
}
fn parse_frame(data: &[u8], remaining: usize) -> Result<Option<Frame<'_>>, WsError> {
    if data.len() < 2 {
        return Ok(None);
    }
    let fin = data[0] & 128 != 0;
    let op = data[0] & 15;
    if data[0] & 0x70 != 0 || data[1] & 128 != 0 || !matches!(op, 0 | 1 | 2 | 8 | 9 | 10) {
        return Err(violation("invalid frame header"));
    }
    let short = data[1];
    if op >= 8 && (!fin || short > 125) {
        return Err(violation("invalid control frame"));
    }
    let (len, offset) = match short {
        126 if data.len() >= 4 => (u16::from_be_bytes([data[2], data[3]]) as u64, 4),
        127 if data.len() >= 10 => (u64::from_be_bytes(data[2..10].try_into().unwrap()), 10),
        126 | 127 => return Ok(None),
        n => (u64::from(n), 2),
    };
    if (short == 126 && len < 126) || (short == 127 && (len < 65536 || len >> 63 != 0)) {
        return Err(violation("invalid frame length"));
    }
    if op < 8 && len > remaining as u64 {
        return Err(WsError::MessageTooLarge);
    }
    let end = usize::try_from(len).ok().and_then(|n| n.checked_add(offset)).ok_or(WsError::MessageTooLarge)?;
    Ok(data.get(offset..end).map(|payload| Frame { op, fin, payload, consumed: end }))
}
fn peer_close(payload: &[u8]) -> Result<(u16, String), WsError> {
    if payload.is_empty() {
        return Ok((1005, String::new()));
    }
    if payload.len() == 1 {
        return Err(violation("short close code"));
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !matches!(code,1000..=1003|1007..=1014|3000..=4999) {
        return Err(violation("invalid close code"));
    }
    let reason = std::str::from_utf8(&payload[2..]).map_err(|_| WsError::InvalidUtf8)?;
    Ok((code, reason.to_owned()))
}

struct Worker {
    req: WsHandshakeRequest,
    limits: WsLimits,
    commands: mpsc::Receiver<WsCmd>,
    events: mpsc::SyncSender<WsEvent>,
    aborted: Arc<AtomicBool>,
    buffered: Arc<AtomicUsize>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}
impl Worker {
    fn frame(&self, stream: &mut dyn WsStream, op: u8, payload: &[u8]) -> io::Result<()> {
        let deadline = Instant::now().checked_add(self.limits.connect_timeout);
        let mut mask = [0; 4];
        (self.req.random_bytes)(&mut mask)?;
        let len = payload.len();
        let mut header = vec![0x80 | op];
        if len < 126 {
            header.push(0x80 | len as u8);
        } else if len <= 65535 {
            header.push(0xfe);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0xff);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        header.extend_from_slice(&mask);
        write_bytes(stream, &header, &self.aborted, deadline)?;
        let mut scratch = [0; 8192];
        for chunk in payload.chunks(scratch.len()) {
            for (i, (&byte, out)) in chunk.iter().zip(&mut scratch).enumerate() {
                *out = byte ^ mask[i % 4];
            }
            write_bytes(stream, &scratch[..chunk.len()], &self.aborted, deadline)?;
        }
        flush_stream(stream, &self.aborted, deadline)
    }
    fn stopped(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }
    fn emit(&self, mut event: WsEvent) {
        while !self.stopped() {
            match self.events.try_send(event) {
                Ok(()) => {
                    if let Some(wake) = &self.wake {
                        if !self.stopped() {
                            wake();
                        }
                    }
                    return;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return,
                Err(mpsc::TrySendError::Full(e)) => {
                    event = e;
                    thread::park_timeout(self.limits.io_poll_interval);
                }
            }
        }
    }
    fn fail(&self, e: WsError) {
        let code = e.close_code();
        self.emit(WsEvent::Error(e.to_string()));
        self.emit(WsEvent::Closed { code, reason: String::new(), was_clean: false });
    }
    fn run(&self, transport: impl WsTransport) {
        let connected = transport.connect(&self.req.url, self.limits.connect_timeout);
        if self.stopped() {
            if let Ok(mut stream) = connected {
                stream.shutdown();
            }
            return;
        }
        let mut stream = match connected {
            Ok(s) => s,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        if let Err(e) = self.serve(&mut *stream) {
            self.fail(e);
        }
        stream.shutdown();
    }

    fn serve(&self, s: &mut dyn WsStream) -> Result<(), WsError> {
        s.set_read_timeout(Some(self.limits.io_poll_interval))?;
        let mut nonce = [0; 16];
        (self.req.random_bytes)(&mut nonce)?;
        let key = base64_encode(&nonce);
        if self.stopped() {
            return Ok(());
        }
        let started = Instant::now();
        let deadline = started.checked_add(self.limits.connect_timeout);
        write_bytes(s, upgrade(&self.req, &key).as_bytes(), &self.aborted, deadline)?;
        flush_stream(s, &self.aborted, deadline)?;
        let mut input = Vec::new();
        let mut pending = VecDeque::new();
        let mut scan = 0;
        loop {
            if self.stopped() {
                return Ok(());
            }
            match self.commands.try_recv() {
                Ok(WsCmd::Send(msg)) => pending.push_back(msg),
                Err(mpsc::TryRecvError::Empty) => {}
                Ok(WsCmd::Close { .. } | WsCmd::Abort) | Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(WsError::HandshakeFailed("closed during handshake".into()));
                }
            }
            if let Some(i) = input[scan..].windows(4).position(|w| w == b"\r\n\r\n") {
                let end = scan + i + 4;
                if end > self.limits.max_head_bytes {
                    break;
                }
                let response = verify(&input[..end], &key, &self.req, self.limits.max_headers)?;
                input.drain(..end);
                self.emit(WsEvent::Open { protocol: response.protocol, extensions: response.extensions, set_cookies: response.set_cookies });
                let result = self.exchange(s, input, pending);
                if let Err(ref err) = result {
                    let code = err.close_code();
                    if code != 1006 && !self.stopped() {
                        let _ = self.frame(s, 8, &code.to_be_bytes());
                    }
                }
                return result;
            }
            if input.len() >= self.limits.max_head_bytes || started.elapsed() >= self.limits.connect_timeout {
                break;
            }
            scan = input.len().saturating_sub(3);
            read_more(s, &mut input)?;
        }
        Err(WsError::HandshakeFailed("Upgrade response exceeded its limit".into()))
    }
    fn exchange(&self, s: &mut dyn WsStream, mut input: Vec<u8>, mut pending: VecDeque<WsMessage>) -> Result<(), WsError> {
        let mut message = Vec::new();
        let (mut kind, mut fragments, mut closing) = (0, 0, None::<Instant>);
        loop {
            if self.stopped() {
                return Ok(());
            }
            // Drain bursts without waiting a read interval for every outbound message.
            for _ in 0..32 {
                if self.stopped() {
                    return Ok(());
                }
                match pending.pop_front().map_or_else(|| self.commands.try_recv(), |msg| Ok(WsCmd::Send(msg))) {
                    Ok(WsCmd::Abort) | Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    Ok(WsCmd::Send(msg)) => {
                        let op = if matches!(msg, WsMessage::Text(_)) { 1 } else { 2 };
                        if closing.is_none() {
                            self.frame(s, op, msg.bytes())?;
                        }
                        self.buffered.fetch_sub(msg.bytes().len(), Ordering::AcqRel);
                    }
                    Ok(WsCmd::Close { code, reason }) if closing.is_none() => {
                        let mut data = vec![];
                        if let Some(code) = code.or_else(|| (!reason.is_empty()).then_some(1000)) {
                            data.extend_from_slice(&code.to_be_bytes());
                            data.extend_from_slice(reason.as_bytes());
                        }
                        peer_close(&data)?;
                        if data.len() > 125 {
                            return Err(violation("oversized close reason"));
                        }
                        self.frame(s, 8, &data)?;
                        closing = Some(Instant::now());
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    _ => {}
                }
            }
            if closing.is_some_and(|t| t.elapsed() >= self.limits.connect_timeout) {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
            let mut used = 0;
            while let Some(f) = parse_frame(&input[used..], self.limits.max_message_bytes - message.len())? {
                if self.stopped() {
                    return Ok(());
                }
                used += f.consumed;
                match f.op {
                    8 => {
                        let (code, reason) = peer_close(f.payload)?;
                        if closing.is_none() {
                            let _ = self.frame(s, 8, f.payload);
                        }
                        self.emit(WsEvent::Closed { code, reason, was_clean: true });
                        return Ok(());
                    }
                    9 => self.frame(s, 10, f.payload)?,
                    10 => {}
                    op => {
                        if (op == 0) != (kind != 0) {
                            return Err(violation("unexpected continuation or data frame"));
                        }
                        if op != 0 {
                            kind = op;
                        }
                        fragments += 1;
                        if fragments > self.limits.max_fragments {
                            return Err(WsError::MessageTooLarge);
                        }
                        message.extend_from_slice(f.payload);
                        if f.fin {
                            let data = std::mem::take(&mut message);
                            let msg = if kind == 1 {
                                WsMessage::Text(String::from_utf8(data).map_err(|_| WsError::InvalidUtf8)?)
                            } else {
                                WsMessage::Binary(data)
                            };
                            if closing.is_none() {
                                self.emit(WsEvent::Message(msg));
                            }
                            kind = 0;
                            fragments = 0;
                        }
                    }
                }
            }
            input.drain(..used);
            read_more(s, &mut input)?;
        }
    }
}

fn read_more(s: &mut dyn WsStream, input: &mut Vec<u8>) -> io::Result<()> {
    let mut buf = [0; 8192];
    match s.read(&mut buf) {
        Ok(0) => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
        Ok(n) => {
            input.extend_from_slice(&buf[..n]);
            Ok(())
        }
        Err(e)
            if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MemoryStream {
        input: VecDeque<Vec<u8>>,
        output: Arc<Mutex<Vec<u8>>>,
        write_errors: VecDeque<io::ErrorKind>,
        stall_flush: bool,
        refuse_close: bool,
    }
    impl Read for MemoryStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(bytes) = self.input.pop_front() else { return Ok(0) };
            let n = buf.len().min(bytes.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            if n < bytes.len() {
                self.input.push_front(bytes[n..].to_vec());
            }
            Ok(n)
        }
    }
    impl Write for MemoryStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.first() == Some(&0x82) {
                if let Some(err) = self.write_errors.pop_front() {
                    return Err(err.into());
                }
            }
            if self.refuse_close && buf.first() == Some(&0x88) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let n = buf.len().min(17);
            self.output.lock().unwrap().extend(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            if std::mem::take(&mut self.stall_flush) { Err(io::ErrorKind::TimedOut.into()) } else { Ok(()) }
        }
    }
    impl WsStream for MemoryStream {
        fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
        fn shutdown(&mut self) {}
    }
    struct MemoryTransport(Mutex<Option<MemoryStream>>);
    impl WsTransport for MemoryTransport {
        fn connect(&self, _: &Url, _: Duration) -> Result<Box<dyn WsStream>, WsError> {
            Ok(Box::new(self.0.lock().unwrap().take().unwrap()))
        }
    }
    fn request() -> WsHandshakeRequest {
        WsHandshakeRequest {
            url: Url::parse("ws://example.test/").unwrap(),
            origin: None,
            user_agent: String::new(),
            cookie: None,
            protocols: vec![],
            random_bytes: |b| {
                if b.len() == 16 {
                    b.copy_from_slice(b"the sample nonce")
                } else {
                    b.fill(0x55)
                }
                Ok(())
            },
        }
    }
    fn exchange(accept: &str, frames: &[u8], limit: usize) -> (Vec<WsEvent>, Vec<u8>) {
        let head=format!("HTTP/1.1 101 Switching Protocols\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
        let bytes = [head.as_bytes(), frames].concat();
        let output = Arc::new(Mutex::new(Vec::new()));
        let transport = MemoryTransport(Mutex::new(Some(MemoryStream {
            input: bytes.chunks(3).map(<[u8]>::to_vec).collect(),
            output: output.clone(),
            write_errors: VecDeque::new(),
            stall_flush: false,
            refuse_close: false,
        })));
        let limits = WsLimits { max_message_bytes: limit, ..Default::default() };
        let conn = WsConnection::spawn(transport, request(), limits, None).unwrap();
        let mut events = vec![];
        loop {
            let event = conn.event_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let closed = matches!(event, WsEvent::Closed { .. });
            events.push(event);
            if closed {
                break;
            }
        }
        let written = output.lock().unwrap().clone();
        (events, written)
    }
    #[test]
    fn handshake_fragmentation_and_masked_control_replies() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let accept = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
        assert_eq!(accept_key(key), accept);
        let (events, bytes) = exchange(accept, &[1, 1, 0xc3, 0x89, 1, b'z', 0x80, 1, 0xa9, 0x88, 2, 3, 232], 8);
        assert!(
            matches!(&events[..],[WsEvent::Open{..},WsEvent::Message(WsMessage::Text(s)),WsEvent::Closed{code:1000,was_clean:true,..}] if s=="é")
        );
        let head = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert!(std::str::from_utf8(&bytes[..head]).unwrap().contains(key));
        assert_eq!(
            &bytes[head..],
            &[0x8a, 0x81, 85, 85, 85, 85, b'z' ^ 85, 0x88, 0x82, 85, 85, 85, 85, 3 ^ 85, 232 ^ 85]
        );
        assert!(matches!(&exchange("wrong", &[], 10).0[..], [WsEvent::Error(_), WsEvent::Closed { code: 1006, .. }]));
    }
    #[test]
    fn upgrade_preserves_early_sends_response_cookies_and_peer_close() {
        let head = b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSet-Cookie: a=1; HttpOnly\r\nset-cookie: b=2\r\n\r\n";
        let mut stream = MemoryStream {
            input: [head.to_vec(), vec![0x88, 2, 3, 232]].into(),
            output: Default::default(),
            write_errors: [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut].into(),
            stall_flush: true,
            refuse_close: true,
        };
        let (sender, commands) = mpsc::channel();
        let (events, receiver) = mpsc::sync_channel(4);
        let worker = Worker {
            req: request(), limits: WsLimits::default(), commands, events, aborted: Default::default(),
            buffered: Arc::new(AtomicUsize::new(2)), wake: None,
        };
        for byte in [7, 9] {
            sender.send(WsCmd::Send(WsMessage::Binary(vec![byte]))).unwrap();
        }
        worker.serve(&mut stream).unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), WsEvent::Open { set_cookies, .. }
            if set_cookies == ["a=1; HttpOnly", "b=2"]));
        assert!(matches!(receiver.try_recv().unwrap(), WsEvent::Closed {code:1000, was_clean:true, ..}));
        let output = stream.output.lock().unwrap();
        let end = output.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&output[end..], &[0x82, 0x81, 85, 85, 85, 85, 7 ^ 85, 0x82, 0x81, 85, 85, 85, 85, 9 ^ 85]);
        assert_eq!(worker.buffered.load(Ordering::Acquire), 0);
    }
    #[test]
    fn rejects_invalid_frames_before_payload_allocation() {
        for (frame, code) in [
            (&[0x81, 128][..], 1002),
            (&[0x81, 1, 255], 1007),
            (&[0x88, 2, 3, 237], 1002),
            (&[0x82, 5], 1009),
            (&[0x82, 126, 0, 1], 1002),
            (&[0x09, 0], 1002),
            (&[0x80, 0], 1002),
        ] {
            let events = exchange("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=", frame, 4).0;
            assert!(
                matches!(&events[..],[WsEvent::Open{..},WsEvent::Error(_),WsEvent::Closed{code:c,was_clean:false,..}] if *c==code),
                "{events:?}"
            );
        }
    }
    #[test]
    fn abort_during_connect_and_stalled_upgrade() {
        struct Stalled {
            read_started: Option<mpsc::Sender<()>>,
            ended: mpsc::Sender<usize>,
            written: usize,
        }
        impl Read for Stalled {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if let Some(tx) = self.read_started.take() {
                    tx.send(()).unwrap();
                }
                thread::park_timeout(Duration::from_millis(5));
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        impl Write for Stalled {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.written += b.len();
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl WsStream for Stalled {
            fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
                Ok(())
            }
            fn shutdown(&mut self) {
                self.ended.send(self.written).unwrap();
            }
        }
        struct ConnectGate {
            entered: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
            stream: Mutex<Option<Stalled>>,
        }
        impl WsTransport for ConnectGate {
            fn connect(&self, _: &Url, _: Duration) -> Result<Box<dyn WsStream>, WsError> {
                self.entered.send(()).unwrap();
                self.resume.lock().unwrap().recv_timeout(Duration::from_secs(2)).expect("UI blocked in Drop");
                Ok(Box::new(self.stream.lock().unwrap().take().unwrap()))
            }
        }
        for during_connect in [true, false] {
            let (entered, connecting) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let (read_started, reading) = mpsc::channel();
            let (ended, shutdown) = mpsc::channel();
            let transport = ConnectGate {
                entered,
                resume: Mutex::new(resume),
                stream: Mutex::new(Some(Stalled { read_started: Some(read_started), ended, written: 0 })),
            };
            let req = WsHandshakeRequest {
                url: Url::parse("ws://example.test/").unwrap(),
                origin: None,
                user_agent: String::new(),
                cookie: None,
                protocols: vec![],
                random_bytes: |b| {
                    b.fill(17);
                    Ok(())
                },
            };
            let wakes = Arc::new(AtomicUsize::new(0));
            let count = wakes.clone();
            let conn = WsConnection::spawn(
                transport,
                req,
                Default::default(),
                Some(Arc::new(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                })),
            )
            .unwrap();
            connecting.recv_timeout(Duration::from_secs(2)).unwrap();
            if during_connect {
                drop(conn);
                release.send(()).unwrap();
            } else {
                release.send(()).unwrap();
                reading.recv_timeout(Duration::from_secs(2)).unwrap();
                conn.abort();
                assert!(conn.try_recv().is_none());
            }
            let written = shutdown.recv_timeout(Duration::from_millis(500)).expect("aborted worker retained stream");
            assert_eq!(written == 0, during_connect);
            assert_eq!(wakes.load(Ordering::Relaxed), 0);
        }
    }
}
