//! Vectorise stream maps and reductions and pack independent floating-point expressions and recurrences.

use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use crate::loops::{copied, head_pos, whole_groups, Bound, U64_TY};
use crate::loops::scratch::{collected, filled, lease, Lease, RegMap};
use crate::OptObjective;
use relax_backend::analysis::{FuncAnalysis, PassMut, PredGraph};
use relax_backend::regalloc::{for_defs, for_uses};
use relax_backend::rir::*;

/// One operation per lane, in the scalar operand order. In particular MinLt and
/// MinNum are different on unordered inputs. No reassociation or contraction.
fn packed_float_op(op: FOp, width: VW) -> VX {
    match op {
        FOp::Add => VX::FAdd(width, NanBits::Host),
        FOp::Sub => VX::FSub(width, NanBits::Host),
        FOp::Mul => VX::FMul(width, NanBits::Host),
        FOp::Div => VX::FDiv(width, NanBits::Host),
        FOp::Min => VX::FMinNum(width),
        FOp::Max => VX::FMaxNum(width),
        FOp::MinLt => VX::FMinLt(width),
        FOp::MaxGt => VX::FMaxGt(width),
    }
}

/// A wrapping integer operation on 32-bit lanes: the low 32 bits of its result depend only on the
/// low 32 bits of its operands.
fn packed_int_op(op: IOp) -> Option<VX> {
    Some(match op {
        IOp::Add => VX::Add(VW::S),
        IOp::Sub => VX::Sub(VW::S),
        IOp::Mul => VX::MulLo(VW::S),
        IOp::And => VX::And,
        IOp::Or => VX::Or,
        IOp::Xor => VX::Xor,
        _ => return None,
    })
}

/// A packed node's operation. Each lane is its scalar instruction exactly: the operand order, every
/// rounding, and of a 32-bit integer operation the low 32 bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum SlpOp {
    /// a lane-wise op (a unary one repeats its operand)
    Lane(VX),
    /// `FMulAdd(neg_prod, neg_add)` fused in hardware: a negation flips a NaN's sign, as the scalar's
    Fma(bool, bool),
    /// `Sel` by the lane masks of a packed compare
    Select,
}

impl SlpOp {
    fn arity(self) -> usize {
        match self { Self::Lane(op) => op.arity(), Self::Fma(..) | Self::Select => 3 }
    }

    /// All ones or zero per lane where the scalar is 1 or 0: only a select may read it.
    fn mask(self) -> bool {
        matches!(self, Self::Lane(VX::FCmp(..)))
    }

    fn emit(self, width: VW, dst: VReg, [a, b, c]: [VReg; 3]) -> Inst {
        match self {
            Self::Lane(op) => Inst::VX(op, dst, a, b),
            Self::Fma(np, na) => Inst::VFma(np, na, false, width == VW::D, dst, a, b, c),
            Self::Select => Inst::VSel(dst, a, b, c),
        }
    }
}

/// `i` in lanes of `w` (D: f64; S: f32, or 32-bit integers in I registers): its operation, result
/// and register operands (a unary op repeats its operand), and the immediate an `IBinI` has for
/// operand 1. `fma`: the target fuses `FMulAdd` in hardware.
fn slp_op(i: &Inst, w: VW, classes: &[VRegInfo], fma: bool) -> Option<(SlpOp, VReg, [VReg; 3], Option<i64>)> {
    let double = w == VW::D;
    let (op, d, a, b) = match *i {
        Inst::FBin(op, wide, d, a, b) if wide == double => (packed_float_op(op, w), d, a, b),
        Inst::FCmp(c, wide, d, a, b) if wide == double => (VX::FCmp(c, w), d, a, b),
        Inst::FUnary(op, wide, d, a) if wide == double => (match op {
            FUn::Abs => VX::FAbs(w),
            FUn::Sqrt => VX::FSqrt(w, NanBits::Host),
            FUn::Neg => VX::FNeg(w),
            FUn::Floor => VX::FRound(w, RoundTo::Floor),
            FUn::Ceil => VX::FRound(w, RoundTo::Ceil),
            FUn::Trunc => VX::FRound(w, RoundTo::Trunc),
            FUn::RoundEven => VX::FRound(w, RoundTo::Even),
            FUn::RoundAway => VX::FRound(w, RoundTo::Away),
        }, d, a, a),
        Inst::FMulAdd(np, na, wide, d, a, b, c) if wide == double && fma => return Some((SlpOp::Fma(np, na), d, [a, b, c], None)),
        Inst::Sel(d, mask, t, e) if classes[d.0 as usize].cls() == if double { Cls::F64 } else { Cls::F32 }
            || !double && classes[d.0 as usize].cls() == Cls::I => return Some((SlpOp::Select, d, [mask, t, e], None)),
        Inst::IBin(op, it, d, a, b) if !double && it.bits == 32 => (packed_int_op(op)?, d, a, b),
        Inst::IBinI(IOp::Shl, it, d, a, k) if !double && it.bits == 32 && (1..32).contains(&k) => (VX::ShlI(VW::S, k as u8), d, a, a),
        Inst::IBinI(op, it, d, a, k) if !double && it.bits == 32 => return Some((SlpOp::Lane(packed_int_op(op)?), d, [a, a, a], Some(k))),
        Inst::INeg(it, d, a) if !double && it.bits == 32 => (VX::Neg(VW::S), d, a, a),
        _ => return None,
    };
    Some((SlpOp::Lane(op), d, [a, b, b], None))
}

/// How a 32-bit integer sits in its 64-bit register after `i` defined it (true: sign-extended),
/// when `i` is a packed integer operation or a load.
fn int_extension(i: &Inst) -> Option<bool> {
    match *i {
        Inst::IBin(_, it, ..) | Inst::IBinI(_, it, ..) | Inst::INeg(it, ..) if it.bits == 32 => Some(it.signed),
        Inst::Load(Mem::Int(4, signed), ..) => Some(signed),
        _ => None,
    }
}

/// `r` = lane `k` of `vector` as its scalar definition left it: an f64 through its bits, an f32, or
/// a 32-bit integer extended by `signed`. An integer of unknown extension keeps its scalar.
fn extract_lane(f: &mut Func, width: VW, r: VReg, vector: VReg, k: u8, signed: Option<bool>, out: &mut Vec<Inst>) {
    if width == VW::D {
        let bits = f.vreg(Cls::I);
        out.push(Inst::VX(VX::Extract(VW::D, k), bits, vector, vector));
        out.push(Inst::Conv(Conv::BitsToF(true), r, bits));
    } else if f.cls(r) != Cls::I || signed == Some(true) {
        out.push(Inst::VExtract(r, vector, k));
    } else if signed == Some(false) {
        out.push(Inst::VX(VX::Extract(VW::S, k), r, vector, vector));
    }
}

/// The address `b + off` a load at `at` reads, as (root, offset) through the moves and constant
/// steps the window defines once before their readers (`defs`: a register's definition in the
/// window, `usize::MAX` for more than one; a register it does not define keeps its value there).
fn window_address(insts: &[Inst], defs: &RegMap<usize>, mut b: VReg, mut off: i64, mut at: usize) -> Option<(VReg, i64)> {
    for _ in 0..4 {
        let Some(&i) = defs.get(b) else { break };
        // read before its definition, or defined again: not one value
        if i >= at {
            return None;
        }
        let (x, step) = match insts[i] {
            Inst::IBinI(IOp::Add, it, _, x, c) if it.bits == 64 => (x, c),
            Inst::IBinI(IOp::Sub, it, _, x, c) if it.bits == 64 => (x, c.checked_neg()?),
            Inst::Mov(_, x) => (x, 0),
            _ => break,
        };
        off = off.checked_add(step)?;
        b = x;
        at = i;
    }
    // the root too holds one value from before the first step on
    if defs.get(b).is_some_and(|&i| i >= at) {
        return None;
    }
    Some((b, off))
}

/// Lanes each defined by one load `m` of the window (`defs` as for `window_address`) from
/// `root + off + k * size`, in any order, as one vector load: no memory effect lies between the
/// first and the last of them and `root` holds its value from the first on. Returns the loads'
/// positions, the root and the offset.
fn contiguous_loads(insts: &[Inst], defs: &RegMap<usize>, regs: &[VReg], m: Mem) -> Option<([u32; 8], VReg, i32)> {
    let size = i64::from(relax_backend::passes::mem_size(m));
    let mut at = [u32::MAX; 8];
    let mut first = None;
    for (k, &r) in regs.iter().enumerate() {
        let p = *defs.get(r)?;
        let Some(&Inst::Load(kind, _, b, o)) = insts.get(p) else { return None };
        if kind != m {
            return None;
        }
        let (root, off) = window_address(insts, defs, b, i64::from(o), p)?;
        let start = (root, off.checked_sub(k as i64 * size)?);
        if *first.get_or_insert(start) != start {
            return None;
        }
        at[k] = p as u32;
    }
    let (root, off) = first?;
    let lo = *at[..regs.len()].iter().min()? as usize;
    let hi = *at[..regs.len()].iter().max()? as usize;
    if defs.get(root).is_some_and(|&i| i >= lo) || insts[lo..=hi].iter().any(relax_backend::passes::is_mem_effect) {
        return None;
    }
    Some((at, root, i32::try_from(off).ok()?))
}

fn double_constant(v: VReg, insts: &[Inst], defs: &RegMap<usize>) -> Option<u64> {
    match *insts.get(*defs.get(v)?)? {
        Inst::Fconst(_, bits, true) => Some(bits),
        _ => None,
    }
}

/// Broadcasts one block's packed trees can share (RELAX_OPT=-vecsplat: only `const64`).
#[derive(Default)]
struct SplatCache {
    /// A repeated 32-bit pattern (`VConst`) -> its vector, for the rest of the block.
    vconsts: FxHashMap<u32, VReg>,
    /// A 64-bit constant -> its broadcast, for the rest of the block.
    const64: FxHashMap<u64, VReg>,
    /// A scalar register -> its broadcast, until the scalar is defined again.
    scalars: FxHashMap<VReg, VReg>,
    /// One entry per tree reading a constant vector made in this block (64-bit pattern, vector,
    /// whether a `VConst`): how much a loop with registers to spare gains by computing that
    /// vector once in front of it.
    hoist_candidates: Vec<(u64, VReg, bool)>,
}

impl SplatCache {
    /// The 32-bit pattern `k` in every lane, made once per block when `share`.
    fn vconst(&mut self, f: &mut Func, k: u32, share: bool, out: &mut Vec<Inst>) -> VReg {
        let n = u64::from(k) << 32 | u64::from(k);
        if share {
            if let Some(&prior) = self.vconsts.get(&k) {
                self.hoist_candidates.push((n, prior, true));
                return prior;
            }
        }
        let v = f.vreg(Cls::V128);
        out.push(Inst::VConst(v, k));
        if share {
            self.vconsts.insert(k, v);
            self.hoist_candidates.push((n, v, true));
        }
        v
    }
}

/// Up to four lanes of one packed value: `SlpTree::lanes` of them, then `NO_LANE`.
pub(crate) type LaneTuple = [VReg; 4];
const NO_LANE: VReg = VReg(u32::MAX);

/// How a tuple of lanes becomes a vector.
#[derive(Clone, Copy)]
pub(crate) enum SlpNode {
    /// the scalar registers as they are at the tree (one broadcast when every lane is the same)
    Leaf,
    /// one vector load of `base + off` for lanes the region loads one by one (32-bit lanes)
    Load(VReg, i32),
    /// an `IBinI` immediate in every lane
    Imm(u32),
    Op(SlpOp, [usize; 3]),
}

/// What a region's trees read: its instructions, each register's definition there (`usize::MAX`:
/// more than one), and (f64) the first read of a stack field for each repeated read.
struct RegionView<'a> {
    ops: &'a OpPool,
    insts: &'a [Inst],
    defs: &'a RegMap<usize>,
    loads: &'a RegMap<VReg>,
    classes: &'a [VRegInfo],
    fma: bool,
}

/// The scalar instructions a tree replaces (region positions), and how many of them are loads.
struct Replaced {
    at: Lease<usize>,
    loads: usize,
}

/// A packed expression of one store-free region: two f64 lanes, or four f32 or 32-bit integer lanes.
struct SlpTree {
    width: VW,
    lanes: usize,
    // Children precede their parent. Leaves read the original scalar registers.
    nodes: Lease<(LaneTuple, SlpNode)>,
    /// (at most 96: a search)
    cached: Lease<(LaneTuple, usize)>,
}

impl SlpTree {
    fn new(width: VW) -> SlpTree {
        SlpTree { width, lanes: if width == VW::D { 2 } else { 4 }, nodes: lease(), cached: lease() }
    }

    fn collect(&mut self, mut t: LaneTuple, cx: &RegionView) -> Option<usize> {
        let n = self.lanes;
        for r in &mut t[..n] {
            *r = *cx.loads.get(*r).unwrap_or(r);
        }
        if let Some(&(_, idx)) = self.cached.iter().find(|c| c.0 == t) {
            return Some(idx);
        }
        // Bound speculative work per seed, including the depth before the first leaf.
        if self.cached.len() == 96 {
            return None;
        }
        let seen = self.cached.len();
        self.cached.push((t, usize::MAX));
        // A register defined more than once in the region has no one value at the tree.
        if t[..n].iter().any(|r| cx.defs.get(*r) == Some(&usize::MAX)) {
            return None;
        }
        let node = if t[1..n].iter().all(|&r| r == t[0]) {
            SlpNode::Leaf
        } else if let Some((base, off)) = self.vector_load(&t[..n], cx) {
            SlpNode::Load(base, off)
        } else {
            self.op_node(&t, cx)?
        };
        let idx = self.nodes.len();
        self.nodes.push((t, node));
        self.cached[seen].1 = idx;
        Some(idx)
    }

    /// 32-bit lanes the region loads one by one from side by side: one vector load.
    fn vector_load(&self, regs: &[VReg], cx: &RegionView) -> Option<(VReg, i32)> {
        if self.width != VW::S {
            return None;
        }
        let m = match cx.insts[*cx.defs.get(regs[0])?] {
            Inst::Load(m @ (Mem::F32 | Mem::Int(4, _)), ..) => m,
            _ => return None,
        };
        let (_, base, off) = contiguous_loads(cx.insts, cx.defs, regs, m)?;
        Some((base, off))
    }

    /// The lanes as one operation of packed operands, or a leaf when they are different operations;
    /// None when no tree over them is sound.
    fn op_node(&mut self, t: &LaneTuple, cx: &RegionView) -> Option<SlpNode> {
        let n = self.lanes;
        let op = |r: VReg| cx.defs.get(r).and_then(|&i| slp_op(&cx.insts[i], self.width, cx.classes, cx.fma));
        let Some(first) = op(t[0]) else { return Some(SlpNode::Leaf) };
        let mut ops = [first; 4];
        for k in 1..n {
            match op(t[k]) {
                Some(o) if (o.0, o.3) == (first.0, first.3) => ops[k] = o,
                _ => return Some(SlpNode::Leaf),
            }
        }
        let x = first.0;
        let mut children = [0; 3];
        for j in 0..x.arity() {
            if let (1, Some(k)) = (j, first.3) {
                children[1] = self.nodes.len();
                self.nodes.push(([NO_LANE; 4], SlpNode::Imm(k as u32)));
                continue;
            }
            let mut args = [NO_LANE; 4];
            for k in 0..n {
                args[k] = ops[k].2[j];
                // each lane reads its operand's one value in the region, defined before it
                if cx.defs.get(args[k]).is_some_and(|i| Some(i) >= cx.defs.get(t[k])) {
                    return None;
                }
            }
            let child = self.collect(args, cx)?;
            // a compare's lane masks are a select's alone
            if matches!(self.nodes[child].1, SlpNode::Op(o, _) if o.mask()) != (x == SlpOp::Select && j == 0) {
                return None;
            }
            children[j] = child;
        }
        if x.arity() == 1 {
            children[1] = children[0];
        }
        Some(SlpNode::Op(x, children))
    }

    /// Every scalar instruction removed belongs exclusively to this tree: each operation lane's
    /// value is read by the tree alone (`extra`: the seed's own instructions, which go too) or is
    /// one of the `roots` it extracts again, and none is also a scalar input. Shared subexpressions
    /// are computed once; an outside consumer or a dependence through a scalar leaf keeps the
    /// original trees. A load lane goes when only those instructions read it.
    fn replaced(&self, roots: &[VReg], extra: &[usize], uses: &[u32], cx: &RegionView) -> Option<Replaced> {
        let n = self.lanes;
        let (mut ops, mut inputs) = (lease::<VReg>(), lease::<VReg>());
        let mut at = collected(extra.iter().copied());
        for (t, node) in &self.nodes {
            match node {
                SlpNode::Op(..) => {
                    for &v in &t[..n] {
                        ops.push(v);
                        at.push(*cx.defs.get(v).unwrap());
                    }
                }
                SlpNode::Leaf => inputs.extend(t[..n].iter().copied()),
                SlpNode::Load(..) | SlpNode::Imm(_) => {}
            }
        }
        ops.sort_unstable_by_key(|v| v.0);
        if ops.windows(2).any(|w| w[0] == w[1]) {
            return None;
        }
        inputs.sort_unstable_by_key(|v| v.0);
        let input = |v: &VReg| inputs.binary_search_by_key(&v.0, |r| r.0).is_ok();
        // the registers the replaced instructions read, one entry per read
        let mut reads = lease::<VReg>();
        for &i in &at {
            for_uses(cx.ops, &cx.insts[i], |r| reads.push(r));
        }
        reads.sort_unstable_by_key(|v| v.0);
        let only_tree = |v: &VReg| {
            let from = reads.partition_point(|r| r.0 < v.0);
            uses[v.0 as usize] as usize == reads[from..].partition_point(|r| r == v)
        };
        if ops.iter().any(input) || !ops.iter().all(|v| roots.contains(v) || only_tree(v)) {
            return None;
        }
        let mut loads = 0;
        for (t, node) in &self.nodes {
            if let SlpNode::Load(..) = node {
                for v in &t[..n] {
                    let i = *cx.defs.get(*v).unwrap();
                    if only_tree(v) && !input(v) && !at.contains(&i) {
                        at.push(i);
                        loads += 1;
                    }
                }
            }
        }
        Some(Replaced { at, loads })
    }

    /// Two f64 lanes: at least six operations, and more than the bit casts and packs around them.
    fn pair_profitable(&self, insts: &[Inst], defs: &RegMap<usize>) -> bool {
        let mut ops = 0;
        let mut overhead = 4; // two 64-bit extracts and bit casts
        for &(t, node) in &self.nodes {
            if let SlpNode::Op(..) = node {
                ops += 1;
            } else {
                let constant = double_constant(t[0], insts, defs);
                overhead += if t[0] == t[1] || constant.is_some() && constant == double_constant(t[1], insts, defs) { 2 } else { 4 };
            }
        }
        ops >= 6 && ops > overhead
    }

    /// Four lanes: the scalar instructions `replaced` against the vector ones made (one per
    /// operation, load and broadcast, four per lane-by-lane pack), plus what the seed's own
    /// instructions save (`seed`, negative for a cost). Without a load the tree must have three
    /// operations and save two more.
    fn quad_profitable(&self, replaced: &Replaced, seed: i64) -> bool {
        let (mut ops, mut loads, mut made) = (0i64, 0i64, 0i64);
        for (t, node) in &self.nodes {
            made += match node {
                SlpNode::Op(..) => {
                    ops += 1;
                    1
                }
                SlpNode::Load(..) => {
                    loads += 1;
                    1
                }
                SlpNode::Leaf if t[1..].iter().any(|&r| r != t[0]) => 4,
                SlpNode::Leaf | SlpNode::Imm(_) => 1,
            };
        }
        let gain = self.lanes as i64 * ops + replaced.loads as i64 - made + seed;
        if loads > 0 { gain > 0 } else { ops >= 3 && gain >= 2 }
    }

    /// The vector code of a two-lane f64 tree, its results extracted into the roots' registers.
    fn emit_pair(&self, f: &mut Func, insts: &[Inst], defs: &RegMap<usize>, constants: &RegMap<u64>, cache: &mut SplatCache, share: bool) -> Vec<Inst> {
        let mut out = Vec::new();
        let mut vectors = Vec::new();
        for &(t, node) in &self.nodes {
            let (lo, hi) = (t[0], t[1]);
            let v = match node {
                SlpNode::Op(op, children) => {
                    let v = f.vreg(Cls::V128);
                    out.push(op.emit(VW::D, v, children.map(|i| vectors[i])));
                    v
                }
                SlpNode::Load(..) | SlpNode::Imm(_) => unreachable!("an f64 tree reads its loads as scalars"),
                SlpNode::Leaf => {
                    let constant = |v| double_constant(v, insts, defs).or_else(|| constants.get(v).copied());
                    let bits = |f: &mut Func, s, out: &mut Vec<Inst>| {
                        let r = f.vreg(Cls::I);
                        out.push(match constant(s) {
                            Some(n) => Inst::Iconst(r, n as i64),
                            None => Inst::Conv(Conv::FToBits(true), r, s),
                        });
                        r
                    };
                    let k = constant(lo);
                    if lo == hi || (k.is_some() && k == constant(hi)) {
                        if let Some(n) = k.filter(|&n| n as u32 == (n >> 32) as u32) {
                            cache.vconst(f, n as u32, share, &mut out)
                        } else {
                            // These broadcasts otherwise materialise a 64-bit literal in an
                            // integer register for every independent tree in the same block.
                            if let Some(n) = k {
                                if let Some(&prior) = cache.const64.get(&n) {
                                    if share {
                                        cache.hoist_candidates.push((n, prior, false));
                                    }
                                    vectors.push(prior);
                                    continue;
                                }
                            } else if share {
                                // The same scalar feeds both lanes of several trees (a point's
                                // coordinate in each gradient): one broadcast while it is unchanged.
                                if let Some(&prior) = cache.scalars.get(&lo) {
                                    vectors.push(prior);
                                    continue;
                                }
                            }
                            let v = f.vreg(Cls::V128);
                            if let Some(n) = k {
                                cache.const64.insert(n, v);
                                if share {
                                    cache.hoist_candidates.push((n, v, false));
                                }
                            } else if share {
                                cache.scalars.insert(lo, v);
                            }
                            let a = bits(f, lo, &mut out);
                            out.push(Inst::VX(VX::Splat(VW::D), v, a, a));
                            v
                        }
                    } else {
                        let (a, b) = (bits(f, lo, &mut out), bits(f, hi, &mut out));
                        let (t, v) = (f.vreg(Cls::V128), f.vreg(Cls::V128));
                        out.push(Inst::VX(VX::FromLo64, t, a, a));
                        out.push(Inst::VX(VX::Insert(VW::D, 1), v, t, b));
                        v
                    }
                }
            };
            vectors.push(v);
        }
        let (t, _) = *self.nodes.last().unwrap();
        let v = *vectors.last().unwrap();
        for lane in 0..2 {
            extract_lane(f, VW::D, t[lane], v, lane as u8, None, &mut out);
        }
        out
    }

    /// The vector code of a four-lane tree; returns it and the root's vector. Leaves that are
    /// constants (`constants`: defined once in the function) are `VConst`s.
    fn emit_quad(&self, f: &mut Func, insts: &[Inst], defs: &RegMap<usize>, constants: &RegMap<u32>, cache: &mut SplatCache, share: bool) -> (Vec<Inst>, VReg) {
        let mut out = Vec::new();
        let mut vectors = Vec::new();
        let constant = |r: VReg| match defs.get(r).and_then(|&i| insts.get(i)) {
            Some(&Inst::Fconst(_, bits, false)) => Some(bits as u32),
            Some(&Inst::Iconst(_, k)) => Some(k as u32),
            _ => constants.get(r).copied(),
        };
        for (t, node) in &self.nodes {
            let v = match *node {
                SlpNode::Op(op, children) => {
                    let v = f.vreg(Cls::V128);
                    out.push(op.emit(VW::S, v, children.map(|i| vectors[i])));
                    v
                }
                SlpNode::Load(base, off) => {
                    let v = f.vreg(Cls::V128);
                    out.push(Inst::VLoad(v, base, off));
                    v
                }
                SlpNode::Imm(k) => cache.vconst(f, k, share, &mut out),
                SlpNode::Leaf if t[1..].iter().any(|&r| r != t[0]) => {
                    let v = f.vreg(Cls::V128);
                    pack_scalars(f, v, t, false, &mut out);
                    v
                }
                SlpNode::Leaf => match (constant(t[0]), cache.scalars.get(&t[0]).copied().filter(|_| share)) {
                    (Some(k), _) => cache.vconst(f, k, share, &mut out),
                    (None, Some(prior)) => {
                        cache.hoist_candidates.push((0, prior, false));
                        prior
                    }
                    (None, None) => {
                        let v = f.vreg(Cls::V128);
                        out.push(Inst::VSplat(v, t[0]));
                        if share {
                            cache.scalars.insert(t[0], v);
                            cache.hoist_candidates.push((0, v, false));
                        }
                        v
                    }
                },
            };
            vectors.push(v);
        }
        (out, *vectors.last().unwrap())
    }
}

/// Reads of each register in `f`, its blocks' terminators included.
pub(crate) fn use_counts(f: &Func) -> Lease<u32> {
    let mut uses = filled(f.vregs.len(), 0u32);
    let mut regs = lease::<VReg>();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |v| uses[v.0 as usize] += 1);
        }
        regs.clear();
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut regs);
        for v in &regs {
            uses[v.0 as usize] += 1;
        }
    }
    uses
}

/// Block `b` from `old`, its instructions before packing, with `insert` in front of its positions
/// and the instructions at `removed_at` gone; source positions follow.
fn splice_block(mut b: BlockMut<'_>, old: &[Inst], pos: &[u64], insert: &FxHashMap<usize, Vec<Inst>>, removed_at: &[bool]) {
    let (mut insts, mut at) = (lease::<Inst>(), lease::<u64>());
    for (i, (&inst, &p)) in old.iter().zip(pos).enumerate() {
        insts.extend(insert.get(&i).into_iter().flatten().copied());
        if !removed_at[i] {
            insts.push(inst);
        }
        at.resize(insts.len(), p);
    }
    b.replace(&insts, &at);
}

/// What a region's instructions say of each register, for the regions of one function in turn:
/// where it is defined, first read, and how often it is read.
struct RegionMaps {
    defs: RegMap<usize>,
    first_use: RegMap<usize>,
    local_uses: RegMap<u32>,
    /// of a stack field read again, the register of its first read
    loads: RegMap<VReg>,
    /// each stack field read, and its first register
    fields: SlotFields,
}

impl RegionMaps {
    fn new() -> Self {
        Self { defs: RegMap::new(), first_use: RegMap::new(), local_uses: RegMap::new(), loads: RegMap::new(), fields: SlotFields::default() }
    }

    fn cleared(&mut self) -> &mut Self {
        self.defs.clear();
        self.first_use.clear();
        self.local_uses.clear();
        self.loads.clear();
        self.fields.clear();
        self
    }
}

/// Stack fields, (slot, offset), and the register each was read into.
type SlotFields = FxHashMap<(u32, i32), VReg>;

/// Schedule complete tree pairs at the later root, before either scalar result is observed.
fn plan_double_region(
    f: &mut Func,
    region: &[Inst],
    slots: &[Option<(u32, u32)>],
    uses: &[u32],
    fma: bool,
    start: usize,
    removed_at: &mut [bool],
    insert: &mut FxHashMap<usize, Vec<Inst>>,
    constants: &RegMap<u64>,
    maps: &mut RegionMaps,
    cache: &mut SplatCache,
    // (slot, offset) -> the block's first load of that field still current, when sharing
    block: Option<(&mut SlotFields, &RegMap<u32>)>,
) {
    let RegionMaps { defs, first_use, local_uses, loads, fields } = maps.cleared();
    let mut seeds = lease::<(VReg, VReg)>();
    // RIR registers are mutable. Within a region we require a single version:
    // no repeated definition and no read of the incoming version before a definition.
    let mut unique = true;
    for (i, inst) in region.iter().enumerate() {
        for_uses(&f.ops, inst, |v| {
            first_use.or_insert(v, i);
            *local_uses.or_insert(v, 0) += 1;
        });
        for_defs(&f.ops, inst, |v| unique &= defs.insert(v, i).is_none() && !first_use.contains(v));
        if let Inst::FBin(_, true, _, a, b) = *inst {
            if a != b {
                seeds.push((a, b));
            }
        }
    }
    if !unique {
        return;
    }
    // A common scalar consumer provides a pair; independent live-outs with
    // the same operation (e.g. two returned coordinates) also provide one.
    let mut live_out = lease::<(SlpOp, VReg)>();
    for inst in region {
        if let Some((op, d, ..)) = slp_op(inst, VW::D, &f.vregs, fma) {
            if f.cls(d) != Cls::F64 { continue; }
            if uses[d.0 as usize] > *local_uses.get(d).unwrap_or(&0) {
                match live_out.iter_mut().find(|l| l.0 == op) {
                    Some(l) => seeds.push((std::mem::replace(&mut l.1, d), d)),
                    None => live_out.push((op, d)),
                }
            }
        }
    }
    // Only nontrapping reads of fixed stack fields can enter this store-free region.
    // Two reads of the same field provide one scalar input to every packed tree.
    // A field read in an earlier region of the block is still that value when no store to its
    // slot came between (the caller drops those) and its register has no other definition.
    let share = block.is_some();
    let mut block = block;
    for inst in region {
        if let Inst::Load(Mem::F64, d, base, off) = *inst {
            if let Some((slot, _)) = slots[base.0 as usize] {
                if let Some((known, _)) = &block {
                    if let Some(&prior) = known.get(&(slot, off)) {
                        if prior != d {
                            loads.insert(d, prior);
                        }
                        continue;
                    }
                }
                let first = *fields.entry((slot, off)).or_insert(d);
                if first != d {
                    loads.insert(d, first);
                } else if let Some((known, block_defs)) = &mut block {
                    if block_defs.get(d) == Some(&1) {
                        known.insert((slot, off), d);
                    }
                }
            }
        }
    }
    let mut accepted = Vec::new();
    {
        let view = RegionView { ops: &f.ops, insts: region, defs, loads, classes: &f.vregs, fma };
        for &(lo, hi) in seeds.iter().rev() {
            let (Some(&a), Some(&b)) = (defs.get(lo), defs.get(hi)) else { continue };
            let at = a.max(b);
            if removed_at[a]
                || removed_at[b]
                || first_use.get(lo).is_some_and(|&u| u <= at)
                || first_use.get(hi).is_some_and(|&u| u <= at)
            {
                continue;
            }
            let (Some((x, ..)), Some((y, ..))) = (slp_op(&region[a], VW::D, &f.vregs, fma), slp_op(&region[b], VW::D, &f.vregs, fma)) else { continue };
            if x != y {
                continue;
            }
            let mut tree = SlpTree::new(VW::D);
            if tree.collect([lo, hi, NO_LANE, NO_LANE], &view).is_none() || !tree.pair_profitable(region, defs) {
                continue;
            }
            let Some(replaced) = tree.replaced(&[lo, hi], &[], uses, &view) else { continue };
            if replaced.at.iter().any(|&i| removed_at[i]) {
                continue;
            }
            for &i in &replaced.at {
                removed_at[i] = true;
            }
            accepted.push((at, tree));
        }
    }
    // Seed priority is independent of emission order. Only an earlier
    // broadcast in program order can supply a later tree.
    accepted.sort_unstable_by_key(|(at, _)| *at);
    for (at, tree) in accepted {
        insert.insert(start + at, tree.emit_pair(f, region, defs, constants, cache, share));
    }
}

fn pack_double_trees(options: &relax_session::Options, f: &mut Func) -> bool {
    let share = !relax_backend::stats::opt_off(options, "-vecsplat");
    let fma = crate::opt::hardware_fma(options);
    // Avoid allocating any per-register tables for ordinary integer or short FP blocks.
    let candidates = collected(f
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b.insts.iter().filter(|i| slp_op(i, VW::D, &f.vregs, fma).is_some()).take(12).count() == 12)
        .map(|(i, _)| i));
    if candidates.is_empty() {
        return false;
    }
    let uses = use_counts(f);
    let mut slots = filled(f.vregs.len(), None::<(u32, u32)>);
    let mut constants = RegMap::new();
    let mut seen = filled(f.vregs.len(), false);
    for &v in &f.params {
        seen[v.vreg.0 as usize] = true;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |v| {
                let vi = v.0 as usize;
                if seen[vi] {
                    constants.remove(v);
                } else if let Inst::Fconst(_, bits, true) = *i {
                    constants.insert(v, bits);
                }
                slots[vi] = match *i {
                    Inst::SlotAddr(_, s) if !seen[vi] => Some((s, f.slots[s as usize].size)),
                    _ => None,
                };
                seen[vi] = true;
            });
        }
    }
    let mut changed = false;
    // per constant vector made, the trees reading it
    let mut readers: FxHashMap<VReg, u32> = FxHashMap::default();
    let mut maps = RegionMaps::new();
    let mut block_defs: RegMap<u32> = RegMap::new();
    let mut block_fields = SlotFields::default();
    for &bi in &candidates {
        let at = head_pos(f, bi);
        let (old, old_pos) = copied(f, bi);
        let mut removed_at = filled(old.len(), false);
        let mut insert = FxHashMap::default();
        // Nothing here outlives the block: registers are mutable across edges.
        let mut cache = SplatCache::default();
        block_fields.clear();
        block_defs.clear();
        if share {
            for i in &old {
                for_defs(&f.ops, i, |d| *block_defs.or_insert(d, 0) += 1);
            }
        }
        // Only fixed, in-bounds reads of known stack slots can occur between trees.
        // No stores (including atomics), FP environment operations, calls or traps.
        let barrier = |i: &Inst, classes: &[VRegInfo]| match *i {
            Inst::Load(Mem::F64, _, base, off) => !slots[base.0 as usize].is_some_and(|(_, size)| off >= 0 && off as u64 + 8 <= size as u64),
            Inst::SlotAddr(..) | Inst::Fconst(_, _, true) => false,
            _ => slp_op(i, VW::D, classes, fma).is_none(),
        };
        let mut start = 0;
        while start < old.len() {
            let end = start + old[start..].iter().position(|i| barrier(i, &f.vregs)).unwrap_or(old.len() - start);
            let region = &old[start..end];
            // A scalar defined in this region is read by its trees only after that definition
            // (plan_double_region requires it): a broadcast of its earlier value ends here.
            for i in region {
                for_defs(&f.ops, i, |d| { cache.scalars.remove(&d); });
            }
            if region.len() >= 12 {
                let block = share.then_some((&mut block_fields, &block_defs));
                plan_double_region(f, region, &slots, &uses, fma, start, &mut removed_at[start..end], &mut insert, &constants, &mut maps, &mut cache, block);
            }
            if let Some(stop) = old.get(end) {
                if matches!(*stop, any_call!()) {
                    cache.vconsts.clear();
                    cache.const64.clear();
                    cache.scalars.clear();
                }
                for_defs(&f.ops, stop, |d| { cache.scalars.remove(&d); });
                // Regions never join across it, but a field read before it is the same value
                // after it unless it may have written that field: an in-bounds store to a
                // stack slot writes that slot only, other effects may write any.
                let slot_of = |base: VReg, off: i32, bytes: u64| slots[base.0 as usize]
                    .filter(|&(_, size)| off >= 0 && off as u64 + bytes <= size as u64).map(|(s, _)| s);
                let written = match *stop {
                    Inst::Store(m, base, off, _) => Some(slot_of(base, off, relax_backend::passes::mem_size(m) as u64)),
                    Inst::VStore(base, off, v) => Some(slot_of(base, off, relax_backend::passes::vec_bytes(&f.vregs, v) as u64)),
                    ref other if relax_backend::passes::is_pure(other) => None,
                    _ => Some(None),
                };
                match written {
                    Some(Some(slot)) => block_fields.retain(|&(s, _), _| s != slot),
                    Some(None) => block_fields.clear(),
                    None => {}
                }
            }
            start = end + 1;
        }
        for &(_, v, _) in &cache.hoist_candidates {
            *readers.entry(v).or_default() += 1;
        }
        if insert.is_empty() {
            f.blocks.at_mut(bi).refresh_op_mask();
            note_slp(f, bi, at, Some("no-f64-tree"));
            continue;
        }
        changed = true;
        splice_block(f.blocks.at_mut(bi), &old, &old_pos, &insert, &removed_at);
        note_slp(f, bi, at, None);
    }
    if changed && share {
        hoist_constant_splats(options, f, &readers);
    }
    changed
}

/// Registers `f` defines once, by a constant of 32-bit lanes: an f32's bits or an integer's low
/// 32 bits.
fn constants32(f: &Func) -> RegMap<u32> {
    let mut seen = filled(f.vregs.len(), false);
    for &v in &f.params {
        seen[v.vreg.0 as usize] = true;
    }
    let mut constants = RegMap::new();
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |v| {
                let first = !std::mem::replace(&mut seen[v.0 as usize], true);
                match *i {
                    Inst::Fconst(_, bits, false) if first => constants.insert(v, bits as u32),
                    Inst::Iconst(_, k) if first => constants.insert(v, k as u32),
                    _ => constants.remove(v),
                };
            });
        }
    }
    constants
}

/// The four f32 terms (in operand order) of the sum `region[p]` and the positions of its three
/// adds: `(t0 + t1) + (t2 + t3)`, or with `fast` any association. An inner add is read by its
/// parent alone; every operand has one definition in the region, before its reader, or none.
fn sum_terms(region: &[Inst], defs: &RegMap<usize>, uses: &[u32], p: usize, fast: bool) -> Option<(LaneTuple, [usize; 3])> {
    let add = |i: usize| match region[i] {
        Inst::FBin(FOp::Add, false, _, a, b) => Some([a, b]),
        _ => None,
    };
    let [a, b] = add(p)?;
    let mut terms = [NO_LANE; 4];
    let mut adds = [p, 0, 0];
    let (mut n, mut m) = (0, 1);
    // depth first, in operand order: (operand, the add reading it)
    let mut stack = [(NO_LANE, 0); 6];
    stack[..2].copy_from_slice(&[(b, p), (a, p)]);
    let mut sp = 2;
    while sp > 0 {
        sp -= 1;
        let (v, reader) = stack[sp];
        let def = defs.get(v).copied();
        if def.is_some_and(|i| i >= reader) {
            return None;
        }
        match def.filter(|_| uses[v.0 as usize] == 1 && m < 3 && (fast || reader == p)).and_then(|i| Some((i, add(i)?))) {
            Some((i, [x, y])) => {
                adds[m] = i;
                m += 1;
                stack[sp] = (y, i);
                stack[sp + 1] = (x, i);
                sp += 2;
            }
            None if n < 4 => {
                terms[n] = v;
                n += 1;
            }
            None => return None,
        }
    }
    (n == 4 && m == 3).then_some((terms, adds))
}

/// Pack the four-lane trees of one store-free region (`pack_quad_trees`). A tree goes at its seed's
/// last instruction: every register it reads has one definition in the region, before its readers,
/// or none, so it holds there the value the tree's operations read.
fn plan_quad_region(
    f: &mut Func,
    stack_room: Option<&[u32]>,
    region: &[Inst],
    uses: &[u32],
    fast: bool,
    fma: bool,
    start: usize,
    removed_at: &mut [bool],
    insert: &mut FxHashMap<usize, Vec<Inst>>,
    constants: &RegMap<u32>,
    maps: &mut RegionMaps,
    cache: &mut SplatCache,
    share: bool,
) {
    let RegionMaps { defs, first_use, local_uses, loads: no_loads, .. } = maps.cleared();
    for (i, inst) in region.iter().enumerate() {
        for_uses(&f.ops, inst, |v| {
            first_use.or_insert(v, i);
            *local_uses.or_insert(v, 0) += 1;
        });
        for_defs(&f.ops, inst, |v| {
            if defs.insert(v, i).is_some() { defs.insert(v, usize::MAX); }
        });
    }
    // (lanes, the seed's last instruction, a sum's three adds)
    let mut seeds = lease::<(LaneTuple, usize, Option<[usize; 3]>)>();
    // per operation, up to four of its values later code reads
    let mut live_out = lease::<((SlpOp, Option<i64>), LaneTuple, usize)>();
    for (i, inst) in region.iter().enumerate() {
        if stack_room.is_some() {
            let Inst::FBin(op, false, ..) = inst else { continue };
            for n in [3, 4] {
                if i + 1 < n { continue; }
                let mut lanes = [NO_LANE; 4];
                if region[i + 1 - n..=i].iter().zip(&mut lanes).all(|(inst, r)| {
                    let Inst::FBin(o, false, d, ..) = inst else { return false };
                    *r = *d;
                    o == op
                }) {
                    seeds.push((lanes, i, None));
                }
            }
            continue;
        }
        if let Some((terms, adds)) = sum_terms(region, defs, uses, i, fast) {
            seeds.push((terms, i, Some(adds)));
        }
        let Some((op, d, _, imm)) = slp_op(inst, VW::S, &f.vregs, fma) else { continue };
        if f.cls(d) != Cls::F32 || defs.get(d) != Some(&i) || uses[d.0 as usize] <= *local_uses.get(d).unwrap_or(&0) {
            continue;
        }
        match live_out.iter().position(|g| g.0 == (op, imm)) {
            Some(g) => {
                let (_, lanes, n) = &mut live_out[g];
                lanes[*n] = d;
                *n += 1;
                if *n == 4 {
                    seeds.push((*lanes, i, None));
                    live_out.swap_remove(g);
                }
            }
            None => live_out.push(((op, imm), [d, NO_LANE, NO_LANE, NO_LANE], 1)),
        }
    }
    if seeds.is_empty() {
        return;
    }
    let mut accepted = Vec::new();
    {
        let view = RegionView { ops: &f.ops, insts: region, defs, loads: no_loads, classes: &f.vregs, fma };
        for &(lanes, at, sum) in seeds.iter().rev() {
            // (the results, and how many)
            let (all_roots, n) = match (sum, &region[at]) {
                (Some(_), &Inst::FBin(_, _, r, ..)) => ([r, NO_LANE, NO_LANE, NO_LANE], 1),
                _ => (lanes, if lanes[3] == NO_LANE { 3 } else { 4 }),
            };
            let roots = &all_roots[..n];
            // the tree defines its results at `at`: nothing in the region reads them before
            if roots.iter().any(|r| defs.get(*r) == Some(&usize::MAX) || first_use.get(*r).is_some_and(|&u| u <= at)) {
                continue;
            }
            let extra = sum.as_ref().map_or(&[][..], |adds| &adds[..]);
            if extra.iter().any(|&i| removed_at[i]) {
                continue;
            }
            let mut tree = SlpTree::new(VW::S);
            if lanes[3] == NO_LANE { tree.lanes = 3; }
            let Some(top) = tree.collect(lanes, &view) else { continue };
            if let Some(room) = stack_room {
                let lanes = tree.lanes;
                if !matches!(tree.nodes[top].1, SlpNode::Op(..)) || !tree.nodes.iter_mut().all(|(t, node)| match *node {
                    SlpNode::Leaf => {
                        if lanes == 3 { t[3] = t[0]; }
                        t[1..].iter().all(|&x| x == t[0])
                    }
                    SlpNode::Op(SlpOp::Lane(VX::FAdd(..) | VX::FSub(..) | VX::FMul(..) | VX::FDiv(..)), _) => true,
                    SlpNode::Load(base, off) => off >= 0 && room[base.0 as usize] >= off as u32 + 16,
                    _ => false,
                }) { continue; }
            }
            if matches!(tree.nodes[top].1, SlpNode::Op(o, _) if o.mask()) {
                continue;
            }
            let Some(replaced) = tree.replaced(roots, extra, uses, &view) else { continue };
            // a sum's three adds become two shuffles, two adds and an extract; a quad's values
            // four extracts
            if !tree.quad_profitable(&replaced, if sum.is_some() { -2 } else { -(tree.lanes as i64) }) || replaced.at.iter().any(|&i| removed_at[i]) {
                continue;
            }
            for &i in &replaced.at {
                removed_at[i] = true;
            }
            accepted.push((at, tree, all_roots, n, sum.is_some()));
        }
    }
    accepted.sort_unstable_by_key(|a| a.0);
    for (at, tree, roots, n, sum) in accepted {
        let (mut code, v) = tree.emit_quad(f, region, defs, constants, cache, share);
        if sum {
            // lane 0: (t0 + t1) + (t2 + t3), each add in the scalar operand order
            let [swapped, pairs, upper, total] = std::array::from_fn(|_| f.vreg(Cls::V128));
            code.extend([
                Inst::VX(VX::ShufS(0xb1), swapped, v, v),
                Inst::VX(VX::FAdd(VW::S, NanBits::Host), pairs, v, swapped),
                Inst::VX(VX::ShufS(0x4e), upper, pairs, pairs),
                Inst::VX(VX::FAdd(VW::S, NanBits::Host), total, pairs, upper),
                Inst::VExtract(roots[0], total, 0),
            ]);
        } else {
            for (k, &r) in roots[..n].iter().enumerate() {
                code.push(Inst::VExtract(r, v, k as u8));
            }
        }
        insert.insert(start + at, code);
    }
}

/// Four-lane f32 trees in a block's store-free regions: the four terms of a sum
/// (`(t0 + t1) + (t2 + t3)`; with fast math any association) or four values of one operation that
/// later code reads, packed with their operations; lanes loaded side by side are one vector load.
fn pack_quad_trees(options: &relax_session::Options, f: &mut Func) -> bool {
    let wasm32 = options.target.starts_with("wasm32-");
    let fma = !wasm32 && crate::opt::hardware_fma(options);
    // the smallest tree that pays: four products and the three adds of their sum
    let min_ops = if wasm32 { 6 } else { 7 };
    let candidates = collected((0..f.blocks.len())
        .filter(|&b| f.blocks.insts(b).iter().filter(|i| slp_op(i, VW::S, &f.vregs, fma).is_some_and(|(_, d, ..)| f.cls(d) == Cls::F32)).take(min_ops).count() == min_ops));
    if candidates.is_empty() {
        return false;
    }
    let share = !relax_backend::stats::opt_off(options, "-vecsplat");
    let fast = !wasm32 && crate::opt::simd_fast(f);
    let room = wasm32.then(|| wasm_stack_room(f));
    let uses = use_counts(f);
    let constants = constants32(f);
    let mut changed = false;
    // per constant vector or broadcast made, the trees reading it
    let mut readers: FxHashMap<VReg, u32> = FxHashMap::default();
    let mut maps = RegionMaps::new();
    for &bi in &candidates {
        let at = head_pos(f, bi);
        let (old, old_pos) = copied(f, bi);
        let mut removed_at = filled(old.len(), false);
        let mut insert = FxHashMap::default();
        let mut cache = SplatCache::default();
        let mut start = 0;
        while start < old.len() {
            let end = start + old[start..].iter().position(|i| !relax_backend::passes::is_pure(i)).unwrap_or(old.len() - start);
            let region = &old[start..end];
            // a broadcast of a scalar this region defines again is not that scalar here
            for i in region {
                for_defs(&f.ops, i, |d| { cache.scalars.remove(&d); });
            }
            if region.len() >= min_ops {
                plan_quad_region(f, room.as_ref().map(|r| &r[..]), region, &uses, fast, fma, start, &mut removed_at[start..end], &mut insert, &constants, &mut maps, &mut cache, share);
            }
            if let Some(stop) = old.get(end) {
                if matches!(*stop, any_call!()) {
                    cache.vconsts.clear();
                    cache.scalars.clear();
                }
                for_defs(&f.ops, stop, |d| { cache.scalars.remove(&d); });
            }
            start = end + 1;
        }
        for &(_, v, _) in &cache.hoist_candidates {
            *readers.entry(v).or_default() += 1;
        }
        if insert.is_empty() {
            f.blocks.at_mut(bi).refresh_op_mask();
            note_slp(f, bi, at, Some("no-f32-tree"));
            continue;
        }
        changed = true;
        splice_block(f.blocks.at_mut(bi), &old, &old_pos, &insert, &removed_at);
        note_slp(f, bi, at, None);
    }
    if changed && share {
        hoist_constant_splats(options, f, &readers);
    }
    changed
}

/// Constant vectors made inside an innermost loop (a `VConst`, a 64-bit literal and its
/// broadcast, or a `VSplat` of a scalar the loop never defines) are computed once in front of it
/// instead of every iteration, but only while the loop leaves float registers free: each one
/// holds a register across the whole loop, and in a loop that already fills them it costs a
/// spill per iteration (measured: more than the broadcast it saves). The loop needs a single
/// block entering it that ends in a plain jump; the patterns with the most readers go first
/// (`readers`: the packed trees per vector made here; other vectors count once), at most four.
/// A constant has no inputs, a broadcast's scalar holds in front of the loop the value every
/// iteration reads, and the vector's register has no other definition, so its place in front of
/// the loop reaches every reader.
fn hoist_constant_splats(options: &relax_session::Options, f: &mut Func, readers: &FxHashMap<VReg, u32>) {
    let recipe = |i: &Inst| matches!(i, Inst::VConst(..) | Inst::VSplat(..) | Inst::VX(VX::Splat(VW::D), ..));
    if !f.blocks.iter().any(|b| b.insts.iter().any(recipe)) {
        return;
    }
    // float registers a loop may name before one more is likely a spill, and the most to add
    let (room, most) = if options.target.starts_with("aarch64-") {
        (16usize, 4usize)
    } else if options.cpu.avx512 {
        (14, 4)
    } else {
        (8, 4)
    };
    let (preds, loops) = relax_backend::passes::natural_loops(f);
    // definitions and reads per register, on the first loop that can take a vector
    let mut counts: Option<(Vec<u32>, Vec<u32>)> = None;
    for (h, body) in &loops {
        let inside = |b: usize| body.get(b).copied().unwrap_or(false);
        if *h == 0 || loops.iter().any(|(other, _)| other != h && inside(*other as usize)) {
            continue;
        }
        let members: Vec<usize> = (0..f.blocks.len()).filter(|&b| inside(b)).collect();
        if !members.iter().any(|&b| f.blocks.insts(b).iter().any(recipe))
            || members.iter().any(|&b| f.blocks.insts(b).iter().any(|i| matches!(i, any_call!()))) {
            continue;
        }
        let mut entries = preds[*h as usize].iter().copied().filter(|&p| !inside(p as usize));
        let (Some(pre), None) = (entries.next(), entries.next()) else { continue };
        if !matches!(f.blocks[pre as usize].term, Term::Jump(t) if t == *h) {
            continue;
        }
        let mut floats = FxHashSet::default();
        // the registers the loop defines
        let mut defined = FxHashSet::default();
        for &b in &members {
            for i in f.blocks.insts(b) {
                let mut note = |v: VReg| if matches!(f.cls(v), Cls::F32 | Cls::F64 | Cls::V128 | Cls::V256 | Cls::V512) { floats.insert(v); };
                for_defs(&f.ops, i, |v| {
                    note(v);
                    defined.insert(v);
                });
                for_uses(&f.ops, i, &mut note);
            }
        }
        let budget = room.saturating_sub(floats.len()).min(most);
        if budget == 0 {
            continue;
        }
        let (ndef, nuse) = counts.get_or_insert_with(|| {
            let (mut ndef, mut nuse) = (vec![0u32; f.vregs.len()], vec![0u32; f.vregs.len()]);
            for p in &f.params {
                ndef[p.vreg.0 as usize] += 1;
            }
            let mut regs = Vec::new();
            for b in &f.blocks {
                for i in b.insts {
                    for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
                    for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
                }
                // (a register a terminator reads stays where it is)
                regs.clear();
                relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut regs);
                for v in &regs {
                    ndef[v.0 as usize] += 1;
                }
            }
            (ndef, nuse)
        });
        // per 64-bit pattern (Ok) or broadcast scalar (Err): its vectors in program order
        // (block, vector), and their readers
        let mut groups: Vec<(Result<u64, VReg>, Vec<(usize, VReg)>, u32)> = Vec::new();
        for &b in &members {
            let insts = f.blocks.insts(b);
            for (k, i) in insts.iter().enumerate() {
                let (bits, v) = match *i {
                    Inst::VConst(v, n) => (Ok(u64::from(n) << 32 | u64::from(n)), v),
                    Inst::VSplat(v, s) if !defined.contains(&s) => (Err(s), v),
                    Inst::VX(VX::Splat(VW::D), v, r, r2) if r == r2 && k > 0 && ndef[r.0 as usize] == 1 && nuse[r.0 as usize] == 1 => match insts[k - 1] {
                        Inst::Iconst(d, n) if d == r => (Ok(n as u64), v),
                        _ => continue,
                    },
                    _ => continue,
                };
                if ndef[v.0 as usize] != 1 {
                    continue;
                }
                let weight = readers.get(&v).copied().unwrap_or(1);
                match groups.iter_mut().find(|g| g.0 == bits) {
                    Some(g) => { g.1.push((b, v)); g.2 += weight; }
                    None => groups.push((bits, vec![(b, v)], weight)),
                }
            }
        }
        // most readers first; then a 64-bit literal (two instructions) before a `VConst` or a
        // `VSplat`
        let mut order: Vec<usize> = (0..groups.len()).collect();
        order.sort_by_key(|&g| (std::cmp::Reverse(groups[g].2), groups[g].0.map_or(true, |n| n as u32 == (n >> 32) as u32), g));
        for &g in order.iter().take(budget) {
            let keep = groups[g].1[0].1;
            for (n, &(b, v)) in groups[g].1.iter().enumerate() {
                let mut block = f.blocks.at_mut(b);
                let Some(at) = block.insts().iter().position(|i| matches!(*i, Inst::VConst(d, _) | Inst::VSplat(d, _) | Inst::VX(VX::Splat(VW::D), d, ..) if d == v)) else { continue };
                let from = if matches!(block.insts()[at], Inst::VX(..)) { at - 1 } else { at };
                let made: Vec<Inst> = block.insts()[from..=at].to_vec();
                let positions: Vec<u64> = (from..=at).map(|k| block.pos().at(k)).collect();
                block.remove_range(from..=at);
                if n == 0 {
                    f.blocks.at_mut(pre as usize).extend_with(&made, &positions);
                } else {
                    for blocki in 0..f.blocks.len() {
                        let mut block = f.blocks.at_mut(blocki);
                        for i in &mut *block.insts_mut() {
                            i.vregs_mut(&mut f.ops, |x| if *x == v { *x = keep; });
                        }
                    }
                }
            }
        }
    }
}

/// The registers of a packed value's lanes, at most eight.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lanes {
    regs: [VReg; 8],
    n: u8,
}

impl Lanes {
    fn new(lanes: &[VReg]) -> Self {
        let mut regs = [NO_LANE; 8];
        regs[..lanes.len()].copy_from_slice(lanes);
        Self { regs, n: lanes.len() as u8 }
    }
}

impl std::ops::Deref for Lanes {
    type Target = [VReg];
    fn deref(&self) -> &[VReg] { &self.regs[..usize::from(self.n)] }
}

/// A pack ends at adjacent field stores. Keep every input read at its original
/// memory position; a later load can therefore observe an earlier packed store.
#[derive(Clone, Copy)]
pub(crate) enum FieldNode {
    Input,
    Previous(VReg),
    /// one load at the first of the lanes' loads (their positions), from `base + off`, of `Mem`
    Load([u32; 8], VReg, i32, Mem),
    /// an `IBinI` immediate in every lane
    Imm(u32),
    Op(SlpOp, [usize; 3]),
}

struct FieldTree<'a> {
    insts: &'a [Inst],
    classes: &'a [VRegInfo],
    defs: &'a RegMap<usize>,
    previous: &'a RegMap<(VReg, usize, usize)>,
    nodes: Lease<(Lanes, FieldNode)>,
    /// (at most 96: a search)
    indices: Lease<(Lanes, usize)>,
    width: VW,
    fma: bool,
}

impl FieldTree<'_> {
    fn collect(&mut self, regs: Lanes, before: usize) -> Option<usize> {
        // A read of an incoming value followed by a definition, or multiple
        // definitions in this region, cannot be delayed to the store.
        if regs.iter().any(|r| self.defs.get(*r).is_some_and(|&i| i >= before)) {
            return None;
        }
        if let Some(&(_, id)) = self.indices.iter().find(|x| x.0 == regs) { return Some(id); }
        // As for SlpTree, bound speculative descent per seed. The scalar
        // code remains available for expressions beyond the search budget.
        if self.indices.len() >= 96 { return None; }
        // f32 and 32-bit integer lanes share the width, not their extracts
        if regs.iter().any(|r| self.classes[r.0 as usize].cls() != self.classes[regs[0].0 as usize].cls()) { return None; }
        let seen = self.indices.len();
        self.indices.push((regs, usize::MAX));
        let at = |r: &VReg| self.defs.get(*r).copied();
        let def = |r: &VReg| at(r).and_then(|i| self.insts.get(i));
        let n = regs.len();
        let old = self.previous.get(regs[0]).map(|x| x.0);
        let node = if old.is_some_and(|v| regs.iter().enumerate().all(|(lane, r)|
            self.previous.get(*r) == Some(&(v, lane, n)))) {
            FieldNode::Previous(old.unwrap())
        } else if let Some(&Inst::Load(m, ..)) = def(&regs[0]) {
            let width = match m { Mem::F64 => Some(VW::D), Mem::F32 | Mem::Int(4, _) => Some(VW::S), _ => None };
            match contiguous_loads(self.insts, self.defs, &regs, m).filter(|_| width == Some(self.width)) {
                Some((lanes, base, off)) => FieldNode::Load(lanes, base, off, m),
                None => FieldNode::Input,
            }
        } else if regs.iter().all(|r| *r == regs[0]) {
            FieldNode::Input
        } else {
            let op_of = |r: &VReg| slp_op(def(r)?, self.width, self.classes, self.fma);
            let first = op_of(&regs[0]);
            // each lane's operands
            let mut operands = [[NO_LANE; 3]; 8];
            if let Some(first) = first.filter(|first| regs.iter().zip(&mut operands).all(|(r, x)| op_of(r).is_some_and(|o| {
                *x = o.2;
                (o.0, o.3) == (first.0, first.3)
            }))) {
                let op = first.0;
                let mut children = [0; 3];
                for (j, child) in children[..op.arity()].iter_mut().enumerate() {
                    if let (1, Some(k)) = (j, first.3) {
                        *child = self.nodes.len();
                        self.nodes.push((Lanes::new(&[]), FieldNode::Imm(k as u32)));
                        continue;
                    }
                    let mut args = regs;
                    for (a, x) in args.regs[..n].iter_mut().zip(&operands) { *a = x[j]; }
                    // Each lane reads its own operand version at its own definition.
                    if args.iter().zip(regs.iter()).any(|(a, r)| at(a).is_some_and(|i| i >= at(r).unwrap())) { return None; }
                    *child = self.collect(args, before)?;
                    // a compare's lane masks are a select's alone
                    if matches!(self.nodes[*child].1, FieldNode::Op(o, _) if o.mask()) != (op == SlpOp::Select && j == 0) { return None; }
                }
                if op.arity() == 1 { children[1] = children[0]; }
                FieldNode::Op(op, children)
            } else { FieldNode::Input }
        };
        let id = self.nodes.len();
        self.indices[seen].1 = id;
        self.nodes.push((regs, node));
        Some(id)
    }

    fn profitable(&self) -> bool {
        let Some((roots, FieldNode::Op(op, _))) = self.nodes.last() else { return false };
        if op.mask() { return false; }
        let half = self.width == VW::S && roots.len() == 2;
        let mut savings = 0;
        // A half-width store crosses from SIMD to integer registers. Each
        // eight-byte load crosses back. Count both, plus the construction of
        // nonuniform inputs, before replacing paired scalar loads and stores.
        let mut cost = usize::from(half);
        let mut memory_input = false;
        for (regs, node) in &self.nodes {
            match node {
                FieldNode::Op(..) => savings += regs.len() - 1,
                FieldNode::Load(..) => { memory_input = true; cost += usize::from(half); }
                FieldNode::Previous(_) => memory_input = true,
                FieldNode::Input if regs.iter().any(|r| r != &regs[0]) => cost += regs.len() + usize::from(half),
                FieldNode::Input | FieldNode::Imm(_) => cost += 1,
            }
        }
        memory_input && savings >= cost
    }

    /// The x64 back end has a 256-bit form (`Gen::y`) of every operation.
    fn ymm_ops(&self) -> bool {
        self.nodes.iter().all(|(_, node)| match *node {
            FieldNode::Op(SlpOp::Lane(op), _) => relax_backend::pair256::op256(op) || relax_backend::pair256::op256_ints(op),
            _ => true,
        })
    }

    /// How each root lane's register holds its integer (see `int_extension`); f32 and f64 lanes need none.
    fn root_extensions(&self) -> [Option<bool>; 8] {
        let (roots, _) = self.nodes.last().unwrap();
        let mut all = [None; 8];
        for (e, r) in all.iter_mut().zip(roots.iter()) { *e = self.defs.get(*r).and_then(|&i| int_extension(&self.insts[i])); }
        all
    }
}

/// The upper half of a 256-bit `v` (none for a 128-bit one), for the lanes above the lower half's.
fn upper_half(f: &mut Func, v: VReg, out: &mut Vec<Inst>) -> Option<VReg> {
    (f.cls(v) == Cls::V256).then(|| {
        let hi = f.vreg(Cls::V128);
        out.push(Inst::VX(VX::Half(true), hi, v, v));
        hi
    })
}

/// Lane `k` of `v` as `extract_lane` reads it: from `upper` (`upper_half`) above the first `half`.
fn extract_any_lane(f: &mut Func, width: VW, r: VReg, (v, upper): (VReg, Option<VReg>), k: u8, signed: Option<bool>, out: &mut Vec<Inst>) {
    let half = (128 / width.bits()) as u8;
    match upper {
        Some(hi) if k >= half => extract_lane(f, width, r, hi, k - half, signed, out),
        _ => extract_lane(f, width, r, v, k, signed, out),
    }
}

/// `cls`: V128, or V256 for a 32-byte run (x64 AVX2), whose lanes above the first 16 bytes the
/// upper half holds. The store follows any other tree's at `at` (a run's halves).
fn emit_field_tree(nodes: &[(Lanes, FieldNode)], extensions: &[Option<bool>], width: VW, cls: Cls, f: &mut Func, edits: &mut [Option<Vec<Inst>>], at: usize, base: VReg, off: i32) -> VReg {
    let mut tail = Vec::new();
    let mut values = Vec::new();
    for (regs, node) in nodes {
        if let FieldNode::Previous(v) = node {
            values.push(*v);
            continue;
        }
        let v = f.vreg(cls);
        let half = regs.len() == 2 && width == VW::S;
        match *node {
            FieldNode::Load(lanes, b, o, m) => {
                let lanes = &lanes[..regs.len()];
                let first = *lanes.iter().min().unwrap();
                let mut read = Vec::new();
                if half {
                    let bits = f.vreg(Cls::I);
                    read.push(Inst::Load(Mem::Int(8, false), bits, b, o));
                    read.push(Inst::VX(VX::Splat(VW::D), v, bits, bits));
                } else { read.push(Inst::VLoad(v, b, o)); }
                let upper = upper_half(f, v, &mut read);
                // One read at the first load. Each lane's scalar keeps the place of its own load,
                // for any use outside the pack; DCE removes the extracts only the tree read.
                let signed = match m { Mem::Int(_, signed) => Some(signed), _ => None };
                for (k, (&r, &p)) in regs.iter().zip(lanes).enumerate() {
                    let mut lane = if p == first { std::mem::take(&mut read) } else { Vec::new() };
                    extract_any_lane(f, width, r, (v, upper), k as u8, signed, &mut lane);
                    edits[p as usize] = Some(lane);
                }
            }
            FieldNode::Op(op, args) => tail.push(op.emit(width, v, args.map(|i| values[i]))),
            FieldNode::Imm(k) => tail.push(Inst::VConst(v, k)),
            FieldNode::Input => {
                if regs.iter().all(|r| *r == regs[0]) {
                    pack_scalars(f, v, &regs[..1], width == VW::D, &mut tail);
                } else if cls == Cls::V256 {
                    // lane inserts reach 128 bits: the two halves, joined
                    let n = regs.len() / 2;
                    let [lo, hi] = [f.vreg(Cls::V128), f.vreg(Cls::V128)];
                    pack_scalars(f, lo, &regs[..n], width == VW::D, &mut tail);
                    pack_scalars(f, hi, &regs[n..], width == VW::D, &mut tail);
                    tail.push(Inst::VX(VX::Join, v, lo, hi));
                } else {
                    pack_scalars(f, v, regs, width == VW::D, &mut tail);
                    // Repeat the active lanes, including for divides and comparisons.
                    if half { tail.push(Inst::VX(VX::ShufS(0x44), v, v, v)); }
                }
            }
            FieldNode::Previous(_) => unreachable!(),
        }
        values.push(v);
    }
    let (roots, _) = nodes.last().unwrap();
    let v = *values.last().unwrap();
    // Restore scalar values for any use after the pack.
    let upper = upper_half(f, v, &mut tail);
    for (k, (&r, &signed)) in roots.iter().zip(extensions).enumerate() {
        extract_any_lane(f, width, r, (v, upper), k as u8, signed, &mut tail);
    }
    if roots.len() == 2 && width == VW::S {
        let bits = f.vreg(Cls::I);
        tail.push(Inst::VX(VX::Extract(VW::D, 0), bits, v, v));
        tail.push(Inst::Store(Mem::Int(8, false), base, off, bits));
    } else { tail.push(Inst::VStore(base, off, v)); }
    edits[at].get_or_insert_with(Vec::new).extend(tail);
    v
}

/// Pack runs of adjacent f64, f32 and 32-bit integer field stores with the expressions they
/// store (RELAX_OPT=-f32slp: f64 only), up to 32 bytes at once.
fn pack_field_stores(options: &relax_session::Options, f: &mut Func) -> bool {
    let fma = crate::opt::hardware_fma(options);
    let narrow = !relax_backend::stats::opt_off(options, "-f32slp");
    let mut changed = false;
    let mut previous: RegMap<(VReg, usize, usize)> = RegMap::new();
    let mut defs: RegMap<usize> = RegMap::new();
    for bi in 0..f.blocks.len() {
        let block = f.blocks.at(bi);
        if !block.insts.iter().any(|i| matches!(i, Inst::FBin(..) | Inst::Sel(..) | Inst::FUnary(..) | Inst::FMulAdd(..) | Inst::IBin(..) | Inst::IBinI(..))) ||
            block.insts.iter().filter(|i| matches!(i, Inst::Store(Mem::F32 | Mem::F64 | Mem::Int(4, _), ..))).take(2).count() < 2 { continue; }
        let at_head = head_pos(f, bi);
        let (old, old_pos) = copied(f, bi);
        // what goes in the place of each instruction (empty before the first pack)
        let mut edits: Vec<Option<Vec<Inst>>> = Vec::new();
        // a run of two or more field stores was found
        let mut seeded = false;
        previous.clear();
        defs.clear();
        let mut at = 0;
        while at < old.len() {
            let run = match old[at] {
                Inst::Store(m @ (Mem::F32 | Mem::F64 | Mem::Int(4, _)), base, off, r) if m == Mem::F64 || narrow => Some((m, base, off, r)),
                _ => None,
            };
            if let Some((m, base, off, r)) = run {
                let width = if m == Mem::F64 { VW::D } else { VW::S };
                let bytes = (width.bits() / 8) as i64;
                let int = matches!(m, Mem::Int(..));
                let (mut stores, mut regs) = ([at; 8], [r; 8]);
                let mut n = 1;
                let mut end = at + 1;
                // Store forwarding can place a copy of the value between fields.
                // Only cross copies that leave the base and every field value intact.
                let mut copies = lease::<VReg>();
                while end < old.len() && n < 32 / bytes as usize {
                    match old[end] {
                        Inst::Mov(d, _) if d != base && !regs[..n].contains(&d) => copies.push(d),
                        Inst::Store(kind, b, o, s) if (m == kind || int && matches!(kind, Mem::Int(4, _))) && b == base && !copies.contains(&s) &&
                            i64::from(o) == i64::from(off) + n as i64 * bytes => {
                            stores[n] = end;
                            regs[n] = s;
                            n += 1;
                        }
                        _ => break,
                    }
                    end += 1;
                }
                // 3 lanes (5 to 7): the 2 (4) that fill a vector
                let n = match n { 3 => 2, 5..=7 => 4, n => n };
                seeded |= n >= 2;
                let last = stores[n - 1];
                // A 32-byte run is one 256-bit vector where the back end has the 256-bit form of
                // every operation (`wide_loops`, `ymm_ops`), else its two 16-byte halves. Each
                // vector's store takes the first store's place, after every load the run's
                // trees read (the run between holds only stores and copies of other values).
                // Integer lanes: full vectors.
                // (the whole run, then its halves)
                let all = [(0, n), (0, n / 2), (n / 2, n / 2)];
                let mut parts = if n as i64 * bytes == 32 && !wide_loops(options) { 1..3 } else { 0..1 };
                // Different nodes may share a scalar load but must not replace the same memory
                // instruction twice with overlapping packed reads.
                let mut reads = lease::<usize>();
                while let Some(k) = parts.next() {
                    let (start, len) = all[k];
                    let lanes = &regs[start..start + len];
                    let cls = if len as i64 * bytes == 32 { Cls::V256 } else { Cls::V128 };
                    if len < 2 || int && (len as i64) * bytes < 16 { continue; }
                    let mut tree = FieldTree { insts: &old, classes: &f.vregs, defs: &defs, previous: &previous,
                        nodes: lease(), indices: lease(), width, fma };
                    let before = reads.len();
                    if !(tree.collect(Lanes::new(lanes), at).is_some() && tree.profitable() && (cls == Cls::V128 || tree.ymm_ops()) &&
                        tree.nodes.iter().all(|(roots, node)| match node {
                            FieldNode::Load(positions, ..) => positions[..roots.len()].iter().all(|&j| {
                                let fresh = !reads.contains(&(j as usize));
                                reads.push(j as usize);
                                fresh
                            }),
                            _ => true,
                        })) {
                        reads.truncate(before);
                        if cls == Cls::V256 { parts = 1..3; }
                        continue;
                    }
                    edits.resize(old.len(), None);
                    // the upper half alone keeps the first store
                    if start > 0 { edits[at].get_or_insert_with(|| vec![old[at]]); }
                    let extensions = tree.root_extensions();
                    let nodes = tree.nodes;
                    let v = emit_field_tree(&nodes, &extensions, width, cls, f, &mut edits, at, base, off + (start as i64 * bytes) as i32);
                    for (lane, &s) in lanes.iter().enumerate() { previous.insert(s, (v, lane, len)); }
                    for &i in &stores[start.max(1)..start + len] { edits[i] = Some(Vec::new()); }
                }
                for i in &old[at + 1..=last] {
                    if let Inst::Mov(d, s) = *i {
                        previous.remove(d);
                        if let Some(&v) = previous.get(s) { previous.insert(d, v); }
                    }
                }
                defs.clear();
                at = last + 1;
                continue;
            }
            let inst = &old[at];
            if !relax_backend::passes::is_pure(inst) {
                defs.clear();
                previous.clear();
            }
            for_defs(&f.ops, inst, |v| {
                previous.remove(v);
                if defs.insert(v, at).is_some() { defs.insert(v, usize::MAX); }
            });
            if let Inst::Mov(d, s) = *inst {
                if let Some(&v) = previous.get(s) { previous.insert(d, v); }
            }
            at += 1;
        }
        if edits.is_empty() {
            f.blocks.at_mut(bi).refresh_op_mask();
            if seeded { note_slp(f, bi, at_head, Some("no-field-tree")); }
            continue;
        }
        changed = true;
        let (mut insts, mut pos) = (lease::<Inst>(), lease::<u64>());
        for ((&inst, &p), edit) in old.iter().zip(&old_pos).zip(&edits) {
            match edit {
                Some(replacement) => insts.extend_from_slice(replacement),
                None => insts.push(inst),
            }
            pos.resize(insts.len(), p);
        }
        f.blocks.at_mut(bi).replace(&insts, &pos);
        note_slp(f, bi, at_head, None);
    }
    if changed {
        relax_backend::passes::live_dce(f);
        relax_backend::passes::dce(f);
    }
    changed
}

/// Record the failed check without changing the planner's result.
macro_rules! refuse {
    ($reason:expr) => {{
        relax_backend::remark::loop_refuse($reason);
        return None;
    }};
}

/// Static names for unsupported memory element kinds (signed bytes need extension).
fn element_reason(m: Mem) -> &'static str {
    match m {
        Mem::F64 => "elem-f64",
        Mem::Int(8, _) => "elem-i64",
        Mem::Int(2, _) => "elem-i16",
        Mem::Int(1, true) => "elem-i8",
        Mem::Int(_, _) => "elem-int-width",
        Mem::F32 => "elem-f32",
    }
}

fn float_op_reason(op: FOp) -> &'static str {
    match op {
        FOp::Add => "op-fadd",
        FOp::Sub => "op-fsub",
        FOp::Mul => "op-fmul",
        FOp::Div => "op-fdiv",
        FOp::Min => "op-fminnum",
        FOp::Max => "op-fmaxnum",
        FOp::MinLt => "op-fminlt",
        FOp::MaxGt => "op-fmaxgt",
    }
}

fn float_unary_reason(op: FUn) -> &'static str {
    match op {
        FUn::Neg => "op-fneg",
        FUn::Abs => "op-fabs",
        FUn::Sqrt => "op-fsqrt",
        FUn::Floor => "op-ffloor",
        FUn::Ceil => "op-fceil",
        FUn::Trunc => "op-ftrunc",
        FUn::RoundEven => "op-fround-even",
        FUn::RoundAway => "op-fround-away",
    }
}

/// Only called after the symbolic reader has rejected an instruction; it accepts nothing new.
fn instruction_reason(i: &Inst, stored: bool) -> &'static str {
    match i {
        Inst::Load(..) if stored => "load-after-store",
        Inst::Store(..) if stored => "second-store",
        _ if stored => "store-not-last",
        Inst::FBin(op, ..) => float_op_reason(*op),
        Inst::FUnary(op, ..) => float_unary_reason(*op),
        Inst::IBin(op, ..) | Inst::IBinI(op, ..) => match op {
            IOp::Add => "op-iadd",
            IOp::Sub => "op-isub",
            IOp::Mul => "op-imul",
            IOp::And => "op-iand",
            IOp::Or => "op-ior",
            IOp::Xor => "op-ixor",
            IOp::Shl => "op-ishl",
            IOp::Shr => "op-ishr",
            IOp::Div => "op-idiv",
            IOp::Rem => "op-irem",
            IOp::MulHi => "op-imulhi",
            IOp::Rotl => "op-irotl",
            IOp::Bzhi => "op-ibzhi",
            IOp::Crc32B => "op-icrc32b",
            IOp::Crc32H => "op-icrc32h",
            IOp::Crc32W => "op-icrc32w",
            IOp::Crc32X => "op-icrc32x",
            IOp::Crc32CB => "op-icrc32cb",
            IOp::Crc32CH => "op-icrc32ch",
            IOp::Crc32CW => "op-icrc32cw",
            IOp::Crc32CX => "op-icrc32cx",
        },
        Inst::IBit(op, ..) => match op {
            BitOp::Popcnt => "op-popcnt",
            BitOp::Clz => "op-clz",
            BitOp::Ctz => "op-ctz",
            BitOp::Bswap => "op-bswap",
            BitOp::Rev => "op-bitrev",
        },
        Inst::Coverage { .. } => "op-coverage",
        Inst::StorageDead(..) => "op-storage-dead",
        Inst::Iconst(..) => "op-iconst",
        Inst::Fconst(..) => "op-fconst",
        Inst::Mov(..) => "op-mov",
        Inst::INeg(..) => "op-ineg",
        Inst::INot(..) => "op-inot",
        Inst::ICmp(..) => "op-icmp",
        Inst::ICmpI(..) => "op-icmp",
        Inst::FCmp(..) => "op-fcmp",
        Inst::Conv(..) => "op-conv",
        Inst::Load(..) => "op-load",
        Inst::Store(..) => "op-store",
        Inst::LoadX(..) => "op-load-indexed",
        Inst::StoreX(..) => "op-store-indexed",
        Inst::SlotAddr(..) => "op-slot-addr",
        Inst::Addr(..) => "op-addr",
        Inst::FnAddr(..) => "op-fn-addr",
        any_call!() => "op-call",
        Inst::Copy(..) => "op-copy",
        Inst::Sel(..) => "op-select",
        Inst::SelCmp(..) => "op-select-cmp",
        Inst::FMulAdd(..) => "op-fmuladd",
        Inst::AtomicLoad(..) => "op-atomic-load",
        Inst::AtomicStore(..) => "op-atomic-store",
        Inst::AtomicRmw(..) => "op-atomic-rmw",
        Inst::AtomicCas(..) => "op-atomic-cas",
        Inst::Fence(..) => "op-fence",
        Inst::FpEnv(..) => "op-fp-env",
        Inst::Cpuid(..) => "op-cpuid",
        Inst::Xgetbv(..) => "op-xgetbv",
        Inst::TlsAddr(..) => "op-tls-addr",
        Inst::TlsStatic(..) => "op-tls-static",
        Inst::VSel(..) => "op-vselect",
        Inst::VFma(..) => "op-vfma",
        Inst::VSplat(..) => "op-vsplat",
        Inst::VConst(..) => "op-vconst",
        Inst::VExtract(..) => "op-vextract",
        Inst::VInsert(..) => "op-vinsert",
        Inst::VLoad(..) => "op-vload",
        Inst::VStore(..) => "op-vstore",
        Inst::VLoadX(..) => "op-vload-indexed",
        Inst::VStoreX(..) => "op-vstore-indexed",
        Inst::VAny(..) => "op-vany",
        Inst::VGather(..) => "op-vgather",
        Inst::VMaskLoad(..) => "op-vmask-load",
        Inst::VMaskStore(..) => "op-vmask-store",
        Inst::VTbl(..) => "op-vtbl",
        Inst::VShuffle(..) => "op-vshuffle",
        Inst::VX(..) => "op-vx",
        Inst::VX3(..) => "op-vx3",
    }
}

/// What a value of a stream loop is, per vreg, while the body is read symbolically.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Sv {
    /// not a stream-loop value
    No,
    /// `root + off`: the entry value of a loop input plus a constant (pointers and counters)
    Addr(VReg, i64),
    /// Integer or single-precision constant bits. The element width selects the low lanes.
    K(u64),
    Double(u64),
    /// The active counter plus an invariant row index, before byte scaling.
    Row(VReg, VReg, i64),
    RowScaled(VReg, VReg, i64, u8),
    /// `(root + off) << shift`: a counter scaled to bytes
    Scaled(VReg, i64, u8),
    /// the address `base + ((counter + off) << shift)` of an indexed stream: (base, counter, off bytes, shift)
    Ptr(VReg, VReg, i64, u8),
    /// the vector value computed by operation `k` of the widened body
    Lane(usize),
}

/// The element type of a stream loop: what its loads and stores move and its operations compute.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Lane {
    /// u8, wrapping integer operations
    Byte,
    /// f32
    F32,
    /// 32-bit integers (wrapping operations)
    I32,
    F64,
    I64,
}

impl Lane {
    fn of(m: Mem) -> Option<Self> {
        Some(match m {
            Mem::Int(1, false) => Lane::Byte, Mem::Int(4, _) => Lane::I32, Mem::F32 => Lane::F32,
            Mem::Int(8, _) => Lane::I64, Mem::F64 => Lane::F64, _ => return None,
        })
    }

    fn bytes(self) -> i64 {
        match self { Lane::Byte => 1, Lane::I32 | Lane::F32 => 4, Lane::I64 | Lane::F64 => 8 }
    }
}

/// Where a stream loop's memory access goes: the current element of a pointer that walks one element
/// per iteration (`iv` None), or an element of the array at `root` indexed by the counter `iv`;
/// `disp` bytes further on.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Stream {
    root: VReg,
    iv: Option<VReg>,
    sh: u8,
    disp: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reduction { Add, Sub, Min, Max, Integer(IOp, IntTy) }

impl Reduction {
    fn vector(self, width: VW, arm: bool) -> VX {
        match self {
            Self::Add => VX::FAdd(width, NanBits::Host),
            Self::Sub => VX::FSub(width, NanBits::Host),
            Self::Min if arm => VX::FMinNum(width),
            Self::Max if arm => VX::FMaxNum(width),
            Self::Min => VX::FMinLt(width),
            Self::Max => VX::FMaxGt(width),
            Self::Integer(IOp::Add, _) => VX::Add(width),
            Self::Integer(IOp::Sub, _) => VX::Sub(width),
            Self::Integer(IOp::Xor, _) => VX::Xor,
            Self::Integer(IOp::Or, _) => VX::Or,
            Self::Integer(IOp::And, _) => VX::And,
            Self::Integer(..) => unreachable!(),
        }
    }

    fn horizontal(self) -> FOp {
        match self { Self::Add | Self::Sub => FOp::Add, Self::Min => FOp::MinLt, Self::Max => FOp::MaxGt, Self::Integer(..) => unreachable!() }
    }

    fn identity_bits(self) -> u32 {
        if matches!(self, Self::Integer(IOp::And, _)) { u32::MAX } else { 0 }
    }

    fn combine(self) -> Self {
        match self {
            Self::Sub => Self::Add,
            Self::Integer(IOp::Sub, ty) => Self::Integer(IOp::Add, ty),
            other => other,
        }
    }

    fn scalar_combine(self, double: bool, dst: VReg, a: VReg, b: VReg) -> Inst {
        match self.combine() {
            Self::Integer(op, ty) => Inst::IBin(op, ty, dst, a, b),
            op => Inst::FBin(op.horizontal(), double, dst, a, b),
        }
    }

    fn extremum(self) -> bool { matches!(self, Self::Min | Self::Max) }
}

/// One operation of a widened body.
#[derive(Clone, Copy)]
pub(crate) enum WOp {
    /// a vector load of a stream
    Load(Stream),
    SumInput,
    SumUpdate(usize, usize), // accumulator, expression
    Fma(bool, bool, usize, usize, usize),
    SumFma(usize, bool, usize, usize),
    Bin(VX, usize, usize),
    Int(VX, usize, usize),
    Un(VX, usize),
    /// a loop-invariant scalar (the root vreg) in every lane
    Splat(VReg),
    /// a 32-bit constant in every lane
    Const(u32),
    Double(u64),
    /// Per-lane conversion of the integer counter, including its scalar offset.
    Index(VReg, i64, IntTy),
    /// lanes of the mask (first) picking the second's lane, else the third's
    Sel(usize, usize, usize),
    /// the lanes of a computed vector read as another kind (a float's bits)
    Same(usize, Wt),
}

/// The constant `c` in every lane of an integer or f32 loop.
fn lane_const(kind: Lane, c: u64) -> WOp {
    match kind {
        Lane::Byte => WOp::Const(u32::from(c as u8) * 0x0101_0101),
        Lane::I64 => WOp::Double(c),
        _ => WOp::Const(c as u32),
    }
}

/// What the lanes of a widened value hold.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Wt {
    /// floats
    F,
    /// 32-bit integers (also a float's bits)
    I,
    /// compare results: all ones (true) or zero per lane
    M,
    /// a constant, as either number kind
    Any,
}

/// The lane kind of widened value `k` of a loop of `kind` elements.
fn wtype(wops: &[WOp], vregs: &[VRegInfo], kind: Lane, k: usize) -> Wt {
    match wops[k] {
        WOp::Index(..) | WOp::Fma(..) | WOp::SumFma(..) | WOp::Double(_) | WOp::SumInput | WOp::SumUpdate(..) => Wt::F,
        WOp::Load(_) => if matches!(kind, Lane::F32 | Lane::F64) { Wt::F } else { Wt::I },
        WOp::Bin(VX::FCmp(..), ..) => Wt::M,
        WOp::Bin(..) => Wt::F,
        WOp::Int(VX::ICmp(..), ..) => Wt::M,
        WOp::Int(VX::And | VX::Or | VX::Xor, a, b) => match wtype(wops, vregs, kind, a) {
            Wt::Any => wtype(wops, vregs, kind, b),
            t => t,
        },
        WOp::Int(..) => Wt::I,
        WOp::Un(VX::FNeg(_) | VX::FAbs(_) | VX::FSqrt(..), _) => Wt::F,
        WOp::Un(..) => Wt::I,
        WOp::Splat(r) => if matches!(vregs[r.0 as usize].cls(), Cls::F32 | Cls::F64) { Wt::F } else { Wt::I },
        WOp::Const(_) => Wt::Any,
        WOp::Sel(_, a, b) => match wtype(wops, vregs, kind, a) {
            Wt::Any => wtype(wops, vregs, kind, b),
            t => t,
        },
        WOp::Same(_, t) => t,
    }
}

/// Widen straight-line element maps over pointer/count/index streams: a loop whose iteration loads
/// elements (u8, f32 or 32-bit integers) at the current position of one or more streams (a pointer
/// stepping one element per iteration, or `base[i + c]` of a counter `i` stepping by one),
/// computes on them with lane-wise operations and loop-invariant scalars, and stores one result
/// element at the current position of a stream. Streams advance by one element per iteration; the
/// loop's exits are guards on a down-counting length (`n != 0`), a pointer or counter reaching an end
/// (`p == end`), a counter below a bound (`i < n`) or a pointer being null (an iterator's niche test).
/// The scalar loop remains the fallback and, unless the run fills whole vectors, the tail,
/// including its exact short-circuit exhaustion behavior (with AVX-512, fewer elements
/// than a vector's take one masked vector iteration instead). A vector iteration (one
/// 16-byte vector per stream; with AVX2 two side by side, which pair256 makes one 256-bit
/// vector, then one more when a vector's elements are left) is admitted only when every scalar
/// guard succeeds for all of its elements (the back edge's own test of its last element
/// excepted: made after the vector loop, on into the scalar loop or out of the loop); runtime
/// distance checks exclude dependencies within an iteration (equal pointers are OK), but for a
/// stack slot whose address goes nowhere else, which no other pointer reaches. A float loop's
/// lanes also compare, blend, and read a float's bits; a body that branches only to pick values
/// is widened as a copy with those branches folded into selects.
pub(crate) fn vectorize_stream_maps_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let maps = !relax_backend::passes::forward_only(f) && stream_maps(options, f, None, a);
    let packed = pack_expressions(options, f);
    a.apply(if maps { PassMut::Cfg } else if packed { PassMut::InstsOnly } else { PassMut::Unchanged });
    let changed = maps || packed;
    if changed { f.used_features |= IrFeature::SlpVectorize.bit(); }
    changed
}

#[cfg(test)]
fn vectorize_stream_maps(options: &relax_session::Options, f: &mut Func) -> bool {
    vectorize_stream_maps_with_analysis(options, f, &mut FuncAnalysis::new())
}

// Track the guaranteed bytes remaining in a frame object, including through
// masked indexing. A missing definition, wrap or unknown bound gives no room.
fn wasm_stack_room(f: &Func) -> Lease<u32> {
    let mut room = filled(f.vregs.len(), 0u32);
    let mut bound = filled(f.vregs.len(), u32::MAX);
    let mut defs = filled(f.vregs.len(), 0u32);
    for p in &f.params { defs[p.vreg.0 as usize] += 1; }
    for i in f.blocks.iter().flat_map(|b| b.insts) { for_defs(&f.ops, i, |d| defs[d.0 as usize] += 1); }
    for inst in f.blocks.iter().flat_map(|b| b.insts) {
        let (d, bytes) = match *inst {
            Inst::SlotAddr(d, s) => (d, f.slots[s as usize].size),
            Inst::IBinI(IOp::And, U32, d, _, k) => {
                if defs[d.0 as usize] == 1 { bound[d.0 as usize] = k as u32; }
                continue;
            }
            Inst::IBinI(IOp::Shl, U32, d, v, k) if (0..32).contains(&k) => {
                if defs[d.0 as usize] == 1 {
                    bound[d.0 as usize] = u32::try_from(u64::from(bound[v.0 as usize]) << k).unwrap_or(u32::MAX);
                }
                continue;
            }
            Inst::IBin(IOp::Add, U32, d, x, y) => (d, room[x.0 as usize].saturating_sub(bound[y.0 as usize])),
            Inst::Mov(d, x) => (d, room[x.0 as usize]),
            _ => continue,
        };
        if defs[d.0 as usize] == 1 { room[d.0 as usize] = bytes; }
    }
    room
}

/// Pack adjacent results without changing floating point association. Three
/// lanes are enough when every load has room for a full vector and the
/// fourth result is unobserved. Ordinary live-out and alias checks still apply.
pub fn wasm_triples(options: &relax_session::Options, f: &mut Func) -> bool {
    if f.slots.is_empty() || options.no_vectorize || !options.target.starts_with("wasm32-") { return false; }
    let changed = pack_quad_trees(options, f);
    if changed { f.used_features |= IrFeature::SlpVectorize.bit(); }
    changed
}

/// Counted wasm32 maps keep their original scalar loop for overlap, wrap,
/// short inputs, and the final incomplete vector.
pub fn wasm_maps(options: &relax_session::Options, f: &mut Func) -> bool {
    if options.no_vectorize || !options.target.starts_with("wasm32-") { return false; }
    let changed = stream_maps(options, f, None, &mut FuncAnalysis::new());
    if changed { f.used_features |= IrFeature::SlpVectorize.bit(); }
    changed
}

fn pack_expressions(options: &relax_session::Options, f: &mut Func) -> bool {
    let mut changed = false;
    if options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-") {
        changed |= pack_field_stores(options, f);
        if !relax_backend::stats::opt_off(options, "-f64slp") {
            changed |= pack_double_trees(options, f);
        }
        if !relax_backend::stats::opt_off(options, "-f32slp") {
            changed |= pack_quad_trees(options, f);
        }
    }
    changed
}

/// makepad inspect remarks (`slp`): an SLP packer packed block `bi` (whose head was at `at`), or
/// why not. A refusal is noted only for a block that defines no vector, so another packer's or
/// an earlier round's packing of it stands.
fn note_slp(f: &Func, bi: usize, at: u64, refusal: Option<&'static str>) {
    if !relax_backend::remark::on() || refusal.is_some() && defines_vector(f, bi) {
        return;
    }
    relax_backend::remark::loop_try("slp", at);
    match refusal {
        Some(why) => relax_backend::remark::loop_refuse(why),
        None => relax_backend::remark::loop_done(),
    }
}

fn defines_vector(f: &Func, bi: usize) -> bool {
    f.blocks.insts(bi).iter().any(|i| {
        let mut v = false;
        for_defs(&f.ops, i, |d| v |= f.cls(d).is_vec());
        v
    })
}

/// Price the actual packs, extracts and broadcasts after dead scalars go
/// away. Keep all edits (including register and feature metadata) together.
pub(crate) fn compact_expressions(options: &relax_session::Options, f: &mut Func, vectorize: bool) -> bool {
    let fast = crate::opt::simd_fast(f);
    if !(fast || vectorize) || !f.blocks.iter().any(|b| b.insts.iter().any(|i|
        matches!(i, Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..)) || matches!(i, Inst::SelCmp(_, c, ..) if matches!(f.ops.cmp(*c), Cmp::F(..))))) {
        return false;
    }
    let mut g = f.clone();
    let mut changed = false;
    if fast {
        changed |= crate::opt::fast_float_folds(&mut g);
        changed |= crate::opt::fast_minmax_selects(&mut g);
    }
    if vectorize && pack_expressions(options, &mut g) {
        g.used_features |= IrFeature::SlpVectorize.bit();
        changed = true;
    }
    if fast { changed |= crate::opt::contract_fast_products(options, &mut g); }
    if !changed { return false; }
    relax_backend::passes::dce(&mut g);
    if crate::opt::inst_count(&g) >= crate::opt::inst_count(f) {
        // the packed copy is dropped: blocks only it vectorised stay scalar
        if relax_backend::remark::on() && g.blocks.len() == f.blocks.len() {
            for bi in (0..f.blocks.len()).filter(|&bi| defines_vector(&g, bi)) {
                note_slp(f, bi, head_pos(f, bi), Some("not-smaller"));
            }
        }
        return false;
    }
    *f = g;
    true
}

/// The stream-map vectoriser over every loop of `f`, or (`only`) over the loop at that head alone:
/// a copy whose value branches were folded, tried without a remark of its own (its checks and
/// verdict go to the remark of the loop it came from).
fn stream_maps(options: &relax_session::Options, f: &mut Func, only: Option<u32>, a: &mut FuncAnalysis) -> bool {
    let fast_sums = crate::opt::simd_fast(f) && (options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-"));
    let native = options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-");
    if !fast_sums && !f.blocks.iter().any(|b| b.insts.iter().any(|i|
        matches!(i, Inst::Store(Mem::Int(1, false) | Mem::Int(4, _) | Mem::F32 | Mem::F64, ..))
        || native && matches!(i, Inst::Load(Mem::Int(4 | 8, _), ..))
        || int_reductions(options) && matches!(i, Inst::Load(Mem::Int(1, false), ..)))) {
        return false;
    }
    let (reach, preds, loops) = a.loops_cfg(f);
    if loops.is_empty() { return false; }
    let mut changed = false;
    let mut transformed = filled(f.blocks.len(), false);
    let mut reads = None;
    for &(head, ref members) in loops {
        if only.is_some_and(|h| h != head) { continue; }
        if members.iter().zip(&transformed).any(|(a, b)| *a && *b) { continue; }
        // makepad inspect remarks: the last check passed (stages 1..4) or vectorised
        if only.is_none() {
            relax_backend::remark::loop_try("stream-map", head_pos(f, head as usize));
            changed |= int_reductions(options) && hoist_entry_loads(f, head, members);
        }
        let mut nonlinear = false;
        let Some(mut p) = plan(options, f, fast_sums, head, members, preds, &mut nonlinear) else {
            // a body that branches only to pick values (`if c { a } else { b }` of arithmetic):
            // every lane computes both arms anyway, so fold the member blocks in place and
            // restore them if the folded loop cannot be widened
            if nonlinear && only.is_none() && value_branch_loop(f, head, members, fast_sums) {
                let nv = f.vregs.len();
                let nb = f.blocks.len();
                let saved: Vec<_> = members.iter().enumerate().filter(|(_, m)| **m).map(|(b, _)| (b, f.blocks.at(b).to_buf())).collect();
                if fold_value_branches(f, head, members) && stream_maps(options, f, Some(head), &mut FuncAnalysis::new()) {
                    transformed.resize(f.blocks.len(), false);
                    for (done, member) in transformed.iter_mut().zip(members) { *done |= *member; }
                    reads = None;
                    changed = true;
                } else {
                    // Folding only appends vregs and edits member blocks; a failed recursive
                    // attempt emits nothing and changes no other Func fields (including halves).
                    f.vregs.truncate(nv);
                    f.blocks.truncate(nb);
                    for (b, block) in saved { f.blocks.at_mut(b).restore(&block); }
                }
            }
            // plan (including a folded retry) recorded the failed check with loop_refuse.
            continue;
        };
        let mut shape = cost(options, &p);
        let Some(checks) = legal(f, &mut p, shape.span, reach, preds, &mut reads) else {
            // legal recorded its failed check with loop_refuse.
            continue;
        };
        // (a run without a scalar rest is known to be whole 128-bit vectors only)
        if shape.compact && matches!(checks, Epilogue::Exit(_)) { shape = Shape { vec_cls: Cls::V128, lanes: 16 / p.sz, ..shape }; }
        match fixed_run(options, f, &p, &checks).filter(|_| int_reductions(options)) {
            Some(run) => emit_fixed_run(f, &p, run, loops),
            None => emit(options, f, p, checks, shape),
        }
        for (done, member) in transformed.iter_mut().zip(members) { *done |= *member; }
        reads = None;
        changed = true;
    }
    changed
}

/// The symbolic body and recurrences of one candidate, shared by all four phases.
struct Plan<'a> {
    head: u32,
    nv: usize,
    chain: Lease<u32>,
    members: &'a [bool],
    roots: Lease<VReg>,
    slots: Lease<(VReg, u32)>,
    defined: Lease<bool>,
    inputs: Lease<bool>,
    definitions: Lease<u32>,
    sv: Lease<Sv>,
    kind: Lane,
    loads: Lease<(Stream, usize)>,
    store: Option<(Stream, usize)>,
    sums: Lease<(VReg, Reduction)>,
    ordered_bounds: Lease<(VReg, VReg)>,
    /// invariants compared as this type, which their registers have to hold
    narrowed: Lease<(VReg, IntTy)>,
    invariant_guards: Lease<(VReg, bool)>,
    indexed_nonnull: Lease<Stream>,
    row: Option<VReg>,
    wops: Lease<WOp>,
    zero_guards: Lease<(VReg, i64)>,
    end_guards: Lease<(VReg, i64, VReg, i64)>,
    lt_guards: Lease<(VReg, i64, Bound, bool)>,
    before_last: (usize, usize, usize),
    last: u32,
    sz: i64,
    counts: Lease<VReg>,
    walkers: Lease<VReg>,
    ivs: Lease<VReg>,
}

/// The tail permitted by the static dependence and live-out checks.
enum Epilogue {
    Scalar,
    TestLatch,
    Exit(u32),
}

/// Vector width, elements per vector and element-to-byte shift for emission.
struct Shape {
    chunks: usize,
    use_cursors: bool,
    span: i64,
    lanes: i64,
    shift: i64,
    /// V128, V256 (x64 AVX2: `wide_loops`) or V512 (x64 AVX-512: `wide_512_loops`): 16, 32 or 64
    /// bytes a vector
    vec_cls: Cls,
    /// one loop of one vector an iteration, then the scalar loop: folds of compares, flags and
    /// bytes, which run over a few elements in many inlined copies
    compact: bool,
}

/// x64 with AVX2: the vectorisers make 256-bit vectors themselves (RELAX_OPT=-v256: 128-bit
/// halves, which the back end's pair256 may still fuse).
fn wide_loops(options: &relax_session::Options) -> bool {
    options.target.starts_with("x86_64-") && options.cpu.avx2 && !options.no_codegen && !relax_backend::stats::opt_off(options, "-v256")
}

/// x64 with AVX-512: the 256-bit loops' main loop on 512-bit vectors (RELAX_OPT=-v512 or
/// RELAX_NO_AVX512: the 256-bit loops).
fn wide_512_loops(options: &relax_session::Options) -> bool {
    options.target.starts_with("x86_64-") && options.cpu.avx512 && !options.no_avx512 && !options.no_codegen && !relax_backend::stats::opt_off(options, "-v512")
}

/// Whether the x64 back end has a 512-bit form of every operation of a body with 256-bit ones
/// (`wide_body`; `Gen::z`, `pair256::op512`): byte lanes with AVX512BW only.
fn wide_512_body(options: &relax_session::Options, p: &Plan<'_>) -> bool {
    let has = |op: VX| relax_backend::pair256::op512(&options.cpu, op);
    let width = if p.sz == 8 { VW::D } else { VW::S };
    // (the partials fold with each sum's combining op)
    (p.sz != 1 || options.cpu.avx512bw) && p.sums.iter().all(|s| has(s.1.combine().vector(width, false))) && p.wops.iter().all(|w| match *w {
        WOp::Bin(op, ..) | WOp::Int(op, ..) | WOp::Un(op, _) => has(op),
        WOp::SumUpdate(id, _) => has(p.sums[id].1.vector(width, false)),
        WOp::Fma(..) | WOp::SumFma(..) | WOp::Load(_) | WOp::SumInput | WOp::Splat(_) | WOp::Const(_) | WOp::Double(_) | WOp::Sel(..) | WOp::Same(..) => true,
        WOp::Index(..) => false,
    })
}

/// Whether the x64 back end has a 256-bit form of every operation of a widened body (`Gen::y`).
fn wide_body(options: &relax_session::Options, p: &Plan<'_>) -> bool {
    let has = |op: VX| relax_backend::pair256::op256(op) || relax_backend::pair256::op256_ints(op);
    let width = if p.sz == 8 { VW::D } else { VW::S };
    p.wops.iter().all(|w| match *w {
        WOp::Bin(op, ..) | WOp::Int(op, ..) | WOp::Un(op, _) => has(op),
        WOp::SumUpdate(id, _) => has(p.sums[id].1.vector(width, false)),
        WOp::Fma(..) | WOp::SumFma(..) => options.cpu.fma,
        // per-lane index vectors are built lane by lane in 128 bits
        WOp::Index(..) => false,
        WOp::Load(_) | WOp::SumInput | WOp::Splat(_) | WOp::Const(_) | WOp::Double(_) | WOp::Sel(..) | WOp::Same(..) => true,
    })
}

/// The registers each block reads before it defines them.
struct Reads {
    regs: Lease<VReg>,
    /// where each block's end in `regs`
    ends: Lease<usize>,
}

impl Reads {
    fn of(&self, block: usize) -> &[VReg] {
        let from = if block == 0 { 0 } else { self.ends[block - 1] };
        &self.regs[from..self.ends[block]]
    }
}

/// Per block, the distinct registers read before that block defines them. Block stamps
/// reuse the definition and deduplication scratch across the function's instruction walk.
fn reads_before_defs(f: &Func) -> Reads {
    let nv = f.vregs.len();
    let mut defined_at = filled(nv, usize::MAX);
    let mut read_at = filled(nv, usize::MAX);
    let (mut before, mut ends) = (lease::<VReg>(), lease::<usize>());
    let mut uses = lease::<VReg>();
    for (bi, block) in f.blocks.iter().enumerate() {
        for i in block.insts {
            for_uses(&f.ops, i, |v| {
                let k = v.0 as usize;
                if k < nv && defined_at[k] != bi && read_at[k] != bi {
                    before.push(v);
                    read_at[k] = bi;
                }
            });
            for_defs(&f.ops, i, |v| if (v.0 as usize) < nv { defined_at[v.0 as usize] = bi });
        }
        uses.clear();
        relax_backend::regalloc::term_uses(&f.ops, &block.term, &mut uses);
        for &v in &uses {
            let k = v.0 as usize;
            if k < nv && defined_at[k] != bi && read_at[k] != bi {
                before.push(v);
                read_at[k] = bi;
            }
        }
        ends.push(before.len());
    }
    Reads { regs: before, ends }
}

/// Integer reductions over lanes with compares, narrower accumulators and chained updates, whole
/// runs of a known length without a loop, and the loads in front of them (RELAX_OPT=-vecred: off).
fn int_reductions(options: &relax_session::Options) -> bool {
    (options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-")) && !relax_backend::stats::opt_off(options, "-vecred")
}

/// The bits an unsigned integer of `it` keeps.
fn keep_bits(it: IntTy) -> u64 {
    u64::MAX >> (64 - it.bits)
}

/// Whether widened value `k` is a reduction's running value: the scalar the loop carries in, or
/// a sum over it (its lanes may hold more than the type's bits: the total is cut to the type).
fn accumulates(wops: &[WOp], defined: &[bool], k: usize) -> bool {
    match wops[k] {
        WOp::Splat(r) => defined[r.0 as usize],
        WOp::Int(VX::Add(_) | VX::Sub(_), a, b) => accumulates(wops, defined, a) || accumulates(wops, defined, b),
        _ => false,
    }
}

/// The updates of `v` that end in value `out`, last first: `((v op x) op y) op z` for one
/// associative `op`, each step read by the next alone. (operation, its operand beside the running
/// value), and the operation that reads `v`.
fn update_chain(wops: &[WOp], uses: &[u32], v: VReg, out: usize, op: VX) -> Option<(Lease<(usize, usize)>, usize)> {
    fn leads(wops: &[WOp], uses: &[u32], v: VReg, k: usize, op: VX) -> bool {
        uses[k] == 1 && match wops[k] {
            WOp::Splat(r) => r == v,
            WOp::Int(o, a, b) if o == op => leads(wops, uses, v, a, op) || leads(wops, uses, v, b, op),
            _ => false,
        }
    }
    let (mut at, mut steps) = (out, lease::<(usize, usize)>());
    loop {
        let WOp::Int(_, a, b) = wops[at] else { return Some((steps, at)) };
        let (next, x) = if leads(wops, uses, v, a, op) { (a, b) } else if leads(wops, uses, v, b, op) { (b, a) } else { return None };
        steps.push((at, x));
        at = next;
    }
}

/// Moves the loads a loop without effects makes from one place every time round, in the block
/// that every entry runs, in front of the loop (a constant's borrow: `x == Self::HOLE`).
/// LICM ran before the loop was rotated, when its head could still leave without them.
fn hoist_entry_loads(f: &mut Func, head: u32, members: &[bool]) -> bool {
    let inside = |b: usize| members.get(b).copied().unwrap_or(false);
    let defines = |b: BlockRef<'_>, v: VReg| { let mut n = 0; for i in b.insts { for_defs(&f.ops, i, |d| n += u32::from(d == v)); } n };
    let own = || f.blocks.iter().enumerate().filter(|b| inside(b.0)).map(|b| b.1);
    if head == 0 || own().any(|b| b.insts.iter().any(|i| !relax_backend::passes::is_pure(i))) { return false; }
    let fixed = collected(f.blocks.insts(head as usize).iter().map(|i| matches!(*i, Inst::Load(_, d, p, _)
        if !f.is_param(d) && own().all(|b| defines(b, p) == 0) && f.blocks.iter().map(|b| defines(b, d)).sum::<u32>() == 1)));
    if !fixed.contains(&true) { return false; }
    let mut b = f.blocks.at_mut(head as usize);
    let (mut insts, mut pos) = (Vec::new(), Vec::new());
    for ((&i, p), _) in b.insts().iter().zip(b.pos()).zip(&fixed).filter(|x| *x.1) {
        insts.push(i);
        pos.push(p);
    }
    b.retain(|k, _| !fixed[k]);
    let term_pos = b.term_pos();
    let front = f.blocks.len() as u32;
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        if !inside(bi) { b.term.map_succs(&mut f.ops, |s| if s == head { front } else { s }); }
    }
    f.blocks.push(BlockBuf { insts, pos, term: Term::Jump(head), term_pos, count: -1.0 });
    true
}

/// How the value of operation `k` is extended, in the ascending list `extended`.
fn extension(extended: &[(usize, bool)], k: usize) -> Option<bool> {
    extended.binary_search_by_key(&k, |e| e.0).ok().map(|i| extended[i].1)
}

/// Read a linear cycle symbolically and classify its streams, guards and recurrences.
/// `nonlinear` distinguishes the first rejection, which alone may try value-branch folding.
fn plan<'a>(options: &relax_session::Options, f: &Func, fast_sums: bool, head: u32, members: &'a [bool], preds: &PredGraph, nonlinear: &mut bool) -> Option<Plan<'a>> {
    // Only a linear cycle: guards exit the loop, and the sole back edge follows
    // the store. No interior entries or nested control flow can be bypassed.
    let Some(chain) = linear_cycle(f, head, members, preds) else {
        *nonlinear = true;
        refuse!("not-linear");
    };
    let nv = f.vregs.len();
    let mut defined = filled(nv, false);
    let mut inputs = filled(nv, false);
    let mut definitions = filled(nv, 0u32);
    for &b in &chain {
        for i in f.blocks.insts(b as usize) {
            for_uses(&f.ops, i, |v| { if !defined[v.0 as usize] { inputs[v.0 as usize] = true; } });
            for_defs(&f.ops, i, |v| { defined[v.0 as usize] = true; definitions[v.0 as usize] += 1; });
        }
    }
    if definitions.iter().any(|n| *n > 1) { refuse!("multiple-definitions"); }
    relax_backend::remark::loop_stage(1);
    // a slot's address the body makes (Alloc remat leaves it there) is invariant: a root
    // too, which the vector code makes for itself
    let slots = collected(chain.iter().flat_map(|&b| f.blocks.insts(b as usize)).filter_map(|i| match *i {
        Inst::SlotAddr(d, sl) if !inputs[d.0 as usize] => Some((d, sl)),
        _ => None,
    }));
    let roots = collected((0..nv).filter(|v| inputs[*v]).map(|v| VReg(v as u32)).chain(slots.iter().map(|s| s.0)));
    // Symbolically execute the body. Every address must be the current element of a
    // one-element-per-iteration recurrence; every length guard a -1 recurrence.
    let mut sv = filled(nv, Sv::No);
    for &v in &roots {
        sv[v.0 as usize] = Sv::Addr(v, 0);
    }
    // A pure grid fill first uses the counter as data, before any load could set
    // the lane width. Its destination supplies that type. Mixed widths still fail.
    let grid_kind = chain.iter().flat_map(|&b| f.blocks.insts(b as usize)).find_map(|i| match i {
        Inst::Store(m @ (Mem::F32 | Mem::F64), ..) => Lane::of(*m),
        _ => None,
    });
    let wasm32 = options.target.starts_with("wasm32-");
    let addr_ty = if wasm32 { U32 } else { U64_TY };
    let mut kind: Option<Lane> = None;
    let mut row = None;
    let mut row_addr = None;
    // zero tests (a counter reaching zero, a pointer being null): (root, offset from its entry value)
    let mut zero_guards = lease::<(VReg, i64)>();
    // equality tests of two inputs: (a, offset, b, offset)
    let mut end_guards = lease::<(VReg, i64, VReg, i64)>();
    // order tests `a + off < bound` that keep the loop going: (a, off, bound, signed)
    let mut lt_guards = lease::<(VReg, i64, Bound, bool)>();
    let mut ordered_bounds = lease::<(VReg, VReg)>();
    let mut invariant_guards = lease::<(VReg, bool)>();
    let mut indexed_nonnull = lease::<Stream>();
    let mut loads = lease::<(Stream, usize)>(); // (stream, op index)
    let mut widened = lease::<WOp>();
    let wops: &mut Vec<WOp> = &mut widened;
    let mut store: Option<(Stream, usize)> = None;
    // constants and invariants in u8 lanes, constants in 64-bit ones
    let consts = !relax_backend::stats::opt_off(options, "-vecconst");
    let reduce = consts && int_reductions(options);
    // of 32-bit lanes: how the scalar register extends the value (true: its sign), by operation
    let mut extended = lease::<(usize, bool)>();
    // invariants a compare reads whole, which the lanes hold cut to this type
    let mut narrowed = lease::<(VReg, IntTy)>();
    // the operand of a lane operation: a computed vector or a loop-invariant scalar
    macro_rules! operand {
        ($v:expr, $k:expr) => {{
            match sv[$v.0 as usize] {
                Sv::Lane(k) => k,
                Sv::Addr(r, 0) if roots.contains(&r) && (matches!(($k, f.cls(r)), (Lane::I32 | Lane::I64, Cls::I) | (Lane::F32, Cls::F32)) || $k == Lane::Byte && consts && f.cls(r) == Cls::I) => {
                    wops.push(WOp::Splat(r));
                    wops.len() - 1
                }
                Sv::K(c) if $k != Lane::Byte || consts => {
                    wops.push(lane_const($k, c));
                    wops.len() - 1
                }
                _ => refuse!("operand-shape"),
            }
        }};
    }
    // the operand of a lane operation on a float loop's lanes of kind `$t` (F, I or M): a
    // computed vector of that kind, a loop-invariant scalar or a constant (numbers only)
    macro_rules! lane_of {
        ($v:expr, $t:expr) => {{
            let cls = if $t != Wt::F { Cls::I } else if kind == Some(Lane::F64) { Cls::F64 } else { Cls::F32 };
            let k = match sv[$v.0 as usize] {
                Sv::Lane(k) => k,
                Sv::Addr(r, 0) if $t != Wt::M && roots.contains(&r) && f.cls(r) == cls => {
                    wops.push(WOp::Splat(r));
                    wops.len() - 1
                }
                Sv::Double(c) if cls == Cls::F64 => {
                    wops.push(WOp::Double(c));
                    wops.len() - 1
                }
                Sv::K(c) if $t != Wt::M && cls != Cls::F64 => {
                    wops.push(WOp::Const(c as u32));
                    wops.len() - 1
                }
                _ => refuse!("operand-shape"),
            };
            let t = wtype(&wops, &f.vregs, kind.unwrap(), k);
            if t != $t && !(t == Wt::Any && $t != Wt::M) { refuse!("operand-lane-type"); }
            k
        }};
    }
    // the stream an access `[p + off]` goes to
    macro_rules! stream_at {
        ($p:expr, $off:expr) => {{
            let (root, iv, o, sh) = match sv[$p.0 as usize] {
                Sv::Addr(r, o) if roots.contains(&r) => (r, None, o, 0),
                Sv::Ptr(base, iv, o, sh) => (base, Some(iv), o, sh),
                _ => refuse!("stream-address"),
            };
            let Some(disp) = o.checked_add($off as i64) else { refuse!("addr-overflow") };
            if !(disp.abs() < 1 << 20) { refuse!("stream-displacement"); }
            Stream { root, iv, sh, disp }
        }};
    }
    let last = *chain.last().unwrap();
    let mut before_last = (0, 0, 0);
    for &b in &chain {
        if b == last { before_last = (zero_guards.len(), end_guards.len(), lt_guards.len()); }
        let block = f.blocks.at(b as usize);
        if let Term::Branch(c, t, _) = block.term {
            if fast_sums && b != last && !defined[c.0 as usize] {
                invariant_guards.push((c, members[t as usize]));
            } else if !matches!(block.insts.last(), Some(Inst::ICmpI(Cond::Eq | Cond::Ne, false, d, _, 0) | Inst::ICmpI(Cond::Lt | Cond::Ge, _, d, _, _) | Inst::ICmp(Cond::Eq | Cond::Ne | Cond::Lt | Cond::Ge, _, d, _, _)) if *d == c) {
                refuse!("guard-terminator");
            }
        }
        for i in block.insts {
            match *i {
                // an integer loop's compare as a value, 0 or 1 per lane. 64-bit lanes hold the
                // scalar registers' bits; narrower ones a value both sides extend alike
                Inst::ICmp(..) | Inst::ICmpI(..) if reduce && store.is_none() && matches!(kind, Some(Lane::Byte | Lane::I32 | Lane::I64)) && {
                    let (d, a, b2) = match *i { Inst::ICmp(_, _, d, a, b2) => (d, a, b2), Inst::ICmpI(_, _, d, a, _) => (d, a, a), _ => unreachable!() };
                    [a, b2].iter().any(|v| matches!(sv[v.0 as usize], Sv::Lane(_))) && !matches!(block.term, Term::Branch(cv, ..) if cv == d)
                } => {
                    let lane = kind.unwrap();
                    let (c, signed, d, a, b2) = match *i {
                        Inst::ICmp(c, s, d, a, b2) => (c, s, d, sv[a.0 as usize], sv[b2.0 as usize]),
                        Inst::ICmpI(c, s, d, a, k) => (c, s, d, sv[a.0 as usize], Sv::K(k as u64)),
                        _ => unreachable!(),
                    };
                    let whole = |x: Sv| match x {
                        Sv::Lane(k) if lane == Lane::Byte => matches!(wops[k], WOp::Load(_)).then_some(false),
                        Sv::Lane(k) if lane == Lane::I32 => extension(&extended, k),
                        _ => None,
                    };
                    let sign = match (whole(a), whole(b2)) {
                        _ if lane == Lane::I64 => signed,
                        (Some(x), Some(y)) if x == y => x,
                        (Some(x), None) if !matches!(b2, Sv::Lane(_)) => x,
                        (None, Some(x)) if !matches!(a, Sv::Lane(_)) => x,
                        _ => refuse!("compare-extension"),
                    };
                    let ty = IntTy { bits: 8 * lane.bytes() as u8, signed: sign };
                    let mut side = |x: Sv| -> Option<usize> {
                        wops.push(match x {
                            Sv::Lane(k) => return Some(k),
                            Sv::K(c) if lane == Lane::I64 || relax_backend::rir::extend_const(c as i64, ty) == c as i64 => lane_const(lane, c),
                            Sv::Addr(r, 0) if roots.contains(&r) && !defined[r.0 as usize] && f.cls(r) == Cls::I => {
                                if lane != Lane::I64 { narrowed.push((r, ty)); }
                                WOp::Splat(r)
                            }
                            _ => return None,
                        });
                        Some(wops.len() - 1)
                    };
                    let (Some(mut x), Some(mut y)) = (side(a), side(b2)) else { refuse!("operand-shape") };
                    let (w, top) = match lane { Lane::Byte => (VW::B, 0x80), Lane::I64 => (VW::D, 1 << 63), _ => (VW::S, 1 << 31) };
                    // the lanes compare signed: an unsigned order is that of the flipped top bits
                    if !matches!(c, Cond::Eq | Cond::Ne) && !(signed && sign) {
                        wops.push(lane_const(lane, top));
                        let flip = wops.len() - 1;
                        wops.extend([WOp::Int(VX::Xor, x, flip), WOp::Int(VX::Xor, y, flip)]);
                        (x, y) = (flip + 1, flip + 2);
                    }
                    wops.push(WOp::Int(VX::ICmp(c, w), x, y));
                    let mask = wops.len() - 1;
                    if lane == Lane::Byte {
                        wops.push(lane_const(lane, 1));
                        wops.push(WOp::Int(VX::And, mask, mask + 1));
                    } else {
                        wops.push(WOp::Un(VX::ShrUI(w, 8 * lane.bytes() as u8 - 1), mask));
                    }
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // 64-bit lanes: a narrower unsigned value has its upper bits cleared
                Inst::Conv(Conv::IntToInt(it), d, s) if reduce && store.is_none() && kind == Some(Lane::I64) && (it.bits == 64 || !it.signed)
                    && matches!(sv[s.0 as usize], Sv::Lane(_)) => {
                    let Sv::Lane(x) = sv[s.0 as usize] else { unreachable!() };
                    let whole = it.bits == 64 || matches!(wops[x], WOp::Un(VX::ShrUI(VW::D, k), _) if 64 - k <= it.bits);
                    if !whole {
                        wops.push(WOp::Double(keep_bits(it)));
                        wops.push(WOp::Int(VX::And, x, wops.len() - 1));
                    }
                    sv[d.0 as usize] = Sv::Lane(if whole { x } else { wops.len() - 1 });
                }
                // operations on narrower values in wider lanes (a flag beside a `u64`): bitwise
                // ones keep them extended, a sum is cut unless it is the reduction's own
                Inst::IBin(op @ (IOp::And | IOp::Or | IOp::Xor | IOp::Add | IOp::Sub), it, d, a, b2) if reduce && store.is_none()
                    && matches!(kind, Some(Lane::I32 | Lane::I64)) && i64::from(it.bits) < 8 * kind.unwrap().bytes()
                    && (matches!(op, IOp::And | IOp::Or | IOp::Xor) || kind == Some(Lane::I64) && !it.signed) => {
                    let k = kind.unwrap();
                    let (x, y) = (operand!(a, k), operand!(b2, k));
                    let running = accumulates(&wops, &defined, x) || accumulates(&wops, &defined, y);
                    wops.push(WOp::Int(match op { IOp::And => VX::And, IOp::Or => VX::Or, IOp::Xor => VX::Xor, IOp::Add => VX::Add(VW::D), _ => VX::Sub(VW::D) }, x, y));
                    if matches!(op, IOp::Add | IOp::Sub) && !running {
                        wops.push(WOp::Double(keep_bits(it)));
                        wops.push(WOp::Int(VX::And, wops.len() - 2, wops.len() - 1));
                    }
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::And | IOp::Or | IOp::Xor | IOp::Shr), it, d, a, k) if reduce && store.is_none() && matches!(sv[a.0 as usize], Sv::Lane(_))
                    && matches!(kind, Some(Lane::I32 | Lane::I64)) && i64::from(it.bits) < 8 * kind.unwrap().bytes() && !it.signed
                    && (op != IOp::Shr || (1..i64::from(it.bits)).contains(&k)) => {
                    let Sv::Lane(x) = sv[a.0 as usize] else { unreachable!() };
                    if op == IOp::Shr {
                        wops.push(WOp::Un(VX::ShrUI(if kind == Some(Lane::I64) { VW::D } else { VW::S }, k as u8), x));
                    } else {
                        wops.push(lane_const(kind.unwrap(), k as u64 & keep_bits(it)));
                        wops.push(WOp::Int(match op { IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor }, x, wops.len() - 1));
                    }
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // a float loop's lane test of a 32-bit value against zero (a float's sign bit)
                Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), _, d, s, 0) if store.is_none() && kind == Some(Lane::F32) && matches!(sv[s.0 as usize], Sv::Lane(_)) && !matches!(block.term, Term::Branch(cv, ..) if cv == d) => {
                    let x = lane_of!(s, Wt::I);
                    wops.push(WOp::Const(0));
                    wops.push(WOp::Int(VX::ICmp(c, VW::S), x, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Mov(d, s) => match sv[s.0 as usize] {
                    Sv::No => refuse!("mov-unknown"),
                    x => {
                        if f.cls(d) != f.cls(s) { refuse!("mov-class"); }
                        sv[d.0 as usize] = x;
                    }
                },
                Inst::IBinI(op @ (IOp::Add | IOp::Sub), it, d, s, k) if it == addr_ty && !(consts && matches!(sv[s.0 as usize], Sv::Lane(_))) && (!wasm32 || matches!(sv[s.0 as usize], Sv::Addr(..))) => {
                    let Sv::Addr(r, off) = sv[s.0 as usize] else { refuse!("addr-not-affine") };
                    let Some(off) = (if op == IOp::Add { off.checked_add(k) } else { off.checked_sub(k) }) else { refuse!("addr-overflow") };
                    sv[d.0 as usize] = Sv::Addr(r, off);
                }
                Inst::IBinI(IOp::Shl, it, d, s, k @ 1..=3) if it == addr_ty && !(consts && matches!(sv[s.0 as usize], Sv::Lane(_))) && (!wasm32 || matches!(sv[s.0 as usize], Sv::Addr(..))) => {
                    if let Sv::Row(iv, bias, off) = sv[s.0 as usize] {
                        sv[d.0 as usize] = Sv::RowScaled(iv, bias, off, k as u8);
                        continue;
                    }
                    let Sv::Addr(r, off) = sv[s.0 as usize] else { refuse!("addr-not-affine") };
                    if !roots.contains(&r) { refuse!("addr-not-root"); }
                    sv[d.0 as usize] = Sv::Scaled(r, off, k as u8);
                }
                Inst::IBin(IOp::Add, it, d, a, b2) if it == addr_ty && (matches!(sv[a.0 as usize], Sv::Scaled(..)) || matches!(sv[b2.0 as usize], Sv::Scaled(..))) => {
                    let (Sv::Addr(base, 0), Sv::Scaled(iv, off, sh)) = (match (sv[a.0 as usize], sv[b2.0 as usize]) {
                        (x @ Sv::Addr(..), y @ Sv::Scaled(..)) => (x, y),
                        (y @ Sv::Scaled(..), x @ Sv::Addr(..)) => (x, y),
                        _ => refuse!("addr-index-shape"),
                    }) else { refuse!("addr-index-base") };
                    let Some(disp) = off.checked_mul(1 << sh) else { refuse!("addr-overflow") };
                    if !roots.contains(&base) || base == iv { refuse!(if !roots.contains(&base) { "addr-not-root" } else { "addr-index-alias" }); }
                    sv[d.0 as usize] = Sv::Ptr(base, iv, disp, sh);
                }
                // byte elements: the counter is the offset, `base + i`
                Inst::IBin(IOp::Add, it, d, a, b2) if it == U64_TY && !wasm32 && grid_kind.is_none() && {
                    let counts = |v: VReg| matches!(sv[v.0 as usize], Sv::Addr(r, _) if defined[r.0 as usize] && roots.contains(&r));
                    let base = |v: VReg| matches!(sv[v.0 as usize], Sv::Addr(r, 0) if !defined[r.0 as usize] && roots.contains(&r));
                    base(a) && counts(b2) || counts(a) && base(b2)
                } => {
                    let (Sv::Addr(x, ox), Sv::Addr(y, oy)) = (sv[a.0 as usize], sv[b2.0 as usize]) else { unreachable!() };
                    sv[d.0 as usize] = if defined[x.0 as usize] { Sv::Ptr(y, x, ox, 0) } else { Sv::Ptr(x, y, oy, 0) };
                }
                Inst::IBin(IOp::Add, it, d, a, b) if it == U64_TY && grid_kind.is_some() => {
                    match (sv[a.0 as usize], sv[b.0 as usize]) {
                        (Sv::Addr(iv, off), Sv::Addr(bias, 0)) if defined[iv.0 as usize] && !defined[bias.0 as usize] =>
                            sv[d.0 as usize] = Sv::Row(iv, bias, off),
                        (Sv::Addr(bias, 0), Sv::Addr(iv, off)) if defined[iv.0 as usize] && !defined[bias.0 as usize] =>
                            sv[d.0 as usize] = Sv::Row(iv, bias, off),
                        (Sv::Addr(base, 0), Sv::RowScaled(iv, bias, off, sh)) |
                        (Sv::RowScaled(iv, bias, off, sh), Sv::Addr(base, 0)) if row_addr.is_none() => {
                            let Some(disp) = off.checked_mul(1 << sh) else { refuse!("addr-overflow") };
                            row_addr = Some((d, bias));
                            sv[d.0 as usize] = Sv::Ptr(base, iv, disp, sh);
                        }
                        _ => refuse!("addr-index-shape"),
                    }
                }
                Inst::ICmp(c @ (Cond::Lt | Cond::Ge), sg, d, a, b2) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Lt { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-lt-edge" });
                    }
                    let (Sv::Addr(ra, oa), Sv::Addr(rb, 0)) = (sv[a.0 as usize], sv[b2.0 as usize]) else { refuse!("guard-lt-operands") };
                    if !roots.contains(&ra) || !roots.contains(&rb) { refuse!("guard-not-root"); }
                    lt_guards.push((ra, oa, Bound::Reg(rb), sg));
                }
                Inst::ICmpI(c @ (Cond::Lt | Cond::Ge), sg, d, a, k) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Lt { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-lt-edge" });
                    }
                    let Sv::Addr(ra, oa) = sv[a.0 as usize] else { refuse!("guard-lt-operands") };
                    if !roots.contains(&ra) { refuse!("guard-not-root"); }
                    lt_guards.push((ra, oa, Bound::Imm(k), sg));
                }
                Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), false, d, s, 0) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Ne { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-zero-edge" });
                    }
                    if let Sv::Ptr(root, iv, disp, sh) = sv[s.0 as usize] {
                        // A zip iterator tests the computed element pointer on the way to
                        // its body. The scalar tail must still execute that test at exhaustion.
                        if b == last || row_addr.is_some() { refuse!("guard-zero-operand"); }
                        indexed_nonnull.push(Stream { root, iv: Some(iv), sh, disp });
                        continue;
                    }
                    let Sv::Addr(r, o) = sv[s.0 as usize] else { refuse!("guard-zero-operand") };
                    if !roots.contains(&r) { refuse!("guard-not-root"); }
                    zero_guards.push((r, o));
                }
                Inst::ICmp(c @ (Cond::Eq | Cond::Ne), false, d, a, b2) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Ne { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-end-edge" });
                    }
                    let (Sv::Addr(ra, oa), Sv::Addr(rb, ob)) = (sv[a.0 as usize], sv[b2.0 as usize]) else { refuse!("guard-end-operands") };
                    if !roots.contains(&ra) || !roots.contains(&rb) { refuse!("guard-not-root"); }
                    end_guards.push((ra, oa, rb, ob));
                }
                Inst::Iconst(d, k) if store.is_none() => sv[d.0 as usize] = Sv::K(k as u64),
                Inst::Fconst(d, bits, false) if store.is_none() => sv[d.0 as usize] = Sv::K(bits),
                Inst::Fconst(d, bits, true) if store.is_none() => sv[d.0 as usize] = Sv::Double(bits),
                Inst::Conv(Conv::IntToF(it, double), d, a) if store.is_none() => {
                    let lane = if double { Lane::F64 } else { Lane::F32 };
                    if grid_kind != Some(lane) || kind.is_some_and(|k| k != lane) { refuse!("elem-mixed"); }
                    let Sv::Addr(iv, off) = sv[a.0 as usize] else { refuse!("index-conversion") };
                    if off < 0 || !matches!(it.bits, 8 | 16 | 32 | 64) { refuse!("index-domain"); }
                    kind = Some(lane);
                    wops.push(WOp::Index(iv, off, it));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // a re-extension of a 32-bit value keeps its low 32 bits
                Inst::Conv(Conv::IntToInt(it), d, s) if store.is_none() && it.bits == 32 && matches!(sv[s.0 as usize], Sv::Lane(_)) && kind == Some(Lane::I32) => {
                    let Sv::Lane(x) = sv[s.0 as usize] else { unreachable!() };
                    let same = !reduce || extension(&extended, x) == Some(it.signed);
                    if !same {
                        wops.push(WOp::Same(x, Wt::I));
                        extended.push((wops.len() - 1, it.signed));
                    }
                    sv[d.0 as usize] = Sv::Lane(if same { x } else { wops.len() - 1 });
                }
                // A pointer iterator may re-extend the scalar seed before its update.
                // Reading its low 32 bits is precisely a splat; the reduction proof
                // below still requires this input to feed only its own recurrence.
                Inst::Conv(Conv::IntToInt(it), d, s) if store.is_none() && it.bits == 32 && kind == Some(Lane::I32)
                    && matches!(sv[s.0 as usize], Sv::Addr(_, 0)) => {
                    let x = operand!(s, Lane::I32);
                    sv[d.0 as usize] = Sv::Lane(x);
                }
                Inst::Load(m, d, p, off) if store.is_none() => {
                    let Some(k) = Lane::of(m) else { refuse!(element_reason(m)) };
                    if kind.is_some_and(|o| o != k) { refuse!("elem-mixed"); }
                    kind = Some(k);
                    let st = stream_at!(p, off);
                    if row_addr.is_some() { refuse!("row-address-use"); }
                    wops.push(WOp::Load(st));
                    loads.push((st, wops.len() - 1));
                    if let Mem::Int(4, signed) = m { extended.push((wops.len() - 1, signed)); }
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // u8 lanes hold a value's low byte. All that reads one is a byte store and these
                // operations, whose low byte is their operands' low bytes': at any width.
                Inst::Conv(Conv::IntToInt(it), d, s) if store.is_none() && consts && kind == Some(Lane::Byte) && matches!(sv[s.0 as usize], Sv::Lane(_)) => {
                    let Sv::Lane(x) = sv[s.0 as usize] else { unreachable!() };
                    // (an i8's upper bits are its sign: no longer the loaded byte to a wide shift)
                    if it.bits == 8 && it.signed { wops.push(WOp::Same(x, Wt::I)); }
                    sv[d.0 as usize] = Sv::Lane(if it.bits == 8 && it.signed { wops.len() - 1 } else { x });
                }
                Inst::IBin(op @ (IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Mul), it, d, a, b2) if store.is_none() && matches!(kind, Some(Lane::Byte | Lane::I32 | Lane::I64))
                    && (it.bits as i64 == 8 * kind.unwrap().bytes() || consts && kind == Some(Lane::Byte) && [a, b2].iter().any(|v| matches!(sv[v.0 as usize], Sv::Lane(_)))) => {
                    let k = kind.unwrap();
                    if k == Lane::Byte && op == IOp::Mul { refuse!("op-imul-byte"); }
                    if k == Lane::I64 && op == IOp::Mul { refuse!("op-imul-i64"); }
                    let (x, y) = (operand!(a, k), operand!(b2, k));
                    let w = match k { Lane::Byte => VW::B, Lane::I64 => VW::D, _ => VW::S };
                    let o = match op { IOp::Add => VX::Add(w), IOp::Sub => VX::Sub(w), IOp::Mul => VX::MulLo(w), IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor };
                    wops.push(WOp::Int(o, x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Mul), it, d, a, k) if store.is_none() && kind == Some(Lane::I32) && it.bits == 32 => {
                    let x = operand!(a, Lane::I32);
                    wops.push(WOp::Const(k as u32));
                    let c = wops.len() - 1;
                    let o = match op { IOp::Add => VX::Add(VW::S), IOp::Sub => VX::Sub(VW::S), IOp::Mul => VX::MulLo(VW::S), IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor };
                    wops.push(WOp::Int(o, x, c));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor), it, d, a, k) if store.is_none() && consts && (kind == Some(Lane::Byte) || kind == Some(Lane::I64) && it.bits == 64) => {
                    let (lane, w) = if kind == Some(Lane::Byte) { (Lane::Byte, VW::B) } else { (Lane::I64, VW::D) };
                    let x = operand!(a, lane);
                    wops.push(lane_const(lane, k as u64));
                    let o = match op { IOp::Add => VX::Add(w), IOp::Sub => VX::Sub(w), IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor };
                    wops.push(WOp::Int(o, x, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::Shl | IOp::Shr), it, d, a, k) if store.is_none() && consts && kind == Some(Lane::I64) && it.bits == 64 && (op == IOp::Shl || !it.signed) && (1..64).contains(&k) => {
                    let x = operand!(a, Lane::I64);
                    wops.push(WOp::Un(if op == IOp::Shl { VX::ShlI(VW::D, k as u8) } else { VX::ShrUI(VW::D, k as u8) }, x));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // a byte's shift: its 32-bit lane's, without the bits of the byte next to it. A right
                // shift wider than the byte reads more than the low one: only of a loaded byte
                Inst::IBinI(op @ (IOp::Shl | IOp::Shr), it, d, a, k) if store.is_none() && consts && kind == Some(Lane::Byte) && (1..8).contains(&k)
                    && (op == IOp::Shl || it.bits == 8 && !it.signed || matches!(sv[a.0 as usize], Sv::Lane(x) if matches!(wops[x], WOp::Load(_)))) => {
                    let x = operand!(a, Lane::Byte);
                    let (o, keep) = if op == IOp::Shl { (VX::ShlI(VW::S, k as u8), 0xff << k) } else { (VX::ShrUI(VW::S, k as u8), 0xff >> k) };
                    wops.push(WOp::Un(o, x));
                    wops.push(lane_const(Lane::Byte, keep));
                    wops.push(WOp::Int(VX::And, wops.len() - 2, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // 32-bit shifts by a constant below 32: the lane shift (immediate forms)
                Inst::IBinI(op @ (IOp::Shl | IOp::Shr), it, d, a, k) if store.is_none() && kind == Some(Lane::I32) && it.bits == 32 && (1..32).contains(&k) => {
                    let x = operand!(a, Lane::I32);
                    let o = match (op, it.signed) {
                        (IOp::Shl, _) => VX::ShlI(VW::S, k as u8),
                        (_, false) => VX::ShrUI(VW::S, k as u8),
                        _ => VX::ShrSI(VW::S, k as u8),
                    };
                    wops.push(WOp::Un(o, x));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FMulAdd(np, na, double, d, a, b, c) if store.is_none() &&
                    kind == Some(if double { Lane::F64 } else { Lane::F32 }) => {
                    if !crate::opt::hardware_fma(options) { refuse!("no-hardware-fma"); }
                    let operands = (lane_of!(a, Wt::F), lane_of!(b, Wt::F), lane_of!(c, Wt::F));
                    wops.push(WOp::Fma(np, na, operands.0, operands.1, operands.2));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FBin(_, true, ..) | Inst::FUnary(_, true, ..) if store.is_none() && kind == Some(Lane::F64) => {
                    // (rounding stays scalar here, as for f32 streams)
                    let Some((SlpOp::Lane(op), d, [a, b, _], None)) = slp_op(i, VW::D, &f.vregs, false).filter(|o| !matches!(o.0, SlpOp::Lane(VX::FRound(..)))) else { refuse!("op-f64"); };
                    let x = lane_of!(a, Wt::F);
                    let w = if matches!(i, Inst::FUnary(..)) { WOp::Un(op, x) } else {
                        let y = lane_of!(b, Wt::F);
                        WOp::Bin(op, x, y)
                    };
                    wops.push(w);
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FBin(op, false, d, a, b2) if store.is_none() && kind == Some(Lane::F32) => {
                    let o = packed_float_op(op, VW::S);
                    let (x, y) = (lane_of!(a, Wt::F), lane_of!(b2, Wt::F));
                    wops.push(WOp::Bin(o, x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FUnary(op, false, d, a) if store.is_none() && kind == Some(Lane::F32) => {
                    let o = match op { FUn::Neg => VX::FNeg(VW::S), FUn::Abs => VX::FAbs(VW::S), FUn::Sqrt => VX::FSqrt(VW::S, NanBits::Host), _ => refuse!(float_unary_reason(op)) };
                    let x = lane_of!(a, Wt::F);
                    wops.push(WOp::Un(o, x));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // a float loop's compares, their and / or / not, selects by them, and a float's
                // bits as an integer (`is_sign_negative`): masks and blends per lane
                Inst::FCmp(c, false, d, a, b2) if store.is_none() && kind == Some(Lane::F32) => {
                    let (x, y) = (lane_of!(a, Wt::F), lane_of!(b2, Wt::F));
                    wops.push(WOp::Bin(VX::FCmp(c, VW::S), x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Conv(c @ (Conv::FToBits(false) | Conv::BitsToF(false)), d, s) if store.is_none() && kind == Some(Lane::F32) => {
                    let (from, to) = if matches!(c, Conv::FToBits(_)) { (Wt::F, Wt::I) } else { (Wt::I, Wt::F) };
                    let Sv::Lane(_) = sv[s.0 as usize] else { refuse!("bitcast-not-lane") };
                    let x = lane_of!(s, from);
                    wops.push(WOp::Same(x, to));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBin(op @ (IOp::And | IOp::Or | IOp::Xor), it, d, a, b2) if store.is_none() && kind == Some(Lane::F32) && matches!(it.bits, 8 | 32) => {
                    let t = if it.bits == 32 { Wt::I } else { Wt::M };
                    let (x, y) = (lane_of!(a, t), lane_of!(b2, t));
                    wops.push(WOp::Int(match op { IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor }, x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::And | IOp::Or | IOp::Xor), it, d, a, k) if store.is_none() && kind == Some(Lane::F32) && (it.bits == 32 || it.bits == 8 && op == IOp::Xor && k == 1) => {
                    let (t, c) = if it.bits == 32 { (Wt::I, k as u32) } else { (Wt::M, u32::MAX) };
                    let x = lane_of!(a, t);
                    wops.push(WOp::Const(c));
                    wops.push(WOp::Int(match op { IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor }, x, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Sel(d, c, a, b2) if store.is_none() && kind == Some(Lane::F32) => {
                    let m = lane_of!(c, Wt::M);
                    let t = if f.cls(d) == Cls::F32 { Wt::F } else { Wt::I };
                    let (x, y) = (lane_of!(a, t), lane_of!(b2, t));
                    // x < lo ? lo : min(hi, x). For inverted bounds the
                    // original branches have priority, so check lo <= hi before widening.
                    let clamp = match (wops[m], wops[x], wops[y]) {
                        (WOp::Bin(VX::FCmp(Cond::Lt, _), v, l), WOp::Splat(lo), WOp::Bin(VX::FMinLt(w), h, v2))
                            if fast_sums && v == v2 && matches!(wops[l], WOp::Splat(r) if r == lo) => {
                                if let WOp::Splat(hi) = wops[h] {
                                    ordered_bounds.push((lo, hi));
                                    Some(WOp::Bin(VX::FMaxGt(w), x, y))
                                } else { None }
                            }
                        _ => None,
                    };
                    wops.push(clamp.unwrap_or(WOp::Sel(m, x, y)));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Store(m, p, off, s) if store.is_none() => {
                    let Some(k) = Lane::of(m) else { refuse!(element_reason(m)) };
                    if kind != Some(k) { refuse!(if kind.is_none() { "no-load" } else { "elem-mixed" }); }
                    let st = stream_at!(p, off);
                    let Sv::Lane(w) = sv[s.0 as usize] else { refuse!("store-not-lane") };
                    if k == Lane::F32 && !matches!(wtype(&wops, &f.vregs, k, w), Wt::F | Wt::Any) { refuse!("store-lane-type"); }
                    if let Some((addr, bias)) = row_addr {
                        if addr != p || !matches!(sv[p.0 as usize], Sv::Ptr(..)) || !loads.is_empty() { refuse!("row-address-use"); }
                        row = Some(bias);
                    }
                    store = Some((st, w));
                }
                Inst::SlotAddr(d, _) if slots.iter().any(|s| s.0 == d) => {}
                _ => refuse!(instruction_reason(i, store.is_some())),
            }
        }
        // the store ends the body: only its block's own exit test follows (`p == end` of the
        // next element), and the sole back edge leaves that block
        if store.is_some() && b != *chain.last().unwrap() { refuse!("store-not-last"); }
    }
    let Some(kind) = kind else { refuse!("no-stream") };
    let mut sums = lease::<(VReg, Reduction)>();
    if store.is_none() {
        if !match kind {
            Lane::F32 | Lane::F64 => fast_sums,
            Lane::I32 | Lane::I64 => options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-"),
            Lane::Byte => reduce,
        } { refuse!("no-store"); }
        // An accumulator may only feed its own final update. In particular a
        // second reduction cannot observe its old or updated per-element value.
        let mut uses = filled(wops.len(), 0u32);
        for w in wops.iter() {
            match *w {
                WOp::Bin(_, a, b) | WOp::Int(_, a, b) => { uses[a] += 1; uses[b] += 1; }
                WOp::Un(_, a) | WOp::Same(a, _) => uses[a] += 1,
                WOp::Sel(a,b,c) | WOp::Fma(_, _, a,b,c) => { uses[a] += 1; uses[b] += 1; uses[c] += 1; }
                _ => {}
            }
        }
        for &v in &roots {
            let Sv::Lane(out) = sv[v.0 as usize] else { continue };
            let (op, a, b) = match wops[out] {
                WOp::Fma(np, false, a, b, old) if fast_sums => {
                    if uses[out] != 0 || uses[old] != 1 || !matches!(wops[old], WOp::Splat(r) if r == v) { refuse!("sum-dependent"); }
                    wops[old] = WOp::SumInput;
                    wops[out] = WOp::SumFma(sums.len(), np, a, b);
                    sums.push((v, Reduction::Add));
                    continue;
                }
                WOp::Bin(op, a, b) | WOp::Int(op, a, b) => (op, a, b),
                _ => refuse!("sum-update"),
            };
            if uses[out] != 0 { refuse!("sum-dependent"); }
            let reduction = match op {
                VX::FAdd(_, NanBits::Host) => Reduction::Add,
                VX::FSub(_, NanBits::Host) => Reduction::Sub,
                VX::FMinNum(_) | VX::FMinLt(_) => Reduction::Min,
                VX::FMaxNum(_) | VX::FMaxGt(_) => Reduction::Max,
                op @ (VX::Add(_) | VX::Sub(_) | VX::And | VX::Or | VX::Xor) if matches!(kind, Lane::I32 | Lane::I64) || reduce && kind == Lane::Byte && matches!(op, VX::And | VX::Or | VX::Xor) => {
                    // The scalar live-out has the signedness of its last cast or arithmetic
                    // definition. Widening preserves the low lanes but must restore that extension.
                    let mut src = v;
                    let mut ty = None;
                    for i in chain.iter().rev().flat_map(|&b| f.blocks.insts(b as usize).iter().rev()) {
                        match *i {
                            Inst::Mov(d, s) if d == src => src = s,
                            Inst::IBin(_, t, d, ..) | Inst::IBinI(_, t, d, ..) | Inst::Conv(Conv::IntToInt(t), d, _) if d == src => {
                                ty = Some(t);
                                break;
                            }
                            _ => {}
                        }
                    }
                    // (a flag or a `u32` over wider lanes: bitwise totals are extended as each
                    // lane is, a sum's is cut to the type)
                    let Some(ty) = ty.filter(|t| i64::from(t.bits) == kind.bytes() * 8 || reduce && i64::from(t.bits) < kind.bytes() * 8
                        && (matches!(op, VX::And | VX::Or | VX::Xor) || kind == Lane::I64)) else { refuse!("sum-width"); };
                    Reduction::Integer(match op {
                        VX::Add(_) => IOp::Add, VX::Sub(_) => IOp::Sub, VX::And => IOp::And,
                        VX::Or => IOp::Or, _ => IOp::Xor,
                    }, ty)
                }
                _ => refuse!("sum-update"),
            };
            if let Reduction::Integer(..) = reduction {
                if let Some((steps, old)) = update_chain(&wops, &uses, v, out, op).filter(|c| reduce && c.0.len() > 1 && !matches!(op, VX::Sub(_))) {
                    if definitions[v.0 as usize] != 1 { refuse!("sum-dependent"); }
                    wops[old] = WOp::SumInput;
                    for &(k, x) in &steps { wops[k] = WOp::SumUpdate(sums.len(), x); }
                    sums.push((v, reduction));
                    continue;
                }
            }
            let input = |k: usize| matches!(wops[k], WOp::Splat(r) if r == v);
            let (old, expr) = if input(a) && !matches!(op, VX::FMinLt(_) | VX::FMaxGt(_)) { (a,b) } else if !matches!(reduction, Reduction::Sub | Reduction::Integer(IOp::Sub, _)) && input(b) { (b,a) } else { refuse!("sum-input"); };
            if uses[old] != 1 || definitions[v.0 as usize] != 1 { refuse!("sum-dependent"); }
            wops[old] = WOp::SumInput;
            wops[out] = WOp::SumUpdate(sums.len(), expr);
            sums.push((v, reduction));
        }
        if sums.is_empty() { refuse!("no-sum"); }
    }
    if loads.is_empty() && !wops.iter().any(|w| matches!(w, WOp::Index(..))) { refuse!("no-load"); }
    relax_backend::remark::loop_stage(2);
    let sz = kind.bytes();
    let mut p = Plan {
        head, nv, chain, members, roots, slots, defined, inputs, definitions, sv, kind,
        loads, store, sums, row, wops: widened, ordered_bounds, narrowed, invariant_guards, indexed_nonnull, zero_guards, end_guards, lt_guards,
        before_last, last, sz, counts: lease(), walkers: lease(), ivs: lease(),
    };
    let streams = collected(p.loads.iter().map(|x| x.0).chain(store.map(|s| s.0)));
    // indexed streams scale by the element size
    if p.indexed_nonnull.iter().any(|s| p.row.is_some() || !streams.contains(s)) { refuse!("guard-zero-stream"); }
    if streams.iter().any(|s| s.iv.is_some() && 1i64 << s.sh != p.sz) { refuse!("stream-scale"); }
    relax_backend::remark::loop_stage(3);
    let ptr_roots = collected(streams.iter().filter(|s| s.iv.is_none()).map(|s| s.root));
    let base_roots = collected(streams.iter().filter(|s| s.iv.is_some()).map(|s| s.root));
    let mut iv_roots = collected(streams.iter().filter_map(|s| s.iv));
    iv_roots.extend(p.lt_guards.iter().map(|g| g.0));
    // an order test of a pointer or an equality test with the wrong roles: leave the loop
    if p.lt_guards.iter().any(|g| ptr_roots.contains(&g.0)) { refuse!("guard-lt-pointer"); }
    let walks = |v: VReg| matches!(p.sv[v.0 as usize], Sv::Addr(r, s) if r == v && (s == p.sz || s == 1));
    for g in p.end_guards.iter_mut() {
        if walks(g.2) && !walks(g.0) {
            *g = (g.2, g.3, g.0, g.1);
        }
    }
    // The loop inputs: pointers that step one element per iteration, counters that step +1
    // (indices) or -1 (lengths), loop-invariant values (bases, bounds, end pointers, scalars
    // the body computes with).
    for &v in &p.roots {
        let fin = p.sv[v.0 as usize];
        let is_i = f.cls(v) == Cls::I;
        let guarded_end = p.end_guards.iter().any(|g| g.0 == v);
        let guarded_zero = p.zero_guards.iter().any(|g| g.0 == v);
        match fin {
            Sv::Lane(_) if p.sums.iter().any(|&(r, _)| r == v) && !ptr_roots.contains(&v)
                && !base_roots.contains(&v) && !iv_roots.contains(&v) && !guarded_end && !guarded_zero
                && !p.end_guards.iter().any(|g| g.2 == v) && !p.lt_guards.iter().any(|g| g.2 == Bound::Reg(v)) => {}
            Sv::Addr(r, -1) if r == v && is_i && guarded_zero && !ptr_roots.contains(&v) && !iv_roots.contains(&v) && !base_roots.contains(&v) => p.counts.push(v),
            Sv::Addr(r, step) if r == v && is_i && ptr_roots.contains(&v) && !iv_roots.contains(&v) && !base_roots.contains(&v) && step == p.sz => p.walkers.push(v),
            Sv::Addr(r, 1) if r == v && is_i && iv_roots.contains(&v) && !ptr_roots.contains(&v) && !base_roots.contains(&v) => p.ivs.push(v),
            // a pointer or index only the guards look at
            Sv::Addr(r, step) if r == v && is_i && step == p.sz && (guarded_end || guarded_zero) && !iv_roots.contains(&v) && !base_roots.contains(&v) => p.walkers.push(v),
            Sv::Addr(r, 1) if r == v && is_i && guarded_end && !base_roots.contains(&v) => p.ivs.push(v),
            // invariant: never defined in the loop (or a slot's address)
            Sv::Addr(r, 0) if r == v && (p.definitions[v.0 as usize] == 0 || p.slots.iter().any(|s| s.0 == v)) && !ptr_roots.contains(&v) && !iv_roots.contains(&v) => {}
            _ => refuse!(match fin {
                Sv::Addr(r, 0) if r == v && (p.definitions[v.0 as usize] == 0 || p.slots.iter().any(|s| s.0 == v)) && p.loads.iter().any(|(s, _)| s.iv.is_none() && s.root == v) => "load-invariant",
                Sv::Addr(r, _) if r != v => "recurrence-root",
                Sv::Addr(..) if !is_i => "recurrence-class",
                Sv::Addr(..) if base_roots.contains(&v) => "recurrence-base",
                Sv::Addr(..) if ptr_roots.contains(&v) && iv_roots.contains(&v) => "recurrence-role",
                Sv::Addr(..) if ptr_roots.contains(&v) => "recurrence-pointer-step",
                Sv::Addr(..) if iv_roots.contains(&v) => "recurrence-index-step",
                Sv::Addr(_, -1) if !guarded_zero => "recurrence-count-guard",
                Sv::Addr(_, 0) => "recurrence-invariant-defined",
                Sv::Addr(..) => "recurrence-step",
                _ => "recurrence-value",
            }),
        }
    }
    if p.wops.iter().any(|w| match *w {
        WOp::Index(v, ..) => !p.ivs.contains(&v),
        WOp::Splat(v) => p.defined[v.0 as usize],
        _ => false,
    }) { refuse!("recurrence-value"); }
    // a zero test of a counter or a pointer: fine; of an invariant it is a loop that never ends
    // or exits at once. Offsets: a counter is tested after its steps (<= 0), a pointer ahead
    for &(r, o) in &p.zero_guards {
        if !(p.counts.contains(&r) && o <= 0 || p.walkers.contains(&r) && o >= 0) { refuse!(match () {
                _ if !p.counts.contains(&r) && !p.walkers.contains(&r) => "guard-zero-recurrence",
                _ => "guard-zero-offset",
            }); }
    }
    // every end guard compares a walking pointer or index (ahead of its entry value, whole
    // elements) with an invariant
    for &(a, oa, b2, ob) in &p.end_guards {
        let step = if p.walkers.contains(&a) { p.sz } else { 1 };
        if !((p.walkers.contains(&a) || p.ivs.contains(&a)) && !p.walkers.contains(&b2) && !p.ivs.contains(&b2) && !p.counts.contains(&b2) && ob == 0 && oa >= 0 && oa % step == 0) { refuse!(match () {
                _ if !p.walkers.contains(&a) && !p.ivs.contains(&a) => "guard-end-recurrence",
                _ if p.walkers.contains(&b2) || p.ivs.contains(&b2) || p.counts.contains(&b2) => "guard-end-bound",
                _ if ob != 0 => "guard-end-bound-offset",
                _ if oa < 0 => "guard-end-offset",
                _ => "guard-end-alignment",
            }); }
    }
    for &(a, oa, b2, _) in &p.lt_guards {
        if !(p.ivs.contains(&a) && oa >= 0 && match b2 { Bound::Reg(r) => !p.walkers.contains(&r) && !p.ivs.contains(&r) && !p.counts.contains(&r), Bound::Imm(_) => true }) { refuse!(match () {
                _ if !p.ivs.contains(&a) => "guard-lt-recurrence",
                _ if oa < 0 => "guard-lt-offset",
                _ => "guard-lt-bound",
            }); }
    }
    // A very short load-fed double map cannot amortize a runtime alias guard
    // and a scalar broadcast. In particular a four-element upper bound gives
    // at most one pair of vectors, even with an initial counter of zero.
    if kind == Lane::F64 && store.is_some_and(|(dst, _)| p.loads.iter().any(|(s, _)| *s != dst))
        && p.wops.iter().any(|w| matches!(w, WOp::Splat(_)))
        && p.lt_guards.iter().any(|&(_, _, bound, _)| matches!(bound, Bound::Imm(0..=4))) {
        refuse!("short-broadcast-map");
    }
    if p.counts.is_empty() && p.end_guards.is_empty() && p.lt_guards.is_empty() { refuse!("guard-unbounded"); }
    if wasm32 {
        // Only counted, indexed maps. A single bound on the induction variable
        // and a per-stream address check in the preheader cover the whole run.
        if !matches!(&p.ivs[..], [iv] if matches!(p.lt_guards.as_slice(), [(r, 0, _, false)] if iv == r))
            || !p.counts.is_empty() || !p.walkers.is_empty() || !p.end_guards.is_empty() || !p.zero_guards.is_empty()
            || p.row.is_some() || !matches!(f.blocks[last as usize].term, Term::Jump(_))
            || streams.iter().any(|s| s.iv != Some(p.ivs[0]) || s.disp != 0)
        { refuse!("wasm32-address"); }
    }
    relax_backend::remark::loop_stage(4);
    Some(p)
}

/// Check static dependence and live-out temporaries, then decide the scalar tail.
fn legal(f: &Func, p: &mut Plan<'_>, span: i64, reach: &[bool], preds: &PredGraph, reads: &mut Option<Reads>) -> Option<Epilogue> {
    let Plan { nv, chain, members, defined, inputs, loads, store, last, before_last,
        zero_guards, end_guards, lt_guards, counts, walkers, sz, .. } = p;
    let (nv, last, before_last, sz) = (*nv, *last, *before_last, *sz);
    // dependencies between the store and the loads that a vector would reorder, when their
    // distance is known
    for l in loads.iter().map(|x| x.0) {
        let Some((dst, _)) = store else { break };
        if l.root == dst.root && l.iv == dst.iv && l.sh == dst.sh && dst.disp - l.disp > 0 && dst.disp - l.disp < span { refuse!("static-distance"); }
    }
    // The scalar temporaries are not produced by the widened body. All observable
    // loop-carried values must be precisely the pointer and length recurrences -- except
    // where the loop is left by a guard: the vector loop goes on only into the scalar one,
    // so a guard's exit always follows the scalar body up to that guard in the same
    // iteration, and what the body defined before it is current (a bounds check's panic
    // reading the index).
    let mut def_at = filled(nv, u32::MAX);
    for (k, &b) in chain.iter().enumerate() {
        for i in f.blocks.insts(b as usize) {
            for_defs(&f.ops, i, |v| def_at[v.0 as usize] = k as u32);
        }
    }
    let at_of = |b: u32| chain.iter().position(|&c| c == b).map(|k| k as u32);
    let reads = reads.get_or_insert_with(|| reads_before_defs(f));
    // a loop temporary read in `block` before it defines it again (but for those `current`)
    let reads_temporary = |block: usize, current: &dyn Fn(VReg) -> bool| {
        reads.of(block).iter().any(|v| (v.0 as usize) < nv && defined[v.0 as usize] && !inputs[v.0 as usize] && !current(*v))
    };
    for b in 0..f.blocks.len() {
        // (a block nothing reaches never runs: a bounds check's panic once the check folded)
        if b < members.len() && members[b] || b < reach.len() && !reach[b] { continue; }
        // left only from the chain: the earliest exit's position
        let from = preds.get(b).and_then(|ps| ps.iter().map(|&p| at_of(p)).try_fold(u32::MAX, |m, k| k.map(|k| m.min(k))));
        if reads_temporary(b, &|v| from.is_some_and(|k| k != u32::MAX && def_at[v.0 as usize] <= k)) { refuse!("temporary-live-out"); }
    }
    // The back edge's own test (the last block's guard, after all of the iteration's work)
    // for the vector's last element is made after the vector loop, by `tail`: on into the
    // scalar loop, or out of it to where that test leaves -- when what the loop leaves to
    // reads none of its temporaries. Otherwise the vector loop always leaves at least one
    // element (that test's) to the scalar loop, which a rotated loop's head runs untested.
    let latch_exit = match f.blocks[last as usize].term {
        Term::Branch(_, t, e) => Some(if members[t as usize] { e } else { t }),
        _ => None,
    };
    let latch_exit = latch_exit.filter(|&x| !reads_temporary(x as usize, &|_| false));
    // That test (the last guard made) then counts one element more, the vector's last,
    // when it tests a recurrence a step ahead of the iteration's entry value.
    let mut tail = false;
    if latch_exit.is_some() {
        if zero_guards.len() > before_last.0 {
            let g = zero_guards.last_mut().unwrap();
            if counts.contains(&g.0) && g.1 <= -1 {
                g.1 += 1;
                tail = true;
            }
        } else if end_guards.len() > before_last.1 {
            let g = end_guards.last_mut().unwrap();
            let step = if walkers.contains(&g.0) { sz } else { 1 };
            if g.1 >= step {
                g.1 -= step;
                tail = true;
            }
        } else if lt_guards.len() > before_last.2 {
            let g = lt_guards.last_mut().unwrap();
            if g.1 >= 1 {
                g.1 -= 1;
                tail = true;
            }
        }
    }
    // A single trip bound divisible by the narrowest vector leaves no
    // scalar work. Only bypass a header that does nothing but this test,
    // or a latch already proven safe to leave directly.
    let head = f.blocks.at(p.head as usize);
    let exit = if tail {
        latch_exit
    } else if let (Term::Branch(_, t, e), [Inst::ICmp(..) | Inst::ICmpI(..)]) = (&head.term, head.insts) {
        let x = if members[*t as usize] { *e } else { *t };
        (!reads_temporary(x as usize, &|_| false)).then_some(x)
    } else {
        None
    };
    if let Some(x) = exit {
        let bounds = match (lt_guards.as_slice(), end_guards.as_slice(), zero_guards.as_slice()) {
            ([(iv, 0, n, _)], [], []) => Some((*iv, *n)),
            ([], [(iv, 0, n, 0)], []) if p.ivs.contains(iv) => Some((*iv, Bound::Reg(*n))),
            ([], [], [(len, 0)]) if counts.contains(len) => Some((*len, Bound::Imm(0))),
            _ => None,
        };
        if let Some((iv, n)) = bounds {
            if p.indexed_nonnull.is_empty() && p.invariant_guards.is_empty()
                && !matches!(n, Bound::Reg(r) if defined[r.0 as usize])
                && whole_groups(f, p.head, last, iv, n, (16 / sz) as u64) {
                return Some(Epilogue::Exit(x));
            }
        }
    }
    Some(if tail { Epilogue::TestLatch } else { Epilogue::Scalar })
}

/// Choose today's vector width and entry threshold; every legal plan has a shape.
fn cost(options: &relax_session::Options, p: &Plan<'_>) -> Shape {
    let shift = p.sz.trailing_zeros() as i64;
    // AVX2 (x64): 256-bit vectors (two per stream an iteration, then one, then a 128-bit one
    // when that many elements are left); a body with an op the back end has no 256-bit form of
    // takes two 128-bit vectors side by side, which pair256 may make one 256-bit vector
    let wide = wide_loops(options) && !p.loads.is_empty() && wide_body(options, p);
    // AVX-512: the main loop on 512-bit vectors when a run has that many elements, the 256-bit
    // loop's stages after it (and for a shorter run: no 512-bit register is touched)
    let (vec_cls, vec_bytes) = if wide && wide_512_loops(options) && wide_512_body(options, p) {
        (Cls::V512, 64)
    } else if wide { (Cls::V256, 32) } else { (Cls::V128, 16) };
    let use_cursors = options.target.starts_with("aarch64-") && p.kind != Lane::Byte;
    // (x64's byte loops pair where they are 256 bits wide)
    let byte_pair = p.kind == Lane::Byte && options.target.starts_with("aarch64-") && !relax_backend::stats::opt_off(options, "-vecunroll");
    let pair = !p.loads.is_empty() && (use_cursors || wide || byte_pair || (options.target.starts_with("x86_64-") && options.cpu.avx2 && p.kind != Lane::Byte));
    // Four independent chains hide reduction latency. Keep the live-vector budget
    // for dual reductions and for maps carrying a separate float index per chunk.
    let chunks = if options.target.starts_with("wasm32-") { 2 } else if !pair { 1 } else if p.sums.len() == 1 && p.wops.len() <= 12
        && !p.wops.iter().any(|w| matches!(w, WOp::Index(..))) { 4 } else { 2 };
    let compact = !p.sums.is_empty() && p.store.is_none() && int_reductions(options) && p.sums.iter().all(|s| matches!(s.1, Reduction::Integer(..)))
        && (p.kind == Lane::Byte || p.sums.iter().any(|s| matches!(s.1, Reduction::Integer(_, ty) if i64::from(ty.bits) < 8 * p.sz))
            || p.wops.iter().any(|w| matches!(w, WOp::Int(VX::ICmp(..), ..))));
    let (vec_cls, vec_bytes, chunks) = if !compact { (vec_cls, vec_bytes, chunks) } else if wide { (Cls::V256, 32, 1) } else { (Cls::V128, 16, 1) };
    Shape { chunks, use_cursors, span: vec_bytes * chunks as i64, lanes: vec_bytes / p.sz, shift, vec_cls, compact }
}

/// Whether widened value `k` is 0 in every lane whose loads are 0 (a masked iteration's lanes
/// past the end): loads, and sums, differences, products and selections of such values (an
/// integer product or AND needs one such factor; a float product both: 0 * inf is NaN).
fn zero_preserving(wops: &[WOp], k: usize) -> bool {
    let z = |x: usize| zero_preserving(wops, x);
    match wops[k] {
        WOp::Load(_) | WOp::Const(0) | WOp::Double(0) => true,
        WOp::Bin(VX::FAdd(..) | VX::FSub(..) | VX::FMul(..), a, b) => z(a) && z(b),
        WOp::Int(VX::Add(_) | VX::Sub(_) | VX::Or | VX::Xor, a, b) => z(a) && z(b),
        WOp::Int(VX::MulLo(_) | VX::And, a, b) => z(a) || z(b),
        WOp::Un(VX::FNeg(_) | VX::FAbs(_) | VX::Neg(_) | VX::Abs(_), a) | WOp::Same(a, _) => z(a),
        WOp::Fma(_, _, a, b, c) => z(a) && z(b) && z(c),
        WOp::Sel(_, a, b) => z(a) && z(b),
        _ => false,
    }
}

/// The lanes of one 128-bit partial of an integer reduction in a register, as its type has it.
fn integer_total(f: &mut Func, reduction: Reduction, sz: i64, v: VReg, out: &mut Vec<Inst>) -> VReg {
    let Reduction::Integer(op, ty) = reduction.combine() else { unreachable!("an integer reduction") };
    let [lo, hi, both] = std::array::from_fn(|_| f.vreg(Cls::I));
    out.push(Inst::VX(VX::Extract(VW::D, 0), lo, v, v));
    out.push(Inst::VX(VX::Extract(VW::D, 1), hi, v, v));
    out.push(Inst::IBin(op, U64_TY, both, lo, hi));
    let mut total = both;
    // the halves of the word into its low lane (a sum's carries leave upwards)
    for shift in [32, 16, 8].into_iter().filter(|s| s / 8 >= sz) {
        let (high, folded) = (f.vreg(Cls::I), f.vreg(Cls::I));
        out.push(Inst::IBinI(IOp::Shr, U64_TY, high, total, shift));
        out.push(Inst::IBin(op, U64_TY, folded, total, high));
        total = folded;
    }
    if sz < 8 || ty.bits < 64 {
        let cut = f.vreg(Cls::I);
        out.push(Inst::Conv(Conv::IntToInt(ty), cut, total));
        total = cut;
    }
    total
}

/// A reduction whose loop always runs the same few whole vectors (`chunks_exact(16)`'s blocks).
struct FixedRun {
    /// bytes each stream walks
    bytes: i64,
    vec_cls: Cls,
    /// where the loop goes on when it is done
    exit: u32,
}

/// Whether the loop of `p` is an integer reduction entered at one place, with its end a constant
/// number of bytes behind its start: at most sixteen vectors, filled whole.
fn fixed_run(options: &relax_session::Options, f: &Func, p: &Plan<'_>, epilogue: &Epilogue) -> Option<FixedRun> {
    // (`TestLatch` counts the latch's test from the iteration's entry: it runs until its pointer,
    // stepped, is at the end)
    let &[(start, 0, end, 0)] = &p.end_guards[..] else { return None };
    if p.store.is_some() || !p.sums.iter().all(|s| matches!(s.1, Reduction::Integer(..))) || !p.walkers.contains(&start)
        || !(p.zero_guards.is_empty() && p.lt_guards.is_empty() && p.counts.is_empty() && p.ivs.is_empty() && p.slots.is_empty())
        || !(p.narrowed.is_empty() && p.invariant_guards.is_empty() && p.ordered_bounds.is_empty() && p.indexed_nonnull.is_empty())
        || p.loads.is_empty() || p.loads.iter().any(|l| l.0.iv.is_some())
        || !p.wops.iter().all(|w| matches!(w, WOp::Load(_) | WOp::SumInput | WOp::SumUpdate(..) | WOp::Int(..) | WOp::Un(..) | WOp::Splat(_) | WOp::Const(_) | WOp::Double(_) | WOp::Same(..))) {
        return None;
    }
    let inside = |b: usize| p.members.get(b).copied().unwrap_or(false);
    let exit = match (epilogue, &f.blocks[p.last as usize].term) {
        (Epilogue::TestLatch, Term::Branch(_, t, e)) => if inside(*t as usize) { *e } else { *t },
        _ => return None,
    };
    let entries = |b: u32| -> Option<u32> {
        let mut from = (0..f.blocks.len()).filter(|&x| !(b == p.head && inside(x)) && f.blocks[x].term.succs(&f.ops).any(|s| s == b));
        let one = from.next()?;
        (b != 0 && from.next().is_none()).then_some(one as u32)
    };
    let defines = |i: &Inst, v: VReg| { let mut d = false; for_defs(&f.ops, i, |x| d |= x == v); d };
    if f.blocks.iter().flat_map(|b| b.insts).filter(|i| defines(i, end)).count() != 1 { return None; }
    let widest = if !(wide_loops(options) && wide_body(options, p)) { 16 } else if wide_512_loops(options) && wide_512_body(options, p) { 64 } else { 32 };
    let mut b = p.head;
    for _ in 0..4 {
        b = entries(b)?;
        let insts = f.blocks.insts(b as usize);
        let Some(at) = insts.iter().rposition(|i| defines(i, start)) else { continue };
        let Inst::Mov(_, from) = insts[at] else { return None };
        let made = insts.iter().position(|i| defines(i, end))?;
        let Inst::IBinI(IOp::Add, it, _, base, bytes) = insts[made] else { return None };
        let between = &insts[at.min(made) + 1..at.max(made)];
        if it.bits != 64 || !(base == from || base == start && made > at) || between.iter().any(|i| defines(i, base) || defines(i, from)) { return None; }
        let (vec_cls, width) = [(Cls::V512, 64), (Cls::V256, 32), (Cls::V128, 16)].into_iter()
            .find(|&(_, w)| w <= widest && bytes % w == 0)?;
        return (width..=16 * width).contains(&bytes).then_some(FixedRun { bytes, vec_cls, exit });
    }
    None
}

/// The run as straight-line vector code in place of the loop: two vectors of each stream at a
/// time, the results joined pairwise. A constant shift all lanes of an `|`, `&` or `^` take is
/// taken once, by the joined vector. Splats go in front of the loop around it when there is one.
fn emit_fixed_run(f: &mut Func, p: &Plan<'_>, run: FixedRun, loops: &[(u32, Vec<bool>)]) {
    let FixedRun { bytes, vec_cls, exit } = run;
    let width = match vec_cls { Cls::V512 => 64, Cls::V256 => 32, _ => 16 };
    let lane = if p.sz == 8 { VW::D } else { VW::S };
    let inside = |b: usize| p.members.get(b).copied().unwrap_or(false);
    let mut out = Vec::new();
    let mut inv: Vec<Option<VReg>> = vec![None; p.wops.len()];
    let mut splats = Vec::new();
    for (k, w) in p.wops.iter().enumerate() {
        let made = p.wops[..k].iter().position(|x| match (*x, *w) {
            (WOp::Splat(a), WOp::Splat(b)) => a == b,
            (WOp::Const(a), WOp::Const(b)) => a == b,
            (WOp::Double(a), WOp::Double(b)) => a == b,
            _ => false,
        });
        if let Some(j) = made { inv[k] = inv[j]; continue; }
        let v = VReg(f.vregs.len() as u32);
        match *w {
            WOp::Splat(r) => {
                f.vreg(vec_cls);
                splats.push(match p.sz { 1 => Inst::VX(VX::Splat(VW::B), v, r, r), 8 => Inst::VX(VX::Splat(VW::D), v, r, r), _ => Inst::VSplat(v, r) });
            }
            WOp::Const(c) => { f.vreg(vec_cls); splats.push(Inst::VConst(v, c)); }
            WOp::Double(c) => {
                f.vreg(vec_cls);
                if c as u32 == (c >> 32) as u32 { splats.push(Inst::VConst(v, c as u32)); } else {
                    let bits = f.vreg(Cls::I);
                    splats.extend([Inst::Iconst(bits, c as i64), Inst::VX(VX::Splat(VW::D), v, bits, bits)]);
                }
            }
            _ => continue,
        }
        inv[k] = Some(v);
    }
    // a shift only the sums read is made once, by the joined vector
    let bitwise = |id: usize| matches!(p.sums[id].1, Reduction::Integer(IOp::And | IOp::Or | IOp::Xor, _));
    let late: Vec<bool> = p.wops.iter().enumerate().map(|(k, w)| matches!(w, WOp::Un(VX::ShrUI(..) | VX::ShlI(..), _)) && p.wops.iter().all(|w| match *w {
        WOp::SumUpdate(id, x) => x != k || bitwise(id),
        WOp::Int(_, a, b) => a != k && b != k,
        WOp::Un(_, a) | WOp::Same(a, _) => a != k,
        _ => true,
    })).collect();
    // per sum and shift its vectors, joined like the digits of a counter: (vectors joined, value)
    let mut parts: Vec<(usize, Option<VX>, Vec<(usize, VReg)>)> = Vec::new();
    let count = (bytes / width) as usize;
    for first in (0..count).step_by(2) {
        let n = 2.min(count - first);
        let mut vectors: Vec<Vec<VReg>> = Vec::with_capacity(p.wops.len());
        for (k, w) in p.wops.iter().enumerate() {
            if let Some(v) = inv[k] { vectors.push(vec![v; n]); continue; }
            if let WOp::SumUpdate(id, x) = *w {
                let op = p.sums[id].1.combine().vector(lane, false);
                let (shift, x) = match p.wops[x] {
                    WOp::Un(s, y) if late[x] => (Some(s), y),
                    _ => (None, x),
                };
                let at = parts.iter().position(|q| q.0 == id && q.1 == shift).unwrap_or_else(|| { parts.push((id, shift, Vec::new())); parts.len() - 1 });
                for &v in &vectors[x] {
                    let mut one = (1, v);
                    while let Some(last) = parts[at].2.pop_if(|l| l.0 == one.0) {
                        let joined = f.vreg(vec_cls);
                        out.push(Inst::VX(op, joined, last.1, one.1));
                        one = (2 * one.0, joined);
                    }
                    parts[at].2.push(one);
                }
            }
            if late[k] || matches!(w, WOp::SumInput | WOp::SumUpdate(..)) { vectors.push(Vec::new()); continue; }
            let vs: Vec<VReg> = (0..n).map(|_| f.vreg(vec_cls)).collect();
            for (h, &v) in vs.iter().enumerate() {
                out.push(match *w {
                    WOp::Load(st) => Inst::VLoad(v, st.root, (st.disp + width * (first + h) as i64) as i32),
                    WOp::Int(op, a, b) => Inst::VX(op, v, vectors[a][h], vectors[b][h]),
                    WOp::Un(op, a) => Inst::VX(op, v, vectors[a][h], vectors[a][h]),
                    WOp::Same(a, _) => Inst::Mov(v, vectors[a][h]),
                    _ => unreachable!("an integer reduction's operation"),
                });
            }
            vectors.push(vs);
        }
    }
    for (id, &(scalar, reduction)) in p.sums.iter().enumerate() {
        let op = reduction.combine().vector(lane, false);
        let mut whole: Option<VReg> = None;
        for (_, shift, vs) in parts.iter().filter(|q| q.0 == id) {
            let join = |f: &mut Func, out: &mut Vec<Inst>, cls: Cls, a: VReg, b: VReg| { let d = f.vreg(cls); out.push(Inst::VX(op, d, a, b)); d };
            let mut v = vs[vs.len() - 1].1;
            for &(_, x) in vs[..vs.len() - 1].iter().rev() { v = join(f, &mut out, vec_cls, x, v); }
            let mut cls = vec_cls;
            while cls != Cls::V128 {
                cls = if cls == Cls::V512 { Cls::V256 } else { Cls::V128 };
                let (lo, hi) = (f.vreg(cls), f.vreg(cls));
                out.extend([Inst::VX(VX::Half(false), lo, v, v), Inst::VX(VX::Half(true), hi, v, v)]);
                v = join(f, &mut out, cls, lo, hi);
            }
            if let Some(shift) = *shift {
                let d = f.vreg(Cls::V128);
                out.push(Inst::VX(shift, d, v, v));
                v = d;
            }
            whole = Some(match whole { Some(w) => join(f, &mut out, Cls::V128, w, v), None => v });
        }
        let total = integer_total(f, reduction, p.sz, whole.expect("a sum has an update"), &mut out);
        let Reduction::Integer(update, ty) = reduction else { unreachable!("an integer reduction") };
        // the exact update: what the lanes added up is taken off for a difference
        out.push(Inst::IBin(update, ty, scalar, scalar, total));
    }
    for &w in &p.walkers { out.push(Inst::IBinI(IOp::Add, U64_TY, w, w, bytes)); }

    let pos = f.blocks.term_pos(p.head as usize);
    let made = f.blocks.len() as u32;
    // the loop around this one, entered by one block and defining none of the splatted values
    let around = loops.iter().find(|(h, m)| *h != p.head && m.get(p.head as usize) == Some(&true)).and_then(|(h, m)| {
        let body = |b: usize| m.get(b).copied().unwrap_or(b >= m.len());
        let mut from = (0..f.blocks.len()).filter(|&b| !body(b) && f.blocks[b].term.succs(&f.ops).any(|s| s == *h));
        let front = from.next().filter(|_| from.next().is_none())?;
        let mut free = matches!(f.blocks[front].term, Term::Jump(_) | Term::Branch(..));
        for (_, b) in f.blocks.iter().enumerate().filter(|(b, _)| body(*b)) {
            for i in b.insts {
                free &= !matches!(i, any_call!());
                for_defs(&f.ops, i, |d| free &= !p.wops.iter().any(|w| matches!(*w, WOp::Splat(r) if r == d)));
            }
        }
        free.then_some((front, *h))
    });
    let splats = match around {
        Some((front, h)) => {
            f.blocks[front].term.map_succs(&mut f.ops, |s| if s == h { made + 1 } else { s });
            Some(BlockBuf { pos: vec![pos; splats.len()], insts: splats, term: Term::Jump(h), term_pos: pos, count: -1.0 })
        }
        None => { out.splice(0..0, splats); None }
    };
    for bi in 0..f.blocks.len() {
        if inside(bi) || !f.blocks[bi].term.succs(&f.ops).any(|s| s == p.head) { continue; }
        // its test for an empty run: this one never is
        let (start, end) = (p.end_guards[0].0, p.end_guards[0].2);
        let b = f.blocks.at(bi);
        let tested = matches!((&b.term, b.insts.last()), (&Term::Branch(c, t, e), Some(&Inst::ICmp(cond, _, d, x, y)))
            if d == c && (x, y) == (start, end) && (cond == Cond::Ne && t == p.head || cond == Cond::Eq && e == p.head));
        if !tested {
            f.blocks[bi].term.map_succs(&mut f.ops, |s| if s == p.head { made } else { s });
            continue;
        }
        let Term::Branch(c, ..) = std::mem::replace(&mut f.blocks[bi].term, Term::Jump(made)) else { unreachable!("tested") };
        let mut read = false;
        for (_, b) in f.blocks.iter().enumerate().filter(|(b, _)| !inside(*b)) {
            b.insts.iter().for_each(|i| for_uses(&f.ops, i, |u| read |= u == c));
            let mut uses = Vec::new();
            relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut uses);
            read |= uses.contains(&c);
        }
        if !read {
            let mut b = f.blocks.at_mut(bi);
            b.pop();
        }
    }
    f.blocks.push(BlockBuf { pos: vec![pos; out.len()], insts: out, term: Term::Jump(exit), term_pos: pos, count: -1.0 });
    f.blocks.extend(splats);
    relax_backend::remark::loop_done();
}

/// Build the guards and vector blocks, preserving scalar allocation and block order.
fn emit(options: &relax_session::Options, f: &mut Func, p: Plan<'_>, epilogue: Epilogue, shape: Shape) {
    let Plan { head, members, slots, sv, loads, mut store, sums, row, wops, ordered_bounds, narrowed, invariant_guards, indexed_nonnull,
        zero_guards, end_guards, lt_guards, last, sz, counts, walkers, ivs, .. } = p;
    let wasm32 = options.target.starts_with("wasm32-");
    let resume = if let Epilogue::Exit(exit) = epilogue { exit } else { head };
    let Shape { chunks, use_cursors, span, lanes, shift, vec_cls, compact } = shape;
    // a 256-bit loop's last vector may be a 128-bit one: entry takes that many elements (a
    // 512-bit main loop is the first stage of one)
    let wide = matches!(vec_cls, Cls::V256 | Cls::V512);
    let v512 = vec_cls == Cls::V512;
    let narrow = 16 / sz;
    // x64 AVX-512 (RELAX_OPT=-vmask: off): the elements the vector loops leave, fewer than a
    // 128-bit vector's, and a whole run that short, take one masked 128-bit iteration (lanes past
    // them load 0 and touch no memory; no vector operation traps) instead of the scalar loop. Not
    // with a per-lane index, and a sum only when the lanes past the end add nothing: an update
    // of zero identity that is 0 where its inputs are.
    let lane_w = match sz { 1 => VW::B, 4 => VW::S, _ => VW::D };
    let masked = !compact && resume == head && options.target.starts_with("x86_64-") && !options.no_codegen && !relax_backend::stats::opt_off(options, "-vmask")
        && relax_backend::legal::vmask_native(options, lane_w)
        && !wops.iter().any(|w| matches!(w, WOp::Index(..)))
        && sums.iter().enumerate().all(|(id, &(_, r))| !r.extremum() && r.identity_bits() == 0 && wops.iter().all(|w| match *w {
            WOp::SumUpdate(i, x) if i == id => zero_preserving(&wops, x),
            WOp::SumFma(i, _, a, b) if i == id => zero_preserving(&wops, a) && zero_preserving(&wops, b),
            _ => true,
        }));
    let least = if masked { 1 } else if wide && !compact { narrow } else { lanes };
    // entry: one guard's run length against a vector's elements, so a short run (the common
    // entry of a loop over a few elements) goes to the scalar loop after two instructions;
    // guard: every check (any one failing also leaves for the scalar loop); then the vector loop
    let entry = f.blocks.len() as u32;
    let guard = entry + 1;
    let pos = f.blocks.term_pos(head as usize);
    let mut pre = Vec::new();
    let long = f.vreg(Cls::I);
    if let Some(&(p, oa, e, _)) = end_guards.first() {
        // bytes (an index: elements) left to `e`, `oa` of them ahead of the entry value
        let step = if walkers.contains(&p) { sz } else { 1 };
        let left = f.vreg(Cls::I);
        pre.push(Inst::IBin(IOp::Sub, U64_TY, left, e, p));
        pre.push(Inst::ICmpI(Cond::Ge, false, long, left, (least + oa / step) * step));
    } else if let Some(&(c, o)) = zero_guards.iter().find(|g| counts.contains(&g.0)) {
        pre.push(Inst::ICmpI(Cond::Ge, false, long, c, least + (-o).max(0)));
    } else if let Some(&(iv, o, nb, _)) = lt_guards.first() {
        let n = match nb {
            Bound::Reg(r) => r,
            Bound::Imm(k) => {
                let n = f.vreg(Cls::I);
                pre.push(Inst::Iconst(n, k));
                n
            }
        };
        let left = f.vreg(Cls::I);
        pre.push(Inst::IBin(IOp::Sub, U64_TY, left, n, iv));
        pre.push(Inst::ICmpI(Cond::Ge, false, long, left, least + o.max(0)));
    } else {
        pre.push(Inst::Iconst(long, 1));
    }
    let trip = f.vreg(Cls::I);
    let mut init = vec![Inst::Iconst(trip, -1)];
    let min_into = |f: &mut Func, init: &mut Vec<Inst>, trip: VReg, c: VReg| {
        let less = f.vreg(Cls::I);
        init.push(Inst::ICmp(Cond::Lt, false, less, c, trip));
        init.push(Inst::Sel(trip, less, c, trip));
    };
    let ok = f.vreg(Cls::I);
    init.push(Inst::Iconst(ok, 1));
    // `ok &= cond` for a compare of `a` with a constant / register
    let and_ok = |f: &mut Func, init: &mut Vec<Inst>, ok: VReg, i: Inst| {
        let _ = f;
        let (Inst::ICmp(_, _, c, ..) | Inst::ICmpI(_, _, c, ..)) = i else { unreachable!() };
        init.push(i);
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, c));
    };
    for &(lo, hi) in &ordered_bounds {
        let ordered = f.vreg(Cls::I);
        init.push(Inst::FCmp(Cond::Le, sz == 8, ordered, lo, hi));
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, ordered));
    }
    for &(v, ty) in &narrowed {
        let (held, alike) = (f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::Conv(Conv::IntToInt(ty), held, v));
        and_ok(f, &mut init, ok, Inst::ICmp(Cond::Eq, false, alike, held, v));
    }
    for &(c, on_true) in &invariant_guards {
        let pass = f.vreg(Cls::I);
        init.push(Inst::ICmpI(if on_true { Cond::Ne } else { Cond::Eq }, false, pass, c, 0));
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, pass));
    }
    // a counter tested after `-o` steps must have them to give
    for &(c, o) in &zero_guards {
        if !counts.contains(&c) { continue; }
        if o < 0 {
            let (enough, left) = (f.vreg(Cls::I), f.vreg(Cls::I));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, c, -o));
            init.push(Inst::IBinI(IOp::Add, U64_TY, left, c, o));
            min_into(f, &mut init, trip, left);
        } else {
            min_into(f, &mut init, trip, c);
        }
    }
    // a pointer or index that reaches its end in whole elements (the scalar guard is `==`),
    // `oa` bytes (elements for an index) ahead of its entry value
    for &(p, oa, e, _) in &end_guards {
        let (step, sh) = if walkers.contains(&p) { (sz, shift) } else { (1, 0) };
        let (diff, cnt, rem, left) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (ord, aligned, enough) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::IBin(IOp::Sub, U64_TY, diff, e, p));
        and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, ord, p, e));
        if step > 1 {
            init.push(Inst::IBinI(IOp::And, U64_TY, rem, diff, step - 1));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Eq, false, aligned, rem, 0));
            init.push(Inst::IBinI(IOp::Shr, U64_TY, cnt, diff, sh));
        } else {
            init.push(Inst::Mov(cnt, diff));
        }
        let ahead = oa / step;
        if ahead > 0 {
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, cnt, ahead));
            init.push(Inst::IBinI(IOp::Sub, U64_TY, left, cnt, ahead));
            min_into(f, &mut init, trip, left);
        } else {
            min_into(f, &mut init, trip, cnt);
        }
    }
    // an index below its bound: the loop goes on for `bound - index - o` more elements
    for &(iv, o, nb, signed) in &lt_guards {
        let n = match nb {
            Bound::Reg(r) => r,
            Bound::Imm(k) => {
                let n = f.vreg(Cls::I);
                init.push(Inst::Iconst(n, k));
                n
            }
        };
        let (ord, avail, enough, left) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        if wasm32 {
            let fits = f.vreg(Cls::I);
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Le, false, fits, n, u32::MAX as i64));
        }
        if signed {
            // both non-negative: the signed order is the unsigned one
            let (any, hi, pos0) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            init.push(Inst::IBin(IOp::Or, U64_TY, any, iv, n));
            init.push(Inst::IBinI(IOp::Shr, U64_TY, hi, any, 63));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Eq, false, pos0, hi, 0));
        }
        and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, ord, iv, n));
        init.push(Inst::IBin(IOp::Sub, U64_TY, avail, n, iv));
        if o > 0 {
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, avail, o));
            init.push(Inst::IBinI(IOp::Sub, U64_TY, left, avail, o));
            min_into(f, &mut init, trip, left);
        } else {
            min_into(f, &mut init, trip, avail);
        }
    }
    // A pointer guard may stop at zero. Cap the fast run before any pointer
    // wraps, even for RIR not originating from Rust's in-bounds pointer add (also a pointer
    // tested `o` bytes ahead of its entry value).
    for &p in &walkers {
        let ahead = zero_guards.iter().filter(|g| g.0 == p).map(|g| g.1).max().unwrap_or(0);
        let (until_zero, elems) = (f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::INeg(U64_TY, until_zero, p));
        let from = if ahead > 0 {
            let (enough, left) = (f.vreg(Cls::I), f.vreg(Cls::I));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, until_zero, ahead));
            init.push(Inst::IBinI(IOp::Sub, U64_TY, left, until_zero, ahead));
            left
        } else {
            until_zero
        };
        if sz > 1 {
            init.push(Inst::IBinI(IOp::Shr, U64_TY, elems, from, shift));
        } else {
            init.push(Inst::Mov(elems, from));
        }
        // A shorter pointer-limited run might require a scalar remainder.
        // When jumping straight to the exit, require the entire run to fit.
        if resume == head {
            min_into(f, &mut init, trip, elems);
        } else {
            let fits = f.vreg(Cls::I);
            and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, fits, trip, elems));
        }
    }
    // Factor an invariant row index into the destination base once, in modular
    // byte arithmetic. Only the original scalar loop observes the unadjusted base.
    if let (Some(bias), Some((dst, _))) = (row, &mut store) {
        let (bytes, base) = (f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::IBinI(IOp::Shl, U64_TY, bytes, bias, i64::from(dst.sh)));
        init.push(Inst::IBin(IOp::Add, U64_TY, base, dst.root, bytes));
        dst.root = base;
    }
    // the address of each stream's first element
    let mut eff: Vec<(Stream, VReg)> = Vec::new();
    let mut eff_scaled: Vec<(VReg, u8, VReg)> = Vec::new();
    let mut eff_of = |f: &mut Func, init: &mut Vec<Inst>, st: Stream| -> VReg {
        if let Some(e) = eff.iter().find(|e| e.0 == st) {
            return e.1;
        }
        let mut a = st.root;
        if let Some(iv) = st.iv {
            let t = match eff_scaled.iter().find(|x| x.0 == iv && x.1 == st.sh) {
                Some(x) => x.2,
                None if st.sh == 0 => iv,
                None => {
                    let t = f.vreg(Cls::I);
                    init.push(Inst::IBinI(IOp::Shl, U64_TY, t, iv, st.sh as i64));
                    eff_scaled.push((iv, st.sh, t));
                    t
                }
            };
            let u = f.vreg(Cls::I);
            init.push(Inst::IBin(IOp::Add, U64_TY, u, st.root, t));
            a = u;
        }
        if st.disp != 0 {
            let u = f.vreg(Cls::I);
            init.push(Inst::IBinI(IOp::Add, U64_TY, u, a, st.disp));
            a = u;
        }
        if wasm32 {
            let (start, end, room, count, fits) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            init.push(Inst::Conv(Conv::IntToInt(U32), start, a));
            init.push(Inst::Iconst(end, 1 << 32));
            init.push(Inst::IBin(IOp::Sub, U64_TY, room, end, start));
            init.push(Inst::IBinI(IOp::Shr, U64_TY, count, room, shift));
            and_ok(f, init, ok, Inst::ICmp(Cond::Le, false, fits, trip, count));
            a = start;
        }
        eff.push((st, a));
        a
    };
    if wasm32 {
        for st in loads.iter().map(|x| x.0).chain(store.map(|s| s.0)) {
            eff_of(f, &mut init, st);
        }
    }
    // The stream increments by precisely one element on every scalar iteration.
    // Run at most the full elements before unsigned address wrap. At zero the
    // cap is zero, so the original iterator can leave without loading or storing.
    for &stream in &indexed_nonnull {
        let start = eff_of(f, &mut init, stream);
        if wasm32 {
            let nonnull = f.vreg(Cls::I);
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ne, false, nonnull, start, 0));
            continue;
        }
        let remaining = f.vreg(Cls::I);
        init.push(Inst::INeg(U64_TY, remaining, start));
        init.push(Inst::IBinI(IOp::Shr, U64_TY, remaining, remaining, shift));
        min_into(f, &mut init, trip, remaining);
    }
    let enough = f.vreg(Cls::I);
    and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, trip, least));
    // A store into a private stack slot and a load from any other pointer (or a load from
    // one and a store elsewhere) never overlap: no check between them
    let private = (store.is_some() && !loads.is_empty()).then(|| private_slots(f)).flatten();
    let apart = |a: VReg, b: VReg| private.as_ref().is_some_and(|(der, private)| {
        let of = |v: VReg| der.get(v.0 as usize).copied().unwrap_or(u32::MAX);
        let (x, y) = (of(a), of(b));
        x != y && [x, y].iter().any(|&s| s < u32::MAX - 1 && private[s as usize])
    });
    for l in loads.iter().map(|x| x.0) {
        let Some((dst, _)) = store else { break };
        if l == dst || apart(l.root, dst.root) { continue; }
        let d_eff = eff_of(f, &mut init, dst);
        let s_eff = eff_of(f, &mut init, l);
        let (distance, far, same, safe) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        // Only forward dependencies matter: loads precede the store and a
        // destination behind the source cannot overwrite a later input.
        init.push(Inst::IBin(IOp::Sub, U64_TY, distance, d_eff, s_eff));
        init.push(Inst::ICmpI(Cond::Ge, false, far, distance, span));
        init.push(Inst::ICmp(Cond::Eq, false, same, d_eff, s_eff));
        init.push(Inst::IBin(IOp::Or, U64_TY, safe, far, same));
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, safe));
    }
    // AArch64 paired Q loads/stores need one base with two immediate offsets.
    // Each indexed stream advances one element per scalar iteration (checked by plan).
    let mut cursors = Vec::new();
    if use_cursors {
        for st in loads.iter().map(|x| x.0).chain(store.map(|s| s.0)) {
            let base = Stream { disp: 0, ..st };
            if st.iv.is_some() && !cursors.iter().any(|&(s, _)| s == base) {
                let start = eff_of(f, &mut init, base);
                let cursor = f.vreg(Cls::I);
                init.push(Inst::Mov(cursor, start));
                cursors.push((base, cursor));
            }
        }
    }
    // the invariant scalars and constants in every lane, made in `at`: each goes into a vector
    // once, however many operations read it (each copy would hold a register across the loop)
    let invariants = |f: &mut Func, at: &mut Vec<Inst>, cls: Cls| -> Vec<Option<VReg>> {
        let mut inv: Vec<Option<VReg>> = vec![None; wops.len()];
        for (k, w) in wops.iter().enumerate() {
            let made = match *w {
                WOp::Splat(r) => wops[..k].iter().position(|x| matches!(*x, WOp::Splat(q) if q == r)),
                WOp::Double(c) => wops[..k].iter().position(|x| matches!(*x, WOp::Double(d) if d == c)),
                WOp::Const(c) => wops[..k].iter().position(|x| matches!(*x, WOp::Const(d) if d == c)),
                _ => continue,
            };
            inv[k] = Some(match made {
                Some(j) => inv[j].expect("made before"),
                None => {
                    let v = f.vreg(cls);
                    let splat = match *w {
                        WOp::Double(_) | WOp::Splat(_) if sz == 8 => {
                            let bits = f.vreg(Cls::I);
                            let src = match *w {
                                WOp::Double(c) => Inst::Iconst(bits, c as i64),
                                WOp::Splat(r) if f.cls(r) == Cls::I => Inst::Mov(bits, r),
                                WOp::Splat(r) => Inst::Conv(Conv::FToBits(true), bits, r),
                                _ => unreachable!(),
                            };
                            at.push(src);
                            Inst::VX(VX::Splat(VW::D), v, bits, bits)
                        }
                        WOp::Splat(r) if sz == 1 => Inst::VX(VX::Splat(VW::B), v, r, r),
                        WOp::Splat(r) => Inst::VSplat(v, r),
                        WOp::Const(c) => Inst::VConst(v, c),
                        _ => unreachable!(),
                    };
                    at.push(splat);
                    v
                }
            });
        }
        inv
    };
    // An exact integer progression can also be stepped in floating point. Check the
    // converted type and mantissa before making any floats. Leave headroom for the
    // unused high lanes of the last update (also for a pair with only one vector left).
    let arm = options.target.starts_with("aarch64-");
    // A numeric seed in every lane ignores an unordered sample with
    // x86 MIN/MAX(sample, accumulator). A NaN seed takes the original loop.
    for &(seed, reduction) in &sums {
        if reduction.extremum() {
            let ordered = f.vreg(Cls::I);
            init.push(Inst::FCmp(Cond::Eq, sz == 8, ordered, seed, seed));
            init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, ordered));
        }
    }
    // the sums' `n` partial vectors of class `cls` each, made in `at`
    let partials_of = |f: &mut Func, at: &mut Vec<Inst>, cls: Cls, n: usize| -> Vec<Vec<VReg>> {
        sums.iter().map(|&(seed, reduction)| {
            let first = f.vreg(cls);
            if reduction.extremum() {
                if sz == 8 {
                    let bits = f.vreg(Cls::I);
                    at.push(Inst::Conv(Conv::FToBits(true), bits, seed));
                    at.push(Inst::VX(VX::Splat(VW::D), first, bits, bits));
                } else { at.push(Inst::VSplat(first, seed)); }
            } else { at.push(Inst::VConst(first, reduction.identity_bits())); }
            let mut parts = vec![first];
            for _ in 1..n {
                let other = f.vreg(cls);
                at.push(if reduction.extremum() { Inst::Mov(other, first) } else { Inst::VConst(other, reduction.identity_bits()) });
                parts.push(other);
            }
            parts
        }).collect()
    };
    // 512 bits: the main loop's partials and invariants are made where a run is known to have a
    // 512-bit vector's elements (`pre512`); the 256-bit stages after it keep one partial each
    let mut pre512 = Vec::new();
    let (partials, partials256) = if v512 {
        (partials_of(f, &mut pre512, vec_cls, chunks), partials_of(f, &mut init, Cls::V256, 1))
    } else {
        (partials_of(f, &mut init, vec_cls, chunks), Vec::new())
    };
    let step = chunks as i64 * lanes;
    let mut index_init = Vec::new();
    let mut indices = Vec::new();
    let mut increment = None;
    for (k, w) in wops.iter().enumerate() {
        let WOp::Index(iv, off, it) = *w else { continue };
        let double = sz == 8;
        let exact = if double { 1u64 << 52 } else { 1u64 << 24 };
        let int_max = u64::MAX >> (64 - it.bits + u8::from(it.signed));
        let limit = exact.min(int_max) as i64 - (step - 1);
        // Avoid overflow even for an offset near i64::MAX. Both comparisons
        // are unsigned: negative starts and wrapped endpoints take the scalar loop.
        if off > limit {
            init.push(Inst::Iconst(ok, 0));
        } else {
            let last = limit - off;
            if !lt_guards.iter().any(|&(r, _, bound, _)| r == iv && matches!(bound, Bound::Imm(n) if (0..=last).contains(&n))) {
                let (in_range, upper, left, fits) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Le, false, in_range, iv, last));
                init.push(Inst::Iconst(upper, last));
                init.push(Inst::IBin(IOp::Sub, U64_TY, left, upper, iv));
                and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, fits, trip, left));
            }
        }
        let mut values = Vec::new();
        for h in 0..chunks {
            let mut v = f.vreg(Cls::V128);
            for lane in 0..lanes {
                let delta = off.wrapping_add(h as i64 * lanes + lane);
                let idx = if delta == 0 { iv } else {
                    let idx = f.vreg(Cls::I);
                    index_init.push(Inst::IBinI(IOp::Add, U64_TY, idx, iv, delta));
                    idx
                };
                let x = f.vreg(if double { Cls::F64 } else { Cls::F32 });
                // The guarded integers fit in a signed word even for an unsigned source.
                index_init.push(Inst::Conv(Conv::IntToF(I64, double), x, idx));
                let out = if lane == 0 { v } else { f.vreg(Cls::V128) };
                if double {
                    let bits = f.vreg(Cls::I);
                    index_init.push(Inst::Conv(Conv::FToBits(true), bits, x));
                    index_init.push(if lane == 0 { Inst::VX(VX::FromLo64, out, bits, bits) }
                        else { Inst::VX(VX::Insert(VW::D, 1), out, v, bits) });
                } else {
                    index_init.push(if lane == 0 { Inst::VSplat(out, x) }
                        else { Inst::VInsert(out, v, lane as u8, x) });
                }
                v = out;
            }
            values.push(v);
        }
        if indices.is_empty() { indices.resize(wops.len(), None); }
        indices[k] = Some(values);
        increment.get_or_insert_with(|| {
            let inc = f.vreg(Cls::V128);
            if double {
                let bits = f.vreg(Cls::I);
                index_init.push(Inst::Iconst(bits, (step as f64).to_bits() as i64));
                index_init.push(Inst::VX(VX::Splat(VW::D), inc, bits, bits));
            } else {
                index_init.push(Inst::VConst(inc, (step as f32).to_bits()));
            }
            inc
        });
    }
    // a vector iteration of `n` vectors of class `cls` per stream (the n vectors of a value made
    // one after another, each operation's in a row) over the invariants `inv` (None: its own,
    // made first) and the sums' accumulators `accs`, stepping the streams by as many elements;
    // per iteration the addresses of the indexed streams. `mask` (mask, count): one vector whose
    // loads and store reach only the first `count` elements, the lanes of `mask`, stepping by
    // `count`
    let iteration = |f: &mut Func, n: usize, inv: Option<&[Option<VReg>]>, cls: Cls, accs: &[Vec<VReg>], mask: Option<(VReg, VReg)>| -> Vec<Inst> {
        let bytes = match cls {
            Cls::V512 => 64,
            Cls::V256 => 32,
            _ => 16,
        };
        let lanes = bytes / sz;
        let mut wide = Vec::new();
        let own;
        let inv = match inv {
            Some(inv) => inv,
            None => {
                own = invariants(f, &mut wide, cls);
                &own
            }
        };
        let mut scaled: Vec<(VReg, u8, VReg)> = Vec::new();
        let mut bases: Vec<(VReg, VReg, u8, VReg)> = Vec::new();
        let mut addr_of = |f: &mut Func, wide: &mut Vec<Inst>, st: Stream| -> VReg {
            let Some(iv) = st.iv else { return st.root };
            if let Some(&(_, cursor)) = cursors.iter().find(|(base, _)| *base == Stream { disp: 0, ..st }) {
                return cursor;
            }
            if let Some(b) = bases.iter().find(|b| b.0 == st.root && b.1 == iv && b.2 == st.sh) {
                return b.3;
            }
            let t = match scaled.iter().find(|x| x.0 == iv && x.1 == st.sh) {
                Some(x) => x.2,
                None if st.sh == 0 => iv,
                None => {
                    let t = f.vreg(Cls::I);
                    wide.push(Inst::IBinI(IOp::Shl, U64_TY, t, iv, st.sh as i64));
                    scaled.push((iv, st.sh, t));
                    t
                }
            };
            let u = f.vreg(Cls::I);
            wide.push(Inst::IBin(IOp::Add, U64_TY, u, st.root, t));
            bases.push((st.root, iv, st.sh, u));
            u
        };
        let mut vectors: Vec<Vec<VReg>> = Vec::new();
        for (k, w) in wops.iter().enumerate() {
            if let Some(v) = inv[k] {
                vectors.push(vec![v; n]);
                continue;
            }
            if let Some(Some(values)) = indices.get(k) {
                vectors.push(values[..n].to_vec());
                continue;
            }
            if let WOp::SumFma(id, np, a, b) = *w {
                for (h, &acc) in accs[id][..n].iter().enumerate() {
                    wide.push(Inst::VFma(np, false, false, sz == 8, acc, vectors[a][h], vectors[b][h], acc));
                }
                vectors.push(Vec::new());
                continue;
            }
            if let WOp::SumUpdate(id, expr) = *w {
                let width = if sz == 8 { VW::D } else { VW::S };
                let reduction = sums[id].1;
                let op = reduction.vector(width, arm);
                for (h, &acc) in accs[id][..n].iter().enumerate() {
                    let x = vectors[expr][h];
                    let (a, b) = if reduction.extremum() { (x, acc) } else { (acc, x) };
                    wide.push(Inst::VX(op, acc, a, b));
                }
                vectors.push(Vec::new());
                continue;
            }
            if matches!(w, WOp::SumInput) { vectors.push(Vec::new()); continue; }
            let vs: Vec<VReg> = (0..n).map(|_| f.vreg(cls)).collect();
            for (h, &v) in vs.iter().enumerate() {
                match *w {
                    WOp::Load(st) => {
                        let a = addr_of(f, &mut wide, st);
                        let off = (st.disp + bytes * h as i64) as i32;
                        wide.push(match mask {
                            Some((m, _)) => Inst::VMaskLoad(v, a, off, lane_w, m),
                            None => Inst::VLoad(v, a, off),
                        });
                    }
                    WOp::Fma(np, na, a, b, c) => wide.push(Inst::VFma(np, na, false, sz == 8, v, vectors[a][h], vectors[b][h], vectors[c][h])),
                    WOp::Bin(o, a, b2) | WOp::Int(o, a, b2) => wide.push(Inst::VX(o, v, vectors[a][h], vectors[b2][h])),
                    WOp::Un(o, a) => wide.push(Inst::VX(o, v, vectors[a][h], vectors[a][h])),
                    WOp::Sel(m, a, b2) => wide.push(Inst::VSel(v, vectors[m][h], vectors[a][h], vectors[b2][h])),
                    WOp::Same(a, _) => wide.push(Inst::Mov(v, vectors[a][h])),
                    WOp::Splat(_) | WOp::Const(_) | WOp::Double(_) | WOp::Index(..) | WOp::SumInput | WOp::SumUpdate(..) | WOp::SumFma(..) => unreachable!("handled above"),
                }
            }
            vectors.push(vs);
        }
        if let Some((dst, value)) = store {
            let a = addr_of(f, &mut wide, dst);
            for h in 0..n {
                let off = (dst.disp + bytes * h as i64) as i32;
                wide.push(match mask {
                    Some((m, _)) => Inst::VMaskStore(a, off, vectors[value][h], lane_w, m),
                    None => Inst::VStore(a, off, vectors[value][h]),
                });
            }
        }
        let n = n as i64;
        if let Some(inc) = increment.filter(|_| n == chunks as i64) {
            let add = VX::FAdd(if sz == 8 { VW::D } else { VW::S }, NanBits::Host);
            for &v in indices.iter().flatten().flatten() {
                wide.push(Inst::VX(add, v, v, inc));
            }
        }
        if let Some((_, count)) = mask {
            let step = f.vreg(Cls::I);
            wide.push(Inst::IBinI(IOp::Shl, U64_TY, step, count, shift));
            for &(_, cursor) in &cursors { wide.push(Inst::IBin(IOp::Add, U64_TY, cursor, cursor, step)); }
            for &p in &walkers { wide.push(Inst::IBin(IOp::Add, U64_TY, p, p, step)); }
            for &c in &counts { wide.push(Inst::IBin(IOp::Sub, U64_TY, c, c, count)); }
            for &i in &ivs { wide.push(Inst::IBin(IOp::Add, U64_TY, i, i, count)); }
            wide.push(Inst::IBin(IOp::Sub, U64_TY, trip, trip, count));
            return wide;
        }
        for &(_, cursor) in &cursors { wide.push(Inst::IBinI(IOp::Add, U64_TY, cursor, cursor, bytes * n)); }
        for &p in &walkers { wide.push(Inst::IBinI(IOp::Add, U64_TY, p, p, bytes * n)); }
        for &c in &counts { wide.push(Inst::IBinI(IOp::Sub, U64_TY, c, c, lanes * n)); }
        for &i in &ivs { wide.push(Inst::IBinI(IOp::Add, U64_TY, i, i, lanes * n)); }
        wide.push(Inst::IBinI(IOp::Sub, U64_TY, trip, trip, lanes * n));
        wide
    };
    // Keep invariants in the main loop's preferred width. The cleanup materializes its own.
    let inv = invariants(f, if v512 { &mut pre512 } else { &mut init }, vec_cls);
    let (mut one, unrolled) = if chunks > 1 {
        (iteration(f, 1, None, vec_cls, &partials, None), Some(iteration(f, chunks, Some(&inv), vec_cls, &partials, None)))
    } else {
        (iteration(f, 1, Some(&inv), vec_cls, &partials, None), None)
    };
    // 512 bits: the sums' partials folded into the 256-bit ones (each 512-bit partial's halves
    // into it), then one 256-bit vector when that many elements are left
    let width = if sz == 8 { VW::D } else { VW::S };
    let mut fold512 = Vec::new();
    let mut one256 = Vec::new();
    if v512 {
        for (&(_, reduction), (parts, into)) in sums.iter().zip(partials.iter().zip(&partials256)) {
            let op = reduction.combine().vector(width, arm);
            if chunks == 4 {
                fold512.push(Inst::VX(op, parts[0], parts[0], parts[2]));
                fold512.push(Inst::VX(op, parts[1], parts[1], parts[3]));
            }
            fold512.push(Inst::VX(op, parts[0], parts[0], parts[1]));
            let (lo, hi, both) = (f.vreg(Cls::V256), f.vreg(Cls::V256), f.vreg(Cls::V256));
            fold512.push(Inst::VX(VX::Half(false), lo, parts[0], parts[0]));
            fold512.push(Inst::VX(VX::Half(true), hi, parts[0], parts[0]));
            fold512.push(Inst::VX(op, both, lo, hi));
            fold512.push(Inst::VX(op, into[0], into[0], both));
        }
        one256 = iteration(f, 1, None, Cls::V256, &partials256, None);
    }
    // 256 bits: the sums' partials folded into one 128-bit accumulator each, then one 128-bit
    // vector when that many elements are left
    let mut fold = Vec::new();
    let mut half_step = Vec::new();
    let mut accs128: Vec<Vec<VReg>> = Vec::new();
    if wide {
        for (&(_, reduction), parts) in sums.iter().zip(if v512 { &partials256 } else { &partials }) {
            let op = reduction.combine().vector(width, arm);
            if parts.len() == 4 {
                fold.push(Inst::VX(op, parts[0], parts[0], parts[2]));
                fold.push(Inst::VX(op, parts[1], parts[1], parts[3]));
            }
            if parts.len() > 1 {
                fold.push(Inst::VX(op, parts[0], parts[0], parts[1]));
            }
            let (lo, hi, acc) = (f.vreg(Cls::V128), f.vreg(Cls::V128), f.vreg(Cls::V128));
            fold.push(Inst::VX(VX::Half(false), lo, parts[0], parts[0]));
            fold.push(Inst::VX(VX::Half(true), hi, parts[0], parts[0]));
            fold.push(Inst::VX(op, acc, lo, hi));
            accs128.push(vec![acc]);
        }
        if !compact { half_step = iteration(f, 1, None, Cls::V128, &accs128, None); }
    }
    // tail: the back edge's test of the vector's last element, its operands as they were
    // then (each root now, less the step it took since)
    let mut tested = if compact { std::mem::take(&mut fold) } else { Vec::new() };
    let mut tail_term = None;
    let latch_targets = match f.blocks[last as usize].term {
        Term::Branch(_, t, e) => Some((t, e)),
        _ => None,
    };
    if let (Epilogue::TestLatch, Some((t, e))) = (epilogue, latch_targets) {
        let mut test = f.blocks.insts(last as usize).last().cloned().expect("a guard's test ends its block");
        let mut operands = Vec::new();
        for_uses(&f.ops, &test, |u| operands.push(u));
        let mut then: Vec<(VReg, VReg)> = Vec::new();
        for u in operands {
            let Sv::Addr(r, o) = sv[u.0 as usize] else { unreachable!("a guard tests recurrences and invariants") };
            let step = if walkers.contains(&r) { sz } else if ivs.contains(&r) { 1 } else if counts.contains(&r) { -1 } else { 0 };
            let w = if o == step {
                r
            } else {
                let w = f.vreg(Cls::I);
                tested.push(Inst::IBinI(IOp::Add, U64_TY, w, r, o - step));
                w
            };
            then.push((u, w));
        }
        let cond = f.vreg(Cls::I);
        let mut first = true;
        test.vregs_mut(&mut f.ops, |v| {
            if first {
                first = false;
                *v = cond;
            } else if let Some(&(_, w)) = then.iter().find(|x| x.0 == *v) {
                *v = w;
            }
        });
        tested.push(test);
        tail_term = Some(Term::Branch(cond, t, e));
    }
    // Only the vector path reaches this epilogue. Add the original scalar
    // seed exactly once, then resume the unchanged scalar loop or its exit.
    if !sums.is_empty() {
        for (k, (&(scalar, reduction), parts)) in sums.iter().zip(&partials).enumerate() {
            let vector = if wide { accs128[k][0] } else { parts[0] };
            let double = sz == 8;
            let lanes = if wide { narrow } else { lanes };
            if chunks > 1 && !wide {
                let width = if double { VW::D } else { VW::S };
                let op = reduction.combine().vector(width, arm);
                if chunks == 4 {
                    tested.push(Inst::VX(op, parts[0], parts[0], parts[2]));
                    tested.push(Inst::VX(op, parts[1], parts[1], parts[3]));
                }
                tested.push(Inst::VX(op, vector, vector, parts[1]));
            }
            if let Reduction::Integer(_, ty) = reduction {
                if i64::from(ty.bits) != 8 * sz || sz == 1 {
                    let total = integer_total(f, reduction, sz, vector, &mut tested);
                    tested.push(reduction.scalar_combine(false, scalar, scalar, total));
                    continue;
                }
            }
            let integer = matches!(reduction, Reduction::Integer(..));
            let cls = if integer { Cls::I } else if double { Cls::F64 } else { Cls::F32 };
            let total = f.vreg(cls);
            for lane in 0..lanes {
                let x = if lane == 0 { total } else { f.vreg(cls) };
                if double && integer {
                    tested.push(Inst::VX(VX::Extract(VW::D, lane as u8), x, vector, vector));
                } else if double {
                    let bits = f.vreg(Cls::I);
                    tested.push(Inst::VX(VX::Extract(VW::D, lane as u8), bits, vector, vector));
                    tested.push(Inst::Conv(Conv::BitsToF(true), x, bits));
                } else {
                    tested.push(Inst::VExtract(x, vector, lane as u8));
                }
                if lane != 0 { tested.push(reduction.scalar_combine(double, total, total, x)); }
            }
            tested.push(if reduction.extremum() { Inst::Mov(scalar, total) } else { reduction.scalar_combine(double, scalar, scalar, total) });
        }
        tail_term.get_or_insert(Term::Jump(resume));
    }
    // The unrolled body consumes whole groups, then the cleanup consumes whole vectors; masked,
    // the elements left go on to their check and the masked iteration (`rest`), then to the tail
    // test or the scalar loop (`after`).
    let mut made: Vec<(Vec<Inst>, Term)> = Vec::new();
    let at = entry + 2;
    let rest = at + match unrolled { None => 1 + masked as u32, Some(_) if v512 => 10, Some(_) if wide => 6, Some(_) => 4 };
    let after = if tail_term.is_some() { rest + 2 * masked as u32 } else { resume };
    let left = if masked { rest } else { after };
    match unrolled {
        None => {
            let again = f.vreg(Cls::I);
            one.push(Inst::ICmpI(Cond::Ge, false, again, trip, lanes));
            // masked, a run may hold less than a vector
            let top = if masked {
                let first = f.vreg(Cls::I);
                made.push((vec![Inst::ICmpI(Cond::Ge, false, first, trip, lanes)], Term::Branch(first, at + 1, left)));
                at + 1
            } else { at };
            made.push((one, Term::Branch(again, top, left)));
        }
        Some(mut body) if v512 => {
            // A run of a 512-bit vector's elements or more takes the 512-bit stages (a shorter one
            // touches no zmm register: their partials and invariants are made in the first): the
            // body, whole 512-bit vectors, the partials folded into the 256-bit ones. Then the
            // 256-bit stages: a last 256-bit vector, the fold and a last 128-bit vector.
            let after = left;
            let [big, first, again, rest, rest256, last] = std::array::from_fn(|_| f.vreg(Cls::I));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, big, trip, lanes)], Term::Branch(big, at + 1, at + 6)));
            pre512.push(Inst::ICmpI(Cond::Ge, false, first, trip, step));
            made.push((pre512, Term::Branch(first, at + 2, at + 3)));
            body.push(Inst::ICmpI(Cond::Ge, false, again, trip, step));
            made.push((body, Term::Branch(again, at + 2, at + 3)));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, rest, trip, lanes)], Term::Branch(rest, at + 4, at + 5)));
            let done = if chunks == 4 {
                let more = f.vreg(Cls::I);
                one.push(Inst::ICmpI(Cond::Ge, false, more, trip, lanes));
                Term::Branch(more, at + 4, at + 5)
            } else { Term::Jump(at + 5) };
            made.push((one, done));
            made.push((fold512, Term::Jump(at + 6)));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, rest256, trip, lanes / 2)], Term::Branch(rest256, at + 7, at + 8)));
            made.push((one256, Term::Jump(at + 8)));
            fold.push(Inst::ICmpI(Cond::Ge, false, last, trip, narrow));
            made.push((fold, Term::Branch(last, at + 9, after)));
            made.push((half_step, Term::Jump(after)));
        }
        Some(mut body) if wide => {
            // Each stage tests what is left (the entry guard guarantees one 128-bit vector, unless
            // masked): the 256-bit body, then whole 256-bit vectors, then the partials fold and a
            // last 128-bit vector.
            let after = left;
            let (first, again, rest, last) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, first, trip, step)], Term::Branch(first, at + 1, at + 2)));
            body.push(Inst::ICmpI(Cond::Ge, false, again, trip, step));
            made.push((body, Term::Branch(again, at + 1, at + 2)));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, rest, trip, lanes)], Term::Branch(rest, at + 3, at + 4)));
            let done = if chunks == 4 {
                let more = f.vreg(Cls::I);
                one.push(Inst::ICmpI(Cond::Ge, false, more, trip, lanes));
                Term::Branch(more, at + 3, at + 4)
            } else { Term::Jump(at + 4) };
            made.push((one, done));
            fold.push(Inst::ICmpI(Cond::Ge, false, last, trip, narrow));
            made.push((fold, Term::Branch(last, at + 5, after)));
            made.push((half_step, Term::Jump(after)));
        }
        Some(mut body) => {
            // The vector entry guard guarantees at least one vector (masked: the cleanup tests
            // first). After the four-way body the cleanup can still have up to three vectors.
            let after = left;
            let (first, again, rest) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, first, trip, step)], Term::Branch(first, at + 1, if masked { at + 2 } else { at + 3 })));
            body.push(Inst::ICmpI(Cond::Ge, false, again, trip, step));
            made.push((body, Term::Branch(again, at + 1, at + 2)));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, rest, trip, lanes)], Term::Branch(rest, at + 3, after)));
            let done = if chunks == 4 {
                let more = f.vreg(Cls::I);
                one.push(Inst::ICmpI(Cond::Ge, false, more, trip, lanes));
                Term::Branch(more, at + 3, after)
            } else { Term::Jump(after) };
            made.push((one, done));
        }
    }
    if masked {
        // the elements left, fewer than a vector's: their lanes of one 128-bit vector
        debug_assert_eq!(at + made.len() as u32, rest);
        let (all, m) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let mut last = vec![Inst::Iconst(all, -1), Inst::IBin(IOp::Bzhi, U64_TY, m, all, trip)];
        last.extend(iteration(f, 1, if wide { None } else { Some(&inv) }, Cls::V128, if wide { &accs128 } else { &partials }, Some((m, trip))));
        made.push((Vec::new(), Term::Branch(trip, rest + 1, after)));
        made.push((last, Term::Jump(after)));
    }
    if let Some(term) = tail_term {
        made.push((tested, term));
    }
    let ready = if index_init.is_empty() { at } else {
        let ready = at + made.len() as u32;
        made.push((index_init, Term::Jump(at)));
        ready
    };
    // the slots' addresses, made again ahead of the vector code
    for &(d, sl) in &slots {
        let a = f.vreg(Cls::I);
        for i in pre.iter_mut().chain(&mut init).chain(made.iter_mut().flat_map(|m| &mut m.0)) {
            i.vregs_mut(&mut f.ops, |v| if *v == d { *v = a });
        }
        pre.insert(0, Inst::SlotAddr(a, sl));
    }
    for bi in 0..f.blocks.len() {
        let mut block = f.blocks.at_mut(bi);
        if bi >= members.len() || !members[bi] {
            block.term.map_succs(&mut f.ops, |s| if s == head { entry } else { s });
        }
    }
    f.blocks.push(BlockBuf { pos: vec![pos; pre.len()], insts: pre, term: Term::Branch(long, guard, head), term_pos: pos, count: -1.0 });
    f.blocks.push(BlockBuf { pos: vec![pos; init.len()], insts: init, term: Term::Branch(ok, ready, head), term_pos: pos, count: -1.0 });
    for (insts, term) in made {
        f.blocks.push(BlockBuf { pos: vec![pos; insts.len()], insts, term, term_pos: pos, count: -1.0 });
    }
    relax_backend::remark::loop_done();
}

/// One lane of a straight-line vector group: the expression a floating-point lane computes, with its loads
/// at addresses `root + disp`.
/// `Bin` and `Un` name their operands by place in the block's list of nodes.
#[derive(Clone, Copy)]
pub(crate) enum LNode {
    Load { root: VReg, disp: i64 },
    Bin(FOp, u32, u32),
    Un(FUn, u32),
    /// a value the same in every lane (read as it is at the group)
    Inv(VReg),
    /// a scalar constant (bits)
    K(u64),
}

struct LaneBlock<'a> {
    ops: &'a OpPool,
    b: BlockRef<'a>,
    double: bool,
    constants: &'a [Option<u64>],
    ndef: &'a [u32],
    nuse: &'a [u32],
}

impl LaneBlock<'_> {
    /// the last instruction before `before` that defines `v`
    fn def_before(&self, v: VReg, before: usize) -> Option<usize> {
        (0..before).rev().find(|k| {
            let mut d = false;
            for_defs(self.ops, &self.b.insts[*k], |x| d |= x == v);
            d
        })
    }
    fn defined_in(&self, v: VReg, from: usize, to: usize) -> bool {
        (from..to.min(self.b.insts.len())).any(|k| {
            let mut d = false;
            for_defs(self.ops, &self.b.insts[k], |x| d |= x == v);
            d
        })
    }
    /// the address `p + off` read at `at` as (root, offset): moves and constant steps of
    /// single-definition values are followed to the vreg the group's other addresses share
    fn address(&self, mut p: VReg, mut off: i64, at: usize) -> (VReg, i64) {
        let use_at = at;
        let mut at = at;
        for _ in 0..8 {
            let Some(k) = self.def_before(p, at) else { break };
            if self.ndef[p.0 as usize] != 1 {
                break;
            }
            let (x, step) = match self.b.insts[k] {
                Inst::IBinI(IOp::Add, it, _, x, c) if it.bits == 64 => (x, c),
                Inst::IBinI(IOp::Sub, it, _, x, c) if it.bits == 64 => match c.checked_neg() { Some(k) => (x, k), None => break },
                Inst::Mov(_, x) => (x, 0),
                _ => break,
            };
            // x must hold the same value at `at` as it did at the step
            if self.defined_in(x, k + 1, use_at) {
                break;
            }
            let Some(o) = off.checked_add(step) else { break };
            p = x;
            off = o;
            at = k;
        }
        (p, off)
    }
    /// The expression computing `v` as read at position `at`, and the positions of the
    /// instructions only it uses (they go when the group is vectorised).
    fn tree(&self, v: VReg, at: usize, nodes: &mut Vec<LNode>, used: &mut Vec<usize>, depth: u32) -> Option<u32> {
        if depth > 6 {
            return None;
        }
        let add = |nodes: &mut Vec<LNode>, n: LNode| {
            nodes.push(n);
            Some(nodes.len() as u32 - 1)
        };
        let leaf = |nodes: &mut Vec<LNode>, v: VReg| add(nodes, match self.constants[v.0 as usize] {
            Some(bits) if self.ndef[v.0 as usize] == 1 => LNode::K(bits),
            _ => LNode::Inv(v),
        });
        let Some(k) = self.def_before(v, at) else { return leaf(nodes, v) };
        if self.ndef[v.0 as usize] != 1 || self.nuse[v.0 as usize] != 1 {
            return leaf(nodes, v);
        }
        let node = match self.b.insts[k] {
            Inst::Load(m, _, p, off) if m == if self.double { Mem::F64 } else { Mem::F32 } => {
                let (root, disp) = self.address(p, off as i64, k);
                i32::try_from(disp).ok()?;
                LNode::Load { root, disp }
            }
            Inst::Fconst(_, bits, w) if w == self.double => LNode::K(bits),
            Inst::FBin(op, w, _, a, b2) if w == self.double => {
                let x = self.tree(a, k, nodes, used, depth + 1)?;
                let y = self.tree(b2, k, nodes, used, depth + 1)?;
                LNode::Bin(op, x, y)
            }
            Inst::FUnary(op, w, _, a) if w == self.double => {
                if !matches!(op, FUn::Neg | FUn::Abs | FUn::Sqrt) {
                    return leaf(nodes, v);
                }
                let x = self.tree(a, k, nodes, used, depth + 1)?;
                LNode::Un(op, x)
            }
            _ => return leaf(nodes, v),
        };
        used.push(k);
        add(nodes, node)
    }
}

/// `b` is lane `k` of the lane-0 expression `a`: the same operations and invariants, loads
/// `delta` bytes further on.
fn lane_of(nodes: &[LNode], a: u32, b: u32, delta: i64) -> bool {
    match (nodes[a as usize], nodes[b as usize]) {
        (LNode::Load { root: r0, disp: d0 }, LNode::Load { root: r1, disp: d1 }) => r0 == r1 && d0.checked_add(delta) == Some(d1),
        (LNode::Bin(o0, x0, y0), LNode::Bin(o1, x1, y1)) => o0 == o1 && lane_of(nodes, x0, x1, delta) && lane_of(nodes, y0, y1, delta),
        (LNode::Un(o0, x0), LNode::Un(o1, x1)) => o0 == o1 && lane_of(nodes, x0, x1, delta),
        (LNode::Inv(v0), LNode::Inv(v1)) => v0 == v1,
        (LNode::K(_), LNode::K(_)) => true,
        _ => false,
    }
}

/// Whether `ok` holds for every leaf of the tree at `n`.
fn all_leaves(nodes: &[LNode], n: u32, ok: &dyn Fn(LNode) -> bool) -> bool {
    match nodes[n as usize] {
        LNode::Bin(_, x, y) => all_leaves(nodes, x, ok) && all_leaves(nodes, y, ok),
        LNode::Un(_, x) => all_leaves(nodes, x, ok),
        leaf => ok(leaf),
    }
}

/// The register a leaf reads.
fn leaf_reg(n: LNode) -> Option<VReg> {
    match n {
        LNode::Load { root, .. } => Some(root),
        LNode::Inv(v) => Some(v),
        _ => None,
    }
}

/// Pack scalars without converting their values. The untyped insert/extract
/// instructions have 32-bit lanes, so doubles go through integer bit casts.
fn pack_scalars(f: &mut Func, dst: VReg, scalars: &[VReg], double: bool, out: &mut Vec<Inst>) {
    for (k, &s) in scalars.iter().enumerate() {
        if double {
            let bits = f.vreg(Cls::I);
            out.push(Inst::Conv(Conv::FToBits(true), bits, s));
            out.push(if k == 0 { Inst::VX(VX::Splat(VW::D), dst, bits, bits) }
                else { Inst::VX(VX::Insert(VW::D, k as u8), dst, dst, bits) });
        } else if k == 0 {
            out.push(Inst::VSplat(dst, s));
        } else {
            out.push(Inst::VInsert(dst, dst, k as u8, s));
        }
    }
}

fn emit_lanes(f: &mut Func, nodes: &[LNode], lanes: &[u32], width: VW, enter: &mut Vec<Inst>, body: &mut Vec<Inst>) -> VReg {
    let v = f.vreg(Cls::V128);
    let double = width == VW::D;
    match nodes[lanes[0] as usize] {
        LNode::Load { root, disp } => body.push(Inst::VLoad(v, root, disp as i32)),
        LNode::Inv(s) => pack_scalars(f, v, &[s], double, enter),
        LNode::K(bits) => {
            if (!double || bits >> 32 == bits as u32 as u64) && lanes.iter().all(|&n| matches!(nodes[n as usize], LNode::K(b) if b == bits)) {
                enter.push(Inst::VConst(v, bits as u32));
            } else {
                let scalars: Vec<_> = lanes.iter().map(|&n| {
                    let LNode::K(bits) = nodes[n as usize] else { unreachable!() };
                    let s = f.vreg(if double { Cls::F64 } else { Cls::F32 });
                    enter.push(Inst::Fconst(s, bits, double));
                    s
                }).collect();
                pack_scalars(f, v, &scalars, double, enter);
            }
        }
        LNode::Bin(op, ..) => {
            let children = |right: bool| lanes.iter().map(|&n| {
                let LNode::Bin(_, a, b) = nodes[n as usize] else { unreachable!() };
                if right { b } else { a }
            }).collect::<Vec<_>>();
            let a = emit_lanes(f, nodes, &children(false), width, enter, body);
            let b = emit_lanes(f, nodes, &children(true), width, enter, body);
            body.push(Inst::VX(packed_float_op(op, width), v, a, b));
        }
        LNode::Un(op, _) => {
            let children: Vec<_> = lanes.iter().map(|&n| {
                let LNode::Un(_, a) = nodes[n as usize] else { unreachable!() };
                a
            }).collect();
            let a = emit_lanes(f, nodes, &children, width, enter, body);
            let o = match op { FUn::Abs => VX::FAbs(width), FUn::Neg => VX::FNeg(width), _ => VX::FSqrt(width, NanBits::Host) };
            body.push(Inst::VX(o, v, a, a));
        }
    }
    v
}

pub fn vectorize_lane_accumulators_with_objective(options: &relax_session::Options, f: &mut Func, objective: OptObjective) -> bool {
    objective == OptObjective::Speed && vectorize_lane_accumulators(options, f)
}

/// Pack independent accumulator recurrences across lanes. Each lane keeps the
/// operand order and all the intermediate roundings of its original expression.
pub fn vectorize_lane_accumulators(options: &relax_session::Options, f: &mut Func) -> bool {
    vectorize_lane_accumulators_with_analysis(options, f, &mut FuncAnalysis::new())
}

pub(crate) fn vectorize_lane_accumulators_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if options.no_vectorize || relax_backend::stats::opt_off(options, "-slpacc") || relax_backend::passes::forward_only(f) {
        return false;
    }
    let mut changed = false;
    // Each successful rewrite removes at least two scalar recurrences.
    while lane_accumulators_once(f, a) { a.invalidate_cfg(); changed = true; }
    if changed { f.used_features |= IrFeature::SlpVectorize.bit(); }
    changed
}

fn lane_accumulators_once(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::FBin(FOp::Add | FOp::Sub | FOp::Mul | FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt, ..)))) {
        return false;
    }
    let nv = f.vregs.len();
    let (reach, preds, loops) = a.loops_cfg(f);
    if loops.is_empty() { return false; }
    let mut ndef = filled(nv, 0u32);
    let mut nuse = filled(nv, 0u32);
    let mut constants = filled(nv, None::<u64>);
    let mut tu = lease::<VReg>();
    // the head of the loop around each definition, of the last one looked at
    let mut loop_defs = filled(nv, u32::MAX);
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
            if let Inst::Fconst(v, bits, _) = *i { constants[v.0 as usize] = Some(bits); }
        }
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    for (head, members) in loops {
        let Some(chain) = linear_cycle(f, *head, members, preds) else { continue };
        if *head == 0 || chain.iter().any(|&b| f.blocks.insts(b as usize).iter().any(crate::opt::is_mem_effect_pub)) { continue; }
        if preds[*head as usize].iter().any(|&p| !members[p as usize]
            && matches!(f.blocks[p as usize].term, Term::Invoke(_, unwind) if unwind == *head)) { continue; }
        for &bi in &chain {
            for i in f.blocks.insts(bi as usize) { for_defs(&f.ops, i, |x| { loop_defs[x.0 as usize] = *head; }); }
        }
        for &bi in &chain {
            let bi = bi as usize;
            if let Some(plan) = lane_group(f, *head, bi, &ndef, &nuse, members, &loop_defs, &constants) {
                apply_lane_group(f, *head, members, preds, bi, plan);
                return true;
            }
        }
    }
    false
}

struct LaneGroup {
    /// The accumulators in load-address order.
    accs: Lease<VReg>,
    double: bool,
    op: FOp,
    acc_left: bool,
    /// the lanes' expressions in `nodes`
    trees: Lease<u32>,
    nodes: Lease<LNode>,
    /// instructions to remove from the block, ascending
    gone: Lease<usize>,
}

/// A lane's update, `acc = acc op tree` (through a temporary and a move, or directly).
#[derive(Clone, Copy)]
pub(crate) struct Cand {
    acc: VReg,
    double: bool,
    op: FOp,
    acc_left: bool,
    tree: u32,
    /// the instructions it takes, a range of the block's list of them
    gone: (u32, u32),
}

fn lane_group(f: &Func, head: u32, bi: usize, ndef: &[u32], nuse: &[u32], members: &[bool], loop_defs: &[u32], constants: &[Option<u64>]) -> Option<LaneGroup> {
    let b = f.blocks.at(bi);
    let mut cands = lease::<Cand>();
    let (mut nodes, mut taken) = (lease::<LNode>(), lease::<usize>());
    let mut gone = lease::<usize>();
    for (i, ins) in b.insts.iter().enumerate() {
        let Inst::FBin(op, double, t, x, y) = *ins else { continue };
        if op == FOp::Div { continue; }
        let lb = LaneBlock { ops: &f.ops, b, ndef, nuse, double, constants };
        // the accumulator: an operand defined more than once whose update this is
        for (acc, other, acc_left) in [(x, y, true), (y, x, false)] {
            if ndef[acc.0 as usize] < 2 || acc == other {
                continue;
            }
            gone.clear();
            gone.push(i);
            if t == acc {
                // direct
            } else {
                if ndef[t.0 as usize] != 1 || nuse[t.0 as usize] != 1 {
                    continue;
                }
                let Some(mk) = (i + 1..b.insts.len()).find(|k| matches!(b.insts[*k], Inst::Mov(d, s) if d == acc && s == t)) else { continue };
                gone.push(mk);
            }
            let Some(tree) = lb.tree(other, i, &mut nodes, &mut gone, 0) else { continue };
            // Invariant leaves are splatted on entry, including a value with
            // multiple definitions outside the loop. A loop-defined leaf is a
            // dependency on another lane, or an expression we could not pack.
            if !all_leaves(&nodes, tree, &|n| !matches!(n, LNode::Inv(v) if loop_defs[v.0 as usize] == head) && leaf_reg(n) != Some(acc)) {
                continue;
            }
            gone.sort_unstable();
            gone.dedup();
            let from = taken.len() as u32;
            taken.extend_from_slice(&gone);
            cands.push(Cand { acc, double, op, acc_left, tree, gone: (from, taken.len() as u32) });
            break;
        }
    }
    'lead: for c0 in &cands {
        let double = c0.double;
        let width = if double { 2 } else { 4 };
        let lb = LaneBlock { ops: &f.ops, b, ndef, nuse, double, constants };
        let mut lanes = [*c0; 4];
        for k in 1..width {
            let delta = k as i64 * if double { 8 } else { 4 };
            let next = cands.iter().find(|c| c.double == double && c.op == c0.op && c.acc_left == c0.acc_left
                && lanes[..k].iter().all(|l| l.acc != c.acc) && lane_of(&nodes, c0.tree, c.tree, delta));
            match next {
                Some(c) => lanes[k] = *c,
                None => continue 'lead,
            }
        }
        let lanes = &lanes[..width];
        let accs = collected(lanes.iter().map(|c| c.acc));
        gone.clear();
        for l in lanes { gone.extend_from_slice(&taken[l.gone.0 as usize..l.gone.1 as usize]); }
        gone.sort_unstable();
        gone.dedup();
        if gone.len() != lanes.iter().map(|l| (l.gone.1 - l.gone.0) as usize).sum::<usize>() {
            continue;
        }
        let first = gone[0];
        let last = *gone.last().unwrap();
        // the vector goes where the last lane finishes: nothing between may write memory or
        // redefine a value the group reads
        if !all_leaves(&nodes, c0.tree, &|n| !leaf_reg(n).is_some_and(|v| lb.defined_in(v, first, last + 1))) {
            continue;
        }
        // the accumulators are touched in the loop only by their updates
        let mut touched = false;
        for (mi, m) in members.iter().enumerate() {
            if !*m {
                continue;
            }
            for (k, ins) in f.blocks.insts(mi).iter().enumerate() {
                let in_group = mi == bi && gone.binary_search(&k).is_ok();
                let mut u = 0;
                let mut d = 0;
                for_uses(&f.ops, ins, |x| u += accs.contains(&x) as u32);
                for_defs(&f.ops, ins, |x| d += accs.contains(&x) as u32);
                if !in_group && (u > 0 || d > 0) {
                    touched = true;
                }
            }
            let mut tu = lease::<VReg>();
            relax_backend::regalloc::term_uses(&f.ops, &f.blocks[mi].term, &mut tu);
            touched |= tu.iter().any(|x| accs.contains(x));
        }
        if touched {
            continue;
        }
        return Some(LaneGroup { accs, double, op: c0.op, acc_left: c0.acc_left, trees: collected(lanes.iter().map(|c| c.tree)), nodes, gone });
    }
    None
}

/// Follow the incoming scalar values back along their common entry path.
fn uniform_lane_bits(f: &Func, preds: &PredGraph, mut block: u32, accs: &[VReg], double: bool) -> Option<u32> {
    let mut lanes: Vec<_> = accs.iter().copied().map(Some).collect();
    let mut bits = None;
    for _ in 0..f.blocks.len() {
        for i in f.blocks.insts(block as usize).iter().rev() {
            for lane in &mut lanes {
                let Some(v) = *lane else { continue };
                let mut defines = false;
                for_defs(&f.ops, i, |d| defines |= d == v);
                if defines {
                    match *i {
                        Inst::Mov(_, x) => *lane = Some(x),
                        Inst::Fconst(_, b, w) if w == double && (!w || b >> 32 == b as u32 as u64) && bits.is_none_or(|k| k == b as u32) => {
                            bits = Some(b as u32);
                            *lane = None;
                        }
                        _ => return None,
                    }
                }
            }
            if lanes.iter().all(Option::is_none) { return bits; }
        }
        let [prev] = &preds[block as usize] else { break };
        block = *prev;
    }
    None
}

/// One bit per scalar. Propagate reads-before-def backwards to find which
/// lanes each exit needs, including through joins and through the next loop.
fn live_accumulators(f: &Func, preds: &PredGraph, accs: &[VReg]) -> Vec<u8> {
    let bit = |v| accs.iter().position(|&a| a == v).map_or(0, |k| 1u8 << k);
    let mut live = vec![0u8; f.blocks.len()];
    let mut kill = vec![0u8; f.blocks.len()];
    let mut work = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
            for_uses(&f.ops, i, |x| live[bi] |= bit(x) & !kill[bi]);
            for_defs(&f.ops, i, |x| kill[bi] |= bit(x));
        }
        let mut uses = Vec::new();
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut uses);
        for x in uses { live[bi] |= bit(x) & !kill[bi]; }
        if live[bi] != 0 { work.push(bi); }
    }
    while let Some(bi) = work.pop() {
        for &p in &preds[bi] {
            let p = p as usize;
            let incoming = live[bi] & !kill[p] & !live[p];
            if incoming != 0 { live[p] |= incoming; work.push(p); }
        }
    }
    live
}

fn apply_lane_group(f: &mut Func, head: u32, members: &[bool], preds: &PredGraph, bi: usize, g: LaneGroup) {
    let pos = f.blocks.pos(bi).at(*g.gone.last().unwrap());
    // the vector accumulator and the vector the group adds
    let va = f.vreg(Cls::V128);
    let mut ins: Vec<Inst> = Vec::new();
    let mut invariants = Vec::new();
    let width = if g.double { VW::D } else { VW::S };
    let x = emit_lanes(f, &g.nodes, &g.trees, width, &mut invariants, &mut ins);
    let o = packed_float_op(g.op, width);
    let live = live_accumulators(f, preds, &g.accs);
    ins.push(if g.acc_left { Inst::VX(o, va, va, x) } else { Inst::VX(o, va, x, va) });
    // remove the scalar lanes, add the vector at the last one's place
    let at = *g.gone.last().unwrap();
    let mut b = f.blocks.at_mut(bi);
    let mut keep_insts = Vec::with_capacity(b.insts().len());
    let mut keep_pos = Vec::with_capacity(b.insts().len());
    for (k, (i, p)) in b.insts().iter().zip(b.pos().iter()).enumerate() {
        if k == at {
            for v in ins.drain(..) {
                keep_insts.push(v);
                keep_pos.push(pos);
            }
        }
        if g.gone.binary_search(&k).is_err() {
            keep_insts.push(i.clone());
            keep_pos.push(p);
        }
    }
    b.replace(&keep_insts, &keep_pos);
    // entering the loop: the accumulators into the vector
    for &p in &preds[head as usize] {
        if members[p as usize] { continue; }
        let mut enter = if let Some(bits) = uniform_lane_bits(f, preds, p, &g.accs, g.double) {
            vec![Inst::VConst(va, bits)]
        } else {
            let mut pack = Vec::new();
            pack_scalars(f, va, &g.accs, g.double, &mut pack);
            pack
        };
        enter.extend_from_slice(&invariants);
        let tp = f.blocks.term_pos(head as usize);
        if matches!(f.blocks[p as usize].term, Term::Jump(_)) {
            let mut preheader = f.blocks.at_mut(p as usize);
            preheader.extend(enter, tp);
        } else {
            let nb = f.blocks.len() as u32;
            f.blocks.push(BlockBuf { pos: vec![tp; enter.len()], insts: enter, term: Term::Jump(head), term_pos: tp, count: -1.0 });
            f.blocks[p as usize].term.map_succs(&mut f.ops, |s| if s == head { nb } else { s });
        }
    }
    // leaving it: back out of the vector on every exit edge
    let nbl = members.len();
    for u in 0..nbl {
        if !members[u] {
            continue;
        }
        let exits: Vec<u32> = f.blocks[u].term.succs(&f.ops).filter(|s| !members.get(*s as usize).copied().unwrap_or(false)).collect();
        for x in exits {
            let mut leave = Vec::new();
            for (l, &dst) in g.accs.iter().enumerate() {
                if live[x as usize] & (1 << l) == 0 { continue; }
                if g.double {
                    let bits = f.vreg(Cls::I);
                    leave.push(Inst::VX(VX::Extract(VW::D, l as u8), bits, va, va));
                    leave.push(Inst::Conv(Conv::BitsToF(true), dst, bits));
                } else { leave.push(Inst::VExtract(dst, va, l as u8)); }
            }
            if leave.is_empty() { continue; }
            let nb = f.blocks.len() as u32;
            let tp = f.blocks.term_pos(u);
            f.blocks.push(BlockBuf { pos: vec![tp; leave.len()], insts: leave, term: Term::Jump(x), term_pos: tp, count: -1.0 });
            f.blocks[u].term.map_succs(&mut f.ops, |s| if s == x { nb } else { s });
        }
    }
}

/// The stack slots no pointer reaches but those made from their own address: per value the slot
/// it points into (`slot_derivation`: u32::MAX none, u32::MAX - 1 several), and per slot whether
/// its address (and what is computed from it) goes only into loads', stores' and copies'
/// addresses and pure arithmetic -- never stored, returned, mixed with another slot's, a call's
/// argument or an effect's operand. None when the derivation does not settle.
pub(crate) fn private_slots(f: &Func) -> Option<(Vec<u32>, Vec<bool>)> {
    let (der, mut private) = crate::opt::slot_derivation(f)?;
    for p in &mut private { *p = !*p; }
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::VStore(_, _, v) | Inst::VStoreX(_, _, _, _, v) = i {
                // A vector can publish packed address bits just like a scalar store.
                if let Some(p) = private.get_mut(der[v.0 as usize] as usize) { *p = false; }
            }
            let access = matches!(i, Inst::Store(..) | Inst::StoreX(..) | Inst::VStore(..) | Inst::VStoreX(..) | Inst::Copy(..));
            if access || !relax_backend::passes::is_mem_effect(i) {
                continue;
            }
            for_uses(&f.ops, i, |v| {
                if let Some(&s) = der.get(v.0 as usize).filter(|s| **s < u32::MAX - 1) {
                    private[s as usize] = false;
                }
            });
        }
    }
    Some((der, private))
}

/// The blocks of the loop at `head` as one cycle from it, each entered only from the one before
/// (the head also from outside) and leaving the loop at most by its guard; None when the body
/// has other control flow.
fn linear_cycle(f: &Func, head: u32, members: &[bool], preds: &PredGraph) -> Option<Lease<u32>> {
    let mut chain = lease::<u32>();
    let mut bi = head;
    loop {
        if chain.contains(&bi) {
            if bi != head { return None; }
            break;
        }
        if bi != head && preds[bi as usize].iter().any(|p| !members[*p as usize]) {
            return None;
        }
        chain.push(bi);
        let mut inside = f.blocks[bi as usize].term.succs(&f.ops).filter(|s| members.get(*s as usize).copied().unwrap_or(false));
        let (Some(next), None) = (inside.next(), inside.next()) else { return None };
        if !matches!(f.blocks[bi as usize].term, Term::Jump(_) | Term::Branch(..)) {
            return None;
        }
        bi = next;
    }
    (chain.len() == members.iter().filter(|x| **x).count()).then_some(chain)
}

/// An instruction that may run where the code did not ask for it: one result, no memory access,
/// no trap (float arithmetic does not trap; integer division does).
pub fn speculatable(i: &Inst) -> bool {
    match i {
        Inst::Mov(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::SlotAddr(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Sel(..) => true,
        Inst::IBin(op, ..) | Inst::IBinI(op, ..) => matches!(op, IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr),
        Inst::Conv(c, ..) => matches!(c, Conv::FToBits(_) | Conv::BitsToF(_) | Conv::IntToInt(_)),
        _ => false,
    }
}

/// Whether the loop at `head` could be a stream map but for branches that pick values: one store,
/// no calls or other writes, and some branch inside it whose two ways both stay in the loop.
fn value_branch_loop(f: &Func, head: u32, members: &[bool], fast_sums: bool) -> bool {
    let mut stores = 0;
    let mut inner = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        if !members.get(bi).copied().unwrap_or(false) { continue; }
        for i in b.insts {
            match i {
                Inst::Store(Mem::Int(1, false) | Mem::Int(4, _) | Mem::F32, ..) => stores += 1,
                Inst::Load(..) => {}
                i if speculatable(i) => {}
                _ => return false,
            }
        }
        if let Term::Branch(_, t, e) = b.term {
            inner |= t != e && t != head && e != head && members.get(t as usize).copied().unwrap_or(false) && members.get(e as usize).copied().unwrap_or(false);
        }
    }
    inner && (stores == 1 || fast_sums && stores == 0)
}

/// Folds each value branch of the loop at `head` into its block: a block ending in `branch c`
/// to one or two arms (blocks of `speculatable` instructions entered from it alone, both going
/// on to one join) runs both arms and picks the values they leave with `Sel(c, ..)`, then
/// jumps to the join, which joins it when it has no other way in. Repeated until no branch of
/// that shape is left. The arms' copies of a value one or both define (or that has definitions
/// elsewhere) are fresh registers, so each such value gets one definition, the select. Returns
/// whether anything folded.
fn fold_value_branches(f: &mut Func, head: u32, members: &[bool]) -> bool {
    let mut members = members.to_vec();
    let mut folded = false;
    loop {
        let n = f.blocks.len();
        let mut npred = vec![0u32; n];
        for b in &f.blocks {
            for t in b.term.succs(&f.ops) {
                npred[t as usize] += 1;
            }
        }
        let mut ndef = vec![0u32; f.vregs.len()];
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in b.insts {
                for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            }
        }
        let inside = |b: u32| members.get(b as usize).copied().unwrap_or(false);
        // an arm: entered from its branch alone, speculatable, going on to one block
        let arm = |x: u32| -> Option<u32> {
            let b = f.blocks.at(x as usize);
            match b.term {
                Term::Jump(j) if inside(x) && x != head && npred[x as usize] == 1 && b.insts.iter().all(speculatable) => Some(j),
                _ => None,
            }
        };
        let mut step: Option<(u32, VReg, Option<u32>, Option<u32>, u32)> = None; // (block, c, arm when c, arm when !c, join)
        for bi in 0..n as u32 {
            if !inside(bi) { continue; }
            let Term::Branch(c, t, e) = f.blocks[bi as usize].term else { continue };
            if t == e || !inside(t) || !inside(e) { continue; }
            step = match (arm(t), arm(e)) {
                (Some(j), Some(k)) if j == k && t != e => Some((bi, c, Some(t), Some(e), j)),
                (Some(j), _) if j == e => Some((bi, c, Some(t), None, e)),
                (_, Some(k)) if k == t => Some((bi, c, None, Some(e), t)),
                _ => None,
            };
            if step.is_some() { break; }
        }
        let Some((bi, c, when_c, when_not, join)) = step else { break };
        folded = true;
        let arms: Vec<u32> = when_c.iter().chain(when_not.iter()).copied().collect();
        // the values the arms define that get fresh copies in them and a select after
        let mut picked: Vec<VReg> = Vec::new();
        let mut in_arm: Vec<(u32, VReg)> = Vec::new();
        for &a in &arms {
            for i in f.blocks.insts(a as usize) {
                for_defs(&f.ops, i, |d| {
                    if !in_arm.contains(&(a, d)) { in_arm.push((a, d)); }
                });
            }
        }
        for &(a, d) in &in_arm {
            let both = in_arm.iter().any(|&(b, e)| b != a && e == d);
            if (both || ndef[d.0 as usize] > 1) && !picked.contains(&d) { picked.push(d); }
        }
        let (mut insts, mut pos) = f.blocks.at_mut(bi as usize).take();
        let term_pos = f.blocks.term_pos(bi as usize);
        // the branch's condition, kept when an arm redefines it
        let cond = if picked.contains(&c) {
            let k = f.vreg(f.cls(c));
            insts.push(Inst::Mov(k, c));
            pos.push(term_pos);
            k
        } else {
            c
        };
        // each arm's last copy of each picked value
        let mut last: Vec<(u32, VReg, VReg)> = Vec::new();
        for &a in &arms {
            let (body, at) = f.blocks.at_mut(a as usize).take();
            let mut cur: Vec<(VReg, VReg)> = Vec::new();
            for (i, p) in body.into_iter().zip(at) {
                let mut d = None;
                for_defs(&f.ops, &i, |x| d = Some(x));
                let d = d.expect("a speculatable instruction has one result");
                let nd = if picked.contains(&d) { f.vreg(f.cls(d)) } else { d };
                let mut j = i;
                let mut first = true;
                j.vregs_mut(&mut f.ops, |v| {
                    if first {
                        first = false;
                        *v = nd;
                    } else if let Some(&(_, w)) = cur.iter().find(|x| x.0 == *v) {
                        *v = w;
                    }
                });
                if nd != d {
                    cur.retain(|x| x.0 != d);
                    cur.push((d, nd));
                }
                insts.push(j);
                pos.push(p);
            }
            for (d, w) in cur {
                last.push((a, d, w));
            }
            f.blocks[a as usize].term = Term::Unreachable;
            members[a as usize] = false;
        }
        let value = |a: Option<u32>, d: VReg| a.and_then(|a| last.iter().find(|x| x.0 == a && x.1 == d)).map_or(d, |x| x.2);
        for &d in &picked {
            insts.push(Inst::Sel(d, cond, value(when_c, d), value(when_not, d)));
            pos.push(term_pos);
        }
        let mut b = f.blocks.at_mut(bi as usize);
        b.replace(&insts, &pos);
        b.term = Term::Jump(join);
        // the join, entered from this block alone now, joins it
        let mut to = join;
        while to != head && members.get(to as usize).copied().unwrap_or(false) && to != bi && f.blocks.iter().map(|b| b.term.succs(&f.ops).filter(|s| *s == to).count()).sum::<usize>() == 1 {
            f.blocks.append(bi as usize, to as usize);
            let mut tail = f.blocks.at_mut(to as usize);
            let (term, term_pos) = (std::mem::replace(&mut tail.term, Term::Unreachable), tail.term_pos());
            tail.set_term_pos(0);
            tail.set_count(-1.0);
            let mut b = f.blocks.at_mut(bi as usize);
            b.term = term;
            b.set_term_pos(term_pos);
            members[to as usize] = false;
            match b.term {
                Term::Jump(j) => to = j,
                _ => break,
            }
        }
    }
    folded
}


#[cfg(test)]
mod double_tree_tests {
    use super::*;

    #[test]
    fn repeated_stack_field_is_one_packed_input() {
        for (off, write) in [(0, false), (8, false), (0, true)] {
            let mut f = Func::new("stack_input".into(), 0);
            let slot = f.slot(16, 8);
            let [p, q] = std::array::from_fn(|_| f.vreg(Cls::I));
            let x = f.vreg(Cls::F64);
            f.params.push(x.into());
            f.block();
            f.blocks.at_mut(0).extend([Inst::SlotAddr(p, slot), Inst::Store(Mem::F64, p, 0, x), Inst::Store(Mem::F64, p, 8, x)], 0);
            let mut roots = vec![];
            for (base, off) in [(p, 0), (q, off)] {
                let mut v = f.vreg(Cls::F64);
                if base == q {
                    if write {
                        f.blocks.at_mut(0).push(Inst::Store(Mem::F64, p, 0, roots[0]), 0);
                    }
                    f.blocks.at_mut(0).push(Inst::SlotAddr(q, slot), 0);
                }
                f.blocks.at_mut(0).push(Inst::Load(Mem::F64, v, base, off), 0);
                for _ in 0..12 {
                    let d = f.vreg(Cls::F64);
                    f.blocks.at_mut(0).push(Inst::FUnary(FUn::Sqrt, true, d, v), 0);
                    v = d;
                }
                roots.push(v);
            }
            let d = f.vreg(Cls::F64);
            f.blocks.at_mut(0).push(Inst::FBin(FOp::Sub, true, d, roots[0], roots[1]), 0);
            f.blocks[0].term = Term::Ret1(d);
            f.push_ret(Cls::F64);
            f.verify().unwrap();
            assert_eq!(pack_double_trees(&relax_session::Options::default(), &mut f), !write);
            f.verify().unwrap();
            assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::VX(VX::Splat(VW::D), ..))), off == 0 && !write);
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn run_packed_fields(f: &Func, width: VW, lanes: usize) {
        use relax_backend::standalone::{emit, Alloc};
        let code = emit(&relax_session::Options::default(), f, Alloc::Thorough, &|_| None).unwrap();
        macro_rules! compare {
            ($float:ty, $bits:ty, $nan:expr, $snan:expr) => {{
                let raw: &[$bits] = &[0, (-0.0 as $float).to_bits(), 1, <$float>::INFINITY.to_bits(),
                    <$float>::NEG_INFINITY.to_bits(), $nan, $snan];
                // The verified function takes a record pointer and one scalar, returns
                // the last selected lane, and reads/writes only fields 1 through lanes.
                let run: relax_backend::host_fn_ptr!(fn(*mut $float, $float) -> $float) =
                    unsafe { std::mem::transmute(code.code.ptr()) };
                for i in 0..raw.len() {
                    for &p in raw {
                        let pivot = <$float>::from_bits(p);
                        let mut record: [$float; 6] = std::array::from_fn(|j| <$float>::from_bits(raw[(i+j) % raw.len()]));
                        let mut expected = record;
                        for x in &mut expected[1..=lanes] {
                            let a = std::hint::black_box(*x);
                            *x = if a != pivot { a.min(std::hint::black_box(pivot)) } else { a };
                        }
                        let ret = unsafe { run(record.as_mut_ptr(), pivot) };
                        assert_eq!(record.map(<$float>::to_bits), expected.map(<$float>::to_bits));
                        assert_eq!(ret.to_bits(), expected[lanes].to_bits());
                    }
                }
            }};
        }
        if width == VW::D { compare!(f64, u64, 0x7ff8_0000_0000_1234, 0xfff0_0000_0000_0117); }
        else { compare!(f32, u32, 0x7fc0_1234, 0xff80_0117); }
    }

    #[test]
    fn contiguous_fields_keep_masks_and_access_width() {
        for (width, n) in [(VW::S, 2), (VW::S, 4), (VW::D, 2)] {
            let double = width == VW::D;
            let cls = if double { Cls::F64 } else { Cls::F32 };
            let mem = if double { Mem::F64 } else { Mem::F32 };
            let mut f = Func::new("fields".into(), 0);
            let base = f.vreg(Cls::I);
            let pivot = f.vreg(cls);
            f.set_params([base, pivot]);
            f.block();
            let offset = |i: usize| (i as i32 + 1) * (width.bits() as i32 / 8);
            let mut values = Vec::new();
            for i in 0..n {
                let v = f.vreg(cls);
                f.blocks.at_mut(0).push(Inst::Load(mem, v, base, offset(i)), 0);
                values.push(v);
            }
            let mut outputs = Vec::new();
            for &v in &values {
                let m = f.vreg(Cls::I);
                let d = f.vreg(cls);
                let t = f.vreg(cls);
                f.blocks.at_mut(0).extend([
                    Inst::FCmp(Cond::Ne, double, m, v, pivot),
                    Inst::FBin(FOp::Min, double, t, v, pivot),
                    Inst::Sel(d, m, t, v),
                ], 0);
                outputs.push(d);
            }
            let start = f.blocks.insts(0).len();
            for (i, &v) in outputs.iter().enumerate() {
                f.blocks.at_mut(0).push(Inst::Store(mem, base, offset(i), v), 0);
            }
            f.blocks[0].term = Term::Ret1(outputs[n - 1]);
            f.push_ret(cls);
            let mut interrupted = f.clone();
            interrupted.blocks.at_mut(0).insert(start, Inst::FpEnv(false, base), 0);
            assert!(!pack_field_stores(&relax_session::Options::default(), &mut interrupted), "environment barrier");
            let mut overwritten = f.clone();
            overwritten.blocks.at_mut(0).insert(start, Inst::Mov(pivot, values[0]), 0);
            assert!(!pack_field_stores(&relax_session::Options::default(), &mut overwritten), "old comparison operand");
            assert!(pack_field_stores(&relax_session::Options::default(), &mut f));
            f.verify().unwrap();
            let insts = f.blocks.insts(0);
            assert!(insts.iter().any(|i| matches!(i, Inst::VX(VX::FCmp(Cond::Ne, w), ..) if *w == width)));
            assert!(insts.iter().any(|i| matches!(i, Inst::VX(VX::FMinNum(w), ..) if *w == width)));
            assert!(insts.iter().any(|i| matches!(i, Inst::VSel(..))));
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            run_packed_fields(&f, width, n);
            let full = n as u32 * width.bits() == 128;
            assert_eq!(insts.iter().filter(|i| matches!(i, Inst::VLoad(..) | Inst::VStore(..))).count(), if full { 2 } else { 0 });
            assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Load(Mem::Int(8, false), ..) | Inst::Store(Mem::Int(8, false), ..))).count(), if full { 0 } else { 2 });
        }
    }

    #[test]
    fn pack_independent_arithmetic_only() {
        for (dependent, store) in [(false, false), (true, false), (false, true)] {
            let mut f = Func::new("double_tree".into(), 0);
            let (x, y, p) = (f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::I));
            f.set_params([x, y, p]);
            f.block();
            let mut result = Vec::new();
            for input in [x, y] {
                let mut v = if dependent && input == y { result[0] } else { input };
                for _ in 0..6 {
                    for op in [FUn::Sqrt, FUn::Abs] {
                        let d = f.vreg(Cls::F64);
                        f.blocks.at_mut(0).push(Inst::FUnary(op, true, d, v), 0);
                        v = d;
                    }
                }
                let c = f.vreg(Cls::I);
                let selected = f.vreg(Cls::F64);
                f.blocks.at_mut(0).extend([Inst::FCmp(Cond::Le, true, c, v, input), Inst::Sel(selected, c, input, v)], 0);
                result.push(selected);
                if store && input == x {
                    f.blocks.at_mut(0).push(Inst::Store(Mem::F64, p, 0, v), 0);
                }
            }
            let d = f.vreg(Cls::F64);
            f.blocks.at_mut(0).push(Inst::FBin(FOp::Sub, true, d, result[0], result[1]), 0);
            f.blocks[0].term = Term::Ret1(d);
            f.push_ret(Cls::F64);
            for objective in [OptObjective::SizeRaw, OptObjective::SizeCompressed] {
                let mut g = f.clone();
                let options = relax_session::Options { target: "aarch64-apple-darwin".into(), ..Default::default() };
                let packed = crate::loops::vectorize_reductions_with_objective(&options, &mut g, objective);
                assert_eq!(packed, !dependent && !store);
                assert_eq!(crate::opt::inst_count(&g) < crate::opt::inst_count(&f), packed);
                g.verify().unwrap();
            }
            assert_eq!(pack_double_trees(&relax_session::Options::default(), &mut f), !dependent && !store);
            let packed = f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::VX(VX::FSqrt(VW::D, NanBits::Host), ..))).count();
            assert_eq!(packed, if dependent || store { 0 } else { 6 });
            assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::VSel(..))), !dependent && !store);
        }
    }
}

#[cfg(test)]
mod accumulator_tests {
    use super::*;
    use relax_base::hints::RelaxHints;

    #[test]
    fn independent_lanes_pack_and_only_live_lanes_leave() {
        for double in [false, true] {
            let cls = if double { Cls::F64 } else { Cls::F32 };
            let mem = if double { Mem::F64 } else { Mem::F32 };
            let lanes = if double { 2 } else { 4 };
            let mut f = Func::new("lanes".into(), 0);
            let [ptr, end, again] = std::array::from_fn(|_| f.vreg(Cls::I));
            let scale = f.vreg(cls);
            f.set_params([ptr, end, scale]);
            let acc: Vec<_> = (0..2 * lanes).map(|_| f.vreg(cls)).collect();
            for _ in 0..3 { f.block(); }
            let mut body = Vec::new();
            for (k, &a) in acc.iter().enumerate() {
                f.blocks.at_mut(0).push(Inst::Fconst(a, 0, double), 0);
                let (x, y) = (f.vreg(cls), f.vreg(cls));
                body.push(Inst::Load(mem, x, ptr, k as i32 * (16 / lanes as i32)));
                body.push(Inst::FBin(FOp::Mul, double, y, x, scale));
                body.push(Inst::FBin(FOp::Add, double, a, a, y));
            }
            body.push(Inst::IBinI(IOp::Add, U64, ptr, ptr, 32));
            body.push(Inst::ICmp(Cond::Ne, false, again, ptr, end));
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(body, 0);
            f.blocks[1].term = Term::Branch(again, 1, 2);
            f.set_rets([cls, cls]);
            f.blocks[2].term = Term::Ret2([acc[0], acc[lanes]]);
            let options = relax_session::Options::default();
            for variant in ["dependent", "store", "stride", "disabled", "packed"] {
                let mut g = f.clone();
                let mut options = options.clone();
                match variant {
                    "dependent" => {
                        for i in &mut *g.blocks.at_mut(1).insts_mut() {
                            if let Inst::FBin(FOp::Mul, _, _, _, scale) = i { *scale = acc[0]; }
                        }
                    }
                    "store" => {
                        g.blocks.at_mut(1).insert(0, Inst::Store(mem, ptr, 0, scale), 0);
                        }
                    "stride" => {
                        for i in &mut *g.blocks.at_mut(1).insts_mut() {
                            if let Inst::Load(_, _, _, off) = i { *off *= 2; }
                        }
                    }
                    "disabled" => options.opt.push("-slpacc".into()),
                    _ => {}
                }
                for objective in [OptObjective::SizeRaw, OptObjective::SizeCompressed] {
                    assert!(!vectorize_lane_accumulators_with_objective(&options, &mut g, objective));
                }
                assert_eq!(vectorize_lane_accumulators(&options, &mut g), variant == "packed", "{variant}");
                g.verify().unwrap();
                if variant == "packed" {
                    assert_eq!(g.blocks.insts(1).iter().filter(|i| matches!(i, Inst::VX(VX::FAdd(..), ..))).count(), 2);
                    assert!(!g.blocks.insts(1).iter().any(|i| matches!(i, Inst::VSplat(..) | Inst::VX(VX::Splat(_), ..))));
                    assert_eq!(g.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i,
                        Inst::VExtract(..) | Inst::VX(VX::Extract(..), ..))).count(), 2);
                }
            }
        }
    }

    #[test]
    fn integer_reductions_preserve_seed_and_width() {
        let mut options = relax_session::Options::default();
        options.target = "aarch64-apple-darwin".into();
        for ty in [I32, U32, I64, U64] {
            for op in [IOp::Add, IOp::Sub, IOp::And, IOp::Or, IOp::Xor] {
                let mut f = Func::new("integer_fold".into(), 0);
                let [p, n, sum, x, again] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([p, n, sum]);
                f.set_rets([Cls::I]);
                for _ in 0..3 { f.block(); }
                f.blocks[0].term = Term::Jump(1);
                f.blocks.at_mut(1).set_insts(vec![
                    Inst::Load(Mem::Int(ty.bits / 8, ty.signed), x, p, 0),
                    Inst::IBin(op, ty, sum, sum, x),
                    Inst::IBinI(IOp::Add, U64, p, p, i64::from(ty.bits / 8)),
                    Inst::IBinI(IOp::Sub, U64, n, n, 1),
                    Inst::ICmpI(Cond::Ne, false, again, n, 0),
                ], 0);
                f.blocks[1].term = Term::Branch(again, 1, 2);
                f.blocks[2].term = Term::Ret1(sum);
                let scalar = f.clone();
                assert!(vectorize_stream_maps(&options, &mut f), "{ty:?} {op:?}");
                f.verify().unwrap();
                let combine = if op == IOp::Sub { IOp::Add } else { op };
                assert!(f.blocks.iter().skip(3).flat_map(|b| b.insts).any(|i| matches!(i,
                    Inst::IBin(o, t, d, a, _) if *o == combine && *t == ty && *d == sum && *a == sum)));
                if op == IOp::Sub {
                    let mut reversed = scalar;
                    reversed.blocks.at_mut(1).set(1, Inst::IBin(op, ty, sum, x, sum));
                    assert!(!vectorize_stream_maps(&options, &mut reversed));
                }
            }
        }
    }

    #[test]
    fn explicit_fma_map_and_fast_addend_reduction() {
        for (map, fast, avx, fma, neg_add, expected) in [
            (true, false, true, true, true, true),
            (true, false, false, true, false, false),
            (true, false, true, false, false, false),
            (false, false, true, true, false, false),
            (false, true, true, true, false, true),
            (false, true, true, true, true, false),
        ] {
            let mut options = relax_session::Options::default();
            options.target = "x86_64-unknown-linux-gnu".into();
            options.cpu.avx = avx;
            options.cpu.avx2 = avx;
            options.cpu.fma = fma;
            let mut f = Func::new("fused".into(), 0);
            if fast { f.aux_mut().hints = RelaxHints::SIMD_FAST; }
            let [p, n, again] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [v, k, sum, result] = std::array::from_fn(|_| f.vreg(Cls::F32));
            f.set_params([p, n, k, sum]);
            f.set_rets([Cls::F32]);
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            let mut body = f.blocks.at_mut(1);
            body.push(Inst::Load(Mem::F32, v, p, 0), 0);
            body.push(Inst::FMulAdd(true, neg_add, false, if map { result } else { sum }, v, k, sum), 0);
            if map { body.push(Inst::Store(Mem::F32, p, 0, result), 0); }
            body.extend([Inst::IBinI(IOp::Add, U64, p, p, 4), Inst::IBinI(IOp::Sub, U64, n, n, 1), Inst::ICmpI(Cond::Ne, false, again, n, 0)], 0);
            body.term = Term::Branch(again, 1, 2);
            f.blocks[2].term = Term::Ret1(sum);
            assert_eq!(vectorize_stream_maps(&options, &mut f), expected);
            f.verify().unwrap();
            if expected {
                let count = f.blocks.iter().map(|b| b.insts.iter().filter(|i|
                    matches!(i, Inst::VFma(true, na, false, false, d, _, _, c) if *na == neg_add && (map || d == c))).count()).max();
                assert_eq!(count, Some(if map { 2 } else { 4 }));
            }
        }
    }
}

#[cfg(test)]
mod slp_tests {
    use super::*;
    use relax_backend::rir_eval::{self, Arg, EvalInput, EvalOutcome};
    use relax_session::Options;

    /// f32 inputs: NaNs (quiet, with a payload, signalling), signed zeros and infinities,
    /// subnormals, normals.
    const SPECIAL: [u32; 12] = [0x7fc0_0000, 0x7fc0_1234, 0xff80_0117, 0, 0x8000_0000, 0x7f80_0000, 0xff80_0000, 1, 0x807f_ffff, 0x3fc0_0000, 0xc0a8_0000, 0x4b80_0001];

    /// The host's options, with its fused multiply-add.
    fn host() -> Options {
        let o = Options::default();
        #[cfg(target_arch = "x86_64")]
        let o = {
            let mut o = o;
            o.cpu.avx = std::is_x86_feature_detected!("avx");
            o.cpu.fma = o.cpu.avx && std::is_x86_feature_detected!("fma");
            o
        };
        o
    }

    fn count(f: &Func, p: impl Fn(&Inst) -> bool) -> usize {
        f.blocks.iter().flat_map(|b| b.insts).filter(|i| p(i)).count()
    }

    fn finish(f: &mut Func) {
        for bi in 0..f.blocks.len() {
            let mut b = f.blocks.at_mut(bi);
            b.set_all_pos(vec![1; b.insts().len()]);
        }
        f.verify().unwrap();
    }

    /// Outcomes alike, a NaN in a 32-bit word of memory any NaN (which NaN an operation makes is
    /// the CPU's choice).
    fn alike(a: &EvalOutcome, b: &EvalOutcome) -> bool {
        let nan = |w: &[u8]| w.len() == 4 && f32::from_le_bytes([w[0], w[1], w[2], w[3]]).is_nan();
        match (a, b) {
            (EvalOutcome::Return(x, m), EvalOutcome::Return(y, n)) => x == y && m.bufs.len() == n.bufs.len()
                && m.bufs.iter().zip(&n.bufs).all(|(p, q)| p.len() == q.len() && p.chunks(4).zip(q.chunks(4)).all(|(u, v)| u == v || nan(u) && nan(v))),
            _ => a == b,
        }
    }

    /// `packed` gives `scalar`'s outcome on every input, under the evaluator (256-bit vectors
    /// too) and as host code.
    fn same_outcomes(o: &Options, scalar: &Func, packed: &Func, inputs: &[EvalInput]) {
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let code = crate::pass_oracle_tests::native_code(o, packed);
        for input in inputs {
            let want = rir_eval::eval(scalar, input);
            assert!(matches!(want, EvalOutcome::Return(..)), "{want:?}");
            let got = rir_eval::eval(packed, input);
            assert!(alike(&got, &want), "{input:?}\nscalar: {want:?}\npacked: {got:?}\n{}", packed.dump());
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            {
                let got = crate::pass_oracle_tests::run_entry(code.code.ptr(), packed, input);
                assert!(alike(&got, &want), "{input:?}\nscalar: {want:?}\nhost code: {got:?}\n{}", packed.dump());
            }
        }
        let _ = o;
    }

    fn words(xs: impl IntoIterator<Item = u32>) -> Vec<u8> {
        xs.into_iter().flat_map(u32::to_le_bytes).collect()
    }

    /// Two Vec4s of special values per input (every value in every lane of both), and room for one.
    fn vec4_inputs(out: bool) -> Vec<EvalInput> {
        (0..SPECIAL.len()).map(|s| EvalInput {
            args: (0..2 + usize::from(out)).map(|buf| Arg::Buf { buf, off: 0 }).collect(),
            bufs: [words((0..4).map(|k| SPECIAL[(s + k) % 12])), words((0..4).map(|k| SPECIAL[(5 * s + 7 * k + 3) % 12]))].into_iter()
                .chain(out.then(|| vec![0; 16])).collect(),
            ro: Vec::new(),
        }).collect()
    }

    /// Loads of the f32 fields of the Vec4s at `a` and `b`, interleaved (a.x, b.x, a.y, ...), the
    /// last two of `a` through `a + 8`; `store`: `a.x = b.x` after the first two pairs.
    fn interleaved_loads(f: &mut Func, a: VReg, b: VReg, store: bool, insts: &mut Vec<Inst>) -> ([VReg; 4], [VReg; 4]) {
        let (xs, ys): (Vec<_>, Vec<_>) = (0..4).map(|_| (f.vreg(Cls::F32), f.vreg(Cls::F32))).unzip();
        let upper = f.vreg(Cls::I);
        for k in 0..4 {
            if k == 2 {
                insts.push(Inst::IBinI(IOp::Add, U64, upper, a, 8));
                if store {
                    insts.push(Inst::Store(Mem::F32, a, 0, ys[0]));
                }
            }
            let (base, off) = if k < 2 { (a, 4 * k as i32) } else { (upper, 4 * k as i32 - 8) };
            insts.push(Inst::Load(Mem::F32, xs[k], base, off));
            insts.push(Inst::Load(Mem::F32, ys[k], b, 4 * k as i32));
        }
        (xs.try_into().unwrap(), ys.try_into().unwrap())
    }

    /// `out[k] = op(a[k], b[k])` over two Vec4s and the four fields of `out`.
    fn vec4_map(op: &str, store: bool) -> Func {
        let mut f = Func::new("vec4_map".into(), 0);
        let [a, b, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b, out]);
        f.block();
        let mut insts = Vec::new();
        let (xs, ys) = interleaved_loads(&mut f, a, b, store, &mut insts);
        let mut stores = Vec::new();
        for k in 0..4 {
            let (x, y, r) = (xs[k], ys[k], f.vreg(Cls::F32));
            match op {
                "add" => insts.push(Inst::FBin(FOp::Add, false, r, x, y)),
                "mul" => insts.push(Inst::FBin(FOp::Mul, false, r, x, y)),
                // x * y - x
                "fma" => insts.push(Inst::FMulAdd(false, true, false, r, x, y, x)),
                _ => {
                    let t = f.vreg(Cls::F32);
                    insts.extend([Inst::FUnary(FUn::RoundEven, false, t, x), Inst::FBin(FOp::Sub, false, r, t, y)]);
                }
            }
            stores.push(Inst::Store(Mem::F32, out, 4 * k as i32, r));
        }
        insts.extend(stores);
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret0;
        finish(&mut f);
        f
    }

    #[test]
    fn interleaved_vec4_fields_are_two_vector_loads() {
        let o = host();
        for op in ["add", "mul", "fma", "round"] {
            let scalar = vec4_map(op, false);
            let mut f = scalar.clone();
            let fused = op != "fma" || crate::opt::hardware_fma(&o);
            assert_eq!(pack_field_stores(&o, &mut f), fused, "{op}");
            f.verify().unwrap();
            if !fused {
                continue;
            }
            assert_eq!(count(&f, |i| matches!(i, Inst::VLoad(..))), 2, "{op}:\n{}", f.dump());
            assert_eq!(count(&f, |i| matches!(i, Inst::VStore(..))), 1, "{op}");
            assert_eq!(count(&f, |i| matches!(i, Inst::Load(..) | Inst::Store(..) | Inst::FBin(..) | Inst::FMulAdd(..) | Inst::FUnary(..))), 0, "{op}:\n{}", f.dump());
            assert_eq!(count(&f, |i| matches!(i, Inst::VFma(false, true, false, false, ..))), usize::from(op == "fma"));
            assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::FRound(VW::S, RoundTo::Even), ..))), usize::from(op == "round"));
            same_outcomes(&o, &scalar, &f, &vec4_inputs(true));
            // a store between the loads: each field is read where it was
            let mut interrupted = vec4_map(op, true);
            assert!(!pack_field_stores(&o, &mut interrupted), "{op}: a store between the loads");
            // RELAX_OPT=-f32slp: no 32-bit lanes
            let mut off = o.clone();
            off.opt = vec!["-f32slp".into()];
            assert!(!pack_field_stores(&off, &mut scalar.clone()), "{op}: -f32slp");
        }
    }

    /// makepad inspect remarks: a packed block is an `slp` win at its head, a run of field stores
    /// that does not pack a refusal, and a later refusal leaves a packed block's win alone. With
    /// the sink off the packers gather nothing (note_slp returns at `remark::on`).
    #[test]
    fn slp_remarks_name_wins_and_refusals() {
        use relax_backend::remark::{self, LoopRemark};
        let o = host();
        assert!(!remark::on());
        assert!(pack_field_stores(&o, &mut vec4_map("add", false)));
        let sink = remark::begin();
        let mut f = vec4_map("add", false);
        assert!(pack_field_stores(&o, &mut f));
        note_slp(&f, 0, 1, Some("no-f32-tree"));
        let mut interrupted = vec4_map("add", true);
        let n = interrupted.blocks.insts(0).len();
        interrupted.blocks.at_mut(0).set_all_pos(vec![2; n]);
        assert!(!pack_field_stores(&o, &mut interrupted));
        assert_eq!(remark::take(sink).loops, [
            LoopRemark { pos: 1, pass: "slp", stage: 0, done: true, reason: "" },
            LoopRemark { pos: 2, pass: "slp", stage: 0, done: false, reason: "no-field-tree" },
        ]);
    }

    /// A block no pack is found for comes out with the instruction kinds it holds, as a rebuilt one
    /// does: a kind only a removed instruction had is gone, and its packed bytes with it.
    #[test]
    fn a_refused_pack_leaves_the_block_its_own_kinds() {
        let mut doubles = Func::new("double_chain".into(), 0);
        let [p, mut sum, x] = [Cls::I, Cls::F64, Cls::F64].map(|c| doubles.vreg(c));
        doubles.set_params([p, sum, x]);
        doubles.set_rets([Cls::F64]);
        doubles.block();
        for _ in 0..12 {
            let next = doubles.vreg(Cls::F64);
            doubles.blocks.at_mut(0).push(Inst::FBin(FOp::Add, true, next, sum, x), 0);
            sum = next;
        }
        doubles.blocks[0].term = Term::Ret1(sum);
        finish(&mut doubles);
        type Pack = fn(&relax_session::Options, &mut Func) -> bool;
        let cases: [(Func, Pack); 3] =
            [(doubles, pack_double_trees), (vec4_dot(false, false, false), pack_quad_trees), (vec4_map("add", true), pack_field_stores)];
        for (mut f, pack) in cases {
            let want = f.blocks.insts(0).iter().fold(0, |m, i| m | op_mask_of(i));
            let p = f.params[0].vreg;
            let mut b = f.blocks.at_mut(0);
            b.insert(0, Inst::Copy(p, p, 8), 0);
            b.remove_range(0..1);
            assert_ne!(f.blocks[0].op_mask(), want, "{}", f.name());
            let before = f.dump();
            assert!(!pack(&host(), &mut f));
            assert_eq!((f.blocks[0].op_mask(), f.dump()), (want, before), "{}", f.name());
        }
    }

    /// `a · b` of two Vec4s: `(m0 + m1) + (m2 + m3)` (`balanced`) or `((m0 + m1) + m2) + m3`.
    fn vec4_dot(balanced: bool, store: bool, fast: bool) -> Func {
        let mut f = Func::new("vec4_dot".into(), 0);
        if fast {
            f.aux_mut().hints = relax_base::hints::RelaxHints::SIMD_FAST;
        }
        let [a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b]);
        f.set_rets([Cls::F32]);
        f.block();
        let mut insts = Vec::new();
        let (xs, ys) = interleaved_loads(&mut f, a, b, store, &mut insts);
        let m: [VReg; 4] = std::array::from_fn(|k| {
            let m = f.vreg(Cls::F32);
            insts.push(Inst::FBin(FOp::Mul, false, m, xs[k], ys[k]));
            m
        });
        let [s, t, r] = std::array::from_fn(|_| f.vreg(Cls::F32));
        insts.push(Inst::FBin(FOp::Add, false, s, m[0], m[1]));
        if balanced {
            insts.extend([Inst::FBin(FOp::Add, false, t, m[2], m[3]), Inst::FBin(FOp::Add, false, r, s, t)]);
        } else {
            insts.extend([Inst::FBin(FOp::Add, false, t, s, m[2]), Inst::FBin(FOp::Add, false, r, t, m[3])]);
        }
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret1(r);
        finish(&mut f);
        f
    }

    #[test]
    fn vec4_dot_packs_exact_pairs_and_fast_chains() {
        let o = host();
        for (balanced, fast) in [(true, false), (false, false), (false, true), (true, true)] {
            let scalar = vec4_dot(balanced, false, fast);
            let mut f = scalar.clone();
            let packed = balanced || fast;
            assert_eq!(pack_quad_trees(&o, &mut f), packed, "balanced {balanced}, fast {fast}");
            f.verify().unwrap();
            if !packed {
                continue;
            }
            assert_eq!(count(&f, |i| matches!(i, Inst::VLoad(..))), 2, "{}", f.dump());
            assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::FMul(VW::S, _), ..))), 1);
            assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::ShufS(_), ..))), 2);
            assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::FAdd(VW::S, _), ..))), 2);
            assert_eq!(count(&f, |i| matches!(i, Inst::Load(..) | Inst::FBin(..))), 0, "{}", f.dump());
            // a fast chain adds as the balanced sum does
            same_outcomes(&o, &vec4_dot(true, false, false), &f, &vec4_inputs(false));
            let mut interrupted = vec4_dot(balanced, true, fast);
            assert!(!pack_quad_trees(&o, &mut interrupted), "a store between the loads");
            let mut off = o.clone();
            off.opt = vec!["-f32slp".into()];
            let mut g = scalar.clone();
            assert!(!pack_expressions(&off, &mut g) || count(&g, |i| matches!(i, Inst::VX(VX::ShufS(_), ..))) == 0, "-f32slp");
        }
    }

    #[test]
    fn four_values_later_code_reads_are_one_tree() {
        // r[k] = sqrt(x[k] * x[k] + 0.5), stored 8 bytes apart (no adjacent fields)
        let mut f = Func::new("quad".into(), 0);
        let [a, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, out]);
        f.block();
        let half = f.vreg(Cls::F32);
        let mut insts = vec![Inst::Fconst(half, 0.5f32.to_bits() as u64, false)];
        let xs: [VReg; 4] = std::array::from_fn(|_| f.vreg(Cls::F32));
        // the loads in any order
        for k in (0..4).rev() {
            insts.push(Inst::Load(Mem::F32, xs[k], a, 4 * k as i32));
        }
        let mut stores = Vec::new();
        for (k, &x) in xs.iter().enumerate() {
            let [sq, s, r] = std::array::from_fn(|_| f.vreg(Cls::F32));
            insts.extend([
                Inst::FBin(FOp::Mul, false, sq, x, x),
                Inst::FBin(FOp::Add, false, s, sq, half),
                Inst::FUnary(FUn::Sqrt, false, r, s),
            ]);
            stores.push(Inst::Store(Mem::F32, out, 24 - 8 * k as i32, r));
        }
        insts.extend(stores);
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret0;
        finish(&mut f);
        let o = host();
        let scalar = f.clone();
        assert!(!pack_field_stores(&o, &mut f));
        assert!(pack_quad_trees(&o, &mut f));
        f.verify().unwrap();
        assert_eq!(count(&f, |i| matches!(i, Inst::VLoad(..))), 1, "{}", f.dump());
        assert_eq!(count(&f, |i| matches!(i, Inst::VConst(_, k) if *k == 0.5f32.to_bits())), 1);
        assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::FSqrt(VW::S, _), ..))), 1);
        assert_eq!(count(&f, |i| matches!(i, Inst::VExtract(..))), 4);
        let inputs: Vec<_> = (0..SPECIAL.len()).map(|s| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }],
            bufs: vec![words((0..4).map(|k| SPECIAL[(s + 5 * k) % 12])), vec![0; 32]],
            ro: Vec::new(),
        }).collect();
        same_outcomes(&o, &scalar, &f, &inputs);
    }

    /// `out[k] = ((a[k] op b[k]) + 7) << 3` of 32-bit integers, the last also returned.
    fn i32x4_map(op: IOp, signed: bool) -> Func {
        let ty = IntTy { bits: 32, signed };
        let mut f = Func::new("i32x4_map".into(), 0);
        let [a, b, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b, out]);
        f.set_rets([Cls::I]);
        f.block();
        let mut insts = Vec::new();
        let (xs, ys): (Vec<_>, Vec<_>) = (0..4).map(|k| {
            let (x, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
            insts.extend([Inst::Load(Mem::Int(4, signed), x, a, 4 * k), Inst::Load(Mem::Int(4, signed), y, b, 4 * k)]);
            (x, y)
        }).unzip();
        let mut rs = Vec::new();
        for k in 0..4 {
            let [t, u, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            insts.extend([Inst::IBin(op, ty, t, xs[k], ys[k]), Inst::IBinI(IOp::Add, ty, u, t, 7), Inst::IBinI(IOp::Shl, ty, r, u, 3)]);
            rs.push(r);
        }
        for (k, &r) in rs.iter().enumerate() {
            insts.push(Inst::Store(Mem::Int(4, !signed), out, 4 * k as i32, r));
        }
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret1(rs[3]);
        finish(&mut f);
        f
    }

    #[test]
    fn i32x4_field_stores_pack_wrapping_lanes() {
        let o = host();
        let edges = [0, 1, u32::MAX, 0x8000_0000, 0x7fff_ffff, 0x8000_0001, 0x1234_5678, 0xdead_beef, 3, 0xffff_0000];
        for (op, vx) in [(IOp::Add, VX::Add(VW::S)), (IOp::Mul, VX::MulLo(VW::S)), (IOp::Xor, VX::Xor)] {
            for signed in [true, false] {
                let scalar = i32x4_map(op, signed);
                let mut f = scalar.clone();
                assert!(pack_field_stores(&o, &mut f), "{op:?} {signed}");
                f.verify().unwrap();
                assert_eq!(count(&f, |i| matches!(i, Inst::VLoad(..))), 2, "{}", f.dump());
                assert_eq!(count(&f, |i| matches!(i, Inst::VStore(..))), 1);
                // (an add's immediate is one more)
                assert_eq!(count(&f, |i| matches!(i, Inst::VX(x, ..) if *x == vx)), 1 + usize::from(matches!(op, IOp::Add)));
                assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::ShlI(VW::S, 3), ..))), 1);
                assert_eq!(count(&f, |i| matches!(i, Inst::VConst(_, 7))), 1);
                assert_eq!(count(&f, |i| matches!(i, Inst::Load(..) | Inst::Store(..) | Inst::IBin(..) | Inst::IBinI(..))), 0, "{}", f.dump());
                // the returned lane, extended as its scalar was
                assert_eq!(count(&f, |i| matches!(i, Inst::VExtract(_, _, 3))), usize::from(signed));
                assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::Extract(VW::S, 3), ..))), usize::from(!signed));
                let inputs: Vec<_> = (0..edges.len()).map(|s| EvalInput {
                    args: (0..3).map(|buf| Arg::Buf { buf, off: 0 }).collect(),
                    bufs: vec![words((0..4).map(|k| edges[(s + k) % 10])), words((0..4).map(|k| edges[(3 * s + 7 * k + 1) % 10])), vec![0; 16]],
                    ro: Vec::new(),
                }).collect();
                same_outcomes(&o, &scalar, &f, &inputs);
            }
        }
    }

    #[test]
    fn invariant_scalar_broadcasts_move_in_front_of_their_loop() {
        for invariant in [true, false] {
            // b0 -> b1: [p] = [p] * splat(s); p += 16; n -= 1, while n != 0
            let mut f = Func::new("splat_loop".into(), 0);
            let [p, n] = std::array::from_fn(|_| f.vreg(Cls::I));
            let s = f.vreg(Cls::F32);
            let [k, x, y] = std::array::from_fn(|_| f.vreg(Cls::V128));
            f.set_params([p, n]);
            for _ in 0..3 {
                f.block();
            }
            f.blocks.at_mut(0).push(Inst::Fconst(s, 1.5f32.to_bits() as u64, false), 0);
            f.blocks[0].term = Term::Jump(1);
            if !invariant {
                f.blocks.at_mut(1).push(Inst::FBin(FOp::Mul, false, s, s, s), 0);
            }
            f.blocks.at_mut(1).extend([
                Inst::VSplat(k, s),
                Inst::VLoad(x, p, 0),
                Inst::VX(VX::FMul(VW::S, NanBits::Host), y, x, k),
                Inst::VStore(p, 0, y),
                Inst::IBinI(IOp::Add, U64, p, p, 16),
                Inst::IBinI(IOp::Sub, U64, n, n, 1),
            ], 0);
            f.blocks[1].term = Term::Branch(n, 1, 2);
            f.blocks[2].term = Term::Ret0;
            finish(&mut f);
            hoist_constant_splats(&Options::default(), &mut f, &FxHashMap::default());
            f.verify().unwrap();
            assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::VSplat(..))), invariant, "{}", f.dump());
            assert_eq!(f.blocks.insts(1).iter().any(|i| matches!(i, Inst::VSplat(..))), !invariant);
            assert_eq!(f.blocks.pos(0).len(), f.blocks.insts(0).len());
        }
    }

    /// The host's options with every extension it has: x86-64 with AVX2 runs 256-bit code.
    fn host_all() -> Options {
        let o = Options::default();
        #[cfg(target_arch = "x86_64")]
        let o = Options { cpu: relax_backend::x64::detect_cpu(&o), ..o };
        o
    }

    /// x86-64 with AVX2, on any host: the vectorisers make 256-bit vectors.
    fn avx2() -> Options {
        let mut o = Options::default();
        o.target = "x86_64-unknown-linux-gnu".into();
        o.cpu.avx = true;
        o.cpu.avx2 = true;
        o
    }

    /// `*dst++ = *a++ ^ *b++` for i < n.
    fn byte_xor_loop() -> Func {
        let mut f = Func::new("bytes".into(), 0);
        let [dst, a, b, n] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [i, c, x, y, z] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([dst, a, b, n]);
        for _ in 0..4 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(i, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Lt, false, c, i, n)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![
            Inst::Load(Mem::Int(1, false), x, a, 0),
            Inst::Load(Mem::Int(1, false), y, b, 0),
            Inst::IBin(IOp::Xor, IntTy { bits: 8, signed: false }, z, x, y),
            Inst::Store(Mem::Int(1, false), dst, 0, z),
            Inst::IBinI(IOp::Add, U64, a, a, 1),
            Inst::IBinI(IOp::Add, U64, b, b, 1),
            Inst::IBinI(IOp::Add, U64, dst, dst, 1),
            Inst::IBinI(IOp::Add, U64, i, i, 1),
        ], 0);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret0;
        finish(&mut f);
        f
    }

    #[test]
    fn zipped_byte_slices_become_vectors_once_their_loop_is_rotated() {
        let mut f = crate::pass_oracle_tests::byte_zip().func;
        assert!(relax_backend::passes::rotate_loops_with_analysis(&mut f, &mut FuncAnalysis::new()));
        assert_eq!(count(&f, |i| matches!(i, Inst::Mov(..))), 0, "{}", f.dump());
        assert!(vectorize_stream_maps(&avx2(), &mut f), "{}", f.dump());
        f.verify().unwrap();
        // the byte counter is its own offset
        assert_eq!(count(&f, |i| matches!(i, Inst::IBinI(IOp::Shl, ..))), 0, "{}", f.dump());
    }

    #[test]
    fn wasm_packs_three_lanes_only_with_space_for_four() {
        let options = Options { target: "wasm32-unknown-unknown".into(), ..Options::default() };
        for (size, mask, pack) in [(64, 3, true), (60, 3, false), (64, 7, false)] {
            let mut f = Func::new("columns".into(), 0);
            let [src, index, col, bytes, base, out] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [scale, bias] = std::array::from_fn(|_| f.vreg(Cls::F32));
            f.set_params([index, out, scale, bias]);
            let slot = f.slot(size, 4);
            f.block();
            let mut code = vec![
                Inst::SlotAddr(src, slot),
                Inst::IBinI(IOp::And, U32, col, index, mask),
                Inst::IBinI(IOp::Shl, U32, bytes, col, 4),
                Inst::IBin(IOp::Add, U32, base, src, bytes),
            ];
            let mut adds = Vec::new();
            let mut stores = Vec::new();
            for off in [0, 4, 8] {
                let [x, y, z] = std::array::from_fn(|_| f.vreg(Cls::F32));
                code.push(Inst::Load(Mem::F32, x, base, off));
                code.push(Inst::FBin(FOp::Mul, false, y, x, scale));
                adds.push(Inst::FBin(FOp::Add, false, z, y, bias));
                stores.push(Inst::Store(Mem::F32, out, off, z));
            }
            code.extend(adds);
            code.extend(stores);
            f.blocks.at_mut(0).set_insts(code, 0);
            f.blocks[0].term = Term::Ret0;
            finish(&mut f);
            assert_eq!(wasm_triples(&options, &mut f), pack);
            assert_eq!(count(&f, |i| matches!(i, Inst::VLoad(..))), usize::from(pack));
            assert_eq!(count(&f, |i| matches!(i, Inst::VExtract(..))), 3 * usize::from(pack));
            assert_eq!(count(&f, |i| matches!(i, Inst::VFma(..))), 0);
            f.verify().unwrap();
        }
    }

    #[test]
    fn wasm_map_guards_addresses_and_keeps_a_scalar_tail() {
        let mut options = Options { target: "wasm32-unknown-unknown".into(), ..Options::default() };
        let mut f = Func::new("xor".into(), 0);
        let [dst, src, n, key, i, c, offset, p, q, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([dst, src, n, key]);
        for _ in 0..4 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(i, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Lt, false, c, i, n)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![
            Inst::IBinI(IOp::Shl, U32, offset, i, 2),
            Inst::IBin(IOp::Add, U32, p, src, offset),
            Inst::IBin(IOp::Add, U32, q, dst, offset),
            Inst::Load(Mem::Int(4, false), x, p, 0),
            Inst::IBin(IOp::Xor, U32, y, x, key),
            Inst::Store(Mem::Int(4, false), q, 0, y),
            Inst::IBinI(IOp::Add, U32, i, i, 1),
        ], 0);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret0;
        finish(&mut f);
        options.no_vectorize = true;
        assert!(!wasm_maps(&options, &mut f));
        options.no_vectorize = false;
        assert!(wasm_maps(&options, &mut f));
        assert_eq!(count(&f, |i| matches!(i, Inst::Iconst(_, 0x1_0000_0000))), 2);
        assert!(count(&f, |i| matches!(i, Inst::VStore(..) | Inst::VStoreX(..))) > 0);
        assert_eq!(count(&f, |i| matches!(i, Inst::Store(..))), 1);
        f.verify().unwrap();
    }

    #[test]
    fn byte_stream_map_is_256_bit_with_avx2() {
        let scalar = byte_xor_loop();
        let mut f = scalar.clone();
        assert!(vectorize_stream_maps(&avx2(), &mut f), "{}", f.dump());
        f.verify().unwrap();
        let xors = |f: &Func, cls: Cls| count(f, |i| matches!(*i, Inst::VX(VX::Xor, d, ..) if f.cls(d) == cls));
        let y = |v: VReg| f.cls(v) == Cls::V256;
        // 32 bytes a vector, and one 16-byte step when fewer are left
        assert!(xors(&f, Cls::V256) > 0 && xors(&f, Cls::V128) > 0, "{}", f.dump());
        assert!(count(&f, |i| matches!(*i, Inst::VLoad(d, ..) if y(d))) > 0 && count(&f, |i| matches!(*i, Inst::VStore(_, _, v) if y(v))) > 0, "{}", f.dump());
        // RELAX_OPT=-v256, or no AVX2: 16 bytes
        let mut off = avx2();
        off.opt.push("-v256".into());
        let mut avx = avx2();
        avx.cpu.avx2 = false;
        for o in [off, avx] {
            let mut g = scalar.clone();
            assert!(vectorize_stream_maps(&o, &mut g));
            assert!(g.vregs.iter().all(|v| v.cls() != Cls::V256) && xors(&g, Cls::V128) > 0, "{}", g.dump());
        }
        // x64: the xor on ymm registers, and the upper state cleared for the caller
        #[cfg(not(target_arch = "aarch64"))]
        {
            let c = relax_backend::x64::compile(&avx2(), &f, &relax_backend::x64::Env::standalone(true)).unwrap();
            let code = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
            assert!(code.iter().any(|i| i.mnem.contains("xor") && i.ops.contains("ymm")), "{:?}", code.iter().map(|i| i.text()).collect::<Vec<_>>());
            assert!(code.iter().any(|i| i.mnem == "vzeroupper"));
        }
        // every length; destinations over either source at several distances
        let mut inputs = Vec::new();
        for len in (0u64..=65).chain([95, 96, 100, 127, 128]) {
            inputs.push(EvalInput {
                args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::Buf { buf: 2, off: 0 }, Arg::I(len)],
                bufs: vec![vec![0; 128], (0..128).map(|k| (k * 37 + 11) as u8).collect(), (0..128).map(|k| (k * 101 + 3) as u8).collect()],
                ro: Vec::new(),
            });
        }
        for (d, s, len) in [(1u32, 0u32, 64u64), (0, 1, 64), (16, 0, 70), (0, 17, 70), (32, 0, 90), (5, 5, 40)] {
            inputs.push(EvalInput {
                args: vec![Arg::Buf { buf: 0, off: d }, Arg::Buf { buf: 0, off: s }, Arg::Buf { buf: 1, off: 0 }, Arg::I(len)],
                bufs: vec![(0..192).map(|k| (k * 13 + 1) as u8).collect(), (0..128).map(|k| (k * 7 + 5) as u8).collect()],
                ro: Vec::new(),
            });
        }
        same_outcomes(&host_all(), &scalar, &f, &inputs);
    }

    /// x86-64 with AVX-512 (and its byte lanes), on any host.
    fn avx512() -> Options {
        let mut o = avx2();
        o.cpu.avx512 = true;
        o.cpu.avx512bw = true;
        o
    }

    #[test]
    fn masked_trip_skips_scalar_and_masked_vector_tails() {
        let inputs: Vec<_> = (0..70u64).map(|len| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(len)],
            bufs: vec![words(0..70)], ro: vec![],
        }).collect();
        for (start, rotated) in [(0, false), (0, true), (1, false), (4, true)] {
            let mut scalar = Func::new("aligned_map".into(), 0);
            let [p, n, i, x, y, c, enter] = std::array::from_fn(|_| scalar.vreg(Cls::I));
            scalar.set_params([p, n]);
            for _ in 0..4 { scalar.block(); }
            scalar.blocks.at_mut(0).set_insts(vec![Inst::Iconst(i, start), Inst::IBinI(IOp::And, U64, n, n, -4)], 0);
            scalar.blocks[0].term = Term::Jump(1);
            scalar.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Lt, false, c, i, n)], 0);
            scalar.blocks[1].term = Term::Branch(c, 2, 3);
            scalar.blocks.at_mut(2).set_insts(vec![
                Inst::Load(Mem::Int(4, false), x, p, 0),
                Inst::IBinI(IOp::Add, U32, y, x, 7),
                Inst::Store(Mem::Int(4, false), p, 0, y),
                Inst::IBinI(IOp::Add, U64, p, p, 4),
                Inst::IBinI(IOp::Add, U64, i, i, 1),
            ], 0);
            scalar.blocks[2].term = Term::Jump(1);
            if rotated {
                scalar.blocks.at_mut(0).push(Inst::ICmp(Cond::Lt, false, enter, i, n), 0);
                scalar.blocks[0].term = Term::Branch(enter, 2, 3);
                scalar.blocks.at_mut(1).clear();
                scalar.blocks[1].term = Term::Unreachable;
                scalar.blocks.at_mut(2).push(Inst::ICmp(Cond::Lt, false, c, i, n), 0);
                scalar.blocks[2].term = Term::Branch(c, 2, 3);
            }
            scalar.blocks[3].term = Term::Ret0;
            finish(&mut scalar);
            let mut f = scalar.clone();
            assert!(vectorize_stream_maps(&avx512(), &mut f));
            f.verify().unwrap();
            let head = if rotated { 2 } else { 1 };
            // The two entry guards still have their scalar fallback.
            let mut work = f.blocks.iter().skip(scalar.blocks.len() + 2);
            assert_eq!(work.any(|b| b.term.succs(&f.ops).any(|s| s == head)), start == 1, "{}", f.dump());
            assert_eq!(count(&f, |i| matches!(i, Inst::VMaskStore(..))), usize::from(start == 1));
            same_outcomes(&host_all(), &scalar, &f, &inputs);
        }
    }

    /// Why: with AVX-512 the elements fewer than a vector's (all of a run that short) take one
    /// masked iteration instead of the scalar loop, its lanes past the end touching no memory and
    /// adding nothing to a sum; RELAX_OPT=-vmask, byte lanes without AVX512BW, and a sum whose
    /// identity is not zero (an AND) keep the scalar tail. Every length gives the scalar outcome.
    #[test]
    fn stream_tails_take_one_masked_iteration_with_avx512() {
        let masks = |f: &Func, w: VW| count(f, |i| matches!(*i, Inst::VMaskLoad(.., x, _) | Inst::VMaskStore(.., x, _) if x == w));
        let scalar = byte_xor_loop();
        let mut f = scalar.clone();
        assert!(vectorize_stream_maps(&avx512(), &mut f), "{}", f.dump());
        f.verify().unwrap();
        // both loads and the store
        assert_eq!(masks(&f, VW::B), 3, "{}", f.dump());
        let mut off = avx512();
        off.opt.push("-vmask".into());
        let mut no_bw = avx512();
        no_bw.cpu.avx512bw = false;
        for o in [off, no_bw] {
            let mut g = scalar.clone();
            assert!(vectorize_stream_maps(&o, &mut g));
            assert_eq!(masks(&g, VW::B), 0, "{}", g.dump());
        }
        let inputs: Vec<EvalInput> = (0..70u64).map(|len| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::Buf { buf: 2, off: 0 }, Arg::I(len)],
            bufs: vec![vec![0; len as usize], (0..len).map(|k| (k * 37 + 11) as u8).collect(), (0..len).map(|k| (k * 101 + 3) as u8).collect()],
            ro: Vec::new(),
        }).collect();
        same_outcomes(&host_all(), &scalar, &f, &inputs);
        // `sum op= *p++` while --n != 0, over u32
        for (op, masked) in [(IOp::Add, true), (IOp::Xor, true), (IOp::And, false)] {
            let mut f = Func::new("u32_fold".into(), 0);
            let [p, n, sum, x, again] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p, n, sum]);
            f.set_rets([Cls::I]);
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(vec![
                Inst::Load(Mem::Int(4, false), x, p, 0),
                Inst::IBin(op, U32, sum, sum, x),
                Inst::IBinI(IOp::Add, U64, p, p, 4),
                Inst::IBinI(IOp::Sub, U64, n, n, 1),
                Inst::ICmpI(Cond::Ne, false, again, n, 0),
            ], 0);
            f.blocks[1].term = Term::Branch(again, 1, 2);
            f.blocks[2].term = Term::Ret1(sum);
            finish(&mut f);
            let scalar = f.clone();
            assert!(vectorize_stream_maps(&avx512(), &mut f), "{op:?}");
            f.verify().unwrap();
            assert_eq!(masks(&f, VW::S), usize::from(masked), "{op:?}\n{}", f.dump());
            let inputs: Vec<EvalInput> = (1..40u32).map(|len| EvalInput {
                args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(len.into()), Arg::I(0x0123_4567)],
                bufs: vec![words((0..len).map(|k| k.wrapping_mul(0x9e37_79b9) ^ 0xffff_0f0f))],
                ro: Vec::new(),
            }).collect();
            same_outcomes(&host_all(), &scalar, &f, &inputs);
        }
    }

    /// `*dst++ = *a++ * k` for i < n, over f64 (`k` defined ahead of the loop).
    fn f64_scale_loop() -> Func {
        let mut f = Func::new("f64_scale".into(), 0);
        let [dst, a, n, i, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [k, x, y] = std::array::from_fn(|_| f.vreg(Cls::F64));
        f.set_params([dst, a, n]);
        for _ in 0..4 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(i, 0), Inst::Fconst(k, (-2.5f64).to_bits(), true)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Lt, false, c, i, n)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![
            Inst::Load(Mem::F64, x, a, 0),
            Inst::FBin(FOp::Mul, true, y, x, k),
            Inst::Store(Mem::F64, dst, 0, y),
            Inst::IBinI(IOp::Add, U64, a, a, 8),
            Inst::IBinI(IOp::Add, U64, dst, dst, 8),
            Inst::IBinI(IOp::Add, U64, i, i, 1),
        ], 0);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret0;
        finish(&mut f);
        f
    }

    /// Why: with AVX-512 a stream loop's main loop runs 512-bit vectors, but only for a run of a
    /// 512-bit vector's elements or more: from the entry, past every `trip >= 64 / size` test on
    /// its false side only, no instruction touches a 512-bit value, so a short buffer never wakes
    /// the zmm registers. RELAX_OPT=-v512, and byte lanes without AVX512BW, keep the 256-bit
    /// loops. Every length gives the scalar outcome.
    #[test]
    fn stream_loops_are_512_bit_only_from_a_whole_zmm_vector() {
        let zmm = |f: &Func, i: &Inst| {
            let (mut used, mut made) = (false, false);
            i.for_uses_defs(&f.ops, |v| used |= f.cls(v) == Cls::V512, |v| made |= f.cls(v) == Cls::V512);
            used || made
        };
        // the blocks a run of fewer than `lanes` elements reaches
        let short_reach = |f: &Func, lanes: i64| {
            let mut seen = vec![false; f.blocks.len()];
            let mut work = vec![0u32];
            while let Some(b) = work.pop() {
                if std::mem::replace(&mut seen[b as usize], true) { continue; }
                let block = f.blocks.at(b as usize);
                let short = match (block.insts.last(), &block.term) {
                    (Some(&Inst::ICmpI(Cond::Ge, false, c, _, k)), &Term::Branch(t, _, e)) if t == c && k == lanes => Some(e),
                    _ => None,
                };
                match short {
                    Some(e) => work.push(e),
                    None => work.extend(block.term.succs(&f.ops)),
                }
            }
            seen
        };
        let check = |f: &Func, lanes: i64| {
            f.verify().unwrap();
            let seen = short_reach(f, lanes);
            assert!(f.blocks.iter().flat_map(|b| b.insts).any(|i| zmm(f, i)), "{}", f.dump());
            for (b, block) in f.blocks.iter().enumerate().filter(|&(b, _)| seen[b]) {
                assert!(!block.insts.iter().any(|i| zmm(f, i)), "block {b} on a short run's path: {}", f.dump());
            }
        };
        let mut off = avx512();
        off.opt.push("-v512".into());
        let mut no_bw = avx512();
        no_bw.cpu.avx512bw = false;
        // bytes: 64 a vector
        let scalar = byte_xor_loop();
        let mut f = scalar.clone();
        assert!(vectorize_stream_maps(&avx512(), &mut f), "{}", f.dump());
        check(&f, 64);
        for o in [off.clone(), no_bw] {
            let mut g = scalar.clone();
            assert!(vectorize_stream_maps(&o, &mut g));
            assert!(g.vregs.iter().all(|v| v.cls() != Cls::V512) && g.vregs.iter().any(|v| v.cls() == Cls::V256), "{}", g.dump());
        }
        let inputs: Vec<EvalInput> = (0..140u64).map(|len| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::Buf { buf: 2, off: 0 }, Arg::I(len)],
            bufs: vec![vec![0; len as usize], (0..len).map(|k| (k * 37 + 11) as u8).collect(), (0..len).map(|k| (k * 101 + 3) as u8).collect()],
            ro: Vec::new(),
        }).collect();
        same_outcomes(&host_all(), &scalar, &f, &inputs);
        // f64 times an invariant: 8 a vector, the invariant broadcast to all eight lanes
        let scalar = f64_scale_loop();
        let mut f = scalar.clone();
        assert!(vectorize_stream_maps(&avx512(), &mut f), "{}", f.dump());
        check(&f, 8);
        let mut g = scalar.clone();
        assert!(vectorize_stream_maps(&off, &mut g));
        assert!(g.vregs.iter().all(|v| v.cls() != Cls::V512) && g.vregs.iter().any(|v| v.cls() == Cls::V256), "{}", g.dump());
        let inputs: Vec<EvalInput> = (0..140u64).map(|len| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::I(len)],
            bufs: vec![vec![0; 8 * len as usize], (0..len).flat_map(|k| ((k as f64 - 60.0) * 0.75).to_le_bytes()).collect()],
            ro: Vec::new(),
        }).collect();
        same_outcomes(&host_all(), &scalar, &f, &inputs);
        // a u32 sum (`sum += *p++` while --n != 0): 16 a vector, the partials folded through 256 bits
        let mut f = Func::new("u32_sum".into(), 0);
        let [p, n, sum, x, again] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, n, sum]);
        f.set_rets([Cls::I]);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::Load(Mem::Int(4, false), x, p, 0),
            Inst::IBin(IOp::Add, U32, sum, sum, x),
            Inst::IBinI(IOp::Add, U64, p, p, 4),
            Inst::IBinI(IOp::Sub, U64, n, n, 1),
            Inst::ICmpI(Cond::Ne, false, again, n, 0),
        ], 0);
        f.blocks[1].term = Term::Branch(again, 1, 2);
        f.blocks[2].term = Term::Ret1(sum);
        finish(&mut f);
        let scalar = f.clone();
        assert!(vectorize_stream_maps(&avx512(), &mut f), "{}", f.dump());
        check(&f, 16);
        let inputs: Vec<EvalInput> = (1..141u32).map(|len| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(len.into()), Arg::I(0x0123_4567)],
            bufs: vec![words((0..len).map(|k| k.wrapping_mul(0x9e37_79b9) ^ 0xffff_0f0f))],
            ro: Vec::new(),
        }).collect();
        same_outcomes(&host_all(), &scalar, &f, &inputs);
    }

    /// `out.k = op(a.k, b.k)` over eight f32 fields (`double`: four f64 fields).
    fn vec8_map(double: bool, op: FOp) -> Func {
        let (cls, mem, size, lanes) = if double { (Cls::F64, Mem::F64, 8, 4) } else { (Cls::F32, Mem::F32, 4, 8) };
        let mut f = Func::new("vec8_map".into(), 0);
        let [a, b, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b, out]);
        f.block();
        let (mut insts, mut stores) = (Vec::new(), Vec::new());
        for k in 0..lanes {
            let [x, y, r] = std::array::from_fn(|_| f.vreg(cls));
            insts.extend([Inst::Load(mem, x, a, size * k), Inst::Load(mem, y, b, size * k), Inst::FBin(op, double, r, x, y)]);
            stores.push(Inst::Store(mem, out, size * k, r));
        }
        insts.extend(stores);
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret0;
        finish(&mut f);
        f
    }

    /// Two Vec8s (`double`: Vec4s of f64) of special values per input, and room for one.
    fn vec8_inputs(double: bool) -> Vec<EvalInput> {
        const F64: [f64; 12] = [0.0, -0.0, 1.5, -2.25, 1.0e300, -1.0e300, 5.0e-324, 3.0e-310, 7.0, -1.0e-3, 1.0e10, 0.125];
        let lane = |k: usize| if double { F64[k % 12].to_le_bytes().to_vec() } else { SPECIAL[k % 12].to_le_bytes().to_vec() };
        let n = if double { 4 } else { 8 };
        (0..12).map(|s| EvalInput {
            args: (0..3).map(|buf| Arg::Buf { buf, off: 0 }).collect(),
            bufs: vec![(0..n).flat_map(|k| lane(s + k)).collect(), (0..n).flat_map(|k| lane(5 * s + 7 * k + 3)).collect(), vec![0; 32]],
            ro: Vec::new(),
        }).collect()
    }

    #[test]
    fn eight_f32_or_four_f64_fields_are_one_256_bit_store_with_avx2() {
        let mut avx = avx2();
        avx.cpu.avx2 = false;
        for double in [false, true] {
            let scalar = vec8_map(double, FOp::Add);
            let mut f = scalar.clone();
            assert!(pack_field_stores(&avx2(), &mut f));
            f.verify().unwrap();
            let y = |v: VReg| f.cls(v) == Cls::V256;
            assert_eq!(count(&f, |i| matches!(*i, Inst::VStore(_, _, v) if y(v))), 1, "{}", f.dump());
            assert_eq!(count(&f, |i| matches!(*i, Inst::VLoad(d, ..) if y(d))), 2, "{}", f.dump());
            assert_eq!(count(&f, |i| matches!(i, Inst::Load(..) | Inst::Store(..) | Inst::FBin(..))), 0, "{}", f.dump());
            same_outcomes(&host_all(), &scalar, &f, &vec8_inputs(double));
            // without AVX2, or with an op the back end has no 256-bit form of (minNum): 16 bytes
            // at a time
            for (o, op) in [(&avx, FOp::Add), (&avx2(), FOp::Min)] {
                let scalar = vec8_map(double, op);
                let mut g = scalar.clone();
                assert!(pack_field_stores(o, &mut g));
                g.verify().unwrap();
                assert!(g.vregs.iter().all(|v| v.cls() != Cls::V256), "{}", g.dump());
                assert_eq!(count(&g, |i| matches!(i, Inst::VStore(..))), 2, "{}", g.dump());
                assert_eq!(count(&g, |i| matches!(i, Inst::Store(..))), 0, "{}", g.dump());
                // (minNum's zero sign is unspecified, `VX::FMinNum`: Add's halves give the outcome)
                if op == FOp::Add {
                    same_outcomes(&host_all(), &scalar, &g, &vec8_inputs(double));
                }
            }
            // a lower half that copies `a`'s fields (nothing to pack): the upper half's vector
            // after the first field's own store
            let lanes = if double { 4 } else { 8 };
            for o in [&avx, &avx2()] {
                let mut scalar = vec8_map(double, FOp::Add);
                for k in 0..lanes / 2 {
                    let Inst::Load(_, x, ..) = scalar.blocks.insts(0)[3 * k] else { unreachable!() };
                    let mut store = scalar.blocks.inst_mut(0, 3 * lanes + k);
                    let Inst::Store(_, _, _, r) = &mut *store else { unreachable!() };
                    *r = x;
                }
                let mut g = scalar.clone();
                assert!(pack_field_stores(o, &mut g));
                g.verify().unwrap();
                assert!(g.vregs.iter().all(|v| v.cls() != Cls::V256), "{}", g.dump());
                assert_eq!(count(&g, |i| matches!(i, Inst::VStore(..))), 1, "{}", g.dump());
                assert_eq!(count(&g, |i| matches!(i, Inst::Store(..))), lanes / 2, "{}", g.dump());
                same_outcomes(&host_all(), &scalar, &g, &vec8_inputs(double));
            }
        }
    }

    /// A loop over `ty`s: `each` folds a load into the running value of type `acc`. `fixed`: the end
    /// is that many bytes behind the start, else `n` elements; the head tests for an empty run.
    fn fold_loop(ty: IntTy, acc: IntTy, fixed: Option<i64>, each: &dyn Fn(&mut Func, &mut Vec<Inst>, VReg, VReg, VReg)) -> Func {
        let mut f = Func::new("fold".into(), 0);
        let [p, n, key, seed] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, n, key, seed]);
        f.set_rets([Cls::I]);
        let [q, end, bytes, sum, x, c, again, walked, mixed, both] = std::array::from_fn(|_| f.vreg(Cls::I));
        for _ in 0..4 { f.block(); }
        let size = i64::from(ty.bits / 8);
        f.blocks.at_mut(0).set_insts(match fixed {
            Some(b) => vec![Inst::IBinI(IOp::Add, U64, end, p, b)],
            None => vec![Inst::IBinI(IOp::Mul, U64, bytes, n, size), Inst::IBin(IOp::Add, U64, end, p, bytes)],
        }, 0);
        f.blocks.at_mut(0).extend([Inst::Mov(q, p), Inst::Conv(Conv::IntToInt(acc), sum, seed)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Ne, false, c, q, end)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        let mut body = vec![Inst::Load(Mem::Int(ty.bits / 8, ty.signed), x, q, 0)];
        each(&mut f, &mut body, sum, x, key);
        body.extend([Inst::IBinI(IOp::Add, U64, q, q, size), Inst::ICmp(Cond::Ne, false, again, q, end)]);
        f.blocks.at_mut(2).set_insts(body, 0);
        f.blocks[2].term = Term::Branch(again, 2, 3);
        // the total and how far the loop walked
        f.blocks.at_mut(3).set_insts(vec![Inst::IBin(IOp::Sub, U64, walked, q, p), Inst::IBinI(IOp::Mul, U64, mixed, walked, 0x1e37_79b9_7f4a_7c15), Inst::IBin(IOp::Xor, U64, both, mixed, sum)], 0);
        f.blocks[3].term = Term::Ret1(both);
        finish(&mut f);
        f
    }

    /// Lengths and data for `fold_loop`: words around the key, whose differences sit in either half.
    fn fold_inputs(ty: IntTy, fixed: Option<i64>) -> Vec<EvalInput> {
        let size = usize::from(ty.bits / 8);
        let lens: Vec<usize> = match fixed { Some(b) => vec![b as usize / size; 24], None => (0..40).chain([63, 64, 65, 130]).collect() };
        lens.iter().enumerate().map(|(s, &len)| {
            let key: u64 = [0x8000_0001_ffff_fff0, 7, 0xffff_ffff_ffff_ff80][s % 3];
            let word = |k: usize| match (k * 7 + s) % 11 {
                0 if s % 2 == 0 => key,
                1 => key ^ 1 << 63,
                2 => key.wrapping_add(1),
                3 => key.wrapping_sub(1),
                _ => (k as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (s % 5 * 8),
            };
            EvalInput {
                args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(len as u64), Arg::I(relax_backend::rir::extend_const(key as i64, ty) as u64), Arg::I(s as u64 % 4)],
                bufs: vec![(0..len).flat_map(|k| word(k).to_le_bytes()[..size].to_vec()).collect()],
                ro: Vec::new(),
            }
        }).collect()
    }

    fn arm64() -> Options {
        let mut o = Options::default();
        o.target = "aarch64-apple-darwin".into();
        o
    }

    fn sse() -> Options {
        let mut o = avx2();
        (o.cpu.avx, o.cpu.avx2) = (false, false);
        o
    }

    /// Every target's vectors of `scalar`, on every input; how many blocks a fixed run takes.
    fn folds_alike(scalar: &Func, ty: IntTy, fixed: Option<i64>, what: &str) {
        for (o, width) in [(arm64(), 16), (sse(), 16), (avx2(), 32), (avx512(), 64)] {
            let mut f = scalar.clone();
            assert!(vectorize_stream_maps(&o, &mut f), "{what} {}\n{}", o.target, f.dump());
            f.verify().unwrap();
            if fixed.is_some_and(|b| b % width == 0) {
                let mut seen = vec![false; f.blocks.len()];
                let mut work = vec![0u32];
                while let Some(b) = work.pop() {
                    if !std::mem::replace(&mut seen[b as usize], true) { work.extend(f.blocks[b as usize].term.succs(&f.ops)); }
                }
                assert!(!seen[2], "{what}: the scalar loop is unreachable\n{}", f.dump());
            }
            // a test of the length, one of the bounds, the loop and the total
            if fixed.is_none() { assert_eq!(f.blocks.len(), scalar.blocks.len() + 4, "{what}\n{}", f.dump()); }
            same_outcomes(&host_all(), scalar, &f, &fold_inputs(ty, fixed));
            let mut off = o.clone();
            off.opt.push("-vecred".into());
            let mut g = scalar.clone();
            vectorize_stream_maps(&off, &mut g);
            g.verify().unwrap();
            same_outcomes(&host_all(), scalar, &g, &fold_inputs(ty, fixed)[..4]);
        }
    }

    /// Why: `fold(0, |m, x| m | (x ^ key >> 32) as u32 | ((x ^ key) as u32 == 0) as u32)` over
    /// `chunks_exact(16)` is three updates of a `u32` in 64-bit lanes, run whole without a loop.
    #[test]
    fn a_key_search_over_a_fixed_block_is_straight_vector_code() {
        for fixed in [Some(64), Some(128), Some(256), Some(136), None] {
            let scalar = fold_loop(U64, U32, fixed, &|f, out, sum, x, key| {
                let [d, upper, high, low, hit, a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
                out.extend([
                    Inst::IBin(IOp::Xor, U64, d, x, key),
                    Inst::IBinI(IOp::Shr, U64, upper, d, 32),
                    Inst::Conv(Conv::IntToInt(U32), high, upper),
                    Inst::IBin(IOp::Or, U32, a, sum, high),
                    Inst::Conv(Conv::IntToInt(U32), low, d),
                    Inst::ICmpI(Cond::Eq, false, hit, low, 0),
                    Inst::IBin(IOp::Or, U32, b, a, hit),
                    Inst::Mov(sum, b),
                ]);
            });
            folds_alike(&scalar, U64, fixed, &format!("{fixed:?}"));
        }
    }

    /// Why: in a loop over blocks the constants are made once, in front of the outer loop, also
    /// when that is entered by a test.
    #[test]
    fn a_loop_over_fixed_blocks_makes_its_constants_once() {
        let mut scalar = fold_loop(U64, U64, Some(128), &|f, out, sum, x, key| {
            let d = f.vreg(Cls::I);
            out.extend([Inst::IBin(IOp::Xor, U64, d, x, key), Inst::IBin(IOp::Or, U64, sum, sum, d)]);
        });
        let [p, n, _, seed] = scalar.params[..] else { unreachable!() };
        let (enter, again) = (scalar.vreg(Cls::I), scalar.vreg(Cls::I));
        let Inst::Conv(_, sum, _) = scalar.blocks.insts(0)[2] else { unreachable!() };
        scalar.blocks.at_mut(0).pop();
        let head = scalar.blocks.at(0).to_buf();
        scalar.blocks.at_mut(0).set_insts(vec![Inst::Mov(sum, seed.vreg), Inst::ICmpI(Cond::Ne, false, enter, n.vreg, 0)], 0);
        scalar.blocks[0].term = Term::Branch(enter, 4, 5);
        scalar.blocks.at_mut(3).set_insts(vec![Inst::IBinI(IOp::Add, U64, p.vreg, p.vreg, 128), Inst::IBinI(IOp::Sub, U64, n.vreg, n.vreg, 1), Inst::ICmpI(Cond::Ne, false, again, n.vreg, 0)], 0);
        scalar.blocks[3].term = Term::Branch(again, 4, 5);
        scalar.blocks.push(head);
        scalar.block();
        scalar.blocks[5].term = Term::Ret1(sum);
        finish(&mut scalar);
        let inputs: Vec<_> = (0..4).map(|n| {
            let mut i = fold_inputs(U64, Some(3 * 128)).swap_remove(n);
            i.args[1] = Arg::I(n as u64);
            i
        }).collect();
        for o in [arm64(), avx2(), avx512()] {
            let mut f = scalar.clone();
            assert!(vectorize_stream_maps(&o, &mut f), "{}", f.dump());
            f.verify().unwrap();
            let splat = f.blocks.iter().position(|b| b.insts.iter().any(|i| matches!(i, Inst::VX(VX::Splat(_), ..)))).unwrap();
            assert!(!f.blocks.insts(splat).iter().any(|i| matches!(i, Inst::VLoad(..))), "{}", f.dump());
            assert_eq!(f.blocks[splat].term.succs(&f.ops).collect::<Vec<_>>(), [4]);
            same_outcomes(&host_all(), &scalar, &f, &inputs);
        }
    }

    /// Why: compares as values, signed and unsigned, in lanes of 8, 32 and 64 bits, into a flag
    /// (`any`, `all`) or a count, over any length and none.
    #[test]
    fn compares_fold_into_flags_and_counts() {
        const U8: IntTy = IntTy { bits: 8, signed: false };
        for ty in [U8, I32, U32, I64, U64] {
            for cond in [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Ge] {
                for (op, acc) in [(IOp::Or, U8), (IOp::And, U8), (IOp::Xor, U8), (IOp::Add, U32), (IOp::Add, U64)] {
                    // (counts are as wide as the lanes, or narrower in 64-bit ones)
                    if op == IOp::Add && (ty.bits < 32 || acc.bits > ty.bits) { continue; }
                    let scalar = |fixed| fold_loop(ty, acc, fixed, &|f, out, sum, x, key| {
                        let hit = f.vreg(Cls::I);
                        out.extend([Inst::ICmp(cond, ty.signed, hit, x, key), Inst::IBin(op, acc, sum, sum, hit)]);
                    });
                    let what = format!("{ty:?} {cond:?} {op:?} {acc:?}");
                    folds_alike(&scalar(None), ty, None, &what);
                    if ty.bits == 64 { folds_alike(&scalar(Some(128)), ty, Some(128), &what); }
                }
            }
        }
    }

    /// Why: a counted run known to be whole 128-bit vectors has no scalar rest, and need not be
    /// whole 256-bit ones.
    #[test]
    fn a_counted_compare_fold_keeps_its_last_half_vector() {
        let mut scalar = Func::new("counted".into(), 0);
        let [p, n, key, seed] = std::array::from_fn(|_| scalar.vreg(Cls::I));
        let [i, len, at, q, x, hit, c] = std::array::from_fn(|_| scalar.vreg(Cls::I));
        scalar.set_params([p, n, key, seed]);
        scalar.set_rets([Cls::I]);
        for _ in 0..4 { scalar.block(); }
        scalar.blocks.at_mut(0).set_insts(vec![Inst::Iconst(i, 0), Inst::IBinI(IOp::Shl, U64, len, n, 1)], 0);
        scalar.blocks[0].term = Term::Jump(1);
        scalar.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Lt, false, c, i, len)], 0);
        scalar.blocks[1].term = Term::Branch(c, 2, 3);
        scalar.blocks.at_mut(2).set_insts(vec![Inst::IBinI(IOp::Shl, U64, at, i, 3), Inst::IBin(IOp::Add, U64, q, p, at), Inst::Load(Mem::Int(8, false), x, q, 0),
            Inst::ICmp(Cond::Eq, false, hit, x, key), Inst::IBin(IOp::Add, U64, seed, seed, hit), Inst::IBinI(IOp::Add, U64, i, i, 1)], 0);
        scalar.blocks[2].term = Term::Jump(1);
        scalar.blocks[3].term = Term::Ret1(seed);
        finish(&mut scalar);
        let inputs: Vec<_> = (0..12u64).map(|n| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n), Arg::I(7), Arg::I(3)],
            bufs: vec![(0..2 * n).flat_map(|k| (7 + u64::from(k % 5 == 1)).to_le_bytes()).collect()],
            ro: Vec::new(),
        }).collect();
        for o in [arm64(), avx2(), avx512()] {
            let mut f = scalar.clone();
            assert!(vectorize_stream_maps(&o, &mut f), "{}", f.dump());
            f.verify().unwrap();
            same_outcomes(&host_all(), &scalar, &f, &inputs);
        }
    }

    /// Why: the constant a `x == HOLE` borrows is loaded each time round; it leaves a loop that
    /// writes nothing, and stays in one that writes or calls.
    #[test]
    fn a_borrowed_constant_leaves_a_pure_loop_only() {
        const U8: IntTy = IntTy { bits: 8, signed: false };
        for effect in [false, true] {
            let mut scalar = fold_loop(U64, U8, None, &|f, out, sum, x, key| {
                let [hole, hit] = std::array::from_fn(|_| f.vreg(Cls::I));
                out.extend([Inst::Load(Mem::Int(8, false), hole, key, 0), Inst::ICmp(Cond::Eq, false, hit, x, hole), Inst::IBin(IOp::Or, U8, sum, sum, hit)]);
                if effect { out.push(Inst::Store(Mem::Int(8, false), key, 0, x)); }
            });
            finish(&mut scalar);
            for o in [arm64(), avx2(), avx512()] {
                let mut f = scalar.clone();
                assert_eq!(vectorize_stream_maps(&o, &mut f), !effect, "{}", f.dump());
                f.verify().unwrap();
                let inputs: Vec<_> = fold_inputs(U64, None).into_iter().map(|mut i| {
                    let Arg::I(key) = i.args[2] else { unreachable!() };
                    i.args[2] = Arg::Buf { buf: 1, off: 0 };
                    i.bufs.push(key.to_le_bytes().to_vec());
                    i
                }).collect();
                same_outcomes(&host_all(), &scalar, &f, &inputs);
            }
        }
    }

    /// Why: a running value another operation reads each time round has no lanes of its own.
    #[test]
    fn a_running_value_read_inside_the_loop_is_no_reduction() {
        let scalar = fold_loop(U64, U64, Some(128), &|f, out, sum, x, _| {
            let [mixed, next] = std::array::from_fn(|_| f.vreg(Cls::I));
            out.extend([Inst::IBin(IOp::Xor, U64, mixed, x, sum), Inst::IBin(IOp::Add, U64, next, sum, mixed), Inst::Mov(sum, next)]);
        });
        for o in [arm64(), avx512()] {
            assert!(!vectorize_stream_maps(&o, &mut scalar.clone()));
        }
    }
}
