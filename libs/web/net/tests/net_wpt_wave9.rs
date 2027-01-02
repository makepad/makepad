//! Wave 9 Net/Fetch/URL/WebSocket/FormData WPT conformance tests:
//! - WHATWG Fetch §2.9 bad-port blocking (all 83 blocked ports, `ftp:21` exception,
//!   initial requests, redirect hops, and WebSocket `ws:`/`wss:` handshakes).
//! - WHATWG Fetch §4.9 CORS preflight `Referer` header across all `ReferrerPolicy`
//!   modes (`fetch/api/cors/cors-preflight-referrer.any.js`) and Fetch §4.4
//!   `Access-Control-Expose-Headers` token filtering.
//! - WHATWG Fetch §4.2 `blob:` response `Content-Length` + `Content-Type` headers
//!   (`fetch/api/basic/scheme-blob.sub.any.js`).
//! - WHATWG URL §3.5 / UTS #46 IDNA rejection of non-canonical Punycode labels and
//!   WHATWG URL §4.3 `file slash state` drive-letter inheritance vs non-empty base host.
//! - W3C Secure Contexts §3.2 `is_potentially_trustworthy` for `wss:` & loopback `ws:`.
//! - WHATWG Fetch URL credentials: subresources (`fetch/security/embedded-credentials`) and
//!   CORS redirects (`fetch/security/redirect-to-url-with-credentials`).
//! - RFC 7578 / RFC 6266 `FormData` `Content-Disposition` valueless parameters before
//!   `name`/`filename`.

#![forbid(unsafe_code)]

use makepad_web_net::{
    is_bad_port, is_blocked_port, is_potentially_trustworthy, parse_form_data, CredentialsMode,
    FetchClient, FetchMetadata, FetchRequest, FormDataValue, Headers, NetError, NetLimits,
    NetTransport, Origin, RawHttpRequest, RawHttpResponse, ReferrerPolicy, RequestDestination,
    RequestMode, Url, WireProfile, WsConnection, WsError, WsHandshakeRequest, WsLimits, WsStream, WsTransport,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

/// Recording transport that returns canned responses in sequence and counts calls.
struct RecordingTransport {
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
    responses: Mutex<Vec<RawHttpResponse>>,
}

impl RecordingTransport {
    fn new(responses: Vec<RawHttpResponse>) -> (Self, Arc<AtomicUsize>, Arc<Mutex<Vec<RawHttpRequest>>>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut rev = responses;
        rev.reverse();
        (
            Self {
                calls: calls.clone(),
                requests: requests.clone(),
                responses: Mutex::new(rev),
            },
            calls,
            requests,
        )
    }
}

impl NetTransport for RecordingTransport {
    fn round_trip(
        &self,
        req: &RawHttpRequest,
        _limits: &NetLimits,
    ) -> Result<RawHttpResponse, NetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(req.clone());
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or(NetError::InvalidHttp("unexpected request"))
    }
}

struct PanicWsTransport;

impl WsTransport for PanicWsTransport {
    fn connect(&self, _url: &Url, _timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
        panic!("WebSocket transport must not be invoked for blocked ports");
    }
}

/// Complete 83-entry WHATWG Fetch §2.9 bad-port list (WPT `fetch/api/request/request-bad-port.any.js`).
const WPT_BAD_PORTS: [u16; 83] = [
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

#[test]
fn w9_fetch_bad_ports_all_83_blocked_and_ftp_21_exception() {
    for port in WPT_BAD_PORTS {
        assert!(is_bad_port("http", port), "http:{port} must be blocked");
        assert!(is_bad_port("https", port), "https:{port} must be blocked");
        assert!(is_bad_port("ws", port), "ws:{port} must be blocked");
        assert!(is_bad_port("wss", port), "wss:{port} must be blocked");
        if port == 21 {
            assert!(!is_bad_port("ftp", 21), "ftp:21 is explicitly allowed");
            assert!(!is_bad_port("FTP", 21), "FTP:21 check must be case-insensitive");
        } else {
            assert!(is_bad_port("ftp", port), "ftp:{port} must be blocked");
        }
        let u = url(&format!("http://bad-port.example:{port}/common/blank.html"));
        assert!(is_blocked_port(&u), "URL {u} must be blocked");
    }

    // Allowed ports (including WPT's port 30303 and standard web ports).
    for port in [80, 443, 8000, 8080, 8443, 30303, 65535] {
        assert!(!is_bad_port("http", port), "http:{port} must be allowed");
        assert!(!is_bad_port("https", port), "https:{port} must be allowed");
        let u = url(&format!("http://good-port.example:{port}/common/blank.html"));
        assert!(!is_blocked_port(&u), "URL {u} must be allowed");
    }
    assert!(!is_blocked_port(&url("ftp://files.example/pub")));
    assert!(!is_blocked_port(&url("ftp://files.example:21/pub")));
    assert!(is_blocked_port(&url("ftp://files.example:22/pub")));
}

#[test]
fn w9_fetch_client_blocks_bad_ports_initial_and_redirect_before_transport() {
    // Initial request to bad port never reaches transport (not even preflight).
    for port in [0u16, 1, 21, 22, 25, 110, 465, 6000, 6667, 10080] {
        let (transport, calls, _) = RecordingTransport::new(vec![]);
        let mut client = FetchClient::new(transport);
        let mut req = FetchRequest::cors(
            url(&format!("http://api.example:{port}/data")),
            url("http://app.example/").origin(),
        );
        req.headers.push(("X-Custom".into(), "1".into()));
        let err = client.fetch(req).unwrap_err();
        assert!(
            matches!(err, NetError::InvalidHttp("blocked port")),
            "expected blocked port error for port {port}, got {err:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "transport must never be called for bad port {port}"
        );
    }

    // Redirect hop from allowed port to bad port is blocked before hitting the bad port.
    let redirect = RawHttpResponse {
        status: 302,
        status_text: None,
        headers: headers(&[("Location", "http://evil.example:25/smtp")]),
        body: vec![],
    };
    let (transport, calls, _) = RecordingTransport::new(vec![redirect]);
    let mut client = FetchClient::new(transport);
    let err = client
        .fetch(FetchRequest::get(url("http://safe.example:8080/start")))
        .unwrap_err();
    assert!(matches!(err, NetError::InvalidHttp("blocked port")));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "only initial safe hop should hit transport");

    // WebSocket handshake validation rejects bad ports synchronously before transport.
    for target in [
        "ws://chat.example:0/",
        "ws://chat.example:22/",
        "wss://chat.example:6667/irc",
        "wss://chat.example:10080/amanda",
    ] {
        let req = WsHandshakeRequest {
            url: url(target),
            origin: Some(url("https://app.example/").origin()),
            protocols: vec![],
            cookie: None,
            user_agent: String::new(),
            wire_profile: WireProfile::SafariMacOs,
            random_bytes: |buf| {
                buf.fill(0x42);
                Ok(())
            },
        };
        let err = WsConnection::spawn(PanicWsTransport, req, WsLimits::default(), None)
            .err()
            .expect("blocked WS port must fail");
        assert!(
            matches!(err, WsError::InvalidUrl("blocked port")),
            "expected blocked port WS error for {target}, got {err:?}"
        );
    }
}

#[test]
fn w9_cors_preflight_referrer_policy_and_expose_headers_token_filtering() {
    // WPT `fetch/api/cors/cors-preflight-referrer.any.js`: preflight OPTIONS carries
    // `Referer` computed according to the request's ReferrerPolicy.
    let doc_url = url("https://app.example/dir/page.html?query_a=1#frag");
    let target_https = url("https://api.other.example/resource");
    let target_http = url("http://api.other.example/resource");

    let cases: &[(ReferrerPolicy, &Url, Option<&str>)] = &[
        (ReferrerPolicy::NoReferrer, &target_https, None),
        (ReferrerPolicy::SameOrigin, &target_https, None),
        (ReferrerPolicy::Origin, &target_https, Some("https://app.example/")),
        (
            ReferrerPolicy::StrictOriginWhenCrossOrigin,
            &target_https,
            Some("https://app.example/"),
        ),
        (ReferrerPolicy::StrictOriginWhenCrossOrigin, &target_http, None),
        (
            ReferrerPolicy::NoReferrerWhenDowngrade,
            &target_https,
            Some("https://app.example/dir/page.html?query_a=1"),
        ),
        (ReferrerPolicy::NoReferrerWhenDowngrade, &target_http, None),
        (
            ReferrerPolicy::OriginWhenCrossOrigin,
            &target_http,
            Some("https://app.example/"),
        ),
        (
            ReferrerPolicy::UnsafeUrl,
            &target_http,
            Some("https://app.example/dir/page.html?query_a=1"),
        ),
    ];

    for &(policy, target, expected_referer) in cases {
        let preflight_res = RawHttpResponse {
            status: 204,
            status_text: None,
            headers: headers(&[
                ("Access-Control-Allow-Origin", "https://app.example"),
                ("Access-Control-Allow-Methods", "PUT"),
                ("Access-Control-Allow-Headers", "x-custom"),
            ]),
            body: vec![],
        };
        let actual_res = RawHttpResponse {
            status: 200,
            status_text: None,
            headers: headers(&[
                ("Access-Control-Allow-Origin", "https://app.example"),
                ("Access-Control-Expose-Headers", "X-Good, , X-Also-Good"),
                ("X-Good", "yes"),
                ("X-Quoted", "no"),
                ("X-Also-Good", "ok"),
                ("X-Hidden", "secret"),
                ("Set-Cookie", "sid=1"),
            ]),
            body: b"ok".to_vec(),
        };
        let (transport, _, sent) = RecordingTransport::new(vec![preflight_res, actual_res]);
        let mut client = FetchClient::new(transport);
        let mut req = FetchRequest::cors(target.clone(), doc_url.origin());
        req.method = "PUT".into();
        req.headers.push(("X-Custom".into(), "val".into()));
        let meta = FetchMetadata {
            destination: RequestDestination::Empty,
            referrer: Some(doc_url.clone()),
            referrer_policy: policy,
            user_activated: false,
            ..Default::default()
        };
        let res = client.fetch_with_meta(req, meta).unwrap();
        let reqs = sent.lock().unwrap();
        assert_eq!(reqs.len(), 2, "expected preflight + actual for {policy:?}");
        assert_eq!(reqs[0].method, "OPTIONS");
        let preflight_referer = reqs[0]
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
            .map(|(_, v)| v.as_str());
        assert_eq!(
            preflight_referer, expected_referer,
            "preflight Referer mismatch for {policy:?} -> {target}"
        );

        // Fetch §4.4 step 4.6: empty elements between valid names are ignored.
        assert_eq!(res.header("x-good"), Some("yes"));
        assert_eq!(res.header("x-also-good"), Some("ok"));
        assert_eq!(res.header("x-quoted"), None);
        assert_eq!(res.header("x-hidden"), None);
        assert_eq!(res.header("set-cookie"), None);
    }

    for invalid in ["bad name", "\"X-Quoted\"", "X-Bad\x0b"] {
        let mut malformed = RawHttpResponse::new(200, []);
        malformed.headers = headers(&[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Expose-Headers", "X-Good, *"),
            ("Access-Control-Expose-Headers", invalid),
            ("X-Good", "hidden"),
            ("Content-Language", "en"),
        ]);
        let (transport, _, _) = RecordingTransport::new(vec![malformed]);
        let mut client = FetchClient::new(transport);
        let res = client.fetch(FetchRequest::cors(target_https.clone(), doc_url.origin())).unwrap();
        assert_eq!(res.header("x-good"), None);
        assert_eq!(res.header("content-language"), Some("en"));
    }

    // Wildcard `*` stays exposed as a valid token (except with credentials: include).
    let actual_star = RawHttpResponse {
        status: 200,
        status_text: None,
        headers: headers(&[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Expose-Headers", "*"),
            ("X-Any", "visible"),
            ("Set-Cookie", "blocked=1"),
        ]),
        body: vec![],
    };
    let (transport, _, _) = RecordingTransport::new(vec![actual_star]);
    let mut client = FetchClient::new(transport);
    let mut req = FetchRequest::cors(target_https.clone(), doc_url.origin());
    req.credentials = CredentialsMode::SameOrigin;
    let res = client.fetch(req).unwrap();
    assert_eq!(res.header("x-any"), Some("visible"));
    assert_eq!(res.header("set-cookie"), None);
}

#[test]
fn w9_blob_url_response_includes_exact_content_length_and_type() {
    let (transport, calls, _) = RecordingTransport::new(vec![]);
    let mut client = FetchClient::new(transport);
    let origin = Origin::Tuple {
        scheme: "https".into(),
        host: "app.example".into(),
        port: 443,
    };

    let payload = b"hello blob world".to_vec();
    let blob_url = client
        .blobs
        .register(&origin, "text/plain;charset=utf-8", payload.clone())
        .unwrap();
    let mut req = FetchRequest::get(blob_url.clone());
    req.origin = Some(origin.clone());
    req.mode = RequestMode::Cors;
    let res = client.fetch(req).unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(res.body, payload);
    assert_eq!(res.header("content-length"), Some("16"));
    assert_eq!(res.header("content-type"), Some("text/plain;charset=utf-8"));

    // Empty blob reports Content-Length: 0.
    let empty_url = client.blobs.register(&origin, "", vec![]).unwrap();
    let mut req_empty = FetchRequest::get(empty_url);
    req_empty.origin = Some(origin);
    let res_empty = client.fetch(req_empty).unwrap();
    assert_eq!(res_empty.status, 200);
    assert!(res_empty.body.is_empty());
    assert_eq!(res_empty.header("content-length"), Some("0"));
    assert_eq!(res_empty.header("content-type"), Some(""));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn w9_url_idna_non_canonical_punycode_and_file_drive_inheritance() {
    // In a domain that needs UTS #46 processing (here: one with a non-ASCII label),
    // Punycode labels whose decoded Unicode changes under the mapping are rejected (e.g., uppercase Ä = xn--7ba, À = xn--3ba, soft hyphen = xn--a-vca,
    // ideographic dot U+3002 = xn--a-93t, fullwidth 'A' U+FF21 = xn--a-5o0i,
    // halfwidth ideographic stop U+FF61 = xn--a-ts0i).
    for bad in [
        "https://xn--7ba.example/",        // decodes to U+00C4 'Ä' (maps to 'ä')
        "https://xn--3ba.example/",        // decodes to U+00C0 'À' (maps to 'à')
        "https://xn--bcher-.example/",     // ASCII-only punycode (non-canonical)
        "https://xn--999999999.example/",  // punycode decode overflow
        "https://xn--a-vca.example/",      // decodes to "a\u{00ad}" (soft hyphen stripped)
        "https://xn--a-93t.example/",      // decodes to "a\u{3002}" (ideographic full stop -> '.')
        "https://xn--a-5o0i.example/",     // decodes to "a\u{ff21}" (fullwidth 'A' -> 'a')
        "https://xn--a-ts0i.example/",     // decodes to "a\u{ff61}" (halfwidth ideographic stop -> '.')
    ] {
        // An all-ASCII domain is only lowercased.
        assert_eq!(Url::parse(bad).unwrap().as_str(), bad);
        let processed = bad.replace(".example", ".\u{e4}");
        assert!(
            Url::parse(&processed).is_err(),
            "non-canonical punycode URL {processed} must fail to parse"
        );
    }

    // Valid canonical Punycode labels MUST succeed.
    for (input, expected) in [
        ("https://xn--4ca.example/", "https://xn--4ca.example/"), // 'ä'
        ("https://xn--yda.example/", "https://xn--yda.example/"), // 'ā'
        ("https://Ä.example/", "https://xn--4ca.example/"),
        ("https://xn--bcher-kva.example/", "https://xn--bcher-kva.example/"),
        ("https://xn--ls8h.example/", "https://xn--ls8h.example/"),
    ] {
        assert_eq!(Url::parse(input).unwrap().as_str(), expected);
    }

    // WHATWG URL §4.3 `file slash state`:
    // `file:/x` against `file://host/C:/a/b` keeps the host and inherits `C:`.
    let base_with_host = url("file://host/C:/a/b");
    assert_eq!(
        Url::parse_with_base("file:/x", &base_with_host).unwrap().as_str(),
        "file://host/C:/x"
    );
    // Relative `/x` against `file://host/C:/a/b` keeps host AND inherits `C:`.
    assert_eq!(
        Url::parse_with_base("/x", &base_with_host).unwrap().as_str(),
        "file://host/C:/x"
    );
    // `file:/x` against empty-host `file:///C:/a/b` DOES inherit `C:`.
    let base_empty_host = url("file:///C:/a/b");
    assert_eq!(
        Url::parse_with_base("file:/x", &base_empty_host).unwrap().as_str(),
        "file:///C:/x"
    );
    assert_eq!(
        Url::parse_with_base("/x", &base_empty_host).unwrap().as_str(),
        "file:///C:/x"
    );
    // Explicit drive overrides base drive.
    assert_eq!(
        Url::parse_with_base("file:/D:/y", &base_empty_host).unwrap().as_str(),
        "file:///D:/y"
    );
}

#[test]
fn w9_secure_contexts_ws_and_form_data_valueless_disposition_params() {
    // W3C Secure Contexts §3.2: `wss:` and loopback `ws:` are potentially trustworthy.
    for trustworthy in [
        "https://example.com/",
        "wss://example.com/socket",
        "http://localhost/page",
        "http://sub.localhost/page",
        "http://127.0.0.1/page",
        "http://127.1.2.3/page",
        "http://[::1]/page",
        "ws://localhost:8080/ws",
        "ws://sub.localhost/ws",
        "ws://127.0.0.1:9000/ws",
        "ws://[::1]:9000/ws",
    ] {
        assert!(
            is_potentially_trustworthy(&url(trustworthy)),
            "{trustworthy} must be potentially trustworthy"
        );
    }
    for untrustworthy in [
        "http://example.com/",
        "ws://example.com/ws",
        "ws://192.0.2.1/ws",
        "ftp://localhost/file",
        "data:text/plain,hi",
    ] {
        assert!(
            !is_potentially_trustworthy(&url(untrustworthy)),
            "{untrustworthy} must NOT be potentially trustworthy"
        );
    }

    // FormData multipart Content-Disposition with valueless parameters before `name`/`filename`.
    let body = concat!(
        "--B\r\n",
        "Content-Disposition: form-data; flag; name=\"field1\"\r\n",
        "\r\n",
        "alpha\r\n",
        "--B\r\n",
        "Content-Disposition: form-data; bare1; bare2; name=\"upload\"; extra; filename=\"a;b.txt\"\r\n",
        "Content-Type: text/plain\r\n",
        "\r\n",
        "file-bytes\r\n",
        "--B--\r\n"
    );
    let entries = parse_form_data("multipart/form-data; boundary=B", body.as_bytes()).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "field1");
    assert_eq!(entries[0].value, FormDataValue::Text("alpha".into()));
    assert_eq!(entries[1].name, "upload");
    assert_eq!(
        entries[1].value,
        FormDataValue::File {
            filename: "a;b.txt".into(),
            content_type: "text/plain".into(),
            bytes: b"file-bytes".to_vec(),
        }
    );
}

#[test]
fn w9_url_credentials_in_subresources_and_cors_redirects() {
    let ok = || {
        let mut res = RawHttpResponse::new(200, b"ok".to_vec());
        res.headers = headers(&[("Access-Control-Allow-Origin", "*")]);
        res
    };
    let load = |target: &str, page: Option<&str>, mode, destination| {
        let (transport, calls, _) = RecordingTransport::new(vec![ok()]);
        let mut req = FetchRequest::no_cors(url(target), url("http://app.example/").origin());
        req.mode = mode;
        let result = FetchClient::new(transport).fetch_with_meta(
            req,
            FetchMetadata { destination, referrer: page.map(url), ..Default::default() },
        );
        assert_eq!(result.is_ok(), calls.load(Ordering::SeqCst) == 1, "a blocked load never reaches the network");
        result.is_ok()
    };
    let image = |target: &str, page: &str| load(target, Some(page), RequestMode::NoCors, RequestDestination::Image);
    assert!(!image("http://user:pass@app.example/a.png", "http://app.example/"));
    assert!(!image("http://user@other.example/a.png", "http://app.example/"));
    assert!(image("http://user:pass@app.example/a.png", "http://user:pass@app.example/"));
    // A popup navigates like a frame does.
    assert!(load("http://user:pass@app.example/", Some("http://app.example/"), RequestMode::Navigate, RequestDestination::Iframe));
    assert!(load("http://user:pass@app.example/a.png", None, RequestMode::NoCors, RequestDestination::Image));

    let redirected = |start: &str, location: &str| {
        let mut redirect = ok();
        redirect.status = 302;
        redirect.headers.push(("Location".into(), location.into()));
        let (transport, ..) = RecordingTransport::new(vec![redirect, ok()]);
        FetchClient::new(transport).fetch(FetchRequest::cors(url(start), url("http://app.example/").origin()))
    };
    assert!(redirected("http://app.example/a", "http://user:pass@app.example/b").is_ok());
    for (start, location) in [
        ("http://app.example/a", "http://user:pass@api.example/b"),
        ("http://api.example/a", "http://user:pass@api.example/b"),
        ("http://api.example/a", "http://user:pass@app.example/b"),
    ] {
        assert!(matches!(redirected(start, location), Err(NetError::Cors)), "{start} to {location}");
    }
}
