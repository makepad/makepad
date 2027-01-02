#![forbid(unsafe_code)]

use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{TlsClientConfig, TlsServerConfig, TlsStream};
use makepad_web_net::{h3, AuthStage, CancelToken, H2Profile, IncomingBody, MockTransport, NetError,
    NetLimits, NetTransport, OutgoingBody, RawHttpRequest, RawHttpResponse, RequestAuthRecord,
    SocketTransport, StreamRequest, TcpTransport, Url};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);

fn serve(reply: impl FnOnce(BufReader<TcpStream>, String) + Send + 'static) -> (StreamRequest, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let peer = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") { assert_ne!(reader.read_line(&mut head).unwrap(), 0); }
        reply(reader, head);
    });
    (StreamRequest::new("GET", url), peer)
}

#[test]
fn head_then_first_chunk_then_trailers_before_close() {
    let (release, gate) = mpsc::channel();
    let (mut req, peer) = serve(move |mut reader, _| {
        let socket = reader.get_mut();
        socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        gate.recv_timeout(WAIT).unwrap();
        socket.write_all(b"5\r\nfirst\r\n").unwrap();
        gate.recv_timeout(WAIT).unwrap();
        socket.write_all(b"0\r\nX-End: yes\r\n\r\n").unwrap();
        gate.recv_timeout(WAIT).unwrap();
    });
    req.window = 3;
    req.limits.max_body_bytes = 1; // Only buffered consumers impose a total byte limit.
    let mut res = SocketTransport.round_trip_stream(req, CancelToken::new()).unwrap();
    assert_eq!(res.head.status, 200);
    assert_eq!(res.head.peer_ip, Some("127.0.0.1".parse().unwrap()));
    release.send(()).unwrap();
    let mut seen = Vec::new();
    while seen.len() < 5 {
        let bytes = res.body.next_chunk().unwrap().unwrap();
        assert!((1..=3).contains(&bytes.len()));
        seen.extend_from_slice(&bytes);
    }
    assert_eq!(seen, b"first");
    assert!(res.body.trailers().is_none());
    release.send(()).unwrap();
    assert!(res.body.next_chunk().unwrap().is_none());
    assert_eq!(res.body.trailers().unwrap(), &[("X-End".into(), "yes".into())]);
    assert!(res.body.next_chunk().unwrap().is_none());
    release.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn byte_credit_stalls_and_resumes_a_large_write() {
    let (mut writer, mut body) = IncomingBody::pipe(5, CancelToken::new()).unwrap();
    assert_eq!(writer.try_write(b"ab").unwrap(), 2);
    assert_eq!(writer.try_write(b"cdef").unwrap(), 3);
    assert_eq!(writer.try_write(b"x").unwrap(), 0);
    assert_eq!(&*body.next_chunk().unwrap().unwrap(), b"ab");
    assert_eq!(writer.try_write(b"fgh").unwrap(), 2);
    let (done, outcome) = mpsc::channel();
    let producer = thread::spawn(move || {
        writer.write(&[7; 100]).unwrap();
        writer.finish(vec![]).unwrap();
        done.send(()).unwrap();
    });
    assert!(matches!(outcome.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let mut bytes = vec![];
    while let Some(chunk) = body.next_chunk().unwrap() {
        assert!(chunk.len() <= 5);
        bytes.extend_from_slice(&chunk);
    }
    outcome.recv_timeout(WAIT).unwrap();
    producer.join().unwrap();
    assert_eq!(&bytes[..5], b"cdefg");
    assert_eq!(&bytes[5..], &[7; 100]);
}

#[test]
fn abort_wakes_a_stalled_socket_and_drop_releases_peer() {
    for abort in [false, true] {
        let (req, peer) = serve(|mut reader, _| {
            reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na").unwrap();
            assert_eq!(reader.read(&mut [0]).unwrap(), 0, "client must close before server EOF");
        });
        let cancel = CancelToken::new();
        let mut body = TcpTransport::default().round_trip_stream(req, cancel.clone()).unwrap().body;
        assert_eq!(&*body.next_chunk().unwrap().unwrap(), b"a");
        if abort {
            let (started, ready) = mpsc::channel();
            let read = thread::spawn(move || {
                started.send(()).unwrap();
                body.next_chunk()
            });
            ready.recv_timeout(WAIT).unwrap();
            cancel.cancel();
            assert!(matches!(read.join().unwrap(), Err(NetError::Aborted)));
        } else {
            drop(body);
            assert!(cancel.is_cancelled());
        }
        peer.join().unwrap();
    }
}

#[test]
fn cancel_during_header_wait_or_blocked_upload_wakes_both_ends() {
    for uploading in [false, true] {
        let (sent, received) = mpsc::channel();
        let (mut req, peer) = serve(move |mut reader, _| {
            sent.send(()).unwrap();
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        });
        let (mut writer, source) = IncomingBody::pipe(1, CancelToken::new()).unwrap();
        if uploading {
            req.method = "POST".into();
            req.body = OutgoingBody::Stream(source);
        }
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let client = thread::spawn(move || SocketTransport.round_trip_stream(req, token));
        received.recv_timeout(WAIT).unwrap();
        cancel.cancel();
        assert!(matches!(client.join().unwrap(), Err(NetError::Aborted)));
        if uploading { assert!(matches!(writer.write(b"x"), Err(NetError::Aborted))); }
        peer.join().unwrap();
    }
}

#[test]
fn upload_is_chunked_and_independently_cancellable() {
    for abort in [true, false] {
        let (sent, received) = mpsc::channel();
        let (mut req, peer) = serve(move |mut reader, head| {
            assert!(head.contains("Transfer-Encoding: chunked\r\n"));
            let mut first = [0; 8];
            reader.read_exact(&mut first).unwrap();
            assert_eq!(&first, b"3\r\nabc\r\n");
            sent.send(()).unwrap();
            if abort {
                assert_eq!(reader.read(&mut [0]).unwrap(), 0);
            } else {
                let mut end = [0; 5];
                reader.read_exact(&mut end).unwrap();
                assert_eq!(&end, b"0\r\n\r\n");
                reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            }
        });
        let upload = CancelToken::new();
        let download = CancelToken::new();
        let (mut writer, source) = IncomingBody::pipe(3, upload.clone()).unwrap();
        writer.write(b"abc").unwrap();
        req.method = "POST".into();
        req.body = OutgoingBody::Stream(source);
        let token = download.clone();
        let client = thread::spawn(move || SocketTransport.round_trip_stream(req, token));
        received.recv_timeout(WAIT).unwrap();
        if abort {
            upload.cancel();
            assert!(matches!(client.join().unwrap(), Err(NetError::Aborted)));
        } else {
            writer.finish(vec![]).unwrap();
            let mut res = client.join().unwrap().unwrap();
            upload.cancel();
            assert_eq!(res.body.collect_bounded(2).unwrap(), b"ok");
        }
        assert!(!download.is_cancelled());
        peer.join().unwrap();
    }
}

#[test]
fn buffered_transport_obeys_the_declared_message_boundary() {
    let url = Url::parse("https://example.test/a").unwrap();
    let mut transport = MockTransport::default();
    let mut reply = RawHttpResponse::new(200, b"bodytrailing".to_vec());
    reply.headers.push(("Content-Length".into(), "4".into()));
    transport.insert("GET", &url, reply);
    let mut request = StreamRequest::new("GET", url);
    request.window = 4;
    let mut body = transport.round_trip_stream(request, CancelToken::new()).unwrap().body;
    assert_eq!(body.buffered_len(), Some(4));
    assert_eq!(body.collect_bounded(4).unwrap(), b"body");
}

#[test]
fn incomplete_or_failed_body_never_ends_cleanly() {
    for reply in [
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabc",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabc",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-End: bad\r\n",
    ] {
        let (req, peer) = serve(move |mut reader, _| reader.get_mut().write_all(reply.as_bytes()).unwrap());
        let mut body = SocketTransport.round_trip_stream(req, CancelToken::new()).unwrap().body;
        let mut bytes = Vec::new();
        loop {
            match body.next_chunk() {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
                Err(NetError::PrematureEof) => break,
                other => panic!("unexpected end {other:?}"),
            }
        }
        assert_eq!(bytes, b"abc");
        assert!(body.trailers().is_none());
        peer.join().unwrap();
    }
    let (mut writer, mut body) = IncomingBody::pipe(8, CancelToken::new()).unwrap();
    writer.write(b"decoded").unwrap();
    writer.fail(NetError::InvalidEncoding);
    assert_eq!(&*body.next_chunk().unwrap().unwrap(), b"decoded");
    assert!(matches!(body.next_chunk(), Err(NetError::InvalidEncoding)));
    assert!(body.trailers().is_none());
    let (writer, mut body) = IncomingBody::pipe(1, CancelToken::new()).unwrap();
    drop(writer);
    assert!(matches!(body.next_chunk(), Err(NetError::PrematureEof)));
}

#[test]
fn tee_backpressures_and_detaches_a_slow_branch() {
    let cancel = CancelToken::new();
    let (mut writer, source) = IncomingBody::pipe(1, cancel.clone()).unwrap();
    let (mut fast, mut slow) = source.tee();
    writer.write(b"a").unwrap();
    assert_eq!(&*fast.next_chunk().unwrap().unwrap(), b"a");
    writer.write(b"b").unwrap();
    assert_eq!(writer.try_write(b"c").unwrap(), 0);
    assert_eq!(&*slow.next_chunk().unwrap().unwrap(), b"a");
    assert_eq!(&*fast.next_chunk().unwrap().unwrap(), b"b");
    writer.write(b"c").unwrap();
    writer.finish(vec![]).unwrap();
    drop(slow);
    assert!(!cancel.is_cancelled());
    assert_eq!(fast.collect_bounded(1).unwrap(), b"c");
    assert!(!cancel.is_cancelled());
}

#[test]
fn tee_shares_failure_and_cancels_only_after_both_branches_leave() {
    let (writer, source) = IncomingBody::pipe(1, CancelToken::new()).unwrap();
    let (mut a, mut b) = source.tee();
    writer.fail(NetError::InvalidEncoding);
    assert!(matches!(a.next_chunk(), Err(NetError::InvalidEncoding)));
    assert!(matches!(b.next_chunk(), Err(NetError::InvalidEncoding)));

    let cancel = CancelToken::new();
    let (mut writer, source) = IncomingBody::pipe(1, cancel.clone()).unwrap();
    let (a, b) = source.tee();
    a.cancel_token().cancel();
    assert!(!cancel.is_cancelled());
    b.cancel_token().cancel();
    assert!(cancel.is_cancelled());
    assert!(matches!(writer.write(b"x"), Err(NetError::Aborted)));
}

#[test]
fn dropped_reader_wakes_full_writer_and_redirects_require_replay() {
    let (mut writer, body) = IncomingBody::pipe(1, CancelToken::new()).unwrap();
    writer.write(b"a").unwrap();
    let producer = thread::spawn(move || writer.write(b"b"));
    let upload = OutgoingBody::Stream(body);
    let policy = upload.replayability();
    drop(upload);
    for status in [307, 308] {
        assert!(policy.for_redirect("POST", status).is_err());
        let replay = OutgoingBody::Bytes(b"abc".as_slice().into());
        let (method, body) = replay.replayability().for_redirect("POST", status).unwrap();
        assert_eq!(method, "POST");
        assert!(matches!(body, OutgoingBody::Bytes(bytes) if &*bytes == b"abc"));
    }
    let (method, body) = policy.for_redirect("POST", 303).unwrap();
    assert_eq!(method, "GET");
    assert!(matches!(body, OutgoingBody::Bytes(bytes) if bytes.is_empty()));
    assert!(matches!(producer.join().unwrap(), Err(NetError::Aborted)));
}

#[test]
fn legacy_transport_and_explicit_collection_limit() {
    let url = Url::parse("https://example.test/").unwrap();
    let mut mock = MockTransport::default();
    mock.insert("GET", &url, RawHttpResponse::new(200, b"abcd"));
    let transport: &dyn NetTransport = &mock;
    let mut req = StreamRequest::new("GET", url);
    req.window = 2;
    let mut res = transport.round_trip_stream(req, CancelToken::new()).unwrap();
    assert_eq!(res.head.status, 200);
    assert_eq!(&*res.body.next_chunk().unwrap().unwrap(), b"ab");
    assert!(matches!(res.body.collect_bounded(1), Err(NetError::ResponseTooLarge)));
}

/// A pinned peer sends a literal HPACK field across HEADERS and CONTINUATION frames.
fn h2_response(size: usize, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("https://{}/", listener.local_addr().unwrap())).unwrap();
    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let pin = sha256(&cert);
    let expected = limits.max_head_bytes as u32;
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(WAIT)).unwrap();
        let cfg = TlsServerConfig { cert_der: cert, key_x963: key };
        let mut tls = TlsStream::accept_alpn(tcp, cfg, &[5; 96], &[b"h2"]).unwrap();
        tls.read_exact(&mut [0; 24]).unwrap();
        let mut settings = None;
        loop {
            let mut head = [0; 9];
            tls.read_exact(&mut head).unwrap();
            let mut data = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
            tls.read_exact(&mut data).unwrap();
            if head[3] == 4 {
                settings = data.chunks_exact(6).find(|s| s[..2] == [0, 6])
                    .map(|s| u32::from_be_bytes(s[2..].try_into().unwrap()));
            }
            if head[3] == 1 { break; }
        }
        assert_eq!(settings, Some(expected));
        tls.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).unwrap();
        let mut block = vec![0x88, 0, 1, b'x', 127];
        let mut len = size - 127;
        while len >= 128 {
            block.push(128 | (len & 127) as u8);
            len >>= 7;
        }
        block.push(len as u8);
        block.resize(block.len() + size, b'a');
        let mut frames = block.chunks(16_384).peekable();
        let mut first = true;
        while let Some(bytes) = frames.next() {
            let [hi, lo] = (bytes.len() as u16).to_be_bytes();
            let flags = u8::from(first) | if frames.peek().is_none() { 4 } else { 0 };
            tls.write_all(&[0, hi, lo, if first { 1 } else { 9 }, flags, 0, 0, 0, 1]).unwrap();
            tls.write_all(bytes).unwrap();
            first = false;
        }
        tls.flush().unwrap();
        tls.read_exact(&mut [0; 9]).unwrap(); // SETTINGS ack
    });
    let transport = TcpTransport::with_tls(move |_| TlsClientConfig::pinned(None, pin))
        .with_h2_profile(H2Profile::Chromium);
    let req = RawHttpRequest { method: "GET".into(), url, headers: vec![], body: vec![] };
    let result = transport.round_trip(&req, limits);
    peer.join().unwrap();
    result
}

#[test]
fn shared_default_and_configured_header_budgets() {
    let default = NetLimits::default().max_head_bytes;
    assert_eq!(default, 256 * 1024);
    for settings in [h3::H3SettingsConfig::browser(), h3::H3SettingsConfig::chromium()] {
        assert_eq!(settings.max_field_section_size, Some(default as u64));
    }
    for (size, limit, accepted) in [
        (200 * 1024, default, true),
        (default + 1, default, false),
        (200 * 1024, 128 * 1024, false),
        (default + 1, 320 * 1024, true),
    ] {
        let limits = NetLimits { max_head_bytes: limit, ..NetLimits::default() };
        let (mut req, peer) = serve(move |mut reader, _| {
            let head = format!("HTTP/1.1 200 OK\r\nx: {}\r\nContent-Length: 0\r\n\r\n", "a".repeat(size));
            let sent = reader.get_mut().write_all(head.as_bytes());
            if accepted { sent.unwrap(); }
        });
        req.limits = limits.clone();
        let h1 = SocketTransport.round_trip_stream(req, CancelToken::new()).map(|r| r.head.headers);
        peer.join().unwrap();
        let h2 = h2_response(size, &limits).map(|r| r.headers);
        let fields = vec![(":status".into(), "200".into()), ("x".into(), "a".repeat(size).into())];
        let block = h3::qpack::encode(&fields).unwrap();
        let h3 = h3::qpack::decode(&block, &limits);
        for (protocol, result) in [("h1", h1), ("h2", h2), ("h3", h3)] {
            if accepted {
                let headers = result.unwrap();
                assert!(headers.iter().any(|(k, v)| k == "x" && v.len() == size), "{protocol}");
            } else {
                assert!(matches!(result, Err(NetError::HeadersTooLarge)), "{protocol} accepted {size} under {limit}");
            }
        }
    }
}

#[test]
fn policy_checks_repeat_on_redirect_and_cache_requires_clean_completion() {
    let first = Url::parse("https://a.test/").unwrap();
    let next = Url::parse("https://b.test/").unwrap();
    let ip = "192.0.2.1".parse().unwrap();
    let mut record = RequestAuthRecord::new(first);
    assert!(record.endpoint(ip, true).is_err());
    record.dispatch(true).unwrap();
    assert!(record.connection(true, true).is_err());
    record.endpoint(ip, true).unwrap();
    assert!(record.redirect(next.clone(), true).is_err());
    record.connection(false, true).unwrap();
    record.redirect(next.clone(), true).unwrap();
    assert_eq!(record.stage(), AuthStage::PreDispatch);
    assert!(record.expose_response(true).is_err());
    record.dispatch(true).unwrap();
    record.endpoint(ip, true).unwrap();
    record.connection(true, true).unwrap();
    assert_eq!(record.hops().len(), 2);
    assert_eq!(record.hops()[0].reused, Some(false));
    assert_eq!(record.hops()[1].reused, Some(true));
    assert_eq!(record.hops()[1].url.to_string(), next.to_string());
    let (writer, mut body) = IncomingBody::pipe(1, CancelToken::new()).unwrap();
    assert!(record.cache(true).is_err());
    record.expose_response(true).unwrap();
    assert!(record.integrity(&body, true).is_err());
    writer.finish(vec![]).unwrap();
    assert!(body.next_chunk().unwrap().is_none());
    assert!(record.cache(true).is_err());
    record.integrity(&body, true).unwrap();
    record.cache(true).unwrap();
    assert_eq!(record.stage(), AuthStage::Publishable);
    let mut denied = RequestAuthRecord::new(next);
    denied.dispatch(true).unwrap();
    assert!(denied.endpoint(ip, false).is_err());
    assert!(denied.endpoint(ip, true).is_err());
    assert_eq!(denied.stage(), AuthStage::Denied);
}
