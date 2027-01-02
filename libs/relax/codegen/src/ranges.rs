//! Value ranges (O3): integer intervals and compare facts carried forward through the CFG,
//! used to decide compares -- bounds checks above all -- whose outcome the ranges fix.
//!
//! RIR keeps an integer extended to 64 bits by its type; an interval here is over that 64-bit
//! value read as u64 (`lo <= hi`, never wrapping). RIR is not SSA, so every fact is flow
//! sensitive: a definition of a vreg ends every fact that mentions it. Facts come from
//! - definitions: constants, masks, zero-extending loads and conversions, non-wrapping
//!   add / sub / shifts / multiplication / division / remainder by constants, `d = c ? a : b`;
//! - branch edges: `c = x < k` (any condition, against a constant or a vreg) refines x on the
//!   edge it holds on, and through `x = y + k` also y;
//! - loop headers keep only the facts on vregs the loop never defines, plus a hypothesis for each
//!   counting-up loop variable (defined in the loop only by `v = v + k`, k >= 1, or a copy of
//!   such a sum) and compared in the loop with a bound known on entry: v stays in [its entry
//!   minimum, its type's natural maximum minus k]. The pass runs with the hypotheses on a copy
//!   and keeps the result only when every back edge carries v inside its hypothesis (induction
//!   over the loop's iterations); failed ones are dropped and the pass reruns (at most three
//!   rounds, then none). A counting-down variable (`v = v - k`) stays in [0, its entry maximum]
//!   by the same rule, and an order `v <= y` with a y the loop does not define, true on entry, is
//!   kept when every back edge shows it again.
//! A non-negative dividend makes a signed division / remainder by 2^k (expanded by
//! `div_by_const` into a sign-bias sequence) a plain shift / mask: `(i % 1024) as f32` over
//! `0..n` is one `and`, as rustc's.
//! A mask or a 32-bit sign extension of a value the interval shows to need neither goes too.
//! RELAX_OPT=-rangeorder, -rangedown, -rangenarrow: without the chained orders, the counting-down
//! variables and kept orders, or the narrow rewrites (bisection).
//! A compare the facts decide becomes a constant (`simplify` then folds its branch), and
//! `d = (b + k) - b` becomes `k`. rustc's LLVM removes these checks the same way (correlated
//! value propagation + instcombine); without it every masked index into a fixed array keeps its
//! bounds check (deflate: four per hash-chain probe). RELAX_NO_RANGES=1 turns it off.
use relax_backend::analysis::{FuncAnalysis, PassMut, PredGraph};
use relax_backend::dom::DomNode;
use relax_backend::regalloc::for_defs;
use relax_backend::rir::*;
use relax_base::range_domain::{Congruence, Interval, RangeState, VarId};
use relax_base::zone_alloc;

/// The hash of a block pair or a hypothesis: multiply-rotate (SipHash's per-key cost showed in O3
/// profiles), its well mixed upper half.
fn vhash(words: &[u32]) -> usize {
    (words.iter().fold(0u64, |h, &x| (h.rotate_left(5) ^ x as u64).wrapping_mul(0x517c_c1b7_2722_0a95)) >> 32) as usize
}

/// What a thread keeps of its scratch between functions, in bytes.
const MAX_RETAIN_BYTES: usize = 4 << 20;
/// The states a thread keeps between functions.
const MAX_POOLED_STATES: usize = 32;

/// `v` empty, with room for `min` on the program's heap. It grows there in any phase (zone_alloc
/// never moves a heap block into an arena), so what a thread keeps pins no arena chunk.
#[inline]
fn ready_vec<T>(v: &mut Vec<T>, min: usize) {
    v.clear();
    if v.capacity() < min {
        zone_alloc::kept_with(|| v.reserve_exact(min));
    }
}

/// Before a push: a list without storage gets its first `min` places on the program's heap. So every
/// list of the scratch starts there, and an empty one costs nothing.
#[inline]
fn first_room<T>(v: &mut Vec<T>, min: usize) {
    if v.capacity() == 0 { ready_vec(v, min); }
}

/// `to` holds what `from` does. Nothing is reserved for an empty list.
fn copy_list<T: Copy>(to: &mut Vec<T>, from: &[T], min: usize) {
    to.clear();
    if from.is_empty() { return; }
    if to.capacity() < from.len() { ready_vec(to, from.len().next_power_of_two().max(min)); }
    to.extend_from_slice(from);
}

fn arena_owns(p: *const u8) -> bool {
    zone_alloc::compiler_owns(p) || zone_alloc::burst_owns(p) || zone_alloc::slots_owns(p)
}

/// Frees `v` when an arena holds it or it is over MAX_RETAIN_BYTES; returns the bytes it still has.
/// Its entries stay.
fn keep_table<T>(v: &mut Vec<T>) -> usize {
    let bytes = v.capacity().saturating_mul(std::mem::size_of::<T>());
    if bytes != 0 && (bytes > MAX_RETAIN_BYTES || arena_owns(v.as_ptr().cast())) {
        *v = Vec::new();
        return 0;
    }
    bytes
}

/// `keep_table` of a buffer, emptied.
fn keep_vec<T>(v: &mut Vec<T>) -> usize {
    v.clear();
    keep_table(v)
}

/// A list on the stack. Its users push at most once per fact of a capped list.
struct Stack<T, const N: usize> {
    items: [T; N],
    len: usize,
}

impl<T: Copy, const N: usize> Stack<T, N> {
    fn new(fill: T) -> Self {
        Self { items: [fill; N], len: 0 }
    }
    fn push(&mut self, x: T) {
        self.items[self.len] = x;
        self.len += 1;
    }
    fn pop(&mut self) -> Option<T> {
        self.len = self.len.checked_sub(1)?;
        Some(self.items[self.len])
    }
}

impl<T, const N: usize> std::ops::Deref for Stack<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.items[..self.len]
    }
}

/// Values by vreg (or block): an entry counts only under the current stamp, so `clear` is O(1).
struct EpochMap<T> {
    vals: Vec<T>,
    epoch: Vec<u32>,
    /// never 0, the stamp of an entry that is not there
    cur: u32,
}

impl<T> Default for EpochMap<T> {
    fn default() -> Self {
        Self { vals: Vec::new(), epoch: Vec::new(), cur: 1 }
    }
}

impl<T: Copy> EpochMap<T> {
    fn clear(&mut self) {
        self.cur = self.cur.checked_add(1).unwrap_or_else(|| {
            self.epoch.fill(0);
            1
        });
    }
    #[inline]
    fn contains(&self, v: u32) -> bool {
        self.epoch.get(v as usize) == Some(&self.cur)
    }
    #[inline]
    fn get(&self, v: u32) -> Option<&T> {
        if self.contains(v) { self.vals.get(v as usize) } else { None }
    }
    /// The entry of `v`, made from `new` when there is none.
    #[inline]
    fn or_insert(&mut self, v: u32, new: T) -> &mut T {
        let k = v as usize;
        if k >= self.epoch.len() { self.grow(k, new); }
        if self.epoch[k] != self.cur {
            self.epoch[k] = self.cur;
            self.vals[k] = new;
        }
        &mut self.vals[k]
    }
    #[cold]
    fn grow(&mut self, k: usize, fill: T) {
        let n = (k + 1).max(self.epoch.len() * 2).max(64);
        zone_alloc::kept_with(|| {
            self.vals.resize(n, fill);
            self.epoch.resize(n, 0);
        });
    }
    /// The value `v` had.
    #[inline]
    fn insert(&mut self, v: u32, new: T) -> Option<T> {
        let old = self.get(v).copied();
        *self.or_insert(v, new) = new;
        old
    }
    fn remove(&mut self, v: u32) {
        if self.contains(v) { self.epoch[v as usize] = 0; }
    }
    fn keep(&mut self) -> usize {
        let bytes = keep_table(&mut self.vals) + keep_table(&mut self.epoch);
        if self.vals.len() != self.epoch.len() {
            *self = Self::default();
            return 0;
        }
        bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct R {
    lo: u64,
    hi: u64,
}

/// The known intervals by vreg, ascending: a state is cloned and joined per edge.
#[derive(Clone, Default)]
struct Intervals(Vec<(u32, R)>);

impl Intervals {
    fn find(&self, v: u32) -> Result<usize, usize> {
        // (most are given in ascending order)
        match self.0.last() {
            Some(l) if l.0 >= v => self.0.binary_search_by_key(&v, |e| e.0),
            _ => Err(self.0.len()),
        }
    }
    fn get(&self, v: u32) -> Option<R> {
        self.find(v).ok().map(|k| self.0[k].1)
    }
    fn insert(&mut self, v: u32, r: R) {
        match self.find(v) {
            Ok(k) => self.0[k].1 = r,
            Err(k) => {
                first_room(&mut self.0, 16);
                self.0.insert(k, (v, r));
            }
        }
    }
    fn remove(&mut self, v: u32) {
        if let Ok(k) = self.find(v) {
            self.0.remove(k);
        }
    }
    /// What both hold: the hull of the two intervals.
    fn join(&mut self, o: &Intervals) {
        let mut other = o.0.iter().peekable();
        self.0.retain_mut(|(v, a)| {
            while other.next_if(|e| e.0 < *v).is_some() {}
            let Some((_, b)) = other.next_if(|e| e.0 == *v) else { return false };
            a.lo = a.lo.min(b.lo);
            a.hi = a.hi.max(b.hi);
            true
        });
    }
}

/// A compare's operand: a vreg or a constant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Opnd {
    V(u32),
    K(i64),
}

/// An unsigned register sum or difference, modulo 2^bits. When exact, the
/// equation also holds over the full register values as natural numbers.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Arithmetic {
    result: u32,
    lhs: u32,
    rhs: u32,
    bits: u8,
    exact: bool,
}

impl Arithmetic {
    fn record(self, facts: &mut Vec<Self>) {
        // Joins intersect these lists. Forgetting the oldest equation only
        // leaves its bounds check in place.
        if facts.len() == 64 { facts.remove(0); }
        first_room(facts, 8);
        facts.push(self);
    }

    fn other_addend(&self, aliases: &[u32]) -> Option<u32> {
        if aliases.contains(&self.lhs) { Some(self.rhs) }
        else if aliases.contains(&self.rhs) { Some(self.lhs) }
        else { None }
    }
}

/// Additional unsigned facts for the shared proof domain. A scale and a
/// product describe the low word only, until a no-wrap proof succeeds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fact {
    Quotient(u32, u32, u64),
    Scale(u32, u32, u64, u64),
    Product(u32, u32, u32),
    High(u32, u32, u32),
    ProductLe(u32, u32, u32),
    Diff(u32, u32, i128),
    Congruent(u32, Congruence),
    Rem(u32, u32, u64),
}

impl Fact {
    /// A fact survives a write only if every old value still has a name.
    fn remap(self, v: impl Fn(u32) -> Option<u32>) -> Option<Self> {
        use Fact::*;
        Some(match self {
            Quotient(d, a, k) => Quotient(v(d)?, v(a)?, k),
            Scale(d, a, k, c) => Scale(v(d)?, v(a)?, k, c),
            Product(d, a, b) => Product(v(d)?, v(a)?, v(b)?),
            High(d, a, b) => High(v(d)?, v(a)?, v(b)?),
            ProductLe(a, b, d) => ProductLe(v(a)?, v(b)?, v(d)?),
            Diff(a, b, c) => Diff(v(a)?, v(b)?, c),
            Congruent(a, c) => Congruent(v(a)?, c),
            Rem(d, a, k) => Rem(v(d)?, v(a)?, k),
        })
    }
}

/// x cond y (signed?)
type Rel = (Cond, bool, u32, Opnd);

#[derive(Clone, Default)]
struct State {
    /// known intervals
    rng: Intervals,
    /// d = (x cond y) of the compare that last defined d
    cmp: Vec<(u32, Cond, bool, u32, Opnd)>,
    /// d = x + k exactly (mod 2^bits of its type; `wide`: 64-bit, or no wrap shown)
    lin: Vec<(u32, u32, i64, u8)>,
    /// x cond y known true (from branch edges)
    rel: Vec<Rel>,
    /// d <= x (signed?, d, x): d is a select of two values and a compare of them, `min(x, y)`
    le: Vec<(bool, u32, u32)>,
    sums: Vec<Arithmetic>,
    diffs: Vec<Arithmetic>,
    facts: Vec<Fact>,
}

impl State {
    // A join or a return often frees the storage for the next split.
    // Replace every fact list, including those empty on this path.
    fn fork(&self, spare: &mut Option<State>) -> State {
        let Some(mut out) = spare.take() else { return self.clone() };
        let Self { rng, cmp, lin, rel, le, sums, diffs, facts } = self;
        copy_list(&mut out.rng.0, &rng.0, 16);
        copy_list(&mut out.cmp, cmp, 8);
        copy_list(&mut out.lin, lin, 8);
        copy_list(&mut out.rel, rel, 8);
        copy_list(&mut out.le, le, 8);
        copy_list(&mut out.sums, sums, 8);
        copy_list(&mut out.diffs, diffs, 8);
        copy_list(&mut out.facts, facts, 8);
        out
    }

    fn clear(&mut self) {
        let Self { rng, cmp, lin, rel, le, sums, diffs, facts } = self;
        rng.0.clear();
        cmp.clear();
        lin.clear();
        rel.clear();
        le.clear();
        sums.clear();
        diffs.clear();
        facts.clear();
    }

    fn keep(&mut self) -> usize {
        let Self { rng, cmp, lin, rel, le, sums, diffs, facts } = self;
        keep_vec(&mut rng.0) + keep_vec(cmp) + keep_vec(lin) + keep_vec(rel) + keep_vec(le) + keep_vec(sums) + keep_vec(diffs) + keep_vec(facts)
    }

    fn kill(&mut self, v: u32) {
        // what is known of v stays known of an exact copy of it (`t = i; i = i + 1`: the step's
        // `i + 1` is `t + 1` afterwards, and t's facts reach the next iteration's i)
        let copy = self.lin.iter().find_map(|&(d, x, k, b)| {
            if k != 0 || b < 64 {
                None
            } else if x == v && d != v {
                Some(d)
            } else if d == v && x != v {
                Some(x)
            } else {
                None
            }
        });
        if let Some(w) = copy {
            let sub = |x: u32| if x == v { w } else { x };
            let subo = |o: Opnd| if o == Opnd::V(v) { Opnd::V(w) } else { o };
            // (in place: the entries kept so far are a prefix, each new one is looked up in it)
            let mut n = 0;
            for i in 0..self.lin.len() {
                let (d, x, k, b) = self.lin[i];
                let e = (sub(d), sub(x), k, b);
                if e.0 != e.1 && !self.lin[..n].contains(&e) {
                    self.lin[n] = e;
                    n += 1;
                }
            }
            self.lin.truncate(n);
            let mut n = 0;
            for i in 0..self.rel.len() {
                let (c, sg, x, y) = self.rel[i];
                let e = (c, sg, sub(x), subo(y));
                if Opnd::V(e.2) != e.3 && !self.rel[..n].contains(&e) {
                    self.rel[n] = e;
                    n += 1;
                }
            }
            self.rel.truncate(n);
            for e in self.le.iter_mut() {
                *e = (e.0, sub(e.1), sub(e.2));
            }
            self.le.retain(|e| e.1 != e.2);
            for f in self.sums.iter_mut().chain(&mut self.diffs) {
                f.result = sub(f.result);
                f.lhs = sub(f.lhs);
                f.rhs = sub(f.rhs);
            }
            for e in self.cmp.iter_mut() {
                if e.0 != v {
                    *e = (e.0, e.1, e.2, sub(e.3), subo(e.4));
                }
            }
            if let Some(r) = self.rng.get(v) {
                self.narrow(w, r);
            }
        }
        self.rng.remove(v);
        self.cmp.retain(|(d, _, _, x, y)| *d != v && *x != v && *y != Opnd::V(v));
        self.lin.retain(|(d, x, _, _)| *d != v && *x != v);
        self.rel.retain(|(_, _, x, y)| *x != v && *y != Opnd::V(v));
        self.le.retain(|(_, d, x)| *d != v && *x != v);
        let survives = |f: &Arithmetic| f.result != v && f.lhs != v && f.rhs != v;
        self.sums.retain(survives);
        self.diffs.retain(survives);
        self.facts.retain_mut(|f| {
            let Some(mapped) = f.remap(|x| if x == v { copy } else { Some(x) }) else { return false };
            *f = mapped;
            true
        });
    }
    fn get(&self, v: u32) -> Option<R> {
        self.rng.get(v)
    }
    /// x's interval narrowed to r (intersection; an empty one means the path cannot run --
    /// kept as is, nothing is concluded from it)
    fn narrow(&mut self, x: u32, r: R) {
        let n = match self.get(x) {
            Some(o) => R { lo: o.lo.max(r.lo), hi: o.hi.min(r.hi) },
            None => r,
        };
        if n.lo <= n.hi {
            self.rng.insert(x, n);
        }
    }
    /// the meet of two states at a join: facts both hold (intervals: their hull)
    fn join(mut self, o: &State) -> State {
        // Most entries are an unchanged common prefix from the split.
        // Keep list order and duplicate facts, including after a kill.
        fn intersect<T: PartialEq>(facts: &mut Vec<T>, other: &[T]) {
            let mut k = 0;
            facts.retain(|f| {
                let i = k;
                k += 1;
                other.get(i) == Some(f) || other.contains(f)
            });
        }
        self.rng.join(&o.rng);
        intersect(&mut self.cmp, &o.cmp);
        intersect(&mut self.lin, &o.lin);
        intersect(&mut self.rel, &o.rel);
        intersect(&mut self.le, &o.le);
        intersect(&mut self.sums, &o.sums);
        intersect(&mut self.diffs, &o.diffs);
        intersect(&mut self.facts, &o.facts);
        self
    }
    /// Only facts the loop body cannot change.
    fn keep_outside(&mut self, out: impl Fn(u32) -> bool) {
        let opo = |o: &Opnd| match o {
            Opnd::V(v) => out(*v),
            Opnd::K(_) => true,
        };
        self.rng.0.retain(|e| out(e.0));
        self.cmp.retain(|(d, _, _, x, y)| out(*d) && out(*x) && opo(y));
        self.lin.retain(|(d, x, _, _)| out(*d) && out(*x));
        self.rel.retain(|(_, _, x, y)| out(*x) && opo(y));
        self.le.retain(|(_, d, x)| out(*d) && out(*x));
        let invariant = |f: &Arithmetic| out(f.result) && out(f.lhs) && out(f.rhs);
        self.sums.retain(invariant);
        self.diffs.retain(invariant);
        self.facts.retain(|f| f.remap(|v| out(v).then_some(v)).is_some());
    }
}

fn bits(it: IntTy) -> u32 {
    (it.bits as u32).min(64)
}

/// The largest canonical value of type `it` that reads as the same number unsigned and as its
/// type (unsigned: 2^bits - 1; signed: 2^(bits-1) - 1): arithmetic below it behaves as on
/// natural numbers.
fn nat_max(it: IntTy) -> u64 {
    let b = bits(it);
    if it.signed {
        (1u64 << (b - 1)) - 1
    } else if b == 64 {
        u64::MAX
    } else {
        (1u64 << b) - 1
    }
}

fn mk(lo: u128, hi: u128, max: u64) -> Option<R> {
    if lo <= hi && hi <= max as u128 {
        Some(R { lo: lo as u64, hi: hi as u64 })
    } else {
        None
    }
}

fn konst(k: i64) -> R {
    R { lo: k as u64, hi: k as u64 }
}

/// The interval of `a op b` of type it, a and b as natural numbers within it (else None).
fn arith(op: IOp, it: IntTy, a: R, b: R) -> Option<R> {
    let m = nat_max(it);
    if a.hi > m || b.hi > m {
        // a negative signed value or beyond the type: only masks still say something
        return match op {
            IOp::And if b.hi <= m => Some(R { lo: 0, hi: b.hi }),
            IOp::And if a.hi <= m => Some(R { lo: 0, hi: a.hi }),
            _ => None,
        };
    }
    let (al, ah, bl, bh) = (a.lo as u128, a.hi as u128, b.lo as u128, b.hi as u128);
    match op {
        IOp::Add => mk(al + bl, ah + bh, m),
        IOp::Sub => {
            if al >= bh {
                mk(al - bh, ah - bl, m)
            } else {
                None
            }
        }
        IOp::Mul => mk(al * bl, ah * bh, m),
        IOp::And => Some(R { lo: 0, hi: a.hi.min(b.hi) }),
        IOp::Or | IOp::Xor => {
            let top = a.hi.max(b.hi);
            let p = if top == 0 { 0 } else { u64::MAX >> top.leading_zeros() };
            mk(if op == IOp::Or { al.max(bl) } else { 0 }, p as u128, m)
        }
        // (a count of the type's width or more is not this shift: the backends mask an immediate
        // count to the width, `u32 >> 32` is the value unshifted)
        IOp::Shr if b.lo == b.hi && b.lo < bits(it) as u64 => mk(al >> bl, ah >> bl, m),
        IOp::Shl if b.lo == b.hi && b.lo < 64 => {
            let s = b.lo as u32;
            if ah.leading_zeros() as u32 >= s + 64 {
                mk(al << s, ah << s, m)
            } else {
                None
            }
        }
        IOp::Div if b.lo > 0 => mk(al / bh, ah / bl, m),
        IOp::Rem if b.lo > 0 => mk(0, ah.min(bh - 1), m),
        _ => None,
    }
}

/// Is `x c y` true for every x in a, y in b (Some(true)), false for every one (Some(false))?
/// Signed compares only of natural-number intervals (below 2^63).
fn decide(c: Cond, signed: bool, a: R, b: R) -> Option<bool> {
    if signed && !matches!(c, Cond::Eq | Cond::Ne) && (a.hi > i64::MAX as u64 || b.hi > i64::MAX as u64) {
        return None;
    }
    match c {
        Cond::Lt => {
            if a.hi < b.lo {
                Some(true)
            } else if a.lo >= b.hi {
                Some(false)
            } else {
                None
            }
        }
        Cond::Le => {
            if a.hi <= b.lo {
                Some(true)
            } else if a.lo > b.hi {
                Some(false)
            } else {
                None
            }
        }
        Cond::Gt => decide(Cond::Lt, signed, b, a),
        Cond::Ge => decide(Cond::Le, signed, b, a),
        Cond::Eq => {
            if a.lo == a.hi && b.lo == b.hi && a.lo == b.lo {
                Some(true)
            } else if a.hi < b.lo || b.hi < a.lo {
                Some(false)
            } else {
                None
            }
        }
        Cond::Ne => decide(Cond::Eq, signed, a, b).map(|x| !x),
    }
}

fn negate(c: Cond) -> Cond {
    match c {
        Cond::Eq => Cond::Ne,
        Cond::Ne => Cond::Eq,
        Cond::Lt => Cond::Ge,
        Cond::Le => Cond::Gt,
        Cond::Gt => Cond::Le,
        Cond::Ge => Cond::Lt,
    }
}

/// `c` with its operands exchanged.
fn swap(c: Cond) -> Cond {
    match c {
        Cond::Lt => Cond::Gt,
        Cond::Le => Cond::Ge,
        Cond::Gt => Cond::Lt,
        Cond::Ge => Cond::Le,
        Cond::Eq | Cond::Ne => c,
    }
}

/// The values x may take given `x c k` holds (an interval of the u64 view; None: no single
/// interval). Signed facts give one only for k >= 0 bounds that exclude negative x.
fn bound(c: Cond, signed: bool, k: u64) -> Option<R> {
    if signed {
        let k = k as i64;
        return match c {
            Cond::Ge if k >= 0 => Some(R { lo: k as u64, hi: i64::MAX as u64 }),
            Cond::Gt if k >= -1 => Some(R { lo: (k + 1) as u64, hi: i64::MAX as u64 }),
            Cond::Eq => Some(konst(k)),
            _ => None,
        };
    }
    match c {
        Cond::Lt if k > 0 => Some(R { lo: 0, hi: k - 1 }),
        Cond::Le => Some(R { lo: 0, hi: k }),
        Cond::Gt if k < u64::MAX => Some(R { lo: k + 1, hi: u64::MAX }),
        Cond::Ge => Some(R { lo: k, hi: u64::MAX }),
        Cond::Eq => Some(konst(k as i64)),
        _ => None,
    }
}

/// signed `x c k` narrowed further by what is known of x: with x known non-negative a signed
/// upper bound is an unsigned one
fn bound_with(c: Cond, signed: bool, k: i64, have: Option<R>) -> Option<R> {
    if signed {
        if let Some(h) = have {
            if h.hi <= i64::MAX as u64 && k >= 0 {
                return bound(c, false, k as u64);
            }
        }
    }
    bound(c, signed, k as u64)
}

/// Facts that hold on the edge where `c != 0` is `taken`.
fn refine(st: &mut State, c: u32, taken: bool, opts: RangeOpts) {
    let rangemath = opts.math;
    let Some(&(_, cond, signed, x, y)) = st.cmp.iter().find(|f| f.0 == c) else { return };
    let cond = if taken { cond } else { negate(cond) };
    push_capped(&mut st.rel, (cond, signed, x, y));
    if rangemath && cond == Cond::Ne && y == Opnd::K(0) {
        // Even signed nonzero values have a contiguous interval in the
        // unsigned register view.
        st.narrow(x, R { lo: 1, hi: u64::MAX });
    }
    if rangemath && cond == Cond::Eq {
        let value = match y {
            Opnd::K(k) => Some(k as u64),
            Opnd::V(v) => st.constant(v),
        };
        if let Some(r) = value {
            if let Some(Fact::Rem(_, a, m)) = st.facts.iter().copied().find(|f|
                matches!(f, Fact::Rem(d, _, m) if *d == x && r < *m)) {
                push_capped(&mut st.facts, Fact::Congruent(a, Congruence::new(m, r)));
            }
        }
    }
    match y {
        Opnd::K(k) => {
            if let Some(b) = bound_with(cond, signed, k, st.get(x)) {
                narrow_lin(st, x, b);
            } else if let Some(r) = st.get(x).filter(|r| opts.order && cond == Cond::Ne && r.lo < r.hi) {
                // the interval loses an end it cannot take
                if r.lo == k as u64 {
                    narrow_lin(st, x, R { lo: r.lo + 1, hi: r.hi });
                } else if r.hi == k as u64 {
                    narrow_lin(st, x, R { lo: r.lo, hi: r.hi - 1 });
                }
            }
        }
        Opnd::V(yv) => {
            if rangemath && !signed {
                if matches!(cond, Cond::Ge | Cond::Gt) {
                    let swapped = if cond == Cond::Ge { Cond::Le } else { Cond::Lt };
                    push_capped(&mut st.rel, (swapped, false, yv, Opnd::V(x)));
                }
                if let Some((lo, hi)) = ordered_pair(cond, x, yv) {
                    refine_sum(st, lo, hi);
                }
            }
            // x < y: x below y's top, y above x's bottom (unsigned, or both natural)
            let (mut ax, mut ay) = (st.get(x), st.get(yv));
            if opts.order && !signed && matches!(cond, Cond::Lt | Cond::Gt) {
                // a strict order alone keeps one side off the top and the other off zero
                ax = ax.or(Some(R { lo: 0, hi: u64::MAX }));
                ay = ay.or(Some(R { lo: 0, hi: u64::MAX }));
            }
            let nat = |r: Option<R>| r.map_or(false, |r| r.hi <= i64::MAX as u64);
            if !signed || (nat(ax) && nat(ay)) {
                if let Some(ry) = ay {
                    let hx = match cond {
                        Cond::Lt => ry.hi.checked_sub(1),
                        Cond::Le | Cond::Eq => Some(ry.hi),
                        _ => None,
                    };
                    if let Some(h) = hx {
                        narrow_lin(st, x, R { lo: 0, hi: h });
                    }
                    let lx = match cond {
                        Cond::Gt if opts.order => ry.lo.checked_add(1),
                        Cond::Ge if opts.order && ry.lo > 0 => Some(ry.lo),
                        _ => None,
                    };
                    if let Some(l) = lx {
                        narrow_lin(st, x, R { lo: l, hi: u64::MAX });
                    }
                }
                if let Some(rx) = ax {
                    let ly = match cond {
                        Cond::Lt => rx.lo.checked_add(1),
                        Cond::Le | Cond::Eq => Some(rx.lo),
                        _ => None,
                    };
                    if let Some(l) = ly {
                        narrow_lin(st, yv, R { lo: l, hi: u64::MAX });
                    }
                    let hy = match cond {
                        Cond::Gt if opts.order => rx.hi.checked_sub(1),
                        Cond::Ge if opts.order && rx.hi < u64::MAX => Some(rx.hi),
                        _ => None,
                    };
                    if let Some(h) = hy {
                        narrow_lin(st, yv, R { lo: 0, hi: h });
                    }
                }
            }
        }
    }
}

impl State {
    fn assume(&mut self, p: &RirPredicate, reg: &impl Fn(u32) -> Option<u32>) -> Option<()> {
        match *p {
            RirPredicate::Interval { vreg, lo, hi } if lo <= hi => {
                let r = R { lo: lo.try_into().ok()?, hi: hi.try_into().ok()? };
                self.narrow(reg(vreg)?, r);
            }
            RirPredicate::DiffLe { a, b, c } => {
                let (x, y) = (reg(a)?, reg(b)?);
                if c <= 0 {
                    let cond = if c == 0 { Cond::Le } else { Cond::Lt };
                    push_capped(&mut self.rel, (cond, false, x, Opnd::V(y)));
                }
                if !matches!(c, -1 | 0) { push_capped(&mut self.facts, Fact::Diff(x, y, c)); }
            }
            RirPredicate::NonZero { vreg } => {
                let x = reg(vreg)?;
                let mut g = RangeState::default();
                g.declare(VarId(x), Interval::of_int(64, false));
                g.assume_nonzero(VarId(x));
                let iv = g.interval(VarId(x));
                self.narrow(x, R { lo: iv.lo as u64, hi: iv.hi as u64 });
            }
            RirPredicate::Congruence { vreg, modulus, rem } if rem < modulus => {
                let c = Congruence::new(modulus, rem);
                push_capped(&mut self.facts, Fact::Congruent(reg(vreg)?, c));
            }
            RirPredicate::ProdLe { a, b, limit } => {
                push_capped(&mut self.facts, Fact::ProductLe(reg(a)?, reg(b)?, reg(limit)?));
            }
            RirPredicate::OnDiscriminant { tag_vreg, tag_val, ref inner }
                if self.constant(reg(tag_vreg)?) == Some(tag_val) => self.assume(inner, reg)?,
            _ => return None,
        }
        Some(())
    }

    fn constant(&self, x: u32) -> Option<u64> {
        self.get(x).filter(|r| r.lo == r.hi).map(|r| r.lo)
    }

    fn residue(&self, x: u32, k: u64) -> Option<u64> {
        self.facts.iter().find_map(|f| match *f {
            Fact::Congruent(a, c) if a == x && c.implies(k, c.rem) => Some(c.rem % k),
            Fact::Scale(d, _, m, c) if d == x && k.is_power_of_two() && m % k == 0 => Some(c % k),
            _ => None,
        })
    }

    /// Gather provenance only for full-width unsigned operations. The
    /// solver may use their mathematical values to prove they cannot wrap.
    fn arithmetic_fact(&self, i: &Inst) -> Option<Fact> {
        use Fact::*;
        let (op, d, x, k) = match *i {
            Inst::IBinI(op, U64, VReg(d), VReg(x), k) => (op, d, x, k as u64),
            Inst::IBin(op, U64, VReg(d), VReg(x), VReg(y)) if d != x && d != y => {
                if op == IOp::MulHi { return Some(High(d, x, y)); }
                if !matches!(op, IOp::Div | IOp::Shr | IOp::Mul | IOp::Shl | IOp::Add | IOp::Or | IOp::And | IOp::Rem) { return None; }
                if let Some(k) = self.constant(y) {
                    (op, d, x, k)
                } else if op == IOp::Mul {
                    return Some(Product(d, x, y));
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        if op == IOp::And && k != 0 && k & 1 == 0 {
            return Some(Congruent(d, Congruence::new(1 << k.trailing_zeros(), 0)));
        }
        if d == x && !matches!(op, IOp::Add | IOp::Or) { return None; }
        match op {
            IOp::Div if k > 1 => Some(Quotient(d, x, k)),
            IOp::Shr if (1..64).contains(&k) => Some(Quotient(d, x, 1 << k)),
            IOp::Mul if k > 1 => Some(Scale(d, x, k, 0)),
            IOp::Shl if (1..64).contains(&k) => Some(Scale(d, x, 1 << k, 0)),
            IOp::Add | IOp::Or => self.facts.iter().find_map(|f| match *f {
                Scale(base, a, scale, 0) if base == x && a != d && k < scale &&
                    (op == IOp::Add || scale.is_power_of_two()) => Some(Scale(d, a, scale, k)),
                _ => None,
            }),
            IOp::And if k.wrapping_add(1).is_power_of_two() => Some(Rem(d, x, k + 1)),
            IOp::Rem if k != 0 => Some(Rem(d, x, k)),
            _ => None,
        }
    }
}

/// On the edge `addend <= sum`, a wrapped unsigned sum would be strictly
/// smaller than its addend. At a narrow width, the other *register* must
/// also fit: (1u8 + 256) as u8 >= 1 says nothing about 256 <= 1.
fn refine_sum(st: &mut State, lo: u32, hi: u32) {
    if st.sums.is_empty() { return; }
    let lows = same_as(st, lo);
    let highs = same_as(st, hi);
    for sum in &mut st.sums {
        if sum.exact || !highs.contains(&sum.result) { continue; }
        let Some(other) = sum.other_addend(&lows) else { continue };
        if sum.bits < 64 && !lows.contains(&other) &&
            !st.rng.get(other).is_some_and(|r| r.hi < (1u64 << sum.bits)) { continue; }
        sum.exact = true;
        push_capped(&mut st.rel, (Cond::Le, false, sum.lhs, Opnd::V(sum.result)));
        push_capped(&mut st.rel, (Cond::Le, false, sum.rhs, Opnd::V(sum.result)));
    }
}

/// x narrowed to b, and through `x = y + k` (no wrap over the interval) y too; through
/// `d = x + k` the sums of x (and their copies) too, a few links deep.
fn narrow_lin(st: &mut State, x: u32, b: R) {
    st.narrow(x, b);
    if st.lin.is_empty() { return; }
    let Some(r) = st.get(x) else { return };
    let mut has_sum = false;
    for i in 0..st.lin.len() {
        let (d, y, k, bits) = st.lin[i];
        has_sum |= y == x && d != x;
        if d != x { continue; }
        // y = x - k over [r.lo, r.hi], within y's type's natural range
        let lo = r.lo as i128 - k as i128;
        let hi = r.hi as i128 - k as i128;
        let max = if bits >= 64 { u64::MAX as i128 } else { (1i128 << bits) - 1 };
        if lo >= 0 && hi <= max {
            st.narrow(y, R { lo: lo as u64, hi: hi as u64 });
        }
    }
    if !has_sum { return; }
    // (x, and each sum once)
    let mut work: Stack<(u32, u8), { MAX_FACTS + 1 }> = Stack::new((0, 0));
    let mut seen: Stack<u32, { MAX_FACTS + 1 }> = Stack::new(0);
    work.push((x, 0));
    seen.push(x);
    while let Some((s0, depth)) = work.pop() {
        if depth >= 3 {
            continue;
        }
        let Some(r) = st.get(s0) else { continue };
        for i in 0..st.lin.len() {
            let (d, src, k, bits) = st.lin[i];
            if src != s0 || d == s0 { continue; }
            // d = s0 + k exactly when the sum stays within d's type over s0's interval
            let lo = r.lo as i128 + k as i128;
            let hi = r.hi as i128 + k as i128;
            let max = if bits >= 64 { u64::MAX as i128 } else { (1i128 << bits) - 1 };
            if lo >= 0 && hi <= max && !seen.contains(&d) {
                st.narrow(d, R { lo: lo as u64, hi: hi as u64 });
                seen.push(d);
                work.push((d, depth + 1));
            }
        }
    }
}

/// The interval of a select's arm: what is known of it, and what the select's compare says of it
/// when it is taken (`x < 256 ? x : 255` is at most 255 for any x).
fn arm_range(st: &State, c: VReg, taken: bool, arm: VReg) -> Option<R> {
    let have = st.get(arm.0);
    let Some(&(_, cond, signed, x, y)) = st.cmp.iter().find(|f| f.0 == c.0) else { return have };
    let cond = if taken { cond } else { negate(cond) };
    let (cond, other) = if x == arm.0 {
        (cond, y)
    } else if y == Opnd::V(arm.0) {
        (swap(cond), Opnd::V(x))
    } else {
        return have;
    };
    let b = match other {
        Opnd::K(k) => bound_with(cond, signed, k, have),
        // (signed: only where both are natural numbers)
        Opnd::V(v) => st.get(v).filter(|r| !signed || (r.hi <= i64::MAX as u64 && have.is_some_and(|h| h.hi <= i64::MAX as u64))).and_then(|r| match cond {
            Cond::Lt => r.hi.checked_sub(1).map(|hi| R { lo: 0, hi }),
            Cond::Le => Some(R { lo: 0, hi: r.hi }),
            Cond::Gt => r.lo.checked_add(1).map(|lo| R { lo, hi: u64::MAX }),
            Cond::Ge => Some(R { lo: r.lo, hi: u64::MAX }),
            Cond::Eq => Some(r),
            Cond::Ne => None,
        }),
    };
    match (have, b) {
        // (an empty intersection: the arm is never taken, nothing is concluded)
        (Some(h), Some(b)) if h.lo.max(b.lo) <= h.hi.min(b.hi) => Some(R { lo: h.lo.max(b.lo), hi: h.hi.min(b.hi) }),
        (None, b) => b,
        _ => have,
    }
}

/// The interval of a definition's result, from the state before it.
fn def_range(st: &State, i: &Inst, opts: RangeOpts) -> Option<R> {
    let g = |v: VReg| st.get(v.0);
    match i {
        Inst::Iconst(_, k) => Some(konst(*k)),
        Inst::Mov(_, s) => g(*s),
        // a remainder is below its divisor whatever the dividend
        Inst::IBin(IOp::Rem, it, _, a, b) if opts.order && !it.signed && g(*a).is_none() => g(*b).filter(|r| r.lo > 0).map(|r| R { lo: 0, hi: r.hi - 1 }),
        Inst::IBin(op, it, _, a, b) => arith(*op, *it, g(*a)?, g(*b)?).or_else(|| match op {
            IOp::And => {
                let m = nat_max(*it);
                [g(*a), g(*b)].iter().flatten().filter(|r| r.hi <= m).map(|r| R { lo: 0, hi: r.hi }).min_by_key(|r| r.hi)
            }
            _ => None,
        }),
        Inst::IBinI(op, it, _, a, k) => {
            let kr = if *k >= 0 { Some(konst(*k)) } else { None };
            match (op, g(*a), kr) {
                (IOp::Add, Some(ra), None) => arith(IOp::Sub, *it, ra, konst(k.wrapping_neg())),
                (IOp::Sub, Some(ra), None) => arith(IOp::Add, *it, ra, konst(k.wrapping_neg())),
                (_, Some(ra), Some(kr)) => arith(*op, *it, ra, kr),
                (IOp::And, None, Some(kr)) if kr.hi <= nat_max(*it) => Some(R { lo: 0, hi: kr.hi }),
                (IOp::Rem, None, Some(kr)) if !it.signed && kr.lo > 0 => Some(R { lo: 0, hi: kr.lo - 1 }),
                (IOp::Shr, None, Some(kr)) if !it.signed && kr.lo > 0 && kr.lo < bits(*it) as u64 => Some(R { lo: 0, hi: nat_max(*it) >> kr.lo }),
                _ => None,
            }
        }
        Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::VAny(..) => Some(R { lo: 0, hi: 1 }),
        Inst::Load(Mem::Int(n, false), ..) | Inst::LoadX(Mem::Int(n, false), ..) | Inst::AtomicLoad(Mem::Int(n, false), ..) if *n < 8 => Some(R { lo: 0, hi: (1u64 << (8 * *n as u32)) - 1 }),
        Inst::Conv(Conv::IntToInt(it), _, s) => {
            let b = bits(*it);
            if b >= 64 {
                // the canonical 64-bit value is unchanged
                g(*s)
            } else {
                let m = nat_max(*it);
                match g(*s) {
                    Some(r) if r.hi <= m => Some(r),
                    _ if !it.signed => Some(R { lo: 0, hi: m }),
                    _ => None,
                }
            }
        }
        Inst::Sel(_, c, a, b) if opts.order => {
            let (ra, rb) = (arm_range(st, *c, true, *a)?, arm_range(st, *c, false, *b)?);
            Some(R { lo: ra.lo.min(rb.lo), hi: ra.hi.max(rb.hi) })
        }
        Inst::IBit(BitOp::Popcnt | BitOp::Clz | BitOp::Ctz, ..) if opts.order => Some(R { lo: 0, hi: 64 }),
        Inst::Conv(Conv::FToInt(_, it), ..) if opts.order && !it.signed && it.bits < 64 => Some(R { lo: 0, hi: nat_max(*it) }),
        Inst::Sel(_, _, a, b) => {
            let (ra, rb) = (g(*a)?, g(*b)?);
            Some(R { lo: ra.lo.min(rb.lo), hi: ra.hi.max(rb.hi) })
        }
        _ => None,
    }
}

/// The registers a relation search reaches, nearly always a few.
struct Related {
    few: [u32; 16],
    n: usize,
    /// all of them, once they are more than `few` holds
    many: Vec<u32>,
}

const _: () = assert!(std::mem::size_of::<Related>() <= 96);

impl Related {
    fn new(first: u32) -> Self {
        let mut few = [0; 16];
        few[0] = first;
        Self { few, n: 1, many: Vec::new() }
    }

    fn push(&mut self, v: u32) {
        if self.n < self.few.len() {
            self.few[self.n] = v;
            self.n += 1;
            return;
        }
        if self.many.is_empty() { self.many.extend_from_slice(&self.few); }
        self.many.push(v);
    }
}

impl std::ops::Deref for Related {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        if self.many.is_empty() { &self.few[..self.n] } else { &self.many }
    }
}

/// The vregs holding the same value as `v` right now (copies of it, copies of those, ...).
fn same_as(st: &State, v: u32) -> Related {
    let mut out = Related::new(v);
    let mut k = 0;
    while k < out.len() && out.len() < 16 {
        let w = out[k];
        k += 1;
        for &(d, s, off, b) in &st.lin {
            if off != 0 || b < 64 {
                continue;
            }
            let o = if d == w { s } else if s == w { d } else { continue };
            if !out.contains(&o) {
                out.push(o);
            }
        }
    }
    out
}

/// `d` and the values it is known to be at most (through chains of selects of minima)
fn above(st: &State, signed: bool, d: u32) -> Related {
    let mut out = Related::new(d);
    let mut k = 0;
    while k < out.len() && out.len() < 12 {
        let w = out[k];
        k += 1;
        for &(ls, ld, lx) in &st.le {
            if ls == signed && ld == w && !out.contains(&lx) {
                out.push(lx);
            }
        }
    }
    out
}

/// the comparison that holds exactly when `c` does not, for the orders only (`x < y` against
/// `x >= y`): decide_rel reads a derived `x < y` as the negation of `y <= x` and so on
fn flip(c: Cond) -> Option<Cond> {
    // c false <=> (c's negation) true, and the negation of Lt is Ge, of Le is Gt: the derivations
    // above only prove Lt / Le, so a Ge / Gt query is false exactly when Lt / Le is implied
    match c {
        Cond::Ge => Some(Cond::Lt),
        Cond::Gt => Some(Cond::Le),
        _ => None,
    }
}

fn basic_relation(st: &State, c: Cond, signed: bool, x: u32, y: Opnd) -> Option<bool> {
    if st.rel.is_empty() {
        let Opnd::V(y) = y else { return None };
        return offset_order(st, c, signed, x, y);
    }
    let xs = same_as(st, x);
    let ys = if let Opnd::V(v) = y { Some(same_as(st, v)) } else { None };
    for &(rc, rs, rx, ry) in &st.rel {
        if rs == signed && xs.contains(&rx) && (ry == y ||
            matches!(ry, Opnd::V(v) if ys.as_ref().is_some_and(|ys| ys.contains(&v)))) {
            if rc == c {
                return Some(true);
            }
            if rc == negate(c) {
                return Some(false);
            }
        }
    }
    let (Opnd::V(yv), Some(ys)) = (y, ys) else { return None };
    // x < d (or <=) and d <= y: d = min(y, ..) after `n = a.len().min(b.len())` and `i < n`
    {
        let implied = |c: Cond| -> bool {
            if !matches!(c, Cond::Lt | Cond::Le) {
                return false;
            }
            st.rel.iter().any(|&(rc, rs, rx, ry)| {
                rs == signed
                    && xs.contains(&rx)
                    && (rc == Cond::Lt || (rc == Cond::Le && c == Cond::Le))
                    && matches!(ry, Opnd::V(d) if above(st, signed, d).iter().any(|u| ys.contains(u)))
            })
        };
        if implied(c) {
            return Some(true);
        }
        if let Some(nc) = flip(c) {
            if implied(nc) {
                return Some(false);
            }
        }
    }
    // an offset on either side of a known order: x = s + k (k <= 0, no wrap: x <= s) with
    // s < y / s <= y, or y = t + k (k >= 0, no wrap: y >= t) with x < t / x <= t -- `out[i - 1]`
    // in a loop that tested `i < out.len()` (i >= 1)
    {
        let order = |a: &[u32], bs: &[u32], strict: bool| -> Option<bool> {
            // x <= (or <) an a-value, a b-value <= y: an order of a-value and b-value decides x vs y
            for &(rc, rs, rx, ry) in &st.rel {
                if rs != signed || !a.contains(&rx) || !matches!(ry, Opnd::V(v) if bs.contains(&v)) {
                    continue;
                }
                let held = match rc {
                    Cond::Lt => Some(Cond::Lt),
                    Cond::Le => Some(if strict { Cond::Lt } else { Cond::Le }),
                    _ => None,
                };
                match (held, c) {
                    (Some(_), Cond::Le) | (Some(Cond::Lt), Cond::Lt) => return Some(true),
                    (Some(_), Cond::Gt) | (Some(Cond::Lt), Cond::Ge) => return Some(false),
                    _ => {}
                }
            }
            None
        };
        let no_wrap_down = |s0: u32, k: i64| -> bool {
            st.get(s0).is_some_and(|r| r.lo as i128 + k as i128 >= 0 && (!signed || r.hi <= i64::MAX as u64))
        };
        for &(d, s0, k, _) in &st.lin {
            if k <= 0 && xs.contains(&d) && no_wrap_down(s0, k) {
                if let Some(v) = order(&same_as(st, s0), &ys, k < 0) {
                    return Some(v);
                }
            }
        }
        for &(d, t0, k, b) in &st.lin {
            if k < 0 || !ys.contains(&d) {
                continue;
            }
            let max = if b >= 64 { u64::MAX as i128 } else { (1i128 << b) - 1 };
            let fits = st.get(t0).is_some_and(|r| r.hi as i128 + k as i128 <= max && (!signed || r.hi as i128 + k as i128 <= i64::MAX as i128));
            if fits {
                let ts = same_as(st, t0);
                if let Some(v) = order(&xs, &ts, k > 0) {
                    return Some(v);
                }
            }
        }
    }
    offset_order(st, c, signed, x, yv)
}

// y = x + k or x = y + k, the sum not wrapping over x's (y's) interval
fn offset_order(st: &State, c: Cond, signed: bool, x: u32, yv: u32) -> Option<bool> {
    for &(d, s, k, b) in &st.lin {
        let (lhs_is_x, base) = if d == yv && s == x {
            (true, x)
        } else if d == x && s == yv {
            (false, yv)
        } else {
            continue;
        };
        let Some(r) = st.get(base) else { continue };
        let max = if b >= 64 { u64::MAX as i128 } else { (1i128 << b) - 1 };
        if r.lo as i128 + (k as i128) < 0 || r.hi as i128 + (k as i128) > max {
            continue;
        }
        if signed && (r.hi > i64::MAX as u64 || r.hi as i128 + k as i128 > i64::MAX as i128) {
            continue;
        }
        // compare x with x + k (lhs_is_x: y = x + k) or x + k with x
        let diff = if lhs_is_x { i128::from(k) } else { -i128::from(k) }; // y - x
        let t = match c {
            Cond::Lt => diff > 0,
            Cond::Le => diff >= 0,
            Cond::Gt => diff < 0,
            Cond::Ge => diff <= 0,
            Cond::Eq => diff == 0,
            Cond::Ne => diff != 0,
        };
        let f = match c {
            Cond::Lt => diff <= 0,
            Cond::Le => diff < 0,
            Cond::Gt => diff >= 0,
            Cond::Ge => diff > 0,
            Cond::Eq => diff != 0,
            Cond::Ne => diff == 0,
        };
        if t {
            return Some(true);
        }
        if f {
            return Some(false);
        }
    }
    None
}

/// The ordered pair (smaller, larger) of a true comparison.
fn ordered_pair(c: Cond, x: u32, y: u32) -> Option<(u32, u32)> {
    match c {
        Cond::Lt | Cond::Le => Some((x, y)),
        Cond::Gt | Cond::Ge => Some((y, x)),
        _ => None,
    }
}

/// Establish a <= b without using another sum/difference proof. In
/// particular, the select for min(remaining, offset) establishes a bound
/// even if neither operand has a useful numerical interval.
fn proves_le(st: &State, a: u32, b: u32, opts: RangeOpts) -> bool {
    if a == b || st.get(a).zip(st.get(b)).is_some_and(|(x, y)| x.hi <= y.lo) { return true; }
    if st.le.is_empty() && st.lin.is_empty() && st.rel.is_empty() { return false; }
    let left = same_as(st, a);
    let right = same_as(st, b);
    if left.iter().any(|x| right.contains(x) ||
        (!st.le.is_empty() && above(st, false, *x).iter().any(|v| right.contains(v)))) {
        return true;
    }
    // A direct order, or two orders joined by one intermediate (possibly copied).
    let mut after_a: Stack<u32, MAX_FACTS> = Stack::new(0);
    let mut before_b: Stack<u32, MAX_FACTS> = Stack::new(0);
    for &(cc, signed, x, rhs) in &st.rel {
        let Opnd::V(y) = rhs else { continue };
        let Some((lo, hi)) = ordered_pair(cc, x, y) else { continue };
        if signed { continue; }
        if left.contains(&lo) {
            if right.contains(&hi) { return true; }
            after_a.push(hi);
        }
        if right.contains(&hi) { before_b.push(lo); }
    }
    if !before_b.is_empty() && after_a.iter().any(|&v|
        same_as(st, v).iter().any(|x| before_b.contains(x))) { return true; }
    basic_relation(st, Cond::Le, false, a, Opnd::V(b)) == Some(true) || (opts.order && order_le(st, a, b, 0))
}

/// Project the live RIR facts into the shared sparse domain only for an
/// unresolved order with useful premises. In particular we never clone a
/// difference graph per CFG edge or maintain a second copy of the intervals.
fn domain_order(st: &State, x: u32, y: u32, bound: i128) -> Option<()> {
    use Fact::*;
    let scale = st.facts.iter().find_map(|f| match *f {
        Scale(d, a, k, c) if d == x &&
            st.facts.iter().any(|f| matches!(*f, Quotient(_, _, m) if m == k)) => Some((a, k, c)),
        _ => None,
    });
    let sum = st.sums.iter().find(|s| s.result == x && s.bits == 64 &&
        st.facts.iter().any(|f| matches!(*f, Product(d, ..) if d == s.lhs || d == s.rhs)));
    if scale.is_none() && sum.is_none() && !st.facts.iter().any(|f| matches!(f, Diff(..))) &&
        !(st.rel.len() >= 2 && st.rel.iter().any(|&(c, s, a, b)| !s && a == x &&
            matches!(c, Cond::Lt | Cond::Le) && matches!(b, Opnd::V(_))) &&
            st.rel.iter().any(|&(_, s, a, b)| !s && (a == y || b == Opnd::V(y)))) {
        return None;
    }

    // The first three IDs are mathematical expressions. They deliberately
    // have no machine-width upper bound: a wrapped index must not prove
    // its own safety. All registers have their unsigned RIR interpretation.
    let (index, row, tmp) = (VarId(0), VarId(1), VarId(2));
    let var = |v: u32| v.checked_add(3).map(VarId);
    let mut g = RangeState::default();
    for &(c, signed, a, rhs) in &st.rel {
        let Opnd::V(b) = rhs else { continue };
        if signed { continue; }
        if let Some((lo, hi)) = ordered_pair(c, a, b) {
            g.add_diff(var(lo)?, var(hi)?, if matches!(c, Cond::Lt | Cond::Gt) { -1 } else { 0 });
        } else if c == Cond::Eq {
            g.add_diff(var(a)?, var(b)?, 0);
            g.add_diff(var(b)?, var(a)?, 0);
        }
    }
    for &(signed, a, b) in &st.le {
        if !signed { g.add_diff(var(a)?, var(b)?, 0); }
    }
    for &(a, b, k, bits) in &st.lin {
        if bits == 64 && k >= 0 {
            // Unsigned wrap can only decrease the mathematical sum.
            g.add_diff(var(a)?, var(b)?, k as i128);
            if k == 0 { g.add_diff(var(b)?, var(a)?, 0); }
        }
    }
    for &f in &st.facts {
        if let Diff(a, b, c) = f { g.add_diff(var(a)?, var(b)?, c); }
    }
    let limit = var(y)?;
    if g.upper_diff(var(x)?, limit) <= bound { return Some(()); }
    let natural = |g: &mut RangeState, v| {
        let id = var(v)?;
        let r = st.get(v).unwrap_or(R { lo: 0, hi: u64::MAX });
        g.meet_interval(id, Interval::new(r.lo as i128, r.hi as i128));
        Some(id)
    };
    if let Some((a, k, c)) = scale {
        let a = natural(&mut g, a)?;
        g.assign_affine(index, a, k as i128, c as i128);
        for &fact in &st.facts {
            let Quotient(q, len, divisor) = fact else { continue };
            if divisor != k { continue; }
            let len = natural(&mut g, len)?;
            g.assign_div_const(tmp, len, k as i128);
            g.add_diff(var(q)?, tmp, 0);
            if g.upper_diff(index, limit) <= bound { return Some(()); }
        }
    }
    if let Some(sum) = sum {
        for &fact in &st.facts {
            let Product(d, a, n) = fact else { continue };
            let Some(b) = sum.other_addend(&[d]) else { continue };
            let (va, vn, vb) = (natural(&mut g, a)?, natural(&mut g, n)?, natural(&mut g, b)?);
            g.assign_mul(row, va, vn);
            g.assign_add(index, row, vb);
            for &fact in &st.facts {
                let (m, stride, ceiling) = match fact {
                    ProductLe(m, stride, l) => (m, stride, l),
                    // A plain wrapping m*n <= len does NOT bound the rectangle.
                    Product(p, m, stride) if p != d && st.exact_product(m, stride) => (m, stride, p),
                    _ => continue,
                };
                let (vm, vs) = (natural(&mut g, m)?, natural(&mut g, stride)?);
                g.assign_mul(tmp, vm, vs);
                g.add_diff(tmp, var(ceiling)?, 0);
                if g.upper_diff(index, limit) <= bound { return Some(()); }
            }
        }
    }
    None
}

/// Is `x <= y + need` for the registers read as natural numbers? Follows the known orders, exact
/// offsets, sums and quotients from x towards y, adding up their constants: `last - i < len` from
/// `i < half`, `half = len >> 1` and `last = len - 1`. The values reached and the edges followed
/// are bounded; a compare whose left side has no order ends at once.
fn order_le(st: &State, x: u32, y: u32, need: i128) -> bool {
    const REACH: usize = 12;
    let natural = |v: u32| st.get(v).is_some_and(|r| r.hi <= i64::MAX as u64);
    let floor = st.get(y).map_or(0, |r| r.lo) as i128;
    // (value, c): x <= value + c
    let mut reach: [(u32, i128); REACH] = [(x, 0); REACH];
    let (mut n, mut k) = (1, 0);
    while k < n {
        let (v, c) = reach[k];
        k += 1;
        let have = st.get(v);
        if (v == y && c <= need) || have.is_some_and(|r| r.hi as i128 + c - floor <= need) {
            return true;
        }
        // v <= w + by
        let mut edge = |w: u32, by: i128| {
            let c = c + by;
            if let Some(e) = reach[..n].iter_mut().find(|e| e.0 == w) {
                // (one that improves is followed again only if it still waits)
                e.1 = e.1.min(c);
            } else if n < REACH {
                reach[n] = (w, c);
                n += 1;
            }
        };
        for &(cc, signed, a, rhs) in &st.rel {
            let Opnd::V(b) = rhs else { continue };
            if (a != v && b != v) || (signed && !(natural(a) && natural(b))) { continue; }
            if let Some((lo, hi)) = ordered_pair(cc, a, b) {
                if lo == v { edge(hi, if matches!(cc, Cond::Lt | Cond::Gt) { -1 } else { 0 }); }
            } else if cc == Cond::Eq {
                edge(if a == v { b } else { a }, 0);
            }
        }
        for &(signed, a, b) in &st.le {
            if a == v && (!signed || (natural(a) && natural(b))) { edge(b, 0); }
        }
        for &(d, s, k, bits) in &st.lin {
            let k = k as i128;
            let from = if k == 0 && bits == 64 { Some(R { lo: 0, hi: 0 }) } else { st.get(s) };
            let floor_ok = k >= 0 || from.is_some_and(|r| r.lo as i128 >= -k);
            // d = s + k mod 2^bits: a wrap or a cut only lowers it
            if d == v && floor_ok { edge(s, k); }
            let top = if bits >= 64 { u64::MAX as i128 } else { (1i128 << bits) - 1 };
            if s == v && floor_ok && from.is_some_and(|r| r.hi as i128 + k <= top) { edge(d, -k); }
        }
        for f in &st.sums {
            let of = |v: u32| st.get(v).unwrap_or(R { lo: 0, hi: u64::MAX });
            if f.result == v {
                edge(f.lhs, of(f.rhs).hi as i128);
                edge(f.rhs, of(f.lhs).hi as i128);
            } else if f.exact && f.lhs == v {
                edge(f.result, -(of(f.rhs).lo as i128));
            } else if f.exact && f.rhs == v {
                edge(f.result, -(of(f.lhs).lo as i128));
            }
        }
        for f in st.diffs.iter().filter(|f| f.exact && f.result == v) {
            edge(f.lhs, -(st.get(f.rhs).map_or(0, |r| r.lo) as i128));
        }
        for f in &st.facts {
            match *f {
                Fact::Diff(a, b, k) if a == v => edge(b, k),
                Fact::Quotient(d, a, _) | Fact::Rem(d, a, _) if d == v => edge(a, 0),
                _ => {}
            }
        }
    }
    // (an order that improved after its value was looked at)
    reach[..n].iter().any(|&(v, c)| v == y && c <= need)
}

/// `x c y` by `order_le`, where one of the two orders is shown.
fn decide_order(st: &State, c: Cond, x: u32, y: u32) -> Option<bool> {
    match c {
        Cond::Lt if order_le(st, x, y, -1) => Some(true),
        Cond::Lt if order_le(st, y, x, 0) => Some(false),
        Cond::Le if order_le(st, x, y, 0) => Some(true),
        Cond::Le if order_le(st, y, x, -1) => Some(false),
        Cond::Gt | Cond::Ge => decide_order(st, negate(c), x, y).map(|t| !t),
        Cond::Eq | Cond::Ne if order_le(st, x, y, -1) || order_le(st, y, x, -1) => Some(c == Cond::Ne),
        _ => None,
    }
}

impl State {
    fn exact_product(&self, a: u32, b: u32) -> bool {
        self.get(a).zip(self.get(b)).is_some_and(|(x, y)| x.hi.checked_mul(y.hi).is_some()) ||
            self.facts.iter().any(|f| matches!(*f, Fact::High(d, x, y)
                if ((a, b) == (x, y) || (a, b) == (y, x)) && self.constant(d) == Some(0)))
    }
}

/// If start + len did not wrap and fits in limit, start <= limit - len.
/// The same premises imply len <= limit even if the subtraction was seen
/// before its no-borrow proof.
fn decide_rel(st: &State, c: Cond, signed: bool, x: u32, y: Opnd, opts: RangeOpts) -> Option<bool> {
    let rangemath = opts.math;
    if let Some(t) = basic_relation(st, c, signed, x, y) { return Some(t); }
    if let Opnd::V(y) = y {
        let natural = |v| st.get(v).is_some_and(|r| r.hi <= i64::MAX as u64);
        if opts.order && (!signed || matches!(c, Cond::Eq | Cond::Ne) || (natural(x) && natural(y))) {
            if let Some(t) = decide_order(st, c, x, y) { return Some(t); }
        }
    }
    if !rangemath || signed { return None; }
    let Opnd::V(y) = y else { return None };
    if matches!(c, Cond::Lt | Cond::Le | Cond::Ge | Cond::Gt) {
        let strict = matches!(c, Cond::Lt | Cond::Ge);
        if domain_order(st, x, y, if strict { -1 } else { 0 }).is_some() {
            return Some(matches!(c, Cond::Lt | Cond::Le));
        }
    }
    if st.sums.is_empty() || st.diffs.is_empty() { return None; }
    let (start, room, answer) = match c {
        Cond::Le | Cond::Gt => (x, y, c == Cond::Le),
        Cond::Ge | Cond::Lt => (y, x, c == Cond::Ge),
        _ => return None,
    };
    let rooms = same_as(st, room);
    let starts = same_as(st, start);
    for diff in st.diffs.iter().filter(|d| d.bits == 64 && rooms.contains(&d.result)) {
        let lengths = same_as(st, diff.rhs);
        if st.sums.iter().any(|sum| sum.exact && sum.bits == 64 &&
            sum.other_addend(&starts).is_some_and(|len| lengths.contains(&len)) &&
            proves_le(st, sum.result, diff.lhs, opts)) {
            return Some(answer);
        }
    }
    None
}

fn ranges_off(options: &relax_session::Options) -> bool {
    options.no_ranges
}

/// The canonicalizing conversion following a narrow increment copies the same typed result.
fn counter_step(insts: &[Inst], k: usize) -> Option<(VReg, IntTy, i64)> {
    match insts[k] {
        Inst::IBinI(IOp::Add, it, d, x, c) if d == x && c > 0 => Some((d, it, c)),
        Inst::Mov(d, t) | Inst::Conv(Conv::IntToInt(_), d, t) if k > 0 => {
            let Inst::IBinI(IOp::Add, it, tmp, x, c) = insts[k - 1] else { return None };
            let same_type = !matches!(insts[k], Inst::Conv(Conv::IntToInt(to), ..) if to != it);
            (tmp == t && x == d && c > 0 && same_type).then_some((d, it, c))
        }
        _ => None,
    }
}

/// The step of a counting-down variable, `v = v - k`, in place or through a temporary.
fn counter_down(insts: &[Inst], k: usize) -> Option<(VReg, IntTy, i64)> {
    let down = |i: &Inst| match *i {
        Inst::IBinI(IOp::Sub, it, d, x, c) if c > 0 => Some((d, it, x, c)),
        Inst::IBinI(IOp::Add, it, d, x, c) if c < 0 && c != i64::MIN => Some((d, it, x, -c)),
        _ => None,
    };
    if let Some((d, it, x, c)) = down(&insts[k]) {
        return (d == x).then_some((d, it, c));
    }
    let (Inst::Mov(d, t) | Inst::Conv(Conv::IntToInt(_), d, t)) = insts[k] else { return None };
    let (tmp, it, x, c) = down(insts[..k].last()?)?;
    let same_type = !matches!(insts[k], Inst::Conv(Conv::IntToInt(to), ..) if to != it);
    (tmp == t && x == d && same_type).then_some((d, it, c))
}

#[derive(Clone, Copy)]
struct RangeOpts {
    math: bool,
    int_to_float: bool,
    /// orders through several values (`order_le`)
    order: bool,
    /// counting-down loop variables, and orders kept around a loop
    down: bool,
    /// masks and 32-bit sign extensions of values already that narrow
    narrow: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IvBound { Test, NoWrap, TypeMax, Disabled }

/// The pass (see the module doc). Returns whether anything changed.
pub fn fold_ranges(options: &relax_session::Options, f: &mut Func) -> bool {
    fold_ranges_with_analysis(options, f, &mut FuncAnalysis::new())
}

/// One pass on the validated pre-opt snapshot. Never retain the ABI
/// coordinates on a Func that can subsequently be inlined or remapped.
pub fn fold_contract_ranges(options: &relax_session::Options, f: &mut Func, contracts: &ContractInputs) -> bool {
    if ranges_off(options) || f.blocks.is_empty() || relax_backend::stats::opt_off(options, "-contract")
        || (contracts.verified_preconds.is_empty() && contracts.call_contracts.is_empty()) {
        return false;
    }
    let (folded, threaded) = fold_ranges_in(options, f, &mut FuncAnalysis::new(), contracts);
    if folded || threaded { f.used_features |= IrFeature::ContractBounds.bit(); }
    folded || threaded
}

pub fn fold_ranges_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if ranges_off(options) || f.blocks.len() < 2 {
        return false;
    }
    // makepad inspect `remarks` (a build that collects them): the bounds checks before the pass,
    // to tell after it which it removed
    let checks = if relax_backend::remark::on() { bounds_checks(f, a) } else { Vec::new() };
    let (folded, threaded) = fold_ranges_in(options, f, a, &ContractInputs::default());
    for k in &checks {
        // (a decided compare is a constant now; the pass moves and removes no instruction)
        let reason = match f.blocks.insts(k.block as usize).get(k.at) {
            Some(Inst::Iconst(_, v)) if (*v != 0) == k.passes => relax_backend::remark::BceReason::Eliminated,
            Some(Inst::ICmp(..) | Inst::ICmpI(..)) => relax_backend::remark::BceReason::UnprovenRange,
            _ => continue,
        };
        relax_backend::remark::note_bce(relax_backend::remark::BceRemark { pos: k.pos, loop_pos: k.loop_pos, reason });
    }
    // the folds rewrite instructions; only jump threading changes the blocks
    a.apply(if threaded { PassMut::Cfg } else if folded { PassMut::InstsOnly } else { PassMut::Unchanged });
    folded | threaded
}

/// A bounds check: an unsigned order compare deciding a branch one of whose arms ends in a panic
/// (`Unreachable`).
struct BoundsCheck {
    block: u32,
    /// the compare's index in its block
    at: usize,
    /// the compare's value when the check passes
    passes: bool,
    pos: u64,
    /// the head of the innermost loop holding it (0: none)
    loop_pos: u64,
}

fn bounds_checks(f: &Func, a: &mut FuncAnalysis) -> Vec<BoundsCheck> {
    let cold = |x: u32| matches!(f.blocks[x as usize].term, Term::Unreachable);
    let mut v = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e || cold(t) == cold(e) {
            continue;
        }
        let Some(at) = b.insts.iter().rposition(|i| {
            let mut d = false;
            for_defs(&f.ops, i, |w| d |= w == c);
            d
        }) else { continue };
        if !matches!(b.insts[at], Inst::ICmp(Cond::Lt | Cond::Le | Cond::Gt | Cond::Ge, false, ..) | Inst::ICmpI(Cond::Lt | Cond::Le | Cond::Gt | Cond::Ge, false, ..)) {
            continue;
        }
        v.push(BoundsCheck { block: bi as u32, at, passes: !cold(t), pos: b.pos().get(at).unwrap_or(0), loop_pos: 0 });
    }
    if !v.is_empty() {
        // per block, the head of the innermost loop holding it: the larger loops first, the
        // smaller ones inside them overwrite
        let mut loops: Vec<(usize, u32, &Vec<bool>)> = a.natural_loops(f).iter().map(|(h, m)| (m.iter().filter(|&&x| x).count(), *h, m)).collect();
        loops.sort_by_key(|l| std::cmp::Reverse(l.0));
        let mut inner = vec![u32::MAX; f.blocks.len()];
        for (_, h, m) in loops {
            for (b, _) in m.iter().enumerate().filter(|x| *x.1) {
                inner[b] = h;
            }
        }
        for k in &mut v {
            if let Some(&h) = inner.get(k.block as usize).filter(|&&h| h != u32::MAX) {
                k.loop_pos = relax_backend::remark::head_pos(f, h as usize);
            }
        }
    }
    v
}

/// (instructions folded, jumps threaded)
fn fold_ranges_in(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis, contracts: &ContractInputs) -> (bool, bool) {
    let _timer = relax_backend::stats::pass_timer(relax_backend::stats::RANGES);
    let opts = RangeOpts {
        math: !relax_backend::stats::opt_off(options, "-rangemath"),
        int_to_float: !relax_backend::stats::opt_off(options, "-inttof"),
        order: !relax_backend::stats::opt_off(options, "-rangeorder"),
        down: !relax_backend::stats::opt_off(options, "-rangedown"),
        narrow: !relax_backend::stats::opt_off(options, "-rangenarrow"),
    };
    let mut guard = ScratchGuard::take();
    let RangesScratch { flow: bufs, sums, res, off, undo, run: scratch } = guard.get();
    let flow = Flow::new(f, a, bufs, opts.down);
    // the return ranges of the direct callees (`Func::call_summaries`; RELAX_OPT=-ipsummary: none)
    if !relax_backend::stats::opt_off(options, "-ipsummary") {
        sums.extend(f.aux().call_summaries.iter().copied().filter(|x| x.1.return_range().is_some()));
    }
    let sums = &sums[..];
    if !flow.any_iv || iv_off(options) {
        let (ch, may_thread) = run(f, off, None, res, &flow, sums, opts, contracts, scratch);
        return (ch, may_thread && thread_decided(f, &flow, opts, scratch));
    }
    // `off`: hypotheses found not to hold, per (header, vreg): left out of the next round
    // A speculative round only replaces instructions. Restore those edits
    // in reverse order when a back edge disproves its hypothesis.
    for round in 0..4 {
        res.clear();
        let (ch, may_thread) = run(f, off, Some(&mut *undo), res, &flow, sums, opts, contracts, scratch);
        if iv_trace() {
            eprintln!("iv: round {} hyps {} failed {}", round, res.len(), res.iter().filter(|r| !r.1).count());
        }
        if res.iter().all(|r| r.1) {
            return (ch, may_thread && thread_decided(f, &flow, opts, scratch));
        }
        for (b, k, i) in undo.drain(..).rev() {
            f.blocks.at_mut(b as usize).set(k, i);
        }
        let mut weaker = false;
        for &(key, ok, next) in res.iter() {
            if !ok {
                weaker |= next != IvBound::Disabled;
                off.insert(key, next);
            }
        }
        if res.iter().all(|r| !r.1) && !weaker {
            break;
        }
    }
    res.clear();
    off.clear();
    let (ch, may_thread) = run(f, off, None, res, &flow, sums, opts, contracts, scratch);
    (ch, may_thread && thread_decided(f, &flow, opts, scratch))
}

fn iv_trace() -> bool {
    static E: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *E.get_or_init(|| std::env::var("RELAX_IV_TRACE").is_ok())
}

fn iv_off(options: &relax_session::Options) -> bool {
    options.no_iv_ranges
}

/// The control flow is fixed during all induction retries. Only jump
/// threading, after the last pass, can change a terminator.
/// The predecessors and dominators are the cached ones (`FuncAnalysis`).
struct Flow<'a> {
    rpo: &'a [u32],
    order: &'a [u32],
    preds: &'a PredGraph,
    /// empty without a cycle
    dom: &'a [DomNode],
    /// by vreg, the last of its `FuncAux::ranged` entries (width 0: none); empty without any
    marks: &'a [(u8, R)],
    /// by vreg, its uses; empty without a sign-bit shift (`nonneg_div`)
    nuse: &'a [u32],
    /// a cycle, and a loop variable anywhere (v = v + k, or v = t after t = v + k; or counting down)
    any_iv: bool,
}

/// What a `Flow` points to.
#[derive(Default)]
struct FlowBufs {
    rpo: Vec<u32>,
    order: Vec<u32>,
    stack: Vec<(u32, bool)>,
    marks: Vec<(u8, R)>,
    nuse: Vec<u32>,
}

impl FlowBufs {
    fn keep(&mut self) -> usize {
        let Self { rpo, order, stack, marks, nuse } = self;
        keep_vec(rpo) + keep_vec(order) + keep_vec(stack) + keep_vec(marks) + keep_vec(nuse)
    }
}

impl<'a> Flow<'a> {
    fn new(f: &Func, a: &'a mut FuncAnalysis, bufs: &'a mut FlowBufs, down: bool) -> Self {
        let n = f.blocks.len();
        let FlowBufs { rpo, order, stack, marks, nuse } = bufs;
        // LIFO visits the last successor first, as required for the range
        // pass's existing predecessor and threading order.
        ready_vec(rpo, n);
        ready_vec(order, n);
        order.resize(n, u32::MAX);
        ready_vec(stack, 2 * n);
        stack.push((0, false));
        while let Some((b, done)) = stack.pop() {
            if done {
                rpo.push(b);
            } else if order[b as usize] == u32::MAX {
                order[b as usize] = 0;
                stack.push((b, true));
                stack.extend(f.blocks[b as usize].term.succs(&f.ops).map(|t| (t, false)));
            }
        }
        rpo.reverse();
        for (i, &b) in rpo.iter().enumerate() {
            order[b as usize] = i as u32;
        }

        let cycle = f.blocks.iter().enumerate().any(|(b, blk)| order[b] != u32::MAX && blk.term.succs(&f.ops).any(|s| order[b] >= order[s as usize]));
        // Only possible back edges need a dominance check.
        let (preds, dom): (&PredGraph, &[DomNode]) = if cycle {
            let (preds, dom) = a.preds_dom(f);
            (preds, &dom.nodes)
        } else {
            (a.preds(f), &[])
        };
        let ranged = &f.aux().ranged;
        marks.clear();
        if !ranged.is_empty() {
            ready_vec(marks, f.vregs.len());
            marks.resize(f.vregs.len(), (0, konst(0)));
        }
        for &(v, b, lo, hi) in ranged {
            marks[v.0 as usize] = (b, R { lo, hi });
        }
        let (mut sign, mut any_iv) = (false, false);
        'scan: for b in &f.blocks {
            for (k, i) in b.insts.iter().enumerate() {
                sign = sign || matches!(i, Inst::IBinI(IOp::Shr, I64, _, _, 63));
                any_iv = any_iv || (cycle && (counter_step(b.insts, k).is_some() || (down && counter_down(b.insts, k).is_some())));
                if sign && (any_iv || !cycle) { break 'scan; }
            }
        }
        nuse.clear();
        if sign { Self::uses(f, nuse); }
        Self { rpo, order, preds, dom, marks, nuse, any_iv }
    }

    fn uses(f: &Func, nuse: &mut Vec<u32>) {
        let nv = f.vregs.len();
        // uses per vreg (the div/rem rewrite needs its temporaries used once)
        ready_vec(nuse, nv);
        nuse.resize(nv, 0);
        for b in &f.blocks {
            for i in b.insts {
                relax_backend::regalloc::for_uses(&f.ops, i, |u| {
                    if (u.0 as usize) < nv {
                        nuse[u.0 as usize] += 1
                    }
                });
            }
            match &b.term {
                Term::Branch(c, _, _) | Term::Switch(c, _) => nuse[c.0 as usize] += 1,
                _ if let Some(vs) = f.ops.as_ret(&b.term) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
                _ => {}
            }
        }
    }
}

type Undo = Vec<(u32, usize, Inst)>;

#[derive(Clone, Copy, Default)]
struct LoopDefs {
    /// Definitions other than counter steps or copies of counters.
    other: u32,
    /// The order proof allows only moves and constant adds or subtracts.
    non_step: bool,
}

/// Orders `v <= y` that hold on entry to a loop and may hold around it: y a value the loop does not
/// define, v one it only steps by constants or copies. They matter where v (or a step or copy of
/// it) is compared with y or subtracted from it. A counting-down index stays below the length it
/// started from (`while i > 0 { i -= 1; a[i] }`), and `s[i..]` after `i < s.len()` stepped i passes.
/// Into `out`, empty before; `from` is scratch.
fn kept_orders(f: &Func, members: &[u32], defs: &EpochMap<LoopDefs>, steps: &[(u32, u32)], st: &State, from: &mut Vec<u32>, out: &mut Vec<(u32, u32)>) {
    if steps.is_empty() && st.rel.is_empty() && st.lin.is_empty() && st.rng.0.is_empty() { return; }
    let varies = |v: VReg| v.0 as usize >= f.vregs.len() || defs.contains(v.0);
    for &b in members {
        for i in f.blocks.insts(b as usize) {
            let (v, y) = match *i {
                Inst::ICmp(Cond::Lt | Cond::Le | Cond::Gt | Cond::Ge, false, _, a, b) if varies(a) != varies(b) => if varies(a) { (a, b) } else { (b, a) },
                Inst::IBin(IOp::Sub, U64, _, y, v) if varies(v) && !varies(y) => (v, y),
                _ => continue,
            };
            // the compared value and what it steps or copies from, two links back
            from.clear();
            from.push(v.0);
            let mut k = 0;
            while k < from.len() && from.len() < 6 {
                let d = from[k];
                k += 1;
                for &(_, s0) in steps.iter().filter(|x| x.0 == d) {
                    if !from.contains(&s0) { from.push(s0); }
                }
            }
            for &v in from.iter() {
                if defs.get(v).is_some_and(|d| !d.non_step) && !out.contains(&(v, y.0)) && order_le(st, v, y.0, 0) {
                    out.push((v, y.0));
                    if out.len() == 8 { return; }
                }
            }
        }
    }
}

/// A hypothesis: the loop's header, the variable, and the value it stays at most (NONE: its interval).
type HypKey = (u32, u32, u32);

const NONE: u32 = u32::MAX;

/// The states no edge holds: their storage is the next split's.
#[derive(Default)]
struct StatePool {
    free: Vec<State>,
    #[cfg(test)]
    minted: usize,
}

impl StatePool {
    /// A state without facts. A new one has no storage: a wide switch makes one per target.
    fn take(&mut self) -> State {
        self.free.pop().unwrap_or_else(|| {
            #[cfg(test)]
            { self.minted += 1; }
            State::default()
        })
    }
    fn fork(&mut self, from: &State) -> State {
        from.fork(&mut Some(self.take()))
    }
    fn give(&mut self, mut s: State) {
        s.clear();
        self.free.push(s);
    }
    fn keep(&mut self) -> usize {
        self.free.iter_mut().map(State::keep).sum::<usize>() + keep_table(&mut self.free)
    }
}

#[derive(Clone, Copy)]
struct EdgeEntry {
    from: u32,
    to: u32,
    /// in `EdgeTable::states` (NONE: no entry)
    slot: u32,
}

const _: () = assert!(std::mem::size_of::<EdgeEntry>() == 12 && !std::mem::needs_drop::<EdgeEntry>());

/// The state on each edge (from, to), filled as blocks are processed in RPO: open addressing, a
/// removal shifts the entries after it back.
#[derive(Default)]
struct EdgeTable {
    /// a power of two of them, or none
    entries: Vec<EdgeEntry>,
    len: usize,
    states: Vec<Option<State>>,
    free_slots: Vec<u32>,
}

impl EdgeTable {
    const EMPTY: EdgeEntry = EdgeEntry { from: NONE, to: NONE, slot: NONE };

    /// Empty, sized for a function of `blocks` blocks; its states go to `pool`.
    fn reset(&mut self, blocks: usize, pool: &mut StatePool) {
        self.states.drain(..).flatten().for_each(|s| pool.give(s));
        ready_vec(&mut self.states, 16);
        ready_vec(&mut self.free_slots, 16);
        let size = (2 * blocks).next_power_of_two().max(16);
        ready_vec(&mut self.entries, size);
        self.entries.resize(size, Self::EMPTY);
        self.len = 0;
    }
    /// The place of the edge's entry, or of the empty one a new entry takes.
    fn place(&self, from: u32, to: u32) -> usize {
        let mask = self.entries.len() - 1;
        let mut k = vhash(&[from, to]) & mask;
        loop {
            let e = self.entries[k];
            if e.slot == NONE || (e.from, e.to) == (from, to) { return k; }
            k = (k + 1) & mask;
        }
    }
    fn get(&self, from: u32, to: u32) -> Option<&State> {
        if self.len == 0 { return None; }
        self.states.get(self.entries[self.place(from, to)].slot as usize)?.as_ref()
    }
    /// A state the edge had goes to `pool` (a switch may name a target twice).
    fn insert(&mut self, from: u32, to: u32, st: State, pool: &mut StatePool) {
        if (self.len + 1) * 4 > self.entries.len() * 3 { self.grow(); }
        let k = self.place(from, to);
        let slot = self.entries[k].slot;
        if slot != NONE {
            if let Some(old) = self.states[slot as usize].replace(st) { pool.give(old); }
            return;
        }
        let slot = self.free_slots.pop().unwrap_or_else(|| {
            self.states.push(None);
            self.states.len() as u32 - 1
        });
        self.states[slot as usize] = Some(st);
        self.entries[k] = EdgeEntry { from, to, slot };
        self.len += 1;
    }
    #[cold]
    fn grow(&mut self) {
        let size = (self.entries.len() * 2).max(16);
        let old = std::mem::take(&mut self.entries);
        ready_vec(&mut self.entries, size);
        self.entries.resize(size, Self::EMPTY);
        for e in old.into_iter().filter(|e| e.slot != NONE) {
            let k = self.place(e.from, e.to);
            self.entries[k] = e;
        }
    }
    fn remove(&mut self, from: u32, to: u32) -> Option<State> {
        if self.len == 0 { return None; }
        let mut hole = self.place(from, to);
        let slot = self.entries[hole].slot;
        if slot == NONE { return None; }
        let mask = self.entries.len() - 1;
        let mut k = hole;
        loop {
            k = (k + 1) & mask;
            let e = self.entries[k];
            if e.slot == NONE { break; }
            // e's probe starts at or before the hole: a lookup of it would stop there
            let home = vhash(&[e.from, e.to]) & mask;
            if k.wrapping_sub(home) & mask >= k.wrapping_sub(hole) & mask {
                self.entries[hole] = e;
                hole = k;
            }
        }
        self.entries[hole] = Self::EMPTY;
        self.len -= 1;
        self.free_slots.push(slot);
        self.states[slot as usize].take()
    }
    /// The pool is filled up to MAX_POOLED_STATES from the states left here; the rest are freed.
    fn keep(&mut self, pool: &mut StatePool) -> usize {
        pool.free.truncate(MAX_POOLED_STATES);
        let room = MAX_POOLED_STATES - pool.free.len();
        self.states.drain(..).flatten().take(room).for_each(|s| pool.give(s));
        self.len = 0;
        keep_vec(&mut self.entries) + keep_vec(&mut self.states) + keep_vec(&mut self.free_slots)
    }
}

/// The bound each hypothesis is tried with next: open addressing, without removal.
#[derive(Default)]
struct HypMap {
    /// a power of two of them, or none
    entries: Vec<Option<(HypKey, IvBound)>>,
    len: usize,
}

impl HypMap {
    fn place(&self, key: HypKey) -> usize {
        let mask = self.entries.len() - 1;
        let mut k = vhash(&[key.0, key.1, key.2]) & mask;
        while self.entries[k].is_some_and(|e| e.0 != key) {
            k = (k + 1) & mask;
        }
        k
    }
    fn get(&self, key: HypKey) -> Option<IvBound> {
        if self.len == 0 { return None; }
        self.entries[self.place(key)].map(|e| e.1)
    }
    fn insert(&mut self, key: HypKey, next: IvBound) {
        if (self.len + 1) * 4 > self.entries.len() * 3 { self.grow(); }
        let k = self.place(key);
        self.len += usize::from(self.entries[k].is_none());
        self.entries[k] = Some((key, next));
    }
    #[cold]
    fn grow(&mut self) {
        let size = (self.entries.len() * 2).max(16);
        let old = std::mem::take(&mut self.entries);
        ready_vec(&mut self.entries, size);
        self.entries.resize(size, None);
        for e in old.into_iter().flatten() {
            let k = self.place(e.0);
            self.entries[k] = Some(e);
        }
    }
    fn clear(&mut self) {
        if self.len != 0 { self.entries.fill(None); }
        self.len = 0;
    }
    fn keep(&mut self) -> usize {
        self.clear();
        keep_table(&mut self.entries)
    }
}

/// A hypothesis as `run` checks it: its interval, its fallback, and the loop's back edges
/// (a range of `RunScratch::hyp_backs`).
type Hyp = (HypKey, R, IvBound, (usize, usize));

/// The buffers of `run` and `thread_decided`.
#[derive(Default)]
struct RunScratch {
    pool: StatePool,
    edges: EdgeTable,
    /// the vregs the traversal has met
    seen: EpochMap<()>,
    /// the blocks of the loop at hand
    in_loop: EpochMap<()>,
    // Per loop: the loop variables, v -> (type, largest step), those counting down, how often the
    // loop defines a value, its copies of loop variables, and the bound its own tests give one.
    ivk: EpochMap<(IntTy, i64)>,
    ivdown: EpochMap<(IntTy, i64)>,
    loop_defs: EpochMap<LoopDefs>,
    derived: EpochMap<u32>,
    test_hi: EpochMap<u64>,
    hyps: Vec<Hyp>,
    hyp_backs: Vec<u32>,
    members: Vec<u32>,
    back: Vec<u32>,
    work: Vec<u32>,
    ups: Vec<u32>,
    downs: Vec<u32>,
    copies: Vec<(u32, u32)>,
    steps: Vec<(u32, u32)>,
    copied_iv: Vec<u32>,
    add: Vec<(u32, R, IvBound)>,
    tops: Vec<(u32, u32)>,
    from: Vec<u32>,
    bounded: Vec<u32>,
    cands: Vec<(u32, (IntTy, i64))>,
    /// `step`'s
    copied: Vec<Rel>,
    /// `thread_decided`'s: (predecessor, block, the successor it decides)
    plan: Vec<(u32, u32, u32)>,
}

impl RunScratch {
    fn ready(&mut self) {
        let Self {
            pool, edges: _, seen: _, in_loop: _, ivk: _, ivdown: _, loop_defs: _, derived: _, test_hi: _,
            hyps, hyp_backs, members, back, work, ups, downs, copies, steps, copied_iv, add, tops, from, bounded, cands, copied, plan,
        } = self;
        // (its states stay)
        if pool.free.is_empty() { ready_vec(&mut pool.free, MAX_POOLED_STATES); }
        for v in [hyp_backs, members, back, work, ups, downs, copied_iv, from, bounded] { ready_vec(v, 16); }
        for v in [copies, steps, tops] { ready_vec(v, 16); }
        ready_vec(hyps, 16);
        ready_vec(add, 16);
        ready_vec(cands, 16);
        ready_vec(copied, MAX_FACTS);
        ready_vec(plan, 16);
    }
    fn keep(&mut self) -> usize {
        let Self {
            pool, edges, seen, in_loop, ivk, ivdown, loop_defs, derived, test_hi,
            hyps, hyp_backs, members, back, work, ups, downs, copies, steps, copied_iv, add, tops, from, bounded, cands, copied, plan,
        } = self;
        // (before `pool.keep`: it gives the pool states)
        let edges = edges.keep(pool);
        let lists: usize = [hyp_backs, members, back, work, ups, downs, copied_iv, from, bounded].into_iter().map(keep_vec).sum();
        let pairs: usize = [copies, steps, tops].into_iter().map(keep_vec).sum();
        edges + pool.keep() + lists + pairs
            + seen.keep() + in_loop.keep() + ivk.keep() + ivdown.keep() + loop_defs.keep() + derived.keep() + test_hi.keep()
            + keep_vec(hyps) + keep_vec(add) + keep_vec(cands) + keep_vec(copied) + keep_vec(plan)
    }
}

/// The pass's buffers, kept per thread between functions (their capacity only).
#[derive(Default)]
struct RangesScratch {
    flow: FlowBufs,
    sums: Vec<(u32, IpSummary)>,
    res: Vec<(HypKey, bool, IvBound)>,
    off: HypMap,
    undo: Undo,
    run: RunScratch,
}

impl RangesScratch {
    /// Empties every buffer and frees those a thread must not keep; the bytes left, its own included.
    fn keep(&mut self) -> usize {
        let Self { flow, sums, res, off, undo, run } = self;
        std::mem::size_of::<Self>() + flow.keep() + keep_vec(sums) + keep_vec(res) + off.keep() + keep_vec(undo) + run.keep()
    }
}

relax_session::memo_local! {
    static RANGES_SCRATCH: std::cell::Cell<Option<Box<RangesScratch>>>;
}

/// This thread's RangesScratch, taken out (a nested pass finds none and makes its own) and handed
/// back on drop. An unwind drops it. In the run phase what grows may live in a program's domain
/// heap, which ends before the thread does: a pass there has a scratch of its own, freed with it.
struct ScratchGuard(Option<Box<RangesScratch>>);

impl ScratchGuard {
    fn take() -> Self {
        let kept = if relax_session::phase::in_run() { None } else { RANGES_SCRATCH.try_with(|s| s.take()).ok().flatten() };
        let mut s = kept.unwrap_or_else(|| zone_alloc::kept_with(Box::default));
        ready_vec(&mut s.sums, 16);
        ready_vec(&mut s.res, 16);
        ready_vec(&mut s.undo, 16);
        s.run.ready();
        Self(Some(s))
    }
    fn get(&mut self) -> &mut RangesScratch {
        self.0.as_mut().unwrap()
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let Some(mut s) = self.0.take() else { return };
        // (the phase is the one `take` saw: the pass enters none that outlasts a call)
        if !std::thread::panicking() && !relax_session::phase::in_run() && s.keep() <= MAX_RETAIN_BYTES {
            let _ = RANGES_SCRATCH.try_with(|c| c.set(Some(s)));
        }
    }
}

/// One forward pass. With an undo log, loop variables get the hypotheses `lv` allows; each one used is
/// reported in `res` as (key, holds on every back edge, fallback).
/// `sums`: the direct callees whose result has a known range (sorted by slot).
/// Returns (instructions changed, a block may be threaded); `s.edges` has the states for that.
fn run(f: &mut Func, lv: &HypMap, mut undo: Option<&mut Undo>, res: &mut Vec<(HypKey, bool, IvBound)>, flow: &Flow, sums: &[(u32, IpSummary)], opts: RangeOpts, contracts: &ContractInputs, s: &mut RunScratch) -> (bool, bool) {
    let n = f.blocks.len();
    let &Flow { rpo, order, preds, dom, marks, nuse, .. } = flow;
    let RunScratch {
        pool, edges, seen, in_loop, ivk, ivdown, loop_defs, derived, test_hi,
        hyps, hyp_backs, members, back, work, ups, downs, copies, steps, copied_iv, add, tops, from, bounded, cands, copied, plan: _,
    } = s;
    let spec = undo.is_some();
    let dominates = |a: u32, b: u32| a == b || dom[a as usize].dominates(&dom[b as usize]);
    let nv = f.vregs.len();
    // No edge can mention a register before its first occurrence in this
    // traversal. A fresh temporary needs no scan of the live fact lists.
    seen.clear();
    for v in &f.params { seen.insert(v.vreg.0, ()); }
    edges.reset(n, pool);
    // The fallback follows the actual bound tried, skipping duplicate hypotheses.
    hyps.clear();
    hyp_backs.clear();
    let mut may_thread = false;
    let mut changed = false;
    for &b in rpo {
        let bi = b as usize;
        // in-state: the meet of processed predecessors; a loop header keeps what its body
        // never defines; an unprocessed predecessor that is not a back edge (irreducible
        // flow) leaves no facts
        let mut st: Option<State> = None;
        back.clear();
        let mut irreducible = false;
        let keep = thread_candidate(f, flow, bi);
        may_thread |= keep;
        for &p in &preds[bi] {
            if order[p as usize] >= order[bi] {
                if dominates(b, p) {
                    back.push(p);
                } else {
                    irreducible = true;
                }
                continue;
            }
            // Only a possible thread needs the incoming states after the
            // meet. Back edges are retained separately for induction checks.
            st = Some(match st {
                None if !keep => edges.remove(p, b).unwrap_or_else(|| pool.take()),
                None => match edges.get(p, b) {
                    Some(e) => pool.fork(e),
                    None => pool.take(),
                },
                Some(mut s) => {
                    let gone = if keep { None } else { edges.remove(p, b) };
                    match gone.as_ref().or_else(|| edges.get(p, b)) {
                        Some(e) => s = s.join(e),
                        None => s.clear(),
                    }
                    if let Some(e) = gone { pool.give(e); }
                    s
                }
            });
        }
        let mut st = st.unwrap_or_else(|| pool.take());
        if irreducible || bi == 0 { st.clear(); }
        if bi == 0 && !irreducible {
            for p in &contracts.verified_preconds {
                let _ = st.assume(p, &|v| f.is_param(VReg(v)).then_some(v));
            }
        }
        if !back.is_empty() && !irreducible {
            // the natural loop of these back edges: blocks reaching them without passing b
            // visit just this loop's blocks in program order
            in_loop.clear();
            in_loop.insert(b, ());
            members.clear();
            members.push(b);
            work.clear();
            work.extend_from_slice(back);
            while let Some(x) = work.pop() {
                if in_loop.insert(x, ()).is_some() { continue; }
                members.push(x);
                for &p in &preds[x as usize] {
                    if !in_loop.contains(p) {
                        work.push(p);
                    }
                }
            }
            members.sort_unstable();
            // the loop variables in `ivk` and in `ivdown`
            ivk.clear();
            ivdown.clear();
            loop_defs.clear();
            derived.clear();
            test_hi.clear();
            ups.clear();
            downs.clear();
            copies.clear();
            // the values a loop-defined value steps or copies from
            steps.clear();
            for &x in members.iter() {
                let insts = f.blocks.insts(x as usize);
                for (k, i) in insts.iter().enumerate() {
                    let mut counter = false;
                    if spec {
                        if let Some((d, it, c)) = counter_step(insts, k) {
                            if !ivk.contains(d.0) { ups.push(d.0); }
                            let e = ivk.or_insert(d.0, (it, c));
                            e.1 = e.1.max(c);
                            counter = true;
                        } else if let Some((d, it, c)) = if opts.down { counter_down(insts, k) } else { None } {
                            if !ivdown.contains(d.0) { downs.push(d.0); }
                            let e = ivdown.or_insert(d.0, (it, c));
                            e.1 = e.1.max(c);
                            counter = true;
                        } else if let Inst::Mov(d, s0) = *i {
                            copies.push((d.0, s0.0));
                        }
                        if let Inst::Mov(d, s0) | Inst::IBinI(IOp::Add | IOp::Sub, U64, d, s0, _) = *i {
                            if opts.down && d != s0 { steps.push((d.0, s0.0)); }
                        }
                    }
                    for_defs(&f.ops, i, |d| {
                        let info = loop_defs.or_insert(d.0, LoopDefs::default());
                        info.other += u32::from(!counter);
                        info.non_step |= !matches!(i, Inst::Mov(..) | Inst::IBinI(IOp::Add | IOp::Sub, ..));
                    });
                }
            }
            // copies of a loop variable taken before its step (`t = i; i += 1` with the latch's
            // `i < n`, the body's `t < n` check): each a variable of the same range, when the loop
            // defines it only by such copies
            copied_iv.clear();
            let counts = |v: u32| ivk.contains(v) || ivdown.contains(v);
            for &(d, s0) in copies.iter() {
                if counts(s0) && !counts(d) {
                    if derived.insert(d, s0).is_none() { copied_iv.push(d); }
                    // This destination isn't a counter, so every write
                    // counted as other until its source was known.
                    loop_defs.or_insert(d, LoopDefs::default()).other -= 1;
                }
            }
            let bad = |v| loop_defs.get(v).is_some_and(|d| d.other != 0);
            copied_iv.retain(|&d| {
                if bad(d) { derived.remove(d); return false; }
                true
            });
            add.clear();
            tops.clear();
            if spec && !ups.is_empty() {
                // a loop variable is bounded when the loop compares it (or its sum v + k) with a
                // constant or with a value the loop does not define and whose interval is known
                // on entry; others would fail the check and cost a round
                bounded.clear();
                // per variable: the largest value an unsigned `v < y` / `v <= y` test in the loop lets
                // through (y a constant or a value the loop does not define): the first hypothesis
                // tried, [entry minimum, that] (`test_hi`)
                for &x in members.iter() {
                    let blk = f.blocks.at(x as usize);
                    for (k, i) in blk.insts.iter().enumerate() {
                        let (a, ok) = match *i {
                            Inst::ICmpI(_, _, _, a, _) => (a, true),
                            Inst::ICmp(_, _, _, a, y) => (a, (y.0 as usize) < nv && !loop_defs.contains(y.0) && st.get(y.0).is_some()),
                            _ => continue,
                        };
                        if !ok {
                            continue;
                        }
                        // These are candidate bounds. Every back edge must prove the hypothesis.
                        let lim = match *i {
                            Inst::ICmpI(Cond::Lt, _, _, _, c) if c > 0 => Some(c as u64 - 1),
                            Inst::ICmpI(Cond::Le, _, _, _, c) if c >= 0 => Some(c as u64),
                            Inst::ICmp(Cond::Lt, false, _, _, y) => st.get(y.0).and_then(|r| r.hi.checked_sub(1)),
                            Inst::ICmp(Cond::Le, false, _, _, y) => st.get(y.0).map(|r| r.hi),
                            _ => None,
                        };
                        // A header testing the incoming counter before the step
                        // sees the final, failing value too. The back edges must
                        // still prove the proposed interval on every path.
                        let lim = lim.map(|h| match ivk.get(a.0) {
                            Some(&(_, step)) if x == b && !blk.insts[..k].iter().any(|j| {
                                let mut writes = false;
                                for_defs(&f.ops, j, |d| writes |= d == a);
                                writes
                            }) => h.saturating_add(step as u64),
                            _ => h,
                        });
                        if let Some(h) = lim {
                            let e = test_hi.or_insert(a.0, h);
                            *e = (*e).max(h);
                        }
                        if ivk.contains(a.0) {
                            bounded.push(a.0);
                        } else if let Some(&s0) = derived.get(a.0) {
                            // the copy and the variable it copies: both bounded by the test
                            bounded.push(a.0);
                            bounded.push(s0);
                            if let Some(h) = lim {
                                let e = test_hi.or_insert(s0, h);
                                *e = (*e).max(h);
                            }
                        } else {
                            // its sum v + k, or a copy of v taken before the step (the Range
                            // iterator's `t = i; i = i + 1; t < n`)
                            match blk.insts[..k].iter().rev().find(|j| {
                                let mut d = false;
                                for_defs(&f.ops, j, |w| d |= w == a);
                                d
                            }) {
                                Some(Inst::IBinI(IOp::Add, _, t, v, c)) if *t == a && *c >= 1 && ivk.contains(v.0) => bounded.push(v.0),
                                Some(Inst::Mov(t, v)) if *t == a && ivk.contains(v.0) => bounded.push(v.0),
                                _ => {}
                            }
                        }
                    }
                }
                cands.clear();
                cands.extend(ups.iter().map(|&v| (v, v)).chain(copied_iv.iter().filter_map(|&d| Some((d, *derived.get(d)?))))
                    .filter_map(|(v, s0)| ivk.get(s0).map(|k| (v, *k))));
                for &(v, (it, kmax)) in cands.iter() {
                    let level = lv.get((b, v, NONE)).unwrap_or(IvBound::Test);
                    if bad(v) || !bounded.contains(&v) || f.vregs.get(v as usize).map(|v| v.cls()) != Some(Cls::I) {
                        continue;
                    }
                    let Some(e) = st.get(v) else { continue };
                    let m = nat_max(it);
                    if m < kmax as u64 {
                        continue;
                    }
                    // first [entry minimum, the loop's own test bound]; then [entry minimum, max -
                    // step] (the step never wraps); when that fails (the loop tests the value before
                    // its step: `t = i; i += 1; t < n` leaves i at most n), the weaker [entry
                    // minimum, max]: the lower bound alone
                    let hi = match level {
                        IvBound::Test => test_hi.get(v).copied().filter(|h| *h >= e.lo && *h <= m - kmax as u64).unwrap_or(m - kmax as u64),
                        IvBound::TypeMax => m,
                        IvBound::NoWrap => m - kmax as u64,
                        IvBound::Disabled => continue,
                    };
                    if e.hi > hi || (e.lo == 0 && hi == u64::MAX) {
                        continue;
                    }
                    let next = if hi == m { IvBound::Disabled } else if hi == m - kmax as u64 { IvBound::TypeMax } else { IvBound::NoWrap };
                    add.push((v, R { lo: e.lo, hi }, next));
                }
            }
            if !downs.is_empty() {
                // [0, its value on entry]: a step from below k would wrap past it, so the loop's own
                // test has to exclude that on every path to the back edge. A loop tested after its
                // step (`do { i -= 1 } while i != 0`) keeps the step's size as the minimum.
                for (v, s0) in downs.iter().map(|&v| (v, v)).chain(copied_iv.iter().filter_map(|&d| Some((d, *derived.get(d)?)))) {
                    let Some(&(it, kmax)) = ivdown.get(s0) else { continue };
                    let level = lv.get((b, v, NONE)).unwrap_or(IvBound::Test);
                    if ivk.contains(v) || ivk.contains(s0) || bad(v) || level == IvBound::Disabled || f.vregs.get(v as usize).map(|v| v.cls()) != Some(Cls::I) {
                        continue;
                    }
                    let Some(e) = st.get(v) else { continue };
                    let after_step = back.iter().any(|&p| matches!(f.blocks.insts(p as usize).last(), Some(Inst::ICmpI(Cond::Ne | Cond::Gt, _, _, x, 0)) if x.0 == v));
                    let lo = if level == IvBound::Test && after_step { e.lo.min(kmax as u64) } else { 0 };
                    if e.hi <= nat_max(it) && (lo > 0 || e.hi < u64::MAX) {
                        add.push((v, R { lo, hi: e.hi }, if lo > 0 { IvBound::NoWrap } else { IvBound::Disabled }));
                    }
                }
            }
            if opts.down && spec {
                kept_orders(f, members, loop_defs, steps, &st, from, tops);
                tops.retain(|&(v, y)| lv.get((b, v, y)).is_none());
            }
            st.keep_outside(|v| !loop_defs.contains(v));
            let backs = (hyp_backs.len(), hyp_backs.len() + back.len());
            if !tops.is_empty() || !add.is_empty() { hyp_backs.extend_from_slice(back); }
            for &(v, y) in tops.iter() {
                push_capped(&mut st.rel, (Cond::Le, false, v, Opnd::V(y)));
                hyps.push(((b, v, y), konst(0), IvBound::Disabled, backs));
            }
            for &(v, h, next) in add.iter() {
                st.rng.insert(v, h);
                hyps.push(((b, v, NONE), h, next, backs));
            }
        }
        // the instructions
        let (blocks, ops, _) = f.split();
        let mut blk = blocks.at_mut(bi);
        let mut cleanup = None;
        let is_invoke = matches!(blk.term, Term::Invoke(..));
        // (one borrow for the block: its end walks every instruction)
        let mut insts = blk.insts_mut();
        for k in 0..insts.len() {
            if !nuse.is_empty() {
                changed |= nonneg_div(&mut insts, k, &st, nuse, undo.as_deref_mut(), b);
            }
            changed |= step(ops, &mut st, &mut insts[k], marks, sums, opts, Some(&mut *seen), copied, undo.as_deref_mut().map(|u| (u, b, k)));
            if contracts.call_contracts.is_empty() { continue; }
            let Some(CallRef { callee: Callee::Fn(id), args, rets, .. }) = ops.as_call(&insts[k]) else { continue };
            let Some((_, post)) = contracts.call_contracts.iter().find(|x| x.0 == id) else { continue };
            if k + 1 == insts.len() && is_invoke {
                // The cleanup observes no callee postconditions.
                cleanup = Some(pool.fork(&st));
            }
            let reg = |leaf: u32| {
                let i = leaf as usize;
                if i < args.len() {
                    (!rets.contains(&args[i])).then_some(args[i].0)
                } else {
                    let r = rets.get(i - args.len())?;
                    (rets.iter().filter(|v| *v == r).count() == 1).then_some(r.0)
                }
            };
            for p in post.iter() { let _ = st.assume(p, &reg); }
        }
        drop(insts);
        // out-edges
        match blk.term {
            Term::Invoke(normal, unwind) if cleanup.is_some() => {
                if normal != unwind { edges.insert(b, normal, st, pool); } else { pool.give(st); }
                edges.insert(b, unwind, cleanup.unwrap(), pool);
            }
            Term::Branch(c, t, e) if t != e => {
                let mut a = pool.fork(&st);
                refine(&mut a, c.0, true, opts);
                edges.insert(b, t, a, pool);
                let mut z = st;
                refine(&mut z, c.0, false, opts);
                edges.insert(b, e, z, pool);
            }
            _ => {
                let mut ss = blk.term.succs(ops);
                if let Some(first) = ss.next() {
                    for s in ss {
                        let copy = pool.fork(&st);
                        edges.insert(b, s, copy, pool);
                    }
                    edges.insert(b, first, st, pool);
                } else {
                    pool.give(st);
                }
            }
        }
    }
    for &((h, v, top), r, next, (from, to)) in hyps.iter() {
        let ok = hyp_backs[from..to].iter().all(|&p| edges.get(p, h).is_some_and(|s| if top != NONE {
            order_le(s, v, top, 0)
        } else {
            s.get(v).is_some_and(|x| x.lo >= r.lo && x.hi <= r.hi)
        }));
        res.push(((h, v, top), ok, next));
    }
    (changed, may_thread)
}

/// Blocks this small are copied onto the edges that decide their branch (thread_decided).
const THREAD_INSTS: usize = 8;

fn thread_candidate(f: &Func, flow: &Flow, b: usize) -> bool {
    let blk = f.blocks.at(b);
    // Exclude loop headers, irreducible edges and landing pads. The range
    // transfers never insert or remove calls or change block lengths.
    b != 0 && flow.preds[b].len() >= 2 && matches!(blk.term, Term::Branch(_, t, e) if t != e)
        && blk.insts.len() <= THREAD_INSTS && !blk.insts.iter().any(|i| matches!(i, any_call!()))
        && flow.order[b] != u32::MAX && flow.preds[b].iter().all(|&p|
            flow.order[p as usize] < flow.order[b] && !matches!(f.blocks[p as usize].term, Term::Invoke(..)))
}

/// Jump threading by the facts on each edge (LLVM's JumpThreading over LazyValueInfo): a small
/// block B ending in a branch whose condition the state on an incoming edge P -> B decides --
/// while the meet of all of B's edges does not -- gets a copy B' (B's instructions, then a jump to
/// the decided successor) that P enters instead. Every path still runs B's instructions once
/// (the copy defines the same vregs), only the branch is gone. `for c in s.chars()` after
/// inlining is the case: the iterator's `Option<char>` is tested twice per character (the
/// decoder's `next`, then the loop's match), once against a constant None on the end path and
/// once against a byte the decoder just loaded -- both decided on their edges, joined at the test.
/// B is never a loop header (nor entered by irreducible flow): a copy of a header would enter its
/// loop past it.
fn thread_decided(f: &mut Func, flow: &Flow, opts: RangeOpts, s: &mut RunScratch) -> bool {
    // RELAX_OPT=-threadedge: off (bisection)
    if relax_backend::stats::opt_env_off("-threadedge") {
        return false;
    }
    let n = f.blocks.len();
    let preds = flow.preds;
    let RunScratch { pool, edges, copied, plan, .. } = s;
    plan.clear();
    for b in 1..n {
        let blk = f.blocks.at(b);
        let Term::Branch(c, t, e) = blk.term else { continue };
        if !thread_candidate(f, flow, b) { continue; }
        for &p in &preds[b] {
            if !matches!(f.blocks[p as usize].term, Term::Jump(_) | Term::Branch(..)) {
                continue;
            }
            let Some(st0) = edges.get(p, b as u32) else { continue };
            let mut st = pool.fork(st0);
            for i in blk.insts {
                let mut j = i.clone();
                // (no call in a block that small is copied: no summary to read)
                step(&f.ops, &mut st, &mut j, flow.marks, &[], opts, None, copied, None);
            }
            if let Some(R { lo, hi }) = st.get(c.0) {
                if lo == hi {
                    let to = if lo != 0 { t } else { e };
                    if to as usize != b {
                        plan.push((p, b as u32, to));
                    }
                }
            }
            pool.give(st);
        }
    }
    if plan.is_empty() {
        return false;
    }
    for &(p, b, to) in plan.iter() {
        let src = f.blocks.at(b as usize);
        let nb = BlockBuf { insts: src.insts.to_vec(), pos: src.pos().to_vec(), term: Term::Jump(to), term_pos: src.term_pos(), count: src.count() };
        let id = f.blocks.len() as u32;
        f.blocks.push(nb);
        f.blocks[p as usize].term.map_succs(&mut f.ops, |s| if s == b { id } else { s });
    }
    true
}

/// (a + b) - a recovers the low bits of b, even if the addition wrapped.
fn cancelled_addend(st: &State, sum: VReg, sub: VReg, ty: IntTy) -> Option<VReg> {
    if st.sums.is_empty() { return None; }
    let sums = same_as(st, sum.0);
    let subs = same_as(st, sub.0);
    st.sums.iter().filter(|f| u32::from(f.bits) >= bits(ty) && sums.contains(&f.result))
        .find_map(|f| f.other_addend(&subs).map(VReg))
}

/// (limit - offset) + len stays within limit when both the subtraction
/// and len <= offset are proven, in either operand order.
fn difference_ceiling(st: &State, a: u32, b: u32, width: u8, opts: RangeOpts) -> Option<u32> {
    if st.diffs.is_empty() { return None; }
    let left = same_as(st, a);
    let right = same_as(st, b);
    for diff in st.diffs.iter().filter(|f| f.exact && f.bits == width) {
        if (left.contains(&diff.result) && proves_le(st, b, diff.rhs, opts)) ||
            (right.contains(&diff.result) && proves_le(st, a, diff.rhs, opts)) {
            return Some(diff.lhs);
        }
    }
    None
}

fn record_arithmetic(st: &mut State, i: &Inst, result_range: Option<R>, opts: RangeOpts) {
    let Inst::IBin(op @ (IOp::Add | IOp::Sub), ty, VReg(d), VReg(a), VReg(b)) = *i else { return };
    if ty.signed || d == a || d == b { return; }
    let width = bits(ty) as u8;
    let mut fact = Arithmetic { result: d, lhs: a, rhs: b, bits: width, exact: result_range.is_some() };
    if op == IOp::Add {
        if let Some(limit) = difference_ceiling(st, a, b, width, opts) {
            fact.exact = true;
            let limits = same_as(st, limit);
            let mut upper: Stack<Opnd, MAX_FACTS> = Stack::new(Opnd::K(0));
            for &(cc, signed, x, y) in &st.rel {
                if !signed && cc == Cond::Le && limits.contains(&x) { upper.push(y); }
            }
            for &y in upper.iter() { push_capped(&mut st.rel, (Cond::Le, false, d, y)); }
            push_capped(&mut st.rel, (Cond::Le, false, d, Opnd::V(limit)));
        }
        if fact.exact {
            push_capped(&mut st.rel, (Cond::Le, false, a, Opnd::V(d)));
            push_capped(&mut st.rel, (Cond::Le, false, b, Opnd::V(d)));
        }
        fact.record(&mut st.sums);
    } else {
        // chunks_exact trims n to n - n % k. The remainder cannot exceed n.
        if width == 64 {
            if let Some(&Fact::Rem(_, _, k)) = st.facts.iter().find(|f|
                matches!(f, Fact::Rem(r, n, _) if *r == b && *n == a)) {
                fact.exact = true;
                push_capped(&mut st.facts, Fact::Congruent(d, Congruence::new(k, 0)));
            }
        }
        // For a narrow subtraction, b <= a alone does not exclude discarded
        // high bits. A fitting minuend bounds both full-width operands.
        fact.exact = fact.exact || ((width == 64 || st.get(a).is_some_and(|r| r.hi <= nat_max(ty))) &&
            proves_le(st, b, a, opts));
        if fact.exact { push_capped(&mut st.rel, (Cond::Le, false, d, Opnd::V(a))); }
        fact.record(&mut st.diffs);
    }
}

/// One instruction's transfer: decides the compares (and `(b + k) - b`) the state fixes, rewriting
/// `i` into a constant, then applies its definitions to the state. Returns whether `i` changed.
/// `sums`: the direct callees whose result has a known range (sorted by slot).
/// `seen`: the vregs met so far, when no fact can name another one; `copied` is scratch.
fn step(ops: &OpPool, st: &mut State, i: &mut Inst, marks: &[(u8, R)], sums: &[(u32, IpSummary)], opts: RangeOpts, mut seen: Option<&mut EpochMap<()>>, copied: &mut Vec<Rel>, mut undo: Option<(&mut Undo, u32, usize)>) -> bool {
    if let Some(seen) = &mut seen {
        relax_backend::regalloc::for_uses(ops, i, |v| { seen.or_insert(v.0, ()); });
    }
    let rangemath = opts.math;
    let mut changed = false;
    let mut rewrite = |i: &mut Inst, new: Inst| {
        let old = std::mem::replace(i, new);
        if let Some((log, b, k)) = &mut undo { log.push((*b, *k, old)); }
        changed = true;
    };
    // A narrowing conversion is an identity when the full source value fits
    // in the nonnegative part of the destination. This includes comparisons
    // materialized as narrow enum discriminants.
    if let Inst::Conv(Conv::IntToInt(to), d, src) = *i {
        if st.get(src.0).is_some_and(|r| r.hi <= nat_max(to)) {
            rewrite(i, Inst::Mov(d, src));
        }
    } else if let Inst::Conv(Conv::IntToF(U64, wide), d, src) = *i {
        // A clear sign bit makes both conversions identical, including rounding.
        if opts.int_to_float && st.get(src.0).is_some_and(|r| r.hi <= i64::MAX as u64) {
            rewrite(i, Inst::Conv(Conv::IntToF(I64, wide), d, src));
        }
    }
    if rangemath {
        if let Inst::IBin(IOp::Sub, ty, d, sum, sub) = *i {
            if let Some(other) = cancelled_addend(st, sum, sub, ty) {
                if bits(ty) == 64 || st.get(other.0).is_some_and(|r| r.hi <= nat_max(ty)) {
                    rewrite(i, Inst::Mov(d, other));
                    if d == other { return true; }
                } else {
                    rewrite(i, Inst::Conv(Conv::IntToInt(ty), d, other));
                }
            }
        }
    }
    let division = match *i {
        Inst::IBinI(op @ (IOp::Div | IOp::Rem), it, d, x, k) => Some((op, it, d, x, k as u64)),
        Inst::IBin(op @ (IOp::Div | IOp::Rem), it, d, x, y) => st.get(y.0)
            .filter(|r| r.lo == r.hi).map(|r| (op, it, d, x, r.lo)),
        _ => None,
    };
    if let Some((op, it, d, x, k)) = division {
        if it.signed && k > 1 && k.is_power_of_two() && k <= nat_max(it)
            && st.get(x.0).is_some_and(|r| r.hi <= nat_max(it)) {
            rewrite(i, match op {
                IOp::Div => Inst::IBinI(IOp::Shr, it, d, x, i64::from(k.trailing_zeros())),
                IOp::Rem if k - 1 <= i32::MAX as u64 => Inst::IBinI(IOp::And, it, d, x, (k - 1) as i64),
                // Bzhi keeps the low bits and takes their count as a small immediate.
                _ => Inst::IBinI(IOp::Bzhi, it, d, x, i64::from(k.trailing_zeros())),
            });
        }
    }
    if opts.narrow {
        // a mask that keeps every bit the value can have
        let keeps = |it: IntTy, x: VReg, m: u64| st.get(x.0).is_some_and(|r| m.trailing_ones() >= 64 - r.hi.leading_zeros() && r.hi <= nat_max(it));
        match *i {
            Inst::IBinI(IOp::And, it, d, x, m) if keeps(it, x, m as u64) => rewrite(i, Inst::Mov(d, x)),
            Inst::IBinI(IOp::Bzhi, it, d, x, n) if (0..64).contains(&n) && keeps(it, x, (1u64 << n) - 1) => rewrite(i, Inst::Mov(d, x)),
            Inst::IBin(IOp::And, it, d, x, y) => {
                if let Some(kept) = [(x, y), (y, x)].into_iter().find(|&(v, m)| st.constant(m.0).is_some_and(|m| keeps(it, v, m))) {
                    rewrite(i, Inst::Mov(d, kept.0));
                }
            }
            _ => {}
        }
        // An i32 result shown to be a natural number is the u32 operation's, whose upper register
        // half is zero on both architectures without a sign extension.
        match *i {
            Inst::IBin(op @ (IOp::Add | IOp::Sub | IOp::Mul), I32, d, x, y) if def_range(st, i, opts).is_some() => rewrite(i, Inst::IBin(op, U32, d, x, y)),
            Inst::IBinI(op @ (IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl), I32, d, x, k) if def_range(st, i, opts).is_some() => rewrite(i, Inst::IBinI(op, U32, d, x, k)),
            _ => {}
        }
    }
    let mut fact = if rangemath { st.arithmetic_fact(i) } else { None };
    if let Some(Fact::Rem(d, x, m)) = fact {
        if let Some(r) = st.residue(x, m) {
            rewrite(i, Inst::Iconst(VReg(d), r as i64));
            fact = None;
        }
    }
    // decide compares first (the state before the instruction)
    let fold = match &*i {
        Inst::ICmpI(c, s, d, x, k) => {
            let by_rng = st.get(x.0).and_then(|rx| if *s && *k < 0 { if rx.hi <= i64::MAX as u64 { decide_neg(*c) } else { None } } else { decide(*c, *s, rx, konst(*k)) });
            by_rng.or_else(|| decide_rel(st, *c, *s, x.0, Opnd::K(*k), opts)).map(|t| (*d, t))
        }
        Inst::ICmp(c, s, d, x, y) => {
            let by_rng = match (st.get(x.0), st.get(y.0)) {
                (Some(a), Some(b)) => decide(*c, *s, a, b),
                _ => None,
            };
            by_rng.or_else(|| decide_rel(st, *c, *s, x.0, Opnd::V(y.0), opts)).map(|t| (*d, t))
        }
        _ => None,
    };
    // (b + k) - b
    let sub_k = match &*i {
        Inst::IBin(IOp::Sub, it, d, p, q) => st.lin.iter().find(|l| l.0 == p.0 && l.1 == q.0 && (l.3 as u32) == bits(*it)).map(|l| (*d, extend_const(l.2, *it))),
        _ => None,
    };
    let mut r = def_range(st, i, opts);
    if let Inst::Load(Mem::Int(w, false), d, ..) | Inst::LoadX(Mem::Int(w, false), d, ..) = &*i {
        if let Some(&(mw, m)) = marks.get(d.0 as usize) {
            if mw == *w {
                r = Some(match r {
                    Some(x) if x.lo.max(m.lo) <= x.hi.min(m.hi) => R { lo: x.lo.max(m.lo), hi: x.hi.min(m.hi) },
                    _ => m,
                });
            }
        }
    }
    // the result of a callee whose every return lies in a known range (set here, before the
    // definitions are applied below: the result's old facts go first, then this one stands)
    if let Some(CallRef { callee: Callee::Fn(c), rets, .. }) = ops.as_call(&*i) {
        if rets.len() == 1 && !sums.is_empty() {
            if let Ok(x) = sums.binary_search_by_key(&c, |x| x.0) {
                if let Some((_, lo, hi)) = sums[x].1.return_range() {
                    r = Some(R { lo, hi });
                }
            }
        }
    }
    let cmpf = match &*i {
        Inst::ICmpI(c, s, d, x, k) if d != x => Some((d.0, *c, *s, x.0, Opnd::K(*k))),
        Inst::ICmp(c, s, d, x, y) if d != x && d != y => Some((d.0, *c, *s, x.0, Opnd::V(y.0))),
        _ => None,
    };
    // d = c ? a : b is at most (at least) z when both arms are
    let bounds = if opts.order { select_orders(st, i) } else { SmallOrders::default() };
    // d = c ? x : y with c = (x < y): d = min(x, y), d <= x and d <= y
    let sel_min = match &*i {
        Inst::Sel(d, c, a, b2) if !opts.order && d != a && d != b2 => st.cmp.iter().find(|f| f.0 == c.0).and_then(|&(_, cond, sg, x, y)| {
            if matches!(cond, Cond::Lt | Cond::Le) && x == a.0 && y == Opnd::V(b2.0) {
                Some((sg, a.0, b2.0))
            } else {
                None
            }
        }),
        _ => None,
    };
    let linf = match &*i {
        // exact as u64 intervals only for 64-bit or unsigned types (a narrow signed
        // value is sign-extended)
        Inst::IBinI(IOp::Add, it, d, x, k) if d != x && (bits(*it) == 64 || !it.signed) => Some((d.0, x.0, *k, bits(*it) as u8)),
        Inst::IBinI(IOp::Sub, it, d, x, k) if d != x && *k != i64::MIN && (bits(*it) == 64 || !it.signed) => Some((d.0, x.0, -*k, bits(*it) as u8)),
        Inst::Mov(d, x) if d != x => Some((d.0, x.0, 0, 64)),
        _ => None,
    };
    if let Some((d, t)) = fold {
        rewrite(i, Inst::Iconst(d, t as i64));
    } else if let Some((d, k)) = sub_k {
        rewrite(i, Inst::Iconst(d, k));
    }
    // `x = x + k` in place: afterwards x is its old value's copy plus k (`t = i; i = i + 1`: the
    // step's result relates to t), when an exact copy of the old value survives the redefinition
    let step_of_copy = match &*i {
        Inst::IBinI(IOp::Add, it, d, x, k) if d == x && (bits(*it) == 64 || !it.signed) => st.lin.iter().find_map(|&(a, b, k0, w)| {
            if k0 != 0 || w < 64 {
                None
            } else if b == x.0 && a != x.0 {
                Some(a)
            } else if a == x.0 && b != x.0 {
                Some(b)
            } else {
                None
            }
        }).map(|w| (d.0, w, *k, bits(*it) as u8)),
        _ => None,
    };
    // a copy `d = s` holds what is known of s's order against other values: a later
    // redefinition of s (the counter's increment) leaves the facts about the copy, which
    // is the value the bounds check after the step reads
    copied.clear();
    match &*i {
        Inst::Mov(d, x) if d != x => copied.extend(st
            .rel
            .iter()
            .filter_map(|&(c, sg, a, b)| {
                if a == x.0 && b != Opnd::V(d.0) {
                    Some((c, sg, d.0, b))
                } else if b == Opnd::V(x.0) && a != d.0 {
                    Some((c, sg, a, Opnd::V(d.0)))
                } else {
                    None
                }
            })),
        // a step d = x + k keeps x's upper bounds: below y after a step down, at most y after a
        // step of one up from below y (`i = i - 1` while i <= n, in place too). A wrap past the
        // top only lowers d; a step below zero is excluded.
        Inst::IBinI(op @ (IOp::Add | IOp::Sub), it, d, x, k) if opts.order && *k != i64::MIN && !it.signed => {
            let k = if *op == IOp::Add { *k } else { -*k };
            let down = k < 0 && st.get(x.0).is_some_and(|r| r.lo >= k.unsigned_abs());
            if down || k == 1 {
                copied.extend(st.rel.iter().filter_map(|&(c, sg, a, b)| {
                    let Opnd::V(b) = b else { return None };
                    let (lo, hi) = ordered_pair(c, a, b).filter(|_| !sg)?;
                    let strict = matches!(c, Cond::Lt | Cond::Gt);
                    (lo == x.0 && hi != d.0 && (down || strict)).then_some((if down { Cond::Lt } else { Cond::Le }, false, d.0, Opnd::V(hi)))
                }));
            }
        }
        _ => {}
    }
    // Only a single definition can take a result interval. Kill every
    // definition without allocating a temporary list for each instruction.
    let mut result = None;
    let mut multiple = false;
    for_defs(ops, i, |d| {
        multiple |= result.replace(d.0).is_some();
        if seen.as_deref_mut().is_none_or(|s| s.insert(d.0, ()).is_some()) {
            st.kill(d.0);
        }
    });
    if rangemath { record_arithmetic(st, i, r, opts); }
    if let Some(f) = fact { push_capped(&mut st.facts, f); }
    for &c in copied.iter() {
        push_capped(&mut st.rel, c);
    }
    if let Some(l) = step_of_copy {
        push_capped(&mut st.lin, l);
    }
    if let Some(d) = result.filter(|_| !multiple) {
        if let Some(l) = sel_min {
            push_capped(&mut st.le, (l.0, d, l.1));
            push_capped(&mut st.le, (l.0, d, l.2));
        }
        for &l in &bounds.items[..bounds.len as usize] {
            push_capped(&mut st.le, l);
        }
        let r = match &*i {
            Inst::Iconst(_, k) => Some(konst(*k)),
            _ => r,
        };
        if let Some(r) = r {
            st.rng.insert(d, r);
        }
        if !matches!(i, Inst::Iconst(..)) {
            if let Some(c) = cmpf {
                push_capped(&mut st.cmp, c);
            }
            if let Some(l) = linf {
                push_capped(&mut st.lin, l);
            }
        }
    }
    changed
}

/// `div_by_const`'s signed division / remainder by c = 2^sh at insts[k] (sg = x >> 63;
/// bias = sg >>> (64 - sh); t = x + bias; then d = t >> sh, or m = t & -c; d = x - m) with x
/// known non-negative: bias is 0, so d = x >>> sh, or d = x & (c - 1). The temporaries become
/// dead constants (simplify removes them).
fn nonneg_div(insts: &mut [Inst], k: usize, st: &State, nuse: &[u32], undo: Option<&mut Undo>, b: u32) -> bool {
    let Inst::IBinI(IOp::Shr, it0, sg, x, 63) = insts[k] else { return false };
    if it0 != I64 || k + 3 >= insts.len() {
        return false;
    }
    match st.get(x.0) {
        Some(r) if r.hi <= i64::MAX as u64 => {}
        _ => return false,
    }
    let once = |v: VReg| nuse.get(v.0 as usize) == Some(&1);
    let Inst::IBinI(IOp::Shr, it1, bias, sg2, s2) = insts[k + 1] else { return false };
    let Inst::IBin(IOp::Add, it2, t, x2, bias2) = insts[k + 2] else { return false };
    if it1 != U64 || it2 != I64 || sg2 != sg || bias2 != bias || x2 != x || !(34..64).contains(&s2) || !once(sg) || !once(bias) || !once(t) || t == x || sg == x || bias == x {
        return false;
    }
    let save = |seq: &[Inst]| {
        if let Some(log) = undo {
            log.extend(seq.iter().cloned().enumerate().map(|(off, i)| (b, k + off, i)));
        }
    };
    let sh = 64 - s2;
    match insts[k + 3] {
        Inst::IBinI(IOp::Shr, it, d, t2, sh2) if t2 == t && sh2 == sh => {
            save(&insts[k..k + 4]);
            insts[k] = Inst::Iconst(sg, 0);
            insts[k + 1] = Inst::Iconst(bias, 0);
            insts[k + 2] = Inst::Iconst(t, 0);
            insts[k + 3] = Inst::IBinI(IOp::Shr, it, d, x, sh);
            return true;
        }
        Inst::IBinI(IOp::And, it3, m, t2, mk) if k + 4 < insts.len() && t2 == t && it3 == I64 && mk == -(1i64 << sh) && once(m) && m != x => {
            if let Inst::IBin(IOp::Sub, it, d, x3, m2) = insts[k + 4] {
                if x3 == x && m2 == m {
                    save(&insts[k..k + 5]);
                    insts[k] = Inst::Iconst(sg, 0);
                    insts[k + 1] = Inst::Iconst(bias, 0);
                    insts[k + 2] = Inst::Iconst(t, 0);
                    insts[k + 3] = Inst::Iconst(m, 0);
                    insts[k + 4] = Inst::IBinI(IOp::And, it, d, x, (1i64 << sh) - 1);
                    return true;
                }
            }
        }
        _ => {}
    }
    false
}

/// The orders (signed?, d, x), d <= x, of one definition: at most a difference's and two arms'.
#[derive(Clone, Copy, Default)]
struct SmallOrders {
    items: [(bool, u32, u32); 3],
    len: u8,
}

const _: () = assert!(std::mem::size_of::<SmallOrders>() <= 40 && !std::mem::needs_drop::<SmallOrders>());

impl SmallOrders {
    fn push(&mut self, o: (bool, u32, u32)) {
        self.items[self.len as usize] = o;
        self.len += 1;
    }
}

/// The orders a definition d gives against its operands: `max(a, b)` and `min(a, b)` in either
/// spelling, `a.saturating_sub(b)` (`a < b ? 0 : a - b`) at most a, `a & b`, `a % b` and narrow
/// `a / b` at most a.
fn select_orders(st: &State, i: &Inst) -> SmallOrders {
    let natural = |v: VReg, it: IntTy| st.get(v.0).is_some_and(|r| r.hi <= nat_max(it));
    let mut out = SmallOrders::default();
    match *i {
        Inst::IBin(IOp::And, it, d, a, b) if d != a && d != b => {
            for v in [a, b] {
                if it.bits == 64 || natural(v, it) { out.push((false, d.0, v.0)); }
            }
        }
        // (the 64-bit unsigned ones by a constant are `Fact::Quotient` / `Rem`)
        Inst::IBin(IOp::Div | IOp::Shr | IOp::Rem, it, d, a, b) if d != a && d != b && ((it.bits == 64 && !it.signed) || (natural(a, it) && natural(b, it))) => out.push((false, d.0, a.0)),
        Inst::IBinI(IOp::Div | IOp::Shr | IOp::Rem, it, d, a, k) if d != a && k > 0 && it != U64 && natural(a, it) => out.push((false, d.0, a.0)),
        Inst::Sel(d, c, a, b) if d != a && d != b && a != b => {
            let Some(&(_, cond, signed, x, y)) = st.cmp.iter().find(|f| f.0 == c.0) else { return out };
            let zero = |v: VReg| st.constant(v.0) == Some(0);
            // the difference in the arm that x >= y selects
            let difference = |v: VReg, taken: bool| {
                let Opnd::V(y) = y else { return None };
                let Some((lo, hi)) = ordered_pair(if taken { cond } else { negate(cond) }, x, y) else { return None };
                st.diffs.iter().find(|f| f.result == v.0 && f.bits == 64 && !signed && (f.lhs, f.rhs) == (hi, lo)).map(|f| f.lhs)
            };
            if let Some(x) = if zero(a) { difference(b, false) } else if zero(b) { difference(a, true) } else { None } {
                if x != d.0 { out.push((false, d.0, x)); }
            }
            let Opnd::V(y) = y else { return out };
            let Some((lo, hi)) = ordered_pair(cond, x, y) else { return out };
            if (lo, hi) == (a.0, b.0) {
                out.push((signed, d.0, a.0));
                out.push((signed, d.0, b.0));
            } else if (lo, hi) == (b.0, a.0) {
                out.push((signed, a.0, d.0));
                out.push((signed, b.0, d.0));
            }
        }
        _ => {}
    }
    out
}

/// Fact lists keep their newest MAX_FACTS entries (joins compare them pairwise).
const MAX_FACTS: usize = 48;

fn push_capped<T>(v: &mut Vec<T>, x: T) {
    if v.len() >= MAX_FACTS {
        v.remove(0);
    }
    first_room(v, 8);
    v.push(x);
}

/// A signed compare of a non-negative x with a negative constant.
fn decide_neg(c: Cond) -> Option<bool> {
    match c {
        Cond::Gt | Cond::Ge | Cond::Ne => Some(true),
        Cond::Lt | Cond::Le | Cond::Eq => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: RangeOpts = RangeOpts { math: true, int_to_float: true, order: true, down: true, narrow: true };

    fn transfer(st: &mut State, mut i: Inst) -> Inst {
        step(&OpPool::default(), st, &mut i, &[], &[], ALL, None, &mut Vec::new(), None);
        i
    }

    fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
        let b = f.block() as usize;
        f.blocks.at_mut(b).set_insts(insts, 0);
        f.blocks[b].term = term;
    }

    #[test]
    fn fork_reuses_storage_without_inheriting_facts() {
        let mut old = State::default();
        old.narrow(1, konst(12));
        old.narrow(2, konst(34));
        old.rel.push((Cond::Lt, false, 1, Opnd::V(2)));
        old.facts.push(Fact::Diff(1, 2, -22));
        let storage = old.rng.0.as_ptr();
        let mut source = State::default();
        source.narrow(3, konst(56));
        source.lin.push((4, 3, 1, 64));
        let mut copy = source.fork(&mut Some(old));
        assert_eq!(copy.rng.0.as_ptr(), storage);
        assert_eq!(copy.rng.0, source.rng.0);
        assert_eq!(copy.lin, source.lin);
        assert!(copy.rel.is_empty() && copy.facts.is_empty());
        copy.kill(3);
        assert_eq!(source.get(3), Some(konst(56)));
    }

    /// The flat interval list against a map, over random inserts, removals and joins.
    #[test]
    fn intervals_hold_what_a_map_holds() {
        let mut seed = 1u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut side = [(Intervals::default(), std::collections::BTreeMap::new()), Default::default()];
        for _ in 0..4000 {
            let (v, lo) = (next(40) as u32, next(100));
            let r = R { lo, hi: lo + next(50) };
            let k = next(2) as usize;
            let (flat, map) = &mut side[k];
            match next(8) {
                0..5 => { flat.insert(v, r); map.insert(v, r); }
                5..7 => { flat.remove(v); map.remove(&v); }
                _ => {
                    let other = side[1 - k].clone();
                    let (flat, map) = &mut side[k];
                    flat.join(&other.0);
                    map.retain(|v, a: &mut R| other.1.get(v).is_some_and(|b| {
                        *a = R { lo: a.lo.min(b.lo), hi: a.hi.max(b.hi) };
                        true
                    }));
                }
            }
            let (flat, map) = &side[k];
            assert!(flat.0.iter().copied().eq(map.iter().map(|(v, r)| (*v, *r))));
            assert_eq!(flat.get(v), map.get(&v).copied());
        }
    }

    #[test]
    fn ranges_stereo_loop_checks_both_channels() {
        for (div, scale, k) in [(IOp::Div, IOp::Mul, 2), (IOp::Shr, IOp::Shl, 1)] {
            let mut f = Func::new("stereo".into(), 0);
            let [len, frames, i, left, right, c] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([len]);
            block(&mut f, vec![Inst::IBinI(div, U64, frames, len, k), Inst::Iconst(i, 0)], Term::Jump(1));
            block(&mut f, vec![Inst::ICmp(Cond::Lt, false, c, i, frames)], Term::Branch(c, 2, 6));
            block(&mut f, vec![
                Inst::IBinI(scale, U64, left, i, k),
                Inst::ICmp(Cond::Lt, false, c, left, len),
            ], Term::Branch(c, 3, 5));
            block(&mut f, vec![
                Inst::IBinI(IOp::Add, U64, right, left, 1),
                Inst::ICmp(Cond::Ge, false, c, right, len),
            ], Term::Branch(c, 5, 4));
            block(&mut f, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(1));
            block(&mut f, vec![], Term::Unreachable);
            block(&mut f, vec![], Term::Ret0);
            f.verify().unwrap();
            let mut off = relax_session::Options::default();
            off.opt.push("-rangemath".into());
            fold_ranges(&off, &mut f);
            assert!(matches!(f.blocks.insts(2)[1], Inst::ICmp(..)));
            assert!(matches!(f.blocks.insts(3)[1], Inst::ICmp(..)));
            assert!(fold_ranges(&Default::default(), &mut f));
            assert_eq!(f.blocks.insts(2)[1], Inst::Iconst(c, 1));
            assert_eq!(f.blocks.insts(3)[1], Inst::Iconst(c, 0));
            f.verify().unwrap();
        }
    }

    #[test]
    fn ranges_failed_header_bound_restores_speculative_folds() {
        let mut f = Func::new("conditional_step".into(), 0);
        let [again, i, c, t] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(again.into());
        f.push_ret(Cls::I);
        let narrow = Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), t, i);
        block(&mut f, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        // The comparison proposes a bound on i, but it doesn't guard the step.
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, i, 4), narrow.clone()], Term::Branch(again, 2, 3));
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(1));
        block(&mut f, vec![], Term::Ret1(t));
        f.verify().unwrap();
        fold_ranges(&Default::default(), &mut f);
        assert_eq!(f.blocks.insts(1)[1], narrow);
        assert!(matches!(f.blocks.insts(1)[0], Inst::ICmpI(..)));
        f.verify().unwrap();
    }

    #[test]
    fn ranges_header_includes_the_failing_iteration() {
        let mut f = Func::new("header".into(), 0);
        let [i, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.push_ret(Cls::I);
        block(&mut f, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, i, 4)], Term::Branch(c, 2, 3));
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(1));
        block(&mut f, vec![Inst::ICmpI(Cond::Eq, false, c, i, 4)], Term::Ret1(c));
        f.verify().unwrap();
        assert!(fold_ranges(&Default::default(), &mut f));
        assert!(matches!(f.blocks.insts(1)[0], Inst::ICmpI(..)));
        assert_eq!(f.blocks.insts(3)[0], Inst::Iconst(c, 1));
    }

    #[test]
    fn ranges_rectangle_needs_nonwrapping_extent() {
        for checked in [true, false] {
            let mut f = Func::new("planar".into(), 0);
            let [a, b, m, n, len, prod, high, row, idx, c] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([a, b, m, n, len]);
            block(&mut f, vec![Inst::ICmp(Cond::Lt, false, c, a, m)], Term::Branch(c, 1, 5));
            block(&mut f, vec![Inst::ICmp(Cond::Lt, false, c, b, n)], Term::Branch(c, 2, 5));
            block(&mut f, vec![
                Inst::IBin(IOp::Mul, U64, prod, m, n),
                Inst::IBin(IOp::MulHi, U64, high, m, n),
                Inst::ICmpI(Cond::Ne, false, c, high, 0),
            ], if checked { Term::Branch(c, 5, 3) } else { Term::Jump(3) });
            block(&mut f, vec![Inst::ICmp(Cond::Le, false, c, prod, len)], Term::Branch(c, 4, 5));
            block(&mut f, vec![
                Inst::IBin(IOp::Mul, U64, row, a, n),
                Inst::IBin(IOp::Add, U64, idx, row, b),
                Inst::ICmp(Cond::Lt, false, c, idx, len),
            ], Term::Branch(c, 5, 6));
            block(&mut f, vec![], Term::Ret0);
            block(&mut f, vec![], Term::Unreachable);
            f.verify().unwrap();
            fold_ranges(&Default::default(), &mut f);
            assert_eq!(f.blocks.insts(4)[2], if checked { Inst::Iconst(c, 1) }
                else { Inst::ICmp(Cond::Lt, false, c, idx, len) });
            f.verify().unwrap();
        }
    }

    #[test]
    fn ranges_chunk_end_uses_the_same_dividend() {
        let [n, r, end, c, other] = [0, 1, 2, 3, 4].map(VReg);
        for x in [n, other] {
            let mut st = State::default();
            transfer(&mut st, Inst::IBinI(IOp::Rem, U64, r, x, 3));
            transfer(&mut st, Inst::IBin(IOp::Sub, U64, end, n, r));
            let bad = Inst::ICmp(Cond::Gt, false, c, end, n);
            assert_eq!(transfer(&mut st, bad.clone()), if x == n { Inst::Iconst(c, 0) } else { bad });
            assert_eq!(st.residue(end.0, 3), (x == n).then_some(0));
        }
    }

    #[test]
    fn ranges_transitive_stride_residue_and_nonzero_facts_expire() {
        let [x, y, z, w, c, aligned, r] = std::array::from_fn(|v| VReg(v as u32));
        let mut st = State::default();
        for (a, b, op) in [(x, y, Cond::Lt), (y, z, Cond::Le), (z, w, Cond::Le)] {
            transfer(&mut st, Inst::ICmp(op, false, c, a, b));
            refine(&mut st, c.0, true, ALL);
        }
        let check = Inst::ICmp(Cond::Lt, false, c, x, w);
        assert_eq!(transfer(&mut st, check.clone()), Inst::Iconst(c, 1));
        transfer(&mut st, Inst::Iconst(y, 0));
        assert_eq!(transfer(&mut st, check.clone()), check);
        transfer(&mut st, Inst::IBinI(IOp::And, U64, aligned, x, -4));
        let rem = Inst::IBinI(IOp::Rem, U64, r, aligned, 4);
        assert_eq!(transfer(&mut st, rem.clone()), Inst::Iconst(r, 0));
        let mut other = st.clone();
        transfer(&mut other, Inst::Mov(aligned, w));
        st = st.join(&other);
        assert_eq!(transfer(&mut st, rem.clone()), rem);
        transfer(&mut st, Inst::ICmpI(Cond::Ne, true, c, x, 0));
        refine(&mut st, c.0, true, ALL);
        assert_eq!(transfer(&mut st, Inst::ICmpI(Cond::Eq, false, c, x, 0)), Inst::Iconst(c, 0));
    }

    #[test]
    fn ranges_contract_inputs_are_scoped_to_one_pass_and_normal_calls() {
        let mut f = Func::new("contracts".into(), 0);
        let [x, len, index, pre, post] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, len]);
        let call = f.ops.call(Callee::Fn(7), [len], [index]);
        block(&mut f, vec![
            Inst::ICmp(Cond::Lt, false, pre, x, len),
            call,
            Inst::ICmp(Cond::Lt, false, post, index, len),
        ], Term::Branch(post, 1, 2));
        block(&mut f, vec![], Term::Ret0);
        block(&mut f, vec![], Term::Unreachable);
        let inputs = ContractInputs {
            verified_preconds: vec![RirPredicate::DiffLe { a: x.0, b: len.0, c: -1 }],
            call_contracts: vec![(7, vec![RirPredicate::DiffLe { a: 1, b: 0, c: -1 }].into())],
        };
        let mut off = relax_session::Options::default();
        off.opt.push("-contract".into());
        assert!(!fold_contract_ranges(&off, &mut f, &inputs));
        assert!(!fold_ranges(&Default::default(), &mut f));
        assert!(fold_contract_ranges(&Default::default(), &mut f, &inputs));
        assert_eq!(f.blocks.insts(0)[0], Inst::Iconst(pre, 1));
        assert_eq!(f.blocks.insts(0)[2], Inst::Iconst(post, 1));
        assert_ne!(f.used_features & IrFeature::ContractBounds.bit(), 0);
    }

    #[test]
    fn ranges_ensures_skip_unwind_and_overwritten_arguments() {
        let mut f = Func::new("invoke".into(), 0);
        let [arg, ret, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([arg]);
        let check = Inst::ICmpI(Cond::Ne, false, c, arg, 0);
        let call = f.ops.call(Callee::Fn(7), [arg], [ret]);
        block(&mut f, vec![call], Term::Invoke(1, 2));
        block(&mut f, vec![check.clone()], Term::Ret0);
        block(&mut f, vec![check.clone()], Term::Resume);
        let inputs = ContractInputs {
            call_contracts: vec![(7, vec![RirPredicate::NonZero { vreg: 0 }].into())],
            ..Default::default()
        };
        let mut alias = f.clone();
        alias.blocks.at_mut(0).set(0, alias.ops.call(Callee::Fn(7), [arg], [arg]));
        assert!(!fold_contract_ranges(&Default::default(), &mut alias, &inputs));
        assert!(fold_contract_ranges(&Default::default(), &mut f, &inputs));
        assert_eq!(f.blocks.insts(1)[0], Inst::Iconst(c, 1));
        assert_eq!(f.blocks.insts(2)[0], check);
    }

    #[test]
    fn int_to_float_requires_a_clear_sign_bit() {
        let (x, mask, src, dst) = (VReg(0), VReg(1), VReg(2), VReg(3));
        for wide in [false, true] {
            let mut st = State::default();
            let convert = |st: &mut State, v| transfer(st, Inst::Conv(Conv::IntToF(U64, wide), dst, v));
            let expected = |it| Inst::Conv(Conv::IntToF(it, wide), dst, src);
            assert_eq!(convert(&mut st, src), expected(U64));
            transfer(&mut st, Inst::IBinI(IOp::Rem, U64, src, x, 7));
            assert_eq!(convert(&mut st, src), expected(I64));
            st.rng.insert(x.0, R { lo: 0, hi: u64::MAX });
            transfer(&mut st, Inst::Iconst(mask, i64::MAX));
            transfer(&mut st, Inst::IBin(IOp::And, U64, src, x, mask));
            assert_eq!(convert(&mut st, src), expected(I64));
            transfer(&mut st, Inst::Iconst(src, i64::MIN));
            assert_eq!(convert(&mut st, src), expected(U64));
            st.rng.insert(src.0, R { lo: 0, hi: 1 << 63 });
            assert_eq!(convert(&mut st, src), expected(U64));
        }
    }

    #[test]
    fn int_to_float_uses_the_loop_bound() {
        let mut f = Func::new("counter".into(), 0);
        let (x, c, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::F64));
        let convert = |ty| Inst::Conv(Conv::IntToF(ty, true), d, x);
        for (insts, term) in [
            (vec![Inst::Iconst(x, 0)], Term::Jump(1)),
            (vec![Inst::ICmpI(Cond::Lt, false, c, x, 100)], Term::Branch(c, 2, 3)),
            (vec![convert(U64), Inst::IBinI(IOp::Add, U64, x, x, 1)], Term::Jump(1)),
            (vec![], Term::Ret0),
        ] {
            let b = f.block() as usize;
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        let mut opts = relax_session::Options::default();
        opts.opt.push("-inttof".into());
        fold_ranges(&opts, &mut f);
        assert_eq!(f.blocks.insts(2)[0], convert(U64));
        assert!(fold_ranges(&Default::default(), &mut f));
        f.verify().unwrap();
        assert_eq!(f.blocks.insts(2)[0], convert(I64));
    }

    /// makepad inspect `remarks`: `for x in 0..100 { check x < 128; check y < len }` -- the loop
    /// bound proves the first check (removed), nothing proves the second.
    #[test]
    fn ranges_remarks_tell_removed_checks_from_kept_ones() {
        use relax_backend::remark::{self, BceReason};
        let mut f = Func::new("checks".into(), 0);
        let [y, len, x, c, c2, c3] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([y, len]);
        for (insts, term) in [
            (vec![(Inst::Iconst(x, 0), 0x2f)], Term::Jump(1)),
            (vec![(Inst::ICmpI(Cond::Lt, false, c, x, 100), 0x30)], Term::Branch(c, 2, 6)),
            (vec![(Inst::ICmpI(Cond::Lt, false, c2, x, 128), 0x31)], Term::Branch(c2, 3, 5)),
            (vec![(Inst::ICmp(Cond::Lt, false, c3, y, len), 0x32)], Term::Branch(c3, 4, 5)),
            (vec![(Inst::IBinI(IOp::Add, U64, x, x, 1), 0x33)], Term::Jump(1)),
            (vec![], Term::Unreachable),
            (vec![], Term::Ret0),
        ] {
            let b = f.block() as usize;
            let mut b = f.blocks.at_mut(b);
            for (i, p) in insts { b.push(i, p); }
            b.term = term;
        }
        f.verify().unwrap();
        let rk = remark::begin();
        fold_ranges(&Default::default(), &mut f);
        f.verify().unwrap();
        let got: Vec<_> = remark::take(rk).bce.iter().map(|r| (r.pos, r.loop_pos, r.reason)).collect();
        assert_eq!(got, [(0x31, 0x30, BceReason::Eliminated), (0x32, 0x30, BceReason::UnprovenRange)]);
    }

    #[test]
    fn flow_keeps_diamond_order_and_ignores_dead_cycles() {
        let mut f = Func::new("diamond".into(), 0);
        let c = f.vreg(Cls::I);
        for term in [
            Term::Branch(c, 1, 2), Term::Jump(3), Term::Jump(3),
            Term::Branch(c, 4, 4), Term::Ret0, Term::Jump(5),
        ] {
            let b = f.block();
            f.blocks[b as usize].term = term;
        }
        let (mut a, mut bufs) = (FuncAnalysis::new(), FlowBufs::default());
        let flow = Flow::new(&f, &mut a, &mut bufs, true);
        assert_eq!(flow.rpo, [0, 1, 2, 3, 4]);
        assert_eq!(flow.preds[3], [1, 2]);
        assert_eq!(flow.preds[4], [3]);
        assert!(flow.dom.is_empty());
        assert!(flow.nuse.is_empty());
        f.blocks[3].term = Term::Branch(c, 3, 4);
        assert_eq!(Flow::new(&f, &mut FuncAnalysis::new(), &mut bufs, true).dom[3].idom, 0);
    }

    #[test]
    fn range_facts_cross_single_predecessor_chain() {
        let mut f = Func::new("linear".into(), 0);
        let (x, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        for (inst, term) in [
            (Inst::Iconst(x, 3), Term::Jump(1)),
            (Inst::IBinI(IOp::Add, U64, x, x, 1), Term::Jump(2)),
            (Inst::ICmpI(Cond::Lt, false, c, x, 5), Term::Ret1(c)),
        ] {
            let b = f.block();
            let mut block = f.blocks.at_mut(b as usize);
            block.push(inst, 0);
            block.term = term;
        }
        f.push_ret(Cls::I);
        f.verify().unwrap();
        assert!(fold_ranges(&Default::default(), &mut f));
        f.verify().unwrap();
        assert!(matches!(f.blocks.insts(2)[0], Inst::Iconst(v, 1) if v == c));
    }

    #[test]
    fn decide_intervals() {
        let a = R { lo: 0, hi: 32767 };
        assert_eq!(decide(Cond::Lt, false, a, konst(33026)), Some(true));
        assert_eq!(decide(Cond::Ge, false, a, konst(33026)), Some(false));
        assert_eq!(decide(Cond::Lt, false, a, konst(100)), None);
        assert_eq!(decide(Cond::Eq, false, a, konst(40000)), Some(false));
        // signed compares only of natural intervals
        assert_eq!(decide(Cond::Lt, true, R { lo: 0, hi: u64::MAX }, konst(3)), None);
    }

    #[test]
    fn narrowing_requires_a_representable_source() {
        let (src, dst) = (VReg(0), VReg(1));
        for (signed, hi, keep_value) in [(true, 1, true), (true, 127, true), (true, 128, false), (false, 255, true), (false, 256, false)] {
            let mut state = State::default();
            state.rng.insert(src.0, R { lo: 0, hi });
            let mut i = Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed }), dst, src);
            assert_eq!(step(&OpPool::default(), &mut state, &mut i, &[], &[], ALL, None, &mut Vec::new(), None), keep_value);
            assert_eq!(matches!(i, Inst::Mov(d, s) if d == dst && s == src), keep_value);
        }
        // (x + y) - x recovers only as many bits as the subtraction keeps.
        // An in-place conversion must discard y's old facts; a self-move preserves them.
        let sum = VReg(2);
        for signed in [false, true] {
            let ty = IntTy { bits: 8, signed };
            let mut st = State::default();
            transfer(&mut st, Inst::Iconst(dst, 255));
            transfer(&mut st, Inst::IBin(IOp::Add, U64, sum, src, dst));
            let sub = transfer(&mut st, Inst::IBin(IOp::Sub, ty, dst, sum, src));
            if signed {
                assert!(matches!(sub, Inst::Conv(Conv::IntToInt(t), d, s) if t == ty && d == dst && s == dst));
                assert_eq!(st.get(dst.0), None, "255 becomes -1");
                assert!(st.sums.is_empty());
            } else {
                assert!(matches!(sub, Inst::Mov(d, s) if d == dst && s == dst));
                assert_eq!(st.get(dst.0), Some(konst(255)));
                assert_eq!(st.sums.len(), 1);
            }
        }
        let mut st = State::default();
        let byte = IntTy { bits: 8, signed: false };
        transfer(&mut st, Inst::Iconst(dst, 256));
        transfer(&mut st, Inst::IBin(IOp::Add, byte, sum, src, dst));
        let cmp = VReg(3);
        transfer(&mut st, Inst::ICmp(Cond::Lt, false, cmp, sum, src));
        refine(&mut st, cmp.0, false, ALL);
        assert!(!st.sums[0].exact, "narrow sum >= src cannot bound the full other addend");
        let sub = transfer(&mut st, Inst::IBin(IOp::Sub, U64, dst, sum, src));
        assert!(matches!(sub, Inst::IBin(IOp::Sub, ..)), "the add lost upper bits needed by the sub");
    }

    #[test]
    fn copy_within_bounds_through_min_and_register_updates() {
        let [orig, off, request, limit, cmp, start, len, end, saved] = std::array::from_fn(|i| VReg(i as u32));
        let mut st = State::default();
        transfer(&mut st, Inst::ICmp(Cond::Gt, false, cmp, orig, limit));
        refine(&mut st, cmp.0, false, ALL);
        transfer(&mut st, Inst::ICmp(Cond::Lt, false, cmp, orig, off));
        refine(&mut st, cmp.0, false, ALL);
        transfer(&mut st, Inst::IBin(IOp::Sub, U64, start, orig, off));
        transfer(&mut st, Inst::ICmp(Cond::Lt, false, cmp, request, off));
        transfer(&mut st, Inst::Sel(len, cmp, request, off));
        transfer(&mut st, Inst::Mov(saved, off));
        transfer(&mut st, Inst::Iconst(off, 0));
        // The saved offset still ties min(request, saved) to orig - saved.
        transfer(&mut st, Inst::IBin(IOp::Add, U64, end, len, start));
        for max in [orig, limit] {
            let folded = transfer(&mut st, Inst::ICmp(Cond::Gt, false, cmp, end, max));
            assert!(matches!(folded, Inst::Iconst(_, 0)), "end <= {max:?}");
        }
        let mut other_edge = st.clone();
        transfer(&mut other_edge, Inst::Iconst(saved, 7));
        assert!(st.clone().join(&other_edge).diffs.is_empty(), "old difference is unavailable at the join");
        st.keep_outside(|v| v != len.0);
        assert!(st.sums.is_empty(), "loop defines an addend");
        assert_eq!(st.diffs.len(), 1, "the loop-invariant difference survives");
    }

    #[test]
    fn arith_no_wrap() {
        let m = R { lo: 0, hi: 32767 };
        assert_eq!(arith(IOp::Add, U64, m, R { lo: 1, hi: 258 }), Some(R { lo: 1, hi: 33025 }));
        assert_eq!(arith(IOp::Sub, U64, R { lo: 1, hi: 33025 }, konst(1)), Some(R { lo: 0, hi: 33024 }));
        // u8 + u8 may wrap at 8 bits: no interval
        assert_eq!(arith(IOp::Add, IntTy { bits: 8, signed: false }, R { lo: 0, hi: 200 }, R { lo: 0, hi: 100 }), None);
        // sub that may go below zero: none
        assert_eq!(arith(IOp::Sub, U64, R { lo: 0, hi: 5 }, konst(1)), None);
    }

    #[test]
    fn shr_by_the_width_gives_no_interval() {
        // Why: the backends mask an immediate shift count to the type's width, so `u32 >> 32`
        // is the value unshifted, not zero: a count of the width or more bounds nothing.
        let t32 = IntTy { bits: 32, signed: false };
        let all = R { lo: 0, hi: u32::MAX as u64 };
        assert_eq!(arith(IOp::Shr, t32, all, konst(31)), Some(R { lo: 0, hi: 1 }));
        assert_eq!(arith(IOp::Shr, t32, all, konst(32)), None, "a known operand shifted by the width");
        assert_eq!(arith(IOp::Shr, U64, R { lo: 0, hi: u64::MAX }, konst(63)), Some(R { lo: 0, hi: 1 }));
        // (an operand nothing is known of: the type's own bound, shifted)
        let st = State::default();
        let shr = |it: IntTy, k: i64| def_range(&st, &Inst::IBinI(IOp::Shr, it, VReg(1), VReg(0), k), ALL);
        assert_eq!(shr(t32, 31), Some(R { lo: 0, hi: 1 }));
        assert_eq!(shr(t32, 32), None, "an unknown operand shifted by the width");
        assert_eq!(shr(IntTy { bits: 8, signed: false }, 8), None);
        assert_eq!(shr(U64, 63), Some(R { lo: 0, hi: 1 }));
    }

    #[test]
    fn offset_orders() {
        // i in [1, ..], i < n known: i - 1 < n (x = s + k, k < 0, no wrap)
        let mut st = State::default();
        st.rng.insert(1, R { lo: 1, hi: u32::MAX as u64 - 1 });
        st.rel.push((Cond::Lt, false, 1, Opnd::V(2)));
        st.lin.push((3, 1, -1, 32));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 3, Opnd::V(2), ALL), Some(true));
        assert_eq!(decide_rel(&st, Cond::Ge, false, 3, Opnd::V(2), ALL), Some(false));
        // i - 2 may wrap when i may be 1: nothing
        st.lin.push((4, 1, -2, 32));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 4, Opnd::V(2), ALL), None);
        // i <= n only: i - 1 < n, but i itself not
        let mut st = State::default();
        st.rng.insert(1, R { lo: 1, hi: 100 });
        st.rel.push((Cond::Le, false, 1, Opnd::V(2)));
        st.lin.push((3, 1, -1, 64));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 3, Opnd::V(2), ALL), Some(true));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 1, Opnd::V(2), ALL), None);
        // x < t, y = t + 1 (no wrap): x < y; with t possibly at the top of its type: nothing
        let mut st = State::default();
        st.rng.insert(5, R { lo: 0, hi: 1000 });
        st.rel.push((Cond::Lt, false, 6, Opnd::V(5)));
        st.lin.push((7, 5, 1, 32));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 6, Opnd::V(7), ALL), Some(true));
        st.rng.insert(5, R { lo: 0, hi: u32::MAX as u64 });
        assert_eq!(decide_rel(&st, Cond::Lt, false, 6, Opnd::V(7), ALL), None);
    }

    #[test]
    fn ranges_bce_eliminates_bounds_check_from_call_return_range() {
        // Why: an index a callee in another crate returns (not inlined) kept its bounds check in
        // the caller, though every return of the callee lies below the length. The callee's
        // summary carries its return range; the compare against the length is then decided.
        // `fold`: whether `idx < 8` after `idx = callee()` became a constant, with this summary.
        let fold = |summary: Option<IpSummary>, opt: &[&str]| -> Option<i64> {
            let mut f = Func::new("call_range".into(), 0);
            let (idx, c, one, zero) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            f.blocks.at_mut(b0 as usize).replace(&vec![f.ops.call(Callee::Fn(7), [], [idx]), Inst::ICmpI(Cond::Lt, false, c, idx, 8)], &vec![40, 0]);
            f.blocks[b0 as usize].term = Term::Branch(c, b1, b2);
            f.blocks.at_mut(b1 as usize).set_insts(vec![Inst::Iconst(one, 1)], 0);
            f.blocks[b1 as usize].term = Term::Ret1(one);
            f.blocks.at_mut(b2 as usize).set_insts(vec![Inst::Iconst(zero, 0)], 0);
            f.blocks[b2 as usize].term = Term::Ret1(zero);
            f.aux_mut().call_summaries = summary.map(|s| (7, s)).into_iter().collect();
            f.verify().unwrap();
            let mut options = relax_session::Options::default();
            options.opt = opt.iter().map(|t| t.to_string()).collect();
            let changed = fold_ranges(&options, &mut f);
            f.verify().unwrap();
            let k = f.blocks.insts(b0 as usize).iter().find_map(|i| match i {
                Inst::Iconst(d, k) if *d == c => Some(*k),
                _ => None,
            });
            assert_eq!(changed, k.is_some(), "the pass reports the fold");
            k
        };
        let ranged = |lo, hi| IpSummary { flags: IP_VALID | IP_HAS_RANGE, ret_bytes: 8, ret_lo: lo, ret_hi: hi, ..IpSummary::UNKNOWN };
        assert_eq!(fold(Some(ranged(0, 7)), &[]), Some(1), "a result in [0, 7] is below 8: the check goes");
        assert_eq!(fold(Some(ranged(8, 20)), &[]), Some(0), "a result in [8, 20] never is");
        assert_eq!(fold(Some(ranged(0, 8)), &[]), None, "a result that may be 8 keeps its check");
        assert_eq!(fold(None, &[]), None, "no summary, no fact");
        assert_eq!(fold(Some(IpSummary { flags: IP_VALID | IP_PURE, ..IpSummary::UNKNOWN }), &[]), None, "a summary without a range says nothing of the result");
        assert_eq!(fold(Some(ranged(0, 7)), &["-ipsummary"]), None, "RELAX_OPT=-ipsummary: the summary is not read");
    }

    #[test]
    fn bounds() {
        assert_eq!(bound(Cond::Lt, false, 258), Some(R { lo: 0, hi: 257 }));
        assert_eq!(bound(Cond::Lt, true, 3), None);
        assert_eq!(bound_with(Cond::Lt, true, 3, Some(R { lo: 0, hi: 10 })), Some(R { lo: 0, hi: 2 }));
    }

    /// The thread's kept scratch, left where it was.
    fn with_kept<T>(f: impl FnOnce(&mut RangesScratch) -> T) -> Option<T> {
        RANGES_SCRATCH.with(|c| {
            let mut s = c.take()?;
            let r = f(&mut s);
            c.set(Some(s));
            Some(r)
        })
    }

    /// Every buffer a thread keeps, as (address, bytes); the pooled states' sorted.
    fn buffers(s: &RangesScratch) -> Vec<(usize, usize)> {
        fn of<T>(v: &Vec<T>) -> (usize, usize) {
            (v.as_ptr() as usize, v.capacity().saturating_mul(std::mem::size_of::<T>()))
        }
        fn map<T>(m: &EpochMap<T>) -> [(usize, usize); 2] {
            [of(&m.vals), of(&m.epoch)]
        }
        let (w, r) = (&s.flow, &s.run);
        let mut states: Vec<_> = r.pool.free.iter().flat_map(|s| {
            [of(&s.rng.0), of(&s.cmp), of(&s.lin), of(&s.rel), of(&s.le), of(&s.sums), of(&s.diffs), of(&s.facts)]
        }).filter(|b| b.1 != 0).collect();
        states.sort_unstable();
        let mut all = vec![
            (s as *const RangesScratch as usize, std::mem::size_of::<RangesScratch>()),
            of(&w.rpo), of(&w.order), of(&w.stack), of(&w.marks), of(&w.nuse),
            of(&s.sums), of(&s.res), of(&s.off.entries), of(&s.undo),
            of(&r.pool.free), of(&r.edges.entries), of(&r.edges.states), of(&r.edges.free_slots),
            of(&r.hyps), of(&r.hyp_backs), of(&r.members), of(&r.back), of(&r.work), of(&r.ups), of(&r.downs),
            of(&r.copies), of(&r.steps), of(&r.copied_iv), of(&r.add), of(&r.tops), of(&r.from), of(&r.bounded),
            of(&r.cands), of(&r.copied), of(&r.plan),
        ];
        for m in [map(&r.seen), map(&r.in_loop), map(&r.ivk), map(&r.ivdown), map(&r.loop_defs), map(&r.derived), map(&r.test_hi)] { all.extend(m); }
        all.extend(states);
        all
    }

    /// A join that one of its edges decides: threaded.
    fn threaded() -> Func {
        let mut f = Func::new("threaded".into(), 0);
        let [x, y, c, v] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, y]);
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, x, 4)], Term::Branch(c, 1, 2));
        block(&mut f, vec![Inst::Iconst(v, 3)], Term::Jump(3));
        block(&mut f, vec![Inst::Mov(v, y)], Term::Jump(3));
        block(&mut f, vec![Inst::ICmpI(Cond::Eq, false, c, v, 3)], Term::Branch(c, 4, 5));
        block(&mut f, vec![], Term::Ret0);
        block(&mut f, vec![], Term::Unreachable);
        f
    }

    /// A switch whose table lists a target twice, its arms joined.
    fn switched() -> Func {
        let mut f = Func::new("switched".into(), 0);
        let [x, y, c, v] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, y]);
        let mut table = SwitchTable::new(0, vec![1, 2, 1], 3);
        table.succ = vec![1, 2, 1, 1, 3];
        let table = f.ops.new_switch(table);
        block(&mut f, vec![Inst::IBinI(IOp::And, U64, v, y, 7)], Term::Switch(x, table));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, v, 8)], Term::Branch(c, 4, 5));
        block(&mut f, vec![Inst::Iconst(v, 9)], Term::Jump(4));
        block(&mut f, vec![Inst::Iconst(v, 10)], Term::Jump(4));
        block(&mut f, vec![Inst::ICmpI(Cond::Le, false, c, v, 10)], Term::Branch(c, 6, 5));
        block(&mut f, vec![], Term::Unreachable);
        block(&mut f, vec![], Term::Ret0);
        f
    }

    /// `down` counts to zero around an inner loop counting up to it; the inner test comes after
    /// the step, so its first hypothesis fails and a weaker one is tried.
    fn nested() -> Func {
        let mut f = Func::new("nested".into(), 0);
        let [n, len, i, t, j, c, q] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([n, len]);
        block(&mut f, vec![Inst::IBinI(IOp::And, U64, q, n, 255), Inst::Mov(j, q)], Term::Jump(1));
        block(&mut f, vec![Inst::ICmpI(Cond::Ne, false, c, j, 0), Inst::Iconst(i, 0)], Term::Branch(c, 2, 5));
        block(&mut f, vec![
            Inst::Mov(t, i),
            Inst::IBinI(IOp::Add, U64, i, i, 1),
            Inst::ICmp(Cond::Lt, false, c, t, q),
        ], Term::Branch(c, 3, 4));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, t, 255)], Term::Branch(c, 2, 6));
        block(&mut f, vec![Inst::IBinI(IOp::Sub, U64, j, j, 1), Inst::ICmp(Cond::Lt, false, c, j, q)], Term::Branch(c, 1, 6));
        block(&mut f, vec![], Term::Ret0);
        block(&mut f, vec![], Term::Unreachable);
        f
    }

    /// A switch over `arms` targets that meet again; no edge has a fact.
    fn wide(arms: u32) -> Func {
        let mut f = Func::new("wide".into(), 0);
        let c = f.vreg(Cls::I);
        f.set_params([c]);
        let table = f.ops.new_switch(SwitchTable::new(0, (1..=arms).collect(), arms + 1));
        block(&mut f, vec![], Term::Switch(c, table));
        for _ in 0..arms { block(&mut f, vec![], Term::Jump(arms + 1)); }
        block(&mut f, vec![], Term::Ret0);
        f
    }

    fn bodies() -> Vec<Func> {
        let fixtures = crate::pass_oracle_tests::all_fixtures().into_iter().chain((0..48).map(crate::pass_oracle_tests::random_fixture));
        [threaded(), switched(), nested()].into_iter().chain(fixtures.map(|x| x.func)).collect()
    }

    #[test]
    fn scratch_from_other_functions_changes_no_result() {
        let fold = |f: &Func| {
            let mut g = f.clone();
            let changed = fold_ranges(&Default::default(), &mut g);
            g.verify().unwrap();
            (changed, g.blocks.len(), g.dump())
        };
        let bodies = bodies();
        let fresh: Vec<_> = bodies.iter().map(|f| {
            RANGES_SCRATCH.with(|c| c.take());
            fold(f)
        }).collect();
        assert!(fresh[0].1 > bodies[0].blocks.len(), "the join is threaded");
        assert!(fresh[1].0 && fresh[2].0);
        let n = bodies.len();
        for order in [(0..n).collect::<Vec<_>>(), (0..n).rev().collect(), (0..n).map(|k| k * 7 % n).collect()] {
            for k in order { assert!(fold(&bodies[k]) == fresh[k], "{}", bodies[k].name()); }
        }
        // stamps about to wrap
        with_kept(|s| {
            let r = &mut s.run;
            for cur in [&mut r.seen.cur, &mut r.in_loop.cur, &mut r.ivk.cur, &mut r.ivdown.cur, &mut r.loop_defs.cur, &mut r.derived.cur, &mut r.test_hi.cur] {
                *cur = u32::MAX - 1;
            }
        }).unwrap();
        for k in 0..n { assert!(fold(&bodies[k]) == fresh[k], "{}", bodies[k].name()); }
    }

    #[test]
    fn warm_folds_keep_every_buffer() {
        let bodies = bodies();
        let all = || for f in &bodies { fold_ranges(&Default::default(), &mut f.clone()); };
        // (which state has room for which list settles with the order they are reused in)
        for _ in 0..16 { all(); }
        let before = with_kept(|s| (s.run.pool.minted, buffers(s))).unwrap();
        for _ in 0..4 { all(); }
        assert!(before == with_kept(|s| (s.run.pool.minted, buffers(s))).unwrap());
        assert!(before.0 <= MAX_POOLED_STATES, "{} states made", before.0);
    }

    #[test]
    fn kept_scratch_holds_no_arena_block_and_little_memory() {
        use std::alloc::GlobalAlloc;
        // what the checks below rely on
        let layout = std::alloc::Layout::from_size_align(64, 8).unwrap();
        if zone_alloc::compiler_arena_enabled() && cfg!(any(target_os = "macos", target_os = "linux")) {
            let _phase = zone_alloc::compiler();
            // SAFETY: a nonzero layout; the block goes back to the allocator that made it.
            unsafe {
                let p = zone_alloc::RelaxAlloc.alloc(layout);
                assert!(arena_owns(p));
                zone_alloc::RelaxAlloc.dealloc(p, layout);
            }
        }
        let check = || with_kept(|s| {
            let held = buffers(s);
            assert!(held.iter().all(|b| b.1 == 0 || !arena_owns(b.0 as *const u8)));
            let bytes = held.iter().map(|b| b.1).sum::<usize>();
            assert!(bytes <= MAX_RETAIN_BYTES);
            assert!(s.run.pool.free.len() <= MAX_POOLED_STATES);
            bytes
        });
        let _phase = zone_alloc::compiler();
        for f in bodies() { fold_ranges(&Default::default(), &mut f.clone()); }
        assert!(check().is_some());
        // more live states than a thread keeps, none with a fact: no list of theirs has storage
        RANGES_SCRATCH.with(|c| c.take());
        fold_ranges(&Default::default(), &mut wide(4096));
        assert!(check().is_some());
        with_kept(|s| {
            assert!(s.run.pool.minted >= 4096);
            assert_eq!(s.run.pool.free.len(), MAX_POOLED_STATES);
            assert!(s.run.pool.free.iter_mut().all(|s| s.keep() == 0));
        }).unwrap();
        // states left on edges fill the pool up, and it does not grow for the others
        for pooled in [0, 5, 40] {
            RANGES_SCRATCH.with(|c| c.take());
            let mut guard = ScratchGuard::take();
            let RunScratch { pool, edges, .. } = &mut guard.get().run;
            for _ in 0..pooled { pool.give(State::default()); }
            let room = pool.free.capacity();
            edges.reset(4, pool);
            for to in 0..200 { edges.insert(0, to, State::default(), pool); }
            drop(guard);
            assert_eq!(with_kept(|s| (s.run.pool.free.len(), s.run.pool.free.capacity())), Some((MAX_POOLED_STATES, room)));
        }
        // exactly the limit, the box included, is kept; one entry more is not
        for over in [0, 1] {
            RANGES_SCRATCH.with(|c| c.take());
            let mut guard = ScratchGuard::take();
            let s = guard.get();
            s.run.members = Vec::new();
            let rest: usize = buffers(s).iter().map(|b| b.1).sum();
            assert_eq!(rest % 4, 0);
            zone_alloc::kept_with(|| s.run.members.reserve_exact((MAX_RETAIN_BYTES - rest) / 4 + over));
            drop(guard);
            assert_eq!(check(), (over == 0).then_some(MAX_RETAIN_BYTES));
        }
        // one buffer over the limit goes alone; many under it, over it together, take the rest along
        let mut guard = ScratchGuard::take();
        guard.get().undo.reserve(MAX_RETAIN_BYTES / std::mem::size_of::<Inst>());
        drop(guard);
        assert!(check().is_some());
        assert_eq!(with_kept(|s| s.undo.capacity()), Some(0));
        let mut guard = ScratchGuard::take();
        let s = &mut guard.get().run;
        for v in [&mut s.members, &mut s.back, &mut s.work, &mut s.ups, &mut s.downs] { v.reserve(MAX_RETAIN_BYTES / 16); }
        drop(guard);
        assert!(check().is_none());
        // and the pooled states' lists count too
        let mut guard = ScratchGuard::take();
        for _ in 0..5 {
            let mut st = State::default();
            zone_alloc::kept_with(|| st.facts.reserve(MAX_RETAIN_BYTES / 4 / std::mem::size_of::<Fact>()));
            guard.get().run.pool.give(st);
        }
        drop(guard);
        assert!(check().is_none());
        // an unwind keeps nothing
        fold_ranges(&Default::default(), &mut threaded());
        assert!(check().is_some());
        let unwound = std::panic::catch_unwind(|| {
            let _guard = ScratchGuard::take();
            std::panic::resume_unwind(Box::new(()));
        });
        assert!(unwound.is_err() && check().is_none());
    }

    /// A fold in the run phase of a thread inside a program's domain: that heap ends before the
    /// thread does, so the thread's kept scratch is neither used nor replaced.
    #[test]
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows))]
    fn a_fold_in_the_run_phase_keeps_no_scratch() {
        use zone_alloc::domain;
        if !zone_alloc::compiler_arena_enabled() { return; }
        // SAFETY: no program allocator and no statics, so nothing is required of them.
        let heap = unsafe { domain::DomainHeap::new(None, (0, 0)) }.unwrap();
        let in_run = |f: &mut dyn FnMut()| {
            let outer = domain::current();
            // SAFETY: `heap` outlives the scope, and this thread leaves it below.
            unsafe { domain::enter(&*heap) };
            {
                let _run = relax_session::phase::run();
                assert!(relax_session::phase::in_run());
                f();
            }
            // SAFETY: the heap `current` named, still alive.
            unsafe { domain::restore(outer) };
        };
        let fold = || for f in bodies() { fold_ranges(&Default::default(), &mut f.clone()); };
        // (what the process sets up once is not made in the domain)
        fold();
        RANGES_SCRATCH.with(|c| c.take());
        in_run(&mut || fold());
        assert!(with_kept(|_| ()).is_none(), "nothing is published");
        fold();
        let before = with_kept(|s| buffers(s)).unwrap();
        in_run(&mut || fold());
        let after = with_kept(|s| buffers(s)).unwrap();
        assert!(before == after, "the kept scratch stays as it was");
        assert!(after.iter().all(|b| b.1 == 0 || heap.ranges().all(|(at, n)| b.0.wrapping_sub(at) >= n)));
    }

    #[test]
    fn related_registers_past_the_inline_ones() {
        for n in [3, 15, 16, 17, 45] {
            let mut st = State::default();
            for d in 1..=n { st.lin.push((d, 0, 0, 64)); }
            assert_eq!(*same_as(&st, 0), (0..=n).collect::<Vec<_>>());
            let mut st = State::default();
            for d in 1..=n { st.le.push((false, 0, d)); }
            assert_eq!(*above(&st, false, 0), (0..=n).collect::<Vec<_>>());
        }
    }

    #[test]
    fn kill_renames_to_a_copy_in_place() {
        let mut st = State::default();
        // 9 is a copy of 1: its facts take 9's name, in order, each once
        st.lin.extend([(2, 1, 4, 64), (9, 1, 0, 64), (2, 9, 4, 64), (3, 2, 1, 64), (1, 4, 0, 64)]);
        st.rel.extend([(Cond::Lt, false, 1, Opnd::V(5)), (Cond::Le, false, 1, Opnd::V(9)), (Cond::Lt, false, 9, Opnd::V(5)), (Cond::Ne, true, 6, Opnd::V(1))]);
        let at = (st.lin.as_ptr(), st.rel.as_ptr());
        st.kill(1);
        assert_eq!(st.lin, [(2, 9, 4, 64), (3, 2, 1, 64), (9, 4, 0, 64)]);
        assert!(st.rel == [(Cond::Lt, false, 9, Opnd::V(5)), (Cond::Ne, true, 6, Opnd::V(9))]);
        assert_eq!(at, (st.lin.as_ptr(), st.rel.as_ptr()));
    }

    /// The edge and hypothesis tables against maps, over random inserts, overwrites and removals.
    #[test]
    fn tables_hold_what_maps_hold() {
        let mut seed = 1u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) % n) as u32
        };
        let (mut edges, mut pool, mut map) = (EdgeTable::default(), StatePool::default(), std::collections::BTreeMap::new());
        let held = |s: Option<&State>| s.map(|s| s.constant(0).unwrap());
        assert!(edges.get(0, 0).is_none() && edges.remove(0, 0).is_none());
        for round in 0..3 {
            edges.reset(4, &mut pool);
            map.clear();
            for k in 0..6000u64 {
                // (a full table, then a nearly empty one)
                let (a, b, grow) = (next(20), next(20), if k / 1000 % 2 == 0 { 7 } else { 3 });
                if next(10) < grow {
                    let mut st = pool.take();
                    st.narrow(0, konst(k as i64));
                    edges.insert(a, b, st, &mut pool);
                    map.insert((a, b), k);
                } else {
                    let old = edges.remove(a, b);
                    assert_eq!(held(old.as_ref()), map.remove(&(a, b)));
                    if let Some(s) = old { pool.give(s); }
                }
                assert_eq!(edges.len, map.len());
                assert_eq!(pool.free.len() + map.len(), pool.minted, "no state is lost");
                let (a, b) = (next(20), next(20));
                assert_eq!(held(edges.get(a, b)), map.get(&(a, b)).copied());
            }
            for a in 0..20 { for b in 0..20 { assert_eq!(held(edges.get(a, b)), map.get(&(a, b)).copied(), "round {round}"); } }
            assert!(edges.states.len() <= 400, "slots are used again");
        }
        let (mut off, mut map) = (HypMap::default(), std::collections::BTreeMap::new());
        for _ in 0..3 {
            for _ in 0..500 {
                let key = (next(6), next(6), if next(2) == 0 { NONE } else { next(6) });
                let level = [IvBound::NoWrap, IvBound::TypeMax, IvBound::Disabled][next(3) as usize];
                off.insert(key, level);
                map.insert(key, level);
                let key = (next(6), next(6), NONE);
                assert!(off.get(key) == map.get(&key).copied());
            }
            assert_eq!(off.len, map.len());
            off.clear();
            map.clear();
            assert!(off.get((0, 0, NONE)).is_none());
        }
    }

    #[test]
    fn epoch_map_entries_end_when_the_stamp_wraps() {
        let mut m = EpochMap::default();
        m.insert(3, 30);
        m.cur = u32::MAX;
        assert_eq!(m.get(3), None);
        assert_eq!(m.insert(5, 50), None);
        m.clear();
        assert_eq!((m.cur, m.get(3), m.get(5)), (1, None, None), "stamp 1 is not the first one's");
        assert_eq!(*m.or_insert(200, 7), 7);
        assert_eq!((m.insert(200, 8), m.get(200)), (Some(7), Some(&8)));
        m.remove(200);
        assert!(!m.contains(200));
    }
}
