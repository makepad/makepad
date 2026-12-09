#![forbid(unsafe_code)]
//! [`PageSession`]: one page's life. It owns the document, the style engine,
//! the laid-out tree, the history and the fetch worker.
//!
//! A navigation sends a job and returns,
//! and [`PageSession::poll`] takes the answers. Every job carries the id of the
//! navigation that sent it; an answer with another id is dropped.
//!
//! Work after a change is as small as the change: `style` restyles, lays out
//! and paints; `layout` keeps the computed styles; `paint` (a scroll) only
//! builds the display list again.

pub(crate) mod navigation;
#[path = "session_cmd.rs"]
mod session_cmd;

use crate::fetch_worker::{FetchCompleted, FetchId, FetchJob, FetchWorkerHandle, NavId, ResourceKind};
use crate::history::{History, HistoryEntry};
use crate::js_host::WebHost;
use crate::page::{DocMeta, Page};
use crate::perf_observer_js::{self, NavDocMeta, ResourceNetSample};
use crate::scroll_fast::FrameChange;
use crate::scripts::ReadyState;
use crate::{PageStats, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_js::JsRuntime;
use makepad_web_dom::{Dom, Namespace, NodeId, PseudoState};
use makepad_web_layout::PaintableTree;
use makepad_web_net::{NetLimits, NetTransport, ReferrerPolicy, RequestMode, Url};
use makepad_web_types::{DisplayList, PageCommand, PageEvent, Point, Size, TextMeasurer};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};

pub(crate) type Events = Vec<RuntimeEvent>;

/// The longest a document's first frame waits for its style sheets.
const FIRST_PAINT_WAIT: Duration = Duration::from_millis(300);

pub(crate) fn page_event(events: &mut Events, event: PageEvent) {
    events.push(RuntimeEvent::Page(event));
}

pub(crate) fn console(events: &mut Events, message: String) {
    page_event(events, PageEvent::Console { level: 1, message });
}

pub(crate) fn about_blank() -> Url {
    Url::parse("about:blank").expect("about:blank parses")
}

/// A URL without its fragment, as text.
pub(crate) fn document_part(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// What the history does when the document asked for arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intent {
    Push,
    Replace,
    ReplaceDocument,
    Traverse(usize),
}

fn nav_type_for_intent(intent: Intent) -> &'static str {
    match intent {
        Intent::Traverse(_) => "back_forward",
        Intent::Replace => "reload",
        Intent::Push | Intent::ReplaceDocument => "navigate",
    }
}

/// Where the viewport goes once there is a layout to put it in. While a page
/// is loading it is applied after every layout, as content moves.
#[derive(Clone, Debug)]
pub(crate) enum Restore {
    Offset(Point),
    Fragment(String),
}

pub(crate) struct Pending {
    url: Url,
    intent: Intent,
    restore: Option<Restore>,
    referrer: Option<Url>,
    referrer_policy: ReferrerPolicy,
}

#[derive(Default)]
pub(crate) struct Dirty {
    /// A sheet arrived: the engine is built again.
    pub engine: bool,
    pub hints: bool,
    /// True when a full-document layout ran with approximate text measurement and must re-run
    /// with the real measurer at `flush_layout`.
    pub layout_approx_full: bool,
    pub style: bool,
    pub layout: bool,
    pub paint: bool,
    /// Elements whose attributes changed, restyled incrementally before the next layout.
    pub attr_nodes: Vec<NodeId>,
    /// Subset of `attr_nodes` whose mutated attribute or form state may feed `build_input` directly.
    pub attr_layout_input: Vec<NodeId>,
    /// Parent elements whose children or direct text changed, restyled & locally relaid out when bounded.
    pub tree_parents: Vec<NodeId>,
    /// Elements whose interactive pseudo-state (`:hover`, `:active`, `:focus`, `:focus-within`)
    /// changed while DOM/style/layout was already dirty, queued for incremental restyle.
    pub pseudo_nodes: Vec<NodeId>,
    /// Elements an incremental restyle left for a layout of their subtree alone.
    pub local_layout_roots: Vec<NodeId>,
    /// Local layout roots that were measured approximately during a forced sync JS layout,
    /// so `flush_layout` can re-splice just those with the real measurer instead of full layout.
    pub approx_roots: Vec<NodeId>,
    /// Next non-colliding `LayoutNodeId` for generated boxes (`>= PSEUDO_ID_BASE`) created during local splices.
    pub next_pseudo_id: u32,
    /// Count of orphaned dead slots left in `paint_tree.nodes` by dynamic local splices (triggers full layout past cap).
    pub dead_paint_nodes: usize,
    /// Count of non-grid interactive vertical shifts since the last full layout (caps subpixel `f32` drift).
    pub vertical_shift_edits: u16,
    /// Detached DOM nodes whose generated-box entries in `WebHost::owners` will be pruned in one
    /// batch at the start of the next local relayout (or discarded on the next full layout).
    pub detached_owners: HashSet<NodeId>,
}

impl Dirty {
    /// True while the laid-out tree lags the DOM: a full layout or an incremental one is due.
    pub(crate) fn layout_pending(&self) -> bool {
        self.layout || !self.attr_nodes.is_empty() || !self.tree_parents.is_empty()
            || !self.pseudo_nodes.is_empty() || !self.local_layout_roots.is_empty()
    }

    /// True when any layout (whole-document or local splice) still holds approximate text metrics.
    pub(crate) fn has_layout_approx(&self) -> bool {
        self.layout_approx_full || !self.approx_roots.is_empty()
    }
}

pub struct PageSession {
    pub(crate) config: RuntimeConfig,
    pub(crate) worker: Rc<FetchWorkerHandle>,
    pub(crate) host: WebHost,
    pub(crate) js: Option<JsRuntime>,
    stress_gc: bool,
    local_storage: Arc<crate::OriginStorage>,
    session_storage: Arc<crate::OriginStorage>,
    pub(crate) in_after_turn: bool,
    pub(crate) history: History,
    visited: HashSet<String>,
    pub(crate) nav_id: NavId,
    pub(crate) pending: Option<Pending>,
    install_depth: usize,
    /// What the arriving document's response said; taken by `install`. Refreshes in a row.
    next_doc: Option<DocMeta>, pub(crate) next_nav_meta: Option<NavDocMeta>, pub(crate) refresh_hops: u8,
    pub(crate) popstate_after_load: bool,
    pub(crate) loading: bool,
    pub(crate) load_started: Instant,
    /// Subresources asked for and not yet answered, and asked for in all.
    pub(crate) outstanding: usize,
    pub(crate) requested: usize,
    /// Frame documents asked for: a budget of their own, so pictures never use it up.
    pub(crate) frame_requested: usize,
    /// The number of the shown document; zero before the first one.
    pub(crate) document: u64,
    documents: u64,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) restore: Option<Restore>,
    pub(crate) stats: PageStats,
    /// A document's first frame waits for the style sheets on their way, up to the deadline;
    /// the resource changes made meanwhile wait with it, so the page before stays whole.
    pub(crate) pending_stylesheets: usize, awaiting_first_paint: bool, first_paint_deadline: Option<Instant>,
    holding: bool, frame_held: bool, deferred_resources: Events,
    pub(crate) a11y: crate::a11y::A11yState,
    /// The network log and the frame samples DevTools reads.
    pub(crate) devtools: crate::devtools_perf::DevToolsSessionState,
    /// The shown document's site icon: its candidates and the load trying one.
    pub(crate) favicon: crate::favicon::FaviconState,
}

impl PageSession {
    pub fn new(viewport: Size, config: RuntimeConfig) -> Self {
        let worker = FetchWorkerHandle::spawn_socket(&config, NetLimits::default());
        Self::with_worker(viewport, config, worker)
    }

    pub fn with_transport<T: NetTransport + 'static>(
        viewport: Size,
        config: RuntimeConfig,
        transport: T,
    ) -> Self {
        let worker = FetchWorkerHandle::spawn_with_transport(transport, &config, NetLimits::default());
        Self::with_worker(viewport, config, worker)
    }

    fn with_worker(viewport: Size, config: RuntimeConfig, worker: FetchWorkerHandle) -> Self {
        let worker = Rc::new(worker);
        let local_storage = config.shared_storage.clone().unwrap_or_default();
        let session_storage = Arc::default();
        let mut host = WebHost::new(Page::blank(), viewport, config.clone(), worker.clone(), local_storage.clone(), Arc::clone(&session_storage));
        host.fonts = crate::fonts_js::DocumentFonts::for_document(&config);
        let js = host.install_realm(false);
        PageSession {
            host, js, local_storage, session_storage, stress_gc: false, in_after_turn: false,
            config,
            worker,
            history: History::default(),
            visited: HashSet::new(),
            nav_id: NavId(0),
            pending: None, install_depth: 0, popstate_after_load: false, next_doc: None, next_nav_meta: None, refresh_hops: 0,
            loading: false,
            load_started: Instant::now(),
            outstanding: 0,
            requested: 0, frame_requested: 0,
            document: 0,
            documents: 0,
            url: String::new(),
            title: String::new(),
            restore: None,
            stats: PageStats::default(),
            pending_stylesheets: 0, awaiting_first_paint: false, first_paint_deadline: None,
            holding: false, frame_held: false, deferred_resources: Vec::new(), a11y: Default::default(),
            devtools: Default::default(), favicon: Default::default(),
        }
    }

    /// Dispatch a `PageCommand` (`Navigate`, `LoadHtml`, `Reload`, `Back`, `Forward`,
    /// `Stop`, `Input`, `SetDarkMode`). Page script can request synchronous XHR.
    pub fn handle_command(
        &mut self,
        cmd: PageCommand,
        measurer: &mut dyn TextMeasurer,
    ) -> Vec<RuntimeEvent> {
        self.host.clock.refresh_anim();
        let mut events = Vec::new();
        match cmd {
            PageCommand::Navigate { url } => match Url::parse(&url) {
                Ok(parsed) => self.navigate(parsed, true, &mut events),
                Err(err) => {
                    self.leave(&mut events);
                    self.url = url.clone();
                    page_event(&mut events, PageEvent::UrlChanged(url.clone()));
                    self.show_error(about_blank(), &url, &err.to_string(), Intent::Push, &mut events);
                }
            },
            PageCommand::LoadHtml { base_url, html } => {
                self.leave(&mut events);
                let url = Url::parse(&base_url).unwrap_or_else(|_| about_blank());
                self.url = url.to_string();
                page_event(&mut events, PageEvent::UrlChanged(self.url.clone()));
                let html: Arc<str> = html.into();
                self.install(&html, url, Intent::Push, Some(html.clone()), None, &mut events);
            }
            PageCommand::Reload => self.reload(&mut events),
            PageCommand::Back => self.traverse(-1, &mut events),
            PageCommand::Forward => self.traverse(1, &mut events),
            PageCommand::Stop => self.stop(&mut events),
            PageCommand::Input(input) => self.handle_input(input, &mut events),
            PageCommand::EvalJs { id, source } => self.eval_command(id, &source, &mut events),
            PageCommand::SetMuted(muted) => self.set_muted(muted),
            cmd @ (PageCommand::MediaPermissionDecision { .. } | PageCommand::RevokeMediaCapture { .. }
                | PageCommand::MediaDevicesChanged) => self.handle_rtc_command(cmd, &mut events),
            PageCommand::SetDarkMode(dark) => {
                if dark != self.host.dark_mode {
                    self.host.dark_mode = dark;
                    crate::media_js::refresh_responsive_images(&mut self.host);
                    self.host.dirty.style = true;
                    self.notify_media(&mut events);
                }
            }
        }
        self.settle(measurer, &mut events);
        self.devtools_end_turn();
        events
    }

    /// Non-blocking drain of completed background fetches + incremental
    /// style/layout/paint flush if dirty. Call on `Event::Signal` / frame tick.
    pub fn poll(&mut self, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        self.tick(false, measurer)
    }

    pub fn has_active_animations(&self) -> bool { self.host.animations.has_active() }
    pub fn has_pending_raf(&self) -> bool {
        let now = self.host.clock.now();
        !self.host.pending_reads.is_empty() || self.host.intersection_pending
            || self.host.xhrs.wakeup(now).is_some_and(|d| d.is_zero())
            || self.host.abort_timeouts.iter().any(|t| crate::fetch_js::abort_due(t.due_ms, now))
            || self.host.smooth_scrolls.is_active() || !self.host.raf_queue.is_empty() || self.has_active_animations() || !self.host.animations.pending_events.is_empty()
            || self.host.media_playback.has_pending_work() || self.host.media_playback.has_active_playback()
            || self.subsystems_have_pending_work()
    }

    pub fn advance_time(&mut self, delta: Duration, run_raf: bool, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        self.host.clock.advance(delta);
        self.tick(run_raf, measurer)
    }

    pub fn next_wakeup(&self) -> Option<Duration> {
        if self.pending.is_none() && (!self.host.page.pending_script_errors.is_empty() || self.host.media.has_pending()) { return Some(Duration::ZERO); }
        if !self.host.pending_reads.is_empty() || self.host.intersection_pending { return Some(Duration::ZERO); }
        let now=self.host.clock.now();
        let abort=self.host.abort_timeouts.iter().map(|t|t.due_ms).min_by(f64::total_cmp)
            .map(|due| if crate::fetch_js::abort_due(due, now) { Duration::ZERO }
                else { Duration::from_secs_f64((due-now)/1000.) });
        let paint = self.first_paint_deadline.filter(|_| self.holding).map(|d| d.saturating_duration_since(Instant::now()));
        self.host.timers.next_wakeup(now).into_iter().chain(abort).chain(paint).chain(self.host.xhrs.wakeup(now)).chain(self.host.media_playback.next_wakeup())
            .chain(self.subsystems_next_wakeup()).min()
    }

    pub fn set_stress_gc(&mut self, on: bool) {
        self.stress_gc = on;
        if let Some(js) = &mut self.js { js.set_stress_gc(on); }
    }

    pub fn collect_garbage(&mut self) {
        if let Some(js) = &mut self.js { js.collect_garbage(Some(&mut self.host)); }
        self.host.last_noop_reap = None;
        self.host.reap_detached_dom();
    }

    pub fn js_heap_stats(&self) -> Option<makepad_js::HeapStats> { self.js.as_ref().map(JsRuntime::heap_stats) }

    /// Interrupts page JavaScript from another thread, including after navigation.
    pub fn abort_handle(&self) -> Arc<AtomicBool> { Arc::clone(&self.host.js_abort) }

    fn reset_realm(&mut self, page: Page) {
        self.cancel_module_loads();
        self.host.abort_websockets();
        self.host.revoke_document_blobs();
        self.host.media_playback.close_all(&mut self.host.events_out, &mut self.host.page.pictures.videos);
        crate::blob_js::cancel_file_readers(&mut self.host);
        self.reset_subsystems();
        self.host.firing_aborts.clear();
        self.host.abort_timeouts.clear();
        self.in_after_turn = false;
        if let Some(js) = &mut self.js { js.clear_microtasks(); }
        let mut host = WebHost::new(page, self.host.viewport, self.config.clone(), self.worker.clone(), self.local_storage.clone(), self.session_storage.clone());
        host.fonts = crate::fonts_js::DocumentFonts::for_document(&self.config);
        host.xhrs.navigation = Some(self.nav_id);
        (host.dpi, host.dark_mode, host.media_playback.tab_muted) = (self.host.dpi, self.host.dark_mode, self.host.media_playback.tab_muted);
        host.timezone = self.host.timezone.clone();
        host.js_abort = Arc::clone(&self.host.js_abort);
        self.js = host.install_realm(self.stress_gc);
        // The frame on screen stays readable, and comparable, until the new document's first.
        host.paint_cache.carry_frame_list(self.host.paint_cache.take_frame_list());
        host.sub.devtools = self.host.sub.devtools.carry_over(&self.host.engine);
        self.host = host;
    }

    pub fn tick(&mut self, run_raf: bool, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        self.turn(None, run_raf, measurer)
    }

    fn resource_net_sample(&self, done: &FetchCompleted) -> Option<ResourceNetSample> {
        let t = done.telemetry.as_ref()?;
        if !matches!(done.requested_url.scheme(), "http" | "https") || (done.result.is_err() && t.status.is_none()) {
            return None;
        }
        let initiator_type = match done.kind {
            ResourceKind::Stylesheet { .. } => "link",
            ResourceKind::Script { .. } | ResourceKind::Module { .. } => "script",
            ResourceKind::Image { .. } => "img",
            ResourceKind::JsFetch { .. } => "fetch",
            ResourceKind::Xhr { .. } => "xmlhttprequest",
            ResourceKind::Font { .. } => "css",
            ResourceKind::Media { .. } => "video",
            ResourceKind::FrameDoc { .. } => "iframe",
            ResourceKind::Document | ResourceKind::FrameScript { .. } | ResourceKind::FrameStylesheet { .. } => return None,
        };
        let (final_url, same_origin_chain) = match &done.result {
            Ok(crate::fetch_worker::DecodedPayload::Bytes { final_url, same_origin_chain, .. }) => (final_url.clone(), *same_origin_chain),
            _ => (done.requested_url.clone(), t.redirect_count == 0 && done.requested_url.origin() == self.host.page.origin),
        };
        Some(ResourceNetSample {
            initiator_type, requested_url: done.requested_url.clone(), final_url, same_origin_chain, headers: t.response_headers.clone(),
            status: t.status.unwrap_or(0), timing: t.timing, redirect_count: t.redirect_count, decoded_bytes: t.decoded_bytes,
            wall_elapsed_ms: t.finished.duration_since(t.started).as_secs_f64() * 1000.0,
        })
    }

    /// One turn: the answers that came, `first` ahead of them, then what is due and the frame.
    pub(crate) fn turn(&mut self, first: Option<FetchCompleted>, run_raf: bool, measurer: &mut dyn TextMeasurer) -> Events {
        self.host.clock.refresh_anim();
        let mut events = Vec::new();
        self.step_xhr_deadlines(&mut events);
        let mut next = first;
        while let Some(mut done) = next.take().or_else(|| self.worker.try_recv()) {
            let mut document_net = None;
            let mut resource = None;
            // The browser's own icon loads are no resource of the page's (no PerformanceResourceTiming).
            let favicon = matches!(done.kind, ResourceKind::Image { key } if key & crate::favicon::FAVICON_KEY_BIT != 0);
            if done.nav_id == self.nav_id && !favicon {
                if done.kind == ResourceKind::Document {
                    document_net = done.telemetry.as_ref().map(|t| {
                        let encoded = perf_observer_js::encoded_body_size(&t.response_headers, t.timing.transfer_bytes, t.decoded_bytes);
                        (t.timing, t.redirect_count, encoded)
                    });
                } else {
                    resource = self.resource_net_sample(&done);
                }
            }
            self.devtools_net_answered(&mut done);
            if let Some(sample) = resource { perf_observer_js::record_resource_from_net(&mut self.host, sample); }
            self.complete(done, document_net, &mut events);
        }
        self.poll_websockets(&mut events);
        self.step_abort_timeouts(&mut events);
        self.step_file_readers(&mut events);
        self.drain_media_events(&mut events);
        self.step_media(&mut events);
        self.step_subsystems(&mut events);
        let timed = self.host.sub.devtools.start_js();
        self.run_timers(&mut events);
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_timers_us);
        self.step_animations(&mut events);
        if run_raf {
            self.step_smooth_scrolls(&mut events);
            let timed = self.host.sub.devtools.start_js();
            self.run_raf(&mut events);
            self.host.sub.devtools.end_js(timed, |p| &mut p.js_raf_us);
        }
        let timed = self.host.sub.devtools.start_js();
        self.microtasks(&mut events);
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_microtasks_us);
        self.settle_with_raf(measurer, &mut events, run_raf);
        if self.run_idle_callback(&mut events) { self.settle_with_raf(measurer, &mut events, run_raf); }
        self.devtools_end_turn();
        events
    }

    /// Test helper: pumps background fetches until `is_loading() == false` or
    /// `timeout` expires, returning all accumulated events in order.
    pub fn poll_until_idle(
        &mut self,
        measurer: &mut dyn TextMeasurer,
        timeout: Duration,
    ) -> Vec<RuntimeEvent> {
        let deadline = Instant::now() + timeout;
        const MAX_VIRTUAL_FRAMES: usize = 120;
        let mut virtual_frames = 0;
        let mut events = self.poll(measurer);
        while self.loading {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let wake = self.has_pending_raf() || self.next_wakeup().is_some();
            if self.outstanding == 0 && self.pending.is_none() && virtual_frames < MAX_VIRTUAL_FRAMES && wake {
                events.extend(self.advance_time(Duration::from_millis(16), true, measurer));
                virtual_frames += 1;
                continue;
            }
            let wait = if wake { left.min(Duration::from_millis(25)) } else { left };
            if let Some(done) = self.worker.recv_timeout(wait) {
                events.extend(self.turn(Some(done), false, measurer));
            } else if wake {
                events.extend(self.poll(measurer));
            }
        }
        events
    }

    /// Loads `url` in the place of the current history entry, keeping where it
    /// is scrolled: for a page the host makes again, as a built-in page in new
    /// theme colours. A navigation still on its way keeps what it was going to
    /// do with the history.
    pub fn replace(&mut self, url: &str, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        match Url::parse(url) {
            Ok(url) => {
                let (intent, restore) = match &self.pending {
                    Some(pending) => (pending.intent, pending.restore.clone()),
                    None => (Intent::Replace, Some(Restore::Offset(self.host.paint_tree.viewport_scroll))),
                };
                self.fetch_document(url, intent, restore, &mut events);
            }
            Err(err) => console(&mut events, format!("{url}: {err}")),
        }
        self.settle(measurer, &mut events);
        events
    }

    /// Scrolls the viewport to `(x, y)`, kept inside the page: what a host's scroll bar asks for.
    pub fn scroll_viewport_to(&mut self, x: f32, y: f32, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        // The user's own scrolling wins over a position being restored.
        self.restore = None;
        if self.host.scroll_to_with_events(None, Point::new(x, y), false, false, false) {
            self.user_scrolled(None, &mut events);
        }
        self.settle(measurer, &mut events);
        events
    }

    /// Notifies the session whether a continuous scroll gesture (trackpad pan / inertia)
    /// is active. Ending a gesture flushes any deferred `:hover` update and any deferred
    /// `scrollend` events once at the resting scroll position.
    pub fn set_scroll_gesture_active(&mut self, active: bool, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        self.host.clock.refresh_anim();
        let mut events = Vec::new();
        if std::mem::replace(&mut self.host.input.scroll_gesture_active, active) && !active {
            self.end_scroll_gesture(&mut events);
        }
        self.settle(measurer, &mut events);
        self.devtools_end_turn();
        events
    }

    /// Force relayout on the next flush (e.g. when `WebFonts::generation(cx)` advances).
    pub fn invalidate_fonts(&mut self) {
        self.host.text_cache = Default::default();
        self.host.dirty.layout = true;
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn can_go_back(&self) -> bool {
        self.history.can_go_back()
    }

    pub fn can_go_forward(&self) -> bool {
        self.history.can_go_forward()
    }

    pub fn hovered_url(&self) -> Option<&str> {
        self.host.input.hovered_url.as_deref()
    }

    pub fn stats(&self) -> PageStats {
        self.stats
    }

    pub fn dom(&self) -> &Dom {
        &self.host.page.dom
    }

    pub fn paint_tree(&self) -> &PaintableTree {
        &self.host.paint_tree
    }

    /// Changes whenever the frame's display list is built anew (not when it only
    /// scrolls); unique across documents and sessions, never 0.
    pub fn frame_structure_gen(&self) -> u64 {
        self.host.paint_cache.structure_gen
    }

    pub fn display_list(&self) -> Option<&DisplayList> {
        self.host.paint_cache.frame_list()
    }

    // ----- navigation -----

    pub(crate) fn history_changed(&mut self, events: &mut Events) {
        self.sync_history_snapshot();
        self.worker.set_document_url(self.host.page.url.clone());
        events.push(RuntimeEvent::NavigationStateChanged {
            can_go_back: self.history.can_go_back(),
            can_go_forward: self.history.can_go_forward(),
        });
    }

    /// Remembers where the shown entry is scrolled to.
    pub(crate) fn save_scroll(&mut self) {
        // While another document is on its way the shown one was saved already.
        if self.pending.is_some() {
            return;
        }
        let (scroll, document) = (self.host.paint_tree.viewport_scroll, self.document);
        if let Some(entry) = self.history.current_mut().filter(|e| e.document == document) {
            entry.scroll = scroll;
        }
    }

    // ----- a new document -----

    pub(crate) fn handle(&mut self) -> u64 {
        self.worker.handle()
    }

    fn install(
        &mut self,
        html: &str,
        url: Url,
        intent: Intent,
        host_html: Option<Arc<str>>,
        restore: Option<Restore>,
        events: &mut Events,
    ) {
        let meta = self.next_doc.take();
        let nav_meta = self.next_nav_meta.take();
        if self.install_depth >= 8 {
            self.host.js_errors += 1;
            self.host.console(3, "Synchronous navigation limit exceeded".into());
            self.url.clone_from(&self.host.page.url.to_string());
            page_event(events, PageEvent::UrlChanged(self.url.clone()));
            return;
        }
        self.install_depth += 1;
        self.host.fonts.mirror(&ResourceOp::Clear);
        events.push(RuntimeEvent::Resource(ResourceOp::Clear));
        // What a document that never showed a frame held back is void: the `Clear` covers it.
        self.deferred_resources.clear();
        (self.pending_stylesheets, self.awaiting_first_paint, self.frame_held) = (0, true, false);
        self.first_paint_deadline = Some(Instant::now() + FIRST_PAINT_WAIT);
        let (dom, doc) = Dom::new_document();
        let address = url.to_string();
        // The markup as it came, for the Sources panel: the host's own text is shared.
        let raw = host_html.clone().unwrap_or_else(|| crate::devtools_resources::kept_html(html));
        self.commit(intent, &address, host_html);
        self.a11y.on_document_installed(self.document);
        self.host.input.reset(events);
        events.append(&mut self.host.events_out);
        self.reset_realm(Page::new(dom, doc, url));
        self.reset_favicon(events);
        self.host.page.raw_document_html = Some(raw);
        self.devtools_net_navigated();
        self.host.adopt(meta);
        if let Some(nt) = self.host.page.timing.net_timing {
            self.host.clock.set_nav_lead_ms(perf_observer_js::net_lead_ms(&nt));
        }
        perf_observer_js::init_navigation(&mut self.host, nav_meta.unwrap_or_else(|| NavDocMeta {
            initial_url: address, nav_type: nav_type_for_intent(intent), ..NavDocMeta::default()
        }));
        self.restore = restore;
        (self.requested, self.frame_requested) = (0, 0);
        self.stats = PageStats::default();
        self.history_changed(events);
        let doc = self.document;
        self.popstate_after_load = matches!(intent, Intent::Traverse(_));
        self.start_parser(html, events);
        if self.document == doc { self.mark_visited(); }
        self.install_depth -= 1;
    }

    fn commit(&mut self, intent: Intent, url: &str, html: Option<Arc<str>>) {
        self.documents += 1;
        self.document = self.documents;
        self.visited.insert(url.to_string());
        let index = match intent {
            Intent::Push => None,
            Intent::Replace | Intent::ReplaceDocument => Some(self.history.cursor()),
            Intent::Traverse(index) => Some(index),
        };
        let old = index.and_then(|i| self.history.get(i)).map(|e| e.document);
        match (index, old) {
            (Some(index), Some(old)) => {
                if intent != Intent::ReplaceDocument { self.history.renumber(old, self.document); }
                self.history.go(index);
                if let Some(entry) = self.history.current_mut() {
                    if intent == Intent::ReplaceDocument {
                        entry.document = self.document;
                        entry.state_json = None;
                        entry.scroll = Point::ZERO;
                    }
                    entry.url = url.to_string();
                    entry.html = html;
                }
            }
            _ => self.history.push(HistoryEntry {
                state_json: None,
                url: url.to_string(),
                html,
                scroll: Point::ZERO,
                document: self.document,
            }),
        }
    }

    /// Fetches a subresource for `doc`: its origin, referrer and referrer policy make the request
    /// (a frame's loads carry the frame's own, never the top-level document's).
    pub(crate) fn fetch_subresource_for(&mut self, doc: NodeId, kind: ResourceKind, url: Url, mode: RequestMode,
        cors: crate::session_ext::CorsSetting, events: &mut Events) -> bool {
        if self.pending.is_some() { return false; }
        if self.requested >= self.config.max_subresources {
            if let ResourceKind::Font { face_id } = kind { self.font_arrived(face_id, Err("subresource limit".into()), events); }
            console(events, format!("too many subresources on one page, left out: {url}"));
            return false;
        }
        self.requested += 1;
        let (mode, credentials) = self.subresource_cors(kind, mode, cors);
        let fetch_id = FetchId(self.handle());
        self.devtools_net_asked(fetch_id.0, kind, &url);
        let job = FetchJob {
            fetch_id,
            nav_id: self.nav_id,
            kind,
            url,
            origin: Some(self.host.document_origin(doc)),
            mode, credentials, redirect: makepad_web_net::RedirectMode::Follow, headers: vec![], body: vec![],
            allow_file: self.host.page.is_file,
            method: "GET".to_string(),
        };
        // The top-level document's loads keep the worker's document context (its URL and policy).
        let submitted = if doc == self.host.page.doc { self.worker.submit(job) } else {
            let meta = makepad_web_net::FetchMetadata {
                destination: crate::fetch_worker::destination(kind), referrer: self.host.document_referrer_url(doc),
                referrer_policy: self.host.document_referrer_policy(doc), user_activated: false,
            };
            self.worker.submit_with_meta(job, meta, None, None)
        };
        let sent = match submitted {
            Ok(()) => { self.a11y.on_net_start(fetch_id, "GET"); true }
            Err(error) => {
                self.devtools.net.failed(fetch_id.0, &error);
                if let ResourceKind::Font { face_id } = kind { self.font_arrived(face_id, Err(error), events); }
                false
            }
        };
        self.outstanding += usize::from(sent);
        self.pending_stylesheets += usize::from(sent && matches!(kind, ResourceKind::Stylesheet { .. }));
        sent
    }

    /// Sets `:visited` on the links to pages this session has shown.
    fn mark_visited(&mut self) {
        let page = &self.host.page;
        let visited: Vec<NodeId> = page
            .dom
            .descendants(page.doc)
            .filter(|&n| {
                page.dom.element_data(n).is_some_and(|e| {
                    crate::dom_adapter::is_link(e)
                        && e.attr("href")
                            .and_then(|href| Url::parse_with_base(href, &page.base).ok())
                            .is_some_and(|url| self.visited.contains(&url.to_string()))
                })
            })
            .collect();
        for node in visited {
            self.host.page.dom.set_pseudo_state(node, PseudoState::VISITED, true);
        }
    }

    // ----- the frame -----

    pub(crate) fn resize(&mut self, width: f32, height: f32, dpi: f32) {
        let size = Size::new(width.max(0.0), height.max(0.0));
        if size == self.host.viewport && dpi == self.host.dpi {
            return;
        }
        if self.host.page.traits.viewport || dpi != self.host.dpi {
            self.host.dirty.style = true;
        } else {
            self.host.dirty.layout = true;
        }
        self.host.viewport = size;
        self.host.dpi = dpi;
        crate::media_js::refresh_responsive_images(&mut self.host);
    }

    /// Brings the frame up to date and ends a load that has nothing left to
    /// wait for.
    pub(crate) fn settle(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events) {
        self.settle_with_raf(measurer, events, false);
    }

    fn settle_with_raf(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events, ran_raf: bool) {
        for _ in 0..8 {
            let doc = self.document;
            self.after_turn(events);
            if self.document == doc { self.finish_parsing_events(events); }
            if self.document == doc { break; }
        }
        self.step_media(events);
        self.run_page_requests(events);
        if ran_raf { self.flush_with_raf(measurer, events, true); } else { self.flush(measurer, events); }
        self.deliver_font_updates(events);
        self.drain_media_events(events);
        if !self.host.actions.is_empty() || !self.host.events_out.is_empty() {
            self.after_turn(events);
        }
        self.maybe_fetch_favicon(events);
        self.a11y.track_pending_fetches(&self.host.pending_fetches);
        if self.loading && self.pending.is_none() && self.host.ready_state == ReadyState::Complete && self.outstanding == 0 {
            self.loading = false;
            self.restore = None;
            self.stats.load_ms = self.load_started.elapsed().as_millis() as u64;
            page_event(events, PageEvent::LoadingChanged(false));
            events.push(RuntimeEvent::StatsUpdated(self.stats));
        }
        if self.holding {
            let (held, rest): (Events, Events) = std::mem::take(events).into_iter().partition(|e| matches!(e, RuntimeEvent::Resource(_)));
            self.deferred_resources.extend(held);
            *events = rest;
        } else if !self.deferred_resources.is_empty() {
            // Out in one turn, ahead of the frame they were held for.
            self.deferred_resources.append(events);
            std::mem::swap(events, &mut self.deferred_resources);
        }
    }

    pub(crate) fn flush(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events) {
        self.flush_with_raf(measurer, events, false);
    }

    fn flush_with_raf(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events, ran_raf: bool) {
        if self.document == 0 {
            return;
        }
        // No frame of a new document before its style sheets are in, nor while it is being left
        // for another one: an unstyled page would flash. The deadline keeps a slow server from
        // holding the tab.
        self.holding = self.awaiting_first_paint && (self.pending_stylesheets > 0 || self.pending.is_some())
            && self.first_paint_deadline.is_some_and(|deadline| Instant::now() < deadline);
        let mut laid_out = self.resize_observer_layout(measurer, events, ran_raf);
        self.apply_restore();
        let pending = std::mem::take(&mut self.host.intersection_pending);
        if !self.host.intersection_observers.is_empty() && (laid_out || self.host.dirty.paint || pending) {
            let paint_before_callbacks = std::mem::take(&mut self.host.dirty.paint);
            self.deliver_intersections(events);
            laid_out |= self.host.flush_layout(measurer);
            self.host.intersection_pending |= self.host.dirty.paint;
            self.host.dirty.paint |= paint_before_callbacks;
        }
        if laid_out || self.host.dirty.paint { crate::lazy_images::release_near(&mut self.host); }
        self.flush_web_3d(events);
        crate::elem_bindings::upload_canvases(&mut self.host,events);
        events.append(&mut self.host.events_out);
        let dirty = std::mem::take(&mut self.host.dirty.paint);
        if !dirty && (self.holding || !self.frame_held) { return; }
        let was_held = self.frame_held || self.awaiting_first_paint;
        let had_resource = events.iter().any(|e| matches!(e, RuntimeEvent::Resource(_)));
        // The list stays in the paint cache: an untouched list costs nothing, a scroll
        // shift one clone for the event, and only a rebuild a full comparison.
        let timed = self.host.sub.devtools.start();
        let change = self.host.build_frame_display_list();
        self.host.sub.devtools.lap(timed, |p| &mut p.paint_build_us);
        self.stats.dom_nodes = self.host.page.dom.node_count();
        self.stats.layout_boxes = self.host.paint_tree.nodes.len();
        self.stats.display_items = self.host.paint_cache.frame_list().map_or(0, |l| l.items.len());
        let unchanged = !was_held && !had_resource && match change {
            FrameChange::Same => true,
            FrameChange::Scrolled => false,
            FrameChange::Rebuilt => self.host.paint_cache.rebuilt_matches_previous(),
        };
        self.host.paint_cache.release_previous();
        // A held frame is built and kept, and goes out in the first turn that holds no longer.
        (self.frame_held, self.awaiting_first_paint) = (self.holding, self.holding);
        if self.holding {
            return;
        }
        if !unchanged {
            if let Some(list) = self.host.paint_cache.frame_list() {
                page_event(events, PageEvent::Frame(list.clone()));
            }
            self.devtools_frame_sample();
        }
        if laid_out && !self.loading {
            events.push(RuntimeEvent::StatsUpdated(self.stats));
        }
    }

    fn apply_restore(&mut self) {
        let Some(restore) = &self.restore else { return };
        let offset = match restore {
            Restore::Offset(offset) => Some(*offset),
            Restore::Fragment(fragment) => self.fragment_offset(fragment),
        };
        if let Some(offset) = offset {
            self.host.scroll_to(None, offset, false);
        }
        if !self.loading {
            self.restore = None;
        }
    }

    /// Where the viewport scrolls to show the target of `#fragment`.
    fn fragment_offset(&self, fragment: &str) -> Option<Point> {
        let name = percent_decoded(fragment);
        let (dom, doc) = (&self.host.page.dom, self.host.page.doc);
        let target = dom.get_element_by_id(doc, &name).or_else(|| {
            dom.descendants(doc)
                .find(|&n| dom.is_element(n, Namespace::Html, "a") && !name.is_empty() && dom.get_attr(n, "name") == Some(&name))
        });
        match target {
            Some(node) => {
                let rect = self.host.paint_tree.border_box(crate::tree_build::layout_id(node))?;
                Some(Point::new(self.host.paint_tree.viewport_scroll.x, rect.y))
            }
            None if name.is_empty() || name.eq_ignore_ascii_case("top") => Some(Point::ZERO),
            None => None,
        }
    }
}

/// `%XX` escapes undone; a fragment that is not UTF-8 after that stays as it is.
pub(crate) fn percent_decoded(text: &str) -> String {
    let input = text.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let escape = input.get(i + 1..i + 3).filter(|_| input[i] == b'%')
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        out.push(escape.unwrap_or(input[i]));
        i += if escape.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}
/// Text made safe to put in markup, in content and in quoted attributes.
pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
