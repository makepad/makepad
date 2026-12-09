#![forbid(unsafe_code)]

//! Paint order (CSS 2.1 Appendix E) as a flat list of operations. The
//! painter turns the list into display items and the hit tester walks the
//! same list, so a hit is always the topmost thing painted.

use crate::inline_tree::{assign_members, group_of, in_effect_group, merge_later, own_decor, Later, split_nested, Ancestry, Chains};
use makepad_web_css::Display;
use makepad_web_layout::{LineItem, PaintContent, PaintableTree};
use makepad_web_types::Rect;
use std::collections::HashMap;
pub(crate) use crate::stacking_order::{
    compute_paint_order, creates_backdrop_root, has_inline_effects, is_context, is_flex_or_grid, is_float, is_hoisted,
    is_hoisted_inline, is_viewport_fixed, line_clamp_float_owner, z_of, Op,
};

struct Builder<'t> {
    tree: &'t PaintableTree,
    reparented: HashMap<usize, Vec<usize>>,
    /// True for each node that has at least one descendant with a non-empty `backdrop-filter`.
    backdrop_descendant: Vec<bool>,
    /// CSS Flexbox 1 §5.4 / Grid 1 §5.4 `order`-modified document order for z-index tie-breaking.
    paint_order: Vec<u32>,
    ops: Vec<Op>,
    outlines: Vec<Op>,
}

impl<'t> Builder<'t> {
    /// True when the box forms a stacking context.
    fn is_context(&self, i: usize) -> bool { is_context(self.tree, i) }
    fn is_hoisted_inline(&self, i: usize) -> bool { is_hoisted_inline(self.tree, i) }
    fn is_hoisted(&self, i: usize) -> bool { is_hoisted(self.tree, i) }
    fn z(&self, i: usize) -> i32 { z_of(self.tree, i) }

    /// The hoisted boxes of the stacking context `i`, without those of
    /// the stacking contexts nested in it.
    fn collect(&self, i: usize, out: &mut Vec<usize>) {
        for &c in &self.tree.nodes[i].children {
            if self.tree.nodes[c].stacking_parent.is_some() {
                continue;
            }
            // A sticky inline inside an effect box paints in that box's group.
            if self.is_hoisted(c) && !in_effect_group(self.tree, c) {
                out.push(c);
            }
            if !self.is_context(c) {
                self.collect(c, out);
            }
        }
    }

    /// Opens the clip and the scroll offset of a box; returns how many
    /// operations to pop.
    fn push_clip(&mut self, i: usize) -> usize {
        let n = &self.tree.nodes[i];
        // A form control is one native face, border and outline. It has no
        // child content to wrap in its own overflow clip.
        // CSS 2.1 §11.1.1 / Overflow 3 §3.1: `overflow` does not apply to internal
        // table row/row-group/column boxes or non-replaced inline boxes.
        if i == 0
            || !crate::painter_box::clips_contents(&n.style.box_style)
            || matches!(n.content, PaintContent::Form(_) | PaintContent::Inline)
            || matches!(
                n.style.box_style.display,
                Display::TableRow
                    | Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
                    | Display::TableColumn
                    | Display::TableColumnGroup
            )
        {
            return 0;
        }
        self.ops.push(Op::PushClip(i));
        let max = n.max_scroll();
        let scroll = crate::painter::effective_scroll_offset(n);
        if n.style.box_style.is_scroll_container()
            && (max.x > 0.0 || max.y > 0.0 || scroll.x != 0.0 || scroll.y != 0.0) {
            self.ops.push(Op::PushScroll(i));
            return 2;
        }
        1
    }

    fn pop(&mut self, count: usize) {
        for _ in 0..count {
            self.ops.push(Op::Pop);
        }
    }

    /// Runs `f` inside the clip of box `c`; drops the clip when `f`
    /// painted nothing.
    fn clipped(&mut self, c: usize, f: impl FnOnce(&mut Self)) {
        let mark = self.ops.len();
        let pushed = self.push_clip(c);
        let inner = self.ops.len();
        let frame = self.outlines.len();
        f(self);
        if pushed > 0 {
            self.flush_outlines(frame);
        }
        if self.ops.len() == inner {
            self.ops.truncate(mark);
        } else {
            self.pop(pushed);
        }
    }

    fn queue_outline(&mut self, node: usize, rect: Rect) {
        let n = &self.tree.nodes[node];
        // An `auto` outline is the UA's focus look, which a native face draws itself.
        let in_face = n.style.box_style.outline_auto
            && matches!(&n.content, PaintContent::Form(kind) if crate::painter::has_face(&n.style.box_style, kind));
        if !in_face && crate::background::has_outline(&n.style) {
            self.outlines.push(Op::Outline { node, rect });
        }
    }

    fn flush_outlines(&mut self, frame: usize) {
        self.ops.extend(self.outlines.drain(frame..));
    }

    fn is_float(&self, i: usize) -> bool { is_float(self.tree, i) }

    fn line_clamp_float_owner(&self, i: usize) -> Option<usize> { line_clamp_float_owner(self.tree, i) }

    fn enclosing_line_clamp_float(&self, i: usize, root: usize, chain: &[usize]) -> Option<usize> {
        let mut cur = Some(i);
        while let Some(node) = cur {
            if let Some(lc) = self.line_clamp_float_owner(node) {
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

    fn floats(&mut self, i: usize) {
        if is_flex_or_grid(self.tree.nodes[i].style.box_style.display) {
            return;
        }
        for &c in &self.tree.nodes[i].children {
            if self.is_hoisted(c) { continue }
            if self.is_float(c) {
                if let Some(lc) = self.line_clamp_float_owner(c) {
                    self.ops.push(Op::PushLineClampFloatClip(lc));
                    self.paint(c, false, &[]);
                    self.ops.push(Op::Pop);
                } else {
                    self.paint(c, false, &[]);
                }
            } else if self.tree.nodes[i].lines.is_empty() {
                self.clipped(c, |s| s.floats(c));
            }
        }
    }

    /// Backgrounds and borders of the in-flow block descendants, in tree order.
    fn block_decor(&mut self, i: usize) {
        let tree = self.tree;
        if !tree.nodes[i].lines.is_empty() || is_flex_or_grid(tree.nodes[i].style.box_style.display) {
            return;
        }
        for &c in &tree.nodes[i].children {
            if tree.nodes[c].content == PaintContent::Inline || self.is_hoisted(c) || self.is_float(c) {
                continue;
            }
            self.ops.push(Op::Decor(c));
            self.clipped(c, |s| s.block_decor(c));
        }
        if !tree.nodes[i].collapsed_edges.is_empty() {
            self.ops.push(Op::TableEdges(i));
        }
    }

    fn push_inline_effects(&mut self, u: usize, include_mask: bool, frags: &[(usize, Rect)]) -> usize {
        let bs = &self.tree.nodes[u].style.box_style;
        let mut pushed = 0;
        let has_blend = bs.mix_blend_mode != makepad_web_types::BlendMode::Normal;
        let has_opacity = bs.opacity < 1.0;
        if has_blend {
            self.ops.push(Op::PushBlend(u));
            pushed += 1;
        }
        if has_opacity {
            self.ops.push(Op::PushOpacity(u));
            pushed += 1;
        }
        if include_mask && bs.mask().is_some() {
            self.ops.push(Op::PushMask(u));
            pushed += 1;
        }
        if crate::software::svg_defs_bridge::has_clip(bs) {
            let rect = frags.first().map_or(self.tree.nodes[u].border_box, |&(_, r)| r);
            self.ops.push(Op::PushInlineClipPath { node: u, rect });
            pushed += 1;
        }
        if crate::software::svg_defs_bridge::has_filter(bs) {
            let bounds = frags.iter().map(|&(_, r)| r).reduce(|a, b| {
                let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
            }).unwrap_or(self.tree.nodes[u].border_box);
            self.ops.push(Op::PushInlineFilter { node: u, bounds });
            pushed += 1;
        }
        // Like `paint`: a Backdrop Root with a `backdrop-filter` inside and no layer of its own
        // isolates, and so does a context whose reparented boxes blend.
        let own_layer = has_blend || has_opacity || (include_mask && bs.mask().is_some())
            || crate::software::svg_defs_bridge::has_filter(bs);
        let blends = self.reparented.get(&u).is_some_and(|cs| {
            cs.iter().any(|&c| self.tree.nodes[c].style.box_style.mix_blend_mode != makepad_web_types::BlendMode::Normal)
        });
        if (!own_layer && creates_backdrop_root(bs) && self.backdrop_descendant[u]) || (!has_blend && blends) {
            self.ops.push(Op::PushIsolate);
            pushed += 1;
        }
        pushed
    }

    /// The boxes reparented into inline stacking context `u` and their hoisted descendants, in
    /// z order: (z < 0, z >= 0).
    fn inline_hoisted(&self, u: usize) -> (Vec<usize>, Vec<usize>) {
        let mut hoisted = Vec::new();
        for &c in self.reparented.get(&u).map(Vec::as_slice).unwrap_or(&[]) {
            hoisted.push(c);
            if !self.is_context(c) {
                self.collect(c, &mut hoisted);
            }
        }
        hoisted.sort_by_key(|&c| (self.z(c), self.paint_order[c]));
        let split = hoisted.iter().position(|&c| self.z(c) >= 0).unwrap_or(hoisted.len());
        let positive = hoisted.split_off(split);
        (hoisted, positive)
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
    /// one at or above zero goes to `later`, when given, to paint in one z order with the boxes
    /// reparented into `u` ([`merge_later`]).
    fn emit_members(&mut self, block: usize, u: usize, list: &[(usize, usize)], chains: &Chains,
        mut later: Option<&mut Vec<(usize, Vec<(usize, usize)>)>>) {
        let tree = self.tree;
        for (v, items) in split_nested(chains, u, list, |v| is_hoisted_inline(tree, v).then(|| z_of(tree, v)), |it| own_decor(tree, block, u, it)) {
            match (v, later.as_deref_mut()) {
                (None, _) => items.iter().for_each(|&(gl, gi)| self.emit_line_item(block, gl, gi)),
                (Some(v), Some(later)) if is_hoisted_inline(tree, v) && z_of(tree, v) >= 0 => later.push((v, items)),
                (Some(v), _) => self.emit_inline_group(block, v, &items, is_hoisted_inline(tree, v), chains),
            }
        }
    }

    /// Paints `u`'s group over `list`, its members in line order. A sliced mask positions over
    /// every fragment of `u` in the block, of which `list` may hold only some (inside an outer
    /// sliced box, one line's), and splits the members by fragment, so a group nested in it meets
    /// each fragment's members apart: each fragment masks its own, or, with boxes reparented into
    /// `u`, one mask of the fragments' slices wraps the whole group, those boxes and `u`'s
    /// backgrounds included. The work is O(`list` and `u`'s fragments over its lines).
    fn emit_inline_group(&mut self, block: usize, u: usize, list: &[(usize, usize)], with_sticky: bool, chains: &Chains) {
        let tree = self.tree;
        let (lo, near) = chains.fragments_over(tree, u, list);
        let frags: Vec<(usize, Rect)> = near.iter().filter(|f| list.binary_search(&(f.0, f.1)).is_ok()).map(|f| (f.0, f.2)).collect();
        let frame = self.outlines.len();
        let mut pushed = 0;
        if with_sticky && crate::effects::sticky_offset(tree, u) != makepad_web_types::Point::ZERO {
            self.ops.push(Op::PushSticky(u));
            pushed += 1;
        }
        let slice_mask = tree.nodes[u].style.box_style.mask().is_some() && chains.fragments(tree, u).len() > 1;
        pushed += self.push_inline_effects(u, !slice_mask, &frags);
        // Boxes reparented into the inline paint in its group (CSS 2.1 Appendix E): z < 0 after
        // its own backgrounds, z >= 0 after its line content, with its nested sticky boxes.
        let (negative, positive) = self.inline_hoisted(u);
        let origins = if slice_mask { chains.origins(tree, u).get(lo..lo + near.len()).unwrap_or(&[]) } else { &[] };
        let whole_mask = slice_mask && self.reparented.contains_key(&u);
        if whole_mask {
            for (k, (f, &origin_box)) in near.iter().zip(origins).enumerate() {
                let clip_box = f.2;
                self.ops.push(if k == 0 { Op::PushInlineMask { node: u, origin_box, clip_box } } else { Op::ExtendInlineMask { node: u, origin_box, clip_box } });
            }
            pushed += 1;
        }
        let mut list = list.to_vec();
        if !negative.is_empty() {
            for &(gl, gi) in list.iter().filter(|&&it| own_decor(tree, block, u, it)) {
                self.emit_line_item(block, gl, gi);
            }
            list.retain(|&it| !own_decor(tree, block, u, it));
            for &c in &negative {
                self.paint_hoisted(u, c, true, &[]);
            }
        }
        let per_fragment = slice_mask && !whole_mask;
        let parts = if slice_mask { assign_members(tree, block, near, &list) } else { vec![list] };
        let mut later = Vec::new();
        for (k, members) in parts.into_iter().enumerate() {
            if members.is_empty() {
                continue;
            }
            if per_fragment {
                self.ops.push(Op::PushInlineMask { node: u, origin_box: origins[k], clip_box: near[k].2 });
            }
            self.emit_members(block, u, &members, chains, (!per_fragment).then_some(&mut later));
            if per_fragment {
                self.ops.push(Op::Pop);
            }
        }
        for x in merge_later(tree, later, &positive) {
            match x {
                Later::Nested(v, items) => self.emit_inline_group(block, v, &items, true, chains),
                Later::Reparented(k) => self.paint_hoisted(u, positive[k], true, &[]),
            }
        }
        self.flush_outlines(frame);
        self.pop(pushed);
    }

    fn paint_hoisted_inline(&mut self, u: usize) {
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
        if !list.is_empty() || self.reparented.contains_key(&u) {
            self.emit_inline_group(block, u, &list, true, &chains);
        }
    }

    fn emit_line_item(&mut self, block: usize, line: usize, item: usize) {
        match &self.tree.nodes[block].lines[line].items[item] {
            LineItem::InlineBox { node, rect } => {
                self.ops.push(Op::InlineDecor { block, line, item });
                self.queue_outline(*node, *rect);
            }
            LineItem::Text(_) => self.ops.push(Op::Text { block, line, item }),
            LineItem::Atomic { node } => {
                // An atomic inline paints as a whole, like a
                // stacking context without z-ordered children.
                if !self.is_hoisted(*node) {
                    self.paint(*node, false, &[]);
                }
            }
        }
    }

    /// Inline content of the box and of its in-flow block descendants:
    /// markers, replaced content, text, inline boxes and atomic inlines.
    fn inline_content(&mut self, i: usize) {
        let tree = self.tree;
        let n = &tree.nodes[i];
        if n.marker.is_some() || n.marker_image.is_some() {
            self.ops.push(Op::Marker(i));
        }
        if !matches!(n.content, PaintContent::Box | PaintContent::Inline) {
            self.ops.push(Op::Content(i));
        }
        let any_inline_fx = n.lines.iter().flat_map(|l| &l.items).any(|it| match it {
            LineItem::InlineBox { node, .. } => {
                has_inline_effects(&tree.nodes[*node].style.box_style) || self.is_hoisted_inline(*node)
            }
            _ => false,
        });
        if !any_inline_fx {
            for (line, l) in n.lines.iter().enumerate() {
                for item in 0..l.items.len() {
                    self.emit_line_item(i, line, item);
                }
            }
        } else {
            // Map each line item to its innermost hoisted inline box (skipped here, painted in
            // Step 8) or outermost effectful one, by inline ancestry, then paint each group
            // atomically.
            let chains = self.effect_chains(i);
            let mut item_group: Vec<Vec<Option<usize>>> = Vec::with_capacity(chains.len());
            let mut group_items: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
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
            let mut emitted_groups = HashMap::<usize, bool>::new();
            for (line, l) in n.lines.iter().enumerate() {
                for item in 0..l.items.len() {
                    match item_group[line][item] {
                        None => self.emit_line_item(i, line, item),
                        Some(u) if self.is_hoisted_inline(u) => {}
                        Some(u) => {
                            if emitted_groups.insert(u, true).is_none() {
                                let list = group_items.get(&u).map(Vec::as_slice).unwrap_or(&[]);
                                self.emit_inline_group(i, u, list, false, &chains);
                            }
                        }
                    }
                }
            }
        }
        if !n.lines.is_empty() {
            return;
        }
        // CSS Flexbox 1 §5.4 / Grid 1 §5.4: in-flow flex/grid items paint atomically as
        // pseudo-stacking contexts (like inline-blocks) in `order`-modified document order.
        if is_flex_or_grid(n.style.box_style.display) {
            let mut items: Vec<usize> = n
                .children
                .iter()
                .copied()
                .filter(|&c| tree.nodes[c].content != PaintContent::Inline && !self.is_hoisted(c))
                .collect();
            items.sort_by_key(|&c| (tree.nodes[c].style.box_style.order, tree.nodes[c].tree_order));
            for c in items {
                self.paint(c, false, &[]);
            }
            return;
        }
        for &c in &n.children {
            if tree.nodes[c].content == PaintContent::Inline || self.is_hoisted(c) || self.is_float(c) {
                continue;
            }
            self.clipped(c, |s| s.inline_content(c));
            self.queue_outline(c, tree.nodes[c].border_box);
        }
    }

    fn push_ancestor_clips(&mut self, root: usize, chain: &[usize]) -> usize {
        let mut pushed = 0;
        for &a in chain.iter().rev() {
            // A CSS 2 `clip` forms no stacking context, yet clips every box inside it.
            if a != root && self.tree.nodes[a].style.box_style.legacy_clip().is_some() {
                self.ops.push(Op::PushClipPath(a));
                pushed += 1;
            }
            pushed += self.push_clip(a);
        }
        pushed
    }

    /// Paints a hoisted box of the stacking context `root`, inside the
    /// clips of the boxes between the two.
    fn paint_hoisted(&mut self, root: usize, c: usize, shared_clip: bool, root_extra_clips: &[usize]) {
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
        // Ancestor clips deferred from `root` apply only to boxes whose containing block chain
        // passes through `root`, not to boxes reparented into `root` from outside those clips.
        if reached_root && !root_extra_clips.is_empty() {
            chain.extend_from_slice(root_extra_clips);
        }
        let real = self.is_context(c);
        // When `c` owns reparented out-of-flow descendants whose containing blocks lie outside
        // `chain`, defer `chain`'s clips inside `c`'s opacity/filter group so those descendants
        // share `c`'s group without inheriting clips they are not contained by.
        if real && self.reparented.contains_key(&c) && !chain.is_empty() {
            self.paint(c, real, &chain);
            return;
        }
        let pushed = self.push_ancestor_clips(root, &chain);
        let lc_clip = self.enclosing_line_clamp_float(c, root, &chain);
        if let Some(lc) = lc_clip {
            self.ops.push(Op::PushLineClampFloatClip(lc));
        }
        if self.is_hoisted_inline(c) {
            self.paint_hoisted_inline(c);
        } else {
            self.paint(c, real, &[]);
        }
        if lc_clip.is_some() {
            self.ops.push(Op::Pop);
        }
        self.pop(pushed);
    }

    /// Paints box `i` and what it holds. With `real` it is a stacking
    /// context and paints its hoisted descendants in z order; without, they
    /// are left to the stacking context above. `extra_clips` are ancestor clips
    /// deferred inside `i`'s group because `i` holds reparented descendants outside them.
    fn paint(&mut self, i: usize, real: bool, extra_clips: &[usize]) {
        let n = &self.tree.nodes[i];
        let bs = &n.style.box_style;
        // `backface-visibility: hidden` on a box turned away, or a singular 3D transform:
        // it and what it contains go unpainted. A plane's facing is the rasterizer's to judge.
        let role = crate::software::transform_3d::role(self.tree, i);
        if (!role.plane && bs.backface_hidden && bs.backface_culled(crate::effects::transform_reference_box(n)))
            || crate::effects::is_singular_3d_transform(n)
        {
            return;
        }
        let frame = self.outlines.len();
        let mut pushed = 0;
        if i != 0 && is_viewport_fixed(self.tree, i) {
            self.ops.push(Op::PushFixed);
            pushed += 1;
        }
        if crate::effects::sticky_offset(self.tree, i) != makepad_web_types::Point::ZERO {
            self.ops.push(Op::PushSticky(i));
            pushed += 1;
        }
        if role.scene_root {
            self.ops.push(Op::PushScene3D);
            pushed += 1;
        }
        if role.plane || crate::effects::node_paint_transform(n).is_some() {
            self.ops.push(Op::PushTransform(i));
            pushed += 1;
        }
        // Outermost to innermost (CSS Masking 1 §7.2, Filter Effects 1 §2, Compositing 1 §3):
        // mix-blend-mode -> opacity -> mask -> clip-path/clip -> filter -> isolation.
        let has_blend = bs.mix_blend_mode != makepad_web_types::BlendMode::Normal;
        let has_opacity = bs.opacity < 1.0;
        let has_mask = bs.mask().is_some();
        let has_clip = crate::software::svg_defs_bridge::has_clip(bs);
        let has_filter = crate::software::svg_defs_bridge::has_filter(bs);
        let own_layer = has_blend || has_opacity || has_mask || has_filter;
        let backdrop_root_isolate = i != 0 && creates_backdrop_root(bs) && self.backdrop_descendant[i] && !own_layer;
        if i != 0 && crate::software::svg_defs_bridge::has_backdrop_filter(bs) && (own_layer || has_clip || backdrop_root_isolate) {
            self.ops.push(Op::PushBackdropHost);
            pushed += 1;
        }
        if has_blend {
            self.ops.push(Op::PushBlend(i));
            pushed += 1;
        }
        if has_opacity {
            self.ops.push(Op::PushOpacity(i));
            pushed += 1;
        }
        if has_mask {
            self.ops.push(Op::PushMask(i));
            pushed += 1;
        }
        if has_clip {
            self.ops.push(Op::PushClipPath(i));
            pushed += 1;
        }
        if has_filter {
            self.ops.push(Op::PushFilter(i));
            pushed += 1;
        }
        let isolate = self.ops.len();
        let mut isolated = false;
        if backdrop_root_isolate {
            self.ops.push(Op::PushIsolate);
            pushed += 1;
            isolated = true;
        }
        let decor_clip = self.push_ancestor_clips(usize::MAX, extra_clips);
        self.ops.push(Op::Decor(i));
        if bs.skips_contents() && n.content != PaintContent::Inline {
            self.queue_outline(i, n.border_box);
            self.flush_outlines(frame);
            self.pop(decor_clip + pushed);
            return;
        }
        self.pop(decor_clip);
        let mut hoisted = Vec::new();
        if real {
            self.collect(i, &mut hoisted);
            if let Some(children) = self.reparented.get(&i) {
                for &c in children {
                    hoisted.push(c);
                    if !self.is_context(c) {
                        self.collect(c, &mut hoisted);
                    }
                }
            }
            hoisted.sort_by_key(|&c| (self.z(c), self.paint_order[c]));
            // A stacking context is an isolated group (Compositing 1 §9.1): a box blending in it
            // sees no further than its content. The root's group is the page, and a context that
            // blends has its own.
            let blends = |c: &usize| self.tree.nodes[*c].style.box_style.mix_blend_mode != makepad_web_types::BlendMode::Normal;
            if i != 0 && !isolated && !has_blend && hoisted.iter().any(blends) {
                self.ops.insert(isolate, Op::PushIsolate);
                pushed += 1;
            }
        }
        // Usually one overflow clip covers every phase. With reparented
        // boxes, the containing-block walk selects the clip for each hoist.
        // Opacity and transforms still enclose the entire stacking context.
        let shared_clip = (!real || !self.reparented.contains_key(&i)) && extra_clips.is_empty();
        let shared = if shared_clip { self.push_clip(i) } else { 0 };
        let split = hoisted.iter().position(|&c| self.z(c) >= 0).unwrap_or(hoisted.len());
        for &c in &hoisted[..split] {
            self.paint_hoisted(i, c, shared_clip, extra_clips);
        }
        let flow_extra = if shared_clip { 0 } else { self.push_ancestor_clips(usize::MAX, extra_clips) };
        let flow_clip = if shared_clip { 0 } else { self.push_clip(i) };
        self.block_decor(i);
        self.floats(i);
        self.inline_content(i);
        if flow_clip > 0 || flow_extra > 0 { self.flush_outlines(frame); }
        self.pop(flow_clip + flow_extra);
        for &c in &hoisted[split..] {
            self.paint_hoisted(i, c, shared_clip, extra_clips);
        }
        self.flush_outlines(frame);
        self.pop(shared);
        let outline_extra = self.push_ancestor_clips(usize::MAX, extra_clips);
        self.queue_outline(i, self.tree.nodes[i].border_box);
        self.flush_outlines(frame);
        self.pop(outline_extra);
        self.pop(pushed);
    }
}

/// The whole tree in paint order, back to front.
pub(crate) fn build_ops(tree: &PaintableTree) -> Vec<Op> {
    let mut reparented = HashMap::<usize, Vec<usize>>::new();
    let mut backdrop_descendant = vec![false; tree.nodes.len()];
    let paint_order = compute_paint_order(tree);
    for (i, n) in tree.nodes.iter().enumerate() {
        if let Some(sc) = n.stacking_parent {
            reparented.entry(sc).or_default().push(i);
        }
    }
    // Nodes are stored in pre-order (children follow parents), so walking in reverse marks
    // every ancestor of a `backdrop-filter` box in a single linear pass.
    for i in (0..tree.nodes.len()).rev() {
        let has = backdrop_descendant[i] || crate::software::svg_defs_bridge::has_backdrop_filter(&tree.nodes[i].style.box_style);
        if !has {
            continue;
        }
        if let Some(p) = tree.nodes[i].parent {
            backdrop_descendant[p] = true;
        }
        if let Some(sc) = tree.nodes[i].stacking_parent {
            backdrop_descendant[sc] = true;
        }
    }
    let mut b = Builder { tree, reparented, backdrop_descendant, paint_order, ops: Vec::new(), outlines: Vec::new() };
    if tree.nodes.is_empty() {
        return b.ops;
    }
    b.ops.push(Op::PushRootScroll);
    b.paint(0, true, &[]);
    b.ops.push(Op::Pop);
    b.ops
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BoxStyle, ComputedStyle, LengthOrAuto, Overflow, Position};
    use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn reparented_subtree_uses_stacking_opacity_and_containing_block_clips() {
        let element = |id, style, children| {
            LayoutInputNode::element(id, "div", ComputedStyle { box_style: style, ..Default::default() }, children)
        };
        let block = BoxStyle { display: Display::Block, height: LengthOrAuto::px(10.0), ..Default::default() };
        let negative = element(4, BoxStyle { position: Position::Absolute, z_index: Some(-1), ..block.clone() }, vec![]);
        let outside = element(3, BoxStyle { position: Position::Absolute, ..block.clone() }, vec![negative]);
        let inside = element(5, BoxStyle { position: Position::Relative, ..block.clone() }, vec![]);
        let sc = element(2, BoxStyle { opacity: 0.999, overflow_x: Overflow::Hidden, ..block.clone() }, vec![outside, inside]);
        let root = element(1, BoxStyle { position: Position::Relative, ..block }, vec![sc]);
        let tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let index = |id| tree.index_of(LayoutNodeId(id)).unwrap();
        let sc = index(2);
        let mut scopes = Vec::new();
        let mut boxes = Vec::new();
        for op in build_ops(&tree) {
            match op {
                Op::Decor(i) => boxes.push((i, scopes.contains(&Op::PushOpacity(sc)), scopes.contains(&Op::PushClip(sc)))),
                Op::Pop => { scopes.pop().unwrap(); }
                Op::PushRootScroll | Op::PushClip(_) | Op::PushOpacity(_) | Op::PushScroll(_)
                | Op::PushFixed | Op::PushSticky(_) | Op::PushTransform(_) => scopes.push(op),
                _ => {}
            }
        }
        assert_eq!(boxes, [
            (index(1), false, false), (sc, true, false), (index(4), true, false),
            (index(3), true, false), (index(5), true, true),
        ], "paint each box once, with negative z above its context's background and only the in-flow child clipped");
        assert!(scopes.is_empty());
    }

    #[test]
    fn backface_hidden_culls_flipped_boxes() {
        use makepad_web_css::TransformOp;
        let turned = |id, deg: f32, backface_hidden, children| {
            let transform = vec![TransformOp::RotateAxis { axis: [0.0, 1.0, 0.0], angle: deg.to_radians() }];
            let bs = BoxStyle { display: Display::Block, height: LengthOrAuto::px(10.0), transform, backface_hidden, ..Default::default() };
            LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
        };
        let inner = LayoutInputNode::element(3, "div", ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() }, vec![]);
        let children = vec![turned(2, 180.0, true, vec![inner]), turned(4, 180.0, false, vec![]), turned(5, 60.0, true, vec![])];
        let root = LayoutInputNode::element(1, "div", ComputedStyle { box_style: BoxStyle { display: Display::Block, ..Default::default() }, ..Default::default() }, children);
        let tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let painted: Vec<u32> = build_ops(&tree).into_iter().filter_map(|op| match op {
            Op::Decor(i) => tree.nodes[i].id.map(|id| id.0),
            _ => None,
        }).collect();
        assert_eq!(painted, [1, 4, 5], "a hidden back face takes its subtree; a visible one and a front face paint");
        assert!(tree.nodes[tree.index_of(LayoutNodeId(5)).unwrap()].border_box.height == 10.0, "a culled sibling keeps its place in layout");
        let hit = |y| crate::hit_test::hit_test(&tree, makepad_web_types::Point::new(50.0, y)).map(|hit| hit.node.0);
        assert_eq!([hit(5.0), hit(15.0)], [Some(1), Some(4)], "the pointer passes through a culled back face and stops on a visible one");
    }

    #[test]
    fn flex_items_paint_atomically_in_order_and_static_z_index_is_ignored() {
        let el = |id, style, children| {
            LayoutInputNode::element(id, "div", ComputedStyle { box_style: style, ..Default::default() }, children)
        };
        let item = |order| BoxStyle { display: Display::Block, width: LengthOrAuto::px(20.0), height: LengthOrAuto::px(10.0), order, ..Default::default() };
        let a = el(2, item(2), vec![LayoutInputNode::text(3, "a")]);
        let b = el(4, item(1), vec![LayoutInputNode::text(5, "b")]);
        let flex = el(1, BoxStyle { display: Display::Flex, width: LengthOrAuto::px(60.0), ..Default::default() }, vec![a, b]);
        let tree = compute_layout(&flex, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let seq: Vec<u32> = build_ops(&tree).into_iter().filter_map(|op| match op {
            Op::Decor(i) => tree.nodes[i].id.map(|id| id.0),
            Op::Text { block, .. } => tree.nodes[block].id.map(|id| id.0 * 10),
            _ => None,
        }).collect();
        // Item b (order 1) paints decor+text atomically before item a (order 2).
        assert_eq!(seq, [1, 4, 40, 2, 20]);

        // Static box with opacity < 1 creates a stacking context at z = 0, ignoring z-index: -1.
        let s1 = el(2, BoxStyle { display: Display::Block, opacity: 0.5, z_index: Some(-1), height: LengthOrAuto::px(10.0), ..Default::default() }, vec![]);
        let s2 = el(3, BoxStyle { display: Display::Block, position: Position::Relative, z_index: Some(-1), height: LengthOrAuto::px(10.0), ..Default::default() }, vec![]);
        let root = el(1, BoxStyle { display: Display::Block, ..Default::default() }, vec![s1, s2]);
        let tree2 = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
        let painted: Vec<u32> = build_ops(&tree2).into_iter().filter_map(|op| match op {
            Op::Decor(i) => tree2.nodes[i].id.map(|id| id.0),
            _ => None,
        }).collect();
        assert_eq!(painted, [1, 3, 2], "positioned z:-1 paints below static opacity box with ignored z:-1");
    }
}
