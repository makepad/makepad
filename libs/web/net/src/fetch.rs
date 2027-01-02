#![forbid(unsafe_code)]

use crate::{
    client::{compute_referrer, is_potentially_trustworthy, AcceptedHints, BrowserHeaders, WireProfile},
    cookies::SiteContext,
    cors::{check_origin, filter_response, Preflights},
    decode::{decode_body, decode_offered, needs_dictionary},
    http::{
        check_headers, content_coding, header_items, header_name_in, parse_content_length, remove_fields,
        reserved_header, single, token, values, CREDENTIAL_FIELDS,
    },
    http_cache::{self, CacheKey, CacheStats, HttpCache, Lookup},
    origin::StorageKey,
    schemes::fetch_local,
    tls_stream::{initiator, with_initiator, AddressSpace},
    BlobRegistry, ClientDisplay, ClientProfile, CookieJar, CredentialsMode, Headers, HttpProtocol, NetError, NetLimits,
    NetTiming, NetTransport, NetworkContext, Origin, RawHttpRequest, RawHttpResponse, ReferrerPolicy, RequestDestination,
    RequestMode, SharedCookieJar, SocketTransport, Url,
};

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Request fields that make a request conditional.
const CONDITIONAL_HEADERS: [&str; 5] =
    ["if-modified-since", "if-none-match", "if-unmodified-since", "if-match", "if-range"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RedirectMode {
    #[default]
    Follow,
    Error,
    Manual,
}

/// WHATWG Fetch "request cache mode": how a request may use the HTTP cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CacheMode {
    /// A fresh stored response answers; a stale one is revalidated.
    #[default]
    Default,
    /// The cache is neither read nor written.
    NoStore,
    /// Not read; the network's answer is stored.
    Reload,
    /// A stored response is always revalidated.
    NoCache,
    /// Any stored response answers, stale ones included.
    ForceCache,
    /// Only a stored response may answer, stale ones included.
    OnlyIfCached,
}

thread_local! {
    static TOP_LEVEL: RefCell<Option<Origin>> = const { RefCell::new(None) };
}

/// Runs `f`, whose fetches on this thread are made by a document in the top-level browsing
/// context of `top_level`: RFC 6265bis judges their SameSite cookies by its site, and CHIPS
/// keys their partitioned cookies by it. `None`: each request's own document stands for it. A
/// top-level navigation's is always the URL it loads.
pub fn with_top_level_site<R>(top_level: Option<Origin>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Origin>);
    impl Drop for Restore {
        fn drop(&mut self) { TOP_LEVEL.set(self.0.take()); }
    }
    let _restore = Restore(TOP_LEVEL.replace(top_level));
    f()
}

/// A `Location` field holds bytes, one `char` each here: those above ASCII are escaped as
/// bytes, so URL parsing does not encode them a second time.
fn escape_location(location: &str) -> std::borrow::Cow<'_, str> {
    if location.chars().all(|c| c.is_ascii() || c > '\u{ff}') {
        return location.into();
    }
    location.chars().map(|c| match u8::try_from(c) {
        Ok(byte) if !byte.is_ascii() => format!("%{byte:02X}"),
        _ => c.to_string(),
    }).collect::<String>().into()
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
    /// The top-level context of this request when a client hosts multiple windows.
    pub top_level: Option<Origin>,
    /// The URL of the document that makes the request (its referrer source).
    pub referrer: Option<Url>,
    pub referrer_policy: ReferrerPolicy,
    /// A navigation the user started (typed address, link click, form).
    pub user_activated: bool,
    /// The initiating document's `Cross-Origin-Embedder-Policy` (COEP).
    pub embedder_policy: crate::security_headers::CrossOriginEmbedderPolicy,
    /// What the client shows as the request is sent, for the display client hints. A
    /// `Vary` on those hints keeps each display's cached variant apart.
    pub display: ClientDisplay,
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
            top_level: None,
            referrer: None,
            referrer_policy: ReferrerPolicy::default(),
            user_activated: is_nav && req.origin.is_none(),
            embedder_policy: crate::security_headers::CrossOriginEmbedderPolicy::UnsafeNone,
            display: ClientDisplay::default(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct FetchResponse {
    pub url: Url,
    pub status: u16,
    /// See [`RawHttpResponse::status_text`].
    pub status_text: Option<String>,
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
    /// Connected address of the last hop. Local and cached responses have no peer.
    pub peer_ip: Option<std::net::IpAddr>,
    pub request_headers: Headers,
    /// Unfiltered response headers as received on the wire (for DevTools).
    pub raw_response_headers: Headers,
    /// Fetch's timing allow failed flag, sticky across redirects. Resource
    /// Timing consumers must withhold detailed phases and sizes when set.
    pub timing_allow_failed: bool,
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
/// Session preferences live independently of response cache entries. Use the
/// cache's entry budget, dropping the least recently used opt-in on overflow.
#[derive(Debug, Default)]
pub(crate) struct ClientHintStore {
    origins: HashMap<Origin, (AcceptedHints, u64)>,
    tick: u64,
}

impl ClientHintStore {
    fn get(&mut self, origin: &Origin) -> AcceptedHints {
        let Some((hints, used)) = self.origins.get_mut(origin) else { return AcceptedHints::default() };
        self.tick += 1;
        *used = self.tick;
        *hints
    }

    fn replace(&mut self, origin: &Origin, hints: AcceptedHints) {
        if hints == AcceptedHints::default() {
            self.origins.remove(origin);
            return;
        }
        self.tick += 1;
        self.origins.insert(origin.clone(), (hints, self.tick));
        if self.origins.len() > http_cache::DEFAULT_CACHE_MAX_ENTRIES {
            if let Some((oldest, _)) = self.origins.iter().min_by_key(|(_, (_, tick))| *tick) {
                let oldest = oldest.clone();
                self.origins.remove(&oldest);
            }
        }
    }

    /// Forgets what every origin on `host` asked for.
    pub(crate) fn clear_for_host(&mut self, host: &str) {
        self.origins.retain(|origin, _| !matches!(origin, Origin::Tuple { host: h, .. } if h == host));
    }
}

#[test]
fn client_hint_budget_evicts_the_coldest_origin() {
    let mut store = ClientHintStore::default();
    let origin = |port: usize| Origin::Tuple {
        scheme: "https".into(), host: "hints.test".into(), port: port as u16,
    };
    let grant = AcceptedHints::from_response(&vec![("Accept-CH".into(), "Sec-CH-UA-Arch".into())], true).unwrap();
    for port in 1..=http_cache::DEFAULT_CACHE_MAX_ENTRIES {
        store.replace(&origin(port), grant);
    }
    assert!(store.get(&origin(1)) == grant);
    store.replace(&origin(http_cache::DEFAULT_CACHE_MAX_ENTRIES + 1), grant);
    assert_eq!(store.origins.len(), http_cache::DEFAULT_CACHE_MAX_ENTRIES);
    assert!(store.get(&origin(1)) == grant);
    assert!(store.get(&origin(2)) == AcceptedHints::default());
}

/// The address space the documents of each origin came from, which decides how close to the user
/// their requests may reach.
#[derive(Default)]
pub struct AddressSpaces {
    unrestricted: bool,
    seen: Mutex<HashMap<Origin, AddressSpace>>,
}

impl AddressSpaces {
    /// Lets every document reach every address: for a client whose transport serves or chooses
    /// what it connects to itself, as that of a test does.
    pub fn unrestricted() -> Self {
        Self { unrestricted: true, ..Self::default() }
    }

    /// The address space of `origin`'s documents; of one nothing is known of, the public one.
    pub fn of(&self, origin: &Origin) -> AddressSpace {
        if self.unrestricted { return AddressSpace::Local; }
        let Origin::Tuple { host, .. } = origin else { return AddressSpace::Public };
        literal_space(host).or_else(|| self.served(origin)).unwrap_or(AddressSpace::Public)
    }

    /// The address space `origin`'s documents were served from, once there were any.
    fn served(&self, origin: &Origin) -> Option<AddressSpace> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).get(origin).copied()
    }

    /// Notes that `peer` answered a navigation to `origin`. An origin once served from the public
    /// network stays public: its name may point into the local one the next time, while its first
    /// documents still run.
    fn answered(&self, origin: &Origin, peer: std::net::IpAddr) {
        let Origin::Tuple { host, .. } = origin else { return };
        if self.unrestricted || literal_space(host).is_some() { return; }
        let space = AddressSpace::of(peer);
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).entry(origin.clone())
            .and_modify(|seen| *seen = space.max(*seen)).or_insert(space);
    }
}

/// The address space of a host that is an address, or a name only this machine answers to.
fn literal_space(host: &str) -> Option<AddressSpace> {
    let name = host.strip_suffix('.').unwrap_or(host);
    if name == "localhost" || name.ends_with(".localhost") { return Some(AddressSpace::Local); }
    host.trim_start_matches('[').trim_end_matches(']').parse().ok().map(AddressSpace::of)
}

pub struct FetchClient<T: NetTransport = SocketTransport> {
    pub transport: T,
    pub cookies: CookieJar,
    pub blobs: BlobRegistry,
    pub limits: NetLimits,
    pub profile: ClientProfile,
    cache: HttpCache,
    preflights: Preflights,
    spaces: AddressSpaces,
    network: Arc<NetworkContext>,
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
            spaces: AddressSpaces::default(),
            network: Arc::default(),
        }
    }

    pub fn fetch(&mut self, req: FetchRequest) -> Result<FetchResponse, NetError> {
        let meta = FetchMetadata::default_for(&req);
        self.fetch_with_meta(req, meta)
    }

    pub fn fetch_with_meta(&mut self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        self.run(CacheMode::Default).execute(req, meta)
    }

    /// [`fetch`](Self::fetch) under the request cache mode `cache_mode`.
    pub fn fetch_with_cache_mode(&mut self, req: FetchRequest, cache_mode: CacheMode) -> Result<FetchResponse, NetError> {
        let meta = FetchMetadata::default_for(&req);
        self.run(cache_mode).execute(req, meta)
    }

    fn run(&mut self, cache_mode: CacheMode) -> Fetch<'_, T> {
        Fetch {
            transport: &self.transport, limits: &self.limits, profile: &self.profile,
            cookies: CookieStore::Exclusive(&mut self.cookies), blobs: Table::Exclusive(&mut self.blobs),
            cache: Table::Exclusive(&mut self.cache), preflights: Table::Exclusive(&mut self.preflights),
            spaces: &self.spaces, network: &self.network, detail: None, cache_mode,
            allow_redirect: None, served_stale: None,
        }
    }

    /// The HTTP cache's counters and size.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Drops every response in the HTTP cache.
    pub fn clear_cache(&mut self) {
        self.network.clear_alternatives(None);
        self.cache.clear();
    }
}

fn protection_space(url: &Url) -> String {
    let path = url.path();
    format!("{}{}", url.origin(), &path[..path.rfind('/').map_or(0, |at| at + 1)])
}

/// A fetch client for concurrent workers. The transport runs outside all table locks.
pub struct SharedFetchClient<T: NetTransport = SocketTransport> {
    pub transport: T,
    /// May be shared with other clients (every tab of a profile).
    pub cookies: Arc<SharedCookieJar>,
    pub blobs: Mutex<BlobRegistry>,
    pub limits: NetLimits,
    pub profile: ClientProfile,
    cache: Arc<Mutex<HttpCache>>,
    preflights: Mutex<Preflights>,
    /// The `Authorization` a Basic challenge last accepted, per origin and directory.
    logins: Mutex<HashMap<String, String>>,
    /// Requests a stale response answered, waiting for [`Self::revalidate_stale`], with the
    /// top-level site they were made under.
    stale: Mutex<Vec<(FetchRequest, FetchMetadata, Option<Origin>)>>,
    /// Shared with the clients made for a single request of the same documents.
    spaces: Arc<AddressSpaces>,
    /// The connections of every client with these cookies.
    network: Arc<NetworkContext>,
}

impl<T: NetTransport> SharedFetchClient<T> {
    pub fn new(transport: T, limits: NetLimits) -> Self {
        Self::with_cookies_and_profile(transport, limits, Arc::default(), ClientProfile::default())
    }

    /// The credentials remembered for `url`'s protection space, its directory.
    pub fn remembered_login(&self, url: &Url) -> Option<String> {
        self.logins.lock().unwrap_or_else(|e| e.into_inner()).get(&protection_space(url)).cloned()
    }

    /// The context this client's connections live in. Whatever else its documents open, a
    /// WebSocket for one, belongs there too ([`NetworkContext::enter`]).
    pub fn network(&self) -> &Arc<NetworkContext> { &self.network }

    /// Keeps `authorization`, which answered a challenge at `url`.
    pub fn remember_login(&self, url: &Url, authorization: String) {
        self.logins.lock().unwrap_or_else(|e| e.into_inner()).insert(protection_space(url), authorization);
    }

    pub fn with_cookies_and_profile(
        transport: T,
        limits: NetLimits,
        cookies: Arc<SharedCookieJar>,
        profile: ClientProfile,
    ) -> Self {
        let network = NetworkContext::of(&cookies);
        Self {
            transport, limits, cookies, profile, network, blobs: Mutex::default(), cache: Arc::default(),
            preflights: Mutex::default(), logins: Mutex::default(), stale: Mutex::default(), spaces: Arc::default(),
        }
    }

    pub fn with_address_spaces(mut self, spaces: Arc<AddressSpaces>) -> Self {
        self.spaces = spaces;
        self
    }

    pub fn address_spaces(&self) -> &Arc<AddressSpaces> {
        &self.spaces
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
        self.fetch_with_cache_mode_detailed(req, meta, CacheMode::Default)
    }

    /// [`fetch_with_meta_detailed`](Self::fetch_with_meta_detailed) under `cache_mode`.
    pub fn fetch_with_cache_mode_detailed(
        &self,
        req: FetchRequest,
        meta: FetchMetadata,
        cache_mode: CacheMode,
    ) -> Result<DetailedFetchResponse, NetError> {
        self.fetch_with_redirect_check_detailed(req, meta, cache_mode, &|_| true)
    }

    /// [`Self::fetch_with_cache_mode_detailed`] that asks `allow` about the URL of every redirect
    /// before it follows it: a document's policies (CSP, mixed content) hold for each hop.
    pub fn fetch_with_redirect_check_detailed(
        &self,
        req: FetchRequest,
        meta: FetchMetadata,
        cache_mode: CacheMode,
        allow: &dyn Fn(&Url) -> bool,
    ) -> Result<DetailedFetchResponse, NetError> {
        self.fetch_detailed(req, meta, cache_mode, allow, None).map(|(detail, _)| detail)
    }

    /// Run Fetch with a transport that returns only the response head.
    /// A fresh hit or 304 supplies a complete body and no pending write.
    pub fn fetch_stream_head(
        &self,
        req: FetchRequest,
        meta: FetchMetadata,
        cache_mode: CacheMode,
        allow: &dyn Fn(&Url) -> bool,
    ) -> Result<(DetailedFetchResponse, Option<Box<http_cache::StreamCacheWrite>>), NetError> {
        self.fetch_detailed(req, meta, cache_mode, allow, Some(self.cache.clone()))
    }

    fn fetch_detailed(
        &self,
        req: FetchRequest,
        meta: FetchMetadata,
        cache_mode: CacheMode,
        allow: &dyn Fn(&Url) -> bool,
        stream_cache: Option<Arc<Mutex<HttpCache>>>,
    ) -> Result<(DetailedFetchResponse, Option<Box<http_cache::StreamCacheWrite>>), NetError> {
        let mut detail = WireDetail { stream_cache, ..WireDetail::default() };
        let again = (req.method == "GET" && cache_mode == CacheMode::Default).then(|| (req.clone(), meta.clone()));
        let mut served_stale = false;
        let mut run = self.run(Some(&mut detail));
        run.cache_mode = cache_mode;
        run.allow_redirect = Some(allow);
        run.served_stale = again.is_some().then_some(&mut served_stale);
        let response = run.execute(req, meta)?;
        if let Some((request, meta)) = again.filter(|_| served_stale) {
            let mut stale = self.stale.lock().unwrap_or_else(|e| e.into_inner());
            let top = TOP_LEVEL.with_borrow(Clone::clone);
            if !stale.iter().any(|(queued, settings, site)| queued.url == request.url && queued.origin == request.origin
                && settings.top_level.as_ref().or(site.as_ref()) == meta.top_level.as_ref().or(top.as_ref())) {
                stale.push((request, meta, top));
            }
        }
        let redirect_count = response.url_list.len().saturating_sub(1).min(u8::MAX as usize) as u8;
        let WireDetail { timing, peer_ip, request_headers, raw_response_headers, timing_allow_failed, pending, .. } = detail;
        Ok((DetailedFetchResponse { response, timing, peer_ip, request_headers, raw_response_headers, timing_allow_failed, redirect_count }, pending))
    }

    pub fn fetch_with_meta(&self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        self.run(None).execute(req, meta)
    }

    /// Fetches again what stale responses answered (RFC 5861), refreshing the cache. Call it
    /// once the answer has been handed on; it blocks for the round trips.
    pub fn revalidate_stale(&self) {
        let queued = std::mem::take(&mut *self.stale.lock().unwrap_or_else(|e| e.into_inner()));
        for (request, meta, top_level) in queued {
            let mut run = self.run(None);
            run.cache_mode = CacheMode::NoCache;
            // A failure leaves the next request to ask the server itself.
            let _ = with_top_level_site(top_level, || run.execute(request, meta));
        }
    }

    /// The HTTP cache's counters and size.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).stats()
    }

    /// Drops every response in the HTTP cache.
    pub fn clear_cache(&self) {
        self.network.clear_alternatives(None);
        self.network.enter(|| self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear());
    }

    fn run<'a>(&'a self, detail: Option<&'a mut WireDetail>) -> Fetch<'a, T> {
        Fetch {
            transport: &self.transport, limits: &self.limits, profile: &self.profile,
            cookies: CookieStore::Shared(&self.cookies), blobs: Table::Shared(&self.blobs),
            cache: Table::Shared(&self.cache), preflights: Table::Shared(&self.preflights),
            spaces: &self.spaces, network: &self.network, detail, cache_mode: CacheMode::Default,
            allow_redirect: None, served_stale: None,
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
    spaces: &'a AddressSpaces,
    network: &'a Arc<NetworkContext>,
    /// Where a detailed fetch records its wire exchange; `None` reads no clock.
    detail: Option<&'a mut WireDetail>,
    cache_mode: CacheMode,
    /// Whether a redirect to the URL may be followed.
    allow_redirect: Option<&'a dyn Fn(&Url) -> bool>,
    /// Set when a stale response answered and is to be revalidated; `None` for a client
    /// that cannot revalidate afterwards.
    served_stale: Option<&'a mut bool>,
}

#[derive(Default)]
struct WireDetail {
    stream_cache: Option<Arc<Mutex<HttpCache>>>,
    pending: Option<Box<http_cache::StreamCacheWrite>>,
    timing_allow_failed: bool,
    timing: NetTiming,
    peer_ip: Option<std::net::IpAddr>,
    request_headers: Headers,
    raw_response_headers: Headers,
}

impl WireDetail {
    fn hop(&mut self, timing: NetTiming, peer_ip: Option<std::net::IpAddr>, request: &Headers, response: &Headers) {
        self.pending = None;
        self.timing.add_hop(timing);
        self.peer_ip = peer_ip;
        self.request_headers.clone_from(request);
        self.raw_response_headers.clone_from(response);
    }
}

fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || !url.password().is_empty()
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
    checked_method(method).map(str::to_owned)
}

pub(crate) fn checked_method(method: &str) -> Result<&str, NetError> {
    if !token(method) {
        return Err(NetError::InvalidHttp("invalid method"));
    }
    if is_forbidden_method(method) {
        return Err(NetError::InvalidHttp("forbidden fetch method"));
    }
    let standard = ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"]
        .into_iter().find(|name| name.eq_ignore_ascii_case(method));
    Ok(standard.unwrap_or(method))
}

/// True if `name` is a WHATWG Fetch §2.2.2 forbidden response-header name
/// (`Set-Cookie`, `Set-Cookie2`).
pub fn is_forbidden_response_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("set-cookie") || name.eq_ignore_ascii_case("set-cookie2")
}

/// True if `(name, value)` is a WHATWG Fetch §2.2.2 forbidden request-header.
pub fn is_forbidden_request_header(name: &str, value: &str) -> bool {
    let prefixed = |prefix: &str| {
        name.get(..prefix.len()).is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    };
    reserved_header(name) || header_name_in(name, &[
        "accept-charset",
        "available-dictionary",
        "date",
        "dictionary-id",
        "dnt",
        "keep-alive",
        "referer",
        "set-cookie",
        "via",
        "origin",
        "accept-encoding",
        "access-control-request-method",
        "access-control-request-headers",
        "cookie",
        "cookie2",
    ]) || prefixed("sec-") || prefixed("proxy-")
        || (header_name_in(name, &["x-http-method", "x-http-method-override", "x-method-override"])
            && header_items(value).any(is_forbidden_method))
}

/// Discard bytes past the declared message boundary and report premature EOF.
pub(crate) fn trim_to_length(headers: &Headers, body: &mut Vec<u8>) -> Result<bool, NetError> {
    if values(headers, "transfer-encoding").next().is_none() {
        if let Some(len) = parse_content_length(headers)? {
            body.truncate(len);
            return Ok(body.len() < len);
        }
    }
    Ok(false)
}

impl<T: NetTransport> Fetch<'_, T> {
    fn execute(&mut self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        let space = initiator().unwrap_or_else(|| self.initiator_space(&req, &meta));
        self.network.enter(|| with_initiator(space, || self.execute_logged(req, meta)))
    }

    /// The address space of the document that asks. A top-level navigation may go anywhere, but
    /// for the origins [`Self::execute_inner`] holds to theirs: what asked for it cannot read a
    /// document of another origin.
    fn initiator_space(&self, req: &FetchRequest, meta: &FetchMetadata) -> AddressSpace {
        if req.mode == RequestMode::Navigate && meta.destination == RequestDestination::Document { return AddressSpace::Local; }
        let document = req.origin.clone().or_else(|| meta.referrer.as_ref().map(Url::origin));
        self.spaces.of(&document.unwrap_or_else(Origin::opaque))
    }

    fn execute_logged(&mut self, req: FetchRequest, meta: FetchMetadata) -> Result<FetchResponse, NetError> {
        if !crate::diag::diag_enabled() { return self.execute_inner(req, meta, None); }
        let mut hop = crate::diag::Hop::new(&req, &meta);
        let result = self.execute_inner(req, meta, Some(&mut hop));
        match &result { Ok(_) => hop.success(), Err(e) => hop.error(e) }
        result
    }

    fn execute_inner(&mut self, req: FetchRequest, meta: FetchMetadata, mut diag: Option<&mut crate::diag::Hop>) -> Result<FetchResponse, NetError> {
        let FetchRequest {
            url,
            method,
            headers: mut author,
            body,
            origin,
            mode,
            credentials,
            redirect,
        } = req;
        let normalized = checked_method(&method)?;
        let method = if normalized == method { method } else { normalized.to_owned() };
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
        let FetchMetadata { destination, top_level, mut referrer, mut referrer_policy, user_activated, embedder_policy, display } = meta;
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
        // RFC 6265bis §5.2.1: a nested document's "site for cookies" is its top-level site, or
        // none when the document is cross-site with it, which makes every request of it cross-site.
        let top_level_site = top_level.or_else(|| TOP_LEVEL.with_borrow(Clone::clone)).filter(|_| !top_level_navigation);
        let mut cookie_chain = top_level_site.as_ref()
            .is_none_or(|top| self.cookies.with(|jar| jar.same_site(&document, top)));
        // A page may only embed a URL with credentials when it was loaded with the same ones; a load
        // that names no page is let through. The script APIs check theirs before they get here.
        if mode != RequestMode::Navigate && destination != RequestDestination::Empty && has_credentials(&url)
            && referrer.as_ref().is_some_and(|page| !page.origin().same_origin(&url.origin())
                || page.username() != url.username() || page.password() != url.password())
        {
            return Err(NetError::InvalidHttp("embedded credentials"));
        }
        let mut wire_origin = document.clone();
        let mut wire = RawHttpRequest {
            method: method.into(),
            url,
            headers: vec![],
            body,
        };
        let ranged = values(&author, "range").next().is_some();
        let mut url_list = vec![wire.url.clone()];
        let mut redirects = 0;
        // A critical hint can restart a navigation once per origin, even across redirects.
        let mut restarted = Vec::new();
        let mut retry = false;
        let mut cors_chain = false;
        let mut origin_chain = true;
        let mut site_chain = true;
        loop {
            let target = wire.url.origin();
            let top_level = match &top_level_site {
                Some(top) => top,
                None if top_level_navigation => &target,
                None => &document,
            };
            let cross = !document.same_origin(&target);
            let http = matches!(wire.url.scheme(), "http" | "https");
            let is_direct_data = wire.url.scheme() == "data" && redirects == 0;
            if mode == RequestMode::SameOrigin && cross && !is_direct_data {
                return Err(NetError::Cors);
            }
            // Fetch §4.1: an opaque response cannot report a redirect it did not follow.
            if mode == RequestMode::NoCors && cross && !is_direct_data && redirect != RedirectMode::Follow {
                return Err(NetError::Cors);
            }
            if http && mode == RequestMode::Cors && redirects == 0 && has_credentials(&wire.url) {
                return Err(NetError::Cors);
            }
            cors_chain |= http && mode == RequestMode::Cors && cross;
            origin_chain &= !cross || is_direct_data;
            // Fetch Metadata and CORP judge each hop by the requesting document; SameSite cookies
            // by its top-level site, except on a top-level navigation, whose initiator decides.
            let (site_hop, cookie_hop) = self.cookies.with(|jar| {
                let site_hop = jar.same_site(&document, &target);
                (site_hop, if top_level_navigation { site_hop } else { jar.same_site(top_level, &target) })
            });
            site_chain &= site_hop;
            cookie_chain &= cookie_hop;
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
            // COEP `credentialless` omits credentials on cross-origin `no-cors` subresource requests.
            let credentialless_strip = embedder_policy == crate::security_headers::CrossOriginEmbedderPolicy::Credentialless
                && mode == RequestMode::NoCors
                && cross;
            let send_credentials = !credentialless_strip
                && (credentials == CredentialsMode::Include
                    || (credentials == CredentialsMode::SameOrigin && origin_chain));
            wire.headers.clone_from(&author);
            let mut truncated = false;
            // The body's codings are already undone, whatever its `Content-Encoding` says.
            let mut decoded = false;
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
                        .with(|cache| cache.missing(&wire, &wire_origin, credentials, self.profile.wire_profile));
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
                // Chrome also names the origin on an element's same-origin CORS request.
                let element_cors = self.profile.wire_profile == WireProfile::ChromiumMacOs
                    && mode == RequestMode::Cors && destination != RequestDestination::Empty;
                let origin = if cors_chain || element_cors || !matches!(wire.method.as_str(), "GET" | "HEAD") {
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
                    // RFC 6265bis §5.8.3.2: SameSite=Lax rides along cross-site only on a top-level
                    // navigation, by an unsafe method only when young and without a SameSite
                    // attribute; a nested one (an iframe) sends SameSite=None only.
                    let context = if cookie_chain {
                        SiteContext::SameSite
                    } else if !top_level_navigation {
                        SiteContext::CrossSite
                    } else if matches!(wire.method.as_str(), "GET" | "HEAD" | "OPTIONS") {
                        SiteContext::LaxNavigation
                    } else {
                        SiteContext::UnsafeNavigation
                    };
                    let cookies = self.cookies.with(|jar| jar.select_mut(
                        &wire.url,
                        top_level,
                        context,
                        makepad_civil_time::now_secs(), jar_names.as_mut(),
                    ));
                    (!cookies.is_empty()).then_some(cookies)
                } else {
                    remove_fields(&mut wire.headers, &["cookie", "cookie2"]);
                    None
                };
                let allow_hints = (top_level_navigation || origin_chain) && is_potentially_trustworthy(&wire.url)
                    && self.profile.wire_profile == WireProfile::ChromiumMacOs && self.profile.ua_client_hints.is_some();
                let accepted_hints = if allow_hints {
                    self.cookies.with(|jar| jar.hints.get(&target))
                } else {
                    AcceptedHints::default()
                };
                self.profile.assemble_headers(&mut wire, BrowserHeaders {
                    destination, mode, sec_fetch_site, user_activated, accepted_hints, display, redirected: redirects > 0,
                    // Chrome names the access a credentialed cross-site embed has to its cookies.
                    storage_access: !cookie_chain && send_credentials && !top_level_navigation,
                    referer: referer.as_deref(), origin: origin.as_deref(), jar_cookie: jar_cookie.as_deref(),
                });
                if log_nav {
                    crate::diag::nav_headers(&wire, jar_names.as_deref(), destination, self.profile.wire_profile);
                }
                // RFC 9111: a fresh stored response answers without a round trip; a stale one
                // goes out with its validators. Only the fields up to here select a variant.
                let conditional = wire.headers.iter().any(|(k, _)| header_name_in(k, &CONDITIONAL_HEADERS));
                // Fetch "HTTP-network-or-cache fetch": the author's own conditionals turn a
                // default request into a no-store one.
                let cache_mode = match self.cache_mode {
                    CacheMode::Default if conditional => CacheMode::NoStore,
                    mode => mode,
                };
                let partition = StorageKey::from_origins(top_level, &document);
                let mut cache_key = partition.as_ref().filter(|_| matches!(wire.method.as_str(), "GET" | "POST" | "PATCH")
                    && cache_mode != CacheMode::NoStore && http_cache::request_cacheable(&wire.headers)).map(|key| CacheKey {
                    url: wire.url.without_fragment(), partition: key.clone(), credentials, credentialed: send_credentials,
                });
                let request_time = if cache_key.is_some() { makepad_civil_time::now_secs() } else { 0 };
                // Writes can supply a representation but must always reach the server.
                let read_mode = if wire.method == "GET" && !retry { cache_mode } else { CacheMode::Reload };
                retry = false;
                let (lookup, epoch) = match &cache_key {
                    Some(key) => http_cache::lookup(|| self.cache.with(|c| c.probe(key, &wire.headers, request_time, read_mode))),
                    None => (Lookup::Miss, 0),
                };
                if cache_mode == CacheMode::OnlyIfCached && !matches!(lookup, Lookup::Fresh(_)) {
                    return Err(NetError::InvalidHttp("only-if-cached: no stored response"));
                }
                let secure = is_potentially_trustworthy(&wire.url);
                // RFC 9842: only a response the page could read is a dictionary or is compressed
                // against one. They belong to the document, which a navigation is about to make.
                // A pull reader needs the whole representation from byte zero
                // and doesn't have access to the profile's shared dictionaries.
                let streaming = self.detail.as_ref().is_some_and(|d| d.stream_cache.is_some());
                let dictionary_key = if streaming || !secure || (mode == RequestMode::NoCors && !origin_chain) {
                    None
                } else if mode == RequestMode::Navigate {
                    StorageKey::from_origins(top_level, &target)
                } else {
                    partition
                };
                let mut prefix = None;
                let (fresh, mut cached) = match lookup {
                    Lookup::Resume(stored) => {
                        if !streaming && origin_chain { prefix = Some(stored); }
                        (None, None)
                    }
                    Lookup::Fresh(hit) => (Some(hit), None),
                    Lookup::Revalidate { stored, age, .. } if self.served_stale.is_some() => {
                        if let Some(served) = self.served_stale.as_deref_mut() { *served = true; }
                        (Some(stored.with_age(age)), None)
                    }
                    Lookup::Stale { id, stored } | Lookup::Revalidate { id, stored, .. } => (None, Some((id, stored))),
                    Lookup::Miss => (None, None),
                };
                // `Vary` selects by the fields before validators and cache directives join them.
                let selecting = (cache_key.is_some() && fresh.is_none()).then(|| wire.headers.clone());
                if let Some((_, stored)) = &cached { stored.add_conditionals(&mut wire.headers); }
                // Fetch Metadata of the cache mode, for the network and intermediate caches.
                if fresh.is_none() && values(&wire.headers, "cache-control").next().is_none() {
                    let directive = match cache_mode {
                        CacheMode::NoCache => Some("max-age=0"),
                        CacheMode::NoStore | CacheMode::Reload => Some("no-cache"),
                        _ => None,
                    };
                    let pragma = directive.filter(|d| *d == "no-cache" && values(&wire.headers, "pragma").next().is_none());
                    let fields = pragma.map(|value| ("Pragma".into(), value.into())).into_iter()
                        .chain(directive.map(|value| ("Cache-Control".into(), value.into())));
                    // Chrome's network stack writes them ahead of the request's own fields.
                    let at = match self.profile.wire_profile {
                        WireProfile::ChromiumMacOs => 0,
                        WireProfile::SafariMacOs => wire.headers.len(),
                    };
                    wire.headers.splice(at..at, fields);
                }
                let offer = if let Some(partition) = dictionary_key.as_ref().filter(|_| fresh.is_none()) {
                    let now = makepad_civil_time::now_secs();
                    self.cache.with(|c| c.dictionary(partition, &wire.url, destination, send_credentials, now))
                        .filter(|offer| offer.add_to(&mut wire.headers))
                } else {
                    None
                };
                let check_access = |headers: &Headers| {
                    if cors_chain {
                        check_origin(headers, &wire_origin, credentials)?;
                    }
                    if mode == RequestMode::NoCors {
                        let corp = crate::security_headers::CrossOriginResourcePolicy::from_headers(headers);
                        if !crate::security_headers::check_corp(corp, embedder_policy, mode, false, &document, &target, site_chain) {
                            return Err(NetError::Cors);
                        }
                    }
                    Ok(())
                };
                let round_trip_res = (|| -> Result<RawHttpResponse, NetError> {
                    if let Some(mut hit) = fresh {
                        if hit.body.len() > self.limits.max_body_bytes {
                            return Err(NetError::ResponseTooLarge);
                        }
                        decoded = hit.decoded;
                        let res = hit.take_response();
                        check_headers(&res.headers, self.limits)?;
                        let local = NetTiming { protocol: HttpProtocol::Local, ..NetTiming::default() };
                        if let Some(detail) = self.detail.as_deref_mut() { detail.hop(local, None, &wire.headers, &res.headers); }
                        if let Some(hop) = diag.as_deref_mut() { hop.received(&wire, &res, local); }
                        check_access(&res.headers)?;
                        return Ok(res);
                    }
                    // RFC 9111 §5.2.1.7: nothing stored may answer, and the network is not asked.
                    if http_cache::only_if_cached(&wire.headers) {
                        return Ok(RawHttpResponse::new(504, []));
                    }
                    // A document could read another of its origin, as that of a popup: a navigation
                    // asked for by one does not follow a name that moved closer to the user.
                    let held = if top_level_navigation && !browser_initiated { self.spaces.served(&target) } else { None };
                    let space = initiator().max(held).unwrap_or(AddressSpace::Public);
                    // Resumption is partitioned by the top-level site, unless what runs this
                    // fetch already picked the partition (a page's frames share their top's).
                    let site = crate::origin::SchemefulSite::from_origin(top_level).map(Arc::new);
                    let network = self.network.clone();
                    let mut send = |req: &RawHttpRequest| with_initiator(space, || network.within_site(site.clone(), || {
                        if self.detail.is_some() || diag.is_some() || mode == RequestMode::Navigate {
                            self.transport.round_trip_with_metadata(req, self.limits).map(|(res, meta)| {
                                if let Some(peer) = meta.peer_ip.filter(|_| mode == RequestMode::Navigate) { self.spaces.answered(&target, peer); }
                                if let Some(detail) = self.detail.as_deref_mut() { detail.hop(meta.timing, meta.peer_ip, &req.headers, &res.headers); }
                                if let Some(hop) = diag.as_deref_mut() { hop.received(req, &res, meta.timing); }
                                res
                            })
                        } else { self.transport.round_trip(req, self.limits) }
                    }));
                    let resume = prefix.and_then(|part| {
                        part.resume_request(&wire, self.limits.max_body_bytes).map(|req| (part, req))
                    });
                    let answer = if let Some((part, req)) = resume {
                        match send(&req) {
                            Ok(tail) if tail.status == 206 => {
                                check_headers(&tail.headers, self.limits)?;
                                part.complete(tail).map_or_else(|| send(&wire), Ok)
                            }
                            Ok(res) if res.status == 416 => send(&wire),
                            Err(NetError::Truncated(_)) => send(&wire),
                            other => other,
                        }
                    } else { send(&wire) };
                    let mut res = match answer {
                        // A short body still has a head to answer with, but is never stored.
                        Err(NetError::Truncated(partial)) => {
                            truncated = true;
                            cache_key = None;
                            *partial
                        }
                        answer => answer?,
                    };
                    check_headers(&res.headers, self.limits)?;
                    if res.body.len() > self.limits.max_body_bytes {
                        return Err(NetError::ResponseTooLarge);
                    }
                    let coding = content_coding(&res.headers);
                    if !truncated && needs_dictionary(&coding) {
                        trim_to_length(&res.headers, &mut res.body)?;
                        match decode_offered(res.body.clone(), &coding, self.limits.max_decompressed_bytes, offer.as_ref()) {
                            Ok(body) => {
                                res.body = body;
                                decoded = true;
                            }
                            // The final decoding fails as well, once the head has been checked.
                            Err(NetError::InvalidEncoding) => cache_key = None,
                            Err(error) => return Err(error),
                        }
                    }
                    if secure {
                        let (mut clear_cookies, mut clear_cache) = (false, false);
                        for item in values(&res.headers, "clear-site-data").flat_map(header_items) {
                            clear_cookies |= matches!(item, "\"cookies\"" | "\"*\"");
                            clear_cache |= matches!(item, "\"cache\"" | "\"*\"");
                        }
                        if clear_cookies {
                            let suffixes = self.cookies.with(|jar| {
                                if send_credentials { jar.clear_site(&target, top_level); }
                                jar.suffixes.clone()
                            });
                            // Resumption would tell the site it is the same client again.
                            if let (true, Origin::Tuple { host, .. }) = (send_credentials, &target) {
                                self.network.forget_host(suffixes.registrable(host).unwrap_or(host));
                            }
                            self.cookies.flush();
                            self.cache.with(|c| c.clear_dictionaries(&target, &suffixes));
                        }
                        if clear_cache {
                            self.network.clear_alternatives(Some(&target));
                            self.cache.with(|c| c.clear_origin(&target));
                        }
                    }
                    // Only a new response can change the origin's opt-in. A
                    // cache hit or stale fields merged into a 304 cannot.
                    if allow_hints && send_credentials {
                        if let Some(hints) = AcceptedHints::from_response(&res.headers, top_level_navigation) {
                            self.cookies.with(|jar| jar.hints.replace(&target, hints));
                            retry = top_level_navigation && wire.method == "GET" && !truncated && !restarted.contains(&target)
                                && hints.needs_restart(self.profile, display, &wire.headers, &res.headers);
                        }
                    }
                    if send_credentials {
                        let mut stored = None;
                        for field in values(&res.headers, "set-cookie") {
                            let same_site = cookie_chain || top_level_navigation;
                            let outcome = self.cookies.with(|jar| {
                                let change = jar.set_from_response_for_site(&wire.url, field, same_site, top_level);
                                if change.accepted { stored = Some(jar.persistent_revision()); }
                                change
                            });
                            if diag.is_some() {
                                crate::diag::set_cookie(&wire.url, &outcome);
                            }
                        }
                        if let (CookieStore::Shared(jar), Some(revision)) = (&self.cookies, stored) {
                            // The normal session-only path need not contend with an
                            // active disk writer. New durable edits still wait here.
                            if jar.durable_revision() < revision || jar.persistence_failed() { self.cookies.flush(); }
                        }
                    } else if diag.is_some() {
                        let count = values(&res.headers, "set-cookie").count();
                        if count > 0 { crate::diag::emit(format_args!("set-cookie-skipped {} count={count} reason=credentials_omitted", crate::diag::sanitize_url(&wire.url))); }
                    }
                    // A replayed response must neither enter the cache nor refresh a stale entry.
                    if retry { return Ok(res); }
                    // The stored entry a 304 refreshes.
                    let revalidated = cached.as_ref().filter(|_| res.status == 304).map(|(id, _)| *id);
                    let res = match &mut cached {
                        Some((id, saved)) if revalidated.is_some() => {
                            if saved.body.len() > self.limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
                            let merged = http_cache::merge_304(saved, res)
                                .and_then(|merged| check_headers(&merged.headers, self.limits).map(|_| merged));
                            // A 304 that cannot refresh the entry must not pin it: the next request goes out plain.
                            if merged.is_err() { self.cache.with(|c| c.evict(*id)); }
                            decoded = saved.decoded;
                            merged?
                        }
                        _ => res,
                    };
                    let allowed = check_access(&res.headers);
                    let request = selecting.as_ref().unwrap_or(&wire.headers);
                    // A followed redirect hands its reader back before the next hop.
                    // Only a response known to be complete can be stored at headers.
                    let empty_redirect = matches!(res.status, 301 | 302 | 303 | 307 | 308)
                        && values(&res.headers, "transfer-encoding").next().is_none()
                        && matches!(parse_content_length(&res.headers), Ok(Some(0)));
                    let defer = streaming && revalidated.is_none() && !matches!(res.status, 204 | 205) && !empty_redirect;
                    let mut entry = cache_key.as_ref().filter(|_| allowed.is_ok()
                        && (!streaming || revalidated.is_some() || mode == RequestMode::Navigate || origin_chain)).and_then(|key| {
                        http_cache::Entry::new(
                            key, request, &wire, &res,
                            || match &cached {
                                Some((_, saved)) if revalidated.is_some() => Arc::clone(&saved.body),
                                _ => Arc::from(res.body.as_slice()),
                            },
                            decoded, request_time, makepad_civil_time::now_secs(),
                        )
                    });
                    if let Some((entry, partition)) = entry.as_mut().zip(dictionary_key.as_ref()) {
                        entry.offer_as_dictionary(&wire.url, partition, self.limits.max_decompressed_bytes);
                    }
                    let write = !matches!(wire.method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE");
                    let mut publish_epoch = Some(epoch);
                    if write && res.status < 400 {
                        // RFC 9111 §4.4: invalidate even if CORS hides the response.
                        let urls = http_cache::invalidated_by(&wire.url, &res.headers);
                        let complete = if defer { None } else { entry.take() };
                        publish_epoch = self.cache.with(|c| c.after_write(&urls, complete, epoch));
                    }
                    if let Some(WireDetail { stream_cache: Some(cache), pending, .. }) = self.detail.as_deref_mut().filter(|_| defer) {
                        if let Some((entry, version)) = entry.take().zip(publish_epoch) {
                            *pending = Some(Box::new(http_cache::StreamCacheWrite::new(cache.clone(), entry, request.clone(), version)));
                            return Ok(res);
                        }
                    }
                    if let Some(key) = cache_key.as_ref().filter(|_| !write) {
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
                if let Some(detail) = self.detail.as_deref_mut() { detail.hop(local, None, &wire.headers, &res.headers); }
                if let Some(hop) = diag.as_deref_mut() { hop.received(&wire, &res, local); }
                res
            };
            if retry {
                if let Some(hop) = diag.as_deref_mut() {
                    hop.success();
                    hop.advance(&wire.method, &wire.url);
                }
                restarted.push(target);
                continue;
            }
            // Fetch §4.11 checks each effective response before CORS filtering.
            // A later hop cannot grant access to an earlier hop's timing.
            if let Some(detail) = self.detail.as_deref_mut() {
                let basic = if mode == RequestMode::Navigate { !cross } else { origin_chain };
                if !basic && !detail.timing_allow_failed {
                    let origin = wire_origin.to_string();
                    detail.timing_allow_failed = !values(&res.headers, "timing-allow-origin")
                        .flat_map(header_items)
                        .any(|value| value == "*" || value == origin);
                }
            }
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
                    let mut next = Url::parse_with_base(&escape_location(location), &wire.url)?;
                    if !matches!(next.scheme(), "http" | "https") {
                        return Err(NetError::UnsupportedScheme);
                    }
                    next.inherit_fragment(&wire.url);
                    if mode == RequestMode::Cors && has_credentials(&next)
                        && (cors_chain || !document.same_origin(&next.origin()))
                    {
                        return Err(NetError::Cors);
                    }
                    if self.allow_redirect.is_some_and(|allow| !allow(&next)) {
                        return Err(NetError::InvalidHttp("redirect blocked by policy"));
                    }
                    if !target.same_origin(&next.origin()) {
                        remove_fields(&mut author, &CREDENTIAL_FIELDS);
                        if cross {
                            wire_origin = Origin::opaque();
                        }
                    }
                    if (res.status == 303 && wire.method != "HEAD" && wire.method != "GET")
                        || (matches!(res.status, 301 | 302) && wire.method == "POST")
                    {
                        wire.method = "GET".into();
                        wire.body.clear();
                        remove_fields(&mut author, &[
                            "content-type",
                            "content-language",
                            "content-location",
                            "content-encoding",
                        ]);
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
                status_text,
                mut headers,
                mut body,
            } = res;
            let mut broken = truncated.then(|| NetError::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)));
            // Fetch's null body statuses.
            let body = if manual_redirect || wire.method == "HEAD" || matches!(status, 101 | 103 | 204 | 205 | 304) {
                vec![]
            } else if decoded {
                body
            } else {
                trim_to_length(&headers, &mut body)?;
                match decode_body(body, &content_coding(&headers), self.limits.max_decompressed_bytes) {
                    Ok(body) => body,
                    Err(e @ NetError::InvalidEncoding) => {
                        broken = Some(e);
                        Vec::new()
                    }
                    Err(e) => return Err(e),
                }
            };
            if !manual_redirect && crate::orb::mime_blocks(destination, &headers) {
                return Err(NetError::InvalidHttp("blocked by MIME type"));
            }
            if http && !manual_redirect && mode == RequestMode::NoCors && !origin_chain
                && crate::orb::blocks(status, &headers, &body, ranged)
            {
                return Err(NetError::InvalidHttp("opaque response blocked"));
            }
            filter_response(&mut headers, cors_chain, credentials);
            let response = FetchResponse {
                status,
                status_text: status_text.map(Into::into),
                url: wire.url,
                headers,
                body,
                redirected: redirects > 0,
                manual_redirect,
                url_list,
                cross_origin_chain: !origin_chain,
            };
            return match broken {
                Some(cause) => Err(NetError::BrokenBody(Box::new(response), Box::new(cause))),
                None => Ok(response),
            };
        }
    }
}
