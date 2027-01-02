use super::*;
use crate::hpack::Decoder;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

#[test]
fn transport_and_author_field_rules_are_distinct() {
    for name in [
        "Host", "Content-Length", "transfer-ENCODING", "Connection", "UPGRADE",
        "Trailer", "Expect", "Proxy-Connection", "TE",
    ] {
        assert!(reserved_header(name));
        assert!(crate::is_forbidden_request_header(name, ""));
    }
    for name in ["Keep-Alive", "Sec-Example", "pRoXy-custom", "DNT"] {
        assert!(!reserved_header(name));
        assert!(crate::is_forbidden_request_header(name, ""));
    }
    for name in ["X-Host", "Cookie3", "ProxY", "Secé", "abcé", ""] {
        assert!(!crate::is_forbidden_request_header(name, ""));
    }
}

#[test]
fn list_fields_keep_escapes_empty_items_and_http_whitespace_rules() {
    assert!(split_header_values("").is_empty());
    assert_eq!(
        split_header_values(" , \"a\\\",b\" ,\"\u{e9}\\\u{e9},c\",\r\n\u{a0} ,"),
        ["", "\"a\\\",b\"", "\"\u{e9}\\\u{e9},c\"", "\u{a0}", ""],
    );
    assert_eq!(split_header_values("a, \"b,c\\"), ["a", "\"b,c\\"]);
    let fields = vec![
        ("Content-Encoding".into(), "".into()),
        ("content-encoding".into(), " gzip  ".into()),
        ("X-Content-Type-Options".into(), "\"nosniff".into()),
        ("X-Content-Type-Options".into(), "\",nosniff".into()),
    ];
    assert_eq!(content_coding(&fields), ",gzip");
    assert!(!has_nosniff(&fields));
}

fn frame(socket: &mut TcpStream, kind: u8, flags: u8, id: u32, data: &[u8]) {
    let len = (data.len() as u32).to_be_bytes();
    let mut bytes = vec![len[1], len[2], len[3], kind, flags];
    bytes.extend_from_slice(&id.to_be_bytes());
    bytes.extend_from_slice(data);
    socket.write_all(&bytes).unwrap();
}

pub(crate) fn receive(socket: &mut TcpStream) -> (u8, u8, u32, Vec<u8>) {
    let mut head = [0; 9];
    socket.read_exact(&mut head).unwrap();
    let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
    let mut payload = vec![0; len];
    socket.read_exact(&mut payload).unwrap();
    (
        head[3],
        head[4],
        u32::from_be_bytes(head[5..9].try_into().unwrap()),
        payload,
    )
}

fn accept(listener: &TcpListener) -> TcpStream {
    let (socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket.set_nodelay(true).unwrap();
    socket
}

pub(crate) fn accept_h2(listener: &TcpListener) -> TcpStream {
    let mut socket = accept(listener);
    let mut preface = [0; 24];
    socket.read_exact(&mut preface).unwrap();
    assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    let (kind, flags, id, settings) = receive(&mut socket);
    assert_eq!((kind, flags, id), (4, 0, 0));
    assert!(settings.chunks_exact(6).any(|s| s == [0, 2, 0, 0, 0, 0]));
    let (kind, _, id, window) = receive(&mut socket);
    assert_eq!((kind, id), (8, 0));
    assert!(u32::from_be_bytes(window.try_into().unwrap()) > 0);
    socket
}

fn serve_h2(listener: &TcpListener) {
    let mut socket = accept_h2(listener);
    frame(&mut socket, 4, 0, 0, &[0, 3, 0, 0, 0, 2]);
    frame(&mut socket, 4, 1, 0, &[]);
    frame(&mut socket, 6, 0, 0, b"pingtest");
    let mut ids = HashMap::new();
    let mut decoder = Decoder::default();
    let mut settings_ack = false;
    let mut ping_ack = false;
    while ids.len() < 2 || !ping_ack || !settings_ack {
        let (kind, flags, id, bytes) = receive(&mut socket);
        match kind {
            4 => {
                assert_eq!((flags, id, bytes.len()), (1, 0, 0));
                settings_ack = true;
            }
            6 => {
                assert_eq!((flags, id, &bytes[..]), (1, 0, &b"pingtest"[..]));
                ping_ack = true;
            }
            1 => {
                assert_eq!(flags, 5);
                let fields = decoder.decode(&bytes, 8192, 64).unwrap();
                let names: Vec<_> = fields.iter().map(|(k, _)| k.as_slice()).collect();
                assert_eq!(
                    names,
                    [
                        b":method" as &[u8],
                        b":scheme",
                        b":path",
                        b":authority",
                        b"x-test"
                    ]
                );
                assert_eq!(fields[1].1, b"https");
                assert_eq!(fields[3].1, b"example.test");
                ids.insert(String::from_utf8(fields[2].1.clone()).unwrap(), id);
            }
            _ => panic!("unexpected frame {kind}"),
        }
    }
    let large = ids["/large"];
    let small = ids["/small"];
    assert_eq!(large + small, 4);
    // Finish a response while its sibling is still awaiting final headers.
    frame(&mut socket, 1, 5, small, &[0x89]); // 204
    frame(&mut socket, 1, 0, large, b"\x88\x00\x07x-r");
    frame(&mut socket, 9, 4, large, b"eply\x03yes");
    for i in 0..4 {
        frame(&mut socket, 0, 0, large, &vec![i; 16_384]);
    }
    let mut credit = HashMap::new();
    while credit.get(&0) != Some(&65536) || credit.get(&large) != Some(&65536) {
        let (kind, _, id, bytes) = receive(&mut socket);
        assert_eq!(kind, 8);
        *credit.entry(id).or_insert(0) += u32::from_be_bytes(bytes.try_into().unwrap());
    }
    frame(&mut socket, 0, 1, large, b"!");
    let (kind, _, id, _) = receive(&mut socket);
    assert_eq!((kind, id), (1, 5));
    // Stream 5 was outside the server's processed range. A POST can retry.
    frame(&mut socket, 7, 0, 0, &[0, 0, 0, 3, 0, 0, 0, 0]);
    // Wait for the upload and client close so a TCP reset cannot mask GOAWAY.
    let mut tail = Vec::new();
    socket.read_to_end(&mut tail).unwrap();
}

#[test]
fn h2_observer_can_fetch_a_sibling_before_end_stream() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let mut socket = accept_h2(&listener);
        frame(&mut socket, 4, 0, 0, &[]);
        for id in [1, 3, 5] {
            loop {
                let (kind, flags, stream, _) = receive(&mut socket);
                if (kind, flags, stream) == (4, 1, 0) { continue; }
                assert_eq!((kind, flags, stream), (1, 5, id));
                break;
            }
            match id {
                1 => {
                    // :status 200, content-length 6. Only "one" is body data.
                    frame(&mut socket, 1, 4, id, b"\x88\x0f\x0d\x016");
                    frame(&mut socket, 0, 8, id, b"\x02one\0\0");
                }
                3 => {
                    frame(&mut socket, 1, 5, id, &[0x89]);
                    frame(&mut socket, 0, 1, 1, b"two");
                }
                _ => {
                    frame(&mut socket, 1, 4, id, &[0x88]);
                    frame(&mut socket, 0, 0, id, b"yes");
                    frame(&mut socket, 0, 1, id, b"extra");
                    assert_eq!(receive(&mut socket), (3, 0, id, 8u32.to_be_bytes().to_vec()));
                }
            }
        }
    });
    let transport = TcpTransport::default();
    let limits = NetLimits::default();
    let mut metadata = ResponseMetadata::default();
    let mut chunks = Vec::new();
    let caller = thread::current().id();
    let wire = |path: &str| RawHttpRequest {
        url: Url::parse(&format!("https://{addr}/{path}")).unwrap(),
        ..request(path)
    };
    let connect = |_: Option<&mut ConnectTiming>| {
        let stream = BrowserStream::connect_plain("127.0.0.1", addr.port(), Duration::from_secs(5))?;
        Ok(Fresh::Http2(h2::Client::start(stream)?))
    };
    let res = transport.pool.round_trip_timed(
        &wire("first"), &limits, connect, Some(&mut metadata), Some(&mut |bytes: &[u8]| {
            assert_eq!(thread::current().id(), caller);
            if chunks.is_empty() {
                let (sibling, meta) = transport.round_trip_with_metadata(&wire("second"), &limits).unwrap();
                assert_eq!(sibling.status, 204);
                assert!(meta.timing.connection_reused);
                assert_eq!(meta.peer_ip, Some(addr.ip()));
            }
            chunks.push(bytes.to_vec());
        }), None,
    ).unwrap();
    assert_eq!(chunks, [b"one".to_vec(), b"two".to_vec()]);
    assert_eq!(res.body, b"onetwo");
    assert_eq!(metadata.peer_ip, Some(addr.ip()));
    assert_eq!(metadata.timing.protocol, HttpProtocol::Http2);

    let small = NetLimits { max_body_bytes: 5, ..limits };
    let mut seen = Vec::new();
    let result = transport.round_trip_streaming(&wire("limit"), &small, &mut |b| seen.extend_from_slice(b));
    assert!(matches!(result, Err(NetError::ResponseTooLarge)));
    assert_eq!(seen, b"yes");
    peer.join().unwrap();
}

#[test]
fn h1_streams_before_the_end_of_a_chunk_length_or_connection() {
    for (fields, start, end) in [
        ("Content-Length: 6\r\n", "one", "two"),
        ("Transfer-Encoding: chunked\r\n", "5\r\none", "tw\r\n1\r\no\r\n0\r\nX-Trailer: ok\r\n\r\n"),
        ("", "one", "two"),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, progress) = std::sync::mpsc::channel();
        let peer = thread::spawn(move || {
            let mut reader = BufReader::new(accept(&listener));
            let mut sent = String::new();
            while !sent.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
            }
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nConnection: close\r\n{fields}\r\n{start}").unwrap();
            progress.recv_timeout(Duration::from_secs(2)).expect("observer received the prefix");
            reader.get_mut().write_all(end.as_bytes()).unwrap();
        });
        let mut req = request("");
        req.url = Url::parse(&format!("http://{addr}/")).unwrap();
        req.headers.clear();
        let mut observed = Vec::new();
        let (response, meta) = SocketTransport.round_trip_streaming(&req, &NetLimits::default(), &mut |bytes| {
            assert!(!bytes.is_empty());
            observed.extend_from_slice(bytes);
            if observed.len() == 3 {
                assert_eq!(observed, b"one");
                seen.send(()).unwrap();
            }
        }).unwrap();
        assert_eq!(observed, b"onetwo");
        assert_eq!(response.body, observed);
        assert_eq!(meta.peer_ip, Some(addr.ip()));
        peer.join().unwrap();
    }
}

fn request(path: &str) -> RawHttpRequest {
    RawHttpRequest {
        url: Url::parse(&format!("https://example.test/{path}")).unwrap(),
        method: "GET".into(),
        headers: vec![
            ("X-Test".into(), "ok".into()),
            ("Connection".into(), "X-Hop".into()),
            ("X-Hop".into(), "omit".into()),
            ("Keep-Alive".into(), "timeout=5".into()),
        ],
        body: vec![],
    }
}

#[test]
fn pending_stream_urgency_preserves_write_order_and_equal_priorities() {
    let mut pending = VecDeque::new();
    for (method, priority) in [
        ("GET", "i"), ("POST", "u=7"), ("GET", "u=4"), ("GET", "u=8"), ("HEAD", "i, u=0"), ("GET", "u=3"),
    ] {
        let req = RawHttpRequest {
            method: method.into(), headers: vec![("PRIORITY".into(), priority.into())], ..request("")
        };
        queue_request(&mut pending, req, |r| r);
    }
    let order = pending.iter().map(|r| r.headers[0].1.as_str()).collect::<Vec<_>>();
    assert_eq!(order, ["i", "u=7", "i, u=0", "u=8", "u=3", "u=4"]);
}

#[test]
fn http_versions_share_authority_without_user_information() {
    let limits = NetLimits::default();
    let mut req = request("");
    req.headers.clear();
    for (url, authority) in [
        ("https://user@example.test:443/p?q#f", "example.test"),
        ("http://[2001:db8::1]:8080/p?q#f", "[2001:db8::1]:8080"),
    ] {
        req.url = Url::parse(url).unwrap();
        for profile in [H2Profile::Safari, H2Profile::Chromium] {
            let head = request_head(&req, &limits, profile, Some(0)).unwrap();
            assert!(head.starts_with(format!("GET /p?q HTTP/1.1\r\nHost: {authority}\r\n").as_bytes()));
            let fields = h2::request_fields(&req, &limits, usize::MAX, profile).unwrap();
            assert_eq!(fields.iter().find(|(k, _)| k == b":authority").unwrap().1, authority.as_bytes());
        }
    }
}

#[test]
fn failed_negotiation_wakes_the_whole_wave_but_does_not_poison_a_later_dial() {
    let origin = Url::parse("https://peer.test/").unwrap().origin();
    let pool = Arc::<Pool>::default();
    let barrier = std::sync::Barrier::new(4);
    let attempts = AtomicUsize::new(0);
    let connect = |_: Option<&mut ConnectTiming>| {
        attempts.fetch_add(1, Ordering::SeqCst);
        thread::park_timeout(Duration::from_millis(40));
        Err(NetError::Io(makepad_os_net::tls13::TlsError::ProtocolVersion.into()))
    };
    let get = || {
        let Err(NetError::Io(error)) = pool.acquire(origin.clone(), true, Duration::from_secs(1), connect, None, None) else {
            panic!("expected TLS rejection");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "ProtocolVersion");
    };
    let started = Instant::now();
    thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                barrier.wait();
                get();
            });
        }
    });
    eprintln!("Four requests to a rejecting TLS peer in {:?}", started.elapsed());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    get();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[test]
fn a_short_waiter_can_time_out_without_ending_the_origin_negotiation() {
    let origin = Url::parse("https://peer.test/").unwrap().origin();
    let pool = Arc::<Pool>::default();
    let (active, started) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    thread::scope(|s| {
        let leader = s.spawn({
            let (origin, pool) = (origin.clone(), pool.clone());
            move || {
                let route = pool.acquire(origin, true, Duration::from_secs(1), |_| {
                    active.send(()).unwrap();
                    resume.recv_timeout(Duration::from_millis(650)).unwrap();
                    Err(NetError::Aborted)
                }, None, None);
                assert!(matches!(route, Err(NetError::Aborted)));
            }
        });
        started.recv_timeout(Duration::from_millis(650)).unwrap();
        let route = pool.acquire(origin.clone(), true, Duration::from_millis(10), |_| panic!("duplicate connect"), None, None);
        assert!(matches!(route, Err(NetError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        release.send(()).unwrap();
        leader.join().unwrap();
    });
    let route = pool.acquire(origin, true, Duration::from_secs(1), |_| Err(NetError::NoMockRoute), None, None);
    assert!(matches!(route, Err(NetError::NoMockRoute)));
}

#[test]
fn shared_h2_streams_flow_control_goaway_and_http1_fallback() {
    // The test connector supplies the negotiated protocol. Every byte after
    // ALPN, including the fallback exchanges, runs through the production pool.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = thread::spawn(move || {
        serve_h2(&listener);
        let mut reader = BufReader::new(accept(&listener));
        for (path, method, len) in [("/retry", "POST", 5), ("/reuse", "GET", 0)] {
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert_eq!(first, format!("{method} {path} HTTP/1.1\r\n"));
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut head).unwrap(), 0);
            }
            if len > 0 {
                assert!(head.contains("Content-Length: 5\r\n"));
                let mut body = [0; 5];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"hello");
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
        }
    });
    let pool = Arc::<Pool>::default();
    let connections = AtomicUsize::new(0);
    let connect = || {
        let number = connections.fetch_add(1, Ordering::SeqCst);
        assert!(number < 2, "unexpected extra origin connection");
        let socket = BrowserStream::connect_plain("127.0.0.1", port, Duration::from_secs(5))?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        if number == 0 {
            Ok(Fresh::Http2(h2::Client::start(socket)?))
        } else {
            negotiated(socket, H2Profile::Safari)
        }
    };
    thread::scope(|s| {
        let fetch = |path| {
            pool.round_trip(&request(path), &NetLimits::default(), connect)
                .unwrap()
        };
        let large = s.spawn(move || fetch("large"));
        assert_eq!(fetch("small").status, 204);
        let large = large.join().unwrap();
        assert_eq!(large.headers, [("x-reply".into(), "yes".into())]);
        assert_eq!(large.body.len(), 65537);
        assert_eq!(&large.body[49152..], [&[3; 16384][..], b"!"].concat());
    });
    let mut retry = request("retry");
    retry.headers.clear();
    retry.method = "POST".into();
    retry.body = b"hello".to_vec();
    assert_eq!(
        pool.round_trip(&retry, &NetLimits::default(), connect)
            .unwrap()
            .body,
        b"ok"
    );
    let mut reuse = request("reuse");
    reuse.headers.clear();
    assert_eq!(
        pool.round_trip(&reuse, &NetLimits::default(), connect)
            .unwrap()
            .body,
        b"ok"
    );
    peer.join().unwrap();
    assert_eq!(connections.into_inner(), 2);
}

#[test]
fn h1_does_not_replay_a_partially_observed_get_on_a_stale_connection() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let mut reader = BufReader::new(accept(&listener));
        drop(listener);
        for reply in [
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nx",
        ] {
            let mut sent = String::new();
            while !sent.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
            }
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
        }
    });
    let mut req = request("");
    req.url = Url::parse(&format!("http://{addr}/")).unwrap();
    req.headers.clear();
    let transport = TcpTransport::default();
    let mut seen = Vec::new();
    let mut load = || transport.round_trip_streaming(&req, &NetLimits::default(), &mut |bytes| {
        assert!(!bytes.is_empty());
        seen.extend_from_slice(bytes);
    });
    assert!(load().unwrap().0.body.is_empty());
    assert!(matches!(load(), Err(NetError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof));
    assert_eq!(seen, b"x");
    peer.join().unwrap();
}

#[test]
fn a_head_with_an_ambiguous_end_is_a_network_error() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = [
        ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", true),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: identity,\r\nTransfer-Encoding: ,chunked\r\n\r\n0\r\n\r\n", true),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, identity\r\n\r\n0\r\n\r\n", false),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: , \t,\r\n\r\n", false),
        ("HTTP/1.1 200 OK\nContent-Length: 2\n\nok", true),
        ("HTTP/1.1 200 OK\n\r\nContent-Length: 2\r\n\r\nok", false),
        ("HTTP/1.1 200 OK\r\n\nContent-Length: 2\r\n\r\nok", false),
        ("HTTP/1.1 200 OK\r\nContent-Length: 2\n\r\nok", false),
        ("HTTP/1.1 200 OK\nContent-Length: 2\r\n\nok", false),
        // `cors/resources/cors-headers.asis`
        ("HTTP/1.1 200 OK\r\nX-A: b\nContent-Length: 2\r\n\r\nok", true),
    ];
    let peer = thread::spawn(move || {
        for (head, _) in heads {
            let mut reader = BufReader::new(accept(&listener));
            let mut sent = String::new();
            while !sent.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
            }
            reader.get_mut().write_all(head.as_bytes()).unwrap();
        }
    });
    for (head, accepted) in heads {
        let mut request = request("");
        request.url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        request.headers.clear();
        let result = TcpTransport::default().round_trip(&request, &NetLimits::default());
        assert_eq!(result.is_ok(), accepted, "{head:?}");
    }
    peer.join().unwrap();
}

#[test]
fn a_body_shorter_than_its_content_length_keeps_the_head() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = thread::spawn(move || {
        for _ in 0..2 {
            let mut reader = BufReader::new(accept(&listener));
            let mut sent = String::new();
            while !sent.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
            }
            reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort").unwrap();
        }
    });
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    let mut wire = request("");
    wire.url = url.clone();
    wire.headers.clear();
    match TcpTransport::default().round_trip(&wire, &NetLimits::default()) {
        Err(NetError::Truncated(partial)) => assert_eq!((partial.status, &partial.body[..]), (200, &b"short"[..])),
        other => panic!("{other:?}"),
    }
    let client = crate::SharedFetchClient::new(TcpTransport::default(), NetLimits::default());
    match client.fetch(crate::FetchRequest::get(url)) {
        Err(NetError::BrokenBody(head, _)) => assert_eq!(head.status, 200),
        other => panic!("{:?}", other.map(|r| r.status)),
    }
    peer.join().unwrap();
}

#[test]
fn chromium_http1_head_and_a_preflight_with_an_unfinished_body() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let mut reader = BufReader::new(accept(&listener));
        let mut sent = String::new();
        while !sent.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut sent).unwrap(), 0);
        }
        reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort").unwrap();
        // Waiting for the rest of the body would end in a truncated response.
        let _ = finished.recv_timeout(Duration::from_secs(2));
        sent
    });
    let wire = RawHttpRequest {
        url: Url::parse(&format!("http://127.0.0.1:{port}/a")).unwrap(),
        method: "OPTIONS".into(),
        headers: [("Accept", "*/*"), ("Access-Control-Request-Method", "PUT"), ("Priority", "u=1, i")]
            .map(|(k, v)| (k.into(), v.into())).into(),
        body: vec![],
    };
    let transport = TcpTransport::default().with_h2_profile(H2Profile::Chromium);
    assert_eq!(transport.round_trip(&wire, &NetLimits::default()).unwrap().status, 200);
    drop(done);
    assert_eq!(peer.join().unwrap(), format!("OPTIONS /a HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
        Connection: keep-alive\r\nAccept: */*\r\nAccess-Control-Request-Method: PUT\r\n\r\n"));
}

/// Holds the HTTP/2 connections it takes until `stop` says so.
fn h2_peer(listener: TcpListener, count: usize, stop: std::sync::mpsc::Receiver<()>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let held: Vec<_> = (0..count).map(|_| accept_h2(&listener)).collect();
        let _ = stop.recv();
        drop(held);
    })
}

fn public_loopback<R>(f: impl FnOnce() -> R) -> R {
    crate::with_peer_spaces(|ip| ip.is_loopback().then_some(AddressSpace::Public), f)
}

#[test]
fn a_navigation_and_the_subresources_of_its_page_share_one_session() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = std::sync::mpsc::channel();
    let peer = h2_peer(listener, 2, stopped);
    let origin = Url::parse("https://example.test/").unwrap().origin();
    let dials = AtomicUsize::new(0);
    let connect = |_: Option<&mut ConnectTiming>| {
        dials.fetch_add(1, Ordering::SeqCst);
        Ok(Fresh::Http2(h2::Client::start(BrowserStream::connect_plain("127.0.0.1", port, Duration::from_secs(5))?)?))
    };
    let ask = |pool: &Arc<Pool>, space| with_initiator(space, || pool.acquire(origin.clone(), true, Duration::from_secs(5), connect, None, None));
    let pool = Arc::<Pool>::default();
    public_loopback(|| {
        // The browser's navigation asks as the closest space; its page's requests as the public one.
        assert!(matches!(ask(&pool, AddressSpace::Local), Ok(Route::Shared(_))));
        assert!(matches!(ask(&pool, AddressSpace::Public), Ok(Route::Shared(_))));
        assert!(matches!(ask(&pool, AddressSpace::Private), Ok(Route::Shared(_))));
    });
    assert_eq!(dials.load(Ordering::SeqCst), 1, "one session for the origin, whoever asked");
    // A session into the local network answers the local page only.
    let pool = Arc::<Pool>::default();
    assert!(matches!(ask(&pool, AddressSpace::Local), Ok(Route::Shared(_))));
    let public = with_initiator(AddressSpace::Public, || {
        pool.acquire(origin.clone(), true, Duration::from_secs(5), |_| Err(NetError::Aborted), None, None)
    });
    assert!(matches!(public, Err(NetError::Aborted)), "the public page dials for itself");
    assert!(matches!(ask(&pool, AddressSpace::Local), Ok(Route::Shared(_))));
    assert_eq!(dials.load(Ordering::SeqCst), 2);
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_dial_answers_the_waiters_its_admitted_space_covers() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = std::sync::mpsc::channel();
    let peer = h2_peer(listener, 1, stopped);
    let origin = Url::parse("https://example.test/").unwrap().origin();
    let pool = Arc::<Pool>::default();
    let (dialing, started) = std::sync::mpsc::channel();
    // A public page's hover warms the origin over a slow handshake; the click joins it.
    thread::scope(|s| {
        let hover = s.spawn(|| public_loopback(|| with_initiator(AddressSpace::Public, || {
            pool.acquire(origin.clone(), true, Duration::from_secs(5), |_| {
                dialing.send(()).unwrap();
                thread::sleep(Duration::from_millis(80));
                Ok(Fresh::Http2(h2::Client::start(BrowserStream::connect_plain("127.0.0.1", port, Duration::from_secs(5))?)?))
            }, None, None)
        })));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let click = with_initiator(AddressSpace::Local, || {
            pool.acquire(origin.clone(), true, Duration::from_secs(5), |_| panic!("a second handshake"), None, None)
        });
        assert!(matches!(click, Ok(Route::Shared(_))));
        assert!(matches!(hover.join().unwrap(), Ok(Route::Shared(_))));
    });
    // A failed dial of the local page decides nothing for a public one, which waits it out
    // and then dials for itself.
    let pool = Arc::<Pool>::default();
    thread::scope(|s| {
        let local = s.spawn(|| with_initiator(AddressSpace::Local, || {
            pool.acquire(origin.clone(), true, Duration::from_secs(5), |_| {
                dialing.send(()).unwrap();
                thread::sleep(Duration::from_millis(40));
                Err(io::Error::from(io::ErrorKind::ConnectionRefused).into())
            }, None, None)
        }));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let public = with_initiator(AddressSpace::Public, || {
            pool.acquire(origin.clone(), true, Duration::from_secs(5), |_| Err(NetError::Aborted), None, None)
        });
        assert!(matches!(public, Err(NetError::Aborted)));
        assert!(matches!(local.join().unwrap(), Err(NetError::Io(e)) if e.kind() == io::ErrorKind::ConnectionRefused));
    });
    stop.send(()).unwrap();
    peer.join().unwrap();
}

/// A leaf certificate good for `names`, valid from 2025 to 2099.
fn cert_for(names: &[&str]) -> Vec<u8> {
    use makepad_os_net::crypto::{build_p256_x509_cert, der_read, der_tlv, p256_key_from_secret};
    let cert = build_p256_x509_cert(&p256_key_from_secret(&[7; 32]).unwrap(), "fixture", None);
    let (_, body, _) = der_read(&cert).unwrap();
    let (_, mut fields, signed) = der_read(body).unwrap();
    let names: Vec<u8> = names.iter().flat_map(|name| der_tlv(0x82, name.as_bytes())).collect();
    let san = der_tlv(0x30, &[&[6, 3, 0x55, 0x1d, 0x11][..], &der_tlv(4, &der_tlv(0x30, &names))].concat());
    let mut tbs = Vec::new();
    while !fields.is_empty() {
        let (tag, value, rest) = der_read(fields).unwrap();
        if tag == 0xa3 {
            let (_, extensions, _) = der_read(value).unwrap();
            tbs.extend(der_tlv(tag, &der_tlv(0x30, &[extensions, &san].concat())));
        } else {
            tbs.extend_from_slice(&fields[..fields.len() - rest.len()]);
        }
        fields = rest;
    }
    der_tlv(0x30, &[der_tlv(0x30, &tbs), signed.to_vec()].concat())
}

fn domain(url: &Url) -> &str {
    let Some(Host::Domain(host)) = url.host() else { panic!("a named host") };
    host
}

/// Keeps a session to `port` as the one `origin` has, its peer verified by a certificate for `names`.
fn seed(pool: &Arc<Pool>, origin: &Url, port: u16, names: Option<&[&str]>) -> h2::Client {
    let route = pool.acquire(origin.origin(), true, Duration::from_secs(5), |_| {
        let client = h2::Client::start(BrowserStream::connect_plain("127.0.0.1", port, Duration::from_secs(5))?)?;
        Ok(Fresh::Http2(match names { Some(names) => client.verified(domain(origin), cert_for(names)), None => client }))
    }, None, None);
    let Ok(Route::Shared(client)) = route else { panic!("a shared session") };
    client
}

#[test]
fn a_session_ends_with_its_last_client() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = thread::spawn(move || accept_h2(&listener));
    let client = h2::Client::start(BrowserStream::connect_plain("127.0.0.1", port, Duration::from_secs(5)).unwrap()).unwrap();
    let mut peer = peer.join().unwrap();
    drop(client.clone());
    frame(&mut peer, 4, 0, 0, &[]);
    assert_eq!(receive(&mut peer).0, 4);
    frame(&mut peer, 6, 0, 0, b"pingtest");
    assert_eq!(receive(&mut peer).0, 6, "a client is left");
    drop(client);
    // Far sooner than the idle limit: the read has its own of five seconds.
    assert_eq!(peer.read_to_end(&mut Vec::new()).unwrap(), 0);
}

#[test]
fn a_session_answers_for_the_hosts_its_certificate_and_address_cover() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = std::sync::mpsc::channel();
    let peer = h2_peer(listener, 2, stopped);
    let url = |host: &str| Url::parse(&format!("https://{host}/")).unwrap();
    let find = |pool: &Arc<Pool>, url: &Url, ip: [u8; 4]| {
        crate::with_lookup(move |_, port| Ok(vec![(ip, port).into()]), || {
            pool.coalesced(url, domain(url), Duration::from_secs(5), None).map(|client| client.conn_id())
        })
    };
    let (home, there) = (url("example.test"), [127, 0, 0, 1]);
    let pool = Arc::<Pool>::default();
    let client = seed(&pool, &home, port, Some(&["example.test", "*.example.test"]));
    let www = url("www.example.test");
    assert_eq!(find(&pool, &www, there), Some(client.conn_id()));
    assert_eq!(find(&pool, &www, [127, 0, 0, 2]), None, "it resolves to another address");
    assert_eq!(find(&pool, &url("other.test"), there), None, "the certificate does not name it");
    assert_eq!(find(&pool, &url("www.example.test:8443"), there), None, "another port is another service");
    let public = with_initiator(AddressSpace::Public, || find(&pool, &www, there));
    assert_eq!(public, None, "a public page gets no session into the local network");
    assert!(!client.vouches_for("www.example.test", 0), "outside the certificate's validity");

    assert!(!client.refuses(&home, 421), "a 421 for the session's own host is the answer");
    assert!(client.refuses(&www, 421) && !client.refuses(&www, 404));
    pool.misdirected(&www, &client);
    assert_eq!(find(&pool, &www, there), None, "a refused origin shares no more");
    assert_eq!(find(&pool, &url("en.example.test"), there), Some(client.conn_id()), "others still do");

    let pool = Arc::<Pool>::default();
    seed(&pool, &home, port, None);
    assert_eq!(find(&pool, &www, there), None, "a peer that showed no certificate answers for its own host");
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_redirect_target_shares_the_session_until_a_421_sends_it_to_its_own() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = thread::spawn(move || {
        let mut shared = accept_h2(&listener);
        frame(&mut shared, 4, 0, 0, &[]);
        let mut decoder = Decoder::default();
        for (id, answer) in [(1, &[0x89][..]), (3, b"\x08\x03421"), (5, b"\x08\x03421")] {
            let block = loop {
                let (kind, _, stream, block) = receive(&mut shared);
                if (kind, stream) == (1, id) { break block; }
            };
            let fields = decoder.decode(&block, 8192, 64).unwrap();
            let authority = fields.iter().find(|(name, _)| name == b":authority").unwrap();
            assert!(authority.1.starts_with(if id == 5 { b"en.example.test" } else { b"www.example.test" }));
            frame(&mut shared, 1, 5, id, answer);
            if id == 1 { continue; }
            // The request comes again on a connection of its own, which starts a TLS handshake.
            listener.set_nonblocking(true).unwrap();
            let due = Instant::now() + Duration::from_secs(5);
            let mut own = loop {
                if let Ok((socket, _)) = listener.accept() { break socket; }
                assert!(Instant::now() < due, "the request on stream {id} never came again");
                thread::sleep(Duration::from_millis(2));
            };
            own.set_nonblocking(false).unwrap();
            let mut hello = [0; 1];
            own.read_exact(&mut hello).unwrap();
            assert_eq!(hello, [0x16]);
        }
    });
    let transport = TcpTransport::default();
    let url = |host: &str| Url::parse(&format!("https://{host}:{port}/")).unwrap();
    seed(&transport.pool, &url("example.test"), port, Some(&["*.example.test"]));
    let get = |host| transport.round_trip_stream(StreamRequest::new("GET", url(host)), CancelToken::new());
    crate::with_lookup(|_, port| Ok(vec![([127, 0, 0, 1], port).into()]), || {
        assert_eq!(get("www.example.test").unwrap().head.status, 204);
        assert!(matches!(get("www.example.test"), Err(NetError::Io(_))), "the peer hangs up on the handshake");
        let buffered = RawHttpRequest { url: url("en.example.test"), ..request("/") };
        assert!(matches!(transport.round_trip(&buffered, &NetLimits::default()), Err(NetError::Io(_))));
    });
    peer.join().unwrap();
}
