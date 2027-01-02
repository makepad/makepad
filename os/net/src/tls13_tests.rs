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

#[test]
fn configured_aes_backends_run_during_handshake_and_after_key_update() {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static SEALED: AtomicUsize = AtomicUsize::new(0);
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    fn counting<const K: usize>() -> crypto::AesGcmBackend<K> {
        crypto::AesGcmBackend {
            seal: |_, _, _, _, _| { SEALED.fetch_add(1, Relaxed); false },
            open: |_, _, _, _, _| { OPENED.fetch_add(1, Relaxed); None },
        }
    }

    let cfg = server_config();
    for suite in [TlsCipherSuite::Aes128GcmSha256, TlsCipherSuite::Aes256GcmSha384] {
        let mut cc = TlsClientConfig::pinned(None, crypto::sha256(&cfg.cert_der));
        cc.aes128_gcm = Some(counting());
        cc.aes256_gcm = Some(counting());
        let mut client = TlsConn::new_client(cc, [1; 32], [2; 32], [3; 32]).unwrap();
        let mut server = TlsConn::new_server(cfg.clone(), [4; 32], [5; 32], [6; 32]).unwrap();
        server.prefer_server_suites(&[suite]);
        pump(&mut client, &mut server).unwrap();
        assert_eq!(client.cipher_suite(), Some(suite));
        assert!(SEALED.swap(0, Relaxed) > 0);
        assert!(OPENED.swap(0, Relaxed) > 0);
        client.request_key_update().unwrap();
        pump(&mut client, &mut server).unwrap();
        SEALED.store(0, Relaxed);
        OPENED.store(0, Relaxed);
        assert_eq!(exchange(&mut client, &mut server, b"abc"), b"abc");
        assert_eq!(exchange(&mut server, &mut client, b"xyz"), b"xyz");
        assert_eq!(SEALED.swap(0, Relaxed), 1);
        assert_eq!(OPENED.swap(0, Relaxed), 1);
    }
}

#[test]
fn an_aes256_backend_set_after_the_handshake_does_every_record_and_survives_key_updates() {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static SEALED: AtomicUsize = AtomicUsize::new(0);
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    // No cipher at all, so a record that reached the portable code could not be read.
    let backend = crate::aead_ext::Aes256GcmBackend {
        seal: |_, _, _, _, tag| { SEALED.fetch_add(1, Relaxed); *tag = [0x5a; 16]; true },
        open: |_, _, _, _, tag| { OPENED.fetch_add(1, Relaxed); Some(*tag == [0x5a; 16]) },
    };
    let (mut client, mut server) = pair(&server_config(), 3);
    server.prefer_server_suites(&[TlsCipherSuite::Aes256GcmSha384]);
    pump(&mut client, &mut server).unwrap();
    assert_eq!(client.cipher_suite(), Some(TlsCipherSuite::Aes256GcmSha384));
    for conn in [&mut client, &mut server] {
        assert!(!conn.has_record_backend());
        conn.set_aes256_gcm_backend(backend);
        assert!(conn.has_record_backend());
    }
    let data: Vec<u8> = (0..2 * MAX_PLAINTEXT + 5).map(|i| i as u8).collect();
    for round in 0..3 {
        SEALED.store(0, Relaxed);
        OPENED.store(0, Relaxed);
        assert_eq!(exchange(&mut server, &mut client, &data), data);
        assert_eq!(exchange(&mut client, &mut server, &data), data);
        assert_eq!((SEALED.load(Relaxed), OPENED.load(Relaxed)), (6, 6), "round {round}");
        client.request_key_update().unwrap();
        pump(&mut client, &mut server).unwrap();
    }
}

#[test]
fn a_servers_gcm_backends_do_every_record_or_decline_to_the_portable_cipher() {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static SEALED: AtomicUsize = AtomicUsize::new(0);
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    // No cipher at all: a record the portable code did on either side could not be read.
    fn marks<const K: usize>() -> crypto::AesGcmBackend<K> {
        crypto::AesGcmBackend { seal: |_, _, _, _, tag| { *tag = [0x5a; 16]; true }, open: |_, _, _, _, tag| Some(*tag == [0x5a; 16]) }
    }
    fn counted_marks<const K: usize>() -> crypto::AesGcmBackend<K> {
        crypto::AesGcmBackend {
            seal: |k, n, a, d, t| { SEALED.fetch_add(1, Relaxed); (marks().seal)(k, n, a, d, t) },
            open: |k, n, a, d, t| { OPENED.fetch_add(1, Relaxed); (marks().open)(k, n, a, d, t) },
        }
    }
    fn declines<const K: usize>() -> crypto::AesGcmBackend<K> {
        crypto::AesGcmBackend {
            seal: |_, _, _, _, _| { SEALED.fetch_add(1, Relaxed); false },
            open: |_, _, _, _, _| { OPENED.fetch_add(1, Relaxed); None },
        }
    }
    let calls = || (SEALED.swap(0, Relaxed), OPENED.swap(0, Relaxed));

    for suite in [TlsCipherSuite::Aes128GcmSha256, TlsCipherSuite::Aes256GcmSha384] {
        for (hardware, installed) in [(true, true), (false, true), (false, false)] {
            let (mut client, mut server) = pair(&server_config(), 5);
            server.prefer_server_suites(&[suite]);
            if hardware {
                client.set_gcm_backends(Some(marks()), Some(marks()));
                server.set_gcm_backends(Some(counted_marks()), Some(counted_marks()));
            } else if installed {
                server.set_gcm_backends(Some(declines()), Some(declines()));
            }
            let each = usize::from(installed);
            pump(&mut client, &mut server).unwrap();
            assert_eq!((server.cipher_suite(), server.has_record_backend()), (Some(suite), installed));
            let (sealed, opened) = calls();
            assert!(sealed >= each && opened >= each, "the handshake's records");
            assert!(installed || (sealed, opened) == (0, 0));

            // Either side may ask for new keys: a KeyUpdate each way, then data under them.
            for server_asks in [false, true] {
                if server_asks { server.request_key_update().unwrap() } else { client.request_key_update().unwrap() }
                pump(&mut client, &mut server).unwrap();
                assert_eq!(calls(), (each, each));
                assert_eq!(exchange(&mut client, &mut server, b"input"), b"input");
                assert_eq!(exchange(&mut server, &mut client, b"video"), b"video");
                assert_eq!(calls(), (each, each));
            }

            // One damaged tag bit: no plaintext comes out, and the connection is over.
            client.write_app(b"secret").unwrap();
            let mut wire = Vec::new();
            client.take_wire(&mut wire);
            *wire.last_mut().unwrap() ^= 1;
            assert_eq!(server.feed_wire(&wire), Err(TlsError::BadRecordMac));
            assert_eq!(calls().1, each);
            assert_eq!(server.buffered_app_len(), 0);
            assert_eq!(server.read_app(&mut [0; 16]), Err(TlsError::BadRecordMac));
        }
    }
}

#[test]
fn a_server_takes_its_first_preferred_suite_the_client_offers() {
    for (chacha, expected) in [(true, TlsCipherSuite::ChaCha20Poly1305Sha256), (false, TlsCipherSuite::Aes256GcmSha384)] {
        let (mut client, mut server) = pair(&server_config(), 4);
        server.prefer_server_suites(&[TlsCipherSuite::ChaCha20Poly1305Sha256, TlsCipherSuite::Aes256GcmSha384]);
        let mut hello = Vec::new();
        client.take_wire(&mut hello);
        if !chacha {
            // The hello's three suites follow its header, version, random and session id.
            let suites = 44 + usize::from(hello[43]) + 2;
            let offered = hello[suites..].windows(2).position(|s| s == [0x13, 0x03]).unwrap();
            hello[suites + offered + 1] = 0xff;
        }
        server.feed_wire(&hello).unwrap();
        assert_eq!(server.suite, expected);
    }
}

#[test]
fn server_sends_intermediates_after_the_leaf() {
    let cfg = server_config();
    let (mut client, mut server) = pair(&cfg, 0);
    let another = crypto::build_p256_x509_cert(&cfg.key_x963, "issuer", None);
    server.set_server_intermediates(std::slice::from_ref(&another)).unwrap();
    let cert12 = server.server_certificate(false).unwrap();
    let mut list = Reader(&cert12[7..]);
    assert_eq!(list.vec24().unwrap(), cfg.cert_der);
    assert_eq!(list.vec24().unwrap(), another);
    list.end().unwrap();
    server.prefer_server_suites(&[TlsCipherSuite::Aes256GcmSha384]);
    pump(&mut client, &mut server).unwrap();
    assert_eq!(client.cipher_suite(), Some(TlsCipherSuite::Aes256GcmSha384));
    assert_eq!(client.peer_cert_chain_der(), &[cfg.cert_der, another]);
}

/// A TLS 1.2-only peer signs its own random, without the dual-version server's downgrade marker.
fn tls12_server_flight(suite: u16) -> (TlsConn, TlsConn, Vec<u8>) {
    let cfg = server_config();
    let (mut client, mut server) = pair(&cfg, 12);
    server.peer_random = client.random;
    server.transcript.update(&std::mem::take(&mut client.tx)[5..]);
    server.version = Some(NegotiatedVersion::Tls12Compat);
    server.state = State::Server12WaitClientKeyExchange;
    server.ems12 = true;
    let sh = handshake(HS_SERVER_HELLO, |m| {
        m.extend_from_slice(&[3, 3]);
        m.extend_from_slice(&server.random);
        m.push(0);
        m.extend_from_slice(&suite.to_be_bytes());
        m.push(0);
        prefixed(m, 2, |m| {
            extension(m, EXT_EXTENDED_MASTER_SECRET, |_| {});
            extension(m, EXT_RENEGOTIATION_INFO, |m| m.push(0));
            extension(m, hello::EXT_STATUS_REQUEST, |_| {});
        });
    });
    let cert = server.server_certificate(false).unwrap();
    let status = handshake(tls12::HS_CERTIFICATE_STATUS, |m| m.extend([1, 0, 0, 1, 1]));
    let ske = handshake(HS_SERVER_KEY_EXCHANGE, |m| {
        let start = m.len();
        m.extend([3, 0, GROUP_X25519 as u8, 32]);
        m.extend(server.public_share(GROUP_X25519));
        let signed = [&client.random[..], &server.random[..], &m[start..]].concat();
        let sig = crypto::p256_sign_rfc6979(cfg.key_x963[65..].try_into().unwrap(), &signed).unwrap();
        m.extend(SIG_ECDSA_P256_SHA256.to_be_bytes());
        prefixed(m, 2, |m| m.extend(crypto::ecdsa_der_from_raw(&sig)));
    });
    let done = handshake(HS_SERVER_HELLO_DONE, |_| {});
    let flight = [sh, cert, status, ske, done].concat();
    server.transcript.update(&flight);
    let mut wire = Vec::new();
    plain_record(&mut wire, CT_HANDSHAKE, 0x0303, &flight);
    (client, server, wire)
}

#[test]
fn tls12_authenticates_the_leaf_signed_params_and_finished() {
    let (mut client, _, mut flight) = tls12_server_flight(0xc02b);
    let last_sig_byte = flight.len() - 5; // Followed by empty ServerHelloDone.
    flight[last_sig_byte] ^= 1;
    assert_eq!(client.feed_wire(&flight), Err(TlsError::DecryptError));
    assert!(client.write.is_none());
    let (mut client, _, flight) = tls12_server_flight(0xc02f);
    assert_eq!(client.feed_wire(&flight), Err(TlsError::IllegalParameter), "ECDSA leaf for an RSA suite");
    let (mut client, _, flight) = tls12_server_flight(0xc02b);
    client.client_cfg.verify = TlsVerifyMode::PinnedSha256([0; 32]);
    assert_eq!(client.feed_wire(&flight), Err(TlsError::BadCertificate));
    for corrupt in [false, true] {
        let (mut client, mut server, flight) = tls12_server_flight(0xc02b);
        for bytes in flight.chunks(7) { client.feed_wire(bytes).unwrap(); }
        assert_eq!(client.state, State::Client12WaitChangeCipherSpec);
        assert_eq!(client.write_app(b"early"), Err(TlsError::NotReady));
        assert!(client.read.is_none());
        server.feed_wire(&std::mem::take(&mut client.tx)).unwrap();
        let answer = std::mem::take(&mut server.tx);
        client.feed_wire(&answer[..6]).unwrap();
        assert_eq!(client.state, State::Client12WaitFinished);
        if corrupt {
            client.master12[0] ^= 1; // Valid record authentication, wrong Finished.
            assert_eq!(client.feed_wire(&answer[6..]), Err(TlsError::DecryptError));
            assert!(!client.handshake_done());
        } else {
            client.feed_wire(&answer[6..]).unwrap();
            assert_eq!(client.version(), Some(NegotiatedVersion::Tls12Compat));
            assert_eq!(exchange(&mut client, &mut server, b"hello"), b"hello");
            assert_eq!(exchange(&mut server, &mut client, b"world"), b"world");
            assert_eq!(client.request_key_update(), Err(TlsError::NotReady));
        }
    }
}

#[test]
fn tls12_never_activates_pending_keys_on_early_or_repeated_ccs() {
    let ccs = [CT_CHANGE_CIPHER_SPEC, 3, 3, 0, 1, 1];
    let (mut client, _, mut flight) = tls12_server_flight(0xc02b);
    flight.truncate(flight.len() - 4); // Omit ServerHelloDone.
    let len = (flight.len() - 5) as u16;
    flight[3..5].copy_from_slice(&len.to_be_bytes());
    client.feed_wire(&flight).unwrap();
    assert_eq!(client.feed_wire(&ccs), Err(TlsError::UnexpectedMessage));
    assert!(client.read.is_none());
    let (mut client, _, flight) = tls12_server_flight(0xc02b);
    client.feed_wire(&flight).unwrap();
    client.feed_wire(&ccs).unwrap();
    assert_eq!(client.feed_wire(&ccs), Err(TlsError::UnexpectedMessage));
    let (mut client, _, flight) = tls12_server_flight(0xc02b);
    client.feed_wire(&flight).unwrap();
    client.feed_wire(&[CT_HANDSHAKE, 3, 3, 0, 1, HS_FINISHED]).unwrap();
    assert_eq!(client.feed_wire(&ccs), Err(TlsError::UnexpectedMessage));
    assert!(client.read.is_none());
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
    let mut write = Protect::tls12(TlsCipherSuite::Aes128GcmSha256, &block[..16], &block[32..36]);
    let mut read = Protect::tls12(TlsCipherSuite::Aes128GcmSha256, &block[16..32], &block[36..40]);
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
fn declined_write_acceleration_preserves_records_and_survives_rekey() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let (mut client, mut server) = pair(&server_config(), 7);
    pump(&mut client, &mut server).unwrap();
    server.write.as_mut().unwrap().aes128_gcm().unwrap().ctr = Some(|_, _, _| {
        CALLS.fetch_add(1, Ordering::Relaxed);
        false
    });
    server.request_key_update().unwrap();
    pump(&mut client, &mut server).unwrap();
    let before = CALLS.load(Ordering::Relaxed);
    assert!(before > 0);
    assert_eq!(exchange(&mut client, &mut server, b"read"), b"read");
    assert_eq!(CALLS.load(Ordering::Relaxed), before);
    assert_eq!(exchange(&mut server, &mut client, b"write"), b"write");
    assert_eq!(CALLS.load(Ordering::Relaxed), before + 1);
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

#[test]
fn chromium_hybrid_alps_fallback_and_retry() {
    let cfg = server_config();
    let settings = b"\0\x04\0\0\0\0\0\0\0".as_slice();
    for (n, group, alps) in [
        (1, GROUP_X25519MLKEM768, Some(settings)),
        (2, GROUP_X25519MLKEM768, None),
        (3, GROUP_X25519, Some(&[][..])),
        (4, GROUP_P256, Some(settings)),
        (5, GROUP_P384, None),
    ] {
        let mut cc = TlsClientConfig::pinned(None, crypto::sha256(&cfg.cert_der));
        cc.hello_profile = TlsHelloProfile::Chromium;
        cc.alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let mut client = TlsConn::new_client(cc, seed("cr", n), seed("cx", n), seed("cp", n)).unwrap();
        let mut server = TlsConn::new_server(cfg.clone(), seed("sr", n), seed("sx", n), seed("sp", n)).unwrap();
        if group != GROUP_X25519MLKEM768 { server.prefer_group = Some(group); }
        server.set_server_alpn(&[b"h2"]);
        if let Some(bytes) = alps { server.set_server_h2_settings(bytes).unwrap(); }
        let retry = matches!(group, GROUP_P256 | GROUP_P384);
        if retry {
            server.feed_wire(&std::mem::take(&mut client.tx)).unwrap();
            client.feed_wire(&std::mem::take(&mut server.tx)).unwrap();
            let ch2 = TlsConn::parse_client_hello(&client.tx[9..]).unwrap();
            assert_eq!(ch2.shares, [(group, client.public_share(group))]);
            assert_eq!(ch2.groups[1], GROUP_X25519MLKEM768);
        }
        pump(&mut client, &mut server).unwrap();
        assert_eq!((client.negotiated_group(), server.negotiated_group()), (Some(group), Some(group)));
        assert_eq!((client.retried, server.retried), (retry, retry));
        assert!(client.hybrid.is_none());
        assert_eq!(client.negotiated_alpn(), Some(b"h2".as_slice()));
        assert_eq!(client.peer_application_settings(), alps);
        assert_eq!(server.peer_application_settings(), alps.map(|_| &[][..]));
        assert_eq!(exchange(&mut client, &mut server, b"request"), b"request");
        assert_eq!(exchange(&mut server, &mut client, b"response"), b"response");
    }
}

#[test]
fn hybrid_key_share_lengths_order_and_invalid_inputs() {
    let (pending, mut offer) = X25519MlKem768::offer(&[7; 32]);
    let (reply, shared) = X25519MlKem768::accept(&[8; 32], &offer).unwrap();
    assert_eq!((offer.len(), reply.len(), shared.len()), (1216, 1120, 64));
    let x = crypto::hmac_sha256(&[7; 32], &[b"X25519MLKEM768 client x"]);
    assert_eq!(&offer[1184..], &crypto::x25519_public(&x));
    assert_eq!(&shared[32..], &checked_x25519(&x, &reply[1088..]).unwrap());
    assert_eq!(pending.finish(&reply).unwrap(), shared);
    for bad in [&reply[..1119], &[0; 1120][..], &[0; 1121][..]] {
        assert_eq!(X25519MlKem768::offer(&[7; 32]).0.finish(bad), Err(TlsError::IllegalParameter));
    }
    let reject = |key: &[u8]| assert_eq!(X25519MlKem768::accept(&[8; 32], key), Err(TlsError::IllegalParameter));
    reject(&offer[..1215]);
    reject(&[0; 1217]);
    reject(&[0; 1216]);
    offer[..2].fill(0xff);
    reject(&offer);
}

/// P-384 by HelloRetryRequest: the client's first share is X25519, the server wants P-384;
/// the retried handshake completes and carries data both ways.
#[test]
fn tls13_p384_hello_retry_request() {
    let cfg = server_config();
    let (mut client, mut server) = pair(&cfg, 9);
    server.prefer_group = Some(GROUP_P384);
    server.feed_wire(&std::mem::take(&mut client.tx)).unwrap();
    client.feed_wire(&std::mem::take(&mut server.tx)).unwrap();
    let ch2 = TlsConn::parse_client_hello(&client.tx[9..]).unwrap();
    assert_eq!(ch2.shares.last(), Some(&(GROUP_P384, client.public_share(GROUP_P384))));
    assert_eq!(ch2.shares.last().unwrap().1.len(), 97, "a P-384 share is an uncompressed 97-byte point");
    pump(&mut client, &mut server).unwrap();
    assert!(client.handshake_done() && server.handshake_done(), "the P-384 handshake completes");
    assert!(client.retried && server.retried, "it took a HelloRetryRequest");
    assert_eq!((client.group, server.group), (GROUP_P384, GROUP_P384), "both sides agreed on P-384");
    assert_eq!(exchange(&mut client, &mut server, b"p384 up"), b"p384 up", "client to server after the retry");
    assert_eq!(exchange(&mut server, &mut client, b"p384 down"), b"p384 down", "server to client after the retry");
}

/// Exercise both peers against real OpenSSL on loopback when it is on PATH.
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
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("makepad-os-net-tls-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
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

    // Use SSL_CONF for OpenSSL 3.0, which predates the s_server -no_ems switch.
    let no_ems = dir.join("no-ems.cnf");
    std::fs::write(&no_ems, b"openssl_conf = init\n[init]\nssl_conf = tls\n[tls]\nsystem_default = server\n[server]\nOptions = -ExtendedMasterSecret\n").unwrap();
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut round = 0;
    let mut connect = |pin, args: &[&str], ems: Option<bool>| {
        use std::io::{BufRead, BufReader};
        let addr = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let log = dir.join("s_server.err");
        let server_log = || std::fs::read_to_string(&log).unwrap_or_default();
        let mut server = Command::new("openssl");
        server.args(["s_server", "-accept", &addr.to_string(), "-naccept", "1", "-www", "-alpn", "http/1.1", "-cert"])
            .arg(&cert_path).arg("-key").arg(&key_path).args(args)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(std::fs::File::create(&log).unwrap());
        if ems == Some(false) {
            server.env("OPENSSL_CONF", &no_ems);
        }
        let mut child = Reap(server.spawn().unwrap());
        let ready = BufReader::new(child.0.stdout.as_mut().unwrap()).lines().any(|line| line.unwrap().starts_with("ACCEPT"));
        assert!(ready, "s_server {args:?} failed to start: {}", server_log());
        let sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        round += 1;
        let mut random = [0u8; 96];
        random.copy_from_slice(&[seed("client live", round), seed("client live x", round), seed("client live p", round)].concat());
        let mut client = TlsClientConfig::pinned(Some("localhost".into()), pin);
        client.alpn.push(b"http/1.1".to_vec());
        let mut tls = TlsStream::connect(sock, client, &random)
            .unwrap_or_else(|e| panic!("s_server {args:?}, EMS {ems:?}: {e}\n{}", server_log()));
        assert_eq!(tls.conn().negotiated_alpn(), Some(&b"http/1.1"[..]));
        let group = tls.conn().negotiated_group().unwrap();
        let protocol = if let Some(ems) = ems {
            assert_eq!(tls.conn().version(), Some(NegotiatedVersion::Tls12Compat));
            assert_eq!(tls.conn().ems12, ems, "s_server {args:?} with {version}");
            "TLSv1.2"
        } else {
            assert_eq!(tls.conn().version(), Some(NegotiatedVersion::Tls13));
            "TLSv1.3"
        };
        tls.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
        let mut page = Vec::new();
        tls.read_to_end(&mut page).unwrap_or_else(|e| panic!("s_server {args:?} read: {e}\n{}", server_log()));
        tls.close().unwrap();
        drop(tls);
        assert!(child.0.wait().unwrap().success(), "s_server {args:?}: {}", server_log());
        let page = String::from_utf8_lossy(&page);
        assert!(page.starts_with("HTTP/1.0 200 ok") && page.contains(protocol), "s_server {args:?} did not return a {protocol} page");
        group
    };

    let pin = crypto::sha256(&cfg.cert_der);
    connect(pin, &["-tls1_3"], None);
    connect(pin, &[], None); // Both versions available, still prefer TLS 1.3.
    for cipher in ["ECDHE-ECDSA-AES128-GCM-SHA256", "ECDHE-ECDSA-AES256-GCM-SHA384", "ECDHE-ECDSA-CHACHA20-POLY1305"] {
        for ems in [true, false] {
            let group = connect(pin, &["-tls1_2", "-cipher", cipher, "-groups", "P-256"], Some(ems));
            assert_eq!(group, GROUP_P256);
        }
    }

    let new_identity = |params: &[&str]| {
        std::fs::remove_file(&key_path).unwrap();
        let cert = Command::new("openssl")
            .args(["req", "-new", "-x509", "-nodes", "-subj", "/CN=localhost", "-outform", "DER", "-keyout"])
            .arg(&key_path).args(params).output().unwrap();
        assert!(cert.status.success(), "openssl req: {}", String::from_utf8_lossy(&cert.stderr));
        std::fs::write(&cert_path, pem("CERTIFICATE", &cert.stdout)).unwrap();
        crypto::sha256(&cert.stdout)
    };
    let pin = new_identity(&["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:secp384r1", "-sha384"]);
    for sig in ["ECDSA+SHA384", "ECDSA+SHA256"] {
        connect(pin, &["-tls1_2", "-cipher", "ECDHE-ECDSA-AES256-GCM-SHA384", "-sigalgs", sig], Some(true));
    }
    let pin = new_identity(&["-newkey", "rsa:2048"]);
    for (cipher, curve, expected, pss, pkcs1) in [
        ("ECDHE-RSA-AES128-GCM-SHA256", "X25519", GROUP_X25519, "rsa_pss_rsae_sha256", "rsa_pkcs1_sha256"),
        ("ECDHE-RSA-AES256-GCM-SHA384", "P-384", GROUP_P384, "rsa_pss_rsae_sha384", "rsa_pkcs1_sha384"),
        ("ECDHE-RSA-CHACHA20-POLY1305", "P-256", GROUP_P256, "rsa_pss_rsae_sha512", "rsa_pkcs1_sha512"),
    ] {
        for (ems, sig) in [(true, pss), (false, pkcs1)] {
            let group = connect(pin, &["-tls1_2", "-cipher", cipher, "-groups", curve, "-sigalgs", sig], Some(ems));
            assert_eq!(group, expected);
        }
    }
}

fn psk_ticket() -> TlsSessionTicket {
    TlsSessionTicket {
        ticket: b"test identity".to_vec(), psk: HashBuf::from_slice(&seed("psk", 0)),
        suite: TlsCipherSuite::Aes128GcmSha256, age_add: u32::MAX, lifetime_secs: 600,
        received_at: std::time::Instant::now(), received_unix_ms: None, alpn: None,
    }
}

#[test]
fn kept_tickets_age_by_the_wall_clock_and_refuse_a_clock_that_went_back() {
    let now = 1_800_000_000_000u64;
    let kept = TlsSessionTicket { received_unix_ms: Some(now - 5_000), alpn: Some(b"h2".to_vec()), ..psk_ticket() };
    assert!(psk_ticket().encode().is_none(), "no wall-clock receipt, nothing to age it by");
    let record = kept.encode().unwrap();
    let back = TlsSessionTicket::decode(&record, now).unwrap();
    assert_eq!((back.ticket, back.alpn, back.age_add, back.received_unix_ms), (kept.ticket.clone(), kept.alpn.clone(), u32::MAX, Some(now - 5_000)));
    let age = back.received_at.elapsed();
    assert!(age >= std::time::Duration::from_millis(5_000) && age < std::time::Duration::from_secs(60), "{age:?}");
    assert!(TlsSessionTicket::decode(&record, now - 5_001).is_none(), "the clock went back");
    assert!(TlsSessionTicket::decode(&record, now - 5_000 + 600_000).is_none(), "its lifetime ran out");
    assert!(TlsSessionTicket::decode(&record[..record.len() - 1], now).is_none());
    let key = TlsSessionKey::for_config("host.test", 8443, &TlsClientConfig::webpki("host.test")).unwrap();
    assert_eq!(TlsSessionKey::decode(&key.encode()), Some(key.clone()));
    assert!(TlsSessionKey::decode(&key.encode()[1..]).is_none());
    let cache = TlsSessionCache::new();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = seen.clone();
    assert!(cache.watch(move || { count.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }));
    cache.put(key.clone(), kept);
    let revision = cache.revision();
    assert_eq!(cache.snapshot().len(), 1);
    assert!(cache.take(&key).is_some(), "single use");
    assert!(cache.take(&key).is_none() && cache.revision() == revision + 1);
    cache.put(key.clone(), psk_ticket());
    cache.retain(|k| k.host != "host.test");
    assert!(cache.snapshot().is_empty());
    assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 4);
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
            assert_eq!(s.resumed(), round == 1);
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
        assert_eq!(stream.conn().resumed(), round == 1);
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
        server.prefer_server_suites(&[suite]);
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
