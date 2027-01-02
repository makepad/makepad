#![forbid(unsafe_code)]
#[path = "quic_h3/vectors.rs"]
mod vectors;
use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_web_net::{
    h3::{self, webtransport, H3Connection, H3Event},
    quic::{
        self,
        crypto::{initial_keys, initial_secrets, PacketKeys, Suite},
        wire, QuicEndpoint, QuicPair, TlsClientConfig, TlsServerConfig, TransportParams,
    },
    Headers, NetLimits, Url,
};
use std::io;
use std::net::UdpSocket;
use std::time::{Duration, Instant};
fn hex(s: &str) -> Vec<u8> {
    let chars: Vec<_> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    chars.chunks_exact(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
}
#[test]
fn rfc9001_appendix_a_initial_keys_and_header_protection_vectors() -> io::Result<()> {
    let dcid = hex("8394c8f03e515708");
    let (cs, ss) = initial_secrets(&dcid);
    assert_eq!(cs.as_slice(), hex("c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea"));
    assert_eq!(ss.as_slice(), hex("3c199828fd139efd216c155ad844cc81fb82fa8d7446fa7d78be803acdda951b"));
    let (ck, sk) = initial_keys(&dcid);
    let mut cp = hex(vectors::CLIENT_CRYPTO);
    cp.resize(1162, 0);
    for (keys, plain, pn, header, sample, mask, expected) in [
        (
            ck,
            cp,
            2,
            "c300000001088394c8f03e5157080000449e00000002",
            "d1b1c98dd7689fb8ec11d242b123dc9b",
            "437b9aec36",
            hex(vectors::CLIENT_PACKET),
        ),
        (
            sk,
            hex(vectors::SERVER_PAYLOAD),
            1,
            "c1000000010008f067a5502a4262b50040750001",
            "2cd0991cd25b0aac406a5816b6394100",
            "2ec0d8356a",
            hex(vectors::SERVER_PACKET),
        ),
        (
            PacketKeys::from_secret(
                hex("9ac312a7f877468ebe69422748ad00a15443f18203a07d6060f688f30f21632b").try_into().unwrap(),
                Suite::ChaCha20,
            ),
            vec![1],
            654360564,
            "4200bff4",
            "5e5cd55c41f69080575d7999c25a5bfb",
            "aefefe7d03",
            hex("4cfe4189655e5cd55c41f69080575d7999c25a5bfb"),
        ),
    ] {
        assert_eq!(keys.mask(&hex(sample).try_into().unwrap()).as_slice(), hex(mask));
        let packet = keys.seal(hex(header), pn, &plain)?;
        assert_eq!(packet, expected, "protected packet");
        let h = wire::Header::parse(&packet, 0)?;
        let (actual, _, data) = keys.open(&packet, h.pn_offset, pn)?;
        assert_eq!((actual, data), (pn, plain));
        let mut bad = packet.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(keys.open(&bad, h.pn_offset, pn).is_err());
    }
    let retry = hex("ff000000010008f067a5502a4262b5746f6b656e04a265ba2eff4d829058fb3f0f2496ba");
    let split = retry.len() - 16;
    assert_eq!(quic::crypto::retry_tag(&dcid, &retry[..split])?, retry[split..]);
    Ok(())
}
fn identity() -> (TlsClientConfig, TlsServerConfig) {
    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    (
        TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert)),
        TlsServerConfig { cert_der: cert, key_x963: key },
    )
}
fn handshake(pair: &mut QuicPair) -> io::Result<()> {
    for _ in 0..8000 {
        pair.step(5)?;
        if pair.client.connected() && pair.server.as_ref().is_some_and(|s| s.connected()) {
            return Ok(());
        }
    }
    Err(io::Error::other("handshake did not complete"))
}

#[test]
fn quic_handshake_streams_flow_control_and_packet_loss_recovery() -> io::Result<()> {
    let (client, server) = identity();
    let params = TransportParams { max_data: 4096, bidi_remote: 2048, uni_data: 2048, ..Default::default() };
    let mut pair = QuicPair::new(client, server, params)?;
    pair.impair(15, 35, 12, 29);
    handshake(&mut pair)?;
    let a = pair.client.open_stream(false)?;
    let b = pair.client.open_stream(true)?;
    assert_eq!((a, b), (0, 2));
    let payload: Vec<u8> = (0..256 * 1024u32).map(|i| (i.wrapping_mul(171) >> 5) as u8).collect();
    let mid = payload.len() / 2;
    pair.client.send_stream(a, &payload[..mid], true)?;
    pair.client.send_stream(b, &payload[mid..], true)?;
    let mut got = [Vec::new(), Vec::new()];
    let mut ended = [false; 2];
    for _ in 0..60000 {
        pair.step(5)?;
        let s = pair.server.as_mut().unwrap();
        while let Some(e) = s.next_event() {
            if let quic::Event::Stream { id, data, fin } = e {
                let i = usize::from(id == b);
                assert!(!ended[i]);
                got[i].extend(data);
                ended[i] = fin;
            }
        }
        if ended == [true, true] {
            break;
        }
    }
    assert_eq!(ended, [true, true], "transfer must reach both final sizes");
    assert_eq!(got[0], payload[..mid]);
    assert_eq!(got[1], payload[mid..]);
    assert!(pair.dropped > 0 && pair.duplicated > 0 && pair.client.recovery().lost > 0);
    pair.client.update_keys()?;
    pair.client.send_datagram(b"updated keys")?;
    pair.impair(0, 0, 0, 1);
    let s = pair.server.as_mut().unwrap();
    s.send_stream(a, b"reply", true)?;
    let mut reply = false;
    let mut rotated = false;
    for _ in 0..2000 {
        pair.step(5)?;
        while let Some(e) = pair.client.next_event() {
            if let quic::Event::Stream { id, data, fin } = e {
                reply |= id == a && fin && data == b"reply";
            }
        }
        while let Some(e) = pair.server.as_mut().unwrap().next_event() {
            rotated |= e == quic::Event::Datagram(b"updated keys".to_vec());
        }
        if reply && rotated {
            break;
        }
    }
    assert!(reply && rotated);
    Ok(())
}
fn fields(method: &str, path: &str) -> Headers {
    [(":method", method), (":scheme", "https"), (":authority", "localhost"), (":path", path)]
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}
#[test]
fn h3_qpack_static_table_and_end_to_end_udp_loopback_request_response() -> io::Result<()> {
    for &(k, v) in &h3::qpack::STATIC_TABLE {
        let f = vec![(k.into(), v.into())];
        assert_eq!(h3::qpack::decode(&h3::qpack::encode(&f).unwrap(), &NetLimits::default()).unwrap(), f);
    }
    let literal = hex("0000510b2f696e6465782e68746d6c");
    assert_eq!(
        h3::qpack::decode(&literal, &NetLimits::default()).unwrap(),
        vec![(":path".into(), "/index.html".into())]
    );
    assert!(h3::qpack::decode(&[0, 0, 0x80], &NetLimits::default()).is_err());
    let (cc, sc) = identity();
    let timeout = Duration::from_secs(5);
    let mut server = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0")?, sc, Default::default(), timeout)?;
    let mut client = QuicEndpoint::client(
        UdpSocket::bind("127.0.0.1:0")?,
        server.local_addr()?,
        cc,
        Default::default(),
        timeout,
    )?;
    let (mut ch, mut sh) = (H3Connection::default(), H3Connection::default());
    let mut sent = false;
    let mut requests = Vec::new();
    let mut post = Vec::new();
    let mut statuses = Vec::new();
    let mut bodies = [Vec::new(), Vec::new()];
    let mut fins = 0;
    let start = Instant::now();
    while start.elapsed() < timeout && fins != 2 {
        client.poll()?;
        server.poll()?;
        if let Some(c) = client.connection().filter(|c| c.connected()) {
            ch.start(c)?;
            ch.poll(c)?;
            if !sent {
                assert_eq!(ch.request(c, &fields("GET", "/"), true)?, 0);
                let post = makepad_web_net::RawHttpRequest {
                    method: "POST".into(),
                    url: Url::parse("https://localhost/upload").unwrap(),
                    headers: vec![],
                    body: b"upload".to_vec(),
                };
                assert_eq!(ch.send_request(c, &post)?, 4);
                sent = true;
            }
            while let Some(e) = ch.next_event() {
                match e {
                    H3Event::Headers { id, fields } => {
                        assert!(fields.contains(&(":status".into(), "200".into())));
                        statuses.push(id);
                    }
                    H3Event::Data { id, bytes } => bodies[(id / 4) as usize].extend(bytes),
                    H3Event::Finished(_) => fins += 1,
                    _ => {}
                }
            }
        }
        if let Some(s) = server.connection().filter(|s| s.connected()) {
            sh.start(s)?;
            sh.poll(s)?;
            while let Some(e) = sh.next_event() {
                match e {
                    H3Event::Headers { id, fields } => {
                        assert!(fields
                            .contains(&(":method".into(), if id == 0 { "GET".into() } else { "POST".into() })));
                        requests.push(id);
                    }
                    H3Event::Data { id: 4, bytes } => post.extend(bytes),
                    H3Event::Finished(id) => {
                        sh.respond(s, id, 200, &vec![("content-length".into(), "13".into())], false)?;
                        sh.data(s, id, b"hello ", false)?;
                        sh.data(s, id, b"browser", true)?;
                    }
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fins, 2);
    requests.sort();
    statuses.sort();
    assert_eq!(requests, [0, 4]);
    assert_eq!(statuses, [0, 4]);
    assert_eq!(post, b"upload");
    for b in bodies {
        assert_eq!(b, b"hello browser");
    }
    Ok(())
}
#[test]
fn webtransport_extended_connect_bidi_uni_and_datagrams_over_quic() -> io::Result<()> {
    let (cc, sc) = identity();
    let mut pair = QuicPair::new(cc, sc, Default::default())?;
    handshake(&mut pair)?;
    let (mut ch, mut sh) = (H3Connection::default(), H3Connection::default());
    ch.start(&mut pair.client)?;
    sh.start(pair.server.as_mut().unwrap())?;
    for _ in 0..2000 {
        pair.step(2)?;
        ch.poll(&mut pair.client)?;
        sh.poll(pair.server.as_mut().unwrap())?;
        if ch.peer_settings.is_some() && sh.peer_settings.is_some() {
            break;
        }
    }
    // Use request stream 4, so a datagram handler that forgets division by four fails.
    ch.request(&mut pair.client, &fields("GET", "/"), true)?;
    let id = ch.request(
        &mut pair.client,
        &webtransport::connect_headers("localhost", "/wt", "https://localhost"),
        false,
    )?;
    assert_eq!(id, 4);
    let mut ready = false;
    let mut early_seen = false;
    for _ in 0..2000 {
        pair.step(2)?;
        ch.poll(&mut pair.client)?;
        sh.poll(pair.server.as_mut().unwrap())?;
        while let Some(e) = sh.next_event() {
            if let H3Event::Headers { id: s, fields } = e {
                if s == id {
                    assert!(fields.contains(&(":protocol".into(), "webtransport".into())));
                    // Deliver the newly accepted session's first stream before its
                    // CONNECT response. Cross-stream arrival order is unconstrained.
                    let server = pair.server.as_mut().unwrap();
                    let early = server.open_stream(true)?;
                    let mut prefix = Vec::new();
                    wire::put(&mut prefix, webtransport::UNI)?;
                    wire::put(&mut prefix, id)?;
                    prefix.extend(b"early");
                    server.send_stream(early, &prefix, true)?;
                    for _ in 0..100 {
                        pair.step(5)?;
                        ch.poll(&mut pair.client)?;
                    }
                    while let Some(e) = ch.next_event() {
                        assert!(!matches!(e, H3Event::WebTransportStream { .. } | H3Event::SessionReady(_)));
                    }
                    sh.respond(pair.server.as_mut().unwrap(), id, 200, &vec![], false)?;
                }
            }
        }
        while let Some(e) = ch.next_event() {
            ready |= matches!(e,H3Event::SessionReady(s) if s.id()==id);
            if let H3Event::WebTransportStream { session, bytes, fin, .. } = e {
                assert!(ready && fin);
                assert_eq!((session, bytes.as_slice()), (id, b"early".as_slice()));
                early_seen = true;
            }
        }
        if ready {
            break;
        }
    }
    assert!(ready && early_seen);
    let bidi = ch.open_session_stream(&mut pair.client, id, false)?;
    pair.client.send_stream(bidi, b"bidi", true)?;
    let server = pair.server.as_mut().unwrap();
    let uni = sh.open_session_stream(server, id, true)?;
    server.send_stream(uni, b"uni", true)?;
    ch.session_datagram(&mut pair.client, id, b"out")?;
    let (mut reverse, mut push, mut datagram) = (false, false, false);
    for _ in 0..2000 {
        pair.step(2)?;
        ch.poll(&mut pair.client)?;
        let s = pair.server.as_mut().unwrap();
        sh.poll(s)?;
        while let Some(e) = sh.next_event() {
            match e {
                H3Event::Datagram { session, bytes } => {
                    assert_eq!((session, bytes.as_slice()), (id, b"out".as_slice()));
                    sh.session_datagram(s, id, b"back")?;
                }
                H3Event::WebTransportStream { session, id: stream, bytes, fin: true } => {
                    assert_eq!((session, stream, bytes.as_slice()), (id, bidi, b"bidi".as_slice()));
                    s.send_stream(bidi, b"echo", true)?;
                }
                _ => {}
            }
        }
        while let Some(e) = ch.next_event() {
            match e {
                H3Event::WebTransportStream { session, id: stream, bytes, fin: true } => {
                    assert_eq!(session, id);
                    reverse |= stream == bidi && bytes == b"echo";
                    push |= stream == uni && bytes == b"uni";
                }
                H3Event::Datagram { session, bytes } => datagram |= session == id && bytes == b"back",
                _ => {}
            }
        }
        if reverse && push && datagram {
            break;
        }
    }
    assert!(reverse && push && datagram);
    ch.close_session(&mut pair.client, id, 42, "done")?;
    for _ in 0..2000 {
        pair.step(2)?;
        let s = pair.server.as_mut().unwrap();
        sh.poll(s)?;
        while let Some(e) = sh.next_event() {
            if let H3Event::SessionClosed { id: sid, code, reason } = e {
                assert_eq!((sid, code, reason.as_str()), (id, 42, "done"));
                return Ok(());
            }
        }
    }
    Err(io::Error::other("missing close capsule"))
}
#[test]
fn alt_svc_h3_parsing_and_quic_handshake_timeout_fallback() -> io::Result<()> {
    let origin = Url::parse("https://example.org/").unwrap().origin();
    let mut cache = h3::AltSvcCache::default();
    cache.update(&origin, "h2=\":444\", h3=\":443\"; ma=5", 10);
    let a = cache.get(&origin, 14).unwrap();
    assert_eq!((a.host.as_str(), a.port), ("example.org", 443));
    assert!(cache.get(&origin, 15).is_none());
    cache.update(&origin, "clear", 12);
    assert!(cache.get(&origin, 12).is_none());
    let silent = UdpSocket::bind("127.0.0.1:0")?;
    let (cfg, _) = identity();
    let mut ep = QuicEndpoint::client(
        UdpSocket::bind("127.0.0.1:0")?,
        silent.local_addr()?,
        cfg,
        Default::default(),
        Duration::from_millis(30),
    )?;
    let start = Instant::now();
    loop {
        match h3::connect_or_fallback(&mut ep) {
            Ok(false) => {}
            Ok(true) => panic!("silent UDP peer connected"),
            Err(f) => {
                assert_eq!(f.cause.kind(), io::ErrorKind::TimedOut);
                break;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}
/// A one-connection HTTP/3 server on loopback: answers every request with `200` and `body`,
/// advertising itself in `Alt-Svc`, until `stop` is set.
fn h3_server(body: &'static [u8]) -> io::Result<(u16, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<io::Result<()>>)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_, sc) = identity();
    let mut server = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0")?, sc, Default::default(), Duration::from_secs(5))?;
    let port = server.local_addr()?.port();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::spawn(move || -> io::Result<()> {
        let mut sh = H3Connection::default();
        while !flag.load(Ordering::Relaxed) {
            server.poll()?;
            if let Some(s) = server.connection().filter(|s| s.connected()) {
                sh.start(s)?;
                sh.poll(s)?;
                while let Some(e) = sh.next_event() {
                    if let H3Event::Finished(id) = e {
                        let alt = format!("h3=\":{port}\"; ma=60");
                        let fields = vec![("content-length".into(), body.len().to_string().into()), ("alt-svc".into(), alt.into())];
                        sh.respond(s, id, 200, &fields, false)?;
                        sh.data(s, id, body, true)?;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    });
    Ok((port, stop, thread))
}
#[test]
fn alt_svc_upgrade_uses_h3_then_falls_back_when_udp_is_silent() -> io::Result<()> {
    use makepad_web_net::{MockTransport, NetTransport, RawHttpRequest, RawHttpResponse};
    let (port, stop, server) = h3_server(b"over h3")?;
    let silent = UdpSocket::bind("127.0.0.1:0")?;
    let tcp = |alt: String| {
        let mut r = RawHttpResponse::new(200, b"over tcp".to_vec());
        r.headers = vec![("alt-svc".into(), alt.into())];
        r
    };
    let get = |url: &str| RawHttpRequest { method: "GET".into(), url: Url::parse(url).unwrap(), headers: vec![], body: vec![] };
    let mut mock = MockTransport::default();
    mock.insert("GET", &Url::parse("https://127.0.0.1/first").unwrap(), tcp(format!("h3=\":{port}\"; ma=60")));
    let silent_alt = format!("h3=\"127.0.0.1:{}\"; ma=60", silent.local_addr()?.port());
    for path in ["/first", "/second"] {
        mock.insert("GET", &Url::parse(&format!("https://localhost{path}")).unwrap(), tcp(silent_alt.clone()));
    }
    let (cfg, _) = identity();
    let mut t = h3::AltSvcTransport::with_tls(mock, move |_| cfg.clone());
    t.handshake_timeout = Duration::from_millis(300);
    let limits = NetLimits::default();
    let h3_origin = Url::parse("https://127.0.0.1/").unwrap().origin();
    assert!(t.alternative(&h3_origin).is_none(), "nothing is cached before a response");
    let first = t.round_trip(&get("https://127.0.0.1/first"), &limits).map_err(io::Error::other)?;
    assert_eq!(first.body, b"over tcp");
    assert_eq!(t.alternative(&h3_origin).map(|a| a.port), Some(port), "Alt-Svc of the TCP response is cached");
    // The mock has no route for these, so only HTTP/3 can answer them; the second reuses the connection.
    for path in ["/second", "/third"] {
        let res = t.round_trip(&get(&format!("https://127.0.0.1{path}")), &limits).map_err(io::Error::other)?;
        assert_eq!((res.status, res.body.as_slice()), (200, b"over h3".as_slice()), "{path} goes over HTTP/3");
        assert!(res.headers.iter().all(|(n, _)| !n.starts_with(':')), "no pseudo-headers in the response");
    }
    assert_eq!(t.inner.requests().len(), 1, "only the first request went over TCP");
    // An alternative whose UDP port never answers: the request still succeeds, over TCP.
    let fallback_origin = Url::parse("https://localhost/").unwrap().origin();
    t.round_trip(&get("https://localhost/first"), &limits).map_err(io::Error::other)?;
    assert!(t.alternative(&fallback_origin).is_some());
    let start = Instant::now();
    let res = t.round_trip(&get("https://localhost/second"), &limits).map_err(io::Error::other)?;
    assert_eq!(res.body, b"over tcp", "the request falls back instead of failing");
    assert!(start.elapsed() < Duration::from_secs(2), "the fallback waits only the handshake budget");
    assert_eq!(t.last_fallback(), Some(io::ErrorKind::TimedOut));
    assert!(t.alternative(&fallback_origin).is_none(), "a failed alternative is marked broken");
    assert_eq!(t.inner.requests().len(), 3);
    assert!(t.alternative(&h3_origin).is_some(), "the working origin keeps its alternative");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    server.join().unwrap()
}

#[test]
fn chromium_h3_hybrid_handshake_control_stream_and_request_order() -> io::Result<()> {
    use h3::frame::{self, is_grease_id, ENABLE_CONNECT_PROTOCOL, H3_DATAGRAM};
    use makepad_os_net::tls13::TlsHelloProfile;

    fn frame_data<'a>(input: &mut &'a [u8]) -> io::Result<(u64, &'a [u8])> {
        let kind = wire::varint(input)?;
        let len = wire::varint(input)? as usize;
        Ok((kind, wire::take(input, len)?))
    }

    let profile = TlsHelloProfile::Chromium;
    let (mut cc, sc) = identity();
    cc.hello_profile = profile;
    let mut pair = QuicPair::new(cc, sc, TransportParams::browser_for_profile(profile))?;
    handshake(&mut pair)?;
    assert!(pair.client.issue_connection_id().is_err(), "zero-length source CID");
    let mut client = H3Connection::browser_for_profile(NetLimits::default(), profile);
    client.start(&mut pair.client)?;
    client.start(&mut pair.client)?;
    let req = makepad_web_net::RawHttpRequest {
        method: "GET".into(), url: Url::parse("https://localhost/item").unwrap(),
        headers: vec![("Priority".into(), "u=0, i".into())], body: vec![],
    };
    assert_eq!(client.send_request(&mut pair.client, &req)?, 0);
    let (mut control, mut request) = (Vec::new(), Vec::new());
    for _ in 0..100 {
        pair.step(5)?;
        while let Some(event) = pair.server.as_mut().unwrap().next_event() {
            if let quic::Event::Stream { id, data, .. } = event {
                match id {
                    0 => request.extend(data),
                    2 => control.extend(data),
                    _ => panic!("unexpected stream {id}"),
                }
            }
        }
    }
    let mut bytes = control.as_slice();
    assert_eq!(wire::varint(&mut bytes)?, 0);
    let (kind, body) = frame_data(&mut bytes)?;
    assert_eq!(kind, frame::SETTINGS);
    let settings = frame::decode_settings(body)?;
    assert_eq!(settings.iter().take(4).map(|(&k, &v)| (k, v)).collect::<Vec<_>>(),
        [(1, 65_536), (6, 262_144), (7, 100), (H3_DATAGRAM, 1)]);
    assert!(!settings.contains_key(&ENABLE_CONNECT_PROTOCOL));
    assert_eq!(settings.keys().filter(|id| **id != H3_DATAGRAM && is_grease_id(**id)).count(), 1);
    let (kind, grease) = frame_data(&mut bytes)?;
    assert!(is_grease_id(kind) && grease.len() == 1);
    let (kind, priority) = frame_data(&mut bytes)?;
    assert_eq!(kind, 0xf0700);
    assert_eq!(priority, b"\0u=0, i");
    assert!(bytes.is_empty());
    let mut bytes = request.as_slice();
    let (kind, body) = frame_data(&mut bytes)?;
    assert_eq!(kind, frame::HEADERS);
    let fields = h3::qpack::decode(body, &NetLimits::default()).unwrap();
    assert_eq!(fields.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        [":method", ":authority", ":scheme", ":path", "priority"]);
    assert_eq!(fields[4].1, "u=0, i");
    Ok(())
}

#[test]
fn chromium_h3_response_waits_for_the_qpack_inserts_it_uses() -> io::Result<()> {
    use h3::{frame, H3Event};
    use makepad_os_net::tls13::TlsHelloProfile;

    let profile = TlsHelloProfile::Chromium;
    let (mut cc, sc) = identity();
    cc.hello_profile = profile;
    let mut pair = QuicPair::new(cc, sc, TransportParams::browser_for_profile(profile))?;
    handshake(&mut pair)?;
    let mut client = H3Connection::browser_for_profile(NetLimits::default(), profile);
    client.start(&mut pair.client)?;
    for path in ["/kept", "/reset"] {
        let url = Url::parse(&format!("https://localhost{path}")).unwrap();
        let req = makepad_web_net::RawHttpRequest { method: "GET".into(), url, headers: vec![], body: vec![] };
        client.send_request(&mut pair.client, &req)?;
    }
    for _ in 0..20 { pair.step(5)?; }

    // Both sections need the first insert: static `:status: 200`, then the newest dynamic entry.
    let section = frame::encode(frame::HEADERS, &[2, 0, 0xd9, 0x80])?;
    let server = pair.server.as_mut().unwrap();
    let control = server.open_stream(true)?;
    server.send_stream(control, &[&[0], frame::settings(false)?.as_slice()].concat(), false)?;
    server.send_stream(0, &[section.as_slice(), &frame::encode(frame::DATA, b"ok")?].concat(), true)?;
    server.send_stream(4, &section, false)?;
    for _ in 0..20 { pair.step(5)?; client.poll(&mut pair.client)?; }
    assert_eq!(client.next_event(), Some(H3Event::Settings));
    assert_eq!(client.next_event(), None);

    let server = pair.server.as_mut().unwrap();
    server.reset_stream(4, 0x10c)?;
    for _ in 0..20 { pair.step(5)?; client.poll(&mut pair.client)?; }
    assert_eq!(client.next_event(), Some(H3Event::Reset(4, 0x10c)));
    let server = pair.server.as_mut().unwrap();
    let encoder = server.open_stream(true)?;
    server.send_stream(encoder, b"\x02\x3f\xbd\x01\x4acustom-key\x0ccustom-value", false)?;
    for _ in 0..20 { pair.step(5)?; client.poll(&mut pair.client)?; }
    let fields = vec![(":status".into(), "200".into()), ("custom-key".into(), "custom-value".into())];
    assert_eq!(client.next_event(), Some(H3Event::Headers { id: 0, fields }));
    assert_eq!(client.next_event(), Some(H3Event::Data { id: 0, bytes: b"ok".to_vec() }));
    assert_eq!(client.next_event(), Some(H3Event::Finished(0)));
    assert_eq!(client.next_event(), None);

    // The decoder stream cancels request 4 and acknowledges the section of request 0. The encoder
    // stream answers the peer's table setting with the capacity of a static encoder.
    let (mut decoder, mut encoder) = (Vec::new(), Vec::new());
    while let Some(event) = pair.server.as_mut().unwrap().next_event() {
        match event {
            quic::Event::Stream { id: 6, data, .. } => decoder.extend(data),
            quic::Event::Stream { id: 10, data, .. } => encoder.extend(data),
            _ => {}
        }
    }
    assert_eq!((decoder.as_slice(), encoder.as_slice()), (&[3, 0x44, 0x80][..], &[2, 0x20][..]));
    assert!(pair.client.connected());
    Ok(())
}

#[test]
fn h3_settings_omits_draft_webtransport_and_emits_grease_setting_and_stream() -> io::Result<()> {
    use h3::frame::{is_grease_id, ENABLE_WEBTRANSPORT, H3_DATAGRAM, MAX_FIELD_SECTION_SIZE};
    use std::collections::BTreeMap;

    for (credit, inspect_streams) in [(3, false), (8, false), (8, true)] {
        let (cc, sc) = identity();
        let mut pair = QuicPair::new(cc, sc, TransportParams { uni_streams: credit, ..TransportParams::browser() })?;
        handshake(&mut pair)?;
        let mut client = H3Connection::browser(NetLimits::default());
        let mut peer = H3Connection::default();
        client.start(&mut pair.client)?;
        client.start(&mut pair.client)?;
        if credit == 3 {
            assert_eq!(pair.client.open_stream(true).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        } else {
            assert_eq!(pair.client.open_stream(true)?, 18, "exactly four client uni streams opened");
        }
        let mut raw = BTreeMap::<u64, Vec<u8>>::new();
        for _ in 0..100 {
            pair.step(5)?;
            let c = pair.server.as_mut().unwrap();
            if inspect_streams {
                while let Some(event) = c.next_event() {
                    if let quic::Event::Stream { id, data, .. } = event {
                        raw.entry(id).or_default().extend(data);
                    }
                }
            } else {
                peer.poll(c)?;
            }
        }
        if inspect_streams {
            assert_eq!(raw.keys().copied().collect::<Vec<_>>(), [2, 6, 10, 14]);
            let mut payload = raw[&14].as_slice();
            assert!(is_grease_id(wire::varint(&mut payload)?));
            assert_eq!(payload.len(), 4);
        } else {
            let settings = peer.peer_settings.unwrap();
            assert_eq!(settings.get(&MAX_FIELD_SECTION_SIZE), Some(&262_144));
            assert!(!settings.contains_key(&ENABLE_WEBTRANSPORT));
            assert!(!settings.contains_key(&H3_DATAGRAM));
            assert_eq!(settings.keys().filter(|id| is_grease_id(**id)).count(), 1);
            assert!(pair.server.as_ref().unwrap().connected(), "peer accepted every stream");
        }
    }
    Ok(())
}

#[test]
fn h3_post_empty_nonempty_204_and_multiplexed_session() -> io::Result<()> {
    use makepad_web_net::{MockTransport, NetTransport, RawHttpRequest, RawHttpResponse};
    use std::sync::{atomic::{AtomicUsize, Ordering}, Barrier};
    let cases: [(&str, &str, &[u8], u16, &[u8]); 4] = [
        ("POST", "/gen_204", b"", 204, b""),
        ("POST", "/beacon", b"payload=1234", 204, b""),
        ("POST", "/upload", b"hello-h3", 200, b"hello-h3"),
        ("GET", "/asset", b"", 200, b"ok"),
    ];
    let (cc, sc) = identity();
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    let addr = socket.local_addr()?;
    let timeout = Duration::from_secs(5);
    let mut ep = QuicEndpoint::server(socket, sc, TransportParams::default(), timeout)?;
    let (received, replies) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || -> io::Result<Vec<u64>> {
        let deadline = Instant::now() + timeout;
        let mut h3 = H3Connection::default();
        let mut ids = Vec::new();
        let mut requests = std::collections::BTreeMap::new();
        while Instant::now() < deadline {
            ep.poll()?;
            if let Some(c) = ep.connection().filter(|c| c.connected()) {
                h3.start(c)?;
                h3.poll(c)?;
                while let Some(e) = h3.next_event() {
                    match e {
                        H3Event::Headers { id, fields } => {
                            let path = &fields.iter().find(|(k, _)| k == ":path").unwrap().1;
                            let case = cases.iter().position(|v| path == v.1).unwrap();
                            let (method, _, body, _, _) = cases[case];
                            assert!(fields.contains(&(":method".into(), method.into())));
                            if method == "POST" {
                                assert!(fields.contains(&("content-length".into(), body.len().to_string().into())));
                            }
                            if case == 0 {
                                assert!(fields.contains(&("origin".into(), "https://localhost".into())));
                                assert!(fields.contains(&("content-type".into(), "text/plain;charset=UTF-8".into())));
                            }
                            requests.insert(id, (case, Vec::new()));
                        }
                        H3Event::Data { id, bytes } => requests.get_mut(&id).unwrap().1.extend(bytes),
                        H3Event::Finished(id) => ids.push(id),
                        _ => {}
                    }
                }
                // No response can complete until four distinct streams are open together.
                if ids.len() == 4 {
                    ids.sort();
                    for &id in &ids {
                        let (case, body) = requests.remove(&id).unwrap();
                        let (_, _, expected, status, response) = cases[case];
                        assert_eq!(body, expected);
                        let response = if case == 2 { body.as_slice() } else { response };
                        let fields = vec![("content-length".into(), response.len().to_string().into())];
                        h3.respond(c, id, status, &fields, response.is_empty())?;
                        if !response.is_empty() { h3.data(c, id, response, true)?; }
                    }
                    // A single poll can stop at the pacing deadline. Keep
                    // serving the connection until the clients have read.
                    while Instant::now() < deadline {
                        ep.poll()?;
                        if replies.recv_timeout(Duration::from_millis(1)).is_ok() { return Ok(ids); }
                    }
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "responses not received"));
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "server did not see four concurrent streams"))
    });
    let first = RawHttpRequest {
        method: "GET".into(), url: Url::parse("https://localhost/seed").unwrap(),
        headers: vec![], body: vec![],
    };
    let mut mock = MockTransport::default();
    let mut advertised = RawHttpResponse::new(200, vec![]);
    advertised.headers.push(("alt-svc".into(), format!("h3=\":{}\"", addr.port()).into()));
    mock.insert("GET", &first.url, advertised);
    let dials = std::sync::Arc::new(AtomicUsize::new(0));
    let count = dials.clone();
    let mut transport = h3::AltSvcTransport::with_tls(mock, move |_| cc.clone()).with_resolver(move |_, _| {
        count.fetch_add(1, Ordering::Relaxed);
        Ok(vec![addr])
    });
    transport.response_timeout = timeout;
    let limits = NetLimits::default();
    transport.round_trip(&first, &limits).map_err(io::Error::other)?;
    let gate = Barrier::new(4);
    let results = std::thread::scope(|scope| {
        let threads: Vec<_> = cases.iter().map(|&(method, path, body, _, _)| {
            let req = RawHttpRequest {
                url: Url::parse(&format!("https://localhost{path}")).unwrap(),
                method: method.into(), body: body.to_vec(),
                headers: if path == "/gen_204" {
                    vec![("Origin".into(), "https://localhost".into()), ("Content-Type".into(), "text/plain;charset=UTF-8".into())]
                } else { vec![] },
            };
            let (gate, t, limits) = (&gate, &transport, &limits);
            scope.spawn(move || { gate.wait(); t.round_trip(&req, limits) })
        }).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
    });
    let _ = received.send(());
    assert_eq!(server.join().unwrap()?, [0, 4, 8, 12]);
    assert_eq!(dials.load(Ordering::Relaxed), 1);
    for (result, (_, path, _, status, body)) in results.into_iter().zip(cases) {
        let response = result.map_err(io::Error::other)?;
        assert_eq!((response.status, response.body.as_slice()), (status, body), "{path}");
    }
    assert!(transport.alternative(&first.url.origin()).is_some());
    assert_eq!((transport.last_fallback(), transport.inner.requests().len()), (None, 1));
    Ok(())
}

#[test]
fn h3_single_flight_failure_falls_back_for_all_waiters() -> io::Result<()> {
    use makepad_web_net::{MockTransport, NetTransport, RawHttpRequest, RawHttpResponse};
    use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Barrier};

    let url = Url::parse("https://localhost/").unwrap();
    let mut res = RawHttpResponse::new(200, b"tcp".to_vec());
    res.headers.push(("alt-svc".into(), "h3=\":443\"".into()));
    let mut mock = MockTransport::default();
    mock.insert("GET", &url, res);
    let request = RawHttpRequest { method: "GET".into(), url, headers: vec![], body: vec![] };
    let silent = UdpSocket::bind("127.0.0.1:0")?;
    let addr = silent.local_addr()?;
    let count = Arc::new(AtomicUsize::new(0));
    let dials = count.clone();
    let mut t = h3::AltSvcTransport::new(mock).with_resolver(move |_, _| {
        dials.fetch_add(1, Ordering::Relaxed);
        Ok(vec![addr])
    });
    t.handshake_timeout = Duration::from_millis(100);
    let limits = NetLimits::default();
    t.round_trip(&request, &limits).map_err(io::Error::other)?;
    let start = Barrier::new(4);
    std::thread::scope(|scope| {
        let callers: Vec<_> = (0..4).map(|_| scope.spawn(|| {
            start.wait();
            t.round_trip(&request, &limits)
        })).collect();
        for caller in callers {
            assert_eq!(caller.join().unwrap().unwrap().body, b"tcp");
        }
    });
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(t.last_fallback(), Some(io::ErrorKind::TimedOut));
    assert!(t.alternative(&request.url.origin()).is_none());
    Ok(())
}

#[test]
fn h3_status_content_length_matrix_204_205_304_1xx_and_data_rejection() -> io::Result<()> {
    use h3::frame::{encode, DATA, HEADERS};

    let (cc, sc) = identity();
    let mut pair = QuicPair::new(cc, sc, Default::default())?;
    handshake(&mut pair)?;
    let (mut client, mut server) = (H3Connection::default(), H3Connection::default());
    client.start(&mut pair.client)?;
    server.start(pair.server.as_mut().unwrap())?;
    let cases = [
        (204, Some("0"), None, None),
        (204, Some("5"), None, Some("forbidden content-length")),
        (205, Some("5"), None, Some("forbidden content-length")),
        (204, Some("0"), Some(b"bad".as_slice()), Some("HTTP/3 body exceeds content-length")),
        (205, None, Some(b"bad".as_slice()), Some("HTTP/3 body exceeds content-length")),
        (304, Some("512"), Some(b"bad".as_slice()), Some("HTTP/3 body exceeds content-length")),
        (204, Some("0, 0"), Some(b"".as_slice()), None),
        (205, Some("0"), None, None),
        (304, Some("512"), None, None),
        (103, Some("0"), Some(b"ok".as_slice()), None),
    ];
    for (status, length, data, error) in cases {
        let id = client.request(&mut pair.client, &fields("GET", "/"), true)?;
        let mut heads = Vec::new();
        let mut content = Vec::new();
        let mut done = None;
        for _ in 0..100 {
            pair.step(1)?;
            let s = pair.server.as_mut().unwrap();
            server.poll(s)?;
            while let Some(event) = server.next_event() {
                if event != H3Event::Finished(id) { continue; }
                let mut fields: Headers = length.map(|v| ("content-length".into(), v.into())).into_iter().collect();
                if error.is_some() {
                    fields.insert(0, (":status".into(), status.to_string().into()));
                    let block = h3::qpack::encode(&fields).map_err(io::Error::other)?;
                    let mut raw = encode(HEADERS, &block)?;
                    if let Some(bytes) = data { raw.extend(encode(DATA, bytes)?); }
                    s.send_stream(id, &raw, true)?;
                } else {
                    server.respond(s, id, status, &fields, data.is_none())?;
                    if status == 103 { server.respond(s, id, 200, &vec![], false)?; }
                    if let Some(bytes) = data { server.data(s, id, bytes, true)?; }
                }
            }
            client.poll(&mut pair.client)?;
            while let Some(event) = client.next_event() {
                match event {
                    H3Event::Headers { id: stream, fields } if stream == id => {
                        heads.push(fields.iter().find(|(k, _)| k == ":status").unwrap().1.parse::<u16>().unwrap());
                    }
                    H3Event::Data { id: stream, bytes } if stream == id => content.extend(bytes),
                    H3Event::MessageError { id: stream, reason } if stream == id => done = Some(Some(reason)),
                    H3Event::Finished(stream) if stream == id => done = Some(None),
                    H3Event::Settings => {}
                    other => panic!("unexpected stream event for {status}: {other:?}"),
                }
            }
            if done.is_some() { break; }
        }
        assert_eq!(done, Some(error), "status {status}, length {length:?}");
        if error.is_none() {
            assert_eq!(heads, if status == 103 { vec![103, 200] } else { vec![status] });
            assert_eq!(content.as_slice(), data.unwrap_or_default());
        } else {
            assert!(content.is_empty());
        }
    }
    Ok(())
}

#[test]
fn quic_reset_stream_after_fin_emits_no_reset_frame_but_aborts_unsent_upload() -> io::Result<()> {
    let (cc, sc) = identity();
    let params = TransportParams { bidi_remote: 1024, ..Default::default() };
    let mut pair = QuicPair::new(cc, sc, params)?;
    let mut now = 0;
    while !pair.client.connected() || pair.server.as_ref().is_none_or(|s| !s.connected()) {
        assert!(now < 1000, "QUIC handshake did not finish");
        pair.step(1)?;
        now += 1;
    }
    let complete = pair.client.open_stream(false)?;
    assert_eq!(complete, 0);
    pair.client.send_stream(complete, b"done", true)?;
    let mut got_fin = false;
    for _ in 0..40 {
        pair.step(1)?;
        now += 1;
        while let Some(event) = pair.server.as_mut().unwrap().next_event() {
            if let quic::Event::Stream { id, data, fin } = event {
                assert_eq!((id, data.as_slice(), fin), (complete, b"done".as_slice(), true));
                got_fin = true;
            }
        }
    }
    assert!(got_fin);
    assert!(pair.client.transmit(now)?.is_none(), "connection should be idle before reset");
    pair.client.reset_stream(complete, 0x10e)?;
    assert!(pair.client.transmit(now)?.is_none(), "reset queued a packet after FIN");

    let upload = pair.client.open_stream(false)?;
    assert_eq!(upload, 4);
    pair.client.send_stream(upload, &[b'a'; 8192], true)?;
    let mut received = 0;
    for _ in 0..100 {
        pair.step(1)?;
        while let Some(event) = pair.server.as_mut().unwrap().next_event() {
            match event {
                quic::Event::Stream { id, data, fin } if id == upload => {
                    assert!(!fin);
                    received += data.len();
                    if received == data.len() { pair.client.reset_stream(upload, 0x10c)?; }
                }
                quic::Event::Reset { id, code } => {
                    assert_eq!((id, code), (upload, 0x10c));
                    assert!((1..8192).contains(&received));
                    return Ok(());
                }
                _ => {}
            }
        }
    }
    panic!("partially transmitted upload did not reset");
}
