#![forbid(unsafe_code)]
//! CSSOM scrolling samples only the boxes with a pending smooth scroll.
use crate::events_extra::EventInit;
use crate::fetch_js::Capability;
use crate::js_host::{field, host_parts, with_host, WebHost};
use crate::scroll_snap::{Intent, Snapping, LINE_STEP};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue};
use makepad_web_css::{Overflow, PropId, TransformOp};
use makepad_web_dom::NodeId;
use makepad_web_layout::transform_3d::{mul4, Mat4, IDENTITY4};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_paint::WheelDelta;
use makepad_web_types::{Point, ScrollRangeAndOffset, Size};
use std::collections::{BTreeMap, HashMap};

pub(crate) type ScrollPort = Option<LayoutNodeId>; // None is the viewport.

/// One input may move several ports. Apply all offsets before dispatching
/// the first scroll event so a handler sees the result and may change it.
#[derive(Default)]
pub(crate) struct UserScrolls {
    first: Option<(Option<NodeId>, ScrollPort)>,
    others: Vec<(Option<NodeId>, ScrollPort)>,
}

impl UserScrolls {
    pub fn moved(&self) -> bool { self.first.is_some() }

    pub fn apply(&mut self, h: &mut WebHost, frame: Option<NodeId>, port: ScrollPort, to: Point) {
        if !h.drag_to(port, to) { return; }
        if self.first.is_none() { self.first = Some((frame, port)); } else { self.others.push((frame, port)); }
    }

    /// Whether a port moved and the hover still belongs to the same page.
    pub fn notify(self, s: &mut PageSession, events: &mut Events) -> bool {
        let Some(first) = self.first else { return false };
        let document = (s.document, s.host.document_incarnation());
        for (frame, port) in std::iter::once(first).chain(self.others) {
            s.user_scrolled(frame, port, events);
            if document != (s.document, s.host.document_incarnation()) { return false; }
        }
        true
    }
}

pub(crate) fn offset(tree: &PaintableTree, port: ScrollPort) -> Option<Point> {
    match port { Some(id) => Some(tree.find(id)?.scroll_offset), None => Some(tree.viewport_scroll) }
}

pub(crate) fn set_offset(tree: &mut PaintableTree, port: ScrollPort, to: Point) -> Option<Point> {
    match port { Some(id) => tree.set_scroll_offset(id, to), None => Some(tree.set_viewport_scroll(to)) }
}

/// The least and greatest offsets of a port. Content that starts at the right or the bottom
/// overflows the other way, and scrolls through negative offsets (CSS Overflow 3 §2.2).
pub(crate) fn scroll_range(tree: &PaintableTree, port: ScrollPort) -> Option<(Point, Point)> {
    match port {
        Some(id) => Some(tree.find(id)?.scroll_range()),
        None => tree.nodes.first().map(|_| tree.viewport_scroll_range()),
    }
}

fn open_to_user(overflow: Overflow) -> bool {
    matches!(overflow, Overflow::Auto | Overflow::Scroll)
}

/// How a document's viewport takes the user's scrolling.
#[derive(Clone, Copy, Default)]
pub(crate) struct ViewportScrolling {
    /// The body whose overflow the viewport has in its place: no scroll container itself.
    pub body: Option<LayoutNodeId>,
    /// The axes the user may not scroll: the overflow it took is hidden there.
    pub(crate) locked: [bool; 2],
}

/// The scroll chain inside one document, innermost port first. A key
/// chooses the first port. A wheel continues with what did not fit on
/// each axis, subject to overscroll-behavior.
pub(crate) struct ScrollChain {
    next: Option<usize>,
    viewport: ViewportScrolling,
    transformed: Option<bool>,
}

impl ScrollChain {
    pub fn new(host: &WebHost, from: Option<LayoutNodeId>) -> Self {
        Self {
            next: Some(from.and_then(|id| host.paint_tree.index_of(id)).unwrap_or(0)),
            viewport: host.viewport_scrolling(host.page.doc),
            transformed: None,
        }
    }

    /// Keys probe the document's own axes. A wheel arrives at a point in
    /// the top viewport, with this frame's placement in that viewport.
    pub fn next(&mut self, tree: &PaintableTree, wheel: &mut WheelDelta, hit: Option<(Point, &Mat4)>) -> Option<(ScrollPort, Point)> {
        while wheel.remaining() != Point::ZERO {
            let index = self.next?;
            let node = tree.nodes.get(index)?;
            self.next = node.parent;
            let b = &node.style.box_style;
            let port = if index == 0 { None } else { node.id };
            if index != 0 && (port.is_none() || port == self.viewport.body || !b.is_scroll_container()) { continue; }
            let axes = makepad_web_paint::wheel_policy(node, (index == 0).then_some(self.viewport.locked));
            let ((min, max), at) = (scroll_range(tree, port)?, offset(tree, port)?);
            let range = ScrollRangeAndOffset { min, max, offset: at }.for_wheel(axes);
            let (point, frame) = hit.unwrap_or((Point::ZERO, &IDENTITY4));
            // Ordinary nested scrollports only translate. Check the ancestry
            // once, and never build a matrix for the document viewport.
            let map;
            let space = if index != 0 && hit.is_some() && *self.transformed.get_or_insert_with(|| {
                std::iter::successors(Some(index), |&i| tree.nodes[i].parent).any(|i| {
                    let style = &tree.nodes[i].style.box_style;
                    style.has_perspective() || (style.has_transform()
                        && tree.nodes[i].transform_list().iter().any(|op| !matches!(op, TransformOp::Translate(..))))
                })
            }) {
                let local = crate::cssom_extra::geometry::to_viewport(tree, index);
                map = if frame == &IDENTITY4 { local } else { mul4(frame, &local) };
                &map
            } else { frame };
            let to = wheel.advance_in(range, axes.map(|axis| axis.chains()), point, space);
            if to != at { return Some((port, to)); }
        }
        None
    }
}

pub(crate) struct ScrollMove {
    port: ScrollPort,
    from: Point,
    to: Point,
}

impl ScrollMove {
    pub fn port(&self) -> ScrollPort { self.port }
    pub fn to(&self) -> Point { self.to }

    /// Apply the clamped destination now so an enclosing scrollport can
    /// compute its alignment using the final position of every inner port.
    pub fn apply(tree: &mut PaintableTree, port: ScrollPort, to: Point) -> Option<Self> {
        let from = offset(tree, port)?;
        let to = set_offset(tree, port, to)?;
        Some(Self { port, from, to })
    }

    /// [`Self::apply`], then on to where `snapping` brings a scroll meant so to rest. It starts
    /// at `heading` when the port is still on its way there.
    pub fn apply_snapped(tree: &mut PaintableTree, snapping: &Snapping, port: ScrollPort, heading: Option<Point>,
        to: Point, intent: Intent) -> Option<Self> {
        let asked = Self::apply(tree, port, to)?;
        let rest = snapping.rest(tree, port, heading.unwrap_or(asked.from), asked.to, intent);
        Some(Self { from: asked.from, ..Self::apply(tree, port, rest)? })
    }
}

/// What a page key scrolls on an axis (0 for x): the scrollport without its `scroll-padding`,
/// less what is kept in view from the page before.
pub(crate) fn page_step(tree: &PaintableTree, port: ScrollPort, axis: usize) -> Option<f32> {
    let (style, size) = match port {
        Some(id) => tree.find(id).map(|n| (&n.style, Size::new(n.padding_box.width, n.padding_box.height)))?,
        None => (&tree.nodes.first()?.style, tree.viewport),
    };
    let [top, right, bottom, left] = crate::cssom_runtime::scroll_insets(style, size,
        [PropId::ScrollPaddingTop, PropId::ScrollPaddingRight, PropId::ScrollPaddingBottom, PropId::ScrollPaddingLeft]);
    let shown = if axis == 0 { size.width - left - right } else { size.height - top - bottom };
    Some((shown * 0.875).max(shown - LINE_STEP).max(1.0))
}

/// A smooth scroll in progress; `waiters` are the scroll method promises it holds back.
struct Motion { from: Point, to: Point, start_ms: f64, waiters: Vec<u64>, absolute: bool, by_user: bool }

/// What the scroll containers of one document have under way.
#[derive(Default)]
pub(crate) struct DocumentScrolls {
    motions: BTreeMap<ScrollPort, Motion>,
    /// Ports whose snap targets may be news, for the next frame's snap events.
    pending_snap: Vec<ScrollPort>,
    /// Ports a layout moved, and where they were: the next frame tells of those not back there.
    moved_by_layout: Vec<(ScrollPort, Point)>,
    /// Ports with a pending `"scroll"` event for the next frame.
    pending_scroll: Vec<ScrollPort>,
    /// Ports with a pending `"scrollend"` event for the next frame.
    pending_scrollend: Vec<ScrollPort>,
    /// Ports the gesture in progress has scrolled.
    gesture: Vec<ScrollPort>,
}

impl DocumentScrolls {
    fn is_active(&self) -> bool {
        !self.motions.is_empty() || !self.pending_scroll.is_empty() || !self.pending_scrollend.is_empty()
            || !self.pending_snap.is_empty() || !self.moved_by_layout.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct SmoothScrolls {
    /// The scrolls of the document in the page's place.
    here: DocumentScrolls,
    /// The iframes whose documents have scrolls under way.
    frames: Vec<NodeId>,
    /// The scroll method call running now: its promise id and how many smooth motions it started.
    call: Option<(u64, usize)>,
    next_promise: u64,
    /// Scroll method promises waiting on smooth motions: (capability, motions left, interrupted).
    promises: HashMap<u64, (Capability, usize, bool)>,
    /// Promises whose motions all ended, to resolve with `{interrupted}`.
    settled: Vec<(Capability, bool)>,
}

impl SmoothScrolls {
    pub fn is_active(&self) -> bool {
        self.here.is_active() || !self.frames.is_empty() || !self.settled.is_empty()
    }
    pub fn clear(&mut self) {
        self.here = DocumentScrolls::default();
        self.frames.clear();
        self.promises.clear();
        self.settled.clear();
    }
    /// Puts another document's scrolls in the place of the page's, or takes them out again.
    pub(crate) fn swap_document(&mut self, scrolls: &mut DocumentScrolls) {
        std::mem::swap(&mut self.here, scrolls);
    }
    /// Keeps track of the document of `iframe`, which has `scrolls`, for the next frame.
    pub(crate) fn note_frame(&mut self, iframe: NodeId, scrolls: &DocumentScrolls) {
        if scrolls.is_active() && !self.frames.contains(&iframe) { self.frames.push(iframe); }
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for (cap, ..) in self.promises.values() { cap.trace(tr); }
        for (cap, _) in &self.settled { cap.trace(tr); }
    }
    /// A motion ended, done or `interrupted`: each promise it held whose motions all ended settles.
    fn end_motion(&mut self, waiters: Vec<u64>, interrupted: bool) {
        for id in waiters {
            let Some((_, left, cut)) = self.promises.get_mut(&id) else { continue };
            *left -= 1;
            *cut |= interrupted;
            if *left == 0 {
                let (cap, _, cut) = self.promises.remove(&id).unwrap();
                self.settled.push((cap, cut));
            }
        }
    }
    /// Looks at the next frame whether `port` has snap events to fire.
    pub(crate) fn note_snap(&mut self, port: ScrollPort) {
        if !self.here.pending_snap.contains(&port) { self.here.pending_snap.push(port); }
    }
    /// Where the smooth scroll of `port` ends, while there is one.
    pub(crate) fn destination(&self, port: ScrollPort) -> Option<Point> {
        self.here.motions.get(&port).map(|m| m.to)
    }
    /// Ends the smooth scroll of `port` somewhere else: a layout moved what it heads for.
    pub(crate) fn redirect(&mut self, port: ScrollPort, to: Point) {
        if let Some(motion) = self.here.motions.get_mut(&port) { motion.to = to; }
    }
    /// Whether the gesture in progress has scrolled `port`.
    pub(crate) fn in_gesture(&self, port: ScrollPort) -> bool {
        self.here.gesture.contains(&port)
    }
    fn queue(&mut self, port: ScrollPort, scroll: bool, end: bool) {
        if scroll && !self.here.pending_scroll.contains(&port) {
            self.here.pending_scroll.push(port);
        }
        if end && !self.here.pending_scrollend.contains(&port) {
            self.here.pending_scrollend.push(port);
        }
    }
}

impl WebHost {
    /// CSSOM View "perform a scroll": a `behavior` left `auto` (`None`) takes the
    /// `scroll-behavior` of the box that scrolls, the root element's for the viewport.
    pub(crate) fn smooth_scroll(&self, port: ScrollPort, behavior: Option<bool>) -> bool {
        behavior.unwrap_or_else(|| {
            let node = match port {
                Some(_) => self.scroll_target(port),
                None => self.page.dom.document_element(self.page.doc),
            };
            let Some(id) = PropId::from_name("scroll-behavior") else { return false };
            node.and_then(|n| self.styles.elements.get(&n))
                .and_then(|s| s.box_style.ext.as_ref()?.extra(id))
                .is_some_and(|v| v.trim() == "smooth")
        })
    }

    /// How the viewport of `doc` takes the user's scrolling.
    pub(crate) fn viewport_scrolling(&self, doc: NodeId) -> ViewportScrolling {
        let dom = &self.page.dom;
        let Some((root, styles)) = dom.document_element(doc).and_then(|root| Some((root, self.holder_styles(root)?))) else { return Default::default() };
        let body = crate::tree_build::carousel::propagated_body(dom, styles, root);
        let locked = styles.elements.get(&body.unwrap_or(root)).map_or([false; 2], |s| {
            [s.box_style.overflow_x, s.box_style.overflow_y].map(|o| matches!(o, Overflow::Hidden | Overflow::Clip))
        });
        ViewportScrolling { body: body.map(crate::tree_build::layout_id), locked }
    }

    /// Whether `n` is a box inside its document that the user can scroll some way, which takes
    /// the keyboard focus for it.
    pub(crate) fn is_user_scroller(&self, n: NodeId) -> bool {
        let doc = self.owner_document(n);
        let tree = match self.frames.frame_of_doc(doc) {
            Some(iframe) => self.frames.by_iframe.get(&iframe).map(|f| &*f.render.paint_tree),
            None => Some(&self.paint_tree),
        };
        let id = crate::tree_build::layout_id(n);
        let Some((tree, index)) = tree.and_then(|tree| Some((tree, tree.index_of(id)?))) else { return false };
        let b = &tree.nodes[index].style.box_style;
        index != 0 && b.is_scroll_container() && scroll_range(tree, Some(id)).is_some_and(|(min, max)| {
            (open_to_user(b.overflow_x) && min.x < max.x) || (open_to_user(b.overflow_y) && min.y < max.y)
        }) && self.viewport_scrolling(doc).body != Some(id)
    }

    /// Scrolls for script what `n` scrolls, the viewport for the element that stands for it,
    /// to where `to` takes its offset: `scrollTop = …` and the `scroll` methods.
    pub(crate) fn scroll_box(&mut self, n: NodeId, behavior: Option<bool>, relative: bool, to: impl FnOnce(Point) -> Point) {
        self.ensure_layout_for_js();
        let port = if crate::cssom_view_js::is_document_scroller(self, n) { None } else {
            // The viewport scrolls in place of the root and of a body it took the overflow of.
            let (dom, styles) = (&self.page.dom, self.holder_styles(n));
            let root = dom.document_element(self.owner_document(n));
            let body = root.zip(styles).and_then(|(root, styles)| crate::tree_build::carousel::propagated_body(dom, styles, root));
            if root == Some(n) || body == Some(n) { return; }
            // Only a scroll container has a scrolling box, and a text control one for its text.
            if !styles.and_then(|s| s.elements.get(&n)).is_some_and(|s| s.box_style.is_scroll_container())
                && !dom.element_data(n).is_some_and(crate::tree_build::is_text_control) { return; }
            Some(crate::tree_build::layout_id(n))
        };
        let zoom = if port.is_some() { crate::cssom_view_js::css_zoom(self, n) } else { 1. };
        self.scroll_document(self.frames.frame_of_doc(self.owner_document(n)), port, behavior, relative, |from| {
            if zoom == 1. { return to(from); }
            let new = to(Point::new(from.x / zoom, from.y / zoom));
            // Dividing and multiplying back moves nothing.
            let axis = |new: f32, old: f32| if (new - old).abs() < 1e-3 { old } else { new };
            Point::new(axis(new.x * zoom, from.x), axis(new.y * zoom, from.y))
        });
    }

    /// Scrolls `port` of the document `frame` holds, the page for `None`, for script to where
    /// `to` takes its offset.
    pub(crate) fn scroll_document(&mut self, frame: Option<NodeId>, port: ScrollPort, behavior: Option<bool>, relative: bool, to: impl FnOnce(Point) -> Point) {
        self.in_document(frame, |h| {
            let Some(from) = offset(&h.paint_tree, port) else { return };
            let smooth = h.smooth_scroll(port, behavior);
            if relative {
                h.scroll_on(port, None, to(from), smooth, Intent::By);
            } else {
                h.scroll_to_absolute(port, to(from), smooth);
            }
        });
    }

    pub(crate) fn scroll_to(&mut self, port: ScrollPort, to: Point, smooth: bool) -> bool {
        self.scroll_on(port, None, to, smooth, Intent::End)
    }

    /// Scrolls `port` towards `to` and on to the snap position `intent` leads to from there.
    fn scroll_on(&mut self, port: ScrollPort, heading: Option<Point>, to: Point, smooth: bool, intent: Intent) -> bool {
        let snapping = &self.page.scroll_state.snapping;
        let Some(movement) = ScrollMove::apply_snapped(&mut self.paint_tree, snapping, port, heading, to, intent) else { return false };
        let changed = movement.from != movement.to;
        self.finish_scroll(movement, smooth, self.clock.now());
        changed
    }

    /// Scrolls `port` by `by` as a key does, from where the keys before it are still taking it.
    pub(crate) fn key_scroll(&mut self, port: ScrollPort, by: Point, intent: Intent) {
        let heading = self.smooth_scrolls.destination(port);
        let Some(from) = heading.or_else(|| offset(&self.paint_tree, port)) else { return };
        self.scroll_on(port, heading, Point::new(from.x + by.x, from.y + by.y), true, intent);
        if let Some(motion) = self.smooth_scrolls.here.motions.get_mut(&port) { motion.by_user = true; }
        if intent == Intent::End { self.scrolls_absolutely(port); }
    }

    /// Stops the smooth scrolls scripts started on the scroll containers from the box `from`
    /// outwards where they are: the user takes over (CSSOM View §3.1).
    pub(crate) fn interrupt_scrolls(&mut self, from: Option<LayoutNodeId>) {
        if self.smooth_scrolls.here.motions.values().all(|m| m.by_user) { return; }
        let tree = &self.paint_tree;
        let boxes = std::iter::successors(from.and_then(|id| tree.index_of(id)), |&i| tree.nodes[i].parent).filter_map(|i| tree.nodes[i].id);
        let ports: Vec<ScrollPort> = boxes.map(Some).chain([None])
            .filter(|port| self.smooth_scrolls.here.motions.get(port).is_some_and(|m| !m.by_user)).collect();
        for port in ports {
            if let Some(cut) = self.smooth_scrolls.here.motions.remove(&port) { self.smooth_scrolls.end_motion(cut.waiters, true); }
            self.queue_scroll_events_for(port, false, true, false);
        }
    }

    /// [`Self::scroll_to`] a position the caller names (`scrollTo`, `scrollTop = …`), which
    /// leaves the `scrolled` scroll state as it was.
    pub(crate) fn scroll_to_absolute(&mut self, port: ScrollPort, to: Point, smooth: bool) {
        self.scroll_to(port, to, smooth);
        self.scrolls_absolutely(port);
    }

    /// The scroll `port` was just given leads to a place of its own, not some way on from where
    /// it was: the `scrolled` scroll state stays.
    fn scrolls_absolutely(&mut self, port: ScrollPort) {
        match self.smooth_scrolls.here.motions.get_mut(&port) {
            Some(motion) => motion.absolute = true,
            None => self.rebase_scrolled(port),
        }
    }

    /// Moves `port` at once as the user does, firing nothing: the caller tells of it.
    pub(crate) fn drag_to(&mut self, port: ScrollPort, to: Point) -> bool {
        let Some(movement) = ScrollMove::apply(&mut self.paint_tree, port, to) else { return false };
        let changed = movement.from != movement.to;
        self.finish_scroll_with(movement, false, self.clock.now(), (false, false));
        changed
    }

    /// Commit an instant move, or restore its starting position for the
    /// animation. A new request supersedes any motion on this scrollport.
    pub(crate) fn finish_scroll(&mut self, movement: ScrollMove, smooth: bool, now: f64) {
        let (port, to, moved) = (movement.port, movement.to, movement.from != movement.to);
        self.finish_scroll_with(movement, smooth, now, (true, true));
        self.track_scroll(port, to, moved);
    }

    /// [`Self::finish_scroll`], queueing the instant move's `scroll` and `scrollend` events
    /// only when asked, and leaving the snap container where it was last left.
    pub(crate) fn finish_scroll_with(&mut self, movement: ScrollMove, smooth: bool, now: f64, (queue_scroll, queue_end): (bool, bool)) {
        let ScrollMove { port, from, to } = movement;
        if from != to { self.page.scroll_state.anchoring.scrolled(port); }
        let scrolls = &mut self.smooth_scrolls;
        // Asking again for where a smooth scroll is already heading lets it run on.
        if let Some(motion) = scrolls.here.motions.get_mut(&port).filter(|m| smooth && m.to == to) {
            motion.waiters.extend(scrolls.call.as_mut().map(|(id, started)| { *started += 1; *id }));
            set_offset(&mut self.paint_tree, port, from);
            return;
        }
        if let Some(cut) = scrolls.here.motions.remove(&port) {
            scrolls.end_motion(cut.waiters, true);
        }
        if from == to { return; }
        if smooth {
            set_offset(&mut self.paint_tree, port, from);
            let waiters = scrolls.call.as_mut().map(|(id, started)| { *started += 1; *id }).into_iter().collect();
            scrolls.here.motions.insert(port, Motion { from, to, start_ms: now, waiters, absolute: false, by_user: false });
            self.carousel_scrolled();
        } else {
            self.dirty.paint = true;
            if port.is_some() {
                self.paint_cache.invalidate_inner_scroll();
            }
            self.carousel_scrolled();
            // A script that scrolls may add its listeners right after the call
            // (`scrollTo(x, y)`, then wait for `scrollend`): with scripts the events wait
            // for the next frame whether or not anyone listens yet.
            if queue_scroll || queue_end {
                let require_listener = !self.config.enable_js;
                self.queue_scroll_events_for(port, queue_scroll, queue_end, require_listener);
            }
        }
    }

    /// The carousels are the page's alone.
    fn carousel_scrolled(&mut self) {
        if self.frame_view.is_none() { crate::interaction::carousel_active::on_scroll(self); }
    }

    /// After a layout took `port` along with its contents from the offset `from`: it fires its
    /// events next frame, when later layouts did not bring it back.
    pub(crate) fn layout_moved(&mut self, port: ScrollPort, from: Point) {
        self.dirty.paint = true;
        if port.is_some() { self.paint_cache.invalidate_inner_scroll(); }
        self.rebase_scrolled_from(port, from);
        let moved = &mut self.smooth_scrolls.here.moved_by_layout;
        if self.config.enable_js && !moved.iter().any(|m| m.0 == port) { moved.push((port, from)); }
    }

    /// Readies the scroll containers for a layout, in the tree they were scrolled in.
    pub(crate) fn before_layout(&mut self) {
        self.snap_before_layout();
        self.hold_anchors();
    }

    /// Brings the scroll containers of a frame's document to rest after it was laid out.
    pub(crate) fn after_frame_layout(&mut self) {
        self.follow_anchors();
        self.sync_snapping(true);
    }

    /// The element a port's events go to: the document for the viewport.
    pub(crate) fn scroll_target(&self, port: ScrollPort) -> Option<makepad_web_dom::NodeId> {
        match port {
            Some(id) => crate::tree_build::dom_node(id, &self.owners),
            None => Some(self.page.doc),
        }
    }

    /// Whether a `kind` (`scroll`/`scrollend`) listener can hear `port`'s event:
    /// the viewport's also counts `<body>`'s event handler attribute, which is the window's.
    pub(crate) fn has_scroll_listener(&self, port: ScrollPort, kind: &str) -> bool {
        let dom = &self.page.dom;
        let Some(node) = self.scroll_target(port) else { return false };
        if self.events.has_any_listener(dom, node, kind) {
            return true;
        }
        let attr = if kind == "scroll" { "onscroll" } else { "onscrollend" };
        port.is_none() && dom.document_element(self.page.doc)
            .and_then(|html| dom.children(html).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("body"))))
            .is_some_and(|body| dom.has_attr(body, attr))
    }

    /// Queues `port`'s `scroll` and (with `end`) `scrollend` events for the next frame,
    /// each only when a listener can hear it. During a scroll gesture the `scrollend`
    /// waits for the gesture's end.
    pub(crate) fn queue_scroll_events(&mut self, port: ScrollPort, end: bool) {
        // A frame's viewport goes back to where it was after its layout.
        if self.frame_view.is_some() { return; }
        self.queue_scroll_events_for(port, true, end, true);
    }

    /// [`Self::queue_scroll_events`]; without `require_listener` the events are queued even
    /// with no listener yet, and the next frame fires them to whoever listens by then.
    fn queue_scroll_events_for(&mut self, port: ScrollPort, scroll: bool, end: bool, require_listener: bool) {
        let scroll = scroll && (!require_listener || self.has_scroll_listener(port, "scroll"));
        let gesture = end && self.input.scroll_gesture_active;
        if gesture && !self.smooth_scrolls.in_gesture(port) { self.smooth_scrolls.here.gesture.push(port); }
        let end = end && !gesture && (!require_listener || self.has_scroll_listener(port, "scrollend"));
        self.smooth_scrolls.queue(port, scroll, end);
    }
}

impl PageSession {
    /// After the user moved `port` of the document `frame` holds, the page for `None` (a wheel
    /// tick, the host's scroll bar): its one `scroll` event now, its `scrollend` next frame or,
    /// during a gesture, at the gesture's end, each only when a listener can hear it.
    pub(crate) fn user_scrolled(&mut self, frame: Option<NodeId>, port: ScrollPort, events: &mut Events) {
        let heard = self.host.in_document(frame, |h| {
            h.queue_scroll_events_for(port, false, true, true);
            // The page snaps when it is flushed next.
            if frame.is_some() { h.sync_snapping(false); }
            h.scroll_target(port).filter(|_| h.has_scroll_listener(port, "scroll"))
        });
        if let Some(Some(node)) = heard {
            self.fire_node(node, "scroll", "Event", port.is_none(), false, Default::default(), events);
        }
    }

    /// The end of a scroll gesture: the `:hover` update it deferred, then the `scrollend` of
    /// every port it scrolled, once each, at the resting position. One that goes on to a snap
    /// position rests there.
    pub(crate) fn end_scroll_gesture(&mut self, events: &mut Events) {
        let document = self.document;
        if std::mem::take(&mut self.host.input.hover_deferred) {
            if let Some(p) = self.host.input.last_pointer() {
                self.pointer(p, events);
            }
        }
        let frames = self.host.frames.by_iframe.iter().filter(|(_, f)| !f.render.view.scrolls.gesture.is_empty()).map(|(&iframe, _)| Some(iframe));
        for frame in std::iter::once(None).chain(frames).collect::<Vec<_>>() {
            if self.document != document { return; }
            let rested = self.host.in_document(frame, |h| {
                let ports = std::mem::take(&mut h.smooth_scrolls.here.gesture);
                let mut due: Vec<ScrollEvent> = Vec::new();
                for port in ports {
                    h.snap_user_scroll(port, Intent::End);
                    if h.smooth_scrolls.destination(port).is_some() { continue; }
                    due.extend(h.snap_events(port));
                    let end = h.scroll_target(port).filter(|_| h.has_scroll_listener(port, "scrollend"));
                    due.extend(end.map(|node| ("scrollend", "Event", node, port.is_none(), None)));
                }
                due
            });
            for (kind, class, node, bubbles, snap_targets) in rested.into_iter().flatten() {
                if self.document != document { return; }
                let init = EventInit { snap_targets, ..Default::default() };
                self.fire_node(node, kind, class, bubbles, false, init, events);
            }
        }
    }

    /// One frame of every smooth scroll, and the scroll events that are due (CSSOM View
    /// "run the scroll steps"), document by document.
    pub(crate) fn step_smooth_scrolls(&mut self, events: &mut Events) {
        if !self.host.smooth_scrolls.is_active() { return; }
        let nav = self.nav_id;
        let frames = std::mem::take(&mut self.host.smooth_scrolls.frames);
        for frame in std::iter::once(None).chain(frames.into_iter().map(Some)) {
            let Some(due) = self.host.in_document(frame, WebHost::step_scrolls) else { continue };
            for (kind, class, node, bubbles, snap_targets) in due {
                if self.nav_id != nav { return; }
                let init = EventInit { snap_targets, ..Default::default() };
                self.fire_node(node, kind, class, bubbles, false, init, events);
            }
        }
        if self.nav_id != nav || self.host.smooth_scrolls.settled.is_empty() { return; }
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| settle_scroll_promises(cx));
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
    }
}

/// A scroll event to fire: its type and interface, its target, whether it bubbles and the
/// elements it says were snapped to.
type ScrollEvent = (&'static str, &'static str, NodeId, bool, Option<[Option<NodeId>; 2]>);

impl WebHost {
    /// Moves the smooth scrolls of the document in the page's place on to now. Gives the
    /// events due there, those of a viewport also for `<body>`'s event handler attributes.
    fn step_scrolls(&mut self) -> Vec<ScrollEvent> {
        let now = self.clock.now();
        let scrolls = &mut self.smooth_scrolls.here;
        let (mut changed, mut ended) = (std::mem::take(&mut scrolls.pending_scroll), std::mem::take(&mut scrolls.pending_scrollend));
        let mut snaps = std::mem::take(&mut scrolls.pending_snap);
        for (port, from) in std::mem::take(&mut scrolls.moved_by_layout) {
            if offset(&self.paint_tree, port).is_none_or(|at| at == from) { continue; }
            for pending in [&mut changed, &mut ended] {
                if !pending.contains(&port) { pending.push(port); }
            }
        }
        let (mut absolute, mut finished, mut moved) = (Vec::new(), Vec::new(), false);
        scrolls.motions.retain(|&port, motion| {
            let Some(old) = offset(&self.paint_tree, port) else {
                finished.push((std::mem::take(&mut motion.waiters), true));
                return false;
            };
            // A quarter-second ease-in-out, with exact endpoints.
            let progress = ((now - motion.start_ms) / 250.).clamp(0., 1.) as f32;
            let k = progress * progress * (3. - 2. * progress);
            let p = if progress == 1. { motion.to } else { Point::new(
                motion.from.x + (motion.to.x - motion.from.x) * k,
                motion.from.y + (motion.to.y - motion.from.y) * k,
            ) };
            if motion.absolute { absolute.push(port); }
            if set_offset(&mut self.paint_tree, port, p) != Some(old) {
                self.page.scroll_state.anchoring.scrolled(port);
                self.dirty.paint = true;
                moved = true;
                if port.is_some() { self.paint_cache.invalidate_inner_scroll(); }
                if !changed.contains(&port) { changed.push(port); }
            }
            // The motion moved (it starts only when its ends differ), so its end fires
            // `scrollend` even when its last tick lands where the one before it did.
            if progress >= 1. {
                if !ended.contains(&port) { ended.push(port); }
                finished.push((std::mem::take(&mut motion.waiters), false));
                if !snaps.contains(&port) { snaps.push(port); }
            }
            progress < 1.
        });
        // A scroll that moved on to its snap position ends there.
        ended.retain(|port| !scrolls.motions.contains_key(port));
        for (waiters, interrupted) in finished { self.smooth_scrolls.end_motion(waiters, interrupted); }
        for port in absolute { self.rebase_scrolled(port); }
        if moved { self.carousel_scrolled(); }
        let mut due: Vec<ScrollEvent> = Vec::new();
        for port in changed {
            if !self.has_scroll_listener(port, "scroll") { continue; }
            due.extend(self.scroll_target(port).map(|node| ("scroll", "Event", node, port.is_none(), None)));
        }
        for port in snaps { due.extend(self.snap_events(port)); }
        // A listener of one of the events above may still add one for this.
        for port in ended {
            due.extend(self.scroll_target(port).map(|node| ("scrollend", "Event", node, port.is_none(), None)));
        }
        due
    }

    /// The snap events `port` still owes.
    fn snap_events(&mut self, port: ScrollPort) -> Vec<ScrollEvent> {
        let Some(node) = self.scroll_target(port) else { return Vec::new() };
        let news = ["scrollsnapchanging", "scrollsnapchange"].into_iter().zip(self.take_snap_news(port));
        news.filter_map(|(kind, targets)| Some((kind, "SnapEvent", node, port.is_none(), Some(targets?)))).collect()
    }
}

/// CSSOM View scroll methods: runs the scroll `call` and answers a promise that resolves
/// with `{interrupted}` once every smooth scroll it started ends, or at once when it
/// started none; what `call` throws rejects it. Promises of the smooth scrolls it cut short
/// resolve too.
pub(crate) fn scroll_promise(cx: &mut JsContext, call: impl FnOnce(&mut Vm, &mut WebHost) -> JsResult<()>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let (vm, h) = host_parts(cx)?;
    h.smooth_scrolls.next_promise += 1;
    let id = h.smooth_scrolls.next_promise;
    h.smooth_scrolls.call = Some((id, 0));
    let result = call(vm, h);
    let scrolls = &mut h.smooth_scrolls;
    let started = scrolls.call.take();
    if let Err(e) = result { return cap.settle(cx, Err(e)); }
    match started {
        Some((_, 0)) | None => scrolls.settled.push((cap, false)),
        Some((_, count)) => { scrolls.promises.insert(id, (cap, count, false)); }
    }
    settle_scroll_promises(cx)?;
    Ok(cap.value())
}

fn settle_scroll_promises(cx: &mut JsContext) -> JsResult<()> {
    let settled = with_host(cx, |_, h| Ok(std::mem::take(&mut h.smooth_scrolls.settled)))?;
    for (cap, _) in &settled { cap.root(cx); }
    for (cap, interrupted) in settled {
        let result = cx.vm.new_object();
        field(cx.vm, result, "interrupted", JsValue::from_bool(interrupted));
        cap.settle(cx, Ok(JsValue::from_obj(result)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};

    fn page(html: &str, enable_js: bool) -> PageSession {
        let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig { enable_js, ..RuntimeConfig::default() });
        page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        page
    }

    fn input(page: &mut PageSession, input: WebInputEvent) -> Vec<RuntimeEvent> {
        page.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer)
    }

    fn eval(page: &mut PageSession, source: &str) -> String {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
            _ => None,
        }).expect("an eval result")
    }

    fn wheel(dy: f32) -> WebInputEvent {
        WebInputEvent::Wheel { x: 100., y: 100., dx: 0., dy }
    }

    fn hovered(events: &[RuntimeEvent]) -> Vec<Option<String>> {
        events.iter().filter_map(|e| match e { RuntimeEvent::HoverUrlChanged(u) => Some(u.clone()), _ => None }).collect()
    }

    #[test]
    fn wheel_fires_single_scroll_event_and_no_spurious_raf() {
        let tall = "<body style='margin:0'><div style='height:2000px'>tall</div></body>";
        let mut quiet = page(tall, false);
        input(&mut quiet, wheel(40.));
        assert_eq!(quiet.paint_tree().viewport_scroll.y, 40.);
        assert!(!quiet.has_pending_raf(), "no listener, no frame to wake for");
        let mut p = page(tall, true);
        eval(&mut p, "var n=0,e=0;addEventListener('scroll',()=>n++);addEventListener('scrollend',()=>e++)");
        input(&mut p, wheel(40.));
        p.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "n+'/'+e"), "1/1", "one scroll and one scrollend per wheel tick");
        input(&mut p, wheel(-400.));
        input(&mut p, wheel(-40.));
        p.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "n"), "2", "a tick at the scroll limit moves nothing and fires nothing");
        // `scrollTo(x, y)`, then a `scrollend` listener added after the call: the instant
        // move's events wait for the next frame, so the late listener still hears its end.
        eval(&mut p, "var late=0;scrollTo(0,120);document.addEventListener('scrollend',()=>late++)");
        p.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "late"), "1", "a scrollend listener added after scrollTo() hears it");
    }

    #[test]
    fn scroll_gesture_defers_hover_until_end() {
        let mut html = String::from("<body style='margin:0'>");
        for i in 0..50 {
            html.push_str(&format!("<a href='/l{i}' style='display:block;height:40px'>link {i}</a>"));
        }
        let mut p = page(&html, false);
        let ev = input(&mut p, WebInputEvent::MouseMove { x: 100., y: 20. });
        assert_eq!(hovered(&ev), [Some("https://t.test/l0".to_string())]);
        assert!(p.set_scroll_gesture_active(true, &mut FixedTextMeasurer).is_empty());
        let mut during = Vec::new();
        for _ in 0..5 {
            during.extend(hovered(&input(&mut p, wheel(40.))));
        }
        assert!(during.is_empty(), "no hover work during the gesture: {during:?}");
        assert_eq!(p.paint_tree().viewport_scroll.y, 200.);
        let ev = p.set_scroll_gesture_active(false, &mut FixedTextMeasurer);
        assert_eq!(hovered(&ev), [Some("https://t.test/l5".to_string())], "one update at the resting target");
        assert!(hovered(&p.set_scroll_gesture_active(false, &mut FixedTextMeasurer)).is_empty(), "ending twice does nothing");
    }
}
