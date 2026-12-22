//! The local network path: a page, the bundle and a WebSocket, over plain HTTP.
//!
//! - `GET /` and its scripts: the page that shows a build's progress and opens the client;
//! - `GET /wasm/status`: [`HostStatus`](crate::host::HostStatus) as JSON; asking starts a build
//!   when one is due;
//! - `GET /wasm/bundle.mtwb`: the bundle, Brotli or Gzip as the browser takes it;
//! - `GET /ws/<name>`: the live link ([`crate::session`]). A binary message is a channel byte and
//!   its bytes; a text message is one on [`LINES`].
//!
//! Anyone on the network can open the page, as they can reach the app's other local services. A
//! web page of another origin cannot: `Host` must name this machine directly, so a public name
//! pointed here (DNS rebinding) is refused, and a WebSocket must come from the page itself.

use crate::{bundle::{BundleEncoding, BUNDLE_CHUNK_BYTES}, host::BundleHost, session::{LinkOut, RemoteApp, Session, LINES, MAX_INCOMING_BYTES, MAX_VIEWERS}};
use makepad_bounded_http::{Conn, Head, HeadError, Method, Resp, Transport};
use makepad_network::{tls::to_hex, web_socket_parser::{WebSocketMessageFormat, WebSocketMessageHeader, WebSocketParser}};
use std::{io::{self, Read, Write}, net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream}, sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, mpsc, Arc, Mutex}, thread::JoinHandle, time::Duration};

const PAGE_HTML: &str = include_str!("../web/lan.html");
const PAGE_JS: [(&str, &str); 3] =
    [("open.js", include_str!("../web/open.js")), ("view.js", include_str!("../web/view.js")), ("remote.js", include_str!("../web/remote.js"))];
/// Requests served at a time. A live link leaves its worker for threads of its own.
const WORKERS: usize = 6;
const WAITING: usize = 32;
const HEAD_MS: u64 = 5_000;
const WRITE_MS: u64 = 20_000;
/// A live link that takes no byte for this long is gone.
const LINK_WRITE: Duration = Duration::from_secs(5);
const PING_EVERY: Duration = Duration::from_secs(10);
/// Three pings with no word back.
const SILENT: Duration = Duration::from_secs(31);

pub struct WebServer {
    addr: SocketAddr,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

struct Shared {
    host: Arc<BundleHost>,
    app: Arc<dyn RemoteApp>,
    /// The last segment of `/ws/<name>`.
    socket: &'static str,
    stop: AtomicBool,
    viewers: AtomicUsize,
    links: Mutex<Vec<(LinkOut, TcpStream)>>,
}

impl WebServer {
    /// Listens on `port` of every interface (0: any free one).
    pub fn start(host: Arc<BundleHost>, app: Arc<dyn RemoteApp>, socket: &'static str, port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind((IpAddr::from([0, 0, 0, 0]), port))?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared { host, app, socket, stop: AtomicBool::new(false), viewers: AtomicUsize::new(0), links: Mutex::default() });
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

/// `http://<ip>[:port]/`, as a person types it.
pub fn page_url(ip: IpAddr, port: u16) -> String {
    if port == 80 { format!("http://{ip}/") } else { format!("http://{}/", SocketAddr::new(ip, port)) }
}

/// The stream under a [`Conn`], keeping the bytes of the request head: the strict parser hands
/// on only the headers it tracks.
struct Tap { stream: TcpStream, head: Arc<Mutex<Vec<u8>>> }

impl Read for Tap {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(buf)?;
        self.head.lock().unwrap().extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

impl Write for Tap {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.stream.write(buf) }
    fn flush(&mut self) -> io::Result<()> { self.stream.flush() }
}

impl Transport for Tap {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> { self.stream.set_read_timeout(timeout) }
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> { self.stream.set_nonblocking(nonblocking) }
    fn peer_addr(&self) -> io::Result<SocketAddr> { self.stream.peer_addr() }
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
    let (Ok(raw), Ok(())) = (stream.try_clone(), stream.set_write_timeout(Some(Duration::from_millis(WRITE_MS)))) else { return };
    let _ = stream.set_nodelay(true);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut conn = Conn::over(Tap { stream, head: seen.clone() }, HEAD_MS);
    let mut head = match conn.next_request(HEAD_MS, HEAD_MS, &shared.stop) {
        Ok(head) => head,
        Err(HeadError::Bad(status, why)) => return drop(conn.write_resp(false, &Resp::bytes(status, "text/plain", why.into()).closing())),
        Err(HeadError::Timeout) => return drop(conn.write_resp(false, &Resp::empty(408).closing())),
        Err(HeadError::Closed | HeadError::Io) => return,
    };
    let text = String::from_utf8_lossy(&std::mem::take(&mut *seen.lock().unwrap())).into_owned();
    // One request a connection: no idle browser connection holds a worker.
    head.close = true;
    let path: Vec<&str> = head.segs.iter().map(String::as_str).collect();
    let is_head = head.method == Method::Head;
    let resp = match (head.method, &path[..]) {
        _ if !names_this_machine(&head.host) => refusal(403, "open this page by the machine's address"),
        (Method::Get, ["ws", name]) if *name == shared.socket => match upgrade(&head, &text) {
            Ok(key) => return open_link(shared, raw, &key),
            Err(resp) => resp,
        },
        (Method::Get | Method::Head, []) => page(shared, "text/html; charset=utf-8", PAGE_HTML.replace("__SOCKET__", shared.socket)),
        (Method::Get | Method::Head, ["wasm", "status"]) =>
            Resp::bytes(200, "application/json", shared.host.status().to_value(&shared.host).to_json().into_bytes()),
        (Method::Get | Method::Head, ["wasm", "bundle.mtwb"]) => {
            let _ = send_bundle(shared, &mut conn, &head, header(&text, "accept-encoding"));
            return
        }
        (Method::Get | Method::Head, [file]) if PAGE_JS.iter().any(|(name, _)| name == file) =>
            page(shared, "text/javascript; charset=utf-8", PAGE_JS.iter().find(|(name, _)| name == file).unwrap().1.into()),
        (Method::Get | Method::Head, _) => refusal(404, "not found"),
        _ => refusal(405, "GET only"),
    };
    let resp = resp.with_header("Cache-Control", "no-cache".into()).closing();
    let _ = conn.write_resp(is_head, &resp);
    conn.finish_request(&mut head);
}

fn refusal(status: u16, why: &str) -> Resp { Resp::bytes(status, "text/plain; charset=utf-8", why.into()) }

fn page(shared: &Shared, kind: &str, body: String) -> Resp {
    let mut resp = Resp::bytes(200, kind, body.into())
        .with_header("Content-Security-Policy", "default-src 'none'; script-src 'self' blob: 'wasm-unsafe-eval'; style-src 'unsafe-inline'; \
            img-src 'self' blob: data:; media-src blob:; worker-src blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".into())
        .with_header("Referrer-Policy", "no-referrer".into());
    if shared.host.threaded() {
        resp = resp.with_header("Cross-Origin-Opener-Policy", "same-origin".into()).with_header("Cross-Origin-Embedder-Policy", "require-corp".into());
    }
    resp
}

fn send_bundle(shared: &Shared, conn: &mut Conn<Tap>, head: &Head, accepts: Option<&str>) -> io::Result<()> {
    // The store's bundle as it is. Only `/wasm/status` starts a build.
    let Some(bundle) = shared.host.current() else {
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
            plain = crate::bundle::read_archive(shared.host.spec(), &bundle.dir)?;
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
fn upgrade(head: &Head, text: &str) -> Result<String, Resp> {
    let key = header(text, "sec-websocket-key").filter(|key| key.len() == 24 && key.ends_with("=="));
    let (Some(key), true, true, Some("13")) = (key, lists(header(text, "upgrade"), "websocket"), lists(header(text, "connection"), "upgrade"),
        header(text, "sec-websocket-version")) else { return Err(refusal(400, "a WebSocket request is expected here")) };
    let own = |origin: &str| origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")).is_some_and(|host| host.eq_ignore_ascii_case(&head.host));
    if head.origin.as_deref().is_some_and(|origin| !own(origin)) { return Err(refusal(403, "another page's WebSocket")) }
    Ok(key.to_owned())
}

/// One message of a browser, or a control frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame { Binary(Vec<u8>), Text(Vec<u8>), Ping(Vec<u8>), Pong, Close }

/// Reads browser frames (RFC 6455): masked, joined up to `max` bytes. A frame past that, or one
/// that breaks the protocol, ends the link: nothing is reserved on the browser's word.
pub(crate) struct FrameReader<R> { from: R, max: usize, partial: Option<(bool, Vec<u8>)> }

impl<R: Read> FrameReader<R> {
    pub(crate) fn new(from: R, max: usize) -> Self { Self { from, max, partial: None } }

    pub(crate) fn next(&mut self) -> io::Result<Frame> {
        let bad = |why: &'static str| io::Error::new(io::ErrorKind::InvalidData, why);
        loop {
            let mut head = [0; 2];
            self.from.read_exact(&mut head)?;
            let (last, opcode, len) = (head[0] & 0x80 != 0, head[0] & 0x0f, head[1] & 0x7f);
            if head[0] & 0x70 != 0 || head[1] & 0x80 == 0 { return Err(bad("reserved bit or unmasked frame")) }
            let len = match len {
                126 => { let mut len = [0; 2]; self.from.read_exact(&mut len)?; u16::from_be_bytes(len).into() }
                127 => { let mut len = [0; 8]; self.from.read_exact(&mut len)?; u64::from_be_bytes(len) }
                len => len.into(),
            };
            let control = opcode >= 8;
            let joined = if control { 0 } else { self.partial.as_ref().map_or(0, |(_, bytes)| bytes.len()) };
            let max = if control { 125 } else { self.max - joined };
            if len > max as u64 || control && !last { return Err(bad("oversized frame")) }
            let mut mask = [0; 4];
            self.from.read_exact(&mut mask)?;
            let mut bytes = vec![0; len as usize];
            self.from.read_exact(&mut bytes)?;
            for (i, byte) in bytes.iter_mut().enumerate() { *byte ^= mask[i % 4]; }
            let (text, joined) = match (opcode, self.partial.take()) {
                (0, Some((text, mut joined))) => { joined.extend_from_slice(&bytes); (text, joined) }
                (1 | 2, None) => (opcode == 1, bytes),
                (8, _) => return Ok(Frame::Close),
                (9, partial) => { self.partial = partial; return Ok(Frame::Ping(bytes)) }
                (10, partial) => { self.partial = partial; return Ok(Frame::Pong) }
                _ => return Err(bad("unexpected opcode")),
            };
            if !last { self.partial = Some((text, joined)); continue }
            return Ok(if text { Frame::Text(joined) } else { Frame::Binary(joined) })
        }
    }
}

/// A control frame's first byte for a pong, on the reader's way to the writer.
const PONG: u8 = u8::MAX;

fn open_link(shared: &Arc<Shared>, stream: TcpStream, key: &str) {
    let _ = stream.set_write_timeout(Some(LINK_WRITE));
    let mut out = stream;
    let full = shared.viewers.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_VIEWERS).then_some(n + 1)).is_err();
    if full {
        let _ = out.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return
    }
    let link = LinkOut::new(Box::new(|| {}));
    let opened = (|| {
        out.write_all(WebSocketParser::create_upgrade_response(key).as_bytes()).ok()?;
        out.set_read_timeout(Some(SILENT)).ok()?;
        let (read, keep) = (out.try_clone().ok()?, out.try_clone().ok()?);
        let session = shared.app.open(link.clone())?;
        let mut links = shared.links.lock().unwrap();
        links.retain(|(link, _)| !link.is_closed());
        links.push((link.clone(), keep));
        drop(links);
        let (from, to) = (link.clone(), link.clone());
        std::thread::Builder::new().name("web remote in".into()).spawn(move || read_link(read, from, session)).ok()?;
        let viewers = shared.clone();
        std::thread::Builder::new().name("web remote out".into()).spawn(move || {
            write_link(&mut out, &to);
            to.close();
            let _ = out.shutdown(Shutdown::Both);
            viewers.viewers.fetch_sub(1, Ordering::AcqRel);
        }).ok()
    })();
    if opened.is_none() {
        link.close();
        shared.viewers.fetch_sub(1, Ordering::AcqRel);
    }
}

fn read_link(stream: TcpStream, link: LinkOut, mut session: Box<dyn Session>) {
    let mut frames = FrameReader::new(io::BufReader::new(stream), MAX_INCOMING_BYTES);
    while !link.is_closed() {
        match frames.next() {
            Ok(Frame::Text(text)) => session.message(LINES, &text),
            Ok(Frame::Binary(bytes)) => if let Some((&channel, bytes)) = bytes.split_first() { session.message(channel, bytes) },
            Ok(Frame::Ping(bytes)) => if !link.send(PONG, bytes) { break },
            Ok(Frame::Pong) => {}
            Ok(Frame::Close) | Err(_) => break,
        }
    }
    link.close();
}

fn write_link(out: &mut TcpStream, link: &LinkOut) {
    loop {
        let sent = match link.next(PING_EVERY) {
            Err(()) => {
                // 1000: a normal end. The peer may be gone already.
                let _ = out.write_all(&[0x88, 2, 0x03, 0xe8]);
                return
            }
            Ok(None) => out.write_all(&[0x89, 0]),
            // A control frame holds at most 125 bytes, which the reader has seen to.
            Ok(Some((PONG, bytes))) => out.write_all(&[&[0x8a, bytes.len() as u8][..], &bytes].concat()),
            Ok(Some((channel, bytes))) => {
                let header = WebSocketMessageHeader::from_len(bytes.len() + 1, WebSocketMessageFormat::Binary, false);
                out.write_all(&[header.as_slice(), &[channel], &bytes].concat())
            }
        };
        if sent.is_err() { return }
    }
}
