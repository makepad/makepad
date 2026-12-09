#![forbid(unsafe_code)]

use crate::{
    client::{compute_referrer, BrowserHeaders},
    cors::{check_origin, filter_response, Preflights},
    decode::decode_body,
    http::{check_headers, parse_content_length, remove, single, split_header_values, token, values},
    http_cache::{self, CacheKey, CacheStats, HttpCache, Lookup},
    schemes::fetch_local,
    BlobRegistry, ClientProfile, CookieJar, CredentialsMode, Headers, HttpProtocol, NetError, NetLimits,
    NetTiming, NetTransport, Origin, RawHttpRequest, RawHttpResponse, ReferrerPolicy, RequestDestination,
    RequestMode, SharedCookieJar, SocketTransport, Url,
};

use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RedirectMode {
    #[default]
    Follow,
    Error,
    Manual,
}

#[derive(Clone, Debug)]
pub struct FetchRequest {
    pub url: Url,
    pub method: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub origin: Option<Origin>,
    pub mode: RequestMode,
    pub credentials: CredentialsMode,
    pub redirect: RedirectMode,
}
impl FetchRequest {
    /// Browser navigation. Script fetches use the calling document's origin.
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: "GET".into(),
            headers: vec![],
            body: vec![],
            origin: None,
            mode: RequestMode::Navigate,
            credentials: CredentialsMode::Include,
            redirect: RedirectMode::Follow,
        }
    }
    pub fn cors(url: Url, origin: Origin) -> Self {
        Self {
            origin: Some(origin),
            mode: RequestMode::Cors,
            credentials: CredentialsMode::SameOrigin,
            ..Self::get(url)
        }
    }
    /// The navigation of an `<iframe>` (or `<frame>`) whose parent document is at
    /// `parent_origin`: a navigate-mode, credentialed load that is never browser-initiated.
    /// Pair it with `RequestDestination::Iframe` metadata.
    pub fn iframe_navigate(url: Url, parent_origin: Origin) -> Self {
        Self {
            origin: Some(parent_origin),
            ..Self::get(url)
        }
    }
    /// A subresource load of the document at `origin` without CORS.
    pub fn no_cors(url: Url, origin: Origin) -> Self {
        Self {
            origin: Some(origin),
            mode: RequestMode::NoCors,
            credentials: CredentialsMode::SameOrigin,
            ..Self::get(url)
        }
    }
}
/// What the browser knows about a request beyond its wire fields: what it
/// loads, who referred it and whether the user started it.
#[derive(Clone, Debug, Default)]
pub struct FetchMetadata {
    pub destination: RequestDestination,
    /// The URL of the document that makes the request (its referrer source).
    pub referrer: Option<Url>,
    pub referrer_policy: ReferrerPolicy,
    /// A navigation the user started (typed address, link click, form).
    pub user_activated: bool,
}
impl FetchMetadata {
    /// A navigation without an initiating document is a user-typed
    /// top-level load; everything else is an `empty`-destination fetch.
    pub fn default_for(req: &FetchRequest) -> Self {
        let is_nav = req.mode == RequestMode::Navigate;
        Self {
            destination: if is_nav {
                RequestDestination::Document
            } else {
                RequestDestination::Empty
            },
            referrer: None,
            referrer_policy: ReferrerPolicy::default(),
            user_activated: is_nav && req.origin.is_none(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct FetchResponse {
    pub url: Url,
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub redirected: bool,
    pub manual_redirect: bool,
    /// Every URL visited during the fetch, from the initial request through
    /// each redirect hop (`url_list.last() == Some(&url)`).
    pub url_list: Vec<Url>,
    /// True when the initial request or any redirect hop crossed origins
    /// relative to the initiating document origin.
    pub cross_origin_chain: bool,
}

#[derive(Clone, Debug)]
pub struct DetailedFetchResponse {
    pub response: FetchResponse,
    pub timing: NetTiming,
    pub request_headers: Headers,
    /// Unfiltered response headers as received on the wire (for DevTools).
    pub raw_response_headers: Headers,
    pub redirect_count: u8,
}

impl FetchResponse {
    /// The first value of the header `name`, matched without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        let (_, value) = self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name))?;
        Some(value.trim_matches([' ', '\t']))
    }
    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }
    /// Every URL visited during the fetch, including redirect hops.
    pub fn url_list(&self) -> &[Url] {
        &self.url_list
    }
    /// True when every URL in the fetch and redirect chain is same-origin
    /// with the request's origin (or a direct `data:` URL).
    pub fn is_same_origin_chain(&self) -> bool {
        !self.cross_origin_chain
    }
}
pub struct FetchClient<T: NetTransport = SocketTransport> {
    pub transport: T,
    pub cookies: CookieJar,
    pub blobs: BlobRegistry,
    pub limits: NetLimits,
    pub profile: ClientProfile,
    cache: HttpCache,
    preflights: Preflights,
}
impl Default for FetchClient<SocketTransport> {
    fn default() -> Self {
        Self::new(SocketTransport)
    }
}
impl<T: NetTransport> FetchClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            cookies: CookieJar::default(),
            blobs: BlobRegistry::default(),
            limits: NetLimits::default(),
            profile: ClientProfile::default(),
            cache: HttpCache::default(),
            preflights: Preflights::default(),
        }
    }

    pub fn fetch(&mut self, req: FetchRequest) -> Result<FetchResponse, NetError> {
        let meta = FetchMetadata::default_for(&req);
        self.fetch_with_meta(req, meta)
    }

    pub fn fetch_with_meta(&mut self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        Fetch {
            transport: &self.transport, limits: &self.limits, profile: &self.profile,
            cookies: CookieStore::Exclusive(&mut self.cookies), blobs: Table::Exclusive(&mut self.blobs),
            cache: Table::Exclusive(&mut self.cache),
            preflights: Table::Exclusive(&mut self.preflights), detail: None,
        }.execute(req, meta)
    }

    /// The HTTP cache's counters and size.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Drops every response in the HTTP cache.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }
}

/// A fetch client for concurrent workers. The transport runs outside all table locks.
pub struct SharedFetchClient<T: NetTransport = SocketTransport> {
    pub transport: T,
    /// May be shared with other clients (every tab of a profile).
    pub cookies: Arc<SharedCookieJar>,
    pub blobs: Mutex<BlobRegistry>,
    pub limits: NetLimits,
    pub profile: ClientProfile,
    cache: Mutex<HttpCache>,
    preflights: Mutex<Preflights>,
}

impl<T: NetTransport> SharedFetchClient<T> {
    pub fn new(transport: T, limits: NetLimits) -> Self {
        Self::with_cookies_and_profile(transport, limits, Arc::default(), ClientProfile::default())
    }

    pub fn with_cookies_and_profile(
        transport: T,
        limits: NetLimits,
        cookies: Arc<SharedCookieJar>,
        profile: ClientProfile,
    ) -> Self {
        Self { transport, limits, cookies, profile, blobs: Mutex::default(), cache: Mutex::default(), preflights: Mutex::default() }
    }

    pub fn fetch(&self, req: FetchRequest) -> Result<FetchResponse, NetError> {
        let meta = FetchMetadata::default_for(&req);
        self.fetch_with_meta(req, meta)
    }

    /// Fetch under the usual policy, also reporting what went over the wire: the timing of
    /// every hop added up, and the last hop's request head and unfiltered response head (the
    /// fields CORS filtering and `Set-Cookie` removal take out of `response`). Costs one clone
    /// of both header lists per hop.
    pub fn fetch_with_meta_detailed(
        &self,
        req: FetchRequest,
        meta: FetchMetadata,
    ) -> Result<DetailedFetchResponse, NetError> {
        let mut detail = WireDetail::default();
        let response = self.run(Some(&mut detail)).execute(req, meta)?;
        let redirect_count = response.url_list.len().saturating_sub(1).min(u8::MAX as usize) as u8;
        let WireDetail { timing, request_headers, raw_response_headers } = detail;
        Ok(DetailedFetchResponse { response, timing, request_headers, raw_response_headers, redirect_count })
    }

    pub fn fetch_with_meta(&self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        self.run(None).execute(req, meta)
    }

    /// The HTTP cache's counters and size.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).stats()
    }

    /// Drops every response in the HTTP cache.
    pub fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn run<'a>(&'a self, detail: Option<&'a mut WireDetail>) -> Fetch<'a, T> {
        Fetch {
            transport: &self.transport, limits: &self.limits, profile: &self.profile,
            cookies: CookieStore::Shared(&self.cookies), blobs: Table::Shared(&self.blobs),
            cache: Table::Shared(&self.cache),
            preflights: Table::Shared(&self.preflights), detail,
        }
    }
}

enum Table<'a, T> {
    Exclusive(&'a mut T),
    Shared(&'a Mutex<T>),
}

impl<T> Table<'_, T> {
    fn with<R>(&mut self, f: impl FnOnce(&mut T) -> R) -> R {
        match self {
            Self::Exclusive(table) => f(table),
            Self::Shared(mutex) => f(&mut mutex.lock().unwrap_or_else(|e| e.into_inner())),
        }
    }
}

enum CookieStore<'a> {
    Exclusive(&'a mut CookieJar),
    Shared(&'a SharedCookieJar),
}

impl CookieStore<'_> {
    fn with<R>(&mut self, f: impl FnOnce(&mut CookieJar) -> R) -> R {
        match self {
            Self::Exclusive(jar) => f(jar),
            Self::Shared(shared) => f(&mut shared.lock().unwrap_or_else(|e| e.into_inner())),
        }
    }
    /// Persists a shared jar's changes; called with no jar lock held.
    fn flush(&self) {
        if let Self::Shared(shared) = self {
            if let Err(err) = shared.flush_if_dirty() {
                eprintln!("[web-net] cookie store write failed: {err}");
            }
        }
    }
}

struct Fetch<'a, T> {
    transport: &'a T,
    limits: &'a NetLimits,
    profile: &'a ClientProfile,
    cookies: CookieStore<'a>,
    blobs: Table<'a, BlobRegistry>,
    cache: Table<'a, HttpCache>,
    preflights: Table<'a, Preflights>,
    /// Where a detailed fetch records its wire exchange; `None` reads no clock.
    detail: Option<&'a mut WireDetail>,
}

#[derive(Default)]
struct WireDetail {
    timing: NetTiming,
    request_headers: Headers,
    raw_response_headers: Headers,
}

impl WireDetail {
    fn hop(&mut self, timing: NetTiming, request: &Headers, response: &Headers) {
        self.timing.add_hop(timing);
        self.request_headers.clone_from(request);
        self.raw_response_headers.clone_from(response);
    }
}

/// WHATWG Fetch §2.9 bad-port list (sorted for binary search).
const BAD_PORTS: [u16; 83] = [
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

/// True when `(scheme, port)` is blocked by WHATWG Fetch §2.9 port blocking.
/// Port 21 is allowed only for `ftp`; all other entries in the Fetch bad-port
/// table are blocked.
pub fn is_bad_port(scheme: &str, port: u16) -> bool {
    if scheme.eq_ignore_ascii_case("ftp") && port == 21 {
        return false;
    }
    BAD_PORTS.binary_search(&port).is_ok()
}

/// True when `url` targets a port blocked by WHATWG Fetch §2.9.
pub fn is_blocked_port(url: &Url) -> bool {
    url.effective_port()
        .is_some_and(|port| is_bad_port(url.scheme(), port))
}

/// True if `method` is a WHATWG Fetch §2.2.1 forbidden method (`CONNECT`, `TRACE`, `TRACK`).
pub fn is_forbidden_method(method: &str) -> bool {
    ["CONNECT", "TRACE", "TRACK"].iter().any(|m| method.eq_ignore_ascii_case(m))
}

/// Normalizes an HTTP method per WHATWG Fetch §2.2.1 (valid token, rejects
/// forbidden methods, uppercases `DELETE`/`GET`/`HEAD`/`OPTIONS`/`POST`/`PUT`).
pub fn normalize_method(method: &str) -> Result<String, NetError> {
    if !token(method) {
        return Err(NetError::InvalidHttp("invalid method"));
    }
    if is_forbidden_method(method) {
        return Err(NetError::InvalidHttp("forbidden fetch method"));
    }
    let upper = method.to_ascii_uppercase();
    if matches!(upper.as_str(), "DELETE" | "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT") {
        Ok(upper)
    } else {
        Ok(method.to_owned())
    }
}

/// True if `name` is a WHATWG Fetch §2.2.2 forbidden response-header name
/// (`Set-Cookie`, `Set-Cookie2`).
pub fn is_forbidden_response_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("set-cookie") || name.eq_ignore_ascii_case("set-cookie2")
}

/// True if `(name, value)` is a WHATWG Fetch §2.2.2 forbidden request-header.
pub fn is_forbidden_request_header(name: &str, value: &str) -> bool {
    let k = name.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "host"
            | "accept-charset"
            | "available-dictionary"
            | "date"
            | "dictionary-id"
            | "dnt"
            | "keep-alive"
            | "referer"
            | "set-cookie"
            | "via"
            | "connection"
            | "transfer-encoding"
            | "content-length"
            | "origin"
            | "upgrade"
            | "trailer"
            | "expect"
            | "te"
            | "accept-encoding"
            | "access-control-request-method"
            | "access-control-request-headers"
            | "cookie"
            | "cookie2"
    ) || k.starts_with("sec-")
        || k.starts_with("proxy-")
        || (matches!(
            k.as_str(),
            "x-http-method" | "x-http-method-override" | "x-method-override"
        ) && split_header_values(value)
            .iter()
            .any(|m| is_forbidden_method(m)))
}

fn forbidden_method(method: &str) -> bool {
    is_forbidden_method(method)
}

impl<T: NetTransport> Fetch<'_, T> {
    fn execute(&mut self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        if !crate::diag::diag_enabled() { return self.execute_inner(req, meta, None); }
        let mut hop = crate::diag::Hop::new(&req, &meta);
        let result = self.execute_inner(req, meta, Some(&mut hop));
        match &result { Ok(_) => hop.success(), Err(e) => hop.error(e) }
        result
    }

    fn execute_inner(&mut self, req: FetchRequest, meta: FetchMetadata, mut diag: Option<&mut crate::diag::Hop>) -> Result<FetchResponse, NetError> {
        let FetchRequest {
            url,
            mut method,
            headers: mut author,
            body,
            origin,
            mode,
            credentials,
            redirect,
        } = req;
        if !token(&method) {
            return Err(NetError::InvalidHttp("invalid method"));
        }
        let upper = method.to_ascii_uppercase();
        if forbidden_method(&method) {
            return Err(NetError::InvalidHttp("forbidden fetch method"));
        }
        if matches!(
            upper.as_str(),
            "DELETE" | "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT"
        ) {
            method = upper;
        }
        if matches!(method.as_str(), "GET" | "HEAD") && !body.is_empty() {
            return Err(NetError::InvalidHttp("body on GET or HEAD"));
        }
        check_headers(&author, self.limits)?;
        for (k, v) in &author {
            let allow_nav_cookie = mode == RequestMode::Navigate
                && (k.eq_ignore_ascii_case("cookie") || k.eq_ignore_ascii_case("cookie2"));
            if !allow_nav_cookie && is_forbidden_request_header(k, v) {
                return Err(NetError::InvalidHttp("forbidden fetch header"));
            }
        }
        let FetchMetadata { destination, mut referrer, mut referrer_policy, user_activated } = meta;
        // RFC 6265bis' "top-level navigation": cross-site SameSite=Lax cookies are sent and
        // SameSite cookies stored only for it.
        let top_level_navigation = mode == RequestMode::Navigate && destination == RequestDestination::Document;
        // Only a top-level load can be the user's own (`Sec-Fetch-Site: none`); a frame whose
        // referrer was withheld (`no-referrer`) still has a parent document.
        let browser_initiated = origin.is_none() && referrer.is_none() && top_level_navigation;
        let document = match origin {
            Some(origin) => origin,
            None if mode == RequestMode::Navigate => referrer.as_ref().unwrap_or(&url).origin(),
            None => return Err(NetError::Cors),
        };
        let mut wire_origin = document.clone();
        let mut wire = RawHttpRequest {
            method,
            url,
            headers: vec![],
            body,
        };
        let mut url_list = vec![wire.url.clone()];
        let mut redirects = 0;
        let mut cors_chain = false;
        let mut origin_chain = true;
        let mut site_chain = true;
        loop {
            let target = wire.url.origin();
            let cross = !document.same_origin(&target);
            let http = matches!(wire.url.scheme(), "http" | "https");
            let is_direct_data = wire.url.scheme() == "data" && redirects == 0;
            if mode == RequestMode::SameOrigin && cross && !is_direct_data {
                return Err(NetError::Cors);
            }
            if http
                && mode == RequestMode::Cors
                && (!wire.url.username().is_empty() || !wire.url.password().is_empty())
            {
                return Err(NetError::Cors);
            }
            cors_chain |= http && mode == RequestMode::Cors && cross;
            origin_chain &= !cross || is_direct_data;
            site_chain &= self.cookies.with(|jar| jar.same_site(&document, &target));
            // Fetch Metadata §2.1: a user-started navigation stays "none".
            let sec_fetch_site = if browser_initiated {
                "none"
            } else if origin_chain {
                "same-origin"
            } else if site_chain {
                "same-site"
            } else {
                "cross-site"
            };
            let send_credentials = credentials == CredentialsMode::Include
                || (credentials == CredentialsMode::SameOrigin && origin_chain);
            wire.headers.clone_from(&author);
            let res = if http {
                // WHATWG Fetch §2.9: block requests to bad ports before preflight or transport.
                if is_blocked_port(&wire.url) {
                    return Err(NetError::InvalidHttp("blocked port"));
                }
                // Referrer Policy §8.3 runs again on every hop and also feeds
                // any CORS-preflight request (WHATWG Fetch §4.9 step 1).
                let referer =
                    referrer.as_ref().and_then(|r| compute_referrer(r, &wire.url, referrer_policy));
                // Only author headers decide the preflight: run it before any
                // browser-managed header joins the request.
                if cors_chain {
                    let missing = self
                        .preflights
                        .with(|cache| cache.missing(&wire, &wire_origin, credentials));
                    if let Some(plan) = missing {
                        let result = plan.request(
                            self.transport,
                            &wire,
                            &wire_origin,
                            credentials,
                            self.limits,
                            self.profile,
                            sec_fetch_site,
                            referer.as_deref(),
                        )?;
                        self.preflights.with(|cache| cache.record(result));
                    }
                }
                let origin = if cors_chain || !matches!(wire.method.as_str(), "GET" | "HEAD") {
                    let withhold = mode != RequestMode::Cors && match referrer_policy {
                        ReferrerPolicy::NoReferrer => true,
                        ReferrerPolicy::SameOrigin => cross,
                        ReferrerPolicy::NoReferrerWhenDowngrade | ReferrerPolicy::StrictOrigin
                        | ReferrerPolicy::StrictOriginWhenCrossOrigin => {
                            matches!(&document, Origin::Tuple { scheme, .. } if scheme == "https")
                                && wire.url.scheme() != "https"
                        }
                        _ => false,
                    };
                    Some(if withhold { "null".into() } else { wire_origin.to_string() })
                } else {
                    None
                };
                let log_nav = diag.is_some() && mode == RequestMode::Navigate;
                let mut jar_names = (log_nav && values(&wire.headers, "cookie").next().is_none()).then(String::new);
                let jar_cookie = if send_credentials {
                    // RFC 6265bis §5.8.3.2: SameSite=Lax rides along cross-site only on a safe
                    // top-level navigation; a nested one (an iframe) sends SameSite=None only.
                    let lax_navigation = top_level_navigation
                        && matches!(wire.method.as_str(), "GET" | "HEAD" | "OPTIONS");
                    let cookies = self.cookies.with(|jar| jar.select_mut(
                        &wire.url,
                        true,
                        site_chain,
                        lax_navigation,
                        makepad_civil_time::now_secs(), jar_names.as_mut(),
                    ));
                    (!cookies.is_empty()).then_some(cookies)
                } else {
                    remove(&mut wire.headers, "cookie");
                    remove(&mut wire.headers, "cookie2");
                    None
                };
                self.profile.assemble_headers(&mut wire, BrowserHeaders {
                    destination, mode, sec_fetch_site, user_activated,
                    referer: referer.as_deref(), origin: origin.as_deref(), jar_cookie: jar_cookie.as_deref(),
                });
                if log_nav {
                    crate::diag::nav_headers(&wire, jar_names.as_deref(), destination, self.profile.wire_profile);
                }
                // RFC 9111: a fresh stored response answers without a round trip; a stale one
                // goes out with its validators. Only the fields up to here select a variant.
                let cache_key = (wire.method == "GET" && http_cache::request_cacheable(&wire.headers)).then(|| CacheKey {
                    url: wire.url.without_fragment(), origin: document.clone(), credentials, credentialed: send_credentials,
                });
                let request_time = if cache_key.is_some() { makepad_civil_time::now_secs() } else { 0 };
                let (lookup, epoch) = match &cache_key {
                    Some(key) => self.cache.with(|c| c.lookup(key, &wire.headers, request_time)),
                    None => (Lookup::Miss, 0),
                };
                let selecting = wire.headers.len();
                let (fresh, cached) = match lookup {
                    Lookup::Fresh(hit) => (Some(hit), None),
                    Lookup::Stale { id, stored } => {
                        stored.add_conditionals(&mut wire.headers);
                        (None, Some((id, stored)))
                    }
                    Lookup::Miss => (None, None),
                };
                let round_trip_res = (|| -> Result<RawHttpResponse, NetError> {
                    if let Some(hit) = fresh {
                        if hit.body.len() > self.limits.max_body_bytes {
                            return Err(NetError::ResponseTooLarge);
                        }
                        let res = hit.to_response();
                        check_headers(&res.headers, self.limits)?;
                        let local = NetTiming { protocol: HttpProtocol::Local, ..NetTiming::default() };
                        if let Some(detail) = self.detail.as_deref_mut() { detail.hop(local, &wire.headers, &res.headers); }
                        if let Some(hop) = diag.as_deref_mut() { hop.received(&wire, &res, local); }
                        if cors_chain {
                            check_origin(&res.headers, &wire_origin, credentials)?;
                        }
                        return Ok(res);
                    }
                    let res = if self.detail.is_some() || diag.is_some() {
                        let (res, timing) = self.transport.round_trip_timed(&wire, self.limits)?;
                        if let Some(detail) = self.detail.as_deref_mut() { detail.hop(timing, &wire.headers, &res.headers); }
                        if let Some(hop) = diag.as_deref_mut() { hop.received(&wire, &res, timing); }
                        res
                    } else { self.transport.round_trip(&wire, self.limits)? };
                    check_headers(&res.headers, self.limits)?;
                    if res.body.len() > self.limits.max_body_bytes {
                        return Err(NetError::ResponseTooLarge);
                    }
                    if send_credentials {
                        let mut stored = false;
                        for field in values(&res.headers, "set-cookie") {
                            let same_site = site_chain || top_level_navigation;
                            stored |= if diag.is_some() {
                                let outcome = self.cookies.with(|jar| jar.set_from_response_detailed(&wire.url, field, same_site));
                                crate::diag::set_cookie(&wire.url, &outcome);
                                outcome.accepted
                            } else {
                                self.cookies.with(|jar| jar.set_from_response(&wire.url, field, same_site))
                            };
                        }
                        if stored {
                            self.cookies.flush();
                        }
                    } else if diag.is_some() {
                        let count = values(&res.headers, "set-cookie").count();
                        if count > 0 { crate::diag::emit(format_args!("set-cookie-skipped {} count={count} reason=credentials_omitted", crate::diag::sanitize_url(&wire.url))); }
                    }
                    // The stored entry a 304 refreshes.
                    let revalidated = cached.as_ref().filter(|_| res.status == 304).map(|(id, _)| *id);
                    let res = match &cached {
                        Some((id, saved)) if revalidated.is_some() => {
                            if saved.body.len() > self.limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
                            let merged = http_cache::merge_304(saved, res)
                                .and_then(|merged| check_headers(&merged.headers, self.limits).map(|_| merged));
                            // A 304 that cannot refresh the entry must not pin it: the next request goes out plain.
                            if merged.is_err() { self.cache.with(|c| c.evict(*id)); }
                            merged?
                        }
                        _ => res,
                    };
                    // RFC 9111 §4.4: the server took an unsafe request even if CORS hides the answer.
                    if !matches!(wire.method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE") && res.status < 400 {
                        let urls = http_cache::invalidated_by(&wire.url, &res.headers);
                        self.cache.with(|c| c.invalidate(&urls));
                    }
                    let allowed = if cors_chain { check_origin(&res.headers, &wire_origin, credentials) } else { Ok(()) };
                    if let Some(key) = &cache_key {
                        // A CORS-rejected answer is never stored, but it still replaces (drops) the
                        // entry it answers for, as a no-store one does.
                        let request = &wire.headers[..selecting];
                        let entry = allowed.is_ok().then(|| http_cache::Entry::new(
                            key, request, res.status, &res.headers, res.body.len(),
                            || match &cached {
                                Some((_, saved)) if revalidated.is_some() => Arc::clone(&saved.body),
                                _ => Arc::from(res.body.as_slice()),
                            },
                            request_time, makepad_civil_time::now_secs(),
                        )).flatten();
                        self.cache.with(|c| c.record(key, request, entry, revalidated, epoch));
                    }
                    allowed?;
                    Ok(res)
                })();
                match round_trip_res {
                    Ok(res) => res,
                    Err(err) => {
                        if cors_chain {
                            let url_key = wire.url.without_fragment();
                            self.preflights
                                .with(|cache| cache.clear(&wire_origin, &url_key));
                        }
                        return Err(err);
                    }
                }
            } else {
                let res = match wire.url.scheme() {
                    "data" => fetch_local(&wire.url, &document, &BlobRegistry::default(), self.limits)?,
                    "blob" => {
                        if wire.method != "GET" {
                            return Err(NetError::UnsupportedScheme);
                        }
                        self.blobs.with(|blobs| fetch_local(&wire.url, &document, blobs, self.limits))?
                    }
                    "about" => {
                        if mode != RequestMode::Navigate
                            || !matches!(wire.method.as_str(), "GET" | "HEAD")
                        {
                            return Err(NetError::UnsupportedScheme);
                        }
                        fetch_local(&wire.url, &document, &BlobRegistry::default(), self.limits)?
                    }
                    _ => return Err(NetError::UnsupportedScheme),
                };
                let local = NetTiming { protocol: HttpProtocol::Local, transfer_bytes: res.body.len(), ..NetTiming::default() };
                if let Some(detail) = self.detail.as_deref_mut() { detail.hop(local, &wire.headers, &res.headers); }
                if let Some(hop) = diag.as_deref_mut() { hop.received(&wire, &res, local); }
                res
            };
            let mut manual_redirect = false;
            if matches!(res.status, 301 | 302 | 303 | 307 | 308) {
                let location = match redirect {
                    RedirectMode::Error => return Err(NetError::InvalidHttp("redirect disallowed")),
                    RedirectMode::Manual => {
                        manual_redirect = true;
                        None
                    }
                    RedirectMode::Follow => single(&res.headers, "location")?,
                };
                if let Some(location) = location {
                    if redirects == self.limits.max_redirects {
                        return Err(NetError::TooManyRedirects);
                    }
                    // Main fetch replaces the referrer on each hop. A later policy
                    // can only disclose what survived the previous hop.
                    referrer = single(&wire.headers, "referer")?.map(Url::parse).transpose()?;
                    // Fetch §4.4 step 13: a redirect may set a new referrer policy.
                    if let Some(policy) = values(&res.headers, "referrer-policy")
                        .filter_map(ReferrerPolicy::parse_header)
                        .last()
                    {
                        referrer_policy = policy;
                    }
                    let mut next = Url::parse_with_base(location, &wire.url)?;
                    if !matches!(next.scheme(), "http" | "https") {
                        return Err(NetError::UnsupportedScheme);
                    }
                    next.inherit_fragment(&wire.url);
                    if !target.same_origin(&next.origin()) {
                        if mode == RequestMode::Cors
                            && (!next.username().is_empty() || !next.password().is_empty())
                        {
                            return Err(NetError::Cors);
                        }
                        for name in ["authorization", "cookie", "cookie2"] {
                            remove(&mut author, name);
                        }
                        if cross {
                            wire_origin = Origin::opaque();
                        }
                    }
                    if (res.status == 303 && wire.method != "HEAD" && wire.method != "GET")
                        || (matches!(res.status, 301 | 302) && wire.method == "POST")
                    {
                        wire.method = "GET".into();
                        wire.body.clear();
                        for name in [
                            "content-type",
                            "content-language",
                            "content-location",
                            "content-encoding",
                        ] {
                            remove(&mut author, name);
                        }
                    }
                    if let Some(hop) = diag.as_deref_mut() {
                        hop.success();
                        hop.advance(&wire.method, &next);
                    }
                    url_list.push(next.clone());
                    wire.url = next;
                    redirects += 1;
                    continue;
                }
            }
            let RawHttpResponse {
                status,
                mut headers,
                mut body,
            } = res;
            let body = if manual_redirect || wire.method == "HEAD" || matches!(status, 204 | 205 | 304) {
                vec![]
            } else {
                if values(&headers, "transfer-encoding").next().is_none() {
                    if let Some(len) = parse_content_length(&headers)? {
                        if body.len() > len {
                            body.truncate(len);
                        }
                    }
                }
                let coding = values(&headers, "content-encoding").collect::<Vec<_>>().join(",");
                decode_body(body, &coding, self.limits.max_decompressed_bytes)?
            };
            filter_response(&mut headers, cors_chain, credentials);
            return Ok(FetchResponse {
                status,
                url: wire.url,
                headers,
                body,
                redirected: redirects > 0,
                manual_redirect,
                url_list,
                cross_origin_chain: !origin_chain,
            });
        }
    }
}
