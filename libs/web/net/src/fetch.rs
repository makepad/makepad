use crate::{
    client::{accept_encoding, compute_referrer, is_potentially_trustworthy, mode_token},
    cors::{check_origin, filter_response, Preflights},
    decode::decode_body,
    http::{check_headers, remove, single, token, values},
    schemes::fetch_local,
    BlobRegistry, ClientProfile, CookieJar, CredentialsMode, Headers, NetError, NetLimits,
    NetTransport, Origin, RawHttpRequest, RawHttpResponse, ReferrerPolicy, RequestDestination,
    RequestMode, SharedCookieJar, SocketTransport, Url,
};

use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct FetchRequest {
    pub url: Url,
    pub method: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub origin: Option<Origin>,
    pub mode: RequestMode,
    pub credentials: CredentialsMode,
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
}
pub struct FetchClient<T: NetTransport = SocketTransport> {
    pub transport: T,
    pub cookies: CookieJar,
    pub blobs: BlobRegistry,
    pub limits: NetLimits,
    pub profile: ClientProfile,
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
            preflights: Table::Exclusive(&mut self.preflights),
        }.execute(req, meta)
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
        Self { transport, limits, cookies, profile, blobs: Mutex::default(), preflights: Mutex::default() }
    }

    pub fn fetch(&self, req: FetchRequest) -> Result<FetchResponse, NetError> {
        let meta = FetchMetadata::default_for(&req);
        self.fetch_with_meta(req, meta)
    }

    pub fn fetch_with_meta(&self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        Fetch {
            transport: &self.transport, limits: &self.limits, profile: &self.profile,
            cookies: CookieStore::Shared(&self.cookies), blobs: Table::Shared(&self.blobs),
            preflights: Table::Shared(&self.preflights),
        }.execute(req, meta)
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
    preflights: Table<'a, Preflights>,
}

fn forbidden_method(method: &str) -> bool {
    ["CONNECT", "TRACE", "TRACK"].iter().any(|m| method.eq_ignore_ascii_case(m))
}

impl<T: NetTransport> Fetch<'_, T> {
    fn execute(&mut self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        let FetchRequest {
            url,
            mut method,
            headers: mut author,
            body,
            origin,
            mode,
            credentials,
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
            let k = k.to_ascii_lowercase();
            if matches!(
                k.as_str(),
                "host"
                    | "accept-charset"
                    | "date"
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
            ) || k.starts_with("sec-")
                || k.starts_with("proxy-")
                || (mode != RequestMode::Navigate && matches!(k.as_str(), "cookie" | "cookie2"))
                || (matches!(k.as_str(), "x-http-method" | "x-http-method-override" | "x-method-override")
                    && v.split(',').any(|m| forbidden_method(m.trim_matches([' ', '\t']))))
            {
                return Err(NetError::InvalidHttp("forbidden fetch header"));
            }
        }
        let FetchMetadata { destination, mut referrer, mut referrer_policy, user_activated } = meta;
        let browser_initiated = origin.is_none() && referrer.is_none() && mode == RequestMode::Navigate;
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
        let mut redirects = 0;
        let mut cors_chain = false;
        let mut origin_chain = true;
        let mut site_chain = true;
        loop {
            let target = wire.url.origin();
            let cross = !document.same_origin(&target);
            let http = matches!(wire.url.scheme(), "http" | "https");
            if mode == RequestMode::SameOrigin && cross {
                return Err(NetError::Cors);
            }
            cors_chain |= http && mode == RequestMode::Cors && cross;
            origin_chain &= !cross;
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
                // Only author headers decide the preflight: run it before any
                // browser-managed header joins the request.
                if cors_chain {
                    let missing = self.preflights.with(|cache| cache.missing(&wire, &wire_origin, credentials));
                    if let Some(key) = missing {
                        if let Some(expiry) = key.request(
                            self.transport, &wire, &wire_origin, credentials, self.limits,
                            self.profile, sec_fetch_site,
                        )? {
                            self.preflights.with(|cache| cache.record(key, expiry));
                        }
                    }
                }
                // Referrer Policy §8.3 runs again on every hop.
                let referer = referrer.as_ref().and_then(|r| compute_referrer(r, &wire.url, referrer_policy));
                self.push_browser_headers(&mut wire, BrowserHeaders {
                    destination,
                    mode,
                    sec_fetch_site,
                    user_activated,
                    referer,
                });
                if cors_chain || !matches!(wire.method.as_str(), "GET" | "HEAD") {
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
                    let value = if withhold { "null".into() } else { wire_origin.to_string() };
                    wire.headers.push(("Origin".into(), value));
                }
                if send_credentials {
                    let lax_navigation = mode == RequestMode::Navigate
                        && matches!(wire.method.as_str(), "GET" | "HEAD" | "OPTIONS");
                    let cookies = self.cookies.with(|jar| jar.select_mut(
                        &wire.url,
                        true,
                        site_chain,
                        lax_navigation,
                        makepad_civil_time::now_secs(),
                    ));
                    if !cookies.is_empty() && values(&wire.headers, "cookie").next().is_none() {
                        wire.headers.push(("Cookie".into(), cookies));
                    }
                } else {
                    remove(&mut wire.headers, "cookie");
                    remove(&mut wire.headers, "cookie2");
                }
                let res = self.transport.round_trip(&wire, self.limits)?;
                check_headers(&res.headers, self.limits)?;
                if res.body.len() > self.limits.max_body_bytes {
                    return Err(NetError::ResponseTooLarge);
                }
                if send_credentials {
                    let mut stored = false;
                    for field in values(&res.headers, "set-cookie") {
                        stored |= self.cookies.with(|jar| jar.set_from_response(
                            &wire.url,
                            field,
                            site_chain || mode == RequestMode::Navigate,
                        ));
                    }
                    if stored {
                        self.cookies.flush();
                    }
                }
                if cors_chain {
                    check_origin(&res.headers, &wire_origin, credentials)?;
                }
                res
            } else {
                if !matches!(wire.method.as_str(), "GET" | "HEAD") {
                    return Err(NetError::UnsupportedScheme);
                }
                if wire.url.scheme() == "blob" {
                    self.blobs.with(|blobs| fetch_local(&wire.url, &document, blobs, self.limits))?
                } else {
                    fetch_local(&wire.url, &document, &BlobRegistry::default(), self.limits)?
                }
            };
            if matches!(res.status, 301 | 302 | 303 | 307 | 308) {
                if let Some(location) = single(&res.headers, "location")? {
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
                    wire.url = next;
                    redirects += 1;
                    continue;
                }
            }
            let RawHttpResponse {
                status,
                mut headers,
                body,
            } = res;
            let body = if wire.method == "HEAD" || matches!(status, 204 | 205 | 304) {
                vec![]
            } else {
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
            });
        }
    }
}

struct BrowserHeaders<'a> {
    destination: RequestDestination,
    mode: RequestMode,
    sec_fetch_site: &'a str,
    user_activated: bool,
    referer: Option<String>,
}

impl<T: NetTransport> Fetch<'_, T> {
    /// Safari's browser-managed request headers. An author-set field of the
    /// same name wins; `Accept-Encoding` and `Sec-` names are browser-only.
    fn push_browser_headers(&self, wire: &mut RawHttpRequest, h: BrowserHeaders) {
        let profile = self.profile;
        let mut push = |name: &str, value: &str| {
            if values(&wire.headers, name).next().is_none() {
                wire.headers.push((name.into(), value.into()));
            }
        };
        if !profile.user_agent.is_empty() {
            push("User-Agent", &profile.user_agent);
        }
        push("Accept", h.destination.accept());
        if !profile.accept_language.is_empty() {
            push("Accept-Language", &profile.accept_language);
        }
        if h.destination == RequestDestination::Document {
            push("Upgrade-Insecure-Requests", "1");
        }
        if let Some(referer) = &h.referer {
            push("Referer", referer);
        }
        let encoding = if values(&wire.headers, "range").next().is_some() {
            "identity"
        } else {
            accept_encoding(&wire.url)
        };
        wire.headers.push(("Accept-Encoding".into(), encoding.into()));
        if profile.send_fetch_metadata && is_potentially_trustworthy(&wire.url) {
            wire.headers.push(("Sec-Fetch-Dest".into(), h.destination.as_str().into()));
            wire.headers.push(("Sec-Fetch-Mode".into(), mode_token(h.mode).into()));
            wire.headers.push(("Sec-Fetch-Site".into(), h.sec_fetch_site.into()));
            if h.mode == RequestMode::Navigate && h.user_activated {
                wire.headers.push(("Sec-Fetch-User".into(), "?1".into()));
            }
        }
    }
}
