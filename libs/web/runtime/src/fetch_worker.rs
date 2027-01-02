#![forbid(unsafe_code)]
//! Concurrent navigation and subresource fetching. Only workers perform I/O or image decoding.
use crate::canvas2d::PictureColor;
use crate::data_url::parse_data_url_whatwg;
use crate::opfs_store::ProfileId;
use crate::{charset, RuntimeConfig, RuntimeEvent};
use makepad_image_decode::{decode_bounded_frame, Limits, SourceSamples};
use makepad_svg::{parse_svg_with, SvgParseOptions};
use makepad_web_net::fetch::{with_top_level_site, CacheMode};
use makepad_web_net::origin::SchemefulSite;
use makepad_web_net::http_cache::{DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_MAX_ENTRIES};
use makepad_web_net::{
    AddressSpace, AddressSpaces, BodyWriter, CancelToken, ClientDisplay, ConnectionHint, Headers, NetworkContext, PageSocketTransport,
    CredentialsMode, CrossOriginEmbedderPolicy, FetchMetadata, FetchRequest, NetError, NetLimits, NetTransport, Origin,
    RedirectMode, ReferrerPolicy, RequestDestination, RequestMode, SharedCookieJar, SharedFetchClient, Url,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::cell::{Cell, RefCell};
#[path = "url_fetch_meta.rs"]
pub(crate) mod url_fetch_meta;
use url_fetch_meta::IntegrityCheck;
pub(crate) use url_fetch_meta::{ResourceFetchOverride, ResourceOverrideKey};
use std::io::{self, Read};
use crate::xhr_js::upload::{self, Exchange};
use crate::compression_stream_js::{Decoder, Format};
use makepad_web_net::decode::{BrotliDecoder, ZstdDecoder, ZSTD_MAX_WINDOW};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::path::PathBuf;
use crate::devtools_net::{FetchTelemetry, NetCapture};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) const IMAGE_LIMITS: Limits = Limits::WEB;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NavId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FetchId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    Document,
    Stylesheet { slot: usize, depth: u8 },
    Font { face_id: u64 },
    /// Decode to the physical display bound at request time. Zero keeps the intrinsic size.
    Image { key: u64, max_dim: u32 },
    Script { script_id: u64 },
    Module { url_id: u64, blocks_load: bool },
    FrameDoc { iframe_id: u64, load_id: u64 },
    FrameScript { iframe_id: u64, load_id: u64, script_id: u64 },
    /// A style sheet (or `@import`) of an iframe's document, for sheet `slot` of that frame.
    FrameStylesheet { iframe_id: u64, load_id: u64, slot: usize, depth: u8 },
    /// What the `Link` header of an iframe's document names and its `load` waits for.
    FrameLink { iframe_id: u64, load_id: u64 },
    JsFetch { fetch_id: FetchId, stream_body: bool, cache: CacheMode },
    Xhr { id: u64, upload_listeners: bool },
    Media { media_id: u64 },
}

pub struct FetchJob {
    pub nav_id: NavId,
    pub fetch_id: FetchId,
    pub kind: ResourceKind,
    pub url: Url,
    pub origin: Option<Origin>,
    pub allow_file: bool,
    pub method: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub mode: RequestMode,
    pub credentials: CredentialsMode,
    pub redirect: RedirectMode,
}

/// A document load: what the page or the user asked for, and who referred it.
pub struct NavFetchJob {
    pub nav_id: NavId,
    pub fetch_id: FetchId,
    pub url: Url,
    pub method: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    /// The initiating document; `None` for a load the user started (omnibox, reload).
    pub origin: Option<Origin>,
    pub referrer: Option<Url>,
    pub referrer_policy: ReferrerPolicy,
    pub user_activated: bool,
    pub allow_file: bool,
}

impl NavFetchJob {
    /// A GET the user started from the browser itself: no initiator, no referrer.
    pub fn browser(url: Url) -> Self {
        Self {
            nav_id: NavId(0), fetch_id: FetchId(0), allow_file: url.scheme() == "file", url,
            method: "GET".into(), headers: vec![], body: vec![], origin: None, referrer: None,
            referrer_policy: ReferrerPolicy::default(), user_activated: true,
        }
    }
}

/// A `navigator.sendBeacon` POST: fire and forget, never cancelled by a navigation.
pub struct BeaconJob {
    pub url: Url,
    pub origin: Origin,
    pub referrer: Option<Url>,
    pub referrer_policy: ReferrerPolicy,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub mode: RequestMode,
}
impl BeaconJob {
    pub(crate) fn into_request(self) -> LastingRequest {
        LastingRequest {
            redirects: None,
            job: FetchJob {
                nav_id: NavId(0), fetch_id: FetchId(0), kind: ResourceKind::JsFetch { fetch_id: FetchId(0), stream_body: false, cache: CacheMode::Default },
                url: self.url, origin: Some(self.origin), allow_file: false, method: "POST".into(), headers: self.headers, body: self.body,
                mode: self.mode, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
            },
            meta: FetchMetadata {
                destination: RequestDestination::Empty, referrer: self.referrer, referrer_policy: self.referrer_policy,
                ..Default::default()
            },
        }
    }
}

/// A request that outlives its document and whose answer nobody reads.
pub(crate) struct LastingRequest {
    pub redirects: Option<Box<crate::csp::RedirectCheck>>,
    pub job: FetchJob,
    pub meta: FetchMetadata,
}

/// A request held back until it is sent or given up, whichever comes first.
pub(crate) struct DeferredRequest(Mutex<Deferral>);
enum Deferral { Pending(Box<LastingRequest>), Sent, GivenUp }
impl DeferredRequest {
    pub(crate) fn new(request: LastingRequest) -> Arc<Self> { Arc::new(Self(Mutex::new(Deferral::Pending(Box::new(request))))) }
    pub(crate) fn pending(&self) -> bool { matches!(*self.0.lock().unwrap(), Deferral::Pending(_)) }
    pub(crate) fn sent(&self) -> bool { matches!(*self.0.lock().unwrap(), Deferral::Sent) }
    pub(crate) fn give_up(&self) { self.end(Deferral::GivenUp); }
    fn end(&self, as_: Deferral) -> Option<Box<LastingRequest>> {
        let mut state = self.0.lock().unwrap();
        match std::mem::replace(&mut *state, as_) {
            Deferral::Pending(request) => Some(request),
            ended => { *state = ended; None }
        }
    }
}

/// What subresource requests of the shown document carry as their referrer and COEP.
#[derive(Default)]
struct DocumentFetchContext {
    url: Option<Url>,
    site: Option<Arc<makepad_web_net::origin::SchemefulSite>>,
    referrer_policy: ReferrerPolicy,
    embedder_policy: CrossOriginEmbedderPolicy,
}

/// What a session shows, which the display client hints of every request of its pools repeat:
/// its page's device pixel ratio and colour scheme, and the user's scheme for a document it
/// navigates to, which has no preference of its own yet. Set on the UI thread, read by the workers
/// as each request goes out.
struct SessionDisplay(AtomicU64);

impl SessionDisplay {
    const PAGE_DARK: u64 = 1 << 32;
    const USER_DARK: u64 = 1 << 33;

    fn new() -> Self {
        let display = Self(AtomicU64::new(0));
        display.set(1., false, false);
        display
    }

    fn set(&self, device_pixel_ratio: f32, page_dark: bool, user_dark: bool) {
        let flag = |on: bool, bit: u64| if on { bit } else { 0 };
        let bits = u64::from(device_pixel_ratio.to_bits()) | flag(page_dark, Self::PAGE_DARK) | flag(user_dark, Self::USER_DARK);
        self.0.store(bits, Ordering::Relaxed);
    }

    /// Fills in the display of `meta`, a request this session sends now.
    fn stamp(&self, meta: &mut FetchMetadata) {
        let bits = self.0.load(Ordering::Relaxed);
        let dark = if meta.destination == RequestDestination::Document { Self::USER_DARK } else { Self::PAGE_DARK };
        meta.display = ClientDisplay { device_pixel_ratio: f32::from_bits(bits as u32), prefers_dark: bits & dark != 0 };
    }
}

struct QueuedJob {
    exchange: Option<Exchange>,
    redirects: Option<Box<crate::csp::RedirectCheck>>,
    job: FetchJob,
    may_embed: bool,
    navigation: Option<NavigationRequest>,
    meta: FetchMetadata,
    reply: Option<Sender<FetchCompleted>>,
    basic_auth: Option<String>,
    /// Integrity metadata the response bytes must match before they are decoded.
    integrity: Option<IntegrityCheck>,
    /// What a preload already loaded for this request.
    preloaded: Option<Arc<Preloaded>>,
    /// What it is in [`PoolQueue::shared`], when it has an entry there.
    shared: Option<SharedKey>,
}

impl QueuedJob {
    fn keepalive(&self) -> bool { self.exchange.as_ref().is_some_and(|e| e.keepalive) }
}

#[derive(Clone, Copy)]
pub(crate) enum FetchPriority { Normal, RenderBlocking }

pub(crate) enum PreloadSource {
    Link(String),
    Scanner { priority: FetchPriority, element: bool },
}

/// What a preload and the request it is for have in common (HTML §4.6.7.20, "preload key").
#[derive(Clone, PartialEq, Eq, Hash)]
struct SharedKey {
    url: String,
    origin: Option<Origin>,
    top_level: Option<Origin>,
    destination: u8,
    mode: u8,
    credentials: u8,
    referrer: Option<String>,
    policy: u8,
    embedder: u8,
}

impl SharedKey {
    /// `None` for a request that shares with no preload.
    fn of(job: &FetchJob, meta: &FetchMetadata) -> Option<Self> {
        let destination = meta.destination;
        // A `<track>` loads its text as `fetch()` does.
        let destination = if destination == RequestDestination::Track { RequestDestination::Empty } else { destination };
        let shares = match job.kind {
            // What another document loads is not for it.
            ResourceKind::Document | ResourceKind::FrameDoc { .. } | ResourceKind::FrameScript { .. } | ResourceKind::FrameStylesheet { .. }
                | ResourceKind::FrameLink { .. } => false,
            ResourceKind::JsFetch { stream_body, cache, .. } => !stream_body && cache == CacheMode::Default,
            ResourceKind::Xhr { upload_listeners, .. } => !upload_listeners,
            _ => true,
        };
        (shares && matches!(job.url.scheme(), "http" | "https") && job.method == "GET" && job.headers.is_empty() && job.redirect == RedirectMode::Follow)
            .then(|| Self {
                url: job.url.without_fragment(), origin: job.origin.clone(),
                top_level: meta.top_level.as_ref().filter(|o| Some(*o) != job.origin.as_ref()).cloned(),
                destination: destination as u8, mode: job.mode as u8, credentials: job.credentials as u8,
                // Equal first-hop headers can diverge on a cross-origin redirect.
                policy: meta.referrer_policy as u8,
                // Credentialless and require-corp documents can share an
                // origin with a document that would accept a different body.
                embedder: meta.embedder_policy as u8,
                referrer: meta.referrer.as_ref().and_then(|r| makepad_web_net::compute_referrer(r, &job.url, meta.referrer_policy)),
            })
    }
}

/// The answer to a preload, always [`DecodedPayload::Bytes`], and how it came: the request that
/// takes it reports the load as its own.
#[derive(Clone)]
struct Preloaded { answer: Result<DecodedPayload, String>, telemetry: Box<FetchTelemetry> }

impl Preloaded {
    fn loaded(&self) -> bool {
        matches!(&self.answer, Ok(DecodedPayload::Bytes { status: 200..=299, .. }))
    }

    fn size(&self, key: &SharedKey) -> usize {
        let (body, headers) = match &self.answer {
            Ok(DecodedPayload::Bytes { bytes, headers, final_url, .. }) => (bytes.capacity() + final_url.as_str().len(), headers.as_slice()),
            Err(message) => (message.len(), &[][..]),
            _ => unreachable!(),
        };
        2 * (key.url.len() + key.referrer.as_ref().map_or(0, String::len)) + body + self.telemetry.preview.as_ref().map_or(0, String::capacity)
            + self.telemetry.redirects.as_deref().unwrap_or_default().iter().map(|u| u.as_str().len()).sum::<usize>()
            + [headers, &self.telemetry.request_headers, &self.telemetry.response_headers].map(crate::headers_js::heap_bytes).iter().sum::<usize>()
    }

    fn take(self, telemetry: &mut FetchTelemetry) -> Result<DecodedPayload, String> {
        let from = *self.telemetry;
        (telemetry.started, telemetry.finished) = (from.started, from.finished);
        (telemetry.timing, telemetry.redirect_count) = (from.timing, from.redirect_count);
        (telemetry.request_headers, telemetry.response_headers) = (from.request_headers, from.response_headers);
        telemetry.timing_allow_failed = from.timing_allow_failed;
        telemetry.redirects = from.redirects;
        self.answer
    }
}

/// A resource of the shown document, loaded once for a preload and the request that shows it,
/// whichever comes first.
enum Shared {
    /// A preload is on its way; requests wait for it.
    Preloading {
        id: FetchId, waiting: Vec<(QueuedJob, FetchPriority)>, preloads: Vec<Observer>,
        speculative: bool, elements: usize,
    },
    /// A preload's answer, until a request takes it.
    Preloaded { data: Arc<Preloaded>, order: (bool, u64), size: usize, remaining: usize, served: bool },
    /// A request is on its way; what it loads is what these preloads ask for.
    Requesting { id: FetchId, preloads: Vec<Observer> },
    Requested { loaded: bool, redirects: Option<Arc<[Url]>> },
}

/// Each link checks its own metadata. A failed check must not poison the
/// shared bytes for a sibling with a different integrity attribute.
struct Observer {
    done: FetchCompleted,
    redirects: Option<Box<crate::csp::RedirectCheck>>,
    integrity: String,
    mode: RequestMode,
}

impl Observer {
    fn finish(mut self, loaded: bool, data: Option<&Preloaded>, hops: Option<&[Url]>) -> FetchCompleted {
        if !loaded {
            self.done.result = Err("the resource did not load".into());
        } else if self.redirects.as_ref().is_some_and(|check| hops.unwrap_or_default().iter()
            .any(|url| !check.allows(&self.done.requested_url, url))) {
            self.done.result = Err("refused by Content-Security-Policy".into());
        } else if !self.integrity.is_empty() {
            let check = match data.and_then(|p| p.answer.as_ref().ok()) {
                Some(DecodedPayload::Bytes { same_origin_chain, bytes, .. }) =>
                    url_fetch_meta::check_integrity(&self.integrity, self.mode, *same_origin_chain, bytes),
                _ => Err("the response is no longer available for an integrity check".into()),
            };
            if let Err(error) = check { self.done.result = Err(error); }
        }
        self.done
    }
}

/// How the page learns that a preload loaded: without the answer.
fn preload_loaded(job: &FetchJob) -> FetchCompleted {
    let head = DecodedPayload::Bytes {
        bytes: Vec::new(), headers: Vec::new(), content_type: None, final_url: job.url.clone(), status: 200, status_text: None,
        redirected: false, manual_redirect: false, same_origin_chain: false,
    };
    FetchCompleted { nav_id: job.nav_id, fetch_id: job.fetch_id, kind: job.kind, requested_url: job.url.clone(), result: Ok(head),
        telemetry: None, script_permit: None }
}

const MAX_QUEUED_BEACONS: usize = 64;

pub(crate) fn destination(kind: ResourceKind) -> RequestDestination {
    match kind {
        ResourceKind::Document => RequestDestination::Document,
        // A child browsing context's document: `Sec-Fetch-Dest: iframe`, never a top-level load.
        ResourceKind::FrameDoc { .. } => RequestDestination::Iframe,
        ResourceKind::Stylesheet { .. } | ResourceKind::FrameStylesheet { .. } => RequestDestination::Style,
        ResourceKind::Font { .. } => RequestDestination::Font,
        ResourceKind::Image { .. } => RequestDestination::Image,
        ResourceKind::Script { .. } | ResourceKind::Module { .. } | ResourceKind::FrameScript { .. } => RequestDestination::Script,
        ResourceKind::JsFetch { .. } | ResourceKind::Xhr { .. } | ResourceKind::Media { .. } | ResourceKind::FrameLink { .. } => RequestDestination::Empty,
    }
}

/// Additional source samples for wide-gamut canvas and sixteen-bit texture uploads.
/// The ordinary canvas and renderer always use the decoded sRGB frame.
#[derive(Clone, Default)]
pub struct PictureSamples {
    pub rgba16: Option<Vec<u16>>,
    pub(crate) color: Option<PictureColor>,
    pub(crate) deep: bool,
}

impl PictureSamples {
    pub(crate) fn bytes(&self) -> usize {
        self.rgba16.as_ref().map_or(0, |v| size_of_val(&v[..])) + match &self.color {
            Some(PictureColor::Converted(pixels)) => size_of_val(&pixels[..]),
            _ => 0,
        }
    }
}

#[derive(Clone)]
pub enum DecodedPayload {
    Font { sfnt_bytes: Vec<u8> },
    Bytes {
        bytes: Vec<u8>, headers: Headers, content_type: Option<String>,
        final_url: Url, status: u16, status_text: Option<String>, redirected: bool, manual_redirect: bool, same_origin_chain: bool,
    },
    /// Upright display pixels, their intrinsic layout size and the original response for restoration.
    ImageRgba {
        width: u32, height: u32, intrinsic: (u32, u32), encoded: Vec<u8>,
        rgba: Vec<u8>, samples: PictureSamples, exif_orientation: u8, opaque: bool,
    },
    Svg { width: f32, height: f32, intrinsic: crate::svg_embed::SvgIntrinsic, source: String },
}

pub struct FetchCompleted {
    pub nav_id: NavId,
    pub fetch_id: FetchId,
    pub kind: ResourceKind,
    pub requested_url: Url,
    pub result: Result<DecodedPayload, String>,
    /// What the worker saw on the wire, for the DevTools network log.
    pub telemetry: Option<Box<FetchTelemetry>>,
    /// Admission for a compiled-script write, retained when DevTools moves
    /// the wire details into the network log.
    pub(crate) script_permit: Option<Box<crate::script_cache::Permit>>,
}

/// What a worker notes about a request for DevTools, keeping what `capture` asks for once the
/// body is in.
struct Seen<'a> {
    synchronous: bool,
    exchange: Option<&'a mut Exchange>,
    body: &'a mut Option<Box<ResponseBody>>,
    telemetry: &'a mut FetchTelemetry,
    capture: &'a NetCapture,
    navigation: Option<&'a Navigation<'a>>,
    /// Set when the answer is a head whose body cannot be read.
    body_error: &'a mut Option<String>,
}

/// Commands on the download pipe still reach the fetch worker after the
/// originating page has navigated away or the site thread has been retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageCommand {
    CancelDownload { id: u64 },
}

#[derive(Clone, Default)]
pub struct DownloadControl {
    id: u64,
    cancel: CancelToken,
    pause: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl DownloadControl {
    fn new(cancel: CancelToken) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), pause: Some(Arc::default()), cancel }
    }

    /// The receiving end of a serialized download has the id but no local token.
    pub fn for_id(id: u64) -> Self {
        Self { id, ..Self::default() }
    }

    pub fn id(&self) -> u64 { self.id }
    pub fn is_canceled(&self) -> bool { self.cancel.is_cancelled() }
    pub fn cancel(&self) {
        self.cancel.cancel();
        self.set_paused(false);
    }
    pub fn can_pause(&self) -> bool { self.pause.is_some() }
    pub fn is_paused(&self) -> bool {
        self.pause.as_ref().is_some_and(|p| *p.0.lock().unwrap())
    }
    pub fn set_paused(&self, paused: bool) {
        if let Some(p) = &self.pause {
            *p.0.lock().unwrap() = paused && !self.is_canceled();
            if !paused { p.1.notify_all(); }
        }
    }
    fn wait_ready(&self) -> Result<(), NetError> {
        if let Some(p) = &self.pause {
            drop(p.1.wait_while(p.0.lock().unwrap(), |paused| *paused && !self.is_canceled()).unwrap());
        }
        if self.is_canceled() { Err(NetError::Aborted) } else { Ok(()) }
    }

    pub fn command(&self, PageCommand::CancelDownload { id }: PageCommand) {
        if id == self.id { self.cancel(); }
    }
}

pub const DOWNLOAD_CHUNK_BYTES: usize = 128 * 1024;

/// Top-level socket navigations that can hand off a download. Fetch still
/// composes every hop, including cookie, redirect and referrer policy.
struct NavigationRequest {
    hint: Option<String>,
    progressive: bool,
    cache: CacheMode,
}

struct Navigation<'a> {
    pool: &'a PoolState,
    requested_url: &'a Url,
    nav_id: NavId,
    fetch_id: FetchId,
    request: NavigationRequest,
    sink: Option<&'a crate::DownloadSink>,
    control: DownloadControl,
    started: AtomicBool,
    /// Where the body goes when another placement's page takes it over.
    live: std::sync::OnceLock<std::sync::Weak<LiveBodyState>>,
}

impl Navigation<'_> {
    /// What hands the page the fields of each 103 answer to a hop of this navigation as it comes,
    /// on the thread that reads the answer: a send and a wake, never a wait.
    fn early_hints(&self) -> upload::HopHints {
        let (done, wake, nav_id) = (self.pool.done.clone(), self.pool.config.wake.clone(), self.nav_id);
        Arc::new(move |hop: &Url, headers: &Headers| {
            if done.send(Answer::EarlyHints(EarlyHint { nav_id, hop: hop.clone(), headers: headers.clone() })).is_ok() {
                if let Some(wake) = &wake { wake(); }
            }
        })
    }

    fn send(&self, event: RuntimeEvent) -> Result<(), NetError> {
        if self.sink.is_some_and(|sink| sink(event, &self.control)) { Ok(()) }
        else { Err(io::Error::from(io::ErrorKind::BrokenPipe).into()) }
    }

    fn begin(&self, method: &str, url: &Url, sent: &Headers, status: u16, headers: &Headers, total_bytes: Option<u64>) -> Result<bool, NetError> {
        if self.sink.is_none() { return Ok(false); }
        if matches!(status, 301 | 302 | 303 | 307 | 308) && field(headers, "location").is_some() { return Ok(false); }
        if status >= 400 && total_bytes == Some(0) { return Ok(false); }
        let content_type = field(headers, "content-type");
        let mime = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        let Some(filename) = crate::PageSession::download_name(field(headers, "content-disposition"), self.request.hint.clone(), &mime, url)
            else { return Ok(false) };
        let mut q = self.pool.queue.lock().unwrap();
        if q.shutdown || self.nav_id.0 < q.min_nav_id || q.cancelled_fetches.contains(&self.fetch_id) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        // Release the page at headers. The stream and its cancellation token
        // now belong to the host, independent of subsequent page requests.
        q.cancels.remove(&self.fetch_id);
        q.downloads.insert(self.fetch_id);
        drop(q);
        let mut telemetry = Box::new(FetchTelemetry::begin(method, ResourceKind::Document));
        telemetry.answer(status, headers, content_type, &[], false, &self.pool.capture);
        let header = DecodedPayload::Bytes {
            bytes: vec![], headers: headers.clone(), content_type: content_type.map(str::to_owned),
            final_url: url.clone(), status, status_text: None, redirected: url != self.requested_url,
            manual_redirect: false, same_origin_chain: false,
        };
        self.pool.done.send(Answer::Head(FetchCompleted {
            nav_id: self.nav_id, fetch_id: self.fetch_id, kind: ResourceKind::Document,
            requested_url: self.requested_url.clone(), result: Ok(header), telemetry: Some(telemetry), script_permit: None,
        })).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        if let Some(wake) = &self.pool.config.wake { wake(); }
        self.started.store(true, Ordering::Release);
        let referrer = field(sent, "referer").map(str::to_owned);
        self.send(RuntimeEvent::DownloadStarted { id: self.control.id, url: url.to_string(), referrer, filename, mime, total_bytes })?;
        Ok(true)
    }
}

fn field<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

enum ContentDecoder {
    Deflate(Decoder),
    Brotli(Box<BrotliDecoder>),
    Zstd(Box<ZstdDecoder>),
}

impl ContentDecoder {
    fn push(&mut self, input: &mut &[u8]) -> Result<Arc<[u8]>, NetError> {
        match self {
            Self::Deflate(d) => d.push(input).map(Arc::from).map_err(|_| NetError::InvalidEncoding),
            Self::Brotli(d) => d.push(input).map(Arc::from),
            Self::Zstd(d) => d.push(input).map(Arc::from).map_err(|_| NetError::InvalidEncoding),
        }
    }

    fn finish(&self) -> Result<(), NetError> {
        match self {
            Self::Deflate(d) => d.finish().map_err(|_| NetError::InvalidEncoding),
            Self::Brotli(d) => d.finish(),
            Self::Zstd(d) => d.finish().map_err(|_| NetError::InvalidEncoding),
        }
    }
}

/// A body moves between its consumer and one worker. Neither a stalled
/// reader nor an idle SSE subscription occupies a thread between pulls.
pub(crate) struct ResponseBody {
    source: upload::Body,
    cache_bytes: Option<Vec<u8>>,
    report: Option<Box<FetchCompleted>>,
    prefix: Vec<u8>,
    encoded: usize,
    cancel: CancelToken,
    decoder: Option<ContentDecoder>,
    pending: Arc<[u8]>,
    offset: usize,
    remaining: Option<usize>,
    started: bool,
}

impl ResponseBody {
    fn new(source: upload::Body, cancel: CancelToken, headers: &Headers) -> Result<Box<Self>, NetError> {
        let mut decoder = None;
        for coding in headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
            .flat_map(|(_, v)| v.split(',')).map(str::trim) {
            if coding.is_empty() || coding.eq_ignore_ascii_case("identity") { continue; }
            if decoder.is_some() { return Err(NetError::UnsupportedEncoding); }
            decoder = Some(match coding.to_ascii_lowercase().as_str() {
                "gzip" | "x-gzip" => ContentDecoder::Deflate(Decoder::new(Format::GzipMembers)),
                "deflate" => ContentDecoder::Deflate(Decoder::new(Format::HttpDeflate)),
                "br" => ContentDecoder::Brotli(Box::default()),
                "zstd" => ContentDecoder::Zstd(Box::new(ZstdDecoder::new(ZSTD_MAX_WINDOW))),
                _ => return Err(NetError::UnsupportedEncoding),
            });
        }
        let remaining = makepad_web_net::parse_content_length(headers)?;
        let cache_bytes = source.cache.as_ref().map(|_| Vec::new());
        Ok(Box::new(Self { source, cache_bytes, report: None, prefix: Vec::new(), encoded: 0, cancel, decoder, pending: Arc::default(), offset: 0, remaining, started: false }))
    }

    pub(crate) fn cancel_token(&self) -> CancelToken { self.cancel.clone() }

    fn cache_complete(&mut self, bytes: Option<&[u8]>) {
        if let Some(write) = self.source.cache.take().filter(|_| !self.cancel.is_cancelled()) {
            write.complete(bytes);
        }
    }

    fn next(&mut self) -> Result<Option<Arc<[u8]>>, NetError> {
        loop {
            if self.cancel.is_cancelled() { return Err(NetError::Aborted); }
            let drain = matches!(&self.decoder, Some(ContentDecoder::Brotli(d)) if d.has_output());
            if !drain && self.offset == self.pending.len() {
                let Some(bytes) = self.source.reader.next_chunk()? else {
                    if self.remaining.is_some_and(|n| n != 0) { return Err(NetError::PrematureEof); }
                    if let Some(decoder) = &self.decoder {
                        if self.started { decoder.finish()?; }
                    }
                    if let Some(auth) = &mut self.source.auth {
                        auth.integrity(&self.source.reader, !self.cancel.is_cancelled())?;
                        auth.cache(self.cache_bytes.is_some())?;
                    }
                    return Ok(None);
                };
                self.encoded = self.encoded.saturating_add(bytes.len());
                if let Some(n) = &mut self.remaining {
                    *n = n.checked_sub(bytes.len()).ok_or(NetError::InvalidHttp("body exceeds Content-Length"))?;
                }
                if self.decoder.is_none() { return Ok(Some(bytes)); }
                self.started = true;
                self.pending = bytes;
                self.offset = 0;
            }
            let mut input = &self.pending[self.offset..];
            let out = self.decoder.as_mut().unwrap().push(&mut input)?;
            self.offset = self.pending.len() - input.len();
            if !out.is_empty() { return Ok(Some(out)); }
        }
    }

    // A streaming head resolves the JS promise. Only the terminal pull has
    // the transfer counts, duration and bounded preview for the network log.
    fn observe(&mut self, result: &Result<Option<Arc<[u8]>>, NetError>, capture: &NetCapture) {
        let Some(done) = &mut self.report else { return };
        let Some(t) = &mut done.telemetry else { return };
        let Ok(DecodedPayload::Bytes { status, content_type, .. }) = &done.result else { return };
        if let Ok(Some(bytes)) = result {
            let count = t.decoded_bytes.saturating_add(bytes.len());
            if t.decoded_bytes == 0 { t.answer(*status, &[], content_type.as_deref(), bytes, false, capture); }
            if t.preview.is_some() {
                let left = crate::devtools_net::MAX_PREVIEW_BYTES - self.prefix.len();
                self.prefix.extend_from_slice(&bytes[..bytes.len().min(left)]);
            }
            t.decoded_bytes = count;
            return;
        }
        let count = t.decoded_bytes;
        t.preview = None;
        t.answer(*status, &[], content_type.as_deref(), &self.prefix, false, capture);
        t.preview_truncated |= count > self.prefix.len() && t.preview.is_some();
        t.decoded_bytes = count;
        t.timing.transfer_bytes = self.encoded;
        t.finished = std::time::Instant::now();
        t.timing.total_us = t.finished.duration_since(t.started).as_micros().min(u32::MAX as u128) as u32;
        if let Err(e) = result { done.result = Err(e.to_string()); }
    }

    fn collect(&mut self, limit: usize, mut progress: impl FnMut(&[u8], bool)) -> Result<Vec<u8>, NetError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.next()? {
            if chunk.len() > limit - bytes.len() { return Err(NetError::ResponseTooLarge); }
            bytes.try_reserve(chunk.len()).map_err(|_| NetError::ResponseTooLarge)?;
            bytes.extend_from_slice(&chunk);
            if !chunk.is_empty() { progress(&bytes, false); }
        }
        progress(&bytes, true);
        Ok(bytes)
    }
}

impl Navigation<'_> {
    fn html_head(&self, response: &makepad_web_net::fetch::FetchResponse, timing: makepad_web_net::NetTiming,
        redirects: u8) -> Option<crate::site_wire::FetchedDocument> {
        if !self.request.progressive || self.request.hint.is_some() { return None; }
        let mut types = response.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type"));
        let (_, ty) = types.next()?;
        if types.next().is_some() || ty.contains(',') || !ty.split(';').next()?.trim().eq_ignore_ascii_case("text/html")
            || response.header("content-disposition").is_some_and(|v| v.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("attachment")) {
            return None;
        }
        Some(crate::site_wire::FetchedDocument {
            bytes: Vec::new(), headers: response.headers.clone(), content_type: Some(ty.to_string()), mime: "text/html".into(),
            final_url: response.url.clone(), status: response.status, timing: Some((timing, redirects, 0)), rest: None,
        })
    }

    /// Lets the page another placement makes for `head` have it now, and its body as it arrives.
    /// The response no longer ends with this page's requests, but with whoever holds the body.
    fn hand_over(&self, head: &mut Option<crate::site_wire::FetchedDocument>) {
        let Some(inbox) = &self.pool.config.frame_responses else { return };
        let Some(mut document) = head.take_if(|head| inbox.hands_over(&head.final_url)) else { return };
        let mut q = self.pool.queue.lock().unwrap();
        if q.shutdown || self.nav_id.0 < q.min_nav_id || q.cancelled_fetches.contains(&self.fetch_id) { return; }
        q.cancels.remove(&self.fetch_id);
        let body = Arc::new(LiveBodyState { cancel: self.control.cancel.clone(), pipe: Arc::default(), end: Mutex::default() });
        let _ = self.live.set(Arc::downgrade(&body));
        document.rest = Some(LiveBody(body));
        // Under the lock: a later navigation of this page takes the record back.
        inbox.record_live(self.nav_id.0, document.clone());
        drop(q);
        self.publish(&Arc::default(), Some(document), None, std::borrow::Cow::Borrowed(&[]));
    }

    /// Keep the original representation for cache, DevTools and site transfer.
    /// The parser takes UTF-8 directly. Transcode other encodings on this
    /// worker, borrowing any short suffix from the retained input.
    fn collect(&self, body: &mut ResponseBody, limit: usize, mut head: Option<crate::site_wire::FetchedDocument>) -> Result<Vec<u8>, NetError> {
        use std::borrow::Cow;
        let Some(content_type) = head.as_ref().and_then(|h| h.content_type.clone()) else {
            return body.collect(limit, |_, _| {});
        };
        self.hand_over(&mut head);
        let pipe = Arc::default();
        let mut encoding = None;
        let mut consumed = 0;
        let mut jis = charset::Iso2022Jp::default();
        body.collect(limit, |bytes, last| {
            if encoding.is_none() {
                encoding = charset::html_encoding(bytes, &content_type, last);
            }
            let input = &bytes[consumed..];
            let chunk = match encoding {
                None => {
                    // Safe for every ASCII-compatible encoding, including
                    // ISO-2022-JP before its first escape or shift. Only the
                    // scanner runs until the real encoding is known.
                    let end = input.iter().take_while(|&&b| matches!(b, b' '..=b'~' | b'\n' | b'\r' | b'\t' | 12)).count();
                    let Some(last) = input[..end].iter().rposition(|&b| b == b'>') else { return };
                    consumed += last + 1;
                    Cow::Borrowed(&input[..=last])
                }
                Some(charset::Charset::Replacement) => return,
                Some(charset::Charset::Utf8) => {
                    consumed = bytes.len();
                    Cow::Borrowed(input)
                }
                Some(enc) => {
                    let (text, used) = charset::decode_chunk(input, enc, &mut jis, last, false).expect("non-fatal HTML decoding");
                    consumed += used;
                    Cow::Owned(text.into_bytes())
                }
            };
            if chunk.is_empty() { return; }
            match self.live.get() {
                Some(body) => if let Some(body) = body.upgrade() { body.push(encoding, chunk); },
                None => self.publish(&pipe, head.take(), encoding, chunk),
            }
        })
    }

    // One queued wake per burst, including when a peer writes one byte at a time.
    // The full decoded response still goes to Sources or a cross-site transfer.
    fn publish(&self, pipe: &HtmlPipe, head: Option<crate::site_wire::FetchedDocument>, encoding: Option<charset::Charset>,
        bytes: std::borrow::Cow<'_, [u8]>) {
        let mut progress = pipe.lock().unwrap();
        if let Some(p) = progress.as_mut() {
            p.encoding = encoding;
            p.bytes.extend_from_slice(&bytes);
            return;
        }
        *progress = Some(HtmlProgress { nav_id: self.nav_id, fetch_id: self.fetch_id, head, encoding, bytes: bytes.into_owned() });
        drop(progress);
        if self.pool.done.send(Answer::Html(pipe.clone())).is_ok() {
            if let Some(wake) = &self.pool.config.wake { wake(); }
        }
    }

    fn write(&self, body: &mut ResponseBody) -> Result<(), NetError> {
        loop {
            self.control.wait_ready()?;
            let Some(chunk) = body.next()? else { return self.control.wait_ready() };
            for bytes in chunk.chunks(DOWNLOAD_CHUNK_BYTES) {
                self.control.wait_ready()?;
                self.send(RuntimeEvent::DownloadChunk { id: self.control.id, bytes: bytes.to_vec() })?;
            }
        }
    }
}

/// A cookie script can see.
pub(crate) struct ScriptCookie {
    /// The name and all else that tells it from the other cookies of its host.
    pub key: String,
    pub name: String,
    pub value: String,
    /// What else may change about it: its expiry, `Secure` and `SameSite`.
    pub attributes: String,
}

/// The text of a cookie's name or value, which the jar keeps as the bytes of its header.
fn cookie_text(text: String) -> String {
    let bytes: Result<Vec<u8>, _> = text.chars().map(u8::try_from).collect();
    bytes.ok().and_then(|bytes| String::from_utf8(bytes).ok()).unwrap_or(text)
}

/// What the sessions of a profile in this process tell each other: its tabs, its workers and
/// the threads that fetch for them.
#[derive(Default)]
pub(crate) struct ProfileSignals {
    /// The features the embedder decided on, by origin and name.
    pub permissions: Mutex<HashMap<(String, &'static str), bool>>,
    /// Published after updating the profile's decisions.
    pub permission_generation: AtomicU64,
    /// Counts the times a cookie may have changed.
    pub cookies: AtomicU64,
    watchers: Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>>,
}

static PROFILES: std::sync::LazyLock<Mutex<HashMap<ProfileId, (std::sync::Weak<ProfileId>, Arc<ProfileSignals>)>>> = std::sync::LazyLock::new(Mutex::default);

impl ProfileSignals {
    pub(crate) fn of(id: &Arc<ProfileId>) -> Arc<Self> {
        let mut profiles = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        profiles.retain(|_, (owner, _)| owner.strong_count() > 0);
        profiles.entry(**id).or_insert_with(|| (Arc::downgrade(id), Arc::default())).1.clone()
    }

    /// From now on `raise` calls `wake`.
    pub(crate) fn watch(&self, wake: &crate::WakeFn) {
        let wake = Arc::downgrade(wake);
        let mut watchers = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
        watchers.retain(|w| w.strong_count() > 0);
        if !watchers.iter().any(|w| w.ptr_eq(&wake)) { watchers.push(wake); }
    }

    /// Wakes the sessions that watch, to look at what changed.
    pub(crate) fn raise(&self) {
        let mut watchers = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
        watchers.retain(|w| w.strong_count() > 0);
        let wakes: Vec<_> = watchers.iter().filter_map(|w| w.upgrade()).collect();
        drop(watchers);
        for wake in wakes { wake(); }
    }

    pub(crate) fn permissions_changed(&self) {
        self.permission_generation.fetch_add(1, Ordering::Release);
        self.raise();
    }

    fn cookies_changed(&self) {
        self.cookies.fetch_add(1, Ordering::Release);
        self.raise();
    }
}

trait FetchExecutor: Send + Sync {
    fn execute(&self, job: FetchJob, meta: FetchMetadata, config: &RuntimeConfig, basic_auth: Option<String>,
        seen: Option<Seen<'_>>, integrity: Option<&IntegrityCheck>, preloaded: Option<DecodedPayload>,
        redirects: Option<&crate::csp::RedirectCheck>) -> Result<DecodedPayload, String>;
    /// Where the documents of `origin` came from.
    fn network(&self) -> Arc<NetworkContext>;
    fn warm_connection(&self, hint: &Warmup);
    fn address_space(&self, origin: &Origin) -> AddressSpace;
    fn cookie_header_for_ws(&self, url: &Url, origin: &Origin) -> String;
    fn set_cookie_from_ws(&self, url: &Url, origin: &Origin, field: &str) -> bool;
    fn register_blob(&self, origin: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError>;
    fn revoke_blob(&self, origin: &Origin, url: &Url) -> bool;
    /// `document.cookie` of a document at `url` under the top-level site `top`.
    fn document_cookie(&self, url: &Url, top: &Origin) -> String;
    fn set_document_cookie(&self, url: &Url, top: &Origin, field: &str) -> bool;
    fn script_cookies(&self, url: &Url, top: &Origin) -> Vec<ScriptCookie>;
    /// Fetches again what stale responses answered.
    fn revalidate_stale(&self);
}

/// Parse one inclusive byte range in a blob's representation. Decimal values
/// exceeding usize still compare correctly against the in-memory blob size.
fn blob_range(value:&str,size:usize)->Option<std::ops::Range<usize>> {
    let (unit,spec)=value.split_once('=')?;
    if unit.trim_matches([' ','\t'])!="bytes" || size==0 {return None;}
    let (first,last)=spec.split_once('-')?;
    let first=first.trim_matches([' ','\t']);let last=last.trim_matches([' ','\t']);
    let number=|s:&str| (!s.is_empty() && s.bytes().all(|b|b.is_ascii_digit())).then(||s.parse::<usize>().unwrap_or(usize::MAX));
    let (start,end)=if first.is_empty(){(size.saturating_sub(number(last)?),size)}
        else{(number(first)?,if last.is_empty(){size}else{number(last)?.saturating_add(1).min(size)})};
    (start<end).then_some(start..end)
}

/// Whether `job` may read the local file it names. Every file has an opaque origin of its own
/// (HTML §7.1.1), so a local document may open another file and show its pictures, style sheets and
/// scripts, but no request whose answer script reads reaches one, whichever file the script is in.
fn may_read_file(job: &FetchJob, referrer: Option<&Url>, config: &RuntimeConfig) -> bool {
    if !(config.allow_file_urls && job.allow_file) || matches!(job.origin, Some(Origin::Tuple { .. })) { return false; }
    match job.mode {
        // A frame of the web inside a local page is no local document. One in a sandbox names no
        // referrer, nor does the page: `WebHost::origin_opens_local_files` tells them apart.
        RequestMode::Navigate => job.origin.is_none() || referrer.is_none_or(|document| matches!(document.scheme(), "file" | "about")),
        RequestMode::NoCors => !matches!(job.kind, ResourceKind::JsFetch { .. } | ResourceKind::Xhr { .. })
            && referrer.is_some_and(|document| document.scheme() == "file"),
        _ => false,
    }
}

impl<T: NetTransport> FetchExecutor for SharedFetchClient<upload::Transport<T>> {
    fn execute(&self, job: FetchJob, meta: FetchMetadata, config: &RuntimeConfig, basic_auth: Option<String>,
        mut seen: Option<Seen<'_>>, integrity: Option<&IntegrityCheck>, preloaded: Option<DecodedPayload>,
        redirects: Option<&crate::csp::RedirectCheck>) -> Result<DecodedPayload, String> {
        let (kind, mode) = (job.kind, job.mode);
        let orig_fragment = job.url.fragment().map(str::to_owned);
        let mut local = preloaded.is_none();
        let mut broken = None;
        let (bytes, headers, content_type, final_url, status, status_text, redirected, manual_redirect, same_origin_chain) = if job.url.scheme() == "file" {
            if !may_read_file(&job, meta.referrer.as_ref(), config) {
                return Err("access to local files is not allowed".into());
            }
            let limit = if matches!(kind, ResourceKind::Font { .. }) {
                self.limits.max_body_bytes.min(config.max_font_bytes)
            } else { self.limits.max_body_bytes };
            let (bytes, mime) = read_file(&job.url, limit)?;
            let headers = mime.iter().map(|m| ("Content-Type".into(), m.into())).collect();
            (bytes, headers, mime, job.url, 200, Some("OK".into()), false, false, false)
        } else if job.url.scheme() == "data" {
            let (mut bytes, mime) = parse_data_url_whatwg(&job.url.as_str(), self.limits.max_body_bytes)?;
            if job.method == "HEAD" { bytes.clear(); }
            let headers = vec![("Content-Type".into(), mime.as_str().into())];
            (bytes, headers, Some(mime), job.url, 200, Some("OK".into()), false, false, true)
        } else if let Some(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, status_text, redirected, manual_redirect, same_origin_chain })
            = match preloaded { None => crate::sw_registry::intercept_job(&job, &meta, config)?, preloaded => preloaded } {
            (bytes, headers, content_type, final_url, status, status_text, redirected, manual_redirect, same_origin_chain)
        } else {
            let range = if job.url.scheme()=="blob" && job.method=="GET" {
                job.headers.iter().find(|(k,_)|k.eq_ignore_ascii_case("range")).map(|(_,v)|v.clone())
            } else {None};
            let request = match (kind, job.origin) {
                // An iframe navigation is its parent document's: never browser-initiated.
                (ResourceKind::FrameDoc { .. }, Some(parent)) => FetchRequest {
                    method: job.method, body: job.body, headers: job.headers, redirect: job.redirect,
                    ..FetchRequest::iframe_navigate(job.url, parent)
                },
                (_, origin) => FetchRequest {
                    url: job.url, method: job.method, body: job.body, origin,
                    mode: job.mode, credentials: job.credentials, headers: job.headers, redirect: job.redirect,
                },
            };
            // Only replay the original same-origin request on a Basic challenge.
            // Redirect responses and author-supplied Authorization are left alone.
            let stream_body = matches!(kind, ResourceKind::JsFetch { stream_body: true, .. });
            let may_authenticate = !stream_body && request.origin.as_ref().is_some_and(|o| o.same_origin(&request.url.origin()))
                && !request.headers.iter().any(|(k,_)| k.eq_ignore_ascii_case("authorization"));
            // What `open()` or the URL named, else what this directory last accepted.
            let retry = may_authenticate.then(|| basic_auth.or_else(|| (request.credentials != CredentialsMode::Omit)
                .then(|| self.remembered_login(&request.url)).flatten())).flatten()
                .map(|auth| (request.clone(), meta.clone(), auth));
            local = false;
            let cache_mode = match kind {
                ResourceKind::JsFetch { cache, .. } => cache,
                ResourceKind::Document => seen.as_ref().and_then(|s| s.navigation).map_or(CacheMode::Default, |nav| nav.request.cache),
                _ => CacheMode::Default,
            };
            // The wire's side of the last attempt: timing, the headers sent and those received.
            let mut wire = None;
            let mut incoming = None;
            let method = request.method.clone();
            let hints = seen.as_ref().and_then(|s| s.navigation).filter(|_| kind == ResourceKind::Document).map(Navigation::early_hints);
            let mut fetch = |request: FetchRequest, meta| {
                let preflight = stream_body || matches!(kind, ResourceKind::Xhr { upload_listeners: true, .. });
                let streaming = !self.transport.buffered || preflight || seen.as_ref().and_then(|s| s.navigation).is_some_and(|nav| nav.sink.is_some());
                let result = if let Some(exchange) = seen.as_mut().and_then(|s| s.exchange.as_deref_mut()).filter(|_| streaming) {
                    upload::fetch(self, request, meta, exchange, preflight, cache_mode, redirects, hints.clone()).map(|(detail, body)| {
                        incoming = body;
                        detail
                    })
                } else if let Some(check) = redirects {
                    let asked = request.url.clone();
                    self.fetch_with_redirect_check_detailed(request, meta, cache_mode, &|next| check.allows(&asked, next))
                } else {
                    self.fetch_with_cache_mode_detailed(request, meta, cache_mode)
                };
                match result {
                    Ok(detail) => {
                        wire = Some((detail.timing, detail.request_headers, detail.raw_response_headers, detail.redirect_count, detail.timing_allow_failed));
                        Ok(detail.response)
                    }
                    // `fetch()` has its response once the head is in; the body fails later.
                    Err(makepad_web_net::NetError::BrokenBody(head, cause)) if matches!(kind, ResourceKind::JsFetch { .. }) && integrity.is_none() => {
                        broken = Some(cause.to_string());
                        Ok(*head)
                    }
                    Err(e) => Err(e.to_string()),
                }
            };
            let mut response = fetch(request, meta)?;
            if let Some((mut request, meta, auth)) = retry {
                if response.status == 401 && !response.redirected && response.headers.iter().any(|(k,v)|
                    k.eq_ignore_ascii_case("www-authenticate") && v.split_ascii_whitespace().next().is_some_and(|s| s.eq_ignore_ascii_case("basic"))) {
                    request.headers.push(("Authorization".into(), auth.as_str().into()));
                    let url = request.url.clone();
                    response = fetch(request, meta)?;
                    if response.status != 401 {
                        self.remember_login(&url, auth);
                    }
                }
            }
            if let (Some(source), Some(seen), Some((timing, sent, raw, redirects, _))) = (incoming, seen.as_mut(), &mut wire) {
                if method != "HEAD" && !response.manual_redirect && !matches!(response.status, 101 | 103 | 204 | 205 | 304) {
                    let token = seen.exchange.as_ref().unwrap().cancel.clone();
                    let head = Instant::now();
                    let mut body = ResponseBody::new(source, token, raw).map_err(|e| e.to_string())?;
                    // A completed transfer can publish its timing and cache entry
                    // independently of whether script ever reads the response.
                    let buffered = matches!(kind, ResourceKind::JsFetch { .. }) && body.decoder.is_none()
                        && body.source.reader.buffered_len().is_some_and(|len| len <= config.max_js_heap_bytes
                            && body.remaining.is_none_or(|n| n == len));
                    let encoded = if let Some(nav) = seen.navigation {
                        let length = body.remaining.filter(|_| body.decoder.is_none()).map(|n| n as u64);
                        if nav.begin(&method, &response.url, sent, response.status, raw, length).map_err(|e| e.to_string())? {
                            body.cache_bytes = None;
                            nav.write(&mut body).map_err(|e| e.to_string())?;
                            body.cache_complete(None);
                        } else {
                            let head = nav.html_head(&response, *timing, *redirects);
                            response.body = nav.collect(&mut body, self.limits.max_decompressed_bytes, head).map_err(|e| e.to_string())?;
                            body.cache_complete(Some(&response.body));
                        }
                        body.encoded
                    } else if buffered || seen.synchronous || integrity.is_some() || seen.exchange.as_ref().is_some_and(|e| e.cancel.is_cancelled()) {
                        response.body = body.collect(config.max_js_heap_bytes, |_, _| {}).map_err(|e| e.to_string())?;
                        body.cache_complete(Some(&response.body));
                        body.encoded
                    } else {
                        *seen.body = Some(body);
                        0
                    };
                    if seen.body.is_none() {
                        let elapsed = head.elapsed().as_micros().min(u32::MAX as u128) as u32;
                        timing.download_us = timing.download_us.saturating_add(elapsed);
                        timing.total_us = timing.total_us.saturating_add(elapsed);
                        timing.transfer_bytes = timing.transfer_bytes.saturating_add(encoded);
                    }
                }
            }
            if let Some(value)=range {
                let size=response.body.len();
                let range=blob_range(&value,size).ok_or("Unsatisfiable blob range")?;
                response.headers.retain(|(k,_)|!k.eq_ignore_ascii_case("content-length"));
                response.headers.push(("Content-Length".into(),format_args!("{}", range.len()).into()));
                response.headers.push(("Content-Range".into(),format_args!("bytes {}-{}/{}",range.start,range.end-1,size).into()));
                response.body.copy_within(range.clone(),0);
                response.body.truncate(range.len());
                response.status=206;
            }
            if let (Some(seen), Some((timing, sent, received, redirects, tao_failed))) = (seen.as_mut(), wire) {
                let t = &mut *seen.telemetry;
                (t.timing, t.request_headers, t.response_headers, t.redirect_count) = (timing, sent, received, redirects);
                t.timing_allow_failed = tao_failed;
                if response.redirected {
                    t.redirects = Some(std::mem::take(&mut response.url_list).into_iter().skip(1).collect());
                }
            }
            // Several `Content-Type` values are read as one MIME type, so the charset
            // a script or style is decoded with is the one Fetch extracts.
            let mut types = response.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type"));
            let several = types.next().is_some_and(|(_, v)| v.contains(',') || types.next().is_some());
            let mime = several.then(|| crate::form_data::extract_mime_type(&response.headers)).filter(|m| !m.is_empty())
                .or_else(|| response.content_type().map(str::to_owned));
            let same_origin_chain = response.is_same_origin_chain();
            (response.body, response.headers, mime, response.url, response.status, response.status_text, response.redirected, response.manual_redirect, same_origin_chain)
        };
        if let Some(seen) = seen.as_mut() {
            seen.telemetry.answer(status, &headers, content_type.as_deref(), &bytes, local, seen.capture);
        }
        if let Some(error) = broken {
            let Some(seen) = seen.as_mut() else { return Err(error) };
            *seen.body_error = Some(error);
        }
        // A document (top-level or an iframe's) shows its error body too, as browsers do.
        if !matches!(kind, ResourceKind::Document | ResourceKind::FrameDoc { .. } | ResourceKind::JsFetch { .. } | ResourceKind::Xhr { .. })
            && !(200..300).contains(&status) {
            return Err(format!("HTTP status {status}"));
        }
        if let Some(c) = integrity {
            url_fetch_meta::check_integrity(&c.metadata, c.eligibility_mode(mode), same_origin_chain, &bytes)?;
        }
        if matches!(kind, ResourceKind::Font { .. }) {
            let limits = makepad_web_net::FontLimits { max_input_bytes: config.max_font_bytes,
                max_output_bytes: config.max_font_bytes, ..Default::default() };
            makepad_web_net::decode_webfont(&bytes,&limits).map(|sfnt_bytes| DecodedPayload::Font { sfnt_bytes })
                .map_err(|e| e.to_string())
        } else if let ResourceKind::Image { max_dim, .. } = kind {
            let frag = final_url.fragment().or(orig_fragment.as_deref());
            let mut picture = decode_picture(bytes, content_type.as_deref(), frag, max_dim)?;
            if let DecodedPayload::ImageRgba { opaque, .. } = &mut picture {
                *opaque = !same_origin_chain && mode == RequestMode::NoCors;
            }
            Ok(picture)
        } else {
            Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, status_text, redirected, manual_redirect, same_origin_chain })
        }
    }

    fn network(&self) -> Arc<NetworkContext> { self.network().clone() }
    fn warm_connection(&self, hint: &Warmup) {
        let space = self.address_spaces().of(&hint.initiator);
        self.network().enter(|| makepad_web_net::with_initiator(space, || {
            let _ = self.transport.inner.warm_connection(&hint.url, hint.kind, &self.limits, &hint.cancel);
        }));
    }
    fn address_space(&self, origin: &Origin) -> AddressSpace {
        self.address_spaces().of(origin)
    }
    fn cookie_header_for_ws(&self, url: &Url, origin: &Origin) -> String {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner()).cookie_header_for_request(url, origin)
    }
    fn set_cookie_from_ws(&self, url: &Url, origin: &Origin, field: &str) -> bool {
        let mut jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        let stored = jar.set_cookie_from_response(url, origin, field);
        drop(jar);
        self.cookies.flush_soon();
        stored
    }
    fn register_blob(&self, origin: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError> {
        self.blobs.lock().unwrap_or_else(|e| e.into_inner()).register(origin, mime, data)
    }
    fn revoke_blob(&self, origin: &Origin, url: &Url) -> bool {
        self.blobs.lock().unwrap_or_else(|e| e.into_inner()).revoke(origin, url)
    }
    fn document_cookie(&self, url: &Url, top: &Origin) -> String {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner()).document_cookie(url, top)
    }

    fn set_document_cookie(&self, url: &Url, top: &Origin, field: &str) -> bool {
        let mut jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        let stored = jar.set_document_cookie(url, top, field);
        drop(jar);
        self.cookies.flush_soon();
        stored
    }

    fn script_cookies(&self, url: &Url, top: &Origin) -> Vec<ScriptCookie> {
        let Some(host) = url.host() else { return Vec::new() };
        let jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        // The jar decides what this document sees; its records add what a header does not say.
        let header = jar.document_cookie(url, top);
        let shown: Vec<&str> = header.split("; ").collect();
        jar.cookies_for_host(&host.to_string()).into_iter().filter(|c| !c.http_only).filter_map(|c| {
            let (name, value) = (cookie_text(c.name), cookie_text(c.value));
            let seen = if name.is_empty() { shown.contains(&value.as_str()) } else { shown.contains(&format!("{name}={value}").as_str()) };
            seen.then(|| ScriptCookie {
                key: format!("{name}\n{}\n{}\n{}\n{}", c.domain, c.host_only, c.path, c.partition_key.unwrap_or_default()),
                attributes: format!("{:?} {} {:?}", c.expires, c.secure, c.same_site), name, value,
            })
        }).collect()
    }

    fn revalidate_stale(&self) {
        SharedFetchClient::revalidate_stale(self);
    }
}

pub(crate) enum Transfer {
    Read { id: FetchId, body: Box<ResponseBody>, result: Result<Option<Arc<[u8]>>, NetError> },
    Written { id: FetchId, writer: BodyWriter, result: Result<(), NetError> },
}

impl Transfer {
    pub(crate) fn finished(&mut self) -> Option<Box<FetchCompleted>> {
        match self {
            Self::Read { body, result: Ok(None) | Err(_), .. } => body.report.take(),
            _ => None,
        }
    }
}

pub(crate) struct HtmlProgress {
    pub nav_id: NavId,
    pub fetch_id: FetchId,
    pub head: Option<crate::site_wire::FetchedDocument>,
    pub encoding: Option<charset::Charset>,
    pub bytes: Vec<u8>,
}

type HtmlPipe = Arc<Mutex<Option<HtmlProgress>>>;

/// The body of a navigation's answer that belongs to another placement, on its way to the page
/// that takes it over. What arrives before that waits here. The response ends with its last owner.
#[derive(Clone)]
pub(crate) struct LiveBody(Arc<LiveBodyState>);

struct LiveBodyState {
    cancel: CancelToken,
    pipe: HtmlPipe,
    /// Who takes the body, and the final answer until someone does.
    end: Mutex<(Option<BodyTaker>, Option<FetchCompleted>)>,
}

struct BodyTaker {
    done: Sender<Answer>,
    wake: Option<crate::WakeFn>,
    nav_id: NavId,
    fetch_id: FetchId,
}

impl BodyTaker {
    fn send(&self, answer: Answer) {
        if self.done.send(answer).is_ok() {
            if let Some(wake) = &self.wake { wake(); }
        }
    }

    fn finish(&self, mut done: FetchCompleted) {
        (done.nav_id, done.fetch_id) = (self.nav_id, self.fetch_id);
        self.send(Answer::Head(done));
    }
}

impl std::fmt::Debug for LiveBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("LiveBody") }
}

impl Drop for LiveBodyState {
    fn drop(&mut self) { self.cancel.cancel(); }
}

impl LiveBodyState {
    fn push(&self, encoding: Option<charset::Charset>, bytes: std::borrow::Cow<'_, [u8]>) {
        let end = self.end.lock().unwrap();
        let mut unread = self.pipe.lock().unwrap();
        if let Some(progress) = unread.as_mut() {
            progress.encoding = encoding;
            progress.bytes.extend_from_slice(&bytes);
            return;
        }
        let (nav_id, fetch_id) = end.0.as_ref().map_or((NavId(0), FetchId(0)), |to| (to.nav_id, to.fetch_id));
        *unread = Some(HtmlProgress { nav_id, fetch_id, head: None, encoding, bytes: bytes.into_owned() });
        drop(unread);
        if let Some(to) = &end.0 { to.send(Answer::Html(self.pipe.clone())); }
    }

    fn finish(&self, done: FetchCompleted) {
        let mut end = self.end.lock().unwrap();
        if let Some(to) = &end.0 { to.finish(done); } else { end.1 = Some(done); }
    }

    fn take_over(&self, to: BodyTaker) {
        let mut end = self.end.lock().unwrap();
        let waiting = self.pipe.lock().unwrap().as_mut().map(|progress| (progress.nav_id, progress.fetch_id) = (to.nav_id, to.fetch_id));
        if waiting.is_some() { to.send(Answer::Html(self.pipe.clone())); }
        if let Some(done) = end.1.take() { to.finish(done); }
        end.0 = Some(to);
    }
}

enum Answer {
    Html(HtmlPipe),
    Head(FetchCompleted),
    Body(Transfer),
    EarlyHints(EarlyHint),
}

/// The fields of a 103 (Early Hints) answer to hop `hop` of navigation `nav_id`.
pub(crate) struct EarlyHint {
    pub(crate) nav_id: NavId,
    pub(crate) hop: Url,
    pub(crate) headers: Headers,
}

/// What one navigation's Early Hints may start; what they name past these is left to the
/// document. The bounds are those of other engines: hints are speculation, and the same server
/// that sends them sends the document soon after.
const MAX_EARLY_CONNECTS: usize = 6;
const MAX_EARLY_PRELOADS: usize = 16;

/// What the Early Hints of the navigation under way started: the origins warmed, and the
/// preloads by the hop whose answer named them.
#[derive(Default)]
struct EarlyHinted {
    connects: Vec<Origin>,
    preloads: Vec<(String, FetchId, SharedKey)>,
}

struct Warmup {
    id: FetchId,
    initiator: Origin,
    url: Url,
    kind: ConnectionHint,
    /// The top-level site the connection is for, when that is not the shown document's.
    site: Option<Arc<SchemefulSite>>,
    cancel: CancelToken,
}

enum Work {
    Fetch(QueuedJob),
    Warm(Warmup),
    Verify(Box<Observer>, Arc<Preloaded>),
    Lasting(Box<LastingRequest>),
    Pull(FetchId, Box<ResponseBody>),
    Write(FetchId, BodyWriter, Vec<u8>),
}

#[derive(Default)]
struct PoolQueue {
    transfers: VecDeque<Work>,
    bodies: HashMap<FetchId, Box<ResponseBody>>,
    cancels: HashMap<FetchId, (NavId, CancelToken)>,
    workers: usize,
    burst: Burst,
    nav_queue: VecDeque<QueuedJob>,
    /// Consumers with verified bytes need a worker but no network slot.
    ready_blocking: VecDeque<QueuedJob>,
    ready_sub: VecDeque<QueuedJob>,
    decoding: usize,
    blocking_queue: VecDeque<QueuedJob>,
    sub_queue: VecDeque<QueuedJob>,
    hints: VecDeque<Warmup>,
    /// Beacons and other requests that outlive their document, and this pool's last user:
    /// neither `cancel_before` nor `shutdown` purges them.
    lasting_queue: VecDeque<Box<LastingRequest>>,
    /// Requests that join them when their time comes.
    timed: Vec<(Instant, Arc<DeferredRequest>)>,
    min_nav_id: u64,
    outstanding: HashSet<FetchId>,
    cancelled_fetches: HashSet<FetchId>,
    downloads: HashSet<FetchId>,
    shared: HashMap<SharedKey, Shared>,
    /// Only unconsumed answers count against the cache budgets, never active requests.
    // Unused links precede responses reserved for scanner-discovered elements.
    preload_lru: BTreeMap<(bool, u64), SharedKey>,
    preload_next: u64,
    preload_bytes: usize,
    scanning: bool,
    /// An actual link may be registered after the resource it names.
    scanned_links: HashSet<SharedKey>,
    early: EarlyHinted,
    busy_pool_workers: usize,
    document_workers: usize,
    image_workers: usize,
    upload_writers: usize,
    overflow_workers: usize,
    shutdown: bool,
}

/// The size of a pool that grew past its own workers: at the end of each `window` it shrinks to
/// the most that were busy at once in it. It is the pool's, not a thread's: the condition variable
/// wakes idle threads in turn, so a trickle of work would keep each of a hundred from timing out.
struct Burst {
    window: Duration,
    ends: Instant,
    peak: usize,
    keep: usize,
}

impl Default for Burst {
    fn default() -> Self { Self { window: BURST_WINDOW, ends: Instant::now(), peak: 0, keep: 0 } }
}

/// A burst's idle threads end one to two of these after it.
const BURST_WINDOW: Duration = Duration::from_secs(10);

impl PoolQueue {
    /// Work not yet taken by a worker.
    fn queued(&self) -> usize {
        self.ready_blocking.len() + self.ready_sub.len() + self.transfers.len() + self.blocking_queue.len()
            + self.sub_queue.len() + self.nav_queue.len()
    }

    /// Whether the pool, `core` of whose workers stay, no longer needs the idle worker asking.
    fn surplus(&mut self, core: usize, now: Instant) -> bool {
        if self.workers <= core { return false; }
        let busy = self.busy_pool_workers;
        // The last worker that is not busy waits for what is due next.
        let idle = self.queued() == 0 && (self.timed.is_empty() || self.workers > busy + 1);
        let burst = &mut self.burst;
        if now >= burst.ends {
            burst.keep = burst.peak.max(core);
            (burst.peak, burst.ends) = (busy, now + burst.window);
        }
        idle && self.workers > burst.keep.max(burst.peak)
    }

    fn next_lasting(&mut self) -> Option<Box<LastingRequest>> {
        if !self.timed.is_empty() {
            let now = Instant::now();
            let lasting = &mut self.lasting_queue;
            self.timed.retain(|(due, request)| {
                if *due > now { return true; }
                lasting.extend(request.end(Deferral::Sent));
                false
            });
        }
        self.lasting_queue.pop_front()
    }

    fn preload_full(&self) -> bool {
        (self.preload_bytes >= DEFAULT_CACHE_MAX_BYTES || self.preload_lru.len() >= DEFAULT_CACHE_MAX_ENTRIES)
            && self.preload_lru.keys().next().is_some_and(|k| k.0)
    }

    /// The scanner can queue a large document before its first reply. At
    /// the cache budget, give back work that has sent nothing and has no
    /// consumer yet. A matching element or link will load it normally.
    fn admit_speculation(&mut self, job: &QueuedJob) -> bool {
        if !self.preload_full() { return true; }
        let Some(key) = &job.shared else { return true };
        let Some(Shared::Preloading { id, waiting, preloads, .. }) = self.shared.get(key) else { return true };
        if *id != job.job.fetch_id || !waiting.is_empty() || !preloads.is_empty() { return true; }
        self.outstanding.remove(id);
        self.cancelled_fetches.remove(id);
        self.shared.remove(key);
        false
    }

    /// Unused link preloads age out first. Keep a response the scanner has
    /// already promised to a concrete element, even when the last in-flight
    /// batch crosses the budget. Stop starting new speculation instead.
    fn keep_preload(&mut self, key: SharedKey, answer: Arc<Preloaded>, remaining: usize, served: bool) {
        let size = answer.size(&key);
        if remaining == 0 && size > DEFAULT_CACHE_MAX_BYTES {
            eprintln!("web: unused preload exceeds the cache budget ({size} bytes)");
            return;
        }
        let was_full = self.preload_full();
        while self.preload_bytes + size > DEFAULT_CACHE_MAX_BYTES || self.preload_lru.len() >= DEFAULT_CACHE_MAX_ENTRIES {
            let Some(entry) = self.preload_lru.first_entry().filter(|e| !e.key().0) else {
                if remaining == 0 { return; }
                break;
            };
            let oldest = entry.remove();
            let Some(Shared::Preloaded { size, .. }) = self.shared.remove(&oldest) else { unreachable!() };
            self.preload_bytes -= size;
        }
        let order = (remaining != 0, self.preload_next);
        self.preload_next += 1;
        self.preload_lru.insert(order, key.clone());
        self.preload_bytes += size;
        if !was_full && self.preload_full() && makepad_web_net::diag::diag_enabled() {
            makepad_web_net::diag::emit(format_args!("preloads paused entries={} bytes={}", self.preload_lru.len(), self.preload_bytes));
        }
        self.shared.insert(key, Shared::Preloaded { data: answer, order, size, remaining, served });
    }

    /// Queues a load that is no navigation, or has it wait for the preload of the same resource.
    fn push(&mut self, mut queued: QueuedJob, priority: FetchPriority) {
        // A keepalive request has its own lifetime. It must not be discarded
        // along with a speculative load that still has no response.
        let key = if queued.shared.is_none() && queued.preloaded.is_none() && !queued.keepalive() {
            SharedKey::of(&queued.job, &queued.meta)
        } else { None };
        if let Some(key) = key {
            let mut shares = matches!(queued.job.kind, ResourceKind::Stylesheet { .. } | ResourceKind::Script { .. } | ResourceKind::Module { .. } | ResourceKind::Font { .. });
            match self.shared.remove(&key) {
                Some(Shared::Preloaded { data, mut order, size, remaining, .. }) => {
                    // A failed link alone doesn't poison an independent retry.
                    // A later script tag or link in this parser can still use
                    // the response, subject to the ordinary unused-entry budget.
                    let use_reply = remaining != 0 || data.loaded();
                    let later = key.destination == RequestDestination::Script as u8 || self.scanned_links.contains(&key);
                    if self.scanning && (remaining > 1 || later && data.loaded()) {
                        let remaining = remaining.saturating_sub(1);
                        if remaining == 0 && order.0 {
                            self.preload_lru.remove(&order);
                            order.0 = false;
                            self.preload_lru.insert(order, key.clone());
                        }
                        self.shared.insert(key.clone(), Shared::Preloaded { data: data.clone(), order, size, remaining, served: true });
                        shares = false;
                    } else {
                        self.preload_lru.remove(&order);
                        self.preload_bytes -= size;
                    }
                    if use_reply { queued.preloaded = Some(data); }
                }
                Some(Shared::Preloading { id, mut waiting, preloads, speculative, elements }) => {
                    if matches!(priority, FetchPriority::RenderBlocking) {
                        if let Some(i) = self.sub_queue.iter().position(|q| q.job.fetch_id == id) {
                            self.blocking_queue.extend(self.sub_queue.remove(i));
                        }
                    }
                    waiting.push((queued, priority));
                    self.shared.insert(key, Shared::Preloading { id, waiting, preloads, speculative, elements });
                    return;
                }
                Some(earlier) => { self.shared.insert(key.clone(), earlier); shares = false; }
                None => {}
            }
            if shares {
                self.shared.insert(key.clone(), Shared::Requesting { id: queued.job.fetch_id, preloads: Vec::new() });
                queued.shared = Some(key);
            }
        }
        match (priority, queued.preloaded.is_some()) {
            (FetchPriority::RenderBlocking, true) => self.ready_blocking.push_back(queued),
            (FetchPriority::Normal, true) => self.ready_sub.push_back(queued),
            (FetchPriority::RenderBlocking, false) => self.blocking_queue.push_back(queued),
            (FetchPriority::Normal, false) => self.sub_queue.push_back(queued),
        }
    }

    /// Waiting elements share the raw answer. Each worker checks its own
    /// integrity metadata and decodes for that particular consumer.
    fn shared_ended(&mut self, key: SharedKey, id: FetchId, loaded: bool, preloaded: Option<&Arc<Preloaded>>,
        redirects: Option<Arc<[Url]>>) -> Vec<Observer> {
        match self.shared.remove(&key) {
            Some(Shared::Preloading { id: own, waiting, preloads, speculative, elements }) if own == id => {
                let served = !waiting.is_empty();
                let more = if served && !self.scanning { 0 } else { elements.saturating_sub(waiting.len()) };
                let later = key.destination == RequestDestination::Script as u8 || self.scanned_links.contains(&key);
                if !served || more > 0 || self.scanning && later && loaded {
                    // Retain a scanner failure for its particular consumer or
                    // for a link whose DOM observer is still behind the parser.
                    if let Some(answer) = preloaded.filter(|_| loaded || more > 0 || speculative && preloads.is_empty()) {
                        self.keep_preload(key, answer.clone(), more, served);
                    }
                } else {
                    self.shared.insert(key, Shared::Requested { loaded, redirects });
                }
                for (mut queued, priority) in waiting {
                    queued.preloaded = preloaded.cloned();
                    self.push(queued, priority);
                }
                preloads
            }
            Some(Shared::Requesting { id: own, preloads }) if own == id => {
                self.shared.insert(key, Shared::Requested { loaded, redirects });
                preloads
            }
            Some(another) => { self.shared.insert(key, another); Vec::new() }
            None => Vec::new(),
        }
    }
}

struct PoolState {
    queue: Mutex<PoolQueue>,
    ready: Condvar,
    client: Arc<dyn FetchExecutor>,
    config: RuntimeConfig,
    signals: Arc<ProfileSignals>,
    done: Sender<Answer>,
    doc_ctx: Mutex<DocumentFetchContext>,
    display: Arc<SessionDisplay>,
    /// Whether this pool loaded a window of the page's own (a hosted popup): a top-level
    /// browsing context besides the page's, whose requests it cannot tell from the page's.
    hosts_windows: AtomicBool,
    /// What CSS request URL modifiers change about loads the page is about to queue.
    /// Each load's in queue order: one per load queued under that key.
    overrides: Mutex<HashMap<ResourceOverrideKey, VecDeque<ResourceFetchOverride>>>,
    /// Why the body of a published answer cannot be read, until the answer is taken.
    body_errors: Mutex<HashMap<FetchId, String>>,
    /// What DevTools panels ask the workers to keep of the answers.
    capture: NetCapture,
}

impl RuntimeConfig {
    /// The workers a pool keeps once started.
    fn pool_size(&self) -> usize { self.fetch_workers.clamp(1, 8) }
}

impl PoolState {
    fn process(&self, queued: QueuedJob, overflow: bool) {
        let QueuedJob { mut exchange, job, may_embed, mut meta, reply, basic_auth, integrity, navigation, preloaded, shared, redirects } = queued;
        self.display.stamp(&mut meta);
        // Whether it loaded and, for a preload, what.
        let (mut loaded, mut kept, mut hops) = (false, None, None);
        let FetchJob { nav_id, fetch_id, kind, ref url, .. } = job;
        let decoding = preloaded.is_some();
        let image = meta.destination == RequestDestination::Image && !decoding;
        let stale = |q: &PoolQueue| q.shutdown || nav_id.0 < q.min_nav_id || q.cancelled_fetches.contains(&fetch_id);
        let mut body = None;
        let mut queue = self.queue.lock().unwrap();
        // The network operation may outlive its owner, delivery of the answer cannot.
        let keepalive = exchange.as_ref().is_some_and(|e| e.keepalive);
        let publish = if stale(&queue) && (!keepalive || queue.cancelled_fetches.contains(&fetch_id)) {
            drop(queue);
            None
        } else {
            // Buffered requests (including images chosen only by the DOM)
            // have no live reader. Register on claim with the stale check.
            let buffered = exchange.is_none() && preloaded.is_none() && matches!(url.scheme(), "http" | "https");
            let cancel = buffered.then(|| {
                let token = CancelToken::new();
                queue.cancels.insert(fetch_id, (nav_id, token.clone()));
                token
            });
            drop(queue);
            let requested_url = url.clone();
            let mut telemetry = Box::new(FetchTelemetry::begin(&job.method, kind));
            let script = self.config.script_cache.as_ref().filter(|_| matches!(kind, ResourceKind::Script { .. }))
                .and_then(|cache| cache.begin(job.origin.as_ref()).map(|context| (cache, context)));
            let reuse = preloaded.is_some();
            let preloaded = preloaded.map(|p| Arc::unwrap_or_clone(p).take(&mut telemetry)).transpose();
            // A script's own `fetch()` has no entry there.
            let preload = shared.is_some() && matches!(kind, ResourceKind::JsFetch { .. });
            let navigation = navigation.map(|request| Navigation {
                pool: self, requested_url: &requested_url, nav_id, fetch_id, request,
                sink: self.config.download_sink.as_ref(),
                control: DownloadControl::new(exchange.as_ref().unwrap().cancel.clone()), started: AtomicBool::new(false), live: Default::default(),
            });
            let mut body_error = None;
            let seen = Seen { synchronous: reply.is_some(), exchange: exchange.as_mut(), body: &mut body, telemetry: &mut telemetry, capture: &self.capture, navigation: navigation.as_ref(), body_error: &mut body_error };
            let frame = self.config.frame_responses.as_ref().filter(|_| may_embed).and_then(|inbox| {
                let (key, origin) = inbox.request(&job)?;
                Some((inbox, key, origin, meta.clone()))
            });
            let mut result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let preloaded = preloaded?;
                let site = if self.config.embedded_document { None } else if kind == ResourceKind::Document {
                    SchemefulSite::from_origin(&job.url.origin()).map(Arc::new)
                } else if let Some(top) = &meta.top_level {
                    SchemefulSite::from_origin(top).map(Arc::new)
                } else {
                    self.doc_ctx.lock().unwrap().site.clone()
                };
                // A request without explicit context takes the shown page's site only
                // when this pool serves a single top-level browsing context.
                let top_level = site.as_deref()
                    .filter(|_| meta.top_level.is_none() && kind != ResourceKind::Document && !self.hosts_windows.load(Ordering::Acquire))
                    .and_then(|site| Url::parse(site.as_str()).ok()).map(|top| top.origin());
                let fetch = || self.client.execute(job, meta, &self.config, basic_auth, Some(seen), integrity.as_ref(), preloaded, redirects.as_deref());
                let fetch = || match cancel {
                    Some(token) => upload::cancellable(token, fetch),
                    None => fetch(),
                };
                let fetch = || with_top_level_site(top_level, fetch);
                match site {
                    Some(site) => self.client.network().with_top_site(site, fetch),
                    None => fetch(),
                }
            })).unwrap_or_else(|_| Err("the resource could not be read".into()));
            // What a redirect or a refused answer set is not told.
            if matches!(requested_url.scheme(), "http" | "https") && (result.is_err() || telemetry.redirect_count > 0
                || telemetry.response_headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))) {
                self.signals.cookies_changed();
            }
            if preload {
                if let Some(error) = &body_error { result = Err(error.clone()); }
            }
            // An HTTP error fails a link but is still an HTTP response for
            // a fetch() joining the same transfer.
            loaded = result.is_ok() && (!preload || matches!(&result, Ok(DecodedPayload::Bytes { status: 200..=299, .. })));
            // Keyed by the script's `fetch()`, which is how the answer is taken.
            if let (Some(error), ResourceKind::JsFetch { fetch_id, .. }, false) = (body_error, kind, preload) {
                self.body_errors.lock().unwrap().insert(fetch_id, error);
            }
            if let Some(nav) = navigation.as_ref().filter(|n| n.started.load(Ordering::Acquire)) {
                let id = nav.control.id;
                let _ = nav.send(match result {
                    Ok(_) if !nav.control.is_canceled() => RuntimeEvent::DownloadFinished { id },
                    Ok(_) => RuntimeEvent::DownloadFailed { id, error: "Canceled".into() },
                    Err(error) => RuntimeEvent::DownloadFailed { id, error },
                });
                None
            } else if let Some(body) = navigation.as_ref().and_then(|n| n.live.get()) {
                if let Ok(payload) = &result { telemetry.decoded(payload); }
                telemetry.finished = std::time::Instant::now();
                if let Some(body) = body.upgrade() {
                    body.finish(FetchCompleted { nav_id, fetch_id, kind, requested_url, result, telemetry: Some(telemetry), script_permit: None });
                }
                None
            } else {
                if kind == ResourceKind::Document {
                    if let Some(inbox) = &self.config.frame_responses { inbox.record_navigation(nav_id.0, &requested_url, &result); }
                }
                if let Ok(payload) = &mut result {
                    telemetry.decoded(payload);
                    if let Some((inbox, key, origin, meta)) = frame { inbox.fetched(key, origin, meta, payload); }
                }
                if !reuse { telemetry.finished = std::time::Instant::now(); }
                if shared.is_some() { hops = telemetry.redirects.clone(); }
                if let (Some(reader), Ok(DecodedPayload::Bytes { status, content_type, final_url, same_origin_chain, .. })) = (&mut body, &result) {
                    let head = DecodedPayload::Bytes { status: *status, content_type: content_type.clone(), final_url: final_url.clone(),
                        same_origin_chain: *same_origin_chain, bytes: Vec::new(), headers: Vec::new(), status_text: None,
                        redirected: telemetry.redirect_count > 0, manual_redirect: false };
                    reader.report = Some(Box::new(FetchCompleted { nav_id, fetch_id, kind, requested_url: requested_url.clone(),
                        result: Ok(head), telemetry: Some(telemetry), script_permit: None }));
                    Some(FetchCompleted { nav_id, fetch_id, kind, requested_url, result, telemetry: None, script_permit: None })
                } else if preload {
                    kept = Some(Arc::new(Preloaded { answer: result, telemetry }));
                    None
                } else {
                    let script_permit = script.and_then(|(cache, context)| cache.prepare(context, result.as_ref().ok()?, &telemetry));
                    Some(FetchCompleted { nav_id, fetch_id, kind, requested_url, result, telemetry: Some(telemetry), script_permit })
                }
            }
        };

        let mut q = self.queue.lock().unwrap();
        let wake = publish.filter(|done| {
            if !stale(&q) { return true; }
            if let (Some(inbox), ResourceKind::FrameDoc { iframe_id, load_id }) = (&self.config.frame_responses, done.kind) {
                inbox.discard(crate::embedded_navigation::FrameRequestId { navigation: nav_id.0, iframe: iframe_id, load: load_id });
            }
            false
        }).is_some_and(|done| {
            if done.result.is_ok() {
                if let Some(body) = body { q.bodies.insert(fetch_id, body); }
            }
            if let Some(tx) = reply { let _ = tx.send(done); false } else { self.done.send(Answer::Head(done)).is_ok() }
        });
        q.outstanding.remove(&fetch_id);
        q.cancels.remove(&fetch_id);
        q.cancelled_fetches.remove(&fetch_id);
        if overflow {
            q.overflow_workers -= 1;
        } else {
            q.busy_pool_workers -= 1;
            q.document_workers -= usize::from(kind == ResourceKind::Document);
            q.image_workers -= usize::from(image);
            q.decoding -= usize::from(decoding);
        }
        let before = q.ready_blocking.len() + q.ready_sub.len();
        let observers = shared.map_or_else(Vec::new, |key| q.shared_ended(key, fetch_id, loaded, kept.as_ref(), hops.clone()));
        let queued = q.ready_blocking.len() + q.ready_sub.len() - before;
        let wake_workers = queued.max(1).min(q.workers.saturating_sub(q.busy_pool_workers));
        drop(q);
        for _ in 0..wake_workers { self.ready.notify_one(); }
        let mut wake = wake;
        for observer in observers {
            let done = observer.finish(loaded, kept.as_deref(), hops.as_deref());
            wake |= self.done.send(Answer::Head(done)).is_ok();
        }
        if wake {
            if let Some(wake) = &self.config.wake { wake(); }
        }
        // The answer is on its way; what it took stale is fetched again behind it.
        self.client.revalidate_stale();
    }

    /// Sends a request whose answer nothing waits for.
    fn send_lasting(&self, LastingRequest { job, mut meta, redirects }: LastingRequest) {
        self.display.stamp(&mut meta);
        let diag_url = makepad_web_net::diag::diag_enabled().then(|| job.url.clone());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.client.execute(job, meta, &self.config, None, None, None, None, redirects.as_deref())));
        self.signals.cookies_changed();
        if let Some(url) = diag_url {
            use makepad_web_net::diag::resource_failure;
            match &outcome {
                Ok(Ok(DecodedPayload::Bytes { status, final_url, .. })) if *status >= 400 => resource_failure("beacon", final_url, &status.to_string()),
                Ok(Err(err)) => resource_failure("beacon", &url, err),
                Err(_) => resource_failure("beacon", &url, "panic"),
                Ok(Ok(_)) => {}
            }
        }
        let mut q = self.queue.lock().unwrap();
        q.busy_pool_workers -= 1;
        self.ready.notify_one();
    }

    fn transferred(&self, transfer: Transfer) {
        let mut q = self.queue.lock().unwrap();
        q.busy_pool_workers -= 1;
        if matches!(transfer, Transfer::Written { .. }) { q.upload_writers -= 1; }
        self.ready.notify_one();
        drop(q);
        if self.done.send(Answer::Body(transfer)).is_ok() {
            if let Some(wake) = &self.config.wake { wake(); }
        }
    }

    fn work(&self) {
        loop {
            let mut q = self.queue.lock().unwrap();
            let job = loop {
                if let Some(job) = q.nav_queue.pop_front() { break Work::Fetch(job); }
                if let Some(request) = q.next_lasting() { break Work::Lasting(request); }
                if q.shutdown {
                    // Only detached keepalive requests remain.
                    let Some(job) = q.sub_queue.pop_front() else { return };
                    break Work::Fetch(job);
                }
                // A writer feeds an existing request. Leave room for its
                // reader even in a one-request pool with a full upload pipe.
                let limit = self.config.max_inflight_fetches;
                if !matches!(q.transfers.front(), Some(Work::Write(..))) || q.upload_writers < limit.min(q.workers.saturating_sub(1)) {
                    if let Some(work) = q.transfers.pop_front() {
                        if matches!(work, Work::Write(..)) { q.upload_writers += 1; }
                        break work;
                    }
                }
                // The document itself can be streaming while a later chunk
                // names a parser blocker. An image burst must leave it room.
                let busy = q.busy_pool_workers - q.upload_writers - q.document_workers - q.decoding;
                if let Some(job) = q.ready_blocking.pop_front() { break Work::Fetch(job); }
                if busy < limit {
                    if let Some(job) = q.blocking_queue.pop_front() {
                        if !q.admit_speculation(&job) { continue; }
                        break Work::Fetch(job);
                    }
                }
                if let Some(job) = q.ready_sub.pop_front() { break Work::Fetch(job); }
                if busy < limit {
                    let reserve = busy + 1 == limit && q.image_workers != 0
                        && q.sub_queue.front().is_some_and(|job| job.meta.destination == RequestDestination::Image);
                    if !reserve {
                        if let Some(job) = q.sub_queue.pop_front() {
                            if !q.admit_speculation(&job) { continue; }
                            break Work::Fetch(job);
                        }
                    }
                    // Warm-ups use spare baseline workers. Always leave room
                    // for a real fetch, which can grow the pool on demand.
                    if q.busy_pool_workers + 1 < limit && q.busy_pool_workers < self.config.fetch_workers {
                        if let Some(hint) = q.hints.pop_front() { break Work::Warm(hint); }
                    }
                }
                let core = self.config.pool_size();
                if q.surplus(core, Instant::now()) {
                    q.workers -= 1;
                    // This worker may have been the one waiting for what is due next.
                    if !q.timed.is_empty() { self.ready.notify_one(); }
                    return;
                }
                let shrink = (q.workers > core).then_some(q.burst.ends);
                let due = q.timed.iter().map(|(due, _)| *due).chain(shrink).min();
                q = match due {
                    Some(due) => self.ready.wait_timeout(q, due.saturating_duration_since(Instant::now())).unwrap().0,
                    None => self.ready.wait(q).unwrap(),
                };
            };
            q.busy_pool_workers += 1;
            q.burst.peak = q.burst.peak.max(q.busy_pool_workers);
            if let Work::Fetch(queued) = &job {
                q.document_workers += usize::from(queued.job.kind == ResourceKind::Document);
                q.decoding += usize::from(queued.preloaded.is_some());
                q.image_workers += usize::from(queued.preloaded.is_none() && queued.meta.destination == RequestDestination::Image);
            }
            // Another worker waits for what is due next.
            if !q.timed.is_empty() { self.ready.notify_one(); }
            drop(q);
            match job {
                Work::Fetch(job) => self.process(job, false),
                Work::Verify(observer, data) => {
                    let done = observer.finish(data.loaded(), Some(&data), data.telemetry.redirects.as_deref());
                    let mut q = self.queue.lock().unwrap();
                    q.busy_pool_workers -= 1;
                    let current = !q.shutdown && q.min_nav_id <= done.nav_id.0;
                    drop(q);
                    self.ready.notify_one();
                    if current && self.done.send(Answer::Head(done)).is_ok() {
                        if let Some(wake) = &self.config.wake { wake(); }
                    }
                }
                Work::Warm(hint) => {
                    let site = hint.site.clone().or_else(|| self.doc_ctx.lock().unwrap().site.clone());
                    if !hint.cancel.is_cancelled() {
                        let warm = || self.client.warm_connection(&hint);
                        match site {
                            Some(site) => self.client.network().with_top_site(site, warm),
                            None => warm(),
                        }
                    }
                    let mut q = self.queue.lock().unwrap();
                    q.cancels.remove(&hint.id);
                    q.busy_pool_workers -= 1;
                    self.ready.notify_one();
                }
                Work::Lasting(request) => self.send_lasting(*request),
                Work::Pull(id, mut body) => {
                    let result = body.next();
                    body.observe(&result, &self.capture);
                    if let Ok(chunk) = &result {
                        if let Some(bytes) = chunk {
                            if let Some(cache) = &mut body.cache_bytes {
                                if bytes.len() <= makepad_web_net::http_cache::MAX_CACHE_ENTRY_BYTES - cache.len()
                                    && cache.try_reserve(bytes.len()).is_ok() {
                                    cache.extend_from_slice(bytes);
                                } else {
                                    body.cache_bytes = None;
                                }
                            }
                        } else {
                            let bytes = body.cache_bytes.take();
                            body.cache_complete(bytes.as_deref());
                        }
                    }
                    self.transferred(Transfer::Read { id, body, result });
                }
                Work::Write(id, mut writer, bytes) => {
                    let result = writer.write(&bytes);
                    self.transferred(Transfer::Written { id, writer, result });
                }
            }
        }
    }
}

pub struct FetchPool {
    state: Arc<PoolState>,
    rx: Receiver<Answer>,
    pending_heads: RefCell<VecDeque<FetchCompleted>>,
    html: RefCell<VecDeque<HtmlProgress>>,
    /// The body of the shown document, when another page's navigation asked for it.
    taken_over: RefCell<Option<LiveBody>>,
    transfers: RefCell<VecDeque<Transfer>>,
    early_hints: RefCell<VecDeque<EarlyHint>>,
    pool_size: usize,
    next_handle: Cell<u64>,
    /// `Audio` or `Video`: the element each media load that is about to be queued is for.
    media: RefCell<HashMap<u64, RequestDestination>>,
}

pub type FetchWorkerHandle = FetchPool;

impl crate::PageSession {
    /// For an embedder that supplies complete responses and per-hop timings.
    /// The default NetTransport stream shim discards that timing information.
    pub fn with_buffered_transport<T: NetTransport + 'static>(
        viewport: makepad_web_types::Size, config: RuntimeConfig, transport: T,
    ) -> Self {
        let worker = FetchPool::spawn_client(transport, AddressSpaces::unrestricted(), &config, NetLimits::default(), true);
        Self::with_worker(viewport, config, worker)
    }
}

impl FetchPool {
    pub fn spawn_socket(config: &RuntimeConfig, limits: NetLimits) -> Self {
        let spaces = if config.allow_local_network { AddressSpaces::unrestricted() } else { AddressSpaces::default() };
        Self::spawn_client(PageSocketTransport(config.wire_profile.h2_profile()), spaces, config, limits, false)
    }

    pub fn spawn_with_transport<T: NetTransport + 'static>(transport: T, config: &RuntimeConfig, limits: NetLimits) -> Self {
        // Supplied transports (including offline mocks) own all their I/O.
        // In-memory routes have already reached EOF when their head is available.
        let buffered = (&transport as &dyn std::any::Any).is::<makepad_web_net::MockTransport>();
        Self::spawn_client(transport, AddressSpaces::unrestricted(), config, limits, buffered)
    }

    fn spawn_client<T: NetTransport + 'static>(transport: T, spaces: AddressSpaces, config: &RuntimeConfig, limits: NetLimits, buffered: bool) -> Self {
        let cookies = config.shared_cookies.clone().unwrap_or_else(|| Arc::new(SharedCookieJar::in_memory()));
        let profile = config.client_profile();
        let client = Arc::new(SharedFetchClient::with_cookies_and_profile(upload::Transport { inner: transport, buffered }, limits, cookies, profile).with_address_spaces(Arc::new(spaces)));
        Self::spawn_with_client(client, config, Arc::new(SessionDisplay::new()))
    }

    fn spawn_with_client(client: Arc<dyn FetchExecutor>, config: &RuntimeConfig, display: Arc<SessionDisplay>) -> Self {
        let (done, rx) = channel();
        let state = Arc::new(PoolState {
            queue: Mutex::default(), ready: Condvar::new(), config: config.clone(), signals: ProfileSignals::of(&config.profile_id), done, client,
            doc_ctx: Mutex::default(), display, hosts_windows: AtomicBool::new(false), overrides: Mutex::default(), body_errors: Mutex::default(), capture: NetCapture::new(),
        });
        // Its threads start with the first work for them ([`Self::staff`]).
        let pool_size = config.pool_size();
        Self { state, rx, pending_heads: RefCell::default(), html: RefCell::default(), taken_over: RefCell::default(), transfers: RefCell::default(), early_hints: RefCell::default(), pool_size, next_handle: Cell::new(0), media: RefCell::default() }
    }

    /// What a worker thread of this document fetches through: the same client and configuration.
    pub(crate) fn worker_client(&self) -> WorkerFetchClient {
        WorkerFetchClient { client: self.state.client.clone(), config: self.state.config.clone(), display: self.state.display.clone() }
    }

    /// What the session shows from now on, for the display client hints of its requests.
    pub(crate) fn set_display(&self, device_pixel_ratio: f32, page_dark: bool, user_dark: bool) {
        self.state.display.set(device_pixel_ratio, page_dark, user_dark);
    }

    /// From now on the workers keep the whole text of every script they fetch.
    pub(crate) fn keep_script_sources(&self) {
        self.state.capture.keep_sources();
    }

    /// Whether the workers make a preview of each answer for the Network panel (on at first).
    pub(crate) fn set_keep_network_previews(&self, keep: bool) {
        self.state.capture.set_previews(keep);
    }

    /// The number of the previews setting in force: a preview made under another is not kept.
    pub(crate) fn network_preview_gen(&self) -> u64 {
        self.state.capture.preview_gen()
    }

    pub(crate) fn handle(&self) -> u64 {
        let id = self.next_handle.get() + 1;
        self.next_handle.set(id);
        id
    }

    /// Queues a load for the shown document; its referrer is that document,
    /// read now, on the caller's thread.
    pub fn submit(&self, job: FetchJob) -> Result<(), String> {
        let meta = self.document_metadata(&job);
        self.submit_resource(job, meta, FetchPriority::Normal)
    }

    pub(crate) fn submit_resource(&self, job: FetchJob, meta: FetchMetadata, priority: FetchPriority) -> Result<(), String> {
        self.submit_queued(self.prepare(job, meta, None, None), priority)
    }

    fn document_metadata(&self, job: &FetchJob) -> FetchMetadata {
        let ctx = self.state.doc_ctx.lock().unwrap();
        let initiated = job.kind != ResourceKind::Document || job.origin.is_some();
        FetchMetadata {
            destination: destination(job.kind),
            referrer: ctx.url.clone().filter(|_| initiated),
            referrer_policy: ctx.referrer_policy,
            user_activated: !initiated,
            embedder_policy: ctx.embedder_policy,
            ..Default::default()
        }
    }

    /// Queues `job`, first applying the request URL modifiers the page registered for it.
    pub(crate) fn submit_with_meta(&self, job: FetchJob, meta: FetchMetadata, reply: Option<Sender<FetchCompleted>>,
        basic_auth: Option<String>) -> Result<(), String> {
        self.submit_queued(self.prepare(job, meta, reply, basic_auth), FetchPriority::Normal)
    }

    pub(crate) fn submit_stream(&self, job: FetchJob, meta: FetchMetadata, auth: Option<String>,
        redirects: Option<Box<crate::csp::RedirectCheck>>, exchange: Exchange, reply: Option<Sender<FetchCompleted>>) -> Result<(), String> {
        let mut queued = self.prepare(job, meta, reply, auth);
        queued.redirects = redirects;
        if matches!(queued.job.url.scheme(), "http" | "https") { queued.exchange = Some(exchange); }
        self.submit_queued(queued, FetchPriority::Normal)
    }

    pub(crate) fn take_body(&self, id: FetchId) -> Option<Box<ResponseBody>> {
        self.state.queue.lock().unwrap().bodies.remove(&id)
    }

    pub(crate) fn pull(&self, id: FetchId, body: Box<ResponseBody>) {
        let mut q = self.state.queue.lock().unwrap();
        q.transfers.push_back(Work::Pull(id, body));
        self.dispatch(&mut q);
    }

    pub(crate) fn write_upload(&self, id: FetchId, writer: BodyWriter, bytes: Vec<u8>) {
        let mut q = self.state.queue.lock().unwrap();
        q.transfers.push_back(Work::Write(id, writer, bytes));
        self.dispatch(&mut q);
    }

    /// Starts the pool's own workers as work comes, `coming` jobs of it on their way to the
    /// queue: one more than are busy with it, up to [`Self::pool_size`]. `false` when no worker
    /// runs and none can be started.
    fn staff(&self, q: &mut PoolQueue, coming: usize) -> bool {
        let work = q.busy_pool_workers + coming + q.queued();
        while q.workers < self.pool_size && q.workers <= work {
            if let Err(e) = self.start_thread(q) {
                if q.workers == 0 { eprintln!("web: no fetch worker: {e}"); }
                break;
            }
        }
        q.workers != 0
    }

    fn start_thread(&self, q: &mut PoolQueue) -> std::io::Result<()> {
        let state = self.state.clone();
        std::thread::Builder::new().name(format!("web-fetch-{}", q.workers)).spawn(move || state.work())?;
        q.workers += 1;
        if q.workers > self.pool_size {
            let now = Instant::now();
            if q.workers == self.pool_size + 1 || now >= q.burst.ends { (q.burst.peak, q.burst.ends) = (q.busy_pool_workers, now + q.burst.window); }
            q.burst.keep = q.burst.keep.max(q.workers);
        }
        Ok(())
    }

    // A transport pull can block in the OS. Grow the reusable pool on demand
    // up to the configured concurrent requests, allowing a paired upload writer.
    fn dispatch(&self, q: &mut PoolQueue) {
        self.staff(q, 0);
        let ready = q.ready_blocking.len() + q.ready_sub.len();
        let work = q.queued();
        let paired = q.workers == 1 && matches!(q.transfers.front(), Some(Work::Write(..)));
        let limit = self.state.config.max_inflight_fetches;
        // Leave a worker for a ready consumer when all network slots are
        // blocked. A writer can also run alongside the request it feeds.
        let writers = if q.transfers.is_empty() { q.upload_writers } else { limit };
        let capacity = limit.saturating_add(writers).saturating_add(q.document_workers).saturating_add(usize::from(ready != 0));
        if (paired || q.busy_pool_workers + work > q.workers) && q.workers < capacity {
            if let Err(e) = self.start_thread(q) { eprintln!("web: keeping request queued: {e}"); }
        }
        self.state.ready.notify_one();
    }

    /// [`Self::submit_with_meta`], following only the redirects that `redirects` allows.
    pub(crate) fn submit_checked(&self, job: FetchJob, meta: FetchMetadata, redirects: Option<Box<crate::csp::RedirectCheck>>) -> Result<(), String> {
        self.submit_checked_with_reply(job, meta, redirects, None)
    }

    pub(crate) fn submit_checked_with_reply(&self, job: FetchJob, meta: FetchMetadata,
        redirects: Option<Box<crate::csp::RedirectCheck>>, reply: Option<Sender<FetchCompleted>>) -> Result<(), String> {
        let mut queued = self.prepare(job, meta, reply, None);
        queued.redirects = redirects;
        self.submit_queued(queued, FetchPriority::Normal)
    }

    /// All parser-created consumers have now had a turn. In particular
    /// several image or style tags may have resolved to one DOM load.
    pub(crate) fn finish_scanner(&self) {
        let mut q = self.state.queue.lock().unwrap();
        if !q.scanning { return; }
        q.scanning = false;
        q.scanned_links.clear();
        let PoolQueue { shared, preload_bytes, preload_lru, .. } = &mut *q;
        for (key, state) in shared {
            let Shared::Preloaded { order, data, size, served, .. } = state else { continue };
            if *served {
                preload_lru.remove(order);
                *preload_bytes -= *size;
                *state = Shared::Requested { loaded: data.loaded(), redirects: data.telemetry.redirects.clone() };
            } else if order.0 {
                preload_lru.remove(order);
                order.0 = false;
                preload_lru.insert(*order, key.clone());
            }
        }
    }

    /// `site`: the top-level site the connection is for, when that is not the shown document's.
    pub(crate) fn warm_connection(&self, nav: NavId, initiator: Origin, url: Url, kind: ConnectionHint, site: Option<Arc<SchemefulSite>>) {
        if self.state.config.max_inflight_fetches <= 1 { return; }
        let mut q = self.state.queue.lock().unwrap();
        if q.shutdown || nav.0 < q.min_nav_id || !self.staff(&mut q, 1) { return; }
        let id = FetchId(self.handle());
        let cancel = CancelToken::new();
        q.cancels.insert(id, (nav, cancel.clone()));
        q.hints.push_back(Warmup { id, initiator, url, kind, site, cancel });
        self.state.ready.notify_one();
    }

    /// Warms a connection to `url`, which the 103 answer to hop `hop` of navigation `nav` names,
    /// in the partition of the hop's site.
    pub(crate) fn early_connect(&self, nav: NavId, hop: &Url, url: Url) {
        {
            let mut q = self.state.queue.lock().unwrap();
            let origin = url.origin();
            if q.early.connects.contains(&origin) || q.early.connects.len() >= MAX_EARLY_CONNECTS { return; }
            q.early.connects.push(origin);
        }
        let site = SchemefulSite::from_origin(&hop.origin()).map(Arc::new);
        self.warm_connection(nav, hop.origin(), url, ConnectionHint::Preconnect, site);
    }

    /// Preloads what the 103 answer to hop `hop` of the navigation names, in the partition of the
    /// hop's site. Its document takes it as it would a scanner's preload, once the final answer
    /// came from that hop ([`Self::settle_early_hints`]).
    pub(crate) fn early_preload(&self, hop: &Url, job: FetchJob, meta: FetchMetadata, redirects: Option<Box<crate::csp::RedirectCheck>>,
        priority: FetchPriority) {
        let mut queued = self.prepare(job, meta, None, None);
        let Some(key) = SharedKey::of(&queued.job, &queued.meta) else { return };
        {
            let mut q = self.state.queue.lock().unwrap();
            if q.early.preloads.len() >= MAX_EARLY_PRELOADS { return; }
            q.early.preloads.push((hop.without_fragment(), queued.job.fetch_id, key));
        }
        queued.redirects = redirects;
        queued.meta.top_level = Some(hop.origin());
        let _ = self.preload(queued, PreloadSource::Scanner { priority, element: false });
    }

    /// The navigation's final answer came from `answered`, or there is none: it failed, was
    /// refused or downloads. What a 103 of another hop preloaded is no part of the document and
    /// goes unread; the connections hints warmed stay, carrying nothing of the page.
    pub(crate) fn settle_early_hints(&self, answered: Option<&Url>) {
        let answered = answered.map(Url::without_fragment);
        let mut q = self.state.queue.lock().unwrap();
        let PoolQueue { early, shared, preload_lru, preload_bytes, outstanding, cancelled_fetches, cancels, .. } = &mut *q;
        let mut tokens = Vec::new();
        for (hop, id, key) in std::mem::take(&mut early.preloads) {
            if answered.as_ref() == Some(&hop) { continue; }
            match shared.get(&key) {
                Some(Shared::Preloading { id: own, .. }) if *own == id => {
                    if outstanding.contains(&id) { cancelled_fetches.insert(id); }
                    tokens.extend(cancels.remove(&id).map(|(_, token)| token));
                }
                Some(&Shared::Preloaded { order, size, .. }) => {
                    preload_lru.remove(&order);
                    *preload_bytes -= size;
                    shared.remove(&key);
                }
                _ => {}
            }
        }
        early.connects.clear();
        drop(q);
        for token in tokens { token.cancel(); }
    }

    /// Scanner discoveries have no DOM events. Every explicit link observing
    /// the same transfer receives its own completion, regardless of who led.
    pub(crate) fn submit_preload(&self, job: FetchJob, meta: FetchMetadata, redirects: Option<Box<crate::csp::RedirectCheck>>,
        source: PreloadSource) -> Result<(), String> {
        let mut queued = self.prepare(job, meta, None, None);
        queued.redirects = redirects;
        self.preload(queued, source)
    }

    fn preload(&self, mut queued: QueuedJob, source: PreloadSource) -> Result<(), String> {
        // Fragments select views of a shared image at decode time. Only
        // a fragment set by a redirect can override a consumer's own.
        if queued.meta.destination == RequestDestination::Image { queued.job.url.set_hash(""); }
        let (priority, element, link) = match source {
            PreloadSource::Scanner { priority, element } => (priority, usize::from(element), None),
            PreloadSource::Link(integrity) => {
                let link = Observer { done: preload_loaded(&queued.job), redirects: queued.redirects.clone(), integrity, mode: queued.job.mode };
                (FetchPriority::Normal, 0, Some(link))
            }
        };
        let Some(key) = SharedKey::of(&queued.job, &queued.meta) else {
            if let Some(link) = link {
                queued.integrity = Some(IntegrityCheck { metadata: link.integrity, author_cors: true });
                return self.submit_queued(queued, priority);
            }
            return Ok(());
        };
        let mut q = self.state.queue.lock().unwrap();
        if q.shutdown || self.state.config.max_inflight_fetches == 0 || !self.staff(&mut q, 1) {
            return Err("no fetch worker available".into());
        }
        q.scanning |= link.is_none();
        if link.is_none() && element == 0 { q.scanned_links.insert(key.clone()); }
        let full = q.preload_full();
        let mut reserve = None;
        let mut hops = None;
        let loaded = match q.shared.get_mut(&key) {
            None if full && link.is_none() => return Ok(()),
            None => {
                q.shared.insert(key.clone(), Shared::Preloading { id: queued.job.fetch_id, waiting: Vec::new(),
                    speculative: link.is_none(), elements: element, preloads: link.into_iter().collect() });
                queued.shared = Some(key);
                drop(q);
                return self.submit_queued(queued, priority);
            }
            Some(Shared::Preloading { preloads, speculative, elements, .. }) => {
                *speculative |= link.is_none();
                *elements += element;
                preloads.extend(link);
                return Ok(());
            }
            Some(Shared::Requesting { preloads, .. }) => { preloads.extend(link); return Ok(()); }
            Some(Shared::Requested { loaded, redirects }) => {
                hops.clone_from(redirects);
                *loaded
            }
            Some(Shared::Preloaded { data, remaining, order, .. }) => {
                if element > 0 && *remaining == 0 {
                    reserve = Some(*order);
                    order.0 = true;
                }
                *remaining += element;
                if link.as_ref().is_some_and(|link| !link.integrity.is_empty() || link.redirects.is_some() && data.telemetry.redirects.is_some()) {
                    let data = data.clone();
                    q.transfers.push_back(Work::Verify(Box::new(link.unwrap()), data));
                    self.dispatch(&mut q);
                    return Ok(());
                }
                data.loaded()
            }
        };
        if let Some(old) = reserve {
            q.preload_lru.remove(&old);
            q.preload_lru.insert((true, old.1), key);
        }
        drop(q);
        if let Some(link) = link {
            let done = link.finish(loaded, None, hops.as_deref());
            self.state.done.send(Answer::Head(done)).map_err(|e| e.to_string())?;
            if let Some(wake) = &self.state.config.wake { wake(); }
        }
        Ok(())
    }

    fn prepare(&self, mut job: FetchJob, mut meta: FetchMetadata, reply: Option<Sender<FetchCompleted>>,
        basic_auth: Option<String>) -> QueuedJob {
        if let ResourceKind::Media { media_id } = job.kind {
            if let Some(element) = self.media.borrow_mut().remove(&media_id) { meta.destination = element; }
        }
        let integrity = ResourceOverrideKey::of(job.kind, &job.url).and_then(|key| {
            let mut overrides = self.state.overrides.lock().unwrap();
            let queue = overrides.get_mut(&key)?;
            let next = queue.pop_front();
            if queue.is_empty() { overrides.remove(&key); }
            next
        }).and_then(|o| o.apply(&mut job, &mut meta));
        QueuedJob { exchange: None, job, may_embed: false, meta, reply, basic_auth, integrity, navigation: None, preloaded: None, shared: None, redirects: None }
    }

    /// Registers the element the load `media_id` is for, before that load is queued.
    pub(crate) fn set_media_destination(&self, media_id: u64, element: RequestDestination) {
        self.media.borrow_mut().insert(media_id, element);
    }

    /// Apply a valid element policy to the next load with this key.
    pub(crate) fn set_element_referrer(&self, key: ResourceOverrideKey, policy: Option<&str>) {
        if let Some(policy) = policy.and_then(ReferrerPolicy::parse_token) {
            self.set_override(key, ResourceFetchOverride { referrer_policy: Some(policy), ..Default::default() });
        }
    }

    /// Registers the request modifiers of this element or CSS `url()` before its load is queued.
    pub(crate) fn set_override(&self, key: ResourceOverrideKey, value: ResourceFetchOverride) {
        if !value.is_empty() { self.state.overrides.lock().unwrap().entry(key).or_default().push_back(value); }
    }

    /// Queues a document load with the referrer and activation it was asked with.
    pub fn submit_navigation(&self, nav: NavFetchJob) -> Result<(), String> {
        let request = self.state.config.download_sink.as_ref().map(|_| NavigationRequest { hint: None, progressive: false, cache: CacheMode::Default });
        self.submit_document_nav(nav, ResourceKind::Document, RequestDestination::Document, false, request)
    }

    pub(crate) fn submit_navigation_with_hint(&self, nav: NavFetchJob, hint: Option<String>, cache: CacheMode) -> Result<(), String> {
        let request = NavigationRequest { hint, progressive: true, cache };
        self.submit_document_nav(nav, ResourceKind::Document, RequestDestination::Document, false, Some(request))
    }

    pub(crate) fn take_download(&self, id: FetchId) -> bool {
        self.state.queue.lock().unwrap().downloads.remove(&id)
    }

    /// `destination` is the frame element's: `iframe`, `object` or `embed`, or `document` for a
    /// window the page hosts (a popup).
    pub(crate) fn submit_frame_nav(&self, nav: NavFetchJob, iframe_id: u64, load_id: u64, may_embed: bool,
        destination: RequestDestination) -> Result<(), String> {
        if destination == RequestDestination::Document { self.state.hosts_windows.store(true, Ordering::Release); }
        self.submit_document_nav(nav, ResourceKind::FrameDoc { iframe_id, load_id }, destination, may_embed, None)
    }

    fn submit_document_nav(&self, nav: NavFetchJob, kind: ResourceKind, destination: RequestDestination, may_embed: bool, navigation: Option<NavigationRequest>) -> Result<(), String> {
        let meta = FetchMetadata {
            destination, referrer: nav.referrer,
            referrer_policy: nav.referrer_policy, user_activated: nav.user_activated,
            ..Default::default()
        };
        let job = FetchJob {
            nav_id: nav.nav_id, fetch_id: nav.fetch_id, kind, url: nav.url,
            origin: nav.origin, allow_file: nav.allow_file, method: nav.method, headers: nav.headers,
            body: nav.body, mode: RequestMode::Navigate, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
        };
        let navigation = navigation.filter(|_| !self.state.config.embedded_document && matches!(job.url.scheme(), "http" | "https"));
        let exchange = navigation.as_ref().map(|_| Exchange { cancel: CancelToken::new(), keepalive: false, upload: None, last_id: None });
        self.submit_queued(QueuedJob { exchange, job, may_embed, navigation, meta, reply: None, basic_auth: None, integrity: None, preloaded: None, shared: None, redirects: None }, FetchPriority::Normal)
    }

    /// Queues a beacon; false when no worker can take it.
    pub fn submit_beacon(&self, job: BeaconJob) -> bool { self.submit_lasting(job.into_request()) }

    pub(crate) fn submit_lasting(&self, request: LastingRequest) -> bool {
        let mut q = self.state.queue.lock().unwrap();
        if q.shutdown || q.lasting_queue.len() >= MAX_QUEUED_BEACONS || !self.staff(&mut q, 1) {
            return false;
        }
        q.lasting_queue.push_back(Box::new(request));
        self.state.ready.notify_one();
        true
    }

    /// Sends `request` after `delay`, whatever its page is doing then, unless it was sent or
    /// given up before.
    pub(crate) fn send_deferred(&self, request: &Arc<DeferredRequest>, delay: Duration) {
        let mut q = self.state.queue.lock().unwrap();
        self.staff(&mut q, 1);
        if delay.is_zero() {
            q.lasting_queue.extend(request.end(Deferral::Sent));
        } else if let Some(due) = Instant::now().checked_add(delay) {
            q.timed.retain(|(_, request)| request.pending());
            q.timed.push((due, request.clone()));
        }
        self.state.ready.notify_one();
    }

    /// The document whose loads follow: its URL is their referrer and its COEP governs subresources.
    pub fn set_document_context(&self, url: Option<Url>, referrer_policy: ReferrerPolicy, embedder_policy: CrossOriginEmbedderPolicy) {
        let site = url.as_ref().and_then(|u| makepad_web_net::origin::SchemefulSite::from_origin(&u.origin())).map(Arc::new);
        *self.state.doc_ctx.lock().unwrap() = DocumentFetchContext { url, site, referrer_policy, embedder_policy };
    }
    pub fn set_document_url(&self, url: Url) {
        self.state.doc_ctx.lock().unwrap().url = Some(url);
    }
    pub fn set_referrer_policy(&self, referrer_policy: ReferrerPolicy) {
        self.state.doc_ctx.lock().unwrap().referrer_policy = referrer_policy;
    }

    fn submit_queued(&self, job: QueuedJob, priority: FetchPriority) -> Result<(), String> {
        let mut q = self.state.queue.lock().unwrap();
        let document = job.job.kind == ResourceKind::Document;
        if q.shutdown || (!document && self.state.config.max_inflight_fetches == 0) {
            return Err("no fetch worker available".into());
        }
        // A document whose address holds it takes no I/O: a new tab's page needs no worker.
        let inline = document && matches!(job.job.url.scheme(), "about" | "data");
        if !inline && !self.staff(&mut q, 1) { return Err("no fetch worker available".into()); }
        let id = job.job.fetch_id;
        q.outstanding.insert(id);
        // AbortSignal retains the cancel token for explicit aborts. Navigation and
        // pool shutdown cancel only requests whose owner must stay alive.
        if let Some(exchange) = job.exchange.as_ref().filter(|e| !e.keepalive) {
            q.cancels.insert(id, (job.job.nav_id, exchange.cancel.clone()));
        }
        if inline {
            q.overflow_workers += 1;
            drop(q);
            self.state.process(job, true);
        } else if document && q.busy_pool_workers >= self.pool_size && q.overflow_workers < 8 {
            q.overflow_workers += 1;
            let state = self.state.clone();
            drop(q);
            if let Err(e) = std::thread::Builder::new().name("web-fetch-nav".into()).spawn(move || state.process(job, true)) {
                let mut q = self.state.queue.lock().unwrap();
                q.overflow_workers -= 1;
                q.outstanding.remove(&id);
                q.cancels.remove(&id);
                return Err(e.to_string());
            }
        } else {
            if document { q.nav_queue.push_back(job); } else { q.push(job, priority); }
            if self.pool_size == 1 && q.document_workers == 0 && q.transfers.is_empty()
                && q.ready_blocking.is_empty() && q.ready_sub.is_empty() {
                // A caller can request a serial queue with strict parser priority.
                self.state.ready.notify_one();
            } else {
                self.dispatch(&mut q);
            }
        }
        Ok(())
    }

    pub fn cancel_before(&self, nav_id: NavId) {
        let mut q = self.state.queue.lock().unwrap();
        q.min_nav_id = q.min_nav_id.max(nav_id.0);
        if let Some(inbox) = &self.state.config.frame_responses { inbox.cancel_before(nav_id.0); }
        // Registered overrides and media elements belong to the document being left.
        self.state.overrides.lock().unwrap().clear();
        self.media.borrow_mut().clear();
        self.taken_over.take();
        q.hints.clear();
        q.transfers.retain(|work| !matches!(work, Work::Verify(observer, _) if observer.done.nav_id.0 < nav_id.0));
        // So do what it preloaded and what waits for that.
        q.preload_lru.clear();
        q.scanning = false;
        q.scanned_links.clear();
        q.preload_bytes = 0;
        q.early = EarlyHinted::default();
        for shared in std::mem::take(&mut q.shared).into_values() {
            if let Shared::Preloading { waiting, .. } = shared { q.sub_queue.extend(waiting.into_iter().map(|(queued, _)| queued)); }
        }
        let PoolQueue { nav_queue, blocking_queue, sub_queue, ready_blocking, ready_sub, outstanding, cancelled_fetches, min_nav_id, .. } = &mut *q;
        for queue in [nav_queue, blocking_queue, sub_queue, ready_blocking, ready_sub] {
            queue.retain(|queued| {
                let job = &queued.job;
                if job.nav_id.0 >= *min_nav_id || queued.keepalive() { return true; }
                outstanding.remove(&job.fetch_id);
                cancelled_fetches.remove(&job.fetch_id);
                false
            });
        }
        let mut tokens = Vec::new();
        q.cancels.retain(|_, (nav, token)| {
            if nav.0 >= nav_id.0 { return true; }
            tokens.push(token.clone());
            false
        });
        let bodies = std::mem::take(&mut q.bodies);
        self.state.ready.notify_all();
        drop(q);
        for token in tokens { token.cancel(); }
        drop(bodies);
    }

    pub fn cancel_fetch(&self, id: FetchId) {
        let mut q = self.state.queue.lock().unwrap();
        if q.outstanding.contains(&id) { q.cancelled_fetches.insert(id); }
        let cancel = q.cancels.remove(&id);
        let body = q.bodies.remove(&id);
        drop(q);
        if let Some((_, token)) = cancel { token.cancel(); }
        drop(body);
    }

    /// Why the body of the answer to `id` cannot be read, when only its head arrived.
    pub(crate) fn take_body_error(&self, id: FetchId) -> Option<String> {
        self.state.body_errors.lock().unwrap().remove(&id)
    }

    /// Drain every queued worker message into `pending_heads` and `transfers` so streaming
    /// `Answer::Body` chunks are never trapped behind a burst of `Answer::Head` completions.
    fn drain_rx(&self, first: Option<Answer>) {
        let mut heads = self.pending_heads.borrow_mut();
        let mut transfers = self.transfers.borrow_mut();
        for answer in first.into_iter().chain(self.rx.try_iter()) {
            match answer {
                Answer::Html(pipe) => {
                    let progress = pipe.lock().unwrap().take().unwrap();
                    self.html.borrow_mut().push_back(progress);
                }
                Answer::Head(done) => heads.push_back(done),
                Answer::Body(transfer) => transfers.push_back(transfer),
                Answer::EarlyHints(hint) => self.early_hints.borrow_mut().push_back(hint),
            }
        }
    }

    /// The rest of `body` comes to this page, as the answer to its request `fetch_id`.
    pub(crate) fn take_over(&self, body: LiveBody, nav_id: NavId, fetch_id: FetchId) {
        body.0.take_over(BodyTaker { done: self.state.done.clone(), wake: self.state.config.wake.clone(), nav_id, fetch_id });
        self.taken_over.replace(Some(body));
    }

    /// Taken before the corresponding terminal head, even when both arrived in one turn.
    pub(crate) fn take_html(&self) -> VecDeque<HtmlProgress> { self.html.take() }

    /// Like [`Self::take_html`]: what arrived ahead of the final answer.
    pub(crate) fn take_early_hints(&self) -> VecDeque<EarlyHint> { self.early_hints.take() }

    pub(crate) fn take_transfers(&self) -> VecDeque<Transfer> {
        self.drain_rx(None);
        self.transfers.take()
    }

    pub fn try_recv(&self) -> Option<FetchCompleted> {
        self.drain_rx(None);
        self.pending_heads.borrow_mut().pop_front()
    }

    /// Pop the next arrived response whose latency directly drives script/media deadlines
    /// (`Xhr`, `JsFetch`, `Media`), leaving bulk subresource heads queued in FIFO order.
    pub(crate) fn try_recv_urgent(&self) -> Option<FetchCompleted> {
        self.drain_rx(None);
        let mut heads = self.pending_heads.borrow_mut();
        let idx = heads.iter().position(|d| matches!(
            d.kind,
            ResourceKind::Xhr { .. } | ResourceKind::JsFetch { .. } | ResourceKind::Media { .. }
        ))?;
        heads.remove(idx)
    }

    /// Draining the channel consumes the wake for both kinds of answer.
    /// A queued transfer needs a turn even when no response head arrived.
    pub(crate) fn has_pending_answers(&self) -> bool {
        self.drain_rx(None);
        !self.pending_heads.borrow().is_empty() || !self.transfers.borrow().is_empty() || !self.html.borrow().is_empty()
            || !self.early_hints.borrow().is_empty()
    }

    pub(crate) fn drop_heads_before(&self, nav_id: NavId) {
        self.drain_rx(None);
        self.pending_heads.borrow_mut().retain(|d| d.nav_id.0 >= nav_id.0);
        self.html.borrow_mut().retain(|d| d.nav_id.0 >= nav_id.0);
        self.early_hints.borrow_mut().retain(|hint| hint.nav_id.0 >= nav_id.0);
    }

    /// Wait for a head or a new transfer. A transfer already queued for the
    /// page must not prevent a caller waiting for the next response head.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<FetchCompleted> {
        if self.pending_heads.borrow().is_empty() {
            self.drain_rx(Some(self.rx.recv_timeout(timeout).ok()?));
        }
        self.pending_heads.borrow_mut().pop_front()
    }

    /// How close to the user what the documents of `origin` connect to may be.
    pub(crate) fn network(&self) -> Arc<NetworkContext> { self.state.client.network() }
    pub(crate) fn address_space(&self, origin: &Origin) -> AddressSpace { self.state.client.address_space(origin) }
    pub(crate) fn cookie_header_for_ws(&self, url: &Url, origin: &Origin) -> String {
        self.state.client.cookie_header_for_ws(url, origin)
    }
    pub(crate) fn set_cookie_from_ws(&self, url: &Url, origin: &Origin, field: &str) -> bool {
        let stored = self.state.client.set_cookie_from_ws(url, origin, field);
        if stored { self.state.signals.cookies_changed(); }
        stored
    }
    pub(crate) fn register_blob(&self, origin: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError> {
        self.state.client.register_blob(origin, mime, data)
    }
    pub(crate) fn revoke_blob(&self, origin: &Origin, url: &Url) -> bool {
        self.state.client.revoke_blob(origin, url)
    }
    pub(crate) fn signals(&self) -> &Arc<ProfileSignals> { &self.state.signals }
    pub fn cookie_header_for_js(&self, url: &Url) -> String { self.document_cookie(url, &url.origin()) }
    pub fn set_cookie_from_js(&self, url: &Url, field: &str) -> bool { self.set_document_cookie(url, &url.origin(), field) }
    /// `document.cookie` of a document at `url` whose top-level document is of the origin `top`.
    pub(crate) fn document_cookie(&self, url: &Url, top: &Origin) -> String { self.state.client.document_cookie(url, top) }
    pub(crate) fn set_document_cookie(&self, url: &Url, top: &Origin, field: &str) -> bool {
        let stored = self.state.client.set_document_cookie(url, top, field);
        if stored { self.state.signals.cookies_changed(); }
        stored
    }
    pub(crate) fn script_cookies(&self, url: &Url, top: &Origin) -> Vec<ScriptCookie> { self.state.client.script_cookies(url, top) }
}

/// A document's fetch client (cookies, blob URLs, transport, limits), shared by its workers' own pools.
#[derive(Clone)]
pub(crate) struct WorkerFetchClient {
    client: Arc<dyn FetchExecutor>,
    config: RuntimeConfig,
    /// The display of the session that started the worker, which its loads report.
    display: Arc<SessionDisplay>,
}

impl WorkerFetchClient {
    /// A dedicated worker's own pool.
    pub(crate) fn spawn_pool(&self, wake: Option<crate::WakeFn>) -> FetchPool {
        let config = RuntimeConfig { wake, fetch_workers: self.config.fetch_workers.min(2), ..self.config.clone() };
        FetchPool::spawn_with_client(self.client.clone(), &config, self.display.clone())
    }
    /// A service worker's own pool, as large as a page's, whose loads it may all proxy: what it
    /// fetches never goes through a service worker again.
    pub(crate) fn spawn_pool_no_sw(&self, wake: Option<crate::WakeFn>) -> FetchPool {
        let config = RuntimeConfig { wake, skip_service_worker: true, ..self.config.clone() };
        FetchPool::spawn_with_client(self.client.clone(), &config, self.display.clone())
    }
    /// One fetch on the caller's thread around every service worker (a worker script's load).
    pub(crate) fn fetch_bypass_sw(&self, job: FetchJob, destination: RequestDestination) -> Result<DecodedPayload, String> {
        let mut meta = FetchMetadata { destination, ..Default::default() };
        self.display.stamp(&mut meta);
        self.client.execute(job, meta, &RuntimeConfig { skip_service_worker: true, ..self.config.clone() }, None, None, None, None, None)
    }
    /// This client as the service worker registry keeps it: no registry of its own (no cycle), no wake.
    pub(crate) fn for_service_worker(&self) -> Self {
        let config = RuntimeConfig { wake: None, skip_service_worker: true, shared_sw_registry: Arc::default(), ..self.config.clone() };
        Self { client: self.client.clone(), config, display: self.display.clone() }
    }
    pub(crate) fn config(&self) -> &RuntimeConfig { &self.config }
}

impl Drop for FetchPool {
    fn drop(&mut self) {
        let mut q = self.state.queue.lock().unwrap();
        q.shutdown = true;
        let pending = std::mem::take(&mut q.cancels);
        let transfers = std::mem::take(&mut q.transfers);
        let bodies = std::mem::take(&mut q.bodies);
        q.min_nav_id = u64::MAX;
        q.nav_queue.clear();
        q.hints.clear();
        q.ready_blocking.clear();
        q.ready_sub.clear();
        q.blocking_queue.clear();
        q.sub_queue.retain(QueuedJob::keepalive);
        q.shared.clear();
        q.preload_lru.clear();
        q.scanning = false;
        q.scanned_links.clear();
        q.preload_bytes = 0;
        self.state.ready.notify_all();
        drop(q);
        for (_, (_, token)) in pending { token.cancel(); }
        drop((transfers, bodies));
    }
}

/// True for bytes that read as SVG markup rather than a bitmap.
fn is_svg(bytes: &[u8], content_type: Option<&str>) -> bool {
    if content_type.is_some_and(|t| t.to_ascii_lowercase().contains("image/svg")) {
        return true;
    }
    let text = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let head = &text[..text.len().min(1024)];
    head.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<')
        && head.windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg"))
}

/// A `data:` URL picture up to this many bytes decodes on the caller's thread when asked for,
/// so a document reads its size at once; a larger one goes through the workers like any URL.
pub(crate) const SYNC_DATA_PICTURE_BYTES: usize = 2 * 1024 * 1024;

/// Decodes a small `data:` URL picture on the caller's thread: `None` when `url` is not a
/// `data:` URL or is too large to decode inline.
pub(crate) fn decode_data_picture(url: &Url, max_dim: u32) -> Option<Result<DecodedPayload, String>> {
    if url.scheme() != "data" || url.as_str().len() > SYNC_DATA_PICTURE_BYTES * 4 / 3 + 1024 {
        return None;
    }
    let (bytes, mime) = match parse_data_url_whatwg(&url.as_str(), SYNC_DATA_PICTURE_BYTES) {
        Ok(parsed) => parsed,
        Err(err) => return Some(Err(err)),
    };
    Some(decode_picture(bytes, Some(&mime), url.fragment(), max_dim))
}

pub(crate) fn decode_picture(bytes: Vec<u8>, content_type: Option<&str>, fragment: Option<&str>, max_dim: u32) -> Result<DecodedPayload, String> {
    if is_svg(&bytes, content_type) {
        let mut source = charset::decode_text(&bytes, content_type);
        if let Some(patched) = crate::svg_embed_props::apply_svg_view_fragment(&source, fragment) {
            source = patched;
        }
        let (width, height, intrinsic) = measure_svg_with_intrinsic(&source)?;
        return Ok(DecodedPayload::Svg { width, height, intrinsic, source });
    }
    let png = bytes.starts_with(b"\x89PNG\r\n\x1a\n");
    let deep = png && bytes.get(24) == Some(&16);
    let color = if png { crate::canvas2d::png_color(&bytes) } else { None };
    let frame = decode_bounded_frame(&bytes, max_dim, &IMAGE_LIMITS, !png || deep || color.is_some())
        .map_err(|err| err.to_string())?;
    // A wide destination needs original samples. Never relabel sRGB pixels.
    let samples = match frame.samples {
        Some(SourceSamples::Rgba16(values)) => PictureSamples { rgba16: Some(values), color, deep },
        Some(SourceSamples::Cmyk(picture)) => PictureSamples { color: Some(PictureColor::from_cmyk(picture)), ..Default::default() },
        None => PictureSamples::default(),
    };
    let exif_orientation = if makepad_image_decode::is_animated_image(&bytes) { 1 }
        else { makepad_image_decode::extract_exif_orientation(&bytes) };
    let intrinsic = (frame.intrinsic.0 as u32, frame.intrinsic.1 as u32);
    let (width, height) = (frame.image.width as u32, frame.image.height as u32);
    let rgba = frame.image.into_first_frame();
    Ok(DecodedPayload::ImageRgba { width, height, intrinsic, encoded: bytes, rgba, samples, exif_orientation, opaque: false })
}

/// The natural size of a renderable inline `<svg>` document. Empty or `<defs>`-only
/// `<svg>` elements without dimensions (such as hidden iconset spritesheets) are skipped
/// rather than uploaded as unusable pictures; their `<defs>` stay in `svg_sources` for `DOC_DEFS`.
pub(crate) fn measure_inline_svg(source: &str) -> Result<(f32, f32), String> {
    if !source.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg")) {
        return Err("not an SVG document".to_string());
    }
    let doc = parse_svg_with(source, &SvgParseOptions::web()).map_err(|_| "not an SVG document".to_string())?;
    if doc.nodes.is_empty()
        && doc.root.is_empty()
        && doc.viewbox.is_none()
        && doc.width_len.is_none()
        && doc.height_len.is_none()
    {
        return Err("SVG document has no content and no size".to_string());
    }
    let (lw, lh) = doc.logical_size();
    if !(lw.is_finite() && lh.is_finite() && lw > 0.0 && lh > 0.0) {
        return Err("the SVG document has no usable size".to_string());
    }
    let intr = crate::svg_embed_props::svg_intrinsic_from_doc(&doc);
    let viewbox = doc.viewbox.map_or(makepad_web_types::Size::ZERO, |v| makepad_web_types::Size::new(v.width, v.height));
    let size = intr.natural().legacy_size(viewbox);
    if !size.width.is_finite() || !size.height.is_finite() {
        return Err("the SVG document has no usable size".to_string());
    }
    Ok((size.width, size.height))
}

pub(crate) fn measure_svg_with_intrinsic(source: &str) -> Result<(f32, f32, crate::svg_embed::SvgIntrinsic), String> {
    if !source.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg")) {
        return Err("not an SVG document".to_string());
    }
    let doc = parse_svg_with(source, &SvgParseOptions::web()).map_err(|_| "not an SVG document".to_string())?;
    let intr = crate::svg_embed_props::svg_intrinsic_from_doc(&doc);
    let viewbox = doc.viewbox.map_or(makepad_web_types::Size::ZERO, |v| makepad_web_types::Size::new(v.width, v.height));
    let size = intr.natural().legacy_size(viewbox);
    if !size.width.is_finite() || !size.height.is_finite() {
        return Err("the SVG document has no usable size".to_string());
    }
    Ok((size.width, size.height, intr))
}

/// Percent-escapes as bytes; `None` when the result is not a file name.
fn decode_path(path: &str) -> Option<String> {
    let input = path.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let escape = input
            .get(i + 1..i + 3)
            .filter(|_| input[i] == b'%')
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match escape {
            // An escaped separator is part of no file name.
            Some(b'/') | Some(0) => return None,
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(input[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn file_path(url: &Url) -> Result<PathBuf, String> {
    if url.host().is_some_and(|host| !host.to_string().is_empty()) {
        return Err("only local files can be opened".to_string());
    }
    let path = decode_path(url.path()).ok_or("not a file path")?;
    // `/C:/dir` names `C:/dir`.
    #[cfg(windows)]
    let path = match path.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => path[1..].to_string(),
        _ => path,
    };
    Ok(PathBuf::from(path))
}

fn read_file(url: &Url, limit: usize) -> Result<(Vec<u8>, Option<String>), String> {
    let path = file_path(url)?;
    let meta = std::fs::metadata(&path).map_err(|err| err.to_string())?;
    // A pipe or a device could hold the worker for ever.
    if !meta.is_file() {
        return Err("not a regular file".to_string());
    }
    let file = std::fs::File::open(&path).map_err(|err| err.to_string())?;
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1)).read_to_end(&mut bytes).map_err(|err| err.to_string())?;
    if bytes.len() > limit {
        return Err("the file is too large".to_string());
    }
    let extension = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let content_type = match extension.as_deref() {
        Some("html" | "htm") => Some("text/html"),
        Some("xhtml") => Some("application/xhtml+xml"),
        Some("js" | "mjs") => Some("text/javascript"),
        Some("json") => Some("application/json"),
        Some("css") => Some("text/css"),
        Some("txt" | "md" | "rs" | "toml" | "log") => Some("text/plain"),
        Some("svg") => Some("image/svg+xml"),
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("woff2") => Some("font/woff2"),
        Some("woff") => Some("font/woff"),
        Some("ttf") => Some("font/ttf"),
        Some("otf") => Some("font/otf"),
        Some("webp") => Some("image/webp"),
        _ => None,
    };
    Ok((bytes, content_type.map(str::to_string)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::io::{BufRead, BufReader, Write};
    use crate::{site_wire::codec, SiteEvent};

    #[test]
    fn threads_start_with_the_first_load_that_needs_the_network() {
        let url = Url::parse("https://a.test/").unwrap();
        let mut mock = makepad_web_net::MockTransport::default();
        mock.insert("GET", &url, makepad_web_net::RawHttpResponse::new(200, b"<p>net".to_vec()));
        let config = RuntimeConfig { fetch_workers: 2, ..Default::default() };
        let mut page = crate::PageSession::with_transport(makepad_web_types::Size::new(100., 100.), config, mock);
        let mut show = |url: &str| {
            let m = &mut makepad_web_types::FixedTextMeasurer;
            page.handle_command(makepad_web_types::PageCommand::Navigate { url: url.into() }, m);
            page.poll_until_idle(m, Duration::from_secs(5));
            let dom = page.dom();
            let threads = page.worker.state.queue.lock().unwrap().workers;
            (dom.document_element(page.host.page.doc).map_or(String::new(), |root| dom.text_content(root)), threads)
        };
        assert_eq!(show("about:blank"), (String::new(), 0));
        assert_eq!(show("data:text/html,<p>inline"), ("inline".into(), 0));
        assert_eq!(show("https://a.test/"), ("net".into(), 2));
        assert_eq!(show("about:blank"), (String::new(), 2));
    }

    #[test]
    fn a_burst_grows_the_pool_and_a_trickle_of_work_does_not_keep_it_grown() {
        /// Answers `/held` once the gate opens, and counts those that wait there.
        struct Gate(Arc<(Mutex<(usize, bool)>, Condvar)>);
        impl NetTransport for Gate {
            fn round_trip(&self, req: &makepad_web_net::RawHttpRequest, _: &NetLimits)
                -> Result<makepad_web_net::RawHttpResponse, makepad_web_net::NetError> {
                if req.url.path() == "/held" {
                    let mut gate = self.0.0.lock().unwrap();
                    gate.0 += 1;
                    self.0.1.notify_all();
                    while !gate.1 { gate = self.0.1.wait(gate).unwrap(); }
                }
                let mut reply = makepad_web_net::RawHttpResponse::new(200, req.url.query().unwrap_or("").as_bytes().to_vec());
                reply.headers.push(("Cache-Control".into(), "no-store".into()));
                Ok(reply)
            }
        }
        const BURST: u64 = 20;
        let gate = Arc::new((Mutex::new((0, false)), Condvar::new()));
        let config = RuntimeConfig { fetch_workers: 2, ..Default::default() };
        let pool = FetchPool::spawn_with_transport(Gate(gate.clone()), &config, NetLimits::default());
        let window = Duration::from_millis(40);
        pool.state.queue.lock().unwrap().burst.window = window;
        let workers = || pool.state.queue.lock().unwrap().workers;
        let (send, done) = channel();
        let load = |id: u64, path: &str| {
            let url = Url::parse(&format!("https://a.test/{path}?{id}")).unwrap();
            let job = FetchJob {
                nav_id: NavId(1), fetch_id: FetchId(id), kind: ResourceKind::Xhr { id, upload_listeners: false }, origin: Some(url.origin()), url,
                allow_file: false, method: "GET".into(), headers: vec![], body: vec![],
                mode: RequestMode::Cors, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
            };
            let meta = pool.document_metadata(&job);
            pool.submit_with_meta(job, meta, Some(send.clone()), None).unwrap();
        };
        let answer = || {
            let done = done.recv_timeout(Duration::from_secs(5)).expect("no job is lost");
            let Ok(DecodedPayload::Bytes { bytes, .. }) = done.result else { panic!("a load failed") };
            assert_eq!(bytes, done.fetch_id.0.to_string().into_bytes());
            done.fetch_id.0
        };
        for round in 0..2 {
            for id in 1..=BURST { load(round * 1000 + id, "held"); }
            let mut held = gate.0.lock().unwrap();
            while held.0 < BURST as usize {
                let (next, timeout) = gate.1.wait_timeout(held, Duration::from_secs(5)).unwrap();
                assert!(!timeout.timed_out(), "every request of the burst runs at once");
                held = next;
            }
            assert!(workers() >= BURST as usize);
            // Busy workers stay, however long they are.
            drop(gate.1.wait_timeout_while(held, window * 3, |_| true).unwrap());
            assert!(workers() >= BURST as usize);
            *gate.0.lock().unwrap() = (0, true);
            gate.1.notify_all();
            let mut ids: Vec<_> = (0..BURST).map(|_| answer()).collect();
            ids.sort();
            assert!(ids.into_iter().eq((1..=BURST).map(|id| round * 1000 + id)));
            // Loads keep coming, one at a time.
            let (deadline, mut id) = (Instant::now() + Duration::from_secs(5), round * 1000 + BURST);
            while workers() > 2 {
                assert!(Instant::now() < deadline, "{} workers are left", workers());
                id += 1;
                load(id, "quick");
                assert_eq!(answer(), id);
                std::thread::sleep(Duration::from_millis(2));
            }
            std::thread::sleep(window * 3);
            assert_eq!(workers(), 2, "the pool's own workers stay");
            gate.0.lock().unwrap().1 = false;
        }

        // The pool shrinks while its own workers are busy: one more stays for what is due later.
        gate.0.lock().unwrap().0 = 0;
        for id in 1..=2 { load(id, "held"); }
        let mut held = gate.0.lock().unwrap();
        while held.0 < 2 { held = gate.1.wait_timeout(held, Duration::from_secs(5)).unwrap().0; }
        drop(held);
        let url = Url::parse("https://a.test/later").unwrap();
        let job = FetchJob {
            nav_id: NavId(1), fetch_id: FetchId(3), kind: ResourceKind::Xhr { id: 3, upload_listeners: false }, origin: Some(url.origin()), url,
            allow_file: false, method: "GET".into(), headers: vec![], body: vec![],
            mode: RequestMode::Cors, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
        };
        let later = DeferredRequest::new(LastingRequest { redirects: None, meta: pool.document_metadata(&job), job });
        {
            let mut q = pool.state.queue.lock().unwrap();
            q.timed.push((Instant::now() + window * 6, later.clone()));
            while q.workers < 5 { pool.start_thread(&mut q).unwrap(); }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !later.sent() {
            assert!(Instant::now() < deadline, "no worker waits for the request");
            assert!(workers() >= 3);
            std::thread::sleep(Duration::from_millis(2));
        }
        while workers() > 2 {
            assert!(Instant::now() < deadline, "the last waiter ends once nothing is due");
            std::thread::sleep(Duration::from_millis(2));
        }
        gate.0.lock().unwrap().1 = true;
        gate.1.notify_all();
        let mut ids = [answer(), answer()];
        ids.sort();
        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn body_transfer_stays_runnable_after_checking_for_response_heads() {
        let config = RuntimeConfig { fetch_workers: 1, ..Default::default() };
        let page = crate::PageSession::with_transport(
            makepad_web_types::Size::new(100., 100.), config, makepad_web_net::MockTransport::default(),
        );
        let before = page.next_wakeup();
        assert_ne!(before, Some(Duration::ZERO));
        let (writer, _body) = makepad_web_net::IncomingBody::pipe(1024, CancelToken::new()).unwrap();
        let transfer = Transfer::Written { id: FetchId(1), writer, result: Ok(()) };
        assert!(page.worker.state.done.send(Answer::Body(transfer)).is_ok());
        assert!(page.worker.try_recv().is_none());
        assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
        assert_eq!(page.worker.take_transfers().len(), 1);
        assert_eq!(page.next_wakeup(), before);
    }

    #[test]
    fn frame_requests_take_the_page_top_level_site_until_the_pool_hosts_a_window() {
        let chip = Url::parse("https://accounts.example/chip").unwrap();
        let popup = Url::parse("https://accounts.example/popup").unwrap();
        let page = Url::parse("https://www.site-a.example/page").unwrap();
        let mut mock = makepad_web_net::MockTransport::default();
        let mut reply = makepad_web_net::RawHttpResponse::new(200, vec![]);
        reply.headers.push(("Cache-Control".into(), "no-store".into()));
        mock.insert("GET", &popup, reply.clone());
        reply.headers.push(("Set-Cookie".into(), "chip=1; Secure; Partitioned; SameSite=None; Path=/".into()));
        mock.insert("GET", &chip, reply);
        let jar = Arc::new(SharedCookieJar::in_memory());
        let config = RuntimeConfig { fetch_workers: 1, shared_cookies: Some(jar.clone()), ..Default::default() };
        let pool = FetchPool::spawn_with_transport(mock, &config, NetLimits::default());
        pool.set_document_context(Some(page.clone()), ReferrerPolicy::default(), CrossOriginEmbedderPolicy::UnsafeNone);
        // An `XMLHttpRequest` of a cross-site frame of the page, to the frame's own origin.
        let xhr = |id| FetchJob {
            nav_id: NavId(1), fetch_id: FetchId(id), kind: ResourceKind::Xhr { id, upload_listeners: false }, url: chip.clone(),
            origin: Some(chip.origin()), allow_file: false, method: "GET".into(), headers: vec![], body: vec![],
            mode: RequestMode::Cors, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
        };
        let (send, done) = channel();
        let loaded = |id| {
            let job = xhr(id);
            let meta = pool.document_metadata(&job);
            pool.submit_with_meta(job, meta, Some(send.clone()), None).unwrap();
            assert!(done.recv_timeout(Duration::from_secs(5)).unwrap().result.is_ok());
            let mut keys: Vec<_> = jar.lock().unwrap().cookies_for_host("accounts.example").into_iter().filter_map(|c| c.partition_key).collect();
            keys.sort();
            keys
        };
        assert_eq!(loaded(1), ["https://site-a.example"]);
        // A popup the page hosts is a top-level browsing context of its own, and the pool cannot
        // tell its requests from the page's frames': each goes by its own document.
        let window = NavFetchJob { origin: Some(page.origin()), ..NavFetchJob::browser(popup) };
        pool.submit_frame_nav(window, 9, 1, false, RequestDestination::Document).unwrap();
        assert_eq!(loaded(2), ["https://accounts.example", "https://site-a.example"]);
    }

    #[test]
    fn unused_preloads_evict_the_oldest_answer_and_release_its_budget() {
        let mut pool = PoolQueue::default();
        let key = |n: usize| SharedKey { url: format!("https://example.test/{n}"), origin: None, top_level: None, destination: 0, mode: 0, credentials: 0, referrer: None, policy: 0, embedder: 0 };
        let kind = ResourceKind::JsFetch { fetch_id: FetchId(1), stream_body: false, cache: CacheMode::Default };
        for i in 0..=DEFAULT_CACHE_MAX_ENTRIES {
            let answer = DecodedPayload::Bytes {
                bytes: vec![0; 128], headers: vec![], content_type: None, final_url: Url::parse(&key(i).url).unwrap(),
                status: 200, status_text: None, redirected: false, manual_redirect: false, same_origin_chain: true,
            };
            pool.keep_preload(key(i), Arc::new(Preloaded { answer: Ok(answer), telemetry: Box::new(FetchTelemetry::begin("GET", kind)) }), 0, false);
        }
        assert!(!pool.shared.contains_key(&key(0)));
        assert_eq!(pool.preload_lru.len(), DEFAULT_CACHE_MAX_ENTRIES);
        assert_eq!(pool.preload_bytes, pool.shared.iter().map(|(k, v)| match v {
            Shared::Preloaded { data, .. } => data.size(k),
            _ => panic!("expected an unused answer"),
        }).sum::<usize>());

        let data = match &pool.shared[&key(1)] {
            Shared::Preloaded { data, .. } => data.clone(),
            _ => unreachable!(),
        };
        // One in-flight batch crosses the limit. No element whose
        // response was already fetched should be forced to request it twice.
        let first = DEFAULT_CACHE_MAX_ENTRIES + 1;
        for i in first..=first + DEFAULT_CACHE_MAX_ENTRIES {
            pool.keep_preload(key(i), data.clone(), 1, false);
        }
        assert!(pool.preload_full());
        assert_eq!(pool.preload_lru.len(), DEFAULT_CACHE_MAX_ENTRIES + 1);
        assert!(pool.shared.contains_key(&key(first)));
        assert!(!pool.shared.contains_key(&key(1)));
    }

    #[test]
    fn download_headers_precede_body_and_truncation_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/report", listener.local_addr().unwrap())).unwrap();
        let (send, events) = std::sync::mpsc::sync_channel(1);
        let config = RuntimeConfig {
            download_sink: Some(Arc::new(move |event, _| send.send(event).is_ok())),
            fetch_workers: 1, ..Default::default()
        };
        let pool = FetchPool::spawn_socket(&config, NetLimits { max_body_bytes: 8, ..Default::default() });
        let mut job = NavFetchJob::browser(url.clone());
        job.referrer = Some(Url::parse(&format!("{}/page", url.origin())).unwrap());
        pool.submit_navigation_with_hint(job, Some("saved.txt".into()), CacheMode::Default).unwrap();
        let (mut socket, _) = listener.accept().unwrap();
        let timeout = Duration::from_secs(1);
        socket.set_read_timeout(Some(timeout)).unwrap();
        for line in BufReader::new(&socket).lines() { if line.unwrap().is_empty() { break; } }
        let length = DOWNLOAD_CHUNK_BYTES * 2 + 1;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {length}\r\n\r\n").unwrap();
        let next = || {
            let event = events.recv_timeout(timeout).expect("worker event");
            let packet = SiteEvent::Runtime { tab_id: 7, event: event.clone() };
            let encoded = codec::encode_event(&packet).unwrap();
            let SiteEvent::Runtime { event: decoded, tab_id: 7 } = codec::decode_event(&encoded).unwrap() else { panic!("wrong wire event") };
            assert_eq!(decoded, event);
            event
        };
        let RuntimeEvent::DownloadStarted { id, filename, total_bytes, referrer, .. } = next() else { panic!("missing start") };
        assert_eq!(filename, "saved.txt");
        assert_eq!(referrer, Some(format!("{}/page", url.origin())));
        assert_eq!(total_bytes, Some(length as u64));
        socket.write_all(&vec![42; length - 1]).unwrap();
        drop(socket);
        let mut count = 0;
        loop {
            match next() {
                RuntimeEvent::DownloadChunk { id: current, bytes } => {
                    assert_eq!(current, id);
                    assert!((1..=DOWNLOAD_CHUNK_BYTES).contains(&bytes.len()));
                    assert!(bytes.iter().all(|&b| b == 42));
                    count += bytes.len();
                }
                RuntimeEvent::DownloadFailed { id: current, .. } if current == id => break,
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(count, length - 1);
        let oversized = SiteEvent::Runtime {
            tab_id: 7, event: RuntimeEvent::DownloadChunk { id, bytes: vec![0; DOWNLOAD_CHUNK_BYTES + 1] },
        };
        assert!(codec::decode_event(&codec::encode_event(&oversized).unwrap()).is_err());
    }
}
