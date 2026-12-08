#![forbid(unsafe_code)]

//! WPT response headers and byte-preserving template expansion.
use crate::{http_server::LoopbackPorts, WptFsTransport};
use makepad_web_net::{Headers, RawHttpRequest};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub(crate) struct Context<'a> {
    pub req: &'a RawHttpRequest,
    pub path: &'a str,
    pub ports: LoopbackPorts,
    pub query: Vec<(String, String)>,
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
        let url = &self.req.url;
        let mut parts = field.split('[');
        let name = parts.next()?;
        let args: Vec<_> = parts.map(|arg| arg.strip_suffix(']')).collect::<Option<_>>()?;
        let host = |base: &str, prefix: &str| if prefix.is_empty() { base.into() } else { format!("{prefix}.{base}") };
        Some(match (name, args.as_slice()) {
            ("host", []) => "wpt.test".into(),
            ("domains", [prefix]) | ("hosts", ["", prefix]) => host("wpt.test", prefix),
            ("hosts", ["alt", prefix]) => host("not-wpt.test", prefix),
            ("ports", ["http" | "https", index]) => match *index {
                "0" => self.ports.http_0, "1" => self.ports.http_1, _ => return None,
            }.to_string(),
            ("GET", [key]) => self.param(key).unwrap_or("").into(),
            ("headers", [key]) => self.header(key).unwrap_or("").into(),
            ("location", ["scheme"]) => url.scheme().into(),
            ("location", ["host"]) => url.origin().to_string().split_once("://")?.1.into(),
            ("location", ["server" | "origin"]) => url.origin().to_string(),
            ("location", ["path" | "pathname"]) => url.path().into(),
            _ => return None,
        })
    }

    pub fn substitute(&self, src: &[u8]) -> Vec<u8> {
        let mut rest = src;
        let mut out = Vec::with_capacity(src.len());
        while let Some(open) = rest.windows(2).position(|w| w == b"{{") {
            let Some(close) = rest[open+2..].windows(2).position(|w| w == b"}}") else { break };
            let end = open + 2 + close;
            out.extend_from_slice(&rest[..open]);
            let value = std::str::from_utf8(&rest[open+2..end]).ok().and_then(|k| self.replacement(k.trim()));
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

impl Sidecars {
    fn read(fs: &WptFsTransport, path: &str) -> Headers {
        let Some((bytes, _)) = fs.resolve(path) else { return Vec::new() };
        String::from_utf8_lossy(&bytes).lines().filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            Some((key.trim().into(), value.trim().into()))
        }).collect()
    }

    pub fn apply(&self, fs: &WptFsTransport, ctx: &Context<'_>, headers: &mut Headers) {
        let path = ctx.path.trim_start_matches('/');
        let mut merge = |fields: &Headers| {
            for (key, _) in fields { headers.retain(|(k, _)| !k.eq_ignore_ascii_case(key)); }
            for (key, value) in fields {
                let value = ctx.substitute(value.as_bytes());
                headers.push((key.clone(), String::from_utf8_lossy(&value).into_owned()));
            }
        };
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let saved = self.0.lock().unwrap().get(dir).cloned();
        let inherited = saved.unwrap_or_else(|| {
            let mut fields = Self::read(fs, "__dir__.headers");
            for (i, _) in path.match_indices('/') {
                let child = Self::read(fs, &format!("{}/__dir__.headers", &path[..i]));
                for (key, _) in &child { fields.retain(|(k, _)| !k.eq_ignore_ascii_case(key)); }
                fields.extend(child);
            }
            let fields = Arc::new(fields);
            self.0.lock().unwrap().insert(dir.into(), Arc::clone(&fields));
            fields
        });
        merge(&inherited);
        merge(&Self::read(fs, &format!("{path}.headers")));
    }
}
