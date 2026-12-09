//! Browser request profiles measured at a TLS loopback peer and a mock HTTP transport.
#![forbid(unsafe_code)]
use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{NegotiatedVersion, TlsClientConfig, TlsServerConfig, TlsStream};
use makepad_web_net::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

fn frame(stream: &mut impl Read) -> (u8, u8, u32, Vec<u8>) {
    let mut h = [0; 9];
    stream.read_exact(&mut h).unwrap();
    let mut payload = vec![0; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
    stream.read_exact(&mut payload).unwrap();
    (h[3], h[4], u32::from_be_bytes(h[5..].try_into().unwrap()), payload)
}

struct FirstRequest {
    settings: Vec<(u16, u32)>,
    window: u32,
    flags: u8,
    block: Vec<u8>,
}

fn first_request(profile: H2Profile, headers: Headers) -> FirstRequest {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let pin = sha256(&cert);
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let cfg = TlsServerConfig { cert_der: cert, key_x963: key };
        let mut tls = TlsStream::accept_alpn(tcp, cfg, &[5; 96], &[b"h2"]).unwrap();
        assert_eq!(tls.conn().version(), Some(NegotiatedVersion::Tls13));
        assert_eq!(tls.conn().negotiated_alpn(), Some(&b"h2"[..]));
        let mut preface = [0; 24];
        tls.read_exact(&mut preface).unwrap();
        assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        let (kind, flags, id, settings) = frame(&mut tls);
        assert_eq!((kind, flags, id), (4, 0, 0));
        assert_eq!(settings.len() % 6, 0);
        let settings = settings.chunks_exact(6).map(|p| (
            u16::from_be_bytes(p[..2].try_into().unwrap()),
            u32::from_be_bytes(p[2..].try_into().unwrap()),
        )).collect();
        let (kind, flags, id, window) = frame(&mut tls);
        assert_eq!((kind, flags, id), (8, 0, 0));
        let window = u32::from_be_bytes(window.try_into().unwrap());
        // The server has sent no HTTP/2 bytes. A client waiting for SETTINGS times out here.
        let (kind, flags, id, mut block) = frame(&mut tls);
        assert_eq!((kind, id, flags & 1), (1, 1, 1));
        assert!(block.len() <= 16_384);
        let mut end_headers = flags & 4 != 0;
        while !end_headers {
            let (kind, flags, id, chunk) = frame(&mut tls);
            assert_eq!((kind, id, flags & !4), (9, 1, 0));
            assert!(chunk.len() <= 16_384);
            block.extend(chunk);
            end_headers = flags & 4 != 0;
        }
        // Server preface, SETTINGS ACK, final HEADERS (:status 200).
        tls.write_all(&[0,0,0,4,0,0,0,0,0, 0,0,0,4,1,0,0,0,0, 0,0,1,1,5,0,0,0,1,0x88]).unwrap();
        tls.flush().unwrap();
        assert_eq!(frame(&mut tls), (4, 1, 0, vec![]));
        FirstRequest { settings, window, flags, block }
    });
    let transport = TcpTransport::with_tls(move |_| TlsClientConfig::pinned(None, pin))
        .with_h2_profile(profile);
    let request = RawHttpRequest {
        method: "GET".into(), url: Url::parse(&format!("https://{addr}/")).unwrap(),
        headers, body: vec![],
    };
    let response = transport.round_trip(&request, &NetLimits::default());
    let seen = server.join().unwrap();
    assert_eq!(response.unwrap().status, 200);
    seen
}

#[test]
fn h2_pipelines_first_request_without_waiting_for_server_settings() {
    assert_eq!(first_request(H2Profile::Safari, vec![]).flags, 5);
}

#[test]
fn h2_safari_and_chromium_settings_and_pseudo_header_order() {
    let safari = first_request(H2Profile::Safari, vec![]);
    assert_eq!(safari.settings, [(2, 0), (3, 100), (4, 2_097_152), (9, 1)]);
    assert_eq!((safari.window, safari.flags), (10_420_225, 5));
    // Indexed GET, https, /, then literal with static name :authority.
    assert_eq!(&safari.block[..4], &[0x82, 0x87, 0x84, 0x41]);
    let chromium = first_request(H2Profile::Chromium,
        vec![("Priority".into(), "u=2, i".into()), ("X-Large".into(), "Z".repeat(32_768))]);
    assert_eq!(chromium.settings, [(1, 65_536), (2, 0), (4, 6_291_456), (6, 262_144)]);
    assert_eq!((chromium.window, chromium.flags), (15_663_105, 0x21));
    let (priority, block) = chromium.block.split_at(5);
    assert_eq!(priority, [0x80, 0, 0, 0, 182]);
    assert_eq!(&block[..2], &[0x82, 0x41]);
    // The short authority string length fits the seven-bit HPACK prefix.
    let after_authority = 3 + usize::from(block[2] & 0x7f);
    assert_eq!(&block[after_authority..after_authority + 2], &[0x87, 0x84]);
}

fn pairs(fields: &[(&str, &str)]) -> Headers {
    fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn chromium_profile_emits_client_hints_zstd_priority_and_canonical_order() {
    use RequestDestination::*;
    let page = Url::parse("https://wire.test/").unwrap();
    let plain = Url::parse("http://wire.test/").unwrap();
    let other = Url::parse("https://other.test/").unwrap();
    let lang = ("Accept-Language", SAFARI_ACCEPT_LANGUAGE);
    let ua = ("User-Agent", CHROMIUM_USER_AGENT);
    let brand = ("Sec-CH-UA", r#""Not.A/Brand";v="24", "Chromium";v="158""#);
    let platform = ("Sec-CH-UA-Platform", r#""macOS""#);
    let mobile = ("Sec-CH-UA-Mobile", "?0");
    let site = ("Sec-Fetch-Site", "same-origin");
    let origin = ("Origin", "https://wire.test");
    let referer = ("Referer", "https://wire.test/");
    let encoding = ("Accept-Encoding", "gzip, deflate, br, zstd");

    let mut mock = MockTransport::default();
    for method in ["POST", "GET"] {
        mock.insert(method, &page, RawHttpResponse::new(200, vec![]));
    }
    mock.insert("GET", &plain, RawHttpResponse::new(200, vec![]));
    let mut cors = RawHttpResponse::new(200, vec![]);
    cors.headers = pairs(&[("Access-Control-Allow-Origin", "*"), ("Access-Control-Allow-Headers", "x-token")]);
    mock.insert("GET", &other, cors.clone());
    mock.insert("OPTIONS", &other, cors);
    let mut client = FetchClient::new(mock);
    client.profile = ClientProfile::chromium_macos(158);
    assert!(client.cookies.set_cookie(&page, "sid=jar; Secure"));
    let mut doc = FetchRequest::get(page.clone());
    doc.method = "POST".into();
    doc.headers = pairs(&[("cookie", "sid=author"), ("Content-Type", "text/plain")]);
    let meta = FetchMetadata { destination: Document, user_activated: true, referrer: Some(page.clone()), ..Default::default() };
    client.fetch_with_meta(doc.clone(), meta.clone()).unwrap();
    let last = |c: &FetchClient<MockTransport>| c.transport.requests().last().unwrap().headers.clone();
    assert_eq!(last(&client), pairs(&[
        ("Content-Type", "text/plain"), origin, brand, mobile, platform, ("Upgrade-Insecure-Requests", "1"), ua,
        ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7"),
        lang, site, ("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-User", "?1"), ("Sec-Fetch-Dest", "document"),
        referer, encoding, ("Cookie", "sid=author"), ("Priority", "u=0, i"),
    ]));
    for (destination, token, accept, priority) in [
        (Style, "style", "text/css,*/*;q=0.1", "u=0"),
        (Script, "script", "*/*", "u=1"),
        (Font, "font", "*/*", "u=2"),
        (Image, "image", "image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8", "u=2, i"),
        (Empty, "empty", "*/*", "u=1, i"),
    ] {
        let req = FetchRequest::no_cors(page.clone(), page.origin());
        client.fetch_with_meta(req, FetchMetadata { destination, referrer: Some(page.clone()), ..Default::default() }).unwrap();
        assert_eq!(last(&client), pairs(&[
            platform, ua, brand, mobile, ("Accept", accept), lang, site, ("Sec-Fetch-Mode", "no-cors"),
            ("Sec-Fetch-Dest", token), referer, encoding, ("Cookie", "sid=jar"), ("Priority", priority),
        ]), "{token}");
    }
    let mut uncredentialed = FetchRequest::get(plain.clone());
    uncredentialed.credentials = CredentialsMode::Omit;
    uncredentialed.headers = pairs(&[("priority", "u=6"), ("Cookie", "sid=author"), ("Cookie2", "old"), ("Accept", "text/plain")]);
    client.fetch(uncredentialed).unwrap();
    assert_eq!(last(&client), pairs(&[
        ("Upgrade-Insecure-Requests", "1"), ua, ("Accept", "text/plain"), lang,
        ("Accept-Encoding", "gzip, deflate"), ("Priority", "u=6"),
    ]));
    let mut req = FetchRequest::cors(other, page.origin());
    req.headers = pairs(&[("X-Token", "one")]);
    client.fetch(req).unwrap();
    let all = client.transport.requests();
    let preflight = &all[all.len() - 2];
    assert_eq!(preflight.method, "OPTIONS");
    assert_eq!(preflight.headers, pairs(&[
        origin, ("Access-Control-Request-Method", "GET"), ("Access-Control-Request-Headers", "x-token"),
        ua, ("Accept", "*/*"), lang, ("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "cors"),
        ("Sec-Fetch-Dest", "empty"), encoding, ("Priority", "u=1, i"),
    ]));
    assert_eq!(last(&client), pairs(&[
        ("X-Token", "one"), origin, platform, ua, brand, mobile, ("Accept", "*/*"), lang,
        ("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "cors"), ("Sec-Fetch-Dest", "empty"),
        encoding, ("Priority", "u=1, i"),
    ]));

    client.profile = ClientProfile::safari_macos();
    doc.headers.extend(pairs(&[
        ("pRIority", "u=5"), ("range", "bytes=0-9"), ("accept", "text/plain"),
        ("USER-AGENT", "Custom"), ("accept-language", "nl"),
    ]));
    client.fetch_with_meta(doc, meta).unwrap();
    assert_eq!(last(&client), pairs(&[
        ("Content-Type", "text/plain"), ("range", "bytes=0-9"), ("Sec-Fetch-Dest", "document"),
        ("User-Agent", "Custom"), ("Accept", "text/plain"), origin, referer, site,
        ("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-User", "?1"), ("Accept-Language", "nl"),
        ("Priority", "u=5"), ("Accept-Encoding", "identity"), ("Cookie", "sid=author"),
    ]));
    client.fetch(FetchRequest::get(plain)).unwrap();
    assert_eq!(last(&client), pairs(&[
        ("User-Agent", SAFARI_USER_AGENT), ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        ("Upgrade-Insecure-Requests", "1"), lang, ("Priority", "u=0, i"), ("Accept-Encoding", "gzip, deflate"),
    ]));
}
