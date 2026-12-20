//! WHATWG URL parsing, host and setter cases that the parser once got wrong.
use makepad_web_net::Url;

fn resolve(input: &str, base: &str) -> Option<String> {
    Url::parse_with_base(input, &Url::parse(base).unwrap())
        .ok()
        .map(|u| u.to_string())
}
fn parse(input: &str) -> Option<String> {
    Url::parse(input).ok().map(|u| u.to_string())
}

#[test]
fn parser_states() {
    assert_eq!(resolve("C|", "file://host/dir/file").unwrap(), "file://host/C:");
    assert_eq!(resolve("file:/C:/", "file://host/").unwrap(), "file://host/C:/");
    assert_eq!(resolve("?i", "sc:sd"), None);
    assert_eq!(resolve("#i", "sc:sd").unwrap(), "sc:sd#i");
    assert_eq!(resolve("http:foo", "http://a/b/c").unwrap(), "http://a/b/foo");
    assert_eq!(
        parse("foo://h/^{}|?^#^").unwrap(),
        "foo://h/%5E%7B%7D|?^#^"
    );
    assert_eq!(parse("sc://h/a/.%2E/%2e").unwrap(), "sc://h/");
    assert_eq!(parse("data:x  ?q").unwrap(), "data:x %20?q");
}

#[test]
fn domains_to_ascii() {
    let host = |input| Url::parse(input).ok().map(|u| u.host().unwrap().to_string());
    // An ASCII domain is only lowercased, even with a bad Punycode label.
    assert_eq!(host("https://XN--/").unwrap(), "xn--");
    assert_eq!(host("https://xn--a.b/").unwrap(), "xn--a.b");
    assert_eq!(host("https://xn--a.ß/"), None);
    assert_eq!(host("http://GOO\u{200b}\u{2060}\u{feff}goo.com/").unwrap(), "googoo.com");
    assert_eq!(host("http://\u{fdd0}zyx.com/"), None);
    assert_eq!(host("https://xn--te\u{161}la/"), None);
    assert_eq!(host("https://\u{ffff}y/"), None);
    assert_eq!(host("https://\u{ad}/"), None);
    assert_eq!(host("https://a\u{200d}.example/"), None);
    assert_eq!(
        host("https://\u{dc1}\u{dca}\u{200d}\u{dbb}\u{dd3}/").unwrap(),
        "xn--10cl1a0b660p"
    );
}

#[test]
fn setters_use_the_state_overrides() {
    let edit = |input, apply: fn(&mut Url)| {
        let mut url = Url::parse(input).unwrap();
        apply(&mut url);
        url.to_string()
    };
    let protocol = |u: &mut Url| {
        u.set_protocol("h\nttps:foo : bar");
    };
    assert_eq!(edit("http://a/", protocol), "https://a/");
    assert_eq!(edit("file:///t", protocol), "file:///t");
    assert_eq!(
        edit("a://h", |u| {
            u.set_protocol("B");
        }),
        "b://h"
    );
    assert_eq!(
        edit("mailto:a@b", |u| {
            u.set_username("me");
        }),
        "mailto:a@b"
    );
    assert_eq!(
        edit("https://h/", |u| {
            u.set_username("t\tt");
        }),
        "https://t%09t@h/"
    );
    assert_eq!(
        edit("https://h:8000/", |u| {
            u.set_port("90\0x");
        }),
        "https://h:90/"
    );
    assert_eq!(
        edit("https://h/", |u| {
            u.set_host("g:443/x");
        }),
        "https://g/"
    );
    assert_eq!(
        edit("https://h:8/", |u| {
            assert!(u.set_host("g:"));
        }),
        "https://g:8/"
    );
    assert_eq!(
        edit("https://h/", |u| {
            u.set_hostname("g:1");
        }),
        "https://h/"
    );
    assert_eq!(
        edit("sc://x/", |u| {
            u.set_host("#");
        }),
        "sc:///"
    );
    assert_eq!(
        edit("file://m/", |u| {
            u.set_pathname("\\\\");
        }),
        "file://m//"
    );
    assert_eq!(
        edit("sc://h/", |u| {
            u.set_pathname("a?#");
        }),
        "sc://h/a%3F%23"
    );
    assert_eq!(edit("http://h/", |u| u.set_search(" ")), "http://h/?%20");
    assert_eq!(edit("http://h/#a", |u| u.set_hash("#b\0")), "http://h/#b%00");
}

#[test]
fn domains_follow_uts46() {
    let host = |input: &str| Url::parse(input).ok().map(|u| u.host().unwrap().to_string());
    // Mapped: case folding, compatibility forms and ignored code points.
    assert_eq!(host("https://loC\u{1d400}\u{1d40b}host/").unwrap(), "localhost");
    assert_eq!(host("https://FA\u{1e9e}.de/").unwrap(), "xn--fa-hia.de");
    assert_eq!(host("https://a\u{ad}\u{3002}\u{13a0}/").unwrap(), "a.xn--58d");
    // Disallowed code points, a leading mark, and joiners out of context.
    for bad in ["a\u{2488}com", "a\u{2025}b", "a\u{1680}b", "a\u{fffd}", "\u{301}a", "a\u{200c}b", "a\u{200d}b"] {
        assert_eq!(host(&format!("https://{bad}/")), None, "{bad:?}");
    }
    assert!(host("https://\u{628}\u{200c}\u{628}/").is_some(), "U+200C between joining letters");
    // The Bidi rule covers every label once one is right-to-left.
    assert!(host("https://\u{5d0}.a/").is_some());
    assert_eq!(host("https://\u{5d0}.1a/"), None);
}
