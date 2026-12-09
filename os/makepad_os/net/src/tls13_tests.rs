#![forbid(unsafe_code)]

use super::*;
use super::tls12::prf12;
use hello::{EXT_SUPPORTED_GROUPS, EXT_SIGNATURE_ALGORITHMS};

fn seed(tag: &str, n: u8) -> [u8; 32] {
    crypto::sha256(&[tag.as_bytes(), &[n]].concat())
}

fn server_config() -> TlsServerConfig {
    let key = crypto::p256_key_from_secret(&crypto::p256_secret_from(|d| *d = seed("server key", 0))).unwrap();
    TlsServerConfig { cert_der: crypto::build_p256_x509_cert(&key, "makepados", Some(b"fleet")), key_x963: key }
}

fn pair(cfg: &TlsServerConfig, n: u8) -> (TlsConn, TlsConn) {
    let client = TlsConn::new_client(TlsClientConfig::pinned(Some("makepados".into()), crypto::sha256(&cfg.cert_der)), seed("cr", n), seed("cx", n), seed("cp", n)).unwrap();
    let server = TlsConn::new_server(cfg.clone(), seed("sr", n), seed("sx", n), seed("sp", n)).unwrap();
    (client, server)
}

/// Moves wire bytes both ways until neither side has any.
fn pump(a: &mut TlsConn, b: &mut TlsConn) -> Result<(), TlsError> {
    loop {
        let (mut ab, mut ba) = (Vec::new(), Vec::new());
        a.take_wire(&mut ab);
        b.take_wire(&mut ba);
        if ab.is_empty() && ba.is_empty() {
            return Ok(());
        }
        if !ab.is_empty() {
            b.feed_wire(&ab)?;
        }
        if !ba.is_empty() {
            a.feed_wire(&ba)?;
        }
    }
}

fn exchange(from: &mut TlsConn, to: &mut TlsConn, data: &[u8]) -> Vec<u8> {
    from.write_app(data).unwrap();
    pump(from, to).unwrap();
    let mut got = vec![0u8; data.len() + 1];
    let n = to.read_app(&mut got).unwrap();
    got.truncate(n);
    got
}

/// A TLS 1.2 client of `ECDHE-ECDSA-AES128-GCM-SHA256` with extended master secret, just
/// enough to drive the server arm: returns its record protection both ways.
fn tls12_client_handshake(server: &mut TlsConn, cfg: &TlsServerConfig) -> (Protect, Protect) {
    let random = seed("c12", 0);
    let eph = seed("c12x", 0);
    let ch = handshake(HS_CLIENT_HELLO, |m| {
        m.extend_from_slice(&[3, 3]);
        m.extend_from_slice(&random);
        m.push(0);
        prefixed(m, 2, |m| m.extend_from_slice(&[0xC0, 0x2B, 0x00, 0xFF]));
        m.extend_from_slice(&[1, 0]);
        prefixed(m, 2, |m| {
            extension(m, EXT_SUPPORTED_GROUPS, |m| prefixed(m, 2, |m| m.extend_from_slice(&[0x00, 0x1D])));
            extension(m, EXT_EC_POINT_FORMATS, |m| m.extend_from_slice(&[1, 0]));
            extension(m, EXT_SIGNATURE_ALGORITHMS, |m| prefixed(m, 2, |m| m.extend_from_slice(&[4, 3])));
            extension(m, EXT_EXTENDED_MASTER_SECRET, |_| {});
        });
    });
    let mut transcript = crypto::Sha256::new();
    transcript.update(&ch);
    let mut wire = Vec::new();
    plain_record(&mut wire, CT_HANDSHAKE, 0x0301, &ch);
    server.feed_wire(&wire).unwrap();
    let mut flight = Vec::new();
    server.take_wire(&mut flight);
    // One plaintext record with ServerHello, Certificate, ServerKeyExchange, ServerHelloDone.
    assert_eq!(flight[0], CT_HANDSHAKE, "the server's first flight is a handshake record");
    let mut msgs = Reader(&flight[5..]);
    let mut server_random = [0u8; 32];
    let mut server_share = Vec::new();
    while !msgs.done() {
        let start = msgs.0;
        let kind = msgs.u8().unwrap();
        let body = msgs.vec24().unwrap();
        transcript.update(&start[..4 + body.len()]);
        let mut r = Reader(body);
        match kind {
            HS_SERVER_HELLO => {
                assert_eq!(r.u16().unwrap(), 0x0303);
                server_random = r.take(32).unwrap().try_into().unwrap();
                assert_eq!(&server_random[24..], &DOWNGRADE_TLS12, "a TLS 1.3 server marks a TLS 1.2 handshake");
                r.vec8().unwrap();
                assert_eq!(r.u16().unwrap(), TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256);
            }
            HS_SERVER_KEY_EXCHANGE => {
                let params_start = r.0;
                assert_eq!(r.u8().unwrap(), 3);
                assert_eq!(r.u16().unwrap(), GROUP_X25519);
                server_share = r.vec8().unwrap().to_vec();
                let params = &params_start[..params_start.len() - r.0.len()];
                assert_eq!(r.u16().unwrap(), SIG_ECDSA_P256_SHA256);
                let sig = crypto::ecdsa_raw_from_der(r.vec16().unwrap()).unwrap();
                let signed = [&random[..], &server_random[..], params].concat();
                assert!(crypto::p256_verify(cfg.key_x963[..65].try_into().unwrap(), &signed, &sig), "the ServerKeyExchange signature verifies");
            }
            _ => {}
        }
    }
    let cke = handshake(HS_CLIENT_KEY_EXCHANGE, |m| prefixed(m, 1, |m| m.extend_from_slice(&crypto::x25519_public(&eph))));
    transcript.update(&cke);
    let pms = crypto::x25519(&eph, server_share.as_slice().try_into().unwrap());
    let mut master = [0u8; 48];
    prf12(&pms, b"extended master secret", &transcript.clone().finish(), &mut master);
    let mut block = [0u8; 40];
    prf12(&master, b"key expansion", &[&server_random[..], &random[..]].concat(), &mut block);
    let mut write = Protect::Tls12 { gcm: Aes128Gcm::new(block[..16].try_into().unwrap()), salt: block[32..36].try_into().unwrap(), seq: 0 };
    let mut read = Protect::Tls12 { gcm: Aes128Gcm::new(block[16..32].try_into().unwrap()), salt: block[36..40].try_into().unwrap(), seq: 0 };
    let mut verify = [0u8; 12];
    prf12(&master, b"client finished", &transcript.clone().finish(), &mut verify);
    let fin = handshake(HS_FINISHED, |m| m.extend_from_slice(&verify));
    transcript.update(&fin);
    let mut wire = Vec::new();
    plain_record(&mut wire, CT_HANDSHAKE, 0x0303, &cke);
    plain_record(&mut wire, CT_CHANGE_CIPHER_SPEC, 0x0303, &[1]);
    write.seal(CT_HANDSHAKE, &fin, &mut wire).unwrap();
    server.feed_wire(&wire).unwrap();
    assert!(server.handshake_done() && server.version() == Some(NegotiatedVersion::Tls12Compat), "the TLS 1.2 server is done");
    let mut answer = Vec::new();
    server.take_wire(&mut answer);
    assert_eq!(&answer[..6], &[CT_CHANGE_CIPHER_SPEC, 3, 3, 0, 1, 1], "the server's ChangeCipherSpec");
    let header: [u8; 5] = answer[6..11].try_into().unwrap();
    let (kind, plain) = read.open(&header, &answer[11..]).unwrap();
    let mut expected = [0u8; 12];
    prf12(&master, b"server finished", &transcript.finish(), &mut expected);
    assert_eq!((kind, &plain[4..]), (CT_HANDSHAKE, &expected[..]), "the server's Finished verifies");
    (write, read)
}

#[test]
fn in_memory_tls13_and_tls12_compat_roundtrip_and_key_update() {
    let cfg = server_config();

    // TLS 1.3 with X25519: the handshake, data both ways across record boundaries.
    let (mut client, mut server) = pair(&cfg, 1);
    pump(&mut client, &mut server).unwrap();
    assert!(client.handshake_done() && server.handshake_done(), "the X25519 handshake completes");
    assert_eq!((client.version(), server.version()), (Some(NegotiatedVersion::Tls13), Some(NegotiatedVersion::Tls13)), "TLS 1.3 on both sides");
    assert!(!client.retried, "no HelloRetryRequest for a share the server takes");
    assert_eq!(client.peer_cert_der(), Some(&cfg.cert_der[..]), "the client has the server's certificate");
    let big: Vec<u8> = (0..40_000u32).map(|i| (i * 7) as u8).collect();
    assert_eq!(exchange(&mut client, &mut server, &big), big, "40000 bytes client to server");
    assert_eq!(exchange(&mut server, &mut client, b"pong"), b"pong", "server to client");

    // KeyUpdate: asked for by the client, answered by the server; data flows on.
    client.request_key_update().unwrap();
    pump(&mut client, &mut server).unwrap();
    assert_eq!(exchange(&mut client, &mut server, b"after update"), b"after update", "client to server after a KeyUpdate");
    assert_eq!(exchange(&mut server, &mut client, b"both keys new"), b"both keys new", "server to client after its answering KeyUpdate");
    // A short socket write followed by a timeout may split a record at any byte.
    // The next write must send that record's tail before accepting more plaintext.
    struct ShortSocket { bytes: Vec<u8>, room: usize }
    impl Read for ShortSocket {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { Ok(0) }
    }
    impl Write for ShortSocket {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.room == 0 { return Err(std::io::ErrorKind::TimedOut.into()); }
            let n = bytes.len().min(self.room);
            self.bytes.extend_from_slice(&bytes[..n]);
            self.room -= n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut stream = TlsStream {
        conn: server, sock: ShortSocket { bytes: Vec::new(), room: 7 }, buf: Vec::new(), wire_out: Vec::new(), wire_off: 0,
    };
    let accepted = stream.write(&big).unwrap();
    assert_eq!(accepted, MAX_PLAINTEXT, "one buffered record was accepted");
    assert_eq!(stream.write(&big[accepted..]).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    stream.sock.room = usize::MAX;
    stream.write_all(&big[accepted..]).unwrap();
    stream.flush().unwrap();
    client.feed_wire(&stream.sock.bytes).unwrap();
    let mut received = vec![0; big.len()];
    assert_eq!(client.read_app(&mut received).unwrap(), big.len());
    assert_eq!(received, big, "all records after the short write decrypt exactly once");
    let mut server = stream.conn;

    // The automatic one, after `key_update_after` records.
    server.key_update_after = 3;
    for i in 0..6u8 {
        assert_eq!(exchange(&mut server, &mut client, &[i; 100]), vec![i; 100], "record {i} across automatic key updates");
    }

    // A damaged record is refused, and the connection ends.
    client.write_app(b"tamper").unwrap();
    let mut wire = Vec::new();
    client.take_wire(&mut wire);
    let last = wire.len() - 1;
    wire[last] ^= 0x80;
    assert_eq!(server.feed_wire(&wire), Err(TlsError::BadRecordMac), "a flipped bit fails authentication");
    assert_eq!(server.write_app(b"x"), Err(TlsError::BadRecordMac), "the failed connection stays failed");

    // P-256 by HelloRetryRequest: the client offers an X25519 share, the server wants P-256.
    let (mut client, mut server) = pair(&cfg, 2);
    server.prefer_group = Some(GROUP_P256);
    pump(&mut client, &mut server).unwrap();
    assert!(client.handshake_done() && server.handshake_done() && client.retried && server.retried, "the P-256 handshake completes after a HelloRetryRequest");
    assert_eq!(client.group, GROUP_P256);
    assert_eq!(exchange(&mut client, &mut server, b"p256"), b"p256", "data after the retried handshake");
    client.close_notify();
    pump(&mut client, &mut server).unwrap();
    assert!(server.peer_closed(), "close_notify reaches the server");
    assert_eq!(client.write_app(b"late"), Err(TlsError::Closed), "nothing is written after close_notify");

    // A message in the wrong state: a Finished as the first thing a server gets.
    let (_, mut server) = pair(&cfg, 3);
    let mut wire = Vec::new();
    plain_record(&mut wire, CT_HANDSHAKE, 0x0303, &handshake(HS_FINISHED, |m| m.extend_from_slice(&[0; 32])));
    assert_eq!(server.feed_wire(&wire), Err(TlsError::UnexpectedMessage), "a Finished before a ClientHello");
    let mut alert = Vec::new();
    server.take_wire(&mut alert);
    assert_eq!(alert, [CT_ALERT, 3, 3, 0, 2, 2, 10], "an unexpected_message alert goes out");
    // A pinned certificate that is not the server's.
    let mut client = TlsConn::new_client(TlsClientConfig::pinned(None, [7; 32]), seed("cr", 4), seed("cx", 4), seed("cp", 4)).unwrap();
    let mut server = TlsConn::new_server(cfg.clone(), seed("sr", 4), seed("sx", 4), seed("sp", 4)).unwrap();
    assert!(matches!(pump(&mut client, &mut server), Err(TlsError::BadCertificate) | Err(TlsError::PeerAlert(42))), "a pin mismatch ends the handshake");

    // The TLS 1.2 server arm, against a minimal TLS 1.2 client.
    let (_, mut server) = pair(&cfg, 5);
    let (mut write, mut read) = tls12_client_handshake(&mut server, &cfg);
    let mut wire = Vec::new();
    write.seal(CT_APPLICATION_DATA, b"ping over 1.2", &mut wire).unwrap();
    server.feed_wire(&wire).unwrap();
    let mut got = [0u8; 64];
    let n = server.read_app(&mut got).unwrap();
    assert_eq!(&got[..n], b"ping over 1.2", "TLS 1.2 data client to server");
    server.write_app(b"pong over 1.2").unwrap();
    let mut wire = Vec::new();
    server.take_wire(&mut wire);
    let (kind, plain) = read.open(wire[..5].try_into().unwrap(), &wire[5..]).unwrap();
    assert_eq!((kind, plain.as_slice()), (CT_APPLICATION_DATA, &b"pong over 1.2"[..]), "TLS 1.2 data server to client");
}

/// P-384 by HelloRetryRequest: the client's first share is X25519, the server wants P-384;
/// the retried handshake completes and carries data both ways.
#[test]
fn tls13_p384_hello_retry_request() {
    let cfg = server_config();
    let (mut client, mut server) = pair(&cfg, 9);
    server.prefer_group = Some(GROUP_P384);
    pump(&mut client, &mut server).unwrap();
    assert!(client.handshake_done() && server.handshake_done(), "the P-384 handshake completes");
    assert!(client.retried && server.retried, "it took a HelloRetryRequest");
    assert_eq!((client.group, server.group), (GROUP_P384, GROUP_P384), "both sides agreed on P-384");
    assert_eq!(client.public_share(GROUP_P384).len(), 97, "a P-384 share is an uncompressed 97-byte point");
    assert_eq!(exchange(&mut client, &mut server, b"p384 up"), b"p384 up", "client to server after the retry");
    assert_eq!(exchange(&mut server, &mut client, b"p384 down"), b"p384 down", "server to client after the retry");
}

/// Real OpenSSL on both ends, when an `openssl` is on the PATH (else the test says so and
/// passes): its s_client against our server in TLS 1.3 and in TLS 1.2 with
/// ECDHE-ECDSA-AES128-GCM-SHA256, and our client against its s_server in TLS 1.3.
#[test]
fn openssl_live_interop_tls13_and_tls12() {
    use std::net::{TcpListener, TcpStream};
    use std::process::{Command, Stdio};
    let have = Command::new("openssl").arg("version").stdout(Stdio::piped()).stderr(Stdio::null()).output();
    let Some(version) = have.ok().filter(|o| o.status.success()) else {
        println!("openssl is not on the PATH: the live interop test has nothing to talk to");
        return;
    };
    let version = String::from_utf8_lossy(&version.stdout).into_owned();
    if !version.starts_with("OpenSSL") {
        println!("`openssl` is {version:?}, not OpenSSL: skipped");
        return;
    }
    let cfg = server_config();
    let dir = std::env::temp_dir().join(format!("makepad-os-net-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pem = |label: &str, der: &[u8]| -> String {
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for chunk in der.chunks(3) {
            let n = chunk.iter().enumerate().fold(0u32, |acc, (i, &b)| acc | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                text.push(if i <= chunk.len() { B64[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
            }
        }
        let lines: Vec<&str> = text.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap()).collect();
        format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
    };
    let sec1 = crypto::der_tlv(
        0x30,
        &[crypto::der_tlv(0x02, &[1]), crypto::der_tlv(0x04, &cfg.key_x963[65..]), crypto::der_tlv(0xA0, &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]), crypto::der_tlv(0xA1, &crypto::der_tlv(0x03, &[&[0u8][..], &cfg.key_x963[..65]].concat()))].concat(),
    );
    let (key_path, cert_path) = (dir.join("key.pem"), dir.join("cert.pem"));
    std::fs::write(&key_path, pem("EC PRIVATE KEY", &sec1)).unwrap();
    std::fs::write(&cert_path, pem("CERTIFICATE", &cfg.cert_der)).unwrap();

    // s_client against our server: TLS 1.3, then TLS 1.2.
    for (round, args) in [(0u8, &["-tls1_3"][..]), (1, &["-tls1_2", "-cipher", "ECDHE-ECDSA-AES128-GCM-SHA256"][..])] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = cfg.clone();
        let server = std::thread::spawn(move || -> Result<NegotiatedVersion, String> {
            let (sock, _) = listener.accept().map_err(|e| e.to_string())?;
            sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
            let mut random = [0u8; 96];
            random.copy_from_slice(&[seed("live", round), seed("live x", round), seed("live p", round)].concat());
            let mut tls = TlsStream::accept(sock, cfg, &random).map_err(|e| format!("accept: {e}"))?;
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while !line.ends_with(b"\n") {
                if tls.read(&mut byte).map_err(|e| format!("read: {e}"))? == 0 {
                    break;
                }
                line.push(byte[0]);
            }
            tls.write_all(&[b"echo: ", &line[..]].concat()).map_err(|e| format!("write: {e}"))?;
            tls.close().map_err(|e| format!("close: {e}"))?;
            Ok(tls.conn().version().unwrap())
        });
        let mut child = Command::new("openssl")
            .args(["s_client", "-connect", &format!("127.0.0.1:{port}"), "-quiet"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"hello from s_client\n").unwrap();
        let out = child.wait_with_output().unwrap();
        let version = server.join().unwrap().unwrap_or_else(|why| panic!("our server, round {round}: {why}; s_client said {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(version, if round == 0 { NegotiatedVersion::Tls13 } else { NegotiatedVersion::Tls12Compat }, "the version s_client {args:?} got");
        assert!(String::from_utf8_lossy(&out.stdout).contains("echo: hello from s_client"), "s_client {args:?} read {:?}", String::from_utf8_lossy(&out.stdout));
    }

    // Our client against s_server -tls1_3 -www.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let child = Command::new("openssl")
        .args(["s_server", "-accept", &port.to_string(), "-naccept", "1", "-www", "-tls1_3", "-msg", "-cert"])
        .arg(&cert_path)
        .arg("-key")
        .arg(&key_path)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(dir.join("s_server.log")).unwrap())
        .stderr(std::fs::File::create(dir.join("s_server.err")).unwrap())
        .spawn()
        .unwrap();
    // s_server ends after its one connection; whatever happened, it is not left behind.
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Reap(child);
    let server_log = |dir: &std::path::Path| format!("{}{}", std::fs::read_to_string(dir.join("s_server.log")).unwrap_or_default(), std::fs::read_to_string(dir.join("s_server.err")).unwrap_or_default());
    let started = std::time::Instant::now();
    let sock = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(sock) => break sock,
            Err(_) if started.elapsed() < std::time::Duration::from_secs(10) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(e) => panic!("s_server did not listen on {port}: {e}"),
        }
    };
    sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
    let mut random = [0u8; 96];
    random.copy_from_slice(&[seed("client live", 0), seed("client live x", 0), seed("client live p", 0)].concat());
    let mut tls = TlsStream::connect(sock, TlsClientConfig::pinned(Some("localhost".into()), crypto::sha256(&cfg.cert_der)), &random)
        .unwrap_or_else(|e| panic!("our client's handshake with s_server: {e}; s_server said:\n{}", server_log(&dir)));
    tls.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    let mut page = Vec::new();
    let read = tls.read_to_end(&mut page);
    if let Err(e) = read {
        panic!("reading s_server's page: {e} after {} bytes; s_server said:\n{}", page.len(), server_log(&dir));
    }
    // s_server's close_notify came; it waits for ours (or the connection's end) before it
    // exits.
    tls.close().unwrap();
    let version = tls.conn().version();
    drop(tls);
    let _ = child.0.wait();
    drop(child);
    let page = String::from_utf8_lossy(&page);
    assert!(page.starts_with("HTTP/1.0 200 ok") && page.contains("TLSv1.3"), "s_server's page: {page:?}");
    assert_eq!(version, Some(NegotiatedVersion::Tls13));
    let _ = std::fs::remove_dir_all(&dir);
}

fn psk_ticket() -> TlsSessionTicket {
    TlsSessionTicket {
        ticket: b"test identity".to_vec(), psk: HashBuf::from_slice(&seed("psk", 0)),
        suite: TlsCipherSuite::Aes128GcmSha256, age_add: u32::MAX, lifetime_secs: 600,
        received_at: std::time::Instant::now(), alpn: None,
    }
}

fn psk_client(cfg: &TlsServerConfig, ticket: TlsSessionTicket) -> TlsConn {
    let mut cc = TlsClientConfig::pinned(Some("makepados".into()), crypto::sha256(&cfg.cert_der));
    cc.resumption_ticket = Some(ticket);
    TlsConn::new_client(cc, seed("cr", 2), seed("cx", 2), seed("cp", 2)).unwrap()
}

#[test]
fn tls13_psk_resumption_skips_cert_and_completes_encrypted_exchange() -> std::io::Result<()> {
    use std::{net::{TcpListener, TcpStream}, time::Duration};
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let cfg = server_config();
    let pin = crypto::sha256(&cfg.cert_der);
    let server = std::thread::spawn(move || -> std::io::Result<()> {
        let mut ticket = None;
        for round in 0..2 {
            let (mut sock, _) = listener.accept()?;
            sock.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut s = TlsConn::new_server(cfg.clone(), seed("sr", round), seed("sx", round), seed("sp", round))?;
            s.server_ticket = ticket.take();
            while s.buffered_app_len() == 0 {
                let mut buf = [0; 4096];
                let n = sock.read(&mut buf)?;
                assert_ne!(n, 0, "client closed before sending data");
                s.feed_wire(&buf[..n])?;
                let mut flight = Vec::new();
                s.take_wire(&mut flight);
                sock.write_all(&flight)?;
            }
            assert_eq!(s.resumed, round == 1);
            let mut ping = [0; 4];
            assert_eq!(s.read_app(&mut ping)?, 4);
            assert_eq!(&ping, b"ping");
            if round == 0 {
                let msg = handshake(HS_NEW_SESSION_TICKET, |m| {
                    m.extend(60u32.to_be_bytes());
                    m.extend(123u32.to_be_bytes());
                    prefixed(m, 1, |m| m.push(7));
                    prefixed(m, 2, |m| m.extend(b"server identity"));
                    m.extend([0, 0]);
                });
                ticket = Some(TlsSessionTicket {
                    ticket: b"server identity".to_vec(), age_add: 123, lifetime_secs: 60,
                    psk: derive_resumption_psk(&s.resumption_master, s.suite, &[7]), ..psk_ticket()
                });
                s.send_handshake(&msg)?;
            }
            s.write_app(b"pong")?;
            let mut response = Vec::new();
            s.take_wire(&mut response);
            sock.write_all(&response)?;
        }
        Ok(())
    });
    let mut ticket = None;
    for round in 0..2 {
        let sock = TcpStream::connect(addr)?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut cc = TlsClientConfig::pinned(Some("makepados".into()), pin);
        cc.resumption_ticket = ticket.take();
        let mut stream = TlsStream::connect(sock, cc, &[round + 1; 96])?;
        assert_eq!(stream.conn().peer_cert_chain_der().is_empty(), round == 1);
        assert_eq!(stream.conn().resumed, round == 1);
        stream.write_all(b"ping")?;
        let mut pong = [0; 4];
        stream.read_exact(&mut pong)?;
        assert_eq!(&pong, b"pong");
        ticket = stream.take_session_tickets().pop();
        assert_eq!(ticket.is_some(), round == 0);
    }
    server.join().unwrap()
}

#[test]
fn tls13_psk_hrr_recomputes_ch2_binder_and_drops_on_hash_mismatch() {
    // Independent HMAC/HKDF reference values for both TLS hashes. The master
    // bytes count up from zero, the nonce is 01 02, and the transcript is literal.
    for (suite, expected) in [
        (TlsCipherSuite::Aes128GcmSha256, "53cbfbc874ae988db6e4b01f0852326cb3f71bd603fb4f1b7177bfe3a314fb31"),
        (TlsCipherSuite::Aes256GcmSha384, "8b629aa37bb1f601b08e7ebb5653817e1511bb53dbf2bd9c21194991b2ce2d81b02432da47a5e42b7babfd93855cbd05"),
    ] {
        let master = HashBuf::from_slice(&(0..suite.hash_len() as u8).collect::<Vec<_>>());
        let psk = derive_resumption_psk(&master, suite, &[1, 2]);
        let ticket = TlsSessionTicket { suite, psk, ..psk_ticket() };
        let binder = compute_psk_binder(&ticket, None, b"partial ClientHello");
        let expected: Vec<_> = (0..expected.len()).step_by(2)
            .map(|i| u8::from_str_radix(&expected[i..i+2], 16).unwrap()).collect();
        assert_eq!(binder.as_slice(), expected);
    }

    let cfg = server_config();
    for suite in [TlsCipherSuite::ChaCha20Poly1305Sha256, TlsCipherSuite::Aes256GcmSha384] {
        let ticket = psk_ticket();
        let mut client = psk_client(&cfg, ticket.clone());
        let mut server = TlsConn::new_server(cfg.clone(), [4; 32], [5; 32], [6; 32]).unwrap();
        server.prefer_group = Some(GROUP_P256);
        server.prefer_suite = Some(suite);
        server.server_ticket = Some(ticket.clone());
        let mut ch1 = Vec::new();
        client.take_wire(&mut ch1);
        assert!(TlsConn::parse_client_hello(&ch1[9..]).unwrap().psk.is_some());
        server.feed_wire(&ch1).unwrap();
        let mut hrr = Vec::new();
        server.take_wire(&mut hrr);
        client.feed_wire(&hrr).unwrap();
        let mut ch2 = Vec::new();
        client.take_wire(&mut ch2);
        let offer = TlsConn::parse_client_hello(&ch2[9..]).unwrap().psk;
        let compatible = suite.hash_len() == ticket.suite.hash_len();
        assert_eq!(offer.is_some(), compatible);
        if let Some(data) = offer {
            assert_eq!(verify_psk_offer(&ticket, None, &ch2[5..], &data), Err(TlsError::DecryptError));
            assert!(verify_psk_offer(&ticket, Some(&server.transcript), &ch2[5..], &data).unwrap());
        }
        server.feed_wire(&ch2).unwrap();
        pump(&mut server, &mut client).unwrap();
        assert!(client.retried && client.handshake_done());
        assert_eq!(client.peer_cert_chain_der().is_empty(), compatible);
        assert_eq!(exchange(&mut client, &mut server, b"after retry"), b"after retry");
    }
}

#[test]
fn tls13_psk_server_rejection_falls_back_to_full_handshake() {
    let cfg = server_config();
    let mut client = psk_client(&cfg, psk_ticket());
    let mut server = TlsConn::new_server(cfg.clone(), [4; 32], [5; 32], [6; 32]).unwrap();
    pump(&mut client, &mut server).unwrap();
    assert!(!client.resumed && !server.resumed);
    assert_eq!(client.peer_cert_der(), Some(cfg.cert_der.as_slice()));
    assert_eq!(exchange(&mut server, &mut client, b"full handshake"), b"full handshake");

    let share = [&GROUP_X25519.to_be_bytes()[..], &[0, 32], &[9; 32]].concat();
    let valid = Some(share.as_slice());
    for (offer, index, suite, key) in [(false, 0, 0x1301u16, valid), (true, 1, 0x1301, valid),
        (true, 0, 0x1302, valid), (true, 0, 0x1301, None), (true, 0, 0x1301, Some(&share[..3])),
        (true, 0, 0x1301, valid)] {
        let mut c = if offer { psk_client(&cfg, psk_ticket()) } else { pair(&cfg, 0).0 };
        let sh = handshake(HS_SERVER_HELLO, |m| {
            m.extend([3, 3]); m.extend([8; 32]);
            prefixed(m, 1, |m| m.extend(&c.session_id));
            m.extend(suite.to_be_bytes()); m.push(0);
            prefixed(m, 2, |m| {
                extension(m, hello::EXT_SUPPORTED_VERSIONS, |m| m.extend([3, 4]));
                if let Some(key) = key { extension(m, hello::EXT_KEY_SHARE, |m| m.extend(key)); }
                extension(m, EXT_PRE_SHARED_KEY, |m| m.extend([0, index]));
            });
        });
        if offer && index == 0 && suite == 0x1301 && key == valid {
            c.on_handshake(&sh).unwrap();
            c.on_handshake(&handshake(HS_ENCRYPTED_EXTENSIONS, |m| m.extend([0, 0]))).unwrap();
            assert_eq!(c.on_handshake(&handshake(HS_CERTIFICATE, |_| {})), Err(TlsError::UnexpectedMessage));
        } else {
            assert_eq!(c.on_handshake(&sh), Err(TlsError::IllegalParameter));
        }
    }
}

#[test]
fn tls13_session_cache_single_use_expiry_and_verify_mode_isolation() {
    use std::time::Duration;
    let host = "example.test";
    let key = |cfg| TlsSessionKey::for_config(host, 443, &cfg).unwrap();
    let web = key(TlsClientConfig::webpki(host));
    let pin = key(TlsClientConfig::pinned(Some(host.into()), [9; 32]));
    let insecure = key(TlsClientConfig::insecure(Some(host.into())));
    let cache = TlsSessionCache::new();
    cache.put(web.clone(), psk_ticket());
    for k in [&pin, &insecure] { assert!(cache.take(k).is_none()); }
    assert!(cache.take(&web).is_some());
    assert!(cache.take(&web).is_none());
    let t = psk_ticket();
    let expiry = t.received_at + Duration::from_secs(t.lifetime_secs.into());
    cache.put(web.clone(), t);
    assert!(cache.take_at(&web, expiry).is_none(), "expires while cached");
    let t = TlsSessionTicket { lifetime_secs: u32::MAX, ..psk_ticket() };
    let last = t.received_at + Duration::from_secs(MAX_TICKET_LIFETIME_SECS.into());
    cache.put(web.clone(), t);
    assert!(cache.take_at(&web, last).is_none(), "seven-day client limit");
    for i in 0..=MAX_TICKETS_PER_ORIGIN {
        cache.put(pin.clone(), TlsSessionTicket { ticket: vec![i as u8], ..psk_ticket() });
    }
    for i in (1..=MAX_TICKETS_PER_ORIGIN).rev() { assert_eq!(cache.take(&pin).unwrap().ticket, [i as u8]); }
    assert!(cache.take(&pin).is_none());
    for i in 0..=MAX_CACHED_ORIGINS {
        let mut t = psk_ticket();
        t.received_at -= Duration::from_secs((MAX_CACHED_ORIGINS - i) as u64);
        cache.put(TlsSessionKey { port: i as u16, ..web.clone() }, t);
    }
    assert!(cache.take(&TlsSessionKey { port: 0, ..web.clone() }).is_none());
    for port in 1..=MAX_CACHED_ORIGINS {
        assert!(cache.take(&TlsSessionKey { port: port as u16, ..web.clone() }).is_some());
    }
}
