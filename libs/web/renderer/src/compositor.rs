#![forbid(unsafe_code)]
//! The browser's async compositor for one tab: it scrolls the page's last committed display
//! list by itself, on the UI thread, while the page's site thread is busy.
//!
//! A committed frame covers more of the document than the viewport (`overscan_rect`) and says
//! which of its items follow the root scroll (`shift_plan`). A wheel that no page listener may
//! cancel moves the innermost promoted scrollport first. Residual deltas move [`CompositorState::local_scroll`]
//! inside that rectangle at once; the host shifts the shown list there and tells the site with
//! a `SyncScroll` numbered `latest_scroll_seq`. Past the rectangle the list shows the nearest
//! scroll it covers ([`CompositorState::displayed_scroll`]) until the site's next frame. A frame
//! the site commits later says which scroll it took in (`ack_scroll_seq`): an older one is
//! shown shifted toward the compositor's scroll, never back past what is shown; one that took
//! in every scroll is the truth, which is how a page's own `window.scrollTo()` reaches the
//! screen. A wheel left to the page is numbered too (`pending_wheel_seq`): until a frame took
//! it in (`ack_wheel_seq`), the inner scrollers' offsets are stale, so every wheel over one
//! goes to the page.
//!
//! It also keeps the page's own frame clock ([`PageFrameClock`]): when the page's frames put new
//! pixels on screen, which is what a frame-rate meter of the page reads.
//!
//! Promoted scrollports take wheels locally inside their recorded coverage. Hosts synchronize
//! their offsets separately from the root. Legacy frames carry only fallback rectangles.
//! Cost: a wheel visits scrollport paths and wheel regions. A structure change indexes the
//! promoted scopes once. A root-only commit takes constant time. A page frame
//! O(1) amortized, its stats O(frames in the window). Nothing here waits on the site.
//!
//! [`SceneCompositor`] is the same compositor over a committed scene instead of a list. It
//! shifts nothing: scrolling and animation are values the scene's geometry is evaluated at.

use crate::scene_cull::{CommitRefusal, CulledScene, Installed, SceneCuller};
use crate::scroll_state::{ScrollState, SiteWheel, WheelPlan};
use crate::wt;
use makepad_web_paint::{SceneOverrides, SceneSpatial, WheelDelta};
use wt::display_list::{CompositorAnimTrack, CompositorLayerSlot, CompositorValue, TimelineBinding};
pub use makepad_web_paint::{shift_display_list_root_scroll, NestedScrollRect, ScrollShiftPlan};
pub use makepad_web_paint::{LayerProperty, LayerSlot, LayoutNodeId, ScrollLayer};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A site's committed frame as the compositor keeps it, in the page's CSS px.
#[derive(Clone, Debug, Default)]
pub struct CompositorFrame {
    pub frame_rev: u64,
    pub doc_incarnation: u64,
    pub clip_rect: wt::Rect,
    pub embedded_surfaces: Vec<wt::EmbeddedSurfacePlacement>,
    pub nav_epoch: u64,
    pub cycle_id: u64,
    pub structure_gen: u64,
    pub ack_scroll_seq: u64,
    pub ack_wheel_seq: u64,
    pub viewport: wt::Size,
    pub dpi: f32,
    pub scroll_offset: wt::Point,
    pub content_size: wt::Size,
    /// The root's smallest scroll: negative on an axis whose overflow grows to the left or up.
    pub min_scroll: wt::Point,
    pub can_shift_scroll: bool,
    pub overscan_rect: wt::Rect,
    pub non_passive_wheel_rects: Vec<wt::Rect>,
    pub nested_scroll_rects: Vec<NestedScrollRect>,
    pub shift_plan: Arc<ScrollShiftPlan>,
    pub display_list: Arc<wt::DisplayList>,
}

impl CompositorFrame {
    /// The root scroll range `(min, max)` of the document: `[0, extent]` on an axis, or
    /// `[-extent, 0]` where its overflow grows to the left or up (right-to-left,
    /// `vertical-rl`, reversed flex).
    pub fn scroll_bounds(&self) -> (wt::Point, wt::Point) {
        let min = self.min_scroll;
        let port = self.display_list.scrollbars.port(self.viewport);
        (min, wt::Point::new(min.x + (self.content_size.width - port.width).max(0.0),
            min.y + (self.content_size.height - port.height).max(0.0)))
    }

    /// `scroll` held inside [`Self::scroll_bounds`].
    pub fn clamp_scroll(&self, scroll: wt::Point) -> wt::Point {
        let (min, max) = self.scroll_bounds();
        wt::Point::new(scroll.x.clamp(min.x, max.x), scroll.y.clamp(min.y, max.y))
    }

    /// Whether the viewport scrolled to `scroll` lies inside the covered rectangle.
    pub fn covers(&self, scroll: wt::Point) -> bool {
        let r = self.overscan_rect;
        scroll.x >= r.x && scroll.y >= r.y
            && scroll.x + self.viewport.width <= r.right() + 0.5
            && scroll.y + self.viewport.height <= r.bottom() + 0.5
    }

    /// The covered scroll nearest to `scroll`.
    pub fn clamp_covered(&self, scroll: wt::Point) -> wt::Point {
        let r = self.overscan_rect;
        let axis = |v: f32, lo: f32, len: f32, view: f32| v.min(lo + len - view).max(lo);
        wt::Point::new(axis(scroll.x, r.x, r.width, self.viewport.width), axis(scroll.y, r.y, r.height, self.viewport.height))
    }

    /// Whether a wheel at `at` (viewport CSS px, the list shown at root scroll `shown`) may land
    /// on a box whose wheel listener can cancel it.
    ///
    /// Invariant: `non_passive_wheel_rects` are viewport-relative rects at the frame's own
    /// `scroll_offset`, clipped to the frame's overscan window (`scroll_fast::non_passive_wheel_rects`).
    /// Shown at `shown`, a box that moves with the root scroll is `shown - scroll_offset` further
    /// up and left. A whole-viewport rect (`NonPassiveWheelTargets::FullViewport`, or full-screen
    /// window/document listener) covers the viewport at every scroll. The rects do not say which
    /// boxes are viewport-fixed or root-sticky, so in a frame that has any, a rect covers all it
    /// swept, from where it was to where it moved: a fixed box stays put and a sticky one stays in
    /// between. A scroll that is not finite leaves every rect's wheel to the page.
    fn non_passive_wheel_at(&self, at: wt::Point, shown: wt::Point) -> bool {
        if self.non_passive_wheel_rects.is_empty() {
            return false;
        }
        let (dx, dy) = (shown.x - self.scroll_offset.x, shown.y - self.scroll_offset.y);
        if !(dx.is_finite() && dy.is_finite()) {
            return true;
        }
        let view = self.viewport;
        let whole = |r: &wt::Rect| r.x <= 0.0 && r.y <= 0.0 && r.right() >= view.width - 0.5 && r.bottom() >= view.height - 0.5;
        let pinned = !self.shift_plan.fixed_indices.is_empty() || !self.shift_plan.sticky_slots.is_empty();
        // One axis of a finite rect, `lo..hi` at the frame's scroll, moved by `-d`.
        let axis = |p: f32, lo: f32, hi: f32, d: f32| {
            let (from, to) = if pinned { ((lo - d).min(lo), (hi - d).max(hi)) } else { (lo - d, hi - d) };
            p >= from && p <= to
        };
        self.non_passive_wheel_rects.iter().any(|r| {
            if whole(r) {
                at.x >= r.x && at.x <= r.right() && at.y >= r.y && at.y <= r.bottom()
            } else {
                axis(at.x, r.x, r.right(), dx) && axis(at.y, r.y, r.bottom(), dy)
            }
        })
    }

    /// Whether a viewport at `next` has used up half of the covered rectangle's margin on a
    /// side where the document goes on: the site's rule for building the list again around
    /// the scroll (`scroll_fast::needs_recenter`), so it should get a turn soon.
    fn needs_refill(&self, next: wt::Point) -> bool {
        let (r, view, content, min) = (self.overscan_rect, self.viewport, self.content_size, self.min_scroll);
        let ox = ((r.width - view.width) * 0.5).max(0.0);
        let oy = ((r.height - view.height) * 0.5).max(0.0);
        (next.x - r.x < ox * 0.5 && r.x > min.x + 0.5)
            || (r.right() - (next.x + view.width) < ox * 0.5 && r.right() + 0.5 < min.x + content.width)
            || (next.y - r.y < oy * 0.5 && r.y > min.y + 0.5)
            || (r.bottom() - (next.y + view.height) < oy * 0.5 && r.bottom() + 0.5 < min.y + content.height)
    }
}

/// Why a wheel goes to the page instead of the compositor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollFallbackReason {
    /// No frame has been committed yet.
    NoFrame,
    /// The frame's list needs the page to scroll it (a sticky box in an inner scroller, a
    /// fixed background, a clipped fixed box).
    CannotShift,
    /// A wheel listener may cancel this wheel.
    NonPassiveWheel,
    /// The wheel scrolls an inner scroll container or an iframe, or lands on one while a wheel
    /// the page has not taken in yet may have moved it.
    NestedScroller,
    /// The viewport would leave the covered rectangle: `target` is where the scroll goes,
    /// `clamped` the nearest scroll the shown list covers.
    OutsideOverscan { target: wt::Point, clamped: wt::Point },
}

impl ScrollFallbackReason {
    /// Whether the page has to see the wheel itself (rather than only the new scroll).
    pub fn needs_page_wheel(&self) -> bool {
        !matches!(self, Self::OutsideOverscan { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositorScrollResult {
    /// The compositor scrolled to `target` (CSS px) as `scroll_seq`; `needs_refill` when the
    /// page should build its list around the new scroll soon.
    AsyncShifted { scroll_seq: u64, target: wt::Point, needs_refill: bool },
    FallbackToSite { reason: ScrollFallbackReason },
}

/// What to do with a committed frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrameInstallAction {
    /// Older than what is shown (an earlier navigation, render cycle or scroll ack).
    Drop,
    /// Behind the compositor's scroll and unable to show it without moving the view back past
    /// what is shown, while the shown frame shows it: the shown one stays until the site has
    /// taken in the newer scroll.
    Defer,
    /// Show it at `scroll` (CSS px): its own scroll, or (`shifted`) the compositor's, or as
    /// near it as the frame covers, between the shown scroll and the compositor's.
    Install { scroll: wt::Point, shifted: bool },
}

/// Display intervals a page frame may be late by before a present goes ahead without it.
const DEADLINE_120HZ: Duration = Duration::from_millis(6);
const DEADLINE_60HZ: Duration = Duration::from_millis(12);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LayerValue {
    Transform([f32; 6]),
    Opacity(f32),
    Scroll(wt::Point),
    ClipPath(wt::Rect, wt::BorderRadii),
    Filter(wt::FilterOp),
}

/// Sparse property values keyed by slots in the immutable CSS-pixel list.
#[derive(Clone, Debug, Default)]
pub(crate) struct LayerOverrides {
    pub(crate) values: HashMap<usize, LayerValue>,
    pub(crate) zoom_slot: usize,
    pub(crate) pinch: Option<[f32; 6]>,
}

impl LayerOverrides {
    pub(crate) fn get(&self, painted_item: usize) -> Option<LayerValue> {
        self.values.get(&painted_item.checked_sub(self.zoom_slot)?).copied()
    }
}

#[derive(Clone, Debug, Default)]
struct Properties {
    transform: Vec<usize>,
    opacity: Vec<usize>,
    clip: Vec<usize>,
    filter: Vec<usize>,
    scroll: Vec<usize>,
}

#[derive(Clone, Debug)]
struct ScrollPort {
    node: LayoutNodeId,
    bounds: ScrollLayer,
    parent: Option<usize>,
}

#[derive(Clone, Debug)]
struct WheelScope {
    path: Vec<usize>,
    /// An inline child viewport has no promoted port in this document.
    port: Option<ScrollPort>,
}

/// Derived from the slots accompanying one display-list structure. Nodes may
/// appear in several balanced scopes (e.g. hoisted descendants of a scroller).
#[derive(Clone, Debug, Default)]
pub struct CompositorLayers {
    bound_to_list: bool,
    nodes: HashMap<LayoutNodeId, Properties>,
    pub(crate) owners: HashMap<usize, LayoutNodeId>,
    wheel_scopes: Vec<WheelScope>,
    pub(crate) overrides: LayerOverrides,
    pending: HashMap<LayoutNodeId, wt::Point>,
    /// Sequence for the last batch of nested offsets. A replacement list must
    /// include every nested move before taking over.
    pub scroll_seq: u64,
}

/// Slot ids in a wire list are plain integers. Local painters also provide
/// strongly typed layout ids when binding their own views.
pub trait LayerNode: Copy {
    fn layout_id(self) -> LayoutNodeId;
}
impl LayerNode for LayoutNodeId {
    fn layout_id(self) -> LayoutNodeId { self }
}
impl LayerNode for u32 {
    fn layout_id(self) -> LayoutNodeId { LayoutNodeId(self) }
}

impl CompositorLayers {
    pub fn contains(&self, node: LayoutNodeId) -> bool { self.nodes.contains_key(&node) }

    fn build(list: &wt::DisplayList, slots: &[CompositorLayerSlot<impl LayerNode>]) -> Option<Self> {
        use wt::DisplayItem::*;
        let mut layers = Self::default();
        let mut ports = HashMap::new();
        for &CompositorLayerSlot { node, item, property } in slots {
            let node = node.layout_id();
            let props = layers.nodes.entry(node).or_default();
            if layers.owners.insert(item, node).is_some() { return None; }
            match (property, list.items.get(item)?) {
                (LayerProperty::Transform, PushTransform(_)) => props.transform.push(item),
                (LayerProperty::Opacity, PushOpacity(_)) => props.opacity.push(item),
                (LayerProperty::ClipPath, PushClip { .. }) => props.clip.push(item),
                (LayerProperty::Filter, PushFilter(_)) => props.filter.push(item),
                (LayerProperty::ClipPath, PushClipShape(_) | PushSvgClipPath(_))
                | (LayerProperty::Filter, PushSvgFilter(_)) => {}
                (LayerProperty::Scroll(bounds), PushScroll { id, offset }) if id.0 == u64::from(node.0) + 1 => {
                    let valid = |min, lo, at, hi, max| min <= lo && lo <= at && at <= hi && hi <= max;
                    if !valid(bounds.min.x, bounds.covered_min.x, offset.x, bounds.covered_max.x, bounds.max.x)
                        || !valid(bounds.min.y, bounds.covered_min.y, offset.y, bounds.covered_max.y, bounds.max.y)
                    { return None; }
                    props.scroll.push(item);
                    ports.insert(item, (node, bounds));
                }
                (LayerProperty::Fixed | LayerProperty::Sticky, PushTransform(_))
                | (LayerProperty::Surface, DrawVideo { .. } | DrawCanvas { .. } | EmbedSurface { .. }
                    | PushTransform3D(_) | BeginPlane3D(_)) | (LayerProperty::Effect, _) => {}
                _ => return None,
            }
        }
        if ports.is_empty() { return Some(layers); }
        let mut path = Vec::new();
        let mut parent = None;
        let mut parents = Vec::new();
        for (item, op) in list.items.iter().enumerate() {
            match op {
                PushScroll { id, .. } => {
                    parents.push(parent);
                    if let Some((node, bounds)) = ports.remove(&item) {
                        if !matches!(item.checked_sub(1).and_then(|i| list.items.get(i)),
                            Some(PushClip { .. } | PushClipShape(_))) { return None; }
                        let port = ScrollPort { node, bounds, parent };
                        parent = Some(layers.wheel_scopes.len());
                        layers.wheel_scopes.push(WheelScope { path: path.clone(), port: Some(port) });
                    } else if id.0 != 0 && id.0 as u32 == 0 {
                        // Inline documents namespace their viewport's zero
                        // scroll id in the high word. Its clip moves with
                        // the surrounding promoted scrollers.
                        layers.wheel_scopes.push(WheelScope { path: path.clone(), port: None });
                    }
                    path.push(item);
                }
                PushClip { .. } | PushClipShape(_) | PushSvgClipPath(_) | PushTransform(_)
                | PushTransform3D(_) | BeginPlane3D(_) => path.push(item),
                PopScroll => { parent = parents.pop()?; path.pop()?; }
                PopClip | PopTransform | PopTransform3D | EndPlane3D => { path.pop()?; }
                _ => {}
            }
        }
        Some(layers)
    }
}

pub(crate) struct Wheel {
    pub(crate) target: wt::Point,
    pub(crate) refill: bool,
    pub(crate) offsets: Vec<(LayoutNodeId, wt::Point)>,
}

#[derive(Clone, Debug, Default)]
pub struct CompositorState {
    pub committed: Option<CompositorFrame>,
    pub layers: CompositorLayers,
    pub compositor_ticks: u64,
    pub animation_epoch_ns: Option<u64>,
    pub last_animation_ns: Option<u64>,
    pub animation_tracks: Vec<CompositorAnimTrack>,
    /// The root scroll the user asked for, in CSS px: where the site goes.
    pub local_scroll: wt::Point,
    /// The root scroll the shown list is at, in CSS px: `local_scroll` once the shown frame
    /// covers it, else the nearest scroll it does. Hit tests of what the user sees use it.
    pub displayed_scroll: wt::Point,
    /// The sequence of the newest root or layer scroll command.
    pub latest_scroll_seq: u64,
    /// The `wheel_seq` of the newest wheel left to the page (`SiteCommand::Wheel`).
    pub pending_wheel_seq: u64,
    /// Time of the last physical wheel, including one over a child surface.
    pub last_wheel: Option<Instant>,
    /// Where the page may still hold a cancelable wheel target.
    pub cancelable_wheel: Option<wt::Point>,
    /// The `RenderOpportunity` not answered yet, and when it went out.
    pub in_flight_cycle: Option<(u64, Instant)>,
    pub last_presented_cycle: u64,
    pub current_nav_epoch: u64,
    pub async_scroll_hits: u64,
    pub fallback_scroll_hits: u64,
    pub commit_count: u64,
    pub deadline_presents: u64,
    /// When the page's frames reached the screen.
    pub page_frames: PageFrameClock,
}

/// Page frame times kept: two seconds at 120 Hz, more than any meter window reads.
const PAGE_FRAME_HISTORY: usize = 256;
/// The rolling window the page's frame rate is averaged over.
pub const PAGE_FPS_WINDOW_MS: f64 = 750.0;
/// A page frame later than this is a hitch.
pub const PAGE_HITCH_MS: f64 = 33.3;
/// A page that has shown no frame for this long (or twice its usual interval) is idle.
const PAGE_IDLE_MS: f64 = 1000.0;

/// The page's own frames: one for each UI present that shows new pixels of the page (a new
/// display list, or a canvas or video frame), whatever drove them (DOM changes, WebGL and 2D
/// canvases, also inside iframes). Scroll acknowledgements that bring no new pixels don't count.
#[derive(Clone, Debug, Default)]
pub struct PageFrameClock {
    /// The last frames, oldest first.
    times: VecDeque<Instant>,
    /// The UI present the newest frame shows in: news within one present are one frame.
    present: Option<u64>,
    /// Every page frame so far.
    pub count: u64,
}

/// [`PageFrameClock::stats`]: the page's frame rate over the window, and its frame intervals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PageFrameStats {
    /// Frames per second over the last [`PAGE_FPS_WINDOW_MS`]; 0 once the page is idle.
    pub fps: f64,
    /// The newest frame's interval, and the longest and hitches (> [`PAGE_HITCH_MS`]) kept.
    pub last_ms: f64,
    pub max_ms: f64,
    pub hitches: usize,
    pub idle: bool,
}

impl PageFrameClock {
    /// Notes new page pixels that UI present `present` (its repaint id) shows; true when that
    /// makes a new page frame.
    pub fn note(&mut self, now: Instant, present: u64) -> bool {
        if self.present == Some(present) { return false; }
        self.present = Some(present);
        if self.times.len() == PAGE_FRAME_HISTORY { self.times.pop_front(); }
        self.times.push_back(now);
        self.count += 1;
        true
    }

    /// The intervals of the frames after the `seen`th, in ms, oldest first (as many as are kept).
    pub fn intervals_since(&self, seen: u64) -> impl Iterator<Item = f64> + '_ {
        let new = self.count.saturating_sub(seen).min(self.times.len().saturating_sub(1) as u64) as usize;
        let start = self.times.len() - new;
        (start..self.times.len()).map(|i| self.times[i].saturating_duration_since(self.times[i - 1]).as_secs_f64() * 1000.0)
    }

    /// The rate over the newest intervals that span [`PAGE_FPS_WINDOW_MS`]; the wait since the
    /// newest frame counts once it is longer than the usual interval, so a page that stops
    /// decays to 0 instead of showing its last busy rate.
    pub fn stats(&self, now: Instant) -> PageFrameStats {
        let ms = |a: Instant, b: Instant| b.saturating_duration_since(a).as_secs_f64() * 1000.0;
        let Some(&newest) = self.times.back() else { return PageFrameStats { idle: true, ..Default::default() } };
        let mut stats = PageFrameStats::default();
        let (mut span, mut frames) = (0.0, 0usize);
        let n = self.times.len();
        for i in (1..n).rev() {
            let interval = ms(self.times[i - 1], self.times[i]);
            if i + 1 == n { stats.last_ms = interval; }
            if span < PAGE_FPS_WINDOW_MS {
                span += interval;
                frames += 1;
            }
            stats.max_ms = stats.max_ms.max(interval);
            stats.hitches += usize::from(interval > PAGE_HITCH_MS);
        }
        let open = ms(newest, now);
        let usual = if frames == 0 { 0.0 } else { span / frames as f64 };
        stats.idle = frames == 0 || open > PAGE_IDLE_MS.max(2.0 * usual);
        if !stats.idle {
            stats.fps = 1000.0 * frames as f64 / (span + (open - usual).max(0.0));
        }
        stats
    }
}

fn ease([x1, y1, x2, y2]: [f32; 4], x: f32) -> f32 {
    if x <= 0. || x >= 1. || (x1 == y1 && x2 == y2) { return x; }
    let bezier = |t: f32, a, b| {
        let s = 1. - t;
        t * (3. * s * (s * a + t * b) + t * t)
    };
    let (mut lo, mut hi) = (0., 1.);
    // Bisect to the precision of the f32 parameter, including flat ends.
    loop {
        let t = (lo + hi) * 0.5;
        if t == lo || t == hi { return bezier(t, y1, y2); }
        if bezier(t, x1, x2) < x { lo = t; } else { hi = t; }
    }
}

fn sample(track: &CompositorAnimTrack, cycles: f64) -> Option<CompositorValue> {
    use CompositorValue::*;
    if !cycles.is_finite() { return None; }
    let limit = track.iterations.map_or(f64::INFINITY, f64::from);
    let at = cycles.max(0.).min(limit);
    let last = at == limit && at > 0. && at.fract() == 0.;
    let iteration = at.floor() - if last { 1. } else { 0. };
    let mut t = (at - iteration) as f32;
    if track.reverse ^ (track.alternate && iteration % 2. == 1.) { t = 1. - t; }
    let t = ease(track.easing, t);
    let keys = &track.keyframes;
    let i = keys.partition_point(|k| k.offset <= t);
    if i == 0 { return Some(keys.first()?.value); }
    let a = keys[i - 1];
    let Some(b) = keys.get(i) else { return Some(a.value) };
    let t = ease(a.easing, (t - a.offset) / (b.offset - a.offset));
    let lerp = |a: f32, b: f32| a + (b - a) * t;
    Some(match (a.value, b.value) {
        (Transform(a), Transform(b)) => Transform(std::array::from_fn(|i| lerp(a[i], b[i]))),
        (Opacity(a), Opacity(b)) => Opacity(lerp(a, b).clamp(0., 1.)),
        (ClipPath(a, r), ClipPath(b, s)) => ClipPath(
            wt::Rect::new(lerp(a.x, b.x), lerp(a.y, b.y), lerp(a.width, b.width), lerp(a.height, b.height)),
            wt::BorderRadii { tl: lerp(r.tl, s.tl), tr: lerp(r.tr, s.tr), br: lerp(r.br, s.br), bl: lerp(r.bl, s.bl) }),
        (Filter(wt::FilterOp::Blur(a)), Filter(wt::FilterOp::Blur(b))) => Filter(wt::FilterOp::Blur(lerp(a, b).max(0.))),
        (Filter(wt::FilterOp::ColorMatrix(a)), Filter(wt::FilterOp::ColorMatrix(b))) =>
            Filter(wt::FilterOp::ColorMatrix(std::array::from_fn(|i| lerp(a[i], b[i])))),
        _ => return None,
    })
}

impl CompositorState {
    /// The visual viewport stays inside the layout viewport. Keep the
    /// finger's layout point fixed unless the viewport reaches an edge.
    pub fn pinch(&mut self, focus: wt::Point, factor: f32, viewport: wt::Size) {
        if !factor.is_finite() || factor <= 0. { return; }
        let pinch = &mut self.layers.overrides.pinch;
        let [z, _, _, _, x, y] = pinch.unwrap_or([1., 0., 0., 1., 0., 0.]);
        let next = (z * factor).max(1.);
        let at = |v: f32, p: f32, span: f32| (p + (v - p) * (next / z)).max(span * (1. - next)).min(0.);
        let m = [next, 0., 0., next, at(x, focus.x, viewport.width), at(y, focus.y, viewport.height)];
        if m.iter().all(|v| v.is_finite()) { *pinch = (next > 1.).then_some(m); }
    }

    /// Attach the slots from the accepted windowed paint. A mismatched frame
    /// leaves the previous bindings untouched. Slots are never inferred from geometry.
    pub fn install_layers(&mut self, structure_gen: u64, slots: &[CompositorLayerSlot<impl LayerNode>]) -> bool {
        self.update_layers(structure_gen, slots).is_some()
    }

    /// Whether the accepted bindings changed, or None for a mismatched frame.
    pub(crate) fn update_layers(&mut self, structure_gen: u64, slots: &[CompositorLayerSlot<impl LayerNode>]) -> Option<bool> {
        let c = self.committed.as_ref().filter(|c| c.structure_gen == structure_gen)?;
        let from_list = std::ptr::eq(slots.as_ptr().cast::<()>(), c.display_list.layer_slots.as_ptr().cast::<()>())
            && slots.len() == c.display_list.layer_slots.len();
        if from_list && self.layers.bound_to_list { return Some(false); }
        let mut layers = CompositorLayers::build(&c.display_list, slots)?;
        layers.bound_to_list = from_list;
        let pinch = self.layers.overrides.pinch;
        self.layers = layers;
        self.layers.overrides.pinch = pinch;
        Some(true)
    }

    /// Send these absolute CSS-pixel offsets before the root remainder, which
    /// has its own sequence so the layer acknowledgement cannot undo it.
    pub fn take_scroll_updates(&mut self) -> impl Iterator<Item = (LayoutNodeId, wt::Point)> + '_ {
        self.layers.pending.drain()
    }

    pub fn layer_scroll(&self, node: LayoutNodeId) -> Option<wt::Point> {
        let item = *self.layers.nodes.get(&node)?.scroll.first()?;
        if let Some(LayerValue::Scroll(p)) = self.layers.overrides.values.get(&item) { return Some(*p); }
        match self.committed.as_ref()?.display_list.items.get(item)? {
            wt::DisplayItem::PushScroll { offset, .. } => Some(*offset),
            _ => None,
        }
    }

    /// The currently sampled transform, in the unzoomed page space.
    pub fn layer_transform(&self, node: LayoutNodeId) -> Option<[f32; 6]> {
        let slot = self.layers.nodes.get(&node)?.transform.first()?;
        match self.layers.overrides.values.get(slot)? {
            LayerValue::Transform(matrix) => Some(*matrix),
            _ => None,
        }
    }

    pub fn layer_opacity(&self, node: LayoutNodeId) -> Option<f32> {
        let slot = self.layers.nodes.get(&node)?.opacity.first()?;
        match self.layers.overrides.values.get(slot)? {
            LayerValue::Opacity(value) => Some(*value),
            _ => None,
        }
    }

    /// Replace the CSS transform (including its resolved origin). The list and
    /// spatial index remain immutable. Each independently painted fragment has a slot.
    pub fn set_layer_transform(&mut self, node: LayoutNodeId, matrix: [f32; 6]) -> bool {
        let Some(props) = self.layers.nodes.get(&node) else { return false };
        if !matrix.iter().all(|v| v.is_finite()) || props.transform.is_empty() { return false; }
        for &i in &props.transform { self.layers.overrides.values.insert(i, LayerValue::Transform(matrix)); }
        true
    }

    pub fn set_layer_opacity(&mut self, node: LayoutNodeId, opacity: f32) -> bool {
        let Some(props) = self.layers.nodes.get(&node) else { return false };
        if !(0.0..=1.0).contains(&opacity) || props.opacity.is_empty() { return false; }
        for &i in &props.opacity { self.layers.overrides.values.insert(i, LayerValue::Opacity(opacity)); }
        true
    }

    pub fn set_layer_clip_path(&mut self, node: LayoutNodeId, rect: wt::Rect, radii: wt::BorderRadii) -> bool {
        let Some(props) = self.layers.nodes.get(&node) else { return false };
        if ![rect.x, rect.y, rect.width, rect.height, radii.tl, radii.tr, radii.bl, radii.br].into_iter().all(f32::is_finite) {
            return false;
        }
        for &i in &props.clip { self.layers.overrides.values.insert(i, LayerValue::ClipPath(rect, radii)); }
        !props.clip.is_empty()
    }

    pub fn set_layer_filter(&mut self, node: LayoutNodeId, op: wt::FilterOp) -> bool {
        let Some(props) = self.layers.nodes.get(&node) else { return false };
        let valid = match op {
            wt::FilterOp::Blur(radius) => radius.is_finite() && radius >= 0.,
            wt::FilterOp::ColorMatrix(matrix) => matrix.into_iter().all(f32::is_finite),
            wt::FilterOp::DropShadow { offset, blur, .. } => offset.x.is_finite() && offset.y.is_finite()
                && blur.is_finite() && blur >= 0.,
        };
        if !valid { return false; }
        for &i in &props.filter { self.layers.overrides.values.insert(i, LayerValue::Filter(op)); }
        !props.filter.is_empty()
    }

    pub fn install_animations(&mut self, structure_gen: u64, tracks: &[CompositorAnimTrack]) -> bool {
        if self.committed.as_ref().is_none_or(|f| f.structure_gen != structure_gen) { return false; }
        if self.animation_tracks != tracks {
            self.animation_tracks.clear();
            self.animation_tracks.extend_from_slice(tracks);
            self.animation_epoch_ns = None;
            self.last_animation_ns = None;
        }
        true
    }

    /// Scroll and view timelines are sampled on motion. Only running
    /// document timelines request another display opportunity.
    pub(crate) fn animation_frame_needed(&self) -> bool {
        let dt = self.last_animation_ns.unwrap_or_default().saturating_sub(self.animation_epoch_ns.unwrap_or_default()) as f64 / 1e6;
        self.animation_tracks.iter().any(|t| {
            if !matches!(t.timeline, TimelineBinding::DocumentTime) { return self.last_animation_ns.is_none(); }
            let at = t.elapsed_ms + dt * t.playback_rate;
            if t.playback_rate < 0. { at > 0. }
            else { t.playback_rate > 0. && t.iterations.is_none_or(|n| at < f64::from(n) * t.duration_ms) }
        })
    }

    /// A scroll-driven track needs one display sample after motion even
    /// when the site and every document-time animation are asleep.
    pub(crate) fn set_displayed_scroll(&mut self, scroll: wt::Point) {
        if self.displayed_scroll != scroll {
            self.displayed_scroll = scroll;
            self.last_animation_ns = None;
        }
    }

    /// The epoch maps the site's local animation time at commit to the UI
    /// display clock. Neither process needs to share a clock origin.
    pub fn tick_animations(&mut self, vsync_ns: u64) -> bool {
        if self.animation_tracks.is_empty() || self.last_animation_ns == Some(vsync_ns) { return false; }
        self.last_animation_ns = Some(vsync_ns);
        let epoch = *self.animation_epoch_ns.get_or_insert(vsync_ns);
        let delta_ms = vsync_ns.saturating_sub(epoch) as f64 / 1e6;
        let tracks = std::mem::take(&mut self.animation_tracks);
        let mut changed = false;
        for track in &tracks {
            let cycles = match track.timeline {
                TimelineBinding::DocumentTime => (track.elapsed_ms + delta_ms * track.playback_rate) / track.duration_ms,
                TimelineBinding::ScrollTimeline { scroller_node, horizontal, start_px, end_px }
                | TimelineBinding::ViewTimeline { scroller_node, horizontal, start_px, end_px } => {
                    let scroll = if scroller_node == 0 { self.displayed_scroll }
                        else if let Some(p) = self.layer_scroll(LayoutNodeId(scroller_node)) { p } else { continue };
                    let pos = if horizontal { scroll.x } else { scroll.y };
                    f64::from(((pos - start_px) / (end_px - start_px)).clamp(0., 1.) * track.iterations.unwrap_or(1.))
                }
            };
            let node = LayoutNodeId(track.node);
            changed |= match sample(track, cycles) {
                Some(CompositorValue::Transform(m)) => self.set_layer_transform(node, m),
                Some(CompositorValue::Opacity(a)) => self.set_layer_opacity(node, a),
                Some(CompositorValue::ClipPath(rect, radii)) => self.set_layer_clip_path(node, rect, radii),
                Some(CompositorValue::Filter(op)) => self.set_layer_filter(node, op),
                None => false,
            };
        }
        self.animation_tracks = tracks;
        self.compositor_ticks += u64::from(changed);
        changed
    }

    pub(crate) fn opacity_slots(&self, node: LayoutNodeId) -> &[usize] {
        &self.layers.nodes[&node].opacity
    }

    /// The document these displayed offsets belong to.
    pub fn document(&self) -> (u64, u64) {
        self.committed.as_ref().map_or((0, 0), |f| (f.nav_epoch, f.doc_incarnation))
    }

    fn recent_wheel(&self, now: Instant) -> bool {
        self.last_wheel.is_some_and(|t| now.saturating_duration_since(t).as_secs_f64() * 1000. <= wt::input::WHEEL_TRANSACTION_MS)
    }

    /// Whether a wheel now, at an unmoved pointer, goes on with the last one's transaction.
    pub fn continues_wheel(&self) -> bool { self.recent_wheel(Instant::now()) }

    /// Only physical input advances the transaction. A late acknowledgment
    /// or the unused part of a child's wheel cannot extend its lifetime.
    pub fn begin_wheel(&mut self, now: Instant) -> bool {
        let continues = self.recent_wheel(now);
        if !continues { self.cancelable_wheel = None; }
        self.last_wheel = Some(now);
        continues
    }

    /// Scrolling can move the listener away from a stationary pointer.
    pub fn in_wheel_transaction(&self, at: wt::Point) -> bool {
        self.cancelable_wheel == Some(at) && self.recent_wheel(Instant::now())
    }

    /// Where the root ends up after nested scrollports have consumed their axes.
    pub fn can_async_scroll(&self, x_css: f32, y_css: f32, dx_css: f32, dy_css: f32) -> Result<(wt::Point, bool), ScrollFallbackReason> {
        self.wheel(x_css, y_css, dx_css, dy_css).map(|w| (w.target, w.refill))
    }

    /// Whether a wheel by `delta` that the compositor shifts by itself at `from` shifts the root
    /// and every promoted scrollport alike at `to` (CSS px).
    pub fn wheel_lands_alike(&self, from: wt::Point, to: wt::Point, delta: wt::Point) -> bool {
        let wheel = |at: wt::Point| self.wheel(at.x, at.y, delta.x, delta.y).map(|w| (w.target, w.offsets));
        wheel(from).is_ok_and(|from| wheel(to).is_ok_and(|to| to == from))
    }

    pub(crate) fn wheel(&self, x_css: f32, y_css: f32, mut dx_css: f32, mut dy_css: f32) -> Result<Wheel, ScrollFallbackReason> {
        let c = self.committed.as_ref().ok_or(ScrollFallbackReason::NoFrame)?;
        if !c.can_shift_scroll || ![x_css, y_css, dx_css, dy_css].iter().all(|v| v.is_finite()) {
            return Err(ScrollFallbackReason::CannotShift);
        }
        // The listeners' boxes and the scrollers where the user sees them; while a wheel the page
        // has not taken in is out, any scroller may have moved, so the page decides every wheel
        // over one along an axis it scrolls.
        let (at, shown) = (wt::Point::new(x_css, y_css), self.displayed_scroll);
        if self.in_wheel_transaction(at) || c.non_passive_wheel_at(at, shown) {
            return Err(ScrollFallbackReason::NonPassiveWheel);
        }
        let wheel_out = self.pending_wheel_seq > c.ack_wheel_seq;
        let mut offsets = Vec::new();
        let value = |i| {
            if i == 0 { return Some(LayerValue::Scroll(shown)); }
            if c.shift_plan.fixed_indices.binary_search(&i).is_ok() {
                return Some(LayerValue::Transform([1., 0., 0., 1., shown.x, shown.y]));
            }
            if let Ok(k) = c.shift_plan.sticky_slots.binary_search_by_key(&i, |slot| slot.item_index) {
                let slot = &c.shift_plan.sticky_slots[k];
                let d = slot.compute_offset(shown);
                let mut m = slot.base_transform;
                m[4] += d.x;
                m[5] += d.y;
                return Some(LayerValue::Transform(m));
            }
            self.layers.overrides.values.get(&i).copied()
        };
        let space_at = |scope: &WheelScope| crate::surface_hit::hit_path(&c.display_list, &scope.path, at, value);
        let scopes = &self.layers.wheel_scopes;
        let hit = scopes.iter().rev().find_map(|scope| space_at(scope).map(|space| (scope, space)));
        let mut refill = false;
        if let Some((mut scope, mut space)) = hit {
            if wheel_out || !c.non_passive_wheel_rects.is_empty() {
                // A moved listener has no association with a slot in the legacy wire format.
                return Err(ScrollFallbackReason::NestedScroller);
            }
            let mut wheel = WheelDelta::new(wt::Point::new(dx_css, dy_css));
            loop {
                let port = scope.port.as_ref().ok_or(ScrollFallbackReason::NestedScroller)?;
                let s = self.layer_scroll(port.node).ok_or(ScrollFallbackReason::NestedScroller)?;
                let b = port.bounds;
                let range = wt::ScrollRangeAndOffset { min: b.min, max: b.max, offset: s };
                let p = wheel.advance_in(range, b.chain, at, &space);
                if p.x < b.covered_min.x || p.x > b.covered_max.x || p.y < b.covered_min.y || p.y > b.covered_max.y {
                    return Err(ScrollFallbackReason::NestedScroller);
                }
                if p != s {
                    offsets.push((port.node, p));
                    refill |= (p.x < s.x && b.covered_min.x > b.min.x) || (p.x > s.x && b.covered_max.x < b.max.x)
                        || (p.y < s.y && b.covered_min.y > b.min.y) || (p.y > s.y && b.covered_max.y < b.max.y);
                }
                let Some(parent) = port.parent.filter(|_| wheel.remaining() != wt::Point::ZERO) else { break };
                let outer = &scopes[parent];
                // A translation preserves wheel vectors. Only a transform
                // between these ports can change the axes on handoff.
                use wt::DisplayItem::*;
                if scope.path.iter().skip(outer.path.len()).any(|&i|
                    matches!(c.display_list.items[i], PushTransform(_) | PushTransform3D(_) | BeginPlane3D(_))) {
                    space = space_at(outer).ok_or(ScrollFallbackReason::NestedScroller)?;
                }
                scope = outer;
            }
            (dx_css, dy_css) = (wheel.remaining().x, wheel.remaining().y);
        } else if c.nested_scroll_rects.iter().any(|n| if wheel_out { n.may_take_wheel(at, shown, dx_css, dy_css) } else { n.contains_for_wheel(at, shown, dx_css, dy_css) }) {
            return Err(ScrollFallbackReason::NestedScroller);
        }
        let target = c.clamp_scroll(wt::Point::new(self.local_scroll.x + dx_css, self.local_scroll.y + dy_css));
        if !c.covers(target) {
            if !offsets.is_empty() { return Err(ScrollFallbackReason::NestedScroller); }
            return Err(ScrollFallbackReason::OutsideOverscan { target, clamped: c.clamp_covered(target) });
        }
        Ok(Wheel { target, refill: refill || c.needs_refill(target), offsets })
    }

    pub(crate) fn apply_wheel(&mut self, wheel: Result<Wheel, ScrollFallbackReason>) -> CompositorScrollResult {
        match wheel {
            Ok(Wheel { target, refill, offsets }) => {
                if !offsets.is_empty() {
                    self.last_animation_ns = None;
                    self.latest_scroll_seq += 1;
                    self.layers.scroll_seq = self.latest_scroll_seq;
                }
                for (node, offset) in offsets {
                    for &slot in &self.layers.nodes[&node].scroll {
                        self.layers.overrides.values.insert(slot, LayerValue::Scroll(offset));
                    }
                    self.layers.pending.insert(node, offset);
                }
                self.async_scroll_hits += 1;
                self.set_displayed_scroll(target);
                CompositorScrollResult::AsyncShifted { scroll_seq: self.move_to(target), target, needs_refill: refill }
            }
            Err(reason) => {
                self.fallback_scroll_hits += 1;
                CompositorScrollResult::FallbackToSite { reason }
            }
        }
    }

    /// Validate the complete chain and its coverage before moving any scrollport.
    pub fn scroll(&mut self, x_css: f32, y_css: f32, dx_css: f32, dy_css: f32) -> CompositorScrollResult {
        self.apply_wheel(self.wheel(x_css, y_css, dx_css, dy_css))
    }

    /// Takes `target` as the compositor's scroll; the `scroll_seq` its `SyncScroll` carries
    /// (the current one when nothing moved).
    pub fn move_to(&mut self, target: wt::Point) -> u64 {
        if target != self.local_scroll {
            self.local_scroll = target;
            self.latest_scroll_seq += 1;
        }
        self.latest_scroll_seq
    }

    /// Takes in a committed frame. Stale navigations, render cycles and scroll acks are dropped;
    /// a frame that took in every `SyncScroll` sets the scroll; an older one is shown as near
    /// the compositor's scroll as it covers, between the shown scroll and that one, else waits
    /// behind the shown frame, which never moves the view back.
    pub fn on_frame_committed(&mut self, frame: CompositorFrame) -> FrameInstallAction {
        // Every answer retires the render cycle it answers, also one dropped below.
        if self.in_flight_cycle.is_some_and(|(cycle, _)| frame.cycle_id >= cycle) {
            self.in_flight_cycle = None;
        }
        if frame.nav_epoch < self.current_nav_epoch {
            return FrameInstallAction::Drop;
        }
        let navigation = frame.nav_epoch > self.current_nav_epoch || self.committed.is_none();
        if frame.nav_epoch > self.current_nav_epoch {
            self.current_nav_epoch = frame.nav_epoch;
            self.last_presented_cycle = 0;
        }
        let shown_ack = self.committed.as_ref().map_or(0, |c| c.ack_scroll_seq);
        if !navigation && ((frame.cycle_id != 0 && frame.cycle_id < self.last_presented_cycle) || frame.ack_scroll_seq < shown_ack) {
            return FrameInstallAction::Drop;
        }
        // document.open() replaces scrollports without a navigation and
        // does not restart the render cycle or acknowledgement numbering.
        let new_document = navigation || self.committed.as_ref().is_some_and(|c| c.doc_incarnation != frame.doc_incarnation);
        let replacement = new_document || self.committed.as_ref().is_some_and(|c| c.structure_gen != frame.structure_gen
            || !Arc::ptr_eq(&c.display_list, &frame.display_list));
        if replacement && !new_document && frame.ack_scroll_seq < self.layers.scroll_seq {
            return FrameInstallAction::Defer;
        }
        self.commit_count += 1;
        let (shown, target) = (self.displayed_scroll, self.local_scroll);
        let toward = frame.clamp_covered(target);
        let between = |p: f32, a: f32, b: f32| p >= a.min(b) - 0.01 && p <= a.max(b) + 0.01;
        let action = if new_document || frame.ack_scroll_seq >= self.latest_scroll_seq {
            self.local_scroll = frame.scroll_offset;
            FrameInstallAction::Install { scroll: frame.scroll_offset, shifted: false }
        } else if frame.can_shift_scroll && between(toward.x, shown.x, target.x) && between(toward.y, shown.y, target.y) {
            // At the compositor's scroll when the frame covers it, else as near as it goes.
            FrameInstallAction::Install { scroll: toward, shifted: true }
        } else if self.committed.as_ref().is_some_and(|c| c.can_shift_scroll && c.covers(shown)) {
            return FrameInstallAction::Defer;
        } else if frame.can_shift_scroll {
            FrameInstallAction::Install { scroll: toward, shifted: true }
        } else {
            FrameInstallAction::Install { scroll: frame.scroll_offset, shifted: false }
        };
        if let FrameInstallAction::Install { scroll, .. } = action {
            self.set_displayed_scroll(scroll);
        }
        self.last_presented_cycle = self.last_presented_cycle.max(frame.cycle_id);
        // Preserve the pinch anchor in CSS pixels. A smaller layout can
        // leave its translation past the new scrollable extent.
        if self.committed.as_ref().is_some_and(|old| old.viewport != frame.viewport) && self.layers.overrides.pinch.is_some() {
            self.pinch(wt::Point::ZERO, 1., frame.viewport);
        }
        if replacement {
            let pinch = self.layers.overrides.pinch;
            self.layers = CompositorLayers::default();
            if new_document {
                self.animation_epoch_ns = None;
                self.animation_tracks.clear();
            } else {
                self.layers.overrides.pinch = pinch;
            }
            self.last_animation_ns = None;
        }
        if new_document {
            self.last_wheel = None;
            self.cancelable_wheel = None;
        }
        self.committed = Some(frame);
        action
    }

    /// Takes the site's answer to a render opportunity that brought no frame: the cycle is
    /// over once the answer is for it (or a later one) and not from an earlier document.
    pub fn on_render_ack(&mut self, nav_epoch: u64, cycle_id: u64) {
        if nav_epoch >= self.current_nav_epoch && self.in_flight_cycle.is_some_and(|(cycle, _)| cycle_id >= cycle) {
            self.in_flight_cycle = None;
        }
    }

    /// Forgets the shown frame (the page cleared its document); counters and fences stay.
    pub fn clear_committed(&mut self) {
        self.committed = None;
        self.last_wheel = None;
        self.cancelable_wheel = None;
        self.animation_tracks.clear();
        self.animation_epoch_ns = None;
        self.last_animation_ns = None;
        self.layers = CompositorLayers::default();
        self.local_scroll = wt::Point::ZERO;
        self.displayed_scroll = wt::Point::ZERO;
    }

    /// Whether the in-flight render cycle is past this display's deadline (6 ms at 120 Hz,
    /// 12 ms at 60 Hz): the present goes ahead with the frame already installed.
    pub fn should_deadline_present(&self, now: Instant, vsync_hz_120: bool) -> bool {
        let budget = if vsync_hz_120 { DEADLINE_120HZ } else { DEADLINE_60HZ };
        self.in_flight_cycle.is_some_and(|(_, at)| now.saturating_duration_since(at) >= budget)
    }
}

/// The inputs to visible block selection, apart from the view rectangle.
/// A replacement compositor can reuse every placement and revision number,
/// so each has its own source. Motion allocates nothing.
#[derive(Clone, Default)]
pub(crate) struct SceneVisibility {
    source: Arc<()>,
    revision: u64,
}

impl PartialEq for SceneVisibility {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision && Arc::ptr_eq(&self.source, &other.source)
    }
}

impl SceneVisibility {
    fn invalidate(&mut self) {
        if let Some(rev) = self.revision.checked_add(1) { self.revision = rev; }
        else { *self = Self::default(); }
    }
}

/// The compositor of one placement over its committed scene: the scene itself
/// ([`SceneCuller`]), where it has the scene's scroll containers ([`ScrollState`]), and the
/// values it animates. A wheel, a scroll and an animation tick change only the live values
/// the scene is evaluated at; the scene changes with a commit and with nothing else.
///
/// A property commit with stable ranges settles updated offsets and live overrides. Other
/// commits visit every scroll node. A wheel is one route of the scene.
/// An animation tick is O(tracks). A frame is O(property nodes + blocks).
pub struct SceneCompositor {
    placement_id: u64,
    culler: SceneCuller,
    scrolls: ScrollState,
    live: SceneOverrides,
    pub(crate) visibility: SceneVisibility,
    /// The display time the installed tracks' clock started at, and the last one sampled.
    animation_epoch_ns: Option<u64>,
    last_animation_ns: Option<u64>,
}

impl SceneCompositor {
    pub fn new(placement_id: u64, surface_id: wt::SurfaceId, limits: wt::SceneLimits) -> Self {
        Self {
            placement_id, culler: SceneCuller::new(placement_id, surface_id, limits), scrolls: ScrollState::new(placement_id),
            live: SceneOverrides::default(), visibility: SceneVisibility::default(), animation_epoch_ns: None, last_animation_ns: None,
        }
    }

    /// Another document takes the placement. The scene shown stays, where it is, until the
    /// new document's first one; it no longer scrolls.
    pub fn retarget(&mut self, doc_incarnation: u64, nav_epoch: u64) {
        self.culler.retarget(doc_incarnation, nav_epoch);
        self.scrolls.retarget(doc_incarnation, nav_epoch);
    }

    pub fn resources_applied(&mut self, resource_rev: u64) {
        self.culler.resources_applied(resource_rev);
    }

    /// Installs a commit whole or not at all. An installed one settles which scroll offsets
    /// are the scene's again, and new tracks start their own clock.
    pub fn commit(&mut self, commit: &wt::SceneCommit) -> Result<Installed, CommitRefusal> {
        self.install(commit).map(|(kind, _)| kind)
    }

    fn install(&mut self, commit: &wt::SceneCommit) -> Result<(Installed, bool), CommitRefusal> {
        let tracks = self.culler.scene().anim_tracks.clone();
        let first = self.culler.head().scene_rev == 0;
        let installed = self.culler.commit(commit)?;
        let acks = self.culler.acks();
        let (moved, acknowledged, same_bounds) = if let wt::SceneDelta::PropertiesOnly {
            transform_updates, clip_updates, effect_updates, scroll_updates, anim_tracks,
        } = &commit.delta {
            let scroll_only = transform_updates.is_empty() && clip_updates.is_empty() && effect_updates.is_empty()
                && anim_tracks.is_none() && commit.scroll_epoch == self.scrolls.scroll_epoch();
            let moved = self.scrolls.install_properties(self.culler.scene(), scroll_updates, acks, &mut self.live.scrolls);
            // Opacity never narrows scene visibility, including at zero.
            // A filter amount can change the reach of a showing block.
            let same_bounds = transform_updates.is_empty() && clip_updates.is_empty() && scroll_updates.is_empty()
                && anim_tracks.is_none() && effect_updates.iter().all(|(_, v)| v.filters.is_empty() && v.backdrop_filters.is_empty());
            (moved, scroll_only && !moved, same_bounds)
        } else {
            let moved = self.scrolls.install(self.culler.scene(), acks);
            self.scrolls.overrides(&mut self.live.scrolls);
            (moved, false, false)
        };
        if moved || !same_bounds { self.visibility.invalidate(); }
        // A block patch can carry a fresh allocation of the same tracks,
        // especially after serialization. Their clock is still running.
        let next = &self.culler.scene().anim_tracks;
        if first || (!Arc::ptr_eq(&tracks, next) && tracks != *next) {
            self.animation_epoch_ns = None;
            self.last_animation_ns = None;
            self.live.transforms.clear();
            self.live.clips.clear();
            self.live.opacities.clear();
        } else if moved {
            self.last_animation_ns = None;
        }
        Ok((installed, acknowledged))
    }

    pub fn culler(&self) -> &SceneCuller {
        &self.culler
    }

    pub fn scrolls(&self) -> &ScrollState {
        &self.scrolls
    }

    /// The values the scene is evaluated at now.
    pub fn live(&self) -> &SceneOverrides {
        &self.live
    }

    /// The scene's geometry now, for hits and child surfaces between frames.
    pub fn spatial(&self) -> SceneSpatial<'_> {
        self.culler.spatial(&self.live)
    }

    /// The scene as a painter of `view` needs it now.
    pub fn frame(&self, view: wt::Rect) -> CulledScene<'_> {
        self.culler.cull(&self.live, view)
    }

    /// Where this wheel goes at the live offsets, without moving or numbering it.
    pub fn plan_wheel(&self, point: wt::Point, delta: wt::Point) -> WheelPlan {
        self.scrolls.plan_wheel_with(point, delta, || self.spatial())
    }

    /// Places a wheel of `delta` at `point`, both in the placement's space. The plan says
    /// what the site is told and what is left for the embedding placement.
    pub fn wheel(&mut self, point: wt::Point, delta: wt::Point) -> WheelPlan {
        self.place_wheel(self.plan_wheel(point, delta))
    }

    /// Moves `from` and the containers around it by a glide's step, wherever `point` is now.
    /// A step only the site can place moves nothing and is not numbered.
    pub fn wheel_from(&mut self, from: wt::ScrollKey, point: wt::Point, delta: wt::Point) -> WheelPlan {
        let plan = self.scrolls.plan_wheel_from(&self.spatial(), from, point, delta);
        if matches!(plan.site, SiteWheel::Decides { .. }) { return plan; }
        self.place_wheel(plan)
    }

    /// The container a glide at `point` starts from (see [`ScrollState::glide_start`]).
    pub fn glide_start(&self, point: wt::Point, delta: wt::Point) -> Option<wt::ScrollKey> {
        self.scrolls.glide_start(&self.spatial(), point, delta)
    }

    fn place_wheel(&mut self, plan: WheelPlan) -> WheelPlan {
        self.scrolls.apply_wheel(&plan);
        for &(key, to) in &plan.moves { self.live.scrolls.insert(key, to); }
        if !plan.moves.is_empty() { self.moved(); }
        plan
    }

    /// Moves one container (a scrollbar, a key, a fling); where it is then.
    pub fn scroll_to(&mut self, key: wt::ScrollKey, to: wt::Point) -> Option<wt::Point> {
        let at = self.scrolls.scroll_to(key, to)?;
        self.live.scrolls.insert(key, at);
        self.moved();
        Some(at)
    }

    fn moved(&mut self) {
        self.last_animation_ns = None;
        self.visibility.invalidate();
    }

    /// The moves the site has not been sent.
    pub fn take_sync(&mut self) -> Option<wt::SyncScrolls> {
        self.scrolls.take_sync()
    }

    /// A taken message did not fit the site's channel.
    pub fn retry_sync(&mut self, sync: &wt::SyncScrolls) {
        self.scrolls.retry_sync(sync);
    }

    /// The display-list compositor numbered the placement's moves and site wheels this far: see
    /// [`ScrollState::number_after`].
    pub fn number_after(&mut self, scroll_seq: u64, wheel_seq: u64) {
        self.scrolls.number_after(scroll_seq, wheel_seq);
    }

    /// Whether another display opportunity is wanted: a document-time track still runs, or a
    /// scroll-driven one has not been sampled since the last motion.
    pub fn animation_frame_needed(&self) -> bool {
        let dt = self.last_animation_ns.unwrap_or_default().saturating_sub(self.animation_epoch_ns.unwrap_or_default()) as f64 / 1e6;
        self.culler.scene().anim_tracks.iter().any(|t| {
            if !matches!(t.timeline, TimelineBinding::DocumentTime) { return self.last_animation_ns.is_none(); }
            let at = t.elapsed_ms + dt * t.playback_rate;
            if t.playback_rate < 0. { at > 0. }
            else { t.playback_rate > 0. && t.iterations.is_none_or(|n| at < f64::from(n) * t.duration_ms) }
        })
    }

    /// Samples the scene's tracks at `vsync_ns` into the live values; whether any changed.
    /// A filter track is left to the site: its amounts reach the scene with a commit.
    pub fn tick_animations(&mut self, vsync_ns: u64) -> bool {
        let scene = self.culler.scene();
        if scene.anim_tracks.is_empty() || self.last_animation_ns == Some(vsync_ns) { return false; }
        self.last_animation_ns = Some(vsync_ns);
        let epoch = *self.animation_epoch_ns.get_or_insert(vsync_ns);
        let delta_ms = vsync_ns.saturating_sub(epoch) as f64 / 1e6;
        let mut changed = false;
        for track in scene.anim_tracks.iter() {
            let cycles = match track.timeline {
                TimelineBinding::DocumentTime => (track.elapsed_ms + delta_ms * track.playback_rate) / track.duration_ms,
                TimelineBinding::ScrollTimeline { scroller_node, horizontal, start_px, end_px }
                | TimelineBinding::ViewTimeline { scroller_node, horizontal, start_px, end_px } => {
                    let key = wt::ScrollKey { placement_id: self.placement_id, scroll_node: scroller_node };
                    let Some(scroll) = self.scrolls.offset(key) else { continue };
                    let pos = if horizontal { scroll.x } else { scroll.y };
                    f64::from(((pos - start_px) / (end_px - start_px)).clamp(0., 1.) * track.iterations.unwrap_or(1.))
                }
            };
            let node = wt::PropertyNodeKey(track.node);
            let geometry = match sample(track, cycles) {
                Some(CompositorValue::Transform([a, b, c, d, e, f])) => {
                    let matrix = [a, b, 0., 0., c, d, 0., 0., 0., 0., 1., 0., e, f, 0., 1.];
                    self.live.transforms.insert(node, wt::TransformValue { matrix }) != Some(wt::TransformValue { matrix })
                }
                Some(CompositorValue::Opacity(a)) => {
                    changed |= self.live.opacities.insert(node, a) != Some(a);
                    continue;
                }
                Some(CompositorValue::ClipPath(rect, radii)) => {
                    self.live.clips.insert(node, wt::ClipValue { rect, radii }) != Some(wt::ClipValue { rect, radii })
                }
                Some(CompositorValue::Filter(_)) | None => false,
            };
            if geometry {
                self.visibility.invalidate();
                changed = true;
            }
        }
        changed
    }
}

/// One placement's scenes as the browser shows them: their [`SceneCompositor`], the font
/// catalog their text names faces in, and the count of the placement's `Resources` batches the
/// host applied, which a commit must have been painted after (the site counts them from one).
///
/// Cost: [`Self::flatten`] is O(blocks) to cull plus O(items) of the blocks that show; nothing
/// else here walks the scene.
pub struct SceneView {
    compositor: SceneCompositor,
    fonts: Arc<makepad_web_paint::ShaperCatalog>,
    resource_batches: u64,
    /// The installed scene is the current document's.
    current: bool,
}

impl SceneView {
    pub fn new(placement_id: u64, surface_id: wt::SurfaceId, fonts: Arc<makepad_web_paint::ShaperCatalog>) -> Self {
        Self { compositor: SceneCompositor::new(placement_id, surface_id, wt::SceneLimits::DEFAULT), fonts, resource_batches: 0, current: false }
    }

    pub fn placement_id(&self) -> u64 {
        self.compositor.placement_id
    }

    /// Resolves the installed blocks' interned fonts when drawing this placement.
    pub fn fonts(&self) -> &makepad_web_paint::ShaperCatalog {
        &self.fonts
    }

    /// The host applied another of the placement's `Resources` batches.
    pub fn resources_applied(&mut self) {
        self.resource_batches += 1;
    }

    /// Release the page's full scene and spatial index. Keep counting resources
    /// for the same placement while the site hibernates or paints lists.
    pub fn release(&mut self) {
        let head = self.compositor.culler().head();
        self.compositor = SceneCompositor::new(head.placement_id, head.surface_id, wt::SceneLimits::DEFAULT);
        self.current = false;
    }

    /// A frame took in input without changing the scene. Whether settling
    /// that input changed the offsets on screen.
    pub fn acknowledge_frame(&mut self, scroll_seq: u64, wheel_seq: u64) -> bool {
        let c = &mut self.compositor;
        let moved = c.scrolls.acknowledge_frame(scroll_seq, wheel_seq, &mut c.live.scrolls);
        if moved { c.moved(); }
        moved
    }

    /// The placement shows document `(doc_incarnation, nav_epoch)` from now on; until its first
    /// scene arrives the old one is not shown ([`Self::shows`]).
    pub fn retarget(&mut self, doc_incarnation: u64, nav_epoch: u64) {
        let head = self.compositor.culler().head();
        if (head.doc_incarnation, head.nav_epoch) != (doc_incarnation, nav_epoch) {
            self.current = false;
            self.compositor.retarget(doc_incarnation, nav_epoch);
        }
    }

    /// Installs a commit of the current document whole, or refuses it as [`SceneCompositor::commit`].
    pub fn commit(&mut self, commit: &wt::SceneCommit) -> Result<Installed, CommitRefusal> {
        self.install(commit).map(|(kind, _)| kind)
    }

    fn install(&mut self, commit: &wt::SceneCommit) -> Result<(Installed, bool), CommitRefusal> {
        self.compositor.resources_applied(self.resource_batches + 1);
        let installed = self.compositor.install(commit)?;
        self.current = true;
        Ok(installed)
    }

    /// Takes a frame of the placement: its document, its scene when it brought one, and whether
    /// its display list changed. A frame whose list changed without a scene (the site ended its
    /// scenes, or one was refused on the way), or whose scene is refused for a whole one, leaves
    /// the installed scene unshown until another installs. Returns true for
    /// a scroll acknowledgment that left all displayed positions and ranges intact.
    pub fn take_frame(&mut self, doc_incarnation: u64, nav_epoch: u64, scene: Option<&wt::SceneCommit>, list_changed: bool) -> Result<bool, CommitRefusal> {
        self.retarget(doc_incarnation, nav_epoch);
        let Some(commit) = scene else {
            self.current &= !list_changed;
            return Ok(false);
        };
        let shown = self.current;
        self.install(commit).map(|(_, acknowledged)| shown && acknowledged)
            .inspect_err(|refusal| self.current &= !refusal.wants_full_scene())
    }

    /// Whether a scene of the current document is installed: the placement draws from it.
    pub fn shows(&self) -> bool {
        self.current
    }

    /// Numbers the placement's moves and site wheels as one with its display-list compositor
    /// `c`, which draws the frames no scene came with: the site keeps one count of each per
    /// placement. Each count goes on after the other's. While the scene is shown its live
    /// scroll is also the surface's, including when a late commit acknowledges an older one.
    pub fn share_numbering(&mut self, c: &mut CompositorState) {
        self.compositor.number_after(c.latest_scroll_seq, c.pending_wheel_seq);
        let scrolls = self.compositor.scrolls();
        c.latest_scroll_seq = c.latest_scroll_seq.max(scrolls.scroll_seq());
        if self.shows() {
            if let Some(at) = self.root_scroll() {
                c.local_scroll = at;
                c.set_displayed_scroll(at);
            }
        }
        c.pending_wheel_seq = c.pending_wheel_seq.max(scrolls.wheel_seq());
    }

    /// Moves the root scroll (a scroll bar, find, a fragment) to `to`, held in its range; where
    /// it is then. `None` before a scene with one.
    pub fn scroll_root_to(&mut self, to: wt::Point) -> Option<wt::Point> {
        self.compositor.scroll_to(self.root_key(), to)
    }

    pub fn compositor(&self) -> &SceneCompositor {
        &self.compositor
    }

    pub fn compositor_mut(&mut self) -> &mut SceneCompositor {
        &mut self.compositor
    }

    fn root_key(&self) -> wt::ScrollKey {
        wt::ScrollKey { placement_id: self.compositor.placement_id, scroll_node: 0 }
    }

    /// The root scroll's offset now; `None` before a scene with one.
    pub fn root_scroll(&self) -> Option<wt::Point> {
        self.compositor.scrolls().offset(self.root_key())
    }

    /// The scene at its live values as one display list, with the blocks that show in `view`
    /// (the placement's CSS px) only.
    pub fn flatten(&self, view: wt::Rect) -> wt::DisplayList {
        let spatial = self.compositor.spatial();
        let show = spatial.visible_block_indices(view);
        makepad_web_paint::flatten_scene_with_blocks(&spatial, &self.fonts, show, |_, _| {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(nav_epoch: u64, cycle_id: u64, ack: u64, scroll_y: f32) -> CompositorFrame {
        CompositorFrame {
            nav_epoch, cycle_id, ack_scroll_seq: ack, viewport: wt::Size::new(400.0, 300.0),
            scroll_offset: wt::Point::new(0.0, scroll_y), content_size: wt::Size::new(400.0, 6000.0),
            can_shift_scroll: true, overscan_rect: wt::Rect::new(-128.0, scroll_y - 384.0, 656.0, 1068.0),
            ..Default::default()
        }
    }

    #[test]
    fn scroll_timeline_requests_one_display_sample_per_motion() {
        use wt::display_list::CompositorKeyframe;
        let mut f = frame(1, 0, 0, 0.);
        let mut list = wt::DisplayList::new(f.viewport, f.content_size, wt::Color::WHITE);
        list.items = vec![wt::DisplayItem::PushOpacity(1.), wt::DisplayItem::PopOpacity];
        f.display_list = Arc::new(list);
        let mut c = CompositorState::default();
        c.on_frame_committed(f);
        let node = LayoutNodeId(1);
        assert!(c.install_layers(0, &[LayerSlot { node, item: 0, property: LayerProperty::Opacity }]));
        let easing = [0., 0., 1., 1.];
        let key = |offset| CompositorKeyframe { offset, value: CompositorValue::Opacity(offset), easing };
        assert!(c.install_animations(0, &[CompositorAnimTrack {
            id: 1, node: node.0, duration_ms: 100., elapsed_ms: 0., playback_rate: 1.,
            timeline: TimelineBinding::ScrollTimeline { scroller_node: 0, horizontal: false, start_px: 0., end_px: 100. },
            iterations: Some(1.), reverse: false, alternate: false, easing, keyframes: vec![key(0.), key(1.)],
        }]));
        assert!(c.animation_frame_needed() && c.tick_animations(1));
        assert!(!c.animation_frame_needed());
        assert!(matches!(c.scroll(10., 10., 0., 50.), CompositorScrollResult::AsyncShifted { .. }));
        assert!(c.animation_frame_needed() && c.tick_animations(2));
        assert_eq!(c.layer_opacity(node), Some(0.5));
        assert!(!c.animation_frame_needed() && !c.tick_animations(2));
    }

    fn scroll_slot(id: u32, item: usize, max: f32, covered: f32, chain: bool) -> LayerSlot {
        LayerSlot { node: LayoutNodeId(id), item,
            property: LayerProperty::Scroll(ScrollLayer { min: wt::Point::ZERO, max: wt::Point::new(0., max),
                covered_min: wt::Point::ZERO, covered_max: wt::Point::new(0., covered), chain: [true, chain] }) }
    }

    #[test]
    fn list_wheels_change_axes_at_transformed_scrollports() {
        use wt::DisplayItem::*;
        let clip = || PushClip { rect: wt::Rect::new(0., 0., 100., 100.), radii: wt::BorderRadii::ZERO };
        let scroll = |id| PushScroll { id: wt::ScrollId(id), offset: wt::Point::ZERO };
        let mut f = frame(1, 0, 0, 0.);
        f.display_list = Arc::new(wt::DisplayList {
            items: vec![scroll(0), PushTransform([2., 0., 0., 2., 0., 0.]), clip(), scroll(3),
                PushTransform([0.5, 0., 0., 0.5, 0., 0.]), clip(), scroll(4), PopScroll, PopClip, PopTransform,
                PopScroll, PopClip, PopTransform, PopScroll],
            viewport: f.viewport, ..Default::default()
        });
        let mut c = CompositorState::default();
        c.on_frame_committed(f);
        assert!(c.install_layers(0, &[scroll_slot(2, 3, 50., 50., true), scroll_slot(3, 6, 10., 10., true)]));
        c.scroll(30., 30., 0., 140.);
        assert_eq!(c.layer_scroll(LayoutNodeId(3)).unwrap().y, 10.);
        assert_eq!(c.layer_scroll(LayoutNodeId(2)).unwrap().y, 50.);
        assert_eq!(c.local_scroll.y, 30., "the outer port took 100 viewport pixels");

        let mut f = frame(2, 0, 0, 0.);
        f.display_list = Arc::new(wt::DisplayList {
            items: vec![scroll(0), PushTransform([0., 1., -1., 0., 100., 0.]), clip(), scroll(3),
                PopScroll, PopClip, PopTransform, PopScroll],
            viewport: f.viewport, ..Default::default()
        });
        c.on_frame_committed(f);
        assert!(c.install_layers(0, &[scroll_slot(2, 3, 0., 0., false)]));
        assert_eq!(c.can_async_scroll(30., 30., 0., 20.).unwrap().0.y, 20., "the contained axis is horizontal on screen");
    }

    #[test]
    fn inline_frame_wheel_hit_follows_the_promoted_parent() {
        use wt::DisplayItem::*;
        let clip = |y, h| PushClip { rect: wt::Rect::new(0., y, 100., h), radii: wt::BorderRadii::ZERO };
        let scroll = |id| PushScroll { id: wt::ScrollId(id), offset: wt::Point::ZERO };
        let mut f = frame(1, 0, 0, 0.);
        f.display_list = Arc::new(wt::DisplayList {
            items: vec![scroll(0), clip(0., 100.), scroll(3), clip(50., 30.), PushTransform([1., 0., 0., 1., 0., 50.]),
                scroll(4 << 32), PopScroll, PopTransform, PopClip, PopScroll, PopClip, PopScroll],
            viewport: f.viewport, ..Default::default()
        });
        let mut c = CompositorState::default();
        c.on_frame_committed(f);
        assert!(c.install_layers(0, &[scroll_slot(2, 2, 100., 100., true)]));
        assert_eq!(c.can_async_scroll(10., 55., 0., 5.), Err(ScrollFallbackReason::NestedScroller));
        c.scroll(10., 15., 0., 40.);
        assert_eq!(c.layer_scroll(LayoutNodeId(2)).unwrap().y, 40.);
        assert_eq!(c.can_async_scroll(10., 15., 0., 5.), Err(ScrollFallbackReason::NestedScroller));
        assert_eq!(c.can_async_scroll(10., 55., 0., 5.).unwrap().0, wt::Point::ZERO);
    }

    #[test]
    fn nested_wheels_follow_clips_clamp_chain_and_stop_at_overscroll_boundaries() {
        use wt::DisplayItem::*;
        let mut f = frame(1, 0, 0, 0.);
        let clip = |x, y| PushClip { rect: wt::Rect::new(x, y, 80., 80.), radii: wt::BorderRadii::ZERO };
        let scroll = |id| PushScroll { id: wt::ScrollId(id), offset: wt::Point::ZERO };
        let list = Arc::new(wt::DisplayList {
            items: vec![scroll(0), clip(10., 10.), scroll(3), clip(40., 40.), scroll(4),
                FillRect { rect: wt::Rect::new(40., 40., 80., 130.), color: wt::Color::BLACK, radii: wt::BorderRadii::ZERO },
                PopScroll, PopClip, PopScroll, PopClip, PopScroll],
            viewport: f.viewport, ..Default::default()
        });
        f.display_list = list.clone();
        let mut c = CompositorState::default();
        c.on_frame_committed(f);
        let outer = scroll_slot(2, 2, 40., 40., true);
        let inner = scroll_slot(3, 4, 50., 50., true);
        assert!(c.install_layers(0, &[outer, inner]));
        assert_eq!(c.can_async_scroll(55., 60., 0., 20.), Ok((wt::Point::ZERO, false)));
        let y = |c: &CompositorState, id| c.layer_scroll(LayoutNodeId(id)).unwrap().y;
        assert_eq!(c.can_async_scroll(100., 60., 0., 10.).unwrap().0.y, 10., "clipped out by ancestor");
        assert!(matches!(c.scroll(55., 60., 0., 20.), CompositorScrollResult::AsyncShifted { scroll_seq: 1, .. }));
        assert_eq!(c.on_frame_committed(frame(1, 1, 0, 0.)), FrameInstallAction::Defer);
        assert_eq!((y(&c, 3), y(&c, 2), c.local_scroll.y), (20., 0., 0.));
        assert_eq!(c.take_scroll_updates().collect::<Vec<_>>(), [(LayoutNodeId(3), wt::Point::new(0., 20.))]);
        c.scroll(55., 60., 0., 40.);
        assert_eq!((y(&c, 3), y(&c, 2)), (50., 10.));
        c.scroll(55., 32., 0., -5.);
        assert_eq!(y(&c, 3), 45., "hit follows the outer offset");
        c.scroll(55., 60., 0., 50.);
        assert_eq!((y(&c, 3), y(&c, 2), c.local_scroll.y), (50., 40., 15.));
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits, c.commit_count), (4, 0, 1));
        assert!(Arc::ptr_eq(&list, &c.committed.as_ref().unwrap().display_list));
        assert!(c.install_layers(0, &[outer, scroll_slot(3, 4, 50., 50., false)]));
        c.scroll(55., 60., 0., 80.);
        assert_eq!((y(&c, 3), y(&c, 2), c.local_scroll.y), (50., 0., 15.));
        assert!(c.install_layers(0, &[scroll_slot(2, 2, 40., 5., true), inner]));
        assert_eq!(c.scroll(55., 60., 0., 60.), CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::NestedScroller });
        assert_eq!((y(&c, 3), y(&c, 2)), (0., 0.), "no partial update beyond coverage");
        c.on_frame_committed(frame(2, 0, 0, 0.));
        assert!(c.layer_scroll(LayoutNodeId(3)).is_none());
    }

    #[test]
    fn wheel_transaction_follows_input_time_across_delayed_acknowledgments() {
        let mut c = CompositorState::default();
        c.on_frame_committed(frame(1, 1, 0, 0.));
        let at = wt::Point::new(40., 100.);
        c.pending_wheel_seq = 2;
        let start = Instant::now();
        assert!(!c.begin_wheel(start));
        c.cancelable_wheel = Some(at);
        let mut f = frame(1, 2, 0, 40.);
        f.ack_wheel_seq = 1;
        c.on_frame_committed(f.clone());
        assert_eq!(c.last_wheel, Some(start));
        assert!(c.in_wheel_transaction(at));
        assert!(!c.in_wheel_transaction(wt::Point::new(at.x, at.y + 1.)));
        let next = start + Duration::from_millis(500);
        assert!(c.begin_wheel(next));
        assert_eq!(c.cancelable_wheel, Some(at));
        f.ack_wheel_seq = 2;
        c.on_frame_committed(f.clone());
        assert_eq!(c.last_wheel, Some(next));
        assert!(!c.begin_wheel(next + Duration::from_millis(501)));
        c.on_frame_committed(f.clone());
        assert!(!c.in_wheel_transaction(at));
        c.cancelable_wheel = Some(at);
        f.doc_incarnation += 1;
        c.on_frame_committed(f);
        assert!(c.cancelable_wheel.is_none() && c.last_wheel.is_none());
    }

    #[test]
    fn document_open_retires_pending_movements_but_keeps_cycle_order() {
        let mut c = CompositorState::default();
        let mut f = frame(1, 4, 1, 0.);
        f.doc_incarnation = 1;
        c.on_frame_committed(f.clone());
        c.latest_scroll_seq = 2;
        c.layers.scroll_seq = 2;
        c.local_scroll.y = 90.;
        c.pinch(wt::Point::new(100., 120.), 2., f.viewport);
        let old = f.clone();
        f.doc_incarnation = 2;
        f.cycle_id = 5;
        assert_eq!(c.on_frame_committed(f), FrameInstallAction::Install { scroll: wt::Point::ZERO, shifted: false });
        assert_eq!(c.local_scroll, wt::Point::ZERO);
        assert!(c.layers.overrides.pinch.is_none());
        assert_eq!(c.on_frame_committed(old), FrameInstallAction::Drop);
        assert_eq!(c.document(), (1, 2));
    }

    #[test]
    fn resize_preserves_the_pinch_anchor_and_clamps_only_at_the_edge() {
        let mut c = CompositorState::default();
        let mut f = frame(1, 1, 0, 0.);
        f.viewport = wt::Size::new(1200., 900.);
        c.on_frame_committed(f.clone());
        c.pinch(wt::Point::new(1020., 810.), 2., f.viewport);
        let old = f.clone();
        for (cycle, w, h, tx, ty) in [(2, 1500., 850., -1020., -810.), (3, 400., 300., -400., -300.), (4, 800., 200., -400., -200.)] {
            f.viewport = wt::Size::new(w, h);
            f.cycle_id = cycle;
            c.on_frame_committed(f.clone());
            c.on_frame_committed(f.clone());
            assert_eq!(c.on_frame_committed(old.clone()), FrameInstallAction::Drop);
            assert_eq!(c.layers.overrides.pinch, Some([2., 0., 0., 2., tx, ty]));
        }
        c.on_frame_committed(frame(2, 4, 0, 0.));
        assert!(c.layers.overrides.pinch.is_none());
    }

    #[test]
    fn compositor_scroll_fences_and_wheel_routing() {
        let mut c = CompositorState::default();
        assert_eq!(c.scroll(10.0, 10.0, 0.0, 40.0), CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::NoFrame });
        assert_eq!(c.on_frame_committed(frame(1, 0, 0, 1000.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1000.0), shifted: false });
        // Inside the covered rectangle the compositor scrolls by itself, numbering each move.
        let r = c.scroll(10.0, 10.0, 0.0, 40.0);
        assert_eq!(r, CompositorScrollResult::AsyncShifted { scroll_seq: 1, target: wt::Point::new(0.0, 1040.0), needs_refill: false });
        assert_eq!(c.scroll(10.0, 10.0, 0.0, 160.0), CompositorScrollResult::AsyncShifted {
            scroll_seq: 2, target: wt::Point::new(0.0, 1200.0), needs_refill: true }, "past half the margin below");
        let Err(ScrollFallbackReason::OutsideOverscan { target, clamped }) = c.can_async_scroll(10.0, 10.0, 0.0, 400.0) else { panic!() };
        assert_eq!((target.y, clamped.y), (1600.0, 1384.0), "the nearest covered scroll is the window's last");
        // A late frame against scroll 1 is shown at the compositor's scroll; a stale one is dropped.
        assert_eq!(c.on_frame_committed(frame(1, 0, 1, 1040.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1200.0), shifted: true });
        assert_eq!(c.on_frame_committed(frame(1, 0, 0, 1000.0)), FrameInstallAction::Drop, "an older ack than the shown one");
        assert_eq!(c.on_frame_committed(frame(1, 0, 2, 1150.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1150.0), shifted: false },
            "a frame that took in every scroll sets it (window.scrollTo)");
        assert_eq!(c.local_scroll.y, 1150.0);
        // A frame behind the compositor that cannot cover it waits behind the shown one.
        c.move_to(wt::Point::new(0.0, 1300.0));
        assert_eq!(c.on_frame_committed(frame(1, 0, 2, 2000.0)), FrameInstallAction::Defer);
        // Wheel listeners and inner scrollers that can still move take the wheel.
        let mut f = frame(2, 0, 3, 0.0);
        f.nested_scroll_rects.push(NestedScrollRect { rect: wt::Rect::new(0.0, 100.0, 200.0, 100.0), max_scroll: wt::Point::new(0.0, 50.0), ..Default::default() });
        assert!(matches!(c.on_frame_committed(f.clone()), FrameInstallAction::Install { shifted: false, .. }), "a new document starts afresh");
        assert_eq!(c.can_async_scroll(10.0, 150.0, 0.0, 10.0), Err(ScrollFallbackReason::NestedScroller));
        assert_eq!(c.can_async_scroll(10.0, 150.0, 0.0, -10.0), Ok((wt::Point::ZERO, false)), "a scroller at its top passes the wheel on");
        assert!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0).is_ok(), "beside the scroller the root scrolls");
        f.non_passive_wheel_rects.push(wt::Rect::new(0.0, 0.0, 400.0, 300.0));
        f.nav_epoch = 3;
        c.on_frame_committed(f);
        assert_eq!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0), Err(ScrollFallbackReason::NonPassiveWheel));
        assert_eq!(c.on_frame_committed(frame(2, 0, 9, 0.0)), FrameInstallAction::Drop, "an earlier navigation is fenced");
        // Render cycles: an answer retires the cycle; an overdue one lets the present go on.
        let now = Instant::now();
        c.in_flight_cycle = Some((4, now - Duration::from_millis(8)));
        assert!(c.should_deadline_present(now, true) && !c.should_deadline_present(now, false));
        c.on_frame_committed(frame(3, 4, 9, 0.0));
        assert_eq!((c.in_flight_cycle, c.last_presented_cycle), (None, 4));
        assert_eq!(c.on_frame_committed(frame(3, 3, 9, 0.0)), FrameInstallAction::Drop, "an older render cycle than the shown one");
    }

    /// The page's frames as the screen shows them: news within one UI present are one frame,
    /// the rate rolls over the window, decays once the page waits longer than it usually does,
    /// and reads 0 (idle) once it has gone quiet; long frames count as hitches.
    #[test]
    fn page_frame_clock_rolls_decays_and_goes_idle() {
        let t0 = Instant::now();
        let at = |ms: f64| t0 + Duration::from_secs_f64(ms / 1000.0);
        let mut clock = PageFrameClock::default();
        assert_eq!(clock.stats(t0), PageFrameStats { idle: true, ..Default::default() }, "no frame yet");
        // A 24 fps page (a WebGL scene) under a 120 Hz UI: canvas pixels and a list in one present count once.
        for i in 0..48u64 {
            assert!(clock.note(at(i as f64 * 1000.0 / 24.0), i * 5));
            assert!(!clock.note(at(i as f64 * 1000.0 / 24.0 + 0.2), i * 5), "the same present");
        }
        let newest = 47.0 * 1000.0 / 24.0;
        let s = clock.stats(at(newest + 10.0));
        assert!((s.fps - 24.0).abs() < 1e-3 && (s.last_ms - 1000.0 / 24.0).abs() < 1e-3, "{s:?}");
        assert_eq!((s.hitches, s.idle), (47, false), "every 41.7 ms frame is a hitch past 33.3 ms");
        assert_eq!(clock.intervals_since(45).count(), 3, "the frames after the 45th of 48");
        assert_eq!(clock.intervals_since(0).count(), 47, "one interval fewer than frames");
        // The page stops: the rate decays, then the page is idle at 0 fps.
        let late = clock.stats(at(newest + 300.0));
        assert!(late.fps > 0.0 && late.fps < 20.0 && !late.idle, "{late:?}");
        assert_eq!((clock.stats(at(newest + 1001.0)).fps, clock.stats(at(newest + 1001.0)).idle), (0.0, true));
        // One 120 ms hiccup in a 60 fps run: the peak and the hitch count show it.
        let mut clock = PageFrameClock::default();
        let mut t = 0.0;
        for i in 0..60u64 {
            t += if i == 30 { 120.0 } else { 1000.0 / 60.0 };
            clock.note(at(t), i);
        }
        let s = clock.stats(at(t));
        assert!((s.max_ms - 120.0).abs() < 1e-3 && s.hitches == 1, "{s:?}");
        assert!(s.fps > 40.0 && s.fps < 60.0, "the hiccup is inside the 750 ms window: {s:?}");
        // History is bounded; the count goes on.
        for i in 0..(PAGE_FRAME_HISTORY as u64 * 2) { clock.note(at(t + i as f64), 1000 + i); }
        assert_eq!((clock.times.len(), clock.count), (PAGE_FRAME_HISTORY, 60 + PAGE_FRAME_HISTORY as u64 * 2));
    }

    /// The wheel listeners' rects are where the frame had them (clipped to overscan). Shown at
    /// another scroll, a box that moves with the root is where the user sees it (even if it started
    /// offscreen in overscan or touched a viewport edge), a whole-viewport rect stays whole, and
    /// with fixed or sticky boxes in the list, a rect covers all it swept; a non-finite scroll
    /// leaves the wheel to the page.
    #[test]
    fn compositor_offsets_non_passive_wheel_rects_by_the_async_scroll() {
        let mut c = CompositorState::default();
        let mut f = frame(1, 0, 0, 1000.0);
        // A map inside the 400x300 viewport, a finite box ending at the bottom edge (250..300),
        // and an offscreen map in overscan (320..360) that scrolls into view at 260..300.
        f.non_passive_wheel_rects = vec![
            wt::Rect::new(50.0, 100.0, 200.0, 80.0),
            wt::Rect::new(300.0, 250.0, 100.0, 50.0),
            wt::Rect::new(10.0, 320.0, 100.0, 40.0),
        ];
        c.on_frame_committed(f.clone());
        let blocked = Err(ScrollFallbackReason::NonPassiveWheel);
        assert_eq!(c.can_async_scroll(60.0, 150.0, 0.0, 10.0), blocked, "over the map");
        // The compositor scrolls 60 px by itself: until the site's next frame everything shows 60 px up.
        assert!(matches!(c.scroll(10.0, 250.0, 0.0, 60.0), CompositorScrollResult::AsyncShifted { .. }));
        assert_eq!(c.can_async_scroll(60.0, 60.0, 0.0, 10.0), blocked, "over the map where it is shown");
        assert!(c.can_async_scroll(60.0, 150.0, 0.0, 10.0).is_ok(), "where it was, the compositor scrolls");
        assert_eq!(c.can_async_scroll(350.0, 200.0, 0.0, 10.0), blocked, "the edge-touching box moved up to 190..240");
        assert!(c.can_async_scroll(350.0, 270.0, 0.0, 10.0).is_ok(), "and does not extend to infinity below 240");
        assert_eq!(c.can_async_scroll(50.0, 270.0, 0.0, 10.0), blocked, "the offscreen-in-overscan box scrolled into 260..300");

        let (shown, at) = (wt::Point::new(0.0, 1060.0), |x, y| wt::Point::new(x, y));
        let mut whole = f.clone();
        whole.non_passive_wheel_rects = vec![wt::Rect::new(0.0, 0.0, 400.0, 300.0)];
        assert!([at(1.0, 1.0), at(399.0, 299.0), at(200.0, 290.0)].into_iter().all(|p| whole.non_passive_wheel_at(p, shown)),
            "a window listener's whole viewport stays whole");
        let mut pinned = f.clone();
        pinned.shift_plan = Arc::new(ScrollShiftPlan { fixed_indices: vec![1], ..Default::default() });
        assert!(pinned.non_passive_wheel_at(at(60.0, 150.0), shown) && pinned.non_passive_wheel_at(at(60.0, 60.0), shown),
            "with a fixed box in the list the map's rect covers where it was and where it moved");
        assert!(!pinned.non_passive_wheel_at(at(60.0, 30.0), shown), "and not past either");
        assert!(f.non_passive_wheel_at(at(10.0, 10.0), wt::Point::new(0.0, f32::NAN)), "a scroll that is not finite");
        assert!(!CompositorFrame::default().non_passive_wheel_at(at(1.0, 1.0), wt::Point::new(0.0, f32::NAN)), "no listener, no fallback");
    }

    /// Past the covered rectangle the list shows the nearest scroll it covers: hit tests use
    /// that, and a late frame never moves the view back past it. A wheel left to the page
    /// fences the inner scrollers; negative scroll ranges are kept; render acks end a cycle.
    #[test]
    fn compositor_displayed_scroll_wheel_fence_and_signed_bounds() {
        let mut c = CompositorState::default();
        let mut f = frame(1, 0, 0, 0.0);
        f.nested_scroll_rects.push(NestedScrollRect { rect: wt::Rect::new(0.0, 400.0, 200.0, 100.0), max_scroll: wt::Point::new(0.0, 50.0), ..Default::default() });
        c.on_frame_committed(f.clone());
        // A scrollbar drag to 1000: the list shows 384, the most it covers, the site goes to 1000.
        (c.local_scroll, c.latest_scroll_seq, c.displayed_scroll) = (wt::Point::new(0.0, 1000.0), 1, wt::Point::new(0.0, 384.0));
        assert_eq!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0), Err(ScrollFallbackReason::NestedScroller), "the scroller is where the user sees it");
        let mut stale = f.clone();
        stale.can_shift_scroll = false;
        assert_eq!(c.on_frame_committed(stale), FrameInstallAction::Defer, "a stale frame at 0 never snaps back from 384");
        assert_eq!(c.on_frame_committed(frame(1, 0, 0, 500.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 884.0), shifted: true },
            "a frame covering part of the way shows as near the target as it goes");
        assert_eq!((c.displayed_scroll.y, c.local_scroll.y), (884.0, 1000.0));
        // A wheel the page has not taken in may have moved the scroller: the page decides.
        f.ack_scroll_seq = 1;
        c.on_frame_committed(f.clone());
        assert!(c.can_async_scroll(10.0, 450.0, 0.0, -10.0).is_ok(), "the scroller at its top passes an upward wheel on");
        c.pending_wheel_seq = 1;
        assert_eq!(c.can_async_scroll(10.0, 450.0, 0.0, -10.0), Err(ScrollFallbackReason::NestedScroller), "a wheel is out");
        assert!(c.can_async_scroll(10.0, 450.0, 10.0, 0.0).is_ok(), "a scroller that scrolls down only never takes a wheel across");
        assert!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0).is_ok(), "off the scroller the compositor still scrolls");
        f.ack_wheel_seq = 1;
        c.on_frame_committed(f);
        assert!(c.can_async_scroll(10.0, 450.0, 0.0, -10.0).is_ok(), "the page took the wheel in");
        // Right-to-left: the root scrolls over [-600, 0] across.
        let mut rtl = frame(2, 0, 9, 0.0);
        (rtl.content_size.width, rtl.min_scroll) = (1000.0, wt::Point::new(-600.0, 0.0));
        c.on_frame_committed(rtl);
        assert_eq!(c.committed.as_ref().unwrap().scroll_bounds(), (wt::Point::new(-600.0, 0.0), wt::Point::new(0.0, 5700.0)));
        assert_eq!(c.can_async_scroll(10.0, 50.0, -50.0, 0.0).map(|(to, _)| to.x), Ok(-50.0), "a leftward wheel from 0 scrolls");
        assert_eq!(c.can_async_scroll(10.0, 50.0, 50.0, 0.0).map(|(to, _)| to.x), Ok(0.0), "0 is the right end");
        // A render cycle is over with its own ack (or a later one), never an earlier document's.
        c.in_flight_cycle = Some((5, Instant::now()));
        c.on_render_ack(2, 4);
        c.on_render_ack(1, 5);
        assert!(c.in_flight_cycle.is_some(), "an earlier cycle's or document's ack");
        c.on_render_ack(2, 5);
        assert_eq!(c.in_flight_cycle, None);
    }

    #[test]
    fn scene_compositor_scrolls_and_animates_without_touching_the_scene() {
        use wt::display_list::CompositorKeyframe;
        use wt::{PropertyNodeKey, ScrollNodeId, TransformNodeId, TransformOp};
        const PLACEMENT: u64 = 7;
        let root = wt::ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };
        let state = |at: f32| wt::ScrollRangeAndOffset { min: wt::Point::ZERO, max: wt::Point::new(0., 1800.), offset: wt::Point::new(0., at) };
        let node = |key: u32, parent: Option<u32>, op| wt::TransformNode {
            key: PropertyNodeKey(key), parent: parent.map(TransformNodeId), op, flattens: true, backface_hidden: false,
        };
        let tree = wt::PropertyTree {
            transforms: vec![
                node(1, None, TransformOp::Scroll(ScrollNodeId(0))),
                node(2, Some(0), TransformOp::Matrix(wt::TransformValue::IDENTITY)),
            ],
            effects: vec![wt::EffectNode { key: PropertyNodeKey(3), parent: None, transform: None, clip: None, value: Default::default() }],
            scrolls: vec![wt::ScrollNode {
                key: root, parent: None, transform: None, container: wt::Rect::new(0., 0., 300., 200.), state: state(0.), wheel: [wt::WheelAxis::Scroll; 2],
            }],
            ..Default::default()
        };
        let block = |id: u64, transform: u32, bounds: wt::Rect| Arc::new(wt::PaintBlock {
            block_id: wt::PaintBlockId(id), stacking_owner: wt::LayoutBoxId { slot: 0, gen: 0 },
            property: wt::PropertyRef { transform: Some(PropertyNodeKey(transform)), ..Default::default() }, local_bounds: bounds,
            items: vec![wt::DisplayItem::FillRect { rect: bounds, color: wt::Color::rgb(1, 2, 3), radii: wt::BorderRadii::ZERO }],
            text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
        });
        let linear = [0., 0., 1., 1.];
        let track = |id: u64, node: u32, timeline, from, to| CompositorAnimTrack {
            id, node, timeline, elapsed_ms: 0., duration_ms: 1000., playback_rate: 1., iterations: Some(1.), reverse: false,
            alternate: false, easing: linear,
            keyframes: vec![CompositorKeyframe { offset: 0., value: from, easing: linear }, CompositorKeyframe { offset: 1., value: to, easing: linear }],
        };
        let slide = track(1, 2, TimelineBinding::DocumentTime,
            CompositorValue::Transform([1., 0., 0., 1., 0., 0.]), CompositorValue::Transform([1., 0., 0., 1., 100., 0.]));
        let fade = track(2, 3, TimelineBinding::ScrollTimeline { scroller_node: 0, horizontal: false, start_px: 0., end_px: 100. },
            CompositorValue::Opacity(1.), CompositorValue::Opacity(0.));
        let scene = Arc::new(wt::Scene {
            viewport: wt::Size::new(300., 200.),
            blocks: vec![block(1, 1, wt::Rect::new(0., 0., 300., 2000.)), block(2, 2, wt::Rect::new(0., 500., 50., 50.))].into(),
            property_tree: Arc::new(tree), anim_tracks: Arc::from([slide, fade]), ..Default::default()
        });
        let commit = |base: u64, new: u64, ack_scroll_seq: u64, delta| wt::SceneCommit {
            placement_id: PLACEMENT, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1), base_scene_rev: base,
            new_scene_rev: new, resource_rev: 0, render_cycle: new, ack_scroll_seq, ack_wheel_seq: 0, scroll_epoch: 0, delta,
        };
        let view = wt::Rect::new(0., 0., 300., 200.);
        let shown = |c: &SceneCompositor| c.frame(view).blocks().map(|(_, block)| block.block_id.0).collect::<Vec<_>>();

        let mut c = SceneCompositor::new(PLACEMENT, wt::SurfaceId(1), wt::SceneLimits::DEFAULT);
        c.retarget(1, 1);
        assert_eq!(c.commit(&commit(0, 1, 0, wt::SceneDelta::Full(scene))), Ok(Installed::Scene));
        let blocks = c.culler().scene().blocks.clone();
        assert_eq!(shown(&c), [1]);

        // The slide runs on the display clock from the first tick after the commit.
        let second = 1_000_000_000u64;
        assert!(c.animation_frame_needed());
        let initial = c.visibility.clone();
        assert!(c.tick_animations(5 * second));
        assert!(c.visibility != initial);
        let sampled = c.visibility.clone();
        assert!(!c.tick_animations(5 * second), "one sample per display time");
        assert!(c.visibility == sampled);
        assert!(c.tick_animations(5 * second + second / 2));
        assert!(c.visibility != sampled);
        assert_eq!(c.live().transforms[&PropertyNodeKey(2)].matrix[12], 50.);
        assert_eq!(c.live().opacities[&PropertyNodeKey(3)], 1.);

        // A wheel scrolls at once, drives the scroll timeline, and is owed to the site.
        let slide = c.visibility.clone();
        let plan = c.wheel(wt::Point::new(100., 100.), wt::Point::new(0., 40.));
        assert_eq!(plan.moves, [(root, wt::Point::new(0., 40.))]);
        assert!(c.visibility != slide);
        let scrolled = c.visibility.clone();
        assert!(c.tick_animations(5 * second + second / 2), "motion asks for a sample at the same display time");
        assert_eq!(c.live().opacities[&PropertyNodeKey(3)], 0.6);
        assert!(c.visibility == scrolled, "only opacity changed at this sample");
        assert_eq!(c.scroll_to(root, wt::Point::new(0., 430.)), Some(wt::Point::new(0., 430.)));
        assert!(c.visibility != scrolled);
        assert_eq!(shown(&c), [1, 2], "the box 500 px down scrolled into view");
        let sync = c.take_sync().expect("the moves");
        assert_eq!((sync.scroll_seq, sync.updates.len(), sync.updates[0].offset), (2, 1, wt::Point::new(0., 430.)));

        // The site takes the scroll in with a property commit: the scene's offset is the truth
        // again, and nothing of the scene was rebuilt for any of it.
        let taken = wt::SceneDelta::PropertiesOnly {
            transform_updates: Vec::new(), clip_updates: Vec::new(), effect_updates: Vec::new(),
            scroll_updates: vec![(root, state(430.))], anim_tracks: None,
        };
        assert_eq!(c.commit(&commit(1, 2, 2, taken)), Ok(Installed::Properties));
        assert!(c.live().scrolls.is_empty());
        assert_eq!(shown(&c), [1, 2]);
        assert!(Arc::ptr_eq(&blocks, &c.culler().scene().blocks));
        let stats = c.culler().stats();
        assert_eq!((stats.index_builds, stats.scroll_ack_scene_rebuilds, c.scrolls().paint_window_clamps(&c.spatial())), (1, 0, 0));
        // The tracks came with the first commit and keep their clock across this one.
        assert!(c.tick_animations(6 * second));
        assert_eq!(c.live().transforms[&PropertyNodeKey(2)].matrix[12], 100.);
        assert!(!c.animation_frame_needed(), "the slide has ended and the fade was sampled");

        // A refused commit changes nothing and says a whole scene is wanted.
        let shown_at = c.visibility.clone();
        let lost = c.commit(&commit(7, 8, 2, wt::SceneDelta::PropertiesOnly {
            transform_updates: Vec::new(), clip_updates: Vec::new(), effect_updates: Vec::new(), scroll_updates: Vec::new(), anim_tracks: None,
        })).unwrap_err();
        assert!(lost.wants_full_scene());
        assert!(c.visibility == shown_at);
        assert_eq!((c.culler().head().scene_rev, shown(&c)), (2, vec![1, 2]));

        // A full resync of this document encodes the tracks again. It
        // must neither restart the slide nor schedule another idle frame.
        let mut fresh = c.culler().scene().clone();
        fresh.anim_tracks = fresh.anim_tracks.to_vec().into();
        assert_eq!(c.commit(&commit(0, 3, 2, wt::SceneDelta::Full(Arc::new(fresh.clone())))), Ok(Installed::Scene));
        assert!(!c.animation_frame_needed());
        assert!(!c.tick_animations(7 * second));
        assert_eq!(c.live().transforms[&PropertyNodeKey(2)].matrix[12], 100.);
        // An authoritative scroll still samples the scroll timeline.
        let moved = wt::SceneDelta::PropertiesOnly {
            transform_updates: vec![], clip_updates: vec![], effect_updates: vec![],
            scroll_updates: vec![(root, state(30.))], anim_tracks: None,
        };
        assert_eq!(c.commit(&commit(3, 4, 2, moved)), Ok(Installed::Properties));
        assert!(c.animation_frame_needed() && c.tick_animations(7 * second));
        assert_eq!(c.live().opacities[&PropertyNodeKey(3)], 0.7);
        // Another document may legitimately start with identical tracks.
        c.retarget(2, 2);
        let initial = wt::SceneCommit { doc_incarnation: 2, nav_epoch: 2, ..commit(0, 1, 2, wt::SceneDelta::Full(Arc::new(fresh))) };
        assert_eq!(c.commit(&initial), Ok(Installed::Scene));
        assert!(c.tick_animations(8 * second));
        assert_eq!(c.live().transforms[&PropertyNodeKey(2)].matrix[12], 0.);
    }
    #[test]
    fn scene_view_takes_commits_after_their_resources_and_flattens_what_shows() {
        use wt::{PropertyNodeKey, ScrollNodeId, TransformOp};
        const PLACEMENT: u64 = 9;
        let root = wt::ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };
        let tree = wt::PropertyTree {
            transforms: vec![wt::TransformNode {
                key: PropertyNodeKey(1), parent: None, op: TransformOp::Scroll(ScrollNodeId(0)), flattens: true, backface_hidden: false,
            }],
            scrolls: vec![wt::ScrollNode {
                key: root, parent: None, transform: None, container: wt::Rect::new(0., 0., 300., 200.),
                state: wt::ScrollRangeAndOffset { min: wt::Point::ZERO, max: wt::Point::new(0., 1800.), offset: wt::Point::ZERO }, wheel: [wt::WheelAxis::Scroll; 2],
            }],
            ..Default::default()
        };
        let block = |id: u64, bounds: wt::Rect| Arc::new(wt::PaintBlock {
            block_id: wt::PaintBlockId(id), stacking_owner: wt::LayoutBoxId { slot: 0, gen: 0 },
            property: wt::PropertyRef { transform: Some(PropertyNodeKey(1)), ..Default::default() }, local_bounds: bounds,
            items: vec![wt::DisplayItem::FillRect { rect: bounds, color: wt::Color::rgb(1, 2, 3), radii: wt::BorderRadii::ZERO }],
            text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
        });
        let scene = Arc::new(wt::Scene {
            viewport: wt::Size::new(300., 200.),
            blocks: vec![block(1, wt::Rect::new(0., 0., 300., 100.)), block(2, wt::Rect::new(0., 1000., 300., 100.))].into(),
            property_tree: Arc::new(tree), ..Default::default()
        });
        let commit = |doc: u64, resource_rev: u64| wt::SceneCommit {
            placement_id: PLACEMENT, doc_incarnation: doc, nav_epoch: doc, surface_id: wt::SurfaceId(PLACEMENT), base_scene_rev: 0,
            new_scene_rev: 1, resource_rev, render_cycle: 1, ack_scroll_seq: 0, ack_wheel_seq: 0, scroll_epoch: 0,
            delta: wt::SceneDelta::Full(scene.clone()),
        };
        let fonts = makepad_web_paint::ShaperCatalog::new(std::array::from_fn(|_| makepad_web_paint::FontFaceBytes::empty("sans-serif")),
            makepad_web_paint::FallbackOrder::BundledFirst);
        let mut view = SceneView::new(PLACEMENT, wt::SurfaceId(PLACEMENT), fonts);
        view.retarget(1, 1);
        assert!(!view.shows());
        // The site painted this scene after two batches of resources; the host applied one.
        view.resources_applied();
        assert!(view.commit(&commit(1, 3)).unwrap_err().wants_full_scene());
        view.resources_applied();
        assert_eq!(view.commit(&commit(1, 3)), Ok(Installed::Scene));
        assert!(view.shows());

        let fills = |list: &wt::DisplayList| list.items.iter().filter(|i| matches!(i, wt::DisplayItem::FillRect { .. })).count();
        let at = |list: &wt::DisplayList| crate::web_surface::scroll_offset_of(list);
        let window = wt::Rect::new(0., 0., 300., 200.);
        let top = view.flatten(window);
        assert_eq!((fills(&top), at(&top)), (1, wt::Point::ZERO), "only the block on screen is drawn");
        let plan = view.compositor_mut().wheel(wt::Point::new(10., 10.), wt::Point::new(0., 950.));
        assert_eq!(plan.moves, [(root, wt::Point::new(0., 950.))]);
        let down = view.flatten(window);
        assert_eq!((fills(&down), at(&down), view.root_scroll()), (1, wt::Point::new(0., 950.), Some(wt::Point::new(0., 950.))),
            "the wheel moved the live scroll and the other block shows");
        assert_eq!(view.compositor_mut().take_sync().map(|s| s.updates.len()), Some(1));
        let gap = wt::Point::new(0., 500.);
        assert_eq!(view.scroll_root_to(gap), Some(gap));
        let blank = view.flatten(window);
        assert_eq!((fills(&blank), at(&blank)), (0, gap), "the thumb keeps moving over unpainted space");
        assert_eq!(view.compositor_mut().take_sync().unwrap().scroll_seq, 2);

        // The first reply can arrive behind the next wheel. Installation
        // and acknowledgment see the same winning offset.
        let reply = |base, seq, y| wt::SceneCommit {
            base_scene_rev: base, new_scene_rev: base + 1, ack_scroll_seq: seq, render_cycle: base + 1,
            delta: wt::SceneDelta::PropertiesOnly {
                transform_updates: vec![], clip_updates: vec![], effect_updates: vec![], anim_tracks: None,
                scroll_updates: vec![(root, wt::ScrollRangeAndOffset {
                    offset: wt::Point::new(0., y), ..scene.property_tree.scrolls[0].state
                })],
            },
            ..commit(1, 3)
        };
        assert_eq!(view.take_frame(1, 1, Some(&reply(1, 1, 950.)), true), Ok(true));
        assert_eq!(view.root_scroll(), Some(gap));
        assert_eq!(view.flatten(window), blank);
        assert_eq!(view.take_frame(1, 1, Some(&reply(2, 2, 510.)), true), Ok(false), "a snap moves the viewport");
        assert_eq!(view.root_scroll(), Some(wt::Point::new(0., 510.)));
        assert!(view.compositor().live().scrolls.is_empty());

        // Another document: nothing shows until its first scene, whose revisions start over.
        let before = view.compositor().visibility.clone();
        view.retarget(2, 2);
        assert!(!view.shows());
        assert_eq!(view.commit(&commit(2, 3)), Ok(Installed::Scene));
        assert!(view.compositor().visibility != before);
        assert!(view.shows());

        // A frame whose list changed without a scene is drawn from its list until one installs.
        assert_eq!(view.take_frame(2, 2, None, false), Ok(false));
        assert!(view.shows(), "nothing changed: the scene stands");
        assert_eq!(view.take_frame(2, 2, None, true), Ok(false));
        assert!(!view.shows());
        let delta = wt::SceneDelta::PropertiesOnly {
            transform_updates: Vec::new(), clip_updates: Vec::new(), effect_updates: Vec::new(), scroll_updates: Vec::new(), anim_tracks: None,
        };
        let next = wt::SceneCommit { base_scene_rev: 1, new_scene_rev: 2, delta, ..commit(2, 3) };
        assert_eq!(view.take_frame(2, 2, Some(&next), true), Ok(false));
        assert!(view.shows());

        // The display-list compositor's numbering and the scene's go on after each other.
        let mut c = CompositorState { latest_scroll_seq: 7, pending_wheel_seq: 3, ..Default::default() };
        view.share_numbering(&mut c);
        assert_eq!(view.scroll_root_to(wt::Point::new(0., 40.)), Some(wt::Point::new(0., 40.)));
        assert_eq!(view.compositor_mut().take_sync().map(|sync| sync.scroll_seq), Some(8));
        view.share_numbering(&mut c);
        assert_eq!((c.latest_scroll_seq, c.local_scroll, c.pending_wheel_seq), (8, wt::Point::new(0., 40.), 3));
        assert_eq!(c.displayed_scroll, c.local_scroll);
    }
}
