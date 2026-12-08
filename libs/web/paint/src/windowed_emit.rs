#![forbid(unsafe_code)]
//! Decoration, table-edge, and inline-content emission helpers for `WindowPainter`.

use crate::background::{
    backdrop, canvas_background, decor, inline_decor_sliced, inset_shadows, outer_shadows,
    paint_background, radii,
};
use crate::effects::filter_ops;
use crate::painter::{
    bg_context, canvas_rect, content, emit_column_rules, emit_marker_image, first_line_background,
    first_line_gradient, has_face, table_cells, table_edges, visible,
};
use crate::spatial::{has_fixed_bg, Bounds, FLAG_FIXED_BG};
use crate::stacking::{has_inline_effects, is_flex_or_grid, is_float, is_hoisted, is_hoisted_inline};
use crate::windowed::{filter_cull_expand, WindowPainter};
use makepad_web_css::{BorderCollapse, Display};
use makepad_web_layout::{CollapsedSeg, LineItem, PaintContent};
use makepad_web_types::{BlendMode, BorderRadii, DisplayItem, Rect};
use std::collections::HashMap;

impl<'t> WindowPainter<'t> {
    pub(crate) fn emit_decor(&mut self, i: usize, cull: Bounds) {
        let n = &self.tree.nodes[i];
        if i == 0 && self.root_wrapped {
            if let Some(src) = self.tree.canvas_background_node {
                let vp_origin = Rect::new(
                    self.tree.viewport_scroll.x,
                    self.tree.viewport_scroll.y,
                    self.viewport.width,
                    self.viewport.height,
                );
                if has_fixed_bg(&self.tree.nodes[src]) {
                    self.has_fixed_bg_in_window = true;
                }
                canvas_background(
                    &self.tree.nodes[src],
                    n,
                    canvas_rect(self.tree, self.viewport),
                    vp_origin,
                    true,
                    &mut self.items,
                );
            }
        }
        if i != 0 && self.index.own_bounds[i].intersect(cull).is_empty() {
            return;
        }
        if matches!(&n.content, PaintContent::Form(kind) if has_face(&n.style.box_style, kind)) {
            return;
        }
        if (self.index.flags[i] & FLAG_FIXED_BG) != 0 {
            self.has_fixed_bg_in_window = true;
        }
        let ctx = bg_context(self.tree, i, None, self.viewport);
        if n.style.inherited.border_collapse == BorderCollapse::Separate
            && matches!(
                n.style.box_style.display,
                Display::TableRow
                    | Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
                    | Display::TableColumn
                    | Display::TableColumnGroup
            )
        {
            if visible(&n.style) {
                let is_col = matches!(n.style.box_style.display, Display::TableColumn | Display::TableColumnGroup);
                let outer = radii(&n.style, n.border_box);
                if !is_col {
                    outer_shadows(&n.style, n.border_box, outer, &mut self.items);
                    backdrop(&n.style.box_style, n.border_box, outer, &mut self.items);
                }
                if n.style.box_style.background_color.a > 0 || n.style.box_style.has_background_image() {
                    let mut cells = Vec::new();
                    if is_col {
                        if let Some(table_node) = n.parent {
                            table_cells(self.tree, table_node, &mut cells);
                        }
                    } else {
                        table_cells(self.tree, i, &mut cells);
                    }
                    for c in cells {
                        let cell = &self.tree.nodes[c];
                        if cell.border_box.width <= 0.0
                            || cell.border_box.height <= 0.0
                            || Bounds::from_rect(cell.border_box).intersect(cull).is_empty()
                        {
                            continue;
                        }
                        let (clip_rect, clip_radii) = if is_col {
                            let ix0 = cell.border_box.x.max(n.border_box.x);
                            let iy0 = cell.border_box.y.max(n.border_box.y);
                            let ix1 = cell.border_box.right().min(n.border_box.right());
                            let iy1 = cell.border_box.bottom().min(n.border_box.bottom());
                            if ix1 <= ix0 || iy1 <= iy0 {
                                continue;
                            }
                            let r = Rect::new(ix0, iy0, ix1 - ix0, iy1 - iy0);
                            let full = (ix0 - cell.border_box.x).abs() <= 0.5
                                && (iy0 - cell.border_box.y).abs() <= 0.5
                                && (ix1 - cell.border_box.right()).abs() <= 0.5
                                && (iy1 - cell.border_box.bottom()).abs() <= 0.5;
                            (r, if full { radii(&cell.style, cell.border_box) } else { BorderRadii::ZERO })
                        } else {
                            (cell.border_box, radii(&cell.style, cell.border_box))
                        };
                        self.items.push(DisplayItem::PushClip { rect: clip_rect, radii: clip_radii });
                        paint_background(&n.style, n.border_box, n.content_box, ctx, &mut self.items);
                        self.items.push(DisplayItem::PopClip);
                    }
                }
                if !is_col {
                    inset_shadows(&n.style, n.border_box, outer, &mut self.items);
                }
            }
            return;
        }
        let skip_bg = self.tree.canvas_background_node == Some(i);
        let virt = (n.fragment_count > 1).then(|| {
            self.stitched.get_or_insert_with(|| crate::background::stitched_boxes(self.tree)).get(&i).copied()
        }).flatten();
        if let Some(virt) = virt {
            crate::background::block_decor_sliced(n, virt, skip_bg, i == 0, ctx, &mut self.items);
        } else {
            decor(&n.style, n.border_box, n.content_box, skip_bg, i == 0, ctx, &mut self.items);
        }
        emit_column_rules(n, &mut self.items);
        first_line_background(self.tree, i, &mut self.items);
    }

    pub(crate) fn emit_inline_decor(&mut self, block: usize, line: usize, item: usize) {
        if let LineItem::InlineBox { node, rect } = &self.tree.nodes[block].lines[line].items[item] {
            let n = &self.tree.nodes[*node];
            if (self.index.flags[*node] & FLAG_FIXED_BG) != 0 {
                self.has_fixed_bg_in_window = true;
            }
            let ctx = bg_context(self.tree, *node, Some((block, line)), self.viewport);
            let used = (line == 0).then(|| first_line_gradient(self.tree, block, &n.style)).flatten();
            let style = used.as_ref().unwrap_or(&n.style);
            let border = n.border_box;
            let content_r = n.content_box;
            let fragment_content = Rect::new(
                rect.x + (content_r.x - border.x),
                rect.y + (content_r.y - border.y),
                (rect.width - (border.width - content_r.width)).max(0.0),
                (rect.height - (border.height - content_r.height)).max(0.0),
            );
            if !n.style.box_style.box_shadow.is_empty() {
                let mut frags: Vec<(usize, usize, Rect)> = Vec::new();
                for (li, lb) in self.tree.nodes[block].lines.iter().enumerate() {
                    for (ii, it) in lb.items.iter().enumerate() {
                        if let LineItem::InlineBox { node: n2, rect: r2 } = it {
                            if n2 == node {
                                frags.push((li, ii, *r2));
                            }
                        }
                    }
                }
                if frags.len() > 1 {
                    if let Some(idx) = frags.iter().position(|&(li, ii, _)| li == line && ii == item) {
                        let total_w: f32 = frags.iter().map(|(_, _, r)| r.width).sum();
                        let acc_x: f32 = frags[..idx].iter().map(|(_, _, r)| r.width).sum();
                        let virt = Rect::new(rect.x - acc_x, rect.y, total_w, rect.height);
                        inline_decor_sliced(
                            style,
                            *rect,
                            fragment_content,
                            virt,
                            idx == 0,
                            idx + 1 == frags.len(),
                            ctx,
                            &mut self.items,
                        );
                        return;
                    }
                }
            }
            decor(style, *rect, fragment_content, false, false, ctx, &mut self.items);
        }
    }

    pub(crate) fn emit_table_edges(&mut self, i: usize, cull: Bounds) {
        let n = &self.tree.nodes[i];
        if !visible(&n.style) || n.collapsed_edges.is_empty() {
            return;
        }
        if n.collapsed_edges.len() < 64 {
            table_edges(&n.collapsed_edges, &mut self.items);
            return;
        }
        let expanded = cull.expand(32.0);
        let visible_edges: Vec<CollapsedSeg> = n
            .collapsed_edges
            .iter()
            .copied()
            .filter(|e| !Bounds::from_rect(e.rect).intersect(expanded).is_empty())
            .collect();
        if !visible_edges.is_empty() {
            table_edges(&visible_edges, &mut self.items);
        }
    }

    fn emit_line_item(&mut self, block: usize, line: usize, item: usize, cull: Bounds) {
        match &self.tree.nodes[block].lines[line].items[item] {
            LineItem::InlineBox { node, rect } => {
                self.emit_inline_decor(block, line, item);
                self.queue_outline(*node, *rect);
            }
            LineItem::Text(_) => self.text.line_text(self.tree, (block, line, item), &mut self.items),
            LineItem::Atomic { node } => {
                if !is_hoisted(self.tree, *node) && self.may_touch_node(*node, cull) {
                    self.paint(*node, false, &[], cull);
                }
            }
        }
    }

    fn push_inline_effects(
        &mut self,
        u: usize,
        include_mask: bool,
        frags: &[(usize, Rect)],
        mut cull: Bounds,
    ) -> (usize, Bounds) {
        let bs = &self.tree.nodes[u].style.box_style;
        let mut pushed = 0;
        if bs.mix_blend_mode != BlendMode::Normal {
            self.push_state(DisplayItem::PushGroup { blend: bs.mix_blend_mode, isolate: true }, DisplayItem::PopGroup);
            pushed += 1;
        }
        if bs.opacity < 1.0 {
            self.push_state(DisplayItem::PushOpacity(bs.opacity.clamp(0.0, 1.0)), DisplayItem::PopOpacity);
            pushed += 1;
        }
        if include_mask && bs.mask().is_some() {
            let n = &self.tree.nodes[u];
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
        if crate::software::svg_defs_bridge::has_clip(bs) {
            let rect = frags.first().map_or(self.tree.nodes[u].border_box, |&(_, r)| r);
            if let Some(clip) = crate::software::svg_defs_bridge::clip_item(self.tree, u, rect) {
                self.push_state(clip, DisplayItem::PopClip);
                pushed += 1;
            }
        }
        if crate::software::svg_defs_bridge::has_filter(bs) {
            let bounds = frags
                .iter()
                .map(|&(_, r)| r)
                .reduce(|a, b| {
                    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
                })
                .unwrap_or(self.tree.nodes[u].border_box);
            cull = filter_cull_expand(cull, &filter_ops(&bs.filter));
            self.push_state(crate::software::svg_defs_bridge::filter_item(&self.tree.nodes[u], bounds), DisplayItem::PopFilter);
            pushed += 1;
        }
        // As in `stacking`: a Backdrop Root with a `backdrop-filter` inside and no layer of its
        // own isolates, and so does a context whose reparented boxes blend.
        let has_blend = bs.mix_blend_mode != BlendMode::Normal;
        let own_layer = has_blend || bs.opacity < 1.0 || (include_mask && bs.mask().is_some())
            || crate::software::svg_defs_bridge::has_filter(bs);
        let blends = self.index.reparented.get(&u).is_some_and(|cs| {
            cs.iter().any(|&c| self.tree.nodes[c].style.box_style.mix_blend_mode != BlendMode::Normal)
        });
        if (!own_layer && crate::stacking::creates_backdrop_root(bs) && self.index.backdrop_descendant[u]) || (!has_blend && blends) {
            self.push_state(DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true }, DisplayItem::PopGroup);
            pushed += 1;
        }
        (pushed, cull)
    }

    fn emit_inline_group(&mut self, block: usize, u: usize, list: &[(usize, usize)], with_sticky: bool, mut cull: Bounds) {
        let n = &self.tree.nodes[block];
        let frags: Vec<(usize, Rect)> = list
            .iter()
            .filter_map(|&(gl, gi)| match n.lines[gl].items[gi] {
                LineItem::InlineBox { node, rect } if node == u => Some((gl, rect)),
                _ => None,
            })
            .collect();
        let frame = self.outlines.len();
        let mut pushed = 0;
        if with_sticky {
            let (p, c) = self.push_sticky(u, cull);
            pushed += p;
            cull = c;
        }
        let slice_mask = self.tree.nodes[u].style.box_style.mask().is_some() && frags.len() > 1;
        let (fx_pushed, inner_cull) = self.push_inline_effects(u, !slice_mask, &frags, cull);
        pushed += fx_pushed;
        if slice_mask {
            let total_w: f32 = frags.iter().map(|(_, r)| r.width).sum();
            let mut acc_x = 0.0f32;
            for (fl, fr) in frags {
                let origin_box = Rect::new(fr.x - acc_x, fr.y, total_w, fr.height);
                let un = &self.tree.nodes[u];
                let group = crate::mask::mask_group_sliced(un, un.style.box_style.mask().expect("mask"), origin_box, fr);
                self.push_state(DisplayItem::PushMask { bounds: group.bounds }, DisplayItem::PopMask);
                let mut source = vec![DisplayItem::MaskSource { luminance: group.luminance }];
                source.extend(group.source);
                self.masks.push(source);
                for &(gl, gi) in list {
                    if gl == fl {
                        self.emit_line_item(block, gl, gi, inner_cull);
                    }
                }
                self.pop_states(1);
                acc_x += fr.width;
            }
        } else {
            for &(gl, gi) in list {
                self.emit_line_item(block, gl, gi, inner_cull);
            }
        }
        self.flush_outlines(frame, inner_cull);
        self.pop_states(pushed);
    }

    pub(crate) fn paint_hoisted_inline(&mut self, u: usize, cull: Bounds) {
        let Some(block) = self.tree.nodes[u].parent else { return };
        let n = &self.tree.nodes[block];
        let mut list: Vec<(usize, usize)> = Vec::new();
        for (line, l) in n.lines.iter().enumerate() {
            let mut active: Vec<(usize, Rect)> = Vec::new();
            for (item, it) in l.items.iter().enumerate() {
                let (r, owner_hint) = match it {
                    LineItem::InlineBox { node, rect } => (*rect, Some(*node)),
                    LineItem::Text(t) => (t.rect, Some(t.owner)),
                    LineItem::Atomic { node } => (self.tree.nodes[*node].border_box, None),
                };
                while let Some(&(a, ur)) = active.last() {
                    if owner_hint == Some(a) {
                        break;
                    }
                    if r.width > 0.0 && ur.right() <= r.x + 0.5 {
                        active.pop();
                    } else {
                        break;
                    }
                }
                if let LineItem::InlineBox { node, rect } = it {
                    if is_hoisted_inline(self.tree, *node) {
                        active.push((*node, *rect));
                    }
                }
                if active.last().is_some_and(|&(a, _)| a == u) {
                    list.push((line, item));
                }
            }
        }
        if !list.is_empty() {
            self.emit_inline_group(block, u, &list, true, cull);
        }
    }

    pub(crate) fn inline_content(&mut self, i: usize, cull: Bounds) {
        let n = &self.tree.nodes[i];
        if (n.marker_image.is_some() || n.marker.is_some())
            && !self.index.own_bounds[i].intersect(cull).is_empty()
        {
            emit_marker_image(n, &mut self.items);
            if let Some(m) = &n.marker {
                self.text.marker(self.tree, m, &mut self.items);
            }
        }
        if !matches!(n.content, PaintContent::Box | PaintContent::Inline) {
            if !self.index.own_bounds[i].intersect(cull).is_empty() {
                content(n, &mut self.items);
                crate::subframe::emit_node_subframe(self.tree, i, 0, &mut self.items);
            }
        }
        if !n.lines.is_empty() {
            let any_inline_fx = n.lines.iter().flat_map(|l| &l.items).any(|it| match it {
                LineItem::InlineBox { node, .. } => {
                    has_inline_effects(&self.tree.nodes[*node].style.box_style)
                        || is_hoisted_inline(self.tree, *node)
                }
                _ => false,
            });
            if !any_inline_fx {
                if let Some(bvh) = self.index.line_bvh.get(&i) {
                    bvh.visit_y(cull.y0, cull.y1, |line| {
                        let count = self.tree.nodes[i].lines[line].items.len();
                        for item in 0..count {
                            self.emit_line_item(i, line, item, cull);
                        }
                    });
                } else {
                    for line in 0..n.lines.len() {
                        let l = &self.tree.nodes[i].lines[line];
                        let pad = l.rect.height.max(24.0) * 2.0;
                        let approx = Bounds {
                            x0: f32::NEG_INFINITY,
                            y0: l.rect.y - pad,
                            x1: f32::INFINITY,
                            y1: l.rect.bottom() + pad,
                        };
                        let needs_exact = l.items.iter().any(|it| match it {
                            LineItem::Atomic { .. } => true,
                            LineItem::InlineBox { node, .. } => {
                                let ib = &self.tree.nodes[*node];
                                !ib.style.box_style.box_shadow.is_empty()
                                    || crate::background::has_outline(&ib.style)
                            }
                            LineItem::Text(_) => false,
                        });
                        if !needs_exact && approx.intersect(cull).is_empty() && n.style.inherited.text_shadow.is_empty() {
                            continue;
                        }
                        let count = l.items.len();
                        for item in 0..count {
                            self.emit_line_item(i, line, item, cull);
                        }
                    }
                }
            } else {
                let mut item_group: Vec<Vec<Option<usize>>> = Vec::with_capacity(n.lines.len());
                let mut group_items: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
                for (line, l) in n.lines.iter().enumerate() {
                    let mut active: Vec<(usize, Rect)> = Vec::new();
                    let mut groups = Vec::with_capacity(l.items.len());
                    for (item, it) in l.items.iter().enumerate() {
                        let (r, owner_hint) = match it {
                            LineItem::InlineBox { node, rect } => (*rect, Some(*node)),
                            LineItem::Text(t) => (t.rect, Some(t.owner)),
                            LineItem::Atomic { node } => (self.tree.nodes[*node].border_box, None),
                        };
                        while let Some(&(u, ur)) = active.last() {
                            if owner_hint == Some(u) {
                                break;
                            }
                            if r.width > 0.0 && ur.right() <= r.x + 0.5 {
                                active.pop();
                            } else {
                                break;
                            }
                        }
                        if let LineItem::InlineBox { node, rect } = it {
                            if has_inline_effects(&self.tree.nodes[*node].style.box_style)
                                || is_hoisted_inline(self.tree, *node)
                            {
                                active.push((*node, *rect));
                            }
                        }
                        let hoisted = active.iter().rev().find(|&&(u, _)| is_hoisted_inline(self.tree, u)).map(|&(u, _)| u);
                        let g = hoisted.or_else(|| active.first().map(|&(u, _)| u));
                        if let Some(u) = g {
                            if !is_hoisted_inline(self.tree, u) {
                                group_items.entry(u).or_default().push((line, item));
                            }
                        }
                        groups.push(g);
                    }
                    item_group.push(groups);
                }
                let mut emitted = HashMap::<usize, bool>::new();
                for (line, l) in n.lines.iter().enumerate() {
                    for item in 0..l.items.len() {
                        match item_group[line][item] {
                            None => self.emit_line_item(i, line, item, cull),
                            Some(u) if is_hoisted_inline(self.tree, u) => {}
                            Some(u) => {
                                if emitted.insert(u, true).is_none() {
                                    let list = group_items.get(&u).map(Vec::as_slice).unwrap_or(&[]);
                                    self.emit_inline_group(i, u, list, false, cull);
                                }
                            }
                        }
                    }
                }
            }
            return;
        }
        if is_flex_or_grid(n.style.box_style.display) {
            if let Some(ordered) = self.index.flex_order.get(&i) {
                for &c in ordered {
                    if self.may_touch_node(c, cull) {
                        self.paint(c, false, &[], cull);
                    }
                }
            } else {
                self.visit_children(i, cull, |s, c| {
                    if s.tree.nodes[c].content != PaintContent::Inline
                        && !is_hoisted(s.tree, c)
                        && s.may_touch_node(c, cull)
                    {
                        s.paint(c, false, &[], cull);
                    }
                });
            }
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
            s.clipped(c, cull, |s, ic| s.inline_content(c, ic));
            s.queue_outline(c, s.tree.nodes[c].border_box);
        });
    }
}
