#![forbid(unsafe_code)]

use makepad_web_net::origin::{tls_session_partition, ProfileTag, StorageKey, StorageNamespace};
use makepad_web_net::{Origin, Url};
use std::path::Path;

fn origin(url: &str) -> Origin { Url::parse(url).unwrap().origin() }

#[test]
fn profile_identity_survives_restart_and_separates_every_store() {
    let open = |root: &str| StorageNamespace::Persistent(ProfileTag::from_root(Path::new(root)));
    let keys = |ns: StorageNamespace| {
        let site = origin("https://a.example");
        let request = origin("https://b.example");
        (
            ns.cookie_partition(&site, &request, false).unwrap(),
            ns.http_cache_partition(&site, &site, &request, false).unwrap(),
            ns.storage_partition(&site, &request).unwrap(),
            ns.service_worker_partition(&site, &request).unwrap(),
            tls_session_partition(&ns.tls_namespace(&site, 1).unwrap(), "b.example", 443),
        )
    };
    let a = keys(open("profiles/one"));
    let transient = StorageNamespace::transient();
    assert_ne!(transient, StorageNamespace::transient());
    assert_eq!(a, keys(open("profiles/one")));
    for other in [open("profiles/two"), transient] {
        let b = keys(other);
        assert_ne!(a.0, b.0);
        assert_ne!(a.1, b.1);
        assert_ne!(a.2, b.2);
        assert_ne!(a.3, b.3);
        assert_ne!(a.4, b.4);
    }
}

#[test]
fn cookies_only_add_the_schemeful_top_site_for_chips() {
    let ns = StorageNamespace::transient();
    let top = origin("https://one.example.co.uk");
    let sibling = origin("https://two.example.co.uk:444");
    let other = origin("https://other.co.uk");
    let req = origin("https://cdn.assets.test");
    let jar = ns.cookie_partition(&top, &req, false).unwrap();
    assert_eq!(Some(&jar), ns.cookie_partition(&other, &origin("http://assets.test:8080"), false).as_ref());
    assert_ne!(Some(&jar), ns.cookie_partition(&top, &other, false).as_ref());
    let chips = ns.cookie_partition(&top, &req, true).unwrap();
    assert_ne!(chips, jar);
    assert_eq!(chips, ns.cookie_partition(&sibling, &req, true).unwrap());
    assert_ne!(chips, ns.cookie_partition(&other, &req, true).unwrap());
    assert_ne!(chips, ns.cookie_partition(&origin("http://example.co.uk"), &req, true).unwrap());
    assert_eq!(chips, ns.cookie_partition(&origin("wss://example.co.uk"), &req, true).unwrap());
    assert_eq!(ns.cookie_partition(&origin("ws://a.test"), &req, true),
        ns.cookie_partition(&origin("http://a.test"), &req, true));
    let ftp = origin("ftp://a.test");
    assert!(ns.cookie_partition(&top, &ftp, false).is_none());
    assert!(ns.cookie_partition(&ftp, &req, true).is_none());
}

#[test]
fn cache_isolates_both_sites_the_full_request_origin_and_credentials() {
    let ns = StorageNamespace::transient();
    let top = origin("https://one.test");
    let frame = origin("https://two.test");
    let req = origin("https://three.test");
    let cache = ns.http_cache_partition(&top, &frame, &req, true).unwrap();
    assert_eq!(cache, ns.http_cache_partition(&origin("https://a.one.test"), &origin("https://b.two.test:444"), &req, true).unwrap());
    assert_ne!(cache, ns.http_cache_partition(&frame, &frame, &req, true).unwrap());
    assert_ne!(cache, ns.http_cache_partition(&top, &top, &req, true).unwrap());
    assert_ne!(cache, ns.http_cache_partition(&top, &frame, &origin("https://three.test:444"), true).unwrap());
    assert_ne!(cache, ns.http_cache_partition(&top, &frame, &req, false).unwrap());
}

#[test]
fn storage_and_service_workers_match_site_and_exact_origin() {
    let ns = StorageNamespace::Persistent(ProfileTag(5));
    let top = origin("https://a.test");
    let frame = origin("https://b.test");
    let keys = |site: &Origin, doc: &Origin| (
        ns.storage_partition(site, doc).unwrap(), ns.service_worker_partition(site, doc).unwrap(),
    );
    let a = keys(&top, &frame);
    assert_eq!(a, keys(&origin("https://sub.a.test:444"), &frame));
    assert_eq!(a.0.top_site().as_str(), "https://a.test");
    for b in [keys(&frame, &frame), keys(&top, &origin("https://sub.b.test")), keys(&top, &origin("https://b.test:444"))] {
        assert_ne!(a.0, b.0);
        assert_ne!(a.1, b.1);
    }
}

#[test]
fn storage_keys_roundtrip_with_one_spelling_per_partition() {
    let ns = StorageNamespace::transient();
    let frame = origin("https://cdn.widget.test:8443");
    let first = ns.storage_partition(&origin("https://widget.test"), &frame).unwrap();
    let third = ns.storage_partition(&origin("https://shop.news.test:444"), &frame).unwrap();
    assert_eq!(first.key(), &StorageKey::from(&frame));
    assert_ne!(first.key(), third.key());
    assert_eq!(first.key().to_string(), "https://cdn.widget.test:8443");
    assert_eq!(third.key().to_string(), "partition https://news.test\nhttps://cdn.widget.test:8443");
    for key in [first.key(), third.key()] {
        assert_eq!(StorageKey::parse(&key.to_string()).as_ref(), Some(key));
    }
    for invalid in [
        "null", "https://a.test/", "https://user@a.test", "https://a.test:443",
        "partition https://a.test\nhttps://a.test", "partition https://sub.a.test\nhttps://b.test",
        "partition https://a.test\nhttps://b.test\n", "partition https://a.test\nhttps://b.test\nhttps://c.test",
    ] {
        assert_eq!(StorageKey::parse(invalid), None, "{invalid:?}");
    }
}

#[test]
fn tls_tickets_cannot_follow_an_endpoint_across_contexts_or_top_sites() {
    let ns = StorageNamespace::transient();
    let scope = ns.tls_namespace(&origin("https://a.test"), 7).unwrap();
    let ticket = tls_session_partition(&scope, "API.test", 443);
    assert_eq!(ticket, tls_session_partition(&scope, "api.test", 443));
    assert_ne!(ticket, tls_session_partition(&scope, "api.test", 8443));
    assert_ne!(ticket, tls_session_partition(&scope, "b.test", 443));
    for (url, context) in [("https://a.test", 8), ("https://b.test", 7)] {
        assert_ne!(ticket, tls_session_partition(&ns.tls_namespace(&origin(url), context).unwrap(), "api.test", 443));
    }
}

#[test]
fn opaque_components_cannot_name_any_persistent_partition() {
    let ns = StorageNamespace::Persistent(ProfileTag(1));
    let site = origin("https://a.test");
    let opaque = origin("data:,hello");
    assert_ne!(opaque, origin("data:,hello"));
    assert_eq!(opaque, opaque.clone());
    for null in [opaque, Origin::Opaque(1), Origin::Opaque(0)] {
        for (top, request) in [(&site, &null), (&null, &site)] {
            assert!(ns.storage_partition(top, request).is_none());
            assert!(ns.service_worker_partition(top, request).is_none());
            assert!(ns.cookie_partition(top, request, true).is_none());
            assert!(ns.cookie_partition(top, request, false).is_none());
            assert!(ns.http_cache_partition(top, &site, request, false).is_none());
        }
        assert!(ns.http_cache_partition(&site, &null, &site, true).is_none());
        assert!(ns.tls_namespace(&null, 1).is_none());
    }
}
