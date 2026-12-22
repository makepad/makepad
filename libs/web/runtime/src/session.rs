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

use crate::anim_runtime::FrameDemand;
use crate::cssom_runtime::{scroll_node_into_view, ScrollAlign};
use crate::fetch_worker::{FetchCompleted, FetchId, FetchJob, FetchPriority, FetchWorkerHandle, NavId, ResourceKind};
use crate::history::{History, HistoryEntry};
use crate::js_host::WebHost;
use crate::page::{DocMeta, Page};
use crate::perf_observer_js::{self, NavDocMeta, ResourceNetSample};
use crate::scripts::ReadyState;
use crate::{PageStats, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_js::JsRuntime;
use makepad_web_dom::{Dom, Namespace, NodeId, PseudoState};
use makepad_web_layout::PaintableTree;
use makepad_web_net::{NetLimits, NetTransport, ReferrerPolicy, Url};
use makepad_web_types::{DisplayList, PageCommand, PageEvent, Point, Size, TextMeasurer};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};

pub(crate) type Events = Vec<RuntimeEvent>;

#[derive(Clone, Copy)]
pub(crate) struct StreamingDocument {
    pub fetch_id: FetchId,
    /// Only the preload scanner sees tentative ASCII markup.
    pub encoding: Option<crate::charset::Charset>,
}

/// Only the UTF-8 stream can end mid-codepoint. The parser owns its decoder.
pub(crate) enum Markup<'a> {
    Complete(&'a str),
    FirstChunk(&'a [u8]),
}

/// The longest a document's first frame waits for its style sheets. Only the time between turns
/// counts, while the session waits on the network: its own parsing, script and layout never use it up.
const FIRST_PAINT_WAIT: Duration = Duration::from_millis(300);

/// What is left of a first frame's wait for its style sheets. It runs from the end of a turn that
/// holds the frame to the start of the next turn.
#[derive(Clone, Copy, Default)]
struct PaintWait { left: Duration, since: Option<Instant> }

impl PaintWait {
    fn new() -> Self { Self { left: FIRST_PAINT_WAIT, since: None } }
    fn left(&self) -> Duration { self.left.saturating_sub(self.since.map_or(Duration::ZERO, |since| since.elapsed())) }
    /// A turn starts: the time waited since the last one is spent.
    fn stop(&mut self) {
        self.left = self.left();
        self.since = None;
    }
    /// A turn ends with the frame held: the wait runs until the next one.
    fn run(&mut self) { self.since.get_or_insert_with(Instant::now); }
}

/// How long one page turn completes fetch answers before it lets input and the frame run.
const SERVICE_REALM_BUDGET: Duration = Duration::from_millis(4);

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

#[derive(Clone, Debug)]
pub(crate) struct Pending {
    pub(crate) url: Url,
    pub(crate) intent: Intent,
    pub(crate) restore: Option<Restore>,
    pub(crate) referrer: Option<Url>,
    pub(crate) referrer_policy: ReferrerPolicy,
}

/// A resize changes the root constraints without invalidating every
/// fragment. A style-only read can consume the cascade before layout.
#[derive(Clone, Copy, Default)]
pub(crate) enum ResizeDamage {
    #[default]
    None,
    Cascade(makepad_web_css::ViewportCtx),
    Layout,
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
    pub resize: ResizeDamage,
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

/// Appends the items `list` does not hold yet, in order: O(list + items).
pub(crate) fn push_unique(list: &mut Vec<NodeId>, items: impl IntoIterator<Item = NodeId>) {
    let mut seen: HashSet<NodeId> = list.iter().copied().collect();
    list.extend(items.into_iter().filter(|&n| seen.insert(n)));
}

impl Dirty {
    /// True while the laid-out tree lags the DOM: a full layout or an incremental one is due.
    pub(crate) fn layout_pending(&self) -> bool {
        self.layout || matches!(self.resize, ResizeDamage::Layout) || self.restyle_queued() || !self.local_layout_roots.is_empty()
    }

    /// True while an element or subtree waits for its incremental restyle.
    pub(crate) fn restyle_queued(&self) -> bool {
        matches!(self.resize, ResizeDamage::Cascade(_)) || !self.attr_nodes.is_empty() || !self.tree_parents.is_empty() || !self.pseudo_nodes.is_empty()
    }

    /// Notes how the last layout measured its text: the `spliced` subtrees', or the whole document's.
    pub(crate) fn note_measures(&mut self, spliced: Option<Vec<NodeId>>, approximate: bool) {
        match spliced {
            None => {
                self.layout_approx_full = approximate;
                self.approx_roots.clear();
            }
            Some(roots) if approximate => push_unique(&mut self.approx_roots, roots),
            Some(_) => {}
        }
    }

    /// Queues what was measured approximately and is still in `tree` for a layout with the real
    /// widths, which is of the whole document when that is `full` or was measured so.
    pub(crate) fn requeue_approximate(&mut self, full: bool, tree: &PaintableTree) -> bool {
        let mut roots = std::mem::take(&mut self.approx_roots);
        roots.retain(|&n| tree.index_of(crate::tree_build::layout_id(n)).is_some());
        let full = full | std::mem::take(&mut self.layout_approx_full);
        if !full { push_unique(&mut self.local_layout_roots, roots); }
        full
    }

    /// True when any layout (whole-document or local splice) still holds approximate text metrics.
    pub(crate) fn has_layout_approx(&self) -> bool {
        self.layout_approx_full || !self.approx_roots.is_empty()
    }
}

/// What building a frame did to the frame's display list.
#[derive(Debug, PartialEq)]
pub(crate) enum FrameChange {
    /// The list is the one built last time, untouched.
    Same,
    /// Only the root scroll offset (and the fixed transforms) moved.
    Scrolled,
    /// Paint values changed in the retained list, possibly alongside a scroll.
    Patched { opacity: Vec<(usize, f32)>, scrolled: bool },
    /// A new list was built; [`crate::js_host::PaintCache::rebuilt_matches_previous`] compares it.
    Rebuilt,
}

pub struct PageSession {
    pub(crate) config: RuntimeConfig,
    pub(crate) worker: Rc<FetchWorkerHandle>,
    pub(crate) host: WebHost,
    pub(crate) js: Option<JsRuntime>,
    pub(crate) isolated: Option<Box<crate::browser_host::IsolatedRealms>>,
    stress_gc: bool,
    local_storage: Arc<crate::OriginStorage>,
    session_storage: Arc<crate::OriginStorage>,
    pub(crate) in_after_turn: bool,
    pub(crate) history: History,
    pub(crate) bfcache: crate::bfcache::BfCache,
    visited: HashSet<String>,
    pub(crate) nav_id: NavId,
    pub(crate) pending: Option<Pending>,
    pub(crate) streaming_document: Option<StreamingDocument>,
    install_depth: usize,
    /// What the arriving document's response said; taken by `install`. Refreshes in a row.
    pub(crate) opener: Option<navigation::NavigationInitiator>,
    hosted_popups: bool,
    next_doc: Option<DocMeta>, pub(crate) next_nav_meta: Option<NavDocMeta>, pub(crate) refresh_hops: u8,
    pub(crate) popstate_after_load: bool,
    pub(crate) loading: bool,
    pub(crate) load_started: Instant,
    /// The other origins the shown document's first load took critical resources and pictures
    /// from, so far: what the network predictor learns as it ends.
    pub(crate) learned: Vec<(makepad_web_net::Origin, makepad_web_net::predictor::SubresourceWeight)>,
    /// Subresources asked for and not yet answered, and asked for in all. How many are in flight at
    /// once is the fetch pool's matter (`max_inflight_fetches`), and what it has no room for waits
    /// there: a page that stays open may ask for any number over time.
    pub(crate) outstanding: usize,
    pub(crate) requested: usize,
    /// Frame documents asked for: a budget of their own.
    pub(crate) frame_requested: usize,
    /// The number of the shown document; zero before the first one.
    pub(crate) document: u64,
    pub(crate) documents: u64,
    pub(crate) site: Option<crate::SiteKey>,
    /// Only the site's publisher can supply a base for a value-only frame. Standalone
    /// sessions continue to deliver self-contained PageEvent::Frame snapshots.
    pub(crate) site_frame_gen: Option<u64>,
    pub(crate) site_opacity: Vec<(usize, f32)>,
    pub(crate) site_paint: crate::site_host::SitePaint,
    pub(crate) frame_navigation: Option<crate::site_wire::FrameNavigation>,
    pub(crate) site_navigation: Option<crate::site_wire::SiteLoad>,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) restore: Option<Restore>,
    pub(crate) stats: PageStats,
    /// A document's first frame waits for the style sheets on their way, for `FIRST_PAINT_WAIT` at most;
    /// the resource changes made meanwhile wait with it, so the page before stays whole.
    pub(crate) pending_stylesheets: usize, awaiting_first_paint: bool, first_paint_wait: PaintWait,
    holding: bool, frame_held: bool, deferred_resources: Events,
    resume_fetches: bool,
    pub(crate) a11y: crate::a11y::A11yState,
    /// The network log and the frame samples DevTools reads.
    pub(crate) devtools: crate::devtools_perf::DevToolsSessionState,
    /// The shown document's site icon: its candidates and the load trying one.
    pub(crate) favicon: crate::favicon::FaviconState,
    /// A hidden tab that shed its frame caches: it builds no display list until shown again.
    pub(crate) hibernated: bool,
}

impl RuntimeConfig {
    /// Whether documents load anything besides themselves.
    pub(crate) fn loads_subresources(&self) -> bool { self.max_subresources > 0 }
}

/// Changes when layout, a box patched in place, an inner scroller or the viewport scroll moved.
pub(crate) fn geometry_stamp(h: &WebHost) -> (u64, u64, Point) {
    (h.paint_cache.layout_gen, h.paint_cache.geometry_gen, h.paint_tree.viewport_scroll)
}

impl PageSession {
    pub fn new(viewport: Size, config: RuntimeConfig) -> Self {
        let config = crate::ServiceWorkerRegistry::for_pool(config);
        let worker = FetchWorkerHandle::spawn_socket(&config, NetLimits::default());
        Self::with_worker(viewport, config, worker)
    }

    pub fn with_transport<T: NetTransport + 'static>(
        viewport: Size,
        config: RuntimeConfig,
        transport: T,
    ) -> Self {
        let config = crate::ServiceWorkerRegistry::for_pool(config);
        let worker = FetchWorkerHandle::spawn_with_transport(transport, &config, NetLimits::default());
        Self::with_worker(viewport, config, worker)
    }

    /// The Web API bindings share a realm host. Worker realms start directly
    /// at their script URL, without a navigation, parser or first paint.
    pub(crate) fn with_worker(viewport: Size, config: RuntimeConfig, worker: FetchWorkerHandle) -> Self {
        let worker = Rc::new(worker);
        let local_storage = config.shared_storage.clone().unwrap_or_default();
        let session_storage = Arc::default();
        let page = match &config.worker_scope {
            None => {
                config.shared_sw_registry.prepare_navigation(&worker);
                Page::blank()
            }
            Some(scope) => {
                let (dom, doc) = Dom::new_document();
                Page::new(dom, doc, scope.script_url.clone())
            }
        };
        let mut host = WebHost::new(page, viewport, config.clone(), worker.clone(), local_storage.clone(), Arc::clone(&session_storage));
        if let Some(scope) = &config.worker_scope {
            // Both the JS safepoints and Wasm atomic waits retain this flag.
            host.js_abort = scope.link.terminate.clone();
        } else {
            host.fonts = crate::fonts_js::DocumentFonts::for_document(&config);
        }
        let js = host.install_realm(false);
        if config.worker_scope.is_some() {
            host.ready_state = ReadyState::Complete;
            host.adopt(None);
            host.xhrs.navigation = Some(NavId(0));
            worker.set_keep_network_previews(false);
        }
        PageSession {
            host, js, isolated: None, local_storage, session_storage, stress_gc: false, in_after_turn: false,
            config,
            worker,
            history: History::default(), bfcache: Default::default(),
            visited: HashSet::new(),
            nav_id: NavId(0),
            pending: None, streaming_document: None, install_depth: 0, popstate_after_load: false, hosted_popups: false, opener: None, next_doc: None, next_nav_meta: None, refresh_hops: 0,
            loading: false,
            load_started: Instant::now(),
            learned: Vec::new(),
            outstanding: 0,
            requested: 0, frame_requested: 0,
            document: 0,
            documents: 0, site: None, site_frame_gen: None, site_opacity: Vec::new(), site_paint: Default::default(),
            site_navigation: None, frame_navigation: None,
            url: String::new(),
            title: String::new(),
            restore: None,
            stats: PageStats::default(),
            pending_stylesheets: 0, awaiting_first_paint: false, first_paint_wait: PaintWait::default(),
            holding: false, frame_held: false, deferred_resources: Vec::new(), resume_fetches: false, a11y: Default::default(),
            devtools: Default::default(), favicon: Default::default(), hibernated: false,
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
        self.first_paint_wait.stop();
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
                self.install(Markup::Complete(&html), url, Intent::Push, Some(html.clone()), None, &mut events);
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
                if self.host.set_user_dark(dark) {
                    crate::media_js::refresh_responsive_images(&mut self.host);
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

    pub fn has_active_animations(&self) -> bool { self.pending.is_none() && self.host.has_active_animations() }
    pub fn has_pending_raf(&self) -> bool { self.frame_demand() == FrameDemand::Frame }

    fn frame_demand(&self) -> FrameDemand {
        if self.pending.is_some() { return FrameDemand::Idle; }
        let now = self.host.clock.now();
        let held = self.host.sub.view_transitions.holds_frames();
        if !self.host.pending_reads.is_empty() || self.host.intersection_pending || self.host.resize_pending
            || self.host.xhrs.wakeup(now).is_some_and(|d| d.is_zero())
            || self.host.abort_timeouts.iter().any(|t| crate::fetch_js::abort_due(t.due_ms, now))
            || !held && (self.host.smooth_scrolls.is_active() || !self.host.raf_queue.is_empty())
            || self.host.media_playback.needs_display_turn() || self.host.views_moved()
            || self.subsystems_have_pending_work() { return FrameDemand::Frame; }
        if held { return FrameDemand::Idle; }
        self.host.animation_demand(self.site_frame_gen)
    }

    pub(crate) fn site_render_schedule(&self, visible: bool) -> (bool, Option<Duration>) {
        let demand = if visible { self.frame_demand() } else { FrameDemand::Idle };
        (demand == FrameDemand::Frame, self.wakeup_for(demand))
    }

    /// Whether a peer connection is under way. Its packets and its media keep to the wall clock, so
    /// a caller that plays time faster would let the page's timers outrun them.
    pub fn needs_wall_clock(&self) -> bool {
        #[cfg(feature = "rtc")]
        {
            let rtc = &self.host.sub.rtc;
            rtc.engine.as_ref().is_some_and(|engine| {
                rtc.peers.values().any(|p| !p.closed && engine.peer(p.pc).is_some_and(|pc| pc.local_description().is_some()))
            })
        }
        #[cfg(not(feature = "rtc"))]
        false
    }

    pub fn advance_time(&mut self, delta: Duration, run_raf: bool, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        self.host.clock.advance(delta);
        self.tick(run_raf, measurer)
    }

    pub fn next_wakeup(&self) -> Option<Duration> {
        self.wakeup_for(if self.site_frame_gen.is_some() { self.frame_demand() } else { FrameDemand::Idle })
    }

    fn wakeup_for(&self, demand: FrameDemand) -> Option<Duration> {
        if self.resume_fetches || self.worker.has_pending_answers() { return Some(Duration::ZERO); }
        if self.pending.is_some() { return None; }
        if self.has_pending_rejections() || !self.host.page.pending_script_errors.is_empty() || self.host.media.has_pending() { return Some(Duration::ZERO); }
        if !self.host.pending_reads.is_empty() || self.host.intersection_pending { return Some(Duration::ZERO); }
        let now=self.host.clock.now();
        let abort=self.host.abort_timeouts.iter().map(|t|t.due_ms).min_by(f64::total_cmp)
            .map(|due| if crate::fetch_js::abort_due(due, now) { Duration::ZERO }
                else { Duration::from_secs_f64((due-now)/1000.) });
        let paint = (self.holding && !self.host.resize_pending).then(|| self.first_paint_wait.left());
        let media = self.host.media_playback.next_wakeup(crate::html_media::media_clock_ns(now));
        // A requested display turn will sample the timeline itself. Only a
        // site sleeping between compositor samples needs a boundary timer.
        let boundary = match demand {
            FrameDemand::Boundary(at) => Some(Duration::from_nanos(((at - now).max(0.) * 1e6).ceil() as u64)),
            _ => None,
        };
        self.host.timers.next_wakeup(now).into_iter().chain(abort).chain(self.host.xhrs.wakeup(now)).chain(media).chain(boundary)
            .filter(|delay| self.host.clock.schedules(*delay))
            .chain(paint).chain(self.subsystems_next_wakeup()).min()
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

    fn swap_document(&mut self, host: WebHost, js: Option<JsRuntime>, frozen: Option<u64>) {
        self.isolated = None;
        let mut host = host;
        self.host.webmcp_retire(&mut host.events_out);
        let old_host = std::mem::replace(&mut self.host, host);
        let old_js = std::mem::replace(&mut self.js, js);
        if let Some(document) = frozen {
            self.bfcache.insert(Box::new(crate::bfcache::Frozen {
                document, frozen_ms: old_host.clock.now(), host: old_host, js: old_js,
                stats: self.stats, title: self.title.clone(),
            }));
        }
    }

    fn reset_realm(&mut self, page: Page, frozen: Option<u64>) {
        self.cancel_module_loads();
        self.host.abort_websockets();
        self.host.revoke_document_blobs();
        self.host.media_playback.close_all(&mut self.host.events_out, &mut self.host.page.pictures.videos);
        crate::blob_js::cancel_file_readers(&mut self.host);
        if frozen.is_none() { self.reset_subsystems(); }
        self.host.firing_aborts.clear();
        self.host.abort_timeouts.clear();
        self.in_after_turn = false;
        if let Some(js) = &mut self.js { js.clear_microtasks(); }
        let mut host = WebHost::new(page, self.host.viewport, self.config.clone(), self.worker.clone(), self.local_storage.clone(), self.session_storage.clone());
        host.fonts = crate::fonts_js::DocumentFonts::for_document(&self.config);
        host.site_measurer = self.host.site_measurer.clone();
        host.xhrs.navigation = Some(self.nav_id);
        (host.dpi, host.media_playback.tab_muted) = (self.host.dpi, self.host.media_playback.tab_muted);
        host.set_user_dark(self.host.color_preference.user_dark);
        host.media_playback.yt.page_visible = self.host.media_playback.yt.page_visible;
        host.timezone = self.host.timezone.clone();
        host.js_abort = Arc::clone(&self.host.js_abort);
        // The frame on screen stays readable, and comparable, until the new document's first.
        host.paint_cache.carry_frame_list(self.host.paint_cache.take_frame_list());
        host.sub.devtools = self.host.sub.devtools.carry_over(&self.host.engine);
        self.swap_document(host, None, frozen);
    }

    pub fn tick(&mut self, run_raf: bool, measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        self.turn(None, run_raf, measurer)
    }

    fn resource_net_sample<'a>(&self, done: &'a FetchCompleted) -> Option<ResourceNetSample<'a>> {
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
            ResourceKind::Document | ResourceKind::FrameScript { .. } | ResourceKind::FrameStylesheet { .. } | ResourceKind::FrameLink { .. } => return None,
        };
        let (final_url, same_origin_chain) = match &done.result {
            Ok(crate::fetch_worker::DecodedPayload::Bytes { final_url, same_origin_chain, .. }) => (final_url, *same_origin_chain),
            _ => (&done.requested_url, t.redirect_count == 0 && done.requested_url.origin() == self.host.page.origin),
        };
        Some(ResourceNetSample { initiator_type, requested_url: &done.requested_url, final_url, same_origin_chain, telemetry: t })
    }

    /// The realm's answers and timeouts: every fetch answer that came.
    pub(crate) fn service_realm(&mut self, first: Option<FetchCompleted>) -> Events {
        self.service_realm_within(first, None)
    }

    /// [`Self::service_realm`], completing bulk subresource heads only until `budget` has passed
    /// (at least one): the rest stay in `worker.pending_heads` for the next turn, while arrived
    /// `Xhr`/`JsFetch`/`Media` heads and `Answer::Body` transfers are always delivered before
    /// timeouts run so streaming playback and API deadlines never stall behind image/SVG bursts.
    fn service_realm_within(&mut self, first: Option<FetchCompleted>, budget: Option<Duration>) -> Events {
        let started = Instant::now();
        self.host.clock.refresh_anim();
        let mut events = Vec::new();
        self.step_xhr_requests(&mut events);
        self.resume_fetches = false;
        let mut first = first;
        let mut urgent_only = false;
        loop {
            let done = first.take().or_else(|| {
                if urgent_only { self.worker.try_recv_urgent() } else { self.worker.try_recv() }
            });
            for hint in self.worker.take_early_hints() { self.early_hints_arrived(hint); }
            for progress in self.worker.take_html() { self.html_arrived(progress, &mut events); }
            let Some(mut done) = done else { break };
            let mut document_net = None;
            let mut resource = None;
            // The browser's own icon loads are no resource of the page's (no PerformanceResourceTiming).
            let favicon = matches!(done.kind, ResourceKind::Image { key, .. } if key & crate::favicon::FAVICON_KEY_BIT != 0);
            if done.nav_id == self.nav_id && !favicon {
                if done.kind == ResourceKind::Document {
                    document_net = done.telemetry.as_ref().map(|t| {
                        let encoded = perf_observer_js::encoded_body_size(&t.response_headers, t.timing.transfer_bytes, t.decoded_bytes);
                        (t.timing, t.redirect_count, encoded)
                    });
                } else {
                    if !self.csp_allows_redirects(&done) {
                        done.result = Err("refused by Content-Security-Policy".into());
                    }
                    resource = self.resource_net_sample(&done);
                }
            }
            self.expire_overrun_xhr(&done, &mut events);
            if let Some(sample) = resource { perf_observer_js::record_resource_from_net(&mut self.host, sample); }
            self.devtools_net_answered(&mut done);
            // What was posted before a frame's next document came finds the one it came from.
            if done.nav_id == self.nav_id && matches!(done.kind, ResourceKind::FrameDoc { .. }) { self.run_timers(&mut events); }
            self.complete(done, document_net, &mut events);
            // Once the parsed document has its style sheets, let its first
            // frame out before another fetch can start a large script. Its
            // worker wake may already have been consumed by this turn.
            if self.awaiting_first_paint && self.pending_stylesheets == 0 && self.pending.is_none()
                && !self.hibernated && self.host.ready_state != ReadyState::Loading
                && (!self.host.page.async_scripts.is_empty() || !self.host.page.defer_queue.is_empty()
                    || !self.host.page.ordered_scripts.is_empty()) {
                self.resume_fetches = true;
                break;
            }
            if !urgent_only && budget.is_some_and(|b| started.elapsed() >= b) {
                urgent_only = true;
            }
        }
        self.step_xhr_deadlines(&mut events);
        self.poll_permissions(&mut events);
        self.poll_cookie_changes(&mut events);
        self.host.deferred_fetches.settle();
        self.poll_websockets(&mut events);
        self.step_abort_timeouts(&mut events);
        self.step_file_readers(&mut events);
        events
    }

    /// One turn: the answers that came, `first` ahead of them, then what is due and the frame.
    pub(crate) fn turn(&mut self, first: Option<FetchCompleted>, run_raf: bool, measurer: &mut dyn TextMeasurer) -> Events {
        self.first_paint_wait.stop();
        let mut events = self.service_realm_within(first, Some(SERVICE_REALM_BUDGET));
        // After leave(), the outgoing realm can still be restored by Stop
        // or a download. Keep its tasks queued without running them ahead
        // of a replacement document's first bytes.
        if self.pending.is_some() {
            if self.holding { self.first_paint_wait.run(); }
            self.devtools_end_turn();
            return events;
        }
        self.drain_media_events(&mut events);
        self.step_media(&mut events, run_raf);
        self.step_subsystems(&mut events);
        let timed = self.host.sub.devtools.start_js();
        self.run_timers(&mut events);
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_timers_us);
        // A view transition that holds the frame on screen holds the animations with it.
        let held = self.host.sub.view_transitions.holds_frames();
        if !held { self.step_animations(&mut events); }
        if run_raf && !held {
            self.finish_view_transitions(&mut events);
            self.step_smooth_scrolls(&mut events);
            self.tell_views(&mut events);
            let timed = self.host.sub.devtools.start_js();
            self.run_raf(&mut events);
            self.host.sub.devtools.end_js(timed, |p| &mut p.js_raf_us);
        }
        let timed = self.host.sub.devtools.start_js();
        self.microtasks(&mut events);
        self.host.sub.devtools.end_js(timed, |p| &mut p.js_microtasks_us);
        self.settle_with_raf(measurer, &mut events, run_raf);
        if self.pending.is_none() && self.run_idle_callback(&mut events) { self.settle_with_raf(measurer, &mut events, run_raf); }
        self.present_pending_video(&mut events);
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
            let done = if self.worker.has_pending_answers() {
                self.worker.try_recv()
            } else {
                self.worker.recv_timeout(wait)
            };
            if done.is_some() || wake || self.worker.has_pending_answers() {
                events.extend(self.turn(done, false, measurer));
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
        if self.host.drag_to(None, Point::new(x, y)) {
            self.user_scrolled(None, None, &mut events);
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

    /// Subresources the shown document has asked the network for so far, its modules included.
    pub fn subresources_requested(&self) -> usize { self.requested }

    pub fn dom(&self) -> &Dom {
        &self.host.page.dom
    }

    pub fn paint_tree(&self) -> &PaintableTree {
        &self.host.paint_tree
    }

    /// Changes on display-list rebuilds and paint-value updates. Scrolling alone
    /// keeps the generation. Unique across documents and sessions, never 0.
    pub fn frame_structure_gen(&self) -> u64 {
        self.host.paint_cache.structure_gen
    }

    /// For an embedder that shows no tabs of its own (a headless runner): `window.open`
    /// windows that keep their opener live inside this session, hidden, instead of being
    /// asked of the host with [`RuntimeEvent::OpenUrl`]. Off by default.
    pub fn set_hosted_popups(&mut self, on: bool) {
        self.hosted_popups = on;
        self.host.frames.hosted_popups = on;
    }

    pub fn display_list(&self) -> Option<&DisplayList> {
        self.host.paint_cache.frame_list()
    }

    // ----- navigation -----

    pub(crate) fn history_changed(&mut self, events: &mut Events) {
        self.sync_history_snapshot();
        self.host.frames.joint.moved_to(self.history.cursor());
        self.host.frames.hosted_popups = self.hosted_popups;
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
        self.history.save_scroll(self.document, self.host.paint_tree.viewport_scroll);
    }

    // ----- a new document -----

    pub(crate) fn handle(&mut self) -> u64 {
        self.worker.handle()
    }

    fn install(
        &mut self,
        markup: Markup<'_>,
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
        let coop = meta.as_ref().map(|m| m.coop).unwrap_or_default();
        let same_group = crate::BrowsingContextGroup::compatible(
            (&self.host.page.origin, self.host.page.coop), (&url.origin(), coop));
        self.bfcache.in_place = false;
        let freeze = std::mem::take(&mut self.bfcache.candidate)
            && matches!(intent, Intent::Push | Intent::Traverse(_)) && same_group && self.can_freeze();
        if freeze { self.transition("pagehide", events); }
        let frozen = (freeze && self.can_freeze()).then_some(self.document);
        self.bfcache.no_store = std::mem::take(&mut self.bfcache.next_no_store);
        self.host.fonts.mirror(&ResourceOp::Clear);
        events.push(RuntimeEvent::Resource(ResourceOp::Clear));
        // What a document that never showed a frame held back is void: the `Clear` covers it.
        self.deferred_resources.clear();
        (self.pending_stylesheets, self.awaiting_first_paint, self.frame_held) = (0, true, false);
        self.first_paint_wait = PaintWait::new();
        let (dom, doc) = Dom::new_document();
        let address = url.to_string();
        // The markup as it came, for the Sources panel: the host's own text is shared.
        let raw = host_html.clone().or_else(|| match markup {
            Markup::Complete(html) => Some(crate::devtools_resources::kept_html(html)),
            Markup::FirstChunk(_) => None,
        });
        self.commit(intent, &address, host_html);
        self.a11y.on_document_installed();
        self.host.input.reset(events);
        events.append(&mut self.host.events_out);
        let scan = meta.is_some() && matches!(url.scheme(), "http" | "https");
        self.reset_realm(Page::new(dom, doc, url), frozen);
        self.host.adopt(meta);
        // Start network discovery as soon as the response policy is installed.
        // JS setup can overlap the first wave, before any script is executed.
        self.start_parser(markup, scan);
        self.js = self.host.install_realm(self.stress_gc);
        self.bfcache.prune(&self.history);
        self.reset_favicon(events);
        self.host.page.raw_document_html = raw;
        self.devtools_net_navigated();
        self.install_opener();
        if let Some(nt) = self.host.page.timing.net_timing {
            self.host.clock.set_nav_lead_ms(perf_observer_js::net_lead_ms(&nt));
        }
        perf_observer_js::init_navigation(&mut self.host, nav_meta.unwrap_or_else(|| NavDocMeta {
            initial_url: address, nav_type: nav_type_for_intent(intent), ..NavDocMeta::default()
        }));
        self.restore = restore;
        (self.requested, self.frame_requested) = (0, 0);
        self.stats = PageStats::default();
        self.learned.clear();
        self.history_changed(events);
        let doc = self.document;
        self.popstate_after_load = matches!(intent, Intent::Traverse(_));
        self.resume_parser(events);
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
        let mut entry = HistoryEntry { state_json: None, url: url.into(), html,
            scroll: Point::ZERO, document: self.document };
        if let Some(index) = index.filter(|&i| i < self.history.len()) {
            if let Some(old) = self.history.get(index).filter(|_| intent != Intent::ReplaceDocument) {
                entry.state_json.clone_from(&old.state_json);
                entry.scroll = old.scroll;
                self.history.renumber(old.document, self.document);
            }
            self.history.set_entry(index, entry);
        } else {
            self.history.push(entry);
            self.host.frames.joint.truncate(self.history.cursor());
        }
    }

    /// Fetches a subresource for `doc`: its origin, referrer and referrer policy make the request
    /// (a frame's loads carry the frame's own, never the top-level document's).
    pub(crate) fn fetch_subresource_for(&mut self, doc: NodeId, kind: ResourceKind, url: Url,
        cors: crate::session_ext::CorsSetting, events: &mut Events) -> bool {
        if self.pending.is_some() { return false; }
        if !self.config.loads_subresources() {
            if let ResourceKind::Font { face_id } = kind { self.font_arrived(face_id, Err("subresources are off".into()), events); }
            console(events, format!("subresources are off, left out: {url}"));
            return false;
        }
        self.requested += 1;
        if let ResourceKind::Image { key, .. } = kind {
            let idx = key as usize;
            if let Some(&node) = self.host.media.img_waiters.get(&idx).or_else(|| self.host.media.link_waiters.get(&idx)).and_then(|v| v.first()) {
                self.worker.set_element_referrer(crate::fetch_worker::ResourceOverrideKey::Image(key), self.host.page.dom.get_attr(node, "referrerpolicy"));
            }
        }
        let (mode, credentials) = self.subresource_cors(kind, cors);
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
        // Use the same referrer source as the scanner and explicit preloads.
        // A sandboxed document can have a top site but no referrer.
        let referrer = if job.allow_file && doc == self.host.page.doc {
            Some(self.host.page.url.clone())
        } else {
            self.host.document_referrer_url(doc)
        };
        let meta = makepad_web_net::FetchMetadata {
            destination: crate::fetch_worker::destination(kind), referrer,
            referrer_policy: self.host.document_referrer_policy(doc), user_activated: false,
            embedder_policy: self.host.document_coep(doc),
            ..Default::default()
        };
        let priority = match kind {
            ResourceKind::Font { .. } => FetchPriority::RenderBlocking,
            ResourceKind::Stylesheet { .. } if self.awaiting_first_paint || self.host.ready_state == ReadyState::Loading
                => FetchPriority::RenderBlocking,
            ResourceKind::Script { script_id } if self.host.page.parser_blocked_on == Some(script_id)
                => FetchPriority::RenderBlocking,
            _ => FetchPriority::Normal,
        };
        let submitted = self.worker.submit_resource(job, meta, priority);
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
        if dpi != self.host.dpi {
            self.host.dirty.style = true;
            self.host.dirty.layout = true;
        } else if !matches!(self.host.dirty.resize, ResizeDamage::Cascade(_)) {
            self.host.dirty.resize = if self.host.page.traits.viewport {
                ResizeDamage::Cascade(self.host.media_ctx())
            } else {
                ResizeDamage::Layout
            };
        }
        self.host.viewport = size;
        self.host.dpi = dpi;
        self.host.publish_display();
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
        self.step_media(events, false);
        self.run_page_requests(events);
        if ran_raf { self.flush_with_raf(measurer, events, true); } else { self.flush(measurer, events); }
        self.deliver_font_updates(events);
        self.drain_media_events(events);
        if self.pending.is_some() {
            self.host.webmcp_retire(events);
        } else {
            self.host.update_webmcp(events);
        }
        self.release_retired_realms();
        if !self.host.actions.is_empty() || !self.host.events_out.is_empty() {
            self.after_turn(events);
        }
        self.maybe_fetch_favicon(events);
        if self.loading && self.pending.is_none() && self.host.ready_state == ReadyState::Complete && self.outstanding == 0 {
            self.loading = false;
            if !self.holding { self.restore = None; }
            let learned = std::mem::take(&mut self.learned);
            if !self.config.embedded_document { self.worker.network().predictor().learn(&self.host.page.url, &learned); }
            self.stats.load_ms = self.load_started.elapsed().as_millis() as u64;
            page_event(events, PageEvent::LoadingChanged(false));
            events.push(RuntimeEvent::StatsUpdated(self.stats));
        }
        if self.holding {
            self.first_paint_wait.run();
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

    /// Publication runs after flush. Geometry and listener invalidations
    /// must respect the same paint barrier as the page's ordinary frames.
    pub(crate) fn holds_site_frame(&self) -> bool {
        self.holding || self.hibernated || self.host.sub.view_transitions.holds_frames()
    }

    fn flush_with_raf(&mut self, measurer: &mut dyn TextMeasurer, events: &mut Events, ran_raf: bool) {
        if self.document == 0 {
            return;
        }
        // No frame of a new document before its style sheets are in, while the parser is still
        // blocked in `<head>` before `<body>` exists, nor while it is being left for another one:
        // an unstyled or blank page would flash. The wait keeps a slow server from holding the tab.
        let waiting_for_body = self.host.page.parser.is_some()
            && !crate::frames::body_exists(&self.host.page.dom, self.host.page.doc);
        self.holding = self.awaiting_first_paint
            && (self.pending_stylesheets > 0 || self.pending.is_some() || waiting_for_body)
            && !self.first_paint_wait.left().is_zero();
        // A hidden tab receives no animation ticks to release a held frame.
        let wait_for_raf = !ran_raf && !self.host.raf_queue.is_empty() && self.host.media_playback.yt.page_visible && !self.hibernated;
        let mut laid_out = self.resize_observer_layout(measurer, events, wait_for_raf);
        self.host.meet_views();
        // Keep the dirty list and its resources together until rAF and the
        // pending resize observers have both had their turn before paint.
        if wait_for_raf && self.host.resize_pending {
            self.holding = true;
            return;
        }
        self.apply_restore();
        let pending = std::mem::take(&mut self.host.intersection_pending);
        let geometry_before = geometry_stamp(&self.host);
        if !self.host.intersection_observers.is_empty() && (pending || geometry_before != self.host.intersection_geometry) {
            let paint_before_callbacks = std::mem::take(&mut self.host.dirty.paint);
            let previous = std::mem::replace(&mut self.host.intersection_geometry, geometry_before);
            self.deliver_intersections(events, previous.0 == geometry_before.0 && previous.1 == geometry_before.1);
            laid_out |= self.host.flush_layout(measurer);
            // Only callbacks that moved a box or a scroll can change what the observers see.
            self.host.intersection_pending |= geometry_stamp(&self.host) != geometry_before;
            self.host.dirty.paint |= paint_before_callbacks;
        }
        // Boxes that moved since may show or skip their contents in the next update.
        self.host.intersection_pending |= self.host.contents_due();
        if laid_out || self.host.dirty.paint {
            crate::lazy_images::release_near(&mut self.host);
            for iframe in crate::lazy_images::due_frames(&mut self.host) { self.navigate_iframe(iframe, events); }
        }
        self.flush_web_3d(events);
        crate::elem_bindings::upload_canvases(&mut self.host,events);
        events.append(&mut self.host.events_out);
        if !self.holding { self.update_view_transitions(measurer, events, !wait_for_raf); }
        self.follow_highlights();
        let dirty = std::mem::take(&mut self.host.dirty.paint);
        // Hibernated, the page keeps running and its paint waits for the tab to be shown.
        if self.hibernated || self.host.sub.view_transitions.holds_frames() { self.host.dirty.paint |= dirty; return; }
        if !dirty && (self.holding || !self.frame_held) { return; }
        if self.prepare_site_scene(self.holding, laid_out && !self.loading) {
            (self.frame_held, self.awaiting_first_paint) = (self.holding, self.holding);
            return;
        }
        let was_held = self.frame_held || self.awaiting_first_paint;
        let had_resource = events.iter().any(|e| matches!(e, RuntimeEvent::Resource(_)));
        // The list stays in the paint cache: an untouched list costs nothing, a scroll
        // shift one clone for the event, and only a rebuild a full comparison.
        let timed = self.host.sub.devtools.start();
        let previous_gen = self.frame_structure_gen();
        let change = self.host.build_frame_display_list();
        // Keep the secret in the control. The renderer only needs its character count.
        if self.host.webmcp.filled_password && matches!(change, FrameChange::Rebuilt) {
            if let Some(items) = self.host.paint_cache.frame_items_mut() {
                for item in items {
                    if let makepad_web_types::DisplayItem::FormControl(c) = item {
                        if let makepad_web_types::FormControlKind::TextInput { password: true, value, .. } = &mut c.kind {
                            *value = "•".repeat(value.chars().count());
                        }
                    }
                }
            }
        }
        let had_resource = crate::paint_worklet::draw(&mut self.host, events) || had_resource;
        self.host.page.work.display_lists_rebuilt += usize::from(change == FrameChange::Rebuilt);
        self.host.sub.devtools.lap(timed, |p| &mut p.paint_build_us);
        self.stats.dom_nodes = self.host.page.dom.node_count();
        self.stats.layout_boxes = self.host.paint_tree.nodes.len();
        self.stats.display_items = self.host.paint_cache.frame_list().map_or(0, |l| l.items.len());
        let unchanged = !was_held && !had_resource && match change {
            FrameChange::Same => true,
            FrameChange::Scrolled | FrameChange::Patched { .. } => false,
            FrameChange::Rebuilt => self.host.paint_cache.rebuilt_matches_previous(),
        };
        self.host.paint_cache.release_previous();
        // A held frame is built and kept, and goes out in the first turn that holds no longer.
        (self.frame_held, self.awaiting_first_paint) = (self.holding, self.holding);
        if self.holding {
            return;
        }
        if !unchanged {
            // A second flush before publication supersedes the first with a full list.
            let base = self.site_frame_gen.take();
            match change {
                FrameChange::Patched { opacity, scrolled: false } if !was_held && base == Some(previous_gen) => {
                    self.site_opacity = opacity;
                }
                _ => {
                    self.site_opacity.clear();
                    if let Some(list) = self.host.paint_cache.frame_list() {
                        page_event(events, PageEvent::Frame(list.clone()));
                    }
                }
            }
            self.devtools_frame_sample();
        }
        if laid_out && !self.loading {
            events.push(RuntimeEvent::StatsUpdated(self.stats));
        }
    }

    fn apply_restore(&mut self) {
        match &self.restore {
            Some(Restore::Offset(offset)) => { self.host.scroll_to(None, *offset, false); }
            // While the page still grows its target is followed at once.
            Some(Restore::Fragment(fragment)) => self.host.show_fragment(self.host.page.doc, fragment, self.loading.then_some(false)),
            None => return,
        }
        if !self.loading {
            self.restore = None;
        }
    }

}

impl WebHost {
    /// The element `#fragment` names in `doc`: as written, else its percent-decoded form
    /// (bytes that are not UTF-8 read as U+FFFD).
    fn fragment_target(&self, doc: NodeId, fragment: &str) -> Option<NodeId> {
        let name = String::from_utf8_lossy(&percent_bytes(fragment)).into_owned();
        let dom = &self.page.dom;
        let find = |name: &str| dom.get_element_by_id(doc, name).or_else(|| {
            dom.descendants(doc)
                .find(|&n| dom.is_element(n, Namespace::Html, "a") && !name.is_empty() && dom.get_attr(n, "name") == Some(name))
        });
        find(fragment).or_else(|| find(&name))
    }

    /// Makes `target` the element `:target` matches in `doc`; `false` when it already was.
    fn set_target(&mut self, doc: NodeId, target: Option<NodeId>) -> bool {
        let dom = &mut self.page.dom;
        let is = |dom: &Dom, n: NodeId| dom.element_data(n).is_some_and(|e| e.pseudo.contains(PseudoState::TARGET));
        if target.is_some_and(|n| is(dom, n)) { return false; }
        let old = dom.descendants(doc).find(|&n| is(dom, n));
        for (node, on) in [(old, false), (target, true)] {
            if let Some(node) = node { dom.set_pseudo_state(node, PseudoState::TARGET, on); }
        }
        old.or(target).is_some()
    }

    /// `:target` after a step in the history, which goes back to an offset, not to a fragment.
    pub(crate) fn follow_target(&mut self) {
        let doc = self.page.doc;
        let target = self.page.url.fragment().and_then(|f| self.fragment_target(doc, crate::target_text::split(f).0));
        self.set_target(doc, target);
    }

    /// Scrolls the target of `#fragment` in `doc` into view, or `doc` to its top. An SVG document
    /// stays where it is: its fragment names a view of the picture.
    pub(crate) fn show_fragment(&mut self, doc: NodeId, fragment: &str, behavior: Option<bool>) {
        let (fragment, directives) = crate::target_text::split(fragment);
        let text = self.show_target_text(doc, directives);
        let target = text.or_else(|| self.fragment_target(doc, fragment));
        // Its `:target` styles may be what gives it a box.
        if self.set_target(doc, target) { self.ensure_layout_for_js(); }
        let dom = &self.page.dom;
        if dom.document_element(doc).is_some_and(|root| dom.is_element(root, Namespace::Svg, "svg")) { return; }
        match target {
            Some(node) if text.is_some() =>
                scroll_node_into_view(self, node, ScrollAlign::Center, ScrollAlign::Nearest, false, behavior, false),
            Some(node) => crate::cssom_runtime::show_target(self, node, behavior),
            None if fragment.is_empty() || percent_decoded(fragment).eq_ignore_ascii_case("top") =>
                self.scroll_document(self.frames.frame_of_doc(doc), None, behavior, false, |_| Point::ZERO),
            None => {}
        }
    }

    /// A script's fragment navigation has scrolled by the time the assignment returns.
    pub(crate) fn scroll_to_fragment(&mut self, fragment: &str) {
        self.ensure_layout_for_js();
        self.show_fragment(self.page.doc, fragment, None);
    }
}

/// `%XX` escapes undone; a fragment that is not UTF-8 after that stays as it is.
pub(crate) fn percent_decoded(text: &str) -> String {
    String::from_utf8(percent_bytes(text)).unwrap_or_else(|_| text.to_string())
}

fn percent_bytes(text: &str) -> Vec<u8> {
    let input = text.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let escape = input.get(i + 1..i + 3).filter(|_| input[i] == b'%')
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        out.push(escape.unwrap_or(input[i]));
        i += if escape.is_some() { 3 } else { 1 };
    }
    out
}
/// Text made safe to put in markup, in content and in quoted attributes.
pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
