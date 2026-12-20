#![forbid(unsafe_code)]

//! A WPT origin is virtual. Its host is never resolved, and all four listeners and
//! client connections use IPv4 localhost. Each fetch worker reuses its HTTP connection.
use crate::http_pipes::{self, Stash, Trickle};
use crate::http_sub::{set, Context, Hosts, Sidecars};
use crate::runner::percent_decode;
use crate::WptFsTransport;
use makepad_web_net::{
    is_valid_header_name, is_valid_header_value, parse_content_length, Headers, NetError, NetLimits,
    NetTransport, RawHttpRequest, RawHttpResponse, SocketWsTransport, Url, WsError, WsStream, WsTransport,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

type Files = HashMap<String, (Vec<u8>, &'static str)>;

#[derive(Clone, Copy)]
pub struct LoopbackPorts {
    pub http_0: u16,
    pub http_1: u16,
    /// The two HTTPS origins use separate port names over the same cleartext loopback transport.
    pub alt_0: u16,
    pub alt_1: u16,
    /// The HTTPS origin answering as HTTP/2 does, in a server that has one.
    pub h2: Option<u16>,
    /// `http-local`, `http-public`, `https-local` and `https-public`, the origins upstream gives
    /// to other IP address spaces, in a server that has them. Here all are loopback.
    pub spaces: Option<[u16; 4]>,
}

impl LoopbackPorts {
    /// Port `index` of `{{ports[scheme][index]}}`.
    pub(crate) fn named(self, scheme: &str, index: usize) -> Option<u16> {
        match scheme {
            "h2" => self.h2.filter(|_| index == 0),
            "ws" => self.named("http", index),
            "wss" => self.named("https", index),
            "http-local" | "http-public" | "https-local" | "https-public" if index == 0 => {
                let space = usize::from(scheme.ends_with("public")) + if scheme.starts_with("https") { 2 } else { 0 };
                self.spaces.map(|ports| ports[space])
            }
            _ => self.for_scheme(scheme)?.get(index).copied(),
        }
    }

    fn for_scheme(self, scheme: &str) -> Option<[u16; 2]> {
        match scheme {
            "http" => Some([self.http_0, self.http_1]),
            "https" => Some([self.alt_0, self.alt_1]),
            _ => None,
        }
    }

    fn route(&self, url: &Url) -> Result<u16, NetError> {
        let host = url.host().ok_or(NetError::NoMockRoute)?.to_string();
        if !Hosts::WPT.serves(&host) && !matches!(host.as_str(), "web-platform.test" | "127.0.0.1" | "localhost") {
            return Err(NetError::NoMockRoute);
        }
        let ports = self.for_scheme(url.scheme()).ok_or(NetError::NoMockRoute)?;
        let port = url.port().unwrap_or(ports[0]);
        ports.contains(&port).then_some(port).ok_or(NetError::NoMockRoute)
    }
}

struct Handler {
    fs: WptFsTransport,
    ports: LoopbackPorts,
    sidecars: Sidecars,
    stash: Stash,
    /// Helper scripts already reported as missing from the served tree.
    missing_scripts: Mutex<HashSet<String>>,
}

impl Handler {
    /// A test that loads a script the tree lacks fails for that reason alone; say so once.
    fn report_missing_script(&self, path: &str) {
        if !path.ends_with(".js") { return }
        if self.missing_scripts.lock().unwrap_or_else(|e| e.into_inner()).insert(path.into()) {
            eprintln!("wpt: helper script {path} is missing from the served tree; a corpus cut down to css/ must also carry the helpers its tests load from other directories");
        }
    }

    fn handle(&self, req: &RawHttpRequest, trickle: &mut Trickle) -> RawHttpResponse {
        let path = percent_decode(req.url.path());
        if path.contains(['\\', '\0', '?', '#']) || path.split('/').any(|p| p == "..") {
            return RawHttpResponse::new(404, []);
        }
        let ctx = Context { req, path: &path, hosts: Hosts::WPT, ports: self.ports, query: req.url.search_params() };
        let mut res = match req.method.as_str() {
            "OPTIONS" => RawHttpResponse::new(204, []),
            "GET" | "HEAD" if path.ends_with(".py") => {
                if self.fs.resolve(&path).is_none() { return RawHttpResponse::new(404, []) }
                http_pipes::fixture(&ctx, &self.fs, &self.stash)
            }
            "GET" | "HEAD" => match self.fs.resolve(&path) {
                Some((mut bytes, ty)) => {
                    if path.rsplit('/').next().is_some_and(|s| s.contains(".sub.")) { bytes = ctx.substitute(&bytes); }
                    let mut r = RawHttpResponse::new(200, bytes);
                    // Top-level image navigation wraps SVG in <img>, disabling its
                    // scripts. Select the XML document parser only for CSS documents.
                    let document = ctx.header("Sec-Fetch-Dest").map_or_else(
                        || ctx.header("Accept").is_some_and(|a| a.starts_with("text/html")),
                        |dest| dest == "document",
                    );
                    let ty = if ty == "image/svg+xml" && path.starts_with("/css/") && document {
                        "application/xhtml+xml"
                    } else { ty };
                    set(&mut r.headers, "Content-Type", ty);
                    r
                }
                None => {
                    self.report_missing_script(&path);
                    RawHttpResponse::new(404, b"not found")
                }
            },
            _ => RawHttpResponse::new(405, []),
        };
        self.sidecars.apply(|p| self.fs.resolve(p).map(|(bytes, _)| bytes), &ctx, &mut res.headers);
        http_pipes::apply(&ctx, &mut res, trickle);
        if req.method == "OPTIONS" { res.status = 204; }
        if matches!(res.status, 204 | 304) { res.body.clear(); }
        if req.method == "HEAD" {
            set(&mut res.headers, "Content-Length", &res.body.len().to_string());
            res.body.clear();
        }
        res
    }
}

pub struct WptLoopbackServer {
    transport: WptLoopbackTransport,
    shutdown: Arc<AtomicBool>,
    acceptors: Vec<(u16, JoinHandle<()>)>,
}

impl WptLoopbackServer {
    pub fn start(root: Option<&Path>, files: Arc<Files>, fast_shims: bool, body_onload: bool) -> Self {
        let mut listeners = Vec::new();
        // These logical ports are used only when the OS denies loopback binding.
        let mut numbers = [8000, 8001, 8002, 8003];
        for port in &mut numbers {
            match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
                Ok(l) => {
                    *port = l.local_addr().expect("bound loopback address").port();
                    listeners.push(l);
                }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    listeners.clear();
                    break;
                }
                Err(e) => panic!("cannot bind WPT loopback listener: {e}"),
            }
        }
        let [http_0, http_1, alt_0, alt_1] = numbers;
        let ports = LoopbackPorts { http_0, http_1, alt_0, alt_1, h2: None, spaces: None };
        let fs = WptFsTransport::new(root, files, fast_shims).with_body_onload_stand_in(body_onload);
        let handler = Arc::new(Handler { fs, ports, sidecars: Sidecars::default(), stash: Stash::default(), missing_scripts: Mutex::default() });
        let shutdown = Arc::new(AtomicBool::new(false));
        let transport = WptLoopbackTransport { handler: handler.clone(), tcp: !listeners.is_empty(), shutdown: shutdown.clone() };
        let acceptors = listeners.into_iter().zip(numbers).map(|(listener, port)| {
            let handler = handler.clone();
            let shutdown = shutdown.clone();
            (port, thread::spawn(move || {
                let mut connections: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
                for stream in listener.incoming() {
                    if shutdown.load(Ordering::Acquire) { break }
                    let stream = match stream {
                        Ok(stream) => stream,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let Ok(control) = stream.try_clone() else { continue };
                    connections.retain(|(_, thread)| !thread.is_finished());
                    let handler = handler.clone();
                    connections.push((control, thread::spawn(move || { let _ = serve(stream, &handler, port); })));
                }
                for (socket, worker) in connections {
                    let _ = socket.shutdown(Shutdown::Both);
                    let _ = worker.join();
                }
            }))
        }).collect();
        Self { transport, shutdown, acceptors }
    }

    pub fn ports(&self) -> LoopbackPorts { self.transport.handler.ports }
    pub fn origin(&self) -> String { format!("http://wpt.test:{}", self.ports().http_0) }
    pub fn secure_origin(&self) -> String { format!("https://wpt.test:{}", self.ports().alt_0) }
    pub fn transport(&self) -> WptLoopbackTransport { self.transport.clone() }
    pub(crate) fn resolve(&self, path: &str) -> Option<(Vec<u8>, &'static str)> { self.transport.handler.fs.resolve(path) }
}

impl Drop for WptLoopbackServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        for (port, handle) in self.acceptors.drain(..) {
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct WptLoopbackTransport {
    handler: Arc<Handler>,
    tcp: bool,
    shutdown: Arc<AtomicBool>,
}

type Connection = BufReader<TcpStream>;
type Pool = HashMap<u16, (Weak<Handler>, Connection)>;
thread_local! { static POOL: RefCell<Pool> = RefCell::new(HashMap::new()); }

impl NetTransport for WptLoopbackTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let port = self.handler.ports.route(&req.url)?;
        if self.shutdown.load(Ordering::Acquire) { return Err(NetError::NoMockRoute); }
        let mut fields = req.headers.clone();
        let authority = req.url.origin().to_string();
        set(&mut fields, "Host", authority.split_once("://").unwrap().1);
        set(&mut fields, "Connection", "keep-alive");
        set(&mut fields, "Content-Length", &req.body.len().to_string());
        validate(&fields, limits)?;
        if !is_valid_header_name(&req.method) || req.body.len() > limits.max_body_bytes {
            return Err(NetError::InvalidHttp("invalid fixture request"));
        }
        if !self.tcp {
            let request = RawHttpRequest { headers: fields, ..req.clone() };
            let mut trickle = Trickle::default();
            let res = framed(self.handler.handle(&request, &mut trickle), &req.method);
            validate(&res.headers, limits)?;
            if res.body.len() > limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
            if !trickle.is_empty() { trickle.write(&res.body, &mut io::sink(), thread::sleep)?; }
            return Ok(res);
        }
        POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            let owner = Arc::downgrade(&self.handler);
            pool.retain(|_, (h, _)| h.strong_count() > 0);
            let mut conn = match pool.remove(&port) {
                Some((h, c)) if h.ptr_eq(&owner) => c,
                _ => {
                    let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
                    socket.set_nodelay(true)?;
                    BufReader::new(socket)
                }
            };
            let url = req.url.to_string();
            let target = url.split('#').next().unwrap();
            write_message(conn.get_mut(), &format!("{} {target} HTTP/1.1", req.method), &fields, &req.body)?;
            let (line, headers) = read_head(&mut conn, limits)?;
            let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or(NetError::InvalidHttp("status"))?;
            let body = if req.method == "HEAD" || matches!(status, 204 | 304) { Vec::new() }
                else { read_body(&mut conn, &headers, limits)? };
            pool.insert(port, (owner, conn));
            Ok(RawHttpResponse { status, status_text: None, headers, body })
        })
    }
}

/// A page's WebSocket dials the same loopback listeners as its fetches. They answer plain
/// HTTP, so no handshake completes and no connection leaves the machine.
impl WsTransport for WptLoopbackTransport {
    fn connect(&self, url: &Url, timeout: std::time::Duration) -> Result<Box<dyn WsStream>, WsError> {
        let scheme = match url.scheme() {
            "ws" => "http",
            "wss" => "https",
            _ => return Err(WsError::InvalidUrl("expected a WebSocket URL")),
        };
        let host = url.host().ok_or(WsError::InvalidUrl("missing host"))?;
        let authority = url.port().map_or_else(|| host.to_string(), |p| format!("{host}:{p}"));
        let routed = Url::parse(&format!("{scheme}://{authority}/")).ok()
            .and_then(|u| self.handler.ports.route(&u).ok())
            .filter(|_| self.tcp && !self.shutdown.load(Ordering::Acquire));
        let Some(port) = routed else { return Err(WsError::InvalidUrl("outside the running WPT server")) };
        let local = Url::parse(&format!("ws://127.0.0.1:{port}/")).expect("loopback URL");
        SocketWsTransport.connect(&local, timeout)
    }
}

fn validate(fields: &Headers, limits: &NetLimits) -> Result<(), NetError> {
    if fields.len() > limits.max_headers || fields.iter().map(|(k,v)| k.len()+v.len()+4).sum::<usize>() > limits.max_head_bytes {
        return Err(NetError::HeadersTooLarge);
    }
    for (name, value) in fields {
        // A fixture may send a NUL, as `wptserve` does, for the client to refuse.
        if !is_valid_header_name(name) || !is_valid_header_value(&value.replace('\0', "")) || name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(NetError::InvalidHttp("invalid fixture header"));
        }
    }
    Ok(())
}

fn write_message(stream: &mut TcpStream, line: &str, headers: &Headers, body: &[u8]) -> io::Result<()> {
    let mut head = Vec::new();
    writeln!(head, "{line}\r")?;
    for (k,v) in headers {
        head.extend_from_slice(k.as_bytes());
        head.extend_from_slice(b": ");
        head.extend(v.chars().map(|c| c as u8));
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    // A single write for small fixtures avoids a syscall for their body.
    if body.len() <= 8192 { head.extend_from_slice(body); stream.write_all(&head) }
    else { stream.write_all(&head)?; stream.write_all(body) }
}

fn read_head(conn: &mut Connection, limits: &NetLimits) -> Result<(String, Headers), NetError> {
    let mut left = limits.max_head_bytes;
    let mut first = None;
    let mut headers = Vec::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let n = conn.by_ref().take(left as u64).read_until(b'\n', &mut bytes)?;
        left -= n;
        let line = bytes.strip_suffix(b"\r\n").ok_or(NetError::InvalidHttp("incomplete fixture header"))?;
        if first.is_none() { first = Some(String::from_utf8_lossy(line).into_owned()); }
        else if line.is_empty() { break }
        else {
            if headers.len() == limits.max_headers { return Err(NetError::HeadersTooLarge); }
            let at = line.iter().position(|c| *c == b':').ok_or(NetError::InvalidHttp("header"))?;
            let name = std::str::from_utf8(&line[..at]).map_err(|_| NetError::InvalidHttp("header name"))?;
            let val: String = line[at+1..].iter().map(|&c| char::from(c)).collect();
            headers.push((name.into(), val.trim_matches([' ', '\t']).into()));
        }
    }
    validate(&headers, limits)?;
    Ok((first.unwrap(), headers))
}

fn read_body(conn: &mut Connection, headers: &Headers, limits: &NetLimits) -> Result<Vec<u8>, NetError> {
    let len = parse_content_length(headers)?.unwrap_or(0);
    if len > limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
    let mut body = vec![0; len];
    conn.read_exact(&mut body)?;
    Ok(body)
}

fn framed(mut res: RawHttpResponse, method: &str) -> RawHttpResponse {
    if method != "HEAD" && !matches!(res.status, 204 | 304) {
        set(&mut res.headers, "Content-Length", &res.body.len().to_string());
    }
    set(&mut res.headers, "Connection", "keep-alive");
    res
}

fn serve(stream: TcpStream, handler: &Handler, port: u16) -> Result<(), NetError> {
    stream.set_nodelay(true)?;
    let mut conn = BufReader::new(stream);
    let limits = NetLimits::default();
    loop {
        let (line, headers) = read_head(&mut conn, &limits)?;
        let mut parts = line.split_whitespace();
        let method = parts.next().ok_or(NetError::InvalidHttp("method"))?;
        let target = parts.next().ok_or(NetError::InvalidHttp("target"))?;
        let host = headers.iter().find(|(k,_)| k.eq_ignore_ascii_case("host")).ok_or(NetError::InvalidHttp("host"))?;
        let url = if target.starts_with('/') {
            let scheme = if [handler.ports.alt_0, handler.ports.alt_1].contains(&port) { "https" } else { "http" };
            Url::parse(&format!("{scheme}://{}{target}", host.1))?
        } else { Url::parse(target)? };
        if handler.ports.route(&url)? != port { return Err(NetError::NoMockRoute); }
        let body = read_body(&mut conn, &headers, &limits)?;
        let mut trickle = Trickle::default();
        let res = framed(handler.handle(&RawHttpRequest { method: method.into(), url, headers, body }, &mut trickle), method);
        validate(&res.headers, &limits)?;
        let line = format!("HTTP/1.1 {} WPT", res.status);
        if trickle.is_empty() {
            write_message(conn.get_mut(), &line, &res.headers, &res.body)?;
        } else {
            write_message(conn.get_mut(), &line, &res.headers, &[])?;
            trickle.write(&res.body, conn.get_mut(), thread::sleep)?;
        }
    }
}
