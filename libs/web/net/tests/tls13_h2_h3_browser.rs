//! The browser's transports on the wire: the TLS 1.3 ClientHello, TLS 1.3 + HTTP/2 to a loopback
//! server, no fallback past a certificate error, Safari's HTTP/2 pseudo-header order and
//! SETTINGS, iframe fetch metadata and cookies, `wss://` over both HTTP/1.1 and HTTP/2, and
//! HTTP/3 dialing past a dead IPv6 address.
//! (The QUIC handshake with AES-256 and extra EncryptedExtensions is tested in `quic/tls.rs`.)
#![forbid(unsafe_code)]

use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{NegotiatedVersion, TlsClientConfig, TlsConn, TlsError, TlsServerConfig, TlsStream};
use makepad_web_net::h3::{self, H3Connection, H3Event};
use makepad_web_net::quic::QuicEndpoint;
use makepad_web_net::*;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn take<'a>(b: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (head, tail) = b.split_at(n);
    *b = tail;
    head
}
fn vector<'a>(b: &mut &'a [u8], width: usize) -> &'a [u8] {
    let n = take(b, width).iter().fold(0, |n, &x| n << 8 | x as usize);
    take(b, n)
}
fn u16s(b: &[u8]) -> Vec<u16> {
    b.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect()
}

/// The cipher suites and the extensions, in order, of the client's first flight.
fn client_hello(server_name: &str) -> (Vec<u16>, Vec<(u16, Vec<u8>)>) {
    let mut cfg = TlsClientConfig::webpki(server_name);
    cfg.alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut conn = TlsConn::new_client(cfg, [1; 32], [2; 32], [3; 32]).unwrap();
    let mut wire = Vec::new();
    conn.take_wire(&mut wire);
    let mut b = &wire[..];
    assert_eq!(take(&mut b, 5)[0], 22, "a handshake record");
    assert_eq!(take(&mut b, 4)[0], 1, "a ClientHello");
    assert_eq!(take(&mut b, 2), [3, 3]);
    take(&mut b, 32);
    vector(&mut b, 1);
    let suites = u16s(vector(&mut b, 2));
    assert_eq!(vector(&mut b, 1), [0], "null compression only");
    let mut list = vector(&mut b, 2);
    assert!(b.is_empty());
    let mut exts = Vec::new();
    while !list.is_empty() {
        let id = u16::from_be_bytes(take(&mut list, 2).try_into().unwrap());
        exts.push((id, vector(&mut list, 2).to_vec()));
    }
    (suites, exts)
}

#[test]
fn pure_rust_tls13_client_hello_contains_rfc8446_browser_extensions() {
    let (suites, exts) = client_hello("www.example.com");
    let grease = |v: u16| v & 0x0f0f == 0x0a0a && v >> 8 == v & 0xff;
    assert!(grease(suites[0]));
    assert_eq!(&suites[1..], &[0x1301, 0x1302, 0x1303, 0xc02c, 0xc02b, 0xcca9, 0xc030, 0xc02f,
        0xcca8, 0xc00a, 0xc009, 0xc014, 0xc013, 0x009d, 0x009c, 0x0035, 0x002f]);
    let ids: Vec<u16> = exts.iter().map(|e| e.0).collect();
    let last_grease = ids[ids.len() - 2];
    assert!(grease(ids[0]) && grease(last_grease) && ids[0] != last_grease);
    assert_eq!(&ids[1..ids.len() - 2], &[0, 23, 0xff01, 10, 11, 16, 5, 13, 18, 51, 45, 43, 35]);
    assert_eq!(ids.last(), Some(&21));
    let ext = |id: u16| exts.iter().find(|e| e.0 == id).unwrap().1.as_slice();
    assert_eq!(ext(0), [&[0, 18, 0, 0, 15][..], b"www.example.com"].concat(), "SNI");
    assert_eq!(ext(16), [&[0, 12, 2][..], b"h2", &[8], b"http/1.1"].concat(), "ALPN h2, http/1.1");
    // X25519, P-256 and P-384: the groups the client completes a key exchange in.
    let groups = u16s(ext(10));
    assert!(grease(groups[1]));
    assert_eq!((groups[0], &groups[2..]), (8, &[29, 23, 24][..]));
    assert_eq!(ext(45), [1, 1], "psk_key_exchange_modes: psk_dhe_ke");
    assert_eq!(ext(43)[0], 6);
    assert!(grease(u16s(&ext(43)[1..])[0]));
    assert_eq!(&ext(43)[3..], &[3, 4, 3, 3]);
    assert_eq!(ext(0xFF01), [0], "renegotiation_info");
    assert_eq!((ext(23), ext(18), ext(35)), (&[][..], &[][..], &[][..]), "EMS, SCT, session_ticket");
    assert_eq!(ext(11), [1, 0], "ec_point_formats: uncompressed");
    assert_eq!(ext(5), [1, 0, 0, 0, 0], "status_request: OCSP");
    let schemes = u16s(&ext(13)[2..]);
    assert_eq!(schemes, [0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601]);
    let mut shares = ext(51);
    let mut entries = vector(&mut shares, 2);
    assert_eq!(u16s(take(&mut entries, 2)), [groups[1]]);
    assert_eq!(vector(&mut entries, 2), [0]);
    assert_eq!(u16s(take(&mut entries, 2)), [29]);
    assert_eq!(vector(&mut entries, 2).len(), 32);
    assert!(entries.is_empty() && shares.is_empty());
    assert!(ext(21).iter().all(|b| *b == 0));
    let (_, literal) = client_hello("127.0.0.1");
    assert!(literal.iter().all(|e| e.0 != 0), "no SNI for an IP literal (RFC 6066 §3)");
}

/// A loopback server identity and the pin a client trusts it by.
fn identity(seed: u8) -> (TlsServerConfig, [u8; 32]) {
    let key = p256_key_from_secret(&[seed; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let pin = sha256(&cert);
    (TlsServerConfig { cert_der: cert, key_x963: key }, pin)
}

#[test]
fn tls13_compressed_certificate_zlib_and_brotli_roundtrip() {
    use makepad_os_net::crypto::{ecdsa_der_from_raw, p256_sign_rfc6979, x25519, x25519_public};
    use makepad_os_net::tls13::{TlsCipherSuite, TlsHelloProfile};
    use makepad_os_net::tls13_verify::{certificate_verify_content, RecordAead, TranscriptHash};

    fn vector24(bytes: &[u8]) -> Vec<u8> {
        [&(bytes.len() as u32).to_be_bytes()[1..], bytes].concat()
    }
    fn msg(kind: u8, bytes: &[u8]) -> Vec<u8> {
        [&[kind][..], &vector24(bytes)].concat()
    }
    let (server, pin) = identity(7);
    for (profile, alg) in [(TlsHelloProfile::Safari, 1u16), (TlsHelloProfile::Chromium, 2)] {
        let mut cfg = TlsClientConfig::pinned(Some("localhost".into()), pin);
        cfg.hello_profile = profile;
        cfg.cert_compress_algs = vec![alg];
        // Exercise the public callback boundary. The browser's private callback also has exact-consumption tests.
        cfg.cert_decompressor = Some(|alg, bytes, len| {
            let coding = match alg { 1 => "deflate", 2 => "br", _ => return None };
            makepad_web_net::decode::decode_body(bytes.to_vec(), coding, len).ok()
        });
        let mut client = TlsConn::new_client(cfg, [1; 32], [2; 32], [3; 32]).unwrap();
        let mut ch = Vec::new();
        client.take_wire(&mut ch);
        let mut fields = &ch[9 + 34..];
        let session = vector(&mut fields, 1);
        let mut sh = vec![3, 3];
        sh.extend([4; 32]);
        sh.push(session.len() as u8);
        sh.extend(session);
        sh.extend([0x13, 1, 0, 0, 46, 0, 43, 0, 2, 3, 4, 0, 51, 0, 36, 0, 29, 0, 32]);
        sh.extend(x25519_public(&[5; 32]));
        let sh = msg(2, &sh);

        let suite = TlsCipherSuite::Aes128GcmSha256;
        let mut transcript = TranscriptHash::new();
        transcript.select_suite(suite);
        transcript.update(&ch[5..]);
        transcript.update(&sh);
        let shared = x25519(&[5; 32], &x25519_public(&[2; 32]));
        let early = suite.hkdf_extract(&[0; 32], &[0; 32]);
        let derived = suite.derive_secret(&early, "derived", &suite.empty_hash());
        let hs = suite.hkdf_extract(derived.as_slice(), &shared);
        let traffic = suite.derive_secret(&hs, "s hs traffic", &transcript.current_hash());
        let ee = msg(8, &[0, 0]);
        transcript.update(&ee);

        let mut entry = vector24(&server.cert_der);
        entry.extend([0, 0]);
        let body = [&[0][..], &vector24(&entry)].concat();
        let payload = if alg == 1 {
            makepad_fast_inflate::zlib_compress(&body, 6)
        } else {
            // One RFC 7932 uncompressed meta-block in a standard-window Brotli stream.
            let prefix = (((body.len() - 1) as u32 | 1 << 16) << 4).to_le_bytes();
            [&prefix[..3], body.as_slice(), &[3]].concat()
        };
        let cert = msg(25, &[&alg.to_be_bytes()[..], &(body.len() as u32).to_be_bytes()[1..], &vector24(&payload)].concat());
        transcript.update(&cert);
        let content = certificate_verify_content(transcript.current_hash().as_slice());
        let key = server.key_x963[65..].try_into().unwrap();
        let sig = ecdsa_der_from_raw(&p256_sign_rfc6979(key, &content).unwrap());
        let cv = msg(15, &[&[4, 3][..], &(sig.len() as u16).to_be_bytes(), &sig].concat());
        transcript.update(&cv);
        let fin = msg(20, suite.finished_mac(&traffic, &transcript.current_hash()).as_slice());
        let mut inner = [ee, cert, cv, fin].concat();
        inner.push(22);
        let (cipher, nonce) = RecordAead::from_secret(suite, &traffic);
        let encrypted_len = ((inner.len() + 16) as u16).to_be_bytes();
        let header = [23, 3, 3, encrypted_len[0], encrypted_len[1]];
        let mut wire = [&[22, 3, 3][..], &(sh.len() as u16).to_be_bytes(), &sh, &header].concat();
        cipher.seal(&nonce, &header, &inner, &mut wire);
        client.feed_wire(&wire).unwrap();
        assert!(client.handshake_done(), "algorithm {alg} verifies CertificateVerify and Finished over wire message 25");
    }
}

/// The signer is `makepad-web-crypto`, whose keys match the published FIPS 204 vectors.
#[test]
fn ml_dsa_certificates_and_handshake_signatures() {
    use makepad_os_net::crypto::der_tlv;
    use makepad_os_net::tls13_verify::{certificate_verify_content, verify_certificate_verify};
    use makepad_os_net::x509::{parse_cert, verify_cert_signature, SubjectPublicKey, X509Error};
    use makepad_web_crypto::*;

    let keys = [(PqKind::MlDsa44, 0x11, 0x0904), (PqKind::MlDsa65, 0x12, 0x0905), (PqKind::MlDsa87, 0x13, 0x0906)];
    let mut leaves = Vec::new();
    for (kind, oid, scheme) in keys {
        let alg = KeyAlgorithm::Pq { kind };
        let seed = ImportData::Bytes(vec![oid; 32]);
        let private = import_key(KeyFormat::RawSeed, &seed, &alg, true, KeyUsages(alg.allowed(KeyType::Private))).unwrap();
        let public = get_public_key(&private, KeyUsages(alg.allowed(KeyType::Public))).unwrap();
        let ImportData::Bytes(public) = export_key(KeyFormat::RawPublic, &public).unwrap() else { panic!() };
        let signature = |message: &[u8]| {
            let params = SignParams::MlDsa { kind, context: vec![] };
            sign(&private, &params, message, |bytes| { bytes.fill(9); Ok(()) }).unwrap()
        };
        let sequence = |parts: &[&[u8]]| der_tlv(0x30, &parts.concat());
        let bits = |bytes: &[u8]| der_tlv(3, &[&[0], bytes].concat());
        let algorithm = sequence(&[&[6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 3, oid]]);
        let name = sequence(&[]);
        let validity = sequence(&[&der_tlv(0x17, b"250101000000Z"), &der_tlv(0x17, b"350101000000Z")]);
        let spki = |key: &[u8]| sequence(&[&algorithm, &bits(key)]);
        let tbs = sequence(&[&[0xa0, 3, 2, 1, 2, 2, 1, 1], &algorithm, &name, &validity, &name, &spki(&public)]);
        let cert = sequence(&[&tbs, &algorithm, &bits(&signature(&tbs))]);
        let parsed = parse_cert(&cert).unwrap();
        assert!(verify_cert_signature(&parsed, &parsed.pub_key), "{}", kind.name());
        let short = spki(&public[1..]);
        assert_eq!(makepad_os_net::x509::parse_spki(&short).unwrap_err(), X509Error::UnsupportedKey);

        let content = certificate_verify_content(&[3; 32]);
        leaves.push((cert, scheme, signature(&content)));
    }
    for (i, (cert, scheme, signature)) in leaves.iter().enumerate() {
        let key = parse_cert(cert).unwrap().pub_key;
        let check = |key: &SubjectPublicKey, scheme, hash: u8, signature: &[u8]| {
            verify_certificate_verify(key, scheme, &[hash; 32], signature)
        };
        assert_eq!(check(&key, *scheme, 3, signature), Ok(()));
        assert_eq!(check(&key, *scheme, 4, signature), Err(TlsError::DecryptError), "another transcript");
        // The commitment hash, the response, the hint indices and the hint counts.
        for at in [0, 100, signature.len() - 20, signature.len() - 1] {
            let mut forged = signature.clone();
            forged[at] ^= 1;
            assert_eq!(check(&key, *scheme, 3, &forged), Err(TlsError::DecryptError), "byte {at}");
        }
        assert_eq!(check(&key, *scheme, 3, &signature[1..]), Err(TlsError::DecryptError));
        assert_eq!(check(&key, leaves[(i + 1) % 3].1, 3, signature), Err(TlsError::IllegalParameter), "another scheme");
    }
}

fn frame_in(s: &mut impl Read) -> io::Result<(u8, u8, u32, Vec<u8>)> {
    let mut head = [0; 9];
    s.read_exact(&mut head)?;
    let mut payload = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
    s.read_exact(&mut payload)?;
    Ok((head[3], head[4], u32::from_be_bytes(head[5..9].try_into().unwrap()), payload))
}
fn frame_out(s: &mut impl Write, kind: u8, flags: u8, id: u32, payload: &[u8]) -> io::Result<()> {
    let len = (payload.len() as u32).to_be_bytes();
    s.write_all(&[len[1], len[2], len[3], kind, flags])?;
    s.write_all(&id.to_be_bytes())?;
    s.write_all(payload)?;
    s.flush()
}

/// What an HTTP/2 server on TLS 1.3 saw of one client connection.
struct H2Seen {
    tls13: bool,
    alpn: Option<Vec<u8>>,
    settings: Vec<(u16, u32)>,
    window: u32,
    /// Stream ids and header blocks of the requests, in arrival order.
    requests: Vec<(u32, Vec<u8>)>,
}

/// Accepts one TLS 1.3 connection offering `h2`, waits until `streams` requests are open at
/// once, answers each with `200` and `stream <id>`, then sends GOAWAY and drains until the
/// client closes.
fn serve_h2(listener: &TcpListener, cfg: TlsServerConfig, streams: usize) -> io::Result<H2Seen> {
    let (tcp, _) = listener.accept()?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut tls = TlsStream::accept_alpn(tcp, cfg, &[7; 96], &[b"h2", b"http/1.1"])?;
    let mut preface = [0; 24];
    tls.read_exact(&mut preface)?;
    assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    let (kind, _, _, settings) = frame_in(&mut tls)?;
    assert_eq!(kind, 4, "SETTINGS first");
    let settings = settings.chunks(6).map(|s| (u16::from_be_bytes([s[0], s[1]]), u32::from_be_bytes(s[2..6].try_into().unwrap()))).collect();
    let (kind, _, _, window) = frame_in(&mut tls)?;
    assert_eq!(kind, 8, "then the connection WINDOW_UPDATE");
    frame_out(&mut tls, 4, 0, 0, &[])?;
    let mut requests = Vec::new();
    while requests.len() < streams {
        let (kind, flags, id, block) = frame_in(&mut tls)?;
        if kind == 1 {
            assert_eq!(flags, 5, "END_STREAM | END_HEADERS");
            requests.push((id, block));
        }
    }
    for (id, _) in &requests {
        frame_out(&mut tls, 1, 4, *id, &[0x88])?; // :status 200
        frame_out(&mut tls, 0, 1, *id, format!("stream {id}").as_bytes())?;
    }
    let last = requests.iter().map(|r| r.0).max().unwrap_or(0);
    frame_out(&mut tls, 7, 0, 0, &[last.to_be_bytes(), [0; 4]].concat())?;
    let mut sink = [0; 4096];
    while matches!(tls.read(&mut sink), Ok(1..)) {}
    let tls13 = tls.conn().version() == Some(NegotiatedVersion::Tls13);
    let alpn = tls.conn().negotiated_alpn().map(<[u8]>::to_vec);
    Ok(H2Seen { tls13, alpn, settings, window: u32::from_be_bytes(window.try_into().unwrap()), requests })
}

/// `paths` fetched at once through a pinned-certificate `TcpTransport` from a loopback HTTP/2
/// server: the bodies, what the server saw, and whether a second connection was ever made.
fn fetch_h2(seed: u8, paths: &[&str], headers: Headers) -> (Vec<Vec<u8>>, H2Seen, bool) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cfg, pin) = identity(seed);
    let transport = TcpTransport::with_tls(move |host| TlsClientConfig::pinned(Some(host.into()), pin));
    let limits = NetLimits::default();
    thread::scope(|s| {
        let server = s.spawn(|| serve_h2(&listener, cfg, paths.len()));
        let fetches: Vec<_> = paths
            .iter()
            .map(|path| {
                let req = RawHttpRequest {
                    method: "GET".into(),
                    url: Url::parse(&format!("https://127.0.0.1:{port}/{path}")).unwrap(),
                    headers: headers.clone(),
                    body: vec![],
                };
                let transport = &transport;
                let limits = &limits;
                s.spawn(move || transport.round_trip(&req, limits))
            })
            .collect();
        let bodies = fetches.into_iter().map(|f| f.join().unwrap().unwrap()).map(|r| {
            assert_eq!(r.status, 200);
            r.body
        });
        let bodies = bodies.collect();
        let seen = server.join().unwrap().unwrap();
        listener.set_nonblocking(true).unwrap();
        let second = !matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        (bodies, seen, second)
    })
}

#[test]
fn browser_stream_negotiates_tls13_and_h2_loopback() {
    let (mut bodies, seen, second) = fetch_h2(9, &["a", "b"], vec![]);
    assert!(seen.tls13, "TLS 1.3");
    assert_eq!(seen.alpn.as_deref(), Some(&b"h2"[..]), "ALPN h2");
    assert!(!second, "both requests share one connection");
    assert_eq!(seen.requests.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 3], "two streams open at once");
    bodies.sort();
    assert_eq!(bodies, [b"stream 1".to_vec(), b"stream 3".to_vec()]);
    // Safari's SETTINGS and connection window.
    assert_eq!(seen.settings, [(2, 0), (3, 100), (4, 2_097_152), (9, 1)]);
    assert_eq!(seen.window, 10_485_760 - 65_535);
}

#[test]
fn browser_stream_never_falls_back_on_bad_cert() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cfg, _) = identity(11);
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let handshake = TlsStream::accept(tcp, cfg, &[5; 96]).map(|_| ());
        (listener, handshake)
    });
    // Web PKI verification: the self-signed loopback certificate chains to no root.
    let req = RawHttpRequest { method: "GET".into(), url: Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap(), headers: vec![], body: vec![] };
    let err = TcpTransport::default().round_trip(&req, &NetLimits::default()).unwrap_err();
    let NetError::Io(err) = err else { panic!("an I/O error, not {err:?}") };
    let tls = err.get_ref().and_then(|e| e.downcast_ref::<TlsError>()).copied();
    assert!(
        matches!(tls, Some(TlsError::UnknownCa | TlsError::BadCertificate | TlsError::HostnameMismatch)),
        "a certificate error, not {err}"
    );
    let (listener, handshake) = server.join().unwrap();
    let alert = handshake.unwrap_err().get_ref().and_then(|e| e.downcast_ref::<TlsError>()).copied();
    assert!(matches!(alert, Some(TlsError::PeerAlert(42..=48))), "the client told the server why: {alert:?}");
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock),
        "no second connection: nothing retries with weaker TLS"
    );
}

/// HPACK integer with an `bits`-bit prefix (RFC 7541 §5.1).
fn hpack_int(b: &[u8], i: &mut usize, bits: u32) -> usize {
    let mask = (1 << bits) - 1;
    let mut n = b[*i] as usize & mask;
    *i += 1;
    if n == mask {
        let mut shift = 0;
        loop {
            let x = b[*i];
            *i += 1;
            n += ((x & 0x7F) as usize) << shift;
            shift += 7;
            if x & 0x80 == 0 {
                break;
            }
        }
    }
    n
}
/// The names of a header block's first four fields, which name static-table entries.
fn leading_names(block: &[u8]) -> Vec<&'static str> {
    const STATIC: [&str; 8] = ["", ":authority", ":method", ":method", ":path", ":path", ":scheme", ":scheme"];
    let (mut i, mut names) = (0, Vec::new());
    while names.len() < 4 {
        let b = block[i];
        let (index, literal) = match b {
            0x80.. => (hpack_int(block, &mut i, 7), false),
            0x40..=0x7F => (hpack_int(block, &mut i, 6), true),
            0x20..=0x3F => {
                hpack_int(block, &mut i, 5); // a table size update
                continue;
            }
            _ => (hpack_int(block, &mut i, 4), true),
        };
        assert!((1..8).contains(&index), "pseudo-header names come from the static table");
        names.push(STATIC[index]);
        if literal {
            let len = hpack_int(block, &mut i, 7);
            i += len;
        }
    }
    names
}

#[test]
fn h2_pseudo_headers_match_safari_order() {
    let (bodies, seen, _) = fetch_h2(13, &["search?q=order"], vec![("X-Test".into(), "1".into())]);
    assert_eq!(bodies, [b"stream 1".to_vec()]);
    assert_eq!(leading_names(&seen.requests[0].1), [":method", ":scheme", ":path", ":authority"]);
}

fn header<'a>(req: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn iframe_navigation_sends_sec_fetch_dest_iframe_and_samesite_none_only() {
    let page = Url::parse("https://www.example.com/article").unwrap();
    let embed = Url::parse("https://widgets.other.test/embed").unwrap();
    let mut mock = MockTransport::default();
    let mut res = RawHttpResponse::new(200, b"<html>".to_vec());
    res.headers = vec![
        ("Set-Cookie".into(), "framelax=1; Secure; SameSite=Lax".into()),
        ("Set-Cookie".into(), "framenone=1; Secure; SameSite=None".into()),
    ];
    mock.insert("GET", &embed, res);
    let mut client = FetchClient::new(mock);
    for cookie in ["lax=1; Secure; SameSite=Lax", "none=1; Secure; SameSite=None", "strict=1; Secure; SameSite=Strict"] {
        assert!(client.cookies.set_cookie(&embed, cookie));
    }
    let navigate = |destination| FetchMetadata { destination, referrer: Some(page.clone()), ..Default::default() };
    client.fetch_with_meta(FetchRequest::get(embed.clone()), navigate(RequestDestination::Iframe)).unwrap();
    let sent = client.transport.requests()[0].clone();
    for (name, value) in [
        ("sec-fetch-dest", "iframe"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-site", "cross-site"),
        ("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        ("cookie", "none=1"),
    ] {
        assert_eq!(header(&sent, name), Some(value), "iframe {name}");
    }
    assert_eq!(header(&sent, "upgrade-insecure-requests"), None);
    let stored = client.cookies.cookie_header(&embed);
    assert!(stored.contains("framenone=1"), "a cross-site iframe stores SameSite=None");
    assert!(!stored.contains("framelax"), "but not SameSite=Lax: {stored}");
    // The same cross-site navigation at top level carries the Lax cookie too.
    client.fetch_with_meta(FetchRequest::get(embed.clone()), navigate(RequestDestination::Document)).unwrap();
    let top = client.transport.requests()[1].clone();
    assert_eq!(header(&top, "sec-fetch-dest"), Some("document"));
    assert_eq!(header(&top, "cookie"), Some("lax=1; none=1; framenone=1"));
    // A frame whose parent withholds the referrer (`no-referrer`) is still not browser-initiated.
    let frame = FetchRequest::iframe_navigate(embed.clone(), page.origin());
    let meta = FetchMetadata { destination: RequestDestination::Iframe, ..Default::default() };
    client.fetch_with_meta(frame, meta).unwrap();
    let hidden = client.transport.requests()[2].clone();
    assert_eq!(header(&hidden, "sec-fetch-site"), Some("cross-site"), "never `none` for a frame");
    assert_eq!(header(&hidden, "cookie"), Some("none=1; framenone=1"), "no SameSite=Lax/Strict cookies");
}

/// One client frame (masked, short) from a WebSocket client: its opcode and payload.
fn ws_frame_in(s: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 6];
    s.read_exact(&mut head)?;
    assert_eq!(head[1] & 0x80, 0x80, "client frames are masked");
    let mut payload = vec![0; (head[1] & 0x7F) as usize];
    s.read_exact(&mut payload)?;
    payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= head[2 + i % 4]);
    Ok((head[0] & 0x0F, payload))
}

#[test]
fn wss_loopback_uses_pure_rust_tls13_http11_alpn() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cfg, pin) = identity(31);
    let server = thread::spawn(move || -> io::Result<(Option<Vec<u8>>, String, Vec<u8>, Vec<u8>)> {
        let (tcp, _) = listener.accept()?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        // The server prefers h2: it gets http/1.1 only from a client that offers nothing else.
        let mut tls = TlsStream::accept_alpn(tcp, cfg, &[9; 96], &[b"h2", b"http/1.1"])?;
        let alpn = tls.conn().negotiated_alpn().map(<[u8]>::to_vec);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0; 1];
            tls.read_exact(&mut b)?;
            head.push(b[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap_or("").to_string();
        let accept = makepad_web_net::ws::accept_key(&key);
        write!(tls, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n")?;
        let (op, text) = ws_frame_in(&mut tls)?;
        assert_eq!(op, 1, "a text frame");
        tls.write_all(&[[0x81, text.len() as u8].as_slice(), &text].concat())?;
        tls.flush()?;
        let (op, close) = ws_frame_in(&mut tls)?;
        assert_eq!(op, 8, "a close frame");
        tls.write_all(&[[0x88, close.len() as u8].as_slice(), &close].concat())?;
        tls.flush()?;
        // Drain until the client's close_notify, so the socket closes without a reset.
        let mut sink = [0; 64];
        while matches!(tls.read(&mut sink), Ok(n) if n > 0) {}
        Ok((alpn, head, text, close))
    });
    let url = Url::parse(&format!("wss://127.0.0.1:{port}/chat?room=1")).unwrap();
    let page = Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
    let mut jar = CookieJar::default();
    assert!(jar.set_cookie(&page, "__Host-sid=1; Path=/; Secure; SameSite=Strict; HttpOnly"));
    let req = WsHandshakeRequest {
        cookie: Some(jar.cookie_header_for_request(&url, &page.origin())),
        url,
        origin: Some(page.origin()),
        protocols: vec![],
        user_agent: "loopback".into(), wire_profile: WireProfile::SafariMacOs,
        random_bytes: |b| {
            b.fill(7);
            Ok(())
        },
    };
    let transport = SocketWsTransport::with_tls(move |_| TlsClientConfig::pinned(None, pin));
    let conn = WsConnection::spawn(transport, req, WsLimits::default(), None).unwrap();
    let next = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(event) = conn.try_recv() {
                return event;
            }
            assert!(Instant::now() < deadline, "a WebSocket event within 10 s");
            thread::sleep(Duration::from_millis(2));
        }
    };
    assert!(matches!(next(), WsEvent::Open { .. }), "the Upgrade completes over TLS 1.3");
    conn.send(WsMessage::Text("hello over tls13".into())).unwrap();
    assert_eq!(next(), WsEvent::Message(WsMessage::Text("hello over tls13".into())), "text round trip");
    conn.close(Some(1000), String::new());
    assert_eq!(next(), WsEvent::Closed { code: 1000, reason: String::new(), was_clean: true }, "clean close");
    let (alpn, head, text, close) = server.join().unwrap().unwrap();
    assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]), "ALPN offers http/1.1 alone, never h2");
    assert!(head.starts_with("GET /chat?room=1 HTTP/1.1\r\n") && head.contains("Upgrade: websocket\r\n"), "{head}");
    assert!(head.contains("\r\nCookie: __Host-sid=1\r\n"), "{head}");
    assert_eq!((text.as_slice(), close.as_slice()), (&b"hello over tls13"[..], &[3, 0xE8][..]), "frames the server saw");
}

/// A one-connection HTTP/3 server on IPv4 loopback answering `200` and `body` until stopped.
fn h3_server(body: &'static [u8]) -> io::Result<(u16, Arc<AtomicBool>, thread::JoinHandle<io::Result<()>>)> {
    let (cfg, _) = identity(17);
    let mut server = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0")?, cfg, Default::default(), Duration::from_secs(5))?;
    let port = server.local_addr()?.port();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = thread::spawn(move || -> io::Result<()> {
        let mut h3 = H3Connection::default();
        while !flag.load(Ordering::Relaxed) {
            server.poll()?;
            if let Some(c) = server.connection().filter(|c| c.connected()) {
                h3.start(c)?;
                h3.poll(c)?;
                while let Some(e) = h3.next_event() {
                    if let H3Event::Finished(id) = e {
                        h3.respond(c, id, 200, &vec![("content-length".into(), body.len().to_string().into())], false)?;
                        h3.data(c, id, body, true)?;
                    }
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    });
    Ok((port, stop, thread))
}

#[test]
fn h3_dial_falls_back_from_unreachable_ipv6_to_ipv4() -> io::Result<()> {
    dial_dual_stack(None)
}

#[test]
fn h3_dial_staggers_ipv4_past_silent_ipv6() -> io::Result<()> {
    let silent = UdpSocket::bind("[::1]:0")?;
    let result = dial_dual_stack(Some(silent.local_addr()?));
    silent.set_nonblocking(true)?;
    assert!(silent.recv_from(&mut [0; 1500])?.0 >= 1200, "IPv6 was attempted");
    result
}

fn dial_dual_stack(silent: Option<SocketAddr>) -> io::Result<()> {
    let (port, stop, server) = h3_server(b"over h3")?;
    let mut mock = MockTransport::default();
    let mut res = RawHttpResponse::new(200, b"over tcp".to_vec());
    res.headers = vec![("alt-svc".into(), format!("h3=\"dual.test:{port}\"; ma=60").into())];
    mock.insert("GET", &Url::parse("https://dual.test/first").unwrap(), res);
    let (_, pin) = identity(17);
    // First a silent IPv6 peer or the discard prefix (RFC 6666), then IPv4 loopback.
    let mut t = h3::AltSvcTransport::with_tls(mock, move |_| TlsClientConfig::pinned(Some("localhost".into()), pin))
        .with_resolver(move |name, port| {
            assert_eq!(name, "dual.test");
            let first = silent.unwrap_or(SocketAddr::from(([0x100, 0, 0, 0, 0, 0, 0, 1], port)));
            Ok(vec![first, SocketAddr::from(([127, 0, 0, 1], port))])
        });
    t.handshake_timeout = Duration::from_secs(2);
    let get = |path: &str| RawHttpRequest { method: "GET".into(), url: Url::parse(&format!("https://dual.test{path}")).unwrap(), headers: vec![], body: vec![] };
    let limits = NetLimits::default();
    assert_eq!(t.round_trip(&get("/first"), &limits).map_err(io::Error::other)?.body, b"over tcp");
    let start = Instant::now();
    // The mock has no route for /second: only HTTP/3 over IPv4 can answer it.
    let res = t.round_trip(&get("/second"), &limits).map_err(io::Error::other)?;
    assert_eq!((res.status, res.body.as_slice()), (200, &b"over h3"[..]), "reached over IPv4");
    let elapsed = start.elapsed();
    if silent.is_some() {
        eprintln!("QUIC IPv4 after silent IPv6 {elapsed:?}");
    }
    assert!(elapsed < Duration::from_millis(650), "did not wait half the budget: {elapsed:?}");
    assert_eq!(t.last_fallback(), None, "the alternative never fell back to TCP");
    assert!(t.alternative(&get("/").url.origin()).is_some(), "and is not marked broken");
    assert_eq!(t.inner.requests().len(), 1);
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap()
}

fn with_h2_websocket(
    enable: bool, serve: impl FnOnce(&mut TlsStream<std::net::TcpStream>) -> io::Result<()> + Send,
    client: impl FnOnce(&WsConnection, &dyn Fn() -> WsEvent),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cfg, pin) = identity(42);
    thread::scope(|scope| {
        let server = scope.spawn(move || -> io::Result<()> {
            let (tcp, _) = listener.accept()?;
            tcp.set_nodelay(true)?;
            tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut tls = TlsStream::accept_alpn(tcp, cfg, &[7; 96], &[b"h2"])?;
            assert_eq!(tls.conn().negotiated_alpn(), Some(&b"h2"[..]));
            let mut preface = [0; 24];
            tls.read_exact(&mut preface)?;
            assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
            assert_eq!(frame_in(&mut tls)?.0, 4);
            assert_eq!(frame_in(&mut tls)?.0, 8);
            frame_out(&mut tls, 4, 0, 0, if enable { &[0, 8, 0, 0, 0, 1] } else { &[] })?;
            assert_eq!(frame_in(&mut tls)?, (4, 1, 0, vec![]), "SETTINGS ACK precedes CONNECT");
            if enable {
                let (kind, flags, id, fields) = frame_in(&mut tls)?;
                assert_eq!((kind, flags, id), (1, 4, 1), "HEADERS without END_STREAM");
                assert!(!fields.is_empty());
            }
            serve(&mut tls)
        });
        let transport = SocketWsTransport::with_tls(move |_| {
            let mut cfg = TlsClientConfig::pinned(None, pin);
            cfg.alpn = vec![b"h2".to_vec()];
            cfg
        });
        let page = Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
        let url = Url::parse(&format!("wss://127.0.0.1:{port}/chat?room=1")).unwrap();
        let mut jar = CookieJar::default();
        assert!(jar.set_cookie(&page, "sid=1; Secure; SameSite=Strict; HttpOnly"));
        let cookie = jar.cookie_header_for_request(&url, &page.origin());
        assert_eq!(cookie, "sid=1");
        let req = WsHandshakeRequest {
            url, origin: Some(page.origin()), protocols: vec!["echo".into()], cookie: Some(cookie),
            user_agent: "loopback".into(), wire_profile: WireProfile::SafariMacOs,
            random_bytes: |b| { b.copy_from_slice(&[1, 2, 3, 4]); Ok(()) },
        };
        let (wake, ready) = std::sync::mpsc::sync_channel(1);
        let conn = WsConnection::spawn(transport, req, WsLimits::default(), Some(Arc::new(move || {
            let _ = wake.try_send(());
        }))).unwrap();
        client(&conn, &|| loop {
            if let Some(event) = conn.try_recv() { return event; }
            ready.recv_timeout(Duration::from_secs(5)).expect("WebSocket event");
        });
        server.join().unwrap().unwrap();
    });
}

const WS_OK: &[u8] = b"\x88\x00\x16sec-websocket-protocol\x04echo\x00\x0aset-cookie\x03a=1";

#[test]
fn h2_websocket_masks_and_resumes_after_both_windows_run_out() {
    // One byte beyond the 64 KiB boundary, with a nontrivial mask phase at the window boundary.
    const LENGTH: usize = 65_537;
    let payload: Vec<u8> = (0..LENGTH).map(|i| i as u8).collect();
    with_h2_websocket(true, |tls| {
        frame_out(tls, 1, 0, 1, &WS_OK[..3])?;
        frame_out(tls, 9, 4, 1, &WS_OK[3..])?;
        frame_out(tls, 0, 0, 1, &[0x89, 1, b'?', 0x8a, 0])?;
        let mut inbound = Vec::new();
        while inbound.len() < 7 {
            let (kind, flags, id, data) = frame_in(tls)?;
            assert_eq!((kind, flags, id), (0, 0, 1));
            inbound.extend(data);
        }
        assert_eq!(ws_frame_in(&mut inbound.as_slice())?, (10, b"?".to_vec()));
        frame_out(tls, 0, 0, 1, &[0x81, 2, b'o'])?;
        frame_out(tls, 0, 0, 1, b"k")?;
        let pong_len = inbound.len();
        while inbound.len() < pong_len + 14 + LENGTH {
            let (kind, flags, id, data) = frame_in(tls)?;
            assert_eq!((kind, flags, id), (0, 0, 1));
            assert!((1..=16_384).contains(&data.len()));
            let before = inbound.len();
            inbound.extend(data);
            if before < 65_535 {
                assert!(inbound.len() <= 65_535);
                if inbound.len() == 65_535 {
                    frame_out(tls, 8, 0, 0, &65535u32.to_be_bytes())?;
                    frame_out(tls, 8, 0, 1, &65535u32.to_be_bytes())?;
                }
            }
        }
        let masked = &inbound[pong_len..];
        assert_eq!(&masked[..2], &[0x82, 0xff]);
        assert_eq!(&masked[2..10], &(LENGTH as u64).to_be_bytes());
        let decoded: Vec<_> = masked[14..].iter().enumerate().map(|(i, b)| b ^ masked[10 + i % 4]).collect();
        assert_eq!(decoded, payload);
        frame_out(tls, 0, 0, 1, &[&[0x82, 127][..], &(LENGTH as u64).to_be_bytes()].concat())?;
        for chunk in decoded.chunks(16_384) {
            frame_out(tls, 0, 0, 1, chunk)?;
        }
        for id in [0, 1] {
            let (kind, flags, stream, delta) = frame_in(tls)?;
            assert_eq!((kind, flags, stream), (8, 0, id));
            assert!(u32::from_be_bytes(delta.try_into().unwrap()) >= 65_536);
        }
        let mut close = Vec::new();
        while close.len() < 8 {
            let (kind, flags, id, data) = frame_in(tls)?;
            assert_eq!((kind, flags, id), (0, 0, 1));
            close.extend(data);
        }
        assert_eq!(ws_frame_in(&mut close.as_slice())?, (8, vec![3, 232]));
        frame_out(tls, 0, 1, 1, &[0x88, 2, 3, 232])?;
        assert_eq!(frame_in(tls)?, (0, 1, 1, vec![]), "END_STREAM follows Close");
        Ok(())
    }, |conn, next| {
        assert_eq!(next(), WsEvent::Open { protocol: "echo".into(), extensions: String::new(), set_cookies: vec!["a=1".into()] });
        assert_eq!(next(), WsEvent::Message(WsMessage::Text("ok".into())));
        conn.send(WsMessage::Binary(payload.clone())).unwrap();
        assert_eq!(next(), WsEvent::Message(WsMessage::Binary(payload.clone())));
        assert_eq!(conn.buffered_amount(), 0);
        conn.close(Some(1000), String::new());
        assert_eq!(next(), WsEvent::Closed { code: 1000, reason: String::new(), was_clean: true });
    });
}

#[test]
fn h2_websocket_can_reply_to_close_after_peer_end_stream() {
    with_h2_websocket(true, |tls| {
        frame_out(tls, 4, 0, 0, &[0, 4, 0, 0, 0, 0])?;
        assert_eq!(frame_in(tls)?, (4, 1, 0, vec![]));
        frame_out(tls, 1, 4, 1, WS_OK)?;
        frame_out(tls, 0, 1, 1, &[0x88, 2, 3, 232])?;
        // The stream is still open in the client-to-server direction.
        frame_out(tls, 8, 0, 1, &8u32.to_be_bytes())?;
        let mut reply = Vec::new();
        loop {
            let (kind, flags, id, data) = frame_in(tls)?;
            assert_eq!((kind, id), (0, 1));
            reply.extend(data);
            if flags & 1 != 0 { break; }
        }
        assert_eq!(reply.len(), 8);
        assert_eq!(ws_frame_in(&mut reply.as_slice())?, (8, vec![3, 232]));
        Ok(())
    }, |_, next| {
        assert!(matches!(next(), WsEvent::Open { .. }));
        assert_eq!(next(), WsEvent::Closed { code: 1000, reason: String::new(), was_clean: true });
    });
}

#[test]
fn h2_websocket_requires_opt_in_and_an_accepted_protocol() {
    let rejected = |_: &WsConnection, next: &dyn Fn() -> WsEvent| {
        assert!(matches!(next(), WsEvent::Error(_)));
        assert!(matches!(next(), WsEvent::Closed { code: 1006, was_clean: false, .. }));
    };
    with_h2_websocket(false, |tls| {
        assert_eq!(tls.read(&mut [0])?, 0, "no CONNECT without peer opt-in");
        Ok(())
    }, rejected);
    for headers in [&b"\x8d"[..], b"\x88", b"\x88\x00\x16sec-websocket-protocol\x03bad"] {
        with_h2_websocket(true, |tls| {
            frame_out(tls, 1, 4, 1, headers)?;
            assert_eq!(frame_in(tls)?, (3, 0, 1, 8u32.to_be_bytes().to_vec()), "cancel rejected stream");
            Ok(())
        }, rejected);
    }
}

#[test]
fn h2_websocket_reset_or_end_without_close_is_abnormal() {
    for reset in [false, true] {
        with_h2_websocket(true, |tls| {
            frame_out(tls, 1, 4, 1, WS_OK)?;
            // Wait for the client's message, guaranteeing that CONNECT succeeded.
            let mut input = Vec::new();
            while input.len() < 7 {
                let (kind, _, _, data) = frame_in(tls)?;
                assert_eq!(kind, 0);
                input.extend(data);
            }
            if reset {
                frame_out(tls, 3, 0, 1, &8u32.to_be_bytes())?;
                assert_eq!(tls.read(&mut [0])?, 0, "do not reset a reset stream");
            } else {
                frame_out(tls, 0, 1, 1, &[])?;
                assert_eq!(frame_in(tls)?.0, 3);
            }
            Ok(())
        }, |conn, next| {
            assert!(matches!(next(), WsEvent::Open { .. }));
            conn.send(WsMessage::Binary(vec![9])).unwrap();
            assert!(matches!(next(), WsEvent::Error(_)));
            assert!(matches!(next(), WsEvent::Closed { code: 1006, was_clean: false, .. }));
        });
    }
}
