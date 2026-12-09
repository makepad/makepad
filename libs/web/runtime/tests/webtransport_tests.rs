//! W3C WebTransport for page script, against a real QUIC + HTTP/3 + WebTransport server on a
//! loopback UDP socket: URL and option validation, streams both ways, datagrams, close, and the
//! session's teardown when the page navigates away.
#![forbid(unsafe_code)]

use makepad_web_crypto::{digest, HashAlg};
use makepad_web_net::h3::{H3Connection, H3Event};
use makepad_web_net::quic::{QuicEndpoint, TlsServerConfig};
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://app.example";

fn page(origin: &str) -> PageSession {
    let mut mock = MockTransport::default();
    for path in ["/", "/next"] {
        let mut response = RawHttpResponse::new(200, b"<!doctype html><body></body>".to_vec());
        response.headers = vec![("content-type".into(), "text/html".into())];
        mock.insert("GET", &Url::parse(&format!("{origin}{path}")).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::chromium_macos(), mock);
    page.handle_command(PageCommand::Navigate { url: format!("{origin}/") }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

/// Turns the page's event loop until `expr` reads `want`.
fn wait_for(page: &mut PageSession, expr: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while eval(page, expr) != want {
        assert!(Instant::now() < deadline, "timed out waiting for {expr} == {want} (got {})", eval(page, expr));
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let n = content.len();
    let mut out = vec![tag];
    match n {
        0..=127 => out.push(n as u8),
        128..=255 => out.extend([0x81, n as u8]),
        _ => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend(content);
    out
}
fn seq(parts: &[&[u8]]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

/// A self-signed P-256 certificate for the RFC 6979 A.2.5 test key, and its server config. The
/// client pins this exact certificate's SHA-256, so its own signature is never checked.
fn identity() -> (TlsServerConfig, [u8; 32]) {
    let d = hex("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721");
    let x = hex("60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6");
    let y = hex("7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299");
    let point = [&[4u8][..], &x, &y].concat();
    let ecdsa_sha256 = seq(&[&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02]]);
    let name = seq(&[&tlv(0x31, &seq(&[&[0x06, 0x03, 0x55, 0x04, 0x03], &tlv(0x0C, b"localhost")]))]);
    let validity = seq(&[&tlv(0x17, b"250101000000Z"), &tlv(0x18, b"20991231235959Z")]);
    let ec_p256 = seq(&[&[0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01], &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]]);
    let spki = seq(&[&ec_p256, &tlv(0x03, &[&[0u8][..], &point].concat())]);
    let tbs = seq(&[&tlv(0xA0, &tlv(0x02, &[2])), &tlv(0x02, &[1]), &ecdsa_sha256, &name, &validity, &name, &spki]);
    let signature = seq(&[&tlv(0x02, &[1]), &tlv(0x02, &[1])]);
    let cert = seq(&[&tbs, &ecdsa_sha256, &tlv(0x03, &[&[0u8][..], &signature].concat())]);
    let hash: [u8; 32] = digest(HashAlg::Sha256, &cert).try_into().unwrap();
    let key: [u8; 97] = [point, d].concat().try_into().unwrap();
    (TlsServerConfig { cert_der: cert, key_x963: key }, hash)
}

/// What the server saw.
#[derive(Default)]
struct ServerLog {
    session_closed: Option<(u32, String)>,
    connection_closed: bool,
    /// Bytes script wrote on a stream the server opened.
    replies: Vec<u8>,
}

struct Server {
    port: u16,
    hash: [u8; 32],
    log: Arc<Mutex<ServerLog>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A WebTransport server: echoes client bidirectional streams and datagrams, answers a client
/// unidirectional stream with `uni:` and its bytes on a stream of its own, and (with `push`) opens
/// a bidirectional and a unidirectional stream toward the client as soon as the session is up.
fn server(push: bool) -> Server {
    let (cfg, hash) = identity();
    let mut ep = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0").unwrap(), cfg, Default::default(), Duration::from_secs(5)).unwrap();
    let port = ep.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(ServerLog::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let (shared, flag) = (log.clone(), stop.clone());
    let thread = std::thread::spawn(move || {
        let mut h3 = H3Connection::default();
        let mut buffers: HashMap<u64, Vec<u8>> = HashMap::new();
        let mut pushed_bidi = None;
        while !flag.load(Ordering::Relaxed) {
            if ep.poll().is_err() {
                break;
            }
            let Some(c) = ep.connection() else {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            };
            if c.closed() {
                shared.lock().unwrap().connection_closed = true;
            } else if c.connected() {
                h3.start(c).unwrap();
                if h3.poll(c).is_err() {
                    shared.lock().unwrap().connection_closed = true;
                }
            }
            while let Some(event) = h3.next_event() {
                match event {
                    H3Event::Headers { id, fields } if fields.contains(&(":protocol".into(), "webtransport".into())) => {
                        assert!(fields.contains(&(":path".into(), "/wt?x=1".into())), "{fields:?}");
                        assert!(fields.contains(&("origin".into(), ORIGIN.into())), "{fields:?}");
                        h3.respond(c, id, 200, &vec![], false).unwrap();
                        if push {
                            let bidi = h3.open_session_stream(c, id, false).unwrap();
                            c.send_stream(bidi, b"server-bidi", true).unwrap();
                            pushed_bidi = Some(bidi);
                            let uni = h3.open_session_stream(c, id, true).unwrap();
                            c.send_stream(uni, b"server-uni", true).unwrap();
                        }
                    }
                    H3Event::WebTransportStream { session, id, bytes, fin } => {
                        let buf = buffers.entry(id).or_default();
                        buf.extend(bytes);
                        if !fin {
                            continue;
                        }
                        let data = buffers.remove(&id).unwrap();
                        if Some(id) == pushed_bidi {
                            shared.lock().unwrap().replies.extend(data);
                        } else if id & 2 == 0 {
                            c.send_stream(id, &data, true).unwrap();
                        } else {
                            let uni = h3.open_session_stream(c, session, true).unwrap();
                            c.send_stream(uni, &[b"uni:".as_slice(), &data].concat(), true).unwrap();
                        }
                    }
                    H3Event::Datagram { session, bytes } => h3.session_datagram(c, session, &bytes).unwrap(),
                    H3Event::SessionClosed { code, reason, .. } => shared.lock().unwrap().session_closed = Some((code, reason)),
                    H3Event::Closed(_) => shared.lock().unwrap().connection_closed = true,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    Server { port, hash, log, stop, thread: Some(thread) }
}

/// Script helpers and the session's constructor call.
fn open_js(s: &Server) -> String {
    let hash = s.hash.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    format!(r#"
        window.log = [];
        const bytes = s => Uint8Array.from(s, c => c.charCodeAt(0));
        const text = u8 => String.fromCharCode(...u8);
        async function readAll(rs) {{
            const r = rs.getReader();
            let out = '';
            for (;;) {{ const {{ value, done }} = await r.read(); if (done) return out; out += text(value); }}
        }}
        const wt = new WebTransport('https://127.0.0.1:{port}/wt?x=1', {{
            serverCertificateHashes: [{{ algorithm: 'sha-256', value: new Uint8Array([{hash}]) }}],
        }});
        window.wt = wt;
    "#, port = s.port)
}

#[test]
fn webtransport_js_rejects_invalid_and_insecure_urls() {
    let mut p = page(ORIGIN);
    let thrown = eval(&mut p, r#"
        const name = f => { try { f(); return 'none'; } catch (e) { return e.name; } };
        [
            name(() => new WebTransport('http://127.0.0.1:4433/')),
            name(() => new WebTransport('wss://example.com/')),
            name(() => new WebTransport('https://[::1/')),
            name(() => new WebTransport('https://example.com/#frag')),
            name(() => new WebTransport()),
            name(() => WebTransport('https://example.com/')),
            name(() => new WebTransport('https://example.com/', { congestionControl: 'fast' })),
            name(() => new WebTransport('https://example.com/', { serverCertificateHashes: 5 })),
            name(() => new WebTransport('https://example.com/', { allowPooling: true,
                serverCertificateHashes: [{ algorithm: 'sha-256', value: new Uint8Array(32) }] })),
            name(() => new WebTransportBidirectionalStream()),
        ].join()
    "#);
    assert_eq!(thrown, "SyntaxError,SyntaxError,SyntaxError,SyntaxError,TypeError,TypeError,TypeError,TypeError,NotSupportedError,TypeError");
    let error = eval(&mut p, r#"
        const e = new WebTransportError('boom', { streamErrorCode: 5 });
        const s = new WebTransportError('x', { source: 'session' });
        [e instanceof DOMException, e instanceof WebTransportError, e.name, e.message, e.source, e.streamErrorCode,
            s.source, s.streamErrorCode, Object.prototype.toString.call(e)].join()
    "#);
    assert_eq!(error, "true,true,WebTransportError,boom,stream,5,session,,[object WebTransportError]");
    // A blocked port fails the session, as a fetch to it would, rather than the constructor.
    eval(&mut p, r#"
        window.log = [];
        const wt = new WebTransport('https://127.0.0.1:25/', { congestionControl: 'low-latency' });
        log.push(wt.congestionControl, wt.reliability, wt.datagrams.maxDatagramSize > 1000);
        wt.ready.catch(e => log.push('ready:' + e.name + ':' + e.source));
        wt.closed.catch(e => log.push('closed:' + e.name));
        wt.createBidirectionalStream().catch(e => log.push('create:' + e.name));
    "#);
    wait_for(&mut p, "log.join()", "low-latency,pending,true,ready:WebTransportError:session,closed:WebTransportError,create:InvalidStateError");
    // `[SecureContext]`: a page over plain HTTP has no WebTransport at all.
    let mut insecure = page("http://app.example");
    assert_eq!(eval(&mut insecure, "[typeof WebTransport, typeof WebTransportError, isSecureContext].join()"), "undefined,undefined,false");
}

#[test]
fn webtransport_js_loopback_bidi_uni_datagrams_and_close() {
    let s = server(false);
    let mut p = page(ORIGIN);
    eval(&mut p, &format!("{}{}", open_js(&s), r#"
        (async () => {
            await wt.ready;
            log.push('ready:' + wt.reliability);
            const bidi = await wt.createBidirectionalStream();
            log.push(bidi instanceof WebTransportBidirectionalStream, bidi.readable instanceof ReadableStream, bidi.writable instanceof WritableStream);
            const w = bidi.writable.getWriter();
            await w.write(bytes('hello '));
            await w.write(bytes('bidi'));
            await w.close();
            log.push('bidi:' + await readAll(bidi.readable));
            const uni = await wt.createUnidirectionalStream();
            const uw = uni.getWriter();
            await uw.write(bytes('one-way'));
            await uw.close();
            const { value: incoming } = await wt.incomingUnidirectionalStreams.getReader().read();
            log.push(await readAll(incoming));
            const dw = wt.datagrams.writable.getWriter();
            const dr = wt.datagrams.readable.getReader();
            await dw.write(bytes('ping'));
            const { value: dg } = await dr.read();
            log.push('datagram:' + text(dg));
            wt.close({ closeCode: 7, reason: 'done' });
            const info = await wt.closed;
            log.push('closed:' + info.closeCode + ':' + info.reason);
            await wt.ready.then(() => log.push('ready stays resolved'));
            await wt.createBidirectionalStream().catch(e => log.push('after close:' + e.name));
            wt.close();
        })().catch(e => log.push('error:' + e.name + ':' + e.message));
    "#));
    wait_for(&mut p, "log.join('|')",
        "ready:supports-unreliable|true|true|true|bidi:hello bidi|uni:one-way|datagram:ping|closed:7:done|ready stays resolved|after close:InvalidStateError");
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.log.lock().unwrap().session_closed.is_none() {
        assert!(Instant::now() < deadline, "the server never saw CLOSE_SESSION");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(s.log.lock().unwrap().session_closed, Some((7, "done".into())));
}

#[test]
fn webtransport_js_incoming_server_streams_and_navigation_teardown() {
    let s = server(true);
    let mut p = page(ORIGIN);
    eval(&mut p, &format!("{}{}", open_js(&s), r#"
        (async () => {
            await wt.ready;
            const { value: bs } = await wt.incomingBidirectionalStreams.getReader().read();
            log.push(bs instanceof WebTransportBidirectionalStream, await readAll(bs.readable));
            const bw = bs.writable.getWriter();
            await bw.write(bytes('reply'));
            await bw.close();
            const { value: us } = await wt.incomingUnidirectionalStreams.getReader().read();
            log.push(await readAll(us));
        })().catch(e => log.push('error:' + e.name + ':' + e.message));
    "#));
    wait_for(&mut p, "log.join('|')", "true|server-bidi|server-uni");
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.log.lock().unwrap().replies != b"reply" {
        assert!(Instant::now() < deadline, "the server never read the reply");
        std::thread::sleep(Duration::from_millis(2));
    }
    // The session is still open; navigating away closes it and joins its thread.
    let start = Instant::now();
    p.handle_command(PageCommand::Navigate { url: format!("{ORIGIN}/next") }, &mut FixedTextMeasurer);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(2), "teardown took {:?}", start.elapsed());
    assert_eq!(eval(&mut p, "[typeof wt, location.pathname].join()"), "undefined,/next");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = s.log.lock().unwrap();
        if log.session_closed.is_some() || log.connection_closed {
            break;
        }
        drop(log);
        assert!(Instant::now() < deadline, "the server never saw the session end");
        std::thread::sleep(Duration::from_millis(2));
    }
}
