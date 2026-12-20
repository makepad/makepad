#![forbid(unsafe_code)]
//! Inline ancestry of line items.
//!
//! The boxes that enclose a line item come from the layout tree
//! ([`PaintNode::inline_parent_id`](makepad_web_layout::PaintNode)), never from where the items
//! sit on the line. Empty boxes, zero-advance runs and fractional edges therefore cannot nest an
//! item in the wrong box. Every lookup is a hash probe, so one pass over a block's lines costs
//! O(items + boxes × effect depth).

use makepad_web_css::{Direction, WritingMode};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintableTree};
use makepad_web_types::Rect;
use makepad_web_css::FastMap;

/// The inline boxes of one block container's lines.
pub(crate) struct Ancestry<'a> {
    tree: &'a PaintableTree,
    block: usize,
    /// The fragment of each inline box among `block`'s children: a box fragmented across columns
    /// has one per column block, and its items name this block's fragment.
    boxes: FastMap<LayoutNodeId, usize>,
}

impl<'a> Ancestry<'a> {
    pub(crate) fn new(tree: &'a PaintableTree, block: usize) -> Self {
        let mut boxes = FastMap::default();
        for &c in &tree.nodes[block].children {
            let n = &tree.nodes[c];
            if let (true, Some(id)) = (n.content == PaintContent::Inline, n.id) {
                boxes.entry(id).or_insert(c);
            }
        }
        Self { tree, block, boxes }
    }

    /// The inline box enclosing node `x`. A missing or dangling id ends the chain.
    pub(crate) fn parent(&self, x: usize) -> Option<usize> {
        let id = self.tree.nodes[x].inline_parent_id?;
        let p = self.boxes.get(&id).copied().or_else(|| self.tree.index_of(id))?;
        (p != x && self.tree.nodes[p].content == PaintContent::Inline).then_some(p)
    }

    /// The one node that stands for inline box `x` in this block: a wrapped box's decoration
    /// piece on a later line is a node of its own with the box's id, and groups with the box.
    pub(crate) fn canon(&self, x: usize) -> usize {
        let n = &self.tree.nodes[x];
        match (n.content == PaintContent::Inline, n.id) {
            (true, Some(id)) => self.boxes.get(&id).copied().unwrap_or(x),
            _ => x,
        }
    }

    /// The innermost inline box an item belongs to: an inline box's own decoration item belongs
    /// to that box, a text run to the box whose style it has, an atomic inline to its parent box.
    pub(crate) fn start(&self, item: &LineItem) -> Option<usize> {
        match item {
            LineItem::InlineBox { node, .. } => Some(self.canon(*node)),
            LineItem::Text(t) => {
                (t.owner != self.block && self.tree.nodes[t.owner].content == PaintContent::Inline).then(|| self.canon(t.owner))
            }
            LineItem::Atomic { node } => self.parent(*node),
        }
    }

    /// Whether inline box `node` encloses `item` (an inline box encloses its own decoration).
    pub(crate) fn encloses(&self, item: &LineItem, node: usize) -> bool {
        let node = self.canon(node);
        let mut at = self.start(item);
        for _ in 0..=self.tree.nodes[self.block].children.len() {
            match at {
                Some(x) if x == node => return true,
                Some(x) => at = self.parent(x),
                None => return false,
            }
        }
        false
    }

    /// For every line item of the block: the enclosing inline boxes that `keep` selects,
    /// outermost first. Each box's chain is built once, from its parent's. The same pass indexes
    /// every box's fragments on the lines ([`Chains::fragments`]).
    pub(crate) fn chains(&self, keep: &dyn Fn(usize) -> bool) -> Chains {
        let mut memo: FastMap<usize, Vec<usize>> = FastMap::default();
        let mut frags: FastMap<BoxKey, Vec<(usize, usize, Rect)>> = FastMap::default();
        let mut first: FastMap<BoxKey, usize> = FastMap::default();
        let limit = self.tree.nodes[self.block].children.len() + 1;
        let lines = &self.tree.nodes[self.block].lines;
        let items = lines.iter().enumerate().map(|(l, line)| line.items.iter().enumerate().map(|(i, it)| {
            if let LineItem::InlineBox { node, rect } = it {
                let key = box_key(self.tree, *node);
                first.entry(key).or_insert(*node);
                frags.entry(key).or_default().push((l, i, *rect));
            }
            match self.start(it) {
                Some(x) => self.box_chain(x, keep, &mut memo, limit),
                None => Vec::new(),
            }
        }).collect()).collect();
        // A sliced mask's positioning boxes, once per box: O(its fragments).
        let origins = frags.iter().filter_map(|(key, all)| {
            let node = &self.tree.nodes[first[key]];
            (all.len() > 1 && node.style.box_style.mask().is_some()).then(|| {
                probe(all.len());
                let mode = crate::text_orient::line_mode(self.tree, self.block, &lines[all[0].0].items);
                let stitched: Vec<(usize, Rect)> = all.iter().map(|f| (f.0, f.2)).collect();
                (*key, sliced_origins(mode, node.style.inherited.direction, &stitched))
            })
        }).collect();
        Chains { items, frags, origins }
    }

    fn box_chain(&self, x: usize, keep: &dyn Fn(usize) -> bool, memo: &mut FastMap<usize, Vec<usize>>, limit: usize) -> Vec<usize> {
        let mut path = Vec::new();
        let mut at = Some(x);
        let mut chain = Vec::new();
        while let Some(y) = at {
            if let Some(c) = memo.get(&y) {
                chain = c.clone();
                break;
            }
            if path.len() >= limit {
                break;
            }
            path.push(y);
            at = self.parent(y);
        }
        for &y in path.iter().rev() {
            if keep(y) {
                chain.push(y);
            }
            memo.insert(y, chain.clone());
        }
        chain
    }
}

/// Per line, per item: selected enclosing inline boxes, outermost first (the dereferenced
/// vector); and every inline box's fragments on the lines, indexed once with the chains so that
/// a group finds its own in O(its fragments), not O(the block's items).
#[derive(Default)]
pub(crate) struct Chains {
    items: Vec<Vec<Vec<usize>>>,
    frags: FastMap<BoxKey, Vec<(usize, usize, Rect)>>,
    /// Per box with a mask over more than one fragment: each fragment's mask positioning box
    /// ([`sliced_origins`]), in the order of its fragments.
    origins: FastMap<BoxKey, Vec<Rect>>,
}

#[cfg(test)]
thread_local! {
    /// Fragments and members the grouping helpers visit on this thread: the work a paint walk
    /// spends on fragmented boxes, which tests hold to linear.
    pub(crate) static PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn probe(_n: usize) {
    #[cfg(test)]
    PROBES.with(|p| p.set(p.get() + _n));
}

/// An inline box and its decoration pieces share their layout id ([`same_box`]); a box without
/// one is only itself.
type BoxKey = Result<LayoutNodeId, usize>;

fn box_key(tree: &PaintableTree, x: usize) -> BoxKey {
    tree.nodes[x].id.ok_or(x)
}

impl std::ops::Deref for Chains {
    type Target = Vec<Vec<Vec<usize>>>;
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl Chains {
    /// Chains without a fragment index, for tests of the grouping alone.
    #[cfg(test)]
    pub(crate) fn of(items: Vec<Vec<Vec<usize>>>) -> Self {
        Self { items, ..Default::default() }
    }

    /// Every fragment of inline box `u` (its decoration pieces included) on the block's lines,
    /// in line order: line, item and rectangle.
    pub(crate) fn fragments(&self, tree: &PaintableTree, u: usize) -> &[(usize, usize, Rect)] {
        self.frags.get(&box_key(tree, u)).map_or(&[], Vec::as_slice)
    }

    /// The fragments of `u` a group over `list` (sorted members) can meet: from the first on
    /// the line of its first member through the first past its last member's line, which
    /// [`assign_members`] gives the members of a line without a fragment; all of them for an
    /// empty list. With the index of the first. A group a sliced outer box calls once per line
    /// thus costs O(its fragments on that line), not O(all of them).
    pub(crate) fn fragments_over(&self, tree: &PaintableTree, u: usize, list: &[(usize, usize)]) -> (usize, &[(usize, usize, Rect)]) {
        let all = self.fragments(tree, u);
        let (Some(first), Some(last)) = (list.first(), list.last()) else {
            probe(all.len());
            return (0, all);
        };
        let lo = all.partition_point(|f| f.0 < first.0);
        let hi = (all.partition_point(|f| f.0 <= last.0) + 1).min(all.len()).max(lo);
        probe(hi - lo);
        (lo, &all[lo..hi])
    }

    /// Each fragment's mask positioning box for a box with a mask over more than one fragment.
    pub(crate) fn origins(&self, tree: &PaintableTree, u: usize) -> &[Rect] {
        self.origins.get(&box_key(tree, u)).map_or(&[], Vec::as_slice)
    }
}

/// What paints after a group's flow in its stacking context: a nested hoisted box with its
/// members, or the `k`-th box reparented into the context at or above zero.
pub(crate) enum Later {
    Nested(usize, Vec<(usize, usize)>),
    Reparented(usize),
}

/// The nested hoisted boxes at or above zero (`nested`, one entry per piece a sliced box split
/// them into, in line order) and the boxes reparented into the context at or above zero
/// (`reparented`, in their paint order) as one z order: by z-index, then tree order, a box's
/// pieces keeping their line order and the reparented boxes theirs.
pub(crate) fn merge_later(tree: &PaintableTree, mut nested: Vec<(usize, Vec<(usize, usize)>)>, reparented: &[usize]) -> Vec<Later> {
    let key = |x: usize| (crate::stacking_order::z_of(tree, x), tree.nodes[x].tree_order);
    nested.sort_by_key(|e| key(e.0));
    let mut out = Vec::with_capacity(nested.len() + reparented.len());
    let mut k = 0;
    for (v, items) in nested {
        while k < reparented.len() && key(reparented[k]) < key(v) {
            out.push(Later::Reparented(k));
            k += 1;
        }
        out.push(Later::Nested(v, items));
    }
    out.extend((k..reparented.len()).map(Later::Reparented));
    out
}

/// Whether line item `(line, item)` of `block` is a decoration of inline box `u` ([`same_box`]).
pub(crate) fn own_decor(tree: &PaintableTree, block: usize, u: usize, (line, item): (usize, usize)) -> bool {
    matches!(tree.nodes[block].lines[line].items[item], LineItem::InlineBox { node, .. } if same_box(tree, node, u))
}

/// Whether paint node `a` is inline box `u` or one of its decoration pieces (same id).
pub(crate) fn same_box(tree: &PaintableTree, a: usize, u: usize) -> bool {
    a == u || (tree.nodes[u].id.is_some() && tree.nodes[a].id == tree.nodes[u].id
        && tree.nodes[a].content == PaintContent::Inline && tree.nodes[u].content == PaintContent::Inline)
}

/// The effect group of an item whose effectful or hoisted enclosing boxes are `chain`
/// (outermost first), as paint groups it ([`group_in`]).
pub(crate) fn group_of(tree: &PaintableTree, chain: &[usize]) -> Option<usize> {
    use crate::stacking_order::{has_inline_effects, is_hoisted_inline};
    group_in(chain, |u| is_hoisted_inline(tree, u), |u| has_inline_effects(&tree.nodes[u].style.box_style))
}

/// A hoisted (sticky) box paints in its own step of the block's stacking context only while no
/// effectful box encloses it, a hoisted one included: then the innermost such hoisted box groups
/// the item. Otherwise the outermost box does, and a hoisted box inside an effectful one paints
/// in that box's group (CSS 2.1 Appendix E: in the stacking context the effect establishes).
fn group_in(chain: &[usize], hoisted: impl Fn(usize) -> bool, effectful: impl Fn(usize) -> bool) -> Option<usize> {
    let mut own_step = None;
    for &u in chain {
        if hoisted(u) {
            own_step = Some(u);
        }
        if effectful(u) {
            break;
        }
    }
    own_step.or_else(|| chain.first().copied())
}

/// Whether hoisted (sticky) inline box `i` paints in the group of an effect box that encloses
/// it ([`group_of`]), not in a step of its own: some enclosing inline box, hoisted or not, is
/// effectful. Walks `i`'s inline ancestry; false for any other box.
pub(crate) fn in_effect_group(tree: &PaintableTree, i: usize) -> bool {
    use crate::stacking_order::{has_inline_effects, is_hoisted_inline};
    if !is_hoisted_inline(tree, i) {
        return false;
    }
    let mut at = tree.nodes[i].inline_parent_id.and_then(|id| tree.index_of(id));
    for _ in 0..tree.nodes.len() {
        let Some(a) = at.filter(|&a| tree.nodes[a].content == PaintContent::Inline) else { return false };
        if has_inline_effects(&tree.nodes[a].style.box_style) {
            return true;
        }
        at = tree.nodes[a].inline_parent_id.and_then(|id| tree.index_of(id)).filter(|&p| p != a);
    }
    false
}

/// Within the group of `u`, the nested group an item with `chain` paints in: the next effectful
/// box inside `u`, or `None` when `u` itself holds the item.
pub(crate) fn nested_in(chain: &[usize], u: usize) -> Option<usize> {
    let pos = chain.iter().position(|&x| x == u)?;
    chain.get(pos + 1).copied()
}

/// The members of `list` split by [`nested_in`]: each entry is `None` for an item `u` holds
/// itself or the nested group's box, in the order the group's first item appears, with the
/// group's items. A nested hoisted box (`z` gives its z-index) paints in `u`'s stacking context
/// in z order: those below zero before `u`'s flow content, the others after it. `u`'s own
/// decorations (`decor`) are its context's background: they paint before any below zero.
pub(crate) fn split_nested(chains: &Chains, u: usize, list: &[(usize, usize)], z: impl Fn(usize) -> Option<i32>,
    decor: impl Fn((usize, usize)) -> bool) -> Vec<(Option<usize>, Vec<(usize, usize)>)> {
    let mut out = split_in_order(chains, u, list);
    let key = |e: &(Option<usize>, Vec<(usize, usize)>)| e.0.and_then(&z);
    if out.iter().any(|e| key(e).is_some()) {
        let below = out.iter().any(|e| key(e).is_some_and(|z| z < 0));
        // Stable: equal z-indices keep document order, and flow content its own.
        out.sort_by_key(|e| match key(e) {
            None if below && e.0.is_none() && e.1.iter().all(|&it| decor(it)) => (0, 0),
            Some(z) if z < 0 => (1, z),
            None => (2, 0),
            Some(z) => (3, z),
        });
    }
    out
}

fn split_in_order(chains: &Chains, u: usize, list: &[(usize, usize)]) -> Vec<(Option<usize>, Vec<(usize, usize)>)> {
    let mut out: Vec<(Option<usize>, Vec<(usize, usize)>)> = Vec::new();
    let mut slot: FastMap<usize, usize> = FastMap::default();
    for &(l, i) in list {
        match chains.get(l).and_then(|c| c.get(i)).and_then(|c| nested_in(c, u)) {
            None => out.push((None, vec![(l, i)])),
            Some(v) => match slot.get(&v) {
                Some(&k) => out[k].1.push((l, i)),
                None => {
                    slot.insert(v, out.len());
                    out.push((Some(v), vec![(l, i)]));
                }
            },
        }
    }
    out
}

/// The members of `list` (line, item) each fragment of `frags` holds: a member on the line of one
/// fragment belongs to it; on a line where bidi reordering split the box, to the fragment that is
/// its own decoration, else the one its rectangle overlaps most along the line (the first on a tie).
/// A member on a line without a fragment goes with the next fragment, so nothing goes unpainted.
pub(crate) fn assign_members(tree: &PaintableTree, block: usize, frags: &[(usize, usize, Rect)], list: &[(usize, usize)])
    -> Vec<Vec<(usize, usize)>> {
    probe(frags.len() + list.len());
    let mut out = vec![Vec::new(); frags.len()];
    if frags.is_empty() {
        return out;
    }
    let lines = &tree.nodes[block].lines;
    for &(l, i) in list {
        let (lo, hi) = (frags.partition_point(|f| f.0 < l), frags.partition_point(|f| f.0 <= l));
        let k = if hi <= lo + 1 {
            lo.min(frags.len() - 1)
        } else if let Some(own) = (lo..hi).find(|&k| frags[k].1 == i) {
            own
        } else {
            let items = &lines[l].items;
            let rect = match &items[i] {
                LineItem::InlineBox { rect, .. } => *rect,
                LineItem::Text(t) => t.rect,
                LineItem::Atomic { node } => tree.nodes[*node].border_box,
            };
            let column = !matches!(crate::text_orient::line_mode(tree, block, items), None | Some(WritingMode::HorizontalTb));
            let along = |r: &Rect| if column { (r.y, r.bottom()) } else { (r.x, r.right()) };
            let (a0, a1) = along(&rect);
            let overlap = |k: usize| { let (f0, f1) = along(&frags[k].2); a1.min(f1) - a0.max(f0) };
            (lo..hi).fold(lo, |best, k| if overlap(k) > overlap(best) { k } else { best })
        };
        out[k].push((l, i));
    }
    out
}

/// The mask positioning box of each fragment of a sliced inline box (CSS Masking 1 §7,
/// `box-decoration-break: slice`): the fragments laid end to end from the box's inline start
/// along its line's inline axis — rightward or leftward on a horizontal line, down or up a
/// column, and up a `sideways-lr` column when `ltr`.
pub(crate) fn sliced_origins(mode: Option<WritingMode>, direction: Direction, frags: &[(usize, Rect)]) -> Vec<Rect> {
    let column = !matches!(mode, None | Some(WritingMode::HorizontalTb));
    let ltr = direction == Direction::Ltr;
    let backward = if mode == Some(WritingMode::SidewaysLr) { ltr } else { !ltr };
    let len = |r: &Rect| if column { r.height } else { r.width };
    let total: f32 = frags.iter().map(|(_, r)| len(r)).sum();
    let mut acc = 0.0f32;
    frags.iter().map(|(_, r)| {
        let o = match (column, backward) {
            (false, false) => Rect::new(r.x - acc, r.y, total, r.height),
            (false, true) => Rect::new(r.right() + acc - total, r.y, total, r.height),
            (true, false) => Rect::new(r.x, r.y - acc, r.width, total),
            (true, true) => Rect::new(r.x, r.bottom() + acc - total, r.width, total),
        };
        acc += len(r);
        o
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliced_origins_follow_the_inline_axis_and_direction() {
        let frags = [(0, Rect::new(10.0, 0.0, 20.0, 30.0)), (1, Rect::new(50.0, 40.0, 20.0, 10.0))];
        let h = sliced_origins(None, Direction::Ltr, &frags);
        assert_eq!(h, vec![Rect::new(10.0, 0.0, 40.0, 30.0), Rect::new(30.0, 40.0, 40.0, 10.0)], "horizontal ltr stitches rightward");
        let h_rtl = sliced_origins(None, Direction::Rtl, &frags);
        assert_eq!(h_rtl, vec![Rect::new(-10.0, 0.0, 40.0, 30.0), Rect::new(50.0, 40.0, 40.0, 10.0)], "horizontal rtl stitches leftward");
        let v = sliced_origins(Some(WritingMode::VerticalRl), Direction::Ltr, &frags);
        assert_eq!(v, vec![Rect::new(10.0, 0.0, 20.0, 40.0), Rect::new(50.0, 10.0, 20.0, 40.0)], "vertical-rl stitches down the columns");
        let up = sliced_origins(Some(WritingMode::SidewaysLr), Direction::Ltr, &frags);
        assert_eq!(up, vec![Rect::new(10.0, -10.0, 20.0, 40.0), Rect::new(50.0, 40.0, 20.0, 40.0)], "sideways-lr stitches up the columns");
    }

    #[test]
    fn groups_and_nesting_follow_the_chain() {
        // 7 and 8 are plain sticky boxes, 6 a sticky box with an effect, the others effect boxes.
        let hoisted = |u: usize| matches!(u, 6..=8);
        let effectful = |u: usize| !matches!(u, 7 | 8);
        assert_eq!(group_in(&[3, 5], hoisted, effectful), Some(3), "outermost effect box groups");
        assert_eq!(group_in(&[3, 7, 5], hoisted, effectful), Some(3), "a hoisted box inside an effect box paints in that box's group");
        assert_eq!(group_in(&[7, 5], hoisted, effectful), Some(7), "a hoisted box no effect box encloses paints in its own step");
        assert_eq!(group_in(&[7, 8, 5], hoisted, effectful), Some(8), "the innermost of the leading hoisted boxes");
        assert_eq!(group_in(&[6, 7], hoisted, effectful), Some(6), "a hoisted box inside a sticky effect box paints in its group");
        assert_eq!(group_in(&[7, 6, 8, 5], hoisted, effectful), Some(6), "the sticky effect box stops the hoisted lead");
        assert_eq!(group_in(&[], hoisted, effectful), None);
        assert_eq!(nested_in(&[3, 5, 9], 3), Some(5), "the next box inward nests");
        assert_eq!(nested_in(&[3, 5], 5), None, "the innermost box holds the item itself");
        let chains = Chains::of(vec![vec![vec![3], vec![3, 5], vec![3], vec![3, 5]]]);
        let split = split_nested(&chains, 3, &[(0, 0), (0, 1), (0, 2), (0, 3)], |_| None, |_| false);
        assert_eq!(split, vec![(None, vec![(0, 0)]), (Some(5), vec![(0, 1), (0, 3)]), (None, vec![(0, 2)])]);
        // A nested hoisted box paints after the flow content at z 0, before it below zero.
        let chains = Chains::of(vec![vec![vec![3, 7], vec![3], vec![3, 9], vec![3]]]);
        let z = |v: usize| [(7, 0), (9, -1)].iter().find(|e| e.0 == v).map(|e| e.1);
        let split = split_nested(&chains, 3, &[(0, 0), (0, 1), (0, 2), (0, 3)], z, |_| false);
        assert_eq!(split, vec![(Some(9), vec![(0, 2)]), (None, vec![(0, 1)]), (None, vec![(0, 3)]), (Some(7), vec![(0, 0)])]);
        // The group's own decoration (item 3) is its context's background: under the box below zero.
        let split = split_nested(&chains, 3, &[(0, 0), (0, 1), (0, 2), (0, 3)], z, |it| it == (0, 3));
        assert_eq!(split, vec![(None, vec![(0, 3)]), (Some(9), vec![(0, 2)]), (None, vec![(0, 1)]), (Some(7), vec![(0, 0)])]);
        let split = split_nested(&chains, 3, &[(0, 0), (0, 1), (0, 3)], z, |it| it == (0, 3));
        assert_eq!(split, vec![(None, vec![(0, 1)]), (None, vec![(0, 3)]), (Some(7), vec![(0, 0)])], "nothing below zero: flow order");
    }

    #[test]
    fn the_fragment_index_holds_each_decoration_once_and_finds_a_boxs_own_in_line_order() {
        use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto};
        use makepad_web_layout::{compute_layout, LayoutInputNode as Node};
        use makepad_web_types::{FixedTextMeasurer, Size};
        let style = |box_style| ComputedStyle { box_style, ..Default::default() };
        let inline = || style(BoxStyle { display: Display::Inline, ..Default::default() });
        // Many sibling spans in a narrow block: those without a break inside sit on one line,
        // the others wrap onto two.
        let n = 120;
        let spans = (0..n).map(|k| Node::element(10 + k, "span", inline(), vec![Node::text(1000 + k, if k % 2 == 0 { "ab cd" } else { "ab" })])).collect();
        let root = Node::element(1, "div", style(BoxStyle { display: Display::Block, width: LengthOrAuto::px(60.0), ..Default::default() }), spans);
        let tree = compute_layout(&root, Size::new(800.0, 600.0), &mut FixedTextMeasurer);
        let block = tree.index_of(LayoutNodeId(1)).unwrap();
        let chains = Ancestry::new(&tree, block).chains(&|_| true);
        let lines = &tree.nodes[block].lines;
        let decorations = lines.iter().flat_map(|l| &l.items).filter(|it| matches!(it, LineItem::InlineBox { .. })).count();
        assert_eq!(chains.frags.values().map(Vec::len).sum::<usize>(), decorations, "one pass indexes each decoration once");
        let mut wrapped = 0;
        let tree = &tree;
        for k in 0..n {
            let u = tree.index_of(LayoutNodeId(10 + k)).unwrap();
            let scan: Vec<(usize, usize, Rect)> = lines.iter().enumerate().flat_map(|(l, line)| line.items.iter().enumerate().filter_map(move |(i, it)| match it {
                LineItem::InlineBox { node, rect } if same_box(tree, *node, u) => Some((l, i, *rect)),
                _ => None,
            })).collect();
            assert_eq!(chains.fragments(tree, u), scan.as_slice(), "span {k}: its own fragments, as a scan of every line finds them");
            wrapped += usize::from(scan.len() > 1);
        }
        assert!(wrapped > 0 && wrapped < n as usize, "some spans wrap and some do not: {wrapped}");
    }

    #[test]
    fn nested_sliced_masks_take_linear_work_in_both_walks_and_both_hit_tests() {
        use makepad_web_css::{BackgroundImage, BoxStyle, ComputedStyle, Display, Gradient, GradientShape, GradientStopSpec, LengthOrAuto, MaskStyle};
        use makepad_web_layout::{compute_layout, LayoutInputNode as Node};
        use makepad_web_types::{Color, FixedTextMeasurer, Point, Size};
        use std::sync::Arc;
        let masked = || {
            let stop = |color| GradientStopSpec { color, pos: None, hint: None };
            let fade = BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg: 90.0 }, repeating: false,
                stops: vec![stop(Color::BLACK), stop(Color::TRANSPARENT)] });
            let mut box_style = BoxStyle { display: Display::Inline, ..Default::default() };
            box_style.fx_mut().mask = Some(Arc::new(MaskStyle { images: vec![fade], ..Default::default() }));
            ComputedStyle { box_style, ..Default::default() }
        };
        // A masked span inside another over `n` one-word lines: the outer slices its members by
        // line, so each walk meets the inner group once per line.
        let probes = |n: usize| {
            let words = vec!["ab"; n].join(" ");
            let block = ComputedStyle { box_style: BoxStyle { display: Display::Block, width: LengthOrAuto::px(1.0), ..Default::default() }, ..Default::default() };
            let root = Node::element(1, "div", block, vec![Node::element(2, "span", masked(), vec![Node::element(3, "span", masked(), vec![Node::text(4, &words)])])]);
            // A viewport that holds every line, so both walks and both hit tests reach them all.
            let all = Size::new(800.0, 100_000.0);
            let tree = compute_layout(&root, all, &mut FixedTextMeasurer);
            let block = tree.index_of(LayoutNodeId(1)).unwrap();
            let lines = &tree.nodes[block].lines;
            assert_eq!(lines.len(), n, "one word per line");
            let rect = lines[n / 2].items.iter().find_map(|it| match it { LineItem::Text(t) => Some(t.rect), _ => None }).unwrap();
            let p = Point::new(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
            let index = crate::PaintIndex::build(&tree);
            PROBES.with(|c| c.set(0));
            let full = crate::build_display_list(&tree, all);
            let windowed = crate::build_display_list_windowed(&tree, &index, all, Size::ZERO).list;
            let hits = (crate::hit_test(&tree, p).and_then(|h| h.text_node), crate::hit_test_indexed(&tree, &index, p).and_then(|h| h.text_node));
            assert_eq!(hits, (Some(LayoutNodeId(4)), Some(LayoutNodeId(4))), "both hit tests find the text");
            let runs = |l: &makepad_web_types::DisplayList| l.items.iter().filter(|i| matches!(i, makepad_web_types::DisplayItem::TextRun { .. })).count();
            assert_eq!((runs(&full), runs(&windowed)), (n, n), "both walks paint every line");
            PROBES.with(|c| c.get())
        };
        let (small, large) = (probes(100), probes(200));
        assert!(small >= 100, "the walks visit the fragments: {small}");
        assert!(large * 10 <= small * 22, "twice the lines cost about twice the work, not four times: {small} then {large}");
    }
}
