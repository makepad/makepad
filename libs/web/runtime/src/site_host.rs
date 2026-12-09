#![forbid(unsafe_code)]
//! In-process site transport. Only the worker touches a session or measures text.

use crate::site_wire::*;
use crate::{FontHandle, PageSession, PageStats, ResourceOp, RuntimeEvent, WakeFn};
use makepad_web_types as wt;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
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
}

impl SiteTextMeasurerOps for wt::FixedTextMeasurer {
    fn put_web_font(&mut self, _: String, _: u16, _: bool, _: Arc<[u8]>) {}
    fn clear_web_fonts(&mut self) {}
}

pub trait SiteTransport: Send {
    /// Enqueues work. A full inbox returns `Busy` so the compositor can retry.
    fn send(&self, cmd: SiteCommand) -> Result<(), SiteError>;
    fn try_recv(&self) -> Option<SiteEvent>;
    /// Cold-path request. Asynchronous events remain available to the compositor.
    fn query_sync(&self, tab_id: u64, query: SiteQuery, timeout: Duration) -> Result<SiteReply, SiteError>;
    /// Interrupts active JavaScript even when the worker cannot drain its inbox.
    fn terminate(&self);
    fn is_alive(&self) -> bool;
}

#[derive(Clone)]
pub struct SiteTransportConfig {
    pub unresponsive_threshold: Duration,
    pub stack_size: usize,
    pub site_key: SiteKey,
    pub services: BrowserServicesHandle,
    pub ui_wake: Option<WakeFn>,
}

impl SiteTransportConfig {
    pub fn new(site_key: SiteKey, services: BrowserServicesHandle) -> Self {
        Self { site_key, services, ui_wake: None, unresponsive_threshold: Duration::from_secs(3),
            stack_size: 8 * 1024 * 1024 }
    }
}

impl Default for SiteTransportConfig {
    fn default() -> Self {
        Self::new(SiteKey::from_url("about:blank"), BrowserServicesHandle::from_config(Default::default()))
    }
}

// Backpressure is reported synchronously so a caller can retain its command and retry.
const INBOX_CAPACITY: usize = 256;

struct Request {
    cmd: SiteCommand,
    // Direct queries have their own caller-supplied ID space and always reply on the uplink.
    sync: bool,
}

#[derive(Default)]
struct InboxState {
    commands: Vec<Request>,
    wake_tabs: HashSet<u64>,
    aborts: HashMap<u64, Arc<AtomicBool>>,
    // A close can arrive while OpenTab is still constructing the new session.
    pending_closes: HashMap<u64, usize>,
    pending_queries: HashMap<u64, mpsc::Sender<SiteReply>>,
    next_id: u64,
    crash: Option<String>,
}

struct Shared {
    inbox: Mutex<InboxState>,
    ready: Condvar,
    watch: Condvar,
    terminated: AtomicBool,
    turn_tab_id: AtomicU64,
    turn_started_ns: AtomicU64,
    clock: Instant,
    events: mpsc::Sender<SiteEvent>,
    ui_wake: Option<WakeFn>,
}

impl Shared {
    fn now_ns(&self) -> u64 { self.clock.elapsed().as_nanos() as u64 + 1 }

    fn emit(&self, event: SiteEvent) { let _ = self.events.send(event); }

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
        self.watch.notify_all();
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

    fn turn(&self, tab_id: u64, run: impl FnOnce()) {
        {
            let _guard = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            if self.terminated.load(Ordering::Acquire) { return; }
            self.turn_tab_id.store(tab_id, Ordering::Relaxed);
            self.turn_started_ns.store(self.now_ns(), Ordering::Release);
            self.watch.notify_one();
        }
        let result = catch_unwind(AssertUnwindSafe(run));
        {
            let _guard = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            self.turn_started_ns.store(0, Ordering::Release);
            self.watch.notify_one();
        }
        if let Err(payload) = result {
            let reason = payload.downcast_ref::<String>().cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "site worker panicked".into());
            self.stop(Some(reason.clone()));
            self.emit(SiteEvent::Crashed { tab_id, reason });
            self.wake_ui();
        }
    }

    fn watchdog(&self, threshold: Duration) {
        let mut warned = 0;
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        while !self.terminated.load(Ordering::Acquire) {
            let start = self.turn_started_ns.load(Ordering::Acquire);
            if start == 0 || start == warned {
                inbox = self.watch.wait(inbox).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let elapsed = Duration::from_nanos(self.now_ns().saturating_sub(start));
            if elapsed < threshold {
                inbox = self.watch.wait_timeout(inbox, threshold - elapsed).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            warned = start;
            let tab_id = self.turn_tab_id.load(Ordering::Relaxed);
            self.emit(SiteEvent::Unresponsive { tab_id, elapsed_ms: elapsed.as_millis() as u64 });
            drop(inbox);
            self.wake_ui();
            inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub struct ThreadSiteTransport {
    shared: Arc<Shared>,
    events: Mutex<mpsc::Receiver<SiteEvent>>,
    worker: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
}

impl ThreadSiteTransport {
    pub fn spawn(config: SiteTransportConfig, measurer: Box<dyn SiteTextMeasurerOps>) -> Result<Self, SiteError> {
        let (events, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            inbox: Mutex::default(), ready: Condvar::new(), watch: Condvar::new(),
            terminated: AtomicBool::new(false), turn_tab_id: AtomicU64::new(0),
            turn_started_ns: AtomicU64::new(0), clock: Instant::now(), events, ui_wake: config.ui_wake,
        });
        let mut transport = Self { shared: shared.clone(), events: Mutex::new(receiver), worker: None, watchdog: None };
        let watch = shared.clone();
        let name = format!("site-{}", config.site_key.0);
        transport.watchdog = Some(thread::Builder::new().name(format!("{name}-watchdog"))
            .spawn(move || watch.watchdog(config.unresponsive_threshold)).map_err(|e| SiteError::Crashed(e.to_string()))?);
        transport.worker = Some(thread::Builder::new().name(name).stack_size(config.stack_size)
            .spawn(move || SiteWorker::new(shared, config.services, measurer).run())
            .map_err(|e| SiteError::Crashed(e.to_string()))?);
        Ok(transport)
    }

    pub fn new(site_key: SiteKey, services: BrowserServicesHandle, measurer: Box<dyn SiteTextMeasurerOps>) -> Result<Self, SiteError> {
        Self::spawn(SiteTransportConfig::new(site_key, services), measurer)
    }
}

/// Which of the commands only the newest counts (a tab's scroll, its render opportunity).
fn latest_wins(cmd: &SiteCommand) -> Option<(u64, bool)> {
    match cmd {
        SiteCommand::SyncScroll { tab_id, .. } => Some((*tab_id, false)),
        SiteCommand::RenderOpportunity { tab_id, .. } => Some((*tab_id, true)),
        _ => None,
    }
}

/// Takes out of the inbox the command `cmd` supersedes (the last of its kind for its tab after
/// the last barrier), so `cmd` goes in at the tail: `Render1, Scroll1, Render2` keeps
/// `Scroll1, Render2`, the order `coalesce` keeps too.
fn coalesce_tail(commands: &mut Vec<Request>, cmd: &SiteCommand) {
    let Some(key) = latest_wins(cmd) else { return };
    for i in (0..commands.len()).rev() {
        match latest_wins(&commands[i].cmd) {
            Some(k) if k == key => { commands.remove(i); return; }
            Some(_) => {}
            None if commands[i].cmd.tab_id().is_none_or(|id| id == key.0) => return,
            None => {}
        }
    }
}

impl SiteTransport for ThreadSiteTransport {
    fn send(&self, cmd: SiteCommand) -> Result<(), SiteError> {
        if matches!(cmd, SiteCommand::Terminate) { self.terminate(); return Ok(()); }
        let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if self.shared.terminated.load(Ordering::Acquire) {
            return Err(Shared::stopped_error(&inbox));
        }
        if let SiteCommand::CloseTab { tab_id } = &cmd {
            *inbox.pending_closes.entry(*tab_id).or_default() += 1;
            if let Some(flag) = inbox.aborts.get(tab_id) { flag.store(true, Ordering::Release); }
            inbox.commands.push(Request { cmd, sync: false });
            self.shared.ready.notify_one();
            return Ok(());
        }
        coalesce_tail(&mut inbox.commands, &cmd);
        self.shared.check_capacity(&inbox)?;
        inbox.commands.push(Request { cmd, sync: false });
        self.shared.ready.notify_one();
        Ok(())
    }

    fn try_recv(&self) -> Option<SiteEvent> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).try_recv().ok()
    }

    fn query_sync(&self, tab_id: u64, query: SiteQuery, timeout: Duration) -> Result<SiteReply, SiteError> {
        let (tx, rx) = mpsc::channel();
        let req_id = {
            let mut inbox = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.check_capacity(&inbox)?;
            inbox.next_id = inbox.next_id.wrapping_add(1);
            let req_id = inbox.next_id;
            inbox.pending_queries.insert(req_id, tx);
            inbox.commands.push(Request { cmd: SiteCommand::Query { req_id, tab_id, query }, sync: true });
            self.shared.ready.notify_one();
            req_id
        };
        match rx.recv_timeout(timeout) {
            Ok(SiteReply::Error(error)) => Err(error),
            Ok(reply) => Ok(reply),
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
}

impl Drop for ThreadSiteTransport {
    fn drop(&mut self) {
        self.terminate();
        for thread in [self.worker.take(), self.watchdog.take()].into_iter().flatten() {
            if thread.thread().id() != thread::current().id() { let _ = thread.join(); }
        }
    }
}

impl SiteCommand {
    fn tab_id(&self) -> Option<u64> {
        use SiteCommand::*;
        match self {
            OpenTab { tab_id, .. } | CloseTab { tab_id } | OpenFrom { tab_id, .. } | Replace { tab_id, .. }
            | Page { tab_id, .. } | Resize { tab_id, .. } | SetVisible { tab_id, .. }
            | SetScrollGestureActive { tab_id, .. } | SyncScroll { tab_id, .. } | Wheel { tab_id, .. } | RenderOpportunity { tab_id, .. }
            | SetPerfMonitoring { tab_id, .. } | Query { tab_id, .. } => Some(*tab_id),
            FontsChanged { .. } | SetTimezone { .. } | Terminate => None,
        }
    }
}

fn coalesce(commands: &mut Vec<Request>) {
    if commands.len() < 2 { return; }
    // At their last positions, so scroll vs render ordering survives. Queries, input,
    // navigation and lifecycle commands are barriers that may observe the preceding state.
    let mut seen = HashSet::new();
    commands.reverse();
    commands.retain(|request| match latest_wins(&request.cmd) {
        Some(key) => seen.insert(key),
        None => {
            if let Some(id) = request.cmd.tab_id() {
                seen.remove(&(id, false));
                seen.remove(&(id, true));
            } else { seen.clear(); }
            true
        }
    });
    commands.reverse();
}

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
/// and the elements carrying an `onwheel`/`onmousewheel` attribute per DOM generation (an
/// O(DOM) walk).
#[derive(Default)]
struct ScrollRegions {
    plan: Option<(u64, Arc<makepad_web_paint::ScrollShiftPlan>)>,
    nested: Option<((u64, u64), Vec<makepad_web_paint::NestedScrollRect>)>,
    onwheel_attr: Option<((u64, u64), Vec<makepad_web_dom::NodeId>)>,
}

impl ScrollRegions {
    /// `(can_shift_scroll, overscan_rect, shift_plan)` for `list`, the frame just built.
    fn shift(&mut self, s: &PageSession, list: &wt::DisplayList) -> (bool, wt::Rect, Arc<makepad_web_paint::ScrollShiftPlan>) {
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
        (win.can_compositor_shift(), win.window_rect, plan)
    }

    fn nested(&mut self, s: &PageSession) -> Vec<makepad_web_paint::NestedScrollRect> {
        let key = (s.document, s.host.paint_cache.paint_gen);
        match &self.nested {
            Some((at, rects)) if *at == key => rects.clone(),
            _ => self.nested.insert((key, makepad_web_paint::collect_nested_scroll_rects(s.paint_tree()))).1.clone(),
        }
    }

    /// Where a wheel goes to the page rather than the compositor (viewport CSS px): over the
    /// boxes of the elements a non-passive wheel listener or an `onwheel` attribute may cancel
    /// it on, in the document, its frames' documents and their shadow trees; the whole viewport
    /// for one on the page's window, document, root or body. Nothing for passive listeners.
    fn non_passive(&mut self, s: &PageSession, viewport: wt::Size) -> Vec<wt::Rect> {
        let (h, dom) = (&s.host, s.dom());
        let key = (s.document, dom.generation());
        if self.onwheel_attr.as_ref().is_none_or(|(at, _)| *at != key) {
            // Every frame's document: the ones not shown are left out by `wheel_targets`.
            let mut roots: Vec<_> = h.frames.by_iframe.values().map(|f| f.doc).chain([h.page.doc]).collect();
            let mut nodes = Vec::new();
            while let Some(root) = roots.pop() {
                for n in dom.descendants(root) {
                    if dom.has_attr(n, "onwheel") || dom.has_attr(n, "onmousewheel") { nodes.push(n); }
                    roots.extend(dom.shadow_root(n));
                }
            }
            self.onwheel_attr = Some((key, nodes));
        }
        let attrs = self.onwheel_attr.as_ref().map_or(&[][..], |(_, nodes)| nodes.as_slice());
        let attrs = crate::scroll_fast::wheel_targets(h, attrs.iter().map(|&n| crate::events_js::EventTargetKey::Node(n)));
        let targets = h.events.non_passive_wheel_targets(h).merge(attrs);
        crate::scroll_fast::non_passive_wheel_rects(h, &targets, viewport)
    }
}

struct TabState {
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
    last_render: Option<(bool, Option<u64>)>,
    last_stats: Option<PageStats>,
    regions: ScrollRegions,
}

impl TabState {
    fn new(session: PageSession) -> Self {
        Self { session, visible: true, scroll_seq: 0, wheel_seq: 0, cycle_id: 0, render_ack: false, deadline: None,
            fonts: Vec::new(), needs_font_reflow: false, last_frame: None, last_render: None, last_stats: None,
            regions: ScrollRegions::default() }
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
                    italic: *italic, data: Arc::from(sfnt_bytes.as_slice()) };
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
        let mut chrome = self.last_stats != Some(self.session.stats());
        let mut wake = false;
        let mut fonts_changed = false;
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
        if has_resources {
            shared.emit(SiteEvent::Resources { tab_id: id, ops });
            wake = true;
        }
        let session = &mut self.session;
        let mut submit_frame = list.is_some() || ack;
        if let Some(list) = list {
            let scroll = session.paint_tree().viewport_scroll;
            let viewport = list.viewport;
            // The compositor scrolls this list by itself inside the window the paint cache built.
            let (can_shift_scroll, overscan_rect, shift_plan) = self.regions.shift(session, &list);
            let (structure_gen, content_size) = (session.frame_structure_gen(), list.content_size);
            // A list only scrolled in its window is the one the compositor holds: it moves it itself.
            let display_list = match &self.last_frame {
                Some(f) if !has_resources && f.scroll_offset != scroll && f.nav_epoch == session.document
                    && f.structure_gen == structure_gen && f.can_shift_scroll && can_shift_scroll
                    && f.overscan_rect == overscan_rect && Arc::ptr_eq(&f.shift_plan, &shift_plan) => f.display_list.clone(),
                _ => Arc::new(list),
            };
            self.last_frame = Some(CommittedFrame {
                tab_id: id, nav_epoch: session.document, cycle_id: self.cycle_id,
                structure_gen, ack_scroll_seq: self.scroll_seq, ack_wheel_seq: self.wheel_seq,
                viewport, dpi: session.host.dpi, scroll_offset: scroll, content_size,
                min_scroll: makepad_web_paint::root_scroll_bounds(session.paint_tree()).0,
                can_shift_scroll, overscan_rect, shift_plan,
                non_passive_wheel_rects: self.regions.non_passive(session, viewport),
                nested_scroll_rects: self.regions.nested(session),
                display_list,
                perf: None,
            });
        } else if cleared_resources {
            self.last_frame = None;
        } else if let Some(frame) = self.last_frame.as_mut().filter(|f| f.nav_epoch == session.document) {
            // A wheel listener added, or an inner scroller moved, without new pixels still has
            // to reach the compositor before its next wheel.
            let wheel = self.regions.non_passive(session, frame.viewport);
            let nested = self.regions.nested(session);
            if frame.non_passive_wheel_rects != wheel || frame.nested_scroll_rects != nested {
                (frame.non_passive_wheel_rects, frame.nested_scroll_rects) = (wheel, nested);
                submit_frame = true;
            }
        }
        let mut answered = false;
        if submit_frame {
            if let Some(frame) = self.last_frame.as_mut().filter(|f| f.nav_epoch == session.document) {
                frame.cycle_id = self.cycle_id;
                frame.ack_scroll_seq = self.scroll_seq;
                frame.ack_wheel_seq = self.wheel_seq;
                frame.perf = session.host.sub.devtools.active().then(|| session.devtools_perf_rolling())
                    .and_then(|(samples, stats)| samples.last().map(|sample| (sample.clone(), stats)));
                shared.emit(SiteEvent::Frame(frame.clone()));
                (answered, wake) = (true, true);
            }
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
        let timer = if self.needs_font_reflow { Some(Duration::ZERO) } else { session.next_wakeup() };
        self.deadline = timer.and_then(|d| Instant::now().checked_add(d));
        let render = (self.visible && session.has_pending_raf(), timer.map(|d| d.as_millis() as u64));
        if self.last_render != Some(render) || ack {
            self.last_render = Some(render);
            shared.emit(SiteEvent::NeedsRender { tab_id: id, has_raf: render.0, next_wakeup_ms: render.1 });
            wake = true;
        }
        if wake { shared.wake_ui(); }
    }
}

struct SiteWorker {
    shared: Arc<Shared>,
    services: BrowserServicesHandle,
    tabs: HashMap<u64, TabState>,
    measurer: Box<dyn SiteTextMeasurerOps>,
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
    fn new(shared: Arc<Shared>, services: BrowserServicesHandle, measurer: Box<dyn SiteTextMeasurerOps>) -> Self {
        Self { shared, services, tabs: HashMap::new(), measurer, font_tab: None, generation: None }
    }

    fn run(mut self) {
        let shared = self.shared.clone();
        let _guard = RunGuard(&shared);
        loop {
            let deadline = self.tabs.values().filter_map(|tab| tab.deadline).min();
            let (mut commands, mut wake_tabs) = {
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
            coalesce(&mut commands);
            for request in commands {
                if shared.terminated.load(Ordering::Acquire) { return; }
                if let Some(id) = request.cmd.tab_id() {
                    shared.turn(id, || self.command(id, request));
                } else {
                    shared.turn(0, || self.broadcast(request.cmd));
                }
            }
            if shared.terminated.load(Ordering::Acquire) { return; }
            let now = Instant::now();
            wake_tabs.extend(self.tabs.iter().filter(|(_, t)| t.deadline.is_some_and(|d| d <= now)).map(|(&id, _)| id));
            for id in wake_tabs {
                if shared.terminated.load(Ordering::Acquire) { return; }
                shared.turn(id, || {
                    self.activate_fonts(id);
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        let m = self.measurer.as_mut();
                        tab.needs_font_reflow = false;
                        let events = tab.session.poll(m);
                        tab.publish(id, events, false, m, &shared);
                    }
                });
            }
        }
    }

    fn broadcast(&mut self, cmd: SiteCommand) {
        match cmd {
            SiteCommand::FontsChanged { generation } => {
                let changed = self.measurer.sync_generation();
                if self.generation.replace(generation) != Some(generation) || changed {
                    for tab in self.tabs.values_mut() {
                        tab.session.invalidate_fonts();
                        tab.needs_font_reflow = true;
                        tab.deadline = Some(Instant::now());
                    }
                }
            }
            SiteCommand::SetTimezone { timezone } => {
                for tab in self.tabs.values_mut() { tab.session.set_timezone(timezone.clone()); }
                self.services.timezone = timezone;
            }
            _ => unreachable!("only site-wide commands are broadcast"),
        }
    }

    fn activate_fonts(&mut self, id: u64) {
        if self.font_tab == Some(id) { return; }
        let Some(next) = self.tabs.get(&id) else { return };
        let had_faces = self.font_tab.and_then(|id| self.tabs.get(&id)).is_some_and(|tab| !tab.fonts.is_empty());
        if had_faces || !next.fonts.is_empty() { next.restore_fonts(self.measurer.as_mut()); }
        self.font_tab = Some(id);
    }

    fn reply(&self, req_id: u64, reply: SiteReply, sync: bool) {
        if sync {
            let sender = self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).pending_queries.remove(&req_id);
            if let Some(sender) = sender { let _ = sender.send(reply); }
        } else {
            self.shared.emit(SiteEvent::QueryReply { req_id, reply });
            self.shared.wake_ui();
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
                self.measurer.clear_web_fonts();
                self.font_tab = None;
            }
            self.tabs.remove(&id);
            return;
        }
        if let OpenTab { viewport, .. } = &request.cmd {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.tabs.entry(id) {
                let mut config = self.services.config.clone();
                config.wake = Some(self.shared.site_wake(id));
                let mut session = PageSession::new(*viewport, config);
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
        self.activate_fonts(id);
        let Some(tab) = self.tabs.get_mut(&id) else {
            if let Query { req_id, .. } = request.cmd {
                self.reply(req_id, SiteReply::Error(SiteError::TabNotFound(id)), request.sync);
            }
            return;
        };
        let m = self.measurer.as_mut();
        let s = &mut tab.session;
        let mut ack = false;
        let events = match request.cmd {
            OpenTab { url, viewport, dpi, dark, .. } => {
                s.resize(viewport.width, viewport.height, dpi);
                let mut events = s.handle_command(wt::PageCommand::SetDarkMode(dark), m);
                events.extend(s.handle_command(wt::PageCommand::Navigate { url }, m));
                events
            }
            OpenFrom { url, initiator, .. } => s.open_from(&url, initiator, m),
            Replace { url, .. } => s.replace(&url, m),
            Page { cmd, .. } => s.handle_command(cmd, m),
            Resize { width, height, dpi, .. } => s.handle_command(wt::PageCommand::Input(
                wt::WebInputEvent::Resize { width, height, dpi }), m),
            SetVisible { visible, .. } => {
                tab.visible = visible;
                s.set_visibility(visible, m)
            }
            SetScrollGestureActive { active, .. } => s.set_scroll_gesture_active(active, m),
            SyncScroll { nav_epoch, scroll_seq, x, y, .. } => {
                if scroll_seq < tab.scroll_seq { return; }
                tab.scroll_seq = scroll_seq;
                ack = true;
                // A scroll of the document before a navigation only advances the sequence.
                if nav_epoch != 0 && nav_epoch != s.document { Vec::new() } else { compositor_scroll(s, x, y, m) }
            }
            Wheel { wheel_seq, x, y, dx, dy, .. } => {
                tab.wheel_seq = tab.wheel_seq.max(wheel_seq);
                ack = true;
                s.handle_command(wt::PageCommand::Input(wt::WebInputEvent::Wheel { x, y, dx, dy }), m)
            }
            RenderOpportunity { cycle_id, .. } => {
                if !tab.visible || cycle_id < tab.cycle_id {
                    // Passed by, still answered: the compositor has one cycle out at a time.
                    self.shared.emit(SiteEvent::RenderAck { tab_id: id, nav_epoch: s.document, cycle_id });
                    return self.shared.wake_ui();
                }
                tab.cycle_id = cycle_id;
                (ack, tab.render_ack) = (true, true);
                s.tick(true, m)
            }
            SetPerfMonitoring { enabled, .. } => {
                s.devtools_set_perf_monitoring(enabled);
                Vec::new()
            }
            Query { req_id, query, .. } => {
                if request.sync && !self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).pending_queries.contains_key(&req_id) { return; }
                let mut events = Vec::new();
                let reply = answer(s, query, m, &mut events);
                tab.publish(id, events, false, m, &self.shared);
                self.reply(req_id, reply, request.sync);
                return;
            }
            CloseTab { .. } | FontsChanged { .. } | SetTimezone { .. } | Terminate => unreachable!(),
        };
        tab.publish(id, events, ack, m, &self.shared);
    }
}

/// The page takes the compositor's scroll: the viewport moves (one `scroll` event), then the
/// hover follows the pointer, as after a wheel the page scrolled itself (deferred to the end
/// of a scroll gesture).
fn compositor_scroll(s: &mut PageSession, x: f32, y: f32, m: &mut dyn wt::TextMeasurer) -> Vec<RuntimeEvent> {
    let before = s.paint_tree().viewport_scroll;
    let mut events = s.scroll_viewport_to(x, y, m);
    if s.paint_tree().viewport_scroll != before {
        if s.host.input.scroll_gesture_active {
            s.host.input.hover_deferred = true;
        } else if let Some(p) = s.host.input.last_pointer() {
            s.pointer(p, &mut events);
            s.settle(m, &mut events);
        }
    }
    events
}

fn answer(s: &mut PageSession, query: SiteQuery, m: &mut dyn wt::TextMeasurer, events: &mut Vec<RuntimeEvent>) -> SiteReply {
    use SiteQuery as Q;
    use SiteReply as R;
    match query {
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
        Q::FindInPage { query } => R::FindInPage(find_rects(s, m, &query)),
        Q::A11ySnapshot { filter } => R::A11ySnapshot(s.a11y_snapshot(&filter, m)),
        Q::A11yDiff { since_snapshot_id, filter } => R::A11yDiff(s.a11y_diff(since_snapshot_id, &filter, m)),
        Q::A11yPageState => R::A11yPageState(s.a11y_page_state()),
        Q::A11yNetworkTail { limit, only_errors, since_id } => R::A11yNetworkTail(s.a11y_network_tail(limit, only_errors, since_id)),
        Q::A11ySettleStatus => R::A11ySettleStatus(s.a11y_settle_status()),
        Q::A11yCheckCondition { condition, options } => R::A11yCheckCondition(s.a11y_check_condition(&condition, &options, m)),
        Q::A11yExecute { action } => {
            let (result, changes) = s.a11y_execute(&action, m);
            *events = changes;
            R::A11yExecute(result)
        }
        Q::A11yExecuteBatch { actions, stop_on_error, stop_on_navigation, return_diff } => {
            let (result, changes) = s.a11y_execute_batch(&actions, stop_on_error, stop_on_navigation, return_diff, m);
            *events = changes;
            R::A11yExecuteBatch(result)
        }
        Q::A11yRegisterPermissionPrompt { prompt } => { s.a11y_register_permission_prompt(prompt); R::Done }
        Q::A11yClearPermissionPrompt { prompt_id } => { s.a11y_clear_permission_prompt(prompt_id); R::Done }
        Q::Custom { kind, payload } => R::Custom { kind, payload },
    }
}

fn find_rects(s: &PageSession, m: &mut dyn wt::TextMeasurer, query: &str) -> Vec<wt::Rect> {
    let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
    let query: Vec<char> = query.chars().map(fold).collect();
    let mut out = Vec::new();
    if query.is_empty() { return out; }
    let tree = s.paint_tree();
    for item in tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items) {
        let makepad_web_layout::LineItem::Text(frag) = item else { continue };
        let folded: Vec<char> = frag.text.chars().map(fold).collect();
        let mut matches = folded.windows(query.len()).enumerate().filter(|(_, window)| *window == query);
        let Some(first) = matches.next() else { continue };
        let font = tree.fragment_font(frag);
        let full = m.measure_width(font, &frag.text);
        let scale = if full > 0. && frag.rect.width > 0. { frag.rect.width / full } else { 1. };
        let mut offsets: Vec<usize> = frag.text.char_indices().map(|(i, _)| i).collect();
        offsets.push(frag.text.len());
        let mut next = 0;
        for (start, _) in std::iter::once(first).chain(matches) {
            if start < next { continue; }
            next = start + query.len();
            let x = m.measure_width(font, &frag.text[..offsets[start]]) * scale;
            let w = m.measure_width(font, &frag.text[offsets[start]..offsets[next]]) * scale;
            out.push(wt::Rect::new(frag.rect.x + x, frag.rect.y, w, frag.rect.height));
        }
    }
    out
}

#[cfg(test)]
#[path = "site_host_tests.rs"]
mod site_host_tests;
