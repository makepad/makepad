//! Fetch behaviour exercised by the WPT `fetch/` suite: redirects, request cache modes,
//! HTTP/1.1 status lines and empty form bodies.
use makepad_web_net::fetch::CacheMode;
use makepad_web_net::{
    FetchClient, FetchRequest, MockTransport, NetError, RawHttpResponse,
    RequestMode, Url,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn response(status: u16, fields: &[(&str, &str)], body: &[u8]) -> RawHttpResponse {
    let mut res = RawHttpResponse::new(status, body);
    res.headers = fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    res
}

fn request(target: &Url, mode: RequestMode) -> FetchRequest {
    let mut req = FetchRequest::get(target.clone());
    req.origin = Some(url("https://page.test/").origin());
    req.mode = mode;
    req
}

#[test]
fn location_bytes_are_escaped_once() {
    let [from, to] = ["https://page.test/from", "https://page.test/caf%E9"].map(url);
    let mut mock = MockTransport::default();
    mock.insert("GET", &from, response(302, &[("Location", "/caf\u{e9}")], b""));
    mock.insert("GET", &to, response(200, &[], b"there"));
    let mut client = FetchClient::new(mock);
    assert_eq!(client.fetch(request(&from, RequestMode::Cors)).unwrap().body, b"there");
}

#[test]
fn cache_modes_choose_between_the_store_and_the_network() {
    let [fresh, stale, missing] = ["fresh", "stale", "missing"].map(|p| url(&format!("https://page.test/{p}")));
    let mut mock = MockTransport::default();
    mock.insert("GET", &fresh, response(200, &[("Cache-Control", "max-age=3600"), ("ETag", "\"v\"")], b"fresh"));
    mock.insert("GET", &stale, response(200, &[("Cache-Control", "max-age=0"), ("ETag", "\"v\"")], b"stale"));
    mock.insert("GET", &missing, response(200, &[], b"never"));
    let mut client = FetchClient::new(mock);
    let mut run = |target: &Url, mode| {
        let result = client.fetch_with_cache_mode(request(target, RequestMode::SameOrigin), mode);
        let mut sent = client.transport.requests();
        (result, sent.len(), sent.pop())
    };
    let header = |sent: &Option<makepad_web_net::RawHttpRequest>, name: &str| {
        sent.as_ref().unwrap().headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    };

    let (_, count, sent) = run(&fresh, CacheMode::NoStore);
    assert_eq!((count, header(&sent, "cache-control").as_deref()), (1, Some("no-cache")));
    assert_eq!(header(&sent, "pragma").as_deref(), Some("no-cache"));
    // no-store kept nothing, so the default mode asks the network, then answers from the store.
    assert_eq!(run(&fresh, CacheMode::Default).1, 2);
    assert_eq!(run(&fresh, CacheMode::Default).1, 2);
    let (_, count, sent) = run(&fresh, CacheMode::NoCache);
    assert_eq!((count, header(&sent, "cache-control").as_deref()), (3, Some("max-age=0")));
    assert_eq!(header(&sent, "if-none-match").as_deref(), Some("\"v\""));
    let (_, count, sent) = run(&fresh, CacheMode::Reload);
    assert_eq!((count, header(&sent, "if-none-match")), (4, None));

    assert_eq!(run(&stale, CacheMode::Default).1, 5);
    for mode in [CacheMode::ForceCache, CacheMode::OnlyIfCached] {
        let (result, count, _) = run(&stale, mode);
        assert_eq!((result.unwrap().body.as_slice(), count), (&b"stale"[..], 5));
    }
    let (result, count, _) = run(&missing, CacheMode::OnlyIfCached);
    assert!(result.is_err() && count == 5, "only-if-cached never reaches the network");
}

#[test]
fn reason_phrase_with_control_bytes_is_a_network_error() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let lines: [&[u8]; 3] = [b"HTTP/1.1 200 O\0K", b"HTTP/1.1 200 O\rK", b"HTTP/1.1 200 All good"];
    let server = std::thread::spawn(move || {
        for status in lines {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                reader.read_line(&mut line).unwrap();
            }
            let mut out = status.to_vec();
            out.extend_from_slice(b"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            reader.get_mut().write_all(&out).unwrap();
        }
    });
    let mut client = FetchClient::new(makepad_web_net::SocketTransport::default());
    let target = url(&format!("http://{addr}/"));
    for _ in 0..2 {
        assert!(matches!(client.fetch(FetchRequest::get(target.clone())), Err(NetError::InvalidHttp(_))));
    }
    assert_eq!(client.fetch(FetchRequest::get(target)).unwrap().status, 200);
    server.join().unwrap();
}

#[test]
fn plain_http_accepts_a_head_the_close_ends_and_any_three_digit_status() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let heads: [&[u8]; 3] = [b"HTTP/1.0 200 NANA\nContent-Length: 0\n", b"HTTP/1.1 77 LOW\r\nX: 1\r\n\r\n", b"HTTP/1.1 200 OK\r\nX: 1"];
    let server = std::thread::spawn(move || {
        for head in heads {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            socket.write_all(head).unwrap();
        }
    });
    let target = url(&format!("http://{addr}/"));
    let fetch = || FetchClient::default().fetch(FetchRequest::get(target.clone()));
    let truncated = fetch().unwrap();
    assert_eq!((truncated.status, truncated.header("content-length")), (200, Some("0")));
    assert_eq!(fetch().unwrap().status, 77);
    assert!(fetch().is_err(), "a field line the close cuts is not a field");
    server.join().unwrap();
}

#[test]
fn heuristic_freshness_and_request_directives_choose_the_stored_answer() {
    let dated = url("https://page.test/dated");
    let expired = url("https://page.test/expired");
    let mut mock = MockTransport::default();
    mock.insert("GET", &dated, response(200, &[("Last-Modified", "Sat, 06 Nov 1993 08:49:37 GMT")], b"dated"));
    mock.insert("GET", &expired, response(200, &[("Cache-Control", "max-age=0"), ("ETag", "\"1\"")], b"expired"));
    let mut client = FetchClient::new(mock);
    let mut run = |target: &Url, directives: &str| {
        let mut req = request(target, RequestMode::SameOrigin);
        if !directives.is_empty() {
            req.headers.push(("Cache-Control".into(), directives.into()));
        }
        let status = client.fetch(req).unwrap().status;
        (status, client.transport.requests().len())
    };
    assert_eq!(run(&dated, "only-if-cached"), (504, 0));
    assert_eq!(run(&dated, ""), (200, 1));
    // A tenth of the time since the change: fresh without any explicit lifetime.
    assert_eq!(run(&dated, ""), (200, 1));
    assert_eq!(run(&dated, "min-fresh=315360000"), (200, 2));
    assert_eq!(run(&expired, ""), (200, 3));
    assert_eq!(run(&expired, "max-stale=60"), (200, 3));
    assert_eq!(run(&expired, ""), (200, 4));
}
