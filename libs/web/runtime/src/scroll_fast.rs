#![forbid(unsafe_code)]
//! Viewport-windowed display-list cache and indexed hit-test helpers for `WebHost`.

use crate::events_js::EventTargetKey;
use crate::style_inval::{AttrInvalidator, PseudoFilters};
use crate::svg_embed::SvgRuleIndex;
use crate::tree_build::{dom_node, layout_id, Styles, PSEUDO_ID_BASE};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use makepad_web_css::{map_point, resolve_transform_matrix, Display, Overflow, Position, PropId, TransformOp, VisualBox};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintContent, PaintableTree};
use crate::js_host::WebHost;
use makepad_web_paint::{
    build_display_list_windowed, hit_test_indexed, HitResult, PaintIndex, WindowedDisplayList,
};
use makepad_web_types::{DisplayItem, DisplayList, Point, Rect, Size};

/// What building a frame did to the frame's display list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameChange {
    /// The list is the one built last time, untouched.
    Same,
    /// Only the root scroll offset (and the fixed transforms) moved.
    Scrolled,
    /// A new list was built; [`PaintCache::rebuilt_matches_previous`] compares it.
    Rebuilt,
}

/// The next frame structure generation; process-wide so no two lists share one.
static NEXT_STRUCTURE_GEN: AtomicU64 = AtomicU64::new(1);

fn next_structure_gen() -> u64 {
    NEXT_STRUCTURE_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Per-document spatial & windowed-paint cache stored on `WebHost`.
pub(crate) struct PaintCache {
    index: Option<PaintIndex>,
    windowed: Option<WindowedDisplayList>,
    /// The list last built, kept (moved, never cloned) when `windowed` is dropped, so the
    /// session can show it until the next build and compare a rebuild against it.
    previous: Option<DisplayList>,
    pub(crate) layout_gen: u64,
    pub(crate) paint_gen: u64,
    inner_scroll_dirty: bool,
    pub(crate) pseudo_filters: Option<PseudoFilters>,
    pub(crate) attr_invalidator: Option<AttrInvalidator>,
    pub(crate) svg_doc_index: Option<SvgRuleIndex>,
    pub(crate) svg_shadow_indices: HashMap<NodeId, SvgRuleIndex>,
    /// Ordered list of inline `<svg>` nodes that currently contribute referable `<defs>` to `DOC_DEFS`.
    pub(crate) doc_defs_order: Vec<NodeId>,
    /// Bumped (from the process-wide counter) each time the frame's list is built anew.
    pub(crate) structure_gen: u64,
}

impl Default for PaintCache {
    fn default() -> Self {
        Self {
            index: None, windowed: None, previous: None, layout_gen: 0, paint_gen: 0, inner_scroll_dirty: false,
            pseudo_filters: None, attr_invalidator: None, svg_doc_index: None, svg_shadow_indices: HashMap::new(),
            doc_defs_order: Vec::new(), structure_gen: next_structure_gen(),
        }
    }
}

impl PaintCache {
    /// Temporarily moves out the cached `PaintIndex` so callers can borrow the rest of `WebHost`
    /// without cloning the spatial index; restore via [`Self::restore_index`].
    pub(crate) fn take_index(&mut self) -> Option<PaintIndex> {
        self.index.take()
    }

    pub(crate) fn restore_index(&mut self, index: PaintIndex) {
        self.index = Some(index);
    }

    /// Call after `paint_tree` is rebuilt by layout.
    pub(crate) fn invalidate_layout(&mut self) {
        self.index = None;
        self.drop_window();
        self.inner_scroll_dirty = false;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    /// Incrementally refreshes `PaintIndex` for locally relaid-out subtrees (`O(|subtree| + depth)`),
    /// dropping only the cached windowed display list without rebuilding the whole spatial index.
    pub(crate) fn refresh_index_subtrees(&mut self, tree: &makepad_web_layout::PaintableTree, roots: &[usize]) {
        if let Some(index) = self.index.as_mut() {
            for &root in roots {
                index.refresh_subtree(tree, root);
            }
        }
        self.drop_window();
        self.inner_scroll_dirty = false;
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    /// Call when paint-only fields (form controls, paint-only `:hover`) mutate `paint_tree`
    /// without changing layout geometry or stacking structure.
    pub(crate) fn invalidate_paint(&mut self) {
        self.drop_window();
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    /// Call when an inner scroll container's `scroll_offset` changes (keeps `PaintIndex`!).
    pub(crate) fn invalidate_inner_scroll(&mut self) {
        self.drop_window();
        self.inner_scroll_dirty = true;
        self.paint_gen = self.paint_gen.wrapping_add(1);
    }

    fn drop_window(&mut self) {
        if let Some(win) = self.windowed.take() {
            self.previous = Some(win.list);
        }
    }

    /// The windowed list of the last frame built, with its window and shift metadata.
    pub(crate) fn windowed(&self) -> Option<&WindowedDisplayList> {
        self.windowed.as_ref()
    }

    /// The list of the last frame built (or carried over from the previous document).
    pub(crate) fn frame_list(&self) -> Option<&DisplayList> {
        self.windowed.as_ref().map(|w| &w.list).or(self.previous.as_ref())
    }

    /// Moves the last frame's list out, for the next document's cache to carry.
    pub(crate) fn take_frame_list(&mut self) -> Option<DisplayList> {
        self.windowed.take().map(|w| w.list).or_else(|| self.previous.take())
    }

    /// Starts a new document's cache with the list the previous document showed.
    pub(crate) fn carry_frame_list(&mut self, list: Option<DisplayList>) {
        if self.windowed.is_none() {
            self.previous = list;
        }
    }

    /// After a [`FrameChange::Rebuilt`]: whether the new list equals the one before it
    /// (a full comparison, paid only on rebuilds).
    pub(crate) fn rebuilt_matches_previous(&self) -> bool {
        self.previous.is_some() && self.previous.as_ref() == self.windowed.as_ref().map(|w| &w.list)
    }

    /// Drops the previous list once a current one is built.
    pub(crate) fn release_previous(&mut self) {
        if self.windowed.is_some() {
            self.previous = None;
        }
    }

    /// Returns the cached `PaintIndex`, building it lazily on first access after layout.
    pub(crate) fn index_for(&mut self, tree: &makepad_web_layout::PaintableTree) -> &PaintIndex {
        self.index.get_or_insert_with(|| PaintIndex::build(tree))
    }

    /// Call when stylesheets or shadow style engines change.
    pub(crate) fn invalidate_hover_filter(&mut self) {
        self.pseudo_filters = None;
        self.attr_invalidator = None;
        self.svg_doc_index = None;
        self.svg_shadow_indices.clear();
    }

    pub(crate) fn ensure_index<'a>(&'a mut self, tree: &makepad_web_layout::PaintableTree) -> &'a PaintIndex {
        if self.index.is_none() {
            self.index = Some(PaintIndex::build(tree));
        }
        self.index.as_ref().expect("index initialized")
    }
}

/// Overscan margin around the visible viewport: three quarters of a viewport vertically
/// (384..640 px), so the browser's compositor can scroll a whole flick ahead of a busy page
/// without showing anything the list does not cover, and typical scroll ticks stay inside
/// the cached window for O(1) `shift_scroll`.
fn overscan_for(viewport: Size) -> Size {
    let ox = (viewport.width * 0.25).clamp(128.0, 384.0);
    let oy = (viewport.height * 0.75).clamp(384.0, 640.0);
    Size::new(ox, oy)
}

/// Whether `scroll` has used up more than half of `window`'s margin on a side where the
/// document goes on past the window: the list is then built again around `scroll`, so the
/// compositor that scrolls it keeps room ahead of it. A window already at the document's edge
/// on that side has nothing more to cover there. The document spans `content` from `min`, the
/// root's smallest scroll (negative where its overflow grows to the left or up).
fn needs_recenter(window: Rect, scroll: Point, viewport: Size, overscan: Size, content: Size, min: Point) -> bool {
    let (hx, hy) = (overscan.width * 0.5, overscan.height * 0.5);
    (scroll.x - window.x < hx && window.x > min.x)
        || (window.right() - (scroll.x + viewport.width) < hx && window.right() < min.x + content.width)
        || (scroll.y - window.y < hy && window.y > min.y)
        || (window.bottom() - (scroll.y + viewport.height) < hy && window.bottom() < min.y + content.height)
}

impl WebHost {
    /// Spatial-index accelerated hit test (O(log N + depth)).
    pub(crate) fn hit_test_fast(&mut self, point: Point) -> Option<HitResult> {
        let idx = self.paint_cache.ensure_index(&self.paint_tree);
        hit_test_indexed(&self.paint_tree, idx, point)
    }

    /// Builds or shifts the viewport-windowed display list for the current scroll position;
    /// the list stays in the cache (read it with [`PaintCache::frame_list`]), never cloned here.
    ///
    /// - When the scroll did not move and the cached window still applies, nothing changes: O(1).
    /// - When only `viewport_scroll` moved within the overscan margin (and no sticky /
    ///   fixed-background / clipped-fixed elements intersect the window), updates root
    ///   `PushScroll` and fixed transforms in O(1 + N_fixed), unless the scroll has used up
    ///   half the margin on a side where the document goes on ([`needs_recenter`]).
    /// - Otherwise rebuilds only the visible viewport + overscan in O(log N + N_visible),
    ///   centred on the scroll.
    pub(crate) fn build_frame_display_list(&mut self) -> FrameChange {
        crate::interaction::carousel_active::frame_reconcile(self);
        let viewport = self.viewport;
        let scroll = self.paint_tree.viewport_scroll;
        let overscan = overscan_for(viewport);
        let content = self.paint_tree.content_size;
        if !self.paint_cache.inner_scroll_dirty {
            if let Some(win) = self.paint_cache.windowed.as_mut() {
                if win.can_shift_scroll(viewport, scroll) {
                    let at = match win.list.items.first() {
                        Some(DisplayItem::PushScroll { id, offset }) if id.0 == 0 => Some(*offset),
                        _ => None,
                    };
                    if at == Some(scroll) {
                        return FrameChange::Same;
                    }
                    let min = makepad_web_paint::root_scroll_bounds(&self.paint_tree).0;
                    if !needs_recenter(win.window_rect, scroll, viewport, overscan, content, min) && win.shift_scroll(scroll) {
                        return FrameChange::Scrolled;
                    }
                }
            }
        }
        self.paint_cache.drop_window();
        let idx = self.paint_cache.ensure_index(&self.paint_tree);
        let win = build_display_list_windowed(&self.paint_tree, idx, viewport, overscan);
        self.paint_cache.windowed = Some(win);
        self.paint_cache.inner_scroll_dirty = false;
        self.paint_cache.structure_gen = next_structure_gen();
        FrameChange::Rebuilt
    }
}

/// Where a non-passive `wheel` listener (or an `onwheel` attribute) may cancel a wheel, so the
/// compositor leaves the wheel to the page there: nowhere (the usual case), anywhere, or over
/// these elements' boxes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NonPassiveWheelTargets {
    None,
    FullViewport,
    Elements(Vec<NodeId>),
}

impl NonPassiveWheelTargets {
    /// Sorted, so the rects of the same targets come out in the same order every frame.
    fn of(mut nodes: Vec<NodeId>) -> Self {
        if nodes.is_empty() { return Self::None; }
        nodes.sort_unstable();
        nodes.dedup();
        Self::Elements(nodes)
    }

    /// Both sets of targets: the whole viewport when either covers it.
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::FullViewport, _) | (_, Self::FullViewport) => Self::FullViewport,
            (Self::None, o) | (o, Self::None) => o,
            (Self::Elements(mut a), Self::Elements(b)) => { a.extend(b); Self::of(a) }
        }
    }
}

/// Sorts the targets of non-passive wheel listeners (an `onwheel` attribute counts as one on
/// its node): the page's window, document, root and body cover the whole viewport; a frame's
/// window, document, root and body cover its `<iframe>`; any other element its own boxes.
/// Targets in no shown document hear no wheel and are left out. O(targets × tree depth).
pub(crate) fn wheel_targets(h: &WebHost, targets: impl IntoIterator<Item = EventTargetKey>) -> NonPassiveWheelTargets {
    let mut nodes = Vec::new();
    for target in targets {
        let reach = match target {
            EventTargetKey::TopWindow => return NonPassiveWheelTargets::FullViewport,
            EventTargetKey::FrameWindow(iframe) => h.frames.by_iframe.get(&iframe)
                .is_some_and(|f| f.active && h.is_in_active_doc(iframe)).then_some(Some(iframe)),
            EventTargetKey::Node(n) => node_reach(h, n),
        };
        match reach {
            Some(None) => return NonPassiveWheelTargets::FullViewport,
            Some(Some(n)) => nodes.push(n),
            None => {}
        }
    }
    NonPassiveWheelTargets::of(nodes)
}

/// What a wheel listener on `n` covers: the whole viewport (`Some(None)`), an element's boxes,
/// or nothing (`None`) when `n` is in no shown document.
fn node_reach(h: &WebHost, n: NodeId) -> Option<Option<NodeId>> {
    let doc = h.owner_document(n);
    if !h.is_in_active_doc(n) || h.events.detached_frame_docs.contains(&doc) { return None; }
    // The document, its root and its body: the targets whose wheel listeners default to passive.
    let root = crate::events_extra::is_default_passive_target(h, "wheel", Some(n));
    if doc == h.page.doc { return Some((!root).then_some(n)); }
    h.frames.frame_of_doc(doc).map(|iframe| Some(if root { iframe } else { n }))
}

/// How deep `display: contents` elements nested in each other are followed; deeper, the
/// whole viewport is left to the page.
const MAX_CONTENTS_DEPTH: usize = 64;

/// The rects of the page's viewport (CSS px) where the compositor leaves a wheel to the page
/// for `targets`: the elements' boxes with their visible overflow where the user sees them
/// (through scrolls, sticky offsets, 2D transforms, overflow clips and frames), clipped to the
/// viewport. Where a box cannot be told (layout pending, a 3D transform), the whole viewport.
/// O(elements × tree depth), per frame the site publishes.
pub(crate) fn non_passive_wheel_rects(h: &WebHost, targets: &NonPassiveWheelTargets, viewport: Size) -> Vec<Rect> {
    let screen = Rect::new(0.0, 0.0, viewport.width, viewport.height);
    let nodes = match targets {
        NonPassiveWheelTargets::None => return Vec::new(),
        NonPassiveWheelTargets::FullViewport => return vec![screen],
        NonPassiveWheelTargets::Elements(nodes) => nodes,
    };
    let mut boxes = Vec::new();
    if !nodes.iter().all(|&n| element_rects(h, n, 0, &mut boxes))
        || !collect_extra_boxes(h, nodes, &mut boxes)
    {
        return vec![screen];
    }
    let mut rects = Vec::with_capacity(boxes.len());
    for r in boxes {
        if ![r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite()) { return vec![screen]; }
        let r = clip(r, screen, true, true);
        if r.width > 0.0 && r.height > 0.0 { rects.push(r); }
    }
    rects
}

/// Pushes the page-viewport rects of the boxes a wheel over which reaches `n` (an element or a
/// shadow root); false when they cannot be told.
fn element_rects(h: &WebHost, n: NodeId, depth: usize, out: &mut Vec<Rect>) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    if frame_unrendered(h, doc) { return true; }
    let Some((tree, styles, owners)) = doc_render(h, doc) else { return false };
    let shadow = dom.node(n).is_some_and(|x| x.is_shadow_root());
    // No wheel lands on a text or comment node.
    if !shadow && dom.element_data(n).is_none() { return true; }
    let display = styles.elements.get(&n).map(|s| s.box_style.display);
    if display == Some(Display::None) { return true; }
    if (styles.before.contains_key(&n) || styles.after.contains_key(&n)) && !push_pseudo_boxes(h, doc, tree, owners, n, out) {
        return false;
    }
    if let Some(index) = tree.index_of(layout_id(n)) {
        return page_rect(h, doc, tree, index).map(|r| out.push(r)).is_some();
    }
    let slot = dom.element_data(n).is_some_and(|e| e.is_html("slot"));
    if !shadow && !slot && display != Some(Display::Contents) {
        // No box: nothing renders it (so no wheel reaches it), or layout has not caught up.
        return !layout_pending(h, doc) && unrendered(dom, styles, n);
    }
    if depth > MAX_CONTENTS_DEPTH { return false; }
    // No box of its own: its rendered children's, and the box holding its own text.
    let kids: Vec<NodeId> = match dom.shadow_root(n).filter(|_| !shadow) {
        Some(root) => dom.children(root).collect(),
        None if slot => Some(dom.assigned_nodes(n, true)).filter(|a| !a.is_empty()).unwrap_or_else(|| dom.children(n).collect()),
        None => dom.children(n).collect(),
    };
    kids.into_iter().all(|c| if dom.element_data(c).is_some() {
        element_rects(h, c, depth + 1, out)
    } else if dom.node(c).is_some_and(|x| x.is_text()) && dom.character_data(c).is_some_and(|t| !t.trim().is_empty()) {
        holder_rect(h, n, out)
    } else {
        true
    })
}

/// Pushes any `::before`/`::after` boxes owned by `n`.
fn push_pseudo_boxes(
    h: &WebHost,
    doc: NodeId,
    tree: &PaintableTree,
    owners: &HashMap<LayoutNodeId, NodeId>,
    n: NodeId,
    out: &mut Vec<Rect>,
) -> bool {
    for (i, pn) in tree.nodes.iter().enumerate() {
        if let Some(id) = pn.id.filter(|id| id.0 >= PSEUDO_ID_BASE && dom_node(*id, owners) == Some(n)) {
            let _ = id;
            let Some(r) = page_rect(h, doc, tree, i) else { return false };
            out.push(r);
        }
    }
    true
}

/// Pushes viewport-fixed descendants (excluded from `overflow_rect`) and secondary split boxes
/// owned by any target element in `nodes`.
fn collect_extra_boxes(h: &WebHost, nodes: &[NodeId], out: &mut Vec<Rect>) -> bool {
    let mut by_doc: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
    for &n in nodes {
        by_doc.entry(h.owner_document(n)).or_default().insert(n);
    }
    for (doc, targets) in by_doc {
        if frame_unrendered(h, doc) { continue; }
        let Some((tree, styles, owners)) = doc_render(h, doc) else { return false };
        for (i, pn) in tree.nodes.iter().enumerate() {
            let Some(id) = pn.id else { continue };
            let fixed = is_paint_viewport_fixed(tree, i);
            let extra_split = id.0 < PSEUDO_ID_BASE && tree.index_of(id) != Some(i);
            if !fixed && !extra_split { continue; }
            let Some(owner) = dom_node(id, owners) else { continue };
            if targets.iter().all(|&t| styles.elements.get(&t).is_some_and(|s| s.box_style.display == Display::None)) {
                continue;
            }
            let hit = if extra_split {
                targets.contains(&owner)
            } else {
                has_ancestor_in(&h.page.dom, owner, &targets)
            };
            if hit {
                let Some(r) = page_rect(h, doc, tree, i) else { return false };
                out.push(r);
            }
        }
    }
    true
}

fn has_ancestor_in(dom: &Dom, mut cur: NodeId, targets: &HashSet<NodeId>) -> bool {
    loop {
        if targets.contains(&cur) { return true; }
        let Some(up) = dom.parent(cur).or_else(|| dom.shadow_host(cur)) else { return false };
        cur = up;
    }
}

/// Pushes the rect of the nearest box above the boxless `n`, the one that lays out its text.
fn holder_rect(h: &WebHost, n: NodeId, out: &mut Vec<Rect>) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    let Some((tree, _, _)) = doc_render(h, doc) else { return false };
    let mut cur = dom.parent(n).or_else(|| dom.shadow_host(n));
    while let Some(a) = cur {
        if let Some(index) = tree.index_of(layout_id(a)) {
            return page_rect(h, doc, tree, index).map(|r| out.push(r)).is_some();
        }
        cur = dom.parent(a).or_else(|| dom.shadow_host(a));
    }
    false
}

/// The laid-out tree, styles and owners of `doc`: the page's, or a shown frame's.
fn doc_render(h: &WebHost, doc: NodeId) -> Option<(&PaintableTree, &Styles, &HashMap<LayoutNodeId, NodeId>)> {
    if doc == h.page.doc { return Some((&h.paint_tree, &h.styles, &h.owners)); }
    let frame = h.frames.by_iframe.get(&h.frames.frame_of_doc(doc)?)?;
    Some((&frame.render.paint_tree, &frame.render.styles, &frame.render.owners))
}

/// Whether `doc` is inside an unrendered (`display: none`, unslotted, closed `<details>`) `<iframe>`.
fn frame_unrendered(h: &WebHost, mut doc: NodeId) -> bool {
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
        if doc == h.page.doc { return false; }
        let Some(iframe) = h.frames.frame_of_doc(doc) else { return true };
        let parent = h.owner_document(iframe);
        let Some((_, styles, _)) = doc_render(h, parent) else { return false };
        if !layout_pending(h, parent) && unrendered(&h.page.dom, styles, iframe) { return true; }
        doc = parent;
    }
    false
}

/// Whether `doc`'s laid-out tree lags its DOM or styles.
fn layout_pending(h: &WebHost, doc: NodeId) -> bool {
    h.dirty.layout_pending() || h.dirty.style
        || h.frames.frame_of_doc(doc).and_then(|f| h.frames.by_iframe.get(&f)).is_some_and(|f| f.render.dirty_layout)
}

/// Whether `n` lies where nothing renders: under `display: none`, in a shadow host's child no
/// slot takes, or in a closed `<details>` past its summary.
fn unrendered(dom: &Dom, styles: &Styles, n: NodeId) -> bool {
    let mut cur = Some(n);
    while let Some(x) = cur {
        if styles.elements.get(&x).is_some_and(|s| s.box_style.display == Display::None) { return true; }
        let parent = dom.parent(x);
        if let Some(p) = parent.filter(|_| dom.element_data(x).is_some()) {
            if dom.shadow_root(p).is_some() && dom.assigned_slot(x).is_none() { return true; }
            let closed = dom.element_data(p).is_some_and(|e| e.is_html("details") && e.attr("open").is_none());
            if closed && dom.children(p).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("summary"))) != Some(x) {
                return true;
            }
        }
        cur = parent.or_else(|| dom.shadow_host(x));
    }
    false
}

/// Box `index` of `doc`'s tree, with its visible overflow, in the page's viewport: up through
/// the box's ancestors and every frame it is in, each frame clipped to its `<iframe>`'s content
/// box. `None` under a 3D transform or perspective, which this does not map.
fn page_rect(h: &WebHost, mut doc: NodeId, tree: &PaintableTree, mut index: usize) -> Option<Rect> {
    // A box broken over lines or columns: the box holding it covers every fragment.
    while tree.nodes[index].fragment_count > 1 { index = tree.nodes[index].parent?; }
    let n = &tree.nodes[index];
    let (bs, o) = (&n.style.box_style, n.overflow_rect);
    let mut rect = n.border_box;
    let (visual, clip_margin) = bs.overflow_clip_margin();
    let clip_edge = match visual {
        VisualBox::BorderBox => n.border_box,
        VisualBox::PaddingBox => n.padding_box,
        VisualBox::ContentBox => n.content_box,
    };
    // What overflows a box that does not clip it (or fits its clip-margin) is the box's too.
    if bs.overflow_x == Overflow::Visible {
        let (l, r) = (rect.x.min(o.x), rect.right().max(o.right()));
        (rect.x, rect.width) = (l, r - l);
    } else if bs.overflow_x == Overflow::Clip && clip_margin > 0.0 {
        let (l, r) = (rect.x.min(o.x.max(clip_edge.x - clip_margin)), rect.right().max(o.right().min(clip_edge.right() + clip_margin)));
        (rect.x, rect.width) = (l, r - l);
    }
    if bs.overflow_y == Overflow::Visible {
        let (t, b) = (rect.y.min(o.y), rect.bottom().max(o.bottom()));
        (rect.y, rect.height) = (t, b - t);
    } else if bs.overflow_y == Overflow::Clip && clip_margin > 0.0 {
        let (t, b) = (rect.y.min(o.y.max(clip_edge.y - clip_margin)), rect.bottom().max(o.bottom().min(clip_edge.bottom() + clip_margin)));
        (rect.y, rect.height) = (t, b - t);
    }
    let mut rect = in_viewport(tree, index, rect)?;
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
        if doc == h.page.doc { return Some(rect); }
        let iframe = h.frames.frame_of_doc(doc)?;
        doc = h.owner_document(iframe);
        let (outer, outer_styles, _) = doc_render(h, doc)?;
        let Some(at) = outer.index_of(layout_id(iframe)) else {
            return (!layout_pending(h, doc) && unrendered(&h.page.dom, outer_styles, iframe)).then_some(Rect::ZERO);
        };
        let cb = outer.nodes[at].content_box;
        let shown = clip(rect, Rect::new(0.0, 0.0, cb.width, cb.height), true, true);
        rect = in_viewport(outer, at, Rect::new(cb.x + shown.x, cb.y + shown.y, shown.width, shown.height))?;
    }
    None
}

/// Filter Effects 1 §2: `filter` on the document root does not form a fixed containing block.
fn is_paint_viewport_fixed(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    if n.style.box_style.position != Position::Fixed { return false; }
    let parent_cb = n.parent.is_some_and(|p| tree.nodes[p].style.box_style.establishes_abs_cb());
    if !parent_cb && !tree.is_viewport_fixed(i) { return false; }
    match n.parent {
        None => true,
        Some(0) => {
            let root = &tree.nodes[0].style.box_style;
            !(root.has_transform() || !root.backdrop_filter.is_empty() || root.will_change(true))
        }
        Some(p) => !tree.nodes[p].style.box_style.establishes_abs_cb(),
    }
}

/// `rect`, in box `index`'s layout space, where its document's viewport shows it, matching the
/// painter's transforms, effective scrolls, overflow clips, sticky offsets and fixed blocks.
fn in_viewport(tree: &PaintableTree, index: usize, mut rect: Rect) -> Option<Rect> {
    if rect.width <= 0.0 || rect.height <= 0.0 { return Some(Rect::ZERO); }
    let clips = |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
    let (mut cur, mut fixed) = (Some(index), false);
    while let Some(i) = cur {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        // The root's scroll and overflow are the viewport's.
        if i != index && i != 0 {
            if clips(bs.overflow_x) { rect.x -= n.scroll_offset.x; }
            if clips(bs.overflow_y) { rect.y -= n.scroll_offset.y; }
            rect = clip(rect, n.padding_box, clips(bs.overflow_x), clips(bs.overflow_y));
            if rect.width <= 0.0 || rect.height <= 0.0 { return Some(Rect::ZERO); }
        }
        if bs.has_perspective() || bs.transform_style_preserve_3d() { return None; }
        if bs.has_transform() && n.content != PaintContent::Inline {
            if bs.transform_list().iter().any(is_3d) { return None; }
            let ref_box = match bs.ext.as_deref().and_then(|e| e.extra(PropId::TransformBox)) {
                Some("content-box" | "fill-box") => n.content_box,
                _ => n.border_box,
            };
            let oz = bs.ext.as_deref().map_or(0.0, |e| e.transform_origin_z);
            let m = if oz == 0.0 {
                bs.transform_matrix(ref_box)?
            } else {
                let list = bs.transform_list();
                let mut ops = Vec::with_capacity(list.len() + 2);
                ops.push(TransformOp::TranslateZ(oz));
                ops.extend_from_slice(&list);
                ops.push(TransformOp::TranslateZ(-oz));
                resolve_transform_matrix(&ops, &bs.transform_origin, ref_box)?
            };
            rect = map_rect(m, rect);
        }
        if bs.position == Position::Sticky && n.parent.is_some_and(|p| tree.nodes[p].id.is_none()) {
            return None;
        }
        let sticky = tree.sticky_offset(i);
        rect.x += sticky.x;
        rect.y += sticky.y;
        fixed |= is_paint_viewport_fixed(tree, i);
        cur = n.parent;
    }
    if !fixed {
        rect.x -= tree.viewport_scroll.x;
        rect.y -= tree.viewport_scroll.y;
    }
    Some(rect)
}

fn is_3d(op: &TransformOp) -> bool {
    matches!(op, TransformOp::RotateAxis { .. } | TransformOp::Scale3(..) | TransformOp::TranslateZ(_) | TransformOp::Matrix3d(_))
}

/// The bounds of `r` mapped by the affine `m`; a translation keeps the size exact.
fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    if m[..4] == [1.0, 0.0, 0.0, 1.0] { return Rect::new(r.x + m[4], r.y + m[5], r.width, r.height); }
    let corners = [Point::new(r.x, r.y), Point::new(r.right(), r.y), Point::new(r.x, r.bottom()), Point::new(r.right(), r.bottom())]
        .map(|p| map_point(m, p));
    let (mut lo, mut hi) = (corners[0], corners[0]);
    for p in &corners[1..] {
        (lo.x, lo.y, hi.x, hi.y) = (lo.x.min(p.x), lo.y.min(p.y), hi.x.max(p.x), hi.y.max(p.y));
    }
    Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
}

/// `r` clipped to `c` on the axes asked for; an emptied axis keeps zero size.
fn clip(r: Rect, c: Rect, x: bool, y: bool) -> Rect {
    let mut out = r;
    if x {
        out.x = r.x.max(c.x);
        out.width = (r.right().min(c.right()) - out.x).max(0.0);
    }
    if y {
        out.y = r.y.max(c.y);
        out.height = (r.bottom().min(c.bottom()) - out.y).max(0.0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::FrameChange;
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Point, Size, WebInputEvent};

    fn frames(events: &[RuntimeEvent]) -> usize {
        events.iter().filter(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))).count()
    }

    fn root_scroll(page: &PageSession) -> Option<Point> {
        match page.display_list()?.items.first()? {
            DisplayItem::PushScroll { offset, .. } => Some(*offset),
            _ => None,
        }
    }

    #[test]
    fn scroll_fast_frame_gen_skips_duplicate_frame_emission() {
        let mut html = String::from("<!doctype html><body style='margin:0'>");
        for i in 0..200 {
            html.push_str(&format!("<p style='height:40px;margin:0'>row {i}</p>"));
        }
        let config = RuntimeConfig { enable_js: false, ..RuntimeConfig::default() };
        let mut page = PageSession::new(Size::new(400., 300.), config);
        let m = &mut FixedTextMeasurer;
        let ev = page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, m);
        assert_eq!(frames(&ev), 1, "the first frame goes out");
        assert_eq!(frames(&page.poll(m)), 0, "a turn that changes nothing emits nothing");
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Same, "an untouched list is reused as is");
        let wheel = WebInputEvent::Wheel { x: 100.0, y: 100.0, dx: 0.0, dy: 10.0 };
        let ev = page.handle_command(PageCommand::Input(wheel.clone()), m);
        assert_eq!(frames(&ev), 1, "an in-overscan scroll emits one frame");
        assert_eq!(root_scroll(&page), Some(Point::new(0.0, 10.0)), "the shown list is the shifted one");
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Same);
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 20.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Scrolled, "a shift, no rebuild");
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 10.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Scrolled);
        // A paint invalidation rebuilds an identical list: compared once, not emitted.
        page.host.paint_cache.invalidate_paint();
        assert_eq!(root_scroll(&page), Some(Point::new(0.0, 10.0)), "the dropped list stays readable");
        page.host.dirty.paint = true;
        assert_eq!(frames(&page.poll(m)), 0, "an identical rebuild is not emitted");
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Same);
        // Far beyond the overscan window: a rebuild that differs goes out once.
        let ev = page.scroll_viewport_to(0.0, 4000.0, m);
        assert_eq!(frames(&ev), 1, "a scroll past the window rebuilds and emits");
        assert_eq!(root_scroll(&page), Some(Point::new(0.0, 4000.0)));
        assert_eq!(frames(&page.poll(m)), 0);
        // A 400x300 viewport has a 384 px margin above and below. Inside half of it the list
        // shifts; past half, with more page below, it is built again around the scroll.
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 4150.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Scrolled, "half the margin is left");
        page.host.paint_tree.viewport_scroll = Point::new(0.0, 4200.0);
        assert_eq!(page.host.build_frame_display_list(), FrameChange::Rebuilt, "the window slides ahead of the scroll");
        let window = page.host.paint_cache.windowed().expect("a window").window_rect;
        assert_eq!((window.y, window.bottom()), (4200.0 - 384.0, 4200.0 + 300.0 + 384.0), "centred on the scroll");
    }
}
