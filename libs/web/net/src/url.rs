//! URL records retain encoded components. Decoding a path before resolving it would
//! turn an encoded slash into a directory separator.
mod host;
mod idna;
mod parser;
mod setters;

use crate::origin::Origin;
pub use host::Host;
pub use parser::Encode as PercentEncodeSet;
use parser::{split_scheme, Encode};
use makepad_compact_str::CompactStr;
use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UrlError(&'static str);
impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for UrlError {}

pub(crate) fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}
fn special(scheme: &str) -> bool {
    scheme == "file" || default_port(scheme).is_some()
}

// Only form data turns literal plus signs into spaces. An escaped plus stays a plus.
pub(crate) fn percent_bytes(input: &[u8], form: bool) -> impl Iterator<Item = u8> + '_ {
    let mut pos = 0;
    std::iter::from_fn(move || {
        let byte = *input.get(pos)?;
        pos += 1;
        if byte == b'%' {
            if let Some(pair) = input.get(pos..pos + 2) {
                if let (Some(a), Some(b)) =
                    ((pair[0] as char).to_digit(16), (pair[1] as char).to_digit(16))
                {
                    pos += 2;
                    return Some((a * 16 + b) as u8);
                }
            }
        }
        Some(if form && byte == b'+' { b' ' } else { byte })
    })
}

/// Undo percent escapes byte by byte, leaving a percent without two hex digits intact.
pub fn percent_decode_bytes(text: &str) -> Vec<u8> {
    decode_bytes(text.as_bytes(), false)
}

/// The UTF-8 text of a percent-encoded component, with replacement for malformed input.
pub fn percent_decode(text: &str) -> String {
    decoded_text(text.as_bytes(), false)
}

fn decode_bytes(input: &[u8], form: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(input.len());
    bytes.extend(percent_bytes(input, form));
    bytes
}

fn decoded_text(input: &[u8], form: bool) -> String {
    String::from_utf8(decode_bytes(input, form)).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UrlSearchParams(pub Vec<(CompactStr, CompactStr)>);
impl UrlSearchParams {
    pub fn parse(query: &str) -> Self {
        Self::from_query(query.strip_prefix('?').unwrap_or(query))
    }
    /// Parses an `application/x-www-form-urlencoded` byte payload per WHATWG URL §5.1
    /// (preserves leading `?`, replaces `+` with space, percent-decodes raw bytes,
    /// and UTF-8 decodes with replacement).
    pub fn parse_urlencoded_bytes(input: &[u8]) -> Self {
        let mut bytes = Vec::new();
        let mut decode = |raw: &[u8]| {
            bytes.clear();
            bytes.extend(percent_bytes(raw, true));
            CompactStr::from(String::from_utf8_lossy(&bytes))
        };
        Self(
            input
                .split(|&b| b == b'&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| match pair.iter().position(|&b| b == b'=') {
                    Some(eq) => (decode(&pair[..eq]), decode(&pair[eq + 1..])),
                    None => (decode(pair), CompactStr::new()),
                })
                .collect(),
        )
    }
    fn from_query(query: &str) -> Self {
        Self::parse_urlencoded_bytes(query.as_bytes())
    }
    pub fn append(&mut self, key: &str, value: &str) {
        self.0.push((key.into(), value.into()));
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    pub fn get_all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
    pub fn has_value(&self, key: &str, value: &str) -> bool {
        self.0.iter().any(|(k, v)| k == key && v == value)
    }
    pub fn sort(&mut self) {
        self.0
            .sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    }
    pub fn delete(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }
    pub fn delete_value(&mut self, key: &str, value: &str) {
        self.0.retain(|(k, v)| !(k == key && v == value));
    }
    pub fn set(&mut self, key: &str, value: &str) {
        let mut found = false;
        self.0.retain_mut(|(k, v)| {
            if k != key {
                return true;
            }
            if found {
                return false;
            }
            *v = value.into();
            found = true;
            true
        });
        if !found {
            self.append(key, value);
        }
    }
}
impl fmt::Display for UrlSearchParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (k, v)) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("&")?;
            }
            Encode::Form.write(f, k.as_bytes())?;
            f.write_str("=")?;
            Encode::Form.write(f, v.as_bytes())?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Url {
    scheme: CompactStr,
    username: CompactStr,
    password: CompactStr,
    host: Option<Host>,
    port: Option<u16>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
    opaque_path: bool,
    opaque_origin: Origin,
}

/// URL equality compares the address. Distinct opaque origins can have the
/// same URL, so callers checking access must still compare origins.
impl PartialEq for Url {
    fn eq(&self, other: &Self) -> bool {
        self.fragment == other.fragment && self.eq_excluding_fragment(other)
    }
}
impl Eq for Url {}

impl Url {
    pub fn parse(input: &str) -> Result<Self, UrlError> {
        parser::parse(input, None)
    }
    pub fn parse_with_base(input: &str, base: &Url) -> Result<Self, UrlError> {
        parser::parse(input, Some(base))
    }
    pub fn scheme(&self) -> &str {
        &self.scheme
    }
    pub fn host(&self) -> Option<&Host> {
        self.host.as_ref()
    }
    pub fn port(&self) -> Option<u16> {
        self.port
    }
    pub fn effective_port(&self) -> Option<u16> {
        self.port.or_else(|| default_port(&self.scheme))
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn has_opaque_path(&self) -> bool {
        self.opaque_path
    }
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }
    pub fn username(&self) -> &str {
        &self.username
    }
    pub fn password(&self) -> &str {
        &self.password
    }
    pub(crate) fn inherit_fragment(&mut self, other: &Self) {
        if self.fragment.is_none() {
            self.fragment.clone_from(&other.fragment);
        }
    }
    pub fn search_params(&self) -> Vec<(CompactStr, CompactStr)> {
        UrlSearchParams::from_query(self.query().unwrap_or("")).0
    }
    pub fn origin(&self) -> Origin {
        if let (Some(host), Some(port)) = (&self.host, self.effective_port()) {
            if default_port(&self.scheme).is_some() {
                return Origin::Tuple {
                    scheme: self.scheme.clone(),
                    host: host.to_compact(),
                    port,
                };
            }
        }
        if self.scheme == "blob" {
            if let Some((s, _)) = split_scheme(&self.path) {
                if s.eq_ignore_ascii_case("https") || s.eq_ignore_ascii_case("http") {
                    if let Ok(inner) = Self::parse(&self.path) {
                        return inner.origin();
                    }
                }
            }
        }
        self.opaque_origin.clone()
    }
    /// True when the URL string (after stripping leading/trailing C0+space)
    /// contains both an ASCII tab or newline (`\t`, `\n`, `\r`) and `<`,
    /// matching WHATWG Fetch §4.2 dangling-markup mitigation for subresource URLs.
    pub fn contains_dangling_markup(raw: &str) -> bool {
        let trimmed = raw.trim_matches(|c: char| c <= ' ');
        trimmed.contains(['\t', '\n', '\r']) && trimmed.contains('<')
    }

    pub fn as_str(&self) -> String {
        self.to_string()
    }
    pub(crate) fn set_blob_owner(&mut self, origin: &Origin) {
        self.opaque_origin = origin.clone();
    }
    pub(crate) fn target(&self) -> String {
        let query = self.query.as_deref();
        let mut target = String::with_capacity(self.path.len() + query.map_or(0, |q| 1 + q.len()));
        target.push_str(&self.path);
        if let Some(query) = query {
            target.push('?');
            target.push_str(query);
        }
        target
    }
    pub fn same_scheme_and_authority(&self, other: &Self) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port == other.port
            && self.username == other.username && self.password == other.password
    }
    /// WHATWG URL §4.6, with the exclude fragments flag set.
    pub fn eq_excluding_fragment(&self, other: &Self) -> bool {
        self.same_scheme_and_authority(other) && self.path == other.path && self.query == other.query
    }
    pub fn without_fragment(&self) -> String {
        fmt::from_fn(|f| self.fmt_without_fragment(f, true)).to_string()
    }
    pub fn without_credentials_and_fragment(&self) -> String {
        fmt::from_fn(|f| self.fmt_without_fragment(f, false)).to_string()
    }
    fn fmt_without_fragment(&self, f: &mut fmt::Formatter<'_>, credentials: bool) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if let Some(host) = &self.host {
            f.write_str("//")?;
            if credentials && (!self.username.is_empty() || !self.password.is_empty()) {
                f.write_str(&self.username)?;
                if !self.password.is_empty() {
                    write!(f, ":{}", self.password)?;
                }
                f.write_str("@")?;
            }
            write!(f, "{host}")?;
            if let Some(port) = self.port {
                write!(f, ":{port}")?;
            }
        } else if !self.opaque_path && self.path.starts_with("//") {
            f.write_str("/.")?;
        }
        f.write_str(&self.path)?;
        if let Some(q) = &self.query {
            write!(f, "?{q}")?;
        }
        Ok(())
    }
}
impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_without_fragment(f, true)?;
        if let Some(h) = &self.fragment {
            write!(f, "#{h}")?;
        }
        Ok(())
    }
}

pub(crate) fn canonical_domain(value: &str) -> Result<String, UrlError> {
    host::parse_host(value, true).map(|h| h.to_string())
}
