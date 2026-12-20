//! The analyses RIR passes derive from a function (reachable blocks, predecessors, dominators,
//! natural loops of both kinds, loop depths, cold blocks, definition counts, slot uses), computed on first use
//! and kept across the passes that leave what they depend on alone. The function is the only
//! truth: no pass patches a cached analysis. A pass reports what it changed ([`PassMut`]) and
//! the cache drops what that invalidates; `verify_against` (RELAX_VERIFY_PASSES=1) recomputes
//! every cached analysis and names the pass whose report left one stale.

use crate::dom::{cold_blocks, dom_numbers, idoms, idoms_with_preds, DomKids};
use crate::passes::{header_loops, slot_scan, SlotScan};
use crate::regalloc::{for_defs, loop_depths, natural_loops, preds_of, reachable};
use crate::rir::{verify_passes_on, Func};

/// Immediate dominators with the dominator tree's pre/post numbers and children.
pub struct DomTree {
    pub idom: Vec<u32>,
    pub pre: Vec<u32>,
    pub post: Vec<u32>,
    pub children: DomKids,
}

impl DomTree {
    pub fn build(f: &Func) -> Self {
        Self::of(idoms(f))
    }

    fn of(idom: Vec<u32>) -> Self {
        let (pre, post, children) = dom_numbers(&idom);
        Self { idom, pre, post, children }
    }

    /// Block `a` dominates block `b` (both reachable).
    #[inline]
    pub fn dominates(&self, a: u32, b: u32) -> bool {
        let (a, b) = (a as usize, b as usize);
        self.pre[a] <= self.pre[b] && self.post[b] <= self.post[a]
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
        self.idom == o.idom && self.pre == o.pre && self.post == o.post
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
    preds: Option<Vec<Vec<u32>>>,
    dom: Option<DomTree>,
    /// `regalloc::natural_loops(.., all = false)`: innermost first
    loops: Option<Vec<(u32, Vec<bool>)>>,
    /// `passes::header_loops`: every header's, innermost first
    header_loops: Option<Vec<(u32, Vec<bool>)>>,
    loop_depths: Option<Vec<u32>>,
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
    pub fn preds(&mut self, f: &Func) -> &[Vec<u32>] {
        self.hit(f, Field::Preds);
        if self.preds.is_none() {
            let p = preds_of(f, self.reachable(f));
            self.preds = Some(p);
        }
        self.preds.as_deref().unwrap()
    }

    /// The dominator tree (built over the cached predecessors).
    pub fn dom(&mut self, f: &Func) -> &DomTree {
        self.hit(f, Field::Dom);
        if self.dom.is_none() {
            let d = DomTree::of(idoms_with_preds(f, Some(self.preds(f))));
            self.dom = Some(d);
        }
        self.dom.as_ref().unwrap()
    }

    /// Natural loops not headed by the entry nor entered through an unwind edge, innermost first.
    pub fn natural_loops(&mut self, f: &Func) -> &[(u32, Vec<bool>)] {
        self.hit(f, Field::Loops);
        if self.loops.is_none() {
            self.preds(f);
            let l = natural_loops(f, self.reach.as_deref().unwrap(), self.preds.as_deref().unwrap(), false);
            self.loops = Some(l);
        }
        self.loops.as_deref().unwrap()
    }

    /// Natural loops of every header, the entry's included (`passes::header_loops`).
    pub fn header_loops(&mut self, f: &Func) -> &[(u32, Vec<bool>)] {
        self.hit(f, Field::HeaderLoops);
        if self.header_loops.is_none() {
            self.dom(f);
            let l = header_loops(self.preds.as_deref().unwrap(), self.dom.as_ref().unwrap());
            self.header_loops = Some(l);
        }
        self.header_loops.as_deref().unwrap()
    }

    /// Loop depth per block (`regalloc::loop_depths`).
    pub fn loop_depths(&mut self, f: &Func) -> &[u32] {
        self.hit(f, Field::LoopDepths);
        if self.loop_depths.is_none() {
            let d = loop_depths(f, self.reachable(f));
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
    pub fn loops_cfg(&mut self, f: &Func) -> (&[bool], &[Vec<u32>], &[(u32, Vec<bool>)]) {
        self.natural_loops(f);
        (self.reach.as_deref().unwrap(), self.preds.as_deref().unwrap(), self.loops.as_deref().unwrap())
    }

    /// The predecessors and the dominator tree, borrowed together.
    pub fn preds_dom(&mut self, f: &Func) -> (&[Vec<u32>], &DomTree) {
        self.dom(f);
        (self.preds.as_deref().unwrap(), self.dom.as_ref().unwrap())
    }

    /// The predecessors and `header_loops`, borrowed together.
    pub fn preds_header_loops(&mut self, f: &Func) -> (&[Vec<u32>], &[(u32, Vec<bool>)]) {
        self.header_loops(f);
        (self.preds.as_deref().unwrap(), self.header_loops.as_deref().unwrap())
    }

    /// The dominator tree and `header_loops`, borrowed together.
    pub fn dom_header_loops(&mut self, f: &Func) -> (&DomTree, &[(u32, Vec<bool>)]) {
        self.header_loops(f);
        (self.dom.as_ref().unwrap(), self.header_loops.as_deref().unwrap())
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
        for field in [Field::Reach, Field::Preds, Field::Dom, Field::Loops, Field::HeaderLoops, Field::LoopDepths, Field::Cold, Field::Ndef, Field::SlotScan] {
            if !self.fresh(f, field) {
                return Err(format!("stale cached analysis ({:?}) after {} in {}", field, pass, f.name));
            }
        }
        Ok(())
    }

    /// RELAX_VERIFY_PASSES=1: a cached analysis about to be handed out is checked against `f`.
    #[inline]
    fn hit(&self, f: &Func, field: Field) {
        if verify_passes_on() && !self.fresh(f, field) {
            panic!("relax: stale cached analysis ({:?}) read in {}\n{}", field, f.name, f.dump());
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
            Field::Cold => self.cold.as_ref().map_or(true, |c| *c == cold_blocks(f, &reachable(f))),
            Field::Ndef => self.ndef.as_ref().map_or(true, |n| *n == ndef_of(f, &reachable(f))),
            Field::SlotScan => self.slot_scan.as_ref().map_or(true, |s| *s == slot_scan(f)),
        }
    }
}

fn ndef_of(f: &Func, reach: &[bool]) -> Vec<u32> {
    let mut ndef = vec![0u32; f.vregs.len()];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for (b, _) in f.blocks.iter().zip(reach).filter(|(_, r)| **r) {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
    }
    ndef
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rir::*;

    const T: IntTy = IntTy { bits: 64, signed: true };

    /// `entry -> head; head: i < n ? body : exit; body: i += 1, a slot store -> head`, plus an
    /// unreachable block.
    fn looped() -> (Func, VReg) {
        let mut f = Func::new("looped".into(), 0);
        let (n, i, c, p) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![n];
        let s = f.slot(8, 8);
        let (b0, b1, b2, b3, b4) = (f.block(), f.block(), f.block(), f.block(), f.block());
        let set = |f: &mut Func, b: u32, insts: Vec<Inst>, term: Term| {
            f.blocks[b as usize].pos = vec![0; insts.len()];
            f.blocks[b as usize].insts = insts;
            f.blocks[b as usize].term = term;
        };
        set(&mut f, b0, vec![Inst::Iconst(i, 0), Inst::SlotAddr(p, s)], Term::Jump(b1));
        set(&mut f, b1, vec![Inst::ICmp(Cond::Lt, true, c, i, n)], Term::Branch(c, b2, b3));
        set(&mut f, b2, vec![Inst::IBinI(IOp::Add, T, i, i, 1), Inst::Store(Mem::Int(8, false), p, 0, i)], Term::Jump(b1));
        set(&mut f, b3, vec![], Term::Ret(vec![i]));
        set(&mut f, b4, vec![Inst::Iconst(c, 7)], Term::Unreachable);
        f.rets = vec![Cls::I];
        (f, i)
    }

    fn warm(a: &mut FuncAnalysis, f: &Func) {
        a.reachable(f);
        a.preds(f);
        a.dom(f);
        a.natural_loops(f);
        a.header_loops(f);
        a.loop_depths(f);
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
        assert_eq!(a.preds(&f)[1], vec![0, 2]);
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
        f.blocks[3].insts.push(Inst::Iconst(i, 3));
        f.blocks[3].pos.push(0);
        a.apply(PassMut::InstsOnly);
        assert!(a.reach.is_some() && a.preds.is_some() && a.dom.is_some() && a.loops.is_some() && a.header_loops.is_some() && a.loop_depths.is_some() && a.cold.is_some());
        assert!(a.ndef.is_none() && a.slot_scan.is_none());
        a.verify_against(&f, "insts").unwrap();
        assert_eq!(a.ndef(&f)[i.0 as usize], 3);
        a.apply(PassMut::Unchanged);
        assert!(a.ndef.is_some());
        a.apply(PassMut::Cfg);
        assert!(a.reach.is_none() && a.preds.is_none() && a.dom.is_none() && a.loops.is_none() && a.header_loops.is_none() && a.loop_depths.is_none() && a.cold.is_none() && a.ndef.is_none() && a.slot_scan.is_none());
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
        f.blocks[2].insts.insert(0, Inst::Iconst(i, 9));
        f.blocks[2].pos.insert(0, 0);
        let e = a.verify_against(&f, "quiet pass").unwrap_err();
        assert!(e.contains("quiet pass") && e.contains("Ndef"), "{e}");
    }
}
