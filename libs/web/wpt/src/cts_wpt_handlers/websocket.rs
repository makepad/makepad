#![forbid(unsafe_code)]

//! Endpoints from websockets/handlers, over an HTTP/1 Upgrade or an HTTP/2 stream. The
//! connection worker owns the socket through the close handshake, including bytes read ahead
//! with the head.

use super::{h2_tunnel::Tunnel, json_string, pairs, Py, Stash, Stored};
use makepad_web_net::{is_valid_header_value, ws, RawHttpRequest, Url, WsError, WsLimits};
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

enum Handler {
    Echo,
    Exit,
    Raw,
    Empty,
    Send(String),
    Close(Vec<u8>),
    Abort,
    Passive,
    Open,
    DelayedClose,
    AbortClose,
    SendPressure,
    ReceivePressure,
    ReceiveMany,
    Stash,
}

const NORMAL: &[u8] = &1000u16.to_be_bytes();

/// What the WebSocket's bytes travel in.
enum Wire<'a> {
    Http1(&'a mut BufReader<TcpStream>),
    Http2(Tunnel<'a>),
}

impl Wire<'_> {
    /// Answers the handshake: 101 accepts it with `fields`, any other status refuses it.
    fn answer(&mut self, status: u16, fields: &[(&str, &str)]) -> io::Result<()> {
        match self {
            Wire::Http1(conn) => {
                let mut head = match status {
                    101 => "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n".to_owned(),
                    _ => format!("HTTP/1.1 {status} {}\r\nConnection: close\r\nContent-Length: 0\r\n", crate::cts_web_server::reason_phrase(status)),
                };
                for (name, value) in fields {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                conn.get_mut().write_all(head.as_bytes())
            }
            Wire::Http2(tunnel) => tunnel.answer(if status == 101 { 200 } else { status }, fields),
        }
    }
}

impl Read for Wire<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match self {
            Wire::Http1(conn) => conn.read(out),
            Wire::Http2(tunnel) => tunnel.read(out),
        }
    }
}

impl Write for Wire<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Wire::Http1(conn) => conn.get_mut().write(data),
            Wire::Http2(tunnel) => tunnel.write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

/// Whether an HTTP/1.1 request is the opening handshake of RFC 6455 §4.2.1.
fn is_upgrade(req: &RawHttpRequest) -> bool {
    let field = |name: &str| req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim());
    // A 16-byte nonce has 22 base64 digits and two padding bytes.
    let key = field("sec-websocket-key").unwrap_or_default();
    req.method == "GET" && field("host").is_some_and(|v| !v.is_empty())
        && field("connection").is_some_and(|v| v.split(',').any(|v| v.trim().eq_ignore_ascii_case("upgrade")))
        && field("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && key.len() == 24 && key.ends_with("==") && super::base64(key).len() == 16
        && field("transfer-encoding").is_none() && field("content-length").is_none_or(|v| v == "0")
}

/// Serves the HTTP/1 request `req`, whose head was read from `conn`.
pub(crate) fn serve(stash: &Stash, req: &RawHttpRequest, http11: bool, conn: &mut BufReader<TcpStream>) -> io::Result<()> {
    let mut wire = Wire::Http1(conn);
    if !http11 || !is_upgrade(req) {
        return wire.answer(400, &[]);
    }
    handle(stash, req, wire)
}

/// Serves the extended CONNECT of the HTTP/2 connection whose preface's first head was read
/// from `conn`. `origin` gives the origin of an authority this server answers for over HTTP/2.
pub(crate) fn serve_http2(stash: &Stash, conn: &mut BufReader<TcpStream>, origin: impl Fn(&str) -> Option<String>) -> io::Result<()> {
    let (mut tunnel, mut headers) = Tunnel::accept(conn)?;
    let mut pseudo = |name: &str| headers.iter().position(|(k, _)| k == name).map(|i| headers.remove(i).1).unwrap_or_default();
    let [method, protocol, scheme, authority, path] = [":method", ":protocol", ":scheme", ":authority", ":path"].map(&mut pseudo);
    let url = origin(&authority).filter(|_| (method.as_str(), protocol.as_str(), scheme.as_str()) == ("CONNECT", "websocket", "https"))
        .and_then(|origin| Url::parse(&format!("{origin}{path}")).ok());
    let Some(url) = url else { return tunnel.answer(400, &[]) };
    handle(stash, &RawHttpRequest { method: method.into(), url, headers, body: Vec::new() }, Wire::Http2(tunnel))
}

fn handle(stash: &Stash, req: &RawHttpRequest, mut wire: Wire) -> io::Result<()> {
    let path = req.url.path().strip_prefix('/').unwrap_or_default();
    let query = req.url.query().unwrap_or_default();
    let py = Py { req, path, query: pairs(query.as_bytes()), stash, read: &|_| None };
    if py.header_or("sec-websocket-version", "").trim() != "13" {
        return wire.answer(400, &[]);
    }
    let protocols = py.header("sec-websocket-protocol");
    let offers: Vec<_> = protocols.iter().flat_map(|v| v.split(',').map(str::trim)).collect();
    if !offers.iter().all(|p| ws::valid_protocol(p)) {
        return wire.answer(400, &[]);
    }
    let mut protocol = None;
    let mut cookies = Vec::new();
    let origin = py.header_or("origin", "");
    let mut accept = ws::accept_key(py.header_or("sec-websocket-key", "").trim());
    let handler = match path {
        "websockets/resources/accept-handshake.py" => Handler::Open,
        "echo" => {
            if offers.contains(&"echo") {
                protocol = Some("echo");
            }
            Handler::Echo
        }
        "echo_exit" | "echo_close_data" => Handler::Exit,
        "echo_raw" => Handler::Raw,
        "empty-message" => Handler::Empty,
        "echo-cookie" => Handler::Send(py.header_or("cookie", "(none)")),
        "echo-query" => Handler::Send(query.into()),
        "echo-query_v13" => Handler::Send(query.split('?').next().unwrap_or_default().into()),
        "origin" => Handler::Send(origin.clone()),
        "referrer" => Handler::Send(py.header_or("referer", "MISSING AS PER FETCH")),
        "protocol" | "protocol_array" => {
            protocol = if path == "protocol" { protocols.as_deref() } else { offers.first().copied() };
            Handler::Send(protocol.unwrap_or_default().into())
        }
        "basic_auth" if py.header_or("authorization", "") != "Basic Zm9vOmJhcg==" => {
            return wire.answer(401, &[("WWW-Authenticate", "Basic realm=\"camelot\"")]);
        }
        "invalid" => return match wire {
            Wire::Http1(conn) => conn.get_mut().write_all(b"FOO BAR BAZ\r\n\r\n"),
            Wire::Http2(mut tunnel) => tunnel.reset(),
        },
        "wrong_accept_key" => {
            accept = "thisisawrongacceptkey".into();
            Handler::Send("test".into())
        }
        "simple_handshake" => {
            cookies.push("ws_test=test".to_owned());
            Handler::Close(b"\x03\xe9PASS".to_vec())
        }
        "handshake_protocol" => {
            protocol = Some("foobar");
            Handler::Close(NORMAL.into())
        }
        "handshake_sleep_2" | "sleep_10_v13" => {
            let short = path == "handshake_sleep_2";
            std::thread::park_timeout(Duration::from_secs(if short { 2 } else { 10 }));
            if short { Handler::Close(NORMAL.into()) } else { Handler::Exit }
        }
        "basic_auth" | "handshake_no_protocol" | "handshake_no_extensions" => Handler::Close(NORMAL.into()),
        "remote-close" if py.has("abrupt") => Handler::Abort,
        "remote-close" => {
            let mut data = Vec::new();
            if let Some(code) = py.number::<u16>("code") {
                data.extend_from_slice(&code.to_be_bytes());
                data.extend_from_slice(py.get("reason").unwrap_or_default());
                if data.len() > 125 {
                    return wire.answer(400, &[]);
                }
            }
            Handler::Close(data)
        }
        "delayed-passive-close" => Handler::DelayedClose,
        "passive-close-abort" => Handler::AbortClose,
        "send-backpressure" => Handler::SendPressure,
        "receive-backpressure" => Handler::ReceivePressure,
        "receive-many-with-backpressure" => Handler::ReceiveMany,
        "set-cookie" | "set-cookie-secure" | "set-cookie_http" => {
            let flags = match path {
                "set-cookie-secure" => "; Secure; Path=/",
                "set-cookie_http" => "; Path=/; HttpOnly",
                _ => "; Path=/",
            };
            cookies.push(format!("ws_test_{query}=test{flags}"));
            Handler::Passive
        }
        "set-cookies-samesite" => {
            let value = py.text("value").unwrap_or_else(|| "1".into());
            let age = if query.contains("clear") { "; Max-Age=0" } else { "" };
            for (name, flags) in [("unspecified", ""), ("lax", "; SameSite=Lax"), ("strict", "; SameSite=Strict"), ("none", "; SameSite=None; Secure")] {
                cookies.push(format!("samesite-{name}={value}; Path=/{flags}{age}"));
            }
            Handler::Passive
        }
        "stash_responder" => Handler::Stash,
        _ => return wire.answer(404, &[]),
    };
    if !is_valid_header_value(&origin) || cookies.iter().any(|c| !is_valid_header_value(c)) {
        return wire.answer(400, &[]);
    }
    let mut fields = Vec::new();
    // HTTP/2 authenticates the server's answer by itself.
    if matches!(wire, Wire::Http1(_)) {
        fields.push(("Sec-WebSocket-Accept", accept.as_str()));
    }
    fields.extend(protocol.map(|name| ("Sec-WebSocket-Protocol", name)));
    if matches!(path, "simple_handshake" | "wrong_accept_key" | "set-cookie_http") {
        fields.push(("Sec-WebSocket-Origin", origin.as_str()));
    }
    fields.extend(cookies.iter().map(|cookie| ("Set-Cookie", cookie.as_str())));
    wire.answer(101, &fields)?;
    transfer(&py, handler, &mut wire)?;
    match wire {
        Wire::Http1(_) => Ok(()),
        Wire::Http2(mut tunnel) => tunnel.finish(),
    }
}

fn send(out: &mut impl Write, opcode: u8, data: &[u8]) -> io::Result<()> {
    let mut header = [0; 10];
    header[0] = 0x80 | opcode;
    let size = match data.len() {
        n @ 0..=125 => {
            header[1] = n as u8;
            2
        }
        n @ 126..=65535 => {
            header[1] = 126;
            header[2..4].copy_from_slice(&(n as u16).to_be_bytes());
            4
        }
        n => {
            header[1] = 127;
            header[2..].copy_from_slice(&(n as u64).to_be_bytes());
            10
        }
    };
    out.write_all(&header[..size])?;
    out.write_all(data)
}

/// Append a masked client frame to the current message. Control frames can
/// interrupt even a full-sized fragmented message and have their own budget.
fn receive(input: &mut impl Read, opcode: &mut u8, data: &mut Vec<u8>, limit: usize) -> Result<(u8, bool), WsError> {
    let invalid = WsError::ProtocolError(1002, "invalid client frame");
    let mut head = [0; 2];
    input.read_exact(&mut head)?;
    let fin = head[0] & 128 != 0;
    let op = head[0] & 15;
    let length = head[1] & 127;
    if head[0] & 112 != 0 || head[1] & 128 == 0 || !matches!(op, 0..=2 | 8..=10)
        || (op >= 8 && (!fin || length > 125)) || (op < 8 && (op == 0) != (*opcode != 0)) {
        return Err(invalid);
    }
    let len = match length {
        126 => {
            let mut bytes = [0; 2];
            input.read_exact(&mut bytes)?;
            let n = u16::from_be_bytes(bytes);
            if n < 126 { return Err(invalid); }
            u64::from(n)
        }
        127 => {
            let mut bytes = [0; 8];
            input.read_exact(&mut bytes)?;
            let n = u64::from_be_bytes(bytes);
            if !(65536..=i64::MAX as u64).contains(&n) { return Err(invalid); }
            n
        }
        n => u64::from(n),
    };
    let start = data.len();
    if op < 8 && len > limit.saturating_sub(start) as u64 {
        return Err(WsError::MessageTooLarge);
    }
    let mut mask = [0; 4];
    input.read_exact(&mut mask)?;
    data.resize(start + len as usize, 0);
    let payload = &mut data[start..];
    input.read_exact(payload)?;
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[i % 4];
    }
    if op == 8 && !payload.is_empty() {
        let [a, b, reason @ ..] = payload else { return Err(invalid) };
        if !matches!(u16::from_be_bytes([*a, *b]), 1000..=1003 | 1007..=1014 | 3000..=4999) {
            return Err(invalid);
        }
        std::str::from_utf8(reason).map_err(|_| WsError::InvalidUtf8)?;
    }
    if matches!(op, 1 | 2) {
        *opcode = op;
    }
    if op < 8 && fin && *opcode == 1 {
        std::str::from_utf8(data).map_err(|_| WsError::InvalidUtf8)?;
    }
    Ok((op, fin))
}

fn transfer(py: &Py, handler: Handler, stream: &mut Wire) -> io::Result<()> {
    let mut closing = true;
    match &handler {
        Handler::Close(data) => send(stream, 8, data)?,
        Handler::Abort => return send(stream, 9, b"ping"),
        Handler::Send(message) => {
            send(stream, 1, message.as_bytes())?;
            send(stream, 8, NORMAL)?;
        }
        Handler::SendPressure => {
            send(stream, 2, &[])?;
            let start = Instant::now();
            let block = vec![b' '; 1024 * 1024];
            for _ in 0..16 {
                send(stream, 2, &block)?;
            }
            send(stream, 1, start.elapsed().as_secs_f64().to_string().as_bytes())?;
            send(stream, 8, NORMAL)?;
        }
        _ => closing = false,
    }
    let mut data = Vec::new();
    let mut opcode = 0;
    let limits = WsLimits::default();
    let mut fragments = 0;
    loop {
        if !closing && opcode == 0 {
            match handler {
                Handler::ReceivePressure => std::thread::park_timeout(Duration::from_secs(2)),
                Handler::ReceiveMany => std::thread::park_timeout(Duration::from_millis(100)),
                _ => {}
            }
        }
        let start = data.len();
        let (op, fin) = match receive(stream, &mut opcode, &mut data, limits.max_message_bytes) {
            Ok(frame) => frame,
            Err(WsError::Io(error)) => return Err(error),
            Err(error) => {
                if closing { return Ok(()); }
                let code: u16 = match error {
                    WsError::InvalidUtf8 => 1007,
                    WsError::MessageTooLarge => 1009,
                    _ => 1002,
                };
                return send(stream, 8, &code.to_be_bytes());
            }
        };
        if op == 8 {
            if closing || matches!(handler, Handler::AbortClose) {
                return Ok(());
            }
            if matches!(handler, Handler::DelayedClose) {
                std::thread::park_timeout(Duration::from_secs(1));
            }
            return send(stream, 8, &data[start..]);
        }
        if op >= 9 {
            if op == 9 { send(stream, 10, &data[start..])?; }
            data.truncate(start);
            continue;
        }
        fragments += 1;
        if fragments > limits.max_fragments {
            return send(stream, 8, &1009u16.to_be_bytes());
        }
        if !fin { continue; }
        let kind = std::mem::take(&mut opcode);
        fragments = 0;
        if !closing {
            let goodbye = kind == 1 && data == b"Goodbye";
            let done = match handler {
                Handler::Echo => {
                    send(stream, kind, &data)?;
                    goodbye
                }
                Handler::Exit => {
                    if py.path == "sleep_10_v13" && !goodbye {
                        send(stream, 1, &data)?;
                    }
                    goodbye
                }
                Handler::Raw if kind == 2 && data != b"exit" => {
                    stream.write_all(&data)?;
                    false
                }
                Handler::Empty => {
                    send(stream, 1, if kind == 1 && data.is_empty() { b"pass" } else { b"fail" })?;
                    true
                }
                Handler::ReceiveMany => {
                    let len = if kind == 1 { std::str::from_utf8(&data).unwrap().chars().count() } else { data.len() };
                    send(stream, 1, len.to_string().as_bytes())?;
                    false
                }
                Handler::AbortClose | Handler::Open => false,
                Handler::Stash if kind == 1 && data == b"echo" => {
                    let Some(response) = stash_response(py) else { return Ok(()) };
                    send(stream, 1, response.as_bytes())?;
                    true
                }
                Handler::Stash => false,
                _ => true,
            };
            if done {
                send(stream, 8, NORMAL)?;
                closing = true;
            }
        }
        data.clear();
    }
}

/// HTTP security probes and sockets address the same per-server stash by path.
fn stash_response(py: &Py) -> Option<String> {
    let key = py.get("key")?;
    let path = py.text("path").unwrap_or_else(|| py.url_path());
    let mut status = "success";
    let result = match py.get("action")? {
        b"put" => {
            py.put_at(path, key, Stored::Bytes(py.get("value")?.to_vec()));
            Some(py.text("key")?)
        }
        b"check-scheme" => {
            if py.req.url.scheme() == "https" {
                py.put_at(path, key, Stored::Bytes(b"upgraded".to_vec()));
            }
            Some(py.text("key")?)
        }
        action @ (b"purge" | b"take") => {
            let value = match py.take_at(path, key) {
                Some(Stored::Bytes(v)) => Some(String::from_utf8_lossy(&v).into_owned()),
                _ => None,
            };
            if action == b"take" {
                status = if value.is_some() { "blocked" } else { "allowed" };
            }
            value
        }
        _ => return None,
    };
    let value = result.as_deref().map_or_else(|| "null".into(), json_string);
    Some(format!(r#"{{"status": "{status}", "result": {value}}}"#))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cts_web_server::{CtsServeConfig, CtsServer};
    use makepad_web_net::{WireProfile, WsConnection, WsEvent, WsHandshakeRequest, WsMessage, WsTransport};
    use std::io::BufRead;
    use std::sync::{mpsc, Arc};

    #[test]
    fn client_uses_only_the_running_wpt_listener() {
        let server = CtsServer::start(CtsServeConfig { wptserve: true, ..Default::default() }).unwrap();
        let transport = server.transport();
        let port = server.port();
        let secure = server.page_origin("example.https.html").replacen("https:", "wss:", 1);
        let ws = format!("ws://web-platform.test:{port}");
        let denied = |url: &str| assert!(matches!(transport.connect(&Url::parse(url).unwrap(), Duration::from_secs(1)), Err(WsError::InvalidUrl(_))));
        denied(&format!("ws://example.test:{port}/echo"));
        denied(&format!("wss://web-platform.test:{port}/echo"));
        denied("ws://localhost:9/echo");
        let open = |url: &str, protocols: &[&str]| {
            let req = WsHandshakeRequest {
                url: Url::parse(url).unwrap(),
                origin: Some(Url::parse("https://a.test/").unwrap().origin()),
                protocols: protocols.iter().map(|p| p.to_string()).collect(),
                cookie: Some("session=value".into()),
                user_agent: "cts".into(),
                wire_profile: WireProfile::SafariMacOs,
                random_bytes: |b| { b.fill(42); Ok(()) },
            };
            let (tx, rx) = mpsc::channel();
            let conn = WsConnection::spawn(transport.clone(), req, WsLimits::default(), Some(Arc::new(move || {
                let _ = tx.send(());
            }))).unwrap();
            (conn, rx)
        };
        let next = |(conn, rx): &(WsConnection, mpsc::Receiver<()>)| {
            rx.recv_timeout(Duration::from_secs(1)).unwrap();
            conn.try_recv().unwrap()
        };
        let echo = open(&format!("{ws}/echo"), &["chat", "echo"]);
        assert!(matches!(next(&echo), WsEvent::Open { protocol, .. } if protocol == "echo"));
        for msg in [WsMessage::Text("🌐".into()), WsMessage::Binary(vec![0xff; 126]), WsMessage::Binary(vec![42; 65536])] {
            echo.0.send(msg.clone()).unwrap();
            assert_eq!(next(&echo), WsEvent::Message(msg));
        }
        echo.0.close(Some(4001), "done".into());
        assert_eq!(next(&echo), WsEvent::Closed { code: 4001, reason: "done".into(), was_clean: true });
        let simple = open(&format!("{secure}/simple_handshake"), &[]);
        assert!(matches!(next(&simple), WsEvent::Open { set_cookies, .. } if set_cookies == ["ws_test=test"]));
        assert_eq!(next(&simple), WsEvent::Closed { code: 1001, reason: "PASS".into(), was_clean: true });
        for (path, expected) in [("origin", "https://a.test"), ("echo-cookie", "session=value"), ("echo-query?a%20b+c", "a%20b+c")] {
            let client = open(&format!("{secure}/{path}"), &[]);
            assert!(matches!(next(&client), WsEvent::Open { .. }));
            assert_eq!(next(&client), WsEvent::Message(WsMessage::Text(expected.into())));
        }
        // An extended CONNECT on a connection of its own, past the first flow-control windows.
        let h2 = server.page_origin("t.any.html?wpt_flags=h2").replacen("https:", "wss:", 1);
        assert_ne!(h2, secure);
        let echo = open(&format!("{h2}/echo"), &["chat", "echo"]);
        assert!(matches!(next(&echo), WsEvent::Open { protocol, .. } if protocol == "echo"));
        for msg in [WsMessage::Text("🌐".into()), WsMessage::Binary(vec![]), WsMessage::Binary(vec![42; 300_000])] {
            echo.0.send(msg.clone()).unwrap();
            assert_eq!(next(&echo), WsEvent::Message(msg));
        }
        echo.0.close(Some(4001), "done".into());
        assert_eq!(next(&echo), WsEvent::Closed { code: 4001, reason: "done".into(), was_clean: true });
        let cookie = open(&format!("{h2}/echo-cookie"), &[]);
        assert!(matches!(next(&cookie), WsEvent::Open { .. }));
        assert_eq!(next(&cookie), WsEvent::Message(WsMessage::Text("session=value".into())));
        let simple = open(&format!("{h2}/simple_handshake"), &[]);
        assert!(matches!(next(&simple), WsEvent::Open { set_cookies, .. } if set_cookies == ["ws_test=test"]));
        for path in ["404", "invalid"] {
            assert!(matches!(next(&open(&format!("{h2}/{path}"), &[])), WsEvent::Error(_)), "{path}");
        }
        let wrong = open(&format!("{ws}/wrong_accept_key"), &[]);
        assert!(matches!(next(&wrong), WsEvent::Error(_)));
        drop(server);
        denied(&format!("{ws}/echo"));
    }

    #[test]
    fn pipelined_fragmented_utf8_and_control_frames() {
        let server = CtsServer::start(CtsServeConfig { wptserve: true, ..Default::default() }).unwrap();
        let mut wire = BufReader::new(TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, server.port())).unwrap());
        wire.get_ref().set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut input = format!("GET /echo HTTP/1.1\r\nHost: localhost:{}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: WebSocket\r\n\
            Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n", server.port()).into_bytes();
        for (op, byte) in [(1, 0xc3), (0x89, b'?'), (0x80, 0xa9)] {
            input.extend_from_slice(&[op, 0x81, 3, 4, 5, 6, byte ^ 3]);
        }
        input.extend_from_slice(&[0x88, 0x80, 0, 0, 0, 0]);
        wire.get_mut().write_all(&input).unwrap();
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(wire.read_line(&mut head).unwrap(), 0);
        }
        assert!(head.starts_with("HTTP/1.1 101 "));
        assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"));
        let mut frames = Vec::new();
        wire.read_to_end(&mut frames).unwrap();
        assert_eq!(frames, [0x8a, 1, b'?', 0x81, 2, 0xc3, 0xa9, 0x88, 0]);
    }

    #[test]
    fn malformed_client_frames_are_rejected() {
        let parse = |mut bytes: &[u8]| receive(&mut bytes, &mut 0, &mut Vec::new(), 128);
        for bytes in [&[0x81, 0][..], &[0x80, 128], &[9, 128], &[0xc1, 128], &[0x81, 254, 0, 1],
            &[0x88, 130, 0, 0, 0, 0, 3, 237]] {
            assert!(matches!(parse(bytes), Err(WsError::ProtocolError(1002, _))));
        }
        assert!(matches!(parse(&[0x81, 129, 0, 0, 0, 0, 0xff]), Err(WsError::InvalidUtf8)));
        assert!(matches!(parse(&[0x82, 254, 0, 129]), Err(WsError::MessageTooLarge)));
    }
}
