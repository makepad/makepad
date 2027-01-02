//! The integer range domain Relax's contract prover (relax-types `contracts`) reads MIR into and
//! its range folding can read RIR into: one abstract state per program point over dense `VarId`
//! handles for integers, slice lengths and integer fields. It is the product of
//!   - an interval per variable over exact mathematical integers (`i128`, so every Rust integer
//!     type up to 64 bits fits with room for its sums and differences),
//!   - a sparse difference-bound graph (`x - y <= c`), the facts `i < n`, `n <= buf.len()`,
//!   - a congruence per variable (`x % m == r`),
//!   - the set of variables known nonzero (a signed `x != 0` is no single interval),
//!   - exact equations (`dst = a + b`, `dst = k * a + c`, `dst = a * b`, `dst = a / k`) for the
//!     lemmas a difference graph cannot see: `k * (len / k)`-style strides, `i * cols + j < rows *
//!     cols` rectangles, and sums whose equations cancel (`(start + n) - start == n`, `linear_upper`).
//! Every operation is deterministic (sorted tables), every bound past `±2^120` is infinite, and
//! a failed proof is `Unknown`: the domain never claims what it cannot show.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VarId(pub u32);

/// The bound standing for infinity: no Rust value of 64 bits or less, nor a sum of two, reaches it.
pub const POS_INF: i128 = 1 << 120;
pub const NEG_INF: i128 = -(1 << 120);

fn clamp(x: i128) -> i128 { x.clamp(NEG_INF, POS_INF) }

/// Only +infinity is unbounded above. A saturated negative upper bound can
/// move back into range when a positive offset is added.
fn add_up(a: i128, b: i128) -> i128 {
    if a >= POS_INF || b >= POS_INF { POS_INF } else { clamp(clamp(a) + clamp(b)) }
}

/// The dual operation for lower bounds.
fn add_lo(a: i128, b: i128) -> i128 {
    if a <= NEG_INF || b <= NEG_INF { NEG_INF } else { clamp(clamp(a) + clamp(b)) }
}

fn neg(a: i128) -> i128 { -clamp(a) }

fn finite(a: i128) -> bool { a > NEG_INF && a < POS_INF }

/// `[lo, hi]` over the integers; `lo > hi` is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interval { pub lo: i128, pub hi: i128 }

impl Interval {
    pub const FULL: Self = Self { lo: NEG_INF, hi: POS_INF };

    pub fn new(lo: i128, hi: i128) -> Self { Self { lo: clamp(lo), hi: clamp(hi) } }

    pub fn constant(c: i128) -> Self { Self::new(c, c) }

    /// The values of an integer type of `bits` bits (at most 64 are exact; wider types are full).
    pub fn of_int(bits: u32, signed: bool) -> Self {
        if bits == 0 || bits > 64 { return Self::FULL; }
        if signed { Self::new(-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1) } else { Self::new(0, (1i128 << bits) - 1) }
    }

    pub fn is_empty(self) -> bool { self.lo > self.hi }

    pub fn as_const(self) -> Option<i128> { (self.lo == self.hi && finite(self.lo)).then_some(self.lo) }

    pub fn contains(self, x: i128) -> bool { self.lo <= x && x <= self.hi }

    pub fn join(self, o: Self) -> Self { Self { lo: self.lo.min(o.lo), hi: self.hi.max(o.hi) } }

    pub fn meet(self, o: Self) -> Self { Self { lo: self.lo.max(o.lo), hi: self.hi.min(o.hi) } }

    pub fn add(self, o: Self) -> Self { Self { lo: add_lo(self.lo, o.lo), hi: add_up(self.hi, o.hi) } }

    pub fn sub(self, o: Self) -> Self { Self { lo: add_lo(self.lo, neg(o.hi)), hi: add_up(self.hi, neg(o.lo)) } }

    pub fn shift(self, k: i128) -> Self { self.add(Self::constant(k)) }

    pub fn mul(self, o: Self) -> Self {
        if !(finite(self.lo) && finite(self.hi) && finite(o.lo) && finite(o.hi)) {
            // (nonnegative factors keep a lower bound of 0 even when unbounded above)
            return if self.lo >= 0 && o.lo >= 0 { Self { lo: 0, hi: POS_INF } } else { Self::FULL };
        }
        let mut lo = POS_INF;
        let mut hi = NEG_INF;
        for a in [self.lo, self.hi] {
            for b in [o.lo, o.hi] {
                let p = a.checked_mul(b).map_or(if (a < 0) != (b < 0) { NEG_INF } else { POS_INF }, clamp);
                lo = lo.min(p);
                hi = hi.max(p);
            }
        }
        Self { lo, hi }
    }

    /// Floor division by a positive constant (Rust's truncation on a nonnegative dividend).
    pub fn div_const(self, k: i128) -> Self {
        if k <= 0 { return Self::FULL; }
        Self {
            lo: if self.lo <= NEG_INF { NEG_INF } else { self.lo / k },
            hi: if self.hi >= POS_INF { POS_INF } else { self.hi / k },
        }
    }
}

/// `x ≡ rem (mod modulus)`: modulus 0 is the exact value `rem`, modulus 1 knows nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Congruence { pub modulus: u64, pub rem: u64 }

impl Congruence {
    pub const TOP: Self = Self { modulus: 1, rem: 0 };

    pub fn new(modulus: u64, rem: u64) -> Self {
        if modulus == 1 { Self::TOP } else if modulus == 0 { Self { modulus, rem } } else { Self { modulus, rem: rem % modulus } }
    }

    fn gcd(mut a: u64, mut b: u64) -> u64 {
        while b != 0 { (a, b) = (b, a % b); }
        a
    }

    pub fn join(self, o: Self) -> Self {
        let diff = self.rem.abs_diff(o.rem);
        let m = Self::gcd(Self::gcd(self.modulus, o.modulus), diff);
        if m == 0 { self } else { Self::new(m, self.rem % m) }
    }

    /// Whether every value is `≡ r (mod k)`.
    pub fn implies(self, k: u64, r: u64) -> bool {
        if k == 0 { return self.modulus == 0 && self.rem == r; }
        if k == 1 { return true; }
        (self.modulus == 0 || self.modulus % k == 0) && self.rem % k == r % k
    }

    fn shifted(self, k: i128) -> Self {
        // Exact constants travel in the interval. Keep the sum wide until
        // reduction since wrapping at 2^64 changes non-power-of-two residues.
        if self.modulus <= 1 { return Self::TOP; }
        Self::new(self.modulus, (self.rem as i128 + k).rem_euclid(self.modulus as i128) as u64)
    }
}

/// Exact, non-wrapping equations the client asserts while its values stay in range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExactOp {
    /// `dst = a + b`
    Add { dst: VarId, a: VarId, b: VarId },
    /// `dst = a - b`
    Sub { dst: VarId, a: VarId, b: VarId },
    /// `dst = k * a + c` with `k > 0`
    Affine { dst: VarId, a: VarId, k: i128, c: i128 },
    /// `dst = a * b` with both factors nonnegative
    Mul { dst: VarId, a: VarId, b: VarId },
    /// `dst = a / k` (floor) with `a >= 0`, `k > 0`
    DivConst { dst: VarId, a: VarId, k: i128 },
}

impl ExactOp {
    fn dst(self) -> VarId {
        match self { Self::Add { dst, .. } | Self::Sub { dst, .. } | Self::Affine { dst, .. } | Self::Mul { dst, .. } | Self::DivConst { dst, .. } => dst }
    }

    fn with_dst(self, dst: VarId) -> Self {
        match self {
            ExactOp::Add { a, b, .. } => ExactOp::Add { dst, a, b },
            ExactOp::Sub { a, b, .. } => ExactOp::Sub { dst, a, b },
            ExactOp::Affine { a, k, c, .. } => ExactOp::Affine { dst, a, k, c },
            ExactOp::Mul { a, b, .. } => ExactOp::Mul { dst, a, b },
            ExactOp::DivConst { a, k, .. } => ExactOp::DivConst { dst, a, k },
        }
    }

    fn operands(self) -> [Option<VarId>; 2] {
        match self {
            Self::Add { a, b, .. } | Self::Sub { a, b, .. } | Self::Mul { a, b, .. } => [Some(a), Some(b)],
            Self::Affine { a, .. } | Self::DivConst { a, .. } => [Some(a), None],
        }
    }

    fn mentions(self, v: VarId) -> bool { self.dst() == v || self.operands().contains(&Some(v)) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp { Lt, Le, Eq, Ne, Ge, Gt }

impl Cmp {
    pub fn negate(self) -> Self {
        match self { Self::Lt => Self::Ge, Self::Le => Self::Gt, Self::Eq => Self::Ne, Self::Ne => Self::Eq, Self::Ge => Self::Lt, Self::Gt => Self::Le }
    }

    pub fn swap(self) -> Self {
        match self { Self::Lt => Self::Gt, Self::Le => Self::Ge, Self::Ge => Self::Le, Self::Gt => Self::Lt, c => c }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProveResult { Proven, Refuted, Unknown }

/// `var + k`, or the constant `k`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lin { pub var: Option<VarId>, pub k: i128 }

impl Lin {
    pub fn var(v: VarId) -> Self { Self { var: Some(v), k: 0 } }
    pub fn constant(k: i128) -> Self { Self { var: None, k } }
    pub fn plus(self, k: i128) -> Self {
        if !finite(self.k) { return self; }
        Self { var: self.var, k: self.k.saturating_add(k) }
    }
}

/// Adds `x` to the sorted `set`; false: it is there already.
fn add<T: Ord>(set: &mut Vec<T>, x: T) -> bool {
    match set.binary_search(&x) {
        Ok(_) => false,
        Err(at) => { set.insert(at, x); true }
    }
}

/// A map in one block sorted by variable: a state is cloned at every join, looked up by a search
/// and walked in order, and new variables mostly come last.
#[derive(Clone, Debug, PartialEq, Eq)]
struct VarMap<V>(Vec<(VarId, V)>);

impl<V> Default for VarMap<V> {
    fn default() -> Self { Self(Vec::new()) }
}

impl<V: Copy> VarMap<V> {
    fn find(&self, v: VarId) -> Result<usize, usize> { self.0.binary_search_by_key(&v, |e| e.0) }
    fn get(&self, v: VarId) -> Option<V> { self.find(v).ok().map(|at| self.0[at].1) }
    /// The value of `v`, `new` if it has none yet.
    fn slot(&mut self, v: VarId, new: V) -> &mut V {
        let at = self.find(v).unwrap_or_else(|at| { self.0.insert(at, (v, new)); at });
        &mut self.0[at].1
    }
    fn insert(&mut self, v: VarId, x: V) { *self.slot(v, x) = x; }
    fn remove(&mut self, v: VarId) { if let Ok(at) = self.find(v) { self.0.remove(at); } }
    fn iter(&self) -> impl Iterator<Item = (VarId, V)> + '_ { self.0.iter().copied() }
    /// The variables either map names, in order.
    fn union(&self, o: &Self) -> Vec<VarId> {
        let mut vars: Vec<VarId> = self.0.iter().chain(&o.0).map(|e| e.0).collect();
        vars.sort_unstable();
        vars.dedup();
        vars
    }
}

/// `sum(k * v) + k`, no coefficient zero.
struct Linear { terms: VarMap<i128>, k: i128 }

/// The edge `u - v <= c` of the difference graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Edge { u: VarId, v: VarId, c: i128 }

/// A variable a shortest-path search reached.
struct Reached {
    v: VarId,
    /// the last hop (from 1) whose frontier took it in
    hop: usize,
    /// the shortest path found to it
    d: i128,
}

/// The buffers of a shortest-path search, reused by the searches of one query.
#[derive(Default)]
struct Paths {
    reached: Vec<Reached>,
    /// variable -> its place in `reached` plus one, once more than `SCAN` are
    index: Vec<u32>,
    overflow: crate::fxhash::HashMap<VarId, u32>,
    frontier: Vec<(VarId, i128)>,
    next: Vec<VarId>,
}

/// How many reached variables are looked for one by one: most searches reach a few.
const SCAN: usize = 16;
const MAX_INDEX: usize = 1 << 18;

impl Paths {
    fn clear(&mut self) {
        if self.reached.len() > SCAN {
            for r in &self.reached {
                let v = r.v.0 as usize;
                if v < MAX_INDEX { self.index[v] = 0; }
            }
            self.overflow.clear();
        }
        self.reached.clear();
        self.frontier.clear();
        self.next.clear();
    }

    fn find(&self, v: VarId) -> Option<usize> {
        if self.reached.len() <= SCAN { return self.reached.iter().position(|r| r.v == v); }
        let idx = v.0 as usize;
        let slot = if idx < MAX_INDEX {
            self.index.get(idx).copied()
        } else if self.overflow.is_empty() {
            None
        } else {
            self.overflow.get(&v).copied()
        };
        slot.and_then(|at| at.checked_sub(1)).map(|at| at as usize)
    }

    /// The shortest path found to `v`.
    fn best(&self, v: VarId) -> Option<i128> { self.find(v).map(|at| self.reached[at].d) }

    /// Adds `v`, not reached before; its place.
    fn reach(&mut self, v: VarId, d: i128) -> usize {
        let at = self.reached.len();
        self.reached.push(Reached { v, hop: 0, d });
        if at >= SCAN {
            for i in if at == SCAN { 0 } else { at }..=at {
                let rv = self.reached[i].v;
                let idx = rv.0 as usize;
                if idx < MAX_INDEX {
                    if idx >= self.index.len() { self.index.resize(idx + 1, 0); }
                    self.index[idx] = i as u32 + 1;
                } else {
                    self.overflow.insert(rv, i as u32 + 1);
                }
            }
        }
        at
    }
}

/// How many hops the difference graph search follows: the transitive chains contracts state
/// (`i < len <= total <= buf.len()`) are short, and the bound keeps a query cheap.
/// An edge between two values a constant apart is no hop (`RangeState::exact`).
const HOPS: usize = 4;

/// How many equations deep `linear_upper` spells a variable out: an equation further from every
/// variable still in use proves nothing.
pub const DEPTH: u32 = 4;

/// One program point's facts. `Default` is the state that knows nothing (and is reachable).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RangeState {
    /// The point is unreachable: its facts contradict each other.
    bottom: bool,
    /// What a variable's type allows, kept across kills: the widening limit. Every state of a
    /// body shares the one table.
    types: Arc<VarMap<Interval>>,
    intervals: VarMap<Interval>,
    /// Sorted by `(u, v)`, one edge a pair: the edges out of a variable are one slice (`edges_from`).
    diff: Vec<Edge>,
    cong: VarMap<Congruence>,
    /// Sorted.
    nonzero: Vec<VarId>,
    /// Sorted.
    ops: Vec<ExactOp>,
}

impl RangeState {
    pub fn bottom() -> Self { Self { bottom: true, ..Self::default() } }

    /// How many facts the state holds.
    pub fn facts(&self) -> usize {
        self.intervals.0.len() + self.diff.len() + self.cong.0.len() + self.nonzero.len() + self.ops.len()
    }

    pub fn is_bottom(&self) -> bool { self.bottom }

    /// Declare the type range of `v`; it holds at every point and bounds widening.
    pub fn declare(&mut self, v: VarId, ty: Interval) {
        Arc::make_mut(&mut self.types).insert(v, ty);
    }

    fn type_of(&self, v: VarId) -> Interval { self.types.get(v).unwrap_or(Interval::FULL) }

    /// The edges `v - x <= c`, by `x`.
    fn edges_from(&self, v: VarId) -> &[Edge] {
        let tail = &self.diff[self.diff.partition_point(|e| e.u < v)..];
        &tail[..tail.partition_point(|e| e.u == v)]
    }

    /// The bound of the edge from `u` to `v`.
    fn edge(&self, u: VarId, v: VarId) -> Option<i128> {
        self.diff.binary_search_by_key(&(u, v), |e| (e.u, e.v)).ok().map(|at| self.diff[at].c)
    }

    /// Adds the edge `u - v <= c`, keeping the tighter of two.
    fn link(&mut self, u: VarId, v: VarId, c: i128) {
        match self.diff.binary_search_by_key(&(u, v), |e| (e.u, e.v)) {
            Ok(at) => self.diff[at].c = self.diff[at].c.min(c),
            Err(at) => self.diff.insert(at, Edge { u, v, c }),
        }
    }

    pub fn interval(&self, v: VarId) -> Interval {
        let ty = self.type_of(v);
        self.intervals.get(v).map_or(ty, |i| i.meet(ty))
    }

    pub fn congruence(&self, v: VarId) -> Congruence {
        if let Some(c) = self.interval(v).as_const().and_then(|c| u64::try_from(c).ok()) {
            return Congruence::new(0, c);
        }
        self.cong.get(v).unwrap_or(Congruence::TOP)
    }

    fn knows_nonzero(&self, v: VarId) -> bool { self.nonzero.binary_search(&v).is_ok() }

    pub fn is_nonzero(&self, v: VarId) -> bool {
        let i = self.interval(v);
        self.knows_nonzero(v) || i.lo > 0 || i.hi < 0
    }

    /// The equations defining `v`.
    pub fn ops_of(&self, v: VarId) -> impl Iterator<Item = ExactOp> + '_ {
        self.ops.iter().copied().filter(move |o| o.dst() == v)
    }

    /// The variables one equation away from the `live` ones: the operands of a live result, and one
    /// result of each expression over live operands (a bound on `rows * cols` also bounds the next
    /// product of the two).
    pub fn equated(&self, live: &BTreeSet<VarId>) -> Vec<VarId> {
        let mut out = Vec::new();
        let mut named = Vec::new();
        for op in &self.ops {
            let operands = || op.operands().into_iter().flatten();
            if live.contains(&op.dst()) {
                add(&mut named, op.with_dst(VarId(0)));
                out.extend(operands());
            } else if operands().all(|v| live.contains(&v)) && add(&mut named, op.with_dst(VarId(0))) {
                out.push(op.dst());
            }
        }
        out
    }

    /// Forget everything about `v` but its type; the edges through `v` are closed first, so
    /// `a - v <= c1` and `v - b <= c2` leave `a - b <= c1 + c2`.
    pub fn kill(&mut self, v: VarId) {
        self.unlink(v);
        self.intervals.remove(v);
        self.cong.remove(v);
        self.forget_nonzero(v);
        self.ops.retain(|o| !o.mentions(v));
    }

    fn forget_nonzero(&mut self, v: VarId) {
        if let Ok(at) = self.nonzero.binary_search(&v) { self.nonzero.remove(at); }
    }

    /// Forget every variable but the `live` ones, as `kill` does.
    pub fn retain(&mut self, live: impl Fn(VarId) -> bool) {
        let mut dead: Vec<VarId> = self.diff.iter().flat_map(|e| [e.u, e.v]).filter(|&v| !live(v)).collect();
        dead.sort_unstable();
        dead.dedup();
        for v in dead { self.unlink(v); }
        self.intervals.0.retain(|e| live(e.0));
        self.cong.0.retain(|e| live(e.0));
        self.nonzero.retain(|&v| live(v));
        self.ops.retain(|o| live(o.dst()) && o.operands().into_iter().flatten().all(&live));
    }

    /// Whether the edge `u - v <= c` holds with equality. Values a constant apart are linked, not
    /// given each other's edges: `n` of them have `n` links, where a copy of every edge has `n * n`.
    fn exact(&self, u: VarId, v: VarId, c: i128) -> bool {
        self.edge(v, u) == Some(-c)
    }

    /// Take `v` out of the difference graph, the paths through it closed.
    fn unlink(&mut self, v: VarId) {
        let (mut outs, mut ins) = (VarMap::default(), Vec::new());
        self.diff.retain(|e| {
            if e.u == v { outs.0.push((e.v, e.c)); } else if e.v == v { ins.push((e.u, e.c)); }
            e.u != v && e.v != v
        });
        let mut close = |a: VarId, b: VarId, c: i128| if a != b && c < POS_INF { self.link(a, b, c); };
        // a value a constant away takes the edges over
        if let Some(&(twin, back)) = ins.iter().find(|&&(a, c)| outs.get(a) == Some(-c)) {
            for (b, c) in outs.iter() { close(twin, b, add_up(c, back)); }
            for &(a, c) in &ins { close(a, twin, add_up(c, -back)); }
        } else {
            for &(a, c1) in &ins {
                for (b, c2) in outs.iter() { close(a, b, add_up(c1, c2)); }
            }
        }
    }

    /// Narrow `v` to `iv`; an empty result makes the point unreachable.
    pub fn meet_interval(&mut self, v: VarId, iv: Interval) {
        if self.bottom { return; }
        let now = self.interval(v).meet(iv);
        if now.is_empty() { *self = Self::bottom(); return; }
        if now != self.type_of(v) { self.intervals.insert(v, now); }
        if now.lo > 0 || now.hi < 0 { add(&mut self.nonzero, v); }
        // a nonzero variable whose interval ends at zero moves its end
        if self.knows_nonzero(v) && (now.lo == 0 || now.hi == 0) {
            let tight = Interval { lo: if now.lo == 0 { 1 } else { now.lo }, hi: if now.hi == 0 { -1 } else { now.hi } };
            if tight.is_empty() { *self = Self::bottom(); return; }
            self.intervals.insert(v, tight);
        }
        // the congruence moves the ends to the nearest member
        if let Some(c) = self.cong.get(v).filter(|c| c.modulus > 1) {
            let m = c.modulus as i128;
            let iv = self.interval(v);
            let lo = if finite(iv.lo) { iv.lo + (c.rem as i128 - iv.lo).rem_euclid(m) } else { iv.lo };
            let hi = if finite(iv.hi) { iv.hi - (iv.hi - c.rem as i128).rem_euclid(m) } else { iv.hi };
            if lo > hi { *self = Self::bottom(); return; }
            if (lo, hi) != (iv.lo, iv.hi) { self.intervals.insert(v, Interval::new(lo, hi)); }
        }
    }

    /// Assume `x != 0`.
    pub fn assume_nonzero(&mut self, v: VarId) {
        add(&mut self.nonzero, v);
        self.meet_interval(v, Interval::FULL);
    }

    pub fn assume_congruent(&mut self, v: VarId, c: Congruence) {
        if self.bottom || c == Congruence::TOP { return; }
        if c.modulus == 0 { self.meet_interval(v, Interval::constant(c.rem as i128)); return; }
        let old = self.congruence(v);
        // (two congruences meet where their moduli agree; keep the finer one otherwise)
        let new = if old.modulus > 1 && c.modulus % old.modulus == 0 {
            if c.rem % old.modulus != old.rem { *self = Self::bottom(); return; }
            c
        } else if old.modulus > 1 && old.modulus % c.modulus == 0 {
            if old.rem % c.modulus != c.rem { *self = Self::bottom(); return; }
            old
        } else if old.modulus > 1 { old } else { c };
        self.cong.insert(v, new);
        self.meet_interval(v, Interval::FULL);
    }

    /// Assume `u - v <= c`.
    pub fn add_diff(&mut self, u: VarId, v: VarId, c: i128) {
        if self.bottom { return; }
        if u == v {
            if c < 0 { *self = Self::bottom(); }
            return;
        }
        if c >= POS_INF { return; }
        if add_up(c, self.upper_path(v, u, &mut Paths::default())) < 0 { *self = Self::bottom(); return; }
        self.link(u, v, c);
        // the intervals follow: hi(u) <= hi(v) + c, lo(v) >= lo(u) - c
        let (iu, iv) = (self.interval(u), self.interval(v));
        self.meet_interval(u, Interval { lo: NEG_INF, hi: add_up(iv.hi, c) });
        self.meet_interval(v, Interval { lo: add_lo(iu.lo, neg(c)), hi: POS_INF });
    }

    /// Compute shortest paths of at most `HOPS` edges from `u` into `paths`, returning
    /// `min_{x reached}(best(x) + hi(x))` so any target `v` can be queried at once.
    /// Each hop visits every node at most once, avoiding exponential blowup on diamond graphs, and
    /// takes in the nodes an exact edge links to the ones it reached.
    fn upper_paths_from(&self, u: VarId, paths: &mut Paths) -> i128 {
        paths.clear();
        paths.reach(u, 0);
        paths.frontier.push((u, 0));
        let mut min_hi = self.interval(u).hi;
        for hop in 1..=HOPS {
            for i in 0..paths.frontier.len() {
                let at = paths.find(paths.frontier[i].0).expect("a frontier node was reached");
                paths.reached[at].hop = hop;
            }
            let mut i = 0;
            while let Some(&(w, d)) = paths.frontier.get(i) {
                i += 1;
                if paths.best(w).is_some_and(|b| b < d) { continue; }
                for &Edge { v: x, c, .. } in self.edges_from(w) {
                    let nd = add_up(d, c);
                    let at = match paths.find(x) {
                        Some(at) if paths.reached[at].d <= nd => continue,
                        Some(at) => { paths.reached[at].d = nd; at }
                        None => paths.reach(x, nd),
                    };
                    min_hi = min_hi.min(add_up(nd, self.interval(x).hi));
                    if paths.reached[at].hop != hop && self.exact(w, x, c) {
                        paths.reached[at].hop = hop;
                        paths.frontier.push((x, nd));
                    } else {
                        paths.next.push(x);
                    }
                }
            }
            if paths.next.is_empty() { break; }
            let mut next = std::mem::take(&mut paths.next);
            next.sort_unstable();
            next.dedup();
            paths.frontier.clear();
            for x in next.drain(..) {
                let d = paths.best(x).expect("a node of the next hop was reached");
                paths.frontier.push((x, d));
            }
            paths.next = next;
        }
        min_hi
    }

    fn upper_cached(&self, u: VarId, v: VarId, paths: &Paths, min_hi: i128) -> i128 {
        if u == v { return 0; }
        let direct = paths.best(v).unwrap_or(POS_INF);
        let via_hi = add_up(min_hi, neg(self.interval(v).lo));
        direct.min(via_hi)
    }

    /// The least upper bound of `u - v` along graph paths of at most `HOPS` edges, each path ending
    /// with the interval bound `hi(w) - lo(v)` when it does not reach `v` itself.
    fn upper_path(&self, u: VarId, v: VarId, paths: &mut Paths) -> i128 {
        let min_hi = self.upper_paths_from(u, paths);
        self.upper_cached(u, v, paths, min_hi)
    }

    /// The least upper bound this state shows for `u - v`, the exact-equation lemmas included.
    pub fn upper_diff(&self, u: VarId, v: VarId) -> i128 {
        if u == v { return 0; }
        let paths = &mut Paths::default();
        let plain = self.upper_path(u, v, paths);
        plain.min(self.lemma_upper(u, v, 2, paths))
    }

    /// Bounds of `u - v` the graph cannot hold: `u` defined by an exact equation, related to a
    /// variable that reaches `v`.
    fn lemma_upper(&self, u: VarId, v: VarId, depth: u32, paths: &mut Paths) -> i128 {
        if depth == 0 { return POS_INF; }
        let mut out = POS_INF;
        let reach = |paths: &mut Paths, p: VarId| if p == v { 0 } else { self.upper_path(p, v, paths).min(self.lemma_upper(p, v, depth - 1, paths)) };
        for op in self.ops_of(u) {
            match op {
                // u = row + b, row = a * n, prod = m * n: a < m and b < n give u <= prod - 1
                ExactOp::Add { a: x, b: y, .. } => {
                    for (row, b) in [(x, y), (y, x)] {
                        for rop in self.ops_of(row) {
                            let ExactOp::Mul { a: f1, b: f2, .. } = rop else { continue };
                            for (a, n) in [(f1, f2), (f2, f1)] {
                                if self.interval(a).lo < 0 || self.interval(b).lo < 0 || self.upper_diff_plain(b, n, paths) > -1 { continue; }
                                for prod in self.ops.iter().copied() {
                                    let ExactOp::Mul { dst: p, a: m1, b: m2 } = prod else { continue };
                                    let m = if m2 == n { m1 } else if m1 == n { m2 } else { continue };
                                    if p == row || self.upper_diff_plain(a, m, paths) > -1 { continue; }
                                    out = out.min(add_up(-1, reach(paths, p)));
                                }
                            }
                        }
                    }
                    // u = a + b with b <= 0 / a <= 0
                    out = out.min(add_up(self.interval(y).hi, reach(paths, x)));
                    out = out.min(add_up(self.interval(x).hi, reach(paths, y)));
                }
                // u = k * a + c, a < q, q = len / k: u <= k * q + k * (a - q) + c <= len + k * d + c
                ExactOp::Affine { a, k, c, .. } => {
                    if self.interval(a).lo < 0 { continue; }
                    for dop in self.ops.iter().copied() {
                        let ExactOp::DivConst { dst: q, a: len, k: kq } = dop else { continue };
                        if kq != k { continue; }
                        let d = self.upper_diff_plain(a, q, paths);
                        if d >= POS_INF { continue; }
                        let bound = k.checked_mul(d).map_or(POS_INF, |kd| add_up(kd, c));
                        out = out.min(add_up(bound, reach(paths, len)));
                    }
                }
                ExactOp::Sub { a, b, .. } => {
                    out = out.min(add_up(neg(self.interval(b).lo), reach(paths, a)));
                }
                ExactOp::Mul { a, b, .. } => {
                    // Products are recorded only for nonnegative factors.
                    for &prod in &self.ops {
                        let ExactOp::Mul { dst: p, a: m, b: n } = prod else { continue };
                        if p != u && ((self.upper_diff_plain(a, m, paths) <= 0 && self.upper_diff_plain(b, n, paths) <= 0)
                            || (self.upper_diff_plain(a, n, paths) <= 0 && self.upper_diff_plain(b, m, paths) <= 0)) {
                            out = out.min(reach(paths, p));
                        }
                    }
                }
                ExactOp::DivConst { .. } => {}
            }
        }
        out
    }

    fn upper_diff_plain(&self, u: VarId, v: VarId, paths: &mut Paths) -> i128 {
        if u == v { 0 } else { self.upper_path(u, v, paths) }
    }

    /// Before narrowing to a machine type, use any exact expression that
    /// bounds the result, e.g. a rectangle's product bounded by a slice length.
    pub fn arithmetic_upper(&self, x: VarId) -> i128 {
        let mut hi = self.interval(x).hi;
        for &op in &self.ops {
            let v = op.dst();
            if v == x || self.interval(v).hi >= hi { continue; }
            hi = hi.min(add_up(self.upper_diff(x, v), self.interval(v).hi));
        }
        hi
    }

    /// The variables a constant away from `v` by the graph's own edges, `v` among them, in order:
    /// `(x, c)` says `v = x + c`.
    fn linked(&self, v: VarId) -> Vec<(VarId, i128)> {
        let mut class = VarMap(vec![(v, 0)]);
        let mut todo = vec![(v, 0)];
        while let Some((x, k)) = todo.pop() {
            for &Edge { v: y, c, .. } in self.edges_from(x) {
                if !finite(k + c) || !self.exact(x, y, c) { continue; }
                if let Err(at) = class.find(y) {
                    class.0.insert(at, (y, k + c));
                    todo.push((y, k + c));
                }
            }
        }
        class.0
    }

    /// Add `k * v` to `sum`, `v` spelled out through its sums, differences and constant multiples.
    fn expand(&self, v: VarId, k: i128, depth: u32, sum: &mut Linear) -> Option<()> {
        let class = self.linked(v);
        if let Some(c) = class.iter().find_map(|&(x, off)| Some(self.interval(x).as_const()? + off)) {
            sum.k = sum.k.checked_add(k.checked_mul(c)?)?;
            return Some(());
        }
        let within = |v: VarId| class.binary_search_by_key(&v, |x| x.0).is_ok();
        if depth > 0 {
            for &(x, off) in &class {
                for op in self.ops_of(x) {
                    let (a, ka, rest, c) = match op {
                        ExactOp::Add { a, b, .. } => (a, k, Some((b, k)), 0),
                        ExactOp::Sub { a, b, .. } => (a, k, Some((b, k.checked_neg()?)), 0),
                        ExactOp::Affine { a, k: by, c, .. } => (a, k.checked_mul(by)?, None, k.checked_mul(c)?),
                        ExactOp::Mul { .. } | ExactOp::DivConst { .. } => continue,
                    };
                    if within(a) || rest.is_some_and(|(b, _)| within(b)) { continue; }
                    sum.k = sum.k.checked_add(c)?.checked_add(k.checked_mul(off)?)?;
                    self.expand(a, ka, depth - 1, sum)?;
                    if let Some((b, kb)) = rest { self.expand(b, kb, depth - 1, sum)?; }
                    return Some(());
                }
            }
        }
        // one name for the whole class, so equal terms cancel
        let (name, off) = class[0];
        sum.k = sum.k.checked_add(k.checked_mul(off)?)?;
        let at = sum.terms.slot(name, 0);
        *at = at.checked_add(k)?;
        if *at == 0 { sum.terms.remove(name); }
        Some(())
    }

    /// The least upper bound the intervals give `sum`.
    fn sum_upper(&self, sum: &Linear) -> i128 {
        let mut out = sum.k;
        for (v, k) in sum.terms.iter() {
            let i = self.interval(v);
            let end = if k > 0 { i.hi } else { i.lo };
            if !finite(end) { return POS_INF; }
            let Some(term) = end.checked_mul(k) else { return POS_INF };
            out = add_up(out, term);
        }
        out
    }

    /// The least upper bound of `a - b` in linear arithmetic: both spelled out through the exact
    /// equations, the terms cancelled, and what is left bounded by the intervals after taking off
    /// at most one known difference `u - v <= c`, spelled out too. So `n <= len - at` bounds
    /// `at + n` by `len`, which no path of differences shows.
    pub fn linear_upper(&self, a: Lin, b: Lin) -> i128 {
        let spell = |u: Option<VarId>, v: Option<VarId>, k: i128| {
            let mut sum = Linear { terms: VarMap::default(), k };
            if let Some(u) = u { self.expand(u, 1, DEPTH, &mut sum)?; }
            if let Some(v) = v { self.expand(v, -1, DEPTH, &mut sum)?; }
            Some(sum)
        };
        let defined = |v: VarId| self.linked(v).into_iter().any(|(x, _)| self.ops_of(x).next().is_some());
        // without an equation of its own a difference is the graph's to bound
        if !finite(a.k) || !finite(b.k) || ![a.var, b.var].into_iter().flatten().any(defined) { return POS_INF; }
        let Some(goal) = spell(a.var, b.var, a.k - b.k) else { return POS_INF };
        let mut out = self.sum_upper(&goal);
        for edges in self.diff.chunk_by(|a, b| a.u == b.u) {
            let u = edges[0].u;
            let sum = defined(u);
            for &Edge { v, c, .. } in edges {
                // a plain difference is the graph's to follow
                if !finite(c) || !sum && !defined(v) { continue; }
                let Some(mut left) = spell(Some(u), Some(v), 0) else { continue };
                // goal = (u - v) + left
                for (_, k) in &mut left.terms.0 { *k = -*k; }
                left.k = goal.k - left.k;
                for (v, k) in goal.terms.iter() {
                    let at = left.terms.slot(v, 0);
                    *at = at.saturating_add(k);
                }
                left.terms.0.retain(|t| t.1 != 0);
                out = out.min(add_up(self.sum_upper(&left), c));
            }
        }
        out
    }

    /// The least upper bound of `a - b`.
    pub fn upper(&self, a: Lin, b: Lin) -> i128 {
        if !finite(a.k) || !finite(b.k) { return POS_INF; }
        let k = a.k - b.k;
        match (a.var, b.var) {
            (Some(u), Some(v)) => add_up(self.upper_diff(u, v), k),
            (Some(u), None) => add_up(self.interval(u).hi, k),
            (None, Some(v)) => add_up(neg(self.interval(v).lo), k),
            (None, None) => k,
        }
    }

    /// The greatest lower bound of `a - b`.
    pub fn lower(&self, a: Lin, b: Lin) -> i128 { neg(self.upper(b, a)) }

    pub fn prove_cmp(&self, a: Lin, op: Cmp, b: Lin) -> ProveResult {
        if self.bottom { return ProveResult::Proven; }
        let (up, lo) = (self.upper(a, b), self.lower(a, b));
        let result = self.compare(a, op, b, up, lo);
        if result != ProveResult::Unknown { return result; }
        self.compare(a, op, b, up.min(self.linear_upper(a, b)), lo.max(neg(self.linear_upper(b, a))))
    }

    /// `a op b`, when `lo <= a - b <= up`.
    fn compare(&self, a: Lin, op: Cmp, b: Lin, up: i128, lo: i128) -> ProveResult {
        let result = |yes: bool, no: bool| if yes { ProveResult::Proven } else if no { ProveResult::Refuted } else { ProveResult::Unknown };
        match op {
            Cmp::Lt => result(up <= -1, lo >= 0),
            Cmp::Le => result(up <= 0, lo >= 1),
            Cmp::Gt => result(lo >= 1, up <= 0),
            Cmp::Ge => result(lo >= 0, up <= -1),
            Cmp::Eq => result(up == 0 && lo == 0, up < 0 || lo > 0),
            Cmp::Ne => {
                let zero_side = match (a.var, b.var) {
                    (Some(v), None) if a.k == b.k => self.is_nonzero(v),
                    (None, Some(v)) if a.k == b.k => self.is_nonzero(v),
                    _ => false,
                };
                result(up < 0 || lo > 0 || zero_side, up == 0 && lo == 0)
            }
        }
    }

    #[cfg(test)]
    pub fn prove_nonzero(&self, a: Lin) -> ProveResult { self.prove_cmp(a, Cmp::Ne, Lin::constant(0)) }

    /// Whether `v % k == r` holds at every point of this state.
    #[cfg(test)]
    pub fn prove_rem(&self, v: VarId, k: u64, r: u64) -> ProveResult {
        if k == 0 || r >= k { return ProveResult::Unknown; }
        // Rust's remainder has the dividend's sign, unlike a Euclidean residue.
        if self.bottom || (r == 0 || self.interval(v).lo >= 0) && self.congruence(v).implies(k, r) {
            ProveResult::Proven
        } else {
            ProveResult::Unknown
        }
    }

    /// What is known of `v = a - b` bounds how far `a` and `b` are apart.
    fn bound_operands(&mut self, v: VarId) {
        if self.bottom { return; }
        let iv = self.interval(v);
        let subs: Vec<_> = self.ops_of(v).filter_map(|op| match op { ExactOp::Sub { a, b, .. } => Some((a, b)), _ => None }).collect();
        for (a, b) in subs {
            if finite(iv.hi) { self.add_diff(a, b, iv.hi); }
            if finite(iv.lo) { self.add_diff(b, a, -iv.lo); }
        }
    }

    /// Assume `a op b`.
    pub fn assume(&mut self, a: Lin, op: Cmp, b: Lin) {
        if self.bottom || !finite(a.k) || !finite(b.k) { return; }
        let k = b.k - a.k; // a.var op b.var + k
        if !finite(k) { return; }
        match (a.var, b.var) {
            (Some(u), Some(v)) => match op {
                Cmp::Lt => self.add_diff(u, v, k - 1),
                Cmp::Le => self.add_diff(u, v, k),
                Cmp::Gt => self.add_diff(v, u, -k - 1),
                Cmp::Ge => self.add_diff(v, u, -k),
                Cmp::Eq => { self.add_diff(u, v, k); self.add_diff(v, u, -k); }
                Cmp::Ne => {}
            },
            (Some(u), None) => { self.assume_var_const(u, op, k); self.bound_operands(u); }
            (None, Some(v)) => { self.assume_var_const(v, op.swap(), -k); self.bound_operands(v); }
            (None, None) => {
                let holds = match op { Cmp::Lt => 0 < k, Cmp::Le => 0 <= k, Cmp::Gt => 0 > k, Cmp::Ge => 0 >= k, Cmp::Eq => k == 0, Cmp::Ne => k != 0 };
                if !holds { *self = Self::bottom(); }
            }
        }
    }

    fn assume_var_const(&mut self, v: VarId, op: Cmp, c: i128) {
        match op {
            Cmp::Lt => self.meet_interval(v, Interval { lo: NEG_INF, hi: add_up(c, -1) }),
            Cmp::Le => self.meet_interval(v, Interval { lo: NEG_INF, hi: c }),
            Cmp::Gt => self.meet_interval(v, Interval { lo: add_lo(c, 1), hi: POS_INF }),
            Cmp::Ge => self.meet_interval(v, Interval { lo: c, hi: POS_INF }),
            Cmp::Eq => self.meet_interval(v, Interval::constant(c)),
            Cmp::Ne => {
                let iv = self.interval(v);
                if c == 0 { add(&mut self.nonzero, v); }
                if iv.lo == c { self.meet_interval(v, Interval { lo: c + 1, hi: POS_INF }); }
                else if iv.hi == c { self.meet_interval(v, Interval { lo: NEG_INF, hi: c - 1 }); }
                else { self.meet_interval(v, Interval::FULL); }
            }
        }
    }

    /// `dst = constant`.
    pub fn assign_const(&mut self, dst: VarId, c: i128) {
        self.kill(dst);
        self.meet_interval(dst, Interval::constant(c));
    }

    /// `dst = src`: `dst` takes every fact of `src`.
    pub fn assign_copy(&mut self, dst: VarId, src: VarId) {
        if dst == src || self.bottom { return; }
        self.kill(dst);
        self.take_facts(dst, src, 0);
        self.add_diff(dst, src, 0);
        self.add_diff(src, dst, 0);
    }

    /// Copy `src`'s facts onto `dst = src + k` (its graph edges but the exact ones, which the
    /// caller's link to `src` leads to, its interval and congruence).
    fn take_facts(&mut self, dst: VarId, src: VarId, k: i128) {
        let iv = self.interval(src).shift(k);
        let c = self.congruence(src).shifted(k);
        let nz = k == 0 && self.is_nonzero(src);
        let out: Vec<(VarId, i128)> = self.edges_from(src).iter().filter(|e| !self.exact(src, e.v, e.c)).map(|e| (e.v, e.c)).collect();
        let into: Vec<(VarId, i128)> = self.diff.iter().filter(|e| e.v == src && !self.exact(e.u, src, e.c)).map(|e| (e.u, e.c)).collect();
        self.meet_interval(dst, iv);
        if c != Congruence::TOP { self.cong.insert(dst, c); }
        if nz { add(&mut self.nonzero, dst); }
        for (w, c) in out { if w != dst { self.add_diff(dst, w, add_up(c, k)); } }
        for (w, c) in into { if w != dst { self.add_diff(w, dst, add_up(c, neg(k))); } }
        if k == 0 {
            let ops: Vec<ExactOp> = self.ops_of(src).collect();
            for op in ops {
                add(&mut self.ops, op.with_dst(dst));
            }
        }
    }

    // A predicate and its MIR evaluation may compute the same expression at
    // different sites. kill() removes its equation on any operand write.
    // A constant's interval says all there is to say.
    fn record(&mut self, op: ExactOp) {
        let dst = op.dst();
        if self.interval(dst).as_const().is_some() { return; }
        if let Some(other) = self.ops.iter().copied().find(|o| o.dst() != dst && o.with_dst(dst) == op) {
            self.add_diff(dst, other.dst(), 0);
            self.add_diff(other.dst(), dst, 0);
        }
        add(&mut self.ops, op);
    }

    /// `dst = src + k`, in place when `dst == src` (`i += 1`).
    pub fn assign_add_const(&mut self, dst: VarId, src: VarId, k: i128) {
        if self.bottom { return; }
        if !finite(k) { self.kill(dst); return; }
        if dst == src {
            self.shift_in_place(dst, k);
            return;
        }
        self.kill(dst);
        let affine: Vec<ExactOp> = self.ops_of(src).filter(|o| matches!(o, ExactOp::Affine { .. })).collect();
        self.take_facts(dst, src, k);
        self.add_diff(dst, src, k);
        self.add_diff(src, dst, -k);
        // A step from a value that is itself `s * a + c` is one more equation about `a`: the edges
        // above say what it is to `src`, and `n` steps leave `n` equations, not one per pair.
        if affine.is_empty() && self.interval(src).lo >= 0 && k > 0 { self.record(ExactOp::Affine { dst, a: src, k: 1, c: k }); }
        for op in affine {
            if let ExactOp::Affine { a, k: s, c, .. } = op {
                if finite(c + k) { self.record(ExactOp::Affine { dst, a, k: s, c: c + k }); }
            }
        }
    }

    /// `v` becomes `v + k`: every fact about it shifts, equations about it no longer hold.
    fn shift_in_place(&mut self, v: VarId, k: i128) {
        let iv = self.interval(v).shift(k);
        self.intervals.remove(v);
        if let Ok(at) = self.cong.find(v) { self.cong.0[at].1 = self.cong.0[at].1.shifted(k); }
        if k != 0 { self.forget_nonzero(v); }
        for e in &mut self.diff {
            if e.u == v { e.c = add_up(e.c, k); } else if e.v == v { e.c = add_up(e.c, neg(k)); }
        }
        self.ops.retain(|o| !o.mentions(v));
        self.meet_interval(v, iv);
    }

    /// `dst = a + b`.
    pub fn assign_add(&mut self, dst: VarId, a: VarId, b: VarId) {
        let (ia, ib) = (self.interval(a), self.interval(b));
        self.kill(dst);
        self.meet_interval(dst, ia.add(ib));
        // An overwritten operand no longer names the value on the RHS.
        if dst != a && finite(ib.hi) { self.add_diff(dst, a, ib.hi); }
        if dst != a && finite(ib.lo) { self.add_diff(a, dst, -ib.lo); }
        if dst != b && finite(ia.hi) { self.add_diff(dst, b, ia.hi); }
        if dst != b && finite(ia.lo) { self.add_diff(b, dst, -ia.lo); }
        if dst != a && dst != b { self.record(ExactOp::Add { dst, a, b }); }
    }

    /// `dst = a - b`.
    pub fn assign_sub(&mut self, dst: VarId, a: VarId, b: VarId) {
        let (ia, ib) = (self.interval(a), self.interval(b));
        self.kill(dst);
        self.meet_interval(dst, ia.sub(ib));
        if dst != a && finite(ib.lo) { self.add_diff(dst, a, -ib.lo); }
        if dst != a && finite(ib.hi) { self.add_diff(a, dst, ib.hi); }
        if dst != a && dst != b { self.record(ExactOp::Sub { dst, a, b }); }
    }

    /// `dst = a * b`.
    pub fn assign_mul(&mut self, dst: VarId, a: VarId, b: VarId) {
        let (ia, ib) = (self.interval(a), self.interval(b));
        self.kill(dst);
        self.meet_interval(dst, ia.mul(ib));
        if ia.lo >= 0 && ib.lo >= 0 && dst != a && dst != b { self.record(ExactOp::Mul { dst, a, b }); }
    }

    /// `dst = k * a + c`.
    pub fn assign_affine(&mut self, dst: VarId, a: VarId, k: i128, c: i128) {
        let ia = self.interval(a);
        self.kill(dst);
        if !finite(k) || !finite(c) { return; }
        self.meet_interval(dst, ia.mul(Interval::constant(k)).shift(c));
        if k > 0 && dst != a {
            self.record(ExactOp::Affine { dst, a, k, c });
            if let Ok(m) = u64::try_from(k) {
                if m > 1 { self.cong.insert(dst, Congruence::new(m, c.rem_euclid(k) as u64)); }
            }
            if ia.lo >= 0 && c >= 0 { self.add_diff(a, dst, 0); }
        }
    }

    /// `dst = a / k` with `k > 0`.
    pub fn assign_div_const(&mut self, dst: VarId, a: VarId, k: i128) {
        let ia = self.interval(a);
        self.kill(dst);
        self.meet_interval(dst, ia.div_const(k));
        if ia.lo >= 0 && k > 0 && dst != a {
            self.record(ExactOp::DivConst { dst, a, k });
            if k >= 1 { self.add_diff(dst, a, 0); }
        }
    }

    /// `dst = a % k` with `k > 0`.
    pub fn assign_rem_const(&mut self, dst: VarId, a: VarId, k: i128) {
        let ia = self.interval(a);
        let ca = self.congruence(a);
        self.kill(dst);
        if k <= 0 { return; }
        if let Some(x) = ia.as_const() {
            self.meet_interval(dst, Interval::constant(x % k));
            return;
        }
        if ia.lo >= 0 {
            self.meet_interval(dst, Interval::new(0, (k - 1).min(ia.hi)));
            if let Ok(m) = u64::try_from(k) {
                if ca.modulus != 1 && (ca.modulus == 0 || ca.modulus % m == 0) { self.meet_interval(dst, Interval::constant((ca.rem % m) as i128)); }
            }
            if dst != a { self.add_diff(dst, a, 0); }
        } else {
            self.meet_interval(dst, Interval::new(-(k - 1), k - 1));
        }
    }

    /// `dst = a & mask` for a nonnegative constant mask.
    pub fn assign_and_const(&mut self, dst: VarId, a: VarId, mask: i128) {
        let ia = self.interval(a);
        let ca = self.congruence(a);
        self.kill(dst);
        if mask < 0 { return; }
        if let Some(x) = ia.as_const() {
            self.meet_interval(dst, Interval::constant(x & mask));
            return;
        }
        let hi = if ia.lo >= 0 { mask.min(ia.hi) } else { mask };
        self.meet_interval(dst, Interval::new(0, hi));
        if ia.lo >= 0 && dst != a { self.add_diff(dst, a, 0); }
        // a low-bit mask is a remainder by a power of two
        if mask < u64::MAX as i128 && (mask + 1) & mask == 0 {
            let m = (mask + 1) as u64;
            if ia.lo >= 0 && ca.modulus > 1 && ca.modulus % m == 0 { self.meet_interval(dst, Interval::constant((ca.rem % m) as i128)); }
        } else if mask & 1 == 0 {
            let tz = mask.trailing_zeros().min(63);
            self.cong.insert(dst, Congruence::new(1u64 << tz, 0));
        }
    }

    /// `dst = a >> k`.
    pub fn assign_shr_const(&mut self, dst: VarId, a: VarId, k: u32) {
        let ia = self.interval(a);
        self.kill(dst);
        if k >= i128::BITS { return; }
        self.meet_interval(dst, Interval {
            lo: if ia.lo <= NEG_INF { NEG_INF } else { ia.lo >> k },
            hi: if ia.hi >= POS_INF { POS_INF } else { ia.hi >> k },
        });
        if ia.lo >= 0 && dst != a { self.add_diff(dst, a, 0); }
    }

    /// The facts both states hold. A graph edge one of them lacks is kept at the bound the other
    /// shows for it (its own path or intervals); an equation must be in both.
    pub fn join(&self, o: &Self) -> Self {
        if self.bottom { return o.clone(); }
        if o.bottom { return self.clone(); }
        let mut out = Self::default();
        out.types = if self.types == o.types { self.types.clone() } else {
            Arc::new(VarMap(self.types.iter().filter_map(|(v, ty)| Some((v, ty.join(o.types.get(v)?)))).collect()))
        };
        for v in self.intervals.union(&o.intervals) {
            let j = self.interval(v).join(o.interval(v));
            if j != out.type_of(v) { out.intervals.0.push((v, j)); }
        }
        let mut paths = Paths::default();
        for (a, b) in [(self, o), (o, self)] {
            for edges in a.diff.chunk_by(|a, b| a.u == b.u) {
                let u = edges[0].u;
                let min_hi = b.upper_paths_from(u, &mut paths);
                for &Edge { v, c, .. } in edges {
                    let bound = c.max(b.upper_cached(u, v, &paths, min_hi));
                    if bound < POS_INF { out.diff.push(Edge { u, v, c: bound }); }
                }
            }
        }
        // of an edge both sides gave, the tighter bound comes first and stays
        out.diff.sort_unstable_by_key(|e| (e.u, e.v, e.c));
        out.diff.dedup_by_key(|e| (e.u, e.v));
        for v in self.cong.union(&o.cong) {
            let j = self.congruence(v).join(o.congruence(v));
            if j.modulus > 1 { out.cong.0.push((v, j)); }
        }
        out.nonzero = self.nonzero.iter().copied().filter(|v| o.is_nonzero(*v))
            .chain(o.nonzero.iter().copied().filter(|v| self.is_nonzero(*v))).collect();
        out.nonzero.sort_unstable();
        out.nonzero.dedup();
        out.ops = self.ops.iter().copied().filter(|op| o.ops.binary_search(op).is_ok()).collect();
        out
    }

    /// The loop-head step after `next` (the join with the previous head state): a bound that
    /// moved jumps to its type's end, an edge that loosened goes, a congruence that changed is
    /// joined. A chain of widenings stops: each one only removes facts.
    pub fn widen(&self, next: &Self) -> Self {
        if self.bottom { return next.clone(); }
        if next.bottom { return self.clone(); }
        let mut out = next.clone();
        out.intervals.0.retain_mut(|(v, iv)| {
            let old = self.interval(*v);
            let ty = next.type_of(*v);
            if iv.lo < old.lo { iv.lo = ty.lo; }
            if iv.hi > old.hi { iv.hi = ty.hi; }
            *iv != ty
        });
        // (an edge is stable when the old state already bounded it as tightly, explicitly or not)
        let mut paths = Paths::default();
        let mut from = None;
        out.diff.retain(|&Edge { u, v, c }| {
            let min_hi = match from {
                Some((at, min_hi)) if at == u => min_hi,
                _ => self.upper_paths_from(u, &mut paths),
            };
            from = Some((u, min_hi));
            c <= self.upper_cached(u, v, &paths, min_hi)
        });
        out.cong.0.retain_mut(|(v, c)| {
            if self.cong.get(*v) != Some(*c) { *c = c.join(self.congruence(*v)); }
            *c != Congruence::TOP
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I: VarId = VarId(0);
    const N: VarId = VarId(1);
    const LEN: VarId = VarId(2);
    const J: VarId = VarId(3);
    const USIZE: Interval = Interval { lo: 0, hi: u64::MAX as i128 };

    fn st(vars: &[VarId]) -> RangeState {
        let mut s = RangeState::default();
        for &v in vars { s.declare(v, USIZE); }
        s
    }

    fn lt(s: &RangeState, a: VarId, b: VarId) -> ProveResult { s.prove_cmp(Lin::var(a), Cmp::Lt, Lin::var(b)) }

    #[test]
    fn range_domain_intervals_and_constants() {
        let mut s = st(&[I, N]);
        s.assign_const(I, 5);
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Lt, Lin::constant(6)), ProveResult::Proven);
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Lt, Lin::constant(5)), ProveResult::Refuted);
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Eq, Lin::constant(5)), ProveResult::Proven);
        s.assume(Lin::var(N), Cmp::Gt, Lin::constant(10));
        assert_eq!(lt(&s, I, N), ProveResult::Proven);
        assert_eq!(s.prove_nonzero(Lin::var(N)), ProveResult::Proven);
        // an unknown usize may be zero
        let t = st(&[J]);
        assert_eq!(t.prove_nonzero(Lin::var(J)), ProveResult::Unknown);
        assert_eq!(t.prove_cmp(Lin::var(J), Cmp::Ge, Lin::constant(0)), ProveResult::Proven, "a type bound is a fact");
        // contradiction: i < 3 and i > 7
        let mut c = st(&[I]);
        c.assume(Lin::var(I), Cmp::Lt, Lin::constant(3));
        c.assume(Lin::var(I), Cmp::Gt, Lin::constant(7));
        assert!(c.is_bottom());
    }

    #[test]
    fn range_domain_difference_graph_is_transitive() {
        // i < n && n <= len  =>  i < len
        let mut s = st(&[I, N, LEN]);
        s.assume(Lin::var(I), Cmp::Lt, Lin::var(N));
        assert_eq!(lt(&s, I, LEN), ProveResult::Unknown, "nothing ties n to len yet");
        s.assume(Lin::var(N), Cmp::Le, Lin::var(LEN));
        assert_eq!(lt(&s, I, LEN), ProveResult::Proven);
        assert_eq!(s.prove_cmp(Lin::var(I).plus(1), Cmp::Le, Lin::var(LEN)), ProveResult::Proven);
        assert_eq!(s.prove_cmp(Lin::var(I).plus(2), Cmp::Le, Lin::var(LEN)), ProveResult::Unknown);
        // i + 1 cannot overflow below a usize bound
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Le, Lin::constant(u64::MAX as i128 - 1)), ProveResult::Proven);
        // a chain of four: a <= b <= c <= d < e
        let v: Vec<VarId> = (10..15).map(VarId).collect();
        let mut t = st(&v);
        for w in v.windows(2).take(3) { t.assume(Lin::var(w[0]), Cmp::Le, Lin::var(w[1])); }
        t.assume(Lin::var(v[3]), Cmp::Lt, Lin::var(v[4]));
        assert_eq!(lt(&t, v[0], v[4]), ProveResult::Proven);
        // a negative cycle is a contradiction
        let mut c = st(&[I, N]);
        c.assume(Lin::var(I), Cmp::Lt, Lin::var(N));
        c.assume(Lin::var(N), Cmp::Le, Lin::var(I));
        assert!(c.is_bottom());
    }

    #[test]
    fn range_domain_assignments_keep_and_kill_facts() {
        let mut s = st(&[I, N, LEN, J]);
        s.assume(Lin::var(N), Cmp::Le, Lin::var(LEN));
        s.assume(Lin::var(I), Cmp::Lt, Lin::var(N));
        s.assign_copy(J, I);
        assert_eq!(lt(&s, J, LEN), ProveResult::Proven, "a copy keeps the facts");
        s.assign_add_const(I, I, 1);
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Le, Lin::var(N)), ProveResult::Proven, "i += 1 after i < n gives i <= n");
        assert_eq!(lt(&s, I, N), ProveResult::Unknown);
        assert_eq!(lt(&s, J, I), ProveResult::Proven, "the old value is one below");
        s.kill(N);
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Le, Lin::var(LEN)), ProveResult::Proven, "eliminating n preserves the path through it");
        s.kill(LEN);
        assert_eq!(s.prove_cmp(Lin::var(I), Cmp::Le, Lin::var(LEN)), ProveResult::Unknown);
    }

    #[test]
    fn range_domain_in_place_arithmetic_uses_old_operands() {
        for a in -4..=4 {
            for b in -4..=4 {
                for dst in [I, J] {
                    let mut s = RangeState::default();
                    s.assign_const(I, a);
                    s.assign_const(J, b);
                    let mut t = s.clone();
                    s.assign_add(dst, I, J);
                    t.assign_sub(dst, I, J);
                    assert!(!s.is_bottom() && !t.is_bottom());
                    assert_eq!(s.interval(dst).as_const(), Some(a + b));
                    assert_eq!(t.interval(dst).as_const(), Some(a - b));
                }
            }
        }
    }

    #[test]
    fn range_domain_remainders_use_rust_sign_and_full_width() {
        let mut s = RangeState::default();
        s.assume_congruent(I, Congruence::new(3, 1));
        s.meet_interval(I, Interval::new(-8, -1));
        assert_eq!(s.prove_rem(I, 3, 1), ProveResult::Unknown);
        s.assign_add_const(I, I, u64::MAX as i128);
        assert_eq!(s.prove_rem(I, 3, 1), ProveResult::Proven);
        assert_eq!(s.prove_rem(I, 3, 4), ProveResult::Unknown);
        s.assign_const(J, 1 << 64);
        assert_eq!(s.prove_rem(J, 3, 0), ProveResult::Unknown);
        s.assign_rem_const(J, J, 3);
        assert_eq!(s.interval(J).as_const(), Some(1));
        assert_eq!(s.prove_rem(J, 0, 1), ProveResult::Unknown);
    }

    #[test]
    fn range_domain_extreme_offsets_degrade_conservatively() {
        let mut s = RangeState::default();
        s.assign_const(I, POS_INF);
        s.assign_div_const(J, I, 2);
        assert!(s.interval(J).contains(POS_INF / 2));
        s.assign_add_const(I, I, -1);
        assert!(s.interval(I).contains(POS_INF - 1));
        s.assign_and_const(J, I, i128::MAX);
        s.assume(Lin::var(J), Cmp::Lt, Lin::constant(i128::MIN));
        assert!(!s.is_bottom());
        assert_eq!(s.prove_cmp(Lin::var(J), Cmp::Lt, Lin::constant(i128::MIN)), ProveResult::Unknown);
    }

    #[test]
    fn range_domain_two_dimensional_index_lemma() {
        // idx = i * stride + j, i < frames, j < stride, prod = frames * stride, prod <= len
        let (frames, stride, row, idx, prod) = (VarId(20), VarId(21), VarId(22), VarId(23), VarId(24));
        let mut s = st(&[I, J, LEN, frames, stride, row, idx, prod]);
        s.assign_mul(prod, frames, stride);
        s.assume(Lin::var(prod), Cmp::Le, Lin::var(LEN));
        s.assume(Lin::var(I), Cmp::Lt, Lin::var(frames));
        s.assume(Lin::var(J), Cmp::Lt, Lin::var(stride));
        s.assign_mul(row, I, stride);
        s.assign_add(idx, row, J);
        assert_eq!(lt(&s, idx, prod), ProveResult::Proven);
        assert_eq!(lt(&s, idx, LEN), ProveResult::Proven);
        // without j < stride the rectangle does not hold
        let mut t = st(&[I, J, LEN, frames, stride, row, idx, prod]);
        t.assign_mul(prod, frames, stride);
        t.assume(Lin::var(prod), Cmp::Le, Lin::var(LEN));
        t.assume(Lin::var(I), Cmp::Lt, Lin::var(frames));
        t.assume(Lin::var(J), Cmp::Le, Lin::var(stride));
        t.assign_mul(row, I, stride);
        t.assign_add(idx, row, J);
        assert_eq!(lt(&t, idx, LEN), ProveResult::Unknown);
    }

    #[test]
    fn range_domain_stride_div_mul_lemma() {
        // q = len / 2, frame < q: frame * 2 and frame * 2 + 1 are below len
        let (q, f, a, b) = (VarId(30), VarId(31), VarId(32), VarId(33));
        let mut s = st(&[LEN, q, f, a, b]);
        s.assign_div_const(q, LEN, 2);
        s.assume(Lin::var(f), Cmp::Lt, Lin::var(q));
        s.assign_affine(a, f, 2, 0);
        s.assign_add_const(b, a, 1);
        assert_eq!(lt(&s, a, LEN), ProveResult::Proven);
        assert_eq!(lt(&s, b, LEN), ProveResult::Proven);
        // + 2 goes past the end
        let c = VarId(34);
        s.declare(c, USIZE);
        s.assign_add_const(c, a, 2);
        assert_eq!(lt(&s, c, LEN), ProveResult::Unknown);
    }

    #[test]
    fn range_domain_masks_shifts_and_congruence() {
        let (x, m, h) = (VarId(40), VarId(41), VarId(42));
        let mut s = st(&[x, m, h]);
        s.assign_and_const(m, x, 32767);
        assert_eq!(s.prove_cmp(Lin::var(m), Cmp::Lt, Lin::constant(32768)), ProveResult::Proven);
        assert_eq!(s.prove_cmp(Lin::var(m), Cmp::Lt, Lin::constant(32767)), ProveResult::Unknown);
        s.assume(Lin::var(x), Cmp::Lt, Lin::constant(1024));
        s.assign_shr_const(h, x, 4);
        assert_eq!(s.prove_cmp(Lin::var(h), Cmp::Lt, Lin::constant(64)), ProveResult::Proven);
        // n & !3 is a multiple of four; its remainder by 4 is zero
        let (n, r) = (VarId(43), VarId(44));
        s.declare(n, USIZE);
        s.declare(r, USIZE);
        s.assign_and_const(n, x, (u64::MAX & !3) as i128);
        assert_eq!(s.prove_rem(n, 4, 0), ProveResult::Proven);
        assert_eq!(s.prove_rem(n, 8, 0), ProveResult::Unknown);
        s.assign_rem_const(r, n, 4);
        assert_eq!(s.prove_cmp(Lin::var(r), Cmp::Eq, Lin::constant(0)), ProveResult::Proven);
        // congruences join to their common modulus
        assert_eq!(Congruence::new(8, 4).join(Congruence::new(8, 0)), Congruence::new(4, 0));
        assert_eq!(Congruence::new(0, 3).join(Congruence::new(0, 7)), Congruence::new(4, 3));
    }

    #[test]
    fn range_domain_signed_nonzero() {
        let x = VarId(50);
        let mut s = RangeState::default();
        s.declare(x, Interval::of_int(32, true));
        assert_eq!(s.prove_nonzero(Lin::var(x)), ProveResult::Unknown);
        s.assume(Lin::var(x), Cmp::Ne, Lin::constant(0));
        assert_eq!(s.prove_nonzero(Lin::var(x)), ProveResult::Proven, "x != 0 is no interval of an i32");
        assert_eq!(s.prove_cmp(Lin::var(x), Cmp::Gt, Lin::constant(0)), ProveResult::Unknown);
        let mut j = s.join(&{ let mut t = RangeState::default(); t.declare(x, Interval::of_int(32, true)); t.assign_const(x, 4); t });
        assert_eq!(j.prove_nonzero(Lin::var(x)), ProveResult::Proven, "both sides are nonzero");
        j.assume(Lin::var(x), Cmp::Ge, Lin::constant(0));
        assert_eq!(j.prove_cmp(Lin::var(x), Cmp::Ge, Lin::constant(1)), ProveResult::Proven);
    }

    #[test]
    fn range_domain_join_keeps_edges_implied_by_the_other_side() {
        // entry: i = 0; back edge: i <= n. Both give i <= n.
        let mut entry = st(&[I, N]);
        entry.assign_const(I, 0);
        let mut back = st(&[I, N]);
        back.assume(Lin::var(I), Cmp::Le, Lin::var(N));
        let j = entry.join(&back);
        assert_eq!(j.prove_cmp(Lin::var(I), Cmp::Le, Lin::var(N)), ProveResult::Proven);
        assert_eq!(j.prove_cmp(Lin::var(I), Cmp::Lt, Lin::var(N)), ProveResult::Unknown);
        // a join with bottom is the other side
        assert_eq!(RangeState::bottom().join(&entry), entry);
    }

    #[test]
    fn range_domain_widening_terminates() {
        // i = 0; loop { i += 1 }: the head's interval widens to the type's end in one step
        let mut head = st(&[I, N]);
        head.assign_const(I, 0);
        head.assume(Lin::var(I), Cmp::Le, Lin::var(N));
        let mut steps = 0;
        loop {
            let mut body = head.clone();
            body.assume(Lin::var(I), Cmp::Lt, Lin::var(N));
            body.assign_add_const(I, I, 1);
            let next = head.widen(&head.join(&body));
            steps += 1;
            if next == head { break; }
            head = next;
            assert!(steps < 8, "widening must stop");
        }
        assert_eq!(head.prove_cmp(Lin::var(I), Cmp::Le, Lin::var(N)), ProveResult::Proven, "the invariant i <= n survives");
        assert_eq!(head.prove_cmp(Lin::var(I), Cmp::Ge, Lin::constant(0)), ProveResult::Proven);
    }

    #[test]
    fn range_domain_unprovable_cases_stay_unknown() {
        let mut s = st(&[I, N, LEN]);
        assert_eq!(lt(&s, I, LEN), ProveResult::Unknown);
        s.assume(Lin::var(I), Cmp::Le, Lin::var(LEN));
        assert_eq!(lt(&s, I, LEN), ProveResult::Unknown, "i <= len is no i < len");
        assert_eq!(s.prove_rem(I, 2, 0), ProveResult::Unknown);
        s.assign_mul(N, I, I);
        assert_eq!(s.prove_cmp(Lin::var(N), Cmp::Le, Lin::constant(1 << 20)), ProveResult::Unknown);
        assert!(!s.is_bottom());
        assert_eq!(Interval::of_int(8, false), Interval::new(0, 255));
        assert_eq!(Interval::of_int(8, true), Interval::new(-128, 127));
        assert_eq!(Interval::new(-7, 9).div_const(2).lo <= -3, true);
    }

    #[test]
    fn range_domain_sums_cancel_across_equations() {
        let v = |x| Lin::var(x);
        let [start, n, end, len, back, room] = [0, 1, 2, 3, 4, 5].map(VarId);
        // end = start + n: end - start == n, through a copy of `end` too
        let mut s = st(&[start, n, end, len, back, room]);
        s.assign_add(end, start, n);
        s.assign_copy(len, end);
        s.assign_sub(back, len, start);
        assert_eq!(s.prove_cmp(v(back), Cmp::Eq, v(n)), ProveResult::Proven);
        assert_eq!(s.prove_cmp(v(back), Cmp::Lt, v(n)), ProveResult::Refuted);
        // back = len - start is one byte: `start` is below `len`
        let mut s = st(&[start, n, end, len, back, room]);
        s.assign_sub(back, len, start);
        assert_eq!(s.prove_cmp(v(start), Cmp::Lt, v(len)), ProveResult::Unknown);
        s.assume(v(back), Cmp::Eq, Lin::constant(1));
        assert_eq!(s.prove_cmp(v(start), Cmp::Lt, v(len)), ProveResult::Proven);
        // room = len - start, n <= room: start + n <= len, and one more does not fit
        let mut s = st(&[start, n, end, len, back, room]);
        s.assign_sub(room, len, start);
        s.assume(v(n), Cmp::Le, v(room));
        s.assign_add(end, start, n);
        assert_eq!(s.prove_cmp(v(end), Cmp::Le, v(len)), ProveResult::Proven);
        assert_eq!(s.prove_cmp(v(end), Cmp::Lt, v(len)), ProveResult::Unknown);
        assert!(s.linear_upper(v(end), Lin::constant(0)) <= USIZE.hi, "the sum fits its type");
        // a changed operand takes the equation with it
        s.assign_add_const(start, start, 1);
        assert_eq!(s.prove_cmp(v(end), Cmp::Le, v(len)), ProveResult::Unknown);
        assert!(!s.is_bottom());
    }

    /// Whatever the linear rule claims holds for every small assignment that meets the facts.
    #[test]
    fn range_domain_linear_bounds_are_sound() {
        let [a, b, c, sum, diff] = [0, 1, 2, 3, 4].map(VarId);
        for slack in -2..=2 {
            let mut s = RangeState::default();
            for x in [a, b, c] { s.declare(x, Interval::new(0, 4)); }
            s.assign_add(sum, a, b);
            s.assign_sub(diff, c, a);
            s.assume(Lin::var(b), Cmp::Le, Lin::var(diff).plus(slack));
            for (x, y) in [(sum, c), (c, sum), (diff, b), (b, diff), (sum, diff), (diff, sum)] {
                let bound = s.linear_upper(Lin::var(x), Lin::var(y));
                for (va, vb, vc) in (0..125).map(|i| (i % 5, i / 5 % 5, i / 25)) {
                    let value = |v| [va, vb, vc, va + vb, vc - va][(v as VarId).0 as usize];
                    if value(b) <= value(diff) + slack { assert!(value(x) - value(y) <= bound, "{x:?} - {y:?} <= {bound} at {va} {vb} {vc}"); }
                }
            }
        }
    }

    /// An offset moved on step by step names its start, not every value on the way.
    #[test]
    fn range_domain_repeated_steps_stay_linear() {
        let vars: Vec<VarId> = (0..200).map(VarId).collect();
        let mut s = st(&vars);
        s.assume(Lin::var(vars[0]), Cmp::Le, Lin::constant(1 << 20));
        for w in vars.windows(2) { s.assign_add_const(w[1], w[0], 1); }
        assert_eq!(s.ops.len(), 199);
        s.retain(|v| v == vars[0] || v == vars[199]);
        assert!(s.facts() < 10, "{} facts of two variables", s.facts());
        assert_eq!(s.prove_cmp(Lin::var(vars[199]), Cmp::Eq, Lin::var(vars[0]).plus(199)), ProveResult::Proven);
        // so do copies, whose links survive the loss of any of them, with what bounds one of them
        let mut e = st(&vars);
        for w in vars[..199].windows(2) { e.assign_copy(w[1], w[0]); }
        e.assume(Lin::var(vars[50]), Cmp::Lt, Lin::var(vars[199]));
        assert!(e.facts() < 1000, "{} facts", e.facts());
        assert_eq!(lt(&e, vars[150], vars[199]), ProveResult::Proven);
        e.retain(|v| v.0 % 100 == 99);
        assert_eq!(lt(&e, vars[99], vars[199]), ProveResult::Proven);
        assert!(e.facts() < 10, "{} facts of two variables", e.facts());
        let mut c = RangeState::default();
        c.assign_const(vars[0], 8);
        for w in vars.windows(2) { c.assign_add_const(w[1], w[0], 1); }
        assert_eq!((c.ops.len(), c.interval(vars[199]).as_const()), (0, Some(207)));
    }

    #[test]
    fn range_domain_dense_diamond_join_and_widen_stay_fast() {
        // Build a layered DAG with 6 layers x 12 nodes and full forward edges between adjacent
        // layers (plus decreasing edge weights per predecessor so an undeduplicated frontier
        // would expand exponentially across HOPS).
        let vars: Vec<VarId> = (0..72).map(VarId).collect();
        let mut a = st(&vars);
        let mut b = st(&vars);
        for layer in 0..5 {
            for i in 0..12 {
                let u = VarId((layer * 12 + i) as u32);
                for j in 0..12 {
                    let v = VarId(((layer + 1) * 12 + j) as u32);
                    let w = (12 - i) as i128;
                    a.add_diff(u, v, w);
                    b.add_diff(u, v, w + 1);
                }
            }
        }
        let j = a.join(&b);
        assert_eq!(j.upper_diff_plain(VarId(0), VarId(48), &mut Paths::default()), 19);
        assert_eq!(j.upper_diff_plain(VarId(0), VarId(60), &mut Paths::default()), u64::MAX as i128);
        let w = a.widen(&j);
        assert_eq!(w.upper_diff_plain(VarId(0), VarId(12), &mut Paths::default()), u64::MAX as i128);
        assert_eq!(a.widen(&a.join(&a)).upper_diff_plain(VarId(0), VarId(48), &mut Paths::default()), 15);
    }

    #[test]
    fn range_domain_paths_handles_sparse_high_var_ids() {
        let mut vars: Vec<VarId> = (0..20).map(VarId).collect();
        let hi = VarId(u32::MAX);
        vars.push(hi);
        let mut s = st(&vars);
        for i in 1..20 {
            s.add_diff(VarId(0), VarId(i), i as i128);
        }
        s.add_diff(VarId(0), hi, 5);
        s.add_diff(hi, VarId(19), 7);
        let mut paths = Paths::default();
        assert_eq!(s.upper_diff_plain(VarId(0), VarId(19), &mut paths), 12);
        assert_eq!(s.upper_diff_plain(VarId(0), hi, &mut paths), 5);
        assert!(paths.index.len() <= 20);
    }
}
