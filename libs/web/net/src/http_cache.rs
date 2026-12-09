#![forbid(unsafe_code)]

//! The browser's private HTTP cache in memory (RFC 9111). A fresh stored `GET` response is
//! served without a round trip; a stale one goes back to the server with its validators
//! (`If-None-Match`, `If-Modified-Since`) and a `304` refreshes it.
//!
//! Entries are keyed on the URL without fragment, the initiating document's origin, the
//! credentials mode and whether credentials were sent, then selected by the request fields
//! the response names in `Vary` and always by `Authorization`, `Cookie` and `Cookie2`, so a
//! response never crosses a login session. `Vary: *`, `no-store`, partial content and
//! representations over [`MAX_CACHE_ENTRY_BYTES`] are never stored, and stored headers never
//! carry `Set-Cookie` or hop-by-hop fields (RFC 9111 §3.1). Freshness comes only from
//! `max-age` or `Expires` (a strict RFC 9110 HTTP-date): there is no heuristic freshness, so a
//! response without either is always revalidated, and a request's `no-cache` or `max-age=0`
//! (a reload) always goes to the network. `must-revalidate` needs no handling of its own
//! because a stale response is never served.
//!
//! Concurrent fetches share one cache: an answer is stored only when no `clear` or
//! `invalidate` ran since its lookup (the cache's epoch is unchanged), and a `304` refreshes
//! only the entry it revalidated, never one a concurrent fetch put in its place.
//!
//! Costs: a lookup hashes the URL and scans that URL's variants; a hit clones the stored
//! headers under the lock and copies the body outside it. Storing copies the body once
//! (outside the lock); a `304` reuses the stored body. Eviction is least recently used,
//! O(log n) per entry, when the byte or entry budget is exceeded.

use crate::http::{remove, single, values, Headers};
use crate::{CredentialsMode, NetError, Origin, RawHttpResponse, Url};
use makepad_civil_time::{days_in_month, from_ymd, now_secs, year_of, Day, MONTH_ABBR, WEEKDAY_ABBR, WEEKDAY_NAMES};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub const DEFAULT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_CACHE_MAX_ENTRIES: usize = 512;
/// A representation whose stored size would exceed this is never stored.
pub const MAX_CACHE_ENTRY_BYTES: usize = 4 * 1024 * 1024;

/// Counters since the cache was made, and its current size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Fresh stored responses served without a round trip.
    pub hits: u64,
    /// Stored responses reused after the server answered `304 Not Modified`.
    pub revalidations: u64,
    /// Cacheable requests answered by a full response from the network.
    pub misses: u64,
    pub entries: usize,
    /// Body, header and URL bytes of every stored entry.
    pub bytes: usize,
}

/// Which stored responses a request may use.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CacheKey {
    pub url: String,
    /// The initiating document's origin.
    pub origin: Origin,
    pub credentials: CredentialsMode,
    /// Whether this hop carried credentials (cookies).
    pub credentialed: bool,
}

/// A stored response handed out of the cache.
#[derive(Clone)]
pub(crate) struct Stored {
    pub status: u16,
    pub headers: Headers,
    pub body: Arc<[u8]>,
}

impl Stored {
    pub(crate) fn to_response(&self) -> RawHttpResponse {
        RawHttpResponse { status: self.status, headers: self.headers.clone(), body: self.body.to_vec() }
    }
    /// Adds the conditional request fields built from this response's validators.
    pub(crate) fn add_conditionals(&self, request: &mut Headers) {
        if let Ok(Some(tag)) = single(&self.headers, "etag") {
            request.push(("If-None-Match".into(), tag.into()));
        }
        if let Ok(Some(date)) = single(&self.headers, "last-modified") {
            request.push(("If-Modified-Since".into(), date.into()));
        }
    }
}

pub(crate) enum Lookup {
    /// Serve without a round trip; the headers carry the current `Age`.
    Fresh(Stored),
    /// Revalidate with [`Stored::add_conditionals`]; a `304` refreshes entry `id`.
    Stale { id: u64, stored: Stored },
    Miss,
}

pub(crate) struct Entry {
    key: CacheKey,
    /// The request fields this response was selected by: lowercase name and joined value.
    vary: Vec<(String, Option<String>)>,
    stored: Stored,
    response_time: i64,
    /// RFC 9111 §4.2.3 `corrected_initial_age`.
    initial_age: i64,
    /// RFC 9111 §4.2.1 freshness lifetime; 0 when it must be revalidated.
    lifetime: i64,
    validators: bool,
    bytes: usize,
    tick: u64,
}

impl Entry {
    /// The entry to store for `stored`, or `None` when RFC 9111 §3 (or the size cap) forbids
    /// storing it or it could never be reused. `body` runs only for a storable response.
    pub(crate) fn new(
        key: &CacheKey,
        request: &[(String, String)],
        status: u16,
        headers: &Headers,
        body_len: usize,
        body: impl FnOnce() -> Arc<[u8]>,
        request_time: i64,
        response_time: i64,
    ) -> Option<Entry> {
        if status < 200 || matches!(status, 206 | 304) || body_len > MAX_CACHE_ENTRY_BYTES {
            return None;
        }
        let cc = Directives::parse(headers, true);
        let set_cookie = headers.iter().any(|(k, _)| is_set_cookie(k));
        // A response that sets cookies is stored only when Cache-Control opts in.
        if cc.no_store || (set_cookie && !(cc.public || cc.private || cc.max_age.is_some())) {
            return None;
        }
        let mut vary = Vec::new();
        for name in values(headers, "vary").flat_map(|v| v.split(',')).map(|n| n.trim()) {
            if name == "*" {
                return None;
            }
            let name = name.to_ascii_lowercase();
            if !name.is_empty() && !vary.iter().any(|(n, _)| *n == name) {
                let value = field(request, &name);
                vary.push((name, value));
            }
        }
        // Credentials always select: a session's response never answers another session.
        for name in ["authorization", "cookie", "cookie2"] {
            if !vary.iter().any(|(n, _)| n == name) {
                vary.push((name.into(), field(request, name)));
            }
        }
        let date = single(headers, "date").ok().flatten().and_then(parse_http_date);
        let lifetime = if cc.no_cache {
            0
        } else if let Some(max_age) = cc.max_age {
            max_age
        } else {
            match values(headers, "expires").next() {
                Some(expires) => parse_http_date(expires)
                    .map_or(0, |at| at.saturating_sub(date.unwrap_or(response_time)).max(0)),
                None => 0,
            }
        };
        let explicit = cc.max_age.is_some() || cc.public || cc.private || values(headers, "expires").next().is_some();
        let validators = ["etag", "last-modified"].iter().any(|n| single(headers, n).ok().flatten().is_some());
        if (lifetime == 0 && !validators) || (!heuristically_cacheable(status) && !explicit) {
            return None;
        }
        // RFC 9111 §4.2.3; of several `Age` values the largest counts.
        let age_value = values(headers, "age").flat_map(|v| v.split(',')).map(delta_seconds).max().unwrap_or(0);
        let apparent_age = (response_time - date.unwrap_or(response_time)).max(0);
        let corrected_age = age_value.saturating_add((response_time - request_time).max(0));
        let mut stored_headers = headers.clone();
        strip_non_storable_headers(&mut stored_headers);
        let bytes = 128 + key.url.len() + body_len
            + stored_headers.iter().map(|(k, v)| 16 + k.len() + v.len()).sum::<usize>()
            + vary.iter().map(|(n, v)| 32 + n.len() + v.as_ref().map_or(0, String::len)).sum::<usize>();
        if bytes > MAX_CACHE_ENTRY_BYTES {
            return None;
        }
        Some(Entry {
            key: key.clone(),
            vary,
            stored: Stored { status, headers: stored_headers, body: body() },
            response_time,
            initial_age: apparent_age.max(corrected_age),
            lifetime,
            validators,
            bytes,
            tick: 0,
        })
    }

    fn selects(&self, request: &[(String, String)]) -> bool {
        self.vary.iter().all(|(name, value)| field(request, name) == *value)
    }
}

/// RFC 9110 §15.1 heuristically cacheable status codes (206 is never stored: no ranges).
fn heuristically_cacheable(status: u16) -> bool {
    matches!(status, 200 | 203 | 204 | 300 | 301 | 308 | 404 | 405 | 410 | 414 | 501)
}

fn is_set_cookie(name: &str) -> bool {
    name.eq_ignore_ascii_case("set-cookie") || name.eq_ignore_ascii_case("set-cookie2")
}

/// The request's values of `name`, trimmed and joined with ", ".
fn field(request: &[(String, String)], name: &str) -> Option<String> {
    let mut out: Option<String> = None;
    for (_, v) in request.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)) {
        let v = v.trim_matches([' ', '\t']);
        match &mut out {
            Some(joined) => {
                joined.push_str(", ");
                joined.push_str(v);
            }
            None => out = Some(v.into()),
        }
    }
    out
}

/// RFC 9111 §1.2.2 delta-seconds: an invalid value counts as 0 (stale), an overflow as 2^31.
fn delta_seconds(value: &str) -> i64 {
    let value = value.trim().trim_matches('"');
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    value.parse::<i64>().map_or(1 << 31, |n| n.min(1 << 31))
}

/// `s` split on `sep` into exactly `N` parts.
fn split_n<const N: usize>(s: &str, sep: char) -> Option<[&str; N]> {
    s.split(sep).collect::<Vec<_>>().try_into().ok()
}

/// An RFC 9110 §5.6.7 HTTP-date in Unix seconds. Only its three layouts parse, exactly:
/// IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) and the obsolete RFC 850
/// (`Sunday, 06-Nov-94 08:49:37 GMT`) and asctime (`Sun Nov  6 08:49:37 1994`) forms. Anything
/// else, an impossible date or one before 1970 is `None`.
pub(crate) fn parse_http_date(s: &str) -> Option<i64> {
    let digits = |t: &str, n: usize| -> Option<u32> {
        if t.len() == n && t.bytes().all(|b| b.is_ascii_digit()) { t.parse().ok() } else { None }
    };
    let month = |t: &str| MONTH_ABBR.iter().position(|m| *m == t).map(|i| i as u32 + 1);
    let s = s.trim_matches([' ', '\t']);
    let (year, mon, day, time) = match s.split_once(", ") {
        Some((name, rest)) if WEEKDAY_ABBR.contains(&name) => {
            let Some([day, mon, year, time, "GMT"]) = split_n(rest, ' ') else { return None };
            (digits(year, 4)? as i32, month(mon)?, digits(day, 2)?, time)
        }
        Some((name, rest)) if WEEKDAY_NAMES.contains(&name) => {
            let Some([date, time, "GMT"]) = split_n(rest, ' ') else { return None };
            let [day, mon, yy] = split_n(date, '-')?;
            // A two-digit year more than 50 years ahead is the most recent such year past.
            let this_year = year_of(now_secs().div_euclid(86_400) as Day);
            let year = this_year - this_year.rem_euclid(100) + digits(yy, 2)? as i32;
            (if year > this_year + 50 { year - 100 } else { year }, month(mon)?, digits(day, 2)?, time)
        }
        Some(_) => return None,
        None => {
            let (name, rest) = s.split_once(' ')?;
            let (mon, rest) = rest.split_once(' ')?;
            // The day is two digits, or a space and one digit.
            let (day, rest) = match rest.strip_prefix(' ') {
                Some(rest) => (digits(rest.get(..1)?, 1)?, rest.get(1..)?),
                None => (digits(rest.get(..2)?, 2)?, rest.get(2..)?),
            };
            let Some(["", time, year]) = split_n(rest, ' ').filter(|_| WEEKDAY_ABBR.contains(&name)) else { return None };
            (digits(year, 4)? as i32, month(mon)?, day, time)
        }
    };
    let [h, m, sec] = split_n(time, ':')?;
    let (h, m, sec) = (digits(h, 2)?, digits(m, 2)?, digits(sec, 2)?);
    let valid = year >= 1970 && (1..=days_in_month(year, mon)).contains(&day) && h < 24 && m < 60 && sec <= 60;
    valid.then(|| from_ymd(year, mon, day) as i64 * 86_400 + i64::from(h * 3600 + m * 60 + sec))
}

#[derive(Default)]
struct Directives {
    no_store: bool,
    no_cache: bool,
    max_age: Option<i64>,
    public: bool,
    private: bool,
}

impl Directives {
    /// `Cache-Control` of a response or (`response == false`) a request.
    fn parse(headers: &[(String, String)], response: bool) -> Self {
        let mut d = Directives::default();
        let fields = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("cache-control"));
        for (_, field) in fields {
            for item in split_list(field) {
                let (name, arg) = match item.split_once('=') {
                    Some((name, arg)) => (name.trim(), Some(arg.trim().trim_matches('"'))),
                    None => (item.trim(), None),
                };
                let is = |n: &str| name.eq_ignore_ascii_case(n);
                if is("no-store") {
                    d.no_store = true;
                } else if is("no-cache") {
                    // A response's `no-cache="Set-Cookie"` only withholds fields that are never
                    // stored anyway; a request's `no-cache` always asks for the network.
                    d.no_cache |= !response || arg.is_none_or(|a| !a.split(',').all(|f| is_set_cookie(f.trim())));
                } else if is("max-age") {
                    d.max_age = d.max_age.or(Some(arg.map_or(0, delta_seconds)));
                } else if is("public") {
                    d.public = true;
                } else if is("private") {
                    d.private = true;
                }
            }
        }
        // `Pragma: no-cache` counts on a response (as in Chromium) and on a request without
        // `Cache-Control`.
        if response || !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) {
            d.no_cache |= pragma_no_cache(headers);
        }
        d
    }
}

fn pragma_no_cache(headers: &[(String, String)]) -> bool {
    headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("pragma"))
        .any(|(_, v)| v.split(',').any(|d| d.trim().eq_ignore_ascii_case("no-cache")))
}

/// Splits a list field on commas outside quoted strings.
fn split_list(field: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    field.split(move |c| {
        match (escaped, c) {
            (true, _) => escaped = false,
            (false, '\\') if quoted => escaped = true,
            (false, '"') => quoted = !quoted,
            _ => {}
        }
        c == ',' && !quoted
    }).map(str::trim).filter(|s| !s.is_empty())
}

/// May a request with these fields use or fill the cache? `no-store`, ranges and
/// author-supplied conditionals bypass it (WHATWG Fetch "HTTP-network-or-cache fetch").
pub(crate) fn request_cacheable(headers: &Headers) -> bool {
    !Directives::parse(headers, false).no_store
        && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("range")
            || k.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("if-")))
}

/// Fields never stored or replayed: cookies being set and the hop-by-hop fields of
/// RFC 9111 §3.1 (with `Proxy-Connection`).
const NOT_STORED: [&str; 11] = [
    "set-cookie", "set-cookie2", "connection", "keep-alive", "proxy-connection", "proxy-authenticate",
    "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade",
];

/// Removes the fields a cache never stores: [`NOT_STORED`] and every field `Connection` names.
fn strip_non_storable_headers(headers: &mut Headers) {
    let named: Vec<String> = values(headers, "connection").flat_map(|v| v.split(','))
        .map(|n| n.trim().to_ascii_lowercase()).filter(|n| !n.is_empty()).collect();
    // The transport framed the body: a Content-Length beside Transfer-Encoding does not describe it.
    if values(headers, "transfer-encoding").next().is_some() {
        remove(headers, "content-length");
    }
    let listed = |k: &str| NOT_STORED.iter().any(|n| k.eq_ignore_ascii_case(n)) || named.iter().any(|n| k.eq_ignore_ascii_case(n));
    headers.retain(|(k, _)| !listed(k));
}

/// Representation metadata a `304` never replaces (RFC 9111 §3.2; Chromium's list).
const NOT_UPDATED_BY_304: [&str; 4] = ["content-length", "content-encoding", "content-range", "content-type"];

/// The stored response updated with the header fields of a `304 Not Modified`, or an error
/// when the `304` names other validators (RFC 9111 §4.3.4).
pub(crate) fn merge_304(saved: &Stored, update: RawHttpResponse) -> Result<RawHttpResponse, NetError> {
    let mut fields = update.headers;
    strip_non_storable_headers(&mut fields);
    fields.retain(|(k, _)| !NOT_UPDATED_BY_304.iter().any(|n| k.eq_ignore_ascii_case(n)));
    let mismatch = || Err(NetError::InvalidHttp("304 validator mismatch"));
    let old_tag = single(&saved.headers, "etag").ok().flatten();
    if let (Some(old), Some(tag)) = (old_tag, single(&fields, "etag")?) {
        if old.trim_start_matches("W/") != tag.trim_start_matches("W/") {
            return mismatch();
        }
    }
    if old_tag.is_none() {
        if let Some(modified) = single(&fields, "last-modified")? {
            if Some(modified) != single(&saved.headers, "last-modified").ok().flatten() {
                return mismatch();
            }
        }
    }
    // A 304 cannot vouch for a strong ETag the stored response did not have.
    if old_tag.is_none_or(|tag| tag.starts_with("W/")) {
        remove(&mut fields, "etag");
    }
    let mut res = saved.to_response();
    // The stored Date and Age describe the old exchange; without the 304's own the refreshed
    // entry is dated at receipt (RFC 9110 §6.6.1).
    for name in ["date", "age"].into_iter().chain(fields.iter().map(|(k, _)| k.as_str())) {
        remove(&mut res.headers, name);
    }
    res.headers.extend(fields);
    Ok(res)
}

/// RFC 9111 §4.4: the URLs a non-error response to an unsafe method invalidates: the target
/// and its same-origin `Location` and `Content-Location`.
pub(crate) fn invalidated_by(url: &Url, headers: &Headers) -> Vec<String> {
    let mut urls = vec![url.without_fragment()];
    for name in ["location", "content-location"] {
        if let Some(other) = values(headers, name).next().and_then(|v| Url::parse_with_base(v, url).ok()) {
            if other.origin().same_origin(&url.origin()) {
                urls.push(other.without_fragment());
            }
        }
    }
    urls
}

pub struct HttpCache {
    max_bytes: usize,
    max_entries: usize,
    entries: HashMap<u64, Entry>,
    by_url: HashMap<String, Vec<u64>>,
    /// Use tick to entry id, oldest first.
    lru: BTreeMap<u64, u64>,
    next_id: u64,
    tick: u64,
    bytes: usize,
    /// Bumped by [`Self::clear`] and [`Self::invalidate`]: an answer looked up in an earlier
    /// epoch may predate them and is not stored.
    epoch: u64,
    stats: CacheStats,
}

impl Default for HttpCache {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES)
    }
}

impl HttpCache {
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes, max_entries, entries: HashMap::new(), by_url: HashMap::new(), lru: BTreeMap::new(),
            next_id: 0, tick: 0, bytes: 0, epoch: 0, stats: CacheStats::default(),
        }
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats { entries: self.entries.len(), bytes: self.bytes, ..self.stats }
    }

    /// Drops every stored response; the counters stay.
    pub fn clear(&mut self) {
        self.epoch += 1;
        self.entries.clear();
        self.by_url.clear();
        self.lru.clear();
        self.bytes = 0;
    }

    /// The stored response `request` may use at `now` (Unix seconds), and the epoch to pass
    /// to [`Self::record`] with the network's answer.
    pub(crate) fn lookup(&mut self, key: &CacheKey, request: &Headers, now: i64) -> (Lookup, u64) {
        let epoch = self.epoch;
        let Some(ids) = self.by_url.get(&key.url) else { return (Lookup::Miss, epoch) };
        let best = ids.iter()
            .filter_map(|id| self.entries.get(id).map(|e| (*id, e)))
            .filter(|(_, e)| e.key == *key && e.selects(request))
            .max_by_key(|(_, e)| e.response_time)
            .map(|(id, _)| id);
        let Some(id) = best else { return (Lookup::Miss, epoch) };
        let cc = Directives::parse(request, false);
        let e = &self.entries[&id];
        let age = e.initial_age.saturating_add((now - e.response_time).max(0));
        // A reload's `max-age=0` always revalidates, `immutable` responses included.
        let fresh = age < e.lifetime && !cc.no_cache && cc.max_age.is_none_or(|max| max > 0 && age < max);
        if !fresh && !e.validators {
            self.remove(id);
            return (Lookup::Miss, epoch);
        }
        let mut stored = e.stored.clone();
        self.touch(id);
        if !fresh {
            return (Lookup::Stale { id, stored }, epoch);
        }
        // RFC 9111 §4: a response served from the cache carries its current age.
        remove(&mut stored.headers, "age");
        if age > 0 { stored.headers.push(("Age".into(), age.to_string())) }
        self.stats.hits += 1;
        (Lookup::Fresh(stored), epoch)
    }

    /// Records a network answer to a cacheable request looked up in `epoch`: replaces the
    /// variants `request` selects with `entry` (none when it may not be stored). A `304` for
    /// entry `revalidated` changes nothing once that entry is gone (evicted, invalidated or
    /// replaced by a concurrent fetch), and nothing is stored after a `clear` or `invalidate`
    /// since the lookup; dropping the old variants is always safe.
    pub(crate) fn record(&mut self, key: &CacheKey, request: &[(String, String)], entry: Option<Entry>,
                         revalidated: Option<u64>, epoch: u64) {
        if revalidated.is_some() { self.stats.revalidations += 1 } else { self.stats.misses += 1 }
        if revalidated.is_some_and(|id| !self.entries.contains_key(&id)) {
            return;
        }
        let mut replaced: Vec<u64> = revalidated.into_iter().collect();
        if let Some(ids) = self.by_url.get(&key.url) {
            replaced.extend(ids.iter().copied()
                .filter(|id| self.entries.get(id).is_some_and(|e| e.key == *key && e.selects(request))));
        }
        for id in replaced {
            self.remove(id);
        }
        if let Some(entry) = entry.filter(|_| self.epoch == epoch) {
            self.insert(entry);
        }
    }

    /// Drops entry `id`, as when a `304` could not refresh it.
    pub(crate) fn evict(&mut self, id: u64) {
        self.remove(id);
    }

    /// Drops every stored response for these URLs, whoever stored them.
    pub(crate) fn invalidate(&mut self, urls: &[String]) {
        self.epoch += 1;
        for url in urls {
            for id in self.by_url.get(url).cloned().unwrap_or_default() {
                self.remove(id);
            }
        }
    }

    fn insert(&mut self, mut entry: Entry) {
        if entry.bytes > self.max_bytes || self.max_entries == 0 {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.tick += 1;
        entry.tick = self.tick;
        self.lru.insert(entry.tick, id);
        self.by_url.entry(entry.key.url.clone()).or_default().push(id);
        self.bytes += entry.bytes;
        self.entries.insert(id, entry);
        while self.bytes > self.max_bytes || self.entries.len() > self.max_entries {
            let Some((_, oldest)) = self.lru.pop_first() else { break };
            self.remove(oldest);
        }
    }

    fn touch(&mut self, id: u64) {
        if let Some(entry) = self.entries.get_mut(&id) {
            self.lru.remove(&entry.tick);
            self.tick += 1;
            entry.tick = self.tick;
            self.lru.insert(entry.tick, id);
        }
    }

    fn remove(&mut self, id: u64) {
        let Some(entry) = self.entries.remove(&id) else { return };
        self.lru.remove(&entry.tick);
        self.bytes -= entry.bytes;
        if let Some(ids) = self.by_url.get_mut(&entry.key.url) {
            ids.retain(|other| *other != id);
            if ids.is_empty() {
                self.by_url.remove(&entry.key.url);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use makepad_civil_time::to_ymd;

    fn response(status: u16, fields: &[(&str, &str)], body: &[u8]) -> RawHttpResponse {
        let mut res = RawHttpResponse::new(status, body);
        res.headers = fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        res
    }

    fn http_date(secs: i64) -> String {
        let (y, m, d) = to_ymd(secs.div_euclid(86_400) as makepad_civil_time::Day);
        let t = secs.rem_euclid(86_400);
        format!("Mon, {d:02} {} {y} {:02}:{:02}:{:02} GMT", MONTH_ABBR[m as usize - 1], t / 3600, t / 60 % 60, t % 60)
    }

    fn sent(client: &FetchClient<MockTransport>) -> usize {
        client.transport.requests().len()
    }

    fn with_header(url: &Url, name: &str, value: &str) -> FetchRequest {
        let mut req = FetchRequest::get(url.clone());
        req.headers.push((name.into(), value.into()));
        req
    }

    fn key(path: &str) -> CacheKey {
        let url = Url::parse(&format!("https://lru.test/{path}")).unwrap();
        CacheKey { url: url.without_fragment(), origin: url.origin(), credentials: CredentialsMode::Include, credentialed: true }
    }

    fn entry(key: &CacheKey, fields: &[(&str, &str)], size: usize, at: i64) -> Option<Entry> {
        let headers = response(200, fields, b"").headers;
        Entry::new(key, &[], 200, &headers, size, || Arc::from(vec![0u8; size]), at, at)
    }

    #[test]
    fn http_cache_serves_fresh_max_age_without_network_round_trip() {
        let base = "https://cache.test";
        let [app, aged, expires, expired, immutable] =
            ["app.js", "aged.js", "expires.js", "expired.js", "immutable.css"].map(|p| Url::parse(&format!("{base}/{p}")).unwrap());
        let mut client = FetchClient::new(MockTransport::default());
        let now = now_secs();
        let routes = [
            (&app, vec![("Cache-Control", "public, max-age=3600".to_string()), ("Content-Type", "text/javascript".into())]),
            (&aged, vec![("Cache-Control", "max-age=60".into()), ("Age", "120".into())]),
            (&expires, vec![("Date", http_date(now)), ("Expires", http_date(now + 3600))]),
            (&expired, vec![("Date", http_date(now)), ("Expires", "0".into())]),
            (&immutable, vec![("Cache-Control", "max-age=3600, immutable".into())]),
        ];
        for (url, fields) in routes {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            client.transport.insert("GET", url, response(200, &fields, b"body"));
        }
        let first = client.fetch(FetchRequest::get(app.clone())).unwrap();
        let second = client.fetch(FetchRequest::get(app.clone())).unwrap();
        assert_eq!(sent(&client), 1, "max-age: a fresh hit makes no round trip");
        assert_eq!((second.status, &second.body, second.content_type()), (200, &first.body, Some("text/javascript")));
        let stats = client.cache_stats();
        assert_eq!((stats.hits, stats.misses, stats.entries), (1, 1, 1), "stats after one miss and one hit");
        assert!(stats.bytes >= 4, "stats count stored bytes");
        client.fetch(with_header(&app, "Cache-Control", "no-cache")).unwrap();
        client.fetch(with_header(&app, "Pragma", "no-cache")).unwrap();
        client.fetch(with_header(&app, "Cache-Control", "max-age=0")).unwrap();
        assert_eq!(sent(&client), 4, "request no-cache, Pragma and max-age=0 go to the network");
        client.fetch(FetchRequest::get(app.clone())).unwrap();
        assert_eq!(sent(&client), 4, "the refetched response is fresh again");

        for _ in 0..2 { client.fetch(FetchRequest::get(aged.clone())).unwrap(); }
        assert_eq!(sent(&client), 6, "Age beyond max-age is stale");
        for _ in 0..2 { client.fetch(FetchRequest::get(expires.clone())).unwrap(); }
        assert_eq!(sent(&client), 7, "Expires an hour after Date is fresh");
        for _ in 0..2 { client.fetch(FetchRequest::get(expired.clone())).unwrap(); }
        assert_eq!(sent(&client), 9, "an invalid Expires is already stale");
        for _ in 0..2 { client.fetch(FetchRequest::get(immutable.clone())).unwrap(); }
        assert_eq!(sent(&client), 10, "immutable is fresh on a normal request");
        client.fetch(with_header(&immutable, "Cache-Control", "max-age=0")).unwrap();
        assert_eq!(sent(&client), 11, "a reload's max-age=0 goes to the network, immutable or not");
        client.fetch(with_header(&immutable, "Cache-Control", "no-cache=\"Set-Cookie\"")).unwrap();
        assert_eq!(sent(&client), 12, "any request no-cache goes to the network");

        let mut mock = MockTransport::default();
        mock.insert("GET", &app, response(200, &[("Cache-Control", "max-age=3600")], b"shared"));
        let shared = SharedFetchClient::new(mock, NetLimits::default());
        let meta = || FetchMetadata::default_for(&FetchRequest::get(app.clone()));
        let miss = shared.fetch_with_meta_detailed(FetchRequest::get(app.clone()), meta()).unwrap();
        let hit = shared.fetch_with_meta_detailed(FetchRequest::get(app.clone()), meta()).unwrap();
        assert_eq!(shared.transport.requests().len(), 1, "shared client: no round trip");
        assert_ne!(miss.timing.protocol, HttpProtocol::Local);
        assert_eq!((hit.timing.protocol, hit.timing.transfer_bytes), (HttpProtocol::Local, 0), "a hit is a local hop");
        assert_eq!(hit.response.body, b"shared");
        assert_eq!(shared.cache_stats().hits, 1);
    }

    #[test]
    fn http_cache_revalidates_stale_etag_and_last_modified_with_304() {
        let logo = Url::parse("https://cache.test/logo.png").unwrap();
        let dated = Url::parse("https://cache.test/dated.css").unwrap();
        let modified = "Wed, 21 Oct 2015 07:28:00 GMT";
        let mut client = FetchClient::new(MockTransport::default());
        client.transport.insert("GET", &logo, response(200, &[
            ("ETag", "\"v1\""), ("Last-Modified", modified), ("Cache-Control", "no-cache"),
            ("Content-Type", "image/png"), ("Content-Length", "3"),
        ], b"png"));
        client.fetch(FetchRequest::get(logo.clone())).unwrap();
        // A sloppy 304 with representation metadata of its own: only cache metadata may update.
        client.transport.insert("GET", &logo, response(304, &[
            ("ETag", "\"v1\""), ("Cache-Control", "max-age=600"), ("Content-Length", "0"),
            ("Content-Type", "text/html"), ("X-Refreshed", "yes"),
        ], b""));
        let res = client.fetch(FetchRequest::get(logo.clone())).unwrap();
        let conditional = client.transport.requests().pop().unwrap().headers;
        assert_eq!(values(&conditional, "if-none-match").next(), Some("\"v1\""), "ETag becomes If-None-Match");
        assert_eq!(values(&conditional, "if-modified-since").next(), Some(modified), "Last-Modified becomes If-Modified-Since");
        assert_eq!((res.status, res.body.as_slice()), (200, b"png".as_slice()), "the stored body survives the 304");
        assert_eq!((res.content_type(), res.header("x-refreshed")), (Some("image/png"), Some("yes")), "304 merge");
        assert_eq!(res.header("cache-control"), Some("max-age=600"));
        client.fetch(FetchRequest::get(logo.clone())).unwrap();
        assert_eq!(sent(&client), 2, "the 304's max-age makes the entry fresh");
        let stats = client.cache_stats();
        assert_eq!((stats.misses, stats.revalidations, stats.hits), (1, 1, 1));

        client.transport.insert("GET", &dated, response(200, &[("Last-Modified", modified), ("Cache-Control", "max-age=0")], b"css"));
        client.fetch(FetchRequest::get(dated.clone())).unwrap();
        client.transport.insert("GET", &dated, response(304, &[], b""));
        let res = client.fetch(FetchRequest::get(dated)).unwrap();
        let conditional = client.transport.requests().pop().unwrap().headers;
        assert_eq!(values(&conditional, "if-modified-since").next(), Some(modified));
        assert_eq!(values(&conditional, "if-none-match").next(), None, "no ETag, no If-None-Match");
        assert_eq!(res.body, b"css");

        // Freshness runs out with the clock: Date 20 s before receipt uses up the apparent age.
        let mut cache = HttpCache::default();
        let k = key("clock.js");
        let date = http_date(980);
        let fields = [("Cache-Control", "max-age=30"), ("ETag", "\"c\""), ("Date", date.as_str())];
        cache.record(&k, &[], entry(&k, &fields, 8, 1000), None, 0);
        assert!(matches!(cache.lookup(&k, &vec![], 1005).0, Lookup::Fresh(_)), "age 25 < 30");
        assert!(matches!(cache.lookup(&k, &vec![], 1010).0, Lookup::Stale { .. }), "age 30 is stale, kept for its ETag");
    }

    #[test]
    fn http_cache_respects_no_store_no_cache_vary_origin_and_strips_set_cookie() {
        let url = |p: &str| Url::parse(&format!("https://cache.test/{p}")).unwrap();
        let [stored, vary, star, auth, cookie, opt_in] = ["no-store", "vary", "star", "auth", "cookie", "opt-in"].map(url);
        let other = Url::parse("https://other.test/").unwrap().origin();
        let mut client = FetchClient::new(MockTransport::default());
        let tag = ("ETag", "\"t\"");
        client.transport.insert("GET", &stored, response(200, &[("Cache-Control", "no-store, max-age=600"), tag], b"x"));
        for _ in 0..2 { client.fetch(FetchRequest::get(stored.clone())).unwrap(); }
        assert_eq!(sent(&client), 2, "no-store is never reused");
        assert_eq!(values(&client.transport.requests()[1].headers, "if-none-match").next(), None, "nor revalidated");

        client.transport.insert("GET", &vary, response(200, &[("Cache-Control", "max-age=600"), ("Vary", "Accept-Language")], b"x"));
        for lang in ["nl", "fr", "nl", "fr"] {
            client.fetch(with_header(&vary, "Accept-Language", lang)).unwrap();
        }
        assert_eq!(sent(&client), 4, "each Vary value keeps its own variant");
        client.transport.insert("GET", &star, response(200, &[("Cache-Control", "max-age=600"), ("Vary", "*"), tag], b"x"));
        for _ in 0..2 { client.fetch(FetchRequest::get(star.clone())).unwrap(); }
        assert_eq!(sent(&client), 6, "Vary: * is never reused");
        client.transport.insert("GET", &auth, response(200, &[("Cache-Control", "max-age=600")], b"x"));
        for token in ["Bearer a", "Bearer b", "Bearer a"] {
            client.fetch(with_header(&auth, "Authorization", token)).unwrap();
        }
        assert_eq!(sent(&client), 8, "Authorization always selects the variant");

        client.transport.insert("GET", &vary, response(200, &[("Cache-Control", "max-age=600")], b"x"));
        client.fetch(FetchRequest::no_cors(vary.clone(), vary.origin())).unwrap();
        client.fetch(FetchRequest::no_cors(vary.clone(), other.clone())).unwrap();
        let mut omit = FetchRequest::no_cors(vary.clone(), vary.origin());
        omit.credentials = CredentialsMode::Omit;
        client.fetch(omit).unwrap();
        assert_eq!(sent(&client), 11, "origin and credentials mode isolate entries");
        client.fetch(FetchRequest::no_cors(vary.clone(), vary.origin())).unwrap();
        client.fetch(FetchRequest::no_cors(vary.clone(), other)).unwrap();
        assert_eq!(sent(&client), 11, "each origin hits its own entry");
        client.fetch(with_header(&vary, "Cache-Control", "no-store")).unwrap();
        assert_eq!(sent(&client), 12, "request no-store bypasses the cache");
        let nav = || FetchRequest::get(vary.clone());
        client.fetch(nav()).unwrap();
        client.fetch(nav()).unwrap();
        assert_eq!(sent(&client), 13);
        client.transport.insert("POST", &vary, response(200, &[], b""));
        let mut post = nav();
        post.method = "POST".into();
        post.body = b"x".to_vec();
        client.fetch(post).unwrap();
        client.fetch(nav()).unwrap();
        assert_eq!(sent(&client), 15, "a POST invalidates the stored GET");

        client.transport.insert("GET", &cookie, response(200, &[("Cache-Control", "private, max-age=600"), ("Set-Cookie", "sid=1; Secure")], b"x"));
        client.fetch(FetchRequest::get(cookie.clone())).unwrap();
        assert_eq!(client.cookies.len(), 1);
        client.cookies = CookieJar::default();
        client.fetch(FetchRequest::get(cookie.clone())).unwrap();
        assert_eq!(sent(&client), 16, "Cache-Control lets a Set-Cookie response be stored");
        assert_eq!(client.cookies.len(), 0, "a cached replay never sets cookies");
        let k = key("cookie");
        let kept = entry(&k, &[("Cache-Control", "max-age=60"), ("Set-Cookie", "a=1"), ("set-cookie2", "b=2")], 1, 0).unwrap();
        assert!(!kept.stored.headers.iter().any(|(k, _)| is_set_cookie(k)), "stored headers drop Set-Cookie");

        let later = http_date(now_secs() + 3600);
        client.transport.insert("GET", &opt_in, response(200, &[("Set-Cookie", "sid=2; Secure"), tag, ("Expires", &later)], b"x"));
        client.fetch(FetchRequest::get(opt_in.clone())).unwrap();
        client.cookies = CookieJar::default();
        client.fetch(FetchRequest::get(opt_in.clone())).unwrap();
        assert_eq!(sent(&client), 18, "Set-Cookie without a Cache-Control opt-in is not stored");
        assert_eq!(values(&client.transport.requests()[17].headers, "if-none-match").next(), None);
    }

    #[test]
    fn http_cache_evicts_lru_when_exceeding_byte_budget() {
        let fresh = [("Cache-Control", "max-age=600")];
        let one = entry(&key("a"), &fresh, 1000, 0).unwrap().bytes;
        let mut cache = HttpCache::new(one * 5 / 2, DEFAULT_CACHE_MAX_ENTRIES);
        let [a, b, c] = ["a", "b", "c"].map(key);
        for k in [&a, &b] {
            cache.record(k, &[], entry(k, &fresh, 1000, 0), None, 0);
        }
        assert_eq!((cache.stats().entries, cache.stats().bytes), (2, 2 * one));
        assert!(matches!(cache.lookup(&a, &vec![], 1).0, Lookup::Fresh(_)), "using a makes b the oldest");
        cache.record(&c, &[], entry(&c, &fresh, 1000, 0), None, 0);
        assert!(matches!(cache.lookup(&b, &vec![], 1).0, Lookup::Miss), "b was least recently used");
        assert!(matches!(cache.lookup(&a, &vec![], 1).0, Lookup::Fresh(_)));
        assert!(matches!(cache.lookup(&c, &vec![], 1).0, Lookup::Fresh(_)));
        let stats = cache.stats();
        assert_eq!((stats.entries, stats.bytes), (2, 2 * one), "bytes stay within the budget");

        let big = entry(&key("big"), &fresh, one * 3, 0);
        cache.record(&key("big"), &[], big, None, 0);
        assert_eq!(cache.stats().entries, 2, "an entry over the whole budget is dropped, nothing evicted");
        assert!(entry(&key("huge"), &fresh, MAX_CACHE_ENTRY_BYTES + 1, 0).is_none(), "4 MiB entry cap");

        let mut capped = HttpCache::new(DEFAULT_CACHE_MAX_BYTES, 2);
        for k in [&a, &b, &c] {
            capped.record(k, &[], entry(k, &fresh, 10, 0), None, 0);
        }
        assert!(matches!(capped.lookup(&a, &vec![], 1).0, Lookup::Miss), "the entry budget evicts the oldest");
        assert_eq!(capped.stats().entries, 2);
        capped.clear();
        assert_eq!((capped.stats().entries, capped.stats().bytes), (0, 0));
    }

    #[test]
    fn http_cache_security_and_concurrency_invariants() {
        let url = |p: &str| Url::parse(&format!("https://cache.test/{p}")).unwrap();
        let [page, dated, hop, api, race] = ["page", "dated.png", "hop.js", "api.json", "race.js"].map(url);
        let mut client = FetchClient::new(MockTransport::default());
        // A private response without `Vary: Cookie` stays with its cookie session.
        client.transport.insert("GET", &page, response(200, &[("Cache-Control", "private, max-age=600")], b"me"));
        for sid in ["sid=a", "sid=b", "sid=a", "sid=b"] {
            assert!(client.cookies.set_from_response(&page, sid, true));
            client.fetch(FetchRequest::get(page.clone())).unwrap();
        }
        assert_eq!(sent(&client), 2, "each cookie session gets its own entry and reuses it");
        client.cookies = CookieJar::default();
        client.fetch(FetchRequest::get(page.clone())).unwrap();
        assert_eq!(sent(&client), 3, "a logged-out request never sees a session's response");

        // A 304 without Date or Age dates the refreshed entry at receipt, not at the old 200.
        let (old, tag) = (http_date(now_secs() - 1000), ("ETag", "\"d\""));
        let aged = [("Cache-Control", "max-age=600"), ("Date", old.as_str()), ("Age", "50"), tag];
        client.transport.insert("GET", &dated, response(200, &aged, b"png"));
        client.fetch(FetchRequest::get(dated.clone())).unwrap();
        client.transport.insert("GET", &dated, response(304, &[("Cache-Control", "max-age=600"), tag], b""));
        client.fetch(FetchRequest::get(dated.clone())).unwrap();
        let replay = client.fetch(FetchRequest::get(dated.clone())).unwrap();
        assert_eq!(sent(&client), 5, "the 304's max-age makes the entry fresh");
        assert_eq!(replay.header("date"), None, "the old Date is not inherited");
        assert!(replay.header("age").map_or(0, |a| a.parse::<i64>().unwrap()) < 50, "nor the old Age");

        // Hop-by-hop fields, and the fields Connection names, are never stored or replayed.
        let hops = [("Cache-Control", "max-age=600"), ("Connection", "X-Hop, close"), ("X-Hop", "1"),
            ("Keep-Alive", "timeout=5"), ("Proxy-Authenticate", "Basic"), ("X-Kept", "1")];
        client.transport.insert("GET", &hop, response(200, &hops, b"js"));
        client.fetch(FetchRequest::get(hop.clone())).unwrap();
        let replay = client.fetch(FetchRequest::get(hop.clone())).unwrap();
        assert_eq!((sent(&client), replay.header("x-kept")), (6, Some("1")), "a fresh hit keeps end-to-end fields");
        for name in ["connection", "x-hop", "keep-alive", "proxy-authenticate"] {
            assert_eq!(replay.header(name), None, "{name} is not replayed");
        }
        let stored = |fields: &[(&str, &str)]| Stored { status: 200, headers: response(200, fields, b"").headers, body: Arc::from(&b"x"[..]) };
        let update = [("ETag", "\"w\""), ("Connection", "X-New"), ("X-New", "1"), ("Upgrade", "h2c"), ("X-Fresh", "1")];
        let merged = merge_304(&stored(&[("ETag", "W/\"w\"")]), response(304, &update, b"")).unwrap();
        assert_eq!(values(&merged.headers, "etag").collect::<Vec<_>>(), ["W/\"w\""], "a 304 never makes a weak ETag strong");
        let has = ["connection", "x-new", "upgrade", "x-fresh"].map(|n| values(&merged.headers, n).next().is_some());
        assert_eq!(has, [false, false, false, true], "a 304's hop-by-hop fields are not merged");
        let modified = stored(&[("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT")]);
        let other = response(304, &[("Last-Modified", "Thu, 22 Oct 2015 07:28:00 GMT")], b"");
        assert!(merge_304(&modified, other).is_err(), "a 304 with another Last-Modified does not match");
        let merged = merge_304(&modified, response(304, &[("ETag", "\"new\"")], b"")).unwrap();
        assert_eq!(values(&merged.headers, "etag").next(), None, "an unverified strong ETag from a 304 is not adopted");

        // A no-store 304 that fails CORS still evicts what it revalidated; a CORS-rejected 200
        // is never stored.
        let cors = || FetchRequest::cors(api.clone(), Url::parse("https://app.test/").unwrap().origin());
        let shared = ("Access-Control-Allow-Origin", "*");
        client.transport.insert("GET", &api, response(200, &[("Cache-Control", "no-cache"), ("ETag", "\"c\""), shared], b"{}"));
        client.fetch(cors()).unwrap();
        let elsewhere = ("Access-Control-Allow-Origin", "https://elsewhere.test");
        client.transport.insert("GET", &api, response(304, &[("Cache-Control", "no-store"), elsewhere], b""));
        assert!(matches!(client.fetch(cors()), Err(NetError::Cors)));
        client.transport.insert("GET", &api, response(200, &[("Cache-Control", "max-age=600")], b"{}"));
        for _ in 0..2 { assert!(matches!(client.fetch(cors()), Err(NetError::Cors))); }
        let requests = client.transport.requests();
        assert_eq!(requests.len(), 10, "a CORS-rejected 200 is never stored");
        assert_eq!(values(&requests[7].headers, "if-none-match").next(), Some("\"c\""), "the 304 revalidated");
        assert_eq!(values(&requests[8].headers, "if-none-match").next(), None, "and evicted its predecessor");

        // HTTP-date: exactly the three RFC 9110 layouts; a malformed Expires is stale.
        let nov6 = 784_111_777;
        for (text, want) in [
            ("Sun, 06 Nov 1994 08:49:37 GMT", Some(nov6)), ("Sunday, 06-Nov-94 08:49:37 GMT", Some(nov6)),
            ("Sun Nov  6 08:49:37 1994", Some(nov6)), ("Wed Nov 16 08:49:37 1994", Some(nov6 + 10 * 86_400)),
            ("2099 garbage", None), ("Sun, 6 Nov 1994 08:49:37 GMT", None), ("Sun, 06 Nov 1994 08:49:37 GMT x", None),
            ("Sun, 31 Feb 1994 08:49:37 GMT", None), ("Sun, 06 Nov 1969 08:49:37 GMT", None),
            ("Sun, 06 Nov 1994 24:00:00 GMT", None), ("06 Nov 1994 08:49:37 GMT", None), ("0", None),
        ] {
            assert_eq!(parse_http_date(text), want, "{text}");
        }
        let mut cache = HttpCache::default();
        let k = key("expires.js");
        cache.record(&k, &[], entry(&k, &[("Expires", "2099 garbage"), ("ETag", "\"e\"")], 1, 0), None, 0);
        assert!(matches!(cache.lookup(&k, &vec![], 0).0, Lookup::Stale { .. }), "a malformed Expires is stale");
        // The largest Age counts, and a fresh replay reports its current age.
        let k = key("aged.js");
        cache.record(&k, &[], entry(&k, &[("Cache-Control", "max-age=600"), ("Age", "120, 60"), ("Age", "30")], 1, 1000), None, 0);
        let (Lookup::Fresh(hit), _) = cache.lookup(&k, &vec![], 1010) else { panic!("aged.js is fresh") };
        assert_eq!(values(&hit.headers, "age").collect::<Vec<_>>(), ["130"], "Age: 120 + 10 s stored");

        // Concurrency: an answer looked up before clear() or invalidate() is not stored, and a
        // late 304 leaves the entry a concurrent fetch stored in its place.
        let mut cache = HttpCache::default();
        let k = key("race.js");
        let (fresh, tagged) = ([("Cache-Control", "max-age=600")], [("Cache-Control", "no-cache"), ("ETag", "\"r\"")]);
        let (_, epoch) = cache.lookup(&k, &vec![], 0);
        cache.clear();
        cache.record(&k, &[], entry(&k, &fresh, 1, 0), None, epoch);
        let (_, epoch) = cache.lookup(&k, &vec![], 0);
        cache.invalidate(&["https://lru.test/other".into()]);
        cache.record(&k, &[], entry(&k, &fresh, 1, 0), None, epoch);
        assert_eq!(cache.stats().entries, 0, "clear() and invalidate() during the request win");
        let (_, epoch) = cache.lookup(&k, &vec![], 0);
        cache.record(&k, &[], entry(&k, &tagged, 1, 0), None, epoch);
        let (Lookup::Stale { id, .. }, epoch) = cache.lookup(&k, &vec![], 0) else { panic!("race.js is stale") };
        cache.record(&k, &[], entry(&k, &fresh, 2, 0), None, epoch);
        cache.record(&k, &[], entry(&k, &tagged, 1, 0), Some(id), epoch);
        assert!(matches!(cache.lookup(&k, &vec![], 0).0, Lookup::Fresh(s) if s.body.len() == 2), "the concurrent 200 stays");

        /// Clears its client's cache while each request is on the wire.
        struct ClearMidFlight(MockTransport, std::sync::OnceLock<std::sync::Weak<SharedFetchClient<ClearMidFlight>>>);
        impl NetTransport for ClearMidFlight {
            fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
                if let Some(client) = self.1.get().and_then(std::sync::Weak::upgrade) {
                    client.clear_cache();
                }
                self.0.round_trip(req, limits)
            }
        }
        let mut mock = MockTransport::default();
        mock.insert("GET", &race, response(200, &[("Cache-Control", "max-age=600")], b"r"));
        let shared = Arc::new(SharedFetchClient::new(ClearMidFlight(mock, Default::default()), NetLimits::default()));
        assert!(shared.transport.1.set(Arc::downgrade(&shared)).is_ok());
        for _ in 0..2 { shared.fetch(FetchRequest::get(race.clone())).unwrap(); }
        let (sent, stats) = (shared.transport.0.requests().len(), shared.cache_stats());
        assert_eq!((sent, stats.entries, stats.misses), (2, 0, 2), "SharedFetchClient: clear_cache() mid-flight wins");
    }
}
