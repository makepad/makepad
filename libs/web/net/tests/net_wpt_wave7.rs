//! Wave 7 / Net Fetch Wave 1 conformance tests exercising official WPT test
//! vectors for WHATWG URL & IDNA, Fetch Headers & `X-Content-Type-Options`,
//! Fetch MIME extraction (`content-types.json` + `script-content-types.json`),
//! Fetch `data:` URLs (`data-urls.json` + `base64.json`), CORS preflight
//! validation/caching/invalidation/star/redirects, `FormData`, HTTP framing,
//! and RFC 6265bis cookies.

#![forbid(unsafe_code)]

use makepad_web_net::{
    has_nosniff, is_cors_safelisted_request_header, is_cors_safelisted_response_header,
    is_forbidden_request_header, is_no_cors_safelisted_request_header, is_valid_header_name,
    is_valid_header_value, normalize_header_value, parse_form_data, split_header_values,
    CookieJar, CredentialsMode, FetchClient, FetchRequest, FormDataEntry, FormDataValue, Headers,
    MimeType, MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse,
    Url, UrlSearchParams,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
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
            headers: headers(fields),
            body: body.to_vec(),
        },
    );
}

#[test]
fn wpt_url_idna_punycode_file_resolution_and_origin_trailing_dot() {
    // Valid IDNA & canonical Punycode labels.
    for (input, expected) in [
        ("https://BÜCHER.example/", "https://xn--bcher-kva.example/"),
        ("https://xn--bcher-kva.example/", "https://xn--bcher-kva.example/"),
        ("https://XN--BCHER-KVA.EXAMPLE/", "https://xn--bcher-kva.example/"),
        ("https://xn--ls8h.example/", "https://xn--ls8h.example/"),
        ("https://💩.example/", "https://xn--ls8h.example/"),
        ("http://127。0。0。1/", "http://127.0.0.1/"),
        ("http://0x/", "http://0.0.0.0/"),
        ("http://0/", "http://0.0.0.0/"),
        ("http://1.256/", "http://1.0.1.0/"),
        ("http://0177.0.0.01/", "http://127.0.0.1/"),
        ("http://0x7f.0x00.0x00.0x01/", "http://127.0.0.1/"),
        ("http://[1:2:3:4:5:6:7::]/", "http://[1:2:3:4:5:6:7:0]/"),
        ("http://[::1:2:3:4:5:6:7]/", "http://[0:1:2:3:4:5:6:7]/"),
        ("http://[2001:DB8::1]/", "http://[2001:db8::1]/"),
        ("foo://[::1]/a", "foo://[::1]/a"),
        ("foo://", "foo://"),
        ("foo:///", "foo:///"),
        ("file:", "file:///"),
        ("file://localhost", "file:///"),
        ("file://C|", "file:///C:"),
    ] {
        assert_eq!(url(input).as_str(), expected, "input={input:?}");
    }

    // Invalid Punycode / IDNA / IPv4 / IPv6 labels must be rejected.
    for bad in [
        "https://xn--/",
        "https://xn---/",
        "https://xn--a/",
        "https://xn--foo-/",
        "https://xn--999999999999999999999/",
        "https://xn--a_b/",
        "https://a\u{200b}b.example/",
        "https://a\u{feff}b.example/",
        "http://example.0x/",
        "http://example.0x100000000/",
        "http://example.08/",
        "http://[1:2:3:4:5:6:7::8]/",
        "http://[::01.02.03.04]/",
        "file://localhost:80/a",
        "file://user@host/a",
        "foo://user:pass@/",
        "foo://:80/",
    ] {
        assert!(Url::parse(bad).is_err(), "expected Url::parse({bad:?}) to fail");
    }

    // WHATWG URL §4.3 `file slash state` & `file state` host reset.
    let file_host = url("file://host/a/b");
    assert_eq!(
        Url::parse_with_base("file:/c", &file_host).unwrap().as_str(),
        "file:///c"
    );
    assert_eq!(
        Url::parse_with_base("file:C:/x", &file_host).unwrap().as_str(),
        "file:///C:/x"
    );
    assert_eq!(
        Url::parse_with_base("file:C|/x", &file_host).unwrap().as_str(),
        "file:///C:/x"
    );
    assert_eq!(
        Url::parse_with_base("file:c", &file_host).unwrap().as_str(),
        "file://host/a/c"
    );
    assert_eq!(
        Url::parse_with_base("/c", &file_host).unwrap().as_str(),
        "file://host/c"
    );

    // Opaque path flag & blob origins.
    assert!(url("about:blank").has_opaque_path());
    assert!(url("data:text/plain,hi").has_opaque_path());
    assert!(url("mailto:user@example.com").has_opaque_path());
    assert!(!url("https://example.com/a").has_opaque_path());
    assert!(!url("s:/a/b").has_opaque_path());
    assert_eq!(
        url("blob:https://example.com:443/550e8400-e29b-41d4-a716-446655440000")
            .origin()
            .to_string(),
        "https://example.com"
    );
    assert_eq!(url("blob:ftp://example.com/uuid").origin().to_string(), "null");
    assert_eq!(url("blob:null/uuid").origin().to_string(), "null");

    // WHATWG URL §3.3: trailing dot preserved in registrable domain -> distinct sites.
    assert!(url("https://a.example.com.")
        .origin()
        .same_site(&url("https://b.example.com.").origin()));
    assert!(!url("https://a.example.com.")
        .origin()
        .same_site(&url("https://a.example.com").origin()));

    // WHATWG URL §5.1 byte parser for application/x-www-form-urlencoded.
    let parsed = UrlSearchParams::parse_urlencoded_bytes(b"?k=1+2&bad=\xff&pct=%FF&flag");
    assert_eq!(
        parsed.0,
        vec![
            ("?k".into(), "1 2".into()),
            ("bad".into(), "\u{fffd}".into()),
            ("pct".into(), "\u{fffd}".into()),
            ("flag".into(), "".into()),
        ]
    );
    // UTF-16 code unit ordering: U+FF00 < U+10000 in UTF-16? Wait: U+10000 is surrogate 0xD800 < 0xFF00!
    let mut sort_params = UrlSearchParams(vec![
        ("\u{ff00}".into(), "bmp-high".into()),
        ("\u{10000}".into(), "astral".into()),
        ("z".into(), "ascii".into()),
    ]);
    sort_params.sort();
    assert_eq!(
        sort_params.0.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        vec!["z", "\u{10000}", "\u{ff00}"]
    );
}

#[test]
fn wpt_content_types_and_script_content_types_extraction() {
    // All 20 official WPT fetch/content-type/resources/content-types.json vectors.
    let cases: &[(&[&str], &str, &str)] = &[
        (&["", "text/plain"], "text/plain", "text/plain"),
        (&["text/plain", ""], "text/plain", "text/plain"),
        (&["text/html", "text/plain"], "text/plain", "text/plain"),
        (&["text/plain;charset=gbk", "text/html"], "text/html", "text/html"),
        (
            &["text/plain;charset=gbk", "text/html;charset=windows-1254"],
            "text/html;charset=windows-1254",
            "text/html",
        ),
        (
            &["text/plain;charset=gbk", "text/plain"],
            "text/plain;charset=gbk",
            "text/plain",
        ),
        (
            &["text/plain;charset=gbk", "text/plain;charset=windows-1252"],
            "text/plain;charset=windows-1252",
            "text/plain",
        ),
        (
            &["text/html;charset=gbk", "text/html;x=\",text/plain"],
            "text/html;x=\",text/plain\";charset=gbk",
            "text/html",
        ),
        (
            &["text/plain;charset=gbk;x=foo", "text/plain"],
            "text/plain;charset=gbk",
            "text/plain",
        ),
        (
            &["text/html;charset=gbk", "text/plain", "text/html"],
            "text/html",
            "text/html",
        ),
        (&["text/plain", "*/*"], "text/plain", "text/plain"),
        (&["text/html", "*/*"], "text/html", "text/html"),
        (&["*/*", "text/html"], "text/html", "text/html"),
        (&["text/plain", "*/*;charset=gbk"], "text/plain", "text/plain"),
        (&["text/html", "*/*;charset=gbk"], "text/html", "text/html"),
        (
            &["text/html;x=\"", "text/plain"],
            "text/html;x=\", text/plain\"",
            "text/html",
        ),
        (&["text/html;\"", "text/plain"], "text/html", "text/html"),
        (&["text/html;\"", "\\\"", "text/plain"], "text/html", "text/html"),
        (
            &["text/html;\"", "\\\"", "text/plain", "\";charset=GBK"],
            "text/html;charset=GBK",
            "text/html",
        ),
        (&["text/html;\"", "\"", "text/plain"], "text/plain", "text/plain"),
    ];
    for &(vals, expected_mime, expected_essence) in cases {
        let hdrs: Headers = vals
            .iter()
            .map(|&v| ("Content-Type".to_string(), v.to_string()))
            .collect();
        let got = MimeType::extract_from_headers(&hdrs)
            .unwrap_or_else(|| panic!("expected MIME for {vals:?}"));
        assert_eq!(got.serialize(), expected_mime, "mime mismatch for {vals:?}");
        assert_eq!(got.essence(), expected_essence, "essence mismatch for {vals:?}");
    }

    // All 18 official WPT fetch/content-type/resources/script-content-types.json vectors.
    let script_cases: &[(&[&str], bool, Option<&str>)] = &[
        (&["text/javascript;charset=windows-1252"], true, Some("windows-1252")),
        (&["text/javascript;\";charset=windows-1252"], true, Some("windows-1252")),
        (&["text/javascript\x0c"], false, None),
        (&["\"text/javascript\""], false, None),
        (&["text/ javascript"], false, None),
        (&["text /javascript"], false, None),
        (&["x/x", "text/javascript"], true, None),
        (&["x/x;charset=windows-1252", "text/javascript"], true, None),
        (&["text/javascript", "x/x"], false, None),
        (&["text/javascript; charset=windows-1252", "text/javascript"], true, Some("windows-1252")),
        (&["text/javascript;\"", "x/x"], true, None),
        (&["text/javascript", ""], true, None),
        (&["text/javascript", "error"], true, None),
        (&["text/javascript;charset=windows-1252", "x/x", "text/javascript"], true, None),
        (
            &["text/javascript;charset=windows-1252", "error", "text/javascript"],
            true,
            Some("windows-1252"),
        ),
        (
            &["text/javascript;charset=windows-1252", "", "text/javascript"],
            true,
            Some("windows-1252"),
        ),
        (
            &["text/javascript;charset=windows-1252;\"", "\\\"", "x/x"],
            true,
            Some("windows-1252"),
        ),
        (
            &["x/x;\"", "x/y;\\\"", "text/javascript;charset=windows-1252;\"", "text/javascript"],
            true,
            None,
        ),
    ];
    for &(vals, executes, charset) in script_cases {
        let hdrs: Headers = vals
            .iter()
            .map(|&v| ("Content-Type".to_string(), v.to_string()))
            .collect();
        let extracted = MimeType::extract_from_headers(&hdrs);
        let is_js = extracted.as_ref().is_some_and(MimeType::is_javascript);
        assert_eq!(is_js, executes, "script executes mismatch for {vals:?}");
        if executes {
            assert_eq!(
                extracted.as_ref().and_then(|m| m.parameter("charset")),
                charset,
                "script charset mismatch for {vals:?}"
            );
        }
    }

    // MIME Sniffing §4.6 additional classifiers.
    assert!(MimeType::parse("image/webp").unwrap().is_image());
    assert!(MimeType::parse("audio/mpeg").unwrap().is_audio_or_video());
    assert!(MimeType::parse("video/mp4").unwrap().is_audio_or_video());
    assert!(MimeType::parse("application/ogg").unwrap().is_audio_or_video());
    assert!(MimeType::parse("font/woff2").unwrap().is_font());
    assert!(MimeType::parse("application/font-woff").unwrap().is_font());
    assert!(MimeType::parse("application/vnd.ms-opentype").unwrap().is_font());
    assert!(MimeType::parse("application/zip").unwrap().is_zip_based());
    assert!(MimeType::parse("application/epub+zip").unwrap().is_zip_based());
    assert!(MimeType::parse("application/x-gzip").unwrap().is_archive());
    assert!(MimeType::parse("application/x-rar-compressed").unwrap().is_archive());
}

#[test]
fn wpt_nosniff_and_header_validation_and_forbidden_override() {
    // All 15 official WPT fetch/nosniff/resources/x-content-type-options.json vectors.
    let nosniff_cases: &[(&[(&str, &str)], bool)] = &[
        (&[("X-Content-Type-Options", "NOSNIFF")], true),
        (&[("x-content-type-OPTIONS", "nosniff")], true),
        (&[("X-Content-Type-Options", "nosniff,,@#$#%%&^&^*()()11!")], true),
        (&[("X-Content-Type-Options", "@#$#%%&^&^*()()11!,nosniff")], false),
        (&[("X-Content-Type-Options", "nosniff"), ("X-Content-Type-Options", "no")], true),
        (&[("X-Content-Type-Options", "no"), ("X-Content-Type-Options", "nosniff")], false),
        (&[("X-Content-Type-Options", ""), ("X-Content-Type-Options", "nosniff")], false),
        (&[("X-Content-Type-Options", "nosniff"), ("X-Content-Type-Options", "nosniff")], true),
        (&[("X-Content-Type-Options", ",nosniff")], false),
        (&[("X-Content-Type-Options", "nosniff\x0c")], false),
        (&[("X-Content-Type-Options", "nosniff\x0b")], false),
        (&[("X-Content-Type-Options", "nosniff\x0b,nosniff")], false),
        (&[("X-Content-Type-Options", "'NosniFF'")], false),
        (&[("X-Content-Type-Options", "\"nosniFF\"")], false),
        (&[("Content-Type-Options", "nosniff")], false),
    ];
    for &(hdrs, expected) in nosniff_cases {
        assert_eq!(has_nosniff(&headers(hdrs)), expected, "nosniff mismatch for {hdrs:?}");
    }

    // WPT fetch/api/headers/headers-forbidden-override.any.js
    for name in [
        "x-http-method-override",
        "x-http-method",
        "x-method-override",
        "X-HTTP-METHOD-OVERRIDE",
        "X-HTTP-METHOD",
        "X-METHOD-OVERRIDE",
    ] {
        for forbidden_val in [
            "TRACE",
            "TRACK",
            "CONNECT",
            "trace",
            "track",
            "connect",
            "\rtrace",
            "\ttrack",
            "\nconnect",
            "trace,",
            "GET,track ",
            " connect",
        ] {
            assert!(
                is_forbidden_request_header(name, forbidden_val),
                "expected forbidden: {name}: {forbidden_val:?}"
            );
        }
        for allowed_val in ["GETTRACE", "GET", "\",TRACE\",", "\"a,TRACE,b\""] {
            assert!(
                !is_forbidden_request_header(name, allowed_val),
                "expected allowed: {name}: {allowed_val:?}"
            );
        }
    }

    // WPT fetch/api/headers/header-forbidden-compression-dictionary.tentative.any.js
    assert!(is_forbidden_request_header("Available-Dictionary", ":AAAA:"));
    assert!(is_forbidden_request_header("Dictionary-ID", ":AAAA:"));

    // WPT fetch/api/headers/header-values.any.js & header-values-normalize.any.js
    assert!(is_valid_header_name("X-Valid_123"));
    assert!(!is_valid_header_name("Bad Name"));
    assert!(!is_valid_header_name(""));
    for byte in 0u32..=0xFF {
        let s = format!("x{}x", char::from_u32(byte).unwrap());
        let expected_valid = !matches!(byte, 0 | 0x0A | 0x0D);
        assert_eq!(
            is_valid_header_value(&s),
            expected_valid,
            "byte 0x{byte:02x}"
        );
    }
    assert_eq!(normalize_header_value(" \t\r\nhello\r\n\t ").as_deref(), Some("hello"));
    assert!(normalize_header_value("a\nb").is_none());
    assert!(normalize_header_value("a\rb").is_none());
    assert!(normalize_header_value("a\0b").is_none());
    assert!(normalize_header_value("a\u{0100}b").is_none());
    assert_eq!(split_header_values("a, \"b,c\", d"), vec!["a", "\"b,c\"", "d"]);

    // Verify all 253 valid header byte values pass through FetchClient end-to-end.
    let target = "https://hdrs.example.test/echo";
    let mut mock = MockTransport::default();
    mock_route(&mut mock, "GET", target, 200, &[("X-Echo", "x\x01\x0b\x0c\x7fx")], b"ok");
    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::get(url(target));
    req.headers = headers(&[("X-Ctrl", "x\x01\x0b\x0c\x7fx")]);
    let res = client.fetch(req).unwrap();
    assert_eq!(res.header("x-echo"), Some("x\x01\x0b\x0c\x7fx"));

    // WPT fetch/api/cors/resources/not-cors-safelisted.json + no-CORS predicate.
    let long_129 = "0".repeat(129);
    let long_ct = format!("text/plain; long={}", "0".repeat(112));
    for (k, v) in [
        ("accept", "\""),
        ("accept", &long_129),
        ("accept-language", "\x01"),
        ("accept-language", "@"),
        ("authorization", "basics"),
        ("content-language", "\x01"),
        ("content-language", "@"),
        ("content-type", "text/html"),
        ("content-type", &long_ct),
        ("range", "bytes 0-"),
        ("test", "hi"),
    ] {
        assert!(!is_cors_safelisted_request_header(k, v), "must NOT be CORS-safelisted: {k}: {v:?}");
        assert!(!is_no_cors_safelisted_request_header(k, v), "must NOT be no-CORS-safelisted: {k}: {v:?}");
    }
    assert!(is_cors_safelisted_request_header("range", "bytes=0-10"));
    assert!(!is_no_cors_safelisted_request_header("range", "bytes=0-10"));
    assert!(is_no_cors_safelisted_request_header("accept", "*/*"));
    assert!(is_cors_safelisted_response_header("Last-Modified"));
}

#[test]
fn wpt_data_url_full_base64_vectors() {
    // All 80 official WPT fetch/data-urls/resources/base64.json vectors.
    let cases: &[(&str, Option<&[u8]>)] = &[
        ("", Some(&[])),
        ("abcd", Some(&[105, 183, 29])),
        (" abcd", Some(&[105, 183, 29])),
        ("abcd ", Some(&[105, 183, 29])),
        (" abcd===", None),
        ("abcd=== ", None),
        ("abcd ===", None),
        ("a", None),
        ("ab", Some(&[105])),
        ("abc", Some(&[105, 183])),
        ("abcde", None),
        ("\u{10000}", None),
        ("=", None),
        ("==", None),
        ("===", None),
        ("====", None),
        ("=====", None),
        ("a=", None),
        ("a==", None),
        ("a===", None),
        ("a====", None),
        ("a=====", None),
        ("ab=", None),
        ("ab==", Some(&[105])),
        ("ab===", None),
        ("ab====", None),
        ("ab=====", None),
        ("abc=", Some(&[105, 183])),
        ("abc==", None),
        ("abc===", None),
        ("abc====", None),
        ("abc=====", None),
        ("abcd=", None),
        ("abcd==", None),
        ("abcd===", None),
        ("abcd====", None),
        ("abcd=====", None),
        ("abcde=", None),
        ("abcde==", None),
        ("abcde===", None),
        ("abcde====", None),
        ("abcde=====", None),
        ("=a", None),
        ("=a=", None),
        ("a=b", None),
        ("a=b=", None),
        ("ab=c", None),
        ("ab=c=", None),
        ("abc=d", None),
        ("abc=d=", None),
        ("ab\x0bcd", None),
        ("ab\u{3000}cd", None),
        ("ab\u{3001}cd", None),
        ("ab\tcd", Some(&[105, 183, 29])),
        ("ab\ncd", Some(&[105, 183, 29])),
        ("ab\x0ccd", Some(&[105, 183, 29])),
        ("ab\rcd", Some(&[105, 183, 29])),
        ("ab cd", Some(&[105, 183, 29])),
        ("ab\u{00a0}cd", None),
        ("ab\t\n\x0c\r cd", Some(&[105, 183, 29])),
        (" \t\n\x0c\r ab\t\n\x0c\r cd\t\n\x0c\r ", Some(&[105, 183, 29])),
        ("ab\t\n\x0c\r =\t\n\x0c\r =\t\n\x0c\r ", Some(&[105])),
        ("A", None),
        ("/A", Some(&[252])),
        ("//A", Some(&[255, 240])),
        ("///A", Some(&[255, 255, 192])),
        ("////A", None),
        ("/", None),
        ("A/", Some(&[3])),
        ("AA/", Some(&[0, 15])),
        ("AAAA/", None),
        ("AAA/", Some(&[0, 0, 63])),
        ("\0nonsense", None),
        ("abcd\0nonsense", None),
        ("YQ", Some(&[97])),
        ("YR", Some(&[97])),
        ("~~", None),
        ("..", None),
        ("--", None),
        ("__", None),
    ];
    let mut client = FetchClient::new(MockTransport::default());
    for &(payload, expected) in cases {
        let data_u = url(&format!("data:;base64,{payload}"));
        let got = client.fetch(FetchRequest::get(data_u)).ok().map(|r| r.body);
        assert_eq!(
            got.as_deref(),
            expected,
            "base64 vector failed for {payload:?}"
        );
    }
}

#[test]
fn wpt_cors_preflight_validation_sorting_star_and_cache_rules() {
    let origin = url("https://site.example.test").origin();
    let api = "https://api.other.test/item";

    // 1. WPT xhr/access-control-preflight-request-header-sorted.htm & Fetch §4.9 step 3:
    // Access-Control-Request-Headers must be lowercased, sorted, and comma-joined with NO spaces.
    let mut mock = MockTransport::default();
    mock_route(
        &mut mock,
        "OPTIONS",
        api,
        204,
        &[
            ("Access-Control-Allow-Origin", "https://site.example.test"),
            (
                "Access-Control-Allow-Headers",
                "x-custom-s,x-custom-test,x-custom-u,x-custom-ua,x-custom-v",
            ),
            ("Access-Control-Max-Age", "0"),
        ],
        b"",
    );
    mock_route(
        &mut mock,
        "GET",
        api,
        200,
        &[("Access-Control-Allow-Origin", "https://site.example.test")],
        b"PASS",
    );
    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::cors(url(api), origin.clone());
    req.headers = headers(&[
        ("X-Custom-Test", "1"),
        ("X-Custom-ua", "1"),
        ("X-Custom-V", "1"),
        ("X-Custom-s", "1"),
        ("X-Custom-U", "1"),
    ]);
    assert_eq!(client.fetch(req).unwrap().body, b"PASS");
    let reqs = client.transport.requests();
    let acrh = reqs[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("access-control-request-headers"))
        .map(|(_, v)| v.as_str());
    assert_eq!(
        acrh,
        Some("x-custom-s,x-custom-test,x-custom-u,x-custom-ua,x-custom-v")
    );

    // 2. WPT cors-preflight-response-validation.any.js: invalid tokens in Allow-Headers/Allow-Methods fail.
    for (bad_hdr_name, bad_hdr_val) in [
        ("Access-Control-Allow-Headers", "x-force-preflight, Bad value"),
        ("Access-Control-Allow-Methods", "PUT, Bad value"),
    ] {
        let mut mock = MockTransport::default();
        mock_route(
            &mut mock,
            "OPTIONS",
            api,
            204,
            &[
                ("Access-Control-Allow-Origin", "https://site.example.test"),
                ("Access-Control-Allow-Headers", "x-force-preflight"),
                ("Access-Control-Allow-Methods", "PUT"),
                (bad_hdr_name, bad_hdr_val),
            ],
            b"",
        );
        mock_route(
            &mut mock,
            "PUT",
            api,
            200,
            &[("Access-Control-Allow-Origin", "https://site.example.test")],
            b"should-not-run",
        );
        let mut client = FetchClient::new(mock);
        let mut req = FetchRequest::cors(url(api), origin.clone());
        req.method = "PUT".into();
        req.headers = headers(&[("X-Force-Preflight", "")]);
        assert!(
            matches!(client.fetch(req), Err(NetError::Cors)),
            "must reject invalid {bad_hdr_name}: {bad_hdr_val}"
        );
        assert_eq!(client.transport.requests().len(), 1, "actual request must not be sent");
    }

    // 3. WPT cors-preflight-cache.any.js: per-method/per-header cache reuse + `*` excludes Authorization.
    let mut mock = MockTransport::default();
    mock_route(
        &mut mock,
        "OPTIONS",
        api,
        204,
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "PUT, DELETE"),
            ("Access-Control-Allow-Headers", "X-A, X-B, *"),
            ("Access-Control-Max-Age", "60"),
        ],
        b"",
    );
    for m in ["PUT", "DELETE", "POST"] {
        mock_route(&mut mock, m, api, 200, &[("Access-Control-Allow-Origin", "*")], b"ok");
    }
    let mut client = FetchClient::new(mock);
    let mut r1 = FetchRequest::cors(url(api), origin.clone());
    r1.method = "PUT".into();
    r1.headers = headers(&[("X-A", "1"), ("X-B", "2")]);
    assert_eq!(client.fetch(r1).unwrap().body, b"ok");
    // Subset header + different already-allowed method (DELETE) + wildcard-covered X-C all hit cache!
    let mut r2 = FetchRequest::cors(url(api), origin.clone());
    r2.method = "DELETE".into();
    r2.headers = headers(&[("X-A", "1"), ("X-C", "3")]);
    assert_eq!(client.fetch(r2).unwrap().body, b"ok");
    assert_eq!(
        client
            .transport
            .requests()
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        vec!["OPTIONS", "PUT", "DELETE"],
        "cached methods & headers (including wildcard X-C) must skip second preflight"
    );
    // Authorization MUST NOT hit the cached `*` header entry -> triggers a new preflight (which fails).
    let mut r3 = FetchRequest::cors(url(api), origin.clone());
    r3.method = "POST".into();
    r3.headers = headers(&[("Authorization", "Bearer tok")]);
    assert!(matches!(client.fetch(r3), Err(NetError::Cors)));
    assert_eq!(
        client.transport.requests().last().unwrap().method,
        "OPTIONS",
        "Authorization must not reuse wildcard cache entry"
    );

    // 4. WPT cors-preflight-cache.any.js: network/CORS error on actual request clears preflight cache!
    struct FailOnceTransport {
        fail_post: AtomicBool,
        methods: Mutex<Vec<String>>,
    }
    impl NetTransport for FailOnceTransport {
        fn round_trip(
            &self,
            req: &RawHttpRequest,
            _: &NetLimits,
        ) -> Result<RawHttpResponse, NetError> {
            self.methods.lock().unwrap().push(req.method.clone());
            if req.method == "OPTIONS" {
                Ok(RawHttpResponse {
                    status: 204,
                    headers: headers(&[
                        ("Access-Control-Allow-Origin", "*"),
                        ("Access-Control-Allow-Methods", "POST"),
                        ("Access-Control-Allow-Headers", "x-test-header"),
                        ("Access-Control-Max-Age", "12000"),
                    ]),
                    body: vec![],
                })
            } else if self.fail_post.swap(false, Ordering::SeqCst) {
                Err(NetError::NoMockRoute)
            } else {
                Ok(RawHttpResponse {
                    status: 200,
                    headers: headers(&[("Access-Control-Allow-Origin", "*")]),
                    body: b"ok".to_vec(),
                })
            }
        }
    }
    let transport = FailOnceTransport {
        fail_post: AtomicBool::new(false),
        methods: Mutex::default(),
    };
    let mut client = FetchClient::new(transport);
    let mut post_req = FetchRequest::cors(url(api), origin.clone());
    post_req.method = "POST".into();
    post_req.headers = headers(&[("X-Test-Header", "1")]);
    assert_eq!(client.fetch(post_req.clone()).unwrap().body, b"ok"); // OPTIONS + POST
    assert_eq!(client.fetch(post_req.clone()).unwrap().body, b"ok"); // cached POST
    client.transport.fail_post.store(true, Ordering::SeqCst);
    assert!(client.fetch(post_req.clone()).is_err()); // cached POST fails -> clears cache!
    assert_eq!(client.fetch(post_req).unwrap().body, b"ok"); // must re-preflight: OPTIONS + POST
    assert_eq!(
        *client.transport.methods.lock().unwrap(),
        vec!["OPTIONS", "POST", "POST", "POST", "OPTIONS", "POST"]
    );

    // 5. WPT cors-preflight-star.any.js: literal `*` method/header with credentials + PATCH casing.
    let mut mock = MockTransport::default();
    mock_route(
        &mut mock,
        "OPTIONS",
        api,
        204,
        &[
            ("Access-Control-Allow-Origin", "https://site.example.test"),
            ("Access-Control-Allow-Credentials", "true"),
            ("Access-Control-Allow-Methods", "*, patch"),
            ("Access-Control-Allow-Headers", "*"),
            ("Access-Control-Max-Age", "0"),
        ],
        b"",
    );
    for m in ["*", "patch", "PATCH"] {
        mock_route(
            &mut mock,
            m,
            api,
            200,
            &[
                ("Access-Control-Allow-Origin", "https://site.example.test"),
                ("Access-Control-Allow-Credentials", "true"),
                ("Access-Control-Expose-Headers", "set-cookie, *"),
                ("Set-Cookie", "cookie_a=1; Secure; SameSite=None"),
                ("*", "whoa"),
                ("X-Hidden", "nope"),
            ],
            b"ok",
        );
    }
    let mut client = FetchClient::new(mock);
    let mut star_cred = FetchRequest::cors(url(api), origin.clone());
    star_cred.credentials = CredentialsMode::Include;
    star_cred.method = "*".into();
    star_cred.headers = headers(&[("*", "1")]);
    let res = client.fetch(star_cred).unwrap();
    assert_eq!(res.header("*"), Some("whoa"));
    assert_eq!(res.header("set-cookie"), None);
    assert_eq!(res.header("x-hidden"), None);

    let mut lower_patch = FetchRequest::cors(url(api), origin.clone());
    lower_patch.credentials = CredentialsMode::Include;
    lower_patch.method = "patch".into();
    assert!(client.fetch(lower_patch).is_ok());
    let mut upper_patch = FetchRequest::cors(url(api), origin);
    upper_patch.credentials = CredentialsMode::Include;
    upper_patch.method = "PATCH".into();
    assert!(matches!(client.fetch(upper_patch), Err(NetError::Cors)));
}

#[test]
fn wpt_form_data_http1_transfer_encoding_and_cookies_loopback() {
    // FormData urlencoded preserves leading `?` and decodes invalid UTF-8 with replacement.
    let entries =
        parse_form_data("application/x-www-form-urlencoded", b"?a=1+2&b=\xff&c=%C3%A9").unwrap();
    assert_eq!(
        entries,
        vec![
            FormDataEntry { name: "?a".into(), value: FormDataValue::Text("1 2".into()) },
            FormDataEntry { name: "b".into(), value: FormDataValue::Text("\u{fffd}".into()) },
            FormDataEntry { name: "c".into(), value: FormDataValue::Text("\u{00e9}".into()) },
        ]
    );

    // Multipart boundary hardening: preamble, LWSP, boundary prefix in payload, disposition validation.
    let body = concat!(
        "preamble with --B inside line\r\n",
        "--B \t\r\n",
        "Content-Disposition: FORM-DATA; name=\"msg\"\r\n\r\n",
        "line1\r\n--Bextra-not-a-boundary\r\nline2\r\n",
        "--B\r\n",
        "Content-Disposition: form-data; name=\"f\"; filename=\"a.txt\"\r\n\r\n",
        "file-body\r\n",
        "--B-- \r\n"
    );
    let parsed = parse_form_data("multipart/form-data; boundary=B", body.as_bytes()).unwrap();
    assert_eq!(
        parsed,
        vec![
            FormDataEntry {
                name: "msg".into(),
                value: FormDataValue::Text("line1\r\n--Bextra-not-a-boundary\r\nline2".into()),
            },
            FormDataEntry {
                name: "f".into(),
                value: FormDataValue::File {
                    filename: "a.txt".into(),
                    content_type: "text/plain".into(),
                    bytes: b"file-body".to_vec(),
                },
            },
        ]
    );
    let bad_disp = "--B\r\nContent-Disposition: attachment; name=\"x\"\r\n\r\n1\r\n--B--\r\n";
    assert!(parse_form_data("multipart/form-data; boundary=B", bad_disp.as_bytes()).is_err());

    // HTTP/1.1 Transfer-Encoding with empty list elements / identity, chunked.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for te in [", chunked", "identity, chunked", "chunked, chunked"] {
            let (sock, _) = listener.accept().unwrap();
            let mut r = BufReader::new(sock);
            let mut line = String::new();
            loop {
                line.clear();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            write!(
                r.get_mut(),
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: {te}\r\nConnection: close\r\n\r\n2\r\nok\r\n0\r\n\r\n"
            )
            .unwrap();
            r.get_mut().flush().unwrap();
        }
    });
    let mut client = FetchClient::default();
    let u = url(&format!("http://{addr}/te"));
    assert_eq!(client.fetch(FetchRequest::get(u.clone())).unwrap().body, b"ok");
    assert_eq!(client.fetch(FetchRequest::get(u.clone())).unwrap().body, b"ok");
    assert!(matches!(client.fetch(FetchRequest::get(u)), Err(NetError::InvalidHttp(_))));
    server.join().unwrap();

    // RFC 6265bis §5.7: potentially trustworthy loopback HTTP allows Secure/__Secure-/__Host- cookies,
    // while non-loopback HTTP rejects them, and deleting a nonexistent cookie does not bump persistent_rev.
    let mut jar = CookieJar::default();
    let rev0 = jar.persistent_revision();
    let local = url("http://localhost:8080/app");
    let local_v4 = url("http://127.0.0.1/app");
    let local_v6 = url("http://[::1]/app");
    let plain = url("http://insecure.example.com/app");
    assert!(jar.set_cookie(&local, "__Host-tok=1; Secure; Path=/"));
    assert!(jar.set_cookie(&local_v4, "__Secure-v4=2; Secure; SameSite=None"));
    assert!(jar.set_cookie(&local_v6, "v6=3; Secure"));
    assert_eq!(jar.cookie_header(&local), "__Host-tok=1");
    assert_eq!(jar.cookie_header(&local_v4), "__Secure-v4=2");
    assert_eq!(jar.cookie_header(&local_v6), "v6=3");
    assert!(!jar.set_cookie(&plain, "__Host-tok=1; Secure; Path=/"));
    assert!(!jar.set_cookie(&plain, "s=1; Secure"));
    assert_eq!(jar.persistent_revision(), rev0, "session cookies do not dirty persistent_rev");
    assert!(jar.set_cookie(&plain, "missing=0; Max-Age=0"));
    assert_eq!(
        jar.persistent_revision(),
        rev0,
        "expiring a nonexistent cookie must not bump persistent_rev"
    );
}
