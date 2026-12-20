#![forbid(unsafe_code)]

use makepad_web_net::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

const DOC_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const IMAGE_ACCEPT: &str = "image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5";

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}
fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}
fn header<'a>(req: &'a RawHttpRequest, k: &str) -> Option<&'a str> {
    req.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
}
fn count(req: &RawHttpRequest, k: &str) -> usize {
    req.headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case(k)).count()
}
fn route(mock: &mut MockTransport, method: &str, address: &str, status: u16, fields: &[(&str, &str)], body: &[u8]) {
    mock.insert(method, &url(address), RawHttpResponse { status, status_text: None, headers: headers(fields), body: body.into() });
}
fn meta(destination: RequestDestination) -> FetchMetadata {
    FetchMetadata { destination, ..Default::default() }
}
/// Seconds since the epoch for a UTC civil time.
fn ts(y: i32, mo: u32, d: u32, h: i64, mi: i64, s: i64) -> i64 {
    i64::from(makepad_civil_time::from_ymd(y, mo, d)) * 86_400 + h * 3600 + mi * 60 + s
}
fn has(header: &str, pair: &str) -> bool {
    header.split("; ").any(|p| p == pair)
}
fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("makepad-net-safari-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}
fn read_head(reader: &mut impl BufRead) -> String {
    let mut head = String::new();
    loop {
        let line = head.len();
        assert!(reader.read_line(&mut head).unwrap() > 0, "request head ended early");
        if &head[line..] == "\r\n" {
            return head;
        }
    }
}

#[test]
fn fetch_and_method_normalization_agree_for_standard_and_extension_methods() {
    let address = "https://example.test/verbs";
    for (method, normalized) in [("gET", "GET"), ("oPtIoNs", "OPTIONS"), ("pAtCh", "pAtCh")] {
        assert_eq!(normalize_method(method).unwrap(), normalized);
        let mut mock = MockTransport::default();
        route(&mut mock, normalized, address, 200, &[], b"");
        let mut client = FetchClient::new(mock);
        let mut req = FetchRequest::get(url(address));
        req.method = method.to_owned();
        client.fetch(req).unwrap();
        assert_eq!(client.transport.requests()[0].method, normalized);
    }
}

#[test]
fn safari_document_navigation_headers_and_no_client_hints() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://www.google.com/", 200, &[], b"<html>");
    route(&mut mock, "GET", "http://plain.example.com/", 200, &[], b"");
    route(&mut mock, "GET", "http://localhost:8080/", 200, &[], b"");
    let mut client = FetchClient::new(mock);
    client.fetch(FetchRequest::get(url("https://www.google.com/"))).unwrap();
    client.fetch(FetchRequest::get(url("http://plain.example.com/"))).unwrap();
    client.fetch(FetchRequest::get(url("http://localhost:8080/"))).unwrap();
    let mut custom = FetchRequest::get(url("https://www.google.com/"));
    custom.headers = headers(&[("User-Agent", "Custom/1"), ("Accept", "text/plain")]);
    client.fetch(custom).unwrap();
    let sent = client.transport.requests();
    let nav = &sent[0];
    for (name, value) in [
        ("user-agent", SAFARI_USER_AGENT),
        ("accept", DOC_ACCEPT),
        ("accept-language", "en-US,en;q=0.9"),
        ("accept-encoding", "gzip, deflate, br"),
        ("sec-fetch-dest", "document"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-site", "none"),
        ("sec-fetch-user", "?1"),
    ] {
        assert_eq!(header(nav, name), Some(value), "navigation {name}");
        assert_eq!(count(nav, name), 1, "one {name}");
    }
    assert_eq!(header(nav, "upgrade-insecure-requests"), None);
    assert!(SAFARI_USER_AGENT.contains("Version/18") && SAFARI_USER_AGENT.contains("Safari/605.1.15"));
    assert!(!nav.headers.iter().any(|(k, _)| k.to_ascii_lowercase().starts_with("sec-ch-")), "no client hints");
    assert!(!nav.headers.iter().any(|(_, v)| v.contains("zstd")), "no zstd advertised");
    assert_eq!(header(nav, "origin"), None, "no Origin on a GET navigation");
    assert_eq!(header(nav, "referer"), None, "a typed address has no referrer");
    let plain = &sent[1];
    assert_eq!(header(plain, "accept-encoding"), Some("gzip, deflate"), "no Brotli over plain HTTP");
    assert_eq!(header(plain, "upgrade-insecure-requests"), Some("1"));
    assert!(!plain.headers.iter().any(|(k, _)| k.to_ascii_lowercase().starts_with("sec-fetch-")), "no Sec-Fetch over HTTP");
    assert_eq!(header(&sent[2], "sec-fetch-site"), Some("none"), "loopback HTTP is trustworthy");
    assert_eq!(header(&sent[2], "accept-encoding"), Some("gzip, deflate"));
    assert_eq!(header(&sent[3], "user-agent"), Some("Custom/1"), "an author User-Agent wins");
    assert_eq!(header(&sent[3], "accept"), Some("text/plain"), "an author Accept wins");
    assert_eq!((count(&sent[3], "user-agent"), count(&sent[3], "accept")), (1, 1));
    let mut range = FetchRequest::get(url("https://www.google.com/"));
    range.headers = headers(&[("Range", "bytes=0-63")]);
    client.fetch(range.clone()).unwrap();
    assert_eq!(header(client.transport.requests().last().unwrap(), "accept-encoding"), Some("identity"));
    for (name, value) in [("Referer", "https://other.test/"), ("Content-Length", "0"), ("X-Method-Override", "TRACE")] {
        range.headers = headers(&[(name, value)]);
        assert!(matches!(client.fetch(range.clone()), Err(NetError::InvalidHttp(_))), "{name} is browser-managed");
    }
}

#[test]
fn safari_accept_and_fetch_metadata_per_destination() {
    let page = url("https://www.example.com/index.html").origin();
    let mut client = SharedFetchClient::new(MockTransport::default(), NetLimits::default());
    let api = "https://api.other.test/data";
    let allow = [("Access-Control-Allow-Origin", "https://www.example.com")];
    let mut preflight = allow.to_vec();
    preflight.push(("Access-Control-Allow-Headers", "x-token"));
    for (method, address, fields) in [
        ("GET", "https://www.example.com/a.css", &[][..]),
        ("GET", "https://static.example.com/a.js", &[][..]),
        ("GET", "https://cdn.other.test/i.png", &[][..]),
        ("GET", "https://fonts.other.test/f.woff2", &[("Access-Control-Allow-Origin", "*")][..]),
        ("OPTIONS", api, &preflight[..]),
        ("GET", api, &allow[..]),
    ] {
        route(&mut client.transport, method, address, 200, fields, b"");
    }
    let no_cors = |u: &str| FetchRequest::no_cors(url(u), page.clone());
    client.fetch_with_meta(no_cors("https://www.example.com/a.css"), meta(RequestDestination::Style)).unwrap();
    client.fetch_with_meta(no_cors("https://static.example.com/a.js"), meta(RequestDestination::Script)).unwrap();
    client.fetch_with_meta(no_cors("https://cdn.other.test/i.png"), meta(RequestDestination::Image)).unwrap();
    let font = FetchRequest::cors(url("https://fonts.other.test/f.woff2"), page.clone());
    client.fetch_with_meta(font, meta(RequestDestination::Font)).unwrap();
    let mut fetch = FetchRequest::cors(url(api), page.clone());
    fetch.headers = headers(&[("X-Token", "1")]);
    client.fetch(fetch).unwrap();
    let sent = client.transport.requests();
    assert_eq!(sent.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(), ["GET", "GET", "GET", "GET", "OPTIONS", "GET"]);
    for (req, accept, dest, mode, site) in [
        (&sent[0], "text/css,*/*;q=0.1", "style", "no-cors", "same-origin"),
        (&sent[1], "*/*", "script", "no-cors", "same-site"),
        (&sent[2], IMAGE_ACCEPT, "image", "no-cors", "cross-site"),
        (&sent[3], "*/*", "font", "cors", "cross-site"),
        (&sent[5], "*/*", "empty", "cors", "cross-site"),
    ] {
        let path = req.url.path();
        assert_eq!(header(req, "accept"), Some(accept), "Accept for {path}");
        assert_eq!(header(req, "sec-fetch-dest"), Some(dest), "Sec-Fetch-Dest for {path}");
        assert_eq!(header(req, "sec-fetch-mode"), Some(mode), "Sec-Fetch-Mode for {path}");
        assert_eq!(header(req, "sec-fetch-site"), Some(site), "Sec-Fetch-Site for {path}");
        assert_eq!(header(req, "user-agent"), Some(SAFARI_USER_AGENT), "User-Agent for {path}");
        assert_eq!(header(req, "accept-language"), Some(SAFARI_ACCEPT_LANGUAGE), "Accept-Language for {path}");
        assert_eq!(header(req, "sec-fetch-user"), None, "Sec-Fetch-User only on navigations ({path})");
        assert_eq!(header(req, "upgrade-insecure-requests"), None, "no upgrade header on {path}");
    }
    assert!(!IMAGE_ACCEPT.contains("avif"), "only decodable image formats");
    assert_eq!(header(&sent[3], "origin"), Some("https://www.example.com"), "CORS font sends Origin");
    let options = &sent[4];
    assert_eq!(header(options, "access-control-request-headers"), Some("x-token"), "only unsafe author fields");
    assert_eq!(header(options, "user-agent"), Some(SAFARI_USER_AGENT), "preflight User-Agent");
    assert_eq!(header(options, "accept"), Some("*/*"));
    assert_eq!(header(options, "accept-language"), Some(SAFARI_ACCEPT_LANGUAGE));
    assert_eq!(header(options, "sec-fetch-dest"), Some("empty"));
    assert_eq!(header(options, "sec-fetch-mode"), Some("cors"));
    assert_eq!(header(options, "sec-fetch-site"), Some("cross-site"));
    assert_eq!((header(options, "cookie"), header(options, "sec-fetch-user"), header(options, "x-token")), (None, None, None));
    assert_eq!(header(&sent[5], "x-token"), Some("1"));
}

#[test]
fn referrer_policy_and_redirect_downgrade() {
    use ReferrerPolicy::*;
    let from = url("https://user:pw@www.example.com/a/b?q=1#frag");
    let full = Some("https://www.example.com/a/b?q=1".to_string());
    let origin = Some("https://www.example.com/".to_string());
    let same = url("https://www.example.com/x");
    let cross = url("https://other.test/");
    let down = url("http://other.test/");
    let local = url("http://localhost:3000/");
    for (policy, at_same, at_cross, at_down) in [
        (StrictOriginWhenCrossOrigin, &full, &origin, &None),
        (NoReferrer, &None, &None, &None),
        (NoReferrerWhenDowngrade, &full, &full, &None),
        (Origin, &origin, &origin, &origin),
        (OriginWhenCrossOrigin, &full, &origin, &origin),
        (SameOrigin, &full, &None, &None),
        (StrictOrigin, &origin, &origin, &None),
        (UnsafeUrl, &full, &full, &full),
    ] {
        assert_eq!(&compute_referrer(&from, &same, policy), at_same, "{policy:?} same-origin");
        assert_eq!(&compute_referrer(&from, &cross, policy), at_cross, "{policy:?} cross-origin");
        assert_eq!(&compute_referrer(&from, &down, policy), at_down, "{policy:?} downgrade");
    }
    assert_eq!(ReferrerPolicy::default(), StrictOriginWhenCrossOrigin);
    assert_eq!(compute_referrer(&from, &local, StrictOriginWhenCrossOrigin), origin, "loopback HTTP is no downgrade");
    assert_eq!(compute_referrer(&local, &down, StrictOrigin), None, "loopback to plain HTTP is a downgrade");
    assert_eq!(
        compute_referrer(&url("https://www.example.com:8443/p"), &cross, StrictOriginWhenCrossOrigin).as_deref(),
        Some("https://www.example.com:8443/"),
        "origin keeps a non-default port"
    );
    let prefix = "https://[2001:db8::1]:8443/p?";
    let boundary = format!("{prefix}{}", "x".repeat(4096 - prefix.len()));
    assert_eq!(compute_referrer(&url(&boundary), &cross, UnsafeUrl).as_ref(), Some(&boundary));
    assert_eq!(compute_referrer(&url(&(boundary + "x")), &cross, UnsafeUrl).as_deref(), Some("https://[2001:db8::1]:8443/"));
    let long = url(&format!("https://www.example.com/{}", "a".repeat(4100)));
    assert_eq!(compute_referrer(&long, &same, UnsafeUrl), origin, "over 4096 bytes sends the origin");
    for source in ["data:text/html,hi", "file:///tmp/a.html", "about:blank"] {
        assert_eq!(compute_referrer(&url(source), &cross, UnsafeUrl), None, "{source} never leaks");
    }
    assert_eq!(ReferrerPolicy::parse_header("no-referrer, origin"), Some(Origin), "last token wins");
    assert_eq!(ReferrerPolicy::parse_header("origin, bogus"), Some(Origin), "unknown tokens are skipped");
    assert_eq!(ReferrerPolicy::parse_header("bogus"), None);
    assert_eq!(ReferrerPolicy::parse_token(" Strict-Origin "), Some(StrictOrigin));
    assert_eq!(ReferrerPolicy::parse_token(""), None);

    // Each hop computes its own Referer: full, then origin-only, then none.
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://www.example.com/r1", 302, &[("Location", "https://cdn.other.test/r2")], b"");
    route(&mut mock, "GET", "https://cdn.other.test/r2", 302, &[("Location", "http://plain.other.test/r3")], b"");
    route(&mut mock, "GET", "http://plain.other.test/r3", 200, &[], b"");
    route(&mut mock, "GET", "https://www.example.com/p1", 302,
        &[("Location", "/p2"), ("Referrer-Policy", "no-referrer")], b"");
    route(&mut mock, "GET", "https://www.example.com/p2", 200, &[], b"");
    let mut client = FetchClient::new(mock);
    let page = url("https://www.example.com/page?x=1#top");
    let image = FetchMetadata { referrer: Some(page.clone()), ..meta(RequestDestination::Image) };
    client.fetch_with_meta(FetchRequest::no_cors(url("https://www.example.com/r1"), page.origin()), image.clone()).unwrap();
    client.fetch_with_meta(FetchRequest::no_cors(url("https://www.example.com/p1"), page.origin()), image).unwrap();
    let sent = client.transport.requests();
    assert_eq!(header(&sent[0], "referer"), Some("https://www.example.com/page?x=1"));
    assert_eq!(header(&sent[0], "sec-fetch-site"), Some("same-origin"));
    assert_eq!(header(&sent[1], "referer"), Some("https://www.example.com/"));
    assert_eq!(header(&sent[1], "sec-fetch-site"), Some("cross-site"));
    assert_eq!(header(&sent[2], "referer"), None, "HTTPS to HTTP strips Referer");
    assert_eq!(header(&sent[3], "referer"), Some("https://www.example.com/page?x=1"));
    assert_eq!(header(&sent[4], "referer"), None, "a redirect's Referrer-Policy applies to the next hop");

    let back = "https://www.example.com/back";
    client.cookies.set_cookie(&page, "sid=1; SameSite=None; Secure");
    for (path, policy, expected) in [("short", "origin", Some("https://www.example.com/")), ("hide", "no-referrer", None)] {
        let out = format!("https://other.test/{path}");
        route(&mut client.transport, "GET", &out, 302, &[("Location", back), ("Referrer-Policy", "unsafe-url")], b"");
        route(&mut client.transport, "GET", back, 200, &[], b"");
        let image = FetchMetadata {
            referrer: Some(page.clone()), referrer_policy: ReferrerPolicy::parse_token(policy).unwrap(),
            ..meta(RequestDestination::Image)
        };
        client.fetch_with_meta(FetchRequest::no_cors(url(&out), page.origin()), image).unwrap();
        let sent = client.transport.requests();
        assert_eq!(header(sent.last().unwrap(), "referer"), expected, "redirection preserves {policy} reduction");
        assert_eq!(header(sent.last().unwrap(), "sec-fetch-site"), Some("cross-site"), "returning home retains redirect history");
        assert_eq!(header(sent.last().unwrap(), "cookie"), None, "same-origin credentials stay omitted on an opaque redirect chain");
    }
}

#[test]
fn a_redirect_the_document_forbids_is_not_requested() {
    let mut client = SharedFetchClient::new(MockTransport::default(), NetLimits::default());
    let (start, end) = ("https://www.example.com/go", "https://other.test/end");
    route(&mut client.transport, "GET", start, 302, &[("Location", end)], b"");
    route(&mut client.transport, "GET", end, 200, &[], b"end");
    let fetch = |allow: &dyn Fn(&Url) -> bool| {
        let meta = meta(RequestDestination::Document);
        client.fetch_with_redirect_check_detailed(FetchRequest::get(url(start)), meta, fetch::CacheMode::NoStore, allow)
    };
    assert!(matches!(fetch(&|next| next.to_string() != end), Err(NetError::InvalidHttp(_))));
    assert_eq!(client.transport.requests().len(), 1);
    assert_eq!(fetch(&|_| true).unwrap().response.body, b"end");
}

#[test]
fn builtin_psl_google_domain_cookies_and_same_site() {
    let mut jar = CookieJar::default();
    let www = url("https://www.google.com/");
    assert!(jar.set_cookie(&www, "NID=1; Domain=.google.com; Path=/; Secure; HttpOnly; SameSite=Lax"));
    for host in ["https://google.com/", "https://www.google.com/search", "https://consent.google.com/m"] {
        assert_eq!(jar.cookie_header(&url(host)), "NID=1", "domain cookie reaches {host}");
    }
    assert_eq!(jar.cookie_header(&url("https://google.co.uk/")), "");
    assert!(jar.set_cookie(&url("https://google.com/"), "APEX=1; Domain=google.com; Path=/; Secure"));
    assert_eq!(jar.cookie_header(&www), "NID=1; APEX=1", "an apex Domain= cookie is not host-only");
    assert!(!jar.set_cookie(&www, "bad=1; Domain=.com"), "public suffix .com");
    assert!(!jar.set_cookie(&url("https://www.google.co.uk/"), "bad=1; Domain=.co.uk"), "public suffix co.uk");
    assert!(!jar.set_cookie(&url("https://a.github.io/"), "bad=1; Domain=.github.io"), "private suffix github.io");
    assert!(jar.set_cookie(&url("https://x.a.github.io/"), "ok=1; Domain=a.github.io"), "a tenant's own domain");
    assert_eq!(jar.cookie_header(&url("https://a.github.io/")), "ok=1");
    assert_eq!(jar.cookie_header(&url("https://b.github.io/")), "", "tenants are separate sites");
    let site = |a: &str, b: &str| url(a).origin().same_site(&url(b).origin());
    assert!(site("https://www.google.com", "https://consent.google.com"));
    assert!(site("https://google.com", "https://ogs.google.com"));
    assert!(site("https://www.google.co.uk", "https://accounts.google.co.uk"));
    assert!(!site("https://www.google.com", "https://www.google.co.uk"));
    assert!(!site("https://a.github.io", "https://b.github.io"));
    assert!(!site("https://a.co.uk", "https://b.co.uk"));
    assert!(site("https://a.foo.example.test", "https://example.test"), "reserved test names stay sites");
    assert!(!site("https://localhost", "https://other.localhost"));
}

#[test]
fn cross_host_navigation_redirect_cookie_flow() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://google.com/", 301, &[("Location", "https://www.google.com/")], b"");
    route(&mut mock, "GET", "https://www.google.com/", 302, &[
        ("Location", "https://consent.google.com/m"),
        ("Set-Cookie", "AEC=a1; Domain=.google.com; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=15552000"),
    ], b"");
    route(&mut mock, "GET", "https://consent.google.com/m", 302, &[
        ("Location", "https://www.google.com/search?q=makepad"),
        ("Set-Cookie", "SOCS=s1; Domain=.google.com; Path=/; Secure; SameSite=Lax; Max-Age=34560000"),
    ], b"");
    route(&mut mock, "GET", "https://www.google.com/search?q=makepad", 200, &[], b"results");
    let mut client = FetchClient::new(mock);
    let res = client.fetch(FetchRequest::get(url("https://google.com/"))).unwrap();
    assert_eq!((res.url.as_str().as_str(), res.body.as_slice(), res.redirected),
        ("https://www.google.com/search?q=makepad", &b"results"[..], true));
    let sent = client.transport.requests();
    assert_eq!(sent.len(), 4);
    assert_eq!(header(&sent[0], "cookie"), None);
    assert_eq!(header(&sent[1], "cookie"), None);
    assert_eq!(header(&sent[2], "cookie"), Some("AEC=a1"), "consent.google.com gets the .google.com cookie");
    assert_eq!(header(&sent[3], "cookie"), Some("AEC=a1; SOCS=s1"), "search gets both in creation order");
    for req in &sent {
        assert_eq!(header(req, "sec-fetch-site"), Some("none"), "an omnibox navigation stays none ({})", req.url);
        assert_eq!(header(req, "sec-fetch-user"), Some("?1"));
        assert_eq!(header(req, "sec-fetch-mode"), Some("navigate"));
    }
    assert_eq!(client.cookies.cookie_header_for_js(&url("https://www.google.com/")), "SOCS=s1", "AEC is HttpOnly");

    let target = url("https://other.test/document");
    let source = url("https://example.test/form");
    for field in ["lax=1; SameSite=Lax", "strict=1; SameSite=Strict", "open=1; SameSite=None; Secure"] {
        client.cookies.set_cookie(&target, field);
    }
    for (method, mode, expected) in [
        ("GET", RequestMode::Navigate, "lax=1; open=1"),
        ("POST", RequestMode::Navigate, "open=1"),
        ("GET", RequestMode::NoCors, "open=1"),
    ] {
        route(&mut client.transport, method, &target.as_str(), 200, &[], b"");
        let req = FetchRequest {
            method: method.into(), mode, origin: Some(source.origin()),
            ..FetchRequest::get(target.clone())
        };
        let nav = mode == RequestMode::Navigate;
        let meta = FetchMetadata {
            referrer: Some(source.clone()), referrer_policy: ReferrerPolicy::NoReferrer,
            user_activated: nav, destination: if nav { RequestDestination::Document } else { RequestDestination::Image },
            ..Default::default()
        };
        client.fetch_with_meta(req, meta).unwrap();
        let sent = client.transport.requests();
        let r = sent.last().unwrap();
        assert_eq!(header(r, "cookie"), Some(expected), "{method} {mode:?}");
        assert_eq!(header(r, "sec-fetch-site"), Some("cross-site"));
        assert_eq!(header(r, "sec-fetch-user"), nav.then_some("?1"));
        assert_eq!(header(r, "referer"), None);
        assert_eq!(header(r, "origin"), (method == "POST").then_some("null"));
    }

    route(&mut client.transport, "POST", &source.as_str(), 302,
        &[("Location", &target.as_str())], b"");
    let req = FetchRequest { method: "POST".into(), body: b"q=1".to_vec(),
        ..FetchRequest::get(source.clone()) };
    let meta = FetchMetadata { destination: RequestDestination::Document, referrer: Some(source.clone()),
        user_activated: true, ..Default::default() };
    client.fetch_with_meta(req, meta).unwrap();
    let sent = client.transport.requests();
    let hops = &sent[sent.len() - 2..];
    assert_eq!(header(&hops[0], "sec-fetch-site"), Some("same-origin"));
    assert_eq!(header(&hops[1], "sec-fetch-site"), Some("cross-site"));
    assert_eq!(header(&hops[1], "cookie"), Some("lax=1; open=1"), "Lax applies to the redirected GET");
}

#[test]
fn rfc6265bis_dates_max_age_prefixes_and_400d_cap() {
    let t0 = ts(2028, 1, 1, 0, 0, 0);
    let site = url("https://www.example.com/");
    let mut jar = CookieJar::default();
    let dec6 = ts(2028, 12, 6, 8, 49, 37);
    let dec5 = ts(2028, 12, 5, 8, 49, 37);
    for (field, expires) in [
        ("imf=1; Expires=Wed, 06 Dec 2028 08:49:37 GMT", dec6),
        ("rfc850=1; Expires=Tuesday, 05-Dec-28 08:49:37 GMT", dec5),
        ("hyphen=1; Expires=Tue, 05-Dec-2028 08:49:37 GMT", dec5),
        ("asctime=1; Expires=Wed Dec  6 08:49:37 2028", dec6),
        ("pre=1; Max-Age=10; Expires=Wed, 06 Dec 2028 08:49:37 GMT", t0 + 10),
        ("cap=1; Max-Age=999999999", t0 + 400 * 86_400),
        ("cap2=1; Expires=Fri, 01 Jan 2100 00:00:00 GMT", t0 + 400 * 86_400),
    ] {
        let name = field.split('=').next().unwrap();
        assert!(jar.set_cookie_at(&site, field, t0), "{name} stored");
        assert!(has(&jar.cookie_header_at(&site, expires - 1), &format!("{name}=1")), "{name} alive before {expires}");
        assert!(!has(&jar.cookie_header_at(&site, expires), &format!("{name}=1")), "{name} gone at {expires}");
    }
    assert_eq!(cookies::MAX_COOKIE_LIFETIME_SECS, 400 * 86_400);
    for field in ["old=1; Expires=Sun Nov  6 08:49:37 1994", "old2=1; Expires=Sun, 06-Nov-94 08:49:37 GMT"] {
        jar.set_cookie_at(&site, field, t0);
    }
    let now = jar.cookie_header_at(&site, t0);
    assert!(!has(&now, "old=1") && !has(&now, "old2=1"), "1994 dates (and 94 -> 1994) are past");
    assert!(jar.set_cookie_at(&site, "m=1; Max-Age=60", t0));
    assert!(jar.set_cookie_at(&site, "n=1", t0));
    assert!(has(&jar.cookie_header_at(&site, t0), "m=1"));
    assert!(jar.set_cookie_at(&site, "m=1; Max-Age=0", t0));
    assert!(jar.set_cookie_at(&site, "n=1; Max-Age=-5", t0));
    let now = jar.cookie_header_at(&site, t0);
    assert!(!has(&now, "m=1") && !has(&now, "n=1"), "Max-Age=0 and negative delete");

    for (field, ok) in [
        ("__sEcUrE-a=1", false),
        ("__sEcUrE-a=1; Secure", true),
        ("__hOsT-b=1; Secure; Path=/; Domain=example.com", false),
        ("__hOsT-b=1; Secure; Path=/", true),
        ("__HOST-c=1; Secure", false),
        ("__Host-d=1; Path=/", false),
        ("=__hOsT-shadow=1; Secure; Path=/", false),
        ("=__sEcUrE-shadow=1", false),
        ("__Host-x=1; Secure; Path=/; Path=/sub", false),
        ("__Secure-x=1; Secure; extraneous=bad\rvalue", false),
    ] {
        assert_eq!(jar.set_cookie_at(&site, field, t0), ok, "prefix rule for {field}");
    }
    assert!(!jar.set_cookie_at(&url("http://www.example.com/"), "__Secure-x=1; Secure", t0), "Secure needs HTTPS");

    let mut lax = CookieJar::default();
    let a = url("https://a.example.com/");
    assert!(lax.set_cookie(&a, "plain=1"));
    assert!(lax.set_cookie(&a, "open=1; SameSite=None; Secure"));
    assert_eq!(lax.cookie_header_for_request(&a, &url("https://other.test").origin()), "open=1", "default is Lax");
    assert_eq!(lax.cookie_header_for_request(&a, &url("https://b.example.com").origin()), "plain=1; open=1");

    let mut scoped = CookieJar::default();
    for field in ["sid=host; Max-Age=60", "sid=domain; Domain=A.Example.Com; Max-Age=60",
                  "flag; Secure; Max-Age=60"] {
        assert!(scoped.set_cookie_at(&a, field, t0));
    }
    assert!(scoped.set_cookie_at(&a, &format!("__Host-long=1; Secure; Path=/; Domain={}", "a".repeat(1025)), t0));
    assert!(!scoped.set_cookie_at(&a, "bad=1; Domain=%61.example.com", t0));
    let mut restored = CookieJar::from_persistent_json(&scoped.to_persistent_json(t0), t0);
    assert_eq!(restored.cookie_header_at(&a, t0), "sid=host; sid=domain; flag");
    assert_eq!(restored.cookie_header_at(&url("https://sub.a.example.com"), t0), "sid=domain");
    restored.set_cookie_at(&a, "sid=; Max-Age=0", t0);
    assert_eq!(restored.cookie_header_at(&a, t0), "sid=domain; flag");
}

#[test]
fn cookie_ordering_replacement_and_lru_eviction_caps() {
    let t = 1_800_000_000;
    let page = url("https://www.example.com/docs/page");
    let mut jar = CookieJar::default();
    jar.set_cookie_at(&page, "root1=1; Path=/", t);
    jar.set_cookie_at(&page, "deep=2; Path=/docs", t + 1);
    jar.set_cookie_at(&page, "root2=3; Path=/", t + 2);
    assert_eq!(jar.cookie_header_at(&page, t + 3), "deep=2; root1=1; root2=3", "longest path, then creation");
    jar.set_cookie_at(&page, "root1=9; Path=/", t + 5);
    assert_eq!(jar.cookie_header_at(&page, t + 6), "deep=2; root1=9; root2=3", "replacement keeps its place");
    jar.set_cookie_at(&page, "zz=1; Path=/", t + 7);
    jar.set_cookie_at(&page, "aa=1; Path=/", t + 7);
    assert_eq!(jar.cookie_header_at(&page, t + 8), "deep=2; root1=9; root2=3; zz=1; aa=1", "same second keeps insertion order");

    let defaults = CookieLimits::default();
    assert_eq!(
        (defaults.max_cookie_bytes, defaults.max_per_domain, defaults.max_total, defaults.max_lifetime_secs),
        (4096, 50, 3000, 400 * 86_400)
    );
    let (a, b) = (url("https://a.example.com/"), url("https://b.example.com/"));
    let mut jar = CookieJar::default();
    jar.set_cookie_at(&a, "sec=1; Secure", t);
    jar.set_cookie_at(&b, "old_b=1", t + 1);
    for i in 2..50 {
        jar.set_cookie_at(&a, &format!("n{i}=1"), t + i);
    }
    assert_eq!(jar.len(), 50);
    assert_eq!(jar.cookie_header_at(&b, t + 60), "old_b=1", "touch old_b");
    jar.set_cookie_at(&a, "new1=1", t + 61);
    assert_eq!(jar.len(), 50, "per-domain cap across subdomains of example.com");
    let header = jar.cookie_header(&a);
    assert!(!has(&header, "n2=1"), "least recently used non-Secure cookie goes first");
    assert!(has(&header, "sec=1") && has(&header, "n3=1") && has(&header, "new1=1"));
    assert_eq!(jar.cookie_header(&b), "old_b=1", "a recently used cookie stays");
    jar.set_cookie_at(&a, "new2=1", t + 62);
    assert!(!has(&jar.cookie_header(&a), "n3=1"));
    assert!(has(&jar.cookie_header(&a), "sec=1"), "Secure outlives older non-Secure cookies");
    let mut other = CookieJar::default();
    for i in 0..60 {
        other.set_cookie_at(&url("https://www.other.test/"), &format!("o{i}=1"), t + i);
    }
    assert_eq!(other.len(), 50, "50 per registrable domain");

    let mut total = CookieJar::with_limits(CookieLimits { max_total: 120, ..defaults });
    for d in 0..3 {
        for i in 0..50 {
            total.set_cookie_at(&url(&format!("https://d{d}.test/")), &format!("c{i}=1"), t + d * 100 + i);
        }
    }
    assert_eq!(total.len(), 120, "global cap");
    assert_eq!(total.cookie_header(&url("https://d0.test/")).split("; ").count(), 20, "the oldest went first");
    assert!(has(&total.cookie_header(&url("https://d0.test/")), "c30=1") && !has(&total.cookie_header(&url("https://d0.test/")), "c29=1"));
    assert_eq!(total.cookie_header(&url("https://d2.test/")).split("; ").count(), 50);
}

#[test]
fn persistent_cookie_jar_atomic_roundtrip_excludes_session_cookies() {
    let dir = scratch_dir("persist");
    let path = dir.join("profile").join("cookies.json");
    let www = url("https://www.google.com/");
    let value = "CA\"q\\b,c d\té";
    {
        let shared = SharedCookieJar::load_or_create(path.clone());
        assert!(shared.lock().unwrap().is_empty());
        let rev0 = shared.lock().unwrap().persistent_revision();
        assert!(shared.lock().unwrap().set_cookie(&www, "sess=1; Path=/"));
        assert_eq!(shared.lock().unwrap().persistent_revision(), rev0, "session cookies do not dirty the store");
        shared.flush_if_dirty().unwrap();
        assert!(!path.exists(), "nothing persistent yet, nothing written");
        let mut jar = shared.lock().unwrap();
        assert!(jar.set_cookie(&www, &format!("SOCS={value}; Domain=.google.com; Path=/; Secure; SameSite=Lax; Max-Age=3600")));
        assert!(jar.set_cookie(&www, "pref=2; Path=/; Max-Age=7200; HttpOnly; SameSite=Strict; Secure"));
        assert!(jar.set_cookie(&www, "brief=3; Path=/; Max-Age=60"));
        let later = jar.to_persistent_json(makepad_civil_time::now_secs() + 5000);
        assert!(later.contains("\"pref\"") && !later.contains("\"SOCS\"") && !later.contains("brief"), "expired entries are not saved");
        drop(jar);
        shared.flush_if_dirty().unwrap();
    }
    let root = path.parent().unwrap();
    let mut entries: Vec<_> = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name()).collect();
    entries.sort();
    assert_eq!(entries, ["lock", "o"], "no snapshot or temporary file left behind");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(root.join("lock")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let reloaded = SharedCookieJar::load_or_create(path.clone());
    {
        let jar = reloaded.lock().unwrap();
        assert_eq!(jar.cookie_header(&www), format!("SOCS={value}; pref=2; brief=3"), "values and order survive");
        assert_eq!(jar.cookie_header_for_js(&www), format!("SOCS={value}; brief=3"), "HttpOnly survives");
        assert_eq!(jar.cookie_header(&url("https://consent.google.com/")), format!("SOCS={value}"), "host-only survives");
        assert_eq!(jar.cookie_header(&url("http://www.google.com/")), "brief=3", "Secure survives");
        assert_eq!(jar.cookie_header_for_request(&www, &url("https://other.test").origin()), "", "SameSite survives");
        let text = jar.to_persistent_json(makepad_civil_time::now_secs());
        assert!(text.starts_with("{\"version\":1,\"cookies\":[") && !text.contains("sess"), "{text}");
        let again = CookieJar::from_persistent_json(&text, makepad_civil_time::now_secs());
        assert_eq!(again.to_persistent_json(0), jar.to_persistent_json(0), "a reload is stable");
    }
    assert!(reloaded.lock().unwrap().set_cookie(&www, "SOCS=x; Domain=.google.com; Path=/; Max-Age=0"));
    reloaded.flush_if_dirty().unwrap();
    drop(reloaded);
    let third = SharedCookieJar::load_or_create(path.clone());
    assert_eq!(third.lock().unwrap().cookie_header(&www), "pref=2; brief=3", "a deletion persists");

    drop(third);
    let path = dir.join("legacy").join("cookies.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = makepad_civil_time::now_secs();
    let exp = now + 1000;
    let crafted = format!(concat!(
        "{{\"version\":1,\"cookies\":[",
        "{{\"name\":\"ok\",\"value\":\"a\\u0041\\ud83d\\ude00\",\"domain\":\"example.com\",\"host_only\":false,\"path\":\"/\",\"expires\":{e},\"created_at\":{c},\"last_access\":{c},\"secure\":false,\"http_only\":false,\"same_site\":\"Lax\"}},",
        "{{\"name\":\"none\",\"value\":\"1\",\"domain\":\"example.com\",\"host_only\":true,\"path\":\"/\",\"expires\":{e},\"created_at\":{c},\"last_access\":{c},\"secure\":false,\"http_only\":false,\"same_site\":\"None\"}},",
        "{{\"name\":\"__Host-x\",\"value\":\"1\",\"domain\":\"example.com\",\"host_only\":false,\"path\":\"/\",\"expires\":{e},\"created_at\":{c},\"last_access\":{c},\"secure\":true,\"http_only\":false,\"same_site\":\"Lax\"}},",
        "{{\"name\":\"suffix\",\"value\":\"1\",\"domain\":\"com\",\"host_only\":false,\"path\":\"/\",\"expires\":{e},\"created_at\":{c},\"last_access\":{c},\"secure\":false,\"http_only\":false,\"same_site\":\"Lax\"}},",
        "{{\"name\":\"stale\",\"value\":\"1\",\"domain\":\"example.com\",\"host_only\":true,\"path\":\"/\",\"expires\":{c},\"created_at\":{c},\"last_access\":{c},\"secure\":false,\"http_only\":false,\"same_site\":\"Lax\"}}",
        "]}}"), e = exp, c = now - 10);
    let jar = CookieJar::from_persistent_json(&crafted, now);
    assert_eq!(jar.cookie_header(&url("https://example.com/")), "ok=aA\u{1f600}", "only the valid cookie loads");
    for corrupt in [
        "",
        "{\"version\":1,\"cookies\":[{\"name\":",
        "{\"version\":2,\"cookies\":[]}",
        "{\"version\":1,\"cookies\":[]} trailing",
        "{\"version\":1.5,\"cookies\":[]}",
        "\u{0}\u{1}garbage",
    ] {
        std::fs::write(&path, corrupt).unwrap();
        assert!(SharedCookieJar::load_or_create(path.clone()).lock().unwrap().is_empty(), "corrupt {corrupt:?} loads empty");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn post_redirect_301_302_303_307_308_and_origin_headers() {
    let form = url("https://www.example.com/form");
    let mut mock = MockTransport::default();
    let base = "https://www.example.com";
    route(&mut mock, "POST", &format!("{base}/submit"), 302, &[("Location", "/result"), ("Set-Cookie", "s=1; Path=/; Secure")], b"");
    route(&mut mock, "POST", &format!("{base}/see"), 303, &[("Location", "/result"), ("Set-Cookie", "s=2; Path=/")], b"");
    route(&mut mock, "POST", &format!("{base}/moved"), 301, &[("Location", "/result"), ("Set-Cookie", "s=3; Path=/")], b"");
    route(&mut mock, "GET", &format!("{base}/result"), 200, &[], b"done");
    route(&mut mock, "POST", &format!("{base}/keep"), 307, &[("Location", "/kept"), ("Set-Cookie", "s=4; Path=/")], b"");
    route(&mut mock, "POST", &format!("{base}/kept"), 200, &[], b"kept");
    route(&mut mock, "POST", "https://other.test/a", 307, &[("Location", "https://third.test/b")], b"");
    route(&mut mock, "POST", "https://third.test/b", 200, &[], b"");
    route(&mut mock, "POST", "https://other.test/c", 308, &[("Location", "/d"), ("Set-Cookie", "s=5; Path=/; Secure; SameSite=None")], b"");
    route(&mut mock, "POST", "https://other.test/d", 200, &[], b"");
    let mut client = FetchClient::new(mock);
    let post = |target: &str| {
        let req = FetchRequest {
            url: url(target),
            method: "POST".into(),
            headers: headers(&[("Content-Type", "application/x-www-form-urlencoded")]),
            body: b"q=1".to_vec(),
            origin: Some(form.origin()),
            mode: RequestMode::Navigate,
            credentials: CredentialsMode::Include,
            redirect: RedirectMode::Follow,
        };
        let meta = FetchMetadata { referrer: Some(form.clone()), user_activated: true, ..meta(RequestDestination::Document) };
        (req, meta)
    };
    for path in ["/submit", "/see", "/moved"] {
        let (req, meta) = post(&format!("{base}{path}"));
        let res = client.fetch_with_meta(req, meta).unwrap();
        assert_eq!(res.body, b"done", "{path}");
    }
    let sent = client.transport.requests();
    let (first, then) = (&sent[0], &sent[1]);
    assert_eq!(header(first, "origin"), Some(base), "a form POST sends Origin");
    assert_eq!(header(first, "content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(header(first, "sec-fetch-site"), Some("same-origin"));
    assert_eq!(header(first, "sec-fetch-user"), Some("?1"));
    assert_eq!(header(first, "referer"), Some("https://www.example.com/form"));
    assert_eq!(first.body, b"q=1");
    for (i, req) in [(1, then), (3, &sent[3]), (5, &sent[5])] {
        assert_eq!((req.method.as_str(), req.body.len()), ("GET", 0), "hop {i} becomes GET");
        assert_eq!(header(req, "content-type"), None, "hop {i} drops Content-Type");
        assert_eq!(header(req, "origin"), None, "a GET navigation sends no Origin");
    }
    assert_eq!(header(then, "cookie"), Some("s=1"), "Set-Cookie on the 302 is kept");
    assert_eq!(header(&sent[3], "cookie"), Some("s=2"), "303 cookie reaches redirected GET");
    assert_eq!(header(&sent[5], "cookie"), Some("s=3"), "301 cookie reaches redirected GET");

    let (req, meta) = post(&format!("{base}/keep"));
    assert_eq!(client.fetch_with_meta(req, meta).unwrap().body, b"kept");
    let (req, meta) = post("https://other.test/a");
    client.fetch_with_meta(req, meta).unwrap();
    let (req, meta) = post("https://other.test/c");
    client.fetch_with_meta(req, meta).unwrap();
    let sent = client.transport.requests();
    let kept = &sent[7];
    assert_eq!((kept.method.as_str(), kept.body.as_slice()), ("POST", &b"q=1"[..]), "307 keeps method and body");
    assert_eq!(header(kept, "content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(header(kept, "cookie"), Some("s=4"), "307 cookie reaches redirected POST");
    assert_eq!(header(kept, "origin"), Some(base));
    assert_eq!(header(&sent[8], "origin"), Some(base));
    assert_eq!(header(&sent[8], "sec-fetch-site"), Some("cross-site"));
    assert_eq!(header(&sent[8], "referer"), Some("https://www.example.com/"), "cross-origin referrer is the origin");
    assert_eq!(header(&sent[9], "origin"), Some("null"), "a cross-origin hop after a cross-origin request taints Origin");
    assert_eq!(sent[9].body, b"q=1");
    assert_eq!(header(&sent[10], "origin"), Some(base));
    assert_eq!((sent[11].method.as_str(), header(&sent[11], "origin")), ("POST", Some(base)), "308 within one origin keeps Origin");
    assert_eq!(header(&sent[11], "content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(sent[11].body, b"q=1");
    assert_eq!(header(&sent[11], "cookie"), Some("s=5"), "308 cookie reaches redirected POST");
}

#[test]
fn chunked_bws_and_empty_encoded_body_handling() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket);
        let post = read_head(&mut reader);
        assert!(post.starts_with(&format!("POST /form HTTP/1.1\r\nHost: {address}\r\n")));
        assert!(post.contains("\r\nContent-Length: 3\r\n") && post.contains("\r\nContent-Type: text/plain\r\n"));
        let mut payload = [0; 3];
        reader.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"q=1");
        reader.get_mut().write_all(b"HTTP/1.1 302 Found\r\nLocation: /\r\nContent-Length: 0\r\nSet-Cookie: sid=1; Path=/\r\n\r\n").unwrap();
        let get = read_head(&mut reader);
        assert!(get.starts_with(&format!("GET / HTTP/1.1\r\nHost: {address}\r\n")));
        assert!(get.contains("\r\nCookie: sid=1\r\n"));
        assert!(!get.to_ascii_lowercase().contains("\r\ncontent-"));
        let socket = reader.get_mut();
        socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5 ;ext=1\r\nhello\r\n3\t\r\n!!!\r\n0 \r\n\r\n").unwrap();
        socket.flush().unwrap();
    });
    let mut client = FetchClient::default();
    let res = client.fetch(FetchRequest { method: "POST".into(), body: b"q=1".to_vec(),
        headers: headers(&[("Content-Type", "text/plain")]), ..FetchRequest::get(url(&format!("http://{address}/form")))
    }).unwrap();
    assert_eq!(res.body, b"hello!!!", "chunk sizes with BWS");
    server.join().unwrap();

    let limit = 1 << 20;
    for coding in ["gzip", "br", "deflate", "zstd", "gzip, br"] {
        assert_eq!(decode::decode_body(vec![], coding, limit).unwrap(), b"", "empty body under {coding}");
    }
    let gz = makepad_fast_inflate::gzip_compress(b"hi", 6);
    for coding in ["gzip, ", ", gzip", " ,gzip,,"] {
        assert_eq!(decode::decode_body(gz.clone(), coding, limit).unwrap(), b"hi", "list {coding:?}");
    }
    assert!(matches!(decode::decode_body(gz, "gzip, bogus", limit), Err(NetError::UnsupportedEncoding)));
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://empty.test/", 200, &[("Content-Encoding", "gzip")], b"");
    let mut client = FetchClient::new(mock);
    assert_eq!(client.fetch(FetchRequest::get(url("https://empty.test/"))).unwrap().body, b"");
}

#[test]
fn http_keepalive_retries_connection_aborted() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let (closed_tx, closed_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut connections = 0;
        for (body, close) in [("one", false), ("two", true)] {
            let (socket, _) = listener.accept().unwrap();
            connections += 1;
            let mut reader = BufReader::new(socket);
            read_head(&mut reader);
            let connection = if close { "Connection: close\r\n" } else { "" };
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n{connection}\r\n{body}").unwrap();
            reader.get_mut().flush().unwrap();
            // The idle keep-alive socket dies under the client, as a server's
            // idle timeout (or SecureTransport's closed abort) would leave it.
            drop(reader);
            if !close {
                closed_tx.send(()).unwrap();
            }
        }
        connections
    });
    let mut client = FetchClient::default();
    let target = url(&format!("http://{address}/item"));
    assert_eq!(client.fetch(FetchRequest::get(target.clone())).unwrap().body, b"one");
    closed_rx.recv().unwrap();
    assert_eq!(client.fetch(FetchRequest::get(target)).unwrap().body, b"two", "stale pooled socket retried");
    assert_eq!(server.join().unwrap(), 2, "the retry opened a fresh connection");
}

#[test]
fn scheme_relative_and_relative_location_redirects() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://google.com/start", 302, &[("Location", "//www.google.com/search?q=1")], b"");
    route(&mut mock, "GET", "https://www.google.com/search?q=1", 302, &[("Location", "/search?q=2")], b"");
    route(&mut mock, "GET", "https://www.google.com/search?q=2", 302, &[("Location", "next")], b"");
    route(&mut mock, "GET", "https://www.google.com/next", 200, &[], b"end");
    let mut client = FetchClient::new(mock);
    let res = client.fetch(FetchRequest::get(url("https://google.com/start#frag"))).unwrap();
    assert_eq!(res.url.as_str(), "https://www.google.com/next#frag", "fragment carries over");
    assert_eq!(res.body, b"end");
    let hops: Vec<_> = client.transport.requests().iter().map(|r| r.url.as_str()).collect();
    assert_eq!(hops, [
        "https://google.com/start#frag",
        "https://www.google.com/search?q=1#frag",
        "https://www.google.com/search?q=2#frag",
        "https://www.google.com/next#frag",
    ]);
}

#[test]
fn shared_cookie_jar_live_sync_http_and_js() {
    let dir = scratch_dir("shared");
    let path = dir.join("cookies.json");
    let jar = Arc::new(SharedCookieJar::load_or_create(path.clone()));
    let client = |routes: &[(&str, &[(&str, &str)])]| {
        let mut mock = MockTransport::default();
        for (address, fields) in routes {
            route(&mut mock, "GET", address, 200, fields, b"");
        }
        SharedFetchClient::with_cookies_and_profile(mock, NetLimits::default(), jar.clone(), ClientProfile::safari_macos())
    };
    let tab_a = client(&[
        ("https://www.example.com/login", &[("Set-Cookie", "sid=1; Path=/; Secure; HttpOnly"), ("Set-Cookie", "theme=dark; Path=/; Max-Age=3600")]),
        ("https://www.example.com/home", &[]),
    ]);
    let tab_b = client(&[]);
    let page = url("https://www.example.com/home");
    tab_a.fetch(FetchRequest::get(url("https://www.example.com/login"))).unwrap();
    assert_eq!(tab_b.cookies.lock().unwrap().cookie_header_for_js(&page), "theme=dark", "tab B sees tab A's cookie");
    assert!(!jar.persistence_failed() && !path.exists());
    assert_eq!(jar.durable_revision(), jar.lock().unwrap().persistent_revision(), "a persistent Set-Cookie is acknowledged at once");
    assert!(tab_b.cookies.lock().unwrap().set_cookie_from_js(&page, "js=1; Path=/; Max-Age=3600"));
    tab_b.cookies.flush_if_dirty().unwrap();
    tab_a.fetch(FetchRequest::get(page.clone())).unwrap();
    let sent = tab_a.transport.requests();
    assert_eq!(header(&sent[1], "cookie"), Some("sid=1; theme=dark; js=1"), "tab A sends tab B's script cookie");
    drop((tab_a, tab_b, jar));
    let reloaded = SharedCookieJar::load_or_create(path);
    assert_eq!(reloaded.lock().unwrap().cookie_header(&page), "theme=dark; js=1", "persistent cookies only");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn existing_net_s1_limits_compatibility() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://limits.test/ok", 200, &[("A", "1")], b"ok");
    route(&mut mock, "GET", "https://limits.test/many", 200, &[("A", "1"), ("B", "2"), ("C", "3"), ("D", "4")], b"");
    let long = "a".repeat(256);
    route(&mut mock, "GET", "https://limits.test/long", 200, &[("X-Long", &long)], b"");
    let mut client = FetchClient::new(mock);
    client.limits.max_head_bytes = 180;
    client.limits.max_headers = 3;
    let get = |p: &str| FetchRequest::get(url(&format!("https://limits.test/{p}")));
    assert_eq!(client.fetch(get("ok")).unwrap().body, b"ok", "Safari request fields fit under tight response limits");
    let sent = client.transport.requests();
    assert!(sent[0].headers.len() > 3, "the request carries more fields than the response limit");
    assert!(matches!(client.fetch(get("many")), Err(NetError::HeadersTooLarge)), "response field count");
    assert!(matches!(client.fetch(get("long")), Err(NetError::HeadersTooLarge)), "response head size");
    let mut author = get("ok");
    author.headers = headers(&[("X-A", "1"), ("X-B", "2"), ("X-C", "3"), ("X-D", "4")]);
    assert!(matches!(client.fetch(author), Err(NetError::HeadersTooLarge)), "author fields keep strict limits");
    client.limits.max_headers = 0;
    assert!(matches!(client.fetch(get("ok")), Err(NetError::HeadersTooLarge)), "a zero limit still refuses");
}
