//! One worker-side HTTP/1.1 exchange, with no redirects or ambient credentials.

use crate::{ArtifactDesc, MshValue};
use makepad_bounded_http::{self as http, BodyState, ChunkPhase, Head, Method, Transport};
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

/// A buffered response needs a byte budget before its length can be trusted.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub body_bytes: u64,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { body_bytes: 64 * 1024 * 1024, timeout: Duration::from_secs(30) }
    }
}

const IO_SLICE: Duration = Duration::from_millis(250);

/// Execute a plain HTTP request. HTTPS requires a TLS provider.
pub fn request(method: &str, url: &str, body: &[u8], cancel: &AtomicBool) -> Result<MshValue, String> {
    Limits::default().request(method, url, body, cancel)
}

impl Limits {
    pub fn request(self, method: &str, url: &str, body: &[u8], cancel: &AtomicBool) -> Result<MshValue, String> {
        let deadline = Instant::now().checked_add(self.timeout).ok_or("invalid HTTP timeout")?;
        check(cancel, deadline)?;
        let request = Request::new(method, url, body.len())?;
        let addresses = (request.host, request.port).to_socket_addrs().map_err(|e| e.to_string())?;
        let mut failure = "HTTP host has no addresses".to_owned();
        for address in addresses {
            check(cancel, deadline)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let stream = match TcpStream::connect_timeout(&address, remaining) {
                Ok(stream) => stream,
                Err(e) => {
                    failure = e.to_string();
                    continue;
                }
            };
            stream.set_write_timeout(Some(IO_SLICE)).map_err(|e| e.to_string())?;
            stream.set_read_timeout(Some(IO_SLICE)).map_err(|e| e.to_string())?;
            let mut connection = Connection { stream: BufReader::new(stream), cancel, deadline };
            connection.write_all(request.wire.as_bytes()).map_err(|e| e.to_string())?;
            connection.write_all(body).map_err(|e| e.to_string())?;
            return connection.response(request.head, self.body_bytes);
        }
        check(cancel, deadline)?;
        Err(failure)
    }
}

struct Request<'a> {
    host: &'a str,
    port: u16,
    wire: String,
    head: Head,
}

impl<'a> Request<'a> {
    fn new(method: &str, url: &'a str, length: usize) -> Result<Self, String> {
        let rest = url.strip_prefix("http://").ok_or("expected http:// URL (TLS unavailable)")?;
        if !method.bytes().all(|c| c.is_ascii_alphabetic()) || !rest.bytes().all(|c| c.is_ascii_graphic()) {
            return Err("invalid HTTP method or URL".into());
        }
        let rest = rest.split_once('#').map_or(rest, |(url, _)| url);
        let (authority, target) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let (host, port) = if let Some(address) = authority.strip_prefix('[') {
            let (host, suffix) = address.split_once(']').ok_or("missing ] in HTTP URL")?;
            host.parse::<Ipv6Addr>().map_err(|_| "invalid IPv6 address")?;
            (host, if suffix.is_empty() { None } else { Some(suffix.strip_prefix(':').ok_or("invalid HTTP port")?) })
        } else {
            let (host, port) = authority.split_once(':').map_or((authority, None), |(h, p)| (h, Some(p)));
            if host.is_empty() || !host.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-')) {
                return Err("invalid HTTP host (userinfo is forbidden)".into());
            }
            (host, port)
        };
        let port = port.unwrap_or("80").parse::<u16>().map_err(|_| "invalid HTTP port")?;
        let slash = if target.starts_with('/') { "" } else { "/" };
        let mut wire = format!("{} {slash}{target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Length: {length}",
            method.to_ascii_uppercase());
        let head = http::parse_head(wire.as_bytes()).map_err(|(_, message)| message.to_owned())?;
        wire.push_str("\r\n\r\n");
        Ok(Self { host, port, wire, head })
    }
}

fn check(cancel: &AtomicBool, deadline: Instant) -> Result<(), &'static str> {
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled");
    }
    if Instant::now() >= deadline {
        return Err("HTTP request timed out");
    }
    Ok(())
}

struct Connection<'a, S> {
    stream: BufReader<S>,
    cancel: &'a AtomicBool,
    deadline: Instant,
}

// Keep the deadline and cancellation checks active inside the shared chunk decoder.
impl<S: Transport> Read for Connection<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            check(self.cancel, self.deadline).map_err(io::Error::other)?;
            match self.stream.read(buf) {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                result => return result,
            }
        }
    }
}

impl<S: Transport> Write for Connection<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            check(self.cancel, self.deadline).map_err(io::Error::other)?;
            match self.stream.get_mut().write(buf) {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.get_mut().flush()
    }
}

impl<S: Transport> Transport for Connection<'_, S> {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.get_ref().set_read_timeout(timeout)
    }

    fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.stream.get_ref().set_nonblocking(value)
    }

    fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.stream.get_ref().peer_addr()
    }
}

impl<S: Transport> Connection<'_, S> {
    fn line(&mut self, remaining: &mut usize) -> Result<String, String> {
        let mut line = Vec::new();
        loop {
            *remaining = remaining.checked_sub(1).ok_or("HTTP response head too large")?;
            let mut byte = [0];
            self.read_exact(&mut byte).map_err(|e| e.to_string())?;
            match byte[0] {
                b'\n' if line.pop() == Some(b'\r') => break,
                b'\n' => return Err("invalid HTTP line ending".into()),
                b'\t' | b'\r' | 32..=126 if line.last() != Some(&b'\r') => line.push(byte[0]),
                _ => return Err("invalid HTTP response header".into()),
            }
            if line.len() > http::MAX_HEADER_LINE + 1 {
                return Err("HTTP response line too long".into());
            }
        }
        String::from_utf8(line).map_err(|e| e.to_string())
    }

    fn response(mut self, mut head: Head, budget: u64) -> Result<MshValue, String> {
        let mut remaining = http::MAX_HEAD_BYTES;
        let mut headers = Vec::new();
        let mut content_type = String::new();
        let status = loop {
            let line = self.line(&mut remaining)?;
            let mut parts = line.split(' ');
            if !matches!(parts.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
                return Err("invalid HTTP version".into());
            }
            let status = parts.next().filter(|s| s.len() == 3)
                .and_then(|s| s.parse::<u16>().ok()).filter(|s| (100..600).contains(s))
                .ok_or("invalid HTTP status")?;
            if status == 101 {
                return Err("HTTP protocol switching unsupported".into());
            }
            // The server transport accepts the same length and chunked frames
            // as responses. Reset all request framing before reading headers.
            head.body = BodyState::None;
            head.content_length = None;
            loop {
                let line = self.line(&mut remaining)?;
                if line.is_empty() { break; }
                if headers.len() == http::MAX_HEADERS {
                    return Err("too many HTTP response headers".into());
                }
                let (name, value) = line.split_once(':').ok_or("malformed HTTP response header")?;
                if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)) {
                    return Err("invalid HTTP header name".into());
                }
                let value = value.trim();
                match name.to_ascii_lowercase().as_str() {
                    "content-type" => content_type = value.to_owned(),
                    "content-length" | "transfer-encoding" if head.body.has_body() =>
                        return Err("conflicting HTTP body framing".into()),
                    "content-length" => {
                        let total = value.parse::<u64>().ok().filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
                            .ok_or("invalid HTTP content length")?;
                        head.content_length = Some(total);
                        head.body = BodyState::Length { total, remaining: total };
                    }
                    "transfer-encoding" => {
                        if !value.eq_ignore_ascii_case("chunked") {
                            return Err("unsupported HTTP transfer encoding".into());
                        }
                        head.body = BodyState::Chunked { chunk: ChunkPhase::SizeLine { line: Vec::new() }, total: 0 };
                    }
                    _ => {}
                }
                headers.push((name.to_owned(), value.to_owned()));
            }
            if status >= 200 { break status; }
            headers.clear();
            content_type.clear();
        };

        let body = if head.method == Method::Head || matches!(status, 204 | 304) {
            Vec::new()
        } else if head.body.has_body() {
            let (cancel, deadline) = (self.cancel, self.deadline);
            let mut conn = http::Conn::over(self, IO_SLICE.as_millis() as u64);
            let mut body = Vec::new();
            let mut chunk = [0; 16 * 1024];
            loop {
                let read = conn.body_read(&mut head, &mut chunk, budget, deadline);
                check(cancel, deadline)?;
                let n = read.map_err(|error| match error {
                    http::BodyError::Timeout => "HTTP response timed out",
                    http::BodyError::Malformed => "malformed or incomplete HTTP response body",
                    http::BodyError::TooLarge => "HTTP response exceeds body budget",
                    http::BodyError::Io => "HTTP response read failed",
                })?;
                if n == 0 { break; }
                body.extend_from_slice(&chunk[..n]);
            }
            body
        } else {
            let mut body = Vec::new();
            self.take(budget.saturating_add(1)).read_to_end(&mut body).map_err(|e| e.to_string())?;
            if body.len() as u64 > budget {
                return Err("HTTP response exceeds body budget".into());
            }
            body
        };
        Ok(MshValue::Artifact(Arc::new(ArtifactDesc::HttpResponse {
            status, headers, content_type, body: body.into(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Reply<'a>(&'a [u8]);

    impl Read for Reply<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // Fragment headers, chunk lengths, data, and CRLF boundaries.
            let count = buf.len().min(3);
            self.0.read(&mut buf[..count])
        }
    }

    impl Write for Reply<'_> {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> { panic!("unexpected write") }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    impl Transport for Reply<'_> {
        fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> { Ok(()) }
        fn set_nonblocking(&self, _: bool) -> io::Result<()> { unreachable!() }
        fn peer_addr(&self) -> io::Result<SocketAddr> { unreachable!() }
    }

    fn decode(method: &str, data: &[u8]) -> Result<MshValue, String> {
        let req = Request::new(method, "http://example.invalid/", 0)?;
        let cancel = AtomicBool::new(false);
        Connection {
            stream: BufReader::new(Reply(data)),
            deadline: Instant::now() + Duration::from_secs(1),
            cancel: &cancel,
        }.response(req.head, 4)
    }

    #[test]
    fn request_validation_precedes_io() {
        let get = Request::new("get", "http://example.invalid:8000?a=1&b=2#local", 0).unwrap();
        assert_eq!((get.host, get.port), ("example.invalid", 8000));
        assert!(get.wire.starts_with("GET /?a=1&b=2 HTTP/1.1\r\nHost: example.invalid:8000\r\n"));
        assert!(Request::new("GET", "http://example.invalid/", 1).is_err());
        assert!(Request::new("POST", "http://example.invalid/", 1).is_ok());
        assert!(Request::new("GET", "http://name@example.invalid/", 0).is_err());
        assert!(Request::new("GET", "http://example.invalid/\r\nInjected: x", 0).is_err());
        assert!(Request::new("GET", "https://example.invalid/", 0).is_err());
        let cancel = AtomicBool::new(true);
        assert_eq!(request("GET", "http://example.invalid/", &[], &cancel).unwrap_err(), "cancelled");
    }

    #[test]
    fn preserves_typed_response_and_binary_chunks() {
        let value = decode("GET", b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 404 Missing\r\nContent-Type: image/png\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\x89P\r\n2\r\nNG\r\n0\r\n\r\n").unwrap();
        let MshValue::Artifact(response) = value else { panic!("expected response") };
        let ArtifactDesc::HttpResponse { status, content_type, headers, body } = response.as_ref() else { panic!("expected HTTP") };
        assert_eq!(*status, 404);
        assert_eq!(content_type, "image/png");
        assert_eq!(headers.len(), 2);
        assert_eq!(body.as_ref(), b"\x89PNG");
        let value = decode("GET", b"HTTP/1.0 200 OK\r\n\r\nabc").unwrap();
        assert_eq!(value.bytes().unwrap(), b"abc");
        let value = decode("GET", b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        assert_eq!(value.bytes().unwrap(), b"abc");
        let value = decode("HEAD", b"HTTP/1.1 200 OK\r\nContent-Length: 300\r\n\r\n").unwrap();
        assert!(value.bytes().unwrap().is_empty());
    }

    #[test]
    fn refuses_ambiguous_truncated_and_oversized_bodies() {
        for input in [
            "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            "Content-Length: 1\r\nContent-Length: 1\r\n\r\na",
            "Content-Length: 4\r\n\r\nabc",
            "Content-Length: 5\r\n\r\nabcde",
            "Transfer-Encoding: chunked\r\n\r\n5\r\nabcde\r\n0\r\n\r\n",
            "\r\nabcde",
        ] {
            assert!(decode("GET", format!("HTTP/1.1 200 OK\r\n{input}").as_bytes()).is_err());
        }
    }
}
