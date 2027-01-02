//! The local network path: a page, the bundle and a WebSocket, over HTTPS or plain HTTP.
//!
//! - `GET /` and its scripts: the page that shows a build's progress and opens the client;
//! - `GET /wasm/status`: [`HostStatus`](crate::host::HostStatus) as JSON; asking starts a build
//!   when one is due. `?threads=1` from a page that can run worker threads;
//! - `GET /wasm/bundle.mtwb`: the bundle, Brotli or Gzip as the browser takes it;
//! - `GET /wasm/threaded.mtwb`: the one with worker threads. A browser runs it only on a page that
//!   is isolated, which a plain HTTP address of another machine never is;
//! - `GET /cert.der`: the certificate, for a person who wants their system to know it;
//! - `GET /ws/<name>`: the live link ([`crate::session`]). A binary message is a channel byte and
//!   its bytes; a text message is one on [`LINES`].
//!
//! Beside an HTTPS server a plain HTTP one sends browsers over to it ([`WebServer::redirect`]). It
//! answers by itself only for the certificate and the status, which starts no build there.
//!
//! Anyone on the network can open the page, as they can reach the app's other local services. A
//! web page of another origin cannot: `Host` must name this machine directly, so a public name
//! pointed here (DNS rebinding) is refused, and a WebSocket must come from the page itself.

use crate::{bundle::{BundleEncoding, BUNDLE_CHUNK_BYTES}, host::{BundleHost, HostStatus}, session::{LinkOut, Message, RemoteApp, Session, LINES, MAX_INCOMING_BYTES, MAX_VIEWERS}, tls::{SelfSigned, SocketReader, Wake, Wire}};
use makepad_bounded_http::{Conn, Head, HeadError, Method, Resp, Transport};
use makepad_network::{tls::to_hex, web_socket_parser::{WebSocketMessageFormat, WebSocketMessageHeader, WebSocketParser}};
use std::{io::{self, Read, Write}, net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream}, sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, mpsc, Arc, Mutex}, thread::JoinHandle, time::{Duration, Instant}};

const PAGE_HTML: &str = include_str!("../web/lan.html");
const PAGE_JS: [(&str, &str); 3] =
    [("open.js", include_str!("../web/open.js")), ("view.js", include_str!("../web/view.js")), ("remote.js", include_str!("../web/remote.js"))];
/// Requests served at a time. A live link leaves its worker for threads of its own.
const WORKERS: usize = 6;
const WAITING: usize = 32;
const HEAD_MS: u64 = 5_000;
const WRITE_MS: u64 = 20_000;
/// A browser's part of a TLS handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// What goes out of a message before the link looks at what came in.
const PIECE: usize = 64 << 10;
/// A live link that takes no byte for this long is gone.
const LINK_WRITE: Duration = Duration::from_secs(5);

/// How a live link finds out that its browser is gone.
#[derive(Clone, Copy)]
pub(crate) struct Alive {
    /// The longest between two pings. The answer to one is all that is heard from a browser that
    /// only watches.
    pub(crate) ping: Duration,
    /// Nothing heard for this long ends the link.
    pub(crate) silent: Duration,
}

/// Three pings with no word back.
const ALIVE: Alive = Alive { ping: Duration::from_secs(10), silent: Duration::from_secs(31) };

pub struct WebServer {
    addr: SocketAddr,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

/// How a server's connections go.
enum Way {
    Plain,
    Tls(Arc<SelfSigned>),
    /// In the clear, to say that the page is at this port over TLS.
    Over(Arc<SelfSigned>, u16),
}

struct Shared {
    way: Way,
    host: Arc<BundleHost>,
    app: Arc<dyn RemoteApp>,
    /// The last segment of `/ws/<name>`.
    socket: &'static str,
    alive: Alive,
    stop: AtomicBool,
    viewers: AtomicUsize,
    links: Mutex<Vec<(LinkOut, TcpStream)>>,
}

impl WebServer {
    /// Listens on `port` of every interface (0: any free one), over plain HTTP.
    pub fn start(host: Arc<BundleHost>, app: Arc<dyn RemoteApp>, socket: &'static str, port: u16) -> io::Result<Self> {
        Self::listen(Way::Plain, host, app, socket, port, ALIVE)
    }

    /// As [`Self::start`], over HTTPS with `identity`'s certificate.
    pub fn start_https(host: Arc<BundleHost>, app: Arc<dyn RemoteApp>, socket: &'static str, port: u16, identity: Arc<SelfSigned>) -> io::Result<Self> {
        Self::listen(Way::Tls(identity), host, app, socket, port, ALIVE)
    }

    /// A plain HTTP server on `port` that sends browsers to this HTTPS one.
    pub fn redirect(&self, port: u16) -> io::Result<Self> {
        let Shared { way: Way::Tls(identity), host, app, socket, alive, .. } = &*self.shared else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "only an HTTPS server is redirected to"))
        };
        Self::listen(Way::Over(identity.clone(), self.port()), host.clone(), app.clone(), socket, port, *alive)
    }

    #[cfg(test)]
    pub(crate) fn start_alive(host: Arc<BundleHost>, app: Arc<dyn RemoteApp>, socket: &'static str, identity: Option<Arc<SelfSigned>>, alive: Alive) -> io::Result<Self> {
        Self::listen(identity.map_or(Way::Plain, Way::Tls), host, app, socket, 0, alive)
    }

    fn listen(way: Way, host: Arc<BundleHost>, app: Arc<dyn RemoteApp>, socket: &'static str, port: u16, alive: Alive) -> io::Result<Self> {
        let listener = TcpListener::bind((IpAddr::from([0, 0, 0, 0]), port))?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared { way, host, app, socket, alive, stop: AtomicBool::new(false), viewers: AtomicUsize::new(0), links: Mutex::default() });
        let (jobs, queue) = mpsc::sync_channel::<TcpStream>(WAITING);
        let queue = Arc::new(Mutex::new(queue));
        let mut threads = Vec::new();
        for _ in 0..WORKERS {
            let (shared, queue) = (shared.clone(), queue.clone());
            threads.push(std::thread::Builder::new().name("web remote request".into()).spawn(move || loop {
                let Ok(stream) = ({ let queue = queue.lock().unwrap(); queue.recv() }) else { return };
                serve(&shared, stream);
            })?);
        }
        let accepting = shared.clone();
        threads.push(std::thread::Builder::new().name("web remote".into()).spawn(move || for stream in listener.incoming() {
            if accepting.stop.load(Ordering::Acquire) { return }
            match stream {
                // A full queue drops the connection: the browser asks again.
                Ok(stream) => { let _ = jobs.try_send(stream); }
                // Out of descriptors, or a connection already gone: not a loop to spin in.
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        })?);
        Ok(Self { addr, shared, threads })
    }

    pub fn port(&self) -> u16 { self.addr.port() }
    pub fn scheme(&self) -> Scheme { if matches!(self.shared.way, Way::Tls(_)) { Scheme::Https } else { Scheme::Http } }
    pub fn viewers(&self) -> usize { self.shared.viewers.load(Ordering::Acquire) }
}

impl Drop for WebServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for (link, stream) in self.shared.links.lock().unwrap().drain(..) {
            link.close();
            let _ = stream.shutdown(Shutdown::Both);
        }
        // The accept wakes on a connection. A stack without loopback leaves it for process exit.
        let woken = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.addr.port())), Duration::from_millis(500)).is_ok();
        if woken { for thread in self.threads.drain(..) { let _ = thread.join(); } }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme { Http, Https }

impl Scheme {
    /// `https://<host>[:port]`, the origin of a page as a person types it.
    pub fn origin(self, host: &str, port: u16) -> String {
        let (name, usual) = match self { Self::Http => ("http", 80), Self::Https => ("https", 443) };
        if port == usual { format!("{name}://{host}") } else { format!("{name}://{host}:{port}") }
    }
}

/// The stream under a [`Conn`], keeping the bytes of the request head: the strict parser hands
/// on only the headers it tracks.
struct Tap { wire: Wire, head: Arc<Mutex<Vec<u8>>> }

impl Read for Tap {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.wire.read(buf)?;
        self.head.lock().unwrap().extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

impl Write for Tap {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.wire.write(buf) }
    fn flush(&mut self) -> io::Result<()> { self.wire.flush() }
}

impl Transport for Tap {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> { self.wire.tcp().set_read_timeout(timeout) }
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> { self.wire.tcp().set_nonblocking(nonblocking) }
    fn peer_addr(&self) -> io::Result<SocketAddr> { self.wire.tcp().peer_addr() }
}

/// The value of the one header `name` in a head the parser has already accepted.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).take_while(|line| !line.is_empty()).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn lists(value: Option<&str>, item: &str) -> bool {
    value.is_some_and(|value| value.split(',').any(|part| {
        let (name, params) = part.split_once(';').unwrap_or((part, ""));
        name.trim().eq_ignore_ascii_case(item) && !matches!(params.trim(), "q=0" | "q=0.0" | "q=0.00" | "q=0.000")
    }))
}

/// Whether `Host` names a machine directly: an address, or a name no public DNS answers for.
fn names_this_machine(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => return rest.split_once(']').is_some_and(|(ip, _)| ip.parse::<IpAddr>().is_ok()),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name.parse::<IpAddr>().is_ok() || !name.is_empty() && !name.contains('.') || [".local", ".lan", ".home.arpa"].iter().any(|end| name.ends_with(end))
}

fn serve(shared: &Arc<Shared>, stream: TcpStream) {
    if stream.set_write_timeout(Some(Duration::from_millis(WRITE_MS))).is_err() { return }
    let _ = stream.set_nodelay(true);
    let wire = match &shared.way {
        // One that fails is a browser that does not know the certificate yet, or no browser.
        Way::Tls(identity) => { let Ok(wire) = Wire::accept(stream, identity, HANDSHAKE) else { return }; wire }
        Way::Plain | Way::Over(..) => Wire::plain(stream),
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut conn = Conn::over(Tap { wire, head: seen.clone() }, HEAD_MS);
    let link = answer(shared, &mut conn, &seen);
    let mut wire = conn.into_stream().wire;
    match link {
        Some(key) => open_link(shared, wire, &key),
        None => wire.finish(),
    }
}

/// Answers one request. A WebSocket's is answered by its link: this gives the key for it.
fn answer(shared: &Arc<Shared>, conn: &mut Conn<Tap>, seen: &Mutex<Vec<u8>>) -> Option<String> {
    let mut head = match conn.next_request(HEAD_MS, HEAD_MS, &shared.stop) {
        Ok(head) => head,
        Err(HeadError::Bad(status, why)) => { let _ = conn.write_resp(false, &Resp::bytes(status, "text/plain", why.into()).closing()); return None }
        Err(HeadError::Timeout) => { let _ = conn.write_resp(false, &Resp::empty(408).closing()); return None }
        Err(HeadError::Closed | HeadError::Io) => return None,
    };
    let text = String::from_utf8_lossy(&std::mem::take(&mut *seen.lock().unwrap())).into_owned();
    // One request a connection: no idle browser connection holds a worker.
    head.close = true;
    let path: Vec<&str> = head.segs.iter().map(String::as_str).collect();
    let is_head = head.method == Method::Head;
    let status = |status: HostStatus| Resp::bytes(200, "application/json", status.to_value(&shared.host).to_json().into_bytes());
    let resp = match (&shared.way, head.method, &path[..]) {
        _ if !names_this_machine(&head.host) => refusal(403, "open this page by the machine's address"),
        (Way::Tls(identity) | Way::Over(identity, _), Method::Get | Method::Head, ["cert.der"]) => Resp::bytes(200, "application/pkix-cert", identity.certificate()),
        (Way::Over(..), Method::Get | Method::Head, ["wasm", "status"]) => status(shared.host.peek()),
        (Way::Over(_, port), Method::Get | Method::Head, _) => over(*port, &head),
        (way, Method::Get, ["ws", name]) if *name == shared.socket => match upgrade(way, &head, &text) {
            Ok(key) => return Some(key),
            Err(resp) => resp,
        },
        (_, Method::Get | Method::Head, []) => page(shared, &head.host, "text/html; charset=utf-8", PAGE_HTML.replace("__SOCKET__", shared.socket)),
        (_, Method::Get | Method::Head, ["wasm", "status"]) => status(shared.host.status(head.query_get("threads") == Some("1"))),
        (_, Method::Get | Method::Head, ["wasm", file @ ("bundle.mtwb" | "threaded.mtwb")]) => {
            let host = if *file == "bundle.mtwb" { Some(&shared.host) } else { shared.host.threaded() };
            let _ = send_bundle(host, conn, &head, header(&text, "accept-encoding"));
            return None
        }
        (_, Method::Get | Method::Head, [file]) if PAGE_JS.iter().any(|(name, _)| name == file) =>
            page(shared, &head.host, "text/javascript; charset=utf-8", PAGE_JS.iter().find(|(name, _)| name == file).unwrap().1.into()),
        // Every browser asks; the page has no icon.
        (_, Method::Get | Method::Head, ["favicon.ico"]) => Resp::empty(204),
        (_, Method::Get | Method::Head, _) => refusal(404, "not found"),
        _ => refusal(405, "GET only"),
    };
    let resp = resp.with_header("Cache-Control", "no-cache".into()).closing();
    let _ = conn.write_resp(is_head, &resp);
    conn.finish_request(&mut head);
    None
}

/// Whether `host` is only a name or an address and a port, so that it can stand in a header.
fn is_plain_host(host: &str) -> bool { !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._:[]".contains(&b)) }

/// The same page over TLS. Not for good: the port may be another one tomorrow.
fn over(port: u16, head: &Head) -> Resp {
    if !is_plain_host(&head.host) { return refusal(400, "a host name is expected here") }
    let name = match head.host.rsplit_once(':') { Some((name, _)) if !head.host.ends_with(']') => name, _ => head.host.as_str() };
    Resp::empty(307).with_header("Location", format!("{}{}", Scheme::Https.origin(name, port), head.target))
}

fn refusal(status: u16, why: &str) -> Resp { Resp::bytes(status, "text/plain; charset=utf-8", why.into()) }

fn page(shared: &Shared, host: &str, kind: &str, body: String) -> Resp {
    // Safari's `'self'` leaves out the page's own WebSocket, so that is named too.
    let socket = match &shared.way {
        _ if !is_plain_host(host) => String::new(),
        Way::Tls(_) => format!(" wss://{host}"),
        _ => format!(" ws://{host} wss://{host}"),
    };
    let mut resp = Resp::bytes(200, kind, body.into())
        .with_header("Content-Security-Policy", format!("default-src 'none'; script-src 'self' blob: 'wasm-unsafe-eval'; style-src 'unsafe-inline'; \
            img-src 'self' blob: data:; media-src blob:; worker-src blob:; connect-src 'self'{socket}; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"))
        .with_header("Referrer-Policy", "no-referrer".into());
    // What isolates a page on HTTPS or this computer itself; elsewhere a browser ignores it.
    if shared.host.threaded().is_some() {
        resp = resp.with_header("Cross-Origin-Opener-Policy", "same-origin".into()).with_header("Cross-Origin-Embedder-Policy", "require-corp".into());
    }
    resp
}

fn send_bundle(host: Option<&Arc<BundleHost>>, conn: &mut Conn<Tap>, head: &Head, accepts: Option<&str>) -> io::Result<()> {
    // The store's bundle as it is. Only `/wasm/status` starts a build.
    let Some((host, bundle)) = host.and_then(|host| Some((host, host.current()?))) else {
        return conn.write_resp(false, &refusal(503, "the web app is not built yet").with_header("Retry-After", "2".into()).closing())
    };
    let encoding = [(BundleEncoding::Br, "br"), (BundleEncoding::Gz, "gzip")].into_iter()
        .find(|(encoding, name)| lists(accepts, name) && bundle.wire(*encoding).is_some());
    let tag = format!("\"{}{}\"", to_hex(&bundle.manifest.sha256), encoding.map_or("", |(_, name)| name));
    let mut headers = vec![("Content-Type", "application/octet-stream".into()), ("ETag", tag.clone()),
        ("Cache-Control", "no-cache".into()), ("Vary", "Accept-Encoding".into())];
    if head.if_none_match.as_deref() == Some(&tag) {
        return conn.write_resp(false, &Resp { status: 304, headers, body: Vec::new(), close: true })
    }
    let plain;
    let bytes = match encoding {
        Some((encoding, name)) => {
            headers.push(("Content-Encoding", name.into()));
            bundle.wire(encoding).unwrap()
        }
        None => {
            // The archive itself, held against its manifest: a build may be replacing the files.
            plain = crate::bundle::read_archive(host.spec(), &bundle.dir)?;
            if makepad_network::digest::sha256_hash(&plain) != bundle.manifest.sha256 {
                return conn.write_resp(false, &refusal(503, "the web app is being replaced").closing())
            }
            &plain
        }
    };
    conn.write_stream_head(200, &headers, bytes.len() as u64, true)?;
    if head.method == Method::Head { return Ok(()) }
    for chunk in bytes.chunks(BUNDLE_CHUNK_BYTES as usize) { conn.write_chunk(chunk)?; }
    Ok(())
}

/// The key of a WebSocket request from this server's own page (or from no page at all).
fn upgrade(way: &Way, head: &Head, text: &str) -> Result<String, Resp> {
    let key = header(text, "sec-websocket-key").filter(|key| key.len() == 24 && key.ends_with("=="));
    let (Some(key), true, true, Some("13")) = (key, lists(header(text, "upgrade"), "websocket"), lists(header(text, "connection"), "upgrade"),
        header(text, "sec-websocket-version")) else { return Err(refusal(400, "a WebSocket request is expected here")) };
    // Over TLS a page that came in the clear is another one, whatever its name.
    let scheme = if matches!(way, Way::Tls(_)) { "https://" } else { "http://" };
    let own = |origin: &str| origin.strip_prefix(scheme).is_some_and(|host| host.eq_ignore_ascii_case(&head.host));
    if head.origin.as_deref().is_some_and(|origin| !own(origin)) { return Err(refusal(403, "another page's WebSocket")) }
    Ok(key.to_owned())
}

/// One message of a browser, or a control frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame { Binary(Vec<u8>), Text(Vec<u8>), Ping(Vec<u8>), Pong(Vec<u8>), Close }

/// Takes browser frames (RFC 6455) out of the bytes as they come: masked, joined up to `max`
/// bytes. A frame past that, or one that breaks the protocol, ends the link: nothing is reserved
/// on the browser's word.
pub(crate) struct FrameDecoder { bytes: Vec<u8>, at: usize, max: usize, partial: Option<(bool, Vec<u8>)> }

impl FrameDecoder {
    pub(crate) fn new(max: usize) -> Self { Self { bytes: Vec::new(), at: 0, max, partial: None } }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.bytes.drain(..std::mem::take(&mut self.at));
        self.bytes.extend_from_slice(bytes);
    }

    /// The next whole message, or None until more bytes come.
    pub(crate) fn next(&mut self) -> io::Result<Option<Frame>> {
        let bad = |why: &'static str| io::Error::new(io::ErrorKind::InvalidData, why);
        loop {
            let rest = &self.bytes[self.at..];
            let Some(&[first, second]) = rest.first_chunk() else { return Ok(None) };
            let (last, opcode) = (first & 0x80 != 0, first & 0x0f);
            if first & 0x70 != 0 || second & 0x80 == 0 { return Err(bad("reserved bit or unmasked frame")) }
            let rest = &rest[2..];
            let (len, rest) = match second & 0x7f {
                126 => { let Some((len, rest)) = rest.split_first_chunk() else { return Ok(None) }; (u16::from_be_bytes(*len).into(), rest) }
                127 => { let Some((len, rest)) = rest.split_first_chunk() else { return Ok(None) }; (u64::from_be_bytes(*len), rest) }
                len => (len.into(), rest),
            };
            let control = opcode >= 8;
            let joined = if control { 0 } else { self.partial.as_ref().map_or(0, |(_, bytes)| bytes.len()) };
            let max = if control { 125 } else { self.max - joined };
            if len > max as u64 || control && !last { return Err(bad("oversized frame")) }
            let Some((mask, rest)) = rest.split_first_chunk::<4>() else { return Ok(None) };
            let Some((masked, rest)) = rest.split_at_checked(len as usize) else { return Ok(None) };
            let bytes: Vec<u8> = masked.iter().zip(mask.iter().cycle()).map(|(byte, mask)| byte ^ mask).collect();
            self.at = self.bytes.len() - rest.len();
            let (text, joined) = match (opcode, self.partial.take()) {
                (0, Some((text, mut joined))) => { joined.extend_from_slice(&bytes); (text, joined) }
                (1 | 2, None) => (opcode == 1, bytes),
                (8, _) => return Ok(Some(Frame::Close)),
                (9, partial) => { self.partial = partial; return Ok(Some(Frame::Ping(bytes))) }
                (10, partial) => { self.partial = partial; return Ok(Some(Frame::Pong(bytes))) }
                _ => return Err(bad("unexpected opcode")),
            };
            if !last { self.partial = Some((text, joined)); continue }
            return Ok(Some(if text { Frame::Text(joined) } else { Frame::Binary(joined) }))
        }
    }
}

/// The channel of a pong among the messages that wait to go out.
const PONG: u8 = u8::MAX;

fn open_link(shared: &Arc<Shared>, mut wire: Wire, key: &str) {
    let _ = wire.tcp().set_write_timeout(Some(LINK_WRITE));
    let full = shared.viewers.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_VIEWERS).then_some(n + 1)).is_err();
    if full {
        let _ = wire.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return wire.finish()
    }
    let wake = Arc::new(Wake::default());
    let link = LinkOut::new({ let wake = wake.clone(); Box::new(move || wake.outbound()) });
    let opened = (|| {
        wire.write_all(WebSocketParser::create_upgrade_response(key).as_bytes()).ok()?;
        wire.flush().ok()?;
        wire.tcp().set_read_timeout(Some(shared.alive.silent)).ok()?;
        let keep = wire.tcp().try_clone().ok()?;
        let reader = SocketReader::split(&mut wire, &wake).ok()?;
        let session = shared.app.open(link.clone())?;
        let mut links = shared.links.lock().unwrap();
        links.retain(|(link, _)| !link.is_closed());
        links.push((link.clone(), keep));
        drop(links);
        // The server ended meanwhile, and may have closed its links before this one was there.
        if shared.stop.load(Ordering::Acquire) { return None }
        let mut live = LiveLink { wire, wake, link: link.clone(), frames: FrameDecoder::new(MAX_INCOMING_BYTES), session, heard: Instant::now(), buf: vec![0; 16 << 10] };
        let shared = shared.clone();
        std::thread::Builder::new().name("web remote link".into()).spawn(move || {
            let _ = live.run(shared.alive);
            live.link.close();
            live.wire.finish();
            drop(reader);
            drop(live);
            shared.viewers.fetch_sub(1, Ordering::AcqRel);
        }).ok()
    })();
    if opened.is_none() {
        link.close();
        shared.viewers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One browser's link, on the thread that alone reads and writes its connection.
struct LiveLink {
    wire: Wire,
    wake: Arc<Wake>,
    link: LinkOut,
    frames: FrameDecoder,
    session: Box<dyn Session>,
    /// When the browser last said anything.
    heard: Instant,
    buf: Vec<u8>,
}

impl LiveLink {
    /// Carries messages both ways until the browser or the app ends the link.
    fn run(&mut self, alive: Alive) -> io::Result<()> {
        let mut pinged = Instant::now();
        loop {
            if self.receive().is_err() || self.heard.elapsed() >= alive.silent { self.link.close(); }
            // By the clock: a link that is never quiet is pinged too.
            if pinged.elapsed() >= alive.ping && !self.link.is_closed() {
                pinged = Instant::now();
                self.send(&ping(self.link.live_sent()))?;
            }
            match self.link.next(Duration::ZERO) {
                // 1000: a normal end. The peer may be gone already.
                Err(()) => return self.send(&[0x88, 2, 0x03, 0xe8]),
                Ok(None) => self.wake.wait((pinged + alive.ping).min(self.heard + alive.silent)),
                // A control frame holds at most 125 bytes, which the decoder has seen to.
                Ok(Some(Message { channel: PONG, bytes, .. })) => self.send(&[&[0x8a, bytes.len() as u8][..], &bytes].concat())?,
                Ok(Some(Message { channel, bytes, live })) => {
                    let header = WebSocketMessageHeader::from_len(bytes.len() + 1, WebSocketMessageFormat::Binary, false);
                    let asks = live.map(ping);
                    if live.is_some() { pinged = Instant::now(); }
                    self.send(&[header.as_slice(), &[channel], &bytes, asks.as_ref().map_or(&[], |ping| &ping[..])].concat())?;
                }
            }
        }
    }

    /// Hands the session everything that has come. An error is the end of the connection.
    fn receive(&mut self) -> io::Result<()> {
        loop {
            let n = match self.wire.read(&mut self.buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            };
            self.heard = Instant::now();
            self.frames.feed(&self.buf[..n]);
            while let Some(frame) = self.frames.next()? {
                match frame {
                    Frame::Text(text) => self.session.message(LINES, &text),
                    Frame::Binary(bytes) => if let Some((&channel, bytes)) = bytes.split_first() { self.session.message(channel, bytes) },
                    Frame::Ping(bytes) => { self.link.send(PONG, bytes); }
                    Frame::Pong(live) => if let Ok(live) = live.try_into() { self.link.heard(u32::from_be_bytes(live)) },
                    Frame::Close => { self.link.close(); return Ok(()) }
                }
            }
        }
    }

    /// Writes whole frames. A long one does not hold up what the browser says meanwhile.
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        for (i, piece) in bytes.chunks(PIECE).enumerate() {
            if i > 0 { self.receive()?; }
            self.wire.write_all(piece)?;
        }
        self.wire.flush()
    }
}

/// A ping that asks whether the live messages up to number `live` have arrived.
fn ping(live: u32) -> [u8; 6] {
    let [a, b, c, d] = live.to_be_bytes();
    [0x89, 4, a, b, c, d]
}
