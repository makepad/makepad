#![forbid(unsafe_code)]
//! Concurrent navigation and subresource fetching. Only workers perform I/O or image decoding.
use crate::data_url::parse_data_url_whatwg;
use crate::{charset, RuntimeConfig};
use makepad_image_decode::{decode_with, Limits};
use makepad_svg::{parse_svg_with, SvgParseOptions};
use makepad_web_net::{
    CredentialsMode, FetchMetadata, FetchRequest, NetError, NetLimits, NetTransport, Origin,
    RedirectMode, ReferrerPolicy, RequestDestination, RequestMode, SharedCookieJar, SharedFetchClient, ProfiledSocketTransport, Url,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::cell::Cell;
#[path = "url_fetch_meta.rs"]
pub(crate) mod url_fetch_meta;
use url_fetch_meta::IntegrityCheck;
pub(crate) use url_fetch_meta::{ResourceFetchOverride, ResourceOverrideKey};
use std::io::Read;
use std::path::{Path, PathBuf};
use crate::devtools_net::FetchTelemetry;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub(crate) const IMAGE_LIMITS: Limits =
    Limits { max_dimension: 8192, max_decoded_bytes: 64 * 1024 * 1024, max_frames: 512 };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NavId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FetchId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    Document,
    Stylesheet { slot: usize, depth: u8 },
    Font { face_id: u64 },
    Image { key: u64 },
    Script { script_id: u64 },
    Module { url_id: u64, blocks_load: bool },
    FrameDoc { iframe_id: u64, load_id: u64 },
    FrameScript { iframe_id: u64, load_id: u64, script_id: u64 },
    /// A style sheet (or `@import`) of an iframe's document, for sheet `slot` of that frame.
    FrameStylesheet { iframe_id: u64, load_id: u64, slot: usize, depth: u8 },
    JsFetch { fetch_id: FetchId },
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
    pub headers: Vec<(String, String)>,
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
    pub headers: Vec<(String, String)>,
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
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub mode: RequestMode,
}

/// What subresource requests of the shown document carry as their referrer.
#[derive(Default)]
struct DocumentFetchContext {
    url: Option<Url>,
    referrer_policy: ReferrerPolicy,
}

struct QueuedJob {
    job: FetchJob,
    meta: FetchMetadata,
    reply: Option<Sender<FetchCompleted>>,
    basic_auth: Option<String>,
    /// Integrity metadata the response bytes must match before they are decoded.
    integrity: Option<IntegrityCheck>,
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
        ResourceKind::JsFetch { .. } | ResourceKind::Xhr { .. } | ResourceKind::Media { .. } => RequestDestination::Empty,
    }
}

pub enum DecodedPayload {
    Font { sfnt_bytes: Vec<u8> },
    Bytes {
        bytes: Vec<u8>, headers: Vec<(String, String)>, content_type: Option<String>,
        final_url: Url, status: u16, redirected: bool, manual_redirect: bool, same_origin_chain: bool,
    },
    /// Upright pixels, and the EXIF orientation (1-8) they were turned from.
    ImageRgba { width: u32, height: u32, rgba: Vec<u8>, exif_orientation: u8, opaque: bool },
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
}

/// What a worker notes about a request for DevTools: `keep_source` keeps a script's whole text.
struct Seen<'a> { telemetry: &'a mut FetchTelemetry, keep_source: bool }

trait FetchExecutor: Send + Sync {
    fn execute(&self, job: FetchJob, meta: FetchMetadata, config: &RuntimeConfig, basic_auth: Option<String>,
        seen: Option<Seen<'_>>, integrity: Option<&IntegrityCheck>) -> Result<DecodedPayload, String>;
    fn cookie_header_for_ws(&self, url: &Url, origin: &Origin) -> String;
    fn set_cookie_from_ws(&self, url: &Url, origin: &Origin, field: &str) -> bool;
    fn register_blob(&self, origin: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError>;
    fn revoke_blob(&self, origin: &Origin, url: &Url) -> bool;
    fn cookie_header_for_js(&self, url: &Url) -> String;
    fn set_cookie_from_js(&self, url: &Url, field: &str) -> bool;
}

/// Parse one inclusive byte range in a blob's representation. Decimal values
/// exceeding usize still compare correctly against the in-memory blob size.
fn blob_range(value:&str,size:usize)->Option<std::ops::Range<usize>> {
    let (unit,spec)=value.split_once('=')?;
    if !unit.trim_matches([' ','\t']).eq_ignore_ascii_case("bytes") || size==0 {return None;}
    let (first,last)=spec.split_once('-')?;
    let first=first.trim_matches([' ','\t']);let last=last.trim_matches([' ','\t']);
    let number=|s:&str| (!s.is_empty() && s.bytes().all(|b|b.is_ascii_digit())).then(||s.parse::<usize>().unwrap_or(usize::MAX));
    let (start,end)=if first.is_empty(){(size.saturating_sub(number(last)?),size)}
        else{(number(first)?,if last.is_empty(){size}else{number(last)?.saturating_add(1).min(size)})};
    (start<end).then_some(start..end)
}

impl<T: NetTransport> FetchExecutor for SharedFetchClient<T> {
    fn execute(&self, job: FetchJob, meta: FetchMetadata, config: &RuntimeConfig, basic_auth: Option<String>,
        mut seen: Option<Seen<'_>>, integrity: Option<&IntegrityCheck>) -> Result<DecodedPayload, String> {
        let (kind, mode) = (job.kind, job.mode);
        let orig_fragment = job.url.fragment().map(str::to_owned);
        let mut local = true;
        let (bytes, headers, content_type, final_url, status, redirected, manual_redirect, same_origin_chain) = if job.url.scheme() == "file" {
            if !(config.allow_file_urls && job.allow_file) {
                return Err("access to local files is not allowed".into());
            }
            let limit = if matches!(kind, ResourceKind::Font { .. }) {
                self.limits.max_body_bytes.min(config.max_font_bytes)
            } else { self.limits.max_body_bytes };
            let (bytes, mime) = read_file(&job.url, limit)?;
            let headers = mime.iter().map(|m| ("Content-Type".into(), m.clone())).collect();
            (bytes, headers, mime, job.url, 200, false, false, true)
        } else if job.url.scheme() == "data" {
            let (mut bytes, mime) = parse_data_url_whatwg(&job.url.as_str(), self.limits.max_body_bytes)?;
            if job.method == "HEAD" { bytes.clear(); }
            let headers = vec![("Content-Type".into(), mime.clone())];
            (bytes, headers, Some(mime), job.url, 200, false, false, true)
        } else if let Some(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, redirected, manual_redirect, same_origin_chain })
            = crate::sw_registry::intercept_job(&job, &meta, config)? {
            (bytes, headers, content_type, final_url, status, redirected, manual_redirect, same_origin_chain)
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
            let retry = basic_auth.filter(|_| request.origin.as_ref().is_some_and(|o| o.same_origin(&request.url.origin()))
                && !request.headers.iter().any(|(k,_)| k.eq_ignore_ascii_case("authorization")))
                .map(|auth| (request.clone(), meta.clone(), auth));
            local = false;
            // The wire's side of the last attempt: timing, the headers sent and those received.
            let mut wire = None;
            let mut fetch = |request: FetchRequest, meta| {
                if matches!(kind, ResourceKind::Xhr { upload_listeners: true, .. }) && matches!(request.url.scheme(), "http" | "https") {
                    crate::xhr_js::upload::fetch(self, request, meta)
                } else {
                    self.fetch_with_meta_detailed(request, meta).map(|detail| {
                        wire = Some((detail.timing, detail.request_headers, detail.raw_response_headers, detail.redirect_count));
                        detail.response
                    })
                }.map_err(|e| e.to_string())
            };
            let mut response = fetch(request, meta)?;
            if let Some((mut request, meta, auth)) = retry {
                if response.status == 401 && !response.redirected && response.headers.iter().any(|(k,v)|
                    k.eq_ignore_ascii_case("www-authenticate") && v.split_ascii_whitespace().next().is_some_and(|s| s.eq_ignore_ascii_case("basic"))) {
                    request.headers.push(("Authorization".into(), auth));
                    response = fetch(request, meta)?;
                }
            }
            if let Some(value)=range {
                let size=response.body.len();
                let range=blob_range(&value,size).ok_or("Unsatisfiable blob range")?;
                response.headers.retain(|(k,_)|!k.eq_ignore_ascii_case("content-length"));
                response.headers.push(("Content-Length".into(),range.len().to_string()));
                response.headers.push(("Content-Range".into(),format!("bytes {}-{}/{}",range.start,range.end-1,size)));
                response.body.copy_within(range.clone(),0);
                response.body.truncate(range.len());
                response.status=206;
            }
            if let (Some(seen), Some((timing, sent, received, redirects))) = (seen.as_mut(), wire) {
                let t = &mut *seen.telemetry;
                (t.timing, t.request_headers, t.response_headers, t.redirect_count) = (timing, sent, received, redirects);
            }
            let mime = response.content_type().map(str::to_owned);
            let same_origin_chain = response.is_same_origin_chain();
            (response.body, response.headers, mime, response.url, response.status, response.redirected, response.manual_redirect, same_origin_chain)
        };
        if let Some(seen) = seen.as_mut() {
            let script = matches!(kind, ResourceKind::Script { .. } | ResourceKind::Module { .. } | ResourceKind::FrameScript { .. });
            seen.telemetry.answer(status, &headers, content_type.as_deref(), &bytes, local, seen.keep_source && script);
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
        } else if matches!(kind, ResourceKind::Image { .. }) {
            let frag = final_url.fragment().or(orig_fragment.as_deref());
            let mut picture = decode_picture(bytes, content_type.as_deref(), frag)?;
            if let DecodedPayload::ImageRgba { opaque, .. } = &mut picture {
                *opaque = !same_origin_chain && mode == RequestMode::NoCors;
            }
            Ok(picture)
        } else {
            Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, redirected, manual_redirect, same_origin_chain })
        }
    }

    fn cookie_header_for_ws(&self, url: &Url, origin: &Origin) -> String {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner()).cookie_header_for_request(url, origin)
    }
    fn set_cookie_from_ws(&self, url: &Url, origin: &Origin, field: &str) -> bool {
        let mut jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        let stored = jar.set_cookie_from_response(url, origin, field);
        drop(jar);
        let _ = self.cookies.flush_if_dirty();
        stored
    }
    fn register_blob(&self, origin: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError> {
        self.blobs.lock().unwrap_or_else(|e| e.into_inner()).register(origin, mime, data)
    }
    fn revoke_blob(&self, origin: &Origin, url: &Url) -> bool {
        self.blobs.lock().unwrap_or_else(|e| e.into_inner()).revoke(origin, url)
    }
    fn cookie_header_for_js(&self, url: &Url) -> String {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner()).cookie_header_for_js(url)
    }

    fn set_cookie_from_js(&self, url: &Url, field: &str) -> bool {
        let mut jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        let stored = jar.set_cookie_from_js(url, field);
        drop(jar);
        let _ = self.cookies.flush_if_dirty();
        stored
    }
}

#[derive(Default)]
struct PoolQueue {
    nav_queue: VecDeque<QueuedJob>,
    sub_queue: VecDeque<QueuedJob>,
    /// Beacons outlive navigations: `cancel_before` never purges them.
    beacon_queue: VecDeque<BeaconJob>,
    min_nav_id: u64,
    outstanding: HashSet<FetchId>,
    cancelled_fetches: HashSet<FetchId>,
    busy_pool_workers: usize,
    overflow_workers: usize,
    shutdown: bool,
}

struct PoolState {
    queue: Mutex<PoolQueue>,
    ready: Condvar,
    client: Arc<dyn FetchExecutor>,
    config: RuntimeConfig,
    done: Sender<FetchCompleted>,
    doc_ctx: Mutex<DocumentFetchContext>,
    /// What CSS request URL modifiers change about loads the page is about to queue.
    /// Each load's in queue order: one per load queued under that key.
    overrides: Mutex<HashMap<ResourceOverrideKey, VecDeque<ResourceFetchOverride>>>,
    /// The Sources panel was opened: workers keep the whole text of the scripts they fetch.
    keep_sources: AtomicBool,
}

impl PoolState {
    fn process(&self, queued: QueuedJob, overflow: bool) {
        let QueuedJob { job, meta, reply, basic_auth, integrity } = queued;
        let FetchJob { nav_id, fetch_id, kind, ref url, .. } = job;
        let stale = |q: &PoolQueue| q.shutdown || nav_id.0 < q.min_nav_id || q.cancelled_fetches.contains(&fetch_id);
        let publish = if stale(&self.queue.lock().unwrap()) {
            None
        } else {
            let requested_url = url.clone();
            let mut telemetry = Box::new(FetchTelemetry::begin(&job.method));
            let seen = Seen { telemetry: &mut telemetry, keep_source: self.keep_sources.load(Ordering::Relaxed) };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.client.execute(job, meta, &self.config, basic_auth, Some(seen), integrity.as_ref())
            })).unwrap_or_else(|_| Err("the resource could not be read".into()));
            if let Ok(payload) = &result { telemetry.decoded(payload); }
            telemetry.finished = std::time::Instant::now();
            Some(FetchCompleted { nav_id, fetch_id, kind, requested_url, result, telemetry: Some(telemetry) })
        };

        let mut q = self.queue.lock().unwrap();
        let wake = publish.filter(|_| !stale(&q)).is_some_and(|done| {
            if let Some(tx) = reply { let _ = tx.send(done); false } else { self.done.send(done).is_ok() }
        });
        q.outstanding.remove(&fetch_id);
        q.cancelled_fetches.remove(&fetch_id);
        if overflow { q.overflow_workers -= 1; } else { q.busy_pool_workers -= 1; }
        self.ready.notify_one();
        drop(q);
        if wake {
            if let Some(wake) = &self.config.wake { wake(); }
        }
    }

    /// Sends a beacon and drops its answer; nothing waits for it.
    fn send_beacon(&self, beacon: BeaconJob) {
        let BeaconJob { url, origin, referrer, referrer_policy, headers, body, mode } = beacon;
        let diag_url = makepad_web_net::diag::diag_enabled().then(|| url.clone());
        let job = FetchJob {
            nav_id: NavId(0), fetch_id: FetchId(0), kind: ResourceKind::JsFetch { fetch_id: FetchId(0) },
            url, origin: Some(origin), allow_file: false, method: "POST".into(), headers, body, mode,
            credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
        };
        let meta = FetchMetadata { destination: RequestDestination::Empty, referrer, referrer_policy, user_activated: false };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.client.execute(job, meta, &self.config, None, None, None)));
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

    fn work(&self) {
        loop {
            let mut q = self.queue.lock().unwrap();
            let job = loop {
                if q.shutdown { return; }
                if let Some(job) = q.nav_queue.pop_front() { break Ok(job); }
                if let Some(beacon) = q.beacon_queue.pop_front() { break Err(beacon); }
                if q.busy_pool_workers + q.overflow_workers < self.config.max_inflight_fetches {
                    if let Some(job) = q.sub_queue.pop_front() { break Ok(job); }
                }
                q = self.ready.wait(q).unwrap();
            };
            q.busy_pool_workers += 1;
            drop(q);
            match job {
                Ok(job) => self.process(job, false),
                Err(beacon) => self.send_beacon(beacon),
            }
        }
    }
}

pub struct FetchPool {
    state: Arc<PoolState>,
    rx: Receiver<FetchCompleted>,
    pool_size: usize,
    next_handle: Cell<u64>,
}

pub type FetchWorkerHandle = FetchPool;

impl FetchPool {
    pub fn spawn_socket(config: &RuntimeConfig, limits: NetLimits) -> Self {
        Self::spawn_with_transport(ProfiledSocketTransport(config.wire_profile.h2_profile()), config, limits)
    }

    pub fn spawn_with_transport<T: NetTransport + 'static>(transport: T, config: &RuntimeConfig, limits: NetLimits) -> Self {
        let cookies = config.shared_cookies.clone().unwrap_or_else(|| Arc::new(SharedCookieJar::in_memory()));
        let profile = config.client_profile();
        let client = Arc::new(SharedFetchClient::with_cookies_and_profile(transport, limits, cookies, profile));
        Self::spawn_with_client(client, config)
    }

    fn spawn_with_client(client: Arc<dyn FetchExecutor>, config: &RuntimeConfig) -> Self {
        let (done, rx) = channel();
        let state = Arc::new(PoolState {
            queue: Mutex::default(), ready: Condvar::new(), config: config.clone(), done, client,
            doc_ctx: Mutex::default(), overrides: Mutex::default(), keep_sources: AtomicBool::new(false),
        });
        let mut pool_size = 0;
        for i in 0..config.fetch_workers.clamp(1, 8) {
            let worker = state.clone();
            if std::thread::Builder::new().name(format!("web-fetch-{i}")).spawn(move || worker.work()).is_ok() {
                pool_size += 1;
            }
        }
        Self { state, rx, pool_size, next_handle: Cell::new(0) }
    }

    /// What a worker thread of this document fetches through: the same client and configuration.
    pub(crate) fn worker_client(&self) -> WorkerFetchClient {
        WorkerFetchClient { client: self.state.client.clone(), config: self.state.config.clone() }
    }

    /// From now on the workers keep the whole text of every script they fetch.
    pub(crate) fn keep_script_sources(&self) {
        self.state.keep_sources.store(true, Ordering::Relaxed);
    }

    pub(crate) fn handle(&self) -> u64 {
        let id = self.next_handle.get() + 1;
        self.next_handle.set(id);
        id
    }

    /// Queues a load for the shown document; its referrer is that document,
    /// read now, on the caller's thread.
    pub fn submit(&self, job: FetchJob) -> Result<(), String> {
        self.submit_with_reply(job, None, None)
    }

    pub(crate) fn submit_with_reply(&self, job: FetchJob, reply: Option<Sender<FetchCompleted>>, basic_auth: Option<String>) -> Result<(), String> {
        let ctx = self.state.doc_ctx.lock().unwrap();
        let initiated = job.kind != ResourceKind::Document || job.origin.is_some();
        let meta = FetchMetadata {
            destination: destination(job.kind),
            referrer: ctx.url.clone().filter(|_| initiated),
            referrer_policy: ctx.referrer_policy,
            user_activated: !initiated,
        };
        drop(ctx);
        self.submit_with_meta(job, meta, reply, basic_auth)
    }

    /// Queues `job`, first applying the request URL modifiers the page registered for it.
    pub(crate) fn submit_with_meta(&self, mut job: FetchJob, mut meta: FetchMetadata, reply: Option<Sender<FetchCompleted>>,
        basic_auth: Option<String>) -> Result<(), String> {
        let integrity = ResourceOverrideKey::of(job.kind, &job.url).and_then(|key| {
            let mut overrides = self.state.overrides.lock().unwrap();
            let queue = overrides.get_mut(&key)?;
            let next = queue.pop_front();
            if queue.is_empty() { overrides.remove(&key); }
            next
        }).and_then(|o| o.apply(&mut job, &mut meta));
        self.submit_queued(QueuedJob { job, meta, reply, basic_auth, integrity })
    }

    /// Registers what a CSS `url()`'s request modifiers change about the load `key` names,
    /// before that load is queued.
    pub(crate) fn set_override(&self, key: ResourceOverrideKey, value: ResourceFetchOverride) {
        if !value.is_empty() { self.state.overrides.lock().unwrap().entry(key).or_default().push_back(value); }
    }

    /// Queues a document load with the referrer and activation it was asked with.
    pub fn submit_navigation(&self, nav: NavFetchJob) -> Result<(), String> {
        self.submit_document_nav(nav, ResourceKind::Document)
    }

    pub(crate) fn submit_frame_nav(&self, nav: NavFetchJob, iframe_id: u64, load_id: u64) -> Result<(), String> {
        self.submit_document_nav(nav, ResourceKind::FrameDoc { iframe_id, load_id })
    }

    fn submit_document_nav(&self, nav: NavFetchJob, kind: ResourceKind) -> Result<(), String> {
        let meta = FetchMetadata {
            destination: destination(kind), referrer: nav.referrer,
            referrer_policy: nav.referrer_policy, user_activated: nav.user_activated,
        };
        let job = FetchJob {
            nav_id: nav.nav_id, fetch_id: nav.fetch_id, kind, url: nav.url,
            origin: nav.origin, allow_file: nav.allow_file, method: nav.method, headers: nav.headers,
            body: nav.body, mode: RequestMode::Navigate, credentials: CredentialsMode::Include, redirect: RedirectMode::Follow,
        };
        self.submit_queued(QueuedJob { job, meta, reply: None, basic_auth: None, integrity: None })
    }

    /// Queues a beacon; false when no worker can take it.
    pub fn submit_beacon(&self, job: BeaconJob) -> bool {
        let mut q = self.state.queue.lock().unwrap();
        if self.pool_size == 0 || q.shutdown || q.beacon_queue.len() >= MAX_QUEUED_BEACONS {
            return false;
        }
        q.beacon_queue.push_back(job);
        self.state.ready.notify_one();
        true
    }

    /// The document whose loads follow: its URL is their referrer.
    pub fn set_document_context(&self, url: Option<Url>, referrer_policy: ReferrerPolicy) {
        *self.state.doc_ctx.lock().unwrap() = DocumentFetchContext { url, referrer_policy };
    }
    pub fn set_document_url(&self, url: Url) {
        self.state.doc_ctx.lock().unwrap().url = Some(url);
    }
    pub fn set_referrer_policy(&self, referrer_policy: ReferrerPolicy) {
        self.state.doc_ctx.lock().unwrap().referrer_policy = referrer_policy;
    }

    fn submit_queued(&self, job: QueuedJob) -> Result<(), String> {
        let mut q = self.state.queue.lock().unwrap();
        let document = job.job.kind == ResourceKind::Document;
        if self.pool_size == 0 || q.shutdown || (!document && self.state.config.max_inflight_fetches == 0) {
            return Err("no fetch worker available".into());
        }
        let id = job.job.fetch_id;
        q.outstanding.insert(id);
        if document && q.busy_pool_workers >= self.pool_size && q.overflow_workers < 8 {
            q.overflow_workers += 1;
            let state = self.state.clone();
            drop(q);
            if let Err(e) = std::thread::Builder::new().name("web-fetch-nav".into()).spawn(move || state.process(job, true)) {
                let mut q = self.state.queue.lock().unwrap();
                q.overflow_workers -= 1;
                q.outstanding.remove(&id);
                return Err(e.to_string());
            }
        } else {
            if document { q.nav_queue.push_back(job); } else { q.sub_queue.push_back(job); }
            self.state.ready.notify_one();
        }
        Ok(())
    }

    pub fn cancel_before(&self, nav_id: NavId) {
        let mut q = self.state.queue.lock().unwrap();
        q.min_nav_id = q.min_nav_id.max(nav_id.0);
        // Registered overrides belong to the document being left.
        self.state.overrides.lock().unwrap().clear();
        let PoolQueue { nav_queue, sub_queue, outstanding, cancelled_fetches, min_nav_id, .. } = &mut *q;
        for queue in [nav_queue, sub_queue] {
            queue.retain(|QueuedJob { job, .. }| {
                if job.nav_id.0 >= *min_nav_id { return true; }
                outstanding.remove(&job.fetch_id);
                cancelled_fetches.remove(&job.fetch_id);
                false
            });
        }
        self.state.ready.notify_all();
    }

    pub fn cancel_fetch(&self, id: FetchId) {
        let mut q = self.state.queue.lock().unwrap();
        if q.outstanding.contains(&id) { q.cancelled_fetches.insert(id); }
    }

    pub fn try_recv(&self) -> Option<FetchCompleted> { self.rx.try_recv().ok() }
    pub fn recv_timeout(&self, timeout: Duration) -> Option<FetchCompleted> { self.rx.recv_timeout(timeout).ok() }
    pub(crate) fn cookie_header_for_ws(&self, url: &Url, origin: &Origin) -> String {
        self.state.client.cookie_header_for_ws(url, origin)
    }
    pub(crate) fn set_cookie_from_ws(&self, url: &Url, origin: &Origin, field: &str) -> bool {
        self.state.client.set_cookie_from_ws(url, origin, field)
    }
    pub(crate) fn register_blob(&self, origin: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError> {
        self.state.client.register_blob(origin, mime, data)
    }
    pub(crate) fn revoke_blob(&self, origin: &Origin, url: &Url) -> bool {
        self.state.client.revoke_blob(origin, url)
    }
    pub fn cookie_header_for_js(&self, url: &Url) -> String { self.state.client.cookie_header_for_js(url) }
    pub fn set_cookie_from_js(&self, url: &Url, field: &str) -> bool { self.state.client.set_cookie_from_js(url, field) }
}

/// A document's fetch client (cookies, blob URLs, transport, limits), shared by its workers' own pools.
#[derive(Clone)]
pub(crate) struct WorkerFetchClient {
    client: Arc<dyn FetchExecutor>,
    config: RuntimeConfig,
}

impl WorkerFetchClient {
    pub(crate) fn spawn_pool(&self, wake: Option<crate::WakeFn>) -> FetchPool {
        let config = RuntimeConfig { wake, fetch_workers: self.config.fetch_workers.min(2), ..self.config.clone() };
        FetchPool::spawn_with_client(self.client.clone(), &config)
    }
    /// A service worker's own pool: what it fetches never goes through a service worker again.
    pub(crate) fn spawn_pool_no_sw(&self, wake: Option<crate::WakeFn>) -> FetchPool {
        let config = RuntimeConfig { wake, fetch_workers: self.config.fetch_workers.min(2), skip_service_worker: true, ..self.config.clone() };
        FetchPool::spawn_with_client(self.client.clone(), &config)
    }
    /// One fetch on the caller's thread around every service worker (a worker script's load).
    pub(crate) fn fetch_bypass_sw(&self, job: FetchJob, destination: RequestDestination) -> Result<DecodedPayload, String> {
        let meta = FetchMetadata { destination, referrer: None, referrer_policy: ReferrerPolicy::default(), user_activated: false };
        self.client.execute(job, meta, &RuntimeConfig { skip_service_worker: true, ..self.config.clone() }, None, None, None)
    }
    /// This client as the service worker registry keeps it: no registry of its own (no cycle), no wake.
    pub(crate) fn for_service_worker(&self) -> Self {
        let config = RuntimeConfig { wake: None, skip_service_worker: true, shared_sw_registry: Arc::default(), ..self.config.clone() };
        Self { client: self.client.clone(), config }
    }
    pub(crate) fn config(&self) -> &RuntimeConfig { &self.config }
}

impl Drop for FetchPool {
    fn drop(&mut self) {
        let mut q = self.state.queue.lock().unwrap();
        q.shutdown = true;
        q.min_nav_id = u64::MAX;
        q.nav_queue.clear();
        q.sub_queue.clear();
        self.state.ready.notify_all();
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
pub(crate) fn decode_data_picture(url: &Url) -> Option<Result<DecodedPayload, String>> {
    if url.scheme() != "data" || url.as_str().len() > SYNC_DATA_PICTURE_BYTES * 4 / 3 + 1024 {
        return None;
    }
    let (bytes, mime) = match parse_data_url_whatwg(&url.as_str(), SYNC_DATA_PICTURE_BYTES) {
        Ok(parsed) => parsed,
        Err(err) => return Some(Err(err)),
    };
    Some(decode_picture(bytes, Some(&mime), url.fragment()))
}

pub(crate) fn decode_picture(bytes: Vec<u8>, content_type: Option<&str>, fragment: Option<&str>) -> Result<DecodedPayload, String> {
    if is_svg(&bytes, content_type) {
        let mut source = charset::decode_text(&bytes, content_type);
        if let Some(patched) = crate::svg_embed_props::apply_svg_view_fragment(&source, fragment) {
            source = patched;
        }
        let (width, height, intrinsic) = measure_svg_with_intrinsic(&source)?;
        return Ok(DecodedPayload::Svg { width, height, intrinsic, source });
    }
    let decoded = decode_with(Path::new(""), &bytes, &IMAGE_LIMITS).map_err(|err| err.to_string())?;
    let exif_orientation = if decoded.frames.len() == 1 { makepad_image_decode::extract_exif_orientation(&bytes) } else { 1 };
    let (width, height) = (decoded.width, decoded.height);
    if width == 0 || height == 0 || decoded.frames.is_empty() {
        return Err("the picture has no pixels".to_string());
    }
    let rgba = decoded.into_first_frame();
    if Some(rgba.len()) != width.checked_mul(height).and_then(|n| n.checked_mul(4)) {
        return Err("the picture is incomplete".to_string());
    }
    Ok(DecodedPayload::ImageRgba { width: width as u32, height: height as u32, rgba, exif_orientation, opaque: false })
}

/// The natural size of an SVG document, or why it is not one.
pub(crate) fn measure_svg(source: &str) -> Result<(f32, f32), String> {
    measure_svg_with_intrinsic(source).map(|(w, h, _)| (w, h))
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
