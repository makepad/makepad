#![forbid(unsafe_code)]

use crate::timing::{micros, ConnectTiming};
use crate::{h2, H2Profile, Host, HttpProtocol, NetError, NetLimits, NetTiming, Origin, ResponseMetadata, SharedCookieJar, Url};
use crate::h3::{AltSvcTransport, TlsForHost};
pub use crate::h3::PageSocketTransport as ProfiledSocketTransport;
use crate::ws::OpeningQueues;
use crate::stream::{CancelToken, EarlyHints, Frame, IncomingBody, OutgoingBody, StreamHead, StreamRequest, StreamResponse};
use crate::tls_stream::{initiator, timed_out, tls_hello_profile, with_initiator, AddressSpace, BrowserStream, Dial};
use makepad_os_net::tls13::{TlsClientConfig, TlsHelloProfile, TlsSessionCache};
use makepad_compact_str::CompactStr;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

// Keep each HTTP token next to its enum variant. The variants and the table
// have the same declaration order and no explicit discriminants.
macro_rules! http_tokens {
    ($(#[$attr:meta])* $name:ident {
        $($(#[$tag:meta])* $variant:ident => $token:literal,)+
    }) => {
        $(#[$attr])*
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
        pub enum $name {
            $($(#[$tag])* $variant,)+
        }

        impl $name {
            const TOKENS: &'static [(&'static str, Self)] = &[$(($token, Self::$variant),)+];

            pub const fn as_str(self) -> &'static str {
                Self::TOKENS[self as usize].0
            }
        }
    };
}
pub(crate) use http_tokens;

/// Order and repeated fields (especially Set-Cookie) are significant.
/// Values represent HTTP octets as Latin-1.
pub type Headers = Vec<(CompactStr, CompactStr)>;

pub(crate) fn values<'a>(
    headers: &'a [(CompactStr, CompactStr)], name: &'a str,
) -> impl DoubleEndedIterator<Item = &'a str> {
    headers
        .iter()
        .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim_matches([' ', '\t']))
}
/// Joining zero, one or several fields preserves missing vs present-but-empty.
/// A singleton borrows the header directly, including cache selector comparisons.
pub(crate) fn joined_values<'a>(
    headers: &'a [(CompactStr, CompactStr)], name: &'a str, separator: &str,
) -> Option<Cow<'a, str>> {
    let mut parts = values(headers, name);
    let mut joined = Cow::Borrowed(parts.next()?);
    for part in parts {
        let out = joined.to_mut();
        out.push_str(separator);
        out.push_str(part);
    }
    Some(joined)
}
/// Every `Content-Encoding` of a response, joined.
pub(crate) fn content_coding(headers: &Headers) -> Cow<'_, str> {
    joined_values(headers, "content-encoding", ",").unwrap_or_default()
}
pub(crate) fn single<'a>(headers: &'a Headers, name: &'a str) -> Result<Option<&'a str>, NetError> {
    let mut fields = values(headers, name);
    let first = fields.next();
    if fields.next().is_some() {
        return Err(NetError::InvalidHttp("duplicate singleton field"));
    }
    Ok(first)
}
pub(crate) const CREDENTIAL_FIELDS: [&str; 3] = ["authorization", "cookie", "cookie2"];

pub(crate) fn header_name_in(name: &str, names: &[&str]) -> bool {
    names.iter().any(|other| name.eq_ignore_ascii_case(other))
}

pub(crate) fn remove_fields(headers: &mut Headers, names: &[&str]) {
    headers.retain(|(k, _)| !header_name_in(k, names));
}

/// Fields reserved to the HTTP/1 transport and forbidden to Fetch authors.
pub(crate) fn reserved_header(name: &str) -> bool {
    header_name_in(name, &[
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "upgrade",
        "trailer",
        "expect",
        "proxy-connection",
        "te",
    ])
}

/// Adds a field of the network's own, ahead of a closing `Priority`.
pub(crate) fn push_network_field(headers: &mut Headers, name: &str, value: &str) {
    let at = headers.len() - usize::from(headers.last().is_some_and(|(k, _)| k == "Priority"));
    headers.insert(at, (name.into(), value.into()));
}

/// Comma-separated tokens with HTTP whitespace removed. Empty parts
/// are significant in Content-Length. Quoted field lists use header_items.
pub(crate) fn comma_parts(value: &str) -> impl DoubleEndedIterator<Item = &str> {
    value.split(',').map(|s| s.trim_matches([' ', '\t']))
}

/// Parses HTTP `Content-Length` header field(s) per RFC 9112 §6.3 and WHATWG Fetch.
/// Returns `Ok(None)` when absent or when all identical values are non-numeric,
/// `Ok(Some(n))` when all comma-separated values are identical ASCII decimal digits,
/// and `Err(InvalidHttp)` when multiple distinct values conflict (or `ResponseTooLarge` on overflow).
pub fn parse_content_length(headers: &Headers) -> Result<Option<usize>, NetError> {
    let mut parts = values(headers, "content-length").flat_map(comma_parts);
    let Some(first) = parts.next() else {
        return Ok(None);
    };
    if parts.any(|v| v != first) {
        return Err(NetError::InvalidHttp("invalid content length"));
    }
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    first.parse::<usize>().map(Some).map_err(|_| NetError::ResponseTooLarge)
}
pub(crate) fn tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&b)
}
pub(crate) fn token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(tchar)
}

/// True when `name` is a valid HTTP header name / token per RFC 9110 §5.6.2 & WHATWG Fetch §2.2.2.
pub fn is_valid_header_name(name: &str) -> bool {
    token(name)
}

/// True when `s` contains only valid Fetch header-value octets (Latin-1 excluding NUL, LF, CR).
fn valid_value(s: &str) -> bool {
    s.chars().all(|c| {
        let u = c as u32;
        u <= 0xFF && !matches!(u, 0 | 0x0A | 0x0D)
    })
}

/// True when `value` is a valid normalized Fetch §2.2.2 header value:
/// Latin-1 octets excluding NUL/LF/CR and without leading or trailing HTTP tab/space.
pub fn is_valid_header_value(value: &str) -> bool {
    !value.starts_with([' ', '\t']) && !value.ends_with([' ', '\t']) && valid_value(value)
}

/// Normalizes a header value per WHATWG Fetch §2.2.2: strips leading and trailing
/// HTTP whitespace (`\t`, `\n`, `\r`, `' '`) and validates no internal NUL/LF/CR or `> 0xFF`.
pub fn normalize_header_value(value: &str) -> Option<CompactStr> {
    let trimmed = value.trim_matches([' ', '\t', '\r', '\n']);
    valid_value(trimmed).then(|| trimmed.into())
}

/// Splits a list field on commas outside quoted strings.
pub(crate) fn header_items(field: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    field.split(move |c| {
        match (escaped, c) {
            (true, _) => escaped = false,
            (false, '\\') if quoted => escaped = true,
            (false, '"') => quoted = !quoted,
            _ => {}
        }
        c == ',' && !quoted
    })
    .map(|s| s.trim_matches([' ', '\t', '\n', '\r']))
}

/// Splits a combined HTTP header value per WHATWG Fetch §2.2.4 ("get, decode, and split"),
/// splitting on commas outside HTTP quoted strings while preserving quotes/escapes and
/// trimming leading/trailing HTTP whitespace from each element.
pub fn split_header_values(input: &str) -> Vec<String> {
    if input.is_empty() {
        return Vec::new();
    }
    header_items(input).map(str::to_owned).collect()
}

/// True when `headers` carries `X-Content-Type-Options: nosniff` per WHATWG Fetch §2.2.5
/// (the first comma-split element of the combined header values equals `"nosniff"` ASCII-CI).
pub fn has_nosniff(headers: &Headers) -> bool {
    // A quoted first item cannot match, even if its quote spans repeated fields.
    values(headers, "x-content-type-options")
        .next()
        .and_then(|field| header_items(field).next())
        .is_some_and(|item| item.eq_ignore_ascii_case("nosniff"))
}

/// Connection-specific field names forbidden by HTTP/2 and HTTP/3. Names are lowercase.
pub(crate) fn connection_field(name: &str) -> bool {
    matches!(
        name,
        "connection" | "proxy-connection" | "keep-alive" | "upgrade" | "transfer-encoding"
    )
}

/// Each octet is one Latin-1 character, even for a sequence that also forms valid UTF-8.
pub(crate) fn latin1(bytes: &[u8]) -> CompactStr {
    if bytes.is_ascii() {
        return std::str::from_utf8(bytes).expect("ASCII is UTF-8").into();
    }
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// A field name as HTTP/2 and CORS compare it.
pub fn lowercase(name: &str) -> CompactStr {
    if !name.bytes().any(|b| b.is_ascii_uppercase()) {
        return name.into();
    }
    name.chars().map(|c| c.to_ascii_lowercase()).collect()
}

/// Limits for a request head the browser composes. Its own default fields
/// (identity, Accept, Sec-Fetch-*) must fit even under tight response limits;
/// author fields are checked against the strict limits before they get here.
pub(crate) fn request_limits(limits: &NetLimits) -> NetLimits {
    let mut r = limits.clone();
    if r.max_headers > 0 {
        r.max_headers = r.max_headers.max(64);
    }
    if r.max_head_bytes > 0 {
        r.max_head_bytes = r.max_head_bytes.max(16 * 1024);
    }
    r
}
pub(crate) fn check_headers(fields: &Headers, limits: &NetLimits) -> Result<usize, NetError> {
    if fields.len() > limits.max_headers {
        return Err(NetError::HeadersTooLarge);
    }
    let mut size = 2usize;
    if size > limits.max_head_bytes {
        return Err(NetError::HeadersTooLarge);
    }
    for (k, v) in fields {
        if !token(k) || !valid_value(v) {
            return Err(NetError::InvalidHttp("invalid header field"));
        }
        size = size
            .saturating_add(k.len())
            .saturating_add(v.chars().count())
            .saturating_add(4);
        if size > limits.max_head_bytes {
            return Err(NetError::HeadersTooLarge);
        }
    }
    Ok(size)
}

#[derive(Clone, Debug)]
pub struct RawHttpRequest {
    pub method: CompactStr,
    pub url: Url,
    pub headers: Headers,
    pub body: Vec<u8>,
}
impl RawHttpRequest {
    /// RFC 9218 urgency. Omitting `u` (e.g. Chromium's `Priority: i`)
    /// leaves the request at the default urgency.
    pub(crate) fn urgency(&self) -> u8 {
        match values(&self.headers, "priority").flat_map(|v| v.split(','))
            .find_map(|m| m.trim().strip_prefix("u=")).map(str::as_bytes)
        {
            Some([digit @ b'0'..=b'7']) => digit - b'0',
            _ => 3,
        }
    }
}

/// A peer can leave the queue waiting for stream credit. Let more urgent
/// reads go first, preserving order within a tier and across writes.
pub(crate) fn queue_request<T>(
    queue: &mut VecDeque<T>, item: T, request: impl Fn(&T) -> &RawHttpRequest,
) {
    let read = |r: &RawHttpRequest| matches!(r.method.as_str(), "GET" | "HEAD");
    if queue.is_empty() || !read(request(&item)) {
        queue.push_back(item);
        return;
    }
    let urgency = request(&item).urgency();
    let at = queue.iter().rposition(|other| {
        let r = request(other);
        !read(r) || r.urgency() <= urgency
    }).map_or(0, |i| i + 1);
    queue.insert(at, item);
}

#[derive(Clone, Debug)]
pub struct RawHttpResponse {
    pub status: u16,
    /// The reason phrase of the status line: empty over HTTP/2 and HTTP/3, `None` for a
    /// response that did not come off a wire.
    pub status_text: Option<CompactStr>,
    pub headers: Headers,
    pub body: Vec<u8>,
}
impl RawHttpResponse {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            status_text: None,
            headers: Vec::new(),
            body: body.into(),
        }
    }
}

/// Speculative work on an origin. Neither hint sends an HTTP request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConnectionHint { DnsPrefetch, Preconnect }

/// What [`NetworkContext::preconnect`] found or opened. It never sends an HTTP request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreconnectOutcome {
    /// A connection the initiator may use was already open.
    AlreadyWarm,
    WarmedH3,
    WarmedH2,
    WarmedH1,
    /// The origin was already busy connecting or serving; nothing new was opened.
    Skipped,
}

/// Hints go to `http` and `https` origins on allowed ports, never with credentials in the URL.
pub(crate) fn check_hint(url: &Url, cancel: &CancelToken) -> Result<(), NetError> {
    cancel.check()?;
    if !matches!(url.scheme(), "http" | "https") { return Err(NetError::UnsupportedScheme); }
    if crate::is_blocked_port(url) || !url.username().is_empty() || !url.password().is_empty() {
        return Err(NetError::InvalidHttp("invalid connection hint"));
    }
    Ok(())
}

pub trait NetTransport: Send + Sync {
    /// Embedders opt in. A mock, sandbox or intercepted transport must never
    /// start using the system resolver or sockets implicitly.
    fn warm_connection(&self, _url: &Url, _hint: ConnectionHint, _limits: &NetLimits, _cancel: &CancelToken) -> Result<(), NetError> {
        Ok(())
    }

    /// An independent TCP/TLS connector for racing an advertised QUIC
    /// endpoint. A generic transport cannot safely race an application request.
    fn tcp_connector(&self) -> Option<&TcpTransport> { None }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError>;

    /// Legacy transports buffer once. Streaming transports return after the
    /// final head and transfer ownership of the live reader to the caller.
    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        req.buffered(cancel, self)
    }

    fn round_trip_timed(
        &self,
        req: &RawHttpRequest,
        limits: &NetLimits,
    ) -> Result<(RawHttpResponse, NetTiming), NetError> {
        let t0 = Instant::now();
        let res = self.round_trip(req, limits)?;
        let total_us = t0.elapsed().as_micros().min(u32::MAX as u128) as u32;
        let timing = NetTiming {
            ttfb_us: total_us,
            total_us,
            transfer_bytes: res.body.len(),
            ..NetTiming::default()
        };
        Ok((res, timing))
    }

    /// A buffered exchange tied to its owner's lifetime. Socket transports can
    /// interrupt an in-flight read without changing Fetch's caching or codings.
    fn round_trip_cancellable(
        &self, req: &RawHttpRequest, limits: &NetLimits, cancel: &CancelToken,
    ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        cancel.check()?;
        let answer = self.round_trip_with_metadata(req, limits);
        cancel.check()?;
        answer
    }

    /// Includes the actual peer address when the transport knows it.
    fn round_trip_with_metadata(
        &self, req: &RawHttpRequest, limits: &NetLimits,
    ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        let (res, timing) = self.round_trip_timed(req, limits)?;
        Ok((res, ResponseMetadata { timing, peer_ip: None }))
    }

    /// Like `round_trip_with_metadata`, also reporting each nonempty slice of the body on the
    /// calling thread, after transfer framing and before content decoding or Fetch
    /// policy checks. A later error can still invalidate a partially observed body.
    /// Transports without incremental delivery report the completed body once.
    fn round_trip_streaming(
        &self, req: &RawHttpRequest, limits: &NetLimits, on_chunk: &mut dyn FnMut(&[u8]),
    ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        let (res, meta) = self.round_trip_with_metadata(req, limits)?;
        if !res.body.is_empty() { on_chunk(&res.body); }
        Ok((res, meta))
    }
}

// The public trait starts with a plain response for legacy transports. Our
// measured transports project the other way, from the exchange that already
// knows its timing. Keep unmeasured socket requests on their clock-free path.
macro_rules! measured_methods {
    (timing) => {
        fn round_trip_timed(
            &self, req: &RawHttpRequest, limits: &NetLimits,
        ) -> Result<(RawHttpResponse, NetTiming), NetError> {
            self.round_trip_with_metadata(req, limits).map(|(res, meta)| (res, meta.timing))
        }
    };
    // A recorder or replay needs the chunk stream even for a buffered call.
    (from_chunks) => {
        $crate::http::measured_methods!(timing);

        fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
            self.round_trip_with_metadata(req, limits).map(|(res, _)| res)
        }

        fn round_trip_with_metadata(
            &self, req: &RawHttpRequest, limits: &NetLimits,
        ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
            self.round_trip_streaming(req, limits, &mut |_| {})
        }
    };
    ($this:ident => $transport:expr) => {
        $crate::http::measured_methods!(timing);

        fn round_trip_with_metadata(
            &$this, req: &RawHttpRequest, limits: &NetLimits,
        ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
            $transport.timed(req, limits, None, None)
        }

        fn round_trip_cancellable(
            &$this, req: &RawHttpRequest, limits: &NetLimits, cancel: &CancelToken,
        ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
            cancel.check()?;
            let result = $transport.timed(req, limits, None, Some(cancel));
            cancel.check()?;
            result
        }

        fn round_trip_streaming(
            &$this, req: &RawHttpRequest, limits: &NetLimits, on_chunk: &mut dyn FnMut(&[u8]),
        ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
            $transport.timed(req, limits, Some(on_chunk), None)
        }
    };
}
pub(crate) use measured_methods;

/// Mock routes are reusable. Every exchange, including OPTIONS and redirect hops,
/// is recorded in the order seen by the transport.
#[derive(Default)]
pub struct MockTransport {
    routes: HashMap<(String, String), RawHttpResponse>,
    requests: Mutex<Vec<RawHttpRequest>>,
}
impl MockTransport {
    pub fn insert(&mut self, method: &str, url: &Url, response: RawHttpResponse) {
        self.routes
            .insert((method.into(), url.without_fragment()), response);
    }
    pub fn requests(&self) -> Vec<RawHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}
impl NetTransport for MockTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        check_headers(&req.headers, &request_limits(limits))?;
        self.requests.lock().unwrap().push(req.clone());
        let res = self
            .routes
            .get(&(req.method.to_string(), req.url.without_fragment()))
            .ok_or(NetError::NoMockRoute)?;
        check_headers(&res.headers, limits)?;
        if res.body.len() > limits.max_body_bytes {
            return Err(NetError::ResponseTooLarge);
        }
        Ok(res.clone())
    }
}

enum Fresh {
    Http1(H1Conn),
    Http2(h2::Client),
    /// A live session of another origin that answers for this one too.
    Coalesced(h2::Client),
}
struct H1Conn {
    id: u64,
    peer_ip: std::net::IpAddr,
    profile: H2Profile,
    tls_version: u16,
    tls_cipher: u16,
    stream: BufReader<BrowserStream>,
}
/// Only requests actually waiting for this ALPN handshake observe a
/// rejection. A later request always gets a fresh chance to connect.
struct Negotiation {
    timeout: Duration,
    /// The address space the dial was admitted for. Its connection can answer
    /// that space and any further from the user.
    admit: AddressSpace,
    failure: OnceLock<NetError>,
}

/// An origin's connections, whoever asked for them. A connection serves the
/// [`AddressSpace`] of its authenticated peer and every space closer to the
/// user: a page of the public internet never reuses one into the local network.
#[derive(Default)]
struct HostPool {
    busy: usize,
    negotiating: Option<Arc<Negotiation>>,
    /// Multiplexed sessions by the address space of their peer.
    h2: [Option<h2::Client>; 3],
    idle: Vec<(Instant, H1Conn)>,
}

impl HostPool {
    /// The live session `space` may use, the furthest peer first.
    fn shared(&self, space: AddressSpace) -> Option<&h2::Client> {
        self.h2[space as usize..].iter().rev().flatten().find(|client| client.accepting())
    }

    /// The newest idle connection `space` may use.
    fn reusable(&self, space: AddressSpace) -> Option<usize> {
        self.idle.iter().rposition(|(t, conn)| t.elapsed() < KEEP_ALIVE && AddressSpace::of(conn.peer_ip) >= space)
    }

    fn unused(&self) -> bool {
        self.busy == 0 && self.idle.is_empty() && self.h2.iter().all(Option::is_none)
    }
}

/// Which connections the running request may use: those its initiator may reach.
fn asking_space() -> AddressSpace {
    initiator().unwrap_or(AddressSpace::Local)
}
#[derive(Default)]
struct Hosts {
    pools: HashMap<Origin, HostPool>,
    /// Origins a shared session refused with `421`: they get connections of their own.
    direct: HashSet<Origin>,
    swept: Option<Instant>,
}

#[derive(Default)]
struct Pool {
    hosts: Mutex<Hosts>,
    available: Condvar,
}
struct Lease {
    pool: Arc<Pool>,
    origin: Origin,
    negotiating: Option<Arc<Negotiation>>,
    reusable: Option<H1Conn>,
}
enum Route {
    Shared(h2::Client),
    Exclusive(Lease, H1Conn, bool),
}

const KEEP_ALIVE: Duration = Duration::from_secs(60);

impl Pool {
    /// A single ALPN negotiation per fresh origin. All callers, including pull
    /// readers, see the shared session as soon as the preface is on the wire.
    fn acquire(
        self: &Arc<Self>, origin: Origin, https: bool, timeout: Duration,
        connect: impl FnOnce(Option<&mut ConnectTiming>) -> Result<Fresh, NetError>,
        timing: Option<&mut NetTiming>, cancel: Option<&CancelToken>,
    ) -> Result<Route, NetError> {
        let _wake = cancel.map(|token| {
            let pool = self.clone();
            token.on_cancel(move || {
                drop(pool.hosts.lock().unwrap());
                pool.available.notify_all();
            })
        });
        let space = asking_space();
        let mut hosts = self.hosts.lock().unwrap();
        // Sweep idle origins periodically, not on each resource of a large page.
        if hosts.swept.is_none_or(|t| t.elapsed() >= KEEP_ALIVE) {
            hosts.swept = Some(Instant::now());
            hosts.pools.retain(|_, host| {
                host.idle.retain(|(t, _)| t.elapsed() < KEEP_ALIVE);
                host.h2.iter_mut().for_each(|slot| if slot.as_ref().is_some_and(|c| !c.accepting()) { *slot = None });
                !host.unused()
            });
        }
        let mut waiting = None;
        let (mut lease, idle) = loop {
            if let Some(token) = cancel { token.check()?; }
            let host = hosts.pools.entry(origin.clone()).or_default();
            if let Some(client) = host.shared(space) {
                if let Some(timing) = timing { timing.set_connect(ConnectTiming::default(), true); }
                return Ok(Route::Shared(client.clone()));
            }
            host.h2.iter_mut().for_each(|slot| if slot.as_ref().is_some_and(|c| !c.accepting()) { *slot = None });
            if let Some(active) = host.negotiating.clone() {
                let left = timeout.saturating_sub(waiting.get_or_insert_with(Instant::now).elapsed());
                if left.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "origin negotiation timed out").into()); }
                hosts = self.available.wait_timeout(hosts, left).unwrap().0;
                if let Some(token) = cancel { token.check()?; }
                // A dial admitted closer to the user than this request is no
                // answer for it: wait for its end, then look at the pool again.
                if let Some(error) = active.failure.get().filter(|_| active.admit >= space) {
                    // A shorter caller's timeout cannot decide our request.
                    if !matches!(error, NetError::Io(e) if e.kind() == io::ErrorKind::TimedOut && timeout > active.timeout) {
                        return Err(error.for_observer());
                    }
                }
                continue;
            }
            if host.busy < 6 {
                host.idle.retain(|(t, _)| t.elapsed() < KEEP_ALIVE);
                let reusable = host.reusable(space);
                let negotiating = (https && host.busy == 0 && reusable.is_none())
                    .then(|| Arc::new(Negotiation { timeout, admit: space, failure: OnceLock::new() }));
                host.negotiating = negotiating.clone();
                host.busy += 1;
                break (Lease { pool: self.clone(), origin, negotiating, reusable: None }, reusable.map(|i| host.idle.remove(i).1));
            }
            hosts = self.available.wait(hosts).unwrap();
        };
        drop(hosts);
        drop(_wake);
        let reused = idle.is_some();
        let mut dial = ConnectTiming::default();
        let fresh = match idle {
            Some(conn) => Fresh::Http1(conn),
            None => connect(timing.is_some().then_some(&mut dial)).inspect_err(|error| {
                let Some(active) = &lease.negotiating else { return };
                // Cancellation and local address policy belong to the caller.
                if cancel.is_some_and(CancelToken::is_cancelled) { return; }
                if let NetError::Io(e) = error {
                    if !matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::PermissionDenied) {
                        let _ = active.failure.set(error.for_observer());
                    }
                }
            })?,
        };
        let reused = reused || matches!(fresh, Fresh::Coalesced(_));
        if let Some(timing) = timing { timing.set_connect(dial, reused); }
        match fresh {
            Fresh::Http2(client) | Fresh::Coalesced(client) => {
                lease.publish(Some(client.clone()));
                Ok(Route::Shared(client))
            }
            Fresh::Http1(conn) => {
                if !reused { lease.publish(None); }
                Ok(Route::Exclusive(lease, conn, reused))
            }
        }
    }

    /// A live session of another origin that may answer for `url` as well (RFC 9113 §9.1.1): its
    /// peer's verified certificate names the host, and is at an address the host resolves to
    /// and the running initiator may reach. A redirect to `www.` then costs no handshake.
    fn coalesced(&self, url: &Url, host: &str, timeout: Duration, cancel: Option<&CancelToken>) -> Option<h2::Client> {
        let (origin, port) = (url.origin(), url.effective_port()?);
        let sessions: Vec<h2::Client> = {
            let hosts = self.hosts.lock().unwrap();
            if hosts.direct.contains(&origin) { return None; }
            hosts.pools.iter().filter(|(other, _)| matches!(other, Origin::Tuple { scheme, port: p, .. } if scheme == "https" && *p == port))
                .flat_map(|(_, pool)| pool.h2.iter().flatten()).filter(|client| client.accepting()).cloned().collect()
        };
        let now = u64::try_from(makepad_civil_time::now_secs()).ok()?;
        let mut sessions = sessions.into_iter().filter(|client| client.vouches_for(host, now)).peekable();
        sessions.peek()?;
        let until = Instant::now().checked_add(timeout);
        let addrs = crate::tls_stream::lookup_until(host, port, until, cancel).and_then(crate::tls_stream::admit).ok()?;
        sessions.find(|client| addrs.iter().any(|addr| addr.ip().to_canonical() == client.peer_ip().to_canonical()))
    }

    /// Keeps `url`'s origin off sessions of others from now on: `client`, one of them, refused it
    /// with `421`, so the request may be sent again on a connection of its own (RFC 9110 §15.5.20).
    fn misdirected(&self, url: &Url, client: &h2::Client) {
        let (origin, mut hosts) = (url.origin(), self.hosts.lock().unwrap());
        if let Some(host) = hosts.pools.get_mut(&origin) {
            host.h2.iter_mut().for_each(|slot| if slot.as_ref().is_some_and(|c| c.conn_id() == client.conn_id()) { *slot = None });
        }
        hosts.direct.insert(origin);
    }

    fn round_trip(
        self: &Arc<Self>, req: &RawHttpRequest, limits: &NetLimits,
        connect: impl Fn() -> Result<Fresh, NetError>,
    ) -> Result<RawHttpResponse, NetError> {
        self.round_trip_timed(req, limits, |_| connect(), None, None, None)
    }

    /// One round trip through the pool. With `metadata` it also reports the phases: a fresh
    /// connection's DNS, TCP and TLS from `connect`, zero and `connection_reused` for a pooled
    /// HTTP/1.1 connection or a shared HTTP/2 session. Without it no clock is read here.
    fn round_trip_timed(
        self: &Arc<Self>, req: &RawHttpRequest, limits: &NetLimits,
        connect: impl Fn(Option<&mut ConnectTiming>) -> Result<Fresh, NetError>,
        mut metadata: Option<&mut ResponseMetadata>,
        mut on_chunk: Option<&mut dyn FnMut(&[u8])>, cancel: Option<&CancelToken>,
    ) -> Result<RawHttpResponse, NetError> {
        let started = metadata.is_some().then(Instant::now);
        let finish = |metadata: Option<&mut ResponseMetadata>| {
            if let (Some(meta), Some(started)) = (metadata, started) {
                meta.timing.total_us = micros(started.elapsed());
            }
        };
        let https = match req.url.scheme() {
            "http" => false,
            "https" => true,
            _ => return Err(NetError::UnsupportedScheme),
        };
        validate_request(req, &request_limits(limits))?;
        let mut retried = false;
        loop {
            let timing = metadata.as_deref_mut().map(|meta| &mut meta.timing);
            let client = match self.acquire(req.url.origin(), https, limits.connect_timeout, &connect, timing, cancel)? {
                Route::Shared(client) => client,
                Route::Exclusive(mut lease, mut conn, reused) => {
                    let head = request_head(req, limits, conn.profile, Some(req.body.len()))?;
                    let timing = metadata.as_deref_mut().map(|meta| {
                        meta.peer_ip = Some(conn.peer_ip);
                        meta.timing.conn_id = conn.id;
                        meta.timing.tls_version = conn.tls_version;
                        meta.timing.tls_cipher = conn.tls_cipher;
                        &mut meta.timing
                    });
                    let mut delivered = false;
                    let observe = |bytes: &[u8]| {
                        if let Some(callback) = &mut on_chunk {
                            delivered = true;
                            callback(bytes);
                        }
                    };
                    let interrupt = cancel.map(|c| conn.interrupt(c)).transpose()?;
                    match exchange(&mut conn.stream, req, &head, limits, timing, observe) {
                        Ok((res, keep)) => {
                            if keep && conn.stream.buffer().is_empty() && interrupt.is_none_or(Interrupt::disarm)
                                && !cancel.is_some_and(CancelToken::is_cancelled) {
                                lease.reusable = Some(conn);
                            }
                            finish(metadata);
                            return Ok(res);
                        }
                        Err(NetError::Io(err)) if reused && !retried && !delivered && stale_connection(&req.method, &err) => {
                            retried = true;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
            };
            match client.round_trip_timed(req, limits, metadata.as_deref_mut(), &mut on_chunk, cancel) {
                Ok(response) => {
                    if client.refuses(&req.url, response.status) { self.misdirected(&req.url, &client); }
                    finish(metadata);
                    return Ok(response);
                }
                Err(h2::Failure::Error(err)) => return Err(err),
                Err(h2::Failure::Misdirected) => self.misdirected(&req.url, &client),
                Err(h2::Failure::Unprocessed) if retried =>
                    return Err(NetError::InvalidHttp("HTTP/2 peer declined stream after retry")),
                Err(h2::Failure::Unprocessed) => {
                    client.retire();
                    retried = true;
                }
            }
        }
    }
}
impl Lease {
    fn publish(&mut self, client: Option<h2::Client>) {
        let mut hosts = self.pool.hosts.lock().unwrap();
        let host = hosts.pools.get_mut(&self.origin).unwrap();
        if self.negotiating.take().is_some() { host.negotiating = None; }
        if let Some(client) = client {
            let space = AddressSpace::of(client.peer_ip());
            host.h2[space as usize] = Some(client);
        }
        self.pool.available.notify_all();
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut hosts = self.pool.hosts.lock().unwrap();
        let host = hosts.pools.get_mut(&self.origin).unwrap();
        host.busy -= 1;
        if self.negotiating.is_some() { host.negotiating = None; }
        if let Some(stream) = self.reusable.take() {
            host.idle.push((Instant::now(), stream));
        }
        if host.unused() {
            hosts.pools.remove(&self.origin);
        }
        self.pool.available.notify_all();
    }
}

/// The connections, TLS sessions and alternative services of one browsing context. Contexts share
/// none of them, so a site cannot recognise a user of one in another by what it reuses.
///
/// A fetch client with its own cookies has one to itself; clients that share a cookie jar share
/// one. The socket transports hold no connections of their own: they use the context of the
/// client that runs them, and outside of any client that of their thread.
#[derive(Default)]
pub struct NetworkContext {
    /// By wire profile. Inside, each connection is kept by the [`AddressSpace`] of its
    /// authenticated peer: a navigation and its page's subresources share one, while a
    /// connection into the local network never answers a page of the public one.
    stacks: [OnceLock<AltSvcTransport<TcpTransport>>; 2],
    /// For connections outside the pools, those of WebSockets.
    pub(crate) tickets: Arc<TlsSessionCache>,
    pub(crate) predictor: Arc<crate::predictor::NetworkPredictor>,
    /// The WebSockets that open.
    pub(crate) opening: Mutex<OpeningQueues>,
}

thread_local! {
    static CONTEXT: RefCell<Option<Arc<NetworkContext>>> = const { RefCell::new(None) };
}

impl NetworkContext {
    /// The context of everything that shares `cookies`, which ends with the last client in it.
    pub fn of(cookies: &Arc<SharedCookieJar>) -> Arc<Self> {
        /// Finds the owners' contexts and keeps none of them.
        static INDEX: Mutex<Vec<(Weak<SharedCookieJar>, Weak<NetworkContext>)>> = Mutex::new(Vec::new());
        let mut index = INDEX.lock().unwrap_or_else(PoisonError::into_inner);
        index.retain(|(_, context)| context.strong_count() != 0);
        let known = index.iter().find(|(jar, _)| std::ptr::eq(jar.as_ptr(), Arc::as_ptr(cookies)));
        if let Some(context) = known.and_then(|(_, context)| context.upgrade()) { return context; }
        let context = Arc::<Self>::default();
        index.push((Arc::downgrade(cookies), Arc::downgrade(&context)));
        context
    }

    /// Runs `f`, whose socket transports on this thread use the connections of `self`.
    pub fn enter<R>(self: &Arc<Self>, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<Arc<NetworkContext>>);
        impl Drop for Restore {
            fn drop(&mut self) { CONTEXT.set(self.0.take()); }
        }
        let _restore = Restore(CONTEXT.replace(Some(self.clone())));
        f()
    }

    /// Scope Web PKI resumption to the active top-level site in this context.
    pub fn with_top_site<R>(self: &Arc<Self>, site: Arc<crate::origin::SchemefulSite>, f: impl FnOnce() -> R) -> R {
        crate::tls_stream::with_site(self.tickets.clone(), site, f)
    }

    /// Like [`Self::with_top_site`], unless the running code already chose a partition. Without
    /// a site, Web PKI connections resume nothing.
    pub(crate) fn within_site<R>(&self, site: Option<Arc<crate::origin::SchemefulSite>>, f: impl FnOnce() -> R) -> R {
        match site.filter(|_| !crate::tls_stream::ticket_scoped()) {
            Some(site) => crate::tls_stream::with_site(self.tickets.clone(), site, f),
            None => f(),
        }
    }

    pub(crate) fn current() -> Arc<Self> {
        CONTEXT.with_borrow_mut(|context| context.get_or_insert_default().clone())
    }

    /// Where this context's sites took their subresources from.
    pub fn predictor(&self) -> &crate::predictor::NetworkPredictor { &self.predictor }

    /// Forgets the resumption tickets of `host` and the names under it, and what the predictor
    /// learned of them. Open connections stay: they carry nothing a server could set.
    pub fn forget_host(&self, host: &str) {
        self.tickets.retain(|session| !crate::predictor::within(&session.host, host));
        self.predictor.forget_host(host);
    }

    /// Forgets every resumption ticket, HTTP/3 route and prediction.
    pub fn forget_all(&self) {
        self.tickets.retain(|_| false);
        self.predictor.clear();
        self.clear_alternatives(None);
    }

    pub(crate) fn stack(&self, profile: H2Profile) -> &AltSvcTransport<TcpTransport> {
        self.stacks[profile as usize].get_or_init(|| {
            AltSvcTransport::new(TcpTransport::default().with_h2_profile(profile)).with_tls_profile(tls_hello_profile(profile))
        })
    }

    pub(crate) fn stream(&self, profile: H2Profile, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        self.stack(profile).round_trip_stream(req, cancel)
    }

    /// Whether a connection to `origin` that content of `space` may use is open and idle or
    /// multiplexing: an HTTP/3 or HTTP/2 session, or an idle HTTP/1.1 connection. A lock and a
    /// look, never I/O.
    pub fn has_warm_connection(&self, origin: &Origin, profile: H2Profile, space: AddressSpace) -> bool {
        let stack = self.stack(profile);
        stack.h3_warm(origin, space) || stack.inner.warm(origin, space).is_some()
    }

    /// Opens a connection to `url`'s origin for a request yet to come: DNS, TCP and TLS with ALPN
    /// (the HTTP/2 preface and SETTINGS when the server picks `h2`), or QUIC when the origin has
    /// a live `h3` alternative, raced against TCP as a request would be. No HTTP request, path,
    /// cookie or referrer leaves. `admit` is the address space of what asks, held to Private
    /// Network Access like any request of it; `top_site` picks the TLS resumption partition.
    /// A failure or cancellation leaves the pool as it was.
    pub fn preconnect(
        &self, url: &Url, profile: H2Profile, admit: AddressSpace, top_site: Option<Arc<crate::origin::SchemefulSite>>,
        timeout: Duration, cancel: &CancelToken,
    ) -> Result<PreconnectOutcome, NetError> {
        check_hint(url, cancel)?;
        let origin = url.origin();
        if self.has_warm_connection(&origin, profile, admit) { return Ok(PreconnectOutcome::AlreadyWarm); }
        let stack = self.stack(profile);
        let limits = NetLimits { connect_timeout: timeout, ..NetLimits::default() };
        self.within_site(top_site, || with_initiator(admit, || stack.warm_connection(url, ConnectionHint::Preconnect, &limits, cancel)))?;
        Ok(if stack.h3_warm(&origin, admit) {
            PreconnectOutcome::WarmedH3
        } else {
            match stack.inner.warm(&origin, admit) {
                Some(HttpProtocol::Http2) => PreconnectOutcome::WarmedH2,
                Some(_) => PreconnectOutcome::WarmedH1,
                None => PreconnectOutcome::Skipped,
            }
        })
    }

    /// Resolves `url`'s host into the shared short-lived DNS cache, and checks that content of
    /// `admit` may reach one of its addresses. Nothing is connected.
    pub fn dns_prefetch(&self, url: &Url, admit: AddressSpace, timeout: Duration, cancel: &CancelToken) -> Result<(), NetError> {
        let limits = NetLimits { connect_timeout: timeout, ..NetLimits::default() };
        with_initiator(admit, || self.stack(H2Profile::Safari).inner.warm_connection(url, ConnectionHint::DnsPrefetch, &limits, cancel))
    }
}

/// The browser's network transport: HTTP/1.1 and HTTP/2 over TCP, upgraded to HTTP/3 for
/// origins that advertise it in `Alt-Svc`, with a fall back to TCP when QUIC fails. Its
/// connections are those of the running [`NetworkContext`].
#[derive(Default)]
pub struct SocketTransport;
impl NetTransport for SocketTransport {
    fn warm_connection(&self, url: &Url, hint: ConnectionHint, limits: &NetLimits, cancel: &CancelToken) -> Result<(), NetError> {
        NetworkContext::current().stack(H2Profile::Safari).warm_connection(url, hint, limits, cancel)
    }

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        NetworkContext::current().stream(H2Profile::Safari, req, cancel)
    }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        NetworkContext::current().stack(H2Profile::Safari).round_trip(req, limits)
    }

    measured_methods!(self => NetworkContext::current().stack(H2Profile::Safari));
}

/// HTTP/1.1 and HTTP/2 over TCP and pure-Rust TLS 1.3 (`BrowserStream`), with a per-origin
/// connection pool. `https` origins are verified against the Web PKI unless `with_tls` says how.
#[derive(Default)]
pub struct TcpTransport {
    h2_profile: Option<H2Profile>,
    pool: Arc<Pool>,
    tls: Option<TlsForHost>,
    tickets: Arc<TlsSessionCache>,
}
impl TcpTransport {
    /// Takes each `https` host's TLS client config (its verification) from `tls`.
    pub fn with_tls(tls: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> Self {
        Self { tls: Some(Box::new(tls)), ..Self::default() }
    }

    /// TCP serves `origin` for `space` now, or is already busy serving it over HTTP/1.1.
    pub(crate) fn ready(&self, origin: &Origin, space: AddressSpace) -> bool {
        self.pool.hosts.lock().unwrap().pools.get(origin).is_some_and(|host| {
            host.shared(space).is_some() || host.busy > 0 && host.negotiating.is_none() || host.reusable(space).is_some()
        })
    }

    /// The protocol of a connection `space` may use that is open and waiting: a live HTTP/2
    /// session or an idle HTTP/1.1 connection. A lock and a look, never I/O.
    pub(crate) fn warm(&self, origin: &Origin, space: AddressSpace) -> Option<HttpProtocol> {
        let hosts = self.pool.hosts.lock().unwrap();
        let host = hosts.pools.get(origin)?;
        if host.shared(space).is_some() { return Some(HttpProtocol::Http2); }
        host.reusable(space).map(|_| HttpProtocol::Http11)
    }

    /// Negotiate only. No HTTP request (especially no POST) is sent until the race has a winner.
    pub(crate) fn preconnect(&self, url: &Url, limits: &NetLimits, cancel: &CancelToken) -> Result<Option<ConnectTiming>, NetError> {
        let mut timing = NetTiming::default();
        let route = self.pool.acquire(url.origin(), url.scheme() == "https", limits.connect_timeout,
            |dial| self.connect(url, limits, dial, Some(cancel)), Some(&mut timing), Some(cancel))?;
        if let Route::Exclusive(mut lease, conn, _) = route { lease.reusable = Some(conn); }
        cancel.check()?;
        Ok((!timing.connection_reused).then_some(ConnectTiming { dns_us: timing.dns_us, tcp_us: timing.tcp_us, tls_us: timing.tls_us }))
    }

    /// Selects both the TLS hello and HTTP/2 settings, including for pinned hosts.
    /// By default a custom TLS config chooses the profile for both layers.
    pub fn with_h2_profile(mut self, profile: H2Profile) -> Self {
        if Some(profile) != self.h2_profile {
            self.pool = Arc::default();
            self.h2_profile = Some(profile);
        }
        self
    }

    fn timed(
        &self, req: &RawHttpRequest, limits: &NetLimits, on_chunk: Option<&mut dyn FnMut(&[u8])>, cancel: Option<&CancelToken>,
    ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        let mut meta = ResponseMetadata::default();
        let connect = |timing: Option<&mut ConnectTiming>| self.connect(&req.url, limits, timing, cancel);
        let res = self.pool.round_trip_timed(req, limits, connect, Some(&mut meta), on_chunk, cancel)?;
        Ok((res, meta))
    }

    fn connect(&self, url: &Url, limits: &NetLimits, timing: Option<&mut ConnectTiming>, cancel: Option<&CancelToken>) -> Result<Fresh, NetError> {
        // Names the Web PKI alone vouches for; a custom config or a pin says nothing of other hosts.
        let web_pki = match url.host() {
            Some(Host::Domain(host)) if url.scheme() == "https" && self.tls.is_none() && !crate::tls_stream::is_loopback_host(host) => Some(host),
            _ => None,
        };
        if let Some(client) = web_pki.and_then(|host| self.pool.coalesced(url, host, limits.connect_timeout, cancel)) {
            return Ok(Fresh::Coalesced(client));
        }
        let (socket, profile) = self.dial(url, &ALPN, limits, timing, cancel)?;
        let leaf = web_pki.and_then(|host| Some((host, socket.peer_leaf()?.to_vec())));
        let fresh = match (profile, socket.negotiated_alpn()) {
            (H2Profile::Chromium, Some(b"h2")) => Fresh::Http2(h2::Client::start_with_profile(socket, profile, limits.max_head_bytes)?),
            _ => negotiated(socket, profile)?,
        };
        Ok(match (fresh, leaf) {
            (Fresh::Http2(client), Some((host, leaf))) => Fresh::Http2(client.verified(host, leaf)),
            (fresh, _) => fresh,
        })
    }

    /// A connection on which every single read and write waits for progress as long as `limits` allows.
    fn dial(
        &self, url: &Url, protocols: &[&[u8]], limits: &NetLimits, timing: Option<&mut ConnectTiming>,
        cancel: Option<&CancelToken>,
    ) -> Result<(BrowserStream, H2Profile), NetError> {
        let host = match url.host().ok_or(NetError::InvalidHttp("missing host"))? {
            Host::Ipv6(addr) => addr.to_string(),
            h => h.to_string(),
        };
        let port = url.effective_port().ok_or(NetError::UnsupportedScheme)?;
        let dial = Dial { host: &host, port, timeout: limits.connect_timeout, tickets: &self.tickets, timing, cancel };
        let mut profile = self.h2_profile.unwrap_or_default();
        let socket = match (url.scheme() == "https", &self.tls) {
            (true, None) => dial.https(protocols, tls_hello_profile(profile))?,
            (true, Some(tls)) => {
                let mut cfg = tls(&host);
                if self.h2_profile.is_some() {
                    cfg.hello_profile = tls_hello_profile(profile);
                } else if cfg.hello_profile == TlsHelloProfile::Chromium {
                    profile = H2Profile::Chromium;
                }
                if cfg.hello_profile == TlsHelloProfile::Chromium {
                    crate::tls_stream::apply_browser_tls_compress(&mut cfg);
                }
                cfg.alpn = protocols.iter().map(|p| p.to_vec()).collect();
                dial.tls(cfg)?
            }
            (false, _) => dial.plain()?,
        };
        socket.set_read_timeout(Some(limits.idle_progress_timeout))?;
        socket.set_write_timeout(Some(limits.idle_progress_timeout))?;
        Ok((socket, profile))
    }
}

struct Interrupt {
    socket: Arc<std::net::TcpStream>,
    shutdown: Arc<dyn Fn() + Send + Sync>,
}

impl Interrupt {
    // Drop the registration first. A concurrent callback may still hold the
    // socket, in which case the connection must not answer another request.
    fn disarm(self) -> bool {
        drop(self.shutdown);
        Arc::strong_count(&self.socket) == 1
    }
}

impl H1Conn {
    fn interrupt(&self, cancel: &CancelToken) -> Result<Interrupt, NetError> {
        let socket = Arc::new(self.stream.get_ref().try_clone_tcp()?);
        let abort = socket.clone();
        let shutdown = cancel.on_cancel(move || { let _ = abort.shutdown(std::net::Shutdown::Both); });
        Ok(Interrupt { socket, shutdown })
    }

    fn pull(
        mut self, mut lease: Option<Lease>, req: &RawHttpRequest, upload: OutgoingBody, limits: &NetLimits,
        window: usize, cancel: CancelToken, timing: &mut NetTiming, hints: Option<&EarlyHints>,
    ) -> Result<StreamResponse, NetError> {
        let interrupt = self.interrupt(&cancel)?;
        let length = match &upload {
            OutgoingBody::Bytes(bytes) => Some(bytes.len()),
            OutgoingBody::Stream(_) => None,
        };
        let request = request_head(req, limits, self.profile, length)?;
        let sent_at = Instant::now();
        let sent = send_upload(self.stream.get_mut(), &request, upload, &cancel);
        cancel.check()?;
        sent?;
        let parsed = timely_head(&mut self.stream, req, limits, hints);
        cancel.check()?;
        let ParsedHead { mut head, mut body, keep, version } = parsed?;
        head.peer_ip = Some(self.peer_ip);
        timing.conn_id = self.id;
        timing.tls_version = self.tls_version;
        timing.tls_cipher = self.tls_cipher;
        timing.ttfb_us = micros(sent_at.elapsed());
        timing.protocol = if version == 11 { HttpProtocol::Http11 } else { HttpProtocol::Http10 };
        timing.transfer_bytes = limits.max_head_bytes.saturating_sub(body.room);
        let release = move |conn: H1Conn, interrupt: Interrupt, cancel: &CancelToken, lease: &mut Option<Lease>| {
            if keep && conn.stream.buffer().is_empty() && interrupt.disarm() && !cancel.is_cancelled() {
                if let Some(lease) = lease { lease.reusable = Some(conn); }
            }
        };
        // Redirect, preflight and 304 responses may be dropped at the head.
        // No read is needed to return a correctly framed empty response.
        if matches!(body.framing, Framing::Fixed(0)) {
            release(self, interrupt, &cancel, &mut lease);
            return Ok(StreamResponse { head, body: IncomingBody::new(cancel, || Ok(Frame::End(Vec::new()))) });
        }
        let mut connection = Some((self, interrupt));
        let abort = cancel.clone();
        let body = IncomingBody::new(cancel, move || {
            let reader = &mut connection.as_mut().unwrap().0.stream;
            match body.next_size(reader, usize::MAX, window) {
                Ok(0) => {
                    let (conn, interrupt) = connection.take().unwrap();
                    release(conn, interrupt, &abort, &mut lease);
                    Ok(Frame::End(std::mem::take(&mut body.trailers)))
                }
                Ok(n) => {
                    let bytes = Arc::from(&reader.buffer()[..n]);
                    reader.consume(n);
                    Ok(Frame::Data(bytes))
                }
                Err(NetError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => Err(NetError::PrematureEof),
                Err(error) => Err(stalled(error)),
            }
        });
        Ok(StreamResponse { head, body })
    }
}

impl NetTransport for TcpTransport {
    fn warm_connection(&self, url: &Url, hint: ConnectionHint, limits: &NetLimits, cancel: &CancelToken) -> Result<(), NetError> {
        check_hint(url, cancel)?;
        if self.ready(&url.origin(), asking_space()) { return Ok(()); }
        match hint {
            ConnectionHint::DnsPrefetch => {
                if let Some(Host::Domain(host)) = url.host() {
                    let until = Instant::now().checked_add(limits.connect_timeout);
                    let port = url.effective_port().ok_or(NetError::UnsupportedScheme)?;
                    crate::tls_stream::admit(crate::tls_stream::lookup_until(host, port, until, Some(cancel))?)?;
                }
            }
            ConnectionHint::Preconnect => { self.preconnect(url, limits, cancel)?; }
        }
        Ok(())
    }

    fn tcp_connector(&self) -> Option<&TcpTransport> { Some(self) }

    fn round_trip_stream(&self, mut req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        cancel.check()?;
        let start = Instant::now();
        let hints = req.on_early_hints.take();
        let hints = hints.as_ref();
        let (mut req, upload, limits, window) = req.split()?;
        if !matches!(req.url.scheme(), "http" | "https") { return Err(NetError::UnsupportedScheme); }
        validate_request(&req, &request_limits(&limits))?;
        let mut timing = NetTiming::default();
        let finish = |mut response: StreamResponse, mut timing: NetTiming| {
            timing.total_us = micros(start.elapsed());
            response.body = response.body.with_timing(timing);
            Ok(response)
        };
        let OutgoingBody::Bytes(bytes) = upload else {
            // A one-shot upload needs socket backpressure independent of other streams.
            let mut dial = ConnectTiming::default();
            let connected = self.dial(&req.url, &[b"http/1.1"], &limits, Some(&mut dial), Some(&cancel));
            cancel.check()?;
            let (socket, profile) = connected?;
            let Fresh::Http1(conn) = negotiated(socket, profile)? else { return Err(NetError::InvalidHttp("expected HTTP/1.1")) };
            timing.set_connect(dial, false);
            return finish(conn.pull(None, &req, upload, &limits, window, cancel, &mut timing, hints)?, timing);
        };
        let https = req.url.scheme() == "https";
        let mut retried = false;
        loop {
            let route = self.pool.acquire(req.url.origin(), https, limits.connect_timeout,
                |dial| self.connect(&req.url, &limits, dial, Some(&cancel)), Some(&mut timing), Some(&cancel));
            cancel.check()?;
            match route? {
                Route::Shared(client) => {
                    if req.body.is_empty() { req.body = bytes.to_vec(); }
                    match client.round_trip_stream(&req, &limits, window, cancel.clone(), &mut timing, hints) {
                        Ok(response) => return finish(response, timing),
                        Err(h2::Failure::Error(err)) => return Err(err),
                        Err(h2::Failure::Misdirected) => {
                            self.pool.misdirected(&req.url, &client);
                            continue;
                        }
                        Err(h2::Failure::Unprocessed) if retried =>
                            return Err(NetError::InvalidHttp("HTTP/2 peer declined stream after retry")),
                        Err(h2::Failure::Unprocessed) => client.retire(),
                    }
                }
                Route::Exclusive(lease, conn, reused) => {
                    let answer = conn.pull(Some(lease), &req, OutgoingBody::Bytes(bytes.clone()), &limits, window, cancel.clone(), &mut timing, hints);
                    match answer {
                        Ok(response) => return finish(response, timing),
                        Err(NetError::Io(err)) if reused && !retried && stale_connection(&req.method, &err) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            retried = true;
        }
    }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.pool.round_trip(req, limits, || self.connect(&req.url, limits, None, None))
    }

    measured_methods!(self => self);
}
fn stale_connection(method: &str, err: &io::Error) -> bool {
    matches!(method, "GET" | "HEAD") && matches!(err.kind(), io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::UnexpectedEof)
}

fn send_upload(socket: &mut BrowserStream, head: &[u8], upload: OutgoingBody, cancel: &CancelToken) -> Result<(), NetError> {
    match upload {
        OutgoingBody::Bytes(bytes) => {
            socket.write_all(head)?;
            socket.write_all(&bytes)?;
            socket.flush()?;
            Ok(())
        }
        OutgoingBody::Stream(mut body) => {
            let upload = body.cancel_token();
            let token = upload.clone();
            let _abort = cancel.on_cancel(move || token.cancel());
            let tcp = socket.try_clone_tcp()?;
            let _shutdown = upload.on_cancel(move || { let _ = tcp.shutdown(std::net::Shutdown::Both); });
            let mut send = || -> Result<(), NetError> {
                upload.check()?;
                socket.write_all(head)?;
                while let Some(bytes) = body.next_chunk()? {
                    write!(socket, "{:x}\r\n", bytes.len())?;
                    socket.write_all(&bytes)?;
                    socket.write_all(b"\r\n")?;
                }
                socket.write_all(b"0\r\n\r\n")?;
                socket.flush()?;
                Ok(())
            };
            let result = send();
            upload.check()?;
            result
        }
    }
}

const ALPN: [&[u8]; 2] = [b"h2", b"http/1.1"];
fn negotiated(socket: BrowserStream, profile: H2Profile) -> Result<Fresh, NetError> {
    match socket.negotiated_alpn() {
        Some(b"h2") => Ok(Fresh::Http2(h2::Client::start(socket)?)),
        None | Some(b"http/1.1") => {
            let (tls_version, tls_cipher) = socket.tls_info();
            let peer_ip = socket.peer_ip()?;
            Ok(Fresh::Http1(H1Conn { id: crate::diag::next_conn_id(), peer_ip, profile, tls_version, tls_cipher, stream: BufReader::new(socket) }))
        },
        _ => Err(NetError::InvalidHttp("unsupported TLS application protocol")),
    }
}
pub(crate) fn validate_request(req: &RawHttpRequest, limits: &NetLimits) -> Result<(), NetError> {
    if !token(&req.method) {
        return Err(NetError::InvalidHttp("invalid method"));
    }
    check_headers(&req.headers, limits)?;
    check_target(&req.url, limits)
}

pub(crate) fn check_target(url: &Url, limits: &NetLimits) -> Result<(), NetError> {
    let len = url.path().len().saturating_add(url.query().map_or(0, str::len));
    if len > limits.max_head_bytes {
        return Err(NetError::HeadersTooLarge);
    }
    Ok(())
}

/// The HTTP authority excludes user information. The URL parser already
/// removed a default port, and Host supplies the brackets for IPv6.
pub(crate) fn authority(url: &Url) -> Option<impl fmt::Display + '_> {
    let host = url.host()?;
    Some(fmt::from_fn(move |f| match url.port() {
        Some(port) => write!(f, "{host}:{port}"),
        None => write!(f, "{host}"),
    }))
}

fn request_head(req: &RawHttpRequest, limits: &NetLimits, profile: H2Profile, length: Option<usize>) -> Result<Vec<u8>, NetError> {
    let limits = &request_limits(limits);
    let chromium = profile == H2Profile::Chromium;
    let host = authority(&req.url).ok_or(NetError::InvalidHttp("missing HTTP host"))?;
    let fields: usize = req.headers.iter().map(|(name, value)| name.len() + value.len() + 4).sum();
    let mut head = Vec::with_capacity(256 + fields);
    write!(head, "{} {} HTTP/1.1\r\nHost: {host}\r\n", req.method, req.url.target())?;
    let mut count = 1;
    if chromium {
        head.extend_from_slice(b"Connection: keep-alive\r\n");
        count += 1;
    }
    match length {
        Some(0) if !matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") => {}
        Some(n) => {
            write!(head, "Content-Length: {n}\r\n")?;
            count += 1;
        }
        None => {
            head.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
            count += 1;
        }
    }
    // Chrome signals its own priority on HTTP/2 and HTTP/3 only.
    let headers = match req.headers.split_last() {
        Some(((name, _), rest)) if chromium && name == "Priority" => rest,
        _ => &req.headers,
    };
    if count + headers.len() > limits.max_headers {
        return Err(NetError::HeadersTooLarge);
    }
    for (name, value) in headers {
        if reserved_header(name) {
            return Err(NetError::InvalidHttp("reserved request header"));
        }
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        head.extend(value.chars().map(|c| c as u8));
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    if head.len() > limits.max_head_bytes {
        return Err(NetError::HeadersTooLarge);
    }
    Ok(head)
}
/// Reads the next line, without its terminator, into `bytes` and says whether it ended in CRLF. A response
/// head may end its lines with a bare LF (RFC 9112 §2.2). Chunk framing requires CRLF.
fn line(reader: &mut impl BufRead, bytes: &mut Vec<u8>, room: &mut usize, require_crlf: bool) -> Result<bool, NetError> {
    bytes.clear();
    loop {
        let data = reader.fill_buf()?;
        if data.is_empty() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        let lf = data.iter().position(|&b| b == b'\n');
        let n = lf.map_or(data.len(), |i| i + 1);
        *room = room.checked_sub(n).ok_or(NetError::HeadersTooLarge)?;
        bytes.extend_from_slice(&data[..n]);
        reader.consume(n);
        if lf.is_some() {
            let crlf = bytes.ends_with(b"\r\n");
            if require_crlf && !crlf {
                return Err(NetError::InvalidHttp("missing CRLF"));
            }
            bytes.truncate(bytes.len() - if crlf { 2 } else { 1 });
            return Ok(crlf);
        }
    }
}

/// The fields of a head or trailer section, and whether the connection ended it: with `eof_ends`
/// a close after a whole field line ends the section, as browsers accept over plain HTTP.
/// `status_crlf` is how a status line before them ended. A field line among CRLFs may end in a bare
/// LF, but a CR in a head of bare LFs is a network error, and so is a blank line that ends in
/// another way than the line before it: such a head has no agreed end.
fn fields(reader: &mut impl BufRead, room: &mut usize, count: &mut usize, eof_ends: bool,
    status_crlf: Option<bool>) -> Result<(Headers, bool), NetError> {
    let mut headers = Vec::new();
    let mut bytes = Vec::new();
    let mut last = status_crlf;
    loop {
        if eof_ends && reader.fill_buf()?.is_empty() {
            return Ok((headers, true));
        }
        let crlf = line(reader, &mut bytes, room, false)?;
        if crlf && status_crlf == Some(false) || bytes.is_empty() && last.is_some_and(|last| last != crlf) {
            return Err(NetError::InvalidHttp("mixed line endings"));
        }
        last = Some(crlf);
        if bytes.is_empty() {
            return Ok((headers, false));
        }
        *count = count.checked_sub(1).ok_or(NetError::HeadersTooLarge)?;
        let sep = bytes
            .iter()
            .position(|&b| b == b':')
            .ok_or(NetError::InvalidHttp("missing field colon"))?;
        let key = std::str::from_utf8(&bytes[..sep])
            .map_err(|_| NetError::InvalidHttp("invalid field name"))?;
        let mut val = &bytes[sep + 1..];
        while let [b' ' | b'\t', rest @ ..] | [rest @ .., b' ' | b'\t'] = val {
            val = rest;
        }
        let val = latin1(val);
        if !token(key) || !valid_value(&val) {
            return Err(NetError::InvalidHttp("malformed field"));
        }
        headers.push((key.into(), val));
    }
}
fn exchange(
    reader: &mut BufReader<BrowserStream>,
    req: &RawHttpRequest,
    head: &[u8],
    limits: &NetLimits,
    timing: Option<&mut NetTiming>,
    mut on_chunk: impl FnMut(&[u8]),
) -> Result<(RawHttpResponse, bool), NetError> {
    let sent = timing.is_some().then(Instant::now);
    reader.get_mut().write_all(head)?;
    reader.get_mut().write_all(&req.body)?;
    reader.get_mut().flush()?;
    let ParsedHead { head, mut body, keep, version } = timely_head(reader, req, limits, None)?;
    let head_at = sent.map(|_| Instant::now());
    let mut response = RawHttpResponse { status: head.status, status_text: head.status_text, headers: head.headers, body: Vec::new() };
    loop {
        match body.next_size(reader, limits.max_body_bytes - response.body.len(), usize::MAX) {
            Ok(0) => break,
            Ok(n) => {
                let bytes = &reader.buffer()[..n];
                response.body.extend_from_slice(bytes);
                on_chunk(bytes);
                reader.consume(n);
            }
            Err(NetError::Io(e)) if matches!(body.framing, Framing::Fixed(_)) && e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(NetError::Truncated(Box::new(response)));
            }
            Err(error) => return Err(stalled(error)),
        }
    }
    if let (Some(timing), Some(sent), Some(head_at)) = (timing, sent, head_at) {
        timing.ttfb_us = micros(head_at.duration_since(sent));
        timing.download_us = micros(head_at.elapsed());
        timing.protocol = if version == 11 { HttpProtocol::Http11 } else { HttpProtocol::Http10 };
        timing.transfer_bytes = limits.max_head_bytes.saturating_sub(body.room) + response.body.len();
    }
    Ok((response, keep))
}

struct ParsedHead {
    head: StreamHead,
    body: H1Body,
    keep: bool,
    version: u8,
}

enum Framing {
    Fixed(usize),
    Chunked { left: usize, terminator: bool },
    Close,
}

struct H1Body {
    framing: Framing,
    line_limit: usize,
    room: usize,
    count: usize,
    /// The chunk size line being read.
    line: Vec<u8>,
    trailers: Headers,
}

/// The response head, all of which has `header_timeout` to arrive. The body after it may take as
/// long as it likes, if it never pauses for more than `idle_progress_timeout`.
fn timely_head(
    reader: &mut BufReader<BrowserStream>, req: &RawHttpRequest, limits: &NetLimits, hints: Option<&EarlyHints>,
) -> Result<ParsedHead, NetError> {
    reader.get_ref().set_deadline(Instant::now().checked_add(limits.header_timeout));
    let head = response_head(reader, req, limits, hints);
    reader.get_ref().set_deadline(None);
    reader.get_ref().set_read_timeout(Some(limits.idle_progress_timeout))?;
    head.map_err(|error| too_late(error, "no response head in time"))
}

fn stalled(error: NetError) -> NetError {
    too_late(error, "the response stalled")
}

fn too_late(error: NetError, what: &'static str) -> NetError {
    match error {
        NetError::Io(e) => timed_out(e, what).into(),
        other => other,
    }
}

/// Interim responses share the head's byte and field budget, so no number of them outgrows it.
fn response_head(
    reader: &mut BufReader<BrowserStream>, req: &RawHttpRequest, limits: &NetLimits, hints: Option<&EarlyHints>,
) -> Result<ParsedHead, NetError> {
    let mut room = limits.max_head_bytes;
    let mut count = limits.max_headers;
    // A truncated head over TLS stays an error: a close there is not authenticated.
    let eof_ends = req.url.scheme() == "http";
    let mut bytes = Vec::new();
    let (version, status, status_text, headers, truncated) = loop {
        let crlf = line(reader, &mut bytes, &mut room, false)?;
        let mut parts = bytes.splitn(3, |&b| b == b' ');
        let version = match parts.next() {
            Some(b"HTTP/1.1") => 11,
            Some(b"HTTP/1.0") => 10,
            _ => return Err(NetError::InvalidHttp("invalid HTTP version")),
        };
        let code = parts.next().ok_or(NetError::InvalidHttp("missing status"))?;
        // Up to three digits, any value, as browsers read them.
        if !(1..=3).contains(&code.len()) || !code.iter().all(u8::is_ascii_digit) {
            return Err(NetError::InvalidHttp("invalid status"));
        }
        let status: u16 = std::str::from_utf8(code).unwrap().parse().unwrap();
        if status == 101 {
            return Err(NetError::InvalidHttp("unsupported status"));
        }
        // RFC 9112 §4: a reason phrase holds no control bytes.
        let reason = parts.next().unwrap_or_default();
        if reason.iter().any(|&b| matches!(b, 0 | b'\r')) {
            return Err(NetError::InvalidHttp("invalid reason phrase"));
        }
        let status_text = latin1(reason);
        let (headers, truncated) = fields(reader, &mut room, &mut count, eof_ends, Some(crlf))?;
        if !(100..200).contains(&status) {
            break (version, status, status_text, headers, truncated);
        }
        if let (103, Some(hints)) = (status, hints) { hints(&headers); }
    };
    let has_token = |name| {
        values(&headers, "connection").flat_map(comma_parts).any(|v| v.eq_ignore_ascii_case(name))
    };
    let mut keep = !truncated && !has_token("close") && (version == 11 || has_token("keep-alive"));
    let mut framing = Framing::Fixed(0);
    if status == 204
        && (values(&headers, "transfer-encoding").next().is_some()
            || values(&headers, "content-length").next().is_some())
    {
        keep = false;
    }
    // A preflight is decided by its head. A body that has not arrived ends the connection instead.
    let ignored = !matches!(status, 204 | 304) && is_preflight(req) && !match parse_content_length(&headers)? {
        Some(n) => n <= reader.buffer().len(),
        None => reader.buffer().ends_with(b"0\r\n\r\n"),
    };
    if ignored {
        keep = false;
    } else if req.method != "HEAD" && !matches!(status, 204 | 304) {
        let mut transfer = values(&headers, "transfer-encoding").rev().peekable();
        if transfer.peek().is_some() {
            let mut codings = transfer.flat_map(|v| comma_parts(v).rev()).filter(|s| !s.is_empty());
            let chunked = codings.next().is_some_and(|t| t.eq_ignore_ascii_case("chunked"))
                && codings.all(|t| t.eq_ignore_ascii_case("identity"));
            if !chunked || version != 11 || values(&headers, "content-length").next().is_some() {
                return Err(NetError::InvalidHttp("invalid transfer framing"));
            }
            framing = Framing::Chunked { left: 0, terminator: false };
        } else if let Some(n) = parse_content_length(&headers)? {
            framing = Framing::Fixed(n);
        } else {
            keep = false;
            framing = Framing::Close;
        }
    }
    Ok(ParsedHead {
        head: StreamHead { status, status_text: Some(status_text), headers, peer_ip: None },
        body: H1Body { framing, line_limit: limits.max_head_bytes, room, count, line: Vec::new(), trailers: Vec::new() },
        keep, version,
    })
}

pub(crate) fn is_preflight(req: &RawHttpRequest) -> bool {
    req.method == "OPTIONS" && values(&req.headers, "access-control-request-method").next().is_some()
}
impl H1Body {
    /// Returns a nonempty prefix of the reader's buffer, or zero at clean EOF.
    /// The caller consumes that prefix before its next pull.
    fn next_size(&mut self, reader: &mut BufReader<BrowserStream>, budget: usize, window: usize) -> Result<usize, NetError> {
        let remaining = match &mut self.framing {
            Framing::Fixed(0) => return Ok(0),
            Framing::Fixed(left) => Some(left),
            Framing::Close => None,
            Framing::Chunked { left, terminator } => {
                if *left == 0 {
                    if *terminator {
                        let mut crlf = [0; 2];
                        reader.read_exact(&mut crlf)?;
                        if crlf != *b"\r\n" { return Err(NetError::InvalidHttp("invalid chunk terminator")); }
                    }
                    let mut line_room = self.line_limit;
                    line(reader, &mut self.line, &mut line_room, true)?;
                    // RFC 9112 §7.1.1: BWS may precede a chunk extension.
                    let mut hex = self.line.split(|&b| b == b';').next().unwrap();
                    while let [rest @ .., b' ' | b'\t'] = hex { hex = rest; }
                    if hex.is_empty() || !hex.iter().all(u8::is_ascii_hexdigit) {
                        return Err(NetError::InvalidHttp("invalid chunk size"));
                    }
                    *left = usize::from_str_radix(std::str::from_utf8(hex).unwrap(), 16)
                        .map_err(|_| NetError::ResponseTooLarge)?;
                    if *left == 0 {
                        self.trailers = fields(reader, &mut self.room, &mut self.count, false, None)?.0;
                        return Ok(0);
                    }
                    *terminator = true;
                }
                Some(left)
            }
        };
        if remaining.as_deref().is_some_and(|&n| n > budget) { return Err(NetError::ResponseTooLarge); }
        let available = loop {
            match reader.fill_buf() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => break result?.len().min(window),
            }
        };
        if let Some(left) = remaining {
            if available == 0 { return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()); }
            let size = available.min(*left);
            *left -= size;
            Ok(size)
        } else if available > budget {
            Err(NetError::ResponseTooLarge)
        } else {
            Ok(available)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
