use crate::http_server::HttpStream;
use std::io::prelude::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_ERROR_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const LOW_LEVEL_SECURITY_HEADERS: &str = "Cross-Origin-Opener-Policy: same-origin\r\n\
Cross-Origin-Embedder-Policy: require-corp\r\n";

/// An empty error reply must never be sniffed as a page or stored by a shared cache.
const ERROR_REPLY_HEADERS: &str = "X-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n";

/// Where a connection to a listener bound at `bound` goes, such as the one that wakes its
/// blocking `accept` on stop: its own address, or its family's loopback for a wildcard bind.
/// A connect to 0.0.0.0 or :: is no dial on every OS (Windows refuses it at once, so an
/// accept woken that way never wakes).
pub(crate) fn dial_addr(bound: SocketAddr) -> SocketAddr {
    let ip = match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, bound.port())
}

pub fn write_bytes_to_tcp_stream_no_error(tcp_stream: &mut TcpStream, bytes: &[u8]) -> bool {
    let bytes_total = bytes.len();
    let mut bytes_left = bytes_total;
    while bytes_left > 0 {
        let buf = &bytes[(bytes_total - bytes_left)..bytes_total];
        if let Ok(bytes_written) = tcp_stream.write(buf) {
            if bytes_written == 0 {
                return true;
            }
            bytes_left -= bytes_written;
        } else {
            return true;
        }
    }
    false
}

fn status_reason(code: u16) -> &'static str {
    match code {
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

/// Runs on the accept thread, which must return to accepting peers without draining input.
pub fn http_error_out<S: HttpStream>(mut tcp_stream: S, code: u16) {
    write_http_error(&mut tcp_stream, code, None, Instant::now() + HTTP_ERROR_WRITE_TIMEOUT);
    tcp_stream.close();
}

/// Writes the HTTP error and closes the connection. The write gets at least five
/// seconds, even if the request deadline has passed, and keeps any later deadline.
pub fn http_error_out_until<S: HttpStream>(
    mut tcp_stream: S,
    code: u16,
    allow: Option<&str>,
    deadline: Instant,
) {
    let write_deadline = deadline.max(Instant::now() + HTTP_ERROR_WRITE_TIMEOUT);
    if write_http_error(&mut tcp_stream, code, allow, write_deadline) {
        close_after_response(tcp_stream, deadline);
    } else {
        tcp_stream.close();
    }
}

fn http_error_head(code: u16, allow: Option<&str>) -> String {
    let (allow_prefix, methods, allow_end) = match allow {
        Some(methods) => ("Allow: ", methods, "\r\n"),
        None => ("", "", ""),
    };
    format!(
        "HTTP/1.1 {code} {}\r\n{LOW_LEVEL_SECURITY_HEADERS}{ERROR_REPLY_HEADERS}\
         {allow_prefix}{methods}{allow_end}Content-Length: 0\r\nConnection: close\r\n\r\n",
        status_reason(code)
    )
}

fn write_http_error<S: HttpStream>(
    tcp_stream: &mut S,
    code: u16,
    allow: Option<&str>,
    write_deadline: Instant,
) -> bool {
    write_bytes_to_tcp_stream_until(tcp_stream, http_error_head(code, allow).as_bytes(), write_deadline)
}

/// Closes after a response when request bytes may still be unread or on their way. Closing at once
/// makes the kernel answer those bytes with a reset, which can cost the peer the response.
/// Ends the response, then discards input until the peer's EOF, a read error or `deadline`.
pub fn close_after_response<S: HttpStream>(mut stream: S, deadline: Instant) {
    stream.finish_write();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let Some(wait) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        else { break };
        if stream.set_read_timeout(Some(wait)).is_err() { break }
        match stream.discard(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    stream.close();
}

pub fn write_bytes_to_tcp_stream_until<S: HttpStream>(
    tcp_stream: &mut S,
    bytes: &[u8],
    deadline: Instant,
) -> bool {
    let mut written = 0;
    while written < bytes.len() {
        let Some(wait) = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
        else {
            return false;
        };
        if tcp_stream.set_write_timeout(Some(wait)).is_err() {
            return false;
        }
        match tcp_stream.write(&bytes[written..]) {
            Ok(0) => return false,
            Ok(count) => written += count,
            Err(_) => return false,
        }
    }
    true
}

pub fn split_header_line<'a>(inp: &'a str, what: &str) -> Option<&'a str> {
    let line = inp.strip_suffix("\r\n").unwrap_or(inp);
    let (name, value) = line.split_once(':')?;
    name.eq_ignore_ascii_case(what.trim_end_matches([':', ' ']))
        .then(|| value.trim())
}

/// Parses a request-line remainder (`target HTTP/version`) without searching
/// past the target for `?`. Kept public for compatibility with older users.
pub fn parse_url_path(url: &str, append_index_html: bool) -> Option<(String, Option<String>)> {
    let mut fields = url.split_ascii_whitespace();
    let target = fields.next()?;
    let version = fields.next()?;
    if fields.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return None;
    }
    parse_origin_target(target, append_index_html)
}

fn parse_origin_target(target: &str, append_index_html: bool) -> Option<(String, Option<String>)> {
    if !target.starts_with('/')
        || target.starts_with("//")
        || target.contains('#')
        || target.bytes().any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return None;
    }
    let (path, search) = match target.split_once('?') {
        Some((path, search)) => (path, Some(search.to_string())),
        None => (target, None),
    };
    if path.is_empty() {
        return None;
    }
    let mut path = path.to_string();
    if append_index_html && path.ends_with('/') {
        path.push_str("index.html");
    }
    Some((path, search))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpHeadError {
    BadRequest,
    Timeout,
    TooLarge,
}

impl HttpHeadError {
    pub fn status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::Timeout => 408,
            Self::TooLarge => 431,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HttpServerHeaders {
    pub addr: SocketAddr,
    pub addr_text: String,
    pub lines: Vec<String>,
    pub verb: String,
    pub path: String,
    pub path_no_slash: String,
    pub search: Option<String>,
    pub content_length: Option<u64>,
    pub accept_encoding: Option<String>,
    pub sec_websocket_key: Option<String>,
}

pub const MAX_HEAD_BYTES: usize = 32 * 1024;
pub const MAX_HEADER_FIELDS: usize = 100;

fn find_head_end(buf: &[u8], search_from: usize) -> Option<usize> {
    let start = search_from.saturating_sub(3);
    buf[start..]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| start + p + 4)
}

fn set_remaining_read_timeout<S: HttpStream>(stream: &S, deadline: Instant) -> Result<(), HttpHeadError> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(HttpHeadError::Timeout)?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|_| HttpHeadError::BadRequest)
}

impl HttpServerHeaders {
    #[inline]
    pub fn view(&self) -> crate::runtime_handle::HttpServerHeadersView<'_> {
        crate::runtime_handle::HttpServerHeadersView {
            addr_text: &self.addr_text,
            verb: &self.verb,
            path: &self.path,
            path_no_slash: &self.path_no_slash,
            has_search: self.search.is_some(),
            search: self.search.as_deref().unwrap_or_default(),
            has_content_length: self.content_length.is_some(),
            content_length: self.content_length.unwrap_or_default(),
            has_accept_encoding: self.accept_encoding.is_some(),
            accept_encoding: self.accept_encoding.as_deref().unwrap_or_default(),
            has_sec_websocket_key: self.sec_websocket_key.is_some(),
            sec_websocket_key: self.sec_websocket_key.as_deref().unwrap_or_default(),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.lines
            .iter()
            .skip(1)
            .find_map(|line| split_header_line(line, name))
    }

    pub fn from_tcp_stream<S: HttpStream>(tcp_stream: &mut S) -> Option<(HttpServerHeaders, Vec<u8>)> {
        Self::from_tcp_stream_until(tcp_stream, Instant::now() + HTTP_READ_TIMEOUT).ok()
    }

    pub fn from_tcp_stream_until<S: HttpStream>(
        tcp_stream: &mut S,
        deadline: Instant,
    ) -> Result<(HttpServerHeaders, Vec<u8>), HttpHeadError> {
        let addr = tcp_stream.peer_addr().map_err(|_| HttpHeadError::BadRequest)?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut searched = 0;
        let head_end = loop {
            if let Some(end) = find_head_end(&buf, searched) {
                break end;
            }
            if buf.len() >= MAX_HEAD_BYTES {
                return Err(HttpHeadError::TooLarge);
            }
            searched = buf.len();
            set_remaining_read_timeout(tcp_stream, deadline)?;
            match tcp_stream.read(&mut chunk) {
                Ok(0) => return Err(HttpHeadError::BadRequest),
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > MAX_HEAD_BYTES {
                        return Err(HttpHeadError::TooLarge);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err(HttpHeadError::Timeout)
                }
                Err(_) => return Err(HttpHeadError::BadRequest),
            }
        };

        let head = std::str::from_utf8(&buf[..head_end - 2])
            .map_err(|_| HttpHeadError::BadRequest)?;
        let body_prefix = buf[head_end..].to_vec();
        let mut raw_lines = head.split_inclusive("\r\n");
        let request_line = raw_lines.next().ok_or(HttpHeadError::BadRequest)?;
        let request_line = request_line
            .strip_suffix("\r\n")
            .ok_or(HttpHeadError::BadRequest)?;
        if request_line.len() > 4096 {
            return Err(HttpHeadError::TooLarge);
        }
        let mut fields = request_line.split_ascii_whitespace();
        let verb = fields.next().ok_or(HttpHeadError::BadRequest)?;
        let target = fields.next().ok_or(HttpHeadError::BadRequest)?;
        let version = fields.next().ok_or(HttpHeadError::BadRequest)?;
        if fields.next().is_some()
            || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
            || verb.is_empty()
            || !verb
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        {
            return Err(HttpHeadError::BadRequest);
        }

        let mut lines = vec![format!("{request_line}\r\n")];
        let mut content_length = None;
        let mut accept_encoding = None;
        let mut sec_websocket_key = None;
        let mut saw_transfer_encoding = false;
        let mut header_count = 0usize;
        for raw in raw_lines {
            if raw == "\r\n" {
                continue;
            }
            header_count += 1;
            if raw.len() > 4096 || header_count > MAX_HEADER_FIELDS {
                return Err(HttpHeadError::TooLarge);
            }
            let line = raw.strip_suffix("\r\n").ok_or(HttpHeadError::BadRequest)?;
            if line.starts_with([' ', '\t']) {
                return Err(HttpHeadError::BadRequest);
            }
            let (name, value) = line.split_once(':').ok_or(HttpHeadError::BadRequest)?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
                || value.bytes().any(|byte| byte == 0 || byte == b'\r' || byte == b'\n')
            {
                return Err(HttpHeadError::BadRequest);
            }
            let value = value.trim_matches([' ', '\t']);
            if name.eq_ignore_ascii_case("content-length") {
                if content_length.is_some()
                    || value.is_empty()
                    || !value.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(HttpHeadError::BadRequest);
                }
                content_length = Some(value.parse().map_err(|_| HttpHeadError::BadRequest)?);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                saw_transfer_encoding = true;
            } else if name.eq_ignore_ascii_case("accept-encoding") {
                if accept_encoding.is_none() {
                    accept_encoding = Some(value.to_string());
                }
            } else if name.eq_ignore_ascii_case("sec-websocket-key") {
                if sec_websocket_key.is_some() {
                    return Err(HttpHeadError::BadRequest);
                }
                sec_websocket_key = Some(value.to_string());
            }
            lines.push(raw.to_string());
        }
        if saw_transfer_encoding {
            return Err(HttpHeadError::BadRequest);
        }

        let is_websocket_upgrade = verb == "GET"
            && sec_websocket_key.is_some()
            && lines.iter().skip(1).any(|line| {
                split_header_line(line, "Upgrade")
                    .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
            });
        let path = parse_origin_target(target, !is_websocket_upgrade)
            .ok_or(HttpHeadError::BadRequest)?;
        let path_no_slash = path
            .0
            .strip_prefix('/')
            .ok_or(HttpHeadError::BadRequest)?
            .to_string();
        Ok((
            HttpServerHeaders {
                addr,
                addr_text: addr.to_string(),
                verb: verb.to_string(),
                path_no_slash,
                path: path.0,
                search: path.1,
                lines,
                content_length,
                accept_encoding,
                sec_websocket_key,
            },
            body_prefix,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        close_after_response, http_error_head, http_error_out_until, parse_url_path, HttpHeadError,
        HttpServerHeaders, MAX_HEAD_BYTES, MAX_HEADER_FIELDS,
    };
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    fn parse_head(
        request: &[u8],
    ) -> Result<(HttpServerHeaders, Vec<u8>), HttpHeadError> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind HTTP parser fixture");
        let addr = listener.local_addr().unwrap();
        let bytes = request.to_vec();
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(&bytes).unwrap();
        });
        let (mut server, _) = listener.accept().unwrap();
        let result = HttpServerHeaders::from_tcp_stream_until(
            &mut server,
            Instant::now() + Duration::from_secs(2),
        );
        client.join().unwrap();
        result
    }

    #[test]
    fn layer_error_replies_are_never_sniffed_or_stored() {
        for (code, reason) in [
            (400, "Bad Request"),
            (404, "Not Found"),
            (405, "Method Not Allowed"),
            (408, "Request Timeout"),
            (411, "Length Required"),
            (413, "Content Too Large"),
            (415, "Unsupported Media Type"),
            (431, "Request Header Fields Too Large"),
            (500, "Internal Server Error"),
            (501, "Not Implemented"),
            (503, "Service Unavailable"),
            (504, "Gateway Timeout"),
        ] {
            for allow in [None, Some("GET, HEAD, OPTIONS")] {
                let head = http_error_head(code, allow);
                let mut lines = head.split("\r\n");
                let status = format!("HTTP/1.1 {code} {reason}");
                assert_eq!(lines.next(), Some(status.as_str()), "{code} status line");
                for header in [
                    "Cross-Origin-Opener-Policy: same-origin",
                    "Cross-Origin-Embedder-Policy: require-corp",
                    "X-Content-Type-Options: nosniff",
                    "Cache-Control: no-store",
                ] {
                    assert_eq!(lines.next(), Some(header), "{code} must carry one {header} in order");
                }
                if let Some(methods) = allow {
                    let header = format!("Allow: {methods}");
                    assert_eq!(lines.next(), Some(header.as_str()), "{code} must carry the supplied Allow");
                }
                assert!(
                    lines.eq(["Content-Length: 0", "Connection: close", "", ""]),
                    "{code} with Allow {allow:?} must end with zero length, close, and an empty body"
                );
            }
        }
    }

    #[test]
    fn early_error_close_delivers_the_response_and_ends_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let worker = std::thread::spawn(move || {
            http_error_out_until(server, 413, None, Instant::now() + Duration::from_secs(10));
        });

        let chunk = [0u8; 64 * 1024];
        client.write_all(&chunk).expect("request bytes the server never reads");
        let mut response = Vec::new();
        client.read_to_end(&mut response)
            .expect("the response and a clean EOF reach a client with unread bytes on the server");
        assert!(response.starts_with(b"HTTP/1.1 413 Content Too Large\r\n"), "client receives the 413 response");
        for _ in 0..256 {
            client.write_all(&chunk)
                .expect("a peer that keeps sending after the response is drained, not reset");
        }
        client.shutdown(Shutdown::Write).expect("client can half-close after sending");
        let additional = client.read_to_end(&mut response).expect("client still reads a clean EOF after half-close");
        assert_eq!(additional, 0, "no more response bytes follow the first EOF");
        worker.join().expect("server finishes after the client's EOF");

        let mut idle_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            close_after_response(server, Instant::now() + Duration::from_millis(50));
            done.send(()).unwrap();
        });
        finished.recv_timeout(Duration::from_secs(5))
            .expect("the deadline ends the drain while the peer is still open");
        let mut bytes = Vec::new();
        idle_client.read_to_end(&mut bytes).expect("the idle peer reads a clean EOF");
        assert!(bytes.is_empty(), "the idle peer receives no bytes during close");
        worker.join().expect("server finishes with the idle peer still open");
    }

    #[test]
    fn body_sent_with_the_headers_is_returned_not_swallowed() {
        let (headers, body) = parse_head(
            b"POST /pair HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello",
        ).expect("parse request head and body prefix");
        assert_eq!(headers.lines.len(), 3);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn strict_request_line_and_origin_form() {
        for bad in [
            &b"GET /x HTTP/1.1?q\r\nHost: x\r\n\r\n"[..],
            &b"GET  HTTP/1.1\r\nHost: x\r\n\r\n"[..],
            &b"GET https://example.test/x HTTP/1.1\r\nHost: x\r\n\r\n"[..],
            &b"GET //example.test/x HTTP/1.1\r\nHost: x\r\n\r\n"[..],
            &b"GET /x HTTP/1.1 extra\r\nHost: x\r\n\r\n"[..],
        ] {
            let result = parse_head(bad);
            assert_eq!(result.unwrap_err(), HttpHeadError::BadRequest);
        }
    }

    #[test]
    fn duplicate_length_and_transfer_encoding_are_rejected() {
        let duplicate =
            parse_head(b"POST /x HTTP/1.1\r\nContent-Length:5\r\nContent-Length: 5\r\n\r\n");
        assert_eq!(duplicate.unwrap_err(), HttpHeadError::BadRequest);
        let chunked =
            parse_head(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert_eq!(chunked.unwrap_err(), HttpHeadError::BadRequest);
    }

    #[test]
    fn request_header_byte_and_field_ceilings_are_enforced() {
        let too_many = format!(
            "GET / HTTP/1.1\r\n{}\r\n",
            (0..=MAX_HEADER_FIELDS)
                .map(|index| format!("X-{index}: x\r\n"))
                .collect::<String>()
        );
        let too_many = parse_head(too_many.as_bytes());
        assert_eq!(too_many.unwrap_err(), HttpHeadError::TooLarge);

        let oversized = format!("GET / HTTP/1.1\r\nX-Large: {}\r\n\r\n", "x".repeat(MAX_HEAD_BYTES));
        let oversized = parse_head(oversized.as_bytes());
        assert_eq!(oversized.unwrap_err(), HttpHeadError::TooLarge);
    }

    #[test]
    fn appends_index_and_splits_query_inside_target_only() {
        assert_eq!(
            parse_url_path("/ui/?x=1 HTTP/1.1\r\n", true),
            Some(("/ui/index.html".to_string(), Some("x=1".to_string())))
        );
        assert_eq!(parse_url_path("/x HTTP/1.1?q", true), None);
    }
}

/// A second handle on a TCP socket that stays in this process. Every other socket std makes is
/// not inheritable, but what `try_clone` returns is on Windows, and `Command` passes every
/// inheritable handle on: a run that outlived its devhub hub kept that hub's links open, so the
/// peer heard no close and called a process that was gone until the run ended (a Windows node
/// "down" for up to 10 min per hub restart, 11-04). Elsewhere a clone closes on exec.
pub fn clone_tcp(s: &std::net::TcpStream) -> std::io::Result<std::net::TcpStream> {
    let clone = s.try_clone()?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT};
        unsafe { SetHandleInformation(HANDLE(clone.as_raw_socket() as *mut core::ffi::c_void), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
            .map_err(|_| std::io::Error::last_os_error())?;
    }
    Ok(clone)
}

#[cfg(all(test, windows))]
mod clone_tcp_tests {
    use std::io::Read;
    use std::process::{Command, Stdio};

    /// The peer of a connection hears its close at once, whatever this process started while it
    /// held a clone of it. A run that inherited the clone holds the connection open instead.
    #[test]
    fn a_run_holds_no_clone_of_a_socket() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let closes = |clone: fn(&std::net::TcpStream) -> std::io::Result<std::net::TcpStream>| {
            let mut peer = std::net::TcpStream::connect(addr).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            let cloned = clone(&accepted).unwrap();
            let mut run = Command::new("ping").args(["-n", "30", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            drop(cloned);
            drop(accepted);
            peer.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
            let closed = peer.read(&mut [0u8; 1]).is_ok_and(|n| n == 0);
            let _ = run.kill();
            let _ = run.wait();
            closed
        };
        assert!(!closes(std::net::TcpStream::try_clone), "what try_clone returns is inheritable here: the run holds it");
        assert!(closes(super::clone_tcp));
    }
}
