//! Vector legalisation: a lane-typed vector op the target has no instruction sequence for
//! (`native` says which it has) becomes per-lane scalar code -- each lane extracted, the scalar
//! op of the same meaning, the lane inserted back. Runs before register allocation; ops the
//! target encodes are untouched, so code without such ops is unchanged.

use crate::rir::*;

/// Whether `op` is an op this pass can expand (the portable lane-wise and lane-moving ops;
/// target-specific ones such as the SHA rounds are never expanded).
pub fn expandable(op: VX) -> bool {
    match op {
        VX::Add(_) | VX::Sub(_) | VX::MulLo(_) | VX::MinS(_) | VX::MaxS(_) | VX::MinU(_) | VX::MaxU(_) => true,
        VX::AddSatU(_) | VX::SubSatU(_) | VX::AddSatS(_) | VX::SubSatS(_) => true,
        VX::ICmp(..) | VX::UCmp(..) | VX::CmpEq(_) | VX::CmpGtS(_) => true,
        VX::ShlV(_) | VX::ShrSV(_) | VX::ShrUV(_) | VX::ShlI(..) | VX::ShrUI(..) | VX::ShrSI(..) => true,
        VX::Neg(_) | VX::Abs(_) | VX::And | VX::Or | VX::Xor | VX::AndNot => true,
        VX::FAdd(_, NanBits::Host) | VX::FSub(_, NanBits::Host) | VX::FMul(_, NanBits::Host) | VX::FDiv(_, NanBits::Host) => true,
        VX::FMinLt(_) | VX::FMaxGt(_) | VX::FMinNum(_) | VX::FMaxNum(_) | VX::FCmp(..) => true,
        VX::FNeg(_) | VX::FAbs(_) | VX::FSqrt(_, NanBits::Host) | VX::FRound(..) | VX::FToI(_) | VX::IToF(_) => true,
        VX::Narrow(_) | VX::FCvtLo | VX::FCvtNarrow | VX::MoveMask(_) => true,
        VX::SDot | VX::UDot => true,
        _ => false,
    }
}

/// Whether `legalize` expands `i`.
fn expands(i: &Inst, native: &dyn Fn(VX) -> bool, native_shuffle: bool) -> bool {
    match i {
        Inst::VX(op, ..) | Inst::VX3(op @ (VX::SDot | VX::UDot), ..) => expandable(*op) && !native(*op),
        Inst::VShuffle(..) => !native_shuffle,
        _ => false,
    }
}

/// The lane ops a dot product's vector expansion is made of (`Ex::dot`).
fn dot_parts(signed: bool) -> [VX; 6] {
    let (lo, hi) = if signed { (VX::WidenLoS(VW::B), VX::WidenHiS(VW::B)) } else { (VX::WidenLoU(VW::B), VX::WidenHiU(VW::B)) };
    [lo, hi, VX::MaddH, VX::PairAddLongU(VW::S), VX::Narrow(VW::D), VX::Add(VW::S)]
}

/// What a target's legalisers would change in a body, collected in a walk the back end makes
/// anyway. Each flag is the answer of the whole-body test named; an edit of the body voids it.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct LegalFeatures {
    /// [`lowers_vmask`]
    pub vmask: bool,
    /// [`has_fma_negations`]
    pub fma_negations: bool,
    /// [`needed`]
    pub expands: bool,
}

impl LegalFeatures {
    /// Adds one instruction: the arguments of the three tests.
    #[inline]
    pub fn note(&mut self, i: &Inst, native_vmask: &dyn Fn(VW) -> bool, x86: bool, native: &dyn Fn(VX) -> bool, native_shuffle: bool) {
        match i {
            Inst::VMaskLoad(..) | Inst::VMaskStore(..) => self.vmask |= masks(i, native_vmask),
            Inst::FMulAdd(..) | Inst::VFma(..) => self.fma_negations |= negates_fma(i, x86),
            Inst::VX(..) | Inst::VX3(..) | Inst::VShuffle(..) => self.expands |= expands(i, native, native_shuffle),
            _ => {}
        }
    }
}

/// Whether `legalize` would change `f`.
pub fn needed(f: &Func, native: &dyn Fn(VX) -> bool, native_shuffle: bool) -> bool {
    f.blocks.insts_with(op::LEGAL).any(|i| expands(i, native, native_shuffle))
}

/// Expands every `Inst::VX` (and dot product `Inst::VX3`) that is expandable and not `native`,
/// and every `Inst::VShuffle` when `native_shuffle` is false. Returns whether anything changed.
pub fn legalize(f: &mut Func, native: &dyn Fn(VX) -> bool, native_shuffle: bool) -> bool {
    let wants = |i: &Inst| expands(i, native, native_shuffle);
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].may_have(op::LEGAL) || !f.blocks.insts(bi).iter().any(|i| wants(i)) {
            continue;
        }
        changed = true;
        let (old, old_pos) = f.blocks.at_mut(bi).take();
        let mut out = Vec::with_capacity(old.len() + 64);
        let mut pos = Vec::with_capacity(old.len() + 64);
        for (k, i) in old.into_iter().enumerate() {
            let p = old_pos.get(k).copied().unwrap_or(0);
            if !wants(&i) {
                out.push(i);
                pos.push(p);
                continue;
            }
            let start = out.len();
            let mut e = Ex { f: &mut *f, out: &mut out };
            match i {
                Inst::VX(op, d, a, b) => e.vx(op, d, a, b),
                Inst::VX3(op, d, acc, a, b) => {
                    let signed = op == VX::SDot;
                    let vector = dot_parts(signed).iter().all(|&p| native(p));
                    e.dot(signed, vector, d, acc, a, b);
                }
                Inst::VShuffle(d, a, b, idx) => {
                    let idx = *e.f.ops.shuffle(idx);
                    e.shuffle(d, a, b, idx)
                },
                _ => unreachable!(),
            }
            pos.resize(pos.len() + (out.len() - start), p);
        }
        f.blocks.at_mut(bi).replace(&out, &pos);
    }
    changed
}

/// Whether `i` is a fused multiply-add whose negations [`expand_fma_negations`] makes explicit.
fn negates_fma(i: &Inst, x86: bool) -> bool {
    match i {
        Inst::FMulAdd(np, na, ..) => x86 && (*np || *na),
        Inst::VFma(np, na, keep, ..) => (*np || *na) && *keep != x86,
        _ => false,
    }
}

/// Whether [`expand_fma_negations`] changes `f`.
pub fn has_fma_negations(f: &Func, x86: bool) -> bool {
    f.blocks.insts_with(op::LEGAL).any(|i| negates_fma(i, x86))
}

/// Fused multiply-adds whose negations the back end's instructions do not have, as negations
/// then the plain fused op. `x86`: the x86-64 vfnmadd/vfmsub forms negate the product or addend
/// inside the fused op, so a NaN operand keeps its sign (`VFma`'s `keep_nan`); RIR's plain
/// `neg_prod`/`neg_add` negate `a`/`c` themselves (a NaN's sign flips, as `(-a).mul_add(b, c)`
/// and NEON's fmls/fnmadd do) and become an explicit negation there. Elsewhere (arm64) the
/// `keep_nan` forms become a negation of the non-NaN lanes. Returns whether anything changed.
pub fn expand_fma_negations(f: &mut Func, x86: bool) -> bool {
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].may_have(op::LEGAL) || !f.blocks.insts(bi).iter().any(|i| negates_fma(i, x86)) {
            continue;
        }
        changed = true;
        let (old, old_pos) = f.blocks.at_mut(bi).take();
        let mut out = Vec::with_capacity(old.len() + 8);
        let mut pos = Vec::with_capacity(old.len() + 8);
        for (k, i) in old.into_iter().enumerate() {
            let p = old_pos.get(k).copied().unwrap_or(0);
            if !negates_fma(&i, x86) {
                out.push(i);
                pos.push(p);
                continue;
            }
            match i {
                Inst::FMulAdd(np, na, w, d, mut a, b, mut c) => {
                    let cls = if w { Cls::F64 } else { Cls::F32 };
                    if np {
                        let t = f.vreg(cls);
                        out.push(Inst::FUnary(FUn::Neg, w, t, a));
                        pos.push(p);
                        a = t;
                    }
                    if na {
                        let t = f.vreg(cls);
                        out.push(Inst::FUnary(FUn::Neg, w, t, c));
                        pos.push(p);
                        c = t;
                    }
                    out.push(Inst::FMulAdd(false, false, w, d, a, b, c));
                }
                Inst::VFma(np, na, keep, w, d, a, b, c) => {
                    let cls = f.cls(d);
                    let vw = if w { VW::D } else { VW::S };
                    let mut neg = |x: VReg| {
                        let t = f.vreg(cls);
                        out.push(Inst::VX(VX::FNeg(vw), t, x, x));
                        pos.push(p);
                        if !keep {
                            return t;
                        }
                        // the lanes equal to themselves (not NaN) take the negation
                        let m = f.vreg(cls);
                        let s = f.vreg(cls);
                        out.push(Inst::VX(VX::FCmp(Cond::Eq, vw), m, x, x));
                        out.push(Inst::VSel(s, m, t, x));
                        pos.extend([p, p]);
                        s
                    };
                    let a = if np { neg(a) } else { a };
                    let c = if na { neg(c) } else { c };
                    out.push(Inst::VFma(false, false, false, w, d, a, b, c));
                }
                _ => unreachable!(),
            }
            pos.push(p);
        }
        f.blocks.at_mut(bi).replace(&out, &pos);
    }
    changed
}

/// 256-bit vectors as their two 128-bit halves, for a back end or evaluator without ymm
/// registers (arm64, wasm, the interpreter, x64 without AVX2). Every V256 vreg becomes its low
/// half (the vreg itself, now V128) and a new high half, and every instruction on it the V128
/// instruction on each half (what an op on a V256 means, `Cls::V256`): loads and stores at
/// `off` and `off + 16`, `Join` / `Half` moves of the halves. The few ops that read across the
/// halves combine them first: `VAny` and the reductions (`AddAcross`, `MaxAcrossU`, `MoveMask*`)
/// and lane reads past the low half; a widening of a V128 into a V256 (x64's
/// `widen_sum_reductions`) is its low and high widenings. A V256 never crosses a function's
/// interface (pair256 and the vectoriser keep them inside the body). Returns whether `f` changed.
pub fn split_v256(f: &mut Func) -> bool {
    split_halves(f, Cls::V256)
}

/// 512-bit vectors as their two 256-bit halves, as `split_v256` makes 256-bit ones 128-bit
/// halves (the same rules a size up: accesses at `off` and `off + 32`, the high half's mask bits
/// the next 32 bytes' lanes, `Join` / `Half` of a V512 moves of its V256 halves): for a back end
/// or evaluator without zmm registers (arm64, wasm, the interpreter, x64 without AVX-512 or
/// without an EVEX.512 form of one of the body's ops). `split_v256` then splits the halves where
/// ymm is missing too. Returns whether `f` changed.
pub fn split_v512(f: &mut Func) -> bool {
    split_halves(f, Cls::V512)
}

/// Every vreg of class `wide` (V256 or V512) as its two halves (`split_v256`, `split_v512`).
fn split_halves(f: &mut Func, wide_cls: Cls) -> bool {
    let n = f.vregs.len();
    if !f.vregs.iter().any(|i| i.cls() == wide_cls) {
        return false;
    }
    let half = if wide_cls == Cls::V512 { Cls::V256 } else { Cls::V128 };
    let bits = wide_cls.spill_bytes() * 8;
    let mut hi = vec![VReg(u32::MAX); n];
    let mut wide = vec![false; n];
    for v in 0..n {
        if f.vregs[v].cls() == wide_cls {
            wide[v] = true;
            f.vregs[v] = half.into();
            hi[v] = f.vreg(half);
        }
    }
    assert!(!f.params.iter().any(|p| wide[p.vreg.0 as usize]) && !f.rets().contains(&wide_cls), "split_v{bits}: a {bits}-bit value at {}'s interface", f.name());
    let y = |v: VReg| wide.get(v.0 as usize).copied().unwrap_or(false);
    // the high half of a split operand; another operand (a scalar, a narrower vector) as it is
    let h = |v: VReg| if y(v) { hi[v.0 as usize] } else { v };
    let mut tu = Vec::new();
    for bi in 0..f.blocks.len() {
        crate::regalloc::term_uses(&f.ops, &f.blocks[bi].term, &mut tu);
        assert!(!tu.iter().any(|&v| y(v)), "split_v{bits}: {}'s terminator reads a {bits}-bit value", f.name());
        let touches = |ops: &OpPool, i: &Inst| {
            let mut any = false;
            i.for_uses(ops, |u| any |= y(u));
            i.for_defs(ops, |d| any |= y(d));
            any
        };
        if !f.blocks.insts(bi).iter().any(|i| touches(&f.ops, i)) {
            continue;
        }
        let (old, old_pos) = f.blocks.at_mut(bi).take();
        let mut out = Vec::with_capacity(old.len() + 16);
        let mut pos = Vec::with_capacity(old.len() + 16);
        for (k, i) in old.into_iter().enumerate() {
            let p = old_pos.get(k).copied().unwrap_or(0);
            let start = out.len();
            if !touches(&f.ops, &i) {
                out.push(i);
            } else {
                split_inst(f, &i, half, &y, &h, &mut out);
            }
            pos.resize(pos.len() + (out.len() - start), p);
        }
        f.blocks.at_mut(bi).replace(&out, &pos);
    }
    // pair256 seeds name V128 halves; none are left to pair
    if wide_cls == Cls::V256 {
        if let Some(a) = f.aux_if() {
            a.halves.clear();
        }
    }
    // no 512-bit value is left: its class's feature bit would name AVX-512 in the body's record
    // (`emitted_isa`); what the halves' code needs, its back end notes as it emits it
    if wide_cls == Cls::V512 {
        f.used_features &= !IrFeature::SimdAvx512.bit();
    }
    true
}

/// `i` (which reads or writes a split vreg: `y`) on the halves of class `half` (V128 or V256);
/// `h` names an operand's high half.
fn split_inst(f: &mut Func, i: &Inst, half: Cls, y: &dyn Fn(VReg) -> bool, h: &dyn Fn(VReg) -> VReg, out: &mut Vec<Inst>) {
    let half_bytes = half.spill_bytes() as i32;
    let bits = 2 * half_bytes * 8;
    // a memory access a half on
    let at_half = |f: &mut Func, out: &mut Vec<Inst>, base: VReg, off: i32| -> (VReg, i32) {
        match off.checked_add(half_bytes) {
            Some(o) => (base, o),
            None => {
                let b = f.vreg(Cls::I);
                out.push(Inst::IBinI(IOp::Add, U64, b, base, half_bytes as i64));
                (b, off)
            }
        }
    };
    // lanes of width `w` in a half
    let per_half = |w: VW| (half_bytes as u32 * 8 / w.bits()) as u8;
    match *i {
        Inst::Mov(d, a) => out.extend([Inst::Mov(d, a), Inst::Mov(h(d), h(a))]),
        Inst::VLoad(d, b, o) => {
            out.push(Inst::VLoad(d, b, o));
            let (b2, o2) = at_half(f, out, b, o);
            out.push(Inst::VLoad(h(d), b2, o2));
        }
        Inst::VStore(b, o, s) => {
            out.push(Inst::VStore(b, o, s));
            let (b2, o2) = at_half(f, out, b, o);
            out.push(Inst::VStore(b2, o2, h(s)));
        }
        Inst::VLoadX(d, b, x, sh, o) => {
            out.push(Inst::VLoadX(d, b, x, sh, o));
            let (b2, o2) = at_half(f, out, b, o);
            out.push(Inst::VLoadX(h(d), b2, x, sh, o2));
        }
        Inst::VStoreX(b, x, sh, o, s) => {
            out.push(Inst::VStoreX(b, x, sh, o, s));
            let (b2, o2) = at_half(f, out, b, o);
            out.push(Inst::VStoreX(b2, x, sh, o2, h(s)));
        }
        // the high half's lanes are the mask's next bits
        Inst::VMaskLoad(d, b, o, w, m) => {
            let hm = f.vreg(Cls::I);
            out.extend([Inst::VMaskLoad(d, b, o, w, m), Inst::IBinI(IOp::Shr, U64, hm, m, per_half(w) as i64)]);
            let (b2, o2) = at_half(f, out, b, o);
            out.push(Inst::VMaskLoad(h(d), b2, o2, w, hm));
        }
        Inst::VMaskStore(b, o, s, w, m) => {
            let hm = f.vreg(Cls::I);
            out.extend([Inst::VMaskStore(b, o, s, w, m), Inst::IBinI(IOp::Shr, U64, hm, m, per_half(w) as i64)]);
            let (b2, o2) = at_half(f, out, b, o);
            out.push(Inst::VMaskStore(b2, o2, h(s), w, hm));
        }
        Inst::VConst(d, k) => out.extend([Inst::VConst(d, k), Inst::VConst(h(d), k)]),
        Inst::VSplat(d, s) => out.extend([Inst::VSplat(d, s), Inst::VSplat(h(d), s)]),
        Inst::VSel(d, m, a, b) => out.extend([Inst::VSel(d, m, a, b), Inst::VSel(h(d), h(m), h(a), h(b))]),
        Inst::VFma(np, na, keep, w, d, a, b, c) => out.extend([Inst::VFma(np, na, keep, w, d, a, b, c), Inst::VFma(np, na, keep, w, h(d), h(a), h(b), h(c))]),
        Inst::VAny(d, v) => {
            let t = f.vreg(half);
            out.extend([Inst::VX(VX::Or, t, v, h(v)), Inst::VAny(d, t)]);
        }
        Inst::VExtract(d, v, k) if y(v) => {
            let n = per_half(VW::S);
            out.push(if k < n { Inst::VExtract(d, v, k) } else { Inst::VExtract(d, h(v), k - n) });
        }
        Inst::VInsert(d, v, k, s) => {
            let n = per_half(VW::S);
            if k < n {
                out.extend([Inst::VInsert(d, v, k, s), Inst::Mov(h(d), h(v))]);
            } else {
                out.extend([Inst::Mov(d, v), Inst::VInsert(h(d), h(v), k - n, s)]);
            }
        }
        Inst::VX3(op, d, a, b, c) => out.extend([Inst::VX3(op, d, a, b, c), Inst::VX3(op, h(d), h(a), h(b), h(c))]),
        Inst::VX(op, d, a, b) => match op {
            VX::Join => out.extend([Inst::Mov(d, a), Inst::Mov(h(d), b)]),
            VX::Half(high) => out.push(Inst::Mov(d, if high { h(a) } else { a })),
            // a V128 widened into a V256: its low and its high lanes widened
            VX::WidenLoU(w) | VX::WidenLoS(w) if half == Cls::V128 && y(d) && !y(a) => {
                let up = if matches!(op, VX::WidenLoU(_)) { VX::WidenHiU(w) } else { VX::WidenHiS(w) };
                out.extend([Inst::VX(op, d, a, a), Inst::VX(up, h(d), a, a)]);
            }
            VX::Extract(w, k) => out.push(if k < per_half(w) { Inst::VX(op, d, a, a) } else {
                Inst::VX(VX::Extract(w, k - per_half(w)), d, h(a), h(a))
            }),
            VX::AddAcross(w) | VX::MaxAcrossU(w) => {
                let t = f.vreg(half);
                let both = if matches!(op, VX::AddAcross(_)) { VX::Add(w) } else { VX::MaxU(w) };
                out.extend([Inst::VX(both, t, a, h(a)), Inst::VX(op, d, t, t)]);
            }
            VX::MoveMaskB | VX::MoveMask(_) => {
                let n = per_half(if let VX::MoveMask(w) = op { w } else { VW::B });
                let (l, u, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                out.extend([Inst::VX(op, l, a, a), Inst::VX(op, u, h(a), h(a)), Inst::IBinI(IOp::Shl, U64, s, u, n as i64), Inst::IBin(IOp::Or, U64, d, l, s)]);
            }
            VX::FromLo64 => out.extend([Inst::VX(op, d, a, b), Inst::VConst(h(d), 0)]),
            VX::Insert(w, k) => {
                if k < per_half(w) {
                    out.extend([Inst::VX(op, d, a, b), Inst::Mov(h(d), h(a))]);
                } else {
                    out.extend([Inst::Mov(d, a), Inst::VX(VX::Insert(w, k - per_half(w)), h(d), h(a), b)]);
                }
            }
            // lane-wise (a scalar operand, a splat's, read by both)
            _ if y(d) => out.extend([Inst::VX(op, d, a, b), Inst::VX(op, h(d), h(a), h(b))]),
            _ => panic!("split_v{bits}: {i:?} reads a {bits}-bit value into a narrower one in {}", f.name()),
        },
        _ => panic!("split_v{bits}: {i:?} on a {bits}-bit value in {}", f.name()),
    }
}

/// Whether the x64 emitter encodes a masked access of lane width `w` ([`lower_vmask`] expands the
/// others, and every masked access for the other back ends): AVX-512F + VL for 32- and 64-bit
/// lanes, AVX-512BW too for 8- and 16-bit ones.
pub fn vmask_native(options: &relax_session::Options, w: VW) -> bool {
    options.cpu.avx512 && (options.cpu.avx512bw || matches!(w, VW::S | VW::D)) && options.target != "x86_64-unknown-none"
}

/// Whether `i` is a masked access [`lower_vmask`] expands.
fn masks(i: &Inst, native: &dyn Fn(VW) -> bool) -> bool {
    matches!(*i, Inst::VMaskLoad(_, _, _, w, _) | Inst::VMaskStore(_, _, _, w, _) if !native(w))
}

/// Whether [`lower_vmask`] would change `f`.
pub fn lowers_vmask(f: &Func, native: &dyn Fn(VW) -> bool) -> bool {
    f.blocks.insts_with(op::LEGAL).any(|i| masks(i, native))
}

/// Masked vector accesses (`VMaskLoad` / `VMaskStore`) of a lane width the target has no opmask
/// form for (`native`: x64 with AVX-512 has them all, or S / D lanes without AVX-512BW; nothing
/// else has any) as code that branches on each lane's mask bit: a lane whose bit is clear touches
/// no memory, and a load leaves it 0. A lane moves as an integer of its width (`VX::Insert` /
/// `VX::Extract`, the float bits as they are); a 256-bit vector moves as its 128-bit halves
/// (`VX::Join` / `VX::Half`), and a 512-bit one is split first (`split_v512`). Each access
/// splits its block: the part before it ends in the first lane's test, the part after it (with
/// the terminator) is a new block, and the new blocks go at the end, each with its block's count.
/// Returns the block each block of `f` came from (a back end's per-block frequencies follow
/// it), None when nothing changed.
pub fn lower_vmask(f: &mut Func, native: &dyn Fn(VW) -> bool) -> Option<Vec<u32>> {
    let lowers = |i: &Inst| masks(i, native);
    if !lowers_vmask(f, native) {
        return None;
    }
    let mut origin: Vec<u32> = (0..f.blocks.len() as u32).collect();
    let mut bi = 0;
    while bi < f.blocks.len() {
        let Some(k) = f.blocks.insts(bi).iter().position(lowers) else {
            bi += 1;
            continue;
        };
        let (from, count) = (origin[bi], f.blocks.count(bi));
        // the block after the access: the rest of the instructions and the terminator
        let rest = f.blocks.split_block(bi, k + 1) as u32;
        origin.push(from);
        let mut new_block = |f: &mut Func| {
            let b = f.block();
            f.blocks.set_count(b as usize, count);
            origin.push(from);
            b
        };
        let mut b = f.blocks.at_mut(bi);
        let p = b.pos().at(k);
        let inst = b.pop().unwrap();
        b.term = Term::Unreachable;
        let (v, base, off, w, mask, store) = match inst {
            Inst::VMaskLoad(d, base, off, w, mask) => (d, base, off, w, mask, false),
            Inst::VMaskStore(base, off, s, w, mask) => (s, base, off, w, mask, true),
            _ => unreachable!(),
        };
        assert_ne!(f.cls(v), Cls::V512, "lower_vmask: a 512-bit masked access in {} (split_v512 first)", f.name());
        let wide = f.cls(v) == Cls::V256;
        let bytes = w.bits() / 8;
        let per_half = 16 / bytes;
        // the 128-bit halves the lanes move through: the vector itself unless it is 256-bit
        let halves: Vec<VReg> = if wide { vec![f.vreg(Cls::V128), f.vreg(Cls::V128)] } else { vec![v] };
        // a load's lanes start at 0; a 256-bit store's halves come out of the vector
        let mut cur_insts: Vec<Inst> = match (store, wide) {
            (false, _) => halves.iter().map(|&hv| Inst::VConst(hv, 0)).collect(),
            (true, true) => vec![Inst::VX(VX::Half(false), halves[0], v, v), Inst::VX(VX::Half(true), halves[1], v, v)],
            (true, false) => Vec::new(),
        };
        let mut cur = bi;
        for lane in 0..halves.len() as u32 * per_half {
            let (hv, k) = (halves[(lane / per_half) as usize], (lane % per_half) as u8);
            let (bit, on) = (f.vreg(Cls::I), f.vreg(Cls::I));
            cur_insts.extend([Inst::IBinI(IOp::Shr, U64, bit, mask, lane as i64), Inst::IBinI(IOp::And, U64, on, bit, 1)]);
            let (access, next) = (new_block(f), new_block(f));
            let mut body = Vec::new();
            let at = (lane * bytes) as i32;
            let (lb, lo) = match off.checked_add(at) {
                Some(o) => (base, o),
                None => {
                    let t = f.vreg(Cls::I);
                    body.push(Inst::IBinI(IOp::Add, U64, t, base, at as i64));
                    (t, off)
                }
            };
            let x = f.vreg(Cls::I);
            let mem = Mem::Int(bytes as u8, false);
            if store {
                body.extend([Inst::VX(VX::Extract(w, k), x, hv, hv), Inst::Store(mem, lb, lo, x)]);
            } else {
                body.extend([Inst::Load(mem, x, lb, lo), Inst::VX(VX::Insert(w, k), hv, hv, x)]);
            }
            let mut c = f.blocks.at_mut(cur);
            c.extend(cur_insts.drain(..), p);
            c.term = Term::Branch(on, access, next);
            c.set_term_pos(p);
            let mut a = f.blocks.at_mut(access as usize);
            a.set_insts(body, p);
            a.term = Term::Jump(next);
            a.set_term_pos(p);
            cur = next as usize;
        }
        if wide && !store {
            cur_insts.push(Inst::VX(VX::Join, v, halves[0], halves[1]));
        }
        let mut c = f.blocks.at_mut(cur);
        c.set_insts(cur_insts, p);
        c.term = Term::Jump(rest);
        c.set_term_pos(p);
        // the rest may hold another access: its turn comes when the walk reaches it
        bi += 1;
    }
    Some(origin)
}

struct Ex<'a> {
    f: &'a mut Func,
    out: &'a mut Vec<Inst>,
}

fn lanes(w: VW) -> u8 {
    (128 / w.bits()) as u8
}

fn half(w: VW) -> VW {
    match w {
        VW::H => VW::B,
        VW::S => VW::H,
        VW::D => VW::S,
        VW::B => panic!("no narrower lane than a byte"),
    }
}

fn ity(w: VW, signed: bool) -> IntTy {
    IntTy { bits: w.bits() as u8, signed }
}

impl Ex<'_> {
    fn i(&mut self) -> VReg {
        self.f.vreg(Cls::I)
    }
    fn k(&mut self, v: i64) -> VReg {
        let d = self.i();
        self.out.push(Inst::Iconst(d, v));
        d
    }
    /// lane `k` of `v`, zero-extended
    fn get(&mut self, w: VW, v: VReg, k: u8) -> VReg {
        let d = self.i();
        self.out.push(Inst::VX(VX::Extract(w, k), d, v, v));
        d
    }
    /// lane `k` of `v`, sign-extended
    fn get_s(&mut self, w: VW, v: VReg, k: u8) -> VReg {
        let x = self.get(w, v, k);
        if w == VW::D {
            return x;
        }
        let d = self.i();
        self.out.push(Inst::Conv(Conv::IntToInt(ity(w, true)), d, x));
        d
    }
    /// `acc` with lane `k` = the low bits of `s`; returns the new vector
    fn put(&mut self, w: VW, acc: VReg, k: u8, s: VReg) -> VReg {
        let d = self.f.vreg(Cls::V128);
        self.out.push(Inst::VX(VX::Insert(w, k), d, acc, s));
        d
    }
    fn bin(&mut self, op: IOp, t: IntTy, a: VReg, b: VReg) -> VReg {
        let d = self.i();
        self.out.push(Inst::IBin(op, t, d, a, b));
        d
    }
    fn cmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg) -> VReg {
        let d = self.i();
        self.out.push(Inst::ICmp(c, signed, d, a, b));
        d
    }
    fn sel(&mut self, c: VReg, a: VReg, b: VReg) -> VReg {
        let d = self.i();
        self.out.push(Inst::Sel(d, c, a, b));
        d
    }
    /// 0/1 -> all ones / zero
    fn mask(&mut self, c: VReg) -> VReg {
        let d = self.i();
        self.out.push(Inst::INeg(I64, d, c));
        d
    }
    fn to_f(&mut self, w: VW, x: VReg) -> VReg {
        let d = self.f.vreg(if w == VW::D { Cls::F64 } else { Cls::F32 });
        self.out.push(Inst::Conv(Conv::BitsToF(w == VW::D), d, x));
        d
    }
    fn to_bits(&mut self, w: VW, x: VReg) -> VReg {
        let d = self.i();
        self.out.push(Inst::Conv(Conv::FToBits(w == VW::D), d, x));
        d
    }
    fn fresh_f(&mut self, w: VW) -> VReg {
        self.f.vreg(if w == VW::D { Cls::F64 } else { Cls::F32 })
    }

    /// The scalar result of lane-wise `op` on lanes `x`, `y` of width `w` (zero-extended
    /// lane bits in, lane bits in the low bits out).
    fn lane(&mut self, op: VX, w: VW, x: VReg, y: VReg, k: u8, a: VReg, b: VReg) -> VReg {
        let u = ity(w, false);
        let s = ity(w, true);
        let bits = w.bits() as i64;
        match op {
            VX::Add(_) => self.bin(IOp::Add, u, x, y),
            VX::Sub(_) => self.bin(IOp::Sub, u, x, y),
            VX::MulLo(_) => self.bin(IOp::Mul, u, x, y),
            VX::And => self.bin(IOp::And, U64, x, y),
            VX::Or => self.bin(IOp::Or, U64, x, y),
            VX::Xor => self.bin(IOp::Xor, U64, x, y),
            VX::AndNot => {
                let n = self.i();
                self.out.push(Inst::INot(U64, n, y));
                self.bin(IOp::And, U64, x, n)
            }
            VX::MinU(_) | VX::MaxU(_) => {
                let c = self.cmp(Cond::Lt, false, x, y);
                if matches!(op, VX::MinU(_)) { self.sel(c, x, y) } else { self.sel(c, y, x) }
            }
            VX::MinS(_) | VX::MaxS(_) => {
                let (xs, ys) = (self.get_s(w, a, k), self.get_s(w, b, k));
                let c = self.cmp(Cond::Lt, true, xs, ys);
                if matches!(op, VX::MinS(_)) { self.sel(c, x, y) } else { self.sel(c, y, x) }
            }
            VX::AddSatU(_) => {
                let r = self.bin(IOp::Add, u, x, y);
                let c = self.cmp(Cond::Lt, false, r, x);
                let m = self.k(-1);
                self.sel(c, m, r)
            }
            VX::SubSatU(_) => {
                let r = self.bin(IOp::Sub, u, x, y);
                let c = self.cmp(Cond::Lt, false, x, y);
                let z = self.k(0);
                self.sel(c, z, r)
            }
            VX::AddSatS(_) | VX::SubSatS(_) => {
                // overflow iff the operands' signs make it possible and the result's sign
                // differs from x's: add: x, y same sign; sub: x, y different signs
                let (xs, ys) = (self.get_s(w, a, k), self.get_s(w, b, k));
                let add = matches!(op, VX::AddSatS(_));
                let r = self.bin(if add { IOp::Add } else { IOp::Sub }, s, xs, ys);
                let t = self.bin(IOp::Xor, I64, xs, r);
                let v = self.bin(IOp::Xor, I64, xs, ys);
                let ov = if add {
                    let nv = self.i();
                    self.out.push(Inst::INot(I64, nv, v));
                    self.bin(IOp::And, I64, t, nv)
                } else {
                    self.bin(IOp::And, I64, t, v)
                };
                let z = self.k(0);
                let c = self.cmp(Cond::Lt, true, ov, z);
                // saturate toward x's sign: x < 0 -> MIN else MAX
                let neg = self.cmp(Cond::Lt, true, xs, z);
                let min = self.k(i64::MIN >> (64 - bits));
                let max = self.k(i64::MAX >> (64 - bits));
                let sat = self.sel(neg, min, max);
                self.sel(c, sat, r)
            }
            VX::ICmp(..) | VX::UCmp(..) | VX::CmpEq(_) | VX::CmpGtS(_) => {
                let (c, signed) = match op {
                    VX::ICmp(c, _) => (c, true),
                    VX::UCmp(c, _) => (c, false),
                    VX::CmpEq(_) => (Cond::Eq, false),
                    _ => (Cond::Gt, true),
                };
                let r = if signed {
                    let (xs, ys) = (self.get_s(w, a, k), self.get_s(w, b, k));
                    self.cmp(c, true, xs, ys)
                } else {
                    self.cmp(c, false, x, y)
                };
                self.mask(r)
            }
            VX::ShlV(_) => self.bin(IOp::Shl, u, x, y),
            VX::ShrUV(_) => self.bin(IOp::Shr, u, x, y),
            VX::ShrSV(_) => {
                let xs = self.get_s(w, a, k);
                self.bin(IOp::Shr, s, xs, y)
            }
            VX::ShlI(_, n) | VX::ShrUI(_, n) | VX::ShrSI(_, n) => {
                // immediate shifts of the whole width give 0 (arithmetic right: the sign)
                let n = n as i64;
                match op {
                    VX::ShlI(..) | VX::ShrUI(..) if n >= bits => self.k(0),
                    VX::ShlI(..) => { let c = self.k(n); self.bin(IOp::Shl, u, x, c) }
                    VX::ShrUI(..) => { let c = self.k(n); self.bin(IOp::Shr, u, x, c) }
                    _ => {
                        let xs = self.get_s(w, a, k);
                        let c = self.k(n.min(bits - 1));
                        self.bin(IOp::Shr, s, xs, c)
                    }
                }
            }
            VX::Neg(_) => {
                let d = self.i();
                self.out.push(Inst::INeg(u, d, x));
                d
            }
            VX::Abs(_) => {
                let xs = self.get_s(w, a, k);
                let z = self.k(0);
                let c = self.cmp(Cond::Lt, true, xs, z);
                let n = self.i();
                self.out.push(Inst::INeg(u, n, x));
                self.sel(c, n, x)
            }
            VX::FAdd(..) | VX::FSub(..) | VX::FMul(..) | VX::FDiv(..) | VX::FMinLt(_) | VX::FMaxGt(_) | VX::FMinNum(_) | VX::FMaxNum(_) => {
                let fop = match op {
                    VX::FAdd(..) => FOp::Add,
                    VX::FSub(..) => FOp::Sub,
                    VX::FMul(..) => FOp::Mul,
                    VX::FDiv(..) => FOp::Div,
                    VX::FMinLt(_) => FOp::MinLt,
                    VX::FMaxGt(_) => FOp::MaxGt,
                    VX::FMinNum(_) => FOp::Min,
                    _ => FOp::Max,
                };
                let (fx, fy) = (self.to_f(w, x), self.to_f(w, y));
                let r = self.fresh_f(w);
                self.out.push(Inst::FBin(fop, w == VW::D, r, fx, fy));
                self.to_bits(w, r)
            }
            VX::FCmp(c, _) => {
                let (fx, fy) = (self.to_f(w, x), self.to_f(w, y));
                let r = self.i();
                self.out.push(Inst::FCmp(c, w == VW::D, r, fx, fy));
                self.mask(r)
            }
            VX::FNeg(_) | VX::FAbs(_) | VX::FSqrt(..) | VX::FRound(..) => {
                let un = match op {
                    VX::FNeg(_) => FUn::Neg,
                    VX::FAbs(_) => FUn::Abs,
                    VX::FSqrt(..) => FUn::Sqrt,
                    VX::FRound(_, RoundTo::Floor) => FUn::Floor,
                    VX::FRound(_, RoundTo::Ceil) => FUn::Ceil,
                    VX::FRound(_, RoundTo::Trunc) => FUn::Trunc,
                    VX::FRound(_, RoundTo::Even) => FUn::RoundEven,
                    _ => FUn::RoundAway,
                };
                let fx = self.to_f(w, x);
                let r = self.fresh_f(w);
                self.out.push(Inst::FUnary(un, w == VW::D, r, fx));
                self.to_bits(w, r)
            }
            VX::FToI(_) => {
                let fx = self.to_f(w, x);
                let r = self.i();
                self.out.push(Inst::Conv(Conv::FToInt(w == VW::D, s), r, fx));
                r
            }
            VX::IToF(_) => {
                let xs = self.get_s(w, a, k);
                let r = self.fresh_f(w);
                self.out.push(Inst::Conv(Conv::IntToF(s, w == VW::D), r, xs));
                self.to_bits(w, r)
            }
            _ => unreachable!("not lane-wise: {:?}", op),
        }
    }

    fn vx(&mut self, op: VX, d: VReg, a: VReg, b: VReg) {
        let w = match op {
            VX::And | VX::Or | VX::Xor | VX::AndNot => VW::D,
            VX::Add(w) | VX::Sub(w) | VX::MulLo(w) | VX::MinS(w) | VX::MaxS(w) | VX::MinU(w) | VX::MaxU(w) => w,
            VX::AddSatU(w) | VX::SubSatU(w) | VX::AddSatS(w) | VX::SubSatS(w) => w,
            VX::ICmp(_, w) | VX::UCmp(_, w) | VX::CmpEq(w) | VX::CmpGtS(w) => w,
            VX::ShlV(w) | VX::ShrSV(w) | VX::ShrUV(w) | VX::ShlI(w, _) | VX::ShrUI(w, _) | VX::ShrSI(w, _) => w,
            VX::Neg(w) | VX::Abs(w) => w,
            VX::FAdd(w, _) | VX::FSub(w, _) | VX::FMul(w, _) | VX::FDiv(w, _) => w,
            VX::FMinLt(w) | VX::FMaxGt(w) | VX::FMinNum(w) | VX::FMaxNum(w) | VX::FCmp(_, w) => w,
            VX::FNeg(w) | VX::FAbs(w) | VX::FSqrt(w, _) | VX::FRound(w, _) | VX::FToI(w) | VX::IToF(w) => w,
            VX::Narrow(w) => {
                let h = half(w);
                let n = lanes(w);
                let mut acc = a;
                for j in 0..2 * n {
                    let src = if j < n { a } else { b };
                    let x = self.get(w, src, j % n);
                    acc = self.put(h, acc, j, x);
                }
                self.out.push(Inst::Mov(d, acc));
                return;
            }
            VX::FCvtLo => {
                let mut acc = a;
                for j in 0..2 {
                    let x = self.get(VW::S, a, j);
                    let f = self.to_f(VW::S, x);
                    let g = self.f.vreg(Cls::F64);
                    self.out.push(Inst::Conv(Conv::F32ToF64, g, f));
                    let bits = self.to_bits(VW::D, g);
                    acc = self.put(VW::D, acc, j, bits);
                }
                self.out.push(Inst::Mov(d, acc));
                return;
            }
            VX::FCvtNarrow => {
                let mut acc = a;
                for j in 0..4 {
                    let x = self.get(VW::D, if j < 2 { a } else { b }, j % 2);
                    let f = self.to_f(VW::D, x);
                    let g = self.f.vreg(Cls::F32);
                    self.out.push(Inst::Conv(Conv::F64ToF32, g, f));
                    let bits = self.to_bits(VW::S, g);
                    acc = self.put(VW::S, acc, j, bits);
                }
                self.out.push(Inst::Mov(d, acc));
                return;
            }
            VX::MoveMask(w) => {
                let mut r = self.k(0);
                for j in 0..lanes(w) {
                    let x = self.get(w, a, j);
                    let sh = self.k(w.bits() as i64 - 1);
                    let t = self.bin(IOp::Shr, U64, x, sh);
                    let jj = self.k(j as i64);
                    let t = self.bin(IOp::Shl, U64, t, jj);
                    r = self.bin(IOp::Or, U64, r, t);
                }
                self.out.push(Inst::Mov(d, r));
                return;
            }
            _ => unreachable!("not expandable: {:?}", op),
        };
        let unary = op.arity() == 1;
        let mut acc = a;
        for k in 0..lanes(w) {
            let x = self.get(w, a, k);
            let y = if unary { x } else { self.get(w, b, k) };
            let r = self.lane(op, w, x, y, k, a, if unary { a } else { b });
            acc = self.put(w, acc, k, r);
        }
        self.out.push(Inst::Mov(d, acc));
    }

    /// `d = acc + dot4(a, b)` per 32-bit lane (VX::SDot / VX::UDot). With `vector`: the bytes
    /// widened to i16 (exact: |i8 x i8| <= 2^14, u8 x u8 < 2^16), multiplied and summed in
    /// adjacent pairs into i32 (MaddH: at most 2 * 255 * 255), adjacent i32 pairs summed into u64
    /// lanes whose low halves are the wrapping four-byte sums (PairAddLongU, then Narrow), added
    /// to acc. Otherwise per-lane scalar code.
    fn dot(&mut self, signed: bool, vector: bool, d: VReg, acc: VReg, a: VReg, b: VReg) {
        if vector {
            let [lo, hi, madd, pairs, narrow, add] = dot_parts(signed);
            let mut v = |op: VX, x: VReg, y: VReg| {
                let r = self.f.vreg(Cls::V128);
                self.out.push(Inst::VX(op, r, x, y));
                r
            };
            let (al, ah, bl, bh) = (v(lo, a, a), v(hi, a, a), v(lo, b, b), v(hi, b, b));
            let (pl, ph) = (v(madd, al, bl), v(madd, ah, bh));
            let (ql, qh) = (v(pairs, pl, pl), v(pairs, ph, ph));
            let s = v(narrow, ql, qh);
            self.out.push(Inst::VX(add, d, acc, s));
            return;
        }
        // (i32 arithmetic on sign-extended lanes, u32 on zero-extended ones: each value is its
        // type's extension)
        let t = ity(VW::S, signed);
        let lane = |e: &mut Self, w: VW, v: VReg, k: u8| if signed { e.get_s(w, v, k) } else { e.get(w, v, k) };
        let mut out = acc;
        for i in 0..4u8 {
            let mut sum = lane(self, VW::S, acc, i);
            for j in 4 * i..4 * i + 4 {
                let (x, y) = (lane(self, VW::B, a, j), lane(self, VW::B, b, j));
                let p = self.bin(IOp::Mul, t, x, y);
                sum = self.bin(IOp::Add, t, sum, p);
            }
            out = self.put(VW::S, out, i, sum);
        }
        self.out.push(Inst::Mov(d, out));
    }

    fn shuffle(&mut self, d: VReg, a: VReg, b: VReg, idx: [u8; 16]) {
        let mut acc = a;
        let mut vals = Vec::with_capacity(16);
        for &i in &idx {
            vals.push(match i {
                0..=15 => self.get(VW::B, a, i),
                16..=31 => self.get(VW::B, b, i - 16),
                _ => self.k(0),
            });
        }
        for (j, v) in vals.into_iter().enumerate() {
            acc = self.put(VW::B, acc, j as u8, v);
        }
        self.out.push(Inst::Mov(d, acc));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One walk's flags are the three whole-body tests' answers, for either back end's inputs.
    #[test]
    fn features_match_the_separate_tests() {
        let mut f = Func::new("features".into(), 0);
        let [p, m] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [a, b, c, d] = std::array::from_fn(|_| f.vreg(Cls::V128));
        let [x, y] = std::array::from_fn(|_| f.vreg(Cls::F64));
        f.block();
        let zeros = f.ops.new_shuffle([0; 16]);
        let kinds = [
            Inst::Mov(p, m),
            Inst::VX(VX::Add(VW::S), d, a, b), Inst::VX(VX::MulLo(VW::D), d, a, b), Inst::VX(VX::AvgU(VW::B), d, a, b),
            Inst::VX3(VX::SDot, d, a, b, c), Inst::VShuffle(d, a, b, zeros),
            Inst::VMaskLoad(d, p, 0, VW::S, m), Inst::VMaskStore(p, 0, d, VW::B, m),
            Inst::VFma(false, false, false, false, d, a, b, c), Inst::VFma(true, false, false, false, d, a, b, c), Inst::VFma(false, true, true, false, d, a, b, c),
            Inst::FMulAdd(false, false, true, x, x, y, y), Inst::FMulAdd(true, false, true, x, x, y, y),
        ];
        let native_vx = |op| !matches!(op, VX::MulLo(VW::D) | VX::SDot);
        let native_mask = |w| matches!(w, VW::S | VW::D);
        let mut seen = [false; 3];
        // every pair of kinds
        for i in &kinds {
            for j in &kinds {
                f.blocks.at_mut(0).set_insts(vec![i.clone(), j.clone()], 0);
                for (x86, shuffle) in [(false, false), (false, true), (true, false), (true, true)] {
                    let mut l = LegalFeatures::default();
                    for i in f.blocks.insts(0) { l.note(i, &native_mask, x86, &native_vx, shuffle); }
                    let want = LegalFeatures {
                        vmask: lowers_vmask(&f, &native_mask), fma_negations: has_fma_negations(&f, x86), expands: needed(&f, &native_vx, shuffle),
                    };
                    assert_eq!(l, want, "{i:?} {j:?} x86 {x86} shuffle {shuffle}");
                    for (s, w) in seen.iter_mut().zip([want.vmask, want.fma_negations, want.expands]) { *s |= w; }
                }
            }
        }
        assert_eq!(seen, [true; 3]);
    }
}
