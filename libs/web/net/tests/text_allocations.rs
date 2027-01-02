//! Heap allocations of the short texts every request, response and query carries.
#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_web_net::{h3::qpack, origin::SchemefulSite, Headers, NetLimits, StreamHead, StreamRequest, Url, UrlSearchParams};
use std::hint::black_box;
use test_alloc::measured;

const QUERY: &str = "q=compact+strings&hl=en&page=2&sort=caf%C3%A9&empty=&flag";

#[test]
fn short_texts_take_no_allocation() {
    let url = Url::parse(&format!("https://user:pw@www.example.test/search?{QUERY}")).unwrap();
    let pairs = url.search_params();
    assert_eq!(pairs.len(), 6);
    assert!(pairs[3].0 == "sort" && pairs[3].1 == "café");
    assert_eq!(UrlSearchParams(pairs.clone()).to_string(), "q=compact+strings&hl=en&page=2&sort=caf%C3%A9&empty=&flag=");

    let site = SchemefulSite::from_origin(&url.origin()).unwrap();
    let mut request = StreamRequest::new("GET", Url::parse("https://a.test/").unwrap());
    request.headers.clear();
    let head = StreamHead { status: 404, status_text: Some("Not Found".into()), headers: Vec::new(), peer_ip: None };
    let counts = [
        // the pair list and the decode buffer grow
        ("query decode", measured(|| drop(black_box(url.search_params()))), 4),
        // the pair list
        ("query clone", measured(|| drop(black_box(pairs.clone()))), 1),
        ("site clone", measured(|| drop(black_box(site.clone()))), 0),
        // the path
        ("url clone", measured(|| drop(black_box(request.url.clone()))), 1),
        ("method clone", measured(|| drop(black_box(request.method.clone()))), 0),
        ("response head clone", measured(|| drop(black_box(head.clone()))), 0),
    ];
    assert!(counts.iter().all(|(_, n, most)| n <= most), "{counts:?}");
}

const FIELDS: [(&str, &str); 10] = [
    ("content-type", "text/html; charset=utf-8"), ("content-length", "48213"), ("cache-control", "no-cache"),
    ("content-encoding", "gzip"), ("etag", "\"5f3a-1c9e\""), ("vary", "accept-encoding"), ("server", "nginx"),
    ("x-frame-options", "SAMEORIGIN"), ("accept-ranges", "bytes"), ("connection", "keep-alive"),
];

#[test]
fn short_header_fields_take_no_allocation() {
    let fields: Headers = FIELDS.iter().map(|&(k, v)| (k.into(), v.into())).collect();
    let mut long = fields.clone();
    long.push(("content-security-policy".into(), "default-src 'self'; img-src *; ".repeat(20).into()));
    long.push(("set-cookie".into(), "session=0123456789abcdef0123456789abcdef; Secure; HttpOnly".into()));
    let block = qpack::encode(&fields).unwrap();
    let limits = NetLimits::default();
    assert_eq!(qpack::decode(&block, &limits).unwrap(), fields);
    let origin = Url::parse("https://www.example.test/").unwrap().origin();
    let mut list = Headers::with_capacity(FIELDS.len());
    let counts = [
        ("insert", measured(|| list.extend(FIELDS.iter().map(|&(k, v)| (k.into(), v.into())))), 0),
        // the list
        ("clone", measured(|| drop(black_box(fields.clone()))), 1),
        ("clone with long values", measured(|| drop(black_box(long.clone()))), 1),
        ("origin clone", measured(|| drop(black_box(origin.clone()))), 0),
        // the wire bytes of each text not in the static table, and the list as it grows
        ("HTTP/3 decode", measured(|| drop(black_box(qpack::decode(&block, &limits).unwrap()))), 15),
    ];
    assert!(counts.iter().all(|(_, n, most)| n <= most), "{counts:?}");
}

#[test]
fn a_parsed_url_allocates_only_its_long_parts() {
    let base = Url::parse("https://www.example.test/wiki/Some_Page/index.html?old=1#top").unwrap();
    let parse = |input: &str, base: Option<&Url>| {
        let mut url = None;
        let count = measured(|| url = Some(match base {
            Some(base) => Url::parse_with_base(input, base),
            None => Url::parse(input),
        }.unwrap()));
        (url.unwrap().to_string(), count)
    };
    // (input, base, the URL, its path, query and fragment)
    let cases = [
        ("https://www.example.test/wiki/Some_Page/section/index.html", None, "https://www.example.test/wiki/Some_Page/section/index.html", 1),
        ("HTTPS://WWW.Example.TEST/a/./b/%2E%2e/c?q=1#f", None, "https://www.example.test/a/c?q=1#f", 3),
        ("../img/icons/logo.svg?v=3", Some(&base), "https://www.example.test/wiki/img/icons/logo.svg?v=3", 2),
        ("/static/site.css", Some(&base), "https://www.example.test/static/site.css", 1),
        ("?new=2", Some(&base), "https://www.example.test/wiki/Some_Page/index.html?new=2", 2),
        ("#end", Some(&base), "https://www.example.test/wiki/Some_Page/index.html?old=1#end", 3),
    ];
    let counts = cases.map(|(input, base, want, most)| {
        let (url, count) = parse(input, base);
        assert_eq!(url, want);
        (input, count, most)
    });
    println!("(URL, allocations, most): {counts:?}");

    let query = UrlSearchParams((0..50).map(|i| (format!("key{i}").into(), "a b&c".into())).collect());
    let mut text = String::with_capacity(4096);
    let count = measured(|| std::fmt::Write::write_fmt(&mut text, format_args!("{query}")).unwrap());
    assert!(text.starts_with("key0=a+b%26c&key1=a+b%26c&"));
    println!("query of 50 pairs: {count}");
    assert!(counts.iter().all(|(_, n, most)| n <= most), "{counts:?}");
    assert_eq!(count, 0, "a query is written straight to its output");
}
