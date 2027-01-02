//! Bodies that stream, exchanges that end on the wire, and what each phase of one may take. Every
//! server here is a loopback one that holds its answer back until the client has shown what it
//! has of it, so an order of events is proved by a barrier and never by a clock.
#![forbid(unsafe_code)]

use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{TlsClientConfig, TlsServerConfig, TlsStream};
use makepad_web_net::h3::{AltSvcTransport, H3Connection, H3Event};
use makepad_web_net::quic::QuicEndpoint;
use makepad_web_net::*;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
/// How long a transfer may stand still in the tests of that.
const SHORT: Duration = Duration::from_millis(400);
/// The pauses of a transfer that moves.
const PAUSE: Duration = Duration::from_millis(40);

fn url(s: &str) -> Url { Url::parse(s).unwrap() }

/// A loopback server's identity, and the client configuration that trusts it alone.
fn identity() -> (TlsServerConfig, impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) {
    let key = p256_key_from_secret(&[61; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let pin = sha256(&cert);
    (TlsServerConfig { cert_der: cert, key_x963: key }, move |_: &str| TlsClientConfig::pinned(Some("localhost".into()), pin))
}

fn read_head(reader: &mut impl BufRead) -> String {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") { assert_ne!(reader.read_line(&mut head).unwrap(), 0, "{head}"); }
    head
}

fn accept(listener: &TcpListener) -> TcpStream {
    let (tcp, _) = listener.accept().unwrap();
    tcp.set_nodelay(true).unwrap();
    tcp.set_read_timeout(Some(WAIT)).unwrap();
    tcp
}

fn accept_tls(listener: &TcpListener, cfg: TlsServerConfig, protocol: &[u8]) -> TlsStream<TcpStream> {
    TlsStream::accept_alpn(accept(listener), cfg, &[7; 96], &[protocol]).unwrap()
}

/// Whether the peer has ended the connection: nothing more arrives, and not for want of time.
fn ended(reader: &mut impl Read) -> bool {
    match reader.read(&mut [0]) {
        Ok(n) => n == 0,
        Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

fn timed_out<T>(result: Result<T, NetError>, what: &str) {
    match result {
        Err(NetError::Io(e)) => assert_eq!((e.kind(), e.to_string().as_str()), (ErrorKind::TimedOut, what)),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("an answer"),
    }
}

fn next(body: &mut IncomingBody) -> Vec<u8> { body.next_chunk().unwrap().expect("more of the body").to_vec() }

#[test]
fn http1_over_tls_hands_the_head_over_before_the_body_and_cancels_the_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://127.0.0.1:{}/", listener.local_addr().unwrap().port()));
    let (cfg, trust) = identity();
    let (release, gate) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept_tls(&listener, cfg, b"http/1.1"));
        read_head(&mut reader);
        let tls = reader.get_mut();
        for part in ["HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n", "first", "second"] {
            tls.write_all(part.as_bytes()).unwrap();
            tls.flush().unwrap();
            gate.recv_timeout(WAIT).unwrap();
        }
        ended(&mut reader)
    });
    let cancel = CancelToken::new();
    let StreamResponse { head, mut body } =
        TcpTransport::with_tls(trust).round_trip_stream(StreamRequest::new("GET", target), cancel.clone()).unwrap();
    assert_eq!(head.status, 200);
    release.send(()).unwrap();
    assert_eq!(next(&mut body), b"first");
    release.send(()).unwrap();
    assert_eq!(next(&mut body), b"second");
    cancel.cancel();
    release.send(()).unwrap();
    assert!(matches!(body.next_chunk(), Err(NetError::Aborted)));
    assert!(server.join().unwrap(), "the server's socket ended long before its body did");
}

fn frame_in(s: &mut impl Read) -> (u8, u8, u32, Vec<u8>) {
    let mut head = [0; 9];
    s.read_exact(&mut head).unwrap();
    let mut payload = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
    s.read_exact(&mut payload).unwrap();
    (head[3], head[4], u32::from_be_bytes(head[5..9].try_into().unwrap()), payload)
}
fn frame_out(s: &mut impl Write, kind: u8, flags: u8, id: u32, payload: &[u8]) {
    let len = (payload.len() as u32).to_be_bytes();
    s.write_all(&[&[len[1], len[2], len[3], kind, flags], &id.to_be_bytes()[..], payload].concat()).unwrap();
    s.flush().unwrap();
}
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const CANCEL: [u8; 4] = 8u32.to_be_bytes();
/// `:status: 200` in HPACK's static table.
const STATUS_200: [u8; 1] = [0x88];

/// Reads up to the next request, for its stream id.
fn request_h2(tls: &mut impl Read) -> u32 {
    loop {
        let (kind, _, id, _) = frame_in(tls);
        if kind == HEADERS { return id; }
    }
}

#[test]
fn hints_admit_addresses_without_http_and_a_preconnect_serves_the_first_h2_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = url(&format!("https://assets.test:{port}/img"));
    let (cfg, trust) = identity();
    let client = TcpTransport::with_tls(trust);
    let resolve = |_: &str, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]);
    let warm = |kind, space| with_lookup(resolve, || with_initiator(space, || {
        client.warm_connection(&target, kind, &NetLimits::default(), &CancelToken::new())
    }));
    assert!(warm(ConnectionHint::Preconnect, AddressSpace::Public).is_err());
    warm(ConnectionHint::DnsPrefetch, AddressSpace::Local).unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    listener.set_nonblocking(false).unwrap();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let id = request_h2(&mut tls);
        frame_out(&mut tls, HEADERS, 4, id, b"\x88");
        frame_out(&mut tls, 0, 1, id, b"img");
    });
    warm(ConnectionHint::Preconnect, AddressSpace::Local).unwrap();
    let mut res = with_lookup(|_, _| panic!("the preconnected H2 session must be reused"), || {
        client.round_trip_stream(StreamRequest::new("GET", target), CancelToken::new()).unwrap()
    });
    let timing = res.body.head_timing().unwrap();
    assert!(timing.connection_reused && timing.protocol == HttpProtocol::Http2);
    assert_eq!(res.body.collect_bounded(3).unwrap(), b"img");
    server.join().unwrap();
}

#[test]
fn http2_navigation_redirect_download_and_sibling_share_one_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let (cfg, trust) = identity();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        assert_eq!(tls.conn().negotiated_alpn(), Some(&b"h2"[..]));
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let redirect = request_h2(&mut tls);
        // :status 302, location: /file. Dropping this unfinished redirect must
        // reset only its stream, leaving the connection for the next hop.
        frame_out(&mut tls, HEADERS, 4, redirect, b"\x08\x03302\x0f\x1f\x05/file");
        let (mut reset, mut file) = (false, None);
        while !reset || file.is_none() {
            match frame_in(&mut tls) {
                (RST_STREAM, _, id, reason) => {
                    assert_eq!((id, reason), (redirect, CANCEL.to_vec()));
                    reset = true;
                }
                (HEADERS, _, id, _) => file = Some(id),
                _ => {}
            }
        }
        let file = file.unwrap();
        // Content-Disposition: attachment, Content-Length: 65536.
        frame_out(&mut tls, HEADERS, 4, file, b"\x88\x0f\x0a\x0aattachment\x0f\x0d\x0565536");
        for _ in 0..4 { frame_out(&mut tls, 0, 0, file, &[7; 16384]); }
        // The attachment is unread. A whole credit batch is outstanding.
        let mut connection_credit = false;
        let sibling = loop {
            match frame_in(&mut tls) {
                (8, _, 0, _) => connection_credit = true,
                (8, _, id, _) if id == file => panic!("read-ahead credited the unread download"),
                (HEADERS, _, id, _) => break id,
                _ => {}
            }
        };
        assert_eq!((redirect, file, sibling), (1, 3, 5));
        frame_out(&mut tls, HEADERS, 4, sibling, &STATUS_200);
        frame_out(&mut tls, 0, 1, sibling, b"body{}");
        // A trailer waits for the reader, independently of connection credit.
        loop {
            match frame_in(&mut tls) {
                (8, _, 0, _) => connection_credit = true,
                (8, _, id, bytes) if id == file => {
                    assert_eq!(u32::from_be_bytes(bytes.try_into().unwrap()), 65536);
                    break;
                }
                _ => {}
            }
        }
        assert!(connection_credit);
        frame_out(&mut tls, HEADERS, 5, file, b"\x00\x05x-end\x03yes");
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    });
    let transport = TcpTransport::with_tls(trust);
    let get = |path| StreamRequest::new("GET", url(&format!("{base}{path}")));
    let redirect = transport.round_trip_stream(get("/"), CancelToken::new()).unwrap();
    assert_eq!(redirect.head.status, 302);
    assert_eq!(redirect.head.headers, [("location".into(), "/file".into())]);
    drop(redirect);
    let mut request = get("/file");
    request.limits.max_body_bytes = 1;
    request.window = 3072;
    let mut download = transport.round_trip_stream(request, CancelToken::new()).unwrap();
    assert_eq!(download.head.headers[0], ("content-disposition".into(), "attachment".into()));
    assert_eq!(download.head.peer_ip, Some("127.0.0.1".parse().unwrap()));
    let style = RawHttpRequest { method: "GET".into(), url: url(&format!("{base}/a.css")), headers: vec![], body: vec![] };
    let (response, timing) = transport.round_trip_timed(&style, &NetLimits::default()).unwrap();
    assert_eq!(response.body, b"body{}");
    assert_eq!(timing.protocol, HttpProtocol::Http2);
    assert!(timing.connection_reused);
    assert_eq!((timing.dns_us, timing.tcp_us, timing.tls_us), (0, 0, 0));
    let mut count = 0;
    while let Some(bytes) = download.body.next_chunk().unwrap() {
        assert!((1..=3072).contains(&bytes.len()) && bytes.iter().all(|b| *b == 7));
        count += bytes.len();
    }
    assert_eq!(count, 65536);
    assert_eq!(download.body.trailers().unwrap(), &[("x-end".into(), "yes".into())]);
    server.join().unwrap();
}

#[test]
fn http2_cancel_before_and_after_the_head_only_resets_that_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let (cfg, trust) = identity();
    let (seen, arrived) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        for expected in [1, 3, 5] {
            let id = request_h2(&mut tls);
            assert_eq!(id, expected);
            if id != 3 { seen.send(()).unwrap(); }
            else { frame_out(&mut tls, HEADERS, 4, id, &STATUS_200); }
            loop {
                let (kind, _, stream, payload) = frame_in(&mut tls);
                if kind != RST_STREAM { continue; }
                assert_eq!((stream, payload), (id, CANCEL.to_vec()));
                break;
            }
        }
        let id = request_h2(&mut tls);
        assert_eq!(id, 7);
        frame_out(&mut tls, HEADERS, 5, id, &STATUS_200);
    });
    let transport = TcpTransport::with_tls(trust);
    let get = || StreamRequest::new("GET", target.clone());
    let cancel = CancelToken::new();
    thread::scope(|scope| {
        let waiting = scope.spawn(|| transport.round_trip_stream(get(), cancel.clone()));
        arrived.recv_timeout(WAIT).unwrap();
        cancel.cancel();
        assert!(matches!(waiting.join().unwrap(), Err(NetError::Aborted)));
    });
    let cancel = CancelToken::new();
    let mut res = transport.round_trip_stream(get(), cancel.clone()).unwrap();
    cancel.cancel();
    assert!(matches!(res.body.next_chunk(), Err(NetError::Aborted)));
    let cancel = CancelToken::new();
    let raw = RawHttpRequest { method: "GET".into(), url: target.clone(), headers: vec![], body: vec![] };
    thread::scope(|scope| {
        let waiting = scope.spawn(|| transport.round_trip_cancellable(&raw, &NetLimits::default(), &cancel));
        arrived.recv_timeout(WAIT).unwrap();
        cancel.cancel();
        assert!(matches!(waiting.join().unwrap(), Err(NetError::Aborted)));
    });
    let mut res = transport.round_trip_stream(get(), CancelToken::new()).unwrap();
    assert!(res.body.next_chunk().unwrap().is_none());
    server.join().unwrap();
}

#[test]
fn http2_cancel_mid_header_still_updates_hpack_for_the_next_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let (cfg, trust) = identity();
    let (partial, ready) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let id = request_h2(&mut tls);
        // END_STREAM, but the indexed literal x: v is missing its value.
        frame_out(&mut tls, HEADERS, 1, id, b"\x88\x40\x01x\x01");
        partial.send(()).unwrap();
        loop {
            let (kind, _, stream, payload) = frame_in(&mut tls);
            if kind == RST_STREAM {
                assert_eq!((stream, payload), (id, CANCEL.to_vec()));
                break;
            }
        }
        frame_out(&mut tls, 9, 4, id, b"v");
        let next = request_h2(&mut tls);
        assert_eq!(next, id + 2);
        // Dynamic entry 62 must be available even though its stream is gone.
        frame_out(&mut tls, HEADERS, 5, next, b"\x88\xbe");
    });
    let transport = TcpTransport::with_tls(trust);
    let cancel = CancelToken::new();
    thread::scope(|scope| {
        let call = scope.spawn(|| transport.round_trip_stream(StreamRequest::new("GET", target.clone()), cancel.clone()));
        ready.recv_timeout(WAIT).unwrap();
        cancel.cancel();
        assert!(matches!(call.join().unwrap(), Err(NetError::Aborted)));
    });
    let mut res = transport.round_trip_stream(StreamRequest::new("GET", target), CancelToken::new()).unwrap();
    assert!(res.head.headers.contains(&("x".into(), "v".into())));
    assert!(res.body.next_chunk().unwrap().is_none());
    server.join().unwrap();
}

#[test]
fn http2_final_head_precedes_a_length_error_and_connection_reuse() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let (cfg, trust) = identity();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let id = request_h2(&mut tls);
        frame_out(&mut tls, HEADERS, 4, id, b"\x08\x03103");
        frame_out(&mut tls, HEADERS, 4, id, b"\x88\x0f\x0d\x013");
        frame_out(&mut tls, 0, 1, id, b"ab");
        let next = request_h2(&mut tls);
        assert_eq!(next, id + 2);
        frame_out(&mut tls, HEADERS, 5, next, &STATUS_200);
    });
    let transport = TcpTransport::with_tls(trust);
    let get = || transport.round_trip_stream(StreamRequest::new("GET", target.clone()), CancelToken::new()).unwrap();
    let mut res = get();
    assert_eq!(res.head.status, 200);
    assert_eq!(next(&mut res.body), b"ab");
    assert!(matches!(res.body.next_chunk(), Err(NetError::InvalidHttp(_) | NetError::PrematureEof)));
    assert!(get().body.next_chunk().unwrap().is_none());
    server.join().unwrap();
}

#[test]
fn empty_http1_redirect_is_reusable_even_if_the_reader_is_dropped() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let (cfg, trust) = identity();
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept_tls(&listener, cfg, b"http/1.1"));
        read_head(&mut reader);
        let tls = reader.get_mut();
        tls.write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n").unwrap();
        tls.flush().unwrap();
        assert!(read_head(&mut reader).starts_with("GET /next "));
        let tls = reader.get_mut();
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
        tls.flush().unwrap();
    });
    let transport = TcpTransport::with_tls(trust);
    let cancel = CancelToken::new();
    let first = transport.round_trip_stream(StreamRequest::new("GET", target.clone()), cancel.clone()).unwrap();
    assert_eq!(first.head.status, 302);
    let mut second = transport.round_trip_stream(
        StreamRequest::new("GET", Url::parse_with_base("/next", &target).unwrap()), CancelToken::new()).unwrap();
    assert!(second.body.head_timing().unwrap().connection_reused);
    drop(first);
    cancel.cancel();
    assert_eq!(second.body.collect_bounded(2).unwrap(), b"ok");
    server.join().unwrap();
}

#[test]
fn busy_http1_siblings_never_wait_for_a_silent_upgrade() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = udp.local_addr().unwrap().port();
    let (cfg, trust) = identity();
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept_tls(&listener, cfg.clone(), b"http/1.1"));
        read_head(&mut reader);
        let tls = reader.get_mut();
        write!(tls, "HTTP/1.1 200 OK\r\nAlt-Svc: h3=\":{port}\"; ma=60\r\nContent-Length: 0\r\n\r\n").unwrap();
        tls.flush().unwrap();
        read_head(&mut reader);
        let tls = reader.get_mut();
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n").unwrap();
        tls.flush().unwrap();
        let mut sibling = accept_tls(&listener, cfg, b"http/1.1");
        read_head(&mut BufReader::new(&mut sibling));
        sibling.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        sibling.flush().unwrap();
        tls.write_all(b"!").unwrap();
        tls.flush().unwrap();
    });
    let transport = AltSvcTransport::new(TcpTransport::with_tls(trust));
    let get = || transport.round_trip_stream(StreamRequest::new("GET", target.clone()), CancelToken::new()).unwrap();
    assert_eq!(get().head.status, 200);
    let mut slow = get();
    udp.set_read_timeout(Some(Duration::from_millis(350))).unwrap();
    assert!(udp.recv_from(&mut [0; 1500]).unwrap().0 >= 1200);
    let start = Instant::now();
    assert_eq!(get().head.status, 200);
    assert!(start.elapsed() < Duration::from_millis(550), "waited for the UDP timeout: {:?}", start.elapsed());
    assert_eq!(slow.body.collect_bounded(1).unwrap(), b"!");
    server.join().unwrap();
}

#[test]
fn silent_quic_never_blocks_a_warm_http2_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = udp.local_addr().unwrap().port();
    let (cfg, trust) = identity();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let hint = request_h2(&mut tls);
        let alt = format!("h3=\":{port}\"; ma=60");
        let mut head = b"\x88\x00\x07alt-svc".to_vec();
        head.push(alt.len() as u8);
        head.extend(alt.as_bytes());
        frame_out(&mut tls, HEADERS, 5, hint, &head);
        let next = request_h2(&mut tls);
        assert_eq!(next, hint + 2);
        frame_out(&mut tls, HEADERS, 5, next, &STATUS_200);
    });
    let transport = AltSvcTransport::new(TcpTransport::with_tls(trust));
    let hint = RawHttpRequest { method: "GET".into(), url: target.clone(), headers: vec![], body: vec![] };
    transport.round_trip(&hint, &NetLimits::default()).unwrap();
    assert!(transport.alternative(&target.origin()).is_some());
    let start = Instant::now();
    let res = transport.round_trip_stream(StreamRequest::new("GET", target), CancelToken::new()).unwrap();
    assert_eq!(res.head.status, 200);
    let elapsed = start.elapsed();
    eprintln!("Warm HTTP/2 with silent UDP {elapsed:?}");
    assert!(elapsed < Duration::from_millis(180), "already connected: {elapsed:?}");
    udp.set_read_timeout(Some(Duration::from_millis(350))).unwrap();
    assert!(udp.recv_from(&mut [0; 1500]).unwrap().0 >= 1200, "QUIC Initial on the side");
    server.join().unwrap();
}

#[test]
fn cold_silent_quic_gives_tcp_a_turn_after_one_head_start() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = udp.local_addr().unwrap().port();
    let (cfg, trust) = identity();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg.clone(), b"http/1.1");
        read_head(&mut BufReader::new(&mut tls));
        write!(tls, "HTTP/1.1 200 OK\r\nAlt-Svc: h3=\":{port}\"; ma=60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        tls.flush().unwrap();
        drop(tls);
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let next = request_h2(&mut tls);
        frame_out(&mut tls, HEADERS, 5, next, &STATUS_200);
    });
    let transport = AltSvcTransport::new(TcpTransport::with_tls(trust));
    let mut req = RawHttpRequest { method: "GET".into(), url: target, headers: vec![], body: vec![] };
    transport.round_trip(&req, &NetLimits::default()).unwrap();
    assert!(transport.alternative(&req.url.origin()).is_some());
    req.method = "POST".into();
    let start = Instant::now();
    let (res, timing) = transport.round_trip_timed(&req, &NetLimits::default()).unwrap();
    let elapsed = start.elapsed();
    eprintln!("Cold TCP fallback with silent UDP {elapsed:?}");
    assert_eq!((res.status, timing.protocol), (200, HttpProtocol::Http2));
    assert!((Duration::from_millis(150)..Duration::from_millis(550)).contains(&elapsed), "{elapsed:?}");
    udp.set_nonblocking(true).unwrap();
    assert!(udp.recv_from(&mut [0; 1500]).unwrap().0 >= 1200);
    server.join().unwrap();
}

#[test]
fn http2_queued_request_times_out_while_the_only_stream_has_a_paused_reader() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let (cfg, trust) = identity();
    let (release, gate) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[0, 3, 0, 0, 0, 1]);
        let first = request_h2(&mut tls);
        frame_out(&mut tls, HEADERS, 4, first, &STATUS_200);
        frame_out(&mut tls, 0, 0, first, b"a");
        gate.recv_timeout(Duration::from_millis(750)).unwrap();
        frame_out(&mut tls, 0, 1, first, b"b");
        let third = request_h2(&mut tls);
        assert_eq!(third, first + 2, "the queued request never reached the wire");
        frame_out(&mut tls, HEADERS, 5, third, &STATUS_200);
    });
    let client = TcpTransport::with_tls(trust);
    let get = || StreamRequest::new("GET", target.clone());
    let mut res = client.round_trip_stream(get(), CancelToken::new()).unwrap();
    let mut impatient = get();
    impatient.limits.header_timeout = Duration::from_millis(70);
    timed_out(client.round_trip_stream(impatient, CancelToken::new()), "no HTTP/2 stream available in time");
    release.send(()).unwrap();
    assert_eq!(res.body.collect_bounded(2).unwrap(), b"ab");
    assert_eq!(client.round_trip_stream(get(), CancelToken::new()).unwrap().head.status, 200);
    server.join().unwrap();
}

#[test]
fn http2_resets_the_stream_that_stalls_and_keeps_its_sibling() {
    for headless in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cfg, trust) = identity();
        let (opened, first) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut tls = accept_tls(&listener, cfg, b"h2");
            tls.read_exact(&mut [0; 24]).unwrap();
            frame_out(&mut tls, SETTINGS, 0, 0, &[]);
            let slow = request_h2(&mut tls);
            opened.send(()).unwrap();
            let stuck = request_h2(&mut tls);
            frame_out(&mut tls, HEADERS, 4, slow, &STATUS_200);
            if !headless { frame_out(&mut tls, HEADERS, 4, stuck, &STATUS_200); }
            // The first stream moves for as long as it takes the client to give up on the second.
            tls.get_ref().set_read_timeout(Some(PAUSE)).unwrap();
            let (mut seen, mut drips) = (Vec::new(), 0);
            while !(seen.len() >= 9 && seen.ends_with(&CANCEL)) {
                assert!(drips < 200, "no RST_STREAM in {seen:?}");
                frame_out(&mut tls, 0, 0, slow, b".");
                drips += 1;
                let mut bytes = [0; 256];
                match tls.read(&mut bytes) {
                    Ok(n) => seen.extend(&bytes[..n]),
                    Err(e) => assert!(matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut), "{e}"),
                }
            }
            let reset = &seen[seen.len() - 13..];
            assert_eq!(reset, [&[0, 0, 4, RST_STREAM, 0], &stuck.to_be_bytes()[..], &CANCEL].concat());
            frame_out(&mut tls, 0, 1, slow, b"!");
            tls.get_ref().set_read_timeout(Some(WAIT)).unwrap();
            // Nobody opened a second connection for the sibling.
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err());
            drips
        });
        let transport = TcpTransport::with_tls(trust);
        let get = |path: &str, limits: &NetLimits| {
            let req = RawHttpRequest { method: "GET".into(), url: url(&format!("https://127.0.0.1:{port}/{path}")), headers: vec![], body: vec![] };
            transport.round_trip(&req, limits)
        };
        let patient = NetLimits::default();
        let hasty = NetLimits { header_timeout: SHORT, idle_progress_timeout: SHORT, ..NetLimits::default() };
        thread::scope(|scope| {
            let slow = scope.spawn(|| get("slow", &patient));
            first.recv_timeout(WAIT).unwrap();
            timed_out(get("stuck", &hasty), if headless { "no response head in time" } else { "the response stalled" });
            let body = slow.join().unwrap().unwrap().body;
            let drips = server.join().unwrap();
            assert_eq!(body, [vec![b'.'; drips], vec![b'!']].concat());
        });
    }
}

/// What an HTTP/3 server does with one request, and when it goes on.
enum Step {
    Head(u64),
    Data(u64, Vec<u8>, bool),
}

/// An HTTP/3 server for one connection, which tells of its requests and the streams that ended,
/// and answers when told to.
struct H3Server {
    port: u16,
    steps: mpsc::Sender<Step>,
    events: mpsc::Receiver<H3Event>,
    thread: JoinHandle<io::Result<()>>,
}
impl H3Server {
    fn start() -> (Self, impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) {
        let (cfg, trust) = identity();
        let mut server = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0").unwrap(), cfg, Default::default(), WAIT).unwrap();
        let port = server.local_addr().unwrap().port();
        let (steps, todo) = mpsc::channel();
        let (tell, events) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut h3 = H3Connection::default();
            loop {
                server.poll()?;
                if let Some(c) = server.connection().filter(|c| c.connected() || c.closed()) {
                    if c.closed() { return Ok(()); }
                    h3.start(c)?;
                    h3.poll(c)?;
                    while let Some(event) = h3.next_event() { let _ = tell.send(event); }
                    loop {
                        match todo.try_recv() {
                            Ok(Step::Head(id)) => h3.respond(c, id, 200, &vec![], false)?,
                            Ok(Step::Data(id, bytes, fin)) => h3.data(c, id, &bytes, fin)?,
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                        }
                    }
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        (Self { port, steps, events, thread }, trust)
    }

    fn wait(&self, what: impl Fn(&H3Event) -> Option<u64>) -> u64 {
        loop {
            let event = self.events.recv_timeout(WAIT).expect("an HTTP/3 event");
            if let Some(id) = what(&event) { return id; }
        }
    }
    fn request(&self) -> u64 {
        self.wait(|event| match event { H3Event::Finished(id) => Some(*id), _ => None })
    }

    /// A transport that knows of this server as the alternative of `https://h3.test`, and whose
    /// other requests all fail.
    fn transport(&self, trust: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> AltSvcTransport<MockTransport> {
        let mut mock = MockTransport::default();
        let mut hint = RawHttpResponse::new(200, b"over tcp".to_vec());
        hint.headers = vec![("alt-svc".into(), format!("h3=\"h3.test:{}\"; ma=60", self.port).into())];
        mock.insert("GET", &url("https://h3.test/hint"), hint);
        let transport = AltSvcTransport::with_tls(mock, trust)
            .with_resolver(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
        let hint = RawHttpRequest { method: "GET".into(), url: url("https://h3.test/hint"), headers: vec![], body: vec![] };
        assert_eq!(transport.round_trip(&hint, &NetLimits::default()).unwrap().body, b"over tcp");
        transport
    }

    fn end(self) {
        drop(self.steps);
        self.thread.join().unwrap().unwrap();
    }
}

#[test]
fn http3_can_win_during_tcp_handshake_without_replaying_a_post() {
    let (h3, trust) = H3Server::start();
    let port = h3.port;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://{}/", listener.local_addr().unwrap()));
    let (cfg, tcp_trust) = identity();
    let (racing, tcp_started) = mpsc::channel();
    let tcp_started = std::sync::Mutex::new(tcp_started);
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"http/1.1");
        read_head(&mut BufReader::new(&mut tls));
        write!(tls, "HTTP/1.1 200 OK\r\nAlt-Svc: h3=\":{port}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        tls.flush().unwrap();
        drop(tls);
        let mut tcp = accept(&listener);
        // No ServerHello. QUIC completes after TCP connects but before TLS is ready.
        let mut first = [0];
        tcp.read_exact(&mut first).unwrap();
        assert_eq!(first, [22], "TLS ClientHello");
        racing.send(()).unwrap();
        let end = tcp.read_to_end(&mut Vec::new());
        assert!(end.is_ok() || end.unwrap_err().kind() == ErrorKind::ConnectionReset);
    });
    let transport = AltSvcTransport::with_tls(TcpTransport::with_tls(tcp_trust), trust)
        .with_resolver(move |_, port| {
            tcp_started.lock().unwrap().recv_timeout(Duration::from_millis(650)).unwrap();
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
        });
    let mut req = RawHttpRequest { method: "GET".into(), url: target, headers: vec![], body: vec![] };
    transport.round_trip(&req, &NetLimits::default()).unwrap();
    req.method = "POST".into();
    req.body = b"once".to_vec();
    thread::scope(|scope| {
        let client = scope.spawn(|| transport.round_trip_timed(&req, &NetLimits::default()));
        let id = h3.request();
        assert_eq!(id, 0);
        h3.steps.send(Step::Head(id)).unwrap();
        h3.steps.send(Step::Data(id, b"saved".to_vec(), true)).unwrap();
        let (res, timing) = client.join().unwrap().unwrap();
        assert_eq!(timing.protocol, HttpProtocol::Http3);
        assert_eq!(res.body, b"saved");
    });
    drop(transport);
    server.join().unwrap();
    h3.end();
}

#[test]
fn http3_streams_and_cancels_one_exchange_of_a_connection() {
    let (server, trust) = H3Server::start();
    let transport = server.transport(trust);
    let cancel = CancelToken::new();
    let open = |cancel: &CancelToken| {
        let (transport, cancel) = (&transport, cancel.clone());
        thread::scope(|scope| {
            let answer = scope.spawn(move || transport.round_trip_stream(StreamRequest::new("GET", url("https://h3.test/stream")), cancel));
            let id = server.request();
            server.steps.send(Step::Head(id)).unwrap();
            let StreamResponse { head, body } = answer.join().unwrap().unwrap();
            assert_eq!((head.status, head.peer_ip), (200, Some("127.0.0.1".parse().unwrap())));
            (id, body)
        })
    };
    let (first, mut given_up) = open(&cancel);
    let (second, mut kept) = open(&CancelToken::new());
    for (id, body) in [(first, &mut given_up), (second, &mut kept)] {
        server.steps.send(Step::Data(id, b"first".to_vec(), false)).unwrap();
        assert_eq!(next(body), b"first");
    }
    cancel.cancel();
    assert!(matches!(given_up.next_chunk(), Err(NetError::Aborted)));
    let stopped = server.wait(|event| match event {
        H3Event::Stopped(id, code) => {
            assert_eq!(*code, 0x010c, "H3_REQUEST_CANCELLED");
            Some(*id)
        }
        _ => None,
    });
    assert_eq!(stopped, first);
    server.steps.send(Step::Data(second, b"last".to_vec(), true)).unwrap();
    assert_eq!(next(&mut kept), b"last");
    assert!(kept.next_chunk().unwrap().is_none());
    // A body nobody reads to its end says so too.
    let (third, dropped) = open(&CancelToken::new());
    drop(dropped);
    assert_eq!(server.wait(|event| match event { H3Event::Stopped(id, _) => Some(*id), _ => None }), third);
    assert_eq!((first, second, third), (0, 4, 8), "one connection carried them all");
    let cancel = CancelToken::new();
    let raw = RawHttpRequest { method: "GET".into(), url: url("https://h3.test/asset"), headers: vec![], body: vec![] };
    thread::scope(|scope| {
        let waiting = scope.spawn(|| transport.round_trip_cancellable(&raw, &NetLimits::default(), &cancel));
        let id = server.request();
        assert_eq!(id, 12);
        cancel.cancel();
        assert!(matches!(waiting.join().unwrap(), Err(NetError::Aborted)));
        assert_eq!(server.wait(|event| match event { H3Event::Stopped(id, _) => Some(*id), _ => None }), id);
    });
    assert_eq!((transport.last_fallback(), transport.inner.requests().len()), (None, 1));
    server.end();
}

/// Streams that move for twice as long as any deadline allows, and then stand still.
const DRIPS: usize = 20;
fn strict() -> NetLimits {
    NetLimits { connect_timeout: SHORT, header_timeout: SHORT, idle_progress_timeout: SHORT, ..NetLimits::default() }
}

#[test]
fn an_http1_stream_outlives_every_deadline_but_that_of_standing_still() {
    thread::scope(|scope| for pulled in [true, false] {
        scope.spawn(move || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let target = url(&format!("http://{}/", listener.local_addr().unwrap()));
            let server = thread::spawn(move || {
                let mut reader = BufReader::new(accept(&listener));
                read_head(&mut reader);
                reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n").unwrap();
                for _ in 0..DRIPS {
                    thread::sleep(PAUSE);
                    reader.get_mut().write_all(b".").unwrap();
                }
                ended(&mut reader)
            });
            let (started, mut seen) = (Instant::now(), 0);
            let transport = TcpTransport::default();
            if pulled {
                let mut req = StreamRequest::new("GET", target);
                req.limits = strict();
                let mut body = transport.round_trip_stream(req, CancelToken::new()).unwrap().body;
                while seen < DRIPS { seen += next(&mut body).len(); }
                timed_out(body.next_chunk(), "the response stalled");
            } else {
                let req = RawHttpRequest { method: "GET".into(), url: target, headers: vec![], body: vec![] };
                timed_out(transport.round_trip_streaming(&req, &strict(), &mut |bytes| seen += bytes.len()), "the response stalled");
            }
            assert_eq!(seen, DRIPS);
            assert!(started.elapsed() >= PAUSE * DRIPS as u32 + SHORT);
            assert!(server.join().unwrap(), "the stalled connection is closed");
        });
    });
}

#[test]
fn an_http3_stream_outlives_every_deadline_but_that_of_standing_still() {
    let (server, trust) = H3Server::start();
    let transport = server.transport(trust);
    let mut req = StreamRequest::new("GET", url("https://h3.test/stream"));
    req.limits = NetLimits { connect_timeout: WAIT, ..strict() };
    thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let (mut body, mut seen) = (transport.round_trip_stream(req, CancelToken::new()).unwrap().body, 0);
            while seen < DRIPS { seen += next(&mut body).len(); }
            timed_out(body.next_chunk(), "the response stalled");
        });
        let id = server.request();
        server.steps.send(Step::Head(id)).unwrap();
        for _ in 0..DRIPS {
            thread::sleep(PAUSE);
            server.steps.send(Step::Data(id, b".".to_vec(), false)).unwrap();
        }
        assert_eq!(server.wait(|event| match event { H3Event::Stopped(id, _) => Some(*id), _ => None }), id);
        reader.join().unwrap();
    });
    assert_eq!(transport.last_fallback(), None);
    server.end();
}

#[test]
fn a_server_without_a_head_has_the_time_for_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("http://{}/", listener.local_addr().unwrap()));
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept(&listener));
        read_head(&mut reader);
        // Bytes that arrive do not buy a head more time.
        while reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_ok() { thread::sleep(PAUSE); }
    });
    let mut req = StreamRequest::new("GET", target);
    req.limits = NetLimits { header_timeout: SHORT, ..NetLimits::default() };
    timed_out(TcpTransport::default().round_trip_stream(req, CancelToken::new()), "no response head in time");
    server.join().unwrap();
}

#[test]
fn a_connect_races_past_a_dead_address_and_never_to_a_closer_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // The discard prefix (RFC 6666) first.
    let resolve = |_: &str, port| Ok(vec![SocketAddr::from(([0x100, 0, 0, 0, 0, 0, 0, 1], port)), SocketAddr::from(([127, 0, 0, 1], port))]);
    let fetch = |space, connect_timeout| with_lookup(resolve, || with_initiator(space, || {
        let mut req = StreamRequest::new("GET", url(&format!("http://dual.test:{port}/")));
        req.limits.connect_timeout = connect_timeout;
        TcpTransport::default().round_trip_stream(req, CancelToken::new())
    }));
    assert!(matches!(fetch(AddressSpace::Public, 4 * SHORT), Err(NetError::Io(_))), "only the dead address is public");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "the local one was never dialed");
    listener.set_nonblocking(false).unwrap();
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept(&listener));
        read_head(&mut reader);
        reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
    });
    let mut answer = fetch(AddressSpace::Local, WAIT).unwrap();
    assert_eq!(answer.body.collect_bounded(2).unwrap(), b"ok");
    server.join().unwrap();
}

#[test]
fn contexts_share_no_connection_and_one_context_does() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("http://{}/", listener.local_addr().unwrap()));
    // Answers with the number of the connection that asks, for as long as that stays open.
    thread::spawn(move || {
        for n in 0.. {
            let Ok((tcp, _)) = listener.accept() else { return };
            thread::spawn(move || {
                let mut reader = BufReader::new(tcp);
                loop {
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if !matches!(reader.read_line(&mut head), Ok(1..)) { return; }
                    }
                    let number = n.to_string();
                    let _ = write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{number}", number.len());
                }
            });
        }
    });
    let connection = |client: &SharedFetchClient| -> u32 {
        String::from_utf8(client.fetch(FetchRequest::get(target.clone())).unwrap().body).unwrap().parse().unwrap()
    };
    let jar = Arc::new(SharedCookieJar::default());
    let tab = || SharedFetchClient::with_cookies_and_profile(SocketTransport, NetLimits::default(), jar.clone(), ClientProfile::default());
    let (first, second, stranger) = (tab(), tab(), SharedFetchClient::new(SocketTransport, NetLimits::default()));
    assert_eq!([&first, &second, &stranger, &first, &stranger].map(connection), [0, 0, 1, 0, 1]);
    // A client of its own jar keeps its connections through every request, and to itself.
    let mut own = [FetchClient::default(), FetchClient::default()];
    let mut ask = |i: usize| own[i].fetch(FetchRequest::get(target.clone())).unwrap().body;
    assert_eq!([0, 1, 0, 1].map(&mut ask), [b"2", b"3", b"2", b"3"]);
    // So does whatever runs outside of any client, under a context that is named.
    let raw = || {
        let req = RawHttpRequest { method: "GET".into(), url: target.clone(), headers: vec![], body: vec![] };
        SocketTransport.round_trip(&req, &NetLimits::default()).unwrap().body
    };
    let contexts = [Arc::new(NetworkContext::default()), Arc::new(NetworkContext::default())];
    assert_eq!([0, 1, 0].map(|i: usize| contexts[i].enter(raw)), [b"4", b"5", b"4"]);
    assert_eq!([&second, &stranger].map(|client| client.network().enter(raw)), [b"0", b"1"]);
    // The connections of a context end with it.
    drop((first, second));
    assert_eq!(connection(&tab()), 6);
}

/// Takes one WebSocket upgrade, then runs `serve`.
fn ws_server(serve: impl FnOnce(&mut BufReader<TcpStream>) + Send + 'static) -> (Url, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("ws://{}/", listener.local_addr().unwrap()));
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept(&listener));
        let head = read_head(&mut reader);
        let key = head.lines().find_map(|line| line.strip_prefix("Sec-WebSocket-Key: ")).unwrap();
        let accept = ws::accept_key(key);
        write!(reader.get_mut(), "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
        serve(&mut reader);
    });
    (target, server)
}

/// A connection that would only poll once an hour, and a wait for its next event.
fn ws_client(target: Url, limits: WsLimits) -> (WsConnection, impl Fn(&WsConnection) -> WsEvent) {
    let (wake, ready) = mpsc::channel();
    let req = WsHandshakeRequest {
        url: target, origin: None, protocols: vec![], cookie: None, user_agent: "loopback".into(), wire_profile: WireProfile::SafariMacOs,
        random_bytes: |bytes| { bytes.fill(3); Ok(()) },
    };
    let limits = WsLimits { io_poll_interval: Duration::from_secs(3600), ..limits };
    let conn = WsConnection::spawn(SocketWsTransport, req, limits, Some(Arc::new(move || { let _ = wake.send(()); }))).unwrap();
    (conn, move |conn| loop {
        if let Some(event) = conn.try_recv() { return event; }
        ready.recv_timeout(WAIT).expect("a WebSocket event");
    })
}

#[test]
fn a_websocket_message_has_as_many_fragments_as_it_likes_and_no_more_bytes_than_allowed() {
    const FRAGMENTS: usize = 10_000;
    for (allowed, whole) in [(FRAGMENTS, true), (FRAGMENTS - 1, false)] {
        let (target, server) = ws_server(move |reader| {
            let mut frames = vec![0x02, 1, 7];
            for _ in 2..FRAGMENTS { frames.extend([0x00, 1, 7]); }
            frames.extend([0x80, 1, 7]);
            // A client that refuses the message stops reading it.
            let _ = reader.get_mut().write_all(&frames);
            while !ended(reader) {}
        });
        let (conn, next) = ws_client(target, WsLimits { max_message_bytes: allowed, ..WsLimits::default() });
        assert!(matches!(next(&conn), WsEvent::Open { .. }));
        if whole {
            assert_eq!(next(&conn), WsEvent::Message(WsMessage::Binary(vec![7; FRAGMENTS])));
        } else {
            assert!(matches!(next(&conn), WsEvent::Error(_)));
            assert!(matches!(next(&conn), WsEvent::Closed { code: 1009, was_clean: false, .. }));
        }
        drop(conn);
        server.join().unwrap();
    }
    assert!(WsLimits::default().max_message_bytes >= 256 * 1024 * 1024);
}

#[test]
fn a_websocket_wakes_for_either_side_without_polling() {
    let (target, server) = ws_server(|reader| {
        // Each side waits for the other in turn, so each wake is needed.
        for _ in 0..50 {
            reader.get_mut().write_all(&[0x82, 1, 1]).unwrap();
            let mut echo = [0; 7];
            reader.read_exact(&mut echo).unwrap();
            assert_eq!((echo[0], echo[1], echo[6] ^ echo[2]), (0x82, 0x81, 2));
        }
        reader.get_mut().write_all(&[0x82, 1, 3]).unwrap();
        while !ended(reader) {}
    });
    let (conn, next) = ws_client(target, WsLimits::default());
    assert!(matches!(next(&conn), WsEvent::Open { .. }));
    for _ in 0..50 {
        assert_eq!(next(&conn), WsEvent::Message(WsMessage::Binary(vec![1])));
        conn.send(WsMessage::Binary(vec![2])).unwrap();
    }
    assert_eq!(next(&conn), WsEvent::Message(WsMessage::Binary(vec![3])));
    conn.abort();
    server.join().unwrap();
}

#[test]
fn the_preflight_cache_lets_go_of_the_grant_used_longest_ago() {
    const ENTRIES: usize = 4096;
    let address = |n: usize| url(&format!("https://api.test/{n}"));
    let grant = |max_age: &str| {
        let mut res = RawHttpResponse::new(204, vec![]);
        res.headers = [("access-control-allow-origin", "*"), ("access-control-allow-methods", "PUT"), ("access-control-max-age", max_age)]
            .map(|(name, value)| (name.into(), value.into())).to_vec();
        res
    };
    let mut mock = MockTransport::default();
    for n in 0..=ENTRIES + 1 {
        // The last is not to be remembered at all.
        mock.insert("OPTIONS", &address(n), grant(if n > ENTRIES { "0" } else { "600" }));
        mock.insert("PUT", &address(n), grant("600"));
    }
    let client = SharedFetchClient::new(mock, NetLimits::default());
    let put = |n: usize, from: &str| {
        let mut req = FetchRequest::cors(address(n), url(from).origin());
        req.method = "PUT".into();
        req.credentials = CredentialsMode::Omit;
        assert_eq!(client.fetch(req).unwrap().status, 204);
    };
    let page = "https://one.test";
    for n in 0..ENTRIES { put(n, page); }
    put(0, page); // The oldest grant is the one used last now.
    put(ENTRIES, page); // One too many: the second goes.
    for n in [0, 2, ENTRIES, 1] { put(n, page); }
    for _ in 0..2 { put(ENTRIES + 1, page); }
    put(0, "https://two.test");
    let asked: Vec<String> = client.transport.requests().iter().filter(|r| r.method == "OPTIONS").map(|r| r.url.path().to_string()).collect();
    let expected = (0..ENTRIES).chain([ENTRIES, 1, ENTRIES + 1, ENTRIES + 1, 0]).map(|n| format!("/{n}")).collect::<Vec<_>>();
    assert_eq!(asked[..ENTRIES], expected[..ENTRIES]);
    assert_eq!(asked[ENTRIES..], expected[ENTRIES..]);
}

/// An early hints callback that tells the server the hints arrived, and keeps them.
fn hints_to(server: mpsc::Sender<()>) -> (EarlyHints, Arc<std::sync::Mutex<Vec<Headers>>>) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = seen.clone();
    let server = std::sync::Mutex::new(server);
    (Arc::new(move |fields: &Headers| {
        kept.lock().unwrap().push(fields.clone());
        let _ = server.lock().unwrap().send(());
    }), seen)
}

const LINK: &str = "</app.css>; rel=preload; as=style";

#[test]
fn early_hints_reach_the_reader_before_the_final_head_over_http1_and_http2() {
    // HTTP/1.1: the final head is held until the client has taken the 103.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://127.0.0.1:{}/", listener.local_addr().unwrap().port()));
    let (cfg, trust) = identity();
    let (hinted, taken) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept_tls(&listener, cfg, b"http/1.1"));
        read_head(&mut reader);
        let tls = reader.get_mut();
        tls.write_all(format!("HTTP/1.1 103 Early Hints\r\nLink: {LINK}\r\n\r\n").as_bytes()).unwrap();
        tls.flush().unwrap();
        taken.recv_timeout(WAIT).unwrap();
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
        tls.flush().unwrap();
    });
    let (hints, seen) = hints_to(hinted);
    let mut req = StreamRequest::new("GET", target);
    req.on_early_hints = Some(hints);
    let mut res = TcpTransport::with_tls(trust).round_trip_stream(req, CancelToken::new()).unwrap();
    assert_eq!((res.head.status, res.body.collect_bounded(2).unwrap()), (200, b"ok".to_vec()));
    assert_eq!(*seen.lock().unwrap(), [vec![("Link".into(), LINK.into())]]);
    server.join().unwrap();

    // HTTP/2: the session's worker queues the 103 for the waiting reader.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("https://127.0.0.1:{}/", listener.local_addr().unwrap().port()));
    let (cfg, trust) = identity();
    let (hinted, taken) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut tls = accept_tls(&listener, cfg, b"h2");
        tls.read_exact(&mut [0; 24]).unwrap();
        frame_out(&mut tls, SETTINGS, 0, 0, &[]);
        let id = request_h2(&mut tls);
        // `:status: 103` as a literal of the static name, then a literal `link`.
        let mut block = vec![0x08, 3, b'1', b'0', b'3', 0x00, 4, b'l', b'i', b'n', b'k', LINK.len() as u8];
        block.extend_from_slice(LINK.as_bytes());
        frame_out(&mut tls, HEADERS, 4, id, &block);
        taken.recv_timeout(WAIT).unwrap();
        frame_out(&mut tls, HEADERS, 4, id, &STATUS_200);
        frame_out(&mut tls, 0, 1, id, b"h2");
    });
    let (hints, seen) = hints_to(hinted);
    let mut req = StreamRequest::new("GET", target);
    req.on_early_hints = Some(hints);
    let mut res = TcpTransport::with_tls(trust).round_trip_stream(req, CancelToken::new()).unwrap();
    assert_eq!((res.head.status, res.body.collect_bounded(2).unwrap()), (200, b"h2".to_vec()));
    assert_eq!(*seen.lock().unwrap(), [vec![("link".into(), LINK.into())]]);
    server.join().unwrap();
}

#[test]
fn a_preconnect_opens_one_idle_connection_without_a_request_and_the_next_request_takes_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = url(&format!("http://127.0.0.1:{}/page", listener.local_addr().unwrap().port()));
    let origin = target.origin();
    let context = Arc::new(NetworkContext::default());
    let cancel = CancelToken::new();
    // A public page never reaches into the local network, not even to warm it.
    let refused = context.preconnect(&target, H2Profile::Safari, AddressSpace::Public, None, WAIT, &cancel).unwrap_err();
    assert!(matches!(&refused, NetError::Io(e) if LocalNetworkBlocked::in_error(e).is_some()), "{refused:?}");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    listener.set_nonblocking(false).unwrap();
    let (warmed, checked) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut reader = BufReader::new(accept(&listener));
        // Nothing arrives on the warm connection until the real request.
        checked.recv_timeout(WAIT).unwrap();
        let head = read_head(&mut reader);
        reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npage").unwrap();
        head
    });
    let outcome = context.preconnect(&target, H2Profile::Safari, AddressSpace::Local, None, WAIT, &cancel).unwrap();
    assert_eq!(outcome, PreconnectOutcome::WarmedH1);
    assert!(context.has_warm_connection(&origin, H2Profile::Safari, AddressSpace::Local));
    assert!(!context.has_warm_connection(&origin, H2Profile::Safari, AddressSpace::Public));
    assert!(!context.has_warm_connection(&origin, H2Profile::Chromium, AddressSpace::Local));
    let again = context.preconnect(&target, H2Profile::Safari, AddressSpace::Local, None, WAIT, &cancel).unwrap();
    assert_eq!(again, PreconnectOutcome::AlreadyWarm);
    warmed.send(()).unwrap();
    let mut res = context.enter(|| SocketTransport.round_trip_stream(StreamRequest::new("GET", target), CancelToken::new())).unwrap();
    assert!(res.body.head_timing().unwrap().connection_reused);
    assert_eq!(res.body.collect_bounded(4).unwrap(), b"page");
    assert!(server.join().unwrap().starts_with("GET /page HTTP/1.1\r\n"));
}
