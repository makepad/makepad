#![forbid(unsafe_code)]

use super::*;
use crate::frag_cache::{ChildFlow, Entry, Frame};
use super::shaping::{line_items, text_fragment};

fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    bounds(corners(r).map(|p| map_point(m, p)))
}

/// The overflow clip edge of `n` on each clipping axis (CSS Overflow 3 §2.2): for
/// `overflow: clip` the `overflow-clip-margin` edge (CSS Overflow 4 §3.2), else the border box.
/// Paint containment clips at the overflow clip edge, including its margin.
fn clip_window(n: &PaintNode) -> [Option<(f32, f32)>; 2] {
    use makepad_web_css::{Overflow, VisualBox};
    let bs = &n.style.box_style;
    let (clip_x, clip_y) = bs.clip_axes();
    let paint = n.content != PaintContent::Inline && bs.has_paint_containment();
    if n.content != PaintContent::Inline && bs.has_layout_containment() {
        let own = n.border_box;
        return [Some((own.x, own.right())), Some((own.y, own.bottom()))];
    }
    if !paint && !clip_x && !clip_y {
        return [None, None];
    }
    let margin_axis = |o| o == Overflow::Clip || paint && o == Overflow::Visible;
    let (margin_x, margin_y) = (margin_axis(bs.overflow_x), margin_axis(bs.overflow_y));
    let (visual, margin) = if margin_x || margin_y { bs.overflow_clip_margin() } else { (VisualBox::PaddingBox, 0.0) };
    let edge = match visual {
        VisualBox::BorderBox => n.border_box,
        VisualBox::PaddingBox => n.padding_box,
        VisualBox::ContentBox => n.content_rect(),
    };
    let own = n.border_box;
    let x = if margin_x { (edge.x - margin, edge.right() + margin) } else { (own.x, own.right()) };
    let y = if margin_y { (edge.y - margin, edge.bottom() + margin) } else { (own.y, own.bottom()) };
    [(paint || clip_x).then_some(x), (paint || clip_y).then_some(y)]
}

/// The part of a child's overflow its parent sees. On a clipping axis the descendants' ink
/// stops at the clip edge; a margin alone adds no ink, so the result always holds the
/// child's own border box and nothing beyond `covered`.
fn propagated_clip_bounds(n: &PaintNode, covered: Rect) -> Rect {
    let own = n.border_box;
    let [x, y] = clip_window(n);
    let mut out = covered;
    if let Some((lo, hi)) = x {
        let (l, r) = (covered.x.max(lo).min(own.x), covered.right().min(hi).max(own.right()));
        (out.x, out.width) = (l, r - l);
    }
    if let Some((lo, hi)) = y {
        let (t, b) = (covered.y.max(lo).min(own.y), covered.bottom().min(hi).max(own.bottom()));
        (out.y, out.height) = (t, b - t);
    }
    out
}

/// A descendant's transformed overflow as an ancestor sees it: a rectangle under an exact matrix,
/// so opposite rotations still cancel, or the filled convex polygon a clip window left of one.
enum Xform {
    Rect([f32; 6], Rect),
    Poly(Vec<Point>),
}

impl Xform {
    /// The same overflow under the ancestor transform `m`.
    fn under(self, m: [f32; 6]) -> Xform {
        match self {
            Xform::Rect(cm, r) => Xform::Rect(mul_affine(m, cm), r),
            Xform::Poly(ps) => Xform::Poly(ps.into_iter().map(|p| map_point(m, p)).collect()),
        }
    }

    fn bounds(&self) -> Rect {
        match self {
            Xform::Rect(m, r) => map_rect(*m, *r),
            Xform::Poly(ps) => {
                let (lo, hi) = ps.iter().fold((ps[0], ps[0]), |(lo, hi), p| {
                    (Point::new(lo.x.min(p.x), lo.y.min(p.y)), Point::new(hi.x.max(p.x), hi.y.max(p.y)))
                });
                Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
            }
        }
    }
}

/// Compose exact descendant coverage before taking bounds: opposite rotations cancel.
fn transformed_coverage(n: &PaintNode, m: [f32; 6], covered: Rect, descendants: Vec<Xform>) -> (Rect, Vec<Xform>) {
    let own = if descendants.is_empty() { covered } else { n.border_box };
    let mut items = Vec::with_capacity(descendants.len() + 1);
    items.push(Xform::Rect(m, own));
    items.extend(descendants.into_iter().map(|x| x.under(m)));
    let bounds = items[1..].iter().fold(items[0].bounds(), |a, x| union(a, x.bounds()));
    (bounds, items)
}

/// Clips the transformed overflow of `n`'s descendants to its clip window in its own local
/// coordinates, before an ancestor composes a transform with it (CSS Overflow 3 §2.2). A
/// rectangle the window does not trim keeps its exact matrix. A trimmed one becomes the convex
/// polygon that survives, filled, so a later window or transform keeps its true vertices and its
/// interior rather than the corners of its bounds; one clipped away entirely is dropped.
fn clip_xforms(n: &PaintNode, items: Vec<Xform>) -> Vec<Xform> {
    let [x, y] = clip_window(n);
    if x.is_none() && y.is_none() {
        return items;
    }
    let within = |p: &Point| [(x, p.x), (y, p.y)].iter().all(|&(w, v)| w.is_none_or(|(lo, hi)| (lo..=hi).contains(&v)));
    items.into_iter().filter_map(|item| {
        let mut poly = match item {
            Xform::Rect(m, r) => {
                let [tl, tr, bl, br] = corners(r).map(|p| map_point(m, p));
                if [tl, tr, bl, br].iter().all(within) {
                    return Some(Xform::Rect(m, r));
                }
                vec![tl, tr, br, bl]
            }
            Xform::Poly(ps) => ps,
        };
        for (window, horizontal) in [(x, true), (y, false)] {
            let Some((lo, hi)) = window else { continue };
            poly = clip_side(&poly, horizontal, lo, true);
            poly = clip_side(&poly, horizontal, hi, false);
        }
        (!poly.is_empty()).then_some(Xform::Poly(poly))
    }).collect()
}

/// One Sutherland-Hodgman step: the part of `poly` on the kept side of the line `x = bound`
/// (`y = bound` when not `horizontal`), which is above it when `low` and below it otherwise.
fn clip_side(poly: &[Point], horizontal: bool, bound: f32, low: bool) -> Vec<Point> {
    let v = |p: Point| if horizontal { p.x } else { p.y };
    let inside = |p: Point| if low { v(p) >= bound } else { v(p) <= bound };
    let mut out = Vec::with_capacity(poly.len() + 2);
    for (i, &p) in poly.iter().enumerate() {
        let q = poly[(i + 1) % poly.len()];
        if inside(p) { out.push(p); }
        if inside(p) != inside(q) {
            let t = (bound - v(p)) / (v(q) - v(p));
            out.push(Point::new(p.x + (q.x - p.x) * t, p.y + (q.y - p.y) * t));
        }
    }
    out
}

/// The id of the nearest inline box with one that encloses sibling `k`, skipping anonymous
/// ones (they carry no style of their own to paint). Stops on a broken or cyclic link.
fn id_bearing_inline_parent(links: &[(Option<LayoutNodeId>, Option<usize>)], k: usize) -> Option<LayoutNodeId> {
    let mut at = links[k].1;
    for _ in 0..links.len() {
        let (id, up) = *links.get(at?)?;
        if id.is_some() {
            return id;
        }
        at = up;
    }
    None
}

fn place_fragment(node: &mut PaintNode, local: &crate::frag_cache::Local, mut points: std::slice::Iter<'_, Point>, pos: Point) {
    (node.border_box.x, node.border_box.y) = (pos.x, pos.y);
    node.padding_box.x = pos.x + local.border.x;
    node.padding_box.y = pos.y + local.border.y;
    node.content_box.x = node.padding_box.x + local.padding.left;
    node.content_box.y = node.padding_box.y + local.padding.top;
    let place = |rect: &mut Rect, offset: &Point| {
        rect.x = offset.x + pos.x;
        rect.y = offset.y + pos.y;
    };
    for line in &mut node.lines {
        place(&mut line.rect, points.next().unwrap());
        line.baseline = line.local_baseline + pos.y;
        for item in &mut line.items {
            match item {
                LineItem::Text(t) => place(&mut t.rect, points.next().unwrap()),
                LineItem::InlineBox { rect, .. } => place(rect, points.next().unwrap()),
                LineItem::Atomic { .. } => {}
            }
        }
    }
}

fn remap_lines(node: &mut PaintNode, slot: impl Fn(usize) -> usize, font: impl Fn(u32) -> u32) {
    for line in &mut node.lines {
        for item in &mut line.items {
            match item {
                LineItem::Text(t) => {
                    t.owner = slot(t.owner);
                    t.font_id = font(t.font_id);
                }
                LineItem::InlineBox { node, .. } | LineItem::Atomic { node } => *node = slot(*node),
            }
        }
    }
}

impl crate::LayoutFragCache {
    /// Compare a freshly built row in the old row's document coordinates
    /// and slot space. Only the scratch tree is modified.
    pub(crate) fn check_row(&self, tree: &PaintableTree, old: std::ops::Range<usize>,
        t: &mut PaintableTree, cache: &mut Self, fresh: std::ops::Range<usize>, fonts: &[u32]) -> Option<()> {
        let (a, b) = (old.start, fresh.start);
        let at = tree.nodes[a].border_box;
        if t.root()?.border_box.x != 0. || t.root()?.border_box.y != 0.
            || self.offsets[self.offsets_for(old.clone())] != cache.offsets[cache.offsets_for(fresh.clone())]
        { return None; }
        cache.local[b].pos = Point::new(at.x, at.y);
        cache.relocate(t, b);
        cache.local[b].pos = self.local[a].pos;
        let slot = |i| a + (i - b);
        let first = t.nodes[b].tree_order;
        for (i, j) in old.zip(fresh) {
            let n = &mut t.nodes[j];
            n.parent = if j == b { tree.nodes[a].parent } else { n.parent.map(slot) };
            for c in &mut n.children { *c = slot(*c); }
            remap_lines(n, slot, |f| fonts[f as usize]);
            n.tree_order = tree.nodes[a].tree_order + (n.tree_order - first);
            n.scroll_offset = tree.nodes[i].scroll_offset;
            cache.local[j].offset = self.local[i].offset;
            if *n != tree.nodes[i] || cache.local[j] != self.local[i] { return None; }
        }
        Some(())
    }

    pub(crate) fn append_blocks(&mut self, tree: &mut PaintableTree, parent: usize, order: u32,
        mut t: PaintableTree, mut cache: Self, fonts: &[u32]) {
        // Grow both large arenas once per batch. Leave room for another
        // edit without doubling a packed document on its first insertion.
        fn reserve_batch<T>(arena: &mut Vec<T>, count: usize) {
            if count > arena.capacity() - arena.len() {
                arena.reserve_exact(count.max(arena.len() / 4));
            }
        }
        reserve_batch(&mut tree.nodes, t.nodes.len() - 1);
        reserve_batch(&mut self.local, t.nodes.len() - 1);
        let base = tree.nodes.len() - 1;
        let offsets = self.offsets.len();
        let trace = self.fonts.len();
        let first_order = t.nodes[1].tree_order;
        self.offsets.append(&mut cache.offsets);
        self.fonts.extend(cache.fonts.into_iter().map(|f| fonts[f as usize]));
        let slot = |i| base + i;
        // Only independent roots have entries. Leave the wrapper behind.
        for (id, mut e) in cache.entries {
            if e.nodes.start == 0 { continue; }
            e.nodes = slot(e.nodes.start)..slot(e.nodes.end);
            e.fonts = trace + e.fonts.start..trace + e.fonts.end;
            self.entries.insert(id, e);
        }
        for (mut node, mut local) in t.nodes.drain(1..).zip(cache.local.drain(1..)) {
            node.tree_order = order + (node.tree_order - first_order);
            node.parent = node.parent.map(|i| if i == 0 { parent } else { slot(i) });
            for c in &mut node.children { *c = slot(*c); }
            remap_lines(&mut node, slot, |f| fonts[f as usize]);
            if let Some(id) = node.id {
                tree.record_fragment(id, tree.nodes.len());
            }
            local.offset += offsets;
            self.local.push(local);
            tree.nodes.push(node);
        }
    }

    pub(crate) fn relocate(&self, tree: &mut PaintableTree, root: usize) {
        let range = self.entries[&tree.nodes[root].id.unwrap()].nodes.clone();
        for i in range.clone() {
            let parent = tree.nodes[tree.nodes[i].parent.unwrap()].border_box;
            let local = &self.local[i];
            let at = Point::new(parent.x + local.pos.x, parent.y + local.pos.y);
            place_fragment(&mut tree.nodes[i], local, self.offsets[self.offsets_for(i..i + 1)].iter(), at);
        }
        for i in range.rev() { self.refold(tree, i); }
    }

    pub(crate) fn refold(&self, tree: &mut PaintableTree, i: usize) {
        let local = &self.local[i];
        fold_overflow(tree, i, local.padding, local.height, &mut [], |_, c| self.local[c].flow);
    }
}

// A translated document coordinate has already rounded once. When the
// origin changes, replay the local additions instead of subtracting the old
// origin. The unchanged-origin path only fixes indices and font IDs.
fn copy_subtree(frame: &mut Frame<'_>, tree: &mut PaintableTree, frag: &Frag<'_>, entry: &Entry,
    parent: Option<usize>, at: Point) {
    let prev = frame.prev.unwrap();
    frame.copied += entry.nodes.len();
    frame.reused_subtrees += 1;
    let old = entry.nodes.start;
    let base = tree.nodes.len();
    let remap = |i| base + (i - old);
    let root = &prev.tree.nodes[old];
    let moved = at.x.to_bits() != root.border_box.x.to_bits() || at.y.to_bits() != root.border_box.y.to_bits();
    let stretched = frag.size.height.to_bits() != root.border_box.height.to_bits();
    let cache = &mut frame.next;
    let span = prev.cache.offsets_for(entry.nodes.clone());
    let start = cache.offsets.len();
    cache.offsets.extend_from_slice(&prev.cache.offsets[span.clone()]);
    let font_start = prev.cache.entries[&frag.id.unwrap()].fonts.start;
    for i in entry.nodes.clone() {
        let mut node = prev.tree.nodes[i].clone();
        let mut local = prev.cache.local[i].clone();
        let points = prev.cache.offsets[prev.cache.offsets_for(i..i + 1)].iter();
        local.offset = start + (local.offset - span.start);
        if i == old {
            node.parent = parent;
            node.inline_parent_id = None;
            node.set_growing_flex_row(frag.growing_flex_row);
            // Flex sizing can stretch a height-independent item after
            // measuring it. Its children keep their local positions.
            if stretched {
                node.border_box.height = frag.size.height;
                node.padding_box.height = (frag.size.height - frag.border.vertical()).max(0.);
                node.content_box.height = (node.padding_box.height - frag.padding.vertical()).max(0.);
            }
            local.pos = frag.pos;
            local.flow = ChildFlow::of(frag);
        } else {
            node.parent = node.parent.map(remap);
        }
        node.tree_order = frag.order + (node.tree_order - root.tree_order);
        node.scroll_offset = Point::ZERO;
        for child in &mut node.children { *child = remap(*child); }
        if let Some(id) = node.id {
            tree.record_fragment(id, remap(i));
            if let Some(saved) = prev.cache.entries.get(&id) {
                let mut next = saved.clone();
                next.reused = i == old;
                next.nodes = remap(saved.nodes.start)..remap(saved.nodes.end);
                let font = |j| entry.fonts.start + (j - font_start);
                next.fonts = font(saved.fonts.start)..font(saved.fonts.end);
                cache.entries.insert(id, next);
            }
        }
        if moved {
            let pos = if i == old { at } else {
                let parent_box = tree.nodes[node.parent.unwrap()].border_box;
                Point::new(parent_box.x + local.pos.x, parent_box.y + local.pos.y)
            };
            place_fragment(&mut node, &local, points, pos);
        }
        remap_lines(&mut node, remap, |f| frame.font_map[f as usize].expect("font replayed at layout"));
        // The reused root may now have a different reference box. Inside
        // the cached subtree all child-to-parent offsets stay the same.
        if i == old { crate::motion::update(tree, &mut node); }
        cache.local.push(local);
        tree.nodes.push(node);
    }
    if moved || stretched {
        let end = if moved { tree.nodes.len() } else { base + 1 };
        for i in (base..end).rev() {
            let local = &cache.local[i];
            fold_overflow(tree, i, local.padding, local.height, &mut [], |_, c| cache.local[c].flow);
        }
    }
}

/// State retained between writing a parent and folding its children back
/// into its overflow. The pending stack grows with depth, not sibling count.
struct Emitting<'a> {
    index: usize,
    at: Point,
    bfc: usize,
    children: std::vec::IntoIter<Frag<'a>>,
    lines: Vec<FragLine>,
    map: Vec<usize>,
    child_xforms: Vec<Vec<Xform>>,
    child_flow: Vec<ChildFlow>,
    inline_links: Vec<(Option<LayoutNodeId>, Option<usize>)>,
    padding: EdgeSizes,
    flow_height: f32,
    continuation_start: f32,
    cache: Option<Box<Entry>>,
    excluded: usize,
    is_fieldset: bool,
}

fn emit(root: Frag<'_>, origin: Point, tree: &mut PaintableTree, stacking_parents: &mut Vec<(usize, u32)>,
    frame: &mut Option<Box<Frame<'_>>>) {
    let Some(root) = begin(root, origin, None, 0, tree, stacking_parents, frame) else { return };
    let mut stack = vec![root];
    while let Some(parent) = stack.last_mut() {
        if let Some(child) = parent.children.next() {
            if frame.is_none() { parent.child_flow.push(ChildFlow::of(&child)); }
            parent.map.push(tree.nodes.len());
            if let Some(next) = begin(child, parent.at, Some(parent.index), parent.bfc, tree, stacking_parents, frame) {
                stack.push(next);
            }
        } else {
            let xforms = finish(stack.pop().unwrap(), tree, frame);
            if let Some(parent) = stack.last_mut().filter(|_| !xforms.is_empty()) {
                parent.child_xforms.resize_with(parent.map.len() - 1, Vec::new);
                parent.child_xforms.push(xforms);
            }
        }
    }
}

fn begin<'a>(mut frag: Frag<'a>, origin: Point, parent: Option<usize>, bfc: usize, tree: &mut PaintableTree,
        stacking_parents: &mut Vec<(usize, u32)>, frame: &mut Option<Box<Frame<'_>>>) -> Option<Emitting<'a>> {
    let at = Point::new(origin.x + frag.pos.x, origin.y + frag.pos.y);
    let index = tree.nodes.len();
    // Expose phantom line fragments to CSSOM only after layout: they must
    // not establish a baseline, separate margins or count toward a clamp.
    if frag.id.is_none() && frag.lines.is_empty() && frag.content == PaintContent::Box {
        let items: Vec<_> = frag.children.iter().enumerate()
            .filter(|(_, c)| c.content == PaintContent::Inline && c.id.is_some() && c.size == Size::ZERO)
            .map(|(child, c)| FragItem::InlineBox { child, rect: Rect::new(c.pos.x, c.pos.y, 0., 0.) })
            .collect();
        if !items.is_empty() {
            frag.lines.push(FragLine { rect: Rect::ZERO, avail: 0., baseline: 0., items,
                soft_hyphens: Vec::new(), shaping: None, projection: None });
        }
    }
    let mut excluded = 0;
    if let Some(frame) = frame.as_deref_mut() {
        if let Some(entry) = frag.cache.as_ref().filter(|e| !e.nodes.is_empty()) {
            copy_subtree(frame, tree, &frag, entry, parent, at);
            return None;
        }
        excluded = frame.excluded;
        frame.record(&frag);
    }
    let (b, p) = (frag.border, frag.padding);
    let border_box = Rect::new(at.x, at.y, frag.size.width, frag.size.height);
    let padding_box = Rect::new(
        at.x + b.left,
        at.y + b.top,
        (frag.size.width - b.horizontal()).max(0.0),
        (frag.size.height - b.vertical()).max(0.0),
    );
    let content_box = Rect::new(
        padding_box.x + p.left,
        padding_box.y + p.top,
        (padding_box.width - p.horizontal()).max(0.0),
        (padding_box.height - p.vertical()).max(0.0),
    );
    if let Some(order) = frag.stacking_parent_order {
        stacking_parents.push((index, order));
    }
    if let Some(id) = frag.id {
        tree.record_fragment(id, index);
    }
    let content_origin = Point::new(content_box.x, content_box.y);
    let shift_edge = |mut edge: CollapsedSeg| {
        edge.rect = shift(edge.rect, content_origin);
        edge
    };
    let (grid_all_tracks, grid_explicit_range) = frag.grid_abspos
        .map(|info| (info.used_all_tracks, info.used_explicit_range)).unzip();
    let rare = PaintNodeRare {
        padded_inflow: Size::ZERO,
        adjoining: (frag.style.box_style.display == Display::Block
            && (frag.mt != Collapse::of(frag.margin.top) || frag.mb != Collapse::of(frag.margin.bottom)))
            .then_some((frag.mt, frag.mb)),
        motion: None,
        context_children: None,
        trimmed_margins: frag.trimmed_margins,
        marker_image: frag.marker_image.map(|(image, rect)| (image, shift(rect, at))),
        column_rules: frag.column_rules.into_iter().map(shift_edge).collect(),
        column_boxes: frag.column_boxes.into_iter().map(|r| shift(r, content_origin)).collect(),
        marker_leading: frag.marker_leading,
        marker: frag.marker.map(|m| text_fragment(*m, index, at, None, 0)),
        stacking_parent: None,
        intrinsic_size: frag.intrinsic_size,
        grid_tracks: frag.grid_tracks.map(|tracks| *tracks),
        grid_all_tracks,
        grid_explicit_range,
        collapsed_edges: frag.collapsed_edges.into_iter().map(shift_edge).collect(),
        fieldset_legend: None,
        anchor_scroll: frag.anchor_scroll,
        scroll_tries: frag.scroll_tries,
    };
    let mut node = PaintNode {
        fragment_index: frag.fragment_index,
        fragment_count: frag.fragment_count,
        id: frag.id,
        tree_order: frag.order,
        parent,
        inline_parent_id: None,
        children: Box::default(),
        border_box,
        padding_box,
        content_box: if matches!(frag.content, PaintContent::Frame) {
            let z = frag.style.inherited.effective_zoom() as f32;
            Rect::new(content_box.x, content_box.y, content_box.width / z, content_box.height / z)
        } else { content_box },
        style: frag.style,
        overflow_rect: padding_box,
        scroll_offset: Point::ZERO,
        lines: Box::default(),
        content: frag.content,
        rare: (!rare.is_empty()).then(|| Box::new(rare)),
        flags: 0,
    };
    node.set_ib_wrapper(frag.is_ib_rel_wrapper);
    node.set_non_viewport_fixed(frag.non_viewport_fixed);
    node.set_growing_flex_row(frag.growing_flex_row);
    node.set_flag(FLAG_FIELDSET, frag.is_fieldset);
    crate::motion::update(tree, &mut node);
    // Both out-of-flow boxes and floats exclude their containing range from reuse.
    if node.style.is_out_of_flow() {
        tree.out_of_flow_nodes.push(index);
    } else if node.style.box_style.float != makepad_web_css::Float::None
        && parent.is_some_and(|p| !tree.nodes[p].lays_out_items())
    {
        tree.floats.entry(bfc).or_default().push(FloatPlacement {
            node: index, margin: frag.margin, shift: frag.relative_shift,
        });
    }
    tree.nodes.push(node);
    let bfc = if !frag.children.is_empty() && tree.starts_bfc(index) { index } else { bfc };
    let n = frag.children.len();
    Some(Emitting {
        index, at, bfc, excluded, padding: p, flow_height: frag.flow_height, cache: frag.cache,
        continuation_start: frag.continuation_start, is_fieldset: frag.is_fieldset,
        inline_links: if frag.children.iter().any(|c| c.inline_parent.is_some()) {
            frag.children.iter().map(|c| (c.id, c.inline_parent)).collect()
        } else { Vec::new() },
        children: frag.children.into_iter(), lines: frag.lines, map: Vec::with_capacity(n),
        child_flow: if frame.is_none() { Vec::with_capacity(n) } else { Vec::new() },
        child_xforms: Vec::new(),
    })
}

fn finish(state: Emitting<'_>, tree: &mut PaintableTree, frame: &mut Option<Box<Frame<'_>>>) -> Vec<Xform> {
    let Emitting {
        index, at, excluded, padding: p, flow_height, cache, continuation_start, is_fieldset,
        inline_links, lines: pending_lines, map, child_flow, mut child_xforms, ..
    } = state;
    let id = tree.nodes[index].id;
    if !inline_links.is_empty() {
        for (k, &ci) in map.iter().enumerate() {
            tree.nodes[ci].inline_parent_id = id_bearing_inline_parent(&inline_links, k);
        }
    }
    let flow = |k: usize, child: usize| match frame.as_deref() {
        Some(frame) => frame.next.local[child].flow,
        None => child_flow[k],
    };
    let fieldset = &tree.nodes[index];
    if is_fieldset && fieldset.style.box_style.border_width.top > 0.0
        && !fieldset.style.inherited.writing_mode().is_vertical()
    {
        // The legend precedes the anonymous content box.
        if let Some(&c) = map.first().filter(|&&c| tree.nodes[c].id.is_some()) {
            let (b, m, at) = (tree.nodes[c].border_box, flow(0, c).margin, fieldset.border_box);
            let rect = Rect::new(b.x - at.x, b.y - m.top - at.y, b.width, b.height + m.vertical());
            tree.nodes[index].set_fieldset_legend(rect);
        }
    }
    let mut lines = Vec::with_capacity(pending_lines.len());
    for line in pending_lines {
        let rect = shift(line.rect, at);
        let items = line_items(line.items, line.shaping.as_deref(), line.projection.as_ref(), &map, index, at);
        lines.push(LineBox { rect, baseline: line.baseline + at.y, local_baseline: line.baseline, items });
    }
    let node = &mut tree.nodes[index];
    node.children = map.into_boxed_slice();
    node.lines = lines.into_boxed_slice();
    let xforms = fold_overflow(tree, index, p, flow_height, &mut child_xforms, flow);
    // CSSOM View measures a fragmented box in its continuous flow. Each
    // continuation has its own overflow, but the first owns the DOM lookup.
    if continuation_start > 0. {
        if let Some(first) = id.and_then(|id| tree.index_of(id)).filter(|&i| i != index) {
            let node = &tree.nodes[index];
            let mut size = node.scroll_size();
            if node.style.inherited.writing_mode().is_vertical() {
                size.width += continuation_start;
            } else {
                size.height += continuation_start;
            }
            tree.nodes[first].edit_rare(|rare| {
                rare.padded_inflow.width = rare.padded_inflow.width.max(size.width);
                rare.padded_inflow.height = rare.padded_inflow.height.max(size.height);
            });
        }
    }
    if let (Some(frame), Some(mut entry), Some(id)) = (frame, cache, id) {
        if frame.excluded == excluded {
            entry.nodes = index..tree.nodes.len();
            frame.next.entries.insert(id, *entry);
        }
    }
    xforms
}

// Overflow unions, clips and end padding all round in document space. Moved
// fragments and freshly emitted fragments must use the very same fold.
fn fold_overflow(tree: &mut PaintableTree, index: usize, p: EdgeSizes, flow_height: f32,
    child_xforms: &mut [Vec<Xform>], flow: impl Fn(usize, usize) -> ChildFlow) -> Vec<Xform> {
    let node = &tree.nodes[index];
    let (padding_box, content_box) = (node.padding_box, node.content_rect());
    let self_scroll = tree.nodes[index].style.box_style.is_scroll_container();
    // CSSOM View exposes the end padding of overflowing in-flow children even
    // when the box itself is not scrollable. Only scrollers clip at the origin.
    let pad_inflow = self_scroll || p != EdgeSizes::ZERO;
    let (neg_x, neg_y) = if pad_inflow { scroll_overflow_neg(&node.style) } else { (false, false) };
    let self_flex_or_grid = matches!(
        tree.nodes[index].style.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
    );
    let (mut inflow_l, mut inflow_r) = (content_box.right(), content_box.x);
    let (mut inflow_t, mut inflow_b) = (content_box.bottom(), content_box.y);
    let mut has_inflow = false;
    let mut any_transformed = false;
    let mut overflow = padding_box;
    let mut plain_overflow = padding_box;
    let mut propagated_xforms: Vec<Xform> = Vec::new();
    for line in &node.lines {
        let rect = line.rect;
        overflow = union(overflow, rect);
        plain_overflow = union(plain_overflow, rect);
        if pad_inflow {
            has_inflow = true;
            inflow_l = inflow_l.min(rect.x);
            inflow_r = inflow_r.max(rect.right());
            inflow_t = inflow_t.min(rect.y);
            inflow_b = inflow_b.max(rect.bottom());
        }
    }
    for (idx, &c) in node.children.iter().enumerate() {
        let ChildFlow { margin: cm, shift: rel, end: collapsed_end, hung, through: collapse_through } = flow(idx, c);
        let hung_cap = hung.map(|x| node.border_box.x + x);
        let cxforms = child_xforms.get_mut(idx).map(std::mem::take).unwrap_or_default();
        let n = &tree.nodes[c];
        let bs = &n.style.box_style;
        if tree.is_viewport_fixed(c) {
            continue;
        }
        // Inline boxes inside a scroll container already participate through their
        // line boxes; their own glyph height/margins do not inflate scrollHeight.
        if self_scroll && n.content == PaintContent::Inline {
            continue;
        }
        let [clip_x, clip_y] = clip_window(n).map(|axis| axis.is_some());
        let transformed = !cxforms.is_empty();
        // A clip on either axis keeps the true vertices of the transformed descendants (`clip_xforms`);
        // with the box itself and the plain overflow that travels with them, they are all it covers.
        let cxforms = clip_xforms(n, cxforms);
        let mut covered = if (clip_x || clip_y) && transformed {
            cxforms.iter().fold(n.border_box, |a, x| union(a, x.bounds()))
        } else {
            union(n.border_box, n.overflow_rect)
        };
        if let Some(cap_r) = hung_cap {
            if covered.right() > cap_r {
                covered.width = (cap_r - covered.x).max(0.0);
            }
        }
        covered = propagated_clip_bounds(n, covered);
        let clipped = covered;
        // CSS Position 3 §3.3: a relative offset moves the box's ink but keeps its
        // normal-flow space, which is what the parent's alignment bounds hold.
        let flow_box = Rect::new(n.border_box.x - rel.x, n.border_box.y - rel.y, n.border_box.width, n.border_box.height);
        let is_inflow = !n.style.is_out_of_flow();
        let matrix = tree.node_transform(c);
        if matrix.is_some() || transformed {
            any_transformed = true;
        }
        let add_float_margin = is_inflow && bs.float != makepad_web_css::Float::None;
        // CSS Overflow 3 §2.2: a scroll container's in-flow child joins its alignment bounds
        // with its normal-flow margin box, wherever a relative offset moves its ink. A
        // transformed child contributes its transformed box instead (csswg-drafts #12113).
        let flow_bounds = is_inflow && pad_inflow && n.content != PaintContent::Inline
            && (!self_scroll || matrix.is_none()) && (covered.width > 0.0 || covered.height > 0.0);
        let (mut layout_l, mut layout_r) = (flow_box.x, flow_box.right());
        let (mut layout_t, mut layout_b) = (flow_box.y, flow_box.bottom());
        if add_float_margin || flow_bounds {
            // Use authored inline-end margin in block containers so CSS 2.1 §10.3.3
            // overconstrained margin expansion does not inflate scrollWidth. A scroll
            // container's in-flow child counts its margin box, so a negative end margin
            // pulls it in (its border box still counts through `covered`); a float's
            // margins only add.
            // In a non-scrolling box only the negative part reduces the
            // padding allowance. An adjoining positive margin can collapse out.
            let signed = |m: f32| if self_scroll && flow_bounds { m }
                else if add_float_margin { m.max(0.0) } else { m.min(0.0) };
            let end_r = if self_flex_or_grid || add_float_margin {
                signed(cm.right)
            } else {
                signed(bs.margin.right.resolve(content_box.width).unwrap_or(0.0))
            };
            let end_l = if self_flex_or_grid {
                signed(cm.left)
            } else {
                signed(bs.margin.left.resolve(content_box.width).unwrap_or(0.0))
            };
            let end_t = signed(cm.top);
            // Self-collapsing block children already contributed their collapsed
            // end margin to `frag.flow_height`; adding raw `cm.bottom` double-counts.
            // A block-level child in a horizontal block flow ends at its collapsed
            // block-end margin, joined with the adjoining margins of its last child.
            let block_end_collapsed = !self_flex_or_grid && !add_float_margin
                && !tree.nodes[index].style.inherited.writing_mode().is_vertical()
                && !bs.display.is_inline_level();
            let end_b = if !self_flex_or_grid && !add_float_margin && collapse_through {
                0.0
            } else if block_end_collapsed {
                signed(collapsed_end)
            } else {
                signed(cm.bottom)
            };
            layout_l = flow_box.x - if neg_x { end_l } else { 0.0 };
            layout_r = flow_box.right() + if !neg_x { end_r } else { 0.0 };
            layout_t = flow_box.y - if neg_y { end_t } else { 0.0 };
            layout_b = flow_box.bottom() + if !neg_y { end_b } else { 0.0 };
            if self_scroll || add_float_margin {
                // The margins still surround the displaced box's own coverage.
                let left = if neg_x { (layout_l + rel.x).min(covered.x) } else { covered.x };
                let right = if !neg_x { (layout_r + rel.x).max(covered.right()) } else { covered.right() };
                let top = if neg_y { (layout_t + rel.y).min(covered.y) } else { covered.y };
                let bottom = if !neg_y { (layout_b + rel.y).max(covered.bottom()) } else { covered.bottom() };
                covered = Rect::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0));
            }
        }
        let mut own_covered = covered;
        let mut xform_items: Vec<Xform> = Vec::new();
        if let Some(m) = matrix {
            (covered, xform_items) = transformed_coverage(n, m, if clip_x && clip_y { clipped } else { covered }, cxforms);
            own_covered = covered;
        } else if transformed {
            xform_items = cxforms;
            own_covered = n.border_box;
        }
        if flow_bounds {
            // Even when the moved ink lies beyond the scroll origin.
            has_inflow = true;
            inflow_l = inflow_l.min(layout_l);
            inflow_r = inflow_r.max(layout_r);
            inflow_t = inflow_t.min(layout_t);
            inflow_b = inflow_b.max(layout_b);
        }
        if self_scroll {
            let outside_x = if !neg_x {
                (covered.width > 0.0 && covered.right() <= padding_box.x) || covered.right() < padding_box.x
            } else {
                (covered.width > 0.0 && covered.x >= padding_box.right()) || covered.x > padding_box.right()
            };
            let outside_y = if !neg_y {
                (covered.height > 0.0 && covered.bottom() <= padding_box.y) || covered.bottom() < padding_box.y
            } else {
                (covered.height > 0.0 && covered.y >= padding_box.bottom()) || covered.y > padding_box.bottom()
            };
            if outside_x || outside_y {
                continue;
            }
            // CSS Overflow 3 §2.2: scroll-container end padding inflates direct in-flow
            // layout bounds (border+margin box), not overflowing descendant rectangles.
            if is_inflow && matrix.is_some() && (covered.width > 0.0 || covered.height > 0.0) {
                has_inflow = true;
                inflow_l = inflow_l.min(covered.x);
                inflow_r = inflow_r.max(covered.right());
                inflow_t = inflow_t.min(covered.y);
                inflow_b = inflow_b.max(covered.bottom());
            }
        } else {
            if matrix.is_none() {
                plain_overflow = union(plain_overflow, own_covered);
            }
            propagated_xforms.extend(xform_items);
        }
        overflow = union(overflow, covered);
    }
    if !any_transformed && flow_height > 0.0 {
        let flow_b = content_box.y + flow_height;
        if self_scroll {
            has_inflow = true;
            inflow_b = inflow_b.max(flow_b);
        } else if flow_b > overflow.bottom() && node.parent.is_none_or(|parent| {
            // The trailing margin belongs to the enclosing block flow. It
            // cannot escape an independent context, including a flex/grid
            // item whose own margin already participates in alignment.
            !matches!(tree.nodes[parent].style.box_style.display,
                Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
                && !node.style.is_out_of_flow() && !crate::bfc::style_establishes_bfc(&node.style)
        }) {
            overflow.height = flow_b - overflow.y;
            plain_overflow.height = plain_overflow.height.max(flow_b - plain_overflow.y);
        }
    }
    if self_scroll && has_inflow {
        let x = if neg_x { overflow.x.min(inflow_l - p.left) } else { overflow.x };
        let r = if !neg_x { overflow.right().max(inflow_r + p.right) } else { overflow.right() };
        let y = if neg_y { overflow.y.min(inflow_t - p.top) } else { overflow.y };
        let b = if !neg_y { overflow.bottom().max(inflow_b + p.bottom) } else { overflow.bottom() };
        overflow = Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0));
    } else if pad_inflow && has_inflow {
        // Keep this CSSOM contribution separate from the ink an ancestor
        // sees. Transform patches change the ink but not these flow bounds.
        let dx = if neg_x { content_box.x - inflow_l } else { inflow_r - content_box.right() };
        let dy = if neg_y { content_box.y - inflow_t } else { inflow_b - content_box.bottom() };
        let mut size = Size::ZERO;
        if dx > 0.0 && (if neg_x { p.left } else { p.right }) > 0.0 { size.width = padding_box.width + dx; }
        if dy > 0.0 && (if neg_y { p.top } else { p.bottom }) > 0.0 { size.height = padding_box.height + dy; }
        if size != Size::ZERO || node.rare.as_ref().is_some_and(|r| r.padded_inflow != Size::ZERO) {
            tree.nodes[index].edit_rare(|rare| rare.padded_inflow = size);
        }
    }
    if self_scroll {
        // Overflow beyond the scroll origin is unreachable (CSS Overflow 3 §2.2).
        let left = if neg_x { overflow.x } else { padding_box.x };
        let right = if neg_x { padding_box.right() } else { overflow.right() };
        let top = if neg_y { overflow.y } else { padding_box.y };
        let bottom = if neg_y { padding_box.bottom() } else { overflow.bottom() };
        overflow = Rect::new(left, top, right - left, bottom - top);
    }
    tree.nodes[index].overflow_rect = overflow;
    if self_scroll {
        Vec::new()
    } else if !propagated_xforms.is_empty() {
        // The parent composes this box's border box with the exact items, so the overflow that
        // no transform moved travels with them: a clip window above may keep part of it.
        propagated_xforms.push(Xform::Rect([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], plain_overflow));
        propagated_xforms
    } else {
        Vec::new()
    }
}

impl PaintableTree {
    /// True when box `c` hands its transformed descendants' exact coverage to its parent: it is
    /// no scroll container and a child of it is transformed or hands some on. O(its subtree).
    pub fn hands_on_transformed_overflow(&self, c: usize) -> bool {
        let mut stack = vec![c];
        while let Some(i) = stack.pop() {
            if self.nodes[i].style.box_style.is_scroll_container() {
                continue;
            }
            for &k in &self.nodes[i].children {
                if !self.is_viewport_fixed(k) {
                    if self.node_transform(k).is_some() {
                        return true;
                    }
                    stack.push(k);
                }
            }
        }
        false
    }

    /// True when box `i` clips both axes at or inside its border box: all it hands its parent
    /// is its border box, whatever it holds.
    pub fn clips_within_border_box(&self, i: usize) -> bool {
        let n = &self.nodes[i];
        let own = n.border_box;
        match clip_window(n) {
            [Some((l, r)), Some((t, b))] => l >= own.x && r <= own.right() && t >= own.y && b <= own.bottom(),
            _ => false,
        }
    }

    /// What box `i` covers in its parent under the transform `m`: exact unless it hands on a
    /// transformed descendant's coverage, which this bounds.
    pub fn coverage_under(&self, i: usize, m: Option<[f32; 6]>) -> Rect {
        let n = &self.nodes[i];
        let covered = propagated_clip_bounds(n, union(n.border_box, n.overflow_rect));
        m.map_or(covered, |m| map_rect(m, covered))
    }

    /// Bounds contributed by a box without float margins or hung whitespace.
    /// A transform over another needs the original shapes before taking bounds.
    pub fn exact_coverage(&self, i: usize) -> Option<Rect> {
        let n = &self.nodes[i];
        let matrix = self.node_transform(i);
        let [x, y] = clip_window(n);
        let clipped = (x.is_some() || y.is_some()) && !self.clips_within_border_box(i);
        if (matrix.is_some() || clipped) && self.hands_on_transformed_overflow(i) {
            let shapes = clip_xforms(n, self.descendant_xforms(i)?);
            let bounds = if clipped {
                propagated_clip_bounds(n, shapes.iter().fold(n.border_box, |r, shape| union(r, shape.bounds())))
            } else {
                self.coverage_under(i, None)
            };
            return Some(match matrix {
                Some(m) => transformed_coverage(n, m, bounds, shapes).0,
                None => bounds,
            });
        }
        Some(self.coverage_under(i, matrix))
    }

    /// Rebuild the exact shapes emitted by a non-scrolling box under another transform.
    /// Transformed children suppress the flow-height contribution. A float's margins and
    /// the cap on hung inline whitespace still need the original layout fragments.
    fn descendant_xforms(&self, i: usize) -> Option<Vec<Xform>> {
        let node = &self.nodes[i];
        let mut items = Vec::new();
        if node.style.box_style.is_scroll_container() { return Some(items); }
        let mut plain = node.lines.iter().fold(node.padding_box, |r, line| union(r, line.rect));
        for &c in &node.children {
            if self.is_viewport_fixed(c) { continue; }
            let n = &self.nodes[c];
            if n.content == PaintContent::Inline || (!n.style.is_out_of_flow() && n.style.box_style.float != makepad_web_css::Float::None) {
                return None;
            }
            let descendants = self.descendant_xforms(c)?;
            let transformed = !descendants.is_empty();
            let descendants = clip_xforms(n, descendants);
            if let Some(m) = self.node_transform(c) {
                items.extend(transformed_coverage(n, m, self.coverage_under(c, None), descendants).1);
            } else if transformed {
                plain = union(plain, n.border_box);
                items.extend(descendants);
            } else {
                plain = union(plain, self.coverage_under(c, None));
            }
        }
        if !items.is_empty() {
            items.push(Xform::Rect([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], plain));
        }
        Some(items)
    }

    /// A clipped stack of positioned layers has no flow bounds to add.
    /// One ordinary block at the content origin is also exact: its margin
    /// box and flow height both fit inside the scrollport, even if an
    /// absolutely positioned descendant overflows it.
    pub fn scroll_flow_fits(&self, b: usize) -> bool {
        use makepad_web_css::{Clear, Float};
        let n = &self.nodes[b];
        let bs = &n.style.box_style;
        if !bs.is_scroll_container() || !matches!(bs.display, Display::Block | Display::FlowRoot)
            || n.content != PaintContent::Box || n.fragment_count > 1 || n.flags & FLAG_FIELDSET != 0
            || n.padding_box != n.content_box || !n.lines.is_empty() || !n.column_boxes().is_empty()
            || n.style.inherited.writing_mode().is_vertical() || bs.has_block_step()
            || crate::align_util::has_block_align_content(bs) || self.floats_in_bfc(b).next().is_some()
        { return false; }
        let mut flow = n.children.iter().map(|&i| &self.nodes[i]).filter(|c| !c.style.is_out_of_flow());
        let Some(c) = flow.next() else { return true };
        let cb = &c.style.box_style;
        let inset = &cb.pos.inset;
        flow.next().is_none() && c.content == PaintContent::Box && c.fragment_count <= 1
            && matches!(cb.display, Display::Block | Display::FlowRoot)
            && cb.float == Float::None && cb.clear == Clear::None && c.adjoining_margins().is_none()
            && (cb.position == Position::Static || cb.position == Position::Relative
                && [&inset.left, &inset.right, &inset.top, &inset.bottom].into_iter().all(|v| v.is_auto()))
            && [&cb.margin.left, &cb.margin.right, &cb.margin.top, &cb.margin.bottom].into_iter()
                .all(|v| v.resolve(n.content_box.width) == Some(0.))
            && c.border_box.x == n.content_box.x && c.border_box.y == n.content_box.y
            && c.border_box.width <= n.content_box.width && c.border_box.height <= n.content_box.height
    }

    /// The overflow [`flatten`] gives box `b` from its lines and children as they now stand, so
    /// a transform patched below keeps it exact; `None` when the fold needs an input only layout
    /// holds: the flow height (no child transformed), flow margins (an in-flow float, a scroll
    /// container's untransformed in-flow child, its padding), hung whitespace, or a transformed
    /// descendant's exact coverage under a clip wider than the border box.
    /// `child_transformed`: a child of `b` is known to hand on a transformed descendant's coverage.
    /// O(children), plus the subtree of a transformed or clipping child.
    pub fn refold_overflow(&self, b: usize, child_transformed: bool) -> Option<Rect> {
        let node = &self.nodes[b];
        let (padding_box, content_box) = (node.padding_box, node.content_rect());
        let self_scroll = node.style.box_style.is_scroll_container();
        let (neg_x, neg_y) = if self_scroll { scroll_overflow_neg(&node.style) } else { (false, false) };
        if node.marker().is_some() || node.marker_image().is_some() || !node.column_boxes().is_empty() {
            return None;
        }
        let (mut inflow_l, mut inflow_r) = (content_box.right(), content_box.x);
        let (mut inflow_t, mut inflow_b) = (content_box.bottom(), content_box.y);
        let mut has_inflow = false;
        let mut any_transformed = child_transformed;
        let mut overflow = padding_box;
        let mut line_right = f32::NEG_INFINITY;
        for line in &node.lines {
            overflow = union(overflow, line.rect);
            line_right = line_right.max(line.rect.right());
            if self_scroll {
                has_inflow = true;
                inflow_l = inflow_l.min(line.rect.x);
                inflow_r = inflow_r.max(line.rect.right());
                inflow_t = inflow_t.min(line.rect.y);
                inflow_b = inflow_b.max(line.rect.bottom());
            }
        }
        for &c in &node.children {
            let n = &self.nodes[c];
            if self.is_viewport_fixed(c) || (self_scroll && n.content == PaintContent::Inline) {
                continue;
            }
            let bs = &n.style.box_style;
            let is_inflow = !n.style.is_out_of_flow();
            if is_inflow && bs.float != makepad_web_css::Float::None {
                return None;
            }
            let [clip_x, clip_y] = clip_window(n).map(|axis| axis.is_some());
            let matrix = self.node_transform(c);
            any_transformed |= matrix.is_some();
            // Layout caps an inline box's coverage at its line's hung edge, never inside a line.
            let plain = union(n.border_box, n.overflow_rect);
            if n.content == PaintContent::Inline && (plain.right() > line_right || plain.height <= 0.0 || clip_x || clip_y) {
                return None;
            }
            let covered = self.exact_coverage(c)?;
            if self_scroll {
                if is_inflow && matrix.is_none() && (covered.width > 0.0 || covered.height > 0.0)
                    && !self.scroll_flow_fits(b) {
                    return None;
                }
                let outside_x = if !neg_x {
                    (covered.width > 0.0 && covered.right() <= padding_box.x) || covered.right() < padding_box.x
                } else {
                    (covered.width > 0.0 && covered.x >= padding_box.right()) || covered.x > padding_box.right()
                };
                let outside_y = if !neg_y {
                    (covered.height > 0.0 && covered.bottom() <= padding_box.y) || covered.bottom() < padding_box.y
                } else {
                    (covered.height > 0.0 && covered.y >= padding_box.bottom()) || covered.y > padding_box.bottom()
                };
                if outside_x || outside_y {
                    continue;
                }
                if is_inflow && matrix.is_some() && (covered.width > 0.0 || covered.height > 0.0) {
                    has_inflow = true;
                    inflow_l = inflow_l.min(covered.x);
                    inflow_r = inflow_r.max(covered.right());
                    inflow_t = inflow_t.min(covered.y);
                    inflow_b = inflow_b.max(covered.bottom());
                }
            }
            overflow = union(overflow, covered);
        }
        if !any_transformed {
            return None;
        }
        if self_scroll && has_inflow {
            // Layout pads the inflow bounds with the resolved padding; only zero is known here.
            if node.style.box_style.padding != Default::default() {
                return None;
            }
            let x = if neg_x { overflow.x.min(inflow_l) } else { overflow.x };
            let r = if !neg_x { overflow.right().max(inflow_r + 0.0) } else { overflow.right() };
            let y = if neg_y { overflow.y.min(inflow_t) } else { overflow.y };
            let b = if !neg_y { overflow.bottom().max(inflow_b + 0.0) } else { overflow.bottom() };
            overflow = Rect::new(x, y, (r - x).max(0.0), (b - y).max(0.0));
        }
        if self_scroll {
            let left = if neg_x { overflow.x } else { padding_box.x };
            let right = if neg_x { padding_box.right() } else { overflow.right() };
            let top = if neg_y { overflow.y } else { padding_box.y };
            let bottom = if neg_y { padding_box.bottom() } else { overflow.bottom() };
            overflow = Rect::new(left, top, right - left, bottom - top);
        }
        Some(overflow)
    }
}

/// Turns the fragment tree into the output tree, in document coordinates.
#[cfg(test)]
pub(crate) fn flatten(root: Frag<'_>, viewport: Size, font_table: Vec<FontSpec>) -> PaintableTree {
    flatten_pass(root, viewport, Point::ZERO, font_table, &mut None, 0)
}

pub(crate) fn flatten_pass(root: Frag<'_>, viewport: Size, origin: Point, font_table: Vec<FontSpec>,
    frame: &mut Option<Box<Frame<'_>>>, orders: usize) -> PaintableTree {
    let mut tree = PaintableTree::empty(viewport);
    tree.viewport_origin = origin;
    // The box builder already counted document order, including pruned
    // spans. Fragmented boxes can still produce more than one slot.
    tree.nodes.reserve(orders);
    tree.index.reserve(orders);
    tree.font_table = font_table;
    let margin = root.margin;
    let mut stacking_parents = Vec::new();
    if let Some(frame) = frame {
        frame.next.local.reserve(orders);
        if let Some(prev) = frame.prev {
            frame.next.offsets.reserve(prev.cache.offsets.len());
        }
        frame.next.entries.reserve(frame.plan.len());
    }
    emit(root, origin, &mut tree, &mut stacking_parents, frame);
    if !stacking_parents.is_empty() {
        let mut order_to_idx = HashMap::with_capacity(tree.nodes.len());
        for (i, node) in tree.nodes.iter().enumerate() {
            // An anonymous table continuation can share its ancestor's order.
            order_to_idx.entry(node.tree_order).or_insert(i);
        }
        for (i, order) in stacking_parents {
            tree.nodes[i].set_stacking_parent(order_to_idx.get(&order).copied());
        }
    }
    tree.index_scroll_tries();
    tree.refresh_content_size(margin);
    tree
}

impl PaintableTree {
    pub(crate) fn refresh_content_size(&mut self, margin: EdgeSizes) {
        let Some(root) = self.nodes.first() else { return };
        let viewport = self.viewport;
        let origin = self.viewport_origin;
        let extent = union(root.border_box, root.overflow_rect);
        let (neg_x, neg_y) = scroll_overflow_neg(&root.style);
        // A left or top gutter shifts the scrollport along with the boxes.
        let width = if neg_x { viewport.width + origin.x - extent.x.min(root.border_box.x - margin.left).min(origin.x) }
            else { extent.right().max(root.border_box.right() + margin.right) - origin.x };
        let height = if neg_y { viewport.height + origin.y - extent.y.min(root.border_box.y - margin.top).min(origin.y) }
            else { extent.bottom().max(root.border_box.bottom() + margin.bottom) - origin.y };
        self.content_size = Size::new(width.max(0.0), height.max(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::Overflow;

    #[test]
    fn fragment_marker_and_columns_use_their_own_origins() {
        use makepad_web_types::{BorderStyle, ImageHandle, PictureRef};
        let mut f = Frag::bare(None, 0, Default::default());
        f.pos = Point::new(13., 17.);
        f.border.left = 2.;
        f.border.top = 3.;
        f.padding.left = 5.;
        f.padding.top = 7.;
        let rect = Rect::new(-1., 4., 8., 9.);
        let image = PictureRef::Image(ImageHandle(1));
        f.marker_image = Some((image, rect));
        f.column_boxes.push(rect);
        f.column_rules.push(CollapsedSeg { rect, horizontal: false, style: BorderStyle::Solid, color: Color::BLACK });
        let tree = flatten(f, Size::ZERO, vec![]);
        let node = &tree.nodes[0];
        assert_eq!(node.marker_image(), Some((image, Rect::new(12., 21., 8., 9.))));
        assert_eq!(node.column_boxes(), [Rect::new(19., 31., 8., 9.)]);
        assert_eq!(node.column_rules()[0].rect, node.column_boxes()[0]);
    }

    #[test]
    fn overflow_propagates_on_each_visible_axis() {
        for (x, y, expected) in [(Overflow::Clip, Overflow::Visible, Size::new(100., 200.)),
                                 (Overflow::Visible, Overflow::Clip, Size::new(200., 100.))] {
            let style = ComputedStyle::default();
            let mut root = Frag::bare(None, 0, Arc::new(style.clone()));
            let mut leaf = Frag::bare(None, 2, Arc::new(style.clone()));
            let mut clip_style = style;
            (clip_style.box_style.overflow_x, clip_style.box_style.overflow_y) = (x, y);
            let mut clip = Frag::bare(None, 1, Arc::new(clip_style));
            clip.size = Size::new(100., 100.);
            leaf.size = Size::new(200., 200.);
            clip.children.push(leaf);
            root.children.push(clip);
            assert_eq!(flatten(root, Size::ZERO, Vec::new()).content_size, expected);
        }
    }
}

#[cfg(test)]
mod scroll_tests {
    use super::*;
    use makepad_web_css::{Direction, FlexDirection, Overflow, PropId};

    #[test]
    fn scroller_reaches_trailing_margin_in_shared_block_flow() {
        use crate::{compute_layout, LayoutInputNode};
        use makepad_web_css::LengthOrAuto;
        use makepad_web_types::FixedTextMeasurer;
        let mut block = ComputedStyle::default().anonymous_block();
        block.box_style.height = LengthOrAuto::px(80.);
        let filler = LayoutInputNode::element(2, "div", block.clone(), vec![]);
        let mut last = block.clone();
        last.box_style.height = LengthOrAuto::px(10.);
        last.box_style.margin.top = LengthOrAuto::px(15.);
        last.box_style.margin.bottom = LengthOrAuto::px(25.);
        let last = LayoutInputNode::element(3, "div", last, vec![]);
        let child = LayoutInputNode::element(1, "div", block.clone(), vec![filler, last]);
        block.box_style.overflow_x = Overflow::Hidden;
        block.box_style.overflow_y = Overflow::Hidden;
        let root = LayoutInputNode::element(0, "div", block, vec![child]);
        let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
        assert_eq!(tree.root().unwrap().scroll_size().height, 130.);
        assert_eq!(tree.root().unwrap().max_scroll().y, 50.);
    }

    #[test]
    fn nested_trailing_margin_does_not_inflate_flex_scroll_height() {
        use crate::{compute_layout, LayoutInputNode};
        use makepad_web_css::LengthOrAuto;
        use makepad_web_types::FixedTextMeasurer;
        let mut item = ComputedStyle::default().anonymous_block();
        item.box_style.height = LengthOrAuto::px(20.);
        item.box_style.margin.top = LengthOrAuto::px(20.);
        item.box_style.margin.bottom = LengthOrAuto::px(20.);
        for overflow in [Overflow::Visible, Overflow::Hidden] {
            let mut flex = ComputedStyle::default();
            flex.box_style.display = Display::Flex;
            flex.box_style.overflow_x = overflow;
            flex.box_style.overflow_y = overflow;
            let leaf = LayoutInputNode::element(2, "div", item.clone(), vec![]);
            let child = LayoutInputNode::element(1, "div", item.clone(), vec![leaf]);
            let root = LayoutInputNode::element(0, "div", flex, vec![child]);
            let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
            assert_eq!(tree.root().unwrap().scroll_size().height, 60., "{overflow:?}");
        }
    }

    #[test]
    fn overflow_pads_direct_children_but_not_escaping_descendants() {
        let bare = || Frag::bare(None, 0, Arc::new(ComputedStyle::default().anonymous_block()));
        for nested in [false, true] {
            let mut root = bare();
            root.padding = EdgeSizes::all(5.);
            root.size = Size::new(50., 50.);
            let mut child = bare();
            child.pos = Point::new(5., 5.);
            child.size = Size::new(80., 90.);
            if nested {
                let mut leaf = bare();
                leaf.size = child.size;
                child.size = Size::new(20., 20.);
                // A flow root's internal trailing margin stays inside its BFC.
                Arc::make_mut(&mut child.style).box_style.display = Display::FlowRoot;
                child.flow_height = 110.;
                child.children.push(leaf);
            }
            root.children.push(child);
            let tree = flatten(root, Size::ZERO, Vec::new());
            let expected = if nested { Size::new(85., 95.) } else { Size::new(90., 100.) };
            assert_eq!(tree.root().unwrap().scroll_size(), expected);
            assert_eq!(tree.root().unwrap().overflow_rect, Rect::new(0., 0., 85., 95.));
        }
    }

    /// CSS Overflow 3 §2.2: a scroll container joins its children's border boxes with
    /// their margin boxes grown by its end padding, so negative margins pull the
    /// margin-box term in and the border box decides.
    #[test]
    fn scroll_size_counts_negative_margins_in_the_padded_margin_box() {
        use crate::{compute_layout, LayoutInputNode};
        use makepad_web_css::{LengthOrAuto, LengthPercentage};
        use makepad_web_types::FixedTextMeasurer;
        let px = LengthOrAuto::px;
        for (display, dir, expected) in [
            (Display::FlowRoot, Direction::Ltr, Size::new(216., 201.)),
            (Display::FlowRoot, Direction::Rtl, Size::new(204., 201.)),
            (Display::Flex, Direction::Ltr, Size::new(196., 201.)),
        ] {
            let mut inner = ComputedStyle::default();
            inner.box_style.display = Display::Block;
            inner.box_style.width = px(300.);
            inner.box_style.height = px(300.);
            for m in [&mut inner.box_style.margin.top, &mut inner.box_style.margin.right,
                &mut inner.box_style.margin.bottom, &mut inner.box_style.margin.left] {
                *m = px(-100.);
            }
            let mut s = ComputedStyle::default();
            Arc::make_mut(&mut s.inherited).direction = dir;
            let bs = &mut s.box_style;
            bs.display = display;
            bs.width = px(80.);
            bs.height = px(80.);
            bs.overflow_x = Overflow::Hidden;
            bs.overflow_y = Overflow::Hidden;
            bs.padding.top = LengthPercentage::Px(1.);
            bs.padding.right = LengthPercentage::Px(4.);
            bs.padding.bottom = LengthPercentage::Px(8.);
            bs.padding.left = LengthPercentage::Px(16.);
            let root = LayoutInputNode::element(0, "div", s, vec![LayoutInputNode::element(1, "div", inner, vec![])]);
            let tree = compute_layout(&root, Size::new(400., 400.), &mut FixedTextMeasurer);
            assert_eq!(tree.find(LayoutNodeId(0)).unwrap().scroll_size(), expected, "{display:?} {dir:?}");
        }
    }

    #[test]
    fn paintable_overflow_rect_rtl_and_vertical_rl_scroll_origin() {
        for (dir, mode, flex, expected) in [
            (Direction::Rtl, "horizontal-tb", None, Point::new(-40., 60.)),
            (Direction::Ltr, "vertical-rl", None, Point::new(-40., 60.)),
            (Direction::Rtl, "vertical-rl", None, Point::new(-40., -20.)),
            (Direction::Rtl, "horizontal-tb", Some(FlexDirection::RowReverse), Point::new(50., 60.)),
            (Direction::Ltr, "vertical-rl", Some(FlexDirection::RowReverse), Point::new(-40., -20.)),
        ] {
            let mut s = ComputedStyle::default();
            let inherited = Arc::make_mut(&mut s.inherited);
            inherited.direction = dir;
            let ext = inherited.ext.get_or_insert_with(Default::default);
            Arc::make_mut(ext).set_extra(PropId::WritingMode, Some(mode.into()));
            s.box_style.overflow_x = Overflow::Auto;
            s.box_style.overflow_y = Overflow::Auto;
            if let Some(fd) = flex {
                s.box_style.display = Display::Flex;
                s.box_style.flex_direction = fd;
            }
            let id = LayoutNodeId(1);
            let mut root = Frag::bare(Some(id), 0, Arc::new(s));
            root.size = Size::new(100., 100.);
            let mut child = Frag::bare(None, 1, Default::default());
            child.pos = Point::new(-40., -20.);
            child.size = Size::new(190., 180.);
            root.children.push(child);
            let mut tree = flatten(root, Size::new(200., 200.), vec![]);
            let node = tree.find(id).unwrap();
            assert_eq!(node.overflow_rect, Rect::new(expected.x.min(0.), expected.y.min(0.),
                100. + expected.x.abs(), 100. + expected.y.abs()), "{mode} {dir:?} {flex:?}");
            let beyond = Point::new(expected.x * 2., expected.y * 2.);
            assert_eq!(tree.set_scroll_offset(id, beyond), Some(expected));
            assert_eq!(tree.set_scroll_offset(id, Point::new(-beyond.x, -beyond.y)), Some(Point::ZERO));
        }
    }
}
