//! Stage 1 of [`super`]: the normalizing constructors `Dag::mk_*`. Every one hash-conses and
//! applies sound O(1)-ish rewrites as it builds, so two computations of one value tend to meet in
//! one node and `lhs == rhs` settles a proof before any bit-blasting:
//! - constants fold, and a node whose bits are all known (see [`KnownBits`]) is that constant;
//! - sums are `Σ coeff·term + const` with terms sorted by id (`Sub`, `Neg`, `Shl` by a constant
//!   and `Mul` by a constant are coefficients); `And`/`Or`/`Xor` are flattened, sorted and
//!   deduplicated, with `x ^ x = 0`, `x & !x = 0`, `!!x = x`;
//! - shifts by a constant, `& low_mask` and extensions become bit slices; `Extract` is pushed
//!   through `Concat`, extensions and bitwise ops (through `+`/`*` for low slices, and through
//!   `+` for higher ones where known bits rule out a carry into the slice), and adjacent slices
//!   of one source merge, also when one of them was pushed apart (a sum's low lane next to its
//!   high lane is the sum), which collapses SIMD pack/unpack/shuffle trees to the lanes they
//!   move;
//! - float atoms keep exact-IEEE operand order; `FNeg` and `FAbs` are sign-bit `Xor` and `And`;
//! - a multiply-high-and-shift division by a constant that the Granlund-Montgomery inequality
//!   proves exact becomes `UDiv`/`SDiv` ([`Dag::check_magic_div`]).

use super::dag::{mask, to_signed, BvId, BvNode, Dag, FpOpKind, KnownBits, MemId, MemNode, SymPtr, ADDR_WIDTH, MAX_WIDTH};

/// A sum or bitwise chain longer than this stays as built
const MAX_TERMS: usize = 64;
/// Nodes one flattening may look through
const MAX_VISITS: usize = 256;
/// How deep an `Extract` is pushed through bitwise and arithmetic ops
const PUSH_DEPTH: u32 = 6;
/// How deep the division matcher looks
const MATCH_DEPTH: u32 = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bw {
    And,
    Or,
    Xor,
}

/// A run of bits while flattening a `Concat`, most significant first
#[derive(Clone, Copy)]
enum Piece {
    Bits(u128, u16),
    Slice(BvId, u16, u16),
    /// A slice put back together from slices that normalized apart: built as `mk_extract` would
    Joined(BvId, u16, u16),
}

impl Piece {
    fn slice(self) -> Option<(BvId, u16, u16)> {
        match self {
            Piece::Slice(s, lo, w) | Piece::Joined(s, lo, w) => Some((s, lo, w)),
            Piece::Bits(..) => None,
        }
    }
}

/// An unsigned value that is exactly `floor(x·m / 2^l)`, at most `ub`
struct FloorMul {
    x: BvId,
    m: u128,
    l: u32,
    ub: u128,
}

/// A signed value that is exactly `floor(x·m / 2^l)` for every signed `x`
struct FloorMulS {
    x: BvId,
    m: i128,
    l: u32,
}

impl Dag {
    pub fn mk_const(&mut self, width: u16, val: u128) -> BvId {
        self.intern_raw(BvNode::Const { width, val: val & mask(width) })
    }

    pub fn mk_bool(&mut self, b: bool) -> BvId {
        self.mk_const(1, b as u128)
    }

    pub fn mk_var(&mut self, id: u16, width: u16) -> BvId {
        self.intern_raw(BvNode::Var { id, width })
    }

    /// Any node, through its normalizing constructor
    pub fn mk(&mut self, node: BvNode) -> BvId {
        match node {
            BvNode::Const { width, val } => self.mk_const(width, val),
            BvNode::Var { id, width } => self.mk_var(id, width),
            BvNode::Add(a, b) => self.mk_add(a, b),
            BvNode::Sub(a, b) => self.mk_sub(a, b),
            BvNode::Mul(a, b) => self.mk_mul(a, b),
            BvNode::UDiv(a, b) => self.mk_udiv(a, b),
            BvNode::SDiv(a, b) => self.mk_sdiv(a, b),
            BvNode::URem(a, b) => self.mk_urem(a, b),
            BvNode::SRem(a, b) => self.mk_srem(a, b),
            BvNode::And(a, b) => self.mk_and(a, b),
            BvNode::Or(a, b) => self.mk_or(a, b),
            BvNode::Xor(a, b) => self.mk_xor(a, b),
            BvNode::Not(a) => self.mk_not(a),
            BvNode::Shl(a, b) => self.mk_shl(a, b),
            BvNode::LShr(a, b) => self.mk_lshr(a, b),
            BvNode::AShr(a, b) => self.mk_ashr(a, b),
            BvNode::Popcnt(a) => self.mk_popcnt(a),
            BvNode::Clz(a) => self.mk_clz(a),
            BvNode::Ctz(a) => self.mk_ctz(a),
            BvNode::Bswap(a) => self.mk_bswap(a),
            BvNode::BitRev(a) => self.mk_bitrev(a),
            BvNode::Extract { src, lo, width } => self.mk_extract(src, lo, width),
            BvNode::Concat(hi, lo) => self.mk_concat(hi, lo),
            BvNode::ZExt { src, width } => self.mk_zext(src, width),
            BvNode::SExt { src, width } => self.mk_sext(src, width),
            BvNode::Eq(a, b) => self.mk_eq(a, b),
            BvNode::ULt(a, b) => self.mk_ult(a, b),
            BvNode::SLt(a, b) => self.mk_slt(a, b),
            BvNode::Ite { cond, then_v, else_v } => self.mk_ite(cond, then_v, else_v),
            BvNode::FpAtom { kind, width, args, arity } => self.mk_fp(kind, width, &args[..arity as usize]),
            BvNode::Load { mem, region, offset, bytes } => self.mk_load(mem, SymPtr { region, off: offset }, bytes),
        }
    }

    /// The last step of every constructor: a fully known node is its constant, and a recognized
    /// constant division is the division
    fn finish(&mut self, id: BvId) -> BvId {
        let w = self.width(id);
        let k = self.known(id);
        if self.as_const(id).is_none() && (k.zero | k.one) == mask(w) {
            return self.mk_const(w, k.one);
        }
        if w > 1 && matches!(self.node(id), BvNode::ZExt { .. } | BvNode::Extract { .. } | BvNode::Add(..)) {
            if let Some(q) = self.check_magic_div(id) {
                return q;
            }
        }
        id
    }

    fn same_width(&self, a: BvId, b: BvId) -> u16 {
        let w = self.width(a);
        assert_eq!(w, self.width(b), "operand widths differ");
        w
    }

    fn zero(&mut self, w: u16) -> BvId {
        self.mk_const(w, 0)
    }

    // ---- sums

    pub fn mk_add(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        self.mk_lin(w, &[(a, 1), (b, 1)])
    }

    pub fn mk_sub(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        self.mk_lin(w, &[(a, 1), (b, mask(w))])
    }

    pub fn mk_neg(&mut self, a: BvId) -> BvId {
        let w = self.width(a);
        self.mk_lin(w, &[(a, mask(w))])
    }

    pub fn mk_mul(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(c) = self.as_const(b) {
            return self.mk_lin(w, &[(a, c)]);
        }
        if let Some(c) = self.as_const(a) {
            return self.mk_lin(w, &[(b, c)]);
        }
        let (ca, a) = self.split_coeff(a);
        let (cb, b) = self.split_coeff(b);
        let (p, q) = if a <= b { (a, b) } else { (b, a) };
        let prod = self.intern_raw(BvNode::Mul(p, q));
        let prod = self.finish(prod);
        let c = ca.wrapping_mul(cb) & mask(w);
        if c == 1 {
            prod
        } else {
            self.mk_lin(w, &[(prod, c)])
        }
    }

    /// `c·x` as `(c, x)`
    fn split_coeff(&self, id: BvId) -> (u128, BvId) {
        if let BvNode::Mul(x, c) = self.node(id) {
            if let Some(c) = self.as_const(c) {
                return (c, x);
            }
        }
        (1, id)
    }

    /// Adds `coeff·id` to the sum `terms + k` (mod 2^w); false when it is too big to flatten
    fn linear_into(&self, id: BvId, coeff: u128, w: u16, terms: &mut Vec<(BvId, u128)>, k: &mut u128, visits: &mut usize) -> bool {
        let m = mask(w);
        let mut stack = vec![(id, coeff & m)];
        while let Some((id, c)) = stack.pop() {
            *visits += 1;
            if *visits > MAX_VISITS || terms.len() > MAX_TERMS {
                return false;
            }
            match self.node(id) {
                BvNode::Const { val, .. } => *k = k.wrapping_add(c.wrapping_mul(val)) & m,
                BvNode::Add(a, b) => {
                    stack.push((b, c));
                    stack.push((a, c));
                }
                BvNode::Sub(a, b) => {
                    stack.push((b, c.wrapping_neg() & m));
                    stack.push((a, c));
                }
                // -a - 1, so a machine's a + !b + 1 is a - b
                BvNode::Not(a) => {
                    *k = k.wrapping_sub(c) & m;
                    stack.push((a, c.wrapping_neg() & m));
                }
                BvNode::Mul(a, b) => match (self.as_const(a), self.as_const(b)) {
                    (_, Some(cb)) => stack.push((a, c.wrapping_mul(cb) & m)),
                    (Some(ca), _) => stack.push((b, c.wrapping_mul(ca) & m)),
                    _ => terms.push((id, c)),
                },
                BvNode::Shl(a, b) => match self.as_const(b) {
                    Some(s) if s < w as u128 => stack.push((a, c.wrapping_mul(1 << s) & m)),
                    Some(_) => {}
                    None => terms.push((id, c)),
                },
                _ => terms.push((id, c)),
            }
        }
        true
    }

    /// `id` as sorted, merged `(term, coeff)` pairs and a constant
    fn lin_terms(&self, id: BvId) -> Option<(Vec<(BvId, u128)>, u128)> {
        let w = self.width(id);
        let (mut terms, mut k, mut visits) = (Vec::new(), 0, 0);
        if !self.linear_into(id, 1, w, &mut terms, &mut k, &mut visits) {
            return None;
        }
        Some((merge_terms(terms, w), k))
    }

    fn mk_lin(&mut self, w: u16, parts: &[(BvId, u128)]) -> BvId {
        let m = mask(w);
        let (mut terms, mut k, mut visits) = (Vec::new(), 0u128, 0usize);
        let mut ok = true;
        for &(id, c) in parts {
            ok = ok && self.linear_into(id, c, w, &mut terms, &mut k, &mut visits);
        }
        if !ok {
            // too big to normalize: exactly as asked
            let mut acc: Option<BvId> = None;
            for &(id, c) in parts {
                let c = c & m;
                if c == 0 {
                    continue;
                }
                let t = if c == 1 {
                    id
                } else {
                    let cc = self.mk_const(w, c);
                    self.intern_raw(BvNode::Mul(id, cc))
                };
                acc = Some(match acc {
                    None => t,
                    Some(a) => self.intern_raw(BvNode::Add(a, t)),
                });
            }
            return acc.unwrap_or_else(|| self.zero(w));
        }
        let terms = merge_terms(terms, w);
        if let (&[(t, c)], true) = (terms.as_slice(), k == m) {
            if c == m {
                return self.mk_not(t);
            }
        }
        let mut acc: Option<BvId> = None;
        for (t, c) in terms {
            let term = if c == 1 {
                t
            } else {
                let cc = self.mk_const(w, c);
                self.intern_raw(BvNode::Mul(t, cc))
            };
            acc = Some(match acc {
                None => term,
                Some(a) => self.intern_raw(BvNode::Add(a, term)),
            });
        }
        let r = match acc {
            None => return self.mk_const(w, k),
            Some(a) if k == 0 => a,
            Some(a) => {
                let kc = self.mk_const(w, k);
                self.intern_raw(BvNode::Add(a, kc))
            }
        };
        self.finish(r)
    }

    // ---- shifts and division

    pub fn mk_shl(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(s) = self.as_const(b) {
            if s >= w as u128 {
                return self.zero(w);
            }
            let p = self.mk_const(w, 1 << s);
            return self.mk_mul(a, p);
        }
        if self.as_const(a) == Some(0) {
            return a;
        }
        let id = self.intern_raw(BvNode::Shl(a, b));
        self.finish(id)
    }

    pub fn mk_lshr(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(s) = self.as_const(b) {
            if s >= w as u128 {
                return self.zero(w);
            }
            if s == 0 {
                return a;
            }
            // floor(floor(y / c) / 2^s) = floor(y / (c·2^s))
            if let BvNode::UDiv(y, c) = self.node(a) {
                if let Some(c) = self.as_const(c) {
                    if c != 0 && c >> (w as u128 - s) == 0 {
                        let cs = self.mk_const(w, c << s);
                        return self.mk_udiv(y, cs);
                    }
                }
            }
            let s = s as u16;
            let e = self.mk_extract(a, s, w - s);
            return self.mk_zext(e, w);
        }
        if self.as_const(a) == Some(0) {
            return a;
        }
        let id = self.intern_raw(BvNode::LShr(a, b));
        self.finish(id)
    }

    pub fn mk_ashr(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(s) = self.as_const(b) {
            if s == 0 {
                return a;
            }
            let s = s.min(w as u128 - 1) as u16;
            let e = self.mk_extract(a, s, w - s);
            return self.mk_sext(e, w);
        }
        let id = self.intern_raw(BvNode::AShr(a, b));
        self.finish(id)
    }

    pub fn mk_udiv(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(c) = self.as_const(b) {
            if let Some(x) = self.as_const(a) {
                return self.mk_const(w, super::dag::op_udiv(w, x, c));
            }
            match c {
                0 => return self.mk_const(w, mask(w)),
                1 => return a,
                c if c.is_power_of_two() => {
                    let s = self.mk_const(w, c.trailing_zeros() as u128);
                    return self.mk_lshr(a, s);
                }
                _ => {}
            }
            if let BvNode::ZExt { src, .. } = self.node(a) {
                let ws = self.width(src);
                if c > mask(ws) {
                    return self.zero(w);
                }
                let cc = self.mk_const(ws, c);
                let q = self.mk_udiv(src, cc);
                return self.mk_zext(q, w);
            }
        }
        let id = self.intern_raw(BvNode::UDiv(a, b));
        self.finish(id)
    }

    pub fn mk_urem(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(c) = self.as_const(b) {
            if let Some(x) = self.as_const(a) {
                return self.mk_const(w, super::dag::op_urem(x, c));
            }
            match c {
                0 => return a,
                1 => return self.zero(w),
                c if c.is_power_of_two() => {
                    let m = self.mk_const(w, c - 1);
                    return self.mk_and(a, m);
                }
                _ => {}
            }
            if let BvNode::ZExt { src, .. } = self.node(a) {
                let ws = self.width(src);
                if c > mask(ws) {
                    return a;
                }
                let cc = self.mk_const(ws, c);
                let r = self.mk_urem(src, cc);
                return self.mk_zext(r, w);
            }
        }
        let id = self.intern_raw(BvNode::URem(a, b));
        self.finish(id)
    }

    pub fn mk_sdiv(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(c) = self.as_const(b) {
            if let Some(x) = self.as_const(a) {
                return self.mk_const(w, super::dag::op_sdiv(w, x, c));
            }
            if c == 1 {
                return a;
            }
            if c == mask(w) {
                return self.mk_neg(a);
            }
            if let BvNode::SExt { src, .. } = self.node(a) {
                let ws = self.width(src);
                let cs = to_signed(c, w);
                let half = 1i128 << (ws - 1);
                if c != 0 && cs >= -half && cs < half {
                    let cc = self.mk_const(ws, c);
                    let q = self.mk_sdiv(src, cc);
                    return self.mk_sext(q, w);
                }
            }
            // a / −c = −(a / c) (exact in two's complement for every c but 0 and the minimum)
            if c >> (w - 1) & 1 == 1 && c != 1u128 << (w - 1) {
                let pc = self.mk_const(w, c.wrapping_neg());
                let q = self.mk_sdiv(a, pc);
                return self.mk_neg(q);
            }
        }
        let id = self.intern_raw(BvNode::SDiv(a, b));
        self.finish(id)
    }

    pub fn mk_srem(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if let Some(c) = self.as_const(b) {
            if let Some(x) = self.as_const(a) {
                return self.mk_const(w, super::dag::op_srem(w, x, c));
            }
            if c == 1 || c == mask(w) {
                return self.zero(w);
            }
        }
        let id = self.intern_raw(BvNode::SRem(a, b));
        self.finish(id)
    }

    // ---- bitwise

    pub fn mk_and(&mut self, a: BvId, b: BvId) -> BvId {
        self.mk_bitwise(Bw::And, a, b)
    }

    pub fn mk_or(&mut self, a: BvId, b: BvId) -> BvId {
        self.mk_bitwise(Bw::Or, a, b)
    }

    pub fn mk_xor(&mut self, a: BvId, b: BvId) -> BvId {
        self.mk_bitwise(Bw::Xor, a, b)
    }

    pub fn mk_not(&mut self, a: BvId) -> BvId {
        let w = self.width(a);
        let ones = self.mk_const(w, mask(w));
        self.mk_bitwise(Bw::Xor, a, ones)
    }

    fn bw_node(op: Bw, a: BvId, b: BvId) -> BvNode {
        match op {
            Bw::And => BvNode::And(a, b),
            Bw::Or => BvNode::Or(a, b),
            Bw::Xor => BvNode::Xor(a, b),
        }
    }

    fn mk_bitwise(&mut self, op: Bw, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        let m = mask(w);
        let mut ops: Vec<BvId> = Vec::new();
        let mut k = if op == Bw::And { m } else { 0 };
        let mut stack = vec![b, a];
        let mut visits = 0;
        while let Some(id) = stack.pop() {
            visits += 1;
            if visits > MAX_VISITS || ops.len() > MAX_TERMS {
                let (p, q) = if a <= b { (a, b) } else { (b, a) };
                let id = self.intern_raw(Self::bw_node(op, p, q));
                return self.finish(id);
            }
            match (op, self.node(id)) {
                (_, BvNode::Const { val, .. }) => match op {
                    Bw::And => k &= val,
                    Bw::Or => k |= val,
                    Bw::Xor => k ^= val,
                },
                (Bw::And, BvNode::And(x, y)) | (Bw::Or, BvNode::Or(x, y)) | (Bw::Xor, BvNode::Xor(x, y)) => {
                    stack.push(y);
                    stack.push(x);
                }
                (Bw::Xor, BvNode::Not(x)) => {
                    k ^= m;
                    stack.push(x);
                }
                _ => ops.push(id),
            }
        }
        ops.sort_unstable();
        if op == Bw::Xor {
            let mut out = Vec::with_capacity(ops.len());
            let mut i = 0;
            while i < ops.len() {
                if i + 1 < ops.len() && ops[i] == ops[i + 1] {
                    i += 2;
                } else {
                    out.push(ops[i]);
                    i += 1;
                }
            }
            ops = out;
        } else {
            ops.dedup();
            let absorbing = if op == Bw::And { 0 } else { m };
            if k == absorbing {
                return self.mk_const(w, k);
            }
            for &o in &ops {
                if let BvNode::Not(x) = self.node(o) {
                    if ops.binary_search(&x).is_ok() {
                        return self.mk_const(w, absorbing);
                    }
                }
            }
            // a constant that changes no bit the operands can take
            if op == Bw::And && k != m {
                let kz = ops.iter().fold(0, |acc, &o| acc | self.known(o).zero);
                if (!k & m) & !kz == 0 {
                    k = m;
                }
            }
            if op == Bw::Or && k != 0 {
                let ko = ops.iter().fold(0, |acc, &o| acc | self.known(o).one);
                if k & !ko == 0 {
                    k = 0;
                }
            }
        }
        if ops.is_empty() {
            return self.mk_const(w, k);
        }
        let mut acc = ops[0];
        for &o in &ops[1..] {
            acc = self.intern_raw(Self::bw_node(op, acc, o));
        }
        match op {
            Bw::And if k != m => {
                // one run of ones: a bit slice
                let lo = k.trailing_zeros() as u16;
                let len = k.count_ones() as u16;
                if k >> lo == mask(len) {
                    let e = self.mk_extract(acc, lo, len);
                    let e = if lo > 0 {
                        let z = self.zero(lo);
                        self.mk_concat(e, z)
                    } else {
                        e
                    };
                    return self.mk_zext(e, w);
                }
                let kc = self.mk_const(w, k);
                acc = self.intern_raw(BvNode::And(acc, kc));
            }
            Bw::Or if k != 0 => {
                let kc = self.mk_const(w, k);
                acc = self.intern_raw(BvNode::Or(acc, kc));
            }
            Bw::Xor if k == m => acc = self.intern_raw(BvNode::Not(acc)),
            Bw::Xor if k != 0 => {
                let kc = self.mk_const(w, k);
                acc = self.intern_raw(BvNode::Xor(acc, kc));
            }
            _ => {}
        }
        self.finish(acc)
    }

    // ---- predicates and selects

    pub fn mk_eq(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if a == b {
            return self.mk_bool(true);
        }
        if let (Some(x), Some(y)) = (self.as_const(a), self.as_const(b)) {
            return self.mk_bool(x == y);
        }
        let (ka, kb) = (self.known(a), self.known(b));
        if (ka.one & kb.zero) | (ka.zero & kb.one) != 0 {
            return self.mk_bool(false);
        }
        let (a, b) = if self.as_const(a).is_some() { (b, a) } else { (a, b) };
        if let Some(c) = self.as_const(b) {
            if w == 1 {
                return if c == 1 { a } else { self.mk_not(a) };
            }
            // t + k == c  ⇔  t == c − k
            if let BvNode::Add(t, kc) = self.node(a) {
                if let Some(kv) = self.as_const(kc) {
                    let d = self.mk_const(w, c.wrapping_sub(kv));
                    return self.mk_eq(t, d);
                }
            }
        }
        let (p, q) = if a <= b { (a, b) } else { (b, a) };
        let id = self.intern_raw(BvNode::Eq(p, q));
        self.finish(id)
    }

    pub fn mk_ne(&mut self, a: BvId, b: BvId) -> BvId {
        let e = self.mk_eq(a, b);
        self.mk_not(e)
    }

    fn urange(&self, id: BvId) -> (u128, u128) {
        let k = self.known(id);
        (k.one, !k.zero & mask(self.width(id)))
    }

    fn srange(&self, id: BvId) -> (i128, i128) {
        let w = self.width(id);
        let (k, m, sb) = (self.known(id), mask(w), 1u128 << (w - 1));
        let min = if k.zero & sb != 0 { k.one } else { k.one | sb };
        let max = if k.one & sb != 0 { !k.zero & m } else { !k.zero & m & !sb };
        (to_signed(min, w), to_signed(max, w))
    }

    pub fn mk_ult(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if a == b {
            return self.mk_bool(false);
        }
        let ((amin, amax), (bmin, bmax)) = (self.urange(a), self.urange(b));
        if amax < bmin {
            return self.mk_bool(true);
        }
        if amin >= bmax {
            return self.mk_bool(false);
        }
        if self.as_const(b) == Some(1) {
            let z = self.zero(w);
            return self.mk_eq(a, z);
        }
        if self.as_const(a) == Some(0) {
            let z = self.zero(w);
            return self.mk_ne(b, z);
        }
        if w == 1 {
            let na = self.mk_not(a);
            return self.mk_and(na, b);
        }
        let id = self.intern_raw(BvNode::ULt(a, b));
        self.finish(id)
    }

    pub fn mk_slt(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        if a == b {
            return self.mk_bool(false);
        }
        let ((amin, amax), (bmin, bmax)) = (self.srange(a), self.srange(b));
        if amax < bmin {
            return self.mk_bool(true);
        }
        if amin >= bmax {
            return self.mk_bool(false);
        }
        if w == 1 {
            // 1 is −1
            let nb = self.mk_not(b);
            return self.mk_and(a, nb);
        }
        let id = self.intern_raw(BvNode::SLt(a, b));
        self.finish(id)
    }

    pub fn mk_ule(&mut self, a: BvId, b: BvId) -> BvId {
        let lt = self.mk_ult(b, a);
        self.mk_not(lt)
    }

    pub fn mk_sle(&mut self, a: BvId, b: BvId) -> BvId {
        let lt = self.mk_slt(b, a);
        self.mk_not(lt)
    }

    pub fn mk_ite(&mut self, cond: BvId, then_v: BvId, else_v: BvId) -> BvId {
        assert_eq!(self.width(cond), 1, "ite condition is not 1 bit");
        let w = self.same_width(then_v, else_v);
        if let Some(c) = self.as_const(cond) {
            return if c == 1 { then_v } else { else_v };
        }
        if then_v == else_v {
            return then_v;
        }
        if let BvNode::Not(c) = self.node(cond) {
            return self.mk_ite(c, else_v, then_v);
        }
        if let BvNode::Ite { cond: c2, then_v: t2, .. } = self.node(then_v) {
            if c2 == cond {
                return self.mk_ite(cond, t2, else_v);
            }
        }
        if let BvNode::Ite { cond: c2, else_v: e2, .. } = self.node(else_v) {
            if c2 == cond {
                return self.mk_ite(cond, then_v, e2);
            }
        }
        if w == 1 {
            match (self.as_const(then_v), self.as_const(else_v)) {
                (Some(1), _) => return self.mk_or(cond, else_v),
                (Some(_), _) => {
                    let nc = self.mk_not(cond);
                    return self.mk_and(nc, else_v);
                }
                (_, Some(0)) => return self.mk_and(cond, then_v),
                (_, Some(_)) => {
                    let nc = self.mk_not(cond);
                    return self.mk_or(nc, then_v);
                }
                _ => {}
            }
        }
        let id = self.intern_raw(BvNode::Ite { cond, then_v, else_v });
        self.finish(id)
    }

    // ---- bit counts and permutations

    fn mk_unary(&mut self, node: BvNode) -> BvId {
        let id = self.intern_raw(node);
        let w = self.width(id);
        if let Some(v) = self.fold(node, w) {
            return self.mk_const(w, v);
        }
        self.finish(id)
    }

    /// `node`'s value when every operand is a constant
    fn fold(&self, node: BvNode, w: u16) -> Option<u128> {
        let mut all = true;
        let mut probe = |c: BvId| all &= self.as_const(c).is_some();
        match node {
            BvNode::FpAtom { args, arity, .. } => args[..arity as usize].iter().for_each(|&a| probe(a)),
            BvNode::Popcnt(a) | BvNode::Clz(a) | BvNode::Ctz(a) | BvNode::Bswap(a) | BvNode::BitRev(a) => probe(a),
            _ => return None,
        }
        if !all {
            return None;
        }
        self.apply(node, w, |c| self.as_const(c))
    }

    pub fn mk_popcnt(&mut self, a: BvId) -> BvId {
        // popcnt(!a) = w − popcnt(a)
        if let BvNode::Not(inner) = self.node(a) {
            let w = self.width(a);
            let p = self.mk_popcnt(inner);
            let k = self.mk_const(w, w as u128);
            return self.mk_sub(k, p);
        }
        self.mk_unary(BvNode::Popcnt(a))
    }

    pub fn mk_clz(&mut self, a: BvId) -> BvId {
        self.mk_unary(BvNode::Clz(a))
    }

    pub fn mk_ctz(&mut self, a: BvId) -> BvId {
        self.mk_unary(BvNode::Ctz(a))
    }

    pub fn mk_bswap(&mut self, a: BvId) -> BvId {
        if self.width(a) == 8 {
            return a;
        }
        self.mk_unary(BvNode::Bswap(a))
    }

    pub fn mk_bitrev(&mut self, a: BvId) -> BvId {
        if self.width(a) == 1 {
            return a;
        }
        self.mk_unary(BvNode::BitRev(a))
    }

    // ---- slices and extensions

    pub fn mk_extract(&mut self, src: BvId, lo: u16, width: u16) -> BvId {
        self.extract_at(src, lo, width, 0)
    }

    fn extract_at(&mut self, x: BvId, lo: u16, w: u16, depth: u32) -> BvId {
        let wx = self.width(x);
        assert!(w >= 1 && lo as u32 + w as u32 <= wx as u32, "extract past the source");
        if lo == 0 && w == wx {
            return x;
        }
        if let Some(v) = self.as_const(x) {
            return self.mk_const(w, v >> lo);
        }
        let push = depth < PUSH_DEPTH;
        let d = depth + 1;
        match self.node(x) {
            BvNode::Extract { src, lo: l2, .. } => return self.extract_at(src, l2 + lo, w, depth),
            BvNode::Concat(hi, low) => {
                let wl = self.width(low);
                if lo + w <= wl {
                    return self.extract_at(low, lo, w, depth);
                }
                if lo >= wl {
                    return self.extract_at(hi, lo - wl, w, depth);
                }
                let h = self.extract_at(hi, 0, lo + w - wl, depth);
                let l = self.extract_at(low, lo, wl - lo, depth);
                return self.mk_concat(h, l);
            }
            BvNode::ZExt { src, .. } => {
                let ws = self.width(src);
                if lo + w <= ws {
                    return self.extract_at(src, lo, w, depth);
                }
                if lo >= ws {
                    return self.zero(w);
                }
                let e = self.extract_at(src, lo, ws - lo, depth);
                return self.mk_zext(e, w);
            }
            BvNode::SExt { src, .. } => {
                let ws = self.width(src);
                if lo + w <= ws {
                    return self.extract_at(src, lo, w, depth);
                }
                let l = lo.min(ws - 1);
                let e = self.extract_at(src, l, ws - l, depth);
                return self.mk_sext(e, w);
            }
            BvNode::Mul(y, c) => {
                if let Some(c) = self.as_const(c).filter(|c| c.is_power_of_two()) {
                    // bits of y << t
                    let t = c.trailing_zeros() as u16;
                    if lo + w <= t {
                        return self.zero(w);
                    }
                    if lo >= t {
                        return self.extract_at(y, lo - t, w, depth);
                    }
                    let e = self.extract_at(y, 0, lo + w - t, depth);
                    let z = self.zero(t - lo);
                    return self.mk_concat(e, z);
                }
                if push && lo == 0 {
                    let (a, b) = (y, c);
                    let ea = self.extract_at(a, 0, w, d);
                    let eb = self.extract_at(b, 0, w, d);
                    return self.mk_mul(ea, eb);
                }
            }
            BvNode::Add(a, b) | BvNode::Sub(a, b) if push && lo == 0 => {
                let ea = self.extract_at(a, 0, w, d);
                let eb = self.extract_at(b, 0, w, d);
                return if matches!(self.node(x), BvNode::Add(..)) { self.mk_add(ea, eb) } else { self.mk_sub(ea, eb) };
            }
            BvNode::Add(..) if push => {
                if let Some(r) = self.slice_sum(x, lo, w, d) {
                    return r;
                }
            }
            BvNode::And(a, b) | BvNode::Or(a, b) | BvNode::Xor(a, b) if push => {
                let ea = self.extract_at(a, lo, w, d);
                let eb = self.extract_at(b, lo, w, d);
                return match self.node(x) {
                    BvNode::And(..) => self.mk_and(ea, eb),
                    BvNode::Or(..) => self.mk_or(ea, eb),
                    _ => self.mk_xor(ea, eb),
                };
            }
            BvNode::Not(a) if push => {
                let e = self.extract_at(a, lo, w, d);
                return self.mk_not(e);
            }
            BvNode::Ite { cond, then_v, else_v } if push => {
                let t = self.extract_at(then_v, lo, w, d);
                let e = self.extract_at(else_v, lo, w, d);
                return self.mk_ite(cond, t, e);
            }
            _ => {}
        }
        let id = self.intern_raw(BvNode::Extract { src: x, lo, width: w });
        self.finish(id)
    }

    fn pieces(&self, id: BvId, out: &mut Vec<Piece>) {
        match self.node(id) {
            BvNode::Concat(hi, lo) => {
                self.pieces(hi, out);
                self.pieces(lo, out);
            }
            BvNode::ZExt { src, width } => {
                out.push(Piece::Bits(0, width - self.width(src)));
                self.pieces(src, out);
            }
            BvNode::Const { width, val } => out.push(Piece::Bits(val, width)),
            BvNode::Extract { src, lo, width } => out.push(Piece::Slice(src, lo, width)),
            _ => out.push(Piece::Slice(id, 0, self.width(id))),
        }
    }

    fn piece_node(&mut self, p: Piece) -> BvId {
        match p {
            Piece::Bits(v, w) => self.mk_const(w, v),
            Piece::Slice(s, lo, w) => self.extract_at(s, lo, w, PUSH_DEPTH),
            Piece::Joined(s, lo, w) => self.extract_at(s, lo, w, 0),
        }
    }

    /// Whether `mk_extract` of `x` may build something other than an `Extract` of `x` (it pushes
    /// slices of these through to their operands)
    fn slices_apart(&self, x: BvId) -> bool {
        matches!(self.node(x), BvNode::Add(..) | BvNode::Sub(..) | BvNode::Mul(..) | BvNode::And(..) | BvNode::Or(..) | BvNode::Xor(..) | BvNode::Not(..) | BvNode::Ite { .. })
    }

    /// `hi ++ lo` as one piece when they are adjacent bits of one value: two slices of it that
    /// touch, or a slice of it and a piece that is the normalized slice of it next to that one
    /// (`concat(extract(x, l + w, v), extract(x, l, w))` is `extract(x, l, w + v)` even when
    /// `extract(x, l, w)` became a sum of the operands' slices)
    fn merge_pieces(&mut self, hi: Piece, lo: Piece) -> Option<Piece> {
        if let (Piece::Bits(v1, w1), Piece::Bits(v2, w2)) = (hi, lo) {
            return Some(Piece::Bits((v1 << w2) | v2, w1 + w2));
        }
        let ((s1, l1, w1), (s2, l2, w2)) = (hi.slice()?, lo.slice()?);
        let joined = matches!(hi, Piece::Joined(..)) || matches!(lo, Piece::Joined(..));
        if s1 == s2 && l1 == l2 + w2 {
            return Some(if joined { Piece::Joined(s1, l2, w1 + w2) } else { Piece::Slice(s1, l2, w1 + w2) });
        }
        if l1 >= w2 && self.slices_apart(s1) {
            let below = self.extract_at(s1, l1 - w2, w2, 0);
            if below == self.piece_node(lo) {
                return Some(Piece::Joined(s1, l1 - w2, w1 + w2));
            }
        }
        if l2 + w2 + w1 <= self.width(s2) && self.slices_apart(s2) {
            let above = self.extract_at(s2, l2 + w2, w1, 0);
            if above == self.piece_node(hi) {
                return Some(Piece::Joined(s2, l2, w1 + w2));
            }
        }
        None
    }

    /// `extract(x, lo, w)` (`lo > 0`) of the sum `x` as a sum of its parts' slices, where known
    /// bits prove the parts' low `lo` bits never carry into bit `lo`: every part when the most
    /// those bits can hold adds up below `2^lo`, else the parts whose low bits are all zero apart
    /// from the rest's sum
    fn slice_sum(&mut self, x: BvId, lo: u16, w: u16, depth: u32) -> Option<BvId> {
        let wx = self.width(x);
        let (terms, k) = self.lin_terms(x)?;
        let lm = mask(lo);
        let mut parts: Vec<BvId> = Vec::with_capacity(terms.len() + 1);
        for (t, c) in terms {
            // c·t as the sum holds it
            parts.push(self.mk_lin(wx, &[(t, c)]));
        }
        if k != 0 {
            parts.push(self.mk_const(wx, k));
        }
        let maxes: Vec<u128> = parts.iter().map(|&p| !self.known(p).zero & lm).collect();
        let fits = maxes.iter().try_fold(0u128, |acc, &m| acc.checked_add(m).filter(|&s| s <= lm)).is_some();
        if !fits {
            let (mut zero, mut rest) = (Vec::new(), Vec::new());
            for (&p, &m) in parts.iter().zip(&maxes) {
                if m == 0 {
                    zero.push(p);
                } else {
                    rest.push(p);
                }
            }
            let (Some((&first, more)), false) = (rest.split_first(), zero.is_empty()) else { return None };
            let mut sum = first;
            for &p in more {
                sum = self.mk_add(sum, p);
            }
            zero.push(sum);
            parts = zero;
        }
        let mut acc: Option<BvId> = None;
        for p in parts {
            let e = self.extract_at(p, lo, w, depth);
            acc = Some(match acc {
                None => e,
                Some(a) => self.mk_add(a, e),
            });
        }
        acc
    }

    pub fn mk_concat(&mut self, hi: BvId, lo: BvId) -> BvId {
        let total = self.width(hi) + self.width(lo);
        assert!(total <= MAX_WIDTH, "concat wider than 128 bits");
        let mut raw = Vec::new();
        self.pieces(hi, &mut raw);
        self.pieces(lo, &mut raw);
        let mut ps: Vec<Piece> = Vec::with_capacity(raw.len());
        for p in raw {
            ps.push(p);
            // a merge can open one with the piece above
            while ps.len() >= 2 {
                let Some(m) = self.merge_pieces(ps[ps.len() - 2], ps[ps.len() - 1]) else { break };
                ps.pop();
                *ps.last_mut().unwrap() = m;
            }
        }
        let (lead, rest) = match ps[0] {
            Piece::Bits(0, _) if ps.len() > 1 => (true, &ps[1..]),
            _ => (false, &ps[..]),
        };
        let mut acc = self.piece_node(rest[0]);
        for &p in &rest[1..] {
            let n = self.piece_node(p);
            acc = self.intern_raw(BvNode::Concat(acc, n));
        }
        let acc = self.finish(acc);
        if lead {
            self.mk_zext(acc, total)
        } else {
            acc
        }
    }

    pub fn mk_zext(&mut self, src: BvId, width: u16) -> BvId {
        let ws = self.width(src);
        if width == ws {
            return src;
        }
        if let Some(v) = self.as_const(src) {
            return self.mk_const(width, v);
        }
        match self.node(src) {
            BvNode::ZExt { src: inner, .. } => return self.mk_zext(inner, width),
            // a low slice of a value whose dropped bits are known zero is the value
            BvNode::Extract { src: inner, lo: 0, .. } => {
                let wi = self.width(inner);
                let dropped = mask(width.min(wi)) & !mask(ws);
                if self.known(inner).zero & dropped == dropped {
                    return if width <= wi { self.mk_extract(inner, 0, width) } else { self.mk_zext(inner, width) };
                }
            }
            _ => {}
        }
        let id = self.intern_raw(BvNode::ZExt { src, width });
        self.finish(id)
    }

    pub fn mk_sext(&mut self, src: BvId, width: u16) -> BvId {
        let ws = self.width(src);
        if width == ws {
            return src;
        }
        if let Some(v) = self.as_const(src) {
            return self.mk_const(width, super::dag::from_signed(to_signed(v, ws), width));
        }
        match self.node(src) {
            BvNode::SExt { src: inner, .. } => return self.mk_sext(inner, width),
            BvNode::ZExt { src: inner, .. } => return self.mk_zext(inner, width),
            _ => {}
        }
        if self.known(src).zero >> (ws - 1) & 1 == 1 {
            return self.mk_zext(src, width);
        }
        let id = self.intern_raw(BvNode::SExt { src, width });
        self.finish(id)
    }

    /// `id` as `width / word` words, least significant first (how 256- and 512-bit values travel)
    pub fn split_words(&mut self, id: BvId, word: u16) -> Vec<BvId> {
        let w = self.width(id);
        assert!(word >= 1 && w % word == 0, "{} bits do not split into {}-bit words", w, word);
        (0..w / word).map(|i| self.mk_extract(id, i * word, word)).collect()
    }

    /// Two multi-word values equal word for word
    pub fn mk_eq_words(&mut self, a: &[BvId], b: &[BvId]) -> BvId {
        assert_eq!(a.len(), b.len(), "word counts differ");
        let mut acc = self.mk_bool(true);
        for (&x, &y) in a.iter().zip(b) {
            let e = self.mk_eq(x, y);
            acc = self.mk_and(acc, e);
        }
        acc
    }

    /// The high half of the unsigned double-width product
    pub fn mk_umulhi(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        assert!(w <= MAX_WIDTH / 2, "multiply-high wider than 64 bits");
        let (za, zb) = (self.mk_zext(a, 2 * w), self.mk_zext(b, 2 * w));
        let p = self.mk_mul(za, zb);
        self.mk_extract(p, w, w)
    }

    /// The high half of the signed double-width product
    pub fn mk_smulhi(&mut self, a: BvId, b: BvId) -> BvId {
        let w = self.same_width(a, b);
        assert!(w <= MAX_WIDTH / 2, "multiply-high wider than 64 bits");
        let (sa, sb) = (self.mk_sext(a, 2 * w), self.mk_sext(b, 2 * w));
        let p = self.mk_mul(sa, sb);
        self.mk_extract(p, w, w)
    }

    // ---- floating point

    /// An exact-IEEE float op on `args` with a `width`-bit result
    pub fn mk_fp(&mut self, kind: FpOpKind, width: u16, args: &[BvId]) -> BvId {
        assert_eq!(args.len(), kind.arity() as usize, "{:?} takes {} arguments", kind, kind.arity());
        let mut a = [BvId::NONE; 3];
        a[..args.len()].copy_from_slice(args);
        if matches!(kind, FpOpKind::FAdd | FpOpKind::FMul) && self.fp_nan_host && a[1] < a[0] {
            a.swap(0, 1);
        }
        self.mk_unary(BvNode::FpAtom { kind, width, args: a, arity: args.len() as u8 })
    }

    /// Float negation: the sign bit flipped, exactly as IEEE 754 defines it
    pub fn mk_fneg(&mut self, x: BvId) -> BvId {
        let w = self.width(x);
        let s = self.mk_const(w, 1 << (w - 1));
        self.mk_xor(x, s)
    }

    /// Float absolute value: the sign bit cleared
    pub fn mk_fabs(&mut self, x: BvId) -> BvId {
        let w = self.width(x);
        let m = self.mk_const(w, mask(w) >> 1);
        self.mk_and(x, m)
    }

    // ---- memory

    pub fn mk_store(&mut self, mem: MemId, ptr: SymPtr, val: BvId) -> MemId {
        self.intern_mem(MemNode::Store { mem, region: ptr.region, offset: ptr.off, val })
    }

    /// `bytes` bytes at `ptr`, looking through every store a constant distance from it
    pub fn mk_load(&mut self, mem: MemId, ptr: SymPtr, bytes: u8) -> BvId {
        assert!((1..=16).contains(&bytes), "a load reads 1 to 16 bytes");
        assert_eq!(self.width(ptr.off), ADDR_WIDTH, "memory offsets are 64-bit");
        let mut m = mem;
        loop {
            match self.mem(m) {
                MemNode::Init => {
                    if let Some(a) = self.as_const(ptr.off) {
                        return self.init_bytes(ptr.region, a, bytes);
                    }
                    break;
                }
                MemNode::Store { mem: prev, region, offset, val } => {
                    if region != ptr.region {
                        m = prev;
                        continue;
                    }
                    let Some(d) = self.const_delta(ptr.off, offset) else { break };
                    let sb = (self.width(val) / 8) as u128;
                    let rel = |k: u128| d.wrapping_add(k) & mask(ADDR_WIDTH);
                    let inside = (0..bytes as u128).filter(|&k| rel(k) < sb).count();
                    if inside == 0 {
                        m = prev;
                        continue;
                    }
                    if inside == bytes as usize {
                        return self.mk_extract(val, 8 * rel(0) as u16, 8 * bytes as u16);
                    }
                    // straddles the store: byte by byte
                    let mut acc: Option<BvId> = None;
                    for k in (0..bytes as u128).rev() {
                        let byte = if rel(k) < sb {
                            self.mk_extract(val, 8 * rel(k) as u16, 8)
                        } else {
                            let kc = self.mk_const(ADDR_WIDTH, k);
                            let off = self.mk_add(ptr.off, kc);
                            self.mk_load(prev, SymPtr { region: ptr.region, off }, 1)
                        };
                        acc = Some(match acc {
                            None => byte,
                            Some(hi) => self.mk_concat(hi, byte),
                        });
                    }
                    return acc.unwrap();
                }
            }
        }
        let id = self.intern_raw(BvNode::Load { mem: m, region: ptr.region, offset: ptr.off, bytes });
        self.finish(id)
    }

    fn init_bytes(&mut self, region: u16, addr: u128, bytes: u8) -> BvId {
        let r = self.region(region);
        let mut acc: Option<BvId> = None;
        for k in (0..bytes as u128).rev() {
            let a = addr.wrapping_add(k) & mask(ADDR_WIDTH);
            let byte = if a < r.cap as u128 { self.mk_var(r.base_var + a as u16, 8) } else { self.zero(8) };
            acc = Some(match acc {
                None => byte,
                Some(hi) => self.mk_concat(hi, byte),
            });
        }
        acc.unwrap()
    }

    /// `a − b` when it is a constant
    fn const_delta(&self, a: BvId, b: BvId) -> Option<u128> {
        if a == b {
            return Some(0);
        }
        let w = self.width(a);
        let (mut terms, mut k, mut visits) = (Vec::new(), 0, 0);
        if !self.linear_into(a, 1, w, &mut terms, &mut k, &mut visits) || !self.linear_into(b, mask(w), w, &mut terms, &mut k, &mut visits) {
            return None;
        }
        merge_terms(terms, w).is_empty().then_some(k)
    }

    /// The memory-safety obligation of a `bytes`-byte access at `off` into a region `region_len`
    /// bytes long: `off + bytes <= region_len` without overflow (1 bit)
    pub fn assert_safe_access(&mut self, off: BvId, bytes: u32, region_len: BvId) -> BvId {
        let w = self.width(off).max(self.width(region_len)) + 1;
        assert!(w <= MAX_WIDTH, "offsets too wide to check");
        let o = self.mk_zext(off, w);
        let n = self.mk_const(w, bytes as u128);
        let end = self.mk_add(o, n);
        let len = self.mk_zext(region_len, w);
        self.mk_ule(end, len)
    }

    // ---- constant division (Granlund-Montgomery)

    fn umax(&self, id: BvId) -> u128 {
        !self.known(id).zero & mask(self.width(id))
    }

    /// Recognizes a multiply-high, shift (and add or sign fix-up) computation of `x / d` for a
    /// constant `d` and proves it exact for every `x` in pure integer arithmetic; the division it
    /// computes, or `None`. Unsigned: `floor(x·m / 2^l)` (the add-correction form
    /// `((x − t) >> 1) + t` with `t = floor(x·m' / 2^l')` is `m = 2^l' + m'`); signed:
    /// `floor(x·m / 2^l) + [x < 0]`, negated for a negative divisor.
    pub fn check_magic_div(&mut self, id: BvId) -> Option<BvId> {
        let w = self.width(id);
        if let Some(f) = self.floor_mul_u(id, 0) {
            // a power of two divides by shifting, the form every shift already has
            if f.m.is_power_of_two() {
                return None;
            }
            let n = self.width(f.x);
            let d = magic_divisor(f.m, f.l, self.umax(f.x))?;
            if d < 2 || d > mask(n) {
                return None;
            }
            let dc = self.mk_const(n, d);
            let q = self.mk_udiv(f.x, dc);
            return Some(self.fit_width(q, w, false));
        }
        let (x, m, l, negate) = self.sdiv_shape(id)?;
        let n = self.width(x);
        if m <= 0 || n < 2 {
            return None;
        }
        let m = m as u128;
        let half = 1u128 << (n - 1);
        // x >= 0: floor(x·m / 2^l) = floor(x / d) for every x < 2^(n−1)
        let d = magic_divisor(m, l, half - 1)?;
        if d < 2 || d >= half {
            return None;
        }
        // x < 0, z = −x: the +1 turns floor into truncation unless 2^l divides z·m for some z < 2^(n−1) ...
        if (l as i64) - (m.trailing_zeros() as i64) < n as i64 - 1 {
            return None;
        }
        // ... and at x = MIN, ceil(2^(n−1)·m / 2^l) = floor(2^(n−1) / d) + 1
        if mul_shr_ceil(half, m, l)? != half / d + 1 {
            return None;
        }
        let dc = self.mk_const(n, d);
        let q = self.mk_sdiv(x, dc);
        let q = if negate { self.mk_neg(q) } else { q };
        Some(self.fit_width(q, w, true))
    }

    fn fit_width(&mut self, q: BvId, w: u16, signed: bool) -> BvId {
        let n = self.width(q);
        if n < w {
            if signed {
                self.mk_sext(q, w)
            } else {
                self.mk_zext(q, w)
            }
        } else if n > w {
            self.mk_extract(q, 0, w)
        } else {
            q
        }
    }

    fn floor_mul_u(&self, id: BvId, depth: u32) -> Option<FloorMul> {
        if depth > MATCH_DEPTH {
            return None;
        }
        match self.node(id) {
            BvNode::ZExt { src, .. } => self.floor_mul_u(src, depth + 1),
            BvNode::Extract { src, lo, width } => {
                let f = match self.node(src) {
                    BvNode::Mul(p, c) => {
                        let c = self.as_const(c)?;
                        let x = match self.node(p) {
                            BvNode::ZExt { src: x, .. } => x,
                            _ => p,
                        };
                        // the product never wraps
                        let prod = mul_shr(self.umax(x), c, 0)?;
                        if prod > mask(self.width(src)) {
                            return None;
                        }
                        FloorMul { x, m: c, l: 0, ub: prod }
                    }
                    // any value is floor(x·1 / 2^0)
                    _ => self.floor_mul_u(src, depth + 1).unwrap_or(FloorMul { x: src, m: 1, l: 0, ub: self.umax(src) }),
                };
                let ub = f.ub >> lo;
                if ub > mask(width) {
                    return None;
                }
                Some(FloorMul { l: f.l + lo as u32, ub, ..f })
            }
            BvNode::Add(..) => self.halving_add_u(id, depth),
            _ => None,
        }
    }

    /// `((x − t) >> 1) + t = floor((x + t) / 2)` for `t = floor(x·m / 2^l) <= x`
    fn halving_add_u(&self, id: BvId, depth: u32) -> Option<FloorMul> {
        let w = self.width(id);
        let (terms, k) = self.lin_terms(id)?;
        if k != 0 || terms.len() != 2 || terms[0].1 != 1 || terms[1].1 != 1 {
            return None;
        }
        for (v, t) in [(terms[0].0, terms[1].0), (terms[1].0, terms[0].0)] {
            let BvNode::ZExt { src: e, .. } = self.node(v) else { continue };
            let BvNode::Extract { src: u, lo: 1, width: ew } = self.node(e) else { continue };
            if ew + 1 != w {
                continue;
            }
            let Some(ft) = self.floor_mul_u(t, depth + 1) else { continue };
            if ft.l < 128 && ft.m > 1u128 << ft.l {
                continue;
            }
            let Some((uterms, uk)) = self.lin_terms(u) else { continue };
            let is_x = |n: BvId| n == ft.x || matches!(self.node(n), BvNode::ZExt { src, .. } if src == ft.x);
            let x_minus_t = uk == 0
                && uterms.len() == 2
                && uterms.iter().any(|&(n, c)| n == t && c == mask(w))
                && uterms.iter().any(|&(n, c)| c == 1 && is_x(n));
            if !x_minus_t {
                continue;
            }
            let m = ft.m.checked_add(1u128.checked_shl(ft.l)?)?;
            return Some(FloorMul { x: ft.x, m, l: ft.l + 1, ub: self.umax(ft.x) });
        }
        None
    }

    fn floor_mul_s(&self, id: BvId, depth: u32) -> Option<FloorMulS> {
        if depth > MATCH_DEPTH {
            return None;
        }
        match self.node(id) {
            BvNode::SExt { src, .. } => self.floor_mul_s(src, depth + 1),
            BvNode::Extract { src, lo, width } => {
                let f = match self.node(src) {
                    BvNode::Mul(p, c) => {
                        let c = self.as_const(c)?;
                        let wp = self.width(src);
                        let BvNode::SExt { src: x, .. } = self.node(p) else { return None };
                        let m = to_signed(c, wp);
                        // the product never wraps
                        if m == 0 || !floor_mul_fits(self.width(x), m, 0, wp) {
                            return None;
                        }
                        FloorMulS { x, m, l: 0 }
                    }
                    // any value is floor(x·1 / 2^0)
                    _ => self.floor_mul_s(src, depth + 1).unwrap_or(FloorMulS { x: src, m: 1, l: 0 }),
                };
                // the slice keeps the whole signed quotient
                let l = f.l + lo as u32;
                if !floor_mul_fits(self.width(f.x), f.m, l, width) {
                    return None;
                }
                Some(FloorMulS { l, ..f })
            }
            BvNode::Add(..) => {
                // floor(x·m / 2^l) + x = floor(x·(m + 2^l) / 2^l)
                let w = self.width(id);
                let (terms, k) = self.lin_terms(id)?;
                if k != 0 || terms.len() != 2 || terms[0].1 != 1 || terms[1].1 != 1 {
                    return None;
                }
                for (t, xx) in [(terms[0].0, terms[1].0), (terms[1].0, terms[0].0)] {
                    let Some(f) = self.floor_mul_s(t, depth + 1) else { continue };
                    if !(xx == f.x || matches!(self.node(xx), BvNode::SExt { src, .. } if src == f.x)) || f.l > 125 {
                        continue;
                    }
                    let m = f.m.checked_add(1i128 << f.l)?;
                    if m == 0 || !floor_mul_fits(self.width(f.x), m, f.l, w) {
                        return None;
                    }
                    return Some(FloorMulS { x: f.x, m, l: f.l });
                }
                None
            }
            _ => None,
        }
    }

    /// `±(floor(x·m / 2^l) + [x < 0])` as `(x, m, l, negated)`
    fn sdiv_shape(&mut self, id: BvId) -> Option<(BvId, i128, u32, bool)> {
        if !matches!(self.node(id), BvNode::Add(..)) {
            return None;
        }
        let w = self.width(id);
        let (terms, k) = self.lin_terms(id)?;
        if k != 0 || terms.len() != 2 {
            return None;
        }
        let neg1 = mask(w);
        for (i, j) in [(0, 1), (1, 0)] {
            let ((t, ct), (f, cf)) = (terms[i], terms[j]);
            let Some(fm) = self.floor_mul_s(t, 0) else { continue };
            // the fix-up is the sign of x (or of t: the same when m > 0), +[x < 0] zero-extended
            // and −[x < 0] sign-extended
            let (e, up) = match self.node(f) {
                BvNode::ZExt { src, .. } => (src, true),
                BvNode::SExt { src, .. } => (src, false),
                _ => continue,
            };
            let nx = self.width(fm.x);
            let sign_x = self.mk_extract(fm.x, nx - 1, 1);
            let sign_t = self.mk_extract(t, w - 1, 1);
            if e != sign_x && e != sign_t {
                continue;
            }
            let plus = (up && cf == 1) || (!up && cf == neg1);
            let minus = (up && cf == neg1) || (!up && cf == 1);
            if ct == 1 && plus {
                return Some((fm.x, fm.m, fm.l, false));
            }
            if ct == neg1 && minus {
                return Some((fm.x, fm.m, fm.l, true));
            }
        }
        None
    }

    // ---- known bits

    /// Bits of `node` (of width `w`) fixed in every value it takes
    pub(super) fn known_of(&self, node: BvNode, w: u16) -> KnownBits {
        let m = mask(w);
        let k = |id: BvId| self.known[id.idx()];
        let cst = |id: BvId| self.as_const(id);
        let unknown = KnownBits::default();
        let below = |hi: u32| m & !low_mask(hi);
        let r = match node {
            BvNode::Const { val, .. } => KnownBits { zero: !val, one: val },
            BvNode::And(a, b) => {
                let (x, y) = (k(a), k(b));
                KnownBits { zero: x.zero | y.zero, one: x.one & y.one }
            }
            BvNode::Or(a, b) => {
                let (x, y) = (k(a), k(b));
                KnownBits { zero: x.zero & y.zero, one: x.one | y.one }
            }
            BvNode::Xor(a, b) => {
                let (x, y) = (k(a), k(b));
                let known = (x.zero | x.one) & (y.zero | y.one);
                let v = x.one ^ y.one;
                KnownBits { zero: known & !v, one: known & v }
            }
            BvNode::Not(a) => KnownBits { zero: k(a).one, one: k(a).zero },
            BvNode::Add(a, b) => add_known(k(a), k(b), w, false),
            BvNode::Sub(a, b) => add_known(k(a), KnownBits { zero: k(b).one, one: k(b).zero }, w, true),
            BvNode::Mul(a, b) => {
                let pow = |c: Option<u128>| c.filter(|c| c.is_power_of_two()).map(|c| c.trailing_zeros());
                if let Some(s) = pow(cst(b)) {
                    shl_known(k(a), s, w)
                } else if let Some(s) = pow(cst(a)) {
                    shl_known(k(b), s, w)
                } else {
                    let tz = (k(a).zero.trailing_ones() + k(b).zero.trailing_ones()).min(w as u32);
                    KnownBits { zero: low_mask(tz), one: 0 }
                }
            }
            BvNode::Shl(a, b) => match cst(b) {
                Some(s) if s < w as u128 => shl_known(k(a), s as u32, w),
                Some(_) => KnownBits { zero: m, one: 0 },
                None => KnownBits { zero: low_mask(k(a).zero.trailing_ones().min(w as u32)), one: 0 },
            },
            BvNode::LShr(a, b) => match cst(b) {
                Some(s) if s < w as u128 => {
                    let (x, s) = (k(a), s as u32);
                    KnownBits { zero: (x.zero >> s) | (m & !(m >> s)), one: x.one >> s }
                }
                Some(_) => KnownBits { zero: m, one: 0 },
                None => KnownBits { zero: below(bit_len(!k(a).zero & m)), one: 0 },
            },
            BvNode::AShr(a, b) => match cst(b) {
                Some(s) => {
                    let (x, s) = (k(a), s.min(w as u128 - 1) as u32);
                    KnownBits { zero: ashr_bits(x.zero, s, w), one: ashr_bits(x.one, s, w) }
                }
                None => unknown,
            },
            BvNode::Popcnt(_) | BvNode::Clz(_) | BvNode::Ctz(_) => KnownBits { zero: below(bit_len(w as u128)), one: 0 },
            BvNode::Bswap(a) => {
                let s = 128 - w as u32;
                KnownBits { zero: k(a).zero.swap_bytes() >> s, one: k(a).one.swap_bytes() >> s }
            }
            BvNode::BitRev(a) => {
                let s = 128 - w as u32;
                KnownBits { zero: k(a).zero.reverse_bits() >> s, one: k(a).one.reverse_bits() >> s }
            }
            BvNode::Extract { src, lo, .. } => KnownBits { zero: k(src).zero >> lo, one: k(src).one >> lo },
            BvNode::Concat(hi, lo) => {
                let (x, y, s) = (k(hi), k(lo), self.width(lo));
                KnownBits { zero: (x.zero << s) | y.zero, one: (x.one << s) | y.one }
            }
            BvNode::ZExt { src, .. } => KnownBits { zero: k(src).zero | (m & !mask(self.width(src))), one: k(src).one },
            BvNode::SExt { src, .. } => {
                let (x, ws) = (k(src), self.width(src));
                let hi = m & !mask(ws);
                let sign = |v: u128| if v >> (ws - 1) & 1 == 1 { hi } else { 0 };
                KnownBits { zero: x.zero | sign(x.zero), one: x.one | sign(x.one) }
            }
            BvNode::Ite { cond, then_v, else_v } => {
                let c = k(cond);
                if c.one & 1 == 1 {
                    k(then_v)
                } else if c.zero & 1 == 1 {
                    k(else_v)
                } else {
                    let (x, y) = (k(then_v), k(else_v));
                    KnownBits { zero: x.zero & y.zero, one: x.one & y.one }
                }
            }
            BvNode::URem(a, b) => match cst(b) {
                Some(c) if c != 0 => KnownBits { zero: below(bit_len(c - 1)), one: 0 },
                // never above the dividend
                _ => KnownBits { zero: below(bit_len(!k(a).zero & m)), one: 0 },
            },
            BvNode::UDiv(a, b) => match cst(b) {
                Some(c) if c != 0 => KnownBits { zero: below(bit_len((!k(a).zero & m) / c)), one: 0 },
                _ => unknown,
            },
            BvNode::Var { .. }
            | BvNode::Load { .. }
            | BvNode::FpAtom { .. }
            | BvNode::Eq(..)
            | BvNode::ULt(..)
            | BvNode::SLt(..)
            | BvNode::SDiv(..)
            | BvNode::SRem(..) => unknown,
        };
        KnownBits { zero: r.zero & m, one: r.one & m }
    }
}

fn merge_terms(mut terms: Vec<(BvId, u128)>, w: u16) -> Vec<(BvId, u128)> {
    let m = mask(w);
    terms.sort_unstable_by_key(|t| t.0);
    let mut out: Vec<(BvId, u128)> = Vec::with_capacity(terms.len());
    for (id, c) in terms {
        match out.last_mut() {
            Some(last) if last.0 == id => last.1 = last.1.wrapping_add(c) & m,
            _ => out.push((id, c & m)),
        }
    }
    out.retain(|t| t.1 != 0);
    out
}

fn low_mask(n: u32) -> u128 {
    if n >= 128 {
        u128::MAX
    } else {
        (1u128 << n) - 1
    }
}

/// Bits needed to write `v`
fn bit_len(v: u128) -> u32 {
    128 - v.leading_zeros()
}

fn shl_known(x: KnownBits, s: u32, w: u16) -> KnownBits {
    if s >= w as u32 {
        return KnownBits { zero: mask(w), one: 0 };
    }
    KnownBits { zero: (x.zero << s) | low_mask(s), one: x.one << s }
}

/// `v >> s` (arithmetic, at width `w`) of a known-bits mask: the sign bit's state fills the top
fn ashr_bits(v: u128, s: u32, w: u16) -> u128 {
    let m = mask(w);
    let r = (v & m) >> s;
    if v >> (w - 1) & 1 == 1 {
        r | (m & !(m >> s))
    } else {
        r
    }
}

/// Known bits of `a + b + cin`, bit-serially with a three-valued carry
fn add_known(a: KnownBits, b: KnownBits, w: u16, cin: bool) -> KnownBits {
    let bit = |k: KnownBits, i: u32| {
        if k.one >> i & 1 == 1 {
            Some(true)
        } else if k.zero >> i & 1 == 1 {
            Some(false)
        } else {
            None
        }
    };
    let mut out = KnownBits::default();
    let mut carry = Some(cin);
    for i in 0..w as u32 {
        let (x, y) = (bit(a, i), bit(b, i));
        if let (Some(x), Some(y), Some(c)) = (x, y, carry) {
            if x ^ y ^ c {
                out.one |= 1 << i;
            } else {
                out.zero |= 1 << i;
            }
        }
        let ins = [x, y, carry];
        let ones = ins.iter().filter(|v| **v == Some(true)).count();
        let zeros = ins.iter().filter(|v| **v == Some(false)).count();
        carry = if ones >= 2 {
            Some(true)
        } else if zeros >= 2 {
            Some(false)
        } else {
            None
        };
    }
    out
}

/// `(high, low)` halves of the 256-bit product
fn mul_wide(a: u128, b: u128) -> (u128, u128) {
    const M: u128 = u64::MAX as u128;
    let (a1, a0, b1, b0) = (a >> 64, a & M, b >> 64, b & M);
    let (p00, p01, p10, p11) = (a0 * b0, a0 * b1, a1 * b0, a1 * b1);
    let mid = (p00 >> 64) + (p01 & M) + (p10 & M);
    let lo = (p00 & M) | (mid << 64);
    let hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
    (hi, lo)
}

/// `floor(x·m / 2^l)`, or `None` past 128 bits
fn mul_shr(x: u128, m: u128, l: u32) -> Option<u128> {
    let (hi, lo) = mul_wide(x, m);
    match l {
        0 => (hi == 0).then_some(lo),
        1..=127 => (hi >> l == 0).then(|| (hi << (128 - l)) | (lo >> l)),
        128..=255 => Some(hi >> (l - 128)),
        _ => Some(0),
    }
}

/// `ceil(x·m / 2^l)`
fn mul_shr_ceil(x: u128, m: u128, l: u32) -> Option<u128> {
    let f = mul_shr(x, m, l)?;
    let (hi, lo) = mul_wide(x, m);
    let exact = match l {
        0..=128 => lo & low_mask(l) == 0,
        129..=255 => lo == 0 && hi & low_mask(l - 128) == 0,
        _ => lo == 0 && hi == 0,
    };
    if exact {
        Some(f)
    } else {
        f.checked_add(1)
    }
}

/// Whether `floor(x·m / 2^l)` fits in `w` signed bits for every `n`-bit signed `x`
fn floor_mul_fits(n: u16, m: i128, l: u32, w: u16) -> bool {
    if n == 0 || n >= 128 {
        return false;
    }
    let (min, max) = (-(1i128 << (n - 1)), (1i128 << (n - 1)) - 1);
    let (Some(a), Some(b)) = (min.checked_mul(m), max.checked_mul(m)) else { return false };
    let s = l.min(127);
    let (lo, hi) = (a.min(b) >> s, a.max(b) >> s);
    w >= 128 || (lo >= -(1i128 << (w - 1)) && hi < 1i128 << (w - 1))
}

/// `floor(2^l / m)` and whether it leaves a remainder
fn pow2_div(l: u32, m: u128) -> Option<(u128, bool)> {
    if m == 0 || m >> 127 != 0 {
        return None;
    }
    let (mut q, mut r) = (0u128, 0u128);
    for i in (0..=l).rev() {
        r = (r << 1) | (i == l) as u128;
        if q >> 127 != 0 {
            return None;
        }
        q <<= 1;
        if r >= m {
            r -= m;
            q |= 1;
        }
    }
    Some((q, r != 0))
}

/// The `d` with `floor(y·m / 2^l) = floor(y / d)` for every `y` in `0..=ymax`, if there is one
fn magic_divisor(m: u128, l: u32, ymax: u128) -> Option<u128> {
    let (q, inexact) = pow2_div(l, m)?;
    let ceil = q.checked_add(inexact as u128)?;
    [ceil, q].into_iter().find(|&d| d >= 1 && floor_mul_exact(m, l, d, ymax))
}

/// Whether `floor(y·m / 2^l) = floor(y / d)` for every `y` in `0..=ymax`, from three witnesses.
/// With `e = m·d − 2^l`: if `e < 0` it fails at `y = d` (when `d <= ymax`; otherwise both sides
/// are 0 up to `ymax` iff they are at `ymax`). If `e >= 0` the left side is never below the
/// right, and with `y = q·d + r` it is never above iff `r·2^l + y·e < d·2^l`; that grows with `y`
/// inside each block of `d`, and from block end to block end, so its maximum is at `ymax` or at
/// the last `y <= ymax` with `r = d − 1`.
fn floor_mul_exact(m: u128, l: u32, d: u128, ymax: u128) -> bool {
    let holds = |y: u128| mul_shr(y, m, l) == Some(y / d);
    if !holds(ymax) {
        return false;
    }
    let Some(top) = ymax.checked_add(1) else { return false };
    if top / d >= 1 && !holds(top / d * d - 1) {
        return false;
    }
    d > ymax || holds(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bv::dag::ConeEval;
    use std::collections::HashMap;

    /// `v`'s `l`-bit lanes, lowest first, and lanes joined back (as the lifters split and join)
    fn lanes(d: &mut Dag, v: BvId, l: u16) -> Vec<BvId> {
        (0..d.width(v) / l).map(|i| d.mk_extract(v, i * l, l)).collect()
    }

    fn join(d: &mut Dag, ls: &[BvId]) -> BvId {
        let (&top, rest) = ls.split_last().unwrap();
        rest.iter().rev().fold(top, |acc, &l| d.mk_concat(acc, l))
    }

    #[test]
    fn a_sums_lanes_merge_back_into_the_sum() {
        let mut d = Dag::new();
        let (a, b, c, e) = (d.mk_var(0, 64), d.mk_var(1, 64), d.mk_var(2, 64), d.mk_var(3, 64));
        let h = d.mk_add(a, b);
        let l = d.mk_add(c, e);
        // the low lane is the operands' lanes added, the high one a slice of the sum
        let (h0, h1) = (d.mk_extract(h, 0, 32), d.mk_extract(h, 32, 32));
        assert!(matches!(d.node(h0), BvNode::Add(..)) && matches!(d.node(h1), BvNode::Extract { .. }));
        assert_eq!(d.mk_concat(h1, h0), h);
        // 16-bit lanes from the top: touching slices merge, then the pushed lowest one
        let q = lanes(&mut d, h, 16);
        let top = join(&mut d, &q[1..]);
        assert_eq!(top, d.mk_extract(h, 16, 48));
        assert_eq!(d.mk_concat(top, q[0]), h);
        assert_eq!(join(&mut d, &q), h);
        // pshufd 0xee, paddq, movq: the high half's lanes come back as the sum
        let v = d.mk_concat(h, l);
        let ls = lanes(&mut d, v, 32);
        let pick: Vec<BvId> = (0..4).map(|i| ls[(0xeeu8 >> (2 * i) & 3) as usize]).collect();
        let shuf = join(&mut d, &pick);
        assert_eq!(shuf, d.mk_concat(h, h));
        let lo = d.mk_extract(shuf, 0, 64);
        let total = d.mk_add(l, lo);
        let ab = d.mk_add(a, b);
        let ce = d.mk_add(c, e);
        assert_eq!(total, d.mk_add(ab, ce));
        // the low half of a wider sum comes back as mk_extract builds it
        let (x, y) = (d.mk_var(4, 128), d.mk_var(5, 128));
        let s = d.mk_add(x, y);
        let sl = lanes(&mut d, s, 32);
        let half = d.mk_concat(sl[1], sl[0]);
        assert_eq!(half, d.mk_extract(s, 0, 64));
        assert!(matches!(d.node(half), BvNode::Add(..)));
        // slices of different sums stay apart
        let l0 = d.mk_extract(l, 0, 32);
        let mixed = d.mk_concat(h1, l0);
        assert!(mixed != h && mixed != l);
        let env: HashMap<u16, u128> = [(0, 0xffff_ffff), (1, 1), (2, 5), (3, 7)].into_iter().collect();
        assert_eq!(d.eval(mixed, &env), Some((1 << 32) | 12));
    }

    #[test]
    fn b_high_slices_of_a_sum_split_where_no_carry_reaches_them() {
        let mut d = Dag::new();
        let (x, w, y) = (d.mk_var(0, 8), d.mk_var(1, 8), d.mk_var(2, 16));
        let (zx, zw, zy) = (d.mk_zext(x, 32), d.mk_zext(w, 32), d.mk_zext(y, 32));
        let s16 = d.mk_const(32, 16);
        let ys = d.mk_shl(zy, s16);
        // one side's low half is zero: y << 16 + x
        let s = d.mk_add(ys, zx);
        assert_eq!(d.mk_extract(s, 16, 16), y);
        // the low halves' maxima sum below 2^16: (y << 16) + x + w
        let s = d.mk_add(s, zw);
        assert_eq!(d.mk_extract(s, 16, 16), y);
        assert_eq!(d.mk_extract(s, 24, 8), d.mk_extract(y, 8, 8));
        // a carry that can happen keeps the slice
        let (a, b) = (d.mk_var(3, 32), d.mk_var(4, 32));
        let (za, zb) = (d.mk_zext(a, 64), d.mk_zext(b, 64));
        let t = d.mk_add(za, zb);
        let hi = d.mk_extract(t, 32, 32);
        assert!(matches!(d.node(hi), BvNode::Extract { src, .. } if src == t));
        let env: HashMap<u16, u128> = [(3, 0xffff_ffff), (4, 1)].into_iter().collect();
        assert_eq!(d.eval(hi, &env), Some(1));
        // ... and splits off the parts whose low bits are zero: (a + b + (y << 32)) >> 32
        let zy64 = d.mk_zext(y, 64);
        let s32 = d.mk_const(64, 32);
        let y32 = d.mk_shl(zy64, s32);
        let u = d.mk_add(t, y32);
        let want = {
            let yz = d.mk_zext(y, 32);
            d.mk_add(hi, yz)
        };
        assert_eq!(d.mk_extract(u, 32, 32), want);
        // a constant with zero low bits is such a part
        let k = d.mk_const(64, 3 << 32);
        let v = d.mk_add(za, k);
        assert_eq!(d.mk_extract(v, 32, 32), d.mk_const(32, 3));
    }

    /// Sums of zero-extended and shifted narrow inputs, sliced, and split into lanes that are
    /// shuffled and joined, built raw and normalized: the same value on every input
    #[test]
    fn split_and_rejoined_sums_keep_their_values() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..96 {
            let mut d = Dag::new();
            let w = [32u16, 64, 128][round % 3];
            let mut vars = Vec::new();
            let (mut raw, mut norm): (Option<BvId>, Option<BvId>) = (None, None);
            for i in 0..2 + (next() % 3) as u16 {
                let nb = [8u16, 16, 32][(next() % 3) as usize];
                let x = d.mk_var(i, nb);
                vars.push((i, nb));
                let sh = d.mk_const(w, (next() % (w as u64 / 2)) as u128 & !7);
                let rz = d.intern_raw(BvNode::ZExt { src: x, width: w });
                let rs = d.intern_raw(BvNode::Shl(rz, sh));
                let nz = d.mk_zext(x, w);
                let ns = d.mk_shl(nz, sh);
                raw = Some(raw.map_or(rs, |a| d.intern_raw(BvNode::Add(a, rs))));
                norm = Some(match norm {
                    None => ns,
                    Some(a) => d.mk_add(a, ns),
                });
            }
            let (raw, norm) = (raw.unwrap(), norm.unwrap());
            let mut pairs = vec![(raw, norm)];
            for _ in 0..6 {
                let lo = (next() % w as u64) as u16;
                let len = 1 + (next() % (w - lo) as u64) as u16;
                let e = d.intern_raw(BvNode::Extract { src: raw, lo, width: len });
                pairs.push((e, d.mk_extract(norm, lo, len)));
            }
            for l in [8u16, 16, 32] {
                let n = w / l;
                let pick: Vec<u16> = (0..n).map(|i| if next() % 3 == 0 { (next() % n as u64) as u16 } else { i }).collect();
                let rl: Vec<BvId> = pick.iter().map(|&i| d.intern_raw(BvNode::Extract { src: raw, lo: i * l, width: l })).collect();
                let r = rl[..rl.len() - 1].iter().rev().fold(rl[rl.len() - 1], |acc, &x| d.intern_raw(BvNode::Concat(acc, x)));
                let all = lanes(&mut d, norm, l);
                let nl: Vec<BvId> = pick.iter().map(|&i| all[i as usize]).collect();
                pairs.push((r, join(&mut d, &nl)));
            }
            let roots: Vec<BvId> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
            let mut ev = ConeEval::new(&d, &roots);
            for case in 0..24 {
                let env: HashMap<u16, u128> = vars.iter().map(|&(v, nb)| (v, if case < 2 { mask(nb) * case as u128 } else { next() as u128 & mask(nb) })).collect();
                ev.run(&env);
                for &(a, b) in &pairs {
                    assert_eq!(ev.get(a), ev.get(b), "width {}: {:?} vs {:?} under {:?}", w, d.node(a), d.node(b), env);
                }
            }
        }
    }
}
