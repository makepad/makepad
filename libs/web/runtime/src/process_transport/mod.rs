//! Framed renderer endpoints. Site traffic and synchronous broker calls use
//! separate channels, so a busy compositor cannot deadlock a fetch or storage.
mod font_broker;
mod gpu_broker;
pub mod media_broker;
mod services_broker;

pub use font_broker::{BrokerFace, FontCatalogClient, FontLookup, FontPack, HostFontSource, SealedFontPack};
pub use services_broker::{PermissionState, ServicesClient, SiteMediaDevice, SocketEvents};
use crate::embedded_navigation::{FramePlacements, FrameRequestId, FrameResponses};
use crate::site_wire::{codec, BulkHeader, FetchedDocument, NavigationTransfer, ServiceEndpoint, SiteLoad};
use crate::storage_broker::StorageError;
use crate::{
    AuthenticatedPeer, BrokerError, BrokerOp, BrowserContextId, BrowserServicesHandle,
    CapabilityBroker, CapabilityId, CapabilityLifetime, CapabilityScope, ProcessIncarnation,
    RendererBrokerChannel, SiteCommand, SiteError, SiteEvent, SiteQuery, SiteReply, SiteTransport,
    SiteTransportConfig, StorageClient, ThreadSiteTransport, WakeFn,
};
use makepad_web_net::{self as net, NetError, NetLimits, NetTransport, Origin, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_types::{self as wt, gpu_surface::GpuSurfaceBroker};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) type Result<T> = std::result::Result<T, SiteError>;

fn crash(error: impl std::fmt::Display) -> SiteError { SiteError::Crashed(error.to_string()) }
pub(crate) fn invalid() -> SiteError { SiteError::InvalidMessage("renderer envelope".into()) }

pub(crate) const BULK_THRESHOLD: usize = 64 << 10;
const MAX_PACKET: usize = codec::MAX_WIRE_MESSAGE_BYTES;
const INIT: u8 = 1;
const COMMAND: u8 = 2;
const QUERY: u8 = 3;
const REPLY: u8 = 4;
const EVENT: u8 = 5;
const PLACEMENT: u8 = 6;
const EMBED: u8 = 7;
const IDB_WAKE: u8 = 8;
const READY: u8 = 9;
const FAILED: u8 = 10;
const AUTHORIZE: u8 = 11;
const NET_REQUEST: u8 = 12;
const STORAGE_OP: u8 = 13;
const IDB_OP: u8 = 14;
const NET_STREAM: u8 = 15;
const NET_PULL: u8 = 16;
const NET_CANCEL: u8 = 17;
const CACHE_RESERVE: u8 = 18;
const CACHE_RELEASE: u8 = 19;
const CACHE_STORAGE_OP: u8 = 20;
const OPFS_OP: u8 = 21;
/// The scene frame of the `EVENT` that follows it on the site channel.
const SCENE: u8 = 24;

/// Trusted services retained for the endpoint lifetime. Only the capability
/// snapshots in RendererInitConfig cross the boundary. One instance may serve every
/// site process of a browser context: its brokers key what they hold by process.
#[derive(Default)]
pub struct HostTransportServices {
    pub services: crate::HostServiceBundle,
    pub font_lookup: Option<FontLookup>,
    media: media_broker::Broker,
    fonts: font_broker::Broker,
    gpu: gpu_broker::Broker,
    browser: services_broker::Broker,
    cookies: crate::cookies_broker::CookieBroker,
    hubs: crate::hub_broker::HubBroker,
}

impl HostTransportServices {
    pub fn new(services: crate::HostServiceBundle, font_lookup: Option<FontLookup>) -> Self {
        Self { services, font_lookup, ..Self::default() }
    }

    /// Lets site processes resolve faces from the host's font catalog.
    pub fn with_font_source(mut self, source: Arc<dyn HostFontSource>) -> Self {
        self.fonts = font_broker::Broker::new(source);
        self
    }

    /// The sealed read-only image of the current font generation, for a launcher to hand to
    /// a site process. `None` without a font source.
    pub fn sealed_fonts(&self) -> Option<Arc<SealedFontPack>> { self.fonts.sealed() }

    /// Drops what a dead process held. Downloads it started keep running for the host.
    fn retire_process(&self, process: ProcessIncarnation) {
        self.media.retire_process(process);
        self.gpu.retire_process(process);
        self.fonts.retire_process(process);
        self.hubs.retire_process(process.0);
        self.browser.retire_process(process);
    }

    fn snapshot(&self, init: &mut crate::RendererInitConfig) {
        if let Some(media) = &self.services.media_backend {
            init.media_capabilities = media.capabilities();
        }
        if let Some(gpu) = &self.services.gpu_backend {
            init.gpu_init = Some(wt::gpu::GpuInitInfo::from_backend(gpu.as_ref()));
        }
    }
}

pub(crate) struct Packet {
    pub kind: u8,
    pub id: u64,
    pub bytes: Vec<u8>,
}

impl Packet {
    pub(crate) fn new(kind: u8, id: u64, bytes: Vec<u8>) -> Self { Self { kind, id, bytes } }
}

/// The one answer to one service request. A broker answers at once, from a lane, or later
/// when what the request waits for arrives. Dropping it unanswered fails the request.
pub(crate) struct Replier(Option<Box<dyn FnOnce(Result<Vec<u8>>) + Send>>);

impl Replier {
    pub(crate) fn new(answer: impl FnOnce(Result<Vec<u8>>) + Send + 'static) -> Self { Self(Some(Box::new(answer))) }

    pub(crate) fn send(mut self, result: Result<Vec<u8>>) {
        if let Some(answer) = self.0.take() { answer(result); }
    }
}

impl Drop for Replier {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() { answer(Err(SiteError::Disconnected)); }
    }
}

/// Families of slow host work. Each runs on long-lived workers of its endpoint, started on
/// first use, so a download, a clipboard read or a model call never holds up fonts, media,
/// storage or another family. Work queues, it is never refused for being many.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Lane { Net, Files, Downloads, WebSockets, Clipboard, Permissions, MediaDevices, Ai }

impl Lane {
    fn name(self) -> &'static str {
        match self {
            Self::Net => "renderer-net",
            Self::Files => "renderer-files",
            Self::Downloads => "renderer-downloads",
            Self::WebSockets => "renderer-websockets",
            Self::Clipboard => "renderer-clipboard",
            Self::Permissions => "renderer-permissions",
            Self::MediaDevices => "renderer-media-devices",
            Self::Ai => "renderer-ai",
        }
    }

    // How many requests of the family run at once.
    fn workers(self) -> usize {
        match self {
            Self::Net | Self::WebSockets => 4,
            Self::Files | Self::Downloads | Self::Ai => 2,
            Self::Clipboard | Self::Permissions | Self::MediaDevices => 1,
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct LaneQueue {
    jobs: VecDeque<Job>,
    idle: usize,
    workers: usize,
    closed: bool,
}

#[derive(Default)]
struct LanePool {
    queue: Mutex<LaneQueue>,
    ready: Condvar,
}

impl LanePool {
    fn work(&self) {
        let mut queue = self.queue.lock().unwrap();
        loop {
            if let Some(job) = queue.jobs.pop_front() {
                drop(queue);
                job();
                queue = self.queue.lock().unwrap();
            } else if queue.closed {
                queue.workers -= 1;
                return;
            } else {
                queue.idle += 1;
                queue = self.ready.wait(queue).unwrap();
                queue.idle -= 1;
            }
        }
    }
}

/// The lanes of one endpoint. `None` once the endpoint stopped.
pub(crate) struct Lanes(Mutex<Option<HashMap<Lane, Arc<LanePool>>>>);

impl Default for Lanes {
    fn default() -> Self { Self(Mutex::new(Some(HashMap::new()))) }
}

impl Lanes {
    /// Runs `job` on `lane`. A job that cannot run is dropped, which answers its request.
    pub(crate) fn submit(&self, lane: Lane, job: impl FnOnce() + Send + 'static) -> Result<()> {
        let pool = self.0.lock().unwrap().as_mut().ok_or(SiteError::Disconnected)?.entry(lane).or_default().clone();
        let mut queue = pool.queue.lock().unwrap();
        if queue.closed { return Err(SiteError::Disconnected); }
        if queue.idle == 0 && queue.workers < lane.workers() {
            let worker = pool.clone();
            match thread::Builder::new().name(lane.name().into()).spawn(move || worker.work()) {
                Ok(_) => queue.workers += 1,
                // The running workers take the job later.
                Err(e) if queue.workers == 0 => return Err(crash(e)),
                Err(_) => {}
            }
        }
        queue.jobs.push_back(Box::new(job));
        drop(queue);
        pool.ready.notify_one();
        Ok(())
    }

    /// Stops every lane. Workers finish what they run; queued requests fail.
    pub(crate) fn close(&self) {
        let pools = self.0.lock().unwrap().take().unwrap_or_default();
        for pool in pools.into_values() {
            let jobs = {
                let mut queue = pool.queue.lock().unwrap();
                queue.closed = true;
                std::mem::take(&mut queue.jobs)
            };
            pool.ready.notify_all();
            drop(jobs);
        }
    }
}

impl Drop for Lanes {
    fn drop(&mut self) { self.close(); }
}

/// What the host knows of the sender of a request, never what the request says.
#[derive(Clone)]
pub(crate) struct Caller {
    pub peer: AuthenticatedPeer,
    pub wire: u64,
    pub origin: Origin,
    /// The storage partition of the document on the wire: its top-level site and origin.
    pub partition: net::origin::StorageKey,
    /// When the host last delivered a user gesture to the wire.
    pub activation: Option<Instant>,
}

impl Caller {
    /// The top-level origin of the partition. A first-party document is its own.
    pub(crate) fn top_level(&self) -> Origin {
        let key = self.partition.to_string();
        key.strip_prefix("partition ").and_then(|pair| pair.split_once('\n'))
            .and_then(|(top, _)| Url::parse(top).ok()).map_or_else(|| self.origin.clone(), |top| top.origin())
    }

    /// Whether a user gesture reached the document within `window`.
    pub(crate) fn activated_within(&self, window: Duration) -> bool {
        self.activation.is_some_and(|at| at.elapsed() <= window)
    }
}

/// A gesture that grants transient user activation (HTML §6.4.3).
fn activates(input: &wt::WebInputEvent) -> bool {
    match input {
        wt::WebInputEvent::MouseDown { .. } | wt::WebInputEvent::MouseUp { .. } => true,
        wt::WebInputEvent::KeyDown { key, .. } => key != "Escape",
        _ => false,
    }
}

pub(crate) trait Port: Send + Sync {
    fn send(&self, packet: Packet) -> Result<()>;
    fn receive(&self) -> Result<Packet>;
    fn shutdown(&self);
}

pub(crate) struct Channels {
    pub site: Arc<dyn Port>,
    pub service: Arc<dyn Port>,
}

pub(crate) fn bulk_header(bytes: &[u8], sequence: u64) -> Result<Vec<u8>> {
    codec::encode_bulk_header(&BulkHeader {
        version: 1, backing_alloc: sequence, byte_len: bytes.len() as u64, checksum_crc32c: checksum(bytes),
    })
}

pub(crate) fn check_bulk(header: &[u8], bytes: &[u8], sequence: u64) -> Result<()> {
    let descriptor = codec::decode_bulk_header(header)?;
    if descriptor.backing_alloc != sequence || descriptor.byte_len != bytes.len() as u64
        || descriptor.checksum_crc32c != checksum(bytes) { return Err(invalid()); }
    Ok(())
}

fn checksum(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ (0x82f63b78 & (crc & 1).wrapping_neg());
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    !bytes.iter().fold(!0u32, |v, b| TABLE[((v as u8) ^ b) as usize] ^ (v >> 8))
}

fn put(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    if value.len().saturating_add(out.len()).saturating_add(4) > MAX_PACKET { return Err(invalid()); }
    out.extend((value.len() as u32).to_le_bytes());
    out.extend(value);
    Ok(())
}

fn take<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = u32::from_le_bytes(*input.split_off(..4).and_then(|b| b.first_chunk::<4>()).ok_or_else(invalid)?);
    input.split_off(..n as usize).ok_or_else(invalid)
}

fn text(input: &mut &[u8]) -> Result<String> {
    Ok(text_str(input)?.to_owned())
}

fn text_str<'a>(input: &mut &'a [u8]) -> Result<&'a str> {
    std::str::from_utf8(take(input)?).map_err(|_| invalid())
}

/// Fields of a broker message, little-endian, byte strings length-prefixed.
#[derive(Default)]
pub(crate) struct WireOut(Vec<u8>);

impl WireOut {
    pub(crate) fn raw(&mut self, bytes: &[u8]) -> &mut Self { self.0.extend_from_slice(bytes); self }
    pub(crate) fn u8(&mut self, value: u8) -> &mut Self { self.raw(&[value]) }
    pub(crate) fn bool(&mut self, value: bool) -> &mut Self { self.u8(u8::from(value)) }
    pub(crate) fn u16(&mut self, value: u16) -> &mut Self { self.raw(&value.to_le_bytes()) }
    pub(crate) fn u32(&mut self, value: u32) -> &mut Self { self.raw(&value.to_le_bytes()) }
    pub(crate) fn u64(&mut self, value: u64) -> &mut Self { self.raw(&value.to_le_bytes()) }
    pub(crate) fn f32(&mut self, value: f32) -> &mut Self { self.raw(&value.to_le_bytes()) }

    pub(crate) fn bytes(&mut self, value: &[u8]) -> &mut Self {
        // A length past u32 is caught by finish.
        self.u32(u32::try_from(value.len()).unwrap_or(u32::MAX)).raw(value)
    }

    pub(crate) fn str(&mut self, value: &str) -> &mut Self { self.bytes(value.as_bytes()) }

    pub(crate) fn finish(&mut self) -> Result<Vec<u8>> {
        if self.0.len() > MAX_PACKET { return Err(invalid()); }
        Ok(std::mem::take(&mut self.0))
    }
}

/// Reads what [`WireOut`] wrote. Every length and count is checked against the bytes left.
pub(crate) struct WireIn<'a>(&'a [u8]);

impl<'a> WireIn<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self { Self(bytes) }

    pub(crate) fn raw(&mut self, n: usize) -> Result<&'a [u8]> { self.0.split_off(..n).ok_or_else(invalid) }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> { Ok(self.raw(N)?.try_into().unwrap()) }

    pub(crate) fn u8(&mut self) -> Result<u8> { Ok(self.array::<1>()?[0]) }

    pub(crate) fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid()),
        }
    }

    pub(crate) fn u16(&mut self) -> Result<u16> { self.array().map(u16::from_le_bytes) }
    pub(crate) fn u32(&mut self) -> Result<u32> { self.array().map(u32::from_le_bytes) }
    pub(crate) fn u64(&mut self) -> Result<u64> { self.array().map(u64::from_le_bytes) }

    pub(crate) fn f32(&mut self) -> Result<f32> {
        Some(f32::from_le_bytes(self.array()?)).filter(|v| v.is_finite()).ok_or_else(invalid)
    }

    pub(crate) fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()?;
        self.raw(n as usize)
    }

    pub(crate) fn str(&mut self) -> Result<&'a str> { std::str::from_utf8(self.bytes()?).map_err(|_| invalid()) }

    /// A count of items of at least `item_bytes` each, never more than the bytes left hold.
    pub(crate) fn count(&mut self, item_bytes: usize) -> Result<usize> {
        let n = self.u32()? as usize;
        if n.saturating_mul(item_bytes.max(1)) > self.0.len() { return Err(invalid()); }
        Ok(n)
    }

    pub(crate) fn end(&self) -> Result<()> { if self.0.is_empty() { Ok(()) } else { Err(invalid()) } }
}

fn encode_http(first: &str, second: &str, headers: &net::Headers, body: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    put(&mut bytes, first.as_bytes())?;
    put(&mut bytes, second.as_bytes())?;
    for (name, value) in headers {
        if name.is_empty() { return Err(invalid()); }
        put(&mut bytes, name.as_bytes())?;
        put(&mut bytes, value.as_bytes())?;
    }
    put(&mut bytes, &[])?;
    if bytes.len().saturating_add(body.len()) > MAX_PACKET { return Err(invalid()); }
    bytes.extend(body);
    Ok(bytes)
}

fn decode_http(mut input: &[u8], limits: &NetLimits) -> Result<(String, String, net::Headers, Vec<u8>)> {
    let total = input.len();
    let first = text(&mut input)?;
    let second = text(&mut input)?;
    let mut headers = Vec::new();
    loop {
        let name = text_str(&mut input)?;
        if name.is_empty() { break; }
        let value = text_str(&mut input)?;
        if headers.len() >= limits.max_headers || total - input.len() > limits.max_head_bytes
            || !net::is_valid_header_name(name) || !net::is_valid_header_value(value) { return Err(invalid()); }
        headers.push((name.into(), value.into()));
    }
    if input.len() > limits.max_body_bytes || total - input.len() > limits.max_head_bytes { return Err(invalid()); }
    Ok((first, second, headers, input.to_vec()))
}

pub(crate) struct BrokerNetTransport(pub Arc<dyn RendererBrokerChannel>);

impl NetTransport for BrokerNetTransport {
    fn round_trip_stream(&self, req: net::StreamRequest, cancel: net::CancelToken)
        -> std::result::Result<net::StreamResponse, NetError> {
        self.0.network_stream(req, cancel)
    }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> std::result::Result<RawHttpResponse, NetError> {
        self.0.network(req, limits)
    }
}

// The original service protocol echoes the tab wire on every reply. Keep
// that packet byte-for-byte for the oldest call on a wire. Only a reply
// overtaking another call on the SAME wire needs a discriminator. Both
// ends count requests in stream order, so requests (including IDB_OP) and
// all payloads are unchanged. A serial peer never sees an indexed reply.
const REPLY_AT: u8 = 22;
const FAILED_AT: u8 = 23;

type Waiters = std::collections::BTreeMap<u64, (u64, mpsc::SyncSender<Result<Vec<u8>>>)>;

struct Service {
    pipe: Arc<dyn Port>,
    sending: Mutex<u64>,
    pending: Arc<Mutex<Option<Waiters>>>,
}

impl Service {
    fn new(pipe: Arc<dyn Port>) -> Result<Arc<Self>> {
        let pending = Arc::new(Mutex::new(Some(Waiters::new())));
        let service = Arc::new(Self { pipe: pipe.clone(), sending: Mutex::new(0), pending: pending.clone() });
        thread::Builder::new().name("renderer-replies".into()).spawn(move || {
            while let Ok(Packet { kind, id, bytes }) = pipe.receive() {
                let mut guard = pending.lock().unwrap();
                let Some(waiters) = guard.as_mut() else { break };
                let seq = match kind {
                    REPLY | FAILED => waiters.iter().find_map(|(&seq, (wire, _))| (*wire == id).then_some(seq)),
                    REPLY_AT | FAILED_AT => Some(id),
                    _ => None,
                };
                let Some((_, send)) = seq.and_then(|seq| waiters.remove(&seq)) else { break };
                let result = if matches!(kind, REPLY | REPLY_AT) { Ok(bytes) } else { Err(SiteError::Disconnected) };
                let _ = send.try_send(result);
            }
            pending.lock().unwrap().take();
            pipe.shutdown();
        }).map_err(crash)?;
        Ok(service)
    }

    fn call(&self, packet: Packet) -> Result<Vec<u8>> {
        let (send, reply) = mpsc::sync_channel(1);
        {
            // Serialize complete frame writes, never the wait for a reply.
            let mut seq = self.sending.lock().unwrap();
            *seq = seq.checked_add(1).ok_or_else(invalid)?;
            self.pending.lock().unwrap().as_mut().ok_or(SiteError::Disconnected)?.insert(*seq, (packet.id, send));
            if let Err(error) = self.pipe.send(packet) {
                self.pending.lock().unwrap().take();
                self.pipe.shutdown();
                return Err(error);
            }
        }
        reply.recv().map_err(|_| SiteError::Disconnected)?
    }
}

impl Drop for Service {
    fn drop(&mut self) { self.pipe.shutdown(); }
}

struct ServiceReplies {
    pipe: Arc<dyn Port>,
    pending: Mutex<std::collections::BTreeMap<u64, u64>>,
}

impl ServiceReplies {
    fn send(&self, seq: u64, result: Result<Vec<u8>>) -> Result<()> {
        // Stream::send writes header and body separately. Keep the write and
        // removal in one critical section even for completions on other threads.
        let mut pending = self.pending.lock().unwrap();
        let wire = pending.remove(&seq).ok_or_else(invalid)?;
        let indexed = pending.range(..seq).any(|(_, &other)| other == wire);
        let id = if indexed { seq } else { wire };
        let response = match result {
            Ok(data) => Packet::new(if indexed { REPLY_AT } else { REPLY }, id, data),
            Err(_) => Packet::new(if indexed { FAILED_AT } else { FAILED }, id, vec![]),
        };
        self.pipe.send(response)
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    wire: u64,
    service: Arc<Service>,
    next_stream: Arc<AtomicU64>,
    pump: mpsc::Sender<BodyPump>,
    cancel: mpsc::Sender<(u64, u64)>,
    runner: thread::Thread,
    media: media_broker::SiteMedia,
}

struct BodyPump {
    client: Client,
    stream: u64,
    writer: net::BodyWriter,
    cancel: net::CancelToken,
    registration: WakeFn,
}

impl BodyPump {
    fn transfer(mut self) {
        let _registration = self.registration;
        loop {
            let Ok(bytes) = self.client.call(NET_PULL, self.stream.to_le_bytes().to_vec()) else {
                self.writer.fail(NetError::PrematureEof);
                return;
            };
            if bytes.is_empty() {
                let _ = self.writer.finish(Vec::new());
                return;
            }
            if self.writer.write(&bytes).is_err() {
                self.cancel.cancel();
                // Release the host's pending body after the cancellation.
                let _ = self.client.call(NET_CANCEL, self.stream.to_le_bytes().to_vec());
                return;
            }
        }
    }
}

impl Client {
    pub(crate) fn on_wire(&self, wire: u64) -> Arc<Self> {
        Arc::new(Self { wire, ..self.clone() })
    }

    pub(crate) fn install(&self, config: &mut crate::RuntimeConfig) {
        media_broker::install(self, config);
        font_broker::install(self, config);
        gpu_broker::install(self, config);
        services_broker::install(self, config);
    }

    fn call(&self, kind: u8, bytes: Vec<u8>) -> Result<Vec<u8>> {
        self.service.call(Packet::new(kind, self.wire, bytes))
    }

    fn storage(&self, key: net::origin::StorageKey) -> StorageClient {
        let exchange = |kind| {
            let client = self.clone();
            Arc::new(move |bytes: &[u8]| client.call(kind, bytes.to_vec()).map_err(|_| StorageError::Denied))
        };
        StorageClient::remote(key, exchange(STORAGE_OP), exchange(IDB_OP), exchange(CACHE_STORAGE_OP), exchange(OPFS_OP))
    }
}

impl RendererBrokerChannel for Client {
    fn for_wire(&self, wire: u64) -> Option<Arc<dyn RendererBrokerChannel>> {
        Some(self.on_wire(wire))
    }

    fn cache_reserve(&self, bytes: usize) -> bool {
        self.call(CACHE_RESERVE, (bytes as u64).to_le_bytes().to_vec()).is_ok_and(|reply| reply == [1])
    }

    fn cache_release(&self, bytes: usize) {
        let _ = self.call(CACHE_RELEASE, (bytes as u64).to_le_bytes().to_vec());
    }

    fn authorize(&self, id: CapabilityId, op: BrokerOp) -> std::result::Result<(), BrokerError> {
        let wire = codec::encode_broker_request(id, &op).and_then(|b| self.call(AUTHORIZE, b))
            .and_then(|b| codec::decode_broker_reply(&b));
        wire.map_err(|e| BrokerError::Unavailable(e.to_string()))?
    }

    fn network_stream(&self, req: net::StreamRequest, cancel: net::CancelToken)
        -> std::result::Result<net::StreamResponse, NetError> {
        let (writer, body) = net::IncomingBody::pipe(req.window, cancel.clone())?;
        let upload = match req.body {
            net::OutgoingBody::Bytes(bytes) => bytes,
            net::OutgoingBody::Stream(mut upload) => {
                let token = upload.cancel_token();
                let _guard = cancel.on_cancel(move || token.cancel());
                Arc::from(upload.collect_bounded(req.limits.max_body_bytes)?)
            }
        };
        let stream = self.next_stream.fetch_add(1, Ordering::Relaxed);
        let wire = self.wire;
        let tx = self.cancel.clone();
        let wake = self.runner.clone();
        let registration = cancel.on_cancel(move || {
            let _ = tx.send((wire, stream));
            wake.unpark();
        });
        if cancel.is_cancelled() { return Err(NetError::Aborted); }
        let mut bytes = stream.to_le_bytes().to_vec();
        bytes.extend(encode_http(&req.method, &req.url.as_str(), &req.headers, &upload).map_err(|_| NetError::ResponseTooLarge)?);
        let (status, reason, headers, ip) = self.call(NET_STREAM, bytes)
            .and_then(|b| decode_http(&b, &req.limits)).map_err(|_| NetError::Aborted)?;
        let head = net::StreamHead { status: status.parse().map_err(|_| NetError::Aborted)?,
            status_text: (!reason.is_empty()).then(|| reason.into()), headers,
            peer_ip: std::str::from_utf8(&ip).ok().and_then(|s| s.parse().ok()) };
        self.pump.send(BodyPump { client: self.clone(), stream, writer, cancel, registration }).map_err(|_| NetError::Aborted)?;
        Ok(net::StreamResponse { head, body })
    }

    fn network(&self, req: &RawHttpRequest, limits: &NetLimits) -> std::result::Result<RawHttpResponse, NetError> {
        let (status, reason, headers, body) = encode_http(&req.method, &req.url.as_str(), &req.headers, &req.body)
            .and_then(|b| self.call(NET_REQUEST, b)).and_then(|b| decode_http(&b, limits))
            .map_err(|_| NetError::Aborted)?;
        Ok(RawHttpResponse { status: status.parse().map_err(|_| NetError::Aborted)?,
            status_text: (!reason.is_empty()).then(|| reason.into()), headers, body })
    }
}

/// A host retains the authoritative response until the embedded frame is claimed.
/// No document bytes supplied by the embedding renderer cross a site boundary.
struct HeldResponse {
    url: Url,
    response: RawHttpResponse,
}

struct ResponseBody {
    body: net::IncomingBody,
    document: Option<HeldResponse>,
}

type StreamKey = (u64, u64);

struct Authority {
    peer: AuthenticatedPeer,
    broker: Arc<CapabilityBroker>,
    gpu: Arc<dyn GpuSurfaceBroker>,
    net: Arc<dyn NetTransport>,
    host: Arc<HostTransportServices>,
    placements: FramePlacements,
    tabs: Mutex<HashMap<u64, Origin>>,
    documents: Mutex<HashMap<u64, Vec<HeldResponse>>>,
    cancels: Mutex<HashMap<StreamKey, net::CancelToken>>,
    // A pull takes its body out while it waits for the next chunk.
    streams: Mutex<HashMap<StreamKey, ResponseBody>>,
    // The last user gesture the host delivered to each wire.
    activation: Mutex<HashMap<u64, Instant>>,
    // Wires whose document the host loaded from a file URL.
    files: Mutex<HashSet<u64>>,
    policy: services_broker::Policy,
    lanes: Lanes,
    profile: Arc<crate::ProfileId>,
    cache: Arc<crate::bfcache::CacheBudget>,
    // None closes the account even if an in-flight reserve races peer loss.
    reserved: Mutex<Option<usize>>,
    media_wake: media_broker::MediaWake,
}

impl Authority {
    fn new(peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>, gpu: Arc<dyn GpuSurfaceBroker>, net: Arc<dyn NetTransport>,
        host: Arc<HostTransportServices>, placements: FramePlacements, profile: Arc<crate::ProfileId>,
        cache: Arc<crate::bfcache::CacheBudget>, policy: services_broker::Policy, media_wake: media_broker::MediaWake) -> Self {
        Self { peer, broker, gpu, net, host, placements, profile, cache, policy, media_wake, reserved: Mutex::new(Some(0)),
            tabs: Mutex::default(), documents: Mutex::default(), cancels: Mutex::default(), streams: Mutex::default(),
            activation: Mutex::default(), files: Mutex::default(), lanes: Lanes::default() }
    }

    /// The authenticated facts of a live wire.
    pub(crate) fn caller(&self, wire: u64) -> Result<Caller> {
        let origin = self.tabs.lock().unwrap().get(&wire).cloned().ok_or(SiteError::Disconnected)?;
        let partition = self.placements.for_wire(wire).and_then(|inbox| inbox.storage.as_ref()?.partition_key(&origin))
            .unwrap_or_else(|| net::origin::StorageKey::from(&origin));
        let activation = self.activation.lock().unwrap().get(&wire).copied();
        Ok(Caller { peer: self.peer, wire, origin, partition, activation })
    }

    /// Mints and spends a one-shot capability, so a revoked process is refused like any grant.
    pub(crate) fn authorize_once(&self, scope: CapabilityScope, op: BrokerOp) -> Result<()> {
        let grant = self.broker.mint(self.peer, scope, CapabilityLifetime::OneShot { deadline_ms: u64::MAX })
            .map_err(|_| SiteError::Disconnected)?;
        self.broker.channel(self.peer).authorize(grant.id, op).map_err(|_| SiteError::Disconnected)
    }

    /// Admits a connection of a document of `origin` to `url` and names the address space it
    /// may reach: the public network, or this machine too when the host allows local networks.
    pub(crate) fn admit_network(&self, origin: &Origin, url: &Url) -> Result<net::AddressSpace> {
        let local = net::AddressSpaces::default().of(&url.origin()) != net::AddressSpace::Public;
        let allow_local = self.host.services.allow_local_network;
        if local && !allow_local { return Err(invalid()); }
        let scope = CapabilityScope::Network { top_site: net::origin::SchemefulSite::from_origin(origin),
            origin: origin.clone(), allow_file_origin: false, allow_local_network: allow_local };
        self.authorize_once(scope, BrokerOp::Network { origin: origin.clone(), local, file: false })?;
        Ok(if allow_local { net::AddressSpace::Local } else { net::AddressSpace::Public })
    }

    /// Routes one request. Urgent work answers here in arrival order; slow families go to
    /// their lanes and waits park their answer, so nothing slow holds up the next request.
    fn dispatch(self: &Arc<Self>, packet: Packet, reply: Replier) {
        use font_broker::{FONT_LOOKUP, FONT_SYNC};
        use services_broker::*;
        use crate::cookies_broker::COOKIE_OP;
        use crate::hub_broker::{HUB_OP, QUOTA_OP, SW_OP};
        match packet.kind {
            IDB_OP => self.dispatch_idb(packet, reply),
            NET_REQUEST | NET_STREAM | NET_PULL => {
                if !self.tabs.lock().unwrap().contains_key(&packet.id) { return reply.send(Err(SiteError::Disconnected)); }
                let authority = self.clone();
                let _ = self.lanes.submit(Lane::Net, move || reply.send(authority.request(packet)));
            }
            FONT_LOOKUP | FONT_SYNC | COOKIE_OP | HUB_OP | SW_OP | QUOTA_OP | WS_OPEN | WS_SEND | WS_POLL | WS_CLOSE
                | DOWNLOAD_START | DOWNLOAD_CANCEL | CLIPBOARD_OP | PERM_QUERY | MEDIA_DEVICE_OP | AI_OP | FILE_READ => {
                let caller = match self.caller(packet.id) {
                    Ok(caller) => caller,
                    Err(e) => return reply.send(Err(e)),
                };
                match packet.kind {
                    FONT_LOOKUP | FONT_SYNC => self.host.fonts.call(&caller, packet, reply),
                    COOKIE_OP => reply.send(self.host.cookies.call(self.host.services.shared_cookies.as_deref(), &caller, &packet.bytes)),
                    HUB_OP | SW_OP | QUOTA_OP => self.host.hubs.call(&self.host.services, &caller, packet.kind, &packet.bytes, reply),
                    _ => self.host.browser.call(self, caller, packet, reply),
                }
            }
            _ => reply.send(self.request(packet)),
        }
    }

    fn dispatch_idb(&self, packet: Packet, reply: Replier) {
        let wire = packet.id;
        let Some(inbox) = self.placements.for_wire(wire) else { return reply.send(Err(SiteError::Disconnected)) };
        let Some(client) = &inbox.storage else { return reply.send(Err(SiteError::Disconnected)) };
        let origin = self.tabs.lock().unwrap().get(&wire).cloned();
        if !origin.as_ref().is_some_and(|origin| client.allows(origin)) { return reply.send(Err(SiteError::Disconnected)); }
        // The worker answers once. A refused submission drops its callback, which fails the request.
        let _ = client.dispatch_idb(packet.bytes, move |result| reply.send(result.map_err(|_| SiteError::Disconnected)));
    }

    fn request(&self, packet: Packet) -> Result<Vec<u8>> {
        use gpu_broker::*;
        use media_broker::*;
        if matches!(packet.kind, CACHE_RESERVE | CACHE_RELEASE) {
            if packet.id != 0 { return Err(invalid()); }
            let amount = u64::from_le_bytes(packet.bytes.try_into().map_err(|_| invalid())?);
            let bytes = usize::try_from(amount).map_err(|_| invalid())?;
            let mut account = self.reserved.lock().unwrap();
            let held = account.as_mut().ok_or(SiteError::Disconnected)?;
            if packet.kind == CACHE_RELEASE {
                *held = held.checked_sub(bytes).ok_or_else(invalid)?;
                self.cache.release(bytes);
                return Ok(Vec::new());
            }
            let total = held.checked_add(bytes).ok_or_else(invalid)?;
            if !self.cache.reserve(bytes) { return Ok(vec![0]); }
            *held = total;
            return Ok(vec![1]);
        }
        if !self.tabs.lock().unwrap().contains_key(&packet.id) { return Err(SiteError::Disconnected); }
        match packet.kind {
            AUTHORIZE => {
                let (id, op) = codec::decode_broker_request(&packet.bytes)?;
                let owner = self.tabs.lock().unwrap().get(&packet.id).cloned().ok_or(SiteError::Disconnected)?;
                let result = self.broker.authorize(self.peer, id, CapabilityBroker::capability_time_ms(), |scope| {
                    let bound = match scope {
                        CapabilityScope::Storage { partition, .. } => partition.origin() == &owner,
                        CapabilityScope::AiMediaTap { frame_id, .. } => frame_id.0 == packet.id,
                        CapabilityScope::WebMcpTool { origin, frame_id, .. }
                        | CapabilityScope::WebNn { origin, frame_id, .. }
                        | CapabilityScope::WindowAi { origin, frame_id, .. } => frame_id.0 == packet.id && origin == &owner,
                        CapabilityScope::Network { origin, .. } | CapabilityScope::GpuSurfacePool { origin, .. }
                        | CapabilityScope::MediaCapture { origin, .. } | CapabilityScope::Clipboard { origin, .. }
                        | CapabilityScope::Downloads { origin } | CapabilityScope::MessagingHub { origin, .. }
                        | CapabilityScope::ServiceWorker { origin, .. } => origin == &owner,
                    };
                    bound && op.permitted_by(scope)
                });
                codec::encode_broker_reply(&result)
            }
            NET_REQUEST => self.network(packet.id, &packet.bytes, None),
            NET_STREAM | NET_PULL | NET_CANCEL => {
                let (stream, bytes) = packet.bytes.split_at_checked(8).ok_or_else(invalid)?;
                let key = (packet.id, u64::from_le_bytes(stream.try_into().unwrap()));
                // The wire's media lifetime sits under this id in the registry.
                if key.1 == MEDIA_LIFETIME { return Err(invalid()); }
                if packet.kind == NET_STREAM {
                    if self.streams.lock().unwrap().contains_key(&key) { return Err(invalid()); }
                    let result = self.network(packet.id, bytes, Some(key));
                    if result.is_err() { self.cancels.lock().unwrap().remove(&key); }
                    return result;
                }
                let mut stream = self.streams.lock().unwrap().remove(&key).ok_or_else(invalid)?;
                if packet.kind == NET_CANCEL {
                    self.cancels.lock().unwrap().remove(&key);
                    return Ok(Vec::new());
                }
                match stream.body.next_chunk() {
                    Ok(Some(chunk)) => {
                        if let Some(held) = &mut stream.document {
                            if held.response.body.len().saturating_add(chunk.len()) > NetLimits::default().max_body_bytes {
                                self.cancels.lock().unwrap().remove(&key);
                                return Err(invalid());
                            }
                            held.response.body.extend_from_slice(&chunk);
                        }
                        // A tab closed during the pull takes its body with it.
                        if self.tabs.lock().unwrap().contains_key(&packet.id) { self.streams.lock().unwrap().insert(key, stream); }
                        Ok(chunk.to_vec())
                    }
                    Ok(None) => {
                        self.cancels.lock().unwrap().remove(&key);
                        if let Some(held) = stream.document {
                            self.documents.lock().unwrap().entry(packet.id).or_default().push(held);
                        }
                        Ok(Vec::new())
                    }
                    Err(e) => {
                        self.cancels.lock().unwrap().remove(&key);
                        Err(crash(e))
                    }
                }
            }
            STORAGE_OP | CACHE_STORAGE_OP | OPFS_OP => {
                let inbox = self.placements.for_wire(packet.id).ok_or(SiteError::Disconnected)?;
                let client = inbox.storage.as_ref().ok_or(SiteError::Disconnected)?;
                let origin = self.tabs.lock().unwrap().get(&packet.id).cloned().ok_or(SiteError::Disconnected)?;
                if !client.allows(&origin) { return Err(SiteError::Disconnected); }
                if matches!(packet.kind, CACHE_STORAGE_OP | OPFS_OP) {
                    let key = client.partition_key(&origin).ok_or(SiteError::Disconnected)?.to_string();
                    if packet.kind == OPFS_OP {
                        let session = inbox.opfs.get_or_init(|| crate::opfs_store::OpfsSession::new(&self.profile, key));
                        return session.exchange(&packet.bytes);
                    }
                    return self.host.services.shared_cache_storage.exchange(key, &packet.bytes);
                }
                client.exchange(&packet.bytes).map_err(|_| SiteError::Disconnected)
            }
            MEDIA_CREATE | MEDIA_CONFIG | MEDIA_PUSH_VIDEO | MEDIA_PUSH_AUDIO | MEDIA_CONTROL | MEDIA_POLL
                | MEDIA_READ_RGBA | MEDIA_CLOSE | MEDIA_DECODE_AAC => self.host.media.request(self, packet),
            GPU_CREATE_DEVICE | GPU_BATCH | GPU_PRESENT | GPU_READBACK | GPU_CLOSE => self.host.gpu.request(self, packet),
            _ => Err(invalid()),
        }
    }

    fn network(&self, wire: u64, bytes: &[u8], stream: Option<StreamKey>) -> Result<Vec<u8>> {
        let limits = NetLimits::default();
        let (method, raw, mut headers, body) = decode_http(bytes, &limits)?;
        let url = Url::parse(&raw).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https") || net::is_blocked_port(&url)
            || !net::is_valid_header_name(&method) || net::is_forbidden_method(&method) { return Err(invalid()); }
        headers.retain(|(name, _)| !matches!(name.to_ascii_lowercase().as_str(),
            "host" | "content-length" | "connection" | "transfer-encoding" | "upgrade" | "proxy-authorization"));
        let origin = self.tabs.lock().unwrap().get(&wire).cloned().ok_or(SiteError::Disconnected)?;
        if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("origin") && v != "null" && *v != origin.to_string()) {
            return Err(invalid());
        }
        let space = self.admit_network(&origin, &url)?;
        let document = self.placements.for_wire(wire).is_some_and(|inbox| {
            let destination = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("sec-fetch-dest")).map(|(_, v)| v.as_str());
            matches!(destination, Some("iframe" | "frame" | "object" | "embed"))
                || destination == Some("document") && !inbox.storage.as_ref().is_some_and(|s| s.allows(&url.origin()))
        });
        let hold = |status| document && !matches!(status, 301 | 302 | 303 | 307 | 308);
        if let Some(key) = stream {
            let cancel = net::CancelToken::new();
            self.cancels.lock().unwrap().insert(key, cancel.clone());
            let mut request = net::StreamRequest::new(method, url.clone());
            request.headers = headers;
            request.body = net::OutgoingBody::Bytes(body.into());
            let res = net::with_initiator(space, || self.net.round_trip_stream(request, cancel)).map_err(crash)?;
            let head = res.head;
            let ip = head.peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
            let out = encode_http(&head.status.to_string(), head.status_text.as_deref().unwrap_or(""), &head.headers, ip.as_bytes())?;
            let document = hold(head.status).then(|| HeldResponse { url, response: RawHttpResponse {
                status: head.status, status_text: head.status_text, headers: head.headers, body: Vec::new(),
            } });
            match self.streams.lock().unwrap().entry(key) {
                std::collections::hash_map::Entry::Vacant(slot) => { slot.insert(ResponseBody { body: res.body, document }); }
                std::collections::hash_map::Entry::Occupied(_) => return Err(invalid()),
            }
            return Ok(out);
        }
        let req = RawHttpRequest { method: method.into(), url, headers, body };
        let res = net::with_initiator(space, || self.net.round_trip(&req, &limits)).map_err(crash)?;
        let out = encode_http(&res.status.to_string(), res.status_text.as_deref().unwrap_or(""), &res.headers, &res.body)?;
        if hold(res.status) {
            self.documents.lock().unwrap().entry(wire).or_default().push(HeldResponse { url: req.url, response: res });
        }
        Ok(out)
    }

    fn claim(&self, wire: u64, url: &Url) -> Result<FetchedDocument> {
        if url.scheme() == "data" {
            let (bytes, content_type) = crate::data_url::parse_data_url_whatwg(&url.as_str(), MAX_PACKET).map_err(crash)?;
            let mime = crate::frames_nav::sniff_mime(Some(&content_type), url);
            return Ok(FetchedDocument { bytes, headers: vec![("Content-Type".into(), content_type.as_str().into())],
                final_url: url.clone(), status: 200, content_type: Some(content_type), mime, timing: None, rest: None });
        }
        let HeldResponse { url, response } = {
            let mut docs = self.documents.lock().unwrap();
            let pending = docs.get_mut(&wire).ok_or_else(invalid)?;
            let index = pending.iter().position(|doc| doc.url.as_str().split('#').next() == url.as_str().split('#').next()).ok_or_else(invalid)?;
            pending.remove(index)
        };
        let header = |name| response.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
        let content_type = header("content-type");
        let encoding = header("content-encoding").unwrap_or_default();
        let bytes = if encoding.is_empty() { response.body } else {
            net::decode::decode_body(response.body, &encoding, NetLimits::default().max_decompressed_bytes).map_err(crash)?
        };
        let mime = crate::frames_nav::sniff_mime(content_type.as_deref(), &url);
        Ok(FetchedDocument { bytes, headers: response.headers, final_url: url, status: response.status, content_type: content_type.map(String::from), mime, timing: None, rest: None })
    }

    fn embed(&self, wire: u64, mut meta: &[u8]) -> Result<()> {
        let mut number = || meta.split_off(..8).and_then(|b| b.first_chunk::<8>()).copied().map(u64::from_le_bytes).ok_or_else(invalid);
        let key = FrameRequestId { navigation: number()?, iframe: number()?, load: number()? };
        let inbox = self.placements.for_wire(wire).ok_or_else(invalid)?;
        let parent = self.tabs.lock().unwrap().get(&wire).cloned().ok_or(SiteError::Disconnected)?;
        let url = Url::parse(std::str::from_utf8(meta).map_err(|_| invalid())?).map_err(|_| invalid())?;
        if url.scheme() == "blob" { return Ok(()); }
        let doc = self.claim(wire, &url)?;
        let pending = crate::session::Pending { url: doc.final_url.clone(), intent: crate::session::Intent::Push,
            restore: None, referrer: None, referrer_policy: Default::default() };
        inbox.put_from_transport(key, parent, SiteLoad::Transfer(Arc::new(NavigationTransfer { pending, response: Ok(doc), started: None })));
        Ok(())
    }
}

enum Outbound {
    Command(SiteCommand, u64),
    WakeIdb(u64),
    /// The transport's own `RequestFullScene`, outside the command window.
    FullScene(u64),
    /// A host media session of `(wire, stream)` woke.
    MediaWake(u64, u64),
    Stop,
}

type Reply = std::result::Result<SiteReply, SiteError>;

struct Link {
    endpoint: Channels,
    authority: Arc<Authority>,
    output: mpsc::Sender<Outbound>,
    events: mpsc::Sender<SiteEvent>,
    replies: Mutex<HashMap<u64, mpsc::Sender<Reply>>>,
    wake: Option<WakeFn>,
    alive: AtomicBool,
    scheduled: AtomicUsize,
    next_id: AtomicU64,
    bulk_received: AtomicU64,
    sandbox: AtomicBool,
    child: Mutex<Option<std::process::Child>>,
    /// Scene frames refused as they arrived, and the live tabs asked for a whole scene since.
    refused_scenes: AtomicU64,
    resyncing: Mutex<HashSet<u64>>,
}

impl Link {
    fn emit(&self, event: SiteEvent) {
        let _ = self.events.send(event);
        if let Some(wake) = &self.wake { wake(); }
    }

    fn stop(&self, reason: Option<String>) {
        if !self.alive.swap(false, Ordering::AcqRel) { return; }
        let process = self.authority.peer.process_incarnation;
        self.authority.broker.revoke_process(process);
        self.authority.gpu.revoke_process(process.0);
        self.authority.host.retire_process(process);
        self.authority.lanes.close();
        if let Some(held) = self.authority.reserved.lock().unwrap().take() {
            self.authority.cache.release(held);
        }
        let cancels = std::mem::take(&mut *self.authority.cancels.lock().unwrap());
        for token in cancels.values() { token.cancel(); }
        if let Some(child) = self.child.lock().unwrap().as_mut() { let _ = child.kill(); }
        self.endpoint.site.shutdown();
        self.endpoint.service.shutdown();
        let _ = self.output.send(Outbound::Stop);
        self.replies.lock().unwrap().clear();
        if let Some(reason) = reason {
            let ids = self.authority.tabs.lock().unwrap().drain().map(|(id, _)| id).collect::<Vec<_>>();
            for tab_id in ids { self.emit(SiteEvent::Crashed { tab_id, reason: reason.clone() }); }
        }
    }

    fn write(&self, commands: mpsc::Receiver<Outbound>, mut init: crate::RendererInitConfig, threshold: u64) -> Result<()> {
        // First use may load codecs and probe the GPU. Keep it off the UI thread.
        self.authority.host.snapshot(&mut init);
        self.endpoint.site.send(Packet::new(INIT, threshold, codec::encode_renderer_init(&init)?))?;
        let mut watches = HashMap::new();
        for msg in commands {
            if !self.alive.load(Ordering::Acquire) { break; }
            let packet = match msg {
                Outbound::Stop => break,
                Outbound::WakeIdb(id) => Packet::new(IDB_WAKE, id, vec![]),
                Outbound::FullScene(tab_id) => Packet::new(COMMAND, 0, codec::encode_command(&SiteCommand::RequestFullScene { tab_id })?),
                Outbound::MediaWake(wire, stream) => Packet::new(media_broker::MEDIA_WAKE, wire, stream.to_le_bytes().to_vec()),
                Outbound::Command(cmd, query) => {
                    if self.scheduled.fetch_sub(1, Ordering::AcqRel) == crate::site_host::INBOX_CAPACITY {
                        if let Some(wake) = &self.wake { wake(); }
                    }
                    match cmd {
                        SiteCommand::OpenTab { tab_id, .. } | SiteCommand::PlaceTab { tab_id, .. } => {
                            if let Some(inbox) = self.authority.placements.for_wire(tab_id) {
                                let mut bytes = vec![];
                                if let Some(storage) = &inbox.storage {
                                    if let Some(key) = storage.key() { bytes = key.to_string().into_bytes(); }
                                    let out = self.output.clone();
                                    let wake = Arc::new(move || { let _ = out.send(Outbound::WakeIdb(tab_id)); });
                                    watches.insert(tab_id, storage.idb_wake(wake));
                                }
                                self.endpoint.site.send(Packet::new(PLACEMENT, tab_id, bytes))?;
                            }
                        }
                        SiteCommand::CloseTab { tab_id } => {
                            let mut registry = self.authority.cancels.lock().unwrap();
                            let keys: Vec<_> = registry.keys().copied().filter(|(wire, _)| *wire == tab_id).collect();
                            let cancelled: Vec<_> = keys.iter().filter_map(|k| registry.remove(k)).collect();
                            drop(registry);
                            for token in cancelled { token.cancel(); }
                            watches.remove(&tab_id);
                            self.authority.documents.lock().unwrap().remove(&tab_id);
                        }
                        _ => {}
                    }
                    Packet::new(if query == 0 { COMMAND } else { QUERY }, query, codec::encode_command(&cmd)?)
                }
            };
            self.endpoint.site.send(packet)?;
        }
        Ok(())
    }

    fn bind_grant_scope(&self, reply: &mut SiteReply) -> Result<()> {
        if let SiteReply::A11yGrant(grants) = reply {
            for grant in grants.iter_mut().flatten() {
                if grant.scope.context_id != 0 { return Err(invalid()); }
                grant.scope = crate::a11y::grant_scope(&self.authority.profile, grant.scope.tab_id);
            }
        }
        Ok(())
    }

    fn resolve_resources(&self, event: &mut SiteEvent) -> Result<()> {
        use crate::{ResourceOp, RuntimeEvent};
        let (wire, ops) = match event {
            SiteEvent::Resources { tab_id, ops, .. } => (*tab_id, ops.as_mut_slice()),
            SiteEvent::Runtime { tab_id, event: RuntimeEvent::Resource(op) } => (*tab_id, std::slice::from_mut(op)),
            _ => return Ok(()),
        };
        for op in ops {
            match op {
                ResourceOp::PutVideoFrame { frame, .. } => self.authority.host.media.resolve(&self.authority, wire, frame)?,
                ResourceOp::PutCanvasGpu { surface, .. } => self.authority.host.gpu.resolve(&self.authority, wire, surface)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// A refused scene costs its frame the scene only. Its tab is asked for a whole scene once,
    /// until one of its scenes arrives sound, as a whole scene refused too would be again.
    fn scene_arrived(&self, event: &SiteEvent, refused: Option<u64>) {
        match (refused, event) {
            (Some(tab_id), _) => {
                self.refused_scenes.fetch_add(1, Ordering::Relaxed);
                // Only a live tab is asked, so a site cannot grow the set; `CloseTab` empties it.
                let tabs = self.authority.tabs.lock().unwrap();
                if tabs.contains_key(&tab_id) && self.resyncing.lock().unwrap().insert(tab_id) {
                    let _ = self.output.send(Outbound::FullScene(tab_id));
                }
            }
            (None, SiteEvent::Frame(crate::CommittedFrame { tab_id, scene: Some(_), .. }))
                if self.refused_scenes.load(Ordering::Relaxed) != 0 => { self.resyncing.lock().unwrap().remove(tab_id); }
            _ => {}
        }
    }

    fn read(&self) -> Result<()> {
        use media_broker::{MEDIA_DROP, MEDIA_LIFETIME};
        // The scene frame of the event that follows it.
        let mut scene = None;
        loop {
            let Packet { kind, id, bytes } = self.endpoint.site.receive()?;
            if bytes.len() > BULK_THRESHOLD { self.bulk_received.fetch_add(bytes.len() as u64, Ordering::Relaxed); }
            if scene.is_some() && kind != EVENT { return Err(invalid()); }
            match kind {
                READY => self.sandbox.store(id == 1, Ordering::Release),
                SCENE => scene = Some(bytes),
                EVENT => {
                    let (mut event, refused) = codec::decode_event_with_scene(&bytes, scene.take().as_deref())?;
                    self.scene_arrived(&event, refused);
                    self.resolve_resources(&mut event)?;
                    if let SiteEvent::QueryReply { reply, .. } = &mut event { self.bind_grant_scope(reply)?; }
                    if let SiteEvent::Crashed { reason, .. } = event { return Err(SiteError::Crashed(reason)); }
                    if let SiteEvent::Navigate { tab_id, load: SiteLoad::Transfer(t), .. } = &mut event {
                        if let Some(inbox) = self.authority.placements.for_wire(*tab_id) {
                            let transfer = Arc::make_mut(t);
                            if let Ok(doc) = &transfer.response {
                                let held = self.authority.claim(*tab_id, &doc.final_url)?;
                                transfer.response = Ok(held);
                            }
                            inbox.record_from_transport(transfer.response.clone());
                        }
                    }
                    self.emit(event);
                }
                NET_CANCEL => {
                    let stream = u64::from_le_bytes(bytes.try_into().map_err(|_| invalid())?);
                    // The wire's media lifetime is the host's to end, never the site's.
                    let token = if stream == MEDIA_LIFETIME { None } else { self.authority.cancels.lock().unwrap().remove(&(id, stream)) };
                    if let Some(token) = token { token.cancel(); }
                }
                MEDIA_DROP => self.authority.host.media.dropped(&self.authority, id, &bytes)?,
                EMBED => {
                    if self.authority.tabs.lock().unwrap().contains_key(&id) { self.authority.embed(id, &bytes)?; }
                }
                REPLY => {
                    let mut reply = codec::decode_reply(&bytes)?;
                    self.bind_grant_scope(&mut reply)?;
                    if let Some(tx) = self.replies.lock().unwrap().remove(&id) {
                        let _ = tx.send(match reply { SiteReply::Error(e) => Err(e), r => Ok(r) });
                    }
                }
                _ => return Err(invalid()),
            }
        }
    }

    fn broker(&self) -> Result<()> {
        self.authority.serve(self.endpoint.service.clone(), &self.alive)
    }
}

impl Authority {
    fn serve(self: &Arc<Self>, pipe: Arc<dyn Port>, alive: &AtomicBool) -> Result<()> {
        let replies = Arc::new(ServiceReplies { pipe, pending: Mutex::default() });
        let served = (|| {
            for seq in 1..=u64::MAX {
                let packet = replies.pipe.receive()?;
                if !alive.load(Ordering::Acquire) { break; }
                {
                    let live = self.tabs.lock().unwrap();
                    self.streams.lock().unwrap().retain(|(id, _), _| live.contains_key(id));
                }
                replies.pending.lock().unwrap().insert(seq, packet.id);
                // A failed write closes the pipe, which ends this loop at the next receive.
                let out = replies.clone();
                self.dispatch(packet, Replier::new(move |result| {
                    if out.send(seq, result).is_err() { out.pipe.shutdown(); }
                }));
            }
            Ok(())
        })();
        self.lanes.close();
        served
    }
}

pub(crate) struct Endpoint {
    link: Arc<Link>,
    events: Mutex<mpsc::Receiver<SiteEvent>>,
}

impl Drop for Endpoint {
    fn drop(&mut self) { self.link.stop(None); }
}

impl Endpoint {
    pub(crate) fn attach(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>, net: Arc<dyn NetTransport>, endpoint: Channels, child: Option<std::process::Child>)
        -> Result<Self>
    {
        let init = config.services.config.renderer_init();
        let threshold = config.unresponsive_threshold.as_millis().try_into().unwrap_or(u64::MAX);
        let (output, commands) = mpsc::channel();
        let (events, rx) = mpsc::channel();
        let net = config.services.host_transport(net);
        let host = match config.services.endpoint {
            ServiceEndpoint::Host(host) => host,
            _ => Arc::new(HostTransportServices::new(config.services.config.host_services(), None)),
        };
        let policy = services_broker::Policy::new(&config.services.config);
        let wakes = output.clone();
        let media_wake: media_broker::MediaWake = Arc::new(move |wire, stream| { let _ = wakes.send(Outbound::MediaWake(wire, stream)); });
        let authority = Arc::new(Authority::new(peer, broker, gpu, net, host, config.services.frame_placements,
            config.services.config.profile_id, config.services.cache_budget, policy, media_wake));
        let link = Arc::new(Link {
            endpoint, authority, output, events, wake: config.ui_wake, scheduled: AtomicUsize::new(0),
            replies: Mutex::default(), alive: AtomicBool::new(true), next_id: AtomicU64::new(1),
            child: Mutex::new(child), bulk_received: AtomicU64::default(), sandbox: AtomicBool::default(),
            refused_scenes: AtomicU64::default(), resyncing: Mutex::default(),
        });
        let result = Self { link: link.clone(), events: Mutex::new(rx) };
        let reader = link.clone();
        let listener = thread::Builder::new().name("renderer-events".into()).spawn(move || {
            let error = reader.read().err().unwrap_or(SiteError::Disconnected);
            reader.stop(Some(error.to_string()));
            let child = reader.child.lock().unwrap().take();
            if let Some(mut child) = child {
                // A concurrent close may still be waking the broker. Never
                // wait for process death while holding the UI's kill handle.
                let _ = child.kill();
                let _ = child.wait();
            }
        });
        if let Err(e) = listener {
            // No reaper could start. The child is still waiting for INIT.
            if let Some(mut child) = link.child.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(crash(e));
        }
        let writer = link.clone();
        thread::Builder::new().name("renderer-commands".into()).spawn(move || {
            if let Err(e) = writer.write(commands, init, threshold) { writer.stop(Some(e.to_string())); }
        }).map_err(crash)?;
        thread::Builder::new().name("renderer-broker".into()).spawn(move || {
            if let Err(e) = link.broker() { link.stop(Some(e.to_string())); }
        }).map_err(crash)?;
        if let Some(timezone) = config.services.timezone {
            result.enqueue(SiteCommand::SetTimezone { timezone: Some(timezone) }, 0)?;
        }
        Ok(result)
    }

    pub(crate) fn enqueue(&self, mut cmd: SiteCommand, query: u64) -> Result<()> {
        if !self.is_alive() { return Err(SiteError::Disconnected); }
        if matches!(cmd, SiteCommand::Terminate) { self.terminate(); return Ok(()); }
        if let SiteCommand::Query { tab_id, query: SiteQuery::A11yExecuteGranted { grant }, .. } = &mut cmd {
            if grant.scope != crate::a11y::grant_scope(&self.link.authority.profile, *tab_id) { return Err(invalid()); }
            grant.scope.context_id = 0;
        }
        // Match the native site's command window. Closing a tab must always get through.
        let close = matches!(cmd, SiteCommand::CloseTab { .. });
        // A refused send must not mask the writer's full-to-writable transition.
        self.link.scheduled.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (close || n < crate::site_host::INBOX_CAPACITY).then_some(n + 1)
        }).map_err(|_| SiteError::Busy)?;
        match cmd {
            SiteCommand::PlaceTab { tab_id, .. } | SiteCommand::OpenTab { tab_id, .. } => {
                // Only a command from the host can install an origin. URLs in a
                // renderer RPC name a destination, never the issuing principal.
                let origin = match self.link.authority.placements.for_wire(tab_id) {
                    Some(inbox) => inbox.storage.as_ref().and_then(StorageClient::origin),
                    None => match &cmd {
                        SiteCommand::PlaceTab { load, history, .. } => load.url(history).and_then(|u| Url::parse(&u).ok()),
                        SiteCommand::OpenTab { url, .. } => Url::parse(url).ok(),
                        _ => None,
                    }.map(|url| url.origin()),
                }.unwrap_or_else(Origin::opaque);
                let file = match &cmd {
                    SiteCommand::PlaceTab { load, history, .. } => load.url(history).is_some_and(|u| u.starts_with("file:")),
                    SiteCommand::OpenTab { url, .. } => url.starts_with("file:"),
                    _ => false,
                };
                let mut tabs = self.link.authority.tabs.lock().unwrap();
                if !self.is_alive() { return Err(SiteError::Disconnected); }
                tabs.insert(tab_id, origin);
                let mut files = self.link.authority.files.lock().unwrap();
                if file { files.insert(tab_id); } else { files.remove(&tab_id); }
            }
            SiteCommand::CloseTab { tab_id } => {
                let authority = &self.link.authority;
                authority.tabs.lock().unwrap().remove(&tab_id);
                self.link.resyncing.lock().unwrap().remove(&tab_id);
                authority.activation.lock().unwrap().remove(&tab_id);
                authority.files.lock().unwrap().remove(&tab_id);
                authority.host.hubs.retire_wire(authority.peer.process_incarnation.0, tab_id);
                authority.host.browser.retire_wire(authority.peer.process_incarnation, tab_id);
            }
            SiteCommand::Page { tab_id, cmd: wt::PageCommand::Input(ref input) } if activates(input) => {
                self.link.authority.activation.lock().unwrap().insert(tab_id, Instant::now());
            }
            _ => {}
        }
        self.link.output.send(Outbound::Command(cmd, query)).map_err(|_| SiteError::Disconnected)
    }

    pub(crate) fn query(&self, tab_id: u64, query: SiteQuery, timeout: Duration) -> Reply {
        let id = self.link.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.link.replies.lock().unwrap().insert(id, tx);
        let millis = timeout.as_millis().max(1).try_into().unwrap_or(u64::MAX);
        let result = self.enqueue(SiteCommand::Query { req_id: id, tab_id, query }, millis)
            .and_then(|_| rx.recv_timeout(timeout).map_err(|e| match e {
                mpsc::RecvTimeoutError::Disconnected => SiteError::Disconnected,
                mpsc::RecvTimeoutError::Timeout => SiteError::Timeout,
            })?);
        self.link.replies.lock().unwrap().remove(&id);
        result
    }

    pub(crate) fn disconnect(&self) { self.link.endpoint.site.shutdown(); }
    pub(crate) fn try_recv(&self) -> Option<SiteEvent> { self.events.lock().unwrap().try_recv().ok() }
    pub(crate) fn terminate(&self) { self.link.stop(None); }
    pub(crate) fn is_alive(&self) -> bool { self.link.alive.load(Ordering::Acquire) }
    pub(crate) fn bulk_received(&self) -> u64 { self.link.bulk_received.load(Ordering::Relaxed) }
    pub(crate) fn refused_scenes(&self) -> u64 { self.link.refused_scenes.load(Ordering::Relaxed) }
}

macro_rules! transport {
    ($name:ident) => {
        pub struct $name(pub(crate) crate::process_transport::Endpoint);

        impl $name {
            pub fn bulk_bytes_received(&self) -> u64 { self.0.bulk_received() }

            /// Scene frames refused as they arrived: corrupt, past the scene limits, or not their frame's.
            pub fn refused_scenes(&self) -> u64 { self.0.refused_scenes() }

            pub fn standalone(config: crate::SiteTransportConfig) -> std::result::Result<Self, crate::SiteError> {
                let peer = crate::process_transport::standalone_peer();
                Self::spawn(config, peer, std::sync::Arc::default(),
                    std::sync::Arc::new(makepad_web_types::gpu_surface::InMemorySurfaceBroker::new()))
            }
        }

        impl crate::SiteTransport for $name {
            fn send(&self, cmd: crate::SiteCommand) -> std::result::Result<(), crate::SiteError> { self.0.enqueue(cmd, 0) }
            fn try_recv(&self) -> Option<crate::SiteEvent> { self.0.try_recv() }
            fn query_sync(&self, id: u64, query: crate::SiteQuery, timeout: std::time::Duration)
                -> std::result::Result<crate::SiteReply, crate::SiteError> { self.0.query(id, query, timeout) }
            fn is_alive(&self) -> bool { self.0.is_alive() }
            fn terminate(&self) { self.0.terminate(); }
            fn terminate_detached(&mut self) { self.0.terminate(); }
        }
    };
}

pub(crate) use transport;
transport!(ProcessSiteTransport);

pub(crate) fn standalone_peer() -> AuthenticatedPeer {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    AuthenticatedPeer { context_id: BrowserContextId(id), process_incarnation: ProcessIncarnation(id) }
}

/// Assign a fresh incarnation to each site, including replacements after a crash.
pub fn site_peer(context_id: BrowserContextId) -> AuthenticatedPeer {
    AuthenticatedPeer { context_id, ..standalone_peer() }
}

pub(crate) fn loopback(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
    gpu: Arc<dyn GpuSurfaceBroker>, host: Channels, renderer: Channels) -> Result<Endpoint>
{
    thread::Builder::new().name("renderer-loopback".into()).spawn(move || {
        let _ = run_renderer(renderer, false);
    }).map_err(crash)?;
    Endpoint::attach(config, peer, broker, gpu, Arc::new(net::TcpTransport::default()), host, None)
}

pub(crate) fn run_renderer(channels: Channels, sandboxed: bool) -> Result<()> {
    let Channels { site, service } = channels;
    let Packet { kind: INIT, id, bytes } = site.receive()? else { return Err(invalid()) };
    let init = codec::decode_renderer_init(&bytes)?;
    let (pump, bodies) = mpsc::channel::<BodyPump>();
    let (cancel, canceled) = mpsc::channel();
    thread::Builder::new().name("renderer-bodies".into()).spawn(move || {
        for body in bodies { body.transfer(); }
    }).map_err(crash)?;
    let (media, dropped) = media_broker::SiteMedia::new(thread::current());
    let broker = Arc::new(Client { wire: 0, service: Service::new(service)?,
        next_stream: Arc::new(AtomicU64::new(1)), pump, cancel, runner: thread::current(), media });
    let services = BrowserServicesHandle::sandboxed(init, ServiceEndpoint::Renderer(broker.clone()));
    let placements = services.frame_placements.clone();
    let mut config = SiteTransportConfig::new(crate::SiteKey("isolated".into()), services);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if sandboxed { config.services.config.random_bytes = sandbox::random; }
    config.unresponsive_threshold = Duration::from_millis(id);
    let runner = thread::current();
    let wake = runner.clone();
    config.ui_wake = Some(Arc::new(move || wake.unpark()));
    let mut worker = ThreadSiteTransport::spawn(config, font_broker::measurer(&broker))?;
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = site.clone();
    thread::Builder::new().name("renderer-inbox".into()).spawn(move || {
        while let Ok(packet) = reader.receive() {
            if tx.send(packet).is_err() { break; }
            runner.unpark();
        }
        drop(tx);
        runner.unpark();
    }).map_err(crash)?;
    let mut inboxes = HashMap::<u64, Arc<FrameResponses>>::new();
    let mut pending_reply = None;
    site.send(Packet::new(READY, u64::from(sandboxed), vec![]))?;
    loop {
        while let Ok((wire, stream)) = canceled.try_recv() {
            site.send(Packet::new(NET_CANCEL, wire, stream.to_le_bytes().to_vec()))?;
        }
        while let Some(event) = worker.try_recv() {
            if let SiteEvent::EmbeddedFrames { tab_id, frames, .. } = &event {
                if let Some(inbox) = inboxes.get(tab_id) {
                    for frame in frames {
                        if let Some((_, SiteLoad::Transfer(load))) = inbox.take_for_transport(frame.request) {
                            let key = frame.request;
                            let mut bytes = Vec::new();
                            for value in [key.navigation, key.iframe, key.load] { bytes.extend(value.to_le_bytes()); }
                            bytes.extend(load.destination().as_str().as_bytes());
                            site.send(Packet::new(EMBED, *tab_id, bytes))?;
                        }
                    }
                }
            }
            send_event(&*site, &event)?;
        }
        // Behind the events, so a release never overtakes the frame that names its picture.
        media_broker::send_dropped(&*site, &dropped)?;
        // A synchronous caller must see all events published by its turn
        // before consuming the reply, just like the thread transport.
        if let Some(reply) = pending_reply.take() { site.send(reply)?; }
        if !worker.is_alive() { return Err(SiteError::Disconnected); }
        // This loop is the only sender. Leave the next packet in the pipe
        // while the inbox is full. A drain or another event wakes us.
        if !worker.has_capacity() { thread::park(); continue; }
        let packet = match rx.try_recv() {
            Ok(packet) => packet,
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => { thread::park(); continue; }
        };
        match packet.kind {
            PLACEMENT => {
                let client = Client { wire: packet.id, ..(*broker).clone() };
                let storage = if packet.bytes.is_empty() { None } else {
                    let raw = std::str::from_utf8(&packet.bytes).map_err(|_| invalid())?;
                    Some(client.storage(net::origin::StorageKey::parse(raw).ok_or_else(invalid)?))
                };
                inboxes.insert(packet.id, placements.register_remote(packet.id, storage));
            }
            IDB_WAKE => {
                if let Some(engine) = inboxes.get(&packet.id).and_then(|inbox| inbox.storage.as_ref())
                    .and_then(StorageClient::bound_idb) { engine.notify_clients(); }
            }
            COMMAND => {
                let command = codec::decode_command(&packet.bytes)?;
                if let SiteCommand::CloseTab { tab_id } = command {
                    inboxes.remove(&tab_id);
                    placements.remove(tab_id);
                }
                worker.send(command)?;
            }
            QUERY => {
                let SiteCommand::Query { req_id, tab_id, query } = codec::decode_command(&packet.bytes)? else { return Err(invalid()) };
                let reply = worker.query_sync(tab_id, query, Duration::from_millis(packet.id)).unwrap_or_else(SiteReply::Error);
                pending_reply = Some(Packet::new(REPLY, req_id, codec::encode_reply(&reply)?));
            }
            media_broker::MEDIA_WAKE => broker.media.wake(packet.id, &packet.bytes)?,
            _ => return Err(invalid()),
        }
    }
    worker.terminate_detached();
    Ok(())
}

/// Sends an event, after the scene frame of a frame that carries one. A scene with no wire form
/// goes as an empty scene frame: the host refuses it and asks the tab for a whole scene.
fn send_event(site: &dyn Port, event: &SiteEvent) -> Result<()> {
    let bytes = codec::encode_event(event)?;
    match codec::encode_event_scene(event) {
        Ok(Some(scene)) => site.send(Packet::new(SCENE, 0, scene))?,
        Ok(None) => {}
        Err(_) => site.send(Packet::new(SCENE, 0, Vec::new()))?,
    }
    site.send(Packet::new(EVENT, 0, bytes))
}

impl ProcessSiteTransport {
    pub fn spawn(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>) -> Result<Self>
    {
        Self::spawn_with_network(config, peer, broker, gpu, Arc::new(net::TcpTransport::default()))
    }

    pub fn spawn_with_network(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>, network: Arc<dyn NetTransport>) -> Result<Self>
    {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut worker = std::process::Command::new(std::env::current_exe().map_err(crash)?);
            worker.env_clear();
            Self::launch(config, peer, broker, gpu, network, worker)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (config, peer, broker, gpu, network);
            Err(crash("no desktop renderer sandbox on this target"))
        }
    }

    /// Embedders with their own executable entrypoint provide its command
    /// prefix. The worker must call run_site_worker before starting the UI.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn launch(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>, network: Arc<dyn NetTransport>, mut worker: std::process::Command) -> Result<Self>
    {
        let (host, control) = unix::prepare(None)?;
        let child = worker.arg("--web-site-worker").stdin(std::process::Stdio::from(control))
            .stdout(std::process::Stdio::null()).spawn().map_err(crash)?;
        Endpoint::attach(config, peer, broker, gpu, network, host, Some(child)).map(Self)
    }

    pub fn sandbox_active(&self) -> bool { self.0.link.sandbox.load(Ordering::Acquire) }

    pub fn worker_pid(&self) -> Option<u32> {
        self.0.link.child.lock().unwrap().as_ref().map(std::process::Child::id)
    }

    pub fn kill(&self) -> Result<()> {
        self.0.link.child.lock().unwrap().as_mut().ok_or(SiteError::Disconnected)?.kill().map_err(crash)
    }
}

/// Call before creating any UI state or starting any browser services.
pub fn run_site_worker_if_requested() {
    if !std::env::args_os().skip(1).any(|s| s == "--web-site-worker") { return; }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match run_site_worker(|| {}) {
        Ok(()) => std::process::exit(0),
        Err(e) => eprintln!("isolated site worker: {e}"),
    }
    std::process::exit(1)
}

/// The hook runs under the final sandbox before any renderer data is read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn run_site_worker(after_sandbox: impl FnOnce()) -> Result<()> {
    unix::run_child(after_sandbox)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
pub(crate) mod unix {
    use super::*;
    use crate::site_wire::{SITE_WIRE_MAGIC, SITE_WIRE_VERSION};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;

    struct Bulk {
        slot: File,
        control: UnixStream,
        producer: bool,
        handoff: Mutex<Option<[UnixStream; 2]>>,
        sequence: AtomicU64,
    }

    struct Stream {
        io: UnixStream,
        bulk: Option<Bulk>,
        // Last field drops only after the socket, control and slot descriptors.
        _retirement: Option<mpsc::Sender<()>>,
    }

    impl Port for Stream {
        fn send(&self, packet: Packet) -> Result<()> {
            let Packet { kind, id, mut bytes } = packet;
            if bytes.len() > MAX_PACKET { return Err(invalid()); }
            if kind == INIT {
                let b = self.bulk.as_ref().ok_or_else(invalid)?;
                let handles = b.handoff.lock().unwrap().take().ok_or_else(invalid)?;
                // Keep both worker ends live until the peer has accepted its
                // descriptors. Never post INIT to a socket still in transit.
                let mut credit = [0];
                (&b.control).read_exact(&mut credit).map_err(|e| crash(format!("descriptor handoff: {e}")))?;
                if credit[0] != SITE_WIRE_VERSION { return Err(invalid()); }
                drop(handles);
            }
            let bulk = self.bulk.as_ref().filter(|b| b.producer && bytes.len() > BULK_THRESHOLD);
            if let Some(b) = bulk {
                b.slot.write_all_at(&bytes, 0).map_err(crash)?;
                bytes = bulk_header(&bytes, b.sequence.fetch_add(1, Ordering::Relaxed))?;
            }
            let mut socket = &self.io;
            let mut header = [SITE_WIRE_MAGIC, SITE_WIRE_VERSION, kind, u8::from(bulk.is_some()),
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            header[4..12].copy_from_slice(&id.to_le_bytes());
            header[12..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            socket.write_all(&header).and_then(|_| socket.write_all(&bytes)).map_err(crash)?;
            if let Some(b) = bulk {
                // Acknowledgment transfers the sole slot back to the producer.
                let mut ack = [0; 1];
                (&b.control).read_exact(&mut ack).map_err(crash)?;
                if ack[0] != 1 { return Err(invalid()); }
            }
            Ok(())
        }

        fn receive(&self) -> Result<Packet> {
            let mut socket = &self.io;
            let mut header = [0; 16];
            socket.read_exact(&mut header).map_err(|e| crash(format!("{} header: {e}", if self.bulk.is_some() { "site" } else { "broker" })))?;
            if header[0] != SITE_WIRE_MAGIC || header[1] != SITE_WIRE_VERSION || header[3] > 1 { return Err(invalid()); }
            let id = u64::from_le_bytes(header[4..12].try_into().unwrap());
            let len = u32::from_le_bytes(header[12..].try_into().unwrap()) as usize;
            if len > MAX_PACKET { return Err(invalid()); }
            let mut bytes = vec![0; len];
            socket.read_exact(&mut bytes).map_err(crash)?;
            if header[3] == 1 {
                let b = self.bulk.as_ref().filter(|b| !b.producer).ok_or_else(invalid)?;
                let n = codec::decode_bulk_header(&bytes)?.byte_len;
                if n > MAX_PACKET as u64 || n <= BULK_THRESHOLD as u64 { return Err(invalid()); }
                let mut owned = vec![0; n as usize];
                b.slot.read_exact_at(&mut owned, 0).map_err(crash)?;
                check_bulk(&bytes, &owned, b.sequence.fetch_add(1, Ordering::Relaxed))?;
                bytes = owned;
                (&b.control).write_all(&[1]).map_err(crash)?;
            }
            Ok(Packet::new(header[2], id, bytes))
        }

        fn shutdown(&self) {
            let _ = self.io.shutdown(std::net::Shutdown::Both);
            if let Some(b) = &self.bulk { let _ = b.control.shutdown(std::net::Shutdown::Both); }
        }
    }

    fn channels(site: UnixStream, service: UnixStream, control: UnixStream, slot: File, handoff: Option<[UnixStream; 2]>,
        retirement: Option<mpsc::Sender<()>>) -> Channels {
        let bulk = Some(Bulk { slot, control, producer: handoff.is_none(), handoff: Mutex::new(handoff), sequence: AtomicU64::new(1) });
        Channels { site: Arc::new(Stream { io: site, bulk, _retirement: retirement.clone() }),
            service: Arc::new(Stream { io: service, bulk: None, _retirement: retirement }) }
    }

    pub(crate) fn prepare(retirement: Option<mpsc::Sender<()>>) -> Result<(Channels, OwnedFd)> {
        let (control, other) = sandbox::socket_pair().map_err(crash)?;
        let (site, worker) = UnixStream::pair().map_err(crash)?;
        let (service, client) = UnixStream::pair().map_err(crash)?;
        let slot = sandbox::bulk_file().map_err(crash)?;
        sandbox::send_descriptors(&control, [worker.as_raw_fd(), client.as_raw_fd(), slot.as_raw_fd()]).map_err(crash)?;
        Ok((channels(site, service, control, slot, Some([worker, client]), retirement), other.into()))
    }

    pub(crate) fn accept(fd: OwnedFd, retirement: Option<mpsc::Sender<()>>) -> Result<Channels> {
        let control = UnixStream::from(fd);
        let [site, service, slot] = sandbox::receive_descriptors(&control).map_err(crash)?;
        (&control).write_all(&[SITE_WIRE_VERSION]).map_err(crash)?;
        Ok(channels(site.into(), service.into(), control, slot.into(), None, retirement))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn run_child(after_sandbox: impl FnOnce()) -> Result<()> {
        use std::os::fd::AsFd;
        let channels = accept(std::io::stdin().as_fd().try_clone_to_owned().map_err(crash)?, None)?;
        // Seed the URL parser's process nonce before the sandbox denies
        // access to the OS random device. No page data has been read yet.
        let _ = Origin::opaque();
        sandbox::enter().map_err(crash)?;
        after_sandbox();
        run_renderer(channels, true)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
#[allow(unsafe_code)]
mod sandbox {
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    // Darwin uses socklen_t for cmsg_len and msg_controllen, Linux uses size_t.
    #[cfg(target_os = "macos")]
    type Count = u32;
    #[cfg(not(target_os = "macos"))]
    type Count = usize;
    #[cfg(target_os = "macos")]
    const SOCKET: i32 = 0xffff;
    #[cfg(not(target_os = "macos"))]
    const SOCKET: i32 = 1;

    #[repr(C)]
    struct IoVec { base: *mut u8, len: usize }
    #[repr(C)]
    struct Rights { len: Count, level: i32, kind: i32, fds: [i32; 4] }
    #[repr(C)]
    struct Message {
        name: *mut u8,
        name_len: u32,
        vec: *mut IoVec,
        vec_len: Count,
        control: *mut Rights,
        control_len: Count,
        flags: i32,
    }

    extern "C" {
        fn sendmsg(fd: i32, msg: *const Message, flags: i32) -> isize;
        fn recvmsg(fd: i32, msg: *mut Message, flags: i32) -> isize;
        #[cfg(not(target_os = "macos"))]
        fn socketpair(domain: i32, kind: i32, protocol: i32, out: *mut i32) -> i32;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        fn getentropy(buf: *mut u8, len: usize) -> i32;
    }

    pub fn socket_pair() -> io::Result<(UnixStream, UnixStream)> {
        #[cfg(target_os = "macos")]
        {
            // Darwin lacks AF_UNIX SOCK_SEQPACKET. One-byte credits also
            // work over a stream, which detects death before descriptor ACK.
            UnixStream::pair()
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut pair = [-1; 2];
            // SAFETY: socketpair initializes exactly two fresh descriptors on success.
            if unsafe { socketpair(1, 5 | 0o2000000, 0, pair.as_mut_ptr()) } != 0 { return Err(io::Error::last_os_error()); }
            // SAFETY: the two descriptors above are uniquely owned and have packet semantics.
            Ok(unsafe { (UnixStream::from_raw_fd(pair[0]), UnixStream::from_raw_fd(pair[1])) })
        }
    }

    fn descriptors(control: &UnixStream, outgoing: Option<[i32; 3]>) -> io::Result<Vec<OwnedFd>> {
        let mut version = crate::site_wire::SITE_WIRE_VERSION;
        let mut vec = IoVec { base: &mut version, len: 1 };
        let offset = std::mem::offset_of!(Rights, fds);
        let len = (offset + 12) as Count;
        // On Linux the trailing alignment can hold one more descriptor.
        let space = (len as usize).next_multiple_of(std::mem::size_of::<Count>()) as Count;
        let mut rights = Rights { len, level: SOCKET, kind: 1, fds: [-1; 4] };
        if let Some(fds) = outgoing { rights.fds[..3].copy_from_slice(&fds); }
        let mut msg = Message { name: std::ptr::null_mut(), name_len: 0, vec: &mut vec, vec_len: 1,
            control: &mut rights, control_len: space, flags: 0 };
        #[cfg(not(target_os = "macos"))]
        let (flags, truncated) = (0x40000000, 8); // MSG_CMSG_CLOEXEC, MSG_CTRUNC
        #[cfg(target_os = "macos")]
        let (flags, truncated) = (0, 0x20);
        // SAFETY: msg, the aligned SCM_RIGHTS buffer and one-byte iovec are
        // live for both calls. No pointer is retained by the kernel.
        let received = unsafe {
            if outgoing.is_some() { sendmsg(control.as_raw_fd(), &msg, 0) }
            else { recvmsg(control.as_raw_fd(), &mut msg, flags) }
        };
        if received < 0 { return Err(io::Error::last_os_error()); }
        let mut installed = Vec::new();
        if outgoing.is_none() && rights.level == SOCKET && rights.kind == 1 {
            let count = (msg.control_len.min(rights.len) as usize).saturating_sub(offset) / 4;
            for fd in rights.fds.into_iter().take(count).filter(|fd| *fd >= 0) {
                // SAFETY: the kernel installed these SCM_RIGHTS descriptors
                // once. Take ownership even on protocol/version failure.
                installed.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
        if received != 1 || version != crate::site_wire::SITE_WIRE_VERSION || msg.control_len < len
            || rights.len != len || msg.flags & truncated != 0 || outgoing.is_none() && installed.len() != 3 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid site bootstrap"));
        }
        #[cfg(target_os = "macos")]
        for fd in &installed {
            extern "C" { fn fcntl(fd: i32, cmd: i32, ...) -> i32; }
            // SAFETY: F_SETFD borrows a live descriptor and takes an integer FD_CLOEXEC flag.
            if unsafe { fcntl(fd.as_raw_fd(), 2, 1) } < 0 { return Err(io::Error::last_os_error()); }
        }
        Ok(installed)
    }

    pub fn send_descriptors(control: &UnixStream, fds: [i32; 3]) -> io::Result<()> {
        descriptors(control, Some(fds)).map(|_| ())
    }

    pub fn receive_descriptors(control: &UnixStream) -> io::Result<[OwnedFd; 3]> {
        descriptors(control, None)?.try_into().map_err(|_| io::ErrorKind::InvalidData.into())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn random(buf: &mut [u8]) -> io::Result<()> {
        for chunk in buf.chunks_mut(256) {
            // SAFETY: each output slice is writable and fits getentropy's 256-byte limit.
            if unsafe { getentropy(chunk.as_mut_ptr(), chunk.len()) } != 0 { return Err(io::Error::last_os_error()); }
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn bulk_file() -> io::Result<File> {
        extern "C" {
            fn memfd_create(name: *const i8, flags: u32) -> i32;
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        // SAFETY: the label is static, NUL-terminated. CLOEXEC | ALLOW_SEALING.
        let fd = unsafe { memfd_create(c"renderer".as_ptr().cast(), 3) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        // SAFETY: memfd_create returned a new descriptor with no other owner.
        let slot = unsafe { File::from_raw_fd(fd) };
        slot.set_len(super::MAX_PACKET as u64)?;
        // SAFETY: F_ADD_SEALS takes an integer mask. Prevent growing/shrinking the slot.
        if unsafe { fcntl(fd, 1033, 7) } < 0 { return Err(io::Error::last_os_error()); }
        Ok(slot)
    }

    #[cfg(target_os = "macos")]
    pub fn bulk_file() -> io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut nonce = [0; 16];
        random(&mut nonce)?;
        let path = std::env::temp_dir().join(format!("site-{:032x}", u128::from_le_bytes(nonce)));
        let slot = File::options().create_new(true).mode(0o600).read(true).write(true).open(&path)?;
        std::fs::remove_file(path)?;
        slot.set_len(super::MAX_PACKET as u64)?;
        Ok(slot)
    }

    /// An image holding `bytes` that no descriptor can change any more: a memfd sealed
    /// against writes, growth and shrinking.
    #[cfg(not(target_os = "macos"))]
    pub fn sealed_file(bytes: &[u8]) -> io::Result<File> {
        use std::io::Write;
        extern "C" {
            fn memfd_create(name: *const i8, flags: u32) -> i32;
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        // SAFETY: the label is static, NUL-terminated. CLOEXEC | ALLOW_SEALING.
        let fd = unsafe { memfd_create(c"site-fonts".as_ptr().cast(), 3) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        // SAFETY: memfd_create returned a new descriptor with no other owner.
        let mut image = unsafe { File::from_raw_fd(fd) };
        image.write_all(bytes)?;
        // SAFETY: F_ADD_SEALS takes an integer mask: SEAL | SHRINK | GROW | WRITE.
        if unsafe { fcntl(fd, 1033, 15) } < 0 { return Err(io::Error::last_os_error()); }
        Ok(image)
    }

    /// An image holding `bytes` of which only a read-only descriptor stays open, its name gone.
    #[cfg(target_os = "macos")]
    pub fn sealed_file(bytes: &[u8]) -> io::Result<File> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut nonce = [0; 16];
        random(&mut nonce)?;
        let path = std::env::temp_dir().join(format!("site-fonts-{:032x}", u128::from_le_bytes(nonce)));
        let mut writer = File::options().create_new(true).mode(0o600).write(true).open(&path)?;
        let image = writer.write_all(bytes).and_then(|_| File::open(&path));
        std::fs::remove_file(&path)?;
        image
    }

    #[cfg(target_os = "macos")]
    pub fn enter() -> io::Result<()> {
        use std::ffi::{c_char, CStr};
        extern "C" {
            fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> i32;
            fn sandbox_free_error(error: *mut c_char);
            fn setrlimit(resource: i32, limits: *const [u64; 2]) -> i32;
        }
        let profile = cr#"(version 1)
            (deny default)
            (deny network*)
            (deny file-write*)
            (allow sysctl-read)
            (allow process-info* (target self))
            (allow signal (target self))
            (allow file-read* (subpath "/usr/lib") (subpath "/System/Library/Fonts")
                (subpath "/System/Library/dyld") (subpath "/private/var/db/dyld"))
        "#;
        let mut error = std::ptr::null_mut();
        // SAFETY: RLIMIT_FSIZE uses a pair of u64 values on Darwin.
        if unsafe { setrlimit(1, &[super::MAX_PACKET as u64; 2]) } != 0 { return Err(io::Error::last_os_error()); }
        // SAFETY: static profile is NUL terminated, error points to writable storage.
        if unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) } == 0 { return Ok(()); }
        if error.is_null() { return Err(io::Error::last_os_error()); }
        // SAFETY: sandbox_init allocated the terminated error string for its caller.
        let reason = unsafe { CStr::from_ptr(error).to_string_lossy().into_owned() };
        // SAFETY: last use of the string, released with the matching sandbox API.
        unsafe { sandbox_free_error(error) };
        Err(io::Error::new(io::ErrorKind::PermissionDenied, reason))
    }

    #[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
    pub fn enter() -> io::Result<()> { Err(io::ErrorKind::Unsupported.into()) }

    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub fn enter() -> io::Result<()> {
        use std::ffi::c_long;
        #[repr(C)]
        struct Filter { op: u16, yes: u8, no: u8, value: u32 }
        #[repr(C)]
        struct Program { count: u16, code: *const Filter }
        extern "C" {
            fn prctl(op: i32, a: usize, b: usize, c: usize, d: usize) -> i32;
            fn syscall(number: c_long, ...) -> c_long;
        }
        // SAFETY: PR_SET_NO_NEW_PRIVS is a scalar-only operation.
        if unsafe { prctl(38, 1, 0, 0, 0) } != 0 { return Err(io::Error::last_os_error()); }
        // All Landlock v1 filesystem accesses handled, with no path grants.
        // On older kernels the syscall filter below still disallows every open.
        let rights = (1u64 << 13) - 1;
        // SAFETY: the v1 ruleset consists of one aligned u64, copied by the kernel.
        let fd = unsafe { syscall(444, &rights as *const u64, 8usize, 0u32) };
        if fd >= 0 {
            // SAFETY: a successful landlock_create_ruleset returned a new descriptor.
            let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // SAFETY: restrict_self borrows the live ruleset for this call.
            if unsafe { syscall(446, ruleset.as_raw_fd(), 0u32) } < 0 { return Err(io::Error::last_os_error()); }
        }

        // Memory, threading, clocks, randomness and I/O on inherited handles.
        // No path traversal, socket creation, exec or cross-process inspection.
        #[cfg(target_arch = "x86_64")]
        const ABI: (u32, u32, &[u32]) = (0xc000003e, 56, &[
            0, 1, 3, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 17, 18, 19, 20, 23, 24, 25, 28,
            35, 39, 44, 45, 46, 47, 48, 51, 52, 54, 55, 60, 63, 72, 96, 97, 98, 99, 102,
            104, 107, 108, 131, 143, 157, 158, 186, 202, 204, 218, 228, 229, 230, 231, 234,
            270, 271, 273, 302, 318, 334,
        ]);
        #[cfg(target_arch = "aarch64")]
        const ABI: (u32, u32, &[u32]) = (0xc00000b7, 220, &[
            25, 57, 62, 63, 64, 65, 66, 67, 68, 72, 73, 80, 93, 94, 96, 98, 99, 101,
            113, 114, 115, 123, 124, 131, 132, 134, 135, 139, 160, 163, 165, 167, 169,
            172, 174, 175, 176, 177, 178, 179, 204, 205, 206, 207, 208, 209, 210, 211,
            212, 214, 215, 216, 222, 226, 233, 261, 278, 293,
        ]);
        let load = |offset| Filter { op: 0x20, yes: 0, no: 0, value: offset };
        let eq = |value, yes, no| Filter { op: 0x15, yes, no, value };
        let ret = |value| Filter { op: 0x06, yes: 0, no: 0, value };
        const ALLOW: u32 = 0x7fff0000;
        const DENY: u32 = 0x50001; // EPERM
        let mut code = vec![
            load(4), eq(ABI.0, 1, 0), ret(DENY), load(0),
            // glibc retries clone3 with clone on ENOSYS.
            eq(435, 0, 1), ret(0x50026),
            eq(ABI.1, 0, 4), load(16),
            Filter { op: 0x45, yes: 0, no: 1, value: 0x10000 }, // CLONE_THREAD
            ret(ALLOW), ret(DENY),
        ];
        for &number in ABI.2 { code.push(eq(number, 0, 1)); code.push(ret(ALLOW)); }
        code.push(ret(DENY));
        let program = Program { count: code.len() as u16, code: code.as_ptr() };
        // SAFETY: PR_SET_SECCOMP copies the repr(C) classic BPF program and
        // instructions before returning, while both allocations are alive.
        if unsafe { prctl(22, 2, (&program as *const Program) as usize, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DevToolsStorageKind as Kind, StorageGrant, storage_broker::{StorageOp, StorageValue}};

    pub(crate) fn test_authority(peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>, net: Arc<dyn NetTransport>,
        host: Arc<HostTransportServices>) -> Authority {
        Authority::new(peer, broker, Arc::new(wt::gpu_surface::InMemorySurfaceBroker::new()), net, host,
            FramePlacements::default(), crate::ProfileId::allocate(), Arc::default(), services_broker::Policy::default(), Arc::new(|_, _| {}))
    }

    const WAIT: Duration = Duration::from_secs(5);

    /// An endpoint on a loopback pair past INIT: the site process's ports (a dropped port closes
    /// its channel), what the host sends it, and the endpoint's UI wakes.
    fn test_endpoint() -> (Endpoint, Channels, mpsc::Receiver<Packet>, mpsc::Receiver<()>) {
        let (wake, woken) = mpsc::channel();
        let mut config = SiteTransportConfig::default();
        config.ui_wake = Some(Arc::new(move || { let _ = wake.send(()); }));
        let (host, child) = crate::domain_transport::loopback_channels();
        let endpoint = Endpoint::attach(config, standalone_peer(), Arc::default(), Arc::new(wt::InMemorySurfaceBroker::new()),
            Arc::new(net::MockTransport::default()), host, None).unwrap();
        assert_eq!(child.site.receive().unwrap().kind, INIT);
        let (sent, received) = mpsc::channel();
        let reader = child.site.clone();
        thread::spawn(move || while let Ok(packet) = reader.receive() { if sent.send(packet).is_err() { break; } });
        (endpoint, child, received, woken)
    }

    /// The next `n` events the endpoint delivers.
    fn delivered(endpoint: &Endpoint, woken: &mpsc::Receiver<()>, n: usize) -> Vec<SiteEvent> {
        let mut events = Vec::new();
        while events.len() < n {
            match endpoint.try_recv() {
                Some(event) => events.push(event),
                None => woken.recv_timeout(WAIT).expect("an event"),
            }
        }
        events
    }

    fn command(received: &mpsc::Receiver<Packet>) -> SiteCommand {
        let packet = received.recv_timeout(WAIT).expect("a command");
        assert_eq!(packet.kind, COMMAND);
        codec::decode_command(&packet.bytes).unwrap()
    }

    #[test]
    fn a_full_command_window_wakes_the_ui_when_the_writer_takes_a_command() {
        let (endpoint, _channels, received, woken) = test_endpoint();
        let reservations = &endpoint.link.scheduled;
        let send = || endpoint.enqueue(SiteCommand::SetVisible { tab_id: 1, visible: true }, 0);
        // Hold the other producers' reservations before they post their commands.
        reservations.store(crate::site_host::INBOX_CAPACITY, Ordering::Release);
        assert!(matches!(send(), Err(SiteError::Busy)));
        assert_eq!(reservations.load(Ordering::Acquire), crate::site_host::INBOX_CAPACITY);
        assert!(woken.try_recv().is_err());
        reservations.fetch_sub(1, Ordering::Release);
        send().unwrap();
        woken.recv_timeout(WAIT).expect("capacity wake without an event from the site");
        assert!(matches!(command(&received), SiteCommand::SetVisible { tab_id: 1, .. }));
        reservations.store(0, Ordering::Release);
        send().unwrap();
        assert!(matches!(command(&received), SiteCommand::SetVisible { tab_id: 1, .. }));
        assert!(woken.try_recv().is_err(), "a writable inbox needs no further wake");
    }

    #[test]
    fn a_site_cancels_its_streams_on_the_site_channel_but_never_its_media_lifetime() {
        let (endpoint, Channels { site, service: _service }, _, woken) = test_endpoint();
        let (lifetime, stream) = (net::CancelToken::new(), net::CancelToken::new());
        let cancels = &endpoint.link.authority.cancels;
        cancels.lock().unwrap().extend([((1, media_broker::MEDIA_LIFETIME), lifetime.clone()), ((1, 5), stream.clone())]);
        for id in [media_broker::MEDIA_LIFETIME, 5] { site.send(Packet::new(NET_CANCEL, 1, id.to_le_bytes().to_vec())).unwrap(); }
        // The reader handled both once the event behind them is out.
        site.send(Packet::new(EVENT, 0, codec::encode_event(&SiteEvent::RenderAck { tab_id: 1, nav_epoch: 1, cycle_id: 1 }).unwrap())).unwrap();
        assert!(matches!(delivered(&endpoint, &woken, 1)[..], [SiteEvent::RenderAck { .. }]));
        assert!(stream.is_cancelled() && !lifetime.is_cancelled());
        assert!(cancels.lock().unwrap().contains_key(&(1, media_broker::MEDIA_LIFETIME)) && endpoint.is_alive());
    }

    #[test]
    fn scenes_cross_beside_their_frames_and_a_refused_one_asks_its_tab_once_for_a_whole_scene() {
        let (endpoint, Channels { site, service: _service }, received, woken) = test_endpoint();
        endpoint.link.authority.tabs.lock().unwrap().insert(4, Origin::opaque());
        let commit = Arc::new(wt::SceneCommit {
            placement_id: 4, doc_incarnation: 2, nav_epoch: 3, surface_id: wt::SurfaceId(4), base_scene_rev: 0, new_scene_rev: 1,
            resource_rev: 1, render_cycle: 6, ack_scroll_seq: 7, ack_wheel_seq: 8, scroll_epoch: 5,
            delta: wt::SceneDelta::Full(Arc::new(wt::Scene { viewport: wt::Size::new(30., 20.), ..Default::default() })),
        });
        let frame = |scene| SiteEvent::Frame(crate::CommittedFrame {
            tab_id: 4, doc_incarnation: 2, nav_epoch: 3, surface_id: wt::SurfaceId(4), frame_rev: 5, scene, ..Default::default()
        });
        let batch = SiteEvent::Resources { tab_id: 4, nav_epoch: 3, frame_rev: 5, ops: Vec::new() };
        // A site batch and the frame after it arrive as they left: in order, one each, the batch whole.
        let arrived = |endpoint: &Endpoint| match &delivered(endpoint, &woken, 2)[..] {
            [SiteEvent::Resources { tab_id: 4, frame_rev: 5, ops, .. }, SiteEvent::Frame(frame)] if ops.is_empty() => frame.scene.clone(),
            _ => panic!("not the batch and its frame"),
        };
        let sound = codec::encode_event_scene(&frame(Some(commit.clone()))).unwrap().unwrap();
        let corrupt = sound[..sound.len() - 1].to_vec();
        let send = |scene: &[u8]| {
            send_event(&*site, &batch).unwrap();
            site.send(Packet::new(SCENE, 0, scene.to_vec())).unwrap();
            site.send(Packet::new(EVENT, 0, codec::encode_event(&frame(None)).unwrap())).unwrap();
        };

        send_event(&*site, &batch).unwrap();
        send_event(&*site, &frame(Some(commit.clone()))).unwrap();
        assert_eq!(arrived(&endpoint), Some(commit.clone()), "the scene arrives with its frame");
        assert_eq!(endpoint.refused_scenes(), 0);
        send(&corrupt);
        assert_eq!((arrived(&endpoint), endpoint.refused_scenes()), (None, 1), "a refused scene costs the frame its scene only");
        assert!(matches!(command(&received), SiteCommand::RequestFullScene { tab_id: 4 }));
        send(&corrupt);
        assert_eq!((arrived(&endpoint), endpoint.refused_scenes()), (None, 2));
        // The browser's own commands cross, and nothing went ahead of them: the tab was asked once.
        let sync = wt::SyncScrolls { placement_id: 4, doc_incarnation: 2, nav_epoch: 3, scroll_epoch: 5, scroll_seq: 9, updates: Vec::new() };
        endpoint.enqueue(SiteCommand::SyncScrolls(sync.clone()), 0).unwrap();
        endpoint.enqueue(SiteCommand::RequestFullScene { tab_id: 4 }, 0).unwrap();
        assert!(matches!(command(&received), SiteCommand::SyncScrolls(crossed) if crossed == sync));
        assert!(matches!(command(&received), SiteCommand::RequestFullScene { tab_id: 4 }));
        // A sound scene ends the resync; the next refusal asks again.
        send(&sound);
        assert_eq!(arrived(&endpoint), Some(commit));
        send(&corrupt);
        assert_eq!(arrived(&endpoint), None);
        assert!(matches!(command(&received), SiteCommand::RequestFullScene { tab_id: 4 }));
        assert!(endpoint.is_alive());
    }

    #[test]
    fn endpoint_snapshots_host_services_and_rejects_unresolved_frames() {
        use wt::media::*;
        struct Media;
        impl MediaDecodeBackend for Media {
            fn capabilities(&self) -> MediaCodecSupport {
                MediaCodecSupport { aac: true, ..Default::default() }
            }
            fn create_session(&self, _: VideoHandle, _: WakeFn)
                -> std::result::Result<Box<dyn MediaDecoderSession>, MediaDecodeError> { unreachable!() }
        }

        let services = crate::HostServiceBundle {
            media_backend: Some(Arc::new(Media)), gpu_backend: Some(Arc::new(wt::MockGpuBackend::new())),
            ..Default::default()
        };
        let mut config = SiteTransportConfig::default();
        config.services.endpoint = ServiceEndpoint::Host(Arc::new(HostTransportServices::new(services, None)));
        let peer = site_peer(BrowserContextId(7));
        assert_ne!(peer.process_incarnation, site_peer(peer.context_id).process_incarnation);
        let (host, child) = crate::domain_transport::loopback_channels();
        let endpoint = Endpoint::attach(config, peer, Arc::default(), Arc::new(wt::InMemorySurfaceBroker::new()),
            Arc::new(net::MockTransport::default()), host, None).unwrap();
        let packet = child.site.receive().unwrap();
        assert_eq!(packet.kind, INIT);
        let init = codec::decode_renderer_init(&packet.bytes).unwrap();
        assert!(init.media_capabilities.aac);
        assert!(init.gpu_init.is_some_and(|gpu| gpu.supports_shader_f16 && gpu.blends_float32));
        let sandbox = crate::RuntimeConfig::from_renderer_init(init);
        assert!(sandbox.gpu_backend.is_none() && sandbox.media_backend.is_none());

        let op = crate::ResourceOp::PutVideoFrame {
            handle: VideoHandle(1), schedule: Default::default(),
            frame: VideoFrameSurface { frame_id: 1, pts_ns: 0, duration_ns: 1, width: 2, height: 2,
                orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::CpuNv12,
                backing: VideoFrameBacking::HostRef(9), lease: None },
        };
        let mut event = SiteEvent::Resources { tab_id: 1, nav_epoch: 1, frame_rev: 1, ops: vec![op] };
        assert!(matches!(endpoint.link.resolve_resources(&mut event), Err(SiteError::InvalidMessage(_))));
    }

    #[test]
    fn paused_idb_does_not_hold_the_renderer_service_or_revocation() {
        use makepad_web_idb::{Durability, IdbCommit, IdbEngine, IdbError, IdbKvBackend, IdbSnapshot,
            IdbWorker, KeyPath, OpenReply, SchemaChange, WorkerCmd, WorkerEvent};
        use crate::cache_storage::{CacheOp, CacheReply};
        const TIMEOUT: Duration = Duration::from_secs(2);
        struct Gate {
            backfill: bool,
            store: Arc<dyn IdbKvBackend>,
            pause: Mutex<Option<mpsc::SyncSender<mpsc::SyncSender<()>>>>,
        }
        impl Gate {
            fn enter(&self, name: &str) {
                let gate = self.pause.lock().unwrap().take();
                if let Some(send) = gate {
                    assert_eq!(thread::current().name(), Some(name));
                    let (resume, wait) = mpsc::sync_channel(1);
                    send.send(resume).unwrap();
                    wait.recv_timeout(TIMEOUT).expect("renderer service stalled");
                }
            }
        }
        impl IdbKvBackend for Gate {
            fn snapshot(&self) -> std::result::Result<IdbSnapshot, IdbError> {
                if self.backfill { self.enter("idb-backfill"); }
                self.store.snapshot()
            }
            fn commit(&self, ops: IdbCommit<'_>, durability: Durability) -> std::result::Result<(), IdbError> {
                if !self.backfill { self.enter("idb-worker"); }
                self.store.commit(ops, durability)
            }
        }

        for backfill in [false, true] {
            let url = Url::parse("https://broker.test/").unwrap();
            let origin = url.origin();
            let gate = Arc::new(Gate {
                backfill, store: IdbEngine::default().store(&origin).unwrap(), pause: Mutex::default(),
            });
            let engine = Arc::new(IdbEngine::with_backend((&origin).into(), gate.clone()));
            let grant = StorageGrant::for_document(&url, &url, Arc::default(), Arc::default(), 2048).unwrap();
            grant.bind_idb(engine).unwrap();
            let watch = grant.client().idb_wake(Arc::new(|| {})).unwrap();
            let mut network = net::MockTransport::default();
            network.insert("GET", &url, RawHttpResponse::new(200, b"online".to_vec()));
            let peer = standalone_peer();
            let broker = Arc::new(CapabilityBroker::new());
            let authority = Arc::new(test_authority(peer, broker.clone(), Arc::new(network), Arc::default()));
            authority.tabs.lock().unwrap().insert(1, origin.clone());
            let _placement = authority.placements.register(1, Some(grant.client()));
            let (host, renderer) = crate::domain_transport::loopback_channels();
            let serve = thread::spawn(move || authority.serve(host.service, &AtomicBool::new(true)));
            let client = Client {
                wire: 1, service: Service::new(renderer.service).unwrap(), next_stream: Arc::new(AtomicU64::new(1)),
                pump: mpsc::channel().0, cancel: mpsc::channel().0, runner: thread::current(),
                media: media_broker::SiteMedia::new(thread::current()).0,
            };
            let storage = client.storage((&origin).into());
            let remote = storage.bound_idb().unwrap();
            let (wake, ready) = mpsc::sync_channel(1);
            let mut worker = IdbWorker::new(remote.clone(), (&origin).into(), Some(Arc::new(move || { let _ = wake.try_send(()); })));
            let receive = |worker: &mut IdbWorker| loop {
                if let Some(event) = worker.receive() { break event; }
                ready.recv_timeout(TIMEOUT).expect("worker reply");
            };
            let ticket = remote.open(&origin, "a", None).unwrap();
            worker.try_send(WorkerCmd::Open { ticket, tx: 1 }).unwrap();
            assert!(matches!(receive(&mut worker), WorkerEvent::Open(_, Ok(OpenReply::Opened { .. }))));
            let change = SchemaChange::CreateStore { name: "items".into(), key_path: None, auto_increment: true };
            worker.try_send(WorkerCmd::Schema { tx: 1, task: 1, change }).unwrap();
            assert!(matches!(receive(&mut worker), WorkerEvent::SchemaOk(1, 1)));
            let (pause, entered) = mpsc::sync_channel(1);
            *gate.pause.lock().unwrap() = Some(pause);
            let change = SchemaChange::CreateIndex { store: "items".into(), name: "idx".into(),
                key_path: KeyPath::Single("x".into()), unique: false, multi_entry: false };
            worker.try_send(if backfill { WorkerCmd::Schema { tx: 1, task: 2, change } } else { WorkerCmd::Commit(1) }).unwrap();
            let resume = entered.recv_timeout(TIMEOUT).unwrap();

            // Every call goes over the same service stream and tab wire.
            let get = encode_http("GET", &url.as_str(), &vec![], &[]).unwrap();
            let reply = client.call(NET_REQUEST, get.clone()).unwrap();
            assert_eq!(decode_http(&reply, &NetLimits::default()).unwrap().3, b"online");
            let stream = 1u64.to_le_bytes().to_vec();
            client.call(NET_STREAM, [stream.clone(), get].concat()).unwrap();
            assert_eq!(client.call(NET_PULL, stream.clone()).unwrap(), b"online");
            assert!(client.call(NET_PULL, stream).unwrap().is_empty());
            let scope = CapabilityScope::Downloads { origin: origin.clone() };
            let cap = broker.mint(peer, scope, CapabilityLifetime::OneShot { deadline_ms: u64::MAX }).unwrap();
            client.authorize(cap.id, BrokerOp::Download { origin: origin.clone() }).unwrap();
            assert_eq!(storage.request(&origin, Kind::Local, StorageOp::Get("k".into())), Ok(StorageValue::Text(None)));
            let profile = storage.remote_profile(&crate::ProfileId::allocate()).unwrap();
            assert!(crate::opfs_store::profile_storage(&profile).1.list_entries(&origin.to_string(), &[]).unwrap().is_empty());
            let (send, response) = mpsc::sync_channel(1);
            storage.remote_cache().unwrap().submit(origin.to_string(), CacheOp::Names, Box::new(move |r| send.send(r).unwrap()));
            assert!(matches!(response.recv_timeout(TIMEOUT).unwrap(), Ok(CacheReply::Names(names)) if names.is_empty()));
            let ticket = remote.open(&origin, "b", None).unwrap();
            worker.try_send(WorkerCmd::Open { ticket, tx: 2 }).unwrap();
            assert!(matches!(receive(&mut worker), WorkerEvent::Open(_, Ok(OpenReply::Opened { .. }))));
            worker.try_send(WorkerCmd::Commit(2)).unwrap();
            assert!(matches!(receive(&mut worker), WorkerEvent::Committed(2)));
            drop(watch);
            assert!(remote.open(&origin, "c", None).is_err());
            resume.send(()).unwrap();
            assert!(matches!(receive(&mut worker), WorkerEvent::TxAbortedAck(1, Some(_)) | WorkerEvent::SchemaErr(1, 2, _)));
            client.service.pipe.shutdown();
            assert!(serve.join().unwrap().is_err());
        }
    }

    #[test]
    fn broker_checks_live_wire_and_origin_before_accessing_host_resources() {
        let url = Url::parse("https://frames.test/child").unwrap();
        let other = Url::parse("https://other.test/").unwrap();
        let mut network = net::MockTransport::default();
        network.insert("GET", &url, RawHttpResponse::new(200, b"host body".to_vec()));
        let net = Arc::new(network);
        let peer = standalone_peer();
        let authority = test_authority(peer, Arc::new(CapabilityBroker::new()), net.clone(), Arc::default());
        authority.tabs.lock().unwrap().insert(1, url.origin());
        let grant = StorageGrant::for_document(&url, &url, Arc::default(), Arc::default(), 2048).unwrap();
        let _placement = authority.placements.register(1, Some(grant.client()));
        let send = |kind, wire, bytes| authority.request(Packet::new(kind, wire, bytes));
        let get = |wire, url: &Url, origin: Origin| {
            let headers = vec![("Origin".into(), origin.to_string().into()), ("Sec-Fetch-Dest".into(), "iframe".into())];
            send(NET_REQUEST, wire, encode_http("GET", &url.as_str(), &headers, &[]).unwrap())
        };
        assert!(get(2, &url, url.origin()).is_err());
        assert!(get(1, &url, other.origin()).is_err());
        assert!(get(1, &Url::parse("https://127.0.0.1/").unwrap(), url.origin()).is_err());
        assert!(get(1, &Url::parse("file:///private").unwrap(), url.origin()).is_err());
        assert!(net.requests().is_empty());
        get(1, &url, url.origin()).unwrap();
        assert_eq!(net.requests().len(), 1);
        assert_eq!(authority.broker.live_capabilities(peer.context_id), 0);
        assert!(authority.claim(2, &url).is_err());
        assert!(authority.claim(1, &other).is_err());
        assert_eq!(authority.claim(1, &url).unwrap().bytes, b"host body");
        assert!(authority.claim(1, &url).is_err());

        let scope = CapabilityScope::Downloads { origin: other.origin() };
        let download = authority.broker.mint(peer, scope, CapabilityLifetime::OneShot { deadline_ms: u64::MAX }).unwrap();
        let operation = BrokerOp::Download { origin: other.origin() };
        let bytes = codec::encode_broker_request(download.id, &operation).unwrap();
        let reply = send(AUTHORIZE, 1, bytes.clone()).unwrap();
        assert!(matches!(codec::decode_broker_reply(&reply).unwrap(), Err(BrokerError::ScopeViolation { .. })));
        authority.tabs.lock().unwrap().insert(2, other.origin());
        let reply = send(AUTHORIZE, 2, bytes).unwrap();
        assert_eq!(codec::decode_broker_reply(&reply).unwrap(), Ok(()));

        let write = |wire, origin| send(STORAGE_OP, wire, codec::encode_storage_request(
            origin, Kind::Local, StorageOp::Set("key".into(), "value".into())).unwrap());
        assert!(write(2, url.origin()).is_err());
        assert_eq!(codec::decode_storage_reply(&write(1, other.origin()).unwrap()).unwrap(), Err(StorageError::Denied));
        assert_eq!(codec::decode_storage_reply(&write(1, url.origin()).unwrap()).unwrap(), Ok(StorageValue::Changed(true)));
        drop(grant);
        assert!(write(1, url.origin()).is_err());
        assert!(send(IDB_OP, 1, vec![]).is_err());
        let amount = |n: u64| n.to_le_bytes().to_vec();
        assert!(send(CACHE_RESERVE, 1, amount(10)).is_err());
        assert_eq!(send(CACHE_RESERVE, 0, amount(10)).unwrap(), [1]);
        assert!(send(CACHE_RELEASE, 0, amount(11)).is_err());
        send(CACHE_RELEASE, 0, amount(10)).unwrap();
        assert!(send(CACHE_RELEASE, 0, amount(1)).is_err());

        authority.broker.revoke_process(peer.process_incarnation);
        assert!(get(1, &url, url.origin()).is_err());
        assert_eq!(net.requests().len(), 1);
    }
}
