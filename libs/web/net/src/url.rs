//! URL records retain encoded components. Decoding a path before resolving it would
//! turn an encoded slash into a directory separator.
mod idna;

use crate::origin::Origin;
use idna::{
    is_forbidden_domain_char, is_forbidden_host_char, map_domain, punycode_encode,
    validate_xn_label,
};
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UrlError(&'static str);
impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for UrlError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Host {
    Domain(String),
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
}
impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(name) => f.write_str(name),
            Self::Ipv4(addr) => addr.fmt(f),
            Self::Ipv6(addr) => {
                // WHATWG URL §3.6 IPv6 serializer: always 8 hex pieces with
                // the longest run of >1 zero pieces compressed to `::`.
                let segs = addr.segments();
                let (mut best_start, mut best_len) = (0usize, 0usize);
                let mut i = 0;
                while i < 8 {
                    if segs[i] == 0 {
                        let start = i;
                        while i < 8 && segs[i] == 0 {
                            i += 1;
                        }
                        let len = i - start;
                        if len > 1 && len > best_len {
                            best_start = start;
                            best_len = len;
                        }
                    } else {
                        i += 1;
                    }
                }
                f.write_str("[")?;
                let mut idx = 0;
                while idx < 8 {
                    if best_len > 1 && idx == best_start {
                        f.write_str("::")?;
                        idx += best_len;
                        continue;
                    }
                    if idx > 0 && !(best_len > 1 && idx == best_start + best_len) {
                        f.write_str(":")?;
                    }
                    write!(f, "{:x}", segs[idx])?;
                    idx += 1;
                }
                f.write_str("]")
            }
        }
    }
}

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

#[derive(Clone, Copy)]
enum Encode {
    Opaque,
    Path,
    Query,
    SpecialQuery,
    Fragment,
    User,
    Form,
}
fn encode(input: &str, set: Encode) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut result = String::new();
    for b in input.bytes() {
        let quoted = match set {
            Encode::Opaque => false,
            Encode::Fragment => b" \"<>`".contains(&b),
            Encode::Query => b" \"#<>".contains(&b),
            Encode::SpecialQuery => b" \"#<>'".contains(&b),
            Encode::Path => b" \"#<>?`{}".contains(&b),
            Encode::User => b" \"#<>?^`{}/:;=@[\\]|".contains(&b),
            Encode::Form => !b.is_ascii_alphanumeric() && !b"*-._".contains(&b),
        };
        if matches!(set, Encode::Form) && b == b' ' {
            result.push('+');
        } else if quoted || !(0x20..=0x7e).contains(&b) {
            result.push('%');
            result.push(HEX[(b >> 4) as usize] as char);
            result.push(HEX[(b & 15) as usize] as char);
        } else {
            result.push(b as char);
        }
    }
    result
}

pub(crate) fn percent_bytes(input: &[u8]) -> impl Iterator<Item = u8> + '_ {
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
        Some(byte)
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UrlSearchParams(pub Vec<(String, String)>);
impl UrlSearchParams {
    pub fn parse(query: &str) -> Self {
        Self::from_query(query.strip_prefix('?').unwrap_or(query))
    }
    /// Parses an `application/x-www-form-urlencoded` byte payload per WHATWG URL §5.1
    /// (preserves leading `?`, replaces `+` with space, percent-decodes raw bytes,
    /// and UTF-8 decodes with replacement).
    pub fn parse_urlencoded_bytes(input: &[u8]) -> Self {
        fn decode_bytes(raw: &[u8]) -> String {
            let plus_as_space: Vec<u8> = raw
                .iter()
                .map(|&b| if b == b'+' { b' ' } else { b })
                .collect();
            let decoded: Vec<u8> = percent_bytes(&plus_as_space).collect();
            String::from_utf8_lossy(&decoded).into_owned()
        }
        Self(
            input
                .split(|&b| b == b'&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| match pair.iter().position(|&b| b == b'=') {
                    Some(eq) => (decode_bytes(&pair[..eq]), decode_bytes(&pair[eq + 1..])),
                    None => (decode_bytes(pair), String::new()),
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
            write!(f, "{}={}", encode(k, Encode::Form), encode(v, Encode::Form))?;
        }
        Ok(())
    }
}

fn ipv4_number(part: &str) -> Option<u32> {
    if part.is_empty() {
        return None;
    }
    let (radix, digits) = if part.starts_with("0x") || part.starts_with("0X") {
        (16, &part[2..])
    } else if part.len() > 1 && part.starts_with('0') {
        (8, &part[1..])
    } else {
        (10, part)
    };
    if digits.is_empty() {
        return Some(0);
    }
    if !digits.bytes().all(|b| (b as char).is_digit(radix)) {
        return None;
    }
    u32::from_str_radix(digits, radix).ok()
}

fn parse_ipv4(name: &str) -> Result<Option<Ipv4Addr>, UrlError> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let last = name.rsplit('.').next().unwrap_or("");
    let numeric = !last.is_empty()
        && (last.bytes().all(|b| b.is_ascii_digit())
            || last
                .strip_prefix("0x")
                .or_else(|| last.strip_prefix("0X"))
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit())));
    if !numeric {
        return Ok(None);
    }
    let parts: Vec<_> = name.split('.').collect();
    if parts.len() > 4 {
        return Err(UrlError("invalid IPv4 address"));
    }
    let mut result = 0;
    for (i, part) in parts.iter().enumerate() {
        let n = ipv4_number(part).ok_or(UrlError("invalid IPv4 component"))?;
        if i + 1 == parts.len() {
            if n as u64 >= 1u64 << (8 * (4 - i)) {
                return Err(UrlError("IPv4 address out of range"));
            }
            result |= n;
        } else {
            if n > 255 {
                return Err(UrlError("IPv4 octet out of range"));
            }
            result |= n << (24 - 8 * i);
        }
    }
    Ok(Some(result.into()))
}

fn parse_host(input: &str, is_special: bool) -> Result<Host, UrlError> {
    if input.starts_with('[') {
        let addr = input
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse().ok())
            .ok_or(UrlError("invalid IPv6 literal"))?;
        return Ok(Host::Ipv6(addr));
    }
    if !is_special {
        if input.chars().any(is_forbidden_host_char) {
            return Err(UrlError("invalid opaque host"));
        }
        return Ok(Host::Domain(encode(input, Encode::Opaque)));
    }
    let bytes = percent_bytes(input.as_bytes()).collect::<Vec<_>>();
    let domain = std::str::from_utf8(&bytes).map_err(|_| UrlError("invalid UTF-8 in host"))?;
    let mapped = map_domain(domain);
    if mapped.chars().any(is_forbidden_domain_char) {
        return Err(UrlError("forbidden domain character"));
    }
    let mut ascii = String::new();
    for (i, label) in mapped.split('.').enumerate() {
        if i > 0 {
            ascii.push('.');
        }
        if label.is_ascii() {
            if label.starts_with("xn--") {
                validate_xn_label(label)?;
            }
            ascii.push_str(label);
        } else {
            ascii.push_str(&punycode_encode(label)?);
        }
    }
    if !input.is_empty() && ascii.is_empty() {
        return Err(UrlError("empty domain"));
    }
    Ok(parse_ipv4(&ascii)?.map(Host::Ipv4).unwrap_or(Host::Domain(ascii)))
}

#[derive(Clone, Debug)]
pub struct Url {
    scheme: String,
    username: String,
    password: String,
    host: Option<Host>,
    port: Option<u16>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
    opaque_path: bool,
    opaque_origin: Origin,
}

fn split_scheme(input: &str) -> Option<(&str, &str)> {
    let (s, rest) = input.split_once(':')?;
    if !s.as_bytes().first()?.is_ascii_alphabetic()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        return None;
    }
    Some((s, rest))
}
fn drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && matches!(b[1], b':' | b'|')
}
fn path(input: &str, file: bool) -> String {
    let mut segments: Vec<String> = Vec::new();
    let mut iter = input.strip_prefix('/').unwrap_or(input).split('/').peekable();
    while let Some(segment) = iter.next() {
        let dot = segment.replace("%2e", ".").replace("%2E", ".");
        match dot.as_str() {
            ".." | "." => {
                if dot == ".." && !(file && segments.len() == 1 && drive(&segments[0])) {
                    segments.pop();
                }
                if iter.peek().is_none() {
                    segments.push(String::new());
                }
            }
            _ if file && segments.is_empty() && drive(segment) => {
                segments.push(format!("{}:", &segment[..1]))
            }
            _ => segments.push(encode(segment, Encode::Path)),
        }
    }
    format!("/{}", segments.join("/"))
}
impl Url {
    pub fn parse(input: &str) -> Result<Self, UrlError> {
        Self::resolve(input, None)
    }
    pub fn parse_with_base(input: &str, base: &Url) -> Result<Self, UrlError> {
        Self::resolve(input, Some(base))
    }

    fn resolve(input: &str, base: Option<&Url>) -> Result<Self, UrlError> {
        let clean = input
            .trim_matches(|c: char| c <= ' ')
            .replace(['\t', '\n', '\r'], "");
        let (raw, frag) = clean.split_once('#').map_or((clean.as_str(), None), |(s, f)| {
            (s, Some(encode(f, Encode::Fragment)))
        });
        let (main, query) = raw.split_once('?').map_or((raw, None), |(s, q)| (s, Some(q)));
        let scheme_part = split_scheme(main);
        let scheme = scheme_part
            .map(|(s, _)| s.to_ascii_lowercase())
            .or_else(|| base.map(|b| b.scheme.clone()))
            .ok_or(UrlError("absolute URL required"))?;
        let is_special = special(&scheme);
        let file = scheme == "file";
        let rest = scheme_part.map_or(main, |(_, r)| r);
        let rest = if is_special {
            rest.replace('\\', "/")
        } else {
            rest.to_owned()
        };
        let explicit = scheme_part.is_some();
        let relative = !explicit
            || (is_special && !rest.starts_with("//") && base.is_some_and(|b| b.scheme == scheme));
        let query = query.map(|q| {
            encode(
                q,
                if is_special {
                    Encode::SpecialQuery
                } else {
                    Encode::Query
                },
            )
        });
        let mut url = if relative {
            let mut url = base.ok_or(UrlError("base URL required"))?.clone();
            if url.opaque_path && !main.is_empty() {
                return Err(UrlError("cannot resolve a relative path against an opaque URL"));
            }
            if !rest.is_empty() || query.is_some() {
                url.query = query;
            }
            url
        } else {
            Self {
                scheme,
                username: String::new(),
                password: String::new(),
                host: None,
                port: None,
                path: String::new(),
                query,
                fragment: None,
                opaque_path: false,
                opaque_origin: Origin::opaque(),
            }
        };
        url.fragment = frag;
        let authority = if rest.starts_with("//") {
            Some(if is_special && !file {
                rest.trim_start_matches('/')
            } else {
                &rest[2..]
            })
        } else if !relative && is_special && !file {
            Some(rest.trim_start_matches('/'))
        } else {
            None
        };
        if let Some(after) = authority {
            let end = after.find('/').unwrap_or(after.len());
            let (auth, tail) = after.split_at(end);
            url.username.clear();
            url.password.clear();
            url.port = None;
            if file && drive(auth) {
                url.host = Some(Host::Domain(String::new()));
                url.path = path(after, true);
            } else {
                url.authority(auth)?;
                url.path = if tail.is_empty() && !is_special {
                    String::new()
                } else {
                    path(tail, file)
                };
            }
            url.opaque_path = false;
        } else if relative {
            if rest.starts_with('/') {
                let first = rest[1..].split('/').next().unwrap_or("");
                let old = url.path.trim_start_matches('/').split('/').next().unwrap_or("");
                let base_host_empty = matches!(&url.host, Some(Host::Domain(h)) if h.is_empty());
                if file && explicit {
                    // WHATWG URL §4.3 `file slash state`: explicit `file:/...` clears host.
                    url.host = Some(Host::Domain(String::new()));
                }
                url.path = if file && (!explicit || base_host_empty) && drive(old) && !drive(first) {
                    path(&format!("/{old}{rest}"), true)
                } else {
                    path(&rest, file)
                };
            } else if !rest.is_empty() {
                let dir = url.path.rsplit_once('/').map_or("", |(d, _)| d);
                if file && drive(rest.split('/').next().unwrap_or("")) {
                    // WHATWG URL §4.3 `file state`: a Windows drive letter clears host.
                    url.host = Some(Host::Domain(String::new()));
                    url.path = path(&rest, true);
                } else {
                    url.path = path(&format!("{dir}/{rest}"), file);
                }
            }
        } else if rest.starts_with('/') || file {
            if file {
                url.host = Some(Host::Domain(String::new()));
            }
            url.path = path(&rest, file);
        } else {
            url.opaque_path = true;
            url.path = encode(&rest, Encode::Opaque);
            if (url.query.is_some() || url.fragment.is_some()) && url.path.ends_with(' ') {
                url.path.pop();
                url.path.push_str("%20");
            }
        }
        Ok(url)
    }

    fn authority(&mut self, authority: &str) -> Result<(), UrlError> {
        let file = self.scheme == "file";
        let host_port = if let Some((user, host)) = authority.rsplit_once('@') {
            if file || host.is_empty() {
                return Err(UrlError("invalid credentials"));
            }
            let (name, pw) = user.split_once(':').unwrap_or((user, ""));
            self.username = encode(name, Encode::User);
            self.password = encode(pw, Encode::User);
            host
        } else {
            authority
        };
        let end = if host_port.starts_with('[') {
            host_port.find(']').ok_or(UrlError("unterminated IPv6 literal"))? + 1
        } else {
            host_port.find(':').unwrap_or(host_port.len())
        };
        let (host, tail) = host_port.split_at(end);
        if host.is_empty()
            && ((special(&self.scheme) && !file) || !tail.is_empty() || authority.contains('@'))
        {
            return Err(UrlError("missing host"));
        }
        let mut host = parse_host(host, special(&self.scheme))?;
        if file && matches!(&host, Host::Domain(s) if s == "localhost") {
            host = Host::Domain(String::new());
        }
        self.host = Some(host);
        if !tail.is_empty() {
            let p = tail
                .strip_prefix(':')
                .ok_or(UrlError("unexpected text after host"))?;
            if file || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UrlError("invalid port"));
            }
            if !p.is_empty() {
                let n = p.parse().map_err(|_| UrlError("port out of range"))?;
                self.port = Some(n).filter(|v| Some(*v) != default_port(&self.scheme));
            }
        }
        Ok(())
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
    pub fn search_params(&self) -> Vec<(String, String)> {
        UrlSearchParams::from_query(self.query().unwrap_or("")).0
    }
    pub fn origin(&self) -> Origin {
        if let (Some(host), Some(port)) = (&self.host, self.effective_port()) {
            if default_port(&self.scheme).is_some() {
                return Origin::Tuple {
                    scheme: self.scheme.clone(),
                    host: host.to_string(),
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
        match &self.query {
            Some(q) => format!("{}?{q}", self.path),
            None => self.path.clone(),
        }
    }
    pub(crate) fn without_fragment(&self) -> String {
        let mut url = self.clone();
        url.fragment = None;
        url.to_string()
    }
}
impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if let Some(host) = &self.host {
            f.write_str("//")?;
            if !self.username.is_empty() || !self.password.is_empty() {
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
        if let Some(h) = &self.fragment {
            write!(f, "#{h}")?;
        }
        Ok(())
    }
}

pub(crate) fn canonical_domain(value: &str) -> Result<String, UrlError> {
    parse_host(value, true).map(|h| h.to_string())
}
