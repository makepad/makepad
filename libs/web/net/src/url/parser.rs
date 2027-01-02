//! The WHATWG URL basic parser (§4.4), one method per state group, so that the
//! setters can enter it at the same states the standard names.

use super::host::{parse_host, Host};
use super::{default_port, special, Origin, Url, UrlError};
use std::borrow::Cow;
use std::fmt;

/// The URL Standard percent-encode sets, including the form serializer.
#[derive(Clone, Copy)]
pub enum Encode {
    C0Control,
    Fragment,
    Query,
    SpecialQuery,
    Path,
    UserInfo,
    Form,
}
impl Encode {
    /// The percent-encode sets of §1.3; each one extends an earlier one.
    fn quotes(self, b: u8) -> bool {
        if matches!(self, Self::Form) {
            return !b.is_ascii_alphanumeric() && !b"*-._".contains(&b);
        }
        if !(0x20..=0x7e).contains(&b) {
            return true;
        }
        match self {
            Self::C0Control | Self::Form => false,
            Self::Fragment => b" \"<>`".contains(&b),
            Self::Query => b" \"#<>".contains(&b),
            Self::SpecialQuery => b" \"#<>'".contains(&b),
            Self::Path => b" \"#<>?^`{}".contains(&b),
            Self::UserInfo => b" \"#<>?^`{}/:;=@[\\]|".contains(&b),
        }
    }

    /// Append the encoded bytes, which may come from a legacy document encoder.
    #[inline]
    pub fn append(self, result: &mut String, input: &[u8]) {
        let _ = self.write(result, input);
    }

    /// [`Self::append`] to any text sink, in runs of bytes that need no escape.
    pub(super) fn write(self, out: &mut impl fmt::Write, mut input: &[u8]) -> fmt::Result {
        const HEX: &[u8] = b"0123456789ABCDEF";
        loop {
            let plain = input.iter().position(|&b| self.quotes(b)).unwrap_or(input.len());
            out.write_str(std::str::from_utf8(&input[..plain]).expect("only ASCII goes unescaped"))?;
            let Some(&b) = input.get(plain) else { return Ok(()) };
            if matches!(self, Self::Form) && b == b' ' {
                out.write_char('+')?;
            } else {
                out.write_char('%')?;
                out.write_char(HEX[(b >> 4) as usize] as char)?;
                out.write_char(HEX[(b & 15) as usize] as char)?;
            }
            input = &input[plain + 1..];
        }
    }
}

pub(super) fn encode(input: &str, set: Encode) -> String {
    let mut result = String::with_capacity(input.len());
    set.append(&mut result, input.as_bytes());
    result
}

pub(super) fn strip_tab_newline(input: &str) -> Cow<'_, str> {
    const STRIPPED: [char; 3] = ['\t', '\n', '\r'];
    if input.contains(STRIPPED) { input.replace(STRIPPED, "").into() } else { input.into() }
}

/// How many dots `segment` spells, plain or as `%2e`; 0 when it holds anything else.
fn dot_segment(segment: &str) -> usize {
    let (mut rest, mut dots) = (segment.as_bytes(), 0);
    while !rest.is_empty() {
        let ([b'.', tail @ ..] | [b'%', b'2', b'e' | b'E', tail @ ..]) = rest else { return 0 };
        (rest, dots) = (tail, dots + 1);
    }
    dots
}

/// The bytes of `input` that [`Url::path_state`] reads as the path.
fn path_len(input: &str, state_override: bool) -> usize {
    if state_override { input.len() } else { input.find(['?', '#']).unwrap_or(input.len()) }
}

/// The scheme and what follows its `:`.
pub(super) fn split_scheme(input: &str) -> Option<(&str, &str)> {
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

fn is_drive(s: &str) -> bool {
    matches!(s.as_bytes(), [a, b':' | b'|'] if a.is_ascii_alphabetic())
}
fn is_normalized_drive(s: &str) -> bool {
    matches!(s.as_bytes(), [a, b':'] if a.is_ascii_alphabetic())
}
fn starts_with_drive(s: &str) -> bool {
    s.get(..2).is_some_and(is_drive)
        && matches!(s.as_bytes().get(2), None | Some(b'/' | b'\\' | b'?' | b'#'))
}

pub(super) fn parse(input: &str, base: Option<&Url>) -> Result<Url, UrlError> {
    let input = strip_tab_newline(input.trim_matches(|c: char| c <= ' '));
    let scheme = split_scheme(&input);
    let Some((scheme, rest)) = scheme else {
        let base = base.ok_or(UrlError("absolute URL required"))?;
        if base.opaque_path {
            let fragment = input
                .strip_prefix('#')
                .ok_or(UrlError("cannot resolve a relative path against an opaque URL"))?;
            let mut url = base.clone();
            url.set_parsed_fragment(fragment);
            return Ok(url);
        }
        let mut url = Url::empty(base.scheme.clone());
        url.opaque_origin = base.opaque_origin.clone();
        if base.scheme == "file" {
            url.file_state(&input, Some(base))?;
        } else {
            url.relative_state(&input, base)?;
        }
        return Ok(url);
    };
    let mut url = Url::empty(scheme.chars().map(|c| c.to_ascii_lowercase()).collect());
    let base = base.filter(|b| b.scheme == url.scheme);
    if url.scheme == "file" {
        url.file_state(rest, base)?;
    } else if url.is_special() {
        match base {
            Some(base) if !rest.starts_with("//") => {
                url.opaque_origin = base.opaque_origin.clone();
                url.relative_state(rest, base)?;
            }
            _ => url.authority_state(rest.trim_start_matches(['/', '\\']))?,
        }
    } else if let Some(after) = rest.strip_prefix("//") {
        url.authority_state(after)?;
    } else if let Some(after) = rest.strip_prefix('/') {
        url.path_state(after, false);
    } else {
        url.opaque_path_state(rest);
    }
    Ok(url)
}

impl Url {
    fn empty(scheme: makepad_compact_str::CompactStr) -> Self {
        Self {
            scheme,
            username: Default::default(),
            password: Default::default(),
            host: None,
            port: None,
            path: String::new(),
            query: None,
            fragment: None,
            opaque_path: false,
            opaque_origin: Origin::opaque(),
        }
    }

    pub(super) fn is_special(&self) -> bool {
        special(&self.scheme)
    }

    fn is_separator(&self, c: char) -> bool {
        c == '/' || (c == '\\' && self.is_special())
    }

    fn copy_authority(&mut self, base: &Url) {
        self.username.clone_from(&base.username);
        self.password.clone_from(&base.password);
        self.host.clone_from(&base.host);
        self.port = base.port;
    }

    fn relative_state(&mut self, input: &str, base: &Url) -> Result<(), UrlError> {
        self.scheme.clone_from(&base.scheme);
        let mut chars = input.chars();
        match chars.next() {
            Some(c) if self.is_separator(c) => {
                let after = chars.as_str();
                match chars.next() {
                    Some(c) if self.is_special() && self.is_separator(c) => {
                        self.authority_state(chars.as_str().trim_start_matches(['/', '\\']))?
                    }
                    Some('/') => self.authority_state(chars.as_str())?,
                    _ => {
                        self.copy_authority(base);
                        self.path.clear();
                        self.query = None;
                        self.path_state(after, false);
                    }
                }
            }
            first => {
                self.copy_authority(base);
                match first {
                    None | Some('#') => {
                        self.path.clone_from(&base.path);
                        self.query.clone_from(&base.query);
                        if first.is_some() {
                            self.set_parsed_fragment(&input[1..]);
                        }
                    }
                    Some('?') => {
                        self.path.clone_from(&base.path);
                        self.query_state(&input[1..]);
                    }
                    Some(_) => {
                        // `shorten_path` of the base, which is no `file:` URL here.
                        let kept = &base.path[..base.path.rfind('/').unwrap_or(0)];
                        self.query = None;
                        self.path.clear();
                        self.path.reserve_exact(kept.len() + 1 + path_len(input, false));
                        self.path.push_str(kept);
                        self.path_state(input, false);
                    }
                }
            }
        }
        Ok(())
    }

    /// The file, file slash and file host states. `base` is a `file:` URL.
    fn file_state(&mut self, input: &str, base: Option<&Url>) -> Result<(), UrlError> {
        let base = base.filter(|b| b.scheme == "file");
        self.scheme = "file".into();
        self.host = Some(Host::Domain(Default::default()));
        let slash = |s: &str| s.starts_with(['/', '\\']);
        if slash(input) {
            let after = &input[1..];
            if slash(after) {
                return self.file_host_state(&after[1..]);
            }
            self.path.clear();
            self.query = None;
            if let Some(base) = base {
                self.host.clone_from(&base.host);
                let first = base.path.get(1..).unwrap_or("").split('/').next().unwrap_or("");
                if !starts_with_drive(after) && is_normalized_drive(first) {
                    self.path = format!("/{first}");
                }
            }
            self.path_state(after, false);
        } else if let Some(base) = base {
            self.host.clone_from(&base.host);
            self.path.clone_from(&base.path);
            self.query.clone_from(&base.query);
            match input.chars().next() {
                None => {}
                Some('?') => self.query_state(&input[1..]),
                Some('#') => self.set_parsed_fragment(&input[1..]),
                Some(_) => {
                    self.query = None;
                    if starts_with_drive(input) {
                        self.path.clear();
                    } else {
                        self.shorten_path();
                    }
                    self.path_state(input, false);
                }
            }
        } else {
            self.path_state(input, false);
        }
        Ok(())
    }

    fn file_host_state(&mut self, input: &str) -> Result<(), UrlError> {
        let end = input.find(['/', '\\', '?', '#']).unwrap_or(input.len());
        let (host, rest) = input.split_at(end);
        self.host = Some(Host::Domain(Default::default()));
        self.path.clear();
        self.query = None;
        if is_drive(host) {
            self.path_state(input, false);
            return Ok(());
        }
        if !host.is_empty() {
            self.set_file_host(host)?;
        }
        self.path_start_state(rest);
        Ok(())
    }

    pub(super) fn set_file_host(&mut self, input: &str) -> Result<(), UrlError> {
        let mut host = parse_host(input, true)?;
        if matches!(&host, Host::Domain(s) if s == "localhost") {
            host = Host::Domain(Default::default());
        }
        self.host = Some(host);
        Ok(())
    }

    /// The authority, host and port states; `input` starts after the slashes.
    fn authority_state(&mut self, input: &str) -> Result<(), UrlError> {
        let end = input
            .find(|c| c == '?' || c == '#' || self.is_separator(c))
            .unwrap_or(input.len());
        let (authority, rest) = input.split_at(end);
        self.username.clear();
        self.password.clear();
        self.port = None;
        self.path.clear();
        self.query = None;
        let host_port = match authority.rsplit_once('@') {
            Some((user, host)) => {
                if host.is_empty() {
                    return Err(UrlError("missing host"));
                }
                let (name, password) = user.split_once(':').unwrap_or((user, ""));
                self.username = encode(name, Encode::UserInfo).into();
                self.password = encode(password, Encode::UserInfo).into();
                host
            }
            None => authority,
        };
        let (host, port) = match port_colon(host_port) {
            Some(at) => (&host_port[..at], Some(&host_port[at + 1..])),
            None => (host_port, None),
        };
        if host.is_empty() && (self.is_special() || port.is_some()) {
            return Err(UrlError("missing host"));
        }
        self.host = Some(parse_host(host, self.is_special())?);
        if let Some(port) = port {
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UrlError("invalid port"));
            }
            if !port.is_empty() {
                self.set_port_digits(port)?;
            }
        }
        self.path_start_state(rest);
        Ok(())
    }

    pub(super) fn set_port_digits(&mut self, digits: &str) -> Result<(), UrlError> {
        let port: u16 = digits.parse().map_err(|_| UrlError("port out of range"))?;
        self.port = Some(port).filter(|p| Some(*p) != default_port(&self.scheme));
        Ok(())
    }

    fn path_start_state(&mut self, input: &str) {
        if self.is_special() {
            self.path_state(input.strip_prefix(['/', '\\']).unwrap_or(input), false);
        } else if let Some(query) = input.strip_prefix('?') {
            self.query_state(query);
        } else if let Some(fragment) = input.strip_prefix('#') {
            self.set_parsed_fragment(fragment);
        } else if !input.is_empty() {
            self.path_state(input.strip_prefix('/').unwrap_or(input), false);
        }
    }

    /// Removes the last segment, keeping a `file:` URL's drive letter.
    fn shorten_path(&mut self) {
        if self.scheme == "file" && self.path.get(1..).is_some_and(is_normalized_drive) {
            return;
        }
        self.path.truncate(self.path.rfind('/').unwrap_or(0));
    }

    /// Appends the segments of `input`. With a state override (`pathname`),
    /// `?` and `#` are path characters.
    pub(super) fn path_state(&mut self, input: &str, state_override: bool) {
        self.path.reserve_exact(1 + path_len(input, state_override));
        let mut rest = input;
        loop {
            let end = rest
                .find(|c| self.is_separator(c) || (!state_override && (c == '?' || c == '#')))
                .unwrap_or(rest.len());
            let segment = &rest[..end];
            let delimiter = rest[end..].chars().next();
            let slash = delimiter.is_some_and(|c| self.is_separator(c));
            let dots = dot_segment(segment);
            if dots == 2 {
                self.shorten_path();
                if !slash {
                    self.path.push('/');
                }
            } else if dots == 1 {
                if !slash {
                    self.path.push('/');
                }
            } else if self.scheme == "file" && self.path.is_empty() && is_drive(segment) {
                self.path.extend(["/", &segment[..1], ":"]);
            } else {
                self.path.push('/');
                Encode::Path.append(&mut self.path, segment.as_bytes());
            }
            match delimiter {
                Some(_) if slash => rest = &rest[end + 1..],
                Some('?') => return self.query_state(&rest[end + 1..]),
                Some('#') => return self.set_parsed_fragment(&rest[end + 1..]),
                _ => return,
            }
        }
    }

    fn opaque_path_state(&mut self, input: &str) {
        self.opaque_path = true;
        let end = input.find(['?', '#']).unwrap_or(input.len());
        let (path, rest) = input.split_at(end);
        // A space just before the query or fragment is kept visible.
        match path.strip_suffix(' ').filter(|_| !rest.is_empty()) {
            Some(head) => {
                self.path = encode(head, Encode::C0Control);
                self.path.push_str("%20");
            }
            None => self.path = encode(path, Encode::C0Control),
        }
        if let Some(query) = rest.strip_prefix('?') {
            self.query_state(query);
        } else if let Some(fragment) = rest.strip_prefix('#') {
            self.set_parsed_fragment(fragment);
        }
    }

    /// `input` follows the `?` and may hold the fragment.
    fn query_state(&mut self, input: &str) {
        let (query, fragment) = match input.split_once('#') {
            Some((query, fragment)) => (query, Some(fragment)),
            None => (input, None),
        };
        self.set_parsed_query(query);
        if let Some(fragment) = fragment {
            self.set_parsed_fragment(fragment);
        }
    }

    pub(super) fn set_parsed_query(&mut self, query: &str) {
        let set = if self.is_special() {
            Encode::SpecialQuery
        } else {
            Encode::Query
        };
        self.query = Some(encode(query, set));
    }

    pub(super) fn set_parsed_fragment(&mut self, fragment: &str) {
        self.fragment = Some(encode(fragment, Encode::Fragment));
    }
}

/// The `:` that starts the port: the first one outside `[...]`.
pub(super) fn port_colon(host_port: &str) -> Option<usize> {
    let mut brackets = false;
    host_port.bytes().position(|b| {
        match b {
            b'[' => brackets = true,
            b']' => brackets = false,
            _ => {}
        }
        b == b':' && !brackets
    })
}
