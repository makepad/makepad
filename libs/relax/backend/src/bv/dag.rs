//! Stage 0 of the bitvector prover ([`super`]): a hash-consed DAG of typed bitvector terms 1 to 128
//! bits wide, exact-IEEE floating-point atoms that stay uninterpreted, and memory split into
//! disjoint regions. Nodes are only created bottom-up, so a node's id is greater than the id of
//! everything it reads: id order is a topological order. [`Dag::eval`] is the concrete semantics
//! every other stage is checked against; division follows SMT-LIB (`x / 0` is all ones, `x % 0`
//! is `x`) and a shift by the width or more gives 0 (the sign for `AShr`).

use relax_base::fxhash::HashMap as FxHashMap;
use std::collections::HashMap;

use crate::rir::Cond;

/// Widest node; 256- and 512-bit vectors are arrays of words (see [`Dag::split_words`])
pub const MAX_WIDTH: u16 = 128;

/// Width of every memory offset
pub const ADDR_WIDTH: u16 = 64;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct BvId(pub u32);

impl BvId {
    /// An unused [`BvNode::FpAtom`] argument slot
    pub const NONE: BvId = BvId(u32::MAX);

    pub fn idx(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct MemId(pub u32);

impl MemId {
    /// Memory as the function finds it: every region holds its initial bytes
    pub const INIT: MemId = MemId(0);
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FpOpKind {
    FAdd,
    FSub,
    FMul,
    FDiv,
    FSqrt,
    /// IEEE minNum / maxNum
    FMinNum,
    FMaxNum,
    /// `if a < b { a } else { b }` (x86 `minss`): the second operand when unordered
    FMinLt,
    /// `if a > b { a } else { b }` (x86 `maxss`)
    FMaxGt,
    FFloor,
    FCeil,
    FTrunc,
    FRoundEven,
    FRoundAway,
    /// `±(a·b) ± c`, rounded once
    Fma { neg_prod: bool, neg_add: bool },
    FToI { dst_bits: u8, signed: bool },
    IToF { src_bits: u8, signed: bool },
    F32ToF64,
    F64ToF32,
    /// Ordered compare (false on NaN) except `Ne`, which is true when unordered; 1 bit
    FCmp(Cond),
}

impl FpOpKind {
    pub fn arity(self) -> u8 {
        match self {
            FpOpKind::FAdd
            | FpOpKind::FSub
            | FpOpKind::FMul
            | FpOpKind::FDiv
            | FpOpKind::FMinNum
            | FpOpKind::FMaxNum
            | FpOpKind::FMinLt
            | FpOpKind::FMaxGt
            | FpOpKind::FCmp(_) => 2,
            FpOpKind::Fma { .. } => 3,
            _ => 1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BvNode {
    Const { width: u16, val: u128 },
    /// A symbolic input; region bytes are `Var`s too (see [`MemRegion`])
    Var { id: u16, width: u16 },
    // wrapping arithmetic and bitwise ops, both operands one width
    Add(BvId, BvId),
    Sub(BvId, BvId),
    Mul(BvId, BvId),
    UDiv(BvId, BvId),
    SDiv(BvId, BvId),
    URem(BvId, BvId),
    SRem(BvId, BvId),
    And(BvId, BvId),
    Or(BvId, BvId),
    Xor(BvId, BvId),
    Not(BvId),
    Shl(BvId, BvId),
    LShr(BvId, BvId),
    AShr(BvId, BvId),
    // bit counts give the operand's width; `Clz(0)` and `Ctz(0)` are the width
    Popcnt(BvId),
    Clz(BvId),
    Ctz(BvId),
    Bswap(BvId),
    BitRev(BvId),
    // width and lane manipulation: every SIMD shuffle, pack, insert and extract
    Extract { src: BvId, lo: u16, width: u16 },
    /// `hi ++ lo`
    Concat(BvId, BvId),
    ZExt { src: BvId, width: u16 },
    SExt { src: BvId, width: u16 },
    // 1-bit predicates and selects
    Eq(BvId, BvId),
    ULt(BvId, BvId),
    SLt(BvId, BvId),
    Ite { cond: BvId, then_v: BvId, else_v: BvId },
    /// Exact-IEEE float op, never bit-blasted: an uninterpreted function of its arguments (unused
    /// slots are [`BvId::NONE`]); `width` is the result's
    FpAtom { kind: FpOpKind, width: u16, args: [BvId; 3], arity: u8 },
    /// `bytes` little-endian bytes of `region` at `offset` (a 64-bit byte offset)
    Load { mem: MemId, region: u16, offset: BvId, bytes: u8 },
}

/// A memory state: functional, so every store makes a new one
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MemNode {
    Init,
    /// `val` (whole bytes, little-endian) written at `offset` of `region`
    Store { mem: MemId, region: u16, offset: BvId, val: BvId },
}

/// One of memory's disjoint regions (a stack frame, a `&mut [T]` buffer): its initial byte `k` is
/// the 8-bit variable `base_var + k` for `k < cap`; reads at or past `cap` give 0, and whether an
/// access stays inside the region's real length is a separate obligation
/// ([`Dag::assert_safe_access`])
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MemRegion {
    pub base_var: u16,
    pub cap: u16,
}

/// A pointer during symbolic execution: a byte offset into one region
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SymPtr {
    pub region: u16,
    pub off: BvId,
}

/// Bits known to be 0 and known to be 1 in every value a node can take
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct KnownBits {
    pub zero: u128,
    pub one: u128,
}

pub struct Dag {
    pub(super) nodes: Vec<BvNode>,
    pub(super) widths: Vec<u16>,
    pub(super) known: Vec<KnownBits>,
    table: FxHashMap<BvNode, BvId>,
    mems: Vec<MemNode>,
    mem_table: FxHashMap<MemNode, MemId>,
    regions: Vec<MemRegion>,
    var_widths: FxHashMap<u16, u16>,
    /// `FAdd`/`FMul` may swap operands: only when the target's NaN result does not depend on
    /// operand order (exact IEEE keeps the order, since x86 and AArch64 return different payloads)
    pub fp_nan_host: bool,
}

impl Default for Dag {
    fn default() -> Dag {
        Dag::new()
    }
}

impl Dag {
    pub fn new() -> Dag {
        let mut mem_table = FxHashMap::default();
        mem_table.insert(MemNode::Init, MemId::INIT);
        Dag {
            nodes: Vec::new(),
            widths: Vec::new(),
            known: Vec::new(),
            table: FxHashMap::default(),
            mems: vec![MemNode::Init],
            mem_table,
            regions: Vec::new(),
            var_widths: FxHashMap::default(),
            fp_nan_host: false,
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn node(&self, id: BvId) -> BvNode {
        self.nodes[id.idx()]
    }

    pub fn width(&self, id: BvId) -> u16 {
        self.widths[id.idx()]
    }

    pub fn known(&self, id: BvId) -> KnownBits {
        self.known[id.idx()]
    }

    pub fn as_const(&self, id: BvId) -> Option<u128> {
        match self.nodes[id.idx()] {
            BvNode::Const { val, .. } => Some(val),
            _ => None,
        }
    }

    pub fn mem(&self, m: MemId) -> MemNode {
        self.mems[m.0 as usize]
    }

    pub fn region(&self, r: u16) -> MemRegion {
        self.regions[r as usize]
    }

    pub fn var_width(&self, var: u16) -> Option<u16> {
        self.var_widths.get(&var).copied()
    }

    /// A new region whose initial bytes are the variables `base_var..base_var + cap`
    pub fn add_region(&mut self, base_var: u16, cap: u16) -> u16 {
        assert!(base_var as u32 + cap as u32 <= 1 << 16, "region bytes run past variable 65535");
        for k in 0..cap {
            let prev = self.var_widths.insert(base_var + k, 8);
            assert!(prev.is_none_or(|w| w == 8), "region byte {} is already a {}-bit variable", base_var + k, prev.unwrap_or(0));
        }
        self.regions.push(MemRegion { base_var, cap });
        (self.regions.len() - 1) as u16
    }

    /// The node as given, hash-consed but not normalized (the `mk_*` constructors normalize)
    pub fn intern_raw(&mut self, node: BvNode) -> BvId {
        if let Some(&id) = self.table.get(&node) {
            return id;
        }
        if let BvNode::Var { id, width } = node {
            let prev = *self.var_widths.entry(id).or_insert(width);
            assert_eq!(prev, width, "variable {} used at two widths", id);
        }
        let w = self.check(&node);
        let known = self.known_of(node, w);
        let id = BvId(self.nodes.len() as u32);
        assert!(id != BvId::NONE, "bitvector DAG is full");
        self.nodes.push(node);
        self.widths.push(w);
        self.known.push(known);
        self.table.insert(node, id);
        id
    }

    pub fn intern_mem(&mut self, node: MemNode) -> MemId {
        if let Some(&id) = self.mem_table.get(&node) {
            return id;
        }
        if let MemNode::Store { mem, region, offset, val } = node {
            assert!((mem.0 as usize) < self.mems.len() && (region as usize) < self.regions.len());
            assert_eq!(self.width(offset), ADDR_WIDTH, "memory offsets are 64-bit");
            assert!(self.width(val) % 8 == 0, "stores write whole bytes");
        }
        let id = MemId(self.mems.len() as u32);
        self.mems.push(node);
        self.mem_table.insert(node, id);
        id
    }

    /// The node's width, after checking its operands fit together
    fn check(&self, node: &BvNode) -> u16 {
        let w = |id: BvId| self.widths[id.idx()];
        let same = |a: BvId, b: BvId| {
            assert_eq!(w(a), w(b), "operand widths differ in {:?}", node);
            w(a)
        };
        let width = match *node {
            BvNode::Const { width, val } => {
                assert!(val & !mask(width) == 0, "constant wider than its width");
                width
            }
            BvNode::Var { width, .. } => width,
            BvNode::Add(a, b)
            | BvNode::Sub(a, b)
            | BvNode::Mul(a, b)
            | BvNode::UDiv(a, b)
            | BvNode::SDiv(a, b)
            | BvNode::URem(a, b)
            | BvNode::SRem(a, b)
            | BvNode::And(a, b)
            | BvNode::Or(a, b)
            | BvNode::Xor(a, b)
            | BvNode::Shl(a, b)
            | BvNode::LShr(a, b)
            | BvNode::AShr(a, b) => same(a, b),
            BvNode::Not(a) | BvNode::Popcnt(a) | BvNode::Clz(a) | BvNode::Ctz(a) | BvNode::BitRev(a) => w(a),
            BvNode::Bswap(a) => {
                assert!(w(a) % 8 == 0, "bswap of a partial byte");
                w(a)
            }
            BvNode::Extract { src, lo, width } => {
                assert!(lo as u32 + width as u32 <= w(src) as u32, "extract past the source");
                width
            }
            BvNode::Concat(hi, lo) => w(hi) + w(lo),
            BvNode::ZExt { src, width } | BvNode::SExt { src, width } => {
                assert!(width >= w(src), "extension narrows");
                width
            }
            BvNode::Eq(a, b) | BvNode::ULt(a, b) | BvNode::SLt(a, b) => {
                same(a, b);
                1
            }
            BvNode::Ite { cond, then_v, else_v } => {
                assert_eq!(w(cond), 1, "ite condition is not 1 bit");
                same(then_v, else_v)
            }
            BvNode::FpAtom { kind, width, args, arity } => {
                assert_eq!(arity, kind.arity(), "{:?} takes {} arguments", kind, kind.arity());
                for (i, &a) in args.iter().enumerate() {
                    assert_eq!(a == BvId::NONE, i >= arity as usize, "fp argument slots");
                }
                let aw = w(args[0]);
                for &a in &args[1..arity as usize] {
                    assert_eq!(w(a), aw, "fp arguments differ in width");
                }
                let expect = match kind {
                    FpOpKind::FCmp(_) => Some(1),
                    FpOpKind::FToI { dst_bits, .. } => Some(dst_bits as u16),
                    FpOpKind::IToF { src_bits, .. } => {
                        assert_eq!(aw, src_bits as u16, "int-to-float source width");
                        None
                    }
                    FpOpKind::F32ToF64 => {
                        assert_eq!(aw, 32);
                        Some(64)
                    }
                    FpOpKind::F64ToF32 => {
                        assert_eq!(aw, 64);
                        Some(32)
                    }
                    _ => Some(aw),
                };
                if let Some(e) = expect {
                    assert_eq!(width, e, "{:?} result width", kind);
                }
                width
            }
            BvNode::Load { mem, region, offset, bytes } => {
                assert!((mem.0 as usize) < self.mems.len() && (region as usize) < self.regions.len());
                assert_eq!(w(offset), ADDR_WIDTH, "memory offsets are 64-bit");
                assert!((1..=16).contains(&bytes), "a load reads 1 to 16 bytes");
                bytes as u16 * 8
            }
        };
        assert!((1..=MAX_WIDTH).contains(&width), "width {} out of 1..=128", width);
        width
    }

    /// Calls `f` on every node `id` reads, including the offsets and values of the stores a load
    /// looks through
    pub fn children(&self, id: BvId, mut f: impl FnMut(BvId)) {
        match self.nodes[id.idx()] {
            BvNode::Const { .. } | BvNode::Var { .. } => {}
            BvNode::Add(a, b)
            | BvNode::Sub(a, b)
            | BvNode::Mul(a, b)
            | BvNode::UDiv(a, b)
            | BvNode::SDiv(a, b)
            | BvNode::URem(a, b)
            | BvNode::SRem(a, b)
            | BvNode::And(a, b)
            | BvNode::Or(a, b)
            | BvNode::Xor(a, b)
            | BvNode::Shl(a, b)
            | BvNode::LShr(a, b)
            | BvNode::AShr(a, b)
            | BvNode::Concat(a, b)
            | BvNode::Eq(a, b)
            | BvNode::ULt(a, b)
            | BvNode::SLt(a, b) => {
                f(a);
                f(b);
            }
            BvNode::Not(a)
            | BvNode::Popcnt(a)
            | BvNode::Clz(a)
            | BvNode::Ctz(a)
            | BvNode::Bswap(a)
            | BvNode::BitRev(a)
            | BvNode::Extract { src: a, .. }
            | BvNode::ZExt { src: a, .. }
            | BvNode::SExt { src: a, .. } => f(a),
            BvNode::Ite { cond, then_v, else_v } => {
                f(cond);
                f(then_v);
                f(else_v);
            }
            BvNode::FpAtom { args, arity, .. } => args[..arity as usize].iter().for_each(|&a| f(a)),
            BvNode::Load { mem, offset, .. } => {
                f(offset);
                let mut m = mem;
                while let MemNode::Store { mem: prev, offset, val, .. } = self.mems[m.0 as usize] {
                    f(offset);
                    f(val);
                    m = prev;
                }
            }
        }
    }

    /// Every node the roots read, in id (topological) order
    pub fn cone(&self, roots: &[BvId]) -> Vec<BvId> {
        let mut seen = vec![false; self.nodes.len()];
        let mut stack: Vec<BvId> = roots.to_vec();
        let mut out = Vec::new();
        while let Some(id) = stack.pop() {
            if std::mem::replace(&mut seen[id.idx()], true) {
                continue;
            }
            out.push(id);
            self.children(id, |c| {
                if !seen[c.idx()] {
                    stack.push(c)
                }
            });
        }
        out.sort_unstable();
        out
    }

    /// The variables the roots read, as `(id, width)`, with every initial byte of each region a
    /// load reads
    pub fn cone_vars(&self, roots: &[BvId]) -> Vec<(u16, u16)> {
        let mut vars = Vec::new();
        for id in self.cone(roots) {
            match self.nodes[id.idx()] {
                BvNode::Var { id, width } => vars.push((id, width)),
                BvNode::Load { region, .. } => {
                    let r = self.regions[region as usize];
                    vars.extend((0..r.cap).map(|k| (r.base_var + k, 8)));
                }
                _ => {}
            }
        }
        vars.sort_unstable();
        vars.dedup();
        vars
    }

    /// `id`'s value with the variables set as in `env`; `None` when it reads a variable `env` lacks
    /// or a float op whose exact result is not pinned down (a NaN, an out-of-range conversion)
    pub fn eval(&self, id: BvId, env: &HashMap<u16, u128>) -> Option<u128> {
        let mut ev = ConeEval::new(self, &[id]);
        ev.run(env);
        ev.get(id)
    }

    /// The value of `node` (neither a `Var` nor a `Load`) given its operands'
    pub(super) fn apply(&self, node: BvNode, w: u16, get: impl Fn(BvId) -> Option<u128>) -> Option<u128> {
        let wid = |id: BvId| self.widths[id.idx()];
        Some(match node {
            BvNode::Const { val, .. } => val,
            BvNode::Var { .. } | BvNode::Load { .. } => return None,
            BvNode::Add(a, b) => get(a)?.wrapping_add(get(b)?) & mask(w),
            BvNode::Sub(a, b) => get(a)?.wrapping_sub(get(b)?) & mask(w),
            BvNode::Mul(a, b) => get(a)?.wrapping_mul(get(b)?) & mask(w),
            BvNode::UDiv(a, b) => op_udiv(w, get(a)?, get(b)?),
            BvNode::URem(a, b) => op_urem(get(a)?, get(b)?),
            BvNode::SDiv(a, b) => op_sdiv(w, get(a)?, get(b)?),
            BvNode::SRem(a, b) => op_srem(w, get(a)?, get(b)?),
            BvNode::And(a, b) => get(a)? & get(b)?,
            BvNode::Or(a, b) => get(a)? | get(b)?,
            BvNode::Xor(a, b) => get(a)? ^ get(b)?,
            BvNode::Not(a) => !get(a)? & mask(w),
            BvNode::Shl(a, b) => op_shl(w, get(a)?, get(b)?),
            BvNode::LShr(a, b) => op_lshr(w, get(a)?, get(b)?),
            BvNode::AShr(a, b) => op_ashr(w, get(a)?, get(b)?),
            BvNode::Popcnt(a) => get(a)?.count_ones() as u128,
            BvNode::Clz(a) => op_clz(w, get(a)?),
            BvNode::Ctz(a) => op_ctz(w, get(a)?),
            BvNode::Bswap(a) => get(a)?.swap_bytes() >> (128 - w as u32),
            BvNode::BitRev(a) => get(a)?.reverse_bits() >> (128 - w as u32),
            BvNode::Extract { src, lo, width } => (get(src)? >> lo) & mask(width),
            BvNode::Concat(hi, lo) => (get(hi)? << wid(lo)) | get(lo)?,
            BvNode::ZExt { src, .. } => get(src)?,
            BvNode::SExt { src, width } => from_signed(to_signed(get(src)?, wid(src)), width),
            BvNode::Eq(a, b) => (get(a)? == get(b)?) as u128,
            BvNode::ULt(a, b) => (get(a)? < get(b)?) as u128,
            BvNode::SLt(a, b) => (to_signed(get(a)?, wid(a)) < to_signed(get(b)?, wid(b))) as u128,
            BvNode::Ite { cond, then_v, else_v } => return if get(cond)? != 0 { get(then_v) } else { get(else_v) },
            BvNode::FpAtom { kind, width, args, arity } => {
                let v = |i: usize| if i < arity as usize { get(args[i]) } else { Some(0) };
                return fp_eval(kind, width, wid(args[0]), [v(0)?, v(1)?, v(2)?]);
            }
        })
    }
}

/// Evaluates one cone again and again under different inputs (the word-level simulator and every
/// counterexample check)
pub struct ConeEval<'a> {
    dag: &'a Dag,
    order: Vec<BvId>,
    pos: Vec<u32>,
    vals: Vec<Option<u128>>,
}

impl<'a> ConeEval<'a> {
    pub fn new(dag: &'a Dag, roots: &[BvId]) -> ConeEval<'a> {
        let order = dag.cone(roots);
        let mut pos = vec![u32::MAX; dag.len()];
        for (i, id) in order.iter().enumerate() {
            pos[id.idx()] = i as u32;
        }
        let vals = vec![None; order.len()];
        ConeEval { dag, order, pos, vals }
    }

    pub fn run(&mut self, env: &HashMap<u16, u128>) {
        for i in 0..self.order.len() {
            let id = self.order[i];
            let v = self.value(id, env);
            self.vals[i] = v;
        }
    }

    /// `id`'s value after [`ConeEval::run`] (`id` must be in the cone)
    pub fn get(&self, id: BvId) -> Option<u128> {
        self.vals[self.pos[id.idx()] as usize]
    }

    fn value(&self, id: BvId, env: &HashMap<u16, u128>) -> Option<u128> {
        let dag = self.dag;
        match dag.nodes[id.idx()] {
            BvNode::Var { id: v, width } => env.get(&v).map(|x| x & mask(width)),
            BvNode::Load { mem, region, offset, bytes } => {
                let addr = self.get(offset)?;
                let mut r = 0u128;
                for k in (0..bytes as u128).rev() {
                    r = (r << 8) | self.read_byte(mem, region, addr.wrapping_add(k) & mask(ADDR_WIDTH), env)? as u128;
                }
                Some(r)
            }
            node => dag.apply(node, dag.widths[id.idx()], |c| self.get(c)),
        }
    }

    fn read_byte(&self, mut mem: MemId, region: u16, addr: u128, env: &HashMap<u16, u128>) -> Option<u8> {
        loop {
            match self.dag.mems[mem.0 as usize] {
                MemNode::Init => {
                    let r = self.dag.regions[region as usize];
                    if addr >= r.cap as u128 {
                        return Some(0);
                    }
                    return env.get(&(r.base_var + addr as u16)).map(|v| *v as u8);
                }
                MemNode::Store { mem: prev, region: r, offset, val } => {
                    if r == region {
                        let rel = addr.wrapping_sub(self.get(offset)?) & mask(ADDR_WIDTH);
                        if rel < (self.dag.widths[val.idx()] / 8) as u128 {
                            return Some((self.get(val)? >> (8 * rel)) as u8);
                        }
                    }
                    mem = prev;
                }
            }
        }
    }
}

pub fn mask(w: u16) -> u128 {
    if w >= 128 {
        u128::MAX
    } else {
        (1u128 << w) - 1
    }
}

pub fn to_signed(v: u128, w: u16) -> i128 {
    let s = 128 - w as u32;
    ((v << s) as i128) >> s
}

pub fn from_signed(v: i128, w: u16) -> u128 {
    v as u128 & mask(w)
}

fn neg(w: u16, v: u128) -> u128 {
    v.wrapping_neg() & mask(w)
}

pub(super) fn op_udiv(w: u16, a: u128, b: u128) -> u128 {
    if b == 0 {
        mask(w)
    } else {
        a / b
    }
}

pub(super) fn op_urem(a: u128, b: u128) -> u128 {
    if b == 0 {
        a
    } else {
        a % b
    }
}

/// SMT-LIB `bvsdiv`: magnitudes divided, the sign applied after (`MIN / -1` wraps to `MIN`)
pub(super) fn op_sdiv(w: u16, a: u128, b: u128) -> u128 {
    let (na, nb) = (a >> (w - 1) & 1 == 1, b >> (w - 1) & 1 == 1);
    let ua = if na { neg(w, a) } else { a };
    let ub = if nb { neg(w, b) } else { b };
    let q = op_udiv(w, ua, ub);
    if na != nb {
        neg(w, q)
    } else {
        q
    }
}

/// SMT-LIB `bvsrem`: the sign of the dividend
pub(super) fn op_srem(w: u16, a: u128, b: u128) -> u128 {
    let (na, nb) = (a >> (w - 1) & 1 == 1, b >> (w - 1) & 1 == 1);
    let ua = if na { neg(w, a) } else { a };
    let ub = if nb { neg(w, b) } else { b };
    let r = op_urem(ua, ub);
    if na {
        neg(w, r)
    } else {
        r
    }
}

pub(super) fn op_shl(w: u16, a: u128, b: u128) -> u128 {
    if b >= w as u128 {
        0
    } else {
        (a << b) & mask(w)
    }
}

pub(super) fn op_lshr(w: u16, a: u128, b: u128) -> u128 {
    if b >= w as u128 {
        0
    } else {
        a >> b
    }
}

pub(super) fn op_ashr(w: u16, a: u128, b: u128) -> u128 {
    let s = b.min(w as u128 - 1) as u32;
    from_signed(to_signed(a, w) >> s, w)
}

pub(super) fn op_clz(w: u16, a: u128) -> u128 {
    if a == 0 {
        w as u128
    } else {
        (a.leading_zeros() - (128 - w as u32)) as u128
    }
}

pub(super) fn op_ctz(w: u16, a: u128) -> u128 {
    if a == 0 {
        w as u128
    } else {
        a.trailing_zeros() as u128
    }
}

fn fcmp(cond: Cond, ord: Option<std::cmp::Ordering>) -> bool {
    use std::cmp::Ordering::*;
    match cond {
        Cond::Eq => ord == Some(Equal),
        Cond::Ne => ord != Some(Equal),
        Cond::Lt => ord == Some(Less),
        Cond::Le => matches!(ord, Some(Less | Equal)),
        Cond::Gt => ord == Some(Greater),
        Cond::Ge => matches!(ord, Some(Greater | Equal)),
    }
}

macro_rules! fp_arith {
    ($name:ident, $f:ty, $u:ty) => {
        /// Operations on one float format; `None` when the bits of the result are not pinned
        /// down by IEEE 754 (a NaN payload, minNum of two zeros)
        fn $name(kind: FpOpKind, a: u128, b: u128, c: u128) -> Option<u128> {
            let (x, y, z) = (<$f>::from_bits(a as $u), <$f>::from_bits(b as $u), <$f>::from_bits(c as $u));
            let r: $f = match kind {
                FpOpKind::FAdd => x + y,
                FpOpKind::FSub => x - y,
                FpOpKind::FMul => x * y,
                FpOpKind::FDiv => x / y,
                FpOpKind::FSqrt => x.sqrt(),
                FpOpKind::FMinNum | FpOpKind::FMaxNum => {
                    if x.is_nan() || y.is_nan() || (x == 0.0 && y == 0.0 && x.to_bits() != y.to_bits()) {
                        return None;
                    }
                    if kind == FpOpKind::FMinNum {
                        x.min(y)
                    } else {
                        x.max(y)
                    }
                }
                FpOpKind::FMinLt => return Some(if x < y { a } else { b }),
                FpOpKind::FMaxGt => return Some(if x > y { a } else { b }),
                FpOpKind::FFloor => x.floor(),
                FpOpKind::FCeil => x.ceil(),
                FpOpKind::FTrunc => x.trunc(),
                FpOpKind::FRoundEven => x.round_ties_even(),
                FpOpKind::FRoundAway => x.round(),
                FpOpKind::Fma { neg_prod, neg_add } => {
                    let x = if neg_prod { -x } else { x };
                    let z = if neg_add { -z } else { z };
                    x.mul_add(y, z)
                }
                FpOpKind::FCmp(cond) => return Some(fcmp(cond, x.partial_cmp(&y)) as u128),
                FpOpKind::F32ToF64 => {
                    let r = f32::from_bits(a as u32);
                    return (!r.is_nan()).then(|| (r as f64).to_bits() as u128);
                }
                FpOpKind::F64ToF32 => {
                    let r = f64::from_bits(a as u64) as f32;
                    return (!r.is_nan()).then(|| r.to_bits() as u128);
                }
                FpOpKind::FToI { dst_bits, signed } => return fp_to_int(x as f64, x.is_nan(), dst_bits, signed),
                FpOpKind::IToF { .. } => return None,
            };
            (!r.is_nan()).then(|| r.to_bits() as u128)
        }
    };
}

fp_arith!(fp32, f32, u32);
fp_arith!(fp64, f64, u64);

/// Truncation toward zero; `None` out of range, where targets differ (saturate, or the "integer
/// indefinite" value)
fn fp_to_int(x: f64, nan: bool, dst_bits: u8, signed: bool) -> Option<u128> {
    if nan || dst_bits == 0 || dst_bits > 128 {
        return None;
    }
    let t = x.trunc();
    let d = dst_bits as i32;
    if signed {
        let lim = 2f64.powi(d - 1);
        (t >= -lim && t < lim).then(|| from_signed(t as i128, dst_bits as u16))
    } else {
        (t >= 0.0 && t < 2f64.powi(d)).then(|| t as u128)
    }
}

fn fp_eval(kind: FpOpKind, width: u16, arg_width: u16, args: [u128; 3]) -> Option<u128> {
    if let FpOpKind::IToF { src_bits, signed } = kind {
        let v = args[0];
        return match (width, signed) {
            (32, true) => Some((to_signed(v, src_bits as u16) as f32).to_bits() as u128),
            (32, false) => Some((v as f32).to_bits() as u128),
            (64, true) => Some((to_signed(v, src_bits as u16) as f64).to_bits() as u128),
            (64, false) => Some((v as f64).to_bits() as u128),
            _ => None,
        };
    }
    match arg_width {
        32 => fp32(kind, args[0], args[1], args[2]),
        64 => fp64(kind, args[0], args[1], args[2]),
        _ => None,
    }
}
