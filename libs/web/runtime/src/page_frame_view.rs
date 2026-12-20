#![forbid(unsafe_code)]
//! One incremental pipeline for every document. The restyle and layout code works on the
//! document in [`WebHost::page`] and the render state beside it; a child document takes that
//! place for the length of a call ([`WebHost::with_frame_view`]), so its changes restyle their
//! subtrees and splice their boxes by the same code as the page's.
//!
//! [`WebHost::deal_out_changes`] gives each document the DOM changes that are in it. A change
//! inside a frame then costs the page O(changes * depth) and no restyle.

use super::*;
use crate::frame_render::FrameRenderState;
use crate::scroll_fast::PaintCache;
use crate::session::Dirty;
use crate::tree_build::{Styles, TableHints};
use makepad_web_dom::{DomDirtyDelta, DomDirtyFlags};
use std::mem::{replace, swap, take};
use std::sync::Arc;

/// What the incremental pipeline keeps about a frame's document between calls, besides the
/// styles and boxes [`FrameRenderState`] publishes.
#[derive(Default)]
pub(crate) struct FrameView {
    pub(crate) dirty: Dirty,
    pub(crate) paint_cache: PaintCache,
    pub(crate) table_hints: Option<TableHints>,
    pub(crate) traits: CssTraits,
    /// What the sheets of the document's shadow trees add to them.
    shadow_traits: CssTraits,
    /// The document's base URL as of the last read of its sheets.
    pub(crate) base: Option<Url>,
    /// Boxes this frame's full layouts made, and its local ones.
    pub(crate) work: crate::RenderWorkStats,
    pub(crate) local_layout_boxes: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(crate) full_restyles: usize,
    /// The subtrees laid out since [`WebHost::settle_frame_measures`] was last called; the
    /// document itself where that was all of it.
    pub(crate) laid_out: Vec<NodeId>,
    layout_reuse: Option<LayoutReuse>,
    /// What the document's scroll containers are snapped to and hold in place, and their scrolls
    /// under way.
    pub(crate) scroll_state: super::scroll_state::Tracking,
    pub(crate) scrolls: crate::scroll::DocumentScrolls,
}

impl FrameView {
    /// Reads a sheet of one of the document's shadow trees for traits.
    pub(crate) fn scan_shadow_css(&mut self, css: &str) {
        self.shadow_traits.scan(css);
        self.traits.include(self.shadow_traits);
    }

    /// Starts the traits over from those of the shadow trees: the document's sheets are read again.
    pub(crate) fn reset_traits(&mut self) {
        self.traits = self.shadow_traits;
    }
}

/// The page while a frame's document has its place.
pub(crate) struct ActiveView {
    pub(crate) top_doc: NodeId,
    /// The elements the call restyled, whose pictures are asked for once the page is back: a
    /// request reads its document's origin and referrer from the frame.
    restyled: Vec<NodeId>,
    /// The call restyled the whole document.
    restyled_all: bool,
}

impl WebHost {
    /// The top-level document, also while a frame's has its place in the pipeline.
    pub(crate) fn top_doc(&self) -> NodeId {
        self.frame_view.as_ref().map_or(self.page.doc, |v| v.top_doc)
    }

    /// Moves a frame's render state out of the registry (O(1)); [`Self::put_render`] returns it.
    pub(crate) fn take_render(&mut self, iframe: NodeId) -> Option<Box<FrameRenderState>> {
        let frame = self.frames.by_iframe.get_mut(&iframe)?;
        let spare = self.spare_render.take().unwrap_or_default();
        Some(replace(&mut frame.render, spare))
    }

    pub(crate) fn put_render(&mut self, iframe: NodeId, render: Box<FrameRenderState>) {
        if let Some(frame) = self.frames.by_iframe.get_mut(&iframe) {
            self.spare_render = Some(replace(&mut frame.render, render));
        }
    }

    fn swap_view(&mut self, r: &mut FrameRenderState) {
        let (page, view) = (&mut self.page, &mut r.view);
        swap(&mut page.sheets, &mut r.sheets);
        swap(&mut page.hints, &mut r.hints);
        swap(&mut page.table_hints, &mut view.table_hints);
        swap(&mut page.traits, &mut view.traits);
        swap(&mut page.layout_reuse, &mut view.layout_reuse);
        swap(&mut page.work, &mut view.work);
        swap(&mut page.scroll_state, &mut view.scroll_state);
        self.smooth_scrolls.swap_document(&mut view.scrolls);
        swap(&mut page.local_layout_boxes, &mut view.local_layout_boxes);
        #[cfg(test)]
        swap(&mut page.full_restyles, &mut view.full_restyles);
        swap(&mut self.engine, &mut r.style_engine);
        swap(&mut self.styles, &mut r.styles);
        swap(&mut self.base_styles, &mut r.base_styles);
        swap(&mut self.animations, &mut r.animations);
        swap(&mut self.has_rendered_once, &mut r.has_rendered_once);
        // In place: the tree keeps its `Arc`, which nothing else holds while its path is detached.
        swap(&mut self.paint_tree, Arc::make_mut(&mut r.paint_tree));
        swap(&mut self.owners, &mut r.owners);
        swap(&mut self.dark_mode, &mut r.dark);
        swap(&mut self.pseudo_boxes, &mut r.pseudo_boxes);
        swap(&mut self.dirty, &mut view.dirty);
        swap(&mut self.paint_cache, &mut view.paint_cache);
    }

    /// Runs `f` with the document of `iframe` in the page's place: its styles, sheets, boxes,
    /// viewport and pending work. `None` without such a frame. O(frame depth) besides `f`.
    pub(crate) fn with_frame_view<R>(&mut self, iframe: NodeId, f: impl FnOnce(&mut WebHost) -> R) -> Option<R> {
        debug_assert!(self.frame_view.is_none(), "one document has the page's place at a time");
        let doc = self.frames.by_iframe.get(&iframe)?.doc;
        let path = self.detach_frame_path(iframe)?;
        let mut render = self.take_render(iframe)?;
        let (style, layout) = (take(&mut render.dirty_style), take(&mut render.dirty_layout));
        (render.view.dirty.style, render.view.dirty.layout, render.view.dirty.engine) = (style, layout, render.dirty_engine);
        let viewport = replace(&mut self.viewport, render.styled_size.unwrap_or(Size::ZERO));
        let base = render.view.base.take().unwrap_or_else(|| self.page.base.clone());
        let base = replace(&mut self.page.base, base);
        let sheets_changed = take(&mut self.page.sheets_changed);
        self.swap_view(&mut render);
        self.frame_view = Some(ActiveView { top_doc: replace(&mut self.page.doc, doc), restyled: Vec::new(), restyled_all: false });

        let result = f(self);

        let view = self.frame_view.take().expect("the view set above");
        self.page.doc = view.top_doc;
        self.swap_view(&mut render);
        self.page.sheets_changed = sheets_changed;
        render.view.base = Some(replace(&mut self.page.base, base));
        self.smooth_scrolls.note_frame(iframe, &render.view.scrolls);
        self.viewport = viewport;
        (render.dirty_style, render.dirty_layout) = (render.view.dirty.style, render.view.dirty.layout);
        let base = render.view.base.clone().expect("set above");
        if view.restyled_all {
            self.register_frame_backgrounds(doc, &base, &render.styles);
        } else if !view.restyled.is_empty() {
            self.register_frame_backgrounds_of(doc, &base, &render.styles, &view.restyled);
        }
        self.put_render(iframe, render);
        self.reattach_frame_path(&path);
        Some(result)
    }

    /// Runs `f` with the document `frame` holds in the page's place, or on the page for `None`,
    /// and repaints what it changed there. `None` without such a frame. O(frame depth) besides `f`.
    pub(crate) fn in_document<R>(&mut self, frame: Option<NodeId>, f: impl FnOnce(&mut WebHost) -> R) -> Option<R> {
        let Some(iframe) = frame else { return Some(f(self)) };
        let result = self.with_frame_view(iframe, f)?;
        let render = &mut self.frames.by_iframe.get_mut(&iframe)?.render;
        render.scroll = render.paint_tree.viewport_scroll;
        if take(&mut render.view.dirty.paint) {
            self.paint_cache.invalidate_paint();
            self.paint_cache.moved_geometry();
            self.dirty.paint = true;
        }
        Some(result)
    }

    /// [`Self::in_document`] for the document `node` renders in; `None` when it is in none.
    pub(crate) fn in_view_of<R>(&mut self, node: NodeId, f: impl FnOnce(&mut WebHost) -> R) -> Option<R> {
        let doc = self.page.dom.composed_root(node);
        if doc == self.page.doc { return Some(f(self)); }
        let iframe = self.frames.frame_of_doc(doc)?;
        self.in_document(Some(iframe), f)
    }

    /// In a frame's view: leaves the pictures `nodes` name to the end of the view, and is true.
    pub(super) fn defer_frame_pictures(&mut self, nodes: &[NodeId]) -> bool {
        let Some(view) = &mut self.frame_view else { return false };
        view.restyled.extend_from_slice(nodes);
        true
    }

    /// Makes the `url()`s of a whole frame's styles absolute and leaves the pictures they name to
    /// the end of the view.
    pub(super) fn resolve_frame_pictures(&mut self, styles: &mut Styles) {
        let base = &self.page.base;
        // Read-only first, so styles the sharing cache shares are rewritten once and stay shared.
        for map in [&mut styles.elements, &mut styles.before, &mut styles.after, &mut styles.marker] {
            map.rewrite_shared(css_urls::needs_tag_style_absolute, |style| css_urls::tag_style_absolute(style, base), false);
        }
        if let Some(view) = &mut self.frame_view { view.restyled_all = true; }
    }

    /// Queues the changes that are in each frame's document there and leaves the page's own in
    /// `delta`. Changes to nodes in no rendered document affect none and are dropped. When the
    /// DOM could not list every changed node, every document restyles in full.
    pub(super) fn deal_out_changes(&mut self, delta: &mut DomDirtyDelta) {
        let generation = self.page.dom.generation();
        let dom = &self.page.dom;
        let flags = delta.flags;
        let (Some(attrs), Some(parents)) = (&mut delta.attr_nodes, &mut delta.tree_parents) else {
            for f in self.frames.by_iframe.values_mut() {
                (f.render.generation, f.render.dirty_style, f.render.view.table_hints) = (None, true, None);
            }
            return;
        };
        let (top, by_doc) = (self.page.doc, &self.frames.by_doc);
        let mut parts: HashMap<NodeId, DomDirtyDelta> = HashMap::new();
        let mut deal = |list: &mut Vec<NodeId>, part: fn(&mut DomDirtyDelta) -> &mut Vec<NodeId>| {
            list.retain(|&n| {
                let root = dom.composed_root(n);
                if let Some(&iframe) = by_doc.get(&root).filter(|_| root != top) {
                    part(parts.entry(iframe).or_default()).push(n);
                }
                root == top
            });
        };
        deal(attrs, |d| d.attr_nodes.get_or_insert_default());
        deal(&mut delta.attr_layout_input, |d| &mut d.attr_layout_input);
        deal(parents, |d| d.tree_parents.get_or_insert_default());
        deal(&mut delta.text_replacements, |d| &mut d.text_replacements);
        if attrs.is_empty() && parents.is_empty() {
            delta.flags = DomDirtyFlags::NONE;
        }
        let rescan = DomDirtyFlags::RECONCILE_WALK | DomDirtyFlags::PRES_HINT;
        // An `about:` document's addresses resolve against the base of the one that holds it.
        let all = flags.contains(DomDirtyFlags::META_HEAD);
        for (iframe, f) in &mut self.frames.by_iframe {
            let changed = parts.contains_key(iframe);
            let stale = all || (flags.intersects(rescan) && changed);
            f.render.generation = f.render.generation.filter(|_| !stale).map(|_| generation);
        }
        for (iframe, mut part) in parts {
            part.flags = flags;
            part.attr_nodes.get_or_insert_default();
            part.tree_parents.get_or_insert_default();
            self.with_frame_view(iframe, |h| h.queue_changes(flags, part));
        }
    }

    /// Whether the laid-out tree of a frame lags its document.
    pub(crate) fn has_dirty_subframe_layout(&self) -> bool {
        self.frames.by_iframe.iter().any(|(&iframe, f)| {
            f.active && f.remote.is_none() && f.render.layout_due()
                && !f.render.waiting_for_viewport && self.is_in_active_doc(iframe)
        })
    }

    /// Marks the frames laid out since the last call as measured approximately, or exactly.
    pub(super) fn settle_frame_measures(&mut self, approximate: bool) {
        for f in self.frames.by_iframe.values_mut() {
            let roots = take(&mut f.render.view.laid_out);
            if roots.is_empty() { continue; }
            let spliced = (!roots.contains(&f.doc)).then_some(roots);
            // Boxes sized by approximate widths are no start for the next layout.
            if spliced.is_none() && approximate { f.render.view.layout_reuse = None; }
            f.render.view.dirty.note_measures(spliced, approximate);
        }
    }

    /// What was laid out in frames with approximate text widths is laid out again with the real ones.
    pub(super) fn relayout_approximate_frames(&mut self) {
        for f in self.frames.by_iframe.values_mut() {
            f.render.dirty_layout = f.render.view.dirty.requeue_approximate(f.render.dirty_layout, &f.render.paint_tree);
        }
    }
}

#[cfg(test)]
#[path = "page_frame_view_tests.rs"]
pub(crate) mod tests;
