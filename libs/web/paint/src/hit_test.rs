#![forbid(unsafe_code)]
//! Hit testing: the paint-order list walked with the point, so the hit is
//! the last thing painted under it.

use crate::effects::{node_paint_transform, sticky_offset, transform_reference_box};
use crate::border_shape::Shaped;
use crate::painter::{effective_scroll_offset, line_clamp_float_clip, overflow_clip};
use crate::spatial::{node_clips_overflow, PaintIndex, StackingEntry, FLAG_FIXED_SUBTREE, FLAG_FLOAT_SUBTREE, FLAG_STICKY};
use crate::inline_tree::{assign_members, group_of, merge_later, own_decor, split_nested, Ancestry, Chains, Later};
use crate::stacking::{
    build_ops, has_inline_effects, is_context, is_flex_or_grid, is_float, is_hoisted,
    is_hoisted_inline, is_viewport_fixed, line_clamp_float_owner, unclipped_legend, z_of, Op,
};
use makepad_web_css::{ComputedStyle, Cursor, PointerEvents, Visibility};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{CursorKind, DisplayItem, Point, Rect};
use makepad_web_css::FastMap;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HitResult {
    /// The innermost element under the point.
    pub node: LayoutNodeId,
    /// The text node, when the point is on text.
    pub text_node: Option<LayoutNodeId>,
    /// The point in document coordinates: all scrolling above the hit undone.
    pub point: Point,
    /// The point relative to the top-left of `node`'s border box.
    pub local: Point,
    pub cursor: CursorKind,
}

fn hittable(style: &ComputedStyle) -> bool {
    style.inherited.pointer_events != PointerEvents::None && style.inherited.visibility == Visibility::Visible
}

/// CSS Backgrounds 3 §5.3: outside the border edge's corner curve, a box takes no pointer events.
/// A `border-shape` replaces the corners: the box is hit inside its outer edge.
fn border_box_hit(n: &PaintNode, p: Point) -> bool {
    if let Some(shape) = Shaped::of(&n.style, n.border_box, n.content_rect()) {
        return shape.contains(p);
    }
    corner_hit(&n.style, n.border_box, p)
}

// Inline decoration pieces have their own physical border rect and corner
// styles. Only the exposed edges of a sliced box retain their curves.
fn corner_hit(style: &ComputedStyle, rect: Rect, p: Point) -> bool {
    if !rect.contains(p) { return false; }
    if let Some(shape) = crate::corner_shape::Shaped::of(style, rect) {
        return shape.contains(rect, p);
    }
    let r = crate::background::radii(style, rect);
    (r.tl <= 0.0 && r.tr <= 0.0 && r.br <= 0.0 && r.bl <= 0.0)
        || crate::rounded_rect_sdf(p, rect, r) <= 0.0
}

fn inside_overflow_clip(n: &PaintNode, p: Point) -> bool {
    let (rect, radii) = overflow_clip(n);
    // As painted: a `border-shape` clips both axes to its inner edge.
    if rect.width < 1.0e6 && rect.height < 1.0e6 {
        if let Some(shape) = Shaped::of(&n.style, n.border_box, n.content_rect()) {
            return shape.inner_contains(p);
        }
        if let Some(shape) = crate::corner_shape::Shaped::of(&n.style, n.border_box) {
            return shape.contains(rect, p);
        }
    }
    rect.contains(p) && crate::rounded_rect_sdf(p, rect, radii) <= 0.0
}

/// True when a hit at `depth` paints over one at `old`: always, unless both are planes of the
/// same 3D rendering context and the new one is farther.
fn nearer(depth: Option<(usize, f64)>, old: Option<(usize, f64)>) -> bool {
    match (depth, old) {
        (Some((a, z)), Some((b, old_z))) if a == b => z >= old_z - 1e-9,
        _ => true,
    }
}

/// Finds what is under `point`, given in viewport coordinates.
///
/// Honours paint order (z-index and stacking contexts), overflow clips,
/// scroll offsets, rounded overflow corners, `pointer-events: none` and `visibility`.
///
/// Cost: one walk of the tree per call.
pub fn hit_test(tree: &PaintableTree, point: Point) -> Option<HitResult> {
    hit_test_walk(tree, point, None)
}

/// Elements a hit test passes over, as if they had `pointer-events: none`.
type Exclude<'a> = Option<&'a mut dyn FnMut(LayoutNodeId) -> bool>;

/// The element a box stands for and that element's box: an anonymous box stands for the
/// element that holds it.
fn element_of(tree: &PaintableTree, mut index: usize) -> Option<(usize, LayoutNodeId)> {
    loop {
        let n = &tree.nodes[index];
        match (n.id, n.parent) {
            (Some(id), _) => return Some((index, id)),
            (None, Some(parent)) => index = parent,
            (None, None) => return None,
        }
    }
}

fn hit_test_walk(tree: &PaintableTree, point: Point, mut exclude: Exclude<'_>) -> Option<HitResult> {
    if !(0.0..tree.viewport.width).contains(&point.x) || !(0.0..tree.viewport.height).contains(&point.y) {
        return None;
    }
    let mut kept = |i: usize| match exclude.as_mut() {
        Some(exclude) => !element_of(tree, i).is_some_and(|(_, id)| exclude(id)),
        None => true,
    };
    // The point in the coordinates of what is being painted, and whether
    // it is inside every open clip.
    let (mut p, mut inside) = (point, true);
    // In a 3D rendering context: its number and the point in its space, and the depth of the
    // plane being painted. A hit on a plane replaces one from the same context only from nearer.
    let (mut depth, mut scene): (Option<(usize, f64)>, Option<(usize, Point)>) = (None, None);
    let (mut scenes, mut hit_depth) = (0, None);
    let mut saved: Vec<(Point, bool, Option<(usize, f64)>, Option<(usize, Point)>)> = Vec::new();
    // Box index, text node, point.
    let mut hit: Option<(usize, Option<LayoutNodeId>, Point)> = None;
    for op in build_ops(tree) {
        match op {
            Op::PushRootScroll => {
                saved.push((p, inside, depth, scene));
                p = Point::new(p.x + tree.viewport_scroll.x, p.y + tree.viewport_scroll.y);
            }
            Op::PushFixed => {
                saved.push((p, inside, depth, scene));
                p = Point::new(p.x - tree.viewport_scroll.x, p.y - tree.viewport_scroll.y);
            }
            Op::PushSticky(i) => {
                saved.push((p, inside, depth, scene));
                let s = crate::effects::sticky_offset(tree, i);
                p = Point::new(p.x - s.x, p.y - s.y);
            }
            Op::PushScene3D => {
                saved.push((p, inside, depth, scene));
                scenes += 1;
                scene = Some((scenes, p));
            }
            Op::PushTransform(i) if crate::software::transform_3d::role(tree, i).plane => {
                saved.push((p, inside, depth, scene));
                match scene.and_then(|(id, at)| Some((id, crate::software::transform_3d::hit_plane(tree, i, at)?))) {
                    Some((id, (local, z))) => (p, depth) = (local, Some((id, z))),
                    None => inside = false,
                }
            }
            Op::PushTransform(i) => {
                saved.push((p, inside, depth, scene));
                match crate::effects::node_paint_transform(&tree.nodes[i]).and_then(makepad_web_css::invert_affine) {
                    Some(m) => p = makepad_web_css::map_point(m, p),
                    None => inside = false,
                }
            }
            Op::PushClip(i) => {
                saved.push((p, inside, depth, scene));
                inside &= inside_overflow_clip(&tree.nodes[i], p);
            }
            Op::PushLineClampFloatClip(i) => {
                saved.push((p, inside, depth, scene));
                let rect = crate::painter::line_clamp_float_clip(&tree.nodes[i]);
                inside &= rect.contains(p);
            }
            Op::PushScroll(i) => {
                saved.push((p, inside, depth, scene));
                let s = crate::painter::effective_scroll_offset(&tree.nodes[i]);
                p = Point::new(p.x + s.x, p.y + s.y);
            }
            Op::PushClipPath(i) => {
                saved.push((p, inside, depth, scene));
                if inside {
                    let n = &tree.nodes[i];
                    inside = match crate::software::svg_defs_bridge::clip_item(tree, i, n.border_box) {
                        Some(DisplayItem::PushClip { rect, radii }) =>
                            rect.contains(p) && crate::rounded_rect_sdf(p, rect, radii) <= 0.0,
                        Some(DisplayItem::PushClipShape(shape)) => crate::effects::shape_contains(&shape, p),
                        // An SVG `<clipPath>`, or a shape that does not parse: the box is hit as it is.
                        _ => true,
                    };
                }
            }
            Op::PushInlineClipPath { node, rect } => {
                saved.push((p, inside, depth, scene));
                if inside {
                    inside = match crate::software::svg_defs_bridge::clip_item(tree, node, rect) {
                        Some(DisplayItem::PushClip { rect, radii }) =>
                            rect.contains(p) && crate::rounded_rect_sdf(p, rect, radii) <= 0.0,
                        Some(DisplayItem::PushClipShape(shape)) => crate::effects::shape_contains(&shape, p),
                        _ => true,
                    };
                }
            }
            Op::PushOpacity(_) | Op::PushFilter(_) | Op::PushInlineFilter { .. } | Op::PushMask(_) | Op::PushInlineMask { .. } | Op::PushBlend(_) | Op::PushIsolate | Op::PushBackdropHost => saved.push((p, inside, depth, scene)),
            Op::Pop => {
                if let Some(state) = saved.pop() {
                    (p, inside, depth, scene) = state;
                }
            }
            Op::Decor(i) | Op::Content(i) => {
                let n = &tree.nodes[i];
                if inside && hittable(&n.style) && border_box_hit(n, p) {
                    if nearer(depth, hit_depth) && kept(i) {
                        hit = Some((i, None, p));
                        hit_depth = depth;
                    }
                }
            }
            Op::InlineDecor { block, line, item } => {
                if let LineItem::InlineBox { node, rect } = &tree.nodes[block].lines[line].items[item] {
                    let style = &tree.nodes[*node].style;
                    if inside && hittable(style) && corner_hit(style, *rect, p) && nearer(depth, hit_depth) && kept(*node) {
                        hit = Some((*node, None, p));
                        hit_depth = depth;
                    }
                }
            }
            Op::Text { block, line, item } => {
                if let LineItem::Text(t) = &tree.nodes[block].lines[line].items[item] {
                    if inside && hittable(&tree.nodes[t.owner].style) && t.rect.contains(p) {
                        if nearer(depth, hit_depth) && kept(t.owner) {
                        hit = Some((t.owner, t.node, p));
                        hit_depth = depth;
                    }
                    }
                }
            }
            Op::Marker(i) => {
                let n = &tree.nodes[i];
                if inside && hittable(&n.style) && n.marker_rect().is_some_and(|r| r.contains(p)) && nearer(depth, hit_depth) && kept(i) {
                    hit = Some((i, None, p));
                    hit_depth = depth;
                }
            }
            Op::Scrollbars(_) | Op::Outline { .. } | Op::TableEdges(_) | Op::ExtendInlineMask { .. } => {}
        }
    }
    let (index, text_node, at) = hit?;
    let (index, node) = element_of(tree, index)?;
    let n = &tree.nodes[index];
    let cursor = match n.style.inherited.cursor {
        Cursor::Auto if text_node.is_some() => CursorKind::Text,
        Cursor::Auto | Cursor::Default => CursorKind::Default,
        Cursor::Pointer => CursorKind::Pointer,
        Cursor::Text => CursorKind::Text,
        Cursor::Move => CursorKind::Move,
        Cursor::Crosshair => CursorKind::Crosshair,
        Cursor::NotAllowed => CursorKind::NotAllowed,
    };
    Some(HitResult {
        node,
        text_node,
        point: at,
        local: Point::new(at.x - n.border_box.x, at.y - n.border_box.y),
        cursor,
    })
}

struct HitWalker<'a> {
    tree: &'a PaintableTree,
    index: &'a PaintIndex,
    hit: Option<(usize, Option<LayoutNodeId>, Point)>,
    scene: Option<(usize, Point)>,
    depth: Option<(usize, f64)>,
    hit_depth: Option<(usize, f64)>,
    exclude: Exclude<'a>,
}

impl<'a> HitWalker<'a> {
    fn excluded(&mut self, i: usize) -> bool {
        let tree = self.tree;
        self.exclude.as_mut().is_some_and(|exclude| element_of(tree, i).is_some_and(|(_, id)| exclude(id)))
    }

    fn record(&mut self, i: usize, text: Option<LayoutNodeId>, p: Point) {
        if nearer(self.depth, self.hit_depth) && !self.excluded(i) {
            self.hit = Some((i, text, p));
            self.hit_depth = self.depth;
        }
    }

    #[inline]
    fn may_hit_node(&self, i: usize, p: Point) -> bool {
        (self.index.flags[i] & FLAG_FIXED_SUBTREE) != 0 || self.index.subtree_bounds[i].contains_point(p)
    }

    fn clip_pass(&self, i: usize, p: Point) -> Option<Point> {
        let n = &self.tree.nodes[i];
        if !node_clips_overflow(i, n) {
            return Some(p);
        }
        if !inside_overflow_clip(n, p) {
            return None;
        }
        let max = n.max_scroll();
        let scroll = effective_scroll_offset(n);
        if n.style.box_style.is_scroll_container()
            && (max.x > 0.0 || max.y > 0.0 || scroll.x != 0.0 || scroll.y != 0.0)
        {
            Some(Point::new(p.x + scroll.x, p.y + scroll.y))
        } else {
            Some(p)
        }
    }

    fn clip_path_contains(&self, i: usize, rect: Rect, p: Point) -> bool {
        match crate::software::svg_defs_bridge::clip_item(self.tree, i, rect) {
            Some(DisplayItem::PushClip { rect, radii }) => {
                rect.contains(p) && crate::rounded_rect_sdf(p, rect, radii) <= 0.0
            }
            Some(DisplayItem::PushClipShape(shape)) => crate::effects::shape_contains(&shape, p),
            _ => true,
        }
    }

    fn apply_ancestor_clips(&self, root: usize, chain: &[usize], mut p: Point) -> Option<Point> {
        for &a in chain.iter().rev() {
            if a != root && self.tree.nodes[a].style.box_style.legacy_clip().is_some() {
                if !self.clip_path_contains(a, self.tree.nodes[a].border_box, p) {
                    return None;
                }
            }
            p = self.clip_pass(a, p)?;
        }
        Some(p)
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

    fn visit_children(&mut self, i: usize, p: Point, mut f: impl FnMut(&mut Self, usize)) {
        let children = &self.tree.nodes[i].children;
        if let Some(bvh) = self.index.child_bvh.get(&i) {
            bvh.visit_y(p.y, p.y, |k| f(self, children[k]));
        } else {
            for &c in children {
                f(self, c);
            }
        }
    }

    fn block_decor(&mut self, i: usize, p: Point) {
        let n = &self.tree.nodes[i];
        if !n.lines.is_empty() || is_flex_or_grid(n.style.box_style.display) {
            return;
        }
        let legend = unclipped_legend(self.tree, i);
        self.visit_children(i, p, |s, c| {
            if s.tree.nodes[c].content == PaintContent::Inline
                || is_hoisted(s.tree, c)
                || is_float(s.tree, c)
                || legend == Some(c)
                || !s.may_hit_node(c, p)
            {
                return;
            }
            let cn = &s.tree.nodes[c];
            if hittable(&cn.style) && border_box_hit(cn, p) {
                s.record(c, None, p);
            }
            if let Some(legend) = unclipped_legend(s.tree, c) {
                s.paint(legend, false, &[], p);
            }
            if let Some(cp) = s.clip_pass(c, p) {
                s.block_decor(c, cp);
            }
        });
    }

    fn floats(&mut self, i: usize, p: Point) {
        if (self.index.flags[i] & FLAG_FLOAT_SUBTREE) == 0
            || is_flex_or_grid(self.tree.nodes[i].style.box_style.display)
        {
            return;
        }
        let has_lines = !self.tree.nodes[i].lines.is_empty();
        let legend = unclipped_legend(self.tree, i);
        self.visit_children(i, p, |s, c| {
            if is_hoisted(s.tree, c) || legend == Some(c) || !s.may_hit_node(c, p) {
                return;
            }
            if is_float(s.tree, c) {
                if let Some(lc) = line_clamp_float_owner(s.tree, c) {
                    if !line_clamp_float_clip(&s.tree.nodes[lc]).contains(p) {
                        return;
                    }
                }
                s.paint(c, false, &[], p);
            } else if !has_lines {
                if let Some(cp) = s.clip_pass(c, p) {
                    s.floats(c, cp);
                }
            }
        });
    }

    fn hit_line_item(&mut self, block: usize, line: usize, item: usize, p: Point) {
        match &self.tree.nodes[block].lines[line].items[item] {
            LineItem::InlineBox { node, rect } => {
                let style = &self.tree.nodes[*node].style;
                if hittable(style) && corner_hit(style, *rect, p) {
                    self.record(*node, None, p);
                }
            }
            LineItem::Text(t) => {
                if hittable(&self.tree.nodes[t.owner].style) && t.rect.contains(p) {
                    self.record(t.owner, t.node, p);
                }
            }
            LineItem::Atomic { node } => {
                if !is_hoisted(self.tree, *node) && self.may_hit_node(*node, p) {
                    self.paint(*node, false, &[], p);
                }
            }
        }
    }

    /// The effect chains (outermost first) of `block`'s line items, as paint groups them.
    fn effect_chains(&self, block: usize) -> Chains {
        let tree = self.tree;
        let keep = |u: usize| has_inline_effects(&tree.nodes[u].style.box_style) || is_hoisted_inline(tree, u);
        Ancestry::new(tree, block).chains(&keep)
    }

    /// Hits `list`, members of `u`'s group, in paint order: each nested group through its own
    /// sticky offset and clip, as paint nests it; one at or above zero goes to `later`, when
    /// given, to be hit in one z order with the boxes reparented into `u`.
    fn hit_members(&mut self, block: usize, u: usize, list: &[(usize, usize)], chains: &Chains, p: Point,
                   mut later: Option<&mut Vec<(usize, Vec<(usize, usize)>)>>) {
        let tree = self.tree;
        for (v, items) in split_nested(chains, u, list, |v| is_hoisted_inline(tree, v).then(|| z_of(tree, v)), |it| own_decor(tree, block, u, it)) {
            match (v, later.as_deref_mut()) {
                (None, _) => items.iter().for_each(|&(gl, gi)| self.hit_line_item(block, gl, gi, p)),
                (Some(v), Some(later)) if is_hoisted_inline(tree, v) && z_of(tree, v) >= 0 => later.push((v, items)),
                (Some(v), _) => self.hit_inline_group(block, v, &items, is_hoisted_inline(tree, v), chains, p),
            }
        }
    }

    /// Hits `u`'s group as paint draws it: inside `u`'s clip, its own decoration, the boxes
    /// reparented into it below zero, its members, then those at or above zero in one z order
    /// with its nested sticky boxes. Where paint splits a sliced mask's members by fragment, they
    /// are hit apart too, so a group nested in it meets each fragment's own members and its clip
    /// on that fragment.
    fn hit_inline_group(&mut self, block: usize, u: usize, list: &[(usize, usize)], with_sticky: bool, chains: &Chains, mut p: Point) {
        if with_sticky {
            let s = sticky_offset(self.tree, u);
            p = Point::new(p.x - s.x, p.y - s.y);
        }
        let tree = self.tree;
        let n = &tree.nodes[block];
        if crate::software::svg_defs_bridge::has_clip(&tree.nodes[u].style.box_style) {
            let rect = list.iter().find(|&&it| own_decor(tree, block, u, it)).and_then(|&(gl, gi)| match n.lines[gl].items[gi] {
                LineItem::InlineBox { rect, .. } => Some(rect),
                _ => None,
            }).unwrap_or(tree.nodes[u].border_box);
            if !self.clip_path_contains(u, rect, p) {
                return;
            }
        }
        let entry = self.index.stacking.get(&u);
        let mut list = list.to_vec();
        if let Some(entry) = entry.filter(|e| e.split > 0) {
            for &(gl, gi) in list.iter().filter(|&&it| own_decor(tree, block, u, it)) {
                self.hit_line_item(block, gl, gi, p);
            }
            list.retain(|&it| !own_decor(tree, block, u, it));
            self.visit_hoisted_slice(u, entry, true, true, &[], p);
        }
        let slice_mask = tree.nodes[u].style.box_style.mask().is_some() && chains.fragments(tree, u).len() > 1;
        let per_fragment = slice_mask && !self.index.reparented.contains_key(&u);
        let parts = if slice_mask { assign_members(tree, block, chains.fragments_over(tree, u, &list).1, &list) } else { vec![list] };
        let mut later = Vec::new();
        for members in parts.into_iter().filter(|m| !m.is_empty()) {
            self.hit_members(block, u, &members, chains, p, (!per_fragment).then_some(&mut later));
        }
        let positive = entry.map_or(&[][..], |e| &e.hoisted[e.split..]);
        if later.is_empty() {
            if let Some(entry) = entry {
                self.visit_hoisted_slice(u, entry, false, true, &[], p);
            }
        } else {
            for x in merge_later(tree, later, positive) {
                match x {
                    Later::Nested(v, items) => self.hit_inline_group(block, v, &items, true, chains, p),
                    Later::Reparented(k) => {
                        let e = entry.expect("reparented");
                        if e.hoisted_bounds[e.split + k].contains_point(p) {
                            self.paint_hoisted(u, positive[k], true, &[], p);
                        }
                    }
                }
            }
        }
    }

    fn hit_hoisted_inline(&mut self, u: usize, p: Point) {
        let Some(block) = self.tree.nodes[u].parent else { return };
        let chains = self.effect_chains(block);
        let tree = self.tree;
        let mut list = Vec::new();
        for (line, l) in chains.iter().enumerate() {
            for (item, c) in l.iter().enumerate() {
                if group_of(tree, c) == Some(u) {
                    list.push((line, item));
                }
            }
        }
        if !list.is_empty() || self.index.reparented.contains_key(&u) {
            self.hit_inline_group(block, u, &list, true, &chains, p);
        }
    }

    fn inline_content(&mut self, i: usize, p: Point) {
        let n = &self.tree.nodes[i];
        if n.marker_rect().is_some_and(|r| r.contains(p)) && hittable(&n.style) {
            self.record(i, None, p);
        }
        if !matches!(n.content, PaintContent::Box | PaintContent::Inline) {
            if hittable(&n.style) && border_box_hit(n, p) {
                self.record(i, None, p);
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
                    bvh.visit_y(p.y, p.y, |line| {
                        let count = self.tree.nodes[i].lines[line].items.len();
                        for item in 0..count {
                            self.hit_line_item(i, line, item, p);
                        }
                    });
                } else {
                    for line in 0..n.lines.len() {
                        let count = self.tree.nodes[i].lines[line].items.len();
                        for item in 0..count {
                            self.hit_line_item(i, line, item, p);
                        }
                    }
                }
            } else {
                // Each line item's group by inline ancestry, as paint groups it.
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
                            None => self.hit_line_item(i, line, item, p),
                            Some(u) if is_hoisted_inline(self.tree, u) => {}
                            Some(u) => {
                                if emitted.insert(u, true).is_none() {
                                    let list = group_items.get(&u).map(Vec::as_slice).unwrap_or(&[]);
                                    self.hit_inline_group(i, u, list, false, &chains, p);
                                }
                            }
                        }
                    }
                }
            }
            return;
        }
        let legend = unclipped_legend(self.tree, i);
        if is_flex_or_grid(n.style.box_style.display) {
            if let Some(ordered) = self.index.flex_order.get(&i) {
                for &c in ordered {
                    if legend != Some(c) && self.may_hit_node(c, p) {
                        self.paint(c, false, &[], p);
                    }
                }
            } else {
                self.visit_children(i, p, |s, c| {
                    if s.tree.nodes[c].content != PaintContent::Inline
                        && !is_hoisted(s.tree, c)
                        && legend != Some(c)
                        && s.may_hit_node(c, p)
                    {
                        s.paint(c, false, &[], p);
                    }
                });
            }
            return;
        }
        self.visit_children(i, p, |s, c| {
            if s.tree.nodes[c].content == PaintContent::Inline
                || is_hoisted(s.tree, c)
                || is_float(s.tree, c)
                || legend == Some(c)
                || !s.may_hit_node(c, p)
            {
                return;
            }
            if let Some(cp) = s.clip_pass(c, p) {
                s.inline_content(c, cp);
            }
        });
    }

    fn paint_hoisted(&mut self, root: usize, c: usize, shared_clip: bool, root_extra_clips: &[usize], p: Point) {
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
            if self.tree.nodes[child].stacking_parent() == Some(root) {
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
            self.paint(c, real, &chain, p);
            return;
        }
        let Some(cp) = self.apply_ancestor_clips(root, &chain, p) else { return };
        if let Some(lc) = self.enclosing_line_clamp_float(c, root, &chain) {
            if !line_clamp_float_clip(&self.tree.nodes[lc]).contains(cp) {
                return;
            }
        }
        if is_hoisted_inline(self.tree, c) {
            self.hit_hoisted_inline(c, cp);
        } else if (self.scene.is_some() && self.index.plane_role(c).plane) || self.may_hit_node(c, cp) {
            self.paint(c, real, &[], cp);
        }
    }

    fn visit_hoisted_slice(
        &mut self,
        root: usize,
        entry: &StackingEntry,
        neg: bool,
        shared_clip: bool,
        extra_clips: &[usize],
        p: Point,
    ) {
        let (range, bvh) = if neg {
            (0..entry.split, entry.neg_bvh.as_ref())
        } else {
            (entry.split..entry.hoisted.len(), entry.pos_bvh.as_ref())
        };
        if range.is_empty() {
            return;
        }
        // A shared scene mixes flat bounds in the parent's plane with
        // projected bounds in scene space. Its planes must compete by depth.
        if self.scene.is_some() {
            for idx in range {
                self.paint_hoisted(root, entry.hoisted[idx], shared_clip, extra_clips, p);
            }
        } else if let Some(bvh) = bvh {
            bvh.visit_y(p.y, p.y, |local| {
                let idx = range.start + local;
                if entry.hoisted_bounds[idx].contains_point(p) {
                    self.paint_hoisted(root, entry.hoisted[idx], shared_clip, extra_clips, p);
                }
            });
        } else {
            for idx in range {
                if entry.hoisted_bounds[idx].contains_point(p) {
                    self.paint_hoisted(root, entry.hoisted[idx], shared_clip, extra_clips, p);
                }
            }
        }
    }

    fn paint(&mut self, i: usize, real: bool, extra_clips: &[usize], mut p: Point) {
        let n = &self.tree.nodes[i];
        let bs = &n.style.box_style;
        let role = self.index.plane_role(i);
        let anchored = crate::anchor_scroll::is_anchored(n);
        if (!role.plane && bs.fx.backface_hidden && bs.backface_culled(transform_reference_box(n)))
            || crate::effects::is_singular_3d_transform(n)
            || (anchored && crate::anchor_scroll::hidden(self.tree, i))
        {
            return;
        }
        if i != 0 && is_viewport_fixed(self.tree, i) {
            p = Point::new(p.x - self.tree.viewport_scroll.x, p.y - self.tree.viewport_scroll.y);
        }
        if (self.index.flags[i] & FLAG_STICKY) != 0 || anchored {
            let s = sticky_offset(self.tree, i);
            p = Point::new(p.x - s.x, p.y - s.y);
        }
        if role.plane {
            let (id, at) = if role.scene_root { (i, p) } else {
                let Some(scene) = self.scene else { return };
                scene
            };
            let Some((local, z)) = crate::software::transform_3d::hit_plane(self.tree, i, at) else { return };
            let scene = self.scene.replace((id, at));
            let depth = self.depth.replace((id, z));
            self.paint_contents(i, real, extra_clips, local);
            (self.scene, self.depth) = (scene, depth);
            return;
        }
        if let Some(m) = node_paint_transform(n) {
            match makepad_web_css::invert_affine(m) {
                Some(inv) => p = makepad_web_css::map_point(inv, p),
                None => return,
            }
        }
        self.paint_contents(i, real, extra_clips, p);
    }

    fn paint_contents(&mut self, i: usize, real: bool, extra_clips: &[usize], p: Point) {
        let n = &self.tree.nodes[i];
        if crate::software::svg_defs_bridge::has_clip(&n.style.box_style) {
            if !self.clip_path_contains(i, n.border_box, p) {
                return;
            }
        }
        if let Some(dp) = self.apply_ancestor_clips(usize::MAX, extra_clips, p) {
            if hittable(&n.style) && border_box_hit(n, dp) {
                self.record(i, None, dp);
            }
        }
        // Containment 2 §4: skipped contents do not respond to hit-testing.
        if crate::skips_node_contents(n) {
            return;
        }
        if let Some(legend) = unclipped_legend(self.tree, i) {
            self.paint(legend, false, &[], p);
        }
        let shared_clip = (!real || !self.index.reparented.contains_key(&i)) && extra_clips.is_empty();
        let p_in = if shared_clip {
            match self.clip_pass(i, p) {
                Some(cp) => cp,
                None => return,
            }
        } else {
            p
        };
        let entry = if real { self.index.stacking.get(&i) } else { None };
        if let Some(entry) = entry {
            self.visit_hoisted_slice(i, entry, true, shared_clip, extra_clips, p_in);
        }
        let flow_p = if shared_clip {
            Some(p_in)
        } else {
            self.apply_ancestor_clips(usize::MAX, extra_clips, p_in)
                .and_then(|ep| self.clip_pass(i, ep))
        };
        if let Some(fp) = flow_p {
            self.block_decor(i, fp);
            self.floats(i, fp);
            self.inline_content(i, fp);
        }
        if let Some(entry) = entry {
            self.visit_hoisted_slice(i, entry, false, shared_clip, extra_clips, p_in);
        }
    }
}

/// Spatial-index accelerated hit test: O(log N + depth + planes in hit scenes),
/// zero `Vec<Op>` allocation.
/// Returns the exact same `HitResult` as [`hit_test`].
pub fn hit_test_indexed(tree: &PaintableTree, index: &PaintIndex, point: Point) -> Option<HitResult> {
    hit_test_indexed_with(tree, index, point, None)
}

/// [`hit_test_indexed`], passing over every element `exclude` names as if it had
/// `pointer-events: none`: what lies under the things a caller has already found, with no
/// copy of the tree made to take them out.
pub fn hit_test_excluding<'a>(
    tree: &'a PaintableTree, index: &'a PaintIndex, point: Point, exclude: &'a mut dyn FnMut(LayoutNodeId) -> bool,
) -> Option<HitResult> {
    hit_test_indexed_with(tree, index, point, Some(exclude))
}

fn hit_test_indexed_with<'a>(tree: &'a PaintableTree, index: &'a PaintIndex, point: Point, exclude: Exclude<'a>) -> Option<HitResult> {
    if !(0.0..tree.viewport.width).contains(&point.x) || !(0.0..tree.viewport.height).contains(&point.y) {
        return None;
    }
    if tree.nodes.is_empty() || index.node_count != tree.nodes.len() {
        return hit_test_walk(tree, point, exclude);
    }
    let doc_point = Point::new(point.x + tree.viewport_scroll.x, point.y + tree.viewport_scroll.y);
    let mut walker = HitWalker { tree, index, hit: None, scene: None, depth: None, hit_depth: None, exclude };
    walker.paint(0, true, &[], doc_point);
    let (idx, text_node, at) = walker.hit?;
    let (idx, node) = element_of(tree, idx)?;
    let n = &tree.nodes[idx];
    let cursor = match n.style.inherited.cursor {
        Cursor::Auto if text_node.is_some() => CursorKind::Text,
        Cursor::Auto | Cursor::Default => CursorKind::Default,
        Cursor::Pointer => CursorKind::Pointer,
        Cursor::Text => CursorKind::Text,
        Cursor::Move => CursorKind::Move,
        Cursor::Crosshair => CursorKind::Crosshair,
        Cursor::NotAllowed => CursorKind::NotAllowed,
    };
    Some(HitResult {
        node,
        text_node,
        point: at,
        local: Point::new(at.x - n.border_box.x, at.y - n.border_box.y),
        cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BackgroundPosition, BoxStyle, ClipPath, Display, LengthOrAuto, LengthPercentage, ShapeRadius};
    use makepad_web_layout::{compute_layout, LayoutInputNode};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn sliced_inline_hits_square_breaks_and_rounded_ends() {
        use std::sync::Arc;
        for mode in ["horizontal-tb", "vertical-lr", "vertical-rl", "sideways-lr"] {
            let mut style = ComputedStyle::default();
            let inherited = Arc::make_mut(&mut style.inherited);
            inherited.line_height = makepad_web_css::LineHeight::Px(48.);
            let ext = inherited.ext.get_or_insert_with(Default::default);
            Arc::make_mut(ext).set_extra(makepad_web_css::PropId::WritingMode, Some(mode.into()));
            let mut block = style.anonymous_block();
            block.box_style.height = LengthOrAuto::px(120.);
            let br = LayoutInputNode::element(4, "br", style.clone(), vec![]);
            for side in 0..4 {
                *style.box_style.padding.side_mut(side) = LengthPercentage::Px(8.);
                style.box_style.paint_mut().border_radius[side] = LengthPercentage::Px(12.);
            }
            let span = LayoutInputNode::element(2, "span", style, vec![
                LayoutInputNode::text(3, "abc"), br, LayoutInputNode::text(5, "xyz"),
            ]);
            let root = LayoutInputNode::element(1, "div", block, vec![span]);
            let tree = compute_layout(&root, Size::new(120.,120.), &mut FixedTextMeasurer);
            let index = PaintIndex::build(&tree);
            let lines = &tree.root().unwrap().lines;
            assert_eq!(lines.len(), 2);
            for (i, line) in lines.iter().enumerate() {
                let rect = line.items.iter().find_map(|it| match it {
                    LineItem::InlineBox { rect, .. } => Some(*rect),
                    _ => None,
                }).unwrap();
                for end in [false, true] {
                    let p = if mode == "horizontal-tb" {
                        Point::new(if end { rect.right() - 1. } else { rect.x + 1. }, rect.y + 1.)
                    } else {
                        Point::new(rect.x + 1., if end ^ (mode == "sideways-lr") { rect.bottom() - 1. } else { rect.y + 1. })
                    };
                    let expected = if end == (i == 1) { LayoutNodeId(1) } else { LayoutNodeId(2) };
                    assert_eq!(hit_test(&tree, p).unwrap().node, expected, "{mode} line {i} end {end}");
                    assert_eq!(hit_test_indexed(&tree, &index, p).unwrap().node, expected, "{mode} line {i} end {end}");
                }
            }
        }
    }

    #[test]
    fn circle_clip_hits_inside_and_misses_outside() {
        let path = ClipPath::Circle { r: ShapeRadius::Length(LengthPercentage::Percent(25.)),
            at: BackgroundPosition { x: LengthPercentage::Percent(50.), y: LengthPercentage::Percent(50.) } };
        let bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(80.), height: LengthOrAuto::px(60.), ..Default::default() }.with_fx(|g| g.clip_path = path);
        let child = LayoutInputNode::element(2, "div", ComputedStyle { box_style: bs, ..Default::default() }, vec![]);
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![child]);
        let tree = compute_layout(&root, Size::new(100.,100.), &mut FixedTextMeasurer);
        let hit = |x,y| hit_test(&tree, Point::new(x,y)).unwrap().node;
        assert_eq!(hit(57.,30.), LayoutNodeId(2), "radius uses the normalized diagonal");
        assert_eq!(hit(58.,30.), LayoutNodeId(1));
        assert_eq!(hit(55.,45.), LayoutNodeId(1), "inside the bounding square but outside the circle");
    }
}
