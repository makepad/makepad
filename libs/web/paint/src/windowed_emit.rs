#![forbid(unsafe_code)]
//! Decoration, table-edge, and inline-content emission helpers for `WindowPainter`.

use crate::background::{
    backdrop, canvas_background, decor, inline_decor_sliced, inset_shadows, outer_shadows,
    paint_background, radii,
};
use crate::painter::{
    bg_context, canvas_rect, content, emit_column_rules, emit_marker_image, first_line_background,
    first_line_gradient, has_face, table_cells, table_edges, visible,
};
use crate::spatial::{has_fixed_bg, Bounds, FLAG_FIXED_BG};
use crate::stacking::{has_inline_effects, is_flex_or_grid, is_float, is_hoisted, is_hoisted_inline};
use crate::stacking_order::z_of;
use crate::inline_tree::{assign_members, group_of, merge_later, own_decor, split_nested, Ancestry, Chains, Later};
use crate::windowed::{filter_cull_expand, WindowPainter};
use makepad_web_css::{BorderCollapse, Display};
use makepad_web_layout::{CollapsedSeg, LineItem, PaintContent};
use makepad_web_types::{BlendMode, BorderRadii, DisplayItem, Rect};
use makepad_web_css::FastMap;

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
        crate::subframe::emit_hit_region(self.tree, n, n.border_box, &mut self.items);
        if matches!(&n.content, PaintContent::Form(kind) if has_face(&n.style.box_style, kind)) {
            return;
        }
        if (self.index.flags[i] & FLAG_FIXED_BG) != 0 {
            self.has_fixed_bg_in_window = true;
        }
        let mut mask = None;
        let ctx = bg_context(self.tree, i, None, self.viewport, &mut self.texts, &mut mask);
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
                if n.style.box_style.paint.background_color.a > 0 || n.style.box_style.has_background_image() {
                    let mut cells = Vec::new();
                    if is_col {
                        if let Some(table_node) = n.parent {
                            table_cells(self.tree, table_node, &mut cells);
                        }
                    } else {
                        table_cells(self.tree, i, &mut cells);
                    }
                    // A row or column parted by columns is positioned as one box.
                    let area = (n.fragment_count > 1).then(|| self.stitched.get_or_insert_with(|| crate::background::stitched_boxes(self.tree)).get(&i).copied()).flatten();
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
                        paint_background(&n.style, area.unwrap_or(n.border_box), area.unwrap_or(n.content_rect()), ctx, &mut self.items);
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
        // A cloned fragment is decorated on its own.
        let virt = (n.fragment_count > 1 && !n.style.box_style.clones_decorations()).then(|| {
            self.stitched.get_or_insert_with(|| crate::background::stitched_boxes(self.tree)).get(&i).copied()
        }).flatten();
        if let Some(virt) = virt {
            crate::background::block_decor_sliced(n, virt, skip_bg, i == 0, ctx, &mut self.items);
        } else {
            crate::background::node_decor(n, n.border_box, n.content_rect(), skip_bg, i == 0, ctx, &mut self.items);
        }
        if !crate::skips_node_contents(n) {
            emit_column_rules(self.tree, i, &mut self.items);
            first_line_background(self.tree, i, &mut self.items);
        }
    }

    pub(crate) fn emit_inline_decor(&mut self, block: usize, line: usize, item: usize) {
        if let LineItem::InlineBox { node, rect } = &self.tree.nodes[block].lines[line].items[item] {
            let n = &self.tree.nodes[*node];
            crate::subframe::emit_hit_region(self.tree, n, *rect, &mut self.items);
            if (self.index.flags[*node] & FLAG_FIXED_BG) != 0 {
                self.has_fixed_bg_in_window = true;
            }
            let mut mask = None;
            let ctx = bg_context(self.tree, *node, Some((block, line)), self.viewport, &mut self.texts, &mut mask);
            let used = (line == 0).then(|| first_line_gradient(self.tree, block, &n.style)).flatten();
            let style = used.as_ref().unwrap_or(&n.style);
            let border = n.border_box;
            let content_r = n.content_rect();
            let fragment_content = Rect::new(
                rect.x + (content_r.x - border.x),
                rect.y + (content_r.y - border.y),
                (rect.width - (border.width - content_r.width)).max(0.0),
                (rect.height - (border.height - content_r.height)).max(0.0),
            );
            if !n.style.box_style.paint.box_shadow.is_empty() && !n.style.box_style.clones_decorations() {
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
        if !visible(&n.style) || n.collapsed_edges().is_empty() {
            return;
        }
        if n.collapsed_edges().len() < 64 {
            table_edges(n.collapsed_edges(), &mut self.items);
            return;
        }
        let expanded = cull.expand(32.0);
        let visible_edges: Vec<CollapsedSeg> = n
            .collapsed_edges()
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
            LineItem::Text(t) => {
                crate::subframe::emit_hit_region(self.tree, &self.tree.nodes[t.owner], t.rect, &mut self.items);
                self.text.line_text(self.tree, (block, line, item), &mut self.texts, &mut self.items);
            }
            LineItem::Atomic { node } => {
                if !is_hoisted(self.tree, *node) && self.may_touch_node(*node, cull) {
                    self.paint(*node, false, &[], cull);
                }
            }
        }
    }

    /// A float paints apart from the lines, still inside the opacity, filter and other
    /// effects of the inline boxes around it. Returns how many states to pop.
    pub(crate) fn push_enclosing_inline_effects(&mut self, block: usize, float: usize, mut cull: Bounds) -> (usize, Bounds) {
        if self.tree.nodes[float].inline_parent_id.is_none() {
            return (0, cull);
        }
        let ancestry = Ancestry::new(self.tree, block);
        let around: Vec<usize> = std::iter::successors(ancestry.parent(float), |&u| ancestry.parent(u))
            .filter(|&u| has_inline_effects(&self.tree.nodes[u].style.box_style))
            .collect();
        let mut pushed = 0;
        for u in around.into_iter().rev() {
            let (count, inner) = self.push_inline_effects(u, false, &[], cull);
            pushed += count;
            cull = inner;
        }
        (pushed, cull)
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
        if bs.fx.mix_blend_mode != BlendMode::Normal {
            self.push_state(DisplayItem::PushGroup { blend: bs.fx.mix_blend_mode, isolate: true }, DisplayItem::PopGroup);
            pushed += 1;
        }
        if bs.fx.opacity < 1.0 || self.compositor && bs.will_change_any(&["opacity"]) {
            self.promote(u, self.items.len(), crate::LayerProperty::Opacity);
            self.push_state(DisplayItem::PushOpacity(bs.fx.opacity.clamp(0.0, 1.0)), DisplayItem::PopOpacity);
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
            let item = crate::software::svg_defs_bridge::filter_item(&self.tree.nodes[u], bounds);
            cull = filter_cull_expand(cull, &item);
            self.push_state(item, DisplayItem::PopFilter);
            pushed += 1;
        }
        // As in `stacking`: a Backdrop Root with a `backdrop-filter` inside and no layer of its
        // own isolates, and so does a context whose reparented boxes blend.
        let has_blend = bs.fx.mix_blend_mode != BlendMode::Normal;
        let own_layer = has_blend || bs.fx.opacity < 1.0 || (include_mask && bs.mask().is_some())
            || crate::software::svg_defs_bridge::has_filter(bs);
        let blends = self.index.reparented.get(&u).is_some_and(|cs| {
            cs.iter().any(|&c| self.tree.nodes[c].style.box_style.fx.mix_blend_mode != BlendMode::Normal)
        });
        if (!own_layer && crate::stacking::creates_backdrop_root(bs) && self.index.backdrop_descendant[u]) || (!has_blend && blends) {
            self.push_state(DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true }, DisplayItem::PopGroup);
            pushed += 1;
        }
        (pushed, cull)
    }

    /// The effect chains (outermost first) of `block`'s line items: the inline boxes that group
    /// paint, effectful or hoisted.
    fn effect_chains(&self, block: usize) -> Chains {
        let tree = self.tree;
        let keep = |u: usize| has_inline_effects(&tree.nodes[u].style.box_style) || is_hoisted_inline(tree, u);
        Ancestry::new(tree, block).chains(&keep)
    }

    /// Paints `list`, members of `u`'s group in document order: each item `u` holds itself in
    /// place, and each nested effect group as a whole where its first item stands.
    /// A nested sticky box paints in `u`'s stacking context by its z-index ([`split_nested`]);
    /// one at or above zero goes to `later`, when given, as in the full walk.
    fn emit_members(&mut self, block: usize, u: usize, list: &[(usize, usize)], chains: &Chains, cull: Bounds,
                    mut later: Option<&mut Vec<(usize, Vec<(usize, usize)>)>>) {
        let tree = self.tree;
        for (v, items) in split_nested(chains, u, list, |v| is_hoisted_inline(tree, v).then(|| z_of(tree, v)), |it| own_decor(tree, block, u, it)) {
            match (v, later.as_deref_mut()) {
                (None, _) => items.iter().for_each(|&(gl, gi)| self.emit_line_item(block, gl, gi, cull)),
                (Some(v), Some(later)) if is_hoisted_inline(tree, v) && z_of(tree, v) >= 0 => later.push((v, items)),
                (Some(v), _) => self.emit_inline_group(block, v, &items, is_hoisted_inline(tree, v), cull, chains),
            }
        }
    }

    /// As the full walk's: a sliced mask positions over every fragment of `u` in the block and
    /// splits the members by fragment, each masking its own or, with boxes reparented into `u`,
    /// one mask wrapping the whole group; those boxes paint around its line content by z-index,
    /// in one order with its nested sticky boxes.
    fn emit_inline_group(&mut self, block: usize, u: usize, list: &[(usize, usize)], with_sticky: bool, mut cull: Bounds,
                         chains: &Chains) {
        let tree = self.tree;
        let (lo, near) = chains.fragments_over(tree, u, list);
        let frags: Vec<(usize, Rect)> = near.iter().filter(|f| list.binary_search(&(f.0, f.1)).is_ok()).map(|f| (f.0, f.2)).collect();
        let frame = self.outlines.len();
        let mut pushed = 0;
        if with_sticky {
            let (p, c) = self.push_sticky(u, cull);
            pushed += p;
            cull = c;
        }
        let slice_mask = tree.nodes[u].style.box_style.mask().is_some() && chains.fragments(tree, u).len() > 1;
        let (fx_pushed, inner_cull) = self.push_inline_effects(u, !slice_mask, &frags, cull);
        pushed += fx_pushed;
        let origins = if slice_mask { chains.origins(tree, u).get(lo..lo + near.len()).unwrap_or(&[]) } else { &[] };
        let un = &tree.nodes[u];
        let mask_of = |slices: &mut dyn Iterator<Item = (Rect, Rect)>| {
            let group = crate::mask::mask_group_slices(un, un.style.box_style.mask().expect("mask"), slices);
            let mut source = vec![DisplayItem::MaskSource { luminance: group.luminance }];
            source.extend(group.source);
            (DisplayItem::PushMask { bounds: group.bounds }, source)
        };
        // Boxes reparented into the inline paint in its group: z < 0 after its own backgrounds,
        // z >= 0 after its line content, all inside one mask of the fragments when it is sliced.
        let entry = self.index.stacking.get(&u);
        let whole_mask = slice_mask && self.index.reparented.contains_key(&u);
        if whole_mask {
            let (item, source) = mask_of(&mut near.iter().zip(origins).map(|(f, &o)| (o, f.2)));
            self.push_state(item, DisplayItem::PopMask);
            self.masks.push(source);
            pushed += 1;
        }
        let mut list = list.to_vec();
        if let Some(entry) = entry.filter(|e| e.split > 0) {
            for &(gl, gi) in list.iter().filter(|&&it| own_decor(tree, block, u, it)) {
                self.emit_line_item(block, gl, gi, inner_cull);
            }
            list.retain(|&it| !own_decor(tree, block, u, it));
            self.visit_hoisted_slice(u, entry, true, true, &[], inner_cull);
        }
        let per_fragment = slice_mask && !whole_mask;
        let parts = if slice_mask { assign_members(tree, block, near, &list) } else { vec![list] };
        let mut later = Vec::new();
        for (k, members) in parts.into_iter().enumerate() {
            if members.is_empty() {
                continue;
            }
            if per_fragment {
                let (item, source) = mask_of(&mut std::iter::once((origins[k], near[k].2)));
                self.push_state(item, DisplayItem::PopMask);
                self.masks.push(source);
            }
            self.emit_members(block, u, &members, chains, inner_cull, (!per_fragment).then_some(&mut later));
            if per_fragment {
                self.pop_states(1);
            }
        }
        let positive = entry.map_or(&[][..], |e| &e.hoisted[e.split..]);
        if later.is_empty() {
            if let Some(entry) = entry {
                self.visit_hoisted_slice(u, entry, false, true, &[], inner_cull);
            }
        } else {
            for x in merge_later(tree, later, positive) {
                match x {
                    Later::Nested(v, items) => self.emit_inline_group(block, v, &items, true, inner_cull, chains),
                    Later::Reparented(k) => {
                        let e = entry.expect("reparented");
                        if !e.hoisted_bounds[e.split + k].intersect(inner_cull).is_empty() {
                            self.paint_hoisted(u, positive[k], true, &[], inner_cull);
                        }
                    }
                }
            }
        }
        self.flush_outlines(frame, inner_cull);
        self.pop_states(pushed);
    }

    pub(crate) fn paint_hoisted_inline(&mut self, u: usize, cull: Bounds) {
        let Some(block) = self.tree.nodes[u].parent else { return };
        let chains = self.effect_chains(block);
        let tree = self.tree;
        let mut list: Vec<(usize, usize)> = Vec::new();
        for (line, l) in chains.iter().enumerate() {
            for (item, c) in l.iter().enumerate() {
                if group_of(tree, c) == Some(u) {
                    list.push((line, item));
                }
            }
        }
        if !list.is_empty() || self.index.reparented.contains_key(&u) {
            self.emit_inline_group(block, u, &list, true, cull, &chains);
        }
    }

    pub(crate) fn inline_content(&mut self, i: usize, cull: Bounds) {
        let n = &self.tree.nodes[i];
        if (n.marker_image().is_some() || n.marker().is_some())
            && !self.index.own_bounds[i].intersect(cull).is_empty()
        {
            emit_marker_image(n, &mut self.items);
            if let Some(m) = n.marker() {
                self.text.marker(self.tree, m, &mut self.texts, &mut self.items);
            }
        }
        if !matches!(n.content, PaintContent::Box | PaintContent::Inline) {
            if !self.index.own_bounds[i].intersect(cull).is_empty() {
                let start = self.items.len();
                content(n, &mut self.texts, &mut self.items);
                if self.compositor && matches!(n.content, PaintContent::Video(_) | PaintContent::Canvas(_)) {
                    if let Some(k) = self.items[start..].iter().position(|v| matches!(v, DisplayItem::DrawVideo { .. } | DisplayItem::DrawCanvas { .. })) {
                        self.promote(i, start + k, crate::LayerProperty::Surface);
                    }
                }
                crate::subframe::emit_node_subframe_mapped(self.tree, i, 0, &mut self.texts, &mut self.items, &mut self.isolate);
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
                                !ib.style.box_style.paint.box_shadow.is_empty()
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
                // Group by inline ancestry: an item's innermost hoisted inline box (painted in its
                // own step) or else its outermost effectful one.
                let chains = self.effect_chains(i);
                let tree = self.tree;
                let mut item_group: Vec<Vec<Option<usize>>> = Vec::with_capacity(chains.len());
                let mut group_items: FastMap<usize, Vec<(usize, usize)>> = FastMap::default();
                for (line, l) in chains.iter().enumerate() {
                    let groups = l.iter().enumerate().map(|(item, c)| {
                        let g = group_of(tree, c);
                        if let Some(u) = g.filter(|&u| !is_hoisted_inline(tree, u)) {
                            group_items.entry(u).or_default().push((line, item));
                        }
                        g
                    }).collect();
                    item_group.push(groups);
                }
                let mut emitted = FastMap::<usize, bool>::default();
                for (line, l) in n.lines.iter().enumerate() {
                    for item in 0..l.items.len() {
                        match item_group[line][item] {
                            None => self.emit_line_item(i, line, item, cull),
                            Some(u) if is_hoisted_inline(self.tree, u) => {}
                            Some(u) => {
                                if emitted.insert(u, true).is_none() {
                                    let list = group_items.get(&u).map(Vec::as_slice).unwrap_or(&[]);
                                    self.emit_inline_group(i, u, list, false, cull, &chains);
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
            s.clipped(c, cull, false, |s, ic| s.inline_content(c, ic));
            s.queue_outline(c, s.tree.nodes[c].border_box);
        });
    }
}

#[test]
fn cloned_inline_shadows_use_each_fragments_padding_box_in_both_walks() {
    use crate::{build_display_list, build_display_list_windowed, PaintIndex};
    use makepad_web_css::{BoxShadow, ComputedStyle, PropId};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{BorderStyle, Color, EdgeSizes, FixedTextMeasurer, Size};

    let mut style = ComputedStyle::default();
    let root = style.anonymous_block();
    let br = LayoutInputNode::element(4, "br", style.clone(), vec![]);
    let bs = &mut style.box_style;
    bs.ext.get_or_insert_with(Default::default).set_extra(PropId::BoxDecorationBreak, Some("clone".into()));
    bs.border_width = EdgeSizes::all(2.);
    bs.paint_mut().border_style = [BorderStyle::Solid; 4];
    bs.paint_mut().box_shadow.push(BoxShadow {
        offset_x: 0., offset_y: 0., blur: 0., spread: 200., color: Color::BLACK, inset: true,
    });
    let span = LayoutInputNode::element(2, "span", style, vec![
        LayoutInputNode::text(3, "abc"), br, LayoutInputNode::text(5, "xyz"),
    ]);
    let viewport = Size::new(120., 120.);
    let block = LayoutInputNode::element(1, "div", root, vec![span]);
    let tree = compute_layout(&block, viewport, &mut FixedTextMeasurer);
    let expected: Vec<_> = tree.root().unwrap().lines.iter().flat_map(|line| &line.items).filter_map(|item| {
        let LineItem::InlineBox { node, rect } = item else { return None };
        if tree.nodes[*node].style.box_style.paint.box_shadow.is_empty() { return None; }
        Some(Rect::new(rect.x + 2., rect.y + 2., rect.width - 4., rect.height - 4.))
    }).collect();
    assert_eq!(expected.len(), 2);
    let full = build_display_list(&tree, viewport);
    let window = build_display_list_windowed(&tree, &PaintIndex::build(&tree), viewport, Size::ZERO);
    for list in [&full, &window.list] {
        let shadows: Vec<_> = list.items.iter().filter_map(|item| match item {
            DisplayItem::BoxShadow(s) if s.inset => Some(s.rect),
            _ => None,
        }).collect();
        assert_eq!(shadows, expected);
    }
}
