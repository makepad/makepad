#![forbid(unsafe_code)]

//! The loopback HTTP origin the `cts-web` suites run on.
//!
//! [`CtsServer`] listens on `127.0.0.1:0` and serves one directory (and in-memory files that win
//! over it) as `http://localhost:<port>/`, and as the other origins the WPT templates name. The
//! loopback names are potentially trustworthy origins, so the pages served there are secure
//! contexts and get `navigator.gpu`. With [`CtsServeConfig::wptserve`], a page that is not
//! `.https.` is served as upstream serves it, from an origin that is not secure:
//! `http://web-platform.test:<port>/` ([`CtsServer::page_origin`]).
//!
//! The templates name hosts by the origin asked. Under `*.test` they are upstream's own:
//! `web-platform.test`, its subdomains `www.`, `www1.`, … (`{{domains[www]}}`) and
//! `not-web-platform.test` (`{{hosts[alt][]}}`). Under loopback they are `localhost`, its
//! subdomains, and `127.0.0.1`. Each origin also answers on a second port
//! (`{{ports[http][1]}}`), and as `https://` on two more (`{{ports[https][..]}}`): there is no
//! TLS, the scheme is the origin's and the bytes go in the clear over loopback. One more port
//! answers as HTTP/2 does (`{{ports[h2][0]}}`), four stand for other address spaces
//! (`{{ports[http-local][0]}}`). No name is resolved and nothing listens on any port but the first:
//! [`CtsTransport`], the `NetTransport` the pages fetch through, reaches only these origins and
//! carries every one of them to the one listener, over real TCP with pooled keep-alive
//! connections. Dropping the server stops its acceptor, closes every connection and joins every
//! thread it started.
//!
//! With [`CtsServeConfig::wptserve`] it also does what the WPT server does for a static file:
//! `*.sub.*` templates, `__dir__.headers` and `.headers` files, `?pipe=` commands, and XHTML
//! documents for the runtime's HTML parser (the same code [`crate::WptLoopbackServer`] runs).
//! A `.py` file is a request handler there: `cts_wpt_handlers` answers for it, to every method.
//! A `.asis` file (and the handlers that write their own status line) is sent as the bytes it is,
//! then the connection closes; the client side of it is `makepad-web-net`'s own HTTP/1 parser.
//! `common/utils.js` gets a `token()` that does not repeat between pages.
//!
//! Every file read from disk, here and in the suites' discovery, goes through [`confined_file`]:
//! a regular file whose canonical path stays under the canonical root.
//!
//! Cost: one acceptor thread per server and one thread per open client connection (a page session
//! keeps at most its fetch workers' connections open), each blocked in a read while idle.

use crate::cts_wpt_handlers::{self, websocket, Stash, DROP, RAW};
use crate::http_pipes::{self, Trickle};
use crate::http_server::LoopbackPorts;
use crate::http_sub::{header_lines, uuid, Context, Hosts, Sidecars};
use makepad_web_net::{
    is_valid_header_name, is_valid_header_value, parse_content_length, Headers, Host, NetError, NetLimits,
    NetTransport, RawHttpRequest, RawHttpResponse, SocketWsTransport, TcpTransport, Url, WsError, WsStream, WsTransport,
};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Path under the served root (no leading `/`) to its bytes and content type.
pub type VirtualFiles = HashMap<String, (Vec<u8>, String)>;

/// The port a server reports when the OS refuses loopback sockets and requests are answered in process.
const IN_PROCESS_PORT: u16 = 8000;
/// The host name of the main origin, and of the alternate (cross-site) one.
pub const MAIN_HOST: &str = "localhost";
pub const ALT_HOST: &str = "127.0.0.1";
/// The domain the alternate host's subdomains are under (an IP address has none).
const ALT_DOMAIN: &str = "not-web-platform.test";
/// The main host of WPT pages on both schemes.
pub const TEST_HOST: &str = "web-platform.test";
/// What the WPT templates name under loopback, and under `*.test`.
const LOOPBACK_HOSTS: Hosts = Hosts { main: MAIN_HOST, alt: ALT_HOST, alt_domain: ALT_DOMAIN };
const TEST_HOSTS: Hosts = Hosts { main: TEST_HOST, alt: ALT_DOMAIN, alt_domain: ALT_DOMAIN };
/// Carries a raw request's origin past the wire, which names the loopback address.
const AUTHORITY: &str = "cts-authority";

/// Whether `host` (lower case, as a `Url` writes it) is one of the server's.
fn served_host(host: &str) -> bool {
    LOOPBACK_HOSTS.serves(host) || TEST_HOSTS.serves(host)
}

/// Streaming handlers choose their own HTTP framing. Use the net stack's HTTP/1
/// parser for these and raw replies, keeping the pooled path length-delimited.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Framing { Length, Close, Chunked, Raw }

fn framing(url: &Url) -> Framing {
    let path = percent_decode(url.path());
    match path.trim_start_matches('/') {
        "xhr/resources/content-in-chunks.py" => Framing::Chunked,
        "fetch/api/resources/trickle.py" => Framing::Close,
        "xhr/resources/trickle.py" if !url.search_params().iter().any(|(k, _)| k == "specifylength") => Framing::Close,
        path if path.ends_with(".asis") || cts_wpt_handlers::writes_raw(path) => Framing::Raw,
        _ => Framing::Length,
    }
}

struct Chunked<'a>(&'a mut TcpStream);

impl Write for Chunked<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if !data.is_empty() {
            write!(self.0, "{:x}\r\n", data.len())?;
            self.0.write_all(data)?;
            self.0.write_all(b"\r\n")?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> { self.0.flush() }
}

/// `token()` of `common/utils.js` draws on `Math.random`, which starts the same in every page, so
/// pages would share stash keys. This one counts up from a UUID fresh for each load of the file.
const TOKEN: &str = "\n;(function () {\n  var seed = 'SEED', n = 0;\n  self.token = function () {\n    \
var tail = (parseInt(seed.slice(24), 16) + n++) % 0x1000000000000;\n    \
return seed.slice(0, 24) + ('00000000000' + tail.toString(16)).slice(-12);\n  };\n})();\n";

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
    /// Serve as the WPT server does (see the module documentation).
    pub wptserve: bool,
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
        // As wptserve: a text file names no charset.
        "txt" => "text/plain",
        "idl" | "vert" | "frag" | "glsl" | "wgsl" => "text/plain; charset=utf-8",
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
    let mut at = head.or(root).or(doctype).unwrap_or(0);
    // The page's own encoding declaration stays ahead, inside the bytes a browser scans for it.
    let next = at + (html[at..].len() - html[at..].trim_ascii_start().len());
    if lower(next, b"<meta charset=") {
        at = find(&html[next..], b">").map_or(at, |e| next + e + 1);
    }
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
    wptserve: bool,
    sidecars: Sidecars,
    stash: Stash,
    /// Exchanges a transport is waiting on.
    in_flight: AtomicUsize,
    port: u16,
}

/// The second port of each origin. It is only a name in a URL: the transport carries it to the
/// one listener.
fn second_port(port: u16) -> u16 {
    port.checked_add(1).unwrap_or(port - 1)
}

/// The two ports of the `https://` origins: names only, like [`second_port`].
fn https_ports(port: u16) -> [u16; 2] {
    [2, 3].map(|n| port.checked_add(n).unwrap_or(port - n))
}

/// The port of the origin `.h2.` pages load from: `https://`, answering as HTTP/2 does, without
/// reason phrases. Only a name too.
fn h2_port(port: u16) -> u16 {
    port.checked_add(4).unwrap_or(port - 4)
}

/// The ports of the origins in other address spaces, as `LoopbackPorts::spaces` has them.
fn space_ports(port: u16) -> [u16; 4] {
    [5, 6, 7, 8].map(|n| port.checked_add(n).unwrap_or(port - n))
}

/// The scheme served on `asked` by a server listening on `port`.
fn scheme_of(port: u16, asked: u16) -> Option<&'static str> {
    let space = space_ports(port).iter().position(|&p| p == asked);
    if asked == port || asked == second_port(port) || space.is_some_and(|i| i < 2) {
        Some("http")
    } else {
        (https_ports(port).contains(&asked) || asked == h2_port(port) || space.is_some()).then_some("https")
    }
}

impl Site {
    fn page_origin(&self, path: &str) -> String {
        // As the WPT runner: a variant's `wpt_flags` count like the flags in the file name.
        let flag = |name: &str| path.split_once('?').is_some_and(|(_, query)| {
            query.split('#').next().unwrap_or_default().split('&').any(|p| p.strip_prefix("wpt_flags=") == Some(name))
        });
        if !self.wptserve {
            format!("http://{MAIN_HOST}:{}", self.port)
        } else if crate::runner::page_name(path).contains(".h2.") || flag("h2") {
            format!("https://{TEST_HOST}:{}", h2_port(self.port))
        } else if CtsServer::is_secure_page(path) || flag("https") || flag("serviceworker") {
            format!("https://{TEST_HOST}:{}", https_ports(self.port)[0])
        } else {
            format!("http://{TEST_HOST}:{}", self.port)
        }
    }

    /// The bytes at `path` (decoded, `/`-separated, without a leading `/`): the in-memory file,
    /// else the one under the root.
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        match self.files.get(path) {
            Some((bytes, _)) => Some(bytes.clone()),
            None => read_confined(self.root.as_ref()?, path),
        }
    }

    /// [`read`](Self::read) with the content type, for a path that stays inside the root.
    fn file(&self, path: &str) -> Option<(Vec<u8>, String)> {
        if path.contains(['\\', '\0']) || path.split('/').any(|p| p == "..") {
            return None;
        }
        // The WPT server names no charset for a static page, whose own `<meta>` then does.
        let ty = self.files.get(path).map_or_else(|| match content_type(path) {
            "text/html; charset=utf-8" if self.wptserve => "text/html".to_owned(),
            ty => ty.to_owned(),
        }, |(_, ty)| ty.clone());
        Some((self.read(path)?, ty))
    }

    /// `Name: value` lines of a `<file>.headers` sidecar.
    fn sidecar(&self, path: &str) -> Headers {
        self.read(&format!("{path}.headers")).map_or_else(Vec::new, |bytes| header_lines(&bytes))
    }

    fn context<'a>(&self, req: &'a RawHttpRequest, path: &'a str) -> Context<'a> {
        let (port, second) = (self.port, second_port(self.port));
        let [alt_0, alt_1] = https_ports(port);
        let ports = LoopbackPorts { http_0: port, http_1: second, alt_0, alt_1, h2: Some(h2_port(port)), spaces: Some(space_ports(port)) };
        let test = matches!(req.url.host(), Some(Host::Domain(d)) if d.strip_suffix('.').unwrap_or(d).ends_with(".test"));
        let hosts = if test { TEST_HOSTS } else { LOOPBACK_HOSTS };
        Context { req, path, hosts, ports, query: req.url.search_params() }
    }

    /// The WPT server's treatment of a file (or a preflight) on its way out.
    fn wptserve(&self, req: &RawHttpRequest, path: &str, res: &mut RawHttpResponse, trickle: &mut Trickle) {
        let mut ctx = self.context(req, path);
        if res.status == 200 && path.rsplit('/').next().is_some_and(|n| n.contains(".sub.")) {
            res.body = ctx.substitute(&res.body);
        }
        // The headers for generated pages live beside the source script.
        let source;
        if self.files.contains_key(path) && (path.ends_with(".window.html") || path.ends_with(".any.html") || path.ends_with(".worker.html")) {
            source = match path.strip_suffix(".any.worker.html") {
                Some(stem) => format!("{stem}.any.js"),
                None => format!("{}.js", path.trim_end_matches(".html")),
            };
            ctx.path = &source;
        }
        self.sidecars.apply(|p| self.read(p), &ctx, &mut res.headers);
        http_pipes::apply(&ctx, res, trickle);
    }

    /// The answer to `req`; a `?pipe=trickle(..)` fills `trickle`, which paces the body.
    fn respond(&self, req: &RawHttpRequest, trickle: &mut Trickle) -> RawHttpResponse {
        let path = percent_decode(req.url.path());
        let path = path.trim_start_matches('/');
        if self.wptserve && path.ends_with(".asis") {
            return match self.file(path) {
                Some((bytes, _)) => {
                    let sub = path.rsplit('/').next().is_some_and(|n| n.contains(".sub."));
                    RawHttpResponse::new(RAW, if sub { self.context(req, path).substitute(&bytes) } else { bytes })
                }
                None => RawHttpResponse::new(404, Vec::new()),
            };
        }
        let mut html = false;
        let handler = self.wptserve && path.ends_with(".py") && self.file(path).is_some();
        let mut res = match req.method.as_str() {
            _ if handler => {
                let res = cts_wpt_handlers::handle(&self.stash, req, path, https_ports(self.port)[0], &|p| self.file(p).map(|(bytes, _)| bytes), trickle);
                html = res.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.starts_with("text/html"));
                res
            }
            "GET" | "HEAD" => match self.file(path) {
                Some((bytes, ty)) => {
                    html = ty.starts_with("text/html");
                    let mut r = RawHttpResponse::new(200, bytes);
                    r.headers.push(("Content-Type".into(), ty.into()));
                    r
                }
                // The server's root is a directory listing: a page with something in it.
                None if self.wptserve && path.is_empty() => {
                    html = true;
                    let mut r = RawHttpResponse::new(200, b"<!DOCTYPE html>\n<title>Index of /</title>\n".to_vec());
                    r.headers.push(("Content-Type".into(), "text/html".into()));
                    r
                }
                // No body: a missing document then shows the runtime's load-error page (which the
                // runners recognize) instead of rendering the 404 text as a page that loaded.
                None => RawHttpResponse::new(404, Vec::new()),
            },
            "OPTIONS" => RawHttpResponse::new(204, Vec::new()),
            _ => text(405, "method not allowed"),
        };
        if res.status == RAW {
            return res;
        }
        if handler {
            // Pipes apply to a handler's answer too; header files do not.
            if res.status != DROP {
                let ctx = self.context(req, path);
                if path.ends_with(".sub.py") {
                    res.body = ctx.substitute(&res.body);
                }
                http_pipes::apply(&ctx, &mut res, trickle);
            }
        } else if self.wptserve && matches!(res.status, 200 | 204) {
            self.wptserve(req, path, &mut res, trickle);
            // A pipe or a header file never turns a preflight into something else.
            if req.method == "OPTIONS" {
                res.status = 204;
            }
        } else if res.status == 200 {
            res.headers.extend(self.sidecar(path));
        }
        if self.wptserve && path == "common/utils.js" && res.status == 200 {
            res.body.extend_from_slice(TOKEN.replace("SEED", &uuid()).as_bytes());
        }
        if let Some(prelude) = self.prelude.as_deref().filter(|_| html) {
            res.body = inject_prelude(&res.body, prelude);
        }
        // A handler's caching is what it says, so HTTP cache tests see their own headers.
        if !handler && !res.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) {
            res.headers.push(("Cache-Control".into(), "no-store".into()));
        }
        // Header files and pipes are test input: the framing stays the server's, and nothing
        // that could split the head goes on the wire.
        res.headers.iter_mut().for_each(|(_, v)| *v = v.trim_matches([' ', '\t']).into());
        // A NUL goes out as asked: the client must refuse it.
        res.headers.retain(|(k, v)| is_valid_header_name(k) && is_valid_header_value(&v.replace('\0', ""))
            && !["content-length", "transfer-encoding", "connection"].iter().any(|n| k.eq_ignore_ascii_case(n)));
        if matches!(res.status, 204 | 304) {
            res.body.clear();
        }
        res
    }
}

/// The reason phrase the WPT server writes for a status a handler names no other for.
pub(crate) fn reason_phrase(status: u16) -> &'static str {
    match status {
        100 => "Continue", 101 => "Switching Protocols", 103 => "Early Hints",
        200 => "OK", 201 => "Created", 202 => "Accepted", 203 => "Non-Authoritative Information",
        204 => "No Content", 205 => "Reset Content", 206 => "Partial Content",
        300 => "Multiple Choices", 301 => "Moved Permanently", 302 => "Found", 303 => "See Other",
        304 => "Not Modified", 305 => "Use Proxy", 307 => "Temporary Redirect", 308 => "Permanent Redirect",
        400 => "Bad Request", 401 => "Unauthorized", 402 => "Payment Required", 403 => "Forbidden",
        404 => "Not Found", 405 => "Method Not Allowed", 406 => "Not Acceptable",
        407 => "Proxy Authentication Required", 408 => "Request Timeout", 409 => "Conflict", 410 => "Gone",
        411 => "Length Required", 412 => "Precondition Failed", 413 => "Payload Too Large",
        414 => "URI Too Long", 415 => "Unsupported Media Type", 416 => "Range Not Satisfiable",
        417 => "Expectation Failed", 421 => "Misdirected Request", 425 => "Too Early",
        500 => "Internal Server Error", 501 => "Not Implemented", 502 => "Bad Gateway",
        503 => "Service Unavailable", 504 => "Gateway Timeout", 505 => "HTTP Version Not Supported",
        _ => "",
    }
}

fn text(status: u16, body: &str) -> RawHttpResponse {
    let mut r = RawHttpResponse::new(status, body.as_bytes().to_vec());
    r.headers.push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
    r
}

type Connection = BufReader<TcpStream>;

/// The error of a request whose handler closed the connection instead of answering.
const DROPPED: &str = "the handler sent no response";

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

/// Serves a [`CtsServeConfig`] on `http://localhost:<port>/` and the other origins of the module
/// documentation.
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
        let site = Arc::new(Site {
            root,
            files: config.files,
            prelude: config.html_prelude,
            wptserve: config.wptserve,
            sidecars: Sidecars::default(),
            stash: Stash::default(),
            in_flight: AtomicUsize::new(0),
            port,
        });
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

    /// Whether the name of a WPT page asks for a secure context: `.https.`, or a service worker
    /// test.
    pub fn is_secure_page(path: &str) -> bool {
        crate::runner::secure_page(path)
    }

    /// The origin the page at `path` is loaded from: without `wptserve` always
    /// [`origin`](Self::origin).
    pub fn page_origin(&self, path: &str) -> String {
        self.site.page_origin(path)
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
        CtsTransport { site: self.site.clone(), pool: self.pool.clone(), tcp: self.tcp, wall_clock: Arc::new(AtomicBool::new(false)) }
    }

    /// What `GET /<path>` answers on the main origin, without going through a socket.
    pub fn resolve(&self, path: &str) -> Option<(Vec<u8>, String)> {
        let url = Url::parse(&self.url(path)).ok()?;
        let req = RawHttpRequest { method: "GET".into(), url, headers: Vec::new(), body: Vec::new() };
        let res = self.site.respond(&req, &mut Trickle::for_cts());
        let ty = res.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.to_string());
        (res.status != 404).then(|| (res.body, ty.unwrap_or_default()))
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
        worker.thread().unpark();
        let _ = worker.join();
    }
}

fn serve(stream: TcpStream, site: &Site) -> Result<(), NetError> {
    stream.set_nodelay(true)?;
    let mut conn = BufReader::new(stream);
    let limits = NetLimits::default();
    loop {
        let Some((line, headers)) = read_head(&mut conn, &limits)? else { return Ok(()) };
        // An authority of this server, as the origin it names.
        let origin_of = |authority: &str| {
            let (host, port) = authority.rsplit_once(':')?;
            let port = port.parse().ok()?;
            let scheme = scheme_of(site.port, port)?;
            served_host(host).then(|| (port, format!("{scheme}://{authority}")))
        };
        if site.wptserve && line == "PRI * HTTP/2.0" {
            let h2 = h2_port(site.port);
            let result = websocket::serve_http2(&site.stash, &mut conn, |a| origin_of(a).filter(|(port, _)| *port == h2).map(|(_, origin)| origin));
            let _ = conn.get_mut().shutdown(Shutdown::Write);
            return Ok(result?);
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().ok_or(NetError::InvalidHttp("method"))?.to_owned();
        let target = parts.next().ok_or(NetError::InvalidHttp("target"))?;
        let field = |name: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
        let asked = field(AUTHORITY).or_else(|| field("host")).and_then(origin_of);
        let origin = asked.map_or_else(|| format!("http://{MAIN_HOST}:{}", site.port), |(_, origin)| origin);
        let url = Url::parse(&format!("{origin}{target}"))?;
        let url_port = url.port();
        // WPT also points WebSocket constructors at ordinary HTTP scripts (e.g. a 301).
        if site.wptserve && field("upgrade").is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"))
            && (!url.path().ends_with(".py") || url.path() == "/websockets/resources/accept-handshake.py") {
            let http11 = parts.next() == Some("HTTP/1.1") && parts.next().is_none();
            let req = RawHttpRequest { method: method.into(), url, headers, body: Vec::new() };
            let result = websocket::serve(&site.stash, &req, http11, &mut conn);
            // The acceptor retains a control descriptor until the next connection.
            // End the wire stream now, including after an intentional abrupt close.
            let _ = conn.get_mut().shutdown(Shutdown::Write);
            return Ok(result?);
        }
        let body = read_body(&mut conn, &headers, &limits)?;
        let mut trickle = Trickle::for_cts();
        let req = RawHttpRequest { method: method.into(), url, headers, body };
        let res = site.respond(&req, &mut trickle);
        if res.status == DROP {
            // Not a silent close: that reads as a stale pooled connection, and is retried.
            conn.get_mut().write_all(b"HTTP/1.1 000 CTS\r\n\r\n")?;
            return Ok(());
        }
        if res.status == RAW {
            let stream = conn.get_mut();
            trickle.write(&res.body, stream, thread::sleep)?;
            stream.shutdown(Shutdown::Write)?;
            return Ok(());
        }
        let h2 = url_port == Some(h2_port(site.port));
        let reason = if h2 { "" } else { res.status_text.as_deref().unwrap_or_else(|| reason_phrase(res.status)) };
        let mut head = format!("HTTP/1.1 {} {reason}\r\n", res.status);
        for (k, v) in &res.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        let mode = if site.wptserve { framing(&req.url) } else { Framing::Length };
        match mode {
            Framing::Chunked => head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"),
            Framing::Close => head.push_str("Connection: close\r\n\r\n"),
            _ => head.push_str(&format!("Content-Length: {}\r\nConnection: keep-alive\r\n\r\n", res.body.len())),
        }
        let stream = conn.get_mut();
        stream.write_all(&head_bytes(&head))?;
        if req.method != "HEAD" && !matches!(res.status, 204 | 304) {
            if mode == Framing::Chunked {
                trickle.write(&res.body, &mut Chunked(stream), thread::sleep)?;
                stream.write_all(b"0\r\n\r\n")?;
            } else {
                trickle.write(&res.body, stream, thread::sleep)?;
            }
        }
        if matches!(mode, Framing::Chunked | Framing::Close) {
            stream.shutdown(Shutdown::Write)?;
            return Ok(());
        }
    }
}

/// A head as its bytes on the wire: a `char` up to U+00FF is its byte, as received; a wider
/// one (a handler's own text) goes out as UTF-8.
fn head_bytes(head: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(head.len());
    for c in head.chars() {
        match u8::try_from(c) {
            Ok(b) => bytes.push(b),
            Err(_) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    bytes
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
        // Field values are bytes, one `char` each.
        let text: String = text.iter().map(|&b| char::from(b)).collect();
        if first.is_none() {
            first = Some(text);
        } else if text.is_empty() {
            return Ok(first.map(|f| (f, headers)));
        } else {
            if headers.len() == limits.max_headers {
                return Err(NetError::HeadersTooLarge);
            }
            let (k, v) = text.split_once(':').ok_or(NetError::InvalidHttp("header"))?;
            // As wptserve: whitespace after a value is the value's.
            headers.push((k.trim().into(), v.trim_start_matches([' ', '\t']).into()));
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

/// Fetches from one [`CtsServer`]'s origins (and nothing else), reusing idle keep-alive
/// connections.
#[derive(Clone)]
pub struct CtsTransport {
    site: Arc<Site>,
    pool: Arc<Mutex<Pool>>,
    tcp: bool,
    /// Set once a page's traffic depends on the wall clock (a CORS grant, a cached response, a
    /// WebSocket, whose handlers pace what they send and answer);
    /// shared by its fetch workers, independent of other sessions on the same server.
    wall_clock: Arc<AtomicBool>,
}

impl CtsTransport {
    pub(crate) fn reset_wall_clock(&self) {
        self.wall_clock.store(false, Ordering::Relaxed);
    }

    /// True once the net stack measures something against the wall clock for this page.
    pub(crate) fn needs_wall_clock(&self) -> bool {
        self.wall_clock.load(Ordering::Relaxed)
    }

    pub(crate) fn page_origin(&self, path: &str) -> String {
        self.site.page_origin(path)
    }

    /// `url`'s `host:port`, when it is one of the server's origins.
    fn authority(&self, url: &Url, scheme: &str) -> Option<String> {
        let host = match url.host()? {
            Host::Domain(d) => d.to_ascii_lowercase(),
            Host::Ipv4(ip) if *ip == Ipv4Addr::LOCALHOST => ALT_HOST.to_owned(),
            _ => return None,
        };
        let port = url.effective_port()?;
        let ours = served_host(&host) && scheme_of(self.site.port, port) == Some(scheme);
        ours.then(|| format!("{host}:{port}"))
    }

    /// An exchange whose answer is the server's own bytes, read by the net stack's HTTP/1 parser
    /// on a connection of its own.
    fn raw_exchange(&self, authority: String, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let mut url = format!("http://{ALT_HOST}:{}{}", self.site.port, req.url.path());
        if let Some(query) = req.url.query() {
            url.push('?');
            url.push_str(query);
        }
        let framing = ["host", "connection", "content-length", "transfer-encoding", "upgrade", "trailer", "expect", "proxy-connection", "te", AUTHORITY];
        let mut headers: Headers = req.headers.iter().filter(|(k, _)| !framing.iter().any(|f| k.eq_ignore_ascii_case(f))).cloned().collect();
        headers.push((AUTHORITY.into(), authority.into()));
        let wire = RawHttpRequest { method: req.method.clone(), url: Url::parse(&url)?, headers, body: req.body.clone() };
        TcpTransport::default().round_trip(&wire, limits)
    }

    /// How many exchanges are waiting for the server.
    pub fn in_flight(&self) -> usize {
        self.site.in_flight.load(Ordering::Relaxed)
    }

    fn pool(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn exchange(&self, conn: &mut Connection, authority: &str, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let target = match req.url.query() {
            Some(q) => format!("{}?{q}", req.url.path()),
            None => req.url.path().to_owned(),
        };
        let mut head = format!("{} {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: keep-alive\r\n", req.method);
        for (k, v) in &req.headers {
            if !k.eq_ignore_ascii_case("host") && !k.eq_ignore_ascii_case("connection") && !k.eq_ignore_ascii_case("content-length")
                && !k.eq_ignore_ascii_case("transfer-encoding") && !v.contains(['\r', '\n']) {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        // As a browser: a request without a body names no length, except POST and PUT.
        if !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT") {
            head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
        }
        head.push_str("\r\n");
        let stream = conn.get_mut();
        stream.write_all(&head_bytes(&head))?;
        stream.write_all(&req.body)?;
        let (line, mut headers) = read_head(conn, limits)?.ok_or(NetError::InvalidHttp("connection closed"))?;
        // As the browser's own parser reads them.
        if headers.iter().any(|(_, v)| v.contains(['\0', '\r'])) {
            return Err(NetError::InvalidHttp("malformed field"));
        }
        headers.iter_mut().for_each(|(_, v)| *v = v.trim_end_matches([' ', '\t']).into());
        let mut parts = line.splitn(3, ' ');
        let status = parts.nth(1).and_then(|s| s.parse().ok()).ok_or(NetError::InvalidHttp("status"))?;
        let status_text = Some(parts.next().unwrap_or_default().to_owned());
        if status == DROP {
            return Err(NetError::InvalidHttp(DROPPED));
        }
        // An interim response is skipped, and the server writes no final one after it.
        if (100..200).contains(&status) && status != 101 {
            return Err(NetError::InvalidHttp("no response after an interim one"));
        }
        let body = if req.method == "HEAD" || matches!(status, 204 | 304) { Vec::new() } else { read_body(conn, &headers, limits)? };
        Ok(RawHttpResponse { status, status_text: status_text.map(Into::into), headers, body })
    }
}

/// Counts one exchange in [`CtsTransport::in_flight`] while it lives.
struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The WebSocket client writes the original Host and Origin itself. Map just the dial,
/// including synthetic secure origins, to the same loopback listener as HTTP.
impl WsTransport for CtsTransport {
    fn connect(&self, url: &Url, timeout: std::time::Duration) -> Result<Box<dyn WsStream>, WsError> {
        let scheme = match url.scheme() {
            "ws" => "http",
            "wss" => "https",
            _ => return Err(WsError::InvalidUrl("expected a WebSocket URL")),
        };
        if !self.tcp || !self.site.wptserve || self.authority(url, scheme).is_none() || self.pool().closed {
            return Err(WsError::InvalidUrl("outside the running WPT server"));
        }
        let local = Url::parse(&format!("ws://{ALT_HOST}:{}/", self.site.port)).unwrap();
        self.wall_clock.store(true, Ordering::Relaxed);
        let stream = SocketWsTransport.connect(&local, timeout)?;
        // What ALPN settles on a real `wss://` connection.
        Ok(if url.port() == Some(h2_port(self.site.port)) { Box::new(Http2Stream(stream)) } else { stream })
    }
}

/// A connection to the server's HTTP/2 port, where a WebSocket opens with an extended CONNECT.
struct Http2Stream(Box<dyn WsStream>);

impl Read for Http2Stream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> { self.0.read(out) }
}

impl Write for Http2Stream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> { self.0.write(data) }
    fn flush(&mut self) -> io::Result<()> { self.0.flush() }
}

impl WsStream for Http2Stream {
    fn is_http2(&self) -> bool { true }
    fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> { self.0.set_read_timeout(timeout) }
    fn shutdown(&mut self) { self.0.shutdown() }
}

/// The longest time limit of a page, in seconds.
const LONGEST_PAGE: u64 = 60;

/// True for a response that may go stale while the page runs: the HTTP cache ages it on the wall
/// clock. One that stays fresh for longer is the same on any clock.
fn goes_stale_in_page(req: &RawHttpRequest, res: &RawHttpResponse) -> bool {
    let values = |name: &'static str| res.headers.iter()
        .filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_ascii_lowercase());
    let runs_out = |directive: &str| {
        let (name, seconds) = directive.trim().split_once('=').unwrap_or_default();
        matches!(name, "max-age" | "stale-while-revalidate" | "stale-if-error")
            && seconds.trim_matches('"').parse().is_ok_and(|s| (1..=LONGEST_PAGE).contains(&s))
    };
    req.method == "GET"
        && !values("cache-control").any(|v| v.contains("no-store"))
        && (values("cache-control").any(|v| v.split(',').any(runs_out))
            || values("expires").next().is_some()
            || values("last-modified").next().is_some())
}

impl NetTransport for CtsTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let res = self.fetch(req, limits)?;
        if goes_stale_in_page(req, &res) {
            self.wall_clock.store(true, Ordering::Relaxed);
        }
        Ok(res)
    }
}

impl CtsTransport {
    fn fetch(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let Some(authority) = self.authority(&req.url, req.url.scheme()) else { return Err(NetError::NoMockRoute) };
        if self.pool().closed {
            return Err(NetError::NoMockRoute);
        }
        if req.body.len() > limits.max_body_bytes {
            return Err(NetError::InvalidHttp("request body too large"));
        }
        if req.method == "OPTIONS" && req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("access-control-request-method")) {
            self.wall_clock.store(true, Ordering::Relaxed);
        }
        self.site.in_flight.fetch_add(1, Ordering::Relaxed);
        let _counted = InFlight(&self.site.in_flight);
        let mode = if self.site.wptserve { framing(&req.url) } else { Framing::Length };
        if self.tcp && mode != Framing::Length {
            return self.raw_exchange(authority, req, limits);
        }
        if !self.tcp {
            let mut trickle = Trickle::for_cts();
            let mut res = self.site.respond(req, &mut trickle);
            if res.status == DROP {
                return Err(NetError::InvalidHttp(DROPPED));
            }
            if res.status == RAW {
                return Err(NetError::InvalidHttp("a raw response needs a socket"));
            }
            if !trickle.is_empty() {
                trickle.write(&res.body, &mut io::sink(), thread::sleep)?;
            }
            match mode {
                Framing::Chunked => res.headers.push(("Transfer-Encoding".into(), "chunked".into())),
                Framing::Close => res.headers.push(("Connection".into(), "close".into())),
                _ => res.headers.push(("Content-Length".into(), format_args!("{}", res.body.len()).into())),
            }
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
            match self.exchange(&mut conn, &authority, req, limits) {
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
    use makepad_web_net::is_potentially_trustworthy;

    #[test]
    fn serves_virtual_files_over_loopback_with_prelude_and_guards() {
        let mut files = VirtualFiles::new();
        files.insert("a/page.html".into(), (b"<!DOCTYPE html><html><HEAD><title>t</title></head></html>".to_vec(), content_type("a/page.html").into()));
        files.insert("a/x.sub.js".into(), (b"var h='{{host}}:{{ports[http][0]}}', u='{{unknown}}';".to_vec(), content_type("x.js").into()));
        files.insert("a/o.sub.js".into(), (b"{{location[host]}} {{hosts[alt][]}} {{domains[]}} {{domains[www]}}".to_vec(), content_type("o.js").into()));
        files.insert("a/x.sub.js.headers".into(), (b"Cross-Origin-Opener-Policy: same-origin\n".to_vec(), String::new()));
        let server = CtsServer::start(CtsServeConfig { files, html_prelude: Some("<script>1</script>".into()), wptserve: true, ..Default::default() }).unwrap();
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
        let origins = transport.round_trip(&RawHttpRequest { url: Url::parse(&format!("{}/a/o.sub.js", server.alt_origin())).unwrap(), ..alt.clone() }, &NetLimits::default()).unwrap();
        assert_eq!(String::from_utf8(origins.body).unwrap(), format!("127.0.0.1:{port} 127.0.0.1 localhost www.localhost"));
        let other_ip = RawHttpRequest { url: Url::parse(&format!("http://127.0.0.2:{port}/a/page.html")).unwrap(), ..alt };
        assert!(matches!(transport.round_trip(&other_ip, &NetLimits::default()), Err(NetError::NoMockRoute)), "only the server's origins are reachable");
        assert_eq!(content_type("x.WASM"), "application/wasm");
        assert_eq!(percent_encode_query("webgpu:a,b:*;x=\"1 2\"&"), "webgpu:a,b:*;x=%221%202%22%26");
        drop(server);
        assert!(get("a/page.html").is_err(), "a dropped server answers nothing");
    }

    #[test]
    fn wptserve_templates_header_files_pipes_and_xhtml() {
        let mut files = VirtualFiles::new();
        let mut add = |path: &str, body: &str| {
            files.insert(path.into(), (body.as_bytes().to_vec(), content_type(path).into()));
        };
        add("__dir__.headers", "X-Root: root\nX-Level: root\nX-File: root");
        add("a/__dir__.headers", "X-Level: a");
        add("a/b/t.sub.html", "{{uuid()}} {{uuid()}} {{GET[foo]}} {{ports[http][0]}} {{ports[ws][0]}} {{location[port]}} {{headers[X-Ask]}}");
        add("a/b/t.sub.html.headers", "X-File: file\nContent-Type: text/plain\nCache-Control: max-age=3600");
        add("a/plain.txt", "{{GET[foo]}}0123");
        add("a/bound.sub.txt", "{{$id:uuid()}} {{$id}} {{$other}}");
        add("a/plain.txt.sub.headers", "X-Echo: {{GET[foo]}}");
        add("a/x.xhtml", "<html><div/></html>");
        let server = CtsServer::start(CtsServeConfig { files, wptserve: true, ..Default::default() }).unwrap();
        let (transport, port) = (server.transport(), server.port());
        let get = |method: &str, path: &str, headers: &[(&str, &str)]| {
            let headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            let req = RawHttpRequest { method: method.into(), url: Url::parse(&server.url(path)).unwrap(), headers, body: Vec::new() };
            transport.round_trip(&req, &NetLimits::default()).unwrap()
        };
        fn all<'a>(res: &'a RawHttpResponse, name: &str) -> Vec<&'a str> {
            res.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
        }

        let page = get("GET", "a/b/t.sub.html?foo=bar", &[("X-Ask", "asked")]);
        let body = String::from_utf8(page.body.clone()).unwrap();
        let words: Vec<&str> = body.split(' ').collect();
        assert_eq!(words[2..], [String::from("bar"), port.to_string(), port.to_string(), port.to_string(), "asked".into()]);
        assert!(words[..2].iter().all(|u| u.len() == 36 && u.as_bytes()[14] == b'4' && u.matches('-').count() == 4), "{body}");
        assert_ne!(words[0], words[1], "each {{{{uuid()}}}} is fresh");
        for (name, value) in [("X-Root", "root"), ("X-Level", "a"), ("X-File", "file"), ("Content-Type", "text/plain"), ("Cache-Control", "max-age=3600")] {
            assert_eq!(all(&page, name), [value], "{name}: nearer header files replace farther ones");
        }

        let bound = String::from_utf8(get("GET", "a/bound.sub.txt", &[]).body).unwrap();
        let words: Vec<&str> = bound.split(' ').collect();
        assert!(words[0].len() == 36 && words[0] == words[1] && words[2] == "{{$other}}", "{bound}");

        let piped = get("GET", "a/plain.txt?foo=q&pipe=status(201)|header(X-Test,ok)|header(X-Level,%20pipe)|sub|slice(0,-2)|trickle(2:d0.01:r2)", &[]);
        assert_eq!((piped.status, piped.body.as_slice()), (201, b"q01".as_slice()));
        assert_eq!((all(&piped, "X-Test"), all(&piped, "X-Level"), all(&piped, "X-Echo")), (vec!["ok"], vec!["pipe"], vec!["q"]));
        assert_eq!(all(&piped, "Cache-Control"), ["no-store"]);
        let appended = get("GET", "a/plain.txt?pipe=header(X-Two,a,True)|header(X-Two,b,True)", &[]);
        assert_eq!(all(&appended, "X-Two"), ["a", "b"], "the third argument appends");
        // Pipes cannot break the framing of the pooled connection.
        let framed = get("GET", "a/plain.txt?pipe=header(Content-Length,1)|header(X-Split,a%0D%0AX-Injected:b)|status(304)", &[]);
        assert_eq!((framed.status, framed.body.len(), all(&framed, "X-Split").len(), all(&framed, "X-Injected").len()), (304, 0, 0, 0));
        assert!(!transport.needs_wall_clock());
        let preflight = get("OPTIONS", "a/plain.txt?pipe=status(200)|header(Access-Control-Allow-Origin,*)", &[("Access-Control-Request-Method", "PUT")]);
        assert!(transport.needs_wall_clock());
        assert!(!server.transport().needs_wall_clock());
        transport.reset_wall_clock();
        assert!(!transport.needs_wall_clock());
        get("GET", "a/plain.txt?pipe=header(Cache-Control,max-age=60)", &[]);
        assert!(transport.needs_wall_clock(), "a cached response is aged on the wall clock");
        transport.reset_wall_clock();
        get("GET", "a/plain.txt?pipe=header(Cache-Control,max-age=3600)", &[]);
        assert!(!transport.needs_wall_clock(), "one that outlives the page is fresh on any clock");
        assert_eq!((preflight.status, all(&preflight, "Access-Control-Allow-Origin"), preflight.body.len()), (204, vec!["*"], 0));
        assert_eq!(get("GET", "a/missing.txt?pipe=status(200)", &[]).status, 404);

        let document = get("GET", "a/x.xhtml", &[("Sec-Fetch-Dest", "document")]);
        assert_eq!(document.body, b"<html><div/></html>", "the runtime has the XML parser");
        assert_eq!(all(&document, "Content-Type"), ["application/xhtml+xml"]);
        assert_eq!(inject_prelude(b"<!doctype html><meta charset=\"latin2\"><p>", "<i>"), b"<!doctype html><meta charset=\"latin2\"><i><p>");
    }

    #[test]
    fn origins_raw_responses_and_tokens() {
        let mut files = VirtualFiles::new();
        let mut add = |path: &str, body: &str| {
            files.insert(path.into(), (body.as_bytes().to_vec(), content_type(path).into()));
        };
        add("a/who.sub.txt", "{{location[host]}}");
        add("a/t.https.window.html", "<!doctype html>");
        add("a/t.https.window.js.sub.headers", "Origin-Agent-Cluster: {{GET[cluster]}}");
        add("a/spaces.sub.txt", "{{ports[http-local][0]}} {{ports[http-public][0]}} {{ports[https-local][0]}} {{ports[https-public][0]}}");
        add("a/names.sub.txt", "{{domains[www]}} {{domains[élève]}} {{hosts[alt][www2]}} {{domains[nonexistent]}} {{ports[http][1]}}");
        add("a/raw.asis", "HTTP/1.1 280 HELLO\r\nX-Twice: 1\r\nX-Twice: 2\r\n\r\nraw body");
        add("a/bad.asis", "nonsense\r\n\r\n");
        add("a/host.sub.asis", "HTTP/1.1 200 OK\r\nX-Host: {{location[host]}}\r\n\r\n");
        add("common/utils.js", "function token() { return 'fixed'; }");
        add("fetch/content-length/resources/content-length.py", "");
        let server = CtsServer::start(CtsServeConfig { files, wptserve: true, ..Default::default() }).unwrap();
        let (transport, port, second) = (server.transport(), server.port(), second_port(server.port()));
        let get = |url: String| {
            let req = RawHttpRequest { method: "GET".into(), url: Url::parse(&url).unwrap(), headers: Vec::new(), body: Vec::new() };
            transport.round_trip(&req, &NetLimits::default())
        };
        let text = |url: String| String::from_utf8(get(url).unwrap().body).unwrap();

        for origin in [format!("www1.localhost:{port}"), format!("www2.www.localhost:{port}"), format!("localhost:{second}"),
            format!("127.0.0.1:{second}"), format!("not-web-platform.test:{port}"), format!("www.not-web-platform.test:{second}"),
            format!("web-platform.test:{port}"), format!("www1.web-platform.test:{second}")] {
            assert_eq!(text(format!("http://{origin}/a/who.sub.txt")), origin);
        }
        // The `https://` origins have their own ports, and only those.
        let [tls, _] = https_ports(port);
        assert_eq!(text(format!("https://www1.web-platform.test:{tls}/a/who.sub.txt")), format!("www1.web-platform.test:{tls}"));
        assert_eq!(text(format!("https://web-platform.test.:{tls}/a/who.sub.txt")), format!("web-platform.test.:{tls}"));
        assert!(matches!(get(format!("https://localhost:{port}/a/who.sub.txt")), Err(NetError::NoMockRoute)));
        let spaces = space_ports(port);
        assert_eq!(text(server.url("a/spaces.sub.txt")), spaces.map(|p| p.to_string()).join(" "));
        for (port, scheme) in spaces.into_iter().zip(["http", "http", "https", "https"]) {
            assert_eq!(text(format!("{scheme}://web-platform.test:{port}/a/who.sub.txt")), format!("web-platform.test:{port}"));
        }
        assert_eq!(text(server.url("a/names.sub.txt")),
            format!("www.localhost xn--lve-6lad.localhost www2.not-web-platform.test nonexistent.localhost {second}"));
        // A page that is not `.https.` is not a secure context, and its templates name upstream's hosts.
        let plain = server.page_origin("a/names.sub.txt?x=.https.");
        assert_eq!(plain, format!("http://web-platform.test:{port}"));
        let secure = server.page_origin("a/t.https.html");
        assert_eq!(secure, format!("https://web-platform.test:{tls}"));
        assert_eq!(transport.page_origin("a/t.serviceworker.html"), secure);
        let wrapper = get(format!("{secure}/a/t.https.window.html?cluster=%3F0")).unwrap();
        assert!(wrapper.headers.iter().any(|(k, v)| k == "Origin-Agent-Cluster" && v == "?0"));
        assert!(is_potentially_trustworthy(&Url::parse(&secure).unwrap()));
        assert_eq!(text(format!("{secure}/a/who.sub.txt")), format!("web-platform.test:{tls}"));
        assert!(!is_potentially_trustworthy(&Url::parse(&plain).unwrap()));
        assert_eq!(text(format!("{plain}/a/names.sub.txt")),
            format!("www.web-platform.test xn--lve-6lad.web-platform.test www2.not-web-platform.test nonexistent.web-platform.test {second}"));
        for url in [format!("http://nonexistent.localhost:{port}/a/who.sub.txt"), format!("http://www.example.com:{port}/a/who.sub.txt"),
            format!("http://localhost:{tls}/a/who.sub.txt")] {
            assert!(matches!(get(url), Err(NetError::NoMockRoute)));
        }

        // Status line, fields and body as the file has them, on any origin.
        for _ in 0..2 {
            let res = get(server.url("a/raw.asis")).unwrap();
            assert_eq!((res.status, res.body.as_slice()), (280, b"raw body".as_slice()));
            assert_eq!(res.headers.iter().filter(|(k, _)| k == "X-Twice").count(), 2);
        }
        assert!(get(server.url("a/bad.asis")).is_err(), "the net parser rejects it");
        let res = get(format!("http://www1.localhost:{second}/a/host.sub.asis")).unwrap();
        assert_eq!(res.headers, [("X-Host".into(), format_args!("www1.localhost:{second}").into())]);
        let res = get(server.url("fetch/content-length/resources/content-length.py?length=Content-Length:%204")).unwrap();
        assert_eq!(res.body, b"Fact");

        let (first, next) = (text(server.url("common/utils.js")), text(server.url("common/utils.js")));
        assert!(first.starts_with("function token() { return 'fixed'; }\n;(function") && first.contains("self.token = function"));
        assert!(!first.contains("SEED") && first != next, "each load counts from its own seed");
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
