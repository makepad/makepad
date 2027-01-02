//! Wave 3 Net conformance tests: WHATWG MIME parsing/serialization, `data:` URL
//! processor, local-scheme (`data:`, `about:`, `blob:`) fetch rules, URL IPv6 &
//! path encoding, `UrlSearchParams` value-aware methods, `FetchResponse` redirect
//! chain exposure, CORS safelist & preflight hardening, and IP-host cookie rules.

use makepad_web_net::*;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

fn mock_route(
    mock: &mut MockTransport,
    method: &str,
    address: &str,
    status: u16,
    fields: &[(&str, &str)],
    body: &[u8],
) {
    mock.insert(
        method,
        &url(address),
        RawHttpResponse {
            status,
            status_text: None,
            headers: headers(fields),
            body: body.into(),
        },
    );
}

#[test]
fn mime_type_parse_and_serialize_whatwg() {
    for (input, expected) in [
        ("text/plain", Some("text/plain")),
        ("  \t TEXT/HTML \r\n", Some("text/html")),
        ("Text/Plain;Charset=UTF-8", Some("text/plain;charset=UTF-8")),
        ("text/plain;a=\"b\\\"c\\\\d\"", Some("text/plain;a=\"b\\\"c\\\\d\"")),
        ("text/plain;a=\"unterminated", Some("text/plain;a=unterminated")),
        ("text/plain;a=\"ends-with-slash\\", Some("text/plain;a=\"ends-with-slash\\\\\"")),
        ("text/plain;a=\"quoted\"junk;b=2", Some("text/plain;a=quoted;b=2")),
        ("text/plain;a=1;A=2", Some("text/plain;a=1")),
        ("text/plain;empty=;noval;ok=yes", Some("text/plain;ok=yes")),
        ("text/plain;a=\"\"", Some("text/plain;a=\"\"")),
        ("text/plain;a= x ", Some("text/plain;a=\" x\"")),
        ("text/plain;a=\"x\"", Some("text/plain;a=x")),
        ("text/plain;bad name=1;good=2", Some("text/plain;good=2")),
        ("text/plain;bad=\x01;good=2", Some("text/plain;good=2")),
        ("text/plain;a=\"x y\"", Some("text/plain;a=\"x y\"")),
        ("text/plain\x0c", None),
        ("text/plain/extra", None),
        ("text/", None),
        ("/plain", None),
        ("†/†", None),
        ("", None),
    ] {
        let got = MimeType::parse(input).map(|m| m.serialize());
        assert_eq!(got.as_deref(), expected, "input: {input:?}");
    }

    let m = MimeType::parse("Text/Plain; CHARSET=utf-8; Foo=\"bar baz\"").unwrap();
    assert_eq!(m.essence(), "text/plain");
    assert_eq!(m.parameter("charset"), Some("utf-8"));
    assert_eq!(m.parameter("CHARSET"), Some("utf-8"));
    assert_eq!(m.parameter("foo"), Some("bar baz"));
    assert_eq!(m.parameter("missing"), None);
}

#[test]
fn data_url_wpt_processing_vectors() {
    let mut client = FetchClient::new(MockTransport::default());
    for (input, expected_ct, expected_body) in [
        ("data:text/plain\x0c,X", "text/plain%0c", b"X".as_slice()),
        ("data:IMAGE/gif;CHARSET=x,X", "image/gif;charset=x", b"X".as_slice()),
        ("data:†,X", "text/plain;charset=US-ASCII", b"X".as_slice()),
        ("data:†/†,X", "%e2%80%a0/%e2%80%a0", b"X".as_slice()),
        ("data:text/plain;a=\",\",X", "text/plain;a=\"\"", b"\",X".as_slice()),
        ("data:;base64;base64,WA", "text/plain", b"X".as_slice()),
        ("data:text/plain;base64;base64,WA", "text/plain", b"X".as_slice()),
        ("data:;charset= x,X", "text/plain;charset=\" x\"", b"X".as_slice()),
        ("data:;charset=\"x\",X", "text/plain;charset=x", b"X".as_slice()),
        ("data:text/html;   base64   ,WA==", "text/html", b"X".as_slice()),
        ("data:text/html;BASE64,WA", "text/html", b"X".as_slice()),
        ("data:text/html;charset=utf-8;base64,WA", "text/html;charset=utf-8", b"X".as_slice()),
        ("data:text/plain;a=b;c=d,hi", "text/plain;a=b;c=d", b"hi".as_slice()),
        ("data:text/plain ; charset=utf-8 ,hi", "text/plain;charset=utf-8", b"hi".as_slice()),
        ("data:;,X", "text/plain", b"X".as_slice()),
    ] {
        let res = client.fetch(FetchRequest::get(url(input))).unwrap_or_else(|e| {
            panic!("expected {input:?} to succeed, got {e:?}");
        });
        assert_eq!(
            res.content_type(),
            Some(expected_ct),
            "content-type mismatch for {input:?}"
        );
        assert_eq!(res.body.as_slice(), expected_body, "body mismatch for {input:?}");
    }
}

#[test]
fn local_scheme_modes_and_methods() {
    let mut client = FetchClient::new(MockTransport::default());
    let origin = url("https://app.example.test").origin();

    // Direct `data:` URLs are allowed in SameOrigin, Cors, NoCors, and Navigate,
    // and accept any valid non-forbidden HTTP method (HEAD strips the body).
    for mode in [
        RequestMode::Navigate,
        RequestMode::SameOrigin,
        RequestMode::Cors,
        RequestMode::NoCors,
    ] {
        let mut req = FetchRequest::get(url("data:text/plain,hello"));
        req.origin = Some(origin.clone());
        req.mode = mode;
        let res = client.fetch(req).unwrap();
        assert_eq!(res.body, b"hello");
        assert!(res.is_same_origin_chain());
        assert_eq!(res.url_list().len(), 1);
    }

    for method in ["GET", "POST", "PUT", "DELETE", "UNICORN"] {
        let mut req = FetchRequest::cors(url("data:text/plain,hello"), origin.clone());
        req.method = method.into();
        let res = client.fetch(req).unwrap();
        assert_eq!(res.body, b"hello", "method {method}");
    }
    let mut head_req = FetchRequest::cors(url("data:text/plain,hello"), origin.clone());
    head_req.method = "HEAD".into();
    let head_res = client.fetch(head_req).unwrap();
    assert!(head_res.body.is_empty(), "HEAD on data: must strip body");
    assert_eq!(head_res.content_type(), Some("text/plain"));

    // `about:blank` and `about:srcdoc` only work in Navigate mode with GET or HEAD.
    for about in ["about:blank", "about:srcdoc"] {
        assert!(client.fetch(FetchRequest::get(url(about))).is_ok());
        let mut nav_head = FetchRequest::get(url(about));
        nav_head.method = "HEAD".into();
        assert!(client.fetch(nav_head).is_ok());

        for mode in [RequestMode::Cors, RequestMode::SameOrigin, RequestMode::NoCors] {
            let mut req = FetchRequest::cors(url(about), origin.clone());
            req.mode = mode;
            assert!(
                matches!(client.fetch(req), Err(NetError::UnsupportedScheme | NetError::Cors)),
                "{about} in {mode:?} must reject"
            );
        }
        let mut nav_post = FetchRequest::get(url(about));
        nav_post.method = "POST".into();
        assert!(matches!(client.fetch(nav_post), Err(NetError::UnsupportedScheme)));
    }

    // `blob:` URLs require GET (reject POST and HEAD per Fetch §4.1).
    let blob_url = client
        .blobs
        .register(&origin, "text/plain", b"blob-data".to_vec())
        .unwrap();
    let ok = client
        .fetch(FetchRequest::cors(blob_url.clone(), origin.clone()))
        .unwrap();
    assert_eq!(ok.body, b"blob-data");

    for bad_method in ["POST", "HEAD", "PUT"] {
        let mut req = FetchRequest::cors(blob_url.clone(), origin.clone());
        req.method = bad_method.into();
        assert!(
            matches!(client.fetch(req), Err(NetError::UnsupportedScheme)),
            "blob: with {bad_method} must reject"
        );
    }
}

#[test]
fn url_ipv6_serialization_path_caret_and_search_params() {
    // WHATWG URL §3.6: pure 8-piece hex serialization + longest-run `::` compression.
    for (input, expected) in [
        ("http://[::192.0.2.1]/", "http://[::c000:201]/"),
        ("http://[::ffff:192.0.2.1]/", "http://[::ffff:c000:201]/"),
        ("http://[2001:0:0:1:0:0:0:1]/", "http://[2001:0:0:1::1]/"),
        ("http://[0:0:1:0:0:2:3:4]/", "http://[::1:0:0:2:3:4]/"),
        ("http://[0:1:0:2:0:3:0:4]/", "http://[0:1:0:2:0:3:0:4]/"),
        ("http://[0:0:0:0:0:0:0:0]/", "http://[::]/"),
    ] {
        assert_eq!(url(input).as_str(), expected, "IPv6 {input}");
    }

    // WHATWG URL §1.3: `^` is in the path percent-encode set, and so in userinfo.
    assert_eq!(
        url("https://example.test/a^b/c").as_str(),
        "https://example.test/a%5Eb/c"
    );
    assert_eq!(
        url("https://u^1:p^2@example.test/a^b").as_str(),
        "https://u%5E1:p%5E2@example.test/a%5Eb"
    );

    // UrlSearchParams::has_value and delete_value (WHATWG URL Living Standard).
    let mut params = UrlSearchParams::parse("a=1&a=2&b=1&a=1");
    assert!(params.has_value("a", "1"));
    assert!(params.has_value("a", "2"));
    assert!(!params.has_value("a", "3"));
    assert!(!params.has_value("missing", "1"));
    params.delete_value("a", "1");
    assert!(!params.has_value("a", "1"));
    assert!(params.has_value("a", "2"));
    assert!(params.has_value("b", "1"));
    assert_eq!(params.to_string(), "a=2&b=1");
}

#[test]
fn fetch_response_redirect_chain_and_cors_credentials_rejection() {
    let origin_a = url("https://a.example.test").origin();
    let mut mock = MockTransport::default();

    // 1. All-same-origin no-cors redirect chain: redirected=true, is_same_origin_chain=true.
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/r1",
        302,
        &[("Location", "https://a.example.test/r2")],
        b"",
    );
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/r2",
        200,
        &[("Content-Type", "text/plain")],
        b"same-chain",
    );

    // 2. Cross-origin-and-back no-cors redirect chain (A -> B -> A):
    // final URL is same-origin with A, yet cross_origin_chain MUST be true!
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/bounce",
        302,
        &[("Location", "https://b.other.test/hop")],
        b"",
    );
    mock_route(
        &mut mock,
        "GET",
        "https://b.other.test/hop",
        302,
        &[("Location", "https://a.example.test/final")],
        b"",
    );
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/final",
        200,
        &[("Content-Type", "text/plain")],
        b"bounced",
    );

    // 3. Direct same-origin request.
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/direct",
        200,
        &[("Content-Type", "text/plain")],
        b"direct",
    );

    let mut client = FetchClient::new(mock);

    let direct = client
        .fetch(FetchRequest::no_cors(
            url("https://a.example.test/direct"),
            origin_a.clone(),
        ))
        .unwrap();
    assert!(!direct.redirected);
    assert!(direct.is_same_origin_chain());
    assert!(!direct.cross_origin_chain);
    assert_eq!(direct.url_list().len(), 1);

    let same = client
        .fetch(FetchRequest::no_cors(
            url("https://a.example.test/r1"),
            origin_a.clone(),
        ))
        .unwrap();
    assert!(same.redirected);
    assert!(same.is_same_origin_chain());
    assert!(!same.cross_origin_chain);
    assert_eq!(
        same.url_list().iter().map(Url::as_str).collect::<Vec<_>>(),
        vec!["https://a.example.test/r1", "https://a.example.test/r2"]
    );

    let bounced = client
        .fetch(FetchRequest::no_cors(
            url("https://a.example.test/bounce"),
            origin_a.clone(),
        ))
        .unwrap();
    assert!(bounced.redirected);
    assert_eq!(bounced.url.as_str(), "https://a.example.test/final");
    assert!(bounced.url.origin().same_origin(&origin_a));
    assert!(
        !bounced.is_same_origin_chain() && bounced.cross_origin_chain,
        "A -> B -> A redirect chain crossed origins and must be tainted"
    );
    assert_eq!(
        bounced.url_list().iter().map(Url::as_str).collect::<Vec<_>>(),
        vec![
            "https://a.example.test/bounce",
            "https://b.other.test/hop",
            "https://a.example.test/final",
        ]
    );

    // 4. CORS requests with embedded URL credentials must reject (Fetch §4.5).
    let cred_req = FetchRequest::cors(
        url("https://user:pass@a.example.test/direct"),
        origin_a,
    );
    assert!(matches!(client.fetch(cred_req), Err(NetError::Cors)));
}

#[test]
fn cors_duplicate_headers_mime_and_max_age_hardening() {
    let origin = url("https://site.example.test").origin();
    let target = "https://api.other.test/data";
    let cors_ok = [
        ("Access-Control-Allow-Origin", "https://site.example.test"),
        ("Access-Control-Allow-Headers", "accept, content-type"),
    ];

    // 1. A combined value is one list entry. Separate entries have their own
    // 128-byte limits and share the 1024-byte budget across names.
    let mut mock = MockTransport::default();
    mock_route(&mut mock, "OPTIONS", target, 204, &cors_ok, b"");
    mock_route(&mut mock, "GET", target, 200, &cors_ok, b"ok");
    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::cors(url(target), origin.clone());
    let piece = "a".repeat(80);
    req.headers = headers(&[("Accept", &format!("{piece}, {piece}"))]);
    assert_eq!(client.fetch(req).unwrap().body, b"ok");
    let methods: Vec<String> = client
        .transport
        .requests()
        .into_iter()
        .map(|r| r.method.into())
        .collect();
    assert_eq!(methods, vec!["OPTIONS", "GET"], "combined Accept > 128 bytes must preflight");

    for (count, size, preflight) in [(2, 80, false), (8, 128, false), (9, 114, true), (1, 129, true)] {
        let mut mock = MockTransport::default();
        mock_route(&mut mock, "OPTIONS", target, 204, &cors_ok, b"");
        mock_route(&mut mock, "GET", target, 200, &cors_ok, b"ok");
        let mut client = FetchClient::new(mock);
        let mut req = FetchRequest::cors(url(target), origin.clone());
        let values = vec!["a".repeat(size); count];
        req.headers = values.iter().map(|value| ("Accept".into(), value.as_str().into())).collect();
        assert_eq!(client.fetch(req).unwrap().body, b"ok");
        let sent = client.transport.requests();
        assert_eq!(sent.len(), 1 + usize::from(preflight));
        assert_eq!(sent[0].method, if preflight { "OPTIONS" } else { "GET" });
        let accept = sent.last().unwrap().headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("accept")).unwrap();
        assert_eq!(accept.1, values.join(", "));
    }

    // 2. A combined Content-Type is not a safelisted MIME essence. An unsafe
    // entry also forces preflight even when followed by a safelisted entry.
    for fields in [
        headers(&[("Content-Type", "text/plain, text/plain")]),
        headers(&[("Content-Type", "application/json"), ("Content-Type", "text/plain")]),
    ] {
        let mut mock = MockTransport::default();
        mock_route(&mut mock, "OPTIONS", target, 204, &cors_ok, b"");
        mock_route(&mut mock, "POST", target, 200, &cors_ok, b"ok");
        let mut client = FetchClient::new(mock);
        let mut req = FetchRequest::cors(url(target), origin.clone());
        req.method = "POST".into();
        req.headers = fields;
        assert_eq!(client.fetch(req).unwrap().body, b"ok");
        assert_eq!(client.transport.requests()[0].method, "OPTIONS");
    }

    // 3. Invalid MIME `text/plain/extra` must trigger preflight.
    let mut mock = MockTransport::default();
    mock_route(&mut mock, "OPTIONS", target, 204, &cors_ok, b"");
    mock_route(&mut mock, "POST", target, 200, &cors_ok, b"ok");
    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::cors(url(target), origin.clone());
    req.method = "POST".into();
    req.headers = headers(&[("Content-Type", "text/plain/extra")]);
    assert_eq!(client.fetch(req).unwrap().body, b"ok");
    assert_eq!(client.transport.requests()[0].method, "OPTIONS");

    // 4. `Access-Control-Max-Age: +60` is invalid (non-digit '+') so it must NOT cache.
    let mut mock = MockTransport::default();
    let plus_age = [
        ("Access-Control-Allow-Origin", "https://site.example.test"),
        ("Access-Control-Allow-Methods", "PUT"),
        ("Access-Control-Max-Age", "+60"),
    ];
    mock_route(&mut mock, "OPTIONS", target, 204, &plus_age, b"");
    mock_route(&mut mock, "PUT", target, 200, &plus_age, b"ok");
    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::cors(url(target), origin);
    req.method = "PUT".into();
    assert_eq!(client.fetch(req.clone()).unwrap().body, b"ok");
    assert_eq!(client.fetch(req).unwrap().body, b"ok");
    let methods: Vec<String> = client
        .transport
        .requests()
        .into_iter()
        .map(|r| r.method.into())
        .collect();
    assert_eq!(
        methods,
        vec!["OPTIONS", "PUT", "OPTIONS", "PUT"],
        "+60 must not populate the preflight cache"
    );
}

#[test]
fn ip_host_cookies_remain_host_only_and_reject_persisted_domain_cookies() {
    let mut jar = CookieJar::default();
    let ip_v4 = url("https://127.0.0.1/app");
    let other_v4 = url("https://127.0.0.2/app");
    let ip_v6 = url("https://[::1]/app");
    let other_v6 = url("https://[::2]/app");

    // RFC 6265bis §5.7 step 6: matching Domain=<ip> keeps host_only=true and must
    // never match other IP hosts.
    assert!(jar.set_cookie(&ip_v4, "a=1; Domain=127.0.0.1; Max-Age=3600"));
    assert!(jar.set_cookie(&ip_v6, "b=2; Domain=[::1]; Max-Age=3600"));
    assert_eq!(jar.cookie_header(&ip_v4), "a=1");
    assert_eq!(jar.cookie_header(&other_v4), "");
    assert_eq!(jar.cookie_header(&ip_v6), "b=2");
    assert_eq!(jar.cookie_header(&other_v6), "");

    // Persisted JSON must record host_only:true for IP cookies.
    let json = jar.to_persistent_json(0);
    assert!(json.contains("\"domain\":\"127.0.0.1\",\"host_only\":true"));
    assert!(json.contains("\"domain\":\"[::1]\",\"host_only\":true"));

    // Crafted persistent JSON with host_only:false on an IP address must be rejected,
    // while host_only:true on IPv4 and IPv6 loads cleanly.
    let crafted = r#"{"version":1,"cookies":[
        {"name":"bad4","value":"1","domain":"127.0.0.1","host_only":false,"path":"/","expires":2000000000,"created_at":100,"last_access":100,"secure":false,"http_only":false,"same_site":"Lax"},
        {"name":"bad6","value":"1","domain":"[::1]","host_only":false,"path":"/","expires":2000000000,"created_at":100,"last_access":100,"secure":false,"http_only":false,"same_site":"Lax"},
        {"name":"ok4","value":"2","domain":"127.0.0.1","host_only":true,"path":"/","expires":2000000000,"created_at":100,"last_access":100,"secure":false,"http_only":false,"same_site":"Lax"},
        {"name":"ok6","value":"3","domain":"[::1]","host_only":true,"path":"/","expires":2000000000,"created_at":100,"last_access":100,"secure":false,"http_only":false,"same_site":"Lax"}
    ]}"#;
    let mut loaded = CookieJar::from_persistent_json(crafted, 100);
    assert_eq!(loaded.cookie_header_at(&ip_v4, 100), "ok4=2");
    assert_eq!(loaded.cookie_header_at(&ip_v6, 100), "ok6=3");
    assert_eq!(loaded.cookie_header_at(&other_v4, 100), "");
    assert_eq!(loaded.cookie_header_at(&other_v6, 100), "");
}
