//! The local proxy shim. Programs in the guest reach the network only through
//! `HTTP_PROXY`/`HTTPS_PROXY`, which name this listener on loopback. It takes
//! `CONNECT host:port` tunnels and plain `http://` proxy requests and carries
//! each one to the host as a `ProxyConnect` / `ProxyData` / `ProxyClose`
//! stream. The guest holds no route, no DNS and no keys: the host's egress
//! proxy decides, resolves, connects and injects.

use crate::mux::{FrameSink, ProxyEvent, StreamTable};
use makepad_agent_vm_proto::Message;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The largest request head the shim reads before it answers 431.
const MAX_HEAD: usize = 64 * 1024;

/// What a client asked the proxy for.
#[derive(Debug, PartialEq, Eq)]
pub enum ProxyRequest {
    /// `CONNECT host:port`: an opaque tunnel.
    Connect { host: String, port: u16 },
    /// `GET http://host/path`: one plain HTTP request. `head` is the request
    /// head rewritten for the origin server.
    Plain { host: String, port: u16, head: Vec<u8> },
}

/// `host:port`, `[v6]:port`, or a bare host with `default_port`.
pub fn split_host_port(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        (host, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(port) => port.parse().ok()?,
        None => default_port?,
    };
    if host.is_empty() || port == 0 || host.contains(['/', '@', ' ', '\\']) {
        return None;
    }
    Some((host.to_string(), port))
}

/// Parses a request head (through its blank line).
pub fn parse_request_head(head: &[u8]) -> Result<ProxyRequest, &'static str> {
    let line_end = head.windows(2).position(|w| w == b"\r\n").ok_or("no request line")?;
    let line = std::str::from_utf8(&head[..line_end]).map_err(|_| "request line is not text")?;
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("malformed request line");
    };
    if !version.starts_with("HTTP/1.") {
        return Err("only HTTP/1.x is proxied");
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, None).ok_or("CONNECT needs host:port")?;
        return Ok(ProxyRequest::Connect { host, port });
    }
    let lower = target.get(..8).map(str::to_ascii_lowercase).unwrap_or_default();
    if lower.starts_with("https://") {
        return Err("https targets need CONNECT");
    }
    if !lower.starts_with("http://") {
        return Err("a proxy request names an absolute http:// target");
    }
    let rest = &target[7..];
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    let (host, port) = split_host_port(authority, Some(80)).ok_or("bad host in the target")?;
    let path = match path {
        "" => "/".to_string(),
        p if p.starts_with('?') => format!("/{p}"),
        p => p.to_string(),
    };

    // The request line in origin form; the proxy's own headers stay behind;
    // one request per stream, so the host sees every request head.
    let mut out = format!("{method} {path} {version}\r\n").into_bytes();
    let mut rest = &head[line_end + 2..];
    while let Some(end) = rest.windows(2).position(|w| w == b"\r\n") {
        let header = &rest[..end];
        rest = &rest[end + 2..];
        if header.is_empty() {
            break;
        }
        let name = header.split(|b| *b == b':').next().unwrap_or_default();
        let hop = [&b"proxy-connection"[..], b"proxy-authorization", b"connection"]
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h));
        if !hop {
            out.extend_from_slice(header);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(ProxyRequest::Plain { host, port, head: out })
}

fn respond(client: &mut TcpStream, status: &str, body: &str) {
    let _ = client.write_all(
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
    let _ = client.shutdown(Shutdown::Write);
}

/// Reads through the blank line that ends the head: the head, and whatever
/// came after it in the same reads.
fn read_head(client: &mut TcpStream) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let scan_from = buf.len().saturating_sub(3);
        let n = client.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(scan_from + pos + 4);
            return Ok(Some((buf, rest)));
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request head too large"));
        }
    }
}

fn handle_client(mut client: TcpStream, sink: FrameSink, streams: StreamTable) {
    let (head, rest) = match read_head(&mut client) {
        Ok(Some(parts)) => parts,
        Ok(None) => return,
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            return respond(&mut client, "431 Request Header Fields Too Large", "request head too large\n");
        }
        Err(_) => return,
    };
    let request = match parse_request_head(&head) {
        Ok(request) => request,
        Err(reason) => return respond(&mut client, "400 Bad Request", &format!("{reason}\n")),
    };
    let (host, port, tunnel, first) = match request {
        ProxyRequest::Connect { host, port } => (host, port, true, rest),
        ProxyRequest::Plain { host, port, mut head } => {
            head.extend_from_slice(&rest);
            (host, port, false, head)
        }
    };
    let Some((id, events)) = streams.open() else {
        return respond(&mut client, "502 Bad Gateway", "the host is not connected\n");
    };
    if sink.send(id, &Message::ProxyConnect { host, port }).is_err() {
        streams.remove(id);
        return respond(&mut client, "502 Bad Gateway", "the host is not connected\n");
    }
    match events.recv() {
        Ok(ProxyEvent::Ack { ok: true, .. }) => {}
        Ok(ProxyEvent::Ack { ok: false, reason }) => {
            streams.remove(id);
            return respond(&mut client, "403 Forbidden", &format!("egress denied: {reason}\n"));
        }
        _ => {
            streams.remove(id);
            return respond(&mut client, "502 Bad Gateway", "the host closed the stream\n");
        }
    }
    if tunnel && client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").is_err() {
        let _ = sink.send(id, &Message::ProxyClose);
        streams.remove(id);
        return;
    }

    // Host to client, on its own thread. It ends when the host closes the
    // stream or the stream leaves the table; the client then reads
    // end-of-file after the last byte.
    let down = match client.try_clone() {
        Ok(down) => down,
        Err(_) => {
            let _ = sink.send(id, &Message::ProxyClose);
            streams.remove(id);
            return;
        }
    };
    let down_streams = streams.clone();
    let spawned = std::thread::Builder::new().name("agent-proxy-down".to_string()).spawn(move || {
        let mut down = down;
        for event in events {
            match event {
                ProxyEvent::Data(data) => {
                    if down.write_all(&data).is_err() {
                        break;
                    }
                }
                ProxyEvent::Close => break,
                ProxyEvent::Ack { .. } => {}
            }
        }
        down_streams.remove(id);
        let _ = down.shutdown(Shutdown::Write);
    });
    if spawned.is_err() {
        let _ = sink.send(id, &Message::ProxyClose);
        streams.remove(id);
        return;
    }

    // Client to host, on this thread.
    let wrap = |data: Vec<u8>| Message::ProxyData { data };
    let mut alive = first.is_empty() || sink.send_data(id, &first, wrap).is_ok();
    let mut buf = vec![0u8; 16 * 1024];
    while alive {
        match client.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => alive = sink.send_data(id, &buf[..n], wrap).is_ok(),
        }
    }
    let _ = sink.send(id, &Message::ProxyClose);
    streams.remove(id);
}

/// The running shim.
pub struct ProxyShim {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl ProxyShim {
    /// Binds `bind` (port 0 picks a free one) and serves clients until
    /// [`stop`](Self::stop).
    pub fn start(bind: SocketAddr, sink: FrameSink, streams: StreamTable) -> io::Result<ProxyShim> {
        let listener = TcpListener::bind(bind)?;
        let local_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        std::thread::Builder::new().name("agent-proxy-shim".to_string()).spawn(move || {
            for client in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = client else { continue };
                let (sink, streams) = (sink.clone(), streams.clone());
                let _ = std::thread::Builder::new()
                    .name("agent-proxy-conn".to_string())
                    .spawn(move || handle_client(client, sink, streams));
            }
        })?;
        Ok(ProxyShim { local_addr, stop })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The `http://127.0.0.1:port` clients are pointed at.
    pub fn url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Stops accepting. Open connections end when the stream table closes.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees the flag.
        let _ = TcpStream::connect(self.local_addr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_requests_parse() {
        assert_eq!(
            parse_request_head(b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n"),
            Ok(ProxyRequest::Connect { host: "api.example.com".to_string(), port: 443 })
        );
        assert_eq!(
            parse_request_head(b"connect [2001:db8::1]:8443 HTTP/1.1\r\n\r\n"),
            Ok(ProxyRequest::Connect { host: "2001:db8::1".to_string(), port: 8443 })
        );
        assert!(parse_request_head(b"CONNECT nohostport HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_request_head(b"CONNECT host:0 HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_request_head(b"CONNECT user@host:443 HTTP/1.1\r\n\r\n").is_err());
        assert!(parse_request_head(b"CONNECT a:443 HTTP/2\r\n\r\n").is_err());
        assert!(parse_request_head(b"garbage\r\n\r\n").is_err());
    }

    #[test]
    fn plain_requests_are_rewritten_for_the_origin() {
        let head = b"GET http://example.com:8080/a/b?q=1 HTTP/1.1\r\nHost: example.com:8080\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic xyz\r\nConnection: keep-alive\r\nAccept: */*\r\n\r\n";
        let Ok(ProxyRequest::Plain { host, port, head }) = parse_request_head(head) else {
            panic!("a plain request");
        };
        assert_eq!((host.as_str(), port), ("example.com", 8080));
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "GET /a/b?q=1 HTTP/1.1\r\nHost: example.com:8080\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );

        let Ok(ProxyRequest::Plain { host, port, head }) =
            parse_request_head(b"HEAD HTTP://Example.com HTTP/1.0\r\n\r\n")
        else {
            panic!("a plain request without a path");
        };
        assert_eq!((host.as_str(), port), ("Example.com", 80));
        assert!(head.starts_with(b"HEAD / HTTP/1.0\r\n"));

        assert_eq!(
            parse_request_head(b"GET https://example.com/ HTTP/1.1\r\n\r\n"),
            Err("https targets need CONNECT")
        );
        assert!(parse_request_head(b"GET /relative HTTP/1.1\r\n\r\n").is_err());
    }
}
