#![forbid(unsafe_code)]

mod persist;
pub use persist::SharedCookieJar;

use crate::{client::is_potentially_trustworthy, Host, Origin, PublicSuffixList, Url};
use makepad_civil_time::{days_in_month, from_ymd, now_secs, MONTH_ABBR};
use std::cmp::Reverse;
use std::collections::HashMap;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookieInfo {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    /// Unix timestamp in seconds; `None` = Session cookie.
    pub expires: Option<i64>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
    pub size_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieRejectReason {
    InvalidSchemeOrCtl, MissingHost, InvalidPair, ThirdPartySameSite, JsHttpOnly, NonAsciiDomain,
    DomainMismatch, PublicSuffixDomain, SecureOnInsecureOrigin, SameSiteNoneWithoutSecure,
    SecurePrefixWithoutSecure, HostPrefixViolation, InsecureOverwriteSecure, JsOverwriteHttpOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookieSetOutcome {
    pub name: String,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub same_site: SameSite,
    pub secure: bool,
    pub http_only: bool,
    pub partitioned: bool,
    pub expired: bool,
    pub accepted: bool,
    pub rejected: Option<CookieRejectReason>,
}

impl CookieSetOutcome {
    fn invalid(reason: CookieRejectReason) -> Self {
        Self { name: String::new(), domain: String::new(), host_only: true, path: String::new(),
            same_site: SameSite::Lax, secure: false, http_only: false, partitioned: false,
            expired: false, accepted: false, rejected: Some(reason) }
    }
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
    fn matches_host(&self, host: &str) -> bool {
        host == self.domain || (!self.host_only && domain_matches(host, &self.domain))
    }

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
fn is_ip_host(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok()
}
fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (!is_ip_host(host)
            && !is_ip_host(domain)
            && host.strip_suffix(domain).is_some_and(|s| s.ends_with('.')))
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

    /// Live cookies applicable to this host, across every path and scheme.
    pub fn count_for_host(&self, host: &str) -> usize {
        let host = host.trim().to_ascii_lowercase();
        let now = now_secs();
        self.cookies.iter().filter(|c| c.matches_host(&host) && c.expires.is_none_or(|t| t > now)).count()
    }

    /// Live cookies applicable to this host, sorted by domain, path and name.
    pub fn cookies_for_host(&self, host: &str) -> Vec<CookieInfo> {
        let host = host.trim().to_ascii_lowercase();
        let now = now_secs();
        let mut cookies: Vec<_> = self.cookies.iter()
            .filter(|c| c.matches_host(&host) && c.expires.is_none_or(|t| t > now))
            .map(|c| CookieInfo {
                name: c.name.clone(),
                value: c.value.clone(),
                domain: c.domain.clone(),
                host_only: c.host_only,
                path: c.path.clone(),
                expires: c.expires,
                secure: c.secure,
                http_only: c.http_only,
                same_site: c.same_site,
                // Each Latin-1 character represents one wire byte.
                size_bytes: c.name.chars().count() + c.value.chars().count(),
            }).collect();
        cookies.sort_by(|a, b| (&a.domain, &a.path, &a.name).cmp(&(&b.domain, &b.path, &b.name)));
        cookies
    }

    /// Delete one exact key from this jar.
    pub fn delete_cookie(&mut self, domain: &str, host_only: bool, path: &str, name: &str) -> bool {
        let Some(index) = self.cookies.iter().position(|c| {
            c.domain == domain && c.host_only == host_only && c.path == path && c.name == name
        }) else {
            return false;
        };
        if self.cookies.remove(index).expires.is_some() {
            self.persistent_rev += 1;
        }
        true
    }

    /// Removes session and persistent cookies applicable to this host, across all paths.
    pub fn clear_for_host(&mut self, host: &str) -> usize {
        let host = host.trim().to_ascii_lowercase();
        let before = self.cookies.len();
        let mut persistent = false;
        self.cookies.retain(|c| {
            let remove = c.matches_host(&host);
            persistent |= remove && c.expires.is_some();
            !remove
        });
        if persistent { self.persistent_rev += 1; }
        before - self.cookies.len()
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
    pub fn set_from_response_detailed(&mut self, url: &Url, field: &str, same_site_or_navigation: bool) -> CookieSetOutcome {
        self.store_detailed(url, field, now_secs(), same_site_or_navigation, true)
    }

    fn store(&mut self, url: &Url, field: &str, now: i64, same_site_or_navigation: bool, http: bool) -> bool {
        self.store_detailed(url, field, now, same_site_or_navigation, http).accepted
    }

    pub fn store_detailed(
        &mut self,
        url: &Url,
        field: &str,
        now: i64,
        same_site_or_navigation: bool,
        http: bool,
    ) -> CookieSetOutcome {
        use CookieRejectReason::*;
        if !matches!(url.scheme(), "http" | "https") || has_ctl(field) {
            return CookieSetOutcome::invalid(InvalidSchemeOrCtl);
        }
        let Some(host) = url.host() else { return CookieSetOutcome::invalid(MissingHost) };
        let host_name = host.to_string();
        let mut attrs = field.split(';');
        let pair = attrs.next().unwrap_or_default();
        let (name, value) = pair.split_once('=').unwrap_or(("", pair));
        let (name, value) = (name.trim_matches([' ', '\t']), value.trim_matches([' ', '\t']));
        if !valid_pair(name, value, self.limits.max_cookie_bytes) {
            return CookieSetOutcome::invalid(InvalidPair);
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
        let mut partitioned = false;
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
                "partitioned" => partitioned = true,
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
        let outcome = |c: &Cookie, rejected: Option<CookieRejectReason>| CookieSetOutcome {
            name: c.name.clone(), domain: c.domain.clone(), host_only: c.host_only, path: c.path.clone(),
            same_site: c.same_site, secure: c.secure, http_only: c.http_only, partitioned,
            expired: c.expires.is_some_and(|t| t <= now), accepted: rejected.is_none(), rejected,
        };
        if !same_site_or_navigation && cookie.same_site != SameSite::None {
            return outcome(&cookie, Some(ThirdPartySameSite));
        }
        if !http && cookie.http_only { return outcome(&cookie, Some(JsHttpOnly)); }
        if let Some(attr) = domain_attr {
            if !attr.is_ascii() {
                return outcome(&cookie, Some(NonAsciiDomain));
            }
            let domain = attr.to_ascii_lowercase();
            if !domain_matches(&host_name, &domain) {
                return outcome(&cookie, Some(DomainMismatch));
            }
            if !matches!(host, Host::Domain(_)) {
                if domain != host_name {
                    return outcome(&cookie, Some(DomainMismatch));
                }
                // RFC 6265bis §5.7: IP-literal cookies stay host-only even when
                // Domain matches the request host verbatim.
                cookie.host_only = true;
            } else if self.suffixes.registrable(&domain).is_some() {
                cookie.host_only = false;
                cookie.domain = domain;
            } else if domain != host_name {
                return outcome(&cookie, Some(PublicSuffixDomain));
            }
        }
        let secure_origin = is_potentially_trustworthy(url);
        let rejection = if cookie.secure && !secure_origin { Some(SecureOnInsecureOrigin) }
            else if cookie.same_site == SameSite::None && !cookie.secure { Some(SameSiteNoneWithoutSecure) }
            else if has_prefix_ignore_case(name, "__Secure-") && !cookie.secure { Some(SecurePrefixWithoutSecure) }
            else if has_prefix_ignore_case(name, "__Host-") && (!cookie.secure || domain_attr.is_some() || path_attr != Some("/")) {
                Some(HostPrefixViolation)
            } else { None };
        if rejection.is_some() { return outcome(&cookie, rejection); }
        self.cookies.retain(|c| c.expires.is_none_or(|t| t > now));
        if !secure_origin
            && self.cookies.iter().any(|c| {
                c.secure
                    && c.name == name
                    && (domain_matches(&cookie.domain, &c.domain)
                        || domain_matches(&c.domain, &cookie.domain))
                    && path_matches(&cookie.path, &c.path)
            })
        {
            return outcome(&cookie, Some(InsecureOverwriteSecure));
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
            return outcome(&cookie, Some(JsOverwriteHttpOnly));
        }
        let expired = cookie.expires.is_some_and(|t| t <= now);
        let accepted = outcome(&cookie, None);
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
            (None, true) => {
                persistent_changed = false;
            }
        }
        if persistent_changed {
            self.persistent_rev += 1;
        }
        accepted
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
        self.select_mut(url, true, true, false, now, None)
    }
    fn selected(&self, url: &Url, http: bool, same_site: bool, lax_navigation: bool, now: i64) -> Vec<usize> {
        if !matches!(url.scheme(), "http" | "https") {
            return Vec::new();
        }
        let Some(host) = url.host().map(ToString::to_string) else {
            return Vec::new();
        };
        let secure_origin = is_potentially_trustworthy(url);
        let mut selected: Vec<usize> = (0..self.cookies.len())
            .filter(|&i| {
                let c = &self.cookies[i];
                c.matches_host(&host)
                    && path_matches(url.path(), &c.path)
                    && (!c.secure || secure_origin)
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
        diag_names: Option<&mut String>,
    ) -> String {
        let selected = self.selected(url, http, same_site, lax_navigation, now);
        // A nameless cookie serializes as just its value, which may itself contain '='.
        // Capture names while selection still distinguishes the two.
        if let Some(names) = diag_names {
            for &i in &selected {
                crate::diag::append_cookie_name(names, &self.cookies[i].name);
            }
        }
        for &i in &selected {
            self.cookies[i].last_access = now;
        }
        self.serialize(&selected)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_host_persists_domain_cookie_deletions_and_keeps_other_hosts() {
        let dir = std::env::temp_dir().join(format!("cookie-host-clear-{}", std::process::id()));
        let path = dir.join("cookies.json");
        let shared = SharedCookieJar::load_or_create(path.clone());
        let parent = Url::parse("https://example.test/").unwrap();
        let child = Url::parse("https://a.example.test/account").unwrap();
        let sibling = Url::parse("https://b.example.test/").unwrap();
        {
            let mut jar = shared.lock().unwrap();
            assert!(jar.set_cookie(&parent, "private=1; Max-Age=86400"));
            assert!(jar.set_cookie(&parent, "shared=1; Domain=example.test; HttpOnly; Secure; Max-Age=86400"));
            assert!(jar.set_cookie(&sibling, "sibling=1; Max-Age=86400"));
            assert!(jar.set_cookie(&child, "session=1; Path=/account"));
            assert!(jar.set_cookie_at(&child, "expired=1; Max-Age=1", now_secs() - 10));
        }
        shared.flush_if_dirty().unwrap();
        {
            let mut jar = shared.lock().unwrap();
            assert_eq!(jar.count_for_host(" A.EXAMPLE.TEST "), 2);
            let rev = jar.persistent_revision();
            assert_eq!(jar.clear_for_host("A.EXAMPLE.TEST"), 3, "also dispose of expired records");
            assert!(jar.persistent_revision() > rev);
            assert_eq!(jar.clear_for_host("a.example.test"), 0);
        }
        shared.flush_if_dirty().unwrap();
        let reloaded = SharedCookieJar::load_or_create(path);
        let jar = reloaded.lock().unwrap();
        assert_eq!(jar.cookie_header(&child), "");
        assert_eq!(jar.cookie_header(&parent), "private=1");
        assert_eq!(jar.cookie_header(&sibling), "sibling=1");
        std::fs::remove_dir_all(dir).unwrap();
    }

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

    #[test]
    fn cookie_jar_list_and_delete_single_cookie_preserves_siblings() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://a.example.test/account/x").unwrap();
        assert!(jar.set_cookie(&url, "zeta=1; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=3600"));
        assert!(jar.set_cookie(&url, "alpha=22; Path=/"));
        assert!(jar.set_cookie(&url, "deep=3; Path=/account"));
        assert!(jar.set_cookie(&url, "wide=4; Domain=example.test; Path=/; SameSite=None; Secure; Max-Age=3600"));
        assert!(jar.set_cookie_at(&url, "gone=1; Max-Age=1", now_secs() - 10));
        let list = jar.cookies_for_host(" A.Example.Test ");
        let keys = |list: &[CookieInfo]| -> Vec<(String, String, String)> {
            list.iter().map(|c| (c.domain.clone(), c.path.clone(), c.name.clone())).collect()
        };
        let key = |d: &str, p: &str, n: &str| (d.to_string(), p.to_string(), n.to_string());
        let (host, site) = ("a.example.test", "example.test");
        assert_eq!(
            keys(&list),
            [key(host, "/", "alpha"), key(host, "/", "zeta"), key(host, "/account", "deep"), key(site, "/", "wide")],
            "live cookies only, sorted by domain, path and name"
        );
        let (alpha, zeta, wide) = (&list[0], &list[1], &list[3]);
        assert!(zeta.secure && zeta.http_only && zeta.host_only && zeta.same_site == SameSite::Strict);
        assert!(zeta.expires.is_some_and(|t| t > now_secs()), "Max-Age gives an expiry");
        assert!(!alpha.secure && !alpha.http_only && alpha.expires.is_none(), "a session cookie");
        assert_eq!((alpha.value.as_str(), alpha.size_bytes), ("22", 7));
        assert!(!wide.host_only && wide.same_site == SameSite::None);

        let rev = jar.persistent_revision();
        assert!(!jar.delete_cookie(host, false, "/", "alpha"), "host_only is part of the key");
        assert!(jar.delete_cookie(host, true, "/", "alpha"));
        assert_eq!(jar.persistent_revision(), rev, "a session cookie is not persisted");
        assert!(jar.delete_cookie(host, true, "/", "zeta"));
        assert_eq!(jar.persistent_revision(), rev + 1, "a persistent cookie's removal is");
        assert!(!jar.delete_cookie(host, true, "/", "zeta"), "already gone");
        assert_eq!(keys(&jar.cookies_for_host(host)), [key(host, "/account", "deep"), key(site, "/", "wide")]);
    }
}
