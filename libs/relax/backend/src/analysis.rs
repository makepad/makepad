//! The analyses RIR passes derive from a function (reachable blocks, predecessors, dominators,
//! natural loops of both kinds, loop depths, cold blocks, definition counts, slot uses), computed on first use
//! and kept across the passes that leave what they depend on alone. The function is the only
//! truth: no pass patches a cached analysis. A pass reports what it changed ([`PassMut`]) and
//! the cache drops what that invalidates; `verify_against` (RELAX_VERIFY_PASSES=1) recomputes
//! every cached analysis and names the pass whose report left one stale.

use crate::dom::{cold_blocks, dom_nodes, idoms_with_preds, DomKids, DomNode};
use crate::passes::{back_edge_targets, header_loops, slot_scan, SlotScan};
use crate::regalloc::{for_defs, forward_edges, loop_depths, loop_depths_with_preds, loop_walk, natural_loops, natural_loops_in, preds_of, reachable};
use crate::rir::{verify_passes_on, Func, VReg};

/// A map keyed by vreg numbers for a pass that fills and empties one often: an entry counts
/// when its stamp is the current one, so `clear` costs nothing. Grows with the keys it is given.
#[derive(Clone, Debug)]
pub struct DenseVRegMap<T> {
    vals: Vec<T>,
    epoch: Vec<u32>,
    /// never 0, the stamp of an entry that is not there
    cur: u32,
}

impl<T> Default for DenseVRegMap<T> {
    fn default() -> Self {
        DenseVRegMap { vals: Vec::new(), epoch: Vec::new(), cur: 1 }
    }
}

impl<T: Copy> DenseVRegMap<T> {
    /// Drops every entry.
    pub fn clear(&mut self) {
        self.cur = self.cur.checked_add(1).unwrap_or_else(|| {
            self.epoch.fill(0);
            1
        });
    }
    #[inline]
    pub fn contains(&self, v: VReg) -> bool {
        self.epoch.get(v.0 as usize) == Some(&self.cur)
    }
    #[inline]
    pub fn get(&self, v: VReg) -> Option<&T> {
        if self.contains(v) { self.vals.get(v.0 as usize) } else { None }
    }
    /// The entry of `v`, made from `new` when there is none.
    #[inline]
    pub fn or_insert(&mut self, v: VReg, new: T) -> &mut T {
        let k = v.0 as usize;
        if k >= self.epoch.len() {
            let n = (k + 1).max(self.epoch.len() * 2).max(64);
            self.vals.resize(n, new);
            self.epoch.resize(n, 0);
        }
        if self.epoch[k] != self.cur {
            self.epoch[k] = self.cur;
            self.vals[k] = new;
        }
        &mut self.vals[k]
    }
    /// The value `v` had.
    #[inline]
    pub fn insert(&mut self, v: VReg, new: T) -> Option<T> {
        let old = self.get(v).copied();
        *self.or_insert(v, new) = new;
        old
    }
    #[inline]
    pub fn remove(&mut self, v: VReg) -> Option<T> {
        let old = self.get(v).copied();
        if old.is_some() { self.epoch[v.0 as usize] = 0; }
        old
    }
}

/// The predecessors of every block, flat: block b's are `graph[b]`, one entry per edge.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PredGraph {
    /// one more than there are blocks: b's edges are `edges[offsets[b]..offsets[b + 1]]`
    offsets: Vec<u32>,
    edges: Vec<u32>,
}

impl PredGraph {
    /// The edges out of the blocks `reach` marks, in block order.
    pub fn new(f: &Func, reach: &[bool]) -> PredGraph {
        let n = f.blocks.len();
        // (offsets[b + 2] counts b's edges, then offsets[b + 1] is where its next one goes, and
        // ends up where they end)
        let mut offsets = vec![0u32; n + 2];
        let from = || f.blocks.headers().iter().enumerate().filter(|(b, _)| reach[*b]);
        for (_, b) in from() {
            b.term.for_succs(&f.ops, |t| offsets[t as usize + 2] += 1);
        }
        for i in 2..n + 2 {
            offsets[i] += offsets[i - 1];
        }
        let mut edges = vec![0u32; offsets[n + 1] as usize];
        for (bi, b) in from() {
            b.term.for_succs(&f.ops, |t| {
                let at = &mut offsets[t as usize + 1];
                edges[*at as usize] = bi as u32;
                *at += 1;
            });
        }
        offsets.pop();
        PredGraph { offsets, edges }
    }
    /// The number of blocks.
    #[inline]
    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn get(&self, b: usize) -> Option<&[u32]> {
        (b < self.len()).then(|| &self[b])
    }
    /// A new last block takes `h`'s edges from the blocks `outside`, and has its one edge to `h`.
    pub fn add_preheader(&mut self, h: u32, outside: &[u32]) {
        let pre = self.len() as u32;
        let (from, to) = (self.offsets[h as usize] as usize, self.offsets[h as usize + 1] as usize);
        let mut kept: Vec<u32> = self.edges[from..to].iter().copied().filter(|p| !outside.contains(p)).collect();
        kept.push(pre);
        let end = (from + kept.len()) as u32;
        self.edges.splice(from..to, kept);
        for o in &mut self.offsets[h as usize + 1..] {
            *o = *o - to as u32 + end;
        }
        self.edges.extend_from_slice(outside);
        self.offsets.push(self.edges.len() as u32);
    }
    /// Each block's predecessors, in block order.
    pub fn iter(&self) -> impl Iterator<Item = &[u32]> {
        (0..self.len()).map(|b| &self[b])
    }
}

impl std::ops::Index<usize> for PredGraph {
    type Output = [u32];
    #[inline]
    fn index(&self, b: usize) -> &[u32] {
        &self.edges[self.offsets[b] as usize..self.offsets[b + 1] as usize]
    }
}

/// The dominator tree: a node per block, and each block's children.
pub struct DomTree {
    pub nodes: Vec<DomNode>,
    pub children: DomKids,
}

impl DomTree {
    pub fn build(f: &Func) -> Self {
        Self::over(f, None)
    }

    /// `build`, over the reachable blocks' predecessors when the caller holds them.
    pub(crate) fn over(f: &Func, preds: Option<&PredGraph>) -> Self {
        #[cfg(test)]
        tests::DOM_BUILDS.with(|n| n.set(n.get() + 1));
        let idom = idoms_with_preds(f, preds);
        let (nodes, children) = dom_nodes(&idom);
        Self { nodes, children }
    }

    /// `b`'s immediate dominator: the entry's is itself; u32::MAX: unreachable.
    #[inline]
    pub fn idom(&self, b: u32) -> u32 {
        self.nodes[b as usize].idom
    }

    /// Block `a` dominates block `b` (both reachable).
    #[inline]
    pub fn dominates(&self, a: u32, b: u32) -> bool {
        self.nodes[a as usize].dominates(&self.nodes[b as usize])
    }

    /// Both blocks are reachable, and `a` dominates `b`.
    #[inline]
    pub fn reaches_and_dominates(&self, a: u32, b: u32) -> bool {
        let (a, b) = (&self.nodes[a as usize], &self.nodes[b as usize]);
        a.pre != u32::MAX && b.pre != u32::MAX && a.dominates(b)
    }

    /// Instruction (a, i) runs before (b, j) on every path from the entry to (b, j)
    /// (j == usize::MAX: b's terminator).
    #[inline]
    pub fn before(&self, a: (u32, usize), b: (u32, usize)) -> bool {
        if a.0 == b.0 {
            return a.1 < b.1;
        }
        self.dominates(a.0, b.0)
    }

    fn same(&self, o: &DomTree) -> bool {
        self.nodes == o.nodes
    }
}

/// What a pass did to a function, for the analyses cached over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassMut {
    /// Nothing changed: every cached analysis stays.
    Unchanged,
    /// Instructions, vregs or slots changed; the blocks and every terminator's successors did
    /// not: the control-flow analyses stay, definition counts and slot uses go.
    InstsOnly,
    /// Blocks, terminators or edges may have changed: everything goes.
    Cfg,
}

/// The lazily derived analyses of one function under optimisation (one per pipeline run).
#[derive(Default)]
pub struct FuncAnalysis {
    // control flow: dropped by `invalidate_cfg`
    reach: Option<Vec<bool>>,
    preds: Option<PredGraph>,
    dom: Option<DomTree>,
    /// `regalloc::natural_loops(.., all = false)`: innermost first
    loops: Option<Vec<(u32, Vec<bool>)>>,
    /// `passes::header_loops`: every header's, innermost first
    header_loops: Option<Vec<(u32, Vec<bool>)>>,
    loop_depths: Option<Vec<u32>>,
    /// `passes::back_edge_targets`: the blocks a depth-first walk's back edges go to
    loop_heads: Option<Vec<bool>>,
    cold: Option<Vec<bool>>,
    // instructions: dropped by either invalidation
    /// definitions per vreg in reachable blocks, params counted (1: a single definition)
    ndef: Option<Vec<u32>>,
    slot_scan: Option<SlotScan>,
}

#[derive(Clone, Copy, Debug)]
enum Field {
    Reach,
    Preds,
    Dom,
    Loops,
    HeaderLoops,
    LoopDepths,
    LoopHeads,
    Cold,
    Ndef,
    SlotScan,
}

impl FuncAnalysis {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate_cfg(&mut self) {
        *self = Self::default();
    }

    pub fn invalidate_insts(&mut self) {
        self.ndef = None;
        self.slot_scan = None;
    }

    pub fn apply(&mut self, m: PassMut) {
        match m {
            PassMut::Unchanged => {}
            PassMut::InstsOnly => self.invalidate_insts(),
            PassMut::Cfg => self.invalidate_cfg(),
        }
    }

    /// `apply(m)` when the pass reports a change; returns `changed`.
    pub fn apply_if(&mut self, changed: bool, m: PassMut) -> bool {
        if changed {
            self.apply(m);
        }
        changed
    }

    /// Blocks reachable from the entry.
    pub fn reachable(&mut self, f: &Func) -> &[bool] {
        self.hit(f, Field::Reach);
        self.reach.get_or_insert_with(|| reachable(f))
    }

    /// Predecessors of every block, from reachable blocks only, in block order.
    pub fn preds(&mut self, f: &Func) -> &PredGraph {
        self.hit(f, Field::Preds);
        if self.preds.is_none() {
            let p = preds_of(f, self.reachable(f));
            self.preds = Some(p);
        }
        self.preds.as_ref().unwrap()
    }

    /// The dominator tree (built over the predecessors when they are cached: most graphs need none).
    pub fn dom(&mut self, f: &Func) -> &DomTree {
        self.hit(f, Field::Dom);
        if self.dom.is_none() {
            self.hit(f, Field::Preds);
            let d = DomTree::over(f, self.preds.as_ref());
            self.dom = Some(d);
        }
        self.dom.as_ref().unwrap()
    }

    /// The dominator tree if it was asked for since the graph last changed.
    pub(crate) fn built_dom(&self) -> Option<&DomTree> {
        self.dom.as_ref()
    }

    /// The loop depths, and the blocks a back edge of the same depth-first walk goes to.
    pub(crate) fn loop_shape(&mut self, f: &Func) -> (&[u32], &[bool]) {
        self.hit(f, Field::LoopDepths);
        self.hit(f, Field::LoopHeads);
        if self.loop_heads.is_none() {
            let (depths, latches) = loop_walk(f, None);
            let mut heads = vec![false; f.blocks.len()];
            for (h, _) in latches { heads[h as usize] = true; }
            self.loop_depths = Some(depths);
            self.loop_heads = Some(heads);
        }
        (self.loop_depths.as_deref().unwrap(), self.loop_heads.as_deref().unwrap())
    }

    /// Natural loops not headed by the entry nor entered through an unwind edge, innermost first.
    pub fn natural_loops(&mut self, f: &Func) -> &[(u32, Vec<bool>)] {
        self.hit(f, Field::Loops);
        if self.loops.is_none() {
            let l = self.loops_of(f, false);
            self.loops = Some(l);
        }
        self.loops.as_deref().unwrap()
    }

    /// `regalloc::natural_loops(.., all = true)` (loops headed by the entry or entered through an
    /// unwind edge included), over the cached predecessors and dominators. Not kept.
    pub fn all_natural_loops(&mut self, f: &Func) -> Vec<(u32, Vec<bool>)> {
        self.loops_of(f, true)
    }

    /// No loop without an edge back: a forward-only graph needs no dominators.
    fn loops_of(&mut self, f: &Func, all: bool) -> Vec<(u32, Vec<bool>)> {
        if forward_edges(f, self.reachable(f)) {
            return Vec::new();
        }
        self.preds(f);
        self.dom(f);
        natural_loops_in(f, self.reach.as_deref().unwrap(), self.preds.as_ref().unwrap(), self.dom.as_ref().unwrap(), all)
    }

    /// Natural loops of every header, the entry's included (`passes::header_loops`).
    pub fn header_loops(&mut self, f: &Func) -> &[(u32, Vec<bool>)] {
        self.hit(f, Field::HeaderLoops);
        if self.header_loops.is_none() {
            let l = if forward_edges(f, self.reachable(f)) {
                Vec::new()
            } else {
                self.preds(f);
                self.dom(f);
                header_loops(self.preds.as_ref().unwrap(), self.dom.as_ref().unwrap())
            };
            self.header_loops = Some(l);
        }
        self.header_loops.as_deref().unwrap()
    }

    /// Loop depth per block (`regalloc::loop_depths`).
    pub fn loop_depths(&mut self, f: &Func) -> &[u32] {
        self.hit(f, Field::LoopDepths);
        if self.loop_depths.is_none() {
            self.reachable(f);
            let d = loop_depths_with_preds(f, self.reach.as_deref().unwrap(), self.preds.as_ref());
            self.loop_depths = Some(d);
        }
        self.loop_depths.as_deref().unwrap()
    }

    /// Panic and unwind paths (`dom::cold_blocks`).
    pub fn cold_blocks(&mut self, f: &Func) -> &[bool] {
        self.hit(f, Field::Cold);
        if self.cold.is_none() {
            let c = cold_blocks(f, self.reachable(f));
            self.cold = Some(c);
        }
        self.cold.as_deref().unwrap()
    }

    /// Definitions per vreg in reachable blocks, a parameter counting as one.
    pub fn ndef(&mut self, f: &Func) -> &[u32] {
        self.hit(f, Field::Ndef);
        if self.ndef.is_none() {
            let n = ndef_of(f, self.reachable(f));
            self.ndef = Some(n);
        }
        self.ndef.as_deref().unwrap()
    }

    /// The stack slots' addresses and uses (`passes::slot_scan`).
    pub fn slot_scan(&mut self, f: &Func) -> &SlotScan {
        self.hit(f, Field::SlotScan);
        self.slot_scan.get_or_insert_with(|| slot_scan(f))
    }

    /// Consumers with a cheaper specialized fallback need only an existing scan.
    pub fn cached_slot_scan(&self, f: &Func) -> Option<&SlotScan> {
        self.hit(f, Field::SlotScan);
        self.slot_scan.as_ref()
    }

    /// The reachable blocks, their predecessors and the natural loops, borrowed together.
    pub fn loops_cfg(&mut self, f: &Func) -> (&[bool], &PredGraph, &[(u32, Vec<bool>)]) {
        self.preds(f);
        self.natural_loops(f);
        (self.reach.as_deref().unwrap(), self.preds.as_ref().unwrap(), self.loops.as_deref().unwrap())
    }

    /// The predecessors and the dominator tree, borrowed together.
    pub fn preds_dom(&mut self, f: &Func) -> (&PredGraph, &DomTree) {
        self.preds(f);
        self.dom(f);
        (self.preds.as_ref().unwrap(), self.dom.as_ref().unwrap())
    }

    /// The predecessors and `header_loops`, borrowed together.
    pub fn preds_header_loops(&mut self, f: &Func) -> (&PredGraph, &[(u32, Vec<bool>)]) {
        self.preds(f);
        self.header_loops(f);
        (self.preds.as_ref().unwrap(), self.header_loops.as_deref().unwrap())
    }

    /// The dominator tree and `header_loops`, borrowed together.
    pub fn dom_header_loops(&mut self, f: &Func) -> (&DomTree, &[(u32, Vec<bool>)]) {
        self.dom(f);
        self.header_loops(f);
        (self.dom.as_ref().unwrap(), self.header_loops.as_deref().unwrap())
    }

    /// The reachable blocks, the loop depths and the cold blocks, borrowed together.
    pub fn block_shape(&mut self, f: &Func) -> (&[bool], &[u32], &[bool]) {
        self.reachable(f);
        self.loop_depths(f);
        self.cold_blocks(f);
        (self.reach.as_deref().unwrap(), self.loop_depths.as_deref().unwrap(), self.cold.as_deref().unwrap())
    }

    /// Takes the slot scan out of the cache (a pass that updates it while it edits the slots);
    /// the cache builds it again on the next request.
    pub fn take_slot_scan(&mut self, f: &Func) -> SlotScan {
        self.slot_scan(f);
        self.slot_scan.take().unwrap()
    }

    /// Every cached analysis recomputed from `f`: an error names the first stale one and the
    /// pass that reported its change wrong (or failed to report one).
    pub fn verify_against(&self, f: &Func, pass: &str) -> Result<(), String> {
        for field in [Field::Reach, Field::Preds, Field::Dom, Field::Loops, Field::HeaderLoops, Field::LoopDepths, Field::LoopHeads, Field::Cold, Field::Ndef, Field::SlotScan] {
            if !self.fresh(f, field) {
                return Err(format!("stale cached analysis ({:?}) after {} in {}", field, pass, f.name()));
            }
        }
        Ok(())
    }

    /// RELAX_VERIFY_PASSES=1: a cached analysis about to be handed out is checked against `f`.
    #[inline]
    fn hit(&self, f: &Func, field: Field) {
        #[cfg(test)]
        let builds = tests::DOM_BUILDS.with(|n| n.get());
        let stale = verify_passes_on() && !self.fresh(f, field);
        // (the check's own trees are not the cache's)
        #[cfg(test)]
        tests::DOM_BUILDS.with(|n| n.set(builds));
        if stale {
            panic!("relax: stale cached analysis ({:?}) read in {}\n{}", field, f.name(), f.dump());
        }
    }

    /// The cached `field` (if any) equals a fresh computation over `f`.
    fn fresh(&self, f: &Func, field: Field) -> bool {
        match field {
            Field::Reach => self.reach.as_ref().map_or(true, |r| *r == reachable(f)),
            Field::Preds => self.preds.as_ref().map_or(true, |p| *p == preds_of(f, &reachable(f))),
            Field::Dom => self.dom.as_ref().map_or(true, |d| d.same(&DomTree::build(f))),
            Field::Loops => self.loops.as_ref().map_or(true, |l| {
                let r = reachable(f);
                *l == natural_loops(f, &r, &preds_of(f, &r), false)
            }),
            Field::HeaderLoops => self.header_loops.as_ref().map_or(true, |l| *l == header_loops(&preds_of(f, &reachable(f)), &DomTree::build(f))),
            Field::LoopDepths => self.loop_depths.as_ref().map_or(true, |d| *d == loop_depths(f, &reachable(f))),
            Field::LoopHeads => self.loop_heads.as_ref().map_or(true, |h| *h == back_edge_targets(f)),
            Field::Cold => self.cold.as_ref().map_or(true, |c| *c == cold_blocks(f, &reachable(f))),
            Field::Ndef => self.ndef.as_ref().map_or(true, |n| *n == ndef_of(f, &reachable(f))),
            Field::SlotScan => self.slot_scan.as_ref().map_or(true, |s| *s == slot_scan(f)),
        }
    }
}

fn ndef_of(f: &Func, reach: &[bool]) -> Vec<u32> {
    let mut ndef = vec![0u32; f.vregs.len()];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (b, _) in f.blocks.iter().zip(reach).filter(|(_, r)| **r) {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    ndef
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rir::*;

    const T: IntTy = IntTy { bits: 64, signed: true };

    thread_local! {
        /// dominator trees built on this thread, the verifier's own left out
        pub(super) static DOM_BUILDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn cfg(terms: Vec<Term>) -> Func {
        let mut f = Func::new("cfg".into(), 0);
        let c = f.vreg(Cls::I);
        f.set_params([c]);
        for t in terms {
            let b = f.block();
            f.blocks[b as usize].term = t;
        }
        f
    }

    /// Both kinds of loops come from one dominator tree, none on a forward-only graph, and equal
    /// the standalone results: irreducible flow, nested, self and equal-size loops, a loop entered
    /// through an unwind edge, one headed by the entry.
    /// The flat tables against lists built the plain way, on 300 random graphs, before and after a
    /// preheader takes some of a block's edges.
    #[test]
    fn flat_predecessors_and_dominator_nodes_match_their_plain_form() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..300 {
            let n = 1 + next(12) as usize;
            let mut f = Func::new("graph".into(), 0);
            let c = f.vreg(Cls::I);
            f.params.push(c.into());
            for b in 0..n {
                f.block();
                let (t, e) = (next(n as u64) as u32, next(n as u64) as u32);
                f.blocks[b].term = match next(4) { 0 => Term::Ret0, 1 => Term::Jump(t), _ => Term::Branch(c, t, e) };
            }
            let reach = reachable(&f);
            let mut plain = vec![Vec::new(); n];
            for (b, r) in f.blocks.iter().enumerate().filter(|x| reach[x.0]) {
                for s in r.term.succs(&f.ops) { plain[s as usize].push(b as u32); }
            }
            let mut graph = PredGraph::new(&f, &reach);
            assert_eq!((graph.len(), graph.get(n)), (n, None));
            assert!(graph.iter().eq(plain.iter().map(|p| &p[..])));

            let dom = DomTree::build(&f);
            assert_eq!(dom.nodes, DomTree::over(&f, Some(&graph)).nodes);
            // (what a stage of `simplify` finds cached, read twice)
            let (depths, heads) = (loop_depths(&f, &reach), back_edge_targets(&f));
            let mut kept = FuncAnalysis::new();
            for _ in 0..2 {
                assert_eq!(kept.loop_shape(&f), (&depths[..], &heads[..]));
                assert_eq!(kept.dom(&f).nodes, dom.nodes);
            }
            kept.verify_against(&f, "nothing").unwrap();
            // A dominates B exactly when removing A cuts every path to B.
            for a in 0..n {
                let mut seen = vec![false; n];
                let mut stack = vec![0u32];
                while let Some(b) = stack.pop() {
                    if b as usize == a || std::mem::replace(&mut seen[b as usize], true) { continue; }
                    stack.extend(f.blocks[b as usize].term.succs(&f.ops));
                }
                for b in 0..n {
                    assert_eq!(dom.reaches_and_dominates(a as u32, b as u32), reach[b] && !seen[b]);
                }
            }
            for b in (0..n as u32).filter(|&b| reach[b as usize]) {
                // what dominates b: b and all on the way up, `depth` steps from the entry
                let (mut up, mut x) = (vec![b], b);
                while x != 0 { x = dom.idom(x); up.push(x); }
                assert_eq!(dom.nodes[b as usize].depth as usize + 1, up.len());
                for a in 0..n as u32 { assert_eq!(dom.reaches_and_dominates(a, b), up.contains(&a)); }
            }
            assert!((0..n).all(|b| reach[b] || dom.idom(b as u32) == u32::MAX && !dom.reaches_and_dominates(b as u32, 0)));

            let h = next(n as u64) as usize;
            let outside: Vec<u32> = plain[h].iter().copied().filter(|p| p % 2 == 0).collect();
            plain[h].retain(|p| p % 2 != 0);
            plain[h].push(n as u32);
            plain.push(outside.clone());
            graph.add_preheader(h as u32, &outside);
            assert!(graph.iter().eq(plain.iter().map(|p| &p[..])));
        }
    }

    #[test]
    fn dense_vreg_map_forgets_on_clear_and_when_its_stamp_wraps() {
        let mut m: DenseVRegMap<u32> = DenseVRegMap::default();
        assert_eq!((m.contains(VReg(9)), m.remove(VReg(9))), (false, None));
        *m.or_insert(VReg(3), 5) += 1;
        assert_eq!((m.insert(VReg(3), 8), m.insert(VReg(500), 1)), (Some(6), None));
        assert_eq!((m.remove(VReg(3)), m.contains(VReg(3)), m.get(VReg(500)).copied()), (Some(8), false, Some(1)));
        m.cur = u32::MAX;
        m.insert(VReg(4), 7);
        m.clear();
        assert!((0..600).all(|v| !m.contains(VReg(v))));
        assert_eq!(*m.or_insert(VReg(4), 2), 2);
    }

    #[test]
    fn loop_requests_share_one_dominator_tree() {
        let c = VReg(0);
        let ret = || Term::Ret0;
        let cases = [
            ("dag", 0, vec![Term::Branch(c, 1, 2), Term::Jump(3), Term::Jump(3), ret()]),
            ("dag, unreachable edge back", 0, vec![Term::Jump(2), Term::Jump(0), ret()]),
            ("self", 1, vec![Term::Jump(1), Term::Branch(c, 1, 2), ret()]),
            ("nested", 1, vec![Term::Jump(1), Term::Jump(2), Term::Branch(c, 2, 3), Term::Branch(c, 1, 4), ret()]),
            ("equal sizes, the later header found first", 1, vec![Term::Jump(4), Term::Branch(c, 4, 2), Term::Jump(3), Term::Branch(c, 2, 5), Term::Jump(1), ret()]),
            ("irreducible", 1, vec![Term::Branch(c, 1, 2), Term::Jump(2), Term::Branch(c, 1, 3), ret()]),
            ("unwind entry", 1, vec![Term::Invoke(3, 1), Term::Branch(c, 1, 2), Term::Resume, ret()]),
            ("entry header", 1, vec![Term::Branch(c, 0, 1), ret()]),
        ];
        for (name, builds, terms) in cases {
            let f = cfg(terms);
            let r = reachable(&f);
            let preds = preds_of(&f, &r);
            let mut a = FuncAnalysis::new();
            DOM_BUILDS.with(|n| n.set(0));
            let (natural, headers) = (a.natural_loops(&f).to_vec(), a.header_loops(&f).to_vec());
            let all = a.all_natural_loops(&f);
            a.natural_loops(&f);
            assert_eq!(DOM_BUILDS.with(|n| n.get()), builds, "{name}");
            assert_eq!(natural, natural_loops(&f, &r, &preds, false), "{name}");
            assert_eq!(all, natural_loops(&f, &r, &preds, true), "{name}");
            assert_eq!(headers, header_loops(&preds, &DomTree::build(&f)), "{name}");
            if name.starts_with("equal") {
                assert_eq!((natural[0].0, headers[0].0), (4, 2), "each keeps its own order among equals");
            }
            // over the predecessors already held, and without them
            assert_eq!(a.loop_depths(&f), loop_depths(&f, &r), "{name}");
            assert_eq!(FuncAnalysis::new().loop_depths(&f), loop_depths(&f, &r), "{name}");
            a.dom_header_loops(&f);
            FuncAnalysis::new().dom_header_loops(&f);
            FuncAnalysis::new().preds_header_loops(&f);
            FuncAnalysis::new().loops_cfg(&f);
        }
    }

    /// `entry -> head; head: i < n ? body : exit; body: i += 1, a slot store -> head`, plus an
    /// unreachable block.
    fn looped() -> (Func, VReg) {
        let mut f = Func::new("looped".into(), 0);
        let (n, i, c, p) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([n]);
        let s = f.slot(8, 8);
        let (b0, b1, b2, b3, b4) = (f.block(), f.block(), f.block(), f.block(), f.block());
        let set = |f: &mut Func, b: u32, insts: Vec<Inst>, term: Term| {
            f.blocks.at_mut(b as usize).set_insts(insts, 0);
            f.blocks[b as usize].term = term;
        };
        set(&mut f, b0, vec![Inst::Iconst(i, 0), Inst::SlotAddr(p, s)], Term::Jump(b1));
        set(&mut f, b1, vec![Inst::ICmp(Cond::Lt, true, c, i, n)], Term::Branch(c, b2, b3));
        set(&mut f, b2, vec![Inst::IBinI(IOp::Add, T, i, i, 1), Inst::Store(Mem::Int(8, false), p, 0, i)], Term::Jump(b1));
        set(&mut f, b3, vec![], Term::Ret1(i));
        set(&mut f, b4, vec![Inst::Iconst(c, 7)], Term::Unreachable);
        f.set_rets([Cls::I]);
        (f, i)
    }

    fn warm(a: &mut FuncAnalysis, f: &Func) {
        a.reachable(f);
        a.preds(f);
        a.dom(f);
        a.natural_loops(f);
        a.header_loops(f);
        a.loop_depths(f);
        a.loop_shape(f);
        a.cold_blocks(f);
        a.ndef(f);
        a.slot_scan(f);
    }

    #[test]
    fn analyses_match_fresh_ones() {
        let (f, i) = looped();
        let mut a = FuncAnalysis::new();
        warm(&mut a, &f);
        assert_eq!(a.reachable(&f), &[true, true, true, true, false]);
        assert_eq!(a.preds(&f)[1], [0, 2]);
        assert_eq!(a.natural_loops(&f).len(), 1);
        assert_eq!(a.natural_loops(&f)[0].0, 1);
        let hl = a.header_loops(&f).to_vec();
        assert_eq!(hl, a.natural_loops(&f));
        assert_eq!(a.loop_depths(&f)[2], 1);
        assert!(a.dom(&f).dominates(1, 2) && !a.dom(&f).dominates(2, 3));
        assert!(a.dom(&f).before((0, 1), (2, 0)) && !a.dom(&f).before((2, 0), (1, 0)));
        // the unreachable block's definition does not count
        assert_eq!(a.ndef(&f)[i.0 as usize], 2);
        assert_eq!(a.slot_scan(&f).writes[0], 1);
        a.verify_against(&f, "test").unwrap();
    }

    #[test]
    fn insts_only_keeps_control_flow() {
        let (mut f, i) = looped();
        let mut a = FuncAnalysis::new();
        warm(&mut a, &f);
        // a second definition of i: instructions only
        f.blocks.at_mut(3).push(Inst::Iconst(i, 3), 0);
        a.apply(PassMut::InstsOnly);
        assert!(a.reach.is_some() && a.preds.is_some() && a.dom.is_some() && a.loops.is_some() && a.header_loops.is_some() && a.loop_depths.is_some() && a.loop_heads.is_some() && a.cold.is_some());
        assert!(a.ndef.is_none() && a.slot_scan.is_none());
        a.verify_against(&f, "insts").unwrap();
        assert_eq!(a.ndef(&f)[i.0 as usize], 3);
        a.apply(PassMut::Unchanged);
        assert!(a.ndef.is_some());
        a.apply(PassMut::Cfg);
        assert!(a.reach.is_none() && a.preds.is_none() && a.dom.is_none() && a.loops.is_none() && a.header_loops.is_none() && a.loop_depths.is_none() && a.loop_heads.is_none() && a.cold.is_none() && a.ndef.is_none() && a.slot_scan.is_none());
    }

    #[test]
    fn verify_against_names_a_stale_analysis() {
        let (mut f, i) = looped();
        let mut a = FuncAnalysis::new();
        warm(&mut a, &f);
        // the exit now loops back: a control-flow change reported as instructions only
        f.blocks[3].term = Term::Jump(1);
        a.apply(PassMut::InstsOnly);
        let e = a.verify_against(&f, "bad pass").unwrap_err();
        assert!(e.contains("bad pass") && e.contains("Preds"), "{e}");
        a.apply(PassMut::Cfg);
        a.verify_against(&f, "bad pass").unwrap();
        // an instruction change reported as nothing
        let (mut f, _) = looped();
        let mut a = FuncAnalysis::new();
        warm(&mut a, &f);
        f.blocks.at_mut(2).insert(0, Inst::Iconst(i, 9), 0);
        let e = a.verify_against(&f, "quiet pass").unwrap_err();
        assert!(e.contains("quiet pass") && e.contains("Ndef"), "{e}");
    }
}
