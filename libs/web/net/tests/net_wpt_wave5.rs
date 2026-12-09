//! Wave 5 Net conformance tests: WHATWG URL opaque-path resolution & IPv4/IPv6,
//! official WPT `fetch/data-urls/resources/data-urls.json` vectors, WHATWG Fetch
//! forbidden/CORS-safelisted header predicates, arbitrary-precision Range header
//! validation, and `multipart/form-data` + `application/x-www-form-urlencoded`.

#![forbid(unsafe_code)]

use makepad_web_net::{
    extract_multipart_boundary, is_cors_safelisted_request_header,
    is_cors_safelisted_response_header, is_forbidden_method, is_forbidden_request_header,
    is_forbidden_response_header, normalize_method, parse_form_data, serialize_multipart,
    FetchClient, FetchRequest, FormDataEntry, FormDataValue, MimeType, MockTransport, Url,
};

#[test]
fn w5_url_opaque_base_resolution_and_ipv4_hex() {
    let about = Url::parse("about:blank").unwrap();
    assert_eq!(Url::parse_with_base("", &about).unwrap().as_str(), "about:blank");
    assert_eq!(Url::parse_with_base("#sec", &about).unwrap().as_str(), "about:blank#sec");
    assert_eq!(Url::parse_with_base("?a=1", &about).unwrap().as_str(), "about:blank?a=1");
    assert_eq!(Url::parse_with_base("?a=1#h", &about).unwrap().as_str(), "about:blank?a=1#h");
    assert!(Url::parse_with_base("rel", &about).is_err());

    let data = Url::parse("data:text/plain,hello?k=v#old").unwrap();
    assert_eq!(Url::parse_with_base("", &data).unwrap().as_str(), "data:text/plain,hello?k=v");
    assert_eq!(Url::parse_with_base("#new", &data).unwrap().as_str(), "data:text/plain,hello?k=v#new");
    assert_eq!(Url::parse_with_base("?x=2", &data).unwrap().as_str(), "data:text/plain,hello?x=2");
    assert!(Url::parse_with_base("foo", &data).is_err());

    // Uppercase 0X hex IPv4 component and dangling-markup helper.
    assert_eq!(Url::parse("http://0X7f.0.0.1/").unwrap().as_str(), "http://127.0.0.1/");
    assert!(Url::contains_dangling_markup("https://example.com/a\n?b=<img"));
    assert!(!Url::contains_dangling_markup("https://example.com/a?b=c"));
}

#[test]
fn w5_wpt_data_url_processing_vectors() {
    let mut client = FetchClient::new(MockTransport::default());
    // Official WPT fetch/data-urls/resources/data-urls.json vectors:
    let cases: &[(&str, Option<(&str, &[u8])>)] = &[
        ("data://test/,X", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data://test:test/,X", None),
        ("data:,X", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:", None),
        ("data:text/html", None),
        ("data:text/html    ;charset=x   ", None),
        ("data:,", Some(("text/plain;charset=US-ASCII", b""))),
        ("data:,X#X", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:,%FF", Some(("text/plain;charset=US-ASCII", &[255]))),
        ("data:text/plain,X", Some(("text/plain", b"X"))),
        ("data:text/plain ,X", Some(("text/plain", b"X"))),
        ("data:text/plain%20,X", Some(("text/plain%20", b"X"))),
        ("data:text/plain\x0c,X", Some(("text/plain%0c", b"X"))),
        ("data:text/plain%0C,X", Some(("text/plain%0c", b"X"))),
        ("data:text/plain;,X", Some(("text/plain", b"X"))),
        ("data:;x=x;charset=x,X", Some(("text/plain;x=x;charset=x", b"X"))),
        ("data:;x=x,X", Some(("text/plain;x=x", b"X"))),
        ("data:IMAGE/gif;CHARSET=x,%C2%B1", Some(("image/gif;charset=x", &[194, 177]))),
        ("data: ,%FF", Some(("text/plain;charset=US-ASCII", &[255]))),
        ("data:%20,%FF", Some(("text/plain;charset=US-ASCII", &[255]))),
        ("data:\x0c,%FF", Some(("text/plain;charset=US-ASCII", &[255]))),
        ("data:\0,%FF", Some(("text/plain;charset=US-ASCII", &[255]))),
        ("data:text / html,X", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:\u{2020}/\u{2020},X", Some(("%e2%80%a0/%e2%80%a0", b"X"))),
        ("data:text/plain;a=\",\",X", Some(("text/plain;a=\"\"", &[34, 44, 88]))),
        ("data:text/plain;a=%2C,X", Some(("text/plain;a=%2C", b"X"))),
        ("data:;base64;base64,WA", Some(("text/plain", b"X"))),
        ("data:x/x;base64;base64,WA", Some(("x/x", b"X"))),
        ("data:x/x;base64;charset=x,WA", Some(("x/x;charset=x", b"WA"))),
        ("data:x/x;base64;charset=x;base64,WA", Some(("x/x;charset=x", b"X"))),
        ("data:x/x;base64;base64x,WA", Some(("x/x", b"WA"))),
        ("data:;base64,W%20A", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:;base64,W%0CA", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:; base64,WA", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:;  base64,WA", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:  ;charset=x   ;  base64,WA", Some(("text/plain;charset=x", b"X"))),
        ("data:;base64;,WA", Some(("text/plain", b"WA"))),
        ("data:;base64 ,WA", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:;base64   ,WA", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:;base 64,WA", Some(("text/plain", b"WA"))),
        ("data:;BASe64,WA", Some(("text/plain;charset=US-ASCII", b"X"))),
        ("data:;%62ase64,WA", Some(("text/plain", b"WA"))),
        ("data:%3Bbase64,WA", Some(("text/plain;charset=US-ASCII", b"WA"))),
        ("data:;charset=x,X", Some(("text/plain;charset=x", b"X"))),
        ("data:; charset=x,X", Some(("text/plain;charset=x", b"X"))),
        ("data:;charset =x,X", Some(("text/plain", b"X"))),
        ("data:;charset= x,X", Some(("text/plain;charset=\" x\"", b"X"))),
        ("data:;charset=,X", Some(("text/plain", b"X"))),
        ("data:;charset,X", Some(("text/plain", b"X"))),
        ("data:;charset=\"x\",X", Some(("text/plain;charset=x", b"X"))),
        ("data:;CHARSET=\"X\",X", Some(("text/plain;charset=X", b"X"))),
    ];
    for &(input, expected) in cases {
        let fetched = Url::parse(input).ok().and_then(|u| client.fetch(FetchRequest::get(u)).ok());
        match (fetched, expected) {
            (None, None) => {}
            (Some(res), Some((exp_mime, exp_body))) => {
                assert_eq!(res.content_type(), Some(exp_mime), "mime mismatch for {input:?}");
                assert_eq!(res.body.as_slice(), exp_body, "body mismatch for {input:?}");
            }
            (got, exp) => panic!("mismatch for {input:?}: got={got:?}, expected={exp:?}"),
        }
    }
}

#[test]
fn w5_fetch_cors_safelist_and_forbidden_headers() {
    assert!(is_forbidden_method("CONNECT"));
    assert!(is_forbidden_method("trace"));
    assert!(is_forbidden_method("Track"));
    assert!(!is_forbidden_method("PATCH"));
    assert_eq!(normalize_method("post").unwrap(), "POST");
    assert_eq!(normalize_method("patch").unwrap(), "patch");
    assert!(normalize_method("TRACE").is_err());

    assert!(is_forbidden_request_header("Sec-Fetch-Site", "same-origin"));
    assert!(is_forbidden_request_header("Proxy-Authorization", "Basic x"));
    assert!(is_forbidden_request_header("Set-Cookie", "a=1"));
    assert!(is_forbidden_request_header("X-HTTP-Method-Override", "GET, trace"));
    assert!(!is_forbidden_request_header("X-HTTP-Method-Override", "PUT"));
    assert!(is_forbidden_response_header("set-cookie"));
    assert!(is_forbidden_response_header("Set-Cookie2"));
    assert!(!is_forbidden_response_header("Content-Type"));

    // Arbitrary-precision Range bounds (including > u64::MAX).
    assert!(is_cors_safelisted_request_header("Range", "bytes=0-10"));
    assert!(is_cors_safelisted_request_header(
        "Range",
        "bytes=0-999999999999999999999999999999"
    ));
    assert!(!is_cors_safelisted_request_header(
        "Range",
        "bytes=999999999999999999999999999999-10"
    ));
    assert!(!is_cors_safelisted_request_header("Range", "bytes=-500"));
    assert!(is_cors_safelisted_request_header("Content-Type", "text/plain; charset=utf-8"));
    assert!(!is_cors_safelisted_request_header("Content-Type", "application/json"));
    assert!(is_cors_safelisted_response_header("Cache-Control"));
    assert!(!is_cors_safelisted_response_header("X-Custom"));
}

#[test]
fn w5_form_data_multipart_and_mime_boundary_edge_cases() {
    // WPT fetch/content-type/formdata.any.js boundary vectors:
    for (ct, expected) in [
        ("multipart/form-data;BOUNDARY=b", "b"),
        ("multipart/form-data;boundary=\"a\\\"b\"", "a\"b"),
        ("multipart/form-data;boundary=;boundary=b", "b"),
        ("multipart/form-data;boundary= ;boundary=b", "b"),
        ("multipart/form-data;boundary=b;BOUNDARY=c", "b"),
    ] {
        assert_eq!(extract_multipart_boundary(ct).as_deref(), Some(expected), "ct={ct}");
        let body = format!(
            "--{expected}\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n1\r\n--{expected}--\r\n"
        );
        let parsed = parse_form_data(ct, body.as_bytes()).unwrap();
        assert_eq!(
            parsed,
            vec![FormDataEntry { name: "x".into(), value: FormDataValue::Text("1".into()) }]
        );
    }
    assert!(MimeType::parse("multipart/ form-data;boundary=b").is_none());
    assert!(parse_form_data("application/ x-www-form-urlencoded", b"x=1").is_err());

    // Round-trip serialization with text + file entries.
    let entries = vec![
        FormDataEntry { name: "a".into(), value: FormDataValue::Text("line1\nline2".into()) },
        FormDataEntry {
            name: "f".into(),
            value: FormDataValue::File {
                filename: "hello.txt".into(),
                content_type: "text/plain".into(),
                bytes: b"abc".to_vec(),
            },
        },
    ];
    let wire = serialize_multipart(&entries, "BOUND");
    let decoded = parse_form_data("multipart/form-data; boundary=BOUND", &wire).unwrap();
    assert_eq!(decoded[0].value, FormDataValue::Text("line1\r\nline2".into()));
    assert_eq!(decoded[1], entries[1]);

    // application/x-www-form-urlencoded parsing.
    let form = parse_form_data("application/x-www-form-urlencoded", b"a=1+2&b=%C3%A9").unwrap();
    assert_eq!(
        form,
        vec![
            FormDataEntry { name: "a".into(), value: FormDataValue::Text("1 2".into()) },
            FormDataEntry { name: "b".into(), value: FormDataValue::Text("\u{00e9}".into()) },
        ]
    );
}
