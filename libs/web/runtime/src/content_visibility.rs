#![forbid(unsafe_code)]
//! `content-visibility` (CSS Containment 3 §4). An `auto` element skips its contents until a
//! rendering update finds it near the viewport, and while it is away from it, unless someone uses
//! them: they are focused, selected or in the top layer. Each change queues
//! `contentvisibilityautostatechange`.
//!
//! The state lives with the remembered sizes (`remembered_size.rs`), which layout reads: a box
//! that skips its contents has the used value `hidden`. Pages without an `auto` element pay one
//! test of a flag; others one pass over the auto-sized elements per laid out or painted update, and
//! a walk up from the focus, the selection and each top-layer element per flush.

use crate::js_host::WebHost;
use crate::ranges::{compare, same_tree, LiveRange, Point as RangePoint};
use crate::shadow_js::flat_tree_parent;
use crate::session::{geometry_stamp, PageSession};
use crate::tree_build::{layout_id, Styles};
use makepad_web_css::{ComputedStyle, PropId, VisualBox};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{Point, TextMeasurer};
use std::collections::{HashMap, HashSet};

pub(crate) const STATE_CHANGE: &str = "contentvisibilityautostatechange";

/// What is known of one element's skipped contents, and the content-box size it has without them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Remembered {
    /// The last remembered size, by logical axis so that it survives a change of writing mode.
    pub inline: Option<f32>,
    pub block: Option<f32>,
    /// Whether `content-visibility: auto` skips the contents; `None` until determined.
    pub skipped: Option<bool>,
    /// The state the last event told of.
    pub told: Option<bool>,
}

pub(crate) type RememberedMap = HashMap<NodeId, Remembered>;

pub(crate) fn is_auto(style: &ComputedStyle) -> bool {
    style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::ContentVisibility)) == Some("auto")
}

/// Whether the box `n` skips its contents; with `auto` false only for `hidden` ones.
pub(crate) fn skips(n: &PaintNode, auto: bool) -> bool {
    n.content != PaintContent::Inline && n.style.box_style.skips_contents()
        && (auto || n.style.box_style.ext.as_ref().is_some_and(|e| !e.auto_offscreen))
}

/// Whether the box at `i` is in contents that are skipped; with `auto` false only `hidden` ones.
pub(crate) fn in_skipped(tree: &PaintableTree, i: usize, auto: bool) -> bool {
    std::iter::successors(tree.nodes[i].parent, |&i| tree.nodes[i].parent).any(|i| skips(&tree.nodes[i], auto))
}

/// Whether `node` has a box that skips its contents.
pub(crate) fn skips_contents(h: &WebHost, node: NodeId) -> bool {
    h.holder_tree(node).and_then(|t| t.find(layout_id(node))).is_some_and(|n| skips(n, true))
}

/// What decides which contents are used: while it is the same, no more of them are.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct UsedStamp { generation: u64, focus: Option<NodeId>, selected: Option<LiveRange>, top_layer: usize }

/// What the states were last determined from: the contents in use, and where the boxes were.
pub(crate) type JudgedStamp = (UsedStamp, (u64, u64, Point));

fn selected(h: &WebHost) -> Option<LiveRange> {
    h.selected_range.and_then(|(id, _)| h.ranges.get(&id)).copied().filter(|r| r.start != r.end)
}

/// The flat-tree parent of `n`, or the frame whose document it is.
fn outward(h: &WebHost, n: NodeId) -> Option<NodeId> {
    flat_tree_parent(&h.page.dom, &h.shadow, n).or_else(|| h.frames.by_doc.get(&n).copied())
}

/// The elements whose contents someone uses, so that they are not skipped.
struct Used {
    /// Those and the flat-tree ancestors of them, out through the frames.
    up: HashSet<NodeId>,
    selected: Option<LiveRange>,
}

impl Used {
    fn of(h: &WebHost) -> Self {
        let selected = selected(h);
        let mut up = HashSet::new();
        let media = &h.media;
        let used = h.input.focus.into_iter().chain(selected.iter().flat_map(|r| [r.start.node, r.end.node]))
            .chain(media.modal_dialogs.iter().chain(&media.open_popovers).copied()).chain(media.fullscreen_element);
        for n in used {
            let mut at = Some(n);
            while let Some(n) = at.filter(|&n| up.insert(n)) { at = outward(h, n); }
        }
        Self { up, selected }
    }

    fn has(&self, dom: &Dom, n: NodeId) -> bool {
        let at = RangePoint::new(n, 0);
        self.up.contains(&n) || self.selected.is_some_and(|r| same_tree(dom, r.start.node, n)
            && compare(dom, r.start, at).is_lt() && compare(dom, at, r.end).is_lt())
    }
}

/// How far around the viewport contents are kept rendered, as a part of its size: what scrolls
/// into view has been laid out by then.
const MARGIN: f32 = 1.5;

/// Whether the box `n` of `node`, with its overflow clip margin, is close to the viewport.
fn near_viewport(tree: &PaintableTree, node: NodeId, n: &PaintNode) -> bool {
    let Some(r) = tree.bounding_client_rect(layout_id(node)) else { return false };
    let (mut x0, mut y0, mut x1, mut y1) = (r.x, r.y, r.right(), r.bottom());
    let (visual, margin) = n.style.box_style.overflow_clip_margin();
    if margin > 0.0 && !n.style.box_style.is_scroll_container() {
        let edge = match visual {
            VisualBox::ContentBox => n.content_box,
            VisualBox::PaddingBox => n.padding_box,
            VisualBox::BorderBox => n.border_box,
        };
        let (dx, dy) = (r.x - n.border_box.x, r.y - n.border_box.y);
        x0 = x0.min(edge.x + dx - margin);
        y0 = y0.min(edge.y + dy - margin);
        x1 = x1.max(edge.right() + dx + margin);
        y1 = y1.max(edge.bottom() + dy + margin);
    }
    let near = |from: f32, to: f32, port: f32| to >= -MARGIN * port && from <= (1.0 + MARGIN) * port;
    near(x0, x1, tree.viewport.width) && near(y0, y1, tree.viewport.height)
}

/// What one pass over a document's `auto` elements found.
#[derive(Default)]
struct Found {
    /// A box starts or stops skipping its contents.
    changed: bool,
    /// A box shows its contents for the first time, with perhaps more `auto` elements in them.
    revealed: bool,
    news: Vec<NodeId>,
}

impl Found {
    /// Determines the state of the `auto` elements. Returns those that start or stop skipping
    /// their contents.
    fn judge(&mut self, dom: &Dom, remembered: &mut RememberedMap, styles: &Styles, tree: &PaintableTree, used: &Used) -> Vec<NodeId> {
        let mut flipped = Vec::new();
        for (node, style) in styles.auto_sized_elements() {
            if !is_auto(style) { continue; }
            let old = remembered.get(&node).copied().unwrap_or_default();
            let Some(i) = tree.index_of(layout_id(node)) else { continue };
            let n = &tree.nodes[i];
            if n.content == PaintContent::Inline || in_skipped(tree, i, true) { continue; }
            let skipped = !(used.has(dom, node) || near_viewport(tree, node, n));
            if old.skipped == Some(skipped) && old.told == Some(skipped) { continue; }
            if old.skipped.unwrap_or(true) != skipped { flipped.push(node); }
            self.revealed |= old.skipped.is_none() && !skipped;
            if old.told != Some(skipped) { self.news.push(node); }
            let mut new = Remembered { skipped: Some(skipped), ..old };
            if skipped && old.skipped == Some(false) && old.inline.is_none() && old.block.is_none() {
                // Shown for less than an update: its placeholder would only bring it back.
                let (width, height) = (Some(n.content_box.width), Some(n.content_box.height));
                (new.inline, new.block) = if style.inherited.writing_mode().is_vertical() { (height, width) } else { (width, height) };
            }
            remembered.insert(node, new);
        }
        self.changed |= !flipped.is_empty();
        flipped
    }
}

impl Styles {
    /// Keep a document's cascade in step with the visibility that layout reads.
    /// A hidden ancestor can prune the boundary's style without changing its
    /// remembered visibility. Only live boundaries need a subtree update.
    pub(crate) fn sync_auto_contents(&mut self, remembered: &RememberedMap, layout_pending: bool) -> Vec<NodeId> {
        let mut flipped = Vec::new();
        if !layout_pending { return flipped; }
        let shown = &mut self.containers.shown_auto;
        let elements = &self.elements;
        let visible = |n: &NodeId| remembered.get(n).is_some_and(|r| r.skipped == Some(false));
        let boundary = |n: &NodeId| elements.get(n).is_some_and(crate::tree_build::auto_boundary);
        shown.retain(|n| {
            if visible(n) { return true; }
            if boundary(n) { flipped.push(*n); }
            false
        });
        for &n in &self.auto_sizing {
            if !shown.contains(&n) && visible(&n) && boundary(&n) {
                shown.insert(n);
                flipped.push(n);
            }
        }
        flipped
    }
}

impl WebHost {
    fn has_auto_contents(&self) -> bool {
        !self.styles.auto_sizing.is_empty() || self.frames.by_iframe.values().any(|f| f.active && !f.render.styles.auto_sizing.is_empty())
    }

    fn used_stamp(&self) -> UsedStamp {
        let media = &self.media;
        UsedStamp {
            generation: self.page.dom.generation(), focus: self.input.focus, selected: selected(self),
            top_layer: media.modal_dialogs.len() + media.open_popovers.len() + usize::from(media.fullscreen_element.is_some()),
        }
    }

    /// Whether a box moved or other contents may be used since the states were last determined.
    pub(crate) fn contents_due(&self) -> bool {
        self.has_auto_contents() && self.page.pictures.judged_contents != (self.used_stamp(), geometry_stamp(self))
    }

    /// Shows the skipped contents someone started to use, ahead of the layout that places them.
    pub(crate) fn reveal_used_contents(&mut self) {
        if !self.has_auto_contents() { return; }
        let stamp = self.used_stamp();
        if std::mem::replace(&mut self.page.pictures.used_contents, stamp) == stamp && !self.dirty.layout_pending() { return; }
        let used = Used::of(self);
        let dom = &self.page.dom;
        let remembered = &self.page.pictures.remembered;
        let selected = used.selected.iter().flat_map(|_| remembered.keys()).filter(|&&n| used.has(dom, n));
        let nodes = used.up.iter().chain(selected).copied().collect();
        self.reveal(nodes);
    }

    /// Shows the skipped contents `node` is in and lays them out: only then its place is known.
    pub(crate) fn show_contents_around(&mut self, node: NodeId) {
        if !self.has_auto_contents() { return; }
        let around = std::iter::successors(Some(node), |&n| outward(self, n)).collect();
        if self.reveal(around) { self.ensure_layout_for_js(); }
    }

    /// Shows the skipped contents of those of `nodes` that have some. Whether any has.
    fn reveal(&mut self, mut nodes: Vec<NodeId>) -> bool {
        let remembered = &self.page.pictures.remembered;
        nodes.retain(|n| remembered.get(n).and_then(|r| r.skipped) != Some(false)
            && self.holder_styles(*n).and_then(|s| s.elements.get(n)).is_some_and(is_auto));
        if nodes.is_empty() { return false; }
        nodes.retain(|&n| {
            self.page.pictures.remembered.entry(n).or_default().skipped = Some(false);
            let doc = self.owner_document(n);
            if let Some(f) = self.frames.frame_of_doc(doc).and_then(|f| self.frames.by_iframe.get_mut(&f)) {
                f.render.dirty_layout = true;
                return false;
            }
            true
        });
        if !nodes.is_empty() { crate::session::push_unique(&mut self.dirty.local_layout_roots, nodes); }
        true
    }

    fn judge_contents(&mut self) -> Found {
        self.page.pictures.judged_contents = (self.used_stamp(), geometry_stamp(self));
        let used = Used::of(self);
        let mut found = Found::default();
        let mut remembered = std::mem::take(&mut self.page.pictures.remembered);
        // Each box that starts or stops skipping its contents is laid out again where it is: the
        // rest of the page keeps its boxes, and moves only as far as that box changes size.
        let flipped = found.judge(&self.page.dom, &mut remembered, &self.styles, &self.paint_tree, &used);
        if !flipped.is_empty() { crate::session::push_unique(&mut self.dirty.local_layout_roots, flipped); }
        for f in self.frames.by_iframe.values_mut().filter(|f| f.active) {
            f.render.dirty_layout |= !found.judge(&self.page.dom, &mut remembered, &f.render.styles, &f.render.paint_tree, &used).is_empty();
        }
        self.page.pictures.remembered = remembered;
        self.media.pending_events.extend(found.news.drain(..).map(|n| (n, STATE_CHANGE)));
        found
    }

    /// Restyles what the `auto` elements in `flipped` hold, now that they start or stop skipping
    /// their contents ([`crate::tree_build::ContainerState::shown_auto`]): one that shows them
    /// styles them, one that skips them drops their styles as a full restyle does, and each is
    /// laid out again. Cost: O(elements inside the shown ones). False when only a full restyle
    /// is exact; nothing changed then.
    pub(crate) fn restyle_flipped_contents(&mut self, flipped: Vec<NodeId>) -> bool {
        let doc = self.page.doc;
        let flipped = crate::hover_fast::minimal_roots(&self.page.dom, flipped);
        let mut shown = Vec::new();
        let mut skipped = HashSet::new();
        for n in flipped.into_iter().filter(|&n| self.page.dom.composed_root(n) == doc) {
            if self.styles.containers.shown_auto.contains(&n) { shown.push(n); }
            else { skipped.insert(n); }
        }
        // What runs an animation keeps its effect only through the full reconciliation.
        let dom = &self.page.dom;
        if !skipped.is_empty() && self.animations.animated_nodes.iter().copied().chain(self.base_styles.elements.keys())
            .any(|n| crate::shadow_js::flat_ancestors(dom, n).any(|a| skipped.contains(&a)))
        {
            return false;
        }
        if !shown.is_empty() && !crate::style_restyle::recompute_structural_subtrees(self, &shown, None) {
            return false;
        }
        // A full cascade retains base styles while an effect is running.
        if !self.styles.containers.has_effects {
            for &n in &skipped { crate::tree_build::prune_cached_styles(self, n, false, false); }
        }
        if !skipped.is_empty() && !self.dirty.layout { crate::session::push_unique(&mut self.dirty.local_layout_roots, skipped); }
        true
    }

    /// The state a due [`STATE_CHANGE`] tells `node` of; `None` when it is back where it was.
    pub(crate) fn take_contents_news(&mut self, node: NodeId) -> Option<bool> {
        let state = self.page.pictures.remembered.get_mut(&node)?;
        (state.told != state.skipped).then(|| { state.told = state.skipped; state.skipped }).flatten()
    }
}

impl PageSession {
    /// Determines which `auto` elements skip their contents, and lays out again what that changes.
    /// Contents that show for the first time may hold elements to determine and move others, so
    /// this goes on until none do: each round settles at least one. What else the last layout moved
    /// near the viewport or away from it is left to the next update ([`WebHost::contents_due`]).
    pub(crate) fn update_skipped_contents(&mut self, measurer: &mut dyn TextMeasurer) -> bool {
        if !self.host.has_auto_contents() { return false; }
        let mut laid_out = false;
        loop {
            let found = self.host.judge_contents();
            if found.changed { laid_out |= self.host.flush_layout(measurer); }
            if !found.revealed { return laid_out; }
        }
    }
}

#[cfg(test)]
#[path = "scroll_top_tests.rs"]
mod scroll_top_tests;
