#![forbid(unsafe_code)]
//! TLS termination and HTTP/2 or HTTP/1.1 fixture responses.

use crate::codec::hpack::{Decoder, Encoder};
use crate::tls_parse::{Hello, SniffStream};
use crate::{fixture, invalid, Capture};
use makepad_network::os_random;
use makepad_os_net::tls13::{TlsServerConfig, TlsStream};
use makepad_web_net::{Headers, NetLimits};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
type Stream = TlsStream<SniffStream>;

pub fn serve(
    tcp: TcpStream,
    cert: TlsServerConfig,
    alt_port: Option<u16>,
    mut record: impl FnMut(Capture) -> io::Result<()>,
) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let (sock, hello) = SniffStream::accept(tcp)?;
    let mut random = [0; 96];
    os_random(&mut random)?;
    let mut tls = TlsStream::accept_alpn(sock, cert, &random, &[b"h2", b"http/1.1"])?;
    if tls.conn().negotiated_alpn() == Some(b"h2") {
        serve_h2(&mut tls, &hello, alt_port, &mut record)?;
    } else {
        serve_http1(&mut tls, &hello, alt_port, &mut record)?;
    }
    tls.close()
}

fn serve_http1(
    stream: &mut Stream,
    hello: &Hello,
    port: Option<u16>,
    record: &mut impl FnMut(Capture) -> io::Result<()>,
) -> io::Result<()> {
    let limits = NetLimits::default();
    let mut reader = BufReader::new(stream.take(limits.max_head_bytes as u64 + 1));
    let mut line = Vec::new();
    let mut request_line = None;
    let mut headers = Vec::new();
    let mut consumed = 0;
    loop {
        line.clear();
        consumed += reader.read_until(b'\n', &mut line)?;
        if consumed > limits.max_head_bytes {
            return Err(invalid("HTTP/1 request headers too large"));
        }
        let line = line
            .strip_suffix(b"\r\n")
            .ok_or_else(|| invalid("incomplete HTTP/1 header line"))?;
        if line.is_empty() {
            break;
        }
        if request_line.is_none() {
            let text = std::str::from_utf8(line).map_err(invalid)?;
            let mut words = text.split(' ');
            match (words.next(), words.next(), words.next(), words.next()) {
                (Some(method), Some(path), Some("HTTP/1.1"), None) => {
                    request_line = Some((method.to_owned(), path.to_owned()))
                }
                _ => return Err(invalid("invalid HTTP/1 request line")),
            }
        } else {
            if headers.len() == limits.max_headers {
                return Err(invalid("too many HTTP/1 headers"));
            }
            let colon = line
                .iter()
                .position(|&b| b == b':')
                .ok_or_else(|| invalid("missing HTTP/1 header colon"))?;
            let name = std::str::from_utf8(&line[..colon]).map_err(invalid)?;
            let value: String = line[colon + 1..].iter().copied().map(char::from).collect();
            headers.push((name.into(), value.trim_matches([' ', '\t']).into()));
        }
    }
    let (method, path) = request_line.ok_or_else(|| invalid("missing HTTP/1 request line"))?;
    let response = fixture(&method, &path, port);
    record(Capture::from_hello("http/1.1", hello, method, path, headers))?;
    let reason = match response.status {
        200 => "OK",
        405 => "Method Not Allowed",
        _ => "Not Found",
    };
    write!(stream, "HTTP/1.1 {} {reason}\r\nconnection: close\r\n", response.status)?;
    for (name, value) in response.headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    stream.write_all(&response.body)
}

struct Frame {
    kind: u8,
    flags: u8,
    id: u32,
    data: Vec<u8>,
}
impl Frame {
    fn read(stream: &mut impl Read) -> io::Result<Option<Self>> {
        let mut h = [0; 9];
        if stream.read(&mut h[..1])? == 0 {
            return Ok(None);
        }
        stream.read_exact(&mut h[1..])?;
        let n = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
        if n > 16384 {
            return Err(invalid("frame exceeds advertised maximum"));
        }
        let mut data = vec![0; n];
        stream.read_exact(&mut data)?;
        Ok(Some(Self {
            kind: h[3],
            flags: h[4],
            id: word(&h[5..])?,
            data,
        }))
    }
}

fn word(bytes: &[u8]) -> io::Result<u32> {
    Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| invalid("expected four bytes"))?) & 0x7fff_ffff)
}

fn send(stream: &mut impl Write, kind: u8, flags: u8, id: u32, data: &[u8]) -> io::Result<()> {
    let len = (data.len() as u32).to_be_bytes();
    let mut h = [0; 9];
    h[..3].copy_from_slice(&len[1..]);
    h[3] = kind;
    h[4] = flags;
    h[5..].copy_from_slice(&id.to_be_bytes());
    stream.write_all(&h)?;
    stream.write_all(data)
}

fn field_block(first: Frame, stream: &mut impl Read, limits: &NetLimits) -> io::Result<Vec<u8>> {
    let mut payload = first.data.as_slice();
    if first.flags & 8 != 0 {
        let (&pad, rest) = payload
            .split_first()
            .ok_or_else(|| invalid("missing HEADERS pad length"))?;
        payload = rest
            .get(
                ..rest
                    .len()
                    .checked_sub(pad as usize)
                    .ok_or_else(|| invalid("bad HEADERS padding"))?,
            )
            .ok_or_else(|| invalid("bad HEADERS length"))?;
    }
    if first.flags & 0x20 != 0 {
        payload = payload.get(5..).ok_or_else(|| invalid("truncated HEADERS priority"))?;
    }
    let mut block = payload.to_vec();
    let mut flags = first.flags;
    while flags & 4 == 0 {
        let next = Frame::read(stream)?.ok_or_else(|| invalid("missing CONTINUATION"))?;
        if next.kind != 9 || next.id != first.id {
            return Err(invalid("interleaved header block"));
        }
        if next.data.len() > limits.max_head_bytes - block.len() {
            return Err(invalid("oversized header block"));
        }
        block.extend(next.data);
        flags = next.flags;
    }
    Ok(block)
}

struct Pending {
    credit: i64,
    body: Vec<u8>,
    sent: usize,
}

fn grant(window: &mut i64, data: &[u8]) -> io::Result<()> {
    let add = word(data)?;
    if add == 0 || *window + i64::from(add) > i64::from(i32::MAX) {
        return Err(invalid("invalid HTTP/2 window update"));
    }
    *window += i64::from(add);
    Ok(())
}

pub fn pseudo_request(headers: &Headers) -> io::Result<(String, String)> {
    let get = |name| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.to_string())
            .ok_or_else(|| invalid(format!("missing {name}")))
    };
    Ok((get(":method")?, get(":path")?))
}

fn serve_h2(
    stream: &mut Stream,
    hello: &Hello,
    port: Option<u16>,
    record: &mut impl FnMut(Capture) -> io::Result<()>,
) -> io::Result<()> {
    let mut preface = [0; 24];
    stream.read_exact(&mut preface)?;
    if &preface != PREFACE {
        return Err(invalid("invalid HTTP/2 connection preface"));
    }
    send(stream, 4, 0, 0, &[])?;
    let limits = NetLimits::default();
    let mut decoder = Decoder::default();
    let mut encoder = Encoder::default();
    let mut pending = BTreeMap::<u32, Pending>::new();
    let mut stream_window = 65535;
    let mut conn_window = 65535;
    let mut first = true;
    while let Some(frame) = Frame::read(stream)? {
        let id = frame.id;
        if first && (frame.kind != 4 || frame.flags & 1 != 0 || id != 0) {
            return Err(invalid("expected initial HTTP/2 SETTINGS"));
        }
        first = false;
        match frame.kind {
            4 if id == 0 && frame.flags & 1 == 0 && frame.data.len() % 6 == 0 => {
                for setting in frame.data.chunks_exact(6) {
                    let key = u16::from_be_bytes([setting[0], setting[1]]);
                    let n = u32::from_be_bytes(setting[2..].try_into().unwrap());
                    match key {
                        1 => encoder.set_max_size(n as usize),
                        4 if n > i32::MAX as u32 => return Err(invalid("invalid initial stream window")),
                        4 => {
                            let new_window = i64::from(n);
                            for response in pending.values_mut() {
                                response.credit += new_window - stream_window;
                                if response.credit > i64::from(i32::MAX) {
                                    return Err(invalid("stream window overflow"));
                                }
                            }
                            stream_window = new_window;
                        }
                        5 if !(16384..=0xff_ffff).contains(&n) => {
                            return Err(invalid("invalid HTTP/2 max frame size"))
                        }
                        _ => {}
                    }
                }
                send(stream, 4, 1, 0, &[])?;
            }
            4 if id == 0 && frame.flags & 1 != 0 && frame.data.is_empty() => {}
            4 | 9 => return Err(invalid("unexpected HTTP/2 control frame")),
            1 if id & 1 == 1 => {
                let block = field_block(frame, stream, &limits)?;
                let fields = decoder
                    .decode(&block, limits.max_head_bytes, limits.max_headers)
                    .map_err(invalid)?;
                let headers = fields
                    .into_iter()
                    .map(|(k, v)| {
                        (
                            k.into_iter().map(char::from).collect(),
                            v.into_iter().map(char::from).collect(),
                        )
                    })
                    .collect();
                let (method, path) = pseudo_request(&headers)?;
                let response = fixture(&method, &path, port);
                record(Capture::from_hello("h2", hello, method, path, headers))?;
                let mut fields = vec![(b":status".to_vec(), response.status.to_string().into_bytes())];
                fields.extend(
                    response
                        .headers
                        .into_iter()
                        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())),
                );
                send(
                    stream,
                    1,
                    if response.body.is_empty() { 5 } else { 4 },
                    id,
                    &encoder.encode(&fields),
                )?;
                if !response.body.is_empty() {
                    pending.insert(
                        id,
                        Pending {
                            credit: stream_window,
                            body: response.body,
                            sent: 0,
                        },
                    );
                }
            }
            8 if id == 0 => grant(&mut conn_window, &frame.data)?,
            8 => {
                if let Some(p) = pending.get_mut(&id) {
                    grant(&mut p.credit, &frame.data)?;
                }
            }
            6 if id == 0 && frame.flags & 1 == 0 && frame.data.len() == 8 => send(stream, 6, 1, 0, &frame.data)?,
            3 => {
                pending.remove(&id);
            }
            7 => break,
            0 if id != 0 && !frame.data.is_empty() => {
                let n = (frame.data.len() as u32).to_be_bytes();
                send(stream, 8, 0, 0, &n)?;
                if frame.flags & 1 == 0 {
                    send(stream, 8, 0, id, &n)?;
                }
            }
            _ => {}
        }
        for (&id, p) in &mut pending {
            let credit = conn_window.min(p.credit).max(0) as usize;
            let n = (p.body.len() - p.sent).min(credit).min(16384);
            if n > 0 {
                let end = p.sent + n;
                send(stream, 0, u8::from(end == p.body.len()), id, &p.body[p.sent..end])?;
                p.sent = end;
                p.credit -= n as i64;
                conn_window -= n as i64;
            }
        }
        pending.retain(|_, p| p.sent != p.body.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls_parse::identity;
    use makepad_os_net::crypto::sha256;
    use makepad_os_net::tls13::TlsClientConfig;
    use std::net::{Ipv4Addr, TcpListener};
    use std::thread;

    #[test]
    fn h2_loopback_decodes_padded_continuations_and_preserves_duplicate_headers() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let cert = identity()?;
        let mut cfg = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert.cert_der));
        cfg.alpn = vec![b"h2".to_vec()];
        let tcp = TcpStream::connect(listener.local_addr()?)?;
        tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
        let handle = thread::spawn(move || {
            let mut rows = vec![];
            serve(listener.accept()?.0, cert, None, |r| {
                rows.push(r);
                Ok(())
            })?;
            Ok::<_, io::Error>(rows)
        });
        let mut client = TlsStream::connect(tcp, cfg, &[5; 96])?;
        client.write_all(PREFACE)?;
        send(&mut client, 4, 0, 0, &[0, 4, 0, 0, 0, 0])?; // start at zero stream credit
        let mut encoder = Encoder::default();
        let fields = [
            (b":method".as_slice(), b"GET".as_slice()),
            (b":path", b"/api"),
            (b":scheme", b"https"),
            (b":authority", b"localhost"),
            (b"x-demo", b"first"),
            (b"x-demo", b"second"),
        ];
        let block = encoder.encode(&fields.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect::<Vec<_>>());
        let partial = [2, 0, 0, 0, 0, 0, block[0], 0, 0];
        send(&mut client, 1, 1 | 8 | 32, 1, &partial)?;
        send(&mut client, 9, 4, 1, &block[1..])?;
        while let Some(frame) = Frame::read(&mut client)? {
            if frame.kind == 1 {
                assert_eq!(frame.flags, 4);
                break;
            }
            assert_eq!(frame.kind, 4, "only SETTINGS precede response headers");
        }
        send(&mut client, 8, 0, 1, &512u32.to_be_bytes())?;
        let data = Frame::read(&mut client)?.ok_or_else(|| invalid("missing response body"))?;
        assert_eq!((data.kind, data.id, data.flags), (0, 1, 1));
        assert_eq!(data.data, fixture("GET", "/api", None).body);
        send(&mut client, 7, 0, 0, &[0; 8])?;
        let rows = handle.join().unwrap()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sni.as_deref(), Some("localhost"));
        assert_eq!(rows[0].protocol, "h2");
        assert_eq!(
            rows[0]
                .headers
                .iter()
                .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
                .collect::<Vec<_>>(),
            fields
        );
        Ok(())
    }
}
