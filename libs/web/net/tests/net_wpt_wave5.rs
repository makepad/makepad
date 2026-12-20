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
fn address_equality_matches_serialization_including_empty_components() {
    let mut urls: Vec<_> = [
        "about:blank", "about:blank", "about:blank#", "about:blank?",
        "data:,a#b#c", "data:,a", "blob:https://example.org/a#b",
        "http://127.0.0.1/", "http://0x7f.1:80/#p", "http://127.0.0.1:90/",
        "https://[::1]/a", "https://[::1]/a?", "https://[::1]/a#",
        "https://a:b@[::1]/a", "https://a@[::1]/a", "https://x:b@[::1]/a",
        "file:///a", "file:///a#b", "foo:/.//a", "foo://a", "foo:/a", "foo:a",
    ].map(|s| Url::parse(s).unwrap()).into();
    assert!(!urls[0].origin().same_origin(&urls[1].origin()));
    let mut encoded = urls[12].clone();
    encoded.set_pathname("/a#b");
    encoded.set_search("?x#y");
    urls.push(encoded);
    for a in &urls {
        let text = a.to_string();
        let bare = text.split('#').next().unwrap();
        assert_eq!(a.without_fragment(), bare);
        let mut stripped = a.clone();
        stripped.set_username("");
        stripped.set_password("");
        stripped.set_hash("");
        assert_eq!(a.without_credentials_and_fragment(), stripped.to_string());
        for b in &urls {
            let other = b.to_string();
            assert_eq!(a == b, text == other, "{text} and {other}");
            assert_eq!(a.eq_excluding_fragment(b), Some(bare) == other.split('#').next(), "{text} and {other}");
        }
    }
}

#[test]
fn w5_url_opaque_base_resolution_and_ipv4_hex() {
    let about = Url::parse("about:blank").unwrap();
    // An opaque-path base resolves fragment-only input and nothing else.
    assert!(Url::parse_with_base("", &about).is_err());
    assert_eq!(Url::parse_with_base("#sec", &about).unwrap().as_str(), "about:blank#sec");
    assert!(Url::parse_with_base("?a=1", &about).is_err());
    assert!(Url::parse_with_base("rel", &about).is_err());

    let data = Url::parse("data:text/plain,hello?k=v#old").unwrap();
    assert!(Url::parse_with_base("", &data).is_err());
    assert_eq!(Url::parse_with_base("#new", &data).unwrap().as_str(), "data:text/plain,hello?k=v#new");
    assert!(Url::parse_with_base("?x=2", &data).is_err());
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

#[test]
fn percent_decoding_distinguishes_form_and_url_data() {
    use makepad_web_net::url::{percent_decode, percent_decode_bytes, UrlSearchParams};
    assert_eq!(percent_decode_bytes("x+%2B%ff%2%zz%"), b"x++\xff%2%zz%");
    assert_eq!(percent_decode("%41+%2b%ff"), "A++�");
    let form = UrlSearchParams::parse_urlencoded_bytes(b"x+%2B=%2b+%FF&y=%2%zz%");
    assert_eq!(form.get("x +"), Some("+ �"));
    assert_eq!(form.get("y"), Some("%2%zz%"));
}

#[test]
fn multipart_boundary_with_preamble_and_mixed_line_endings() {
    let source = b"preamble\n--b \t\nContent-Disposition: form-data; name=x\n\n\
        a\r\n--b-mid\n--b \r\nContent-Disposition: form-data; name=y\r\n\r\nb\r\n--b--\t";
    let parts = parse_form_data("multipart/form-data; boundary=b", source).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].value, FormDataValue::Text("a\r\n--b-mid".into()));
    assert_eq!(parts[1].value, FormDataValue::Text("b".into()));
}

#[test]
fn mime_and_form_parameters_keep_their_distinct_whitespace_and_escape_rules() {
    let mime = MimeType::parse("text/plain; flag; name =a; name= b ; blank=; b=\"\"; quoted=\"x;y\\").unwrap();
    assert_eq!(mime.parameter("name"), Some(" b"));
    assert_eq!(mime.parameter("blank"), None);
    assert_eq!(mime.parameter("b"), Some(""));
    assert_eq!(mime.parameter("quoted"), Some("x;y\\"));

    let body = b"--x\r\nContent-Disposition: form-data; flag; name = \"a;b\"; name=c; FILENAME = \"d\\\";e\"; filename=f\r\n\r\none\r\n--x\r\nContent-Disposition: form-data; name=; filename=\"a\\\r\n\r\ntwo\r\n--x--";
    let parts = parse_form_data("multipart/form-data;boundary=x", body).unwrap();
    assert_eq!(parts.len(), 2);
    for (part, name, filename, bytes) in [(&parts[0], "a;b", "d\";e", "one"), (&parts[1], "", "a", "two")] {
        assert_eq!(part.name, name);
        assert_eq!(part.value, FormDataValue::File {
            filename: filename.into(), content_type: "text/plain".into(), bytes: bytes.as_bytes().to_vec(),
        });
    }
}

#[test]
fn multipart_escapes_names_preserves_binary_and_always_closes() {
    assert_eq!(serialize_multipart(&[], "z"), b"--z--\r\n");
    let entries = [
        FormDataEntry { name: "a\nb\"".into(), value: FormDataValue::Text("x\ry\r\nz\n".into()) },
        FormDataEntry {
            name: "ä".into(),
            value: FormDataValue::File { filename: "c\n\"".into(), content_type: String::new(), bytes: vec![0, 255] },
        },
    ];
    let expected = concat!(
        "--z\r\nContent-Disposition: form-data; name=\"a%0D%0Ab%22\"\r\n\r\nx\r\ny\r\nz\r\n\r\n",
        "--z\r\nContent-Disposition: form-data; name=\"ä\"; filename=\"c%0A%22\"\r\n",
        "Content-Type: application/octet-stream\r\n\r\n",
    );
    let mut wire = expected.as_bytes().to_vec();
    wire.extend_from_slice(b"\0\xff\r\n--z--\r\n");
    assert_eq!(serialize_multipart(&entries, "z"), wire);
}

#[test]
fn download_names_handle_escaped_quotes_extensions_and_repeated_parameters() {
    use makepad_web_net::mime::disposition_filename;
    let header = "attachment; filename=\"a;\\\"b\"";
    assert_eq!(disposition_filename(header).as_deref(), Some("a;\"b"));
    let header = "attachment; filename*=utf-8'en'%E2%82%AC+file; filename=plain";
    assert_eq!(disposition_filename(header).as_deref(), Some("€+file"));
    let header = "attachment; filename=x; filename=y; filename*=utf-8''%FF";
    assert_eq!(disposition_filename(header).as_deref(), Some("y"));
    let header = "attachment; filename*=iso-8859-1''cafe%E9";
    assert_eq!(disposition_filename(header).as_deref(), Some("cafeé"));
    assert_eq!(disposition_filename("attachment; filename=a; flag"), None);
}
