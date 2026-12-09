#![forbid(unsafe_code)]

//! The loopback HTTP origin the `cts-web` suites run on.
//!
//! [`CtsServer`] listens on `127.0.0.1:0` and serves one directory (and in-memory files that win
//! over it) as `http://localhost:<port>/`, and as the second origin `http://127.0.0.1:<port>/`
//! that the WPT templates for other hosts (`{{hosts[alt][]}}`, `{{domains[www]}}`) name, so a
//! cross-origin test stays cross-origin. Both are potentially trustworthy origins, so the pages it
//! serves are secure contexts and get `navigator.gpu`. [`CtsTransport`] is the `NetTransport` the
//! pages fetch through: it reaches only these two origins, over real TCP with pooled keep-alive
//! connections. Dropping the server stops its acceptor, closes every connection and joins every
//! thread it started.
//!
//! Every file read from disk, here and in the suites' discovery, goes through [`confined_file`]:
//! a regular file whose canonical path stays under the canonical root.
//!
//! Cost: one acceptor thread per server and one thread per open client connection (a page session
//! keeps at most its fetch workers' connections open), each blocked in a read while idle.

use makepad_web_net::{
    parse_content_length, Headers, Host, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url,
};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Path under the served root (no leading `/`) to its bytes and content type.
pub type VirtualFiles = HashMap<String, (Vec<u8>, String)>;

/// The port a server reports when the OS refuses loopback sockets and requests are answered in process.
const IN_PROCESS_PORT: u16 = 8000;
/// The host name of the main origin, and of the second (cross-origin) one.
pub const MAIN_HOST: &str = "localhost";
pub const ALT_HOST: &str = "127.0.0.1";

/// `<root>/<rel>` when it is a regular file whose canonical path stays under `root` (itself
/// canonical): no `..`, backslash or NUL in `rel`, no absolute `rel`, no symlink out of the root.
pub fn confined_file(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.contains(['\\', '\0']) || rel.starts_with('/') || rel.split('/').any(|p| p == "..") {
        return None;
    }
    let full = root.join(rel).canonicalize().ok()?;
    (full.starts_with(root) && std::fs::metadata(&full).is_ok_and(|m| m.is_file())).then_some(full)
}

/// The bytes of [`confined_file`]`(root, rel)`.
pub fn read_confined(root: &Path, rel: &str) -> Option<Vec<u8>> {
    std::fs::read(confined_file(root, rel)?).ok()
}

/// [`read_confined`] as text (invalid UTF-8 replaced).
pub fn read_confined_text(root: &Path, rel: &str) -> Option<String> {
    read_confined(root, rel).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// What a [`CtsServer`] serves.
#[derive(Clone, Default)]
pub struct CtsServeConfig {
    /// The directory behind `/`; files outside it (`..`, a symlink out) are never served.
    pub root: Option<PathBuf>,
    /// Served in place of (or beside) the files on disk.
    pub files: VirtualFiles,
    /// Inserted at the start of `<head>` of every HTML response, before any of the page's scripts.
    pub html_prelude: Option<String>,
    /// Expand the WPT `{{host}}` / `{{ports[..][..]}}` / `{{location[..]}}` templates in `*.sub.*` files.
    pub substitute: bool,
}

/// The content type for a file name.
pub fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit('/').next().unwrap_or("").rsplit_once('.').map_or("", |(_, e)| e);
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "xhtml" | "xht" => "application/xhtml+xml",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "txt" | "idl" | "vert" | "frag" | "glsl" | "wgsl" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",
        "webm" => "video/webm",
        "mp4" | "m4v" => "video/mp4",
        "ogv" => "video/ogg",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}

/// `html` with `prelude` as the first thing in its `<head>`; after `<html>` or the doctype when
/// it has no `<head>` tag, so the page keeps its standards mode. Tags are found the way a
/// tokenizer finds them: text inside comments, quoted attribute values and `<script>` / `<style>`
/// contents never matches.
pub fn inject_prelude(html: &[u8], prelude: &str) -> Vec<u8> {
    let (mut doctype, mut root, mut head) = (None, None, None);
    let lower = |i: usize, s: &[u8]| html.len() >= i + s.len() && html[i..i + s.len()].eq_ignore_ascii_case(s);
    let mut i = 0;
    while i < html.len() && head.is_none() {
        if html[i] != b'<' {
            i += 1;
        } else if lower(i, b"<!--") {
            i = find(&html[i + 4..], b"-->").map_or(html.len(), |e| i + 4 + e + 3);
        } else if lower(i, b"<!") || lower(i, b"<?") {
            let end = find(&html[i..], b">").map_or(html.len(), |e| i + e + 1);
            if lower(i, b"<!doctype") && doctype.is_none() {
                doctype = Some(end);
            }
            i = end;
        } else if html.get(i + 1).is_some_and(u8::is_ascii_alphabetic) {
            let name_end = (i + 1..html.len()).find(|&j| !html[j].is_ascii_alphanumeric()).unwrap_or(html.len());
            let name = html[i + 1..name_end].to_ascii_lowercase();
            // The tag's end: the first `>` outside a quoted attribute value.
            let (mut j, mut quote) = (name_end, None);
            while j < html.len() {
                match (quote, html[j]) {
                    (None, q @ (b'"' | b'\'')) if html[..j].trim_ascii_end().ends_with(b"=") => quote = Some(q),
                    (Some(q), c) if c == q => quote = None,
                    (None, b'>') => break,
                    _ => {}
                }
                j += 1;
            }
            let end = (j + 1).min(html.len());
            match name.as_slice() {
                b"head" => head = Some(end),
                b"html" if root.is_none() => root = Some(end),
                b"script" | b"style" => {
                    let close = if name == b"script" { &b"</script"[..] } else { &b"</style"[..] };
                    let lowered = html[end..].to_ascii_lowercase();
                    i = find(&lowered, close).map_or(html.len(), |e| end + e);
                    continue;
                }
                _ => {}
            }
            i = end;
        } else {
            i += 1;
        }
    }
    let at = head.or(root).or(doctype).unwrap_or(0);
    let mut out = Vec::with_capacity(html.len() + prelude.len());
    out.extend_from_slice(&html[..at]);
    out.extend_from_slice(prelude.as_bytes());
    out.extend_from_slice(&html[at..]);
    out
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// `%XX` decoded (invalid escapes kept as they are).
pub fn percent_decode(s: &str) -> String {
    crate::runner::percent_decode(s)
}

/// `s` with everything but unreserved characters and `/:,*;=@!$'()` percent-encoded.
pub fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:,*;=@!$'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct Site {
    root: Option<PathBuf>,
    files: VirtualFiles,
    prelude: Option<String>,
    substitute: bool,
    port: u16,
}

impl Site {
    /// The bytes and content type at `path` (decoded, `/`-separated, without a leading `/`), as
    /// asked for on `host` ([`MAIN_HOST`] or [`ALT_HOST`]).
    fn resolve(&self, path: &str, host: &str) -> Option<(Vec<u8>, String)> {
        if path.contains(['\\', '\0']) || path.split('/').any(|p| p == "..") {
            return None;
        }
        let (mut bytes, ty) = match self.files.get(path) {
            Some((bytes, ty)) => (bytes.clone(), ty.clone()),
            None => (read_confined(self.root.as_ref()?, path)?, content_type(path).to_owned()),
        };
        if self.substitute && path.rsplit('/').next().is_some_and(|n| n.contains(".sub.")) {
            bytes = substitute(&bytes, self.port, host);
        }
        if let Some(prelude) = self.prelude.as_deref().filter(|_| ty.starts_with("text/html")) {
            bytes = inject_prelude(&bytes, prelude);
        }
        Some((bytes, ty))
    }

    /// `Name: value` lines of a WPT `<file>.headers` sidecar.
    fn sidecar(&self, path: &str) -> Headers {
        let sidecar = format!("{path}.headers");
        let Some(bytes) = self.files.get(&sidecar).map(|(b, _)| b.clone()).or_else(|| read_confined(self.root.as_ref()?, &sidecar))
        else { return Vec::new() };
        String::from_utf8_lossy(&bytes).lines().filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let (k, v) = (k.trim(), v.trim());
            let ok = !k.is_empty() && k.bytes().all(|c| c.is_ascii_graphic()) && !k.eq_ignore_ascii_case("content-length")
                && !k.eq_ignore_ascii_case("transfer-encoding") && !k.eq_ignore_ascii_case("connection");
            ok.then(|| (k.to_owned(), v.to_owned()))
        }).collect()
    }

    fn respond(&self, method: &str, url: &Url) -> RawHttpResponse {
        let path = percent_decode(url.path());
        let path = path.trim_start_matches('/');
        let host = match url.host() {
            Some(Host::Ipv4(_)) => ALT_HOST,
            _ => MAIN_HOST,
        };
        let mut res = match method {
            "GET" | "HEAD" => match self.resolve(path, host) {
                Some((bytes, ty)) => {
                    let mut r = RawHttpResponse::new(200, bytes);
                    r.headers.push(("Content-Type".into(), ty));
                    r.headers.extend(self.sidecar(path));
                    r
                }
                // No body: a missing document then shows the runtime's load-error page (which the
                // runners recognize) instead of rendering the 404 text as a page that loaded.
                None => RawHttpResponse::new(404, Vec::new()),
            },
            "OPTIONS" => RawHttpResponse::new(204, Vec::new()),
            _ => text(405, "method not allowed"),
        };
        res.headers.push(("Cache-Control".into(), "no-store".into()));
        if res.status == 204 {
            res.body.clear();
        }
        res
    }
}

fn text(status: u16, body: &str) -> RawHttpResponse {
    let mut r = RawHttpResponse::new(status, body.as_bytes().to_vec());
    r.headers.push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
    r
}

/// The host a `{{hosts[<alt>][<sub>]}}` or `{{domains[<sub>]}}` template names: the main host for
/// the main domain itself, the second origin's for any other (a subdomain, the alt domain).
fn template_host(key: &str) -> Option<&'static str> {
    let args: Vec<&str> = if let Some(rest) = key.strip_prefix("hosts") {
        rest.split(']').filter_map(|a| a.trim().strip_prefix('[')).collect()
    } else {
        key.strip_prefix("domains")?.split(']').filter_map(|a| a.trim().strip_prefix('[')).collect()
    };
    Some(if args.iter().all(|a| a.trim().is_empty()) { MAIN_HOST } else { ALT_HOST })
}

/// The WPT server templates a `*.sub.*` file uses for its origins, the file asked for on `host`.
/// Unknown ones stay as they are.
fn substitute(bytes: &[u8], port: u16, host: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut rest = &*text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(len) = rest[start..].find("}}") else { break };
        let key = rest[start + 2..start + len].trim();
        let value = match key {
            "host" => Some(MAIN_HOST.to_owned()),
            k if k.starts_with("domains[") || k.starts_with("hosts[") => template_host(k).map(str::to_owned),
            k if k.starts_with("ports[http]") => Some(port.to_string()),
            "location[host]" => Some(format!("{host}:{port}")),
            "location[hostname]" => Some(host.to_owned()),
            "location[port]" => Some(port.to_string()),
            "location[scheme]" => Some("http".to_owned()),
            "location[server]" => Some(format!("http://{host}:{port}")),
            _ => None,
        };
        match value {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[start..start + len + 2]),
        }
        rest = &rest[start + len + 2..];
    }
    out.push_str(rest);
    out.into_bytes()
}

type Connection = BufReader<TcpStream>;

/// The idle keep-alive connections, and whether the server stopped: one lock, so a connection
/// is never returned to a pool the server already emptied.
#[derive(Default)]
struct Pool {
    idle: Vec<Connection>,
    closed: bool,
}

impl Pool {
    fn close(&mut self) {
        self.closed = true;
        for conn in self.idle.drain(..) {
            let _ = conn.get_ref().shutdown(Shutdown::Both);
        }
    }
}

/// Serves a [`CtsServeConfig`] on `http://localhost:<port>/` (and `http://127.0.0.1:<port>/`).
pub struct CtsServer {
    site: Arc<Site>,
    shutdown: Arc<AtomicBool>,
    pool: Arc<Mutex<Pool>>,
    acceptor: Option<JoinHandle<()>>,
    tcp: bool,
}

impl CtsServer {
    /// Binds `127.0.0.1:0` and starts accepting. When the OS denies loopback sockets (a
    /// sandbox), requests are answered in process instead, on the same URLs.
    pub fn start(config: CtsServeConfig) -> io::Result<Self> {
        let root = match config.root {
            Some(r) => Some(r.canonicalize()?),
            None => None,
        };
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            Ok(l) => Some(l),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => None,
            Err(e) => return Err(e),
        };
        let port = match &listener {
            Some(l) => l.local_addr()?.port(),
            None => IN_PROCESS_PORT,
        };
        let site = Arc::new(Site { root, files: config.files, prelude: config.html_prelude, substitute: config.substitute, port });
        let shutdown = Arc::new(AtomicBool::new(false));
        let tcp = listener.is_some();
        let acceptor = match listener {
            Some(listener) => {
                let (site, shutdown) = (site.clone(), shutdown.clone());
                Some(thread::Builder::new().name("cts-web-http".into()).spawn(move || accept(listener, &site, &shutdown))?)
            }
            None => None,
        };
        Ok(Self { site, shutdown, pool: Arc::default(), acceptor, tcp })
    }

    pub fn port(&self) -> u16 {
        self.site.port
    }

    /// `http://localhost:<port>`, a secure context.
    pub fn origin(&self) -> String {
        format!("http://localhost:{}", self.site.port)
    }

    /// The absolute URL of `path` (with or without a leading `/`, query kept).
    pub fn url(&self, path: &str) -> String {
        format!("{}/{}", self.origin(), path.trim_start_matches('/'))
    }

    /// The second origin, `http://127.0.0.1:<port>`: cross-origin to [`origin`](Self::origin).
    pub fn alt_origin(&self) -> String {
        format!("http://{ALT_HOST}:{}", self.site.port)
    }

    /// Whether requests go over real loopback TCP (false: the OS refused loopback sockets and
    /// requests are answered in process, with no TCP lifecycle exercised).
    pub fn is_tcp(&self) -> bool {
        self.tcp
    }

    /// `tcp` or `in-process`, for reports.
    pub fn transport_name(&self) -> &'static str {
        if self.tcp { "tcp" } else { "in-process" }
    }

    pub fn transport(&self) -> CtsTransport {
        CtsTransport { site: self.site.clone(), pool: self.pool.clone(), tcp: self.tcp }
    }

    /// What `GET /<path>` answers on the main origin, without going through a socket.
    pub fn resolve(&self, path: &str) -> Option<(Vec<u8>, String)> {
        self.site.resolve(&percent_decode(path.split(['?', '#']).next().unwrap_or("")).trim_start_matches('/').to_owned(), MAIN_HOST)
    }
}

impl Drop for CtsServer {
    fn drop(&mut self) {
        // Under the pool lock: a transport clone that finishes an exchange after this closes its
        // connection instead of pooling it.
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).close();
        self.shutdown.store(true, Ordering::Release);
        if let Some(acceptor) = self.acceptor.take() {
            // Wakes the blocked accept so it sees the flag. A wake that cannot connect (the
            // process is out of descriptors) leaves the acceptor parked rather than hang here.
            let woke = (0..3).any(|_| TcpStream::connect((Ipv4Addr::LOCALHOST, self.site.port)).is_ok());
            if woke {
                let _ = acceptor.join();
            } else {
                eprintln!("cts-web: could not wake the loopback acceptor on port {}; leaving it parked", self.site.port);
            }
        }
    }
}

fn accept(listener: TcpListener, site: &Arc<Site>, shutdown: &AtomicBool) {
    let mut connections: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
    for stream in listener.incoming() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let stream = match stream {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let Ok(control) = stream.try_clone() else { continue };
        connections.retain(|(_, t)| !t.is_finished());
        let site = site.clone();
        let spawned = thread::Builder::new().name("cts-web-conn".into()).spawn(move || {
            let _ = serve(stream, &site);
        });
        if let Ok(worker) = spawned {
            connections.push((control, worker));
        }
    }
    for (socket, worker) in connections {
        let _ = socket.shutdown(Shutdown::Both);
        let _ = worker.join();
    }
}

fn serve(stream: TcpStream, site: &Site) -> Result<(), NetError> {
    stream.set_nodelay(true)?;
    let mut conn = BufReader::new(stream);
    let limits = NetLimits::default();
    loop {
        let Some((line, headers)) = read_head(&mut conn, &limits)? else { return Ok(()) };
        let mut parts = line.split_whitespace();
        let method = parts.next().ok_or(NetError::InvalidHttp("method"))?.to_owned();
        let target = parts.next().ok_or(NetError::InvalidHttp("target"))?;
        let asked = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.rsplit_once(':').map_or(v.as_str(), |(h, _)| h));
        let host = if asked == Some(ALT_HOST) { ALT_HOST } else { MAIN_HOST };
        let url = Url::parse(&format!("http://{host}:{}{target}", site.port))?;
        let _body = read_body(&mut conn, &headers, &limits)?;
        let res = site.respond(&method, &url);
        let mut head = format!("HTTP/1.1 {} CTS\r\n", res.status);
        for (k, v) in &res.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\nConnection: keep-alive\r\n\r\n", res.body.len()));
        let stream = conn.get_mut();
        stream.write_all(head.as_bytes())?;
        if method != "HEAD" {
            stream.write_all(&res.body)?;
        }
    }
}

/// A request or response head: its first line and fields. `None` at a clean end of stream.
fn read_head(conn: &mut Connection, limits: &NetLimits) -> Result<Option<(String, Headers)>, NetError> {
    let mut left = limits.max_head_bytes;
    let mut first: Option<String> = None;
    let mut headers = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = conn.by_ref().take(left as u64).read_until(b'\n', &mut line)?;
        if n == 0 && first.is_none() {
            return Ok(None);
        }
        left = left.checked_sub(n).ok_or(NetError::HeadersTooLarge)?;
        let text = line.strip_suffix(b"\r\n").or_else(|| line.strip_suffix(b"\n")).ok_or(NetError::InvalidHttp("incomplete head"))?;
        let text = String::from_utf8_lossy(text).into_owned();
        if first.is_none() {
            first = Some(text);
        } else if text.is_empty() {
            return Ok(first.map(|f| (f, headers)));
        } else {
            if headers.len() == limits.max_headers {
                return Err(NetError::HeadersTooLarge);
            }
            let (k, v) = text.split_once(':').ok_or(NetError::InvalidHttp("header"))?;
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
}

fn read_body(conn: &mut Connection, headers: &Headers, limits: &NetLimits) -> Result<Vec<u8>, NetError> {
    let len = parse_content_length(headers)?.unwrap_or(0);
    if len > limits.max_body_bytes {
        return Err(NetError::ResponseTooLarge);
    }
    let mut body = vec![0; len];
    conn.read_exact(&mut body)?;
    Ok(body)
}

/// Fetches from one [`CtsServer`]'s two origins (and nothing else), reusing idle keep-alive
/// connections.
#[derive(Clone)]
pub struct CtsTransport {
    site: Arc<Site>,
    pool: Arc<Mutex<Pool>>,
    tcp: bool,
}

impl CtsTransport {
    /// The host `url` names, when it is one of the server's two origins.
    fn ours(&self, url: &Url) -> Option<&'static str> {
        let host = match url.host() {
            Some(Host::Domain(d)) if d.eq_ignore_ascii_case(MAIN_HOST) => MAIN_HOST,
            Some(Host::Ipv4(ip)) if *ip == Ipv4Addr::LOCALHOST => ALT_HOST,
            _ => return None,
        };
        (url.scheme() == "http" && url.effective_port() == Some(self.site.port)).then_some(host)
    }

    fn pool(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn exchange(&self, conn: &mut Connection, host: &str, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let target = match req.url.query() {
            Some(q) => format!("{}?{q}", req.url.path()),
            None => req.url.path().to_owned(),
        };
        let mut head = format!("{} {target} HTTP/1.1\r\nHost: {host}:{}\r\nConnection: keep-alive\r\n", req.method, self.site.port);
        for (k, v) in &req.headers {
            if !k.eq_ignore_ascii_case("host") && !k.eq_ignore_ascii_case("connection") && !k.eq_ignore_ascii_case("content-length")
                && !k.eq_ignore_ascii_case("transfer-encoding") && !v.contains(['\r', '\n']) {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", req.body.len()));
        let stream = conn.get_mut();
        stream.write_all(head.as_bytes())?;
        stream.write_all(&req.body)?;
        let (line, headers) = read_head(conn, limits)?.ok_or(NetError::InvalidHttp("connection closed"))?;
        let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or(NetError::InvalidHttp("status"))?;
        let body = if req.method == "HEAD" || matches!(status, 204 | 304) { Vec::new() } else { read_body(conn, &headers, limits)? };
        Ok(RawHttpResponse { status, headers, body })
    }
}

impl NetTransport for CtsTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let Some(host) = self.ours(&req.url) else { return Err(NetError::NoMockRoute) };
        if self.pool().closed {
            return Err(NetError::NoMockRoute);
        }
        if req.body.len() > limits.max_body_bytes {
            return Err(NetError::InvalidHttp("request body too large"));
        }
        if !self.tcp {
            let mut res = self.site.respond(&req.method, &req.url);
            res.headers.push(("Content-Length".into(), res.body.len().to_string()));
            if req.method == "HEAD" {
                res.body.clear();
            }
            return Ok(res);
        }
        // A pooled connection the server may have closed gets one retry on a fresh one.
        let pooled = self.pool().idle.pop();
        let attempts = pooled.into_iter().map(Ok).chain(std::iter::once_with(|| -> Result<Connection, NetError> {
            let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.site.port))?;
            socket.set_nodelay(true)?;
            Ok(BufReader::new(socket))
        }));
        let mut last = NetError::NoMockRoute;
        for conn in attempts {
            let mut conn = conn?;
            match self.exchange(&mut conn, host, req, limits) {
                Ok(res) => {
                    let mut pool = self.pool();
                    if pool.closed {
                        let _ = conn.get_ref().shutdown(Shutdown::Both);
                    } else {
                        pool.idle.push(conn);
                    }
                    return Ok(res);
                }
                Err(e @ (NetError::Io(_) | NetError::InvalidHttp("connection closed"))) => last = e,
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_virtual_files_over_loopback_with_prelude_and_guards() {
        let mut files = VirtualFiles::new();
        files.insert("a/page.html".into(), (b"<!DOCTYPE html><html><HEAD><title>t</title></head></html>".to_vec(), content_type("a/page.html").into()));
        files.insert("a/x.sub.js".into(), (b"var h='{{host}}:{{ports[http][0]}}', u='{{unknown}}';".to_vec(), content_type("x.js").into()));
        files.insert("a/x.sub.js.headers".into(), (b"Cross-Origin-Opener-Policy: same-origin\n".to_vec(), String::new()));
        let server = CtsServer::start(CtsServeConfig { files, html_prelude: Some("<script>1</script>".into()), substitute: true, ..Default::default() }).unwrap();
        let (transport, origin) = (server.transport(), server.origin());
        let get = |path: &str| {
            let req = RawHttpRequest { method: "GET".into(), url: Url::parse(&format!("{origin}/{path}")).unwrap(), headers: Vec::new(), body: Vec::new() };
            transport.round_trip(&req, &NetLimits::default())
        };
        let page = get("a/page.html").unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(String::from_utf8(page.body).unwrap(), "<!DOCTYPE html><html><HEAD><script>1</script><title>t</title></head></html>", "prelude goes first in <head>");
        let js = get("a/x.sub.js?v=1").unwrap();
        let port = server.port();
        assert_eq!(String::from_utf8(js.body).unwrap(), format!("var h='localhost:{port}', u='{{{{unknown}}}}';"), "sub templates expand");
        assert!(js.headers.iter().any(|(k, v)| k == "Cross-Origin-Opener-Policy" && v == "same-origin"), "sidecar headers apply");
        assert_eq!(get("missing.js").unwrap().status, 404);
        let other = RawHttpRequest { method: "GET".into(), url: Url::parse("http://example.com/a/page.html").unwrap(), headers: Vec::new(), body: Vec::new() };
        assert!(matches!(transport.round_trip(&other, &NetLimits::default()), Err(NetError::NoMockRoute)), "other origins are unreachable");
        assert_eq!(inject_prelude(b"<p>x", "<s>"), b"<s><p>x", "no head: at the start");
        assert_eq!(inject_prelude(b"<!doctype html><p>", "<s>"), b"<!doctype html><s><p>", "after the doctype");
        assert_eq!(inject_prelude(b"<header></header><head>", "<s>"), b"<header></header><head><s>", "<header> is not <head>");
        assert_eq!(inject_prelude(b"<!-- <head> --><html><head>", "<s>"), b"<!-- <head> --><html><head><s>", "not inside a comment");
        assert_eq!(inject_prelude(b"<!doctype html><html title='<head>'><p>", "<s>"), b"<!doctype html><html title='<head>'><s><p>", "not inside a quoted value");
        assert_eq!(inject_prelude(b"<script>var a = '<head>';</script><head>", "<s>"), b"<script>var a = '<head>';</script><head><s>", "not inside a script");
        // The second origin: reachable, cross-origin, and its `location` templates name it.
        let alt = RawHttpRequest { method: "GET".into(), url: Url::parse(&format!("{}/a/x.sub.js", server.alt_origin())).unwrap(), headers: Vec::new(), body: Vec::new() };
        let js = transport.round_trip(&alt, &NetLimits::default()).unwrap();
        assert_eq!(js.status, 200);
        assert_eq!(substitute(b"{{location[host]}} {{hosts[alt][]}} {{domains[]}} {{domains[www]}}", port, ALT_HOST), format!("127.0.0.1:{port} 127.0.0.1 localhost 127.0.0.1").into_bytes());
        let other_ip = RawHttpRequest { url: Url::parse(&format!("http://127.0.0.2:{port}/a/page.html")).unwrap(), ..alt };
        assert!(matches!(transport.round_trip(&other_ip, &NetLimits::default()), Err(NetError::NoMockRoute)), "only the two origins are reachable");
        assert_eq!(content_type("x.WASM"), "application/wasm");
        assert_eq!(percent_encode_query("webgpu:a,b:*;x=\"1 2\"&"), "webgpu:a,b:*;x=%221%202%22%26");
        drop(server);
        assert!(get("a/page.html").is_err(), "a dropped server answers nothing");
    }

    #[test]
    fn disk_root_is_confined() {
        let dir = std::env::temp_dir().join(format!("cts-web-server-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("in")).unwrap();
        std::fs::write(dir.join("in/ok.json"), b"{}").unwrap();
        std::fs::write(dir.join("secret.txt"), b"no").unwrap();
        let server = CtsServer::start(CtsServeConfig { root: Some(dir.join("in")), ..Default::default() }).unwrap();
        assert_eq!(server.resolve("/ok.json").map(|r| r.1), Some("application/json".to_owned()));
        assert!(server.resolve("../secret.txt").is_none());
        assert!(server.resolve("%2e%2e/secret.txt").is_none());
        let root = dir.join("in").canonicalize().unwrap();
        assert!(read_confined(&root, "ok.json").is_some());
        assert!(read_confined(&root, "../secret.txt").is_none() && read_confined(&root, "/etc/hosts").is_none());
        assert!(read_confined(&root, "").is_none(), "a directory is not a regular file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.txt"), dir.join("in/link.txt")).unwrap();
            std::os::unix::fs::symlink(dir.join("secret.txt"), dir.join("in/ok.json.headers")).unwrap();
            assert!(read_confined(&root, "link.txt").is_none(), "a symlink out of the root is not followed");
            assert!(server.resolve("link.txt").is_none());
            assert!(server.site.sidecar("ok.json").is_empty(), "sidecars are confined too");
        }
        drop(server);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
