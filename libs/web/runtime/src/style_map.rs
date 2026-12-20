#![forbid(unsafe_code)]
//! `NodeId`-keyed computed styles, shared by `Arc`.
//!
//! Every holder of a style (the shown and base maps, the style sharing cache, a clone of a
//! map) shares one allocation: cloning a map or a style costs reference counts, never a
//! 300-byte `ComputedStyle` copy.
//!
//! A [`StyleMap`] picks its layout from its keys as they arrive. While at least a quarter of
//! the arena slots up to its highest key hold a style, it is a vector indexed by
//! `NodeId::index()` (one pointer per slot; a lookup is an index, iteration is in node
//! order). Otherwise it is a hash map, which costs O(styles) whatever the node ids: a frame's
//! elements (they live in the outer document's arena, far from slot 0), generated
//! pseudo-elements, animation bases and a worker's fragment of a parallel pass.
//!
//! Writers that only sometimes change a style test it read-only first and call
//! [`StyleMap::get_mut`] (which copies a shared style once) or [`StyleMap::rewrite_shared`]
//! (which rewrites each distinct style once and keeps it shared) only when they must.

use makepad_web_css::{ComputedStyle, FastMap, FastSet};
use makepad_web_dom::NodeId;
use std::collections::{hash_map, HashMap};
use std::num::NonZeroU32;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct StyleMap(Layout);

#[derive(Clone)]
enum Layout {
    /// Keyed by node; `span` is past the highest key's slot (or above it, after removals).
    Sparse { map: FastMap<NodeId, Arc<ComputedStyle>>, span: usize },
    /// Indexed by `NodeId::index()`; slot 0 (no node) stays empty.
    Dense { slots: Vec<Option<Arc<ComputedStyle>>>, len: usize },
}

/// A dense slot is one pointer.
const _: () = assert!(std::mem::size_of::<Option<Arc<ComputedStyle>>>() == std::mem::size_of::<usize>());
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Option<Arc<ComputedStyle>>>() == 8);

/// Keys all below this slot keep a map dense whatever their count (512 bytes on 64-bit).
const DENSE_MIN_SLOTS: usize = 64;

/// True when `count` styles over the slots below `span` suit the dense layout.
#[inline]
fn fits_dense(count: usize, span: usize) -> bool {
    span <= DENSE_MIN_SLOTS || count.saturating_mul(4) >= span
}

#[inline]
fn node_at(index: usize) -> NodeId {
    NodeId(NonZeroU32::new(index as u32).expect("slot 0 holds no style"))
}

impl Default for StyleMap {
    fn default() -> Self {
        // Small node ids can go straight into slots without first allocating a hash table.
        Self::with_capacity_for(0, 0)
    }
}

/// The iterator of one layout or the other.
pub(crate) enum Either<D, S> {
    Dense(D),
    Sparse(S),
}

impl<T, D: Iterator<Item = T>, S: Iterator<Item = T>> Iterator for Either<D, S> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<T> {
        match self {
            Self::Dense(d) => d.next(),
            Self::Sparse(s) => s.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Dense(d) => d.size_hint(),
            Self::Sparse(s) => s.size_hint(),
        }
    }
}

impl StyleMap {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// An empty map with room for `count` styles of nodes below arena slot `span`, in the
    /// layout they suit.
    pub(crate) fn with_capacity_for(count: usize, span: usize) -> Self {
        Self(if fits_dense(count, span) {
            Layout::Dense { slots: Vec::with_capacity(span), len: 0 }
        } else {
            Layout::Sparse { map: FastMap::with_capacity_and_hasher(count, Default::default()), span: 0 }
        })
    }

    #[inline]
    pub(crate) fn get(&self, node: &NodeId) -> Option<&ComputedStyle> {
        self.get_arc(node).map(|s| &**s)
    }

    #[inline]
    pub(crate) fn get_arc(&self, node: &NodeId) -> Option<&Arc<ComputedStyle>> {
        match &self.0 {
            Layout::Dense { slots, .. } => slots.get(node.index())?.as_ref(),
            Layout::Sparse { map, .. } => map.get(node),
        }
    }

    /// The style to change in place, copied first only while another holder shares it.
    #[inline]
    pub(crate) fn get_mut(&mut self, node: &NodeId) -> Option<&mut ComputedStyle> {
        self.get_arc_mut(node).map(Arc::make_mut)
    }

    #[inline]
    pub(crate) fn get_arc_mut(&mut self, node: &NodeId) -> Option<&mut Arc<ComputedStyle>> {
        match &mut self.0 {
            Layout::Dense { slots, .. } => slots.get_mut(node.index())?.as_mut(),
            Layout::Sparse { map, .. } => map.get_mut(node),
        }
    }

    #[inline]
    pub(crate) fn contains_key(&self, node: &NodeId) -> bool {
        self.get_arc(node).is_some()
    }

    pub(crate) fn insert(&mut self, node: NodeId, style: ComputedStyle) -> Option<Arc<ComputedStyle>> {
        self.insert_arc(node, Arc::new(style))
    }

    /// Inserts `style`, moving the map to the other layout when its keys stop (or start)
    /// suiting this one. A dense map grows within its capacity freely.
    pub(crate) fn insert_arc(&mut self, node: NodeId, style: Arc<ComputedStyle>) -> Option<Arc<ComputedStyle>> {
        let i = node.index();
        match &mut self.0 {
            Layout::Dense { slots, len } if i < slots.len() => {
                let old = slots[i].replace(style);
                *len += usize::from(old.is_none());
                old
            }
            Layout::Dense { slots, len } if i < slots.capacity() || fits_dense(*len + 1, i + 1) => {
                slots.resize(i + 1, None);
                slots[i] = Some(style);
                *len += 1;
                None
            }
            Layout::Dense { .. } => {
                self.relayout(false);
                self.insert_arc(node, style)
            }
            Layout::Sparse { map, span } => {
                *span = (*span).max(i + 1);
                let old = map.insert(node, style);
                if old.is_none() && fits_dense(map.len(), *span) {
                    self.relayout(true);
                }
                old
            }
        }
    }

    /// Moves every style into the dense or the sparse layout: O(styles + span).
    fn relayout(&mut self, dense: bool) {
        let (span, len) = (self.span(), self.len());
        let entries = std::mem::take(self).into_iter();
        self.0 = if dense {
            let mut slots = vec![None; span];
            entries.for_each(|(n, s)| slots[n.index()] = Some(s));
            Layout::Dense { slots, len }
        } else {
            Layout::Sparse { map: entries.collect(), span }
        };
    }

    pub(crate) fn remove(&mut self, node: &NodeId) -> Option<Arc<ComputedStyle>> {
        match &mut self.0 {
            Layout::Dense { slots, len } => {
                let old = slots.get_mut(node.index())?.take();
                *len -= usize::from(old.is_some());
                old
            }
            Layout::Sparse { map, .. } => map.remove(node),
        }
    }

    /// Drops the styles of `freed`, reading the smaller of the two.
    pub(crate) fn forget(&mut self, freed: &FastSet<NodeId>) {
        match &mut self.0 {
            Layout::Sparse { map, .. } if map.len() < freed.len() => map.retain(|n, _| !freed.contains(n)),
            _ => for n in freed { self.remove(n); },
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match &self.0 {
            Layout::Dense { len, .. } => *len,
            Layout::Sparse { map, .. } => map.len(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Past the highest slot a key can have: every key's `index()` is below it.
    pub(crate) fn span(&self) -> usize {
        match &self.0 {
            Layout::Dense { slots, .. } => slots.len(),
            Layout::Sparse { span, .. } => *span,
        }
    }

    /// Slots (dense) or entries (sparse) the map holds without reallocating.
    pub(crate) fn capacity(&self) -> usize {
        match &self.0 {
            Layout::Dense { slots, .. } => slots.capacity(),
            Layout::Sparse { map, .. } => map.capacity(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_dense(&self) -> bool {
        matches!(self.0, Layout::Dense { .. })
    }

    /// Empties the map and returns its storage (navigation, a dropped document).
    pub(crate) fn clear_and_shrink(&mut self) {
        *self = Self::default();
    }

    /// Returns the spare capacity: a dense map drops the empty slots past its last style, and
    /// turns sparse when the styles left fill too few of the slots below it.
    pub(crate) fn shrink_to_fit(&mut self) {
        match &mut self.0 {
            Layout::Dense { slots, len } => {
                let last = slots.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
                slots.truncate(last);
                if !fits_dense(*len, last) {
                    self.relayout(false);
                    return;
                }
                slots.shrink_to_fit();
            }
            Layout::Sparse { map, span } => {
                *span = map.keys().map(|n| n.index() + 1).max().unwrap_or(0);
                map.shrink_to_fit();
            }
        }
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.iter_arcs().map(|(n, _)| n)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &ComputedStyle> + '_ {
        self.values_arcs().map(|s| &**s)
    }

    pub(crate) fn values_arcs(&self) -> impl Iterator<Item = &Arc<ComputedStyle>> + '_ {
        match &self.0 {
            Layout::Dense { slots, .. } => Either::Dense(slots.iter().flatten()),
            Layout::Sparse { map, .. } => Either::Sparse(map.values()),
        }
    }

    #[cfg(test)]
    pub(crate) fn values_mut_arcs(&mut self) -> impl Iterator<Item = &mut Arc<ComputedStyle>> + '_ {
        match &mut self.0 {
            Layout::Dense { slots, .. } => Either::Dense(slots.iter_mut().flatten()),
            Layout::Sparse { map, .. } => Either::Sparse(map.values_mut()),
        }
    }

    /// The styles: in node order while dense, in no particular order while sparse.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (NodeId, &ComputedStyle)> + '_ {
        self.iter_arcs().map(|(n, s)| (n, &**s))
    }

    pub(crate) fn iter_arcs(&self) -> impl Iterator<Item = (NodeId, &Arc<ComputedStyle>)> + '_ {
        match &self.0 {
            Layout::Dense { slots, .. } => {
                Either::Dense(slots.iter().enumerate().filter_map(|(i, s)| s.as_ref().map(|s| (node_at(i), s))))
            }
            Layout::Sparse { map, .. } => Either::Sparse(map.iter().map(|(&n, s)| (n, s))),
        }
    }

    pub(crate) fn iter_mut_arcs(&mut self) -> impl Iterator<Item = (NodeId, &mut Arc<ComputedStyle>)> + '_ {
        match &mut self.0 {
            Layout::Dense { slots, .. } => {
                Either::Dense(slots.iter_mut().enumerate().filter_map(|(i, s)| s.as_mut().map(|s| (node_at(i), s))))
            }
            Layout::Sparse { map, .. } => Either::Sparse(map.iter_mut().map(|(&n, s)| (n, s))),
        }
    }

    /// Rewrites every style `needs` selects with `edit`, once per distinct allocation: the
    /// slots that shared a style share its rewrite, and a style no other holder shares is
    /// edited in place. `needs` reads only, so styles it skips are never copied. Returns the
    /// `(node, original)` of each rewritten slot, for a caller that puts them back.
    pub(crate) fn rewrite_shared(
        &mut self,
        mut needs: impl FnMut(&ComputedStyle) -> bool,
        mut edit: impl FnMut(&mut ComputedStyle),
        keep_originals: bool,
    ) -> Vec<(NodeId, Arc<ComputedStyle>)> {
        // Each original stays alive in `done` until the end, so no address is reused meanwhile.
        let mut done: HashMap<*const ComputedStyle, (Arc<ComputedStyle>, Arc<ComputedStyle>)> = HashMap::new();
        let mut originals = Vec::new();
        for (node, style) in self.iter_mut_arcs() {
            if let Some((_, rewritten)) = done.get(&Arc::as_ptr(style)) {
                let old = std::mem::replace(style, Arc::clone(rewritten));
                if keep_originals { originals.push((node, old)); }
                continue;
            }
            if !needs(style) {
                continue;
            }
            if !keep_originals {
                if let Some(unique) = Arc::get_mut(style) {
                    edit(unique);
                    continue;
                }
            }
            let mut copy = (**style).clone();
            edit(&mut copy);
            let rewritten = Arc::new(copy);
            let old = std::mem::replace(style, Arc::clone(&rewritten));
            if keep_originals { originals.push((node, Arc::clone(&old))); }
            done.insert(Arc::as_ptr(&old), (old, rewritten));
        }
        originals
    }
}

impl std::ops::Index<&NodeId> for StyleMap {
    type Output = Arc<ComputedStyle>;

    #[track_caller]
    fn index(&self, node: &NodeId) -> &Arc<ComputedStyle> {
        self.get_arc(node).expect("no style for this node")
    }
}

impl PartialEq for StyleMap {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self.iter_arcs().all(|(n, a)| other.get_arc(&n).is_some_and(|b| Arc::ptr_eq(a, b) || **a == **b))
    }
}

impl std::fmt::Debug for StyleMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut entries: Vec<_> = self.iter().collect();
        entries.sort_unstable_by_key(|(n, _)| n.index());
        f.debug_map().entries(entries).finish()
    }
}

type DenseIntoIter = std::iter::FilterMap<
    std::iter::Enumerate<std::vec::IntoIter<Option<Arc<ComputedStyle>>>>,
    fn((usize, Option<Arc<ComputedStyle>>)) -> Option<(NodeId, Arc<ComputedStyle>)>,
>;

impl IntoIterator for StyleMap {
    type Item = (NodeId, Arc<ComputedStyle>);
    type IntoIter = Either<DenseIntoIter, hash_map::IntoIter<NodeId, Arc<ComputedStyle>>>;

    fn into_iter(self) -> Self::IntoIter {
        fn entry((i, s): (usize, Option<Arc<ComputedStyle>>)) -> Option<(NodeId, Arc<ComputedStyle>)> {
            s.map(|s| (node_at(i), s))
        }
        match self.0 {
            Layout::Dense { slots, .. } => Either::Dense(slots.into_iter().enumerate().filter_map(entry as fn(_) -> _)),
            Layout::Sparse { map, .. } => Either::Sparse(map.into_iter()),
        }
    }
}

impl Extend<(NodeId, Arc<ComputedStyle>)> for StyleMap {
    fn extend<I: IntoIterator<Item = (NodeId, Arc<ComputedStyle>)>>(&mut self, iter: I) {
        for (node, style) in iter {
            self.insert_arc(node, style);
        }
    }
}

impl FromIterator<(NodeId, Arc<ComputedStyle>)> for StyleMap {
    fn from_iter<I: IntoIterator<Item = (NodeId, Arc<ComputedStyle>)>>(iter: I) -> Self {
        let mut map = Self::new();
        map.extend(iter);
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hover_fast::tests::{by_id, page};
    use crate::tree_build::layout_id;

    #[test]
    fn dense_style_map_shares_arc_between_styles_base_styles_and_paint_tree() {
        let cards = "<div class=card><b>card</b></div>".repeat(12);
        let p = page(&format!("<style>body{{margin:0}} .card{{color:#123;padding:2px}} .card b{{font-weight:bold}}
            @keyframes fade{{from{{opacity:0}} to{{opacity:1}}}} @keyframes tint{{from{{color:red}} to{{color:blue}}}}
            #anim{{animation:fade 10s linear, tint 10s linear}} #inner{{color:#321}}</style>
            <div id=list>{cards}</div><div id=anim><p id=inner>moving</p></div>"));
        let (host, dom) = (&p.host, &p.host.page.dom);
        let kids = |n: NodeId| dom.children(n).filter(|&c| dom.element_data(c).is_some()).collect::<Vec<_>>();
        let cards = kids(by_id(&p, "list"));
        let bolds: Vec<NodeId> = cards.iter().map(|&c| kids(c)[0]).collect();
        let styles = &host.styles.elements;
        assert!(styles.is_dense() && cards.len() == 12);
        for group in [&cards, &bolds] {
            let first = styles.get_arc(&group[0]).expect("a style");
            assert!(group.iter().all(|n| Arc::ptr_eq(&styles[n], first)), "siblings and cousins hold one style");
        }

        // The animated subtree's base styles are the shown styles the animation leaves alone: a
        // child with a color of its own stays shared while its parent's color animates.
        let (anim, inner) = (by_id(&p, "anim"), by_id(&p, "inner"));
        assert!(host.animations.has_effects() && host.base_styles.elements.contains_key(&anim));
        assert_ne!(styles[&anim].inherited.color, host.base_styles.elements[&anim].inherited.color, "a sampled color");
        assert!(Arc::ptr_eq(&host.base_styles.elements[&inner], &styles[&inner]), "base and shown share a style");
        assert!(!host.base_styles.elements.contains_key(&cards[0]), "the base map is sparse");

        // The paint tree's styles hold the map's inner allocations.
        let tree = p.paint_tree();
        for n in cards.iter().chain([&inner]) {
            let node = tree.find(layout_id(*n)).expect("a box");
            assert!(Arc::ptr_eq(&node.style.inherited, &styles[n].inherited));
            assert!(Arc::ptr_eq(&node.style.custom_properties, &styles[n].custom_properties));
        }

        // A clone holds the same styles; a value copy compares equal without sharing any.
        let copy = styles.clone();
        assert!(copy.len() == styles.len() && copy.iter_arcs().all(|(n, s)| Arc::ptr_eq(s, &styles[&n])));
        let mut deep = styles.clone();
        for s in deep.values_mut_arcs() {
            *s = Arc::new(ComputedStyle::clone(s));
        }
        assert!(deep.values_arcs().zip(styles.values_arcs()).all(|(a, b)| !Arc::ptr_eq(a, b)));
        assert_eq!(deep, *styles);
        // Writing through a shared slot copies that one style.
        let mut written = styles.clone();
        written.get_mut(&cards[1]).expect("a style").box_style.blockify_children ^= true;
        assert!(!Arc::ptr_eq(&written[&cards[1]], &styles[&cards[1]]) && Arc::ptr_eq(&written[&cards[2]], &styles[&cards[2]]));
        assert_ne!(written, *styles);

        // Dropping the tail returns its slots; clearing returns all of them.
        let mut map = styles.clone();
        let (capacity, last) = (map.capacity(), cards[0].index());
        let tail: Vec<NodeId> = map.keys().filter(|n| n.index() > last).collect();
        tail.iter().for_each(|n| { map.remove(n); });
        map.shrink_to_fit();
        assert!(map.capacity() < capacity && map.capacity() > last && Arc::ptr_eq(&map[&cards[0]], &styles[&cards[0]]));
        map.clear_and_shrink();
        assert!(map.is_empty() && map.capacity() == 0 && map.get(&cards[0]).is_none());
    }

    #[test]
    fn style_map_keeps_late_sparse_ids_in_a_hash_map_and_turns_dense_as_it_fills() {
        let style = Arc::new(ComputedStyle::default());
        let at = node_at;
        // Three styles near slot 100,000 (a frame in a large arena): O(styles), never 100,000 slots.
        let mut late = StyleMap::new();
        for i in [100_002, 100_000, 100_001] {
            late.insert_arc(at(i), Arc::clone(&style));
        }
        let mut keys: Vec<usize> = late.keys().map(|n| n.index()).collect();
        keys.sort_unstable();
        assert!(!late.is_dense() && late.capacity() < DENSE_MIN_SLOTS && late.span() == 100_003);
        assert_eq!((keys, late.iter().count(), late.len()), (vec![100_000, 100_001, 100_002], 3, 3));
        assert!(late.remove(&at(100_001)).is_some() && late.get(&at(100_001)).is_none() && late.len() == 2);

        // A dense map that jumps far ahead turns sparse, and dense again once a quarter fills.
        let mut map: StyleMap = (1..=10).map(|i| (at(i), Arc::clone(&style))).collect();
        assert!(map.is_dense() && map.span() == 11);
        map.insert_arc(at(1_000), Arc::clone(&style));
        assert!(!map.is_dense() && map.capacity() < DENSE_MIN_SLOTS && map.len() == 11);
        map.extend((11..250).map(|i| (at(i), Arc::clone(&style))));
        assert!(!map.is_dense() && map.len() == 250);
        map.insert_arc(at(250), Arc::clone(&style));
        assert!(map.is_dense() && map.len() == 251 && map.span() == 1_001);
        assert!(map.iter_arcs().all(|(n, s)| Arc::ptr_eq(s, &style) && (n.index() <= 250 || n.index() == 1_000)));
        assert_eq!(map, (1..=250).chain([1_000]).map(|i| (at(i), Arc::clone(&style))).collect::<StyleMap>());

        // Removing the dense head leaves too few styles: the shrunk map is sparse again.
        (1..=250).for_each(|i| { map.remove(&at(i)); });
        map.shrink_to_fit();
        assert!(!map.is_dense() && map.len() == 1 && map.capacity() < DENSE_MIN_SLOTS && map.contains_key(&at(1_000)));
        // A presized dense map takes keys in any order without turning sparse.
        let mut sized = StyleMap::with_capacity_for(3, 30_001);
        assert!(!sized.is_dense(), "three styles over 30,000 slots are sparse");
        sized = StyleMap::with_capacity_for(10_000, 30_001);
        sized.insert_arc(at(30_000), Arc::clone(&style));
        assert!(sized.is_dense() && sized.len() == 1);
    }
}
