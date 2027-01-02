//! AArch64 backend (O1): instruction selection and encoding over the shared
//! register allocator (regalloc.rs), plus the runtime glue code the live image
//! needs (lazy-compile entry, stubs, thunks, enter/leave, panic trampolines).
//!
//! ABI (Relax's own = AAPCS64 for host calls): int args x0-x7, float args v0-v7,
//! int returns x0 x1, float returns v0 v1. Callee-saved x19-x28 and the low 64 bits
//! of v8-v15. x18 is the platform register on Darwin and never touched. Frame
//! pointers always on: a function stores its frame record (x29, x30) at x29 before it calls
//! (arm64/late.rs: not before the blocks that need the frame).
//! Scratch, never allocated: x14 x15 (operands), x16 (call targets, immediates),
//! x17 (address offsets), v29 v30 v31.
//!
//! Frame (fp = x29 after the prologue):
//!   [fp + 8]  return address, [fp] caller's fp
//!   [fp - 8 * k]  callee-saved registers (ints then floats)
//!   below: spill area, stack slots, C ABI buffers/staging cells, outgoing stack arguments;
//!   sp = fp - frame (16-aligned)
//! The body addresses the frame through sp with positive offsets.
//!
//! Encodings follow the hand-written encoders of platform/script/compute/src/arm64.rs,
//! extended to 64-bit integer forms.

use crate::cabi::{self, ArgPlan, PLoc, Plan, RetPlan};
use crate::regalloc::{self, scratch_bytes, Alloc, Loc, MLoc, RegConfig, Remat};
use crate::rir::*;
use relax_base::fxhash::HashMap as FxHashMap;

// NEON vector instruction words (.4s / .16b forms; registers or-ed in by the emitters)
#[path = "fast_emit_arm64.rs"]
mod fast_emit;
#[path = "arm64/edges.rs"]
mod edges;
#[path = "arm64/late.rs"]
mod late;

mod v4s {
    pub const FADD: u32 = 0x4E20_D400;
    pub const FSUB: u32 = 0x4EA0_D400;
    pub const FMUL: u32 = 0x6E20_DC00;
    pub const FDIV: u32 = 0x6E20_FC00;
    pub const FCMEQ: u32 = 0x4E20_E400;
    pub const FCMGE: u32 = 0x6E20_E400;
    pub const FCMGT: u32 = 0x6EA0_E400;
    pub const BSL: u32 = 0x6E60_1C00;
    pub const CMEQ: u32 = 0x6EA0_8C00;
    pub const CMGT: u32 = 0x4EA0_3400;
    pub const CMGE: u32 = 0x4EA0_3C00;
    pub const SSHL: u32 = 0x4EA0_4400;
    pub const USHL: u32 = 0x6EA0_4400;
    pub const NEG: u32 = 0x6EA0_B800;
    pub const NOT: u32 = 0x6E20_5800;
    pub const VFNEG: u32 = 0x6EA0_F800;
}


pub const THUNK_SIZE: usize = 32;
pub const STUB_SIZE: usize = 32;

const SP: u8 = 31;
const ZR: u8 = 31;
const FP: u8 = 29;
const LR: u8 = 30;
const S0: u8 = 14; // operand scratch
const S1: u8 = 15; // operand scratch
const IP0: u8 = 16; // call targets, immediates
const IP1: u8 = 17; // address offsets
const FS0: u8 = 30; // float scratch
const FS1: u8 = 31;
/// third float scratch (fused multiply-add's addend)
const FS2: u8 = 29;
/// x8: indirect result register of the C ABI; otherwise a scratch for atomics loops
const X8: u8 = 8;

use crate::arm64::{target_dotprod, target_lse_atomics};

const INT_ARGS: usize = 8;
const FLT_ARGS: usize = 8;

/// Words of an epilogue that returns share: two pairs of saved registers and the frame record's
const EXIT_SHARE_MIN: usize = 5;

/// arm64 isel switches for measurements: `RELAX_A64=none` or `-fuse,-fconst`.
const A64_FUSE: u8 = 1;
const A64_FCONST: u8 = 2;
/// struct copies of >= 32 bytes through 16-byte vector pairs (off: 8-byte pieces; measurement switch)
const A64_QCOPY: u8 = 4;

fn isel_flags(options: &relax_session::Options) -> u8 {
    let mut f = A64_FUSE | A64_FCONST | A64_QCOPY;
    for part in &options.a64 {
        match part.as_str() {
            "none" => f = 0,
            "-fuse" => f &= !A64_FUSE,
            "-fconst" => f &= !A64_FCONST,
            "-qcopy" => f &= !A64_QCOPY,
            _ => {}
        }
    }
    f
}

pub fn reg_config() -> RegConfig {
    RegConfig {
        int_caller: vec![9, 10, 11, 12, 13, 2, 3, 4, 5, 6, 7],
        int_callee: vec![19, 20, 21, 22, 23, 24, 25, 26, 27, 28],
        abi_arg_int: &[0, 1, 2, 3, 4, 5, 6, 7],
        abi_ret_int: &[0, 1],
        flt_caller: vec![16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 0, 1, 2, 3, 4, 5, 6, 7],
        flt_callee: vec![8, 9, 10, 11, 12, 13, 14, 15],
        slot_index_free: false,
        clobbers: Some(arm64_clobbers),
        sym_class: 0,
        store_imm: |k| k == 0,
        fconst_remat: true,
        remat_cost: arm64_remat_cost,
        float_windows: true,
        defers: arm64_defers,
        pair_cells: true,
    }
}

/// Allocatable registers for a body, including ABI restrictions on aggregate result moves.
pub fn reg_config_for_func(options: &relax_session::Options, f: &Func) -> RegConfig {
    let mut cfg = reg_config();
    let mut has_c_int_parts_ret = false;
    if let Some(RetPlan::Parts(parts)) = f.aux().cabi.as_ref().map(|s| cabi::plan(s, s.conv.target()).ret) {
        cfg.flt_caller.retain(|x| *x >= 8);
        has_c_int_parts_ret = parts.iter().any(|p| matches!(p.loc, PLoc::Int(_)));
    }
    if !crate::stats::opt_off(options, "-a64x018") {
        if !has_c_int_parts_ret {
            cfg.int_caller.extend_from_slice(&[0, 1]);
        }
        cfg.int_caller.push(X8);
    }
    cfg
}

/// Instructions whose code leaves the condition flags alone (no compare, test or flag-setting
/// form in any of their lowerings): a compare's selects read its flags across them. Plain integer
/// add / sub / mul / logic / shifts (W and X forms), int conversions, float add / sub / mul / div,
/// constants and copies.
/// (`m = min(a, b); t = m - p; n = max(a, b)` was `cmp; cset; csel; sub; cmp #0; csel`.)
fn keeps_flags(i: &Inst) -> bool {
    match i {
        Inst::IBin(op, it, ..) | Inst::IBinI(op, it, ..) => (it.bits == 64 || *it == U32) && matches!(op, IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr),
        Inst::Conv(Conv::IntToF(..) | Conv::IntToInt(_), ..) => true,
        Inst::FBin(FOp::Add | FOp::Sub | FOp::Mul | FOp::Div, ..) => true,
        Inst::Iconst(..) | Inst::Mov(..) => true,
        _ => false,
    }
}

/// RegConfig::defers: the pairs the block loop emits at the second instruction's position --
/// a constant shift into arithmetic or a field extraction (shifted_operand), a 64-bit multiply
/// into the next add / sub or indexed access (mul_add), a byte / bit reverse into the next
/// right shift by 32 / 48 (narrow_bswap), and `t = x & K; c = t ==/!= 0` before a branch on c (the
/// tst). The first result is read only by the second. The emitter's own conditions (flags, bounds,
/// operand locations) only narrow these shapes; the loop asks this before each deferral.
fn arm64_defers(ops: &OpPool, b: BlockRef<'_>, k: usize, uses: &[u32]) -> bool {
    let n = b.insts.len();
    let once = |t: VReg| uses[t.0 as usize] == 1;
    // a carry compare into the add of its carry; a lane or a float's bits between float registers
    if k + 1 < n && (carry_pair(&b.insts[k], &b.insts[k + 1]).is_some_and(|c| once(c.0)) || lane_pair(&b.insts[k], &b.insts[k + 1]).is_some_and(once)) {
        return true;
    }
    // `t = x & K` before a branch on `t ==/!= 0`: tst x, #K
    if let (Some(Cmp::K(Cond::Eq | Cond::Ne, _, t2, 0)), ne) = regalloc::branch_compare(ops, b, uses) {
        if k + 1 == ne {
            return matches!(b.insts[k], Inst::IBinI(IOp::And, _, t, x, _) if x != t && once(t) && t2 == t);
        }
    }
    if k + 1 >= n {
        return false;
    }
    let next = &b.insts[k + 1];
    match b.insts[k] {
        Inst::IBinI(IOp::Shr, U64, t, a, 32..=63) if a != t && once(t)
            && matches!(*next, Inst::IBin(IOp::And | IOp::Or | IOp::Xor, U32, _, x, y) if (x == t) != (y == t)) => true,
        Inst::IBinI(IOp::Rotl, it, t, _, k) if once(t) && rotated_operand(it, k).is_some() => match *next {
            Inst::IBin(IOp::And | IOp::Or | IOp::Xor, n, _, x, y) => rotated_width(it, n) && (y == t) != (x == t),
            _ => false,
        },
        Inst::IBinI(op @ (IOp::Shl | IOp::Shr), it, t, _, sh) if (it.bits == 64 || it == U32) && (1..i64::from(it.bits)).contains(&sh) && once(t) => match *next {
            Inst::Conv(Conv::IntToInt(dst), _, x) => op == IOp::Shr && x == t && sh + i64::from(dst.bits) <= i64::from(it.bits),
            Inst::IBinI(IOp::And, _, _, x, mask) => op == IOp::Shr && x == t && mask > 0 && (mask as u64 + 1).is_power_of_two(),
            Inst::IBin(IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor, n, _, x, y) if rotated_width(it, n) && y == t && x != t => true,
            Inst::IBin(IOp::Add | IOp::And | IOp::Or | IOp::Xor, n, _, x, y) if rotated_width(it, n) && x == t && y != t => true,
            _ => false,
        },
        Inst::IBin(IOp::Mul, it, t, a, m) if it.bits == 64 && a != t && m != t && once(t) => mul_add_next(t, next),
        Inst::IBinI(IOp::Mul, it, t, a, _) if it.bits == 64 && a != t && once(t) => mul_add_next(t, next),
        Inst::INot(it, t, a) if (it.bits == 64 || it == U32) && a != t && once(t) => match *next {
            Inst::IBin(IOp::And | IOp::Or | IOp::Xor, n, _, x, y) => rotated_width(it, n) && (x == t) != (y == t),
            _ => false,
        },
        Inst::FUnary(op, w, t, _) if once(t) && round_mode(op).is_some() => matches!(*next, Inst::Conv(Conv::FToInt(from, _), _, x) if x == t && from == w),
        Inst::IBit(BitOp::Bswap | BitOp::Rev, t, _) if once(t) => matches!(*next, Inst::IBinI(IOp::Shr, it, _, x, 32 | 48) if x == t && it.bits == 64 && !it.signed),
        _ => false,
    }
}

/// `a = op; .. b = a` with `a` read only by that copy: the operation writes b, when nothing
/// between the two reads or writes b. A named local is never merged away (the debugger reads it
/// at later calls), and one that is copied into keeps its old value at a call between them.
/// RELAX_OPT=-a64copy: off.
fn merge_copies_cow(f: &mut std::borrow::Cow<'_, Func>) {
    const WINDOW: usize = 32;
    if !f.blocks.insts_with(op::MOV).any(|i| matches!(i, Inst::Mov(..))) {
        return;
    }
    let mut kept = GenScratch::take();
    let GenScratch { uses, tu, merged, .. } = &mut kept;
    uses.resize(f.vregs.len(), 0);
    for b in &f.blocks {
        for i in b.insts {
            regalloc::for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
        }
        regalloc::term_uses(&f.ops, &b.term, tu);
        for u in tu.iter() {
            uses[u.0 as usize] += 1;
        }
    }
    let named = f.dbg_vregs();
    let is_named = |v: VReg| named.binary_search(&v.0).is_ok();
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].may_have(op::MOV) { continue; }
        merged.clear();
        for k in 1..f.blocks.insts(bi).len() {
            let insts = f.blocks.insts(bi);
            let Inst::Mov(b, a) = insts[k] else { continue };
            if a == b || uses[a.0 as usize] != 1 || f.cls(a) != f.cls(b) || is_named(a) {
                continue;
            }
            let mut to = None;
            for j in (k.saturating_sub(WINDOW)..k).rev() {
                if merged.get(j) == Some(&true) {
                    continue;
                }
                let mut inst = insts[j];
                if let Some(d) = plain_result(&mut inst).filter(|d| **d == a) {
                    *d = b;
                    to = Some((j, inst));
                    break;
                }
                let mut stop = matches!(inst, any_call!()) && is_named(b);
                regalloc::for_uses(&f.ops, &inst, |u| stop |= u == b);
                regalloc::for_defs(&f.ops, &inst, |d| stop |= d == a || d == b);
                if stop {
                    break;
                }
            }
            let Some((j, inst)) = to else { continue };
            merged.resize(insts.len(), false);
            merged[k] = true;
            *f.to_mut().blocks.inst_mut(bi, j) = inst;
        }
        if !merged.is_empty() {
            f.to_mut().blocks.at_mut(bi).retain(|k, _| merged.get(k) != Some(&true));
        }
    }
    kept.keep();
}

/// The result of an instruction that only computes one integer or float value. Not a load's:
/// merging those made the script interpreter's loop longer.
fn plain_result(i: &mut Inst) -> Option<&mut VReg> {
    match i {
        Inst::Iconst(d, _) | Inst::Fconst(d, ..) | Inst::SlotAddr(d, _) | Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..) | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::IBit(_, d, _)
        | Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) | Inst::FBin(_, _, d, ..) | Inst::FUnary(_, _, d, _) | Inst::Conv(_, d, _) => Some(d),
        _ => None,
    }
}

/// The convert to an integer that rounds as `op` does (fcvtn / p / m / z / a, the signed W form's
/// rmode and opcode bits)
fn round_mode(op: FUn) -> Option<u32> {
    Some(match op {
        FUn::RoundEven => 0x1E20_0000,
        FUn::Ceil => 0x1E28_0000,
        FUn::Floor => 0x1E30_0000,
        FUn::Trunc => FCVTZ,
        FUn::RoundAway => 0x1E24_0000,
        FUn::Neg | FUn::Abs | FUn::Sqrt => return None,
    })
}

/// A carry compare and the 64-bit add of its carry: (the carry, the compare's operands as
/// `lower < higher` -- the higher one a register or a constant -- the add's result and its other
/// operand).
fn carry_pair(first: &Inst, second: &Inst) -> Option<(VReg, VReg, Result<VReg, i64>, VReg, VReg)> {
    let (c, low, high) = match *first {
        Inst::ICmp(Cond::Lt, false, c, x, y) => (c, x, Ok(y)),
        Inst::ICmp(Cond::Gt, false, c, x, y) => (c, y, Ok(x)),
        Inst::ICmpI(Cond::Lt, false, c, x, k) => (c, x, Err(k)),
        _ => return None,
    };
    regalloc::carry_compare(first)?;
    let (d, other, it) = regalloc::carry_add(second, c)?;
    (it.bits == 64).then_some((c, low, high, d, other))
}

/// A value moved between float registers through a general one: a 64- or 32-bit lane taken as a
/// float's bits, or a float's bits built into a vector. The general register's value, read only by
/// the second instruction when this returns it.
fn lane_pair(first: &Inst, second: &Inst) -> Option<VReg> {
    match (first, second) {
        (Inst::VX(VX::Extract(w @ (VW::D | VW::S), _), t, _, _), Inst::Conv(Conv::BitsToF(wide), _, x)) if x == t && *wide == (*w == VW::D) => Some(*t),
        (Inst::Conv(Conv::FToBits(true), t, _), next) if regalloc::vector_build_reads(next, *t) => Some(*t),
        _ => None,
    }
}

/// The selects arm64 makes on a compare's flags: csel / fcsel take any condition (a float compare's
/// conditions are false when unordered but for `!=`, as Rust's).
pub fn arm64_sel_ok(_: &Cmp, data: Cls) -> bool {
    matches!(data, Cls::I | Cls::F32 | Cls::F64)
}

/// The `ror` amount of a constant rotate left by `k` that a logical instruction's shifted
/// operand can make: a 64-bit or unsigned 32-bit value, and not a whole turn.
fn rotated_operand(it: IntTy, k: i64) -> Option<u32> {
    if !(it.bits == 64 || it == U32) {
        return None;
    }
    let w = it.bits as u64;
    let left = k as u64 % w;
    (left != 0).then(|| (w - left) as u32)
}

/// A logical operation of type `n` takes the rotate of type `it` as its operand: both on whole
/// x registers, or both on unsigned 32-bit values (the w form zero-extends, as the pair did).
fn rotated_width(it: IntTy, n: IntTy) -> bool {
    if it.bits == 64 { n.bits == 64 } else { n == U32 }
}

/// mul_add's second instructions for a product t
fn mul_add_next(t: VReg, next: &Inst) -> bool {
    match *next {
        Inst::LoadX(_, _, base, x, 0, _) => x == t && base != t,
        Inst::StoreX(_, base, x, 0, _, src) => x == t && base != t && src != t,
        Inst::IBin(IOp::Add, it, _, x, y) => it.bits == 64 && (x == t) != (y == t),
        Inst::IBin(IOp::Sub, it, _, x, y) => it.bits == 64 && y == t && x != t,
        _ => false,
    }
}

/// Instructions Gen::remat_into / mov_imm take to recompute a value (RegConfig::remat_cost): a
/// constant is one orr for a logical immediate, else one movz / movn plus a movk per remaining
/// halfword that is neither all zeros nor all ones; addresses and slot offsets one.
fn arm64_remat_cost(r: &Remat) -> u8 {
    let Remat::Const(v) = *r else { return 1 };
    let u = v as u64;
    let (mut zeros, mut ones) = (0u8, 0u8);
    for k in 0..4 {
        let h = (u >> (16 * k)) & 0xffff;
        zeros += (h == 0) as u8;
        ones += (h == 0xffff) as u8;
    }
    if zeros.max(ones) < 3 && bitmask_imm(u).is_some() {
        return 1;
    }
    (4 - zeros.max(ones)).max(1)
}

/// Registers an instruction overwrites while it runs (RegConfig::clobbers): an asm! block's
/// (every register it names; regalloc also keeps its results out of them), and v0-v7 (bits
/// 32..40) for every instruction whose emitter arm may name them: calls (float arguments and
/// results, aggregate result registers) and the vector sequences with v4-v7 temporaries.
/// v0-v7 are allocatable caller-saved registers everywhere else (reg_config).
fn arm64_clobbers(options: &relax_session::Options, f: &Func, i: &Inst) -> u64 {
    let regs = match i {
        _ if let Some(CallRef { callee: Callee::Asm(b), .. }) = f.ops.as_call(i) => f.ops.asm(b).regs | V0_7,
        // RELAX_OPT=-lowvregs: min / max and lane inserts lose v0-v7 again
        Inst::VX(VX::FMinNum(_) | VX::FMaxNum(_) | VX::Insert(..), ..) if crate::stats::opt_off(options, "-lowvregs") => V0_7,
        _ if keeps_v0_7(f, i) => 0,
        _ => V0_7,
    };
    let uses_x8 = match i {
        Inst::AtomicRmw(op, ..) => !target_lse_atomics(options) || matches!(op, RmwOp::Nand),
        Inst::AtomicCas(..) => !target_lse_atomics(options),
        Inst::Copy(_, _, n) => *n > 256,
        _ => false,
    };
    regs | (u64::from(uses_x8) << X8)
}

/// pair_access's stand-in memory kind for VLoad / VStore pairs
const V128_MEM: Mem = Mem::F64;

/// v0-v7 as regalloc clobber bits (float register r = bit 32 + r)
const V0_7: u64 = 0xff << 32;

/// The instructions whose emitter arms (and the helpers they call) never name v0-v7: they reach
/// vector registers only through use_f / def_f / fin_f / vtmp and the scratch registers v29-v31.
/// Checked against `Gen::inst`, `vinst`, `vx_lanes` and `vx` arm by arm; anything not listed
/// clobbers v0-v7.
fn keeps_v0_7(f: &Func, i: &Inst) -> bool {
    use VW::*;
    match i {
        Inst::Iconst(..) | Inst::IBinI(..) | Inst::ICmpI(..) | Inst::ICmp(..) | Inst::IBin(..) | Inst::IBit(..) | Inst::INeg(..) | Inst::INot(..) => true,
        Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::TlsStatic(..) | Inst::Mov(..) | Inst::Load(..) | Inst::Store(..) | Inst::LoadX(..) | Inst::StoreX(..) => true,
        Inst::Fconst(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..) | Inst::FMulAdd(..) | Inst::Sel(..) | Inst::SelCmp(..) | Inst::Conv(..) | Inst::Copy(..) => true,
        Inst::VLoad(..) | Inst::VStore(..) | Inst::VLoadX(..) | Inst::VStoreX(..) | Inst::VConst(..) | Inst::VSplat(..) | Inst::VExtract(..) | Inst::VInsert(..) => true,
        Inst::VSel(..) | Inst::VFma(..) | Inst::VAny(..) | Inst::VGather(..) => true,
        Inst::VX(op, ..) => {
            let _ = f;
            match *op {
                VX::FAdd(w, n) | VX::FSub(w, n) | VX::FMul(w, n) | VX::FDiv(w, n) => matches!(w, S | D) && n != NanBits::Intel,
                VX::FMinNeon(w) | VX::FMaxNeon(w) | VX::FMinLt(w) | VX::FMaxGt(w) | VX::FCmp(_, w) => matches!(w, S | D),
                VX::FMinNum(w) | VX::FMaxNum(w) => matches!(w, S | D),
                VX::MinS(D) | VX::MaxS(D) | VX::MinU(D) | VX::MaxU(D) => true,
                VX::ShlV(_) | VX::ShrSV(_) | VX::ShrUV(_) | VX::ICmp(..) | VX::UCmp(..) | VX::Neg(_) | VX::FCvtLo => true,
                VX::FNeg(w) | VX::FAbs(w) | VX::FRound(w, _) | VX::FToI(w) | VX::IToF(w) => matches!(w, S | D),
                VX::FSqrt(w, n) => matches!(w, S | D) && n != NanBits::Intel,
                // vx's three-same table
                VX::Add(_) | VX::Sub(_) | VX::MaxS(_) | VX::MinS(_) | VX::MaxU(_) | VX::MinU(_) | VX::CmpEq(_) | VX::CmpGtS(_) => true,
                VX::AddSatU(_) | VX::AddSatS(_) | VX::SubSatU(_) | VX::SubSatS(_) | VX::AvgU(_) | VX::ZipLo(_) | VX::ZipHi(_) => true,
                VX::MulLo(w) => w != D,
                VX::And | VX::Or | VX::Xor | VX::AndNot | VX::Splat(_) | VX::FromLo64 | VX::Extract(..) | VX::Insert(..) => true,
                _ => false,
            }
        }
        _ => false,
    }
}

static RIR_MAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Stack storage alignment floor (frame::slot_layout_aligned): ldr / str x and ldp / stp scale
/// their immediate by the access size, so an 8-byte field of a 4-aligned aggregate past the
/// unscaled range needs `mov ip, #off; ldr [sp, ip]`, and q pairs on 16 need a 16-aligned base
fn a64_slot_align(size: u32) -> u32 {
    if size >= 16 {
        16
    } else if size >= 8 {
        8
    } else {
        1
    }
}

/// The emitted function's RIR, then `# counts` with each block's profile count (-1 = not counted)
fn emitted_dump(f: &Func) -> String {
    let mut s = f.dump();
    s.push_str("# counts");
    for b in &f.blocks {
        s.push_str(&format!(" {}", b.count()));
    }
    s.push('\n');
    s
}

/// Record `Compiled::rir_map` (code offset -> RIR block/instruction) in later compiles (asm dumps)
pub fn set_rir_map(on: bool) {
    RIR_MAP.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub use crate::rir::Compiled;

/// Resolve the host's private calls and keep both functions in one installable body.
pub fn join_part(host: Compiled, part: Compiled) -> Result<Compiled, String> {
    crate::rir::join_native_part(host, part, |site, p_off| {
        if !branch_reaches(RelocKind::A64Branch26, site.into(), p_off.into()) {
            return Err("private call is unaligned or exceeds bl range");
        }
        let words = (i64::from(p_off) - i64::from(site)) / 4;
        Ok(0x9400_0000 | (words as u32 & 0x03ff_ffff))
    })
}

/// Addresses the backend needs from the runtime.
pub struct Env {
    /// where the function slots' tables and thunks are
    pub slots: SlotsPtr,
    /// pthread TSD slot holding this thread's thread-local block (0 = none yet)
    pub tls_key: u64,
    /// glue that allocates the calling thread's block: returns it in x16, preserves all else
    pub tls_slow: u64,
    /// `Term::Resume`'s call target (the runtime's resume trampoline; never returns)
    pub resume: u64,
    /// thorough register allocation (live-range splitting at loops, copy coalescing): for code
    /// that runs hot (O3, compute kernels); first compiles take the quicker allocation
    pub opt_regs: bool,
    /// the embedder's symbol value table (u64 per `Sym::id`)
    pub syms: u64,
    /// how each symbol may be encoded (`SymClass` as u8 per `Sym::id`; 0 = no table: all Far)
    pub sym_class: u64,
    /// the embedder links branch fields (`X64Branch32` / `A64Branch26`) with veneers for targets
    /// out of reach (`rir::link_with`): host and runtime calls become direct `call`/`bl`. Off:
    /// they call through pool words (position-independent code, e.g. stored compute kernels).
    pub near: bool,
}

impl Env {
    /// The environment of standalone code (code outside Relax's Rust JIT): no function slots, no
    /// thread-local block, no resume trampoline, no symbol table; host calls go through pool words, so
    /// the code is position independent. `opt_regs`: thorough register allocation.
    pub fn standalone(opt_regs: bool) -> Env {
        Env { slots: SlotsPtr::NONE, tls_key: 0, tls_slow: 0, resume: 0, opt_regs, syms: 0, sym_class: 0, near: false }
    }

    /// The current value of a relocated word.
    pub fn reloc_value(&self, r: Reloc) -> u64 {
        match r {
            Reloc::Sym(s) => unsafe { s.value(self.syms) },
            Reloc::Slot(id) => self.slots.table(id),
            Reloc::Thunk(id) => self.slots.callable(id),
            Reloc::Call(id) => self.slots.thunk(id),
            Reloc::Body(id) => self.slots.body(id),
            // macOS / Android: TSD or bionic slot byte offset (`ldr x16, [x16, #offset]`);
            // native Linux AArch64: signed i32 byte offset from tpidr_el0 (`TLS_BYTE_OFFSET`);
            // under Relax on Android / Linux: the two-load key as-is (`TLS_TWO_LOAD`).
            Reloc::TlsKey => {
                if TLS_TWO_LOAD {
                    self.tls_key
                } else if TLS_BYTE_OFFSET {
                    debug_assert!(i32::try_from(self.tls_key as i64).is_ok());
                    self.tls_key as i32 as i64 as u64
                } else {
                    self.tls_key * 8
                }
            }
            Reloc::TlsSlow => self.tls_slow,
            Reloc::Resume => self.resume,
            Reloc::Value(v) => v,
        }
    }
}

// ------------------------------------------------------------ encoder

// condition codes
const EQ: u8 = 0;
const NE: u8 = 1;
const HS: u8 = 2;
const LO: u8 = 3;
const MI: u8 = 4;
const VS: u8 = 6;
const HI: u8 = 8;
const LS: u8 = 9;
const GE: u8 = 10;
const LT: u8 = 11;
const GT: u8 = 12;
const LE: u8 = 13;

// load/store, unsigned scaled offset forms
const LDRB: u32 = 0x3940_0000;
const LDRSB: u32 = 0x3980_0000;
const STRB: u32 = 0x3900_0000;
const LDRH: u32 = 0x7940_0000;
const LDRSH: u32 = 0x7980_0000;
const STRH: u32 = 0x7900_0000;
const LDRW: u32 = 0xB940_0000;
const LDRSW: u32 = 0xB980_0000;
const STRW: u32 = 0xB900_0000;
const LDRX: u32 = 0xF940_0000;
const STRX: u32 = 0xF900_0000;
const LDRS: u32 = 0xBD40_0000;
const STRS: u32 = 0xBD00_0000;
const LDRD: u32 = 0xFD40_0000;
const STRD: u32 = 0xFD00_0000;
/// `ldar x16, [x17]`
const LDAR_X16_X17: u32 = 0xC8DF_FC00 | (IP1 as u32) << 5 | IP0 as u32;
/// `isb` (sy)
const ISB: u32 = 0xD503_3FDF;
/// `adrp x17, #0`
const ADRP_X17: u32 = 0x9000_0000 | IP1 as u32;

// float data processing (single; | DBL for double)
const DBL: u32 = 0x0040_0000;
const FADD: u32 = 0x1E20_2800;
const FSUB: u32 = 0x1E20_3800;
const FMUL: u32 = 0x1E20_0800;
const FDIV: u32 = 0x1E20_1800;
// added by the compiler lane for FOp::Min/Max (IEEE minNum/maxNum = Rust min/max)
const FMAXNM: u32 = 0x1E20_6800;
const FMINNM: u32 = 0x1E20_7800;
const FABS: u32 = 0x1E20_C000;
const FNEG: u32 = 0x1E21_4000;
const FSQRT: u32 = 0x1E21_C000;
const FRINTN: u32 = 0x1E24_4000;
const FRINTP: u32 = 0x1E24_C000;
const FRINTM: u32 = 0x1E25_4000;
const FRINTZ: u32 = 0x1E25_C000;
const FRINTA: u32 = 0x1E26_4000;
const FCVTZ: u32 = 0x1E38_0000;
const FMOVR: u32 = 0x1E20_4000;

struct Asm {
    w: Vec<u32>,
    /// Flags an instruction set for a later b.cond (`mark_flags`): where the run of it and the
    /// flag-neutral code after it ends. The neutral encoders (mov, extend, loads and stores,
    /// constants) extend the run (`neutral`); any other word leaves the code past it, and the
    /// flags count as gone (`flags_kept`): what reads them makes them again.
    flags: Option<usize>,
}

impl Asm {
    fn e(&mut self, x: u32) {
        self.w.push(x);
    }
    fn pos(&self) -> usize {
        self.w.len()
    }
    /// The flags of the instruction just emitted are read later, past flag-neutral code only.
    fn mark_flags(&mut self) {
        self.flags = Some(self.pos());
    }
    /// The flags `mark_flags` marked still hold here.
    fn flags_kept(&self) -> bool {
        self.flags == Some(self.pos())
    }
    /// A flag-neutral encoder wrote the words from `p` on: a run of marked flags it continues
    /// goes on (it may start inside the run: one neutral encoder calling another).
    fn neutral(&mut self, p: usize) {
        if let Some(e) = self.flags {
            self.flags = (p <= e).then_some(self.pos());
        }
    }

    // ---- integer moves and constants
    fn mov(&mut self, d: u8, m: u8) {
        if d != m {
            // orr xd, xzr, xm
            let p = self.pos();
            self.e(0xAA00_03E0 | (m as u32) << 16 | d as u32);
            self.neutral(p);
        }
    }
    /// mov to/from sp (add xd, xn, #0)
    fn mov_sp(&mut self, d: u8, n: u8) {
        self.e(0x9100_0000 | (n as u32) << 5 | d as u32);
    }
    fn mov_imm(&mut self, d: u8, v: i64) {
        let u = v as u64;
        let mut zeros = 0;
        let mut ones = 0;
        for k in 0..4 {
            let h = (u >> (16 * k)) & 0xffff;
            if h == 0 {
                zeros += 1;
            }
            if h == 0xffff {
                ones += 1;
            }
        }
        // a value movz/movn + movk need 2+ instructions for that is a logical immediate (SWAR masks
        // 0x8080.., 0x0101.., 0x00ff00ff..): orr d, xzr, #imm (register 31 is sp as orr's destination)
        if zeros.max(ones) < 3 && d != 31 {
            if let Some((n, immr, imms)) = bitmask_imm(u) {
                self.e(0xB200_03E0 | n << 22 | immr << 16 | imms << 10 | d as u32);
                return;
            }
        }
        if ones > zeros {
            // movn then movk the halves that are not 0xffff
            let mut first = true;
            for k in 0..4u32 {
                let h = ((u >> (16 * k)) & 0xffff) as u32;
                if h == 0xffff {
                    continue;
                }
                if first {
                    self.e(0x9280_0000 | k << 21 | ((!h) & 0xffff) << 5 | d as u32);
                    first = false;
                } else {
                    self.e(0xF280_0000 | k << 21 | h << 5 | d as u32);
                }
            }
            if first {
                // all ones
                self.e(0x9280_0000 | d as u32);
            }
        } else {
            let mut first = true;
            for k in 0..4u32 {
                let h = ((u >> (16 * k)) & 0xffff) as u32;
                if h == 0 {
                    continue;
                }
                if first {
                    self.e(0xD280_0000 | k << 21 | h << 5 | d as u32);
                    first = false;
                } else {
                    self.e(0xF280_0000 | k << 21 | h << 5 | d as u32);
                }
            }
            if first {
                self.e(0xD280_0000 | d as u32);
            }
        }
    }
    /// Always 4 instructions (patchable absolute address).
    fn mov_imm64_fixed(&mut self, d: u8, v: u64) {
        self.e(0xD280_0000 | ((v & 0xffff) as u32) << 5 | d as u32);
        for k in 1..4u32 {
            self.e(0xF280_0000 | k << 21 | (((v >> (16 * k)) & 0xffff) as u32) << 5 | d as u32);
        }
    }

    // ---- integer arithmetic (64-bit)
    fn rrr(&mut self, op: u32, d: u8, n: u8, m: u8) {
        self.e(op | (m as u32) << 16 | (n as u32) << 5 | d as u32);
    }
    fn add_imm(&mut self, d: u8, n: u8, imm: u32) {
        self.e(0x9100_0000 | imm << 10 | (n as u32) << 5 | d as u32);
    }
    fn sub_imm(&mut self, d: u8, n: u8, imm: u32) {
        self.e(0xD100_0000 | imm << 10 | (n as u32) << 5 | d as u32);
    }
    fn add_imm_lsl12(&mut self, d: u8, n: u8, imm: u32) {
        self.e(0x9140_0000 | imm << 10 | (n as u32) << 5 | d as u32);
    }
    fn sub_imm_lsl12(&mut self, d: u8, n: u8, imm: u32) {
        self.e(0xD140_0000 | imm << 10 | (n as u32) << 5 | d as u32);
    }
    /// d = n + v for any v; n and d may be sp. Large constants use IP1,
    /// or the destination when IP1 holds the base. IP0 is preserved unless it is the destination.
    fn add_any(&mut self, d: u8, n: u8, v: i64) {
        let (neg, a) = (v < 0, v.unsigned_abs());
        if a < (1 << 24) {
            let lo = (a & 0xfff) as u32;
            let hi = (a >> 12) as u32;
            let mut src = n;
            if hi != 0 {
                if neg {
                    self.sub_imm_lsl12(d, src, hi);
                } else {
                    self.add_imm_lsl12(d, src, hi);
                }
                src = d;
            }
            if lo != 0 || src != d {
                if neg {
                    self.sub_imm(d, src, lo);
                } else {
                    self.add_imm(d, src, lo);
                }
            }
        } else if n == IP1 && (d == IP1 || d == SP) {
            self.e(0xF81F_0FF0); // str x16, [sp, #-16]!
            self.mov_imm(IP0, v);
            self.rrr(0x8B00_0000, IP1, IP1, IP0);
            self.e(0xF841_07F0); // ldr x16, [sp], #16
            if d == SP { self.mov_sp(SP, IP1); }
        } else {
            let tmp = if n == IP1 { d } else { IP1 };
            self.mov_imm(tmp, v);
            // add xd, xn, xm, uxtx (extended form accepts sp)
            self.e(0x8B20_6000 | (tmp as u32) << 16 | (n as u32) << 5 | d as u32);
        }
    }
    fn cmp(&mut self, n: u8, m: u8) {
        self.e(0xEB00_001F | (m as u32) << 16 | (n as u32) << 5);
    }
    fn cset(&mut self, d: u8, cond: u8) {
        self.e(0x9A9F_07E0 | ((cond ^ 1) as u32) << 12 | d as u32);
    }
    fn csel(&mut self, d: u8, n: u8, m: u8, cond: u8) {
        self.e(0x9A80_0000 | (m as u32) << 16 | (cond as u32) << 12 | (n as u32) << 5 | d as u32);
    }
    fn sbfm(&mut self, d: u8, n: u8, immr: u32, imms: u32) {
        self.e(0x9340_0000 | immr << 16 | imms << 10 | (n as u32) << 5 | d as u32);
    }
    fn ubfm(&mut self, d: u8, n: u8, immr: u32, imms: u32) {
        self.e(0xD340_0000 | immr << 16 | imms << 10 | (n as u32) << 5 | d as u32);
    }
    fn lsl_w(&mut self, d: u8, n: u8, s: u32) {
        self.e(0x5300_0000 | ((32 - s) & 31) << 16 | (31 - s) << 10 | (n as u32) << 5 | d as u32);
    }
    /// sign/zero extension of the low `bits` of n into d
    fn extend(&mut self, d: u8, n: u8, bits: u8, signed: bool) {
        if bits >= 64 {
            self.mov(d, n);
            return;
        }
        let p = self.pos();
        let imms = bits as u32 - 1;
        if signed {
            self.sbfm(d, n, 0, imms);
        } else {
            self.ubfm(d, n, 0, imms);
        }
        self.neutral(p);
    }

    // ---- memory
    /// Load/store with any offset. `op` is the unsigned-offset form, `size` the access size.
    fn ldst(&mut self, op: u32, size: u32, t: u8, n: u8, off: i64) {
        let p = self.pos();
        if off >= 0 && off % size as i64 == 0 && off / (size as i64) < 4096 {
            self.e(op | ((off / size as i64) as u32) << 10 | (n as u32) << 5 | t as u32);
        } else if (-256..256).contains(&off) {
            self.e((op & !0x0100_0000) | ((off as u32) & 0x1ff) << 12 | (n as u32) << 5 | t as u32);
        } else {
            // (movz / movn / movk / orr #imm: no flags)
            self.mov_imm(IP1, off);
            self.e((op & !0x0100_0000) | 0x0020_6800 | (IP1 as u32) << 16 | (n as u32) << 5 | t as u32);
        }
        self.neutral(p);
    }
    fn stp_pre(&mut self, t1: u8, t2: u8, n: u8, off: i32) {
        self.e(0xA980_0000 | (((off / 8) as u32) & 0x7f) << 15 | (t2 as u32) << 10 | (n as u32) << 5 | t1 as u32);
    }
    fn ldp_post(&mut self, t1: u8, t2: u8, n: u8, off: i32) {
        self.e(0xA8C0_0000 | (((off / 8) as u32) & 0x7f) << 15 | (t2 as u32) << 10 | (n as u32) << 5 | t1 as u32);
    }
    /// ldp / stp q t1, t2, [xn], #32
    fn pair_q_post(&mut self, load: bool, t1: u8, t2: u8, n: u8) {
        let op = if load { 0xACC0_0000 } else { 0xAC80_0000 };
        self.e(op | 2 << 15 | (t2 as u32) << 10 | (n as u32) << 5 | t1 as u32);
    }
    fn stp(&mut self, fp: bool, t1: u8, t2: u8, n: u8, off: i32) {
        let op = if fp { 0x6D00_0000 } else { 0xA900_0000 };
        self.e(op | (((off / 8) as u32) & 0x7f) << 15 | (t2 as u32) << 10 | (n as u32) << 5 | t1 as u32);
    }
    fn ldp(&mut self, fp: bool, t1: u8, t2: u8, n: u8, off: i32) {
        let op = if fp { 0x6D40_0000 } else { 0xA940_0000 };
        self.e(op | (((off / 8) as u32) & 0x7f) << 15 | (t2 as u32) << 10 | (n as u32) << 5 | t1 as u32);
    }

    // ---- control flow
    fn blr(&mut self, n: u8) {
        self.e(0xD63F_0000 | (n as u32) << 5);
    }
    fn br(&mut self, n: u8) {
        self.e(0xD61F_0000 | (n as u32) << 5);
    }
    fn ret(&mut self) {
        self.e(0xD65F_03C0);
    }
    fn udf(&mut self) {
        self.e(0x0000_0000);
    }
    /// The receiver of `Dispatch::Immutable`, with x17 = a dispatch word's address: x16 = the
    /// word's target (`ldar`), the instruction stream in step with what was loaded (`sync`), then
    /// `blr x16` (`link`) or `br x16`. Writes x16 (and lr for `link`) and keeps the flags.
    fn dispatch_word(&mut self, sync: ReceiverSync, link: bool) {
        self.e(LDAR_X16_X17);
        if sync == ReceiverSync::Isb {
            // cbnz x16, +8: the isb waits for the target (a control dependency); a zero word traps
            self.e(0xB500_0040 | IP0 as u32);
            self.udf();
            self.e(ISB);
        }
        if link {
            self.blr(IP0);
        } else {
            self.br(IP0);
        }
    }
    /// b (patched later); returns the word index
    fn b(&mut self) -> usize {
        self.e(0x1400_0000);
        self.pos() - 1
    }
    fn bcond(&mut self, cond: u8) -> usize {
        self.e(0x5400_0000 | cond as u32);
        self.pos() - 1
    }
    fn cbnz(&mut self, t: u8) -> usize {
        self.e(0xB500_0000 | t as u32);
        self.pos() - 1
    }
    fn cbz(&mut self, t: u8) -> usize {
        self.e(0xB400_0000 | t as u32);
        self.pos() - 1
    }
    fn tbz(&mut self, nz: bool, t: u8, bit: u32) -> usize {
        self.e(if nz { 0x3700_0000 } else { 0x3600_0000 } | (bit >> 5) << 31 | (bit & 31) << 19 | t as u32);
        self.pos() - 1
    }
    fn patch(&mut self, at: usize, target: usize) {
        let rel = target as i64 - at as i64;
        let w = self.w[at];
        // tbz / tbnz: imm14 (+-32 KB); out of range flags TBZ_RANGE (emitted again without them)
        if w & 0x7E00_0000 == 0x3600_0000 {
            if rel < -(1i64 << 13) || rel >= 1i64 << 13 {
                TBZ_RANGE.with(|c| c.set(true));
            }
            self.w[at] = (w & !(0x3FFF << 5)) | ((rel as u32) & 0x3FFF) << 5;
            return;
        }
        // b: imm26 (+-128 MB); b.cond / cbz / cbnz / ldr literal: imm19 (+-1 MB). An offset out
        // of range is never truncated: it flags the emission, which compile() repeats with
        // relaxed branches (or fails past imm26). tbz / tbnz (imm14) flag TBZ_RANGE instead
        // (emitted again with tst + b.cond); adr (imm21) is not patched.
        let is_b = w & 0xFC00_0000 == 0x1400_0000;
        let is_imm19 = w & 0xFF00_0010 == 0x5400_0000 || w & 0x7E00_0000 == 0x3400_0000 || w & 0x3B00_0000 == 0x1800_0000;
        assert!(is_b || is_imm19, "arm64 patch of an unknown encoding {:08x}", w);
        let lim = if w & 0xFC00_0000 == 0x1400_0000 { 1i64 << 25 } else { 1i64 << 18 };
        if rel < -lim || rel >= lim {
            BRANCH_RANGE.with(|c| c.set(true));
        }
        if w & 0xFC00_0000 == 0x1400_0000 {
            self.w[at] = 0x1400_0000 | (rel as u32 & 0x03FF_FFFF);
        } else {
            // b.cond / cbz / cbnz / ldr literal: imm19 at bit 5
            self.w[at] = (w & !(0x7FFFF << 5)) | ((rel as u32) & 0x7FFFF) << 5;
        }
    }

    // ---- float
    fn fp2(&mut self, op: u32, dbl: bool, d: u8, n: u8) {
        self.e(op | if dbl { DBL } else { 0 } | (n as u32) << 5 | d as u32);
    }
    fn fmadd(&mut self, np: bool, na: bool, w: bool, xd: u8, xa: u8, xb: u8, xc: u8) {
        // fmadd c + ab, fmsub c - ab, fnmsub ab - c, fnmadd -ab - c
        let base = match (np, na) {
            (false, false) => 0x1F00_0000,
            (true, false) => 0x1F00_8000,
            (false, true) => 0x1F20_8000,
            (true, true) => 0x1F20_0000,
        };
        self.e(base | if w { DBL } else { 0 } | (xb as u32) << 16 | (xc as u32) << 10 | (xa as u32) << 5 | xd as u32);
    }
    fn fp3(&mut self, op: u32, dbl: bool, d: u8, n: u8, m: u8) {
        self.e(op | if dbl { DBL } else { 0 } | (m as u32) << 16 | (n as u32) << 5 | d as u32);
    }
    fn fmov(&mut self, d: u8, n: u8) {
        if d != n {
            // full 64-bit move (holds either precision)
            self.fp2(FMOVR, true, d, n);
        }
    }
    fn fcmp(&mut self, dbl: bool, n: u8, m: u8) {
        self.e(0x1E20_2000 | if dbl { DBL } else { 0 } | (m as u32) << 16 | (n as u32) << 5);
    }
    /// fmov dd, xn / sd, wn
    fn fmov_from_gp(&mut self, dbl: bool, d: u8, n: u8) {
        self.e(if dbl { 0x9E67_0000 } else { 0x1E27_0000 } | (n as u32) << 5 | d as u32);
    }
    /// fmov xd, dn / wd, sn
    fn fmov_to_gp(&mut self, dbl: bool, d: u8, n: u8) {
        self.e(if dbl { 0x9E66_0000 } else { 0x1E26_0000 } | (n as u32) << 5 | d as u32);
    }
}

fn icc(c: Cond, signed: bool) -> u8 {
    match (c, signed) {
        (Cond::Eq, _) => EQ,
        (Cond::Ne, _) => NE,
        (Cond::Lt, true) => LT,
        (Cond::Le, true) => LE,
        (Cond::Gt, true) => GT,
        (Cond::Ge, true) => GE,
        (Cond::Lt, false) => LO,
        (Cond::Le, false) => LS,
        (Cond::Gt, false) => HI,
        (Cond::Ge, false) => HS,
    }
}

/// Float compare conditions after `fcmp a, b`; all false on unordered except Ne.
fn fcc(c: Cond) -> u8 {
    match c {
        Cond::Eq => EQ,
        Cond::Ne => NE,
        Cond::Lt => MI,
        Cond::Le => LS,
        Cond::Gt => GT,
        Cond::Ge => GE,
    }
}

use crate::passes::fp_imm8;

/// One-instruction encodings of a 4 x 32-bit splat (without Rd): movi / mvni with a
/// shifted byte, or fmov with a float immediate.
fn vimm(bits: u32) -> Option<u32> {
    let enc = |op: u32, v: u32| -> Option<u32> {
        (0..4u32).find(|k| v & !(0xFF << (8 * k)) == 0).map(|k| {
            let imm8 = (v >> (8 * k)) & 0xFF;
            op | (imm8 >> 5) << 16 | (k * 2) << 12 | (imm8 & 31) << 5
        })
    };
    if let Some(w) = enc(0x4F00_0400, bits) {
        return Some(w);
    }
    if let Some(w) = enc(0x6F00_0400, !bits) {
        return Some(w);
    }
    fp_imm8(bits as u64, false).map(|imm8| 0x4F00_F400 | (imm8 >> 5) << 16 | (imm8 & 31) << 5)
}

/// Does an immediate-operand instruction encode without materialising its constant (see ibin_imm,
/// cmp_imm)?
fn imm_fits(i: &Inst) -> bool {
    match *i {
        Inst::ICmpI(c, _, _, _, v) => {
            let (_, v) = below_page(c, v);
            (-4095..4096).contains(&v) || imm_page(v)
        }
        Inst::IBinI(op, it, _, _, v) => match op {
            IOp::Add | IOp::Sub if it == U32 => v.unsigned_abs() < 4096,
            IOp::Add | IOp::Sub => v.unsigned_abs() < (1 << 24),
            // (a rotate takes its count mod the width: `extr`)
            IOp::Shl | IOp::Shr | IOp::Rotl => true,
            IOp::Mul => v > 0 && ((v & (v - 1)) == 0 || mul_shift_add(v).is_some_and(|(k, _)| it != U32 || k < 32)),
            IOp::And | IOp::Or | IOp::Xor if it == U32 => bitmask_imm32(v as u32).is_some(),
            IOp::And | IOp::Or | IOp::Xor => {
                (op == IOp::And && (v == 0xff || v == 0xffff || v == 0xffff_ffff)) || bitmask_imm(v as u64).is_some()
            }
            _ => false,
        },
        _ => true,
    }
}

/// An add / sub / compare immediate in its shifted form: +-(1..4096) << 12.
fn imm_page(v: i64) -> bool {
    v & 0xfff == 0 && v != 0 && v.unsigned_abs() < 1 << 24
}

/// `x <= page - 1` is `x < page`, and `x > page - 1` is `x >= page` (`c <= 0x10ffff`).
fn below_page(c: Cond, v: i64) -> (Cond, i64) {
    match c {
        Cond::Le if v >= 4096 && v.checked_add(1).is_some_and(imm_page) => (Cond::Lt, v + 1),
        Cond::Gt if v >= 4096 && v.checked_add(1).is_some_and(imm_page) => (Cond::Ge, v + 1),
        c => (c, v),
    }
}

/// x * v as one shifted add or subtract: v = 2^k + 1 -> (k, true) `add d, x, x, lsl k`;
/// v = 2^k - 1 -> (k, false) `lsl t, x, k; sub d, t, x` (k >= 2; 1 and powers of two are shifts).
fn mul_shift_add(v: i64) -> Option<(u32, bool)> {
    if v > 2 && ((v - 1) & (v - 2)) == 0 {
        return Some(((v - 1).trailing_zeros(), true));
    }
    if v > 2 && v < i64::MAX && ((v + 1) & v) == 0 {
        return Some(((v + 1).trailing_zeros(), false));
    }
    None
}

/// The (N, immr, imms) fields of a logical-instruction immediate for a 64-bit value: a repeating
/// element (2..64 bits) that is a rotated run of ones. None for 0, all ones and other values.
fn bitmask_imm(v: u64) -> Option<(u32, u32, u32)> {
    bitmask_fields(v, 64)
}

fn bitmask_imm32(v: u32) -> Option<(u32, u32)> {
    bitmask_fields(v as u64, 32).map(|(_, immr, imms)| (immr, imms))
}

fn bitmask_fields(v: u64, mut e: u32) -> Option<(u32, u32, u32)> {
    // smallest period
    while e > 2 {
        let h = e / 2;
        let m = (1u64 << h) - 1;
        if (v & m) != ((v >> h) & m) {
            break;
        }
        e = h;
    }
    let mask = if e == 64 { !0u64 } else { (1u64 << e) - 1 };
    let x = v & mask;
    let c = x.count_ones();
    if c == 0 || c == e {
        return None;
    }
    let ones = (1u64 << c) - 1;
    let ror = |y: u64, r: u32| -> u64 {
        if r == 0 {
            y
        } else {
            ((y >> r) | (y << (e - r))) & mask
        }
    };
    for immr in 0..e {
        if ror(ones, immr) == x {
            let n = if e == 64 { 1 } else { 0 };
            let imms = ((((-(e as i32)) << 1) & 0x3f) as u32) | (c - 1);
            return Some((n, immr, imms));
        }
    }
    None
}

fn mem_op(m: Mem, load: bool) -> (u32, u32) {
    match (m, load) {
        (Mem::Int(1, s), true) => (if s { LDRSB } else { LDRB }, 1),
        (Mem::Int(2, s), true) => (if s { LDRSH } else { LDRH }, 2),
        (Mem::Int(4, s), true) => (if s { LDRSW } else { LDRW }, 4),
        (Mem::Int(_, _), true) => (LDRX, 8),
        (Mem::Int(1, _), false) => (STRB, 1),
        (Mem::Int(2, _), false) => (STRH, 2),
        (Mem::Int(4, _), false) => (STRW, 4),
        (Mem::Int(_, _), false) => (STRX, 8),
        (Mem::F32, true) => (LDRS, 4),
        (Mem::F32, false) => (STRS, 4),
        (Mem::F64, true) => (LDRD, 8),
        (Mem::F64, false) => (STRD, 8),
    }
}

// ------------------------------------------------------------ code generation

#[derive(Clone, Copy)]
enum CondBr {
    B(u8),
    Z(u8),
    Nz(u8),
    /// tbz / tbnz register, bit (only when `Gen::tbz`: +-32 KB)
    Tz(u8, u32),
    Tnz(u8, u32),
}

struct ComparePair {
    x: VReg,
    first: i64,
    second: u8,
    hit: u32,
    miss: u32,
}

/// The emitter's buffers, kept per thread between functions (capacity only: a function starts
/// with every one empty, `take`), handed back once its code is copied out (`give`). A settle
/// rebuild retires them (memo_local); a buffer an arena or a domain holds or past
/// regalloc::MAX_RETAIN_BYTES is not kept as it is (regalloc::scratch_keep), and the two kinds, this
/// and GenScratch, hold no more than that together (regalloc::KeptBuffers).
#[derive(Default)]
struct EmitScratch {
    w: Vec<u32>,
    fixups: Vec<(usize, u32)>,
    fpool: Vec<(usize, u64)>,
    vpool: Vec<(usize, u32)>,
    apool: Vec<(usize, Reloc)>,
    block_pos: Vec<usize>,
    next_block: Vec<u32>,
    thru: Vec<u32>,
    slot_off: Vec<i64>,
    slot_cell: Vec<i64>,
    slot_pos: Vec<i64>,
    vreg_info: Vec<u32>,
    pc_map: Vec<(u32, u64)>,
    relocs: Vec<RelocAt>,
}

relax_session::memo_local! {
    static EMIT_SCRATCH: regalloc::KeptBuffers<EmitScratch>;
}

impl EmitScratch {
    /// This thread's buffers, empty (a nested compile on the thread starts from fresh ones)
    fn take() -> EmitScratch {
        let mut s = EMIT_SCRATCH.try_with(|c| c.take()).unwrap_or_default();
        regalloc::scratch_ready(&mut s.w, 128);
        regalloc::scratch_ready(&mut s.fixups, 16);
        regalloc::scratch_ready(&mut s.fpool, 4);
        regalloc::scratch_ready(&mut s.vpool, 4);
        regalloc::scratch_ready(&mut s.apool, 4);
        regalloc::scratch_ready(&mut s.block_pos, 8);
        regalloc::scratch_ready(&mut s.next_block, 8);
        regalloc::scratch_ready(&mut s.thru, 8);
        regalloc::scratch_ready(&mut s.slot_off, 4);
        regalloc::scratch_ready(&mut s.slot_cell, 4);
        regalloc::scratch_ready(&mut s.slot_pos, 16);
        regalloc::scratch_ready(&mut s.vreg_info, 16);
        regalloc::scratch_ready(&mut s.pc_map, 16);
        regalloc::scratch_ready(&mut s.relocs, 4);
        s
    }

    /// `g`'s buffers back to this thread (`g` keeps empty ones).
    fn give(g: &mut Gen<'_>) {
        EmitScratch {
            w: std::mem::take(&mut g.a.w),
            fixups: std::mem::take(&mut g.fixups),
            fpool: std::mem::take(&mut g.fpool),
            vpool: std::mem::take(&mut g.vpool),
            apool: std::mem::take(&mut g.apool),
            block_pos: std::mem::take(&mut g.block_pos),
            next_block: std::mem::take(&mut g.next_block),
            thru: std::mem::take(&mut g.thru),
            slot_off: std::mem::take(&mut g.slot_off),
            slot_cell: std::mem::take(&mut g.slot_cell),
            slot_pos: std::mem::take(&mut g.slot_pos),
            vreg_info: std::mem::take(&mut g.vreg_info),
            pc_map: std::mem::take(&mut g.pc_map),
            relocs: std::mem::take(&mut g.relocs),
        }.keep();
    }

    /// Back to this thread, within the limit they share with its GenScratch.
    fn keep(mut self) {
        let s = &mut self;
        let bytes = scratch_bytes(&mut s.w) + scratch_bytes(&mut s.fixups) + scratch_bytes(&mut s.fpool) + scratch_bytes(&mut s.vpool) + scratch_bytes(&mut s.apool) + scratch_bytes(&mut s.block_pos) + scratch_bytes(&mut s.next_block)
            + scratch_bytes(&mut s.thru) + scratch_bytes(&mut s.slot_off) + scratch_bytes(&mut s.slot_cell) + scratch_bytes(&mut s.slot_pos) + scratch_bytes(&mut s.vreg_info) + scratch_bytes(&mut s.pc_map) + scratch_bytes(&mut s.relocs);
        let _ = EMIT_SCRATCH.try_with(|c| GEN_SCRATCH.try_with(|other| c.give(self, bytes, other)));
    }
}

/// What only the optimised path uses of an emission's buffers, and the temporaries of
/// merge_copies_cow and vreg_facts: kept as EmitScratch is.
#[derive(Default)]
struct GenScratch {
    bare_pos: Vec<usize>,
    dom_read: Vec<bool>,
    cbuf: Vec<i64>,
    pads: Vec<(usize, std::ops::Range<usize>, u32)>,
    post_skip: Vec<usize>,
    /// zero_facts' bits per vreg
    flags: Vec<u8>,
    /// passes::low_bits_only's answer where no result is narrow
    low: Vec<bool>,
    uses: Vec<u32>,
    merged: Vec<bool>,
    tu: Vec<VReg>,
}

relax_session::memo_local! {
    static GEN_SCRATCH: regalloc::KeptBuffers<GenScratch>;
}

impl GenScratch {
    /// This thread's buffers, empty (a nested use finds fresh ones)
    fn take() -> GenScratch {
        let mut s = GEN_SCRATCH.try_with(|c| c.take()).unwrap_or_default();
        regalloc::scratch_ready(&mut s.bare_pos, 8);
        regalloc::scratch_ready(&mut s.dom_read, 8);
        regalloc::scratch_ready(&mut s.cbuf, 4);
        regalloc::scratch_ready(&mut s.pads, 4);
        regalloc::scratch_ready(&mut s.post_skip, 4);
        regalloc::scratch_ready(&mut s.flags, 16);
        regalloc::scratch_ready(&mut s.low, 16);
        regalloc::scratch_ready(&mut s.uses, 16);
        regalloc::scratch_ready(&mut s.merged, 16);
        regalloc::scratch_ready(&mut s.tu, 8);
        s
    }

    /// Back to this thread, with the buffers `g` took (`g` keeps empty ones).
    fn give(mut self, g: &mut Gen<'_>) {
        self.bare_pos = std::mem::take(&mut g.bare_pos);
        self.dom_read = std::mem::take(&mut g.dom_read);
        self.cbuf = std::mem::take(&mut g.cbuf);
        self.pads = std::mem::take(&mut g.pads);
        self.post_skip = std::mem::take(&mut g.post_skip);
        self.keep();
    }

    fn keep(mut self) {
        let s = &mut self;
        let bytes = scratch_bytes(&mut s.bare_pos) + scratch_bytes(&mut s.dom_read) + scratch_bytes(&mut s.cbuf) + scratch_bytes(&mut s.pads) + scratch_bytes(&mut s.post_skip) + scratch_bytes(&mut s.flags) + scratch_bytes(&mut s.low)
            + scratch_bytes(&mut s.uses) + scratch_bytes(&mut s.merged) + scratch_bytes(&mut s.tu);
        let _ = GEN_SCRATCH.try_with(|c| EMIT_SCRATCH.try_with(|other| c.give(self, bytes, other)));
    }
}

struct Gen<'a> {
    used_features: IrFeatureMask,
    /// optional extensions the code uses (LSE atomics, dot products): `isa_excess` checks them
    isa: relax_session::options::CpuFeatures,
    /// isel_flags(options) & A64_FCONST: float constants by fmov #imm / literal loads
    fconst_isel: bool,
    qcopy: bool,
    /// two save cells per instruction (RELAX_OPT=-savepair: off)
    pair_cells: bool,
    /// the block ends `t = x & K; t ==/!= 0; branch`: emitted as tst x, #K (the And skipped)
    test_fuse: Option<(VReg, i64)>,
    /// the compare whose flags the selects right after it read (csel / fcsel on the condition, no
    /// `cmp c, #0`): (its bool vreg when it was made as one and not written since, the compare while
    /// its operands are not written, condition). Valid only for
    /// the selects that follow it in its block with nothing but keeps_flags instructions between:
    /// any other instruction, a fused compare-and-branch, or a block boundary ends it (the flags
    /// then belong to something else).
    sel_chain: Option<(Option<VReg>, Option<Cmp>, u8)>,
    /// The overflow branch (`Cmp::O`) this block ends with, when the block's last instruction is
    /// its op: that op is made once, as adds / subs (`ovf_form`)
    ovf_op: Option<Cmp>,
    /// The IBin arm is making `ovf_op`'s op now: adds / subs at its width
    ovf_form: bool,
    /// the carry the flags hold: an `adds` made it (regalloc::carry_chain), for its `adc`
    carry_flags: Option<VReg>,
    /// vector minimumNumber / maximumNumber quiet their inputs in FS0 / FS1 (not v4 / v5)
    low_vregs: bool,
    /// per vreg, packed (one load per isel check): the VI_* flags (bits 0..8: zero_facts',
    /// passes::low_bits_only, quiet_fp_vregs' widths), passes::zero_above (bits 8..16: the register is zero above that
    /// many bits) and regalloc::sign_above (bits 16..24)
    vreg_info: Vec<u32>,
    /// `ovf_op`'s op set the flags (`Asm::mark_flags`): its branch is a b.vs while they are
    /// kept (`Asm::flags_kept`: flag-neutral code only between)
    ovf_flags: Option<Cmp>,
    /// a zero vector whose definition was skipped: the VInsert of lane 0 right after it reads
    /// it (fmov s, which zeroes lanes 1-3)
    zero_ins: Option<VReg>,
    /// a skipped multiply's operands: the negation right after it is `fnmul`
    fnmul_ins: Option<(VReg, VReg)>,
    /// the adds of this block that post-indexed ldp / stp q already did (Gen::post_add)
    post_skip: Vec<usize>,
    /// the last spill store emitted: (sp offset, register, word position right after it)
    last_spill: Option<(i64, u8, usize)>,
    /// spill windows (Alloc::windows): vreg -> (first use pos, last use pos, register); and the
    /// loads to emit before the instruction at a position
    win: regalloc::PosLists<(u32, u32, u8)>,
    win_start: regalloc::PosLists<(u32, u8)>,
    /// switch::switch_in_range: per block, its Switch needs no range test
    switch_in_range: Vec<bool>,
    /// table words to fill once blocks are placed: (word index, table start, target block)
    jt_fix: Vec<(usize, usize, u32)>,
    a: Asm,
    f: &'a Func,
    al: Alloc,
    /// total frame size below fp (sp = fp - frame)
    frame: i64,
    /// per block: the index of its sibling call (tail::sibling_calls; empty: none)
    tail: Vec<Option<usize>>,
    /// bytes of callee-saved registers below fp
    saved: i64,
    slot_off: Vec<i64>,
    /// per slot: the sp offset of the cell that holds its aligned address when its alignment
    /// is above the frame base's (frame::FRAME_BASE_ALIGN; -1: its slot_off is its address)
    slot_cell: Vec<i64>,
    /// the over-aligned storages the prologue aligns: (start sp offset, alignment, cell)
    realign: Vec<(i64, u32, i64)>,
    /// per value: its frame position when it is a slot address (frame::slot_addr_positions)
    slot_pos: Vec<i64>,
    block_pos: Vec<usize>,
    next_block: Vec<u32>,
    thru: Vec<u32>,
    /// the function carries block counts (e.g. cold deopt exits annotated by js_jit)
    counted: bool,
    fixups: Vec<(usize, u32)>,
    /// float literal pool: (ldr word index, bits)
    fpool: Vec<(usize, u64)>,
    /// vector literal pool: (ldr q word index, lane bits splatted to 4 lanes)
    vpool: Vec<(usize, u32)>,
    /// address pool: (ldr x word index, relocated value)
    apool: Vec<(usize, Reloc)>,
    /// asm! b / bl to symbols: (word index, symbol), sent through veneers after the text
    asm_veneers: Vec<(usize, Sym)>,
    /// `Env::sym_class`: how each symbol is encoded (SymClass::Domain: an offset in the domain block)
    sym_class: u64,
    /// Native Linux TLS uses a signed byte offset even when another host emits the cache.
    tls_byte_offset: bool,
    /// `Env::near`: host and runtime calls are `bl` (the embedder places veneers)
    near: bool,
    pic: bool,
    /// Wrapped slots reached through their replaceable body words (Reloc::Body). Without
    /// an entry profile a full build records every such callee as reached with its caller.
    bypass: bool,
    /// `bypass` for the block being emitted
    bypass_here: bool,
    /// how a bypass call site reaches the body word's target (`compile_dispatch`)
    dispatch: Dispatch,
    /// sp offset of the frame word holding the domain base (-1: the function names no domain symbol)
    dom_slot: i64,
    /// per block: whether its start reads the domain base into that slot (block 0: the prologue;
    /// empty: the function names no domain symbol)
    dom_read: Vec<bool>,
    /// a register nothing else in the function touches, holding the domain base instead of the
    /// frame word (pick_dom_reg)
    dom_reg: Option<u8>,
    /// no trap after a call that never returns (RELAX_OPT=-trapfree: one after each)
    trap_free: bool,
    /// cold returns share a long epilogue, which starts here
    one_exit: bool,
    exit: Option<usize>,
    /// block frequencies (none below O3)
    freq: Option<&'a [f32]>,
    /// no frame record and no frame anywhere (`late`: bare blocks only)
    frameless: bool,
    /// the code being emitted runs with the frame made (always, without a `late` frame)
    framed: bool,
    /// the blocks that run before the frame exists (empty: it is made at the start)
    late: late::Late,
    /// per block, where bare blocks branch to it (`late`; block_pos: where framed ones do)
    bare_pos: Vec<usize>,
    /// the inline TLS reads call `tls_slow` from a stub after the body (tls_cold_stubs): a
    /// `cbz` reaches it (+-1 MB), so a small function only
    cold_tls: bool,
    /// those reads: (the cbz to the stub, a second one of a two-load key, where the stub
    /// branches back to, whether the frame is made there)
    tls_cold: Vec<(usize, Option<usize>, usize, bool)>,
    relocs: Vec<RelocAt>,
    part_calls: Vec<u32>,
    text_words: usize,
    pc_map: Vec<(u32, u64)>,
    cur_pos: u32,
    /// C ABI body: its plan, per-argument buffer (sp offset, -1 = none), result buffer
    cplan: Option<Plan>,
    cbuf: Vec<i64>,
    cret_buf: i64,
    /// sp offset of the C call staging cells (8 bytes each)
    stage: i64,
    /// word index right after the last call's branch-and-link (its return address)
    last_call_ret: usize,
    /// invoked calls: (return word index, caller-saved values to reload, cleanup pad block)
    pads: Vec<(usize, std::ops::Range<usize>, u32)>,
    /// (instruction position, return offset in bytes) of every call: the variable table's sites (dbgloc)
    var_calls: Vec<(u32, u32)>,
    rir_map: Vec<(u32, u32, u32)>,
    rir_map_on: bool,
    /// branch relaxation (a function past imm19's +-1 MB): conditional block branches become
    /// an inverted short branch over a `b` (+-128 MB), constants are built in registers
    /// instead of loaded from the literal pools after the code
    long: bool,
    /// single-bit tests branch with tbz / tbnz (off when one of them did not reach: emitted again)
    tbz: bool,
}

impl<'a> Gen<'a> {
    /// sp offset of spill slot `o` (Loc::Stack(o))
    fn spill_sp(&self, o: i32) -> i64 {
        self.frame - (self.saved + o as i64)
    }

    fn quiet_at(&self, v: VReg, wide: bool) -> bool {
        (self.info(v) >> VI_QUIET_SHIFT) as u8 & quiet_width(wide) != 0
    }

    /// v's packed per-vreg facts (Gen::vreg_info)
    #[inline(always)]
    fn info(&self, v: VReg) -> u32 {
        self.vreg_info.get(v.0 as usize).copied().unwrap_or(0)
    }

    /// defined once, as a zero vector (VConst 0 / FromLo64 of a constant 0)
    #[inline(always)]
    fn zero_vec(&self, v: VReg) -> bool {
        self.info(v) & VI_ZERO_VEC != 0
    }

    /// a single-definition integer / float / vector zero (Iconst 0, Fconst +0.0, VConst 0, a zero
    /// vector from FromLo64 of an integer 0): stores of it store zr
    #[inline(always)]
    fn zero_val(&self, v: VReg) -> bool {
        self.info(v) & VI_ZERO_VAL != 0
    }

    /// defined once, by an f32 load (a register holding it has its upper 96 bits zero)
    #[inline(always)]
    fn f32_load(&self, v: VReg) -> bool {
        self.info(v) & VI_F32_LOAD != 0
    }

    /// a single-def +0.0 constant read only by float compares: never built (fcmp #0.0)
    #[inline(always)]
    fn zero_cmp(&self, v: VReg) -> bool {
        self.info(v) & VI_ZERO_CMP != 0
    }

    /// passes::low_bits_only: a narrow result whose re-extension nobody reads
    #[inline(always)]
    fn low_only(&self, v: VReg) -> bool {
        self.info(v) & VI_LOW_ONLY != 0
    }

    /// passes::zero_above: the register holding v is zero above that many bits
    #[inline(always)]
    fn zero_above(&self, v: VReg) -> u8 {
        (self.info(v) >> 8) as u8
    }

    /// regalloc::sign_above
    #[inline(always)]
    fn sign_above(&self, v: VReg) -> u8 {
        (self.info(v) >> 16) as u8
    }

    /// The register holding v is v's extension from `it`, so a right shift of it is one too.
    fn holds_extended(&self, v: VReg, it: IntTy) -> bool {
        let (zero, sign) = (self.zero_above(v), self.sign_above(v));
        if it.signed { (1..=it.bits).contains(&sign) || (1..it.bits).contains(&zero) } else { (1..=it.bits).contains(&zero) }
    }

    fn cls(&self, v: VReg) -> Cls {
        self.f.cls(v)
    }

    fn use_i(&mut self, v: VReg, scratch: u8) -> u8 {
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => r,
            Loc::Stack(o) => {
                // held in a register over this run of uses (Alloc::windows)
                if let Some(ws) = self.win.get(&v.0) {
                    let p = self.cur_pos;
                    if let Some(&(_, _, r)) = ws.iter().find(|(a, z, _)| *a <= p && p <= *z) {
                        return r;
                    }
                }
                if let Some(r) = self.al.copy_reg.get(&(self.cur_pos, v.0)) {
                    return r;
                }
                let off = self.spill_sp(o);
                // stored from a register by the very last instruction emitted (same block)
                if let Some((d, r, p)) = self.last_spill {
                    if d == off && p == self.a.pos() {
                        if r != scratch {
                            self.a.mov(scratch, r);
                        }
                        return scratch;
                    }
                }
                self.a.ldst(LDRX, 8, scratch, SP, off);
                scratch
            }
            // recomputed at each use (Alloc::remat)
            _ => match self.al.remat[v.0 as usize] {
                Remat::No => ZR,
                _ if self.win_reg(v).is_some() => self.win_reg(v).unwrap(),
                Remat::Offset(b, k) => {
                    let (b, o) = self.resolve_off(b, k as i64);
                    let (rb, o) = match self.slot_base(b) {
                        Some(so) => (SP, so + o),
                        None => (self.use_i(b, scratch), o),
                    };
                    self.a.add_any(scratch, rb, o);
                    scratch
                }
                _ => {
                    self.remat_into(scratch, v);
                    scratch
                }
            },
        }
    }
    /// The register of a window (Alloc::windows) holding v at the current position.
    fn win_reg(&self, v: VReg) -> Option<u8> {
        let p = self.cur_pos;
        self.win.get(&v.0)?.iter().find(|(a, z, _)| *a <= p && p <= *z).map(|w| w.2)
    }
    /// A store's integer value: a recomputed 0 outside a window is xzr (register 31 is xzr as
    /// a store's source).
    fn use_stored(&mut self, v: VReg, scratch: u8) -> u8 {
        match (self.al.loc[v.0 as usize], self.al.remat[v.0 as usize]) {
            (Loc::None, Remat::Const(0)) if self.win_reg(v).is_none() => ZR,
            _ => self.use_i(v, scratch),
        }
    }
    /// A memory base and offset with base + k values that have no register (Alloc::remat)
    /// folded: their base and the summed offset.
    fn resolve_off(&self, mut base: VReg, mut off: i64) -> (VReg, i64) {
        while let (Loc::None, Remat::Offset(b, k)) = (self.al.loc[base.0 as usize], self.al.remat[base.0 as usize]) {
            if off + k as i64 != (off + k as i64) as i32 as i64 {
                break;
            }
            base = b;
            off += k as i64;
        }
        (base, off)
    }
    /// Recomputes a value without a location (Alloc::remat) into r.
    fn remat_into(&mut self, r: u8, v: VReg) {
        self.remat_kind_into(r, self.al.remat[v.0 as usize]);
    }
    /// remat_into for a recomputation kind.
    fn remat_kind_into(&mut self, r: u8, k: Remat) {
        match k {
            // never xzr for 0: register 31 is sp in add-immediate and address operands
            Remat::Const(k) => self.a.mov_imm(r, k),
            Remat::Slot(s) => self.slot_addr_into(r, s),
            Remat::Addr(a) => self.ldr_reloc(r, Reloc::Sym(a)),
            Remat::FnAddr(id) => self.ldr_reloc(r, Reloc::Thunk(id)),
            Remat::Offset(..) => unreachable!("base + k moves through use_i"),
            Remat::VConst(_) => unreachable!("a vector constant is made by use_f"),
            Remat::FConst(..) => unreachable!("a float constant is made by use_f / fconst_to"),
            Remat::No => self.a.mov_imm(r, 0),
        }
    }
    /// A recomputed float constant (Remat::FConst) into x.
    fn fconst_to(&mut self, x: u8, v: VReg) {
        match self.al.remat[v.0 as usize] {
            Remat::FConst(bits, f64_) => self.fconst_into(x, bits, f64_),
            r => unreachable!("float move from {:?}", r),
        }
    }
    /// Slot `s`'s address into r: sp + its offset, or an over-aligned storage's cell
    fn slot_addr_into(&mut self, r: u8, s: u32) {
        match self.slot_cell[s as usize] {
            -1 => self.a.add_any(r, SP, self.slot_off[s as usize]),
            cell if cell < 8 * 4096 => self.a.ldst(LDRX, 8, r, SP, cell),
            // (a far cell through r itself: ldst's far form would take ip1, which may be live here)
            cell => {
                self.a.add_any(r, SP, cell);
                self.a.ldst(LDRX, 8, r, r, 0);
            }
        }
    }
    /// A stack-slot address without a register (Alloc::remat) as a load/store base: sp + its
    /// offset (an over-aligned one is no fixed offset: its cell is loaded as a register's value).
    fn slot_base(&self, base: VReg) -> Option<i64> {
        match (self.al.loc[base.0 as usize], self.al.remat[base.0 as usize]) {
            (Loc::None, Remat::Slot(s)) if self.slot_cell[s as usize] < 0 => Some(self.slot_off[s as usize]),
            _ => None,
        }
    }
    /// [base + (idx << sh) + off] for an indexed access: the register-offset form when the shift
    /// is 0 or the access size and nothing is added, else ip1 = the address and the offset.
    fn index_addr(&mut self, base: VReg, ri: u8, sh: u8, off: i32, size: u32) -> (u8, Option<(u8, bool)>, i64) {
        let (base, off) = match self.resolve_off(base, off as i64) {
            (b, o) if o == o as i32 as i64 => (b, o as i32),
            _ => (base, off),
        };
        let scaled = sh as u32 == size.trailing_zeros();
        match self.slot_base(base) {
            Some(so) => {
                let off = so + off as i64;
                if off == 0 && (sh == 0 || scaled) {
                    return (SP, Some((ri, sh != 0)), 0);
                }
                // ADD (shifted register) reads register 31 as xzr: sp goes through add_any first
                self.a.add_any(IP1, SP, off);
                if sh == 0 || scaled {
                    return (IP1, Some((ri, sh != 0)), 0);
                }
                self.a.e(0x8B00_0000 | ((sh as u32) << 10) | ((ri as u32) << 16) | ((IP1 as u32) << 5) | IP1 as u32);
                (IP1, None, 0)
            }
            None => {
                let rb = self.use_i(base, S1);
                if off == 0 && (sh == 0 || scaled) {
                    return (rb, Some((ri, sh != 0)), 0);
                }
                // Fold the displacement while the original base and index
                // are still in their own registers. IP1 is free for add_any.
                let (rb, off) = if off.unsigned_abs() >= 256 {
                    self.a.add_any(IP1, rb, i64::from(off));
                    (IP1, 0)
                } else { (rb, off) };
                self.a.e(0x8B00_0000 | ((sh as u32) << 10) | ((ri as u32) << 16) | ((rb as u32) << 5) | IP1 as u32);
                (IP1, None, off as i64)
            }
        }
    }
    /// One load/store at [rn + (rm << (scaled ? size : 0))] (register-offset form) or [rn + off].
    fn ldst_x(&mut self, op: u32, size: u32, t: u8, rn: u8, rm: Option<(u8, bool)>, off: i64) {
        match rm {
            // LDR/STR (register), option LSL (011), S = scaled
            Some((rm, scaled)) => self.a.e((op & !0x0100_0000) | 0x0020_6800 | if scaled { 0x1000 } else { 0 } | (rm as u32) << 16 | (rn as u32) << 5 | t as u32),
            None => self.a.ldst(op, size, t, rn, off),
        }
    }
    fn def_i(&self, v: VReg, scratch: u8) -> u8 {
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => r,
            // a window that starts at this definition (regalloc def windows): computed into its
            // register, which keeps the value after fin_i stores it home
            Loc::Stack(_) => self.win.get(&v.0).and_then(|ws| ws.iter().find(|w| w.0 == self.cur_pos + 1)).map_or(scratch, |w| w.2),
            _ => scratch,
        }
    }
    fn fin_i(&mut self, v: VReg, r: u8) {
        if let Loc::Stack(o) = self.al.loc[v.0 as usize] {
            // nobody reads this store home (Alloc::store_skip): the window's register only
            if self.al.store_skip.contains(&(self.cur_pos, v.0)) {
                self.def_win_copy(v, r);
                return;
            }
            let off = self.spill_sp(o);
            self.a.ldst(STRX, 8, r, SP, off);
            self.last_spill = Some((off, r, self.a.pos()));
            self.def_win_copy(v, r);
        }
    }
    /// Alloc::exit_stores at position p (a block's start or its terminator): region registers home
    fn exit_stores(&mut self, p: u32) {
        for k in self.al.exit_stores.span(p) {
            let (v, r) = *self.al.exit_stores.item(k);
            if let Loc::Stack(o) = self.al.loc[v as usize] {
                let off = self.spill_sp(o);
                self.a.ldst(STRX, 8, r, SP, off);
            }
        }
    }
    /// Alloc::entry_saves at a preheader's terminator: registers into their save slots.
    fn entry_saves(&mut self, p: u32) {
        self.save_cells(self.al.entry_saves.span(p), |al, k| Some(*al.entry_saves.item(k)), true);
    }
    /// A window that starts at this definition (def windows, regions over redefining blocks)
    /// holds the result: computed elsewhere (a scratch), it is copied there.
    fn def_win_copy(&mut self, v: VReg, r: u8) {
        if let Some(c) = self.win.get(&v.0).and_then(|ws| ws.iter().find(|w| w.0 == self.cur_pos + 1)).map(|w| w.2) {
            if c != r {
                self.a.mov(c, r);
            }
        }
    }
    fn use_f(&mut self, v: VReg, scratch: u8) -> u8 {
        if !matches!(self.al.loc[v.0 as usize], Loc::Flt(_)) {
            // held in a register over this run of uses (float windows)
            if let Some(r) = self.win_reg(v) {
                return r;
            }
        }
        match self.al.loc[v.0 as usize] {
            Loc::Flt(x) => x,
            Loc::Stack(o) if self.cls(v) == Cls::V128 => {
                let off = self.spill_sp(o);
                self.vldst(true, scratch, SP, off);
                scratch
            }
            Loc::Stack(o) => {
                let off = self.spill_sp(o);
                self.a.ldst(LDRD, 8, scratch, SP, off);
                scratch
            }
            // recomputed at each use (Alloc::remat)
            Loc::None => {
                match self.al.remat[v.0 as usize] {
                    Remat::VConst(bits) => self.vconst_into(scratch, bits),
                    Remat::FConst(bits, f64_) => self.fconst_into(scratch, bits, f64_),
                    _ => {}
                }
                scratch
            }
            _ => scratch,
        }
    }
    fn def_f(&self, v: VReg, scratch: u8) -> u8 {
        match self.al.loc[v.0 as usize] {
            Loc::Flt(x) => x,
            _ => scratch,
        }
    }
    fn fin_f(&mut self, v: VReg, x: u8) {
        if let Loc::Stack(o) = self.al.loc[v.0 as usize] {
            let off = self.spill_sp(o);
            if self.cls(v) == Cls::V128 {
                self.vldst(false, x, SP, off);
                return;
            }
            self.a.ldst(STRD, 8, x, SP, off);
        }
    }

    fn mloc(&self, v: VReg) -> MLoc {
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => MLoc::R(r),
            Loc::Flt(x) => MLoc::F(x),
            Loc::Stack(o) => MLoc::M(self.spill_sp(o) as i32),
            Loc::None if self.al.remat[v.0 as usize].is_some() => MLoc::K(v.0),
            Loc::None => MLoc::R(ZR),
        }
    }

    /// Emits a sequentialized parallel move. Memory locations are sp offsets of
    /// 8-byte cells; floats are moved as full 64-bit registers.
    fn moves(&mut self, mv: &[(MLoc, MLoc)]) {
        let seq = regalloc::seq_moves(mv, S0, FS0);
        for (d, s) in seq {
            match (d, s) {
                (MLoc::R(d), MLoc::R(s)) => self.a.mov(d, s),
                (MLoc::F(d), MLoc::F(s)) => self.a.fmov(d, s),
                (MLoc::R(d), MLoc::M(o)) => self.a.ldst(LDRX, 8, d, SP, o as i64),
                (MLoc::F(d), MLoc::M(o)) => self.a.ldst(LDRD, 8, d, SP, o as i64),
                (MLoc::M(o), MLoc::R(s)) => self.a.ldst(STRX, 8, s, SP, o as i64),
                (MLoc::M(o), MLoc::F(s)) => self.a.ldst(STRD, 8, s, SP, o as i64),
                (MLoc::M(o), MLoc::M(p)) => {
                    self.a.ldst(LDRX, 8, S1, SP, p as i64);
                    self.a.ldst(STRX, 8, S1, SP, o as i64);
                }
                (MLoc::R(d), MLoc::F(s)) => self.a.fmov_to_gp(true, d, s),
                (MLoc::F(d), MLoc::R(s)) => self.a.fmov_from_gp(true, d, s),
                (MLoc::F(d), MLoc::K(v)) => self.fconst_to(d, VReg(v)),
                (MLoc::M(o), MLoc::K(v)) if self.cls(VReg(v)) != Cls::I => {
                    self.fconst_to(FS1, VReg(v));
                    self.a.ldst(STRD, 8, FS1, SP, o as i64);
                }
                (MLoc::R(d), MLoc::K(v)) => self.remat_into(d, VReg(v)),
                (MLoc::M(o), MLoc::K(v)) => {
                    self.remat_into(S1, VReg(v));
                    self.a.ldst(STRX, 8, S1, SP, o as i64);
                }
                (d @ MLoc::K(_), s) => unreachable!("move {:?} <- {:?}", d, s),
            }
        }
    }

    fn gen(&mut self, options: &relax_session::Options) {
        let reach = regalloc::reachable(self.f);
        if !self.f.naked() {
            let reads = regalloc::domain_base_blocks(self.f, self.sym_class, &reach);
            if !reads.is_empty() {
                self.dom_reg = self.pick_dom_reg(&reach);
                self.dom_read.clear();
                self.dom_read.resize(self.f.blocks.len(), false);
                for b in reads {
                    self.dom_read[b] = true;
                }
            }
        }
        // frame layout
        let n_saved = self.al.used_callee_int.len() + self.al.used_callee_flt.len();
        self.saved = 8 * n_saved as i64;
        // only slots something addresses take space (SROA and inlining leave many unreferenced:
        // the Splash VM's O3 opcode() had 1749 slots, 515 in use); slots whose lifetimes cannot
        // overlap share it (frame::slot_layout)
        let (slot_fp, mut off, over) = crate::frame::slot_layout_aligned(self.f, self.saved + self.al.spill_bytes as i64, !crate::stats::opt_off(options, "-slotcolor"), if crate::stats::opt_off(options, "-a64slotalign") { |_| 1 } else { a64_slot_align }, true);
        // (without slots no value is a slot address)
        // (into the kept buffer: EmitScratch)
        self.slot_pos.clear();
        if self.f.slots.is_empty() {
            self.slot_pos.resize(self.f.vregs.len(), i64::MIN);
        } else {
            self.slot_pos.extend_from_slice(&crate::frame::slot_addr_positions(self.f, &slot_fp));
        }
        // a storage aligned above fp's 16 (laid out with room for it): its aligned address, made
        // once by the prologue, in a cell every address of its slots loads (fp offsets for now)
        // (none in most functions: no table of them then)
        let mut cell_fp = if over.iter().all(|&a| a == 0) { Vec::new() } else { vec![-1i64; slot_fp.len()] };
        let mut over_fp: Vec<(i64, u32, i64)> = Vec::new();
        for s in 0..cell_fp.len() {
            if over[s] == 0 {
                continue;
            }
            if let Some(&(_, _, cell)) = over_fp.iter().find(|r| r.0 == slot_fp[s]) {
                cell_fp[s] = cell;
                continue;
            }
            off = (off + 7) / 8 * 8 + 8;
            over_fp.push((slot_fp[s], over[s], off));
            cell_fp[s] = off;
        }
        // C ABI body: buffers that rebuild aggregate params from their registers, and the
        // buffer an aggregate result is written to before Ret loads it into registers
        let mut cbuf_fp: Vec<i64> = Vec::new();
        let mut cret_fp = 0i64;
        if let Some(sig) = &self.f.aux().cabi {
            let plan = cabi::plan(sig, sig.conv.target());
            for (k, a) in plan.args.iter().enumerate() {
                match (a, &sig.args[k]) {
                    (ArgPlan::Parts(_), CArg::Agg(ag)) => {
                        off += ((ag.size as i64 + 7) & !7) + 8;
                        cbuf_fp.push(off);
                    }
                    _ => cbuf_fp.push(-1),
                }
            }
            if let (RetPlan::Parts(_), Some(ag)) = (&plan.ret, &sig.ret) {
                off += ((ag.size as i64 + 7) & !7) + 8;
                cret_fp = off;
            }
            self.cplan = Some(plan);
        }
        // outgoing stack-argument area at the bottom of the frame ([sp, sp + out)) and
        // staging cells for C calls (aggregate pieces, the result address)
        let mut out = 0i64;
        let mut cells = 0i64;
        for b in &self.f.blocks {
            for i in b.insts {
                if let Some(CallRef { callee: c, args: a, .. }) = self.f.ops.as_call(i) {
                    match c {
                        Callee::CHost(_, sig) | Callee::CIndirect(_, sig) | Callee::CFn(_, sig) => {
                            let sig = self.f.ops.csig(sig);
                            let plan = cabi::plan(sig, sig.conv.target());
                            out = out.max(plan.stack_bytes as i64);
                            let mut n = 0i64;
                            for ap in &plan.args {
                                if let ArgPlan::Parts(ps) = ap {
                                    n += ps.len() as i64;
                                }
                            }
                            if let RetPlan::Parts(ps) = &plan.ret {
                                n = n.max(ps.len() as i64);
                            }
                            cells = cells.max(1 + n);
                        }
                        Callee::Asm(_) => {}
                        _ => {
                            let (ni, nf) = count_classes(self.f, a);
                            let over = ni.saturating_sub(INT_ARGS) + nf.saturating_sub(FLT_ARGS);
                            out = out.max(8 * over as i64);
                        }
                    }
                }
            }
        }
        off += 8 * cells;
        let stage_fp = off;
        let dom_fp = if !self.dom_read.is_empty() && self.dom_reg.is_none() {
            off += 8;
            off
        } else {
            -1
        };
        let frame = (off + out + 15) / 16 * 16;
        self.frame = frame;
        if dom_fp >= 0 {
            self.dom_slot = frame - dom_fp;
        }
        self.slot_cell.clear();
        self.slot_cell.extend(cell_fp.iter().map(|&c| if c < 0 { -1 } else { frame - c }));
        self.slot_cell.resize(slot_fp.len(), -1);
        for x in slot_fp {
            self.slot_off.push(frame - x);
        }
        self.realign = over_fp.iter().map(|&(start, align, cell)| (frame - start, align, frame - cell)).collect();
        for x in cbuf_fp {
            self.cbuf.push(if x < 0 { -1 } else { frame - x });
        }
        self.cret_buf = frame - cret_fp;
        self.stage = frame - stage_fp;

        self.tail = if self.f.naked() { Vec::new() } else { crate::tail::sibling_calls(options, self.f, &reach, crate::tail::Arch::Arm64) };
        self.thru_blocks(options, &reach);
        // (a long function has its frame from the start: only a cold stub's frame record keeps lr
        // across `tls_slow`, and its cbz must reach)
        let late = self.late_frame(options, &reach);
        let is_late = late.is_some();
        self.late = late.unwrap_or_default();
        self.frameless = is_late && self.late.state.iter().all(|s| s & late::FRAMED == 0);
        if self.frameless {
            // (used_callee_* stays: an emission in long mode, from this allocation, saves them)
            self.saved = 0;
            self.frame = 0;
        }
        self.cold_tls = !self.long && (is_late || self.f.blocks.iter().map(|b| b.insts.len()).sum::<usize>() < 2000);

        // prologue (a naked fn is its asm block only; a late frame is made on the way into the
        // blocks that need it)
        if !self.f.naked() {
            if is_late {
                self.set_framed(false);
            } else {
                self.make_frame();
            }
            if self.dom_read.first() == Some(&true) {
                self.dom_base();
            }
            if self.cplan.is_some() {
                self.c_prologue();
            } else {
                self.params_prologue();
            }
        }

        let nb = self.f.blocks.len();
        self.block_pos.clear();
        self.block_pos.resize(nb, 0);
        self.bare_pos.clear();
        self.next_block.clear();
        self.next_block.resize(nb, u32::MAX);
        self.counted = self.f.blocks.iter().any(|b| b.count() >= 0.0);
        let (mut order, enter_stubs) = if is_late {
            self.bare_pos.resize(nb, 0);
            self.late_order()
        } else {
            ((0..nb as u32).filter(|b| reach[*b as usize]).map(|b| (b, late::FRAMED)).collect(), Vec::new())
        };
        let pairs = if !self.f.baseline() && !crate::stats::opt_off(options, "-ccmp") {
            self.compare_pairs(&mut order)
        } else { Vec::new() };
        let mut pairs = pairs.into_iter().peekable();
        for (k, &(bi, form)) in order.iter().enumerate() {
            let bi = bi as usize;
            // the block this one falls through into: the next one, where its code starts for a
            // branch from this one's state
            self.next_block[bi] = match order.get(k + 1) {
                Some(&(t, f)) if (form == late::BARE) != (f == late::FRAMED) => t,
                _ => u32::MAX,
            };
            if form == late::BARE {
                self.set_framed(false);
                self.bare_pos[bi] = self.a.pos();
            } else if form & late::ENTERED != 0 {
                self.set_framed(false);
                self.bare_pos[bi] = self.a.pos();
                self.enter_late();
            } else {
                self.set_framed(true);
            }
            self.block_pos[bi] = self.a.pos();
            // a region's register home on the way out of the region (Alloc::exit_stores)
            self.exit_stores(self.al.block_start[bi]);
            if bi != 0 && self.dom_read.get(bi) == Some(&true) {
                self.dom_base();
            }
            let b = self.f.blocks.at(bi);
            self.used_features |= b.term.ir_features(&self.f.ops);
            let n = b.insts.len();
            self.bypass_here = self.bypass && (b.count() > 0.0 || self.f.blocks.count(0) <= 0.0);
            // the compare the branch reads (fused into cmp + b.cond): the instructions before it
            // (-fuse: a compare made for the branch is a bool the branch tests)
            let (mut bcmp, mut ne) = match regalloc::branch_compare(&self.f.ops, b, &self.al.uses) {
                (Some(c), ne) if ne == n || isel_flags(options) & A64_FUSE != 0 => (Some(c), ne),
                _ => (None, n),
            };
            // `t = x & K` and a branch on `t ==/!= 0` (t used once, K a bitmask immediate): tst x, #K
            self.test_fuse = None;
            let mut test_pair = false;
            if let (Some(Cmp::K(Cond::Eq | Cond::Ne, _, t2, 0)), true) = (bcmp, ne >= 1) {
                if let Inst::IBinI(IOp::And, it, t, x, k) = &b.insts[ne - 1] {
                    if *t == t2 && *x != *t && self.al.uses[t.0 as usize] == 1 && (it.bits == 64 || (0..1i64 << 32).contains(k)) && bitmask_imm(*k as u64).is_some() && arm64_defers(&self.f.ops, b, ne - 1, &self.al.uses) {
                        self.test_fuse = Some((*x, *k));
                        test_pair = true;
                    }
                }
            }
            // `c = x & K` branched on directly (c used once): tst x, #K / tbnz (switch bit tests:
            // `lsr; and #1; cbnz` was three instructions)
            if let Term::Branch(c, _, _) = &b.term {
                if bcmp.is_none() && n > 0 && self.al.uses[c.0 as usize] == 1 && isel_flags(options) & A64_FUSE != 0 {
                    if let Inst::IBinI(IOp::And, it, t, x, k) = &b.insts[n - 1] {
                        if t == c && *x != *t && (it.bits == 64 || (0..1i64 << 32).contains(k)) && bitmask_imm(*k as u64).is_some() {
                            self.test_fuse = Some((*x, *k));
                            ne = n - 1;
                        }
                    }
                }
            }
            // a checked add / sub that ends the block, its overflow the branch's: adds / subs, no
            // cmn / cmp after it
            self.ovf_op = None;
            self.ovf_flags = None;
            self.a.flags = None;
            if let (Some(cmp @ Cmp::O(op @ (IOp::Add | IOp::Sub), t, x, y)), true) = (bcmp, ne >= 1 && ne == n) {
                // (an op that writes one of its operands leaves the branch another value to read)
                if let Inst::IBin(op2, t2, d, a2, b2) = &b.insts[ne - 1] {
                    if *d != x && *d != y && (*op2, *t2) == (op, t) && ((*a2, *b2) == (x, y) || (op == IOp::Add && (*a2, *b2) == (y, x))) && !crate::stats::opt_off(options, "-ovfonce") {
                        self.ovf_op = Some(cmp);
                    }
                }
            }
            let mut skip_next = false;
            // instructions before this were stored by one zero run (zero_run)
            let mut skip_to = 0usize;
            let mut deferred: Option<usize> = None;
            // a block start can be a jump target: no spill store before it carries over
            self.last_spill = None;
            self.carry_flags = None;
            // nor flags: the previous block's terminator (a fused cmp + b.cond) or another
            // predecessor set them, not the compare a select chain was started for
            self.sel_chain = None;
            self.post_skip.clear();
            // window lookups of this block never see the previous block's last position
            self.cur_pos = self.al.block_start[bi];
            for (ii, inst) in b.insts.iter().enumerate() {
                self.used_features |= inst.ir_features(&self.f.ops);
                self.pc_map.push(((self.a.pos() * 4) as u32, b.pos().at(ii)));
                if self.rir_map_on {
                    self.rir_map.push(((self.a.pos() * 4) as u32, bi as u32, ii as u32));
                }
                self.cur_pos = self.al.inst_pos(bi, ii);
                {
                    for k in self.win_start.span(self.cur_pos) {
                        let (v, r) = *self.win_start.item(k);
                        match (self.cls(VReg(v)), self.al.loc[v as usize]) {
                            (Cls::I, Loc::Stack(o)) => {
                                let off = self.spill_sp(o);
                                self.a.ldst(LDRX, 8, r, SP, off);
                            }
                            (Cls::I, _) => self.remat_into(r, VReg(v)),
                            (Cls::V128, Loc::Stack(o)) => {
                                let off = self.spill_sp(o);
                                self.vldst(true, r, SP, off);
                            }
                            (_, Loc::Stack(o)) => {
                                let off = self.spill_sp(o);
                                self.a.ldst(LDRD, 8, r, SP, off);
                            }
                            (_, _) => match self.al.remat[v as usize] {
                                Remat::VConst(bits) => self.vconst_into(r, bits),
                                Remat::FConst(bits, f64_) => self.fconst_into(r, bits, f64_),
                                m => unreachable!("float window of {:?}", m),
                            },
                        }
                    }
                }
                // only selects (and what leaves the flags alone) continue a chain; checked before
                // any instruction is skipped or fused into the terminator (a fused compare
                // rewrites the flags)
                if !matches!(inst, Inst::Sel(..) | Inst::SelCmp(..)) && !keeps_flags(inst) {
                    self.sel_chain = None;
                }
                // a select reads the flags before it writes (Gen::sel_written)
                if !matches!(inst, Inst::Sel(..) | Inst::SelCmp(..)) {
                    regalloc::for_defs(&self.f.ops, inst, |d| self.sel_written(d));
                }
                if ii == ne || test_pair && ii + 1 == ne {
                    break;
                }
                if skip_next {
                    skip_next = false;
                    continue;
                }
                // an add a post-indexed ldp / stp q did (its window loads above still happen)
                if let Some(at) = self.post_skip.iter().position(|&k| k == ii) {
                    self.post_skip.swap_remove(at);
                    continue;
                }
                if ii < skip_to {
                    continue;
                }
                // the second instruction of a deferred pair: both are emitted here, at its position
                // (after its window loads): its result's def window starts after it, its store_skip
                // is keyed by it, and the register allocator keeps the first one's operands
                // readable at the next instruction (deferred reads)
                if let Some(k) = deferred.take() {
                    let first = &b.insts[k];
                    let done = self.shifted_operand(options, first, inst, true).is_some()
                        || self.bit_not_op(options, first, inst, true).is_some()
                        || self.narrow_bswap(options, first, inst, true).is_some()
                        || self.round_convert(options, first, inst, true).is_some()
                        || self.mul_add(options, first, inst, true).is_some()
                        || self.carry_or_lane(options, first, inst, true).is_some();
                    debug_assert!(done, "a deferred pair no longer matches");
                    continue;
                }
                // three or more zero stores off one base in a row: the widest zr stores over their bytes
                let limit = if test_pair { ne - 1 } else { ne };
                if ii + 2 < limit && isel_flags(options) & A64_FUSE != 0 {
                    let k = self.zero_run(bi, ii, limit);
                    if k > 0 {
                        skip_to = ii + k;
                        continue;
                    }
                }
                if ii + 1 < ne {
                    // a shift by a constant feeding only the next add/sub/and/or/xor: the shifted
                    // register operand form (`eor d, a, b, lsl #13`); a bitwise NOT feeding only
                    // the next and/or/xor (`bic`/`orn`/`eon`); a 64-bit byte swap whose only use
                    // shifts the low half back down (`rev w; rev16 w`). Emitted with the next instruction.
                    if ii + 1 < limit && arm64_defers(&self.f.ops, b, ii, &self.al.uses)
                        && (self.shifted_operand(options, inst, &b.insts[ii + 1], false).is_some()
                            || self.bit_not_op(options, inst, &b.insts[ii + 1], false).is_some()
                            || self.narrow_bswap(options, inst, &b.insts[ii + 1], false).is_some()
                            || self.round_convert(options, inst, &b.insts[ii + 1], false).is_some()
                            || self.mul_add(options, inst, &b.insts[ii + 1], false).is_some()
                            || self.carry_or_lane(options, inst, &b.insts[ii + 1], false).is_some())
                    {
                        deferred = Some(ii);
                        continue;
                    }
                    // two accesses of adjacent words off one base: ldp / stp
                    if let Some(()) = self.pair_access(options, bi, ii, limit) {
                        skip_next = true;
                        continue;
                    }
                }
                // an add whose carry the next two instructions read: `adds`, its flags for the
                // `adc` (carry_or_lane). RELAX_OPT=-adc: off
                if ii + 2 < ne && !crate::stats::opt_off(options, "-adc") {
                    if let (Some((c, ..)), Inst::IBin(IOp::Add, _, d, x, y)) = (regalloc::carry_chain(b.insts, ii), inst) {
                        if self.al.uses[c.0 as usize] == 1 {
                            let rx = self.use_i(*x, S0);
                            let ry = self.use_i(*y, S1);
                            let rd = self.def_i(*d, S0);
                            // adds rd, rx, ry
                            self.a.rrr(0xAB00_0000, rd, rx, ry);
                            self.a.mark_flags();
                            self.carry_flags = Some(c);
                            // (the add rewrote the flags a select chain may have been made on)
                            self.sel_chain = None;
                            self.fin_i(*d, rd);
                            continue;
                        }
                    }
                }
                // a float multiply only read by the negation right after it: fnmul (one
                // instruction; -(a*b) bit for bit, NaNs included)
                if ii + 1 < ne {
                    if let (Inst::FBin(FOp::Mul, w1, t, a, bb), Inst::FUnary(FUn::Neg, w2, _, t2)) = (inst, &b.insts[ii + 1]) {
                        if w1 == w2 && t == t2 && t != a && t != bb && self.al.uses[t.0 as usize] == 1 {
                            self.fnmul_ins = Some((*a, *bb));
                            continue;
                        }
                    }
                }
                // a zero vector only read by the lane-0 insert right after it (SROA'd vector cells,
                // `_mm_setr_ps` gathers): no movi; the insert is `fmov s` (zeroes lanes 1-3)
                if ii + 1 < ne && self.zero_then_insert(inst, &b.insts[ii + 1]) {
                    if let Inst::VConst(z, _) | Inst::VX(_, z, _, _) = inst {
                        self.zero_ins = Some(*z);
                    }
                    continue;
                }
                // a compare feeding the selects after it: they read its flags (nothing between them
                // sets flags: other selects of it, keeps_flags instructions); when they are all its
                // uses, the bool is never materialised (`cmp; cset; cmp #0; csel` was `cmp; csel`:
                // Paeth's lo / hi / thresh selects, a min and max of one compare)
                if let Some((d, cmp)) = Cmp::of(inst) {
                    // The bool escapes the block, but CSET leaves the branch's
                    // comparison intact. Keep the actual condition (CMN and
                    // adjusted immediates can change it).
                    if ii + 1 == n && bcmp == Some(cmp) && !cmp.reads(d)
                        && matches!(cmp, Cmp::R(..) | Cmp::K(..)) && !crate::stats::opt_off(options, "-cmpreuse") {
                        let cc = self.cmp_flags(cmp);
                        let rd = self.def_i(d, S0);
                        self.a.cset(rd, cc);
                        self.fin_i(d, rd);
                        self.sel_chain = Some((Some(d), Some(cmp), cc));
                        continue;
                    }
                    let d = &d;
                    let (mut k, mut span) = (0, 0);
                    while ii + 1 + span < ne {
                        let next = &b.insts[ii + 1 + span];
                        match next {
                            Inst::Sel(sd, c, x, y) if c == d && x != d && y != d && sd != d => k += 1,
                            _ if keeps_flags(next) => {
                                let (mut reads, mut sets) = (false, false);
                                regalloc::for_uses(&self.f.ops, next, |u| reads |= u == *d);
                                regalloc::for_defs(&self.f.ops, next, |v| sets |= v == *d);
                                if reads || sets {
                                    break;
                                }
                            }
                            _ => break,
                        }
                        span += 1;
                    }
                    if k > 0 {
                        let held = (!cmp.reads(*d)).then_some(cmp);
                        if self.al.uses[d.0 as usize] as usize == k {
                            let cond = self.cmp_flags(cmp);
                            self.sel_chain = Some((Some(*d), held, cond));
                            continue;
                        }
                        if matches!(cmp, Cmp::R(..) | Cmp::K(..)) {
                            let cc = self.cmp_flags(cmp);
                            let rd = self.def_i(*d, S0);
                            self.a.cset(rd, cc);
                            self.fin_i(*d, rd);
                            self.sel_chain = Some((Some(*d), held, cc));
                            continue;
                        }
                    }
                }
                if self.tail.get(bi) == Some(&Some(ii)) {
                    if let Some(CallRef { callee: c, args, .. }) = self.f.ops.as_call(inst) {
                        self.tail_call(c, args);
                    }
                    break;
                }
                // Equality on a high field is unchanged by sign-extending both sides.
                // A constant near its upper limit then fits CMN. Change the comparison
                // only here, when the shift itself survived any preceding fusion.
                if let (&Inst::IBinI(IOp::Shr, U64, t, x, sh), Some(Cmp::K(c @ (Cond::Eq | Cond::Ne), signed, v, k))) = (inst, bcmp) {
                    if ii + 1 == n && t == v && t != x && self.al.uses[t.0 as usize] == 1
                        && (1..64).contains(&sh) && k > 4095 && isel_flags(options) & A64_FUSE != 0 {
                        let size = 1u64 << (64 - sh);
                        if let Some(delta) = size.checked_sub(k as u64).filter(|d| (1..=4095).contains(d)) {
                            self.ibin_imm(IOp::Shr, I64, t, x, sh);
                            bcmp = Some(Cmp::K(c, signed, t, -(delta as i64)));
                            continue;
                        }
                    }
                }
                self.ovf_form = self.ovf_op.is_some() && ii + 1 == ne;
                self.inst(options, inst);
                self.ovf_form = false;
            }
            // a sibling call ended the block: its Ret is the callee's
            if self.tail.get(bi).is_some_and(|t| t.is_some()) {
                continue;
            }
            // region windows entered from here: loaded before the terminator (regalloc edge loads);
            // the region's register home before it (exit stores)
            if matches!(b.term, Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..)) {
                let tp = self.al.block_end[bi] - 1;
                self.exit_stores(tp);
                self.entry_saves(tp);
                {
                    for k in self.win_start.span(tp) {
                        let (v, r) = *self.win_start.item(k);
                        if let Loc::Stack(o) = self.al.loc[v as usize] {
                            let off = self.spill_sp(o);
                            self.a.ldst(LDRX, 8, r, SP, off);
                        }
                    }
                }
            }
            self.pc_map.push(((self.a.pos() * 4) as u32, b.term_pos()));
            if self.rir_map_on {
                self.rir_map.push(((self.a.pos() * 4) as u32, bi as u32, u32::MAX));
            }
            // an empty block's terminator reads where regalloc puts terminator uses (block_end - 1),
            // where a region's window entered live starts: read at the block's start, a value the
            // region holds in a register came from its slot, stale where the region skips its
            // stores
            if b.insts.is_empty() {
                self.cur_pos = self.al.block_end[bi] - 1;
            }
            if let Some((_, pair)) = pairs.next_if(|(head, _)| *head == bi) {
                let r = self.use_i(pair.x, S0);
                self.cmp_imm(r, pair.first);
                // ccmp xn, #second, #4, ne: keep Z set if the first test matched.
                self.a.e(0xFA40_1804 | (pair.second as u32) << 16 | (r as u32) << 5);
                self.branch_pair(CondBr::B(EQ), CondBr::B(NE), pair.hit, pair.miss, bi);
            } else {
                self.term(options, &b.term, bi, bcmp);
            }
        }
        self.bypass_here = false;
        for b in enter_stubs {
            self.set_framed(false);
            self.bare_pos[b as usize] = self.a.pos();
            self.enter_late();
            let p = self.a.b();
            self.fixups.push((p, b));
        }
        // (the landing stubs reload with the frame)
        self.set_framed(true);
        if crate::rir::unwind_stats_on() {
            // bytes of blocks only reachable through unwind edges (cleanup pads)
            let nb = self.f.blocks.len();
            let mut normal = vec![false; nb];
            let mut st = vec![0u32];
            while let Some(b) = st.pop() {
                if normal[b as usize] {
                    continue;
                }
                normal[b as usize] = true;
                match self.f.blocks[b as usize].term {
                    Term::Invoke(n, _) => st.push(n),
                    ref t => st.extend(t.succs(&self.f.ops)),
                }
            }
            let end_pos = self.a.pos();
            let mut order: Vec<(usize, usize)> = (0..nb).filter(|b| reach[*b]).map(|b| (self.block_pos[b], b)).collect();
            order.sort();
            let mut pad = 0usize;
            for k in 0..order.len() {
                let next = if k + 1 < order.len() { order[k + 1].0 } else { end_pos };
                if !normal[order[k].1] {
                    pad += (next - order[k].0) * 4;
                }
            }
            crate::rir::UNWIND_STATS[0].fetch_add(pad as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let stub0 = self.a.pos();
        // landing stubs of invoked calls: the unwinder resumes here with fp, sp and the
        // callee-saved registers of this frame restored; reload the caller-saved values the
        // call's normal path reloads, then the cleanup pad
        let mut unwind_tab: Vec<(u32, u32)> = Vec::new();
        // drained in place: the emptied buffer stays the thread's (GenScratch)
        let mut pads = std::mem::take(&mut self.pads);
        for (ret, saves, pad) in pads.drain(..) {
            // only the values the pad reads come back (live into the pad block); none: the
            // unwinder lands on the pad itself
            let at = self.al.block_start[pad as usize];
            let read = |al: &Alloc, (v, _): (VReg, i32)| al.start[v.0 as usize] <= at && al.end[v.0 as usize] >= at;
            if !saves.clone().any(|k| read(&self.al, *self.al.saves.item(k))) {
                unwind_tab.push(((ret * 4) as u32, (self.block_pos[pad as usize] * 4) as u32));
                continue;
            }
            let stub = self.a.pos();
            self.save_cells(saves, |al, k| Some(*al.saves.item(k)).filter(|s| read(al, *s)), false);
            let p = self.a.b();
            self.fixups.push((p, pad));
            unwind_tab.push(((ret * 4) as u32, (stub * 4) as u32));
        }
        self.pads = pads;
        if crate::rir::unwind_stats_on() {
            crate::rir::UNWIND_STATS[1].fetch_add(((self.a.pos() - stub0) * 4) as u64, std::sync::atomic::Ordering::Relaxed);
            crate::rir::UNWIND_STATS[3].fetch_add(unwind_tab.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        // drained in place: the emptied buffer stays the thread's (EmitScratch)
        let mut kept = std::mem::take(&mut self.fixups);
        for (at, t) in kept.drain(..) {
            let target = self.placed(t);
            self.a.patch(at, target);
        }
        if self.fixups.capacity() == 0 {
            self.fixups = kept;
        }
        for (at, start, t) in std::mem::take(&mut self.jt_fix) {
            let rel = (self.placed(t) as i64 - start as i64) * 4;
            self.a.w[at] = rel as i32 as u32;
        }
        self.tls_cold_stubs();
        // asm! branches to symbols: one veneer per distinct symbol (ldr x16, =sym; br x16)
        let mut veneers = FxHashMap::default();
        for (at, s) in std::mem::take(&mut self.asm_veneers) {
            let v = *veneers.entry(s).or_insert_with(|| {
                let v = self.a.pos();
                self.ldr_reloc(IP0, Reloc::Sym(s));
                self.a.br(IP0);
                v
            });
            let rel = v as i64 - at as i64;
            if !(-(1i64 << 25)..(1i64 << 25)).contains(&rel) {
                BRANCH_RANGE.with(|c| c.set(true));
            }
            self.a.w[at] = (self.a.w[at] & 0xFC00_0000) | (rel as u32 & 0x03FF_FFFF);
        }
        self.text_words = self.a.pos();
        // float literal pool (8-byte aligned entries, deduplicated)
        if !self.fpool.is_empty() {
            if self.a.pos() % 2 != 0 {
                self.a.udf();
            }
            let mut placed = FxHashMap::default();
            // drained in place: the emptied buffer stays the thread's (EmitScratch)
            let mut kept = std::mem::take(&mut self.fpool);
            for (at, bits) in kept.drain(..) {
                let addr = *placed.entry(bits).or_insert_with(|| {
                    let addr = self.a.pos();
                    self.a.e(bits as u32);
                    self.a.e((bits >> 32) as u32);
                    addr
                });
                self.a.patch(at, addr);
            }
            if self.fpool.capacity() == 0 {
                self.fpool = kept;
            }
        }
        // address pool (8-byte words, one per distinct relocated value; Compiled::relocs)
        if !self.apool.is_empty() {
            if self.a.pos() % 2 != 0 {
                self.a.udf();
            }
            let mut placed = FxHashMap::default();
            // drained in place: the emptied buffer stays the thread's (EmitScratch)
            let mut kept = std::mem::take(&mut self.apool);
            for (at, r) in kept.drain(..) {
                let addr = *placed.entry(r).or_insert_with(|| {
                    let a2 = self.a.pos();
                    self.a.e(0);
                    self.a.e(0);
                    self.relocs.push(RelocAt { at: (a2 * 4) as u32, kind: RelocKind::Pool64, target: r });
                    a2
                });
                if self.long {
                    let delta = ((addr - at) * 4) as u32;
                    if delta >= 1 << 24 {
                        BRANCH_RANGE.with(|c| c.set(true));
                    }
                    self.a.w[at + 1] |= ((delta >> 12) & 0xFFF) << 10;
                    self.a.w[at + 2] |= (delta & 0xFFF) << 10;
                } else {
                    self.a.patch(at, addr);
                }
            }
            if self.apool.capacity() == 0 {
                self.apool = kept;
            }
        }
        // vector literal pool (16-byte aligned, deduplicated)
        if !self.vpool.is_empty() {
            while self.a.pos() % 4 != 0 {
                self.a.udf();
            }
            let mut placed = FxHashMap::default();
            // drained in place: the emptied buffer stays the thread's (EmitScratch)
            let mut kept = std::mem::take(&mut self.vpool);
            for (at, bits) in kept.drain(..) {
                let addr = *placed.entry(bits).or_insert_with(|| {
                    let a2 = self.a.pos();
                    for _ in 0..4 {
                        self.a.e(bits);
                    }
                    a2
                });
                self.a.patch(at, addr);
            }
            if self.vpool.capacity() == 0 {
                self.vpool = kept;
            }
        }
        // unwind info for the runtime's frame walk (crate::unwind_info)
        // (a frameless body saves none of the registers its allocation counted)
        let mut saved: Vec<u32> = Vec::new();
        if !self.frameless {
            saved.extend(self.al.used_callee_int.iter().map(|r| *r as u32));
            saved.extend(self.al.used_callee_flt.iter().map(|x| 0x100 | *x as u32));
        }
        let words = crate::rir::unwind_info_words(&saved, &unwind_tab, &[], self.frame as u32);
        if crate::rir::unwind_stats_on() {
            crate::rir::UNWIND_STATS[2].fetch_add((words.len() * 4) as u64, std::sync::atomic::Ordering::Relaxed);
        }
        for w in words {
            self.a.e(w);
        }
    }

    /// Relax ABI params: incoming registers -> allocated locations; overflow params
    /// from the caller's outgoing area, [fp + 16 + 8k].
    fn params_prologue(&mut self) {
        let mut mv = Vec::new();
        let mut ni = 0usize;
        let mut nf = 0usize;
        let mut stack_params: Vec<(VReg, i64)> = Vec::new();
        for p in &self.f.params {
            let src = match self.cls(p.vreg) {
                Cls::I if ni < INT_ARGS => {
                    ni += 1;
                    MLoc::R(ni as u8 - 1)
                }
                Cls::F32 | Cls::F64 if nf < FLT_ARGS => {
                    nf += 1;
                    MLoc::F(nf as u8 - 1)
                }
                _ => {
                    stack_params.push((p.vreg, 16 + 8 * stack_params.len() as i64));
                    continue;
                }
            };
            if self.al.loc[p.vreg.0 as usize] != Loc::None {
                mv.push((self.mloc(p.vreg), src));
            }
        }
        self.moves(&mv);
        for (p, off) in stack_params {
            let m = if self.cls(p) == Cls::I { Mem::Int(8, false) } else { Mem::F64 };
            self.load_param(p, m, off);
        }
    }

    /// Loads a stack-passed parameter ([fp + off], `m` sized) into its location.
    fn load_param(&mut self, p: VReg, m: Mem, off: i64) {
        let (op, size) = mem_op(m, true);
        match self.al.loc[p.0 as usize] {
            Loc::Reg(r) => self.a.ldst(op, size, r, FP, off),
            Loc::Flt(x) => self.a.ldst(op, size, x, FP, off),
            Loc::Stack(o) => {
                let so = self.spill_sp(o);
                if matches!(m, Mem::Int(..)) {
                    self.a.ldst(op, size, S1, FP, off);
                    self.a.ldst(STRX, 8, S1, SP, so);
                } else {
                    self.a.ldst(op, size, FS0, FP, off);
                    self.a.ldst(STRD, 8, FS0, SP, so);
                }
            }
            Loc::None => {}
        }
    }

    /// Sets a parameter's location to `base + off` (an address).
    fn def_addr_param(&mut self, p: VReg, base: u8, off: i64) {
        if self.al.loc[p.0 as usize] == Loc::None {
            return;
        }
        let rd = self.def_i(p, S0);
        self.a.add_any(rd, base, off);
        self.fin_i(p, rd);
    }

    /// Prologue of an `extern "C"` body: aggregate params are rebuilt in frame buffers
    /// (their address is the param), the rest arrive like Relax params but with C's
    /// placement (Apple stack packing, x8 result address); narrow ints are re-extended.
    fn c_prologue(&mut self) {
        let plan = self.cplan.clone().unwrap();
        let sig = self.f.aux().cabi.clone().unwrap();
        let params = self.f.params.clone();
        let has_ret = sig.ret.is_some();
        let pargs = if has_ret { &params[1..] } else { &params[..] };
        // 1. aggregate pieces out of the argument registers (before any move clobbers them)
        for (k, ap) in plan.args.iter().enumerate() {
            if let ArgPlan::Parts(parts) = ap {
                let buf = self.cbuf[k];
                for pt in parts {
                    let o = buf + pt.off as i64;
                    match pt.loc {
                        PLoc::Int(r) => {
                            if pt.size == 4 {
                                self.a.ldst(STRW, 4, r, SP, o);
                            } else {
                                self.a.ldst(STRX, 8, r, SP, o);
                            }
                        }
                        PLoc::Flt(x) => {
                            if pt.size == 4 {
                                self.a.ldst(STRS, 4, x, SP, o);
                            } else {
                                self.a.ldst(STRD, 8, x, SP, o);
                            }
                        }
                        PLoc::Stack(_) => {}
                    }
                }
            }
        }
        // 2. register params (scalars, by-reference aggregates, the x8 result address)
        let mut mv = Vec::new();
        if let (RetPlan::Indirect, true) = (&plan.ret, has_ret) {
            if self.al.loc[params[0].vreg.0 as usize] != Loc::None {
                mv.push((self.mloc(params[0].vreg), MLoc::R(X8)));
            }
        }
        for (k, ap) in plan.args.iter().enumerate() {
            let p = pargs[k];
            if self.al.loc[p.vreg.0 as usize] == Loc::None {
                continue;
            }
            match ap {
                ArgPlan::Scalar(PLoc::Int(r), _) | ArgPlan::ByRef(PLoc::Int(r)) => mv.push((self.mloc(p.vreg), MLoc::R(*r))),
                ArgPlan::Scalar(PLoc::Flt(x), _) => mv.push((self.mloc(p.vreg), MLoc::F(*x))),
                _ => {}
            }
        }
        self.moves(&mv);
        // 3. stack params, aggregate addresses, re-extension of narrow C integers
        for (k, ap) in plan.args.iter().enumerate() {
            let p = pargs[k];
            let m = match &sig.args[k] {
                CArg::Scalar(m) => *m,
                CArg::Agg(_) => Mem::Int(8, false),
            };
            match ap {
                ArgPlan::Scalar(PLoc::Stack(o), _) => self.load_param(p.vreg, m, 16 + *o as i64),
                ArgPlan::ByRef(PLoc::Stack(o)) => self.load_param(p.vreg, Mem::Int(8, false), 16 + *o as i64),
                ArgPlan::Parts(_) => {
                    let b = self.cbuf[k];
                    self.def_addr_param(p.vreg, SP, b);
                }
                ArgPlan::Stack(o, _) => self.def_addr_param(p.vreg, FP, 16 + *o as i64),
                ArgPlan::Scalar(PLoc::Int(_), _) => {
                    if let Mem::Int(b, sg) = m {
                        if b < 8 && self.al.loc[p.vreg.0 as usize] != Loc::None {
                            let r = self.use_i(p.vreg, S0);
                            self.a.extend(r, r, b * 8, sg);
                            self.fin_i(p.vreg, r);
                        }
                    }
                }
                _ => {}
            }
        }
        if let (RetPlan::Parts(_), true) = (&plan.ret, has_ret) {
            let b = self.cret_buf;
            self.def_addr_param(params[0].vreg, SP, b);
        }
    }

    /// Ret of an `extern "C"` body with an aggregate result held in registers.
    fn c_ret_parts(&mut self) {
        if let Some(RetPlan::Parts(parts)) = self.cplan.as_ref().map(|p| p.ret.clone()) {
            let buf = self.cret_buf;
            for pt in &parts {
                let o = buf + pt.off as i64;
                match pt.loc {
                    PLoc::Int(r) => self.a.ldst(LDRX, 8, r, SP, o),
                    PLoc::Flt(x) => {
                        if pt.size == 4 {
                            self.a.ldst(LDRS, 4, x, SP, o);
                        } else {
                            self.a.ldst(LDRD, 8, x, SP, o);
                        }
                    }
                    PLoc::Stack(_) => {}
                }
            }
        }
    }

    /// Touches every page of a big new frame from the top down, so a frame larger than
    /// the guard page faults on the guard instead of skipping past it.
    fn stack_probe(&mut self, frame: i64) {
        const PAGE: i64 = 4096;
        if frame <= PAGE {
            return;
        }
        // x17 = sp; loop: x17 -= PAGE; str xzr, [x17]; until x17 <= sp - frame
        self.a.mov_sp(IP1, SP);
        let mut o = PAGE;
        if frame <= 16 * PAGE {
            while o < frame {
                self.a.sub_imm_lsl12(IP1, IP1, (PAGE >> 12) as u32);
                self.a.ldst(STRX, 8, ZR, IP1, 0);
                o += PAGE;
            }
            return;
        }
        self.a.mov_imm(IP0, frame / PAGE);
        let top = self.a.pos();
        self.a.sub_imm_lsl12(IP1, IP1, (PAGE >> 12) as u32);
        self.a.ldst(STRX, 8, ZR, IP1, 0);
        self.a.sub_imm(IP0, IP0, 1);
        let p = self.a.cbnz(IP0);
        self.a.patch(p, top);
    }

    /// Copies `size` bytes [src + so] -> [dst + do_] through S1 (bases may be sp).
    fn copy_bytes(&mut self, dst: u8, do_: i64, src: u8, so: i64, size: u32) {
        let mut o = 0i64;
        let size = size as i64;
        while o < size {
            let (lop, sop, n) = if size - o >= 8 {
                (LDRX, STRX, 8)
            } else if size - o >= 4 {
                (LDRW, STRW, 4)
            } else if size - o >= 2 {
                (LDRH, STRH, 2)
            } else {
                (LDRB, STRB, 1)
            };
            self.a.ldst(lop, n as u32, S1, src, so + o);
            self.a.ldst(sop, n as u32, S1, dst, do_ + o);
            o += n;
        }
    }

    /// A call under the C ABI (foreign function, `extern "C"` pointer or body).
    fn c_call(&mut self, c: Callee, sig: &CSig, args: &[VReg], rets: &[VReg]) {
        let plan = cabi::plan(sig, sig.conv.target());
        self.call_saves(true);
        let has_ret = sig.ret.is_some();
        let cargs = if has_ret { &args[1..] } else { args };
        let st = self.stage;
        // the result address survives the call in staging cell 0
        if has_ret {
            let r = self.use_i(args[0], S0);
            self.a.ldst(STRX, 8, r, SP, st);
        }
        if let Callee::CIndirect(v, _) = c {
            let r = self.use_i(v, IP0);
            self.a.mov(IP0, r);
        }
        // stack arguments and aggregate pieces (staged in cells), then register moves
        let mut mv = Vec::new();
        let mut cell = 1i64;
        for (k, ap) in plan.args.iter().enumerate() {
            let v = cargs[k];
            match ap {
                ArgPlan::Scalar(PLoc::Int(r), _) | ArgPlan::ByRef(PLoc::Int(r)) => mv.push((MLoc::R(*r), self.mloc(v))),
                ArgPlan::Scalar(PLoc::Flt(x), _) => mv.push((MLoc::F(*x), self.mloc(v))),
                ArgPlan::Scalar(PLoc::Stack(o), size) => {
                    let o = *o as i64;
                    if self.cls(v) == Cls::I {
                        let r = self.use_i(v, S0);
                        let op = match size {
                            1 => STRB,
                            2 => STRH,
                            4 => STRW,
                            _ => STRX,
                        };
                        self.a.ldst(op, (*size).max(1), r, SP, o);
                    } else {
                        let x = self.use_f(v, FS0);
                        if *size == 4 && self.cls(v) == Cls::F32 {
                            self.a.ldst(STRS, 4, x, SP, o);
                        } else if self.cls(v) == Cls::F32 {
                            // variadic f32 would be promoted by C; store as f64
                            self.a.e(0x1E22_C000 | (x as u32) << 5 | FS1 as u32);
                            self.a.ldst(STRD, 8, FS1, SP, o);
                        } else {
                            self.a.ldst(STRD, 8, x, SP, o);
                        }
                    }
                }
                ArgPlan::ByRef(PLoc::Stack(o)) => {
                    let r = self.use_i(v, S0);
                    self.a.ldst(STRX, 8, r, SP, *o as i64);
                }
                ArgPlan::ByRef(PLoc::Flt(_)) => {}
                ArgPlan::Parts(parts) => {
                    let ra = self.use_i(v, S0);
                    for pt in parts {
                        let cell_off = st + 8 * cell;
                        self.copy_bytes(SP, cell_off, ra, pt.off as i64, pt.size);
                        match pt.loc {
                            PLoc::Int(r) => mv.push((MLoc::R(r), MLoc::M(cell_off as i32))),
                            PLoc::Flt(x) => mv.push((MLoc::F(x), MLoc::M(cell_off as i32))),
                            PLoc::Stack(_) => {}
                        }
                        cell += 1;
                    }
                }
                ArgPlan::Stack(o, size) => {
                    let ra = self.use_i(v, S0);
                    self.copy_bytes(SP, *o as i64, ra, 0, *size);
                }
            }
        }
        if let (RetPlan::Indirect, true) = (&plan.ret, has_ret) {
            mv.push((MLoc::R(X8), MLoc::M(st as i32)));
        }
        self.moves(&mv);
        match c {
            Callee::CFn(id, _) => self.bl_reloc(Reloc::Call(id)),
            Callee::CHost(sym, _) => self.call_far(Reloc::Sym(sym)),
            _ => self.a.blr(IP0),
        }
        // a C-unwind call is invoked like a Relax one: its landing stub is keyed by this address
        self.last_call_ret = self.a.pos();
        self.var_calls.push((self.cur_pos, (self.a.pos() * 4) as u32));
        // C leaves a narrow integer result's upper bits undefined
        if let Some(it) = sig.ret_narrow {
            self.a.extend(0, 0, it.bits, it.signed);
        }
        // scalar results
        let mut mv = Vec::new();
        let mut ri = 0u8;
        let mut rf = 0u8;
        for r in rets {
            if self.cls(*r) == Cls::I {
                if self.al.loc[r.0 as usize] != Loc::None {
                    mv.push((self.mloc(*r), MLoc::R(ri)));
                }
                ri += 1;
            } else {
                if self.al.loc[r.0 as usize] != Loc::None {
                    mv.push((self.mloc(*r), MLoc::F(rf)));
                }
                rf += 1;
            }
        }
        // Stage aggregate result registers before the scalar moves and caller-save restores.
        if let RetPlan::Parts(parts) = &plan.ret {
            for (j, pt) in parts.iter().enumerate() {
                let o = st + 8 * (1 + j as i64);
                match pt.loc {
                    PLoc::Int(r) => self.a.ldst(STRX, 8, r, SP, o),
                    PLoc::Flt(x) => self.a.ldst(STRD, 8, x, SP, o),
                    PLoc::Stack(_) => {}
                }
            }
        }
        self.moves(&mv);
        self.call_saves(false);
        if let RetPlan::Parts(parts) = &plan.ret {
            self.a.ldst(LDRX, 8, S0, SP, st);
            for (j, pt) in parts.iter().enumerate() {
                let o = st + 8 * (1 + j as i64);
                self.copy_bytes(S0, pt.off as i64, SP, o, pt.size);
            }
        }
    }

    // ---- atomics (LSE when the CPU has ARMv8.1 atomics, else exclusive-access loops: target_lse_atomics)

    fn atomic(&mut self, i: &Inst, options: &relax_session::Options) {
        fn size_bits(m: Mem) -> (u32, u8, bool) {
            match m {
                Mem::Int(1, s) => (0, 8, s),
                Mem::Int(2, s) => (1, 16, s),
                Mem::Int(4, s) => (2, 32, s),
                Mem::Int(_, s) => (3, 64, s),
                _ => (3, 64, false),
            }
        }
        fn acq(o: AtomOrd) -> bool {
            matches!(o, AtomOrd::Acquire | AtomOrd::AcqRel | AtomOrd::SeqCst)
        }
        fn rel(o: AtomOrd) -> bool {
            matches!(o, AtomOrd::Release | AtomOrd::AcqRel | AtomOrd::SeqCst)
        }
        match i {
            Inst::AtomicLoad(m, o, d, a) => {
                let (sz, bits, sg) = size_bits(*m);
                let ra = self.use_i(*a, S1);
                let rd = self.def_i(*d, S0);
                if acq(*o) {
                    // ldar{b,h,w,x}
                    self.a.e(0x08DF_FC00 | sz << 30 | (ra as u32) << 5 | rd as u32);
                    if sg && bits < 64 {
                        self.a.extend(rd, rd, bits, true);
                    }
                } else {
                    let (op, size) = mem_op(*m, true);
                    self.a.ldst(op, size, rd, ra, 0);
                }
                self.fin_i(*d, rd);
            }
            Inst::AtomicStore(m, o, a, v) => {
                let (sz, _, _) = size_bits(*m);
                let ra = self.use_i(*a, S1);
                let rv = self.use_i(*v, S0);
                if rel(*o) {
                    // stlr{b,h,w,x}
                    self.a.e(0x089F_FC00 | sz << 30 | (ra as u32) << 5 | rv as u32);
                } else {
                    let (op, size) = mem_op(*m, false);
                    self.a.ldst(op, size, rv, ra, 0);
                }
            }
            Inst::AtomicRmw(op, m, o, d, a, v) => {
                let (sz, bits, sg) = size_bits(*m);
                let ar = (acq(*o) as u32) << 23 | (rel(*o) as u32) << 22;
                let ra = self.use_i(*a, IP0);
                let rv = self.use_i(*v, S1);
                let rd0 = self.def_i(*d, S0);
                // the old value goes to a register no operand uses
                let rd = if rd0 == ra || rd0 == rv { S0 } else { rd0 };
                if !target_lse_atomics(options) {
                    // ARMv8.0 (no LSE): a load-acquire-exclusive / store-release-exclusive loop.
                    // x8 = the old value, ip1 = the new one, rd = the store status (a temp before it).
                    let top = self.a.pos();
                    // ldaxr{b,h,,} x8, [ra]
                    self.a.e(0x085F_FC00 | sz << 30 | (ra as u32) << 5 | X8 as u32);
                    match op {
                        RmwOp::Xchg => self.a.mov(IP1, rv),
                        RmwOp::Add => self.a.rrr(0x8B00_0000, IP1, X8, rv),
                        RmwOp::Sub => self.a.rrr(0xCB00_0000, IP1, X8, rv),
                        RmwOp::And => self.a.rrr(0x8A00_0000, IP1, X8, rv),
                        RmwOp::Or => self.a.rrr(0xAA00_0000, IP1, X8, rv),
                        RmwOp::Xor => self.a.rrr(0xCA00_0000, IP1, X8, rv),
                        RmwOp::Nand => {
                            self.a.rrr(0x8A00_0000, IP1, X8, rv);
                            self.a.rrr(0xAA20_0000, IP1, ZR, IP1);
                        }
                        RmwOp::Max | RmwOp::Min | RmwOp::UMax | RmwOp::UMin => {
                            let signed = matches!(op, RmwOp::Max | RmwOp::Min);
                            let keep_old = match op {
                                RmwOp::Max => GT,
                                RmwOp::Min => LT,
                                RmwOp::UMax => HI,
                                _ => LO,
                            };
                            if bits == 64 {
                                self.a.cmp(X8, rv);
                            } else if bits == 32 {
                                // cmp w8, w(rv)
                                self.a.e(0x6B00_001F | (rv as u32) << 16 | (X8 as u32) << 5);
                            } else {
                                // compare at the access width: the load zero-extended x8
                                let lhs = if signed {
                                    self.a.extend(IP1, X8, bits, true);
                                    IP1
                                } else {
                                    X8
                                };
                                self.a.extend(rd, rv, bits, signed);
                                self.a.cmp(lhs, rd);
                            }
                            self.a.csel(IP1, X8, rv, keep_old);
                        }
                    }
                    // stlxr{b,h,,} w(rd), ip1, [ra]
                    self.a.e(0x0800_FC00 | sz << 30 | (rd as u32) << 16 | (ra as u32) << 5 | IP1 as u32);
                    let retry = self.a.cbnz(rd);
                    self.a.patch(retry, top);
                    if sg && bits < 64 {
                        self.a.extend(rd0, X8, bits, true);
                    } else {
                        self.a.mov(rd0, X8);
                    }
                    self.fin_i(*d, rd0);
                    return;
                }
                self.isa.arm_lse = Some(true);
                // LDADD family: size 111000 A R 1 Rs o3 opc 00 Rn Rt
                let lse = |opc: u32, o3: u32, rs: u8| 0x3820_0000 | sz << 30 | ar | (rs as u32) << 16 | o3 << 15 | opc << 12 | (ra as u32) << 5;
                match op {
                    RmwOp::Xchg => self.a.e(lse(0, 1, rv) | rd as u32),
                    RmwOp::Add => self.a.e(lse(0, 0, rv) | rd as u32),
                    RmwOp::Sub => {
                        self.a.rrr(0xCB00_0000, IP1, ZR, rv);
                        self.a.e(lse(0, 0, IP1) | rd as u32);
                    }
                    RmwOp::And => {
                        // ldclr with the complement
                        self.a.rrr(0xAA20_0000, IP1, ZR, rv);
                        self.a.e(lse(1, 0, IP1) | rd as u32);
                    }
                    RmwOp::Xor => self.a.e(lse(2, 0, rv) | rd as u32),
                    RmwOp::Or => self.a.e(lse(3, 0, rv) | rd as u32),
                    RmwOp::Max => self.a.e(lse(4, 0, rv) | rd as u32),
                    RmwOp::Min => self.a.e(lse(5, 0, rv) | rd as u32),
                    RmwOp::UMax => self.a.e(lse(6, 0, rv) | rd as u32),
                    RmwOp::UMin => self.a.e(lse(7, 0, rv) | rd as u32),
                    RmwOp::Nand => {
                        // old = [a]; loop { new = !(old & v); cas(old -> new) }
                        let (lop, lsz) = mem_op(Mem::Int(1 << sz, false), true);
                        self.a.ldst(lop, lsz, X8, ra, 0);
                        let top = self.a.pos();
                        self.a.rrr(0x8A00_0000, IP1, X8, rv);
                        self.a.rrr(0xAA20_0000, IP1, ZR, IP1);
                        self.a.mov(rd, X8);
                        // casal x8(expected -> observed), ip1(new), [ra]
                        self.a.e(0x08A0_7C00 | sz << 30 | 1 << 22 | 1 << 15 | (X8 as u32) << 16 | (ra as u32) << 5 | IP1 as u32);
                        self.a.cmp(X8, rd);
                        let p = self.a.bcond(NE);
                        self.a.patch(p, top);
                    }
                }
                if sg && bits < 64 {
                    self.a.extend(rd0, rd, bits, true);
                } else {
                    self.a.mov(rd0, rd);
                }
                self.fin_i(*d, rd0);
            }
            Inst::AtomicCas(m, ok, fail, d, a, e, n) => {
                let (sz, bits, sg) = size_bits(*m);
                let ra = self.use_i(*a, IP0);
                let re = self.use_i(*e, S0);
                let rn = self.use_i(*n, S1);
                if !target_lse_atomics(options) {
                    // ARMv8.0: ldaxr / cmp / stlxr loop. x8 = the observed value; ip1 = the expected
                    // value at the access width, then the store status.
                    let top = self.a.pos();
                    self.a.e(0x085F_FC00 | sz << 30 | (ra as u32) << 5 | X8 as u32);
                    if bits < 64 {
                        self.a.extend(IP1, re, bits, false);
                        self.a.cmp(X8, IP1);
                    } else {
                        self.a.cmp(X8, re);
                    }
                    let miss = self.a.bcond(NE);
                    self.a.e(0x0800_FC00 | sz << 30 | (IP1 as u32) << 16 | (ra as u32) << 5 | rn as u32);
                    let retry = self.a.cbnz(IP1);
                    self.a.patch(retry, top);
                    let done = self.a.pos();
                    self.a.patch(miss, done);
                    let rd = self.def_i(*d, S0);
                    self.a.mov(rd, X8);
                    if sg && bits < 64 {
                        self.a.extend(rd, rd, bits, true);
                    }
                    self.fin_i(*d, rd);
                    return;
                }
                let a_bit = (acq(*ok) || acq(*fail)) as u32;
                let r_bit = rel(*ok) as u32;
                // cas: Rs = expected in, observed out
                self.isa.arm_lse = Some(true);
                self.a.mov(IP1, re);
                self.a.e(0x08A0_7C00 | sz << 30 | a_bit << 22 | r_bit << 15 | (IP1 as u32) << 16 | (ra as u32) << 5 | rn as u32);
                let rd = self.def_i(*d, S0);
                self.a.mov(rd, IP1);
                if sg && bits < 64 {
                    self.a.extend(rd, rd, bits, true);
                }
                self.fin_i(*d, rd);
            }
            Inst::Fence(o, single) => {
                if !*single && *o != AtomOrd::Relaxed {
                    if *o == AtomOrd::Acquire {
                        self.a.e(0xD503_39BF); // dmb ishld
                    } else {
                        self.a.e(0xD503_3BBF); // dmb ish
                    }
                }
            }
            _ => {}
        }
    }

    /// x16 = this thread's thread-local block. Fast path: the block pointer sits in a word of
    /// the thread's slot array (macOS: pthread TSD slot `key` at tpidrro_el0; Android: bionic
    /// TLS_SLOT_APP at tpidr_el0; native Linux AArch64: signed i32 byte offset above tpidr_el0,
    /// `TLS_BYTE_OFFSET`; under Relax on Android / Linux a word of the outermost runtime's block,
    /// `TLS_TWO_LOAD`); a null slot or word calls `tls_slow`, which keeps every register but
    /// x16/x17 (glue), so no saves here; lr is preserved by the frame record. With `cold_tls` the
    /// read falls straight through and the call is in a stub after the body.
    fn tls_block_ip0(&mut self) {
        let base = if self.tls_byte_offset { MRS_TPIDR_EL0 } else { MRS_SLOT_BASE };
        self.a.e(base | IP0 as u32);
        if MASK_SLOT_BASE && !self.tls_byte_offset {
            self.a.e(AND_SLOT_BASE);
        }
        let none = if TLS_TWO_LOAD && !self.tls_byte_offset {
            // (a 64-bit key: from the pool)
            self.ldr_reloc(IP1, Reloc::TlsKey);
            Some(tls_two_loads(&mut self.a))
        } else if self.tls_byte_offset {
            self.ldr_reloc(IP1, Reloc::TlsKey);
            // ldr x16, [x16, w17, sxtw]
            self.a.e(0xF860_C800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
            None
        } else {
            let at = (self.a.pos() * 4) as u32;
            self.a.e(LDRX | (IP0 as u32) << 5 | IP0 as u32);
            self.relocs.push(RelocAt { at, kind: RelocKind::A64LdrUImm12X, target: Reloc::TlsKey });
            None
        };
        if self.cold_tls {
            let p = self.a.cbz(IP0);
            let back = self.a.pos();
            self.tls_cold.push((p, none, back, self.framed));
            return;
        }
        let p = self.a.cbnz(IP0);
        if let Some(none) = none {
            let slow = self.a.pos();
            self.a.patch(none, slow);
        }
        self.tls_slow_call();
        let skip = self.a.pos();
        self.a.patch(p, skip);
    }

    fn tls_slow_call(&mut self) {
        if self.near {
            self.bl_reloc(Reloc::TlsSlow);
        } else {
            self.ldr_reloc(IP1, Reloc::TlsSlow);
            self.a.blr(IP1);
        }
    }

    /// The `tls_slow` calls of the inline TLS reads (tls_block_ip0, `cold_tls`), after the body: a
    /// thread runs one at most once. A stub of code without the frame makes a frame record around its
    /// call, which keeps lr (its return address) and the caller in a stack walk.
    fn tls_cold_stubs(&mut self) {
        for (p, none, back, framed) in std::mem::take(&mut self.tls_cold) {
            let at = self.a.pos();
            self.a.patch(p, at);
            if let Some(none) = none {
                self.a.patch(none, at);
            }
            if !framed {
                self.a.stp_pre(FP, LR, SP, -16);
                self.a.mov_sp(FP, SP);
            }
            self.tls_slow_call();
            if !framed {
                self.a.ldp_post(FP, LR, SP, 16);
            }
            let j = self.a.b();
            self.a.patch(j, back);
        }
    }

    /// Reserve an unused register for the domain base before laying out the frame. A leaf
    /// uses a caller-saved register. Repeated accesses can pay for a save across calls.
    fn pick_dom_reg(&mut self, reach: &[bool]) -> Option<u8> {
        if self.f.aux().cabi.is_some() {
            return None;
        }
        let ni = self.f.params.iter().filter(|p| self.cls(p.vreg) == Cls::I).count();
        let mut busy = (1u64 << ni.min(INT_ARGS)) - 1;
        let mut has_call = false;
        let mut domain_uses = 0;
        let mut domain_block = 0;
        for (bi, b) in self.f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            if matches!(b.term, Term::Invoke(..) | Term::Resume) {
                return None;
            }
            for i in b.insts {
                match i {
                    _ if let Some(CallRef { callee: Callee::Asm(b), .. }) = self.f.ops.as_call(i) && self.f.ops.asm(b).is_empty() && self.f.ops.asm(b).writes == 0 => busy |= self.f.ops.asm(b).regs & 0xffff_ffff,
                    _ if let Some(CallRef { callee: Callee::Asm(..), .. }) = self.f.ops.as_call(i) => return None,
                    any_call!() => has_call = true,
                    Inst::Addr(_, s) if SymClass::of(self.sym_class, s.id) == SymClass::Domain => {
                        domain_uses += 1;
                        domain_block = bi;
                    }
                    _ => {}
                }
            }
        }
        for l in &self.al.loc {
            if let Loc::Reg(r) = *l {
                busy |= 1 << r;
            }
        }
        // (windows and regions name a register of their value's bank)
        for &(v, _, _, r) in self.al.windows.iter().chain(&self.al.chained) {
            if self.cls(VReg(v)) == Cls::I {
                busy |= 1 << r;
            }
        }
        for &(v, r) in self.al.exit_stores.values_flat() {
            if self.cls(VReg(v)) == Cls::I {
                busy |= 1 << r;
            }
        }
        if !has_call {
            return [13u8, 12, 11, 10, 9, 7, 6, 5, 4, 3, 2].into_iter().find(|&r| busy & (1 << r) == 0);
        }
        // Only a single use needs loop depths to decide whether to pay for the save.
        if domain_uses == 0 || (domain_uses == 1 && regalloc::loop_depths(self.f, reach)[domain_block] == 0) {
            return None;
        }
        let r = (19..=28).rev().find(|r| busy & (1 << r) == 0 && !self.al.used_callee_int.contains(r))?;
        self.al.used_callee_int.push(r);
        Some(r)
    }

    /// d = this thread's thread-local block + off.
    fn tls_addr(&mut self, d: VReg, off: Sym) {
        self.tls_block_ip0();
        // the variable's offset in the block (a symbol: it is assigned per run)
        self.ldr_reloc(IP1, Reloc::Sym(off));
        let rd = self.def_i(d, S0);
        self.a.rrr(0x8B00_0000, rd, IP0, IP1);
        self.fin_i(d, rd);
    }

    /// d = tpidr_el0 + sext32(off): static TLS address on Linux AArch64 (`os::tls::mod fixed`).
    fn tls_static(&mut self, d: VReg, off: Sym) {
        // mrs x16, tpidr_el0
        self.a.e(MRS_TPIDR_EL0 | IP0 as u32);
        // unit.rs stores `off as u32 as u64`; sxtw sign-extends w17 to handle signed i32 offsets.
        self.ldr_reloc(IP1, Reloc::Sym(off));
        let rd = self.def_i(d, S0);
        // add xd, x16, w17, sxtw
        self.a.rrr(0x8B20_C000, rd, IP0, IP1);
        self.fin_i(d, rd);
    }

    /// The running thread's domain base (slot 0 of its thread-local block) into its register
    /// (dom_reg) or the frame's domain word: the inline TLS read, the shared routine only for a
    /// thread that has no block yet.
    fn dom_base(&mut self) {
        self.used_features |= IrFeature::TlsAccess.bit();
        self.tls_block_ip0();
        // ldr reg / x16, [x16]: the domain base
        let r = self.dom_reg.unwrap_or(IP0);
        self.a.e(0xF940_0000 | (IP0 as u32) << 5 | r as u32);
        if self.dom_reg.is_none() {
            self.a.ldst(STRX, 8, IP0, SP, self.dom_slot);
        }
    }

    /// rd = the running thread's domain static block + `off` (a domain symbol: the offset in
    /// the block, assigned per run): the base (dom_reg, or loaded from its frame word) plus the
    /// offset in x17, built by `movz` / `movk`; an offset those cannot carry
    /// (rir::domain_off_fits_imm) comes from the pool.
    fn dom_addr(&mut self, rd: u8, off: Sym) {
        let base = match self.dom_reg {
            Some(r) => r,
            None => {
                self.a.ldst(LDRX, 8, IP0, SP, self.dom_slot);
                IP0
            }
        };
        if crate::rir::domain_off_fits_imm(off) {
            self.imm32_reloc(IP1, Reloc::Sym(off));
        } else {
            self.ldr_reloc(IP1, Reloc::Sym(off));
        }
        self.a.rrr(0x8B00_0000, rd, base, IP1);
    }

    /// `movz xd, #lo; movk xd, #hi, lsl #16`: a relocated value within 32 bits, no load.
    fn imm32_reloc(&mut self, rd: u8, r: Reloc) {
        let at = self.a.pos();
        self.a.e(0xD280_0000 | rd as u32);
        self.a.e(0xF2A0_0000 | rd as u32);
        self.relocs.push(RelocAt { at: (at * 4) as u32, kind: RelocKind::A64MovzMovk, target: r });
    }

    /// `bl` to a relocated target (a slot's thunk, a near host or runtime entry): the embedder
    /// links the field, through a veneer (x16 only) when the target is out of reach.
    fn bl_reloc(&mut self, r: Reloc) {
        let at = self.a.pos();
        self.a.e(0x9400_0000);
        self.relocs.push(RelocAt { at: (at * 4) as u32, kind: RelocKind::A64Branch26, target: r });
    }

    /// A call of a host / runtime entry `r`: `bl` (near), else `blr x16` loaded from the pool.
    fn call_far(&mut self, r: Reloc) {
        if self.near {
            self.bl_reloc(r);
        } else {
            self.ldr_reloc(IP0, r);
            self.a.blr(IP0);
        }
    }

    /// `ldr xd, =<relocated value>` from the address pool after the code.
    fn ldr_reloc(&mut self, rd: u8, r: Reloc) {
        let at = self.a.pos();
        if self.pic {
            let at = (at * 4) as u32;
            let rd = u32::from(rd);
            self.a.e(0x9000_0000 | rd);
            self.a.e(0x9100_0000 | rd << 5 | rd);
            self.relocs.push(RelocAt { at, kind: RelocKind::A64Adrp, target: r });
            self.relocs.push(RelocAt { at: at + 4, kind: RelocKind::A64AddLo12, target: r });
            return;
        }
        if self.long {
            // past +-1 MB: adr rd, .; add rd, rd, #hi, lsl 12; add rd, rd, #lo; ldr rd, [rd]
            // (pc-relative within the code image, up to 16 MB ahead; the adds are patched when
            // the pool is placed)
            self.a.e(0x1000_0000 | rd as u32);
            self.a.e(0x9140_0000 | (rd as u32) << 5 | rd as u32);
            self.a.e(0x9100_0000 | (rd as u32) << 5 | rd as u32);
            self.a.e(0xF940_0000 | (rd as u32) << 5 | rd as u32);
        } else {
            self.a.e(0x5800_0000 | rd as u32);
        }
        self.apool.push((at, r));
    }

    // ---- 128-bit vectors (NEON, 4S lanes)

    /// q register t <-> [n + off] (any offset; x17 for far ones)
    /// The saves (or restores) around the call at the current position, but those whose cell
    /// already holds the value (Alloc::save_skip) or whose register nobody reads (restore_skip).
    fn call_saves(&mut self, save: bool) {
        let p = self.cur_pos;
        self.save_cells(self.al.saves.span(p), |al, k| {
            let skip = if save { &al.save_skip } else { &al.restore_skip };
            Some(*al.saves.item(k)).filter(|(v, _)| !skip.contains(&(p, v.0)))
        }, save);
    }

    /// Registers to (or from) their save cells: two of one file in adjacent 8-byte cells in one
    /// stp / ldp, off sp or, in a frame past its reach, off fp. `pick`: the value and its cell at
    /// an index of `span` (None: not moved).
    fn save_cells(&mut self, span: std::ops::Range<usize>, pick: impl Fn(&Alloc, usize) -> Option<(VReg, i32)>, save: bool) {
        // (float?, sp offset, register, value, cell), copies sharing a register once
        let mut words: Vec<(bool, i64, u8, VReg, i32)> = Vec::with_capacity(span.len());
        for k in span {
            let Some((v, slot)) = pick(&self.al, k) else { continue };
            match self.al.loc[v.0 as usize] {
                Loc::Reg(r) => words.push((false, self.spill_sp(slot), r, v, slot)),
                Loc::Flt(x) if self.f.cls(v).spill_bytes() == 8 => words.push((true, self.spill_sp(slot), x, v, slot)),
                _ => self.save_restore(v, slot, save),
            }
        }
        words.sort_unstable_by_key(|w| (w.0, w.1, w.2, w.3.0));
        words.dedup_by_key(|w| (w.0, w.1, w.2));
        let reach = -512..=504;
        let mut rest = words.as_slice();
        while let [first, tail @ ..] = rest {
            let &(fp, off, r, v, slot) = first;
            rest = tail;
            if let [(fp2, off2, r2, ..), after @ ..] = tail {
                let base = if reach.contains(&off) { Some((SP, off)) } else { Some((FP, off - self.frame)).filter(|b| reach.contains(&b.1)) };
                if let (Some((base, at)), true) = (base, fp == *fp2 && off + 8 == *off2 && r != *r2 && self.pair_cells) {
                    let p = self.a.pos();
                    if save {
                        self.a.stp(fp, r, *r2, base, at as i32);
                    } else {
                        self.a.ldp(fp, r, *r2, base, at as i32);
                    }
                    self.a.neutral(p);
                    rest = after;
                    continue;
                }
            }
            self.save_restore(v, slot, save);
        }
    }

    /// Saves (or restores) a caller-saved register's value around a call: 16 bytes for a vector.
    fn save_restore(&mut self, v: VReg, slot: i32, save: bool) {
        let off = self.spill_sp(slot);
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => self.a.ldst(if save { STRX } else { LDRX }, 8, r, SP, off),
            Loc::Flt(x) if self.f.cls(v) == Cls::V128 => self.vldst(!save, x, SP, off),
            Loc::Flt(x) => self.a.ldst(if save { STRD } else { LDRD }, 8, x, SP, off),
            _ => {}
        }
    }

    /// q register xd = every lane `bits`: movi / mvni / fmov when it encodes, else a literal load
    fn vconst_into(&mut self, xd: u8, bits: u32) {
        if let Some(w) = vimm(bits) {
            self.a.e(w | xd as u32);
        } else if self.long {
            // dup vd.4s, w17 (ip0 may hold an indirect call's target)
            self.a.mov_imm(IP1, bits as i64);
            self.a.e(0x4E04_0C00 | (IP1 as u32) << 5 | xd as u32);
        } else {
            // ldr qd, =bits x4 (vector literal pool after the code)
            let at = self.a.pos();
            self.a.e(0x9C00_0000 | xd as u32);
            self.vpool.push((at, bits));
        }
    }

    /// `z = 0` (VConst 0, or FromLo64 of a constant 0) read only by the next instruction, an
    /// insert of a 32-bit lane 0 into it
    fn zero_then_insert(&self, a: &Inst, b: &Inst) -> bool {
        let z = match *a {
            Inst::VConst(z, 0) => z,
            Inst::VX(VX::FromLo64, z, k, _) if self.al.loc[k.0 as usize] == Loc::None && self.al.remat[k.0 as usize] == Remat::Const(0) => z,
            _ => return false,
        };
        if self.al.loc[z.0 as usize] == Loc::None {
            return false;
        }
        match *b {
            // d == z: the insert redefines the vreg, so the zero dies there
            Inst::VInsert(d, v, 0, s) => v == z && s != z && (d == z || self.al.uses[z.0 as usize] == 1) && matches!(self.cls(s), Cls::I | Cls::F32),
            _ => false,
        }
    }

    /// A vector access's base register and offset: register-less slot addresses and base + k
    /// values (Alloc::remat) folded in (sp + offset / the base's register + summed offset)
    fn vbase(&mut self, base: VReg, off: i64) -> (u8, i64) {
        let (b, o) = self.resolve_off(base, off);
        match self.slot_base(b) {
            Some(so) => (SP, so + o),
            None => (self.use_i(b, S1), o),
        }
    }

    /// q register at [n + (m << sh) + off]
    fn vldst_x(&mut self, load: bool, t: u8, n: u8, m: u8, sh: u8, off: i64) {
        if off == 0 && (sh == 0 || sh == 4) {
            // LDR/STR (register, SIMD&FP) 128-bit, option LSL, S = shift by 4
            self.a.e(if load { 0x3CE0_6800 } else { 0x3CA0_6800 } | if sh == 4 { 0x1000 } else { 0 } | (m as u32) << 16 | (n as u32) << 5 | t as u32);
            return;
        }
        // add s1, n, m, lsl sh (vldst's large-offset form uses ip1)
        self.a.e(0x8B00_0000 | (m as u32) << 16 | (sh as u32) << 10 | (n as u32) << 5 | S1 as u32);
        self.vldst(load, t, S1, off);
    }

    /// A float constant into x: fmov #0 / #imm8, else one literal load (ldr d / ldr s from the pool
    /// after the code), else (code past the literal range) through ip1: ip0 may hold an indirect
    /// call's target while its arguments are built.
    fn fconst_into(&mut self, x: u8, bits: u64, f64_: bool) {
        if bits == 0 {
            self.a.fmov_from_gp(true, x, ZR);
        } else if !self.fconst_isel {
            self.a.mov_imm(IP1, bits as i64);
            self.a.fmov_from_gp(f64_, x, IP1);
        } else if let Some(imm8) = fp_imm8(bits, f64_) {
            // fmov dd/sd, #imm
            self.a.e(0x1E20_1000 | if f64_ { DBL } else { 0 } | imm8 << 13 | x as u32);
        } else if !self.long {
            // ldr dd / sd, =bits (an f32 reads the low word of its 8-byte entry)
            let at = self.a.pos();
            self.a.e(if f64_ { 0x5C00_0000 } else { 0x1C00_0000 } | x as u32);
            self.fpool.push((at, if f64_ { bits } else { bits & 0xffff_ffff }));
        } else {
            self.a.mov_imm(IP1, bits as i64);
            self.a.fmov_from_gp(f64_, x, IP1);
        }
    }

    fn vldst(&mut self, load: bool, t: u8, n: u8, off: i64) {
        if off >= 0 && off % 16 == 0 && off / 16 < 4096 {
            self.a.e(if load { 0x3DC0_0000 } else { 0x3D80_0000 } | ((off / 16) as u32) << 10 | (n as u32) << 5 | t as u32);
        } else if (-256..256).contains(&off) {
            self.a.e(if load { 0x3CC0_0000 } else { 0x3C80_0000 } | ((off as u32) & 0x1ff) << 12 | (n as u32) << 5 | t as u32);
        } else {
            self.a.add_any(IP1, n, off);
            self.a.e(if load { 0x3DC0_0000 } else { 0x3D80_0000 } | (IP1 as u32) << 5 | t as u32);
        }
    }

    /// An `asm!` block (Callee::Asm): the inputs into the block's registers, its words, the
    /// outputs out of them. The allocator keeps every other value out of `b.regs` over the block
    /// (arm64_clobbers), so no input's source and no output's home is one of them; values in
    /// caller-saved registers that live across it are saved as around a call. Inputs bound for a
    /// backend scratch register go last. Far spill addresses use IP1, so it is loaded last
    /// among inputs and drained first among outputs.
    fn asm_block(&mut self, b: &AsmBlock, args: &[VReg], rets: &[VReg]) {
        self.call_saves(true);
        let scratch = |r: crate::asm::PReg| if r.vec { r.n == FS0 || r.n == FS1 || r.n == FS2 } else { matches!(r.n, S0 | S1 | IP0 | IP1) };
        let mut order: Vec<usize> = (0..args.len()).collect();
        order.sort_by_key(|&k| (scratch(b.ins[k]), !b.ins[k].vec && b.ins[k].n == IP1));
        for k in order {
            let (v, r) = (args[k], b.ins[k]);
            if r.vec {
                let x = self.use_f(v, r.n);
                self.vmov(r.n, x);
            } else {
                let x = self.use_i(v, r.n);
                self.a.mov(r.n, x);
            }
        }
        let base = self.a.pos();
        for c in b.code.chunks(4) {
            self.a.e(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
        for &(at, kind, s) in &b.fixups {
            let w = base + at as usize / 4;
            match kind {
                // a branch to a symbol goes through a veneer after the text (ldr x16, =sym; br x16:
                // IP0, which AAPCS64 lets veneers use)
                crate::asm::FixKind::A64Branch26 => self.asm_veneers.push((w, s)),
                crate::asm::FixKind::A64Page21 => self.relocs.push(RelocAt { at: (w * 4) as u32, kind: RelocKind::A64Adrp, target: Reloc::Sym(s) }),
                crate::asm::FixKind::A64Lo12 { scale: 0 } => self.relocs.push(RelocAt { at: (w * 4) as u32, kind: RelocKind::A64AddLo12, target: Reloc::Sym(s) }),
                crate::asm::FixKind::A64Lo12 { scale: 3 } => self.relocs.push(RelocAt { at: (w * 4) as u32, kind: RelocKind::A64LdrLo12X, target: Reloc::Sym(s) }),
                crate::asm::FixKind::Abs64 => self.relocs.push(RelocAt { at: (w * 4) as u32, kind: RelocKind::Pool64, target: Reloc::Sym(s) }),
                crate::asm::FixKind::Abs32 => self.relocs.push(RelocAt { at: (w * 4) as u32, kind: RelocKind::Imm32, target: Reloc::Sym(s) }),
                other => unreachable!("arm64 asm! fixup {:?} (lowering rejects it)", other),
            }
        }
        if b.opts & ASM_NORETURN != 0 {
            return;
        }
        let mut out_order: Vec<usize> = (0..rets.len()).collect();
        out_order.sort_by_key(|&k| (!(!b.outs[k].vec && b.outs[k].n == IP1), !scratch(b.outs[k])));
        for (pos_i, &k) in out_order.iter().enumerate() {
            let (v, r) = (rets[k], b.outs[k]);
            if self.al.loc[v.0 as usize] == Loc::None {
                continue;
            }
            if r.vec {
                let x = self.def_f(v, r.n);
                self.vmov(x, r.n);
                self.fin_f(v, x);
            } else {
                let x = self.def_i(v, r.n);
                if x == IP1 {
                    if let Loc::Stack(o) = self.al.loc[v.0 as usize] {
                        let off = self.spill_sp(o);
                        let imm_ok = (off >= 0 && off % 8 == 0 && off / 8 < 4096) || (-256..256).contains(&off);
                        if !imm_ok && !self.al.store_skip.contains(&(self.cur_pos, v.0)) {
                            // ldst needs IP1 for the address. Preserve its value in a free
                            // scratch register, saving S0 temporarily if all three hold outputs.
                            let rem_mask = out_order[pos_i + 1..].iter().fold(0u32, |m, &j| {
                                if !b.outs[j].vec { m | (1u32 << b.outs[j].n) } else { m }
                            });
                            if let Some(tmp) = [S0, S1, IP0].into_iter().find(|&t| rem_mask & (1u32 << t) == 0) {
                                self.a.mov(tmp, IP1);
                                self.fin_i(v, tmp);
                            } else {
                                self.a.e(0xF81F_0FE0 | S0 as u32); // str x14, [sp, #-16]!
                                self.a.mov(S0, IP1);
                                self.a.ldst(STRX, 8, S0, SP, off + 16);
                                self.a.e(0xF841_07E0 | S0 as u32); // ldr x14, [sp], #16
                                self.last_spill = None;
                                self.def_win_copy(v, IP1);
                            }
                            continue;
                        }
                    }
                }
                self.a.mov(x, r.n);
                self.fin_i(v, x);
            }
        }
        self.call_saves(false);
    }

    fn vmov(&mut self, d: u8, n: u8) {
        if d != n {
            // orr vd.16b, vn.16b, vn.16b
            self.a.e(0x4EA0_1C00 | (n as u32) << 16 | (n as u32) << 5 | d as u32);
        }
    }

    /// Where an in-place vector op builds `d`: d's own register unless `use_f` reads one of `keep`
    /// (read after the build starts) from it, at home there or in a window that ends at this
    /// instruction, where d may begin; else FS2 (spilled d stores from FS2).
    fn vtmp(&self, d: VReg, keep: &[VReg]) -> u8 {
        let xd = self.def_f(d, FS2);
        let clash = keep.iter().any(|&r| match self.al.loc[r.0 as usize] {
            Loc::Flt(x) => x == xd,
            _ => self.win_reg(r) == Some(xd),
        });
        if clash {
            FS2
        } else {
            xd
        }
    }

    // Repair the ARM arithmetic result to SSE's NaN selection, all in vectors.
    // a/b remain intact even if the allocated result aliases an operand.
    fn intel_nan(&mut self, w: VW, result: u8, a: u8, b: u8) {
        const NOT: u32 = 0x6E20_5800;
        const BSL: u32 = 0x6E60_1C00;
        const ORR: u32 = 0x4EA0_1C00;
        // fcmeq .4s / .2d; the negative default NaN and the quiet bit of the lane type
        let (fcmeq, nan, quiet) = if w == VW::D {
            (0x4E60_E400, 0xfff8_0000_0000_0000u64, 0x0008_0000_0000_0000u64)
        } else {
            (0x4E20_E400, 0xffc0_0000_ffc0_0000, 0x0040_0000_0040_0000)
        };
        self.const128(5, nan, nan);
        self.v3(fcmeq, FS2, result, result);
        self.v2(NOT, FS2, FS2);
        self.v3(BSL, FS2, 5, result);
        self.vmov(result, FS2);
        self.const128(5, quiet, quiet);
        for input in [b, a] {
            self.v3(ORR, 6, input, 5);
            self.v3(fcmeq, FS2, input, input);
            self.v2(NOT, FS2, FS2);
            self.v3(BSL, FS2, 6, result);
            self.vmov(result, FS2);
        }
    }

    fn v3(&mut self, op: u32, d: u8, n: u8, m: u8) {
        self.a.e(op | (m as u32) << 16 | (n as u32) << 5 | d as u32);
    }

    fn v2(&mut self, op: u32, d: u8, n: u8) {
        self.a.e(op | (n as u32) << 5 | d as u32);
    }


    /// Reverse four 32-bit words, without reversing bytes inside a word.
    fn sha_reverse(&mut self, d: u8, a: u8) {
        self.v2(0x4EA0_0800, d, a); // rev64 .4s
        self.v3(0x6E00_4000, d, d, d); // ext #8
    }

    fn vx3(&mut self, op: VX, d: VReg, a: VReg, b: VReg, c: VReg) {
        if op == VX::X86Sha256Rnds2 {
            // Intel's [H,G,D,C], [F,E,B,A] -> Arm's [A,B,C,D], [E,F,G,H].
            // After four Arm rounds, lanes 2/3 still contain the round-2/1 values.
            let xa = self.use_f(a, FS0);
            let xb = self.use_f(b, FS1);
            let xc = self.use_f(c, FS2);
            self.v3(0x4EC0_7800, 4, xa, xb); // zip2 .2d
            self.sha_reverse(4, 4);
            self.v3(0x4EC0_3800, 5, xa, xb); // zip1 .2d
            self.sha_reverse(5, 5);
            self.vmov(6, 4);
            self.v3(0x5E00_4000, 6, 5, xc); // sha256h
            self.v3(0x5E00_5000, 5, 4, xc); // sha256h2, original ABCD
            self.v3(0x4EC0_7800, 4, 5, 6); // [E2,E1,A2,A1]
            self.v2(0x4EA0_0800, 4, 4); // [E1,E2,A1,A2]
            let xd = self.def_f(d, FS0);
            self.vmov(xd, 4);
            self.fin_f(d, xd);
            return;
        }
        let encoding = match op {
            VX::ArmSha1C => 0x5E00_0000,
            VX::ArmSha1P => 0x5E00_1000,
            VX::ArmSha1M => 0x5E00_2000,
            VX::ArmSha1Su0 => 0x5E00_3000,
            VX::ArmSha256H => 0x5E00_4000,
            VX::ArmSha256H2 => 0x5E00_5000,
            VX::ArmSha256Su1 => 0x5E00_6000,
            // sdot / udot vd.4s, vn.16b, vm.16b (FEAT_DotProd: target_dotprod, else legal.rs)
            VX::SDot => 0x4E80_9400,
            VX::UDot => 0x6E80_9400,
            _ => unreachable!("arm64 ternary vx {:?}", op),
        };
        if matches!(op, VX::SDot | VX::UDot) {
            self.isa.arm_dotprod = Some(true);
        }
        let xa = self.use_f(a, FS0);
        let xb = self.use_f(b, FS1);
        // v4 is unallocated; leave FS2 available for an aliased/spilled result.
        let xc = self.use_f(c, 4);
        let xd = self.def_f(d, FS2);
        let tmp = if xd == xb || xd == xc { FS2 } else { xd };
        self.vmov(tmp, xa);
        self.v3(encoding, tmp, xb, xc);
        self.vmov(xd, tmp);
        self.fin_f(d, xd);
    }

    /// Lane-typed vector ops (core::arch intrinsics), NEON. Scratch: v29-v31 (FS*) and
    /// v4-v7 (argument registers, unallocated inside an instruction).
    /// The lane-wise float, compare, shift, min/max and conversion ops of every width NEON
    /// has them for (`vx_native`); false for other ops.
    fn vx_lanes(&mut self, op: VX, d: VReg, a: VReg, b: VReg) -> bool {
        use v4s::*;
        // integer three-same / two-reg-misc: the size field; float: the sz bit
        let size = |w: VW| (w as u32) << 22;
        let sz = |w: VW| if w == VW::D { 1u32 << 22 } else { 0 };
        let s4 = !(3u32 << 22);
        const T0: u8 = 4;
        const T1: u8 = 5;
        const FMINNM_V: u32 = 0x4EA0_C400;
        const FMAXNM_V: u32 = 0x4E20_C400;
        const CMHI: u32 = 0x6E20_3400;
        const CMHS: u32 = 0x6E20_3C00;
        match op {
            VX::FAdd(w, _) | VX::FSub(w, _) | VX::FMul(w, _) | VX::FDiv(w, _) | VX::FMinNeon(w) | VX::FMaxNeon(w) | VX::FMinLt(w) | VX::FMaxGt(w) | VX::FMinNum(w) | VX::FMaxNum(w) | VX::FCmp(_, w) | VX::MinS(w @ VW::D) | VX::MaxS(w @ VW::D) | VX::MinU(w @ VW::D) | VX::MaxU(w @ VW::D) if matches!(w, VW::S | VW::D) => {
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                let xd = self.def_f(d, FS0);
                let f = sz(w);
                match op {
                    VX::FAdd(_, NanBits::Host | NanBits::Neon) => self.v3(FADD | f, xd, xa, xb),
                    VX::FSub(_, NanBits::Host | NanBits::Neon) => self.v3(FSUB | f, xd, xa, xb),
                    // by element (fold_lane_splats): fmul vd.4s, va.4s, vb.s[0] / vd.2d, va.2d, vb.d[0]
                    VX::FMul(_, NanBits::Host | NanBits::Neon) if self.cls(b) == Cls::F32 => self.v3(0x4F80_9000, xd, xa, xb),
                    VX::FMul(_, NanBits::Host | NanBits::Neon) if self.cls(b) == Cls::F64 => self.v3(0x4FC0_9000, xd, xa, xb),
                    VX::FMul(_, NanBits::Host | NanBits::Neon) => self.v3(FMUL | f, xd, xa, xb),
                    VX::FDiv(_, NanBits::Host | NanBits::Neon) => self.v3(FDIV | f, xd, xa, xb),
                    VX::FMinNeon(_) => self.v3(0x4EA0_F400 | f, xd, xa, xb),
                    VX::FMaxNeon(_) => self.v3(0x4E20_F400 | f, xd, xa, xb),
                    VX::FAdd(_, NanBits::Intel) | VX::FSub(_, NanBits::Intel) | VX::FMul(_, NanBits::Intel) | VX::FDiv(_, NanBits::Intel) => {
                        let opc = match op {
                            VX::FAdd(..) => FADD,
                            VX::FSub(..) => FSUB,
                            VX::FMul(..) => FMUL,
                            _ => FDIV,
                        };
                        self.v3(opc | f, 4, xa, xb);
                        self.intel_nan(w, 4, xa, xb);
                        self.vmov(xd, 4);
                    }
                    VX::FMinLt(_) | VX::FMaxGt(_) | VX::MinS(_) | VX::MaxS(_) | VX::MinU(_) | VX::MaxU(_) => {
                        // mask = b > a (min) / a > b (max), false for NaN lanes: b there
                        let (gt, min) = match op {
                            VX::FMinLt(_) => (FCMGT | f, true),
                            VX::FMaxGt(_) => (FCMGT | f, false),
                            VX::MinS(_) => (CMGT & s4 | size(w), true),
                            VX::MaxS(_) => (CMGT & s4 | size(w), false),
                            VX::MinU(_) => (CMHI | size(w), true),
                            _ => (CMHI | size(w), false),
                        };
                        if min {
                            self.v3(gt, FS2, xb, xa);
                        } else {
                            self.v3(gt, FS2, xa, xb);
                        }
                        self.v3(BSL, FS2, xa, xb);
                        self.vmov(xd, FS2);
                    }
                    VX::FMinNum(_) | VX::FMaxNum(_) => {
                        // Quiet a potentially signaling operand at this lane width before the
                        // number operation. Each scratch is disjoint from the other input.
                        let (t0, t1) = if self.low_vregs { (FS0, FS1) } else { (T0, T1) };
                        let la = if self.quiet_at(a, w == VW::D) { xa } else {
                            self.v3(FMINNM_V | f, t0, xa, xa);
                            t0
                        };
                        let lb = if self.quiet_at(b, w == VW::D) { xb } else {
                            self.v3(FMINNM_V | f, t1, xb, xb);
                            t1
                        };
                        self.v3(if let VX::FMinNum(_) = op { FMINNM_V } else { FMAXNM_V } | f, xd, la, lb);
                    }
                    VX::FCmp(c, _) => match c {
                        Cond::Lt => self.v3(FCMGT | f, xd, xb, xa),
                        Cond::Le => self.v3(FCMGE | f, xd, xb, xa),
                        Cond::Gt => self.v3(FCMGT | f, xd, xa, xb),
                        Cond::Ge => self.v3(FCMGE | f, xd, xa, xb),
                        Cond::Eq => self.v3(FCMEQ | f, xd, xa, xb),
                        Cond::Ne => {
                            self.v3(FCMEQ | f, xd, xa, xb);
                            self.v2(NOT, xd, xd);
                        }
                    },
                    _ => unreachable!("vx {:?}", op),
                }
                self.fin_f(d, xd);
            }
            VX::ShlV(w) | VX::ShrSV(w) | VX::ShrUV(w) | VX::ArmUShl(w) | VX::ArmSShl(w) | VX::ICmp(_, w) | VX::UCmp(_, w) => {
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                let xd = self.def_f(d, FS0);
                let s = size(w);
                let (gt, ge, eq) = match op {
                    VX::UCmp(..) => (CMHI | s, CMHS | s, CMEQ & s4 | s),
                    _ => (CMGT & s4 | s, CMGE & s4 | s, CMEQ & s4 | s),
                };
                match op {
                    VX::ShlV(_) | VX::ArmUShl(_) => self.v3(USHL & s4 | s, xd, xa, xb),
                    VX::ArmSShl(_) => self.v3(SSHL & s4 | s, xd, xa, xb),
                    VX::ShrSV(_) | VX::ShrUV(_) => {
                        self.v2(NEG & s4 | s, FS2, xb);
                        self.v3(if let VX::ShrSV(_) = op { SSHL } else { USHL } & s4 | s, xd, xa, FS2);
                    }
                    VX::ICmp(c, _) | VX::UCmp(c, _) => match c {
                        Cond::Lt => self.v3(gt, xd, xb, xa),
                        Cond::Le => self.v3(ge, xd, xb, xa),
                        Cond::Gt => self.v3(gt, xd, xa, xb),
                        Cond::Ge => self.v3(ge, xd, xa, xb),
                        Cond::Eq => self.v3(eq, xd, xa, xb),
                        Cond::Ne => {
                            self.v3(eq, xd, xa, xb);
                            self.v2(NOT, xd, xd);
                        }
                    },
                    _ => unreachable!(),
                }
                self.fin_f(d, xd);
            }
            VX::FNeg(w) | VX::FAbs(w) | VX::FSqrt(w, _) | VX::FRound(w, _) | VX::FToI(w) | VX::IToF(w) if matches!(w, VW::S | VW::D) => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                if op == VX::FSqrt(w, NanBits::Intel) {
                    self.v2(0x6EA1_F800 | sz(w), 4, xa);
                    self.intel_nan(w, 4, xa, xa);
                    self.vmov(xd, 4);
                    self.fin_f(d, xd);
                    return true;
                }
                let opc = match op {
                    VX::FNeg(_) => VFNEG,
                    VX::FAbs(_) => 0x4EA0_F800,
                    VX::FSqrt(_, NanBits::Host | NanBits::Neon) => 0x6EA1_F800,
                    VX::FRound(_, RoundTo::Floor) => 0x4E21_9800,
                    VX::FRound(_, RoundTo::Ceil) => 0x4EA1_8800,
                    VX::FRound(_, RoundTo::Trunc) => 0x4EA1_9800,
                    VX::FRound(_, RoundTo::Away) => 0x6E21_8800,
                    VX::FRound(_, RoundTo::Even) => 0x4E21_8800, // frintn
                    VX::FToI(_) => 0x4EA1_B800,
                    VX::IToF(_) => 0x4E21_D800,
                    _ => unreachable!("vx {:?}", op),
                };
                self.v2(opc | sz(w), xd, xa);
                self.fin_f(d, xd);
            }
            VX::Neg(w) => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                self.v2(NEG & s4 | size(w), xd, xa);
                self.fin_f(d, xd);
            }
            VX::Narrow(_) | VX::FCvtNarrow if op != VX::Narrow(VW::B) => {
                // xtn / fcvtn into the low half, xtn2 / fcvtn2 into the high half
                let w = if let VX::Narrow(w) = op { w } else { VW::D };
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                let (lo, hi) = match op {
                    VX::Narrow(_) => (0x0E21_2800 | size(w) - (1 << 22), 0x4E21_2800 | size(w) - (1 << 22)),
                    _ => (0x0E61_6800, 0x4E61_6800),
                };
                self.v2(lo, T0, xa);
                self.v2(hi, T0, xb);
                let xd = self.def_f(d, FS0);
                self.vmov(xd, T0);
                self.fin_f(d, xd);
            }
            VX::FCvtLo => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                self.v2(0x0E61_7800, xd, xa); // fcvtl .2d, .2s
                self.fin_f(d, xd);
            }
            VX::MoveMask(VW::D) => {
                // two lanes: ushr #63; lane 0 | lane 1 << 1 (fmov x, d; umov x, v.d[1]; orr .., lsl #1)
                let xa = self.use_f(a, FS0);
                self.v2(0x6F00_0400 | 65 << 16, T0, xa); // ushr v.2d, #63 (immh:immb = 128 - 63)
                let rd = self.def_i(d, S0);
                self.v2(0x9E66_0000, rd, T0); // fmov x, d (lane 0)
                self.a.e(0x4E18_3C00 | (T0 as u32) << 5 | IP0 as u32); // umov x16, v.d[1]
                self.a.e(0xAA00_0000 | (IP0 as u32) << 16 | 1 << 10 | (rd as u32) << 5 | rd as u32); // orr rd, rd, x16, lsl #1
                self.fin_i(d, rd);
            }
            VX::MoveMask(w) if w != VW::B => {
                // top bits to 0/1 lanes, each shifted to its lane index, summed across
                let xa = self.use_f(a, FS0);
                let es = w.bits();
                self.v2(0x6F00_0400 | (es + 1) << 16, T0, xa); // ushr #(es - 1)
                let (mut lo, mut hi) = (0u64, 0u64);
                for k in 0..128 / es {
                    let bit = k * es;
                    if bit < 64 {
                        lo |= (k as u64) << bit;
                    } else {
                        hi |= (k as u64) << (bit - 64);
                    }
                }
                self.const128(T1, lo, hi);
                self.v3(USHL & s4 | size(w), T0, T0, T1);
                let rd = self.def_i(d, S0);
                if w == VW::D {
                    self.v2(0x5EF1_B800, T0, T0); // addp d, .2d
                    self.v2(0x9E66_0000, rd, T0); // fmov x, d
                } else {
                    self.v2(0x4E31_B800 | size(w), T0, T0); // addv
                    self.v2(0x0E00_3C00 | (1u32 << (w as u32)) << 16, rd, T0); // umov lane 0
                }
                self.fin_i(d, rd);
            }
            _ => return false,
        }
        true
    }

    fn vx(&mut self, op: VX, d: VReg, a: VReg, b: VReg) {
        if self.vx_lanes(op, d, a, b) {
            return;
        }
        if let VX::Clmul(k) = op {
            // the selected 64-bit lanes into lane 0 of v4 / v5 (dup .2d), then pmull v.1q
            let xa = self.use_f(a, FS0);
            let xb = self.use_f(b, FS1);
            self.v2(0x4E08_0400 | (k as u32 & 1) << 20, 4, xa);
            self.v2(0x4E08_0400 | (k as u32 >> 1 & 1) << 20, 5, xb);
            let xd = self.def_f(d, FS0);
            self.v3(0x0EE0_E000, xd, 4, 5);
            self.fin_f(d, xd);
            return;
        }
        // core::arch exposes Intel semantics on Arm too (tests/std/core_arch_x86_64.rs run on an
        // Arm host exercises them). Keep these in hardware, with lane conversion.
        if matches!(op, VX::X86Sha1Rnds4(_) | VX::X86Sha1NextE | VX::X86Sha1Msg1
            | VX::X86Sha1Msg2 | VX::X86Sha256Msg1 | VX::X86Sha256Msg2) {
            let xa = self.use_f(a, FS0);
            let xb = self.use_f(b, FS1);
            match op {
                VX::X86Sha1Rnds4(k) => {
                    self.sha_reverse(4, xa);
                    self.sha_reverse(5, xb);
                    let kword = [0x5a82_7999u64, 0x6ed9_eba1, 0x8f1b_bcdc, 0xca62_c1d6][k as usize];
                    let pair = kword | kword << 32;
                    self.const128(6, pair, pair);
                    self.v3(0x4EA0_8400, 5, 5, 6); // add .4s, WK includes K on Arm
                    self.movi16b(6, 0); // E is already included in Intel's first WK
                    let enc = match k { 0 => 0x5E00_0000, 2 => 0x5E00_2000, _ => 0x5E00_1000 };
                    self.v3(enc, 4, 6, 5);
                    self.sha_reverse(4, 4);
                }
                VX::X86Sha1NextE => {
                    self.sha_reverse(4, xa);
                    self.v2(0x5E28_0800, 4, 4); // sha1h, zero upper lanes
                    self.movi16b(5, 0);
                    self.v3(0x6E00_2000, 4, 5, 4); // ext #4: move E to lane 3
                    self.v3(0x4EA0_8400, 4, xb, 4);
                }
                VX::X86Sha1Msg1 | VX::X86Sha1Msg2 => {
                    self.sha_reverse(4, xa);
                    self.sha_reverse(5, xb);
                    if op == VX::X86Sha1Msg1 {
                        self.movi16b(6, 0);
                        self.v3(0x5E00_3000, 4, 5, 6);
                    } else {
                        self.v2(0x5E28_1800, 4, 5);
                    }
                    self.sha_reverse(4, 4);
                }
                VX::X86Sha256Msg1 => {
                    self.vmov(4, xa);
                    self.v2(0x5E28_2800, 4, xb);
                }
                VX::X86Sha256Msg2 => {
                    self.vmov(4, xa);
                    self.movi16b(5, 0);
                    self.vmov(6, xb);
                    self.v2(0x4E04_1C00, 6, 31); // ins v6.s[0], wzr
                    self.v3(0x5E00_6000, 4, 5, 6); // no middle-word additions
                }
                _ => unreachable!(),
            }
            let xd = self.def_f(d, FS0);
            self.vmov(xd, 4);
            self.fin_f(d, xd);
            return;
        }
        if op == VX::ArmSha1H {
            let xa = self.use_f(a, FS0);
            let xd = self.def_f(d, FS2);
            self.v2(0x5E28_0800, xd, xa);
            self.fin_f(d, xd);
            return;
        }
        let sha = match op {
            VX::ArmSha1Su1 => Some(0x5E28_1800),
            VX::ArmSha256Su0 => Some(0x5E28_2800),
            _ => None,
        };
        if let Some(encoding) = sha {
            let xa = self.use_f(a, FS0);
            let xb = self.use_f(b, FS1);
            let xd = self.def_f(d, FS2);
            let tmp = if xd == xb && xd != xa { FS2 } else { xd };
            self.vmov(tmp, xa);
            self.v2(encoding, tmp, xb);
            self.vmov(xd, tmp);
            self.fin_f(d, xd);
            return;
        }
        // three-same (Q=1): u, opcode
        let ts = |u: u32, w: VW, opc: u32| -> u32 { 0x4E20_0400 | u << 29 | (w as u32) << 22 | opc << 11 };
        const AND: u32 = 0x4E20_1C00;
        const ORR: u32 = 0x4EA0_1C00;
        const EOR: u32 = 0x6E20_1C00;
        const BIC: u32 = 0x4E60_1C00;
        const T0: u8 = 4;
        const T1: u8 = 5;
        const T2: u8 = 6;
        const T3: u8 = 7;
        let three = match op {
            VX::Add(w) => Some(ts(0, w, 0b10000)),
            VX::Sub(w) => Some(ts(1, w, 0b10000)),
            VX::MulLo(w) => Some(ts(0, w, 0b10011)),
            VX::MaxS(w) => Some(ts(0, w, 0b01100)),
            VX::MinS(w) => Some(ts(0, w, 0b01101)),
            VX::MaxU(w) => Some(ts(1, w, 0b01100)),
            VX::MinU(w) => Some(ts(1, w, 0b01101)),
            VX::CmpEq(w) => Some(ts(1, w, 0b10001)),
            VX::CmpGtS(w) => Some(ts(0, w, 0b00110)),
            VX::AddSatU(w) => Some(ts(1, w, 0b00001)),
            VX::AddSatS(w) => Some(ts(0, w, 0b00001)),
            VX::SubSatU(w) => Some(ts(1, w, 0b00101)),
            VX::SubSatS(w) => Some(ts(0, w, 0b00101)),
            VX::AvgU(w) => Some(ts(1, w, 0b00010)),
            VX::And => Some(AND),
            VX::Or => Some(ORR),
            VX::Xor => Some(EOR),
            VX::AndNot => Some(BIC),
            VX::ZipLo(w) => Some(0x4E00_3800 | (w as u32) << 22),
            VX::ZipHi(w) => Some(0x4E00_7800 | (w as u32) << 22),
            _ => None,
        };
        if let Some(opc) = three {
            let xa = self.use_f(a, FS0);
            let xb = self.use_f(b, FS1);
            let xd = self.def_f(d, FS0);
            self.v3(opc, xd, xa, xb);
            self.fin_f(d, xd);
            return;
        }
        let esize = |w: VW| w.bits();
        match op {
            VX::MaddH => {
                // smull lo / smull2 hi (h -> s), then pairwise add
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                self.v3(0x0E60_C000, T0, xa, xb);
                self.v3(0x4E60_C000, T1, xa, xb);
                let xd = self.def_f(d, FS0);
                self.v3(0x4EA0_BC00, xd, T0, T1); // addp .4s
                self.fin_f(d, xd);
            }
            VX::MaddUbs => {
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                self.v2(0x2F08_A400, T0, xa); // ushll .8h, .8b, #0
                self.v2(0x6F08_A400, T1, xa); // ushll2
                self.v2(0x0F08_A400, T2, xb); // sshll
                self.v2(0x4F08_A400, T3, xb); // sshll2
                self.v3(ts(0, VW::H, 0b10011), T0, T0, T2); // mul .8h
                self.v3(ts(0, VW::H, 0b10011), T1, T1, T3);
                self.v2(0x4E60_2800, T0, T0); // saddlp .4s, .8h
                self.v2(0x4E60_2800, T1, T1);
                let xd = self.def_f(d, FS0);
                self.v2(0x0E61_4800, xd, T0); // sqxtn .4h, .4s
                self.v2(0x4E61_4800, xd, T1); // sqxtn2 .8h, .4s
                self.fin_f(d, xd);
            }
            VX::SadU8 => {
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                self.v3(0x6E20_7400, T0, xa, xb); // uabd .16b
                self.v2(0x6E20_2800, T0, T0); // uaddlp .8h
                self.v2(0x6E60_2800, T0, T0); // uaddlp .4s
                let xd = self.def_f(d, FS0);
                self.v2(0x6EA0_2800, xd, T0); // uaddlp .2d
                self.fin_f(d, xd);
            }
            VX::PackUsH | VX::PackSsH | VX::PackSsS | VX::PackUsS => {
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                let (lo, hi) = match op {
                    VX::PackSsH => (0x0E21_4800, 0x4E21_4800), // sqxtn(2) .8b/.16b
                    VX::PackUsH => (0x2E21_2800, 0x6E21_2800), // sqxtun(2) .8b/.16b from .8h
                    VX::PackSsS => (0x0E61_4800, 0x4E61_4800), // sqxtn(2) .4h/.8h from .4s
                    _ => (0x2E61_2800, 0x6E61_2800),           // sqxtun(2) .4h/.8h from .4s
                };
                self.v2(lo, T0, xa);
                self.v2(hi, T0, xb);
                let xd = self.def_f(d, FS0);
                self.vmov(xd, T0);
                self.fin_f(d, xd);
            }
            VX::ByteShuffle => {
                // tbl gives 0 for indices >= 16: keep bit 7 and the low 4 bits
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                self.movi16b(T0, 0x8f);
                self.v3(AND, T0, xb, T0);
                let xd = self.def_f(d, FS0);
                self.v3(0x4E00_0000, xd, xa, T0); // tbl
                self.fin_f(d, xd);
            }
            VX::Abs(w) => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                self.v2(0x4E20_B800 | (w as u32) << 22, xd, xa);
                self.fin_f(d, xd);
            }
            VX::ShlI(w, k) | VX::ShrUI(w, k) | VX::ShrSI(w, k) => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                let es = esize(w);
                let k = k as u32;
                match op {
                    VX::ShlI(..) if k >= es => self.a.e(0x6F00_E400 | xd as u32), // movi 0
                    VX::ShlI(..) if k == 0 => self.vmov(xd, xa),
                    VX::ShlI(..) => self.v2(0x4F00_5400 | (es + k) << 16, xd, xa),
                    VX::ShrUI(..) if k >= es => self.a.e(0x6F00_E400 | xd as u32),
                    VX::ShrUI(..) if k == 0 => self.vmov(xd, xa),
                    VX::ShrUI(..) => self.v2(0x6F00_0400 | (2 * es - k) << 16, xd, xa),
                    _ if k == 0 => self.vmov(xd, xa),
                    _ => self.v2(0x4F00_0400 | (2 * es - k.min(es)) << 16, xd, xa),
                }
                self.fin_f(d, xd);
            }
            VX::ShufS(k) => {
                // tbl with the byte indices of the selected 32-bit lanes
                let xa = self.use_f(a, FS0);
                let mut lo = 0u64;
                let mut hi = 0u64;
                for lane in 0..4u64 {
                    let sel = ((k as u64) >> (2 * lane)) & 3;
                    for byte in 0..4u64 {
                        let idx = sel * 4 + byte;
                        let pos = lane * 4 + byte;
                        if pos < 8 {
                            lo |= idx << (8 * pos);
                        } else {
                            hi |= idx << (8 * (pos - 8));
                        }
                    }
                }
                self.const128(T0, lo, hi);
                let xd = self.def_f(d, FS0);
                self.v3(0x4E00_0000, xd, xa, T0);
                self.fin_f(d, xd);
            }
            VX::BytesShrI(k) | VX::BytesShlI(k) => {
                let xa = self.use_f(a, FS0);
                self.a.e(0x6F00_E400 | T0 as u32); // movi T0, #0
                let xd = self.def_f(d, FS0);
                let k = (k as u32).min(16);
                if k == 16 {
                    self.vmov(xd, T0);
                } else if let VX::BytesShrI(_) = op {
                    // ext d, a, zero, #k: bytes k.. of a, then zeros
                    self.v3(0x6E00_0000 | k << 11, xd, xa, T0);
                } else if k == 0 {
                    self.vmov(xd, xa);
                } else {
                    // ext d, zero, a, #(16-k)
                    self.v3(0x6E00_0000 | (16 - k) << 11, xd, T0, xa);
                }
                self.fin_f(d, xd);
            }
            VX::WidenLoU(w) | VX::WidenHiU(w) | VX::WidenLoS(w) | VX::WidenHiS(w) => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                let immh = 1u32 << (w as u32); // B 0001, H 0010, S 0100
                let base = match op {
                    VX::WidenLoU(_) => 0x2F00_A400,
                    VX::WidenHiU(_) => 0x6F00_A400,
                    VX::WidenLoS(_) => 0x0F00_A400,
                    _ => 0x4F00_A400,
                };
                self.v2(base | immh << 19, xd, xa);
                self.fin_f(d, xd);
            }
            VX::PairAddLongU(w) => {
                let xa = self.use_f(a, FS0);
                let xd = self.def_f(d, FS0);
                self.v2(0x6E20_2800 | (w as u32) << 22, xd, xa);
                self.fin_f(d, xd);
            }
            VX::Splat(w) => {
                let ra = self.use_i(a, S0);
                let xd = self.def_f(d, FS0);
                self.v2(0x4E00_0C00 | (1u32 << (w as u32)) << 16, xd, ra);
                self.fin_f(d, xd);
            }
            VX::FromLo64 => {
                let ra = self.use_i(a, S0);
                let xd = self.def_f(d, FS0);
                self.v2(0x9E67_0000, xd, ra); // fmov d, x
                self.fin_f(d, xd);
            }
            VX::Extract(w, k) => {
                let xa = self.use_f(a, FS0);
                let rd = self.def_i(d, S0);
                let sz = w as u32;
                let imm5 = ((k as u32) << (sz + 1)) | (1 << sz);
                let q = if w == VW::D { 0x4000_0000 } else { 0 };
                self.v2(0x0E00_3C00 | q | imm5 << 16, rd, xa); // umov
                self.fin_i(d, rd);
            }
            VX::Insert(w, k) => {
                let xa = self.use_f(a, FS0);
                let rb = self.use_i(b, S0);
                let xd = self.def_f(d, FS0);
                self.vmov(xd, xa);
                let sz = w as u32;
                let imm5 = ((k as u32) << (sz + 1)) | (1 << sz);
                self.v2(0x4E00_1C00 | imm5 << 16, xd, rb); // ins
                self.fin_f(d, xd);
            }
            VX::MoveMaskB | VX::MoveMask(VW::B) => {
                // top bit of each byte -> 0/1 bytes; gather each half with a multiply
                let xa = self.use_f(a, FS0);
                self.v2(0x6F09_0400, T0, xa); // ushr .16b, #7
                self.v2(0x4E08_3C00, IP0, T0); // umov x16, v.d[0]
                self.v2(0x4E18_3C00, IP1, T0); // umov x17, v.d[1]
                self.a.mov_imm(S1, 0x0102_0408_1020_4080u64 as i64);
                self.a.rrr(0x9B00_7C00, IP0, IP0, S1); // mul
                self.a.rrr(0x9B00_7C00, IP1, IP1, S1);
                let rd = self.def_i(d, S0);
                self.a.e(0xD378_FC00 | (IP0 as u32) << 5 | IP0 as u32); // lsr x16, x16, #56
                self.a.e(0xD378_FC00 | (IP1 as u32) << 5 | IP1 as u32);
                self.a.e(0xAA00_2000 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | rd as u32); // orr rd, x16, x17, lsl #8
                self.fin_i(d, rd);
            }
            VX::AddAcross(w) | VX::MaxAcrossU(w) => {
                let xa = self.use_f(a, FS0);
                let rd = self.def_i(d, S0);
                if w == VW::D {
                    // addp d, v.2d (no u64 max across: the table never asks)
                    self.v2(0x5EF1_B800, T0, xa);
                    self.v2(0x9E66_0000, rd, T0); // fmov x, d
                } else {
                    let base = if let VX::AddAcross(_) = op { 0x4E31_B800 } else { 0x6E30_A800 };
                    self.v2(base | (w as u32) << 22, T0, xa);
                    let sz = w as u32;
                    self.v2(0x0E00_3C00 | (1u32 << sz) << 16, rd, T0); // umov lane 0
                }
                self.fin_i(d, rd);
            }
            _ => unreachable!("vx {:?}", op),
        }
    }

    /// movi v.16b, #imm8
    fn movi16b(&mut self, x: u8, imm: u8) {
        let i = imm as u32;
        self.a.e(0x4F00_E400 | (i >> 5) << 16 | (i & 31) << 5 | x as u32);
    }

    /// a 128-bit constant through the general scratch registers
    fn const128(&mut self, x: u8, lo: u64, hi: u64) {
        self.a.mov_imm(IP0, lo as i64);
        self.v2(0x4E08_1C00, x, IP0); // ins v.d[0], x16
        self.a.mov_imm(IP0, hi as i64);
        self.v2(0x4E18_1C00, x, IP0); // ins v.d[1], x16
    }

    /// 128-bit vector instructions (NEON, 4 x 32-bit lanes; FPCR as the scalar code).
    fn vinst(&mut self, i: &Inst) {
        use v4s::*;
        match *i {
            Inst::VShuffle(d, a, b, idx) => {
                // tbl over the table {v4, v5} = {a, b} (indices >= 32 give 0); one source
                // when no index reaches b
                let idx = self.f.ops.shuffle(idx);
                let one = idx.iter().all(|&i| i < 16 || i >= 32);
                let xa = self.use_f(a, FS0);
                self.vmov(4, xa);
                if !one {
                    let xb = self.use_f(b, FS1);
                    self.vmov(5, xb);
                }
                let lo = u64::from_le_bytes(idx[..8].try_into().unwrap());
                let hi = u64::from_le_bytes(idx[8..].try_into().unwrap());
                self.const128(6, lo, hi);
                let xd = self.def_f(d, FS0);
                self.v3(if one { 0x4E00_0000 } else { 0x4E00_2000 }, xd, 4, 6); // tbl
                self.fin_f(d, xd);
            }
            Inst::VSel(d, m, a, b) => {
                // bsl works in place on the mask: build it in d's register when a and b
                // live elsewhere
                let t = self.vtmp(d, &[a, b]);
                let xm = self.use_f(m, t);
                self.vmov(t, xm);
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                self.v3(BSL, t, xa, xb);
                let xd = self.def_f(d, FS2);
                self.vmov(xd, t);
                self.fin_f(d, xd);
            }
            Inst::VFma(np, na, _, w, d, a, b, c) => {
                // (keep_nan's negations are explicit by now: legal.rs expand_fma_negations)
                let sz = (w as u32) << 22; // .2d, else .4s
                // t = c (negated first for the - c forms: exact, and the fused op then
                // rounds once, with IEEE's sign of an exact zero); fmla / fmls t, a, b
                let t = self.vtmp(d, &[a, b]);
                let xc = self.use_f(c, t);
                if na {
                    self.v2(VFNEG | sz, t, xc);
                } else {
                    self.vmov(t, xc);
                }
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                if self.cls(b) == Cls::F32 {
                    // by element (fold_lane_splats): fmla / fmls t.4s, a.4s, b.s[0]
                    self.v3(if np { 0x4F80_5000 } else { 0x4F80_1000 }, t, xa, xb);
                } else if self.cls(b) == Cls::F64 {
                    // fmla / fmls t.2d, a.2d, b.d[0]
                    self.v3(if np { 0x4FC0_5000 } else { 0x4FC0_1000 }, t, xa, xb);
                } else {
                    self.v3(if np { 0x4EA0_CC00 } else { 0x4E20_CC00 } | sz, t, xa, xb);
                }
                let xd = self.def_f(d, FS2);
                self.vmov(xd, t);
                self.fin_f(d, xd);
            }
            Inst::VSplat(d, s) => {
                let xd = self.def_f(d, FS0);
                if self.cls(s) == Cls::I {
                    let rs = self.use_i(s, S0);
                    self.a.e(0x4E04_0C00 | (rs as u32) << 5 | xd as u32); // dup vd.4s, wn
                } else {
                    let xs = self.use_f(s, FS1);
                    self.a.e(0x4E04_0400 | (xs as u32) << 5 | xd as u32); // dup vd.4s, vn.s[0]
                }
                self.fin_f(d, xd);
            }
            Inst::VExtract(d, v, lane) => {
                let xv = self.use_f(v, FS0);
                let imm5 = ((lane as u32) << 3) | 4;
                if self.cls(d) == Cls::I {
                    let rd = self.def_i(d, S0);
                    self.a.e(0x0E00_3C00 | imm5 << 16 | (xv as u32) << 5 | rd as u32); // umov
                    self.a.extend(rd, rd, 32, true);
                    self.fin_i(d, rd);
                } else {
                    let xd = self.def_f(d, FS1);
                    self.a.e(0x5E00_0400 | imm5 << 16 | (xv as u32) << 5 | xd as u32); // dup sd, vn.s[l]
                    self.fin_f(d, xd);
                }
            }
            Inst::VInsert(d, v, 0, s) if self.zero_ins.take() == Some(v) || self.zero_vec(v) => {
                // into a zero vector: fmov s (a scalar write zeroes the rest of the register)
                let xd = self.def_f(d, FS2);
                if self.cls(s) == Cls::I {
                    let rs = self.use_i(s, S0);
                    self.a.e(0x1E27_0000 | (rs as u32) << 5 | xd as u32); // fmov sd, wn
                } else {
                    let xs = self.use_f(s, FS1);
                    // an f32 loaded straight into d's register is already [s, 0, 0, 0] (`ldr s`
                    // zeroes the rest of the register)
                    if !(xs == xd && self.f32_load(s)) {
                        self.a.e(0x1E20_4000 | (xs as u32) << 5 | xd as u32); // fmov sd, sn
                    }
                }
                self.fin_f(d, xd);
            }
            Inst::VInsert(d, v, lane, s) => {
                let t = if self.cls(s) == Cls::I { self.vtmp(d, &[]) } else { self.vtmp(d, &[s]) };
                let xv = self.use_f(v, t);
                self.vmov(t, xv);
                let imm5 = ((lane as u32) << 3) | 4;
                if self.cls(s) == Cls::I {
                    let rs = self.use_i(s, S0);
                    self.a.e(0x4E00_1C00 | imm5 << 16 | (rs as u32) << 5 | t as u32); // ins vd.s[l], wn
                } else {
                    let xs = self.use_f(s, FS1);
                    self.a.e(0x6E00_0400 | imm5 << 16 | (xs as u32) << 5 | t as u32); // ins vd.s[l], vn.s[0]
                }
                let xd = self.def_f(d, FS2);
                self.vmov(xd, t);
                self.fin_f(d, xd);
            }
            // a stack-slot or base + k address without a register folds into the access, as
            // for scalar loads / stores ([sp, #k], not `add x15, sp, #k` first)
            Inst::VLoad(d, base, off) => {
                let (rb, o) = self.vbase(base, off as i64);
                let xd = self.def_f(d, FS0);
                self.vldst(true, xd, rb, o);
                self.fin_f(d, xd);
            }
            Inst::VStore(base, off, v) => {
                let (rb, o) = self.vbase(base, off as i64);
                if self.al.loc[v.0 as usize] == Loc::None && self.al.remat[v.0 as usize] == Remat::VConst(0) && o % 8 == 0 && (-512..=496).contains(&o) {
                    // a zero vector: stp xzr, xzr (no movi)
                    self.a.stp(false, ZR, ZR, rb, o as i32);
                    return;
                }
                let xv = self.use_f(v, FS0);
                self.vldst(false, xv, rb, o);
            }
            // [base + (idx << sh) + off]: ldr/str q [rb, ri{, lsl #4}] when nothing is added and the
            // shift is 0 or 4; else the address into s1 by one shifted add
            Inst::VLoadX(d, base, idx, sh, off) => {
                let rb = self.use_i(base, S1);
                let ri = self.use_i(idx, S0);
                let xd = self.def_f(d, FS0);
                self.vldst_x(true, xd, rb, ri, sh, off as i64);
                self.fin_f(d, xd);
            }
            Inst::VStoreX(base, idx, sh, off, v) => {
                let rb = self.use_i(base, S1);
                let ri = self.use_i(idx, S0);
                let xv = self.use_f(v, FS0);
                self.vldst_x(false, xv, rb, ri, sh, off as i64);
            }
            // a constant without a register is made at its uses (Alloc::remat)
            Inst::VConst(d, _) if self.al.loc[d.0 as usize] == Loc::None => {}
            Inst::VConst(d, bits) => {
                let xd = self.def_f(d, FS0);
                self.vconst_into(xd, bits);
                self.fin_f(d, xd);
            }
            Inst::VGather(d, base, idx) => {
                // per lane: umov w17, vi.s[l]; then lane 0 ldr s, [base, x17, lsl #2] (a whole-register
                // write: no dependency on the target's last value), lanes 1-3 ldr w16 + ins v.s[l], w16.
                // Built in d's own register unless that is the index.
                let rb = self.use_i(base, S1);
                let xi = self.use_f(idx, FS0);
                let t = match self.al.loc[d.0 as usize] {
                    Loc::Flt(x) if x != xi => x,
                    _ => FS2,
                };
                for l in 0..4u32 {
                    let imm5 = (l << 3) | 4;
                    self.a.e(0x0E00_3C00 | imm5 << 16 | (xi as u32) << 5 | IP1 as u32);
                    if l == 0 {
                        self.a.e(0xBC60_7800 | (IP1 as u32) << 16 | (rb as u32) << 5 | t as u32);
                    } else {
                        self.a.e(0xB860_7800 | (IP1 as u32) << 16 | (rb as u32) << 5 | IP0 as u32);
                        self.a.e(0x4E00_1C00 | imm5 << 16 | (IP0 as u32) << 5 | t as u32);
                    }
                }
                let xd = self.def_f(d, t);
                self.vmov(xd, t);
                self.fin_f(d, xd);
            }
            Inst::VTbl(d, base, bidx, n) => {
                // ld1 {v4.16b - v(3 + k).16b}, [base] (k = the table's 16-byte registers; v4-v7 are
                // unallocated scratch), tbl d.16b, {v4 ..}, bidx.16b
                let rb = self.use_i(base, S1);
                let k = (n as u32).div_ceil(4).clamp(1, 4);
                let op = [0b0111u32, 0b1010, 0b0110, 0b0010][k as usize - 1];
                self.a.e(0x4C40_0000 | op << 12 | (rb as u32) << 5 | 4);
                let xi = self.use_f(bidx, FS0);
                let xd = self.def_f(d, FS1);
                self.a.e(0x4E00_0000 | (xi as u32) << 16 | (k - 1) << 13 | 4 << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            Inst::VAny(d, v) => {
                let xv = self.use_f(v, FS0);
                self.a.e(0x6EB0_A800 | (xv as u32) << 5 | FS2 as u32); // umaxv s, v.4s
                let rd = self.def_i(d, S0);
                self.a.fmov_to_gp(false, rd, FS2);
                self.cmp_imm(rd, 0);
                self.a.cset(rd, NE);
                self.fin_i(d, rd);
            }
            _ => {}
        }
    }

    /// `t = a <<|>> k; d = x op t` (t used once) as one shifted-register instruction; a constant
    /// rotate into `and` / `orr` / `eor` too (`eor d, x, a, ror #k`: add and sub have no rotated
    /// operand). None: no match.
    /// `emit` false: only whether the pair matches (the loop defers it to the next instruction).
    fn shifted_operand(&mut self, options: &relax_session::Options, sh: &Inst, next: &Inst, emit: bool) -> Option<()> {
        let (t, a, k, kind, it) = match *sh {
            Inst::IBinI(op @ (IOp::Shl | IOp::Shr), it, t, a, k)
                if (it.bits == 64 || it == U32 && !crate::stats::opt_off(options, "-a64sh32")) && (1..i64::from(it.bits)).contains(&k) => {
                    let kind = if op == IOp::Shl { 0 } else if it.signed { 2 } else { 1 };
                    (t, a, k as u32, kind, it)
                }
            Inst::IBinI(IOp::Rotl, it, t, a, k) => (t, a, rotated_operand(it, k)?, 3, it),
            _ => return None,
        };
        if self.al.uses[t.0 as usize] != 1 || isel_flags(options) & A64_FUSE == 0 {
            return None;
        }
        // The extracted field ends before any fill bits from the shift.
        let field = match *next {
            Inst::Conv(Conv::IntToInt(dst), d, x) => Some((d, x, dst.bits, dst.signed)),
            // A low mask after LSR or ASR extracts an unsigned field. Even
            // for ASR the mask must exclude every replicated sign bit.
            Inst::IBinI(IOp::And, ty, d, x, mask) if (ty.bits == 64 || ty == U32)
                && mask > 0 && (mask as u64 + 1).is_power_of_two() && !crate::stats::opt_off(options, "-armfold") => {
                let width = mask.count_ones() as u8;
                (width <= ty.bits).then_some((d, x, width, false))
            }
            _ => None,
        };
        if let Some((d, x, width, signed)) = field {
            let end = k + u32::from(width);
            if x != t || !matches!(kind, 1 | 2) || end > u32::from(it.bits) || end == k {
                return None;
            }
            if emit {
                let ra = self.use_i(a, S0);
                let rd = self.def_i(d, S0);
                if signed {
                    self.a.sbfm(rd, ra, k, end - 1);
                } else {
                    self.a.ubfm(rd, ra, k, end - 1);
                }
                self.fin_i(d, rd);
            }
            return Some(());
        }
        let (op, n, d, x) = match next {
            Inst::IBin(op @ (IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor), it, d, x, y) if *y == t && *x != t => (*op, *it, *d, *x),
            Inst::IBin(op @ (IOp::Add | IOp::And | IOp::Or | IOp::Xor), it, d, x, y) if *x == t && *y != t => (*op, *it, *d, *y),
            _ => return None,
        };
        if !rotated_width(it, n) {
            // LSR by at least 32 clears the high word. The X form must still
            // produce the zero-extended result of the original W operation.
            if it != U64 || n != U32 || kind != 1 || k < 32 || a == t {
                return None;
            }
            match op {
                IOp::And => {}
                IOp::Or | IOp::Xor if (1..=32).contains(&self.zero_above(x)) => {}
                _ => return None,
            }
        }
        if kind == 3 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) {
            return None;
        }
        let base = match op {
            IOp::Add => 0x8B00_0000u32,
            IOp::Sub => 0xCB00_0000,
            IOp::And => 0x8A00_0000,
            IOp::Or => 0xAA00_0000,
            _ => 0xCA00_0000,
        };
        if !emit {
            return Some(());
        }
        let rx = self.use_i(x, S0);
        let ra = self.use_i(a, S1);
        let rd = self.def_i(d, S0);
        // (the w form of a 32-bit pair: bit 31 clear)
        let base = if it.bits == 32 { base & !0x8000_0000 } else { base };
        self.a.e(base | kind << 22 | (ra as u32) << 16 | k << 10 | (rx as u32) << 5 | rd as u32);
        self.fin_i(d, rd);
        Some(())
    }

    /// `t = !a; d = other &|^ t` (`t` used once, 64-bit or `u32`) as `bic` / `orn` / `eon`.
    fn bit_not_op(&mut self, options: &relax_session::Options, not_inst: &Inst, next: &Inst, emit: bool) -> Option<()> {
        let Inst::INot(it, t, a) = *not_inst else { return None };
        if !(it.bits == 64 || it == U32) || a == t || self.al.uses[t.0 as usize] != 1 || isel_flags(options) & A64_FUSE == 0 {
            return None;
        }
        let Inst::IBin(op @ (IOp::And | IOp::Or | IOp::Xor), n, d, x, y) = *next else { return None };
        if !rotated_width(it, n) || (x == t) == (y == t) {
            return None;
        }
        if !emit {
            return Some(());
        }
        let other = if x == t { y } else { x };
        let base = match op {
            IOp::And => 0x8A20_0000u32, // bic
            IOp::Or => 0xAA20_0000u32,  // orn
            IOp::Xor => 0xCA20_0000u32, // eon
            _ => unreachable!(),
        };
        let base = if it.bits == 32 { base & !0x8000_0000 } else { base };
        let r_other = self.use_i(other, S0);
        let ra = self.use_i(a, S1);
        let rd = self.def_i(d, S0);
        self.a.rrr(base, rd, r_other, ra);
        self.fin_i(d, rd);
        Some(())
    }

    /// `t = a * b; d = c + t` (or `t + c`) is `madd d, a, b, c`, `d = c - t` is `msub` (64-bit, t
    /// used once; b may be an immediate without a cheaper shift form, built in ip0). None: no match.
    /// `emit` false: only whether the pair matches.
    fn mul_add(&mut self, options: &relax_session::Options, m: &Inst, next: &Inst, emit: bool) -> Option<()> {
        let (t, a, b) = match *m {
            Inst::IBin(IOp::Mul, it, t, a, b) if it.bits == 64 && a != t && b != t => (t, a, Ok(b)),
            Inst::IBinI(IOp::Mul, it, t, a, k) if it.bits == 64 && a != t && !(k > 0 && ((k & (k - 1)) == 0 || mul_shift_add(k).is_some())) => (t, a, Err(k)),
            _ => return None,
        };
        if self.al.uses[t.0 as usize] != 1 || isel_flags(options) & A64_FUSE == 0 {
            return None;
        }
        // an indexed access whose index is the product (no shift, a register base): the address
        // by madd into ip1, then [ip1 + off]
        let reg_base = |g: &Self, v: VReg| v != t && g.slot_base(v).is_none() && g.resolve_off(v, 0).0 == v;
        match *next {
            Inst::LoadX(mm, d, base, x, 0, off) if x == t && reg_base(self, base) && (off as i64).unsigned_abs() < 1 << 24 => {
                if !emit {
                    return Some(());
                }
                let rc = self.use_i(base, S0);
                let ra = self.use_i(a, S1);
                let rb = self.mul_operand(b);
                self.a.e(0x9B00_0000 | (rb as u32) << 16 | (rc as u32) << 10 | (ra as u32) << 5 | IP1 as u32);
                let (op, size) = mem_op(mm, true);
                let off = self.ip1_off(off as i64, size);
                match mm {
                    Mem::Int(..) => {
                        let rd = self.def_i(d, S0);
                        self.a.ldst(op, size, rd, IP1, off);
                        self.fin_i(d, rd);
                    }
                    _ => {
                        let xd = self.def_f(d, FS0);
                        self.a.ldst(op, size, xd, IP1, off);
                        self.fin_f(d, xd);
                    }
                }
                return Some(());
            }
            Inst::StoreX(mm, base, x, 0, off, src) if x == t && reg_base(self, base) && src != t && (off as i64).unsigned_abs() < 1 << 24 => {
                if !emit {
                    return Some(());
                }
                let (op, size) = mem_op(mm, false);
                let rs = match mm {
                    Mem::Int(..) => self.use_stored(src, S0),
                    _ => self.use_f(src, FS0),
                };
                let rc = self.use_i(base, S1);
                let ra = self.use_i(a, IP1);
                let rb = self.mul_operand(b);
                self.a.e(0x9B00_0000 | (rb as u32) << 16 | (rc as u32) << 10 | (ra as u32) << 5 | IP1 as u32);
                let off = self.ip1_off(off as i64, size);
                self.a.ldst(op, size, rs, IP1, off);
                return Some(());
            }
            _ => {}
        }
        let (sub, d, c) = match *next {
            Inst::IBin(IOp::Add, it, d, x, y) if it.bits == 64 && y == t && x != t => (false, d, x),
            Inst::IBin(IOp::Add, it, d, x, y) if it.bits == 64 && x == t && y != t => (false, d, y),
            Inst::IBin(IOp::Sub, it, d, x, y) if it.bits == 64 && y == t && x != t => (true, d, x),
            _ => return None,
        };
        if !emit {
            return Some(());
        }
        let rc = self.use_i(c, S0);
        let ra = self.use_i(a, S1);
        let rb = self.mul_operand(b);
        let rd = self.def_i(d, S0);
        // madd / msub xd, xa, xb, xc
        self.a.e(if sub { 0x9B00_8000 } else { 0x9B00_0000 } | (rb as u32) << 16 | (rc as u32) << 10 | (ra as u32) << 5 | rd as u32);
        self.fin_i(d, rd);
        Some(())
    }

    /// mul_add's second factor: its register (ip0 when spilled), or the constant built in ip0
    fn mul_operand(&mut self, b: Result<VReg, i64>) -> u8 {
        match b {
            Ok(b) => self.use_i(b, IP0),
            Err(k) => {
                self.a.mov_imm(IP0, k);
                IP0
            }
        }
    }

    /// An offset from ip1 that ldst encodes without ip1 as its offset register (else folded in)
    fn ip1_off(&mut self, off: i64, size: u32) -> i64 {
        if (off >= 0 && off % size as i64 == 0 && off / (size as i64) < 4096) || (-256..256).contains(&off) {
            off
        } else {
            self.a.add_any(IP1, IP1, off);
            0
        }
    }

    /// `t = bswap64(a); d = t >> 32` is `rev wd, wa` (the byte-reversed low word, zero-extended);
    /// `d = t >> 48` with a zero above 16 bits is `rev16 wd, wa`; `t = bitrev64(a); d = t >> 32`
    /// is `rbit wd, wa` (t used once). None: no match.
    fn narrow_bswap(&mut self, options: &relax_session::Options, sw: &Inst, next: &Inst, emit: bool) -> Option<()> {
        let (t, a, bits) = match sw {
            Inst::IBit(BitOp::Bswap, t, a) => (*t, *a, true),
            Inst::IBit(BitOp::Rev, t, a) => (*t, *a, false),
            _ => return None,
        };
        if self.al.uses[t.0 as usize] != 1 || isel_flags(options) & A64_FUSE == 0 {
            return None;
        }
        let (d, op) = match next {
            // rbit w (bit reverse of the low word)
            Inst::IBinI(IOp::Shr, it, d, x, 32) if !bits && *x == t && it.bits == 64 && !it.signed => (*d, 0x5AC0_0000u32),
            Inst::IBinI(IOp::Shr, it, d, x, 32) if bits && *x == t && it.bits == 64 && !it.signed => (*d, 0x5AC0_0800u32),
            Inst::IBinI(IOp::Shr, it, d, x, 48) if bits && *x == t && it.bits == 64 && !it.signed && (1..=16).contains(&self.zero_above(a)) => (*d, 0x5AC0_0400),
            _ => return None,
        };
        if !emit {
            return Some(());
        }
        let ra = self.use_i(a, S0);
        let rd = self.def_i(d, S0);
        self.a.e(op | (ra as u32) << 5 | rd as u32);
        self.fin_i(d, rd);
        Some(())
    }

    /// `t = round(a); d = t as int` is one convert that rounds that way (t used once): both saturate
    /// after the rounding and take NaN to 0. RELAX_OPT=-a64round: off. None: no match.
    fn round_convert(&mut self, options: &relax_session::Options, round: &Inst, next: &Inst, emit: bool) -> Option<()> {
        let (Inst::FUnary(op, w, t, a), Inst::Conv(Conv::FToInt(from, it), d, x)) = (round, next) else { return None };
        let conv = round_mode(*op)?;
        if x != t || from != w || self.al.uses[t.0 as usize] != 1 || isel_flags(options) & A64_FUSE == 0 || crate::stats::opt_off(options, "-a64round") {
            return None;
        }
        if emit {
            self.f_to_int(conv, *w, *it, *d, *a);
        }
        Some(())
    }

    /// d = s as an `it`, by the convert `op` (its signed W form): fcvt[nmpaz][su] saturate and map
    /// NaN to 0, Rust's `as` for 32 and 64 bits
    fn f_to_int(&mut self, op: u32, from64: bool, it: IntTy, d: VReg, s: VReg) {
        let xs = self.use_f(s, FS0);
        let rd = self.def_i(d, S0);
        let op = op | if from64 { DBL } else { 0 } | if it.signed { 0 } else { 0x0001_0000 } | (xs as u32) << 5 | rd as u32;
        if it.bits == 64 {
            self.a.e(op | 1 << 31);
        } else {
            // 32-bit saturating convert (W form zero-extends into X)
            self.a.e(op);
            if it.signed {
                self.a.extend(rd, rd, 32, true);
            }
            if it.bits < 32 {
                let (lo, hi): (i64, i64) = if it.signed {
                    (-(1i64 << (it.bits - 1)), (1i64 << (it.bits - 1)) - 1)
                } else {
                    (0, (1i64 << it.bits) - 1)
                };
                self.a.mov_imm(IP0, hi);
                self.a.cmp(rd, IP0);
                self.a.csel(rd, IP0, rd, if it.signed { GT } else { HI });
                if it.signed {
                    self.a.mov_imm(IP0, lo);
                    self.a.cmp(rd, IP0);
                    self.a.csel(rd, IP0, rd, LT);
                }
            }
        }
        self.fin_i(d, rd);
    }

    /// `Load a, [p + o]; Load b, [p + o +- w]` (or two stores) of the same width w (8/4-byte ints,
    /// f64/f32, 16-byte vectors; 4-byte loads zero-extending) as one ldp / stp: both values in registers (no spill
    /// windows), distinct, the loads' destinations not the base, the lower offset a multiple of w
    /// within the signed 7-bit scaled range. Instructions `ii` and `ii + 1` of block `bi`; a 16-byte
    /// pair at offset 0 whose base the block adds 32 to before `limit` does that add (post_add).
    /// None: no match.
    fn pair_access(&mut self, options: &relax_session::Options, bi: usize, ii: usize, limit: usize) -> Option<()> {
        let f = self.f;
        let (i1, i2) = (&f.blocks.insts(bi)[ii], &f.blocks.insts(bi)[ii + 1]);
        if isel_flags(options) & A64_FUSE == 0 || self.win_start.contains_key(&self.al.inst_pos(bi, ii + 1)) {
            return None;
        }
        let (load, m1, v1, b1, o1, m2, v2, b2, o2) = match (i1, i2) {
            (Inst::Load(m1, d1, b1, o1), Inst::Load(m2, d2, b2, o2)) => (true, *m1, *d1, *b1, *o1, *m2, *d2, *b2, *o2),
            (Inst::Store(m1, b1, o1, s1), Inst::Store(m2, b2, o2, s2)) => (false, *m1, *s1, *b1, *o1, *m2, *s2, *b2, *o2),
            // 16-byte vectors: ldp / stp q (Mem::F64 stands in for "float register"; the width is 16)
            (Inst::VLoad(d1, b1, o1), Inst::VLoad(d2, b2, o2)) => (true, V128_MEM, *d1, *b1, *o1, V128_MEM, *d2, *b2, *o2),
            (Inst::VStore(b1, o1, s1), Inst::VStore(b2, o2, s2)) => (false, V128_MEM, *s1, *b1, *o1, V128_MEM, *s2, *b2, *o2),
            _ => return None,
        };
        let vec = matches!(i1, Inst::VLoad(..) | Inst::VStore(..));
        // two zero stores of one width pair as `stp wzr / xzr` whatever their types
        let zeros = !load && !vec && self.zero_val(v1) && self.zero_val(v2) && mem_op(m1, false).1 == mem_op(m2, false).1;
        let fold = !crate::stats::opt_off(options, "-armfold");
        if !zeros && !pair_compatible(m1, m2, load, fold) || b1 != b2 || load && v1 == v2 {
            return None;
        }
        // (pair opcode, width, float?)
        let (op, w, fp) = match (m1, load) {
            _ if zeros => match mem_op(m1, false).1 {
                8 => (0xA900_0000u32, 8i64, false),
                4 => (0x2900_0000, 4, false),
                _ => return None,
            },
            _ if vec => (if load { 0xAD40_0000u32 } else { 0xAD00_0000 }, 16i64, true),
            (Mem::Int(8, _), true) => (0xA940_0000u32, 8i64, false),
            (Mem::Int(8, _), false) => (0xA900_0000, 8, false),
            (Mem::Int(4, false), true) => (0x2940_0000, 4, false),
            (Mem::Int(4, true), true) if fold => (0x6940_0000, 4, false), // ldpsw
            (Mem::Int(4, _), false) => (0x2900_0000, 4, false),
            (Mem::F64, true) => (0x6D40_0000, 8, true),
            (Mem::F64, false) => (0x6D00_0000, 8, true),
            (Mem::F32, true) => (0x2D40_0000, 4, true),
            (Mem::F32, false) => (0x2D00_0000, 4, true),
            _ => return None,
        };
        if load && (v1 == b1 || v2 == b1) {
            return None;
        }
        let (base, off1) = self.resolve_off(b1, o1 as i64);
        let (base2, off2) = self.resolve_off(b2, o2 as i64);
        if base != base2 {
            return None;
        }
        let (lo_v, hi_v, lo) = if off2 == off1 + w {
            (v1, v2, off1)
        } else if off1 == off2 + w {
            (v2, v1, off2)
        } else {
            return None;
        };
        let rb = match self.slot_base(base) {
            Some(so) => {
                let o = so + lo;
                if o % w != 0 || !(-64 * w..=63 * w).contains(&o) {
                    return None;
                }
                (SP, o)
            }
            None => match self.al.loc[base.0 as usize] {
                Loc::Reg(r) if lo % w == 0 && (-64 * w..=63 * w).contains(&lo) => (r, lo),
                _ => return None,
            },
        };
        let reg_of = |s: &Self, v: VReg| match (s.al.loc[v.0 as usize], fp) {
            _ if zeros => Some(ZR),
            // an integer zero store: zr (its register may not even hold it here)
            (_, false) if !load && s.zero_val(v) => Some(ZR),
            (Loc::Reg(r), false) | (Loc::Flt(r), true) => Some(r),
            _ => None,
        };
        let (t1, t2) = (reg_of(self, lo_v)?, reg_of(self, hi_v)?);
        if load && t1 == t2 {
            return None;
        }
        if vec { self.used_features |= IrFeature::SimdV256.bit(); }
        if vec && rb.0 != SP && rb.1 == 0 {
            if let Some(k) = self.post_add(options, bi, ii, limit, base, rb.0) {
                self.post_skip.push(k);
                self.a.pair_q_post(load, t1, t2, rb.0);
                return Some(());
            }
        }
        let imm = ((rb.1 / w) as u32) & 0x7f;
        self.a.e(op | imm << 15 | (t2 as u32) << 10 | (rb.0 as u32) << 5 | t1 as u32);
        Some(())
    }

    /// The add of 32 to a 16-byte pair's base `base` (in register r) later in block `bi`, before
    /// `limit`: `IBinI(Add, 64-bit, d, base, 32)` with d in r, so `ldp / stp q t1, t2, [r], #32`
    /// does it. Between the pair and the add only value instructions and plain accesses, none
    /// reading or defining base, a value rematerialised off it or a vreg in r (nor a window loading
    /// one, the add's own included: r already holds base + 32 there); the add is not the block's
    /// overflow-checked one nor the second of a fused pair. RELAX_OPT=-a64post: off.
    fn post_add(&self, options: &relax_session::Options, bi: usize, ii: usize, limit: usize, base: VReg, r: u8) -> Option<usize> {
        if crate::stats::opt_off(options, "-a64post") {
            return None;
        }
        let b = self.f.blocks.at(bi);
        let in_r = |v: VReg| self.al.loc[v.0 as usize] == Loc::Reg(r) || self.resolve_off(v, 0).0 == base;
        for k in ii + 2..limit {
            for w in self.win_start.span(self.al.inst_pos(bi, k)) {
                let (v, wr) = *self.win_start.item(w);
                if wr == r || in_r(VReg(v)) {
                    return None;
                }
            }
            let inst = &b.insts[k];
            if let Inst::IBinI(IOp::Add, it, d, src, 32) = *inst {
                if it.bits == 64 && self.al.loc[d.0 as usize] == Loc::Reg(r) && self.resolve_off(src, 0) == (base, 0) {
                    let ovf = self.ovf_op.is_some() && k + 1 == limit;
                    return (!ovf && !arm64_defers(&self.f.ops, b, k - 1, &self.al.uses)).then_some(k);
                }
            }
            if !vpair_crosses(inst, true) && !matches!(inst, Inst::Store(..) | Inst::StoreX(..) | Inst::VStore(..) | Inst::VStoreX(..)) {
                return None;
            }
            let mut near = false;
            regalloc::for_uses(&self.f.ops, inst, |u| near |= in_r(u));
            regalloc::for_defs(&self.f.ops, inst, |d| near |= in_r(d));
            if near {
                return None;
            }
        }
        None
    }

    /// Instructions `ii..` that store zero (zero_val) off one base (after resolve_off), with no
    /// region window starting among them: when there are at least three, their byte ranges are
    /// stored with the widest zr stores (stp xzr, xzr per 16 bytes; a zeroed struct's 4-byte
    /// fields were one `str wzr` each, its vectors a movi + str q) and the count is returned.
    fn zero_run(&mut self, bi: usize, ii: usize, limit: usize) -> usize {
        let b = self.f.blocks.at(bi);
        let zero = |s: &Self, v: VReg| s.zero_val(v) || s.al.loc[v.0 as usize] == Loc::None && matches!(s.al.remat[v.0 as usize], Remat::Const(0) | Remat::FConst(0, _) | Remat::VConst(0));
        let mut root: Option<VReg> = None;
        let mut spans: Vec<(i64, i64)> = Vec::new();
        let mut k = ii;
        while k < limit {
            let (base, off, size) = match b.insts[k] {
                Inst::Store(m, base, off, v) if zero(self, v) => (base, off as i64, mem_op(m, false).1 as i64),
                Inst::VStore(base, off, v) if zero(self, v) => (base, off as i64, 16),
                _ => break,
            };
            if k > ii && self.win_start.contains_key(&self.al.inst_pos(bi, k)) {
                break;
            }
            let (r, o) = self.resolve_off(base, off);
            if root.is_some_and(|x| x != r) {
                break;
            }
            root = Some(r);
            spans.push((o, o + size));
            k += 1;
        }
        if k - ii < 3 {
            return 0;
        }
        let root = root.unwrap();
        let (rb, add) = match self.slot_base(root) {
            Some(so) => (SP, so),
            None => (self.use_i(root, S1), 0),
        };
        spans.sort();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (lo, hi) in spans {
            match merged.last_mut() {
                Some(m) if lo <= m.1 => m.1 = m.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        for (lo, hi) in merged {
            let (mut p, e) = (lo + add, hi + add);
            while p < e {
                let left = e - p;
                if left >= 16 && p % 8 == 0 && (-512..=504).contains(&p) {
                    self.a.stp(false, ZR, ZR, rb, p as i32);
                    p += 16;
                } else if left >= 8 && p % 8 == 0 {
                    self.a.ldst(STRX, 8, ZR, rb, p);
                    p += 8;
                } else if left >= 8 && p % 4 == 0 && (-256..=252).contains(&p) {
                    self.a.e(0x2900_0000 | (((p / 4) as u32) & 0x7f) << 15 | (ZR as u32) << 10 | (rb as u32) << 5 | ZR as u32);
                    p += 8;
                } else if left >= 4 && p % 4 == 0 {
                    self.a.ldst(STRW, 4, ZR, rb, p);
                    p += 4;
                } else if left >= 2 && p % 2 == 0 {
                    self.a.ldst(STRH, 2, ZR, rb, p);
                    p += 2;
                } else {
                    self.a.ldst(STRB, 1, ZR, rb, p);
                    p += 1;
                }
            }
        }
        k - ii
    }

    /// v was written: the select chain no longer holds its bool (when v is it) nor its compare (when
    /// v is an operand): later selects on them read another value.
    fn sel_written(&mut self, v: VReg) {
        if let Some((b, c, cc)) = self.sel_chain {
            let b = b.filter(|b| *b != v);
            let c = c.filter(|c| !c.reads(v));
            self.sel_chain = if b.is_none() && c.is_none() { None } else { Some((b, c, cc)) };
        }
    }

    /// Sets the flags for a fused compare and returns the condition for "true".
    fn cmp_flags(&mut self, c: Cmp) -> u8 {
        match c {
            Cmp::R(c, signed, a, b) => {
                let ra = self.use_i(a, S0);
                let rb = self.use_i(b, S1);
                self.a.cmp(ra, rb);
                icc(c, signed)
            }
            Cmp::K(c, signed, a, v) => self.cmp_const(c, signed, a, v),
            Cmp::F(c, f64_, a, b) => fcc(self.fcmp_v(c, f64_, a, b)),
            Cmp::O(op, it, a, b) => {
                // adds / subs to the zero register (cmn / cmp) at the op's width: V is its overflow
                let ra = self.use_i(a, S0);
                let rb = self.use_i(b, S1);
                let base = match (op, it.bits == 64) {
                    (IOp::Add, true) => 0xAB00_001F,
                    (IOp::Add, false) => 0x2B00_001F,
                    (IOp::Sub, true) => 0xEB00_001F,
                    (IOp::Sub, false) => 0x6B00_001F,
                    _ => unreachable!("arm64 overflow branches are adds and subs (overflows_into_branches without mul)"),
                };
                self.a.e(base | (rb as u32) << 16 | (ra as u32) << 5);
                VS
            }
        }
    }

    /// fcmp a, b for `a c b`; against a register-less +0.0 (either side) the zero form (`fcmp s,
    /// #0.0`, no `fmov d31, xzr`). Returns the condition on the flags (swapped with the operands:
    /// a < b == b > a, also for unordered operands).
    fn fcmp_v(&mut self, c: Cond, f64_: bool, a: VReg, b: VReg) -> Cond {
        let zero = |g: &Self, v: VReg| g.zero_cmp(v) || (g.al.loc[v.0 as usize] == Loc::None && matches!(g.al.remat[v.0 as usize], Remat::FConst(0, _)));
        let (x, c) = if zero(self, b) {
            (a, c)
        } else if zero(self, a) {
            (b, match c {
                Cond::Lt => Cond::Gt,
                Cond::Le => Cond::Ge,
                Cond::Gt => Cond::Lt,
                Cond::Ge => Cond::Le,
                c => c,
            })
        } else {
            let xa = self.use_f(a, FS0);
            let xb = self.use_f(b, FS1);
            self.a.fcmp(f64_, xa, xb);
            return c;
        };
        let xx = if self.zero_cmp(x) {
            // both sides the unbuilt +0.0
            self.fconst_into(FS0, 0, f64_);
            FS0
        } else {
            self.use_f(x, FS0)
        };
        self.a.e(0x1E20_2008 | if f64_ { DBL } else { 0 } | (xx as u32) << 5);
        c
    }

    /// Sets the flags for `a c v` and returns the condition for "true".
    fn cmp_const(&mut self, c: Cond, signed: bool, a: VReg, v: i64) -> u8 {
        let ra = self.use_i(a, S0);
        // the last u32 values (`!0`, a niche) against a register that holds a u32: cmn wn, #2^32 - v
        if (0xffff_f001..=0xffff_ffff).contains(&v) && (1..=32).contains(&self.zero_above(a)) {
            self.a.e(0x3100_001F | (((1i64 << 32) - v) as u32) << 10 | (ra as u32) << 5);
            return icc(c, false);
        }
        let (c, v) = below_page(c, v);
        self.cmp_imm(ra, v);
        icc(c, signed)
    }

    fn cmp_imm(&mut self, ra: u8, v: i64) {
        if (0..4096).contains(&v) {
            // cmp xn, #imm (subs xzr)
            self.a.e(0xF100_001F | (v as u32) << 10 | (ra as u32) << 5);
        } else if (-4095..0).contains(&v) {
            // cmn xn, #-imm
            self.a.e(0xB100_001F | ((-v) as u32) << 10 | (ra as u32) << 5);
        } else if imm_page(v) {
            // cmp / cmn xn, #imm, lsl 12
            self.a.e(if v < 0 { 0xB140_001F } else { 0xF140_001F } | (v.unsigned_abs() >> 12 << 10) as u32 | (ra as u32) << 5);
        } else {
            self.a.mov_imm(S1, v);
            self.a.cmp(ra, S1);
        }
    }

    fn block_has_setup(&self, bi: usize) -> bool {
        let (bs, tp) = (self.al.block_start[bi], self.al.block_end[bi] - 1);
        self.dom_read.get(bi) == Some(&true) || self.win_start.contains_key(&tp)
            || self.al.exit_stores.contains_key(&bs) || self.al.exit_stores.contains_key(&tp) || self.al.entry_saves.contains_key(&tp)
    }

    /// Two tests of the same word for equality with either constant. The
    /// second block must contribute nothing but the test on its only edge.
    fn compare_pairs(&self, order: &mut Vec<(u32, u8)>) -> Vec<(usize, ComparePair)> {
        let test = |b: BlockRef| match b.term {
            Term::BranchCmp(c, t, e) => match self.f.ops.cmp(c) {
                Cmp::K(Cond::Eq, _, x, k) => Some((x, k, t, e)),
                Cmp::K(Cond::Ne, _, x, k) => Some((x, k, e, t)),
                _ => None,
            },
            _ => None,
        };
        let mut pairs = Vec::new();
        let mut entries = Vec::new();
        for &(head, _) in order.iter() {
            let bi = head as usize;
            let Some((x, a, hit, mid)) = test(self.f.blocks.at(bi)) else { continue };
            if mid <= head || mid == hit { continue; }
            let m = mid as usize;
            let b = self.f.blocks.at(m);
            let Some((y, z, same, miss)) = test(b) else { continue };
            if !b.insts.is_empty() || x != y || hit != same || hit == miss || a == z { continue; }
            // CCMP has a five-bit immediate. Leave zero tests to CBZ and
            // masked tests to TST / TBZ.
            let (first, second) = if a < z { (z, a) } else { (a, z) };
            if !(1..32).contains(&second) || first > 4095 { continue; }
            if self.late.state.get(bi) != self.late.state.get(m)
                || self.late.state.get(m).is_some_and(|s| !matches!(*s, late::BARE | late::FRAMED))
                || self.block_has_setup(m) { continue; }
            if entries.is_empty() {
                entries = crate::switch::entry_counts(self.f);
            }
            if entries[bi] == u32::MAX || entries[m] != 1 { continue; }
            entries[m] = u32::MAX;
            pairs.push((bi, ComparePair { x, first, second: second as u8, hit, miss }));
        }
        if !pairs.is_empty() {
            order.retain(|&(b, _)| entries[b as usize] != u32::MAX);
        }
        pairs
    }

    /// Resolve jump chains whose instructions and allocation events emit no code.
    fn thru_blocks(&mut self, options: &relax_session::Options, reach: &[bool]) {
        if crate::stats::opt_off(options, "-a64thru") {
            return;
        }
        let mut step: Vec<u32> = (0..self.f.blocks.len() as u32).collect();
        let mut any = false;
        for (bi, b) in self.f.blocks.iter().enumerate().skip(1) {
            let Term::Jump(t) = b.term else { continue };
            if !reach[bi] || t as usize == bi || self.block_has_setup(bi) {
                continue;
            }
            if b.insts.iter().enumerate().all(|(ii, i)| {
                !self.win_start.contains_key(&self.al.inst_pos(bi, ii)) && match *i {
                    Inst::Mov(d, s) => {
                        let loc = self.al.loc[d.0 as usize];
                        loc == self.al.loc[s.0 as usize] && matches!(loc, Loc::Reg(_) | Loc::Flt(_) | Loc::Stack(_))
                    }
                    Inst::Iconst(d, _) | Inst::Fconst(d, ..) | Inst::VConst(d, _) => self.al.loc[d.0 as usize] == Loc::None,
                    _ => false,
                }
            }) {
                step[bi] = t;
                any = true;
            }
        }
        if !any {
            return;
        }
        self.thru.clear();
        self.thru.extend((0..step.len() as u32).map(|mut b| {
            for _ in 0..8 {
                let t = step[b as usize];
                if t == b { break; }
                b = t;
            }
            b
        }));
    }

    fn thru(&self, b: u32) -> u32 {
        self.thru.get(b as usize).copied().unwrap_or(b)
    }

    /// Block b as a branch target of the code being emitted, and where such a target is placed.
    fn from_here(&self, b: u32) -> u32 {
        if self.framed { b } else { b | late::FROM_BARE }
    }
    fn placed(&self, t: u32) -> usize {
        if t & late::FROM_BARE != 0 { self.bare_pos[(t & !late::FROM_BARE) as usize] } else { self.block_pos[t as usize] }
    }

    /// A conditional branch to a block: short (imm19), or in long mode the inverted condition
    /// skipping a `b` to the block.
    fn cond_branch(&mut self, c: CondBr, target: u32) {
        let target = self.thru(target);
        if !self.long {
            let p = match c {
                CondBr::B(cc) => self.a.bcond(cc),
                CondBr::Z(r) => self.a.cbz(r),
                CondBr::Nz(r) => self.a.cbnz(r),
                CondBr::Tz(r, bit) => self.a.tbz(false, r, bit),
                CondBr::Tnz(r, bit) => self.a.tbz(true, r, bit),
            };
            self.fixups.push((p, self.from_here(target)));
            return;
        }
        let skip = match c {
            CondBr::B(cc) => self.a.bcond(cc ^ 1),
            CondBr::Z(r) => self.a.cbnz(r),
            CondBr::Nz(r) => self.a.cbz(r),
            CondBr::Tz(..) | CondBr::Tnz(..) => unreachable!("tbz is not used in long mode"),
        };
        let p = self.a.b();
        self.fixups.push((p, self.from_here(target)));
        let here = self.a.pos();
        self.a.patch(skip, here);
    }

    /// A two-way branch: `yes` branches when the condition holds (to `tt`), `no` when it does not
    /// (to `ff`). A target that is the next block falls through. When neither is, the conditional
    /// branch takes the loop's back edge (a target laid out at or before this block) and the
    /// unconditional one the other: one taken branch per iteration instead of a not-taken b.cond
    /// plus a taken b.
    fn branch_pair(&mut self, yes: CondBr, no: CondBr, tt: u32, ff: u32, bi: usize) {
        let next = self.thru(self.next_block[bi]);
        let (yes_target, no_target) = (self.thru(tt), self.thru(ff));
        // neither falls through: the conditional branch goes where the code goes more often (a
        // taken b.cond is one instruction, a not-taken one plus the b two). That is the back
        // edge, and of two targets laid out before the nearer one (the innermost loop's header;
        // an exit placed before the loop is further back). (RELAX_OPT=-a64backedge: off, A/B)
        let on = !crate::stats::opt_env_off("-a64backedge");
        let back = |b: u32| b as usize <= bi;
        let (ct, cf) = (self.f.blocks.count(yes_target as usize), self.f.blocks.count(no_target as usize));
        let ff_cond = on && if self.counted { ct >= 0.0 && cf >= 0.0 && cf > ct } else { back(no_target) && (!back(yes_target) || no_target > yes_target) };
        if yes_target == next || no_target != next && ff_cond {
            self.cond_branch(no, ff);
            self.jump_to(tt, bi);
        } else {
            self.cond_branch(yes, tt);
            self.jump_to(ff, bi);
        }
    }

    fn jump_to(&mut self, target: u32, bi: usize) {
        let target = self.thru(target);
        if self.thru(self.next_block[bi]) != target {
            let p = self.a.b();
            self.fixups.push((p, self.from_here(target)));
        }
    }

    /// Saves (prologue) or restores the used callee-saved registers at [fp - 8k], k = 1.. (ints
    /// first, then floats: the unwinder's layout), two per stp / ldp where the classes match. All but
    /// the last `but` of them.
    fn callee_saves(&mut self, save: bool, but: usize) {
        let mut regs: Vec<(bool, u8)> = self.al.used_callee_int.iter().map(|r| (false, *r)).collect();
        regs.extend(self.al.used_callee_flt.iter().map(|x| (true, *x)));
        regs.truncate(regs.len() - but);
        let mut k = 0usize;
        while k < regs.len() {
            let (fp, r) = regs[k];
            if k + 1 < regs.len() && regs[k + 1].0 == fp {
                // [fp - 8(k+2)] holds regs[k+1], [fp - 8(k+1)] regs[k]
                let off = -8 * (k as i32 + 2);
                if save {
                    self.a.stp(fp, regs[k + 1].1, r, FP, off);
                } else {
                    self.a.ldp(fp, regs[k + 1].1, r, FP, off);
                }
                k += 2;
            } else {
                let op = match (fp, save) {
                    (false, true) => STRX,
                    (false, false) => LDRX,
                    (true, true) => STRD,
                    (true, false) => LDRD,
                };
                self.a.ldst(op, 8, r, FP, -8 * (k as i64 + 1));
                k += 1;
            }
        }
    }

    /// The registers at the bottom of a frame that holds pairs of saved integer registers and
    /// nothing else: their stp / ldp moves sp as well (pre- / post-indexed).
    fn saves_only(&self) -> Option<(u8, u8)> {
        let ints = &self.al.used_callee_int;
        let whole = self.frame == self.saved && self.realign.is_empty() && self.al.used_callee_flt.is_empty() && ints.len() % 2 == 0;
        // (at most ten registers: in the pre-index's range)
        whole.then(|| ints.last_chunk().map(|&[hi, lo]| (lo, hi))).flatten()
    }

    /// Block bi's way out: a cold one branches to a long one emitted before it
    /// (RELAX_OPT=-oneexit: each return has its own).
    fn epilogue(&mut self, bi: usize) {
        if let (true, true, Some(at)) = (self.framed, crate::frame::cold_return(self.freq, bi), self.exit) {
            let p = self.a.b();
            self.a.patch(p, at);
            return;
        }
        let at = self.a.pos();
        self.frame_exit();
        self.a.ret();
        if self.framed && self.one_exit && self.a.pos() - at >= EXIT_SHARE_MIN {
            self.exit = Some(at);
        }
    }

    /// The prologue up to the parameters: the frame record, the frame, the callee-saved registers
    /// and the aligned storages' addresses.
    fn make_frame(&mut self) {
        self.a.stp_pre(FP, LR, SP, -16);
        self.a.mov_sp(FP, SP);
        if let Some((lo, hi)) = self.saves_only() {
            // (sp moves first: a signal may write below it)
            self.a.stp_pre(lo, hi, SP, -self.frame as i32);
            self.callee_saves(true, 2);
            return;
        }
        self.stack_probe(self.frame);
        self.a.add_any(SP, SP, -self.frame);
        self.callee_saves(true, 0);
        // (ip0: no argument; ldst's far offsets take ip1)
        for (start, align, cell) in self.realign.clone() {
            let k = align.trailing_zeros();
            self.a.add_any(IP0, SP, start + align as i64 - 1);
            self.a.ubfm(IP0, IP0, k, 63);
            self.a.ubfm(IP0, IP0, 64 - k, 63 - k);
            self.a.ldst(STRX, 8, IP0, SP, cell);
        }
    }

    /// The epilogue up to its `ret`: callee-saved registers back, the frame record popped (code
    /// that runs without the frame has neither).
    fn frame_exit(&mut self) {
        if self.framed {
            if let Some((lo, hi)) = self.saves_only() {
                self.callee_saves(false, 2);
                self.a.ldp_post(lo, hi, SP, self.frame as i32);
            } else {
                self.callee_saves(false, 0);
                self.a.mov_sp(SP, FP);
            }
            self.a.ldp_post(FP, LR, SP, 16);
        }
    }

    /// A sibling call (tail::sibling_calls): the arguments into the callee's registers, this
    /// frame gone (lr = this function's return address), then `b` / `br x16`.
    fn tail_call(&mut self, c: Callee, args: &[VReg]) {
        self.used_features |= IrFeature::TailCall.bit();
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
            let r = self.use_i(v, IP0);
            self.a.mov(IP0, r);
        }
        let mut mv = Vec::new();
        match c {
            Callee::CFn(_, sig) | Callee::CIndirect(_, sig) => {
                let sig = self.f.ops.csig(sig);
                let plan = cabi::plan(sig, sig.conv.target());
                for (k, ap) in plan.args.iter().enumerate() {
                    match ap {
                        ArgPlan::Scalar(PLoc::Int(r), _) => mv.push((MLoc::R(*r), self.mloc(args[k]))),
                        ArgPlan::Scalar(PLoc::Flt(x), _) => mv.push((MLoc::F(*x), self.mloc(args[k]))),
                        _ => unreachable!("tail call with a memory argument"),
                    }
                }
            }
            _ => {
                let (mut ni, mut nf) = (0u8, 0u8);
                for a in args {
                    if self.cls(*a) == Cls::I {
                        mv.push((MLoc::R(ni), self.mloc(*a)));
                        ni += 1;
                    } else {
                        mv.push((MLoc::F(nf), self.mloc(*a)));
                        nf += 1;
                    }
                }
            }
        }
        self.moves(&mv);
        self.frame_exit();
        match c {
            // through the callee's body word (`bypass`)
            Callee::Fn(id) if self.bypass_here => match self.dispatch {
                Dispatch::Legacy => {
                    self.ldr_reloc(IP0, Reloc::Body(id));
                    self.a.ldst(LDRX, 8, IP0, IP0, 0);
                    self.a.br(IP0);
                }
                Dispatch::Immutable(sync) => {
                    self.ldr_reloc(IP1, Reloc::Body(id));
                    self.a.dispatch_word(sync, false);
                }
            },
            Callee::Fn(id) | Callee::CFn(id, _) => {
                let at = self.a.pos();
                self.a.e(0x1400_0000);
                self.relocs.push(RelocAt { at: (at * 4) as u32, kind: RelocKind::A64Branch26, target: Reloc::Call(id) });
            }
            _ => self.a.br(IP0),
        }
    }

    fn term(&mut self, options: &relax_session::Options, t: &Term, bi: usize, fused: Option<Cmp>) {
        match t {
            Term::Jump(target) => self.jump_to(*target, bi),
            Term::Branch(_, tt, ff) | Term::BranchCmp(_, tt, ff) => {
                if self.thru(*tt) == self.thru(*ff) && !crate::stats::opt_off(options, "-joinbr") {
                    self.jump_to(*tt, bi);
                    return;
                }
                if let Some((src, mask)) = self.test_fuse.take() {
                    // and with a bitmask immediate, compared with zero (or branched on directly:
                    // `!= 0`): tst + b.cond
                    let cnd = match fused {
                        Some(Cmp::K(c, ..)) => c,
                        _ => Cond::Ne,
                    };
                    let rs = self.use_i(src, S0);
                    if self.tbz && (mask as u64).is_power_of_two() {
                        // one bit: tbz / tbnz (branch to tt when the bit is zero == Eq)
                        let bit = (mask as u64).trailing_zeros();
                        let zero_to_tt = cnd == Cond::Eq;
                        let (yes, no) = if zero_to_tt { (CondBr::Tz(rs, bit), CondBr::Tnz(rs, bit)) } else { (CondBr::Tnz(rs, bit), CondBr::Tz(rs, bit)) };
                        self.branch_pair(yes, no, *tt, *ff, bi);
                        return;
                    }
                    let (nn, immr, imms) = bitmask_imm(mask as u64).unwrap();
                    // ANDS xzr, xs, #mask
                    self.a.e(0xF200_001F | nn << 22 | immr << 16 | imms << 10 | (rs as u32) << 5);
                    let cc = if cnd == Cond::Eq { EQ } else { NE };
                    self.branch_pair(CondBr::B(cc), CondBr::B(cc ^ 1), *tt, *ff, bi);
                    return;
                }
                match fused {
                    // the checked op just made for its value set them (ovf_op), and only
                    // flag-neutral code came after it
                    Some(cmp @ Cmp::O(..)) if self.ovf_flags == Some(cmp) && self.a.flags_kept() => {
                        self.branch_pair(CondBr::B(VS), CondBr::B(VS ^ 1), *tt, *ff, bi);
                    }
                    // the flags of the compare the selects right before read
                    Some(cmp) if self.sel_chain.is_some_and(|(_, c0, _)| c0 == Some(cmp)) => {
                        let cc = self.sel_chain.map_or(NE, |(_, _, cc)| cc);
                        self.branch_pair(CondBr::B(cc), CondBr::B(cc ^ 1), *tt, *ff, bi);
                    }
                    // Signed comparisons that depend only on the sign bit.
                    Some(Cmp::K(c @ (Cond::Lt | Cond::Ge), true, a, 0) | Cmp::K(c @ (Cond::Le | Cond::Gt), true, a, -1))
                        if self.tbz && !crate::stats::opt_off(options, "-armfold") => {
                        let r = self.use_i(a, S0);
                        let (neg, pos) = (CondBr::Tnz(r, 63), CondBr::Tz(r, 63));
                        let (yes, no) = if matches!(c, Cond::Lt | Cond::Le) { (neg, pos) } else { (pos, neg) };
                        self.branch_pair(yes, no, *tt, *ff, bi);
                    }
                    // compare with zero for (in)equality: cbz / cbnz, no flags
                    Some(Cmp::K(cnd @ (Cond::Eq | Cond::Ne), _, a, 0)) => {
                        let r = self.use_i(a, S0);
                        // branch to tt when (r == 0) == (cnd == Eq)
                        let zero_to_tt = cnd == Cond::Eq;
                        let (yes, no) = if zero_to_tt { (CondBr::Z(r), CondBr::Nz(r)) } else { (CondBr::Nz(r), CondBr::Z(r)) };
                        self.branch_pair(yes, no, *tt, *ff, bi);
                    }
                    Some(cmp) => {
                        let cc = self.cmp_flags(cmp);
                        // the condition codes come in true/false pairs: cc ^ 1 negates
                        self.branch_pair(CondBr::B(cc), CondBr::B(cc ^ 1), *tt, *ff, bi);
                    }
                    None => {
                        let Term::Branch(c, ..) = t else { unreachable!("a BranchCmp carries its compare") };
                        let r = self.use_i(*c, S0);
                        self.branch_pair(CondBr::Nz(r), CondBr::Z(r), *tt, *ff, bi);
                    }
                }
            }
            Term::Switch(x, tab) => {
                // idx = x - min; if idx >u len - 1 { default }; br table[idx]
                let tab = self.f.ops.switch(*tab);
                let r = self.use_i(*x, S0);
                let idx = if tab.min == 0 {
                    r
                } else if (1..4096).contains(&tab.min) {
                    self.a.sub_imm(IP0, r, tab.min as u32);
                    IP0
                } else {
                    self.a.mov_imm(IP0, tab.min);
                    self.a.rrr(0xCB00_0000, IP0, r, IP0); // sub x16, r, x16
                    IP0
                };
                // unless every way in bounds it (switch_in_range)
                if !self.switch_in_range.get(bi).copied().unwrap_or(false) {
                    self.cmp_imm(idx, tab.targets.len() as i64 - 1);
                    self.cond_branch(CondBr::B(HI), tab.default);
                }
                self.a.e(0x1000_0000 | (4 << 5) | IP1 as u32); // adr x17, .+16
                self.a.e(0xB8A0_7800 | (idx as u32) << 16 | (IP1 as u32) << 5 | IP0 as u32); // ldrsw x16, [x17, idx, lsl #2]
                self.a.rrr(0x8B00_0000, IP1, IP1, IP0); // add x17, x17, x16
                self.a.e(0xD61F_0000 | (IP1 as u32) << 5); // br x17
                let start = self.a.pos();
                for &t in &tab.targets {
                    let at = self.a.pos();
                    self.a.e(0);
                    self.jt_fix.push((at, start, self.from_here(self.thru(t))));
                }
            }
            any_ret!() => {
                let vals = self.f.ops.as_ret(t).unwrap();
                self.c_ret_parts();
                let mut mv = Vec::new();
                let mut ni = 0u8;
                let mut nf = 0u8;
                for v in vals {
                    if self.cls(*v) == Cls::I {
                        mv.push((MLoc::R(ni), self.mloc(*v)));
                        ni += 1;
                    } else {
                        mv.push((MLoc::F(nf), self.mloc(*v)));
                        nf += 1;
                    }
                }
                self.moves(&mv);
                self.epilogue(bi);
            }
            // a call that never returns needs no trap behind it, as LLVM has none, but its return
            // address must be this function's (a body's last block keeps the trap)
            Term::Unreachable => {
                let gone = matches!(self.f.blocks.insts(bi).last().and_then(|i| self.f.ops.as_call(i)), Some(CallRef { callee: c, .. }) if !matches!(c, Callee::Asm(_) | Callee::Part(_)));
                if !(gone && self.trap_free && self.next_block[bi] != u32::MAX) {
                    self.a.udf();
                }
            }
            Term::Invoke(normal, unwind) => {
                // the call was the block's last instruction: unwinding returns to a landing
                // stub (see gen) that reloads what the call's normal path reloads
                self.pads.push((self.last_call_ret, self.al.saves.span(self.cur_pos), *unwind));
                self.jump_to(*normal, bi);
            }
            Term::Resume => {
                self.call_far(Reloc::Resume);
                self.a.udf();
            }
        }
    }

    fn inst(&mut self, options: &relax_session::Options, i: &Inst) {
        match i {
            // recomputed at each use (Alloc::remat)
            Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::Mov(d, _) | Inst::IBinI(IOp::Add, _, d, _, _) if self.al.remat[d.0 as usize].is_some() => {}
            // pure values nothing reads (a constant whose only use became an immediate form, a
            // copy into a dead variable): not built (a hoisted 64-bit mask was 4 instructions)
            Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::VConst(d, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::Mov(d, _) | Inst::IBinI(_, _, d, _, _) | Inst::Conv(Conv::IntToInt(_), d, _)
                if self.al.uses[d.0 as usize] == 0 => {}
            Inst::Iconst(d, v) => {
                // (a spilled zero no window holds: the zero register straight into its slot)
                let r = match self.def_i(*d, S0) {
                    S0 if *v == 0 && matches!(self.al.loc[d.0 as usize], Loc::Stack(_)) => {
                        self.fin_i(*d, ZR);
                        return;
                    }
                    r => r,
                };
                self.a.mov_imm(r, *v);
                self.fin_i(*d, r);
            }
            // a +0.0 only compares read: they use the zero form (fcmp_v)
            Inst::Fconst(d, ..) if self.zero_cmp(*d) => {}
            Inst::Fconst(d, bits, f64_) => {
                let x = self.def_f(*d, FS0);
                self.fconst_into(x, *bits, *f64_);
                self.fin_f(*d, x);
            }
            // pieces of one split value sharing a slot
            Inst::Mov(d, s) if matches!(self.al.loc[d.0 as usize], Loc::Stack(_)) && self.al.loc[d.0 as usize] == self.al.loc[s.0 as usize] => {}
            Inst::Mov(d, s) => {
                // (a spilled source a window holds here is read from the window's register: use_i)
                if self.cls(*d) == Cls::I && self.win_reg(*s).is_none() && !self.al.copy_reg.contains_key(&(self.cur_pos, s.0)) && matches!((self.al.loc[d.0 as usize], self.al.loc[s.0 as usize]), (Loc::Stack(_), Loc::Reg(_)) | (Loc::Reg(_), Loc::Stack(_))) {
                    // straight between a register and a spill slot
                    match (self.al.loc[d.0 as usize], self.al.loc[s.0 as usize]) {
                        (Loc::Stack(o), Loc::Reg(r)) => {
                            if !self.al.store_skip.contains(&(self.cur_pos, d.0)) {
                                let off = self.spill_sp(o);
                                self.a.ldst(STRX, 8, r, SP, off);
                            }
                            self.def_win_copy(*d, r);
                        }
                        (Loc::Reg(r), Loc::Stack(o)) => {
                            let off = self.spill_sp(o);
                            self.a.ldst(LDRX, 8, r, SP, off);
                        }
                        _ => {}
                    }
                } else if self.cls(*d) == Cls::I {
                    let rs = self.use_i(*s, S0);
                    let rd = self.def_i(*d, S0);
                    self.a.mov(rd, rs);
                    self.fin_i(*d, rd);
                } else {
                    // a spilled source loads straight into d's register; a spilled d stores
                    // straight from s's (no move through the scratch)
                    let xd = self.def_f(*d, FS0);
                    let xs = self.use_f(*s, xd);
                    if matches!(self.al.loc[d.0 as usize], Loc::Stack(_)) {
                        self.fin_f(*d, xs);
                    } else {
                        if self.cls(*d) == Cls::V128 {
                            self.vmov(xd, xs);
                        } else {
                            self.a.fmov(xd, xs);
                        }
                        self.fin_f(*d, xd);
                    }
                }
            }
            Inst::IBin(op, it, d, a, b) => {
                let ra = self.use_i(*a, S0);
                let rb = self.use_i(*b, S1);
                let rd = self.def_i(*d, S0);
                let ext = !self.low_only(*d) && !(*op == IOp::Shr && self.holds_extended(*a, *it));
                if std::mem::take(&mut self.ovf_form) {
                    // the block's branch reads this op's overflow (ovf_op): adds / subs at the
                    // type's width (an i32's W form, extended after: sxtw keeps the flags)
                    let base = match (op, it.bits == 64) {
                        (IOp::Add, true) => 0xAB00_0000,
                        (IOp::Add, false) => 0x2B00_0000,
                        (IOp::Sub, true) => 0xEB00_0000,
                        (IOp::Sub, false) => 0x6B00_0000,
                        _ => unreachable!("arm64 overflow branches are adds and subs"),
                    };
                    self.a.rrr(base, rd, ra, rb);
                    self.a.mark_flags();
                    self.ovf_flags = self.ovf_op;
                    if *it == I32 && ext {
                        self.a.extend(rd, rd, it.bits, it.signed);
                    }
                } else {
                    self.ibin_rr(*op, *it, rd, ra, rb, ext);
                }
                self.fin_i(*d, rd);
            }
            Inst::IBinI(op, it, d, a, imm) => self.ibin_imm(*op, *it, *d, *a, *imm),
            Inst::IBit(o, d, a) => {
                let ra = self.use_i(*a, S0);
                let rd = self.def_i(*d, S0);
                match o {
                    BitOp::Clz => self.a.e(0xDAC0_1000 | (ra as u32) << 5 | rd as u32),
                    BitOp::Bswap => self.a.e(0xDAC0_0C00 | (ra as u32) << 5 | rd as u32),
                    BitOp::Rev => self.a.e(0xDAC0_0000 | (ra as u32) << 5 | rd as u32),
                    BitOp::Ctz => {
                        // rbit + clz
                        self.a.e(0xDAC0_0000 | (ra as u32) << 5 | rd as u32);
                        self.a.e(0xDAC0_1000 | (rd as u32) << 5 | rd as u32);
                    }
                    BitOp::Popcnt => {
                        // fmov d, x; cnt v.8b; addv b, v.8b; fmov w, s
                        self.a.fmov_from_gp(true, FS2, ra);
                        self.a.e(0x0E20_5800 | (FS2 as u32) << 5 | FS2 as u32);
                        self.a.e(0x0E31_B800 | (FS2 as u32) << 5 | FS2 as u32);
                        self.a.fmov_to_gp(false, rd, FS2);
                    }
                }
                self.fin_i(*d, rd);
            }
            Inst::INeg(it, d, a) | Inst::INot(it, d, a) => {
                let ra = self.use_i(*a, S0);
                let rd = self.def_i(*d, S0);
                if matches!(i, Inst::INeg(..)) {
                    self.a.rrr(0xCB00_0000, rd, ZR, ra);
                } else {
                    self.a.rrr(0xAA20_0000, rd, ZR, ra);
                }
                if !self.low_only(*d) {
                    self.a.extend(rd, rd, it.bits, it.signed);
                }
                self.fin_i(*d, rd);
            }
            Inst::ICmp(c, signed, d, a, b) => {
                let ra = self.use_i(*a, S0);
                let rb = self.use_i(*b, S1);
                self.a.cmp(ra, rb);
                let rd = self.def_i(*d, S0);
                self.a.cset(rd, icc(*c, *signed));
                self.fin_i(*d, rd);
            }
            Inst::ICmpI(c, signed, d, a, imm) => {
                let cc = self.cmp_const(*c, *signed, *a, *imm);
                let rd = self.def_i(*d, S0);
                self.a.cset(rd, cc);
                self.fin_i(*d, rd);
            }
            Inst::FBin(op @ (FOp::MinLt | FOp::MaxGt), f64_, d, a, b) => {
                // a < b ? a : b  (fcmp; fcsel mi / gt: unordered picks b)
                let xa = self.use_f(*a, FS0);
                let xb = self.use_f(*b, FS1);
                self.a.fcmp(*f64_, xa, xb);
                let xd = self.def_f(*d, FS0);
                let cond = if *op == FOp::MinLt { MI } else { GT };
                self.a.e(0x1E20_0C00 | if *f64_ { DBL } else { 0 } | (xb as u32) << 16 | (cond as u32) << 12 | (xa as u32) << 5 | xd as u32);
                self.fin_f(*d, xd);
            }
            Inst::FBin(op @ (FOp::Min | FOp::Max), f64_, d, a, b) => {
                // A signaling NaN would propagate through fminnm/fmaxnm. Quiet each
                // unproven input before the operation so a single NaN gives the other input.
                let xa = self.use_f(*a, FS0);
                let xb = self.use_f(*b, FS1);
                let la = if self.quiet_at(*a, *f64_) { xa } else {
                    self.a.fp3(FMINNM, *f64_, FS2, xa, xa);
                    FS2
                };
                let lb = if self.quiet_at(*b, *f64_) { xb } else {
                    self.a.fp3(FMINNM, *f64_, FS1, xb, xb);
                    FS1
                };
                let xd = self.def_f(*d, FS0);
                self.a.fp3(if *op == FOp::Min { FMINNM } else { FMAXNM }, *f64_, xd, la, lb);
                self.fin_f(*d, xd);
            }
            Inst::FBin(op, f64_, d, a, b) => {
                let xa = self.use_f(*a, FS0);
                let xb = self.use_f(*b, FS1);
                let xd = self.def_f(*d, FS0);
                let opc = match op {
                    FOp::Add => FADD,
                    FOp::Sub => FSUB,
                    FOp::Mul => FMUL,
                    FOp::Div => FDIV,
                    FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt => unreachable!("min/max have their own arms"),
                };
                self.a.fp3(opc, *f64_, xd, xa, xb);
                self.fin_f(*d, xd);
            }
            Inst::FUnary(FUn::Neg, f64_, d, _) if self.fnmul_ins.is_some() => {
                let (a, b) = self.fnmul_ins.take().unwrap();
                let xa = self.use_f(a, FS0);
                let xb = self.use_f(b, FS1);
                let xd = self.def_f(*d, FS0);
                // fnmul sd/dd, a, b
                self.a.e(0x1E20_8800 | if *f64_ { DBL } else { 0 } | (xb as u32) << 16 | (xa as u32) << 5 | xd as u32);
                self.fin_f(*d, xd);
            }
            Inst::FUnary(op, f64_, d, a) => {
                let xa = self.use_f(*a, FS0);
                let xd = self.def_f(*d, FS0);
                let opc = match op {
                    FUn::Neg => FNEG,
                    FUn::Abs => FABS,
                    FUn::Sqrt => FSQRT,
                    FUn::Floor => FRINTM,
                    FUn::Ceil => FRINTP,
                    FUn::Trunc => FRINTZ,
                    FUn::RoundEven => FRINTN,
                    FUn::RoundAway => FRINTA,
                };
                self.a.fp2(opc, *f64_, xd, xa);
                self.fin_f(*d, xd);
            }
            Inst::FCmp(c, f64_, d, a, b) => {
                let c = self.fcmp_v(*c, *f64_, *a, *b);
                let rd = self.def_i(*d, S0);
                self.a.cset(rd, fcc(c));
                self.fin_i(*d, rd);
            }
            Inst::Conv(c, d, s) => self.conv(*c, *d, *s),
            Inst::LoadX(m, d, base, idx, sh, off) => {
                let (op, size) = mem_op(*m, true);
                let ri = self.use_i(*idx, S0);
                let (rn, rm, o) = self.index_addr(*base, ri, *sh, *off, size);
                match m {
                    Mem::Int(..) => {
                        let rd = self.def_i(*d, S0);
                        self.ldst_x(op, size, rd, rn, rm, o);
                        self.fin_i(*d, rd);
                    }
                    _ => {
                        let xd = self.def_f(*d, FS0);
                        self.ldst_x(op, size, xd, rn, rm, o);
                        self.fin_f(*d, xd);
                    }
                }
            }
            Inst::StoreX(m, base, idx, sh, off, src) => {
                // the stored value first: reloading a spilled one from a far stack slot uses
                // ip1 as its offset register, which then holds the address (frames > 32 KB:
                // metal draw_pass wrote paint_dirty through a stack offset)
                let (op, size) = mem_op(*m, false);
                let rs = match m {
                    Mem::Int(..) => self.use_stored(*src, S0),
                    _ => self.use_f(*src, FS0),
                };
                let ri = self.use_i(*idx, IP0);
                let (rn, rm, o) = self.index_addr(*base, ri, *sh, *off, size);
                self.ldst_x(op, size, rs, rn, rm, o);
            }
            Inst::Load(m, d, base, off) => {
                let (base, off) = self.resolve_off(*base, *off as i64);
                let (rb, off) = match self.slot_base(base) {
                    Some(so) => (SP, &((so + off) as i32)),
                    None => (self.use_i(base, S1), &(off as i32)),
                };
                let (op, size) = mem_op(*m, true);
                match m {
                    Mem::Int(..) => {
                        let rd = self.def_i(*d, S0);
                        self.a.ldst(op, size, rd, rb, *off as i64);
                        self.fin_i(*d, rd);
                    }
                    _ => {
                        let xd = self.def_f(*d, FS0);
                        self.a.ldst(op, size, xd, rb, *off as i64);
                        self.fin_f(*d, xd);
                    }
                }
            }
            Inst::Store(m, base, off, src) => {
                let (base, off) = self.resolve_off(*base, *off as i64);
                let (rb, off) = match self.slot_base(base) {
                    Some(so) => (SP, &((so + off) as i32)),
                    None => (self.use_i(base, S1), &(off as i32)),
                };
                let (op, size) = mem_op(*m, false);
                match m {
                    Mem::Int(..) => {
                        let rs = self.use_stored(*src, S0);
                        self.a.ldst(op, size, rs, rb, *off as i64);
                    }
                    // a float 0.0 without a register: the integer store of zr (`fmov d30, xzr;
                    // str s30` was two instructions)
                    _ if self.al.loc[src.0 as usize] == Loc::None && matches!(self.al.remat[src.0 as usize], Remat::FConst(0, _)) => {
                        let op = if size == 8 { STRX } else { STRW };
                        self.a.ldst(op, size, ZR, rb, *off as i64);
                    }
                    _ => {
                        let xs = self.use_f(*src, FS0);
                        self.a.ldst(op, size, xs, rb, *off as i64);
                    }
                }
            }
            Inst::SlotAddr(d, s) => {
                let rd = self.def_i(*d, S0);
                self.slot_addr_into(rd, *s);
                self.fin_i(*d, rd);
            }
            Inst::Addr(d, sym) => {
                let rd = self.def_i(*d, S0);
                if SymClass::of(self.sym_class, sym.id) == SymClass::Domain {
                    self.dom_addr(rd, *sym);
                } else {
                    self.ldr_reloc(rd, Reloc::Sym(*sym));
                }
                self.fin_i(*d, rd);
            }
            Inst::FnAddr(d, id) => {
                let rd = self.def_i(*d, S0);
                self.ldr_reloc(rd, Reloc::Thunk(*id));
                self.fin_i(*d, rd);
            }
            any_call!() => {
                let CallRef { callee, args, rets, .. } = self.f.ops.as_call(i).unwrap();
                self.call(callee, args, rets)
            }
            // a slot copied onto its own storage (frame::slot_addr_positions): nothing moves
            Inst::Copy(dst, src, _) if self.slot_pos[dst.0 as usize] != i64::MIN && self.slot_pos[dst.0 as usize] == self.slot_pos[src.0 as usize] => {}
            // overlapping bytes of the frame (frame::copy_overlap; a verify build fails on it,
            // compile_freq): memmove order, each piece loaded whole before it is stored.
            // Valid RIR never gets here (a Copy is a memcpy): coalesce_slot_copies joins slots in
            // the RIR and keeps two apart where a copy between them would meet bytes of the
            // joined slot (codegen tests/slot_coalesce.rs
            // a_second_copy_at_another_offset_keeps_joined_slots_apart), and ptr::copy is a
            // memmove call, never a Copy. Kept as the release build's guard against a pass or
            // frame layout fault.
            Inst::Copy(dst, src, size) if crate::frame::copy_overlap(&self.slot_pos, *dst, *src, *size) != 0 => {
                let delta = crate::frame::copy_overlap(&self.slot_pos, *dst, *src, *size);
                let rd = self.use_i(*dst, S0);
                let rs = self.use_i(*src, S1);
                for (o, w) in crate::frame::copy_pieces(*size, 0, delta > 0) {
                    let (ld, st) = match w {
                        8 => (LDRX, STRX),
                        4 => (LDRW, STRW),
                        2 => (LDRH, STRH),
                        _ => (LDRB, STRB),
                    };
                    self.a.ldst(ld, w as u32, IP0, rs, o as i64);
                    self.a.ldst(st, w as u32, IP0, rd, o as i64);
                }
            }
            Inst::Copy(dst, src, size) if *size > 256 => {
                // Post-index scratch cursors only. Both inputs can still be live after the copy.
                let rd = self.use_i(*dst, S0);
                let rs = self.use_i(*src, S1);
                let rs = if rs == X8 {
                    self.a.mov(S1, X8);
                    S1
                } else {
                    rs
                };
                self.a.mov(X8, rd);
                self.a.mov(IP1, rs);
                let q = self.qcopy && !options.no_simd && options.target != "aarch64-unknown-none";
                let step = if q { 32 } else { 16 };
                self.a.mov_imm(IP0, i64::from(*size / step));
                let top = self.a.pos();
                if q {
                    self.used_features |= IrFeature::SimdV256.bit();
                    self.a.pair_q_post(true, FS0, FS1, IP1);
                    self.a.pair_q_post(false, FS0, FS1, X8);
                } else {
                    self.a.ldp_post(S0, S1, IP1, 16);
                    // stp x14, x15, [x8], #16
                    self.a.e(0xA880_0000 | (2u32 << 15) | (S1 as u32) << 10 | (X8 as u32) << 5 | S0 as u32);
                }
                // subs x16, x16, #1 ; b.ne top
                self.a.e(0xF100_0400 | (IP0 as u32) << 5 | IP0 as u32);
                let p = self.a.bcond(NE);
                self.a.patch(p, top);
                let rest = *size % step;
                let mut off = 0;
                if rest >= 16 {
                    self.vldst(true, FS0, IP1, 0);
                    self.vldst(false, FS0, X8, 0);
                    off = 16;
                }
                self.copy_bytes(X8, off, IP1, off, rest % 16);
            }
            Inst::Copy(dst, src, size) => {
                let size = *size as i64;
                let q = size >= 32 && self.qcopy;
                if q { self.used_features |= IrFeature::SimdV256.bit(); }
                // a slot or `base + k` end is addressed off sp / the base with its offset (no `add`
                // first) when every piece's offset encodes: q pairs a multiple of 16 in -1024..=1008
                // (scaled imm7), else the 8/4/1-byte pieces' unsigned scaled or unscaled range
                let fits = |o: i64| if q { o % 16 == 0 && o >= -1024 && o + size - 16 <= 1008 } else { o >= 0 && o % 8 == 0 && o + size <= 4096 * 4 || o >= -256 && o + size <= 256 };
                let (rd, od) = {
                    let (b, o) = self.resolve_off(*dst, 0);
                    match self.slot_base(b) {
                        Some(so) if fits(so + o) => (SP, so + o),
                        _ if o != 0 && fits(o) && self.slot_base(b).is_none() => (self.use_i(b, S0), o),
                        _ => (self.use_i(*dst, S0), 0),
                    }
                };
                let (rs, os) = {
                    let (b, o) = self.resolve_off(*src, 0);
                    match self.slot_base(b) {
                        Some(so) if fits(so + o) => (SP, so + o),
                        _ if o != 0 && fits(o) && self.slot_base(b).is_none() => (self.use_i(b, S1), o),
                        _ => (self.use_i(*src, S1), 0),
                    }
                };
                let mut o = 0i64;
                if q {
                    // 16-byte vector moves through the float scratch (an `ldp`/`stp` pair moves 32
                    // bytes in two instructions): a 160-byte struct move is 10 instructions, not 40
                    let pair = |x: i64| x % 16 == 0 && (-1024..=1008).contains(&x);
                    while o + 32 <= size && pair(os + o) && pair(od + o) {
                        self.a.e(0xAD40_0000 | ((((os + o) / 16) as u32) & 0x7f) << 15 | (FS1 as u32) << 10 | (rs as u32) << 5 | FS0 as u32);
                        self.a.e(0xAD00_0000 | ((((od + o) / 16) as u32) & 0x7f) << 15 | (FS1 as u32) << 10 | (rd as u32) << 5 | FS0 as u32);
                        o += 32;
                    }
                    while o + 16 <= size {
                        self.vldst(true, FS0, rs, os + o);
                        self.vldst(false, FS0, rd, od + o);
                        o += 16;
                    }
                    // the tail falls through to the 8/4/1-byte pieces below, not one overlapping
                    // 16-byte move: a value moved through several temporaries is copied with the
                    // same pieces each time, so every load reads exactly one earlier store (an
                    // overlapping tail made the next copy's load span two stores)
                }
                // (each half of a pair is a piece of its own to a later load)
                let pair = |x: i64| x % 8 == 0 && (-512..=504).contains(&x);
                while o + 16 <= size && self.qcopy && pair(os + o) && pair(od + o) {
                    self.a.ldp(false, IP0, IP1, rs, (os + o) as i32);
                    self.a.stp(false, IP0, IP1, rd, (od + o) as i32);
                    o += 16;
                }
                while o + 8 <= size {
                    self.a.ldst(LDRX, 8, IP0, rs, os + o);
                    self.a.ldst(STRX, 8, IP0, rd, od + o);
                    o += 8;
                }
                while o + 4 <= size {
                    self.a.ldst(LDRW, 4, IP0, rs, os + o);
                    self.a.ldst(STRW, 4, IP0, rd, od + o);
                    o += 4;
                }
                while o < size {
                    self.a.ldst(LDRB, 1, IP0, rs, os + o);
                    self.a.ldst(STRB, 1, IP0, rd, od + o);
                    o += 1;
                }
            }
            // (removed by the coroutine transform before any pass)
            Inst::StorageDead(..) => {}
            Inst::Coverage(cov) => {
                let CoverageBit { word, mask, disabled } = self.f.ops.coverage(*cov);
                // Reserved scratch registers: coverage adds no program live
                // ranges or spills. The NOP is patched only after this bit
                // has been observed set; an in-flight old probe is harmless.
                assert!(mask.is_power_of_two());
                let at = (self.a.pos() * 4) as u32;
                self.a.e(0xD503_201F);
                self.tls_block_ip0();
                self.ldr_reloc(IP1, Reloc::Sym(disabled));
                self.a.e(0xF860_6800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
                let skip = self.a.cbnz(IP0);
                self.a.mov_imm64_fixed(IP0, word);
                self.a.mov_imm(IP1, mask as i64);
                // stset x17, [x16] (the unused old value goes to xzr).
                self.a.e(0xF820_3000 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | ZR as u32);
                let end = self.a.pos();
                self.a.patch(skip, end);
                self.relocs.push(RelocAt { at, kind: RelocKind::A64CoverageBit { bit: mask.trailing_zeros() as u8, words: end as u32 - at / 4 }, target: Reloc::Value(word) });
            }
            Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) => self.atomic(i, options),
            Inst::TlsAddr(d, off) => self.tls_addr(*d, *off),
            Inst::TlsStatic(d, off) => self.tls_static(*d, *off),
            Inst::Cpuid(..) | Inst::Xgetbv(..) => unreachable!("x86 CPU query rejected before arm64 emission"),
            Inst::FpEnv(true, x) => {
                // msr fpcr, xt
                let rx = self.use_i(*x, IP0);
                self.a.e(0xD51B_4400 | rx as u32);
            }
            Inst::FpEnv(false, d) => {
                // mrs xt, fpcr
                let rd = self.def_i(*d, IP0);
                self.a.e(0xD53B_4400 | rd as u32);
                self.fin_i(*d, rd);
            }
            Inst::VShuffle(..) | Inst::VSel(..) | Inst::VFma(..) | Inst::VSplat(..) | Inst::VExtract(..) | Inst::VInsert(..) | Inst::VLoad(..) | Inst::VStore(..) | Inst::VLoadX(..) | Inst::VStoreX(..) | Inst::VAny(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::VConst(..) => self.vinst(i),
            Inst::VX(op, d, a, b) => self.vx(*op, *d, *a, *b),
            Inst::VX3(op, d, a, b, c) => self.vx3(*op, *d, *a, *b, *c),
            Inst::VMaskLoad(..) | Inst::VMaskStore(..) => unreachable!("compile_isa_tls expands masked accesses (legal::lower_vmask)"),
            Inst::Sel(..) | Inst::SelCmp(..) => {
                let (d, a, b) = match i {
                    Inst::Sel(d, _, a, b) | Inst::SelCmp(d, _, a, b) => (d, a, b),
                    _ => unreachable!(),
                };
                let cond = match (i, self.sel_chain) {
                    (Inst::Sel(_, c, ..), Some((Some(c0), _, cc))) if c0 == *c => cc,
                    (Inst::SelCmp(_, cmp, ..), Some((_, Some(c0), cc))) if c0 == self.f.ops.cmp(*cmp) => cc,
                    (Inst::SelCmp(_, cmp, ..), _) => {
                        let cmp = self.f.ops.cmp(*cmp);
                        let cc = self.cmp_flags(cmp);
                        self.sel_chain = Some((None, Some(cmp), cc));
                        cc
                    }
                    (Inst::Sel(_, c, ..), _) => {
                        let rc = self.use_i(*c, S0);
                        self.cmp_imm(rc, 0);
                        // the flags now hold this test: a chained compare's are gone (a later
                        // select of that compare reads its materialised bool)
                        self.sel_chain = None;
                        NE
                    }
                    _ => unreachable!(),
                };
                if self.cls(*d) == Cls::I {
                    let select_const = |v: VReg| match (self.al.loc[v.0 as usize], self.al.remat[v.0 as usize]) {
                        (Loc::None, Remat::Const(k @ (1 | -1))) => Some(k),
                        _ => None,
                    };
                    let constant = if crate::stats::opt_off(options, "-a64csinc") { None } else {
                        select_const(*b).map(|k| (k, *a, cond)).or_else(|| select_const(*a).map(|k| (k, *b, cond ^ 1)))
                    };
                    let rd = self.def_i(*d, S0);
                    if let Some((k, other, cc)) = constant {
                        let rn = if self.zero_val(other) { ZR } else { self.use_stored(other, S0) };
                        // csinc/csinv rd, rn, xzr, cc (with rn = xzr, csinc is cset).
                        let op = if k == 1 { 0x9A80_0400 } else { 0xDA80_0000 };
                        self.a.e(op | (ZR as u32) << 16 | (cc as u32) << 12 | (rn as u32) << 5 | rd as u32);
                    } else {
                        let ra = if self.zero_val(*a) { ZR } else { self.use_stored(*a, S0) };
                        let rb = if self.zero_val(*b) { ZR } else { self.use_stored(*b, S1) };
                        self.a.csel(rd, ra, rb, cond);
                    }
                    self.fin_i(*d, rd);
                } else {
                    let w = self.cls(*d) == Cls::F64;
                    let xa = self.use_f(*a, FS0);
                    let xb = self.use_f(*b, FS1);
                    let xd = self.def_f(*d, FS0);
                    self.a.e(0x1E20_0C00 | if w { DBL } else { 0 } | (xb as u32) << 16 | (cond as u32) << 12 | (xa as u32) << 5 | xd as u32);
                    self.fin_f(*d, xd);
                }
                self.sel_written(*d);
            }
            Inst::FMulAdd(np, na, w, d, a, b, c) => {
                let xa = self.use_f(*a, FS0);
                let xb = self.use_f(*b, FS1);
                let xc = self.use_f(*c, FS2);
                let xd = self.def_f(*d, FS0);
                self.a.fmadd(*np, *na, *w, xd, xa, xb, xc);
                self.fin_f(*d, xd);
            }
        }
    }

    /// carry_pair as `adc d, x, xzr` on the flags its `adds` left, else `cmp; cinc d, x, lo`;
    /// lane_pair as one move between float registers. `emit` false: whether this pair is one.
    fn carry_or_lane(&mut self, options: &relax_session::Options, first: &Inst, second: &Inst, emit: bool) -> Option<()> {
        if let Some((c, low, high, d, other)) = carry_pair(first, second) {
            if crate::stats::opt_off(options, "-adc") || self.al.uses[c.0 as usize] != 1 {
                return None;
            }
            if emit {
                let on_flags = self.carry_flags.take() == Some(c) && self.a.flags_kept();
                if !on_flags {
                    self.cmp_flags(match high {
                        Ok(h) => Cmp::R(Cond::Lt, false, low, h),
                        Err(k) => Cmp::K(Cond::Lt, false, low, k),
                    });
                }
                let rx = self.use_i(other, S0);
                let rd = self.def_i(d, S0);
                if on_flags {
                    // adc rd, rx, xzr: the carry the `adds` set
                    self.a.rrr(0x9A00_0000, rd, rx, 31);
                } else {
                    // cinc rd, rx, lo (csinc rd, rx, rx, hs)
                    self.a.e(0x9A80_2400 | (rx as u32) << 16 | (rx as u32) << 5 | rd as u32);
                }
                self.fin_i(d, rd);
            }
            return Some(());
        }
        let t = lane_pair(first, second)?;
        if crate::stats::opt_off(options, "-lanemov") || self.al.uses[t.0 as usize] != 1 {
            return None;
        }
        if !emit {
            return Some(());
        }
        match (first, second) {
            (&Inst::VX(VX::Extract(w, k), _, v, _), &Inst::Conv(_, d, _)) => {
                let xv = self.use_f(v, FS0);
                let xd = self.def_f(d, FS0);
                let sz = w as u32;
                let imm5 = ((k as u32) << (sz + 1)) | (1 << sz);
                // dup dd, vn.d[k] / dup sd, vn.s[k]
                self.a.e(0x5E00_0400 | imm5 << 16 | (xv as u32) << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            (&Inst::Conv(_, _, x), &Inst::VX(op, d, v, _)) => {
                let xx = self.use_f(x, FS0);
                match op {
                    VX::FromLo64 => {
                        let xd = self.def_f(d, FS1);
                        // fmov dd, dn: the upper lane cleared
                        self.a.e(0x1E60_4000 | (xx as u32) << 5 | xd as u32);
                        self.fin_f(d, xd);
                    }
                    VX::Splat(_) => {
                        let xd = self.def_f(d, FS1);
                        // dup vd.2d, vn.d[0]
                        self.a.e(0x4E08_0400 | (xx as u32) << 5 | xd as u32);
                        self.fin_f(d, xd);
                    }
                    VX::Insert(_, k) => {
                        // the vector goes to a register that is not x's, then the lane over it
                        let t = self.vtmp(d, &[x]);
                        let xv = self.use_f(v, t);
                        self.vmov(t, xv);
                        // ins vt.d[k], vn.d[0]
                        self.a.e(0x6E00_0400 | (((k as u32) << 4 | 8) << 16) | (xx as u32) << 5 | t as u32);
                        let xd = self.def_f(d, t);
                        self.vmov(xd, t);
                        self.fin_f(d, xd);
                    }
                    _ => unreachable!("a vector build"),
                }
            }
            _ => unreachable!("a lane move pair"),
        }
        Some(())
    }

    /// A rotate's source: an 8/16-bit value replicated across 32 bits in IP1 (a 32-bit rotate of
    /// it rotates every copy, so the low bits are the narrow rotate for any count), else `ra`.
    fn rot_src(&mut self, bits: u8, ra: u8) -> u8 {
        if bits >= 32 {
            return ra;
        }
        self.a.extend(IP1, ra, bits, false);
        let mut w = bits as u32;
        while w < 32 {
            // orr w17, w17, w17, lsl #w
            self.a.e(0x2A00_0000 | (IP1 as u32) << 16 | w << 10 | (IP1 as u32) << 5 | IP1 as u32);
            w *= 2;
        }
        IP1
    }
    /// A rotate result in the type's canonical form: W forms zero-extend (u32 done).
    fn rot_ext(&mut self, it: IntTy, rd: u8, ext: bool) {
        if it.bits < 64 && it != U32 && ext {
            self.a.extend(rd, rd, it.bits, it.signed);
        }
    }
    /// `ext`: re-extend a narrow result (false: nobody reads its upper bits, passes::low_bits_only)
    fn ibin_rr(&mut self, op: IOp, it: IntTy, rd: u8, ra: u8, rb: u8, ext: bool) {
        if let Some((n, castagnoli)) = op.crc32() {
            // crc32{,c}b/h/w wd, wn, wm and crc32{,c}x wd, wn, xm (C, bit 12: Castagnoli): the W
            // result zero-extends
            let base = match n {
                8 => 0x1AC0_4000u32,
                16 => 0x1AC0_4400,
                32 => 0x1AC0_4800,
                _ => 0x9AC0_4C00,
            };
            self.a.rrr(base | (castagnoli as u32) << 12, rd, ra, rb);
            return;
        }
        if op == IOp::Bzhi {
            // ip0 = -1 << (b mod 64); rd = a & !ip0 (movn, lslv, bic)
            self.a.e(0x9280_0000 | IP0 as u32);
            self.a.rrr(0x9AC0_2000, IP0, IP0, rb);
            self.a.rrr(0x8A20_0000, rd, ra, IP0);
            return;
        }
        if op == IOp::Rotl {
            // rotate left by b = rorv by -b (rorv takes the count mod the width; W form below 64
            // bits, an 8/16-bit value replicated across the W register first: passes::rotl)
            self.a.e(0xCB00_03E0 | (rb as u32) << 16 | IP0 as u32);
            let src = self.rot_src(it.bits, ra);
            self.a.rrr(if it.bits < 64 { 0x1AC0_2C00 } else { 0x9AC0_2C00 }, rd, src, IP0);
            self.rot_ext(it, rd, ext);
            return;
        }
        if it == U32 && op != IOp::MulHi {
            // W forms zero-extend for free (shift amounts are taken mod 32)
            let w = match op {
                IOp::Add => 0x0B00_0000,
                IOp::Sub => 0x4B00_0000,
                IOp::Mul => 0x1B00_7C00,
                IOp::And => 0x0A00_0000,
                IOp::Or => 0x2A00_0000,
                IOp::Xor => 0x4A00_0000,
                IOp::Shl => 0x1AC0_2000,
                IOp::Shr => 0x1AC0_2400,
                IOp::Div => 0x1AC0_0800,
                IOp::Rem => {
                    self.a.rrr(0x1AC0_0800, IP0, ra, rb);
                    self.a.e(0x1B00_8000 | (rb as u32) << 16 | (ra as u32) << 10 | (IP0 as u32) << 5 | rd as u32);
                    return;
                }
                _ => unreachable!(),
            };
            self.a.rrr(w, rd, ra, rb);
            return;
        }
        match op {
            IOp::Add => self.a.rrr(0x8B00_0000, rd, ra, rb),
            IOp::Sub => self.a.rrr(0xCB00_0000, rd, ra, rb),
            IOp::Mul => self.a.rrr(0x9B00_7C00, rd, ra, rb),
            IOp::And => self.a.rrr(0x8A00_0000, rd, ra, rb),
            IOp::Or => self.a.rrr(0xAA00_0000, rd, ra, rb),
            IOp::Xor => self.a.rrr(0xCA00_0000, rd, ra, rb),
            IOp::Shl => self.a.rrr(0x9AC0_2000, rd, ra, rb),
            IOp::Shr => self.a.rrr(if it.signed { 0x9AC0_2800 } else { 0x9AC0_2400 }, rd, ra, rb),
            IOp::Div => self.a.rrr(if it.signed { 0x9AC0_0C00 } else { 0x9AC0_0800 }, rd, ra, rb),
            // smulh / umulh
            IOp::MulHi => self.a.rrr(if it.signed { 0x9B40_7C00 } else { 0x9BC0_7C00 }, rd, ra, rb),
            // handled at the top
            IOp::Rotl | IOp::Bzhi | IOp::Crc32B | IOp::Crc32H | IOp::Crc32W | IOp::Crc32X | IOp::Crc32CB | IOp::Crc32CH | IOp::Crc32CW | IOp::Crc32CX => {}
            IOp::Rem => {
                // q = a / b; d = a - q * b  (rd may alias ra or rb: compute q in IP0)
                self.a.rrr(if it.signed { 0x9AC0_0C00 } else { 0x9AC0_0800 }, IP0, ra, rb);
                // msub rd, ip0, rb, ra
                self.a.e(0x9B00_8000 | (rb as u32) << 16 | (ra as u32) << 10 | (IP0 as u32) << 5 | rd as u32);
            }
        }
        if it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) && ext {
            self.a.extend(rd, rd, it.bits, it.signed);
        }
    }

    fn ibin_imm(&mut self, op: IOp, it: IntTy, d: VReg, a: VReg, imm: i64) {
        if op == IOp::Bzhi {
            // a constant count is a constant mask
            let n = (imm & 63) as u32;
            return self.ibin_imm(IOp::And, it, d, a, if n == 0 { 0 } else { (u64::MAX >> (64 - n)) as i64 });
        }
        // an address in the frame (+ k): one add from sp
        if it.bits == 64 && matches!(op, IOp::Add | IOp::Sub) && self.win_reg(a).is_none() {
            let (b, o) = self.resolve_off(a, if op == IOp::Sub { imm.wrapping_neg() } else { imm });
            if let Some(so) = self.slot_base(b).filter(|so| (so + o).unsigned_abs() < 1 << 24) {
                let rd = self.def_i(d, S0);
                self.a.add_any(rd, SP, so + o);
                self.fin_i(d, rd);
                return;
            }
        }
        let ra = self.use_i(a, S0);
        let rd = self.def_i(d, S0);
        if op == IOp::Rotl {
            // rotate left by k = ror by (w - k) = extr rd, ra, ra, #(w - k) (W form below 64 bits,
            // an 8/16-bit value replicated across the W register first: passes::rotl)
            let w = if it.bits < 64 { 32u32 } else { 64 };
            let r = (w - ((imm as u64 % it.bits as u64) as u32 % w)) % w;
            let base = if w == 32 { 0x1380_0000u32 } else { 0x93C0_0000 };
            let src = self.rot_src(it.bits, ra);
            self.a.e(base | (src as u32) << 16 | r << 10 | (src as u32) << 5 | rd as u32);
            let ext = !self.low_only(d);
            self.rot_ext(it, rd, ext);
            self.fin_i(d, rd);
            return;
        }
        if it == U32 && matches!(op, IOp::Shl | IOp::Shr) {
            // lsl / lsr w by an immediate (ubfm w forms) zero-extend
            let s = (imm & 31) as u32;
            if op == IOp::Shl {
                self.a.lsl_w(rd, ra, s);
            } else {
                self.a.e(0x5300_0000 | s << 16 | 31 << 10 | (ra as u32) << 5 | rd as u32);
            }
            self.fin_i(d, rd);
            return;
        }
        let mut done = true;
        match op {
            IOp::Add | IOp::Sub if it == U32 => {
                if (-4095..=4095).contains(&imm) {
                    let sub = (op == IOp::Sub) ^ (imm < 0);
                    self.a.e(if sub { 0x5100_0000 } else { 0x1100_0000 } | (imm.unsigned_abs() as u32) << 10 | (ra as u32) << 5 | rd as u32);
                } else {
                    done = false;
                }
            }
            IOp::Add | IOp::Sub => {
                let v = if op == IOp::Sub { imm.wrapping_neg() } else { imm };
                if v.unsigned_abs() < (1 << 24) {
                    self.a.add_any(rd, ra, v);
                } else {
                    done = false;
                }
            }
            IOp::Mul if imm > 0 && (imm & (imm - 1)) == 0 => {
                let s = imm.trailing_zeros();
                if it != U32 {
                    self.a.ubfm(rd, ra, (64 - s) & 63, 63 - s);
                } else if s < 32 {
                    self.a.lsl_w(rd, ra, s);
                } else {
                    self.a.e(0x2A1F_03E0 | rd as u32);
                }
            }
            IOp::Mul if mul_shift_add(imm).is_some() => match mul_shift_add(imm).unwrap() {
                (k, _) if it == U32 && k >= 32 => done = false,
                (k, true) if it == U32 => self.a.e(0x0B00_0000 | (ra as u32) << 16 | k << 10 | (ra as u32) << 5 | rd as u32),
                (k, false) if it == U32 => {
                    self.a.lsl_w(IP0, ra, k);
                    self.a.rrr(0x4B00_0000, rd, IP0, ra);
                }
                // add rd, ra, ra, lsl #k
                (k, true) => self.a.e(0x8B00_0000 | (ra as u32) << 16 | k << 10 | (ra as u32) << 5 | rd as u32),
                // lsl ip0, ra, #k; sub rd, ip0, ra
                (k, false) => {
                    self.a.ubfm(IP0, ra, (64 - k) & 63, 63 - k);
                    self.a.rrr(0xCB00_0000, rd, IP0, ra);
                }
            },
            IOp::Shl => {
                let s = (imm & 63) as u32;
                self.a.ubfm(rd, ra, (64 - s) & 63, 63 - s);
            }
            IOp::Shr => {
                let s = (imm & 63) as u32;
                if it.signed {
                    self.a.sbfm(rd, ra, s, 63);
                } else {
                    self.a.ubfm(rd, ra, s, 63);
                }
            }
            IOp::And if it != U32 && matches!(imm, 0xff | 0xffff | 0xffff_ffff) => {
                let bits = match imm {
                    0xff => 8,
                    0xffff => 16,
                    _ => 32,
                };
                self.a.extend(rd, ra, bits, false);
            }
            IOp::And | IOp::Or | IOp::Xor => {
                let fields = if it == U32 { bitmask_imm32(imm as u32).map(|(r, s)| (0, r, s)) }
                    else { bitmask_imm(imm as u64) };
                if let Some((n, immr, imms)) = fields {
                    let base = match op { IOp::And => 0x1200_0000, IOp::Or => 0x3200_0000, _ => 0x5200_0000 };
                    self.a.e(base | (u32::from(it != U32) << 31) | n << 22 | immr << 16 | imms << 10 | (ra as u32) << 5 | rd as u32);
                } else {
                    done = false;
                }
            }
            _ => done = false,
        }
        if !done {
            self.a.mov_imm(S1, imm);
            let ext = !self.low_only(d);
            self.ibin_rr(op, it, rd, ra, S1, ext);
            self.fin_i(d, rd);
            return;
        }
        // (a shift that leaves no more than the type's bits extends any operand)
        let extended = op == IOp::Shr && ((imm & 63) as u8 >= 64 - it.bits || self.holds_extended(a, it));
        if it.bits < 64 && it != U32 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) && !extended && !self.low_only(d) {
            self.a.extend(rd, rd, it.bits, it.signed);
        }
        self.fin_i(d, rd);
    }

    fn conv(&mut self, c: Conv, d: VReg, s: VReg) {
        match c {
            Conv::IntToInt(it) => {
                let rs = self.use_i(s, S0);
                let rd = self.def_i(d, S0);
                // zero above fewer bits than the target: the extension is the value itself
                let z = self.zero_above(s);
                let extended = self.sign_above(s);
                if self.low_only(d) || crate::passes::cast_is_move(z, it) || it.signed && extended > 0 && extended <= it.bits {
                    self.a.mov(rd, rs);
                } else {
                    self.a.extend(rd, rs, it.bits, it.signed);
                }
                self.fin_i(d, rd);
            }
            Conv::IntToF(from, to64) => {
                let rs = self.use_i(s, S0);
                let xd = self.def_f(d, FS0);
                // registers hold values extended to 64 bits, so a 64-bit convert is exact;
                // u64 needs the unsigned form
                let op = match (from.bits == 64 && !from.signed, to64) {
                    (true, true) => 0x9E63_0000,
                    (true, false) => 0x9E23_0000,
                    (false, true) => 0x9E62_0000,
                    (false, false) => 0x9E22_0000,
                };
                self.a.e(op | (rs as u32) << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            Conv::FToInt(from64, it) => self.f_to_int(FCVTZ, from64, it, d, s),
            Conv::F32ToF64 => {
                let xs = self.use_f(s, FS0);
                let xd = self.def_f(d, FS0);
                self.a.e(0x1E22_C000 | (xs as u32) << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            Conv::F64ToF32 => {
                let xs = self.use_f(s, FS0);
                let xd = self.def_f(d, FS0);
                self.a.e(0x1E62_4000 | (xs as u32) << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            Conv::BitsToF(f64_) => {
                let rs = self.use_i(s, S0);
                let xd = self.def_f(d, FS0);
                self.a.fmov_from_gp(f64_, xd, rs);
                self.fin_f(d, xd);
            }
            Conv::FToBits(f64_) => {
                let xs = self.use_f(s, FS0);
                let rd = self.def_i(d, S0);
                // fmov wd, sn zero-extends: f32 bits as u32
                self.a.fmov_to_gp(f64_, rd, xs);
                self.fin_i(d, rd);
            }
        }
    }

    fn call(&mut self, c: Callee, args: &[VReg], rets: &[VReg]) {
        if let Callee::CHost(_, sig) | Callee::CIndirect(_, sig) | Callee::CFn(_, sig) = c {
            return self.c_call(c, self.f.ops.csig(sig), args, rets);
        }
        if let Callee::Asm(b) = c {
            return self.asm_block(self.f.ops.asm(b), args, rets);
        }
        // save caller-saved values that live across this call
        self.call_saves(true);
        // indirect target first: argument moves may overwrite its register
        if let Callee::Indirect(v) = c {
            let r = self.use_i(v, IP0);
            self.a.mov(IP0, r);
        }
        let mut mv = Vec::new();
        let mut ni = 0usize;
        let mut nf = 0usize;
        let mut k = 0i64;
        for a in args {
            let is_int = self.cls(*a) == Cls::I;
            if is_int && ni < INT_ARGS {
                mv.push((MLoc::R(ni as u8), self.mloc(*a)));
                ni += 1;
            } else if !is_int && nf < FLT_ARGS {
                mv.push((MLoc::F(nf as u8), self.mloc(*a)));
                nf += 1;
            } else {
                // overflow argument: outgoing area [sp + 8k], stored before the register
                // moves overwrite argument registers
                match self.mloc(*a) {
                    MLoc::R(r) => self.a.ldst(STRX, 8, r, SP, 8 * k),
                    MLoc::F(x) => self.a.ldst(STRD, 8, x, SP, 8 * k),
                    MLoc::M(o) => {
                        self.a.ldst(LDRX, 8, S1, SP, o as i64);
                        self.a.ldst(STRX, 8, S1, SP, 8 * k);
                    }
                    MLoc::K(v) if self.cls(VReg(v)) != Cls::I => {
                        self.fconst_to(FS1, VReg(v));
                        self.a.ldst(STRD, 8, FS1, SP, 8 * k);
                    }
                    MLoc::K(v) => {
                        self.remat_into(S1, VReg(v));
                        self.a.ldst(STRX, 8, S1, SP, 8 * k);
                    }
                }
                k += 1;
            }
        }
        self.moves(&mv);
        match c {
            // through the callee's body word (`bypass`; x16 and x17 are no
            // argument registers)
            Callee::Fn(id) if self.bypass_here => match self.dispatch {
                Dispatch::Legacy => {
                    self.ldr_reloc(IP0, Reloc::Body(id));
                    self.a.ldst(LDRX, 8, IP0, IP0, 0);
                    self.a.blr(IP0);
                }
                Dispatch::Immutable(sync) => {
                    self.ldr_reloc(IP1, Reloc::Body(id));
                    self.a.dispatch_word(sync, true);
                }
            },
            Callee::Fn(id) => self.bl_reloc(Reloc::Call(id)),
            Callee::Part(id) => {
                if let Some(id) = id {
                    assert!(ni < INT_ARGS);
                    self.a.mov_imm(ni as u8, i64::from(id));
                }
                self.part_calls.push((self.a.pos() * 4) as u32);
                self.a.e(0x9400_0000);
            }
            Callee::Indirect(_) => self.a.blr(IP0),
            Callee::Host(sym) => self.call_far(Reloc::Sym(sym)),
            Callee::CHost(..) | Callee::CIndirect(..) | Callee::CFn(..) | Callee::Asm(..) => {}
        }
        self.last_call_ret = self.a.pos();
        self.var_calls.push((self.cur_pos, (self.a.pos() * 4) as u32));
        let mut mv = Vec::new();
        let mut ri = 0u8;
        let mut rf = 0u8;
        for r in rets {
            if self.cls(*r) == Cls::I {
                if self.al.loc[r.0 as usize] != Loc::None {
                    mv.push((self.mloc(*r), MLoc::R(ri)));
                }
                ri += 1;
            } else {
                if self.al.loc[r.0 as usize] != Loc::None {
                    mv.push((self.mloc(*r), MLoc::F(rf)));
                }
                rf += 1;
            }
        }
        self.moves(&mv);
        self.call_saves(false);
    }
}

/// FCmp of negations (or of a negation and +0.0): the compare of the negated values, mirrored.
/// `FMulAdd(.., a, b, c)` whose a or c is a negation `-x` used only there: the negation folds into
/// the multiply-add's flags (product / addend negated), x read instead. Exact: the fused forms negate
/// the operand (FPNeg) before the one rounding, as the separate fneg did (NaN signs included).
fn fold_fma_negs_cow(f: &mut std::borrow::Cow<'_, Func>) {
    let mut has_neg = false;
    let mut has_user = false;
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        has_neg |= matches!(i, Inst::FUnary(FUn::Neg, ..));
        has_user |= matches!(i, Inst::FMulAdd(..) | Inst::FCmp(..));
        if has_neg && has_user {
            break;
        }
    }
    if !has_neg || !has_user {
        return;
    }
    let n = f.vregs.len();
    let mut ndef = vec![0u32; n];
    let mut uses = vec![0u32; n];
    let mut neg: Vec<Option<(VReg, bool)>> = vec![None; n];
    let mut fzero = vec![false; n];
    let mut t = Vec::new();
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            i.defs(&f.ops, |d| ndef[d.0 as usize] += 1);
            regalloc::for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
            if let Inst::FUnary(FUn::Neg, w, d, x) = *i {
                neg[d.0 as usize] = Some((x, w));
            }
            if let Inst::Fconst(d, 0, _) = *i {
                fzero[d.0 as usize] = true;
            }
        }
        regalloc::term_uses(&f.ops, &b.term, &mut t);
        for u in &t {
            uses[u.0 as usize] += 1;
        }
    }
    let of = |v: VReg, w: bool| match neg[v.0 as usize] {
        Some((x, w2)) if w2 == w && ndef[v.0 as usize] == 1 && uses[v.0 as usize] == 1 && ndef[x.0 as usize] == 1 => Some(x),
        _ => None,
    };
    let mut dead = Vec::new();
    let zero = |v: VReg| fzero[v.0 as usize] && ndef[v.0 as usize] == 1;
    for bi in 0..f.blocks.len() {
        for ii in 0..f.blocks.insts(bi).len() {
            // -x c -y == x c' y and -x c 0 == x c' 0 (c' mirrored: -x < y == x > -y; unordered
            // stays unordered; -0 == +0)
            if let Inst::FCmp(c, w, d, a, bb) = f.blocks.insts(bi)[ii] {
                let (na, nb) = (of(a, w), of(bb, w));
                let fold = match (na, nb) {
                    (Some(x), Some(y)) => Some((x, y)),
                    (Some(x), None) if zero(bb) => Some((x, bb)),
                    (None, Some(y)) if zero(a) => Some((a, y)),
                    _ => None,
                };
                if let Some((x, y)) = fold {
                    if dead.is_empty() {
                        dead.resize(n, false);
                    }
                    if na.is_some() {
                        dead[a.0 as usize] = true;
                    }
                    if nb.is_some() {
                        dead[bb.0 as usize] = true;
                    }
                    let c = match c {
                        Cond::Lt => Cond::Gt,
                        Cond::Le => Cond::Ge,
                        Cond::Gt => Cond::Lt,
                        Cond::Ge => Cond::Le,
                        c => c,
                    };
                    f.to_mut().blocks.at_mut(bi).set(ii, Inst::FCmp(c, w, d, x, y));
                }
            }
            if let Inst::FMulAdd(np, na, w, d, a, b, c) = f.blocks.insts(bi)[ii] {
                let (ac, aa) = (of(c, w), of(a, w));
                if ac.is_none() && aa.is_none() {
                    continue;
                }
                if dead.is_empty() {
                    dead.resize(n, false);
                }
                if ac.is_some() {
                    dead[c.0 as usize] = true;
                }
                // a only: FMSUB / FNMADD negate the first factor (Rn), so a NaN b keeps its sign
                // only when the negation was on a
                if aa.is_some() {
                    dead[a.0 as usize] = true;
                }
                f.to_mut().blocks.at_mut(bi).set(ii, Inst::FMulAdd(np ^ aa.is_some(), na ^ ac.is_some(), w, d, aa.unwrap_or(a), b, ac.unwrap_or(c)));
            }
        }
    }
    if dead.is_empty() { return; }
    let g = f.to_mut();
    for bi in 0..g.blocks.len() {
        let mut b = g.blocks.at_mut(bi);
        let keep: Vec<bool> = b.insts().iter().map(|i| !matches!(i, Inst::FUnary(FUn::Neg, _, d, _) if dead[d.0 as usize])).collect();
        b.retain(|k, _| keep[k]);
    }
}

/// Every FCmp operand that is a single-def +0.0 (Fconst 0) defined elsewhere reads a fresh copy of
/// the constant defined right before the compare instead; the emitter builds none of them
/// (`fcmp s, #0.0`, Gen::zero_cmp).
fn split_zero_compares_cow(f: &mut std::borrow::Cow<'_, Func>) {
    let mut has_zero = false;
    let mut has_cmp = false;
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        has_zero |= matches!(i, Inst::Fconst(_, 0, _));
        has_cmp |= matches!(i, Inst::FCmp(..));
        if has_zero && has_cmp {
            break;
        }
    }
    if !has_zero || !has_cmp {
        return;
    }
    let n = f.vregs.len();
    let mut ndef = vec![0u32; n];
    let mut fz: Vec<Option<bool>> = vec![None; n];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            i.defs(&f.ops, |d| ndef[d.0 as usize] += 1);
            if let Inst::Fconst(d, 0, w) = *i {
                fz[d.0 as usize] = Some(w);
            }
        }
    }
    let zero = |v: VReg| if ndef[v.0 as usize] == 1 { fz[v.0 as usize] } else { None };
    for bi in 0..f.blocks.len() {
        let mut k = 0;
        while k < f.blocks.insts(bi).len() {
            let blk = f.blocks.at(bi);
            if let Inst::FCmp(c, w, d, a, b) = blk.insts[k] {
                let prev_def = |v: VReg, blk: BlockRef<'_>| k > 0 && matches!(blk.insts[k - 1], Inst::Fconst(t, 0, _) if t == v);
                let split = [a, b].map(|op| zero(op) == Some(w) && !prev_def(op, blk) && a != b);
                if !split[0] && !split[1] {
                    k += 1;
                    continue;
                }
                let g = f.to_mut();
                let mut ins = Vec::new();
                let (mut a2, mut b2) = (a, b);
                for (slot, split) in split.into_iter().enumerate() {
                    if split {
                        let t = g.vreg(if w { Cls::F64 } else { Cls::F32 });
                        ins.push(Inst::Fconst(t, 0, w));
                        if slot == 0 {
                            a2 = t;
                        } else {
                            b2 = t;
                        }
                    }
                }
                if !ins.is_empty() {
                    let m = ins.len();
                    let pos = g.blocks.pos(bi).at(k);
                    g.blocks.at_mut(bi).set(k, Inst::FCmp(c, w, d, a2, b2));
                    g.blocks.at_mut(bi).splice(k..k, ins, pos);
                    k += m;
                }
            }
            k += 1;
        }
    }
}

/// What a function holds of what the emitter's zero analyses look for (`zero_sources`).
#[derive(Default)]
struct ZeroSources {
    /// an integer cast, a byte / bit reverse or a narrow right shift: what reads
    /// passes::zero_above and regalloc::sign_above
    casts: bool,
    /// a zero vector, a FromLo64 or an f32 load (VI_ZERO_VEC, VI_F32_LOAD)
    vectors: bool,
    /// an integer or float +0 constant (VI_ZERO_VAL, as the zero vectors)
    constants: bool,
    /// a float +0 constant (VI_ZERO_CMP)
    float_constants: bool,
    /// a scalar or vector min/max that could consult quiet_fp_vregs
    minmax: bool,
    /// an FpEnv write (disables quiet_fp_vregs)
    fp_env: bool,
    /// an operation whose result's upper bits may go unread (passes::low_bits_only's `narrow`:
    /// without one it answers false for every value)
    narrow: bool,
}

/// One scan for all of them.
fn zero_sources(f: &Func) -> ZeroSources {
    let mut s = ZeroSources::default();
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        match i {
            Inst::Conv(Conv::IntToInt(_), ..) | Inst::IBit(BitOp::Bswap | BitOp::Rev, ..) => s.casts = true,
            Inst::IBin(IOp::Shr, it, ..) | Inst::IBinI(IOp::Shr, it, ..) if it.bits < 64 && *it != U32 => s.casts = true,
            Inst::VConst(_, 0) | Inst::VX(VX::FromLo64, ..) | Inst::Load(Mem::F32, ..) | Inst::LoadX(Mem::F32, ..) => s.vectors = true,
            Inst::Iconst(_, 0) => s.constants = true,
            Inst::Fconst(_, 0, _) => {
                s.constants = true;
                s.float_constants = true;
            }
            Inst::FBin(FOp::Min | FOp::Max, ..) | Inst::VX(VX::FMinNum(_) | VX::FMaxNum(_), ..) => s.minmax = true,
            Inst::FpEnv(true, _) => s.fp_env = true,
            _ => {}
        }
        s.narrow |= narrow_result(i);
    }
    s
}

/// passes::low_bits_only's `narrow` operations.
#[inline]
fn narrow_result(i: &Inst) -> bool {
    matches!(i, Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::And | IOp::Or | IOp::Xor, it, ..)
        | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::And | IOp::Or | IOp::Xor, it, ..)
        | Inst::INeg(it, ..) | Inst::INot(it, ..) | Inst::Conv(Conv::IntToInt(it), ..) if it.bits < 64)
}

const QUIET_S: u8 = 1;
const QUIET_D: u8 = 2;

fn quiet_width(wide: bool) -> u8 {
    if wide { QUIET_D } else { QUIET_S }
}

fn quiet_bits(bits: u64, wide: bool) -> u8 {
    // All exponent bits set, quiet bit clear, and a nonzero payload.
    let snan = if wide {
        bits & 0x7ff8_0000_0000_0000 == 0x7ff0_0000_0000_0000 && bits & 0x0007_ffff_ffff_ffff != 0
    } else {
        bits & 0x7fc0_0000 == 0x7f80_0000 && bits & 0x003f_ffff != 0
    };
    if snan { 0 } else { quiet_width(wide) }
}

/// Widths at which every definition guarantees that every lane is free of signaling NaNs.
/// Start at both widths and intersect until even loop-carried copies agree with their inputs.
fn quiet_fp_vregs(options: &relax_session::Options, f: &Func) -> Vec<u8> {
    let instructions = || f.blocks.iter().flat_map(|b| b.insts);
    if crate::stats::opt_off(options, "-quietnan") || !instructions().any(|i| matches!(i, Inst::FBin(FOp::Min | FOp::Max, ..) | Inst::VX(VX::FMinNum(_) | VX::FMaxNum(_), ..)))
        || instructions().any(|i| matches!(i, Inst::FpEnv(true, _))) {
        return Vec::new();
    }
    let n = f.vregs.len();
    let mut defs = vec![0u32; n];
    for p in &f.params {
        defs[p.vreg.0 as usize] += 2;
    }
    for i in instructions() {
        i.defs(&f.ops, |d| defs[d.0 as usize] += 1);
    }
    let mut constants = vec![None; n];
    let mut float_bits = vec![None; n];
    let mut extracts = vec![None; n];
    for i in instructions() {
        match *i {
            Inst::Iconst(d, k) if defs[d.0 as usize] == 1 => constants[d.0 as usize] = Some(k),
            Inst::Conv(Conv::FToBits(w), d, s) if defs[d.0 as usize] == 1 => float_bits[d.0 as usize] = Some((s, w)),
            Inst::VX(VX::Extract(w @ (VW::S | VW::D), _), d, v, _) if defs[d.0 as usize] == 1 => extracts[d.0 as usize] = Some((v, w == VW::D)),
            _ => {}
        }
    }
    let mut q: Vec<_> = defs.iter().map(|&n| if n == 0 { 0 } else { QUIET_S | QUIET_D }).collect();
    for p in &f.params {
        q[p.vreg.0 as usize] = 0;
    }
    loop {
        let mut changed = false;
        for i in instructions() {
            let mask = |v: VReg| q[v.0 as usize];
            let integer_bits = |v: VReg, wide| match (constants[v.0 as usize], float_bits[v.0 as usize]) {
                (Some(k), _) => quiet_bits(k as u64, wide),
                (_, Some((s, w))) if w == wide => mask(s) & quiet_width(wide),
                _ => 0,
            };
            let produced = match *i {
                Inst::Fconst(_, bits, w) => quiet_bits(bits, w),
                Inst::VConst(_, k) => quiet_bits(k as u64, false) | quiet_bits((k as u64) << 32 | k as u64, true),
                Inst::Conv(Conv::F32ToF64, ..) => QUIET_D,
                Inst::Conv(Conv::F64ToF32, ..) => QUIET_S,
                Inst::Conv(Conv::BitsToF(w), _, s) => match extracts[s.0 as usize] {
                    Some((v, wide)) if w == wide => mask(v) & quiet_width(w),
                    _ => 0,
                },
                Inst::Conv(Conv::IntToF(_, w), ..) | Inst::FMulAdd(_, _, w, ..) | Inst::VFma(_, _, _, w, ..)
                | Inst::FBin(FOp::Add | FOp::Sub | FOp::Mul | FOp::Div | FOp::Min | FOp::Max, w, ..)
                | Inst::FUnary(FUn::Sqrt | FUn::Floor | FUn::Ceil | FUn::Trunc | FUn::RoundEven | FUn::RoundAway, w, ..) => quiet_width(w),
                Inst::FBin(FOp::MinLt | FOp::MaxGt, w, _, a, b) => mask(a) & mask(b) & quiet_width(w),
                Inst::FUnary(FUn::Neg | FUn::Abs, w, _, s) => mask(s) & quiet_width(w),
                Inst::Mov(_, s) => mask(s),
                Inst::Sel(_, _, a, b) | Inst::SelCmp(_, _, a, b) => mask(a) & mask(b),
                Inst::VSplat(_, s) | Inst::VExtract(_, s, _) => mask(s) & QUIET_S,
                Inst::VInsert(_, v, _, s) => mask(v) & mask(s) & QUIET_S,
                Inst::VX(op, _, a, b) => match op {
                    VX::FAdd(w, _) | VX::FSub(w, _) | VX::FMul(w, _) | VX::FDiv(w, _) | VX::FMinNum(w) | VX::FMaxNum(w)
                    | VX::FMinNeon(w) | VX::FMaxNeon(w) | VX::FSqrt(w, _) | VX::FRound(w, _) | VX::IToF(w) if matches!(w, VW::S | VW::D) => quiet_width(w == VW::D),
                    VX::FCvtNarrow => QUIET_S,
                    VX::FCvtLo => QUIET_D,
                    VX::FNeg(w) | VX::FAbs(w) if matches!(w, VW::S | VW::D) => mask(a) & quiet_width(w == VW::D),
                    VX::FMinLt(w) | VX::FMaxGt(w) if matches!(w, VW::S | VW::D) => mask(a) & mask(b) & quiet_width(w == VW::D),
                    VX::Splat(w @ (VW::S | VW::D)) => integer_bits(a, w == VW::D),
                    VX::FromLo64 => integer_bits(a, true),
                    VX::Insert(VW::D, _) => mask(a) & integer_bits(b, true),
                    _ => 0,
                },
                // In particular, VSel splices arbitrary bits and can synthesize an sNaN.
                _ => 0,
            };
            i.defs(&f.ops, |d| {
                let old = &mut q[d.0 as usize];
                changed |= *old & !produced != 0;
                *old &= produced;
            });
        }
        if !changed {
            return q;
        }
    }
}

/// Gen::vreg_info flags (bits 0..8; zero_above is bits 8..16, sign_above bits 16..24)
const VI_ZERO_VEC: u32 = 1 << 0;
const VI_ZERO_VAL: u32 = 1 << 1;
const VI_F32_LOAD: u32 = 1 << 2;
const VI_ZERO_CMP: u32 = 1 << 3;
const VI_LOW_ONLY: u32 = 1 << 4;
/// quiet_fp_vregs' widths (QUIET_S / QUIET_D) at this shift
const VI_QUIET_SHIFT: u32 = 5;

/// Gen::vreg_info: the per-value analyses packed into one word per vreg, each analysis run only
/// where the function holds what it looks for (most hold none, and a zero word says that)
fn vreg_facts(options: &relax_session::Options, f: &Func, info: &mut Vec<u32>, kept: &mut GenScratch) {
    let seek = zero_sources(f);
    let nv = f.vregs.len();
    info.clear();
    info.resize(nv, 0);
    let or = |info: &mut Vec<u32>, it: &mut dyn Iterator<Item = u32>| for (w, x) in info.iter_mut().zip(it) { *w |= x };
    if seek.narrow || seek.casts {
        let found;
        let low: &[bool] = if seek.narrow {
            found = crate::passes::low_bits_only(options, f);
            or(info, &mut found.iter().map(|&l| if l { VI_LOW_ONLY } else { 0 }));
            &found
        } else {
            kept.low.clear();
            kept.low.resize(nv, false);
            &kept.low
        };
        if seek.casts {
            or(info, &mut crate::passes::zero_above(options, f, low).into_iter().map(|z| (z as u32) << 8));
            or(info, &mut regalloc::sign_above(options, f, low).into_iter().map(|z| (z as u32) << 16));
        }
    }
    if seek.vectors || seek.constants {
        zero_facts(f, &seek, info, kept);
    }
    if seek.minmax && !seek.fp_env && !crate::stats::opt_off(options, "-quietnan") {
        or(info, &mut quiet_fp_vregs(options, f).into_iter().map(|q| (q as u32) << VI_QUIET_SHIFT));
    }
}

// zero_facts' bits per vreg: defined; defined again; by what (a parameter: by none of them)
const ZF_DEF: u8 = 1 << 0;
const ZF_MORE: u8 = 1 << 1;
const ZF_INT: u8 = 1 << 2;
const ZF_FLOAT: u8 = 1 << 3;
const ZF_VEC: u8 = 1 << 4;
const ZF_F32_LOAD: u8 = 1 << 5;
/// read by something else than a float compare
const ZF_READ: u8 = 1 << 6;

/// The facts of single-definition values, into `info`. VI_ZERO_VEC: an all-zero vector (VConst 0,
/// or FromLo64 of a value defined once as the constant 0). VI_F32_LOAD: an f32 load.
/// VI_ZERO_VAL: zero in every bit (VI_ZERO_VEC's, Iconst 0, Fconst +0.0). VI_ZERO_CMP: a +0.0 read
/// only by float compares.
fn zero_facts(f: &Func, seek: &ZeroSources, info: &mut [u32], kept: &mut GenScratch) {
    let GenScratch { flags, tu, .. } = kept;
    flags.clear();
    flags.resize(f.vregs.len(), 0);
    let def = |flags: &mut [u8], d: VReg, by: u8| {
        let w = &mut flags[d.0 as usize];
        *w |= (*w & ZF_DEF) << 1 | ZF_DEF | by;
    };
    for p in &f.params {
        def(flags, p.vreg, 0);
    }
    for b in &f.blocks {
        for i in b.insts {
            let by = match i {
                Inst::Iconst(_, 0) => ZF_INT,
                Inst::Fconst(_, 0, _) => ZF_FLOAT,
                Inst::VConst(_, 0) => ZF_VEC,
                Inst::Load(Mem::F32, ..) | Inst::LoadX(Mem::F32, ..) => ZF_F32_LOAD,
                _ => 0,
            };
            i.defs(&f.ops, |d| def(flags, d, by));
            if seek.float_constants && !matches!(i, Inst::FCmp(..)) {
                regalloc::for_uses(&f.ops, i, |u| flags[u.0 as usize] |= ZF_READ);
            }
        }
        if seek.float_constants {
            regalloc::term_uses(&f.ops, &b.term, tu);
            for u in tu.iter() {
                flags[u.0 as usize] |= ZF_READ;
            }
        }
    }
    let once = |w: u8| w & (ZF_DEF | ZF_MORE) == ZF_DEF;
    if seek.vectors {
        for i in f.blocks.insts_with(op::VEC) {
            if let Inst::VX(VX::FromLo64, d, k, _) = *i {
                let w = flags[k.0 as usize];
                if w & ZF_INT != 0 && once(w) {
                    flags[d.0 as usize] |= ZF_VEC;
                }
            }
        }
    }
    for (out, &w) in info.iter_mut().zip(flags.iter()) {
        if !once(w) { continue; }
        if w & ZF_VEC != 0 { *out |= VI_ZERO_VEC; }
        if w & ZF_F32_LOAD != 0 { *out |= VI_F32_LOAD; }
        if w & (ZF_INT | ZF_FLOAT | ZF_VEC) != 0 { *out |= VI_ZERO_VAL; }
        if w & (ZF_FLOAT | ZF_READ) == ZF_FLOAT { *out |= VI_ZERO_CMP; }
    }
}

fn words_to_bytes(w: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(w.len() * 4);
    for x in w {
        b.extend_from_slice(&x.to_le_bytes());
    }
    b
}

fn count_classes(f: &Func, vs: &[VReg]) -> (usize, usize) {
    let mut ni = 0;
    let mut nf = 0;
    for v in vs {
        if f.cls(*v) == Cls::I {
            ni += 1;
        } else {
            nf += 1;
        }
    }
    (ni, nf)
}

pub fn compile(options: &relax_session::Options, f: &Func, env: &Env) -> Result<Compiled, String> {
    compile_freq(options, f, env, None)
}

/// A multiplicand that is a splat of a float vreg (`VSplat` of an F32 value, or `VX(Splat(D))` of an
/// F64 value's bits, every vreg single def) is read as that scalar: `VFma(.., a, s, c)` /
/// `VX(FMul(S | D, _), d, a, s)` with `s` of class F32 / F64 (backend-only form, made here just
/// before register allocation) mean every lane times `s`, which the emitter encodes by element
/// (`fmla vd.4s, vn.4s, vm.s[0]`, `fmla vd.2d, vn.2d, vm.d[0]`: no `dup`, no bits move). A splat
/// whose every use is folded goes, with the bits move made only for it. Only `VFma`'s second
/// factor folds: fmls negates Vn, and the NaN of a lane is c's, Vn's, then Vm's
/// (rir::fma_nan_f32), so a splat first factor swapped into Vm would flip the wrong operand's NaN
/// sign. `FMul`'s operand order picks the NaN for the Neon flavour, so only its second operand is
/// folded unless the NaN is the host's; the Intel flavour (its own NaN fix-up) never folds.
/// Right shifts by per-lane amounts (`ShrUV` / `ShrSV`, 32-bit lanes) are `neg` + `ushl` / `sshl`
/// on NEON. Where the amount is `y + c` (`c` a constant splat, the sum read only by the shift: a
/// hash's `x >> ((x >> 28) + 4)`), the amount becomes `-c - y` -- the add a `sub` from the
/// constant `-c`, built next to `c` -- and the shift `ArmUShl` / `ArmSShl` by it; `y - c` becomes
/// `c - y` (no new constant). One instruction fewer per shift.
/// A single-definition `VConst(d, k)` after another single-definition `VConst(c, k)` in the same
/// block: d's uses read c (dominated by c's definition, as d's are), d's definition goes. One
/// movi per block instead of one per use site: the unrolled `[T; N]` inits of box3d stored a
/// fresh zero vector per element. A constant of a long range is still rebuilt at its uses when
/// the allocator spills it (Remat::VConst).
fn share_vconsts_cow(f: &mut std::borrow::Cow<'_, Func>) {
    if f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::VConst(..))).take(2).count() < 2 {
        return;
    }
    let n = f.vregs.len();
    let mut ndef = vec![0u32; n];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            i.defs(&f.ops, |d| ndef[d.0 as usize] += 1);
        }
    }
    let mut to: Vec<u32> = (0..n as u32).collect();
    let mut drop: Vec<(usize, usize)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut seen: Vec<(u32, VReg)> = Vec::new();
        for (ii, i) in b.insts.iter().enumerate() {
            if let Inst::VConst(d, k) = *i {
                if ndef[d.0 as usize] != 1 {
                    continue;
                }
                match seen.iter().find(|e| e.0 == k) {
                    Some(&(_, c)) => {
                        to[d.0 as usize] = c.0;
                        drop.push((bi, ii));
                    }
                    None => seen.push((k, d)),
                }
            }
        }
    }
    if drop.is_empty() {
        return;
    }
    let g = f.to_mut();
    for &(bi, ii) in drop.iter().rev() {
        g.blocks.at_mut(bi).remove(ii);
    }
    let m = |v: VReg| if (v.0 as usize) < n { VReg(to[v.0 as usize]) } else { v };
    for bi in 0..g.blocks.len() {
        let mut b = g.blocks.at_mut(bi);
        for i in b.insts_mut().iter_mut() {
            // Only the removed single definitions have a non-identity mapping.
            i.vregs_mut(&mut g.ops, |v| *v = m(*v));
        }
        match &mut b.term {
            Term::Branch(c, ..) | Term::Switch(c, _) => *c = m(*c),
            t @ any_ret!() => t.vregs_mut(&mut g.ops, |x| *x = m(*x)),
            _ => {}
        }
    }
    g.dbg_map_vregs(&|v| Some(m(v)));
}

fn fold_shift_amounts_cow(f: &mut std::borrow::Cow<'_, Func>) {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::VX(VX::ShrUV(VW::S) | VX::ShrSV(VW::S), ..)))) {
        return;
    }
    let n = f.vregs.len();
    let mut ndef = vec![0u32; n];
    let mut nuse = vec![0u32; n];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            i.defs(&f.ops, |d| ndef[d.0 as usize] += 1);
            regalloc::for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    // single-definition values: their defining instruction (block, index); constants' bits
    let mut at: Vec<(u32, u32)> = vec![(u32::MAX, 0); n];
    let mut konst: Vec<Option<u32>> = vec![None; n];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            i.defs(&f.ops, |d| {
                if ndef[d.0 as usize] == 1 {
                    at[d.0 as usize] = (bi as u32, ii as u32);
                }
            });
            if let Inst::VConst(d, k) = i {
                if ndef[d.0 as usize] == 1 {
                    konst[d.0 as usize] = Some(*k);
                }
            }
        }
    }
    let is_k = |v: VReg| konst[v.0 as usize].is_some();
    // constant vreg -> its negation's vreg (built right after it)
    let mut neg: Vec<(VReg, VReg)> = Vec::new();
    for bi in 0..f.blocks.len() {
        for ii in 0..f.blocks.insts(bi).len() {
            let Inst::VX(op @ (VX::ShrUV(VW::S) | VX::ShrSV(VW::S)), d, x, a) = f.blocks.insts(bi)[ii] else { continue };
            if ndef[a.0 as usize] != 1 || nuse[a.0 as usize] != 1 || at[a.0 as usize].0 == u32::MAX {
                continue;
            }
            let (ab, ai) = at[a.0 as usize];
            let amount = match f.blocks.insts(ab as usize)[ai as usize] {
                // -(y + c) = (-c) - y
                Inst::VX(VX::Add(VW::S), _, y, k) if is_k(k) && !is_k(y) => Some((y, k, true)),
                Inst::VX(VX::Add(VW::S), _, k, y) if is_k(k) && !is_k(y) => Some((y, k, true)),
                // -(y - c) = c - y
                Inst::VX(VX::Sub(VW::S), _, y, k) if is_k(k) && !is_k(y) => Some((y, k, false)),
                _ => None,
            };
            let Some((y, k, negate)) = amount else { continue };
            let g = f.to_mut();
            let from = if negate {
                match neg.iter().find(|e| e.0 == k) {
                    Some(e) => e.1,
                    None => {
                        let m = g.vreg(Cls::V128);
                        neg.push((k, m));
                        m
                    }
                }
            } else {
                k
            };
            g.blocks.at_mut(ab as usize).set(ai as usize, Inst::VX(VX::Sub(VW::S), a, from, y));
            let sh = if let VX::ShrUV(_) = op { VX::ArmUShl(VW::S) } else { VX::ArmSShl(VW::S) };
            g.blocks.at_mut(bi).set(ii, Inst::VX(sh, d, x, a));
        }
    }
    if neg.is_empty() { return; }
    let g = f.to_mut();
    // the negated constants, each right after its constant (it dominates every use of that one);
    // later positions of a block first, so earlier indices stay valid
    let mut ins: Vec<(u32, u32, Inst)> = neg.iter().map(|&(k, m)| (at[k.0 as usize].0, at[k.0 as usize].1 + 1, Inst::VConst(m, konst[k.0 as usize].unwrap().wrapping_neg()))).collect();
    ins.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
    for (bi, ii, i) in ins {
        let mut b = g.blocks.at_mut(bi as usize);
        let p = b.pos().at(ii as usize - 1);
        b.insert(ii as usize, i, p);
    }
}

/// Whether an access moves over `i` (schedule_pairs_cow): a value instruction (no memory, no
/// call, no trap on arm64, no state), and for a load also a plain load.
fn vpair_crosses(i: &Inst, load: bool) -> bool {
    match i {
        Inst::Iconst(..) | Inst::Fconst(..) | Inst::Mov(..) | Inst::IBin(..) | Inst::IBinI(..) | Inst::INeg(..) | Inst::INot(..) | Inst::IBit(..)
        | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..) | Inst::Conv(..) | Inst::SlotAddr(..) | Inst::Addr(..)
        | Inst::FnAddr(..) | Inst::Sel(..) | Inst::SelCmp(..) | Inst::FMulAdd(..) | Inst::VSel(..) | Inst::VFma(..) | Inst::VSplat(..) | Inst::VConst(..)
        | Inst::VExtract(..) | Inst::VInsert(..) | Inst::VAny(..) | Inst::VShuffle(..) | Inst::VX(..) | Inst::VX3(..) => true,
        Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) => load,
        _ => false,
    }
}

/// Signedness affects a word load's extension, but neither a store nor a full register load.
fn pair_compatible(a: Mem, b: Mem, load: bool, fold: bool) -> bool {
    if a == b {
        return !load || a != Mem::Int(4, true) || fold;
    }
    fold && (matches!((a, b), (Mem::Int(8, _), Mem::Int(8, _)))
        || !load && matches!((a, b), (Mem::Int(4, _), Mem::Int(4, _))))
}

/// Schedule pairs before allocation, moving the second load earlier or the first store later.
/// A load can cross values and ordinary loads. A store can cross only values. The search and
/// the rotation both touch at most eight neighbours, including in large unrolled blocks.
fn schedule_pairs_cow(f: &mut std::borrow::Cow<'_, Func>, vectors: bool, scalars: bool, fold: bool) {
    const WINDOW: usize = 8;
    let access = |i: &Inst| match *i {
        Inst::VLoad(d, b, o) if vectors => Some((true, None, d, b, o)),
        Inst::VStore(b, o, s) if vectors => Some((false, None, s, b, o)),
        Inst::Load(m, d, b, o) if scalars => Some((true, Some(m), d, b, o)),
        Inst::Store(m, b, o, s) if scalars => Some((false, Some(m), s, b, o)),
        _ => None,
    };
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].may_have(op::LOAD | op::STORE) { continue; }
        let mut ii = 0;
        while ii + 1 < f.blocks.insts(bi).len() {
            let insts = f.blocks.insts(bi);
            let i = ii;
            ii += 1;
            let Some((load, mem, v, base, off)) = access(&insts[i]) else { continue };
            if load && v == base { continue; }
            let width = match mem {
                None => 16,
                Some(Mem::Int(8, _) | Mem::F64) => 8,
                Some(Mem::Int(4, _) | Mem::F32) => 4,
                _ => continue,
            };
            for j in i + 1..insts.len().min(i + 1 + WINDOW) {
                if let Some((l, m, w, b, o)) = access(&insts[j]) {
                    let compatible = match (mem, m) {
                        (None, None) => true,
                        (Some(a), Some(b)) => pair_compatible(a, b, load, fold),
                        _ => false,
                    };
                    if load == l && base == b && off.abs_diff(o) == width && compatible {
                        if j == i + 1 {
                            ii += 1;
                            break;
                        }
                        if load && (w == base || w == v) { break; }
                        let mut hazard = false;
                        let moved = if load { w } else { v };
                        for x in &insts[i + 1..j] {
                            x.defs(&f.ops, |d| hazard |= d == base || d == moved);
                            if load { regalloc::for_uses(&f.ops, x, |u| hazard |= u == w); }
                        }
                        if hazard { break; }
                        let mut blk = f.to_mut().blocks.at_mut(bi);
                        if load {
                            blk.move_inst(j, i + 1);
                            ii += 1;
                        } else {
                            blk.move_inst(i, j - 1);
                            ii = i;
                        }
                        break;
                    }
                }
                if !vpair_crosses(&insts[j], load) { break; }
            }
        }
    }
}

fn fold_lane_splats_cow(f: &mut std::borrow::Cow<'_, Func>) {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::VSplat(..) | Inst::VX(VX::Splat(VW::D), ..)))) {
        return;
    }
    let n = f.vregs.len();
    // the splatted float scalar of a vector vreg; of an f64 splat first its bits vreg
    let mut splat: Vec<Option<VReg>> = vec![None; n];
    let mut bits_of: Vec<Option<VReg>> = vec![None; n];
    let mut ndef = vec![0u32; n];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    // 32-bit constants (f32 bits / integers) by vreg
    let mut k32: Vec<Option<u32>> = vec![None; n];
    for b in &f.blocks {
        for i in b.insts {
            i.defs(&f.ops, |d| ndef[d.0 as usize] += 1);
            match *i {
                Inst::VSplat(d, s) if f.cls(s) == Cls::F32 => splat[d.0 as usize] = Some(s),
                Inst::VX(VX::Splat(VW::D), d, x, y) if x == y && f.cls(x) == Cls::I => splat[d.0 as usize] = Some(x),
                Inst::Conv(Conv::FToBits(true), d, s) => bits_of[d.0 as usize] = Some(s),
                Inst::Fconst(d, bits, false) => k32[d.0 as usize] = Some(bits as u32),
                Inst::Iconst(d, k) => k32[d.0 as usize] = Some(k as u32),
                _ => {}
            }
        }
    }
    // a splat of a single-def constant is a vector constant (movi / fmov .4s #imm / one literal
    // load, rematerialised at its uses: `fmov d31, xzr; dup v.4s, v31.s[0]` was a 0.0 splat)
    let kof = |s: VReg| if ndef[s.0 as usize] == 1 { k32[s.0 as usize] } else { None };
    // the bits vregs of the f64 splats
    let mut feeds = vec![false; n];
    let wide: Vec<bool> = f.vregs.iter().map(|c| c.cls() == Cls::F64).collect();
    for v in 0..n {
        if let Some(s) = splat[v] {
            splat[v] = match f.cls(s) {
                Cls::F32 if kof(s).is_none() => Some(s),
                // an f64 splat: of the bits of a single-def f64 (never an integer's bits)
                Cls::I if ndef[s.0 as usize] == 1 => bits_of[s.0 as usize].filter(|r| wide[r.0 as usize]),
                _ => None,
            };
            if splat[v].is_some() && f.cls(s) == Cls::I {
                feeds[s.0 as usize] = true;
            }
        }
    }
    // both single-def: the scalar holds the splatted value wherever the splat is read; f64
    // splats fold into the .2d forms, f32 ones into the .4s forms
    let of = |v: VReg, w: bool| {
        let s = if ndef[v.0 as usize] == 1 { splat[v.0 as usize].filter(|s| ndef[s.0 as usize] == 1) } else { None };
        s.filter(|s| wide[s.0 as usize] == w)
    };
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for ii in 0..f.blocks.insts(bi).len() {
            let folded = match f.blocks.insts(bi)[ii] {
                Inst::VSplat(d, s) => kof(s).map(|k| Inst::VConst(d, k)),
                Inst::VFma(np, na, keep, w, d, a, b, c) => of(b, w).map(|s| Inst::VFma(np, na, keep, w, d, a, s, c)),
                Inst::VX(op @ VX::FMul(w @ (VW::S | VW::D), nb), d, a, b) if a != b && nb != NanBits::Intel => {
                    if let Some(s) = of(b, w == VW::D) {
                        Some(Inst::VX(op, d, a, s))
                    } else if let (Some(s), NanBits::Host) = (of(a, w == VW::D), nb) {
                        Some(Inst::VX(op, d, b, s))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(i) = folded {
                f.to_mut().blocks.at_mut(bi).set(ii, i);
                changed = true;
            }
        }
    }
    if !changed { return; }
    /// Removes the instructions `dead` picks given which vregs are read.
    fn drop_dead(g: &mut Func, dead: &dyn Fn(&Inst, &[bool]) -> bool) {
        let mut used = vec![false; g.vregs.len()];
        let mut t = Vec::new();
        for b in &g.blocks {
            for i in b.insts {
                regalloc::for_uses(&g.ops, i, |u| used[u.0 as usize] = true);
            }
            regalloc::term_uses(&g.ops, &b.term, &mut t);
            for u in &t {
                used[u.0 as usize] = true;
            }
        }
        for bi in 0..g.blocks.len() {
            let mut b = g.blocks.at_mut(bi);
            let keep: Vec<bool> = b.insts().iter().map(|i| !dead(i, &used)).collect();
            if keep.iter().all(|k| *k) {
                continue;
            }
            b.retain(|k, _| keep[k]);
        }
    }
    let g = f.to_mut();
    // splats left without uses go (they are pure), then the f64 bits moves made only for them
    drop_dead(g, &|i, used| matches!(*i, Inst::VSplat(d, _) | Inst::VX(VX::Splat(VW::D), d, ..) if splat[d.0 as usize].is_some() && !used[d.0 as usize]));
    drop_dead(g, &|i, used| matches!(*i, Inst::Conv(Conv::FToBits(true), x, _) if feeds[x.0 as usize] && !used[x.0 as usize]));
}

/// Whether the emitter encodes `op` (the legaliser expands the lane-wise ops it does not).
pub fn vx_native(op: VX) -> bool {
    use VW::*;
    match op {
        VX::Add(_) | VX::Sub(_) | VX::CmpEq(_) | VX::CmpGtS(_) | VX::And | VX::Or | VX::Xor | VX::AndNot => true,
        VX::AddSatU(_) | VX::SubSatU(_) | VX::AddSatS(_) | VX::SubSatS(_) | VX::Abs(_) | VX::Neg(_) => true,
        VX::MinS(_) | VX::MaxS(_) | VX::MinU(_) | VX::MaxU(_) => true,
        VX::MulLo(w) | VX::AvgU(w) => w != D,
        VX::ShlI(..) | VX::ShrUI(..) | VX::ShrSI(..) | VX::ShlV(_) | VX::ShrSV(_) | VX::ShrUV(_) => true,
        VX::ICmp(..) | VX::UCmp(..) => true,
        VX::FAdd(w, _) | VX::FSub(w, _) | VX::FMul(w, _) | VX::FDiv(w, _) | VX::FSqrt(w, _) => matches!(w, S | D),
        VX::FMinLt(w) | VX::FMaxGt(w) | VX::FMinNeon(w) | VX::FMaxNeon(w) | VX::FMinNum(w) | VX::FMaxNum(w) | VX::FCmp(_, w) => matches!(w, S | D),
        VX::FNeg(w) | VX::FAbs(w) | VX::FRound(w, _) | VX::FToI(w) | VX::IToF(w) => matches!(w, S | D),
        VX::Narrow(w) => w != B,
        VX::FCvtNarrow | VX::FCvtLo | VX::MoveMask(_) => true,
        _ => true,
    }
}

/// What a body holds of what the rewrites before register allocation look for, collected in one
/// walk before the first of them. A gate that says no: that rewrite would change nothing, also
/// after the ones before it, which remove instructions (a constant hoisted out of its block, a
/// folded negation or splat) and turn constant operands into immediates or back.
/// RELAX_OPT=-prescan: every rewrite runs.
#[derive(Clone, Copy)]
struct PreRaMask(u32);

const _: () = assert!(std::mem::size_of::<PreRaMask>() == 4 && !std::mem::needs_drop::<PreRaMask>());

impl PreRaMask {
    const ALL: PreRaMask = PreRaMask(u32::MAX);
    /// a block that jumps to itself or to one before it
    const BACK_EDGE: u32 = 1 << 0;
    const BRANCH: u32 = 1 << 1;
    const JUMP: u32 = 1 << 2;
    const CMP: u32 = 1 << 3;
    const SEL: u32 = 1 << 4;
    const ICONST: u32 = 1 << 5;
    const FCONST: u32 = 1 << 6;
    const FZERO: u32 = 1 << 7;
    /// an operation that could take a constant operand as an immediate
    const REG_OP: u32 = 1 << 8;
    /// an operation with an immediate
    const IMM_OP: u32 = 1 << 9;
    /// a counter step by an immediate, and one by a register (a constant may be in it)
    const STEP: u32 = 1 << 10;
    const REG_STEP: u32 = 1 << 11;
    const FNEG: u32 = 1 << 12;
    const FCMP: u32 = 1 << 13;
    const FMA: u32 = 1 << 14;
    const SPLAT: u32 = 1 << 15;
    const VCONST: u32 = 1 << 16;
    const VCONST_2: u32 = 1 << 17;
    /// a right shift of 32-bit lanes by per-lane amounts
    const LANE_SHIFT: u32 = 1 << 18;
    /// an indexed access with a displacement
    const INDEXED: u32 = 1 << 19;
    /// an f64's bits taken in a block that may hold a vector op
    const F64_BITS: u32 = 1 << 20;

    fn of(f: &Func) -> PreRaMask {
        let mut m = 0;
        for (bi, b) in f.blocks.iter().enumerate() {
            m |= match b.term {
                Term::Branch(..) => Self::BRANCH,
                Term::Jump(_) => Self::JUMP,
                _ => 0,
            };
            if m & Self::BACK_EDGE == 0 && b.term.succs(&f.ops).any(|t| t as usize <= bi) { m |= Self::BACK_EDGE; }
            if b.may_have(op::CMP) { m |= Self::CMP; }
            if b.may_have(op::SEL) { m |= Self::SEL; }
            let vec = b.may_have(op::VEC);
            // the block's last add or subtract: its result, what it may step, and the bit it is
            let mut step: Option<(VReg, VReg, VReg, u32)> = None;
            for i in b.insts {
                match *i {
                    Inst::Iconst(..) => m |= Self::ICONST,
                    Inst::IBinI(op, _, t, x, _) => {
                        m |= Self::IMM_OP;
                        if matches!(op, IOp::Add | IOp::Sub) {
                            if t == x { m |= Self::STEP; }
                            step = Some((t, x, x, Self::STEP));
                        }
                    }
                    Inst::IBin(op, _, t, x, y) => {
                        m |= Self::REG_OP;
                        if matches!(op, IOp::Add | IOp::Sub) {
                            if t == x || t == y { m |= Self::REG_STEP; }
                            step = Some((t, x, y, Self::REG_STEP));
                        }
                    }
                    // (not only right after the step: what is between may go)
                    Inst::Mov(d, s) => if let Some((t, x, y, bit)) = step {
                        if s == t && (d == x || d == y) { m |= bit; }
                    },
                    Inst::ICmp(..) => m |= Self::REG_OP,
                    Inst::ICmpI(..) => m |= Self::IMM_OP,
                    Inst::LoadX(.., o) | Inst::StoreX(.., o, _) | Inst::VLoadX(.., o) | Inst::VStoreX(.., o, _) if o != 0 => m |= Self::INDEXED,
                    Inst::Fconst(_, bits, _) => m |= Self::FCONST | if bits == 0 { Self::FZERO } else { 0 },
                    Inst::FCmp(..) => m |= Self::FCMP,
                    Inst::FMulAdd(..) => m |= Self::FMA,
                    Inst::FUnary(FUn::Neg, ..) => m |= Self::FNEG,
                    Inst::VSplat(..) | Inst::VX(VX::Splat(VW::D), ..) => m |= Self::SPLAT,
                    Inst::VX(VX::ShrUV(VW::S) | VX::ShrSV(VW::S), ..) => m |= Self::LANE_SHIFT,
                    Inst::VConst(..) => m |= if m & Self::VCONST != 0 { Self::VCONST_2 } else { Self::VCONST },
                    Inst::Conv(Conv::FToBits(true), ..) if vec => m |= Self::F64_BITS,
                    _ => {}
                }
            }
        }
        PreRaMask(m)
    }

    fn any(self, bits: u32) -> bool {
        self.0 & bits != 0
    }
    fn all(self, bits: u32) -> bool {
        self.0 & bits == bits
    }
    /// fold_fma_negs_cow
    fn fma_negs(self) -> bool {
        self.any(Self::FNEG) && self.any(Self::FMA | Self::FCMP)
    }
    /// split_zero_compares_cow
    fn zero_compares(self) -> bool {
        self.all(Self::FZERO | Self::FCMP)
    }
    /// share_vconsts_cow (fold_lane_splats_cow makes vector constants)
    fn vconsts(self) -> bool {
        self.any(Self::VCONST_2 | Self::SPLAT)
    }
    /// regalloc::hoist_loop_consts_cow
    fn hoist(self) -> bool {
        if self.any(Self::BACK_EDGE) { self.any(Self::ICONST | Self::FCONST | Self::IMM_OP) } else { self.all(Self::ICONST | Self::REG_OP) }
    }
    /// regalloc::sink_increments_cow (the hoist makes `x + k` of `x + c`)
    fn steps(self) -> bool {
        self.any(Self::STEP) || self.all(Self::REG_STEP | Self::ICONST)
    }
    /// regalloc::compares_into_readers_cow. A jump to a block that only branches on a constant
    /// bool needs no compare; that block may be empty only once its constants are hoisted.
    fn readers(self) -> bool {
        self.any(Self::CMP) && self.any(Self::SEL | Self::BRANCH) || self.all(Self::BRANCH | Self::JUMP | Self::ICONST)
    }
}

/// `compile` with measured block frequencies of `f` (0..=1 of its hottest block, per block), which
/// the register allocator weighs uses by instead of loop depth.
pub fn compile_freq(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>) -> Result<Compiled, String> {
    compile_freq_tls(options, f, env, freq, TLS_BYTE_OFFSET, Dispatch::Legacy, false)
}

/// `compile_freq` for the dispatch contract `dispatch` (`compile_freq`'s is `Dispatch::Legacy`).
/// Both emitters (fast_emit_arm64.rs and the regular path) share it.
pub fn compile_dispatch(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>, dispatch: Dispatch) -> Result<Compiled, String> {
    compile_freq_tls(options, f, env, freq, TLS_BYTE_OFFSET, dispatch, false)
}

/// Emit an unlinked cache body for a native Linux runtime. Only the receiver
/// knows the TLS key, slow path and symbol values.
pub fn compile_linux_cache(options: &relax_session::Options, f: &Func, classes: &[u8], freq: Option<&[f32]>) -> Result<Compiled, String> {
    if f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i,
        Inst::Addr(_, s) if s.id as usize >= classes.len()))
    {
        return Err(format!("{} needs complete address classes", f.name()));
    }
    // SymClass::of only indexes Addr symbols. The slice covers those IDs and
    // remains live through allocation, retries and final emission.
    let sym_class = if classes.is_empty() { 0 } else { classes.as_ptr() as u64 };
    let env = Env { near: true, sym_class, ..Env::standalone(true) };
    compile_freq_tls(options, f, &env, freq, true, Dispatch::Legacy, false)
}

/// Standalone position-independent code. Addresses use page-relative instruction
/// pairs so the loader never has to write into executable pages.
pub fn compile_pic(options: &relax_session::Options, f: &Func, freq: Option<&[f32]>) -> Result<Compiled, String> {
    if f.baseline() {
        return Err("position-independent emission requires optimized RIR".into());
    }
    let env = Env { near: true, ..Env::standalone(true) };
    compile_freq_tls(options, f, &env, freq, TLS_BYTE_OFFSET, Dispatch::Legacy, true)
}

fn compile_freq_tls(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>, tls_byte_offset: bool, dispatch: Dispatch, pic: bool) -> Result<Compiled, String> {
    compile_isa_tls(options, f, env, freq, tls_byte_offset, dispatch, pic).map(|(c, _)| c)
}

/// The optional extensions in `used` that code for `options`' target may not use (empty: it runs
/// on every CPU `options` names).
pub fn isa_excess(options: &relax_session::Options, used: &relax_session::options::CpuFeatures) -> Vec<&'static str> {
    let mut out = Vec::new();
    if used.arm_lse == Some(true) && !target_lse_atomics(options) {
        out.push("lse");
    }
    if used.arm_dotprod == Some(true) && !target_dotprod(options) {
        out.push("dotprod");
    }
    out
}

/// `compile_freq_tls`, and the optional extensions the code uses.
fn compile_isa_tls(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>, tls_byte_offset: bool, dispatch: Dispatch, pic: bool) -> Result<(Compiled, relax_session::options::CpuFeatures), String> {
    let _warm = crate::probe::backend(f.name());
    let _cost_codegen = crate::probe::phase(5);
    crate::probe::size(f);
    // vector ops without an instruction sequence here become per-lane scalar code
    // (RELAX_OPT=-vxnative: every expandable op, the legaliser's reference meaning); dot products
    // only where the target CPU has them
    let all = crate::stats::opt_off(options, "-vxnative");
    let dot = target_dotprod(options);
    let native = |op| !all && vx_native(op) && (dot || !matches!(op, VX::SDot | VX::UDot));
    // what the legalisers below look for; None: the body is no longer the one walked here
    // (a baseline body is mostly the streaming emitter's, which has no use for it)
    let mut legal = (!f.baseline()).then(crate::legal::LegalFeatures::default);
    for b in &f.blocks {
        for i in b.insts {
            if let Some(l) = &mut legal {
                l.note(i, &|_| false, false, &native, !all);
            }
            if matches!(i, Inst::Cpuid(..) | Inst::Xgetbv(..)) {
                return Err(format!("{}: CPUID/XGETBV require x86_64; unsupported on arm64", f.name()));
            }
            // (before either emitter: neither may emit a probe under the immutable contract)
            if dispatch != Dispatch::Legacy && matches!(i, Inst::Coverage { .. }) {
                return Err(format!("{}: a coverage probe is patched in place and names its bitmap's host address: not under the immutable dispatch ABI", f.name()));
            }
            if let Some(CallRef { callee: c, rets: r, .. }) = f.ops.as_call(i) {
                if !matches!(c, Callee::Asm(_)) {
                    let (ri, rf) = count_classes(f, r);
                    if ri > 2 || rf > 2 {
                        return Err(format!("{}: call with more than 2 integer or 2 float results", f.name()));
                    }
                }
            }
        }
    }
    // a baseline body: the Tier-1.5 streaming emitter (fast_emit_arm64.rs) unless it declines
    if f.baseline() && !crate::stats::opt_off(options, "-fastbase") {
        // (it takes no read-modify-write atomic and no vector op: no optional extension)
        if let Some(c) = fast_emit::try_compile(options, f, env, tls_byte_offset) {
            return Ok((c, Default::default()));
        }
    }
    // Single Cow<'_, Func> across all backend pre-RA rewrites: at most one Func clone across the
    // whole pipeline and old copies are dropped immediately rather than held live on the stack.
    let mut cur: std::borrow::Cow<'_, Func> = std::borrow::Cow::Borrowed(f);
    // 512-bit vectors (the x64 vectoriser's) as their 256-bit halves, which go on as 128-bit ones
    if cur.vregs.iter().any(|i| i.cls() == Cls::V512) {
        crate::legal::split_v512(cur.to_mut());
        legal = None;
    }
    // masked vector accesses (the x64 vectoriser's, AVX-512) as per-lane code: new blocks, whose
    // frequencies are their blocks'
    let mut vmask_freq: Option<Vec<f32>> = None;
    if legal.map_or_else(|| crate::legal::lowers_vmask(&cur, &|_| false), |l| l.vmask) {
        let origin = crate::legal::lower_vmask(cur.to_mut(), &|_| false).expect("a masked access to lower");
        legal = None;
        vmask_freq = freq.map(|fr| origin.iter().map(|&b| fr.get(b as usize).copied().unwrap_or(0.0)).collect());
    }
    let freq = vmask_freq.as_deref().or(freq);
    // 256-bit vectors (the x64 vectoriser's) as their 128-bit halves
    if cur.vregs.iter().any(|i| i.cls() == Cls::V256) {
        crate::legal::split_v256(cur.to_mut());
        legal = None;
    }
    // the x86 rule's negated fused multiply-add operands (keep_nan): negations of the non-NaN
    // lanes, as fmla/fmls negate NaNs too (legal.rs)
    if legal.map_or_else(|| crate::legal::has_fma_negations(&cur, false), |l| l.fma_negations) {
        crate::legal::expand_fma_negations(cur.to_mut(), false);
        legal = None;
    }
    if legal.map_or_else(|| crate::legal::needed(&cur, &native, !all), |l| l.expands) {
        crate::legal::legalize(cur.to_mut(), &native, !all);
    }
    // tests an edge already decides; a string match becomes a chain on its length
    edges::thread_edges_cow(options, &mut cur);
    // chains of compares of one value against constants: jump tables, bit tests, binary search
    let mut freq_owned: Option<Vec<f32>> = None;
    if let Some((g, origin)) = crate::switch::lower_switches_with_dense(
        options, &cur, crate::switch::MIN_TABLE_CLUSTERS_ARM64, crate::switch::MIN_DENSE_LOOP_TABLE_ARM64, false,
    ) {
        cur = std::borrow::Cow::Owned(g);
        if let Some(fr) = freq {
            freq_owned = Some(origin.iter().map(|b| fr.get(*b as usize).copied().unwrap_or(0.0)).collect());
        }
    }
    let mode = regalloc::allocation_mode(&cur, env.opt_regs || cur.full(), matches!(dispatch, Dispatch::Immutable(_)));
    let thorough = matches!(mode, regalloc::Mode::Single | regalloc::Mode::Split);
    // never-run blocks behind the hot ones (the switch lowering's re-layout is by shape)
    if thorough {
        let cur_freq = freq_owned.as_deref().or(freq);
        if let Some((g, fr)) = regalloc::sink_cold_blocks(options, &cur, cur_freq) {
            cur = std::borrow::Cow::Owned(g);
            freq_owned = fr;
        }
    }
    let freq = freq_owned.as_deref().or(freq);
    let _cost_ra = crate::probe::phase(9);
    let t_ra = crate::stats::pass_clock();
    let folds = !cur.baseline() && mode != regalloc::Mode::Linear;
    let pre = if !(folds || thorough) || crate::stats::opt_off(options, "-prescan") { PreRaMask::ALL } else { PreRaMask::of(&cur) };
    if folds {
        // For A/B comparisons, start each rewrite with a fresh borrow of the preceding result.
        let separate = crate::stats::opt_off(options, "-a64cow");
        let mut rewrite = |pass: fn(&mut std::borrow::Cow<'_, Func>)| {
            if separate {
                let mut next = std::borrow::Cow::Borrowed(&*cur);
                pass(&mut next);
                if let std::borrow::Cow::Owned(g) = next {
                    cur = std::borrow::Cow::Owned(g);
                }
            } else {
                pass(&mut cur);
            }
        };
        // negations read only by a fused multiply-add: its sign flags (fmsub / fnmadd / fnmsub)
        if pre.fma_negs() { rewrite(fold_fma_negs_cow); }
        // compares with a shared +0.0: each its own adjacent constant (fcmp #0.0; the shared zero
        // no longer holds a register over the function)
        if pre.zero_compares() { rewrite(split_zero_compares_cow); }
        // f32 / f64 splats read only by multiplies: the by-element forms (fmla / fmls / fmul v, v,
        // v.s[0] / v.d[0])
        if pre.any(PreRaMask::SPLAT) { rewrite(fold_lane_splats_cow); }
        // a vector constant made again in its block (an unrolled array init's zero per element):
        // the first one's register
        if pre.vconsts() && !crate::stats::opt_off(options, "-a64vconst") {
            rewrite(share_vconsts_cow);
        }
        // right shifts by `y + c`: ushl / sshl by `-c - y` (no neg per shift)
        if pre.any(PreRaMask::LANE_SHIFT) { rewrite(fold_shift_amounts_cow); }
        // immediates arm64 cannot encode and float constants, inside loops: registers set up once
        if pre.hoist() { regalloc::hoist_loop_consts_cow(&mut cur, &imm_fits, true, true, freq); }
        // indexed accesses with displacements on one base and index: one address register
        if pre.any(PreRaMask::INDEXED) { regalloc::share_index_bases_cow(&mut cur); }
    }
    if thorough {
        // counter steps after the last read of the old value (no copy per iteration)
        if pre.steps() { regalloc::sink_increments_cow(options, &mut cur); }
        // branches and selects on their compares' flags (cmp + b.cond, cmp + csel)
        if pre.readers() { regalloc::compares_into_readers_cow(options, &mut cur, arm64_sel_ok); }
        // add / sub overflow checks on the op's own flag (cmn / cmp; b.vs); no flag-setting multiply
        regalloc::overflows_into_branches_cow(options, &mut cur, false);
        // a slot's address + k read as a base: off the frame, whoever else holds the address
        regalloc::own_slot_bases_cow(options, &mut cur);
        // an f64's bits next to the vector build that reads them: a lane move between float registers
        if pre.any(PreRaMask::F64_BITS) { regalloc::sink_bit_moves_cow(options, &mut cur); }
    }
    if folds && isel_flags(options) & A64_FUSE != 0 {
        let held = cur.blocks.op_mask();
        if held & op::MOV != 0 && !crate::stats::opt_off(options, "-a64copy") {
            merge_copies_cow(&mut cur);
        }
        let vectors = !crate::stats::opt_off(options, "-a64vpair");
        let scalars = !crate::stats::opt_off(options, "-sched");
        if (vectors || scalars) && held & (op::LOAD | op::STORE) != 0 {
            schedule_pairs_cow(&mut cur, vectors, scalars, !crate::stats::opt_off(options, "-armfold"));
        }
    }
    // the backend-internal rewrites above run after the last pipeline verify
    cur.verify_after("arm64 backend rewrites (legalize/switch/folds/hoist/share/sink)")?;
    let cfg = RegConfig { sym_class: env.sym_class, ..reg_config_for_func(options, &cur) };
    let (split, mut al0, split_freq) = regalloc::allocate_mode(options, &cur, &cfg, mode, freq);
    let freq = if split.is_some() { split_freq.as_deref() } else { freq };
    if let Some(g) = split {
        cur = std::borrow::Cow::Owned(g);
        cur.verify_after("split_loops")?;
    }
    let f = &*cur;
    crate::remark::note_spills(f, &al0);
    crate::stats::pass_time(11, t_ra);
    drop(_cost_ra);
    let alloc_sig = regalloc::alloc_sig(&al0);
    regalloc::trace_alloc(f, &al0);
    // the allocation checker (RELAX_OPT=+checkra; gates, fuzzer): a finding fails the compile
    if regalloc::check_on(options) {
        regalloc::check_or_fail(options, f, &cfg, &al0, env.opt_regs || f.full())?;
    }
    // a function past the branch ranges is emitted again in long mode: from the same
    // allocation (allocating twice doubled a 3.7 s allocation)
    let mut long = false;
    let mut tbz = true;
    let base_callee_int = al0.used_callee_int.len();
    loop {
    let al = al0;
    let _cost_emit = crate::probe::phase(10);
    let t_emit = crate::stats::pass_clock();
    let (win, win_start) = al.window_maps();
    let sc = EmitScratch::take();
    let mut kept = GenScratch::take();
    let mut g = Gen {
        used_features: f.used_features,
        isa: Default::default(),
        a: Asm { w: sc.w, flags: None },
        test_fuse: None,
        sel_chain: None,
        ovf_op: None,
        ovf_form: false,
        carry_flags: None,
        vreg_info: sc.vreg_info,
        low_vregs: !crate::stats::opt_off(options, "-lowvregs"),
        ovf_flags: None,
        zero_ins: None,
        fnmul_ins: None,
        post_skip: std::mem::take(&mut kept.post_skip),
        jt_fix: Vec::new(),
        last_spill: None,
        win,
        switch_in_range: Vec::new(),
        win_start,
        f,
        al,
        frame: 0,
        tail: Vec::new(),
        saved: 0,
        slot_off: sc.slot_off,
        slot_cell: sc.slot_cell,
        realign: Vec::new(),
        slot_pos: sc.slot_pos,
        block_pos: sc.block_pos,
        next_block: sc.next_block,
        thru: sc.thru,
        counted: false,
        fixups: sc.fixups,
        fconst_isel: isel_flags(options) & A64_FCONST != 0,
        qcopy: isel_flags(options) & A64_QCOPY != 0,
        pair_cells: !crate::stats::opt_off(options, "-savepair"),
        trap_free: !crate::stats::opt_off(options, "-trapfree"),
        one_exit: !crate::stats::opt_off(options, "-oneexit"),
        exit: None,
        freq: freq.filter(|fr| fr.len() == f.blocks.len()),
        fpool: sc.fpool,
        vpool: sc.vpool,
        apool: sc.apool,
        asm_veneers: Vec::new(),
        sym_class: env.sym_class,
        tls_byte_offset,
        near: env.near,
        pic,
        bypass: env.slots.wrapped() && (f.full() || f.blocks.first().is_some_and(|b| b.count() > 0.0)) && !crate::stats::opt_off(options, "-bypass"),
        bypass_here: false,
        dispatch,
        dom_slot: -1,
        dom_read: std::mem::take(&mut kept.dom_read),
        dom_reg: None,
        frameless: false,
        framed: true,
        late: Default::default(),
        bare_pos: std::mem::take(&mut kept.bare_pos),
        cold_tls: false,
        tls_cold: Vec::new(),
        relocs: sc.relocs,
        part_calls: Vec::new(),
        text_words: 0,
        pc_map: sc.pc_map,
        cur_pos: 0,
        cplan: None,
        cbuf: std::mem::take(&mut kept.cbuf),
        cret_buf: 0,
        stage: 0,
        last_call_ret: 0,
        pads: std::mem::take(&mut kept.pads),
        var_calls: Vec::new(),
        rir_map: Vec::new(),
        rir_map_on: RIR_MAP.load(std::sync::atomic::Ordering::Relaxed),
        long,
        tbz: tbz && !long,
    };
    // the per-value zero analyses, each only where the function holds what it looks for (most
    // hold none, and a table of falses says that)
    vreg_facts(options, g.f, &mut g.vreg_info, &mut kept);
    if !crate::stats::opt_off(options, "-swrange") && g.f.blocks.iter().any(|b| matches!(b.term, Term::Switch(..))) {
        g.switch_in_range = crate::switch::switch_in_range(g.f);
    }
    BRANCH_RANGE.with(|c| c.set(false));
    TBZ_RANGE.with(|c| c.set(false));
    g.gen(options);
    // a copy between overlapping frame bytes is a bug of a pass or of the frame layout: a build
    // error where passes are verified (it is emitted in memmove order otherwise)
    if crate::rir::verify_passes_on() {
        if let Some(e) = crate::frame::overlapping_copy_at(g.f, &g.slot_pos) {
            return Err(format!("arm64 frame layout: {}", e));
        }
        let excess = isa_excess(options, &g.isa);
        if !excess.is_empty() {
            return Err(format!("arm64 code for {} uses {} beyond the CPU features it is built for", f.name(), excess.join(", ")));
        }
    }
    if TBZ_RANGE.with(|c| c.replace(false)) && g.tbz && !BRANCH_RANGE.with(|c| c.get()) {
        // a tbz past +-32 KB: emit again with tst + b.cond (from the same allocation)
        tbz = false;
        EmitScratch::give(&mut g);
        kept.give(&mut g);
        al0 = g.al;
        al0.used_callee_int.truncate(base_callee_int);
        continue;
    }
    if BRANCH_RANGE.with(|c| c.replace(false)) {
        if !long {
            // past +-1 MB: emit again with relaxed branches and no literal pools
            long = true;
            EmitScratch::give(&mut g);
            kept.give(&mut g);
            al0 = g.al;
            al0.used_callee_int.truncate(base_callee_int);
            continue;
        }
        return Err(format!("{}: function too large for arm64 branch ranges ({} instructions)", f.name(), g.a.w.len()));
    }
    let frame = g.frame as u32;
    let code = words_to_bytes(&g.a.w);
    let text_len = (g.text_words * 4) as u32;
    crate::stats::pass_time(12, t_emit);
    crate::probe::code(code.len());
    // where the named locals are at each call (makepad inspect `locals`; side metadata)
    if !g.f.naked() && !g.frameless && !g.f.aux().dbg.is_empty() {
        let (saved, fsz, slot_off, slot_cell) = (g.saved, g.frame, &g.slot_off, &g.slot_cell);
        // sp = fp - frame in the body
        let spill = |o: i32| -(saved as i32 + o);
        // (an over-aligned slot is where its cell points: no fixed home)
        let slot = |s: u32| (slot_cell[s as usize] < 0).then(|| (slot_off[s as usize] - fsz) as i32);
        let fr = crate::dbgloc::Frame { callee_int: &cfg.int_callee, callee_flt: &cfg.flt_callee, arg_regs: &[0, 1, 2, 3, 4, 5, 6, 7], captured: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13], call_writes: &[S0, S1, IP0, IP1], spill_fp: &spill, slot_fp: &slot };
        let vars = crate::dbgloc::build(g.f, &g.al, &fr, &g.var_calls);
        let e = crate::dbgloc::pc_entries(&vars, g.f.file);
        crate::dbgloc::note_stats(&g.pc_map, &e, vars.len());
        g.pc_map.extend(e);
    } else {
        crate::dbgloc::note_stats(&g.pc_map, &[], 0);
    }
    // exact-sized copies out; the buffers go back to the thread (EmitScratch)
    let (pc_map, relocs) = (g.pc_map.to_vec(), g.relocs.to_vec());
    EmitScratch::give(&mut g);
    kept.give(&mut g);
    // (LSE and dot products are noted where they are emitted: the body records them,
    // `Compiled::emitted_isa`)
    let used_features = g.used_features | crate::rir::isa_features(&g.isa);
    return Ok((Compiled { used_features, code, pc_map, frame_size: frame, text_len, alloc_sig, relocs, part_calls: g.part_calls, rir_emitted: if g.rir_map_on { emitted_dump(g.f) } else { String::new() }, rir_map: g.rir_map }, g.isa));
    }
}

thread_local! {
    /// a branch or literal load of the function being emitted did not reach its target
    static BRANCH_RANGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// a tbz / tbnz of the function being emitted did not reach its target (+-32 KB)
    static TBZ_RANGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// ------------------------------------------------------------ runtime glue

/// `lazy_entry`'s frame below its frame record at its host call (fp - sp there: x0-x7, d0-d7, x8)
pub const LAZY_ENTRY_FRAME: u32 = 144;

/// The lazy-compile entry shared by all stubs: saves the argument registers, calls
/// `compile_fn(slot, unit) -> code address`, restores them and jumps to the code.
/// On entry x16 holds the slot index; `unit`, when given, is the second argument (the unit
/// whose stubs branch here, so a slot always names that unit's function, whichever unit the
/// calling thread entered). The address may name code another core
/// published (a cold pool demand it joined or found installed): the receiver
/// waits for it and synchronises this core's instruction stream before the
/// branch, as `ReceiverSync::Isb` does. A zero address traps.
pub fn lazy_entry(host_compile: u64, unit: Option<u64>) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.stp_pre(FP, LR, SP, -16);
    a.mov_sp(FP, SP);
    a.sub_imm(SP, SP, LAZY_ENTRY_FRAME);
    for k in 0..4u8 {
        a.stp(false, 2 * k, 2 * k + 1, SP, 16 * k as i32);
        a.stp(true, 2 * k, 2 * k + 1, SP, 64 + 16 * k as i32);
    }
    // x8: the C ABI's indirect result address (extern "C" bodies reached through a stub)
    a.ldst(STRX, 8, X8, SP, 128);
    a.mov(0, IP0);
    if let Some(unit) = unit {
        a.mov_imm64_fixed(1, unit);
    }
    a.mov_imm64_fixed(IP1, host_compile);
    a.blr(IP1);
    a.mov(IP0, 0);
    // cbnz x16, +8: the isb waits for the address (a control dependency)
    a.e(0xB500_0040 | IP0 as u32);
    a.udf();
    a.e(ISB);
    for k in 0..4u8 {
        a.ldp(false, 2 * k, 2 * k + 1, SP, 16 * k as i32);
        a.ldp(true, 2 * k, 2 * k + 1, SP, 64 + 16 * k as i32);
    }
    a.ldst(LDRX, 8, X8, SP, 128);
    a.mov_sp(SP, FP);
    a.ldp_post(FP, LR, SP, 16);
    a.br(IP0);
    words_to_bytes(&a.w)
}

/// Per-slot thunk (the permanent address of a function, `THUNK_SIZE` bytes, 8-aligned): its
/// head (`thunk_head`) is `b` straight to the slot's code, or, when that is out of reach or not
/// known, `b +4`: `ldr x16, =table_word; ldr x16, [x16]; br x16`. Built with the head to `+4`.
pub fn thunk(slot_addr: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::with_capacity(THUNK_SIZE / 4), flags: None };
    a.e(THUNK_HEAD_TABLE);
    // ldr x16, [pc + 12] (the literal at +16)
    a.e(0x5800_0000 | 3 << 5 | IP0 as u32);
    a.ldst(LDRX, 8, IP0, IP0, 0);
    a.br(IP0);
    a.e(slot_addr as u32);
    a.e((slot_addr >> 32) as u32);
    while a.w.len() * 4 < THUNK_SIZE {
        a.udf();
    }
    words_to_bytes(&a.w)
}

/// Loader-only entry mark, followed by a jump through the replaceable body word. Only the
/// veneer scratch registers x16/x17 change; the slow TLS allocation preserves the arguments.
pub fn entry_thunk(id: u32, tls: u32, key: u64, slow: u64, body: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.e(MRS_SLOT_BASE | IP0 as u32);
    if MASK_SLOT_BASE {
        a.e(AND_SLOT_BASE);
    }
    let none = if TLS_TWO_LOAD {
        a.mov_imm(IP1, key as i64);
        Some(tls_two_loads(&mut a))
    } else if TLS_BYTE_OFFSET {
        a.mov_imm(IP1, key as i32 as i64);
        a.e(0xF860_C800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
        None
    } else {
        a.mov_imm(IP1, (key * 8) as i64);
        a.e(0xF860_6800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
        None
    };
    let ready = a.cbnz(IP0);
    if let Some(none) = none {
        let slow = a.pos();
        a.patch(none, slow);
    }
    a.stp_pre(FP, LR, SP, -16);
    a.mov_imm64_fixed(IP1, slow);
    a.blr(IP1);
    a.ldp_post(FP, LR, SP, 16);
    let at = a.pos();
    a.patch(ready, at);
    reach_mark(&mut a, id, tls);
    a.mov_imm64_fixed(IP0, body);
    a.ldst(LDRX, 8, IP0, IP0, 0);
    a.br(IP0);
    words_to_bytes(&a.w)
}

/// With x16 = the thread's block: marks slot `id` reached in the thread's reach table (the word at
/// byte `tls` of the block names a table of page pointers: page `id >> 16`, byte `id & 0xffff`).
/// Writes x16 and x17 alone.
fn reach_mark(a: &mut Asm, id: u32, tls: u32) {
    a.ldst(LDRX, 8, IP0, IP0, tls as i64);
    a.add_any(IP0, IP0, ((id >> 16) * 8) as i64);
    a.e(0xC8DF_FC00 | (IP0 as u32) << 5 | IP0 as u32); // ldar x16, [x16]
    a.add_any(IP0, IP0, (id & 65535) as i64);
    a.mov_imm(IP1, 1);
    a.e(0x3900_0000 | (IP0 as u32) << 5 | IP1 as u32); // strb w17, [x16]
}

/// The thunk head that goes the table-word way: `b +4`.
pub const THUNK_HEAD_TABLE: u32 = 0x1400_0001;

/// Whether `w`, a thunk's first word, is a head (`b`): only a thunk built with one
/// (`thunk`, `write_receiver_thunk`) may have it patched.
pub fn is_thunk_head(w: u32) -> bool {
    w & 0xFC00_0000 == 0x1400_0000
}

/// The first instruction of the thunk at `at` (one aligned 4-byte store patches it; `b` may be
/// modified while other cores execute it) for a slot whose table word holds `target`: a direct
/// `b` when in reach (+-128 MB), else the table-word path.
pub fn thunk_head(at: u64, target: u64) -> u32 {
    let d = target.wrapping_sub(at) as i64;
    if target == 0 || d & 3 != 0 || !(-(1i64 << 27)..1i64 << 27).contains(&d) {
        return THUNK_HEAD_TABLE;
    }
    0x1400_0000 | ((d >> 2) as u32 & 0x03FF_FFFF)
}

/// What precedes a sealed body: the slot whose direct calls enter through it, then the entry pad.
pub const ENTRY_PAD_SIZE: u64 = 8;

/// An open entry pad: `nop`, into the body behind it. A forwarding one holds a `b` to its slot's
/// thunk (`thunk_head`). Either may replace the other while cores execute it.
pub const ENTRY_PAD_OPEN: u32 = 0xD503_201F;

/// The `ENTRY_PAD_SIZE` bytes before a body of slot `owner`, its pad open.
pub fn entry_pad(owner: u32) -> [u8; ENTRY_PAD_SIZE as usize] {
    let mut b = [0; ENTRY_PAD_SIZE as usize];
    b[..4].copy_from_slice(&owner.to_le_bytes());
    b[4..].copy_from_slice(&ENTRY_PAD_OPEN.to_le_bytes());
    b
}

/// A veneer: `ldr x16, [pc + 8]; br x16; .quad target` (16 bytes; a near branch to a far
/// target, x16 only, as the AAPCS allows a veneer).
pub fn veneer(target: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::with_capacity(4), flags: None };
    a.e(0x5800_0000 | 2 << 5 | IP0 as u32);
    a.br(IP0);
    a.e(target as u32);
    a.e((target >> 32) as u32);
    words_to_bytes(&a.w)
}

/// Per-slot stub: `mov x16, slot; b lazy_entry` (absolute via x17).
pub fn stub(slot: u32, lazy: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::with_capacity(12), flags: None };
    a.e(0xD280_0000 | (slot & 0xffff) << 5 | IP0 as u32);
    a.e(0xF2A0_0000 | (slot >> 16) << 5 | IP0 as u32);
    a.mov_imm64_fixed(IP1, lazy);
    a.br(IP1);
    words_to_bytes(&a.w)
}

/// One batch shares a lazy entry. Only the stub's movz/movk pair and the
/// thunk's 64-bit literal change from slot to slot.
pub struct SlotTemplates {
    stub: [u8; 7 * 4],
    thunk: [u8; THUNK_SIZE],
}

impl SlotTemplates {
    pub fn new(lazy: u64) -> Self {
        Self { stub: stub(0, lazy).try_into().unwrap(), thunk: thunk(0).try_into().unwrap() }
    }

    #[inline]
    pub fn stub_len(&self, _id: u32) -> usize {
        self.stub.len()
    }

    #[inline]
    pub fn write_stub(&self, id: u32, dst: &mut [u8]) {
        let dst = &mut dst[..self.stub.len()];
        let movz = u32::from_le_bytes(self.stub[..4].try_into().unwrap()) | (id & 0xffff) << 5;
        let movk = u32::from_le_bytes(self.stub[4..8].try_into().unwrap()) | (id >> 16) << 5;
        dst[..4].copy_from_slice(&movz.to_le_bytes());
        dst[4..8].copy_from_slice(&movk.to_le_bytes());
        dst[8..].copy_from_slice(&self.stub[8..]);
    }

    #[inline]
    pub fn write_thunk(&self, table: u64, dst: &mut [u8]) {
        let dst = &mut dst[..THUNK_SIZE];
        dst[..16].copy_from_slice(&self.thunk[..16]);
        dst[16..24].copy_from_slice(&table.to_le_bytes());
        dst[24..].copy_from_slice(&self.thunk[24..]);
    }
}

// ------------------------------------------------------------ immutable dispatch

// `thunk`, `thunk_head` and `entry_thunk` above are `Dispatch::Legacy`: the runtime rewrites a
// thunk's head while other cores may run it. Under `Dispatch::Immutable` no code byte changes once
// published. A slot's replaceable target lives only in an aligned 8-byte word (its table word;
// with an entry wrapper, its body word), and every path to it (`immutable_thunk`,
// `immutable_entry_thunk`, a bypass call site) loads the word with `ldar` and synchronises its
// instruction stream with the text the word names before it branches (`ReceiverSync`). The
// publisher writes new text to fresh memory, cleans it to the point of unification and invalidates
// it (`dc cvau`, `dsb ish`, `ic ivau`, `dsb ish`), then stores the word with release order. Glue
// comes unlinked, as a body does: its address fields are zero and its fixups (`rir::link`) fill
// them, so no host address is in its bytes. The names are x64's (`x64::Dispatch`, `immutable_thunk`,
// ..); only the receiver's sync is arm64's own.

/// How a core that loaded a dispatch word brings its instruction stream in step with the text the
/// word names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReceiverSync {
    /// `cbnz x16` over a `udf`, then `isb`: the isb waits for the loaded target (a control
    /// dependency) and what follows it is fetched again, as the Arm ARM asks of every core that
    /// runs instructions another core wrote. Needs nothing of the OS; a zero word traps.
    Isb,
    /// Nothing on the dispatch path: every publisher makes each thread of the process
    /// context-synchronise after its cache maintenance and before its release store (Linux
    /// `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE)`, an IPI on MakepadOS). Only
    /// where the platform proves that it does.
    SyncCore,
}

/// The dispatch contract a slot's permanent entry and the code that calls it are built for
/// (`compile_dispatch`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dispatch {
    /// The runtime keeps each thunk's head in step with its table word (`thunk_head`), and a
    /// bypass call site loads the body word with a plain `ldr`. `compile_freq`'s.
    Legacy,
    /// No byte of a thunk, entry wrapper or call site changes once published. Calls and tail
    /// calls branch to the slot's immutable thunk (`A64Branch26` to `Reloc::Call`; past +-128 MiB
    /// through an `immutable_veneer`), and a bypass call site reaches the body word's target as a
    /// thunk does (`Pool64` `Reloc::Body` into x17, then `ldar` and the sync). Coverage probes are
    /// refused: the runtime patches them in place, and they name their bitmap by its host address.
    Immutable(ReceiverSync),
}

/// How dispatch glue reaches its word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DispatchForm {
    /// `adrp x17, word; add x17, x17, :lo12:word` (`A64Adrp`, `A64AddLo12`): the word's 4 KiB
    /// page within +-4 GiB of the glue's
    Page,
    /// `ldr x17, <literal>`, the literal a `Pool64` word after the glue's code: a word anywhere,
    /// and no field depends on where the glue lies
    Pool,
}

impl DispatchForm {
    /// `Page` when an `adrp` at `at` reaches `word` (the linker's own check), else `Pool`.
    pub fn of(at: u64, word: u64) -> DispatchForm {
        let mut adrp = ADRP_X17.to_le_bytes();
        match crate::rir::patch_resolved(&mut adrp, at, &[(0, RelocKind::A64Adrp, word)]) {
            Ok(()) => DispatchForm::Page,
            Err(_) => DispatchForm::Pool,
        }
    }
}

/// `Dispatch::Immutable` glue being built: its words, fixups, and the literal loads whose `Pool64`
/// words `finish` places after the code.
struct Glue {
    a: Asm,
    relocs: Vec<RelocAt>,
    /// (word of an `ldr <literal>`, what the literal holds)
    lits: Vec<(usize, Reloc)>,
}

impl Glue {
    fn new() -> Glue {
        Glue { a: Asm { w: Vec::with_capacity(THUNK_SIZE / 4), flags: None }, relocs: Vec::new(), lits: Vec::new() }
    }

    /// `ldr xd, <literal>`, the literal a `Pool64` word holding `r`.
    fn lit(&mut self, rd: u8, r: Reloc) {
        self.lits.push((self.a.pos(), r));
        self.a.e(0x5800_0000 | rd as u32);
    }

    /// x17 = the address of the word `word` names.
    fn word(&mut self, form: DispatchForm, word: Reloc) {
        match form {
            DispatchForm::Page => {
                let at = (self.a.pos() * 4) as u32;
                self.a.e(ADRP_X17);
                self.a.add_imm(IP1, IP1, 0);
                self.relocs.push(RelocAt { at, kind: RelocKind::A64Adrp, target: word });
                self.relocs.push(RelocAt { at: at + 4, kind: RelocKind::A64AddLo12, target: word });
            }
            DispatchForm::Pool => self.lit(IP1, word),
        }
    }

    /// The code, then its literals (8-aligned in 8-aligned glue), `udf`-padded to at least `size`
    /// bytes; the fixups in offset order.
    fn finish(mut self, size: usize) -> (Vec<u8>, Vec<RelocAt>) {
        if !self.lits.is_empty() && self.a.pos() % 2 != 0 {
            self.a.udf();
        }
        for (k, r) in std::mem::take(&mut self.lits) {
            let at = self.a.pos();
            self.a.w[k] |= ((at - k) as u32) << 5;
            self.relocs.push(RelocAt { at: (at * 4) as u32, kind: RelocKind::Pool64, target: r });
            self.a.e(0);
            self.a.e(0);
        }
        while self.a.pos() * 4 < size {
            self.a.udf();
        }
        self.relocs.sort_by_key(|r| r.at);
        (words_to_bytes(&self.a.w), self.relocs)
    }
}

/// An immutable slot thunk (`Dispatch::Immutable`; `THUNK_SIZE` bytes, placed 8-aligned: the slot's
/// permanent address, what `Reloc::Call` and `Reloc::Thunk` name), unlinked: x17 = the word `word`
/// names (`Reloc::Slot`: the slot's table word; `Reloc::Body`: an unmarked entry's body word), x16
/// = its target (`ldar`), `sync`, `br x16`. It writes x16 and x17 alone (the AAPCS64 veneer
/// registers): the arguments (x0-x7, v0-v7), the indirect result address (x8), x18, the
/// callee-saved registers (a domain base among them), fp, lr, sp and the flags reach the target as
/// the caller left them. The bytes do not depend on the word (only the fixups name it): a batch
/// copies one and links each copy.
pub fn immutable_thunk(word: Reloc, form: DispatchForm, sync: ReceiverSync) -> ([u8; THUNK_SIZE], Vec<RelocAt>) {
    assert!(matches!(word, Reloc::Slot(_) | Reloc::Body(_)), "a thunk jumps through a table or body word: {word:?}");
    let mut g = Glue::new();
    g.word(form, word);
    g.a.dispatch_word(sync, false);
    let (code, relocs) = g.finish(THUNK_SIZE);
    (code.try_into().expect("an immutable thunk fits THUNK_SIZE"), relocs)
}

/// `immutable_thunk` linked into `dst` for a thunk at `at` that jumps through the word at `word`:
/// Page when the word's page is in reach of the `adrp`, else Pool (returned).
pub fn write_immutable_thunk(at: u64, word: u64, dst: &mut [u8], sync: ReceiverSync) -> DispatchForm {
    let form = DispatchForm::of(at, word);
    // (the word's role does not change the bytes)
    let (code, relocs) = immutable_thunk(Reloc::Slot(0), form, sync);
    let dst = &mut dst[..THUNK_SIZE];
    dst.copy_from_slice(&code);
    crate::rir::patch_resolved_iter(dst, at, relocs.iter().map(|r| (r.at, r.kind, word))).expect("an adrp in reach or a literal");
    form
}

/// The thunk of an unmarked pool slot (`Dispatch::Immutable`; `THUNK_SIZE` bytes, 8-aligned): a
/// head the runtime may point straight at the slot's code (`thunk_head`), then the table-word path
/// into a receiver every such thunk shares (`AppleEpochReceiver`, `isb_receiver`):
/// `+0: b +4`, `+4: ldr x17, [pc, #20]`, `+8: ldar x16, [x17]`, `+12: b <receiver>`,
/// `+16, +20: udf`, `+24: .quad <body word>`. It writes x16 and x17 alone, as `immutable_thunk`.
/// False (nothing written): the receiver is out of the `b`'s reach.
pub fn write_receiver_thunk(at: u64, word: u64, receiver: u64, dst: &mut [u8]) -> bool {
    if !crate::rir::branch_reaches(RelocKind::A64Branch26, at + 12, receiver) {
        return false;
    }
    let dst = &mut dst[..THUNK_SIZE];
    // ldr x17, [pc, #20]: the literal at +24
    let w = [THUNK_HEAD_TABLE, 0x5800_0000 | 5 << 5 | IP1 as u32, LDAR_X16_X17, 0x1400_0000, 0, 0, 0, 0];
    dst.copy_from_slice(&words_to_bytes(&w));
    crate::rir::patch_resolved(dst, at, &[(12, RelocKind::A64Branch26, receiver), (24, RelocKind::Pool64, word)])
        .expect("a reachable receiver and a literal");
    true
}

/// The receiver of `write_receiver_thunk` that needs nothing of the OS: `ReceiverSync::Isb` on
/// every call (x16 = the target; a zero target traps).
pub fn isb_receiver() -> Vec<u8> {
    let mut a = Asm { w: Vec::with_capacity(4), flags: None };
    a.e(0xB500_0040 | IP0 as u32); // cbnz x16, +8
    a.udf();
    a.e(ISB);
    a.br(IP0);
    words_to_bytes(&a.w)
}

/// The receiver of `write_receiver_thunk` for native Apple threads, shared by every thunk. The
/// runtime bumps one process-wide code epoch (the word at `epoch`) after every instruction-cache
/// synchronisation and before the release store that publishes the code; a thread's block
/// (pthread key `key`) remembers at byte `slot` the epoch it last ran an `isb` after reading. A
/// thread whose remembered epoch is the one it reads now (after its `ldar` of the target, so no
/// older than the target's publication) has synchronised since that code was written and branches
/// at once; otherwise it runs the `isb` (control-dependent on the epoch it read) and remembers
/// that epoch. A context switch, migration included, synchronises on exception return. A thread
/// without a block runs the `isb`; a zero target traps. With x16 = the target and x17 free, it
/// writes x16 and x17 alone, keeps the flags and every other register, and returns sp as it found
/// it (16 bytes below it hold x16 and x17 meanwhile).
pub struct AppleEpochReceiver {
    code: Vec<u8>,
}

impl AppleEpochReceiver {
    /// None: `key` or `slot` is out of a scaled load's reach.
    pub fn new(key: u64, slot: u32, epoch: u64) -> Option<Self> {
        if key >= 4096 || slot % 8 != 0 || slot >= 4096 * 8 {
            return None;
        }
        let mut a = Asm { w: Vec::with_capacity(24), flags: None };
        let trap = a.cbz(IP0);
        a.e(MRS_TPIDRRO_EL0 | IP1 as u32);
        a.e(and_slot_base(IP1));
        a.ldst(LDRX, 8, IP1, IP1, (key * 8) as i64);
        let unblocked = a.cbz(IP1);
        a.stp_pre(IP0, IP1, SP, -16);
        let lit = a.pos();
        a.e(0x5800_0000 | IP0 as u32); // ldr x16, <epoch's address>
        a.ldst(LDRX, 8, IP0, IP0, 0);
        a.ldst(LDRX, 8, IP1, IP1, slot as i64);
        a.rrr(0xCA00_0000, IP1, IP1, IP0); // eor x17, x17, x16
        let miss = a.cbnz(IP1);
        a.ldp_post(IP0, IP1, SP, 16);
        a.br(IP0);
        let at = a.pos();
        a.patch(miss, at);
        a.e(ISB);
        a.ldst(LDRX, 8, IP1, SP, 8);
        a.ldst(STRX, 8, IP0, IP1, slot as i64);
        a.ldp_post(IP0, IP1, SP, 16);
        a.br(IP0);
        let at = a.pos();
        a.patch(unblocked, at);
        a.e(ISB);
        a.br(IP0);
        let at = a.pos();
        a.patch(trap, at);
        a.udf();
        if a.pos() % 2 != 0 {
            a.udf();
        }
        let at = a.pos();
        a.w[lit] |= ((at - lit) as u32) << 5;
        a.e(epoch as u32);
        a.e((epoch >> 32) as u32);
        Some(Self { code: words_to_bytes(&a.w) })
    }

    pub fn code(&self) -> &[u8] {
        &self.code
    }
}

/// An immutable entry wrapper of slot `id` (`Dispatch::Immutable`; a live test session's reach
/// mark, what its table word names while its body word holds the code, as `entry_thunk`),
/// unlinked: marks the slot reached for this thread (`reach_mark`, the reach table at byte `tls` of
/// the thread's block), then x17 = the body word (`Reloc::Body(id)`), x16 = its target (`ldar`),
/// `sync`, `br x16`. The thread's block is read through `Reloc::TlsKey` (the field a body's inline
/// read uses on this host), and a thread's first call makes it through `Reloc::TlsSlow`, which
/// keeps every register but x16 and x17 (lr is saved around the call). Writes x16 and x17 alone,
/// as `immutable_thunk`; `id` and `tls` are its only immediates.
pub fn immutable_entry_thunk(id: u32, tls: u32, form: DispatchForm, sync: ReceiverSync) -> (Vec<u8>, Vec<RelocAt>) {
    let mut g = Glue::new();
    g.a.e(MRS_SLOT_BASE | IP0 as u32);
    if MASK_SLOT_BASE {
        g.a.e(AND_SLOT_BASE);
    }
    let none = if TLS_TWO_LOAD {
        g.lit(IP1, Reloc::TlsKey);
        Some(tls_two_loads(&mut g.a))
    } else if TLS_BYTE_OFFSET {
        g.lit(IP1, Reloc::TlsKey);
        // ldr x16, [x16, w17, sxtw]
        g.a.e(0xF860_C800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
        None
    } else {
        // ldr x16, [x16, #key * 8]
        let at = (g.a.pos() * 4) as u32;
        g.a.e(LDRX | (IP0 as u32) << 5 | IP0 as u32);
        g.relocs.push(RelocAt { at, kind: RelocKind::A64LdrUImm12X, target: Reloc::TlsKey });
        None
    };
    let ready = g.a.cbnz(IP0);
    if let Some(none) = none {
        let slow = g.a.pos();
        g.a.patch(none, slow);
    }
    g.a.stp_pre(FP, LR, SP, -16);
    g.lit(IP1, Reloc::TlsSlow);
    g.a.blr(IP1);
    g.a.ldp_post(FP, LR, SP, 16);
    let at = g.a.pos();
    g.a.patch(ready, at);
    reach_mark(&mut g.a, id, tls);
    g.word(form, Reloc::Body(id));
    g.a.dispatch_word(sync, false);
    g.finish(0)
}

/// A branch island for an `A64Branch26` call or tail call whose target lies past +-128 MiB of the
/// site: `ldr x16, <literal>; br x16` with the literal a `Pool64` word holding `target` (16 bytes,
/// writes x16 alone). `target` is code that never moves (a slot's immutable thunk, a host or
/// runtime entry), so the island never changes either.
pub fn immutable_veneer(target: Reloc) -> (Vec<u8>, Vec<RelocAt>) {
    assert!(matches!(target, Reloc::Call(_) | Reloc::Sym(_) | Reloc::TlsSlow | Reloc::Resume), "a branch island's target is code: {target:?}");
    let mut g = Glue::new();
    g.lit(IP0, target);
    g.a.br(IP0);
    g.finish(0)
}

/// `enter`'s frame below its frame record at its call of fn (fp - sp there: x19-x28, d8-d15)
pub const ENTER_FRAME: u32 = 160;

/// enter(fn, arg, ctx): saves the callee-saved registers and sp into *ctx, calls fn(arg).
/// Returns 0 normally. `leave(ctx, code)` (at the returned offset) restores them and
/// returns `code` from enter (used by panics, faults and hangs to get back to the host).
pub fn enter_leave() -> (Vec<u8>, usize) {
    let mut a = Asm { w: Vec::new(), flags: None };
    // enter: x0 = fn, x1 = arg, x2 = ctx
    a.stp_pre(FP, LR, SP, -16);
    a.mov_sp(FP, SP);
    a.sub_imm(SP, SP, ENTER_FRAME);
    for k in 0..5u8 {
        a.stp(false, 19 + 2 * k, 20 + 2 * k, SP, 16 * k as i32);
    }
    for k in 0..4u8 {
        a.stp(true, 8 + 2 * k, 9 + 2 * k, SP, 80 + 16 * k as i32);
    }
    // ctx[0] = sp
    a.mov_sp(IP0, SP);
    a.ldst(STRX, 8, IP0, 2, 0);
    a.mov(IP0, 0);
    a.mov(0, 1);
    a.blr(IP0);
    a.mov_imm(0, 0);
    let tail = a.pos();
    for k in 0..5u8 {
        a.ldp(false, 19 + 2 * k, 20 + 2 * k, SP, 16 * k as i32);
    }
    for k in 0..4u8 {
        a.ldp(true, 8 + 2 * k, 9 + 2 * k, SP, 80 + 16 * k as i32);
    }
    a.add_imm(SP, SP, ENTER_FRAME);
    a.ldp_post(FP, LR, SP, 16);
    a.ret();
    // leave(ctx = x0, code = x1)
    let leave = a.pos();
    a.ldst(LDRX, 8, IP0, 0, 0);
    a.mov_sp(SP, IP0);
    a.mov(0, 1);
    let j = a.b();
    a.patch(j, tail);
    (words_to_bytes(&a.w), leave * 4)
}

/// Bytes of the register block the panic trampolines store (rir REG_BLOCK layout, arm64).
pub const REG_BLOCK_BYTES: u32 = 288;

/// Stores the register block [fp, lr, x19..x28, d8..d15, x0..x15] at sp (sp lowered first).
fn store_reg_block(a: &mut Asm) {
    a.sub_imm(SP, SP, REG_BLOCK_BYTES);
    a.stp(false, FP, LR, SP, 0);
    for k in 0..5u8 {
        a.stp(false, 19 + 2 * k, 20 + 2 * k, SP, 16 + 16 * k as i32);
    }
    for k in 0..4u8 {
        a.stp(true, 8 + 2 * k, 9 + 2 * k, SP, 96 + 16 * k as i32);
    }
    // the caller-saved registers as the call began (makepad inspect `locals`: its arguments and
    // the values the caller keeps there, at a stop's innermost call)
    for k in 0..8u8 {
        a.stp(false, 2 * k, 2 * k + 1, SP, 160 + 16 * k as i32);
    }
}

/// JIT trampoline in front of a host panic function (or the unwinder's resume entry): stores
/// the JIT caller's register state as a block on the stack -- [fp, return address, x19..x28,
/// d8..d15, x0..x15] (36 words) -- passes its address as argument 6 (x6), then tail-jumps to
/// `target`, which never returns. The unwinder starts its frame walk from the block.
pub fn panic_tramp(target: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    store_reg_block(&mut a);
    a.mov_sp(6, SP);
    a.mov_imm(7, 0);
    a.mov_imm64_fixed(IP0, target);
    a.br(IP0);
    words_to_bytes(&a.w)
}

/// `regs_call_tramp`'s frame below its frame record at its call: none (the record is at sp)
pub const REGS_CALL_FRAME: u32 = 0;

/// JIT trampoline in front of a host function that returns (makepad inspect's breakpoint):
/// stores the register block as `panic_tramp` does, makes it the frame record (x29 = its
/// address: [fp, return address] lead it, so frame walks go on into the JIT caller), passes its
/// address as argument 6 (x6, x7 = 0), calls `target` and returns to the JIT caller.
pub fn regs_call_tramp(target: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    store_reg_block(&mut a);
    a.mov_sp(FP, SP);
    a.mov_sp(6, SP);
    a.mov_imm(7, 0);
    a.mov_imm64_fixed(IP0, target);
    a.blr(IP0);
    a.ldp(false, FP, LR, SP, 0);
    a.add_imm(SP, SP, REG_BLOCK_BYTES);
    a.ret();
    words_to_bytes(&a.w)
}

/// land(regs, fp, sp, pc): continues at `pc` (a landing stub) with x19..x28 and d8..d15
/// from the register block `regs` (panic_tramp's layout), x29 = fp and sp = sp. Never returns.
pub fn land() -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    for k in 0..5u8 {
        a.ldp(false, 19 + 2 * k, 20 + 2 * k, 0, 16 + 16 * k as i32);
    }
    for k in 0..4u8 {
        a.ldp(true, 8 + 2 * k, 9 + 2 * k, 0, 96 + 16 * k as i32);
    }
    a.mov(FP, 1);
    a.mov_sp(SP, 2);
    a.br(3);
    words_to_bytes(&a.w)
}

/// `br target` through x16 (the AAPCS intra-procedure-call register a veneer may use):
/// every argument register, sp and lr arrive at `target` unchanged.
pub fn jump_to(target: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.mov_imm64_fixed(IP0, target);
    a.br(IP0);
    words_to_bytes(&a.w)
}

/// `x0 = arg; br target` (tail jump keeping lr: the caller's frame stays the JIT one).
pub fn jump_with_arg0(arg: u64, target: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.mov_imm64_fixed(0, arg);
    a.mov_imm64_fixed(IP0, target);
    a.br(IP0);
    words_to_bytes(&a.w)
}

/// `tls_slow`'s frame below its frame record at its host call (fp - sp there: x0-x15, q0-q31)
pub const TLS_SLOW_FRAME: u32 = 640;

/// This thread's thread-local block in x16, preserving every other register JIT code may hold
/// (x0-x15, q0-q31): the fast path `tls_addr` inlines (slot `key` of the thread's slot
/// array, byte offset `key` from `tpidr_el0` on native Linux AArch64, or under Relax on
/// Android / Linux the word `TLS_TWO_LOAD` reads), and when the slot is still null
/// `host() -> block`. `tls_addr` calls it after its own fast path found null; a prologue
/// that needs the domain base calls it directly.
pub fn tls_slow(host: u64, key: u64) -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.e(MRS_SLOT_BASE | IP0 as u32);
    if MASK_SLOT_BASE {
        a.e(AND_SLOT_BASE);
    }
    if TLS_TWO_LOAD {
        // mov x17, #key; the two loads; cbz x16, slow; ret
        a.mov_imm(IP1, key as i64);
        let none = tls_two_loads(&mut a);
        let unset = a.cbz(IP0);
        a.ret();
        let slow = a.pos();
        a.patch(none, slow);
        a.patch(unset, slow);
    } else if TLS_BYTE_OFFSET {
        // mov x17, #sext32(key); ldr x16, [x16, w17, sxtw]
        a.mov_imm(IP1, key as i32 as i64);
        a.e(0xF860_C800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
        // cbz x16, +2 (past the ret): the block exists, return it
        a.e(0xB400_0000 | 2 << 5 | IP0 as u32);
        a.ret();
    } else {
        // mov x17, #key*8; ldr x16, [x16, x17]
        a.mov_imm(IP1, (key * 8) as i64);
        a.e(0xF860_6800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
        // cbz x16, +2 (past the ret): the block exists, return it
        a.e(0xB400_0000 | 2 << 5 | IP0 as u32);
        a.ret();
    }
    a.stp_pre(FP, LR, SP, -16);
    a.mov_sp(FP, SP);
    a.sub_imm(SP, SP, TLS_SLOW_FRAME);
    for k in 0..8u8 {
        a.stp(false, 2 * k, 2 * k + 1, SP, 16 * k as i32);
    }
    // Full vector arguments survive the first entry mark and its host allocation.
    for k in 0..32u8 {
        a.ldst(0x3D80_0000, 16, k, SP, 128 + 16 * k as i64); // str qK
    }
    a.mov_imm64_fixed(IP1, host);
    a.blr(IP1);
    a.mov(IP0, 0);
    for k in 0..8u8 {
        a.ldp(false, 2 * k, 2 * k + 1, SP, 16 * k as i32);
    }
    for k in 0..32u8 {
        a.ldst(0x3DC0_0000, 16, k, SP, 128 + 16 * k as i64); // ldr qK
    }
    a.mov_sp(SP, FP);
    a.ldp_post(FP, LR, SP, 16);
    a.ret();
    words_to_bytes(&a.w)
}

/// `mrs xN, tpidr_el0` (N or-ed in): Linux / Android thread pointer.
const MRS_TPIDR_EL0: u32 = 0xD53B_D040;
/// `mrs xN, tpidrro_el0` (N or-ed in): Apple pthread TSD base (low 3 bits carry the CPU id).
const MRS_TPIDRRO_EL0: u32 = 0xD53B_D060;

/// `and x16, x16, #~7` (mask 0xffff_ffff_ffff_fff8): clears macOS tpidrro_el0's low-3-bit CPU id.
const MASK_SLOT_BASE: bool = !cfg!(any(target_os = "android", target_os = "linux"));
const fn and_slot_base(reg: u8) -> u32 { 0x927D_F000 | (reg as u32) << 5 | reg as u32 }
const AND_SLOT_BASE: u32 = and_slot_base(IP0);

#[cfg(not(any(target_os = "android", target_os = "linux")))]
const MRS_SLOT_BASE: u32 = MRS_TPIDRRO_EL0;
#[cfg(any(target_os = "android", target_os = "linux"))]
const MRS_SLOT_BASE: u32 = MRS_TPIDR_EL0;

/// Under Relax on Android and Linux a runtime's block pointer is a word of the outermost
/// runtime's block: the key holds the outer cell's signed i32 byte offset from tpidr_el0 in its
/// high half and the word's u32 byte offset in that block in its low half (os/tls.rs `cell_key`),
/// as `x64::TLS_TWO_LOAD`.
pub const TLS_TWO_LOAD: bool = cfg!(any(target_os = "android", target_os = "linux")) && cfg!(relax);

/// On native Linux AArch64 (`not(relax)`), `Env::tls_key` holds a signed i32 byte offset from
/// `tpidr_el0` (not an 8-byte slot index), loaded via `Pool64` + `ldr x16, [x16, w17, sxtw]` so
/// static TLS blocks larger than 32 KiB (e.g. with `PROGRAM_TLS`) stay in reach.
pub const TLS_BYTE_OFFSET: bool = cfg!(target_os = "linux") && !TLS_TWO_LOAD;

/// With x16 = the thread's slot/TP base and x17 = a two-load key (`TLS_TWO_LOAD`): x16 = the
/// outermost runtime's block, then this runtime's word in it. Returns the `cbz` taken when the
/// thread has no outermost block yet, for the caller to patch to its slow path.
fn tls_two_loads(a: &mut Asm) -> usize {
    // add x16, x16, x17, asr #32; ldr x16, [x16]
    a.e(0x8B80_8000 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
    a.e(0xF940_0000 | (IP0 as u32) << 5 | IP0 as u32);
    let none = a.cbz(IP0);
    // ldr x16, [x16, w17, uxtw]
    a.e(0xF860_4800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
    none
}

/// `thread_pointer() -> u64`: returns `tpidr_el0` (`mrs x0, tpidr_el0; ret`), used by Linux
/// AArch64 static TLS initialization (`os/tls.rs` `mod fixed`).
pub fn thread_pointer_reader() -> Vec<u8> {
    words_to_bytes(&[MRS_TPIDR_EL0, 0xD65F_03C0])
}

pub fn tsd_reader() -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.e(MRS_SLOT_BASE | IP0 as u32);
    if MASK_SLOT_BASE {
        a.e(AND_SLOT_BASE);
    }
    // ldr x0, [x16, x0, lsl #3]
    a.e(0xF860_7800 | (IP0 as u32) << 5);
    a.ret();
    words_to_bytes(&a.w)
}

/// `tls_read(key) -> u64` (key in x0): the word the two-load fetch (`TLS_TWO_LOAD`) reads for
/// `key`, 0 when the slot word is null. A runtime checks its key with it.
pub fn tls2_reader() -> Vec<u8> {
    let mut a = Asm { w: Vec::new(), flags: None };
    a.e(MRS_SLOT_BASE | IP0 as u32);
    if MASK_SLOT_BASE {
        a.e(AND_SLOT_BASE);
    }
    // add x16, x16, x0, asr #32; ldr x16, [x16]; cbz x16, +3
    a.e(0x8B80_8000 | (IP0 as u32) << 5 | IP0 as u32);
    a.e(0xF940_0000 | (IP0 as u32) << 5 | IP0 as u32);
    a.e(0xB400_0000 | 3 << 5 | IP0 as u32);
    // ldr x0, [x16, w0, uxtw]; ret
    a.e(0xF860_4800 | (IP0 as u32) << 5);
    a.ret();
    // movz x0, #0; ret
    a.e(0xD280_0000);
    a.ret();
    words_to_bytes(&a.w)
}

#[cfg(test)]
#[path = "tests/isel_sched_arm64.rs"]
mod isel_sched;

#[cfg(test)]
mod cross_tests {
    use super::*;

    /// The legalisers' features are collected once, on the body as it came in. Each rewrite voids
    /// them: a body that needs several gives the code of one legalised beforehand.
    #[test]
    fn legal_features_expire_with_each_rewrite() {
        use crate::legal;
        let options = relax_session::Options::default();
        let env = Env::standalone(true);
        let dot = target_dotprod(&options);
        let native = |op| vx_native(op) && (dot || !matches!(op, VX::SDot | VX::UDot));
        for cls in [Cls::V128, Cls::V256, Cls::V512] {
            for kinds in 0..8u32 {
                let mut f = Func::new("legal".into(), 0);
                let [p, m] = std::array::from_fn(|_| f.vreg(Cls::I));
                let [a, b, c, d] = std::array::from_fn(|_| f.vreg(cls));
                f.set_params([p, m]);
                f.block();
                let mut insts = vec![Inst::VLoad(a, p, 0), Inst::VLoad(b, p, 64), Inst::VLoad(c, p, 128), Inst::VX(VX::Add(VW::S), d, a, b)];
                if kinds & 1 != 0 { insts.push(Inst::VMaskLoad(c, p, 128, VW::S, m)); }
                if kinds & 2 != 0 { insts.push(Inst::VFma(true, false, true, false, d, a, b, c)); }
                if kinds & 4 != 0 { insts.push(Inst::VX(VX::MulLo(VW::D), d, d, c)); }
                insts.push(Inst::VStore(p, 192, d));
                f.blocks.at_mut(0).set_insts(insts, 1);
                f.blocks[0].term = Term::Ret0;
                f.verify().unwrap();
                let mut g = f.clone();
                legal::split_v512(&mut g);
                assert_eq!(legal::lower_vmask(&mut g, &|_| false).is_some(), kinds & 1 != 0);
                legal::split_v256(&mut g);
                assert_eq!(legal::expand_fma_negations(&mut g, false), kinds & 2 != 0);
                assert_eq!(legal::legalize(&mut g, &native, true), kinds & 4 != 0);
                let (got, want) = (compile(&options, &f, &env).unwrap(), compile(&options, &g, &env).unwrap());
                assert_eq!((got.code, got.pc_map, got.frame_size), (want.code, want.pc_map, want.frame_size), "{cls:?} {kinds:#b}");
            }
        }
    }

    pub(super) fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
        let bi = f.block() as usize;
        f.blocks.at_mut(bi).set_insts(insts, 0);
        f.blocks[bi].term = term;
    }

    pub(super) fn emit(f: &Func, flags: &[&str]) -> Compiled {
        f.verify().unwrap();
        let mut options = relax_session::Options::default();
        options.opt.push("+checkra".into());
        options.opt.extend(flags.iter().map(|s| s.to_string()));
        compile(&options, f, &Env::standalone(true)).unwrap()
    }

    // the analyses zero_facts makes in one walk, each on its own

    fn zero_compare_consts(f: &Func) -> Vec<bool> {
        let n = f.vregs.len();
        let mut ndef = vec![0u32; n];
        let mut z = vec![false; n];
        let mut other = vec![false; n];
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in b.insts {
                i.defs(&f.ops, |d| ndef[d.0 as usize] += 1);
                if let Inst::Fconst(d, 0, _) = *i {
                    z[d.0 as usize] = true;
                }
                if !matches!(i, Inst::FCmp(..)) {
                    regalloc::for_uses(&f.ops, i, |u| other[u.0 as usize] = true);
                }
            }
            let mut t = Vec::new();
            regalloc::term_uses(&f.ops, &b.term, &mut t);
            for u in t {
                other[u.0 as usize] = true;
            }
        }
        (0..n).map(|v| z[v] && ndef[v] == 1 && !other[v]).collect()
    }

    fn zero_vectors(f: &Func) -> (Vec<bool>, Vec<bool>) {
        let n = f.vregs.len();
        let mut defs = vec![0u32; n];
        let mut zint = vec![false; n];
        let mut zvec = vec![false; n];
        let mut fload = vec![false; n];
        for b in &f.blocks {
            for i in b.insts {
                i.defs(&f.ops, |d| defs[d.0 as usize] += 1);
                match *i {
                    Inst::Iconst(d, 0) => zint[d.0 as usize] = true,
                    Inst::VConst(d, 0) => zvec[d.0 as usize] = true,
                    Inst::Load(Mem::F32, d, ..) | Inst::LoadX(Mem::F32, d, ..) => fload[d.0 as usize] = true,
                    _ => {}
                }
            }
        }
        for p in &f.params {
            defs[p.vreg.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in b.insts {
                if let Inst::VX(VX::FromLo64, d, k, _) = *i {
                    if zint[k.0 as usize] && defs[k.0 as usize] == 1 {
                        zvec[d.0 as usize] = true;
                    }
                }
            }
        }
        ((0..n).map(|v| zvec[v] && defs[v] == 1).collect(), (0..n).map(|v| fload[v] && defs[v] == 1).collect())
    }

    /// Single-definition values that are zero in every bit (zero_vectors' vectors, Iconst 0, Fconst +0.0)
    fn zero_values(f: &Func, zero_vec: &[bool]) -> Vec<bool> {
        let n = f.vregs.len();
        let mut defs = vec![0u32; n];
        let mut z = zero_vec.to_vec();
        for p in &f.params {
            defs[p.vreg.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in b.insts {
                i.defs(&f.ops, |d| defs[d.0 as usize] += 1);
                if let Inst::Iconst(d, 0) | Inst::Fconst(d, 0, _) = *i {
                    z[d.0 as usize] = true;
                }
            }
        }
        (0..n).map(|v| z[v] && defs[v] == 1).collect()
    }

    /// Each packed per-vreg fact is its analysis' own answer.
    pub(super) fn check_vreg_facts(f: &Func) {
        let options = relax_session::Options::default();
        let nv = f.vregs.len();
        let mut info = Vec::new();
        vreg_facts(&options, f, &mut info, &mut GenScratch::take());
        let seek = zero_sources(f);
        let low = crate::passes::low_bits_only(&options, f);
        assert!(seek.narrow || !low.contains(&true), "{}: a narrow result nobody saw", f.name());
        let za = if seek.casts { crate::passes::zero_above(&options, f, &low) } else { vec![0; nv] };
        let sa = if seek.casts { regalloc::sign_above(&options, f, &low) } else { vec![0; nv] };
        let (zv, fl) = zero_vectors(f);
        let (zval, zc) = (zero_values(f, &zv), zero_compare_consts(f));
        let q = if seek.minmax && !seek.fp_env { quiet_fp_vregs(&options, f) } else { Vec::new() };
        assert_eq!(info.len(), nv, "{}: one word per vreg", f.name());
        for v in 0..nv {
            let w = info[v];
            assert_eq!(w & VI_LOW_ONLY != 0, low[v], "{} v{v}: low_only", f.name());
            assert_eq!((w >> 8) as u8, za[v], "{} v{v}: zero_above", f.name());
            assert_eq!((w >> 16) as u8, sa[v], "{} v{v}: sign_above", f.name());
            assert_eq!(w & VI_ZERO_VEC != 0, zv[v], "{} v{v}: zero_vec", f.name());
            assert_eq!(w & VI_F32_LOAD != 0, fl[v], "{} v{v}: f32_load", f.name());
            assert_eq!(w & VI_ZERO_VAL != 0, zval[v], "{} v{v}: zero_val", f.name());
            assert_eq!(w & VI_ZERO_CMP != 0, zc[v], "{} v{v}: zero_cmp", f.name());
            assert_eq!((w >> VI_QUIET_SHIFT) as u8 & (QUIET_S | QUIET_D), q.get(v).copied().unwrap_or(0), "{} v{v}: quiet widths", f.name());
            assert_eq!(w >> 24, 0, "{} v{v}: nothing above sign_above", f.name());
        }
    }

    #[test]
    fn vreg_facts_are_the_separate_analyses() {
        for seed in 0..600 { check_vreg_facts(&mixed_func(seed)); }
    }

    /// Small bodies with loops, steps, selects, float and vector code, each of a random choice of
    /// the kinds of instruction: most lack something a rewrite or an analysis looks for.
    fn mixed_func(seed: u64) -> Func {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 8) as usize % n
        };
        let mut f = Func::new("mixed".into(), 0);
        let [p, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
        let fx = f.vreg(Cls::F64);
        f.set_params([p, x, y, fx]);
        f.push_ret(Cls::I);
        let nb = 2 + below(6);
        for _ in 0..nb { f.block(); }
        let kinds: Vec<usize> = (0..14).filter(|_| below(2) == 0).collect();
        let (calls_vec, branches) = (kinds.contains(&10) || kinds.contains(&11), below(4) != 0);
        // the variables, set from the parameters by instructions nothing looks for
        let mut ints = vec![x, y];
        let (mut f64s, mut f32s, mut vecs) = (vec![fx], Vec::new(), Vec::new());
        for _ in 0..3 {
            let (i, d, s) = (f.vreg(Cls::I), f.vreg(Cls::F64), f.vreg(Cls::F32));
            let mut b = f.blocks.at_mut(0);
            b.push(Inst::INot(U64, i, x), 1);
            b.push(Inst::FBin(FOp::Add, true, d, fx, fx), 2);
            b.push(Inst::Conv(Conv::F64ToF32, s, fx), 3);
            ints.push(i);
            f64s.push(d);
            f32s.push(s);
            if calls_vec {
                let v = f.vreg(Cls::V128);
                f.blocks.at_mut(0).push(Inst::VX(VX::FromLo64, v, x, x), 4);
                vecs.push(v);
            }
        }
        let held = (ints.len(), f64s.len(), f32s.len(), vecs.len());
        for bi in 0..nb {
            // (a value made in a block is read there alone: nothing is read unwritten)
            ints.truncate(held.0);
            f64s.truncate(held.1);
            f32s.truncate(held.2);
            vecs.truncate(held.3);
            for n in 0..below(9) {
                if kinds.is_empty() { break; }
                let pos = (100 * bi + n + 5) as u64;
                let [a, b, c] = [(); 3].map(|_| ints[below(ints.len())]);
                let [ga, gb] = [(); 2].map(|_| f64s[below(f64s.len())]);
                let [sa, sb] = [(); 2].map(|_| f32s[below(f32s.len())]);
                let fresh = below(2) == 0;
                let d = if fresh { f.vreg(Cls::I) } else { ints[2 + below(3)] };
                let gd = if fresh { f.vreg(Cls::F64) } else { f64s[1 + below(3)] };
                let sd = if fresh { f.vreg(Cls::F32) } else { f32s[below(3)] };
                let k = [0, 1, 5, 255, 0x1234_5678, 1 << 40, -1][below(7)];
                let ty = [U64, I64, U32, IntTy { bits: 32, signed: true }, IntTy { bits: 8, signed: false }][below(5)];
                let op = [IOp::Add, IOp::Sub, IOp::And, IOp::Xor, IOp::Mul, IOp::Shr][below(6)];
                let cc = [Cond::Eq, Cond::Lt, Cond::Gt, Cond::Ge][below(4)];
                let off = 16 * below(3) as i32;
                let mut out: Vec<Inst> = Vec::new();
                let (mut made, mut made_f, mut made_s) = (false, false, false);
                match kinds[below(kinds.len())] {
                    0 => { out.push(Inst::Iconst(d, k)); made = true; }
                    1 => { out.push(Inst::Mov(d, a)); made = true; }
                    2 => { out.push(Inst::IBin(op, ty, d, a, b)); made = true; }
                    3 => { out.push(Inst::IBinI(op, ty, d, a, if op == IOp::Shr { 3 } else { k })); made = true; }
                    4 => { out.push(if fresh { Inst::ICmp(cc, below(2) == 0, d, a, b) } else { Inst::ICmpI(cc, below(2) == 0, d, a, k) }); made = true; }
                    5 => { out.push(Inst::Sel(d, a, b, c)); made = true; }
                    6 => {
                        // a counter step, with or without a constant before its copy
                        let (t, v) = (f.vreg(Cls::I), ints[2 + below(3)]);
                        out.push(if below(3) == 0 { Inst::IBin(IOp::Add, U64, t, v, a) } else { Inst::IBinI(IOp::Add, U64, t, v, 1) });
                        if below(2) == 0 {
                            let z = f.vreg(Cls::I);
                            out.push(Inst::Iconst(z, k));
                            ints.push(z);
                        }
                        out.push(Inst::Mov(v, t));
                    }
                    7 => match below(4) {
                        0 => { out.push(Inst::Load(Mem::Int(8, false), d, p, off)); made = true; }
                        1 => out.push(Inst::Store(Mem::Int(8, false), p, off, a)),
                        2 => { out.extend([Inst::LoadX(Mem::Int(4, false), d, p, y, 2, off), Inst::StoreX(Mem::Int(4, false), p, y, 2, off + 4, d)]); made = true; }
                        _ => { out.push(Inst::Load(Mem::F32, sd, p, off)); made_s = true; }
                    },
                    8 => match below(4) {
                        0 => { out.push(Inst::Fconst(gd, if fresh { 0 } else { 1.5f64.to_bits() }, true)); made_f = true; }
                        1 => { out.push(Inst::Fconst(sd, if fresh { 0 } else { 1.5f32.to_bits() as u64 }, false)); made_s = true; }
                        2 => { out.push(Inst::FCmp(cc, true, d, ga, gb)); made = true; }
                        _ => { out.push(Inst::FBin(if fresh { FOp::Min } else { FOp::Mul }, true, gd, ga, gb)); made_f = true; }
                    },
                    9 => {
                        out.push(if below(2) == 0 { Inst::FUnary(FUn::Neg, true, gd, ga) } else { Inst::FMulAdd(false, false, true, gd, ga, gb, fx) });
                        made_f = true;
                    }
                    e @ (10 | 11) => {
                        let [va, vb] = [(); 2].map(|_| vecs[below(vecs.len())]);
                        let v = if fresh { f.vreg(Cls::V128) } else { vecs[below(3)] };
                        out.push(match (e, below(6)) {
                            (10, 0) => Inst::VConst(v, k as u32 & 1),
                            (10, 1) => Inst::VSplat(v, sa),
                            (10, 2) => Inst::VX(VX::FMul(VW::S, NanBits::Host), v, va, vb),
                            (10, 3) => Inst::VX(VX::ShrUV(VW::S), v, va, vb),
                            (10, _) => Inst::VX(VX::Add(VW::S), v, va, vb),
                            (_, 0) => Inst::VX(VX::Splat(VW::D), v, a, a),
                            (_, 1) => Inst::VLoad(v, p, off),
                            (_, 2) => Inst::VX(VX::FromLo64, v, a, a),
                            _ => Inst::VX(VX::Xor, v, va, vb),
                        });
                        if e == 11 { out.push(Inst::VStore(p, off, v)); }
                        if fresh { vecs.push(v); }
                    }
                    12 => match below(3) {
                        0 => { out.push(Inst::Conv(Conv::IntToInt(ty), d, a)); made = true; }
                        1 => { out.push(Inst::IBit(BitOp::Bswap, d, a)); made = true; }
                        _ => { out.push(Inst::FBin(FOp::Add, false, sd, sa, sb)); made_s = true; }
                    },
                    _ => { out.push(Inst::Conv(Conv::FToBits(true), d, ga)); made = true; }
                }
                if fresh && made { ints.push(d); }
                if fresh && made_f { f64s.push(gd); }
                if fresh && made_s { f32s.push(sd); }
                for i in out { f.blocks.at_mut(bi).push(i, pos); }
            }
            let c = ints[below(ints.len())];
            let (t, next) = (below(nb) as u32, ((bi + 1) % nb) as u32);
            f.blocks[bi].term = match below(6) {
                _ if bi + 1 == nb => Term::Ret1(c),
                0 => Term::Ret1(c),
                1 | 2 if t != next && branches => Term::Branch(c, t, next),
                3 | 4 if t != next && branches => Term::Branch(c, next, t),
                5 => Term::Jump(t),
                _ => Term::Jump(next),
            };
            f.blocks.set_term_pos(bi, (100 * bi + 99) as u64);
        }
        f.verify().unwrap();
        f
    }

    /// The code, and all that is recorded with it, of `f` with RELAX_OPT tokens `flags`.
    fn parts(f: &Func, flags: &[&str]) -> (Vec<u8>, Vec<RelocAt>, IrFeatureMask, Vec<(u32, u64)>, u32, u32) {
        let c = emit(f, flags);
        (c.code, c.relocs, c.used_features, c.pc_map, c.frame_size, c.text_len)
    }

    /// A rewrite a gate skips would have changed nothing: the code is that of running them all.
    #[test]
    fn prescan_gates_leave_the_code_alone() {
        let mut seen = [[0; 2]; 9];
        for seed in 0..300 {
            let f = mixed_func(seed);
            assert!(parts(&f, &[]) == parts(&f, &["-prescan"]), "seed {seed}\n{}", f.dump());
            let m = PreRaMask::of(&f);
            for (n, on) in [m.fma_negs(), m.zero_compares(), m.any(PreRaMask::SPLAT), m.vconsts(), m.any(PreRaMask::LANE_SHIFT), m.hoist(), m.steps(), m.readers(), m.any(PreRaMask::F64_BITS)].into_iter().enumerate() {
                seen[n][usize::from(on)] += 1;
            }
        }
        assert!(seen.iter().flatten().all(|&n| n > 5), "each gate opens and closes: {seen:?}");
    }

    /// What a rewrite looks for may only be there after the ones before it.
    #[test]
    fn prescan_gates_follow_what_earlier_rewrites_make() {
        const W: Mem = Mem::Int(8, false);
        let mut out: Vec<(Func, &str, u32)> = Vec::new();
        // `i = i + one`: an immediate step only once the constant is folded into it
        let mut f = Func::new("step_of_a_constant".into(), 0);
        let [p, n, one, i, old, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, n]);
        f.push_ret(Cls::I);
        block(&mut f, vec![Inst::Iconst(one, 1), Inst::Iconst(i, 0)], Term::Jump(1));
        block(&mut f, vec![Inst::Mov(old, i), Inst::IBin(IOp::Add, U64, i, i, one), Inst::Store(W, p, 0, old), Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, 1, 2));
        block(&mut f, vec![], Term::Ret1(i));
        out.push((f, "-sinkinc", PreRaMask::STEP));
        // `t = i + 1; k = constant; i = t`: a step only once the constant is hoisted from between
        let mut f = Func::new("step_around_a_constant".into(), 0);
        let [p, n, k, i, t, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, n]);
        f.push_ret(Cls::I);
        block(&mut f, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        block(&mut f, vec![
            Inst::IBinI(IOp::Add, U64, t, i, 1), Inst::Iconst(k, 1 << 40), Inst::Mov(i, t),
            Inst::Store(W, p, 0, k), Inst::Store(W, p, 8, n), Inst::ICmp(Cond::Lt, false, c, i, n),
        ], Term::Branch(c, 1, 2));
        block(&mut f, vec![], Term::Ret1(i));
        out.push((f, "-sinkinc", 0));
        // a jump to a block that only branches on a constant bool: no compare anywhere. In a loop,
        // that block also makes a constant, and is empty only once it is hoisted
        for looped in [false, true] {
            let mut f = Func::new("jump_to_a_known_branch".into(), 0);
            let [p, w, v, k] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p]);
            f.push_ret(Cls::I);
            block(&mut f, vec![], Term::Jump(1));
            block(&mut f, vec![Inst::Load(W, w, p, 0)], Term::Branch(w, 2, 3));
            block(&mut f, vec![Inst::Iconst(v, 1)], Term::Jump(4));
            block(&mut f, vec![Inst::Load(W, v, p, 8)], Term::Jump(4));
            block(&mut f, if looped { vec![Inst::Iconst(k, 1 << 40)] } else { vec![] }, Term::Branch(v, 5, 6));
            block(&mut f, vec![Inst::Store(W, p, 16, if looped { k } else { w })], if looped { Term::Jump(1) } else { Term::Ret1(w) });
            block(&mut f, vec![], Term::Ret1(v));
            out.push((f, "-cmpread", PreRaMask::CMP));
        }
        // the overflow branch is made of the compare branch that is made of the compare
        let mut f = Func::new("overflow".into(), 0);
        let [a, b, d, xa, xb, both, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b]);
        f.push_ret(Cls::I);
        block(&mut f, vec![
            Inst::IBin(IOp::Add, I64, d, a, b), Inst::IBin(IOp::Xor, I64, xa, a, d), Inst::IBin(IOp::Xor, I64, xb, b, d),
            Inst::IBin(IOp::And, I64, both, xa, xb), Inst::ICmpI(Cond::Lt, true, c, both, 0),
        ], Term::Branch(c, 1, 2));
        // (the store keeps it a branch)
        block(&mut f, vec![Inst::Store(Mem::Int(8, false), a, 0, b)], Term::Ret1(a));
        block(&mut f, vec![], Term::Ret1(d));
        out.push((f, "-ovfbr", 0));
        // an f64's bits on their way to a vector: no op kind of its own
        let mut f = Func::new("bits_to_a_lane".into(), 0);
        let [p, t] = std::array::from_fn(|_| f.vreg(Cls::I));
        let x = f.vreg(Cls::F64);
        let [a, v, s, u] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([p, x]);
        block(&mut f, vec![
            Inst::VLoad(a, p, 0), Inst::Conv(Conv::FToBits(true), t, x), Inst::VX(VX::Add(VW::S), s, a, a),
            Inst::VX(VX::FromLo64, v, t, t), Inst::VX(VX::Add(VW::S), u, s, v), Inst::VStore(p, 0, u),
        ], Term::Ret0);
        out.push((f, "-lanemov", 0));
        // two splats of one constant: vector constants to share only once they are folded
        let mut f = Func::new("splats_of_a_constant".into(), 0);
        let p = f.vreg(Cls::I);
        let k = f.vreg(Cls::F32);
        let [a, s, t, b, c] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([p]);
        let add = VX::FAdd(VW::S, NanBits::Host);
        block(&mut f, vec![
            Inst::Fconst(k, 1.5f32.to_bits() as u64, false), Inst::VSplat(s, k), Inst::VSplat(t, k),
            Inst::VLoad(a, p, 0), Inst::VX(add, b, a, s), Inst::VX(add, c, b, t), Inst::VStore(p, 0, c),
        ], Term::Ret0);
        out.push((f, "-a64vconst", PreRaMask::VCONST));
        for (f, off, lacks) in &out {
            f.verify().unwrap();
            assert!(!PreRaMask::of(f).any(*lacks), "{}: what the rewrite looks for is not there yet", f.name());
            // (-a64edges: the edge threading before them takes the known branches too)
            let code = parts(f, &["-a64edges"]);
            assert!(code == parts(f, &["-a64edges", "-prescan"]), "{}: the gates change its code", f.name());
            assert!(code.0 != parts(f, &["-a64edges", off]).0, "{}: the rewrite ({off}) does nothing", f.name());
        }
    }

    /// The kept buffers hold nothing of the function before: whatever came first, the code is a fresh
    /// thread's.
    #[test]
    fn kept_buffers_carry_nothing_over() {
        let mut funcs: Vec<Func> = (0..40).map(|n| mixed_func(1000 + n)).collect();
        let (a, big) = crate::regalloc::scratch_test_funcs();
        funcs.extend([a, big]);
        let flags: &[&[&str]] = &[&[]];
        for flags in flags {
            let fresh: Vec<_> = funcs.iter().map(|f| std::thread::scope(|s| s.spawn(|| parts(f, flags)).join().unwrap())).collect();
            let n = funcs.len();
            let orders = [(0..n).collect::<Vec<_>>(), (0..n).rev().collect(), (0..n).flat_map(|k| [n - 1, k]).collect()];
            for k in orders.into_iter().flatten() {
                assert!(parts(&funcs[k], flags) == fresh[k], "{flags:?} {k}\n{}", funcs[k].dump());
            }
        }
    }

    /// The same buffers serve function after function; what a thread keeps of both kinds together
    /// has one limit, whoever hands them back.
    #[test]
    fn kept_buffers_are_reused_and_bounded() {
        let (a, _) = crate::regalloc::scratch_test_funcs();
        let at = || GEN_SCRATCH.with(|c| c.look(|s|
            (s.flags.as_ptr(), s.low.as_ptr(), s.uses.as_ptr(), s.merged.as_ptr(), s.tu.as_ptr(), s.bare_pos.as_ptr(), s.dom_read.as_ptr(), s.pads.as_ptr())));
        for _ in 0..2 { emit(&a, &[]); }
        let before = at();
        emit(&a, &[]);
        assert_eq!(at(), before);
        // (a scalar body without zero constants or narrow results touches none of the fact buffers)
        let mut plain = Func::new("plain".into(), 0);
        let [x, y] = std::array::from_fn(|_| plain.vreg(Cls::I));
        plain.set_params([x]);
        plain.push_ret(Cls::I);
        block(&mut plain, vec![Inst::IBinI(IOp::Add, U64, y, x, 1)], Term::Ret1(y));
        let (mut info, mut none) = (Vec::new(), GenScratch::default());
        vreg_facts(&Default::default(), &plain, &mut info, &mut none);
        assert_eq!(info, [0, 0]);
        assert_eq!((none.flags.capacity(), none.low.capacity(), none.tu.capacity()), (0, 0, 0));

        let limit = regalloc::MAX_RETAIN_BYTES;
        let mut s = GenScratch::take();
        s.uses.reserve_exact(limit * 3 / 4 / 4);
        s.keep();
        assert!(GenScratch::take().uses.capacity() >= limit * 3 / 4 / 4, "one buffer under the limit is kept");
        let mut s = GenScratch::take();
        s.uses.reserve_exact(limit * 3 / 4 / 4);
        s.bare_pos.reserve_exact(limit * 3 / 4 / 8);
        s.keep();
        assert_eq!(GEN_SCRATCH.with(|c| c.take()).uses.capacity(), 0, "two that pass it together are not");

        // one of each kind (MiB of GenScratch, of EmitScratch), handed back in either order: past the
        // limit together the bigger goes
        const MIB: usize = 1 << 20;
        for (own, shared) in [(1, 2), (1, 3), (3, 1), (2, 3), (3, 2), (3, 3)] {
            for own_first in [false, true] {
                GEN_SCRATCH.with(|c| drop(c.take()));
                EMIT_SCRATCH.with(|c| drop(c.take()));
                let (mut g, mut e) = (GenScratch::take(), EmitScratch::take());
                g.uses.reserve_exact(own * MIB / 4);
                e.w.reserve_exact(shared * MIB / 4);
                if own_first { g.keep(); e.keep(); } else { e.keep(); g.keep(); }
                let held = (GEN_SCRATCH.with(|c| c.look(|s| s.uses.capacity() * 4)), EMIT_SCRATCH.with(|c| c.look(|s| s.w.capacity() * 4)));
                assert!(held.0 + held.1 <= limit, "{own} + {shared} MiB: {held:?} kept");
                let (own_stays, shared_stays) = (held.0 >= own * MIB, held.1 >= shared * MIB);
                match own.cmp(&shared) {
                    _ if own + shared < 4 => assert!(own_stays && shared_stays, "{own} + {shared} MiB: {held:?}"),
                    std::cmp::Ordering::Equal => assert!(own_stays != shared_stays, "{own} + {shared} MiB: {held:?}"),
                    o => assert_eq!((own_stays, shared_stays), (o.is_lt(), o.is_gt()), "{own} + {shared} MiB, {own_first}"),
                }
            }
        }
        // the Tier-1.5 emitter's hand-back and the copy merging's count what is kept of the other
        let mut base = a.clone();
        base.set_baseline(true);
        GEN_SCRATCH.with(|c| drop(c.take()));
        EMIT_SCRATCH.with(|c| drop(c.take()));
        let (mut g, mut e) = (GenScratch::take(), EmitScratch::take());
        g.uses.reserve_exact(2 * MIB / 4);
        g.keep();
        e.w.reserve_exact(MIB / 4);
        e.pc_map.reserve_exact(MIB / 2 / 16);
        e.keep();
        for f in [&base, &a] {
            emit(f, &[]);
            let held = (GEN_SCRATCH.with(|c| c.look(|s| s.uses.capacity() * 4)), EMIT_SCRATCH.with(|c| c.look(|s| s.w.capacity() * 4 + s.pc_map.capacity() * 16)));
            assert!(held.0 >= 2 * MIB && held.1 >= MIB && held.0 + held.1 <= limit, "{held:?}");
        }
    }

    /// With the heap counted, a kept buffer that grows in a program domain's run phase moves to the
    /// domain's heap. The copy merging's then goes with the domain, not back to the thread.
    #[test]
    fn a_domain_keeps_its_buffers() {
        use relax_base::zone_alloc::domain_owns;
        if !crate::regalloc::with_heap_accounting(module_path!(), "a_domain_keeps_its_buffers") { return; }
        // more values, and more instructions in the block, than the buffers start with room for
        let mut f = Func::new("copies".into(), 0);
        let [x, v] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        f.push_ret(Cls::I);
        let mut insts = vec![Inst::Mov(v, x)];
        for k in 0..100 {
            let t = f.vreg(Cls::I);
            insts.extend([Inst::IBin(IOp::Mul, U64, t, v, x), Inst::IBinI(IOp::Xor, U64, v, v, k), Inst::Mov(v, t)]);
        }
        insts.extend((0..40).flat_map(|_| {
            let t = f.vreg(Cls::I);
            [Inst::IBin(IOp::Add, U64, t, v, x), Inst::Mov(v, t)]
        }));
        block(&mut f, insts, Term::Ret1(v));
        crate::regalloc::in_a_domain(|| {
            let merge = || {
                let mut g = std::borrow::Cow::Borrowed(&f);
                merge_copies_cow(&mut g);
                assert!(matches!(g, std::borrow::Cow::Owned(_)), "copies are merged");
            };
            let caps = || GEN_SCRATCH.with(|c| c.look(|s| (s.uses.capacity(), s.merged.capacity())));
            {
                let _run = relax_session::phase::run();
                merge();
            }
            assert_eq!(caps(), (0, 0), "both grew on the domain's heap");
            merge();
            assert!(caps().0 >= f.vregs.len() && caps().1 > 40, "{:?}", caps());
            // a whole emission: every buffer of both kinds
            GEN_SCRATCH.with(|c| drop(c.take()));
            EMIT_SCRATCH.with(|c| drop(c.take()));
            let code = emit(&f, &[]).code;
            GEN_SCRATCH.with(|c| drop(c.take()));
            EMIT_SCRATCH.with(|c| drop(c.take()));
            {
                let _run = relax_session::phase::run();
                assert!(emit(&f, &[]).code == code);
            }
            EMIT_SCRATCH.with(|c| c.look(|s| {
                let EmitScratch { w, fixups, fpool, vpool, apool, block_pos, next_block, thru, slot_off, slot_cell, slot_pos, vreg_info, pc_map, relocs } = s;
                let at: [*const u8; 14] = [w.as_ptr().cast(), fixups.as_ptr().cast(), fpool.as_ptr().cast(), vpool.as_ptr().cast(), apool.as_ptr().cast(), block_pos.as_ptr().cast(), next_block.as_ptr().cast(),
                    thru.as_ptr().cast(), slot_off.as_ptr().cast(), slot_cell.as_ptr().cast(), slot_pos.as_ptr().cast(), vreg_info.as_ptr().cast(), pc_map.as_ptr().cast(), relocs.as_ptr().cast()];
                assert_eq!(at.map(domain_owns), [false; 14]);
                assert_eq!(w.capacity(), 0, "the code outgrew its buffer on the domain's heap");
            }));
            GEN_SCRATCH.with(|c| c.look(|s| {
                let GenScratch { bare_pos, dom_read, cbuf, pads, post_skip, flags, low, uses, merged, tu } = s;
                let at: [*const u8; 10] = [bare_pos.as_ptr().cast(), dom_read.as_ptr().cast(), cbuf.as_ptr().cast(), pads.as_ptr().cast(), post_skip.as_ptr().cast(), flags.as_ptr(), low.as_ptr().cast(),
                    uses.as_ptr().cast(), merged.as_ptr().cast(), tu.as_ptr().cast()];
                assert_eq!(at.map(domain_owns), [false; 10]);
            }));
            assert!(emit(&f, &[]).code == code);
        });
    }

    pub(super) fn words(body: &Compiled) -> Vec<u32> {
        body.code[..body.text_len as usize].chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
    }

    /// Compares with a multiple of 4096 take the shifted immediate; the next constant does not.
    #[test]
    fn compare_with_a_shifted_immediate() {
        for (k, word) in [(0x11_0000i64, Some(0xF140_001F | 0x110 << 10)), (0xff_f000, Some(0xF140_001F | 0xfff << 10)), (-0x1000, Some(0xB140_001F | 1 << 10)), (0x100_0000, None), (0x1001, None)] {
            let mut f = Func::new("cmp_page".into(), 0);
            let [x, c] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(x.into());
            f.push_ret(Cls::I);
            block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, x, k)], Term::Ret1(c));
            let w = words(&emit(&f, &[]));
            let found = w.iter().find(|w| *w & 0xBFC0_001F == 0xB140_001F).map(|w| w & !(31 << 5));
            assert_eq!(found, word, "{k:#x}");
        }
    }

    /// `c <= 0x10ffff` is a compare with 0x110000, and a u32 against `!0` a 32-bit cmn; a value that
    /// may have higher bits keeps its constant.
    #[test]
    fn compare_with_the_end_of_a_page_or_of_u32() {
        for (c, signed, k, narrow, word) in [
            (Cond::Le, false, 0x10_ffff, false, Some(0xF144_401F)), (Cond::Gt, true, 0x10_ffff, false, Some(0xF144_401F)),
            (Cond::Lt, false, 0x10_ffff, false, None), (Cond::Eq, false, 0x10_ffff, false, None),
            (Cond::Eq, false, 0xffff_ffff, true, Some(0x3100_041F)), (Cond::Ge, true, 0xffff_ff00, true, Some(0x3104_001F)),
            (Cond::Eq, false, 0xffff_ffff, false, None),
        ] {
            let mut f = Func::new("cmp_end".into(), 0);
            let [x, y, d] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(x.into());
            f.push_ret(Cls::I);
            let from = if narrow { Inst::Conv(Conv::IntToInt(U32), y, x) } else { Inst::IBinI(IOp::Mul, U64, y, x, 3) };
            block(&mut f, vec![from, Inst::ICmpI(c, signed, d, y, k)], Term::Ret1(d));
            let body = emit(&f, &[]);
            let w = words(&body);
            assert_eq!(w.iter().map(|w| w & !(31 << 5)).find(|w| Some(*w) == word), word, "{c:?} {k:#x} {w:x?}");
            assert_eq!(w.iter().any(|w| *w & 0xFFE0_FC1F == 0xEB00_001F), word.is_none(), "{c:?} {k:#x} {w:x?}");
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: the code has this signature (integer registers only) and stays mapped.
                let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for x in [0, 1, k as u64 - 1, k as u64, k as u64 + 1, 0x5_ffff, 0x6_0000, k as u64 | 7 << 32, u64::MAX] {
                    let y = if narrow { x as u32 as u64 } else { x.wrapping_mul(3) };
                    let o = if signed { (y as i64).cmp(&k) } else { y.cmp(&(k as u64)) };
                    let want = match c { Cond::Eq => o.is_eq(), Cond::Ne => o.is_ne(), Cond::Lt => o.is_lt(), Cond::Le => o.is_le(), Cond::Gt => o.is_gt(), Cond::Ge => o.is_ge() };
                    assert_eq!(run(x), want as u64, "{x:#x} {c:?} {k:#x}");
                }
            }
        }
    }

    /// Rounding straight into an integer is one convert; a rounded value read again keeps its own.
    #[test]
    fn rounding_converts_are_one_instruction() {
        let modes = [(FUn::RoundEven, 0u32, 0), (FUn::Ceil, 1, 0), (FUn::Floor, 2, 0), (FUn::Trunc, 3, 0), (FUn::RoundAway, 0, 4)];
        for ((op, rmode, opcode), dbl, it, again) in modes.iter().flat_map(|&m| {
            [false, true].into_iter().flat_map(move |d| [U32, U64, I64, IntTy { bits: 8, signed: false }].into_iter().flat_map(move |it| [false, true].map(|again| (m, d, it, again))))
        }) {
            let mut f = Func::new("round".into(), 0);
            let [a, t] = std::array::from_fn(|_| f.vreg(if dbl { Cls::F64 } else { Cls::F32 }));
            let d = f.vreg(Cls::I);
            f.params.push(a.into());
            f.push_ret(Cls::I);
            let mut insts = vec![Inst::FUnary(op, dbl, t, a), Inst::Conv(Conv::FToInt(dbl, it), d, t)];
            if again {
                let e = f.vreg(Cls::I);
                insts.extend([Inst::Conv(Conv::FToBits(dbl), e, t), Inst::IBin(IOp::Xor, U64, d, d, e)]);
            }
            block(&mut f, insts, Term::Ret1(d));
            let w = words(&emit(&f, &[]));
            // frint* and the convert: sf, ftype, rmode, opcode
            let frints = w.iter().filter(|w| *w & 0xFFBC_7C00 == 0x1E24_4000 || *w & 0xFFBF_FC00 == 0x1E26_4000).count();
            let conv = w.iter().find(|w| *w & 0x7F20_FC00 == 0x1E20_0000 && *w >> 17 & 3 != 3).unwrap_or_else(|| panic!("no convert: {w:x?}"));
            let (want, frint) = if again { ((3, 0), 1) } else { ((rmode, opcode), 0) };
            assert_eq!(((conv >> 19 & 3, conv >> 16 & 7 & !1), frints), (want, frint), "{op:?} {dbl} {it:?} {again} {w:x?}");
            assert_eq!((conv >> 31 == 1, conv >> 22 & 3 == 1, conv >> 16 & 1 == 0), (it.bits == 64, dbl, it.signed));
        }
    }

    /// Registers saved around the same calls go to and from neighbouring cells in pairs, off fp
    /// where a big frame puts the cells past sp's reach; each keeps a cell of its own.
    #[test]
    fn call_saves_pair_into_neighbouring_cells() {
        for buffer in [0u32, 4096] {
            let mut f = Func::new("save_pairs".into(), 0);
            let p = f.vreg(Cls::I);
            let live: Vec<VReg> = (0..16).map(|_| f.vreg(Cls::I)).collect();
            let sum = f.vreg(Cls::I);
            f.params.push(p.into());
            f.push_ret(Cls::I);
            let mut insts: Vec<Inst> = live.iter().enumerate().map(|(k, v)| Inst::Load(Mem::Int(8, false), *v, p, 24 * k as i32)).collect();
            if buffer != 0 {
                let a = f.vreg(Cls::I);
                f.slots.push(Slot::new(buffer, 8));
                insts.extend([Inst::SlotAddr(a, 0), f.ops.call(Callee::Fn(8), [a], [])]);
            }
            insts.push(Inst::Iconst(sum, 0));
            for _ in 0..3 {
                insts.push(f.ops.call(Callee::Fn(7), [], []));
                insts.extend(live.iter().map(|v| Inst::IBin(IOp::Add, U64, sum, sum, *v)));
                insts.extend(live.iter().map(|v| Inst::IBin(IOp::Xor, U64, *v, *v, sum)));
            }
            block(&mut f, insts, Term::Ret1(sum));
            let (paired, single) = (emit(&f, &[]), emit(&f, &["-savepair"]));
            // stp / ldp x at a signed offset (not the frame record's pre / post-indexed forms)
            let pairs = |c: &Compiled| words(c).iter().filter(|w| *w & 0xFF80_0000 == 0xA900_0000).count();
            assert_eq!(paired.frame_size, single.frame_size, "the same cells");
            assert!(pairs(&paired) > pairs(&single) && paired.text_len < single.text_len, "{} pairs, {} without; {} bytes, {}", pairs(&paired), pairs(&single), paired.text_len, single.text_len);
        }
    }

    /// `if n == 0 { return key + 1 } for i in 0.. { if p[i] == key { return call(i, key) + n * key + 1 } }`.
    /// The empty case runs without a frame, the search (a loop) and the call have one; both ways
    /// end in one block.
    fn late_search() -> Func {
        let mut f = Func::new("late_search".into(), 0);
        let [n, p, call, key, i, x, r, m, out, ret] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([n, p, call, key]);
        f.push_ret(Cls::I);
        let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, n, 0));
        block(&mut f, vec![Inst::Iconst(i, 0), Inst::Mov(out, key)], Term::BranchCmp(cmp, 4, 1));
        let cmp = f.ops.new_cmp(Cmp::R(Cond::Eq, false, x, key));
        block(&mut f, vec![Inst::LoadX(Mem::Int(8, false), x, p, i, 3, 0)], Term::BranchCmp(cmp, 3, 2));
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(1));
        let call = f.ops.call(Callee::Indirect(call), [i, key], [r]);
        block(&mut f, vec![
            call,
            Inst::IBin(IOp::Mul, U64, m, n, key),
            Inst::IBin(IOp::Add, U64, out, r, m),
        ], Term::Jump(4));
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, ret, out, 1)], Term::Ret1(ret));
        f
    }

    /// The frame is made on the way into the call; the path without one touches neither sp nor
    /// the callee-saved registers. A function whose calls all are sibling calls has no frame.
    #[test]
    fn late_frame_leaves_the_early_exit_bare() {
        const RECORD: u32 = 0xA9BF_7BFD; // stp x29, x30, [sp, #-16]!
        const RET: u32 = 0xD65F_03C0;
        let f = late_search();
        let (body, framed) = (emit(&f, &[]), emit(&f, &["-lateframe"]));
        let (w, fw) = (words(&body), words(&framed));
        assert_eq!(fw[0], RECORD);
        assert_eq!(body.frame_size, framed.frame_size);
        let record = w.iter().position(|x| *x == RECORD).unwrap();
        assert!(record > 0 && w.iter().filter(|x| **x == RECORD).count() == 1, "one late frame record");
        // a ret per way out: only the framed one pops the record
        assert_eq!(w.iter().filter(|x| **x == RET).count(), 2);
        assert_eq!(w.iter().filter(|x| **x == 0xA8C1_7BFD).count(), 1);
        #[cfg(target_arch = "aarch64")]
        for body in [&body, &framed] {
            extern "C" fn mix(i: u64, key: u64) -> u64 { i * 1000 + key }
            type Search = extern "C" fn(u64, *const u64, extern "C" fn(u64, u64) -> u64, u64) -> u64;
            let code = crate::exec::Code::new(&body.code).unwrap();
            // SAFETY: the code has this signature (integer registers only) and stays mapped.
            let run: Search = unsafe { std::mem::transmute(code.ptr()) };
            let p = [5u64, 6, 7];
            for (n, key) in [(0u64, 6u64), (3, 5), (3, 6), (3, 7)] {
                let want = if n == 0 { key + 1 } else { mix(key - 5, key) + n * key + 1 };
                assert_eq!(run(n, p.as_ptr(), mix, key), want, "{n} {key}");
            }
        }

        let mut f = Func::new("late_sibling".into(), 0);
        let [n, p] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([n, p]);
        let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, n, 0));
        block(&mut f, vec![], Term::BranchCmp(cmp, 1, 2));
        block(&mut f, vec![], Term::Ret0);
        let call = f.ops.call(Callee::Fn(7), [p, n], []);
        block(&mut f, vec![call], Term::Ret0);
        assert!(!words(&emit(&f, &[])).contains(&RECORD));
        assert!(words(&emit(&f, &["-lateframe"])).contains(&RECORD));
        // (the staging of a C sibling call is planned as a frame, and its trailer has none)
        let sig = CSig { conv: CConv::Aapcs64, args: vec![CArg::Scalar(Mem::Int(8, false)); 2], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false };
        let sig = f.ops.new_csig(sig);
        let call = f.ops.call(Callee::CFn(7, sig), [p, n], []);
        f.blocks.at_mut(2).set(0, call);
        let (body, framed) = (emit(&f, &[]), emit(&f, &["-lateframe"]));
        assert!(!words(&body).contains(&RECORD) && framed.frame_size > 0);
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        assert_eq!((body.frame_size, info.sp_off, info.saved.len()), (0, 0, 0));

        // a leaf that is a loop: a thread stopped in it must be found through its frame
        let mut f = Func::new("late_spin".into(), 0);
        let [p, x] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(p.into());
        block(&mut f, vec![], Term::Jump(1));
        let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, x, 0));
        block(&mut f, vec![Inst::Load(Mem::Int(8, false), x, p, 0)], Term::BranchCmp(cmp, 1, 2));
        block(&mut f, vec![], Term::Ret0);
        assert_eq!(words(&emit(&f, &[])).iter().filter(|x| **x == RECORD).count(), 1);
    }

    /// A frame of saved registers only: the pair that moves sp is stored first, as nothing may be
    /// written below sp, and loaded last. A cold return takes the way out of the one before it.
    #[test]
    fn a_frame_of_saved_pairs_is_pushed_and_popped() {
        const RET: u32 = 0xD65F_03C0;
        let exits = |live: usize| {
            let mut f = Func::new("exits".into(), 0);
            let [n, m, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([n, m]);
            f.push_ret(Cls::I);
            let keep: Vec<VReg> = (0..live).map(|_| f.vreg(Cls::I)).collect();
            let mut code: Vec<Inst> = keep.iter().enumerate().map(|(k, v)| Inst::IBinI(IOp::Mul, U64, *v, m, k as i64 + 2)).collect();
            code.push(f.ops.call(Callee::Fn(7), [n], [r]));
            let cmp = f.ops.new_cmp(Cmp::K(Cond::Lt, false, r, 9));
            block(&mut f, code, Term::BranchCmp(cmp, 1, 2));
            for op in [IOp::Add, IOp::Xor] {
                let s = f.vreg(Cls::I);
                let mut code = vec![Inst::Mov(s, r)];
                code.extend(keep.iter().map(|v| Inst::IBin(op, U64, s, s, *v)));
                block(&mut f, code, Term::Ret1(s));
            }
            f
        };
        let f = exits(4);
        let w = words(&emit(&f, &[]));
        // stp x29, x30, [sp, #-16]!; mov x29, sp; stp x20, x19, [sp, #-32]!; stp .., [x29, #-16]
        assert_eq!((w[0], w[1], w[2] & 0xFFFF_83E0), (0xA9BF_7BFD, 0x9100_03FD, 0xA9BE_03E0), "{w:x?}");
        assert_eq!(w[3] & 0xFFFF_83E0, 0xA93F_03A0, "{w:x?}");
        assert!(!w.contains(&0x9100_03BF), "no mov sp, x29");
        let ret = w.iter().position(|x| *x == RET).unwrap();
        assert_eq!((w[ret - 1], w[ret - 2] & 0xFFFF_83E0), (0xA8C1_7BFD, 0xA8C2_03E0), "{w:x?}");
        let rets = |opt: &str, cold: f32| {
            let mut options = relax_session::Options::default();
            options.opt.push(opt.into());
            let c = compile_freq(&options, &exits(5), &Env::standalone(true), Some(&[1.0, 0.9, cold])).unwrap();
            words(&c).iter().filter(|x| **x == RET).count()
        };
        assert_eq!((rets("", 0.1), rets("", 0.5), rets("-oneexit", 0.1)), (1, 2, 2));
    }

    /// No trap after a call that never returns, but behind one that ends the body.
    #[test]
    fn a_call_that_never_returns_has_no_trap_behind_it() {
        let udfs = |opt: &[&str]| {
            let mut f = Func::new("fails".into(), 0);
            let n = f.vreg(Cls::I);
            f.params.push(n.into());
            let call = f.ops.call(Callee::Fn(6), [], []);
            let cmp = f.ops.new_cmp(Cmp::K(Cond::Lt, false, n, 9));
            block(&mut f, vec![call], Term::BranchCmp(cmp, 1, 2));
            let call1 = f.ops.call(Callee::Fn(7), [n], []);
            block(&mut f, vec![call1], Term::Unreachable);
            let call2 = f.ops.call(Callee::Fn(8), [n], []);
            block(&mut f, vec![call2], Term::Unreachable);
            words(&emit(&f, opt)).iter().filter(|x| **x == 0).count()
        };
        assert_eq!((udfs(&[]), udfs(&["-trapfree"])), (1, 2));
    }

    /// The address of a field of a slot is one add from sp; 16 bytes go in one pair.
    #[test]
    fn a_slot_field_address_is_one_add_and_a_small_copy_one_pair() {
        let mut f = Func::new("fields".into(), 0);
        let [n, a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(n.into());
        let s = f.slot(64, 8);
        let call3 = f.ops.call(Callee::Fn(7), [a], []);
        let call4 = f.ops.call(Callee::Fn(7), [b], []);
        block(&mut f, vec![
            Inst::SlotAddr(a, s), Inst::Copy(a, n, 16), call3,
            Inst::IBinI(IOp::Add, U64, b, a, 24), call4,
        ], Term::Ret0);
        let w = words(&emit(&f, &[]));
        // add x0, sp, #24; ldp x16, x17, [x0]
        assert!(w.contains(&0x9100_63E0) && w.contains(&0xA940_4410), "{w:x?}");
    }

    #[test]
    fn pre_ra_folds_share_one_copy_and_preserve_code() {
        use std::borrow::Cow;
        let mut f = Func::new("folds".into(), 0);
        let [p, flag] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [x, z, neg, sum] = std::array::from_fn(|_| f.vreg(Cls::F32));
        let [a, splat, product, k, dup, shift, out] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([p, x]);
        f.push_ret(Cls::I);
        block(&mut f, vec![
            Inst::Fconst(z, 0, false), Inst::FUnary(FUn::Neg, false, neg, x),
            Inst::FMulAdd(false, false, false, sum, neg, x, x),
            Inst::FCmp(Cond::Gt, false, flag, sum, z),
            Inst::VLoad(a, p, 0), Inst::VSplat(splat, x),
            Inst::VX(VX::FMul(VW::S, NanBits::Host), product, a, splat),
            Inst::VConst(k, 4), Inst::VConst(dup, 4),
            Inst::VX(VX::Add(VW::S), shift, a, dup),
            Inst::VX(VX::ShrUV(VW::S), out, product, shift), Inst::VStore(p, 0, out),
        ], Term::Ret1(flag));
        f.blocks.at_mut(0).set_all_pos(1..=12);
        let mut cur = Cow::Borrowed(&f);
        let mut idle = Cow::Borrowed(&f);
        let empty = Func::new("empty".into(), 0);
        let mut unchanged = Cow::Borrowed(&empty);
        for pass in [fold_fma_negs_cow, split_zero_compares_cow, fold_lane_splats_cow, share_vconsts_cow, fold_shift_amounts_cow] {
            pass(&mut unchanged);
            assert!(matches!(unchanged, Cow::Borrowed(_)));
            let before = cur.blocks.headers().as_ptr();
            let owned = matches!(cur, Cow::Owned(_));
            let mut reference = Cow::Borrowed(&*idle);
            pass(&mut reference);
            let Cow::Owned(g) = reference else { panic!("expected a rewrite") };
            idle = Cow::Owned(g);
            pass(&mut cur);
            assert_eq!(cur.blocks.headers().as_ptr() == before, owned);
        }
        assert_eq!(cur.blocks.pos(0), [1, 3, 4, 4, 5, 7, 8, 8, 10, 11, 12]);
        assert_eq!(cur.dump(), idle.dump());
        let (shared, separate) = (emit(&f, &[]), emit(&f, &["-a64cow"]));
        assert_eq!(shared.code, separate.code);
        assert_eq!(shared.pc_map, separate.pc_map);
    }

    #[test]
    fn arm64_high_field_compare_requires_single_use() {
        for (ty, sh, k, shared, rev, fold) in [
            (U64, 48, 65529, false, false, true), (U64, 51, 4097, false, false, true),
            (U64, 1, i64::MAX, false, false, true), (U64, 51, 4096, false, false, false),
            (U64, 48, 65536, false, false, false), (U64, 48, 65534, true, false, false),
            (I64, 48, 65534, false, false, false), (U32, 16, 65534, false, false, false),
            (U64, 32, 0xffff_fff9, false, true, false),
        ] {
            for cond in [Cond::Eq, Cond::Ne] {
                let mut f = Func::new("high_field".into(), 0);
                let [a, x, t, yes, no] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.params.push(a.into());
                f.push_ret(Cls::I);
                let mut ops = Vec::new();
                if rev { ops.push(Inst::IBit(BitOp::Rev, x, a)); }
                ops.push(Inst::IBinI(IOp::Shr, ty, t, if rev { x } else { a }, sh));
                let cmp = f.ops.new_cmp(Cmp::K(cond, false, t, k));
                block(&mut f, ops, Term::BranchCmp(cmp, 1, 2));
                block(&mut f, vec![Inst::Iconst(yes, 1)], Term::Ret1(if shared { t } else { yes }));
                block(&mut f, vec![Inst::Iconst(no, 0)], Term::Ret1(no));
                let body = emit(&f, &[]);
                assert_eq!(count_enc(&body, 0xffc0_001f, 0xb100_001f), usize::from(fold), "{ty:?} {sh} {k} {shared} {rev}");
                if fold {
                    assert_eq!(count_enc(&body, 0xffff_fc00, 0x9340_fc00 | (sh as u32) << 16), 1);
                    let mut options = relax_session::Options::default();
                    options.opt.push("+checkra".into());
                    options.a64.push("-fuse".into());
                    let reference = compile(&options, &f, &Env::standalone(true)).unwrap();
                    assert_eq!(count_enc(&reference, 0xffc0_001f, 0xb100_001f), 0);
                }
                #[cfg(target_arch = "aarch64")]
                {
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: this leaf takes and returns one word while its code is mapped.
                    let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    let k = k as u64;
                    for h in [0, k - 1, k, k + 1, u64::MAX] {
                        let x = (h << sh) | ((1u64 << sh) - 1);
                        let x = if ty == U32 { x as u32 as u64 } else { x };
                        let value = if ty.signed { ((x as i64) >> sh) as u64 } else { x >> sh };
                        let take = (value == k) == (cond == Cond::Eq);
                        assert_eq!(run(if rev { x.reverse_bits() } else { x }), if !take { 0 } else if shared { value } else { 1 });
                    }
                }
            }
        }
    }

    #[test]
    fn linux_cache_thread_locals_leave_offsets_to_the_receiver() {
        for fixed in [false, true] {
            let mut f = Func::new("thread_local".into(), 0);
            let d = f.vreg(Cls::I);
            let sym = Sym::new(73);
            f.push_ret(Cls::I);
            let read = if fixed { Inst::TlsStatic(d, sym) } else { Inst::TlsAddr(d, sym) };
            block(&mut f, vec![read], Term::Ret1(d));
            let c = compile_linux_cache(&Default::default(), &f, &[], None).unwrap();
            let code = words(&c);
            assert!(code.contains(&(MRS_TPIDR_EL0 | IP0 as u32)));
            assert_eq!(code.contains(&0xF871_CA10), !fixed);
            assert_eq!(c.relocs.iter().any(|r| r.target == Reloc::TlsKey && r.kind == RelocKind::Pool64), !fixed);
            assert_eq!(c.relocs.iter().any(|r| r.target == Reloc::TlsSlow && r.kind == RelocKind::A64Branch26), !fixed);
            let off = c.relocs.iter().find(|r| r.target == Reloc::Sym(sym)).unwrap();
            assert_eq!(off.kind, RelocKind::Pool64);
            let at = off.at as usize;
            assert_eq!(&c.code[at..at + 8], &[0; 8]);
        }
    }

    #[test]
    fn linux_cache_domain_relocates_tls_independent_of_host() {
        let options = relax_session::Options::default();
        let classes = [SymClass::Domain as u8; 2];
        let f = crate::rir::domain_leaf(1);
        assert!(compile_linux_cache(&options, &f, &classes[..1], None).is_err());
        let body = compile_linux_cache(&options, &f, &classes, None).unwrap();
        let code = words(&body);
        assert!(code.contains(&(MRS_TPIDR_EL0 | IP0 as u32)));
        assert!(code.contains(&0xF871_CA10), "ldr x16, [x16, w17, sxtw]");
        assert!(!code.contains(&AND_SLOT_BASE));
        let key = body.relocs.iter().find(|r| r.target == Reloc::TlsKey).unwrap();
        assert_eq!(key.kind, RelocKind::Pool64);
        let at = key.at as usize;
        assert_eq!(&body.code[at..at + 8], &[0; 8]);
        let slow = body.relocs.iter().find(|r| r.target == Reloc::TlsSlow).unwrap();
        assert_eq!(slow.kind, RelocKind::A64Branch26);
        assert_eq!(code[slow.at as usize / 4], 0x9400_0000);
        for offset in [0x9020u64, (-64i64) as u64] {
            let mut linked = body.code.clone();
            crate::rir::link(&mut linked, 0, &body.relocs, &|r| match r {
                Reloc::TlsKey => offset,
                Reloc::TlsSlow => 0x10000,
                Reloc::Sym(s) => 32u64.wrapping_add(s.off as u64),
                _ => panic!("unexpected domain relocation {r:?}"),
            }).unwrap();
            assert_eq!(&linked[at..at + 8], &offset.to_le_bytes());
        }
        if TLS_BYTE_OFFSET {
            let env = Env { near: true, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
            let native = compile(&options, &f, &env).unwrap();
            assert_eq!(body.code, native.code);
            assert_eq!(body.relocs, native.relocs);
        }
    }

    // Expose each asm result in operand order through the function's first parameter.
    fn emit_asm_outputs(f: &mut Func, mut insts: Vec<Inst>, asm: AsmBlock, args: Vec<VReg>) -> Compiled {
        let results: Vec<_> = asm.outs.iter().map(|_| f.vreg(Cls::I)).collect();
        let asm = f.ops.new_asm(asm);
        insts.push(f.ops.call(Callee::Asm(asm), args, results.clone()));
        for (k, v) in results.into_iter().enumerate() {
            insts.push(Inst::Store(Mem::Int(8, false), f.params[0].vreg, k as i32 * 8, v));
        }
        block(f, insts, Term::Ret0);
        emit(f, &[])
    }

    #[test]
    fn arm64_asm_block_four_int_outputs_and_checkra() {
        let mut f = Func::new("asm_four".into(), 0);
        let dst = f.vreg(Cls::I);
        f.params.push(dst.into());
        let mut a = Asm { w: vec![], flags: None };
        let expected = [1u64 << 63, 0x1234_5678_9abc_def0, u64::MAX, 42];
        for (reg, value) in expected.into_iter().enumerate() {
            a.mov_imm(reg as u8, value as i64);
        }
        let mut asm = AsmBlock::opaque(vec![]);
        asm.outs = (0..4).map(crate::asm::PReg::int).collect();
        asm.writes = 0xf;
        asm.regs = asm.writes;
        asm.code = words_to_bytes(&a.w);
        let body = emit_asm_outputs(&mut f, vec![], asm, vec![]);
        assert!(words(&body).windows(a.w.len()).any(|w| w == a.w), "four inline asm results compile with +checkra");
        #[cfg(target_arch = "aarch64")]
        {
            let code = crate::exec::Code::new(&body.code).unwrap();
            let run: extern "C" fn(&mut [u64; 4]) = unsafe { std::mem::transmute(code.ptr()) };
            let mut out = [0; 4];
            run(&mut out);
            assert_eq!(out, expected);
        }

        let mut f = Func::new("fn_three".into(), 0);
        let results: Vec<VReg> = (0..3).map(|_| f.vreg(Cls::I)).collect();
        let call = f.ops.call(Callee::Fn(0), [], results);
        block(&mut f, vec![call], Term::Ret0);
        let options = relax_session::Options { opt: vec!["+checkra".into()], ..Default::default() };
        let err = compile(&options, &f, &Env::standalone(true)).err().expect("ordinary calls still use the two-register return ABI");
        assert_eq!(err, "fn_three: call with more than 2 integer or 2 float results");
    }

    #[test]
    fn arm64_asm_block_ip1_output_and_far_spill_preserve_all_outputs() {
        use crate::asm::PReg;
        for first in [S0, 0] {
            let mut f = Func::new("asm_far_spill".into(), 0);
            let [dst, ip1_in, s1_in, slot_addr] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([dst, ip1_in, s1_in]);
            let slot = f.slot(40_960, 16);
            // IP1 and S1 pass their inputs through. Naming IP1 first among the inputs
            // and last among the results would lose it on either side in operand order.
            let mut asm = AsmBlock::opaque([IP1, S1, 9].map(PReg::int).to_vec());
            asm.outs = [first, S1, IP0, IP1].map(PReg::int).to_vec();
            // Discarded clobbers occupy every allocatable GPR, forcing stack homes
            // for the two inputs and all four results above the addressed slot.
            asm.writes = (0..=17).chain(19..=28).fold(0u64, |mask, r| mask | (1 << r));
            asm.regs = asm.writes;
            let mut a = Asm { w: vec![], flags: None };
            a.mov_imm(first, 0x1234);
            a.mov_imm(IP0, 0x5678);
            asm.code = words_to_bytes(&a.w);
            let body = emit_asm_outputs(&mut f, vec![Inst::SlotAddr(slot_addr, slot)], asm, vec![ip1_in, s1_in, slot_addr]);
            assert!(body.frame_size >= 40_960);
            let w = words(&body);
            let start = w.windows(a.w.len()).position(|ws| ws == a.w).unwrap();
            assert_eq!(w[start - 1], 0xf871_6bf1, "last input is ldr x17, [sp, x17]");
            let drain = &w[start + a.w.len()..];
            let save_s0 = usize::from(first == S0);
            if first == S0 {
                assert_eq!(drain[0], 0xf81f_0fee, "preserve unread x14 on the aligned stack");
                assert!(drain.contains(&0xf841_07ee), "restore x14 before draining it");
            }
            assert_eq!(drain[save_s0], 0xaa11_03ee, "stage x17 in x14 before any far store");
            assert!(drain.contains(&0xf831_6bee), "str x14, [sp, x17] spills the staged value");
            assert!(!drain.contains(&0xf831_6bf1), "str x17, [sp, x17] would store the offset");
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                let run: extern "C" fn(&mut [u64; 4], u64, u64) = unsafe { std::mem::transmute(code.ptr()) };
                let mut out = [0; 4];
                let (ip1, s1) = (0xfedc_ba98_7654_3210, 0x8877_6655_4433_2211);
                run(&mut out, ip1, s1);
                assert_eq!(out, [0x1234, s1, 0x5678, ip1], "all results survive with x{first} as the first output");
            }
        }
    }

    #[test]
    fn arm64_wide_shift_into_word_logic_preserves_high_bits() {
        for (op, src, sh, dst, mask, shared, fold) in [
            (IOp::Xor, U64, 32, U32, 0xfff9_0000, false, true),
            (IOp::Or, U64, 63, U32, 0x8000_1234, false, true),
            (IOp::And, U64, 32, U32, -1, false, true),
            (IOp::Xor, U64, 32, U32, 1i64 << 32, false, false),
            (IOp::Xor, U64, 31, U32, 7, false, false),
            (IOp::Xor, I64, 32, U32, 7, false, false),
            (IOp::Xor, U64, 33, I32, 7, false, false),
            (IOp::Xor, U64, 32, U32, 7, true, false),
        ] {
            for reverse in [false, true] {
                let mut f = Func::new("word_logic".into(), 0);
                let [a, t, m, d, z] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.params.push(a.into());
                f.push_ret(Cls::I);
                let (x, y) = if reverse { (t, m) } else { (m, t) };
                let mut ops = vec![Inst::Iconst(m, mask), Inst::IBinI(IOp::Shr, src, t, a, sh), Inst::IBin(op, dst, d, x, y)];
                if shared { ops.push(Inst::IBin(IOp::Xor, U64, d, d, t)); }
                ops.push(Inst::Conv(Conv::IntToInt(U64), z, d));
                block(&mut f, ops, Term::Ret1(z));
                for off in [false, true] {
                    let body = emit(&f, if off { &["-zeroabove"] } else { &[] });
                    let base = match op { IOp::And => 0x8a40_0000, IOp::Or => 0xaa40_0000, _ => 0xca40_0000 };
                    let want = fold && (!off || op == IOp::And);
                    assert_eq!(count_enc(&body, 0xffe0_fc00, base | (sh as u32) << 10), usize::from(want), "{op:?} {src:?} {sh} {dst:?} {mask}");
                    #[cfg(target_arch = "aarch64")]
                    {
                        let code = crate::exec::Code::new(&body.code).unwrap();
                        // SAFETY: this leaf takes and returns one word while its code is mapped.
                        let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                        for a in [0u64, 0x8000_0000_1234_5678, u64::MAX] {
                            let t = if src.signed { ((a as i64) >> sh) as u64 } else { a >> sh };
                            let (x, y) = (t as u32, mask as u32);
                            let d = u64::from(match op { IOp::And => x & y, IOp::Or => x | y, _ => x ^ y });
                            assert_eq!(run(a), if shared { d ^ t } else { d });
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fast_emit_c_abi_follows_the_check_target() {
        use relax_session::options::CheckTarget;
        use crate::cabi::Target;
        let host = if cfg!(target_vendor = "apple") { Target::Darwin64 } else { Target::Aapcs64 };
        for (t, want) in [
            (CheckTarget::LinuxArm64, Target::Aapcs64),
            (CheckTarget::AndroidArm64, Target::Aapcs64),
            (CheckTarget::MacosArm64, Target::Darwin64),
            (CheckTarget::IosArm64, Target::Darwin64),
            (CheckTarget::Host, host),
        ] {
            let options = relax_session::Options { check_target: t, ..Default::default() };
            assert_eq!(fast_emit::fast_cfg(&options).c_abi, want, "{t:?}");
        }
    }

    /// The words of `body` with `w & mask == want`.
    fn count_enc(body: &Compiled, mask: u32, want: u32) -> usize {
        words(body).iter().filter(|w| *w & mask == want).count()
    }

    /// The instructions dis_arm64 (an aarch64 host's) reads with mnemonic `mnem` and operands `ops` accepts.
    #[cfg(target_arch = "aarch64")]
    fn count_ops(body: &Compiled, mnem: &str, ops: impl Fn(&str) -> bool) -> usize {
        crate::asm::dis_arm64::decode(&body.code[..body.text_len as usize], 0).into_iter().filter(|i| i.mnem == mnem && ops(&i.ops)).count()
    }

    /// A dot product (VX3 SDot / UDot) is one sdot / udot where the target has FEAT_DotProd
    /// (`arm_dotprod`), else legal.rs's widening multiplies, or lane code with RELAX_OPT=-vxnative;
    /// each form computes what rir_eval does: per 32-bit lane, the accumulator plus four byte
    /// products.
    #[test]
    fn sdot_udot_follow_arm_dotprod_and_match_rir_eval() {
        use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
        let acc: Vec<u8> = [7i32, -9, i32::MAX, i32::MIN].iter().flat_map(|v| v.to_le_bytes()).collect();
        let bytes: Vec<u8> = (0..32u8).map(|k| k.wrapping_mul(37) ^ 0x5a).collect();
        let data = [&acc[..], &bytes[..]].concat();
        for op in [VX::SDot, VX::UDot] {
            let mut f = Func::new("dot".into(), 0);
            let [p, out] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [c, a, b, d] = std::array::from_fn(|_| f.vreg(Cls::V128));
            f.set_params([p, out]);
            block(&mut f, vec![Inst::VLoad(c, p, 0), Inst::VLoad(a, p, 16), Inst::VLoad(b, p, 32), Inst::VX3(op, d, c, a, b), Inst::VStore(out, 0, d)], Term::Ret0);
            f.verify().unwrap();
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }], bufs: vec![data.clone(), vec![0; 16]], ro: vec![] };
            let EvalOutcome::Return(_, mem) = eval(&f, &input) else { panic!("{op:?}: rir_eval did not return") };
            let lane = |k: usize| if op == VX::SDot { bytes[k] as i8 as i32 } else { bytes[k] as i32 };
            let want: Vec<u8> = (0..4)
                .flat_map(|i| (0..4).fold(i32::from_le_bytes(acc[4 * i..4 * i + 4].try_into().unwrap()), |s, j| s.wrapping_add(lane(4 * i + j).wrapping_mul(lane(16 + 4 * i + j)))).to_le_bytes())
                .collect();
            assert_eq!(mem.bufs[1], want, "rir_eval {op:?}");
            #[cfg(target_arch = "aarch64")]
            let mnem = if op == VX::SDot { "sdot" } else { "udot" };
            for (dot, flags) in [(Some(true), &[][..]), (Some(false), &[][..]), (Some(true), &["-vxnative"][..])] {
                let mut options = relax_session::Options::default();
                options.opt.push("+checkra".into());
                options.opt.extend(flags.iter().map(|s| s.to_string()));
                options.cpu.arm_dotprod = dot;
                assert_eq!(target_dotprod(&options), dot == Some(true));
                let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                let native = dot == Some(true) && flags.is_empty();
                // sdot / udot vd.4s, vn.16b, vm.16b
                let (this, other) = if op == VX::SDot { (0x4E80_9400, 0x6E80_9400) } else { (0x6E80_9400, 0x4E80_9400) };
                assert_eq!((count_enc(&body, 0xFFE0_FC00, this), count_enc(&body, 0xFFE0_FC00, other)), (native as usize, 0), "{op:?} {dot:?} {flags:?}");
                #[cfg(target_arch = "aarch64")]
                assert_eq!(count_ops(&body, mnem, |o| o.contains(".4s") && o.ends_with(".16b")), native as usize, "{op:?} {dot:?} {flags:?}");
                #[cfg(target_arch = "aarch64")]
                if !native || crate::arm64::dotprod() {
                    let run_code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: the body reads 48 bytes at its first argument and writes 16 at its second.
                    let run: extern "C" fn(*const u8, *mut u8) = unsafe { std::mem::transmute(run_code.ptr()) };
                    let mut got = [0u8; 16];
                    run(data.as_ptr(), got.as_mut_ptr());
                    assert_eq!(got[..], want[..], "{op:?} {dot:?} {flags:?}");
                }
            }
        }
        // a target named by its other features (an AOT or cross-target image) has none unless set
        let mut options = relax_session::Options::default();
        options.cpu.arm_lse = Some(true);
        assert!(!target_dotprod(&options));
        options.cpu.arm_dotprod = Some(true);
        assert!(target_dotprod(&options));
        options.target = "aarch64-unknown-none".into();
        assert!(!target_dotprod(&options));
    }

    /// 16-byte loads (stores) 16 bytes apart off one base with other instructions between them
    /// come together as ldp / stp q (schedule_pairs_cow; RELAX_OPT=-a64vpair leaves them
    /// apart), computing the same.
    #[test]
    fn ldp_stp_q_pair_vector_accesses_a_few_instructions_apart() {
        let mut f = Func::new("vpair".into(), 0);
        let [x, y, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [a0, b0, a1, b1, s0, s1] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([x, y, out]);
        block(&mut f, vec![
            Inst::VLoad(a0, x, 0), Inst::VLoad(b0, y, 0), Inst::VLoad(a1, x, 16), Inst::VLoad(b1, y, 16),
            Inst::VX(VX::Add(VW::S), s0, a0, b0), Inst::VStore(out, 0, s0),
            Inst::VX(VX::Sub(VW::S), s1, a1, b1), Inst::VStore(out, 16, s1),
        ], Term::Ret0);
        for (flags, pairs) in [(&[][..], true), (&["-a64vpair"][..], false)] {
            let body = emit(&f, flags);
            let want = if pairs { (2, 1) } else { (0, 0) };
            // ldp / stp q (signed offset)
            assert_eq!((count_enc(&body, 0xFFC0_0000, 0xAD40_0000), count_enc(&body, 0xFFC0_0000, 0xAD00_0000)), want, "{flags:?}");
            #[cfg(target_arch = "aarch64")]
            {
                let q = |o: &str| o.starts_with('q') && !o.ends_with('!');
                assert_eq!((count_ops(&body, "ldp", q), count_ops(&body, "stp", q)), want, "{flags:?}");
                let run_code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: the body reads 32 bytes at each of its first two arguments and writes 32 at the third.
                let run: extern "C" fn(*const u32, *const u32, *mut u32) = unsafe { std::mem::transmute(run_code.ptr()) };
                let (xs, ys) = ([1u32, 2, 3, 4, 50, 60, 70, 80], [10u32, 20, 30, 40, 5, 6, 7, 0x8000_0000]);
                let mut got = [0u32; 8];
                run(xs.as_ptr(), ys.as_ptr(), got.as_mut_ptr());
                let want: Vec<u32> = (0..8).map(|k| if k < 4 { xs[k].wrapping_add(ys[k]) } else { xs[k].wrapping_sub(ys[k]) }).collect();
                assert_eq!(got[..], want[..], "{flags:?}");
            }
        }
    }

    #[test]
    fn large_copy_pairs_preserve_bases_and_exact_tails() {
        for (size, mode) in [
            (256, ""), (257, ""), (271, ""), (272, ""), (287, ""), (288, ""), (352, ""), (488, ""),
            (287, "-qcopy"), (488, "none"), (352, "scalar"), (488, "kernel"),
        ] {
            let mut f = Func::new("copy".into(), 0);
            let [src, dst, x, y, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([src, dst]);
            f.push_ret(Cls::I);
            let byte = Mem::Int(1, false);
            block(&mut f, vec![
                Inst::Copy(dst, src, size),
                Inst::Load(byte, x, src, 0), Inst::Load(byte, y, dst, 0),
                Inst::IBin(IOp::Add, U64, sum, x, y),
            ], Term::Ret1(sum));
            f.verify().unwrap();
            let mut options = relax_session::Options::default();
            options.opt.push("+checkra".into());
            options.target = "aarch64-unknown-linux-gnu".into();
            match mode {
                "kernel" => options.target = "aarch64-unknown-none".into(),
                "scalar" => options.no_simd = true,
                "" => {}
                flag => options.a64.push(flag.into()),
            }
            let body = compile(&options, &f, &Env::standalone(true)).unwrap();
            let q = mode.is_empty();
            assert_eq!(body.used_features & IrFeature::SimdV256.bit() != 0, q, "{size} {mode}");
            if size > 256 {
                // movz x16, trips; ldp/stp post-index; subs x16, x16, #1; b.ne back three words
                let (ld, st, step) = if q { (0xACC1_7E3E, 0xAC81_7D1E, 32) } else { (0xA8C1_3E2E, 0xA881_3D0E, 16) };
                let expected = [0xD280_0010 | (size / step) << 5, ld, st, 0xF100_0610, 0x54FF_FFA1];
                assert!(words(&body).windows(5).any(|w| w == expected), "{size} {mode}");
            } else {
                assert_eq!(count_enc(&body, 0xFFFF_8000, 0xACC1_0000), 0);
            }
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: this leaf copies size bytes between disjoint arrays and sums their first bytes.
                let run: extern "C" fn(*const u8, *mut u8) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let input: [u8; 1024] = std::array::from_fn(|i| (i ^ (i >> 8)) as u8);
                let mut got = [0xa5; 1024];
                let mut want = got;
                want[3..3 + size as usize].copy_from_slice(&input[1..1 + size as usize]);
                assert_eq!(run(input[1..].as_ptr(), got[3..].as_mut_ptr()), 2, "{size} {mode}");
                assert_eq!(got[..], want[..], "{size} {mode}");
            }
        }
    }

    #[test]
    fn large_copy_onto_the_same_frame_storage_emits_no_loop() {
        let mut f = Func::new("self_copy".into(), 0);
        let slot = f.slot(488, 8);
        let [a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
        block(&mut f, vec![Inst::SlotAddr(a, slot), Inst::SlotAddr(b, slot), Inst::Copy(b, a, 488)], Term::Ret0);
        let body = emit(&f, &[]);
        assert_eq!(body.used_features & IrFeature::SimdV256.bit(), 0);
        assert_eq!(count_enc(&body, u32::MAX, 0xF100_0610), 0);
    }

    /// A copy loop's cursors: the ldp / stp q at offset 0 and the cursor's add of 32 after them
    /// are one post-indexed access each (`ldp q0, q1, [x0], #32`), no add left (RELAX_OPT=-a64post:
    /// the adds stay).
    #[test]
    fn ldp_stp_q_post_index_the_cursor_steps_of_a_copy_loop() {
        let mut f = Func::new("vcopy".into(), 0);
        let [src, dst, end, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [a, b] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([src, dst, end]);
        block(&mut f, vec![], Term::Jump(1));
        block(&mut f, vec![
            Inst::VLoad(a, src, 0), Inst::VLoad(b, src, 16), Inst::VStore(dst, 0, a), Inst::VStore(dst, 16, b),
            Inst::IBinI(IOp::Add, U64, src, src, 32), Inst::IBinI(IOp::Add, U64, dst, dst, 32),
            Inst::ICmp(Cond::Lt, false, c, src, end),
        ], Term::Branch(c, 1, 2));
        block(&mut f, vec![], Term::Ret0);
        // add xN, xN, #32
        let adds = |body: &Compiled| words(body).iter().filter(|w| *w & 0xFFFF_FC00 == 0x9100_8000 && (*w >> 5) & 31 == *w & 31).count();
        for (flags, folded) in [(&[][..], true), (&["-a64post"][..], false)] {
            let body = emit(&f, flags);
            let want = if folded { (1, 1) } else { (0, 0) };
            // ldp / stp q t1, t2, [xn], #32
            assert_eq!((count_enc(&body, 0xFFFF_8000, 0xACC1_0000), count_enc(&body, 0xFFFF_8000, 0xAC81_0000)), want, "{flags:?}");
            assert_eq!(adds(&body), if folded { 0 } else { 2 }, "{flags:?}");
            #[cfg(target_arch = "aarch64")]
            {
                let post = |o: &str| o.starts_with('q') && o.ends_with("], #32");
                assert_eq!((count_ops(&body, "ldp", post), count_ops(&body, "stp", post)), want, "{flags:?}");
                let run_code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: the body copies 32-byte blocks from its first argument to its second until the third.
                let run: extern "C" fn(*const u64, *mut u64, *const u64) = unsafe { std::mem::transmute(run_code.ptr()) };
                let from: Vec<u64> = (0..16u64).map(|k| k * 0x0101_0101_0101_0101 ^ 0xdead).collect();
                let mut to = vec![0u64; 20];
                run(from.as_ptr(), to.as_mut_ptr(), from.as_ptr().wrapping_add(16));
                assert_eq!(to[..16], from[..], "{flags:?}");
                assert_eq!(to[16..], [0; 4], "{flags:?}: past the end");
            }
        }
    }

    /// An f64 splat read only by multiplies (the vectoriser's `VX(Splat(D))` of an f64's bits)
    /// folds into the by-element forms fmla / fmls / fmul v.2d, v.2d, v.d[0]: no bits move to a
    /// general register, no dup.
    #[test]
    fn fmla_fmls_fmul_2d_by_element_read_an_f64_splat_in_place() {
        let mut f = Func::new("f64_splat".into(), 0);
        let [p, bits] = std::array::from_fn(|_| f.vreg(Cls::I));
        let x = f.vreg(Cls::F64);
        let [a, c, s, fma, fms, mul] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.set_params([p, x]);
        block(&mut f, vec![
            Inst::VLoad(a, p, 0), Inst::VLoad(c, p, 16),
            Inst::Conv(Conv::FToBits(true), bits, x), Inst::VX(VX::Splat(VW::D), s, bits, bits),
            Inst::VFma(false, false, false, true, fma, a, s, c), Inst::VFma(true, false, false, true, fms, a, s, c),
            Inst::VX(VX::FMul(VW::D, NanBits::Host), mul, a, s),
            Inst::VStore(p, 32, fma), Inst::VStore(p, 48, fms), Inst::VStore(p, 64, mul),
        ], Term::Ret0);
        let body = emit(&f, &[]);
        // fmla / fmls / fmul vd.2d, vn.2d, vm.d[0]
        for op in [0x4FC0_1000, 0x4FC0_5000, 0x4FC0_9000] {
            assert_eq!(count_enc(&body, 0xFFE0_FC00, op), 1, "{op:#x}");
        }
        // dup v.2d, x / v.d[0]; fmov x, d
        assert_eq!(count_enc(&body, 0xFFFF_FC00, 0x4E08_0C00) + count_enc(&body, 0xFFFF_FC00, 0x4E08_0400) + count_enc(&body, 0xFFFF_FC00, 0x9E66_0000), 0);
        #[cfg(target_arch = "aarch64")]
        {
            for m in ["fmla", "fmls", "fmul"] {
                assert_eq!(count_ops(&body, m, |o| o.contains(".2d") && o.ends_with(".d[0]")), 1, "{m}");
            }
            assert_eq!(count_ops(&body, "dup", |_| true) + count_ops(&body, "fmov", |o| o.starts_with('x')), 0);
            let run_code = crate::exec::Code::new(&body.code).unwrap();
            // SAFETY: the body reads 32 bytes at its first argument and writes 48 after them.
            let run: extern "C" fn(*mut f64, f64) = unsafe { std::mem::transmute(run_code.ptr()) };
            let (av, cv, xv) = ([1.5f64, -2.25], [0.5f64, 8.0], 3.0f64);
            let mut mem = [av[0], av[1], cv[0], cv[1], 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
            run(mem.as_mut_ptr(), xv);
            for k in 0..2 {
                assert_eq!(mem[4 + k], av[k].mul_add(xv, cv[k]));
                assert_eq!(mem[6 + k], (-av[k]).mul_add(xv, cv[k]));
                assert_eq!(mem[8 + k], av[k] * xv);
            }
        }
    }

    /// Why: a pool record's ABI flags are the extensions its code uses, within those of the CPU it
    /// is built for: LSE atomics and dot products only where the target has them, none in scalar
    /// code, and an extension beyond the target shows (`isa_excess`). A 256-bit vector (x64's)
    /// runs as its halves.
    #[test]
    fn arm64_isa_is_what_the_code_uses() {
        let isa = |lse: bool, dot: bool, body: &dyn Fn(&mut Func, VReg) -> Vec<Inst>| {
            let mut f = Func::new("isa".into(), 0);
            let p = f.vreg(Cls::I);
            f.set_params([p]);
            let insts = body(&mut f, p);
            block(&mut f, insts, Term::Ret0);
            f.verify().unwrap();
            let mut options = relax_session::Options::default();
            options.target = "aarch64-unknown-linux-gnu".into();
            options.cpu.arm_lse = Some(lse);
            options.cpu.arm_dotprod = Some(dot);
            let used = compile_isa_tls(&options, &f, &Env::standalone(true), None, TLS_BYTE_OFFSET, Dispatch::Legacy, false).unwrap().1;
            assert!(isa_excess(&options, &used).is_empty());
            (used.arm_lse == Some(true), used.arm_dotprod == Some(true))
        };
        let scalar = |f: &mut Func, p: VReg| {
            let x = f.vreg(Cls::I);
            vec![Inst::Load(Mem::Int(8, false), x, p, 0), Inst::Store(Mem::Int(8, false), p, 8, x)]
        };
        let atomic = |f: &mut Func, p: VReg| {
            let [k, old] = [f.vreg(Cls::I), f.vreg(Cls::I)];
            vec![Inst::Iconst(k, 3), Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::SeqCst, old, p, k), Inst::Store(Mem::Int(8, false), p, 8, old)]
        };
        let dot = |f: &mut Func, p: VReg| {
            let [acc, a, b, d] = std::array::from_fn(|_| f.vreg(Cls::V128));
            vec![Inst::VLoad(acc, p, 0), Inst::VLoad(a, p, 16), Inst::VLoad(b, p, 32), Inst::VX3(VX::SDot, d, acc, a, b), Inst::VStore(p, 48, d)]
        };
        let wide = |f: &mut Func, p: VReg| {
            let [x, y] = [f.vreg(Cls::V256), f.vreg(Cls::V256)];
            vec![Inst::VLoad(x, p, 0), Inst::VX(VX::Xor, y, x, x), Inst::VStore(p, 32, y)]
        };
        // (the x64 vectoriser's 512-bit vectors: their 128-bit quarters, no extension)
        let wider = |f: &mut Func, p: VReg| {
            let [x, y] = [f.vreg(Cls::V512), f.vreg(Cls::V512)];
            vec![Inst::VLoad(x, p, 0), Inst::VX(VX::Add(VW::S), y, x, x), Inst::VStore(p, 64, y)]
        };
        assert_eq!(isa(true, true, &scalar), (false, false));
        assert_eq!(isa(true, true, &wide), (false, false));
        assert_eq!(isa(true, true, &wider), (false, false));
        assert_eq!(isa(true, false, &atomic), (true, false));
        assert_eq!(isa(false, false, &atomic), (false, false));
        assert_eq!(isa(false, true, &dot), (false, true));
        assert_eq!(isa(false, false, &dot), (false, false));
        let mut options = relax_session::Options::default();
        options.cpu.arm_lse = Some(false);
        options.cpu.arm_dotprod = Some(false);
        let leak = relax_session::options::CpuFeatures { arm_lse: Some(true), arm_dotprod: Some(true), ..Default::default() };
        assert_eq!(isa_excess(&options, &leak), ["lse", "dotprod"]);
    }

    #[test]
    fn below_page_extreme_immediates_do_not_overflow() {
        for c in [Cond::Le, Cond::Gt, Cond::Lt, Cond::Ge] {
            for v in [i64::MAX, i64::MAX - 1, i64::MIN, i64::MIN + 1, 0x10_ffff] {
                let (c2, v2) = super::below_page(c, v);
                if v == 0x10_ffff && matches!(c, Cond::Le | Cond::Gt) {
                    assert_eq!(v2, 0x11_0000);
                    assert_ne!(c2, c);
                } else {
                    assert_eq!((c2, v2), (c, v));
                }
            }
        }
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    use super::cross_tests::{block, check_vreg_facts, emit, words};
    use crate::rir::domain_and_u32_tests as slice;

    /// EmitScratch and Gen::vreg_info: a function's code, relocations and source map are the same
    /// whatever the thread's kept buffers held before (on a fresh thread, first, and after a big
    /// function), at O3 and baseline; the buffers are kept between functions; and each packed
    /// per-vreg fact is its analysis' own answer.
    #[test]
    fn arm64_packed_vreg_info_and_emit_scratch_bit_identical() {
        let options = relax_session::Options::default();
        let env = Env::standalone(true);
        let (a, big) = crate::regalloc::scratch_test_funcs();
        let (mut a_base, mut big_base) = (a.clone(), big.clone());
        a_base.set_baseline(true);
        big_base.set_baseline(true);
        for (name, small, large) in [("O3", &a, &big), ("baseline", &a_base, &big_base)] {
            let fresh = std::thread::scope(|sc| sc.spawn(|| compile(&options, small, &env).unwrap()).join().unwrap());
            let first = compile(&options, small, &env).unwrap();
            let large_code = compile(&options, large, &env).unwrap();
            assert!(large_code.code.len() > 4 * first.code.len(), "{name}: the big function's buffers outgrow the small one's");
            let again = compile(&options, small, &env).unwrap();
            for (what, c) in [("first", &first), ("after the big function", &again)] {
                assert_eq!(c.code, fresh.code, "{name}: machine code {what} (a fresh thread's is the reference)");
                assert_eq!(c.relocs, fresh.relocs, "{name}: relocations {what}");
                assert_eq!(c.pc_map, fresh.pc_map, "{name}: source map {what}");
                assert_eq!((c.frame_size, c.text_len, c.part_calls.clone()), (fresh.frame_size, fresh.text_len, fresh.part_calls.clone()), "{name}: frame and text {what}");
            }
        }
        let kept = EMIT_SCRATCH.with(|c| c.look(|s| (s.w.capacity(), s.block_pos.capacity(), s.vreg_info.capacity())));
        assert!(kept.0 > 0 && kept.1 > 0 && kept.2 > 0, "the thread keeps its buffers between functions: {kept:?}");
        for f in [&a, &big] {
            check_vreg_facts(f);
        }
        // the small function holds what each analysis looks for
        let mut info = Vec::new();
        vreg_facts(&options, &a, &mut info, &mut GenScratch::take());
        for (bit, what) in [(VI_ZERO_VAL, "a zero value"), (VI_F32_LOAD, "an f32 load"), (((QUIET_S | QUIET_D) as u32) << VI_QUIET_SHIFT, "a value quiet at some width")] {
            assert!(info.iter().any(|w| w & bit != 0), "the small function has {what}");
        }
    }

    #[test]
    fn a64_tls_block_uses_uimm12x_reloc() {
        let classes = [SymClass::Domain as u8; 2];
        let env = Env { sym_class: classes.as_ptr() as u64, tls_key: 511, ..Env::standalone(true) };
        let mut body = compile(&Default::default(), &crate::rir::domain_leaf(1), &env).unwrap();
        let keys: Vec<_> = body.relocs.iter().filter(|r| r.target == Reloc::TlsKey).copied().collect();
        assert_eq!(keys.len(), 1);
        if TLS_TWO_LOAD {
            assert_eq!(keys[0].kind, RelocKind::Pool64);
            assert_eq!(env.reloc_value(Reloc::TlsKey), env.tls_key);
            return;
        }
        if TLS_BYTE_OFFSET {
            assert_eq!(keys[0].kind, RelocKind::Pool64);
            assert!(!body.relocs.iter().any(|r| r.kind == RelocKind::A64LdrUImm12X));
            // ldr x16, [x16, w17, sxtw]
            let code_words: Vec<u32> = body.code[..body.text_len as usize].chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
            assert!(code_words.contains(&0xF871_CA10), "expected ldr x16, [x16, w17, sxtw]");
            let at = keys[0].at as usize;
            for value in [0x9020u64, (-64i64) as u64] {
                let env2 = Env { tls_key: value, ..env };
                assert_eq!(env2.reloc_value(Reloc::TlsKey), value);
                crate::rir::link(&mut body.code, 0, &keys, &|_| value).unwrap();
                let word = u64::from_le_bytes(body.code[at..at + 8].try_into().unwrap());
                assert_eq!(word, value);
            }
            return;
        }
        assert_eq!(keys[0].kind, RelocKind::A64LdrUImm12X);
        let at = keys[0].at as usize;
        for (value, field) in [(env.reloc_value(Reloc::TlsKey), 511), (32760, 4095), (0, 0)] {
            crate::rir::link(&mut body.code, 0, &keys, &|_| value).unwrap();
            let word = u32::from_le_bytes(body.code[at..at + 4].try_into().unwrap());
            assert_eq!(word, LDRX | field << 10 | (IP0 as u32) << 5 | IP0 as u32);
        }
        for value in [4, 32768] {
            assert!(crate::rir::link(&mut body.code, 0, &keys, &|_| value).is_err());
        }
    }

    #[test]
    fn a64_tls_static_uses_tpidr_and_sxtw() {
        let mut f = Func::new("tls_static_addr".into(), 0);
        let r = f.vreg(Cls::I);
        f.push_ret(Cls::I);
        block(&mut f, vec![Inst::TlsStatic(r, Sym::new(0))], Term::Ret1(r));
        let values = [0x9040u64];
        let env = Env { syms: values.as_ptr() as u64, ..Env::standalone(true) };
        let body = compile(&Default::default(), &f, &env).unwrap();
        let code_words: Vec<u32> = body.code[..body.text_len as usize].chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        // mrs x16, tpidr_el0
        assert!(code_words.contains(&(MRS_TPIDR_EL0 | IP0 as u32)), "missing mrs x16, tpidr_el0");
        // add xd, x16, w17, sxtw
        assert!(code_words.iter().any(|&w| (w & !0x1f) == (0x8B20_C000 | (IP1 as u32) << 16 | (IP0 as u32) << 5)), "missing add xd, x16, w17, sxtw");
        assert!(body.relocs.iter().any(|r| r.kind == RelocKind::Pool64 && r.target == Reloc::Sym(Sym::new(0))));
        assert_eq!(thread_pointer_reader(), words_to_bytes(&[MRS_TPIDR_EL0, 0xD65F_03C0]));
        // tls2_reader uses ASR #32 (0x8B80_8000 | x16 << 5 | x16)
        let reader_words: Vec<u32> = tls2_reader().chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        assert!(reader_words.contains(&(0x8B80_8000 | (IP0 as u32) << 5 | IP0 as u32)), "tls2_reader must use asr #32");
        #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
        {
            let mut linked = body.code.clone();
            crate::rir::link(&mut linked, 0, &body.relocs, &|r| env.reloc_value(r)).unwrap();
            let code = crate::exec::Code::new(&linked).unwrap();
            let addr_fn: extern "C" fn() -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let tp_code = crate::exec::Code::new(&thread_pointer_reader()).unwrap();
            let tp_fn: extern "C" fn() -> u64 = unsafe { std::mem::transmute(tp_code.ptr()) };
            assert_eq!(addr_fn(), tp_fn().wrapping_add(0x9040));
        }
    }

    fn check_casts(cases: &[(IOp, Option<i64>, u32)]) {
        for &(op, imm, expected) in cases {
            let (f, _) = slice::cast_after_alu(op, imm);
            let body = emit(&f, &[]);
            assert!(!words(&body).iter().any(|w| w & !0x3ff == 0xD340_7C00), "redundant u32 extension: {op:?} {imm:?}, expected {expected:#x}");
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                assert_eq!(run(0xffff_ffff_0000_0001, 0xabcd_0000_0000_0002), u64::from(expected), "{op:?} {imm:?}");
            }
        }
    }

    #[test]
    fn zero_above_elides_u32_to_u64_cast_after_u32_alu() { check_casts(slice::XOR_CASES); }

    #[test]
    fn zero_above_u32_dirty_upper_bits_all_arm64_imm_forms() { check_casts(slice::IMM_CASES); }

    fn domain_loop() -> Compiled {
        let classes = [SymClass::Domain as u8, SymClass::Domain as u8, SymClass::Far as u8];
        let env = Env { sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
        let mut options = relax_session::Options::default();
        options.opt.push("+checkra".into());
        compile(&options, &slice::domain_call_loop(), &env).unwrap()
    }

    #[test]
    fn dom_reg_uses_callee_saved_across_calls() {
        let body = domain_loop();
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        let words = words(&body);
        let offsets: Vec<_> = body.relocs.iter().filter(|r| r.kind == RelocKind::A64MovzMovk).collect();
        assert_eq!(offsets.len(), 2);
        for r in offsets {
            let add = words[r.at as usize / 4 + 2];
            assert_eq!(add & !0x3ff, 0x8B00_0000 | (IP1 as u32) << 16);
            assert_eq!((add >> 5) & 31, 28, "each domain address reads x28 directly");
        }
        assert!(info.saved.contains(&28), "the domain register must survive a call");
    }

    #[test]
    fn dom_reg_retry_does_not_leak_callee_saved() {
        let mut f = Func::new("domain_tbz_retry".into(), 0);
        let [dst, src, bit, cond, a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([dst, src]);
        block(&mut f, vec![
            Inst::IBinI(IOp::And, U64, bit, dst, 1),
            Inst::ICmpI(Cond::Ne, false, cond, bit, 0),
        ], Term::Branch(cond, 2, 1));
        // Each inline copy takes at least 16 instructions, putting block 2 past TBZ's reach.
        block(&mut f, vec![Inst::Copy(dst, src, 256); 512], Term::Ret0);
        let call = f.ops.call(Callee::Host(Sym::new(2)), [a, b], []);
        block(&mut f, vec![
            Inst::Addr(a, Sym::new(0)),
            Inst::Addr(b, Sym::new(1)),
            call,
        ], Term::Ret0);

        let classes = [SymClass::Domain as u8, SymClass::Domain as u8, SymClass::Far as u8];
        let env = Env { sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
        let body = compile(&Default::default(), &f, &env).unwrap();
        assert!(words(&body).windows(2).any(|w| {
            let forward = (w[1] >> 5) & 0x7ffff;
            w[0] & !0x3e0 == 0xf240_001f && w[1] & 0xff00_0010 == 0x5400_0000 && (1 << 13..1 << 18).contains(&forward)
        }), "expected tst #1 and a conditional branch over the copies");
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        assert_eq!(&*info.saved, &[28], "only the final emission's domain register should be saved");
    }

    #[test]
    fn dom_reg_callee_saved_frame_slot_and_unwind() {
        let body = domain_loop();
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        assert_eq!(info.sp_off % 16, 0, "stack alignment at the call");
        assert!(info.sp_off as usize >= 8 * info.saved.len() + 16, "local fits below the saved registers");
        #[cfg(target_arch = "aarch64")]
        {
            let canary = 0xa55a_5aa5_1234_5678u64;
            let (after, caught): (u64, usize);
            unsafe {
                std::arch::asm!("bl {catch}", catch = sym slice::catch_domain_frame,
                    inout("x28") canary => after, lateout("x0") caught, clobber_abi("C"));
            }
            assert_eq!(caught, 1, "the callee saw the aligned, intact local before unwinding");
            assert_eq!(after, canary, "x28 restored through the catch");
        }
    }

    fn minmax_count(body: &Compiled, vector: bool) -> usize {
        words(body).into_iter().filter(|w| {
            if vector {
                matches!(w & 0xffa0_fc00, 0x4ea0_c400 | 0x4e20_c400)
            } else {
                matches!(w & 0xffa0_fc00, FMINNM | FMAXNM)
            }
        }).count()
    }

    #[test]
    fn quiet_fp_vregs_elides_snan_quieting_on_arithmetic_and_keeps_it_on_loads_and_params() {
        for wide in [false, true] {
            let cls = if wide { Cls::F64 } else { Cls::F32 };
            for source in ["sum", "load", "param"] {
                for op in [FOp::Min, FOp::Max] {
                    let mut f = Func::new("minimum_number".into(), 0);
                    let ptr = f.vreg(Cls::I);
                    let [a, b, x, zero, out] = std::array::from_fn(|_| f.vreg(cls));
                    f.set_params([ptr, a, b]);
                    f.push_ret(cls);
                    let mut insts = vec![Inst::Fconst(zero, 0, wide)];
                    let (left, right, count) = match source {
                        "sum" => {
                            insts.push(Inst::FBin(FOp::Add, wide, x, a, b));
                            (x, zero, 1)
                        }
                        "load" => {
                            insts.push(Inst::Load(if wide { Mem::F64 } else { Mem::F32 }, x, ptr, 0));
                            (x, zero, 2)
                        }
                        _ => (a, b, 3),
                    };
                    insts.push(Inst::FBin(op, wide, out, left, right));
                    block(&mut f, insts, Term::Ret1(out));
                    let body = emit(&f, &[]);
                    assert_eq!(minmax_count(&body, false), count, "{op:?} {wide} {source}");
                    assert_eq!(minmax_count(&emit(&f, &["-quietnan"]), false), 3);
                    #[cfg(target_arch = "aarch64")]
                    {
                        let code = crate::exec::Code::new(&body.code).unwrap();
                        let snan = if wide { 0x7ff0_0000_0000_0001 } else { 0x7f80_0001 };
                        for v in [f64::NAN, -0.0, 0.0, -3.0, f64::NEG_INFINITY, f64::INFINITY] {
                            for signaling in [false, true] {
                                let (got, x) = if wide {
                                    let x = if signaling { f64::from_bits(snan) } else { v };
                                    let run: extern "C" fn(&f64, f64, f64) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
                                    (run(&x, x, 0.0), x)
                                } else {
                                    let x = if signaling { f32::from_bits(snan as u32) } else { v as f32 };
                                    let run: extern "C" fn(&f32, f32, f32) -> f32 = unsafe { std::mem::transmute(code.ptr()) };
                                    (run(&x, x, 0.0) as f64, x as f64)
                                };
                                let x = if source == "sum" { x + 0.0 } else { x };
                                let want = if op == FOp::Min && x.is_sign_negative() && !x.is_nan() || op == FOp::Max && x > 0.0 { x } else { 0.0 };
                                assert_eq!(got.to_bits(), want.to_bits(), "{op:?} {source} {x:?}");
                            }
                        }
                    }
                }
            }
        }
        let mut f = Func::new("vector_max".into(), 0);
        let [a, sum, zero, out] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.params.push(a.into());
        f.push_ret(Cls::V128);
        block(&mut f, vec![Inst::VX(VX::FAdd(VW::D, NanBits::Host), sum, a, a), Inst::VConst(zero, 0), Inst::VX(VX::FMaxNum(VW::D), out, sum, zero)], Term::Ret1(out));
        assert_eq!(minmax_count(&emit(&f, &[]), true), 1);
    }

    #[test]
    fn quiet_fp_vregs_tracks_f32_and_f64_widths_independently() {
        let mut f = Func::new("lane_width".into(), 0);
        let [a, sum, zero, out] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.params.push(a.into());
        f.push_ret(Cls::V128);
        block(&mut f, vec![Inst::VX(VX::FAdd(VW::S, NanBits::Host), sum, a, a), Inst::VConst(zero, 0), Inst::VX(VX::FMinNum(VW::D), out, sum, zero)], Term::Ret1(out));
        let options = relax_session::Options::default();
        let q = quiet_fp_vregs(&options, &f);
        assert_eq!(q[sum.0 as usize], QUIET_S);
        assert_eq!(q[out.0 as usize], QUIET_D);
        assert_eq!(minmax_count(&emit(&f, &[]), true), 2);
        // Splicing a redefined integer bridge into a vector cannot inherit just its first def.
        let k = f.vreg(Cls::I);
        f.blocks.at_mut(0).extend([Inst::Iconst(k, 0), Inst::Iconst(k, 0x7ff0_0000_0000_0001), Inst::VX(VX::Splat(VW::D), out, k, k)], 0);
        assert_eq!(quiet_fp_vregs(&options, &f)[out.0 as usize], 0);
        f.blocks.at_mut(0).push(Inst::FpEnv(true, k), 0);
        assert!(quiet_fp_vregs(&options, &f).is_empty());
    }

    #[test]
    fn quiet_fp_vregs_does_not_trust_bitwise_vsel() {
        let mut f = Func::new("bitwise_select".into(), 0);
        let [a, b, m, r, one, out] = std::array::from_fn(|_| f.vreg(Cls::V128));
        let bits = f.vreg(Cls::I);
        f.push_ret(Cls::I);
        block(&mut f, vec![
            Inst::VConst(a, 0x3f80_0001), Inst::VConst(b, 0x7f80_0000), Inst::VConst(m, 1),
            Inst::VSel(r, m, a, b), Inst::VConst(one, 1.0f32.to_bits()), Inst::VX(VX::FMinNum(VW::S), out, r, one),
            Inst::VX(VX::Extract(VW::S, 0), bits, out, out),
        ], Term::Ret1(bits));
        assert_eq!(quiet_fp_vregs(&relax_session::Options::default(), &f)[r.0 as usize], 0);
        let body = emit(&f, &[]);
        assert_eq!(minmax_count(&body, true), 2);
        #[cfg(target_arch = "aarch64")]
        {
            let code = crate::exec::Code::new(&body.code).unwrap();
            let run: extern "C" fn() -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(), 0x3f80_0000);
        }
    }

    #[test]
    fn arm64_thru_blocks_inverts_branch_over_silent_mov_block() {
        let mut f = Func::new("forward".into(), 0);
        let [c, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([c, x]);
        f.push_ret(Cls::I);
        block(&mut f, vec![], Term::Branch(c, 2, 3));
        block(&mut f, vec![Inst::Mov(x, y)], Term::Jump(2));
        block(&mut f, vec![], Term::Ret1(x));
        // x dies as y is computed. The copy on the edge back to the return shares its location.
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, y, x, 1)], Term::Jump(1));
        for off in [false, true] {
            let body = emit(&f, if off { &["-a64thru"] } else { &[] });
            let w = words(&body);
            let at = w.iter().position(|w| w & 0x7e00_0000 == 0x3400_0000).unwrap();
            assert_eq!(w[at] & (1 << 24) != 0, off, "cbz inverts cbnz across the silent block");
            assert_eq!(w[at+1] & 0xfc00_0000 == 0x1400_0000, off, "unconditional jump after the conditional");
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                assert_eq!([run(1, 19), run(0, 27), run(0, 0)], [19, 28, 1]);
            }
        }
    }

    #[test]
    fn arm64_csinc_csinv_select_ones_and_neg_ones() {
        for (k, reverse, other_zero) in [(1, false, false), (1, true, false), (-1, false, false), (-1, true, false), (1, false, true), (1, true, true)] {
            let mut f = Func::new("select_one".into(), 0);
            let [x, c, constant, zero, d] = std::array::from_fn(|_| f.vreg(Cls::I));
            let callback = f.vreg(Cls::I);
            f.set_params([x, c, callback]);
            f.push_ret(Cls::I);
            let other = if other_zero { zero } else { x };
            let (a, b) = if reverse { (other, constant) } else { (constant, other) };
            let call = f.ops.call(Callee::Indirect(callback), [], []);
            let cmp = f.ops.new_cmp(Cmp::K(Cond::Ne, false, c, 0));
            block(&mut f, vec![Inst::Iconst(constant, k), Inst::Iconst(zero, 0), call, Inst::SelCmp(d, cmp, a, b)], Term::Ret1(d));
            for off in [false, true] {
                let body = emit(&f, if off { &["-a64csinc"] } else { &[] });
                let w = words(&body);
                let op = if k == 1 { 0x9a9f_0400 } else { 0xda9f_0000 };
                assert_eq!(w.iter().any(|w| w & 0xffff_0c00 == op), !off, "select {k} reverse={reverse} zero={other_zero}: {w:x?}");
                if !off {
                    assert!(!w.iter().any(|w| matches!(w & !31, 0xd280_0020 | 0x9280_0000)));
                }
                #[cfg(target_arch = "aarch64")]
                {
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    extern "C" fn noop() {}
                    let run: extern "C" fn(i64, i64, extern "C" fn()) -> i64 = unsafe { std::mem::transmute(code.ptr()) };
                    let x = if other_zero { 0 } else { 22 };
                    assert_eq!([run(22, 1, noop), run(22, 0, noop)], if reverse { [x, k] } else { [k, x] });
                }
            }
        }
    }

    #[test]
    fn shifted_field_respects_width_sign_and_uses() {
        for (src, shift, width, shared, fuse) in [
            (U32, 8, 8, false, true), (U32, 24, 8, false, true),
            (U32, 25, 8, false, false), (U32, 8, 8, true, false),
            (U64, 32, 16, false, true), (U64, 5, 32, false, true),
        ] {
            for signed in [false, true] {
                let mut f = Func::new("shifted_field".into(), 0);
                let [a, t, d] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([a]);
                f.push_ret(Cls::I);
                let dst = IntTy { bits: width, signed };
                let mut ops = vec![Inst::IBinI(IOp::Shr, src, t, a, shift), Inst::Conv(Conv::IntToInt(dst), d, t)];
                if shared { ops.push(Inst::IBin(IOp::Xor, U64, d, d, t)); }
                block(&mut f, ops, Term::Ret1(d));
                for off in [false, true] {
                    let mut opts = relax_session::Options::default();
                    opts.opt.push("+checkra".into());
                    if off { opts.a64.push("-fuse".into()); }
                    let body = compile(&opts, &f, &Env::standalone(true)).unwrap();
                    let op = if signed { 0x9340_0000 } else { 0xd340_0000 };
                    let bitfield = op | (shift as u32) << 16 | (shift as u32 + u32::from(width) - 1) << 10;
                    assert_eq!(words(&body).iter().any(|w| w & 0xffff_fc00 == bitfield), fuse && !off, "{src:?} {shift} {dst:?}");
                    #[cfg(target_arch = "aarch64")]
                    {
                        let code = crate::exec::Code::new(&body.code).unwrap();
                        // SAFETY: this standalone leaf takes and returns a word and the code mapping outlives each call.
                        let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                        for v in [0, 0x0180_9234_8a70_8012, u64::MAX] {
                            let arg = if src == U32 { v as u32 as u64 } else { v };
                            let t = arg >> shift;
                            let field = t << (64 - width);
                            let d = if signed { ((field as i64) >> (64 - width)) as u64 } else { field >> (64 - width) };
                            assert_eq!(run(arg), if shared { d ^ t } else { d });
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn arm64_shifted_operand_fuses_u32_and_rejects_i32() {
        for it in [U32, IntTy { bits: 32, signed: true }] {
            for shift in [IOp::Shl, IOp::Shr] {
                for (op, base) in [(IOp::Add, 0x0b00_0000), (IOp::Sub, 0x4b00_0000), (IOp::And, 0x0a00_0000), (IOp::Or, 0x2a00_0000), (IOp::Xor, 0x4a00_0000)] {
                    let mut f = Func::new("shifted".into(), 0);
                    let [a, b, t, d] = std::array::from_fn(|_| f.vreg(Cls::I));
                    f.set_params([a, b]);
                    f.push_ret(Cls::I);
                    block(&mut f, vec![Inst::IBinI(shift, it, t, b, 5), Inst::IBin(op, it, d, a, t)], Term::Ret1(d));
                    for off in [false, true] {
                        let body = emit(&f, if off { &["-a64sh32"] } else { &[] });
                        let shifted = base | if shift == IOp::Shr { 1 << 22 } else { 0 } | 5 << 10;
                        assert_eq!(words(&body).iter().filter(|w| **w & 0xffe0_fc00 == shifted).count(), usize::from(it == U32 && !off));
                        #[cfg(target_arch = "aarch64")]
                        {
                            let code = crate::exec::Code::new(&body.code).unwrap();
                            let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                            let extend = |v: u32| if it.signed { v as i32 as i64 as u64 } else { v as u64 };
                            for (a, b) in [(u32::MAX, u32::MAX), (0x1234, 0x8000_0001)] {
                                let t = if shift == IOp::Shl { b << 5 } else if it.signed { ((b as i32) >> 5) as u32 } else { b >> 5 };
                                let y = match op { IOp::Add => a.wrapping_add(t), IOp::Sub => a.wrapping_sub(t), IOp::And => a & t, IOp::Or => a | t, _ => a ^ t };
                                assert_eq!(run(extend(a), extend(b)), extend(y), "{op:?} {shift:?} {it:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn arm64_pair_access_pairs_adjacent_vloadx_vstorex() {
        for reverse in [false, true] {
            let mut f = Func::new("indexed_pair".into(), 0);
            let [src, dst, idx] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [a, b] = std::array::from_fn(|_| f.vreg(Cls::V128));
            f.set_params([src, dst, idx]);
            let (lo, hi) = if reverse { (16, 0) } else { (0, 16) };
            block(&mut f, vec![Inst::VLoadX(a, src, idx, 2, lo), Inst::VLoadX(b, src, idx, 2, hi), Inst::VStoreX(dst, idx, 2, hi, a), Inst::VStoreX(dst, idx, 2, lo, b)], Term::Ret0);
            let body = emit(&f, &[]);
            for op in [0xad40_0000, 0xad00_0000] {
                assert_eq!(words(&body).iter().filter(|w| **w & 0xffc0_0000 == op).count(), 1);
            }
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                let run: extern "C" fn(*const u32, *mut u32, usize) = unsafe { std::mem::transmute(code.ptr()) };
                let input = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
                let mut out = [100; 10];
                run(input.as_ptr(), out.as_mut_ptr(), 1);
                assert_eq!(out, [100, 5, 6, 7, 8, 1, 2, 3, 4, 100]);
            }
        }
    }

    /// A domain-static leaf has no frame, keeps the base in a register, builds the offsets in
    /// x17 and calls `tls_slow` from a stub after the body. Run on a thread with no block yet (a
    /// TSD slot of the test's own), the stub's call keeps the arguments and lr. With
    /// RELAX_OPT=-frameless the same code runs in a frame. Eight arguments stay in x0..x7 and
    /// leave x10..x13 free for the base; the same sum with five more values live beside them
    /// (crowded_domain_leaf) takes x9..x13 too, and the base then has its frame word.
    #[test]
    fn domain_leaf_is_frameless_and_survives_its_cold_tls_read() {
        let classes = [SymClass::Domain as u8; 2];
        let values = [16u64, 40];
        for (args, crowded, off, frameless) in [(6, false, false, true), (6, false, true, false), (8, false, false, true), (8, true, false, false)] {
            let case = format!("{args} arguments, crowded {crowded}, -frameless {off}");
            let mut options = relax_session::Options::default();
            if off {
                options.opt.push("-frameless".into());
            }
            let env = Env { syms: values.as_ptr() as u64, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
            let f = if crowded { crowded_domain_leaf() } else { crate::rir::domain_leaf(args) };
            let body = compile(&options, &f, &env).unwrap();
            let first = u32::from_le_bytes(body.code[..4].try_into().unwrap());
            // stp x29, x30, [sp, #-16]!
            assert_eq!(first == 0xA9BF_7BFD, !frameless, "prologue ({case}): {first:08x}");
            assert_eq!(body.frame_size == 0, !crowded, "the base takes a frame word only without a free register ({case})");
            let of = |kind: RelocKind| body.relocs.iter().filter(|r| r.kind == kind).map(|r| r.target).collect::<Vec<_>>();
            let immediates = of(RelocKind::A64MovzMovk);
            assert!(immediates.contains(&Reloc::Sym(Sym::new(0))) && immediates.contains(&Reloc::Sym(Sym::new(1))), "offsets in movz / movk ({case}): {immediates:?}");
            assert!(!immediates.contains(&Reloc::TlsKey), "no movz / movk for the TLS key ({case})");
            let uses_uimm12x = !TLS_TWO_LOAD && !TLS_BYTE_OFFSET;
            assert_eq!(of(RelocKind::A64LdrUImm12X).contains(&Reloc::TlsKey), uses_uimm12x);
            assert_eq!(of(RelocKind::Pool64).contains(&Reloc::TlsKey), !uses_uimm12x);
            assert!(of(RelocKind::Pool64).contains(&Reloc::Sym(Sym::new(1).plus(-8))), "an address before its symbol keeps the pool word ({case})");
            #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
            run_domain_leaf(args, body, env);
        }
    }

    /// domain_leaf(8)'s sum and stores with x0..x7 and five more values live at once:
    /// (k + 2) * p(k) for k = 1..5 first, each p(k) subtracted after its multiple is added.
    fn crowded_domain_leaf() -> Func {
        let mut f = Func::new("crowded_domain_leaf".into(), 0);
        let params: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        f.set_params(params.clone());
        f.push_ret(Cls::I);
        f.block();
        let word = IntTy { bits: 64, signed: false };
        let mem = Mem::Int(8, false);
        let mut insts = Vec::new();
        let early: Vec<VReg> = (1..=5).map(|k| {
            let t = f.vreg(Cls::I);
            insts.push(Inst::IBinI(IOp::Mul, word, t, params[k], k as i64 + 2));
            t
        }).collect();
        let mut sum = params[0];
        let mut fold = |f: &mut Func, insts: &mut Vec<Inst>, op: IOp, x: VReg| {
            let next = f.vreg(Cls::I);
            insts.push(Inst::IBin(op, word, next, sum, x));
            sum = next;
        };
        for (k, &t) in early.iter().enumerate() {
            fold(&mut f, &mut insts, IOp::Add, t);
            fold(&mut f, &mut insts, IOp::Sub, params[k + 1]);
        }
        for k in 6..8 {
            let scaled = f.vreg(Cls::I);
            insts.push(Inst::IBinI(IOp::Mul, word, scaled, params[k], k as i64 + 1));
            fold(&mut f, &mut insts, IOp::Add, scaled);
        }
        for s in [Sym::new(0), Sym::new(1).plus(-8)] {
            let (at, value) = (f.vreg(Cls::I), f.vreg(Cls::I));
            insts.push(Inst::Addr(at, s));
            insts.push(Inst::Load(mem, value, at, 0));
            fold(&mut f, &mut insts, IOp::Add, value);
        }
        let at = f.vreg(Cls::I);
        insts.push(Inst::Addr(at, Sym::new(1)));
        insts.push(Inst::Store(mem, at, 0, sum));
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret1(sum);
        f.verify().unwrap();
        f
    }

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    pub(super) fn run_domain_leaf(args: usize, body: Compiled, mut env: Env) {
        use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
        static BLOCK: AtomicU64 = AtomicU64::new(0);
        static KEY: AtomicU64 = AtomicU64::new(0);
        static COLD: AtomicU64 = AtomicU64::new(0);
        extern "C" {
            fn pthread_key_create(key: *mut u64, dtor: usize) -> i32;
            fn pthread_key_delete(key: u64) -> i32;
            fn pthread_setspecific(key: u64, value: u64) -> i32;
        }
        extern "C" fn block() -> u64 {
            COLD.fetch_add(1, SeqCst);
            let b = BLOCK.load(SeqCst);
            unsafe { pthread_setspecific(KEY.load(SeqCst), b) };
            b
        }
        let mut key = 0;
        assert_eq!(unsafe { pthread_key_create(&mut key, 0) }, 0);
        KEY.store(key, SeqCst);
        COLD.store(0, SeqCst);
        // the domain block: s0 at byte 16, s1 - 8 at 32, s1 at 40; the thread's block names it
        let mut statics = [0u64, 0, 1000, 0, 20000, 0];
        let thread_block = [statics.as_mut_ptr() as u64];
        BLOCK.store(thread_block.as_ptr() as u64, SeqCst);
        let slow = crate::exec::Code::new(&tls_slow(block as extern "C" fn() -> u64 as usize as u64, key)).unwrap();
        env.tls_key = key;
        env.tls_slow = slow.ptr() as u64;
        let mut code = body.code;
        crate::rir::link(&mut code, 0, &body.relocs, &|r| env.reloc_value(r)).unwrap();
        let code = crate::exec::Code::new(&code).unwrap();
        // (a six-argument body ignores the last two registers)
        type Leaf = extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
        let run: Leaf = unsafe { std::mem::transmute(code.ptr()) };
        let got = std::thread::scope(|s| s.spawn(|| [run(1, 2, 3, 4, 5, 6, 7, 8), run(8, 7, 6, 5, 4, 3, 2, 1)]).join().unwrap());
        // the sum of k p(k-1) over the arguments, then both statics
        let want = |p: [u64; 8]| (0..args).map(|k| (k as u64 + 1) * p[k]).sum::<u64>() + 21000;
        let want = [want([1, 2, 3, 4, 5, 6, 7, 8]), want([8, 7, 6, 5, 4, 3, 2, 1])];
        assert_eq!(got, want, "arguments and statics across the cold read ({args} arguments)");
        assert_eq!(statics[5], want[1], "the store through the base ({args} arguments)");
        assert_eq!(COLD.load(SeqCst), 1, "the stub runs once per thread ({args} arguments)");
        unsafe { pthread_key_delete(key) };
    }

    /// A constant rotate keeps its count as an immediate (`extr`, no `neg` / `rorv`), and one
    /// feeding only an `and` / `orr` / `eor` is that instruction's rotated operand; variable counts
    /// stay `rorv`. Every width computes passes::rotl.
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn constant_rotates_are_immediates_and_fuse_into_logical_operands() {
        let values = [0u64, 1, 0x80, 0x8000_0001, 0x0123_4567_89ab_cdef, u64::MAX, 0xf000_0000_0000_000f];
        for bits in [8u8, 16, 32, 64] {
            let it = IntTy { bits, signed: false };
            let canon = |v: u64| if bits == 64 { v } else { v & ((1 << bits) - 1) };
            for k in [0i64, 1, 5, 13, 16, bits as i64 - 1, bits as i64, bits as i64 + 3] {
                // the rotate alone, then into each logical operation on either side, then by a register
                for form in 0..8 {
                    let op = [IOp::And, IOp::Or, IOp::Xor][form % 3];
                    let mut f = Func::new("rotate".into(), 0);
                    let (a, b, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                    f.set_params([a, b]);
                    f.push_ret(Cls::I);
                    f.block();
                    let t = f.vreg(Cls::I);
                    f.blocks.at_mut(0).set_insts(match form {
                        6 => vec![Inst::IBinI(IOp::Rotl, it, r, a, k)],
                        7 => vec![Inst::Iconst(t, k), Inst::IBin(IOp::Rotl, it, r, a, t)],
                        _ => vec![Inst::IBinI(IOp::Rotl, it, t, a, k), if form < 3 { Inst::IBin(op, it, r, b, t) } else { Inst::IBin(op, it, r, t, b) }],
                    }, 0);
                    f.blocks[0].term = Term::Ret1(r);
                    f.verify().unwrap();
                    let mut options = relax_session::Options::default();
                    options.opt.push("+checkra".into());
                    let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                    let m: Vec<(String, String)> = crate::asm::dis_arm64::decode(&body.code[..body.text_len as usize], 0).into_iter().map(|i| (i.mnem, i.ops)).collect();
                    let has = |what: &str| m.iter().any(|i| i.0 == what);
                    assert!(!has("neg") && !has("rorv") && (form == 7 || !m.iter().any(|i| i.0 == "ror" && !i.1.contains('#'))), "no variable rotate for a constant count (u{bits} by {k}, form {form}): {m:?}");
                    let fused = form < 6 && bits >= 32 && k % bits as i64 != 0;
                    let rotated_operand = m.iter().any(|i| matches!(i.0.as_str(), "and" | "orr" | "eor") && i.1.contains("ror #"));
                    assert_eq!(rotated_operand, fused, "rotated operand (u{bits} by {k}, form {form}): {m:?}");
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: the body takes two integers and returns one.
                    let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    for x in values {
                        for y in [0u64, 0xff00_ff00_1234_5678, u64::MAX] {
                            let (x, y) = (canon(x), canon(y));
                            let rotated = crate::passes::rotl(bits, x, k as u64);
                            let want = match (form, op) {
                                (6 | 7, _) => rotated,
                                (_, IOp::And) => y & rotated,
                                (_, IOp::Or) => y | rotated,
                                _ => y ^ rotated,
                            };
                            assert_eq!(canon(run(x, y)), want, "u{bits} {x:#x} rotl {k} {op:?} {y:#x}, form {form}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn large_offset_indexed_byte_load_and_store() {
        const OFFSET: i32 = 1 << 25;
        let mut f = Func::new("indexed_bytes".into(), 0);
        let (src, dst, index, byte) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        // Independent bases keep both indexed accesses through instruction selection.
        f.set_params([src, dst, index]);
        f.push_ret(Cls::I);
        f.block();
        let mem = Mem::Int(1, false);
        f.blocks.at_mut(0).set_insts(vec![Inst::LoadX(mem, byte, src, index, 1, OFFSET),
            Inst::StoreX(mem, dst, index, 1, OFFSET, byte)], 0);
        f.blocks[0].term = Term::Ret1(byte);
        let compiled = compile(&Default::default(), &f, &Env::standalone(true)).unwrap();
        assert!(compiled.relocs.is_empty());

        // Run the emitted address calculations in a six-byte logical memory.
        // Translate each byte access just before it executes. An out-of-range
        // result selects guard byte zero and gives an ordinary assertion failure.
        let mut bytes = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        let mut guarded = Asm { w: Vec::new(), flags: None };
        let mut accesses = Vec::new();
        for instruction in compiled.code[..compiled.text_len as usize].chunks_exact(4) {
            let w = u32::from_le_bytes(instruction.try_into().unwrap());
            let op = w & 0xffff_fc00;
            if matches!(op, LDRB | STRB) {
                let base_reg = ((w >> 5) & 31) as u8;
                assert_ne!(base_reg, IP0);
                assert_ne!((w & 31) as u8, IP0);
                guarded.mov_imm(IP0, bytes.len() as i64);
                guarded.cmp(base_reg, IP0);
                guarded.csel(IP1, base_reg, ZR, LO);
                guarded.mov_imm(IP0, bytes.as_mut_ptr() as i64);
                guarded.rrr(0x8B00_0000, IP1, IP0, IP1);
                guarded.e(op | (u32::from(IP1) << 5) | (w & 31));
                accesses.push(op);
            } else {
                guarded.e(w);
            }
        }
        assert_eq!(accesses, [LDRB, STRB], "byte access encodings in {:08x?}", guarded.w);
        let code = crate::exec::Code::new(&words_to_bytes(&guarded.w)).unwrap();
        // SAFETY: both byte operations address the live buffer through the translation above.
        let run: extern "C" fn(i64, i64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        let base = -i64::from(OFFSET);
        let loaded = run(base, base + 1, 2);
        assert_eq!((loaded, bytes), (0x55, [0x11, 0x22, 0x33, 0x44, 0x55, 0x55]));
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn large_offset_add_preserves_live_scratch() {
        for (dst, offset) in [(IP1, 1 << 30), (0, i64::MIN)] {
            let mut a = Asm { w: Vec::new(), flags: None };
            a.mov(IP1, 0);
            a.mov(IP0, 1);
            a.add_any(dst, IP1, offset);
            a.ldst(STRX, 8, IP0, 2, 0);
            a.mov(0, dst);
            a.ret();
            let code = crate::exec::Code::new(&words_to_bytes(&a.w)).unwrap();
            // SAFETY: the stub stores x16 in the single output word and returns the sum.
            let run: extern "C" fn(u64, u64, &mut u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let mut saved = 0;
            let sum = run(37, 0xabcd_1234, &mut saved);
            assert_eq!((sum, saved), (37u64.wrapping_add(offset as u64), 0xabcd_1234));
        }
    }

    /// An indirect call's target waits in x16 while its arguments are built: float constants
    /// rebuilt through a general register (`-fconst`; across an earlier call a constant has no
    /// register and is rebuilt at each use) go through x17, as register and overflow arguments
    /// of a Rust call and as register and stack arguments of a C call, optimised and baseline.
    #[test]
    fn indirect_call_float_constant_arguments_keep_the_target() {
        let env = Env::standalone(true);
        let bits: Vec<u64> = (1..=9).map(|k| (0.1 * k as f64).to_bits()).collect();
        for baseline in [false, true] {
            for c_abi in [false, true] {
                let mut f = Func::new("fconst_args".into(), 0);
                f.set_baseline(baseline);
                let callee = f.vreg(Cls::I);
                f.params.push(callee.into());
                f.push_ret(Cls::F64);
                let args: Vec<VReg> = (0..9).map(|_| f.vreg(Cls::F64)).collect();
                let [r1, r2, sum] = std::array::from_fn(|_| f.vreg(Cls::F64));
                let mut insts: Vec<Inst> = args.iter().zip(&bits).map(|(&v, &b)| Inst::Fconst(v, b, true)).collect();
                let target = if c_abi {
                    let sig = f.ops.new_csig(CSig { conv: CConv::Host, args: vec![CArg::Scalar(Mem::F64); 9], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false });
                    Callee::CIndirect(callee, sig)
                } else {
                    Callee::Indirect(callee)
                };
                // the second call's constants live across the first
                insts.push(f.ops.call(target, args.clone(), [r1]));
                insts.push(f.ops.call(target, args, [r2]));
                insts.push(Inst::FBin(FOp::Add, true, sum, r1, r2));
                block(&mut f, insts, Term::Ret1(sum));
                f.verify().unwrap();
                let mut options = relax_session::Options::default();
                options.a64.push("-fconst".into());
                options.opt.push("-fastbase".into());
                let body = compile(&options, &f, &env).unwrap();
                let w = words(&body);
                assert!(w.iter().any(|x| x & 0xFFFF_FFE0 == 0x9E67_0220), "the constants through x17 (baseline {baseline}, C ABI {c_abi})");
                assert!(!w.iter().any(|x| x & 0xFFFF_FFE0 == 0x9E67_0200), "no fmov dN, x16 (baseline {baseline}, C ABI {c_abi})");
                #[cfg(target_arch = "aarch64")]
                {
                    #[allow(clippy::too_many_arguments)]
                    extern "C" fn weigh_nine(a0: f64, a1: f64, a2: f64, a3: f64, a4: f64, a5: f64, a6: f64, a7: f64, a8: f64) -> f64 {
                        [a0, a1, a2, a3, a4, a5, a6, a7, a8].iter().enumerate().map(|(k, a)| (k + 1) as f64 * a).sum()
                    }
                    type Weigh = extern "C" fn(f64, f64, f64, f64, f64, f64, f64, f64, f64) -> f64;
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    let run: extern "C" fn(Weigh) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
                    let a = |k: usize| f64::from_bits(bits[k]);
                    let one = weigh_nine(a(0), a(1), a(2), a(3), a(4), a(5), a(6), a(7), a(8));
                    assert_eq!(run(weigh_nine), one + one, "both calls reach their target with every argument (baseline {baseline}, C ABI {c_abi})");
                }
            }
        }
    }

    /// R13: a conditional branch over more than 1 MB of code (imm19) is relaxed into an
    /// inverted short branch over a `b` instead of being truncated into other code (Amp's
    /// O3 script parser, 1.9 MB, branched into other functions).
    #[test]
    fn branch_out_of_range_is_relaxed() {
        let options = &relax_session::Options::default();
        let mut f = Func::new("big".to_string(), 0);
        let p = f.vreg(Cls::I);
        let callee = f.vreg(Cls::I);
        f.set_params([p, callee]);
        f.push_ret(Cls::I);
        let b0 = f.block();
        let b1 = f.block();
        let b2 = f.block();
        f.blocks[b0 as usize].term = Term::Branch(p, b1, b2);
        let acc = f.vreg(Cls::I);
        f.blocks.at_mut(b1 as usize).push(Inst::Mov(acc, p), 0);
        for _ in 0..70_000 {
            f.blocks.at_mut(b1 as usize).push(Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, acc, acc, 0x1111_2222_3333_4444), 0);
        }
        f.blocks[b1 as usize].term = Term::Ret1(acc);
        f.blocks[b2 as usize].term = Term::Ret1(p);
        let env = Env::standalone(true);
        let r = compile(options, &f, &env).expect("relaxed");
        let w: Vec<u32> = r.code[..r.text_len as usize].chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        // the entry block's branch on p: cbz/cbnz skipping one word, then `b` beyond 1 MB
        let k = w.iter().position(|x| x & 0x7E00_0000 == 0x3400_0000).expect("cbz/cbnz");
        assert_eq!((w[k] >> 5) & 0x7FFFF, 2, "{:08x}", w[k]);
        assert_eq!(w[k + 1] & 0xFC00_0000, 0x1400_0000, "{:08x}", w[k + 1]);
        assert!((w[k + 1] & 0x03FF_FFFF) as usize > (1 << 18), "{:08x}", w[k + 1]);
        // long mode builds a pooled f64 constant in a register: as an f64 (fmov dN, x17), and
        // not in x16, which holds an indirect call's target while its arguments are built
        let fc = f.vreg(Cls::F64);
        let [f1, f2, fr] = std::array::from_fn(|_| f.vreg(Cls::F64));
        let fb = f.vreg(Cls::I);
        let bits = 0.1f64.to_bits();
        f.blocks.at_mut(b2 as usize).push(Inst::Fconst(fc, bits, true), 0);
        // twice: across the first call the constant has no register, rebuilt for the second
        for r in [f1, f2] {
            let call = f.ops.call(Callee::Indirect(callee), [fc], [r]);
            f.blocks.at_mut(b2 as usize).push(call, 0);
        }
        f.blocks.at_mut(b2 as usize).push(Inst::FBin(FOp::Add, true, fr, f1, f2), 0);
        f.blocks.at_mut(b2 as usize).push(Inst::Conv(Conv::FToBits(true), fb, fr), 0);
        f.blocks[b2 as usize].term = Term::Ret1(fb);
        let r = compile(options, &f, &env).expect("relaxed with an f64 constant");
        let w: Vec<u32> = r.code[..r.text_len as usize].chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert!(w.iter().any(|x| x & 0xFFFF_FFE0 == 0x9E67_0220), "no fmov dN, x17");
        assert!(!w.iter().any(|x| x & 0xFFFF_FFE0 == 0x1E27_0220), "f64 constant built as an f32");
        assert!(!w.iter().any(|x| x & 0xFF00_0000 == 0x5C00_0000), "literal pool load in long mode");
        #[cfg(target_arch = "aarch64")]
        {
            extern "C" fn double(x: f64) -> f64 {
                x * 2.0
            }
            let mut code = r.code.clone();
            crate::rir::link(&mut code, 0, &r.relocs, &|x| env.reloc_value(x)).unwrap();
            let code = crate::exec::Code::new(&code).unwrap();
            let run: extern "C" fn(u64, extern "C" fn(f64) -> f64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(f64::from_bits(run(0, double)), 0.4, "both calls through x16 with a long-mode constant argument");
        }
        f.blocks.at_mut(b2 as usize).clear();
        f.blocks[b2 as usize].term = Term::Ret1(p);
        // a small one still compiles
        f.blocks.at_mut(b1 as usize).truncate(1000);
        let last = match f.blocks.insts(b1 as usize).last() {
            Some(Inst::IBinI(_, _, d, ..)) => *d,
            _ => p,
        };
        f.blocks[b1 as usize].term = Term::Ret1(last);
        assert!(compile(options, &f, &env).is_ok());
    }

    /// A branch on one bit (`x & 1 << k` against zero) is tbz / tbnz, for bits in either word;
    /// past their +-32 KB range the function is emitted again with tst + b.cond, and both
    /// versions take the right side (run on arm64 hosts).
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn single_bit_branches_use_tbz_and_fall_back_past_its_range() {
        let options = &relax_session::Options::default();
        let env = Env::standalone(true);
        for (bit, filler) in [(0u32, 0usize), (13, 0), (31, 0), (32, 0), (63, 0), (5, 12_000), (40, 12_000)] {
            let mut f = Func::new("tbz".to_string(), 0);
            let p = f.vreg(Cls::I);
            f.params.push(p.into());
            f.push_ret(Cls::I);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            let (t, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
            let u = IntTy { bits: 64, signed: false };
            f.blocks.at_mut(b0 as usize).replace(&vec![Inst::IBinI(IOp::And, u, t, p, 1i64 << bit), Inst::ICmpI(Cond::Ne, false, c, t, 0)], &vec![0, 0]);
            f.blocks[b0 as usize].term = Term::Branch(c, b2, b1);
            // b1 (bit clear): p + 1 + filler adds, laid out between the branch and b2
            let mut acc = p;
            for k in 0..filler + 1 {
                let d = f.vreg(Cls::I);
                f.blocks.at_mut(b1 as usize).push(Inst::IBinI(IOp::Add, u, d, acc, if k == 0 { 1 } else { 0x1000 }), 0);
                acc = d;
            }
            f.blocks[b1 as usize].term = Term::Ret1(acc);
            let k2 = f.vreg(Cls::I);
            f.blocks.at_mut(b2 as usize).set_insts(vec![Inst::Iconst(k2, 7)], 0);
            f.blocks[b2 as usize].term = Term::Ret1(k2);
            let r = compile(options, &f, &env).unwrap();
            let w: Vec<u32> = r.code[..r.text_len as usize].chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            let has_tbz = w.iter().any(|x| x & 0x7E00_0000 == 0x3600_0000);
            assert_eq!(has_tbz, filler == 0, "bit {bit} filler {filler}: tbz {has_tbz}");
            // the code is arm64: it runs only on an arm64 host (an x64 host checks the encoding only)
            if !cfg!(target_arch = "aarch64") {
                continue;
            }
            let code = crate::exec::Code::new(&r.code).unwrap();
            let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let x = 0x5a5a_0000_0000_1234u64 & !(1u64 << bit);
            assert_eq!(run(x | 1 << bit), 7, "bit {bit} set");
            assert_eq!(run(x), x + 1 + 0x1000 * filler as u64, "bit {bit} clear");
        }
    }

    /// A select chain reads the flags of the compare right before it, never stale ones: here
    /// the compare's other select sits in the next block, after a fused `cmp; b.cond` rewrote the
    /// flags, so it must test the materialised bool again (`cmp c, #0; csel`). It used to read the
    /// branch's flags and pick the wrong side: zune-jpeg's `get_mut(..).unwrap_or(&mut tmp)`
    /// wrote every IDCT row into `tmp` at O3, and an app's thumbnails came out as garbage.
    #[test]
    fn a_select_after_a_fused_branch_tests_its_bool_again() {
        let options = &relax_session::Options::default();
        let mut f = Func::new("selchain".to_string(), 0);
        let it = IntTy { bits: 64, signed: false };
        let (p, q) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, q]);
        f.push_ret(Cls::I);
        let (b0, b1, b2) = (f.block(), f.block(), f.block());
        let (c, k, s, e, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for inst in [Inst::Iconst(k, 8), Inst::ICmpI(Cond::Ne, false, c, p, 0), Inst::Sel(s, c, q, k), Inst::ICmpI(Cond::Eq, false, e, s, 8)] {
            f.blocks.at_mut(b0 as usize).push(inst, 0);
        }
        f.blocks[b0 as usize].term = Term::Branch(e, b1, b2);
        f.blocks.at_mut(b1 as usize).push(Inst::Sel(d, c, p, q), 0);
        f.blocks[b1 as usize].term = Term::Ret1(d);
        let s2 = f.vreg(Cls::I);
        f.blocks.at_mut(b2 as usize).push(Inst::IBinI(IOp::Add, it, s2, s, 1), 0);
        f.blocks[b2 as usize].term = Term::Ret1(s2);
        let env = Env::standalone(true);
        let r = compile(options, &f, &env).expect("compiles");
        let w: Vec<u32> = r.code[..r.text_len as usize].chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let csel = |x: u32| x & 0x7FE0_0C00 == 0x1A80_0000;
        let cmp0 = |x: u32| x & 0x7FFF_FC1F == 0x7100_001F;
        let sels: Vec<usize> = (0..w.len()).filter(|&i| csel(w[i])).collect();
        assert_eq!(sels.len(), 2, "two selects: {:08x?}", w);
        // the first select reads the chained compare's flags; the second, after the fused
        // branch (b.cond), tests the bool again
        let bcond = (sels[0]..sels[1]).rev().find(|&i| w[i] & 0xFF00_0010 == 0x5400_0000).expect("fused b.cond");
        assert!((bcond + 1..sels[1]).any(|i| cmp0(w[i])), "the select after the fused branch reads stale flags: {:08x?}", w);
    }

    /// The fused entry branches (`x == 0` as cbz/cbnz, `x & 8 == 0` as tst + b.cond) also relax
    /// past +-1 MB: the inverted short branch over a `b`.
    #[test]
    fn fused_branches_are_relaxed() {
        let options = &relax_session::Options::default();
        for (tst, pair) in [(false, false), (true, false), (false, true)] {
            let mut f = Func::new("bigf".to_string(), 0);
            let p = f.vreg(Cls::I);
            f.params.push(p.into());
            f.push_ret(Cls::I);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            let c = f.vreg(Cls::I);
            let it = IntTy { bits: 64, signed: false };
            let mut x = p;
            if tst {
                x = f.vreg(Cls::I);
                f.blocks.at_mut(b0 as usize).push(Inst::IBinI(IOp::And, it, x, p, 8), 0);
            }
            if pair {
                let next = f.block();
                f.blocks[b0 as usize].term = Term::BranchCmp(f.ops.new_cmp(Cmp::K(Cond::Eq, false, x, 32)), b1, next);
                f.blocks[next as usize].term = Term::BranchCmp(f.ops.new_cmp(Cmp::K(Cond::Eq, false, x, 10)), b1, b2);
            } else {
                f.blocks.at_mut(b0 as usize).push(Inst::ICmpI(Cond::Eq, false, c, x, 0), 0);
                f.blocks[b0 as usize].term = Term::Branch(c, b1, b2);
            }
            let acc = f.vreg(Cls::I);
            f.blocks.at_mut(b1 as usize).push(Inst::Mov(acc, p), 0);
            for _ in 0..70_000 {
                f.blocks.at_mut(b1 as usize).push(Inst::IBinI(IOp::Add, it, acc, acc, 0x1111_2222_3333_4444), 0);
            }
            f.blocks[b1 as usize].term = Term::Ret1(acc);
            f.blocks[b2 as usize].term = Term::Ret1(p);
            let env = Env::standalone(true);
            let r = compile(options, &f, &env).expect("relaxed");
            let w: Vec<u32> = r.code[..r.text_len as usize].chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            // the first conditional branch skips one word; a `b` beyond 1 MB follows
            let k = w.iter().position(|x| x & 0x7E00_0000 == 0x3400_0000 || x & 0xFF00_0010 == 0x5400_0000).expect("conditional branch");
            assert_eq!((w[k] >> 5) & 0x7FFFF, 2, "{:08x}", w[k]);
            assert_eq!(w[k + 1] & 0xFC00_0000, 0x1400_0000, "{:08x}", w[k + 1]);
            assert!((w[k + 1] & 0x03FF_FFFF) as usize > (1 << 18), "{:08x}", w[k + 1]);
            if tst {
                // tst x, #8 (ANDS xzr) before it, no and
                assert_eq!(w[k - 1] & 0xFF80_001F, 0xF200_001F, "{:08x}", w[k - 1]);
            }
            if pair {
                assert_eq!(w[k - 1] & 0xffff_fc1f, 0xfa4a_1804);
            }
        }
    }
}

/// `Dispatch::Immutable`: exact glue words, fixups that are the
/// only address fields, ranges at their edges, bypass call sites, and (on arm64 hosts) execution
/// through a thunk while its word is republished.
#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use super::cross_tests::block;
    use std::sync::atomic::AtomicU64;

    const LDAR: u32 = 0xC8DF_FE30; // ldar x16, [x17]
    const CBNZ: u32 = 0xB500_0050; // cbnz x16, +8
    const UDF: u32 = 0;
    const ISB_SY: u32 = 0xD503_3FDF;
    const BR: u32 = 0xD61F_0200; // br x16
    const BLR: u32 = 0xD63F_0200; // blr x16
    const ADRP: u32 = 0x9000_0011; // adrp x17, #0
    const ADD: u32 = 0x9100_0231; // add x17, x17, #0
    const SYNCS: [ReceiverSync; 2] = [ReceiverSync::Isb, ReceiverSync::SyncCore];

    /// `ldr x<rt>, <literal words ahead>`
    fn ldr_lit(rt: u32, ahead: u32) -> u32 {
        0x5800_0000 | ahead << 5 | rt
    }

    fn words(code: &[u8]) -> Vec<u32> {
        code.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
    }

    fn find(hay: &[u32], needle: &[u32]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    /// What `ReceiverSync` puts between the `ldar` and the branch.
    fn receiver(sync: ReceiverSync, branch: u32) -> Vec<u32> {
        match sync {
            ReceiverSync::Isb => vec![LDAR, CBNZ, UDF, ISB_SY, branch],
            ReceiverSync::SyncCore => vec![LDAR, branch],
        }
    }

    /// A lazy call branches to the address the host returned only after the receiver's wait and
    /// `isb`: a body another core published runs as written.
    #[test]
    fn lazy_entry_synchronises_before_its_branch() {
        let w = words(&lazy_entry(0x1234_5678, None));
        const MOV_X16_X0: u32 = 0xAA00_03F0;
        let at = find(&w, &[MOV_X16_X0, CBNZ, UDF, ISB_SY]).expect("the receiver follows the host call");
        assert_eq!(w[at - 1], 0xD63F_0220, "blr x17 to the host");
        assert_eq!(*w.last().unwrap(), BR);
    }

    /// A unit-bound lazy entry passes the slot in x0 and its unit in x1 to the host; an unbound
    /// one leaves x1 alone.
    #[test]
    fn lazy_entry_passes_its_unit() {
        const MOV_X0_X16: u32 = 0xAA10_03E0;
        let unit = 0x0123_4567_89AB_CDEF_u64;
        let w = words(&lazy_entry(0x1234_5678, Some(unit)));
        let movz = |rd: u32| 0xD280_0000 | ((unit & 0xffff) as u32) << 5 | rd;
        let movk = |k: u32, rd: u32| 0xF280_0000 | k << 21 | (((unit >> (16 * k)) & 0xffff) as u32) << 5 | rd;
        let at = find(&w, &[MOV_X0_X16, movz(1), movk(1, 1), movk(2, 1), movk(3, 1)]).expect("x0 = slot, then x1 = unit");
        assert_eq!(w[at + 9], 0xD63F_0220, "blr x17 to the host follows");
        let bare = words(&lazy_entry(0x1234_5678, None));
        assert_eq!(bare.len() + 4, w.len());
        assert!(!bare.iter().any(|&i| i & 0xFF80_001F == 0xD280_0001), "no x1 load without a unit");
    }

    /// A fixup Thing 3 records losslessly (`relax_pool_wire::RelocField` x `RelocRole`): a
    /// relocatable field, never a probe patch site, never a resolved value.
    fn canonical(r: &RelocAt) -> bool {
        matches!(r.kind, RelocKind::Pool64 | RelocKind::A64Adrp | RelocKind::A64AddLo12 | RelocKind::A64LdrLo12X | RelocKind::A64LdrUImm12X | RelocKind::A64MovzMovk | RelocKind::A64Branch26 | RelocKind::Note)
            && !matches!(r.target, Reloc::Value(_))
    }

    /// Unlinked glue holds zero in every field its fixups own (no address is in its bytes).
    fn fields_are_zero(code: &[u8], relocs: &[RelocAt]) {
        let mut c = code.to_vec();
        crate::rir::link(&mut c, 0, relocs, &|_| 0).unwrap();
        assert_eq!(c, code, "a fixup's field holds something");
        assert!(relocs.iter().all(canonical), "{relocs:?}");
        assert!(relocs.iter().all(|r| r.kind != RelocKind::A64Branch26), "glue reaches its word without a branch fixup");
    }

    #[test]
    fn immutable_thunk_words_and_fixups_are_exact() {
        use RelocKind::*;
        let cases: [(DispatchForm, ReceiverSync, [u32; 8], &[(u32, RelocKind)]); 4] = [
            (DispatchForm::Page, ReceiverSync::Isb, [ADRP, ADD, LDAR, CBNZ, UDF, ISB_SY, BR, UDF], &[(0, A64Adrp), (4, A64AddLo12)]),
            (DispatchForm::Pool, ReceiverSync::Isb, [ldr_lit(17, 6), LDAR, CBNZ, UDF, ISB_SY, BR, 0, 0], &[(24, Pool64)]),
            (DispatchForm::Page, ReceiverSync::SyncCore, [ADRP, ADD, LDAR, BR, UDF, UDF, UDF, UDF], &[(0, A64Adrp), (4, A64AddLo12)]),
            (DispatchForm::Pool, ReceiverSync::SyncCore, [ldr_lit(17, 4), LDAR, BR, UDF, 0, 0, UDF, UDF], &[(16, Pool64)]),
        ];
        for (form, sync, want, fix) in cases {
            let (first, _) = immutable_thunk(Reloc::Slot(0), form, sync);
            for id in [0, 7, 1 << 18, u32::MAX] {
                for word in [Reloc::Slot(id), Reloc::Body(id)] {
                    let (code, relocs) = immutable_thunk(word, form, sync);
                    assert_eq!(words(&code), want, "{form:?} {sync:?}");
                    assert_eq!(code, first, "one template for every word");
                    let got: Vec<(u32, RelocKind, Reloc)> = relocs.iter().map(|r| (r.at, r.kind, r.target)).collect();
                    let exp: Vec<(u32, RelocKind, Reloc)> = fix.iter().map(|&(at, k)| (at, k, word)).collect();
                    assert_eq!(got, exp, "{form:?} {sync:?}: the word, nothing else");
                    fields_are_zero(&code, &relocs);
                }
            }
        }
    }

    /// `Page` links while the word's page is within +-4 GiB of the thunk's (both edges), refuses
    /// one page past them, and `DispatchForm::of` picks `Pool` there; `Pool` links any distance.
    /// `write_immutable_thunk` writes the linked thunk of the form `of` picks.
    #[test]
    fn immutable_thunk_form_edges() {
        let at = 0x0000_4000_0000_1040u64;
        let page = at & !0xfff;
        let link = |form, cell: u64| {
            let (code, relocs) = immutable_thunk(Reloc::Slot(9), form, ReceiverSync::Isb);
            let mut c = code.to_vec();
            crate::rir::link(&mut c, at, &relocs, &|r| {
                assert_eq!(r, Reloc::Slot(9));
                cell
            })
            .map(|()| words(&c))
        };
        let written = |cell: u64| {
            let mut dst = [0xAAu8; THUNK_SIZE + 4];
            let form = write_immutable_thunk(at, cell, &mut dst, ReceiverSync::Isb);
            assert_eq!(dst[THUNK_SIZE..], [0xAA; 4], "THUNK_SIZE bytes written");
            assert_eq!(Ok(words(&dst[..THUNK_SIZE])), link(form, cell), "the linked thunk");
            form
        };
        for (pages, ok) in [((1i64 << 20) - 1, true), (1 << 20, false), (-(1i64 << 20), true), (-(1i64 << 20) - 1, false), (0, true)] {
            let cell = (page as i64 + (pages << 12)) as u64 + 0xff8;
            assert_eq!(DispatchForm::of(at, cell), if ok { DispatchForm::Page } else { DispatchForm::Pool }, "{pages} pages");
            assert_eq!(written(cell), DispatchForm::of(at, cell));
            match link(DispatchForm::Page, cell) {
                Ok(w) => {
                    assert!(ok, "{pages} pages linked");
                    let imm = ((w[0] >> 29) & 3 | ((w[0] >> 5) & 0x7_FFFF) << 2) as i64;
                    let imm = (imm << 43) >> 43;
                    assert_eq!(page.wrapping_add((imm << 12) as u64), cell & !0xfff, "adrp names the word's page");
                    assert_eq!((w[1] >> 10) & 0xfff, 0xff8, "add names its offset");
                    assert_eq!(w[0] & 0x9F00_001F, ADRP & 0x9F00_001F);
                    assert_eq!(w[2..], [LDAR, CBNZ, UDF, ISB_SY, BR, UDF]);
                }
                Err(e) => assert!(!ok && e.contains("adrp"), "{pages} pages: {e}"),
            }
        }
        for cell in [0x8u64, 0xFFFF_FFFF_FFF8, at + (1 << 40)] {
            assert_eq!(written(cell), DispatchForm::of(at, cell));
            let w = link(DispatchForm::Pool, cell).unwrap();
            assert_eq!(u64::from(w[6]) | u64::from(w[7]) << 32, cell, "the literal holds the word");
            assert_eq!(w[..6], [ldr_lit(17, 6), LDAR, CBNZ, UDF, ISB_SY, BR]);
        }
    }

    #[test]
    fn immutable_entry_thunk_marks_then_dispatches_through_the_body_word() {
        let (tls, key, slow) = (0x1a8u32, 0x22u64, 0x5555_0000_1000u64);
        for reach in [DispatchForm::Page, DispatchForm::Pool] {
            for sync in SYNCS {
                for id in [0u32, 3, 0x0002_1234, u32::MAX] {
                    let (code, relocs) = immutable_entry_thunk(id, tls, reach, sync);
                    fields_are_zero(&code, &relocs);
                    assert_eq!(code.len() % 8, 0);
                    let w = words(&code);
                    // the fixups: the thread's block, its slow path and the body word, nothing else
                    let key_kind = if TLS_TWO_LOAD || TLS_BYTE_OFFSET { RelocKind::Pool64 } else { RelocKind::A64LdrUImm12X };
                    let mut want = vec![(key_kind, Reloc::TlsKey), (RelocKind::Pool64, Reloc::TlsSlow)];
                    match reach {
                        DispatchForm::Page => want.extend([(RelocKind::A64Adrp, Reloc::Body(id)), (RelocKind::A64AddLo12, Reloc::Body(id))]),
                        DispatchForm::Pool => want.push((RelocKind::Pool64, Reloc::Body(id))),
                    }
                    let mut got: Vec<(RelocKind, Reloc)> = relocs.iter().map(|r| (r.kind, r.target)).collect();
                    let order = |x: &(RelocKind, Reloc)| format!("{x:?}");
                    got.sort_by_key(order);
                    want.sort_by_key(order);
                    assert_eq!(got, want, "{reach:?} {sync:?} {id}");
                    // the same reach mark as the legacy wrapper's, then the thunk's receiver
                    let mut mark = Asm { w: Vec::new(), flags: None };
                    reach_mark(&mut mark, id, tls);
                    let m = find(&w, &mark.w).expect("the reach mark");
                    assert!(find(&words(&entry_thunk(id, tls, key, slow, 0x7000_0000)), &mark.w).is_some(), "legacy marks the same way");
                    let tail = receiver(sync, BR);
                    let r = find(&w, &tail).expect("the receiver");
                    let cell = &w[m + mark.w.len()..r];
                    match reach {
                        DispatchForm::Page => assert_eq!(cell, [ADRP, ADD]),
                        DispatchForm::Pool => {
                            assert_eq!(cell.len(), 1);
                            assert_eq!(cell[0] & 0xFF00_001F, ldr_lit(17, 0), "ldr x17, <literal>");
                            let lit = (r - 1) as u32 * 4 + ((cell[0] >> 5) & 0x7_FFFF) * 4;
                            assert!(relocs.iter().any(|x| x.at == lit && x.target == Reloc::Body(id)), "the literal is the body word's");
                        }
                    }
                    assert!(w[r + tail.len()..].iter().all(|&x| x == 0), "only literals and padding after the branch");
                }
            }
        }
    }

    /// A call or tail call projects to `bl` / `b` on `Reloc::Call` whatever the contract; under the
    /// immutable one the bytes are legacy's. The branch links at both +-128 MiB edges, refuses a word
    /// past them, and reaches any thunk through an `immutable_veneer` island.
    #[test]
    fn call_and_tail_projections_and_branch_edges() {
        let env = Env::standalone(true);
        for tail in [false, true] {
            let mut f = Func::new("calls".into(), 0);
            let a = f.vreg(Cls::I);
            f.params.push(a.into());
            f.push_ret(Cls::I);
            let [r, s] = std::array::from_fn(|_| f.vreg(Cls::I));
            let insts = if tail { vec![f.ops.call(Callee::Fn(3), [a], [r])] } else { vec![f.ops.call(Callee::Fn(3), [a], [r]), Inst::IBinI(IOp::Add, U64, s, r, 1)] };
            block(&mut f, insts, Term::Ret1(if tail { r } else { s }));
            f.verify().unwrap();
            let options = relax_session::Options::default();
            let legacy = compile(&options, &f, &env).unwrap();
            for sync in SYNCS {
                let imm = compile_dispatch(&options, &f, &env, None, Dispatch::Immutable(sync)).unwrap();
                assert_eq!((&imm.code, &imm.relocs), (&legacy.code, &legacy.relocs), "no slot word named: legacy bytes (tail {tail})");
                assert!(imm.relocs.iter().all(canonical), "{:?}", imm.relocs);
            }
            let call = legacy.relocs.iter().find(|x| x.target == Reloc::Call(3)).expect("the call's fixup");
            assert_eq!(call.kind, RelocKind::A64Branch26);
            let op = words(&legacy.code)[call.at as usize / 4] & 0xFC00_0000;
            assert_eq!(op, if tail { 0x1400_0000 } else { 0x9400_0000 }, "b / bl (tail {tail})");
            let base = 0x0000_2000_0000_0000u64;
            let pc = base + call.at as u64;
            for (d, ok) in [((128i64 << 20) - 4, true), (128 << 20, false), (-(128i64 << 20), true), (-(128i64 << 20) - 4, false)] {
                let thunk = (pc as i64 + d) as u64;
                let mut c = legacy.code.clone();
                let r = crate::rir::link(&mut c, base, &legacy.relocs, &|x| if x == Reloc::Call(3) { thunk } else { 0 });
                assert_eq!(r.is_ok(), ok, "{d:#x}: {r:?}");
                if ok {
                    let imm = ((words(&c)[call.at as usize / 4] << 6) as i32 >> 6) as i64 * 4;
                    assert_eq!(imm, d);
                }
            }
            // past reach: an island in reach of the site, its literal the thunk
            let thunk = pc + (1 << 40);
            let island_at = pc + (64 << 20);
            let (island, island_relocs) = immutable_veneer(Reloc::Call(3));
            fields_are_zero(&island, &island_relocs);
            assert_eq!(words(&island)[..2], [ldr_lit(16, 2), BR]);
            assert_eq!(island_relocs, [RelocAt { at: 8, kind: RelocKind::Pool64, target: Reloc::Call(3) }]);
            let mut ic = island.clone();
            crate::rir::link(&mut ic, island_at, &island_relocs, &|x| if x == Reloc::Call(3) { thunk } else { 0 }).unwrap();
            assert_eq!(u64::from_le_bytes(ic[8..16].try_into().unwrap()), thunk);
            let mut c = legacy.code.clone();
            crate::rir::link_with(&mut c, base, &legacy.relocs, &|x| if x == Reloc::Call(3) { thunk } else { 0 }, &|k, t, _| (k == RelocKind::A64Branch26 && t == thunk).then_some(island_at)).unwrap();
            let imm = ((words(&c)[call.at as usize / 4] << 6) as i32 >> 6) as i64 * 4;
            assert_eq!(pc as i64 + imm, island_at as i64, "the site branches to the island");
        }
    }

    /// A slot table whose table words name entry wrappers (two words per slot: wrapper, body),
    /// its first segment's table words `cells`.
    fn wrapped_slots(cells: &[AtomicU64]) -> crate::rir::SlotTable {
        let t = crate::rir::SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, 16, 8);
        t.install(0, 0x1000, 0x2000, cells.as_ptr() as u64, 0x3000);
        t
    }

    /// A counted O3 body (block 0 ran) calling slot 3: `a -> slot3(a) + 1`, or the sibling call
    /// `a -> slot3(a)`.
    fn counted_caller(tail: bool) -> Func {
        let mut f = Func::new("bypass".into(), 0);
        let a = f.vreg(Cls::I);
        f.params.push(a.into());
        f.push_ret(Cls::I);
        let [r, s] = std::array::from_fn(|_| f.vreg(Cls::I));
        let insts = if tail { vec![f.ops.call(Callee::Fn(3), [a], [r])] } else { vec![f.ops.call(Callee::Fn(3), [a], [r]), Inst::IBinI(IOp::Add, U64, s, r, 1)] };
        block(&mut f, insts, Term::Ret1(if tail { r } else { s }));
        f.blocks.set_count(0, 1.0);
        f.verify().unwrap();
        f
    }

    /// A bypass call site reads the body word as a thunk reads its word: `ldr x17, =body word`
    /// (`Pool64` `Reloc::Body`), then the receiver; legacy keeps its plain load.
    #[test]
    fn bypass_sites_dispatch_through_the_body_word() {
        let cells: Vec<AtomicU64> = (0..8).map(|_| AtomicU64::new(0)).collect();
        let slots = wrapped_slots(&cells);
        let env = Env { slots: SlotsPtr(&slots), ..Env::standalone(true) };
        let options = relax_session::Options::default();
        for (tail, full) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut f = counted_caller(tail);
            if full {
                f.set_full(true);
                f.blocks.set_count(0, -1.0);
            }
            let branch = if tail { BR } else { BLR };
            let legacy = compile(&options, &f, &env).unwrap();
            assert!(legacy.relocs.iter().any(|r| r.target == Reloc::Body(3)));
            let wl = words(&legacy.code[..legacy.text_len as usize]);
            assert!(find(&wl, &[0xF940_0210, branch]).is_some(), "legacy: ldr x16, [x16]; b(l)r x16 (tail {tail})");
            for sync in SYNCS {
                let imm = compile_dispatch(&options, &f, &env, None, Dispatch::Immutable(sync)).unwrap();
                assert!(imm.relocs.iter().all(canonical), "{:?}", imm.relocs);
                assert!(!imm.relocs.iter().any(|r| r.target == Reloc::Call(3)), "the counted site bypasses the thunk");
                let w = words(&imm.code[..imm.text_len as usize]);
                assert!(find(&w, &[0xF940_0210]).is_none(), "no plain load of the body word");
                let rx = receiver(sync, branch);
                let k = find(&w, &rx).unwrap_or_else(|| panic!("the receiver ({sync:?}, tail {tail}): {w:08x?}"));
                let ldr = w[k - 1];
                assert_eq!(ldr & 0xFF00_001F, ldr_lit(17, 0), "ldr x17, <literal>");
                let lit = (k - 1) as u32 * 4 + ((ldr >> 5) & 0x7_FFFF) * 4;
                assert!(imm.relocs.iter().any(|r| r.at == lit && r.kind == RelocKind::Pool64 && r.target == Reloc::Body(3)), "the literal is slot 3's body word");
                #[cfg(target_arch = "aarch64")]
                {
                    use std::sync::atomic::Ordering;
                    extern "C" fn plus_ten(a: u64) -> u64 {
                        a + 10
                    }
                    extern "C" fn times_three(a: u64) -> u64 {
                        a * 3
                    }
                    let mut code = imm.code.clone();
                    crate::rir::link(&mut code, 0, &imm.relocs, &|r| env.reloc_value(r)).unwrap();
                    let body = &cells[7];
                    assert_eq!(slots.body(3), body as *const AtomicU64 as u64);
                    body.store(plus_ten as *const () as u64, Ordering::Release);
                    let c = crate::exec::Code::new(&code).unwrap();
                    let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(c.ptr()) };
                    let extra = u64::from(!tail);
                    assert_eq!(run(5), 15 + extra);
                    body.store(times_three as *const () as u64, Ordering::Release);
                    assert_eq!(run(5), 15 + extra);
                    assert_eq!(run(7), 21 + extra, "the new target, the same text");
                    assert_eq!(c.bytes(), &code[..]);
                }
            }
        }
    }

    #[test]
    fn immutable_abi_refuses_coverage_probes() {
        for baseline in [false, true] {
            let mut f = Func::new("probe".into(), 0);
            f.set_baseline(baseline);
            f.push_ret(Cls::I);
            let r = f.vreg(Cls::I);
            let cov = f.ops.new_coverage(0x7700_0000_0010, 4, Sym::new(0));
            block(&mut f, vec![Inst::Coverage(cov), Inst::Iconst(r, 1)], Term::Ret1(r));
            f.verify().unwrap();
            let options = relax_session::Options::default();
            let env = Env::standalone(true);
            let legacy = compile(&options, &f, &env).unwrap();
            assert!(legacy.relocs.iter().any(|r| matches!(r.kind, RelocKind::A64CoverageBit { .. })), "legacy keeps its probe (baseline {baseline})");
            for sync in SYNCS {
                let e = compile_dispatch(&options, &f, &env, None, Dispatch::Immutable(sync)).err().expect("refused");
                assert!(e.contains("coverage probe"), "{e}");
            }
        }
    }

    /// Calls `thunk` with every argument register and an indirect result (x8): the target sees
    /// them as the caller set them, and returns through the caller's lr.
    #[cfg(target_arch = "aarch64")]
    mod run {
        #[repr(C)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub struct Wide(pub [u64; 4]);

        pub type Probe = extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, f64, f64, f64, f64, f64, f64, f64, f64) -> Wide;

        pub const XS: [u64; 8] = [0x0101_0101_0101_0101, 2, 0x8000_0000_0000_0003, 4, 0xdead_beef, 6, 7, u64::MAX];
        pub const DS: [f64; 8] = [0.5, -1.25, 3.0, 1e300, -0.0, 7.75, 1.0 / 3.0, -2.5e-300];

        fn fold(salt: u64, xs: [u64; 8], ds: [f64; 8]) -> Wide {
            let xh = xs.iter().enumerate().fold(salt, |h, (k, x)| h.rotate_left(9) ^ x.wrapping_mul(k as u64 * 2 + 1));
            let dh = ds.iter().enumerate().fold(salt, |h, (k, d)| h.rotate_left(13) ^ d.to_bits().wrapping_add(k as u64));
            Wide([xh, dh, salt, xs.iter().fold(0, |a, x| a.wrapping_add(*x))])
        }

        #[allow(clippy::too_many_arguments)]
        pub extern "C" fn probe_a(x0: u64, x1: u64, x2: u64, x3: u64, x4: u64, x5: u64, x6: u64, x7: u64, d0: f64, d1: f64, d2: f64, d3: f64, d4: f64, d5: f64, d6: f64, d7: f64) -> Wide {
            fold(0xA, [x0, x1, x2, x3, x4, x5, x6, x7], [d0, d1, d2, d3, d4, d5, d6, d7])
        }

        #[allow(clippy::too_many_arguments)]
        pub extern "C" fn probe_b(x0: u64, x1: u64, x2: u64, x3: u64, x4: u64, x5: u64, x6: u64, x7: u64, d0: f64, d1: f64, d2: f64, d3: f64, d4: f64, d5: f64, d6: f64, d7: f64) -> Wide {
            fold(0xB, [x0, x1, x2, x3, x4, x5, x6, x7], [d0, d1, d2, d3, d4, d5, d6, d7])
        }

        pub fn call(f: Probe) -> Wide {
            let (x, d) = (XS, DS);
            f(x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7], d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7])
        }

        pub fn via(thunk: *const u8) -> Wide {
            call(unsafe { std::mem::transmute::<*const u8, Probe>(thunk) })
        }
    }

    /// A `Pool` thunk on a heap word: arguments, x8 and lr reach the target, and a release store of
    /// the word retargets it with no write to the thunk's text.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn immutable_thunk_runs_and_retargets_through_its_word() {
        use std::sync::atomic::Ordering;
        for sync in SYNCS {
            let cell = Box::new(AtomicU64::new(0));
            let (thunk, relocs) = immutable_thunk(Reloc::Slot(5), DispatchForm::Pool, sync);
            let mut code = thunk.to_vec();
            crate::rir::link(&mut code, 0, &relocs, &|r| {
                assert_eq!(r, Reloc::Slot(5));
                &*cell as *const AtomicU64 as u64
            })
            .unwrap();
            cell.store(run::probe_a as *const () as u64, Ordering::Release);
            let c = crate::exec::Code::new(&code).unwrap();
            assert_eq!(run::via(c.ptr()), run::call(run::probe_a), "{sync:?}");
            cell.store(run::probe_b as *const () as u64, Ordering::Release);
            assert_eq!(run::via(c.ptr()), run::call(run::probe_b), "{sync:?}: retargeted");
            assert_eq!(c.bytes(), &code[..], "the thunk's text never changes");
        }
    }

    /// The pool thunk's words, its head and the two shared receivers, word for word: a zero target
    /// traps before anything else, no instruction sets the flags or writes a register but x16 and
    /// x17, and the spill keeps sp 16-aligned.
    #[test]
    fn pool_thunk_and_receivers_are_exact() {
        let (at, receiver, word) = (0x1000u64, 0x1100u64, 0x8877_6655_4433_2210u64);
        let mut thunk = [0xAAu8; THUNK_SIZE + 4];
        assert!(write_receiver_thunk(at, word, receiver, &mut thunk));
        assert_eq!(thunk[THUNK_SIZE..], [0xAA; 4], "THUNK_SIZE bytes written");
        let w = words(&thunk[..THUNK_SIZE]);
        assert_eq!(w[..6], [THUNK_HEAD_TABLE, ldr_lit(17, 5), LDAR, 0x1400_0000 | (0x100 - 12) / 4, UDF, UDF]);
        assert_eq!(thunk[24..32], word.to_le_bytes());
        assert!(is_thunk_head(w[0]) && is_thunk_head(thunk_head(at, at + 0x40)));
        assert!(!is_thunk_head(ldr_lit(17, 5)) && !is_thunk_head(ADRP) && !is_thunk_head(UDF));
        assert!(write_receiver_thunk(at, word, at + 12 + (128 << 20) - 4, &mut thunk), "the farthest receiver in reach");
        assert!(!write_receiver_thunk(at, word, at + 12 + (128 << 20), &mut thunk), "a receiver out of reach");
        assert_eq!(words(&isb_receiver()), [CBNZ, UDF, ISB_SY, BR]);
        assert!(AppleEpochReceiver::new(4096, 32, 0).is_none() && AppleEpochReceiver::new(1, 36, 0).is_none());
        let epoch = 0x1122_3344_5566_7788u64;
        let r = AppleEpochReceiver::new(0x105, 32, epoch).unwrap();
        assert_eq!(words(r.code()), [
            0xB400_0290, // cbz x16, trap
            0xD53B_D071, // mrs x17, tpidrro_el0
            0x927D_F231, // and x17, x17, #~7
            0xF940_0231 | 0x105 << 10, // ldr x17, [x17, #key * 8]
            0xB400_01D1, // cbz x17, unblocked
            0xA9BF_47F0, // stp x16, x17, [sp, #-16]!
            0x5800_0210, // ldr x16, <the epoch's address>
            0xF940_0210, // ldr x16, [x16]
            0xF940_1231, // ldr x17, [x17, #32]
            0xCA10_0231, // eor x17, x17, x16
            0xB500_0071, // cbnz x17, miss
            0xA8C1_47F0, // ldp x16, x17, [sp], #16
            BR,
            ISB_SY,      // miss:
            0xF940_07F1, // ldr x17, [sp, #8]
            0xF900_1230, // str x16, [x17, #32]
            0xA8C1_47F0, // ldp x16, x17, [sp], #16
            BR,
            ISB_SY,      // unblocked:
            BR,
            UDF,         // trap:
            UDF,
            epoch as u32,
            (epoch >> 32) as u32,
        ]);
    }

    /// Runs `thunk` (offset 0 of the code) with x0-x15, x19-x28, q0-q31 and the flags all set:
    /// the target its word names records them, and sp, as it is entered.
    #[cfg(target_arch = "aarch64")]
    mod regs {
        use super::*;

        #[repr(C, align(16))]
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub struct Regs {
            pub x: [u64; 32],
            pub q: [u64; 64],
            pub nzcv: u64,
            pub sp: u64,
        }

        #[repr(C, align(16))]
        pub struct Ctx {
            pub input: Regs,
            pub output: Regs,
            pub thunk: u64,
        }

        impl Ctx {
            pub fn new() -> Box<Ctx> {
                let regs = Regs { x: [0; 32], q: [0; 64], nzcv: 0, sp: 0 };
                Box::new(Ctx { input: regs, output: regs, thunk: 0 })
            }
        }

        const REGS: i32 = std::mem::size_of::<Regs>() as i32;
        const Q: i32 = 256;
        const NZCV: i32 = Q + 512;

        fn q_pair(a: &mut Asm, load: bool, k: u8, n: u8, off: i32) {
            a.e(if load { 0xAD40_0000 } else { 0xAD00_0000 } | (((off / 16) as u32) & 0x7f) << 15 | ((k + 1) as u32) << 10 | (n as u32) << 5 | k as u32);
        }

        fn x_pairs(a: &mut Asm, load: bool, base: u8, off: i32) {
            for k in (0..16).step_by(2).chain((19..29).step_by(2)) {
                if load { a.ldp(false, k, k + 1, base, off + 8 * k as i32) } else { a.stp(false, k, k + 1, base, off + 8 * k as i32) }
            }
        }

        /// `drive(ctx)`: sets the registers `ctx.input` holds, calls `ctx.thunk`, restores its own.
        pub fn driver() -> Vec<u8> {
            let mut a = Asm { w: Vec::new(), flags: None };
            a.stp_pre(FP, LR, SP, -16);
            a.mov_sp(FP, SP);
            a.sub_imm(SP, SP, 144);
            for k in 0..5u8 {
                a.stp(false, 19 + 2 * k, 20 + 2 * k, SP, 16 * k as i32);
            }
            for k in 0..4u8 {
                a.stp(true, 8 + 2 * k, 9 + 2 * k, SP, 80 + 16 * k as i32);
            }
            a.mov(IP0, 0);
            a.mov_sp(IP1, SP);
            a.ldst(STRX, 8, IP1, IP0, (NZCV + 8) as i64);
            a.ldst(LDRX, 8, IP1, IP0, NZCV as i64);
            a.e(0xD51B_4200 | IP1 as u32); // msr nzcv, x17
            a.add_imm(IP1, IP0, Q as u32);
            for k in (0..32).step_by(2) {
                q_pair(&mut a, true, k, IP1, 16 * k as i32);
            }
            x_pairs(&mut a, true, IP0, 0);
            a.ldst(LDRX, 8, IP1, IP0, (2 * REGS) as i64);
            a.blr(IP1);
            for k in 0..5u8 {
                a.ldp(false, 19 + 2 * k, 20 + 2 * k, SP, 16 * k as i32);
            }
            for k in 0..4u8 {
                a.ldp(true, 8 + 2 * k, 9 + 2 * k, SP, 80 + 16 * k as i32);
            }
            a.mov_sp(SP, FP);
            a.ldp_post(FP, LR, SP, 16);
            a.ret();
            words_to_bytes(&a.w)
        }

        /// The target: records every register, the flags and sp in `*output`, returns.
        pub fn capture(output: u64) -> Vec<u8> {
            let mut a = Asm { w: Vec::new(), flags: None };
            let lit = a.pos();
            a.e(0x5800_0000 | IP0 as u32);
            x_pairs(&mut a, false, IP0, 0);
            a.e(0xD53B_4200 | IP1 as u32); // mrs x17, nzcv
            a.ldst(STRX, 8, IP1, IP0, NZCV as i64);
            a.mov_sp(IP1, SP);
            a.ldst(STRX, 8, IP1, IP0, (NZCV + 8) as i64);
            a.add_imm(IP0, IP0, Q as u32);
            for k in (0..32).step_by(2) {
                q_pair(&mut a, false, k, IP0, 16 * k as i32);
            }
            a.ret();
            if a.pos() % 2 != 0 {
                a.udf();
            }
            let at = a.pos();
            a.w[lit] |= ((at - lit) as u32) << 5;
            a.e(output as u32);
            a.e((output >> 32) as u32);
            words_to_bytes(&a.w)
        }

        /// A thunk at 0 to `receiver`, the receiver, the driver and the target, with the body word
        /// `cell` set to the target: (code, driver offset).
        pub fn link(receiver: &[u8], ctx: &Ctx, cell: &AtomicU64) -> (crate::exec::Code, usize) {
            let mut blob = vec![0u8; THUNK_SIZE];
            assert!(write_receiver_thunk(0, cell as *const AtomicU64 as u64, THUNK_SIZE as u64, &mut blob));
            blob.extend_from_slice(receiver);
            blob.resize(blob.len().next_multiple_of(16), 0);
            let drive = blob.len();
            blob.extend_from_slice(&driver());
            blob.resize(blob.len().next_multiple_of(16), 0);
            let target = blob.len();
            blob.extend_from_slice(&capture(&ctx.output as *const Regs as u64));
            let code = crate::exec::Code::new(&blob).unwrap();
            cell.store(code.ptr() as u64 + target as u64, std::sync::atomic::Ordering::Release);
            (code, drive)
        }

        /// One call through the thunk with registers seeded by `salt` and flags `nzcv`: every
        /// register the thunk does not own reaches the target as set, and sp too.
        pub fn check(code: &crate::exec::Code, drive: usize, ctx: &mut Ctx, salt: u64, nzcv: u64) {
            for (k, x) in ctx.input.x.iter_mut().enumerate() {
                *x = (salt ^ k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            }
            for (k, q) in ctx.input.q.iter_mut().enumerate() {
                *q = (salt.rotate_left(17) ^ k as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
            }
            ctx.input.nzcv = nzcv;
            ctx.output = Regs { x: [0; 32], q: [0; 64], nzcv: 0, sp: 1 };
            ctx.thunk = code.ptr() as u64;
            let f: extern "C" fn(*mut Ctx) = unsafe { std::mem::transmute(code.ptr() as usize + drive) };
            f(ctx);
            let (i, o) = (&ctx.input, &ctx.output);
            for k in (0..16).chain(19..29) {
                assert_eq!(o.x[k], i.x[k], "x{k}");
            }
            assert_eq!(o.q, i.q, "v0-v31");
            assert_eq!(o.nzcv, nzcv, "the flags");
            assert_eq!(o.sp, i.sp, "sp as the caller left it");
        }
    }

    /// A pool thunk through the receiver that needs nothing of the OS: every register but x16 and
    /// x17, the flags and sp reach the target as the caller left them.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn isb_receiver_keeps_every_register_and_the_flags() {
        let mut ctx = regs::Ctx::new();
        let cell = AtomicU64::new(0);
        let (code, drive) = regs::link(&isb_receiver(), &ctx, &cell);
        for (salt, nzcv) in [(1, 0), (2, 0xF000_0000), (3, 0x6000_0000)] {
            regs::check(&code, drive, &mut ctx, salt, nzcv);
        }
    }

    /// The epoch receiver on native Apple threads: a thread's first call after an epoch runs the
    /// `isb` and records the epoch in its block (one store), every later call branches without a
    /// store (its block is read-only meanwhile, so a store would fault), each thread keeps its own
    /// record, a thread without a block synchronises every time, and no call changes a register
    /// but x16 and x17, the flags or sp.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn apple_epoch_receiver_synchronises_once_per_thread_and_epoch() {
        use std::ffi::c_void;
        use std::sync::atomic::Ordering;
        extern "C" {
            fn pthread_key_create(key: *mut u64, dtor: usize) -> i32;
            fn pthread_key_delete(key: u64) -> i32;
            fn pthread_setspecific(key: u64, value: u64) -> i32;
            fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
            fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
            fn munmap(addr: *mut c_void, len: usize) -> i32;
        }
        const SLOT: u32 = 32;
        const PAGE: usize = 16384;
        let mut key = 0;
        // SAFETY: the test owns this fresh key until every thread has cleared it.
        assert_eq!(unsafe { pthread_key_create(&mut key, 0) }, 0);
        let epoch = Box::new(AtomicU64::new(1));
        let receiver = AppleEpochReceiver::new(key, SLOT, &*epoch as *const AtomicU64 as u64).unwrap();
        let ctx = regs::Ctx::new();
        let cell = AtomicU64::new(0);
        let (code, drive) = regs::link(receiver.code(), &ctx, &cell);
        let (code_at, ctx_at, epoch_at) = (&code as *const crate::exec::Code as usize, &*ctx as *const regs::Ctx as usize, &*epoch as *const AtomicU64 as usize);
        // SAFETY: one thread at a time calls, with the context it owns then.
        let call = move |salt: u64, nzcv: u64| unsafe {
            regs::check(&*(code_at as *const crate::exec::Code), drive, &mut *(ctx_at as *mut regs::Ctx), salt, nzcv)
        };
        let now = move || unsafe { (*(epoch_at as *const AtomicU64)).load(Ordering::Acquire) };
        let block = |seen: u64| -> usize {
            // SAFETY: a private page for one thread's block, unmapped by its owner.
            let p = unsafe { mmap(std::ptr::null_mut(), PAGE, 3, 0x1002, -1, 0) } as usize;
            assert!(p != 0 && p != usize::MAX);
            unsafe { ((p + SLOT as usize) as *mut u64).write(seen) };
            p
        };
        // SAFETY: the block page stays mapped while its owner reads it.
        let recorded = |b: usize| unsafe { ((b + SLOT as usize) as *const u64).read_volatile() };
        let read_only = |b: usize, ro: bool| assert_eq!(unsafe { mprotect(b as *mut c_void, PAGE, if ro { 1 } else { 3 }) }, 0);
        // A thread's first call in an epoch synchronises and records it; later ones store nothing.
        let rounds = move |b: usize, salt: u64| {
            assert_ne!(recorded(b), now());
            call(salt, 0x2000_0000);
            assert_eq!(recorded(b), now(), "the miss records the epoch it read");
            read_only(b, true);
            for k in 0..3 {
                call(salt + k, 0x9000_0000);
            }
            read_only(b, false);
        };
        let main = block(0);
        assert_eq!(unsafe { pthread_setspecific(key, main as u64) }, 0);
        rounds(main, 10);
        epoch.store(2, Ordering::Release);
        rounds(main, 20);
        std::thread::scope(|s| {
            s.spawn(move || {
                let mine = block(1);
                assert_eq!(unsafe { pthread_setspecific(key, mine as u64) }, 0);
                rounds(mine, 30);
                assert_eq!(unsafe { pthread_setspecific(key, 0) }, 0);
                assert_eq!(unsafe { munmap(mine as *mut c_void, PAGE) }, 0);
            }).join().unwrap();
        });
        assert_eq!(recorded(main), 2, "another thread's record is its own");
        read_only(main, true);
        call(40, 0x4000_0000);
        read_only(main, false);
        // A thread without a block takes the isb on every call.
        assert_eq!(unsafe { pthread_setspecific(key, 0) }, 0);
        for k in 0..3 {
            call(50 + k, 0xF000_0000);
        }
        assert_eq!(unsafe { munmap(main as *mut c_void, PAGE) }, 0);
        assert_eq!(unsafe { pthread_key_delete(key) }, 0);
    }

    /// A `Page` thunk (`write_immutable_thunk`) whose word sits one page after it in the same
    /// mapping (the page delta and offset do not depend on where the page-aligned mapping lands).
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn immutable_thunk_page_form_runs() {
        for sync in SYNCS {
            let at_cell = 0x1008usize;
            let mut blob = vec![0u8; at_cell + 8];
            assert_eq!(write_immutable_thunk(0, at_cell as u64, &mut blob, sync), DispatchForm::Page);
            blob[at_cell..].copy_from_slice(&(run::probe_a as *const () as u64).to_le_bytes());
            let c = crate::exec::Code::new(&blob).unwrap();
            assert_eq!(c.ptr() as usize & 0xfff, 0);
            assert_eq!(run::via(c.ptr()), run::call(run::probe_a), "{sync:?}");
        }
    }

    /// The writer publishes fresh code (written, cache maintained, then a release store of the
    /// cell) while a reader keeps calling the thunk: every call runs one whole published version,
    /// in publication order, and the reader ends on the last.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn a_running_reader_sees_each_publication_whole() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const N: u32 = 96;
        let fresh = |k: u32| crate::exec::Code::new(&words_to_bytes(&[0xD280_0000 | k << 5, 0xD65F_03C0])).unwrap();
        let cell = std::sync::Arc::new(AtomicU64::new(0));
        let mut kept = vec![fresh(0)];
        cell.store(kept[0].ptr() as u64, Ordering::Release);
        let (glue, relocs) = immutable_thunk(Reloc::Slot(1), DispatchForm::Pool, ReceiverSync::Isb);
        let mut code = glue.to_vec();
        crate::rir::link(&mut code, 0, &relocs, &|_| std::sync::Arc::as_ptr(&cell) as u64).unwrap();
        let thunk = std::sync::Arc::new(crate::exec::Code::new(&code).unwrap());
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let reader = {
            let (thunk, done) = (thunk.clone(), done.clone());
            std::thread::spawn(move || {
                let run: extern "C" fn() -> u64 = unsafe { std::mem::transmute(thunk.ptr()) };
                let (mut last, mut calls) = (0u64, 0u64);
                loop {
                    let finished = done.load(Ordering::Acquire);
                    let v = run();
                    assert!(v >= last && v <= u64::from(N), "version {v} after {last}");
                    last = v;
                    calls += 1;
                    if finished {
                        return (last, calls);
                    }
                }
            })
        };
        for k in 1..=N {
            let c = fresh(k);
            cell.store(c.ptr() as u64, Ordering::Release);
            kept.push(c);
        }
        done.store(true, Ordering::Release);
        let (last, calls) = reader.join().unwrap();
        assert_eq!(last, u64::from(N), "the reader ends on the last publication ({calls} calls)");
        assert_eq!(thunk.bytes(), &code[..]);
    }

    /// Every instruction of the glue writes x16 or x17, except the wrapper's call of its slow path,
    /// which saves and restores fp and lr around `blr x17`.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn dispatch_glue_writes_only_the_veneer_registers() {
        let mut glue = vec![immutable_veneer(Reloc::Call(1)), immutable_veneer(Reloc::Sym(Sym::new(4)))];
        for form in [DispatchForm::Page, DispatchForm::Pool] {
            for sync in SYNCS {
                let (thunk, relocs) = immutable_thunk(Reloc::Body(6), form, sync);
                glue.push((thunk.to_vec(), relocs));
                glue.push(immutable_entry_thunk(0x0003_0405, 0x40, form, sync));
            }
        }
        for (code, relocs) in &glue {
            let lits: Vec<u32> = relocs.iter().filter(|r| r.kind == RelocKind::Pool64).map(|r| r.at).collect();
            let insns: Vec<_> = crate::asm::dis_arm64::decode(code, 0).into_iter().filter(|i| !lits.iter().any(|&l| (l..l + 8).contains(&i.off))).collect();
            let text: Vec<String> = insns.iter().map(|i| i.text()).collect();
            let mut frame = Vec::new();
            for (k, i) in insns.iter().enumerate() {
                let first = i.ops.split(',').next().unwrap_or("").trim();
                match i.mnem.as_str() {
                    "udf" | "isb" | "br" | "cbnz" | "cbz" | "strb" => {}
                    "stp" | "blr" | "ldp" => frame.push(k),
                    "adrp" | "add" | "and" | "ldr" | "ldar" | "mrs" | "mov" | "movz" | "movk" | "orr" => {
                        assert!(first == "x16" || first == "x17", "{} writes {first}: {text:?}", i.text());
                    }
                    m => panic!("{m} is no dispatch glue instruction: {text:?}"),
                }
            }
            if !frame.is_empty() {
                let [s, b, l] = frame[..] else { panic!("one slow-path frame: {text:?}") };
                assert_eq!((text[s].as_str(), text[l].as_str()), ("stp x29, x30, [sp, #-16]!", "ldp x29, x30, [sp], #16"));
                assert_eq!(text[b], "blr x17");
                assert_eq!(l, b + 1);
                assert_eq!(b, s + 2, "stp; ldr x17, <slow path>; blr x17; ldp");
            }
        }
    }
}
