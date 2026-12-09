#![forbid(unsafe_code)]

use crate::timing::{micros, ConnectTiming};
use crate::{h2, H2Profile, Host, HttpProtocol, NetError, NetLimits, NetTiming, Origin, Url};
use crate::h3::TlsForHost;
use crate::tls_stream::BrowserStream;
use makepad_os_net::tls13::TlsClientConfig;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Order and repeated fields (especially Set-Cookie) are significant.
/// Values represent HTTP octets as Latin-1.
pub type Headers = Vec<(String, String)>;

pub(crate) fn values<'a>(headers: &'a Headers, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .iter()
        .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim_matches([' ', '\t']))
}
pub(crate) fn single<'a>(headers: &'a Headers, name: &'a str) -> Result<Option<&'a str>, NetError> {
    let mut fields = values(headers, name);
    let first = fields.next();
    if fields.next().is_some() {
        return Err(NetError::InvalidHttp("duplicate singleton field"));
    }
    Ok(first)
}
pub(crate) fn remove(headers: &mut Headers, name: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
}

/// Parses HTTP `Content-Length` header field(s) per RFC 9112 §6.3 and WHATWG Fetch.
/// Returns `Ok(None)` when absent or when all identical values are non-numeric,
/// `Ok(Some(n))` when all comma-separated values are identical ASCII decimal digits,
/// and `Err(InvalidHttp)` when multiple distinct values conflict (or `ResponseTooLarge` on overflow).
pub fn parse_content_length(headers: &Headers) -> Result<Option<usize>, NetError> {
    let mut parts = values(headers, "content-length")
        .flat_map(|v| v.split(','))
        .map(|s| s.trim_matches([' ', '\t']));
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
pub(crate) fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&b))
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
pub fn normalize_header_value(value: &str) -> Option<String> {
    let trimmed = value.trim_matches([' ', '\t', '\r', '\n']);
    valid_value(trimmed).then(|| trimmed.to_owned())
}

/// Splits a combined HTTP header value per WHATWG Fetch §2.2.4 ("get, decode, and split"),
/// splitting on commas outside HTTP quoted strings while preserving quotes/escapes and
/// trimming leading/trailing HTTP whitespace from each element.
pub fn split_header_values(input: &str) -> Vec<String> {
    let is_ws = |b: u8| matches!(b, b'\t' | b'\n' | b'\r' | b' ');
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    let mut item = String::new();
    while pos < bytes.len() {
        while pos < bytes.len() && is_ws(bytes[pos]) {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] != b',' {
            if bytes[pos] == b'"' {
                item.push('"');
                pos += 1;
                while pos < bytes.len() {
                    let b = bytes[pos];
                    if b == b'\\' {
                        item.push('\\');
                        pos += 1;
                        if pos < bytes.len() {
                            let ch = input[pos..].chars().next().unwrap();
                            item.push(ch);
                            pos += ch.len_utf8();
                        }
                    } else if b == b'"' {
                        item.push('"');
                        pos += 1;
                        break;
                    } else {
                        let ch = input[pos..].chars().next().unwrap();
                        item.push(ch);
                        pos += ch.len_utf8();
                    }
                }
            } else {
                let start = pos;
                while pos < bytes.len() && bytes[pos] != b',' && bytes[pos] != b'"' {
                    pos += 1;
                }
                item.push_str(&input[start..pos]);
            }
        }
        let trimmed = item.trim_end_matches(|c: char| matches!(c, '\t' | '\n' | '\r' | ' '));
        out.push(trimmed.to_owned());
        item.clear();
        if pos >= bytes.len() {
            break;
        }
        pos += 1; // skip ','
        if pos == bytes.len() {
            out.push(String::new());
            break;
        }
    }
    out
}

/// True when `headers` carries `X-Content-Type-Options: nosniff` per WHATWG Fetch §2.2.5
/// (the first comma-split element of the combined header values equals `"nosniff"` ASCII-CI).
pub fn has_nosniff(headers: &Headers) -> bool {
    let mut combined = String::new();
    let mut any = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("x-content-type-options") {
            if any {
                combined.push_str(", ");
            }
            combined.push_str(v.trim_matches([' ', '\t']));
            any = true;
        }
    }
    if !any {
        return false;
    }
    split_header_values(&combined)
        .first()
        .is_some_and(|v| v.eq_ignore_ascii_case("nosniff"))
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
    pub method: String,
    pub url: Url,
    pub headers: Headers,
    pub body: Vec<u8>,
}
#[derive(Clone, Debug)]
pub struct RawHttpResponse {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
}
impl RawHttpResponse {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }
}
pub trait NetTransport: Send + Sync {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError>;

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
}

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
            .get(&(req.method.clone(), req.url.without_fragment()))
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
}
struct H1Conn {
    id: u64,
    tls_version: u16,
    tls_cipher: u16,
    stream: BufReader<BrowserStream>,
}
#[derive(Default)]
struct HostPool {
    busy: usize,
    negotiating: bool,
    h2: Option<h2::Client>,
    idle: Vec<(Instant, H1Conn)>,
}
#[derive(Default)]
struct Pool {
    hosts: Mutex<HashMap<Origin, HostPool>>,
    available: Condvar,
}
struct Lease<'a> {
    pool: &'a Pool,
    origin: Origin,
    negotiating: bool,
    reusable: Option<H1Conn>,
}
enum Route<'a> {
    Shared(h2::Client),
    Exclusive(Lease<'a>, Option<H1Conn>),
}
impl Pool {
    fn acquire(&self, origin: Origin, https: bool) -> Route<'_> {
        let mut hosts = self.hosts.lock().unwrap();
        hosts.retain(|_, host| {
            host.idle.retain(|(t, _)| t.elapsed() < Duration::from_secs(60));
            host.busy > 0 || !host.idle.is_empty() || host.h2.as_ref().is_some_and(h2::Client::accepting)
        });
        loop {
            let host = hosts.entry(origin.clone()).or_default();
            if let Some(client) = host.h2.as_ref().filter(|c| c.accepting()) {
                return Route::Shared(client.clone());
            }
            host.h2 = None;
            if !host.negotiating && host.busy < 6 {
                // Only the first HTTPS fetch negotiates while its siblings wait. Once
                // an HTTP/1 connection is in use, its siblings may dial in parallel.
                let negotiating = https && host.busy == 0 && host.idle.is_empty();
                host.negotiating = negotiating;
                host.busy += 1;
                return Route::Exclusive(
                    Lease { pool: self, origin, negotiating, reusable: None },
                    host.idle.pop().map(|(_, socket)| socket),
                );
            }
            hosts = self.available.wait(hosts).unwrap();
        }
    }

    fn round_trip(
        &self, req: &RawHttpRequest, limits: &NetLimits,
        connect: impl Fn() -> Result<Fresh, NetError>,
    ) -> Result<RawHttpResponse, NetError> {
        self.round_trip_timed(req, limits, |_| connect(), None)
    }

    /// One round trip through the pool. With `timing` it also reports the phases: a fresh
    /// connection's DNS, TCP and TLS from `connect`, zero and `connection_reused` for a pooled
    /// HTTP/1.1 connection or a shared HTTP/2 session. Without it no clock is read here.
    fn round_trip_timed(
        &self, req: &RawHttpRequest, limits: &NetLimits,
        connect: impl Fn(Option<&mut ConnectTiming>) -> Result<Fresh, NetError>,
        mut timing: Option<&mut NetTiming>,
    ) -> Result<RawHttpResponse, NetError> {
        let started = timing.is_some().then(Instant::now);
        let finish = |timing: Option<&mut NetTiming>| {
            if let (Some(timing), Some(started)) = (timing, started) {
                timing.total_us = micros(started.elapsed());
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
            let client = match self.acquire(req.url.origin(), https) {
                Route::Shared(client) => {
                    if let Some(timing) = timing.as_deref_mut() {
                        timing.set_connect(ConnectTiming::default(), true);
                    }
                    client
                }
                Route::Exclusive(mut lease, idle) => {
                    let reused = idle.is_some();
                    let mut dial = ConnectTiming::default();
                    let fresh = match idle {
                        Some(conn) => Fresh::Http1(conn),
                        None => connect(timing.is_some().then_some(&mut dial))?,
                    };
                    if let Some(timing) = timing.as_deref_mut() {
                        timing.set_connect(dial, reused);
                    }
                    match fresh {
                        Fresh::Http2(client) => {
                            lease.publish(Some(client.clone()));
                            client
                        }
                        Fresh::Http1(mut conn) => {
                            if !reused {
                                lease.publish(None);
                            }
                            let head = request_head(req, limits)?;
                            if let Some(t) = timing.as_deref_mut() {
                                t.conn_id = conn.id;
                                t.tls_version = conn.tls_version;
                                t.tls_cipher = conn.tls_cipher;
                            }
                            match exchange(&mut conn.stream, req, &head, limits, timing.as_deref_mut()) {
                                Ok((res, keep)) => {
                                    if keep && conn.stream.buffer().is_empty() {
                                        lease.reusable = Some(conn);
                                    }
                                    finish(timing);
                                    return Ok(res);
                                }
                                Err(NetError::Io(err)) if reused && !retried
                                    && matches!(req.method.as_str(), "GET" | "HEAD")
                                    && matches!(err.kind(), io::ErrorKind::BrokenPipe
                                        | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                                        | io::ErrorKind::UnexpectedEof) => {
                                    retried = true;
                                    continue;
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    }
                }
            };
            match client.round_trip_timed(req, limits, timing.as_deref_mut()) {
                Ok(response) => {
                    finish(timing);
                    return Ok(response);
                }
                Err(h2::Failure::Error(err)) => return Err(err),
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
impl Lease<'_> {
    fn publish(&mut self, client: Option<h2::Client>) {
        let mut hosts = self.pool.hosts.lock().unwrap();
        let host = hosts.get_mut(&self.origin).unwrap();
        if self.negotiating {
            self.negotiating = false;
            host.negotiating = false;
        }
        if client.is_some() {
            host.h2 = client;
        }
        self.pool.available.notify_all();
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut hosts = self.pool.hosts.lock().unwrap();
        let host = hosts.get_mut(&self.origin).unwrap();
        host.busy -= 1;
        if self.negotiating {
            host.negotiating = false;
        }
        if let Some(stream) = self.reusable.take() {
            host.idle.push((Instant::now(), stream));
        }
        if host.idle.is_empty() && host.busy == 0 && host.h2.is_none() {
            hosts.remove(&self.origin);
        }
        self.pool.available.notify_all();
    }
}

/// The browser's network transport: HTTP/1.1 and HTTP/2 over TCP, upgraded to HTTP/3 for
/// origins that advertise it in `Alt-Svc`, with a fall back to TCP when QUIC fails.
#[derive(Default)]
pub struct SocketTransport;
impl NetTransport for SocketTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        socket_transport(H2Profile::Safari).round_trip(req, limits)
    }

    fn round_trip_timed(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        socket_transport(H2Profile::Safari).round_trip_timed(req, limits)
    }
}
pub struct ProfiledSocketTransport(pub H2Profile);

impl NetTransport for ProfiledSocketTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        socket_transport(self.0).round_trip(req, limits)
    }

    fn round_trip_timed(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        socket_transport(self.0).round_trip_timed(req, limits)
    }
}

fn socket_transport(profile: H2Profile) -> &'static crate::h3::AltSvcTransport<TcpTransport> {
    static ALT: OnceLock<crate::h3::AltSvcTransport<TcpTransport>> = OnceLock::new();
    static CHROMIUM: OnceLock<crate::h3::AltSvcTransport<TcpTransport>> = OnceLock::new();
    let pool = match profile {
        H2Profile::Safari => &ALT,
        H2Profile::Chromium => &CHROMIUM,
    };
    pool.get_or_init(|| {
        crate::h3::AltSvcTransport::new(TcpTransport::default().with_h2_profile(profile))
            .with_tls_profile(crate::tls_stream::tls_hello_profile(profile))
    })
}
/// HTTP/1.1 and HTTP/2 over TCP and pure-Rust TLS 1.3 (`BrowserStream`), with a per-origin
/// connection pool. `https` origins are verified against the Web PKI unless `with_tls` says how.
#[derive(Default)]
pub struct TcpTransport {
    h2_profile: H2Profile,
    pool: Pool,
    tls: Option<TlsForHost>,
}
impl TcpTransport {
    /// Takes each `https` host's TLS client config (its verification) from `tls`; ALPN is
    /// always `h2`, `http/1.1`.
    pub fn with_tls(tls: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> Self {
        Self { tls: Some(Box::new(tls)), ..Self::default() }
    }

    pub fn with_h2_profile(mut self, profile: H2Profile) -> Self {
        if profile != self.h2_profile {
            self.pool = Pool::default();
            self.h2_profile = profile;
        }
        self
    }
}
impl NetTransport for TcpTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.pool.round_trip(req, limits, || connect(&req.url, self.tls.as_ref(), self.h2_profile, None))
    }

    fn round_trip_timed(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        let mut timing = NetTiming::default();
        let connect = |dial: Option<&mut ConnectTiming>| connect(&req.url, self.tls.as_ref(), self.h2_profile, dial);
        let res = self.pool.round_trip_timed(req, limits, connect, Some(&mut timing))?;
        Ok((res, timing))
    }
}
const ALPN: [&[u8]; 2] = [b"h2", b"http/1.1"];
fn connect(url: &Url, tls: Option<&TlsForHost>, profile: H2Profile, timing: Option<&mut ConnectTiming>) -> Result<Fresh, NetError> {
    let host = match url.host().ok_or(NetError::InvalidHttp("missing host"))? {
        Host::Ipv6(addr) => addr.to_string(),
        h => h.to_string(),
    };
    let port = url.effective_port().ok_or(NetError::UnsupportedScheme)?;
    let timeout = Duration::from_secs(30);
    let socket = match (url.scheme() == "https", tls) {
        (true, None) => BrowserStream::connect_https_profiled_timed(
            &host, port, &ALPN, crate::tls_stream::tls_hello_profile(profile), timeout, timing,
        )?,
        (true, Some(tls)) => {
            let mut cfg = tls(&host);
            cfg.alpn = ALPN.iter().map(|p| p.to_vec()).collect();
            BrowserStream::connect_tls_timed(&host, port, cfg, timeout, timing)?
        }
        (false, _) => BrowserStream::connect_plain_timed(&host, port, timeout, timing)?,
    };
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    match (profile, socket.negotiated_alpn()) {
        (H2Profile::Chromium, Some(b"h2")) => Ok(Fresh::Http2(h2::Client::start_with_profile(socket, profile)?)),
        _ => negotiated(socket),
    }
}
fn negotiated(socket: BrowserStream) -> Result<Fresh, NetError> {
    match socket.negotiated_alpn() {
        Some(b"h2") => Ok(Fresh::Http2(h2::Client::start(socket)?)),
        None | Some(b"http/1.1") => {
            let (tls_version, tls_cipher) = socket.tls_info();
            Ok(Fresh::Http1(H1Conn { id: crate::diag::next_conn_id(), tls_version, tls_cipher, stream: BufReader::new(socket) }))
        },
        _ => Err(NetError::InvalidHttp("unsupported TLS application protocol")),
    }
}
pub(crate) fn validate_request(req: &RawHttpRequest, limits: &NetLimits) -> Result<(), NetError> {
    if !token(&req.method) {
        return Err(NetError::InvalidHttp("invalid method"));
    }
    check_headers(&req.headers, limits)?;
    if req
        .url
        .path()
        .len()
        .saturating_add(req.url.query().map_or(0, str::len))
        > limits.max_head_bytes
    {
        return Err(NetError::HeadersTooLarge);
    }
    Ok(())
}
fn request_head(req: &RawHttpRequest, limits: &NetLimits) -> Result<Vec<u8>, NetError> {
    let limits = &request_limits(limits);
    let target = req.url.target();
    let host = req.url.host().ok_or(NetError::InvalidHttp("missing HTTP host"))?;
    let mut head = format!("{} {} HTTP/1.1\r\nHost: {}", req.method, target, host);
    if let Some(port) = req.url.port() {
        head.push_str(&format!(":{port}"));
    }
    head.push_str("\r\n");
    let mut count = 1;
    if !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") {
        head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
        count += 1;
    }
    if count + req.headers.len() > limits.max_headers {
        return Err(NetError::HeadersTooLarge);
    }
    let mut bytes = head.into_bytes();
    for (name, value) in &req.headers {
        if [
            "host",
            "content-length",
            "transfer-encoding",
            "connection",
            "upgrade",
            "trailer",
            "expect",
            "proxy-connection",
            "te",
        ]
        .iter()
        .any(|k| name.eq_ignore_ascii_case(k))
        {
            return Err(NetError::InvalidHttp("reserved request header"));
        }
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(b": ");
        bytes.extend(value.chars().map(|c| c as u8));
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(b"\r\n");
    if bytes.len() > limits.max_head_bytes {
        return Err(NetError::HeadersTooLarge);
    }
    Ok(bytes)
}
fn line(reader: &mut impl BufRead, room: &mut usize) -> Result<Vec<u8>, NetError> {
    let mut bytes = Vec::new();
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
            if !bytes.ends_with(b"\r\n") {
                return Err(NetError::InvalidHttp("missing CRLF"));
            }
            bytes.truncate(bytes.len() - 2);
            return Ok(bytes);
        }
    }
}
fn fields(reader: &mut impl BufRead, room: &mut usize, count: &mut usize) -> Result<Headers, NetError> {
    let mut headers = Vec::new();
    loop {
        let bytes = line(reader, room)?;
        if bytes.is_empty() {
            return Ok(headers);
        }
        *count = count.checked_sub(1).ok_or(NetError::HeadersTooLarge)?;
        let sep = bytes
            .iter()
            .position(|&b| b == b':')
            .ok_or(NetError::InvalidHttp("missing field colon"))?;
        let key = std::str::from_utf8(&bytes[..sep])
            .map_err(|_| NetError::InvalidHttp("invalid field name"))?;
        let val: String = bytes[sep + 1..].iter().map(|&b| char::from(b)).collect();
        if !token(key) || !valid_value(&val) {
            return Err(NetError::InvalidHttp("malformed field"));
        }
        headers.push((key.to_owned(), val.trim_matches([' ', '\t']).into()));
    }
}
fn exchange(
    reader: &mut BufReader<BrowserStream>,
    req: &RawHttpRequest,
    head: &[u8],
    limits: &NetLimits,
    timing: Option<&mut NetTiming>,
) -> Result<(RawHttpResponse, bool), NetError> {
    let sent = timing.is_some().then(Instant::now);
    reader.get_mut().write_all(head)?;
    reader.get_mut().write_all(&req.body)?;
    reader.get_mut().flush()?;
    let mut room = limits.max_head_bytes;
    let mut count = limits.max_headers;
    let (version, status, headers) = loop {
        let bytes = line(reader, &mut room)?;
        let mut parts = bytes.splitn(3, |&b| b == b' ');
        let version = match parts.next() {
            Some(b"HTTP/1.1") => 11,
            Some(b"HTTP/1.0") => 10,
            _ => return Err(NetError::InvalidHttp("invalid HTTP version")),
        };
        let code = parts.next().ok_or(NetError::InvalidHttp("missing status"))?;
        if code.len() != 3 || !code.iter().all(u8::is_ascii_digit) {
            return Err(NetError::InvalidHttp("invalid status"));
        }
        let status: u16 = std::str::from_utf8(code).unwrap().parse().unwrap();
        if !(100..600).contains(&status) || status == 101 {
            return Err(NetError::InvalidHttp("unsupported status"));
        }
        let headers = fields(reader, &mut room, &mut count)?;
        if status >= 200 {
            break (version, status, headers);
        }
    };
    let head_at = sent.map(|_| Instant::now());
    let has_token = |name| {
        values(&headers, "connection")
            .flat_map(|v| v.split(','))
            .any(|v| v.trim_matches([' ', '\t']).eq_ignore_ascii_case(name))
    };
    let mut keep = !has_token("close") && (version == 11 || has_token("keep-alive"));
    let mut body = Vec::new();
    if status == 204
        && (values(&headers, "transfer-encoding").next().is_some()
            || values(&headers, "content-length").next().is_some())
    {
        keep = false;
    }
    if req.method != "HEAD" && !matches!(status, 204 | 304) {
        let has_length = values(&headers, "content-length").next().is_some();
        let has_transfer = values(&headers, "transfer-encoding").next().is_some();
        let transfer: Vec<&str> = values(&headers, "transfer-encoding")
            .flat_map(|v| v.split(','))
            .map(|s| s.trim_matches([' ', '\t']))
            .filter(|s| !s.is_empty())
            .collect();
        if has_transfer {
            let chunked = transfer.last().is_some_and(|t| t.eq_ignore_ascii_case("chunked"))
                && transfer[..transfer.len() - 1]
                    .iter()
                    .all(|t| t.eq_ignore_ascii_case("identity"));
            if has_length || !chunked || version != 11 {
                return Err(NetError::InvalidHttp("invalid transfer framing"));
            }
            loop {
                let mut line_room = limits.max_head_bytes;
                let chunk = line(reader, &mut line_room)?;
                // RFC 9112 §7.1.1: BWS may precede a chunk extension.
                let mut hex = chunk.split(|&b| b == b';').next().unwrap();
                while let [rest @ .., b' ' | b'\t'] = hex {
                    hex = rest;
                }
                if hex.is_empty() || !hex.iter().all(u8::is_ascii_hexdigit) {
                    return Err(NetError::InvalidHttp("invalid chunk size"));
                }
                let n = usize::from_str_radix(std::str::from_utf8(hex).unwrap(), 16)
                    .map_err(|_| NetError::ResponseTooLarge)?;
                if n == 0 {
                    fields(reader, &mut room, &mut count)?;
                    break;
                }
                read_exact_body(reader, &mut body, n, limits.max_body_bytes)?;
                let mut crlf = [0; 2];
                reader.read_exact(&mut crlf)?;
                if crlf != *b"\r\n" {
                    return Err(NetError::InvalidHttp("invalid chunk terminator"));
                }
            }
        } else if let Some(n) = parse_content_length(&headers)? {
            read_exact_body(reader, &mut body, n, limits.max_body_bytes)?;
        } else {
            keep = false;
            reader
                .take((limits.max_body_bytes as u64).saturating_add(1))
                .read_to_end(&mut body)?;
            if body.len() > limits.max_body_bytes {
                return Err(NetError::ResponseTooLarge);
            }
        }
    }
    if let (Some(timing), Some(sent), Some(head_at)) = (timing, sent, head_at) {
        timing.ttfb_us = micros(head_at.duration_since(sent));
        timing.download_us = micros(head_at.elapsed());
        timing.protocol = if version == 11 { HttpProtocol::Http11 } else { HttpProtocol::Http10 };
        // The status line and fields (trailers included) plus the body as framed by the peer.
        timing.transfer_bytes = limits.max_head_bytes.saturating_sub(room) + body.len();
    }
    Ok((RawHttpResponse { status, headers, body }, keep))
}
fn read_exact_body(
    reader: &mut impl Read,
    body: &mut Vec<u8>,
    n: usize,
    limit: usize,
) -> Result<(), NetError> {
    if n > limit - body.len() {
        return Err(NetError::ResponseTooLarge);
    }
    if reader.take(n as u64).read_to_end(body)? != n {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
