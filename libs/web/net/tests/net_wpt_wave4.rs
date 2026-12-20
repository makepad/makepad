use makepad_web_net::{
    FetchClient, FetchRequest, Headers, MimeType, MockTransport, RawHttpResponse, Url,
};

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
}

fn mock_route(
    mock: &mut MockTransport,
    method: &str,
    u: &str,
    status: u16,
    hdrs: &[(&str, &str)],
    body: &[u8],
) {
    mock.insert(
        method,
        &url(u),
        RawHttpResponse {
            status,
            status_text: None,
            headers: headers(hdrs),
            body: body.to_vec(),
        },
    );
}

#[test]
fn mime_type_whatwg_classification_and_formdata_boundary_vectors() {
    // WHATWG MIME Sniffing §4.6 JSON MIME types (matching WPT json-module/invalid-content-type).
    for valid in [
        "application/json",
        "text/json",
        "APPLICATION/JSON; charset=utf-8",
        "application/vnd.api+json",
        "text/html+json",
        "image/svg+json",
        "application/ld+json; profile=\"http://example.test\"",
    ] {
        let m = MimeType::parse(valid).unwrap_or_else(|| panic!("expected valid MIME: {valid}"));
        assert!(m.is_json(), "expected JSON MIME: {valid}");
    }
    for invalid_json in [
        "application/json+protobuf",
        "application/json+blah",
        "text/x-json",
        "text/json+blah",
        "application/blahjson",
        "image/json",
        "text/html+json+xml",
        "text/javascript",
    ] {
        let m = MimeType::parse(invalid_json).unwrap();
        assert!(!m.is_json(), "expected non-JSON MIME: {invalid_json}");
    }
    for unparseable in [
        "text+json",
        "text/json/json",
        "applic ation/vnd.api+json",
        "application/vnd(api+json",
        "/vnd.api+json",
    ] {
        assert!(MimeType::parse(unparseable).is_none(), "expected parse failure: {unparseable}");
    }

    // XML, HTML, JavaScript predicates.
    assert!(MimeType::parse("text/xml").unwrap().is_xml());
    assert!(MimeType::parse("application/xhtml+xml").unwrap().is_xml());
    assert!(MimeType::parse("image/svg+xml").unwrap().is_xml());
    assert!(!MimeType::parse("text/html").unwrap().is_xml());
    assert!(MimeType::parse("text/html; charset=utf-8").unwrap().is_html());
    assert!(MimeType::parse("text/javascript").unwrap().is_javascript());
    assert!(MimeType::parse("application/x-javascript").unwrap().is_javascript());
    assert!(MimeType::parse("text/javascript1.5").unwrap().is_javascript());
    assert!(!MimeType::parse("application/json").unwrap().is_javascript());

    // WPT fetch/content-type/formdata.any.js boundary extraction vectors.
    for (ct, expected) in [
        ("multipart/form-data;BOUNDARY=b", "b"),
        ("multipart/form-data;boundary=\"a\\\"b\"", "a\"b"),
        ("multipart/form-data;boundary=;boundary=b", "b"),
        ("multipart/form-data;boundary= ;boundary=b", "b"),
        ("multipart/form-data;boundary=b;BOUNDARY=c", "b"),
    ] {
        let m = MimeType::parse(ct).unwrap();
        assert_eq!(m.essence(), "multipart/form-data");
        assert_eq!(m.parameter("boundary"), Some(expected), "ct={ct}");
    }
}

#[test]
fn cors_max_age_overflow_is_capped_and_http_whitespace_trimmed() {
    let origin = url("https://app.example.test").origin();
    let target = "https://api.other.test/items";
    let mut mock = MockTransport::default();
    mock_route(
        &mut mock,
        "OPTIONS",
        target,
        204,
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "PUT,\tPATCH"),
            ("Access-Control-Allow-Headers", "\tX-Custom , X-Other "),
            ("Access-Control-Max-Age", "999999999999999999999999"),
        ],
        b"",
    );
    mock_route(
        &mut mock,
        "PUT",
        target,
        200,
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Expose-Headers", " X-Visible ,\tX-Also "),
            ("X-Visible", "1"),
            ("X-Also", "2"),
            ("X-Hidden", "3"),
        ],
        b"ok",
    );

    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::cors(url(target), origin);
    req.method = "PUT".into();
    req.headers = headers(&[("X-Custom", "1"), ("Content-Type", " text/plain ")]);

    // First call triggers OPTIONS preflight + PUT.
    let res1 = client.fetch(req.clone()).unwrap();
    assert_eq!(res1.body, b"ok");
    assert_eq!(res1.header("x-visible"), Some("1"));
    assert_eq!(res1.header("x-also"), Some("2"));
    assert_eq!(res1.header("x-hidden"), None);
    assert_eq!(client.transport.requests().len(), 2);

    // Second call reuses the cached preflight (proving huge Max-Age was capped instead of dropped).
    let res2 = client.fetch(req).unwrap();
    assert_eq!(res2.body, b"ok");
    assert_eq!(client.transport.requests().len(), 3);
}

#[test]
fn cors_redirect_a_to_b_to_a_taints_origin_per_fetch_4_4_step_11() {
    let origin_a = url("https://a.example.test").origin();
    let mut mock = MockTransport::default();
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/start",
        302,
        &[("Location", "https://b.other.test/hop")],
        b"",
    );
    mock_route(
        &mut mock,
        "GET",
        "https://b.other.test/hop",
        302,
        &[
            ("Access-Control-Allow-Origin", "https://a.example.test"),
            ("Location", "https://a.example.test/end"),
        ],
        b"",
    );
    mock_route(
        &mut mock,
        "GET",
        "https://a.example.test/end",
        200,
        &[("Access-Control-Allow-Origin", "null")],
        b"tainted-ok",
    );

    let mut client = FetchClient::new(mock);
    let res = client
        .fetch(FetchRequest::cors(url("https://a.example.test/start"), origin_a))
        .unwrap();
    assert_eq!(res.body, b"tainted-ok");
    assert!(res.cross_origin_chain);
    assert!(!res.is_same_origin_chain());
    let reqs = client.transport.requests();
    assert_eq!(reqs.len(), 3);
    // Final hop back to A carries tainted `Origin: null` per Fetch §4.4 step 11.
    let final_origin = reqs[2]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
        .map(|(_, v)| v.as_str());
    assert_eq!(final_origin, Some("null"));
}
