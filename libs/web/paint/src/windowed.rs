#![forbid(unsafe_code)]
//! Viewport-windowed display list emission using [`PaintIndex`].
//!
//! Traverses only the subtrees, hoisted stacking entries, line boxes, and table
//! edges intersecting the visible viewport (+ overscan), preserving exact CSS 2.1
//! Appendix E paint order, balanced Push/Pop state, sticky/fixed positioning,
//! transforms, filters, masks, and blending.

use crate::background::{canvas_background, outline};
use crate::effects::{
    box_clip_item, filter_ops, is_singular_3d_transform, node_paint_transform,
    sticky_scroll_dep, sticky_offset, transform_reference_box,
};
use crate::painter::{
    canvas_rect, effective_scroll_offset, has_face, line_clamp_float_clip, overflow_clip,
    root_wraps_canvas, scroll_id,
};
use crate::spatial::{
    has_fixed_bg, node_clips_overflow, Bounds, PaintIndex, StackingEntry, FLAG_FIXED_SUBTREE,
    FLAG_FLOAT_SUBTREE, FLAG_STICKY,
};
use crate::stacking::{
    creates_backdrop_root, is_context, is_flex_or_grid, is_float, is_hoisted, is_hoisted_inline,
    is_viewport_fixed, line_clamp_float_owner,
};
use crate::text_paint::TextPainter;
use crate::windowed_shift::ScrollShiftPlan;
use makepad_web_layout::{clamp_sticky_offset, PaintContent, PaintableTree, StickyInsets, StickyScrollDep};
use makepad_web_types::{
    BlendMode, BorderRadii, DisplayItem, DisplayList, FilterOp, Point, Rect, ScrollId, Size,
};
use std::cell::RefCell;

/// The `PushTransform` of one root-viewport `position: sticky` box in a windowed list, with
/// everything needed to re-clamp it after a scroll without touching the `PaintableTree`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StickyTransformSlot {
    /// Index in `list.items` of the `DisplayItem::PushTransform` emitted for the sticky box.
    pub item_index: usize,
    /// Translation on axes bound to an inner scrollport. The box's own CSS transform
    /// is a separate `PushTransform` inside this one.
    pub base_transform: [f32; 6],
    /// The border box's natural origin in document coordinates.
    pub natural_pos: Point,
    pub box_size: Size,
    /// The containing-block clamp rectangle in document coordinates.
    pub cb_rect: Rect,
    /// The root viewport's size the insets resolved against.
    pub port_size: Size,
    pub insets: StickyInsets,
}

impl StickyTransformSlot {
    /// The root-dependent translation to add to `base_transform` at `new_scroll`.
    pub fn compute_offset(&self, new_scroll: Point) -> Point {
        let port = Rect::new(new_scroll.x, new_scroll.y, self.port_size.width, self.port_size.height);
        clamp_sticky_offset(self.natural_pos, self.box_size, self.cb_rect, port, self.insets)
    }
}

/// Paint buffers kept allocated across windowed paints: the open-state stack, mask sources
/// and queued outlines, plus the last list's length to size the next one.
#[derive(Default)]
pub struct WindowPaintScratch {
    open: Vec<DisplayItem>,
    masks: Vec<Vec<DisplayItem>>,
    outlines: Vec<(usize, Rect)>,
    items_hint: usize,
}

thread_local! {
    static WINDOW_SCRATCH: RefCell<WindowPaintScratch> = RefCell::new(WindowPaintScratch::default());
}

/// A viewport-windowed `DisplayList` together with metadata enabling O(1 + N_fixed + N_sticky)
/// scroll-only updates while the viewport stays within the overscan margin.
#[derive(Clone, Debug)]
pub struct WindowedDisplayList {
    pub list: DisplayList,
    /// Document-coordinate rectangle covered by `list` (viewport + overscan at build time).
    pub window_rect: Rect,
    /// Set for [`StickyScrollDep::Complex`] in the window and for full-list fallbacks.
    pub has_nonroot_sticky_in_window: bool,
    /// True if any `background-attachment: fixed` element intersected the window (or canvas).
    pub has_fixed_bg_in_window: bool,
    /// True if any viewport-fixed box sat under non-root ancestor clips.
    pub has_clipped_fixed: bool,
    /// Indices in `list.items` of `DisplayItem::PushTransform` emitted for viewport-fixed boxes.
    pub fixed_transform_indices: Vec<usize>,
    /// The `PushTransform` of every root-viewport sticky box in the window.
    pub sticky_transform_slots: Vec<StickyTransformSlot>,
}

impl WindowedDisplayList {
    /// True when scrolling to `new_scroll` stays inside the overscan window and requires
    /// neither a non-root sticky re-clamp nor fixed-background re-tiling.
    pub fn can_shift_scroll(&self, viewport: Size, new_scroll: Point) -> bool {
        if self.has_nonroot_sticky_in_window || self.has_fixed_bg_in_window || self.has_clipped_fixed {
            return false;
        }
        if self.list.viewport != viewport {
            return false;
        }
        new_scroll.x >= self.window_rect.x
            && new_scroll.y >= self.window_rect.y
            && new_scroll.x + viewport.width <= self.window_rect.right()
            && new_scroll.y + viewport.height <= self.window_rect.bottom()
    }

    /// Updates root `PushScroll`, viewport-fixed transforms and root-viewport sticky
    /// transforms in place in O(1 + N_fixed + N_sticky).
    ///
    /// Exact while `new_scroll` stays in the window: a sticky offset moves with slope 0 or 1
    /// per axis, so the newly visible part of a sticky subtree lies between the old and the
    /// new viewport, inside the window it was culled against.
    pub fn shift_scroll(&mut self, new_scroll: Point) -> bool {
        let (fixed, sticky) = (&self.fixed_transform_indices, &self.sticky_transform_slots);
        crate::windowed_shift::shift_items(&mut self.list.items, fixed, sticky, 0, new_scroll, 1.0)
    }

    /// The items [`Self::shift_scroll`] patches, for a compositor that shifts a copy of
    /// `list` without this cache (see [`crate::shift_display_list_root_scroll`]).
    pub fn shift_plan(&self) -> ScrollShiftPlan {
        ScrollShiftPlan { fixed_indices: self.fixed_transform_indices.clone(), sticky_slots: self.sticky_transform_slots.clone() }
    }

    /// Whether a compositor may move this list's root scroll by itself anywhere inside
    /// `window_rect`: no non-root sticky box, fixed background or clipped fixed box needs the
    /// page, and the list opens with the root `PushScroll` the patch moves.
    pub fn can_compositor_shift(&self) -> bool {
        !self.has_nonroot_sticky_in_window
            && !self.has_fixed_bg_in_window
            && !self.has_clipped_fixed
            && matches!(self.list.items.first(), Some(DisplayItem::PushScroll { id: ScrollId(0), .. }))
    }
}

pub(crate) fn filter_cull_expand(b: Bounds, ops: &[FilterOp]) -> Bounds {
    if b.is_empty() {
        return b;
    }
    let (mut pad_x, mut pad_y) = (0.0f32, 0.0f32);
    for op in ops {
        match op {
            FilterOp::ColorMatrix(_) => {}
            FilterOp::Blur(sigma) => {
                let p = sigma.max(0.0) * 3.0 + 1.0;
                pad_x += p;
                pad_y += p;
            }
            FilterOp::DropShadow { offset, blur, .. } => {
                let p = blur.max(0.0) * 3.0 + 1.0;
                pad_x += offset.x.abs() + p;
                pad_y += offset.y.abs() + p;
            }
        }
    }
    Bounds { x0: b.x0 - pad_x, y0: b.y0 - pad_y, x1: b.x1 + pad_x, y1: b.y1 + pad_y }
}

pub(crate) struct WindowPainter<'t> {
    pub(crate) tree: &'t PaintableTree,
    pub(crate) index: &'t PaintIndex,
    pub(crate) viewport: Size,
    pub(crate) overscan: Size,
    pub(crate) root_wrapped: bool,
    pub(crate) stitched: Option<std::collections::HashMap<usize, Rect>>,
    pub(crate) items: Vec<DisplayItem>,
    pub(crate) isolate: Vec<std::ops::Range<usize>>,
    pub(crate) open: Vec<DisplayItem>,
    pub(crate) masks: Vec<Vec<DisplayItem>>,
    pub(crate) outlines: Vec<(usize, Rect)>,
    pub(crate) text: TextPainter<'t>,
    pub(crate) has_nonroot_sticky_in_window: bool,
    pub(crate) has_fixed_bg_in_window: bool,
    pub(crate) has_clipped_fixed: bool,
    pub(crate) fixed_transform_indices: Vec<usize>,
    pub(crate) sticky_transform_slots: Vec<StickyTransformSlot>,
}

/// Lengths of a `WindowPainter`'s output stacks, to roll back a subtree that emitted nothing.
#[derive(Clone, Copy)]
pub(crate) struct Mark {
    items: usize,
    open: usize,
    fixed: usize,
    sticky: usize,
    isolate: usize,
}

impl<'t> WindowPainter<'t> {
    pub(crate) fn mark(&self) -> Mark {
        Mark {
            items: self.items.len(),
            open: self.open.len(),
            fixed: self.fixed_transform_indices.len(),
            sticky: self.sticky_transform_slots.len(),
            isolate: self.isolate.len(),
        }
    }

    pub(crate) fn rollback(&mut self, m: Mark) {
        self.items.truncate(m.items);
        self.isolate.truncate(m.isolate);
        self.open.truncate(m.open);
        self.fixed_transform_indices.truncate(m.fixed);
        self.sticky_transform_slots.truncate(m.sticky);
    }

    /// Opens the sticky shift of `u` and returns how many states it pushed and the cull in
    /// the shifted space. A root-viewport sticky box always gets its `PushTransform` (even a
    /// zero one) and a [`StickyTransformSlot`], so a scroll can re-clamp it in place.
    pub(crate) fn push_sticky(&mut self, u: usize, cull: Bounds) -> (usize, Bounds) {
        let shift = |c: Bounds, s: Point| Bounds { x0: c.x0 - s.x, y0: c.y0 - s.y, x1: c.x1 - s.x, y1: c.y1 - s.y };
        let s = match sticky_scroll_dep(self.tree, u) {
            StickyScrollDep::Constant(s) => s,
            StickyScrollDep::RootAxis { clamp, const_offset } => {
                let s = self.tree.viewport_scroll;
                let d = clamp.offset_at(s);
                let base = [1.0, 0.0, 0.0, 1.0, const_offset.x, const_offset.y];
                self.sticky_transform_slots.push(StickyTransformSlot {
                    item_index: self.items.len(),
                    base_transform: base,
                    natural_pos: clamp.natural_pos,
                    box_size: clamp.box_size,
                    cb_rect: clamp.cb_rect,
                    port_size: clamp.port_size,
                    insets: clamp.insets,
                });
                self.push_state(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, base[4] + d.x, base[5] + d.y]), DisplayItem::PopTransform);
                // Include ink that can enter an ancestor's clip anywhere in this window.
                let lo = clamp.offset_at(Point::new(s.x - self.overscan.width, s.y - self.overscan.height));
                let hi = clamp.offset_at(Point::new(s.x + self.overscan.width, s.y + self.overscan.height));
                let next_cull = if cull.is_empty() { cull } else {
                    Bounds {
                        x0: cull.x0 - (const_offset.x + lo.x.max(hi.x)),
                        y0: cull.y0 - (const_offset.y + lo.y.max(hi.y)),
                        x1: cull.x1 - (const_offset.x + lo.x.min(hi.x)),
                        y1: cull.y1 - (const_offset.y + lo.y.min(hi.y)),
                    }
                };
                return (1, next_cull);
            }
            StickyScrollDep::Complex => {
                self.has_nonroot_sticky_in_window = true;
                sticky_offset(self.tree, u)
            }
        };
        if s == Point::ZERO {
            return (0, cull);
        }
        self.push_state(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, s.x, s.y]), DisplayItem::PopTransform);
        (1, shift(cull, s))
    }

    #[inline]
    pub(crate) fn may_touch_node(&self, i: usize, cull: Bounds) -> bool {
        if (self.index.flags[i] & FLAG_FIXED_SUBTREE) != 0 {
            return true;
        }
        let b = self.index.subtree_bounds[i];
        !b.is_empty() && !b.intersect(cull).is_empty()
    }

    pub(crate) fn push_state(&mut self, item: DisplayItem, closer: DisplayItem) {
        self.items.push(item);
        self.open.push(closer);
    }

    pub(crate) fn pop_states(&mut self, count: usize) {
        for _ in 0..count {
            let closer = self.open.pop();
            if closer == Some(DisplayItem::PopMask) {
                self.items.extend(self.masks.pop().unwrap_or_default());
            }
            self.items.extend(closer);
        }
    }

    pub(crate) fn push_clip(&mut self, i: usize, cull: Bounds) -> (usize, Bounds) {
        let n = &self.tree.nodes[i];
        if !node_clips_overflow(i, n) {
            return (0, cull);
        }
        let (rect, radii) = overflow_clip(n);
        let mut inner_cull = cull.intersect(Bounds::from_rect(rect));
        self.push_state(DisplayItem::PushClip { rect, radii }, DisplayItem::PopClip);
        let max = n.max_scroll();
        let scroll = effective_scroll_offset(n);
        if n.style.box_style.is_scroll_container()
            && (max.x > 0.0 || max.y > 0.0 || scroll.x != 0.0 || scroll.y != 0.0)
        {
            self.push_state(DisplayItem::PushScroll { id: scroll_id(self.tree, i), offset: scroll }, DisplayItem::PopScroll);
            if !inner_cull.is_empty() {
                inner_cull = Bounds {
                    x0: inner_cull.x0 + scroll.x,
                    y0: inner_cull.y0 + scroll.y,
                    x1: inner_cull.x1 + scroll.x,
                    y1: inner_cull.y1 + scroll.y,
                };
            }
            return (2, inner_cull);
        }
        (1, inner_cull)
    }

    pub(crate) fn clipped(&mut self, c: usize, cull: Bounds, f: impl FnOnce(&mut Self, Bounds)) {
        let mark = self.mark();
        let (pushed, inner_cull) = self.push_clip(c, cull);
        if pushed > 0 && inner_cull.is_empty() && (self.index.flags[c] & FLAG_FIXED_SUBTREE) == 0 {
            self.rollback(mark);
            return;
        }
        let inner_items = self.items.len();
        let frame = self.outlines.len();
        f(self, inner_cull);
        if pushed > 0 {
            self.flush_outlines(frame, inner_cull);
        }
        if self.items.len() == inner_items {
            self.rollback(mark);
        } else {
            self.pop_states(pushed);
        }
    }

    pub(crate) fn queue_outline(&mut self, node: usize, rect: Rect) {
        let n = &self.tree.nodes[node];
        let in_face = n.style.box_style.outline_auto
            && matches!(&n.content, PaintContent::Form(kind) if has_face(&n.style.box_style, kind));
        if !in_face && crate::background::has_outline(&n.style) {
            self.outlines.push((node, rect));
        }
    }

    pub(crate) fn flush_outlines(&mut self, frame: usize, cull: Bounds) {
        for (node, rect) in self.outlines.drain(frame..) {
            let bs = &self.tree.nodes[node].style.box_style;
            let outset = (bs.outline_offset + bs.outline_width).max(0.0) + 1.0;
            if !Bounds::from_rect(rect).expand(outset).intersect(cull).is_empty() {
                outline(&self.tree.nodes[node].style, rect, &mut self.items);
            }
        }
    }

    pub(crate) fn visit_children(&mut self, i: usize, cull: Bounds, mut f: impl FnMut(&mut Self, usize)) {
        let children = &self.tree.nodes[i].children;
        if let Some(bvh) = self.index.child_bvh.get(&i) {
            bvh.visit_y(cull.y0, cull.y1, |k| f(self, children[k]));
        } else {
            for &c in children {
                f(self, c);
            }
        }
    }

    fn block_decor(&mut self, i: usize, cull: Bounds) {
        let n = &self.tree.nodes[i];
        if !n.lines.is_empty() || is_flex_or_grid(n.style.box_style.display) {
            return;
        }
        self.visit_children(i, cull, |s, c| {
            if s.tree.nodes[c].content == PaintContent::Inline
                || is_hoisted(s.tree, c)
                || is_float(s.tree, c)
                || !s.may_touch_node(c, cull)
            {
                return;
            }
            s.emit_decor(c, cull);
            s.clipped(c, cull, |s, ic| s.block_decor(c, ic));
        });
        if !self.tree.nodes[i].collapsed_edges.is_empty() {
            self.emit_table_edges(i, cull);
        }
    }

    fn floats(&mut self, i: usize, cull: Bounds) {
        if (self.index.flags[i] & FLAG_FLOAT_SUBTREE) == 0
            || is_flex_or_grid(self.tree.nodes[i].style.box_style.display)
        {
            return;
        }
        let has_lines = !self.tree.nodes[i].lines.is_empty();
        self.visit_children(i, cull, |s, c| {
            if is_hoisted(s.tree, c) || !s.may_touch_node(c, cull) {
                return;
            }
            if is_float(s.tree, c) {
                if let Some(lc) = line_clamp_float_owner(s.tree, c) {
                    let clip_r = line_clamp_float_clip(&s.tree.nodes[lc]);
                    let ic = cull.intersect(Bounds::from_rect(clip_r));
                    if ic.is_empty() && (s.index.flags[c] & FLAG_FIXED_SUBTREE) == 0 {
                        return;
                    }
                    let mark = s.mark();
                    s.push_state(DisplayItem::PushClip { rect: clip_r, radii: BorderRadii::ZERO }, DisplayItem::PopClip);
                    let inner_i = s.items.len();
                    s.paint(c, false, &[], ic);
                    if s.items.len() == inner_i {
                        s.rollback(mark);
                    } else {
                        s.pop_states(1);
                    }
                } else {
                    s.paint(c, false, &[], cull);
                }
            } else if !has_lines {
                s.clipped(c, cull, |s, ic| s.floats(c, ic));
            }
        });
    }

    fn push_ancestor_clips(&mut self, root: usize, chain: &[usize], mut cull: Bounds) -> (usize, Bounds) {
        let mut pushed = 0;
        for &a in chain.iter().rev() {
            if a != root && self.tree.nodes[a].style.box_style.legacy_clip().is_some() {
                let an = &self.tree.nodes[a];
                if let Some(clip) = box_clip_item(&an.style.box_style, an.border_box) {
                    if let DisplayItem::PushClip { rect, .. } = &clip {
                        cull = cull.intersect(Bounds::from_rect(*rect));
                    }
                    self.push_state(clip, DisplayItem::PopClip);
                    pushed += 1;
                }
            }
            let (p, nc) = self.push_clip(a, cull);
            pushed += p;
            cull = nc;
        }
        (pushed, cull)
    }

    fn enclosing_line_clamp_float(&self, i: usize, root: usize, chain: &[usize]) -> Option<usize> {
        let mut cur = Some(i);
        while let Some(node) = cur {
            if let Some(lc) = line_clamp_float_owner(self.tree, node) {
                if lc == root || chain.contains(&lc) {
                    return Some(lc);
                }
            }
            if node == root {
                break;
            }
            cur = self.tree.nodes[node].parent;
        }
        None
    }

    pub(crate) fn paint_hoisted(&mut self, root: usize, c: usize, shared_clip: bool, root_extra_clips: &[usize], cull: Bounds) {
        let mut chain = Vec::new();
        let mut child = c;
        let mut reached_root = false;
        while let Some(a) = self.tree.nodes[child].parent {
            if a == root {
                reached_root = true;
                if !shared_clip {
                    chain.push(root);
                }
                break;
            }
            if self.tree.nodes[child].stacking_parent == Some(root) {
                break;
            }
            chain.push(a);
            child = a;
        }
        if reached_root && !root_extra_clips.is_empty() {
            chain.extend_from_slice(root_extra_clips);
        }
        let real = is_context(self.tree, c);
        if real && self.index.reparented.contains_key(&c) && !chain.is_empty() {
            self.paint(c, real, &chain, cull);
            return;
        }
        let mark = self.mark();
        let (pushed, mut ic) = self.push_ancestor_clips(root, &chain, cull);
        if pushed > 0 && (self.index.flags[c] & FLAG_FIXED_SUBTREE) != 0 {
            self.has_clipped_fixed = true;
        }
        let lc_clip = self.enclosing_line_clamp_float(c, root, &chain);
        if let Some(lc) = lc_clip {
            let r = line_clamp_float_clip(&self.tree.nodes[lc]);
            ic = ic.intersect(Bounds::from_rect(r));
            self.push_state(DisplayItem::PushClip { rect: r, radii: BorderRadii::ZERO }, DisplayItem::PopClip);
        }
        let inner_i = self.items.len();
        if !ic.is_empty() || (self.index.flags[c] & FLAG_FIXED_SUBTREE) != 0 {
            if is_hoisted_inline(self.tree, c) {
                self.paint_hoisted_inline(c, ic);
            } else if self.may_touch_node(c, ic) {
                self.paint(c, real, &[], ic);
            }
        }
        if self.items.len() == inner_i {
            self.rollback(mark);
        } else {
            if lc_clip.is_some() {
                self.pop_states(1);
            }
            self.pop_states(pushed);
        }
    }

    pub(crate) fn visit_hoisted_slice(
        &mut self,
        root: usize,
        entry: &StackingEntry,
        neg: bool,
        shared_clip: bool,
        extra_clips: &[usize],
        cull: Bounds,
    ) {
        let (range, bvh) = if neg {
            (0..entry.split, entry.neg_bvh.as_ref())
        } else {
            (entry.split..entry.hoisted.len(), entry.pos_bvh.as_ref())
        };
        if range.is_empty() {
            return;
        }
        if let Some(bvh) = bvh {
            bvh.visit_y(cull.y0, cull.y1, |local| {
                let idx = range.start + local;
                if !entry.hoisted_bounds[idx].intersect(cull).is_empty() {
                    self.paint_hoisted(root, entry.hoisted[idx], shared_clip, extra_clips, cull);
                }
            });
        } else {
            for idx in range {
                if !entry.hoisted_bounds[idx].intersect(cull).is_empty() {
                    self.paint_hoisted(root, entry.hoisted[idx], shared_clip, extra_clips, cull);
                }
            }
        }
    }

    pub(crate) fn paint(&mut self, i: usize, real: bool, extra_clips: &[usize], mut cull: Bounds) {
        let n = &self.tree.nodes[i];
        let bs = &n.style.box_style;
        if (bs.backface_hidden && bs.backface_culled(transform_reference_box(n))) || is_singular_3d_transform(n) {
            return;
        }
        let mark = self.mark();
        let mark_m = self.masks.len();
        let frame = self.outlines.len();
        let mut pushed = 0;

        if i != 0 && is_viewport_fixed(self.tree, i) {
            let s = self.tree.viewport_scroll;
            if !extra_clips.is_empty() {
                self.has_clipped_fixed = true;
            }
            self.fixed_transform_indices.push(self.items.len());
            self.push_state(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, s.x, s.y]), DisplayItem::PopTransform);
            pushed += 1;
            cull = Bounds::from_rect(Rect::new(
                -self.overscan.width,
                -self.overscan.height,
                self.viewport.width + self.overscan.width * 2.0,
                self.viewport.height + self.overscan.height * 2.0,
            ));
        }
        if (self.index.flags[i] & FLAG_STICKY) != 0 {
            let (p, c) = self.push_sticky(i, cull);
            pushed += p;
            cull = c;
        }
        if let Some(m) = node_paint_transform(n) {
            self.push_state(DisplayItem::PushTransform(m), DisplayItem::PopTransform);
            cull = match makepad_web_css::invert_affine(m) {
                Some(inv) => cull.map_affine(inv),
                None => Bounds::UNBOUNDED,
            };
            pushed += 1;
        }
        let has_blend = bs.mix_blend_mode != BlendMode::Normal;
        let has_opacity = bs.opacity < 1.0;
        let has_mask = bs.mask().is_some();
        let has_clip = crate::software::svg_defs_bridge::has_clip(bs);
        let has_filter = crate::software::svg_defs_bridge::has_filter(bs);
        let own_layer = has_blend || has_opacity || has_mask || has_filter;
        let backdrop_root_isolate = i != 0 && creates_backdrop_root(bs) && self.index.backdrop_descendant[i] && !own_layer;
        if i != 0 && crate::software::svg_defs_bridge::has_backdrop_filter(bs) && (own_layer || has_clip || backdrop_root_isolate) {
            self.push_state(DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: false }, DisplayItem::PopGroup);
            pushed += 1;
        }
        if has_blend {
            self.push_state(DisplayItem::PushGroup { blend: bs.mix_blend_mode, isolate: true }, DisplayItem::PopGroup);
            pushed += 1;
        }
        if has_opacity {
            self.push_state(DisplayItem::PushOpacity(bs.opacity.clamp(0.0, 1.0)), DisplayItem::PopOpacity);
            pushed += 1;
        }
        if has_mask {
            let mask = bs.mask().expect("mask");
            if let Some(item) = crate::software::svg_defs_bridge::mask_item(n, mask) {
                self.push_state(item, DisplayItem::PopMask);
                self.masks.push(Vec::new());
            } else {
                let group = crate::mask::mask_group(n, mask);
                self.push_state(DisplayItem::PushMask { bounds: group.bounds }, DisplayItem::PopMask);
                let mut source = vec![DisplayItem::MaskSource { luminance: group.luminance }];
                source.extend(group.source);
                self.masks.push(source);
            }
            pushed += 1;
        }
        if has_clip {
            if let Some(clip) = crate::software::svg_defs_bridge::clip_item(self.tree, i, n.border_box) {
                if let DisplayItem::PushClip { rect, .. } = &clip {
                    cull = cull.intersect(Bounds::from_rect(*rect));
                }
                self.push_state(clip, DisplayItem::PopClip);
                pushed += 1;
            }
        }
        if has_filter {
            cull = filter_cull_expand(cull, &filter_ops(&bs.filter));
            self.push_state(crate::software::svg_defs_bridge::filter_item(n, n.border_box), DisplayItem::PopFilter);
            pushed += 1;
        }
        let entry = if real { self.index.stacking.get(&i) } else { None };
        let need_isolate = backdrop_root_isolate
            || (i != 0 && !has_blend && entry.is_some_and(|e| e.hoisted_blends));
        if need_isolate {
            self.push_state(DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true }, DisplayItem::PopGroup);
            pushed += 1;
        }

        let content_mark = self.items.len();

        let (decor_clip, decor_cull) = self.push_ancestor_clips(usize::MAX, extra_clips, cull);
        if !decor_cull.is_empty() || i == 0 {
            self.emit_decor(i, decor_cull);
        }
        if bs.skips_contents() && n.content != PaintContent::Inline {
            self.queue_outline(i, n.border_box);
            self.flush_outlines(frame, decor_cull);
            self.pop_states(decor_clip);
            let empty_svg_source = has_filter && crate::software::svg_defs_bridge::svg_filter(bs).is_some();
            if i != 0 && self.items.len() == content_mark && !empty_svg_source {
                self.rollback(mark);
                self.masks.truncate(mark_m);
                self.outlines.truncate(frame);
            } else {
                self.pop_states(pushed);
            }
            return;
        }
        self.pop_states(decor_clip);

        let shared_clip = (!real || !self.index.reparented.contains_key(&i)) && extra_clips.is_empty();
        let (shared, shared_cull) = if shared_clip { self.push_clip(i, cull) } else { (0, cull) };
        if let Some(entry) = entry {
            self.visit_hoisted_slice(i, entry, true, shared_clip, extra_clips, shared_cull);
        }
        let (flow_extra, fe_cull) = if shared_clip {
            (0, shared_cull)
        } else {
            self.push_ancestor_clips(usize::MAX, extra_clips, shared_cull)
        };
        let (flow_clip, flow_cull) = if shared_clip { (0, fe_cull) } else { self.push_clip(i, fe_cull) };
        if !flow_cull.is_empty() || (self.index.flags[i] & FLAG_FIXED_SUBTREE) != 0 {
            self.block_decor(i, flow_cull);
            self.floats(i, flow_cull);
            self.inline_content(i, flow_cull);
        }
        if flow_clip > 0 || flow_extra > 0 {
            self.flush_outlines(frame, flow_cull);
        }
        self.pop_states(flow_clip + flow_extra);
        if let Some(entry) = entry {
            self.visit_hoisted_slice(i, entry, false, shared_clip, extra_clips, shared_cull);
        }
        self.flush_outlines(frame, shared_cull);
        self.pop_states(shared);

        let (outline_extra, outline_cull) = self.push_ancestor_clips(usize::MAX, extra_clips, cull);
        self.queue_outline(i, self.tree.nodes[i].border_box);
        self.flush_outlines(frame, outline_cull);
        self.pop_states(outline_extra);

        // Source-independent primitives such as feFlood paint even with an empty
        // SourceGraphic, also for a `visibility: hidden` box (whose own content is not drawn).
        let empty_svg_source = has_filter && crate::software::svg_defs_bridge::svg_filter(bs).is_some();
        if i != 0 && self.items.len() == content_mark && !empty_svg_source {
            self.rollback(mark);
            self.masks.truncate(mark_m);
            self.outlines.truncate(frame);
            return;
        }
        self.pop_states(pushed);
    }
}

/// Builds a viewport-windowed `DisplayList` covering `viewport` expanded by `overscan`
/// in O(log N + N_visible), using the cached [`PaintIndex`] and this thread's
/// [`WindowPaintScratch`].
pub fn build_display_list_windowed(
    tree: &PaintableTree,
    index: &PaintIndex,
    viewport: Size,
    overscan: Size,
) -> WindowedDisplayList {
    WINDOW_SCRATCH.with(|cell| match cell.try_borrow_mut() {
        Ok(mut scratch) => build_display_list_windowed_with_scratch(tree, index, viewport, overscan, &mut scratch),
        Err(_) => build_display_list_windowed_with_scratch(tree, index, viewport, overscan, &mut WindowPaintScratch::default()),
    })
}

/// [`build_display_list_windowed`] reusing the caller's paint buffers.
pub fn build_display_list_windowed_with_scratch(
    tree: &PaintableTree,
    index: &PaintIndex,
    viewport: Size,
    overscan: Size,
    scratch: &mut WindowPaintScratch,
) -> WindowedDisplayList {
    let window_rect = Rect::new(
        tree.viewport_scroll.x - overscan.width,
        tree.viewport_scroll.y - overscan.height,
        viewport.width + overscan.width * 2.0,
        viewport.height + overscan.height * 2.0,
    );
    let fallback = |list, all: bool| WindowedDisplayList {
        list,
        window_rect,
        has_nonroot_sticky_in_window: all,
        has_fixed_bg_in_window: all,
        has_clipped_fixed: all,
        fixed_transform_indices: Vec::new(),
        sticky_transform_slots: Vec::new(),
    };
    if tree.nodes.is_empty() {
        let list = DisplayList { viewport, content_size: tree.content_size, background: tree.canvas_background, items: Vec::new() };
        return fallback(list, false);
    }
    if index.node_count != tree.nodes.len() || index.has_3d || viewport.width <= 0.0 || viewport.height <= 0.0 {
        return fallback(crate::build_display_list(tree, viewport), true);
    }
    let root_wrapped = root_wraps_canvas(&tree.nodes[0]);
    let background = if root_wrapped {
        makepad_web_types::Color::WHITE
    } else if tree.canvas_background_node.is_some_and(|i| crate::background::has_bg_blend(&tree.nodes[i].style.box_style)) {
        makepad_web_types::Color::TRANSPARENT
    } else {
        tree.canvas_background
    };
    let mut has_fixed_bg_in_window = false;
    let mut wp = WindowPainter {
        tree,
        index,
        viewport,
        overscan,
        root_wrapped,
        stitched: None,
        items: Vec::with_capacity(scratch.items_hint.max(256)),
        isolate: Vec::new(),
        open: std::mem::take(&mut scratch.open),
        masks: std::mem::take(&mut scratch.masks),
        outlines: std::mem::take(&mut scratch.outlines),
        text: TextPainter::default(),
        has_nonroot_sticky_in_window: false,
        has_fixed_bg_in_window: false,
        has_clipped_fixed: false,
        fixed_transform_indices: Vec::new(),
        sticky_transform_slots: Vec::new(),
    };
    wp.open.clear();
    wp.masks.clear();
    wp.outlines.clear();
    wp.push_state(DisplayItem::PushScroll { id: ScrollId(0), offset: tree.viewport_scroll }, DisplayItem::PopScroll);
    if !root_wrapped {
        if let Some(src) = tree.canvas_background_node {
            let vp_origin = Rect::new(tree.viewport_scroll.x, tree.viewport_scroll.y, viewport.width, viewport.height);
            has_fixed_bg_in_window |= has_fixed_bg(&tree.nodes[src]);
            canvas_background(&tree.nodes[src], &tree.nodes[0], canvas_rect(tree, viewport), vp_origin, false, &mut wp.items);
        }
    }
    wp.paint(0, true, &[], Bounds::from_rect(window_rect));
    wp.pop_states(1);
    if !wp.isolate.is_empty() {
        let old_len = wp.items.len();
        wp.items = crate::frame_isolation::isolate_cross_origin(wp.items, &wp.isolate);
        // Splitting any scope adds items. Scroll patches would miss the re-opened transforms.
        if wp.items.len() != old_len {
            wp.fixed_transform_indices.clear();
            wp.sticky_transform_slots.clear();
            wp.has_nonroot_sticky_in_window = true;
            wp.has_fixed_bg_in_window = true;
            wp.has_clipped_fixed = true;
        }
    }
    scratch.items_hint = wp.items.len();
    scratch.open = std::mem::take(&mut wp.open);
    scratch.masks = std::mem::take(&mut wp.masks);
    scratch.outlines = std::mem::take(&mut wp.outlines);
    WindowedDisplayList {
        list: DisplayList { viewport, content_size: tree.content_size, background, items: wp.items },
        window_rect,
        has_nonroot_sticky_in_window: wp.has_nonroot_sticky_in_window,
        has_fixed_bg_in_window: has_fixed_bg_in_window || wp.has_fixed_bg_in_window,
        has_clipped_fixed: wp.has_clipped_fixed,
        fixed_transform_indices: wp.fixed_transform_indices,
        sticky_transform_slots: wp.sticky_transform_slots,
    }
}

#[cfg(test)]
#[path = "windowed_tests.rs"]
mod tests;
