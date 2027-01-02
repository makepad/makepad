#![forbid(unsafe_code)]

//! The browser's private HTTP cache (RFC 9111). Profiles persist public variants
//! with lazy sidecar bodies. A fresh stored representation is
//! served without a round trip; a stale one goes back to the server with its validators
//! (`If-None-Match`, `If-Modified-Since`) and a `304` refreshes it.
//!
//! Entries are keyed on the URL without fragment, the top-level site and initiating origin, the
//! credentials mode and whether credentials were sent, then selected by the request fields
//! the response names in `Vary` and always by `Authorization`, `Cookie` and `Cookie2`, so a
//! response never crosses a login session. A single byte range is answered from a fresh stored
//! `200`, or from a stored `206` that holds it, and only range requests see a `206`. `Vary: *`,
//! `no-store` and representations over [`MAX_CACHE_ENTRY_BYTES`] are never stored, and stored headers never
//! carry `Set-Cookie` or hop-by-hop fields (RFC 9111 §3.1). Freshness comes from `max-age`
//! or `Expires` (a strict RFC 9110 HTTP-date), else a tenth of the age of `Last-Modified`
//! (RFC 9111 §4.2.2). A response's `No-Vary-Search` lets it answer URLs whose query differs
//! only in the parameters or the parameter order it names. A request's `no-cache` or `max-age=0` (a reload) always goes to the
//! network, and `min-fresh` narrows freshness. A stale response is served only to the
//! `force-cache` and `only-if-cached` cache modes, or within a request's `max-stale`.
//!
//! Concurrent fetches share one cache: an answer is stored only when no `clear` or
//! `invalidate` ran since its lookup (the cache's epoch is unchanged), and a `304` refreshes
//! only the entry it revalidated, never one a concurrent fetch put in its place.
//!
//! An entry whose response says `Use-As-Dictionary` also serves as a compression dictionary
//! (RFC 9842) for as long as it could answer a request. A body that arrived compressed against
//! a dictionary is stored decoded, so reading it back needs no dictionary.
//!
//! Costs: a lookup hashes the URL without its query and scans the variants stored for it; a hit clones the stored
//! headers under the lock and copies the body outside it. Storing copies the body once
//! (outside the lock); a `304` reuses the stored body. Eviction is least recently used,
//! O(log n) per entry, when the byte or entry budget is exceeded.

use crate::dictionary::{Dictionary, Offer};
use crate::fetch::{is_forbidden_response_header as is_set_cookie, CacheMode};
use crate::http::{
    content_coding, header_items, header_name_in, joined_values, push_network_field, remove_fields,
    single, values, Headers, CREDENTIAL_FIELDS,
};
use crate::origin::StorageKey;
use crate::structured::{dictionary, Item, Member};
use crate::url::UrlSearchParams;
use makepad_compact_str::CompactStr;
use crate::{CredentialsMode, NetError, Origin, PublicSuffixList, RawHttpRequest, RawHttpResponse, RequestDestination, Url};
use makepad_civil_time::{days_in_month, from_ymd, now_secs, year_of, Day, MONTH_ABBR, WEEKDAY_ABBR, WEEKDAY_NAMES};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use crate::storage::{self, paged::{self, BlobId, Direction, Durability, PagedDb, StoreError}};
use crate::{NetworkContext, SharedCookieJar};
use std::ops::Bound::{Excluded, Included};
use std::sync::{Arc, Mutex, OnceLock, Weak};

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
    /// Top-level site and initiating document's origin.
    pub partition: StorageKey,
    pub credentials: CredentialsMode,
    /// Whether this hop carried credentials (cookies).
    pub credentialed: bool,
}

/// A stored response handed out of the cache.
#[derive(Clone)]
pub(crate) struct Stored {
    pub status: u16,
    pub status_text: Option<CompactStr>,
    pub headers: Headers,
    pub body: Arc<[u8]>,
    /// `body` is already decoded, whatever `Content-Encoding` says.
    pub decoded: bool,
}

impl Stored {
    /// The coding `body` still has.
    pub(crate) fn coding(&self) -> String {
        if self.decoded { String::new() } else { content_coding(&self.headers).into_owned() }
    }
    /// Move the selected response's head. Its shared body can still refresh a 304.
    pub(crate) fn take_response(&mut self) -> RawHttpResponse {
        RawHttpResponse {
            status: self.status, status_text: self.status_text.take(),
            headers: std::mem::take(&mut self.headers), body: self.body.to_vec(),
        }
    }

    /// RFC 9111 §4: a response served from the cache carries its current age.
    pub(crate) fn with_age(mut self, age: i64) -> Self {
        remove_fields(&mut self.headers, &["age"]);
        self.headers.push(("Age".into(), format_args!("{age}").into()));
        self
    }

    /// Adds the conditional request fields built from this response's validators.
    pub(crate) fn add_conditionals(&self, request: &mut Headers) {
        if let Ok(Some(tag)) = single(&self.headers, "etag") {
            push_network_field(request, "If-None-Match", tag);
        }
        if let Ok(Some(date)) = single(&self.headers, "last-modified") {
            push_network_field(request, "If-Modified-Since", date);
        }
    }
}

pub(crate) enum Lookup {
    /// Serve without a round trip; the headers carry the current `Age`.
    Fresh(Stored),
    /// A fresh, strongly validated prefix that a range request can complete.
    Resume(Stored),
    /// Revalidate with [`Stored::add_conditionals`]; a `304` refreshes entry `id`.
    Stale { id: u64, stored: Stored },
    /// Stale within `stale-while-revalidate` (RFC 5861): a client that revalidates afterwards
    /// serves the stored response with `age`, others treat it as [`Lookup::Stale`].
    Revalidate { id: u64, stored: Stored, age: i64 },
    Miss,
}

pub(crate) struct Entry {
    key: CacheKey,
    /// The response's `No-Vary-Search`; `None` matches the URL exactly.
    search: Option<SearchVariance>,
    /// The request fields this response was selected by: lowercase name and joined value.
    vary: Vec<(CompactStr, Option<CompactStr>)>,
    stored: Stored,
    response_time: i64,
    /// RFC 9111 §4.2.3 `corrected_initial_age`.
    initial_age: i64,
    /// RFC 9111 §4.2.1 freshness lifetime; 0 when it must be revalidated.
    lifetime: i64,
    /// How long past `lifetime` it may still answer while it is revalidated.
    stale_window: i64,
    validators: bool,
    /// What the response offers as a compression dictionary.
    dictionary: Option<Dictionary>,
    bytes: usize,
    tick: u64,
    // Authentication and Set-Cookie variants never outlive a session.
    session_only: bool,
    blob: Option<BlobId>,
    cold: Option<Arc<ColdBody>>,
}

struct ColdBody {
    len: usize,
    verified: OnceLock<Option<Arc<[u8]>>>,
}

/// The snapshot, file verification and body read must happen without
/// either the client's lock or the shared profile's cache lock.
pub(crate) struct BodyRead {
    db: PagedDb,
    blob: BlobId,
    body: Arc<ColdBody>,
}

impl BodyRead {
    fn read(&self) -> paged::Result<Arc<[u8]>> {
        let pin = self.db.snapshot()?.pin_blob(self.blob)?;
        if pin.len() != self.body.len as u64 { return Err(StoreError::Invalid("cache body size changed")); }
        let mut bytes = vec![0; self.body.len];
        pin.read_exact_at(&mut bytes, 0)?;
        Ok(bytes.into())
    }
}

/// Another request might replace or invalidate the entry while the body
/// is coming from disk. Select again before using it, including on failure.
pub(crate) fn lookup(mut probe: impl FnMut() -> Result<(Lookup, u64), BodyRead>) -> (Lookup, u64) {
    loop {
        match probe() {
            Ok(answer) => return answer,
            Err(read) => { read.body.verified.get_or_init(|| read.read().ok()); }
        }
    }
}

/// The response head has passed Fetch's checks. Keep its actual variant
/// selection until the pull reader verifies end-of-body. Dropping this
/// value (including on cancellation) never publishes a partial response.
pub struct StreamCacheWrite {
    cache: Arc<Mutex<HttpCache>>,
    entry: Entry,
    request: Headers,
    epoch: u64,
}

impl StreamCacheWrite {
    pub(crate) fn new(cache: Arc<Mutex<HttpCache>>, entry: Entry, request: Headers, epoch: u64) -> Self {
        Self { cache, entry, request, epoch }
    }

    /// Supply the complete decoded representation after length and decoder checks.
    /// A successful replacement too large to retain still retires the old variant.
    pub fn complete(mut self, bytes: Option<&[u8]>) {
        let key = self.entry.key.clone();
        let entry = if let Some(bytes) = bytes.filter(|b| b.len() <= MAX_CACHE_ENTRY_BYTES - self.entry.bytes) {
            self.entry.stored.body = Arc::from(bytes);
            self.entry.stored.decoded = true;
            self.entry.bytes += bytes.len();
            Some(self.entry)
        } else {
            None
        };
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).record(&key, &self.request, entry, None, self.epoch);
    }
}

impl Entry {
    /// The entry to store for `stored`, or `None` when RFC 9111 §3 (or the size cap) forbids
    /// storing it or it could never be reused. `body` runs only for a storable response.
    pub(crate) fn new(
        key: &CacheKey,
        request: &[(CompactStr, CompactStr)],
        wire: &RawHttpRequest,
        response: &RawHttpResponse,
        body: impl FnOnce() -> Arc<[u8]>,
        decoded: bool,
        request_time: i64,
        response_time: i64,
    ) -> Option<Entry> {
        let status = response.status;
        let headers = &response.headers;
        let body_len = response.body.len();
        if status < 200 || status == 304 || body_len > MAX_CACHE_ENTRY_BYTES {
            return None;
        }
        // Partial content is stored only as the answer to one byte range.
        if status == 206 && (byte_range(request).is_none() || content_range(headers).is_none()) {
            return None;
        }
        let cc = Directives::parse(headers, true);
        // RFC 9110 §9.3.3 and RFC 5789 §2. A write can supply a subsequent GET
        // only with explicit freshness and a representation of this very target.
        if wire.method != "GET" {
            if !matches!(wire.method.as_str(), "POST" | "PATCH") || status != 200
                || (cc.max_age.is_none() && single(headers, "expires").ok().flatten().and_then(parse_http_date).is_none())
            {
                return None;
            }
            let location = single(headers, "content-location").ok()??;
            if Url::parse_with_base(location, &wire.url).ok()?.without_fragment() != key.url {
                return None;
            }
        }
        let set_cookie = headers.iter().any(|(k, _)| is_set_cookie(k));
        // A response that sets cookies is stored only when Cache-Control opts in.
        if cc.no_store || (set_cookie && !(cc.public || cc.private || cc.max_age.is_some())) {
            return None;
        }
        // Credentials always select: a session's response never answers another session.
        let mut vary: Vec<(CompactStr, Option<CompactStr>)> = Vec::new();
        let names = values(headers, "vary").flat_map(crate::http::comma_parts).chain(CREDENTIAL_FIELDS);
        for name in names.filter(|s| !s.is_empty()) {
            if name == "*" || !crate::http::token(name) {
                return None;
            }
            if !vary.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
                let value = field(request, name).map(CompactStr::from);
                vary.push((crate::http::lowercase(name), value));
            }
        }
        let expires = values(headers, "expires").next();
        let date = single(headers, "date").ok().flatten().and_then(parse_http_date);
        let lifetime = if cc.no_cache {
            0
        } else if let Some(max_age) = cc.max_age {
            max_age
        } else {
            match expires {
                Some(expires) => parse_http_date(expires)
                    .map_or(0, |at| at.saturating_sub(date.unwrap_or(response_time)).max(0)),
                None if heuristically_cacheable(status) || cc.public => {
                    single(headers, "last-modified").ok().flatten().and_then(parse_http_date)
                        .map_or(0, |at| date.unwrap_or(response_time).saturating_sub(at).max(0) / 10)
                }
                None => 0,
            }
        };
        let explicit = cc.max_age.is_some() || cc.public || cc.private || expires.is_some();
        let validators = ["etag", "last-modified"].iter().any(|n| single(headers, n).ok().flatten().is_some());
        let stale_window = if cc.no_cache || cc.must_revalidate || status == 206 { 0 } else { cc.stale_while_revalidate.unwrap_or(0) };
        // A range is served only while fresh, never revalidated.
        if (lifetime == 0 && stale_window == 0 && (!validators || status == 206)) || (!heuristically_cacheable(status) && !explicit) {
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
            + vary.iter().map(|(n, v)| 32 + n.len() + v.as_ref().map_or(0, |v| v.len())).sum::<usize>();
        if bytes > MAX_CACHE_ENTRY_BYTES {
            return None;
        }
        Some(Entry {
            key: key.clone(),
            session_only: set_cookie || matches!(key.partition.origin(), Origin::Opaque(_))
                || request.iter().any(|(name, _)| name.eq_ignore_ascii_case("proxy-authorization"))
                || !wire.url.username().is_empty() || !wire.url.password().is_empty()
                || vary.iter().any(|(name, value)| value.is_some() && matches!(name.as_str(),
                    "authorization" | "cookie" | "cookie2" | "proxy-authorization")),
            blob: None, cold: None,
            search: SearchVariance::parse(headers),
            vary,
            stored: Stored { status, status_text: response.status_text.clone(), headers: stored_headers, body: body(), decoded },
            response_time,
            initial_age: apparent_age.max(corrected_age),
            lifetime,
            stale_window,
            validators,
            dictionary: None,
            bytes,
            tick: 0,
        })
    }

    /// Lets the documents of `partition` use this response as the dictionary it says it is.
    pub(crate) fn offer_as_dictionary(&mut self, url: &Url, partition: &StorageKey, limit: usize) {
        let stored = &self.stored;
        if stored.status == 200 {
            self.dictionary = Dictionary::new(&stored.headers, url, partition, || {
                crate::decode::decode_body(stored.body.to_vec(), &stored.coding(), limit).ok()
            });
        }
    }

    /// RFC 9111 §4.2.3 `current_age` at `now`.
    fn age(&self, now: i64) -> i64 {
        self.initial_age.saturating_add((now - self.response_time).max(0))
    }

    /// Whether this entry was stored for `key`, or for a URL its `No-Vary-Search` equates.
    fn answers(&self, key: &CacheKey) -> bool {
        let stored = &self.key;
        stored.partition == key.partition && stored.credentials == key.credentials && stored.credentialed == key.credentialed
            && (stored.url == key.url
                || self.search.as_ref().is_some_and(|search| search.equates(&stored.url, &key.url)))
    }

    fn selects(&self, request: &[(CompactStr, CompactStr)]) -> bool {
        self.vary.iter().all(|(name, value)| field(request, name).as_deref() == value.as_deref())
    }
}

/// The `by_url` bucket: the URL without its query.
fn without_query(url: &str) -> &str {
    url.split_once('?').map_or(url, |(base, _)| base)
}

/// `No-Vary-Search`: which differences between two queries do not matter.
struct SearchVariance {
    params: IgnoredParams,
    key_order: bool,
}

enum IgnoredParams {
    Only(Vec<CompactStr>),
    AllExcept(Vec<CompactStr>),
}

impl SearchVariance {
    /// The structured field dictionary; `None` when absent or invalid (URLs compare exactly).
    fn parse(headers: &Headers) -> Option<Self> {
        // Names compare as they would after form-urlencoded parsing of a query.
        let names = |list: Member| Some(list.strings()?.iter()
            .flat_map(|item| UrlSearchParams::parse_urlencoded_bytes(item.as_bytes()).0.into_iter().map(|(name, _)| name))
            .collect());
        let (mut key_order, mut params, mut except) = (false, None, None);
        for (name, value) in dictionary(headers, "no-vary-search")? {
            match (name.as_str(), value) {
                ("key-order", Member::Item(Item::Boolean(value))) => key_order = value,
                ("key-order", _) => return None,
                ("params", value) => params = Some(value),
                ("except", value) => except = Some(names(value)?),
                _ => {}
            }
        }
        let params = match (params, except) {
            (Some(Member::Item(Item::Boolean(true))), kept) => IgnoredParams::AllExcept(kept.unwrap_or_default()),
            (_, Some(_)) => return None,
            (None | Some(Member::Item(Item::Boolean(false))), None) => IgnoredParams::Only(Vec::new()),
            (Some(value), None) => IgnoredParams::Only(names(value)?),
        };
        let exact = !key_order && matches!(&params, IgnoredParams::Only(names) if names.is_empty());
        (!exact).then_some(SearchVariance { params, key_order })
    }

    fn equates(&self, a: &str, b: &str) -> bool {
        let significant = |url: &str| {
            let query = url.split_once('?').map_or("", |(_, query)| query);
            let mut pairs = UrlSearchParams::parse_urlencoded_bytes(query.as_bytes());
            pairs.0.retain(|(name, _)| match &self.params {
                IgnoredParams::Only(ignored) => !ignored.contains(name),
                IgnoredParams::AllExcept(kept) => kept.contains(name),
            });
            if self.key_order {
                pairs.sort();
            }
            pairs
        };
        without_query(a) == without_query(b) && significant(a) == significant(b)
    }
}

/// RFC 9110 §15.1 heuristically cacheable status codes.
fn heuristically_cacheable(status: u16) -> bool {
    matches!(status, 200 | 203 | 204 | 206 | 300 | 301 | 308 | 404 | 405 | 410 | 414 | 501)
}

/// The request's values of `name`, trimmed and joined with ", ".
fn field<'a>(request: &'a [(CompactStr, CompactStr)], name: &'a str) -> Option<Cow<'a, str>> {
    joined_values(request, name, ", ")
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
    must_revalidate: bool,
    min_fresh: Option<i64>,
    /// A request's `max-stale`; without a value any staleness will do.
    max_stale: Option<i64>,
    only_if_cached: bool,
    stale_while_revalidate: Option<i64>,
}

impl Directives {
    /// `Cache-Control` of a response or (`response == false`) a request.
    fn parse(headers: &[(CompactStr, CompactStr)], response: bool) -> Self {
        let mut d = Directives::default();
        let mut immutable = false;
        let mut had_directives = false;
        for field in values(headers, "cache-control") {
            had_directives = true;
            for item in header_items(field) {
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
                } else if is("immutable") {
                    immutable = true;
                } else if is("stale-while-revalidate") {
                    d.stale_while_revalidate = arg.map(delta_seconds);
                } else if is("must-revalidate") {
                    d.must_revalidate = true;
                } else if is("min-fresh") {
                    d.min_fresh = arg.map(delta_seconds);
                } else if is("max-stale") {
                    d.max_stale = Some(arg.map_or(i64::MAX, delta_seconds));
                } else if is("only-if-cached") {
                    d.only_if_cached = true;
                }
            }
        }
        // An immutable response overrides legacy Pragma, never an explicit no-cache.
        if (response && !immutable) || !had_directives {
            d.no_cache |= pragma_no_cache(headers);
        }
        d
    }
}

fn pragma_no_cache(headers: &[(CompactStr, CompactStr)]) -> bool {
    values(headers, "pragma").any(|v| v.split(',').any(|d| d.trim().eq_ignore_ascii_case("no-cache")))
}

/// May a request with these fields use or fill the cache? `no-store`, author-supplied
/// conditionals (WHATWG Fetch "HTTP-network-or-cache fetch") and any `Range` but a single
/// byte range bypass it.
pub(crate) fn request_cacheable(headers: &Headers) -> bool {
    !Directives::parse(headers, false).no_store
        && !headers.iter().any(|(k, _)| k.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("if-")))
        && (byte_range(headers).is_some() || !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("range")))
}

/// Derived artifacts outlive the session only for explicitly public
/// responses. They never stand in for fetching or validating the source.
pub fn public_script(request: &Headers, response: &Headers) -> bool {
    let response_policy = Directives::parse(response, true);
    let credential = |name: &str| header_name_in(name, &CREDENTIAL_FIELDS) || name.eq_ignore_ascii_case("proxy-authorization");
    response_policy.public && response_policy.max_age.is_some_and(|age| age > 0)
        && !response_policy.no_store && !response_policy.no_cache && !response_policy.private
        && request_cacheable(request)
        && !request.iter().any(|(name, _)| credential(name))
        && !response.iter().any(|(name, _)| is_set_cookie(name))
        && !values(response, "vary").flat_map(crate::http::comma_parts)
            .any(|name| name == "*" || credential(name) || !name.is_empty() && !crate::http::token(name))
}

/// `bytes=first-last`, `bytes=first-` or (`first` absent) the suffix `bytes=-last`.
type ByteRange = (Option<usize>, Option<usize>);

fn byte_range(request: &[(CompactStr, CompactStr)]) -> Option<ByteRange> {
    let value = field(request, "range")?;
    let (first, last) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| match s.trim() {
        "" => Some(None),
        s if s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok().map(Some),
        _ => None,
    };
    let range = (number(first)?, number(last)?);
    match range {
        (None, None) => None,
        (Some(first), Some(last)) if last < first => None,
        _ => Some(range),
    }
}

/// `Content-Range: bytes first-last/total` of a `206`.
fn content_range(headers: &[(CompactStr, CompactStr)]) -> Option<(usize, usize, usize)> {
    let value = field(headers, "content-range")?;
    let (span, total) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let number = |s: &str| s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse::<usize>().ok()).flatten();
    let range = (number(first)?, number(last)?, number(total)?);
    (range.0 <= range.1 && range.1 < range.2).then_some(range)
}

impl Stored {
    /// RFC 9111 §3.4 requires a shared strong validator to combine ranges.
    fn prefix(&self) -> Option<(&str, usize)> {
        let (first, last, total) = content_range(&self.headers)?;
        let tag = single(&self.headers, "etag").ok()??;
        let opaque = tag.strip_prefix('"')?.strip_suffix('"')?;
        if first != 0 || last + 1 != self.body.len() || last + 1 == total
            || !opaque.chars().all(|c| c >= '!' && c != '"' && c != '\x7f')
            || values(&self.headers, "content-encoding").next().is_some()
        {
            return None;
        }
        Some((tag, total))
    }

    pub(crate) fn resume_request(&self, original: &RawHttpRequest, limit: usize) -> Option<RawHttpRequest> {
        let (etag, total) = self.prefix()?;
        if total > limit { return None; }
        let mut req = original.clone();
        match req.headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("accept-encoding")) {
            Some((_, value)) => *value = "identity".into(),
            None => push_network_field(&mut req.headers, "Accept-Encoding", "identity"),
        }
        // Ranges join only as plain bytes.
        remove_fields(&mut req.headers, &["available-dictionary", "dictionary-id"]);
        push_network_field(&mut req.headers, "Range", &format!("bytes={}-", self.body.len()));
        push_network_field(&mut req.headers, "If-Range", etag);
        Some(req)
    }

    pub(crate) fn complete(self, tail: RawHttpResponse) -> Option<RawHttpResponse> {
        let (etag, total) = self.prefix()?;
        if single(&tail.headers, "etag").ok()? != Some(etag)
            || content_range(&tail.headers)? != (self.body.len(), total - 1, total)
            || tail.body.len() != total - self.body.len()
            || values(&tail.headers, "content-encoding").next().is_some()
        {
            return None;
        }
        // Keep representation metadata omitted by an If-Range response.
        let mut headers = self.headers;
        replace_fields(&mut headers, tail.headers, &[]);
        remove_fields(&mut headers, &["content-range", "content-length"]);
        headers.push(("Content-Length".into(), format_args!("{total}").into()));
        let mut body = Vec::with_capacity(total);
        body.extend_from_slice(&self.body);
        body.extend_from_slice(&tail.body);
        Some(RawHttpResponse { status: 200, status_text: Some("OK".into()), headers, body })
    }
}

/// The `206` that `stored` (a `200`, or a `206` holding those bytes) answers `range` with.
fn slice_bounds(entry: &Entry, range: ByteRange) -> Option<(usize, usize, usize, usize)> {
    let stored = &entry.stored;
    if values(&stored.headers, "content-encoding").next().is_some() {
        return None;
    }
    let len = entry.cold.as_ref().map_or(stored.body.len(), |body| body.len);
    // Where the stored bytes start, and the size of the whole representation.
    let (offset, total, reaches_end) = if stored.status == 206 {
        let (first, last, total) = content_range(&stored.headers)?;
        (first, total, last + 1 == total)
    } else {
        (0, len, true)
    };
    let (start, end) = match range {
        (Some(first), last) => {
            let start = first.checked_sub(offset).filter(|&start| start < len)?;
            let end = match last {
                Some(last) if last - offset < len => last - offset + 1,
                // Past what is stored: fine only when that is the end of the representation.
                _ if reaches_end => len,
                _ => return None,
            };
            (start, end)
        }
        (None, Some(suffix)) if reaches_end && suffix > 0 && (stored.status == 200 || suffix <= len) => {
            (len.saturating_sub(suffix), len)
        }
        _ => return None,
    };
    if start >= end {
        return None;
    }
    Some((offset, total, start, end))
}

/// Whether the request's own `Cache-Control` forbids going to the network.
pub(crate) fn only_if_cached(headers: &Headers) -> bool {
    Directives::parse(headers, false).only_if_cached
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
        .map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect();
    // The transport framed the body: a Content-Length beside Transfer-Encoding does not describe it.
    let transfer = values(headers, "transfer-encoding").next().is_some();
    headers.retain(|(k, _)| {
        !(transfer && k.eq_ignore_ascii_case("content-length"))
            && !header_name_in(k, &NOT_STORED) && !named.iter().any(|name| k.eq_ignore_ascii_case(name))
    });
}

/// Replace all occurrences together, retaining repeated fields in their received order.
fn replace_fields(headers: &mut Headers, update: Headers, discard: &[&str]) {
    headers.retain(|(k, _)| {
        !header_name_in(k, discard) && !update.iter().any(|(name, _)| k.eq_ignore_ascii_case(name))
    });
    headers.extend(update);
}

/// Representation metadata a `304` never replaces (RFC 9111 §3.2; Chromium's list).
const NOT_UPDATED_BY_304: [&str; 4] = ["content-length", "content-encoding", "content-range", "content-type"];

/// The stored response updated with the header fields of a `304 Not Modified`, or an error
/// when the `304` names other validators (RFC 9111 §4.3.4).
pub(crate) fn merge_304(saved: &mut Stored, update: RawHttpResponse) -> Result<RawHttpResponse, NetError> {
    let mut fields = update.headers;
    strip_non_storable_headers(&mut fields);
    remove_fields(&mut fields, &NOT_UPDATED_BY_304);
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
        remove_fields(&mut fields, &["etag"]);
    }
    let mut res = saved.take_response();
    // The stored Date and Age describe the old exchange; without the 304's own the refreshed
    // entry is dated at receipt (RFC 9110 §6.6.1).
    replace_fields(&mut res.headers, fields, &["date", "age"]);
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

// A stable, per-entry index record. The sidecar has its own verified digest.
// Length-prefixed fields preserve absent vs empty selectors and repeated headers.
impl Entry {
    fn encode(&self, id: BlobId) -> Vec<u8> {
        fn string(out: &mut Vec<u8>, value: &str) {
            out.extend((value.len() as u64).to_le_bytes());
            out.extend(value.as_bytes());
        }
        let mut out = id.to_vec();
        string(&mut out, &self.key.url);
        // A row lacking the top-level site cannot safely migrate into any partition.
        out.push(1);
        string(&mut out, &self.key.partition.to_string());
        out.push(match self.key.credentials { CredentialsMode::Omit => 0, CredentialsMode::SameOrigin => 1, CredentialsMode::Include => 2 });
        out.push(u8::from(self.key.credentialed));
        out.extend(self.response_time.to_le_bytes());
        out.extend(self.initial_age.to_le_bytes());
        out.extend(self.stored.status.to_le_bytes());
        out.push(u8::from(self.stored.decoded));
        out.push(u8::from(self.stored.status_text.is_some()));
        if let Some(text) = &self.stored.status_text { string(&mut out, text); }
        out.extend((self.stored.headers.len() as u64).to_le_bytes());
        for (k, v) in &self.stored.headers { string(&mut out, k); string(&mut out, v); }
        for (k, v) in &self.vary {
            if let Some(v) = v { string(&mut out, k); string(&mut out, v); }
        }
        out
    }

    fn decode(mut bytes: &[u8], view: &paged::ReadSnapshot, bodies: &mut HashMap<BlobId, Arc<ColdBody>>) -> Option<Self> {
        fn take<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
            input.split_off(..N)?.try_into().ok()
        }
        fn string<'a>(input: &mut &'a [u8]) -> Option<&'a str> {
            let n = usize::try_from(u64::from_le_bytes(take(input)?)).ok()?;
            std::str::from_utf8(input.split_off(..n)?).ok()
        }
        fn flag(input: &mut &[u8]) -> Option<bool> {
            match take(input)? { [0] => Some(false), [1] => Some(true), _ => None }
        }
        let record = bytes;
        let id = take(&mut bytes)?;
        let url = Url::parse(string(&mut bytes)?).ok()?;
        if take(&mut bytes)? != [1] { return None; }
        let partition = StorageKey::parse(string(&mut bytes)?)?;
        let credentials = match take(&mut bytes)? {
            [0] => CredentialsMode::Omit, [1] => CredentialsMode::SameOrigin, [2] => CredentialsMode::Include, _ => return None,
        };
        let key = CacheKey { url: url.without_fragment(), partition, credentials, credentialed: flag(&mut bytes)? };
        let time = i64::from_le_bytes(take(&mut bytes)?);
        let age = i64::from_le_bytes(take(&mut bytes)?);
        if time < 0 || age < 0 { return None; }
        let status = u16::from_le_bytes(take(&mut bytes)?);
        let decoded = flag(&mut bytes)?;
        let status_text = if flag(&mut bytes)? { Some(string(&mut bytes)?.into()) } else { None };
        let mut headers = Vec::new();
        for _ in 0..u64::from_le_bytes(take(&mut bytes)?) {
            headers.push((string(&mut bytes)?.into(), string(&mut bytes)?.into()));
        }
        let mut request = Vec::new();
        while !bytes.is_empty() { request.push((string(&mut bytes)?.into(), string(&mut bytes)?.into())); }
        let wire = RawHttpRequest { method: "GET".into(), url, headers: request, body: Vec::new() };
        let response = RawHttpResponse { status, status_text, headers, body: Vec::new() };
        // Re-run the same admission and selector rules on recovery. Bodies
        // are opened and verified only when a matching request needs them.
        let mut entry = Self::new(&key, &wire.headers, &wire, &response, || Arc::from([]), decoded, time, time)?;
        let size = match bodies.get(&id) {
            Some(body) => body.len,
            None => usize::try_from(view.blob_info(id).ok()??.byte_len).ok()?,
        };
        entry.bytes = entry.bytes.checked_add(size)?;
        entry.initial_age = age;
        if entry.session_only || entry.bytes > MAX_CACHE_ENTRY_BYTES || entry.encode(id) != record { return None; }
        entry.blob = Some(id);
        // Several representations may name the same content-addressed sidecar.
        entry.cold = Some(bodies.entry(id).or_insert_with(|| Arc::new(ColdBody {
            len: size, verified: OnceLock::new(),
        })).clone());
        Some(entry)
    }
}

fn index_key(id: u64) -> [u8; 9] {
    let mut key = [b'e'; 9];
    key[1..].copy_from_slice(&id.to_be_bytes());
    key
}

/// Only reconstructible public rows reach this queue. Unclaimed writes
/// share the live cache's bodies. Retiring a row cancels an unclaimed
/// write or records only its id, never a second copy of the old payload.
#[derive(Clone)]
struct Writeback {
    pending: Arc<Mutex<Changes>>,
    wake: std::sync::mpsc::SyncSender<()>,
}

#[derive(Default)]
struct Changes {
    /// A claimed row keeps its slot until commit or retirement. A failed
    /// transaction can put it back only if the cache still owns that id.
    saves: BTreeMap<u64, Option<CacheRow>>,
    removals: BTreeSet<u64>,
}

enum Drain {
    All,
    Removals,
}

struct CacheRow {
    index: Vec<u8>,
    body: Arc<[u8]>,
}

impl CacheRow {
    fn new(entry: &Entry) -> Self {
        Self { index: entry.encode([0; 32]), body: entry.stored.body.clone() }
    }

    fn put(&mut self, tx: &mut paged::WriteTx<'_>, id: u64) -> paged::Result<BlobId> {
        let blob = tx.stage_blob(&self.body)?;
        self.index[..blob.len()].copy_from_slice(&blob);
        tx.put(&index_key(id), &self.index)?;
        Ok(blob)
    }
}

impl Writeback {
    fn stage(&self, id: u64, row: CacheRow) {
        self.pending.lock().unwrap().saves.insert(id, Some(row));
        let _ = self.wake.try_send(());
    }

    fn retire(&self, id: u64) {
        let mut pending = self.pending.lock().unwrap();
        if !matches!(pending.saves.remove(&id), Some(Some(_))) {
            pending.removals.insert(id);
            let _ = self.wake.try_send(());
        }
    }

    /// The rows it saved, with their bodies' blobs.
    fn flush(&self, db: &PagedDb, drain: Drain) -> paged::Result<Vec<(u64, BlobId)>> {
        let writes = matches!(drain, Drain::All);
        {
            let pending = self.pending.lock().unwrap();
            if pending.removals.is_empty() && (!writes || pending.saves.is_empty()) { return Ok(Vec::new()); }
        }
        // Claim the batch under the database writer. A concurrent invalidation
        // either cancels an unclaimed save or serializes after this transaction.
        // Leave removals visible until commit so a clear can always wait for them.
        let mut tx = db.write()?;
        let (mut saves, removals) = {
            let mut pending = self.pending.lock().unwrap();
            let saves = if writes {
                pending.saves.iter_mut().filter_map(|(&id, slot)| slot.take().map(|row| (id, row))).collect()
            } else { Vec::new() };
            (saves, pending.removals.clone())
        };
        if saves.is_empty() && removals.is_empty() { return Ok(Vec::new()); }
        let mut saved = Vec::with_capacity(saves.len());
        let result = (|| -> paged::Result<()> {
            for (id, row) in &mut saves { saved.push((*id, row.put(&mut tx, *id)?)); }
            for &id in &removals {
                let key = index_key(id);
                let blob = tx.get(&key)?.and_then(|row| row.get(..32)?.try_into().ok());
                erase(&mut tx, &key, blob)?;
            }
            tx.commit(Durability::Relaxed)?;
            Ok(())
        })();
        {
            let mut pending = self.pending.lock().unwrap();
            if let Err(error) = result {
                for (id, row) in saves {
                    if let Some(slot) = pending.saves.get_mut(&id) { *slot = Some(row); }
                }
                return Err(error);
            }
            for (id, _) in &saves { pending.saves.remove(id); }
            for id in removals { pending.removals.remove(&id); }
        }
        storage::maintain(db);
        if db.blob_gc_pending() { db.collect_blobs()?; }
        Ok(saved)
    }
}

fn erase(tx: &mut paged::WriteTx<'_>, key: &[u8], blob: Option<BlobId>) -> paged::Result<bool> {
    if !tx.delete(key)? { return Ok(false); }
    if let Some(id) = blob {
        if tx.blob_info(id)?.is_some() { tx.dec_blob_ref(id)?; }
    }
    Ok(true)
}

fn forget(db: &PagedDb, key: &[u8], blob: Option<BlobId>) -> paged::Result<()> {
    let mut tx = db.write()?;
    if erase(&mut tx, key, blob)? {
        tx.commit(Durability::Relaxed)?;
        storage::maintain(db);
        if db.blob_gc_pending() { db.collect_blobs()?; }
    }
    Ok(())
}

/// The host keeps this handle alongside the jar. Fetch enters the jar's
/// NetworkContext for every hop, including pooled and short-lived clients.
/// Weak entries never extend the lifetime of a profile or its exclusive lock.
pub struct ProfileNetwork {
    owner: Weak<paged::Profile>,
    pub cookies: Arc<SharedCookieJar>,
    context: Arc<NetworkContext>,
    cache: Mutex<HttpCache>,
    predictor: Option<crate::predictor::PredictorStore>,
    pub hsts: crate::HstsStore,
}

static NETWORKS: Mutex<Vec<Weak<ProfileNetwork>>> = Mutex::new(Vec::new());

impl ProfileNetwork {
    /// A retiring page may still hold the profile. Reuse its live jar and
    /// response index so neither is opened twice or replaced with empty state.
    pub fn open(root: &std::path::Path) -> paged::Result<Arc<Self>> {
        let owner = storage::profile(root)?;
        let current = NETWORKS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade)
            .find(|network| std::ptr::eq(network.owner.as_ptr(), Arc::as_ptr(&owner)));
        if let Some(network) = current { return Ok(network); }
        let cookies = Arc::new(SharedCookieJar::load_or_create(root.join("cookies.json")));
        Self::attach(&cookies, &owner, paged::ProfileEncryption::required(root)?)
    }

    /// `encrypted`: the profile's disk encrypts what it keeps, so resumption tickets may go there.
    fn attach(cookies: &Arc<SharedCookieJar>, owner: &Arc<paged::Profile>, encrypted: bool) -> paged::Result<Arc<Self>> {
        let context = NetworkContext::of(cookies);
        let hsts = crate::HstsStore::open(owner)?;
        let cache = HttpCache::open(owner).unwrap_or_else(|e| {
            eprintln!("HTTP cache unavailable: {e}");
            HttpCache::new(DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES)
        });
        if let Some(db) = &cache.disk {
            if let Err(e) = context.restore_alternatives(db) { eprintln!("HTTP/3 route cache unavailable: {e}"); }
        }
        let predictor = crate::predictor::PredictorStore::open(owner, &context, encrypted)
            .map_err(|e| eprintln!("network predictor unavailable: {e}")).ok();
        let network = Arc::new(Self { owner: Arc::downgrade(owner), cookies: cookies.clone(), context, cache: Mutex::new(cache), predictor, hsts });
        let mut networks = NETWORKS.lock().unwrap_or_else(|e| e.into_inner());
        networks.retain(|entry| entry.strong_count() > 0);
        networks.push(Arc::downgrade(&network));
        Ok(network)
    }

    /// A browser profile already owns a writer and a shutdown barrier. Coalesce
    /// notifications onto that worker. Standalone caches keep synchronous saves.
    pub fn defer_cache_writes(&self, wake: std::sync::mpsc::SyncSender<()>) {
        if let Some(store) = &self.predictor { store.watch(&self.context, wake.clone()); }
        let mut cache = self.cache.lock().unwrap();
        if cache.disk.is_some() { self.context.watch_alternatives(&wake); }
        if let Some(writer) = &mut cache.writer {
            writer.wake = wake;
            let pending = writer.pending.lock().unwrap();
            if !pending.saves.is_empty() || !pending.removals.is_empty() { let _ = writer.wake.try_send(()); }
        } else if cache.disk.is_some() {
            cache.writer = Some(Writeback { pending: Arc::default(), wake });
        }
    }

    /// Ask the profile to discard derived artifacts with the corresponding
    /// responses. The callback runs under the cache lock and must only queue work.
    pub fn on_cache_clear(&self, notify: impl Fn(Option<&Origin>) + Send + Sync + 'static) {
        self.cache.lock().unwrap().on_clear = Some(Arc::new(notify));
    }

    /// Keeps the bodies in memory of the responses that are on disk too within `bytes`, the
    /// least recently used going first. They stay in the cache and are read again when used.
    pub fn limit_cache_memory(&self, bytes: usize) {
        let mut cache = self.cache.lock().unwrap();
        cache.resident_bytes = bytes;
        cache.shed_bodies();
    }

    /// Called by the profile worker and at orderly shutdown.
    pub fn flush_cache(&self) -> paged::Result<()> {
        let (db, writer) = {
            let cache = self.cache.lock().unwrap();
            let Some(writer) = cache.writer.clone() else { return Ok(()) };
            (cache.disk.clone().unwrap(), writer)
        };
        let routes = self.context.flush_alternatives(&db);
        let saved = writer.flush(&db, Drain::All).map(|saved| self.cache.lock().unwrap().saved(saved));
        saved.and(routes)
    }

    /// Called by the profile worker and at orderly shutdown.
    pub fn flush_predictor(&self) -> paged::Result<()> {
        self.predictor.as_ref().map_or(Ok(()), |store| store.flush(&self.context))
    }

    pub(crate) fn current() -> Option<Arc<Self>> {
        let current = NetworkContext::current();
        NETWORKS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade)
            .find(|network| Arc::ptr_eq(&network.context, &current))
    }
}

pub struct HttpCache {
    bind_context: bool,
    shared: Option<Arc<ProfileNetwork>>,
    disk: Option<PagedDb>,
    writer: Option<Writeback>,
    on_clear: Option<Arc<dyn Fn(Option<&Origin>) + Send + Sync>>,
    max_bytes: usize,
    max_entries: usize,
    entries: HashMap<u64, Entry>,
    by_url: HashMap<String, Vec<u64>>,
    /// A secure fetch looks for a dictionary even when none have been offered.
    dictionaries: BTreeSet<u64>,
    /// Use tick to entry id, oldest first.
    lru: BTreeMap<u64, u64>,
    next_id: u64,
    tick: u64,
    bytes: usize,
    /// The body bytes kept in memory of the responses that are on disk too.
    resident_bytes: usize,
    /// First id after the last invalidation. An older lookup may retire
    /// entries it could have seen, but can't replace later responses.
    epoch: u64,
    stats: CacheStats,
}

impl Default for HttpCache {
    fn default() -> Self {
        Self { bind_context: true, ..Self::new(DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES) }
    }
}

impl HttpCache {
    fn shared(&mut self) -> Option<std::sync::MutexGuard<'_, HttpCache>> {
        if std::mem::take(&mut self.bind_context) { self.shared = ProfileNetwork::current(); }
        self.shared.as_ref().map(|network| network.cache.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            disk: None, writer: None, on_clear: None, shared: None, bind_context: false, max_bytes, max_entries, entries: HashMap::new(), by_url: HashMap::new(), lru: BTreeMap::new(),
            dictionaries: BTreeSet::new(), next_id: 0, tick: 0, bytes: 0, resident_bytes: usize::MAX, epoch: 0, stats: CacheStats::default(),
        }
    }

    /// Reconstructible data only. Failure of an individual record is a miss.
    pub fn open(owner: &Arc<paged::Profile>) -> paged::Result<Self> {
        let db = storage::database(owner, b"http-cache", b"responses-v1")?;
        let view = db.snapshot()?;
        let mut cache = Self::new(DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES);
        cache.disk = Some(db.clone());
        let mut cursor = view.scan(Included(b"e"), Excluded(b"f"), Direction::Next)?;
        let mut corrupt = Vec::new();
        let mut bodies = HashMap::new();
        while let Some((key, value)) = cursor.next_row(&view)? {
            let Some(id) = key.get(1..).and_then(|b| b.try_into().ok()).map(u64::from_be_bytes).filter(|id| *id != u64::MAX) else {
                corrupt.push((key, None));
                continue;
            };
            cache.next_id = id;
            if let Some(entry) = Entry::decode(&value, &view, &mut bodies) {
                cache.insert(entry);
            } else {
                corrupt.push((key, value.get(..32).and_then(|b| b.try_into().ok())));
            }
        }
        drop(view);
        if !corrupt.is_empty() {
            // A damaged record can identify a healthy sibling's blob. Never
            // decrement references still needed by validated metadata.
            let mut retained = HashMap::new();
            for blob in cache.entries.values().filter_map(|entry| entry.blob) {
                *retained.entry(blob).or_insert(0u64) += 1;
            }
            for (key, blob) in corrupt {
                let blob = match blob {
                    Some(id) if db.snapshot()?.blob_info(id)?.is_some_and(|info| info.refcount > retained.get(&id).copied().unwrap_or(0)) => Some(id),
                    _ => None,
                };
                if let Err(e) = forget(&db, &key, blob) { eprintln!("HTTP cache cleanup deferred: {e}"); }
            }
        }
        Ok(cache)
    }

    pub fn stats(&self) -> CacheStats {
        if let Some(network) = &self.shared { return network.cache.lock().unwrap_or_else(|e| e.into_inner()).stats(); }
        CacheStats { entries: self.entries.len(), bytes: self.bytes, ..self.stats }
    }

    fn advance_epoch(&mut self) {
        self.next_id += 1;
        self.epoch = self.next_id;
    }

    /// Drops every stored response; the counters stay.
    pub fn clear(&mut self) {
        // A newly constructed client can be cleared before entering its
        // network context. Keep it eligible to bind on the first fetch.
        if self.bind_context && ProfileNetwork::current().is_none() {
            self.advance_epoch();
            return;
        }
        if let Some(mut cache) = self.shared() { return cache.clear(); }
        if let Some(notify) = &self.on_clear { notify(None); }
        self.advance_epoch();
        if self.disk.is_some() {
            for id in self.entries.keys().copied().collect::<Vec<_>>() { self.remove(id); }
            self.flush_removals();
        }
        self.entries.clear();
        self.by_url.clear();
        self.dictionaries.clear();
        self.lru.clear();
        self.bytes = 0;
    }

    #[cfg(test)]
    fn lookup(&mut self, key: &CacheKey, request: &Headers, now: i64, mode: CacheMode) -> (Lookup, u64) {
        lookup(|| self.probe(key, request, now, mode))
    }

    /// The stored response, the epoch to pass to record, or a sidecar to load before retrying.
    pub(crate) fn probe(&mut self, key: &CacheKey, request: &Headers, now: i64, mode: CacheMode) -> Result<(Lookup, u64), BodyRead> {
        if let Some(mut cache) = self.shared() { return cache.probe(key, request, now, mode); }
        if key.url.starts_with("http:") {
            if let Some(network) = ProfileNetwork::current() {
                if Url::parse(&key.url).is_ok_and(|url| network.hsts.upgrade(&url, now).is_some()) {
                    return Ok((Lookup::Miss, self.next_id));
                }
            }
        }
        let epoch = self.next_id;
        // A reload never reads, but still stores what comes back.
        if mode == CacheMode::Reload {
            return Ok((Lookup::Miss, epoch));
        }
        let any_age = matches!(mode, CacheMode::ForceCache | CacheMode::OnlyIfCached);
        let range = byte_range(request);
        let Some(ids) = self.by_url.get(without_query(&key.url)) else { return Ok((Lookup::Miss, epoch)) };
        let best = ids.iter().filter_map(|&id| {
            let e = self.entries.get(&id)?;
            if !e.answers(key) || !e.selects(request) { return None; }
            let bounds = match range {
                Some(range) if matches!(e.stored.status, 200 | 206) => Some(slice_bounds(e, range)?),
                None if e.stored.status != 206 || e.stored.prefix().is_some() => None,
                _ => return None,
            };
            Some((id, e.response_time, bounds))
        }).max_by_key(|(_, time, _)| *time);
        let Some((id, _, bounds)) = best else { return Ok((Lookup::Miss, epoch)) };
        let cc = Directives::parse(request, false);
        let e = self.entries.get_mut(&id).unwrap();
        let age = e.age(now);
        // A reload's `max-age=0` always revalidates, `immutable` responses included.
        let stale_ok = age >= e.lifetime && cc.max_stale.is_some_and(|max| age - e.lifetime <= max)
            && !Directives::parse(&e.stored.headers, true).must_revalidate;
        let fresh = any_age || mode != CacheMode::NoCache && !cc.no_cache
            && cc.max_age.is_none_or(|max| max > 0 && age < max)
            && (stale_ok || age.saturating_add(cc.min_fresh.unwrap_or(0)) < e.lifetime);
        if range.is_none() && e.stored.status == 206 {
            return if fresh && mode == CacheMode::Default {
                Ok((Lookup::Resume(e.stored.clone()), epoch))
            } else {
                Ok((Lookup::Miss, epoch))
            };
        }
        // A stale entry cannot answer a range: ask the server for it.
        if !fresh && range.is_some() {
            return Ok((Lookup::Miss, epoch));
        }
        let revalidate = !fresh && mode == CacheMode::Default && !cc.no_cache && cc.max_age.is_none()
            && cc.min_fresh.is_none() && age < e.lifetime.saturating_add(e.stale_window);
        // What this request refuses as not fresh enough another may still use.
        if !fresh && !e.validators && age >= e.lifetime.saturating_add(e.stale_window) {
            self.remove(id);
            return Ok((Lookup::Miss, epoch));
        }
        let warmed = e.cold.is_some();
        if let Some(body) = &e.cold {
            let Some(verified) = body.verified.get() else {
                return Err(BodyRead { db: self.disk.clone().unwrap(), blob: e.blob.unwrap(), body: body.clone() });
            };
            let Some(bytes) = verified.clone() else {
                self.remove(id);
                return Ok((Lookup::Miss, epoch));
            };
            e.stored.body = bytes;
            e.cold = None;
        }
        let mut stored = e.stored.clone();
        self.touch(id);
        if warmed { self.shed_bodies(); }
        if revalidate {
            return Ok((Lookup::Revalidate { id, stored, age }, epoch));
        }
        if !fresh {
            return Ok((Lookup::Stale { id, stored }, epoch));
        }
        if let Some((offset, total, start, end)) = bounds {
            stored.status = 206;
            stored.status_text = Some("Partial Content".into());
            remove_fields(&mut stored.headers, &["content-range", "content-length"]);
            let range = format_args!("bytes {}-{}/{total}", offset + start, offset + end - 1).into();
            stored.headers.push(("Content-Range".into(), range));
            stored.headers.push(("Content-Length".into(), format_args!("{}", end - start).into()));
            stored.body = stored.body[start..end].into();
        }
        self.stats.hits += 1;
        Ok((Lookup::Fresh(stored.with_age(age)), epoch))
    }

    /// Records a network answer to a cacheable request looked up in `epoch`: replaces the
    /// variants `request` selects with `entry` (none when it may not be stored). A `304` for
    /// entry `revalidated` changes nothing once that entry is gone (evicted, invalidated or
    /// replaced by a concurrent fetch), and nothing is stored after a `clear` or `invalidate`
    /// since the lookup. Only versions already present at lookup are then retired.
    pub(crate) fn record(&mut self, key: &CacheKey, request: &[(CompactStr, CompactStr)], entry: Option<Entry>,
                         revalidated: Option<u64>, epoch: u64) {
        if let Some(mut cache) = self.shared() { return cache.record(key, request, entry, revalidated, epoch); }
        if revalidated.is_some() { self.stats.revalidations += 1 } else { self.stats.misses += 1 }
        // A late stream can finish after a clear and a new fetch. It must
        // neither install its old data nor evict the newer representation.
        let current = epoch >= self.epoch;
        if revalidated.is_some_and(|id| !self.entries.contains_key(&id)) {
            return;
        }
        // A range the server answered with nothing storable leaves what is stored alone.
        if entry.is_none() && revalidated.is_none() && byte_range(request).is_some() {
            return;
        }
        let mut replaced: Vec<u64> = revalidated.into_iter().collect();
        if let Some(ids) = self.by_url.get(without_query(&key.url)) {
            replaced.extend(ids.iter().copied().filter(|id| current || *id < epoch)
                .filter(|id| self.entries.get(id).is_some_and(|e| e.answers(key) && e.selects(request))));
        }
        let entry = entry.filter(|_| current);
        let invalidates = !replaced.is_empty() && entry.as_ref().is_none_or(|e| e.session_only);
        for id in replaced { self.remove(id); }
        if invalidates { self.flush_removals(); }
        if let Some(entry) = entry {
            self.insert(entry);
        }
    }

    /// The best dictionary for a request for `url` from a document of `partition` (RFC 9842
    /// §2.2): one that is fresh or may be served stale, the most recent among equals. A request
    /// without credentials is never offered what one with credentials fetched.
    pub(crate) fn dictionary(&mut self, partition: &StorageKey, url: &Url, destination: RequestDestination, credentialed: bool, now: i64) -> Option<Offer> {
        if let Some(mut cache) = self.shared() { return cache.dictionary(partition, url, destination, credentialed, now); }
        if self.dictionaries.is_empty() { return None; }
        let target = url.origin();
        let (_, id) = self.dictionaries.iter().filter_map(|id| {
            let e = &self.entries[id];
            let dictionary = e.dictionary.as_ref().filter(|d| d.partition == *partition && (credentialed || !e.key.credentialed))?;
            let usable = e.age(now) < e.lifetime.saturating_add(e.stale_window)
                && Url::parse(&e.key.url).is_ok_and(|from| from.origin().same_origin(&target));
            Some((dictionary.fits(url, destination).filter(|_| usable)?, *id))
        }).max()?;
        self.touch(id);
        let entry = &self.entries[&id];
        Some(entry.dictionary.as_ref()?.offer(&entry.stored))
    }

    /// Drops the responses stored from `origin` (`Clear-Site-Data: "cache"`).
    pub(crate) fn clear_origin(&mut self, origin: &Origin) {
        if let Some(mut cache) = self.shared() { return cache.clear_origin(origin); }
        if let Some(notify) = &self.on_clear { notify(Some(origin)); }
        self.advance_epoch();
        let from: Vec<u64> = self.entries.iter()
            .filter(|(_, e)| Url::parse(&e.key.url).is_ok_and(|url| url.origin().same_origin(origin)))
            .map(|(id, _)| *id).collect();
        for id in from { self.remove(id); }
        self.flush_removals();
    }

    /// Stops using any response from the site of `origin` as a dictionary, which can identify
    /// a user as a cookie can (RFC 9842 §9.3.1).
    pub(crate) fn clear_dictionaries(&mut self, origin: &Origin, suffixes: &PublicSuffixList) {
        if let Some(mut cache) = self.shared() { return cache.clear_dictionaries(origin, suffixes); }
        self.dictionaries.retain(|id| {
            let Some(entry) = self.entries.get_mut(id) else { return false };
            if Url::parse(&entry.key.url).is_ok_and(|url| url.origin().same_site_with(origin, suffixes)) {
                entry.dictionary = None;
            }
            entry.dictionary.is_some()
        });
    }

    /// Drops entry `id`, as when a `304` could not refresh it.
    pub(crate) fn evict(&mut self, id: u64) {
        if let Some(mut cache) = self.shared() { return cache.evict(id); }
        self.remove(id);
        self.flush_removals();
    }

    /// Drops every stored response for these URLs, whoever stored them.
    pub(crate) fn invalidate(&mut self, urls: &[String]) {
        if let Some(mut cache) = self.shared() { return cache.invalidate(urls); }
        self.advance_epoch();
        for url in urls {
            for id in self.by_url.get(without_query(url)).cloned().unwrap_or_default() {
                if self.entries.get(&id).is_some_and(|e| e.key.url == *url) {
                    self.remove(id);
                }
            }
        }
        self.flush_removals();
    }

    /// Return the version a delayed body may publish against. A clear or
    /// invalidation while the request was in flight still wins.
    pub(crate) fn after_write(&mut self, urls: &[String], entry: Option<Entry>, epoch: u64) -> Option<u64> {
        if let Some(mut cache) = self.shared() { return cache.after_write(urls, entry, epoch); }
        let current = epoch >= self.epoch;
        self.invalidate(urls);
        if let Some(entry) = entry.filter(|_| current) {
            self.insert(entry);
        }
        current.then_some(self.next_id)
    }

    fn insert(&mut self, mut entry: Entry) {
        if entry.bytes > self.max_bytes || self.max_entries == 0 {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        if let Some(db) = self.disk.as_ref().filter(|_| !entry.session_only && entry.blob.is_none() && entry.stored.status != 206) {
            let mut row = CacheRow::new(&entry);
            if let Some(writer) = &self.writer {
                writer.stage(id, row);
            } else {
                match db.write().and_then(|mut tx| {
                    let blob = row.put(&mut tx, id)?;
                    tx.commit(Durability::Relaxed)?;
                    Ok(blob)
                }) {
                    Ok(blob) => { entry.blob = Some(blob); storage::maintain(db); }
                    Err(e) => eprintln!("HTTP cache write skipped: {e}"),
                }
            }
        }
        self.tick += 1;
        entry.tick = self.tick;
        self.lru.insert(entry.tick, id);
        self.by_url.entry(without_query(&entry.key.url).to_owned()).or_default().push(id);
        self.bytes += entry.bytes;
        if entry.dictionary.is_some() { self.dictionaries.insert(id); }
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

    /// The profile's worker wrote these responses.
    fn saved(&mut self, rows: Vec<(u64, BlobId)>) {
        for (id, blob) in rows {
            if let Some(entry) = self.entries.get_mut(&id) { entry.blob = Some(blob); }
        }
        self.shed_bodies();
    }

    /// Lets go of the least recently used bodies that disk has too, down to `resident_bytes`.
    /// O(entries), after disk work only.
    fn shed_bodies(&mut self) {
        if self.resident_bytes == usize::MAX { return; }
        let on_disk = |e: &Entry| e.blob.is_some() && e.cold.is_none() && e.dictionary.is_none() && !e.stored.body.is_empty();
        let mut held: usize = self.entries.values().filter(|e| on_disk(e)).map(|e| e.stored.body.len()).sum();
        for id in self.lru.values() {
            if held <= self.resident_bytes { break; }
            let Some(entry) = self.entries.get_mut(id).filter(|e| on_disk(e)) else { continue };
            let len = entry.stored.body.len();
            entry.cold = Some(Arc::new(ColdBody { len, verified: OnceLock::new() }));
            entry.stored.body = Arc::default();
            held -= len;
        }
    }

    // Explicit invalidations wait for earlier removals, including those
    // of rows that have already aged out of memory.
    fn flush_removals(&self) {
        if let (Some(db), Some(writer)) = (&self.disk, &self.writer) {
            if let Err(e) = writer.flush(db, Drain::Removals) { eprintln!("HTTP cache eviction failed: {e}"); }
        }
    }

    fn remove(&mut self, id: u64) {
        let Some(entry) = self.entries.remove(&id) else { return };
        if entry.dictionary.is_some() { self.dictionaries.remove(&id); }
        if let Some(db) = self.disk.as_ref().filter(|_| !entry.session_only) {
            if let Some(writer) = self.writer.as_ref().filter(|_| entry.stored.status != 206) {
                writer.retire(id);
            } else if let Some(blob) = entry.blob {
                if let Err(e) = forget(db, &index_key(id), Some(blob)) { eprintln!("HTTP cache eviction failed: {e}"); }
            }
        }
        self.lru.remove(&entry.tick);
        self.bytes -= entry.bytes;
        let bucket = without_query(&entry.key.url);
        if let Some(ids) = self.by_url.get_mut(bucket) {
            ids.retain(|other| *other != id);
            if ids.is_empty() {
                self.by_url.remove(bucket);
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
        res.headers = fields.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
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
        CacheKey { url: url.without_fragment(), partition: StorageKey::from(&url.origin()), credentials: CredentialsMode::Include, credentialed: true }
    }

    fn entry(key: &CacheKey, fields: &[(&str, &str)], size: usize, at: i64) -> Option<Entry> {
        let wire = RawHttpRequest {
            method: "GET".into(), url: Url::parse(&key.url).unwrap(), headers: vec![], body: vec![],
        };
        let mut res = response(200, fields, b"");
        res.body.resize(size, 0);
        Entry::new(key, &[], &wire, &res, || Arc::from(res.body.as_slice()), false, at, at)
    }

    /// `MAKEPAD_HTTP_CACHE_BENCH=1`: a launch's reopen of an encrypted profile
    /// whose index is full (512 responses with typical headers).
    #[test]
    fn full_index_reopen_timings() -> paged::Result<()> {
        if std::env::var_os("MAKEPAD_HTTP_CACHE_BENCH").is_none() {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!("makepad-http-cache-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let _key = paged::enable_encryption(&root, [0x42; 32])?;
        {
            let profile = storage::profile(&root)?;
            let network = ProfileNetwork::attach(&Arc::new(SharedCookieJar::in_memory()), &profile, true)?;
            let mut cache = network.cache.lock().unwrap();
            for i in 0..DEFAULT_CACHE_MAX_ENTRIES {
                let k = key(&format!("static/chunk-{i:04}.{:016x}.js?v={i}", (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
                let etag = format!("\"{:032x}\"", i as u128 * 0x2545_f491_4f6c_dd1d);
                let length = (4096 + i * 37).to_string();
                let fields = [
                    ("Cache-Control", "public, max-age=31536000, immutable"), ("Content-Type", "application/javascript; charset=utf-8"),
                    ("ETag", &etag), ("Last-Modified", "Tue, 15 Dec 2026 08:00:00 GMT"), ("Vary", "Accept-Encoding, Origin"),
                    ("Content-Length", &length), ("Access-Control-Allow-Origin", "*"), ("Timing-Allow-Origin", "*"),
                    ("Server", "edge"), ("X-Content-Type-Options", "nosniff"),
                ];
                cache.record(&k, &[], entry(&k, &fields, 4096 + i * 37, now_secs()), None, 0);
            }
            drop(cache);
            network.flush_cache()?;
        }
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;
        for round in 0..3 {
            // the rows alone (pages read and decrypted), then the whole index, each from a cold profile
            let start = std::time::Instant::now();
            let profile = storage::profile(&root)?;
            let db = storage::database(&profile, b"http-cache", b"responses-v1")?;
            let view = db.snapshot()?;
            let mut cursor = view.scan(Included(b"e"), Excluded(b"f"), Direction::Next)?;
            let mut rows = 0;
            while cursor.next_row(&view)?.is_some() { rows += 1; }
            let scanned = start.elapsed();
            drop((cursor, view, db, profile));
            let start = std::time::Instant::now();
            let profile = storage::profile(&root)?;
            let opened = start.elapsed();
            let cache = HttpCache::open(&profile)?;
            let indexed = start.elapsed() - opened;
            assert_eq!((rows, cache.stats().entries), (DEFAULT_CACHE_MAX_ENTRIES, DEFAULT_CACHE_MAX_ENTRIES));
            eprintln!("HTTP cache reopen {round}: profile {:.2} ms, index of {rows} {:.2} ms (a cold profile and its rows alone {:.2} ms)",
                ms(opened), ms(indexed), ms(scanned));
        }
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn failed_batch_retries_live_rows_and_a_fresh_client_can_clear_the_profile() -> paged::Result<()> {
        let fs = Arc::new(paged::FaultInjectingFs::new());
        let profile = paged::Profile::open(fs.clone())?;
        let jar = Arc::new(SharedCookieJar::in_memory());
        let network = ProfileNetwork::attach(&jar, &profile, false)?;
        let (wake, _work) = std::sync::mpsc::sync_channel(1);
        network.defer_cache_writes(wake);
        {
            let mut cache = network.cache.lock().unwrap();
            for (name, size) in [("a", 512), ("b", 1024), ("gone", 256)] {
                let k = key(name);
                cache.record(&k, &[], entry(&k, &[("Cache-Control", "max-age=600")], size, now_secs()), None, 0);
            }
        }
        fs.inject(paged::Op::Write, "", 0, paged::Fault::NoSpace);
        assert!(network.flush_cache().is_err());
        network.cache.lock().unwrap().invalidate(&[key("gone").url]);
        network.flush_cache()?;
        drop(network);
        let reopened = ProfileNetwork::attach(&jar, &profile, false)?;
        assert_eq!(reopened.cache.lock().unwrap().stats().entries, 2);
        let client = || SharedFetchClient::with_cookies_and_profile(MockTransport::default(), NetLimits::default(), jar.clone(), ClientProfile::default());
        let a = client();
        let get = || FetchRequest::get(Url::parse(&key("a").url).unwrap());
        assert_eq!(a.fetch(get()).unwrap().body.len(), 512);
        let b = client();
        b.clear_cache();
        assert!(a.fetch(get()).is_err());
        assert!(b.fetch(get()).is_err());
        assert_eq!(reopened.cache.lock().unwrap().stats().entries, 0);
        Ok(())
    }

    #[test]
    fn delayed_stream_only_retires_its_old_variant_after_an_invalidation() {
        let cache = Arc::new(Mutex::new(HttpCache::default()));
        let k = key("stream");
        let fields = [("Cache-Control", "max-age=600")];
        let begin = || {
            let mut c = cache.lock().unwrap();
            let version = c.next_id;
            c.record(&k, &[], entry(&k, &fields, 5, 0), None, version);
            let (_, epoch) = c.lookup(&k, &vec![], 0, CacheMode::Reload);
            StreamCacheWrite::new(cache.clone(), entry(&k, &fields, 0, 0).unwrap(), Vec::new(), epoch)
        };
        drop(begin());
        assert_eq!(cache.lock().unwrap().stats().entries, 1, "an abort leaves the previous complete representation");
        begin().complete(None);
        assert_eq!(cache.lock().unwrap().stats().entries, 0, "a completed oversized response retires it");
        let old = begin();
        cache.lock().unwrap().invalidate(&[key("metrics").url]);
        old.complete(Some(b"replaced"));
        assert_eq!(cache.lock().unwrap().stats().entries, 0, "the old version cannot survive a successful reload");
        let old = begin();
        cache.lock().unwrap().clear();
        begin().complete(Some(b"new"));
        old.complete(Some(b"old"));
        let Lookup::Fresh(hit) = cache.lock().unwrap().lookup(&k, &vec![], 0, CacheMode::Default).0 else { panic!("miss") };
        assert_eq!(&*hit.body, b"new");
    }

    #[test]
    fn deferred_cache_serves_during_a_blocked_write_and_never_resurrects_a_cleared_row() -> paged::Result<()> {
        use std::{sync::mpsc, thread, time::Duration};
        let profile = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
        let jar = Arc::new(SharedCookieJar::in_memory());
        let network = ProfileNetwork::attach(&jar, &profile, false)?;
        let db = network.cache.lock().unwrap().disk.clone().unwrap();
        let (wake, work) = mpsc::sync_channel(1);
        network.defer_cache_writes(wake);
        let gate = db.write()?;
        let (done, ready) = mpsc::channel();
        thread::scope(|s| {
            let network = &network;
            s.spawn(move || {
                let mut cache = network.cache.lock().unwrap();
                for name in ["kept", "removed", "alias"] {
                    let k = key(name);
                    let e = entry(&k, &[("Cache-Control", "public, max-age=60")], 512, 1);
                    cache.record(&k, &[], e, None, 0);
                    assert!(matches!(cache.lookup(&k, &vec![], 2, CacheMode::Default).0, Lookup::Fresh(_)));
                }
                cache.invalidate(&[key("removed").url]);
                done.send(()).unwrap();
            });
            let result = ready.recv_timeout(Duration::from_millis(500));
            drop(gate);
            result.expect("network delivery must not wait for the storage writer");
        });
        assert_eq!(work.try_iter().count(), 1);
        assert_eq!(db.snapshot()?.live_blob_count()?, 0);
        network.flush_cache()?;
        assert_eq!(db.snapshot()?.live_blob_count()?, 1);
        drop((db, network));
        let network = ProfileNetwork::attach(&jar, &profile, false)?;
        let db = network.cache.lock().unwrap().disk.clone().unwrap();
        let (wake, _work) = mpsc::sync_channel(1);
        network.defer_cache_writes(wake);
        let mut cache = network.cache.lock().unwrap();
        assert_eq!(cache.stats().entries, 2);
        for name in ["kept", "alias"] {
            assert!(matches!(cache.lookup(&key(name), &vec![], 3, CacheMode::Default).0, Lookup::Fresh(_)));
        }
        drop(cache);
        let gate = db.write()?;
        let (done, ready) = mpsc::channel();
        thread::scope(|s| {
            let network = &network;
            s.spawn(move || {
                let mut cache = network.cache.lock().unwrap();
                let k = key("kept");
                for size in [256, 512] {
                    let e = entry(&k, &[("Cache-Control", "public, max-age=60")], size, 4);
                    cache.record(&k, &[], e, None, 0);
                    let Lookup::Fresh(stored) = cache.lookup(&k, &vec![], 5, CacheMode::Default).0 else { panic!("replacement miss") };
                    assert_eq!(stored.body.len(), size);
                }
                done.send(()).unwrap();
            });
            let result = ready.recv_timeout(Duration::from_millis(500));
            drop(gate);
            result.expect("replacing a disk-backed response should not wait for storage");
        });
        network.flush_cache()?;
        let mut cache = network.cache.lock().unwrap();
        cache.invalidate(&[key("alias").url]);
        assert_eq!(db.snapshot()?.live_blob_count()?, 1, "another entry uses this blob");
        let later = key("later");
        let e = entry(&later, &[("Cache-Control", "max-age=60")], 256, 1);
        let epoch = cache.epoch;
        cache.record(&later, &[], e, None, epoch);
        let kept = key("kept");
        let replacement = entry(&kept, &[("Cache-Control", "max-age=60")], 128, 5);
        cache.record(&kept, &[], replacement, None, epoch);
        cache.clear();
        assert_eq!(db.snapshot()?.live_blob_count()?, 0, "clear drains older replacements as well");
        drop(cache);
        network.flush_cache()?;
        assert_eq!(db.snapshot()?.live_blob_count()?, 0);
        drop((db, network));
        assert_eq!(HttpCache::open(&profile)?.stats().entries, 0);
        Ok(())
    }

    #[test]
    fn persistent_cache_isolates_login_logout_account_switch_and_sessions() -> paged::Result<()> {
        let fs = Arc::new(paged::FaultInjectingFs::new());
        let profile = paged::Profile::open(fs)?;
        let url = Url::parse("https://accounts.test/inbox").unwrap();
        let jar = Arc::new(SharedCookieJar::in_memory());
        let binding = ProfileNetwork::attach(&jar, &profile, false)?;
        let mut transport = MockTransport::default();
        transport.insert("GET", &url, response(200, &[("Cache-Control", "max-age=600")], b"private"));
        let client = SharedFetchClient::with_cookies_and_profile(transport, NetLimits::default(), jar.clone(), ClientProfile::default());
        let login = |value: &str| {
            assert!(jar.lock().unwrap().set_cookie(&url, &format!("sid={value}; Secure")));
        };
        login("alice");
        assert_eq!(client.fetch(FetchRequest::get(url.clone())).unwrap().body, b"private");
        assert_eq!(client.fetch(FetchRequest::get(url.clone())).unwrap().body, b"private");
        assert_eq!(client.transport.requests().len(), 1, "same session reuses the RAM response");
        login("bob");
        let probe = || client.fetch_with_cache_mode_detailed(FetchRequest::get(url.clone()),
            FetchMetadata::default_for(&FetchRequest::get(url.clone())), CacheMode::OnlyIfCached);
        assert!(matches!(probe(), Err(NetError::InvalidHttp("only-if-cached: no stored response"))), "switching accounts must miss");
        jar.lock().unwrap().clear();
        assert!(matches!(probe(), Err(NetError::InvalidHttp("only-if-cached: no stored response"))), "logout must miss");
        for auth in ["Basic alice", "Basic bob"] {
            let req = with_header(&url, "Authorization", auth);
            client.fetch(req).unwrap();
        }
        assert_eq!(client.transport.requests().len(), 3);
        assert_eq!(binding.cache.lock().unwrap().disk.as_ref().unwrap().snapshot()?.live_blob_count()?, 0);
        drop((client, binding));
        let next = Arc::new(SharedCookieJar::in_memory());
        let _binding = ProfileNetwork::attach(&next, &profile, false)?;
        assert!(next.lock().unwrap().set_cookie(&url, "sid=alice; Secure"));
        let new_client = SharedFetchClient::with_cookies_and_profile(MockTransport::default(), NetLimits::default(), next, ClientProfile::default());
        assert!(new_client.fetch(FetchRequest::get(url.clone())).is_err(), "a reused token cannot select an old session");
        assert!(new_client.fetch(with_header(&url, "Authorization", "Basic alice")).is_err());
        Ok(())
    }

    #[test]
    fn cold_hits_share_verification_and_reselect_after_a_concurrent_invalidation() -> paged::Result<()> {
        let owner = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
        let [a, b, empty] = ["first", "second", "empty"].map(key);
        let mut cache = HttpCache::open(&owner)?;
        let fields = [("Cache-Control", "max-age=300")];
        for (k, len) in [(&a, 512), (&b, 512), (&empty, 0)] {
            cache.record(k, &[], entry(k, &fields, len, 1), None, 0);
        }
        drop(cache);
        let cache = Mutex::new(HttpCache::open(&owner)?);
        let request = vec![("Range".into(), "bytes=32-47".into())];
        let probe = |k| cache.lock().unwrap().probe(k, &request, 2, CacheMode::Default);
        let Err(first) = probe(&a) else { panic!("expected deferred read") };
        let Err(second) = probe(&b) else { panic!("expected deferred read") };
        assert!(Arc::ptr_eq(&first.body, &second.body));
        // A different fetch can clear a variant or read an unrelated entry
        // while the first worker holds its read ticket.
        cache.lock().unwrap().invalidate(&[a.url.clone()]);
        let Lookup::Fresh(range) = lookup(|| probe(&b)).0 else { panic!("lost range") };
        assert_eq!((range.status, range.body.len()), (206, 16));
        assert_eq!(first.body.verified.get().unwrap().as_ref().unwrap().len(), 512);
        assert!(matches!(probe(&a), Ok((Lookup::Miss, _))));
        let mut cache = cache.into_inner().unwrap();
        for _ in 0..2 {
            assert!(matches!(cache.lookup(&empty, &vec![], 3, CacheMode::Default).0, Lookup::Fresh(hit) if hit.body.is_empty()));
        }
        assert!(cache.entries.values().all(|e| e.cold.is_none()));
        Ok(())
    }

    #[test]
    fn a_memory_limit_sheds_bodies_and_keeps_every_response() -> paged::Result<()> {
        let owner = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
        let keys = ["first", "second", "third"].map(key);
        let mut cache = HttpCache::open(&owner)?;
        cache.resident_bytes = 1000;
        let (wake, _woken) = std::sync::mpsc::sync_channel(1);
        cache.writer = Some(Writeback { pending: Arc::default(), wake });
        for k in &keys { cache.record(k, &[], entry(k, &[("Cache-Control", "max-age=300")], 512, 1), None, 0); }
        let held = |cache: &HttpCache| cache.entries.values().map(|e| e.stored.body.len()).sum::<usize>();
        assert_eq!(held(&cache), 3 * 512, "nothing goes before it is on disk");
        let saved = cache.writer.clone().unwrap().flush(cache.disk.as_ref().unwrap(), Drain::All)?;
        assert_eq!(saved.len(), 3);
        cache.saved(saved);
        assert_eq!(held(&cache), 512);
        for k in keys.iter().chain(&keys) {
            let Lookup::Fresh(hit) = cache.lookup(k, &vec![], 2, CacheMode::Default).0 else { panic!("lost {}", k.url) };
            assert_eq!(hit.body.len(), 512);
            assert_eq!((held(&cache), cache.stats().entries), (512, 3));
        }
        assert_eq!(cache.stats().hits, 6);
        Ok(())
    }

    #[test]
    fn persistent_cache_recovers_vary_partitions_and_discards_only_bad_sidecars() -> paged::Result<()> {
        let profile = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
        let mut cache = HttpCache::open(&profile)?;
        let [a, b] = ["first", "second"].map(key);
        let request = vec![("Accept-Language".into(), "nl".into())];
        for (k, body) in [(&a, "one"), (&b, "two")] {
            let wire = RawHttpRequest { method: "GET".into(), url: Url::parse(&k.url).unwrap(), headers: request.clone(), body: Vec::new() };
            let res = response(200, &[("Cache-Control", "max-age=300"), ("Vary", "Accept-Language")], body.as_bytes());
            let e = Entry::new(k, &request, &wire, &res, || Arc::from(res.body.as_slice()), false, 1, 1);
            cache.record(k, &request, e, None, 0);
        }
        let db = cache.disk.as_ref().unwrap();
        assert_eq!(db.snapshot()?.live_blob_count()?, 2);
        let origin = paged::Profile::origin_path(b"http-cache");
        let file = format!("{origin}/b/{}_{}", paged::base32(&db.uuid()[..10]), paged::base32(&cache.entries[&0].blob.unwrap()[..16]));
        profile.storage().open_page_file(&file, false)?.write_all_at(b"bad", 0)?;
        let mut tx = db.write()?;
        tx.put(&index_key(9), b"malformed")?;
        tx.put(&index_key(10), &cache.entries[&1].blob.unwrap())?;
        tx.commit(Durability::Relaxed)?;
        drop(cache);
        let mut cache = HttpCache::open(&profile)?;
        assert_eq!(cache.stats().entries, 2, "malformed metadata discarded");
        assert!(matches!(cache.lookup(&a, &request, 2, CacheMode::Default).0, Lookup::Miss));
        assert_eq!(cache.stats().entries, 1);
        assert!(matches!(cache.lookup(&b, &vec![], 2, CacheMode::Default).0, Lookup::Miss));
        let other = Url::parse("https://other.test/").unwrap().origin();
        let partition = CacheKey { partition: StorageKey::from(&other), ..b.clone() };
        assert!(matches!(cache.lookup(&partition, &request, 2, CacheMode::Default).0, Lookup::Miss));
        let partition = CacheKey { partition: StorageKey::from_origins(&other, b.partition.origin()).unwrap(), ..b.clone() };
        assert!(matches!(cache.lookup(&partition, &request, 2, CacheMode::Default).0, Lookup::Miss));
        let Lookup::Fresh(hit) = cache.lookup(&b, &request, 2, CacheMode::Default).0 else { panic!("lost sibling") };
        assert_eq!(&*hit.body, b"two");
        cache.clear();
        drop(cache);
        assert_eq!(HttpCache::open(&profile)?.stats().entries, 0);
        Ok(())
    }

    #[test]
    fn network_context_reuses_profile_cache_and_upgrades_before_dispatch() -> paged::Result<()> {
        let profile = paged::Profile::open(Arc::new(paged::FaultInjectingFs::new()))?;
        let url = Url::parse("https://site.test/page").unwrap();
        for first in [true, false] {
            let cookies = Arc::new(SharedCookieJar::in_memory());
            let binding = ProfileNetwork::attach(&cookies, &profile, false)?;
            let mut transport = MockTransport::default();
            if first {
                transport.insert("GET", &url, response(200, &[("Cache-Control", "max-age=600")], b"public"));
                binding.hsts.observe(&url, &vec![("Strict-Transport-Security".into(), "max-age=600".into())], now_secs())?;
            }
            let client = SharedFetchClient::with_cookies_and_profile(transport, NetLimits::default(), cookies, ClientProfile::default());
            if first { client.clear_cache(); }
            assert_eq!(client.fetch(FetchRequest::get(url.clone())).unwrap().body, b"public");
            assert_eq!(client.transport.requests().len(), usize::from(first));
            let http = Url::parse("http://site.test/page").unwrap();
            let upgrade = client.network().enter(|| PageSocketTransport(H2Profile::Safari)
                .round_trip_stream(StreamRequest::new("GET", http), CancelToken::new())).unwrap();
            assert_eq!(upgrade.head.status, 307);
            assert_eq!(single(&upgrade.head.headers, "location").unwrap(), Some("https://site.test/page"));
        }
        Ok(())
    }

    #[test]
    fn same_origin_frames_reuse_only_their_top_level_sites_cache() {
        let url = Url::parse("https://frame.test/item").unwrap();
        let mut client = FetchClient::new(MockTransport::default());
        client.transport.insert("GET", &url, response(200, &[("Cache-Control", "max-age=600")], b"body"));
        for (page, requests) in [("https://frame.test/", 1), ("https://first.example/", 2),
            ("https://cdn.first.example/", 2), ("http://first.example/", 3), ("https://frame.test/", 3)] {
            let req = FetchRequest::cors(url.clone(), url.origin());
            let top = Url::parse(page).unwrap().origin();
            crate::fetch::with_top_level_site(Some(top), || client.fetch(req)).unwrap();
            assert_eq!(sent(&client), requests, "{page}");
        }
    }

    #[test]
    fn writes_only_seed_get_with_explicit_freshness_and_matching_content_location() {
        let url = Url::parse("https://cache.test/a/item").unwrap();
        let fresh = ("Cache-Control", "private, max-age=600");
        let here = ("Content-Location", "./item");
        for (method, fields, stored) in [
            ("POST", vec![fresh, here], true),
            ("PATCH", vec![fresh, here], true),
            ("PUT", vec![fresh, here], false),
            ("POST", vec![fresh], false),
            ("POST", vec![fresh, ("Content-Location", "/elsewhere")], false),
            ("PATCH", vec![fresh, here, here], false),
            ("PATCH", vec![here, ("Last-Modified", "Sun, 06 Nov 1994 08:49:37 GMT")], false),
            ("PATCH", vec![here, ("Cache-Control", "no-store, max-age=600")], false),
        ] {
            let mut client = FetchClient::new(MockTransport::default());
            client.transport.insert("GET", &url, response(200, &[fresh], b"old"));
            client.transport.insert(method, &url, response(200, &fields, b"new"));
            let get = FetchRequest::get(url.clone());
            client.fetch(get.clone()).unwrap();
            let write = FetchRequest { method: method.into(), ..get.clone() };
            assert_eq!(client.fetch(write).unwrap().body, b"new");
            client.transport.insert("GET", &url, response(200, &[], b"get"));
            let expected = if stored { b"new" } else { b"get" };
            assert_eq!(client.fetch(get).unwrap().body, expected, "{method} {fields:?}");
            assert_eq!(sent(&client), if stored { 2 } else { 3 });
        }
    }

    #[test]
    fn immutable_overrides_legacy_pragma_only() {
        for (control, cached) in [
            ("max-age=600, Immutable", true),
            ("max-age=600, public", false),
            ("max-age=600, immutable, no-cache", false),
            ("max-age=600, immutable, no-store", false),
        ] {
            let fields = [("Pragma", "no-cache"), ("Cache-Control", control)];
            assert_eq!(entry(&key("asset"), &fields, 1, 0).is_some(), cached, "{control}");
        }
    }

    #[test]
    fn one_byte_range_is_cut_from_a_stored_response() {
        let [whole, part] = ["whole", "part"].map(|p| Url::parse(&format!("https://range.test/{p}")).unwrap());
        let mut client = FetchClient::new(MockTransport::default());
        let fresh = ("Cache-Control", "max-age=3600");
        client.transport.insert("GET", &whole, response(200, &[fresh], b"0123456789"));
        client.transport.insert("GET", &part, response(206, &[fresh, ("Content-Range", "bytes 0-1/10")], b"01"));
        client.fetch(FetchRequest::get(whole.clone())).unwrap();
        let cut = client.fetch(with_header(&whole, "Range", "bytes=2-4")).unwrap();
        assert_eq!((cut.status, cut.body.as_slice(), sent(&client)), (206, &b"234"[..], 1));
        // A stored part never answers a request for the whole.
        client.fetch(with_header(&part, "Range", "bytes=0-1")).unwrap();
        client.fetch(FetchRequest::get(part.clone())).unwrap();
        assert_eq!(sent(&client), 3);
    }

    #[test]
    fn only_a_matching_strong_validator_completes_a_prefix() {
        let url = Url::parse("https://range.test/file").unwrap();
        let fresh = ("Cache-Control", "max-age=600");
        let tag = ("ETag", "\"same\"");
        let mut client = FetchClient::new(MockTransport::default());
        let part = response(206, &[fresh, tag, ("Content-Type", "text/plain"), ("Content-Range", "bytes 0-2/6")], b"abc");
        client.transport.insert("GET", &url, part);
        client.fetch(with_header(&url, "Range", "bytes=0-2")).unwrap();
        let tail = response(206, &[tag, ("Content-Range", "bytes 3-5/6")], b"def");
        client.transport.insert("GET", &url, tail);
        for _ in 0..2 {
            let full = client.fetch(FetchRequest::get(url.clone())).unwrap();
            assert_eq!(full.status, 200);
            assert_eq!(full.body, b"abcdef");
            assert_eq!(full.header("content-range"), None);
            assert_eq!(full.header("content-length"), Some("6"));
            assert_eq!(full.content_type(), Some("text/plain"));
        }
        let requests = client.transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(single(&requests[1].headers, "range").unwrap(), Some("bytes=3-"));
        assert_eq!(single(&requests[1].headers, "if-range").unwrap(), Some(tag.1));

        let prefix = Stored { status: 206, status_text: None, body: Arc::from(&b"abc"[..]), decoded: false,
            headers: response(206, &[tag, ("Content-Range", "bytes 0-2/6")], b"").headers };
        for (validator, span) in [("W/\"same\"", "3-5/6"), ("\"other\"", "3-5/6"), (tag.1, "2-4/6"), (tag.1, "3-5/7")] {
            let tail = response(206, &[("ETag", validator), ("Content-Range", &format!("bytes {span}"))], b"def");
            assert!(prefix.clone().complete(tail).is_none());
        }
    }

    #[test]
    fn no_vary_search_lets_one_response_answer_equivalent_queries() {
        let mut cache = HttpCache::default();
        let fields = [("Cache-Control", "max-age=60"), ("No-Vary-Search", "params=(\"utm\"), key-order")];
        let stored = key("p?utm=1&b=2&a=1");
        cache.record(&stored, &[], entry(&stored, &fields, 1, 0), None, 0);
        let mut hit = |path: &str| matches!(cache.lookup(&key(path), &Headers::new(), 1, CacheMode::Default).0, Lookup::Fresh(_));
        assert!(hit("p?a=1&b=2&utm=9"));
        assert!(!hit("p?a=1&b=3"));
        assert!(!hit("q?a=1&b=2"));
        // Invalidation names one URL, not everything that URL's response could answer.
        cache.invalidate(&[key("p?a=1&b=2").url]);
        assert_eq!(cache.stats().entries, 1);
        cache.invalidate(&[stored.url]);
        assert_eq!(cache.stats().entries, 0);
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
    fn streamed_cache_obeys_status_and_invalidates_writes_before_eof() {
        let url = Url::parse("https://cache.test/data").unwrap();
        let get = || FetchRequest::get(url.clone());
        let fresh = ("Cache-Control", "max-age=600");
        let mut mock = MockTransport::default();
        mock.insert("GET", &url, response(203, &[fresh], b""));
        mock.insert("PATCH", &url, response(200, &[fresh, ("Content-Location", "/data")], b""));
        let client = SharedFetchClient::new(mock, NetLimits::default());
        let head = |req: FetchRequest| {
            let meta = FetchMetadata::default_for(&req);
            client.fetch_stream_head(req, meta, CacheMode::Default, &|_| true).unwrap().1.unwrap()
        };
        let cached = || client.fetch_with_cache_mode_detailed(get(), FetchMetadata::default_for(&get()), CacheMode::OnlyIfCached);
        let first = head(get());
        assert!(cached().is_err());
        first.complete(Some(b"original"));
        let hit = cached().unwrap().response;
        assert_eq!(hit.status, 203);
        assert_eq!(hit.body, b"original");
        let mut edit = get();
        edit.method = "PATCH".into();
        let update = head(edit.clone());
        assert!(cached().is_err(), "the old representation is already invalid");
        update.complete(Some(b"new"));
        assert_eq!(cached().unwrap().response.body, b"new");
        let delayed = head(edit);
        client.clear_cache();
        delayed.complete(Some(b"late"));
        assert!(cached().is_err());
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
        assert!(matches!(cache.lookup(&k, &vec![], 1005, CacheMode::Default).0, Lookup::Fresh(_)), "age 25 < 30");
        assert!(matches!(cache.lookup(&k, &vec![], 1010, CacheMode::Default).0, Lookup::Stale { .. }), "age 30 is stale, kept for its ETag");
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
        assert!(matches!(cache.lookup(&a, &vec![], 1, CacheMode::Default).0, Lookup::Fresh(_)), "using a makes b the oldest");
        cache.record(&c, &[], entry(&c, &fresh, 1000, 0), None, 0);
        assert!(matches!(cache.lookup(&b, &vec![], 1, CacheMode::Default).0, Lookup::Miss), "b was least recently used");
        assert!(matches!(cache.lookup(&a, &vec![], 1, CacheMode::Default).0, Lookup::Fresh(_)));
        assert!(matches!(cache.lookup(&c, &vec![], 1, CacheMode::Default).0, Lookup::Fresh(_)));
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
        assert!(matches!(capped.lookup(&a, &vec![], 1, CacheMode::Default).0, Lookup::Miss), "the entry budget evicts the oldest");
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
        let stored = |fields: &[(&str, &str)]| Stored { status: 200, status_text: None, headers: response(200, fields, b"").headers, body: Arc::from(&b"x"[..]), decoded: false };
        let update = [("ETag", "\"w\""), ("Connection", "X-New"), ("X-New", "1"), ("Upgrade", "h2c"), ("X-Fresh", "1")];
        let merged = merge_304(&mut stored(&[("ETag", "W/\"w\"")]), response(304, &update, b"")).unwrap();
        assert_eq!(values(&merged.headers, "etag").collect::<Vec<_>>(), ["W/\"w\""], "a 304 never makes a weak ETag strong");
        let has = ["connection", "x-new", "upgrade", "x-fresh"].map(|n| values(&merged.headers, n).next().is_some());
        assert_eq!(has, [false, false, false, true], "a 304's hop-by-hop fields are not merged");
        let mut modified = stored(&[("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT")]);
        let other = response(304, &[("Last-Modified", "Thu, 22 Oct 2015 07:28:00 GMT")], b"");
        assert!(merge_304(&mut modified, other).is_err(), "a 304 with another Last-Modified does not match");
        let merged = merge_304(&mut modified, response(304, &[("ETag", "\"new\"")], b"")).unwrap();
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
        assert!(matches!(cache.lookup(&k, &vec![], 0, CacheMode::Default).0, Lookup::Stale { .. }), "a malformed Expires is stale");
        // The largest Age counts, and a fresh replay reports its current age.
        let k = key("aged.js");
        cache.record(&k, &[], entry(&k, &[("Cache-Control", "max-age=600"), ("Age", "120, 60"), ("Age", "30")], 1, 1000), None, 0);
        let (Lookup::Fresh(hit), _) = cache.lookup(&k, &vec![], 1010, CacheMode::Default) else { panic!("aged.js is fresh") };
        assert_eq!(values(&hit.headers, "age").collect::<Vec<_>>(), ["130"], "Age: 120 + 10 s stored");

        // Concurrency: an answer looked up before clear() or invalidate() is not stored, and a
        // late 304 leaves the entry a concurrent fetch stored in its place.
        let mut cache = HttpCache::default();
        let k = key("race.js");
        let (fresh, tagged) = ([("Cache-Control", "max-age=600")], [("Cache-Control", "no-cache"), ("ETag", "\"r\"")]);
        let (_, epoch) = cache.lookup(&k, &vec![], 0, CacheMode::Default);
        cache.clear();
        cache.record(&k, &[], entry(&k, &fresh, 1, 0), None, epoch);
        let (_, epoch) = cache.lookup(&k, &vec![], 0, CacheMode::Default);
        let before_invalidation = epoch;
        cache.invalidate(&["https://lru.test/other".into()]);
        cache.record(&k, &[], entry(&k, &fresh, 1, 0), None, epoch);
        assert_eq!(cache.stats().entries, 0, "clear() and invalidate() during the request win");
        let (_, epoch) = cache.lookup(&k, &vec![], 0, CacheMode::Default);
        cache.record(&k, &[], entry(&k, &tagged, 1, 0), None, epoch);
        let (Lookup::Stale { id, .. }, epoch) = cache.lookup(&k, &vec![], 0, CacheMode::Default) else { panic!("race.js is stale") };
        cache.record(&k, &[], entry(&k, &fresh, 2, 0), None, epoch);
        cache.record(&k, &[], entry(&k, &tagged, 1, 0), Some(id), epoch);
        cache.record(&k, &[], entry(&k, &tagged, 1, 0), None, before_invalidation);
        assert!(matches!(cache.lookup(&k, &vec![], 0, CacheMode::Default).0, Lookup::Fresh(s) if s.body.len() == 2), "the concurrent 200 stays");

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

    #[test]
    fn stale_replay_and_revalidation_keep_separate_response_heads() {
        let mut cache = HttpCache::default();
        let k = key("stale.js");
        let fields = [("Cache-Control", "max-age=5, stale-while-revalidate=60"), ("Age", "2"), ("ETag", "\"v1\"")];
        let mut entry = entry(&k, &fields, 8, 1000).unwrap();
        entry.stored.status_text = Some("Cached".into());
        cache.record(&k, &[], Some(entry), None, 0);
        let read = |cache: &mut HttpCache, at| {
            let Lookup::Revalidate { stored, age, .. } = cache.lookup(&k, &vec![], at, CacheMode::Default).0
                else { panic!("expected stale-while-revalidate") };
            (stored, age)
        };
        let (stored, age) = read(&mut cache, 1010);
        let hit = stored.with_age(age).take_response();
        assert_eq!(values(&hit.headers, "age").collect::<Vec<_>>(), ["12"]);
        assert_eq!(hit.status_text.as_deref(), Some("Cached"));
        let (mut saved, age) = read(&mut cache, 1015);
        assert_eq!(age, 17);
        assert_eq!(single(&saved.headers, "age").unwrap(), Some("2"));
        let merged = merge_304(&mut saved, response(304, &[("ETag", "\"v1\"")], b"")).unwrap();
        assert_eq!(single(&merged.headers, "age").unwrap(), None);
        assert_eq!(single(&merged.headers, "etag").unwrap(), Some("\"v1\""));
        assert_eq!(merged.status_text, hit.status_text);
        assert_eq!(merged.body, hit.body);
        assert_eq!(&*saved.body, hit.body.as_slice());
    }

    #[test]
    fn stale_while_revalidate_answers_at_once_and_refreshes_afterwards() {
        let url = Url::parse("https://swr.test/a.js").unwrap();
        let mut transport = MockTransport::default();
        transport.insert("GET", &url, response(200, &[("Cache-Control", "max-age=0, stale-while-revalidate=60")], b"v1"));
        let client = SharedFetchClient::new(transport, NetLimits::default());
        let get = || {
            let request = FetchRequest::get(url.clone());
            let meta = FetchMetadata::default_for(&request);
            client.fetch_with_meta_detailed(request, meta).unwrap().response.body
        };
        let sent = || client.transport.requests().len();
        assert_eq!((get(), sent()), (b"v1".to_vec(), 1));
        assert_eq!((get(), sent()), (b"v1".to_vec(), 1), "stale, answered from the cache");
        client.revalidate_stale();
        assert_eq!(sent(), 2);
        client.revalidate_stale();
        assert_eq!(sent(), 2, "one revalidation for one stale answer");
    }
}
