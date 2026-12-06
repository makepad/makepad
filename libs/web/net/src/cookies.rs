use crate::{url::canonical_domain, Host, Origin, PublicSuffixList, Url};
use makepad_civil_time::{days_in_month, from_ymd, now_secs, MONTH_ABBR};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard};

pub const MAX_COOKIE_BYTES: usize = 4096;
pub const MAX_COOKIES_PER_DOMAIN: usize = 50;
pub const MAX_COOKIES_TOTAL: usize = 3000;
/// RFC 6265bis §5.5: no cookie outlives 400 days (Safari's cap too).
pub const MAX_COOKIE_LIFETIME_SECS: i64 = 400 * 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CookieLimits {
    pub max_cookie_bytes: usize,
    pub max_per_domain: usize,
    pub max_total: usize,
    pub max_lifetime_secs: i64,
}
impl Default for CookieLimits {
    fn default() -> Self {
        Self {
            max_cookie_bytes: MAX_COOKIE_BYTES,
            max_per_domain: MAX_COOKIES_PER_DOMAIN,
            max_total: MAX_COOKIES_TOTAL,
            max_lifetime_secs: MAX_COOKIE_LIFETIME_SECS,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

#[derive(Debug)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    expires: Option<i64>,
    created_at: i64,
    last_access: i64,
    /// Creation order among cookies created in the same second.
    seq: u64,
    secure: bool,
    http_only: bool,
    same_site: SameSite,
}
impl Cookie {
    fn same_key(&self, other: &Self) -> bool {
        self.name == other.name && self.domain == other.domain
            && self.host_only == other.host_only && self.path == other.path
    }

    /// Eviction order: non-Secure before Secure, then least recently used.
    fn eviction_key(&self) -> (bool, i64, i64, u64) {
        (self.secure, self.last_access, self.created_at, self.seq)
    }
}
#[derive(Default, Debug)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
    suffixes: PublicSuffixList,
    limits: CookieLimits,
    next_seq: u64,
    /// Bumped whenever a persistent cookie is added, replaced or removed.
    persistent_rev: u64,
}
fn has_prefix_ignore_case(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}
fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, 0x00..=0x08 | 0x0a..=0x1f | 0x7f))
}
fn valid_pair(name: &str, value: &str, limit: usize) -> bool {
    // HTTP octets are represented as Latin-1 throughout this crate.
    !(name.is_empty() && (value.is_empty() || has_prefix_ignore_case(value, "__Secure-")
        || has_prefix_ignore_case(value, "__Host-")))
        && name.chars().count() + value.chars().count() <= limit
        && !name.contains([';', '=']) && !value.contains(';') && !has_ctl(name) && !has_ctl(value)
}
fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
}
fn path_matches(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| prefix.ends_with('/') || rest.starts_with('/'))
}
fn timestamp(s: &str) -> Option<i64> {
    fn number(s: &str, min: usize, max: usize) -> Option<u32> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        (min..=max).contains(&n).then(|| s[..n].parse().ok()).flatten()
    }
    let (mut day, mut month, mut year, mut time) = (None, None, None, None);
    for t in s
        .split(|c: char| matches!(c as u32, 9 | 32..=47 | 59..=64 | 91..=96 | 123..=126))
        .filter(|t| !t.is_empty())
    {
        if time.is_none() {
            let mut p = t.splitn(3, ':');
            if let (Some(h), Some(m), Some(s)) = (p.next(), p.next(), p.next()) {
                if [h, m].iter().all(|v| v.bytes().all(|b| b.is_ascii_digit())) {
                    if let (Some(h), Some(m), Some(s)) =
                        (number(h, 1, 2), number(m, 1, 2), number(s, 1, 2))
                    {
                        time = Some((h, m, s));
                        continue;
                    }
                }
            }
        }
        if day.is_none() {
            if let Some(n) = number(t, 1, 2) {
                day = Some(n);
                continue;
            }
        }
        if month.is_none() {
            if let Some(n) = MONTH_ABBR
                .iter()
                .position(|m| t.get(..3).is_some_and(|v| v.eq_ignore_ascii_case(m)))
            {
                month = Some(n as u32 + 1);
                continue;
            }
        }
        if year.is_none() {
            year = number(t, 2, 4);
        }
    }
    let year = match year? {
        n @ 0..=69 => n + 2000,
        n @ 70..=99 => n + 1900,
        n => n,
    } as i32;
    let (day, month, (h, m, s)) = (day?, month?, time?);
    if year < 1601 || day == 0 || day > days_in_month(year, month) || h > 23 || m > 59 || s > 59 {
        return None;
    }
    Some(i64::from(from_ymd(year, month, day)) * 86400 + i64::from(h * 3600 + m * 60 + s))
}
fn max_age(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(if s.starts_with('-') {
        0
    } else {
        s.parse().unwrap_or(i64::MAX)
    })
}
impl CookieJar {
    pub fn with_suffixes(suffixes: PublicSuffixList) -> Self {
        Self {
            suffixes,
            ..Self::default()
        }
    }
    pub fn with_limits(limits: CookieLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
    /// Stored cookies, expired ones not yet purged included.
    pub fn len(&self) -> usize {
        self.cookies.len()
    }
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }
    /// Changes whenever the set of persistent (non-session) cookies changes.
    pub fn persistent_revision(&self) -> u64 {
        self.persistent_rev
    }
    pub fn set_cookie(&mut self, url: &Url, field: &str) -> bool {
        self.set_cookie_at(url, field, now_secs())
    }
    pub fn set_cookie_at(&mut self, url: &Url, field: &str, now: i64) -> bool {
        self.store(url, field, now, true, true)
    }
    /// Store a document.cookie assignment, preserving HttpOnly cookies.
    pub fn set_cookie_from_js(&mut self, url: &Url, field: &str) -> bool {
        self.store(url, field, now_secs(), true, false)
    }
    pub(crate) fn set_from_response(
        &mut self,
        url: &Url,
        field: &str,
        same_site_or_navigation: bool,
    ) -> bool {
        self.store(url, field, now_secs(), same_site_or_navigation, true)
    }
    fn store(
        &mut self,
        url: &Url,
        field: &str,
        now: i64,
        same_site_or_navigation: bool,
        http: bool,
    ) -> bool {
        if !matches!(url.scheme(), "http" | "https") || has_ctl(field) {
            return false;
        }
        let Some(host) = url.host() else { return false };
        let host_name = host.to_string();
        let mut attrs = field.split(';');
        let pair = attrs.next().unwrap_or_default();
        let (name, value) = pair.split_once('=').unwrap_or(("", pair));
        let (name, value) = (name.trim_matches([' ', '\t']), value.trim_matches([' ', '\t']));
        if !valid_pair(name, value, self.limits.max_cookie_bytes) {
            return false;
        }
        let default_path =
            url.path()
                .rsplit_once('/')
                .map_or("/", |(dir, _)| if dir.is_empty() { "/" } else { dir });
        let mut cookie = Cookie {
            name: name.into(),
            value: value.into(),
            domain: host_name.clone(),
            host_only: true,
            path: default_path.into(),
            expires: None,
            created_at: now,
            last_access: now,
            seq: 0,
            secure: false,
            http_only: false,
            same_site: SameSite::Lax,
        };
        let (mut domain_attr, mut path_attr, mut age) = (None, None, None);
        for attr in attrs {
            let (k, v) = attr.split_once('=').unwrap_or((attr, ""));
            let v = v.trim_matches([' ', '\t']);
            if v.chars().count() > 1024 {
                continue;
            }
            match k.trim_matches([' ', '\t']).to_ascii_lowercase().as_str() {
                "domain" if !v.is_empty() => domain_attr = Some(v.strip_prefix('.').unwrap_or(v)),
                "path" => {
                    path_attr = Some(v);
                    cookie.path = if v.starts_with('/') { v } else { default_path }.into();
                }
                "expires" => {
                    if let Some(t) = timestamp(v) {
                        cookie.expires = Some(t);
                    }
                }
                "max-age" => {
                    if let Some(n) = max_age(v) {
                        age = Some(n);
                    }
                }
                "secure" => cookie.secure = true,
                "httponly" => cookie.http_only = true,
                "samesite" => {
                    cookie.same_site = if v.eq_ignore_ascii_case("none") {
                        SameSite::None
                    } else if v.eq_ignore_ascii_case("strict") {
                        SameSite::Strict
                    } else {
                        SameSite::Lax
                    }
                }
                _ => {}
            }
        }
        if (!same_site_or_navigation && cookie.same_site != SameSite::None)
            || (!http && cookie.http_only)
        {
            return false;
        }
        if let Some(attr) = domain_attr {
            if !attr.is_ascii() {
                return false;
            }
            let domain = attr.to_ascii_lowercase();
            if !domain_matches(&host_name, &domain) {
                return false;
            }
            if !matches!(host, Host::Domain(_)) {
                if domain != host_name {
                    return false;
                }
                cookie.host_only = false;
            } else if self.suffixes.registrable(&domain).is_some() {
                cookie.host_only = false;
                cookie.domain = domain;
            } else if domain != host_name {
                return false;
            }
        }
        if (cookie.secure && url.scheme() != "https")
            || (cookie.same_site == SameSite::None && !cookie.secure)
            || (has_prefix_ignore_case(name, "__Secure-") && !cookie.secure)
            || (has_prefix_ignore_case(name, "__Host-")
                && (!cookie.secure || domain_attr.is_some() || path_attr != Some("/")))
        {
            return false;
        }
        self.cookies.retain(|c| c.expires.is_none_or(|t| t > now));
        if url.scheme() != "https"
            && self.cookies.iter().any(|c| {
                c.secure
                    && c.name == name
                    && (domain_matches(&cookie.domain, &c.domain)
                        || domain_matches(&c.domain, &cookie.domain))
                    && path_matches(&cookie.path, &c.path)
            })
        {
            return false;
        }
        if let Some(age) = age {
            cookie.expires = Some(now.saturating_add(age));
        }
        let cap = now.saturating_add(self.limits.max_lifetime_secs);
        if cookie.expires.is_some_and(|t| t > cap) {
            cookie.expires = Some(cap);
        }
        let index = self
            .cookies
            .iter()
            .position(|c| c.same_key(&cookie));
        if !http && index.is_some_and(|i| self.cookies[i].http_only) {
            return false;
        }
        let expired = cookie.expires.is_some_and(|t| t <= now);
        let mut persistent_changed = cookie.expires.is_some();
        match (index, expired) {
            (Some(i), true) => {
                persistent_changed |= self.cookies.remove(i).expires.is_some();
            }
            (Some(i), false) => {
                // RFC 6265bis §5.7 step 23: a replacement keeps its creation time.
                let old = &self.cookies[i];
                persistent_changed |= old.expires.is_some();
                cookie.created_at = old.created_at;
                cookie.seq = old.seq;
                self.cookies[i] = cookie;
            }
            (None, false) => {
                cookie.seq = self.next_seq;
                self.next_seq += 1;
                let domain = cookie.domain.clone();
                self.cookies.push(cookie);
                persistent_changed |= self.enforce_limits(&domain);
            }
            (None, true) => {}
        }
        if persistent_changed {
            self.persistent_rev += 1;
        }
        true
    }
    fn group_key<'a>(&self, domain: &'a str) -> &'a str {
        self.suffixes.registrable(domain).unwrap_or(domain)
    }
    /// Evicts past the per-domain and total caps; returns whether a
    /// persistent cookie was evicted. Expired cookies are already purged.
    fn enforce_limits(&mut self, domain: &str) -> bool {
        let mut persistent = false;
        let key = self.group_key(domain).to_owned();
        loop {
            let group: Vec<usize> = (0..self.cookies.len())
                .filter(|&i| {
                    let d = &self.cookies[i].domain;
                    domain_matches(d, &key) && self.group_key(d) == key
                })
                .collect();
            if group.len() <= self.limits.max_per_domain {
                break;
            }
            let victim = group
                .into_iter()
                .min_by_key(|&i| self.cookies[i].eviction_key())
                .expect("group over its cap is not empty");
            persistent |= self.cookies.remove(victim).expires.is_some();
        }
        persistent | self.enforce_total()
    }
    fn enforce_total(&mut self) -> bool {
        let mut persistent = false;
        if self.cookies.len() > self.limits.max_total {
            let mut order: Vec<usize> = (0..self.cookies.len()).collect();
            order.sort_by_key(|&i| self.cookies[i].eviction_key());
            let mut doomed = vec![false; self.cookies.len()];
            for &i in &order[..self.cookies.len() - self.limits.max_total] {
                doomed[i] = true;
                persistent |= self.cookies[i].expires.is_some();
            }
            let mut i = 0;
            self.cookies.retain(|_| {
                i += 1;
                !doomed[i - 1]
            });
        }
        persistent
    }
    /// Applies both caps to a whole jar at once (after a load).
    fn enforce_all(&mut self) {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, c) in self.cookies.iter().enumerate() {
            groups.entry(self.group_key(&c.domain).to_owned()).or_default().push(i);
        }
        let mut doomed = vec![false; self.cookies.len()];
        for members in groups.values_mut() {
            if members.len() > self.limits.max_per_domain {
                members.sort_by_key(|&i| self.cookies[i].eviction_key());
                for &i in &members[..members.len() - self.limits.max_per_domain] {
                    doomed[i] = true;
                }
            }
        }
        let mut i = 0;
        self.cookies.retain(|_| {
            i += 1;
            !doomed[i - 1]
        });
        self.enforce_total();
    }
    pub fn cookie_header(&self, url: &Url) -> String {
        self.select(url, true, true, false, now_secs())
    }
    pub fn cookie_header_for_js(&self, url: &Url) -> String {
        self.select(url, false, true, false, now_secs())
    }
    /// Cookies for a subresource request, including HttpOnly cookies.
    pub fn cookie_header_for_request(&self, url: &Url, origin: &Origin) -> String {
        self.select(url, true, self.same_site(origin, &url.origin()), false, now_secs())
    }
    /// Apply a Set-Cookie field from a subresource response.
    pub fn set_cookie_from_response(&mut self, url: &Url, origin: &Origin, field: &str) -> bool {
        self.set_from_response(url, field, self.same_site(origin, &url.origin()))
    }
    pub(crate) fn same_site(&self, a: &Origin, b: &Origin) -> bool {
        a.same_site_with(b, &self.suffixes)
    }
    /// Like `cookie_header` at a given time, recording the access for LRU eviction.
    pub fn cookie_header_at(&mut self, url: &Url, now: i64) -> String {
        self.select_mut(url, true, true, false, now)
    }
    fn selected(&self, url: &Url, http: bool, same_site: bool, lax_navigation: bool, now: i64) -> Vec<usize> {
        if !matches!(url.scheme(), "http" | "https") {
            return Vec::new();
        }
        let Some(host) = url.host().map(ToString::to_string) else {
            return Vec::new();
        };
        let mut selected: Vec<usize> = (0..self.cookies.len())
            .filter(|&i| {
                let c = &self.cookies[i];
                (host == c.domain || (!c.host_only && domain_matches(&host, &c.domain)))
                    && path_matches(url.path(), &c.path)
                    && (!c.secure || url.scheme() == "https")
                    && (http || !c.http_only)
                    && c.expires.is_none_or(|t| t > now)
                    && (same_site
                        || c.same_site == SameSite::None
                        || (lax_navigation && c.same_site == SameSite::Lax))
            })
            .collect();
        // RFC 6265bis §5.8.3: longer paths first, then earlier creation.
        selected.sort_by_key(|&i| {
            let c = &self.cookies[i];
            (Reverse(c.path.len()), c.created_at, c.seq)
        });
        selected
    }
    fn serialize(&self, selected: &[usize]) -> String {
        selected
            .iter()
            .map(|&i| {
                let c = &self.cookies[i];
                if c.name.is_empty() { c.value.clone() } else { format!("{}={}", c.name, c.value) }
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
    pub(crate) fn select(
        &self,
        url: &Url,
        http: bool,
        same_site: bool,
        lax_navigation: bool,
        now: i64,
    ) -> String {
        self.serialize(&self.selected(url, http, same_site, lax_navigation, now))
    }
    /// `select` that also records the access time of each cookie it returns.
    pub(crate) fn select_mut(
        &mut self,
        url: &Url,
        http: bool,
        same_site: bool,
        lax_navigation: bool,
        now: i64,
    ) -> String {
        let selected = self.selected(url, http, same_site, lax_navigation, now);
        for &i in &selected {
            self.cookies[i].last_access = now;
        }
        self.serialize(&selected)
    }
}

// Persistence: a versioned JSON file of the persistent (non-session) cookies.
//
// {"version":1,"cookies":[{"name":"SOCS","value":"...","domain":"google.com",
//   "host_only":false,"path":"/","expires":1812345678,"created_at":1796500000,
//   "last_access":1796500000,"secure":true,"http_only":false,"same_site":"Lax"}]}

const PERSIST_VERSION: i64 = 1;

fn json_string(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

/// A strict JSON reader for the cookie file. Numbers are integers only; any
/// other number, a raw control byte or trailing data makes the file invalid.
struct JsonReader<'a> {
    s: &'a [u8],
    pos: usize,
    depth: usize,
}
impl JsonReader<'_> {
    fn parse(text: &str) -> Option<Json> {
        let mut r = JsonReader {
            s: text.as_bytes(),
            pos: 0,
            depth: 0,
        };
        let value = r.value()?;
        r.ws();
        (r.pos == r.s.len()).then_some(value)
    }
    fn ws(&mut self) {
        while matches!(self.s.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.pos).copied()
    }
    fn literal(&mut self, word: &str, value: Json) -> Option<Json> {
        let end = self.pos + word.len();
        (self.s.get(self.pos..end)? == word.as_bytes()).then(|| {
            self.pos = end;
            value
        })
    }
    fn value(&mut self) -> Option<Json> {
        match self.peek()? {
            b'{' | b'[' if self.depth >= 16 => None,
            b'{' => {
                self.pos += 1;
                self.depth += 1;
                let mut fields = Vec::new();
                if self.peek()? == b'}' {
                    self.pos += 1;
                } else {
                    loop {
                        self.ws();
                        let key = self.string()?;
                        if self.peek()? != b':' {
                            return None;
                        }
                        self.pos += 1;
                        fields.push((key, self.value()?));
                        match self.peek()? {
                            b',' => self.pos += 1,
                            b'}' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                self.depth -= 1;
                Some(Json::Obj(fields))
            }
            b'[' => {
                self.pos += 1;
                self.depth += 1;
                let mut items = Vec::new();
                if self.peek()? == b']' {
                    self.pos += 1;
                } else {
                    loop {
                        items.push(self.value()?);
                        match self.peek()? {
                            b',' => self.pos += 1,
                            b']' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                self.depth -= 1;
                Some(Json::Arr(items))
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                self.pos += usize::from(self.s[self.pos] == b'-');
                while self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
                if matches!(self.s.get(self.pos), Some(b'.' | b'e' | b'E')) {
                    return None;
                }
                std::str::from_utf8(&self.s[start..self.pos]).ok()?.parse().ok().map(Json::Int)
            }
            _ => None,
        }
    }
    fn hex4(&mut self) -> Option<u32> {
        let digits = self.s.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }
    fn string(&mut self) -> Option<String> {
        if self.s.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let start = self.pos;
            while self.s.get(self.pos).is_some_and(|&b| b != b'"' && b != b'\\' && b >= 0x20) {
                self.pos += 1;
            }
            // The stops are ASCII, so the slice is on character boundaries.
            out.push_str(std::str::from_utf8(&self.s[start..self.pos]).ok()?);
            match *self.s.get(self.pos)? {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    let escape = *self.s.get(self.pos + 1)?;
                    self.pos += 2;
                    out.push(match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = match hi {
                                0xD800..=0xDBFF => {
                                    if self.s.get(self.pos..self.pos + 2)? != b"\\u" {
                                        return None;
                                    }
                                    self.pos += 2;
                                    let lo = self.hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&lo) {
                                        return None;
                                    }
                                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                }
                                0xDC00..=0xDFFF => return None,
                                code => code,
                            };
                            char::from_u32(code)?
                        }
                        _ => return None,
                    });
                }
                _ => return None,
            }
        }
    }
}

fn field<'a>(fields: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

impl CookieJar {
    /// The persistent cookies alive at `now`, oldest first. Session cookies
    /// are never written.
    pub fn to_persistent_json(&self, now: i64) -> String {
        let mut cookies: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| c.expires.is_some_and(|t| t > now))
            .collect();
        cookies.sort_by_key(|c| (c.created_at, c.seq));
        let mut out = format!("{{\"version\":{PERSIST_VERSION},\"cookies\":[");
        for (i, c) in cookies.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            json_string(&mut out, &c.name);
            out.push_str(",\"value\":");
            json_string(&mut out, &c.value);
            out.push_str(",\"domain\":");
            json_string(&mut out, &c.domain);
            out.push_str(&format!(
                ",\"host_only\":{},\"path\":",
                c.host_only
            ));
            json_string(&mut out, &c.path);
            out.push_str(&format!(
                ",\"expires\":{},\"created_at\":{},\"last_access\":{},\"secure\":{},\"http_only\":{},\"same_site\":\"{}\"}}",
                c.expires.unwrap_or(0),
                c.created_at,
                c.last_access,
                c.secure,
                c.http_only,
                match c.same_site {
                    SameSite::Strict => "Strict",
                    SameSite::Lax => "Lax",
                    SameSite::None => "None",
                }
            ));
        }
        out.push_str("]}");
        out
    }
    /// Loads a jar written by `to_persistent_json`. A corrupt, truncated or
    /// unknown-version file gives an empty jar; invalid cookies are skipped.
    pub fn from_persistent_json(json: &str, now: i64) -> Self {
        Self::from_persistent_json_with(json, now, PublicSuffixList::default(), CookieLimits::default())
    }
    pub fn from_persistent_json_with(
        json: &str,
        now: i64,
        suffixes: PublicSuffixList,
        limits: CookieLimits,
    ) -> Self {
        let mut jar = Self {
            suffixes,
            limits,
            ..Self::default()
        };
        let Some(Json::Obj(root)) = JsonReader::parse(json) else {
            return jar;
        };
        if !matches!(field(&root, "version"), Some(Json::Int(PERSIST_VERSION))) {
            return jar;
        }
        let Some(Json::Arr(items)) = field(&root, "cookies") else {
            return jar;
        };
        for item in items {
            let Json::Obj(fields) = item else { continue };
            if let Some(cookie) = jar.loaded_cookie(fields, now) {
                jar.cookies.retain(|c| !c.same_key(&cookie));
                jar.cookies.push(cookie);
            }
        }
        // Stable: file order breaks ties in creation time.
        jar.cookies.sort_by_key(|c| c.created_at);
        for (seq, c) in jar.cookies.iter_mut().enumerate() {
            c.seq = seq as u64;
        }
        jar.next_seq = jar.cookies.len() as u64;
        jar.enforce_all();
        jar
    }
    /// One cookie from the file, re-checked against the rules `store` enforces.
    fn loaded_cookie(&self, fields: &[(String, Json)], now: i64) -> Option<Cookie> {
        let text = |k| match field(fields, k)? {
            Json::Str(v) => Some(v.as_str()),
            _ => None,
        };
        let flag = |k| match field(fields, k)? {
            Json::Bool(v) => Some(*v),
            _ => None,
        };
        let int = |k| match field(fields, k)? {
            Json::Int(v) => Some(*v),
            _ => None,
        };
        let (name, value, domain, path) = (text("name")?, text("value")?, text("domain")?, text("path")?);
        let (host_only, secure, http_only) = (flag("host_only")?, flag("secure")?, flag("http_only")?);
        let (expires, created_at) = (int("expires")?, int("created_at")?);
        let last_access = int("last_access").unwrap_or(created_at);
        let same_site = match text("same_site")? {
            "Strict" => SameSite::Strict,
            "Lax" => SameSite::Lax,
            "None" => SameSite::None,
            _ => return None,
        };
        if !valid_pair(name, value, self.limits.max_cookie_bytes)
            || expires <= now
            || !path.starts_with('/')
            || canonical_domain(domain).ok().as_deref() != Some(domain)
            || (!host_only && !domain.starts_with('[') && domain.parse::<std::net::Ipv4Addr>().is_err()
                && self.suffixes.registrable(domain).is_none())
            || (same_site == SameSite::None && !secure)
            || (has_prefix_ignore_case(name, "__Secure-") && !secure)
            || (has_prefix_ignore_case(name, "__Host-") && (!secure || !host_only || path != "/"))
        {
            return None;
        }
        Some(Cookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            host_only,
            path: path.into(),
            expires: Some(expires.min(now.saturating_add(self.limits.max_lifetime_secs))),
            created_at,
            last_access,
            seq: 0,
            secure,
            http_only,
            same_site,
        })
    }
}

#[derive(Debug)]
struct PersistSink {
    path: PathBuf,
    io_lock: Mutex<()>,
    flushed_rev: AtomicU64,
}

/// A cookie jar shared by every tab and worker of a browser profile, with
/// optional atomic persistence of its persistent cookies to a file.
#[derive(Debug)]
pub struct SharedCookieJar {
    jar: Mutex<CookieJar>,
    persist: Option<PersistSink>,
}
impl Default for SharedCookieJar {
    fn default() -> Self {
        Self::in_memory()
    }
}
impl SharedCookieJar {
    pub fn in_memory() -> Self {
        Self::new(CookieJar::default())
    }
    pub fn new(jar: CookieJar) -> Self {
        Self {
            jar: Mutex::new(jar),
            persist: None,
        }
    }
    /// Loads `path` if it exists; later `flush_if_dirty` calls write it.
    /// An unreadable or corrupt file starts an empty jar.
    pub fn load_or_create(path: PathBuf) -> Self {
        let jar = match std::fs::read_to_string(&path) {
            Ok(text) => CookieJar::from_persistent_json(&text, now_secs()),
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    eprintln!("[web-net] cookie store {} unreadable, starting empty: {err}", path.display());
                }
                CookieJar::default()
            }
        };
        let flushed_rev = AtomicU64::new(jar.persistent_revision());
        Self {
            jar: Mutex::new(jar),
            persist: Some(PersistSink {
                path,
                io_lock: Mutex::new(()),
                flushed_rev,
            }),
        }
    }
    pub fn path(&self) -> Option<&Path> {
        self.persist.as_ref().map(|p| p.path.as_path())
    }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, CookieJar>> {
        self.jar.lock()
    }
    /// Writes the persistent cookies if they changed since the last write:
    /// a sibling temp file, fsync, then rename over the store. The jar lock
    /// is never held across disk I/O.
    pub fn flush_if_dirty(&self) -> io::Result<()> {
        let Some(sink) = &self.persist else {
            return Ok(());
        };
        let (rev, json) = {
            let jar = self.lock().unwrap_or_else(|e| e.into_inner());
            let rev = jar.persistent_revision();
            if rev <= sink.flushed_rev.load(Ordering::Acquire) {
                return Ok(());
            }
            (rev, jar.to_persistent_json(now_secs()))
        };
        let _io = sink.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if rev <= sink.flushed_rev.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(dir) = sink.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp_name = sink.path.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(format!(".tmp.{}.{rev}", std::process::id()));
        let tmp = sink.path.with_file_name(tmp_name);
        let write = || -> io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &sink.path)
        };
        if let Err(err) = write() {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        sink.flushed_rev.fetch_max(rev, Ordering::AcqRel);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subresource_cookies_respect_httponly_and_same_site() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://ws.example.com/socket").unwrap();
        let same = Url::parse("https://page.example.com/").unwrap().origin();
        let cross = Url::parse("https://example.org/").unwrap().origin();
        assert!(jar.set_cookie_from_response(&url, &same, "a=1; SameSite=Strict; HttpOnly"));
        assert!(jar.set_cookie_from_response(&url, &same, "b=2; SameSite=Lax"));
        assert!(jar.set_cookie_from_response(&url, &cross, "c=3; SameSite=None; Secure; HttpOnly"));
        assert!(!jar.set_cookie_from_response(&url, &cross, "d=4; SameSite=Lax"));
        assert_eq!(jar.cookie_header_for_request(&url, &same), "a=1; b=2; c=3");
        assert_eq!(jar.cookie_header_for_request(&url, &cross), "c=3");
        assert_eq!(jar.cookie_header_for_js(&url), "b=2");
    }
}
