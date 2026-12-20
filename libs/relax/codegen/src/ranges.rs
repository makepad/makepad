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
//!   rounds, then none).
//! A non-negative dividend makes a signed division / remainder by 2^k (expanded by
//! `div_by_const` into a sign-bias sequence) a plain shift / mask: `(i % 1024) as f32` over
//! `0..n` is one `and`, as rustc's.
//! A compare the facts decide becomes a constant (`simplify` then folds its branch), and
//! `d = (b + k) - b` becomes `k`. rustc's LLVM removes these checks the same way (correlated
//! value propagation + instcombine); without it every masked index into a fixed array keeps its
//! bounds check (deflate: four per hash-chain probe). RELAX_NO_RANGES=1 turns it off.
use relax_backend::analysis::{FuncAnalysis, PassMut};
use relax_backend::regalloc::for_defs;
use relax_backend::rir::*;
use relax_base::range_domain::{Congruence, Interval, RangeState, VarId};
/// Maps keyed by vreg numbers and block pairs: a multiply-rotate hash (SipHash's per-key cost
/// showed in O3 profiles: State is cloned and rebuilt per edge)
type HashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<VHash>>;

#[derive(Default)]
struct VHash(u64);

impl std::hash::Hasher for VHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(*b as u64);
        }
    }
    fn write_u32(&mut self, x: u32) {
        self.write_u64(x as u64);
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct R {
    lo: u64,
    hi: u64,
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

#[derive(Clone, Default)]
struct State {
    /// known intervals
    rng: HashMap<u32, R>,
    /// d = (x cond y) of the compare that last defined d
    cmp: Vec<(u32, Cond, bool, u32, Opnd)>,
    /// d = x + k exactly (mod 2^bits of its type; `wide`: 64-bit, or no wrap shown)
    lin: Vec<(u32, u32, i64, u8)>,
    /// x cond y known true (from branch edges)
    rel: Vec<(Cond, bool, u32, Opnd)>,
    /// d <= x (signed?, d, x): d is a select of two values and a compare of them, `min(x, y)`
    le: Vec<(bool, u32, u32)>,
    sums: Vec<Arithmetic>,
    diffs: Vec<Arithmetic>,
    facts: Vec<Fact>,
}

impl State {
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
            let mut lin: Vec<(u32, u32, i64, u8)> = Vec::new();
            for &(d, x, k, b) in &self.lin {
                let e = (sub(d), sub(x), k, b);
                if e.0 != e.1 && !lin.contains(&e) {
                    lin.push(e);
                }
            }
            self.lin = lin;
            let mut rel: Vec<(Cond, bool, u32, Opnd)> = Vec::new();
            for &(c, sg, x, y) in &self.rel {
                let e = (c, sg, sub(x), subo(y));
                if Opnd::V(e.2) != e.3 && !rel.contains(&e) {
                    rel.push(e);
                }
            }
            self.rel = rel;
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
            if let Some(r) = self.rng.get(&v).copied() {
                self.narrow(w, r);
            }
        }
        self.rng.remove(&v);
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
        self.rng.get(&v).copied()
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
        self.rng.retain(|v, a| {
            let Some(b) = o.rng.get(v) else { return false };
            a.lo = a.lo.min(b.lo);
            a.hi = a.hi.max(b.hi);
            true
        });
        intersect(&mut self.cmp, &o.cmp);
        intersect(&mut self.lin, &o.lin);
        intersect(&mut self.rel, &o.rel);
        intersect(&mut self.le, &o.le);
        intersect(&mut self.sums, &o.sums);
        intersect(&mut self.diffs, &o.diffs);
        intersect(&mut self.facts, &o.facts);
        self
    }
    /// only facts on vregs outside `defd` (a loop's header: the facts its body cannot change)
    fn keep_outside(&mut self, defd: &[bool]) {
        let out = |v: u32| !defd.get(v as usize).copied().unwrap_or(false);
        let opo = |o: &Opnd| match o {
            Opnd::V(v) => out(*v),
            Opnd::K(_) => true,
        };
        self.rng.retain(|v, _| out(*v));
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
fn refine(st: &mut State, c: u32, taken: bool, rangemath: bool) {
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
            let (ax, ay) = (st.get(x), st.get(yv));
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
            !st.rng.get(&other).is_some_and(|r| r.hi < (1u64 << sum.bits)) { continue; }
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
    let mut work: Vec<(u32, u8)> = vec![(x, 0)];
    let mut seen: Vec<u32> = vec![x];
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

/// The interval of a definition's result, from the state before it.
fn def_range(st: &State, i: &Inst) -> Option<R> {
    let g = |v: VReg| st.get(v.0);
    match i {
        Inst::Iconst(_, k) => Some(konst(*k)),
        Inst::Mov(_, s) => g(*s),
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
        Inst::Sel(_, _, a, b) => {
            let (ra, rb) = (g(*a)?, g(*b)?);
            Some(R { lo: ra.lo.min(rb.lo), hi: ra.hi.max(rb.hi) })
        }
        _ => None,
    }
}

/// A relation search usually visits only its starting register.
struct Related {
    first: u32,
    many: Vec<u32>,
}

impl Related {
    fn new(first: u32) -> Self {
        Self { first, many: Vec::new() }
    }

    fn push(&mut self, v: u32) {
        if self.many.is_empty() { self.many.push(self.first); }
        self.many.push(v);
    }
}

impl std::ops::Deref for Related {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        if self.many.is_empty() { std::slice::from_ref(&self.first) } else { &self.many }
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
fn proves_le(st: &State, a: u32, b: u32) -> bool {
    if a == b || st.get(a).zip(st.get(b)).is_some_and(|(x, y)| x.hi <= y.lo) { return true; }
    if st.le.is_empty() && st.lin.is_empty() && st.rel.is_empty() { return false; }
    let left = same_as(st, a);
    let right = same_as(st, b);
    if left.iter().any(|x| right.contains(x) ||
        (!st.le.is_empty() && above(st, false, *x).iter().any(|v| right.contains(v)))) {
        return true;
    }
    // A direct order, or two orders joined by one intermediate (possibly copied).
    let mut after_a = Vec::new();
    let mut before_b = Vec::new();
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
    basic_relation(st, Cond::Le, false, a, Opnd::V(b)) == Some(true)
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
fn decide_rel(st: &State, c: Cond, signed: bool, x: u32, y: Opnd, rangemath: bool) -> Option<bool> {
    if let Some(t) = basic_relation(st, c, signed, x, y) { return Some(t); }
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
            proves_le(st, sum.result, diff.lhs)) {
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

#[derive(Clone, Copy)]
struct RangeOpts {
    math: bool,
    int_to_float: bool,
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
        let reason = match f.blocks[k.block as usize].insts.get(k.at) {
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
            for_defs(i, |w| d |= w == c);
            d
        }) else { continue };
        if !matches!(b.insts[at], Inst::ICmp(Cond::Lt | Cond::Le | Cond::Gt | Cond::Ge, false, ..) | Inst::ICmpI(Cond::Lt | Cond::Le | Cond::Gt | Cond::Ge, false, ..)) {
            continue;
        }
        v.push(BoundsCheck { block: bi as u32, at, passes: !cold(t), pos: b.pos.get(at).copied().unwrap_or(0), loop_pos: 0 });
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
    // a counting-up loop variable anywhere (v = v + k, or v = t after t = v + k)?
    let flow = Flow::new(f, a);
    let any_iv = !flow.idom.is_empty() && f.blocks.iter().any(|b| (0..b.insts.len()).any(|k| counter_step(&b.insts, k).is_some()));
    let mut res = Vec::new();
    // the return ranges of the direct callees (`Func::call_summaries`; RELAX_OPT=-ipsummary: none)
    let sums: Vec<(u32, IpSummary)> = if relax_backend::stats::opt_off(options, "-ipsummary") { Vec::new() } else { f.call_summaries.iter().copied().filter(|x| x.1.return_range().is_some()).collect() };
    let sums = &sums[..];
    let opts = RangeOpts {
        math: !relax_backend::stats::opt_off(options, "-rangemath"),
        int_to_float: !relax_backend::stats::opt_off(options, "-inttof"),
    };
    if !any_iv || iv_off(options) {
        let (ch, edge) = run(f, &HashMap::default(), None, &mut res, &flow, sums, opts, contracts);
        return (ch, thread_decided(f, &flow, &edge, opts));
    }
    // hypotheses found not to hold, per (header, vreg): left out of the next round
    let mut off: HashMap<(u32, u32), IvBound> = HashMap::default();
    // A speculative round only replaces instructions. Restore those edits
    // in reverse order when a back edge disproves its hypothesis.
    let mut undo = Vec::new();
    for round in 0..4 {
        res.clear();
        let (ch, edge) = run(f, &off, Some(&mut undo), &mut res, &flow, sums, opts, contracts);
        if iv_trace() {
            eprintln!("iv: round {} hyps {} failed {}", round, res.len(), res.iter().filter(|r| !r.1).count());
        }
        if res.iter().all(|r| r.1) {
            return (ch, thread_decided(f, &flow, &edge, opts));
        }
        for (b, k, i) in undo.drain(..).rev() {
            f.blocks[b as usize].insts[k] = i;
        }
        let mut weaker = false;
        for &(key, ok, next) in &res {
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
    let (ch, edge) = run(f, &HashMap::default(), None, &mut res, &flow, sums, opts, contracts);
    (ch, thread_decided(f, &flow, &edge, opts))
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
    rpo: Vec<u32>,
    order: Vec<u32>,
    preds: &'a [Vec<u32>],
    idom: &'a [u32],
    marks: HashMap<u32, (u8, R)>,
    nuse: Vec<u32>,
}

impl<'a> Flow<'a> {
    fn new(f: &Func, a: &'a mut FuncAnalysis) -> Self {
        let n = f.blocks.len();
        // LIFO visits the last successor first, as required for the range
        // pass's existing predecessor and threading order.
        let mut rpo = Vec::with_capacity(n);
        let mut order = vec![u32::MAX; n];
        let mut stack = Vec::with_capacity(2 * n);
        stack.push((0, false));
        while let Some((b, done)) = stack.pop() {
            if done {
                rpo.push(b);
            } else if order[b as usize] == u32::MAX {
                order[b as usize] = 0;
                stack.push((b, true));
                stack.extend(f.blocks[b as usize].term.succs().map(|t| (t, false)));
            }
        }
        rpo.reverse();
        for (i, &b) in rpo.iter().enumerate() {
            order[b as usize] = i as u32;
        }

        let cycle = f.blocks.iter().enumerate().any(|(b, blk)| order[b] != u32::MAX && blk.term.succs().any(|s| order[b] >= order[s as usize]));
        // Only possible back edges need a dominance check.
        let (preds, idom): (&[Vec<u32>], &[u32]) = if cycle {
            let (preds, dom) = a.preds_dom(f);
            (preds, &dom.idom)
        } else {
            (a.preds(f), &[])
        };
        let marks = f.ranged.iter().map(|&(v, b, lo, hi)| (v.0, (b, R { lo, hi }))).collect();
        let nuse = if f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Shr, I64, _, _, 63)))) {
            Self::uses(f)
        } else {
            Vec::new()
        };
        Self { rpo, order, preds, idom, marks, nuse }
    }

    fn uses(f: &Func) -> Vec<u32> {
        let nv = f.vregs.len();
        // uses per vreg (the div/rem rewrite needs its temporaries used once)
        let mut nuse = vec![0u32; nv];
        for b in &f.blocks {
            for i in &b.insts {
                relax_backend::regalloc::for_uses(i, |u| {
                    if (u.0 as usize) < nv {
                        nuse[u.0 as usize] += 1
                    }
                });
            }
            match &b.term {
                Term::Branch(c, _, _) | Term::Switch(c, _) => nuse[c.0 as usize] += 1,
                Term::Ret(vs) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
                _ => {}
            }
        }
        nuse
    }
}

type Undo = Vec<(u32, usize, Inst)>;

/// One forward pass. With an undo log, loop variables get the hypotheses `lv` allows; each one used is
/// reported in `res` as ((header, vreg), holds on every back edge, fallback).
/// `sums`: the direct callees whose result has a known range (sorted by slot).
fn run(f: &mut Func, lv: &HashMap<(u32, u32), IvBound>, mut undo: Option<&mut Undo>, res: &mut Vec<((u32, u32), bool, IvBound)>, flow: &Flow, sums: &[(u32, IpSummary)], opts: RangeOpts, contracts: &ContractInputs) -> (bool, HashMap<(u32, u32), State>) {
    let n = f.blocks.len();
    let Flow { rpo, order, preds, idom, marks, nuse } = flow;
    let spec = undo.is_some();
    let dominates = |a: u32, mut b: u32| -> bool {
        loop {
            if a == b {
                return true;
            }
            let p = idom[b as usize];
            if p == b || p as usize >= n {
                return false;
            }
            b = p;
        }
    };
    let nv = f.vregs.len();
    // No edge can mention a register before its first occurrence in this
    // traversal. A fresh temporary needs no scan of the live fact lists.
    let mut seen = vec![false; nv];
    for v in &f.params { seen[v.0 as usize] = true; }
    // The fallback follows the actual bound tried, skipping duplicate hypotheses.
    let mut hyps: Vec<(u32, u32, R, IvBound, Vec<u32>)> = Vec::new();
    // per edge (from, to): the state on it; filled as blocks are processed in RPO
    let mut edge: HashMap<(u32, u32), State> = HashMap::default();
    let mut changed = false;
    for &b in rpo {
        let bi = b as usize;
        // in-state: the meet of processed predecessors; a loop header keeps what its body
        // never defines; an unprocessed predecessor that is not a back edge (irreducible
        // flow) leaves no facts
        let mut st: Option<State> = None;
        let mut back: Vec<u32> = Vec::new();
        let mut irreducible = false;
        let keep = thread_candidate(f, flow, bi);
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
                None if !keep => edge.remove(&(p, b)).unwrap_or_default(),
                None => edge.get(&(p, b)).cloned().unwrap_or_default(),
                Some(s) => {
                    let joined = edge.get(&(p, b)).map_or_else(State::default, |e| s.join(e));
                    if !keep { edge.remove(&(p, b)); }
                    joined
                }
            });
        }
        let mut st = if irreducible || bi == 0 { State::default() } else { st.unwrap_or_default() };
        if bi == 0 && !irreducible {
            for p in &contracts.verified_preconds {
                let _ = st.assume(p, &|v| f.params.contains(&VReg(v)).then_some(v));
            }
        }
        if !back.is_empty() && !irreducible {
            // the natural loop of these back edges: blocks reaching them without passing b
            let mut inl = vec![false; n];
            inl[bi] = true;
            let mut work: Vec<u32> = back.clone();
            while let Some(x) = work.pop() {
                if inl[x as usize] {
                    continue;
                }
                inl[x as usize] = true;
                for &p in &preds[x as usize] {
                    if !inl[p as usize] {
                        work.push(p);
                    }
                }
            }
            let mut defd = vec![false; nv];
            // loop variables: v -> (type, largest step); `bad`: some other definition
            let mut ivk: HashMap<u32, (IntTy, i64)> = HashMap::default();
            let mut bad: Vec<u32> = Vec::new();
            let mut copies: Vec<(u32, u32)> = Vec::new();
            let mut loop_defs: HashMap<u32, u32> = HashMap::default();
            for (x, blk) in f.blocks.iter().enumerate() {
                if inl[x] {
                    for (k, i) in blk.insts.iter().enumerate() {
                        for_defs(i, |d| {
                            if (d.0 as usize) < nv {
                                defd[d.0 as usize] = true;
                            }
                        });
                        if !spec {
                            continue;
                        }
                        if let Some((d, it, c)) = counter_step(&blk.insts, k) {
                            let e = ivk.entry(d.0).or_insert((it, c));
                            e.1 = e.1.max(c);
                        } else {
                            if let Inst::Mov(d, s0) = *i {
                                copies.push((d.0, s0.0));
                            }
                            for_defs(i, |d| bad.push(d.0));
                        }
                        for_defs(i, |d| *loop_defs.entry(d.0).or_insert(0) += 1);
                    }
                }
            }
            // copies of a loop variable taken before its step (`t = i; i += 1` with the latch's
            // `i < n`, the body's `t < n` check): each a variable of the same range, when the loop
            // defines it only by such copies
            let mut derived: HashMap<u32, u32> = HashMap::default();
            for &(d, s0) in &copies {
                if ivk.contains_key(&s0) && !ivk.contains_key(&d) {
                    derived.insert(d, s0);
                }
            }
            derived.retain(|d, _| copies.iter().filter(|c| c.0 == *d && ivk.contains_key(&c.1)).count() == loop_defs.get(d).copied().unwrap_or(0) as usize);
            bad.retain(|d| !derived.contains_key(d));
            let mut add: Vec<(u32, R, IvBound)> = Vec::new();
            if spec && !ivk.is_empty() {
                // a loop variable is bounded when the loop compares it (or its sum v + k) with a
                // constant or with a value the loop does not define and whose interval is known
                // on entry; others would fail the check and cost a round
                let mut bounded: Vec<u32> = Vec::new();
                // per variable: the largest value an unsigned `v < y` / `v <= y` test in the loop lets
                // through (y a constant or a value the loop does not define): the first hypothesis
                // tried, [entry minimum, that]
                let mut test_hi: HashMap<u32, u64> = HashMap::default();
                for (x, blk) in f.blocks.iter().enumerate() {
                    if !inl[x] {
                        continue;
                    }
                    for (k, i) in blk.insts.iter().enumerate() {
                        let (a, ok) = match *i {
                            Inst::ICmpI(_, _, _, a, _) => (a, true),
                            Inst::ICmp(_, _, _, a, y) => (a, !defd.get(y.0 as usize).copied().unwrap_or(true) && st.get(y.0).is_some()),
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
                        let lim = lim.map(|h| match ivk.get(&a.0) {
                            Some(&(_, step)) if x == bi && !blk.insts[..k].iter().any(|j| {
                                let mut writes = false;
                                for_defs(j, |d| writes |= d == a);
                                writes
                            }) => h.saturating_add(step as u64),
                            _ => h,
                        });
                        if let Some(h) = lim {
                            let e = test_hi.entry(a.0).or_insert(h);
                            *e = (*e).max(h);
                        }
                        if ivk.contains_key(&a.0) {
                            bounded.push(a.0);
                        } else if let Some(&s0) = derived.get(&a.0) {
                            // the copy and the variable it copies: both bounded by the test
                            bounded.push(a.0);
                            bounded.push(s0);
                            if let Some(h) = lim {
                                let e = test_hi.entry(s0).or_insert(h);
                                *e = (*e).max(h);
                            }
                        } else {
                            // its sum v + k, or a copy of v taken before the step (the Range
                            // iterator's `t = i; i = i + 1; t < n`)
                            match blk.insts[..k].iter().rev().find(|j| {
                                let mut d = false;
                                for_defs(j, |w| d |= w == a);
                                d
                            }) {
                                Some(Inst::IBinI(IOp::Add, _, t, v, c)) if *t == a && *c >= 1 && ivk.contains_key(&v.0) => bounded.push(v.0),
                                Some(Inst::Mov(t, v)) if *t == a && ivk.contains_key(&v.0) => bounded.push(v.0),
                                _ => {}
                            }
                        }
                    }
                }
                let cands: Vec<(u32, (IntTy, i64))> = ivk.iter().map(|(v, k)| (*v, *k)).chain(derived.iter().filter_map(|(d, s0)| ivk.get(s0).map(|k| (*d, *k)))).collect();
                for &(v, (it, kmax)) in &cands {
                    let level = lv.get(&(b, v)).copied().unwrap_or(IvBound::Test);
                    if bad.contains(&v) || !bounded.contains(&v) || f.vregs.get(v as usize) != Some(&Cls::I) {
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
                        IvBound::Test => test_hi.get(&v).copied().filter(|h| *h >= e.lo && *h <= m - kmax as u64).unwrap_or(m - kmax as u64),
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
            st.keep_outside(&defd);
            for (v, h, next) in add {
                st.rng.insert(v, h);
                hyps.push((b, v, h, next, back.clone()));
            }
        }
        // the instructions
        let guard_calls = &f.guard_calls;
        let blk = &mut f.blocks[bi];
        let mut cleanup = None;
        for k in 0..blk.insts.len() {
            if !nuse.is_empty() {
                changed |= nonneg_div(&mut blk.insts, k, &st, nuse, undo.as_deref_mut(), b);
            }
            // (a guarded inline copy's slow call runs a patched body: nothing is known of its
            // result, `Func::guard_call`)
            let guarded = (!sums.is_empty() || !contracts.call_contracts.is_empty())
                && !guard_calls.is_empty()
                && matches!(&blk.insts[k], Inst::Call(Callee::Fn(id), ..) if {
                    let p = blk.pos.get(k).copied().unwrap_or(0) & !POS_PATCHED;
                    guard_calls.iter().any(|&(q, s)| q == p && s == *id)
                });
            changed |= step(&mut st, &mut blk.insts[k], marks, if guarded { &[] } else { sums }, opts, &mut seen, undo.as_deref_mut().map(|u| (u, b, k)));
            if guarded || contracts.call_contracts.is_empty() { continue; }
            let Inst::Call(Callee::Fn(id), args, rets) = &blk.insts[k] else { continue };
            let Some((_, post)) = contracts.call_contracts.iter().find(|x| x.0 == *id) else { continue };
            if k + 1 == blk.insts.len() && matches!(blk.term, Term::Invoke(..)) {
                // The cleanup observes no callee postconditions.
                cleanup = Some(st.clone());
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
        // out-edges
        match blk.term {
            Term::Invoke(normal, unwind) if cleanup.is_some() => {
                if normal != unwind { edge.insert((b, normal), st); }
                edge.insert((b, unwind), cleanup.unwrap());
            }
            Term::Branch(c, t, e) if t != e => {
                let mut a = st.clone();
                refine(&mut a, c.0, true, opts.math);
                edge.insert((b, t), a);
                let mut z = st;
                refine(&mut z, c.0, false, opts.math);
                edge.insert((b, e), z);
            }
            _ => {
                let mut ss = blk.term.succs();
                if let Some(first) = ss.next() {
                    for s in ss {
                        edge.insert((b, s), st.clone());
                    }
                    edge.insert((b, first), st);
                }
            }
        }
    }
    for (h, v, r, next, back) in &hyps {
        let ok = back.iter().all(|p| match edge.get(&(*p, *h)).and_then(|s| s.get(*v)) {
            Some(x) => x.lo >= r.lo && x.hi <= r.hi,
            None => false,
        });
        res.push(((*h, *v), ok, *next));
    }
    (changed, edge)
}

/// Blocks this small are copied onto the edges that decide their branch (thread_decided).
const THREAD_INSTS: usize = 8;

fn thread_candidate(f: &Func, flow: &Flow, b: usize) -> bool {
    let blk = &f.blocks[b];
    // Exclude loop headers, irreducible edges and landing pads. The range
    // transfers never insert or remove calls or change block lengths.
    b != 0 && flow.preds[b].len() >= 2 && matches!(blk.term, Term::Branch(_, t, e) if t != e)
        && blk.insts.len() <= THREAD_INSTS && !blk.insts.iter().any(|i| matches!(i, Inst::Call(..)))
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
fn thread_decided(f: &mut Func, flow: &Flow, edge: &HashMap<(u32, u32), State>, opts: RangeOpts) -> bool {
    // RELAX_OPT=-threadedge: off (bisection)
    if relax_backend::stats::opt_env_off("-threadedge") {
        return false;
    }
    let n = f.blocks.len();
    let preds = &flow.preds;
    let mut plan: Vec<(u32, u32, u32)> = Vec::new();
    for b in 1..n {
        let blk = &f.blocks[b];
        let Term::Branch(c, t, e) = blk.term else { continue };
        if !thread_candidate(f, flow, b) { continue; }
        for &p in &preds[b] {
            if !matches!(f.blocks[p as usize].term, Term::Jump(_) | Term::Branch(..)) {
                continue;
            }
            let Some(st0) = edge.get(&(p, b as u32)) else { continue };
            let mut st = st0.clone();
            for i in &blk.insts {
                let mut j = i.clone();
                // (no call in a block that small is copied: no summary to read)
                step(&mut st, &mut j, &flow.marks, &[], opts, &mut [], None);
            }
            if let Some(R { lo, hi }) = st.get(c.0) {
                if lo == hi {
                    let to = if lo != 0 { t } else { e };
                    if to as usize != b {
                        plan.push((p, b as u32, to));
                    }
                }
            }
        }
    }
    if plan.is_empty() {
        return false;
    }
    for (p, b, to) in plan {
        let src = &f.blocks[b as usize];
        let nb = Block { insts: src.insts.clone(), pos: src.pos.clone(), term: Term::Jump(to), term_pos: src.term_pos, count: src.count };
        let id = f.blocks.len() as u32;
        f.blocks.push(nb);
        f.blocks[p as usize].term.map_succs(|s| if s == b { id } else { s });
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
fn difference_ceiling(st: &State, a: u32, b: u32, width: u8) -> Option<u32> {
    if st.diffs.is_empty() { return None; }
    let left = same_as(st, a);
    let right = same_as(st, b);
    for diff in st.diffs.iter().filter(|f| f.exact && f.bits == width) {
        if (left.contains(&diff.result) && proves_le(st, b, diff.rhs)) ||
            (right.contains(&diff.result) && proves_le(st, a, diff.rhs)) {
            return Some(diff.lhs);
        }
    }
    None
}

fn record_arithmetic(st: &mut State, i: &Inst, result_range: Option<R>) {
    let Inst::IBin(op @ (IOp::Add | IOp::Sub), ty, VReg(d), VReg(a), VReg(b)) = *i else { return };
    if ty.signed || d == a || d == b { return; }
    let width = bits(ty) as u8;
    let mut fact = Arithmetic { result: d, lhs: a, rhs: b, bits: width, exact: result_range.is_some() };
    if op == IOp::Add {
        if let Some(limit) = difference_ceiling(st, a, b, width) {
            fact.exact = true;
            let limits = same_as(st, limit);
            let upper: Vec<_> = st.rel.iter().filter_map(|&(cc, signed, x, y)|
                (!signed && cc == Cond::Le && limits.contains(&x)).then_some(y)).collect();
            for y in upper { push_capped(&mut st.rel, (Cond::Le, false, d, y)); }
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
            proves_le(st, b, a));
        if fact.exact { push_capped(&mut st.rel, (Cond::Le, false, d, Opnd::V(a))); }
        fact.record(&mut st.diffs);
    }
}

/// One instruction's transfer: decides the compares (and `(b + k) - b`) the state fixes, rewriting
/// `i` into a constant, then applies its definitions to the state. Returns whether `i` changed.
/// `sums`: the direct callees whose result has a known range (sorted by slot).
fn step(st: &mut State, i: &mut Inst, marks: &HashMap<u32, (u8, R)>, sums: &[(u32, IpSummary)], opts: RangeOpts, seen: &mut [bool], mut undo: Option<(&mut Undo, u32, usize)>) -> bool {
    if !seen.is_empty() {
        relax_backend::regalloc::for_uses(i, |v| seen[v.0 as usize] = true);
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
            by_rng.or_else(|| decide_rel(st, *c, *s, x.0, Opnd::K(*k), rangemath)).map(|t| (*d, t))
        }
        Inst::ICmp(c, s, d, x, y) => {
            let by_rng = match (st.get(x.0), st.get(y.0)) {
                (Some(a), Some(b)) => decide(*c, *s, a, b),
                _ => None,
            };
            by_rng.or_else(|| decide_rel(st, *c, *s, x.0, Opnd::V(y.0), rangemath)).map(|t| (*d, t))
        }
        _ => None,
    };
    // (b + k) - b
    let sub_k = match &*i {
        Inst::IBin(IOp::Sub, it, d, p, q) => st.lin.iter().find(|l| l.0 == p.0 && l.1 == q.0 && (l.3 as u32) == bits(*it)).map(|l| (*d, extend_const(l.2, *it))),
        _ => None,
    };
    let mut r = def_range(&st, i);
    if let Inst::Load(Mem::Int(w, false), d, ..) | Inst::LoadX(Mem::Int(w, false), d, ..) = &*i {
        if let Some(&(mw, m)) = marks.get(&d.0) {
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
    if let Inst::Call(Callee::Fn(c), _, rets) = &*i {
        if rets.len() == 1 && !sums.is_empty() {
            if let Ok(x) = sums.binary_search_by_key(c, |x| x.0) {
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
    // d = c ? x : y with c = (x < y): d = min(x, y), d <= x and d <= y
    let sel_min = match &*i {
        Inst::Sel(d, c, a, b2) if d != a && d != b2 => st.cmp.iter().find(|f| f.0 == c.0).and_then(|&(_, cond, sg, x, y)| {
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
    let copied: Vec<(Cond, bool, u32, Opnd)> = match &*i {
        Inst::Mov(d, x) if d != x => st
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
            })
            .collect(),
        _ => Vec::new(),
    };
    // Only a single definition can take a result interval. Kill every
    // definition without allocating a temporary list for each instruction.
    let mut result = None;
    let mut multiple = false;
    for_defs(i, |d| {
        multiple |= result.replace(d.0).is_some();
        if seen.is_empty() || std::mem::replace(&mut seen[d.0 as usize], true) {
            st.kill(d.0);
        }
    });
    if rangemath { record_arithmetic(st, i, r); }
    if let Some(f) = fact { push_capped(&mut st.facts, f); }
    for c in copied {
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

/// Fact lists keep their newest MAX_FACTS entries (joins compare them pairwise).
const MAX_FACTS: usize = 48;

fn push_capped<T>(v: &mut Vec<T>, x: T) {
    if v.len() >= MAX_FACTS {
        v.remove(0);
    }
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

    const ALL: RangeOpts = RangeOpts { math: true, int_to_float: true };

    fn transfer(st: &mut State, mut i: Inst) -> Inst {
        step(st, &mut i, &HashMap::default(), &[], ALL, &mut [], None);
        i
    }

    fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
        let b = f.block() as usize;
        f.blocks[b].pos.resize(insts.len(), 0);
        f.blocks[b].insts = insts;
        f.blocks[b].term = term;
    }

    #[test]
    fn ranges_stereo_loop_checks_both_channels() {
        for (div, scale, k) in [(IOp::Div, IOp::Mul, 2), (IOp::Shr, IOp::Shl, 1)] {
            let mut f = Func::new("stereo".into(), 0);
            let [len, frames, i, left, right, c] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params = vec![len];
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
            block(&mut f, vec![], Term::Ret(vec![]));
            f.verify().unwrap();
            let mut off = relax_session::Options::default();
            off.opt.push("-rangemath".into());
            fold_ranges(&off, &mut f);
            assert!(matches!(f.blocks[2].insts[1], Inst::ICmp(..)));
            assert!(matches!(f.blocks[3].insts[1], Inst::ICmp(..)));
            assert!(fold_ranges(&Default::default(), &mut f));
            assert_eq!(f.blocks[2].insts[1], Inst::Iconst(c, 1));
            assert_eq!(f.blocks[3].insts[1], Inst::Iconst(c, 0));
            f.verify().unwrap();
        }
    }

    #[test]
    fn ranges_failed_header_bound_restores_speculative_folds() {
        let mut f = Func::new("conditional_step".into(), 0);
        let [again, i, c, t] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(again);
        f.rets.push(Cls::I);
        let narrow = Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), t, i);
        block(&mut f, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        // The comparison proposes a bound on i, but it doesn't guard the step.
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, i, 4), narrow.clone()], Term::Branch(again, 2, 3));
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(1));
        block(&mut f, vec![], Term::Ret(vec![t]));
        f.verify().unwrap();
        fold_ranges(&Default::default(), &mut f);
        assert_eq!(f.blocks[1].insts[1], narrow);
        assert!(matches!(f.blocks[1].insts[0], Inst::ICmpI(..)));
        f.verify().unwrap();
    }

    #[test]
    fn ranges_header_includes_the_failing_iteration() {
        let mut f = Func::new("header".into(), 0);
        let [i, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.rets.push(Cls::I);
        block(&mut f, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, i, 4)], Term::Branch(c, 2, 3));
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(1));
        block(&mut f, vec![Inst::ICmpI(Cond::Eq, false, c, i, 4)], Term::Ret(vec![c]));
        f.verify().unwrap();
        assert!(fold_ranges(&Default::default(), &mut f));
        assert!(matches!(f.blocks[1].insts[0], Inst::ICmpI(..)));
        assert_eq!(f.blocks[3].insts[0], Inst::Iconst(c, 1));
    }

    #[test]
    fn ranges_rectangle_needs_nonwrapping_extent() {
        for checked in [true, false] {
            let mut f = Func::new("planar".into(), 0);
            let [a, b, m, n, len, prod, high, row, idx, c] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params = vec![a, b, m, n, len];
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
            block(&mut f, vec![], Term::Ret(vec![]));
            block(&mut f, vec![], Term::Unreachable);
            f.verify().unwrap();
            fold_ranges(&Default::default(), &mut f);
            assert_eq!(f.blocks[4].insts[2], if checked { Inst::Iconst(c, 1) }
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
            refine(&mut st, c.0, true, true);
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
        refine(&mut st, c.0, true, true);
        assert_eq!(transfer(&mut st, Inst::ICmpI(Cond::Eq, false, c, x, 0)), Inst::Iconst(c, 0));
    }

    #[test]
    fn ranges_contract_inputs_are_scoped_to_one_pass_and_normal_calls() {
        let mut f = Func::new("contracts".into(), 0);
        let [x, len, index, pre, post] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params = vec![x, len];
        block(&mut f, vec![
            Inst::ICmp(Cond::Lt, false, pre, x, len),
            Inst::Call(Callee::Fn(7), vec![len], vec![index]),
            Inst::ICmp(Cond::Lt, false, post, index, len),
        ], Term::Branch(post, 1, 2));
        block(&mut f, vec![], Term::Ret(vec![]));
        block(&mut f, vec![], Term::Unreachable);
        let inputs = ContractInputs {
            verified_preconds: vec![RirPredicate::DiffLe { a: x.0, b: len.0, c: -1 }],
            call_contracts: vec![(7, vec![RirPredicate::DiffLe { a: 1, b: 0, c: -1 }].into())],
        };
        let mut off = relax_session::Options::default();
        off.opt.push("-contract".into());
        assert!(!fold_contract_ranges(&off, &mut f, &inputs));
        assert!(!fold_ranges(&Default::default(), &mut f));
        let mut guarded = f.clone();
        guarded.guard_calls.push((0, 7));
        assert!(fold_contract_ranges(&Default::default(), &mut guarded, &inputs));
        assert_eq!(guarded.blocks[0].insts[0], Inst::Iconst(pre, 1));
        assert!(matches!(guarded.blocks[0].insts[2], Inst::ICmp(..)));
        assert!(fold_contract_ranges(&Default::default(), &mut f, &inputs));
        assert_eq!(f.blocks[0].insts[2], Inst::Iconst(post, 1));
        assert_ne!(f.used_features & IrFeature::ContractBounds.bit(), 0);
    }

    #[test]
    fn ranges_ensures_skip_unwind_and_overwritten_arguments() {
        let mut f = Func::new("invoke".into(), 0);
        let [arg, ret, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params = vec![arg];
        let check = Inst::ICmpI(Cond::Ne, false, c, arg, 0);
        block(&mut f, vec![Inst::Call(Callee::Fn(7), vec![arg], vec![ret])], Term::Invoke(1, 2));
        block(&mut f, vec![check.clone()], Term::Ret(vec![]));
        block(&mut f, vec![check.clone()], Term::Resume);
        let inputs = ContractInputs {
            call_contracts: vec![(7, vec![RirPredicate::NonZero { vreg: 0 }].into())],
            ..Default::default()
        };
        let mut alias = f.clone();
        alias.blocks[0].insts[0] = Inst::Call(Callee::Fn(7), vec![arg], vec![arg]);
        assert!(!fold_contract_ranges(&Default::default(), &mut alias, &inputs));
        assert!(fold_contract_ranges(&Default::default(), &mut f, &inputs));
        assert_eq!(f.blocks[1].insts[0], Inst::Iconst(c, 1));
        assert_eq!(f.blocks[2].insts[0], check);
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
            (vec![], Term::Ret(vec![])),
        ] {
            let b = f.block() as usize;
            f.blocks[b].pos.resize(insts.len(), 0);
            f.blocks[b].insts = insts;
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        let mut opts = relax_session::Options::default();
        opts.opt.push("-inttof".into());
        fold_ranges(&opts, &mut f);
        assert_eq!(f.blocks[2].insts[0], convert(U64));
        assert!(fold_ranges(&Default::default(), &mut f));
        f.verify().unwrap();
        assert_eq!(f.blocks[2].insts[0], convert(I64));
    }

    /// makepad inspect `remarks`: `for x in 0..100 { check x < 128; check y < len }` -- the loop
    /// bound proves the first check (removed), nothing proves the second.
    #[test]
    fn ranges_remarks_tell_removed_checks_from_kept_ones() {
        use relax_backend::remark::{self, BceReason};
        let mut f = Func::new("checks".into(), 0);
        let [y, len, x, c, c2, c3] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params = vec![y, len];
        for (insts, term) in [
            (vec![(Inst::Iconst(x, 0), 0x2f)], Term::Jump(1)),
            (vec![(Inst::ICmpI(Cond::Lt, false, c, x, 100), 0x30)], Term::Branch(c, 2, 6)),
            (vec![(Inst::ICmpI(Cond::Lt, false, c2, x, 128), 0x31)], Term::Branch(c2, 3, 5)),
            (vec![(Inst::ICmp(Cond::Lt, false, c3, y, len), 0x32)], Term::Branch(c3, 4, 5)),
            (vec![(Inst::IBinI(IOp::Add, U64, x, x, 1), 0x33)], Term::Jump(1)),
            (vec![], Term::Unreachable),
            (vec![], Term::Ret(vec![])),
        ] {
            let b = f.block() as usize;
            (f.blocks[b].insts, f.blocks[b].pos) = insts.into_iter().unzip();
            f.blocks[b].term = term;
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
            Term::Branch(c, 4, 4), Term::Ret(vec![]), Term::Jump(5),
        ] {
            let b = f.block();
            f.blocks[b as usize].term = term;
        }
        let mut a = FuncAnalysis::new();
        let flow = Flow::new(&f, &mut a);
        assert_eq!(flow.rpo, [0, 1, 2, 3, 4]);
        assert_eq!(flow.preds[3], [1, 2]);
        assert_eq!(flow.preds[4], [3]);
        assert!(flow.idom.is_empty());
        assert!(flow.nuse.is_empty());
        f.blocks[3].term = Term::Branch(c, 3, 4);
        assert_eq!(Flow::new(&f, &mut FuncAnalysis::new()).idom[3], 0);
    }

    #[test]
    fn range_facts_cross_single_predecessor_chain() {
        let mut f = Func::new("linear".into(), 0);
        let (x, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        for (inst, term) in [
            (Inst::Iconst(x, 3), Term::Jump(1)),
            (Inst::IBinI(IOp::Add, U64, x, x, 1), Term::Jump(2)),
            (Inst::ICmpI(Cond::Lt, false, c, x, 5), Term::Ret(vec![c])),
        ] {
            let b = f.block();
            let block = &mut f.blocks[b as usize];
            block.insts.push(inst);
            block.pos.push(0);
            block.term = term;
        }
        f.rets.push(Cls::I);
        f.verify().unwrap();
        assert!(fold_ranges(&Default::default(), &mut f));
        f.verify().unwrap();
        assert!(matches!(f.blocks[2].insts[0], Inst::Iconst(v, 1) if v == c));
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
            assert_eq!(step(&mut state, &mut i, &HashMap::default(), &[], ALL, &mut [], None), keep_value);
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
        refine(&mut st, cmp.0, false, true);
        assert!(!st.sums[0].exact, "narrow sum >= src cannot bound the full other addend");
        let sub = transfer(&mut st, Inst::IBin(IOp::Sub, U64, dst, sum, src));
        assert!(matches!(sub, Inst::IBin(IOp::Sub, ..)), "the add lost upper bits needed by the sub");
    }

    #[test]
    fn copy_within_bounds_through_min_and_register_updates() {
        let [orig, off, request, limit, cmp, start, len, end, saved] = std::array::from_fn(|i| VReg(i as u32));
        let mut st = State::default();
        transfer(&mut st, Inst::ICmp(Cond::Gt, false, cmp, orig, limit));
        refine(&mut st, cmp.0, false, true);
        transfer(&mut st, Inst::ICmp(Cond::Lt, false, cmp, orig, off));
        refine(&mut st, cmp.0, false, true);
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
        let mut defined = vec![false; 9];
        defined[len.0 as usize] = true;
        st.keep_outside(&defined);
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
        let shr = |it: IntTy, k: i64| def_range(&st, &Inst::IBinI(IOp::Shr, it, VReg(1), VReg(0), k));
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
        assert_eq!(decide_rel(&st, Cond::Lt, false, 3, Opnd::V(2), true), Some(true));
        assert_eq!(decide_rel(&st, Cond::Ge, false, 3, Opnd::V(2), true), Some(false));
        // i - 2 may wrap when i may be 1: nothing
        st.lin.push((4, 1, -2, 32));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 4, Opnd::V(2), true), None);
        // i <= n only: i - 1 < n, but i itself not
        let mut st = State::default();
        st.rng.insert(1, R { lo: 1, hi: 100 });
        st.rel.push((Cond::Le, false, 1, Opnd::V(2)));
        st.lin.push((3, 1, -1, 64));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 3, Opnd::V(2), true), Some(true));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 1, Opnd::V(2), true), None);
        // x < t, y = t + 1 (no wrap): x < y; with t possibly at the top of its type: nothing
        let mut st = State::default();
        st.rng.insert(5, R { lo: 0, hi: 1000 });
        st.rel.push((Cond::Lt, false, 6, Opnd::V(5)));
        st.lin.push((7, 5, 1, 32));
        assert_eq!(decide_rel(&st, Cond::Lt, false, 6, Opnd::V(7), true), Some(true));
        st.rng.insert(5, R { lo: 0, hi: u32::MAX as u64 });
        assert_eq!(decide_rel(&st, Cond::Lt, false, 6, Opnd::V(7), true), None);
    }

    #[test]
    fn ranges_bce_eliminates_bounds_check_from_call_return_range() {
        // Why: an index a callee in another crate returns (not inlined) kept its bounds check in
        // the caller, though every return of the callee lies below the length. The callee's
        // summary carries its return range; the compare against the length is then decided.
        // `fold`: whether `idx < 8` after `idx = callee()` became a constant, with this summary.
        let fold = |summary: Option<IpSummary>, opt: &[&str], guard: bool| -> Option<i64> {
            let mut f = Func::new("call_range".into(), 0);
            let (idx, c, one, zero) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.rets = vec![Cls::I];
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            f.blocks[b0 as usize].insts = vec![Inst::Call(Callee::Fn(7), vec![], vec![idx]), Inst::ICmpI(Cond::Lt, false, c, idx, 8)];
            f.blocks[b0 as usize].pos = vec![POS_GUARD | 40, 0];
            f.blocks[b0 as usize].term = Term::Branch(c, b1, b2);
            f.blocks[b1 as usize].insts = vec![Inst::Iconst(one, 1)];
            f.blocks[b1 as usize].pos = vec![0];
            f.blocks[b1 as usize].term = Term::Ret(vec![one]);
            f.blocks[b2 as usize].insts = vec![Inst::Iconst(zero, 0)];
            f.blocks[b2 as usize].pos = vec![0];
            f.blocks[b2 as usize].term = Term::Ret(vec![zero]);
            f.call_summaries = summary.map(|s| (7, s)).into_iter().collect();
            if guard {
                f.guard_calls = vec![(POS_GUARD | 40, 7)];
            }
            f.verify().unwrap();
            let mut options = relax_session::Options::default();
            options.opt = opt.iter().map(|t| t.to_string()).collect();
            let changed = fold_ranges(&options, &mut f);
            f.verify().unwrap();
            let k = f.blocks[b0 as usize].insts.iter().find_map(|i| match i {
                Inst::Iconst(d, k) if *d == c => Some(*k),
                _ => None,
            });
            assert_eq!(changed, k.is_some(), "the pass reports the fold");
            k
        };
        let ranged = |lo, hi| IpSummary { flags: IP_VALID | IP_HAS_RANGE, ret_bytes: 8, ret_lo: lo, ret_hi: hi, ..IpSummary::UNKNOWN };
        assert_eq!(fold(Some(ranged(0, 7)), &[], false), Some(1), "a result in [0, 7] is below 8: the check goes");
        assert_eq!(fold(Some(ranged(8, 20)), &[], false), Some(0), "a result in [8, 20] never is");
        assert_eq!(fold(Some(ranged(0, 8)), &[], false), None, "a result that may be 8 keeps its check");
        assert_eq!(fold(None, &[], false), None, "no summary, no fact");
        assert_eq!(fold(Some(IpSummary { flags: IP_VALID | IP_PURE, ..IpSummary::UNKNOWN }), &[], false), None, "a summary without a range says nothing of the result");
        assert_eq!(fold(Some(ranged(0, 7)), &["-ipsummary"], false), None, "RELAX_OPT=-ipsummary: the summary is not read");
        assert_eq!(fold(Some(ranged(0, 7)), &[], true), None, "a guarded copy's slow call runs a patched body: its result is unknown");
    }

    #[test]
    fn bounds() {
        assert_eq!(bound(Cond::Lt, false, 258), Some(R { lo: 0, hi: 257 }));
        assert_eq!(bound(Cond::Lt, true, 3), None);
        assert_eq!(bound_with(Cond::Lt, true, 3, Some(R { lo: 0, hi: 10 })), Some(R { lo: 0, hi: 2 }));
    }
}
