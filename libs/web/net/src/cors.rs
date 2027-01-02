#![forbid(unsafe_code)]

use crate::client::is_potentially_trustworthy;
use crate::http::{header_items, header_name_in, lowercase, single, token, values, Headers};
use crate::mime::MimeType;
use crate::{ClientProfile, NetError, NetLimits, NetTransport, Origin, RawHttpRequest};
use makepad_compact_str::CompactStr;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CredentialsMode {
    Omit,
    SameOrigin,
    Include,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RequestMode {
    Navigate,
    SameOrigin,
    Cors,
    /// A document's own subresource load (`<img>`, `<link>`): it may cross
    /// origins without CORS, and counts as neither a navigation nor same-site.
    NoCors,
}

pub fn check_origin(
    headers: &Headers,
    origin: &Origin,
    credentials: CredentialsMode,
) -> Result<(), NetError> {
    let allowed = single(headers, "access-control-allow-origin")
        .map_err(|_| NetError::Cors)?
        .ok_or(NetError::Cors)?;
    if allowed == "*" && credentials != CredentialsMode::Include {
        return Ok(());
    }
    if allowed != origin.to_string() {
        return Err(NetError::Cors);
    }
    if credentials == CredentialsMode::Include
        && single(headers, "access-control-allow-credentials").map_err(|_| NetError::Cors)?
            != Some("true")
    {
        return Err(NetError::Cors);
    }
    Ok(())
}

fn cmp_decimal_str(a: &str, b: &str) -> std::cmp::Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// True if `(name, value)` is a WHATWG Fetch §2.2.2 CORS-safelisted request header.
pub fn is_cors_safelisted_request_header(name: &str, value: &str) -> bool {
    safelisted(name, trim_http_ws(value))
}

/// True if `(name, value)` is a WHATWG Fetch §2.2.2 no-CORS-safelisted request header
/// (`Accept`, `Accept-Language`, `Content-Language`, `Content-Type` — excluding `Range`).
pub fn is_no_cors_safelisted_request_header(name: &str, value: &str) -> bool {
    !name.eq_ignore_ascii_case("range") && is_cors_safelisted_request_header(name, value)
}

/// True if `name` is a WHATWG Fetch §2.2.2 CORS-safelisted response-header name.
pub fn is_cors_safelisted_response_header(name: &str) -> bool {
    header_name_in(name, &[
        "cache-control",
        "content-language",
        "content-length",
        "content-type",
        "expires",
        "last-modified",
        "pragma",
    ])
}

fn safelisted(name: &str, value: &str) -> bool {
    if value.len() > 128 && value.chars().count() > 128 {
        return false;
    }
    // A Fetch byte string is Latin-1. Tab is the only allowed control byte.
    let safe_bytes = || {
        value.chars().all(|c| u8::try_from(c).is_ok_and(|b| {
            (b == b'\t' || !b.is_ascii_control()) && !br#""():<>?@[\]{}"#.contains(&b)
        }))
    };
    if name.eq_ignore_ascii_case("accept") {
        safe_bytes()
    } else if header_name_in(name, &["accept-language", "content-language"]) {
        value.bytes().all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b))
    } else if name.eq_ignore_ascii_case("content-type") {
        safe_bytes() && MimeType::parse(value).is_some_and(|m| {
            matches!(
                (m.type_.as_str(), m.subtype.as_str()),
                ("application", "x-www-form-urlencoded") | ("multipart", "form-data") | ("text", "plain")
            )
        })
    } else if name.eq_ignore_ascii_case("range") {
        value.strip_prefix("bytes=")
            .and_then(|v| v.split_once('-'))
            .is_some_and(|(a, b)| {
                !a.is_empty()
                    && a.bytes().chain(b.bytes()).all(|n| n.is_ascii_digit())
                    && (b.is_empty() || cmp_decimal_str(a, b) != std::cmp::Ordering::Greater)
            })
    } else {
        false
    }
}
/// Upper bound for `Access-Control-Max-Age` caching (24 hours, matching
/// browser caps so huge valid integers never overflow `Instant::checked_add`).
const MAX_PREFLIGHT_AGE_SECS: u64 = 86_400;

fn trim_http_ws(s: &str) -> &str {
    s.trim_matches([' ', '\t'])
}

/// The client hints Chromium lets a script set on a simple request.
fn safelisted_hint(name: &str, value: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if name.eq_ignore_ascii_case("save-data") {
        value.eq_ignore_ascii_case("on")
    } else if header_name_in(name, &["width", "viewport-width", "rtt"]) {
        digits(value)
    } else if header_name_in(name, &["device-memory", "dpr", "downlink"]) {
        let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
        digits(whole) && digits(fraction)
    } else {
        name.eq_ignore_ascii_case("ect") && matches!(value, "slow-2g" | "2g" | "3g" | "4g")
    }
}

fn unsafe_names(headers: &Headers, wire: crate::WireProfile) -> Vec<CompactStr> {
    // Fetch checks each header list entry before combining fields for transport.
    // The aggregate byte budget excludes separators added on the wire.
    let mut names = Vec::new();
    let mut safe_size = 0usize;
    for (name, value) in headers {
        let value = trim_http_ws(value);
        if safelisted(name, value) || wire == crate::WireProfile::ChromiumMacOs && safelisted_hint(name, value) {
            safe_size += value.chars().count();
            if safe_size > 1024 {
                // All fields now require preflight, including the rest of the list.
                names = headers.iter().map(|(name, _)| lowercase(name)).collect();
                break;
            }
        } else {
            names.push(lowercase(name));
        }
    }
    names.sort_unstable();
    names.dedup();
    names
}
fn simple_method(method: &str) -> bool {
    matches!(method, "GET" | "POST" | "HEAD")
}
const MAX_PREFLIGHT_CACHE_ENTRIES: usize = 4096;

/// What a grant is good for. A grant to one origin, or without credentials, says nothing about
/// another origin or a credentialed request.
#[derive(Hash, Eq, PartialEq, Clone)]
struct CacheBucketKey {
    origin: Origin,
    url: String,
    credentials: bool,
}

#[derive(Default)]
struct CacheBucket {
    methods: HashMap<String, Instant>,
    headers: HashMap<CompactStr, Instant>,
    /// When it was last used: its place in [`Preflights::by_use`].
    used: u64,
}

pub(crate) struct PreflightPlan {
    bucket: CacheBucketKey,
    method: String,
    names: Vec<CompactStr>,
}

pub(crate) struct PreflightResult {
    bucket: CacheBucketKey,
    allowed_methods: Vec<String>,
    allowed_headers: Vec<String>,
    expiry: Option<Instant>,
}

/// The grants of one client, at most `MAX_PREFLIGHT_CACHE_ENTRIES` buckets of them. The least
/// recently used bucket makes room for a new one.
#[derive(Default)]
pub(crate) struct Preflights {
    buckets: HashMap<Arc<CacheBucketKey>, CacheBucket>,
    by_use: BTreeMap<u64, Arc<CacheBucketKey>>,
    clock: u64,
}

impl Preflights {
    fn remove(&mut self, key: &CacheBucketKey) {
        if let Some(bucket) = self.buckets.remove(key) {
            self.by_use.remove(&bucket.used);
        }
    }

    /// The unexpired grants of `key`, now the most recently used ones.
    fn fresh(&mut self, key: &CacheBucketKey, now: Instant) -> Option<&CacheBucket> {
        let bucket = self.buckets.get_mut(key)?;
        bucket.methods.retain(|_, expiry| *expiry > now);
        bucket.headers.retain(|_, expiry| *expiry > now);
        if bucket.methods.is_empty() && bucket.headers.is_empty() {
            self.remove(key);
            return None;
        }
        self.clock += 1;
        let bucket = self.buckets.get_mut(key)?;
        let key = self.by_use.remove(&bucket.used)?;
        self.by_use.insert(self.clock, key);
        bucket.used = self.clock;
        Some(bucket)
    }

    pub(crate) fn missing(
        &mut self,
        req: &RawHttpRequest,
        origin: &Origin,
        credentials: CredentialsMode,
        wire: crate::WireProfile,
    ) -> Option<PreflightPlan> {
        let names = unsafe_names(&req.headers, wire);
        if names.is_empty() && simple_method(&req.method) {
            return None;
        }
        let now = Instant::now();
        let include = credentials == CredentialsMode::Include;
        let mut bucket_key = CacheBucketKey {
            origin: origin.clone(),
            url: req.url.without_fragment(),
            credentials: true,
        };
        // A credentialed grant can also serve an anonymous request. Each
        // method and header is a separate entry, possibly in either bucket.
        let mut method_ok = simple_method(&req.method);
        let mut missing: Vec<&CompactStr> = names.iter().collect();
        for credentialed in [true, include] {
            bucket_key.credentials = credentialed;
            let Some(bucket) = self.fresh(&bucket_key, now) else { continue };
            method_ok |= bucket.methods.contains_key(req.method.as_str()) || (!include && bucket.methods.contains_key("*"));
            let any_header = !include && bucket.headers.contains_key("*");
            missing.retain(|name| !(bucket.headers.contains_key(*name) || any_header && *name != "authorization"));
        }
        if method_ok && missing.is_empty() {
            return None;
        }
        Some(PreflightPlan {
            bucket: bucket_key,
            method: req.method.to_string(),
            names,
        })
    }

    pub(crate) fn record(&mut self, result: PreflightResult) {
        let now = Instant::now();
        match result.expiry.filter(|&exp| exp > now) {
            None => {
                if let Some(bucket) = self.buckets.get_mut(&result.bucket) {
                    for m in &result.allowed_methods {
                        bucket.methods.remove(m);
                    }
                    for h in &result.allowed_headers {
                        bucket.headers.remove(&lowercase(h));
                    }
                    if bucket.methods.is_empty() && bucket.headers.is_empty() {
                        self.remove(&result.bucket);
                    }
                }
            }
            Some(expiry) => {
                if self.buckets.len() >= MAX_PREFLIGHT_CACHE_ENTRIES && !self.buckets.contains_key(&result.bucket) {
                    if let Some((_, coldest)) = self.by_use.pop_first() {
                        self.buckets.remove(&coldest);
                    }
                }
                self.clock += 1;
                let key = Arc::new(result.bucket);
                let bucket = self.buckets.entry(key.clone()).or_default();
                self.by_use.remove(&bucket.used);
                bucket.used = self.clock;
                self.by_use.insert(self.clock, key);
                for m in result.allowed_methods {
                    bucket.methods.insert(m, expiry);
                }
                for h in result.allowed_headers {
                    bucket.headers.insert(lowercase(&h), expiry);
                }
            }
        }
    }

    /// WHATWG Fetch §4.9.1 CORS-preflight cache clear for `(origin, url)`.
    pub(crate) fn clear(&mut self, origin: &Origin, url: &str) {
        let mut key = CacheBucketKey { origin: origin.clone(), url: url.to_owned(), credentials: true };
        self.remove(&key);
        key.credentials = false;
        self.remove(&key);
    }
}

fn parse_cors_token_list(headers: &Headers, name: &str) -> Result<Vec<String>, NetError> {
    // A quote anywhere makes this token list invalid, so fields can be read separately.
    values(headers, name)
        .flat_map(header_items)
        .filter(|item| !item.is_empty())
        .map(|item| token(item).then(|| item.to_owned()).ok_or(NetError::Cors))
        .collect()
}

impl PreflightPlan {
    /// Sends the preflight. It carries the browser's identity headers but
    /// never cookies, `Sec-Fetch-User` or the author's own fields.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request<T: NetTransport>(
        self,
        transport: &T,
        req: &RawHttpRequest,
        origin: &Origin,
        credentials: CredentialsMode,
        limits: &NetLimits,
        profile: &ClientProfile,
        sec_fetch_site: &str,
        referer: Option<&str>,
    ) -> Result<PreflightResult, NetError> {
        let metadata = profile.send_fetch_metadata && is_potentially_trustworthy(&req.url);
        let requested = ("Access-Control-Request-Method", Some(self.method.as_str()));
        // WHATWG Fetch §4.9 step 3: byte-lowercased, sorted, comma-joined without spaces.
        let names = (!self.names.is_empty()).then(|| self.names.join(","));
        let names = ("Access-Control-Request-Headers", names.as_deref());
        let origin_value = origin.to_string();
        let from = ("Origin", Some(origin_value.as_str()));
        let user_agent = ("User-Agent", (!profile.user_agent.is_empty()).then_some(profile.user_agent.as_str()));
        let accept = ("Accept", Some("*/*"));
        let language = ("Accept-Language", (!profile.accept_language.is_empty()).then_some(profile.accept_language.as_str()));
        let encoding = ("Accept-Encoding", Some(crate::client::accept_encoding(&req.url, profile.wire_profile)));
        let site = ("Sec-Fetch-Site", metadata.then_some(sec_fetch_site));
        let dest = ("Sec-Fetch-Dest", metadata.then_some("empty"));
        let priority = ("Priority", Some("u=1, i"));
        let referer = ("Referer", referer);
        let fields = match profile.wire_profile {
            crate::WireProfile::SafariMacOs => [
                from, requested, names, referer, user_agent, accept, language, dest,
                ("Sec-Fetch-Mode", metadata.then_some("cors")), site, encoding, priority,
            ],
            // Chrome names the mode on insecure targets as well.
            crate::WireProfile::ChromiumMacOs => [
                accept, requested, names, from, user_agent,
                ("Sec-Fetch-Mode", profile.send_fetch_metadata.then_some("cors")), site, dest,
                referer, encoding, language, priority,
            ],
        };
        let headers = fields.into_iter()
            .filter_map(|(name, value)| value.map(|value| (name.into(), value.into())))
            .collect();
        let request = RawHttpRequest {
            method: "OPTIONS".into(),
            url: req.url.clone(),
            headers,
            body: vec![],
        };
        let res = transport.round_trip(&request, limits)?;
        if !(200..300).contains(&res.status) {
            return Err(NetError::Cors);
        }
        check_origin(&res.headers, origin, credentials)?;
        let allowed_methods = parse_cors_token_list(&res.headers, "access-control-allow-methods")?;
        let allowed_headers = parse_cors_token_list(&res.headers, "access-control-allow-headers")?;
        let method_ok = simple_method(&self.method)
            || allowed_methods
                .iter()
                .any(|m| m == &self.method || (m == "*" && !self.bucket.credentials));
        let headers_ok = self.names.iter().all(|h| {
            allowed_headers.iter().any(|a| {
                a.eq_ignore_ascii_case(h)
                    || (a == "*" && !self.bucket.credentials && h != "authorization")
            })
        });
        if !method_ok || !headers_ok {
            return Err(NetError::Cors);
        }
        let age = single(&res.headers, "access-control-max-age")
            .ok()
            .flatten()
            .map_or(5, |s| {
                if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                    s.parse::<u64>()
                        .unwrap_or(MAX_PREFLIGHT_AGE_SECS)
                        .min(MAX_PREFLIGHT_AGE_SECS)
                } else if s.is_empty() {
                    5
                } else {
                    0
                }
            });
        let now = Instant::now();
        let expiry = now
            .checked_add(Duration::from_secs(age))
            .filter(|exp| *exp > now);
        Ok(PreflightResult {
            bucket: self.bucket,
            allowed_methods,
            allowed_headers,
            expiry,
        })
    }
}

pub(crate) fn filter_response(headers: &mut Headers, cors: bool, credentials: CredentialsMode) {
    // A malformed member invalidates the whole list, including any wildcard.
    let exposed = if cors {
        parse_cors_token_list(headers, "access-control-expose-headers").unwrap_or_default()
    } else {
        Vec::new()
    };
    let all = !cors || credentials != CredentialsMode::Include && exposed.iter().any(|s| s == "*");
    headers.retain(|(k, _)| {
        !crate::fetch::is_forbidden_response_header(k)
            && (all || is_cors_safelisted_response_header(k)
                || exposed.iter().any(|s| s.eq_ignore_ascii_case(k)))
    });
}

#[cfg(test)]
mod fetch_tests {
    use crate::{CredentialsMode, FetchClient, FetchRequest, MockTransport, NetError, RawHttpResponse, Url};
    use crate::http::values;

    #[test]
    fn safelisted_bytes_and_aggregate_preflight_budget() {
        use super::{is_cors_safelisted_request_header as allowed, is_no_cors_safelisted_request_header};
        use crate::WireProfile::{ChromiumMacOs, SafariMacOs};
        for byte in 0..=u8::MAX {
            let value = format!("a{}b", char::from(byte));
            let forbidden = matches!(
                byte, 0..=8 | 10..=31 | 34 | 40 | 41 | 58 | 60 | 62..=64 | 91..=93 | 123 | 125 | 127
            );
            assert_eq!(allowed("AcCePt", &value), !forbidden, "byte {byte}");
        }
        assert!(!allowed("accept", "\u{100}"));
        assert!(allowed("rAnGe", "bytes=3-"));
        assert!(!is_no_cors_safelisted_request_header("rAnGe", "bytes=3-"));

        let mut fields = vec![("AcCePt".into(), "é".repeat(128).into()); 8];
        fields.push(("X-Key".into(), "value".into()));
        assert_eq!(super::unsafe_names(&fields, ChromiumMacOs), ["x-key"]);
        fields.push(("rTT".into(), " 1\t".into()));
        fields.push(("X-SeConD".into(), "value".into()));
        assert_eq!(super::unsafe_names(&fields, SafariMacOs), ["rtt", "x-key", "x-second"]);
        assert_eq!(super::unsafe_names(&fields, ChromiumMacOs), ["accept", "rtt", "x-key", "x-second"]);
    }

    #[test]
    fn cors_credentials_include_vs_anonymous_cookie_and_acao_enforcement() {
        let source = Url::parse("http://wpt.test:8000/").unwrap();
        let target = Url::parse("http://wpt.test:8001/font").unwrap();
        let mut client = FetchClient::new(MockTransport::default());
        client.cookies.set_from_response(&target, "session=1; Path=/", true);
        for (credentials, origin, acac, allowed, cookie) in [
            (CredentialsMode::Include, "http://wpt.test:8000", true, true, true),
            (CredentialsMode::Include, "http://wpt.test:8000", false, false, true),
            (CredentialsMode::Include, "*", true, false, true),
            (CredentialsMode::SameOrigin, "*", false, true, false),
            (CredentialsMode::Omit, "*", false, true, false),
        ] {
            let mut res = RawHttpResponse::new(200, []);
            res.headers.push(("Access-Control-Allow-Origin".into(), origin.into()));
            if acac { res.headers.push(("Access-Control-Allow-Credentials".into(), "true".into())); }
            client.transport.insert("GET", &target, res);
            let mut req = FetchRequest::cors(target.clone(), source.origin());
            req.credentials = credentials;
            let response = client.fetch(req);
            if allowed { response.unwrap(); } else { assert!(matches!(response, Err(NetError::Cors))); }
            let requests = client.transport.requests();
            assert_eq!(values(&requests.last().unwrap().headers, "cookie").next(), cookie.then_some("session=1"));
        }
    }

    #[test]
    fn preflight_credentials_and_blank_age() {
        let source = Url::parse("https://source.test/").unwrap();
        let target = Url::parse("https://target.test/api").unwrap();
        for (first, second, count) in [
            (CredentialsMode::Include, CredentialsMode::Omit, 1),
            (CredentialsMode::Omit, CredentialsMode::Include, 2),
        ] {
            let mut client = FetchClient::new(MockTransport::default());
            let mut res = RawHttpResponse::new(204, []);
            res.headers = [
                ("Access-Control-Allow-Origin", "https://source.test"),
                ("Access-Control-Allow-Credentials", "true"),
                ("Access-Control-Allow-Methods", "PUT"),
                ("Access-Control-Allow-Headers", "X-Test"),
                ("Access-Control-Max-Age", ""),
            ].map(|(k, v)| (k.into(), v.into())).to_vec();
            client.transport.insert("OPTIONS", &target, res.clone());
            client.transport.insert("PUT", &target, res);
            let mut req = FetchRequest::cors(target.clone(), source.origin());
            req.method = "PUT".into();
            req.headers.push(("X-Test".into(), "1".into()));
            for mode in [first, second] {
                req.credentials = mode;
                client.fetch(req.clone()).unwrap();
            }
            assert_eq!(client.transport.requests().iter().filter(|r| r.method == "OPTIONS").count(), count);
        }
    }

    /// `cors/client-hint-request-headers` and `client-hint-request-headers-2`.
    #[test]
    fn chromium_safelists_client_hints_with_valid_values() {
        use super::unsafe_names;
        use crate::WireProfile::{ChromiumMacOs, SafariMacOs};
        for (name, good, bad) in [
            ("Save-Data", ["on", "ON"], ["", "off"]), ("Device-Memory", ["1.0", "8"], ["", "1."]),
            ("DPR", ["2.0", "2"], ["", "-1"]), ("Width", ["35", "0"], ["", "3.5"]),
            ("Viewport-Width", ["42", "1"], ["", "x"]), ("RTT", ["1", "300"], ["", "-1"]),
            ("Downlink", ["1.0", "10"], ["", "-1.0"]), ("ECT", ["slow-2g", "4g"], ["", "6g"]),
        ] {
            let names = |value: &str, wire| unsafe_names(&vec![(name.into(), value.into())], wire).len();
            assert_eq!(good.map(|v| (names(v, ChromiumMacOs), names(v, SafariMacOs))), [(0, 1); 2], "{name}");
            assert_eq!(bad.map(|v| names(v, ChromiumMacOs)), [1; 2], "{name}");
        }
    }

    #[test]
    fn conditional_get_merges_304_headers_and_preserves_representation() {
        let url = Url::parse("https://wpt.test/image").unwrap();
        let mut client = FetchClient::new(MockTransport::default());
        let mut res = RawHttpResponse::new(200, b"image");
        res.headers = [("ETag", "\"v1\""), ("Content-Type", "image/png"), ("Cache-Control", "max-age=0")]
            .map(|(k,v)| (k.into(), v.into())).to_vec();
        client.transport.insert("GET", &url, res);
        client.fetch(FetchRequest::get(url.clone())).unwrap();
        let mut update = RawHttpResponse::new(304, []);
        update.headers = vec![("Content-Language".into(), "fr".into()), ("Cache-Control".into(), "no-store".into())];
        client.transport.insert("GET", &url, update);
        let res = client.fetch(FetchRequest::get(url.clone())).unwrap();
        assert_eq!((res.status, res.body.as_slice(), res.content_type()), (200, b"image".as_slice(), Some("image/png")));
        assert_eq!(res.header("content-language"), Some("fr"));
        assert_eq!(res.header("etag"), Some("\"v1\""));
        assert_eq!(values(&client.transport.requests()[1].headers, "if-none-match").next(), Some("\"v1\""));
        client.fetch(FetchRequest::get(url)).unwrap();
        assert!(values(&client.transport.requests()[2].headers, "if-none-match").next().is_none());
    }
}
