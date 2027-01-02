//! Browser request profiles measured at a TLS loopback peer and a mock HTTP transport.
#![forbid(unsafe_code)]
use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{NegotiatedVersion, TlsClientConfig, TlsServerConfig, TlsStream, GROUP_X25519MLKEM768};
use makepad_web_net::fetch::CacheMode;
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
        assert_eq!(tls.conn().negotiated_group(), Some(match profile {
            H2Profile::Chromium => GROUP_X25519MLKEM768,
            H2Profile::Safari => 0x001d,
        }));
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
        vec![("Priority".into(), "u=2, i".into()), ("X-Large".into(), "Z".repeat(32_768).into())]);
    assert_eq!(chromium.settings, [(1, 65_536), (2, 0), (4, 6_291_456), (6, 262_144)]);
    assert_eq!((chromium.window, chromium.flags), (15_663_105, 0x21));
    let (priority, block) = chromium.block.split_at(5);
    assert_eq!(priority, [0x80, 0, 0, 0, 182]);
    assert_eq!(&block[..2], &[0x82, 0x41]);
    // The short authority string length fits the seven-bit HPACK prefix.
    let after_authority = 3 + usize::from(block[2] & 0x7f);
    assert_eq!(&block[after_authority..after_authority + 2], &[0x87, 0x84]);
    // A field for each cookie, indexed; Safari sends them whole, never indexed.
    let cookies = || pairs(&[("Cookie", "a=1; b=2;c=3")]);
    let chromium = first_request(H2Profile::Chromium, cookies()).block;
    assert!(chromium.ends_with(b"\x60\x82\x1c\x01\x60\x03b=2\x60\x03c=3"), "{chromium:x?}");
    let safari = first_request(H2Profile::Safari, cookies()).block;
    assert!(safari[safari.len() - 12..].starts_with(&[0x1f, 0x11]), "{safari:x?}");
}

fn pairs(fields: &[(&str, &str)]) -> Headers {
    fields.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
}

#[test]
fn chromium_profile_emits_client_hints_zstd_priority_and_canonical_order() {
    use RequestDestination::*;
    let page = Url::parse("https://wire.test/").unwrap();
    let plain = Url::parse("http://wire.test/").unwrap();
    let other = Url::parse("https://other.test/").unwrap();
    let lang = ("Accept-Language", SAFARI_ACCEPT_LANGUAGE);
    let ua = ("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36");
    let brand = ("sec-ch-ua", r#""Chromium";v="158", "Not.A/Brand";v="24", "Google Chrome";v="158""#);
    let platform = ("sec-ch-ua-platform", r#""macOS""#);
    let mobile = ("sec-ch-ua-mobile", "?0");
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
        brand, mobile, platform, ("Upgrade-Insecure-Requests", "1"), ("Content-Type", "text/plain"), ua, origin,
        ("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7"),
        site, ("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-User", "?1"), ("Sec-Fetch-Dest", "document"),
        referer, encoding, lang, ("Cookie", "sid=author"), ("Priority", "u=0, i"),
    ]));
    let identity = ("Accept-Encoding", "identity");
    for (destination, token, accept, priority) in [
        (Style, "style", "text/css,*/*;q=0.1", "u=0"),
        (Script, "script", "*/*", "u=1"),
        (Font, "font", "*/*", "u=0"),
        (Image, "image", "image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8", "i"),
        (Empty, "empty", "*/*", "u=1, i"),
        (Json, "json", "application/json,*/*;q=0.5", "u=1"),
        (Worker, "worker", "*/*", "u=1"),
        (ServiceWorker, "serviceworker", "*/*", "u=1"),
        (Video, "video", "*/*", "i"),
        (CompressionDictionary, "compression-dictionary", "*/*", "u=4, i"),
    ] {
        let encoding = if destination == Video { identity } else { encoding };
        let req = FetchRequest::no_cors(page.clone(), page.origin());
        client.fetch_with_meta(req, FetchMetadata { destination, referrer: Some(page.clone()), ..Default::default() }).unwrap();
        assert_eq!(last(&client), pairs(&[
            platform, ua, brand, mobile, ("Accept", accept), site, ("Sec-Fetch-Mode", "no-cors"),
            ("Sec-Fetch-Dest", token), referer, encoding, lang, ("Cookie", "sid=jar"), ("Priority", priority),
        ]), "{token}");
    }
    let mut uncredentialed = FetchRequest::get(plain.clone());
    uncredentialed.credentials = CredentialsMode::Omit;
    uncredentialed.headers = pairs(&[("priority", "u=6"), ("Cookie", "sid=author"), ("Cookie2", "old"), ("Accept", "text/plain")]);
    client.fetch(uncredentialed).unwrap();
    assert_eq!(last(&client), pairs(&[
        ("Upgrade-Insecure-Requests", "1"), ua, ("Accept", "text/plain"),
        ("Accept-Encoding", "gzip, deflate"), lang, ("Priority", "u=6"),
    ]));
    let mut req = FetchRequest::cors(other, page.origin());
    req.headers = pairs(&[("X-Token", "one")]);
    client.fetch(req).unwrap();
    let all = client.transport.requests();
    let preflight = &all[all.len() - 2];
    assert_eq!(preflight.method, "OPTIONS");
    assert_eq!(preflight.headers, pairs(&[
        ("Accept", "*/*"), ("Access-Control-Request-Method", "GET"), ("Access-Control-Request-Headers", "x-token"),
        origin, ua, ("Sec-Fetch-Mode", "cors"), ("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Dest", "empty"),
        encoding, lang, ("Priority", "u=1, i"),
    ]));
    assert_eq!(last(&client), pairs(&[
        platform, ua, brand, ("X-Token", "one"), mobile, ("Accept", "*/*"), origin,
        ("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "cors"), ("Sec-Fetch-Dest", "empty"),
        encoding, lang, ("Priority", "u=1, i"),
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

#[test]
fn chromium_accept_ch_is_origin_bound_replaced_and_cleared() {
    let url = |path: &str| Url::parse(&format!("https://wire.test/{path}")).unwrap();
    let plain = Url::parse("http://wire.test/").unwrap();
    let loopback = Url::parse("http://localhost/").unwrap();
    let port = Url::parse("https://wire.test:8443/").unwrap();
    let mut mock = MockTransport::default();
    let grant = [
        ("ACCEPT-ch", "sec-ch-ua-bitness,SEC-CH-UA-ARCH, Sec-CH-UA-Model, Sec-CH-UA-WoW64, unknown:v/1"),
        ("Accept-CH", "Sec-CH-UA-Platform-Version, Sec-CH-UA-Full-Version-List, Sec-CH-UA-Arch, Sec-CH-UA-Full-Version, Sec-CH-UA-Form-Factors"),
    ];
    for (target, fields) in [
        (url("grant"), &grant[..]),
        (url("next"), &[]),
        (url("bad"), &[("Accept-CH", "Sec-CH-UA-Arch, \"Sec-CH-UA-Model\"")][..]),
        (url("replace"), &[("Accept-CH", "Sec-CH-UA-Arch")][..]),
        (url("empty"), &[("Accept-CH", " \t")][..]),
        (url("clear"), &[("Clear-Site-Data", r#""storage", "clientHints""#)][..]),
        (plain.clone(), &grant[..]),
        (loopback.clone(), &grant[..]),
        (port.clone(), &[]),
    ] {
        let mut response = RawHttpResponse::new(200, []);
        response.headers = pairs(fields);
        response.headers.push(("Cache-Control".into(), "no-store".into()));
        mock.insert("GET", &target, response);
    }
    let mut redirect = RawHttpResponse::new(302, []);
    redirect.headers = pairs(&[("Location", "https://wire.test:8443/")]);
    mock.insert("GET", &url("redirect"), redirect);

    let profile = ClientProfile::chromium_macos(158);
    let ua = profile.ua_client_hints.as_ref().unwrap();
    assert_eq!(ua.ua_brands(), [("Chromium", "158"), ("Not.A/Brand", "24"), ("Google Chrome", "158")]);
    assert_eq!(ua.ua_full_version_list()[0].1, ua.ua_full_version);
    assert!(!ua.ua_mobile && !ua.ua_wow64);
    let client = SharedFetchClient::with_cookies_and_profile(mock, NetLimits::default(), Default::default(), profile);
    let hints = |req: FetchRequest| {
        let meta = FetchMetadata::default_for(&req);
        let detail = client.fetch_with_meta_detailed(req, meta).unwrap();
        detail.request_headers.into_iter().filter(|(k, _)| k.starts_with("sec-ch-ua")).collect::<Headers>()
    };
    let nav = |path| hints(FetchRequest::get(url(path)));
    let all = pairs(&[
        ("sec-ch-ua", r#""Chromium";v="158", "Not.A/Brand";v="24", "Google Chrome";v="158""#),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-full-version", r#""158.0.8127.108""#),
        ("sec-ch-ua-arch", r#""arm""#),
        ("sec-ch-ua-platform", r#""macOS""#),
        ("sec-ch-ua-platform-version", r#""15.3.0""#),
        ("sec-ch-ua-model", r#""""#),
        ("sec-ch-ua-bitness", r#""64""#),
        ("sec-ch-ua-wow64", "?0"),
        ("sec-ch-ua-full-version-list", r#""Chromium";v="158.0.8127.108", "Not.A/Brand";v="24.0.0.0", "Google Chrome";v="158.0.8127.108""#),
        ("sec-ch-ua-form-factors", r#""Desktop""#),
    ]);
    let low: Headers = [0, 1, 4].map(|i| all[i].clone()).into();
    assert_eq!(nav("grant"), low);
    assert_eq!(nav("next"), all);
    assert_eq!(hints(FetchRequest::get(port.clone())), low, "different port");
    assert_eq!(nav("redirect"), low, "redirect crossed origins");
    assert_eq!(hints(FetchRequest::no_cors(url("next"), port.origin())).len(), 3, "cross-origin initiator");
    // A subresource lists them in the order of Chromium's header map.
    let mapped = hints(FetchRequest::no_cors(url("next"), url("grant").origin()));
    assert_eq!(mapped.iter().map(|(k, _)| &k["sec-ch-ua".len()..]).collect::<Vec<_>>(), [
        "-full-version-list", "-platform", "", "-bitness", "-model", "-mobile", "-form-factors", "-wow64",
        "-arch", "-full-version", "-platform-version",
    ]);
    assert!(mapped.iter().all(|field| all.contains(field)));
    assert!(hints(FetchRequest::get(plain.clone())).is_empty());
    assert!(hints(FetchRequest::get(plain)).is_empty());
    assert_eq!(hints(FetchRequest::get(loopback.clone())), low, "a trustworthy origin without TLS");
    assert_eq!(hints(FetchRequest::get(loopback)), all);
    assert_eq!(nav("bad"), all);
    assert_eq!(nav("replace"), all, "malformed previous list ignored in full");
    assert_eq!(nav("empty"), [0, 1, 3, 4].map(|i| all[i].clone()));
    assert_eq!(nav("grant"), low);
    assert_eq!(nav("clear"), all);
    assert_eq!(nav("next"), low);
}

#[test]
fn critical_hints_restart_safe_navigations_once_per_origin_before_cache_and_redirect() {
    let first = Url::parse("https://a.test/first").unwrap();
    let next = Url::parse("https://a.test/next").unwrap();
    let other = Url::parse("https://b.test/last").unwrap();
    let mut client = FetchClient::new(MockTransport::default());
    client.profile = ClientProfile::chromium_macos(158);
    for (url, location, hint) in [
        (&first, Some(&next), "Sec-CH-DPR"),
        (&next, Some(&other), "Sec-CH-UA-Model"),
        (&other, None, "Sec-CH-Device-Memory"),
    ] {
        let mut res = RawHttpResponse::new(if location.is_some() { 302 } else { 200 }, []);
        res.headers = pairs(&[("Accept-CH", hint), ("Critical-CH", "unknown"), ("Critical-CH", hint),
            ("Cache-Control", "max-age=3600")]);
        if let Some(target) = location { res.headers.push(("Location".into(), target.to_string().into())); }
        client.transport.insert("GET", url, res);
    }
    let request = FetchRequest::get(first);
    let display = ClientDisplay { device_pixel_ratio: 1.5, prefers_dark: false };
    let reply = client.fetch_with_meta(request.clone(), FetchMetadata { display, ..FetchMetadata::default_for(&request) }).unwrap();
    assert_eq!(reply.url_list.len(), 3);
    let sent = client.transport.requests();
    assert_eq!(sent.iter().map(|r| r.url.path()).collect::<Vec<_>>(), ["/first", "/first", "/next", "/last", "/last"]);
    let header = |i: usize, field: &str| sent[i].headers.iter().find(|(k, _)| k == field).map(|(_, v)| v.as_str());
    assert_eq!(header(0, "sec-ch-dpr"), None);
    assert_eq!(header(1, "sec-ch-dpr"), Some("1.5"));
    assert_eq!(header(2, "sec-ch-dpr"), Some("1.5"));
    assert_eq!(header(3, "sec-ch-ua-model"), None);
    assert_eq!(header(3, "sec-ch-device-memory"), None);
    assert_eq!(header(4, "sec-ch-device-memory"), Some("8"));
}

#[test]
fn critical_hints_require_new_available_opt_in_and_safe_top_level_context() {
    let url = Url::parse("https://a.test/").unwrap();
    for (accepted, critical, method, destination, device_pixel_ratio) in [
        ("DPR", "Sec-CH-DPR", "GET", RequestDestination::Document, 1.),
        ("DPR", "\"DPR\"", "GET", RequestDestination::Document, 1.),
        ("DPR, \"bad\"", "DPR", "GET", RequestDestination::Document, 1.),
        ("Sec-CH-UA", "Sec-CH-UA", "GET", RequestDestination::Document, 1.),
        ("DPR", "DPR", "GET", RequestDestination::Document, f32::NAN),
        ("DPR", "DPR", "POST", RequestDestination::Document, 1.),
        ("DPR", "DPR", "GET", RequestDestination::Iframe, 1.),
    ] {
        let mut client = FetchClient::new(MockTransport::default());
        client.profile = ClientProfile::chromium_macos(158);
        let mut res = RawHttpResponse::new(200, []);
        res.headers = pairs(&[("Accept-CH", accepted), ("Critical-CH", critical)]);
        client.transport.insert(method, &url, res);
        let mut request = FetchRequest::get(url.clone());
        request.method = method.into();
        let display = ClientDisplay { device_pixel_ratio, prefers_dark: false };
        client.fetch_with_meta(request, FetchMetadata { destination, display, ..Default::default() }).unwrap();
        assert_eq!(client.transport.requests().len(), 1, "{accepted} {critical} {method} {destination:?} {device_pixel_ratio}");
    }
}

#[test]
fn cache_variants_use_each_request_display_hints() {
    let url = Url::parse("https://a.test/picture").unwrap();
    let grant = Url::parse("https://a.test/grant").unwrap();
    let mut client = FetchClient::new(MockTransport::default());
    client.profile = ClientProfile::chromium_macos(158);
    let mut opt_in = RawHttpResponse::new(200, []);
    opt_in.headers = pairs(&[("Accept-CH", "DPR, Sec-CH-DPR, Sec-CH-Prefers-Color-Scheme")]);
    client.transport.insert("GET", &grant, opt_in);
    let store = |mock: &mut MockTransport, body: &[u8]| {
        let mut res = RawHttpResponse::new(200, body);
        res.headers = pairs(&[("Vary", "Sec-CH-DPR, Sec-CH-Prefers-Color-Scheme"), ("Cache-Control", "max-age=300")]);
        mock.insert("GET", &url, res);
    };
    let picture = |client: &mut FetchClient<MockTransport>, device_pixel_ratio, prefers_dark| {
        let meta = FetchMetadata { destination: RequestDestination::Image, display: ClientDisplay { device_pixel_ratio, prefers_dark }, ..Default::default() };
        client.fetch_with_meta(FetchRequest::no_cors(url.clone(), url.origin()), meta).unwrap().body
    };
    store(&mut client.transport, b"default");
    assert_eq!(picture(&mut client, 1., false), b"default");
    client.fetch(FetchRequest::get(grant)).unwrap();
    store(&mut client.transport, b"single light");
    assert_eq!(picture(&mut client, 1., false), b"single light");
    store(&mut client.transport, b"double light");
    assert_eq!(picture(&mut client, 2., false), b"double light");
    store(&mut client.transport, b"double dark");
    assert_eq!(picture(&mut client, 2., true), b"double dark");
    assert_eq!(picture(&mut client, 1., false), b"single light");
    assert_eq!(picture(&mut client, 2., false), b"double light");
    assert_eq!(picture(&mut client, 2., true), b"double dark");
    store(&mut client.transport, b"no ratio");
    assert_eq!(picture(&mut client, f32::NAN, false), b"no ratio");
    assert_eq!(client.transport.requests().len(), 6);
}

#[test]
fn cached_accept_ch_cannot_restore_revoked_hints_or_enable_safari() {
    let grant = Url::parse("https://wire.test/grant").unwrap();
    let revoke = Url::parse("https://wire.test/revoke").unwrap();
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, []);
    response.headers = pairs(&[("Accept-CH", "Sec-CH-UA-Model"), ("Cache-Control", "max-age=300")]);
    mock.insert("GET", &grant, response);
    let mut response = RawHttpResponse::new(200, []);
    response.headers = pairs(&[("Clear-Site-Data", r#""clientHints""#), ("Cache-Control", "no-store")]);
    mock.insert("GET", &revoke, response);
    let mut client = FetchClient::new(mock);
    client.profile = ClientProfile::chromium_macos(158);
    for url in [&grant, &revoke, &grant, &revoke] {
        client.fetch(FetchRequest::get(url.clone())).unwrap();
    }
    let requests = client.transport.requests();
    assert_eq!(requests.len(), 3);
    let model = |i: usize| requests[i].headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("Sec-CH-UA-Model"));
    assert!(!model(0) && model(1) && !model(2));
    client.clear_cache();
    client.profile = ClientProfile::safari_macos();
    for url in [grant, revoke] {
        client.fetch(FetchRequest::get(url)).unwrap();
        assert!(!client.transport.requests().last().unwrap().headers.iter().any(|(name, _)| name.starts_with("sec-ch-")));
    }
}

#[test]
fn tabs_share_accepted_hints_until_the_cookies_are_cleared() {
    let cookies = std::sync::Arc::new(SharedCookieJar::in_memory());
    let pages = ["https://wire.test/", "https://other.test/"].map(|url| Url::parse(url).unwrap());
    let tab = || {
        let mut mock = MockTransport::default();
        for page in &pages {
            let mut response = RawHttpResponse::new(200, []);
            response.headers = pairs(&[("Accept-CH", "Sec-CH-UA-Model"), ("Cache-Control", "no-store")]);
            mock.insert("GET", page, response);
        }
        SharedFetchClient::with_cookies_and_profile(mock, NetLimits::default(), cookies.clone(), ClientProfile::chromium_macos(158))
    };
    let (first, second) = (tab(), tab());
    let model = |client: &SharedFetchClient<MockTransport>| pages.clone().map(|page| {
        let req = FetchRequest::get(page);
        let meta = FetchMetadata::default_for(&req);
        client.fetch_with_meta_detailed(req, meta).unwrap().request_headers.iter().any(|(name, _)| name == "sec-ch-ua-model")
    });
    assert_eq!(model(&first), [false; 2]);
    assert_eq!(model(&second), [true; 2]);
    cookies.lock().unwrap().clear_for_host("WIRE.test");
    assert_eq!(model(&second), [false, true]);
    *cookies.lock().unwrap() = CookieJar::default();
    assert_eq!(model(&first), [false; 2]);
}

#[test]
fn memory_hints_follow_top_level_target_and_credentialed_revocation() {
    let source = Url::parse("https://source.test/").unwrap();
    let page = Url::parse("https://target.test/grant").unwrap();
    let clear = Url::parse("https://target.test/clear").unwrap();
    let mut client = FetchClient::new(MockTransport::default());
    client.profile = ClientProfile::chromium_macos(158);
    let mut response = RawHttpResponse::new(200, []);
    response.headers = pairs(&[("Accept-CH", "Sec-CH-Device-Memory, Device-Memory")]);
    client.transport.insert("GET", &page, response.clone());
    response.headers.push(("Clear-Site-Data".into(), r#""clientHints""#.into()));
    client.transport.insert("GET", &clear, response);
    let resource = FetchRequest::no_cors(page.clone(), page.origin());
    let mut nav = FetchRequest::get(page.clone());
    nav.origin = Some(source.origin());
    let mut revoke = FetchRequest::no_cors(clear, page.origin());
    let mut omit = revoke.clone();
    omit.credentials = CredentialsMode::Omit;
    revoke.credentials = CredentialsMode::Include;
    for (req, expected) in [
        (resource.clone(), false), (nav.clone(), false), (nav, true),
        (FetchRequest::no_cors(page, source.origin()), false),
        (omit, true), (revoke, true), (resource, false),
    ] {
        client.fetch(req).unwrap();
        let sent = client.transport.requests();
        for field in ["sec-ch-device-memory", "device-memory"] {
            let value = sent.last().unwrap().headers.iter().find(|(k, _)| k == field).map(|(_, v)| v.as_str());
            assert_eq!(value, expected.then_some("8"));
        }
    }
}

#[test]
fn chromium_moves_hints_after_a_redirect_and_marks_third_party_storage_access() {
    let url = |s: &str| Url::parse(s).unwrap();
    let (start, page, other) = (url("https://wire.test/start"), url("https://wire.test/"), url("https://other.test/"));
    let mut mock = MockTransport::default();
    let mut redirect = RawHttpResponse::new(302, []);
    redirect.headers = pairs(&[("Location", "/")]);
    mock.insert("GET", &start, redirect);
    mock.insert("GET", &page, RawHttpResponse::new(200, []));
    let mut response = RawHttpResponse::new(200, []);
    response.headers = pairs(&[("Cache-Control", "no-store")]);
    mock.insert("GET", &other, response);
    let mut client = FetchClient::new(mock);
    client.profile = ClientProfile::chromium_macos(158);
    let names = |client: &FetchClient<MockTransport>| -> Vec<String> {
        client.transport.requests().last().unwrap().headers.iter().map(|(name, _)| name.to_ascii_lowercase()).collect()
    };
    let referrer = || Some(url("https://wire.test/from"));
    client.fetch_with_meta(FetchRequest::get(start), FetchMetadata {
        destination: RequestDestination::Document, referrer: referrer(), ..Default::default()
    }).unwrap();
    assert_eq!(names(&client), [
        "upgrade-insecure-requests", "user-agent", "accept", "sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest",
        "sec-ch-ua", "sec-ch-ua-mobile", "sec-ch-ua-platform", "referer", "accept-encoding", "accept-language", "priority",
    ]);

    let mut image = |credentials, target: &Url, origin: &Url| {
        let mut req = FetchRequest::no_cors(target.clone(), origin.origin());
        req.credentials = credentials;
        client.fetch_with_meta(req, FetchMetadata {
            destination: RequestDestination::Image, referrer: referrer(), ..Default::default()
        }).unwrap();
        names(&client)
    };
    let at = |names: &[String], name: &str| names.iter().position(|n| n == name);
    let sent = image(CredentialsMode::Include, &other, &page);
    assert_eq!(at(&sent, "sec-fetch-storage-access"), at(&sent, "sec-fetch-dest").map(|i| i + 1));
    assert_eq!(at(&sent, "referer"), at(&sent, "sec-fetch-dest").map(|i| i + 2));
    for sent in [image(CredentialsMode::Omit, &other, &page), image(CredentialsMode::Include, &other, &other)] {
        assert_eq!(at(&sent, "sec-fetch-storage-access"), None);
    }
}

#[test]
fn chromium_places_cache_directives_first_and_validators_before_priority() {
    let page = Url::parse("https://wire.test/").unwrap();
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, []);
    response.headers = pairs(&[("ETag", "\"1\""), ("Last-Modified", "Mon, 01 Jan 2024 00:00:00 GMT"), ("Cache-Control", "no-cache")]);
    mock.insert("GET", &page, response);
    let mut client = FetchClient::new(mock);
    client.profile = ClientProfile::chromium_macos(158);
    let mut sent = |cache_mode| {
        client.fetch_with_cache_mode(FetchRequest::cors(page.clone(), page.origin()), cache_mode).unwrap();
        client.transport.requests().last().unwrap().headers.iter().map(|(name, _)| name.to_string()).collect::<Vec<_>>()
    };
    let first = sent(CacheMode::Default);
    assert_eq!(first.last().unwrap(), "Priority");
    let revalidated = sent(CacheMode::Default);
    let (end, start) = (["If-None-Match", "If-Modified-Since", "Priority"], first.len() - 1);
    assert_eq!((&revalidated[..start], &revalidated[start..]), (&first[..start], &end.map(String::from)[..]));
    let reloaded = sent(CacheMode::Reload);
    assert_eq!((&reloaded[..2], &reloaded[2..]), (&["Pragma", "Cache-Control"].map(String::from)[..], &first[..]));
}
