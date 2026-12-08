//! Wave 6 Net conformance tests: RFC 9112 / WPT `fetch/content-length/`
//! parsing & body framing truncation, plus WHATWG Fetch §4.2 dangling-markup
//! URL mitigation across ASCII tab, LF, and CR.

#![forbid(unsafe_code)]

use makepad_web_net::{
    parse_content_length, FetchClient, FetchRequest, MockTransport, RawHttpResponse, Url,
};

#[test]
fn w6_wpt_content_length_parsing_vectors() {
    // All 35 official WPT fetch/content-length/resources/content-lengths.json vectors:
    // Expected: Some(Some(n)) = valid numeric length, Some(None) = ignored (read to EOF),
    // None = conflicting/malformed network error.
    let cases: &[(&[&str], Option<Option<usize>>)] = &[
        (&["42"], Some(Some(42))),
        (&["42,42"], Some(Some(42))),
        (&["42", "42"], Some(Some(42))),
        (&["42", "42,42"], Some(Some(42))),
        (&["30"], Some(Some(30))),
        (&["30,30"], Some(Some(30))),
        (&["30", "30"], Some(Some(30))),
        (&["30", "30,30"], Some(Some(30))),
        (&["30,30", "30,30"], Some(Some(30))),
        (&["30,30,  30  ", "30  "], Some(Some(30))),
        (&["30,42", "30"], None),
        (&["30,42", "30,42"], None),
        (&["42,30"], None),
        (&["30,42"], None),
        (&["42", "30"], None),
        (&["30", "42"], None),
        (&["30,"], None),
        (&[",30"], None),
        (&["30", "\t"], None),
        (&["", "30"], None),
        (&["aaaah", "nah"], None),
        (&["aaaah, nah"], None),
        (&["aaaah", "aaaah"], Some(None)),
        (&["aaaah, aaaah"], Some(None)),
        (&["aaaah"], Some(None)),
        (&["42s"], Some(None)),
        (&["30s"], Some(None)),
        (&["-1"], Some(None)),
        (&["0x20"], Some(None)),
        (&["030"], Some(Some(30))),
        (&["030", "30"], None),
        (&["030, 30"], None),
        (&["\"30\""], Some(None)),
        (&["30", ",", "30"], None),
        (&[""], Some(None)),
    ];
    for &(vals, expected) in cases {
        let headers: Vec<(String, String)> = vals
            .iter()
            .map(|&v| ("Content-Length".to_string(), v.to_string()))
            .collect();
        let got = parse_content_length(&headers).ok();
        assert_eq!(got, expected, "Content-Length mismatch for {vals:?}");
    }
}

#[test]
fn w6_fetch_enforces_content_length_truncation_and_conflicts() {
    let url = Url::parse("https://example.test/cl").unwrap();
    let mut mock = MockTransport::default();
    let mut res = RawHttpResponse::new(200, b"PASS\nbut FAIL if this is in the body.".to_vec());
    res.headers.push(("Content-Length".into(), "4".into()));
    mock.insert("GET", &url, res);

    let mut client = FetchClient::new(mock);
    let out = client.fetch(FetchRequest::get(url.clone())).unwrap();
    assert_eq!(out.body, b"PASS");

    // Conflicting duplicate Content-Length headers must fail fetch.
    let bad_url = Url::parse("https://example.test/cl-bad").unwrap();
    let mut bad_res = RawHttpResponse::new(200, b"abcd".to_vec());
    bad_res.headers.push(("Content-Length".into(), "3".into()));
    bad_res.headers.push(("Content-Length".into(), "4".into()));
    client.transport.insert("GET", &bad_url, bad_res);
    assert!(client.fetch(FetchRequest::get(bad_url)).is_err());
}

#[test]
fn w6_dangling_markup_mitigation_tab_lf_cr() {
    let should_allow = [
        "/images/green-1x1.png",
        "/images/gre\nen-1x1.png",
        "/images/gre\ten-1x1.png",
        "/images/gre\ren-1x1.png",
        "/images/green-1x1.png?img=<",
        "/images/green-1x1.png?img=&lt;",
        "/images/green-1x1.png?img=%3C",
        "/images/gr\neen-1x1.png?img=%3C",
        "/images/gr\reen-1x1.png?img=%3C",
        "/images/gr\teen-1x1.png?img=%3C",
        "\n/images/green-1x1.png?img=<",
    ];
    for u in should_allow {
        assert!(!Url::contains_dangling_markup(u), "should allow {u:?}");
    }
    let should_block = [
        "/images/gre\nen-1x1.png?img=<",
        "/images/gre\ren-1x1.png?img=<",
        "/images/gre\ten-1x1.png?img=<",
        "/images/green-1x1.png?<\n=block",
        "/images/green-1x1.png?<\r=block",
        "/images/green-1x1.png?<\t=block",
    ];
    for u in should_block {
        assert!(Url::contains_dangling_markup(u), "should block {u:?}");
    }
}
