//! Dominators and block layout order on RIR, shared by the emitters and the optimiser.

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
            for s in f.blocks[bi].term.succs() {
                n += 1;
                all &= cold[s as usize];
            }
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
                ref t => st.extend(t.succs()),
            }
        }
        &paths
    } else { &reach };
    // loop blocks: an equality of two values decides a search there (`find`, `position`, a key
    // compare per element): the hit is the rare way out of the scan
    // (RELAX_OPT=-searchlayout: off, A/B)
    let eq_test = |b: usize| match f.blocks[b].term {
        Term::Branch(c, ..) => f.blocks[b].insts.iter().rev().find(|i| {
            let mut d = false;
            i.defs(|v| d |= v == c);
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
    for (i, b) in f.blocks.iter_mut().enumerate() {
        if map[i] == u32::MAX {
            map[i] = discarded;
            discarded += 1;
        } else {
            b.term.map_succs(|t| map[t as usize]);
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
    Cached(&'a [Vec<u32>]),
    Flat { off: &'a [u32], entries: Vec<u32> },
}

impl<'a> Preds<'a> {
    pub(crate) fn build(f: &Func, order: impl Iterator<Item = u32> + Clone, scratch: &'a mut [u32], mut edge: impl FnMut(u32, u32)) -> Self {
        let n = f.blocks.len();
        let (off, fill) = scratch.split_at_mut(n + 1);
        for b in order.clone() {
            for t in f.blocks[b as usize].term.succs() {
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
            for t in f.blocks[b as usize].term.succs() {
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

/// Use the caller's reachable predecessors when it already needs them for a loop walk.
pub(crate) fn idoms_with_preds(f: &Func, cached: Option<&[Vec<u32>]>) -> Vec<u32> {
    let succs_of = |b: u32| f.blocks[b as usize].term.succs();
    let n = f.blocks.len();
    if n == 1 {
        return vec![0];
    }
    // On a forward-only graph block order is already topological. Each
    // successor accumulates the common ancestor of its predecessors, and
    // all parents used by the intersection are final. A retreating edge
    // falls back to the general reverse-postorder solver below.
    let mut idom = vec![u32::MAX; n];
    idom[0] = 0;
    let mut forward = true;
    'blocks: for bi in 0..n {
        if idom[bi] == u32::MAX { continue; }
        for t in f.blocks[bi].term.succs() {
            if t as usize <= bi {
                forward = false;
                break 'blocks;
            }
            let (mut x, mut y) = (bi as u32, idom[t as usize]);
            if y != u32::MAX {
                while x != y {
                    if x > y { x = idom[x as usize]; }
                    else { y = idom[y as usize]; }
                }
            }
            idom[t as usize] = x;
        }
    }
    if forward { return idom; }
    idom[1..].fill(u32::MAX);
    // reverse postorder
    let mut rpo: Vec<u32> = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut stack: Vec<(u32, bool)> = Vec::with_capacity(2 * n);
    stack.push((0, false));
    while let Some((b, done)) = stack.pop() {
        if done {
            rpo.push(b);
        } else if !std::mem::replace(&mut seen[b as usize], true) {
            stack.push((b, true));
            // pushed, then reversed in place: the first successor is visited first
            let at = stack.len();
            stack.extend(succs_of(b).map(|t| (t, false)));
            stack[at..].reverse();
        }
    }
    rpo.reverse();
    // one table: per block its reverse-postorder number, then the predecessor offsets, then the
    // fill cursors
    let mut table = vec![0u32; if cached.is_some() { n } else { 3 * n + 2 }];
    let (order, rest) = table.split_at_mut(n);
    order.fill(u32::MAX);
    for (i, b) in rpo.iter().enumerate() {
        order[*b as usize] = i as u32;
    }
    let mut retreats = false;
    let preds = if let Some(p) = cached {
        retreats = rpo.iter().any(|&b| p[b as usize].iter().any(|&a| order[a as usize] >= order[b as usize]));
        Preds::Cached(p)
    } else {
        Preds::build(f, rpo.iter().copied(), rest, |b, t| retreats |= order[t as usize] <= order[b as usize])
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
                // without a retreating edge every predecessor was final when read
                changed = retreats;
            }
        }
    }
    idom
}

/// Dominator-tree pre/post numbers: `a` dominates `b` iff pre[a] <= pre[b] && post[b] <= post[a].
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
    pre: Vec<u32>,
    post: Vec<u32>,
}

impl Dom {
    pub fn new(f: &Func) -> Dom {
        let idom = idoms(f);
        let (pre, post, _) = dom_numbers(&idom);
        Dom { pre, post }
    }
    /// instruction (a, i) runs before (b, j) on every path from the entry to (b, j)
    /// (j == usize::MAX: b's terminator)
    pub fn before(&self, a: (u32, usize), b: (u32, usize)) -> bool {
        if a.0 == b.0 {
            return a.1 < b.1;
        }
        let (x, y) = (a.0 as usize, b.0 as usize);
        self.pre[x] <= self.pre[y] && self.post[y] <= self.post[x]
    }
}

pub fn dom_numbers(idom: &[u32]) -> (Vec<u32>, Vec<u32>, DomKids) {
    let n = idom.len();
    let mut off = vec![0u32; n + 1];
    for b in 1..n {
        if idom[b] != u32::MAX && idom[b] as usize != b {
            off[idom[b] as usize + 1] += 1;
        }
    }
    for i in 0..n {
        off[i + 1] += off[i];
    }
    let mut fill = off.clone();
    let mut child = vec![0u32; off[n] as usize];
    for b in 1..n {
        if idom[b] != u32::MAX && idom[b] as usize != b {
            let p = idom[b] as usize;
            child[fill[p] as usize] = b as u32;
            fill[p] += 1;
        }
    }
    let children = DomKids { off, child };
    let mut pre = vec![u32::MAX; n];
    let mut post = vec![0u32; n];
    let mut clock = 0u32;
    let mut stack: Vec<(u32, bool)> = Vec::with_capacity(2 * n);
    stack.push((0, false));
    while let Some((b, done)) = stack.pop() {
        if done {
            post[b as usize] = clock;
            clock += 1;
            continue;
        }
        pre[b as usize] = clock;
        clock += 1;
        stack.push((b, true));
        for &c in children[b as usize].iter().rev() {
            stack.push((c, false));
        }
    }
    (pre, post, children)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_permutation_drops_holes_and_preserves_a_join() {
        let mut f = Func::new("join".into(), 0);
        let c = f.vreg(Cls::I);
        f.params.push(c);
        for i in 0..6 {
            f.block();
            f.blocks[i].term_pos = i as u64;
        }
        f.blocks[0].term = Term::Branch(c, 2, 4);
        f.blocks[1].term = Term::Jump(1);
        f.blocks[2].term = Term::Jump(5);
        f.blocks[4].term = Term::Jump(5);
        f.blocks[5].term = Term::Ret(vec![]);
        assert_eq!(idoms(&f), [0, u32::MAX, 0, u32::MAX, 0, 0]);
        reorder_blocks(&mut f, &[0, 4, 5, 2]);
        assert_eq!(f.blocks.iter().map(|b| b.term_pos).collect::<Vec<_>>(), [0, 4, 5, 2]);
        assert_eq!(f.blocks[0].term, Term::Branch(c, 3, 1));
        assert_eq!(f.blocks[1].term, Term::Jump(2));
        assert_eq!(f.blocks[3].term, Term::Jump(2));
        assert_eq!(idoms(&f), [0, 0, 0, 0]);
        f.verify().unwrap();
    }
}
