#![forbid(unsafe_code)]

use crate::client::is_potentially_trustworthy;
use crate::http::{single, split_header_values, token, values, Headers};
use crate::mime::MimeType;
use crate::{ClientProfile, NetError, NetLimits, NetTransport, Origin, RawHttpRequest};
use std::{
    collections::HashMap,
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
    safelisted(&name.to_ascii_lowercase(), trim_http_ws(value))
}

/// True if `(name, value)` is a WHATWG Fetch §2.2.2 no-CORS-safelisted request header
/// (`Accept`, `Accept-Language`, `Content-Language`, `Content-Type` — excluding `Range`).
pub fn is_no_cors_safelisted_request_header(name: &str, value: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "accept" | "accept-language" | "content-language" | "content-type"
    ) && safelisted(&lower, trim_http_ws(value))
}

/// True if `name` is a WHATWG Fetch §2.2.2 CORS-safelisted response-header name.
pub fn is_cors_safelisted_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cache-control"
            | "content-language"
            | "content-length"
            | "content-type"
            | "expires"
            | "last-modified"
            | "pragma"
    )
}

fn safelisted(name: &str, value: &str) -> bool {
    if value.chars().count() > 128 {
        return false;
    }
    let safe_bytes = || {
        value.chars().all(|c| {
            let b = c as u32;
            b <= 0xFF
                && !(b < 32 && b != 9
                    || b == 127
                    || matches!(
                        b,
                        0x22 | 0x28
                            | 0x29
                            | 0x3A
                            | 0x3C
                            | 0x3E
                            | 0x3F
                            | 0x40
                            | 0x5B
                            | 0x5C
                            | 0x5D
                            | 0x7B
                            | 0x7D
                    ))
        })
    };
    match name {
        "accept" => safe_bytes(),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b)),
        "content-type" => {
            safe_bytes()
                && MimeType::parse(value).is_some_and(|m| {
                    matches!(
                        m.essence().as_str(),
                        "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                    )
                })
        }
        "range" => value
            .strip_prefix("bytes=")
            .and_then(|v| v.split_once('-'))
            .is_some_and(|(a, b)| {
                !a.is_empty()
                    && a.bytes().chain(b.bytes()).all(|n| n.is_ascii_digit())
                    && (b.is_empty() || cmp_decimal_str(a, b) != std::cmp::Ordering::Greater)
            }),
        _ => false,
    }
}
/// Upper bound for `Access-Control-Max-Age` caching (24 hours, matching
/// browser caps so huge valid integers never overflow `Instant::checked_add`).
const MAX_PREFLIGHT_AGE_SECS: u64 = 86_400;

fn trim_http_ws(s: &str) -> &str {
    s.trim_matches([' ', '\t'])
}

fn unsafe_names(headers: &Headers) -> Vec<String> {
    // Combine duplicate headers of the same name per Fetch's header list `get`
    // (HTTP tab/space trimmed, joined by ", ") before evaluating CORS-safelisted limits.
    let mut combined: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        let trimmed = trim_http_ws(value);
        if let Some((_, existing)) = combined.iter_mut().find(|(k, _)| *k == lower) {
            existing.push_str(", ");
            existing.push_str(trimmed);
        } else {
            combined.push((lower, trimmed.to_owned()));
        }
    }
    let mut unsafe_fields = Vec::new();
    let mut safe_fields = Vec::new();
    let mut safe_size = 0usize;
    for (name, value) in combined {
        if safelisted(&name, &value) {
            safe_size += value.chars().count();
            safe_fields.push(name);
        } else {
            unsafe_fields.push(name);
        }
    }
    if safe_size > 1024 {
        unsafe_fields.extend(safe_fields);
    }
    unsafe_fields.sort_unstable();
    unsafe_fields.dedup();
    unsafe_fields
}
fn simple_method(method: &str) -> bool {
    matches!(method, "GET" | "POST" | "HEAD")
}
const MAX_PREFLIGHT_CACHE_ENTRIES: usize = 1024;

#[derive(Hash, Eq, PartialEq, Clone)]
struct CacheBucketKey {
    origin: Origin,
    url: String,
    credentials: bool,
}

#[derive(Default)]
struct CacheBucket {
    methods: HashMap<String, Instant>,
    headers: HashMap<String, Instant>,
}

pub(crate) struct PreflightPlan {
    bucket: CacheBucketKey,
    method: String,
    names: Vec<String>,
}

pub(crate) struct PreflightResult {
    bucket: CacheBucketKey,
    allowed_methods: Vec<String>,
    allowed_headers: Vec<String>,
    expiry: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Preflights(HashMap<CacheBucketKey, CacheBucket>);

impl Preflights {
    fn prune(&mut self, now: Instant) {
        self.0.retain(|_, bucket| {
            bucket.methods.retain(|_, exp| *exp > now);
            bucket.headers.retain(|_, exp| *exp > now);
            !bucket.methods.is_empty() || !bucket.headers.is_empty()
        });
    }

    pub(crate) fn missing(
        &mut self,
        req: &RawHttpRequest,
        origin: &Origin,
        credentials: CredentialsMode,
    ) -> Option<PreflightPlan> {
        let names = unsafe_names(&req.headers);
        if names.is_empty() && simple_method(&req.method) {
            return None;
        }
        let now = Instant::now();
        self.prune(now);
        let bucket_key = CacheBucketKey {
            origin: origin.clone(),
            url: req.url.without_fragment(),
            credentials: credentials == CredentialsMode::Include,
        };
        if let Some(bucket) = self.0.get(&bucket_key) {
            let method_ok = simple_method(&req.method)
                || bucket.methods.get(&req.method).is_some_and(|e| *e > now)
                || (!bucket_key.credentials
                    && bucket.methods.get("*").is_some_and(|e| *e > now));
            let headers_ok = names.iter().all(|h| {
                bucket.headers.get(h).is_some_and(|e| *e > now)
                    || (!bucket_key.credentials
                        && h != "authorization"
                        && bucket.headers.get("*").is_some_and(|e| *e > now))
            });
            if method_ok && headers_ok {
                return None;
            }
        }
        Some(PreflightPlan {
            bucket: bucket_key,
            method: req.method.clone(),
            names,
        })
    }

    pub(crate) fn record(&mut self, result: PreflightResult) {
        let now = Instant::now();
        match result.expiry.filter(|&exp| exp > now) {
            None => {
                if let Some(bucket) = self.0.get_mut(&result.bucket) {
                    for m in &result.allowed_methods {
                        bucket.methods.remove(m);
                    }
                    for h in &result.allowed_headers {
                        bucket.headers.remove(&h.to_ascii_lowercase());
                    }
                    if bucket.methods.is_empty() && bucket.headers.is_empty() {
                        self.0.remove(&result.bucket);
                    }
                }
            }
            Some(expiry) => {
                if !self.0.contains_key(&result.bucket) && self.0.len() >= MAX_PREFLIGHT_CACHE_ENTRIES
                {
                    self.prune(now);
                    if self.0.len() >= MAX_PREFLIGHT_CACHE_ENTRIES {
                        self.0.clear();
                    }
                }
                let bucket = self.0.entry(result.bucket).or_default();
                for m in result.allowed_methods {
                    bucket.methods.insert(m, expiry);
                }
                for h in result.allowed_headers {
                    bucket.headers.insert(h.to_ascii_lowercase(), expiry);
                }
            }
        }
    }

    /// WHATWG Fetch §4.9.1 CORS-preflight cache clear for `(origin, url)`.
    pub(crate) fn clear(&mut self, origin: &Origin, url: &str) {
        self.0.retain(|k, _| !(k.origin == *origin && k.url == url));
    }
}

fn parse_cors_token_list(headers: &Headers, name: &str) -> Result<Vec<String>, NetError> {
    let mut combined = String::new();
    let mut any = false;
    for v in values(headers, name) {
        if any {
            combined.push_str(", ");
        }
        combined.push_str(v);
        any = true;
    }
    if !any {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in split_header_values(&combined) {
        if item.is_empty() {
            continue;
        }
        if !token(&item) {
            return Err(NetError::Cors);
        }
        out.push(item);
    }
    Ok(out)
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
        let now = Instant::now();
        let mut headers = vec![
            ("Origin".into(), origin.to_string()),
            ("Access-Control-Request-Method".into(), self.method.clone()),
        ];
        if !self.names.is_empty() {
            // WHATWG Fetch §4.9 step 3: byte-lowercased, sorted, comma-joined without spaces.
            headers.push(("Access-Control-Request-Headers".into(), self.names.join(",")));
        }
        if let Some(referer) = referer {
            headers.push(("Referer".into(), referer.into()));
        }
        if !profile.user_agent.is_empty() {
            headers.push(("User-Agent".into(), profile.user_agent.clone()));
        }
        headers.push(("Accept".into(), "*/*".into()));
        if !profile.accept_language.is_empty() {
            headers.push(("Accept-Language".into(), profile.accept_language.clone()));
        }
        if profile.send_fetch_metadata && is_potentially_trustworthy(&req.url) {
            let dest = ("Sec-Fetch-Dest".into(), "empty".into());
            let mode = ("Sec-Fetch-Mode".into(), "cors".into());
            let site = ("Sec-Fetch-Site".into(), sec_fetch_site.into());
            headers.extend(match profile.wire_profile {
                crate::WireProfile::SafariMacOs => [dest, mode, site],
                crate::WireProfile::ChromiumMacOs => [site, mode, dest],
            });
        }
        headers.push(("Accept-Encoding".into(), crate::client::accept_encoding(&req.url, profile.wire_profile).into()));
        headers.push(("Priority".into(), "u=1, i".into()));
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
                } else {
                    0
                }
            });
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
    let mut combined = String::new();
    let mut any = false;
    for v in values(headers, "access-control-expose-headers") {
        if any {
            combined.push_str(", ");
        }
        combined.push_str(v);
        any = true;
    }
    let exposed: Vec<String> = if any {
        split_header_values(&combined)
            .into_iter()
            .filter(|s| token(s))
            .map(|s| s.to_ascii_lowercase())
            .collect()
    } else {
        Vec::new()
    };
    headers.retain(|(k, _)| {
        let k = k.to_ascii_lowercase();
        !matches!(k.as_str(), "set-cookie" | "set-cookie2")
            && (!cors
                || is_cors_safelisted_response_header(&k)
                || exposed
                    .iter()
                    .any(|s| *s == k || (s == "*" && credentials != CredentialsMode::Include)))
    });
}

#[cfg(test)]
mod fetch_tests {
    use crate::{CredentialsMode, FetchClient, FetchRequest, MockTransport, NetError, RawHttpResponse, Url};
    use crate::http::values;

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
