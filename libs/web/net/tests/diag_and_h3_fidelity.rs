#![forbid(unsafe_code)]

use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{TlsClientConfig, TlsServerConfig, TlsStream};
use makepad_web_net::quic::{crypto, wire, Connection, TransportParams};
use makepad_web_net::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

// Hold the gate across the default-state assertion and capture in this test binary.
fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    static TEST_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
    assert!(!diag::diag_enabled(), "diagnostics default to off between captures");
    let result = diag::capture_diag(f);
    assert!(!diag::diag_enabled(), "capture restores the previous setting");
    result
}

#[test]
fn diag_disabled_by_default_emits_nothing() {
    let url = Url::parse("https://site.test/").unwrap();
    let mut mock = MockTransport::default();
    mock.insert("GET", &url, RawHttpResponse::new(200, b"ok"));
    let (_, lines) = capture(|| {
        diag::set_diag_enabled(false);
        assert!(!diag::diag_enabled());
        diag::emit(format_args!("disabled diagnostic"));
        assert_eq!(FetchClient::new(mock).fetch(FetchRequest::get(url)).unwrap().status, 200);
    });
    assert!(lines.is_empty(), "{lines:?}");
}

#[test]
fn diag_sanitize_url_and_cookie_names_never_leak_secrets() {
    let raw = "https://user:password@www.google.com/search?q=secret&sxsrf=TOKEN123#fragment";
    assert_eq!(diag::sanitize_url_str(raw), "https://www.google.com/search?qlen=23");
    assert_eq!(diag::sanitize_url_str("https://user:password@invalid:port/path?q=secret#fragment"),
        "https://invalid:port/path?qlen=8");
    assert_eq!(diag::sanitize_url_str("data:text/plain,secret"), "data:17B");
    assert_eq!(diag::sanitize_url_str("blob:secret"), "blob:6B");
    assert_eq!(diag::sanitize_url_str("about:blank?secret"), "about:blank");
    let cookies = "NID=SUPERSECRET; AEC=ANOTHERSECRET; __Host-GAPS=VAL";
    assert_eq!(diag::cookie_names_only(cookies), "NID,AEC,__Host-GAPS");
    let scrub = |s| diag::sanitize_diag_text(s, 200);
    let prefix = "TypeError: Cannot read properties of undefined (reading 'x')";
    let result = diag::sanitize_diag_text(&format!("{prefix} [https://www.google.com/search?q=secret&sxsrf=TOKEN123:42]"), 200);
    assert_eq!(result, format!("{prefix} [https://www.google.com/search?qlen=26]"));
    assert_eq!(scrub("?q=secret&sxsrf=TOKEN123#fragment"), "?qlen=23");
    assert_eq!(scrub(cookies), "NID=<redacted>; AEC=<redacted>; __Host-GAPS=<redacted>");
    assert_eq!(scrub("x=\"quoted secret\""), "x=<redacted>");
    assert_eq!(scrub("SyntaxError: Unexpected token '?'"), "SyntaxError: Unexpected token '?'");
    assert_eq!(scrub("a == b || a === b || x => x?.y ?? (a ? b : c)"), "a == b || a === b || x => x?.y ?? (a ? b : c)");
    assert_eq!(scrub("one\r\n\t\u{85}two"), "one   two");
    assert_eq!(diag::sanitize_diag_text("éλ🦀abcd", 5), "éλ...");
    let (_, lines) = capture(|| diag::emit(format_args!("a\nb\r{}", "λ".repeat(350))));
    let text = lines[0].strip_prefix("[browser:diag] ").unwrap();
    assert!(text.starts_with("a b "));
    assert_eq!(text.chars().count(), 320);
}

#[test]
fn diag_set_cookie_outcomes_accepted_and_rejected() {
    use CookieRejectReason::*;
    let url = Url::parse("https://www.site.com/path").unwrap();
    let fields = [
        ("ok=SECRET; Secure; HttpOnly; SameSite=None; Partitioned; Path=/", None),
        ("bad=SECRET; SameSite=None", Some(SameSiteNoneWithoutSecure)),
        ("__Host-id=SECRET; Secure; Domain=site.com; Path=/", Some(HostPrefixViolation)),
        ("psl=SECRET; Domain=com", Some(PublicSuffixDomain)),
        ("gone=SECRET; Max-Age=0", None),
    ];
    let mut jar = CookieJar::default();
    let mut response = RawHttpResponse::new(200, vec![]);
    for (field, reason) in fields {
        let o = jar.set_from_response_detailed(&url, field, true);
        assert_eq!((o.accepted, o.rejected), (reason.is_none(), reason), "{o:?}");
        if o.name == "ok" {
            assert_eq!(o.domain, "www.site.com");
            assert_eq!(o.path, "/");
            assert_eq!(o.same_site, SameSite::None);
            assert!(o.host_only && o.partitioned && o.secure && o.http_only);
        }
        assert_eq!(o.expired, o.name == "gone");
        response.headers.push(("Set-Cookie".into(), field.into()));
    }
    let mut mock = MockTransport::default();
    mock.insert("GET", &url, response);
    let (_, lines) = capture(|| {
        let mut client = FetchClient::new(mock);
        client.fetch(FetchRequest::get(url.clone())).unwrap();
        let mut omit = FetchRequest::get(url);
        omit.credentials = CredentialsMode::Omit;
        client.fetch(omit).unwrap();
    });
    let text = lines.join("\n");
    for token in ["http=1 part=1 -> OK", "REJECT(SameSiteNoneWithoutSecure)", "REJECT(HostPrefixViolation)",
        "REJECT(PublicSuffixDomain)", "-> EXPIRED", "count=5 reason=credentials_omitted"] {
        assert!(text.contains(token), "{token} in {text}");
    }
    assert!(!text.contains("SECRET"));
}

fn h1_redirect() -> Vec<String> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut reader = BufReader::new(socket);
            for response in [
                "HTTP/1.1 302 Found\r\nLocation: /final?q=SECRET\r\nSet-Cookie: sid=SECRET; Path=/\r\nSet-Cookie: =NAMELESS_SECRET_VAL=more; Path=/\r\nAlt-Svc: h3=\":443\"; ma=300\r\n",
                "HTTP/1.1 200 OK\r\n",
            ] {
                let mut line = String::new();
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                }
                write!(reader.get_mut(), "{response}Content-Length: 0\r\n\r\n").unwrap();
            }
        });
        let (_, lines) = capture(|| {
            let url = Url::parse(&format!("{base}/first")).unwrap();
            let mut client = FetchClient::new(TcpTransport::default());
            assert_eq!(client.fetch(FetchRequest::get(url)).unwrap().status, 200);
        });
        server.join().unwrap();
        lines
    })
}

fn h2_requests(cases: &[(&str, &str, u16, &[u8])]) -> Vec<String> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let pin = sha256(&cert);
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let cfg = TlsServerConfig { cert_der: cert, key_x963: key };
            let mut tls = TlsStream::accept_alpn(socket, cfg, &[7; 96], &[b"h2"]).unwrap();
            let mut preface = [0; 24];
            tls.read_exact(&mut preface).unwrap();
            assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
            tls.write_all(&[0,0,0,4,0,0,0,0,0]).unwrap();
            for (i, &(_, _, _, block)) in cases.iter().enumerate() {
                let id = 2 * i as u32 + 1;
                loop {
                    let mut head = [0; 9];
                    tls.read_exact(&mut head).unwrap();
                    let n = u32::from_be_bytes([0,head[0],head[1],head[2]]) as usize;
                    tls.read_exact(&mut vec![0; n]).unwrap();
                    if head[3] == 1 {
                        assert_eq!(&head[5..], &id.to_be_bytes());
                        break;
                    }
                }
                tls.write_all(&[0,0,block.len() as u8,1,5,0,0,0,id as u8]).unwrap();
                tls.write_all(block).unwrap();
                tls.flush().unwrap();
            }
        });
        let (_, lines) = capture(|| {
            let transport = TcpTransport::with_tls(move |_| TlsClientConfig::pinned(Some("localhost".into()), pin));
            let mut client = FetchClient::new(transport);
            for &(method, path, status, _) in cases {
                let url = Url::parse(&format!("https://localhost:{port}/{path}")).unwrap();
                let mut req = FetchRequest::get(url);
                req.method = method.into();
                let res = client.fetch(req).unwrap();
                assert_eq!(res.status, status);
                assert!(res.body.is_empty());
            }
        });
        server.join().unwrap();
        lines
    })
}

#[test]
fn diag_loopback_h1_and_h2_reuse_conn_id_and_nav_headers() {
    let h1 = h1_redirect();
    let h2 = h2_requests(&[("GET", "first", 200, &[0x88]), ("GET", "second", 200, &[0x88])]);
    for (lines, proto, tls) in [(&h1, "http/1.1", "none/none"), (&h2, "h2", "TLS1.3/TLS_")] {
        let hops: Vec<_> = lines.iter().filter(|l| l.contains(" net dest=")).collect();
        assert_eq!(hops.len(), 2, "{lines:?}");
        let id = hops[0].split_once("conn=new#").unwrap().1.split_whitespace().next().unwrap();
        assert_ne!(id, "0");
        assert!(hops[1].contains(&format!("conn=reused#{id} ")), "{hops:?}");
        assert!(hops.iter().all(|l| l.contains(&format!("proto={proto}")) && l.contains(&format!("tls={tls}"))));
    }
    let text = h1.join("\n");
    for token in ["status=302", " loc=http://", "/final?qlen=8", "alt-svc=h3=\":443\"; ma=300", "prio=u=0, i", "mode=navigate dest=document", "cookies=[sid]"] {
        assert!(text.contains(token), "{token} in {text}");
    }
    assert!(!text.contains("SECRET"), "{text}");
}

#[test]
fn quic_client_hello_remains_tls13_only() {
    let mut conn = Connection::client(TlsClientConfig::webpki("site.test"), TransportParams::browser()).unwrap();
    let packet = conn.transmit(0).unwrap().unwrap();
    let header = wire::Header::parse(&packet, 0).unwrap();
    let (_, _, plain) = crypto::initial_keys(header.dcid).0.open(&packet[..header.packet_len], header.pn_offset, 0).unwrap();
    let mut payload = plain.as_slice();
    let hello = loop {
        if let wire::Frame::Crypto { offset: 0, data } = wire::Frame::decode(&mut payload).unwrap() { break data; }
    };
    assert_eq!(hello[0], 1);
    let mut data = &hello[38..]; // Skip the handshake header, legacy version, and random.
    fn vector<'a>(b: &mut &'a [u8], width: usize) -> &'a [u8] {
        let len = wire::take(b, width).unwrap().iter().fold(0usize, |n, &v| (n << 8) | usize::from(v));
        wire::take(b, len).unwrap()
    }
    for width in [1, 2, 1] { vector(&mut data, width); }
    let mut extensions = vector(&mut data, 2);
    while !extensions.is_empty() {
        let id = wire::take(&mut extensions, 2).unwrap();
        let ext = vector(&mut extensions, 2);
        if id == [0, 43] {
            assert_eq!(ext.len(), 5);
            assert_eq!(ext, &[4, ext[1], ext[1], 3, 4]);
            assert_eq!(ext[1] & 15, 10);
            return;
        }
    }
    panic!("QUIC ClientHello omitted supported_versions");
}

#[test]
fn h1_and_h2_204_zero_content_length_and_304_nonzero_content_length() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            for (status, length) in [("204 No Content", 0), ("304 Not Modified", 42)] {
                let (socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                }
                write!(reader.get_mut(), "HTTP/1.1 {status}\r\nContent-Length: {length}\r\n\r\n").unwrap();
            }
        });
        capture(|| {
            let mut client = FetchClient::new(TcpTransport::default());
            for (path, status) in [("gen_204", 204), ("cached", 304)] {
                let url = Url::parse(&format!("http://{addr}/{path}")).unwrap();
                let res = client.fetch(FetchRequest::get(url)).unwrap();
                assert_eq!(res.status, status);
                assert!(res.body.is_empty());
            }
        });
        server.join().unwrap();
    });
    // Indexed :status, followed by a literal value for static field 28 (content-length).
    h2_requests(&[
        ("POST", "gen_204", 204, b"\x89\x0f\x0d\x010"),
        ("GET", "cached", 304, b"\x8b\x0f\x0d\x0242"),
    ]);
}
