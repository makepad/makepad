#![forbid(unsafe_code)]
//! In-process site transport. Only the worker touches a session or measures text.

use crate::protocol_check::{ProtocolEvent, ProtocolViolation, TraceRecorder};
use crate::site_wire::*;
use crate::{FontHandle, PageSession, PageStats, ResourceOp, RuntimeEvent, WakeFn};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_types as wt;
use std::cell::{RefCell, RefMut};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub trait SiteTextMeasurerOps: wt::TextMeasurer + Send {
    fn put_web_font(&mut self, family: String, weight: u16, italic: bool, data: Arc<[u8]>);
    fn put_web_font_with_range(&mut self, family: String, weight_min: u16, weight_max: u16,
        italic: bool, data: Arc<[u8]>) {
        let _ = weight_max;
        self.put_web_font(family, weight_min, italic, data);
    }
    fn clear_web_fonts(&mut self);
    fn sync_generation(&mut self) -> bool { false }
    /// Takes up the faces a font service of the measurer's own delivered since the last call:
    /// true when text measured before measures differently now. A measurer whose host says
    /// so with `SiteCommand::FontsChanged` has none.
    fn take_delivered_faces(&mut self) -> bool { false }
    /// The copy of a web font file the site keeps: one shared with every site that loaded it.
    fn intern_web_font(&self, bytes: &[u8]) -> Arc<[u8]> { Arc::from(bytes) }
    /// Forgets the shared web font files no site holds any more.
    fn prune_web_fonts(&self) {}
    /// The catalog a scene's text runs name their fonts in, the one the compositor resolves
    /// them in. A site whose measurer has none publishes no scenes.
    fn shaper_catalog(&self) -> Option<Arc<makepad_web_paint::ShaperCatalog>> { None }
}

impl SiteTextMeasurerOps for wt::FixedTextMeasurer {
    fn put_web_font(&mut self, _: String, _: u16, _: bool, _: Arc<[u8]>) {}
    fn clear_web_fonts(&mut self) {}
}

pub trait SiteTransport: Send {
    /// The placement starts by sending a scene, without a separate request.
    fn starts_scenes(&self) -> bool { false }
    /// Enqueues work. After `Busy`, the worker posts a UI wake when
    /// it makes room. The compositor retains the command until then.
    fn send(&self, cmd: SiteCommand) -> Result<(), SiteError>;
    fn try_recv(&self) -> Option<SiteEvent>;
    /// Cold-path request. Asynchronous events remain available to the compositor.
    fn query_sync(&self, tab_id: u64, query: SiteQuery, timeout: Duration) -> Result<SiteReply, SiteError>;
    /// Interrupts active JavaScript even when the worker cannot drain its inbox.
    fn terminate(&self);
    fn is_alive(&self) -> bool;
    /// Terminates and lets the threads end on their own: dropping the transport then never waits.
    fn terminate_detached(&mut self) {}
}

#[derive(Clone)]
pub struct SiteTransportConfig {
    /// Paint directly into scenes, for hosts sharing the site's font catalog.
    pub scenes: bool,
    pub unresponsive_threshold: Duration,
    pub stack_size: usize,
    pub site_key: SiteKey,
    pub services: BrowserServicesHandle,
    pub create_session: fn(wt::Size, crate::RuntimeConfig) -> PageSession,
    pub ui_wake: Option<WakeFn>,
    /// Called first on the site's own thread, where the host sets its priority.
    pub thread_started: Option<fn()>,
    /// Gives the allocator's free pages back to the system, on the site's own thread: after a tab
    /// closes or hibernates, and as `HeapTrim` decides.
    pub release_heap: Option<fn()>,
    /// The least time between two releases of a site whose tabs stay.
    pub heap_trim_interval: Duration,
}

impl SiteTransportConfig {
    pub fn new(site_key: SiteKey, services: BrowserServicesHandle) -> Self {
        Self { site_key, services, scenes: false, create_session: PageSession::with_realm_on_demand, ui_wake: None, thread_started: None, release_heap: None, heap_trim_interval: Duration::from_secs(20), unresponsive_threshold: Duration::from_secs(3),
            stack_size: 8 * 1024 * 1024 }
    }
}

impl Default for SiteTransportConfig {
    fn default() -> Self {
        Self::new(SiteKey::from_url("about:blank"), BrowserServicesHandle::from_config(Default::default()))
    }
}

// Backpressure is reported synchronously so a caller can retain its command and retry.
pub(crate) const INBOX_CAPACITY: usize = 256;

struct Request {
    cmd: SiteCommand,
    // Direct queries have their own caller-supplied ID space and always reply on the uplink.
    sync: bool,
}

// The serialized lane's queues carry only bytes plus routing scalars for coalescing.
// A native placement retains its existing allocation-free command representation.
enum Packet<T> { Native(T), Bytes(Vec<u8>) }

impl<T> Packet<T> {
    fn pack(value: T, wire: bool, encode: fn(&T) -> Result<Vec<u8>, SiteError>) -> Result<Self, SiteError> {
        if wire { Ok(Self::Bytes(encode(&value)?)) } else { Ok(Self::Native(value)) }
    }

    fn unpack(self, decode: fn(&[u8]) -> Result<T, SiteError>) -> Result<T, SiteError> {
        match self { Self::Native(value) => Ok(value), Self::Bytes(bytes) => decode(&bytes) }
    }
}

/// What the event queue carries. On the serialized lane a frame's scene is a frame of bytes
/// of its own beside its event's.
struct EventPacket {
    event: Packet<SiteEvent>,
    scene: Option<Vec<u8>>,
}

struct QueuedRequest {
    cmd: Packet<SiteCommand>,
    tab_id: Option<u64>,
    kind: QueueKind,
    sync: bool,
}

impl QueuedRequest {
    fn new(cmd: SiteCommand, sync: bool, wire: bool) -> Result<Self, SiteError> {
        Ok(Self { tab_id: cmd.tab_id(), kind: cmd.queue_kind(), sync,
            cmd: Packet::pack(cmd, wire, crate::site_wire::codec::encode_command)? })
    }

    fn unpack(self) -> Result<Request, SiteError> {
        Ok(Request { cmd: self.cmd.unpack(crate::site_wire::codec::decode_command)?, sync: self.sync })
    }
}

#[derive(Default)]
struct InboxState {
    commands: Vec<QueuedRequest>,
    wake_tabs: HashSet<u64>,
    aborts: HashMap<u64, Arc<AtomicBool>>,
    // A close can arrive while OpenTab is still constructing the new session.
    pending_closes: HashMap<u64, usize>,
    pending_queries: HashMap<u64, mpsc::Sender<Packet<SiteReply>>>,
    next_id: u64,
    crash: Option<String>,
}

struct Shared {
    scenes: bool,
    serialized: AtomicBool,
    inbox: Mutex<InboxState>,
    ready: Condvar,
    terminated: AtomicBool,
    turn_tab_id: AtomicU64,
    turn_started_ns: AtomicU64,
    /// The watchdog has reported the turn that is running.
    turn_reported: AtomicBool,
    /// How long a turn may take before the page counts as unresponsive.
    threshold_ns: u64,
    events: mpsc::Sender<EventPacket>,
    ui_wake: Option<WakeFn>,
}

impl Shared {
    fn channel(scenes: bool, ui_wake: Option<WakeFn>, threshold: Duration) -> (Arc<Self>, mpsc::Receiver<EventPacket>) {
        let (events, receiver) = mpsc::channel();
        let shared = Arc::new(Self {
            scenes, serialized: AtomicBool::new(false),
            inbox: Mutex::default(), ready: Condvar::new(),
            terminated: AtomicBool::new(false), turn_tab_id: AtomicU64::new(0),
            turn_started_ns: AtomicU64::new(0), turn_reported: AtomicBool::new(false),
            threshold_ns: threshold.as_nanos().try_into().unwrap_or(u64::MAX), events, ui_wake,
        });
        (shared, receiver)
    }

    /// False when the scene cannot travel. The caller must send a list instead.
    fn emit(&self, event: SiteEvent) -> bool {
        use crate::site_wire::codec::{encode_event, encode_event_scene};
        let wire = self.serialized.load(Ordering::Acquire);
        let Ok(scene) = (if wire { encode_event_scene(&event) } else { Ok(None) }) else { return false };
        let event = Packet::pack(event, wire, encode_event).unwrap_or_else(|e| {
            let error = SiteEvent::Crashed { tab_id: self.turn_tab_id.load(Ordering::Relaxed), reason: e.to_string() };
            Packet::Bytes(encode_event(&error).expect("a crash description has a wire representation"))
        });
        let _ = self.events.send(EventPacket { event, scene });
        true
    }

    fn reply(&self, req_id: u64, reply: SiteReply, sync: bool) {
        if sync {
            let sender = self.inbox.lock().unwrap_or_else(|e| e.into_inner()).pending_queries.remove(&req_id);
            if let Some(sender) = sender {
                let packet = Packet::pack(reply, self.serialized.load(Ordering::Acquire), crate::site_wire::codec::encode_reply);
                if let Ok(packet) = packet { let _ = sender.send(packet); }
            }
        } else {
            self.emit(SiteEvent::QueryReply { req_id, reply });
            self.wake_ui();
        }
    }

    fn wake_ui(&self) {
        if let Some(wake) = &self.ui_wake { wake(); }
    }

    fn site_wake(self: &Arc<Self>, tab_id: u64) -> WakeFn {
        let weak = Arc::downgrade(self);
        Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                let mut inbox = shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
                inbox.wake_tabs.insert(tab_id);
                shared.ready.notify_one();
            }
        })
    }

    fn stop(&self, crash: Option<String>) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if crash.is_some() { inbox.crash = crash; }
        self.terminated.store(true, Ordering::Release);
        for abort in inbox.aborts.values() { abort.store(true, Ordering::Release); }
        let pending = std::mem::take(&mut inbox.pending_queries);
        self.ready.notify_all();
        drop(inbox);
        drop(pending);
    }

    fn stopped_error(inbox: &InboxState) -> SiteError {
        inbox.crash.clone().map_or(SiteError::Disconnected, SiteError::Crashed)
    }

    fn check_capacity(&self, inbox: &InboxState) -> Result<(), SiteError> {
        if self.terminated.load(Ordering::Acquire) { Err(Self::stopped_error(inbox)) }
        else if inbox.commands.len() >= INBOX_CAPACITY { Err(SiteError::Busy) }
        else { Ok(()) }
    }

    /// Runs `run` for `tab_id`; a panic ends the site. Whether it returned.
    fn guarded(&self, tab_id: u64, run: impl FnOnce()) -> bool {
        let Err(payload) = catch_unwind(AssertUnwindSafe(run)) else { return true };
        let reason = payload.downcast_ref::<String>().cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "site worker panicked".into());
        self.stop(Some(reason.clone()));
        self.emit(SiteEvent::Crashed { tab_id, reason });
        self.wake_ui();
        false
    }

    /// One turn of `tab_id`'s page, reported while it takes longer than the threshold.
    fn turn(self: &Arc<Self>, tab_id: u64, run: impl FnOnce()) {
        let started = Watchdog::now_ns();
        {
            let _guard = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            if self.terminated.load(Ordering::Acquire) { return; }
            self.turn_tab_id.store(tab_id, Ordering::Relaxed);
            self.turn_started_ns.store(started, Ordering::SeqCst);
        }
        WATCHDOG.expect(started.saturating_add(self.threshold_ns));
        let outer = TURN.replace(Some(self.clone()));
        let ran = self.guarded(tab_id, run);
        TURN.set(outer);
        let reported = {
            let _guard = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            self.turn_started_ns.store(0, Ordering::SeqCst);
            self.turn_reported.swap(false, Ordering::Relaxed)
        };
        // A page with nothing more to say would stay marked as unresponsive.
        if reported && ran {
            self.emit(SiteEvent::Responsive { tab_id });
            self.wake_ui();
        }
    }

    /// Sets when the running turn began, zero while its clock stands still.
    fn set_turn_clock(&self, started: u64) {
        let _guard = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        self.turn_started_ns.store(started, Ordering::SeqCst);
    }

    /// When the running turn is to be reported, if one is and it was not yet.
    fn turn_deadline(&self) -> Option<u64> {
        let start = self.turn_started_ns.load(Ordering::SeqCst);
        (start != 0 && !self.turn_reported.load(Ordering::Relaxed) && !self.terminated.load(Ordering::Acquire))
            .then(|| start.saturating_add(self.threshold_ns))
    }

    /// Reports the running turn if it is overdue at `now`; whether the UI is to hear of it.
    fn report_overdue(&self, now: u64) -> bool {
        let _guard = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        // The turn may have ended, and another begun, before the lock.
        if self.turn_deadline().is_none_or(|due| due > now) { return false; }
        self.turn_reported.store(true, Ordering::Relaxed);
        let elapsed_ms = (now - self.turn_started_ns.load(Ordering::SeqCst)) / 1_000_000;
        self.emit(SiteEvent::Unresponsive { tab_id: self.turn_tab_id.load(Ordering::Relaxed), elapsed_ms })
    }
}

thread_local! {
    /// The site whose turn this thread is taking, until its clock was set again.
    static TURN: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

/// Runs the engine's own setup of a document, from which on the page's turn is timed: a slow start
/// never says the page hangs. Once a turn at most, or a script that repeats it would never be found
/// to hang.
pub(crate) fn off_the_turn_clock<R>(setup: impl FnOnce() -> R) -> R {
    let Some(site) = TURN.take().filter(|site| site.turn_started_ns.load(Ordering::SeqCst) != 0) else { return setup() };
    site.set_turn_clock(0);
    let made = setup();
    let started = Watchdog::now_ns();
    site.set_turn_clock(started);
    WATCHDOG.expect(started.saturating_add(site.threshold_ns));
    made
}

/// Times the turns of every site in the process on one thread. It sleeps until the earliest turn
/// it knows of is overdue, so while pages take their turns it wakes once per threshold at most,
/// and with no turn running it sleeps on. A turn costs its site two atomic accesses here.
struct Watchdog {
    sites: Mutex<WatchedSites>,
    wake: Condvar,
    /// When the thread looks at the turns next; zero while it is looking.
    looks_ns: AtomicU64,
}

#[derive(Default)]
struct WatchedSites {
    sites: Vec<Arc<Shared>>,
    running: bool,
}

static WATCHDOG: Watchdog = Watchdog {
    sites: Mutex::new(WatchedSites { sites: Vec::new(), running: false }), wake: Condvar::new(), looks_ns: AtomicU64::new(0),
};

/// A site's place in the [`Watchdog`], until it is dropped.
struct Watched(Arc<Shared>);

impl Drop for Watched {
    fn drop(&mut self) {
        WATCHDOG.sites.lock().unwrap_or_else(|e| e.into_inner()).sites.retain(|site| !Arc::ptr_eq(site, &self.0));
    }
}

impl Watchdog {
    /// Nanoseconds since the first call in the process, never zero.
    fn now_ns() -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
    }

    fn watch(&'static self, site: &Arc<Shared>) -> std::io::Result<Watched> {
        let mut watched = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        if !watched.running {
            thread::Builder::new().name("site-watchdog".into()).spawn(|| self.run())?;
            watched.running = true;
        }
        watched.sites.push(site.clone());
        Ok(Watched(site.clone()))
    }

    /// A turn that began, stored before this call, is overdue at `due`.
    fn expect(&self, due: u64) {
        if due >= self.looks_ns.load(Ordering::SeqCst) { return; }
        // The thread holds the lock from its last look until it sleeps.
        drop(self.sites.lock().unwrap_or_else(|e| e.into_inner()));
        self.wake.notify_one();
    }

    fn run(&self) {
        let mut watched = self.sites.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            self.looks_ns.store(0, Ordering::SeqCst);
            let now = Self::now_ns();
            let earliest = |sites: &[Arc<Shared>]| sites.iter().filter_map(|site| site.turn_deadline()).min().unwrap_or(u64::MAX);
            let late: Vec<_> = watched.sites.iter().filter(|site| site.turn_deadline().is_some_and(|due| due <= now) && site.report_overdue(now)).cloned().collect();
            if !late.is_empty() {
                // The host's wake is its own code: it may start or end a site.
                drop(watched);
                for site in late { let _ = catch_unwind(AssertUnwindSafe(|| site.wake_ui())); }
                watched = self.sites.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let due = earliest(&watched.sites);
            self.looks_ns.store(due, Ordering::SeqCst);
            // A turn that began before the store did not see it.
            if earliest(&watched.sites) < due { continue; }
            watched = if due == u64::MAX {
                self.wake.wait(watched).unwrap_or_else(|e| e.into_inner())
            } else {
                self.wake.wait_timeout(watched, Duration::from_nanos(due.saturating_sub(Self::now_ns()))).unwrap_or_else(|e| e.into_inner()).0
            };
        }
    }
}

pub struct ThreadSiteTransport {
    shared: Arc<Shared>,
    events: Mutex<mpsc::Receiver<EventPacket>>,
    refused_scenes: AtomicU64,
    /// Tabs asked for a whole scene after a refusal, until a scene of theirs arrives sound.
    resyncing: Mutex<HashSet<u64>>,
    trace_enabled: AtomicBool,
    trace: Mutex<TraceRecorder>,
    worker: Option<JoinHandle<()>>,
    watchdog: Option<Watched>,
}

impl ThreadSiteTransport {
    pub(crate) fn has_capacity(&self) -> bool {
        self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).commands.len() < INBOX_CAPACITY
    }

    pub(crate) fn serialize_queues(&self) { self.shared.serialized.store(true, Ordering::Release); }

    pub fn spawn(config: SiteTransportConfig, measurer: Box<dyn SiteTextMeasurerOps>) -> Result<Self, SiteError> {
        let (shared, receiver) = Shared::channel(config.scenes && measurer.shaper_catalog().is_some(), config.ui_wake, config.unresponsive_threshold);
        let recorder = TraceRecorder::from_env();
        let trace_enabled = AtomicBool::new(recorder.is_enabled());
        let mut transport = Self {
            shared: shared.clone(), events: Mutex::new(receiver), refused_scenes: AtomicU64::new(0), resyncing: Mutex::default(),
            trace_enabled, trace: Mutex::new(recorder), worker: None, watchdog: None,
        };
        let name = format!("site-{}", config.site_key.0);
        transport.watchdog = Some(WATCHDOG.watch(&shared).map_err(|e| SiteError::Crashed(e.to_string()))?);
        let stack_size = config.stack_size;
        transport.worker = Some(thread::Builder::new().name(name).stack_size(stack_size)
            .spawn(move || {
                if let Some(started) = config.thread_started { started(); }
                SiteWorker::new(shared, config.services, HeapTrim::new(config.release_heap, config.heap_trim_interval, Instant::now()), config.create_session, stack_size, measurer).run()
            })
            .map_err(|e| SiteError::Crashed(e.to_string()))?);
        Ok(transport)
    }

    pub fn new(site_key: SiteKey, services: BrowserServicesHandle, measurer: Box<dyn SiteTextMeasurerOps>) -> Result<Self, SiteError> {
        Self::spawn(SiteTransportConfig::new(site_key, services), measurer)
    }

    /// Scene frames refused as they arrived: corrupt, past the scene limits, or not their
    /// frame's.
    pub fn refused_scenes(&self) -> u64 { self.refused_scenes.load(Ordering::Relaxed) }

    /// Asks `tab_id` for a whole scene after one of its scene frames was refused: once, until
    /// a scene of the tab arrives sound, as a whole scene refused too would be refused again.
    /// The request is the transport's own, so a full inbox does not turn it away.
    fn resync_scene(&self, tab_id: u64) {
        self.refused_scenes.fetch_add(1, Ordering::Relaxed);
        if !self.resyncing.lock().unwrap_or_else(|e| e.into_inner()).insert(tab_id) { return; }
        let serialized = self.shared.serialized.load(Ordering::Acquire);
        let Ok(mut request) = QueuedRequest::new(SiteCommand::RequestFullScene { tab_id }, false, serialized) else { return };
        let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if self.shared.terminated.load(Ordering::Acquire) { return; }
        coalesce_tail(&mut inbox.commands, &mut request);
        inbox.commands.push(request);
        self.shared.ready.notify_one();
    }

    /// Enables live protocol trace recording on this transport (also activated by `MAKEPAD_WEB_TRACE_CHECK=1`).
    pub fn enable_trace_check(&self) {
        self.trace.lock().unwrap_or_else(|e| e.into_inner()).set_enabled(true);
        self.trace_enabled.store(true, Ordering::Release);
    }

    /// Records a compositor-side protocol event (e.g. `Vsync`, `DeadlinePresent`, `Quiescent`).
    pub fn record_trace_event(&self, event: ProtocolEvent) {
        if self.trace_enabled.load(Ordering::Acquire) {
            self.trace.lock().unwrap_or_else(|e| e.into_inner()).record(event);
        }
    }

    /// Returns a snapshot of recorded protocol events on this transport.
    pub fn trace_events(&self) -> Vec<ProtocolEvent> {
        self.trace.lock().unwrap_or_else(|e| e.into_inner()).events().to_vec()
    }

    /// Validates all recorded compositor and WebMCP events on this transport.
    pub fn check_protocol_trace(&self) -> Result<(), ProtocolViolation> {
        self.trace.lock().unwrap_or_else(|e| e.into_inner()).check()
    }
}

/// Coalescing metadata shared by the transport and a backpressured sender.
/// No need to decode unrelated messages on a serialized lane.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueKind { Barrier, Scroll((u64, u64)), Layers((u64, u64), bool), SceneScroll, Wheel, Render, PointerMove, Resize, FullScene }

impl QueueKind {
    /// The newest command takes its place at the tail. A query, navigation or
    /// other observing input must see all changes before it, per placement.
    fn previous(self, tab: Option<u64>, queue: impl DoubleEndedIterator<Item = (Option<u64>, Self)> + ExactSizeIterator) -> Option<(usize, Option<usize>)> {
        use QueueKind::*;
        if self == Barrier { return None; }
        let mut next = None;
        let mut earlier = queue.enumerate().rev();
        while let Some((i, (id, kind))) = earlier.next() {
            if id != tab {
                if id.is_none() || matches!(self, Wheel | SceneScroll) { break; }
                continue;
            }
            if kind == self {
                // Superseding a render can join two updates that the old
                // callback kept separate. Only drop whole replacements.
                let mut redundant = None;
                if self == Render && matches!(next, Some(Scroll(_) | Resize)) {
                    if let Some((j, (id, before))) = earlier.find(|(_, (id, _))| id.is_none() || *id == tab) {
                        if id == tab && Some(before) == next { redundant = Some(j); }
                    }
                }
                return Some((i, redundant));
            }
            next = Some(kind);
            match (self, kind) {
                (Wheel | SceneScroll, _) | (_, Barrier | Wheel | SceneScroll) => break,
                // A frame callback can read the viewport and all scroll offsets.
                (Resize | Scroll(_) | Layers(..), Render) => break,
                // An inner-only update and a root-only one are disjoint.
                (Scroll(a), Layers(b, false)) | (Layers(a, false), Scroll(b)) if a == b => {}
                // A pointer handler observes the viewport and scroll offsets
                // at its position in the input stream, including during drag.
                (Scroll(_) | Layers(..) | Resize | PointerMove, Scroll(_) | Layers(..) | Resize | PointerMove) => break,
                _ => {}
            }
        }
        None
    }
}

impl SiteCommand {
    fn queue_kind(&self) -> QueueKind {
        use QueueKind::*;
        match self {
            Self::SyncScroll { nav_epoch, doc_incarnation, .. } => Scroll((*nav_epoch, *doc_incarnation)),
            Self::SyncLayerScrolls { nav_epoch, doc_incarnation, root, .. } => Layers((*nav_epoch, *doc_incarnation), root.is_some()),
            Self::SyncScrolls(_) => SceneScroll,
            Self::Wheel { .. } => Wheel,
            Self::RequestFullScene { .. } => FullScene,
            Self::RenderOpportunity { .. } => Render,
            Self::Resize { .. } | Self::Page { cmd: wt::PageCommand::Input(wt::WebInputEvent::Resize { .. }), .. } => Resize,
            Self::Page { cmd: wt::PageCommand::Input(wt::WebInputEvent::MouseMove { .. }), .. } => PointerMove,
            _ => Barrier,
        }
    }

    /// Whether a newer command of this kind can subsume queued work.
    pub fn can_coalesce(&self) -> bool { self.queue_kind() != QueueKind::Barrier }

    /// Enqueues a refused send in the same order as the receiving inbox.
    pub fn queue_for_retry(mut self, queue: &mut std::collections::VecDeque<Self>) {
        if let Some((i, redundant)) = self.queue_kind().previous(self.tab_id(), queue.iter().map(|c| (c.tab_id(), c.queue_kind()))) {
            if self.absorb(&queue[i]) {
                queue.remove(i);
                if let Some(j) = redundant { queue.remove(j); }
            }
        }
        queue.push_back(self);
    }

    /// Called only on matching kinds, tabs and epochs. The replacement carries
    /// the newest sequence, so its acknowledgement covers both commands.
    fn absorb(&mut self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Wheel { nav_epoch, doc_incarnation, wheel_seq, dispatch, act, prediction, x, y, dx, dy, .. },
                Self::Wheel { nav_epoch: nav, doc_incarnation: doc, wheel_seq: seq, dispatch: previous, act: before,
                    prediction: old, x: px, y: py, dx: sx, dy: sy, .. }) => {
                if (*nav_epoch, *doc_incarnation) != (*nav, *doc) || act != before { return false; }
                // A different point can hit another scroller or a listener
                // that cancels only one of the two wheel events.
                if *x != *px || *y != *py || !x.is_finite() || !y.is_finite() { return false; }
                // A reversal can move away from a clamped edge. Summing it
                // with the motion into the edge would lose that movement.
                let sum = (*dx + sx, *dy + sy);
                if *wheel_seq <= *seq || !sum.0.is_finite() || !sum.1.is_finite()
                    || !dispatch.coalescing(*previous).can_sum(wt::Point::new(*dx, *dy), wt::Point::new(*sx, *sy)) { return false; }
                *dispatch = *previous;
                if prediction.is_none() { *prediction = *old; }
                (*dx, *dy) = sum;
                true
            }
            (Self::SyncLayerScrolls { scroll_seq, root, layers, .. }, Self::SyncLayerScrolls { scroll_seq: seq, layers: old, .. }) => {
                if *scroll_seq < *seq || root.is_some_and(|p| !p.x.is_finite() || !p.y.is_finite())
                    || layers.iter().any(|&(_, x, y)| !x.is_finite() || !y.is_finite()) { return false; }
                // The usual case is the same one moving layer, with no allocation.
                if !old.iter().map(|l| l.0).eq(layers.iter().map(|l| l.0)) {
                    let updated: HashSet<_> = layers.iter().map(|l| l.0).collect();
                    layers.extend(old.iter().filter(|l| !updated.contains(&l.0)));
                }
                true
            }
            (Self::SyncScrolls(new), Self::SyncScrolls(old)) => {
                let ([from], [to]) = (old.updates.as_slice(), new.updates.as_slice()) else { return false };
                (old.placement_id, old.doc_incarnation, old.nav_epoch, old.scroll_epoch)
                    == (new.placement_id, new.doc_incarnation, new.nav_epoch, new.scroll_epoch)
                    && from.key == to.key && to.key.placement_id == new.placement_id
                    && new.scroll_seq > old.scroll_seq && to.seq > from.seq && to.offset.x.is_finite() && to.offset.y.is_finite()
            }
            _ => true,
        }
    }
}

/// Compact before checking capacity. Only related wheel or scroll packets
/// need their payloads merged, even for an inbox carrying encoded requests.
fn coalesce_tail(commands: &mut Vec<QueuedRequest>, cmd: &mut QueuedRequest) {
    use crate::site_wire::codec::{decode_command, encode_command};
    let Some((i, redundant)) = cmd.kind.previous(cmd.tab_id, commands.iter().map(|q| (q.tab_id, q.kind))) else { return };
    if matches!(cmd.kind, QueueKind::Wheel | QueueKind::Layers(..) | QueueKind::SceneScroll) {
        match (&mut cmd.cmd, &commands[i].cmd) {
            (Packet::Native(new), Packet::Native(old)) => if !new.absorb(old) { return; },
            (Packet::Bytes(new), Packet::Bytes(old)) => {
                let (Ok(mut next), Ok(prev)) = (decode_command(new), decode_command(old)) else { return };
                if !next.absorb(&prev) { return; }
                let Ok(bytes) = encode_command(&next) else { return };
                *new = bytes;
            }
            _ => return,
        }
    }
    commands.remove(i);
    if let Some(j) = redundant { commands.remove(j); }
}

impl SiteTransport for ThreadSiteTransport {
    fn starts_scenes(&self) -> bool { self.shared.scenes }

    fn send(&self, cmd: SiteCommand) -> Result<(), SiteError> {
        if matches!(cmd, SiteCommand::Terminate) { self.terminate(); return Ok(()); }
        let close = if let SiteCommand::CloseTab { tab_id } = &cmd { Some(*tab_id) } else { None };
        let trace_event = self.trace_enabled.load(Ordering::Acquire).then(|| ProtocolEvent::from_site_command(&cmd)).flatten();
        let mut request = QueuedRequest::new(cmd, false, self.shared.serialized.load(Ordering::Acquire))?;
        let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if self.shared.terminated.load(Ordering::Acquire) { return Err(Shared::stopped_error(&inbox)); }
        if let Some(tab_id) = close {
            *inbox.pending_closes.entry(tab_id).or_default() += 1;
            if let Some(flag) = inbox.aborts.get(&tab_id) { flag.store(true, Ordering::Release); }
        } else {
            // Close requests bypass capacity. If even a replacement cannot
            // fit, leave the original packet intact for the caller's retry.
            if inbox.commands.len() > INBOX_CAPACITY { return Err(SiteError::Busy); }
            coalesce_tail(&mut inbox.commands, &mut request);
            self.shared.check_capacity(&inbox)?;
        }
        if let Some(event) = trace_event { self.trace.lock().unwrap_or_else(|e| e.into_inner()).record(event); }
        inbox.commands.push(request);
        self.shared.ready.notify_one();
        Ok(())
    }

    fn try_recv(&self) -> Option<SiteEvent> {
        let EventPacket { event, scene } = self.events.lock().unwrap_or_else(|e| e.into_inner()).try_recv().ok()?;
        // A scene frame that is refused costs its frame the scene, never the site its life.
        let event = match event {
            Packet::Native(event) => Ok(event),
            Packet::Bytes(bytes) => crate::site_wire::codec::decode_event_with_scene(&bytes, scene.as_deref()).map(|(event, refused)| {
                match (refused, &event) {
                    (Some(tab_id), _) => self.resync_scene(tab_id),
                    (None, SiteEvent::Frame(CommittedFrame { tab_id, scene: Some(_), .. })) if self.refused_scenes() != 0 => {
                        self.resyncing.lock().unwrap_or_else(|e| e.into_inner()).remove(tab_id);
                    }
                    _ => {}
                }
                event
            }),
        };
        let event = event.unwrap_or_else(|e| {
            self.terminate();
            SiteEvent::Crashed { tab_id: 0, reason: e.to_string() }
        });
        if self.trace_enabled.load(Ordering::Acquire) {
            self.trace.lock().unwrap_or_else(|e| e.into_inner()).record_site_event(&event);
        }
        Some(event)
    }

    fn query_sync(&self, tab_id: u64, query: SiteQuery, timeout: Duration) -> Result<SiteReply, SiteError> {
        let (tx, rx) = mpsc::channel();
        let req_id = {
            let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.check_capacity(&inbox)?;
            inbox.next_id = inbox.next_id.wrapping_add(1);
            let req_id = inbox.next_id;
            let cmd = SiteCommand::Query { req_id, tab_id, query };
            if self.trace_enabled.load(Ordering::Acquire) {
                if let Some(ProtocolEvent::WebMcp { message, .. }) = ProtocolEvent::from_site_command(&cmd) {
                    self.trace.lock().unwrap_or_else(|e| e.into_inner()).record(ProtocolEvent::WebMcp {
                        tab_id, req_id, message, sync: true,
                    });
                }
            }
            let request = QueuedRequest::new(cmd, true, self.shared.serialized.load(Ordering::Acquire))?;
            inbox.pending_queries.insert(req_id, tx);
            inbox.commands.push(request);
            self.shared.ready.notify_one();
            req_id
        };
        match rx.recv_timeout(timeout) {
            Ok(packet) => {
                let reply = packet.unpack(crate::site_wire::codec::decode_reply)?;
                if self.trace_enabled.load(Ordering::Acquire) {
                    self.trace.lock().unwrap_or_else(|e| e.into_inner()).record_reply(req_id, true, &reply);
                }
                match reply { SiteReply::Error(error) => Err(error), reply => Ok(reply) }
            }
            Err(error) => {
                let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
                inbox.pending_queries.remove(&req_id);
                if self.is_alive() && error == mpsc::RecvTimeoutError::Timeout { Err(SiteError::Timeout) }
                else { Err(Shared::stopped_error(&inbox)) }
            }
        }
    }

    fn terminate(&self) { self.shared.stop(None); }
    fn is_alive(&self) -> bool { !self.shared.terminated.load(Ordering::Acquire) }
    fn terminate_detached(&mut self) { self.terminate(); drop((self.worker.take(), self.watchdog.take())); }
}

impl Drop for ThreadSiteTransport {
    fn drop(&mut self) {
        self.terminate();
        self.watchdog = None;
        if let Some(thread) = self.worker.take().filter(|t| t.thread().id() != thread::current().id()) { let _ = thread.join(); }
    }
}

impl SiteCommand {
    fn tab_id(&self) -> Option<u64> {
        use SiteCommand::*;
        match self {
            TraverseTo { tab_id, .. } | PlaceTab { tab_id, .. } | OpenTab { tab_id, .. } | CloseTab { tab_id } | OpenFrom { tab_id, .. } | Replace { tab_id, .. }
            | Page { tab_id, .. } | Resize { tab_id, .. } | SetVisible { tab_id, .. }
            | Popup { tab_id, .. } | SyncLayerScrolls { tab_id, .. } | DeliverStorageEvent { tab_id, .. }
            | SetScrollGestureActive { tab_id, .. } | SyncScroll { tab_id, .. } | Wheel { tab_id, .. } | RenderOpportunity { tab_id, .. }
            | SetPerfMonitoring { tab_id, .. } | SetNetworkToolsOpen { tab_id, .. } | HibernateTab { tab_id }
            | FreezeTab { tab_id } | ThawTab { tab_id, .. }
            | CompleteSurfaceLoad { tab_id, .. } | NavigateSurface { tab_id, .. } | DeliverFrameMessage { tab_id, .. } | BindSurface { tab_id, .. } | Query { tab_id, .. }
            | RequestFullScene { tab_id } | ObserveWheel { tab_id, .. } => Some(*tab_id),
            SyncScrolls(sync) => Some(sync.placement_id),
            FontsChanged { .. } | SetTimezone { .. } | SetJitEnabled(_) | MemoryPressure(_) | Terminate => None,
        }
    }
}

#[path = "wheel_regions.rs"]
pub(crate) mod wheel_regions;

struct WebFont {
    handle: FontHandle,
    family: String,
    min: u16,
    max: u16,
    italic: bool,
    data: Arc<[u8]>,
}

impl WebFont {
    fn install(&self, m: &mut dyn SiteTextMeasurerOps) {
        m.put_web_font_with_range(self.family.clone(), self.min, self.max, self.italic, self.data.clone());
    }
}

/// What a frame tells the compositor about scrolling the page by itself, kept while what it
/// depends on lasts: the shift plan per list structure, the inner scroll containers per paint,
/// and the non-passive wheel rects.
#[derive(Default)]
struct ScrollRegions {
    plan: Option<(u64, Arc<makepad_web_paint::ScrollShiftPlan>)>,
    nested: Option<((u64, u64), Vec<makepad_web_paint::NestedScrollRect>)>,
    wheel_rects: Option<(WheelKey, Vec<wt::Rect>)>,
    observed: Option<((u64, u64, (u64, usize)), bool)>,
    wheel_path: Option<((u64, u64, u64, (u64, usize), makepad_web_dom::NodeId), bool)>,
}

/// What the non-passive wheel rects depend on: document, DOM, listeners, layout and geometry
/// generations, the viewport, its scroll and the paint cache's window.
type WheelKey = ((u64, u64, (u64, usize)), (u64, u64), (wt::Size, wt::Point, Option<wt::Rect>));

impl ScrollRegions {
    /// An observer may add a cancelable handler on its own event path.
    /// Only changes to that path or its listeners need another check.
    fn cancelable_wheel(&mut self, s: &PageSession) -> Option<wt::Point> {
        let h = &s.host;
        let w = h.input.wheel_transaction.as_ref().filter(|w| w.observed)?;
        let key = (s.document, h.document_incarnation(), s.dom().generation(), h.events.listener_stamp(), w.target);
        let cancels = match self.wheel_path {
            Some((at, cancels)) if at == key => cancels,
            _ => self.wheel_path.insert((key, h.events.can_cancel_wheel(h, w.target))).1,
        };
        (cancels && h.has_box(w.target)).then_some(w.at)
    }

    /// A wheel transaction stays with its original target even if that
    /// target has scrolled out from under the pointer.
    fn observed(&mut self, s: &PageSession) -> bool {
        let key = (s.document, s.host.document_incarnation(), s.host.events.listener_stamp());
        match self.observed {
            Some((at, observed)) if at == key => observed,
            _ => self.observed.insert((key, s.host.events.observes_wheel())).1,
        }
    }

    /// The list's overlay scrollbars use only the user-scrollable extent,
    /// as on a flattened scene. The frame keeps the full range for script
    /// and Find. A list has no per-axis wheel locks, so the page handles
    /// its wheel chain when a locked axis could otherwise move.
    fn prepare_list(&mut self, s: &PageSession, list: &mut wt::DisplayList) -> (bool, wt::Rect, Arc<makepad_web_paint::ScrollShiftPlan>) {
        let [x, y] = s.host.viewport_scrolling(s.host.page.doc).locked;
        let content = list.content_size;
        let port = list.scrollbars.port(list.viewport);
        if x { list.content_size.width = content.width.min(port.width); }
        if y { list.content_size.height = content.height.min(port.height); }
        let scroll = s.paint_tree().viewport_scroll;
        let viewport_rect = wt::Rect::new(scroll.x, scroll.y, list.viewport.width, list.viewport.height);
        // The cache's window describes the list only if the list is the one it holds.
        let Some(win) = s.host.paint_cache.windowed()
            .filter(|w| w.list.items.len() == list.items.len() && w.list.items.first() == list.items.first())
        else { return (false, viewport_rect, Arc::default()) };
        let gen = s.frame_structure_gen();
        let plan = match &self.plan {
            Some((at, plan)) if *at == gen => plan.clone(),
            _ => self.plan.insert((gen, Arc::new(win.shift_plan()))).1.clone(),
        };
        (win.can_compositor_shift() && content == list.content_size, win.window_rect, plan)
    }

    fn nested(&mut self, s: &PageSession) -> Vec<makepad_web_paint::NestedScrollRect> {
        let key = (s.document, s.host.paint_cache.geometry_gen);
        match &self.nested {
            Some((at, rects)) if *at == key => rects.clone(),
            _ => self.nested.insert((key, makepad_web_paint::collect_nested_scroll_rects(s.paint_tree()))).1.clone(),
        }
    }

    /// Where a wheel goes to the page rather than the compositor (viewport CSS px): over the
    /// boxes of the elements a non-passive wheel listener or an `onwheel` attribute may cancel
    /// it on, in the document, its frames' documents and their shadow trees; the whole viewport
    /// for one on the page's window, document, root or body. Nothing for passive listeners.
    /// Finding them costs the listeners and the elements with such an attribute, not the document.
    fn non_passive(&mut self, s: &PageSession, viewport: wt::Size) -> Vec<wt::Rect> {
        let (h, dom) = (&s.host, s.dom());
        // Frames have trees and scrolls of their own, and pending layout answers differently.
        let cacheable = h.frames.by_iframe.is_empty() && !h.dirty.layout_pending() && !h.dirty.style && !h.dirty.engine;
        let wheel_key: WheelKey = ((s.document, dom.generation(), h.events.listener_stamp()), (h.paint_cache.layout_gen, h.paint_cache.geometry_gen),
            (viewport, h.paint_tree.viewport_scroll, h.paint_cache.windowed().map(|w| w.window_rect)));
        if let Some((_, rects)) = self.wheel_rects.as_ref().filter(|(at, _)| cacheable && *at == wheel_key) { return rects.clone(); }
        let rects = wheel_regions::non_passive_wheel_rects(h, &non_passive_targets(s), viewport);
        self.wheel_rects = cacheable.then(|| (wheel_key, rects.clone()));
        rects
    }
}

/// The targets of the page's non-passive wheel listeners and `onwheel` attributes. The ones
/// in no shown document are left out by `wheel_targets`.
fn non_passive_targets(s: &PageSession) -> wheel_regions::NonPassiveWheelTargets {
    let (h, dom) = (&s.host, s.dom());
    let attrs = wheel_regions::wheel_targets(h, dom.wheel_handler_elements().map(crate::events_js::EventTargetKey::Node));
    h.events.non_passive_wheel_targets(h).merge(attrs)
}

/// The child document bound to `surface` behind the `<iframe>` box `id`, while its load is the
/// frame's current one.
fn bound_child(host: &crate::js_host::WebHost, id: makepad_web_layout::LayoutNodeId, surface: wt::SurfaceId) -> Option<u64> {
    let iframe = crate::tree_build::dom_node(id, &host.owners)?;
    let f = host.frames.by_iframe.get(&iframe)?;
    let (request, binding) = f.remote?;
    (f.active && request.load == f.load_id && binding == Some(surface)).then(|| u64::from(f.doc.0.get()))
}

/// The paint tree indexes bound child surfaces, so ordinary pages skip the list in O(1).
/// Resolve the child documents once, then walk paint order with one state per open scope.
fn collect_embedded_surface_placements(list: &wt::DisplayList, host: &crate::js_host::WebHost,
    viewport: wt::Rect) -> Vec<wt::EmbeddedSurfacePlacement> {
    use crate::a11y_tree::rect_intersect;
    use makepad_web_layout::transform_3d::IDENTITY4;
    use makepad_web_paint::{from_affine, mul4, projected_bounds, shows_back, Mat4};
    use wt::{ClipShape, DisplayItem::*, Rect};

    let tree = &host.paint_tree;
    if tree.embedded_surfaces.is_empty() { return Vec::new(); }
    let children: HashMap<_, _> = tree.embedded_surfaces.iter().filter_map(|(&id, &surface)| {
        Some((surface, (bound_child(host, id, surface)?, tree.find(id)?.content_box)))
    }).collect();
    if children.is_empty() { return Vec::new(); }

    #[derive(Clone, Copy)]
    struct State {
        transform: Mat4,
        clip: Rect,
        scroll: Option<wt::ScrollId>,
        opacity: f32,
    }

    impl State {
        fn clipped(&self, rect: Rect) -> Rect {
            if let Some(bounds) = projected_bounds(&self.transform, rect) {
                return rect_intersect(self.clip, bounds);
            }
            // A plane crossing the eye has no finite projected bounds. Keep its
            // enclosing clip unless the entire rectangle is behind the viewer.
            let m = &self.transform;
            let far = |a: f32, b: f32, k: f64| (f64::from(a) * k).max(f64::from(b) * k);
            let w = far(rect.x, rect.right(), m[3]) + far(rect.y, rect.bottom(), m[7]) + m[15];
            if w > 0. { self.clip } else { Rect::ZERO }
        }

        fn project(&mut self, matrix: [f32; 16], backface_hidden: bool) {
            self.transform = mul4(&self.transform, &matrix.map(f64::from));
            if backface_hidden && shows_back(&self.transform) { self.clip = Rect::ZERO; }
        }
    }

    let mut result = Vec::new();
    let mut state = State { transform: IDENTITY4, clip: viewport, scroll: None, opacity: 1. };
    let mut stack = Vec::new();
    let mut scenes = Vec::new();
    for (index, item) in list.items.iter().enumerate() {
        match item {
            PushClip { rect, .. } | PushMask { bounds: rect } => {
                stack.push(state);
                state.clip = state.clipped(*rect);
            }
            PushClipShape(shape) => {
                stack.push(state);
                let bounds = match &**shape {
                    ClipShape::Ellipse { center, radii } => Rect::new(center.x - radii.width, center.y - radii.height,
                        2. * radii.width, 2. * radii.height),
                    ClipShape::Polygon { points, .. } => {
                        let (mut x, mut y, mut r, mut b) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                        for p in points { (x, y, r, b) = (x.min(p.x), y.min(p.y), r.max(p.x), b.max(p.y)); }
                        if points.len() < 3 { Rect::ZERO } else { Rect::new(x, y, r - x, b - y) }
                    }
                };
                state.clip = state.clipped(bounds);
            }
            PushSvgClipPath(_) => stack.push(state),
            PushSvgMask(mask) => {
                stack.push(state);
                state.clip = state.clipped(mask.bounds);
            }
            PushScroll { id, offset } => {
                stack.push(state);
                state.scroll = (id.0 != 0).then_some(*id);
                state.transform = mul4(&state.transform, &from_affine([1., 0., 0., 1., -offset.x, -offset.y]));
            }
            PushTransform(t) => {
                stack.push(state);
                state.transform = mul4(&state.transform, &from_affine(*t));
            }
            PushTransform3D(t) => {
                stack.push(state);
                state.project(t.matrix, t.backface_hidden);
            }
            PushScene3D => scenes.push(state),
            PopScene3D => { scenes.pop(); }
            BeginPlane3D(p) => {
                stack.push(state);
                // Even nested planes are placed relative to the enclosing scene.
                if let Some(scene) = scenes.last() { state = *scene; }
                state.project(p.matrix, p.backface_hidden);
            }
            PushOpacity(alpha) => {
                stack.push(state);
                state.opacity *= alpha.clamp(0., 1.);
            }
            PopClip | PopMask | PopScroll | PopTransform | PopTransform3D | EndPlane3D | PopOpacity => {
                if let Some(parent) = stack.pop() { state = parent; }
            }
            EmbedSurface { surface_id, rect, clip_radii } => {
                let Some(&(frame_id, size)) = children.get(surface_id) else { continue };
                if size.width <= 0. || size.height <= 0. { continue; }
                let child = from_affine([1., 0., 0., 1., rect.x, rect.y]);
                let transform_to_parent = mul4(&state.transform, &child).map(|v| v as f32);
                let visible_clip_rect = state.clipped(*rect);
                // Paint emits an empty hit region after an iframe with pointer-events: none.
                let disabled = matches!(list.items.get(index + 1), Some(SurfaceHitRegion { surface_id: id, rect, .. })
                    if id == surface_id && (rect.width <= 0. || rect.height <= 0.));
                result.push(wt::EmbeddedSurfacePlacement {
                    surface_id: *surface_id, frame_id, content_rect: *rect, visible_clip_rect,
                    clip_radii: *clip_radii, transform_to_parent, scroll_id: state.scroll,
                    effective_opacity: state.opacity, paint_order: index as u32,
                    hit_test_exempt: disabled || visible_clip_rect == Rect::ZERO,
                });
            }
            _ => {}
        }
    }
    result
}

/// One hit in a nested placement, retaining the projection for a later
/// wheel acknowledgement even if the embedded surface has since scrolled.
#[derive(PartialEq)]
pub struct EmbeddedHit {
    pub parent: wt::SurfaceId,
    pub at: wt::Point,
    pub local: wt::Point,
    transform: makepad_web_paint::Mat4,
}

impl EmbeddedHit {
    pub fn mixes_wheel_axes(&self) -> bool { makepad_web_paint::WheelDelta::mixes_axes(&self.transform) }

    pub fn hit(parent: wt::SurfaceId, at: wt::Point, p: &wt::EmbeddedSurfacePlacement, viewport: wt::Size) -> Option<Self> {
        if p.hit_test_exempt || !p.visible_clip_rect.contains(at) || !(viewport.width > 0. && viewport.height > 0.) {
            return None;
        }
        let transform = p.transform_to_parent.map(f64::from);
        let (local, _) = makepad_web_paint::unproject(&transform, at)?;
        let rect = p.content_rect;
        let point = wt::Point::new(rect.x + local.x, rect.y + local.y);
        if !rect.contains(point) || makepad_web_paint::rounded_rect_sdf(point, rect, p.clip_radii) > 0. { return None; }
        Some(Self { parent, at, local, transform })
    }

    pub fn child_delta(&self, delta: wt::Point) -> wt::Point {
        let end = wt::Point::new(self.at.x + delta.x, self.at.y + delta.y);
        makepad_web_paint::unproject(&self.transform, end).map_or(wt::Point::ZERO,
            |(end, _)| wt::Point::new(end.x - self.local.x, end.y - self.local.y))
    }

    pub fn parent_delta(&self, remainder: wt::Point) -> Option<wt::Point> {
        let x = f64::from(self.local.x + remainder.x);
        let y = f64::from(self.local.y + remainder.y);
        let m = &self.transform;
        let h = |i: usize| m[i]*x + m[4+i]*y + m[12+i];
        let w = h(3);
        if w <= 0. { return None; }
        let d = wt::Point::new((h(0)/w) as f32 - self.at.x, (h(1)/w) as f32 - self.at.y);
        (d.x.is_finite() && d.y.is_finite()).then_some(d)
    }
}

#[derive(Clone, Copy)]
struct PendingWebMcp {
    req_id: u64,
    sync: bool,
    call_id: u64,
}

/// Exactly one producer paints a site's frame. A scene is built after the
/// resources of its turn have been assigned revisions. Some features edit a
/// display list after painting and need that pipeline while they are active.
#[derive(Clone, Copy, Default)]
pub(crate) enum SitePaint {
    #[default]
    List,
    Scene,
    Pending { stats: bool },
    ListForEffects,
}

impl SitePaint {
    fn active(self) -> bool { matches!(self, Self::Scene | Self::Pending { .. }) }
}

impl PageSession {
    pub(crate) fn prepare_site_scene(&mut self, held: bool, stats: bool) -> bool {
        if matches!(self.site_paint, SitePaint::List) { return false; }
        let host = &mut self.host;
        crate::interaction::carousel_active::frame_reconcile(host);
        if !host.sub.view_transitions.lives.is_empty() || !host.sub.highlights.is_empty()
            || host.webmcp.filled_password || (crate::paint_worklet_css::in_use()
                && (crate::paint_worklet_js::has_worklet(host, host.page.doc)
                    || host.frames.by_doc.keys().any(|&doc| crate::paint_worklet_js::has_worklet(host, doc)))) {
            self.site_paint = SitePaint::ListForEffects;
            host.paint_cache.scene = None;
            return false;
        }
        if !held {
            let stats = stats || matches!(self.site_paint, SitePaint::Pending { stats: true });
            self.site_paint = SitePaint::Pending { stats };
            self.site_opacity.clear();
            self.site_frame_gen = None;
            while host.paint_cache.take_frame_list().is_some() {}
        }
        true
    }
}

/// Damage accumulated between two emitted scenes. Full layout, document
/// replacement or a mutation without precise bounds drops this base entirely.
#[derive(Default)]
pub(crate) struct ScenePaint {
    dirty: HashSet<LayoutNodeId>,
    positioned: Vec<LayoutNodeId>,
    change: Option<SceneChange>,
    pub(crate) overflow_changed: bool,
    splice: Option<(usize, usize, Vec<usize>)>,
    pub(crate) tracks: Vec<wt::display_list::CompositorAnimTrack>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum SceneChange {
    Opacity,
    Transforms,
    /// Transforms and opacities, on one box or on several.
    Effects,
    Colors,
    Nodes,
}

impl SceneChange {
    fn and(self, other: Self) -> Self {
        use SceneChange::{Effects, Opacity, Transforms};
        match (self, other) {
            (a, b) if a == b => a,
            (Opacity | Transforms | Effects, Opacity | Transforms | Effects) => Effects,
            _ => Self::Nodes,
        }
    }
}

impl ScenePaint {
    /// One edit whose retained slots the layout and spatial index agree
    /// about. Multiple edits without publication need a full restack.
    pub(crate) fn splice(mut self: Box<Self>, parent: usize, tail: usize, moved: &[usize]) -> Option<Box<Self>> {
        if self.splice.is_some() || self.change.is_some() || !self.positioned.is_empty() { return None; }
        self.splice = Some((parent, tail, moved.to_vec()));
        Some(self)
    }

    fn mark(&mut self, id: LayoutNodeId, change: SceneChange) {
        self.dirty.insert(id);
        self.change = Some(self.change.map_or(change, |before| before.and(change)));
    }

    pub(crate) fn changed(&mut self, id: LayoutNodeId) { self.mark(id, SceneChange::Nodes); }

    pub(crate) fn positioned(&mut self, tree: &PaintableTree, root: usize) {
        if let Some(id) = tree.nodes[root].id { self.positioned.push(id); }
        else { self.subtree(tree, root); }
    }

    pub(crate) fn node(&mut self, tree: &PaintableTree, mut at: usize, mut change: SceneChange) {
        loop {
            let node = &tree.nodes[at];
            if let Some(id) = node.id { return self.mark(id, change); }
            let Some(parent) = node.parent else { return };
            change = SceneChange::Nodes;
            at = parent;
        }
    }

    /// A splice can affect both the ink below its root and ancestor overflow
    /// bounds. Anonymous boxes share their nearest named ancestor's identity.
    pub(crate) fn subtree(&mut self, tree: &PaintableTree, root: usize) {
        let mut parent = tree.nodes[root].parent;
        while let Some(at) = parent {
            let n = &tree.nodes[at];
            if let Some(id) = n.id { self.changed(id); }
            parent = n.parent;
        }
        self.descendants(tree, root, SceneChange::Nodes);
    }

    pub(crate) fn descendants(&mut self, tree: &PaintableTree, root: usize, change: SceneChange) {
        let mut stack = vec![root];
        while let Some(at) = stack.pop() {
            let n = &tree.nodes[at];
            if let Some(id) = n.id { self.mark(id, change); }
            stack.extend(n.children.iter().copied());
        }
    }
}

#[derive(Default)]
struct ScrollChange {
    before: Option<wt::Point>,
    requested: Option<wt::Point>,
}

/// A tab's scenes: what its frames carry for a compositor that asked for them.
struct SceneLane {
    emitter: makepad_web_paint::SceneEmitter,
    #[cfg(test)]
    last_emit: makepad_web_paint::EmitStats,
    /// Something a scene reads changed since the last one was emitted.
    dirty: bool,
    /// Cancelable listeners name boxes. A compositor scroll moves their
    /// property spaces, never their identities.
    listener_key: Option<(u64, u64, u64, (u64, usize), u64, bool)>,
    listeners: Vec<(LayoutNodeId, wt::WheelHandling)>,
    geometry: u64,
    scene_rev: u64,
    /// The navigation and incarnation of the document the emitter's scene shows.
    doc: (u64, u64),
    /// One more than the `Resources` batches sent: the revision the compositor has applied
    /// when a frame arrives. A resource no batch has put reads as revision one.
    resource_rev: u64,
    /// The revision that last put or removed something a scene names, and each such thing's.
    gens_rev: u64,
    gens: HashMap<wt::SceneResource, u64>,
    /// The scrolls the document made itself.
    scroll_epoch: u64,
    /// Old and requested offsets for distinguishing page scrolls from acknowledgements.
    synced: HashMap<u32, ScrollChange>,
    /// The turn is a wheel the compositor left to the page.
    wheel: bool,
}

impl SceneLane {
    fn new() -> Self {
        Self { emitter: makepad_web_paint::SceneEmitter::new(wt::SceneLimits::DEFAULT), dirty: false, scene_rev: 0,
            #[cfg(test)]
            last_emit: Default::default(),
            listener_key: None, listeners: Vec::new(), geometry: 0,
            doc: (0, 0), resource_rev: 1, gens_rev: 1, gens: HashMap::new(), scroll_epoch: 0, synced: HashMap::new(), wheel: false }
    }

    fn refresh_listeners(&mut self, s: &PageSession, observed: bool) {
        let host = &s.host;
        let key = (s.document, host.document_incarnation(), s.dom().generation(), host.events.listener_stamp(),
            host.paint_cache.layout_gen, host.dirty.layout_pending() || host.dirty.style || host.dirty.engine);
        // A color, matrix or opacity update moves no listener between boxes.
        if self.listener_key == Some(key) && host.frames.by_iframe.is_empty()
            && host.paint_cache.scene.as_ref().is_some_and(|base|
                base.splice.is_none() && base.change != Some(SceneChange::Nodes)) { return; }
        let mut listeners = wheel_regions::wheel_listeners(host, &non_passive_targets(s));
        if let Some(root) = host.paint_tree.nodes.first().and_then(|n| n.id).filter(|_| observed) {
            listeners.push((root, wt::WheelHandling::Observed));
        }
        self.dirty |= listeners != self.listeners;
        self.listener_key = Some(key);
        self.listeners = listeners;
    }

    /// The next scene is a whole one.
    fn restart(&mut self) {
        self.emitter.reset();
        self.dirty = true;
    }

    /// A rejected commit cannot be the base of another delta. Paint its
    /// replacement with the same list path as a placement without a catalog.
    fn fallback(&mut self, s: &mut PageSession, frame: &mut CommittedFrame, regions: &mut ScrollRegions) {
        self.emitter.reset();
        s.site_paint = SitePaint::List;
        s.host.paint_cache.scene = None;
        let timed = s.host.sub.devtools.start();
        let changed = s.host.build_frame_display_list();
        s.host.page.work.display_lists_rebuilt += usize::from(changed == crate::session::FrameChange::Rebuilt);
        s.host.sub.devtools.lap(timed, |p| &mut p.paint_build_us);
        s.stats.display_items = s.host.paint_cache.frame_list().map_or(0, |list| list.items.len());
        let mut list = s.display_list().expect("a frame was built").clone();
        (frame.can_shift_scroll, frame.overscan_rect, frame.shift_plan) = regions.prepare_list(s, &mut list);
        frame.embedded_surfaces = collect_embedded_surface_placements(&list, &s.host, frame.clip_rect);
        frame.display_list = Arc::new(list);
        frame.structure_gen = s.frame_structure_gen();
        frame.non_passive_wheel_rects = regions.non_passive(s, frame.viewport);
        frame.observes_wheel = regions.observed(s);
        frame.nested_scroll_rects = regions.nested(s);
        frame.opacity.clear();
        frame.scene = None;
        frame.scene_required = false;
    }

    /// Counts a batch about to be sent, and notes what of it a scene names. An image or a
    /// picture counts every put of its content; a canvas or a video only its first, the
    /// surface's incarnation. Fonts are named through the catalog.
    fn took(&mut self, ops: &[ResourceOp]) {
        use wt::{ExternalSurfaceId as Surface, SceneResource as R};
        self.resource_rev += 1;
        let (rev, gens) = (self.resource_rev, &mut self.gens);
        let incarnation = |gens: &mut HashMap<R, u64>, surface| {
            let new = !gens.contains_key(&R::Surface(surface));
            gens.entry(R::Surface(surface)).or_insert(rev);
            new
        };
        let mut moved = false;
        for op in ops {
            moved |= match op {
                ResourceOp::Clear => { let any = !gens.is_empty(); gens.clear(); any }
                ResourceOp::PutImageRgba { handle, .. } | ResourceOp::PutImageEncoded { handle, .. } => { gens.insert(R::Image(*handle), rev); true }
                ResourceOp::PutSvg { handle, .. } => { gens.insert(R::Svg(*handle), rev); true }
                ResourceOp::PutCanvasRgba { handle, .. } | ResourceOp::PutCanvasGpu { handle, .. } => incarnation(gens, Surface::Canvas(*handle)),
                ResourceOp::PutVideoFrame { handle, .. } => incarnation(gens, Surface::Video(*handle)),
                ResourceOp::RemoveImage { handle } => gens.remove(&R::Image(*handle)).is_some(),
                ResourceOp::RemoveSvg { handle } => gens.remove(&R::Svg(*handle)).is_some(),
                ResourceOp::RemoveCanvas { handle } => gens.remove(&R::Surface(Surface::Canvas(*handle))).is_some(),
                ResourceOp::RemoveVideo { handle } => gens.remove(&R::Surface(Surface::Video(*handle))).is_some(),
                _ => false,
            };
        }
        if moved { (self.gens_rev, self.dirty) = (rev, true); }
    }

    /// Paint once at publication, after all resources have revisions. A clean
    /// scroll checks the scroll nodes and listeners without walking the page.
    fn commit(&mut self, id: u64, s: &mut PageSession, frame: &CommittedFrame, measurer: &dyn SiteTextMeasurerOps)
        -> Result<Option<Arc<wt::SceneCommit>>, ()> {
        self.dirty = false;
        let fonts = measurer.shaper_catalog().ok_or(())?;
        let doc = (frame.nav_epoch, frame.doc_incarnation);
        // A document starts from nothing: its first scene is whole, its scrolls count from zero.
        if self.doc != doc {
            self.emitter.reset();
            self.synced.clear();
            (self.doc, self.scroll_epoch) = (doc, 0);
        }
        let before = self.emitter.scene();
        let timed = s.host.sub.devtools.start();
        let host = &mut s.host;
        self.geometry = host.paint_cache.geometry_gen;
        let embedded: Vec<_> = host.paint_tree.embedded_surfaces.iter().filter_map(|(&id, &surface_id)| {
            let hit_test_exempt = host.paint_tree.find(id)?.style.inherited.pointer_events == makepad_web_css::PointerEvents::None;
            Some(makepad_web_paint::EmbeddedFrame { surface_id, frame_id: bound_child(&*host, id, surface_id)?, hit_test_exempt })
        }).collect();
        let index = host.paint_cache.take_index().unwrap_or_else(|| makepad_web_paint::PaintIndex::build(&host.paint_tree));
        let mut tracks = host.animations.compositor_tracks(host);
        let mut previous = host.paint_cache.scene.take();
        let nodes: Vec<_> = previous.iter_mut().flat_map(|scene| scene.dirty.drain()).collect();
        let splice = previous.as_mut().and_then(|base| base.splice.take());
        let change = previous.as_mut().map(|base| base.change.take());
        let wheel_bounds = previous.as_mut().is_some_and(|base| std::mem::take(&mut base.overflow_changed))
            && self.listeners.iter().any(|&(id, _)| host.paint_tree.nodes.first().and_then(|n| n.id) != Some(id));
        let inner = host.paint_cache.inner_scroll_dirty;
        let positioned = previous.as_mut().map_or(&[][..], |base| {
            if base.positioned.len() > 1 {
                base.positioned.sort_unstable_by_key(|id| id.0);
                base.positioned.dedup();
            }
            base.positioned.as_slice()
        });
        let damage = match (splice.as_ref(), change) {
            (None, Some(None | Some(SceneChange::Transforms))) if !positioned.is_empty() && !inner && !wheel_bounds =>
                makepad_web_paint::PaintDamage::Positions { leaves: positioned, transforms: &nodes },
            _ if !positioned.is_empty() => makepad_web_paint::PaintDamage::All,
            (Some((parent, tail, moved)), Some(None)) =>
                makepad_web_paint::PaintDamage::Splice { parent: *parent, tail: *tail, moved },
            (Some(_), _) | (_, None) => makepad_web_paint::PaintDamage::All,
            (_, Some(None)) if !inner => makepad_web_paint::PaintDamage::Viewport,
            (_, Some(Some(SceneChange::Opacity))) if !inner => makepad_web_paint::PaintDamage::Opacities(&nodes),
            (_, Some(Some(SceneChange::Transforms))) if !inner && !wheel_bounds => makepad_web_paint::PaintDamage::Transforms(&nodes),
            (_, Some(Some(SceneChange::Effects))) if !inner && !wheel_bounds => makepad_web_paint::PaintDamage::Effects(&nodes),
            (_, Some(Some(SceneChange::Colors))) if !inner => makepad_web_paint::PaintDamage::Colors(&nodes),
            (_, Some(_)) => makepad_web_paint::PaintDamage::Nodes(&nodes),
        };
        // Keep only the offsets. Holding the scene here would force a
        // complete copy of its property tree on every compositor move.
        if let Some(scene) = before.filter(|_| !self.wheel) {
            for node in damage.scrolls_to_check(scene) {
                self.synced.entry(node.key.scroll_node).or_default().before = Some(node.state.offset);
            }
        }
        let gens = &self.gens;
        let emission = self.emitter.emit(&host.paint_tree, frame.viewport, &makepad_web_paint::SceneInputs {
            placement_id: id, dpi: frame.dpi, fonts: &fonts, index: &index,
            resource_gen: &|resource| gens.get(&resource).copied().unwrap_or(1), resource_rev: self.gens_rev,
            wheel_listeners: &self.listeners, embedded_frames: &embedded,
            anim_tracks: &tracks, damage,
        });
        host.paint_cache.restore_index(index);
        #[cfg(test)]
        { self.last_emit = emission.stats; }
        if !emission.unresolved_tracks.is_empty() { tracks.clear(); }
        if !self.wheel && scrolled_itself(&host.paint_tree, damage.scrolls_to_check(&emission.scene), &self.synced) { self.scroll_epoch += 1; }
        let mut base = previous.unwrap_or_default();
        base.positioned.clear();
        base.tracks = tracks;
        host.paint_cache.scene = Some(base);
        host.paint_cache.inner_scroll_dirty = false;
        host.sub.devtools.lap(timed, |p| &mut p.paint_build_us);
        s.stats.dom_nodes = host.page.dom.node_count();
        s.stats.layout_boxes = host.paint_tree.nodes.len();
        s.stats.display_items = emission.stats.display_items;
        self.synced.clear();
        let Some(delta) = emission.delta else { return Ok(None) };
        if !matches!(&delta, wt::SceneDelta::PropertiesOnly { transform_updates, clip_updates, effect_updates, anim_tracks: None, .. }
            if transform_updates.is_empty() && clip_updates.is_empty() && effect_updates.is_empty()) {
            host.paint_cache.structure_gen = crate::js_host::next_structure_gen();
        }
        let base_scene_rev = if matches!(delta, wt::SceneDelta::Full(_)) { 0 } else { self.scene_rev };
        self.scene_rev += 1;
        let commit = wt::SceneCommit {
            placement_id: id, doc_incarnation: frame.doc_incarnation, nav_epoch: frame.nav_epoch, surface_id: frame.surface_id,
            base_scene_rev, new_scene_rev: self.scene_rev, resource_rev: self.resource_rev, render_cycle: frame.cycle_id,
            ack_scroll_seq: frame.ack_scroll_seq, ack_wheel_seq: frame.ack_wheel_seq, scroll_epoch: self.scroll_epoch, delta,
        };
        // The compositor refuses what breaks the limits and asks for it again: instead the
        // tab's scenes end here, until they are asked for anew.
        if let Err(error) = commit.validate(&wt::SceneLimits::DEFAULT) {
            eprintln!("site scene of tab {id} not sent: {error}");
            return Err(());
        }
        Ok(Some(Arc::new(commit)))
    }
}

/// Whether a scroll container moved between two scenes of a document by the document's own
/// doing: not in a wheel turn, and not to where the compositor sent it, kept inside its range.
fn scrolled_itself(tree: &makepad_web_layout::PaintableTree, now: &[wt::ScrollNode], synced: &HashMap<u32, ScrollChange>) -> bool {
    now.iter().any(|n| {
        let Some(change) = synced.get(&n.key.scroll_node) else { return false };
        let offset = n.state.offset;
        if change.before.is_none_or(|at| at == offset) || change.requested == Some(offset) { return false; }
        let Some(to) = change.requested else { return true };
        // A scroll listener can move an overflow:hidden axis. Clamping
        // to the wheel range would always give its new script position.
        let Some((min, max)) = scroll_port(tree, n.key.scroll_node).and_then(|port| crate::scroll::scroll_range(tree, port)) else { return true };
        offset != wt::Point::new(to.x.clamp(min.x, max.x), to.y.clamp(min.y, max.y))
    })
}

/// The scroll port a scene's scroll node names: the viewport for zero, else the box whose
/// scroll id it is.
fn scroll_port(tree: &makepad_web_layout::PaintableTree, scroll_node: u32) -> Option<crate::scroll::ScrollPort> {
    let Some(id) = scroll_node.checked_sub(1).map(makepad_web_layout::LayoutNodeId) else { return Some(None) };
    let index = tree.index_of(id)?;
    (makepad_web_paint::scroll_id(tree, index).0 == u64::from(scroll_node)).then_some(Some(id))
}

struct TabState {
    webmcp: Option<PendingWebMcp>,
    session: PageSession,
    visible: bool,
    scroll_seq: u64,
    wheel_seq: u64,
    cycle_id: u64,
    /// The turn runs a render opportunity: answered by a frame, or else by `RenderAck`.
    render_ack: bool,
    deadline: Option<Instant>,
    fonts: Vec<WebFont>,
    needs_font_reflow: bool,
    last_frame: Option<CommittedFrame>,
    frame_rev: u64,
    navigation_command_seq: u64,
    last_render: Option<(bool, Option<u64>)>,
    last_stats: Option<PageStats>,
    embedded: Vec<EmbeddedFrameRequest>,
    regions: ScrollRegions,
    scene: SceneLane,
    /// Kept by the browser while another site's page has the tab (`SiteCommand::FreezeTab`):
    /// no timers, frames or wakes run until `ThawTab`.
    frozen: bool,
    /// The frozen page was let go (`FreezeOutcome { eligible: false }`): a thaw loads it again.
    evicted: bool,
    /// What the page's `pagehide` handlers did to its resources, for the browser with its thaw.
    held: Vec<RuntimeEvent>,
    /// The document and the largest script heap seen since `freed_memory` last said so.
    heap: (u64, usize),
}

impl TabState {
    /// Whether the page went to another document, or its script heap shrank by much, since this
    /// last said so. Cheap enough for every turn: it reads counters.
    fn freed_memory(&mut self) -> bool {
        let bytes = self.session.js_heap_stats().map_or(0, |heap| heap.allocated_bytes);
        let (document, peak) = self.heap;
        let freed = document != self.session.document || peak >= bytes.saturating_add(HeapTrim::DROP_BYTES);
        self.heap = (self.session.document, if freed { bytes } else { peak.max(bytes) });
        freed
    }

    fn new(session: PageSession) -> Self {
        Self { session, webmcp: None, visible: true, scroll_seq: 0, wheel_seq: 0, cycle_id: 0, render_ack: false, deadline: None,
            fonts: Vec::new(), needs_font_reflow: false, last_frame: None, frame_rev: 0, navigation_command_seq: 0, last_render: None, last_stats: None,
            embedded: Vec::new(), regions: ScrollRegions::default(), scene: SceneLane::new(), frozen: false, evicted: false, held: Vec::new(), heap: (0, 0) }
    }

    /// The new viewport is already in use for input, but has no published
    /// pixels yet. Its resize observers are waiting for animation callbacks.
    fn awaiting_resize_frame(&self) -> bool {
        let s = &self.session;
        self.visible && s.host.resize_pending && !s.host.raf_queue.is_empty()
            && s.holds_site_frame() && !s.hibernated && !s.host.sub.view_transitions.holds_frames()
            && self.last_frame.as_ref().is_some_and(|f| f.nav_epoch == s.document
                && f.doc_incarnation == s.host.document_incarnation()
                && (f.viewport != s.host.viewport || f.dpi != s.host.dpi))
    }

    /// Hidden, the tab lets go of what it builds again when shown (its last frame, scroll
    /// regions, scene, paint index and lists, text measures), builds none until then, and
    /// collects its script heap. False if shown.
    fn hibernate(&mut self) -> bool {
        if self.visible { return false; }
        (self.last_frame, self.regions, self.session.hibernated) = (None, ScrollRegions::default(), true);
        self.scene.emitter.reset();
        self.scene.synced = HashMap::new();
        self.scene.listeners = Vec::new();
        self.scene.listener_key = None;
        let host = &mut self.session.host;
        host.paint_cache.scene = None;
        host.paint_cache.take_index();
        while host.paint_cache.take_frame_list().is_some() {}
        host.text_cache = Default::default();
        self.session.collect_garbage();
        true
    }

    fn restore_fonts(&self, measurer: &mut dyn SiteTextMeasurerOps) {
        measurer.clear_web_fonts();
        for font in &self.fonts { font.install(measurer); }
    }

    fn resource(&mut self, op: &ResourceOp, measurer: &mut dyn SiteTextMeasurerOps) -> bool {
        match op {
            ResourceOp::Clear => {
                let changed = !self.fonts.is_empty();
                self.fonts.clear();
                measurer.clear_web_fonts();
                changed
            }
            ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, sfnt_bytes, .. } => {
                let font = WebFont { handle: *handle, family: family.clone(), min: *weight_min, max: *weight_max,
                    italic: *italic, data: measurer.intern_web_font(sfnt_bytes) };
                if let Some(prev) = self.fonts.iter_mut().find(|f| f.handle == *handle) {
                    *prev = font;
                    self.restore_fonts(measurer);
                } else {
                    font.install(measurer);
                    self.fonts.push(font);
                }
                true
            }
            ResourceOp::RemoveFont { handle } => {
                self.fonts.retain(|f| f.handle != *handle);
                self.restore_fonts(measurer);
                true
            }
            ResourceOp::SetFontOrder { handles } => {
                let order: HashMap<_, _> = handles.iter().enumerate().map(|(i, h)| (*h, i)).collect();
                self.fonts.sort_by_key(|f| order.get(&f.handle).copied().unwrap_or(usize::MAX));
                self.restore_fonts(measurer);
                true
            }
            _ => false,
        }
    }

    fn publish(&mut self, id: u64, events: Vec<RuntimeEvent>, ack: bool,
        measurer: &mut dyn SiteTextMeasurerOps, shared: &Shared) {
        let mut ops = Vec::new();
        let mut list = None;
        let mut tools_changed = Vec::new();
        let mut chrome = self.last_stats != Some(self.session.stats());
        let mut wake = false;
        let mut fonts_changed = false;
        let updates = self.session.history.take_updates();
        if !updates.is_empty() {
            shared.emit(SiteEvent::History { tab_id: id, command_seq: self.navigation_command_seq, updates });
            wake = true;
        }
        for event in events {
            match event {
                RuntimeEvent::Resource(op) => {
                    fonts_changed |= self.resource(&op, measurer);
                    ops.push(op);
                }
                RuntimeEvent::Page(wt::PageEvent::Frame(frame)) => list = Some(frame),
                RuntimeEvent::Page(event) => {
                    chrome |= matches!(event, wt::PageEvent::TitleChanged(_) | wt::PageEvent::UrlChanged(_)
                        | wt::PageEvent::LoadingChanged(_));
                    shared.emit(SiteEvent::Page { tab_id: id, event });
                    wake = true;
                }
                // Publish changes only after the frame establishing their document identity.
                RuntimeEvent::WebMcpToolsChanged { doc_incarnation, .. }
                    if doc_incarnation == self.session.host.document_incarnation() => tools_changed.push(event),
                RuntimeEvent::HoverUrlChanged(url) => {
                    shared.emit(SiteEvent::HoverUrl { tab_id: id, url });
                    wake = true;
                }
                event => {
                    chrome |= matches!(event, RuntimeEvent::NavigationStateChanged { .. });
                    shared.emit(SiteEvent::Runtime { tab_id: id, event });
                    wake = true;
                }
            }
        }
        let has_resources = !ops.is_empty();
        let cleared_resources = ops.iter().any(|op| matches!(op, ResourceOp::Clear));
        let session = &mut self.session;
        let held = session.site_paint.active() && session.holds_site_frame();
        let pending = !held && matches!(session.site_paint, SitePaint::Pending { .. });
        if pending || held { list = None; }
        let doc_incarnation = session.host.document_incarnation();
        let replaced = self.last_frame.as_ref().is_some_and(|frame|
            frame.nav_epoch == session.document && frame.doc_incarnation != doc_incarnation);
        if replaced { session.isolated = None; }
        let mut opacity = std::mem::take(&mut session.site_opacity);
        let patch = !opacity.is_empty() && !cleared_resources && list.is_none()
            && self.last_frame.as_ref().zip(session.display_list()).is_some_and(|(frame, current)| {
                frame.nav_epoch == session.document && frame.layout_gen == session.host.paint_cache.layout_gen
                    && frame.dpi == session.host.dpi && frame.viewport == current.viewport
                    && frame.scroll_offset == session.paint_tree().viewport_scroll
                    && frame.display_list.items.len() == current.items.len()
            });
        if !patch && !opacity.is_empty() { list = session.display_list().cloned(); }
        if has_resources {
            let frame_rev = self.frame_rev + u64::from(pending || list.is_some() || patch || cleared_resources);
            self.scene.took(&ops);
            shared.emit(SiteEvent::Resources { tab_id: id, nav_epoch: session.document, frame_rev, ops });
            wake = true;
        }
        if let Some(navigation) = session.frame_navigation.take() {
            shared.emit(SiteEvent::FrameNavigation { tab_id: id, nav_epoch: session.document, navigation });
            wake = true;
        }
        for message in std::mem::take(&mut session.host.frames.outbound) {
            shared.emit(SiteEvent::FrameMessage { tab_id: id, nav_epoch: session.document, message });
            wake = true;
        }
        if session.config.frame_responses.is_some() {
            let mut frames: Vec<_> = session.host.frames.by_iframe.iter().filter_map(|(&iframe, f)| {
                let (request, _) = f.remote?;
                (f.active && f.load_id == request.load && session.host.is_in_active_doc(iframe)).then(|| EmbeddedFrameRequest {
                    request, viewport: session.host.frame_viewport_size(iframe), inline_document: f.inline_document.clone(),
                    sandbox: session.host.page.dom.get_attr(iframe, "sandbox").map(str::to_owned),
                })
            }).collect();
            frames.sort_by_key(|frame| frame.request.iframe);
            if self.embedded != frames {
                self.embedded.clone_from(&frames);
                shared.emit(SiteEvent::EmbeddedFrames { tab_id: id, nav_epoch: session.document, frames });
                wake = true;
            }
        }
        let mut submit_frame = pending || list.is_some() || patch || ack || (has_resources && session.config.embedded_document);
        self.scene.dirty |= pending || replaced;
        if session.site_paint.active() {
            if !held {
                self.scene.refresh_listeners(session, self.regions.observed(session));
                self.scene.dirty |= self.scene.geometry != session.host.paint_cache.geometry_gen;
            }
        } else if self.scene.emitter.scene().is_some() {
            self.scene.emitter.reset();
            self.scene.synced.clear();
            self.scene.listeners = Vec::new();
            self.scene.listener_key = None;
        }
        if pending {
            let viewport = session.host.viewport;
            let scroll = session.paint_tree().viewport_scroll;
            self.last_frame = Some(CommittedFrame {
                doc_incarnation, clip_rect: session.paint_tree().viewport_rect(),
                surface_id: wt::SurfaceId(id), frame_rev: self.frame_rev, layout_gen: session.host.paint_cache.layout_gen,
                tab_id: id, nav_epoch: session.document, structure_gen: session.frame_structure_gen(), scene_required: true,
                viewport, dpi: session.host.dpi, scroll_offset: scroll, content_size: session.paint_tree().content_size,
                min_scroll: makepad_web_paint::root_scroll_bounds(session.paint_tree()).0,
                // Wheel regions and nested scroll nodes already live in the scene.
                // Reuse the empty list and shift plan across acknowledgments.
                ..self.last_frame.take().filter(|f| f.scene_required).unwrap_or_default()
            });
        } else if let Some(mut list) = list {
            let scroll = session.paint_tree().viewport_scroll;
            let viewport = list.viewport;
            let (structure_gen, content_size) = (session.frame_structure_gen(), list.content_size);
            let (can_shift_scroll, overscan_rect, shift_plan) = self.regions.prepare_list(session, &mut list);
            // Use this commit's scroll, fixed and sticky transforms before sharing the immutable base.
            let clip_rect = session.paint_tree().viewport_rect();
            let embedded_surfaces = collect_embedded_surface_placements(&list, &session.host, clip_rect);
            // A list only scrolled in its window is the one the compositor holds: it moves it itself.
            let display_list = match &self.last_frame {
                Some(f) if !has_resources && f.opacity.is_empty() && f.scroll_offset != scroll && f.nav_epoch == session.document
                    && f.structure_gen == structure_gen && f.can_shift_scroll && can_shift_scroll
                    && f.overscan_rect == overscan_rect && Arc::ptr_eq(&f.shift_plan, &shift_plan) => f.display_list.clone(),
                _ => { self.frame_rev += 1; Arc::new(list) }
            };
            self.last_frame = Some(CommittedFrame {
                doc_incarnation, clip_rect, embedded_surfaces,
                surface_id: wt::SurfaceId(id), frame_rev: self.frame_rev, layout_gen: session.host.paint_cache.layout_gen,
                tab_id: id, nav_epoch: session.document, cycle_id: self.cycle_id,
                structure_gen, ack_scroll_seq: self.scroll_seq, ack_wheel_seq: self.wheel_seq,
                viewport, dpi: session.host.dpi, scroll_offset: scroll, content_size,
                min_scroll: makepad_web_paint::root_scroll_bounds(session.paint_tree()).0,
                can_shift_scroll, overscan_rect, shift_plan,
                non_passive_wheel_rects: self.regions.non_passive(session, viewport),
                observes_wheel: self.regions.observed(session),
                cancelable_wheel: None,
                nested_scroll_rects: self.regions.nested(session),
                display_list, opacity: Vec::new(),
                perf: None, scene: None, scene_required: false,
            });
        } else if cleared_resources {
            self.last_frame = None;
        } else if let Some(frame) = self.last_frame.as_mut().filter(|f| !held && f.nav_epoch == session.document) {
            // document.open() can replace a document without changing either
            // the history entry or its pixels. The replacement still retires grants.
            if replaced {
                frame.doc_incarnation = doc_incarnation;
                submit_frame = true;
            }
            if patch {
                if !frame.embedded_surfaces.is_empty() {
                    if let Some(current) = session.display_list() {
                        frame.embedded_surfaces = collect_embedded_surface_placements(current, &session.host, frame.clip_rect);
                    }
                }
                // Every message is relative to the same immutable list. Keep the latest
                // value of each touched slot even when a prior commit was deferred.
                opacity.extend_from_slice(&frame.opacity);
                opacity.sort_by_key(|&(index, _)| index);
                opacity.dedup_by_key(|(index, _)| *index);
                frame.opacity = opacity;
                self.frame_rev += 1;
                frame.frame_rev = self.frame_rev;
                frame.structure_gen = session.frame_structure_gen();
            }
            // A wheel listener added, or an inner scroller moved, without new pixels still has
            // to reach the compositor before its next wheel.
            // A density change can leave every CSS pixel and the display list identical.
            // The compositor still needs a new backing at the new density.
            if frame.dpi != session.host.dpi {
                frame.dpi = session.host.dpi;
                (submit_frame, self.scene.dirty) = (true, true);
            }
            if !session.site_paint.active() {
                let wheel = self.regions.non_passive(session, frame.viewport);
                let nested = self.regions.nested(session);
                let observed = self.regions.observed(session);
                if frame.non_passive_wheel_rects != wheel || frame.nested_scroll_rects != nested || frame.observes_wheel != observed {
                    (frame.non_passive_wheel_rects, frame.nested_scroll_rects) = (wheel, nested);
                    frame.observes_wheel = observed;
                    submit_frame = true;
                }
            }
        }
        if let Some(frame) = self.last_frame.as_mut().filter(|f| !held && f.nav_epoch == session.document) {
            let point = self.regions.cancelable_wheel(session);
            submit_frame |= frame.cancelable_wheel != point;
            frame.cancelable_wheel = point;
        }
        // A scene's change goes with a frame, even one that changes nothing else.
        submit_frame |= session.site_paint.active() && self.scene.dirty;
        let mut answered = false;
        if submit_frame && !held {
            if let Some(frame) = self.last_frame.as_mut().filter(|f| f.nav_epoch == session.document) {
                frame.cycle_id = self.cycle_id;
                frame.ack_scroll_seq = self.scroll_seq;
                frame.ack_wheel_seq = self.wheel_seq;
                let mut commit = None;
                if session.site_paint.active() && self.scene.dirty {
                    let stats = matches!(session.site_paint, SitePaint::Pending { stats: true });
                    session.site_paint = SitePaint::Scene;
                    match self.scene.commit(id, session, frame, measurer) {
                        Ok(delta) => commit = delta,
                        Err(()) => self.scene.fallback(session, frame, &mut self.regions),
                    }
                    if commit.is_some() || !session.site_paint.active() {
                        self.frame_rev += 1;
                        frame.frame_rev = self.frame_rev;
                        frame.structure_gen = session.frame_structure_gen();
                        session.devtools_frame_sample();
                    }
                    if stats {
                        shared.emit(SiteEvent::Runtime { tab_id: id, event: RuntimeEvent::StatsUpdated(session.stats()) });
                    }
                    chrome |= self.last_stats != Some(session.stats());
                }
                frame.perf = session.host.sub.devtools.active().then(|| session.devtools_perf_rolling())
                    .and_then(|(samples, stats)| samples.last().map(|sample| (sample.clone(), stats)));
                let mut sent = frame.clone();
                sent.scene = commit;
                if !shared.emit(SiteEvent::Frame(sent)) {
                    self.scene.fallback(session, frame, &mut self.regions);
                    shared.emit(SiteEvent::Frame(frame.clone()));
                }
                (answered, wake) = (true, true);
                if let Some(report) = session.first_frame_report() { eprintln!("{report}"); }
            }
        }
        session.site_frame_gen = self.last_frame.as_ref()
            .filter(|f| !session.config.embedded_document && f.nav_epoch == session.document)
            .map(|f| f.structure_gen);
        if !held { self.scene.wheel = false; }
        for event in tools_changed {
            shared.emit(SiteEvent::Runtime { tab_id: id, event });
            wake = true;
        }
        if std::mem::take(&mut self.render_ack) && !answered {
            shared.emit(SiteEvent::RenderAck { tab_id: id, nav_epoch: session.document, cycle_id: self.cycle_id });
            wake = true;
        }
        if chrome {
            self.last_stats = Some(session.stats());
            shared.emit(SiteEvent::ChromeSnapshot { tab_id: id, url: session.url().into(), title: session.title().into(),
                loading: session.is_loading(), can_go_back: session.can_go_back(), can_go_forward: session.can_go_forward(),
                stats: session.stats() });
            wake = true;
        }
        if fonts_changed {
            session.invalidate_fonts();
            self.needs_font_reflow = true;
        }
        let (has_raf, timer) = session.site_render_schedule(self.visible);
        let timer = if self.needs_font_reflow { Some(Duration::ZERO) } else { timer };
        self.deadline = timer.and_then(|d| Instant::now().checked_add(d));
        let render = (has_raf, timer.map(|d| d.as_millis() as u64));
        session.host.clock.frame_pending = render.0;
        // The worker arms and services the deadline itself. Counting down
        // the same timer does not require the compositor to do anything.
        let previous = self.last_render.replace(render);
        if ack || previous.is_none_or(|(raf, due)| raf != has_raf || due.is_some() != timer.is_some()) {
            shared.emit(SiteEvent::NeedsRender { tab_id: id, has_raf: render.0, next_wakeup_ms: render.1 });
            wake = true;
        }
        if let Some(load) = session.site_navigation.take() {
            shared.emit(SiteEvent::Navigate { tab_id: id, command_seq: self.navigation_command_seq, load });
            wake = true;
        }
        if let Some(call) = self.webmcp {
            if let Some(outcome) = session.webmcp_finish(call.call_id) {
                self.webmcp = None;
                shared.reply(call.req_id, SiteReply::WebMcpResult(outcome), call.sync);
            } else if let Some(deadline) = session.webmcp_deadline() {
                self.deadline = Some(self.deadline.map_or(deadline, |timer| timer.min(deadline)));
            }
        }
        if wake { shared.wake_ui(); }
    }
}

/// The worker activates a tab's faces before entering it. Script geometry
/// reads and presentation must use the same faces and shaping caches. Hold a
/// borrow only during a measurement, never across script execution.
#[derive(Clone)]
pub(crate) struct SiteMeasurer(Rc<RefCell<Box<dyn SiteTextMeasurerOps>>>);

impl SiteMeasurer {
    fn fonts(&self) -> RefMut<'_, dyn SiteTextMeasurerOps> {
        RefMut::map(self.0.borrow_mut(), |inner| inner.as_mut())
    }
}

impl wt::TextMeasurer for SiteMeasurer {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics {
        self.0.borrow_mut().font_metrics(font)
    }
    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
        self.0.borrow_mut().measure_width(font, text)
    }
}

/// When a site gives the allocator's free pages back to the system while its tabs live on. The
/// allocator keeps what a page freed, so a site that stays open for hours holds the most it ever
/// used. A release walks the whole heap and holds the allocator's locks meanwhile, so it waits for
/// a pause in the site's work and never comes more than once an interval.
struct HeapTrim {
    release: Option<fn()>,
    interval: Duration,
    /// The last release; at first when the site started.
    last: Instant,
    /// A document was replaced or a collection freed much, at this time.
    freed: Option<Instant>,
    /// The time the site worked since the last release.
    busy: Duration,
    /// The end of the last turn.
    quiet_since: Instant,
}

impl HeapTrim {
    /// A script heap this much smaller than its largest is worth a release.
    const DROP_BYTES: usize = 32 << 20;
    /// So is work that took this long, once it ended: it built and freed much beside the script heap.
    const HEAVY: Duration = Duration::from_millis(500);

    fn new(release: Option<fn()>, interval: Duration, now: Instant) -> Self {
        Self { release, interval, last: now, freed: None, busy: Duration::ZERO, quiet_since: now }
    }

    fn turn(&mut self, started: Instant, now: Instant, freed: bool) {
        // Work before a release in this same turn left nothing to give back.
        self.busy += now.duration_since(started.max(self.last));
        self.quiet_since = now;
        if freed { self.freed.get_or_insert(now); }
    }

    /// When to release next, if nothing else happens. A page that never pauses (it plays a video)
    /// releases what was freed all the same, a quarter interval late.
    fn due(&self) -> Option<Instant> {
        self.release?;
        let pause = self.quiet_since + self.interval / 40;
        let at = match self.freed {
            Some(freed) => pause.min(freed + self.interval / 4),
            None if self.busy >= Self::HEAVY => pause,
            None => return None,
        };
        Some(at.max(self.last + self.interval))
    }

    fn release(&mut self) {
        let Some(release) = self.release else { return };
        release();
        (self.last, self.freed, self.busy) = (Instant::now(), None, Duration::ZERO);
    }
}

struct SiteWorker {
    shared: Arc<Shared>,
    services: BrowserServicesHandle,
    create_session: fn(wt::Size, crate::RuntimeConfig) -> PageSession,
    trim: HeapTrim,
    stack_size: usize,
    tabs: HashMap<u64, TabState>,
    measurer: SiteMeasurer,
    font_tab: Option<u64>,
    generation: Option<u64>,
}

struct RunGuard<'a>(&'a Shared);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if !self.0.terminated.load(Ordering::Acquire) {
            let reason = "site worker exited unexpectedly".to_string();
            self.0.stop(Some(reason.clone()));
            self.0.emit(SiteEvent::Crashed { tab_id: 0, reason });
            self.0.wake_ui();
        }
    }
}

impl SiteWorker {
    fn new(shared: Arc<Shared>, services: BrowserServicesHandle, trim: HeapTrim,
        create_session: fn(wt::Size, crate::RuntimeConfig) -> PageSession, stack_size: usize, measurer: Box<dyn SiteTextMeasurerOps>) -> Self {
        let measurer = SiteMeasurer(Rc::new(RefCell::new(measurer)));
        Self { shared, services, trim, create_session, stack_size, tabs: HashMap::new(), measurer, font_tab: None, generation: None }
    }

    fn run(mut self) {
        let shared = self.shared.clone();
        let _guard = RunGuard(&shared);
        loop {
            let deadline = self.tabs.values().filter_map(|tab| tab.deadline).chain(self.trim.due()).min();
            let (commands, mut wake_tabs) = {
                let mut inbox = shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if shared.terminated.load(Ordering::Acquire) { return; }
                    if !inbox.commands.is_empty() || !inbox.wake_tabs.is_empty() { break; }
                    inbox = if let Some(deadline) = deadline {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() { break; }
                        shared.ready.wait_timeout(inbox, left).unwrap_or_else(|e| e.into_inner()).0
                    } else { shared.ready.wait(inbox).unwrap_or_else(|e| e.into_inner()) };
                }
                (std::mem::take(&mut inbox.commands), std::mem::take(&mut inbox.wake_tabs))
            };
            if commands.len() >= INBOX_CAPACITY { shared.wake_ui(); }
            let started = Instant::now();
            let commanded = !commands.is_empty();
            let mut commands = commands.into_iter();
            while let Some(mut queued) = commands.next() {
                // Sample the latest size before rAF, including when a display
                // opportunity arrived just before the UI measured the window.
                // Only an adjacent size may move. Input and queries see the
                // geometry they were sent against, and every cycle is answered.
                if queued.kind == QueueKind::Render {
                    if let Some(size) = commands.as_mut_slice().first_mut().filter(|next|
                        next.kind == QueueKind::Resize && next.tab_id == queued.tab_id)
                    {
                        if queued.tab_id.and_then(|id| self.tabs.get(&id)).is_some_and(TabState::awaiting_resize_frame) {
                            std::mem::swap(&mut queued, size);
                        }
                    }
                }
                let request = match queued.unpack() {
                    Ok(request) => request,
                    Err(error) => {
                        shared.stop(Some(error.to_string()));
                        shared.emit(SiteEvent::Crashed { tab_id: 0, reason: error.to_string() });
                        shared.wake_ui();
                        return;
                    }
                };
                if shared.terminated.load(Ordering::Acquire) { return; }
                if let Some(id) = request.cmd.tab_id() {
                    // Not the page's work yet, so not timed as its turn.
                    if let SiteCommand::OpenTab { viewport, .. } | SiteCommand::PlaceTab { viewport, .. } = &request.cmd {
                        let viewport = *viewport;
                        if !shared.guarded(id, || self.make_tab(id, viewport)) { return; }
                    }
                    shared.turn(id, || self.command(id, request));
                } else {
                    shared.turn(0, || self.broadcast(request.cmd));
                }
            }
            if shared.terminated.load(Ordering::Acquire) { return; }
            let now = Instant::now();
            wake_tabs.extend(self.tabs.iter().filter(|(_, t)| t.deadline.is_some_and(|d| d <= now)).map(|(&id, _)| id));
            if !wake_tabs.is_empty() && self.measurer.fonts().take_delivered_faces() { self.reflow_fonts(); }
            let ran = wake_tabs.len();
            for id in wake_tabs {
                if shared.terminated.load(Ordering::Acquire) { return; }
                // A frozen page's own wakes (its timers, answers, messages) wait for its thaw.
                if self.tabs.get(&id).is_some_and(|tab| tab.frozen) { continue; }
                shared.turn(id, || {
                    self.activate_fonts(id);
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        let m = &mut self.measurer;
                        tab.needs_font_reflow = false;
                        let events = tab.session.poll(m);
                        tab.publish(id, events, false, &mut *m.fonts(), &shared);
                    }
                });
            }
            if commanded || ran != 0 {
                let mut freed = false;
                for tab in self.tabs.values_mut() { freed |= tab.freed_memory(); }
                self.trim.turn(started, Instant::now(), freed);
            }
            if self.trim.due().is_some_and(|due| due <= Instant::now()) { self.trim.release(); }
        }
    }

    fn broadcast(&mut self, cmd: SiteCommand) {
        match cmd {
            SiteCommand::MemoryPressure(level) => {
                for tab in self.tabs.values_mut() {
                    tab.session.memory_pressure(level);
                    // What this freed goes back right here.
                    tab.freed_memory();
                }
                self.trim.release();
            }
            SiteCommand::FontsChanged { generation } => {
                let changed = self.measurer.fonts().sync_generation();
                if self.generation.replace(generation) != Some(generation) || changed { self.reflow_fonts(); }
            }
            SiteCommand::SetTimezone { timezone } => {
                for tab in self.tabs.values_mut() { tab.session.set_timezone(timezone.clone()); }
                self.services.timezone = timezone;
            }
            SiteCommand::SetJitEnabled(enabled) => {
                self.services.config.jit_enabled = enabled;
                self.services.config.shared_sw_registry.set_jit_enabled(enabled);
                for tab in self.tabs.values_mut() { tab.session.set_local_jit_enabled(enabled); }
            }
            _ => unreachable!("only site-wide commands are broadcast"),
        }
    }

    /// Every tab lays its text out again with the fonts the measurer has now.
    fn reflow_fonts(&mut self) {
        for tab in self.tabs.values_mut() {
            tab.session.invalidate_fonts();
            tab.needs_font_reflow = true;
            // A frozen page lays its text out again once thawed.
            if !tab.frozen { tab.deadline = Some(Instant::now()); }
        }
    }

    fn activate_fonts(&mut self, id: u64) {
        if self.font_tab == Some(id) { return; }
        let Some(next) = self.tabs.get(&id) else { return };
        let had_faces = self.font_tab.and_then(|id| self.tabs.get(&id)).is_some_and(|tab| !tab.fonts.is_empty());
        if had_faces || !next.fonts.is_empty() { next.restore_fonts(&mut *self.measurer.fonts()); }
        self.font_tab = Some(id);
    }

    /// Makes tab `id`'s session, unless it has one.
    fn make_tab(&mut self, id: u64, viewport: wt::Size) {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.tabs.entry(id) {
            let mut config = self.services.config.clone();
            // The default suits the smallest thread a page runs on; a limit under it is the caller's.
            if config.max_native_stack_bytes >= makepad_js::JsBudget::default().max_native_stack_bytes {
                config.max_native_stack_bytes = crate::worker_thread::script_stack_bytes(self.stack_size);
            }
            config.frame_responses = self.services.frame_placements.for_wire(id);
            if let Some(inbox) = &config.frame_responses { config.storage_client = inbox.storage.clone(); }
            config.wake = Some(self.shared.site_wake(id));
            let mut session = self.services.for_wire(id).create_session(viewport, config, self.create_session);
            session.host.font_catalog = self.measurer.fonts().shaper_catalog();
            session.host.site_measurer = Some(self.measurer.clone());
            if self.shared.scenes { session.site_paint = SitePaint::Scene; }
            session.bfcache.budget = self.services.cache_budget.clone();
            session.set_timezone(self.services.timezone.clone());
            {
                let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
                if self.shared.terminated.load(Ordering::Acquire) { return; }
                let abort = session.abort_handle();
                if inbox.pending_closes.contains_key(&id) { abort.store(true, Ordering::Release); }
                inbox.aborts.insert(id, abort);
            }
            slot.insert(TabState::new(session));
        }
    }

    fn command(&mut self, id: u64, request: Request) {
        use SiteCommand::*;
        if let CloseTab { .. } = request.cmd {
            {
                let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
                inbox.aborts.remove(&id);
                if let Some(count) = inbox.pending_closes.get_mut(&id) {
                    *count -= 1;
                    if *count == 0 { inbox.pending_closes.remove(&id); }
                }
            }
            if self.font_tab == Some(id) {
                self.measurer.fonts().clear_web_fonts();
                self.font_tab = None;
            }
            if let Some(call) = self.tabs.remove(&id).and_then(|tab| tab.webmcp) {
                let outcome = wt::webmcp::WebMcpOutcome::Error {
                    code: wt::webmcp::WebMcpErrorCode::StaleDocument, message: "document closed".into(),
                };
                self.shared.reply(call.req_id, SiteReply::WebMcpResult(outcome), call.sync);
            }
            self.measurer.fonts().prune_web_fonts();
            self.trim.release();
            return;
        }
        self.activate_fonts(id);
        let Some(tab) = self.tabs.get_mut(&id) else {
            if let Query { req_id, .. } = request.cmd {
                self.shared.reply(req_id, SiteReply::Error(SiteError::TabNotFound(id)), request.sync);
            }
            return;
        };
        let m = &mut self.measurer;
        if tab.frozen && !matches!(request.cmd, ThawTab { .. }) {
            match request.cmd {
                // Passed by, still answered: the compositor has one cycle out at a time.
                RenderOpportunity { cycle_id, .. } => {
                    self.shared.emit(SiteEvent::RenderAck { tab_id: id, nav_epoch: tab.session.document, cycle_id });
                }
                Query { req_id, .. } => self.shared.reply(req_id, SiteReply::Error(SiteError::TabNotFound(id)), request.sync),
                // News a frozen page cannot take lets it go, so it never sees another document
                // change under it: the browser closes it, and a thaw meanwhile loads it again.
                DeliverStorageEvent { .. } | DeliverFrameMessage { .. } | Popup { .. } if !tab.evicted => {
                    tab.evicted = true;
                    self.shared.emit(SiteEvent::FreezeOutcome { tab_id: id, document: tab.session.document, eligible: false, approx_bytes: 0 });
                }
                _ => return,
            }
            return self.shared.wake_ui();
        }
        if request.cmd.supersedes_navigation() { tab.navigation_command_seq += 1; }
        let s = &mut tab.session;
        let mut ack = false;
        let events = match request.cmd {
            PlaceTab { site, history, documents, load, viewport, dpi, dark, network_tools_open, .. } => {
                s.site = Some(site);
                s.history = Arc::unwrap_or_clone(history);
                s.documents = documents;
                s.resize(viewport.width, viewport.height, dpi);
                s.devtools_set_network_open(network_tools_open);
                let mut events = s.handle_command(wt::PageCommand::SetDarkMode(dark), m);
                events.extend(s.start_placement(load, m));
                events
            }
            OpenTab { url, viewport, dpi, dark, network_tools_open, .. } => {
                s.resize(viewport.width, viewport.height, dpi);
                s.devtools_set_network_open(network_tools_open);
                let mut events = s.handle_command(wt::PageCommand::SetDarkMode(dark), m);
                events.extend(s.handle_command(wt::PageCommand::Navigate { url }, m));
                events
            }
            DeliverFrameMessage { nav_epoch, source, origin, target_origin, payload, .. } => {
                let mut events = Vec::new();
                if s.document == nav_epoch && (target_origin == "*" || s.host.page.origin.to_string() == target_origin) {
                    let source_ctx = source.and_then(|wire| s.host.frames.by_iframe.iter().find_map(|(&id, f)|
                        (f.active && f.remote.is_some_and(|(_, slot)| slot == Some(wire))).then_some(id)));
                    if source_ctx.is_some() || (source.is_none() && s.host.frames.remote_parent.is_some()) {
                        s.ensure_realm();
                        // The message may bring an object of any interface.
                        s.install_late_interfaces();
                        s.deliver_post_message(None, payload, &origin, source_ctx, source.is_none(), &mut events);
                        s.settle(m, &mut events);
                    }
                }
                events
            }
            CompleteSurfaceLoad { nav_epoch, surface_id, .. } | NavigateSurface { nav_epoch, surface_id, .. } => {
                let frame = s.host.frames.by_iframe.iter().find_map(|(&id, f)| {
                    (f.active && f.remote.is_some_and(|(r,w)| r.load == f.load_id && w == Some(surface_id)))
                        .then_some((id, f.doc, f.load_id))
                });
                let mut events = Vec::new();
                if let Some((id,doc,load)) = frame.filter(|_| nav_epoch == s.document) {
                    if let NavigateSurface { navigation, .. } = request.cmd {
                        if matches!(navigation.url.scheme(), "http" | "https") && matches!(navigation.method.as_str(), "GET" | "POST") {
                            let mut job = s.host.doc_nav(doc, navigation.url);
                            job.method = navigation.method;
                            job.body = navigation.body;
                            if let Some(content_type) = navigation.content_type {
                                job.headers.push(("Content-Type".into(), content_type.into()));
                            }
                            crate::frames_nav::navigate_iframe_job(s, id, job, &mut events);
                        }
                    } else {
                        s.host.frames.by_iframe.get_mut(&id).unwrap().dcl_fired = true;
                        crate::frames_nav::complete_frame_load(s, id, load, None, nav_epoch, &mut events);
                    }
                    s.settle(m, &mut events);
                }
                events
            }
            BindSurface { nav_epoch, request, surface_id, .. } => {
                let mut events = Vec::new();
                if s.document == nav_epoch {
                    if let Some((_, binding)) = s.host.frames.by_iframe.values_mut()
                        .filter(|f| f.active && f.load_id == request.load)
                        .filter_map(|f| f.remote.as_mut()).find(|(r, _)| *r == request) {
                        *binding = Some(surface_id);
                        s.host.dirty.layout = true;
                        s.settle(m, &mut events);
                    }
                }
                events
            }
            TraverseTo { index, .. } => {
                let mut events = Vec::new();
                s.traverse_to(index, &mut events);
                s.settle(m, &mut events);
                events
            }
            OpenFrom { url, initiator, .. } => s.open_from(&url, initiator, m),
            Replace { url, .. } => s.replace(&url, m),
            Page { cmd, .. } => s.handle_command(cmd, m),
            Resize { width, height, dpi, .. } => s.handle_command(wt::PageCommand::Input(
                wt::WebInputEvent::Resize { width, height, dpi }), m),
            SetVisible { visible, .. } => {
                let hiding = tab.visible && !visible;
                tab.visible = visible;
                let repaint = visible && std::mem::take(&mut s.hibernated);
                let mut events = s.set_visibility(visible, m);
                // A paused video may already have an idle schedule. Tell the
                // display to retire the old queue without requesting a frame.
                if hiding && s.host.media_playback.has_suspended_display() { tab.last_render = None; }
                if repaint { s.host.dirty.paint = true; s.settle(m, &mut events); }
                events
            }
            SetScrollGestureActive { active, .. } => s.set_scroll_gesture_active(active, m),
            Popup { proxy, origin, action, .. } => {
                let mut events = Vec::new();
                s.ensure_realm();
                s.popup_action(proxy, origin, action, &mut events);
                s.settle(m, &mut events);
                events
            }
            DeliverStorageEvent { origin, key, old_value, new_value, url, .. } => {
                if s.host.page.origin.to_string() != origin || origin == "null" { return; }
                // Without a realm nothing listens for it, and script to come reads the area itself.
                if s.js.is_none() { return; }
                s.host.timers.schedule_storage_event(crate::frames::FrameTask::root(&s.host), false,
                    crate::web_apis::StorageChange { key, old: old_value, new: new_value, url });
                s.tick(false, m)
            }
            SyncLayerScrolls { nav_epoch, doc_incarnation, scroll_seq, root, layers, .. } => {
                if scroll_seq < tab.scroll_seq { return; }
                tab.scroll_seq = scroll_seq;
                ack = true;
                if (nav_epoch, doc_incarnation) != (s.document, s.host.document_incarnation()) { Vec::new() } else {
                    let root = root.filter(|p| p.x.is_finite() && p.y.is_finite());
                    let moves = layers.into_iter().filter_map(|(node, x, y)| {
                        if !x.is_finite() || !y.is_finite() { return None; }
                        Some((node.checked_add(1)?, wt::Point::new(x, y)))
                    }).chain(root.map(|to| (0, to)));
                    compositor_scrolls(s, &mut tab.scene, moves, m)
                }
            }
            SyncScroll { nav_epoch, doc_incarnation, scroll_seq, x, y, .. } => {
                if scroll_seq < tab.scroll_seq { return; }
                tab.scroll_seq = scroll_seq;
                ack = true;
                // A scroll of the document before a navigation only advances the sequence.
                let document = (nav_epoch, doc_incarnation);
                if document != (0, 0) && document != (s.document, s.host.document_incarnation()) { Vec::new() } else {
                    if s.site_paint.active() {
                        // An absolute reveal on a locked axis supersedes
                        // wheel offsets predicted before it, like script.
                        let [lock_x, lock_y] = s.host.viewport_scrolling(s.host.page.doc).locked;
                        let at = s.paint_tree().viewport_scroll;
                        if (!lock_x || x == at.x) && (!lock_y || y == at.y) {
                            tab.scene.synced.entry(0).or_default().requested = Some(wt::Point::new(x, y));
                        }
                    }
                    compositor_scroll(s, x, y, m)
                }
            }
            SyncScrolls(sync) => {
                // The byte path checked the message as it decoded it; a native one is checked here.
                if sync.validate(&wt::SceneLimits::DEFAULT).is_err() || sync.scroll_seq < tab.scroll_seq { return; }
                tab.scroll_seq = sync.scroll_seq;
                ack = true;
                // Offsets for another document, or predicted before one of this document's own
                // scrolls, only advance the sequence.
                if (sync.nav_epoch, sync.doc_incarnation) != (s.document, s.host.document_incarnation())
                    || sync.scroll_epoch < tab.scene.scroll_epoch { Vec::new() } else {
                    let moves = sync.updates.iter().map(|u| (u.key.scroll_node, u.offset));
                    compositor_scrolls(s, &mut tab.scene, moves, m)
                }
            }
            RequestFullScene { .. } => {
                if m.fonts().shaper_catalog().is_some() {
                    tab.scene.restart();
                    s.site_paint = SitePaint::Scene;
                    if tab.last_frame.as_ref().is_some_and(|f| f.nav_epoch == s.document) {
                        s.prepare_site_scene(false, false);
                    }
                }
                Vec::new()
            }
            ObserveWheel { nav_epoch, doc_incarnation, dispatch, x, y, dx, dy, .. } => {
                if (nav_epoch, doc_incarnation) != (s.document, s.host.document_incarnation()) { return; }
                s.host.clock.refresh_anim();
                let mut events = Vec::new();
                dispatch.deliver(s, |s| s.observe_wheel(x, y, dx, dy, &mut events));
                s.settle(m, &mut events);
                s.devtools_end_turn();
                events
            }
            Wheel { nav_epoch, doc_incarnation, wheel_seq, dispatch, act, prediction, x, y, dx, dy, .. } => {
                tab.wheel_seq = tab.wheel_seq.max(wheel_seq);
                if let Some((seq, _)) = prediction { tab.scroll_seq = tab.scroll_seq.max(seq); }
                ack = true;
                let current = |s: &PageSession| (nav_epoch, doc_incarnation) == (s.document, s.host.document_incarnation());
                let events = if current(s) {
                    // Asked, only its listeners can have scrolled the document.
                    tab.scene.wheel |= act != WheelAct::Ask;
                    s.handle_wheel(act, dispatch, wt::Point::new(x, y), wt::Point::new(dx, dy), m)
                } else { Vec::new() };
                if act == WheelAct::Ask || s.host.frames.remote_parent.is_some() {
                    let remainder = if current(s) { s.host.input.wheel_remainder } else { wt::Point::ZERO };
                    self.shared.emit(SiteEvent::WheelResult { tab_id: id, nav_epoch, wheel_seq, remainder });
                }
                events
            }
            RenderOpportunity { cycle_id, .. } => {
                if !tab.visible || cycle_id < tab.cycle_id {
                    // Passed by, still answered: the compositor has one cycle out at a time.
                    self.shared.emit(SiteEvent::RenderAck { tab_id: id, nav_epoch: s.document, cycle_id });
                    return self.shared.wake_ui();
                }
                tab.cycle_id = cycle_id;
                (ack, tab.render_ack) = (true, true);
                s.host.clock.sample_frame();
                s.tick(true, m)
            }
            SetPerfMonitoring { enabled, .. } => {
                s.devtools_set_perf_monitoring(enabled);
                Vec::new()
            }
            SetNetworkToolsOpen { open, .. } => { s.devtools_set_network_open(open); Vec::new() }
            HibernateTab { .. } => {
                if tab.hibernate() { m.fonts().prune_web_fonts(); self.trim.release(); }
                return;
            }
            FreezeTab { .. } => {
                let mut events = Vec::new();
                let eligible = s.freeze_in_place(m, &mut events);
                let document = s.document;
                if eligible {
                    // Hidden and hibernated like a background tab, and no turn runs until the thaw.
                    (tab.visible, tab.frozen) = (false, true);
                    tab.hibernate();
                    (tab.deadline, tab.last_render, tab.render_ack) = (None, None, false);
                    tab.held.extend(events.into_iter().filter(|event| matches!(event, RuntimeEvent::Resource(_))));
                    m.fonts().prune_web_fonts();
                    self.trim.release();
                }
                let approx_bytes = if eligible { tab.session.kept_bytes() } else { 0 };
                self.shared.emit(SiteEvent::FreezeOutcome { tab_id: id, document, eligible, approx_bytes });
                return self.shared.wake_ui();
            }
            ThawTab { history, documents, index, viewport, dpi, dark, visible, network_tools_open, .. } => {
                s.history = Arc::unwrap_or_clone(history);
                s.documents = s.documents.max(documents);
                s.devtools_set_network_open(network_tools_open);
                // The page hears it was resized while away, as a shown page would.
                let resize = wt::WebInputEvent::Resize { width: viewport.width, height: viewport.height, dpi };
                let mut events = s.handle_command(wt::PageCommand::Input(resize), m);
                events.extend(s.handle_command(wt::PageCommand::SetDarkMode(dark), m));
                let kept = std::mem::take(&mut tab.frozen) & !std::mem::take(&mut tab.evicted);
                events.append(&mut tab.held);
                tab.visible = visible;
                let s = &mut tab.session;
                let repaint = visible && std::mem::take(&mut s.hibernated);
                events.extend(s.set_visibility(visible, m));
                if !(kept && s.thaw_in_place(index, &mut events)) {
                    // Let go meanwhile, or another document: the entry loads as on a new placement.
                    s.bfcache.frozen_at = None;
                    events.extend(s.start_placement(crate::site_wire::SiteLoad::Traverse(index), m));
                }
                if repaint { s.host.dirty.paint = true; }
                s.settle(m, &mut events);
                (ack, tab.last_stats) = (true, None);
                // What woke the page while it was frozen is looked at on its next turn.
                self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).wake_tabs.insert(id);
                events
            }
            Query { req_id, query, .. } => {
                if request.sync && !self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).pending_queries.contains_key(&req_id) { return; }
                let mut events = Vec::new();
                let reply = if let SiteQuery::WebMcpInvoke(invocation) = query {
                    if tab.webmcp.is_some() {
                        SiteReply::Error(SiteError::Busy)
                    } else {
                        let call_id = invocation.call_id;
                        s.ensure_realm();
                        let Some(outcome) = s.webmcp_start(invocation, m, &mut events) else {
                            // Return to the site loop so timers, cancellation and navigation
                            // can run while the page settles an asynchronous tool.
                            tab.webmcp = Some(PendingWebMcp { req_id, sync: request.sync, call_id });
                            tab.publish(id, events, false, &mut *m.fonts(), &self.shared);
                            return;
                        };
                        SiteReply::WebMcpResult(outcome)
                    }
                } else {
                    answer(self.services.grant_scope(id), tab.navigation_command_seq, s, query, m, &mut events)
                };
                tab.publish(id, events, false, &mut *m.fonts(), &self.shared);
                self.shared.reply(req_id, reply, request.sync);
                return;
            }
            CloseTab { .. } | FontsChanged { .. } | SetTimezone { .. } | SetJitEnabled(_) | MemoryPressure(_) | Terminate => unreachable!(),
        };
        tab.publish(id, events, ack, &mut *m.fonts(), &self.shared);
    }
}

/// The page takes the compositor's scroll: the viewport moves (one `scroll` event), then the
/// hover follows the pointer, as after a wheel the page scrolled itself (deferred to the end
/// of a scroll gesture).
fn compositor_scroll(s: &mut PageSession, x: f32, y: f32, m: &mut dyn wt::TextMeasurer) -> Vec<RuntimeEvent> {
    let before = s.paint_tree().viewport_scroll;
    let mut events = s.scroll_viewport_to(x, y, m);
    if s.paint_tree().viewport_scroll != before { hover_follows_scroll(s, m, &mut events); }
    events
}

/// Move every scrollport in a wheel chain before notifying the page. Both
/// list and scene offsets use the paint scroll IDs, with zero for the root.
fn compositor_scrolls(s: &mut PageSession, scene: &mut SceneLane, moves: impl Iterator<Item = (u32, wt::Point)>,
    m: &mut dyn wt::TextMeasurer) -> Vec<RuntimeEvent> {
    let mut events = Vec::new();
    let mut scrolls = crate::scroll::UserScrolls::default();
    for (node, to) in moves {
        let Some(port) = scroll_port(s.paint_tree(), node) else { continue };
        if s.site_paint.active() { scene.synced.entry(node).or_default().requested = Some(to); }
        // The user's own scrolling wins over a position being restored.
        if port.is_none() { s.restore = None; }
        scrolls.apply(&mut s.host, None, port, to);
    }
    let moved = scrolls.notify(s, &mut events);
    s.settle(m, &mut events);
    if moved { hover_follows_scroll(s, m, &mut events); }
    events
}

fn hover_follows_scroll(s: &mut PageSession, m: &mut dyn wt::TextMeasurer, events: &mut Vec<RuntimeEvent>) {
    if s.host.input.scroll_gesture_active {
        s.host.input.hover_deferred = true;
    } else if let Some(p) = s.host.input.last_pointer() {
        s.pointer(p, events);
        s.settle(m, events);
    }
}

fn answer(scope: wt::AiGrantScope, command_seq: u64, s: &mut PageSession, query: SiteQuery,
    m: &mut dyn wt::TextMeasurer, events: &mut Vec<RuntimeEvent>) -> SiteReply {
    use SiteQuery as Q;
    use SiteReply as R;
    match query {
        Q::WebMcpList => {
            s.flush_layout_if_dirty(m);
            R::WebMcpTools(s.webmcp_list())
        }
        Q::WebMcpInvoke(_) => unreachable!("invocations can defer the reply"),
        Q::WebMcpCancel { call_id } => R::WebMcpResult(s.webmcp_cancel(call_id)),
        Q::DomSnapshot { max_nodes } => R::DomSnapshot(s.devtools_dom_snapshot(max_nodes)),
        Q::NodeStyles { node_id } => {
            let (styles, model) = s.devtools_node_styles(node_id);
            R::NodeStyles(styles, model)
        }
        Q::HitTest { point } => R::HitTest(s.devtools_hit_test(point)),
        Q::HighlightGeometry { node_id } => R::HighlightGeometry(s.devtools_highlight_geometry(node_id)),
        Q::MatchedRules { node_id } => R::MatchedRules(s.devtools_matched_rules(node_id)),
        Q::SetInlineStyleAttr { node_id, css_text } => {
            *events = s.devtools_set_inline_style_attr(node_id, &css_text, m);
            R::Done
        }
        Q::SetInspectedNode { node_id } => { s.devtools_set_inspected_node(node_id); R::Done }
        Q::InspectedNode => R::InspectedNode(s.devtools_inspected_node()),
        Q::NetworkSnapshot => R::NetworkSnapshot { revision: s.devtools_network_revision(), entries: s.devtools_network_entries().to_vec() },
        Q::NetworkEntry { id } => R::NetworkEntry(s.devtools_network_entry(id).cloned()),
        Q::SetPreserveNetworkLog { preserve } => { s.devtools_set_preserve_network_log(preserve); R::Done }
        Q::ClearNetworkLog => { s.devtools_clear_network_log(); R::Done }
        Q::StartPerfRecording => { s.devtools_start_perf_recording(); R::Done }
        Q::StopPerfRecording => R::StopPerfRecording(s.devtools_stop_perf_recording()),
        Q::PerfRolling => {
            let (frames, stats) = s.devtools_perf_rolling();
            R::PerfRolling { revision: s.devtools_perf_revision(), recording: s.devtools_is_perf_recording(),
                frames: frames.to_vec(), stats }
        }
        Q::PerfClear => { s.devtools_perf_clear(); R::Done }
        Q::RecordRenderProfile { raster_plan_us, raster_draw_us, gpu_upload_us, glyph_hit_pct, image_hit_pct,
            svg_hit_pct, culled_items, layers } => {
            s.devtools_record_render_profile(raster_plan_us, raster_draw_us, gpu_upload_us,
                glyph_hit_pct, image_hit_pct, svg_hit_pct, culled_items, layers);
            R::Done
        }
        Q::Sources => R::Sources(s.devtools_sources()),
        Q::SourceContent { id } => R::SourceContent(s.devtools_source_content(id)),
        Q::StorageEntries { kind } => R::StorageEntries(s.devtools_storage_entries(kind)),
        Q::SetStorageEntry { kind, key, value } => R::SetStorageEntry(s.devtools_set_storage_entry(kind, key, value)),
        Q::RemoveStorageEntry { kind, key } => R::RemoveStorageEntry(s.devtools_remove_storage_entry(kind, &key)),
        Q::ClearStorage { kind } => { s.devtools_clear_storage(kind); R::Done }
        Q::FindInPage { query } => R::FindInPage(crate::find_in_page::find_rects(s, m, &query)),
        Q::A11ySnapshot { filter } => R::A11ySnapshot(s.a11y_snapshot(&filter, m)),
        Q::A11yDiff { since_snapshot_id, filter } => R::A11yDiff(s.a11y_diff(since_snapshot_id, &filter, m)),
        Q::A11yPageState => R::A11yPageState(s.a11y_page_state()),
        Q::A11yNetworkTail { limit, only_errors, since_id } => R::A11yNetworkTail(s.a11y_network_tail(limit, only_errors, since_id)),
        Q::A11ySettleStatus => R::A11ySettleStatus(s.a11y_settle_status()),
        Q::A11yCheckCondition { condition, options } => R::A11yCheckCondition(s.a11y_check_condition(&condition, &options, m)),
        Q::A11yOsSnapshot { window } => R::A11yOsSnapshot(s.a11y_os_snapshot(window, m)),
        Q::A11yExecute { action } => {
            if !matches!(action.locator(), Some(wt::AiLocator::Part { .. })) {
                return R::A11yExecute(Err(wt::AiActionError::NotAuthorized { detail: "only parts act without a grant".into() }));
            }
            s.ensure_realm();
            let (result, changes) = s.a11y_execute(&action, m);
            *events = changes;
            R::A11yExecute(result)
        }
        Q::A11yGrant { actions } => {
            let mut grants = s.a11y_grant(&actions, scope, m);
            let doc = s.host.document_incarnation();
            for grant in grants.iter_mut().flatten() { grant.doc_incarnation = doc; }
            R::A11yGrant(grants)
        }
        Q::A11yExecuteGranted { mut grant } => {
            // The accessibility layer keys local grants by DOM arena. At the
            // transport boundary document.open() must also retire old grants.
            if grant.doc_incarnation != s.host.document_incarnation() {
                return R::A11yExecute(Err(wt::AiActionError::NotAuthorized { detail: "the page has been replaced".into() }));
            }
            grant.doc_incarnation = s.host.page.dom.dom_id();
            s.ensure_realm();
            let (result, changes) = s.a11y_execute_granted(&grant, scope, m);
            *events = changes;
            R::A11yExecute(result)
        }
        Q::A11yRegisterPermissionPrompt { prompt, document } => {
            if document == s.document { s.a11y_register_permission_prompt(prompt); }
            R::Done
        }
        Q::A11yClearPermissionPrompt { prompt_id } => { s.a11y_clear_permission_prompt(prompt_id); R::Done }
        Q::RenderWork => R::RenderWork(s.render_work()),
        Q::JitStats => {
            let mut stats = s.jit_stats();
            // A document without a realm yet gets both backends with it.
            if s.js.is_none() && s.config.enable_js {
                let on = stats.supported && s.config.effective_jit_enabled();
                (stats.js_backend_active, stats.wasm_backend_active) = (on, on && cfg!(feature = "wasm"));
            }
            R::JitStats(stats)
        }
        Q::CreateIsolatedWorld { doc_incarnation } => {
            // Its limits are what the page's realm leaves over.
            s.ensure_realm();
            crate::browser_host::create_realm(s, doc_incarnation)
        }
        Q::DestroyIsolatedWorld { doc_incarnation, realm_id, realm_incarnation } =>
            crate::browser_host::destroy_realm(s, doc_incarnation, realm_id, realm_incarnation),
        Q::EvalInWorld { doc_incarnation, realm_id, realm_incarnation, source } =>
            crate::browser_host::eval_in_world(s, doc_incarnation, realm_id, realm_incarnation, &source),
        Q::PageClock { doc_incarnation, advance } => {
            if doc_incarnation != s.host.document_incarnation() {
                return R::Error(SiteError::InvalidMessage("stale clock target".into()));
            }
            if let Some(delta) = advance {
                if !s.config.deterministic_clock || s.needs_wall_clock() {
                    return R::Error(SiteError::InvalidMessage("page requires wall clock".into()));
                }
                *events = s.advance_time(delta, true, m);
                if doc_incarnation != s.host.document_incarnation() {
                    return R::Error(SiteError::InvalidMessage("clock target navigated".into()));
                }
            }
            R::PageClock(s.host.clock.now())
        }
        Q::History { doc_incarnation, action, index } => {
            use crate::HistoryAction;
            if doc_incarnation != s.host.document_incarnation() || action.index(&s.history) != index {
                return R::Error(SiteError::InvalidMessage("stale history target".into()));
            }
            match action {
                HistoryAction::Back | HistoryAction::Forward => {
                    if let Some(index) = index {
                        s.traverse_to(index, events);
                        s.settle(m, events);
                    }
                }
                HistoryAction::Reload => *events = s.handle_command(wt::PageCommand::Reload, m),
                HistoryAction::Stop => *events = s.handle_command(wt::PageCommand::Stop, m),
            }
            R::HistoryDone { command_seq }
        }
        Q::Custom { kind, payload } => R::Custom { kind, payload },
    }
}

#[cfg(test)]
#[path = "site_host_tests.rs"]
mod site_host_tests;

#[cfg(test)]
mod wheel_attribute_tests {
    use super::{wt, ScrollRegions};
    use crate::PageSession;

    const VIEW: wt::Size = wt::Size { width: 240., height: 160. };

    fn page(html: &str) -> PageSession {
        let mut s = PageSession::new(VIEW, crate::RuntimeConfig::default());
        s.handle_command(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: html.into() }, &mut wt::FixedTextMeasurer);
        s.poll_until_idle(&mut wt::FixedTextMeasurer, std::time::Duration::from_secs(5));
        s
    }

    fn js(s: &mut PageSession, source: &str) {
        s.handle_command(wt::PageCommand::EvalJs { id: 1, source: source.into() }, &mut wt::FixedTextMeasurer);
    }

    fn rects(s: &PageSession) -> Vec<wt::Rect> { ScrollRegions::default().non_passive(s, VIEW) }

    #[test]
    fn wheel_attributes_count_in_documents_frames_and_shadow_trees_while_shown() {
        let mut s = page("<body style='margin:0'><div id=a style='height:10px'></div><div id=host style='height:20px'></div>\
            <iframe id=f style='border:0;display:block;width:100px;height:40px' srcdoc=\"<body style='margin:0'><p id=q style='margin:0;height:5px'></p>\"></iframe>\
            <template><b onwheel='x()'></b></template></body>");
        assert_eq!(rects(&s), [], "a template's contents are not shown");
        js(&mut s, "a.setAttribute('onwheel', 'x()')");
        assert_eq!(rects(&s), [wt::Rect::new(0., 0., 240., 10.)]);
        js(&mut s, "a.removeAttribute('onwheel'); host.attachShadow({mode:'open'}).innerHTML = '<div onmousewheel=x() style=height:8px></div>'");
        assert_eq!(rects(&s), [wt::Rect::new(0., 10., 240., 8.)]);
        js(&mut s, "host.remove(); f.contentDocument.getElementById('q').setAttribute('onwheel', 'x()')");
        assert_eq!(rects(&s), [wt::Rect::new(0., 10., 100., 5.)]);
        js(&mut s, "f.remove()");
        assert_eq!(rects(&s), []);
        js(&mut s, "document.body.setAttribute('onwheel', 'x()')");
        assert_eq!(rects(&s), [wt::Rect::new(0., 0., VIEW.width, VIEW.height)]);
    }

    #[test]
    fn finding_wheel_attributes_after_an_edit_costs_no_walk_of_the_document() {
        // The shortest of many runs: how long a busy machine takes says nothing.
        let shortest = |elements: usize| {
            let mut s = page(&format!("<body onwheel='x()'><div id=a>a</div>{}</body>", "<p><i></i></p>".repeat(elements / 2)));
            let a = s.host.page.dom.get_element_by_id(s.host.page.doc, "a").unwrap();
            let mut regions = ScrollRegions::default();
            (0..40).map(|i| {
                s.host.page.dom.set_attr(a, "class", if i % 2 == 0 { "x" } else { "y" });
                let start = std::time::Instant::now();
                assert_eq!(regions.non_passive(&s, VIEW).len(), 1);
                start.elapsed()
            }).min().unwrap()
        };
        let (small, large) = (shortest(200), shortest(40_000));
        assert!(large < small * 10 + std::time::Duration::from_micros(40), "200 elements: {small:?}, 40000: {large:?}");
    }
}

#[cfg(test)]
mod webmcp_tests {
    use super::*;
    use wt::webmcp::*;

    #[test]
    fn w4a_site_cancels_pending_promise_and_traces_only_metadata() {
        let config = crate::RuntimeConfig { enable_js: true, fetch_workers: 1, ..Default::default() };
        let site = SiteKey::from_url("https://shop.test/");
        let transport = ThreadSiteTransport::new(site.clone(), BrowserServicesHandle::from_config(config),
            Box::new(wt::FixedTextMeasurer)).unwrap();
        transport.serialize_queues();
        transport.enable_trace_check();
        transport.send(SiteCommand::PlaceTab {
            tab_id: 1, site, history: Arc::default(), documents: 0,
            load: SiteLoad::Html { base_url: "https://shop.test/".into(), html: r#"<script>
                navigator.modelContext.registerTool({name:'lookup', description:'Wait',
                    execute(){ return new Promise(() => {}); }});
            </script>"#.into() },
            viewport: wt::Size::new(240., 140.), dpi: 1., dark: false, network_tools_open: false,
        }).unwrap();
        let ask = |query| transport.query_sync(1, query, Duration::from_secs(2)).unwrap();
        let SiteReply::WebMcpTools(tools) = ask(SiteQuery::WebMcpList) else { panic!() };
        assert_eq!(tools.len(), 1);
        let invoke = |id| transport.send(SiteCommand::Query {
            tab_id: 1, req_id: id, query: SiteQuery::WebMcpInvoke(WebMcpInvocation {
                call_id: id, expected_doc_incarnation: tools[0].doc_incarnation, expected_origin: tools[0].origin.clone(),
                name: "lookup".into(), user_confirmed: false, arguments_json: r#"{"value":"trace-sentinel"}"#.into(),
            }),
        }).unwrap();
        invoke(1);
        let aborted = ask(SiteQuery::WebMcpCancel { call_id: 1 });
        assert!(matches!(aborted, SiteReply::WebMcpResult(WebMcpOutcome::Error { code: WebMcpErrorCode::Aborted, .. })));
        invoke(2);
        transport.send(SiteCommand::Page { tab_id: 1, cmd: wt::PageCommand::EvalJs {
            id: 1, source: "navigator.modelContext.unregisterTool('lookup')".into(),
        }}).unwrap();
        assert!(matches!(ask(SiteQuery::WebMcpList), SiteReply::WebMcpTools(list) if list.is_empty()));
        let mut replies = Vec::new();
        while let Some(event) = transport.try_recv() {
            if let SiteEvent::QueryReply { req_id, reply: SiteReply::WebMcpResult(WebMcpOutcome::Error { code, .. }) } = event {
                replies.push((req_id, code));
            }
        }
        assert_eq!(replies, [(1, WebMcpErrorCode::Aborted), (2, WebMcpErrorCode::Aborted)]);
        let trace = transport.trace_events();
        assert!(trace.iter().any(|e| matches!(e, ProtocolEvent::WebMcpToolsChanged { tool_count: 1, .. })));
        assert!(!format!("{trace:?}").contains("trace-sentinel"));
        transport.check_protocol_trace().unwrap();
    }
}

#[cfg(test)]
mod scene_tests {
    use super::*;
    use makepad_web_paint::{FallbackOrder, FontFaceBytes, ShaperCatalog};
    use wt::{SceneDelta, WheelHandling};

    const WAIT: Duration = Duration::from_secs(5);
    const VIEW: wt::Size = wt::Size::new(240., 140.);
    const PAGE: &str = "<body style='margin:0'><div id=a style='height:10px' onwheel='x()'></div>\
        <div id=inner style='height:60px;overflow:auto'><div style='height:300px'></div></div>\
        <div style='height:1000px;background:#abc'></div></body>";

    /// Fixed metrics, and a catalog without faces for a scene's fonts.
    struct Fonts(Arc<ShaperCatalog>);

    impl wt::TextMeasurer for Fonts {
        fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics { wt::FixedTextMeasurer.font_metrics(font) }
        fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 { wt::FixedTextMeasurer.measure_width(font, text) }
    }

    impl SiteTextMeasurerOps for Fonts {
        fn put_web_font(&mut self, _: String, _: u16, _: bool, _: Arc<[u8]>) {}
        fn clear_web_fonts(&mut self) {}
        fn shaper_catalog(&self) -> Option<Arc<ShaperCatalog>> { Some(self.0.clone()) }
    }

    struct Site {
        transport: ThreadSiteTransport,
        signal: mpsc::Receiver<()>,
        resources: std::cell::Cell<u64>,
    }

    impl Site {
        fn open(measurer: Box<dyn SiteTextMeasurerOps>, serialized: bool) -> Self {
            Self::placement(measurer, serialized, false)
        }

        fn placement(measurer: Box<dyn SiteTextMeasurerOps>, serialized: bool, scenes: bool) -> Self {
            let (wake, signal) = mpsc::sync_channel(1);
            let config = SiteTransportConfig { scenes, ui_wake: Some(Arc::new(move || { let _ = wake.try_send(()); })), ..Default::default() };
            let transport = ThreadSiteTransport::spawn(config, measurer).unwrap();
            if serialized { transport.serialize_queues(); }
            let site = Self { transport, signal, resources: Default::default() };
            site.send(SiteCommand::OpenTab { tab_id: 1, url: "about:blank".into(), viewport: VIEW, dpi: 1., dark: false, network_tools_open: false });
            site.page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: PAGE.into() });
            site
        }

        fn with_scenes(serialized: bool) -> Self {
            let faces = std::array::from_fn(|_| FontFaceBytes::empty(""));
            Self::open(Box::new(Fonts(ShaperCatalog::new(faces, FallbackOrder::BundledFirst))), serialized)
        }

        fn send(&self, cmd: SiteCommand) { self.transport.send(cmd).unwrap(); }
        fn page(&self, cmd: wt::PageCommand) { self.send(SiteCommand::Page { tab_id: 1, cmd }); }

        /// The first frame `accept` takes, counting the resource batches that pass.
        fn frame(&self, accept: impl Fn(&CommittedFrame) -> bool) -> CommittedFrame {
            let deadline = Instant::now() + WAIT;
            loop {
                while let Some(event) = self.transport.try_recv() {
                    match event {
                        SiteEvent::Resources { .. } => self.resources.set(self.resources.get() + 1),
                        SiteEvent::Frame(frame) if accept(&frame) => return frame,
                        SiteEvent::Crashed { reason, .. } => panic!("site crashed: {reason}"),
                        _ => {}
                    }
                }
                self.signal.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("a frame before the deadline");
            }
        }

        /// The compositor's scroll of `nodes` of the document of `frame`, each to `y`.
        fn sync(&self, frame: &CommittedFrame, scroll_epoch: u64, scroll_seq: u64, nodes: &[(u32, f32)]) {
            let updates = nodes.iter().map(|&(scroll_node, y)| wt::ScrollSync {
                key: wt::ScrollKey { placement_id: 1, scroll_node }, offset: wt::Point::new(0., y), seq: scroll_seq,
            }).collect();
            self.send(SiteCommand::SyncScrolls(wt::SyncScrolls {
                placement_id: 1, doc_incarnation: frame.doc_incarnation, nav_epoch: frame.nav_epoch, scroll_epoch, scroll_seq, updates,
            }));
        }
    }

    fn whole(frame: &CommittedFrame) -> bool { frame.scene.as_ref().is_some_and(|commit| matches!(commit.delta, SceneDelta::Full(_))) }

    fn scrolls(commit: &wt::SceneCommit) -> Vec<(u32, f32)> {
        let SceneDelta::PropertiesOnly { scroll_updates, .. } = &commit.delta else { panic!("not a change of values: {:?}", commit.delta) };
        let mut moved: Vec<_> = scroll_updates.iter().map(|(key, state)| (key.scroll_node, state.offset.y)).collect();
        moved.sort_by_key(|&(node, _)| node);
        moved
    }

    #[test]
    fn adjacent_scene_scrolls_coalesce_only_for_the_same_container_and_epoch() {
        let scroll = |seq, node, epoch| SiteCommand::SyncScrolls(wt::SyncScrolls {
            placement_id: 1, doc_incarnation: 1, nav_epoch: 2, scroll_epoch: epoch, scroll_seq: seq,
            updates: vec![wt::ScrollSync { key: wt::ScrollKey { placement_id: 1, scroll_node: node },
                offset: wt::Point::new(0., seq as f32), seq }],
        });
        let mut queued = Vec::new();
        let mut add = |cmd| {
            let mut request = QueuedRequest::new(cmd, false, false).unwrap();
            coalesce_tail(&mut queued, &mut request);
            queued.push(request);
        };
        for seq in 1..=240 { add(scroll(seq, 0, 0)); }
        add(scroll(241, 7, 0));
        add(scroll(242, 7, 1));
        add(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 4, vsync_ns: 5 });
        add(scroll(243, 7, 1));
        let seen: Vec<_> = queued.into_iter().map(|q| match q.unpack().unwrap().cmd {
            SiteCommand::SyncScrolls(sync) => sync.scroll_seq,
            SiteCommand::RenderOpportunity { .. } => 0,
            _ => panic!("unexpected command"),
        }).collect();
        assert_eq!(seen, [240, 241, 242, 0, 243]);
    }

    #[test]
    fn a_scene_placement_skips_list_paint_and_replays_real_mutations() {
        use makepad_web_paint::{build_display_list, rasterize_display_list, rasterize_scene, SceneIndex, SceneOverrides, SceneSpatial};
        let mut fonts = Fonts(ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("")), FallbackOrder::BundledFirst));
        let mut s = PageSession::new(VIEW, Default::default());
        s.site_paint = SitePaint::Scene;
        let mut lane = SceneLane::new();
        let mut applied = wt::Scene::default();
        let load = wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(),
            html: "<style>body{margin:0}#a{height:25px;background:red;opacity:.5}#a.on{background:blue}</style>\
                <div id=a>first</div><div style='transform:translateX(7px)'><input id=f value=abc></div>\
                <div style='position:relative;height:700px;background:green'>\
                <div id=turn style='position:absolute;left:33px;top:20px;width:20px;height:12px;background:orange;transform:rotate(1deg)'></div>\
                </div>".into() };
        let edit = |source: &str| wt::PageCommand::EvalJs { id: 1, source: source.into() };
        for (i, cmd) in [load, edit("document.getElementById('a').className='on'"),
            edit("document.getElementById('f').value='changed'"), edit("scrollTo(0,35)"),
            edit("document.getElementById('a').textContent='second'"), edit("scrollTo(0,0)"),
            edit("document.getElementById('a').style.opacity='.65'"),
            edit("document.getElementById('a').style.color='purple'"),
            edit("document.getElementById('turn').style.transform='rotate(38deg)'")].into_iter().enumerate() {
            let events = s.handle_command(cmd, &mut fonts);
            assert!(!events.iter().any(|e| matches!(e, RuntimeEvent::Page(wt::PageEvent::Frame(_)))));
            assert!(s.display_list().is_none() && matches!(s.site_paint, SitePaint::Pending { .. }), "paint {i}");
            assert_eq!(s.host.page.work.display_lists_rebuilt, 0, "paint {i}");
            if matches!(i, 1 | 2) {
                let base = s.host.paint_cache.scene.as_ref().expect("a paint-only change keeps the scene base");
                assert!(!base.dirty.is_empty(), "changed boxes are named at step {i}");
            }
            if i == 6 {
                assert!(s.host.paint_cache.scene.as_ref().is_some_and(|paint| paint.change == Some(SceneChange::Opacity)));
            }
            if matches!(i, 1 | 7) {
                assert!(s.host.paint_cache.scene.as_ref().is_some_and(|paint| paint.change == Some(SceneChange::Colors)), "paint {i}");
            }
            if i == 8 {
                assert!(s.host.paint_cache.scene.as_ref().is_some_and(|paint| paint.change == Some(SceneChange::Transforms)));
            }
            let frame = CommittedFrame {
                tab_id: 1, surface_id: wt::SurfaceId(1), doc_incarnation: s.host.document_incarnation(),
                nav_epoch: s.document, viewport: VIEW, dpi: 1., ..Default::default()
            };
            s.site_paint = SitePaint::Scene;
            lane.refresh_listeners(&s, s.host.events.observes_wheel());
            let commit = lane.commit(1, &mut s, &frame, &fonts).unwrap().expect("a visible change");
            if i == 8 {
                let stats = lane.last_emit;
                assert_eq!((stats.stacking_ops, stats.paint_ops, stats.rebuilt), (0, 0, 0));
                assert!(matches!(&commit.delta, SceneDelta::PropertiesOnly { transform_updates, .. } if transform_updates.len() == 1));
            }
            applied = applied.apply(1, &commit.delta, &wt::SceneLimits::DEFAULT).unwrap();
            assert!(lane.emitter.scene().is_some_and(|scene| **scene == applied));
            let index = SceneIndex::new(&applied);
            let live = SceneOverrides::default();
            let ours = rasterize_scene(&SceneSpatial::new(&applied, &index, &live), &fonts.0, &Default::default());
            let list = build_display_list(s.paint_tree(), VIEW);
            let reference = rasterize_display_list(&list, &Default::default());
            assert_eq!((ours.width, ours.height), (reference.width, reference.height));
            assert_eq!(ours.rgba.iter().zip(&reference.rgba).filter(|(a, b)| a != b).count(), 0, "paint {i}");
            assert!(s.display_list().is_none());
        }
    }

    #[test]
    fn scrolled_flex_rows_keep_fades_and_front_inserts_in_the_scene() {
        scrolled_flex_page("", false);
    }

    #[test]
    fn growing_flex_list_keeps_a_sticky_sibling_and_reuses_append_and_insert_ink() {
        scrolled_flex_page("align-self:flex-start;position:sticky;top:3px;height:40px", true);
    }

    #[test]
    fn one_watchdog_times_the_turns_of_every_site() {
        let (patient, quiet) = Shared::channel(false, None, Duration::from_secs(3600));
        let (hasty, news) = Shared::channel(false, None, Duration::from_millis(5));
        let _watched = [&patient, &hasty].map(|site| WATCHDOG.watch(site).unwrap());
        // The thread knows of a far deadline by the time a nearer one comes up.
        patient.turn(1, || {
            for tab in [7, 8] {
                hasty.turn(tab, || {
                    let packet = news.recv_timeout(Duration::from_secs(20)).expect("the turn that waits for its warning gets it");
                    assert!(matches!(packet.event, Packet::Native(SiteEvent::Unresponsive { tab_id, elapsed_ms }) if tab_id == tab && elapsed_ms >= 5));
                });
                assert!(matches!(news.try_recv().unwrap().event, Packet::Native(SiteEvent::Responsive { tab_id }) if tab_id == tab));
            }
        });
        assert!(news.try_recv().is_err() && quiet.try_recv().is_err(), "one warning per turn, and none for one in time");
    }

    #[test]
    fn the_engines_setup_is_not_the_pages_turn() {
        let (site, _news) = Shared::channel(false, None, Duration::from_secs(3600));
        site.turn(3, || {
            let due = site.turn_deadline().unwrap();
            let ready = off_the_turn_clock(|| {
                assert!(site.turn_deadline().is_none(), "nothing to report, however long it takes");
                thread::sleep(Duration::from_millis(5));
                Watchdog::now_ns()
            });
            let deadline = site.turn_deadline().unwrap();
            assert!(deadline >= ready + 3_600_000_000_000 && deadline > due, "the page has all of its time");
            off_the_turn_clock(|| assert_eq!(site.turn_deadline(), Some(deadline), "but only once a turn"));
            assert_eq!(site.turn_deadline(), Some(deadline));
        });
        assert!(site.turn_deadline().is_none());
        assert_eq!(off_the_turn_clock(|| 5), 5, "outside a turn it only runs");
    }

    fn scene_worker() -> (SiteWorker, mpsc::Receiver<EventPacket>, Arc<ShaperCatalog>) {
        configured_scene_worker(SiteTransportConfig::default())
    }

    fn configured_scene_worker(config: SiteTransportConfig) -> (SiteWorker, mpsc::Receiver<EventPacket>, Arc<ShaperCatalog>) {
        let fonts = ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("")), FallbackOrder::BundledFirst);
        let (shared, events) = Shared::channel(true, None, config.unresponsive_threshold);
        let mut worker = SiteWorker::new(shared, config.services, HeapTrim::new(None, config.heap_trim_interval, Instant::now()), config.create_session, config.stack_size, Box::new(Fonts(fonts.clone())));
        worker.make_tab(1, VIEW);
        worker.command(1, Request { cmd: SiteCommand::OpenTab {
            tab_id: 1, url: "about:blank".into(), viewport: VIEW, dpi: 1., dark: false, network_tools_open: false,
        }, sync: false });
        events.try_iter().for_each(drop);
        (worker, events, fonts)
    }

    fn checked_scene(tab: &TabState, fonts: &ShaperCatalog, previous: &wt::Scene, frame: &CommittedFrame, name: &str) -> wt::Scene {
        use makepad_web_paint::{build_display_list, flatten_scene, rasterize_display_list, rasterize_scene,
            SceneIndex, SceneOverrides, SceneSpatial};
        assert!(frame.scene_required && frame.display_list.items.is_empty() && tab.session.display_list().is_none(), "{name}");
        assert_eq!(tab.session.host.page.work.display_lists_rebuilt, 0, "{name}");
        let commit = frame.scene.as_ref().expect("a scene change");
        let scene = previous.apply(1, &commit.delta, &wt::SceneLimits::DEFAULT).unwrap();
        let stats = tab.scene.last_emit;
        assert_eq!(stats.kept_clean + stats.kept_equal + stats.rebuilt, stats.blocks, "{name}");
        assert!(tab.scene.emitter.scene().is_some_and(|paint| **paint == scene), "{name}");
        let index = SceneIndex::new(&scene);
        let live = SceneOverrides::default();
        let spatial = SceneSpatial::new(&scene, &index, &live);
        let actual = rasterize_scene(&spatial, fonts, &Default::default());
        let show = spatial.visible_blocks(frame.clip_rect);
        let visible = flatten_scene(&spatial, fonts, Some(&show));
        let culled = rasterize_display_list(&visible, &Default::default());
        let list = build_display_list(tab.session.paint_tree(), VIEW);
        let reference = rasterize_display_list(&list, &Default::default());
        assert_eq!(actual.rgba.iter().zip(&reference.rgba).filter(|(a, b)| a != b).count(), 0, "{name}");
        assert_eq!((actual.width, actual.height), (reference.width, reference.height));
        assert!(actual.rgba == reference.rgba && culled.rgba == reference.rgba, "pixels differ after {name}");
        scene
    }

    #[test]
    fn inserted_flex_row_samples_its_starting_opacity_without_a_second_walk() {
        let mut config = SiteTransportConfig::default();
        config.services.config.deterministic_clock = true;
        let (mut worker, events, fonts) = configured_scene_worker(config);
        let html = format!("<!doctype html><style>body{{margin:0}}div{{display:flex;height:24px;background:green}}\
            #new{{background:orange;transition:opacity .2s}}@starting-style{{#new{{opacity:0}}}}</style>\
            <section id=rows>{}</section>", "<div>original</div>".repeat(24));
        let load = wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html };
        let insert = wt::PageCommand::EvalJs { id: 1, source:
            "rows.insertAdjacentHTML('afterbegin','<div id=new>inserted</div>')".into() };
        let mut applied = wt::Scene::default();
        for (i, cmd) in [Some(load), Some(insert), None].into_iter().enumerate() {
            if let Some(cmd) = cmd {
                worker.command(1, Request { cmd: SiteCommand::Page { tab_id: 1, cmd }, sync: false });
            } else {
                let tab = worker.tabs.get_mut(&1).unwrap();
                let m = &mut worker.measurer;
                let events = tab.session.advance_time(Duration::from_millis(16), true, m);
                tab.publish(1, events, false, &mut *m.fonts(), &worker.shared);
            }
            let frame = events.try_iter().find_map(|packet| match packet.event {
                Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                _ => None,
            }).unwrap_or_else(|| panic!("no frame at step {i}"));
            let tab = &worker.tabs[&1];
            applied = checked_scene(tab, &fonts, &applied, &frame, &format!("new row step {i}"));
            let commit = frame.scene.as_ref().unwrap();
            let stats = tab.scene.last_emit;
            if i == 1 {
                assert!(applied.property_tree.effects.iter().any(|e| e.value.opacity == 0.));
            } else if i == 2 {
                assert_eq!((stats.stacking_ops, stats.paint_ops, stats.rebuilt), (0, 0, 0));
                assert!(matches!(&commit.delta, SceneDelta::PropertiesOnly { effect_updates, .. }
                    if effect_updates.len() == 1 && effect_updates[0].1.opacity > 0. && effect_updates[0].1.opacity < 1.));
            }
        }
    }

    #[test]
    fn fractional_absolute_motion_updates_the_scenes_bounds_and_respects_wheel_regions() {
        for handler in ["", "onwheel='event.preventDefault()'"] {
            let (mut worker, events, fonts) = scene_worker();
            let html = format!("<!doctype html><style>body{{margin:0}}#track{{position:relative;width:180px;height:7px;left:8.25px}}\
                #bar{{position:absolute;left:0;bottom:0;width:100%;height:100%;background:red;transform:scaleX(.25);transform-origin:0 0}}\
                #bar.a{{left:10.3px}}#bar.b{{left:51.49px}}#bar.c{{left:150px}}</style>\
                <div id=track><div id=bar {handler}></div></div>{}", "<section>other ink</section>".repeat(24));
            let mut applied = wt::Scene::default();
            let load = wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html };
            let moves = ["a", "b", "c"].map(|class| wt::PageCommand::EvalJs {
                id: 1, source: format!("bar.className='{class}'"),
            });
            for (i, cmd) in std::iter::once(load).chain(moves).enumerate() {
                worker.command(1, Request { cmd: SiteCommand::Page { tab_id: 1, cmd }, sync: false });
                let frame = events.try_iter().find_map(|packet| match packet.event {
                    Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                    _ => None,
                }).expect("a moved overlay");
                let tab = &worker.tabs[&1];
                let scene = checked_scene(tab, &fonts, &applied, &frame, &format!("move {i} {handler}"));
                let stats = tab.scene.last_emit;
                if matches!(i, 1 | 2) && handler.is_empty() {
                    assert_eq!((stats.stacking_ops, stats.paint_ops, stats.rebuilt), (0, 1, 1), "{i}");
                } else {
                    assert!(stats.stacking_ops > 0, "load, wheel or overflow at step {i} {handler}");
                    if i != 0 && !handler.is_empty() { assert_ne!(applied.wheel_regions, scene.wheel_regions); }
                }
                applied = scene;
            }
        }
    }

    #[test]
    fn a_pulsing_dot_repaints_nothing_while_it_grows_and_fades() {
        let mut config = SiteTransportConfig::default();
        config.services.config.deterministic_clock = true;
        let (mut worker, events, fonts) = configured_scene_worker(config);
        let html = format!("<!doctype html><style>body{{margin:0}}#dot{{position:absolute;left:40px;top:30px}}\
            #dot::before{{content:'';display:block;position:absolute;width:40px;height:40px;background:blue;opacity:0;\
            transform:scale(0);animation:pulse 3s linear infinite}}\
            @keyframes pulse{{0%{{transform:scale(0);opacity:0}}50%{{transform:scale(.1);opacity:.3}}\
            75%{{transform:scale(.5);opacity:.5}}100%{{transform:scale(1);opacity:0}}}}</style>\
            <a id=dot></a>{}", "<section>other ink</section>".repeat(24));
        let load = wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html };
        worker.command(1, Request { cmd: SiteCommand::Page { tab_id: 1, cmd: load }, sync: false });
        let (mut applied, mut cheap) = (wt::Scene::default(), 0);
        for i in 0..40 {
            if i > 0 {
                let tab = worker.tabs.get_mut(&1).unwrap();
                let m = &mut worker.measurer;
                let events = tab.session.advance_time(Duration::from_millis(100), true, m);
                tab.publish(1, events, false, &mut *m.fonts(), &worker.shared);
            }
            let frame = events.try_iter().find_map(|packet| match packet.event {
                Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                _ => None,
            });
            let Some(frame) = frame.filter(|f| f.scene.is_some()) else { continue };
            let tab = &worker.tabs[&1];
            applied = checked_scene(tab, &fonts, &applied, &frame, &format!("pulse step {i}"));
            let stats = tab.scene.last_emit;
            if i > 1 && (stats.stacking_ops, stats.paint_ops, stats.rebuilt) == (0, 0, 0) { cheap += 1; }
        }
        // The dot leaves and reaches its singular scale once a cycle.
        assert!(cheap >= 34, "{cheap} of 38 samples painted nothing");
    }

    #[test]
    fn spinning_layers_refold_overflow_without_repainting_unrelated_ink() {
        use makepad_web_paint::{build_display_list, rasterize_display_list, rasterize_scene, SceneIndex, SceneOverrides, SceneSpatial};
        for (extra, handler) in [("", ""), ("overflow:hidden", ""), ("", "onwheel='event.preventDefault()'")] {
            let (mut worker, events, fonts) = scene_worker();
            let html = format!("<!doctype html><style>body{{margin:0}}#clip{{position:relative;overflow:hidden;width:240px;height:120px}}\
                #holder{{position:absolute;left:100px;top:60px;width:40px;height:0}}\
                #outer,#inner{{width:40px;height:40px;transform:rotate(1deg)}}\
                #outer{{position:absolute;top:-20px;{extra}}}#inner{{background:orange}}</style>\
                <div id=clip><div style='height:100%'></div><div id=holder><div id=outer {handler}><div id=inner></div></div></div></div>");
            let mut applied = wt::Scene::default();
            let mut overflow = Vec::new();
            for cmd in [
                wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html },
                wt::PageCommand::EvalJs { id: 1, source: "outer.style.transform='rotate(23deg)';inner.style.transform='rotate(37deg)'".into() },
            ] {
                worker.command(1, Request { cmd: SiteCommand::Page { tab_id: 1, cmd }, sync: false });
                let frame = events.try_iter().find_map(|packet| match packet.event {
                    Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                    _ => None,
                }).expect("a paint change");
                let tab = &worker.tabs[&1];
                assert_eq!(tab.session.host.page.work.display_lists_rebuilt, 0);
                let commit = frame.scene.unwrap();
                let scene = applied.apply(1, &commit.delta, &wt::SceneLimits::DEFAULT).unwrap();
                let tree = tab.session.paint_tree();
                let next: Vec<_> = tree.nodes.iter().map(|n| n.overflow_rect).collect();
                if !overflow.is_empty() {
                    assert_ne!(overflow, next, "{extra} {handler}");
                    let stats = tab.scene.last_emit;
                    if extra.is_empty() && handler.is_empty() {
                        assert_eq!((stats.stacking_ops, stats.paint_ops, stats.rebuilt), (0, 0, 0));
                        assert!(matches!(&commit.delta, SceneDelta::PropertiesOnly { transform_updates, .. } if transform_updates.len() == 2));
                    } else if !handler.is_empty() {
                        assert_ne!(applied.wheel_regions, scene.wheel_regions);
                    } else {
                        assert_ne!(applied.property_tree.scrolls, scene.property_tree.scrolls);
                    }
                }
                let index = SceneIndex::new(&scene);
                let live = SceneOverrides::default();
                let actual = rasterize_scene(&SceneSpatial::new(&scene, &index, &live), &fonts, &Default::default());
                let expected = rasterize_display_list(&build_display_list(tree, VIEW), &Default::default());
                assert!(actual.rgba == expected.rgba, "pixels after {extra} {handler}");
                (overflow, applied) = (next, scene);
            }
        }
    }

    #[test]
    fn fades_and_root_scrollbars_do_not_repaint_a_nested_scroller() {
        use makepad_web_paint::{build_display_list, flatten_scene_with_blocks, rasterize_display_list,
            refresh_scene_visibility, SceneIndex, SceneOverrides, SceneRefresh, SceneSpatial};
        let (mut worker, events, fonts) = scene_worker();
        let html = "<!doctype html><style>html{scrollbar-color:red blue;scrollbar-width:thin}body{margin:0}\
            #fade{opacity:.25;background:red;height:30px}#inner{height:60px;overflow:auto;scrollbar-color:green blue;\
            background:linear-gradient(blue,red) local}</style><div id=fade></div><div id=inner>\
            <div style='height:300px'>scroll</div></div><div style='height:800px;background:#abc'></div>";
        let mut applied = wt::Scene::default();
        let mut list = wt::DisplayList::default();
        let mut ranges = Vec::new();
        for (i, script) in ["", "fade.style.opacity='.6'", "scrollTo(0,20)", "inner.scrollTop=70",
            "scrollTo(0,40)", "scrollTo(0,20);fade.style.borderRadius='8px'"].into_iter().enumerate()
        {
            let cmd = if script.is_empty() {
                wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: html.into() }
            } else {
                wt::PageCommand::EvalJs { id: 1, source: script.into() }
            };
            worker.command(1, Request { cmd: SiteCommand::Page { tab_id: 1, cmd }, sync: false });
            let frame = events.try_iter().find_map(|packet| match packet.event {
                Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                _ => None,
            }).unwrap_or_else(|| panic!("no frame after {script}"));
            let tab = &worker.tabs[&1];
            assert!(frame.scene_required && frame.display_list.items.is_empty() && tab.session.display_list().is_none());
            assert_eq!(tab.session.host.page.work.display_lists_rebuilt, 0);
            let commit = frame.scene.as_deref().expect("a paint change");
            let scene = applied.apply(1, &commit.delta, &wt::SceneLimits::DEFAULT).unwrap();
            assert!(tab.scene.emitter.scene().is_some_and(|paint| **paint == scene));
            let stats = tab.scene.last_emit;
            let index = SceneIndex::new(&scene);
            let live = SceneOverrides::default();
            let spatial = SceneSpatial::new(&scene, &index, &live);
            let show: Vec<_> = (0..scene.blocks.len()).collect();
            let mut fresh = Vec::new();
            let full = flatten_scene_with_blocks(&spatial, &fonts, show.iter().copied(), |at, items| fresh.push((items.start, at)));
            if matches!(i, 1 | 2 | 4) {
                assert_eq!((stats.stacking_ops, stats.paint_ops, stats.rebuilt), (0, 0, 0), "{script}");
                let mut opacity = Vec::new();
                let result = refresh_scene_visibility(&spatial, &fonts, &show, &applied.blocks, &mut ranges, &mut list, &mut opacity);
                assert_eq!(result, if i == 1 { SceneRefresh::Opacity } else { SceneRefresh::Updated });
                if i == 1 { assert_eq!(opacity.len(), 1); }
                assert_eq!((&list, &ranges), (&full, &fresh));
            }
            if matches!(i, 2 | 4) {
                let port = scene.paint_coverage.iter().find(|port| port.key.scroll_node == 0).unwrap();
                assert!(port.covered.y == 0. && port.covered.height > VIEW.height, "the compositor can scroll the page by itself");
            }
            if i == 3 { assert!(stats.paint_ops > 1, "the inner thumb and local background must move"); }
            let reference = rasterize_display_list(&build_display_list(tab.session.paint_tree(), VIEW), &Default::default());
            assert!(rasterize_display_list(&full, &Default::default()).rgba == reference.rgba, "pixels after {script}");
            (list, ranges, applied) = (full, fresh, scene);
        }
    }

    #[test]
    fn an_initially_hidden_tip_enters_and_leaves_the_scene_with_its_anchor() {
        use makepad_web_paint::{build_display_list, rasterize_display_list, rasterize_scene, SceneIndex, SceneOverrides, SceneSpatial};
        let (mut worker, events, fonts) = scene_worker();
        let html = "<!doctype html><style>body{margin:0}#scroller{overflow:hidden;width:100px;height:100px}\
            #anchor{anchor-name:--a;width:50px;height:50px;margin:200px 0}#tip{position:absolute;\
            position-anchor:--a;position-area:right;width:40px;height:40px;background:red}</style>\
            <div id=scroller><div id=anchor></div></div><div id=tip></div>";
        let mut applied = wt::Scene::default();
        for at in [None, Some(200), Some(0)] {
            let cmd = match at {
                None => wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: html.into() },
                Some(y) => wt::PageCommand::EvalJs { id: 1, source: format!("scroller.scrollTop={y}") },
            };
            worker.command(1, Request { cmd: SiteCommand::Page { tab_id: 1, cmd }, sync: false });
            let frame = events.try_iter().find_map(|packet| match packet.event {
                Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                _ => None,
            }).expect("a paint change");
            let tab = &worker.tabs[&1];
            assert_eq!(tab.session.host.page.work.display_lists_rebuilt, 0);
            let scene = applied.apply(1, &frame.scene.unwrap().delta, &wt::SceneLimits::DEFAULT).unwrap();
            let index = SceneIndex::new(&scene);
            let live = SceneOverrides::default();
            let spatial = SceneSpatial::new(&scene, &index, &live);
            let actual = rasterize_scene(&spatial, &fonts, &Default::default());
            let expected = rasterize_display_list(&build_display_list(tab.session.paint_tree(), VIEW), &Default::default());
            assert_eq!(actual.rgba.chunks_exact(4).any(|p| p == [255, 0, 0, 255]), at == Some(200));
            assert!(actual.rgba == expected.rgba, "pixels at {at:?}");
            applied = scene;
        }
    }

    #[test]
    fn a_scene_and_its_resync_wait_for_raf_and_resize_observers() {
        let (mut worker, events, _) = scene_worker();
        let mut turn = |cmd| {
            worker.command(1, Request { cmd, sync: false });
            events.try_iter().filter_map(|packet| match packet.event {
                Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                _ => None,
            }).collect::<Vec<_>>()
        };
        let page = |cmd| SiteCommand::Page { tab_id: 1, cmd };
        let first = turn(page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(),
            html: "<body style='margin:0'><div id=a style='height:300px;background:red'></div>".into() }));
        assert_eq!(first.len(), 1);
        assert!(whole(&first[0]));
        let waiting = turn(page(wt::PageCommand::EvalJs { id: 1, source: "
            const resize = new ResizeObserver(() => a.style.height = '700px');
            resize.observe(a);
            a.style.height = '500px';
            requestAnimationFrame(() => a.style.height = '600px');".into() }));
        assert!(waiting.is_empty(), "the intermediate geometry must wait for paint");
        assert!(turn(SiteCommand::RequestFullScene { tab_id: 1 }).is_empty(), "a resync waits too");
        let ready = turn(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 1 });
        assert_eq!(ready.len(), 1);
        assert!(whole(&ready[0]));
        assert_eq!(ready[0].content_size.height, 700.);
        assert_eq!(worker.tabs[&1].session.host.page.work.display_lists_rebuilt, 0);
    }

    fn scrolled_flex_page(side: &str, check_splice: bool) {
        let (mut worker, events, fonts) = scene_worker();
        let rows: String = (0..64).map(|i| format!("<div id=r{i}><i></i><b>row {i}</b></div>")).collect();
        let body = if check_splice { format!("<section><article id=rows>{rows}</article></section>") }
            else { format!("<section id=rows>{rows}</section>") };
        let html = format!("<!doctype html><style>body{{margin:0}}main,div{{display:flex}}section,b{{flex:1;min-width:0}}\
            div{{gap:6px;height:24px}}i{{width:16px;background:blue}}b{{background:#ccc}}#r12{{opacity:.25}}\
            aside{{width:24px;background:lime;{side}}}</style><main>{body}<aside></aside></main>");
        let mut applied = wt::Scene::default();
        let mut step = |name: &str, cmd| {
            worker.command(1, Request { cmd, sync: false });
            let frame = events.try_iter().find_map(|packet| match packet.event {
                Packet::Native(SiteEvent::Frame(frame)) => Some(frame),
                _ => None,
            }).unwrap_or_else(|| panic!("no frame after {name}"));
            let tab = &worker.tabs[&1];
            applied = checked_scene(tab, &fonts, &applied, &frame, name);
            (frame, tab.scene.last_emit)
        };
        let page = |cmd| SiteCommand::Page { tab_id: 1, cmd };
        let script = |source: &str| page(wt::PageCommand::EvalJs { id: 1, source: source.into() });
        let (first, full) = step("load", page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html }));
        assert!(whole(&first) && full.paint_ops > 0 && full.blocks > 1 && full.rebuilt == full.blocks);
        let scroll = |seq, scroll_epoch, y| SiteCommand::SyncScrolls(wt::SyncScrolls {
            placement_id: 1, nav_epoch: first.nav_epoch, doc_incarnation: first.doc_incarnation, scroll_seq: seq, scroll_epoch,
            updates: vec![wt::ScrollSync { key: wt::ScrollKey { placement_id: 1, scroll_node: 0 }, offset: wt::Point::new(0., y), seq }],
        });
        let check_refresh = |(frame, stats): (CommittedFrame, makepad_web_paint::EmitStats)| {
            assert!(matches!(frame.scene.unwrap().delta, SceneDelta::PropertiesOnly { .. }));
            assert_eq!((stats.paint_ops, stats.kept_clean), (0, stats.blocks));
        };
        check_refresh(step("scroll", scroll(1, first.scene.as_ref().unwrap().scroll_epoch, 240.)));
        check_refresh(step("fade", script("r12.style.opacity='.45'")));
        check_refresh(step("hidden", script("r12.style.opacity='0'")));
        let (_, recolored) = step("edit while hidden", script("r12.querySelector('i').style.backgroundColor='purple'"));
        assert!(recolored.rebuilt > 0);
        check_refresh(step("visible again", script("r12.style.opacity='.35'")));
        let (insert, inserted) = step("insert", script("rows.insertAdjacentHTML('afterbegin','<div><i></i><b>new</b></div>')"));
        let commit = insert.scene.as_ref().unwrap();
        assert!(matches!(commit.delta, SceneDelta::PatchBlocks { .. }));
        assert!(insert.content_size.height > first.content_size.height && inserted.rebuilt > 0);
        if check_splice {
            assert!(inserted.repositioned > 0 && inserted.paint_ops < inserted.stacking_ops, "{inserted:?}");
            assert!(inserted.replayed > 0, "{inserted:?}");
        }
        check_refresh(step("continued fade", script("r12.style.opacity='.75'")));
        // A front insertion can move the anchor and advance the scroll epoch.
        let target = insert.scroll_offset.y + 48.;
        let later = step("later scroll", scroll(2, commit.scroll_epoch, target));
        assert_eq!(later.0.scroll_offset.y, target);
        check_refresh(later);
        let (append, appended) = step("append", script("rows.insertAdjacentHTML('beforeend','<div id=tail><i></i><b>last</b></div>')"));
        assert!(append.content_size.height > insert.content_size.height);
        let (remove, removed) = step("remove", script("tail.remove()"));
        assert_eq!(remove.content_size, insert.content_size);
        if check_splice {
            for stats in [appended, removed] {
                assert!(stats.kept_clean > 0 && stats.paint_ops < stats.stacking_ops, "{stats:?}");
                assert!(stats.replayed > 0, "{stats:?}");
            }
        }
        let (colored, color) = step("offscreen style", script("r63.querySelector('b').style.backgroundColor='red'"));
        assert!(color.rebuilt > 0 && color.kept_clean > 0 && color.paint_ops < full.paint_ops, "{color:?}");
        let bottom = colored.content_size.height - colored.viewport.height;
        let revealed = step("reveal", scroll(3, colored.scene.as_ref().unwrap().scroll_epoch, bottom));
        assert_eq!(revealed.0.scroll_offset.y, bottom);
        check_refresh(revealed);
    }

    #[test]
    fn first_frame_uses_the_scene_then_selection_falls_back_and_clearing_it_restarts() {
        scene_selection(false);
    }

    #[test]
    fn serialized_placement_can_switch_paint_modes_and_recover_a_missing_scene() {
        scene_selection(true);
    }

    fn scene_selection(serialized: bool) {
        let fonts = Fonts(ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("")), FallbackOrder::BundledFirst));
        let site = Site::placement(Box::new(fonts), serialized, true);
        assert!(site.transport.starts_scenes());
        let first = site.frame(|f| f.content_size.height > 1000.);
        assert!(whole(&first) && first.scene_required && first.display_list.items.is_empty());
        site.page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: "<div id=a>selectable</div>".into() });
        let text = site.frame(|f| f.nav_epoch > first.nav_epoch);
        assert!(whole(&text) && text.scene_required && text.display_list.items.is_empty());
        let select = "const r=document.createRange(); r.selectNodeContents(document.getElementById('a')); getSelection().addRange(r)";
        site.page(wt::PageCommand::EvalJs { id: 1, source: select.into() });
        let selection = site.frame(|f| f.frame_rev > text.frame_rev);
        assert!(!selection.scene_required && selection.scene.is_none() && !selection.display_list.items.is_empty());
        site.page(wt::PageCommand::EvalJs { id: 2, source: "getSelection().removeAllRanges()".into() });
        let clear = site.frame(|f| f.frame_rev > selection.frame_rev);
        assert!(whole(&clear) && clear.scene_required && clear.display_list.items.is_empty());
        if serialized {
            let last = clear.scene.as_ref().unwrap().new_scene_rev;
            let missing = CommittedFrame { frame_rev: u64::MAX, ..clear };
            let event = crate::site_wire::codec::encode_event(&SiteEvent::Frame(missing)).unwrap();
            site.transport.shared.events.send(EventPacket { event: Packet::Bytes(event), scene: None }).unwrap();
            let refused = site.frame(|f| f.frame_rev == u64::MAX);
            assert!(refused.scene_required && refused.scene.is_none());
            assert_eq!(site.transport.refused_scenes(), 1);
            let repaired = site.frame(whole);
            assert!(repaired.scene_required && repaired.scene.unwrap().new_scene_rev > last);
        }
    }

    #[test]
    fn a_scroll_handler_moving_a_locked_axis_supersedes_stale_scene_offsets() {
        let site = Site::with_scenes(false);
        site.page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html:
            "<!doctype html><body style='margin:0;width:800px;height:900px;overflow-x:hidden'>\
            <script>addEventListener('scroll', () => scrollTo(25,scrollY), {once:true})</script>".into() });
        let list = site.frame(|f| f.content_size.width == 800.);
        assert_eq!(list.display_list.content_size.width, VIEW.width);
        site.send(SiteCommand::RequestFullScene { tab_id: 1 });
        let first = site.frame(whole);
        site.sync(&first, 0, 1, &[(0, 40.)]);
        let own = site.frame(|f| f.ack_scroll_seq == 1);
        assert_eq!(own.scroll_offset, wt::Point::new(25., 40.));
        assert_eq!(own.scene.as_ref().unwrap().scroll_epoch, 1);
        site.sync(&first, 0, 2, &[(0, 60.)]);
        assert_eq!(site.frame(|f| f.ack_scroll_seq == 2).scroll_offset, own.scroll_offset);
        site.send(SiteCommand::SyncScroll { tab_id: 1, nav_epoch: first.nav_epoch, doc_incarnation: first.doc_incarnation, scroll_seq: 3, x: 45., y: 40. });
        let reveal = site.frame(|f| f.ack_scroll_seq == 3);
        assert_eq!(reveal.scroll_offset, wt::Point::new(45., 40.));
        assert_eq!(reveal.scene.as_ref().unwrap().scroll_epoch, 2);
    }

    #[test]
    fn a_tab_asked_for_scenes_sends_them_with_its_frames_and_takes_the_compositors_scrolls() {
        let site = Site::with_scenes(true);
        let plain = site.frame(|f| f.content_size.height > 1000.);
        assert!(plain.scene.is_none(), "no scene until one is asked for");

        site.send(SiteCommand::RequestFullScene { tab_id: 1 });
        let first = site.frame(|f| f.scene.is_some());
        assert!(first.display_list.items.is_empty(), "the scene is the paint on the byte lane too");
        let commit = first.scene.clone().unwrap();
        let SceneDelta::Full(scene) = &commit.delta else { panic!("a first scene is whole") };
        assert_eq!((commit.placement_id, commit.surface_id, commit.nav_epoch, commit.doc_incarnation),
            (1, wt::SurfaceId(1), first.nav_epoch, first.doc_incarnation));
        assert_eq!((commit.base_scene_rev, commit.new_scene_rev, commit.scroll_epoch), (0, 1, 0));
        assert_eq!(commit.resource_rev, 1 + site.resources.get());
        let nodes = &scene.property_tree.scrolls;
        assert!(nodes.iter().any(|n| n.key.scroll_node == 0 && n.state.max.y == first.content_size.height - VIEW.height));
        let inner = nodes.iter().find(|n| n.key.scroll_node != 0).expect("the inner scroll container").key.scroll_node;
        assert!(scene.wheel_regions.iter().any(|r| r.handling == WheelHandling::Cancelable && r.rect == wt::Rect::new(0., 0., 240., 10.)),
            "the listener's box is a region: {:?}", scene.wheel_regions);

        // A frame that changes nothing a scene reads carries none.
        site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 1 });
        assert!(site.frame(|f| f.cycle_id == 1).scene.is_none());

        // The compositor's scrolls land where it sent them, and are not the document's own.
        site.sync(&first, 0, 1, &[(0, 40.), (inner, 25.)]);
        let scrolled = site.frame(|f| f.ack_scroll_seq == 1);
        let commit = scrolled.scene.clone().unwrap();
        assert_eq!(scrolled.scroll_offset.y, 40.);
        assert_eq!((commit.base_scene_rev, commit.new_scene_rev, commit.ack_scroll_seq, commit.scroll_epoch), (1, 2, 1, 0));
        assert_eq!(scrolls(&commit), [(0, 40.), (inner, 25.)]);
        // Past its range a container stops at the edge, still where the compositor sent it.
        site.sync(&first, 0, 2, &[(inner, 1e6)]);
        let commit = site.frame(|f| f.ack_scroll_seq == 2).scene.unwrap();
        assert_eq!((scrolls(&commit), commit.scroll_epoch), (vec![(inner, 240.)], 0));

        // The document scrolls itself: offsets predicted before that are dropped, their
        // sequence still taken; so are offsets for another document.
        site.page(wt::PageCommand::EvalJs { id: 1, source: "scrollTo(0, 90)".into() });
        let own = site.frame(|f| f.scroll_offset.y == 90.);
        assert_eq!(own.scene.as_ref().unwrap().scroll_epoch, 1);
        site.sync(&first, 0, 3, &[(0, 10.)]);
        let stale = site.frame(|f| f.ack_scroll_seq == 3);
        assert!(stale.scroll_offset.y == 90. && stale.scene.is_none());
        site.sync(&CommittedFrame { doc_incarnation: first.doc_incarnation + 1, ..first.clone() }, 1, 4, &[(0, 10.)]);
        assert_eq!(site.frame(|f| f.ack_scroll_seq == 4).scroll_offset.y, 90.);
        site.sync(&first, 1, 5, &[(0, 20.)]);
        let synced = site.frame(|f| f.ack_scroll_seq == 5);
        let commit = synced.scene.clone().unwrap();
        assert_eq!((synced.scroll_offset.y, scrolls(&commit), commit.scroll_epoch), (20., vec![(0, 20.)], 1));

        // Asked again, the tab starts over with a whole scene; so does a new document.
        site.send(SiteCommand::RequestFullScene { tab_id: 1 });
        let again = site.frame(whole).scene.unwrap();
        assert!(again.base_scene_rev == 0 && again.new_scene_rev > commit.new_scene_rev && again.scroll_epoch == 1);
        site.page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(), html: "<p style='height:900px'>next</p>".into() });
        let next = site.frame(|f| f.nav_epoch != first.nav_epoch && f.scene.is_some());
        let commit = next.scene.clone().unwrap();
        assert!(whole(&next) && commit.new_scene_rev > again.new_scene_rev && commit.scroll_epoch == 0);
        assert_eq!((commit.nav_epoch, commit.doc_incarnation), (next.nav_epoch, next.doc_incarnation));
        assert_eq!(site.transport.refused_scenes(), 0);
    }

    #[test]
    fn a_refused_scene_frame_costs_the_frame_its_scene_and_asks_for_a_whole_one() {
        let site = Site::with_scenes(true);
        site.send(SiteCommand::RequestFullScene { tab_id: 1 });
        let first = site.frame(|f| f.scene.is_some()).scene.unwrap();
        // Sound event frames with garbage where their scenes should be: each arrives bare,
        // and the two are answered by one request.
        let event = crate::site_wire::codec::encode_event(&SiteEvent::Frame(CommittedFrame { tab_id: 1, frame_rev: u64::MAX, ..Default::default() })).unwrap();
        let garbage = || site.transport.shared.events.send(EventPacket { event: Packet::Bytes(event.clone()), scene: Some(vec![0x53, 7, 13, 0, 1, 2, 3]) }).unwrap();
        garbage();
        garbage();
        for _ in 0..2 { assert!(site.frame(|f| f.frame_rev == u64::MAX).scene.is_none()); }
        assert_eq!(site.transport.refused_scenes(), 2);
        let again = site.frame(whole).scene.unwrap();
        assert!(again.new_scene_rev > first.new_scene_rev);
        site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 1 });
        assert!(site.frame(|f| whole(f) || f.cycle_id == 1).scene.is_none(), "one whole scene for the two refusals");
        // A scene arrived sound since: the next refusal asks again.
        garbage();
        assert!(site.frame(|f| f.frame_rev == u64::MAX).scene.is_none());
        assert!(site.frame(whole).scene.unwrap().new_scene_rev > again.new_scene_rev && site.transport.is_alive());
    }

    #[test]
    fn a_measurer_without_a_catalog_publishes_no_scene() {
        let site = Site::placement(Box::new(wt::FixedTextMeasurer), false, true);
        assert!(!site.transport.starts_scenes());
        let frame = site.frame(|f| f.content_size.height > 1000.);
        assert!(!frame.scene_required && frame.scene.is_none() && !frame.display_list.items.is_empty());
        site.send(SiteCommand::RequestFullScene { tab_id: 1 });
        site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 1 });
        assert!(site.frame(|f| f.cycle_id == 1).scene.is_none());
    }

    /// Fixed metrics, twice as wide once the faces a font service delivered are taken up.
    struct Late { delivered: Arc<AtomicBool>, wide: bool }

    impl wt::TextMeasurer for Late {
        fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics { wt::FixedTextMeasurer.font_metrics(font) }
        fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
            wt::FixedTextMeasurer.measure_width(font, text) * if self.wide { 2. } else { 1. }
        }
    }

    impl SiteTextMeasurerOps for Late {
        fn put_web_font(&mut self, _: String, _: u16, _: bool, _: Arc<[u8]>) {}
        fn clear_web_fonts(&mut self) {}
        fn take_delivered_faces(&mut self) -> bool {
            let arrived = !self.wide && self.delivered.load(Ordering::Acquire);
            self.wide |= arrived;
            arrived
        }
    }

    #[test]
    fn faces_a_font_service_delivers_lay_the_text_out_again_at_the_next_wake() {
        let delivered = Arc::new(AtomicBool::new(false));
        let site = Site::open(Box::new(Late { delivered: delivered.clone(), wide: false }), false);
        site.page(wt::PageCommand::LoadHtml { base_url: "https://a.test/".into(),
            html: "<body style='margin:0;white-space:nowrap'>0123456789012345678901234567890123456789\
                <script>setInterval(function(){}, 5)</script></body>".into() });
        let narrow = site.frame(|f| f.content_size.width > VIEW.width).content_size.width;
        // No command says so: the page's own next turn finds the faces.
        delivered.store(true, Ordering::Release);
        let wide = site.frame(|f| f.content_size.width > narrow).content_size.width;
        assert!((wide - narrow * 2.).abs() <= 1., "{narrow} px of text is {wide} px in the delivered faces");
    }

    #[test]
    fn a_scene_names_resources_by_the_batch_that_put_them() {
        use wt::{ExternalSurfaceId as Surface, SceneResource as R};
        let mut lane = SceneLane::new();
        let image = |handle| ResourceOp::PutImageRgba { handle: wt::ImageHandle(handle), width: 1, height: 1, rgba: vec![0; 4] };
        let canvas = || ResourceOp::PutCanvasRgba { handle: wt::CanvasHandle(7), width: 1, height: 1, rgba: vec![0; 4] };
        lane.took(&[image(1), canvas()]);
        assert_eq!((lane.resource_rev, lane.gens_rev, lane.dirty), (2, 2, true));
        // An image's content counts each time; a canvas is one surface however often it is drawn.
        lane.dirty = false;
        lane.took(&[canvas()]);
        assert_eq!((lane.resource_rev, lane.gens_rev, lane.dirty), (3, 2, false));
        lane.took(&[image(1)]);
        assert_eq!((lane.gens[&R::Image(wt::ImageHandle(1))], lane.gens[&R::Surface(Surface::Canvas(wt::CanvasHandle(7)))]), (4, 2));
        lane.took(&[ResourceOp::RemoveCanvas { handle: wt::CanvasHandle(7) }, ResourceOp::RemoveImage { handle: wt::ImageHandle(9) }]);
        assert_eq!((lane.resource_rev, lane.gens_rev, lane.gens.len()), (5, 5, 1));
        lane.took(&[ResourceOp::Clear]);
        assert!(lane.gens.is_empty() && lane.gens_rev == 6);
    }
}
