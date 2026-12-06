//! Concurrent navigation and subresource fetching. Only workers perform I/O or image decoding.
use crate::{charset, RuntimeConfig};
use makepad_image_decode::{decode_with, Limits};
use makepad_svg::parse_svg;
use makepad_web_net::{
    ClientProfile, CredentialsMode, FetchMetadata, FetchRequest, NetError, NetLimits, NetTransport, Origin,
    ReferrerPolicy, RequestDestination, RequestMode, SharedCookieJar, SharedFetchClient, SocketTransport, Url,
};
use std::collections::{HashSet, VecDeque};
use std::cell::Cell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const IMAGE_LIMITS: Limits =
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
    JsFetch { fetch_id: FetchId },
    Xhr { id: u64, upload_listeners: bool },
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
}

const MAX_QUEUED_BEACONS: usize = 64;

fn destination(kind: ResourceKind) -> RequestDestination {
    match kind {
        ResourceKind::Document => RequestDestination::Document,
        ResourceKind::Stylesheet { .. } => RequestDestination::Style,
        ResourceKind::Font { .. } => RequestDestination::Font,
        ResourceKind::Image { .. } => RequestDestination::Image,
        ResourceKind::Script { .. } | ResourceKind::Module { .. } => RequestDestination::Script,
        ResourceKind::JsFetch { .. } | ResourceKind::Xhr { .. } => RequestDestination::Empty,
    }
}

pub enum DecodedPayload {
    Font { sfnt_bytes: Vec<u8> },
    Bytes {
        bytes: Vec<u8>, headers: Vec<(String, String)>, content_type: Option<String>,
        final_url: Url, status: u16, redirected: bool,
    },
    ImageRgba { width: u32, height: u32, rgba: Vec<u8> },
    Svg { width: f32, height: f32, source: String },
}

pub struct FetchCompleted {
    pub nav_id: NavId,
    pub fetch_id: FetchId,
    pub kind: ResourceKind,
    pub requested_url: Url,
    pub result: Result<DecodedPayload, String>,
}

trait FetchExecutor: Send + Sync {
    fn execute(&self, job: FetchJob, meta: FetchMetadata, config: &RuntimeConfig, basic_auth: Option<String>) -> Result<DecodedPayload, String>;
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
    fn execute(&self, job: FetchJob, meta: FetchMetadata, config: &RuntimeConfig, basic_auth: Option<String>) -> Result<DecodedPayload, String> {
        let kind = job.kind;
        let (bytes, headers, content_type, final_url, status, redirected) = if job.url.scheme() == "file" {
            if !(config.allow_file_urls && job.allow_file) {
                return Err("access to local files is not allowed".into());
            }
            let limit = if matches!(kind, ResourceKind::Font { .. }) {
                self.limits.max_body_bytes.min(config.max_font_bytes)
            } else { self.limits.max_body_bytes };
            let (bytes, mime) = read_file(&job.url, limit)?;
            let headers = mime.iter().map(|m| ("Content-Type".into(), m.clone())).collect();
            (bytes, headers, mime, job.url, 200, false)
        } else {
            let range = if job.url.scheme()=="blob" && job.method=="GET" {
                job.headers.iter().find(|(k,_)|k.eq_ignore_ascii_case("range")).map(|(_,v)|v.clone())
            } else {None};
            let request = FetchRequest {
                url: job.url, method: job.method, body: job.body, origin: job.origin,
                mode: job.mode, credentials: job.credentials, headers: job.headers,
            };
            // Only replay the original same-origin request on a Basic challenge.
            // Redirect responses and author-supplied Authorization are left alone.
            let retry = basic_auth.filter(|_| request.origin.as_ref().is_some_and(|o| o.same_origin(&request.url.origin()))
                && !request.headers.iter().any(|(k,_)| k.eq_ignore_ascii_case("authorization")))
                .map(|auth| (request.clone(), meta.clone(), auth));
            let fetch = |request: FetchRequest, meta| {
                if matches!(kind, ResourceKind::Xhr { upload_listeners: true, .. }) && matches!(request.url.scheme(), "http" | "https") {
                    crate::xhr_js::upload::fetch(self, request, meta)
                } else {
                    self.fetch_with_meta(request, meta)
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
            let mime = response.content_type().map(str::to_owned);
            (response.body, response.headers, mime, response.url, response.status, response.redirected)
        };
        if !matches!(kind, ResourceKind::Document | ResourceKind::JsFetch { .. } | ResourceKind::Xhr { .. }) && !(200..300).contains(&status) {
            return Err(format!("HTTP status {status}"));
        }
        if matches!(kind, ResourceKind::Font { .. }) {
            let limits = makepad_web_net::FontLimits { max_input_bytes: config.max_font_bytes,
                max_output_bytes: config.max_font_bytes, ..Default::default() };
            makepad_web_net::decode_webfont(&bytes,&limits).map(|sfnt_bytes| DecodedPayload::Font { sfnt_bytes })
                .map_err(|e| e.to_string())
        } else if matches!(kind, ResourceKind::Image { .. }) {
            decode_picture(bytes, content_type.as_deref())
        } else {
            Ok(DecodedPayload::Bytes { bytes, headers, content_type, final_url, status, redirected })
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
}

impl PoolState {
    fn process(&self, queued: QueuedJob, overflow: bool) {
        let QueuedJob { job, meta, reply, basic_auth } = queued;
        let FetchJob { nav_id, fetch_id, kind, ref url, .. } = job;
        let stale = |q: &PoolQueue| q.shutdown || nav_id.0 < q.min_nav_id || q.cancelled_fetches.contains(&fetch_id);
        let publish = if stale(&self.queue.lock().unwrap()) {
            None
        } else {
            let requested_url = url.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.client.execute(job, meta, &self.config, basic_auth)
            })).unwrap_or_else(|_| Err("the resource could not be read".into()));
            Some(FetchCompleted { nav_id, fetch_id, kind, requested_url, result })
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
        let job = FetchJob {
            nav_id: NavId(0), fetch_id: FetchId(0), kind: ResourceKind::JsFetch { fetch_id: FetchId(0) },
            url, origin: Some(origin), allow_file: false, method: "POST".into(), headers, body, mode,
            credentials: CredentialsMode::Include,
        };
        let meta = FetchMetadata { destination: RequestDestination::Empty, referrer, referrer_policy, user_activated: false };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.client.execute(job, meta, &self.config, None)));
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
        Self::spawn_with_transport(SocketTransport, config, limits)
    }

    pub fn spawn_with_transport<T: NetTransport + 'static>(transport: T, config: &RuntimeConfig, limits: NetLimits) -> Self {
        let (done, rx) = channel();
        let cookies = config.shared_cookies.clone().unwrap_or_else(|| Arc::new(SharedCookieJar::in_memory()));
        let profile = ClientProfile {
            user_agent: config.user_agent.clone(),
            accept_language: config.accept_language.clone(),
            send_fetch_metadata: true,
        };
        let client = Arc::new(SharedFetchClient::with_cookies_and_profile(transport, limits, cookies, profile));
        let state = Arc::new(PoolState {
            queue: Mutex::default(), ready: Condvar::new(), config: config.clone(), done, client,
            doc_ctx: Mutex::default(),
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
        self.submit_queued(QueuedJob { job, meta, reply, basic_auth })
    }

    /// Queues a document load with the referrer and activation it was asked with.
    pub fn submit_navigation(&self, nav: NavFetchJob) -> Result<(), String> {
        let meta = FetchMetadata {
            destination: RequestDestination::Document, referrer: nav.referrer,
            referrer_policy: nav.referrer_policy, user_activated: nav.user_activated,
        };
        let job = FetchJob {
            nav_id: nav.nav_id, fetch_id: nav.fetch_id, kind: ResourceKind::Document, url: nav.url,
            origin: nav.origin, allow_file: nav.allow_file, method: nav.method, headers: nav.headers,
            body: nav.body, mode: RequestMode::Navigate, credentials: CredentialsMode::Include,
        };
        self.submit_queued(QueuedJob { job, meta, reply: None, basic_auth: None })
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

fn decode_picture(bytes: Vec<u8>, content_type: Option<&str>) -> Result<DecodedPayload, String> {
    if is_svg(&bytes, content_type) {
        let source = charset::decode_text(&bytes, content_type);
        let (width, height) = measure_svg(&source)?;
        return Ok(DecodedPayload::Svg { width, height, source });
    }
    let decoded = decode_with(Path::new(""), &bytes, &IMAGE_LIMITS).map_err(|err| err.to_string())?;
    let (width, height) = (decoded.width, decoded.height);
    if width == 0 || height == 0 || decoded.frames.is_empty() {
        return Err("the picture has no pixels".to_string());
    }
    let rgba = decoded.into_first_frame();
    if Some(rgba.len()) != width.checked_mul(height).and_then(|n| n.checked_mul(4)) {
        return Err("the picture is incomplete".to_string());
    }
    Ok(DecodedPayload::ImageRgba { width: width as u32, height: height as u32, rgba })
}

/// The natural size of an SVG document, or why it is not one.
pub(crate) fn measure_svg(source: &str) -> Result<(f32, f32), String> {
    if !source.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg")) {
        return Err("not an SVG document".to_string());
    }
    let doc = parse_svg(source);
    if doc.root.is_empty() && doc.viewbox.is_none() && doc.width.is_none() {
        return Err("the SVG document is empty".to_string());
    }
    let (width, height) = doc.logical_size();
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return Err("the SVG document has no usable size".to_string());
    }
    Ok((width, height))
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
