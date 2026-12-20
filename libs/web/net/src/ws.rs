#![forbid(unsafe_code)]
//! RFC 6455 client. One worker owns the entire stream, including TLS state.
//!
//! A secure WebSocket can use HTTP/1.1 Upgrade or RFC 8441 extended CONNECT.
//! Both feed the same WebSocket frame parser and message state machine.
//!
//! The worker sleeps on one thing alone, its own thread being unparked: by a command, by room in
//! the event queue, by its turn to open, and by the watcher of its socket when there is something
//! to read. An idle connection costs two sleeping threads and wakes none of them.
use crate::h2::watch_socket;
use crate::h3::TlsForHost;
use crate::tls_stream::{apply_browser_tls_compress, tls_hello_profile, BrowserStream, Dial};
use crate::{H2Profile, Host, NetworkContext, Origin, Url, WireProfile};
use makepad_network::digest::{base64_encode, Sha1};
use makepad_os_net::tls13::TlsClientConfig;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, MutexGuard, PoisonError,
};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct WsLimits {
    pub max_head_bytes: usize,
    pub max_headers: usize,
    /// The largest message to receive, in however many frames.
    pub max_message_bytes: usize,
    /// Unlimited by default, as `max_message_bytes` bounds what the fragments add up to.
    pub max_fragments: usize,
    /// How long the opening and the closing handshake may each take.
    pub connect_timeout: Duration,
    /// How long one read may wait on a stream without a [`WsStream::socket`], which is all that
    /// is ever polled.
    pub io_poll_interval: Duration,
}
impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_head_bytes: 64 * 1024,
            max_headers: 256,
            max_message_bytes: 256 * 1024 * 1024,
            max_fragments: usize::MAX,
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
impl WsHandshakeRequest {
    /// The browser the user agent string names, whose handshake this one follows.
    fn profile(&self) -> WireProfile {
        if self.user_agent.contains(" Chrome/") { WireProfile::ChromiumMacOs } else { WireProfile::SafariMacOs }
    }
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
    /// True for a fresh HTTP/2 session awaiting the client preface.
    fn is_http2(&self) -> bool { false }
    /// The connected address, when the stream knows it.
    fn peer_ip(&self) -> Option<std::net::IpAddr> { None }
    /// The TCP socket below, when `read` waits for nothing else: the connection then sleeps until
    /// the socket has something, instead of asking every `io_poll_interval`.
    fn socket(&self) -> Option<TcpStream> { None }
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn shutdown(&mut self);
}
impl WsStream for BrowserStream {
    fn is_http2(&self) -> bool {
        self.negotiated_alpn() == Some(b"h2")
    }
    fn peer_ip(&self) -> Option<std::net::IpAddr> {
        BrowserStream::peer_ip(self).ok()
    }
    fn socket(&self) -> Option<TcpStream> {
        self.try_clone_tcp().ok()
    }
    fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        BrowserStream::set_read_timeout(self, t)
    }
    fn shutdown(&mut self) {
        BrowserStream::shutdown(self)
    }
}
pub trait WsTransport: Send + Sync {
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError>;
    /// [`Self::connect`] with the TLS hello of `profile`, for a transport that writes its own.
    fn connect_profiled(&self, url: &Url, timeout: Duration, _profile: H2Profile) -> Result<Box<dyn WsStream>, WsError> {
        self.connect(url, timeout)
    }
    /// Whether to redial via `connect` for Upgrade if the peer lacks RFC 8441.
    fn allow_http1_fallback(&self) -> bool { false }
}
/// TCP for `ws://`, pure-Rust TLS 1.3 with Web PKI verification for `wss://`.
#[derive(Default)]
pub struct SocketWsTransport;
impl SocketWsTransport {
    /// A transport that takes each `wss` host's TLS client config (its verification) from
    /// `tls`. Set `alpn` to include `h2` to opt into extended CONNECT.
    /// An empty list retains HTTP/1.1 Upgrade.
    pub fn with_tls(tls: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> impl WsTransport {
        TlsWsTransport(Box::new(tls))
    }
}
impl WsTransport for SocketWsTransport {
    fn allow_http1_fallback(&self) -> bool { true }
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
        connect_ws(url, None, timeout, None)
    }
    fn connect_profiled(&self, url: &Url, timeout: Duration, profile: H2Profile) -> Result<Box<dyn WsStream>, WsError> {
        connect_ws(url, None, timeout, Some(profile))
    }
}
struct TlsWsTransport(TlsForHost);
impl WsTransport for TlsWsTransport {
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
        connect_ws(url, Some(&self.0), timeout, None)
    }
    fn connect_profiled(&self, url: &Url, timeout: Duration, profile: H2Profile) -> Result<Box<dyn WsStream>, WsError> {
        connect_ws(url, Some(&self.0), timeout, Some(profile))
    }
}
fn connect_ws(
    url: &Url, tls: Option<&TlsForHost>, timeout: Duration, profile: Option<H2Profile>,
) -> Result<Box<dyn WsStream>, WsError> {
    let host = match url.host().ok_or(WsError::InvalidUrl("missing host"))? {
        Host::Ipv6(addr) => addr.to_string(),
        h => h.to_string(),
    };
    let port = url.effective_port().ok_or(WsError::InvalidUrl("missing port"))?;
    let context = NetworkContext::current();
    let dial = Dial { host: &host, port, timeout, tickets: &context.tickets, timing: None, cancel: None };
    let socket = match (url.scheme() == "wss", tls) {
        (true, None) => dial.https(
            if profile.is_some() { &[b"h2", b"http/1.1"] } else { &[b"http/1.1"] },
            tls_hello_profile(profile.unwrap_or_default()),
        )?,
        (true, Some(tls)) => {
            let mut cfg = tls(&host);
            if let Some(profile) = profile {
                cfg.hello_profile = tls_hello_profile(profile);
                apply_browser_tls_compress(&mut cfg);
            }
            if profile.is_none() || cfg.alpn.is_empty() {
                cfg.alpn = vec![b"http/1.1".to_vec()];
            }
            dial.tls(cfg)?
        }
        (false, _) => dial.plain()?,
    };
    if socket.negotiated_alpn().is_some_and(|p| p != b"http/1.1" && p != b"h2") {
        return Err(WsError::HandshakeFailed("unsupported TLS application protocol".into()));
    }
    socket.set_write_timeout(Some(WRITE_TURN))?;
    Ok(Box::new(socket))
}

/// How long a write may wait for room in the socket before the reader has its turn.
const WRITE_TURN: Duration = Duration::from_millis(15);
/// How many bytes of messages wait for the page before the connection stops reading. A larger
/// message waits alone.
const UNREAD_BYTES: usize = 16 * 1024 * 1024;

pub struct WsConnection {
    cmd_tx: mpsc::Sender<WsCmd>,
    event_rx: mpsc::Receiver<WsEvent>,
    aborted: Arc<AtomicBool>,
    buffered: Arc<AtomicUsize>,
    unread: Arc<AtomicUsize>,
    worker: Thread,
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
        let unread = Arc::new(AtomicUsize::new(0));
        let context = NetworkContext::current();
        let worker = Worker {
            limits, req, commands, events, aborted: aborted.clone(), buffered: buffered.clone(), unread: unread.clone(), wake,
        };
        let worker = thread::Builder::new().name("websocket".into())
            .spawn(move || context.enter(|| worker.run(transport, &context)))?;
        Ok(Self { cmd_tx, event_rx, aborted, buffered, unread, worker: worker.thread().clone() })
    }

    /// Queues `msg` without waiting. [`Self::buffered_amount`] tells the page how much is unsent.
    pub fn send(&self, msg: WsMessage) -> Result<(), WsError> {
        let size = msg.bytes().len();
        self.buffered.fetch_add(size, Ordering::AcqRel);
        if self.cmd_tx.send(WsCmd::Send(msg)).is_err() {
            self.buffered.fetch_sub(size, Ordering::AcqRel);
            return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
        }
        self.worker.unpark();
        Ok(())
    }
    pub fn close(&self, code: Option<u16>, reason: String) {
        let _ = self.cmd_tx.send(WsCmd::Close { code, reason });
        self.worker.unpark();
    }
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(WsCmd::Abort);
        self.worker.unpark();
    }
    pub fn buffered_amount(&self) -> usize {
        self.buffered.load(Ordering::Acquire)
    }
    pub fn try_recv(&self) -> Option<WsEvent> {
        if self.aborted.load(Ordering::Acquire) {
            return None;
        }
        let event = self.event_rx.try_recv().ok()?;
        if let WsEvent::Message(msg) = &event { self.unread.fetch_sub(msg.bytes().len(), Ordering::AcqRel); }
        // The worker may be waiting for this room in the queue.
        self.worker.unpark();
        Some(event)
    }
}
impl Drop for WsConnection {
    fn drop(&mut self) {
        self.abort();
    }
}

pub fn valid_protocol(s: &str) -> bool {
    crate::http::token(s)
}
fn validate(req: &WsHandshakeRequest) -> Result<(), WsError> {
    if !matches!(req.url.scheme(), "ws" | "wss") || req.url.host().is_none() || req.url.fragment().is_some() {
        return Err(WsError::InvalidUrl("expected a ws or wss URL without a fragment"));
    }
    if crate::fetch::is_blocked_port(&req.url) {
        return Err(WsError::InvalidUrl("blocked port"));
    }
    let mut seen = std::collections::HashSet::new();
    if req.protocols.iter().any(|p| !valid_protocol(p) || !seen.insert(p.to_ascii_lowercase())) {
        return Err(WsError::InvalidProtocol("invalid or duplicate subprotocol"));
    }
    let invalid_header = |s: &str| !crate::http::is_valid_header_value(s) || s.bytes().any(|b| b < 32 || b == 127);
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
fn upgrade(req: &WsHandshakeRequest, key: &str) -> Vec<u8> {
    let mut host = req.url.host().unwrap().to_string();
    if let Some(port) = req.url.port() {
        host.push_str(&format!(":{port}"));
    }
    let mut head = format!("GET {} HTTP/1.1\r\nHost: {host}\r\n", req.url.target()).into_bytes();
    for (name, value) in handshake_fields(req, Some(key)) {
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        // Header strings represent wire octets, including cookies received via HTTP.
        head.extend(value.chars().map(|c| c as u8));
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    head
}

/// RFC 8441 uses the same offers as Upgrade, without connection fields or the key exchange.
fn handshake_fields(req: &WsHandshakeRequest, key: Option<&str>) -> crate::Headers {
    let mut fields = Vec::new();
    let mut push = |name: &str, value: &str| {
        if value.is_empty() || (key.is_none() && matches!(name, "Upgrade" | "Connection")) {
            return;
        }
        let name = if key.is_some() { name.to_owned() } else { name.to_ascii_lowercase() };
        fields.push((name, value.to_owned()));
    };
    let origin = req.origin.as_ref().map_or_else(String::new, Origin::to_string);
    let cookie = req.cookie.as_deref().unwrap_or_default();
    let protocols = req.protocols.join(", ");
    match req.profile() {
        WireProfile::SafariMacOs => {
            push("Upgrade", "websocket");
            push("Connection", "Upgrade");
            push("Sec-WebSocket-Version", "13");
            push("Sec-WebSocket-Key", key.unwrap_or_default());
            push("Origin", &origin);
            push("User-Agent", &req.user_agent);
            push("Cookie", cookie);
        }
        WireProfile::ChromiumMacOs => {
            push("Connection", "Upgrade");
            push("Pragma", "no-cache");
            push("Cache-Control", "no-cache");
            push("User-Agent", &req.user_agent);
            push("Upgrade", "websocket");
            push("Origin", &origin);
            push("Sec-WebSocket-Version", "13");
            push("Accept-Encoding", crate::client::accept_encoding(&req.url, WireProfile::ChromiumMacOs));
            push("Accept-Language", crate::SAFARI_ACCEPT_LANGUAGE);
            push("Cookie", cookie);
            push("Sec-WebSocket-Key", key.unwrap_or_default());
            push("Sec-WebSocket-Extensions", "permessage-deflate; client_max_window_bits");
        }
    }
    push("Sec-WebSocket-Protocol", &protocols);
    let url = &req.url;
    if url.scheme() == "wss" && (!url.username().is_empty() || !url.password().is_empty()) {
        let credentials: Vec<_> = crate::url::percent_bytes(url.username().as_bytes(), false)
            .chain([b':'])
            .chain(crate::url::percent_bytes(url.password().as_bytes(), false))
            .collect();
        push("Authorization", &format!("Basic {}", base64_encode(&credentials)));
    }
    fields
}

/// Whether `value` accepts the one `permessage-deflate` offered (RFC 7692 §7.1).
fn accepts_deflate(value: &str) -> bool {
    let mut parts = value.split(';').map(|part| part.trim_matches([' ', '\t']));
    let mut seen = Vec::new();
    parts.next().is_some_and(|name| name.eq_ignore_ascii_case("permessage-deflate")) && parts.all(|part| {
        let (name, value) = part.split_once('=').map_or((part, None), |(name, value)| (name, Some(value)));
        let name = name.to_ascii_lowercase();
        let valid = match name.as_str() {
            "server_no_context_takeover" | "client_no_context_takeover" => value.is_none(),
            "server_max_window_bits" | "client_max_window_bits" => {
                let digits = value.map(|value| value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value));
                digits.is_some_and(|d| matches!(d, "8" | "9" | "10" | "11" | "12" | "13" | "14" | "15"))
            }
            _ => false,
        };
        let fresh = !seen.contains(&name);
        seen.push(name);
        valid && fresh
    })
}

/// The receiving half of `permessage-deflate`. Sent messages stay uncompressed, as §6 allows.
#[derive(Default)]
struct Inflater {
    /// The end of what was inflated so far, which later messages may refer back to.
    window: Vec<u8>,
}
impl Inflater {
    const WINDOW: usize = 1 << 15;

    fn message(&mut self, data: &[u8], limit: usize) -> Result<Vec<u8>, WsError> {
        // The window goes in front as a stored block. Behind the message go the bytes its sender
        // cut off (RFC 7692 §7.2.2) and an empty final block.
        let mut input = Vec::with_capacity(self.window.len() + data.len() + 14);
        let len = self.window.len() as u16;
        input.push(0);
        input.extend_from_slice(&len.to_le_bytes());
        input.extend_from_slice(&(!len).to_le_bytes());
        input.extend_from_slice(&self.window);
        input.extend_from_slice(data);
        input.extend_from_slice(&[0, 0, 0xff, 0xff, 1, 0, 0, 0xff, 0xff]);
        let mut output = crate::decode::inflate_blocks(&input, limit.saturating_add(self.window.len()))
            .map_err(|error| match error {
                crate::NetError::ResponseTooLarge => WsError::MessageTooLarge,
                _ => violation("invalid compressed message"),
            })?;
        let message = output.split_off(self.window.len());
        output.extend_from_slice(&message);
        output.drain(..output.len().saturating_sub(Self::WINDOW));
        self.window = output;
        Ok(message)
    }
}

fn verify(head: &[u8], key: &str, req: &WsHandshakeRequest, limit: usize) -> Result<WsHandshakeResponse, WsError> {
    let invalid = || WsError::HandshakeFailed("invalid HTTP Upgrade response".into());
    let head: String = head.iter().copied().map(char::from).collect();
    let mut lines = head.strip_suffix("\r\n\r\n").ok_or_else(invalid)?.split("\r\n");
    let status = lines.next().unwrap_or_default();
    if !(status == "HTTP/1.1 101" || status.starts_with("HTTP/1.1 101 "))
        || status.bytes().any(|b| (b < 32 && b != b'\t') || b == 127)
    {
        return Err(invalid());
    }
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() >= limit {
            return Err(invalid());
        }
        let (name, value) = line.split_once(':').ok_or_else(invalid)?;
        if !crate::http::token(name) || value.bytes().any(|b| (b < 32 && b != b'\t') || b == 127) {
            return Err(invalid());
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    verify_fields(&headers, Some(key), req)
}

fn verify_fields(headers: &crate::Headers, key: Option<&str>, req: &WsHandshakeRequest) -> Result<WsHandshakeResponse, WsError> {
    use crate::http::{single, values};
    let invalid = || WsError::HandshakeFailed("invalid WebSocket response fields".into());
    let field = |name: &'static str| single(headers, name).map_err(|_| invalid());
    let upgrade = field("upgrade")?;
    let accept = field("sec-websocket-accept")?;
    let mut connection = values(headers, "connection");
    if let Some(key) = key {
        let mut switching = false;
        for token in connection.flat_map(|v| v.split(',')).map(|v| v.trim_matches([' ', '\t'])) {
            if !token.is_empty() && !crate::http::token(token) {
                return Err(invalid());
            }
            switching |= token.eq_ignore_ascii_case("upgrade");
        }
        if !switching || !upgrade.is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
            || accept != Some(accept_key(key).as_str())
        {
            return Err(invalid());
        }
    } else if upgrade.is_some() || accept.is_some() || connection.next().is_some() {
        return Err(invalid());
    }
    let protocol = field("sec-websocket-protocol")?;
    let extensions = field("sec-websocket-extensions")?;
    if protocol.is_some_and(|value| !req.protocols.iter().any(|p| p == value))
        || (protocol.is_none() && !req.protocols.is_empty())
        || extensions.is_some_and(|v| req.profile() != WireProfile::ChromiumMacOs || !accepts_deflate(v))
    {
        return Err(invalid());
    }
    let set_cookies = values(headers, "set-cookie").map(str::to_owned).collect();
    Ok(WsHandshakeResponse { protocol: protocol.unwrap_or_default().to_owned(), extensions: extensions.unwrap_or_default().to_owned(), set_cookies })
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
    /// RSV1, which marks the first frame of a compressed message.
    compressed: bool,
    payload: &'a [u8],
    consumed: usize,
}
fn parse_frame(data: &[u8], remaining: usize, deflate: bool) -> Result<Option<Frame<'_>>, WsError> {
    if data.len() < 2 {
        return Ok(None);
    }
    let fin = data[0] & 128 != 0;
    let op = data[0] & 15;
    let compressed = data[0] & 0x40 != 0;
    if data[0] & 0x30 != 0 || (compressed && !(deflate && matches!(op, 1 | 2)))
        || data[1] & 128 != 0 || !matches!(op, 0 | 1 | 2 | 8 | 9 | 10)
    {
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
    Ok(data.get(offset..end).map(|payload| Frame { op, fin, compressed, payload, consumed: end }))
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

/// The workers opening a connection, by host and port. The first of each queue has its turn.
pub(crate) type OpeningQueues = HashMap<(String, u16), VecDeque<Thread>>;

/// A place among a context's connections to one server, of which RFC 6455 §4.1 lets one open at
/// a time.
struct Opening<'a> {
    context: &'a NetworkContext,
    server: (String, u16),
}
impl<'a> Opening<'a> {
    fn queues(&self) -> MutexGuard<'a, OpeningQueues> {
        self.context.opening.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(context: &'a NetworkContext, url: &Url) -> Self {
        let server = (url.host().map_or_else(String::new, Host::to_string), url.effective_port().unwrap_or(0));
        let place = Self { context, server };
        place.queues().entry(place.server.clone()).or_default().push_back(thread::current());
        place
    }

    fn is_first(&self) -> bool {
        self.queues().get(&self.server).and_then(VecDeque::front).is_some_and(|first| first.id() == thread::current().id())
    }
}
impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let mut queues = self.queues();
        let Some(queue) = queues.get_mut(&self.server) else { return };
        queue.retain(|worker| worker.id() != thread::current().id());
        match queue.front() {
            Some(next) => next.unpark(),
            None => {
                queues.remove(&self.server);
            }
        }
    }
}

/// Tells when a socket has something to read, by unparking the worker.
struct Readiness {
    tcp: TcpStream,
    readable: Arc<AtomicBool>,
    /// Asks the watcher to wait for the next bytes.
    rearm: mpsc::Sender<()>,
}
impl Readiness {
    fn watch(tcp: TcpStream) -> io::Result<Self> {
        let watched = tcp.try_clone()?;
        let readable = Arc::new(AtomicBool::new(true));
        let (rearm, armed) = mpsc::channel();
        let (worker, flag) = (thread::current(), readable.clone());
        thread::Builder::new().name("websocket-readiness".into()).spawn(move || {
            watch_socket(&watched, armed, |_| {
                // The worker's own read finds out how the socket ended.
                flag.store(true, Ordering::Release);
                worker.unpark();
                true
            });
        })?;
        Ok(Self { tcp, readable, rearm })
    }
}
impl Drop for Readiness {
    /// Ends the watcher's wait too, which holds the socket open.
    fn drop(&mut self) {
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
}

/// The worker's stream. A `read` waits until bytes arrive or the worker is unparked, for the read
/// timeout at most, and ends with `WouldBlock` when it has none: the worker then looks at what
/// else there is to do. A stream without a socket to watch is asked every `poll`.
struct Awaited {
    stream: Box<dyn WsStream>,
    readiness: Option<Readiness>,
    poll: Duration,
    patience: Cell<Option<Duration>>,
    /// The socket took no more bytes: the next write waits for room, so a read must not.
    full: bool,
}
impl Awaited {
    fn new(stream: Box<dyn WsStream>, poll: Duration) -> io::Result<Self> {
        let readiness = stream.socket().map(Readiness::watch).transpose()?;
        // The watcher waits as long as it takes.
        let timeout = readiness.is_none().then_some(poll);
        stream.set_read_timeout(timeout)?;
        Ok(Self { stream, readiness, poll, patience: Cell::new(timeout), full: false })
    }

    fn written<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        self.full = result.as_ref().is_err_and(|e| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
        result
    }
}
impl Read for Awaited {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let Some(Readiness { tcp, readable, rearm }) = &self.readiness else { return self.stream.read(out) };
        if !readable.load(Ordering::Acquire) {
            if !self.full {
                match self.patience.get() {
                    Some(patience) => thread::park_timeout(patience),
                    None => thread::park(),
                }
            }
            if !readable.load(Ordering::Acquire) { return Err(io::ErrorKind::WouldBlock.into()); }
        }
        tcp.set_nonblocking(true)?;
        let result = self.stream.read(out);
        tcp.set_nonblocking(false)?;
        if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock) {
            readable.store(false, Ordering::Release);
            let _ = rearm.send(());
        }
        result
    }
}
impl Write for Awaited {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let result = self.stream.write(data);
        self.written(result)
    }
    fn flush(&mut self) -> io::Result<()> {
        let result = self.stream.flush();
        self.written(result)
    }
}
impl WsStream for Awaited {
    fn is_http2(&self) -> bool { self.stream.is_http2() }
    fn peer_ip(&self) -> Option<std::net::IpAddr> { self.stream.peer_ip() }
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if self.readiness.is_some() {
            self.patience.set(timeout);
            return Ok(());
        }
        let poll = Some(timeout.map_or(self.poll, |timeout| timeout.min(self.poll).max(Duration::from_millis(1))));
        if self.patience.replace(poll) == poll { Ok(()) } else { self.stream.set_read_timeout(poll) }
    }
    fn shutdown(&mut self) { self.stream.shutdown() }
}

/// A short write or a depleted HTTP/2 window must yield to the reader. Keep
/// the same mask and position until all the bytes of this frame have gone.
struct Outgoing {
    header: [u8; 14],
    header_len: usize,
    payload: Vec<u8>,
    sent: usize,
    progress: Instant,
}
impl Outgoing {
    fn new(worker: &Worker, op: u8, mut payload: Vec<u8>) -> io::Result<Self> {
        let mut mask = [0; 4];
        (worker.req.random_bytes)(&mut mask)?;
        let len = payload.len();
        let mut header = [0; 14];
        header[0] = 0x80 | op;
        let mask_at = if len < 126 {
            header[1] = 0x80 | len as u8;
            2
        } else if len <= 65535 {
            header[1] = 0xfe;
            header[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            4
        } else {
            header[1] = 0xff;
            header[2..10].copy_from_slice(&(len as u64).to_be_bytes());
            10
        };
        let header_len = mask_at + mask.len();
        header[mask_at..header_len].copy_from_slice(&mask);
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        Ok(Self { header, header_len, payload, sent: 0, progress: Instant::now() })
    }

    fn op(&self) -> u8 {
        self.header[0] & 15
    }

    /// False means another read is needed before retrying the pending write or flush.
    fn advance(&mut self, worker: &Worker, s: &mut dyn WsStream) -> io::Result<bool> {
        loop {
            if worker.stopped() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            // A peer may stop reading for as long as it likes, except to finish the connection.
            if self.op() == 8 && self.progress.elapsed() >= worker.limits.connect_timeout {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let bytes = if self.sent < self.header_len {
                &self.header[self.sent..self.header_len]
            } else {
                &self.payload[self.sent - self.header_len..]
            };
            let result = if bytes.is_empty() {
                s.flush().map(|()| 0)
            } else {
                s.write(bytes)
            };
            match result {
                Ok(0) if bytes.is_empty() => return Ok(true),
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.sent += n;
                    self.progress = Instant::now();
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(false),
                Err(e) => return Err(e),
            }
        }
    }
}

#[derive(Default)]
struct Writer {
    pending: VecDeque<WsMessage>,
    frame: Option<Outgoing>,
    pong: Option<Vec<u8>>,
    sent_close: Option<Instant>,
    peer: Option<(WsEvent, Vec<u8>)>,
}

impl Writer {
    fn next_frame(&mut self, worker: &Worker) -> Result<Option<Outgoing>, WsError> {
        let (op, data) = if let Some(pong) = self.pong.take() {
            (10, pong)
        } else if self.sent_close.is_some() {
            return Ok(None);
        } else if let Some((_, data)) = &mut self.peer {
            (8, std::mem::take(data))
        } else {
            match self.pending.pop_front().map_or_else(|| worker.commands.try_recv(), |msg| Ok(WsCmd::Send(msg))) {
                Ok(WsCmd::Abort) | Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::from(io::ErrorKind::ConnectionAborted).into());
                }
                Ok(WsCmd::Send(WsMessage::Text(text))) => (1, text.into_bytes()),
                Ok(WsCmd::Send(WsMessage::Binary(bytes))) => (2, bytes),
                Ok(WsCmd::Close { code, reason }) => {
                    let mut data = Vec::new();
                    if let Some(code) = code.or_else(|| (!reason.is_empty()).then_some(1000)) {
                        data.extend_from_slice(&code.to_be_bytes());
                        data.extend_from_slice(reason.as_bytes());
                    }
                    peer_close(&data)?;
                    if data.len() > 125 {
                        return Err(violation("oversized close reason"));
                    }
                    (8, data)
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
            }
        };
        Ok(Some(Outgoing::new(worker, op, data)?))
    }

    /// Sends what there is, but for a burst that would keep the reader waiting: true when that
    /// may have left something to send.
    fn drain(&mut self, worker: &Worker, s: &mut dyn WsStream) -> Result<bool, WsError> {
        for _ in 0..32 {
            if self.frame.is_none() {
                self.frame = self.next_frame(worker)?;
            }
            let Some(frame) = &mut self.frame else { return Ok(false) };
            match frame.advance(worker, s) {
                Ok(false) => return Ok(false),
                // A server can close its transport immediately after sending Close.
                Err(e) if self.peer.is_some() && frame.op() == 8 && e.kind() == io::ErrorKind::BrokenPipe => {}
                Err(e) => return Err(e.into()),
                Ok(true) => {}
            }
            if frame.op() == 8 {
                self.sent_close = Some(Instant::now());
            } else if frame.op() < 8 {
                worker.buffered.fetch_sub(frame.payload.len(), Ordering::AcqRel);
            }
            self.frame = None;
        }
        Ok(true)
    }
}

struct Worker {
    req: WsHandshakeRequest,
    limits: WsLimits,
    commands: mpsc::Receiver<WsCmd>,
    events: mpsc::SyncSender<WsEvent>,
    aborted: Arc<AtomicBool>,
    buffered: Arc<AtomicUsize>,
    /// The bytes of the messages in `events`.
    unread: Arc<AtomicUsize>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}
impl Worker {
    fn stopped(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }
    fn emit(&self, mut event: WsEvent) {
        let size = if let WsEvent::Message(msg) = &event { msg.bytes().len() } else { 0 };
        while !self.stopped() {
            let unread = self.unread.load(Ordering::Acquire);
            if size != 0 && unread != 0 && unread.saturating_add(size) > UNREAD_BYTES {
                thread::park();
                continue;
            }
            // Counted first: the page may take the message at once.
            self.unread.fetch_add(size, Ordering::AcqRel);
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
                    self.unread.fetch_sub(size, Ordering::AcqRel);
                    thread::park();
                }
            }
        }
    }
    fn fail(&self, e: WsError) {
        let code = e.close_code();
        self.emit(WsEvent::Error(e.to_string()));
        self.emit(WsEvent::Closed { code, reason: String::new(), was_clean: false });
    }
    fn run(&self, transport: impl WsTransport, context: &NetworkContext) {
        let mut pending = VecDeque::new();
        let opening = Opening::enter(context, &self.req.url);
        while !opening.is_first() {
            if self.stopped() {
                return;
            }
            if let Err(e) = self.handshake_commands(&mut pending) {
                return self.fail(e.into());
            }
            thread::park();
        }
        let connected = transport.connect_profiled(&self.req.url, self.limits.connect_timeout, self.req.profile().h2_profile());
        if self.stopped() {
            if let Ok(mut stream) = connected {
                stream.shutdown();
            }
            return;
        }
        let awaited = |stream| Awaited::new(stream, self.limits.io_poll_interval).map_err(WsError::from);
        let mut stream = match connected.and_then(awaited) {
            Ok(s) => s,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        let mut opening = Some(opening);
        if stream.is_http2() {
            let result = self.serve_http2(&mut stream, &mut pending, &mut opening);
            stream.shutdown();
            match result {
                Ok(true) => return,
                Ok(false) if transport.allow_http1_fallback() && !self.stopped() => {
                    stream = match transport.connect(&self.req.url, self.limits.connect_timeout).and_then(awaited) {
                        Ok(s) if !s.is_http2() => s,
                        Ok(_) => return self.fail(WsError::HandshakeFailed("Upgrade requires HTTP/1.1".into())),
                        Err(e) => return self.fail(e),
                    };
                }
                Ok(false) => return self.fail(WsError::HandshakeFailed("extended CONNECT unavailable".into())),
                Err(e) => return self.fail(e),
            }
        }
        if let Err(e) = self.serve(&mut stream, pending, &mut opening) {
            self.fail(e);
        }
        stream.shutdown();
    }

    fn handshake_commands(&self, pending: &mut VecDeque<WsMessage>) -> io::Result<()> {
        loop {
            match self.commands.try_recv() {
                Ok(WsCmd::Send(msg)) => pending.push_back(msg),
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Ok(WsCmd::Close { .. } | WsCmd::Abort) | Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "closed during handshake"));
                }
            }
        }
    }

    fn serve_http2(
        &self, s: &mut dyn WsStream, pending: &mut VecDeque<WsMessage>, opening: &mut Option<Opening>,
    ) -> Result<bool, WsError> {
        s.set_read_timeout(Some(self.limits.connect_timeout))?;
        let mut tunnel = crate::h2::Tunnel::new(s, self.req.profile().h2_profile())?;
        let request = crate::RawHttpRequest {
            url: self.req.url.clone(), method: "CONNECT".into(),
            headers: handshake_fields(&self.req, None), body: Vec::new(),
        };
        let limits = crate::NetLimits {
            max_head_bytes: self.limits.max_head_bytes, max_headers: self.limits.max_headers, ..Default::default()
        };
        let start = Instant::now();
        let result = (|| {
            let Some(headers) = tunnel.connect(request, limits, || {
                if self.stopped() { return Err(io::ErrorKind::ConnectionAborted.into()); }
                if start.elapsed() >= self.limits.connect_timeout { return Err(io::ErrorKind::TimedOut.into()); }
                self.handshake_commands(pending)
            })? else { return Ok(None); };
            let response = verify_fields(&headers, None, &self.req)?;
            self.open(&mut tunnel, response, Vec::new(), std::mem::take(pending), opening)
        })();
        if matches!(result, Ok(Some(_))) {
            retry_write(&self.aborted, Instant::now().checked_add(self.limits.connect_timeout), || tunnel.end(true))?;
        } else {
            tunnel.shutdown();
        }
        if let Some(closed) = result? {
            self.emit(closed);
            return Ok(true);
        }
        Ok(self.stopped())
    }

    fn open(
        &self, s: &mut dyn WsStream, response: WsHandshakeResponse, input: Vec<u8>, pending: VecDeque<WsMessage>,
        opening: &mut Option<Opening>,
    ) -> Result<Option<WsEvent>, WsError> {
        let inflater = (!response.extensions.is_empty()).then(Inflater::default);
        self.emit(WsEvent::Open { protocol: response.protocol, extensions: response.extensions, set_cookies: response.set_cookies });
        *opening = None;
        self.exchange(s, input, pending, inflater)
    }

    fn serve(
        &self, s: &mut dyn WsStream, mut pending: VecDeque<WsMessage>, opening: &mut Option<Opening>,
    ) -> Result<(), WsError> {
        let mut nonce = [0; 16];
        (self.req.random_bytes)(&mut nonce)?;
        let key = base64_encode(&nonce);
        if self.stopped() {
            return Ok(());
        }
        let started = Instant::now();
        let deadline = started.checked_add(self.limits.connect_timeout);
        write_bytes(s, &upgrade(&self.req, &key), &self.aborted, deadline)?;
        flush_stream(s, &self.aborted, deadline)?;
        let mut input = Vec::new();
        let mut scan = 0;
        loop {
            if self.stopped() {
                return Ok(());
            }
            self.handshake_commands(&mut pending)?;
            if let Some(i) = input[scan..].windows(4).position(|w| w == b"\r\n\r\n") {
                let end = scan + i + 4;
                if end > self.limits.max_head_bytes {
                    break;
                }
                let response = verify(&input[..end], &key, &self.req, self.limits.max_headers)?;
                input.drain(..end);
                if let Some(closed) = self.open(s, response, input, pending, opening)? {
                    self.emit(closed);
                }
                return Ok(());
            }
            let left = self.limits.connect_timeout.saturating_sub(started.elapsed());
            if input.len() >= self.limits.max_head_bytes || left.is_zero() {
                break;
            }
            scan = input.len().saturating_sub(3);
            s.set_read_timeout(Some(left))?;
            read_more(s, &mut input)?;
        }
        Err(WsError::HandshakeFailed("Upgrade response exceeded its limit".into()))
    }
    fn exchange(
        &self, s: &mut dyn WsStream, input: Vec<u8>, pending: VecDeque<WsMessage>, inflater: Option<Inflater>,
    ) -> Result<Option<WsEvent>, WsError> {
        let mut writer = Writer { pending, ..Writer::default() };
        let result = self.pump(s, input, &mut writer, inflater);
        if let Err(ref err) = result {
            let code = err.close_code();
            if code != 1006 && writer.sent_close.is_none() && writer.frame.is_none() && !self.stopped() {
                let _ = Outgoing::new(self, 8, code.to_be_bytes().to_vec()).and_then(|mut f| f.advance(self, s));
            }
        }
        result
    }

    fn pump(
        &self, s: &mut dyn WsStream, mut input: Vec<u8>, writer: &mut Writer, mut inflater: Option<Inflater>,
    ) -> Result<Option<WsEvent>, WsError> {
        let mut message = Vec::new();
        let (mut kind, mut compressed, mut fragments) = (0, false, 0);
        loop {
            if self.stopped() {
                return Ok(None);
            }
            let more = writer.drain(self, s)?;
            if writer.peer.is_some() {
                if writer.sent_close.is_some() {
                    return Ok(writer.peer.take().map(|p| p.0));
                }
                // A final write can still need flow-control credit after the peer's Close.
                input.clear();
                s.set_read_timeout(Some(self.limits.connect_timeout))?;
                read_more(s, &mut input)?;
                continue;
            }
            let mut used = 0;
            while let Some(f) = parse_frame(&input[used..], self.limits.max_message_bytes - message.len(), inflater.is_some())? {
                if self.stopped() {
                    return Ok(None);
                }
                used += f.consumed;
                match f.op {
                    8 => {
                        let (code, reason) = peer_close(f.payload)?;
                        writer.peer = Some((WsEvent::Closed { code, reason, was_clean: true }, f.payload.to_vec()));
                        break;
                    }
                    // RFC 6455 §5.5.3 permits a single reply to the most recent pending Ping.
                    9 => writer.pong = Some(f.payload.to_vec()),
                    10 => {}
                    op => {
                        if (op == 0) != (kind != 0) {
                            return Err(violation("unexpected continuation or data frame"));
                        }
                        if op != 0 {
                            kind = op;
                            compressed = f.compressed;
                        }
                        fragments += 1;
                        if fragments > self.limits.max_fragments {
                            return Err(WsError::MessageTooLarge);
                        }
                        message.extend_from_slice(f.payload);
                        if f.fin {
                            let mut data = std::mem::take(&mut message);
                            if let Some(inflater) = inflater.as_mut().filter(|_| compressed) {
                                data = inflater.message(&data, self.limits.max_message_bytes)?;
                            }
                            let msg = if kind == 1 {
                                WsMessage::Text(String::from_utf8(data).map_err(|_| WsError::InvalidUtf8)?)
                            } else {
                                WsMessage::Binary(data)
                            };
                            if writer.sent_close.is_none() {
                                self.emit(WsEvent::Message(msg));
                            }
                            kind = 0;
                            fragments = 0;
                        }
                    }
                }
            }
            input.drain(..used);
            if writer.peer.is_some() {
                continue;
            }
            let left = writer.sent_close.map(|t| self.limits.connect_timeout.saturating_sub(t.elapsed()));
            if left == Some(Duration::ZERO) {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
            if writer.pong.is_some() && writer.frame.is_none() {
                continue;
            }
            s.set_read_timeout(if more { Some(Duration::ZERO) } else { left })?;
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
            if bytes.is_empty() {
                return Err(io::ErrorKind::TimedOut.into());
            }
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
        exchange_with(request(), accept, frames, limit)
    }
    /// `accept` is the key's answer, with any further response fields behind it.
    fn exchange_with(req: WsHandshakeRequest, accept: &str, frames: &[u8], limit: usize) -> (Vec<WsEvent>, Vec<u8>) {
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
        let conn = WsConnection::spawn(transport, req, limits, None).unwrap();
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
    fn secure_url_credentials_are_decoded_once_and_only_in_authorization() {
        let mut req = request();
        req.url = Url::parse("wss://f%6fo:b%61r@example.test:8443/chat?a").unwrap();
        req.cookie = Some("sid=1".into());
        req.protocols = vec!["chat".into()];
        req.origin = Some(Url::parse("https://example.test/").unwrap().origin());
        for agent in [crate::SAFARI_USER_AGENT, crate::CHROMIUM_USER_AGENT] {
            req.user_agent = agent.to_owned();
            let head = String::from_utf8(upgrade(&req, "KEY")).unwrap();
            assert!(head.starts_with("GET /chat?a HTTP/1.1\r\nHost: example.test:8443\r\n"));
            assert!(head.contains("\r\nAuthorization: Basic Zm9vOmJhcg==\r\n"));
            let fields = handshake_fields(&req, None);
            assert!(fields.iter().all(|(name, _)| !name.bytes().any(|b| b.is_ascii_uppercase())
                && !matches!(name.as_str(), "upgrade" | "connection" | "sec-websocket-key" | "host")));
            for (name, value) in [
                ("authorization", "Basic Zm9vOmJhcg=="), ("origin", "https://example.test"),
                ("cookie", "sid=1"), ("sec-websocket-protocol", "chat"), ("sec-websocket-version", "13"),
            ] {
                assert_eq!(crate::http::single(&fields, name).unwrap(), Some(value));
            }
        }
        req.url = Url::parse("wss://u+p:%2540%3A@example.test/").unwrap();
        let head = String::from_utf8(upgrade(&req, "KEY")).unwrap();
        assert!(head.contains(&format!("Authorization: Basic {}\r\n", base64_encode(b"u+p:%40:"))));
        for url in ["ws://foo:bar@example.test/", "wss://example.test/"] {
            req.url = Url::parse(url).unwrap();
            assert!(!String::from_utf8(upgrade(&req, "KEY")).unwrap().contains("Authorization:"));
        }
        req.cookie = Some("sid=\u{ff}".into());
        let cookie = b"\r\nCookie: sid=\xff\r\n";
        assert!(upgrade(&req, "KEY").windows(cookie.len()).any(|field| field == cookie));
    }

    #[test]
    fn rejects_ambiguous_offers_and_malformed_handshake_fields() {
        let mut req = request();
        for offer in ["CHAT", "a,b", "a b", "a\t", ""] {
            req.protocols = vec!["chat".into(), offer.into()];
            assert!(validate(&req).is_err());
        }
        req.protocols.clear();
        req.cookie = Some("a=1\r\nX-Bad: 1".into());
        assert!(validate(&req).is_err());
        req.cookie = None;
        let key = "nonce";
        let good = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n", accept_key(key));
        for extra in ["Upgrade: websocket", "Connection: bad token", "Sec-WebSocket-Accept: second",
            "X-Test: bad\0value", "X-Test: bad\nvalue", "Bad : name", " folded"] {
            assert!(verify(format!("{good}{extra}\r\n\r\n").as_bytes(), key, &req, 8).is_err(), "{extra:?}");
        }
        let fields = vec![("sec-websocket-protocol".into(), "chat".into())];
        req.protocols.push("chat".into());
        assert_eq!(verify_fields(&fields, None, &req).unwrap().protocol, "chat");
        for field in ["connection", "upgrade", "sec-websocket-accept", "sec-websocket-protocol"] {
            let mut bad = fields.clone();
            bad.push((field.into(), "chat".into()));
            assert!(verify_fields(&bad, None, &req).is_err());
        }
    }

    #[test]
    fn upgrade_must_select_exactly_one_offered_subprotocol() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let head = |fields: &str| format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {}\r\n{fields}\r\n",
            accept_key(key)
        );
        let mut req = request();
        let selected = head("Sec-WebSocket-Protocol: chat\r\n");
        assert!(verify(head("").as_bytes(), key, &req, 8).is_ok());
        assert!(verify(selected.as_bytes(), key, &req, 8).is_err());
        req.protocols = vec!["events".into(), "chat".into()];
        assert_eq!(verify(selected.as_bytes(), key, &req, 8).unwrap().protocol, "chat");
        for fields in ["", "Sec-WebSocket-Protocol: CHAT\r\n", "Sec-WebSocket-Protocol: \r\n",
            "Sec-WebSocket-Protocol: chat\r\nSec-WebSocket-Protocol: events\r\n"] {
            assert!(verify(head(fields).as_bytes(), key, &req, 8).is_err());
        }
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
    fn chromium_handshake_order_and_compressed_messages() {
        let mut req = request();
        req.user_agent = crate::CHROMIUM_USER_AGENT.into();
        req.url = Url::parse("wss://example.test/chat?a").unwrap();
        req.origin = Some(Url::parse("https://example.test/").unwrap().origin());
        req.cookie = Some("sid=1".into());
        assert_eq!(String::from_utf8(upgrade(&req, "KEY")).unwrap(), format!("GET /chat?a HTTP/1.1\r\nHost: example.test\r\nConnection: Upgrade\r\n\
            Pragma: no-cache\r\nCache-Control: no-cache\r\nUser-Agent: {}\r\nUpgrade: websocket\r\n\
            Origin: https://example.test\r\nSec-WebSocket-Version: 13\r\nAccept-Encoding: gzip, deflate, br, zstd\r\n\
            Accept-Language: en-US,en;q=0.9\r\nCookie: sid=1\r\nSec-WebSocket-Key: KEY\r\n\
            Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\r\n", req.user_agent));

        let accept = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
        let deflate = format!("{accept}\r\nSec-WebSocket-Extensions: permessage-deflate; server_max_window_bits=15");
        // RFC 7692 §7.2.3: "Hello" in one message, in two frames, then as a reference to the first.
        let hello = [0xf2, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        let mut frames = [&[0xc1, 7][..], &hello, &[0x41, 3], &hello[..3], &[0x80, 4], &hello[3..]].concat();
        frames.extend([0xc1, 5, 0xf2, 0x00, 0x11, 0x00, 0x00, 0x81, 1, b'x', 0x88, 2, 3, 232]);
        let (events, sent) = exchange_with(req.clone(), &deflate, &frames, 8);
        let text: Vec<_> = events.iter().filter_map(|event| match event {
            WsEvent::Message(WsMessage::Text(text)) => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(text, ["Hello", "Hello", "Hello", "x"], "{events:?}");
        assert!(sent.starts_with(b"GET /chat?a HTTP/1.1\r\n"));
        let code = |req: &WsHandshakeRequest, fields: &str, frames: &[u8]| match exchange_with(req.clone(), fields, frames, 8).0.last() {
            Some(WsEvent::Closed { code, .. }) => *code,
            other => panic!("{other:?}"),
        };
        let hundred = [0xc1, 6, 0x4a, 0x4c, 0xa4, 0x3d, 0, 0];
        assert_eq!(code(&req, &deflate, &hundred), 1009, "the limit holds for the inflated message");
        assert_eq!(code(&req, &deflate, &[0xc2, 1, 0xff]), 1002, "broken DEFLATE data");
        assert_eq!(code(&req, &deflate, &[0x01, 0, 0xc0, 0]), 1002, "RSV1 on a continuation");
        assert_eq!(code(&req, accept, &[0xc1, 0]), 1002, "RSV1 without the extension");
        assert_eq!(code(&request(), &deflate, &[]), 1006, "an extension nobody offered");
        for bad in ["x-webkit-deflate-frame", "permessage-deflate; server_max_window_bits=16",
            "permessage-deflate; client_no_context_takeover; client_no_context_takeover",
            "permessage-deflate, permessage-deflate", "permessage-deflate; unknown"] {
            assert!(!accepts_deflate(bad), "{bad}");
        }
    }
    #[test]
    fn upgrade_preserves_early_sends_response_cookies_and_peer_close() {
        let head = b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSet-Cookie: a=1; HttpOnly\r\nset-cookie: b=2\r\n\r\n";
        let mut stream = MemoryStream {
            // The peer waits through both blocked writes before sending its Close.
            input: [head.to_vec(), vec![], vec![], vec![0x88, 2, 3, 232]].into(),
            output: Default::default(),
            write_errors: [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut].into(),
            stall_flush: true,
            refuse_close: true,
        };
        let (sender, commands) = mpsc::channel();
        let (events, receiver) = mpsc::sync_channel(4);
        let worker = Worker {
            req: request(), limits: WsLimits::default(), commands, events, aborted: Default::default(),
            buffered: Arc::new(AtomicUsize::new(2)), unread: Default::default(), wake: None,
        };
        for byte in [7, 9] {
            sender.send(WsCmd::Send(WsMessage::Binary(vec![byte]))).unwrap();
        }
        worker.serve(&mut stream, VecDeque::new(), &mut None).unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), WsEvent::Open { set_cookies, .. }
            if set_cookies == ["a=1; HttpOnly", "b=2"]));
        assert!(matches!(receiver.try_recv().unwrap(), WsEvent::Closed {code:1000, was_clean:true, ..}));
        let output = stream.output.lock().unwrap();
        let end = output.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&output[end..], &[0x82, 0x81, 85, 85, 85, 85, 7 ^ 85, 0x82, 0x81, 85, 85, 85, 85, 9 ^ 85]);
        assert_eq!(worker.buffered.load(Ordering::Acquire), 0);
    }
    #[test]
    fn write_resumes_after_read_credit_without_interleaving_frames() {
        const SIZE: usize = 65536;
        const WIRE: usize = SIZE + 14;
        struct Pressure {
            available: usize,
            output: Vec<u8>,
            reads: usize,
            stall_flush: bool,
        }
        impl Write for Pressure {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.available == 0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let n = self.available.min(data.len());
                self.output.extend_from_slice(&data[..n]);
                self.available -= n;
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                if std::mem::take(&mut self.stall_flush) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(())
            }
        }
        impl Read for Pressure {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.available += SIZE;
                self.reads += 1;
                let bytes: &[u8] = match self.reads {
                    1 => {
                        assert_eq!(self.output.len(), SIZE);
                        &[0x89, 1, b'p', 0x81, 1, b'k']
                    }
                    2 => {
                        assert_eq!(self.output.len(), WIRE);
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    3 => &[0x88, 2, 3, 232],
                    _ => return Ok(0),
                };
                buf[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            }
        }
        impl WsStream for Pressure {
            fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> { Ok(()) }
            fn shutdown(&mut self) {}
        }
        let mut stream = Pressure { available: SIZE, output: Vec::new(), reads: 0, stall_flush: true };
        let (sender, commands) = mpsc::channel();
        let (events, receiver) = mpsc::sync_channel(4);
        let mut req = request();
        req.random_bytes = |mask| { mask.copy_from_slice(&[1, 2, 3, 4]); Ok(()) };
        let worker = Worker {
            req, commands, events, aborted: Default::default(), buffered: Arc::new(AtomicUsize::new(2 * SIZE)), unread: Default::default(), wake: None,
            limits: WsLimits { connect_timeout: Duration::from_millis(500), ..Default::default() },
        };
        for byte in [5, 6] {
            sender.send(WsCmd::Send(WsMessage::Binary(vec![byte; SIZE]))).unwrap();
        }
        let closed = worker.exchange(&mut stream, Vec::new(), VecDeque::new(), None).unwrap();
        assert!(matches!(closed, Some(WsEvent::Closed {code:1000, was_clean:true, ..})));
        assert_eq!(receiver.try_recv().unwrap(), WsEvent::Message(WsMessage::Text("k".into())));
        assert_eq!(worker.buffered.load(Ordering::Acquire), 0);
        for (start, byte) in [(0, 5), (WIRE + 7, 6)] {
            let frame = &stream.output[start..start + WIRE];
            assert_eq!(&frame[..14], &[0x82, 0xff, 0, 0, 0, 0, 0, 1, 0, 0, 1, 2, 3, 4]);
            assert!(frame[14..].iter().enumerate().all(|(i, b)| *b == byte ^ [1, 2, 3, 4][i % 4]));
        }
        assert_eq!(&stream.output[WIRE..WIRE + 7], &[0x8a, 0x81, 1, 2, 3, 4, b'p' ^ 1]);
        assert_eq!(&stream.output[2 * WIRE + 7..], &[0x88, 0x82, 1, 2, 3, 4, 3 ^ 1, 232 ^ 2]);
    }

    #[test]
    fn only_a_closing_handshake_times_out_on_a_peer_that_stops_reading() {
        let (_sender, commands) = mpsc::channel();
        let (events, _receiver) = mpsc::sync_channel(4);
        let limits = WsLimits { connect_timeout: Duration::ZERO, ..Default::default() };
        let worker =
            Worker { req: request(), commands, events, aborted: Default::default(), buffered: Default::default(), unread: Default::default(), wake: None, limits };
        let mut stream = MemoryStream {
            input: VecDeque::new(), output: Default::default(), write_errors: [io::ErrorKind::WouldBlock].into(),
            stall_flush: false, refuse_close: false,
        };
        let mut data = Outgoing::new(&worker, 2, vec![1]).unwrap();
        assert!(!data.advance(&worker, &mut stream).unwrap());
        assert!(data.advance(&worker, &mut stream).unwrap());
        let mut close = Outgoing::new(&worker, 8, Vec::new()).unwrap();
        assert_eq!(close.advance(&worker, &mut stream).unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn one_connection_to_a_server_opens_at_a_time() {
        struct Gate(&'static str, mpsc::Sender<&'static str>, Mutex<mpsc::Receiver<()>>);
        impl WsTransport for Gate {
            fn connect(&self, _: &Url, _: Duration) -> Result<Box<dyn WsStream>, WsError> {
                self.1.send(self.0).unwrap();
                let _ = self.2.lock().unwrap().recv_timeout(Duration::from_secs(2));
                Err(io::Error::from(io::ErrorKind::ConnectionRefused).into())
            }
        }
        let (entered, connecting) = mpsc::channel();
        let open = |name, url| {
            let (release, gate) = mpsc::channel();
            let req = WsHandshakeRequest { url: Url::parse(url).unwrap(), ..request() };
            (WsConnection::spawn(Gate(name, entered.clone(), Mutex::new(gate)), req, Default::default(), None).unwrap(), release)
        };
        let next = || connecting.recv_timeout(Duration::from_secs(2)).unwrap();
        let first = open("first", "ws://queue.test/");
        assert_eq!(next(), "first");
        let abandoned = open("abandoned", "ws://queue.test/");
        let second = open("second", "ws://queue.test/");
        let _elsewhere = open("elsewhere", "ws://queue.test:81/");
        assert_eq!(next(), "elsewhere");
        drop(abandoned);
        second.0.send(WsMessage::Binary(vec![0; 3])).unwrap();
        assert_eq!(second.0.buffered_amount(), 3);
        first.1.send(()).unwrap();
        assert_eq!(next(), "second");
    }

    #[test]
    fn client_close_waits_through_timeouts_for_complete_peer_close() {
        let mut stream = MemoryStream {
            input: [vec![], vec![0x89, 1, b'p'], vec![], vec![0x88, 4], vec![], vec![3, 232, b'o', b'k']].into(),
            output: Default::default(), write_errors: VecDeque::new(), stall_flush: false, refuse_close: false,
        };
        let (sender, commands) = mpsc::channel();
        let (events, receiver) = mpsc::sync_channel(4);
        let worker = Worker {
            req: request(), commands, events, aborted: Default::default(), buffered: Default::default(), unread: Default::default(), wake: None,
            limits: WsLimits::default(),
        };
        sender.send(WsCmd::Close { code: Some(1000), reason: String::new() }).unwrap();
        let closed = worker.exchange(&mut stream, Vec::new(), VecDeque::new(), None).unwrap();
        assert_eq!(closed, Some(WsEvent::Closed { code: 1000, reason: "ok".into(), was_clean: true }));
        assert!(receiver.try_recv().is_err());
        assert!(stream.input.is_empty());
        assert_eq!(stream.output.lock().unwrap().as_slice(),
            &[0x88, 0x82, 85, 85, 85, 85, 3 ^ 85, 232 ^ 85, 0x8a, 0x81, 85, 85, 85, 85, b'p' ^ 85]);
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
