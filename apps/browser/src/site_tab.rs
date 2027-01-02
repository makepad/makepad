#![forbid(unsafe_code)]
//! What the UI thread keeps of a tab whose page lives on its site's thread: where the page is
//! placed (`site_key`, `wire_id`), the last chrome, frame, cursor, perf samples and site health
//! the site sent, and the tab's own resources while it is hidden. Reading any of it never asks
//! the site.

use super::ConsoleEntry;
use crate::gpu_permissions::Tab3d;
use crate::media_perm::{AudioActivity, MediaPrompt};
use makepad_web_renderer::{wt, CompositorFrame, CompositorState, WebResourceStore};
use makepad_web_runtime::{CommittedFrame, PageStats, PerfFrameSample, PerfRollingStats, PerfTrace, SiteKey};
use makepad_widgets::Texture;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

/// The perf samples the HUD and the Performance pane read without asking the site.
pub(crate) const PERF_SAMPLES: usize = 120;
const CONSOLE_CAPACITY: usize = 4096;

/// What the chrome shows of the page, as the site last reported it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChromeState {
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// A navigation or stop the UI showed at once, until the site has run it: `fence` is the
/// request id of the query sent right behind the command, whose reply ends the guess.
pub(crate) struct Optimistic {
    pub fence: u64,
    pub url: Option<String>,
    pub loading: bool,
}

/// The newest committed frames' perf samples, oldest first, kept contiguous.
#[derive(Default)]
pub(crate) struct TabPerf {
    samples: VecDeque<PerfFrameSample>,
    pub stats: PerfRollingStats,
    pub revision: u64,
    pub recording: bool,
    pub last_trace: Option<Arc<PerfTrace>>,
}

impl TabPerf {
    /// A frame's sample: a late revision of the newest frame replaces it.
    pub fn push(&mut self, sample: PerfFrameSample, stats: PerfRollingStats) {
        if self.samples.back().is_some_and(|last| last.frame_seq == sample.frame_seq) {
            self.samples.pop_back();
        } else if self.samples.len() == PERF_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        self.samples.make_contiguous();
        self.stats = stats;
        self.revision += 1;
    }

    pub fn samples(&self) -> &[PerfFrameSample] {
        self.samples.as_slices().0
    }
}

/// What the compositor keeps of a committed frame (shared lists and plans, no copies).
pub(crate) fn compositor_frame(frame: &CommittedFrame) -> CompositorFrame {
    CompositorFrame {
        frame_rev: frame.frame_rev,
        doc_incarnation: frame.doc_incarnation, clip_rect: frame.clip_rect,
        embedded_surfaces: frame.embedded_surfaces.clone(),
        nav_epoch: frame.nav_epoch, cycle_id: frame.cycle_id, structure_gen: frame.structure_gen,
        ack_scroll_seq: frame.ack_scroll_seq, ack_wheel_seq: frame.ack_wheel_seq, viewport: frame.viewport, dpi: frame.dpi,
        scroll_offset: frame.scroll_offset, content_size: frame.content_size, min_scroll: frame.min_scroll,
        can_shift_scroll: frame.can_shift_scroll, overscan_rect: frame.overscan_rect,
        non_passive_wheel_rects: frame.non_passive_wheel_rects.clone(),
        nested_scroll_rects: frame.nested_scroll_rects.clone(),
        shift_plan: frame.shift_plan.clone(), display_list: frame.display_list.clone(),
    }
}

/// The frame an OS accessibility snapshot was taken from.
pub(crate) type FrameKey = (u64, u64, (u32, u32), (u32, u32), (u32, u32));

pub(crate) fn frame_key(frame: &CommittedFrame) -> FrameKey {
    let bits = |a: f32, b: f32| (a.to_bits(), b.to_bits());
    (frame.nav_epoch, frame.structure_gen, bits(frame.scroll_offset.x, frame.scroll_offset.y),
        bits(frame.viewport.width, frame.viewport.height), bits(frame.content_size.width, frame.content_size.height))
}

pub(crate) struct NativeTab {
    pub(crate) frame_responses: Option<Arc<makepad_web_runtime::embedded_navigation::FrameResponses>>,
    pub(super) storage_grant: Option<makepad_web_runtime::StorageGrant>,
    pub(super) focused_surface: Option<wt::SurfaceId>,
    pub(super) hovered_surface: Option<wt::SurfaceId>,
    /// The site and local point that heard the last physical wheel. A
    /// compositor-only movement leaves no receiver to continue a transaction.
    pub(super) wheel_site: Option<(wt::SurfaceId, wt::Point)>,
    pub(super) wheels: super::wheel_glide::TabWheels,
    pub(super) embedded: std::collections::HashMap<wt::SurfaceId, super::embedded_sites::ChildSite>,
    pub(super) session_storage: Arc<makepad_web_runtime::OriginStorage>,
    /// The site thread the page runs on, and the page's id there (new for every placement).
    pub(crate) site_key: SiteKey,
    pub(crate) wire_id: u64,
    /// The URL last placed or committed for this tab (used for crash/reload recovery).
    pub(crate) intended_url: String,
    pub(crate) chrome: ChromeState,
    pub(crate) history: makepad_web_runtime::History,
    pub(crate) documents: u64,
    pub(crate) navigation_command_seq: u64,
    pub(crate) traversal_target: Option<usize>,
    pub(crate) optimistic: Option<Optimistic>,
    /// A `LoadingChanged(true)` arrived since the last chrome snapshot.
    pub(crate) loading_event_seen: bool,
    pub(crate) stats: PageStats,
    pub(crate) navigation: crate::tabs::Navigation,
    pub(crate) history_visit_pending: bool,
    pub(crate) hovered_url: Option<Rc<str>>,
    pub(crate) cursor: wt::CursorKind,
    /// This tab's pictures and fonts. While the tab is shown they live in the surface.
    pub(crate) resources: WebResourceStore,
    /// The display's ends of the tab's videos: they advance pictures on display ticks while the site is busy.
    pub(crate) video_sources: std::collections::HashMap<wt::VideoHandle, Box<dyn wt::media::VideoSurfaceSource>>,
    /// The frame shown, its `scroll_offset` where the compositor scrolled it.
    pub(crate) latest_frame: Option<CommittedFrame>,
    /// The frame's list as the surface draws it (zoomed), made once when the frame arrives;
    /// `None` while the tab is shown, so the surface holds the only `Rc` and the compositor
    /// scrolls it in place.
    pub(crate) display_list: Option<Rc<wt::DisplayList>>,
    pub(crate) frame_revision: u64,
    pub(crate) perf: TabPerf,
    pub(crate) upload_us: u32,
    pub(crate) unresponsive_ms: Option<u64>,
    /// Why the page's site thread is gone; Reload places the page on a fresh one.
    pub(crate) crashed: Option<String>,
    pub(crate) needs_raf: bool,
    /// The tab's async compositor (its frame, scroll, fences and counters) while it is hidden;
    /// while it is shown it lives in the surface (`WebSurface::compositor_mut`).
    pub(crate) compositor: CompositorState,
    /// Pictures and fonts the page let go of while a frame that may draw them is shown: they go
    /// once the site's next frame is installed (or the page clears its resources).
    pub(crate) deferred_retires: Vec<makepad_web_runtime::ResourceOp>,
    /// Commands the site's inbox refused while full, retried in order on the next beat.
    pub(crate) retry: VecDeque<makepad_web_runtime::SiteCommand>,
    pub(crate) os_snapshot: Option<wt::WebA11ySnapshot>,
    pub(crate) os_key: Option<FrameKey>,
    /// Monotonic generation bumped whenever `invalidate_parts` or placement resets OS a11y state.
    pub(crate) os_gen: u64,
    pub(crate) a11y_req: Option<(u64, u64)>,
    pub(crate) last_tool_snapshot: Option<u64>,
    pub(crate) log: VecDeque<ConsoleEntry>,
    pub(crate) log_revision: u64,
    log_evicted: u64,
    /// The size and density the page was last told.
    pub(crate) viewport: Option<(f32, f32, f32)>,
    /// What this document did with 3D graphics.
    pub(crate) web3d: Tab3d,
    /// The page's live camera / microphone capture, its waiting prompt (bound to `prompt_wire`), and mute.
    pub(crate) capture: wt::rtc::ActiveCaptureState,
    pub(crate) prompt: Option<MediaPrompt>,
    pub(crate) prompt_wire: u64,
    pub(crate) muted: bool,
    /// What the page does with sound now (the runtime's audio signals).
    pub(crate) audio: AudioActivity,
    /// The page zoom (`crate::zoom`), kept across navigations.
    pub(crate) zoom: f32,
    /// The document's site icon as the tab strip draws it.
    pub(crate) favicon: Option<Texture>,
    /// Bumps on news that can change what the tools show.
    pub(crate) revision: u64,
    /// Latest navigation epoch recorded for this placement by `NativeBackend::trace`.
    pub(crate) trace_nav_epoch: u64,
    /// Live resources tracked for `ResourceOp::Clear` cleanup when `NativeBackend::trace` is enabled.
    pub(crate) trace_live_resources: Vec<makepad_web_runtime::protocol_check::ResourceId>,
    /// The placement's scenes, when the browser draws pages from them (`MAKEPAD_WEB_SCENES`):
    /// see `site_scene`.
    pub(crate) scene: Option<makepad_web_renderer::SceneView>,
    /// A whole scene was asked for since the last one installed.
    pub(crate) scene_asked: bool,
}

impl NativeTab {
    pub(crate) fn new() -> Self {
        NativeTab {
            frame_responses: None, storage_grant: None, focused_surface: None, hovered_surface: None, wheel_site: None, wheels: Default::default(),
            embedded: Default::default(), session_storage: Arc::default(),
            site_key: SiteKey(String::new()), wire_id: 0, intended_url: String::new(),
            history: Default::default(), documents: 0, navigation_command_seq: 0, traversal_target: None, chrome: ChromeState::default(), optimistic: None, loading_event_seen: false,
            stats: PageStats::default(), navigation: Default::default(), history_visit_pending: false,
            hovered_url: None, cursor: wt::CursorKind::Default, resources: WebResourceStore::new(), video_sources: Default::default(),
            latest_frame: None, display_list: None, frame_revision: 0, perf: TabPerf::default(), upload_us: 0,
            unresponsive_ms: None, crashed: None,
            needs_raf: false, compositor: CompositorState::default(), deferred_retires: Vec::new(), retry: VecDeque::new(),
            os_snapshot: None, os_key: None, os_gen: 0, a11y_req: None, last_tool_snapshot: None,
            log: VecDeque::new(), log_revision: 0, log_evicted: 0, viewport: None,
            web3d: Tab3d::default(), capture: Default::default(), prompt: None, prompt_wire: 0, muted: false,
            audio: AudioActivity::default(), zoom: 1.0, favicon: None, revision: 0,
            trace_nav_epoch: 0, trace_live_resources: Vec::new(),
            scene: None, scene_asked: false,
        }
    }

    /// The address the chrome shows: the one being opened until the site has taken it.
    pub(crate) fn url(&self) -> &str {
        self.optimistic.as_ref().and_then(|o| o.url.as_deref())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| if self.chrome.url.is_empty() { &self.intended_url } else { &self.chrome.url })
    }

    pub(crate) fn loading(&self) -> bool {
        self.optimistic.as_ref().map_or(self.chrome.loading, |o| o.loading)
    }

    /// The current paint items, including focused controls outside the viewport.
    /// Text and font indices remain local to each block or its list.
    pub(crate) fn paint_items(&self) -> impl Iterator<Item = &wt::DisplayItem> {
        let scene = self.scene.as_ref().filter(|v| v.shows());
        let blocks = scene.into_iter().flat_map(|view| view.compositor().culler().scene().blocks.iter());
        let list = self.latest_frame.as_ref().filter(|_| scene.is_none()).into_iter().flat_map(|f| &f.display_list.items);
        blocks.flat_map(|b| b.items.iter()).chain(list)
    }

    /// The display list as the surface draws it: scaled when the tab is zoomed, and scrolled
    /// to where the frame is shown (`latest_frame.scroll_offset`, the compositor's scroll).
    pub(crate) fn make_surface_list(&self) -> Option<Rc<wt::DisplayList>> {
        let frame = self.latest_frame.as_ref().filter(|f| !f.scene_required)?;
        let zoomed = !crate::zoom::is_default(self.zoom);
        let mut list = if zoomed { crate::zoom::zoomed_list(&frame.display_list, self.zoom) } else { (*frame.display_list).clone() };
        for &(index, opacity) in &frame.opacity {
            if let Some(wt::DisplayItem::PushOpacity(value)) = list.items.get_mut(index + usize::from(zoomed)) {
                *value = opacity;
            }
        }
        if frame.can_shift_scroll {
            makepad_web_renderer::shift_display_list_root_scroll(&mut list, &frame.shift_plan, usize::from(zoomed), frame.scroll_offset, self.zoom);
        }
        Some(Rc::new(list))
    }

    pub(crate) fn structure_gen(&self) -> u64 {
        self.latest_frame.as_ref().map_or(0, |f| f.structure_gen)
    }

    pub(crate) fn log_evicted(&self) -> u64 {
        if self.log.is_empty() { 0 } else { self.log_evicted }
    }

    pub(crate) fn append_log(&mut self, from_page: bool, level: u8, text: String) {
        if self.log.is_empty() { self.log_evicted = 0; }
        if self.log.len() == CONSOLE_CAPACITY {
            self.log.pop_front();
            self.log_evicted += 1;
        }
        self.log.push_back(ConsoleEntry { from_page, seq: self.log_revision + 1, level, text: text.into() });
        self.log_revision += 1;
    }

    /// Takes the page's OS snapshot, good until the frame it goes with is replaced.
    pub(crate) fn keep_parts(&mut self, snapshot: wt::WebA11ySnapshot) {
        self.os_key = self.latest_frame.as_ref().map(frame_key);
        self.os_snapshot = Some(snapshot);
    }

    /// Forgets the page that was placed: a new one starts on another thread (or after a crash).
    pub(crate) fn reset_document(&mut self) {
        self.wheel_site = None;
        self.wheels = Default::default();
        self.video_sources.clear();
        self.chrome = ChromeState::default();
        self.navigation_command_seq = 0;
        self.traversal_target = None;
        self.optimistic = None;
        self.latest_frame = None;
        self.display_list = None;
        self.os_snapshot = None;
        self.os_key = None;
        self.os_gen = self.os_gen.wrapping_add(1);
        self.a11y_req = None;
        self.last_tool_snapshot = None;
        self.perf = TabPerf::default();
        self.upload_us = 0;
        self.unresponsive_ms = None;
        self.crashed = None;
        self.needs_raf = false;
        self.compositor = CompositorState::default();
        self.deferred_retires.clear();
        self.retry.clear();
        self.hovered_url = None;
        self.cursor = wt::CursorKind::Default;
        self.loading_event_seen = false;
        self.history_visit_pending = false;
        self.web3d = Tab3d::default();
        self.prompt = None;
        self.prompt_wire = 0;
        self.audio = AudioActivity::default();
        self.capture = Default::default();
        self.trace_nav_epoch = 0;
        self.trace_live_resources.clear();
        self.scene = None;
        self.scene_asked = false;
    }

    /// The message the status bar shows for the page's site, if it is unwell.
    pub(crate) fn site_status(&self) -> Option<String> {
        if let Some(reason) = &self.crashed { return Some(reason.clone()); }
        self.unresponsive_ms.map(|_| "Page unresponsive — click Stop to terminate".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_reports_evictions_and_starts_fresh_after_clear() {
        let mut tab = NativeTab::new();
        for i in 0..CONSOLE_CAPACITY + 12 { tab.append_log(true, 0, i.to_string()); }
        assert_eq!(tab.log.len(), CONSOLE_CAPACITY);
        assert_eq!(tab.log.front().unwrap().seq, 13);
        assert_eq!(tab.log_evicted(), 12);
        tab.log.clear();
        assert_eq!(tab.log_evicted(), 0);
        tab.append_log(true, 0, String::new());
        assert_eq!(tab.log_evicted, 0);
    }
}
