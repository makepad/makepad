//! Dependency-free blocking HTTP/1.1 client.
//!
//! One hop only: redirects are never followed. HTTPS is required except for
//! loopback cleartext (test fixtures). Native builds use verified TLS 1.3
//! by default. Opting out selects the platform TLS stack (WinHTTP on Windows).
//!
//! Responses can be collected or streamed to a writer (no SSE). Secrets must never appear in
//! `Error` text; [`Request`] deliberately does not implement `Debug`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
const USER_AGENT: &str = "makepad-network/1.0";

// ----------------------------------------------------------------- public

/// Draw cryptographic bytes. MakepadOS also offers a general-purpose RNG
/// before hardware seeding, which must never supply protocol secrets.
pub fn secure_random(buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(makepad_os)]
    {
        extern "C" {
            fn mkp_getrandom_crypto(dst: *mut u8, len: usize) -> u32;
        }
        // SAFETY: the host synchronously writes at most len bytes into our exclusive slice.
        if unsafe { mkp_getrandom_crypto(buf.as_mut_ptr(), buf.len()) } != 1 {
            buf.fill(0);
            return Err(std::io::Error::other("hardware entropy unavailable"));
        }
        Ok(())
    }
    #[cfg(all(not(makepad_os), not(target_arch = "wasm32")))]
    { crate::tls::os_random(buf) }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = buf;
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Cooperative cancel flag shared with a blocked request. Flipping it
/// makes the request return [`Error::Cancelled`] at the next I/O slice;
/// the caller never joins a worker.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> CancelToken {
        CancelToken(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Hard caps for one request. Every field is a refusal threshold, not a
/// retry hint.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_head_bytes: usize,
    pub max_header_count: usize,
    pub max_header_line_bytes: usize,
    pub max_trailer_count: usize,
    pub max_trailer_bytes: usize,
    pub max_body_bytes: usize,
    pub max_chunk_line_bytes: usize,
    /// DNS, TCP and TLS connection establishment only.
    pub connect_timeout: Duration,
    /// Maximum silence between bytes, including response headers and uploads.
    /// An active stream has no elapsed-time limit.
    pub idle_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_head_bytes: 64 * 1024,
            max_header_count: 64,
            max_header_line_bytes: 8 * 1024,
            max_trailer_count: 16,
            max_trailer_bytes: 4 * 1024,
            max_body_bytes: 1024 * 1024,
            max_chunk_line_bytes: 1024,
            connect_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(60),
        }
    }
}

/// Safe, secret-free failure. Variants never carry tokens, headers, or
/// bodies — only a bounded static classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidUrl,
    InvalidHeader,
    ReservedHeader,
    CleartextForbidden,
    RedirectRefused,
    Cancelled,
    Timeout,
    ResponseTooLarge,
    InvalidResponse,
    UnsupportedTransferEncoding,
    Connect,
    Io,
    Reset,
    Unsupported,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::InvalidUrl => "invalid url",
            Error::InvalidHeader => "invalid header",
            Error::ReservedHeader => "reserved request header",
            Error::CleartextForbidden => "http is only allowed to loopback",
            Error::RedirectRefused => "redirect refused",
            Error::Cancelled => "request cancelled",
            Error::Timeout => "request timed out",
            Error::ResponseTooLarge => "response exceeded a configured limit",
            Error::InvalidResponse => "malformed http response",
            Error::UnsupportedTransferEncoding => "unsupported transfer-encoding",
            Error::Connect => "connect failed",
            Error::Io => "transport i/o failed",
            Error::Reset => "connection reset",
            Error::Unsupported => "http client is not available on this target",
        })
    }
}

impl std::error::Error for Error {}

/// Completed one-hop response. Header names are lowercased.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        let want = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == want).map(|(_, v)| v.as_str())
    }
}

/// Request builder. Intentionally not `Debug`: a bearer must not leak
/// through formatting.
pub struct Request {
    method: Method,
    #[cfg(not(target_arch = "wasm32"))]
    url: String,
    headers: Vec<(String, String)>,
    /// A caller's `User-Agent`, set only through [`Request::user_agent`].
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    user_agent: Option<String>,
    body: Vec<u8>,
    limits: Limits,
    cancel: CancelToken,
    body_progress: Option<Arc<dyn Fn(u64, Option<u64>) + Send + Sync>>,
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Head,
    Post,
    Put,
    Delete,
    Connect,
    Options,
    Trace,
    Patch,
}

#[cfg(not(target_arch = "wasm32"))]
impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Connect => "CONNECT",
            Method::Options => "OPTIONS",
            Method::Trace => "TRACE",
            Method::Patch => "PATCH",
        }
    }

    fn is_head(self) -> bool {
        matches!(self, Method::Head)
    }
}

impl Request {
    pub fn get(url: impl Into<String>) -> Request {
        Request::new(Method::Get, url.into())
    }

    pub fn post(url: impl Into<String>) -> Request {
        Request::new(Method::Post, url.into())
    }

    pub fn with_method(url: impl Into<String>, method: crate::types::HttpMethod) -> Request {
        let method = match method {
            crate::types::HttpMethod::GET => Method::Get,
            crate::types::HttpMethod::HEAD => Method::Head,
            crate::types::HttpMethod::POST => Method::Post,
            crate::types::HttpMethod::PUT => Method::Put,
            crate::types::HttpMethod::DELETE => Method::Delete,
            crate::types::HttpMethod::CONNECT => Method::Connect,
            crate::types::HttpMethod::OPTIONS => Method::Options,
            crate::types::HttpMethod::TRACE => Method::Trace,
            crate::types::HttpMethod::PATCH => Method::Patch,
        };
        Request::new(method, url.into())
    }

    fn new(method: Method, url: String) -> Request {
        #[cfg(target_arch = "wasm32")]
        let _ = url;
        Request {
            method,
            #[cfg(not(target_arch = "wasm32"))]
            url,
            headers: Vec::new(),
            user_agent: None,
            body: Vec::new(),
            limits: Limits::default(),
            cancel: CancelToken::new(),
            body_progress: None,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Result<Request, Error> {
        validate_header_pair(name, value)?;
        if is_reserved_header(name) {
            return Err(Error::ReservedHeader);
        }
        if self.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return Err(Error::InvalidHeader);
        }
        self.headers.push((name.to_string(), value.to_string()));
        Ok(self)
    }

    /// Override the default `User-Agent` header with a validated ASCII value.
    /// `Request::header("User-Agent", ...)` remains `Err(Error::ReservedHeader)`.
    pub fn user_agent(mut self, value: &str) -> Result<Request, Error> {
        if value.is_empty() || !value.is_ascii() {
            return Err(Error::InvalidHeader);
        }
        validate_header_pair("User-Agent", value)?;
        self.user_agent = Some(value.to_string());
        Ok(self)
    }

    pub fn bearer(self, token: &str) -> Result<Request, Error> {
        if token.is_empty() {
            return Err(Error::InvalidHeader);
        }
        self.header("Authorization", &format!("Bearer {token}"))
    }

    pub fn json_body(self, bytes: Vec<u8>) -> Result<Request, Error> {
        self.header("Content-Type", "application/json").map(|mut req| {
            req.body = bytes;
            req
        })
    }

    pub fn body(mut self, bytes: Vec<u8>) -> Request {
        self.body = bytes;
        self
    }

    pub fn limits(mut self, limits: Limits) -> Request {
        self.limits = limits;
        self
    }

    pub fn cancel_token(mut self, token: CancelToken) -> Request {
        self.cancel = token;
        self
    }

    pub fn on_body_progress(
        mut self,
        f: impl Fn(u64, Option<u64>) + Send + Sync + 'static,
    ) -> Request {
        self.body_progress = Some(Arc::new(f));
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn report_body(&self, loaded: u64, total: Option<u64>) {
        if let Some(cb) = &self.body_progress {
            cb(loaded, total);
        }
    }
}

/// POST JSON and refuse any 3xx. Never follows a redirect.
pub fn post_json(req: Request) -> Result<Response, Error> {
    if !matches!(req.method, Method::Post) {
        return Err(Error::InvalidUrl);
    }
    let response = request_no_redirect(req)?;
    if (300..400).contains(&response.status) {
        return Err(Error::RedirectRefused);
    }
    Ok(response)
}

/// Execute exactly one hop. A 3xx status is returned as-is; the Location
/// target is never contacted.
pub fn request_no_redirect(req: Request) -> Result<Response, Error> {
    let mut body = Vec::new();
    let mut response = request_to_writer_no_redirect(req, &mut body)?;
    response.body = body;
    Ok(response)
}

/// Execute exactly one hop, writing decoded body chunks directly to `writer`.
/// The returned response contains status and headers; its body is empty.
/// Limits, cancellation, timeouts and progress have the same semantics as
/// [`request_no_redirect`]. An error may leave a partial body in the writer;
/// callers downloading files should publish a temporary file only on success.
pub fn request_to_writer_no_redirect(
    req: Request,
    writer: &mut dyn std::io::Write,
) -> Result<Response, Error> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (req, writer);
        return Err(Error::Unsupported);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if req.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let url = parse_url(&req.url)?;
        if !url.https && !cleartext_host_permitted(&url.host) {
            return Err(Error::CleartextForbidden);
        }
        native::fetch(&req, &url, writer)
    }
}

// ------------------------------------------------------------------- url

#[cfg(any(not(target_arch = "wasm32"), test))]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    target: String,
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn parse_url(url: &str) -> Result<ParsedUrl, Error> {
    if url.is_empty() || url.len() > 4096 || url.bytes().any(is_forbidden_url_byte) {
        return Err(Error::InvalidUrl);
    }
    if url.contains('#') || url.contains(' ') {
        return Err(Error::InvalidUrl);
    }
    let (https, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(Error::InvalidUrl);
    };
    if rest.is_empty() {
        return Err(Error::InvalidUrl);
    }
    let (authority, target) = match rest.find('/') {
        Some(pos) => (&rest[..pos], rest[pos..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains('#') {
        return Err(Error::InvalidUrl);
    }
    if target.as_bytes().first() != Some(&b'/')
        || target.bytes().any(is_forbidden_url_byte)
        || target.contains('#')
        || target.contains(' ')
    {
        return Err(Error::InvalidUrl);
    }
    let (host, port) = split_authority(authority, if https { 443 } else { 80 })?;
    if host.is_empty() {
        return Err(Error::InvalidUrl);
    }
    Ok(ParsedUrl { https, host, port, target })
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn is_forbidden_url_byte(b: u8) -> bool {
    b < 0x20 || b == 0x7f
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn split_authority(authority: &str, default_port: u16) -> Result<(String, u16), Error> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or(Error::InvalidUrl)?;
        let host = rest[..end].to_string();
        if host.is_empty() {
            return Err(Error::InvalidUrl);
        }
        let after = &rest[end + 1..];
        if after.is_empty() {
            return Ok((host, default_port));
        }
        let port = after.strip_prefix(':').ok_or(Error::InvalidUrl)?;
        let port: u16 = port.parse().map_err(|_| Error::InvalidUrl)?;
        return Ok((host, port));
    }
    if authority.matches(':').count() > 1 {
        return Err(Error::InvalidUrl);
    }
    match authority.rfind(':') {
        Some(pos) => {
            let host = authority[..pos].to_string();
            let port: u16 = authority[pos + 1..].parse().map_err(|_| Error::InvalidUrl)?;
            if host.is_empty() || host.contains('[') || host.contains(']') {
                return Err(Error::InvalidUrl);
            }
            Ok((host, port))
        }
        None => {
            if authority.contains('[') || authority.contains(']') {
                return Err(Error::InvalidUrl);
            }
            Ok((authority.to_string(), default_port))
        }
    }
}

fn host_key(host: &str) -> &str {
    host.trim_matches(|c| c == '[' || c == ']')
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn is_literal_loopback_host(host: &str) -> bool {
    host_key(host)
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

#[allow(dead_code)]
fn is_localhost_name(host: &str) -> bool {
    host_key(host).eq_ignore_ascii_case("localhost")
}

/// Windows: literal loopback IP only (no unwatched DNS). Other OS: also
/// permit the name `localhost`, which is checked after resolve.
#[cfg(any(not(target_arch = "wasm32"), test))]
fn cleartext_host_permitted(host: &str) -> bool {
    if is_literal_loopback_host(host) {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = host;
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        is_localhost_name(host)
    }
}

#[allow(dead_code)]
fn cleartext_addrs_are_loopback(addrs: &[std::net::SocketAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback())
}

#[allow(dead_code)]
fn classify_watchdog_failure(kind: u8, cancelled: bool, timed_out: bool) -> Error {
    match kind {
        1 => Error::Cancelled,
        2 => Error::Timeout,
        _ if cancelled => Error::Cancelled,
        _ if timed_out => Error::Timeout,
        _ => Error::Io,
    }
}

// ----------------------------------------------------------- header rules

fn validate_header_pair(name: &str, value: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 256
        || value.len() > 8 * 1024
        || !name.bytes().all(|b| is_token_byte(b))
        || value.bytes().any(is_forbidden_header_byte)
    {
        return Err(Error::InvalidHeader);
    }
    Ok(())
}

fn is_forbidden_header_byte(b: u8) -> bool {
    b < 0x20 || b == 0x7f
}

fn is_token_byte(b: u8) -> bool {
    matches!(b,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.'
        | b'^' | b'_' | b'`' | b'|' | b'~'
        | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn header_names_contain(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
}

fn is_reserved_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "user-agent"
            | "accept-encoding"
            | "expect"
            | "te"
            | "trailer"
            | "upgrade"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authorization"
            | "proxy-authenticate"
    ) || n.starts_with("proxy-")
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn validate_trailer_line(line: &str) -> Result<(), Error> {
    let (name, value) = split_header_line(line).ok_or(Error::InvalidResponse)?;
    if is_reserved_header(name) {
        return Err(Error::InvalidResponse);
    }
    if value.bytes().any(is_forbidden_header_byte) {
        return Err(Error::InvalidResponse);
    }
    Ok(())
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn split_header_line(line: &str) -> Option<(&str, &str)> {
    let pos = line.find(':')?;
    let name = &line[..pos];
    if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    if !name.bytes().all(|b| is_token_byte(b)) {
        return None;
    }
    Some((name, line[pos + 1..].trim()))
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn parse_content_length(value: &str) -> Result<u64, Error> {
    let v = value.trim();
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidResponse);
    }
    v.parse::<u64>().map_err(|_| Error::InvalidResponse)
}

#[cfg(any(not(target_arch = "wasm32"), test))]
struct ValidatedHeaders {
    headers: Vec<(String, String)>,
    content_length: Option<u64>,
    chunked: bool,
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn validate_response_headers(
    headers: Vec<(String, String)>,
    limits: &Limits,
) -> Result<ValidatedHeaders, Error> {
    if headers.len() > limits.max_header_count {
        return Err(Error::ResponseTooLarge);
    }
    let mut content_length = None;
    let mut saw_cl = false;
    let mut chunked = false;
    let mut saw_te = false;
    for (name, value) in &headers {
        if name.len().checked_add(value.len()).ok_or(Error::ResponseTooLarge)?
            > limits.max_header_line_bytes
        {
            return Err(Error::ResponseTooLarge);
        }
        match name.as_str() {
            "content-length" => {
                if saw_cl {
                    return Err(Error::InvalidResponse);
                }
                saw_cl = true;
                content_length = Some(parse_content_length(value)?);
            }
            "transfer-encoding" => {
                if saw_te {
                    return Err(Error::InvalidResponse);
                }
                saw_te = true;
                let te = value.trim().to_ascii_lowercase();
                if te != "chunked" {
                    return Err(Error::UnsupportedTransferEncoding);
                }
                chunked = true;
            }
            _ => {}
        }
    }
    if saw_cl && saw_te {
        return Err(Error::InvalidResponse);
    }
    Ok(ValidatedHeaders { headers, content_length, chunked })
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn parse_header_block(head: &str, limits: &Limits) -> Result<Vec<(String, String)>, Error> {
    let mut lines = head.split("\r\n");
    let _status = lines.next().ok_or(Error::InvalidResponse)?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.len() > limits.max_header_line_bytes {
            return Err(Error::ResponseTooLarge);
        }
        let (name, value) = split_header_line(line).ok_or(Error::InvalidResponse)?;
        if value.bytes().any(is_forbidden_header_byte) {
            return Err(Error::InvalidResponse);
        }
        headers.push((name.to_ascii_lowercase(), value.to_string()));
        if headers.len() > limits.max_header_count {
            return Err(Error::ResponseTooLarge);
        }
    }
    Ok(headers)
}

#[cfg(not(target_arch = "wasm32"))]
fn capped_read_len(max_body: usize, received: usize, buffer_len: usize) -> usize {
    max_body
        .saturating_sub(received)
        .saturating_add(1)
        .min(buffer_len)
        .max(1)
}

// ----------------------------------------------------------- socket path

#[cfg(all(
    not(target_arch = "wasm32"),
    any(not(windows), makepad_os, feature = "pure-rust-tls", feature = "makepados")
))]
mod native {
use super::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

const IO_SLICE: Duration = Duration::from_millis(200);

fn host_header(url: &ParsedUrl) -> String {
    let default = if url.https { 443 } else { 80 };
    let host = if url.host.contains(':') {
        format!("[{}]", url.host)
    } else {
        url.host.clone()
    };
    if url.port == default {
        host
    } else {
        format!("{}:{}", host, url.port)
    }
}

fn parse_status_line(line: &str) -> Result<u16, Error> {
    let mut parts = line.split_whitespace();
    let ver = parts.next().ok_or(Error::InvalidResponse)?;
    if ver != "HTTP/1.1" && ver != "HTTP/1.0" {
        return Err(Error::InvalidResponse);
    }
    let code = parts.next().ok_or(Error::InvalidResponse)?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidResponse);
    }
    code.parse::<u16>().map_err(|_| Error::InvalidResponse)
}

trait Transport: Read + Write {
    fn tcp(&self) -> &TcpStream;

    /// Wire activity renews the idle timer even for a partial TLS record.
    fn activity(&self) -> u64 { 0 }
}

impl Transport for TcpStream {
    fn tcp(&self) -> &TcpStream { self }
}

pub(super) fn fetch(req: &Request, url: &ParsedUrl, writer: &mut dyn Write) -> Result<Response, Error> {
    let deadline = Instant::now().checked_add(req.limits.connect_timeout).ok_or(Error::Timeout)?;
    let mut exchange = |transport: &mut dyn Transport| {
        write_request(transport, req, url, req.limits.idle_timeout)?;
        read_response(transport, req, req.limits.idle_timeout, writer)
    };
    if !url.https {
        return exchange(&mut tcp_connect(url, &req.cancel, deadline)?);
    }
    #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
    {
        let mut tls = pure_tls::connect(url, &req.cancel, deadline, secure_random)?;
        let result = exchange(&mut tls);
        let _ = tls.close();
        result
    }
    #[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
    {
        #[cfg(target_os = "linux")]
        use linux_tls::LinuxTls as Tls;
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
        use apple_tls::AppleTls as Tls;
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "tvos"))]
        {
            let tcp = tcp_connect(url, &req.cancel, deadline)?;
            exchange(&mut Tls::handshake(tcp, &url.host, &req.cancel, deadline)?)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "tvos")))]
        Err(Error::Unsupported)
    }
}

#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
mod pure_tls {
    use super::*;
    use makepad_os_net::tls13::{TlsClientConfig, TlsStream};
    use std::io::{self, ErrorKind};

    pub(super) struct WatchedSocket {
        tcp: TcpStream,
        cancel: CancelToken,
        handshake_deadline: Option<Instant>,
        activity: u64,
    }

    impl WatchedSocket {
        // The TLS constructor consumes the socket. Retry handshake slices here
        // so an idle slice never discards a partially received handshake.
        fn transfer(&mut self, mut op: impl FnMut(&mut TcpStream) -> io::Result<usize>) -> io::Result<usize> {
            loop {
                if self.cancel.is_cancelled() {
                    return Err(ErrorKind::WouldBlock.into());
                }
                if let Some(deadline) = self.handshake_deadline {
                    let wait = remaining(deadline).map_err(|_| ErrorKind::TimedOut)?.min(IO_SLICE);
                    self.tcp.set_read_timeout(Some(wait))?;
                    self.tcp.set_write_timeout(Some(wait))?;
                }
                match op(&mut self.tcp) {
                    Ok(n) => {
                        self.activity = self.activity.wrapping_add(n as u64);
                        return Ok(n);
                    }
                    Err(e) if self.handshake_deadline.is_some()
                        && matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => continue,
                    Err(e) => return Err(e),
                }
            }
        }
    }

    impl Read for WatchedSocket {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.transfer(|tcp| tcp.read(buf))?;
            // Only close_notify may end a close-delimited response. A bare
            // TCP EOF is acceptable only after complete HTTP framing.
            if n == 0 && !buf.is_empty() {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            Ok(n)
        }
    }

    impl Write for WatchedSocket {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.transfer(|tcp| tcp.write(buf))
        }

        fn flush(&mut self) -> io::Result<()> {
            self.tcp.flush()
        }
    }

    impl Transport for TlsStream<WatchedSocket> {
        fn tcp(&self) -> &TcpStream { &self.get_ref().tcp }
        fn activity(&self) -> u64 { self.get_ref().activity }
    }

    pub(super) fn connect(
        url: &ParsedUrl,
        cancel: &CancelToken,
        deadline: Instant,
        entropy: fn(&mut [u8]) -> io::Result<()>,
    ) -> Result<TlsStream<WatchedSocket>, Error> {
        check_watch(cancel, deadline)?;
        let mut random = [0; 96];
        entropy(&mut random).map_err(|_| Error::Connect)?;
        let tcp = tcp_connect(url, cancel, deadline)?;
        let config = TlsClientConfig::webpki(&url.host);
        handshake(tcp, cancel, deadline, config, &random)
    }

    fn handshake(
        tcp: TcpStream,
        cancel: &CancelToken,
        deadline: Instant,
        mut config: TlsClientConfig,
        random: &[u8; 96],
    ) -> Result<TlsStream<WatchedSocket>, Error> {
        config.alpn.push(b"http/1.1".to_vec());
        let socket = WatchedSocket {
            tcp,
            cancel: cancel.clone(),
            handshake_deadline: Some(deadline),
            activity: 0,
        };
        let result = TlsStream::connect(socket, config, random);
        check_watch(cancel, deadline)?;
        let mut tls = result.map_err(|_| Error::Connect)?;
        if tls.conn().negotiated_alpn().is_some_and(|p| p != b"http/1.1") {
            return Err(Error::Connect);
        }
        tls.get_mut().handshake_deadline = None;
        if let Some(backend) = crate::tls::aes128_gcm_backend() {
            tls.set_aes128_gcm_backend(backend);
        }
        Ok(tls)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use makepad_os_net::{crypto, tls13::TlsServerConfig};
        use std::net::TcpListener;

        fn response(records: &'static [&'static [u8]], notify: bool) -> Result<Vec<u8>, Error> {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let key_x963 = crypto::p256_key_from_secret(&[3; 32]).unwrap();
            let cert_der = crypto::build_p256_x509_cert(&key_x963, "localhost", None);
            let client = TlsClientConfig::pinned(Some("localhost".into()), crate::tls::fingerprint(&cert_der));
            let timeout = Duration::from_secs(2);
            let server = std::thread::spawn(move || {
                let (tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(Some(timeout)).unwrap();
                let config = TlsServerConfig { key_x963, cert_der };
                let mut tls = TlsStream::accept_alpn(tcp, config, &[7; 96], &[b"http/1.1"]).unwrap();
                assert_eq!(tls.conn().negotiated_alpn(), Some(&b"http/1.1"[..]));
                for record in records {
                    tls.write_all(record).unwrap();
                }
                if notify {
                    tls.close().unwrap();
                }
            });
            let req = Request::get("https://localhost/");
            let tcp = TcpStream::connect(addr).unwrap();
            let mut tls = handshake(tcp, &req.cancel, Instant::now() + timeout, client, &[5; 96]).unwrap();
            let mut body = Vec::new();
            let result = read_response(&mut tls, &req, timeout, &mut body);
            server.join().unwrap();
            result.map(|_| body)
        }

        #[test]
        fn chunk_terminator_allows_tcp_eof_but_no_extra_record() {
            const CHUNKS: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n";
            assert_eq!(response(&[CHUNKS], false).unwrap(), b"ok");
            assert_eq!(response(&[CHUNKS, b"extra"], false), Err(Error::InvalidResponse));
        }

        #[test]
        fn close_delimited_response_needs_close_notify() {
            const BODY: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nok";
            assert_eq!(response(&[BODY], true).unwrap(), b"ok");
            assert_eq!(response(&[BODY], false), Err(Error::InvalidResponse));
        }

        #[test]
        fn cancellation_interrupts_a_stalled_handshake() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let req = Request::get(format!("https://{}/", listener.local_addr().unwrap()));
            let cancel = req.cancel.clone();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                socket.read_exact(&mut [0]).unwrap();
                cancel.cancel();
                // Keep the handshake stalled until the client abandons it.
                if let Err(e) = io::copy(&mut socket, &mut io::sink()) {
                    assert_eq!(e.kind(), ErrorKind::ConnectionReset);
                }
            });
            let result = request_no_redirect(req);
            server.join().unwrap();
            assert_eq!(result.err(), Some(Error::Cancelled));
        }
    }
}

/// How many connects — a DNS lookup and a TCP handshake, each on a thread
/// that cannot be killed if the network hangs — may be in the air at once.
/// The cap is here to bound those threads, not to serialise the fetching:
/// one at a time turned a gigabit line into a queue, because every request
/// closes its connection and so every request pays a fresh connect. Raise it
/// with `MAKEPAD_HTTP_MAX_CONNECTS` for a crawl that wants the whole pipe.
const CONNECT_SLOTS_DEFAULT: usize = 64;

fn connect_slots() -> &'static (Mutex<usize>, Condvar) {
    static SLOTS: std::sync::OnceLock<(Mutex<usize>, Condvar)> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        let n = std::env::var("MAKEPAD_HTTP_MAX_CONNECTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(CONNECT_SLOTS_DEFAULT);
        (Mutex::new(n), Condvar::new())
    })
}

/// One acquired connect permit. The permit goes back exactly once, whether
/// the connect finished or the caller gave up on it first — whoever gets
/// there first wins the swap, and the loser's call does nothing.
#[derive(Clone)]
struct ConnectSlot(Arc<AtomicBool>);


fn acquire_connect_slot(cancel: &CancelToken, deadline: Instant) -> Result<ConnectSlot, Error> {
    let (lock, cv) = connect_slots();
    let mut free = lock.lock().map_err(|_| Error::Io)?;
    loop {
        check_watch(cancel, deadline)?;
        if *free > 0 {
            *free -= 1;
            return Ok(ConnectSlot(Arc::new(AtomicBool::new(false))));
        }
        // Wake on a returned permit; the slice keeps cancel and deadline live.
        let slice = remaining(deadline)?.min(IO_SLICE);
        free = cv.wait_timeout(free, slice).map_err(|_| Error::Io)?.0;
    }
}

fn return_connect_slot(slot: &ConnectSlot) {
    if slot.0.swap(true, Ordering::AcqRel) {
        return;
    }
    let (lock, cv) = connect_slots();
    if let Ok(mut free) = lock.lock() {
        *free += 1;
        cv.notify_one();
    }
}

fn try_connect_addrs(
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
    deadline: Instant,
) -> Result<TcpStream, Error> {
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        let slice = remaining(deadline)?.min(Duration::from_secs(5));
        match crate::lan::connect_timeout("blocking http", &addr, slice) {
            Ok(stream) => return Ok(stream),
            Err(_) => continue,
        }
    }
    if saw_any {
        Err(Error::Connect)
    } else {
        Err(Error::Connect)
    }
}

fn tcp_connect(
    url: &ParsedUrl,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<TcpStream, Error> {
    let slot = acquire_connect_slot(cancel, deadline)?;
    let host = url.host.clone();
    let port = url.port;
    let https = url.https;
    let worker_deadline = deadline;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let worker_slot = slot.clone();
    match std::thread::Builder::new()
        .name("makepad-http-connect".into())
        .spawn(move || {
            use std::net::ToSocketAddrs;
            let result = (|| {
                let addrs: Vec<std::net::SocketAddr> =
                    (host.as_str(), port).to_socket_addrs().map_err(|_| Error::Connect)?.collect();
                if addrs.is_empty() {
                    return Err(Error::Connect);
                }
                if !https && !cleartext_addrs_are_loopback(&addrs) {
                    return Err(Error::CleartextForbidden);
                }
                let stream = try_connect_addrs(addrs, worker_deadline)?;
                stream.set_nodelay(true).map_err(|_| Error::Connect)?;
                stream.set_read_timeout(Some(IO_SLICE)).map_err(|_| Error::Io)?;
                stream.set_write_timeout(Some(IO_SLICE)).map_err(|_| Error::Io)?;
                Ok(stream)
            })();
            let _ = tx.send(result);
            return_connect_slot(&worker_slot);
        }) {
        Ok(_) => {}
        Err(_) => {
            return_connect_slot(&slot);
            return Err(Error::Io);
        }
    }
    loop {
        match check_watch(cancel, deadline) {
            Ok(()) => {}
            Err(e) => {
                return_connect_slot(&slot);
                return Err(e);
            }
        }
        let wait = match remaining(deadline) {
            Ok(d) => d.min(IO_SLICE),
            Err(e) => {
                return_connect_slot(&slot);
                return Err(e);
            }
        };
        match rx.recv_timeout(wait) {
            Ok(result) => {
                check_watch(cancel, deadline)?;
                return result;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Connect),
        }
    }
}

#[cfg(all(target_os = "linux", not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))))]
mod linux_tls {
    use super::{check_watch, remaining, Error, IO_SLICE};
    use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;
    use std::ptr;
    use std::time::Instant;

    const SSL_VERIFY_PEER: c_int = 1;
    const SSL_CTRL_SET_TLSEXT_HOSTNAME: c_int = 55;
    const TLSEXT_NAMETYPE_HOST_NAME: c_long = 0;
    const SSL_ERROR_WANT_READ: c_int = 2;
    const SSL_ERROR_WANT_WRITE: c_int = 3;
    const SSL_ERROR_SYSCALL: c_int = 5;
    const SSL_ERROR_ZERO_RETURN: c_int = 6;
    const OPENSSL_1_1_0: c_ulong = 0x1010_0000;

    #[repr(C)]
    struct SSL_CTX {
        _private: [u8; 0],
    }
    #[repr(C)]
    struct SSL {
        _private: [u8; 0],
    }
    #[repr(C)]
    struct SSL_METHOD {
        _private: [u8; 0],
    }

    #[link(name = "ssl")]
    #[link(name = "crypto")]
    unsafe extern "C" {
        fn TLS_client_method() -> *const SSL_METHOD;
        fn SSL_CTX_new(method: *const SSL_METHOD) -> *mut SSL_CTX;
        fn SSL_CTX_free(ctx: *mut SSL_CTX);
        fn SSL_CTX_set_verify(ctx: *mut SSL_CTX, mode: c_int, verify_callback: *mut c_void);
        fn SSL_CTX_set_default_verify_paths(ctx: *mut SSL_CTX) -> c_int;
        fn SSL_new(ctx: *mut SSL_CTX) -> *mut SSL;
        fn SSL_free(ssl: *mut SSL);
        fn SSL_set_fd(ssl: *mut SSL, fd: c_int) -> c_int;
        fn SSL_connect(ssl: *mut SSL) -> c_int;
        fn SSL_get_rbio(ssl: *const SSL) -> *mut c_void;
        fn SSL_get_wbio(ssl: *const SSL) -> *mut c_void;
        fn BIO_number_read(bio: *mut c_void) -> u64;
        fn BIO_number_written(bio: *mut c_void) -> u64;
        fn SSL_get_error(ssl: *mut SSL, ret_code: c_int) -> c_int;
        fn SSL_read(ssl: *mut SSL, buf: *mut c_void, num: c_int) -> c_int;
        fn SSL_write(ssl: *mut SSL, buf: *const c_void, num: c_int) -> c_int;
        fn SSL_shutdown(ssl: *mut SSL) -> c_int;
        fn SSL_ctrl(ssl: *mut SSL, cmd: c_int, larg: c_long, parg: *mut c_void) -> c_long;
        fn X509_VERIFY_PARAM_set1_host(
            param: *mut c_void,
            name: *const c_char,
            namelen: usize,
        ) -> c_int;
        fn X509_VERIFY_PARAM_set1_ip_asc(param: *mut c_void, ipasc: *const c_char) -> c_int;
        fn SSL_get0_param(ssl: *mut SSL) -> *mut c_void;
        fn OpenSSL_version_num() -> c_ulong;
    }

    struct CtxGuard(*mut SSL_CTX);
    impl Drop for CtxGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { SSL_CTX_free(self.0) };
                self.0 = ptr::null_mut();
            }
        }
    }
    struct SslGuard(*mut SSL);
    impl Drop for SslGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { SSL_free(self.0) };
                self.0 = ptr::null_mut();
            }
        }
    }

    pub struct LinuxTls {
        tcp: TcpStream,
        ssl_ctx: *mut SSL_CTX,
        ssl: *mut SSL,
    }

    unsafe impl Send for LinuxTls {}

    impl super::Transport for LinuxTls {
        fn tcp(&self) -> &TcpStream { &self.tcp }

        fn activity(&self) -> u64 {
            unsafe {
                BIO_number_read(SSL_get_rbio(self.ssl))
                    .wrapping_add(BIO_number_written(SSL_get_wbio(self.ssl)))
            }
        }
    }

    impl LinuxTls {
        pub fn handshake(
            tcp: TcpStream,
            host: &str,
            cancel: &super::CancelToken,
            deadline: Instant,
        ) -> Result<LinuxTls, Error> {
            if unsafe { OpenSSL_version_num() } < OPENSSL_1_1_0 {
                return Err(Error::Unsupported);
            }
            if crate::backend::linux::socket_stream::init_openssl().is_err() {
                return Err(Error::Connect);
            }
            let method = unsafe { TLS_client_method() };
            if method.is_null() {
                return Err(Error::Connect);
            }
            let mut ctx = CtxGuard(unsafe { SSL_CTX_new(method) });
            if ctx.0.is_null() {
                return Err(Error::Connect);
            }
            unsafe {
                SSL_CTX_set_verify(ctx.0, SSL_VERIFY_PEER, ptr::null_mut());
            }
            if unsafe { SSL_CTX_set_default_verify_paths(ctx.0) } != 1 {
                return Err(Error::Connect);
            }
            let mut ssl = SslGuard(unsafe { SSL_new(ctx.0) });
            if ssl.0.is_null() {
                return Err(Error::Connect);
            }
            let host_c = CString::new(host).map_err(|_| Error::InvalidUrl)?;
            let sni = unsafe {
                SSL_ctrl(
                    ssl.0,
                    SSL_CTRL_SET_TLSEXT_HOSTNAME,
                    TLSEXT_NAMETYPE_HOST_NAME,
                    host_c.as_ptr() as *mut c_void,
                )
            };
            if sni == 0 {
                return Err(Error::Connect);
            }
            let param = unsafe { SSL_get0_param(ssl.0) };
            if param.is_null() {
                return Err(Error::Connect);
            }
            let host_ok = if host.parse::<std::net::IpAddr>().is_ok() {
                unsafe { X509_VERIFY_PARAM_set1_ip_asc(param, host_c.as_ptr()) == 1 }
            } else {
                unsafe { X509_VERIFY_PARAM_set1_host(param, host_c.as_ptr(), 0) == 1 }
            };
            if !host_ok {
                return Err(Error::Connect);
            }
            if unsafe { SSL_set_fd(ssl.0, tcp.as_raw_fd()) } != 1 {
                return Err(Error::Connect);
            }
            loop {
                check_watch(cancel, deadline)?;
                let slice = remaining(deadline)?.min(IO_SLICE);
                tcp.set_read_timeout(Some(slice)).map_err(|_| Error::Io)?;
                tcp.set_write_timeout(Some(slice)).map_err(|_| Error::Io)?;
                let ret = unsafe { SSL_connect(ssl.0) };
                if ret == 1 {
                    break;
                }
                let err = unsafe { SSL_get_error(ssl.0, ret) };
                match err {
                    SSL_ERROR_WANT_READ | SSL_ERROR_WANT_WRITE => continue,
                    SSL_ERROR_SYSCALL => {
                        let os = std::io::Error::last_os_error();
                        if matches!(
                            os.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) {
                            continue;
                        }
                        return Err(Error::Connect);
                    }
                    _ => return Err(Error::Connect),
                }
            }
            let out = LinuxTls { tcp, ssl_ctx: ctx.0, ssl: ssl.0 };
            ctx.0 = ptr::null_mut();
            ssl.0 = ptr::null_mut();
            Ok(out)
        }
    }

    impl Drop for LinuxTls {
        fn drop(&mut self) {
            unsafe {
                let _ = SSL_shutdown(self.ssl);
                SSL_free(self.ssl);
                SSL_CTX_free(self.ssl_ctx);
            }
        }
    }

    impl Read for LinuxTls {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let ret = unsafe {
                SSL_read(
                    self.ssl,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len().min(c_int::MAX as usize) as c_int,
                )
            };
            if ret > 0 {
                return Ok(ret as usize);
            }
            match unsafe { SSL_get_error(self.ssl, ret) } {
                SSL_ERROR_WANT_READ | SSL_ERROR_WANT_WRITE => Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "ssl want read",
                )),
                SSL_ERROR_ZERO_RETURN => Ok(0),
                SSL_ERROR_SYSCALL if ret == 0 => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "tls truncated",
                )),
                SSL_ERROR_SYSCALL => Err(std::io::Error::last_os_error()),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "ssl read failed",
                )),
            }
        }
    }

    impl Write for LinuxTls {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let ret = unsafe {
                SSL_write(
                    self.ssl,
                    buf.as_ptr() as *const c_void,
                    buf.len().min(c_int::MAX as usize) as c_int,
                )
            };
            if ret > 0 {
                return Ok(ret as usize);
            }
            match unsafe { SSL_get_error(self.ssl, ret) } {
                SSL_ERROR_WANT_READ | SSL_ERROR_WANT_WRITE => Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "ssl want write",
                )),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "ssl write failed",
                )),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(all(
    any(target_os = "macos", target_os = "ios", target_os = "tvos"),
    not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))
))]
mod apple_tls {
    use super::{check_watch, remaining, Error, IO_SLICE};
    use makepad_apple_sys::{
        errSSLClosedAbort, errSSLClosedGraceful, errSSLWouldBlock, kSSLClientSide, kSSLStreamType,
        CFRelease, OSStatus, SSLClose, SSLConnectionRef, SSLContextRef, SSLCreateContext,
        SSLHandshake, SSLRead, SSLSetConnection, SSLSetIOFuncs, SSLSetPeerDomainName, SSLWrite,
    };
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::ptr;
    use std::time::Instant;

    const SSL_OK: OSStatus = 0;
    const ERR_SSL_CLOSED_NO_NOTIFY: OSStatus = -9816;

    struct AppleIo {
        tcp: TcpStream,
        cancel: super::CancelToken,
        deadline: Option<Instant>,
        activity: u64,
    }

    fn io_watch_failed(io: &AppleIo) -> bool {
        io.cancel.is_cancelled() || io.deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }

    unsafe extern "C" fn ssl_read_callback(
        connection: SSLConnectionRef,
        data: *mut std::ffi::c_void,
        data_len: *mut usize,
    ) -> OSStatus {
        if connection.is_null() || data.is_null() || data_len.is_null() {
            return errSSLClosedAbort;
        }
        let io = &mut *(connection as *mut AppleIo);
        let requested = *data_len;
        if requested == 0 {
            return SSL_OK;
        }
        let buffer = std::slice::from_raw_parts_mut(data as *mut u8, requested);
        let mut done = 0usize;
        while done < requested {
            if io_watch_failed(io) {
                *data_len = done;
                return errSSLWouldBlock;
            }
            match io.tcp.read(&mut buffer[done..]) {
                Ok(0) => {
                    *data_len = done;
                    return errSSLClosedGraceful;
                }
                Ok(n) => {
                    done += n;
                    io.activity = io.activity.wrapping_add(n as u64);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    *data_len = done;
                    return errSSLWouldBlock;
                }
                Err(_) => {
                    *data_len = done;
                    return errSSLClosedAbort;
                }
            }
        }
        *data_len = done;
        SSL_OK
    }

    unsafe extern "C" fn ssl_write_callback(
        connection: SSLConnectionRef,
        data: *const std::ffi::c_void,
        data_len: *mut usize,
    ) -> OSStatus {
        if connection.is_null() || data.is_null() || data_len.is_null() {
            return errSSLClosedAbort;
        }
        let io = &mut *(connection as *mut AppleIo);
        let requested = *data_len;
        if requested == 0 {
            return SSL_OK;
        }
        let buffer = std::slice::from_raw_parts(data as *const u8, requested);
        let mut done = 0usize;
        while done < requested {
            if io_watch_failed(io) {
                *data_len = done;
                return errSSLWouldBlock;
            }
            match io.tcp.write(&buffer[done..]) {
                Ok(0) => {
                    *data_len = done;
                    return errSSLClosedAbort;
                }
                Ok(n) => {
                    done += n;
                    io.activity = io.activity.wrapping_add(n as u64);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    *data_len = done;
                    return errSSLWouldBlock;
                }
                Err(_) => {
                    *data_len = done;
                    return errSSLClosedAbort;
                }
            }
        }
        *data_len = done;
        SSL_OK
    }

    struct CtxGuard(SSLContextRef);
    impl Drop for CtxGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = SSLClose(self.0);
                    CFRelease(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    pub struct AppleTls {
        io: Box<AppleIo>,
        ctx: SSLContextRef,
        pending_err: Option<OSStatus>,
    }
    unsafe impl Send for AppleTls {}

    impl AppleTls {
        pub fn handshake(
            tcp: TcpStream,
            host: &str,
            cancel: &super::CancelToken,
            deadline: Instant,
        ) -> Result<AppleTls, Error> {
            let mut io = Box::new(AppleIo { tcp, cancel: cancel.clone(), deadline: Some(deadline), activity: 0 });
            let raw = unsafe { SSLCreateContext(ptr::null(), kSSLClientSide, kSSLStreamType) };
            if raw.is_null() {
                return Err(Error::Connect);
            }
            let mut guard = CtxGuard(raw);
            let status = unsafe {
                SSLSetIOFuncs(guard.0, Some(ssl_read_callback), Some(ssl_write_callback))
            };
            if status != SSL_OK {
                return Err(Error::Connect);
            }
            let status = unsafe {
                SSLSetConnection(guard.0, io.as_mut() as *mut AppleIo as SSLConnectionRef)
            };
            if status != SSL_OK {
                return Err(Error::Connect);
            }
            let status = unsafe {
                SSLSetPeerDomainName(guard.0, host.as_ptr() as *const std::ffi::c_void, host.len())
            };
            if status != SSL_OK {
                return Err(Error::Connect);
            }
            loop {
                check_watch(cancel, deadline)?;
                let slice = remaining(deadline)?.min(IO_SLICE);
                io.tcp.set_read_timeout(Some(slice)).map_err(|_| Error::Io)?;
                io.tcp.set_write_timeout(Some(slice)).map_err(|_| Error::Io)?;
                let status = unsafe { SSLHandshake(guard.0) };
                if status == SSL_OK {
                    break;
                }
                if status == errSSLWouldBlock {
                    continue;
                }
                return Err(Error::Connect);
            }
            io.deadline = None;
            let ctx = guard.0;
            guard.0 = ptr::null_mut();
            Ok(AppleTls { io, ctx, pending_err: None })
        }
    }

    impl super::Transport for AppleTls {
        fn tcp(&self) -> &TcpStream { &self.io.tcp }
        fn activity(&self) -> u64 { self.io.activity }
    }

    impl Drop for AppleTls {
        fn drop(&mut self) {
            if !self.ctx.is_null() {
                unsafe {
                    let _ = SSLClose(self.ctx);
                    CFRelease(self.ctx);
                }
                self.ctx = ptr::null_mut();
            }
        }
    }

    impl Read for AppleTls {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if let Some(status) = self.pending_err.take() {
                return map_apple_read(status, 0);
            }
            let mut processed = 0usize;
            let status = unsafe {
                SSLRead(
                    self.ctx,
                    buf.as_mut_ptr() as *mut std::ffi::c_void,
                    buf.len(),
                    &mut processed,
                )
            };
            map_apple_read_with_pending(status, processed, &mut self.pending_err)
        }
    }

    pub(super) fn map_apple_read_with_pending(
        status: OSStatus,
        processed: usize,
        pending_err: &mut Option<OSStatus>,
    ) -> std::io::Result<usize> {
        if processed > 0 {
            if status != SSL_OK && status != errSSLWouldBlock {
                *pending_err = Some(status);
            }
            return Ok(processed);
        }
        map_apple_read(status, 0)
    }

    pub(super) fn map_apple_read(status: OSStatus, processed: usize) -> std::io::Result<usize> {
        match status {
            s if s == SSL_OK => Ok(processed),
            s if s == errSSLWouldBlock && processed > 0 => Ok(processed),
            s if s == errSSLWouldBlock => Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "ssl would block",
            )),
            s if s == errSSLClosedGraceful => Ok(processed),
            s if s == ERR_SSL_CLOSED_NO_NOTIFY => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "ssl closed without notify",
            )),
            s if s == errSSLClosedAbort => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "ssl abort",
            )),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "ssl read failed",
            )),
        }
    }

    impl Write for AppleTls {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let mut processed = 0usize;
            let status = unsafe {
                SSLWrite(
                    self.ctx,
                    buf.as_ptr() as *const std::ffi::c_void,
                    buf.len(),
                    &mut processed,
                )
            };
            match status {
                s if s == SSL_OK => Ok(processed),
                s if s == errSSLWouldBlock && processed > 0 => Ok(processed),
                s if s == errSSLWouldBlock => Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "ssl would block",
                )),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "ssl write failed",
                )),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

fn write_request(
    transport: &mut dyn Transport,
    req: &Request,
    url: &ParsedUrl,
    idle_timeout: Duration,
) -> Result<(), Error> {
    let mut head = String::new();
    head.push_str(req.method.as_str());
    head.push(' ');
    head.push_str(&url.target);
    head.push_str(" HTTP/1.1\r\nHost: ");
    head.push_str(&host_header(url));
    head.push_str("\r\nUser-Agent: ");
    head.push_str(req.user_agent.as_deref().unwrap_or(USER_AGENT));
    head.push_str("\r\nAccept-Encoding: identity\r\nConnection: close\r\n");
    if !header_names_contain(&req.headers, "accept") {
        head.push_str("Accept: */*\r\n");
    }
    for (name, value) in &req.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("Content-Length: ");
    head.push_str(&req.body.len().to_string());
    head.push_str("\r\n\r\n");
    write_all_watch(transport, head.as_bytes(), &req.cancel, idle_timeout)?;
    if !req.body.is_empty() {
        write_all_watch(transport, &req.body, &req.cancel, idle_timeout)?;
    }
    write_flush_watch(transport, &req.cancel, idle_timeout)
}

fn read_response(
    transport: &mut dyn Transport,
    req: &Request,
    idle_timeout: Duration,
    writer: &mut dyn Write,
) -> Result<Response, Error> {
    let mut carry = Vec::new();
    let mut informational = 0u8;
    loop {
        let (status, header_block, prefix) = read_head(transport, req, idle_timeout, carry)?;
        if (100..200).contains(&status) {
            informational = informational.saturating_add(1);
            if informational > 5 {
                return Err(Error::InvalidResponse);
            }
            let raw = parse_header_block(&header_block, &req.limits)?;
            let validated = validate_response_headers(raw, &req.limits)?;
            if validated.content_length.unwrap_or(0) != 0 || validated.chunked {
                return Err(Error::InvalidResponse);
            }
            carry = prefix;
            continue;
        }
        let raw_headers = parse_header_block(&header_block, &req.limits)?;
        let validated = validate_response_headers(raw_headers, &req.limits)?;
        let no_body = req.method.is_head() || status == 204 || status == 304;
        if no_body {
            if !prefix.is_empty() {
                return Err(Error::InvalidResponse);
            }
        } else if validated.chunked {
            read_chunked(transport, prefix, req, idle_timeout, writer)?;
        } else if let Some(len) = validated.content_length {
            read_sized(transport, prefix, len, req, idle_timeout, writer)?;
        } else {
            read_until_close(transport, prefix, req, idle_timeout, writer)?;
        }
        return Ok(Response { status, headers: validated.headers, body: Vec::new() });
    }
}

fn read_head(
    transport: &mut dyn Transport,
    req: &Request,
    idle_timeout: Duration,
    carry: Vec<u8>,
) -> Result<(u16, String, Vec<u8>), Error> {
    let mut buf = carry;
    let mut tmp = [0u8; 2048];
    let end = loop {
        if let Some(pos) = find_head_end(&buf) {
            if pos > req.limits.max_head_bytes {
                return Err(Error::ResponseTooLarge);
            }
            break pos;
        }
        if buf.len() > req.limits.max_head_bytes {
            return Err(Error::ResponseTooLarge);
        }
        let n = read_watch(transport, &mut tmp, &req.cancel, idle_timeout)?;
        if n == 0 {
            return Err(Error::InvalidResponse);
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| Error::InvalidResponse)?;
    let prefix = buf[end..].to_vec();
    let status_end = head.find("\r\n").ok_or(Error::InvalidResponse)?;
    if status_end > req.limits.max_header_line_bytes {
        return Err(Error::ResponseTooLarge);
    }
    let status = parse_status_line(&head[..status_end])?;
    Ok((status, head.to_string(), prefix))
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn read_sized(
    transport: &mut dyn Transport,
    prefix: Vec<u8>,
    len: u64,
    req: &Request,
    idle_timeout: Duration,
    writer: &mut dyn Write,
) -> Result<u64, Error> {
    let want = usize::try_from(len).map_err(|_| Error::ResponseTooLarge)?;
    if want > req.limits.max_body_bytes {
        return Err(Error::ResponseTooLarge);
    }
    if prefix.len() > want {
        return Err(Error::InvalidResponse);
    }
    writer.write_all(&prefix).map_err(|_| Error::Io)?;
    let mut received = prefix.len();
    req.report_body(received as u64, Some(len));
    let mut tmp = [0u8; 8192];
    while received < want {
        let take = (want - received).min(tmp.len());
        let n = read_watch(transport, &mut tmp[..take], &req.cancel, idle_timeout)?;
        if n == 0 {
            return Err(Error::InvalidResponse);
        }
        let new_len = received.checked_add(n).ok_or(Error::ResponseTooLarge)?;
        if new_len > req.limits.max_body_bytes {
            return Err(Error::ResponseTooLarge);
        }
        writer.write_all(&tmp[..n]).map_err(|_| Error::Io)?;
        received = new_len;
        req.report_body(received as u64, Some(len));
    }
    Ok(received as u64)
}

fn read_until_close(
    transport: &mut dyn Transport,
    prefix: Vec<u8>,
    req: &Request,
    idle_timeout: Duration,
    writer: &mut dyn Write,
) -> Result<u64, Error> {
    let mut received = prefix.len();
    if received > req.limits.max_body_bytes {
        return Err(Error::ResponseTooLarge);
    }
    writer.write_all(&prefix).map_err(|_| Error::Io)?;
    let mut tmp = [0u8; 8192];
    loop {
        let read_len = capped_read_len(req.limits.max_body_bytes, received, tmp.len());
        let n = match read_watch(transport, &mut tmp[..read_len], &req.cancel, idle_timeout) {
            Ok(0) => break,
            Ok(n) => n,
            Err(Error::Reset) => return Err(Error::Reset),
            Err(e) => return Err(e),
        };
        let new_len = received.checked_add(n).ok_or(Error::ResponseTooLarge)?;
        if new_len > req.limits.max_body_bytes {
            return Err(Error::ResponseTooLarge);
        }
        writer.write_all(&tmp[..n]).map_err(|_| Error::Io)?;
        received = new_len;
        req.report_body(received as u64, None);
    }
    Ok(received as u64)
}

fn read_chunked(
    transport: &mut dyn Transport,
    prefix: Vec<u8>,
    req: &Request,
    idle_timeout: Duration,
    writer: &mut dyn Write,
) -> Result<u64, Error> {
    let mut src = ChunkSrc { transport, prefix, pos: 0 };
    let mut received = 0usize;
    let mut chunk = [0u8; 8192];
    let mut trailer_bytes = 0usize;
    let mut trailer_count = 0usize;
    loop {
        let line = src.read_line(req.limits.max_chunk_line_bytes, &req.cancel, idle_timeout)?;
        let size_part = line.split(';').next().unwrap_or("").trim();
        if size_part.is_empty() {
            return Err(Error::InvalidResponse);
        }
        let size = u64::from_str_radix(size_part, 16).map_err(|_| Error::InvalidResponse)?;
        if size == 0 {
            loop {
                let trailer = src.read_line(req.limits.max_header_line_bytes, &req.cancel, idle_timeout)?;
                if trailer.is_empty() {
                    break;
                }
                trailer_count = trailer_count.checked_add(1).ok_or(Error::ResponseTooLarge)?;
                trailer_bytes =
                    trailer_bytes.checked_add(trailer.len()).ok_or(Error::ResponseTooLarge)?;
                if trailer_count > req.limits.max_trailer_count
                    || trailer_bytes > req.limits.max_trailer_bytes
                {
                    return Err(Error::ResponseTooLarge);
                }
                validate_trailer_line(&trailer)?;
            }
            if src.pos < src.prefix.len() {
                return Err(Error::InvalidResponse);
            }
            expect_eof(src.transport, &req.cancel, idle_timeout)?;
            return Ok(received as u64);
        }
        if size > req.limits.max_body_bytes as u64 {
            return Err(Error::ResponseTooLarge);
        }
        let take = usize::try_from(size).map_err(|_| Error::ResponseTooLarge)?;
        let new_len = received.checked_add(take).ok_or(Error::ResponseTooLarge)?;
        if new_len > req.limits.max_body_bytes {
            return Err(Error::ResponseTooLarge);
        }
        let mut remaining = take;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            src.read_exact(&mut chunk[..n], &req.cancel, idle_timeout)?;
            writer.write_all(&chunk[..n]).map_err(|_| Error::Io)?;
            received += n;
            remaining -= n;
            req.report_body(received as u64, None);
        }
        let mut crlf = [0u8; 2];
        src.read_exact(&mut crlf, &req.cancel, idle_timeout)?;
        if crlf != *b"\r\n" {
            return Err(Error::InvalidResponse);
        }
    }
}

struct ChunkSrc<'a> {
    transport: &'a mut dyn Transport,
    prefix: Vec<u8>,
    pos: usize,
}

impl ChunkSrc<'_> {
    fn read_byte(&mut self, cancel: &CancelToken, idle_timeout: Duration) -> Result<u8, Error> {
        if self.pos < self.prefix.len() {
            let b = self.prefix[self.pos];
            self.pos += 1;
            return Ok(b);
        }
        let mut one = [0u8; 1];
        let n = read_watch(self.transport, &mut one, cancel, idle_timeout)?;
        if n == 0 {
            return Err(Error::InvalidResponse);
        }
        Ok(one[0])
    }

    fn read_exact(&mut self, buf: &mut [u8], cancel: &CancelToken, idle_timeout: Duration) -> Result<(), Error> {
        let mut filled = 0usize;
        if self.pos < self.prefix.len() {
            let take = (self.prefix.len() - self.pos).min(buf.len());
            buf[..take].copy_from_slice(&self.prefix[self.pos..self.pos + take]);
            self.pos += take;
            filled = take;
        }
        while filled < buf.len() {
            let n = read_watch(self.transport, &mut buf[filled..], cancel, idle_timeout)?;
            if n == 0 {
                return Err(Error::InvalidResponse);
            }
            filled = filled.checked_add(n).ok_or(Error::ResponseTooLarge)?;
        }
        Ok(())
    }

    fn read_line(
        &mut self,
        max: usize,
        cancel: &CancelToken,
        idle_timeout: Duration,
    ) -> Result<String, Error> {
        let mut line = Vec::new();
        loop {
            let b = self.read_byte(cancel, idle_timeout)?;
            if b == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                    return String::from_utf8(line).map_err(|_| Error::InvalidResponse);
                }
                return Err(Error::InvalidResponse);
            }
            line.push(b);
            if line.len() > max {
                return Err(Error::ResponseTooLarge);
            }
        }
    }
}

// ----------------------------------------------------------- watch / i/o

fn check_watch(cancel: &CancelToken, deadline: Instant) -> Result<(), Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Error::Timeout);
    }
    Ok(())
}

fn remaining(deadline: Instant) -> Result<Duration, Error> {
    deadline.checked_duration_since(Instant::now()).ok_or(Error::Timeout)
}

fn expect_eof(
    transport: &mut dyn Transport,
    cancel: &CancelToken,
    idle_timeout: Duration,
) -> Result<(), Error> {
    let mut tmp = [0u8; 32];
    match read_watch(transport, &mut tmp, cancel, idle_timeout) {
        // After a complete chunked terminator (`0\r\n...\r\n`), any peer close
        // (clean EOF, TCP RST, or TLS close without close_notify which read_watch
        // reports as InvalidResponse) ends the response cleanly; trailing bytes
        // are still rejected.
        Ok(0) | Err(Error::Reset) | Err(Error::InvalidResponse) => Ok(()),
        Ok(_) => Err(Error::InvalidResponse),
        Err(e) => Err(e),
    }
}

fn read_watch(
    transport: &mut dyn Transport,
    buf: &mut [u8],
    cancel: &CancelToken,
    idle_timeout: Duration,
) -> Result<usize, Error> {
    let mut deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
    loop {
        check_watch(cancel, deadline)?;
        let slice = remaining(deadline)?.min(IO_SLICE);
        transport.tcp().set_read_timeout(Some(slice)).map_err(|_| Error::Io)?;
        let activity = transport.activity();
        let result = transport.read(buf);
        if transport.activity() != activity {
            deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
        }
        match result {
            Ok(n) => return Ok(n),
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::ConnectionReset
                    || e.kind() == std::io::ErrorKind::BrokenPipe =>
            {
                return Err(Error::Reset);
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(Error::InvalidResponse);
            }
            Err(_) => return Err(Error::Io),
        }
    }
}

fn write_all_watch(
    transport: &mut dyn Transport,
    mut buf: &[u8],
    cancel: &CancelToken,
    idle_timeout: Duration,
) -> Result<(), Error> {
    let mut deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
    while !buf.is_empty() {
        check_watch(cancel, deadline)?;
        let slice = remaining(deadline)?.min(IO_SLICE);
        transport.tcp().set_write_timeout(Some(slice)).map_err(|_| Error::Io)?;
        let activity = transport.activity();
        let result = transport.write(buf);
        if transport.activity() != activity {
            deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
        }
        match result {
            Ok(0) => return Err(Error::Io),
            Ok(n) => {
                buf = &buf[n..];
                deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => return Err(Error::Io),
        }
    }
    Ok(())
}

fn write_flush_watch(
    transport: &mut dyn Transport,
    cancel: &CancelToken,
    idle_timeout: Duration,
) -> Result<(), Error> {
    let mut deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
    loop {
        check_watch(cancel, deadline)?;
        let slice = remaining(deadline)?.min(IO_SLICE);
        transport.tcp().set_write_timeout(Some(slice)).map_err(|_| Error::Io)?;
        let activity = transport.activity();
        match transport.flush() {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                if transport.activity() != activity {
                    deadline = Instant::now().checked_add(idle_timeout).ok_or(Error::Timeout)?;
                }
                continue;
            }
            Err(_) => return Err(Error::Io),
        }
    }
}

#[cfg(test)]
mod connect_addr_tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
    #[test]
    fn pure_tls_checks_entropy_and_deadline_before_dial() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = parse_url(&format!("https://{}/", listener.local_addr().unwrap())).unwrap();
        let token = CancelToken::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(pure_tls::connect(&url, &token, deadline, |_| Err(std::io::ErrorKind::Other.into())).err(), Some(Error::Connect));
        assert_eq!(pure_tls::connect(&url, &token, Instant::now(), |_| unreachable!()).err(), Some(Error::Timeout));
        token.cancel();
        assert_eq!(pure_tls::connect(&url, &token, deadline, |_| unreachable!()).err(), Some(Error::Cancelled));
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
    #[test]
    fn pure_tls_refuses_an_untrusted_loopback_peer() {
        use makepad_os_net::{crypto, tls13::{TlsStream, TlsServerConfig}};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let req = Request::get(format!("https://{}/", listener.local_addr().unwrap()));
        let key_x963 = crypto::p256_key_from_secret(&[3; 32]).unwrap();
        let cert_der = crypto::build_p256_x509_cert(&key_x963, "loopback.invalid", None);
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_millis(800))).unwrap();
            let config = TlsServerConfig { key_x963, cert_der };
            assert!(TlsStream::accept(socket, config, &[7; 96]).is_err());
        });
        assert_eq!(request_no_redirect(req).err(), Some(Error::Connect));
        server.join().unwrap();
    }

    #[test]
    fn try_connect_addrs_uses_later_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok = listener.local_addr().unwrap();
        let refused = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let stream = try_connect_addrs([refused, ok], deadline).expect("second addr");
        drop(stream);
    }
}

#[cfg(all(
    test, any(target_os = "macos", target_os = "ios", target_os = "tvos"),
    not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))
))]
mod apple_read_tests {
    use super::apple_tls::{map_apple_read, map_apple_read_with_pending};
    use makepad_apple_sys::{errSSLClosedAbort, errSSLClosedGraceful};

    #[test]
    fn graceful_close_keeps_processed_bytes() {
        let n = map_apple_read(errSSLClosedGraceful, 7).expect("bytes");
        assert_eq!(n, 7);
        let eof = map_apple_read(errSSLClosedGraceful, 0).expect("eof");
        assert_eq!(eof, 0);
    }

    #[test]
    fn abort_and_no_notify_deliver_decrypted_bytes_before_surfacing_error() {
        let mut pending = None;
        assert_eq!(map_apple_read_with_pending(errSSLClosedAbort, 42, &mut pending).unwrap(), 42);
        assert_eq!(pending, Some(errSSLClosedAbort));
        let err = map_apple_read(pending.take().unwrap(), 0).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);

        assert_eq!(map_apple_read_with_pending(-9816, 19, &mut pending).unwrap(), 19);
        assert_eq!(pending, Some(-9816));
        let err = map_apple_read(pending.take().unwrap(), 0).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }
}

}

// -------------------------------------------------------------- WinHTTP

#[cfg(all(
    windows, not(target_arch = "wasm32"),
    not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))
))]
mod native {
use super::*;

const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_DISABLE_REDIRECTS: u32 = 0x0000_0002;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_QUERY_FLAG_TRAILERS: u32 = 0x0200_0000;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_WINHTTP_HEADER_NOT_FOUND: u32 = 12150;

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        user_agent: *const u16,
        access_type: u32,
        proxy_name: *const u16,
        proxy_bypass: *const u16,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn WinHttpConnect(
        session: *mut std::ffi::c_void,
        server_name: *const u16,
        server_port: u16,
        reserved: u32,
    ) -> *mut std::ffi::c_void;
    fn WinHttpOpenRequest(
        connect: *mut std::ffi::c_void,
        verb: *const u16,
        object_name: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn WinHttpSetTimeouts(
        handle: *mut std::ffi::c_void,
        resolve_timeout: i32,
        connect_timeout: i32,
        send_timeout: i32,
        receive_timeout: i32,
    ) -> i32;
    fn WinHttpSetOption(
        handle: *mut std::ffi::c_void,
        option: u32,
        buffer: *mut std::ffi::c_void,
        buffer_len: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        request: *mut std::ffi::c_void,
        headers: *const u16,
        headers_len: u32,
        optional: *mut std::ffi::c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(
        request: *mut std::ffi::c_void,
        reserved: *mut std::ffi::c_void,
    ) -> i32;
    fn WinHttpQueryHeaders(
        request: *mut std::ffi::c_void,
        info_level: u32,
        name: *const u16,
        buffer: *mut std::ffi::c_void,
        buffer_len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(
        request: *mut std::ffi::c_void,
        buffer: *mut std::ffi::c_void,
        bytes_to_read: u32,
        bytes_read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct OnceHandle {
    ptr: std::sync::atomic::AtomicPtr<std::ffi::c_void>,
}

impl OnceHandle {
    fn new(ptr: *mut std::ffi::c_void) -> OnceHandle {
        OnceHandle { ptr: std::sync::atomic::AtomicPtr::new(ptr) }
    }
    fn load(&self) -> *mut std::ffi::c_void {
        self.ptr.load(Ordering::Acquire)
    }
    fn close_once(&self) -> bool {
        let p = self.ptr.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if p.is_null() {
            false
        } else {
            unsafe {
                let _ = WinHttpCloseHandle(p);
            }
            true
        }
    }
}

impl Drop for OnceHandle {
    fn drop(&mut self) {
        self.close_once();
    }
}

const WATCH_NONE: u8 = 0;
const WATCH_CANCEL: u8 = 1;
const ERROR_WINHTTP_TIMEOUT: u32 = 12002;

struct SharedRequest {
    ptr: std::sync::atomic::AtomicPtr<std::ffi::c_void>,
    kind: std::sync::atomic::AtomicU8,
}

impl SharedRequest {
    fn new(ptr: *mut std::ffi::c_void) -> Arc<SharedRequest> {
        Arc::new(SharedRequest {
            ptr: std::sync::atomic::AtomicPtr::new(ptr),
            kind: std::sync::atomic::AtomicU8::new(WATCH_NONE),
        })
    }
    fn load(&self) -> *mut std::ffi::c_void {
        self.ptr.load(Ordering::Acquire)
    }
    fn close(&self, kind: u8) {
        let p = self.ptr.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !p.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(p);
            }
        }
        let _ = self.kind.compare_exchange(
            WATCH_NONE,
            kind,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    fn classify(&self, cancel: &CancelToken) -> Error {
        classify_watchdog_failure(
            self.kind.load(Ordering::Acquire),
            cancel.is_cancelled(),
            unsafe { GetLastError() } == ERROR_WINHTTP_TIMEOUT,
        )
    }
    fn invoke<T>(
        &self,
        cancel: &CancelToken,
        f: impl FnOnce(*mut std::ffi::c_void) -> T,
    ) -> Result<T, Error> {
        let p = self.load();
        if p.is_null() {
            return Err(self.classify(cancel));
        }
        let out = f(p);
        if self.load().is_null() {
            return Err(self.classify(cancel));
        }
        Ok(out)
    }
}

impl Drop for SharedRequest {
    fn drop(&mut self) {
        self.close(WATCH_NONE);
    }
}

fn timeout_ms(timeout: Duration) -> Result<i32, Error> {
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    if ms <= 0 {
        Err(Error::Timeout)
    } else {
        Ok(ms)
    }
}

pub(super) fn fetch(req: &Request, url: &ParsedUrl, writer: &mut dyn std::io::Write) -> Result<Response, Error> {
    if req.cancel.is_cancelled() { return Err(Error::Cancelled); }
    // Windows cleartext: only literal loopback IPs. No sync DNS before the
    // watchdog covers the hop — `localhost` must be spelled as 127.0.0.1/::1.
    if !url.https && !is_literal_loopback_host(&url.host) {
        return Err(Error::CleartextForbidden);
    }
    let user_agent = wide_null(req.user_agent.as_deref().unwrap_or(USER_AGENT));
    let session = unsafe {
        WinHttpOpen(
            user_agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if session.is_null() {
        return Err(Error::Connect);
    }
    let session = OnceHandle::new(session);
    let connect_ms = timeout_ms(req.limits.connect_timeout)?;
    let idle_ms = timeout_ms(req.limits.idle_timeout)?;
    if unsafe { WinHttpSetTimeouts(session.load(), connect_ms, connect_ms, idle_ms, idle_ms) } == 0 {
        return Err(Error::Connect);
    }
    let host = wide_null(&url.host);
    let connect = unsafe { WinHttpConnect(session.load(), host.as_ptr(), url.port, 0) };
    if connect.is_null() {
        return Err(Error::Connect);
    }
    let connect = OnceHandle::new(connect);
    if req.cancel.is_cancelled() { return Err(Error::Cancelled); }
    let verb = wide_null(req.method.as_str());
    let target = wide_null(&url.target);
    let request = unsafe {
        WinHttpOpenRequest(
            connect.load(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            if url.https { WINHTTP_FLAG_SECURE } else { 0 },
        )
    };
    if request.is_null() {
        return Err(Error::Connect);
    }
    let request = SharedRequest::new(request);
    let mut disabled = WINHTTP_DISABLE_REDIRECTS;
    if unsafe {
        WinHttpSetOption(
            request.load(),
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&mut disabled as *mut u32).cast::<std::ffi::c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    } == 0
    {
        return Err(Error::Io);
    }
    let mut header_block = String::from("Accept-Encoding: identity\r\n");
    if !header_names_contain(&req.headers, "accept") {
        header_block.push_str("Accept: */*\r\n");
    }
    for (name, value) in &req.headers {
        header_block.push_str(name);
        header_block.push_str(": ");
        header_block.push_str(value);
        header_block.push_str("\r\n");
    }
    let headers = wide_null(&header_block);
    let body_len = u32::try_from(req.body.len()).map_err(|_| Error::InvalidHeader)?;
    let body_ptr = if req.body.is_empty() {
        std::ptr::null_mut()
    } else {
        req.body.as_ptr() as *mut std::ffi::c_void
    };
    if req.cancel.is_cancelled() { return Err(Error::Cancelled); }
    let watchdog = WinHttpWatchdog::start(request.clone(), req.cancel.clone())?;
    let fail = || request.classify(&req.cancel);
    let ok = request.invoke(&req.cancel, |p| unsafe {
        WinHttpSendRequest(p, headers.as_ptr(), u32::MAX, body_ptr, body_len, body_len, 0)
    })?;
    if ok == 0 {
        return Err(fail());
    }
    let ok = request.invoke(&req.cancel, |p| unsafe {
        WinHttpReceiveResponse(p, std::ptr::null_mut())
    })?;
    if ok == 0 {
        return Err(fail());
    }
    let mut status = 0u32;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    let ok = request.invoke(&req.cancel, |p| unsafe {
        WinHttpQueryHeaders(
            p,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status as *mut u32).cast::<std::ffi::c_void>(),
            &mut status_len,
            std::ptr::null_mut(),
        )
    })?;
    if ok == 0 {
        return Err(fail());
    }
    let status = u16::try_from(status).map_err(|_| Error::InvalidResponse)?;
    if (100..200).contains(&status) {
        return Err(Error::InvalidResponse);
    }
    let raw = winhttp_raw_headers(&request, &req.cancel, req.limits.max_head_bytes)?;
    let parsed = parse_header_block(&raw, &req.limits)?;
    let ValidatedHeaders { headers, content_length, chunked } =
        validate_response_headers(parsed, &req.limits)?;
    let no_body = req.method.is_head() || status == 204 || status == 304;
    if !no_body && content_length.is_some_and(|len| len > req.limits.max_body_bytes as u64) {
        return Err(Error::ResponseTooLarge);
    }
    if !no_body {
        let received = winhttp_read_body(
            &request,
            req,
            content_length,
            writer,
        )?;
        if request.load().is_null() {
            return Err(fail());
        }
        if let Some(len) = content_length {
            if received != len {
                return Err(Error::InvalidResponse);
            }
        }
        if chunked {
            winhttp_validate_trailers(&request, &req.cancel, &req.limits)?;
        }
    }
    drop(watchdog);
    drop(request);
    drop(connect);
    drop(session);
    Ok(Response { status, headers, body: Vec::new() })
}

fn winhttp_validate_trailers(
    request: &SharedRequest,
    cancel: &CancelToken,
    limits: &Limits,
) -> Result<(), Error> {
    let mut byte_len = 0u32;
    let first = request.invoke(cancel, |p| unsafe {
        WinHttpQueryHeaders(
            p,
            WINHTTP_QUERY_RAW_HEADERS_CRLF | WINHTTP_QUERY_FLAG_TRAILERS,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut byte_len,
            std::ptr::null_mut(),
        )
    })?;
    if first == 0 {
        if request.load().is_null() {
            return Err(request.classify(cancel));
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_WINHTTP_HEADER_NOT_FOUND || byte_len == 0 {
            return Ok(());
        }
        if code != ERROR_INSUFFICIENT_BUFFER {
            return Err(Error::InvalidResponse);
        }
    }
    if byte_len as usize > limits.max_trailer_bytes {
        return Err(Error::ResponseTooLarge);
    }
    if byte_len < 2 {
        return Ok(());
    }
    let units = ((byte_len as usize) / 2)
        .checked_add(1)
        .ok_or(Error::ResponseTooLarge)?;
    let mut wide = vec![0u16; units];
    let ok = request.invoke(cancel, |p| unsafe {
        WinHttpQueryHeaders(
            p,
            WINHTTP_QUERY_RAW_HEADERS_CRLF | WINHTTP_QUERY_FLAG_TRAILERS,
            std::ptr::null(),
            wide.as_mut_ptr().cast::<std::ffi::c_void>(),
            &mut byte_len,
            std::ptr::null_mut(),
        )
    })?;
    if ok == 0 {
        return Err(request.classify(cancel));
    }
    let mut used = byte_len as usize / 2;
    while used > 0 && wide[used - 1] == 0 {
        used -= 1;
    }
    let raw = String::from_utf16_lossy(&wide[..used]);
    let mut count = 0usize;
    let mut bytes = 0usize;
    for line in raw.split("\r\n") {
        if line.is_empty() || line.starts_with("HTTP/") {
            continue;
        }
        count = count.checked_add(1).ok_or(Error::ResponseTooLarge)?;
        bytes = bytes.checked_add(line.len()).ok_or(Error::ResponseTooLarge)?;
        if count > limits.max_trailer_count || bytes > limits.max_trailer_bytes {
            return Err(Error::ResponseTooLarge);
        }
        validate_trailer_line(line)?;
    }
    Ok(())
}

struct WinHttpWatchdog {
    stop: std::sync::Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WinHttpWatchdog {
    fn start(
        request: Arc<SharedRequest>,
        cancel: CancelToken,
    ) -> Result<WinHttpWatchdog, Error> {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let join = std::thread::Builder::new()
            .name("makepad-winhttp-watch".into())
            .spawn(move || {
                while !stop2.load(Ordering::Acquire) {
                    if cancel.is_cancelled() {
                        request.close(WATCH_CANCEL);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            })
            .map_err(|_| Error::Io)?;
        Ok(WinHttpWatchdog { stop, join: Some(join) })
    }
}

impl Drop for WinHttpWatchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn winhttp_raw_headers(
    request: &SharedRequest,
    cancel: &CancelToken,
    max_head_bytes: usize,
) -> Result<String, Error> {
    let mut byte_len = 0u32;
    let first = request.invoke(cancel, |p| unsafe {
        WinHttpQueryHeaders(
            p,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut byte_len,
            std::ptr::null_mut(),
        )
    })?;
    if first == 0 {
        if request.load().is_null() {
            return Err(request.classify(cancel));
        }
        let code = unsafe { GetLastError() };
        if code != ERROR_INSUFFICIENT_BUFFER {
            return Err(Error::InvalidResponse);
        }
    }
    if byte_len < 2 {
        return Err(Error::InvalidResponse);
    }
    if byte_len as usize > max_head_bytes {
        return Err(Error::ResponseTooLarge);
    }
    let units = ((byte_len as usize) / 2)
        .checked_add(1)
        .ok_or(Error::ResponseTooLarge)?;
    if units.saturating_mul(2) > max_head_bytes.saturating_add(2) {
        return Err(Error::ResponseTooLarge);
    }
    let mut wide = vec![0u16; units];
    let ok = request.invoke(cancel, |p| unsafe {
        WinHttpQueryHeaders(
            p,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            std::ptr::null(),
            wide.as_mut_ptr().cast::<std::ffi::c_void>(),
            &mut byte_len,
            std::ptr::null_mut(),
        )
    })?;
    if ok == 0 {
        return Err(request.classify(cancel));
    }
    let mut used = byte_len as usize / 2;
    while used > 0 && wide[used - 1] == 0 {
        used -= 1;
    }
    Ok(String::from_utf16_lossy(&wide[..used]))
}

fn winhttp_read_body(
    request: &SharedRequest,
    req: &Request,
    total: Option<u64>,
    writer: &mut dyn std::io::Write,
) -> Result<u64, Error> {
    let cancel = &req.cancel;
    let max_body = req.limits.max_body_bytes;
    let mut received = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        if cancel.is_cancelled() { return Err(Error::Cancelled); }
        let mut read = 0u32;
        let read_len = capped_read_len(max_body, received, buf.len());
        let ok = request.invoke(cancel, |p| unsafe {
            WinHttpReadData(
                p,
                buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                read_len as u32,
                &mut read,
            )
        })?;
        if ok == 0 {
            return Err(request.classify(cancel));
        }
        if read == 0 {
            req.report_body(received as u64, total);
            return Ok(received as u64);
        }
        let n = read as usize;
        let new_len = received.checked_add(n).ok_or(Error::ResponseTooLarge)?;
        if new_len > max_body {
            return Err(Error::ResponseTooLarge);
        }
        writer.write_all(&buf[..n]).map_err(|_| Error::Io)?;
        received = new_len;
        req.report_body(received as u64, total);
    }
}

}

#[cfg(test)]
mod once_close {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn cleartext_requires_resolved_loopback_addrs() {
        assert!(is_literal_loopback_host("127.0.0.1"));
        assert!(is_literal_loopback_host("127.0.0.2"));
        assert!(is_literal_loopback_host("::1"));
        assert!(!is_literal_loopback_host("8.8.8.8"));
        assert!(is_localhost_name("localhost"));
        assert!(!is_literal_loopback_host("localhost"));
        assert!(cleartext_host_permitted("127.0.0.1"));
        #[cfg(target_os = "windows")]
        assert!(!cleartext_host_permitted("localhost"));
        #[cfg(not(target_os = "windows"))]
        assert!(cleartext_host_permitted("localhost"));
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 80);
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 80);
        assert!(cleartext_addrs_are_loopback(&[loopback]));
        assert!(!cleartext_addrs_are_loopback(&[public]));
        assert!(!cleartext_addrs_are_loopback(&[loopback, public]));
        assert!(!cleartext_addrs_are_loopback(&[]));
    }

    #[test]
    fn watchdog_failures_are_cancelled_or_timeout() {
        assert_eq!(classify_watchdog_failure(1, false, false), Error::Cancelled);
        assert_eq!(classify_watchdog_failure(2, false, false), Error::Timeout);
        assert_eq!(classify_watchdog_failure(0, true, false), Error::Cancelled);
        assert_eq!(classify_watchdog_failure(0, false, true), Error::Timeout);
        assert_eq!(classify_watchdog_failure(0, false, false), Error::Io);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod user_agent_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Serve one request on loopback and hand back its `User-Agent` value.
    fn served_user_agent(req: impl FnOnce(String) -> Request) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/ua", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            let head = String::from_utf8(head).unwrap();
            let values: Vec<&str> = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
                .map(|(_, value)| value.trim())
                .collect();
            assert_eq!(values.len(), 1, "exactly one User-Agent header: {head}");
            values[0].to_string()
        });
        let response = request_no_redirect(req(url)).expect("loopback response");
        assert_eq!(response.status, 200);
        server.join().unwrap()
    }

    #[test]
    fn user_agent_override_and_validation() {
        let sent = served_user_agent(|url| Request::get(url).user_agent("MakepadMail/0.1").unwrap());
        assert_eq!(sent, "MakepadMail/0.1", "the override reaches the wire");
        let sent = served_user_agent(Request::get);
        assert_eq!(sent, USER_AGENT, "no override keeps the default");
        for bad in ["bad\r\nheader", "", "tab\tinside", "caf\u{e9}"] {
            assert_eq!(
                Request::get("http://127.0.0.1/").user_agent(bad).err(),
                Some(Error::InvalidHeader),
                "{bad:?} is refused"
            );
        }
        assert_eq!(
            Request::get("http://127.0.0.1/").header("User-Agent", "x").err(),
            Some(Error::ReservedHeader),
            "the generic header path stays closed"
        );
    }
}
