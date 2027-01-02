#![forbid(unsafe_code)]

mod hsts;
mod persist;
pub use hsts::HstsStore;
pub use persist::SharedCookieJar;

use crate::{client::is_potentially_trustworthy, fetch::ClientHintStore, Host, Origin, PublicSuffixList, Url};
use makepad_civil_time::{days_in_month, from_ymd, now_secs, MONTH_ABBR};
use std::cmp::Reverse;
use std::collections::HashMap;

pub const MAX_COOKIE_BYTES: usize = 4096;
/// CHIPS storage budget per embedded site within a top-level site.
pub const MAX_PARTITION_BYTES: usize = 10 * 1024;
pub const MAX_COOKIES_PER_DOMAIN: usize = 50;
pub const MAX_COOKIES_TOTAL: usize = 3000;
/// RFC 6265bis §5.5: no cookie outlives 400 days (Safari's cap too).
pub const MAX_COOKIE_LIFETIME_SECS: i64 = 400 * 86_400;
/// RFC 6265bis' Lax-allowing-unsafe enforcement: how long a cookie without a `SameSite`
/// attribute still rides a cross-site top-level navigation by an unsafe method, as in Chromium.
const LAX_ALLOW_UNSAFE_SECS: i64 = 120;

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

/// RFC 6265bis' same-site-flag: what the last `SameSite` attribute named, `Unspecified` (the
/// RFC's "Default") when it named none of the three. Unspecified cookies are enforced as Lax.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SameSiteFlag {
    Strict,
    Lax,
    None,
    Unspecified,
}

impl SameSiteFlag {
    fn enforced(self) -> SameSite {
        match self {
            Self::Strict => SameSite::Strict,
            Self::None => SameSite::None,
            Self::Lax | Self::Unspecified => SameSite::Lax,
        }
    }
}

/// RFC 6265bis §5.2: how a request stands to its client's "site for cookies", which decides the
/// SameSite cookies it carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SiteContext {
    SameSite,
    /// A cross-site top-level navigation by a safe method: Lax cookies ride along.
    LaxNavigation,
    /// A cross-site top-level navigation by an unsafe method, such as a form `POST`: only
    /// young cookies without a `SameSite` attribute ride along (Lax-allowing-unsafe).
    UnsafeNavigation,
    CrossSite,
}

impl SiteContext {
    fn sends(self, cookie: &Cookie, now: i64) -> bool {
        match (self, cookie.same_site) {
            (Self::SameSite, _) | (_, SameSiteFlag::None) => true,
            (Self::LaxNavigation, SameSiteFlag::Lax | SameSiteFlag::Unspecified) => true,
            (Self::UnsafeNavigation, SameSiteFlag::Unspecified) => now.saturating_sub(cookie.created_at) <= LAX_ALLOW_UNSAFE_SECS,
            _ => false,
        }
    }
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
    /// Schemeful top-level site, e.g. `https://example.test`, for CHIPS cookies.
    pub partition_key: Option<String>,
    pub size_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieRejectReason {
    InvalidSchemeOrCtl, MissingHost, InvalidPair, ThirdPartySameSite, JsHttpOnly, NonAsciiDomain,
    DomainMismatch, PublicSuffixDomain, SecureOnInsecureOrigin, SameSiteNoneWithoutSecure,
    SecurePrefixWithoutSecure, HostPrefixViolation, InsecureOverwriteSecure, JsOverwriteHttpOnly,
    HttpPrefixViolation, NonAsciiPath, PartitionedWithoutSecure, MissingPartitionKey,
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

#[derive(Clone, Debug, PartialEq, Eq)]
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
    modified: u64,
    secure: bool,
    http_only: bool,
    same_site: SameSiteFlag,
    partition_key: Option<String>,
}
impl Cookie {
    fn info(&self) -> CookieInfo {
        CookieInfo {
            name: self.name.clone(),
            value: self.value.clone(),
            domain: self.domain.clone(),
            host_only: self.host_only,
            path: self.path.clone(),
            expires: self.expires,
            secure: self.secure,
            http_only: self.http_only,
            same_site: self.same_site.enforced(),
            partition_key: self.partition_key.clone(),
            size_bytes: pair_bytes(&self.name, &self.value),
        }
    }

    fn matches_host(&self, host: &str) -> bool {
        host == self.domain || (!self.host_only && domain_matches(host, &self.domain))
    }

    fn same_key(&self, other: &Self) -> bool {
        self.name == other.name && self.domain == other.domain
            && self.host_only == other.host_only && self.path == other.path
            && self.partition_key == other.partition_key
    }

    fn prefix_rejection(&self, host_scope: bool) -> Option<CookieRejectReason> {
        use CookieRejectReason::*;
        if has_prefix_ignore_case(&self.name, "__Secure-") && !self.secure {
            return Some(SecurePrefixWithoutSecure);
        }
        if has_prefix_ignore_case(&self.name, "__Host-") && (!self.secure || !host_scope) {
            return Some(HostPrefixViolation);
        }
        if (!self.secure || !self.http_only)
            && (has_prefix_ignore_case(&self.name, "__Http-") || has_prefix_ignore_case(&self.name, "__Host-Http-"))
        {
            return Some(HttpPrefixViolation);
        }
        None
    }

    fn lru_key(&self) -> (i64, i64, u64) {
        (self.last_access, self.created_at, self.seq)
    }
    fn site_eviction_key(&self) -> (bool, (i64, i64, u64)) {
        (self.secure, self.lru_key())
    }
}
#[derive(Default, Debug)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
    pub(crate) suffixes: PublicSuffixList,
    limits: CookieLimits,
    next_seq: u64,
    /// Bumped whenever a persistent cookie is added, replaced or removed.
    persistent_rev: u64,
    /// RFC 8942 §4.1: what origins asked for with `Accept-CH` goes when their cookies do.
    pub(crate) hints: ClientHintStore,
}
fn has_prefix_ignore_case(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}
fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, 0x00..=0x08 | 0x0a..=0x1f | 0x7f))
}
fn pair_bytes(name: &str, value: &str) -> usize {
    // HTTP octets are represented as Latin-1 throughout this crate. DOM
    // assignments enter the jar after conversion to their UTF-8 octets.
    name.chars().count() + value.chars().count()
}
fn valid_pair(name: &str, value: &str, limit: usize) -> bool {
    !(name.is_empty() && (value.is_empty() || has_prefix_ignore_case(value, "__Secure-")
        || has_prefix_ignore_case(value, "__Host-") || has_prefix_ignore_case(value, "__Http-")))
        && pair_bytes(name, value) <= limit.min(MAX_COOKIE_BYTES)
        && !name.contains([';', '=']) && !value.contains(';') && !has_ctl(name) && !has_ctl(value)
}
fn cookie_scheme(scheme: &str) -> Option<&'static str> {
    match scheme {
        "http" | "ws" => Some("http"),
        "https" | "wss" => Some("https"),
        _ => None,
    }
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

    /// Live cookies across all partitions, sorted by domain, path and name.
    pub fn cookies_for_host(&self, host: &str) -> Vec<CookieInfo> {
        let host = host.trim().to_ascii_lowercase();
        let now = now_secs();
        let mut cookies: Vec<_> = self.cookies.iter()
            .filter(|c| c.matches_host(&host) && c.expires.is_none_or(|t| t > now))
            .map(Cookie::info).collect();
        cookies.sort_by(|a, b| (&a.domain, &a.path, &a.name).cmp(&(&b.domain, &b.path, &b.name)));
        cookies
    }

    /// Clear all partitions, including session cookies and client hints.
    pub fn clear(&mut self) {
        self.hints = Default::default();
        self.discard(|_, _| true);
    }

    /// Delete one exact unpartitioned key from this jar.
    pub fn delete_cookie(&mut self, domain: &str, host_only: bool, path: &str, name: &str) -> bool {
        self.delete_cookie_in_partition(domain, host_only, path, name, None)
    }
    /// Delete an exact key using the partition shown in `CookieInfo`.
    pub fn delete_cookie_in_partition(
        &mut self, domain: &str, host_only: bool, path: &str, name: &str, partition_key: Option<&str>,
    ) -> bool {
        let Some(index) = self.cookies.iter().position(|c| {
            c.domain == domain && c.host_only == host_only && c.path == path && c.name == name
                && c.partition_key.as_deref() == partition_key
        }) else {
            return false;
        };
        if self.cookies.remove(index).expires.is_some() {
            self.persistent_rev += 1;
        }
        true
    }

    /// Removes session and persistent cookies applicable to this host, across all paths, and the
    /// client hints its origins asked for.
    pub fn clear_for_host(&mut self, host: &str) -> usize {
        let host = host.trim().to_ascii_lowercase();
        self.hints.clear_for_host(&host);
        self.discard(|c, _| c.matches_host(&host))
    }

    /// Removes the cookies that the site of `origin` has under the top-level site of `top_level`,
    /// the unpartitioned ones included (`Clear-Site-Data: "cookies"`).
    pub(crate) fn clear_site(&mut self, origin: &Origin, top_level: &Origin) -> usize {
        let Origin::Tuple { host, .. } = origin else { return 0 };
        let site = self.group_key(host).to_owned();
        let partition = self.partition_key(top_level);
        self.discard(|c, suffixes| {
            suffixes.registrable(&c.domain).unwrap_or(&c.domain) == site
                && (c.partition_key.is_none() || c.partition_key == partition)
        })
    }

    fn discard(&mut self, remove: impl Fn(&Cookie, &PublicSuffixList) -> bool) -> usize {
        let before = self.cookies.len();
        let mut persistent = false;
        self.cookies.retain(|c| {
            let remove = remove(c, &self.suffixes);
            persistent |= remove && c.expires.is_some();
            !remove
        });
        if persistent { self.persistent_rev += 1; }
        before - self.cookies.len()
    }
    pub fn set_cookie(&mut self, url: &Url, field: &str) -> bool {
        self.set_from_response(url, field, true)
    }
    pub fn set_cookie_at(&mut self, url: &Url, field: &str, now: i64) -> bool {
        self.store_detailed(url, field, now, true, true).accepted
    }
    /// Store a first-party document.cookie assignment, preserving HttpOnly cookies.
    pub fn set_cookie_from_js(&mut self, url: &Url, field: &str) -> bool {
        self.set_document_cookie(url, &url.origin(), field)
    }
    /// Store a document.cookie assignment in a page embedded at `top_level`.
    pub fn set_document_cookie(&mut self, url: &Url, top_level: &Origin, field: &str) -> bool {
        // The DOM supplies Unicode. Store its UTF-8 bytes like a Set-Cookie
        // header, so both APIs use the same keys and octet limits.
        let encoded;
        let field = if field.is_ascii() {
            field
        } else {
            encoded = field.bytes().map(char::from).collect::<String>();
            &encoded
        };
        let same_site = self.same_site(top_level, &url.origin());
        self.store(url, field, now_secs(), same_site, false, Some(top_level)).accepted
    }
    pub(crate) fn set_from_response(
        &mut self,
        url: &Url,
        field: &str,
        same_site_or_navigation: bool,
    ) -> bool {
        self.set_from_response_detailed(url, field, same_site_or_navigation).accepted
    }
    pub fn set_from_response_detailed(&mut self, url: &Url, field: &str, same_site_or_navigation: bool) -> CookieSetOutcome {
        self.store_detailed(url, field, now_secs(), same_site_or_navigation, true)
    }

    /// Apply a Set-Cookie with separate redirect-chain SameSite and top-level site context.
    pub fn set_from_response_for_site(
        &mut self, url: &Url, field: &str, same_site_or_navigation: bool, top_level: &Origin,
    ) -> CookieSetOutcome {
        self.store(url, field, now_secs(), same_site_or_navigation, true, Some(top_level))
    }

    pub fn store_detailed(
        &mut self,
        url: &Url,
        field: &str,
        now: i64,
        same_site_or_navigation: bool,
        http: bool,
    ) -> CookieSetOutcome {
        // A legacy cross-site call cannot identify a CHIPS partition.
        let site = same_site_or_navigation.then(|| url.origin());
        self.store(url, field, now, same_site_or_navigation, http, site.as_ref())
    }

    fn store(
        &mut self,
        url: &Url,
        field: &str,
        now: i64,
        same_site_or_navigation: bool,
        http: bool,
        top_level: Option<&Origin>,
    ) -> CookieSetOutcome {
        use CookieRejectReason::*;
        if cookie_scheme(url.scheme()).is_none() || has_ctl(field) {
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
            modified: 0,
            secure: false,
            http_only: false,
            same_site: SameSiteFlag::Unspecified,
            partition_key: None,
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
                "domain" => domain_attr = (!v.is_empty()).then_some(v.strip_prefix('.').unwrap_or(v)),
                "path" => path_attr = Some(v),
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
                        SameSiteFlag::None
                    } else if v.eq_ignore_ascii_case("strict") {
                        SameSiteFlag::Strict
                    } else if v.eq_ignore_ascii_case("lax") {
                        SameSiteFlag::Lax
                    } else {
                        SameSiteFlag::Unspecified
                    }
                }
                _ => {}
            }
        }
        if let Some(path) = path_attr.filter(|v| v.starts_with('/')) {
            cookie.path = path.into();
        }
        let outcome = |c: &Cookie, rejected: Option<CookieRejectReason>| CookieSetOutcome {
            name: c.name.clone(), domain: c.domain.clone(), host_only: c.host_only, path: c.path.clone(),
            same_site: c.same_site.enforced(), secure: c.secure, http_only: c.http_only, partitioned,
            expired: c.expires.is_some_and(|t| t <= now), accepted: rejected.is_none(), rejected,
        };
        if !cookie.path.is_ascii() {
            return outcome(&cookie, Some(NonAsciiPath));
        }
        if !same_site_or_navigation && cookie.same_site != SameSiteFlag::None {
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
            else if cookie.same_site == SameSiteFlag::None && !cookie.secure { Some(SameSiteNoneWithoutSecure) }
            else if partitioned && !cookie.secure { Some(PartitionedWithoutSecure) }
            else { cookie.prefix_rejection(domain_attr.is_none() && path_attr == Some("/")) };
        if rejection.is_some() { return outcome(&cookie, rejection); }
        if partitioned {
            cookie.partition_key = top_level.and_then(|site| self.partition_key(site));
            if cookie.partition_key.is_none() {
                return outcome(&cookie, Some(MissingPartitionKey));
            }
        }
        let before = self.cookies.len();
        self.cookies.retain(|c| c.expires.is_none_or(|t| t > now));
        if self.cookies.len() != before {
            self.persistent_rev += 1;
        }
        if !secure_origin
            && self.cookies.iter().any(|c| {
                c.secure
                    && c.name == name
                    && c.partition_key == cookie.partition_key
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
                // Repeated Set-Cookie fields on a burst of responses often
                // have identical expiry and attributes down to the second.
                cookie.modified = old.modified;
                if cookie == *old { return accepted; }
                cookie.modified = self.persistent_rev + 1;
                self.cookies[i] = cookie;
                if partitioned {
                    // Replacement can increase the partition's byte total.
                    persistent_changed |= self.enforce_limits(i);
                }
            }
            (None, false) => {
                cookie.modified = self.persistent_rev + 1;
                cookie.seq = self.next_seq;
                self.next_seq += 1;
                self.cookies.push(cookie);
                persistent_changed |= self.enforce_limits(self.cookies.len() - 1);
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
    /// Apply site limits separately for each partition. A large cookie can
    /// displace more than one smaller cookie under the CHIPS byte budget.
    fn site_victims<'a>(&self, members: &'a mut [usize]) -> &'a mut [usize] {
        let mut excess = members.len().saturating_sub(self.limits.max_per_domain);
        let bytes = |i: usize| pair_bytes(&self.cookies[i].name, &self.cookies[i].value);
        let mut over_bytes = if self.cookies[members[0]].partition_key.is_some() {
            members.iter().map(|&i| bytes(i)).sum::<usize>().saturating_sub(MAX_PARTITION_BYTES)
        } else {
            0
        };
        if excess == 0 && over_bytes == 0 {
            return &mut members[..0];
        }
        members.sort_unstable_by_key(|&i| self.cookies[i].site_eviction_key());
        for (n, &i) in members.iter().enumerate() {
            if over_bytes == 0 { break; }
            over_bytes = over_bytes.saturating_sub(bytes(i));
            excess = excess.max(n + 1);
        }
        &mut members[..excess]
    }
    fn enforce_limits(&mut self, changed: usize) -> bool {
        let cookie = &self.cookies[changed];
        let domain = cookie.domain.as_str();
        let key = self.group_key(domain);
        let mut members: Vec<_> = (0..self.cookies.len()).filter(|&i| {
            let c = &self.cookies[i];
            c.partition_key == cookie.partition_key && (c.domain == domain
                || (domain_matches(&c.domain, key) && self.group_key(&c.domain) == key))
        }).collect();
        let victims = self.site_victims(&mut members);
        victims.sort_unstable();
        let mut persistent = false;
        for &i in victims.iter().rev() {
            persistent |= self.cookies.swap_remove(i).expires.is_some();
        }
        if self.cookies.len() > self.limits.max_total {
            let (index, _) = self.cookies.iter().enumerate().min_by_key(|(_, c)| c.lru_key()).unwrap();
            persistent |= self.cookies.swap_remove(index).expires.is_some();
        }
        persistent
    }
    /// Applies both caps to a whole jar at once (after a load).
    fn enforce_all(&mut self) {
        let mut groups: HashMap<_, Vec<usize>> = HashMap::new();
        for (i, c) in self.cookies.iter().enumerate() {
            groups.entry((self.group_key(&c.domain), c.partition_key.as_deref())).or_default().push(i);
        }
        let mut doomed = vec![false; self.cookies.len()];
        for members in groups.values_mut() {
            for &i in self.site_victims(members).iter() {
                doomed[i] = true;
            }
        }
        let mut i = 0;
        self.cookies.retain(|_| {
            i += 1;
            !doomed[i - 1]
        });
        if self.cookies.len() > self.limits.max_total {
            self.cookies.sort_by_key(Cookie::lru_key);
            self.cookies.drain(..self.cookies.len() - self.limits.max_total);
        }
    }
    pub fn cookie_header(&self, url: &Url) -> String {
        self.cookie_header_for_request(url, &url.origin())
    }
    pub fn cookie_header_for_js(&self, url: &Url) -> String {
        self.document_cookie(url, &url.origin())
    }
    /// Cookies visible to document.cookie under the supplied top-level site.
    pub fn document_cookie(&self, url: &Url, top_level: &Origin) -> String {
        self.select(url, top_level, false)
    }
    /// The cookies of [`Self::document_cookie`] in its order, with their attributes: what a
    /// CookieStore compares to see that only an expiry or `SameSite` changed. Names and values
    /// hold one character per octet.
    pub fn document_cookies(&self, url: &Url, top_level: &Origin) -> Vec<CookieInfo> {
        self.selected(url, top_level, false, self.document_context(url, top_level), now_secs())
            .into_iter().map(|i| self.cookies[i].info()).collect()
    }
    /// Cookies for a subresource or WebSocket, including HttpOnly cookies.
    pub fn cookie_header_for_request(&self, url: &Url, top_level: &Origin) -> String {
        self.select(url, top_level, true)
    }
    /// Apply a Set-Cookie field from a subresource response.
    pub fn set_cookie_from_response(&mut self, url: &Url, top_level: &Origin, field: &str) -> bool {
        let same_site = self.same_site(top_level, &url.origin());
        self.set_from_response_for_site(url, field, same_site, top_level).accepted
    }
    fn partition_key(&self, top_level: &Origin) -> Option<String> {
        let Origin::Tuple { scheme, host, .. } = top_level else { return None };
        Some(format!("{}://{}", cookie_scheme(scheme)?, self.group_key(host)))
    }
    /// A document's own requests and script: same-site when it is with its top-level site.
    fn document_context(&self, url: &Url, top_level: &Origin) -> SiteContext {
        if self.same_site(top_level, &url.origin()) { SiteContext::SameSite } else { SiteContext::CrossSite }
    }
    pub(crate) fn same_site(&self, a: &Origin, b: &Origin) -> bool {
        if let (Origin::Tuple { scheme: left, .. }, Origin::Tuple { scheme: right, .. }) = (a, b) {
            if left != right && cookie_scheme(left).is_some_and(|s| Some(s) == cookie_scheme(right)) {
                return self.partition_key(a) == self.partition_key(b);
            }
        }
        a.same_site_with(b, &self.suffixes)
    }
    /// Like `cookie_header` at a given time, recording the access for LRU eviction.
    pub fn cookie_header_at(&mut self, url: &Url, now: i64) -> String {
        self.select_mut(url, &url.origin(), SiteContext::SameSite, now, None)
    }
    fn selected(&self, url: &Url, top_level: &Origin, http: bool, context: SiteContext, now: i64) -> Vec<usize> {
        if cookie_scheme(url.scheme()).is_none() {
            return Vec::new();
        }
        let Some(host) = url.host().map(ToString::to_string) else {
            return Vec::new();
        };
        let secure_origin = is_potentially_trustworthy(url);
        let partition = std::cell::OnceCell::new();
        let mut selected: Vec<usize> = (0..self.cookies.len())
            .filter(|&i| {
                let c = &self.cookies[i];
                c.matches_host(&host)
                    && path_matches(url.path(), &c.path)
                    && (!c.secure || secure_origin)
                    && (http || !c.http_only)
                    && c.expires.is_none_or(|t| t > now)
                    && (c.partition_key.is_none()
                        || &c.partition_key == partition.get_or_init(|| self.partition_key(top_level)))
                    && context.sends(c, now)
            })
            .collect();
        // RFC 6265bis §5.8.3: longer paths first, then earlier creation.
        selected.sort_by_key(|&i| {
            let c = &self.cookies[i];
            (Reverse(c.path.len()), c.created_at, c.seq)
        });
        selected
    }
    fn serialize(&self, selected: &[usize], http: bool) -> String {
        let mut out = String::new();
        for &i in selected {
            let c = &self.cookies[i];
            if !out.is_empty() { out.push_str("; "); }
            if !c.name.is_empty() {
                append_cookie_text(&mut out, &c.name, http);
                out.push('=');
            }
            append_cookie_text(&mut out, &c.value, http);
        }
        out
    }
    fn select(&self, url: &Url, top_level: &Origin, http: bool) -> String {
        self.serialize(&self.selected(url, top_level, http, self.document_context(url, top_level), now_secs()), http)
    }
    /// `select` that also records the access time of each cookie it returns.
    pub(crate) fn select_mut(
        &mut self,
        url: &Url,
        top_level: &Origin,
        context: SiteContext,
        now: i64,
        diag_names: Option<&mut String>,
    ) -> String {
        let selected = self.selected(url, top_level, true, context, now);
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
        self.serialize(&selected, true)
    }
}

fn append_cookie_text(out: &mut String, text: &str, http: bool) {
    // Decode UTF-8 separately for each DOM name and value. Preserve legacy
    // Latin-1 text when a field is not a valid UTF-8 sequence.
    if !http && !text.is_ascii() {
        let bytes: Result<Vec<_>, _> = text.chars().map(u8::try_from).collect();
        if let Ok(bytes) = bytes {
            if let Ok(decoded) = std::str::from_utf8(&bytes) {
                out.push_str(decoded);
                return;
            }
        }
    }
    out.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_key_is_schemeful_site_and_part_of_cookie_identity() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://cdn.widget.test/").unwrap();
        let a = Url::parse("https://shop.example.co.uk:8443/").unwrap().origin();
        let sibling = Url::parse("https://news.example.co.uk/").unwrap().origin();
        let b = Url::parse("https://other.co.uk/").unwrap().origin();
        let plain = Url::parse("http://shop.example.co.uk/").unwrap().origin();
        let attrs = "SameSite=None; Secure; pArTiTiOnEd";
        assert!(jar.set_cookie(&url, "id=shared; SameSite=None; Secure"));
        assert!(jar.set_cookie_from_response(&url, &a, &format!("id=a; {attrs}; HttpOnly")));
        assert!(jar.set_document_cookie(&url, &b, &format!("id=b; {attrs}")));
        assert!(!jar.set_document_cookie(&url, &sibling, &format!("id=blocked; {attrs}")));
        assert!(!jar.set_document_cookie(&url, &b, "id=blocked; Secure; Partitioned; SameSite=Lax"));
        assert!(!jar.set_cookie_from_response(&url, &Origin::opaque(), &format!("id=x; {attrs}")));
        assert_eq!(jar.cookie_header_for_request(&url, &sibling), "id=shared; id=a");
        assert_eq!(jar.document_cookie(&url, &a), "id=shared");
        assert_eq!(jar.document_cookie(&url, &b), "id=shared; id=b");
        assert_eq!(jar.cookie_header_for_request(&url, &plain), "id=shared");
        assert_eq!(jar.cookie_header(&url), "id=shared");
        assert!(jar.set_cookie_from_response(&url, &sibling, &format!("id=; {attrs}; Max-Age=0")));
        assert_eq!(jar.cookie_header_for_request(&url, &a), "id=shared");
        assert!(jar.delete_cookie("cdn.widget.test", true, "/", "id"));
        assert_eq!(jar.cookie_header_for_request(&url, &b), "id=b");
        let list = jar.cookies_for_host("cdn.widget.test");
        assert_eq!(list[0].partition_key.as_deref(), Some("https://other.co.uk"));
        assert!(jar.delete_cookie_in_partition("cdn.widget.test", true, "/", "id", list[0].partition_key.as_deref()));
        assert!(jar.is_empty());
    }

    #[test]
    fn fetch_keeps_frame_partition_through_redirects_and_isolates_top_level_loads() {
        use crate::{FetchClient, FetchMetadata, FetchRequest, MockTransport, RawHttpResponse, RequestDestination};
        let start = Url::parse("https://widget.test/start").unwrap();
        let echo = Url::parse("https://widget.test/echo").unwrap();
        let mut mock = MockTransport::default();
        let mut issue = RawHttpResponse::new(302, vec![]);
        issue.headers.push(("Location".into(), "/echo".into()));
        issue.headers.push(("Set-Cookie".into(), "id=frame; Secure; Partitioned; SameSite=None".into()));
        mock.insert("GET", &start, issue);
        let mut reply = RawHttpResponse::new(200, vec![]);
        reply.headers.push(("Cache-Control".into(), "no-store".into()));
        mock.insert("GET", &echo, reply);
        let mut client = FetchClient::new(mock);
        for (target, parent) in [
            (&start, "https://shop.example.test/"),
            (&echo, "https://other.test/"),
            (&echo, "https://news.example.test/"),
        ] {
            let req = FetchRequest::iframe_navigate(target.clone(), Url::parse(parent).unwrap().origin());
            let meta = FetchMetadata { destination: RequestDestination::Iframe, ..Default::default() };
            client.fetch_with_meta(req, meta).unwrap();
        }
        client.fetch(FetchRequest::get(echo)).unwrap();
        let requests = client.transport.requests();
        let sent: Vec<_> = requests.iter().map(|req| crate::http::values(&req.headers, "cookie").next()).collect();
        assert_eq!(sent, [None, Some("id=frame"), None, Some("id=frame"), None]);
    }

    /// A document of `frame` makes a same-origin `fetch()` under the top-level site `top`.
    fn frame_fetch(client: &mut crate::FetchClient<crate::MockTransport>, url: &Url, frame: &Origin, top: Option<&Origin>) -> String {
        crate::fetch::with_top_level_site(top.cloned(), || client.fetch(crate::FetchRequest::cors(url.clone(), frame.clone()))).unwrap();
        let requests = client.transport.requests();
        let cookie = crate::http::values(&requests.last().unwrap().headers, "cookie").next().unwrap_or_default().to_owned();
        cookie
    }

    fn no_store(fields: &[&str]) -> crate::RawHttpResponse {
        let mut reply = crate::RawHttpResponse::new(200, vec![]);
        reply.headers.push(("Cache-Control".into(), "no-store".into()));
        reply.headers.extend(fields.iter().map(|field| ("Set-Cookie".into(), field.to_string().into())));
        reply
    }

    #[test]
    fn a_frame_partitions_chips_by_its_top_level_site_not_its_own_origin() {
        let issue = Url::parse("https://accounts.example/chip").unwrap();
        let echo = Url::parse("https://accounts.example/echo").unwrap();
        let frame = echo.origin();
        let site_a = Url::parse("https://www.site-a.example/").unwrap().origin();
        let site_b = Url::parse("https://site-b.example/").unwrap().origin();
        let mut mock = crate::MockTransport::default();
        mock.insert("GET", &issue, no_store(&["chip=1; Secure; Partitioned; SameSite=None; Path=/"]));
        mock.insert("GET", &echo, no_store(&[]));
        let mut client = crate::FetchClient::new(mock);
        assert_eq!(frame_fetch(&mut client, &issue, &frame, Some(&site_a)), "");
        let stored = client.cookies.cookies_for_host("accounts.example");
        assert_eq!(stored[0].partition_key.as_deref(), Some("https://site-a.example"), "keyed by the top-level site");
        assert_eq!(frame_fetch(&mut client, &echo, &frame, Some(&site_a)), "chip=1");
        assert_eq!(frame_fetch(&mut client, &echo, &frame, Some(&site_b)), "", "another top-level site has its own partition");
        assert_eq!(frame_fetch(&mut client, &echo, &frame, None), "", "nor is it the frame's own first-party jar");
        assert_eq!(client.cookies.document_cookie(&echo, &site_a), "chip=1");
        // A subresource (no-cors) of the frame reads the same partition.
        let image = crate::FetchMetadata { destination: crate::RequestDestination::Image, ..Default::default() };
        crate::fetch::with_top_level_site(Some(site_a.clone()), || {
            client.fetch_with_meta(crate::FetchRequest::no_cors(echo.clone(), frame.clone()), image)
        }).unwrap();
        let requests = client.transport.requests();
        assert_eq!(crate::http::values(&requests.last().unwrap().headers, "cookie").next(), Some("chip=1"));
        assert_eq!(frame_fetch(&mut client, &issue, &frame, Some(&site_b)), "");
        let partitions: Vec<_> = client.cookies.cookies_for_host("accounts.example").into_iter().map(|c| c.partition_key).collect();
        assert_eq!(partitions.len(), 2);
        assert!(partitions.contains(&Some("https://site-b.example".into())));
    }

    #[test]
    fn a_cross_site_frame_sends_and_sets_only_samesite_none_even_to_its_own_origin() {
        let api = Url::parse("https://accounts.example/api").unwrap();
        let inner = Url::parse("https://accounts.example/inner").unwrap();
        let frame = api.origin();
        let top = Url::parse("https://site-a.example/").unwrap().origin();
        let set = ["s2=1; SameSite=Strict; Secure", "l2=1; SameSite=Lax; Secure", "u2=1; Secure", "n2=1; SameSite=None; Secure"];
        let mut mock = crate::MockTransport::default();
        mock.insert("GET", &api, no_store(&set));
        mock.insert("GET", &inner, no_store(&set));
        let mut client = crate::FetchClient::new(mock);
        for field in ["strict=1; SameSite=Strict; Secure", "lax=1; SameSite=Lax; Secure", "unset=1; Secure", "none=1; SameSite=None; Secure"] {
            assert!(client.cookies.set_cookie(&api, field));
        }
        assert_eq!(frame_fetch(&mut client, &api, &frame, Some(&top)), "none=1");
        // The frame's own frame: a nested navigation of the same origin, still under `top`.
        let nested = crate::FetchRequest::iframe_navigate(inner.clone(), frame.clone());
        let iframe = crate::FetchMetadata { destination: crate::RequestDestination::Iframe, ..Default::default() };
        crate::fetch::with_top_level_site(Some(top.clone()), || client.fetch_with_meta(nested, iframe)).unwrap();
        let first_party = "strict=1; lax=1; unset=1; none=1; n2=1";
        assert_eq!(client.cookies.cookie_header(&api), first_party, "cross-site answers store SameSite=None alone");
        assert_eq!(frame_fetch(&mut client, &api, &frame, Some(&frame)), first_party, "under a same-site top-level site");
        let requests = client.transport.requests();
        let header = |i: usize, name: &str| crate::http::values(&requests[i].headers, name).next().unwrap_or_default().to_owned();
        assert_eq!(header(1, "cookie"), "none=1; n2=1");
        // Fetch Metadata §2.4 judges a request by its initiator, never by the top-level site.
        assert_eq!([header(0, "sec-fetch-site"), header(1, "sec-fetch-site")], ["same-origin", "same-origin"]);
        assert_eq!([header(0, "sec-fetch-mode"), header(1, "sec-fetch-dest")], ["cors", "iframe"]);
        assert_eq!(client.cookies.cookie_header(&api), "strict=1; lax=1; unset=1; none=1; n2=1; s2=1; l2=1; u2=1");
    }

    #[test]
    fn unspecified_samesite_rides_a_cross_site_top_level_post_for_two_minutes() {
        let callback = Url::parse("https://rp.example/callback").unwrap();
        let home = Url::parse("https://rp.example/home").unwrap();
        let idp = Url::parse("https://idp.example/authorize").unwrap();
        let mut mock = crate::MockTransport::default();
        let mut moved = crate::RawHttpResponse::new(303, vec![]);
        moved.headers.push(("Location".into(), "/home".into()));
        mock.insert("POST", &callback, moved);
        mock.insert("GET", &home, no_store(&[]));
        let mut client = crate::FetchClient::new(mock);
        let now = now_secs();
        for (field, at) in [
            ("stale=1; Secure", now - 200), ("fresh=1; Secure", now), ("lax=1; SameSite=Lax; Secure", now),
            ("bogus=1; SameSite=Bogus; Secure", now), ("none=1; SameSite=None; Secure", now),
        ] {
            assert!(client.cookies.set_cookie_at(&callback, field, at));
        }
        // An OIDC `form_post` answer: the IdP's page posts the user back to the relying party.
        let post = crate::FetchRequest {
            method: "POST".into(), body: b"code=1".to_vec(), origin: Some(idp.origin()),
            ..crate::FetchRequest::get(callback.clone())
        };
        let document = crate::FetchMetadata {
            destination: crate::RequestDestination::Document, referrer: Some(idp.clone()), ..Default::default()
        };
        client.fetch_with_meta(post.clone(), document).unwrap();
        // The same form in a frame is no top-level navigation.
        let iframe = crate::FetchMetadata { destination: crate::RequestDestination::Iframe, ..Default::default() };
        client.fetch_with_meta(post, iframe).unwrap();
        let sent: Vec<_> = client.transport.requests().iter()
            .map(|req| format!("{} {}", req.method, crate::http::values(&req.headers, "cookie").next().unwrap_or_default()))
            .collect();
        assert_eq!(sent, [
            "POST fresh=1; bogus=1; none=1", "GET stale=1; fresh=1; lax=1; bogus=1; none=1",
            "POST none=1", "GET none=1",
        ]);
    }

    #[test]
    fn lax_allowing_unsafe_ends_after_120_seconds_and_spares_explicit_lax() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://rp.example/").unwrap();
        assert!(jar.set_cookie_at(&url, "unset=1", 1000));
        assert!(jar.set_cookie_at(&url, "lax=1; SameSite=Lax", 1000));
        assert!(jar.set_cookie_at(&url, "invalid=1; SameSite=Lax; SameSite=Extended", 1000));
        let mut send = |context, now| jar.select_mut(&url, &url.origin(), context, now, None);
        assert_eq!(send(SiteContext::UnsafeNavigation, 1000), "unset=1; invalid=1");
        assert_eq!(send(SiteContext::UnsafeNavigation, 1120), "unset=1; invalid=1");
        assert_eq!(send(SiteContext::UnsafeNavigation, 1121), "");
        assert_eq!(send(SiteContext::LaxNavigation, 1121), "unset=1; lax=1; invalid=1");
        assert_eq!(send(SiteContext::CrossSite, 1000), "");
        let info = jar.cookies_for_host("rp.example");
        assert!(info.iter().all(|c| c.same_site == SameSite::Lax), "all three are enforced as Lax");
    }

    #[test]
    fn partitioned_prefixes_and_secure_scope_survive_reload() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://store.example.test/").unwrap();
        let sub = Url::parse("https://sub.store.example.test/").unwrap();
        for field in [
            "p=1; Partitioned", "__sEcUrE-id=1; Partitioned",
            "__Host-id=1; Secure; Partitioned", "__HOST-id=1; Secure; Partitioned; Path=/a",
            "__host-id=1; Secure; Partitioned; Path=/; Domain=store.example.test",
        ] {
            assert!(!jar.set_cookie(&url, field), "{field}");
        }
        assert!(jar.set_cookie(&url, "__Host-id=plain; Path=/; Secure; Max-Age=600"));
        assert!(jar.set_cookie_from_js(&url, "__Host-id=chip; Path=/; Secure; Partitioned; Max-Age=600"));
        assert!(jar.set_cookie(&url, "__Secure-id=wide; Domain=store.example.test; Secure; Partitioned; Max-Age=600"));
        let now = now_secs();
        let json = jar.to_persistent_json(now);
        let restored = CookieJar::from_persistent_json(&json, now);
        assert_eq!(restored.to_persistent_json(now), json);
        assert_eq!(restored.cookie_header(&url), "__Host-id=plain; __Host-id=chip; __Secure-id=wide");
        assert_eq!(restored.cookie_header(&sub), "__Secure-id=wide");
        for bad in [
            json.replace("https://example.test", "https://sub.example.test"),
            json.replace("\"partition_key\":\"https://example.test\",", ""),
            json.replace("\"partition_key\":\"https://example.test\"", "\"partition_key\":false"),
        ] {
            assert_eq!(CookieJar::from_persistent_json(&bad, now).cookie_header(&url), "__Host-id=plain");
        }
    }

    #[test]
    fn unchanged_cookie_bursts_leave_the_durable_revision_alone() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://example.test/").unwrap();
        let field = "key=value; Path=/; Secure; HttpOnly; Max-Age=120";
        assert!(jar.set_cookie_at(&url, field, 100));
        let initial = jar.persistent_revision();
        for _ in 0..32 {
            assert!(jar.set_cookie_at(&url, field, 100));
        }
        assert_eq!(jar.persistent_revision(), initial);
        assert!(jar.set_cookie_at(&url, field, 101));
        assert_eq!(jar.persistent_revision(), initial + 1, "expiry changed");
        assert!(jar.set_cookie_at(&url, &format!("{field}; SameSite=Strict"), 101));
        assert_eq!(jar.persistent_revision(), initial + 2, "policy changed");
        assert!(jar.set_cookie_at(&url, "key=value; Secure; HttpOnly", 101));
        assert_eq!(jar.persistent_revision(), initial + 3, "session replacement retires the disk row");
    }

    #[test]
    fn websocket_cookies_share_http_schemeful_sites_and_secure_rules() {
        let mut jar = CookieJar::default();
        let page = Url::parse("https://app.example.test/").unwrap();
        let wss = Url::parse("wss://app.example.test:8443/chat").unwrap();
        let ws = Url::parse("ws://app.example.test/chat").unwrap();
        let other = Url::parse("https://other.test/").unwrap().origin();
        assert!(jar.set_cookie(&page, "sid=1; SameSite=Strict; Secure; HttpOnly"));
        assert!(jar.set_cookie(&page, "pref=2; Secure; Partitioned"));
        assert!(jar.set_cookie(&page, "lang=en"));
        assert_eq!(jar.cookie_header_for_request(&wss, &page.origin()), "sid=1; pref=2; lang=en");
        assert_eq!(jar.cookie_header_for_request(&wss, &other), "");
        assert_eq!(jar.cookie_header_for_request(&ws, &page.origin()), "");
        assert_eq!(jar.cookie_header_for_request(&ws, &Url::parse("http://app.example.test/").unwrap().origin()), "lang=en");
        assert!(!jar.set_cookie(&ws, "__Secure-plain=1; Secure"));
        assert!(jar.set_cookie_from_response(&wss, &other, "socket=3; Secure; Partitioned; SameSite=None"));
        assert_eq!(jar.cookie_header_for_request(&page, &other), "socket=3");
        assert_eq!(jar.cookie_header(&page), "sid=1; pref=2; lang=en");
    }

    #[test]
    fn partition_counts_are_independent_with_one_global_limit() {
        let limits = CookieLimits { max_per_domain: 1, max_total: 3, ..CookieLimits::default() };
        let url = Url::parse("https://cdn.widget.test/").unwrap();
        let sub = Url::parse("https://sub.widget.test/").unwrap();
        let a = Url::parse("https://a.test/").unwrap().origin();
        let b = Url::parse("https://b.test/").unwrap().origin();
        let attrs = "Secure; SameSite=None; Partitioned; Max-Age=600";
        let mut jar = CookieJar::with_limits(limits);
        assert!(jar.set_cookie(&url, "id=global; Secure; SameSite=None; Max-Age=600"));
        assert!(jar.set_cookie_from_response(&url, &a, &format!("id=a; {attrs}")));
        assert!(jar.set_cookie_from_response(&url, &b, &format!("id=b; {attrs}")));
        assert!(jar.set_cookie_from_response(&sub, &a, &format!("id=sub; {attrs}")));
        let now = now_secs();
        let mut jar = CookieJar::from_persistent_json_with(&jar.to_persistent_json(now), now, PublicSuffixList::default(), limits);
        assert_eq!(jar.cookie_header_for_request(&url, &a), "id=global");
        assert_eq!(jar.cookie_header_for_request(&url, &b), "id=global; id=b");
        assert_eq!(jar.cookie_header_for_request(&sub, &a), "id=sub");
        assert!(jar.set_cookie(&url, &format!("id=local; {attrs}")));
        assert_eq!(jar.len(), 3);
        assert_eq!(jar.cookie_header(&url), "id=local");
        assert_eq!(jar.cookie_header_for_request(&url, &b), "id=b");
    }

    #[test]
    fn pair_and_partition_budgets_use_wire_octets_on_insert_replace_and_load() {
        let url = Url::parse("https://widget.test/").unwrap();
        let mut jar = CookieJar::default();
        let field = |key: char, len: usize| format!("{key}={}; Secure; Partitioned; Max-Age=600", "ÿ".repeat(len - 1));
        assert!(!jar.set_cookie_at(&url, &field('a', 4097), 1));
        for (i, (key, len)) in [('a', 1024), ('b', 1024), ('c', 4096), ('d', 3072), ('e', 1024)].into_iter().enumerate() {
            assert!(jar.set_cookie_at(&url, &field(key, len), i as i64 + 1));
        }
        assert_eq!(jar.len(), 5);
        let json = jar.to_persistent_json(6);
        assert!(jar.set_cookie_at(&url, &field('e', 3072), 6));
        assert_eq!(jar.len(), 3, "the larger replacement evicts both oldest cookies");
        let over = json.replacen("\"name\":\"e\",\"value\":\"", &format!("\"name\":\"e\",\"value\":\"{}", "ÿ".repeat(2048)), 1);
        let mut loaded = CookieJar::from_persistent_json(&over, 6);
        assert_eq!(loaded.cookie_header_at(&url, 6), jar.cookie_header_at(&url, 6));
    }

    #[test]
    fn last_domain_and_path_control_scope() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://a.example.test/docs/item").unwrap();
        let sub = Url::parse("https://sub.a.example.test/docs/item").unwrap();
        assert!(jar.set_cookie(&url, "k=wide; Domain=.example.test"));
        assert!(jar.set_cookie(&url, "k=host; Domain=other.test; Domain= "));
        assert!(jar.set_cookie(&url, "k=local; Domain=example.test; Domain"));
        assert_eq!(jar.cookie_header(&sub), "k=wide");
        assert_eq!(jar.cookie_header(&url), "k=wide; k=local");
        assert!(!jar.set_cookie(&url, "k=bad; Domain=."));
        assert!(jar.set_cookie(&url, "p=1; Path=/é; Path=/docs"));
        assert!(!jar.set_cookie(&url, "p=2; Path=/docs; Path=/é"));
        assert!(jar.set_cookie(&url, "q=3; Path=relative"));
        assert_eq!(jar.cookie_header(&url), "k=wide; k=local; p=1; q=3");
    }

    #[test]
    fn http_prefixes_require_secure_httponly_and_survive_reload() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://example.test/").unwrap();
        for field in [
            "__Http-a=1; Secure", "__hTtp-a=1; HttpOnly", "=__Http-a=1; Secure; HttpOnly",
            "__Host-Http-b=2; Secure; Path=/", "__Host-Http-b=2; Secure; HttpOnly",
            "__Host-Http-b=2; Secure; HttpOnly; Domain=example.test; Path=/",
            "third=1; Partitioned",
        ] {
            assert!(!jar.set_cookie(&url, field), "{field}");
        }
        assert!(!jar.set_cookie_from_js(&url, "__Http-a=1; Secure; HttpOnly"));
        assert!(jar.set_cookie(&url, "__Http-a=1; Secure; HttpOnly; Max-Age=600"));
        assert!(jar.set_cookie(&url, "__Host-hTtp-b=2; Secure; HttpOnly; Path=/; Max-Age=600"));
        let now = now_secs();
        let json = jar.to_persistent_json(now);
        let restored = CookieJar::from_persistent_json(&json, now);
        assert_eq!(restored.cookie_header(&url), "__Http-a=1; __Host-hTtp-b=2");
        assert_eq!(restored.cookie_header_for_js(&url), "");
        let invalid = json.replace("\"http_only\":true", "\"http_only\":false");
        assert!(CookieJar::from_persistent_json(&invalid, now).is_empty());
    }

    #[test]
    fn document_cookie_uses_wire_octets_for_keys_and_limits() {
        let mut jar = CookieJar::default();
        let url = Url::parse("https://example.test/").unwrap();
        let pair = "茶=café";
        let wire: String = pair.bytes().map(char::from).collect();
        assert!(jar.set_cookie_from_js(&url, pair));
        assert_eq!(jar.cookie_header(&url), wire);
        assert!(jar.set_cookie(&url, "legacy=ÿ"));
        assert_eq!(jar.cookie_header_for_js(&url), "茶=café; legacy=ÿ");
        assert!(jar.set_cookie(&url, &format!("{wire}; HttpOnly")));
        assert!(!jar.set_cookie_from_js(&url, "茶=; Max-Age=0"));
        assert_eq!(jar.cookie_header_for_js(&url), "legacy=ÿ");
        assert!(jar.set_cookie(&url, &wire));
        assert_eq!(jar.cookie_header_for_js(&url), "茶=café; legacy=ÿ");
        let value = "é".repeat((MAX_COOKIE_BYTES - 2) / 2);
        assert!(jar.set_cookie_from_js(&url, &format!("ab={value}")));
        assert!(!jar.set_cookie_from_js(&url, &format!("abc={value}")));
    }

    #[test]
    fn expired_entries_are_purged_before_eviction_and_dirty_the_store() {
        let mut jar = CookieJar::with_limits(CookieLimits { max_per_domain: 2, ..CookieLimits::default() });
        let url = Url::parse("https://example.test/").unwrap();
        assert!(jar.set_cookie_at(&url, "keep=1", 10));
        assert!(jar.set_cookie_at(&url, "old=2; Secure; Max-Age=1", 10));
        let rev = jar.persistent_revision();
        assert!(jar.set_cookie_at(&url, "fresh=3", 11));
        assert_eq!(jar.persistent_revision(), rev + 1);
        assert_eq!(jar.cookie_header_at(&url, 11), "keep=1; fresh=3");
    }

    #[test]
    fn global_eviction_uses_lru_across_sites_on_insert_and_load() {
        let a = Url::parse("https://a.test/").unwrap();
        let b = Url::parse("https://b.test/").unwrap();
        let limits = CookieLimits { max_total: 1, ..CookieLimits::default() };
        let mut jar = CookieJar::default();
        let mut live = CookieJar::with_limits(limits);
        for target in [&mut live, &mut jar] {
            assert!(target.set_cookie_at(&a, "old=1; Secure; Max-Age=60", 10));
            assert!(target.set_cookie_at(&b, "new=1; Max-Age=60", 11));
        }
        let loaded = CookieJar::from_persistent_json_with(&jar.to_persistent_json(12), 12, PublicSuffixList::default(), limits);
        assert_eq!(live.to_persistent_json(12), loaded.to_persistent_json(12));
        assert_eq!(live.cookie_header_at(&b, 12), "new=1");
    }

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
        drop(shared);
        let shared = SharedCookieJar::load_or_create(path);
        let reloaded = &shared;
        let jar = reloaded.lock().unwrap();
        assert_eq!(jar.cookie_header(&child), "");
        assert_eq!(jar.cookie_header(&parent), "private=1");
        assert_eq!(jar.cookie_header(&sibling), "sibling=1");
        drop(jar);
        // Dropping the jar writes what its thread has not.
        shared.lock().unwrap().set_cookie(&parent, "later=1; Max-Age=86400");
        shared.flush_soon();
        shared.lock().unwrap().set_cookie(&parent, "last=1; Max-Age=86400");
        drop(shared);
        let reloaded = SharedCookieJar::load_or_create(dir.join("cookies.json"));
        assert_eq!(reloaded.lock().unwrap().cookie_header(&parent), "private=1; later=1; last=1");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn document_cookies_show_a_change_of_attributes_alone() {
        let mut jar = CookieJar::default();
        let page = Url::parse("https://page.test/a/b").unwrap();
        let mut seen = |field: &str| {
            jar.set_cookie(&page, field);
            jar.document_cookies(&page, &page.origin())
        };
        let first = seen("n=1; Secure");
        assert_eq!((first.len(), first[0].name.as_str(), first[0].expires), (1, "n", None));
        assert_eq!(seen("n=1; Secure"), first, "the same cookie again");
        assert_eq!(seen("gone=1; Max-Age=0"), first, "one that has expired already");
        assert_eq!(seen("hidden=1; HttpOnly"), first);
        assert_ne!(seen("n=1; Secure; SameSite=Strict"), first);
        assert_ne!(seen("n=1; Secure; Max-Age=60"), first);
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
