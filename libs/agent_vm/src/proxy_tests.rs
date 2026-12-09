use super::*;
use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};

fn ip(text: &str) -> IpAddr {
    text.parse().expect("an address")
}

fn v4(bits: u32) -> IpAddr {
    IpAddr::V4(Ipv4Addr::from(bits))
}

#[test]
fn ssrf_guard_blocks_loopback_rfc1918_link_local_metadata_and_multicast() {
    let blocked = [
        "127.0.0.1",
        "127.255.255.254",
        "10.77.0.5",
        "172.16.77.1",
        "192.168.77.1",
        "169.254.169.254",
        "169.254.0.1",
        "100.64.0.1",
        "0.0.0.0",
        "224.0.0.251",
        "239.255.255.250",
        "255.255.255.255",
        "240.0.0.1",
        "198.18.0.1",
        "::1",
        "::",
        "fe80::1",
        "febf::1",
        "fc00::1",
        "fd12:3456:789a::1",
        "ff02::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::127.0.0.1",
        "64:ff9b::7f00:1",
        "64:ff9b:1::1",
        "2002:7f00:1::1",
        "2001:0:1234::1",
        "2001:db8::1",
        "fec0::1",
    ];
    for text in blocked {
        assert!(blocked_reason(ip(text)).is_some(), "{text} must be refused");
    }
    // The RFC 1918 ranges, edge to edge, and the addresses just outside.
    for (bits, is_blocked) in [
        (0x0a00_0000, true),
        (0x0aff_ffff, true),
        (0x09ff_ffff, false),
        (0x0b00_0000, false),
        (0xac10_0000, true),
        (0xac1f_ffff, true),
        (0xac0f_ffff, false),
        (0xac20_0000, false),
        (0xc0a8_0000, true),
        (0xc0a8_ffff, true),
        (0xc0a7_ffff, false),
        (0xc0a9_0000, false),
        (0xa9fe_0000, true),
        (0xa9fe_ffff, true),
        (0xa9fd_ffff, false),
        (0xa9ff_0000, false),
    ] {
        assert_eq!(blocked_reason(v4(bits)).is_some(), is_blocked, "{}", v4(bits));
    }
    let metadata = blocked_reason(ip("169.254.169.254")).unwrap();
    assert!(metadata.contains("metadata"), "the reason names the range: {metadata}");

    for text in [
        "1.1.1.1",
        "8.8.8.8",
        "93.184.215.14",
        "2606:4700:4700::1111",
        "2a00:1450:4001::200e",
        "::ffff:8.8.8.8",
        "64:ff9b::808:808",
    ] {
        assert_eq!(blocked_reason(ip(text)), None, "{text} is a public address");
    }
}

#[test]
fn domain_allow_list_matches_exact_names_and_wildcards_only() {
    assert_eq!(normalize_host("API.OpenAI.com.").as_deref(), Some("api.openai.com"));
    for bad in ["", ".", "a..b", "-a.com", "a-.com", "a b.com", "a/b.com", "a.com:443", "ex ample", "é.com"] {
        assert_eq!(normalize_host(bad), None, "{bad:?} is not a host name");
    }

    assert!(host_matches("api.openai.com", "api.openai.com"));
    assert!(!host_matches("api.openai.com", "evil-api.openai.com"));
    assert!(!host_matches("api.openai.com", "api.openai.com.attacker.net"));
    assert!(!host_matches("api.openai.com", "openai.com"));
    assert!(host_matches("*.example.com", "a.example.com"));
    assert!(host_matches("*.example.com", "a.b.example.com"));
    assert!(!host_matches("*.example.com", "example.com"));
    assert!(!host_matches("*.example.com", "notexample.com"));
    assert!(!host_matches("*.example.com", ".example.com"));

    for literal in ["127.0.0.1", "::1", "[::1]", "127.1", "2130706433", "0x7f.0.0.1", "0x7f000001", "1.2.3.4"] {
        assert!(is_ip_literal(literal), "{literal} is an address, not a name");
    }
    for name in ["api.openai.com", "a1.example.com", "1e100.net", "0x.example", "cafe.example"] {
        assert!(!is_ip_literal(name), "{name} is a name");
    }

    let mut policy = ProxyPolicy::default();
    assert_eq!(policy.allow_list(), DEFAULT_ALLOW_LIST);
    let rejected = policy.set_allow_list([
        " Api.Example.com ",
        "*.example.org",
        "api.example.com",
        "",
        "*.com",
        "*",
        "127.0.0.1",
        "http://x.example",
        "*.*.example.com",
    ]);
    assert_eq!(policy.allow_list(), ["api.example.com", "*.example.org"]);
    assert_eq!(rejected, ["*.com", "*", "127.0.0.1", "http://x.example", "*.*.example.com"]);
    assert!(policy.allows_host("deep.sub.example.org"));
    assert!(!policy.allows_host("api.openai.com"), "the old list is gone");
    assert!(!ProxyPolicy::deny_all().allows_host("api.openai.com"));
}

/// A resolver that answers from a table and counts its lookups.
#[derive(Default)]
pub(crate) struct TableResolver {
    pub(crate) table: HashMap<&'static str, Vec<&'static str>>,
    pub(crate) lookups: Arc<AtomicUsize>,
}

impl Resolver for TableResolver {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        match self.table.get(host) {
            Some(addrs) => Ok(addrs.iter().map(|a| SocketAddr::new(ip(a), port)).collect()),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "no such host")),
        }
    }
}

/// A dialer that records what it was asked for and connects to a local
/// test server instead.
struct TestDialer {
    target: Option<SocketAddr>,
    tls: bool,
    dialed: Arc<Mutex<Vec<(String, SocketAddr, bool)>>>,
}

impl Dialer for TestDialer {
    fn dial(&self, host: &str, addr: SocketAddr, tls: bool) -> io::Result<UpstreamConn> {
        lock(&self.dialed).push((host.to_string(), addr, tls));
        let target = self.target.ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))?;
        UpstreamConn::from_tcp(TcpStream::connect(target)?)
    }
    fn supports_tls(&self) -> bool {
        self.tls
    }
}

struct Fixture {
    proxy: EgressProxy,
    lookups: Arc<AtomicUsize>,
    dialed: Arc<Mutex<Vec<(String, SocketAddr, bool)>>>,
}

fn fixture(target: Option<SocketAddr>, tls: bool) -> Fixture {
    let mut policy = ProxyPolicy::default();
    policy.set_allow_list([
        "api.example.com",
        "*.internal.example",
        "rebind.example.com",
        "metadata.example.com",
        "gone.example.com",
        "empty.example.com",
    ]);
    let resolver = TableResolver {
        table: HashMap::from([
            ("api.example.com", vec!["93.184.215.14", "2606:4700:4700::1111"]),
            ("lan.internal.example", vec!["192.168.77.20"]),
            ("loop.internal.example", vec!["127.0.0.1"]),
            ("rebind.example.com", vec!["93.184.215.14", "10.77.0.9"]),
            ("metadata.example.com", vec!["169.254.169.254"]),
            ("empty.example.com", vec![]),
            ("unlisted.example.net", vec!["93.184.215.14"]),
        ]),
        lookups: Arc::default(),
    };
    let lookups = resolver.lookups.clone();
    let dialed = Arc::new(Mutex::new(Vec::new()));
    let dialer = TestDialer { target, tls, dialed: dialed.clone() };
    Fixture { proxy: EgressProxy::with_parts(policy, Box::new(resolver), Box::new(dialer)), lookups, dialed }
}

#[test]
fn authorize_resolves_on_the_host_and_refuses_private_answers() {
    let f = fixture(None, false);

    let ok = f.proxy.authorize("API.Example.com.", 443).expect("allowed");
    assert_eq!((ok.host.as_str(), ok.port, ok.addrs.len()), ("api.example.com", 443, 2));
    assert!(ok.inject.is_none() && !ok.tls);

    // Not on the list: refused before any lookup.
    let before = f.lookups.load(Ordering::SeqCst);
    let err = f.proxy.authorize("unlisted.example.net", 443).unwrap_err();
    assert!(err.contains("not on the allow-list"), "{err}");
    for literal in ["127.0.0.1", "169.254.169.254", "[::1]", "2130706433", "127.1"] {
        let err = f.proxy.authorize(literal, 443).unwrap_err();
        assert!(err.contains("IP address literals"), "{literal}: {err}");
    }
    let err = f.proxy.authorize("api.example.com", 22).unwrap_err();
    assert!(err.contains("port 22"), "{err}");
    assert!(f.proxy.authorize("bad host", 443).is_err());
    assert_eq!(f.lookups.load(Ordering::SeqCst), before, "no lookup for a refused name or port");

    // Allow-listed names that resolve into forbidden ranges.
    for (host, range) in [
        ("lan.internal.example", "private LAN"),
        ("loop.internal.example", "loopback"),
        ("metadata.example.com", "metadata"),
        ("rebind.example.com", "private LAN"),
    ] {
        let err = f.proxy.authorize(host, 443).unwrap_err();
        assert!(err.contains(range), "{host}: {err}");
    }
    let err = f.proxy.authorize("gone.example.com", 443).unwrap_err();
    assert!(err.contains("cannot resolve"), "{err}");
    let err = f.proxy.authorize("empty.example.com", 443).unwrap_err();
    assert!(err.contains("no address"), "{err}");

    // `authorize` alone logs nothing and dials nothing.
    assert!(f.proxy.audit_snapshot().is_empty());
    assert!(lock(&f.dialed).is_empty());
}

#[test]
fn open_dials_the_vetted_address_and_audits_every_decision() {
    // The "upstream": answers one line and echoes what it got.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).unwrap();
        stream.write_all(b"pong:").unwrap();
        stream.write_all(&buf).unwrap();
    });
    let f = fixture(Some(target), false);

    let mut stream = f.proxy.open("api.example.com", 443).unwrap_or_else(|e| panic!("{e}"));
    assert!(stream.injector.is_none());
    {
        let dialed = lock(&f.dialed);
        assert_eq!(dialed.len(), 1, "the first vetted address connected");
        assert_eq!(dialed[0], ("api.example.com".to_string(), "93.184.215.14:443".parse().unwrap(), false));
    }
    stream.conn.writer.write_all(b"hello").unwrap();
    stream.audit.add_tx(5);
    let mut reply = [0u8; 10];
    stream.conn.reader.read_exact(&mut reply).unwrap();
    stream.audit.add_rx(reply.len());
    assert_eq!(&reply, b"pong:hello");
    (stream.conn.closer)();
    server.join().unwrap();

    assert!(f.proxy.open("unlisted.example.net", 443).is_err());
    assert!(f.proxy.open("metadata.example.com", 80).is_err());
    assert!(f.proxy.open("evil\r\nhost\x1b[31m", 443).is_err());

    let log = f.proxy.audit_snapshot();
    assert_eq!(log.len(), 4);
    assert_eq!(
        (log[0].host.as_str(), log[0].port, log[0].allowed, log[0].bytes_tx, log[0].bytes_rx),
        ("api.example.com", 443, true, 5, 10)
    );
    assert_eq!(log[0].reason, "allowed");
    assert!(log[0].timestamp_ms > 1_600_000_000_000, "a wall-clock time stamp");
    assert!(!log[1].allowed && log[1].reason.contains("allow-list"));
    assert!(!log[2].allowed && log[2].reason.contains("metadata") && log[2].port == 80);
    assert_eq!(log[3].host, "evilhost[31m", "control characters never reach the log");
    assert_eq!(log.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 3, 4]);

    // An upstream that refuses every address is a logged denial.
    let f = fixture(None, false);
    let err = f.proxy.open("api.example.com", 443).err().unwrap();
    assert!(err.contains("cannot connect"), "{err}");
    assert_eq!(lock(&f.dialed).len(), 2, "every vetted address was tried");
    let log = f.proxy.audit_snapshot();
    assert!(log.len() == 1 && !log[0].allowed);
}

#[test]
fn audit_ring_is_bounded_and_keeps_counting_live_connections() {
    let f = fixture(None, false);
    let generation = f.proxy.audit_generation();
    for _ in 0..AUDIT_CAPACITY + 10 {
        let _ = f.proxy.open("unlisted.example.net", 443);
    }
    let log = f.proxy.audit_snapshot();
    assert_eq!(log.len(), AUDIT_CAPACITY);
    assert_eq!(log[0].id, 11, "the oldest ten left the ring");
    assert_eq!(log.last().unwrap().id, (AUDIT_CAPACITY + 10) as u64);
    assert!(f.proxy.audit_generation() > generation);

    // A handle to an event that left the ring counts into nothing; one
    // to a live event finds it wherever the ring has moved it.
    let gone = AuditHandle { ring: f.proxy.audit.clone(), id: 3 };
    gone.add_tx(100);
    let live = AuditHandle { ring: f.proxy.audit.clone(), id: 500 };
    live.add_rx(7);
    let log = f.proxy.audit_snapshot();
    assert_eq!(log.iter().map(|e| e.bytes_tx).sum::<u64>(), 0);
    assert_eq!(log.iter().find(|e| e.id == 500).unwrap().bytes_rx, 7);
}

#[test]
fn credential_injection_stays_on_the_host() {
    let secret = "sk-test-0123456789";
    let rule = InjectRule::new(
        "API.Example.com",
        vec![
            ("Authorization".to_string(), format!("Bearer {secret}")),
            ("x-api-key".to_string(), secret.to_string()),
        ],
        InjectUpstream::Tls,
    )
    .unwrap();
    assert_eq!(rule.host(), "api.example.com");
    assert!(!format!("{rule:?}").contains(secret), "Debug never prints a header value");
    assert!(format!("{rule:?}").contains("Authorization"));

    // Rules that could smuggle a header line or name no host are refused.
    let bad_value = vec![("X".to_string(), "a\r\nEvil: 1".to_string())];
    assert!(InjectRule::new("api.example.com", bad_value, InjectUpstream::Tls).is_err());
    let bad_name = vec![("X: y\r\nZ".to_string(), "1".to_string())];
    assert!(InjectRule::new("api.example.com", bad_name, InjectUpstream::Tls).is_err());
    assert!(InjectRule::new("127.0.0.1", Vec::new(), InjectUpstream::Tls).is_err());

    // The head arrives in pieces; the guest's own headers of the same
    // names are dropped, whatever their case; the body passes through.
    let mut injector = HeaderInjector::new(&rule);
    let request = b"POST /v1/messages HTTP/1.1\r\nHost: api.example.com\r\nauthorization: Bearer guest-guess\r\nX-API-KEY: nope\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbody";
    let mut forwarded = Vec::new();
    for chunk in request.chunks(7) {
        forwarded.extend(injector.push(chunk).unwrap());
    }
    forwarded.extend(injector.push(b"-more").unwrap());
    assert_eq!(
        String::from_utf8(forwarded).unwrap(),
        format!(
            "POST /v1/messages HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 4\r\nConnection: close\r\nAuthorization: Bearer {secret}\r\nx-api-key: {secret}\r\n\r\nbody-more"
        )
    );

    // Not HTTP, or a head that never ends: an error, nothing forwarded.
    for not_http in [&b"\x16\x03\x01 tls client hello\r\n\r\n"[..], b"a b c d HTTP/1.0\r\n\r\n", b"HTTP/1.0\r\n\r\n"] {
        let mut injector = HeaderInjector::new(&rule);
        assert!(injector.push(not_http).is_err(), "{:?}", String::from_utf8_lossy(not_http));
    }
    let mut injector = HeaderInjector::new(&rule);
    let mut result = Ok(Vec::new());
    for _ in 0..(MAX_INJECT_HEAD / 1024 + 2) {
        result = injector.push(&[b'a'; 1024]);
        if result.is_err() {
            break;
        }
        assert_eq!(result.as_ref().unwrap().len(), 0, "nothing leaves before the head is whole");
    }
    assert!(result.is_err(), "an endless head is refused");

    // In the proxy: the rule applies to the plain-HTTP port only, goes
    // out over TLS on 443, and is refused outright without a TLS dialer.
    let with_rule = |tls: bool, upstream: InjectUpstream| {
        let f = fixture(None, tls);
        let mut policy = f.proxy.policy();
        policy.add_inject_rule(
            InjectRule::new("api.example.com", vec![("x-api-key".to_string(), secret.to_string())], upstream).unwrap(),
        );
        f.proxy.set_policy(policy);
        f
    };
    let f = with_rule(true, InjectUpstream::Tls);
    let auth = f.proxy.authorize("api.example.com", 80).unwrap();
    assert!(auth.tls && auth.port == 443 && auth.inject.is_some());
    assert!(auth.addrs.iter().all(|a| a.port() == 443));
    let tunnel = f.proxy.authorize("api.example.com", 443).unwrap();
    assert!(tunnel.inject.is_none() && !tunnel.tls, "a CONNECT tunnel is opaque: nothing injected");

    let f = with_rule(false, InjectUpstream::Tls);
    let err = f.proxy.authorize("api.example.com", 80).unwrap_err();
    assert!(err.contains("clear text"), "{err}");
    assert!(!err.contains(secret));

    let f = with_rule(false, InjectUpstream::PlainHttp);
    let auth = f.proxy.authorize("api.example.com", 80).unwrap();
    assert!(!auth.tls && auth.port == 80 && auth.inject.is_some());

    // A rule makes its host reachable; the audit line names the headers,
    // never their values.
    let mut policy = ProxyPolicy::deny_all();
    policy.add_inject_rule(
        InjectRule::new("keys.example.com", vec![("x-api-key".to_string(), secret.to_string())], InjectUpstream::PlainHttp).unwrap(),
    );
    assert!(policy.allows_host("keys.example.com"));
    assert!(!format!("{policy:?}").contains(secret));
}
