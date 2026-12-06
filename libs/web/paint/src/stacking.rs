//! Paint order (CSS 2.1 Appendix E) as a flat list of operations. The
//! painter turns the list into display items and the hit tester walks the
//! same list, so a hit is always the topmost thing painted.

use makepad_web_css::{forms_stacking_context, Display, Position};
use makepad_web_layout::{LineItem, PaintContent, PaintableTree};
use makepad_web_types::Rect;
use std::collections::HashMap;

/// Indices are into `PaintableTree::nodes`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Op {
    /// Everything but fixed boxes moves with the viewport's scroll offset.
    PushRootScroll,
    /// A fixed box: the viewport's scroll offset is undone.
    PushFixed,
    PushSticky(usize),
    PushTransform(usize),
    /// Clip to the padding box of a box that clips its overflow.
    PushClip(usize),
    /// Move by the scroll offset of a box.
    PushScroll(usize),
    PushOpacity(usize),
    PushFilter(usize),
    PushClipPath(usize),
    /// The mask of a box: its content up to the matching `Pop` is the masked group.
    PushMask(usize),
    /// The compositing group of a box that blends with what is under it.
    PushBlend(usize),
    /// The isolated group of a stacking context that holds a blending box.
    PushIsolate,
    /// Ends the innermost open `Push*`.
    Pop,
    /// Background, shadows and borders of a box.
    Decor(usize),
    TableEdges(usize),
    Outline { node: usize, rect: Rect },
    /// Background and borders of one line fragment of an inline box.
    InlineDecor { block: usize, line: usize, item: usize },
    Text { block: usize, line: usize, item: usize },
    Marker(usize),
    /// The content of a replaced box or form control.
    Content(usize),
}

struct Builder<'t> {
    tree: &'t PaintableTree,
    reparented: HashMap<usize, Vec<usize>>,
    ops: Vec<Op>,
    outlines: Vec<Op>,
}

impl<'t> Builder<'t> {
    /// True when the box forms a stacking context.
    fn is_context(&self, i: usize) -> bool {
        let n = &self.tree.nodes[i];
        let flex_or_grid = n.parent.is_some_and(|p| {
            matches!(self.tree.nodes[p].style.box_style.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
        });
        i == 0 || forms_stacking_context(&n.style, n.content == PaintContent::Inline, flex_or_grid)
    }

    /// True when the box is painted by its stacking context, in z order,
    /// instead of in the flow of its parent.
    fn is_hoisted(&self, i: usize) -> bool {
        let n = &self.tree.nodes[i];
        n.content != PaintContent::Inline
            && (n.style.box_style.position != Position::Static || self.is_context(i))
    }

    fn z(&self, i: usize) -> i32 {
        if self.is_context(i) {
            self.tree.nodes[i].style.box_style.z_index.unwrap_or(0)
        } else {
            0
        }
    }

    /// The hoisted boxes of the stacking context `i`, without those of
    /// the stacking contexts nested in it.
    fn collect(&self, i: usize, out: &mut Vec<usize>) {
        for &c in &self.tree.nodes[i].children {
            if self.tree.nodes[c].stacking_parent.is_some() {
                continue;
            }
            if self.is_hoisted(c) {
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
        if i == 0 || !n.style.box_style.clips_overflow() || matches!(n.content, PaintContent::Form(_)) {
            return 0;
        }
        self.ops.push(Op::PushClip(i));
        let max = n.max_scroll();
        if n.style.box_style.is_scroll_container()
            && (max.x > 0.0 || max.y > 0.0 || n.scroll_offset.x != 0.0 || n.scroll_offset.y != 0.0) {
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

    fn is_float(&self, i: usize) -> bool {
        let n = &self.tree.nodes[i];
        n.style.box_style.float != makepad_web_css::Float::None && !n.style.is_out_of_flow()
            && n.parent.is_some_and(|p| !matches!(self.tree.nodes[p].style.box_style.display,
                Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid))
    }

    fn floats(&mut self, i: usize) {
        for &c in &self.tree.nodes[i].children {
            if self.is_hoisted(c) { continue }
            if self.is_float(c) { self.paint(c, false) }
            else if self.tree.nodes[i].lines.is_empty() { self.clipped(c, |s| s.floats(c)) }
        }
    }

    /// Backgrounds and borders of the in-flow block descendants, in tree order.
    fn block_decor(&mut self, i: usize) {
        let tree = self.tree;
        if !tree.nodes[i].lines.is_empty() {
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

    /// Inline content of the box and of its in-flow block descendants:
    /// markers, replaced content, text, inline boxes and atomic inlines.
    fn inline_content(&mut self, i: usize) {
        let tree = self.tree;
        let n = &tree.nodes[i];
        if n.marker.is_some() {
            self.ops.push(Op::Marker(i));
        }
        if !matches!(n.content, PaintContent::Box | PaintContent::Inline) {
            self.ops.push(Op::Content(i));
        }
        for (line, l) in n.lines.iter().enumerate() {
            for (item, it) in l.items.iter().enumerate() {
                match it {
                    LineItem::InlineBox { node, rect } => {
                        self.ops.push(Op::InlineDecor { block: i, line, item });
                        self.queue_outline(*node, *rect);
                    }
                    LineItem::Text(_) => self.ops.push(Op::Text { block: i, line, item }),
                    LineItem::Atomic { node } => {
                        // An atomic inline paints as a whole, like a
                        // stacking context without z-ordered children.
                        if !self.is_hoisted(*node) {
                            self.paint(*node, false);
                        }
                    }
                }
            }
        }
        if !n.lines.is_empty() {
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

    /// Paints a hoisted box of the stacking context `root`, inside the
    /// clips of the boxes between the two.
    fn paint_hoisted(&mut self, root: usize, c: usize, shared_clip: bool) {
        let mut chain = Vec::new();
        let mut child = c;
        while let Some(a) = self.tree.nodes[child].parent {
            if a == root {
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
        let mut pushed = 0;
        for &a in chain.iter().rev() {
            // A CSS 2 `clip` forms no stacking context, yet clips every box inside it.
            if a != root && self.tree.nodes[a].style.box_style.legacy_clip().is_some() {
                self.ops.push(Op::PushClipPath(a));
                pushed += 1;
            }
            pushed += self.push_clip(a);
        }
        let real = self.is_context(c);
        self.paint(c, real);
        self.pop(pushed);
    }

    /// Paints box `i` and what it holds. With `real` it is a stacking
    /// context and paints its hoisted descendants in z order; without, they
    /// are left to the stacking context above.
    fn paint(&mut self, i: usize, real: bool) {
        let bs = &self.tree.nodes[i].style.box_style;
        // `backface-visibility: hidden` on a box turned away: it and what it contains go unpainted.
        if bs.backface_hidden && bs.backface_culled(self.tree.nodes[i].border_box) {
            return;
        }
        let frame = self.outlines.len();
        let mut pushed = 0;
        if i != 0 && self.tree.is_viewport_fixed(i) {
            self.ops.push(Op::PushFixed);
            pushed += 1;
        }
        if self.tree.sticky_offset(i) != makepad_web_types::Point::ZERO {
            self.ops.push(Op::PushSticky(i));
            pushed += 1;
        }
        if self.tree.node_transform(i).is_some() {
            self.ops.push(Op::PushTransform(i));
            pushed += 1;
        }
        // The effects of a box apply inside out: clip path, mask, opacity, filter, then its blend.
        if bs.mix_blend_mode != makepad_web_types::BlendMode::Normal {
            self.ops.push(Op::PushBlend(i));
            pushed += 1;
        }
        if !bs.filter.is_empty() {
            self.ops.push(Op::PushFilter(i));
            pushed += 1;
        }
        if bs.opacity < 1.0 {
            self.ops.push(Op::PushOpacity(i));
            pushed += 1;
        }
        if bs.mask().is_some() {
            self.ops.push(Op::PushMask(i));
            pushed += 1;
        }
        if bs.clip_path != makepad_web_css::ClipPath::None || bs.legacy_clip().is_some() {
            self.ops.push(Op::PushClipPath(i));
            pushed += 1;
        }
        let isolate = self.ops.len();
        self.ops.push(Op::Decor(i));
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
            hoisted.sort_by_key(|&c| (self.z(c), self.tree.nodes[c].tree_order));
            // A stacking context is an isolated group (Compositing 1 §9.1): a box blending in it
            // sees no further than its content. The root's group is the page, and a context that
            // blends has its own.
            let blends = |c: &usize| self.tree.nodes[*c].style.box_style.mix_blend_mode != makepad_web_types::BlendMode::Normal;
            if i != 0 && self.tree.nodes[i].style.box_style.mix_blend_mode == makepad_web_types::BlendMode::Normal
                && hoisted.iter().any(blends) {
                self.ops.insert(isolate, Op::PushIsolate);
                pushed += 1;
            }
        }
        // Usually one overflow clip covers every phase. With reparented
        // boxes, the containing-block walk selects the clip for each hoist.
        // Opacity and transforms still enclose the entire stacking context.
        let shared_clip = !real || !self.reparented.contains_key(&i);
        let shared = if shared_clip { self.push_clip(i) } else { 0 };
        let split = hoisted.iter().position(|&c| self.z(c) >= 0).unwrap_or(hoisted.len());
        for &c in &hoisted[..split] {
            self.paint_hoisted(i, c, shared_clip);
        }
        let flow_clip = if shared_clip { 0 } else { self.push_clip(i) };
        self.block_decor(i);
        self.floats(i);
        self.inline_content(i);
        if flow_clip > 0 { self.flush_outlines(frame); }
        self.pop(flow_clip);
        for &c in &hoisted[split..] {
            self.paint_hoisted(i, c, shared_clip);
        }
        self.flush_outlines(frame);
        self.pop(shared);
        self.queue_outline(i, self.tree.nodes[i].border_box);
        self.flush_outlines(frame);
        self.pop(pushed);
    }
}

/// The whole tree in paint order, back to front.
pub(crate) fn build_ops(tree: &PaintableTree) -> Vec<Op> {
    let mut reparented = HashMap::<usize, Vec<usize>>::new();
    for (i, n) in tree.nodes.iter().enumerate() {
        if let Some(sc) = n.stacking_parent {
            reparented.entry(sc).or_default().push(i);
        }
    }
    let mut b = Builder { tree, reparented, ops: Vec::new(), outlines: Vec::new() };
    if tree.nodes.is_empty() {
        return b.ops;
    }
    b.ops.push(Op::PushRootScroll);
    b.paint(0, true);
    b.ops.push(Op::Pop);
    b.ops
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BoxStyle, ComputedStyle, LengthOrAuto, Overflow};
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
}
