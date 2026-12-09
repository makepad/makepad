//! Opt-in browser diagnostics. Format metadata only after checking the gate.
#![forbid(unsafe_code)]

use crate::Url;
use std::fmt::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

static DIAG_ENABLED: AtomicBool = AtomicBool::new(false);
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);
static CAPTURE_LOCK: Mutex<()> = Mutex::new(());
static CAPTURE: Mutex<Option<Vec<String>>> = Mutex::new(None);

pub fn set_diag_enabled(enabled: bool) { DIAG_ENABLED.store(enabled, Ordering::Relaxed); }
#[inline]
pub fn diag_enabled() -> bool { DIAG_ENABLED.load(Ordering::Relaxed) }
pub fn next_conn_id() -> u64 { NEXT_CONN.fetch_add(1, Ordering::Relaxed) }

fn query_len(out: &mut String, query: Option<&str>) {
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        let _ = write!(out, "?qlen={}", q.len());
    }
}

pub fn sanitize_url(url: &Url) -> String {
    if url.scheme() == "about" { return format!("about:{}", url.path()); }
    if url.has_opaque_path() || matches!(url.scheme(), "data" | "blob") {
        return format!("{}:{}B", url.scheme(), url.path().len());
    }
    let mut result = format!("{}://", url.scheme());
    if let Some(host) = url.host() { let _ = write!(result, "{host}"); }
    if let Some(port) = url.port() { let _ = write!(result, ":{port}"); }
    result.push_str(url.path());
    query_len(&mut result, url.query());
    result
}

pub fn sanitize_url_str(raw: &str) -> String {
    if let Ok(url) = Url::parse(raw) { return sanitize_url(&url); }
    let raw = raw.split('#').next().unwrap_or_default();
    let (path, query) = raw.split_once('?').map_or((raw, None), |(p, q)| (p, Some(q)));
    let mut out = String::new();
    if let Some((scheme, rest)) = path.split_once("://") {
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let host = authority.rsplit('@').next().unwrap_or_default();
        let _ = write!(out, "{scheme}://{host}{path}");
    } else if let Some((scheme, _)) = path.split_once(':') {
        return format!("<opaque>:{}B", raw.len().saturating_sub(scheme.len() + 1));
    } else {
        out.push_str(path.rsplit('@').next().unwrap_or_default());
    }
    query_len(&mut out, query);
    out
}

pub fn cookie_names_only(header: &str) -> String {
    let mut names = String::new();
    for (name, _) in header.split(';').filter_map(|s| s.split_once('=')) {
        append_cookie_name(&mut names, name.trim());
    }
    names
}

pub(crate) fn append_cookie_name(names: &mut String, name: &str) {
    if name.is_empty() { return; }
    if !names.is_empty() { names.push(','); }
    names.push_str(if crate::http::token(name) { name } else { "<invalid>" });
}

fn delimiter(b: u8) -> bool {
    b.is_ascii_whitespace() || b"'\")]>,;".contains(&b)
}
fn key_byte(b: u8) -> bool { b.is_ascii_alphanumeric() || b"_.-".contains(&b) }

/// Scrub recognizable URL, query and assignment tokens without re-scanning their replacements.
pub fn sanitize_diag_text(raw: &str, max_chars: usize) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let tail = &raw[i..];
        let b = bytes[i];
        if ["https://", "http://", "wss://", "ws://", "ftp://", "file://", "data:", "blob:"]
            .iter().any(|p| tail.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p))) {
            let end = tail.bytes().position(delimiter).unwrap_or(tail.len());
            out.push_str(&sanitize_url_str(&tail[..end]));
            i += end;
            continue;
        }
        if b == b'?' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphanumeric() || b"_%".contains(b)) {
            let token = &tail[1..];
            let end = token.bytes().position(|b| b == b'#' || delimiter(b)).unwrap_or(token.len());
            query_len(&mut out, Some(&token[..end]));
            i += end + 1;
            if bytes.get(i) == Some(&b'#') {
                i += bytes[i..].iter().position(|&b| delimiter(b)).unwrap_or(bytes.len() - i);
            }
            continue;
        }
        if key_byte(b) && (i == 0 || bytes[i-1].is_ascii_whitespace() || b";,([{:\"'".contains(&bytes[i-1])) {
            let end = i + tail.bytes().take_while(|&b| key_byte(b)).count();
            if bytes.get(end) == Some(&b'=') && bytes.get(end + 1)
                .is_some_and(|b| !b.is_ascii_whitespace() && !b"=>".contains(b)) {
                out.push_str(&raw[i..end]);
                out.push_str("=<redacted>");
                let value = end + 1;
                i = if bytes[value] == b'"' {
                    bytes[value+1..].iter().position(|&b| b == b'"').map_or(bytes.len(), |n| value + n + 2)
                } else {
                    value + bytes[value..].iter().position(|&b| b.is_ascii_whitespace() || b";,)]}>'\"".contains(&b))
                        .unwrap_or(bytes.len() - value)
                };
                continue;
            }
        }
        let ch = tail.chars().next().unwrap();
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            ch if ch.is_control() => (),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    if out.chars().nth(max_chars).is_some() {
        let suffix = max_chars.min(3);
        out = out.chars().take(max_chars - suffix).collect();
        out.push_str(&"..."[..suffix]);
    }
    out
}

pub fn tls_cipher_name(code: u16) -> &'static str {
    match code {
        0x1301 => "TLS_AES_128_GCM_SHA256", 0x1302 => "TLS_AES_256_GCM_SHA384",
        0x1303 => "TLS_CHACHA20_POLY1305_SHA256", 0 => "none", _ => "unknown",
    }
}

pub fn tls_version_name(version: u16) -> &'static str {
    match version { 0x0304 => "TLS1.3", 0x0303 => "TLS1.2", 0 => "none", _ => "unknown" }
}

pub fn emit(line: fmt::Arguments<'_>) {
    if !diag_enabled() { return; }
    let msg: String = line.to_string().chars().take(320).map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c }).collect();
    let line = format!("[browser:diag] {msg}");
    if let Some(lines) = CAPTURE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        lines.push(line);
    } else {
        println!("{line}");
    }
}

pub fn capture_diag<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    let _lock = CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_diag_enabled(self.0);
            *CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _restore = Restore(diag_enabled());
    *CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    set_diag_enabled(true);
    let result = f();
    let lines = CAPTURE.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap();
    (result, lines)
}

use crate::{CookieSetOutcome, FetchMetadata, FetchRequest, NetError, NetTiming, RawHttpRequest, RawHttpResponse};
use crate::http::values;

// Alt-Svc uses assignments as syntax. Keep recognized protocol metadata readable
// without copying arbitrary extension parameters from the server to stdout.
fn alt_svc_value(header: &str) -> &str {
    if header.trim() == "clear" { return "clear"; }
    for entry in header.split(',') {
        let mut fields = entry.split(';').map(str::trim);
        let Some((protocol, quoted)) = fields.next().and_then(|v| v.split_once('=')) else { return "<redacted>"; };
        let Some((host, port)) = quoted.trim().strip_prefix('"').and_then(|v| v.strip_suffix('"'))
            .and_then(|v| v.rsplit_once(':')) else { return "<redacted>"; };
        if !crate::http::token(protocol.trim()) || port.parse::<u16>().is_err()
            || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b)) {
            return "<redacted>";
        }
        if !fields.all(|field| field.split_once('=').is_some_and(|(key, v)|
            matches!(key.trim(), "ma" | "persist") && v.trim().parse::<u64>().is_ok())) {
            return "<redacted>";
        }
    }
    header
}

pub(crate) struct Hop {
    destination: &'static str,
    mode: &'static str,
    index: usize,
    method: String,
    url: String,
    result: String,
}

impl Hop {
    pub(crate) fn new(req: &FetchRequest, meta: &FetchMetadata) -> Self {
        Self { destination: meta.destination.as_str(), mode: crate::client::mode_token(req.mode), index: 0,
            method: String::new(), url: String::new(), result: String::new() }.first(&req.method, &req.url)
    }

    fn first(mut self, method: &str, url: &Url) -> Self {
        self.advance(method, url);
        self
    }

    pub(crate) fn advance(&mut self, method: &str, url: &Url) {
        self.index += 1;
        self.method = if crate::http::token(method) { method.to_owned() } else { "<invalid>".into() };
        self.url = sanitize_url(url);
        self.result.clear();
    }

    pub(crate) fn received(&mut self, req: &RawHttpRequest, res: &RawHttpResponse, timing: NetTiming) {
        let proto = timing.protocol.as_str();
        let proto = if proto.is_empty() { "unknown" } else { proto };
        let reuse = if timing.connection_reused { "reused" } else { "new" };
        let count = values(&req.headers, "cookie").flat_map(|v| v.split(';')).filter(|v| !v.trim().is_empty()).count();
        let _ = write!(self.result, "status={} proto={proto} conn={reuse}#{} tls={}/{} ttfb={}ms total={}ms ck={count}",
            res.status, timing.conn_id, tls_version_name(timing.tls_version), tls_cipher_name(timing.tls_cipher),
            timing.ttfb_us / 1000, timing.total_us / 1000);
        if let Some(loc) = values(&res.headers, "location").next() {
            let loc = Url::parse_with_base(loc, &req.url).map(|u| sanitize_url(&u)).unwrap_or_else(|_| sanitize_url_str(loc));
            let _ = write!(self.result, " loc={loc}");
        }
        if let Some(alt) = values(&res.headers, "alt-svc").next() {
            let _ = write!(self.result, " alt-svc={}", alt_svc_value(alt));
        }
    }

    pub(crate) fn success(&self) { self.log(format_args!("{}", self.result)); }
    pub(crate) fn error(&self, err: &NetError) { self.log(format_args!("ERR {}", sanitize_diag_text(&err.to_string(), 160))); }
    fn log(&self, result: fmt::Arguments<'_>) {
        emit(format_args!("net dest={} mode={} hop={} {} {} -> {result}", self.destination, self.mode, self.index, self.method, self.url));
    }
}

pub(crate) fn nav_headers(req: &RawHttpRequest, jar_names: Option<&str>, dest: crate::RequestDestination, profile: crate::WireProfile) {
    let get = |name| values(&req.headers, name).next().unwrap_or("-");
    let referer = sanitize_url_str(get("referer"));
    let cookies = jar_names.map(std::borrow::Cow::Borrowed).unwrap_or_else(|| cookie_names_only(get("cookie")).into());
    let header = |name, default, limit| {
        let v = get(name);
        if v == default { std::borrow::Cow::Borrowed(v) } else { sanitize_diag_text(v, limit).into() }
    };
    emit(format_args!("nav-hdrs {} {} site={} mode={} dest={} user={} referer={referer} prio={} accept={} ae={} cookies=[{cookies}]",
        req.method, sanitize_url(&req.url), get("sec-fetch-site"), get("sec-fetch-mode"), get("sec-fetch-dest"),
        get("sec-fetch-user"), header("priority", dest.priority(profile), 48), header("accept", dest.accept_for(profile), 128), get("accept-encoding")));
}

pub(crate) fn set_cookie(url: &Url, outcome: &CookieSetOutcome) {
    let result = match outcome.rejected {
        Some(reason) => format!("REJECT({reason:?})"),
        None if outcome.expired => "EXPIRED".into(),
        None => "OK".into(),
    };
    emit(format_args!("set-cookie {} name={} dom={}(ho={}) path={} ss={:?} sec={} http={} part={} -> {result}",
        sanitize_url(url), sanitize_diag_text(&outcome.name, 96), sanitize_diag_text(&outcome.domain, 96), u8::from(outcome.host_only),
        sanitize_url_str(&outcome.path), outcome.same_site, u8::from(outcome.secure), u8::from(outcome.http_only), u8::from(outcome.partitioned)));
}

pub fn resource_failure(kind: &str, url: &Url, detail: &str) {
    emit(format_args!("res-fail kind={kind} url={} detail={}", sanitize_url(url), sanitize_diag_text(detail, 160)));
}
