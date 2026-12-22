//! Switch lowering: chains of compares of one integer value against constants (an integer or
//! `char` match, or an enum's discriminant match, in the order the arms were written) become the
//! cheapest of
//!   * a jump table (`Term::Switch`) for a dense set of values,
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
    t: u32,
    e: u32,
}

/// An independent immediate may have been scheduled after the compare.
fn comparison(b: &Block, speed: bool) -> Option<&Inst> {
    match b.insts.as_slice() {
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
            let block = &f.blocks[b];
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

fn subtract(a: &Ranges, b: &Ranges) -> Ranges {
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
            if !matches!(t.cond, Cond::Eq | Cond::Ne) && self.signed != t.signed {
                return Walk::Again(t.signed);
            }
            let p = holds(t.cond, enc(t.k, self.signed));
            let yes = intersect(&s, &p);
            let no = subtract(&s, &p);
            let block = &self.f.blocks[b as usize];
            let Term::Branch(c, _, _) = block.term else { unreachable!() };
            let reuse = !first && self.uses[c.0 as usize] > 1;
            if !first {
                if let [Inst::Iconst(v, k), Inst::ICmpI(..)] | [Inst::ICmpI(..), Inst::Iconst(v, k)] = block.insts.as_slice() {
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

enum Node {
    Goto(u32),
    /// `lo <= x <= hi` goes to `to`, else on
    Range { lo: u64, hi: u64, to: u32, no: Box<Node> },
    /// `x < pivot` goes left
    Split { pivot: u64, lt: Box<Node>, ge: Box<Node> },
    /// at most 64 values from `lo`: per target the mask of its values; others go `default`
    Bits { lo: u64, span: u64, groups: Vec<(u32, u64)>, default: u32 },
    Table { lo: u64, targets: Vec<u32>, default: u32 },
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
        let blk = &mut self.f.blocks[b as usize];
        blk.insts.push(i);
        blk.pos.push(self.pos);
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

    /// Block that runs `n`: its goto target, or a new block.
    fn block_for(&mut self, n: Node) -> u32 {
        if let Node::Goto(t) = n {
            return t;
        }
        let b = self.f.block();
        self.f.blocks[b as usize].term_pos = self.pos;
        self.fill(b, n);
        b
    }

    /// Writes `n` into the empty block `b`.
    fn fill(&mut self, b: u32, n: Node) {
        let signed = self.signed;
        match n {
            Node::Goto(t) => self.f.blocks[b as usize].term = Term::Jump(t),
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
                        self.f.blocks[nb as usize].term_pos = self.pos;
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
                self.f.blocks[b as usize].term = Term::Switch(x, std::sync::Arc::new(SwitchTable::new(dec(lo, signed), targets, default)));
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
    if options.no_jump_tables || f.baseline {
        return None;
    }
    // cheap pre-scan: a chain needs a few blocks ending in a compare and a branch on it
    let speed = objective == SwitchObjective::Speed && !size_first;
    let mut cands = 0usize;
    for b in &f.blocks {
        if let (Term::Branch(c, _, _), Some(Inst::ICmpI(_, _, d, _, _) | Inst::ICmp(_, _, d, _, _))) = (&b.term, comparison(b, speed)) {
            if d == c {
                cands += 1;
            }
        }
    }
    if cands < 3 {
        return None;
    }
    let nv = f.vregs.len();
    let mut uses = vec![0u32; nv];
    let mut ndef = vec![0u32; nv];
    let mut kval: Vec<i64> = vec![0; nv];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in &b.insts {
            for_uses(i, |u| uses[u.0 as usize] += 1);
            for_defs(i, |d| ndef[d.0 as usize] += 1);
            if let Inst::Iconst(d, k) = i {
                kval[d.0 as usize] = *k;
            }
        }
        term_uses(&b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    for p in &f.params {
        ndef[p.0 as usize] += 2;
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
            for i in &b.insts {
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
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e {
            continue;
        }
        tests[bi] = match comparison(b, speed) {
            Some(Inst::ICmpI(cond, signed, d, x, k)) if *d == c && *x != c => Some(Test { x: *x, cond: *cond, signed: *signed, k: *k, t, e }),
            Some(Inst::ICmp(cond, signed, d, x, y)) if *d == c && *x != c && *y != c => match (konst(*x), konst(*y)) {
                (_, Some(k)) => Some(Test { x: *x, cond: *cond, signed: *signed, k, t, e }),
                (Some(k), None) => Some(Test { x: *y, cond: swap(*cond), signed: *signed, k, t, e }),
                _ => None,
            },
            _ => None,
        }.filter(|test| uses[c.0 as usize] == 1 || restore(test.x));
    }
    // An extra immediate can be restored at the target, unless it changes
    // the value being tested. The compare's own single-use constant dies.
    let mut lone: Vec<bool> = f.blocks.iter().enumerate().map(|(bi, b)| match (tests[bi], b.insts.as_slice()) {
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
            for s in b.term.succs() {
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
        if n < 3 || chain.edges.iter().map(|(_, writes)| writes.len() + 1).sum::<usize>() > 2 * n {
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
        let node = if let Some(cost) = cost {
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
        let g = out.get_or_insert_with(|| f.clone());
        let pos = g.blocks[head].term_pos;
        // The head still executes. Keep its compare if another use needs it.
        let hb = &mut g.blocks[head];
        if matches!(hb.term, Term::Branch(c, _, _) if uses[c.0 as usize] == 1) {
            let i = hb.insts.len() - 1 - usize::from(matches!(hb.insts.last(), Some(Inst::Iconst(..))));
            hb.insts.remove(i);
            if i < hb.pos.len() { hb.pos.remove(i); }
        }
        let mut em = Emit { f: g, x: h.x, signed, pos };
        for (to, writes) in chain.edges {
            let edge = em.f.block();
            origin.push(to);
            for (d, k) in writes { em.int(edge, Inst::Iconst(d, k)); }
            em.f.blocks[edge as usize].term_pos = pos;
            em.f.blocks[edge as usize].term = Term::Jump(to);
        }
        let before = em.f.blocks.len();
        em.fill(head as u32, node);
        for _ in before..em.f.blocks.len() {
            origin.push(head as u32);
        }
    }
    let mut g = out?;
    let order = crate::dom::relayout_order(&mut g);
    let origin: Vec<u32> = order.iter().map(|b| origin[*b as usize]).collect();
    Some((g, origin))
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
            for t in b.term.succs() {
                preds[t as usize].push(bi as u32);
            }
        }
    }
    // The initial call reaches block zero without traversing any backedge.
    for (bi, b) in f.blocks.iter().enumerate().skip(1) {
        let Term::Switch(x, tab) = &b.term else { continue };
        if !reach[bi] || tab.min != 0 || preds[bi].is_empty() {
            continue;
        }
        let mut redefined = false;
        for i in &b.insts {
            for_defs(i, |d| redefined |= d == *x);
        }
        if redefined {
            continue;
        }
        let len = tab.targets.len() as i64;
        let ok = preds[bi].iter().all(|&p| {
            let pb = &f.blocks[p as usize];
            let Term::Branch(c, t, e) = pb.term else { return false };
            if t == e {
                return false;
            }
            // the compare that last defines c, and x not redefined after it
            let mut fact = None;
            for i in pb.insts.iter().rev() {
                let mut dc = false;
                let mut dx = false;
                for_defs(i, |d| {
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
mod tests {
    use super::*;
    use SwitchObjective::{SizeCompressed, SizeRaw, Speed};

    // Each arm both writes and returns its one-based index. Zero is the default.
    fn cases(keys: &[i64], signed: bool, arms: usize) -> Func {
        let mut f = Func::new("switch_cases".into(), 0);
        let (x, out) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![x, out];
        f.rets.push(Cls::I);
        let mut test = f.block();
        let mut targets = Vec::new();
        for i in 0..=arms {
            let v = f.vreg(Cls::I);
            let t = f.block();
            let b = &mut f.blocks[t as usize];
            b.insts = vec![Inst::Iconst(v, i as i64), Inst::Store(Mem::Int(8, false), out, 0, v)];
            b.pos = vec![0; 2];
            b.term = Term::Ret(vec![v]);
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
            let b = &mut f.blocks[test as usize];
            b.pos = vec![0; insts.len()];
            b.insts = insts;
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
        f.params.push(x);
        let entry = f.block();
        let check = f.block();
        let exit = f.block();
        f.blocks[0].term = Term::Switch(x, std::sync::Arc::new(SwitchTable::new(0, vec![check, exit], exit)));
        let b = &mut f.blocks[check as usize];
        b.insts.push(Inst::ICmpI(Cond::Lt, false, c, x, 2));
        b.pos.push(0);
        b.term = Term::Branch(c, entry, exit);
        f.blocks[exit as usize].term = Term::Ret(Vec::new());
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
                Term::Switch(_, t) => Some(t),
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
                    assert!(matches!(g.blocks[t as usize].insts[0], Inst::Iconst(_, v) if v == want));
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
            assert!(matches!(&g.blocks[0].term, Term::Switch(_, t) if t.targets.len() == 25 && t.targets[12] == t.default));
            // A split into two unpadded tables may still win.
            if let Some((g, _)) = lower(&padded, SizeCompressed) {
                assert!(g.blocks.iter().all(|b| match &b.term {
                    Term::Switch(_, t) => !t.targets.contains(&t.default),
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
                    Term::Switch(_, t) => t.targets.len(),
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
        f.blocks[arm as usize].term = Term::Ret(vec![first]);
        let Term::Branch(c, shared, _) = f.blocks[tests[5]].term else { unreachable!() };
        let value = f.vreg(Cls::I);
        let out = f.params[1];
        // Four edges to the same block need different values. Both registers
        // have multiple definitions, and the first comparison is also read
        // on its false path.
        for (i, k, at) in [(5, 42, 0), (7, 51, 1)] {
            let b = &mut f.blocks[tests[i]];
            b.insts.insert(at, Inst::Iconst(value, k));
            b.pos.insert(at, 0);
        }
        for i in 6..=8 {
            let b = &mut f.blocks[tests[i]];
            let Term::Branch(d, t, _) = &mut b.term else { unreachable!() };
            *t = shared;
            if i == 8 {
                let Inst::ICmpI(_, _, r, _, _) = &mut b.insts[0] else { unreachable!() };
                *r = c;
                *d = c;
            }
        }
        let b = &mut f.blocks[shared as usize];
        b.insts = vec![Inst::Store(Mem::Int(8, false), out, 0, value)];
        b.pos = vec![0];
        b.term = Term::Ret(vec![c]);
        f.verify().unwrap();
        let mut opts = relax_session::Options::default();
        let (g, origin) = lower_switches(&opts, &f, MIN_TABLE_CLUSTERS_ARM64).unwrap();
        g.verify().unwrap();
        assert_eq!(origin.len(), g.blocks.len());
        assert!(matches!(&g.blocks[0].term, Term::Switch(_, t) if t.targets.len() == 24));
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
        let b = &mut f.blocks[tests[14]];
        b.insts.insert(0, Inst::Iconst(f.params[0], 14));
        b.pos.insert(0, 0);
        opts.no_jump_tables = false;
        let (g, _) = lower_switches(&opts, &f, MIN_TABLE_CLUSTERS_ARM64).unwrap();
        g.verify().unwrap();
        assert!(matches!(&g.blocks[0].term, Term::Switch(_, t) if t.targets.len() == 14));
    }

    #[test]
    fn arm64_dense_loop_switch_uses_table_at_8_to_12_cases() {
        fn table_len(cases: usize, arms: usize, holes: usize, in_loop: bool) -> Option<usize> {
            let mut f = Func::new("state_switch".into(), 0);
            let state = f.vreg(Cls::I);
            f.params.push(state);
            f.rets.push(Cls::I);
            let entry = f.block();
            let head = f.block();
            let exit = f.block();
            f.blocks[entry as usize].term = Term::Jump(head);
            f.blocks[exit as usize].term = Term::Ret(vec![state]);
            let mut targets = Vec::new();
            for arm in 0..arms {
                let target = f.block();
                let block = &mut f.blocks[target as usize];
                block.insts.push(Inst::IBinI(IOp::Add, U64, state, state, (arm + 1) as i64));
                block.pos.push(0);
                block.term = Term::Jump(if in_loop { head } else { exit });
                targets.push(target);
            }
            let mut test = head;
            for i in 0..cases {
                let key = if i < cases / 2 { i } else { i + holes };
                let next = if i + 1 == cases { exit } else { f.block() };
                let cmp = f.vreg(Cls::I);
                let block = &mut f.blocks[test as usize];
                block.insts.push(Inst::ICmpI(Cond::Eq, false, cmp, state, key as i64));
                block.pos.push(0);
                block.term = Term::Branch(cmp, targets[i % arms], next);
                test = next;
            }
            let (g, _) = lower_switches_with_dense(
                &relax_session::Options::default(), &f, MIN_TABLE_CLUSTERS_ARM64, MIN_DENSE_LOOP_TABLE_ARM64, false,
            ).expect("the compare chain should be lowered");
            g.verify().unwrap();
            g.blocks.iter().find_map(|b| match &b.term {
                Term::Switch(_, table) => Some(table.targets.len()),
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
