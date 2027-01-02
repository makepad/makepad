#![forbid(unsafe_code)]
//! Which addresses web content may connect to. Every refusal here is the policy's own typed error,
//! next to a listener that nothing reached, and next to the same connection made by content that
//! may reach it.

use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
use makepad_os_net::tls13::{TlsClientConfig, TlsServerConfig, TlsStream};
use makepad_web_net::h3::AltSvcTransport;
use makepad_web_net::{
    reachable_addrs, with_initiator, with_lookup, AddressSpace, AddressSpaces, CancelToken, FetchMetadata, FetchRequest,
    H2Profile, LocalNetworkBlocked, MockTransport, NetError, NetLimits, NetTransport, Origin, PageSocketTransport,
    RawHttpRequest, RawHttpResponse, RequestDestination, ResponseMetadata, SharedFetchClient, SocketWsTransport, StreamRequest,
    TcpTransport, Url, WsError, WsTransport,
};
use std::cell::Cell;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);
const PUBLIC_PAGE: &str = "https://public.example";
const METADATA: IpAddr = IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254));
/// The first hosts of the three RFC 1918 networks.
const RFC1918: [u32; 3] = [0x0a00_0001, 0xac10_0001, 0xc0a8_0001];

fn url(s: &str) -> Url { Url::parse(s).unwrap() }
fn origin(s: &str) -> Origin { url(s).origin() }
fn private(n: usize) -> IpAddr { Ipv4Addr::from(RFC1918[n]).into() }
fn literal(ip: IpAddr) -> String { if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() } }

/// The addresses no public page may reach, with the space each is in.
fn closed_to_the_public() -> Vec<(IpAddr, AddressSpace)> {
    let mut targets: Vec<(IpAddr, AddressSpace)> = ["127.0.0.1", "127.9.8.7", "0.0.0.0", "::", "::1", "::ffff:127.0.0.1", "::ffff:169.254.169.254",
        "64:ff9b::7f00:1", "2002:7f00:1::", "fe80::1"].iter().map(|ip| (ip.parse().unwrap(), AddressSpace::Local)).collect();
    targets.push((METADATA, AddressSpace::Local));
    targets.extend((0..3).map(|n| (private(n), AddressSpace::Private)));
    targets.extend(RFC1918.map(|ip| (Ipv4Addr::from(ip).to_ipv6_mapped().into(), AddressSpace::Private)));
    // The last is a Teredo tunnel to 127.0.0.1, which it has inverted.
    targets.extend(["fc00::1", "fd00:ec2::254", "fec0::1", "2001:0:4136:e378:8000:63bf:80ff:fffe"].map(|ip| (ip.parse().unwrap(), AddressSpace::Private)));
    targets
}

/// The refusal inside a transport's error; anything else fails the test.
fn refusal(error: &io::Error) -> LocalNetworkBlocked {
    assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
    LocalNetworkBlocked::in_error(error).unwrap_or_else(|| panic!("not the address policy: {error}"))
}
fn net_refusal<T>(result: Result<T, NetError>) -> LocalNetworkBlocked {
    match result {
        Err(NetError::Io(error)) => refusal(&error),
        Err(error) => panic!("not the address policy: {error}"),
        Ok(_) => panic!("connected"),
    }
}
fn ws_refusal<T>(result: Result<T, WsError>) -> LocalNetworkBlocked {
    match result {
        Err(WsError::Io(error)) => refusal(&error),
        Err(error) => panic!("not the address policy: {error}"),
        Ok(_) => panic!("connected"),
    }
}

/// A listener that counts what reached it.
struct Watched(TcpListener);
impl Watched {
    fn new() -> Self { Self(TcpListener::bind("127.0.0.1:0").unwrap()) }
    fn port(&self) -> u16 { self.0.local_addr().unwrap().port() }
    /// Connections made since the last look. One made by this process is in the backlog already.
    fn connections(&self) -> usize {
        self.0.set_nonblocking(true).unwrap();
        let n = std::iter::from_fn(|| self.0.accept().ok()).count();
        self.0.set_nonblocking(false).unwrap();
        n
    }
    /// Answers `n` requests, each on its connection, with `body`.
    fn answer(&self, n: usize, body: &'static str) -> JoinHandle<Vec<String>> {
        let listener = self.0.try_clone().unwrap();
        thread::spawn(move || (0..n).map(|_| {
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket);
            let head = read_head(&mut reader);
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            head
        }).collect())
    }
}
fn read_head(reader: &mut BufReader<TcpStream>) -> String {
    reader.get_ref().set_read_timeout(Some(WAIT)).unwrap();
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") { assert_ne!(reader.read_line(&mut head).unwrap(), 0); }
    head
}

fn get(target: &str) -> RawHttpRequest {
    RawHttpRequest { method: "GET".into(), url: url(target), headers: vec![], body: vec![] }
}
fn client(transport: TcpTransport) -> SharedFetchClient<TcpTransport> {
    SharedFetchClient::new(transport, NetLimits::default())
}
fn navigation(target: &str, destination: RequestDestination, from: Option<&str>) -> (FetchRequest, FetchMetadata) {
    let mut request = FetchRequest::get(url(target));
    request.origin = from.map(origin);
    let mut meta = FetchMetadata::default_for(&request);
    meta.destination = destination;
    (request, meta)
}

#[test]
fn addresses_are_public_private_or_local_in_every_notation() {
    for (ip, space) in closed_to_the_public() { assert_eq!(AddressSpace::of(ip), space, "{ip}"); }
    for ip in [0x6440_0001u32, 0x647f_ffff, 0xac1f_ffff, 0xc612_0001, 0xe000_0001, 0xffff_ffff].map(Ipv4Addr::from) {
        assert_eq!(AddressSpace::of(ip.into()), AddressSpace::Private, "{ip}");
    }
    // The neighbours of each range, and translated public addresses.
    for ip in ["1.1.1.1", "9.255.255.255", "11.0.0.0", "100.63.255.255", "100.128.0.0", "126.255.255.255", "128.0.0.0", "169.253.255.255",
        "169.255.0.0", "172.15.255.255", "172.32.0.0", "192.167.255.255", "192.169.0.0", "198.17.255.255", "198.20.0.0", "223.255.255.255",
        "2001:1::1", "2001:200::1", "2606:4700::1111", "::ffff:1.1.1.1", "64:ff9b::101:101", "2002:101:101::1"] {
        assert_eq!(AddressSpace::of(ip.parse().unwrap()), AddressSpace::Public, "{ip}");
    }
    assert!(AddressSpace::Local < AddressSpace::Private && AddressSpace::Private < AddressSpace::Public);
}

#[test]
fn a_public_page_reaches_no_local_or_private_address_by_any_transport() {
    let watched = Watched::new();
    let port = watched.port();
    let datagrams = UdpSocket::bind("127.0.0.1:0").unwrap();
    datagrams.set_nonblocking(true).unwrap();
    let h3_port = datagrams.local_addr().unwrap().port();
    let (targets, limits) = (closed_to_the_public(), NetLimits::default());
    let fetcher = client(TcpTransport::default());
    for &(ip, space) in &targets {
        let host = literal(ip);
        let refused = LocalNetworkBlocked { initiator: AddressSpace::Public, target: space };
        // The fetch layer finds out by itself whose request it is.
        for scheme in ["http", "https"] {
            let request = FetchRequest::cors(url(&format!("{scheme}://{host}:{port}/")), origin(PUBLIC_PAGE));
            assert_eq!(net_refusal(fetcher.fetch(request)), refused, "{scheme} {ip}");
        }
        with_initiator(AddressSpace::Public, || {
            let http = format!("http://{host}:{port}/");
            assert_eq!(net_refusal(PageSocketTransport(H2Profile::Chromium).round_trip(&get(&http), &limits)), refused, "pooled {ip}");
            let stream = StreamRequest::new("GET", url(&http));
            assert_eq!(net_refusal(PageSocketTransport(H2Profile::Safari).round_trip_stream(stream, CancelToken::new())), refused, "stream {ip}");
            for scheme in ["ws", "wss"] {
                let target = url(&format!("{scheme}://{host}:{port}/"));
                assert_eq!(ws_refusal(SocketWsTransport.connect(&target, WAIT)), refused, "{scheme} {ip}");
                assert_eq!(ws_refusal(SocketWsTransport.connect_profiled(&target, WAIT, H2Profile::Chromium)), refused, "{scheme} {ip}");
            }
        });
        // An HTTP/3 alternative that points at the address: the dial is refused and the request
        // goes to the transport behind it.
        let mut inner = MockTransport::default();
        let page = url("https://public.example/");
        inner.insert("GET", &page, RawHttpResponse { headers: vec![("Alt-Svc".into(), format!("h3=\":{h3_port}\"").into())], ..RawHttpResponse::new(200, "tcp") });
        let h3 = AltSvcTransport::new(inner).with_resolver(move |_, port| Ok(vec![SocketAddr::new(ip, port)]));
        with_initiator(AddressSpace::Public, || for _ in 0..2 {
            assert_eq!(h3.round_trip(&get("https://public.example/"), &limits).unwrap().body, b"tcp");
        });
        assert_eq!(h3.last_fallback(), Some(ErrorKind::PermissionDenied), "HTTP/3 {ip}");
        // What WebTransport asks for its addresses.
        assert_eq!(refusal(&reachable_addrs(&ip.to_string(), port, AddressSpace::Public).unwrap_err()), refused, "lookup {ip}");
    }
    assert!(targets.len() >= 6);
    assert_eq!(watched.connections(), 0, "a refused connection was opened");
    assert_eq!(datagrams.recv(&mut [0; 64]).unwrap_err().kind(), ErrorKind::WouldBlock, "a refused datagram was sent");
    // The allowed one arrives. Its connect may return before the listener has it, so wait for it.
    let allowed = with_initiator(AddressSpace::Local, || SocketWsTransport.connect(&url(&format!("ws://127.0.0.1:{port}/")), WAIT).unwrap());
    watched.0.accept().unwrap();
    assert_eq!(watched.connections(), 0);
    drop(allowed);
}

#[test]
fn a_local_page_reaches_loopback_by_fetch_tls_and_websocket() {
    let watched = Watched::new();
    let own = format!("http://127.0.0.1:{}", watched.port());
    let server = watched.answer(2, "hello");
    let fetcher = client(TcpTransport::default());
    assert_eq!(fetcher.fetch(FetchRequest::cors(url(&format!("{own}/a")), origin(&own))).unwrap().body, b"hello");
    // Another local origin may as well.
    assert_eq!(fetcher.fetch(FetchRequest::cors(url(&format!("{own}/b")), origin("http://localhost:1"))).unwrap().body, b"hello");
    assert_eq!(server.join().unwrap().len(), 2);

    let key = p256_key_from_secret(&[7; 32]).unwrap();
    let cert = build_p256_x509_cert(&key, "localhost", None);
    let pin = sha256(&cert);
    let tls = || TcpTransport::with_tls(move |_| TlsClientConfig::pinned(Some("localhost".into()), pin));
    let target = format!("https://localhost:{}/", watched.port());
    let refused = client(tls()).fetch(FetchRequest::cors(url(&target), origin(PUBLIC_PAGE)));
    assert_eq!(net_refusal(refused).target, AddressSpace::Local);
    assert_eq!(watched.connections(), 0, "a ClientHello is a packet too");
    let listener = watched.0.try_clone().unwrap();
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut tls = TlsStream::accept_alpn(socket, TlsServerConfig { cert_der: cert, key_x963: key }, &[7; 96], &[b"http/1.1"]).unwrap();
        let (mut head, mut byte) = (Vec::new(), [0]);
        while !head.ends_with(b"\r\n\r\n") { tls.read_exact(&mut byte).unwrap(); head.push(byte[0]); }
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecure").unwrap();
        tls.flush().unwrap();
    });
    assert_eq!(client(tls()).fetch(FetchRequest::cors(url(&target), origin(&target))).unwrap().body, b"secure");
    server.join().unwrap();
}

#[test]
fn a_name_that_moves_to_loopback_is_caught_when_it_connects() {
    let watched = Watched::new();
    let port = watched.port();
    let target = format!("http://rebind.example:{port}/");
    let asked = std::rc::Rc::new(Cell::new(0));
    let answers = |asked: std::rc::Rc<Cell<u32>>| move |host: &str, port: u16| {
        assert_eq!(host, "rebind.example");
        // Public when the page was checked, loopback by the time it connects.
        let ip: IpAddr = if asked.replace(asked.get() + 1) == 0 { "192.0.2.1" } else { "127.0.0.1" }.parse().unwrap();
        Ok(vec![SocketAddr::new(ip, port)])
    };
    let fetcher = client(TcpTransport::default());
    with_lookup(answers(asked.clone()), || {
        assert_eq!(reachable_addrs("rebind.example", port, AddressSpace::Public).unwrap(), [SocketAddr::new("192.0.2.1".parse().unwrap(), port)]);
        let refused = LocalNetworkBlocked { initiator: AddressSpace::Public, target: AddressSpace::Local };
        // The page's own origin is no exception: that is the attack.
        assert_eq!(net_refusal(fetcher.fetch(FetchRequest::cors(url(&target), origin(&target)))), refused);
        with_initiator(AddressSpace::Public, || {
            assert_eq!(ws_refusal(SocketWsTransport.connect(&url(&target.replace("http", "ws")), WAIT)), refused);
        });
        assert_eq!(refusal(&reachable_addrs("rebind.example", port, AddressSpace::Public).unwrap_err()), refused);
    });
    assert_eq!(asked.get(), 4, "each connection judges its own lookup");
    assert_eq!(watched.connections(), 0);

    // With a public address next to it only that one is tried.
    with_lookup(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port)), SocketAddr::from(([192, 0, 2, 1], port))]), || {
        assert_eq!(reachable_addrs("rebind.example", port, AddressSpace::Public).unwrap(), [SocketAddr::from(([192, 0, 2, 1], port))]);
        assert_eq!(reachable_addrs("rebind.example", port, AddressSpace::Local).unwrap().len(), 2);
    });
}

/// Answers everything itself, as a server at the address it was last told to be.
struct ServedFrom(Mutex<IpAddr>);
impl ServedFrom {
    fn moves_to(&self, ip: IpAddr) { *self.0.lock().unwrap() = ip; }
}
impl NetTransport for &ServedFrom {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> { Ok(RawHttpResponse::new(200, "")) }
    fn round_trip_with_metadata(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        Ok((self.round_trip(req, limits)?, ResponseMetadata { peer_ip: Some(*self.0.lock().unwrap()), ..Default::default() }))
    }
}

#[test]
fn a_document_is_judged_by_where_it_came_from() {
    let peer = ServedFrom(Mutex::new(private(0)));
    let client = SharedFetchClient::new(&peer, NetLimits::default());
    let site = origin("http://wiki.example");
    assert_eq!(client.address_spaces().of(&site), AddressSpace::Public, "nothing is known of it yet");
    let open = || {
        let (request, meta) = navigation("http://wiki.example/", RequestDestination::Document, None);
        client.fetch_with_meta(request, meta).unwrap();
        client.address_spaces().of(&site)
    };
    assert_eq!(open(), AddressSpace::Private);
    peer.moves_to(METADATA);
    assert_eq!(open(), AddressSpace::Private, "closer to the user gains nothing");
    peer.moves_to("192.0.2.1".parse().unwrap());
    assert_eq!(open(), AddressSpace::Public);
    peer.moves_to(Ipv4Addr::LOCALHOST.into());
    assert_eq!(open(), AddressSpace::Public, "once public, always public");

    let spaces = AddressSpaces::default();
    for (document, space) in [("http://127.0.0.1:8080", AddressSpace::Local), ("http://[::1]", AddressSpace::Local), ("http://localhost", AddressSpace::Local),
        ("http://app.localhost", AddressSpace::Local), ("https://localhost.example", AddressSpace::Public), ("file:///tmp/page.html", AddressSpace::Public)] {
        assert_eq!(spaces.of(&origin(document)), space, "{document}");
    }
    assert_eq!(spaces.of(&origin(&format!("http://{}", private(2)))), AddressSpace::Private);
    assert_eq!(spaces.of(&Origin::opaque()), AddressSpace::Public);
    assert_eq!(AddressSpaces::unrestricted().of(&Origin::opaque()), AddressSpace::Local);
}

#[test]
fn navigations_go_anywhere_frames_only_where_their_parent_may() {
    let watched = Watched::new();
    let target = format!("http://127.0.0.1:{}/", watched.port());
    let fetcher = client(TcpTransport::default());
    for from in [Some(PUBLIC_PAGE), None] {
        let (request, meta) = navigation(&target, RequestDestination::Iframe, from);
        assert_eq!(net_refusal(fetcher.fetch_with_meta(request, meta)).initiator, AddressSpace::Public, "a frame of {from:?}");
    }
    assert_eq!(watched.connections(), 0);
    let server = watched.answer(3, "page");
    for (destination, from) in [(RequestDestination::Document, None), (RequestDestination::Document, Some(PUBLIC_PAGE)),
        (RequestDestination::Iframe, Some("http://localhost"))] {
        let (request, meta) = navigation(&target, destination, from);
        assert_eq!(fetcher.fetch_with_meta(request, meta).unwrap().body, b"page");
    }
    server.join().unwrap();

    // A page may not open a popup of its own origin on an address its name moved to.
    let popup = format!("http://rebind.example:{}/", watched.port());
    let spaces = Arc::new(AddressSpaces::default());
    let peer = ServedFrom(Mutex::new("192.0.2.1".parse().unwrap()));
    let (request, meta) = navigation(&popup, RequestDestination::Document, None);
    SharedFetchClient::new(&peer, NetLimits::default()).with_address_spaces(spaces.clone()).fetch_with_meta(request, meta).unwrap();
    let fetcher = client(TcpTransport::default()).with_address_spaces(spaces);
    with_lookup(|_, port| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]), || {
        let (request, meta) = navigation(&popup, RequestDestination::Document, Some(&popup));
        assert_eq!(net_refusal(fetcher.fetch_with_meta(request, meta)).initiator, AddressSpace::Public);
        assert_eq!(watched.connections(), 0);
        // The user may still go there.
        let server = watched.answer(1, "mine");
        let (request, meta) = navigation(&popup, RequestDestination::Document, None);
        assert_eq!(fetcher.fetch_with_meta(request, meta).unwrap().body, b"mine");
        server.join().unwrap();
    });
}

#[test]
fn redirects_and_preflights_are_held_to_the_same_addresses() {
    /// A public site that redirects to `.0`; every other host is dialled.
    struct Redirects(String, TcpTransport);
    impl NetTransport for Redirects {
        fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
            if req.url.origin() != origin(PUBLIC_PAGE) { return self.1.round_trip(req, limits); }
            Ok(RawHttpResponse { headers: vec![("Location".into(), self.0.as_str().into())], ..RawHttpResponse::new(302, "") })
        }
    }
    let watched = Watched::new();
    let target = format!("http://127.0.0.1:{}/", watched.port());
    let fetcher = SharedFetchClient::new(Redirects(target.clone(), TcpTransport::default()), NetLimits::default());
    let from = |page: &str| FetchRequest::no_cors(url(PUBLIC_PAGE), origin(page));
    assert_eq!(net_refusal(fetcher.fetch(from(PUBLIC_PAGE))).target, AddressSpace::Local);
    let mut put = FetchRequest::cors(url(&target), origin(PUBLIC_PAGE));
    put.method = "PUT".into();
    assert_eq!(net_refusal(fetcher.fetch(put)).target, AddressSpace::Local);
    assert_eq!(watched.connections(), 0, "not even the preflight was sent");

    let server = watched.answer(1, "moved");
    assert_eq!(fetcher.fetch(from("http://localhost")).unwrap().body, b"moved");
    server.join().unwrap();
}

#[test]
fn a_public_page_gets_no_connection_a_local_page_opened() {
    let watched = Watched::new();
    let target = format!("http://127.0.0.1:{}/", watched.port());
    let listener = watched.0.try_clone().unwrap();
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket);
        for _ in 0..2 {
            read_head(&mut reader);
            reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
        }
        // The connection stays open for a third request, which never comes.
        reader.get_ref().set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        assert!(matches!(reader.read_line(&mut String::new()), Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)));
    });
    let (transport, limits) = (PageSocketTransport(H2Profile::Chromium), NetLimits::default());
    let local = || with_initiator(AddressSpace::Local, || transport.round_trip(&get(&target), &limits));
    assert_eq!(local().unwrap().body, b"ok");
    let public = with_initiator(AddressSpace::Public, || transport.round_trip(&get(&target), &limits));
    assert_eq!(net_refusal(public).target, AddressSpace::Local);
    assert_eq!(local().unwrap().body, b"ok", "the local page's own connection is still there");
    server.join().unwrap();
    assert_eq!(watched.connections(), 0);
}

#[test]
fn a_scope_ends_with_its_call() {
    let loopback = Ipv6Addr::LOCALHOST.to_string();
    let reach = |space| reachable_addrs(&loopback, 80, space);
    with_initiator(AddressSpace::Public, || {
        assert!(with_initiator(AddressSpace::Local, || reach(AddressSpace::Local)).is_ok());
        assert!(reach(AddressSpace::Private).is_err() && reach(AddressSpace::Public).is_err());
    });
    let watched = Watched::new();
    let target = url(&format!("ws://127.0.0.1:{}/", watched.port()));
    let unwound = std::panic::catch_unwind(|| with_initiator(AddressSpace::Public, || std::panic::resume_unwind(Box::new(()))));
    assert!(unwound.is_err());
    assert!(SocketWsTransport.connect(&target, WAIT).is_ok(), "a transport on its own goes where it is told");
}
