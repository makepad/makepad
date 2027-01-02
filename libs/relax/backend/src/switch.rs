//! Switch lowering: chains of compares of one integer value against constants (an integer or
//! `char` match, or an enum's discriminant match, in the order the arms were written) become the
//! cheapest of
//!   * a jump table (`Term::Switch`) for a dense set of values,
//!   * a packed value lookup or character mask in one or two integer registers,
//!   * bit tests (one shift-and-mask per target) for a few targets over a span of at most 64,
//!   * a balanced binary search over the case ranges, ending in one range test (`x - lo <= hi - lo`,
//!     unsigned) per range,
//! the way rustc's `SwitchInt` is lowered (LLVM's switch lowering: dense clusters, bit-test clusters
//! and a binary tree over the rest).
//!
//! Runs on the function just before register allocation (optimising tiers only): the optimiser's
//! passes see the original compare chains, so none of them has to know a multi-way terminator.
//! A chain is found as tests reachable from a head through comparisons of the same value
//! against constants. The value sets that reach each outcome are
//! tracked as ranges, so `a..=z`, `x == 3` and `x < 9` tests all join one switch. The chain's blocks
//! stay for their other entries and drop out when nothing else enters them.

use crate::regalloc::{for_defs, for_uses, term_uses};
use crate::rir::*;
use crate::stats::opt_off;

/// Shared with the middle end so one objective can travel all the way to lowering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SwitchObjective {
    #[default]
    Speed,
    SizeRaw,
    SizeCompressed,
    /// Late Wasm lowering with variable-width branch labels.
    SizeWasm,
}

/// A block that ends in `c = x <cond> k; branch c`: (x, cond, signed, k, taken, not taken).
#[derive(Clone, Copy)]
struct Test {
    x: VReg,
    cond: Cond,
    signed: bool,
    k: i64,
    /// An already lowered unsigned range: (x | bit) - base <= k.
    range: Option<(i64, i64)>,
    t: u32,
    e: u32,
}

impl Test {
    fn values(self, signed: bool) -> Ranges {
        let Some((base, bit)) = self.range else { return holds(self.cond, enc(self.k, signed)) };
        let mut r = Vec::new();
        let mut add = |start| {
            let lo = enc(start, signed);
            let hi = lo.wrapping_add(self.k as u64);
            if hi < lo {
                r.push((0, hi));
                r.push((lo, u64::MAX));
            } else {
                r.push((lo, hi));
            }
        };
        if bit != 0 { add(base ^ bit); }
        add(base);
        r
    }

    fn insts(self) -> usize {
        match self.range {
            None => 1,
            Some((_, 0)) => 2,
            Some(_) => 3,
        }
    }
}

// Clearing the bit gives the other range only if it stays set throughout
// the matched interval.
fn foldable_range(base: i64, width: i64, bit: i64) -> bool {
    bit > 0 && (bit as u64).is_power_of_two() && base & bit != 0
        && base >= 0 && width < bit - (base & (bit - 1))
}

/// An independent immediate may have been scheduled after the compare.
fn comparison(b: BlockRef<'_>, speed: bool) -> Option<&Inst> {
    match b.insts {
        [.., cmp @ Inst::ICmpI(_, _, d, x, _), Inst::Iconst(v, _)] if speed && v != d && v != x => Some(cmp),
        _ => b.insts.last(),
    }
}

/// Before switch lowering, an equality chain is a series of two-way
/// branches. Give one share to each case and to the default. Halving the
/// remaining mass at every test makes late cases look unreachable.
pub struct CaseWeights {
    // Discriminant, mismatch successor, and remaining cases including this one.
    tests: Vec<(VReg, u32, u32)>,
}

impl CaseWeights {
    pub fn new(f: &Func, rpo: impl DoubleEndedIterator<Item = usize>) -> Self {
        let mut tests = vec![(VReg(0), 0, 0); f.blocks.len()];
        for b in rpo.rev() {
            let block = f.blocks.at(b);
            let Term::Branch(c, t, e) = block.term else { continue };
            let Some(&Inst::ICmpI(cond, _, d, x, _)) = comparison(block, true) else { continue };
            if d != c || d == x || t == e { continue; }
            let next = match cond {
                Cond::Eq => e,
                Cond::Ne => t,
                _ => continue,
            };
            let (y, _, n) = tests[next as usize];
            tests[b] = (x, next, if x == y { n + 1 } else { 1 });
        }
        Self { tests }
    }

    pub fn share(&self, from: usize, to: u32, forward: usize) -> f64 {
        let (_, next, n) = self.tests[from];
        if forward == 2 && n > 1 {
            (if next == to { n } else { 1 }) as f64 / (n + 1) as f64
        } else {
            1.0 / forward as f64
        }
    }
}

/// Ranges of values in a total order (the signed domain is the signed values shifted to start at 0).
type Ranges = Vec<(u64, u64)>;

fn enc(v: i64, signed: bool) -> u64 {
    if signed {
        (v as u64) ^ (1 << 63)
    } else {
        v as u64
    }
}

fn dec(v: u64, signed: bool) -> i64 {
    if signed {
        (v ^ (1 << 63)) as i64
    } else {
        v as i64
    }
}

/// The values for which `x <cond> k` holds.
fn holds(cond: Cond, k: u64) -> Ranges {
    match cond {
        Cond::Eq => vec![(k, k)],
        Cond::Ne => {
            let mut v = Vec::new();
            if k > 0 {
                v.push((0, k - 1));
            }
            if k < u64::MAX {
                v.push((k + 1, u64::MAX));
            }
            v
        }
        Cond::Lt => {
            if k == 0 {
                Vec::new()
            } else {
                vec![(0, k - 1)]
            }
        }
        Cond::Le => vec![(0, k)],
        Cond::Gt => {
            if k == u64::MAX {
                Vec::new()
            } else {
                vec![(k + 1, u64::MAX)]
            }
        }
        Cond::Ge => vec![(k, u64::MAX)],
    }
}

fn intersect(a: &Ranges, b: &Ranges) -> Ranges {
    let mut out = Vec::new();
    for &(al, ah) in a {
        for &(bl, bh) in b {
            let (l, h) = (al.max(bl), ah.min(bh));
            if l <= h {
                out.push((l, h));
            }
        }
    }
    out
}

fn subtract(a: &Ranges, b: &[(u64, u64)]) -> Ranges {
    let mut cur: Ranges = a.clone();
    for &(bl, bh) in b {
        let mut next = Vec::with_capacity(cur.len() + 1);
        for (l, h) in cur {
            if bh < l || bl > h {
                next.push((l, h));
                continue;
            }
            if l < bl {
                next.push((l, bl - 1));
            }
            if h > bh {
                next.push((bh + 1, h));
            }
        }
        cur = next;
    }
    cur
}

/// Values written by skipped tests, in execution order. On a given edge even
/// the result of a comparison is a constant.
type Writes = Vec<(VReg, i64)>;

struct Chain<'a> {
    f: &'a Func,
    tests: &'a [Option<Test>],
    /// Blocks whose effects can be reproduced on the outgoing edges.
    lone: &'a [bool],
    uses: &'a [u32],
    live: &'a mut Option<crate::regalloc::LiveSets>,
    first_edge: u32,
    edges: Vec<(u32, Writes)>,
    x: VReg,
    signed: bool,
    budget: usize,
    cost: Option<Costs>,
    input_bytes: usize,
    leaves: Vec<(u32, Ranges)>,
}

enum Walk {
    Done,
    /// a relational compare of the other signedness: walk again in that domain
    Again(bool),
    Fail,
}

impl Chain<'_> {
    fn target(&mut self, b: u32, mut writes: Writes) -> u32 {
        if writes.is_empty() { return b; }
        let live = self.live.get_or_insert_with(|| crate::regalloc::live_in_sets(self.f, &crate::regalloc::reachable(self.f)));
        writes.retain(|(v, _)| live.has(b as usize, v.0));
        if writes.is_empty() { return b; }
        let index = self.edges.iter().position(|(to, w)| *to == b && *w == writes).unwrap_or_else(|| {
            self.edges.push((b, writes));
            self.edges.len() - 1
        });
        self.first_edge + index as u32
    }

    fn walk(&mut self, head: u32, todo: &mut Vec<(u32, Ranges, bool, Writes)>) -> Walk {
        // Keep long generated matches off the compiler stack. Push the false
        // edge first to retain the original depth-first leaf order.
        todo.clear();
        self.edges.clear();
        todo.push((head, vec![(0, u64::MAX)], true, Vec::new()));
        while let Some((b, s, first, mut writes)) = todo.pop() {
            if self.budget == 0 { return Walk::Fail; }
            self.budget -= 1;
            let Some(t) = self.tests[b as usize].filter(|t| t.x == self.x && (first || self.lone[b as usize])) else {
                let b = self.target(b, writes);
                match self.leaves.iter_mut().find(|l| l.0 == b) {
                    Some(l) => l.1.extend(s),
                    None => self.leaves.push((b, s)),
                }
                continue;
            };
            if let Some(cost) = self.cost { self.input_bytes += cost.branch(t.k); }
            if t.range.is_none() && !matches!(t.cond, Cond::Eq | Cond::Ne) && self.signed != t.signed {
                return Walk::Again(t.signed);
            }
            let p = t.values(self.signed);
            let yes = intersect(&s, &p);
            let no = subtract(&s, &p);
            let block = self.f.blocks.at(b as usize);
            let Term::Branch(c, _, _) = block.term else { unreachable!() };
            let reuse = !first && self.uses[c.0 as usize] > 1;
            if !first {
                if let [Inst::Iconst(v, k), Inst::ICmpI(..)] | [Inst::ICmpI(..), Inst::Iconst(v, k)] = block.insts {
                    if *v != c && self.uses[v.0 as usize] != 0 {
                        writes.retain(|(d, _)| d != v);
                        writes.push((*v, *k));
                    }
                }
                if reuse { writes.retain(|(d, _)| *d != c); }
            }
            if !no.is_empty() {
                let mut w = writes.clone();
                if reuse { w.push((c, 0)); }
                todo.push((t.e, no, false, w));
            }
            if !yes.is_empty() {
                if reuse { writes.push((c, 1)); }
                todo.push((t.t, yes, false, writes));
            }
        }
        Walk::Done
    }
}

/// A run of values that go to one block.
#[derive(Clone, Copy)]
struct Cluster {
    lo: u64,
    hi: u64,
    to: u32,
}

/// One result, either returned directly or assigned on every edge into a join.
#[derive(Clone, Copy, PartialEq)]
enum Exit {
    Return,
    Join(VReg, u32),
}

/// A small lookup table. Power-of-two field widths let a shift select a
/// field, with the low six bits indexing either word identically.
struct Packed {
    base: i64,
    len: u32,
    bits: u32,
    words: [u64; 2],
}

impl Packed {
    fn new(base: i64, len: u32, bits: u32) -> Self {
        Self { base, len, bits, words: [0; 2] }
    }

    fn set(&mut self, i: u32, k: u64) {
        let shift = i * self.bits;
        self.words[(shift / 64) as usize] |= k << (shift % 64);
    }
}

/// The middle end can already have turned the tail of a match into nested
/// selects. Follow the comparisons in priority order, splitting only the
/// values that actually reach this arm.
fn constant_arm(ops: &OpPool, b: BlockRef<'_>, x: VReg, uses: &[u32], ranges: &Ranges, values: &mut Vec<(u64, u64, i64)>, signed: bool) -> Option<Exit> {
    let dest = |i: &Inst| match *i {
        Inst::Iconst(d, _) | Inst::Mov(d, _) | Inst::Sel(d, ..) => Some(d),
        Inst::ICmpI(Cond::Eq | Cond::Ne, _, d, a, _) if a == x => Some(d),
        _ => None,
    };
    let mut v = dest(b.insts.last()?)?;
    let exit = match &b.term {
        Term::Jump(j) => Exit::Join(v, *j),
        _ if let Some(r) = ops.as_ret(&b.term) && *r == [v] => Exit::Return,
        _ => return None,
    };
    if let [Inst::Iconst(_, k)] = b.insts {
        values.extend(ranges.iter().map(|&(l, h)| (l, h, *k)));
        return Some(exit);
    }
    // At most 128 one-bit fields, each built from a compare, constant and select.
    // Only the final assignment may be visible outside this straight-line tree.
    if b.insts.len() > 3 * 128 + 2 { return None; }
    let mut defs = Vec::new();
    for (i, inst) in b.insts.iter().enumerate() {
        let d = dest(inst)?;
        if d == x || defs.iter().any(|&(r, _)| r == d) { return None; }
        if i + 1 != b.insts.len() && uses[d.0 as usize] != 1 { return None; }
        defs.push((d, i));
    }
    let mut consumed = 0;
    let mut get = |v, before| {
        let &(_, i) = defs.iter().find(|&&(r, i)| r == v && i < before)?;
        consumed += 1;
        Some((i, &b.insts[i]))
    };
    let mut rest = ranges.clone();
    let mut before = b.insts.len();
    loop {
        let (i, inst) = get(v, before)?;
        before = i;
        match *inst {
            Inst::Mov(_, a) => v = a,
            Inst::Iconst(_, k) => {
                values.extend(rest.into_iter().map(|(l, h)| (l, h, k)));
                break;
            }
            Inst::Sel(_, c, a, b) => {
                let (_, &Inst::ICmpI(cond, _, _, _, key)) = get(c, i)? else { return None };
                let (hit, miss) = if cond == Cond::Eq { (a, b) } else { (b, a) };
                let (_, &Inst::Iconst(_, k)) = get(hit, i)? else { return None };
                let key = enc(key, signed);
                if rest.iter().any(|&(l, h)| l <= key && key <= h) {
                    values.push((key, key, k));
                    rest = subtract(&rest, &[(key, key)]);
                }
                v = miss;
            }
            _ => return None,
        }
    }
    (consumed == defs.len()).then_some(exit)
}

fn lookup(f: &Func, leaves: &[(u32, Ranges)], x: VReg, uses: &[u32], signed: bool) -> Option<Node> {
    let mut values = Vec::new();
    let mut exit = None;
    for (to, ranges) in leaves {
        let e = constant_arm(&f.ops, f.blocks.at(*to as usize), x, uses, ranges, &mut values, signed)?;
        if exit.replace(e).is_some_and(|prev| prev != e) { return None; }
    }
    let default = values.iter().max_by_key(|&&(l, h, _)| h - l)?.2;
    values.retain(|&(_, _, v)| v != default);
    if values.len() < 3 { return None; }
    // Use offsets from any member so a dense run crossing zero or the sign
    // bit is still dense. Reject long ranges before narrowing the offsets.
    let anchor = values[0].0;
    let (mut lo, mut hi, mut min, mut max) = (0, 0, default, default);
    for &(l, h, v) in &values {
        let start = l.wrapping_sub(anchor) as i64;
        if h - l >= 128 || !(-127..=127).contains(&start) { return None; }
        lo = lo.min(start);
        hi = hi.max(start + (h - l) as i64);
        min = min.min(v);
        max = max.max(v);
    }
    let len = (hi - lo + 1) as u32;
    let offset = if (0..=u16::MAX as i64).contains(&min) && max <= u16::MAX as i64 { 0 } else { min };
    let bits = (64 - (max.wrapping_sub(offset) as u64).leading_zeros()).next_power_of_two();
    if bits > 16 || len * bits > 128 || (len * bits > 64 && values.len() < 5) { return None; }
    let base = anchor.wrapping_add(lo as u64);
    let mut table = Packed::new(dec(base, signed), len, bits);
    let mut slots = [default; 128];
    for (l, h, v) in values {
        let start = l.wrapping_sub(base) as usize;
        slots[start..=start + (h - l) as usize].fill(v);
    }
    for (i, &v) in slots[..len as usize].iter().enumerate() {
        table.set(i as u32, (v - offset) as u64);
    }
    Some(Node::Lookup { table, offset, default, exit: exit? })
}

enum Node {
    Goto(u32),
    Lookup { table: Packed, offset: i64, default: i64, exit: Exit },
    /// Two equal-sized ranges differing by a single bit.
    Fold { lo: i64, width: i64, bit: i64, to: u32, no: Box<Node> },
    /// One character class, optionally with a different out-of-range target.
    Class { table: Packed, yes: u32, no: u32, outside: u32 },
    /// `lo <= x <= hi` goes to `to`, else on
    Range { lo: u64, hi: u64, to: u32, no: Box<Node> },
    /// `x < pivot` goes left
    Split { pivot: u64, lt: Box<Node>, ge: Box<Node> },
    /// at most 64 values from `lo`: per target the mask of its values; others go `default`
    Bits { lo: u64, span: u64, groups: Vec<(u32, u64)>, default: u32 },
    Table { lo: u64, targets: Vec<u32>, default: u32 },
}

impl Node {
    fn has_table(&self) -> bool {
        match self {
            Node::Table { .. } => true,
            Node::Range { no, .. } | Node::Fold { no, .. } => no.has_table(),
            Node::Split { lt, ge, .. } => lt.has_table() || ge.has_table(),
            _ => false,
        }
    }
}

/// fewest clusters for a jump table on x86-64 / wasm (LLVM's default); `lower_switches` takes the
/// target's
pub const MIN_TABLE_CLUSTERS: usize = 4;
/// arm64: LLVM's AArch64 minimum (aarch64-min-jump-table-entries, 13): an indirect branch through
/// a table costs more than a short compare tree there; rustc's arm64 code of box3d's
/// `match simplex.count` (four cases) has no tables, Relax's had six per shape_distance call
pub const MIN_TABLE_CLUSTERS_ARM64: usize = 13;
/// Dense ARM64 loop switches can use a table from eight distinct arms, with at most two
/// extra slots beyond the cluster count. Smaller switches keep their compare trees.
pub const MIN_DENSE_LOOP_TABLE_ARM64: usize = 8;
/// jump table density: at most this many table entries per cluster
const MAX_SPAN_PER_CLUSTER: u128 = 4;
const MAX_TABLE: u128 = 4096;

fn cluster_span(cl: &[Cluster]) -> u128 {
    cl[cl.len() - 1].hi as u128 - cl[0].lo as u128 + 1
}

fn table_fits(span: u128, n: usize) -> bool {
    span <= MAX_TABLE && span <= MAX_SPAN_PER_CLUSTER * n as u128
}

struct Planner {
    default: u32,
    min_table: usize,
    min_dense_loop_table: usize,
    in_loop: bool,
}

impl Planner {
    fn class(&self, cl: &[Cluster], signed: bool) -> Option<Node> {
        let first = cl[0];
        let yes = first.to;
        // A punctuation or digit test can precede a pair such as 'e' | 'E'.
        if let [a, b, c] = cl {
            if a.to != b.to && b.to == c.to {
                if let Some(pair) = self.class(&cl[1..], signed) {
                    return Some(Node::Range { lo: a.lo, hi: a.hi, to: a.to, no: Box::new(pair) });
                }
            }
        }
        if let [a, b] = cl {
            let bit = a.lo ^ b.lo;
            if a.to == b.to && bit.is_power_of_two() && bit <= i32::MAX as u64
                && a.lo / bit == a.hi / bit && a.hi ^ bit == b.hi {
                return Some(Node::Fold {
                    lo: dec(b.lo, signed), width: (a.hi - a.lo) as i64, bit: bit as i64,
                    to: yes, no: Box::new(Node::Goto(self.default)),
                });
            }
        }
        let span = cluster_span(cl);
        if span > 128 || cl.len() < 3 { return None; }
        let no = cl.iter().find(|c| c.to != yes).map_or(self.default, |c| c.to);
        if no != self.default {
            // A final ASCII guard can leave two outcomes inside [0,127]
            // and a third outside. The complement must cover every hole.
            if cl.len() < 5 || cl.iter().any(|c| c.to != yes && c.to != no)
                || cl.windows(2).any(|p| p[0].hi + 1 != p[1].lo) {
                return None;
            }
        } else if span <= 64 {
            return None; // already handled by Bits
        }
        let mut table = Packed::new(dec(first.lo, signed), span as u32, 1);
        for c in cl.iter().filter(|c| c.to == yes) {
            for v in c.lo..=c.hi { table.set((v - first.lo) as u32, 1); }
        }
        Some(Node::Class { table, yes, no, outside: self.default })
    }

    fn bits(&self, cl: &[Cluster], span: u128, dests: &[u32]) -> Node {
        let lo = cl[0].lo;
        let mut groups: Vec<(u32, u64)> = dests.iter().map(|d| (*d, 0u64)).collect();
        for c in cl {
            let g = groups.iter_mut().find(|g| g.0 == c.to).unwrap();
            for v in c.lo..=c.hi {
                g.1 |= 1u64 << (v - lo);
            }
        }
        Node::Bits { lo, span: span as u64, groups, default: self.default }
    }

    fn table(&self, cl: &[Cluster], span: u128) -> Node {
        let lo = cl[0].lo;
        let mut targets = vec![self.default; span as usize];
        for c in cl {
            for v in c.lo..=c.hi {
                targets[(v - lo) as usize] = c.to;
            }
        }
        Node::Table { lo, targets, default: self.default }
    }

    fn ranges(&self, cl: &[Cluster]) -> Node {
        let mut node = Node::Goto(self.default);
        for c in cl.iter().rev() {
            node = Node::Range { lo: c.lo, hi: c.hi, to: c.to, no: Box::new(node) };
        }
        node
    }

    fn plan(&self, cl: &[Cluster]) -> Node {
        let n = cl.len();
        if n == 0 {
            return Node::Goto(self.default);
        }
        let span = cluster_span(cl);
        // distinct targets
        let mut dests: Vec<u32> = Vec::new();
        let mut cmps = 0usize;
        for c in cl {
            if !dests.contains(&c.to) {
                dests.push(c.to);
            }
            cmps += if c.lo == c.hi { 1 } else { 2 };
        }
        if span <= 64 && dests.len() <= 3 && ((dests.len() == 1 && cmps >= 3) || (dests.len() == 2 && cmps >= 5) || (dests.len() == 3 && cmps >= 6)) {
            return self.bits(cl, span, &dests);
        }
        // a table pays when its entries are mostly distinct clusters: few clusters over a wide span
        // (identifier characters, say) are cheaper as range compares or bit tests
        let dense_loop_ok = self.in_loop && n >= self.min_dense_loop_table && dests.len() >= self.min_dense_loop_table && span <= n as u128 + 2;
        if (n >= self.min_table || dense_loop_ok) && table_fits(span, n) {
            return self.table(cl, span);
        }
        if n <= 3 {
            return self.ranges(cl);
        }
        let mid = n / 2;
        Node::Split { pivot: cl[mid].lo, lt: Box::new(self.plan(&cl[..mid])), ge: Box::new(self.plan(&cl[mid..])) }
    }

    /// Keep a leading range test in front when it settles most of the case
    /// values. It costs a subtract, compare and branch (an OR more when folded),
    /// while a mask adds a word select, a shift and a second branch for the same
    /// hits, and a tree adds its pivots. Only the other values use those forms.
    /// `likely`: the measured share of the first arm, when there is one.
    fn lead(&self, cl: &[Cluster], first: Test, likely: Option<bool>, signed: bool) -> Option<Node> {
        let (base, bit) = first.range?;
        let hits = first.values(signed);
        let size = |r: &[(u64, u64)]| r.iter().map(|&(l, h)| (h - l) as u128 + 1).sum::<u128>();
        let total: u128 = cl.iter().map(|c| (c.hi - c.lo) as u128 + 1).sum();
        if !likely.unwrap_or(2 * size(&hits) > total) { return None; }
        let rest: Vec<Cluster> = cl.iter().flat_map(|c| {
            subtract(&vec![(c.lo, c.hi)], &hits).into_iter().map(|(lo, hi)| Cluster { lo, hi, to: c.to })
        }).collect();
        let no = if rest.is_empty() { Node::Goto(self.default) }
            else { self.class(&rest, signed).unwrap_or_else(|| self.plan(&rest)) };
        let no = Box::new(no);
        Some(if bit != 0 {
            Node::Fold { lo: base, width: first.k, bit, to: first.t, no }
        } else {
            let lo = enc(base, signed);
            Node::Range { lo, hi: lo.checked_add(first.k as u64)?, to: first.t, no }
        })
    }

    /// Price the linear chain, the whole-span forms, and the balanced tree whose
    /// children may each admit a cheaper form. None means a linear chain. Build
    /// its range nodes only if we actually need to emit them.
    fn compact(&self, cl: &[Cluster], cost: Costs) -> (usize, Option<Node>) {
        let n = cl.len();
        let span = cluster_span(cl);
        let base = dec(cl[0].lo, cost.signed);
        let mut bytes = cl.iter().map(|c| cost.range(*c)).sum();
        let mut node = None;
        // Native raw requires at least one cluster per two slots. For compression keep
        // padded tables out entirely, favouring repeated compare sequences.
        let slots = if cost.wasm {
            // Short tables tolerate holes because the default label costs one byte.
            if span <= 64 { n * 100 / 35 } else { 2 * n }
        } else if cost.compressed { n } else { 2 * n };
        if n >= self.min_table && span <= MAX_TABLE && span <= slots as u128 {
            let entry = if cost.wasm { if n < 128 { 1 } else { 2 } } else { 4 };
            let table = cost.dispatch(base) + entry * span as usize;
            if table < bytes {
                bytes = table;
                node = Some(self.table(cl, span));
            }
        }
        if span <= 64 {
            let mut dests = Vec::new();
            for c in cl {
                if !dests.contains(&c.to) {
                    dests.push(c.to);
                }
            }
            // Subtract, check the unsigned bound, then load, shift and test each mask.
            let bits = cost.alu(base) + cost.branch(span as i64 - 1) + dests.len() * if cost.wasm { 13 } else if cost.x64 { 18 } else { 16 };
            if bits < bytes {
                bytes = bits;
                node = Some(self.bits(cl, span, &dests));
            }
        }
        if n > 3 {
            let (lt, ge) = cl.split_at(n / 2);
            let pivot = ge[0].lo;
            let (a, left) = self.compact(lt, cost);
            let (b, right) = self.compact(ge, cost);
            let split = cost.branch(dec(pivot, cost.signed)) + a + b;
            if split < bytes {
                bytes = split;
                node = Some(Node::Split {
                    pivot,
                    lt: Box::new(left.unwrap_or_else(|| self.ranges(lt))),
                    ge: Box::new(right.unwrap_or_else(|| self.ranges(ge))),
                });
            }
        }
        (bytes, node)
    }
}

/// Wasm labels are ULEBs. On native targets assume short x64 branches,
/// one fallthrough, and a four-byte instruction elsewhere. Both native emitters
/// store a signed 32-bit displacement per table entry. No spill or layout costs.
#[derive(Clone, Copy)]
struct Costs {
    x64: bool,
    wasm: bool,
    signed: bool,
    compressed: bool,
}

impl Costs {
    fn alu(self, k: i64) -> usize {
        if self.wasm {
            // const opcode, signed LEB and the binary operation.
            let bits = 65 - (k ^ (k >> 63)).leading_zeros() as usize;
            2 + bits.div_ceil(7)
        } else if self.x64 {
            if i8::try_from(k).is_ok() { 4 } else if i32::try_from(k).is_ok() { 7 } else { 13 }
        } else if (-4095..=4095).contains(&k) { 4 } else { 8 }
    }

    fn branch(self, k: i64) -> usize {
        self.alu(k) + if self.x64 { 2 } else { 4 }
    }

    fn range(self, c: Cluster) -> usize {
        if c.lo == c.hi || c.hi == u64::MAX {
            self.branch(dec(c.lo, self.signed))
        } else if c.lo == 0 {
            self.branch(dec(c.hi, self.signed))
        } else {
            self.alu(dec(c.lo, self.signed)) + self.branch((c.hi - c.lo) as i64)
        }
    }

    fn dispatch(self, base: i64) -> usize {
        if self.wasm {
            // br_table, length and default. A wide base also needs the
            // i64 range check before wrapping to the i32 table index.
            3 + if base == 0 { 0 } else { self.alu(base) }
                + if (i32::MIN as i64..=u32::MAX as i64).contains(&base) { 0 } else { 12 }
        } else if self.x64 {
            // mov, cmp/jcc, lea, movsxd, add, jmp plus optional sub.
            29 + if base == 0 { 0 } else if i32::try_from(base).is_ok() { 7 } else { 13 }
        } else {
            // cmp/b.hi, adr, ldrsw, add, br plus optional sub.
            24 + if base == 0 { 0 } else if (1..4096).contains(&base) { 4 } else { 8 }
        }
    }
}

struct Emit<'a> {
    f: &'a mut Func,
    x: VReg,
    signed: bool,
    pos: u64,
}

impl Emit<'_> {
    fn int(&mut self, b: u32, i: Inst) {
        let mut blk = self.f.blocks.at_mut(b as usize);
        blk.push(i, self.pos);
    }
    fn reg(&mut self) -> VReg {
        self.f.vreg(Cls::I)
    }
    /// `c = x <cond> k`: an immediate form where the back ends encode `k` (a signed 32-bit
    /// immediate), else against a constant register.
    fn cmp_k(&mut self, b: u32, cond: Cond, signed: bool, c: VReg, x: VReg, k: i64) {
        if k as i32 as i64 == k {
            self.int(b, Inst::ICmpI(cond, signed, c, x, k));
        } else {
            let kr = self.iconst(b, k);
            self.int(b, Inst::ICmp(cond, signed, c, x, kr));
        }
    }
    /// `d = x - k` (64-bit), as `cmp_k`.
    fn sub_k(&mut self, b: u32, d: VReg, x: VReg, k: i64) {
        if k as i32 as i64 == k {
            self.int(b, Inst::IBinI(IOp::Sub, U64, d, x, k));
        } else {
            let kr = self.iconst(b, k);
            self.int(b, Inst::IBin(IOp::Sub, U64, d, x, kr));
        }
    }
    fn iconst(&mut self, b: u32, k: i64) -> VReg {
        let r = self.reg();
        self.int(b, Inst::Iconst(r, k));
        r
    }

    fn index(&mut self, b: u32, base: i64) -> VReg {
        if base == 0 { return self.x; }
        let d = self.reg();
        self.sub_k(b, d, self.x, base);
        d
    }

    fn extract(&mut self, b: u32, table: &Packed, index: VReg) -> VReg {
        let mut word = self.iconst(b, table.words[0] as i64);
        if table.len * table.bits > 64 && table.words[0] != table.words[1] {
            let high = self.iconst(b, table.words[1] as i64);
            let low = self.reg();
            self.cmp_k(b, Cond::Lt, false, low, index, (64 / table.bits) as i64);
            let selected = self.reg();
            self.int(b, Inst::Sel(selected, low, word, high));
            word = selected;
        }
        let mut shift = index;
        if table.bits > 1 {
            shift = self.reg();
            self.int(b, Inst::IBinI(IOp::Shl, U64, shift, index, table.bits.trailing_zeros() as i64));
        }
        let shifted = self.reg();
        self.int(b, Inst::IBin(IOp::Shr, U64, shifted, word, shift));
        let value = self.reg();
        self.int(b, Inst::IBinI(IOp::And, U64, value, shifted, (1 << table.bits) - 1));
        value
    }

    /// Block that runs `n`: its goto target, or a new block.
    fn block_for(&mut self, n: Node) -> u32 {
        if let Node::Goto(t) = n {
            return t;
        }
        let b = self.f.block();
        self.f.blocks.set_term_pos(b as usize, self.pos);
        self.fill(b, n);
        b
    }

    /// Writes `n` into the empty block `b`.
    fn fill(&mut self, b: u32, n: Node) {
        let signed = self.signed;
        match n {
            Node::Goto(t) => self.f.blocks[b as usize].term = Term::Jump(t),
            Node::Lookup { table, offset, default, exit } => {
                let i = self.index(b, table.base);
                let mut value = self.extract(b, &table, i);
                if offset != 0 {
                    let k = self.iconst(b, offset);
                    let d = self.reg();
                    self.int(b, Inst::IBin(IOp::Add, U64, d, value, k));
                    value = d;
                }
                let d = match exit {
                    Exit::Return => self.reg(),
                    Exit::Join(d, _) => d,
                };
                let valid = self.reg();
                if table.bits == 1 && default == 0 && offset == 0 {
                    self.cmp_k(b, Cond::Lt, false, valid, i, table.len as i64);
                    self.int(b, Inst::IBin(IOp::And, U64, d, valid, value));
                } else {
                    let other = self.iconst(b, default);
                    self.cmp_k(b, Cond::Lt, false, valid, i, table.len as i64);
                    self.int(b, Inst::Sel(d, valid, value, other));
                }
                self.f.blocks[b as usize].term = match exit {
                    Exit::Return => Term::Ret1(d),
                    Exit::Join(_, j) => Term::Jump(j),
                };
            }
            Node::Fold { lo, width, bit, to, no } => {
                let no = self.block_for(*no);
                let folded = self.reg();
                self.int(b, Inst::IBinI(IOp::Or, U64, folded, self.x, bit));
                let c = self.reg();
                if width == 0 {
                    self.cmp_k(b, Cond::Eq, false, c, folded, lo);
                } else {
                    let delta = self.reg();
                    self.sub_k(b, delta, folded, lo);
                    self.cmp_k(b, Cond::Le, false, c, delta, width);
                }
                self.f.blocks[b as usize].term = Term::Branch(c, to, no);
            }
            Node::Class { table, yes, no, outside } => {
                let i = self.index(b, table.base);
                let valid = self.reg();
                self.cmp_k(b, Cond::Lt, false, valid, i, table.len as i64);
                let inside = self.f.block();
                self.f.blocks.set_term_pos(inside as usize, self.pos);
                self.f.blocks[b as usize].term = Term::Branch(valid, inside, outside);
                let bit = self.extract(inside, &table, i);
                self.f.blocks[inside as usize].term = Term::Branch(bit, yes, no);
            }
            Node::Range { lo, hi, to, no } => {
                let no = self.block_for(*no);
                let c = self.reg();
                let x = self.x;
                let (rl, rh) = (dec(lo, signed), dec(hi, signed));
                if lo == hi {
                    self.cmp_k(b, Cond::Eq, false, c, x, rl);
                } else if lo == 0 {
                    self.cmp_k(b, Cond::Le, signed, c, x, rh);
                } else if hi == u64::MAX {
                    self.cmp_k(b, Cond::Ge, signed, c, x, rl);
                } else {
                    let t = self.reg();
                    self.sub_k(b, t, x, rl);
                    self.cmp_k(b, Cond::Le, false, c, t, hi.wrapping_sub(lo) as i64);
                }
                self.f.blocks[b as usize].term = Term::Branch(c, to, no);
            }
            Node::Split { pivot, lt, ge } => {
                let lt = self.block_for(*lt);
                let ge = self.block_for(*ge);
                let c = self.reg();
                let x = self.x;
                self.cmp_k(b, Cond::Lt, signed, c, x, dec(pivot, signed));
                self.f.blocks[b as usize].term = Term::Branch(c, lt, ge);
            }
            Node::Bits { lo, span, groups, default } => {
                // t = x - lo; if t > span - 1 { default }; then per target: (mask >> t) & 1
                let x = self.x;
                let t = self.reg();
                self.sub_k(b, t, x, dec(lo, signed));
                let inr = self.reg();
                self.cmp_k(b, Cond::Le, false, inr, t, span as i64 - 1);
                let n = groups.len();
                let blocks: Vec<u32> = groups
                    .iter()
                    .map(|_| {
                        let nb = self.f.block();
                        self.f.blocks.set_term_pos(nb as usize, self.pos);
                        nb
                    })
                    .collect();
                self.f.blocks[b as usize].term = Term::Branch(inr, blocks[0], default);
                for (i, (to, mask)) in groups.into_iter().enumerate() {
                    let at = blocks[i];
                    let m = self.iconst(at, mask as i64);
                    let s = self.reg();
                    self.int(at, Inst::IBin(IOp::Shr, U64, s, m, t));
                    let bit = self.reg();
                    self.int(at, Inst::IBinI(IOp::And, U64, bit, s, 1));
                    let no = if i + 1 < n { blocks[i + 1] } else { default };
                    self.f.blocks[at as usize].term = Term::Branch(bit, to, no);
                }
            }
            Node::Table { lo, targets, default } => {
                let x = self.x;
                self.f.blocks[b as usize].term = Term::Switch(x, self.f.ops.new_switch(SwitchTable::new(dec(lo, signed), targets, default)));
            }
        }
    }
}

/// Switch lowering of every chain of `f` (see the module comment). None when nothing changed; else
/// the new function and, per its block, the block of `f` whose execution frequency it shares (the
/// blocks are renumbered, and block frequencies are by number).
pub fn lower_switches(options: &relax_session::Options, f: &Func, min_table: usize) -> Option<(Func, Vec<u32>)> {
    lower_switches_with_objective(options, f, min_table, SwitchObjective::Speed)
}

/// Lower once with the selected objective. A driver passing the result to an
/// emitter that also lowers switches should set `no_jump_tables` there to keep
/// the chosen compare chains (including when this returns None).
pub fn lower_switches_with_objective(options: &relax_session::Options, f: &Func, min_table: usize, objective: SwitchObjective) -> Option<(Func, Vec<u32>)> {
    lower(options, f, min_table, min_table, false, objective)
}

/// lower_switches; `size_first`: only chains that become a jump table or bit tests (smaller than
/// the compares), never a binary search (more compares than the chain: code that ships and runs
/// rarely, a wasm export's O1 bodies, keeps its chains).
pub fn lower_switches_sized(options: &relax_session::Options, f: &Func, min_table: usize, size_first: bool) -> Option<(Func, Vec<u32>)> {
    lower_switches_with_dense(options, f, min_table, min_table, size_first)
}

pub(crate) fn lower_switches_with_dense(options: &relax_session::Options, f: &Func, min_table: usize, min_dense_loop_table: usize, size_first: bool) -> Option<(Func, Vec<u32>)> {
    lower(options, f, min_table, min_dense_loop_table, size_first, SwitchObjective::Speed)
}

#[cfg(any(test, feature = "cross-backends"))]
pub(crate) fn lower_wasm(options: &relax_session::Options, f: &Func) -> Option<(Func, Vec<u32>)> {
    lower_switches_with_objective(options, f, 3, SwitchObjective::SizeWasm)
}

fn lower(options: &relax_session::Options, f: &Func, min_table: usize, min_dense_loop_table: usize, size_first: bool, objective: SwitchObjective) -> Option<(Func, Vec<u32>)> {
    if options.no_jump_tables || f.baseline() {
        return None;
    }
    let speed = objective == SwitchObjective::Speed && !size_first;
    let hot_arm = speed && !opt_off(options, "-hotarm");
    let masks = speed && !opt_off(options, "-swmask");
    let lut = speed && !opt_off(options, "-swlut");
    let select = speed && !opt_off(options, "-ifconv") && !opt_off(options, "-lateif");
    // Avoid allocating the switch analysis for functions with no candidates.
    let mut cands = 0usize;
    let mut choice = false;
    for b in &f.blocks {
        if let Term::Branch(_, t, e) = b.term {
            choice |= select && t != e && [t, e].iter().any(|&a| matches!(f.blocks[a as usize].term, Term::Jump(_) | any_ret!()));
        }
        if let (Term::Branch(c, _, _), Some(Inst::ICmpI(_, _, d, _, _) | Inst::ICmp(_, _, d, _, _))) = (&b.term, comparison(b, speed)) {
            if d == c {
                cands += 1;
            }
        }
    }
    if !choice && cands < (if lut { 1 } else if masks { 2 } else { 3 }) {
        return None;
    }
    let nv = f.vregs.len();
    let mut uses = vec![0u32; nv];
    let mut ndef = vec![0u32; nv];
    let mut kval: Vec<i64> = vec![0; nv];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::Iconst(d, k) = i {
                kval[d.0 as usize] = *k;
            }
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 2;
    }
    let konst = |v: VReg| -> Option<i64> {
        if ndef[v.0 as usize] != 1 {
            return None;
        }
        // single definition: an Iconst anywhere (the def dominates its uses)
        let k = kval[v.0 as usize];
        Some(k)
    };
    let is_const = {
        let mut m = vec![false; nv];
        for b in &f.blocks {
            for i in b.insts {
                if let Inst::Iconst(d, _) = i {
                    m[d.0 as usize] = ndef[d.0 as usize] == 1;
                }
            }
        }
        m
    };
    let konst = |v: VReg| -> Option<i64> { if is_const[v.0 as usize] { konst(v) } else { None } };
    let nb = f.blocks.len();
    // Only pay for live-in sets where the selector has enough uses for a table.
    let restore = |x: VReg| speed
        && cands >= min_dense_loop_table && uses[x.0 as usize] as usize >= min_dense_loop_table;
    let mut tests: Vec<Option<Test>> = vec![None; nb];
    let mut scheduled = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e {
            continue;
        }
        tests[bi] = match comparison(b, speed) {
            Some(Inst::ICmpI(cond, signed, d, x, k)) if *d == c && *x != c => Some(Test { x: *x, cond: *cond, signed: *signed, k: *k, range: None, t, e }),
            Some(Inst::ICmp(cond, signed, d, x, y)) if *d == c && *x != c && *y != c => match (konst(*x), konst(*y)) {
                (_, Some(k)) => Some(Test { x: *x, cond: *cond, signed: *signed, k, range: None, t, e }),
                (Some(k), None) => Some(Test { x: *y, cond: swap(*cond), signed: *signed, k, range: None, t, e }),
                _ => None,
            },
            _ => None,
        }.filter(|test| uses[c.0 as usize] == 1 || restore(test.x));
        if masks && uses[c.0 as usize] == 1 {
            // Unsigned subtraction tests made by the range folder. Only the
            // full-width operation wraps at the same boundary as our ranges.
            if let [prefix @ .., Inst::IBinI(IOp::Sub, U64, delta, x, base),
                Inst::ICmpI(cond @ (Cond::Le | Cond::Lt), false, d, a, k)] = b.insts {
                if *d != c || a != delta || uses[a.0 as usize] != 1 || x == a || *x == c || *k <= 0 { continue; }
                let width = *k - i64::from(*cond == Cond::Lt);
                let mut value = *x;
                let mut bit = 0;
                if let Some(Inst::IBinI(IOp::Or, U64, d, src, mask)) = prefix.last() {
                    if d == x && *src != c && src != x && src != a && uses[x.0 as usize] == 1
                        && foldable_range(*base, width, *mask) {
                        value = *src;
                        bit = *mask;
                    } else if src == x && d != x && prefix.len() == 1 && uses[d.0 as usize] == 1 && ndef[d.0 as usize] == 1 {
                        scheduled.push((bi, *d, *mask));
                    }
                }
                tests[bi] = Some(Test { x: value, cond: *cond, signed: false, k: width, range: Some((*base, bit)), t, e });
            }
        }
    }
    // An extra immediate can be restored at the target, unless it changes
    // the value being tested. The compare's own single-use constant dies.
    let mut lone: Vec<bool> = f.blocks.iter().enumerate().map(|(bi, b)| match (tests[bi], b.insts) {
        (Some(t), _) if t.range.is_some() => b.insts.len() == t.insts(),
        (Some(_), [_]) => true,
        (Some(t), [Inst::Iconst(k, _), Inst::ICmpI(..)] | [Inst::ICmpI(..), Inst::Iconst(k, _)]) => restore(t.x) && *k != t.x,
        (Some(t), [Inst::Iconst(k, kv), Inst::ICmp(_, _, _, x, y)]) => *kv == t.k && uses[k.0 as usize] == 1 && (y == k && *x == t.x || x == k && *y == t.x),
        _ => false,
    }).collect();
    let wasm = objective == SwitchObjective::SizeWasm;
    let cost = (objective != SwitchObjective::Speed).then(|| {
        // A shared suffix survives a rewrite. Stop at it and price it separately
        // so no head gets credit for removing somebody else's compares.
        let mut entered = vec![false; nb];
        entered[0] = true;
        for b in &f.blocks {
            for s in b.term.succs(&f.ops) {
                if std::mem::replace(&mut entered[s as usize], true) {
                    lone[s as usize] = false;
                }
            }
        }
        Costs {
            wasm,
            x64: !wasm && options.target.starts_with("x86_64-"),
            signed: false,
            compressed: objective == SwitchObjective::SizeCompressed,
        }
    });
    let mut is_link = vec![false; nb];
    for bi in 0..nb {
        if let Some(t) = tests[bi] {
            for s in [t.t, t.e] {
                let s = s as usize;
                if s != bi && lone[s] && matches!(tests[s], Some(u) if u.x == t.x) {
                    is_link[s] = true;
                }
            }
        }
    }
    let mut out: Option<Func> = None;
    let mut live = None;
    let mut depths: Option<Vec<u32>> = None;
    // per block of the result: the block of `f` whose execution frequency it shares
    let mut origin: Vec<u32> = (0..nb as u32).collect();
    let mut todo = Vec::new();
    for head in 0..nb {
        let Some(h) = tests[head] else { continue };
        if is_link[head] {
            continue;
        }
        let linked = [h.t, h.e].iter().any(|&to| lone[to as usize] && tests[to as usize].is_some_and(|t| t.x == h.x));
        if !linked && !(lut && [h.t, h.e].iter().any(|&b| {
            let arm = f.blocks.at(b as usize);
            matches!(arm.term, Term::Jump(_) | any_ret!()) && matches!(arm.insts.first(), Some(Inst::ICmpI(..)))
        })) { continue; }
        // Size walks stop at shared successors. Each test can contribute at
        // most two edges, including the edges to the leaves.
        let budget = if wasm { 2 * nb + 1 } else { 600 };
        let first_edge = out.as_ref().map_or(nb, |g| g.blocks.len()) as u32;
        let mut chain = Chain {
            f, tests: &tests, lone: &lone, uses: &uses, live: &mut live, first_edge, edges: Vec::new(),
            x: h.x, signed: false, budget, cost, input_bytes: 0, leaves: Vec::new(),
        };
        let mut tries = 0;
        let ok = loop {
            chain.leaves.clear();
            chain.budget = budget;
            chain.input_bytes = 0;
            match chain.walk(head as u32, &mut todo) {
                Walk::Done => break true,
                Walk::Again(s) if tries == 0 => {
                    tries += 1;
                    chain.signed = s;
                }
                _ => break false,
            }
        };
        if !ok {
            continue;
        }
        let signed = chain.signed;
        let mut leaves = std::mem::take(&mut chain.leaves);
        let packed = if lut && chain.edges.is_empty() { lookup(f, &leaves, h.x, &uses, signed) } else { None };
        // per target: sorted merged ranges
        for l in &mut leaves {
            l.1.sort();
            let mut m: Ranges = Vec::new();
            for &(lo, hi) in &l.1 {
                match m.last_mut() {
                    Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                    _ => m.push((lo, hi)),
                }
            }
            l.1 = m;
        }
        // the default: the target covering the most values
        let measure = |r: &Ranges| -> u128 { r.iter().map(|(l, h)| *h as u128 - *l as u128 + 1).sum() };
        let di = (0..leaves.len()).max_by_key(|i| measure(&leaves[*i].1)).unwrap();
        let default = leaves[di].0;
        let mut cl: Vec<Cluster> = Vec::new();
        for (i, (to, rs)) in leaves.iter().enumerate() {
            if i != di {
                for &(lo, hi) in rs {
                    cl.push(Cluster { lo, hi, to: *to });
                }
            }
        }
        cl.sort_by_key(|c| c.lo);
        let n = cl.len();
        // A shared tail can need a different set of constants for every arm.
        // Spend at most the compare and branch per cluster on restoring them.
        if n == 0 || chain.edges.iter().map(|(_, writes)| writes.len() + 1).sum::<usize>() > 2 * n {
            continue;
        }
        // Compute depths on the original CFG only when a dense chain can use the lower threshold.
        // Nested loop bodies can be visited repeatedly, so share this analysis across chain heads.
        let in_loop = min_dense_loop_table < min_table && n >= min_dense_loop_table && n < min_table && {
            let span = cluster_span(&cl);
            span <= n as u128 + 2 && table_fits(span, n)
                && depths.get_or_insert_with(|| crate::regalloc::loop_depths(f, &crate::regalloc::reachable(f)))[head] > 0
        };
        let planner = Planner { default, min_table, min_dense_loop_table, in_loop };
        let node = if let Some(node) = packed.or_else(|| if masks { planner.class(&cl, signed) } else { None }) {
            node
        } else if n < 3 && !(masks && budget - chain.budget > 2 * n + 1) {
            continue;
        } else if hot_arm && n == 3 && budget - chain.budget <= 2 * n + 1
            && [h.t, h.e].iter().any(|&to| {
                let count = f.blocks.count(to as usize);
                let total = f.blocks.count(head);
                if total > 0.0 && count >= 0.0 {
                    count > total * 0.5 && leaves.iter().any(|l| l.0 == to)
                } else {
                    to == default
                }
            }) {
            // A short chain already reaches the likely arm in one test. Sorting
            // the other ranges can split a single else into several tests, e.g.
            // x >= k, then x == 1. Each binary test adds two visits to the walk.
            continue;
        } else if let Some(cost) = cost {
            let (bytes, node) = planner.compact(&cl, Costs { signed, ..cost });
            if bytes >= chain.input_bytes {
                continue;
            }
            node.unwrap_or_else(|| planner.ranges(&cl))
        } else {
            planner.plan(&cl)
        };
        if size_first && !matches!(node, Node::Table { .. } | Node::Bits { .. }) {
            continue;
        }
        // A jump table settles every case at once.
        let node = if masks && matches!(node, Node::Class { .. } | Node::Bits { .. } | Node::Split { .. })
            && !node.has_table() && leaves.iter().any(|l| l.0 == h.t) {
            let (count, total) = (f.blocks.count(h.t as usize), f.blocks.count(head));
            let likely = (total > 0.0 && count >= 0.0).then(|| count > total * 0.5);
            planner.lead(&cl, h, likely, signed).unwrap_or(node)
        } else { node };
        let g = out.get_or_insert_with(|| f.clone());
        let pos = g.blocks.term_pos(head);
        // The head still executes. Keep its compare if another use needs it.
        let mut hb = g.blocks.at_mut(head);
        if matches!(hb.term, Term::Branch(c, _, _) if uses[c.0 as usize] == 1) {
            let i = hb.insts().len() - 1 - usize::from(matches!(hb.insts().last(), Some(Inst::Iconst(..))));
            let start = i + 1 - h.insts();
            hb.remove_range(start..=i);
        }
        let mut em = Emit { f: g, x: h.x, signed, pos };
        for (to, writes) in chain.edges {
            let edge = em.f.block();
            origin.push(to);
            for (d, k) in writes { em.int(edge, Inst::Iconst(d, k)); }
            em.f.blocks.set_term_pos(edge as usize, pos);
            em.f.blocks[edge as usize].term = Term::Jump(to);
        }
        let before = em.f.blocks.len();
        em.fill(head as u32, node);
        for _ in before..em.f.blocks.len() {
            origin.push(head as u32);
        }
    }
    let reorder = !scheduled.is_empty() && !opt_off(options, "-swfold");
    if choice || reorder {
        let entries = entry_counts(f);
        if choice { convert_choices(f, &uses, &is_link, &entries, &mut out); }
        if reorder {
            // A fold was scheduled before an independent range with the same
            // hit. Try the wider folded interval first so its hits skip the
            // second test, without changing either target.
            for (head, y, bit) in scheduled {
                let Some(a @ Test { range: Some((lo, 0)), .. }) = tests[head] else { continue };
                let next = a.e as usize;
                let Some(b @ Test { range: Some((base, 0)), .. }) = tests[next] else { continue };
                if b.x != y || b.t != a.t || b.k <= a.k || !foldable_range(base, b.k, bit)
                    || entries[next] != 1 || !lone[next] || f.blocks.count(head) > 0.0 { continue; }
                if out.as_ref().is_some_and(|g| [head, next].iter().any(|&i| g.blocks[i].term != f.blocks[i].term)) { continue; }
                let g = out.get_or_insert_with(|| f.clone());
                // Both temporaries in each range have only the local use.
                // Keep their identities and the outgoing edges in place.
                for (i, start, x, base, width) in [(head, 1, y, base, b.k), (next, 0, a.x, lo, a.k)] {
                    let Inst::IBinI(_, _, d, ..) = f.blocks.insts(i)[start] else { unreachable!() };
                    let Term::Branch(c, ..) = f.blocks[i].term else { unreachable!() };
                    g.blocks.at_mut(i).set(start, Inst::IBinI(IOp::Sub, U64, d, x, base));
                    g.blocks.at_mut(i).set(start + 1, Inst::ICmpI(Cond::Le, false, c, d, width));
                }
            }
        }
    }
    let mut g = out?;
    let order = crate::dom::relayout_order(&mut g);
    let origin: Vec<u32> = order.iter().map(|b| origin[*b as usize]).collect();
    Some((g, origin))
}

/// One cheap integer expression. Only the last destination escapes the arm.
/// A temporary must have its sole read in the very next instruction, so it
/// can keep its register even if both arms execute. The final assignment
/// always waits for the select (including an in-place update or a swap).
struct Arm<'a> {
    code: &'a [Inst],
    dst: VReg,
    cost: usize,
}

impl<'a> Arm<'a> {
    fn read(ops: &OpPool, b: BlockRef<'a>, uses: &[u32]) -> Option<Self> {
        if b.insts.len() > 5 { return None; }
        let mut last = None;
        let mut cost = 0;
        for (i, inst) in b.insts.iter().enumerate() {
            let d = match *inst {
                Inst::Mov(d, _) | Inst::Iconst(d, _) => d,
                Inst::IBin(IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor, _, d, ..)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr, _, d, ..)
                | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::Conv(Conv::IntToInt(_), d, _)
                | Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) => {
                    cost += 1;
                    d
                }
                _ => return None,
            };
            if let Some(next) = b.insts.get(i + 1) {
                let mut local = false;
                next.for_uses(ops, |v| local |= v == d);
                if !local || uses[d.0 as usize] != 1 { return None; }
            }
            last = Some(d);
        }
        let dst = if let Some(r) = ops.as_ret(&b.term) {
            let &[d] = r else { return None };
            if last.is_some_and(|v| v != d) { return None; }
            d
        } else {
            last?
        };
        (cost <= 3).then_some(Self { code: b.insts, dst, cost })
    }

    fn emit(&self, em: &mut Emit<'_>, head: u32) -> VReg {
        let Some((last, prefix)) = self.code.split_last() else { return self.dst };
        for i in prefix { em.int(head, i.clone()); }
        if let Inst::Mov(_, v) = *last { return v; }
        let temp = em.reg();
        let mut result = last.clone();
        match &mut result {
            Inst::Iconst(d, _) | Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..)
            | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::Conv(_, d, _)
            | Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) => *d = temp,
            _ => unreachable!(),
        }
        em.int(head, result);
        temp
    }
}

/// Incoming edges, including the implicit entry into the first block.
pub(crate) fn entry_counts(f: &Func) -> Vec<u32> {
    let mut entries = vec![0u32; f.blocks.len()];
    entries[0] = 1;
    for b in &f.blocks {
        for s in b.term.succs(&f.ops) { entries[s as usize] += 1; }
    }
    entries
}

/// After switch selection, catch arithmetic arms and direct returns missed
/// by the earlier copy/compare pass. Never speculate memory, division, calls,
/// or the branch that guards a trap.
fn convert_choices(f: &Func, uses: &[u32], links: &[bool], entries: &[u32], out: &mut Option<Func>) {
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e || links[bi] || out.as_ref().is_some_and(|g| !matches!(g.blocks[bi].term, Term::Branch(d, _, _) if d == c)) { continue; }
        // Preserve the emitter's memory-operand float compare and single
        // bit branch. Materializing these conditions can cost more than
        // the branch and destroys the fused instruction.
        match b.insts {
            [.., Inst::FCmp(_, _, d, ..)] if *d == c => continue,
            [.., Inst::IBinI(IOp::And, _, v, _, mask), Inst::ICmpI(Cond::Eq | Cond::Ne, _, d, a, 0)]
                if *d == c && v == a && (*mask as u64).is_power_of_two() => continue,
            _ => {}
        }
        let (mut yes, no) = (f.blocks.at(t as usize), f.blocks.at(e as usize));
        let mut guard = None;
        let mut taken = t;
        // (a && b) ? x : y, e.g. choosing a digit conversion by radix.
        if let (Term::Branch(next, hit, miss), [cmp @ (Inst::ICmp(..) | Inst::ICmpI(..))]) = (&yes.term, yes.insts) {
            if *miss == e && entries[t as usize] == 1 && uses[next.0 as usize] == 1
                && matches!(Cmp::of(cmp), Some((d, _)) if d == *next) {
                guard = Some((*next, cmp));
                taken = *hit;
                yes = f.blocks.at(taken as usize);
            }
        }
        let (a, z, join) = match (&yes.term, &no.term) {
            (Term::Jump(j), _) if *j == e => (true, false, Some(e)),
            (_, Term::Jump(j)) if *j == taken => (false, true, Some(taken)),
            (Term::Jump(j), Term::Jump(k)) if j == k => (true, true, Some(*j)),
            (any_ret!(), any_ret!()) => (true, true, None),
            _ => continue,
        };
        if taken == e || (a && entries[taken as usize] != 1) || (z && entries[e as usize] != 1 + u32::from(guard.is_some())) { continue; }
        if b.count() > 0.0 && [(a, yes), (z, no)].iter().any(|&(arm, block)| {
            arm && block.count() >= 0.0 && (block.count() < b.count() * 0.1 || block.count() > b.count() * 0.9)
        }) { continue; }
        let left = if a { Arm::read(&f.ops, yes, uses) } else { None };
        let right = if z { Arm::read(&f.ops, no, uses) } else { None };
        if (a && left.is_none()) || (z && right.is_none()) { continue; }
        let Some(dst) = left.as_ref().or(right.as_ref()).map(|arm| arm.dst) else { continue };
        if left.iter().chain(&right).any(|arm| f.cls(arm.dst) != Cls::I || (join.is_some() && arm.dst != dst)) { continue; }
        let cost = left.iter().chain(&right).map(|arm| arm.cost).sum::<usize>();
        if cost > if guard.is_some() { 4 } else { 3 } { continue; }
        let head = bi as u32;
        let mut em = Emit { f: out.get_or_insert_with(|| f.clone()), x: c, signed: false, pos: b.term_pos() };
        let cond = if let Some((next, cmp)) = guard {
            em.int(head, cmp.clone());
            let combined = em.reg();
            em.int(head, Inst::Sel(combined, c, next, c));
            combined
        } else { c };
        let x = left.map_or(dst, |arm| arm.emit(&mut em, head));
        let y = right.map_or(dst, |arm| arm.emit(&mut em, head));
        let d = if join.is_some() { dst } else { em.reg() };
        em.int(head, Inst::Sel(d, cond, x, y));
        em.f.blocks[bi].term = join.map_or_else(|| Term::Ret1(d), Term::Jump);
    }
}

fn swap(c: Cond) -> Cond {
    match c {
        Cond::Eq => Cond::Eq,
        Cond::Ne => Cond::Ne,
        Cond::Lt => Cond::Gt,
        Cond::Le => Cond::Ge,
        Cond::Gt => Cond::Lt,
        Cond::Ge => Cond::Le,
    }
}

/// Per block: its `Term::Switch` (min 0) needs no range test -- every predecessor reaches it on
/// the edge of an unsigned `x < k` / `x <= k` test of the switch value that fits the table (an
/// enum match whose arms past the table were split off first: rustc's `otherwise: unreachable`).
/// The emitters then index the table straight away.
pub fn switch_in_range(f: &Func) -> Vec<bool> {
    let n = f.blocks.len();
    let mut out = vec![false; n];
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Switch(..))) {
        return out;
    }
    let reach = crate::regalloc::reachable(f);
    let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (bi, b) in f.blocks.iter().enumerate() {
        if reach[bi] {
            for t in b.term.succs(&f.ops) {
                preds[t as usize].push(bi as u32);
            }
        }
    }
    // The initial call reaches block zero without traversing any backedge.
    for (bi, b) in f.blocks.iter().enumerate().skip(1) {
        let Term::Switch(x, tab) = &b.term else { continue };
        let tab = f.ops.switch(*tab);
        if !reach[bi] || tab.min != 0 || preds[bi].is_empty() {
            continue;
        }
        let mut redefined = false;
        for i in b.insts {
            for_defs(&f.ops, i, |d| redefined |= d == *x);
        }
        if redefined {
            continue;
        }
        let len = tab.targets.len() as i64;
        let ok = preds[bi].iter().all(|&p| {
            let pb = f.blocks.at(p as usize);
            let Term::Branch(c, t, e) = pb.term else { return false };
            if t == e {
                return false;
            }
            // the compare that last defines c, and x not redefined after it
            let mut fact = None;
            for i in pb.insts.iter().rev() {
                let mut dc = false;
                let mut dx = false;
                for_defs(&f.ops, i, |d| {
                    dc |= d == c;
                    dx |= d == *x;
                });
                if dx {
                    break;
                }
                if dc {
                    if let Inst::ICmpI(cond, false, _, a, k) = *i {
                        if a == *x {
                            fact = Some((cond, k));
                        }
                    }
                    break;
                }
            }
            let Some((cond, k)) = fact else { return false };
            // the largest x on the edge into the switch block
            let hi = match (cond, t as usize == bi) {
                (Cond::Lt, true) | (Cond::Ge, false) => k.checked_sub(1),
                (Cond::Le, true) | (Cond::Gt, false) => Some(k),
                _ => None,
            };
            matches!(hi, Some(h) if h >= 0 && h < len)
        });
        out[bi] = ok;
    }
    out
}

#[cfg(test)]
#[path = "tests/switch_ifconv.rs"]
mod switch_ifconv;

#[cfg(test)]
mod tests {
    use super::*;
    use SwitchObjective::{SizeCompressed, SizeRaw, Speed};

    // Each arm both writes and returns its one-based index. Zero is the default.
    fn cases(keys: &[i64], signed: bool, arms: usize) -> Func {
        let mut f = Func::new("switch_cases".into(), 0);
        let (x, out) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([x, out]);
        f.push_ret(Cls::I);
        let mut test = f.block();
        let mut targets = Vec::new();
        for i in 0..=arms {
            let v = f.vreg(Cls::I);
            let t = f.block();
            let mut b = f.blocks.at_mut(t as usize);
            b.set_insts(vec![Inst::Iconst(v, i as i64), Inst::Store(Mem::Int(8, false), out, 0, v)], 0);
            b.term = Term::Ret1(v);
            targets.push(t);
        }
        for (i, &key) in keys.iter().enumerate() {
            // Relations at the endpoints force the chain to use the intended order.
            let cond = match (signed, key) {
                (true, i64::MIN) => Cond::Le,
                (true, i64::MAX) | (false, -1) => Cond::Ge,
                _ => Cond::Eq,
            };
            let c = f.vreg(Cls::I);
            let next = if i + 1 == keys.len() { targets[0] } else { f.block() };
            let insts = if i32::try_from(key).is_ok() {
                vec![Inst::ICmpI(cond, signed, c, x, key)]
            } else {
                let k = f.vreg(Cls::I);
                vec![Inst::Iconst(k, key), Inst::ICmp(cond, signed, c, x, k)]
            };
            let mut b = f.blocks.at_mut(test as usize);
            b.set_insts(insts, 0);
            b.term = Term::Branch(c, targets[1 + i % arms], next);
            test = next;
        }
        f.verify().unwrap();
        f
    }

    #[test]
    fn checked_backedge_does_not_constrain_the_entry_selector() {
        let mut f = Func::new("entry_switch".into(), 0);
        let x = f.vreg(Cls::I);
        let c = f.vreg(Cls::I);
        f.params.push(x.into());
        let entry = f.block();
        let check = f.block();
        let exit = f.block();
        f.blocks[0].term = Term::Switch(x, f.ops.new_switch(SwitchTable::new(0, vec![check, exit], exit)));
        let mut b = f.blocks.at_mut(check as usize);
        b.push(Inst::ICmpI(Cond::Lt, false, c, x, 2), 0);
        b.term = Term::Branch(c, entry, exit);
        f.blocks[exit as usize].term = Term::Ret0;
        f.verify().unwrap();
        assert!(!switch_in_range(&f)[0]);
    }

    #[test]
    fn wasm_tables_cover_short_padded_and_long_dense_matches() {
        let options = relax_session::Options::default();
        for keys in [vec![0, 3, 7], (0..680).collect()] {
            let f = cases(&keys, false, keys.len());
            let (g, _) = lower_wasm(&options, &f).unwrap();
            g.verify().unwrap();
            // Eight 85-label tables cost less than 680 two-byte entries.
            let mut tables: Vec<_> = g.blocks.iter().filter_map(|b| match &b.term {
                Term::Switch(_, t) => Some(g.ops.switch(*t)),
                _ => None,
            }).collect();
            tables.sort_by_key(|t| t.min);
            assert_eq!(tables.len(), if keys.len() == 680 { 8 } else { 1 });
            let mut next = 0;
            for table in tables {
                assert_eq!(table.min, next);
                assert_eq!(table.targets.len(), if keys.len() == 680 { 85 } else { 8 });
                for &t in &table.targets {
                    let index = keys.binary_search(&next);
                    assert_eq!(t == table.default, index.is_err());
                    let want = index.map_or(0, |i| i as i64 + 1);
                    assert!(matches!(g.blocks.insts(t as usize)[0], Inst::Iconst(_, v) if v == want));
                    next += 1;
                }
            }
            assert_eq!(next, keys.last().unwrap() + 1);
        }
        let sparse = cases(&[1, 2000, 5000], false, 3);
        assert!(lower_wasm(&options, &sparse).is_none());
    }

    #[test]
    fn size_costs_include_dispatch_and_padding() {
        let mut options = relax_session::Options::default();
        let small = cases(&[0, 1, 2, 3], false, 4);
        let padded = cases(&(0..25).filter(|&x| x != 12).collect::<Vec<_>>(), false, 24);
        for target in ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"] {
            options.target = target.into();
            let lower = |f, goal| lower_switches_with_objective(&options, f, MIN_TABLE_CLUSTERS, goal);
            // A dense four-entry table loses to four comparisons on both targets.
            assert!(lower(&small, Speed).is_some());
            assert!(lower(&small, SizeRaw).is_none());
            assert!(lower(&small, SizeCompressed).is_none());
            let (g, _) = lower(&padded, SizeRaw).unwrap();
            assert!(matches!(&g.blocks[0].term, Term::Switch(_, t) if { let t = g.ops.switch(*t); t.targets.len() == 25 && t.targets[12] == t.default }));
            // A split into two unpadded tables may still win.
            if let Some((g, _)) = lower(&padded, SizeCompressed) {
                assert!(g.blocks.iter().all(|b| match &b.term {
                    Term::Switch(_, t) => {
                        let t = g.ops.switch(*t);
                        !t.targets.contains(&t.default)
                    }
                    _ => true,
                }));
            }
        }
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn native_switch_dispatch_and_size() {
        #[cfg(target_arch = "aarch64")]
        use crate::arm64 as native;
        #[cfg(target_arch = "x86_64")]
        use crate::x64 as native;

        let check = |keys: Vec<i64>, signed, arms, expected_slots: [usize; 3]| {
            let f = cases(&keys, signed, arms);
            let options = relax_session::Options::default();
            let (legacy, origin) = lower_switches_sized(&options, &f, MIN_TABLE_CLUSTERS, false).unwrap();
            let mut lengths = Vec::new();
            let mut slots = Vec::new();
            let mut emit = options.clone();
            emit.no_jump_tables = true;
            for goal in [Speed, SizeRaw, SizeCompressed] {
                let lowered = lower_switches_with_objective(&options, &f, MIN_TABLE_CLUSTERS, goal);
                if goal == Speed {
                    let (g, map) = lowered.as_ref().unwrap();
                    assert_eq!(*map, origin);
                    assert!(legacy.same_body_mapped(&mut |v| v, g, &mut |v| v));
                }
                let g = lowered.as_ref().map_or(&f, |(g, _)| g);
                g.verify().unwrap();
                slots.push(g.blocks.iter().map(|b| match &b.term {
                    Term::Switch(_, t) => g.ops.switch(*t).targets.len(),
                    _ => 0,
                }).sum::<usize>());
                // Include inline jump tables in measured text, with no second switch pass.
                let body = native::compile(&emit, g, &native::Env::standalone(true)).unwrap();
                assert!(body.relocs.is_empty());
                lengths.push(body.text_len);
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: this standalone leaf takes an integer and a writable word,
                // returns an integer, and the code mapping outlives every call.
                let run: extern "C" fn(i64, *mut u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let neighbours = keys.iter().flat_map(|k| [k.wrapping_sub(1), *k, k.wrapping_add(1)]);
                for x in (-256..=256).chain([i64::MIN, i64::MAX]).chain(neighbours) {
                    let want = keys.iter().position(|&k| x == k).map_or(0, |i| (1 + i % arms) as u64);
                    let mut out = u64::MAX;
                    let got = run(x, &mut out);
                    assert_eq!((got, out), (want, want), "{goal:?} {x}");
                }
            }
            assert_eq!(slots, expected_slots);
            lengths
        };
        let lengths = check((0..16).map(|k| 4 * k).collect(), false, 16, [61, 0, 0]);
        eprintln!("16 cases at stride 4, native text bytes (speed, raw, compressed) = {lengths:?}");
        assert!(lengths[1] < lengths[0] && lengths[2] < lengths[0]);
        check((0..24).map(|k| i64::MIN + k).collect(), true, 24, [24; 3]);
        check((0..24).map(|k| i64::MAX - k).collect(), true, 24, [24; 3]);
        check((-24..0).collect(), false, 24, [24; 3]);
        check(vec![i64::MIN, i64::MAX, -1, 0, 1], true, 5, [0; 3]);
        check((0..8).map(|k| -64 + 9 * k).collect(), false, 1, [0; 3]);
        check((0..24).chain(1000..1024).collect(), false, 48, [48; 3]);
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[test]
    fn switch_restores_live_writes_per_edge() {
        #[cfg(target_arch = "aarch64")]
        use crate::arm64 as native;
        #[cfg(target_arch = "x86_64")]
        use crate::x64 as native;

        let mut f = cases(&(0..24).collect::<Vec<_>>(), false, 24);
        let mut tests = vec![0];
        for i in 0..23 {
            let Term::Branch(_, _, e) = f.blocks[tests[i]].term else { unreachable!() };
            tests.push(e as usize);
        }
        let Term::Branch(first, arm, _) = f.blocks[0].term else { unreachable!() };
        f.blocks[arm as usize].term = Term::Ret1(first);
        let Term::Branch(c, shared, _) = f.blocks[tests[5]].term else { unreachable!() };
        let value = f.vreg(Cls::I);
        let out = f.params[1];
        // Four edges to the same block need different values. Both registers
        // have multiple definitions, and the first comparison is also read
        // on its false path.
        for (i, k, at) in [(5, 42, 0), (7, 51, 1)] {
            let mut b = f.blocks.at_mut(tests[i]);
            b.insert(at, Inst::Iconst(value, k), 0);
        }
        for i in 6..=8 {
            let mut b = f.blocks.at_mut(tests[i]);
            if i == 8 {
                let Inst::ICmpI(_, _, r, _, _) = &mut *b.inst_mut(0) else { unreachable!() };
                *r = c;
            }
            let Term::Branch(d, t, _) = &mut b.term else { unreachable!() };
            *t = shared;
            if i == 8 {
                *d = c;
            }
        }
        let mut b = f.blocks.at_mut(shared as usize);
        b.set_insts(vec![Inst::Store(Mem::Int(8, false), out.vreg, 0, value)], 0);
        b.term = Term::Ret1(c);
        f.verify().unwrap();
        let mut opts = relax_session::Options::default();
        let (g, origin) = lower_switches(&opts, &f, MIN_TABLE_CLUSTERS_ARM64).unwrap();
        g.verify().unwrap();
        assert_eq!(origin.len(), g.blocks.len());
        assert!(matches!(&g.blocks[0].term, Term::Switch(_, t) if g.ops.switch(*t).targets.len() == 24));
        opts.no_jump_tables = true;
        let body = native::compile(&opts, &g, &native::Env::standalone(true)).unwrap();
        let code = crate::exec::Code::new(&body.code).unwrap();
        // SAFETY: this standalone leaf receives an integer and a writable word,
        // returns an integer, and the code mapping outlives every call.
        let run: extern "C" fn(i64, *mut u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for x in -1..=24 {
            let want = match x {
                5 => (1, 42),
                6 => (0, 42),
                7 => (0, 51),
                8 => (1, 51),
                0..=23 => (x as u64 + 1, x as u64 + 1),
                _ => (0, 0),
            };
            let mut observed = u64::MAX;
            assert_eq!((run(x, &mut observed), observed), want, "key {x}");
        }

        // A write to the selector starts a new chain.
        let mut b = f.blocks.at_mut(tests[14]);
        b.insert(0, Inst::Iconst(f.params[0].vreg, 14), 0);
        opts.no_jump_tables = false;
        let (g, _) = lower_switches(&opts, &f, MIN_TABLE_CLUSTERS_ARM64).unwrap();
        g.verify().unwrap();
        assert!(matches!(&g.blocks[0].term, Term::Switch(_, t) if g.ops.switch(*t).targets.len() == 14));
    }

    #[test]
    fn arm64_dense_loop_switch_uses_table_at_8_to_12_cases() {
        fn table_len(cases: usize, arms: usize, holes: usize, in_loop: bool) -> Option<usize> {
            let mut f = Func::new("state_switch".into(), 0);
            let state = f.vreg(Cls::I);
            f.params.push(state.into());
            f.push_ret(Cls::I);
            let entry = f.block();
            let head = f.block();
            let exit = f.block();
            f.blocks[entry as usize].term = Term::Jump(head);
            f.blocks[exit as usize].term = Term::Ret1(state);
            let mut targets = Vec::new();
            for arm in 0..arms {
                let target = f.block();
                let mut block = f.blocks.at_mut(target as usize);
                block.push(Inst::IBinI(IOp::Add, U64, state, state, (arm + 1) as i64), 0);
                block.term = Term::Jump(if in_loop { head } else { exit });
                targets.push(target);
            }
            let mut test = head;
            for i in 0..cases {
                let key = if i < cases / 2 { i } else { i + holes };
                let next = if i + 1 == cases { exit } else { f.block() };
                let cmp = f.vreg(Cls::I);
                let mut block = f.blocks.at_mut(test as usize);
                block.push(Inst::ICmpI(Cond::Eq, false, cmp, state, key as i64), 0);
                block.term = Term::Branch(cmp, targets[i % arms], next);
                test = next;
            }
            let (g, _) = lower_switches_with_dense(
                &relax_session::Options::default(), &f, MIN_TABLE_CLUSTERS_ARM64, MIN_DENSE_LOOP_TABLE_ARM64, false,
            ).expect("the compare chain should be lowered");
            g.verify().unwrap();
            g.blocks.iter().find_map(|b| match &b.term {
                Term::Switch(_, table) => Some(g.ops.switch(*table).targets.len()),
                _ => None,
            })
        }

        for n in [8, 10, 12] {
            assert_eq!(table_len(n, n, 0, true), Some(n), "dense {n}-arm loop");
        }
        for n in [4, 6, 7] {
            assert_eq!(table_len(n, n, 0, true), None, "small {n}-arm loop");
        }
        assert_eq!(table_len(10, 10, 0, false), None, "ten arms outside a loop");
        assert_eq!(table_len(13, 13, 0, false), Some(13), "ordinary ARM64 threshold");
        assert_eq!(table_len(10, 10, 30, true), None, "ten loop arms spanning forty slots");
        assert_eq!(table_len(10, 8, 2, true), Some(12), "eight distinct arms and two holes");
        assert_eq!(table_len(10, 7, 2, true), None, "only seven distinct arms");
        assert_eq!(table_len(10, 8, 3, true), None, "three holes exceed the dense threshold");
    }
}
