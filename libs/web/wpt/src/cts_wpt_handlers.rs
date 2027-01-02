#![forbid(unsafe_code)]

//! The WPT server's request handlers. No Python runs: a handler is picked by its path in
//! the checkout and answers from the request, the served files and a per-server [`Stash`].
//!
//! Differences from the WPT server: delays are shortened (at most [`MAX_PAUSE`]), a response is
//! delivered whole to the runtime even when writes are paced, reason phrases are sent only by the handlers that
//! write their own status line, and a script without a handler here answers 500. A reply with
//! status [`DROP`] closes the connection without a response; one with status [`RAW`] is its body,
//! written to the wire as it is before the connection closes.

use crate::http_pipes::{Trickle, MAX_PAUSE};
use crate::runner::{parse_json, Json};
use makepad_web_net::{Headers, RawHttpRequest, RawHttpResponse};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

mod client_hints;
mod cookies;
mod cors;
mod fetch;
mod h2_tunnel;
mod security;
mod timing;
pub(crate) mod websocket;
mod workers;

/// The status of a reply that is a network error.
pub(crate) const DROP: u16 = 0;
/// The status of a reply whose body is the whole response, status line included.
pub(crate) const RAW: u16 = 1;

/// The handlers that answer [`RAW`]; the client has to know before it reads.
pub(crate) fn writes_raw(path: &str) -> bool {
    matches!(path, "cors/resources/expose-headers.py" | "fetch/content-length/resources/content-length.py" | "fetch/h1-parsing/resources/status-code.py"
        | "fetch/h1-parsing/resources/message.py" | "fetch/h1-parsing/resources/script-with-0x00-in-header.py"
        | "fetch/h1-parsing/resources/document-with-0x00-in-header.py" | "fetch/nosniff/resources/nosniff.py"
        | "resource-timing/resources/resource-timing-content-length.py" | "resource-timing/resources/header-delay.py"
        | "resource-timing/resources/header-delay.h2.py" | "resource-timing/SyntheticResponse.py")
}

const SCRIPT_ELEMENT: &str = "html/semantics/scripting-1/the-script-element";

/// What handlers keep between requests.
#[derive(Clone)]
enum Stored {
    Bytes(Vec<u8>),
    Count(u64),
    ClientHints { count: u64, fields: Headers },
    Redirect { count: u64, preflight: bool },
    Preflight(Preflight),
    CustomResponse(CustomResponse),
    Queue(Vec<Vec<u8>>),
}

#[derive(Clone, Default)]
struct Preflight {
    preflight: bool,
    /// Unset until a preflight is asked to record it; then what that preflight carried, if anything.
    control_request_headers: Option<Option<String>>,
    referrer: String,
    user_agent: String,
    options_count: u64,
    fail_next: bool,
}

#[derive(Clone)]
struct CustomResponse {
    network_error: bool,
    run_count: u64,
    status: u16,
    content_type: String,
}

/// The WPT server's stash: values under a path scope and a key, removed when taken.
#[derive(Default)]
pub(crate) struct Stash(Mutex<HashMap<(String, Vec<u8>), Stored>>);

type Pairs = Vec<(Vec<u8>, Vec<u8>)>;

fn form_decode(s: &[u8]) -> Vec<u8> {
    let hex = |c: &u8| char::from(*c).to_digit(16);
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let escaped = (s[i] == b'%').then(|| Some(hex(s.get(i + 1)?)? * 16 + hex(s.get(i + 2)?)?)).flatten();
        match escaped {
            Some(byte) => {
                out.push(byte as u8);
                i += 3;
            }
            None => {
                out.push(if s[i] == b'+' { b' ' } else { s[i] });
                i += 1;
            }
        }
    }
    out
}

fn pairs(s: &[u8]) -> Pairs {
    s.split(|&c| c == b'&').filter(|p| !p.is_empty()).map(|pair| {
        let at = pair.iter().position(|&c| c == b'=').unwrap_or(pair.len());
        (form_decode(&pair[..at]), form_decode(pair.get(at + 1..).unwrap_or_default()))
    }).collect()
}

/// `application/x-www-form-urlencoded`, as Python's `urlencode` writes it.
fn form_encode(s: &str, out: &mut String) {
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            _ if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

fn base64(text: &str) -> Vec<u8> {
    let (mut acc, mut bits, mut out) = (0u32, 0, Vec::new());
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' '..='~' => out.push(c),
            _ => c.encode_utf16(&mut [0; 2]).iter().for_each(|u| out.push_str(&format!("\\u{u:04x}"))),
        }
    }
    out.push('"');
    out
}

/// A JSON array of items that are JSON already.
fn json_array(items: &[Vec<u8>]) -> String {
    format!("[{}]", items.iter().map(|s| String::from_utf8_lossy(s)).collect::<Vec<_>>().join(", "))
}

fn delay(milliseconds: f64) -> Duration {
    Duration::from_secs_f64((milliseconds.max(0.0) / 1000.0).min(MAX_PAUSE.as_secs_f64()))
}

fn pause(milliseconds: f64) {
    if milliseconds > 0.0 {
        std::thread::sleep(delay(milliseconds));
    }
}

/// The response under construction.
struct Reply {
    status: u16,
    /// A reason phrase of the handler's own; `None` is the server's for the status.
    reason: Option<String>,
    headers: Headers,
    body: Vec<u8>,
}

impl Reply {
    fn set(&mut self, name: &str, value: impl AsRef<str>) {
        crate::http_sub::set(&mut self.headers, name, value.as_ref());
    }

    fn add(&mut self, name: &str, value: impl AsRef<str>) {
        self.headers.push((name.into(), value.as_ref().into()));
    }

    fn typed(&mut self, content_type: &str, body: impl Into<Vec<u8>>) {
        self.set("Content-Type", content_type);
        self.body = body.into();
    }

    fn fail(&mut self, status: u16, why: &str) {
        self.status = status;
        self.typed("text/plain", why);
    }
}

/// One request to a handler.
struct Py<'a> {
    req: &'a RawHttpRequest,
    path: &'a str,
    query: Pairs,
    stash: &'a Stash,
    read: &'a dyn Fn(&str) -> Option<Vec<u8>>,
}

impl Py<'_> {
    fn get(&self, key: &str) -> Option<&[u8]> {
        self.query.iter().find(|(k, _)| k == key.as_bytes()).map(|(_, v)| v.as_slice())
    }

    fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn text(&self, key: &str) -> Option<String> {
        self.get(key).map(|v| String::from_utf8_lossy(v).into_owned())
    }

    /// `key` as wptserve writes it into a header: one character per byte.
    fn bytes_text(&self, key: &str) -> Option<String> {
        self.get(key).map(|v| v.iter().map(|&c| char::from(c)).collect())
    }

    fn number<T: std::str::FromStr>(&self, key: &str) -> Option<T> {
        self.text(key)?.trim().parse().ok()
    }

    fn status(&self, key: &str, default: u16) -> u16 {
        self.number(key).filter(|s| (100..=599).contains(s)).unwrap_or(default)
    }

    /// The first field of this name in a form body, URL encoded or multipart.
    fn form(&self, key: &str) -> Option<Vec<u8>> {
        form_fields(&self.header_or("content-type", ""), &self.req.body).into_iter().find(|(k, ..)| k == key.as_bytes()).map(|(_, v, _)| v)
    }

    /// Every field of this name, joined as the WPT server joins them.
    fn header(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self.req.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    fn header_or(&self, name: &str, default: &str) -> String {
        self.header(name).unwrap_or_else(|| default.into())
    }

    /// wptserve exposes lowercase field names and a list for repeated fields.
    fn header_fields(&self) -> Vec<String> {
        let mut fields = std::collections::BTreeMap::new();
        for (key, value) in &self.req.headers {
            fields.entry(key.to_ascii_lowercase()).or_insert_with(Vec::new).push(json_string(value));
        }
        fields.into_iter().map(|(key, values)| {
            let value = if values.len() == 1 { values.concat() } else { format!("[{}]", values.join(", ")) };
            format!("{}: {value}", json_string(&key))
        }).collect()
    }

    fn cookies(&self) -> Vec<(String, String)> {
        self.header("cookie").map_or_else(Vec::new, |all| {
            all.split([';', ',']).filter_map(|pair| pair.trim().split_once('=')).map(|(k, v)| (k.into(), v.into())).collect()
        })
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.cookies().into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    /// `Authorization: Basic` as user and password.
    fn auth(&self) -> Option<(String, String)> {
        let header = self.header("authorization")?;
        let (scheme, token) = header.split_once(' ')?;
        let decoded = base64(token);
        let (user, password) = std::str::from_utf8(&decoded).ok()?.split_once(':')?;
        scheme.eq_ignore_ascii_case("basic").then(|| (user.into(), password.into()))
    }

    fn method(&self) -> &str {
        &self.req.method
    }

    fn dir_scope(&self) -> String {
        format!("{}/", self.url_path().rsplit_once('/').map_or("", |(d, _)| d))
    }

    fn url_path(&self) -> String {
        format!("/{}", self.path)
    }

    fn take_at(&self, scope: String, key: &[u8]) -> Option<Stored> {
        self.stash.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&(scope, key.to_vec()))
    }

    fn put_at(&self, scope: String, key: &[u8], value: Stored) {
        self.stash.0.lock().unwrap_or_else(|e| e.into_inner()).insert((scope, key.to_vec()), value);
    }

    /// Takes from this handler's own scope (its URL path).
    fn take(&self, key: &[u8]) -> Option<Stored> {
        self.take_at(self.url_path(), key)
    }

    fn put(&self, key: &[u8], value: Stored) {
        self.put_at(self.url_path(), key, value);
    }

    /// Appends to the list under `key`, as one step.
    fn push(&self, key: &[u8], item: Vec<u8>) {
        let mut stash = self.stash.0.lock().unwrap_or_else(|e| e.into_inner());
        let slot = stash.entry((self.url_path(), key.to_vec())).or_insert_with(|| Stored::Queue(Vec::new()));
        if let Stored::Queue(queue) = slot {
            queue.push(item);
        }
    }

    fn take_queue(&self, key: &[u8]) -> Option<Vec<Vec<u8>>> {
        match self.take(key) {
            Some(Stored::Queue(q)) => Some(q),
            _ => None,
        }
    }

    fn take_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        match self.take(key) {
            Some(Stored::Bytes(b)) if !b.is_empty() => Some(b),
            _ => None,
        }
    }

    /// Adds one to the counter under `key` and returns what it was before.
    fn count(&self, key: &[u8]) -> u64 {
        let mut stash = self.stash.0.lock().unwrap_or_else(|e| e.into_inner());
        let slot = stash.entry((self.url_path(), key.to_vec())).or_insert(Stored::Count(0));
        let before = if let Stored::Count(n) = slot { *n } else { 0 };
        *slot = Stored::Count(before + 1);
        before
    }

    fn counted(&self, key: &[u8]) -> u64 {
        match self.stash.0.lock().unwrap_or_else(|e| e.into_inner()).get(&(self.url_path(), key.to_vec())) {
            Some(Stored::Count(n)) => *n,
            _ => 0,
        }
    }

    fn asset(&self, r: &mut Reply, content_type: &str, path: &str) {
        match (self.read)(path) {
            Some(bytes) => r.typed(content_type, bytes),
            None => r.fail(404, "no such file"),
        }
    }
}

/// The answer of the handler at `path` (which the caller found among the served files).
pub(crate) fn handle(stash: &Stash, req: &RawHttpRequest, path: &str, https_port: u16, read: &dyn Fn(&str) -> Option<Vec<u8>>, trickle: &mut Trickle) -> RawHttpResponse {
    let py = Py { req, path, query: pairs(req.url.query().unwrap_or("").as_bytes()), stash, read };
    let mut r = Reply { status: 200, reason: None, headers: Vec::new(), body: Vec::new() };
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let known = match dir {
        "encoding/resources" => charset(&py, name, &mut r),
        "url/resources" if name == "percent-encoding.py" => {
            percent_encoding(&py, &mut r);
            true
        }
        "cookies/domain/support" | "cookies/resources" | "cookiestore/resources" | "cookies/path/resources" | "cookies/partitioned-cookies/resources" => cookies::handle(&py, &mut r),
        "element-timing/resources" | "resource-timing" | "resource-timing/resources" | "navigation-timing/resources" => timing::handle(&py, &mut r, trickle),
        "cors/resources" => cors::handle(&py, name, &mut r),
        _ if dir.starts_with("client-hints/") => client_hints::handle(&py, &mut r),
        "common/security-features/scope" => security::scope(&py, name, &mut r),
        "common/security-features/subresource" if name != "referrer.py" => security::subresource(&py, name, https_port, &mut r),
        "common" => common(&py, name, &mut r),
        "common/dispatcher" if name == "dispatcher.py" => dispatcher(&py, &mut r),
        "fetch/api/resources" | "xhr/resources" if name == "trickle.py" => {
            if dir == "xhr/resources" || !py.has("notype") {
                r.set("Content-Type", "text/plain");
            }
            const CHUNK: &[u8] = b"TEST_TRICKLE\n";
            let interval = delay(py.number("ms").unwrap_or(500.0));
            let count: usize = py.number("count").unwrap_or(50).min(1 << 20);
            trickle.before_headers(interval);
            trickle.fixed_chunks(interval, CHUNK.len());
            r.body = CHUNK.repeat(count);
            true
        }
        "fetch/compression-dictionary/resources" | "fetch/local-network-access/resources" | "fetch/fetch-later/resources" | "beacon/resources" => {
            fetch::handle(&py, name, &mut r, trickle)
        }
        _ if dir.starts_with("workers/") || dir.starts_with("service-workers/") => workers::handle(&py, dir, name, &mut r) || other(&py, &mut r),
        "fetch/api/resources" => fetch_api(&py, name, &mut r),
        "fetch/api/resources/stored-credentials" if matches!(name, "authentication.py" | "dump-authorization-header.py") => {
            fetch_api(&py, name, &mut r)
        }
        "fetch/api/request/resources" if name == "cache.py" => {
            request_cache(&py, &mut r);
            true
        }
        "dom/nodes" if name == "encoding.py" => encoding(&py, &mut r),
        "fetch/http-cache/resources" if name == "http-cache.py" => http_cache(&py, &mut r),
        "fetch/redirect-navigate" if name == "302-found-post-handler.py" => {
            if py.method() == "POST" {
                r.status = 302;
                r.set("Location", py.req.url.to_string());
            } else {
                r.typed("text/plain", if py.method() == "GET" { "OK" } else { "FAIL" });
            }
            true
        }
        "xhr/resources" => xhr(&py, name, &mut r, trickle),
        "fetch/range/resources" if name == "stash-take.py" => {
            let value = match py.take_at("/fetch/range/".into(), py.get("key").unwrap_or_default()) {
                Some(Stored::Bytes(b)) => json_string(&String::from_utf8_lossy(&b)),
                _ => "null".into(),
            };
            r.typed("application/json", value);
            true
        }
        _ if dir.starts_with("html/browsers/") => browsers(&py, name, &mut r),
        _ if dir.starts_with(SCRIPT_ELEMENT) => {
            script_element(&py, path.strip_prefix(SCRIPT_ELEMENT).unwrap_or_default().trim_start_matches('/'), &mut r)
        }
        _ => other(&py, &mut r) || fetch_resources(&py, &mut r) || fetch::handle(&py, name, &mut r, trickle) || auth(&py, dir, name, &mut r),
    };
    if !known {
        r = Reply { status: 500, reason: None, headers: Vec::new(), body: Vec::new() };
        r.typed("text/plain", format!("cts-web: no handler for {path}"));
    }
    let mut out = RawHttpResponse::new(r.status, r.body);
    out.headers = r.headers;
    out.status_text = r.reason.map(Into::into);
    out
}

fn charset(py: &Py, name: &str, r: &mut Reply) -> bool {
    match name {
        "json-charset.py" => {
            let mut mime = py.bytes_text("type").unwrap_or_else(|| "application/json".into());
            if let Some(label) = py.bytes_text("charset") {
                mime.push_str(&format!(";charset={label}"));
            }
            r.set("X-Content-Type-Options", "nosniff");
            r.typed(&mime, r#"{"text":"☃é"}"#);
        }
        "single-byte-raw.py" | "text-plain-charset.py" | "text-html-meta-charset.py" => {
            let Some(label) = py.bytes_text("label") else {
                r.fail(500, "no label");
                return true;
            };
            if name == "text-html-meta-charset.py" {
                let mut body = b"<meta charset=\"".to_vec();
                body.extend_from_slice(py.get("label").unwrap_or_default());
                body.extend_from_slice(b"\">hello encoding");
                r.typed("text/html", body);
            } else {
                r.set("Content-Type", format!("text/plain;charset={label}"));
                r.body = if name == "single-byte-raw.py" { (0..255).collect() } else { b"hello encoding".to_vec() };
            }
        }
        _ => return false,
    }
    true
}

/// Numeric references leave both charset decoding and URL serialization to the browser.
fn percent_encoding(py: &Py, r: &mut Reply) {
    use std::fmt::Write;
    let (Some(value), Some(label)) = (py.text("value"), py.bytes_text("encoding")) else {
        return r.fail(500, "missing value or encoding");
    };
    // Form decoding treats unescaped '+' in the base64 data as a space.
    let bytes = base64(&value.replace(' ', "+"));
    let Ok(input) = std::str::from_utf8(&bytes) else { return r.fail(500, "invalid UTF-8") };
    let mut refs = String::new();
    for c in input.chars() {
        write!(&mut refs, "&#x{:X};", c as u32).unwrap();
    }
    r.typed(&format!("text/html;charset={label}"),
        format!("<!doctype html>\n<a href=\"https://doesnotmatter.invalid/?{refs}#{refs}\">test</a>\n"));
}

fn redirect_to_location(py: &Py, r: &mut Reply) {
    r.status = py.status("status", 302);
    if let Some(location) = py.bytes_text("location") {
        r.set("Location", location);
    }
}

fn common(py: &Py, name: &str, r: &mut Reply) -> bool {
    match name {
        "redirect.py" => {
            redirect_to_location(py, r);
            if let (true, Some(origin)) = (py.has("enable-cors"), py.header("origin")) {
                r.set("Content-Type", "text/plain");
                r.set("Access-Control-Allow-Origin", origin);
                r.set("Access-Control-Allow-Credentials", "true");
            }
        }
        "redirect-opt-in.py" => {
            redirect_to_location(py, r);
            r.set("Timing-Allow-Origin", "*");
        }
        "slow-redirect.py" => {
            pause(py.number("delay").unwrap_or(2.0) * 1000.0);
            redirect_to_location(py, r);
        }
        "slow.py" => pause(py.number("delay").unwrap_or(2000.0)),
        "refresh.py" => {
            r.set("Refresh", format!("0; URL={}", py.text("location").unwrap_or_default()));
            r.typed("text/html", "");
        }
        "echo.py" => {
            r.set("X-XSS-Protection", "0");
            r.typed("text/html", py.get("content").unwrap_or_default());
        }
        "CustomCorsResponse.py" => {
            let json = |key| py.text(key).as_deref().and_then(parse_json);
            if let Some(Json::Obj(fields)) = json("headers") {
                for (k, v) in fields {
                    if let Json::Str(v) = v {
                        r.set(&k, v);
                    }
                }
            }
            r.status = py.status("status", 200);
            r.body = json("content").as_ref().and_then(Json::as_str).unwrap_or("/* CustomCorsResponse.py content */").into();
        }
        _ => return false,
    }
    true
}

/// The handlers under `html/browsers`.
fn browsers(py: &Py, name: &str, r: &mut Reply) -> bool {
    match name {
        "executor-window.py" => remote_executor_window(py, r),
        "slow.py" if py.path.contains("/back-forward-cache/") => {
            pause(py.number("delayBeforeHeader").unwrap_or(0.0));
            if py.has("cors") {
                r.set("Access-Control-Allow-Origin", "*");
            }
            pause(py.number("delayBeforeBody").unwrap_or(0.0));
            r.body = b"Body".to_vec();
        }
        "slow.py" => {
            pause(2000.0);
            r.typed("text/html", "");
        }
        "unset_context_name_stash.py" | "window-name-stash.py" => {
            let key = py.get("id").unwrap_or_default();
            if py.method() == "POST" {
                py.put(key, Stored::Bytes(py.get("value").unwrap_or_default().to_vec()));
                r.body = b"OK".to_vec();
            } else {
                r.body = match py.take(key) {
                    Some(Stored::Bytes(value)) => value,
                    _ => b"NONE".to_vec(),
                };
            }
        }
        "refresh-with-svg.py" => {
            r.set("Refresh", "0;./refreshed.txt");
            r.typed("image/svg+xml", "<svg version=\"1.1\" xmlns=\"http://www.w3.org/2000/svg\"><text y=\"14\" text-anchor=\"left\" >Not refreshed.</text></svg>\n");
        }
        "refresh.py" => {
            r.set("Refresh", "0;./refreshed.txt?\u{80}\u{ff}");
            r.typed("text/plain", "Not refreshed.\n");
        }
        "redirect.py" => {
            r.status = 302;
            r.set("Location", py.text("location").unwrap_or_default());
        }
        // Every other request for one `uuid` redirects to `location`.
        "no-cache-single-redirect.py" => {
            r.set("Cache-Control", "no-store");
            let uuid = py.get("uuid").unwrap_or_default();
            if py.take(uuid).is_some() {
                r.typed("text/html", "No redirect");
            } else {
                r.status = 302;
                r.set("Location", py.text("location").unwrap_or_default());
                py.put(uuid, Stored::Bytes(Vec::new()));
            }
        }
        "reload_post_1-1.py" => r.typed("text/html", r#"
        <script>
            onload = function() {opener.next()}
            document.write(Math.random());
        </script>
        <form method="POST" action="">
            <input type=hidden name=test value=test>
            <input type=submit>
        </form>
        <button onclick="location.reload()">Reload</button>
    "#),
        "send-oac-header.py" => origin_agent_cluster(py, r),
        _ => return false,
    }
    true
}

/// `remote-context-helper/resources/executor-window.py`: the page a remote context runs in.
fn remote_executor_window(py: &Py, r: &mut Reply) {
    let text = |s: &[u8]| String::from_utf8_lossy(s).into_owned();
    let escaped = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;");
    let scripts: String = py.query.iter().filter(|(k, v)| k == b"script" && !v.is_empty())
        .map(|(_, v)| format!("<script src='{}'></script>\n", escaped(&text(v)))).collect();
    // `</` cannot end the script element the values sit in.
    let literal = |s: &str| json_string(s).replace("</", "<\\/");
    let headers: String = py.req.headers.iter()
        .map(|(k, v)| format!("window.__requestHeaders.append({}, {});\n", literal(&k.to_ascii_lowercase()), literal(v))).collect();
    let start_on = py.text("startOn").filter(|v| !v.is_empty()).map_or_else(|| "null".into(), |v| literal(&v));
    r.status = py.status("status", 200);
    let body = format!(
        "\n<!DOCTYPE HTML>\n<base href=\"{base}\">\n<script src=\"/common/dispatcher/dispatcher.js\"></script>\n\
         <script src=\"./executor-common.js\"></script>\n<script src=\"./executor-window.js\"></script>\n\n{scripts}\n\
         <body>\n<script>\nwindow.__requestHeaders = new Headers();\n{headers}\nrequestExecutor({uuid}, {start_on});\n</script>\n",
        base = escaped(&py.req.url.to_string()),
        uuid = literal(&py.text("uuid").unwrap_or_default()),
    );
    r.typed("text/html", body);
}

/// `origin-keyed-agent-clusters/resources/send-oac-header.py`.
fn origin_agent_cluster(py: &Py, r: &mut Reply) {
    if py.has("redirect-first") {
        let mut query: Vec<String> = py.text("header").map(|h| format!("header={h}")).into_iter().collect();
        if py.has("send-loaded-message") {
            query.push("send-loaded-message".into());
        }
        r.status = 302;
        r.set("Location", format!("/{}?{}", py.path, query.join("&")));
        return;
    }
    if let Some(header) = py.text("header") {
        r.set("Origin-Agent-Cluster", header);
    }
    r.typed("text/html", r#"
    <!DOCTYPE html>
    <meta charset="utf-8">
    <title>Helper page for origin-keyed agent cluster tests</title>

    <body>
    <script type="module" src="send-header-page-script.mjs"></script>
    "#);
}

fn dispatcher(py: &Py, r: &mut Reply) -> bool {
    r.set("Access-Control-Allow-Credentials", "true");
    r.set("Access-Control-Allow-Methods", "OPTIONS, GET, POST");
    r.set("Access-Control-Allow-Headers", "Content-Type");
    r.set("Access-Control-Allow-Origin", py.header_or("origin", "*"));
    r.set("Cache-Control", if py.has("cacheable") { "max-age=31536000" } else { "no-cache, no-store, must-revalidate" });
    if py.method() == "OPTIONS" {
        return true;
    }
    let uuid = py.get("uuid").unwrap_or_default().to_vec();
    let mut stash = py.stash.0.lock().unwrap_or_else(|e| e.into_inner());
    let slot = stash.entry(("/common/dispatcher".into(), uuid)).or_insert_with(|| Stored::Queue(Vec::new()));
    let Stored::Queue(queue) = slot else { return true };
    if py.has("show-headers") {
        let fields: Vec<String> = py.req.headers.iter().map(|(k, v)| format!("{}: {}", json_string(k), json_string(v))).collect();
        queue.push(format!("{{{}}}", fields.join(", ")).into_bytes());
    } else if py.method() == "POST" {
        queue.push(py.req.body.clone());
        r.body = b"done".to_vec();
    } else if queue.is_empty() {
        r.body = b"not ready".to_vec();
    } else {
        r.body = queue.remove(0);
    }
    true
}

/// `status.py`, which `fetch/api` and `xhr` share.
fn status(py: &Py, r: &mut Reply) {
    r.status = py.number("code").unwrap_or(200);
    r.reason = Some(py.text("text").unwrap_or_else(|| "OMG".into()));
    r.set("X-Request-Method", py.method());
    r.typed(&py.text("type").unwrap_or_default(), py.get("content").unwrap_or_default());
}

/// `X-Request-*`: what the request said about its body.
fn echo_request(py: &Py, r: &mut Reply, names: &[&str]) {
    for name in names {
        r.set(&format!("X-Request-{name}"), py.header_or(name, "NO"));
    }
}

fn allow_cors(r: &mut Reply, expose: &str) {
    r.set("Access-Control-Allow-Origin", "*");
    r.set("Access-Control-Allow-Credentials", "true");
    r.set("Access-Control-Allow-Methods", "GET, POST, PUT, FOO");
    r.set("Access-Control-Allow-Headers", "x-test, x-foo");
    r.set("Access-Control-Expose-Headers", expose);
}

fn fetch_api(py: &Py, name: &str, r: &mut Reply) -> bool {
    match name {
        "status.py" => status(py, r),
        "echo-header-bytes.py" => {
            let lines: Vec<String> = py.text("headers").unwrap_or_default().split('|').map(|name| {
                // The server represents a wire byte as one character, including 0x80..=0xff.
                let hex: String = py.header_or(name, "").chars().map(|c| format!("{:02x}", c as u32)).collect();
                format!("{name}: {hex}")
            }).collect();
            r.typed("text/plain", lines.join("\n"));
        }
        "redirect.py" | "redirect.h2.py" => fetch_redirect(py, r),
        "preflight.py" => preflight(py, r),
        "inspect-headers.py" => {
            let names = py.text("headers").unwrap_or_default();
            let checked: Vec<&str> = names.split('|').filter(|_| py.has("headers")).collect();
            for name in &checked {
                if let Some(value) = py.header(name) {
                    r.set(&format!("x-request-{name}"), value);
                }
            }
            if py.has("cors") {
                r.set("Access-Control-Allow-Origin", py.header_or("origin", "*"));
                r.set("Access-Control-Allow-Credentials", "true");
                r.set("Access-Control-Allow-Methods", "GET, POST, HEAD");
                let exposed: Vec<String> = checked.iter().map(|n| format!("x-request-{n}")).collect();
                r.set("Access-Control-Expose-Headers", exposed.join(", "));
                let all = || py.req.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(", ");
                r.set("Access-Control-Allow-Headers", py.text("allow_headers").unwrap_or_else(all));
            }
            r.set("Content-Type", "text/plain");
        }
        "method.py" => {
            if py.has("cors") {
                allow_cors(r, "x-request-method");
            }
            r.set("x-request-method", py.method());
            echo_request(py, r, &["Content-Type", "Content-Length", "Content-Encoding", "Content-Language", "Content-Location"]);
            r.body = py.req.body.clone();
        }
        "echo-content.py" | "echo-content.h2.py" => {
            r.set("X-Request-Method", py.method());
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            r.typed("text/plain", py.req.body.clone());
        }
        "bad-chunk-encoding.py" => r.status = DROP,
        "stash-put.py" => {
            if py.method() == "OPTIONS" {
                r.set("Access-Control-Allow-Origin", "*");
                r.set("Access-Control-Allow-Methods", "*");
                r.set("Access-Control-Allow-Headers", "*");
                r.body = b"done".to_vec();
                return true;
            }
            if !py.has("disallow_cross_origin") {
                r.set("Access-Control-Allow-Origin", "*");
            } else if py.get("mode") != Some(b"no-cors") && py.text("frame_origin") != Some(py.req.url.origin().to_string()) {
                r.body = b"not stashing for cors request".to_vec();
                return true;
            }
            py.put_at(py.dir_scope(), py.get("key").unwrap_or_default(), Stored::Bytes(py.get("value").unwrap_or_default().to_vec()));
            r.body = b"done".to_vec();
        }
        "stash-take.py" => {
            r.set("Access-Control-Allow-Origin", "*");
            // The stored bytes are one character each, as the WPT server decodes them.
            let value = match py.take_at(py.dir_scope(), py.get("key").unwrap_or_default()) {
                Some(Stored::Bytes(b)) => json_string(&b.iter().map(|&c| char::from(c)).collect::<String>()),
                _ => "null".into(),
            };
            r.typed("application/json", value);
        }
        "clean-stash.py" => r.body = if py.take(py.get("token").unwrap_or_default()).is_some() { "1" } else { "0" }.into(),
        "authentication.py" => {
            if py.auth() == Some(("user".into(), "password".into())) {
                r.body = b"Authentication done".to_vec();
            } else {
                r.status = 401;
                r.set("WWW-Authenticate", format!("Basic realm=\"{}\"", py.text("realm").unwrap_or_else(|| "test".into())));
                r.body = b"Please login with credentials 'user' and 'password'".to_vec();
            }
        }
        "cache.py" => {
            if py.header("if-none-match").as_deref() == Some("\"123abc\"") {
                r.set("X-HTTP-STATUS", "304");
                r.status = 304;
            } else {
                r.set("ETag", "\"123abc\"");
                r.typed("text/plain", "lorem ipsum dolor sit amet");
            }
        }
        "redirect-empty-location.py" => {
            r.status = py.status("status", 302);
            r.set("Location", "");
        }
        "dump-authorization-header.py" => {
            r.set("Content-Type", "text/html");
            r.set("Cache-Control", "no-cache");
            let preflighted = py.header("access-control-request-headers").is_some_and(|h| h.to_ascii_lowercase().contains("authorization"));
            if py.get("strip_auth_header").is_some_and(|v| !v.is_empty()) && py.method() == "OPTIONS" && preflighted {
                r.status = 500;
                r.body = b"fail".to_vec();
                return true;
            }
            match py.header("origin") {
                Some(origin) => {
                    r.set("Access-Control-Allow-Origin", origin);
                    r.set("Access-Control-Allow-Credentials", "true");
                }
                None => r.set("Access-Control-Allow-Origin", "*"),
            }
            r.set("Access-Control-Allow-Headers", "Authorization");
            r.body = py.header_or("authorization", "none").into_bytes();
        }
        "script-with-header.py" => {
            r.set("Content-type", py.text("mime").unwrap_or_default());
            if py.get("content") != Some(b"empty") {
                r.body = b"console.log('Script loaded')".to_vec();
            }
        }
        _ => return false,
    }
    true
}

fn fetch_redirect(py: &Py, r: &mut Reply) {
    r.set("Content-Type", "text/plain");
    r.set("Cache-Control", "no-cache");
    r.set("Pragma", "no-cache");
    match py.header("origin") {
        Some(origin) => {
            r.set("Access-Control-Allow-Origin", origin);
            r.set("Access-Control-Allow-Credentials", "true");
        }
        None => r.set("Access-Control-Allow-Origin", "*"),
    }
    let token = py.get("token");
    let (mut count, mut preflighted) = match token.and_then(|t| py.take(t)) {
        Some(Stored::Redirect { count, preflight }) => (count, preflight),
        _ => (0, false),
    };
    let keep = |count, preflight| {
        if let Some(token) = token {
            py.put(token, Stored::Redirect { count, preflight });
        }
    };
    if py.method() == "OPTIONS" {
        if let Some(allow) = py.text("allow_headers") {
            r.set("Access-Control-Allow-Headers", allow);
        }
        preflighted = true;
        if !py.has("redirect_preflight") {
            keep(count, preflighted);
            return;
        }
    }
    let form_status = || String::from_utf8(py.form("redirect_status")?).ok()?.parse().ok();
    r.status = match py.number("redirect_status").or_else(form_status) {
        Some(s @ 100..=599) => s,
        _ => 302,
    };
    count += 1;
    if let Some(mut url) = py.bytes_text("location") {
        let scheme = url.split_once(':').map(|(s, _)| s).filter(|s| !s.contains(['/', '?', '#'])).unwrap_or("");
        if !py.has("simple") && matches!(scheme, "" | "http" | "https") {
            url.push(if url.contains('?') { '&' } else { '?' });
            for (i, (key, value)) in py.query.iter().enumerate() {
                if py.query[..i].iter().any(|(k, _)| k == key) {
                    continue;
                }
                form_encode(&key.iter().map(|&c| char::from(c)).collect::<String>(), &mut url);
                url.push('=');
                form_encode(&value.iter().map(|&c| char::from(c)).collect::<String>(), &mut url);
                url.push('&');
            }
            // The location changes on every turn of a redirect loop.
            url.push_str(&format!("count={count}"));
        }
        r.set("Location", url);
    }
    if let Some(policy) = py.text("redirect_referrerpolicy") {
        r.set("Referrer-Policy", policy);
    }
    pause(py.number("delay").unwrap_or(0.0));
    keep(count, preflighted);
    if token.is_some() && py.number::<u64>("max_count").is_some_and(|max| count > max) {
        // The last request was not redirected.
        *r = Reply { status: 200, reason: None, headers: Vec::new(), body: (count - 1).to_string().into_bytes() };
    }
}

fn preflight(py: &Py, r: &mut Reply) {
    r.set("Content-Type", "text/plain");
    let token = py.get("token");
    let mut data = match token.and_then(|t| py.take(t)) {
        Some(Stored::Preflight(data)) => data,
        _ => Preflight::default(),
    };
    let keep = |data: Preflight| {
        if let Some(token) = token {
            py.put(token, Stored::Preflight(data));
        }
    };
    if py.method() != "OPTIONS" && data.fail_next {
        data.fail_next = false;
    } else if let Some(origins) = py.text("origin") {
        origins.split(", ").for_each(|origin| r.add("Access-Control-Allow-Origin", origin));
    } else {
        r.set("Access-Control-Allow-Origin", "*");
    }
    if py.has("clear-stash") {
        r.body = if data.preflight { "1" } else { "0" }.into();
        return;
    }
    if py.has("options-count") {
        r.body = data.options_count.to_string().into_bytes();
        keep(data);
        return;
    }
    if py.has("fail-next") {
        data.fail_next = true;
        keep(data);
        r.body = b"1".to_vec();
        return;
    }
    if py.has("credentials") {
        r.set("Access-Control-Allow-Credentials", "true");
    }
    if py.method() == "OPTIONS" {
        if py.header("access-control-request-method").is_none() {
            r.fail(400, "ERROR: No access-control-request-method in preflight!");
            return;
        }
        if py.header("accept").as_deref() != Some("*/*") {
            r.fail(400, "ERROR: Invalid access in preflight!");
            return;
        }
        if py.has("control_request_headers") {
            data.control_request_headers = Some(py.header("access-control-request-headers"));
        }
        for (param, name) in [("max_age", "Access-Control-Max-Age"), ("allow_headers", "Access-Control-Allow-Headers"), ("allow_methods", "Access-Control-Allow-Methods")] {
            if let Some(value) = py.text(param) {
                r.set(name, value);
            }
        }
        r.status = py.status("preflight_status", 200);
        data.preflight = true;
        data.referrer = py.header_or("referer", "");
        data.user_agent = py.header_or("user-agent", "");
        data.options_count += 1;
        keep(data);
        return;
    }
    if py.has("checkUserAgentHeaderInPreflight") && py.header_or("user-agent", "") != data.user_agent {
        r.status = 400;
        r.body = b"ERROR: No user-agent header in preflight".to_vec();
        return;
    }
    r.set("Access-Control-Expose-Headers", "x-did-preflight, x-control-request-headers, x-referrer, x-preflight-referrer, x-origin");
    r.set("x-did-preflight", if data.preflight { "1" } else { "0" });
    if let Some(asked) = data.control_request_headers.as_ref().map_or(Some(""), Option::as_deref) {
        r.set("x-control-request-headers", asked);
    }
    r.set("x-preflight-referrer", &data.referrer);
    r.set("x-referrer", py.header_or("referer", ""));
    r.set("x-origin", py.header_or("origin", ""));
    keep(data);
}

/// `access-control-basic-preflight-cache*.py`, `-invalidation` and `-timeout`: a PUT protocol
/// whose states count the preflights the client sent.
fn preflight_cache(py: &Py, name: &str, r: &mut Reply) {
    if let Some(origin) = py.header("origin") {
        r.set("Access-Control-Allow-Origin", origin);
    }
    r.set("Access-Control-Allow-Credentials", "true");
    let token = py.get("token").unwrap_or_default();
    let state = py.take_bytes(token).unwrap_or_else(|| b"Uninitialized".to_vec());
    let (options, put) = (py.method() == "OPTIONS", py.method() == "PUT");
    let invalidation = name.ends_with("-invalidation.py");
    let timeout = name.ends_with("-timeout.py");
    let next = |state: &str| py.put(token, Stored::Bytes(state.into()));
    let mut ok = true;
    match state.as_slice() {
        b"Uninitialized" if options => {
            r.set("Access-Control-Allow-Methods", "PUT");
            if timeout {
                r.set("Access-Control-Allow-Headers", "x-test");
            }
            r.set("Access-Control-Max-Age", if timeout { "1" } else { "10" });
            next("OPTIONSSent");
        }
        b"OPTIONSSent" if put => {
            r.body = b"PASS: First PUT request.".to_vec();
            next("FirstPUTSent");
        }
        b"FirstPUTSent" if options && (invalidation || timeout) => {
            r.set("Access-Control-Allow-Methods", if invalidation { "PUT, XMETHOD" } else { "PUT" });
            r.set("Access-Control-Allow-Headers", "x-test");
            next("SecondOPTIONSSent");
        }
        b"FirstPUTSent" if options => {
            r.set("Access-Control-Allow-Methods", "PUT");
            next("FAILSecondOPTIONSSent");
        }
        b"FirstPUTSent" if put && !invalidation && !timeout => r.body = b"PASS: Second PUT request. Preflight worked.".to_vec(),
        b"SecondOPTIONSSent" if put || (invalidation && py.method() == "XMETHOD") => r.body = b"PASS: Second OPTIONS request was sent.".to_vec(),
        _ => ok = false,
    }
    if !ok {
        r.body = [b"FAIL ", py.method().as_bytes(), b": ", &state].concat();
        if !invalidation && !timeout {
            r.status = 400;
        }
    }
}

/// `xhr/resources/authentication.py`.
fn xhr_authentication(py: &Py, r: &mut Reply) {
    let user = py.header("x-user");
    let token = user.as_deref().map(str::as_bytes);
    match py.auth() {
        None => {
            if token.and_then(|t| py.take(t)).is_some() {
                r.body = b"FAIL (did not authorize)".to_vec();
                return;
            }
            if let Some(token) = token {
                py.put(token, Stored::Bytes(b"1".to_vec()));
            }
            r.status = 401;
            r.set("WWW-Authenticate", "Basic realm=\"test\"");
            r.body = b"FAIL (should be transparent)".to_vec();
        }
        Some((name, password)) => {
            let challenged = token.and_then(|t| py.take(t)).is_some();
            if let Some(user) = &user {
                r.set("XHR-USER", user);
            }
            r.set("SES-USER", &name);
            r.set("X-challenge", if challenged { "DID" } else { "DID-NOT" });
            r.body = format!("{name}\n{password}").into_bytes();
        }
    }
}

/// `xhr/resources/auth<n>/`: the root authentication behind CORS.
fn auth(py: &Py, dir: &str, name: &str, r: &mut Reply) -> bool {
    // `auth5` and `auth6` check the password themselves.
    if matches!(dir, "xhr/resources/auth5" | "xhr/resources/auth6") && name == "auth.py" {
        let (user, password) = py.auth().unwrap_or_default();
        if (user.as_str(), password.as_str()) == ("usr", "secret") {
            r.set("Content-type", "text/plain");
        } else {
            r.status = 401;
            r.set("Status", "401 Authorization required");
            r.set("WWW-Authenticate", "Basic realm=\"test\"");
            r.body = b"User name/password wrong or not given: ".to_vec();
        }
        r.body.extend_from_slice(format!("{user}\n{password}").as_bytes());
        return true;
    }
    let known = matches!((dir, name), ("xhr/resources/auth2" | "xhr/resources/auth7", "corsenabled.py")
        | ("xhr/resources/auth8", "corsenabled-no-authorize.py"));
    // Each `auth.py` here is `authentication.py` alone, without the CORS headers.
    if name == "auth.py" && matches!(dir, "xhr/resources/auth1" | "xhr/resources/auth2" | "xhr/resources/auth3"
        | "xhr/resources/auth4" | "xhr/resources/auth9" | "xhr/resources/auth10" | "xhr/resources/auth11") {
        xhr_authentication(py, r);
        return true;
    }
    if !known {
        return false;
    }
    if let Some(origin) = py.header("origin") {
        r.set("Access-Control-Allow-Origin", origin);
    }
    r.set("Access-Control-Allow-Credentials", "true");
    r.set("Access-Control-Allow-Methods", "GET");
    r.set("Access-Control-Allow-Headers", if dir.ends_with("auth8") { "x-user, x-pass" } else { "authorization, x-user, x-pass" });
    r.set("Access-Control-Expose-Headers", "x-challenge, xhr-user, ses-user");
    if py.method() != "OPTIONS" {
        xhr_authentication(py, r);
    }
    true
}

/// The XHR and resource timing fixtures quote the ETag but compare the bare query value.
fn conditional(py: &Py, r: &mut Reply) -> bool {
    let (tag, date) = (py.text("tag"), py.text("date").unwrap_or_default());
    match tag.as_deref().filter(|t| !t.is_empty()) {
        Some(tag) => r.set("ETag", format!("\"{tag}\"")),
        None if !date.is_empty() => r.set("Last-Modified", &date),
        None => {}
    }
    py.header("if-none-match").is_some_and(|m| Some(&m) == tag.as_ref())
        || py.header("if-modified-since").is_some_and(|m| m == date)
}

fn xhr(py: &Py, name: &str, r: &mut Reply, trickle: &mut Trickle) -> bool {
    let method = py.method();
    let options = method == "OPTIONS";
    let origin = py.header("origin");
    let allow_origin = |r: &mut Reply| {
        if let Some(origin) = &origin {
            r.set("Access-Control-Allow-Origin", origin);
        }
    };
    match name {
        "status.py" => status(py, r),
        "upload.py" => upload(py, r),
        "access-control-allow-lists.py" => {
            for (param, name) in [("origin", "Access-Control-Allow-Origin"), ("headers", "Access-Control-Allow-Headers"), ("methods", "Access-Control-Allow-Methods")] {
                if let Some(value) = py.text(param) {
                    r.set(name, value);
                }
            }
            // The first field of each name.
            let mut seen: Vec<String> = Vec::new();
            let fields: Vec<String> = py.req.headers.iter().filter_map(|(k, v)| {
                let name = k.to_ascii_lowercase();
                (!seen.contains(&name)).then(|| {
                    seen.push(name.clone());
                    format!("{}: {}", json_string(&name), json_string(v))
                })
            }).collect();
            r.typed("text/html", format!("{{{}}}", fields.join(", ")));
        }
        "cors-upload-listener-timing.py" => {
            r.set("Cache-Control", "no-store");
            let key = py.get("id").unwrap_or_default();
            if py.has("read") {
                r.set("Access-Control-Allow-Origin", "*");
                let methods = match py.take(key) {
                    Some(Stored::Queue(methods)) => json_array(&methods),
                    _ => "[]".into(),
                };
                r.typed("application/json", methods);
                return true;
            }
            py.push(key, json_string(method).into_bytes());
            if py.get("cors") == Some(b"allow") {
                r.set("Access-Control-Allow-Origin", "*");
                r.set("Access-Control-Allow-Methods", "POST");
                r.set("Access-Control-Max-Age", "0");
            }
            r.typed("text/plain", if options { Vec::new() } else { py.req.body.clone() });
        }
        "zlib.py" => {
            r.set("Content-Encoding", "deflate");
            r.set("X-Request-Method", method);
            r.set("X-Request-Query", py.req.url.query().filter(|q| !q.is_empty()).unwrap_or("NO"));
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            r.typed("text/plain", makepad_fast_inflate::zlib_compress(py.get("content").unwrap_or(&py.req.body), 9));
        }
        "get-set-cookie.py" => {
            let expires = if py.has("clear") { "; Expires=Thu, 01 Jan 1970 00:00:00 GMT" } else { "" };
            r.typed("text/plain", py.cookies().iter().map(|(k, v)| format!(" {k}={v}")).collect::<String>());
            r.add("Set-Cookie", format!("WK-test=1; Path=/{expires}"));
            r.add("Set-Cookie", format!("WK-test-secure=1; Path=/; Secure{expires}"));
        }
        "content.py" => {
            let charset = py.text("response_charset_label").map_or_else(String::new, |c| format!(";charset={c}"));
            r.set("X-Request-Method", method);
            r.set("X-Request-Query", py.req.url.query().filter(|q| !q.is_empty()).unwrap_or("NO"));
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            r.typed(&format!("text/plain{charset}"), py.get("content").unwrap_or(&py.req.body));
        }
        "redirect.py" => {
            let code = py.status("code", 302);
            let mut location = py.text("location").unwrap_or_else(|| format!("{}?followed", py.req.url.path()));
            if !location.is_empty() {
                // The WPT handler decodes the value a second time.
                let again = pairs(format!("location={location}").as_bytes());
                location = String::from_utf8_lossy(&again[0].1).into_owned();
                if location.starts_with("redirect.py") {
                    location.push_str(&format!("&code={code}"));
                }
            }
            pause(py.number("delay").unwrap_or(0.0));
            if py.has("followed") {
                r.body = b"MAGIC HAPPENED".to_vec();
            } else {
                r.status = code;
                r.set("Location", location);
                r.body = b"TEST".to_vec();
            }
        }
        "inspect-headers.py" => {
            if py.has("cors") {
                allow_cors(r, "x-request-method, x-request-content-type, x-request-query, x-request-content-length");
            }
            let value = py.bytes_text("filter_value").unwrap_or_default();
            let name = py.text("filter_name").unwrap_or_default();
            let mut out = String::new();
            for (k, v) in &py.req.headers {
                if !value.is_empty() {
                    if *v == value {
                        out.push_str(&format!("{k},"));
                    }
                } else if k.eq_ignore_ascii_case(&name) {
                    out.push_str(&format!("{k}: {v}\n"));
                }
            }
            r.typed("text/plain", out.chars().map(|c| c as u8).collect::<Vec<_>>());
        }
        "echo-headers.py" => {
            let fields: String = py.req.headers.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
            r.typed("text/plain", fields + "\n");
        }
        "content-in-chunks.py" => {
            let interval = delay(py.number("ms").unwrap_or(100.0));
            r.set("Content-Type", py.bytes_text("type").unwrap_or_else(|| "text/plain".into()));
            for (_, hex) in py.query.iter().filter(|(k, _)| k == b"chunk") {
                let start = r.body.len();
                r.body.extend(hex.chunks_exact(2).filter_map(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()));
                trickle.chunk(interval, r.body.len() - start);
            }
        }
        "chunked.py" => {
            r.set("Trailer", "X-Test-Me");
            r.typed("text/plain", "First chunk\r\nSecond chunk\r\nYet another (third) chunk\r\nYet another (fourth) chunk\r\n");
        }
        "bad-chunk-encoding.py" => r.status = DROP,
        "delay.py" => {
            pause(py.number("ms").unwrap_or(500.0));
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Access-Control-Allow-Methods", "YO");
            r.typed("text/plain", "TEST_DELAY");
        }
        "gzip.py" => {
            r.set("Content-Encoding", "gzip");
            r.set("X-Request-Method", method);
            r.set("X-Request-Query", py.req.url.query().filter(|q| !q.is_empty()).unwrap_or("NO"));
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            r.typed("text/plain", makepad_fast_inflate::gzip_compress(py.get("content").unwrap_or(&py.req.body), 6));
        }
        "headers.py" => {
            r.set("X-Custom-Header", "test");
            r.set("Set-Cookie", "test");
            r.set("Set-Cookie2", "test");
            r.set("X-Custom-Header-Empty", "");
            r.add("X-Custom-Header-Comma", "1");
            r.add("X-Custom-Header-Comma", "2");
            // The UTF-8 bytes of an ellipsis, one `char` each.
            r.set("X-Custom-Header-Bytes", "\u{e2}\u{80}\u{a6}");
            // wptserve names itself and the time on its answers.
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            r.set("Server", "cts-web");
            r.set("Date", http_date(now));
            r.typed("text/plain", "TEST");
        }
        "reset-token.py" => {
            allow_origin(r);
            py.put(py.get("token").unwrap_or_default(), Stored::Bytes(Vec::new()));
            r.body = b"PASS".to_vec();
        }
        "infinite-redirects.py" => {
            let page = if py.get("page") == Some(b"alternate") { "default" } else { "alternate" };
            let mut kind = if py.get("type") == Some(b"301") { 301 } else { 302 };
            let mix = u8::from(py.get("mix") == Some(b"1"));
            if mix == 1 {
                kind = if kind == 301 { 302 } else { 301 };
            }
            let location = format!("{}{}?page={page}&type={kind}&mix={mix}", py.req.url.origin(), py.req.url.path());
            r.status = 301;
            r.set("Cache-Control", "no-cache");
            r.set("Pragma", "no-cache");
            r.set("Location", &location);
            r.body = format!("Hello guest. You have been redirected to {location}").into_bytes();
        }
        "corsenabled.py" => {
            allow_cors(r, "x-request-method, x-request-content-type, x-request-query, x-request-content-length, x-request-data");
            pause(py.number("delay").unwrap_or(0.0) * 1000.0);
            if py.has("safelist_content_type") {
                r.add("Access-Control-Allow-Headers", "content-type");
            }
            r.set("X-Request-Method", method);
            r.set("X-Request-Query", py.req.url.query().filter(|q| !q.is_empty()).unwrap_or("NO"));
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            r.set("X-Request-Data", String::from_utf8_lossy(&py.req.body));
            r.body = b"Test".to_vec();
        }
        "parse-headers.py" => {
            if let Some(value) = py.text("my-custom-header") {
                r.set("My-Custom-Header", value);
            }
        }
        "conditional.py" => {
            if options {
                r.set("Access-Control-Allow-Origin", "*");
                r.set("Access-Control-Allow-Headers", "IF-NONE-MATCH");
                return true;
            }
            let cors = py.get("cors").is_some_and(|v| !v.is_empty());
            r.set("Access-Control-Allow-Origin", "*");
            if conditional(py, r) {
                r.status = 304;
                r.reason = Some("SUPERCOOL".into());
                if !cors {
                    r.headers.retain(|(k, _)| k != "Access-Control-Allow-Origin");
                }
            } else {
                r.typed("text/plain", "MAYBE NOT");
            }
        }
        "requri.py" => r.body = if py.has("full") { py.req.url.to_string() } else {
            py.req.url.query().map_or_else(|| py.req.url.path().to_owned(), |q| format!("{}?{q}", py.req.url.path()))
        }.into_bytes(),
        "win-1252-xml.py" => r.typed("application/xml;charset=windows-1252", b"<\xff/>".as_slice()),
        "win-1252-html.py" => r.typed("text/html;charset=windows-1252", "\u{ff}"),
        "shift-jis-html.py" => r.typed("text/html;charset=shift-jis", [0x83, 0x65, 0x83, 0x58, 0x83, 0x67]),
        "invalid-utf8-html.py" => r.typed("text/html;charset=utf-8", b"\xff".as_slice()),
        "invalid-utf8.py" => r.typed("application/json", b"{\"key\":\"\xff\"}".as_slice()),
        "empty-div-utf8-html.py" => r.typed("text/html;charset=utf-8", "<!DOCTYPE html><div></div>"),
        "img-utf8-html.py" => r.typed("text/html;charset=utf-8", "<img>foo"),
        "json-with-bom.py" => r.typed("application/json", "\u{feff}{\"key\":\"value\"}"),
        "header-user-agent.py" => {
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Access-Control-Max-Age", "0");
            r.set("Access-Control-Allow-Headers", "x-test");
            let agent = py.header("user-agent").is_some_and(|a| !a.is_empty());
            if !agent {
                r.status = 400;
                r.body = if options { "FAIL: User-Agent header missing in preflight request." } else { "FAIL: User-Agent header missing in request" }.into();
            } else if !options {
                r.body = b"PASS".to_vec();
            }
        }
        "accept.py" => r.typed("text/plain", py.header_or("accept", "NO")),
        "accept-language.py" => r.typed("text/plain", py.header_or("accept-language", "NO")),
        "echo-method.py" => r.typed("text/plain", method),
        "echo-content-type.py" => r.typed("text/plain", py.header_or("content-type", "")),
        "echo-content-cors.py" => {
            r.set("X-Request-Method", method);
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            r.set("Access-Control-Allow-Credentials", "true");
            // The WPT handler lets `?origin=` replace all three of these.
            let asked = |header| py.text("origin").or_else(|| py.header(header));
            if let Some(v) = asked("origin") {
                r.set("Access-Control-Allow-Origin", v);
            }
            if let Some(v) = asked("access-control-request-headers") {
                r.set("Access-Control-Allow-Headers", v);
            }
            if let Some(v) = asked("access-control-request-method") {
                r.set("Access-Control-Allow-Methods", format!("OPTIONS, {v}"));
            }
            r.typed("text/plain", py.req.body.clone());
        }
        "access-control-basic-allow.py" | "access-control-basic-allow-no-credentials.py" => {
            allow_origin(r);
            if name == "access-control-basic-allow.py" {
                r.set("Access-Control-Allow-Credentials", "true");
            }
            r.typed("text/plain", "PASS: Cross-domain access allowed.");
        }
        "access-control-basic-allow-star.py" => {
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/plain", "PASS: Cross-domain access allowed.");
        }
        "access-control-basic-denied.py" => {
            r.set("Cache-Control", "no-store");
            r.typed("text/plain", "FAIL: Cross-domain access allowed.");
        }
        "access-control-basic-put-allow.py" => {
            r.set("Content-Type", "text/plain");
            if options {
                r.set("Access-Control-Allow-Methods", "PUT");
            }
            if options || method == "PUT" {
                r.set("Access-Control-Allow-Credentials", "true");
                allow_origin(r);
            }
            if method == "PUT" {
                r.body = [b"PASS: Cross-domain access allowed.\n", py.req.body.as_slice()].concat();
            } else if !options {
                r.body = format!("Wrong method: {method}").into_bytes();
            }
        }
        "access-control-preflight-denied.py" => {
            r.set("Cache-Control", "no-store");
            r.set("Access-Control-Allow-Origin", origin.as_deref().unwrap_or("*"));
            let token = py.get("token").unwrap_or_default();
            r.set("Access-Control-Max-Age", "1");
            let state = py.take_bytes(token);
            let command = py.get("command");
            let next = |state: &str| py.put(token, Stored::Bytes(state.into()));
            if command == Some(b"reset") {
                if method == "GET" {
                    r.body = b"Server state reset".to_vec();
                } else {
                    r.fail(400, "FAIL: Invalid Method.");
                }
            } else {
                match state.as_deref() {
                    None if options => {
                        r.body = b"This request should not be displayed.".to_vec();
                        next("Denied");
                    }
                    None => r.fail(400, "FAIL: Uninitialized"),
                    Some(b"Denied") if method == "GET" && command == Some(b"complete") => r.body = b"Request successfully blocked.".to_vec(),
                    Some(b"Denied") => {
                        next("Deny Ignored");
                        r.fail(400, "FAIL: The request was not denied.");
                    }
                    Some(b"Deny Ignored") => r.fail(400, "FAIL: Deny Ignored"),
                    Some(_) => r.fail(400, "FAIL: Unknown Error."),
                }
            }
        }
        "access-control-basic-options-not-supported.py" => {
            r.set("Cache-Control", "no-store");
            if options {
                r.status = 400;
            } else if origin.is_some() {
                r.set("Access-Control-Allow-Credentials", "true");
                allow_origin(r);
            } else {
                r.status = 500;
            }
        }
        "access-control-preflight-request-invalid-status.py" => {
            if options {
                r.status = py.status("code", 200);
                r.set("Access-Control-Max-Age", "1");
                r.set("Access-Control-Allow-Headers", "x-pass");
            }
            r.set("Cache-Control", "no-store");
            allow_origin(r);
        }
        "access-control-basic-preflight-cache.py" | "access-control-basic-preflight-cache-invalidation.py"
        | "access-control-basic-preflight-cache-timeout.py" => preflight_cache(py, name, r),
        "access-control-auth-basic.py" => {
            r.set("Cache-Control", "no-store");
            allow_origin(r);
            r.set("Access-Control-Allow-Credentials", "true");
            if options {
                r.set("Access-Control-Allow-Methods", "PUT");
                return true;
            }
            match (py.auth(), py.text("uid")) {
                (Some((user, password)), Some(uid)) if !user.is_empty() && user == uid => {
                    r.body = format!("User: {user}, Password: {password}").into_bytes();
                }
                _ => {
                    r.status = 401;
                    r.set("WWW-Authenticate", "Basic realm='Test Realm/Cross Origin'");
                    r.body = b"Authentication cancelled".to_vec();
                }
            }
        }
        "access-control-origin-header.py" => {
            r.set("Cache-Control", "no-cache, no-store");
            r.set("Access-Control-Allow-External", "true");
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/plain", format!("PASS: Cross-domain access allowed.\nHTTP_ORIGIN: {}", origin.unwrap_or_default()));
        }
        "access-control-allow-with-body.py" => {
            r.set("Cache-Control", "no-store");
            r.set("Access-Control-Allow-Headers", "X-Requested-With");
            r.set("Access-Control-Max-Age", "0");
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Access-Control-Allow-Methods", "*");
            r.set("Vary", "Accept-Encoding");
            r.typed("text/plain", "PASS");
        }
        "access-control-basic-cors-safelisted-response-headers.py" => {
            for (name, value) in [("content-type", "text/plain"), ("cache-control", "no cache"), ("content-language", "en"),
                ("expires", "Fri, 30 Oct 1998 14:19:41 GMT"), ("last-modified", "Tue, 15 Nov 1994 12:45:26 GMT"),
                ("pragma", "no-cache"), ("x-test", "foobar"), ("Access-Control-Allow-Origin", "*")] {
                r.set(name, value);
            }
            r.body = b"PASS: Cross-domain access allowed.".to_vec();
        }
        "access-control-basic-cors-safelisted-request-headers.py" => {
            r.set("Cache-Control", "no-store");
            if method != "POST" {
                r.status = 400;
                return true;
            }
            r.set("Access-Control-Allow-Credentials", "true");
            allow_origin(r);
            r.body = ["Accept", "Accept-Language", "Content-Language", "Content-Type"].iter()
                .map(|name| format!("{name}: {}\n", py.header(name).filter(|v| !v.is_empty()).unwrap_or_else(|| "<None>".into())))
                .collect::<String>().into_bytes();
        }
        "access-control-preflight-request-allow-headers-returns-star.py" | "access-control-preflight-request-header-returns-origin.py" => {
            let star = name.ends_with("-star.py");
            if options {
                if star {
                    r.set("Access-Control-Allow-Origin", "*");
                    r.set("Access-Control-Allow-Headers", "*");
                } else {
                    allow_origin(r);
                    r.set("Access-Control-Allow-Headers", "X-Test");
                }
            } else if method == "GET" {
                r.set("Access-Control-Allow-Origin", "*");
                if py.header("x-test").is_some_and(|v| !v.is_empty()) {
                    r.typed("text/plain", "PASS");
                } else {
                    r.status = 400;
                }
            }
        }
        "access-control-preflight-request-header-lowercase.py" => {
            r.set("Cache-Control", "no-store");
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Access-Control-Max-Age", "0");
            if options {
                if py.header_or("access-control-request-headers", "").split(',').any(|h| h.trim() == "x-test") {
                    r.set("Access-Control-Allow-Headers", "X-Test");
                } else {
                    r.status = 400;
                }
            } else if method == "GET" {
                if py.header("x-test").is_some_and(|v| !v.is_empty()) {
                    r.body = b"PASS".to_vec();
                } else {
                    r.status = 400;
                }
            }
        }
        "access-control-preflight-request-header-sorted.py" => {
            r.set("Cache-Control", "no-store");
            allow_origin(r);
            let sorted = "x-custom-s,x-custom-test,x-custom-u,x-custom-ua,x-custom-v";
            if options {
                r.set("Access-Control-Max-Age", "0");
                r.set("Access-Control-Allow-Headers", sorted);
                if py.header("access-control-request-headers").as_deref() != Some(sorted) {
                    r.status = 400;
                }
            } else if py.header("x-custom-s").is_some_and(|v| !v.is_empty()) {
                r.body = b"PASS".to_vec();
            } else {
                r.status = 400;
                r.body = b"FAIL".to_vec();
            }
        }
        "access-control-preflight-request-headers-origin.py" => {
            r.set("Cache-Control", "no-store");
            r.set("Access-Control-Allow-Origin", "*");
            if !options {
                r.body = py.header_or("x-pass", "").into_bytes();
            } else if py.header_or("access-control-request-headers", "").to_ascii_lowercase().contains("origin") {
                r.status = 400;
                r.body = b"Error: 'origin' included in Access-Control-Request-Headers".to_vec();
            } else {
                r.set("Access-Control-Allow-Headers", "x-pass");
            }
        }
        "access-control-preflight-request-must-not-contain-cookie.py" => {
            let cookie = py.cookie("foo");
            if options && cookie.is_some() {
                r.status = 400;
                return true;
            }
            r.set("Cache-Control", "no-store");
            allow_origin(r);
            r.set("Access-Control-Allow-Credentials", "true");
            r.set("Access-Control-Allow-Headers", "X-Proprietary-Header");
            r.body = cookie.unwrap_or_default().into_bytes();
        }
        "access-control-cookie.py" => {
            r.set("Cache-Control", "no-store");
            allow_origin(r);
            r.set("Access-Control-Allow-Credentials", "true");
            for (cookie, _) in py.cookies() {
                r.add("Set-Cookie", format!("{cookie}=deleted; Max-Age=0; Path=/"));
            }
            if let Some(cookie) = py.text("cookie_name").filter(|c| !c.is_empty()) {
                r.add("Set-Cookie", format!("{cookie}=COOKIE; Max-Age=86400; Path=/"));
            }
        }
        "redirect-cors.py" => {
            let location = py.text("location").unwrap_or_default();
            if options {
                if py.has("redirect_preflight") {
                    r.status = 302;
                    r.set("Location", location);
                }
                r.set("Access-Control-Allow-Methods", "GET");
                r.set("Access-Control-Max-Age", "1");
            } else if method == "GET" {
                r.status = 302;
                r.set("Location", location);
            }
            if py.has("allow_origin") {
                allow_origin(r);
            }
            if let Some(header) = py.text("allow_header") {
                r.set("Access-Control-Allow-Headers", header);
            }
        }
        "no-custom-header-on-preflight.py" => {
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Access-Control-Allow-Headers", "x-test");
            r.set("Access-Control-Max-Age", "0");
            let token = py.get("token").unwrap_or_default();
            let custom = py.header("x-test").is_some_and(|v| !v.is_empty());
            match (options, custom) {
                (true, false) => py.put(token, Stored::Bytes(b"PASS".to_vec())),
                (true, true) => r.fail(400, "FAIL: Invalid header in preflight request."),
                (false, true) => r.body = py.take_bytes(token).unwrap_or_else(|| b"Uninitialized".to_vec()),
                (false, false) => r.fail(400, "FAIL: X-Test header missing in request"),
            }
        }
        "authentication.py" => xhr_authentication(py, r),
        "last-modified.py" => {
            r.set("Last-Modified", "Thu, 01 Jan 2015 00:00:00 GMT");
            py.asset(r, "application/xml", "xhr/resources/well-formed.xml");
        }
        "form.py" => {
            let field = |key| String::from_utf8_lossy(&py.form(key).unwrap_or_default()).into_owned();
            r.body = format!("id:{};value:{};", field("id"), field("value")).into_bytes();
        }
        _ => return false,
    }
    true
}

/// The handlers under `the-script-element/`; `name` is the path below it.
fn script_element(py: &Py, name: &str, r: &mut Reply) -> bool {
    let cors = |r: &mut Reply| r.set("Access-Control-Allow-Origin", "*");
    // `?origin=` credentialed CORS, and which of two bodies the `milk` cookie picks.
    let credentialed = |r: &mut Reply, content_type: &str, with: &str, without: &str| {
        r.set("Access-Control-Allow-Origin", py.text("origin").unwrap_or_default());
        r.set("Access-Control-Allow-Credentials", "true");
        r.typed(content_type, if py.cookie("milk").as_deref() == Some("1") { with } else { without });
    };
    let referrer = || py.header_or("referer", "");
    let test = || py.text("test").unwrap_or_default();
    // `load-error-events.py`: an import that resolves for a `*_load` test and 404s otherwise.
    let import = |r: &mut Reply, file: &str, missing: &str, kind: &str| {
        let test = test();
        let body = if test.contains("_load") {
            format!("import \"./{file}\" with {{ type: \"{kind}\"}}; {test}.executed = true;")
        } else {
            format!("import \"./{missing}\" with {{ type: \"{kind}\"}}; {test}.test.step(function() {{ assert_unreached(\"404 script should not be executed\"); }});")
        };
        r.typed("text/javascript", body);
    };
    match name {
        "log.py" => match (py.number::<u64>("id"), py.number::<u64>("sec")) {
            (Some(id), Some(seconds)) => {
                // A tenth of the asked time: the scripts still arrive in the order asked for.
                pause(seconds as f64 * 100.0);
                r.typed("text/javascript", format!("log('{id}')"));
            }
            _ => r.fail(400, "Invalid parameter"),
        },
        "serve-with-content-type.py" => {
            let file = py.text("fn").and_then(|f| (py.read)(&format!("{SCRIPT_ELEMENT}/{f}")));
            match (file, py.text("ct")) {
                (Some(bytes), Some(content_type)) => r.typed(&content_type, bytes),
                _ => r.fail(400, "Not enough parameters or file not found"),
            }
        }
        "serve-custom-response.py" => serve_custom_response(py, r),
        "moving-between-documents/resources/moving-between-documents-iframe.py" => moving_between_documents(py, r),
        "moving-between-documents/resources/slow-flag-setter.py" => {
            // The style sheet must still arrive after the script that waits on it.
            if py.get("result") == Some(b"css") {
                pause(900.0);
                r.typed("text/css", "");
                return true;
            }
            pause(600.0);
            match py.get("result") {
                Some(b"fetch-error") => {
                    r.fail(404, "window.didExecute = \"fetch error\";");
                }
                Some(b"parse-error") => r.typed("text/javascript", "1=2 parse error;"),
                _ => r.typed("text/javascript", "fetch('exec'); console.log('exec');\n\
                    window.didExecute = window.readyToEvaluate ? 'executed' : 'executed too early';"),
            }
        }
        "cacheable-script-throw.py" => {
            r.set("Cache-control", "public, max-age=100");
            r.typed("text/javascript", "throw('fox');");
        }
        "script-not-found-not-executed.py" => {
            r.status = 404;
            r.typed("text/javascript", "test1_token = \"script executed\";");
        }
        "script-not-found-not-executed-2.py" => r.typed("text/javascript", "test2_token = \"script executed\";"),
        "module-fetch-tester.py" => {
            let key = py.get("key").unwrap_or_default();
            if py.get("action") == Some(b"stat") {
                r.typed("text/plain", py.counted(key).to_string());
                return true;
            }
            let first = py.count(key) == 0;
            let mode = py.get("mode").unwrap_or(b"fail-first");
            if mode == b"always-fail" || (mode == b"fail-first" && first) {
                r.fail(404, "not found");
            } else {
                r.typed("application/javascript", "export default 'hello';");
            }
        }
        "module/resources/referrer-checker.py" => {
            cors(r);
            r.typed("text/javascript", format!("export const referrer = '{}';", referrer()));
        }
        "module/resources/delayed-modulescript.py" => {
            pause(py.number("ms").unwrap_or(500.0));
            r.typed("text/javascript", "export let delayedLoaded = true;");
        }
        "module/resources/check-cookie.py" => {
            let (id, cookie) = (py.text("id"), py.text("cookieName"));
            r.set("Access-Control-Allow-Origin", py.text("origin").unwrap_or_default());
            r.set("Access-Control-Allow-Credentials", "true");
            r.set("Content-Type", "text/javascript");
            if let (Some(id), Some(cookie)) = (id, cookie) {
                let result = match py.cookie(&cookie).as_deref() {
                    None => "not found".into(),
                    Some("1") => "found".into(),
                    Some(other) => format!("different value: {other}"),
                };
                r.body = format!("window.{id} = '{result}';").into_bytes();
            }
        }
        "module/dynamic-import/beta/redirect.py" => redirect_to_location(py, r),
        "resources/cross-origin.py" => {
            if let Some(origin) = py.header("origin") {
                r.set("Access-Control-Allow-Origin", origin);
                r.set("Access-Control-Allow-Methods", "GET");
                r.set("Access-Control-Allow-Credentials", "true");
            }
            if py.method() != "OPTIONS" {
                let included = py.cookie("milk").as_deref() == Some("1");
                r.typed("text/javascript", format!("var included = {included};"));
            }
        }
        "resources/load-error-events.py" => {
            let test = test();
            if test.contains("_load") {
                r.typed("text/javascript", format!("\"use strict\"; {test}.executed = true;"));
            } else {
                r.status = 404;
                r.typed("text/javascript", format!("\"use strict\"; {test}.test.step(function() {{ assert_unreached(\"404 script should not be executed\"); }});"));
            }
        }
        "css-module/resources/cross-origin.py" => credentialed(r, "text/css", ".requestHadCookies { }", ".requestDidNotHaveCookies { }"),
        "json-module/cross-origin.py" => credentialed(r, "application/json", "{\"requestHadCookies\": true}", "{\"requestHadCookies\": false}"),
        "text-module/cross-origin.py" => credentialed(r, "text/plain", "request had cookies", "request did not have cookies"),
        "css-module/resources/load-error-events.py" => import(r, "basic.css", "not_found.css", "css"),
        "json-module/load-error-events.py" => import(r, "module.json", "not_found.json", "json"),
        "text-module/load-error-events.py" => import(r, "file.txt", "not_found.txt", "text"),
        "css-module/resources/referrer-checker.py" => {
            cors(r);
            r.typed("text/css", format!(".referrer {{ content: \"{}\" }}", referrer()));
        }
        "json-module/referrer-checker.py" => {
            cors(r);
            r.typed("application/json", format!("{{\"referrer\": \"{}\"}}", referrer()));
        }
        "text-module/referrer-checker.py" => {
            cors(r);
            r.typed("text/plain", referrer());
        }
        "json-module/http-accept-header-checker.py" => {
            cors(r);
            r.typed("application/json", format!("{{\"accept\": \"{}\"}}", py.header_or("accept", "")));
        }
        "text-module/http-accept-header-checker.py" => {
            cors(r);
            r.typed("text/plain", py.header_or("accept", ""));
        }
        "css-module/resources/record-fetch.py" => {
            let key = py.get("key").unwrap_or_default();
            match py.get("action") {
                Some(b"incCount") => {
                    py.count(key);
                    r.typed("text/css", "#test { background-color: #FF0000; }");
                }
                Some(b"getCount") => r.typed("text/json", format!("{{\"count\": {} }}", py.counted(key))),
                _ => r.fail(400, "Invalid action"),
            }
        }
        // Valid JavaScript and text for the same URL, one after the other.
        "text-module/serve-js-then-text.py" | "text-module/serve-text-then-js.py" => {
            let first = py.count(py.get("key").unwrap_or_default()) == 0;
            if first == name.ends_with("js-then-text.py") {
                r.typed("application/javascript", "export default 'world';");
            } else {
                r.typed("text/plain", "hello");
            }
        }
        _ => return false,
    }
    true
}

fn serve_custom_response(py: &Py, r: &mut Reply) {
    let key = py.get("key").unwrap_or_default();
    let mut c = match py.take(key) {
        Some(Stored::CustomResponse(c)) => c,
        _ => CustomResponse { network_error: false, run_count: 0, status: 200, content_type: "application/javascript".into() },
    };
    match py.get("action") {
        Some(b"stat") => r.typed("text/plain", c.run_count.to_string()),
        Some(b"reset-stat") => {
            c.run_count = 0;
            r.typed("text/plain", "OK");
        }
        Some(b"set") => {
            c.status = py.status("code", c.status);
            c.content_type = py.text("content-type").unwrap_or(c.content_type);
            c.network_error = py.text("network-error").map_or(c.network_error, |v| v.eq_ignore_ascii_case("true"));
            r.typed("text/plain", "OK");
        }
        _ if c.network_error => {
            c.run_count += 1;
            r.status = DROP;
        }
        _ => {
            r.status = c.status;
            r.typed(&c.content_type, match c.content_type.as_str() {
                "application/javascript" => "export default 'hello';",
                "application/json" => "{\"hello\": \"world\"}",
                "text/css" => "#test { background-color: rgb(0, 255, 0); }",
                _ => "42",
            });
            c.run_count += 1;
        }
    }
    py.put(key, Stored::CustomResponse(c));
}

/// Single handlers in other directories.
/// The frame of the `moving-between-documents` tests: it reports itself, then holds the script the
/// test moves. Upstream streams the script in a second later; this server answers in one piece.
fn moving_between_documents(py: &Py, r: &mut Reply) {
    let kind = if py.get("type").unwrap_or(b"classic") == b"classic" { "text/javascript" } else { "module" };
    let result = py.text("result").unwrap_or_else(|| "success".into());
    let mut body = String::from("<!DOCTYPE html>\n<head>\n<script>parent.postMessage(\"fox\", \"*\");</script>\n");
    if py.get("hasBlockingStylesheet").unwrap_or(b"true") == b"true" {
        body.push_str("<link rel=\"stylesheet\" href=\"slow-flag-setter.py?result=css\">\n");
    }
    body.push_str("</head>\n<body>\n");
    let handlers = "onload=\"scriptOnLoad()\" onerror=\"scriptOnError(event)\"";
    let script = match py.get("inlineOrExternal") {
        Some(b"inline") => {
            let broken = if result == "parse-error" { "1=2 parse error\n" } else { "" };
            Some(format!("<script id=\"s1\" type=\"{kind}\" {handlers}>\n\
                window.didExecute = window.readyToEvaluate ? \"executed\" : \"executed too early\";\n{broken}</script>"))
        }
        Some(b"external") => {
            let mut query = String::new();
            form_encode(&result, &mut query);
            Some(format!("<script id=\"s1\" type=\"{kind}\" src=\"slow-flag-setter.py?result={query}\" {handlers}></script>"))
        }
        Some(b"empty-src") => Some(format!("<script id=\"s1\" type=\"{kind}\" src=\"\" {handlers}></script>")),
        _ => None,
    };
    if let Some(script) = script {
        body.push_str(&format!("<streaming-element>\n{script}\n</streaming-element>\n"));
    }
    r.typed("text/html; charset=utf-8", body);
}

/// `dom/nodes/encoding.py`: a page that declares the asked-for label. No
/// `charset` in the header, so the declaration decides.
fn encoding(py: &Py, r: &mut Reply) -> bool {
    let Some(label) = py.get("label") else {
        r.fail(500, "no label");
        return true;
    };
    let mut body = b"<!doctype html><meta charset=\"".to_vec();
    for &b in label {
        match b {
            b'&' => body.extend_from_slice(b"&amp;"),
            b'<' => body.extend_from_slice(b"&lt;"),
            b'>' => body.extend_from_slice(b"&gt;"),
            b'"' => body.extend_from_slice(b"&quot;"),
            b'\'' => body.extend_from_slice(b"&#x27;"),
            b => body.push(b),
        }
    }
    body.extend_from_slice(b"\">");
    r.typed("text/html", body);
    true
}

fn civil_date(days: i64) -> (i64, i64, i64) {
    // The civil date of a day number, counted in 400-year eras from 1 March 0000.
    let z = days + 719_468;
    let (era, day_of_era) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `Sun, 06 Nov 1994 08:49:37 GMT`, for seconds since the Unix epoch.
fn http_date(seconds: i64) -> String {
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil_date(days);
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT", WEEKDAYS[days.rem_euclid(7) as usize],
        MONTHS[month as usize - 1], time / 3600, time / 60 % 60, time % 60)
}

/// `fetch/http-cache/resources/http-cache.py`: each test request is answered as
/// its own `Test-Requests` entry says, and recorded for the `state` request.
fn http_cache(py: &Py, r: &mut Reply) -> bool {
    r.set("Access-Control-Allow-Credentials", "true");
    let uuid = py.get("uuid").filter(|u| !u.is_empty());
    if py.method() == "OPTIONS" {
        r.set("Access-Control-Allow-Origin", py.header_or("origin", "*"));
        r.set("Access-Control-Allow-Methods", "GET");
        r.set("Access-Control-Allow-Headers", py.header_or("access-control-request-headers", "*"));
        r.set("Access-Control-Max-Age", "86400");
        r.body = b"Preflight request".to_vec();
        return true;
    }
    let Some(uuid) = uuid else {
        r.fail(404, "UUID not found");
        return true;
    };
    let recorded = match py.take(uuid) {
        Some(Stored::Queue(q)) => Some(q),
        _ => None,
    };
    match py.get("dispatch") {
        Some(b"state") => {
            let state = recorded.map_or_else(|| "null".into(), |q| {
                format!("[{}]", q.iter().map(|s| String::from_utf8_lossy(s)).collect::<Vec<_>>().join(","))
            });
            r.typed("text/plain", state);
            return true;
        }
        Some(b"test") => {}
        _ => {
            r.fail(404, "Fallthrough");
            return true;
        }
    }
    let mut recorded = recorded.unwrap_or_default();
    let requests = py.header("test-requests").and_then(|h| parse_json(&String::from_utf8_lossy(&base64(&h))));
    let Some(requests) = requests.as_ref().and_then(Json::as_arr) else {
        r.fail(400, "No or bad Test-Requests request header");
        return true;
    };
    let Some(config @ Json::Obj(_)) = requests.get(recorded.len()) else {
        py.put(uuid, Stored::Queue(recorded));
        r.fail(404, "Config not found");
        return true;
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let url = py.req.url.to_string();
    let mut noted: Vec<(String, String)> = Vec::new();
    for header in config.get("response_headers").and_then(Json::as_arr).into_iter().flatten() {
        let Some([Json::Str(name), value, ..]) = header.as_arr().map(Vec::as_slice) else { continue };
        let lower = name.to_ascii_lowercase();
        let mut value = match value {
            Json::Str(s) => s.clone(),
            Json::Num(n) if matches!(lower.as_str(), "date" | "expires" | "last-modified") => http_date(now + *n as i64),
            Json::Num(n) => n.to_string(),
            _ => continue,
        };
        if matches!(lower.as_str(), "location" | "content-location") {
            value = if value.is_empty() { url.clone() } else { format!("{url}&target={value}") };
        }
        r.set(name, &value);
        if matches!(lower.as_str(), "content-type" | "access-control-allow-origin" | "last-modified" | "etag") {
            noted.retain(|(n, _)| *n != lower);
            noted.push((lower, value));
        }
    }
    let object = |fields: &mut dyn Iterator<Item = (&str, String)>| {
        format!("{{{}}}", fields.map(|(k, v)| format!("{}: {}", json_string(k), json_string(&v))).collect::<Vec<_>>().join(", "))
    };
    let mut names: Vec<String> = py.req.headers.iter().map(|(k, _)| k.to_ascii_lowercase()).collect();
    names.sort();
    names.dedup();
    let request_headers = object(&mut names.iter().map(|n| (n.as_str(), py.header_or(n, ""))));
    let response_headers = object(&mut noted.iter().map(|(n, v)| (n.as_str(), v.clone())));
    recorded.push(format!("{{\"now\": {now}, \"request_method\": {}, \"request_headers\": {request_headers}, \"response_headers\": {response_headers}}}",
        json_string(py.method())).into_bytes());
    // What the first request was answered with is what a validation must name.
    let first = recorded.first().and_then(|s| parse_json(&String::from_utf8_lossy(s)));
    let validator = |name: &str| first.as_ref()?.get("response_headers")?.get(name)?.as_str().map(str::to_owned);
    let count = recorded.len();
    py.put(uuid, Stored::Queue(recorded));
    for (name, value) in [("Access-Control-Allow-Origin", "*"), ("Content-Type", "text/plain")] {
        if !noted.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            r.set(name, value);
        }
    }
    r.set("Server-Request-Count", count.to_string());
    r.status = config.get("response_status").and_then(Json::as_arr).and_then(|s| s.first()?.as_f64()).map_or(200, |s| s as u16);
    if config.get("expected_type").and_then(Json::as_str).is_some_and(|t| t.ends_with("validated")) {
        let matched = [("last-modified", "if-modified-since"), ("etag", "if-none-match")].into_iter()
            .any(|(noted, asked)| validator(noted).is_some_and(|v| !v.is_empty() && py.header(asked).as_deref() == Some(&v)));
        r.status = if matched { 304 } else { 999 };
    }
    if !matches!(r.status, 204 | 304) {
        r.body = match config.get("response_body").and_then(Json::as_str) {
            Some(body) => body.as_bytes().to_vec(),
            None => uuid.to_vec(),
        };
    }
    true
}

/// `bytes=<start>-<end>`, either number left out.
fn byte_range(header: &str) -> Option<(Option<usize>, Option<usize>)> {
    let (start, end) = header.strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| if s.is_empty() { Some(None) } else { s.parse().ok().map(Some) };
    Some((number(start)?, number(end)?))
}

/// `fetch/api/request/resources/cache.py`: records the cache headers each request for a
/// `token` carried, and answers as its parameters say.
fn request_cache(py: &Py, r: &mut Reply) {
    let token = py.get("token").unwrap_or_default();
    if py.has("querystate") {
        r.typed("text/plain", py.take_queue(token).map_or_else(|| "null".into(), |q| json_array(&q)));
        return;
    }
    let tag = py.text("tag").filter(|t| !t.is_empty()).map(|t| format!("\"{t}\""));
    let date = py.text("date");
    let (inm, ims) = (py.header("if-none-match"), py.header("if-modified-since"));
    let state: Vec<String> = ["If-None-Match", "If-Modified-Since", "Pragma", "Cache-Control"].iter()
        .filter(|_| !py.has("ignore"))
        .filter_map(|name| Some(format!("{}: {}", json_string(name), json_string(&py.header(name)?))))
        .collect();
    py.push(token, format!("{{{}}}", state.join(", ")).into_bytes());
    if let Some(tag) = &tag {
        r.set("ETag", tag);
    } else if let Some(date) = &date {
        r.set("Last-Modified", date);
    }
    for (param, name) in [("expires", "Expires"), ("vary", "Vary"), ("cache_control", "Cache-Control")] {
        if let Some(value) = py.text(param).filter(|v| !v.is_empty()) {
            r.set(name, value);
        }
    }
    r.set("Access-Control-Allow-Origin", "*");
    if let Some(location) = py.text("redirect").filter(|l| !l.is_empty()) {
        r.set("Location", location);
        r.status = 302;
    } else if (inm.is_some() && inm == tag) || (ims.is_some() && ims == date) {
        r.status = 304;
    } else {
        r.typed("text/plain", py.get("content").unwrap_or_default());
    }
}

/// A response written by the handler itself: `head` lines, then the body.
fn raw(r: &mut Reply, head: &[&[u8]], body: &[u8]) {
    r.status = RAW;
    for line in head {
        r.body.extend_from_slice(line);
        r.body.extend_from_slice(b"\r\n");
    }
    r.body.extend_from_slice(b"\r\n");
    r.body.extend_from_slice(body);
}

/// The `Sec-Fetch-*` of the request as a JSON object.
fn sec_fetch_json(py: &Py) -> String {
    let field = |name| json_string(&py.header_or(name, ""));
    format!("{{\"dest\": {}, \"mode\": {}, \"site\": {}, \"user\": {}}}",
        field("sec-fetch-dest"), field("sec-fetch-mode"), field("sec-fetch-site"), field("sec-fetch-user"))
}

/// The handlers under the `resources/` of single `fetch/` directories.
fn fetch_resources(py: &Py, r: &mut Reply) -> bool {
    match py.path {
        "fetch/content-length/resources/content-length.py" => {
            let length = py.get("length").unwrap_or_default();
            raw(r, &[b"HTTP/1.1 200 OK", b"Content-Type: text/plain;charset=UTF-8", b"Connection: close", length],
                b"Fact: this is really forty-two bytes long.");
        }
        "fetch/h1-parsing/resources/status-code.py" => {
            r.status = RAW;
            r.body = [b"HTTP/1.1 ", py.get("input").unwrap_or_default(), b"\nheader-parsing: is sad\n"].concat();
        }
        "fetch/h1-parsing/resources/message.py" => {
            r.status = RAW;
            r.body = py.get("message").unwrap_or_default().to_vec();
        }
        "fetch/h1-parsing/resources/script-with-0x00-in-header.py" => {
            raw(r, &[b"HTTP/1.1 200 OK", b"Content-Type: text/javascript", b"Custom: \0", b"Connection: close"], b"var thisIsJavaScript = 0");
        }
        "fetch/h1-parsing/resources/document-with-0x00-in-header.py" => {
            raw(r, &[b"HTTP/1.1 200 OK", b"Content-Type: text/html", b"Custom: \0", b"Connection: close"],
                b"<!doctype html><script>top.frameLoaded=true</script><b>This is a document.</b>");
        }
        "fetch/nosniff/resources/nosniff.py" => {
            let field = py.get("nosniff").unwrap_or_default();
            raw(r, &[b"HTTP/1.1 220 YOU HAVE NO POWER HERE", b"Content-Length: 22", b"Connection: close", b"Content-Type: x/x", field],
                b"// nothing to see here");
        }
        "fetch/nosniff/resources/worker.py" | "fetch/nosniff/resources/css.py" => {
            let worker = py.path.ends_with("worker.py");
            r.set("x-content-type-options", "nosniff");
            if let Some(kind) = py.text("type") {
                r.set("content-type", kind);
            }
            if worker {
                r.body = b"// nothing to see here\nthis.postMessage('hi')".to_vec();
            } else if py.header("if-modified-since").is_some() {
                r.status = 304;
            } else {
                r.body = b"/* nothing to see here */".to_vec();
            }
        }
        "fetch/content-encoding/gzip/resources/bad-gzip-body.py" | "fetch/content-encoding/br/resources/bad-br-body.py"
        | "fetch/content-encoding/zstd/resources/bad-zstd-body.py" => {
            let coding = py.path.split('/').nth(2).unwrap_or_default();
            r.set("Content-Encoding", coding);
            r.body = format!("not actually {coding}").into_bytes();
        }
        "fetch/range/resources/long-wav.py" => long_wav(py, r),
        "fetch/range/resources/partial-script.py" => {
            const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90wS\xde\0\0\0\x0cIDATx\x9cc\xf8\xcf\xc0\0\0\0\x03\0\x01\0\x18\xdd\x8d\xb4\0\0\0\0IEND\xaeB`\x82";
            if py.get("require-range").is_some_and(|v| !v.is_empty()) && py.header("range").is_none() {
                r.fail(412, "Range header required");
                return true;
            }
            let offset: usize = py.number("pretend-offset").unwrap_or(0);
            let kind = py.text("type").unwrap_or_else(|| "text/plain".into());
            let body: &[u8] = if kind == "image/png" { PNG } else { b"self.scriptExecuted = true;" };
            let total = offset.saturating_add(body.len());
            r.set("Accept-Ranges", "bytes");
            r.set("Cache-Control", "no-cache");
            if py.get("range-not-satisfiable").is_some_and(|v| !v.is_empty()) {
                r.status = 416;
                r.set("Content-Range", format!("bytes */{total}"));
            } else {
                r.status = 206;
                r.set("Content-Range", format!("bytes {offset}-{}/{total}", total - 1));
            }
            r.typed(&kind, body);
        }
        "fetch/range/resources/partial-text.py" => {
            // A test asks for some hundred bytes; the bound keeps a mistyped length from allocating gigabytes.
            let total: usize = py.number("length").unwrap_or(100).min(1 << 24);
            let kind = py.text("type").unwrap_or_else(|| "text/plain".into());
            let Some(range) = py.header("range").filter(|h| !h.is_empty()) else {
                r.set("Cache-Control", "no-cache");
                r.typed(&kind, "0".repeat(total));
                return true;
            };
            let Some((Some(start), end)) = byte_range(&range) else {
                r.fail(500, "bad range");
                return true;
            };
            let end = end.unwrap_or(total);
            if end <= start || end > total {
                r.status = 416;
                r.set("Content-Type", kind);
                return true;
            }
            r.status = py.status("partial", 206);
            r.set("Accept-Ranges", "bytes");
            r.set("Cache-Control", "no-cache");
            r.set("Content-Range", format!("bytes {start}-{end}/{total}"));
            r.typed(&kind, "0".repeat(end - start));
        }
        "fetch/stale-while-revalidate/resources/stale-script.py" | "fetch/stale-while-revalidate/resources/stale-css.py"
        | "fetch/stale-while-revalidate/resources/stale-image.py" => stale(py, r),
        "fetch/origin/resources/redirect-and-stash.py" => {
            let key = py.get("stash").unwrap_or_default();
            if py.has("dump") {
                r.typed("application/json", py.take_queue(key).map_or_else(|| "null".into(), |q| json_array(&q)));
                return true;
            }
            py.push(key, json_string(&py.header_or("origin", "no Origin header")).into_bytes());
            if let Some(mut location) = py.text("location") {
                if py.has("dummyJS") {
                    location.push_str("&dummyJS");
                }
                r.status = 308;
                r.set("Location", location);
                return true;
            }
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/html", if py.has("dummyJS") { "console.log('dummy JS')" } else {
                "<meta charset=utf-8>\n<body><script>parent.postMessage('loaded','*')</script></body>"
            });
        }
        "fetch/http-cache/resources/securedimage.py" => match py.header("authorization").as_deref() {
            None => {
                r.status = 401;
                r.set("WWW-Authenticate", "Basic");
            }
            Some("Basic dGVzdHVzZXI6dGVzdHBhc3M=") => {
                r.status = 301;
                r.set("Location", py.req.url.to_string().replace("fetch/http-cache/resources/securedimage.py", "images/green.png"));
            }
            Some(other) => r.fail(403, &format!("Invalid username or password - {other}")),
        },
        "fetch/http-cache/resources/cached_pragma_rand.py" | "fetch/http-cache/resources/cached_pragma_immutable_rand.py" => {
            let directive = if py.path.contains("immutable") { "immutable" } else { "public" };
            r.set("X-XSS-Protection", "0");
            r.set("Cache-Control", format!("max-age=2592000, {directive}"));
            r.set("Pragma", "no-cache");
            r.typed("text/html", format!("Token: {}", crate::http_sub::uuid()));
        }
        "fetch/cross-origin-resource-policy/resources/script.py" => {
            r.set("Cross-Origin-Resource-Policy", py.text("corp").unwrap_or_default());
            if let Some(origin) = py.header("origin") {
                r.set("Access-Control-Allow-Origin", origin);
            }
        }
        "fetch/cross-origin-resource-policy/resources/iframe.py" => {
            r.set("Cross-Origin-Resource-Policy", py.text("corp").unwrap_or_default());
            r.typed("text/html", "<body><h3>The iframe</h3><script>window.onmessage = () => { parent.postMessage('pong', '*'); }</script></body>");
        }
        "fetch/corb/resources/sniffable-resource.py" => {
            r.typed(&py.text("type").unwrap_or_default(), py.get("body").unwrap_or_default());
        }
        "fetch/orb/resources/ping.py" => {
            let key = py.get("id").unwrap_or_default();
            r.set("Cache-Control", "no-store");
            if py.method() != "POST" {
                r.typed("application/json", py.take_bytes(key).unwrap_or_else(|| b"null".to_vec()));
                return true;
            }
            let record = format!("{{\"method\": \"POST\", \"contentType\": {}, \"body\": {}, \"pingTo\": {}}}",
                json_string(&py.header_or("content-type", "")),
                json_string(&py.req.body.iter().map(|&c| char::from(c)).collect::<String>()),
                json_string(&py.header_or("ping-to", "")));
            py.put(key, Stored::Bytes(record.into_bytes()));
            r.status = py.status("status", 200);
            r.set("X-Content-Type-Options", "nosniff");
            r.typed(&py.text("type").unwrap_or_default(), if r.status == 204 { "" } else { "{\"ping\": true}" });
        }
        "fetch/metadata/resources/redirect-stashed.py" => {
            r.set("Content-Type", "text/plain");
            r.set("Cache-Control", "no-cache, no-store, must-revalidate");
            r.set("Pragma", "no-cache");
            let asked = py.get("location").map(<[u8]>::to_vec).or_else(|| py.form("location"));
            let mut locations = match asked {
                Some(list) => {
                    py.take_queue(b"locations");
                    let parsed = parse_json(&String::from_utf8_lossy(&list));
                    parsed.as_ref().and_then(Json::as_arr).into_iter().flatten().filter_map(Json::as_str).map(|s| s.as_bytes().to_vec()).collect()
                }
                None => py.take_queue(b"locations").unwrap_or_default(),
            };
            if locations.is_empty() {
                r.fail(400, "Missing stashed redirect location");
                return true;
            }
            r.status = 302;
            r.set("Location", String::from_utf8_lossy(&locations.remove(0)));
            if !locations.is_empty() {
                py.put(b"locations", Stored::Queue(locations));
            }
        }
        "fetch/metadata/resources/record-headers.py" => {
            // Upstream compares the method with a byte string, so this never records.
            if py.has("requireOPTIONS") {
                return true;
            }
            let key = py.get("key").map(<[u8]>::to_vec).or_else(|| py.form("key")).unwrap_or_default();
            if py.has("retrieve") {
                match py.take_bytes(&key) {
                    Some(headers) => r.body = headers,
                    None => r.status = 204,
                }
                return true;
            }
            let mut names: Vec<String> = py.req.headers.iter().map(|(k, _)| k.to_ascii_lowercase()).collect();
            names.sort();
            names.dedup();
            // As upstream: each name with the list of its values.
            let fields: Vec<String> = names.iter().map(|n| {
                let values: Vec<String> = py.req.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| json_string(v)).collect();
                format!("{}: [{}]", json_string(n), values.join(", "))
            }).collect();
            py.put(&key, Stored::Bytes(format!("{{{}}}", fields.join(", ")).into_bytes()));
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Cache-Control", "no-cache, no-store, must-revalidate");
            r.set("Pragma", "no-cache");
            r.set("Expires", "0");
            if let Some(mime) = py.text("mime") {
                r.set("Content-Type", mime);
            }
            r.body = py.get("body").map(<[u8]>::to_vec).or_else(|| py.form("body")).unwrap_or_default();
        }
        "fetch/metadata/resources/post-to-owner.py" => {
            r.set("Cache-Control", "no-cache, no-store, must-revalidate");
            r.typed("text/html", format!("<!DOCTYPE html>\n<script>\nvar data = {};\nif (window.opener) window.opener.postMessage(data, \"*\");\n\
                if (window.top != window) window.top.postMessage(data, \"*\");\n</script>\n", sec_fetch_json(py)));
        }
        "fetch/metadata/resources/echo-as-script.py" => r.typed("text/javascript", format!("var header = {};", sec_fetch_json(py))),
        "fetch/metadata/resources/header-link.py" => {
            r.set("Link", format!("<{}>; rel={}", py.text("location").unwrap_or_default(), py.text("rel").unwrap_or_default()));
            r.typed("text/html", "");
        }
        _ => return false,
    }
    true
}

/// `fetch/range/resources/long-wav.py`: five silent minutes, 8-bit mono at 8 kHz, in whole or
/// as the range asked for.
fn long_wav(py: &Py, r: &mut Reply) {
    if py.method() == "OPTIONS" {
        r.fail(404, "Preflight not accepted");
        return;
    }
    const RATE: u32 = 8000;
    const DATA: usize = RATE as usize * 60 * 5;
    r.set("Content-Type", "audio/wav");
    r.set("Accept-Ranges", "bytes");
    r.set("Cache-Control", "no-cache");
    r.set("Access-Control-Allow-Origin", py.header_or("origin", ""));
    let range = py.header_or("range", "");
    // The test takes what was recorded with `stash-take.py`.
    let record = |param: &str, value: &str| {
        if let Some(key) = py.get(param).filter(|k| !k.is_empty()) {
            py.put_at("/fetch/range/".into(), key, Stored::Bytes(value.as_bytes().to_vec()));
        }
    };
    if !range.is_empty() {
        record("range-received-key", "range-header-received");
    }
    record("accept-encoding-key", &py.header_or("accept-encoding", ""));
    let mut header = b"RIFF".to_vec();
    header.extend_from_slice(&(36 + DATA as u32).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&[1, 0, 1, 0]);
    header.extend_from_slice(&RATE.to_le_bytes());
    header.extend_from_slice(&RATE.to_le_bytes());
    header.extend_from_slice(&[1, 0, 8, 0]);
    header.extend_from_slice(b"data");
    header.extend_from_slice(&(DATA as u32).to_le_bytes());
    let (start, length) = match byte_range(&range) {
        Some((Some(start), end)) => {
            let end = end.filter(|&e| e > 0).map_or(DATA - 1, |e| e.min(DATA - 1));
            r.status = 206;
            r.set("Content-Range", format!("bytes {start}-{end}/{DATA}"));
            (start.min(DATA), (end + 1).saturating_sub(start))
        }
        _ => (0, DATA),
    };
    r.body = header.get(start..).unwrap_or_default().to_vec();
    r.body.resize(length, 0);
}

/// `fetch/stale-while-revalidate/resources/stale-{script,css,image}.py`: counts the fetches
/// under `token`, which `?query` reports.
fn stale(py: &Py, r: &mut Reply) {
    let token = py.get("token").unwrap_or_default();
    if py.has("query") {
        r.set("Count", py.counted(token).to_string());
        return;
    }
    let count = py.count(token) + 1;
    r.set("Cache-Control", "private, max-age=0, stale-while-revalidate=60");
    if py.path.ends_with("-script.py") {
        let id: String = crate::http_sub::uuid().chars().filter(char::is_ascii_alphanumeric).take(20).collect();
        r.set("Unique-Id", &id);
        r.typed("text/javascript", format!("report('{id}')"));
    } else if py.path.ends_with("-css.py") {
        let colour = if count > 1 { "255, 0, 0" } else { "0, 128, 0" };
        r.typed("text/css", format!("body {{ background: rgb({colour}); }}"));
    } else {
        let file = if count > 1 { "images/green-256x256.png" } else { "images/green-16x16.png" };
        py.asset(r, "image/png", file);
    }
}

/// The fields of a form body as `(name, value, file)`, where a file is its
/// name and content type.
fn form_fields(content_type: &str, body: &[u8]) -> Vec<(Vec<u8>, Vec<u8>, Option<(Vec<u8>, Option<Vec<u8>>)>)> {
    let Some(boundary) = content_type.split_once("boundary=").map(|(_, b)| b.split(';').next().unwrap_or("").trim().trim_matches('"')) else {
        return pairs(body).into_iter().map(|(k, v)| (k, v, None)).collect();
    };
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let delimiter = format!("\r\n--{boundary}").into_bytes();
    // The first delimiter has no line break before it.
    let Some(mut rest) = body.strip_prefix(&delimiter[2..]) else { return Vec::new() };
    let mut out = Vec::new();
    while let Some(part) = rest.strip_prefix(b"\r\n") {
        let Some(end) = find(part, &delimiter) else { break };
        let (part, after) = (&part[..end], &part[end + delimiter.len()..]);
        rest = after;
        let Some(head_end) = find(part, b"\r\n\r\n") else { continue };
        let (mut name, mut filename, mut kind) = (None, None, None);
        for line in part[..head_end].split(|&b| b == b'\n').map(|l| l.strip_suffix(b"\r").unwrap_or(l)) {
            let Some(colon) = line.iter().position(|&b| b == b':') else { continue };
            let (header, value) = (&line[..colon], line[colon + 1..].trim_ascii());
            if header.eq_ignore_ascii_case(b"content-type") {
                kind = Some(value.to_vec());
            } else if header.eq_ignore_ascii_case(b"content-disposition") {
                let parameter = |key: &[u8]| {
                    let from = find(value, key)? + key.len();
                    let to = value[from..].iter().position(|&b| b == b'"')?;
                    Some(value[from..from + to].to_vec())
                };
                (name, filename) = (parameter(b"; name=\""), parameter(b"; filename=\""));
            }
        }
        if let Some(name) = name {
            out.push((name, part[head_end + 4..].to_vec(), filename.map(|f| (f, kind))));
        }
    }
    out
}

/// `xhr/resources/upload.py`: the plain fields, then the files, each sorted by name.
fn upload(py: &Py, r: &mut Reply) {
    let mut fields = form_fields(&py.header_or("content-type", ""), &py.req.body);
    // Stable: of a repeated name the first value counts.
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    for files in [false, true] {
        let mut last: Option<&[u8]> = None;
        for (name, value, file) in fields.iter().filter(|f| f.2.is_some() == files) {
            if last.replace(name) == Some(name.as_slice()) {
                continue;
            }
            r.body.extend_from_slice(name);
            r.body.push(b'=');
            match file {
                None => r.body.extend_from_slice(value),
                Some((filename, kind)) => {
                    r.body.extend_from_slice(filename);
                    r.body.push(b':');
                    r.body.extend_from_slice(kind.as_deref().unwrap_or(b"None"));
                    r.body.extend_from_slice(format!(":{}", value.len()).as_bytes());
                }
            }
            r.body.push(b',');
        }
        if !files {
            r.body.push(b'\n');
        }
    }
}

const TRACK_CORS: &str = "html/semantics/embedded-content/media-elements/track/track-element/cors/support/cors-tester.py";

/// One log entry per actual track request, including intermediate redirects.
fn track_cors(py: &Py, r: &mut Reply) {
    if py.method() != "GET" {
        return r.fail(400, "Method was not GET");
    }
    let Some(id) = py.get("id") else { return r.fail(400, "No id") };
    if py.has("read") {
        match py.take_queue(id) {
            Some(lines) => r.typed("text/plain", lines.join(&b'\n')),
            None => r.fail(404, "Tried to read data not yet set"),
        }
    } else if py.has("cleanup") {
        py.take_queue(id);
        r.body = b"OK".to_vec();
    } else if py.has("delete-cookie") {
        r.set("Set-Cookie", format!("{}=; Max-Age=0; Path=/", String::from_utf8_lossy(id)));
        r.typed("text/plain", "OK");
    } else {
        if let Some(origin) = py.bytes_text("origin") {
            r.set("Access-Control-Allow-Origin", origin);
            r.set("Access-Control-Allow-Credentials", "true");
        }
        let cookie = py.cookie(&String::from_utf8_lossy(id)).unwrap_or_else(|| "no".into());
        py.push(id, format!("cors = {} | cookie = {cookie}", py.header_or("origin", "no")).into_bytes());
        if let Some(url) = py.bytes_text("redirect") {
            r.status = 302;
            r.set("Location", url);
        } else {
            r.body = b"WEBVTT\n\n00:00:00.000 --> 00:00:10.000\nTest".to_vec();
        }
    }
}

fn other(py: &Py, r: &mut Reply) -> bool {
    let sec_fetch = || sec_fetch_json(py);
    match py.path {
        TRACK_CORS => track_cors(py, r),
        "websockets/security/check.py" => {
            r.body = if py.header("sec-websocket-key").is_some() { b"FAIL" } else { b"PASS" }.to_vec();
        }
        "websockets/cookies/support/set-cookie.py" => {
            r.set("Set-Cookie", crate::runner::percent_decode(py.req.url.query().unwrap_or_default()));
            r.set("Content-Type", "text/plain");
        }
        "websockets/opening-handshake/resources/redirect_response.py" => {
            r.status = 301;
            r.reason = Some("moved".into());
            r.set("Location", "/echo");
        }
        "referrer-policy/generic/resources/refresh-policy.py" => {
            r.set("Referrer-Policy", py.text("policy").unwrap_or_default());
            let body = if let Some(url) = py.text("url").filter(|s| !s.is_empty()) {
                r.set("Refresh", format!("0; url={url}"));
                format!("Refreshing to {url}")
            } else {
                "Not refreshing".into()
            };
            r.typed("text/html", format!("<!doctype html>{body}"));
        }
        "content-security-policy/reporting/support/not-embeddable-frame.py" => {
            let Some(id) = py.bytes_text("reportID") else { return false };
            if let Some(options) = py.bytes_text("xFrameOptions").filter(|s| !s.is_empty()) {
                r.set("X-Frame-Options", options);
            }
            let field = if py.get("reportOnly") == Some(b"true") { "Content-Security-Policy-Report-Only" } else { "Content-Security-Policy" };
            let base = py.bytes_text("reportUriBase").unwrap_or_default();
            r.set(field, format!("frame-ancestors 'none'; report-uri {base}/reporting/resources/report.py?op=put&reportID={id}"));
            r.body = b"{}".to_vec();
        }
        "content-security-policy/reporting/support/redirect-throw-function.sub.py" => {
            r.status = 302;
            r.set("Location", format!(concat!("{}/content-security-policy/reporting/support/throw-function.js?sec", "ret=1234#ref"), py.req.url.origin()));
        }
        "html/semantics/document-metadata/the-meta-element/pragma-directives/attr-meta-http-equiv-refresh/support/refresh.py" => {
            let Some(input) = py.bytes_text("input") else { return false };
            r.set("Refresh", input);
            r.typed("text/html", "<!doctype html>refresh.py\n");
        }
        "html/semantics/forms/form-submission-0/form-echo.py" => {
            let hex = py.req.body.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>();
            r.typed("text/plain", hex.join(" "));
        }
        "html/semantics/forms/form-submission-0/resources/form-submission.py" => {
            let matches = if py.get("query") == Some(b"1") {
                match py.header("content-type").as_deref() {
                    Some("application/x-www-form-urlencoded") => py.req.body == b"foo=bara",
                    Some("text/plain") => py.req.body == b"qux=baz\r\n",
                    _ => py.form("foo").as_deref() == Some(b"bar"),
                }
            } else {
                py.get("expected_body") == Some(py.req.body.as_slice())
            };
            r.typed("text/plain", if matches { "OK" } else { "FAIL" });
        }
        "html/syntax/charset/resources/bogus-charset-http.py" | "html/syntax/charset/resources/bogus-charset-http-valid-meta.py" => {
            r.set("Content-Type", "text/html;charset=this-is-not-a-charset");
            if py.path.ends_with("-valid-meta.py") {
                r.body.extend_from_slice(b"<meta charset=windows-1251>");
            }
            r.body.extend_from_slice(b"\xa2\n");
        }
        "html/syntax/speculative-parsing/resources/stash.py" | "html/syntax/speculative-parsing/expect-no-linked-resources/resources/stash.py" => {
            let (Some(key), Some(action)) = (py.get("uuid"), py.get("action")) else { return false };
            let linked = py.path.contains("/expect-no-linked-resources/");
            let scope = if linked { "/expect-no-linked-resources/".into() } else { py.url_path() };
            if action != b"put" {
                if let Some(Stored::Bytes(bytes)) = py.take_at(scope, key) {
                    r.body = bytes;
                }
            } else if linked {
                py.put_at(scope, key, Stored::Bytes(key.to_vec()));
                r.body = b"ok".to_vec();
            } else {
                // Preserve the actual query encoding, including percent escapes.
                let Some((_, check)) = py.req.url.query().unwrap_or("").split_once("&encodingcheck=") else { return false };
                let mut lines = Vec::new();
                for (key, value) in &py.req.headers {
                    if let Some(name) = ["Origin", "Accept", "Referer"].iter().find(|name| key.eq_ignore_ascii_case(name)) {
                        lines.push(format!("{name}: {value}"));
                    }
                }
                let data = format!("param-encodingcheck: {check}\r\n{}", lines.join("\r\n"));
                py.put_at(scope, key, Stored::Bytes(data.into_bytes()));
            }
        }
        "FileAPI/file/resources/echo-content-escaped.py" => {
            use std::fmt::Write;
            r.set("X-Request-Method", py.method());
            echo_request(py, r, &["Content-Length", "Content-Type"]);
            let mut out = String::new();
            let mut bytes = py.req.body.iter().copied().peekable();
            while let Some(b) = bytes.next() {
                match b {
                    b'\r' if bytes.next_if_eq(&b'\n').is_some() => out.push_str("\r\n"),
                    b'\\' => out.push_str("\\\\"),
                    32..=126 => out.push(char::from(b)),
                    _ => write!(&mut out, "\\x{b:02x}").unwrap(),
                }
            }
            r.typed("text/plain; charset=UTF-8", out);
        }
        "content-security-policy/support/resource.py" => {
            r.set("Access-Control-Allow-Origin", "*");
            r.body = br#"{ "result": "success" }"#.to_vec();
        }
        "content-security-policy/support/echo-policy.py" => {
            let Some(policy) = py.bytes_text("policy") else { return false };
            r.set("Content-Security-Policy", policy);
            r.typed("text/html", "<!DOCTYPE html><title>Echo.</title>");
        }
        "content-security-policy/embedded-enforcement/support/echo-policy-multiple.py" => {
            let Some(id) = py.text("id") else { return false };
            for key in ["policy", "policy2", "policy3"] {
                if let Some(policy) = py.bytes_text(key) {
                    r.add("Content-Security-Policy", policy);
                }
            }
            r.typed("text/html", format!(r#"<!DOCTYPE html><title>This page sets given CSP upon itself.</title>
<body><script nonce="abc">window.top.postMessage({{id:{},loaded:true}}, "*");</script>"#, json_string(&id)));
        }
        "content-security-policy/support/img_no_cache.py" => {
            let Some(id) = py.get("id") else { return false };
            if py.has("report") {
                r.set("Cache-Control", "no-store");
                r.typed("text/plain", py.counted(id).to_string());
            } else {
                py.count(id);
                r.set("Cache-Control", "no-cache");
                py.asset(r, "image/png", "images/blue.png");
            }
        }
        "workers/modules/resources/export-credentials.py" | "workers/modules/resources/postmessage-credentials.py"
        | "workers/modules/resources/export-referrer-checker.py" | "workers/modules/resources/postmessage-referrer-checker.py" => {
            let (key, value) = if py.path.ends_with("-credentials.py") {
                r.set("Access-Control-Allow-Credentials", "true");
                if let Some(origin) = py.header("origin") {
                    r.set("Access-Control-Allow-Origin", origin);
                }
                ("cookie", py.cookie("COOKIE_NAME").unwrap_or_default())
            } else {
                r.set("Access-Control-Allow-Origin", "*");
                ("referrer", py.header_or("referer", ""))
            };
            let value = json_string(&value);
            let script = if py.path.contains("/export-") {
                format!("export const {key} = {value};")
            } else {
                format!("if ('DedicatedWorkerGlobalScope' in self && self instanceof DedicatedWorkerGlobalScope) postMessage({value});\n\
                    else if ('SharedWorkerGlobalScope' in self && self instanceof SharedWorkerGlobalScope) onconnect = e => e.ports[0].postMessage({value});")
            };
            r.typed("text/javascript", script);
        }
        "common/security-features/subresource/referrer.py" => {
            r.typed("text/javascript", format!("window.referrer = '{}'", py.header_or("referer", "")));
        }
        "fetch/origin/resources/referrer-policy.py" => {
            if let Some(policy) = py.text("referrerPolicy") {
                r.set("Referrer-Policy", policy);
            }
            r.typed("text/html", "<meta charset=utf-8>\n<body><script>parent.postMessage('action','*')</script></body>");
        }
        "fetch/cross-origin-resource-policy/resources/hello.py" => {
            r.set("Cross-Origin-Resource-Policy", py.text("corp").unwrap_or_default());
            if let Some(origin) = py.header("origin") {
                r.set("Access-Control-Allow-Origin", origin);
            }
            r.body = b"hello".to_vec();
        }
        "fetch/cross-origin-resource-policy/resources/redirect.py" => {
            r.status = 302;
            r.set("Location", py.text("redirectTo").unwrap_or_default());
            if let Some(corp) = py.text("corp") {
                r.set("Cross-Origin-Resource-Policy", corp);
            }
        }
        "fetch/cross-origin-resource-policy/resources/image.py" => {
            py.asset(r, "", "fetch/cross-origin-resource-policy/resources/green.png");
            r.headers.clear();
            for (param, name) in [("corp", "cross-origin-resource-policy"), ("acao", "access-control-allow-origin"), ("type", "content-type")] {
                if let Some(value) = py.text(param) {
                    r.set(name, value);
                }
            }
        }
        "fetch/nosniff/resources/image.py" => {
            let kind = py.text("type");
            let file = if kind.as_deref().is_some_and(|t| t.contains("svg")) { "images/green-96x96.svg" } else { "images/blue96x96.png" };
            py.asset(r, "", file);
            r.headers.clear();
            r.set("x-content-type-options", "nosniff");
            if let Some(kind) = kind {
                r.set("content-type", kind);
            }
        }
        "fetch/nosniff/resources/js.py" => {
            let kind = py.text("type");
            let tail = if py.get("outcome").unwrap_or(b"f") == b"f" {
                format!("log('FAIL: {}')", kind.as_deref().unwrap_or("Content-Type missing"))
            } else {
                "p()".into()
            };
            r.set("x-content-type-options", "nosniff");
            if let Some(kind) = kind {
                r.set("content-type", kind);
            }
            r.body = format!("// nothing to see here\n{tail}").into_bytes();
        }
        "fetch/content-type/resources/content-type.py" => {
            r.set("X-Content-Type-Options", "nosniff");
            let values: Vec<String> = py.query.iter().filter(|(k, _)| k == b"value").map(|(_, v)| String::from_utf8_lossy(v).into_owned()).collect();
            if py.has("single_header") {
                r.add("Content-Type", values.join(","));
            } else {
                values.iter().for_each(|v| r.add("Content-Type", v));
            }
            r.body = py.get("content").unwrap_or(b"<b>hi</b>\n").to_vec();
        }
        "fetch/metadata/resources/echo-as-json.py" => {
            r.set("Content-Type", "application/json");
            r.set("Access-Control-Allow-Credentials", "true");
            if let Some(origin) = py.header("origin") {
                r.set("Access-Control-Allow-Origin", origin);
            }
            if py.method() != "OPTIONS" {
                r.body = sec_fetch().into_bytes();
            } else if py.header("sec-fetch-mode").as_deref() == Some("cors") {
                r.set("Access-Control-Allow-Methods", "*");
                r.set("Access-Control-Allow-Headers", "*");
            } else {
                r.status = 403;
                r.headers.clear();
            }
        }
        "fetch/metadata/resources/record-header.py" => record_header(py, r, sec_fetch),
        "dom/nodes/Document-contentType/support/contenttype_setter.py" => {
            if let (Some(kind), Some(sub)) = (py.text("type"), py.text("subtype")) {
                if !kind.is_empty() && !sub.is_empty() && !py.has("removeContentType") {
                    r.set("Content-Type", format!("{kind}/{sub}"));
                }
            }
            r.body = match py.text("mime").filter(|m| !m.is_empty()) {
                Some(mime) => format!("<head><meta http-equiv=\"Content-Type\" content=\"{mime}; charset=utf-8\"/></head>"),
                None => "<head></head>".into(),
            }.into_bytes();
        }
        _ => return false,
    }
    true
}

/// `record-header.py`: keeps the `Sec-Fetch-*` of a request under `?file=`, for `?retrieve`.
fn record_header(py: &Py, r: &mut Reply, sec_fetch: impl Fn() -> String) {
    let key = py.get("file").map(<[u8]>::to_vec).or_else(|| py.form("file")).unwrap_or_default();
    if py.has("retrieve") {
        r.body = match py.take(&key) {
            Some(Stored::Bytes(header)) => header,
            _ => b"No header has been recorded".to_vec(),
        };
        return;
    }
    py.put(&key, Stored::Bytes(sec_fetch().into_bytes()));
    r.set("Access-Control-Allow-Origin", "*");
    r.set("Cache-Control", "no-cache, no-store, must-revalidate");
    r.set("Pragma", "no-cache");
    r.set("Expires", "0");
    let is = |prefix: &str| key.starts_with(prefix.as_bytes());
    let files = [("serviceworker", "application/javascript", ""), ("image", "image/png", "media/1x1-green.png"),
        ("sharedworker", "application/javascript", "fetch/metadata/resources/sharedWorker.js"),
        ("font", "application/x-font-ttf", "fonts/Ahem.ttf"), ("audio", "audio/mpeg", "media/sound_5.mp3"),
        ("video", "video/mp4", "media/A4.mp4"), ("redirect", "image/jpeg", "media/1x1-green.png")];
    if let Some((_, content_type, file)) = files.iter().find(|(prefix, ..)| is(prefix)) {
        if file.is_empty() {
            r.set("Content-Type", content_type);
        } else {
            py.asset(r, content_type, file);
        }
        return;
    }
    let inline = [("style", "text/css", "div { }"), ("embed", "text/html", "<html>EMBED!</html>"),
        ("object", "text/html", "<html>EMBED!</html>"), ("text", "text/plain", ""),
        ("worker", "application/javascript", "self.postMessage('loaded');"), ("worklet", "application/javascript", ""),
        ("script", "application/javascript", "void 0;")];
    if let Some((_, content_type, body)) = inline.iter().find(|(prefix, ..)| is(prefix)) {
        r.typed(content_type, *body);
    }
}

#[cfg(test)]
mod tests {
    use crate::cts_web_server::{CtsServeConfig, CtsServer, VirtualFiles};
    use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};

    const SCRIPTS: &str = "html/semantics/scripting-1/the-script-element";

    #[test]
    fn handler_chunks_and_static_pipes_pace_body_writes() {
        use super::{handle, Stash, Trickle};
        use std::time::Duration;

        let mut trickle = Trickle::for_cts();
        let path = "xhr/resources/content-in-chunks.py";
        let url = Url::parse(&format!("http://localhost/{path}?ms=120&chunk=61&chunk=c3a9")).unwrap();
        let req = RawHttpRequest { method: "GET".into(), url, headers: vec![], body: vec![] };
        let res = handle(&Stash::default(), &req, path, 8443, &|_| None, &mut trickle);
        let mut body = Vec::new();
        let mut delays = Vec::new();
        trickle.write(&res.body, &mut body, |d| delays.push(d)).unwrap();
        assert_eq!(body, b"a\xc3\xa9");
        assert_eq!(delays, [Duration::from_millis(120); 2]);

        let mut trickle = Trickle::for_cts();
        trickle.parse("d1:1:r2");
        delays.clear();
        trickle.write(b"ab", &mut std::io::sink(), |d| delays.push(d)).unwrap();
        assert_eq!(delays, [Duration::from_secs(1); 2]);
    }

    #[test]
    fn upload_cookie_and_http_cache_handlers() {
        let mut files = VirtualFiles::new();
        for path in ["xhr/resources/upload.py", "xhr/resources/get-set-cookie.py", "fetch/metadata/resources/record-headers.py", "fetch/http-cache/resources/http-cache.py"] {
            files.insert(path.into(), (b"def main(request, response): pass".to_vec(), "text/plain".into()));
        }
        let server = CtsServer::start(CtsServeConfig { files, wptserve: true, ..Default::default() }).unwrap();
        let transport = server.transport();
        let send = |method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]| {
            let headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            let req = RawHttpRequest { method: method.into(), url: Url::parse(&server.url(path)).unwrap(), headers, body: body.to_vec() };
            transport.round_trip(&req, &NetLimits::default()).unwrap()
        };
        let text = |res: &RawHttpResponse| String::from_utf8(res.body.clone()).unwrap();
        let header = |res: &RawHttpResponse, name: &str| {
            res.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect::<Vec<_>>().join("|")
        };

        let form = b"--B\r\nContent-Disposition: form-data; name=\"z\"\r\n\r\n1\r\n--B\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a.txt\"\r\nContent-Type: text/x\r\n\r\nab\r\ncd\r\n--B\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n2\r\n--B--\r\n";
        let res = send("POST", "xhr/resources/upload.py", &[("Content-Type", "multipart/form-data; boundary=B")], form);
        assert_eq!(text(&res), "a=2,z=1,\nf=a.txt:text/x:6,");
        let res = send("POST", "xhr/resources/upload.py", &[("Content-Type", "application/x-www-form-urlencoded")], b"b=2&a=1+1");
        assert_eq!(text(&res), "a=1 1,b=2,\n");

        // `record-headers.py` hands each recorded field back as the list of its values.
        send("GET", "fetch/metadata/resources/record-headers.py?key=k", &[("Sec-Fetch-Site", "cross-site")], b"");
        let recorded = text(&send("GET", "fetch/metadata/resources/record-headers.py?retrieve&key=k", &[], b""));
        assert!(recorded.contains("\"sec-fetch-site\": [\"cross-site\"]"), "{recorded}");
        let res = send("GET", "xhr/resources/get-set-cookie.py", &[("Cookie", "k=v")], b"");
        assert_eq!((text(&res), header(&res, "set-cookie")), (" k=v".into(), "WK-test=1; Path=/|WK-test-secure=1; Path=/; Secure".into()));

        // [{"response_headers": [["ETag", "\"a\""], ["Expires", 0]]}, {"expected_type": "etag_validated"}]
        let requests = "W3sicmVzcG9uc2VfaGVhZGVycyI6IFtbIkVUYWciLCAiXCJhXCIiXSwgWyJFeHBpcmVzIiwgMF1dfSwgeyJleHBlY3RlZF90eXBlIjogImV0YWdfdmFsaWRhdGVkIn1d";
        let test = "fetch/http-cache/resources/http-cache.py?dispatch=test&uuid=u1";
        let first = send("GET", test, &[("Test-Requests", requests)], b"");
        assert_eq!((first.status, text(&first), header(&first, "server-request-count"), header(&first, "etag")), (200, "u1".into(), "1".into(), "\"a\"".into()));
        assert!(header(&first, "expires").ends_with(" GMT"));
        let second = send("GET", test, &[("Test-Requests", requests), ("If-None-Match", "\"a\"")], b"");
        assert_eq!((second.status, second.body.len(), header(&second, "server-request-count")), (304, 0, "2".into()));
        let state = text(&send("GET", "fetch/http-cache/resources/http-cache.py?dispatch=state&uuid=u1", &[], b""));
        assert!(state.starts_with("[{\"now\": ") && state.contains("\"if-none-match\": \"\\\"a\\\"\""), "{state}");
        assert_eq!(super::http_date(784_111_777), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(super::http_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 GMT");
    }

    #[test]
    fn cors_multipart_cache_and_stash_handlers() {
        let mut files = VirtualFiles::new();
        for path in ["xhr/resources/access-control-allow-lists.py", "xhr/resources/cors-upload-listener-timing.py", "xhr/resources/zlib.py",
            "xhr/resources/form.py", "xhr/resources/auth6/auth.py", "fetch/api/request/resources/cache.py",
            "fetch/origin/resources/redirect-and-stash.py", "fetch/range/resources/long-wav.py", "fetch/range/resources/stash-take.py",
            "fetch/range/resources/partial-text.py", "fetch/metadata/resources/redirect-stashed.py"] {
            files.insert(path.into(), (Vec::new(), "text/plain".into()));
        }
        let server = CtsServer::start(CtsServeConfig { files, wptserve: true, ..Default::default() }).unwrap();
        let transport = server.transport();
        let send = |method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]| {
            let headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            let req = RawHttpRequest { method: method.into(), url: Url::parse(&server.url(path)).unwrap(), headers, body: body.to_vec() };
            transport.round_trip(&req, &NetLimits::default()).unwrap()
        };
        let get = |path: &str| send("GET", path, &[], b"");
        let text = |res: RawHttpResponse| String::from_utf8(res.body).unwrap();
        let header = |res: &RawHttpResponse, name: &str| {
            res.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect::<Vec<_>>().join("|")
        };

        let res = send("OPTIONS", "xhr/resources/access-control-allow-lists.py?origin=http://a&headers=x-test&methods=PUT", &[("X-Test", "1")], b"");
        assert_eq!((header(&res, "access-control-allow-origin"), header(&res, "access-control-allow-headers"), header(&res, "access-control-allow-methods")),
            ("http://a".into(), "x-test".into(), "PUT".into()));
        assert!(text(res).contains("\"x-test\": \"1\""));

        let upload = "xhr/resources/cors-upload-listener-timing.py?id=u&cors=allow";
        send("OPTIONS", upload, &[], b"");
        assert_eq!(text(send("POST", upload, &[], b"data")), "data");
        assert_eq!(text(get("xhr/resources/cors-upload-listener-timing.py?id=u&read")), r#"["OPTIONS", "POST"]"#);
        assert_eq!(text(get("xhr/resources/cors-upload-listener-timing.py?id=u&read")), "[]");

        let res = get("xhr/resources/zlib.py?content=abc");
        assert_eq!(header(&res, "content-encoding"), "deflate");
        assert_eq!(makepad_fast_inflate::inflate::decompress_to_vec_zlib(&res.body).unwrap(), b"abc");

        let form = b"--B\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\nv\r\n--B\r\nContent-Disposition: form-data; name=\"id\"\r\n\r\n7\r\n--B--\r\n";
        let res = send("POST", "xhr/resources/form.py", &[("Content-Type", "multipart/form-data; boundary=B")], form);
        assert_eq!(text(res), "id:7;value:v;", "request.POST reads multipart bodies");

        let res = get("xhr/resources/auth6/auth.py");
        assert_eq!((res.status, header(&res, "status")), (401, "401 Authorization required".into()));
        assert_eq!(text(send("GET", "xhr/resources/auth6/auth.py", &[("Authorization", "Basic dXNyOnNlY3JldA==")], b"")), "usr\nsecret");

        let cache = "fetch/api/request/resources/cache.py?token=c&tag=t&content=hi";
        assert_eq!(header(&get(cache), "etag"), "\"t\"");
        assert_eq!(send("GET", cache, &[("If-None-Match", "\"t\"")], b"").status, 304);
        assert_eq!(text(get("fetch/api/request/resources/cache.py?token=c&querystate")), r#"[{}, {"If-None-Match": "\"t\""}]"#);
        assert_eq!(text(get("fetch/api/request/resources/cache.py?token=c&querystate")), "null");

        let res = send("GET", "fetch/origin/resources/redirect-and-stash.py?stash=s&location=x%3Fy", &[("Origin", "http://o")], b"");
        assert_eq!((res.status, header(&res, "location")), (308, "x?y".into()));
        assert_eq!(text(get("fetch/origin/resources/redirect-and-stash.py?stash=s&dump")), r#"["http://o"]"#);

        let res = send("GET", "fetch/range/resources/long-wav.py?range-received-key=r", &[("Range", "bytes=40-49")], b"");
        assert_eq!((res.status, res.body.len(), header(&res, "content-range")), (206, 10, "bytes 40-49/2400000".into()));
        assert_eq!(&res.body[..4], &2_400_000u32.to_le_bytes(), "the last field of the header");
        assert_eq!(text(get("fetch/range/resources/stash-take.py?key=r")), "\"range-header-received\"");
        let res = send("GET", "fetch/range/resources/partial-text.py", &[("Range", "bytes=2-5")], b"");
        assert_eq!((res.status, header(&res, "content-range"), res.body.len()), (206, "bytes 2-5/100".into(), 3));

        let res = get("fetch/metadata/resources/redirect-stashed.py?location=%5B%22a%22%2C%22b%22%5D");
        assert_eq!((res.status, header(&res, "location")), (302, "a".into()));
        assert_eq!(header(&get("fetch/metadata/resources/redirect-stashed.py"), "location"), "b");
        assert_eq!(get("fetch/metadata/resources/redirect-stashed.py").status, 400);
    }

    #[test]
    fn python_handlers_answer_over_loopback() {
        let mut files = VirtualFiles::new();
        let scripts = ["log.py", "serve-with-content-type.py", "serve-custom-response.py", "moving-between-documents/resources/moving-between-documents-iframe.py"].map(|n| format!("{SCRIPTS}/{n}"));
        let api = ["status", "redirect", "inspect-headers", "echo-header-bytes", "preflight", "stash-put", "stash-take", "trickle", "unknown",
            "stored-credentials/authentication", "stored-credentials/dump-authorization-header"].map(|n| format!("fetch/api/resources/{n}.py"));
        let xhr = ["echo-headers", "content", "inspect-headers", "gzip", "trickle", "content-in-chunks"].map(|n| format!("xhr/resources/{n}.py"));
        let browsers = ["remote-context-helper/resources/executor-window.py", "navigating-across-documents/resources/no-cache-single-redirect.py"]
            .map(|n| format!("html/browsers/browsing-the-web/{n}"));
        let names = ["html/browsers/windows/resources/window-name-stash.py", "url/resources/percent-encoding.py",
            "encoding/resources/single-byte-raw.py", "encoding/resources/text-plain-charset.py", "encoding/resources/json-charset.py",
            "encoding/resources/text-html-meta-charset.py", "cors/resources/cors-makeheader.py", "cors/resources/preflight.py",
            "client-hints/resources/echo-client-hints-received.py", "client-hints/resources/echo-ua-client-hints-received.py",
            "html/syntax/speculative-parsing/resources/stash.py", "FileAPI/file/resources/echo-content-escaped.py",
            "websockets/security/check.py", "websockets/cookies/support/set-cookie.py", "websockets/opening-handshake/resources/redirect_response.py",
            "client-hints/clear-site-data/resources/clear-site-data-iframe.sub.py", "referrer-policy/generic/resources/refresh-policy.py",
            "content-security-policy/reporting/support/not-embeddable-frame.py", "content-security-policy/embedded-enforcement/support/echo-policy-multiple.py",
            "workers/modules/resources/export-credentials.py", "service-workers/service-worker/resources/redirect.py", super::TRACK_CORS,
            "html/semantics/forms/form-submission-0/resources/form-submission.py"].map(str::to_owned);
        for path in scripts.iter().chain(&api).chain(&xhr).chain(&browsers).chain(&names) {
            files.insert(path.clone(), (b"def main(request, response): pass".to_vec(), "text/plain".into()));
        }
        files.insert(format!("{SCRIPTS}/basic.css"), (b"a{}".to_vec(), "text/css".into()));
        let server = CtsServer::start(CtsServeConfig { files, wptserve: true, ..Default::default() }).unwrap();
        let transport = server.transport();
        let send = |method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]| -> Result<RawHttpResponse, NetError> {
            let headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            let req = RawHttpRequest { method: method.into(), url: Url::parse(&server.url(path)).unwrap(), headers, body: body.to_vec() };
            transport.round_trip(&req, &NetLimits::default())
        };
        let get = |path: &str| send("GET", path, &[], b"").unwrap();
        let header = |res: &RawHttpResponse, name: &str| {
            res.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect::<Vec<_>>().join("|")
        };
        let text = |res: RawHttpResponse| String::from_utf8(res.body).unwrap();

        let res = get("encoding/resources/single-byte-raw.py?label=l2&label=ignored");
        assert_eq!(header(&res, "content-type"), "text/plain;charset=l2");
        assert!(res.body.iter().copied().eq(0..255));
        let res = get("encoding/resources/text-plain-charset.py?label=windows-1252");
        assert_eq!(header(&res, "content-type"), "text/plain;charset=windows-1252");
        assert_eq!(res.body, b"hello encoding");
        assert_eq!(get("encoding/resources/text-html-meta-charset.py?label=l2").body, br#"<meta charset="l2">hello encoding"#);
        assert_eq!(text(get("encoding/resources/json-charset.py?charset=windows-1251")), r#"{"text":"☃é"}"#);
        let res = get("url/resources/percent-encoding.py?value=8J+YgA==&encoding=big5");
        assert_eq!(header(&res, "content-type"), "text/html;charset=big5");
        assert!(text(res).contains("?&#x1F600;#&#x1F600;"));

        let res = send("OPTIONS", "cors/resources/cors-makeheader.py?location=/foo&preflight=204&token=t&methods=PUT",
            &[("Origin", "https://a.test")], b"").unwrap();
        assert_eq!(res.status, 204);
        assert_eq!(header(&res, "access-control-allow-methods"), "PUT");
        assert_eq!(header(&res, "location"), "");
        assert_eq!(text(get("cors/resources/cors-makeheader.py?check=keep&token=t")), "1");
        assert_eq!(text(get("cors/resources/cors-makeheader.py?check&token=t")), "1");
        assert_eq!(text(get("cors/resources/cors-makeheader.py?check&token=t")), "0");
        let res = send("GET", "cors/resources/cors-makeheader.py?origin2=*&location=/foo&get_value=a+b",
            &[("Origin", "https://a.test")], b"").unwrap();
        assert_eq!(header(&res, "access-control-allow-origin"), "https://a.test|*");
        assert_eq!(header(&res, "location"), "/foo");
        assert!(text(res).contains(r#""get_value": "a b""#));
        assert_eq!(send("OPTIONS", "cors/resources/preflight.py", &[], b"").unwrap().status, 400);
        let hints = [("Sec-CH-Device-Memory", "4"), ("DPR", "2"), ("Sec-CH-UA", "test")];
        let res = send("GET", "client-hints/resources/echo-client-hints-received.py", &hints, b"").unwrap();
        assert_eq!(header(&res, "device-memory-received"), "4");
        assert_eq!(header(&res, "dpr-deprecated-received"), "2");
        assert_eq!(header(&res, "dpr-received"), "");
        let res = send("GET", "client-hints/resources/echo-ua-client-hints-received.py", &hints, b"").unwrap();
        assert_eq!(header(&res, "sec-ch-ua-received"), "test");
        assert_eq!(get("websockets/security/check.py").body, b"PASS");
        assert_eq!(send("GET", "websockets/security/check.py", &[("Sec-WebSocket-Key", "k")], b"").unwrap().body, b"FAIL");
        let cookie = get("websockets/cookies/support/set-cookie.py?a%3Db+c%3B%20HttpOnly");
        assert_eq!(header(&cookie, "set-cookie"), "a=b+c; HttpOnly");
        let moved = get("websockets/opening-handshake/resources/redirect_response.py");
        assert_eq!((moved.status, header(&moved, "location")), (301, "/echo".into()));
        let frame = text(get("client-hints/clear-site-data/resources/clear-site-data-iframe.sub.py?target=cookies"));
        assert!(frame.contains("https://localhost:") && !frame.contains("{{"));
        let refresh = get("referrer-policy/generic/resources/refresh-policy.py?policy=origin&url=%2Fnext");
        assert_eq!(header(&refresh, "referrer-policy"), "origin");
        assert_eq!(header(&refresh, "refresh"), "0; url=/next");
        let frame = get("content-security-policy/reporting/support/not-embeddable-frame.py?reportID=i&reportOnly=true");
        assert!(header(&frame, "content-security-policy-report-only").ends_with("&reportID=i"));
        assert_eq!(header(&frame, "content-security-policy"), "");
        let res = get("content-security-policy/embedded-enforcement/support/echo-policy-multiple.py?id=i&policy=a&policy3=b");
        assert_eq!(header(&res, "content-security-policy"), "a|b");
        let res = send("GET", "workers/modules/resources/export-credentials.py", &[("Cookie", "COOKIE_NAME=sent")], b"").unwrap();
        assert!(text(res).contains(r#"cookie = "sent""#));
        let res = get("service-workers/service-worker/resources/redirect.py?Redirect=/x&Status=307&ACAOrigin=a,b");
        assert_eq!((res.status, header(&res, "access-control-allow-origin")), (307, "a|b".into()));
        get("html/syntax/speculative-parsing/resources/stash.py?action=put&uuid=x&encodingcheck=%E9");
        assert!(text(get("html/syntax/speculative-parsing/resources/stash.py?action=take&uuid=x")).starts_with("param-encodingcheck: %E9\r\n"));
        assert!(get("html/syntax/speculative-parsing/resources/stash.py?action=take&uuid=x").body.is_empty());
        let res = send("POST", "FileAPI/file/resources/echo-content-escaped.py", &[], b"a\r\n\\\n\xff").unwrap();
        assert_eq!(res.body, b"a\r\n\\\\\\x0a\\xff");
        let track = |q: &str| format!("{}?id=k&{q}", super::TRACK_CORS);
        let res = send("GET", &track("redirect=/next"), &[("Origin", "https://a.test"), ("Cookie", "k=yes")], b"").unwrap();
        assert_eq!(res.status, 302);
        assert!(get(&track("")).body.starts_with(b"WEBVTT"));
        assert_eq!(text(get(&track("read"))), "cors = https://a.test | cookie = yes\ncors = no | cookie = no");
        assert_eq!(get(&track("read")).status, 404);
        let submit = "html/semantics/forms/form-submission-0/resources/form-submission.py?expected_body=a%3Db";
        assert_eq!(send("POST", submit, &[], b"a=b").unwrap().body, b"OK");
        assert_eq!(send("POST", submit, &[], b"a=c").unwrap().body, b"FAIL");

        let res = get("fetch/api/resources/status.py?code=418&content=a+b%21&type=x/y");
        assert_eq!((res.status, header(&res, "content-type"), header(&res, "x-request-method")), (418, "x/y".into(), "GET".into()));
        assert_eq!(res.body, b"a b!");

        let res = get("fetch/api/resources/redirect.py?redirect_status=307&location=status.py&token=t1");
        assert_eq!(res.status, 307);
        assert_eq!(header(&res, "location"), "status.py?redirect_status=307&location=status.py&token=t1&count=1");
        assert!(header(&get("fetch/api/resources/redirect.py?location=x&token=t1"), "location").ends_with("&count=2"), "the stash counts");

        let res = send("GET", "fetch/api/resources/inspect-headers.py?headers=X-Ask|Content-Length|X-None&cors", &[("Origin", "http://a"), ("X-Ask", "yes")], b"").unwrap();
        assert_eq!((header(&res, "x-request-X-Ask"), header(&res, "x-request-content-length")), ("yes".into(), String::new()), "a GET names no length");
        assert_eq!(header(&res, "access-control-allow-origin"), "http://a");
        let res = send("POST", "xhr/resources/inspect-headers.py?filter_name=content-length", &[], b"").unwrap();
        assert_eq!(text(res), "Content-Length: 0\n");
        let echoed = text(send("GET", "xhr/resources/echo-headers.py", &[("X-Test", "a b")], b"").unwrap());
        assert!(echoed.contains("\nX-Test: a b\n") && echoed.ends_with("\n\n"), "{echoed}");
        let fields = [("X-Test", "caf\u{c3}\u{a9}")];
        assert_eq!(send("GET", "fetch/api/resources/echo-header-bytes.py?headers=x-test", &fields, b"").unwrap().body, b"x-test: 636166c3a9");
        assert_eq!(send("GET", "xhr/resources/inspect-headers.py?filter_name=x-test", &fields, b"").unwrap().body, b"X-Test: caf\xc3\xa9\n");
        let auth = "fetch/api/resources/stored-credentials/authentication.py";
        assert_eq!(get(auth).status, 401);
        let credentials = [("Authorization", "Basic dXNlcjpwYXNzd29yZA==")];
        assert_eq!(send("GET", auth, &credentials, b"").unwrap().status, 200);
        let dump = "fetch/api/resources/stored-credentials/dump-authorization-header.py";
        assert_eq!(get(dump).body, b"none");
        assert_eq!(text(send("GET", dump, &credentials, b"").unwrap()), credentials[0].1);

        // Any method reaches the handler, with its body.
        let res = send("CHICKEN", "xhr/resources/content.py?response_charset_label=utf-8", &[("Content-Type", "t/u")], b"egg").unwrap();
        assert_eq!((header(&res, "content-type"), header(&res, "x-request-content-type")), ("text/plain;charset=utf-8".into(), "t/u".into()));
        assert_eq!((header(&res, "x-request-method"), res.body.as_slice()), ("CHICKEN".into(), b"egg".as_slice()));
        assert_eq!(get("xhr/resources/content.py?content=%ff%00").body, [0xff, 0], "query values are bytes");

        let res = send("OPTIONS", "fetch/api/resources/preflight.py?token=p&max_age=1", &[("Access-Control-Request-Method", "PUT"), ("Accept", "*/*")], b"").unwrap();
        assert_eq!((res.status, header(&res, "access-control-max-age")), (200, "1".into()));
        assert_eq!(header(&get("fetch/api/resources/preflight.py?token=p"), "x-did-preflight"), "1");

        let res = get("xhr/resources/gzip.py?content=abc");
        assert_eq!((header(&res, "content-encoding"), makepad_fast_inflate::inflate::decompress_to_vec(&res.body[10..res.body.len() - 8]).unwrap()), ("gzip".into(), b"abc".to_vec()));
        let frame = text(get(&format!("{SCRIPTS}/moving-between-documents/resources/moving-between-documents-iframe.py?inlineOrExternal=external&type=module&result=parse-error")));
        assert!(frame.contains("postMessage(\"fox\"") && frame.contains("type=\"module\" src=\"slow-flag-setter.py?result=parse-error\""), "{frame}");

        assert_eq!(get("fetch/api/resources/stash-put.py?key=k&value=v%22").body, b"done");
        assert_eq!(get("fetch/api/resources/stash-take.py?key=k").body, br#""v\"""#);
        assert_eq!(get("fetch/api/resources/stash-take.py?key=k").body, b"null", "a take removes");

        assert_eq!(get("fetch/api/resources/trickle.py?ms=1&count=3").body, b"TEST_TRICKLE\n".repeat(3));
        let stream = get("xhr/resources/trickle.py?ms=0&count=2");
        assert_eq!(stream.body, b"TEST_TRICKLE\n".repeat(2));
        assert_eq!(header(&stream, "content-length"), "");
        let fixed = get("xhr/resources/trickle.py?ms=0&count=2&specifylength=1");
        assert_eq!(header(&fixed, "content-length"), fixed.body.len().to_string());
        assert_eq!(fixed.body, stream.body);
        let chunks = get("xhr/resources/content-in-chunks.py?ms=0&chunk=61&chunk=c3a9");
        assert_eq!(header(&chunks, "transfer-encoding"), "chunked");
        assert_eq!(chunks.body, b"a\xc3\xa9");
        assert_eq!(text(get(&format!("{SCRIPTS}/log.py?sec=0&id=7"))), "log('7')");
        let res = get(&format!("{SCRIPTS}/serve-with-content-type.py?fn=basic.css&ct=text/css%3Bfoo=bar"));
        assert_eq!((header(&res, "content-type"), res.body.as_slice()), ("text/css;foo=bar".into(), b"a{}".as_slice()));

        let custom = |query: &str| send("GET", &format!("{SCRIPTS}/serve-custom-response.py?key=c{query}"), &[], b"");
        custom("&action=set&network-error=true").unwrap();
        assert!(custom("").is_err(), "a dropped response is a network error");
        assert_eq!(custom("&action=stat").unwrap().body, b"1", "and it reached the handler once");

        // A pipe applies, header caching is the handler's own, and a missing handler says so.
        let res = get("fetch/api/resources/status.py?pipe=header(X-Piped,1)");
        assert_eq!((header(&res, "x-piped"), header(&res, "cache-control")), ("1".into(), String::new()));
        const BROWSERS: &str = "html/browsers/browsing-the-web";
        let page = text(send("GET", &format!("{BROWSERS}/remote-context-helper/resources/executor-window.py?uuid=u1&script=a.js&startOn=pageshow&status=201"), &[("X-Test", "</p>")], b"").unwrap());
        assert!(page.contains("<script src='a.js'></script>") && page.contains("requestExecutor(\"u1\", \"pageshow\");"), "{page}");
        assert!(page.contains("window.__requestHeaders.append(\"x-test\", \"<\\/p>\");"), "{page}");
        let redirect = format!("{BROWSERS}/navigating-across-documents/resources/no-cache-single-redirect.py?uuid=r1&location=there");
        assert_eq!(get(&redirect).status, 302);
        assert_eq!(get(&redirect).body, b"No redirect");
        let names = "html/browsers/windows/resources/window-name-stash.py?id=n";
        send("POST", &format!("{names}&value=w"), &[], b"").unwrap();
        assert_eq!((get(names).body, get(names).body), (b"w".to_vec(), b"NONE".to_vec()));

        assert_eq!(get("fetch/api/resources/unknown.py").status, 500);
        assert_eq!(get("fetch/api/resources/absent.py").status, 404);
    }
}
