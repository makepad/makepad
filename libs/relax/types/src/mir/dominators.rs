//! Shared Cooper-Harvey-Kennedy dominators for borrow checking and CTFE shaping.
use crate::mir::dataflow::BitSet;
use crate::mir::transform::simplify;
use crate::mir::*;

/// Each block's neighbours in compressed sparse rows: those of block `b` are
/// `blocks[starts[b]..starts[b + 1]]`, in edge order, duplicates kept. Indexing by a block
/// number gives that slice.
pub(crate) struct BlockCsr {
    starts: Vec<u32>,
    blocks: Vec<BasicBlock>,
}
impl std::ops::Index<usize> for BlockCsr {
    type Output = [BasicBlock];
    fn index(&self, block: usize) -> &[BasicBlock] {
        &self.blocks[self.starts[block] as usize..self.starts[block + 1] as usize]
    }
}

/// Rebase Relax nll.rs::compute_dominators onto MIR; reuse its RPO/intersect
/// algorithm, moved from borrowck/check.rs:1039-1092. Edges come from MIR's
/// shared successors helper, including imaginary and unwind edges.
pub(crate) struct Dominators {
    pub(crate) predecessors: BlockCsr,
    idom: Vec<usize>,
    pub(crate) reverse_postorder: Vec<usize>,
}
impl Dominators {
    /// Four flat allocations for the edges (successors and predecessors, in CSR), whatever the
    /// block count; the predecessors are a counting sort of the successors, so each block's
    /// predecessors come in block order, a block repeated once per edge.
    pub(crate) fn new(body: &Body) -> Self {
        let n = body.basic_blocks.len();
        let mut successors = BlockCsr { starts: Vec::with_capacity(n + 1), blocks: Vec::with_capacity(n) };
        successors.starts.push(0);
        for block in &body.basic_blocks {
            successors.blocks.extend(simplify::successors(&block.terminator.as_ref().expect("missing terminator").kind));
            successors.starts.push(u32::try_from(successors.blocks.len()).expect("MIR edge count exceeds u32"));
        }
        let mut starts = vec![0u32; n + 1];
        for s in &successors.blocks { starts[s.0 as usize + 1] += 1; }
        for i in 0..n { starts[i + 1] += starts[i]; }
        let mut blocks = vec![BasicBlock(0); successors.blocks.len()];
        // `starts[s]` is the fill cursor of `s`: it ends at the start of `s + 1`.
        for b in 0..n {
            for &s in &successors[b] {
                blocks[starts[s.0 as usize] as usize] = BasicBlock(b as u32);
                starts[s.0 as usize] += 1;
            }
        }
        starts.copy_within(0..n, 1);
        starts[0] = 0;
        let predecessors = BlockCsr { starts, blocks };
        if n == 0 { return Self { predecessors, idom: vec![], reverse_postorder: vec![] }; }
        let mut seen = BitSet::new_empty(n);
        let mut stack = vec![(0, false)];
        let mut order = vec![];
        while let Some((b, finish)) = stack.pop() {
            if finish { order.push(b); continue; }
            if !seen.insert(b) { continue; }
            stack.push((b, true));
            // nightly Postorder consumes successors with next_back().
            for s in &successors[b] { stack.push((s.0 as usize, false)); }
        }
        order.reverse();
        let mut rank = vec![usize::MAX; n];
        for (i, &b) in order.iter().enumerate() { rank[b] = i; }
        let mut idom = vec![usize::MAX; n]; idom[0] = 0;
        loop {
            let mut changed = false;
            for &b in order.iter().skip(1) {
                let mut new = usize::MAX;
                for p in predecessors[b].iter().map(|p| p.0 as usize).filter(|&p| idom[p] != usize::MAX) {
                    if new == usize::MAX { new = p; continue; }
                    let mut p = p;
                    while p != new { if rank[p] > rank[new] { p = idom[p]; } else { new = idom[new]; } }
                }
                if new != usize::MAX && new != idom[b] { idom[b] = new; changed = true; }
            }
            if !changed { break; }
        }
        Self { predecessors, idom, reverse_postorder: order }
    }
    pub(crate) fn dominates(&self, a: BasicBlock, b: BasicBlock) -> bool {
        let mut b = b.0 as usize;
        loop {
            if b == a.0 as usize { return true; }
            let parent = self.idom[b];
            if parent == usize::MAX || parent == b { return false; } b = parent;
        }
    }
    pub(crate) fn is_reachable(&self, block: BasicBlock) -> bool {
        self.idom[block.0 as usize] != usize::MAX
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::transform::fixtures::{block, body, copy, Fx};

    // Branch (with a duplicate edge), join, a loop back to the join's head, and a dead block
    // that still names the join as its target.
    #[test]
    fn csr_dominators_predecessors_parity() {
        let fx = Fx::new("");
        let switch = |values: Vec<u128>, targets: Vec<u32>, otherwise| TerminatorKind::SwitchInt { discr: copy(1),
            targets: SwitchTargets { values, targets: targets.into_iter().map(BasicBlock).collect(), otherwise: BasicBlock(otherwise) } };
        let goto = |target| TerminatorKind::Goto { target: BasicBlock(target) };
        let b = body(fx.def("nf"), BodyKind::Fn, fx.tcx.tys.unit, &[fx.u8()], &[], vec![
            block(vec![], switch(vec![0, 1], vec![1, 1], 2)),
            block(vec![], goto(3)),
            block(vec![], goto(3)),
            block(vec![], switch(vec![0], vec![1], 4)),
            block(vec![], TerminatorKind::Return),
            block(vec![], goto(3)),
        ]);
        // Reference: the per-block lists the CSR replaced.
        let mut expected = vec![vec![]; b.basic_blocks.len()];
        for (i, data) in b.basic_blocks.iter().enumerate() {
            for s in simplify::successors(&data.terminator.as_ref().unwrap().kind) { expected[s.0 as usize].push(BasicBlock(i as u32)); }
        }
        let doms = Dominators::new(&b);
        for (i, preds) in expected.iter().enumerate() { assert_eq!(&doms.predecessors[i], &preds[..], "predecessors of bb{i}"); }
        assert_eq!(&doms.predecessors[1], &[BasicBlock(0), BasicBlock(0), BasicBlock(3)], "duplicate edges are kept, in block order");
        assert_eq!(doms.reverse_postorder[0], 0, "the start block leads the reverse postorder");
        assert!(!doms.is_reachable(BasicBlock(5)) && (0..5).all(|i| doms.is_reachable(BasicBlock(i))), "only bb5 is dead");
        let dom = |a, b| doms.dominates(BasicBlock(a), BasicBlock(b));
        assert!(dom(0, 4) && dom(3, 4) && dom(1, 1), "the entry and the loop head dominate the exit");
        assert!(!dom(1, 3) && !dom(2, 3) && !dom(3, 1), "neither branch arm dominates the join; the loop latch does not dominate its head");
    }
}
