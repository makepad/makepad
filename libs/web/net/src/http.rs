use crate::{h2, Host, NetError, NetLimits, Origin, Url};
use makepad_network::SocketStream;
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
pub(crate) fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&b))
}
fn valid_value(s: &str) -> bool {
    s.chars().all(|c| matches!(c as u32, 9 | 32..=126 | 128..=255))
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
    Http1(BufReader<SocketStream>),
    Http2(h2::Client),
}
type Connection = BufReader<SocketStream>;
#[derive(Default)]
struct HostPool {
    busy: usize,
    negotiating: bool,
    h2: Option<h2::Client>,
    idle: Vec<(Instant, Connection)>,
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
    reusable: Option<Connection>,
}
enum Route<'a> {
    Shared(h2::Client),
    Exclusive(Lease<'a>, Option<Connection>),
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
        let https = match req.url.scheme() {
            "http" => false,
            "https" => true,
            _ => return Err(NetError::UnsupportedScheme),
        };
        validate_request(req, &request_limits(limits))?;
        let mut retried = false;
        loop {
            let client = match self.acquire(req.url.origin(), https) {
                Route::Shared(client) => client,
                Route::Exclusive(mut lease, idle) => {
                    let reused = idle.is_some();
                    let fresh = match idle {
                        Some(conn) => Fresh::Http1(conn),
                        None => connect()?,
                    };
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
                            match exchange(&mut conn, req, &head, limits) {
                                Ok((res, keep)) => {
                                    if keep && conn.buffer().is_empty() {
                                        lease.reusable = Some(conn);
                                    }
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
            match client.round_trip(req, limits) {
                Ok(response) => return Ok(response),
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

#[derive(Default)]
pub struct SocketTransport;
impl NetTransport for SocketTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(Pool::default).round_trip(req, limits, || connect(&req.url))
    }
}
fn connect(url: &Url) -> Result<Fresh, NetError> {
    let host = match url.host().ok_or(NetError::InvalidHttp("missing host"))? {
        Host::Ipv6(addr) => addr.to_string(),
        h => h.to_string(),
    };
    let port = url.effective_port().unwrap().to_string();
    let timeout = Duration::from_secs(30);
    let socket = if url.scheme() == "https" {
        SocketStream::connect_tls_alpn_timeout(&host, &port, &[b"h2", b"http/1.1"], timeout)?
    } else {
        SocketStream::connect_timeout(&host, &port, false, false, timeout)?
    };
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    negotiated(socket)
}
fn negotiated(socket: SocketStream) -> Result<Fresh, NetError> {
    match socket.negotiated_alpn() {
        Some(b"h2") => Ok(Fresh::Http2(h2::Client::start(socket)?)),
        None | Some(b"http/1.1") => Ok(Fresh::Http1(BufReader::new(socket))),
        _ => Err(NetError::InvalidHttp("unsupported TLS application protocol")),
    }
}
fn validate_request(req: &RawHttpRequest, limits: &NetLimits) -> Result<(), NetError> {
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
    reader: &mut Connection,
    req: &RawHttpRequest,
    head: &[u8],
    limits: &NetLimits,
) -> Result<(RawHttpResponse, bool), NetError> {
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
    let has_token = |name| {
        values(&headers, "connection")
            .flat_map(|v| v.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case(name))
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
        let mut lengths = values(&headers, "content-length")
            .flat_map(|v| v.split(','))
            .map(str::trim);
        let length = lengths.next();
        let transfer = single(&headers, "transfer-encoding")?;
        if let Some(coding) = transfer {
            if length.is_some() || !coding.eq_ignore_ascii_case("chunked") || version != 11 {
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
        } else if let Some(len) = length {
            if len.is_empty() || !len.bytes().all(|b| b.is_ascii_digit()) || lengths.any(|v| v != len) {
                return Err(NetError::InvalidHttp("invalid content length"));
            }
            let n = len.parse().map_err(|_| NetError::ResponseTooLarge)?;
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
    Ok((
        RawHttpResponse {
            status,
            headers,
            body,
        },
        keep,
    ))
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
