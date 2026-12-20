use makepad_web_net::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}
fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}
fn header<'a>(fields: &'a Headers, k: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(k))
        .map(|(_, v)| v.as_str())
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
fn url_parse_and_relative_resolution() {
    for (input, expected) in [
        (
            "https://example.com:443/a/b/../c?x=1#h",
            "https://example.com/a/c?x=1#h",
        ),
        ("\tHTTP://EXAMPLE.COM:80", "http://example.com/"),
        ("http:example.test/a", "http://example.test/a"),
        ("http://[::ffff:192.0.2.1]/", "http://[::ffff:c000:201]/"),
        ("custom:space ?q", "custom:space%20?q"),
        ("http://[0:0:0:0:0:0:0:1]:8080/api", "http://[::1]:8080/api"),
        (
            "https://a@b:p@EXAMPLE.test:00081",
            "https://a%40b:p@example.test:81/",
        ),
        ("https://%65xample.test/a b", "https://example.test/a%20b"),
        (
            "https://example.test/é?q='é'#a b",
            "https://example.test/%C3%A9?q=%27%C3%A9%27#a%20b",
        ),
        ("http://0x7f.01", "http://127.0.0.1/"),
        ("http://2130706433/", "http://127.0.0.1/"),
        ("http://127.1./", "http://127.0.0.1/"),
        ("http://a.test/1/%2e%2E/3", "http://a.test/3"),
        ("https://a.test/%2F/", "https://a.test/%2F/"),
        ("https://BÜCHER.test/", "https://xn--bcher-kva.test/"),
        ("https://例え。テスト", "https://xn--r8jz45g.xn--zckzah/"),
        ("s://Mixed/one", "s://Mixed/one"),
        ("s://host", "s://host"),
        ("s:/a/..//b", "s:/.//b"),
        ("file://localhost/C|/a/../../x", "file:///C:/x"),
        ("file://C:/dir", "file:///C:/dir"),
        ("data:,Hi there", "data:,Hi there"),
    ] {
        assert_eq!(url(input).as_str(), expected, "absolute {input}");
    }
    let base = url("https://example.test/a/b?old#h");
    for (input, expected) in [
        ("//cdn.test/img.png", "https://cdn.test/img.png"),
        ("/a/b", "https://example.test/a/b"),
        ("../c", "https://example.test/c"),
        ("./", "https://example.test/a/"),
        ("?q=2", "https://example.test/a/b?q=2"),
        ("#frag", "https://example.test/a/b?old#frag"),
        ("", "https://example.test/a/b?old"),
        ("?", "https://example.test/a/b?"),
        ("#", "https://example.test/a/b?old#"),
        ("..", "https://example.test/"),
        ("../..//c", "https://example.test//c"),
        ("https:c", "https://example.test/a/c"),
        ("child\\next", "https://example.test/a/child/next"),
        ("http://else.test", "http://else.test/"),
        ("//host.test:0", "https://host.test:0/"),
        ("a//b/.", "https://example.test/a/a//b/"),
    ] {
        assert_eq!(
            Url::parse_with_base(input, &base).unwrap().as_str(),
            expected,
            "relative {input}"
        );
    }
    for bad in [
        "relative",
        "1://host",
        "http://",
        "http://[]",
        "http://[::1",
        "http://[::1]x",
        "https://a:65536",
        "http://a:+1",
        "http://a%2fb",
        "http://%ff",
        "http://a.1",
        "http://1.2.3.256",
        "http://4294967296",
        "http://09",
        "http://1.2.3.4.5",
    ] {
        assert!(Url::parse(bad).is_err(), "accepted {bad}");
    }
    assert!(Url::parse_with_base("x", &url("data:,hi")).is_err());
    let q = url("http://x.test/??a=1&x=a+b&x=%2B&bad=%ff&flag&&").search_params();
    assert_eq!(
        q,
        [("?a", "1"), ("x", "a b"), ("x", "+"), ("bad", "�"), ("flag", "")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
    );
    let mut params = UrlSearchParams::parse("?x=1&k=2&x=3");
    params.set("x", "a b+");
    params.append("~", "✓");
    assert_eq!(params.to_string(), "x=a+b%2B&k=2&%7E=%E2%9C%93");
}

#[test]
fn origin_and_cors_checks() {
    let source = url("https://one.example.test").origin();
    assert!(source.same_origin(&url("HTTPS://ONE.example.test:443/x").origin()));
    for s in [
        "https://one.example.test:8443",
        "http://one.example.test",
        "https://two.example.test",
    ] {
        assert!(!source.same_origin(&url(s).origin()), "{s}");
    }
    assert!(source.same_site(&url("https://two.example.test:80").origin()));
    assert!(!source.same_site(&url("http://one.example.test").origin()));
    let opaque = url("data:,same");
    assert_eq!(opaque.origin(), opaque.clone().origin());
    assert_ne!(opaque.origin(), url("data:,same").origin());
    let psl = PublicSuffixList::from_rules("co.uk\ngithub.io\n*.ck\n!www.ck");
    for (a, b, expect) in [
        ("a.x.co.uk", "x.co.uk", true),
        ("a.co.uk", "b.co.uk", false),
        ("a.github.io", "b.github.io", false),
        ("a.foo.ck", "b.foo.ck", false),
        ("x.www.ck", "www.ck", true),
    ] {
        assert_eq!(
            url(&format!("https://{a}"))
                .origin()
                .same_site_with(&url(&format!("https://{b}")).origin(), &psl),
            expect
        );
    }
    let wildcard = headers(&[("Access-Control-Allow-Origin", "*")]);
    assert!(cors::check_origin(&wildcard, &source, CredentialsMode::Omit).is_ok());
    assert!(cors::check_origin(&wildcard, &source, CredentialsMode::Include).is_err());
    let address = "https://api.example.test/items";
    let common = [
        ("access-control-allow-origin", "https://one.example.test"),
        ("access-control-allow-credentials", "true"),
    ];
    let mut allowed = common.to_vec();
    allowed.extend([
        ("access-control-allow-methods", "PUT"),
        ("access-control-allow-headers", "x-name"),
        ("access-control-max-age", "60"),
    ]);
    let mut mock = MockTransport::default();
    mock_route(&mut mock, "OPTIONS", address, 204, &allowed, b"");
    mock_route(&mut mock, "PUT", address, 200, &common, b"ok");
    let mut client = SharedFetchClient::new(mock,NetLimits::default());
    let mut request = FetchRequest::cors(url(address), source);
    request.credentials = CredentialsMode::Include;
    request.method = "PUT".into();
    request.headers = headers(&[("X-Name", "value")]);
    client
        .cookies.lock().unwrap()
        .set_cookie(&request.url, "key=val; Secure; SameSite=None");
    for _ in 0..2 {
        assert_eq!(client.fetch(request.clone()).unwrap().body, b"ok");
    }
    let sent = client.transport.requests();
    assert_eq!(
        sent.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(),
        ["OPTIONS", "PUT", "PUT"]
    );
    assert_eq!(header(&sent[0].headers, "cookie"), None);
    assert_eq!(
        header(&sent[0].headers, "access-control-request-headers"),
        Some("x-name")
    );
    assert_eq!(header(&sent[1].headers, "cookie"), Some("key=val"));
    request.headers.push(("Authorization".into(), "demo".into()));
    assert!(matches!(client.fetch(request), Err(NetError::Cors)));
    assert_eq!(client.transport.requests().last().unwrap().method, "OPTIONS");

    // A no-CORS subresource crosses origins with no preflight and no
    // Access-Control-Allow-Origin, sends no cookies and keeps none.
    let image = "https://cdn.other.test/dot.png";
    mock_route(
        &mut client.transport,
        "GET",
        image,
        200,
        &[("Content-Type", "image/png"), ("Set-Cookie", "tracked=1; Secure")],
        b"png",
    );
    client.cookies.lock().unwrap().set_cookie(&url(image), "lax=1; Secure");
    let before = client.transport.requests().len();
    let origin = url("https://one.example.test").origin();
    let response = client.fetch(FetchRequest::no_cors(url(image), origin)).unwrap();
    assert_eq!(response.body, b"png", "the cross-origin picture is readable");
    assert_eq!(response.header("CONTENT-TYPE"), Some("image/png"), "header names match without case");
    assert_eq!(response.content_type(), Some("image/png"));
    assert_eq!(response.header("x-missing"), None);
    let sent = client.transport.requests();
    assert_eq!(sent.len(), before + 1, "no preflight");
    assert_eq!(header(&sent[before].headers, "origin"), None);
    assert_eq!(header(&sent[before].headers, "cookie"), None, "no cross-site cookies");
    assert_eq!(client.cookies.lock().unwrap().cookie_header(&url(image)), "lax=1", "no cross-site Set-Cookie");

    // The credentials mode controls network cookie processing. CORS controls
    // whether the resulting response is exposed to the caller.
    mock_route(&mut client.transport, "GET", image, 302, &[
        ("Location", "/next"), ("Set-Cookie", "session=1; SameSite=None; Secure"),
        ("Set-Cookie", "strict=1; SameSite=Strict; Secure"),
    ], b"");
    let mut credentialed = FetchRequest::cors(url(image), url("https://one.example.test").origin());
    credentialed.credentials = CredentialsMode::Include;
    assert!(matches!(client.fetch(credentialed), Err(NetError::Cors)));
    assert_eq!(client.cookies.lock().unwrap().cookie_header(&url(image)), "lax=1; session=1");
}

#[test]
fn data_and_about_urls() {
    let mut client = FetchClient::new(MockTransport::default());
    for (s, mime, body) in [
        (
            "data:text/html;charset=utf-8,%3Ch1%3EHi%3C%2Fh1%3E",
            "text/html;charset=utf-8",
            &b"<h1>Hi</h1>"[..],
        ),
        ("data:image/png;base64,iVBO%20Rw%0A", "image/png", &b"\x89PNG"[..]),
        (
            "data:,a+b?x#ignored",
            "text/plain;charset=US-ASCII",
            &b"a+b?x"[..],
        ),
        ("data://ignored,hi", "text/plain;charset=US-ASCII", &b"hi"[..]),
        ("data:;base64,", "text/plain;charset=US-ASCII", &b""[..]),
        ("about:blank", "text/html;charset=utf-8", &b""[..]),
        ("about:srcdoc", "text/html;charset=utf-8", &b""[..]),
    ] {
        let res = client.fetch(FetchRequest::get(url(s))).unwrap();
        assert_eq!(header(&res.headers, "content-type"), Some(mime));
        assert_eq!(res.body, body);
    }
    for s in [
        "data:no-comma",
        "data:;base64,A",
        "data:;base64,A===",
        "data:;base64,Q=QQ",
        "data:;base64,QQ=",
    ] {
        assert!(
            matches!(
                client.fetch(FetchRequest::get(url(s))),
                Err(NetError::InvalidDataUrl)
            ),
            "{s}"
        );
    }
    let owner = Origin::opaque();
    let blob = client
        .blobs
        .register(&owner, "text/plain", b"blob".into())
        .unwrap();
    let req = FetchRequest::cors(Url::parse_with_base("#f", &blob).unwrap(), owner.clone());
    assert_eq!(client.fetch(req.clone()).unwrap().body, b"blob");
    assert!(matches!(
        client.fetch(FetchRequest::cors(blob.clone(), Origin::opaque())),
        Err(NetError::BlobNotFound)
    ));
    assert!(client.blobs.revoke(&owner, &blob));
    assert!(matches!(client.fetch(req), Err(NetError::BlobNotFound)));
    assert!(client.transport.requests().is_empty());
    let kv = MemoryKvStore::default();
    kv.put("book/a", b"1").unwrap();
    kv.put("book/b", b"2").unwrap();
    kv.put("other", b"3").unwrap();
    kv.put("book/a", b"4").unwrap();
    assert_eq!(kv.get("book/a").unwrap(), b"4");
    assert_eq!(kv.list_prefix("book/"), ["book/a", "book/b"]);
    kv.delete("book/a").unwrap();
    assert!(kv.get("book/a").is_none());
}

#[test]
fn http_chunked_and_decompression() {
    let plain = b"hello\n";
    // One RFC 7932 uncompressed meta-block and its end marker.
    let br = b"\x8f\x02\x80hello\n\x03";
    let bodies = vec![
        ("gzip", makepad_fast_inflate::gzip_compress(plain, 6)),
        ("deflate", makepad_fast_inflate::zlib_compress(plain, 6)),
        ("deflate", makepad_fast_inflate::deflate_compress(plain, 6)),
        ("br", br.to_vec()),
        ("zstd", b"\x28\xb5\x2f\xfd\x20\x06\x31\x00\x00hello\n".to_vec()),
    ];
    let mut mock = MockTransport::default();
    for (i, (coding, body)) in bodies.iter().enumerate() {
        mock_route(
            &mut mock,
            "GET",
            &format!("https://codec.test/{i}"),
            200,
            &[("Content-Encoding", coding)],
            body,
        );
    }
    // Outer gzip, inner Brotli. Codings are undone in reverse order.
    mock_route(
        &mut mock,
        "GET",
        "https://codec.test/stack",
        200,
        &[("Content-Encoding", "br, deflate"), ("Content-Encoding", "gzip")],
        &makepad_fast_inflate::gzip_compress(&makepad_fast_inflate::zlib_compress(br, 6), 6),
    );
    let mut client = FetchClient::new(mock);
    for id in ["0", "1", "2", "3", "4", "stack"] {
        assert_eq!(
            client
                .fetch(FetchRequest::get(url(&format!("https://codec.test/{id}"))))
                .unwrap()
                .body,
            plain
        );
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(socket);
        for (i, (coding, data)) in bodies.into_iter().enumerate() {
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert_eq!(first, format!("GET /{i}?q=1 HTTP/1.1\r\n"));
            let mut fields = String::new();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                fields.push_str(&line);
            }
            assert!(fields.contains(&format!("Host: {address}\r\n")));
            let socket = reader.get_mut();
            if i < 3 {
                write!(socket,"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Encoding: {coding}\r\n\r\n").unwrap();
                for part in data.chunks(4) {
                    write!(socket, "{:x};ok=yes\r\n", part.len()).unwrap();
                    socket.write_all(part).unwrap();
                    socket.write_all(b"\r\n").unwrap();
                }
                socket.write_all(b"0\r\nExample-Trailer: yes\r\n\r\n").unwrap();
            } else {
                let framing = if i == 3 {
                    format!("Content-Length: {}", data.len())
                } else {
                    "Connection: close".into()
                };
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\n{framing}\r\nContent-Encoding: {coding}\r\n\r\n"
                )
                .unwrap();
                socket.write_all(&data).unwrap();
            }
            socket.flush().unwrap();
        }
        drop(reader); // EOF terminates the last successful response.
        for reply in [
            "Content-Length: 3\r\nContent-Length: 4\r\n\r\nabcd".to_owned(),
            "Transfer-Encoding: chunked\r\n\r\n10\r\n".to_owned(),
            format!("X-Long: {}\r\n\r\n", "a".repeat(256)),
            "A: 1\r\nB: 2\r\nC: 3\r\nD: 4\r\n\r\n".to_owned(),
        ] {
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket);
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\n{reply}").unwrap();
        }
    });
    let mut client = FetchClient::default();
    for i in 0..5 {
        let request = FetchRequest::get(url(&format!("http://{address}/{i}?q=1#not-on-wire")));
        assert_eq!(client.fetch(request).unwrap().body, plain, "socket response {i}");
    }
    client.limits.max_head_bytes = 180;
    client.limits.max_body_bytes = 8;
    client.limits.max_headers = 3;
    let req = FetchRequest::get(url(&format!("http://{address}/")));
    assert!(matches!(client.fetch(req.clone()), Err(NetError::InvalidHttp(_))));
    assert!(matches!(
        client.fetch(req.clone()),
        Err(NetError::ResponseTooLarge)
    ));
    assert!(matches!(
        client.fetch(req.clone()),
        Err(NetError::HeadersTooLarge)
    ));
    assert!(matches!(client.fetch(req), Err(NetError::HeadersTooLarge)));
    server.join().unwrap();
}

#[test]
fn redirect_chain_and_header_stripping() {
    let mut mock = MockTransport::default();
    let a = "https://a.test/start";
    mock_route(&mut mock, "GET", a, 301, &[("Location", "/middle")], b"");
    mock_route(
        &mut mock,
        "GET",
        "https://a.test/middle",
        302,
        &[("Location", "https://b.test/end")],
        b"",
    );
    mock_route(&mut mock, "GET", "https://b.test/end", 200, &[], b"done");
    mock_route(
        &mut mock,
        "POST",
        a,
        303,
        &[("Location", "https://b.test/end")],
        b"",
    );
    mock_route(
        &mut mock,
        "POST",
        "https://a.test/preserve",
        307,
        &[("Location", "/again")],
        b"",
    );
    mock_route(
        &mut mock,
        "POST",
        "https://a.test/again",
        308,
        &[("Location", "/finish")],
        b"",
    );
    mock_route(&mut mock, "POST", "https://a.test/finish", 200, &[], b"ok");
    mock_route(
        &mut mock,
        "GET",
        "https://a.test/loop",
        302,
        &[("Location", "/loop")],
        b"",
    );
    let mut client = FetchClient::new(mock);
    let mut req = FetchRequest::get(url(&format!("{a}#here")));
    req.headers = headers(&[("Authorization", "demo"), ("Cookie", "old=yes")]);
    let res = client.fetch(req.clone()).unwrap();
    assert!(res.redirected);
    assert_eq!(res.url.as_str(), "https://b.test/end#here");
    assert_eq!(res.body, b"done");
    let sent = client.transport.requests();
    assert_eq!(sent.len(), 3);
    for k in ["authorization", "cookie"] {
        assert!(header(&sent[1].headers, k).is_some());
        assert!(header(&sent[2].headers, k).is_none());
    }
    req.method = "POST".into();
    req.body = b"payload".into();
    req.headers.push(("Content-Type".into(), "text/plain".into()));
    client.fetch(req.clone()).unwrap();
    let sent = client.transport.requests();
    assert_eq!(sent[4].method, "GET");
    assert!(sent[4].body.is_empty());
    assert!(header(&sent[4].headers, "content-type").is_none());
    req.url = url("https://a.test/preserve");
    client.fetch(req).unwrap();
    let sent = client.transport.requests();
    assert_eq!(sent.last().unwrap().body, b"payload");
    let before = sent.len();
    assert!(matches!(
        client.fetch(FetchRequest::get(url("https://a.test/loop"))),
        Err(NetError::TooManyRedirects)
    ));
    assert_eq!(client.transport.requests().len() - before, 21);
}

#[test]
fn cookie_jar_domain_path_secure_httponly() {
    let mut jar = CookieJar::default();
    let home = url("https://app.example.test/a/b");
    let sub = url("https://sub.app.example.test/a/next");
    assert!(jar.set_cookie(
        &home,
        "sid=1; Domain=.example.test; Secure; HttpOnly; SameSite=Strict"
    ));
    assert!(jar.set_cookie(&home, "host=2; Path=/"));
    assert!(!jar.set_cookie_from_js(&home, "sid=gone; Domain=example.test; Max-Age=0"));
    assert!(!jar.set_cookie_from_js(&home, "js=hidden; HttpOnly"));
    assert_eq!(jar.cookie_header(&home), "sid=1; host=2");
    assert_eq!(jar.cookie_header_for_js(&home), "host=2");
    assert_eq!(jar.cookie_header(&sub), "sid=1");
    assert_eq!(jar.cookie_header(&url("https://app.example.test/ab")), "host=2");
    assert_eq!(jar.cookie_header(&url("http://app.example.test/a/b")), "host=2");
    assert!(!jar.set_cookie(&url("http://app.example.test/a/b"), "sid=bad; Secure"));
    assert!(!jar.set_cookie(&home, "bad=x; Domain=ample.test"));
    assert!(!jar.set_cookie(&home, "bad=x; Domain=test"));
    assert!(!jar.set_cookie(&home, "bad=x; SameSite=None"));
    assert!(!jar.set_cookie(&home, "__Host-bad=x; Secure; Domain=example.test; Path=/"));
    assert!(jar.set_cookie(&home, "host=gone; Path=/; Max-Age=0"));
    assert!(jar.cookie_header_for_js(&home).is_empty());
    assert!(jar.set_cookie(&home, "old=x; Expires=Wed, 09 Jun 2021 10:18:14 GMT"));
    assert!(jar.cookie_header_for_js(&home).is_empty());
    assert!(jar.set_cookie(
        &home,
        "override=yes; Expires=Wed, 09 Jun 2021 10:18:14 GMT; Max-Age=60"
    ));
    assert_eq!(jar.cookie_header_for_js(&home), "override=yes");
    // A user agent keeps values the server-side grammar forbids, but no controls.
    let mut loose = CookieJar::default();
    assert!(loose.set_cookie(&home, "list=a, b c \"d\"; Path=/"), "commas, spaces and quotes");
    assert_eq!(loose.cookie_header(&home), "list=a, b c \"d\"");
    assert!(!loose.set_cookie(&home, "ctl=a\u{1}b"), "a control byte");
    assert!(!loose.set_cookie(&home, "del=a\u{7f}b"), "DEL");
    assert!(!loose.set_cookie(&home, &format!("big={}", "x".repeat(4094))), "name and value past 4096");
    assert!(loose.set_cookie(&home, &format!("big={}", "x".repeat(4093))), "name and value at 4096");
    let mut mock = MockTransport::default();
    mock_route(
        &mut mock,
        "GET",
        &home.as_str(),
        200,
        &[
            ("Access-Control-Allow-Origin", "https://third.test"),
            ("Access-Control-Allow-Credentials", "true"),
        ],
        b"",
    );
    let mut client = FetchClient::new(mock);
    client.cookies = jar;
    let mut req = FetchRequest::cors(home, url("https://third.test").origin());
    req.credentials = CredentialsMode::Include;
    client.fetch(req).unwrap();
    assert!(header(&client.transport.requests()[0].headers, "cookie").is_none());
}

#[test]
fn decompression_bomb_rejected() {
    const CAP: usize = 64 * 1024;
    let mut mock = MockTransport::default();
    for (i, size) in [(0, CAP + 1), (1, CAP)] {
        let coded = makepad_fast_inflate::gzip_compress(&vec![b'a'; size], 9);
        assert!(coded.len() < 1024);
        mock_route(
            &mut mock,
            "GET",
            &format!("https://size.test/{i}"),
            200,
            &[("Content-Encoding", "gzip")],
            &coded,
        );
    }
    let mut client = FetchClient::new(mock);
    client.limits.max_decompressed_bytes = CAP;
    assert!(matches!(
        client.fetch(FetchRequest::get(url("https://size.test/0"))),
        Err(NetError::ResponseTooLarge)
    ));
    assert_eq!(
        client
            .fetch(FetchRequest::get(url("https://size.test/1")))
            .unwrap()
            .body,
        vec![b'a'; CAP]
    );
    for (codec, bytes) in [
        ("br", &b"\x8f\x02\x80hello\n\x03"[..]),
        ("zstd", &b"\x28\xb5\x2f\xfd\x20\x06\x31\x00\x00hello\n"[..]),
    ] {
        assert!(
            matches!(
                decode::decode_body(bytes.into(), codec, 5),
                Err(NetError::ResponseTooLarge)
            ),
            "{codec}"
        );
    }
    client.limits.max_body_bytes = 16;
    assert!(matches!(
        client.fetch(FetchRequest::get(url("https://size.test/1"))),
        Err(NetError::ResponseTooLarge)
    ));
    client.limits.max_headers = 0;
    assert!(matches!(
        client.fetch(FetchRequest::get(url("https://size.test/1"))),
        Err(NetError::HeadersTooLarge)
    ));
}
