#![forbid(unsafe_code)]

//! WPT response headers and byte-preserving template expansion.
use crate::http_server::LoopbackPorts;
use makepad_compact_str::CompactStr;
use makepad_web_net::{Headers, RawHttpRequest};
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The host names a server's `{{host}}`, `{{hosts[..][..]}}` and `{{domains[..]}}` templates name.
#[derive(Clone, Copy)]
pub(crate) struct Hosts {
    pub main: &'static str,
    pub alt: &'static str,
    /// The domain `{{hosts[alt][<prefix>]}}` prefixes: `alt` itself, unless that is an IP address.
    pub alt_domain: &'static str,
}

impl Hosts {
    pub const WPT: Hosts = Hosts { main: "wpt.test", alt: "not-wpt.test", alt_domain: "not-wpt.test" };

    /// Only WPT's configured labels resolve, with or without the dot that ends a full name.
    /// Templates also name deliberately missing hosts.
    pub fn serves(&self, host: &str) -> bool {
        let host = host.strip_suffix('.').unwrap_or(host);
        let configured = |label: &str| matches!(label, "www" | "www1" | "www2" | "xn--n8j6ds53lwwkrqhv28a" | "xn--lve-6lad");
        host == self.alt || [self.main, self.alt_domain].into_iter().any(|base| {
            host == base || host.strip_suffix(base).and_then(|s| s.strip_suffix('.')).is_some_and(|s| s.split('.').all(configured))
        })
    }

    /// `<prefix>.<domain>`, with the internationalized labels the WPT templates name in Punycode.
    fn subdomain(domain: &str, prefix: &str) -> String {
        let labels = prefix.split('.').map(|label| match label {
            "élève" => "xn--lve-6lad",
            "天気の良い日" => "xn--n8j6ds53lwwkrqhv28a",
            other => other,
        });
        labels.chain([domain]).collect::<Vec<_>>().join(".")
    }

    fn main_name(&self, prefix: &str) -> String {
        if prefix.is_empty() { self.main.into() } else { Self::subdomain(self.main, prefix) }
    }

    fn alt_name(&self, prefix: &str) -> String {
        if prefix.is_empty() { self.alt.into() } else { Self::subdomain(self.alt_domain, prefix) }
    }
}

/// A fresh version 4 UUID: a counter hashed under one per-process random key. (A `RandomState`
/// per call would not do: neighbouring ones are related and can hash neighbours alike.)
pub(crate) fn uuid() -> String {
    static KEY: OnceLock<RandomState> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let key = KEY.get_or_init(RandomState::new);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let (a, b) = (key.hash_one((n, 0u8)), key.hash_one((n, 1u8)));
    format!("{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xffff, a & 0xfff,
        0x8000 | ((b >> 48) & 0x3fff), b & 0xffff_ffff_ffff)
}

pub(crate) struct Context<'a> {
    pub req: &'a RawHttpRequest,
    pub path: &'a str,
    pub hosts: Hosts,
    pub ports: LoopbackPorts,
    pub query: Vec<(CompactStr, CompactStr)>,
}

pub(crate) fn set(headers: &mut Headers, name: &str, value: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    headers.push((name.into(), value.into()));
}

impl Context<'_> {
    pub fn param(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub fn header(&self, key: &str) -> Option<&str> {
        self.req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    fn replacement(&self, field: &str) -> Option<String> {
        if let Some(args) = field.strip_prefix("header_or_default(").and_then(|f| f.strip_suffix(')')) {
            let (key, default) = args.split_once(',')?;
            return Some(self.header(key.trim()).unwrap_or(default.trim()).into());
        }
        let url = &self.req.url;
        let mut parts = field.split('[');
        let name = parts.next()?;
        let args: Vec<_> = parts.map(|arg| arg.strip_suffix(']')).collect::<Option<_>>()?;
        let hosts = &self.hosts;
        Some(match (name, args.as_slice()) {
            ("host", []) => hosts.main.into(),
            ("domains", [prefix]) | ("hosts", ["", prefix]) => hosts.main_name(prefix),
            ("hosts", ["alt", prefix]) => hosts.alt_name(prefix),
            ("uuid()", []) => uuid(),
            ("ports", [scheme, index]) => self.ports.named(scheme, index.parse().ok()?)?.to_string(),
            ("GET", [key]) => self.param(key).unwrap_or("").into(),
            ("headers", [key]) => self.header(key).unwrap_or("").into(),
            ("location", ["scheme"]) => url.scheme().into(),
            ("location", ["host"]) => url.origin().to_string().split_once("://")?.1.into(),
            ("location", ["hostname"]) => url.host()?.to_string(),
            ("location", ["port"]) => url.effective_port()?.to_string(),
            ("location", ["server" | "origin"]) => url.origin().to_string(),
            ("location", ["path" | "pathname"]) => url.path().into(),
            _ => return None,
        })
    }

    pub fn substitute(&self, src: &[u8]) -> Vec<u8> {
        let mut rest = src;
        let mut out = Vec::with_capacity(src.len());
        // `{{$name:expr}}` binds the value of `expr` for later `{{$name}}` fields.
        let mut bound: HashMap<&str, String> = HashMap::new();
        while let Some(open) = rest.windows(2).position(|w| w == b"{{") {
            let Some(close) = rest[open+2..].windows(2).position(|w| w == b"}}") else { break };
            let end = open + 2 + close;
            out.extend_from_slice(&rest[..open]);
            let value = std::str::from_utf8(&rest[open+2..end]).ok().and_then(|k| {
                let k = k.trim();
                let Some(variable) = k.strip_prefix('$') else { return self.replacement(k) };
                let Some((name, expression)) = variable.split_once(':') else { return bound.get(variable).cloned() };
                let value = self.replacement(expression.trim())?;
                bound.insert(name, value.clone());
                Some(value)
            });
            if let Some(value) = value { out.extend_from_slice(value.as_bytes()); }
            else { out.extend_from_slice(&rest[open..end+2]); }
            rest = &rest[end+2..];
        }
        out.extend_from_slice(rest);
        out
    }
}

// Directory inheritance is shared by many requests. Cache templates, never their request-specific values.
#[derive(Default)]
pub(crate) struct Sidecars(Mutex<HashMap<String, Arc<Headers>>>);

/// The `Name: value` lines of a `.headers` file.
pub(crate) fn header_lines(bytes: &[u8]) -> Headers {
    String::from_utf8_lossy(bytes).lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        Some((key.trim().into(), value.trim().into()))
    }).collect()
}

impl Sidecars {
    /// `<name>.sub.headers` when there is one, else `<name>.headers`.
    fn read(file: &impl Fn(&str) -> Option<Vec<u8>>, name: &str) -> Headers {
        file(&format!("{name}.sub.headers")).or_else(|| file(&format!("{name}.headers")))
            .map_or_else(Vec::new, |bytes| header_lines(&bytes))
    }

    /// Sets the headers of `ctx.path`: those of each ancestor's `__dir__.headers`, root first,
    /// then the file's own. A later file replaces the names it lists. `file` reads a served path.
    pub fn apply(&self, file: impl Fn(&str) -> Option<Vec<u8>>, ctx: &Context<'_>, headers: &mut Headers) {
        let path = ctx.path.trim_start_matches('/');
        let mut merge = |fields: &Headers| {
            for (key, _) in fields { headers.retain(|(k, _)| !k.eq_ignore_ascii_case(key)); }
            for (key, value) in fields {
                let value = ctx.substitute(value.as_bytes());
                headers.push((key.clone(), String::from_utf8_lossy(&value).into()));
            }
        };
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let saved = self.0.lock().unwrap().get(dir).cloned();
        let inherited = saved.unwrap_or_else(|| {
            let mut fields = Self::read(&file, "__dir__");
            for (i, _) in path.match_indices('/') {
                let child = Self::read(&file, &format!("{}/__dir__", &path[..i]));
                for (key, _) in &child { fields.retain(|(k, _)| !k.eq_ignore_ascii_case(key)); }
                fields.extend(child);
            }
            let fields = Arc::new(fields);
            self.0.lock().unwrap().insert(dir.into(), Arc::clone(&fields));
            fields
        });
        merge(&inherited);
        merge(&Self::read(&file, path));
    }
}
