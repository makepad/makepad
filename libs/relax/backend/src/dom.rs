//! Dominators and block layout order on RIR, shared by the emitters and the optimiser.

use crate::analysis::PredGraph;
use crate::regalloc::reachable;
use crate::rir::*;

/// Panic and unwind paths: blocks that can only end in `Unreachable` or `Resume`, and landing
/// pads (a block whose every successor is one, back to front until nothing changes). A panic
/// call in a function with cleanups is an `Invoke` whose normal successor is `Unreachable`: its
/// block is cold too, not only the blocks ending in `Unreachable`.
pub fn cold_blocks(f: &Func, reach: &[bool]) -> Vec<bool> {
    let nb = f.blocks.len();
    let mut cold = vec![false; nb];
    let mut seeded = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        match b.term {
            Term::Invoke(_, u) => cold[u as usize] = true,
            Term::Unreachable | Term::Resume => cold[bi] = true,
            _ => continue,
        }
        seeded = true;
    }
    if !seeded {
        return cold;
    }
    loop {
        let mut changed = false;
        for bi in (0..nb).rev() {
            if cold[bi] || !reach[bi] {
                continue;
            }
            let mut n = 0;
            let mut all = true;
            f.blocks[bi].term.for_succs(&f.ops, |s| {
                n += 1;
                all &= cold[s as usize];
            });
            if n > 0 && all {
                cold[bi] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    cold
}

/// `relayout`, returning the new order: per new block, the block it was.
pub fn relayout_order(f: &mut Func) -> Vec<u32> {
    let n = f.blocks.len();
    if n <= 1 {
        return (0..n as u32).collect();
    }
    let reach = reachable(f);
    let panic_path = cold_blocks(f, &reach);
    // blocks only reachable through unwind edges (cleanup pads) are cold
    let mut paths = Vec::new();
    let normal = if f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..))) {
        paths.resize(n, false);
        let mut st = vec![0u32];
        while let Some(b) = st.pop() {
            if std::mem::replace(&mut paths[b as usize], true) { continue; }
            match f.blocks[b as usize].term {
                Term::Invoke(t, _) => st.push(t),
                ref t => st.extend(t.succs(&f.ops)),
            }
        }
        &paths
    } else { &reach };
    // loop blocks: an equality of two values decides a search there (`find`, `position`, a key
    // compare per element): the hit is the rare way out of the scan
    // (RELAX_OPT=-searchlayout: off, A/B)
    let eq_test = |b: usize| match f.blocks[b].term {
        Term::Branch(c, ..) => f.blocks.insts(b).iter().rev().find(|i| {
            let mut d = false;
            i.defs(&f.ops, |v| d |= v == c);
            d
        }).is_some_and(|i| matches!(i, Inst::ICmp(Cond::Eq, _, _, x, y) if x != y)),
        _ => false,
    };
    let depth = (!crate::stats::opt_env_off("-searchlayout") && (0..n).any(|b| reach[b] && eq_test(b))).then(|| crate::regalloc::loop_depths(f, &reach));
    let search_hit = |b: usize| depth.as_ref().is_some_and(|d| d[b] > 0) && eq_test(b);
    let mut placed = vec![false; n];
    let mut order = Vec::with_capacity(n);
    let mut cold: Vec<u32> = Vec::new();
    let mut next = 0u32;
    let mut unplaced = 0;
    loop {
        let mut b = next;
        while !placed[b as usize] && reach[b as usize] {
            placed[b as usize] = true;
            if (panic_path[b as usize] || !normal[b as usize]) && b != 0 {
                cold.push(b);
            } else {
                order.push(b);
            }
            b = match f.blocks[b as usize].term {
                Term::Jump(t) | Term::Invoke(t, _) => t,
                Term::Branch(_, t, e) => {
                    // fall through to the true successor (then-block, loop body) unless it is
                    // placed already or a panic path, or the branch is a search's hit test in a
                    // loop (then the scan goes on next: the miss is what repeats)
                    let t_cold = panic_path[t as usize];
                    let e_first = !placed[e as usize] && !panic_path[e as usize] && search_hit(b as usize);
                    if !placed[t as usize] && !t_cold && !e_first {
                        t
                    } else {
                        e
                    }
                }
                _ => break,
            };
        }
        // Placement is monotone: earlier blocks never need to be searched again.
        while unplaced < n && (placed[unplaced] || !reach[unplaced]) {
            unplaced += 1;
        }
        if unplaced == n {
            break;
        }
        next = unplaced as u32;
    }
    order.extend(cold);
    reorder_blocks(f, &order);
    order
}

/// Reorder in place. Blocks omitted from the permutation are unreachable
/// and get distinct temporary destinations past the retained prefix.
pub(crate) fn reorder_blocks(f: &mut Func, order: &[u32]) {
    if order.iter().enumerate().all(|(i, b)| i as u32 == *b) {
        f.blocks.truncate(order.len());
        return;
    }
    let mut map = vec![u32::MAX; f.blocks.len()];
    for (i, b) in order.iter().enumerate() {
        map[*b as usize] = i as u32;
    }
    let mut discarded = order.len() as u32;
    for i in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(i);
        if map[i] == u32::MAX {
            map[i] = discarded;
            discarded += 1;
        } else {
            b.term.map_succs(&mut f.ops, |t| map[t as usize]);
        }
    }
    for i in 0..order.len() {
        while map[i] as usize != i {
            let j = map[i] as usize;
            f.blocks.swap(i, j);
            map.swap(i, j);
        }
    }
    f.blocks.truncate(order.len());
}

/// A borrowed CFG, or a flat predecessor list built in the given block order.
/// The caller can place both scratch arrays beside its other per-block data.
pub(crate) enum Preds<'a> {
    Cached(&'a PredGraph),
    Flat { off: &'a [u32], entries: Vec<u32> },
}

impl<'a> Preds<'a> {
    pub(crate) fn build(f: &Func, order: impl Iterator<Item = u32> + Clone, scratch: &'a mut [u32], mut edge: impl FnMut(u32, u32)) -> Self {
        let n = f.blocks.len();
        let (off, fill) = scratch.split_at_mut(n + 1);
        for b in order.clone() {
            for t in f.blocks[b as usize].term.succs(&f.ops) {
                off[t as usize + 1] += 1;
                edge(b, t);
            }
        }
        for i in 0..n {
            off[i + 1] += off[i];
        }
        fill.copy_from_slice(off);
        let mut entries = vec![0u32; off[n] as usize];
        for b in order {
            for t in f.blocks[b as usize].term.succs(&f.ops) {
                entries[fill[t as usize] as usize] = b;
                fill[t as usize] += 1;
            }
        }
        Self::Flat { off, entries }
    }
}

impl std::ops::Index<usize> for Preds<'_> {
    type Output = [u32];
    #[inline]
    fn index(&self, b: usize) -> &[u32] {
        match self {
            Self::Cached(p) => &p[b],
            Self::Flat { off, entries } => &entries[off[b] as usize..off[b + 1] as usize],
        }
    }
}

/// Immediate dominators (Cooper/Harvey/Kennedy) over reachable blocks; entry's idom is itself.
pub fn idoms(f: &Func) -> Vec<u32> {
    idoms_with_preds(f, None)
}

/// Accumulate each successor's common ancestor directly from outgoing edges.
/// A processed block must keep its parent: a natural back edge satisfies this
/// because the header dominates the latch. A newly reached or changed earlier
/// block needs another order or the iterative solver.
fn idoms_in_order(f: &Func, idom: &mut [u32], blocks: impl Iterator<Item = u32>, rank: impl Fn(u32) -> u32) -> bool {
    let mut in_order = true;
    for b in blocks {
        if idom[b as usize] == u32::MAX { continue; }
        f.blocks[b as usize].term.for_succs(&f.ops, |t| {
            let old = idom[t as usize];
            let (mut x, mut y) = (b, old);
            if old != u32::MAX {
                while x != y {
                    if rank(x) > rank(y) { x = idom[x as usize]; }
                    else { y = idom[y as usize]; }
                }
            }
            if x != old {
                in_order &= rank(t) > rank(b);
                if in_order { idom[t as usize] = x; }
            }
        });
        if !in_order { return false; }
    }
    true
}

/// Use the caller's reachable predecessors when it already needs them for a loop walk.
pub(crate) fn idoms_with_preds(f: &Func, cached: Option<&PredGraph>) -> Vec<u32> {
    let n = f.blocks.len();
    let mut idom = vec![u32::MAX; n];
    idom[0] = 0;
    if n == 1 || idoms_in_order(f, &mut idom, 0..n as u32, |b| b) { return idom; }
    // Reverse postorder puts all but retreating edges in forward order.
    let mut rpo: Vec<u32> = Vec::with_capacity(n);
    let mut order = vec![u32::MAX; n];
    let mut stack: Vec<(u32, bool)> = Vec::with_capacity(2 * n);
    stack.push((0, false));
    while let Some((b, done)) = stack.pop() {
        if done {
            rpo.push(b);
        } else if order[b as usize] == u32::MAX {
            order[b as usize] = 0;
            stack.push((b, true));
            for t in f.blocks[b as usize].term.succs(&f.ops).rev() {
                if order[t as usize] == u32::MAX { stack.push((t, false)); }
            }
        }
    }
    rpo.reverse();
    for (i, b) in rpo.iter().enumerate() {
        order[*b as usize] = i as u32;
    }
    idom[1..].fill(u32::MAX);
    if idoms_in_order(f, &mut idom, rpo.iter().copied(), |b| order[b as usize]) { return idom; }
    // A retreating edge changed a parent. Solve all joins to a fixpoint.
    idom[1..].fill(u32::MAX);
    let mut scratch;
    let preds = if let Some(p) = cached {
        Preds::Cached(p)
    } else {
        scratch = vec![0; 2 * n + 2];
        Preds::build(f, rpo.iter().copied(), &mut scratch, |_, _| {})
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new = u32::MAX;
            for &p in &preds[b as usize] {
                if idom[p as usize] == u32::MAX {
                    continue;
                }
                if new == u32::MAX {
                    new = p;
                } else {
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while order[x as usize] > order[y as usize] {
                            x = idom[x as usize];
                        }
                        while order[y as usize] > order[x as usize] {
                            y = idom[y as usize];
                        }
                    }
                    new = x;
                }
            }
            if new != u32::MAX && idom[b as usize] != new {
                idom[b as usize] = new;
                changed = true;
            }
        }
    }
    idom
}

/// A block in the dominator tree, four to a cache line. An unreachable block has the numbers
/// u32::MAX and `post` 0.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DomNode {
    /// the entry's is itself
    pub idom: u32,
    /// when a walk of the tree enters the block
    pub pre: u32,
    /// when the walk leaves it
    pub post: u32,
    /// the number of blocks that dominate it, itself left out
    pub depth: u32,
}

const _: () = assert!(size_of::<DomNode>() == 16 && !std::mem::needs_drop::<DomNode>());

impl DomNode {
    const UNREACHED: DomNode = DomNode { idom: u32::MAX, pre: u32::MAX, post: 0, depth: u32::MAX };
    /// This block dominates `b` (both reachable).
    #[inline]
    pub fn dominates(&self, b: &DomNode) -> bool {
        self.pre <= b.pre && b.post <= self.post
    }
}

/// Dominator-tree children, flat: block b's children (ascending) are
/// `child[off[b]..off[b + 1]]`.
pub struct DomKids {
    off: Vec<u32>,
    child: Vec<u32>,
}

impl std::ops::Index<usize> for DomKids {
    type Output = [u32];
    #[inline]
    fn index(&self, b: usize) -> &[u32] {
        &self.child[self.off[b] as usize..self.off[b + 1] as usize]
    }
}

/// Dominance over f's blocks (pre/post numbers of the dominator tree).
pub struct Dom {
    nodes: Vec<DomNode>,
}

impl Dom {
    pub fn new(f: &Func) -> Dom {
        Dom { nodes: dom_nodes(&idoms(f)).0 }
    }
    /// instruction (a, i) runs before (b, j) on every path from the entry to (b, j)
    /// (j == usize::MAX: b's terminator)
    pub fn before(&self, a: (u32, usize), b: (u32, usize)) -> bool {
        if a.0 == b.0 {
            return a.1 < b.1;
        }
        self.nodes[a.0 as usize].dominates(&self.nodes[b.0 as usize])
    }
}

/// A function's `dom_numbers`: the dominator tree for a caller that reads the numbers alone.
pub struct DomNumbers {
    pub pre: Vec<u32>,
    pub post: Vec<u32>,
}

impl DomNumbers {
    pub fn build(f: &Func) -> DomNumbers {
        let (pre, post, _) = dom_numbers(&idoms(f));
        DomNumbers { pre, post }
    }
}

/// `dom_nodes`, as the pre and the post numbers.
pub fn dom_numbers(idom: &[u32]) -> (Vec<u32>, Vec<u32>, DomKids) {
    let (nodes, children) = dom_nodes(idom);
    (nodes.iter().map(|n| n.pre).collect(), nodes.iter().map(|n| n.post).collect(), children)
}

/// The numbers `dom_nodes`' walk gives, when every parent is in front of its children: a block's
/// subtree of k blocks takes 2k ticks, right after those of the siblings in front of it.
fn number_in_order(nodes: &mut [DomNode]) {
    // `post` holds the subtree's ticks, then the next child's `pre`: past the last one, that is
    // the tick on which the walk leaves the block
    for b in (0..nodes.len()).rev() {
        let DomNode { idom: p, post: below, .. } = nodes[b];
        if p == u32::MAX { continue; }
        nodes[b].post = below + 2;
        if p as usize != b { nodes[p as usize].post += below + 2; }
    }
    for b in 0..nodes.len() {
        let DomNode { idom: p, post: ticks, .. } = nodes[b];
        if p == u32::MAX { continue; }
        let (pre, depth) = if p as usize == b { (0, 0) } else {
            let up = &mut nodes[p as usize];
            let pre = up.post;
            up.post += ticks;
            (pre, up.depth + 1)
        };
        nodes[b] = DomNode { idom: p, pre, post: pre + 1, depth };
    }
}

/// The dominator tree of the blocks with these immediate dominators.
pub fn dom_nodes(idom: &[u32]) -> (Vec<DomNode>, DomKids) {
    let n = idom.len();
    // (off[p + 2] counts p's children, then off[p + 1] is where its next one goes, and ends up
    // where they end)
    let mut off = vec![0u32; n + 2];
    // every parent is in front of its children
    let mut in_order = true;
    for b in 1..n {
        if idom[b] != u32::MAX && idom[b] as usize != b {
            off[idom[b] as usize + 2] += 1;
            in_order &= (idom[b] as usize) < b;
        }
    }
    for i in 2..n + 2 {
        off[i] += off[i - 1];
    }
    let mut child = vec![0u32; off[n + 1] as usize];
    for b in 1..n {
        if idom[b] != u32::MAX && idom[b] as usize != b {
            let at = &mut off[idom[b] as usize + 1];
            child[*at as usize] = b as u32;
            *at += 1;
        }
    }
    off.pop();
    let children = DomKids { off, child };
    let mut nodes: Vec<DomNode> = idom.iter().map(|&idom| DomNode { idom, ..DomNode::UNREACHED }).collect();
    if in_order {
        number_in_order(&mut nodes);
        return (nodes, children);
    }
    let mut clock = 0u32;
    let mut stack: Vec<(u32, bool)> = Vec::with_capacity(2 * n);
    stack.push((0, false));
    while let Some((b, done)) = stack.pop() {
        if done {
            nodes[b as usize].post = clock;
            clock += 1;
            continue;
        }
        let up = nodes[b as usize].idom;
        nodes[b as usize].pre = clock;
        nodes[b as usize].depth = if up == b { 0 } else { nodes[up as usize].depth + 1 };
        clock += 1;
        stack.push((b, true));
        for &c in children[b as usize].iter().rev() {
            stack.push((c, false));
        }
    }
    (nodes, children)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two ways to number a tree agree: on random trees, some with blocks outside, whose
    /// parents all come first, and on the same trees with the blocks renamed.
    #[test]
    fn both_numberings_of_a_tree_agree() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..200 {
            let n = 1 + next(40);
            let mut idom = vec![0u32; n];
            for b in 1..n {
                let p = next(b);
                idom[b] = if next(6) == 0 || idom[p] == u32::MAX { u32::MAX } else { p as u32 };
            }
            let (nodes, kids) = dom_nodes(&idom);
            // the walk by hand
            fn walk(b: u32, depth: u32, kids: &DomKids, clock: &mut u32, out: &mut [(u32, u32, u32)]) {
                out[b as usize] = (*clock, 0, depth);
                *clock += 1;
                for &c in &kids[b as usize] { walk(c, depth + 1, kids, clock, out); }
                out[b as usize].1 = *clock;
                *clock += 1;
            }
            let mut want = vec![(u32::MAX, 0, u32::MAX); n];
            walk(0, 0, &kids, &mut 0, &mut want);
            assert!(nodes.iter().map(|x| (x.pre, x.post, x.depth)).eq(want), "{idom:?}");
            for p in 0..n { assert!(kids[p].iter().copied().eq((1..n as u32).filter(|&b| idom[b as usize] == p as u32))); }
            // blocks 1.. in reverse: the parents come last, the entry stays
            let to = |b: u32| if b == 0 || b == u32::MAX { b } else { n as u32 - b };
            let mut turned = vec![0u32; n];
            for b in 0..n as u32 { turned[to(b) as usize] = to(idom[b as usize]); }
            let (nodes, kids) = dom_nodes(&turned);
            let mut want = vec![(u32::MAX, 0, u32::MAX); n];
            walk(0, 0, &kids, &mut 0, &mut want);
            assert!(nodes.iter().map(|x| (x.pre, x.post, x.depth)).eq(want), "{turned:?}");
        }
    }

    #[test]
    fn block_permutation_drops_holes_and_preserves_a_join() {
        let mut f = Func::new("join".into(), 0);
        let c = f.vreg(Cls::I);
        f.params.push(c.into());
        for i in 0..6 {
            f.block();
            f.blocks.set_term_pos(i, i as u64);
        }
        f.blocks[0].term = Term::Branch(c, 2, 4);
        f.blocks[1].term = Term::Jump(1);
        f.blocks[2].term = Term::Jump(5);
        f.blocks[4].term = Term::Jump(5);
        f.blocks[5].term = Term::Ret0;
        assert_eq!(idoms(&f), [0, u32::MAX, 0, u32::MAX, 0, 0]);
        reorder_blocks(&mut f, &[0, 4, 5, 2]);
        assert_eq!(f.blocks.iter().map(|b| b.term_pos()).collect::<Vec<_>>(), [0, 4, 5, 2]);
        assert_eq!(f.blocks[0].term, Term::Branch(c, 3, 1));
        assert_eq!(f.blocks[1].term, Term::Jump(2));
        assert_eq!(f.blocks[3].term, Term::Jump(2));
        assert_eq!(idoms(&f), [0, 0, 0, 0]);
        f.verify().unwrap();
    }
}
