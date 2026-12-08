use super::*;
use crate::hpack::Decoder;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

fn frame(socket: &mut TcpStream, kind: u8, flags: u8, id: u32, data: &[u8]) {
    let len = (data.len() as u32).to_be_bytes();
    let mut bytes = vec![len[1], len[2], len[3], kind, flags];
    bytes.extend_from_slice(&id.to_be_bytes());
    bytes.extend_from_slice(data);
    socket.write_all(&bytes).unwrap();
}

fn receive(socket: &mut TcpStream) -> (u8, u8, u32, Vec<u8>) {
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

fn serve_h2(listener: &TcpListener) {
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
                        b":authority",
                        b":path",
                        b"x-test"
                    ]
                );
                assert_eq!(fields[1].1, b"https");
                assert_eq!(fields[2].1, b"example.test");
                ids.insert(String::from_utf8(fields[3].1.clone()).unwrap(), id);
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
fn shared_h2_streams_flow_control_goaway_and_http1_fallback() {
    // The test connector supplies the negotiated protocol. Every byte after
    // ALPN, including the fallback exchanges, runs through the production pool.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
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
    let pool = Pool::default();
    let connections = AtomicUsize::new(0);
    let connect = || {
        let number = connections.fetch_add(1, Ordering::SeqCst);
        assert!(number < 2, "unexpected extra origin connection");
        let socket = SocketStream::connect_timeout(
            "127.0.0.1",
            &port,
            false,
            false,
            Duration::from_secs(5),
        )?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        if number == 0 {
            Ok(Fresh::Http2(h2::Client::start(socket)?))
        } else {
            negotiated(socket)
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
