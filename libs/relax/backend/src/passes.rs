//! The target-independent RIR passes every optimising tier runs, Relax's baseline/O1 and Splash
//! kernels alike: constant folding and copy propagation ([`simplify`]), local CSE, dead code,
//! jump threading, scalar replacement of stack slots ([`sroa`]), loop-invariant code motion
//! ([`licm`]), constant sinking, block layout ([`relayout`]), address modes and loop rotation.
//! Relax's O3 passes (relax-codegen) build on them.

use relax_base::fxhash::HashMap as FxHashMap;
use crate::bitops::{ext, vector_byte_masks};
use crate::bitset_simd::*;
use crate::analysis::{self, DenseVRegMap, FuncAnalysis, PassMut, PredGraph};
pub use crate::dom::DomNumbers as DomTree;
use crate::dom::relayout_order;
use crate::regalloc::{for_defs, for_uses, reachable, reachable_into, scratch_ready, term_uses, uses_defs};
use crate::rir::*;
use crate::stats::{opt_off, pass_clock, pass_time};

/// RELAX_OPT=-ifconv: no if-conversion (bisection).
pub fn if_conv_on(options: &relax_session::Options) -> bool {
    !options.opt.iter().any(|p| p == "-ifconv")
}

/// RELAX_OPT=-thread: no jump threading over known values (bisection).
pub fn thread_on(options: &relax_session::Options) -> bool {
    !options.opt.iter().any(|p| p == "-thread")
}

pub fn map_inst(ops: &mut OpPool, x: &Inst, m: &dyn Fn(VReg) -> VReg, slot_base: u32) -> Inst {
    let mut out = x.clone();
    out.vregs_mut(ops, |v| *v = m(*v));
    if let Inst::SlotAddr(_, s) = &mut out {
        *s += slot_base;
    }
    out
}

// ------------------------------------------------------------ folding

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum K {
    I(i64),
    F(u64, bool),
    /// a symbol's value + offset (an address the embedder relocates)
    A(Sym),
}

/// What the embedder says about `n` bytes at a constant address in immutable data
/// (`RoReader`): their value, a pointer (the 8 bytes hold symbol + offset), or "do not fold"
/// (not immutable, or bytes whose meaning the embedder cannot vouch for across runs).
pub enum RoRead {
    /// the bytes, little-endian, zero-extended to 64 bits
    Bytes(u64),
    Ptr(Sym),
    /// For a zero-size query only: this many bytes starting at the symbol are immutable.
    /// Unlike a scalar read this does not require classifying pointer words or padding.
    Range(u64),
    /// For a `FN_QUERY` only: the symbol is function slot `.0`'s permanent callable address (what
    /// a fn pointer stored in data holds), so a call through it is a call of that slot
    Fn(u32),
    No,
}

/// Loads at constant addresses fold through this (None: no load folding).
/// A query with n = 0 asks for an immutable extent (Range), without reading any bytes.
/// `ctx` names the embedder state the symbols belong to (the JIT unit the function is built
/// for): a process can hold more than one unit (the proc-macro world next to the program), and
/// a symbol id read against another unit's tables names another object.
#[derive(Clone, Copy, Debug)]
pub struct RoReader {
    pub read: fn(usize, Sym, u32) -> RoRead,
    pub ctx: usize,
}

impl RoReader {
    pub fn new(read: fn(usize, Sym, u32) -> RoRead, ctx: usize) -> RoReader {
        RoReader { read, ctx }
    }

    /// `n` bytes at symbol + offset (n = 0: the immutable extent).
    pub fn read(&self, s: Sym, n: u32) -> RoRead {
        (self.read)(self.ctx, s, n)
    }

    /// The function slot whose callable address `s` is (`RoRead::Fn`), if it is one.
    pub fn fn_slot(&self, s: Sym) -> Option<u32> {
        match (self.read)(self.ctx, s, FN_QUERY) {
            RoRead::Fn(id) => Some(id),
            _ => None,
        }
    }
}

/// `RoReader::read`'s query of a symbol's function (`RoReader::fn_slot`): no byte count.
pub const FN_QUERY: u32 = u32::MAX;

/// `IBit` on a constant (the semantics every backend implements).
pub fn bit_op(o: BitOp, x: u64) -> u64 {
    match o {
        BitOp::Popcnt => x.count_ones() as u64,
        BitOp::Clz => x.leading_zeros() as u64,
        BitOp::Ctz => x.trailing_zeros() as u64,
        BitOp::Bswap => x.swap_bytes(),
        BitOp::Rev => x.reverse_bits(),
    }
}

/// Rotate left within the type's width (8, 16, 32 or 64 bits; the count mod the width): the low
/// `bits` of the result, upper bits zero (callers re-extend to the type's canonical form). Every
/// backend and the interpreter implement this, whatever the signedness.
pub fn rotl(bits: u8, a: u64, b: u64) -> u64 {
    let w = (bits as u32).clamp(1, 64);
    if w == 64 {
        return a.rotate_left((b & 63) as u32);
    }
    let mask = (1u64 << w) - 1;
    let (x, k) = (a & mask, (b % w as u64) as u32);
    if k == 0 { x } else { ((x << k) | (x >> (w - k))) & mask }
}

/// IOp::Crc32B/H/W/X and Crc32CB/H/W/X (the semantics every backend implements): the low `bits`
/// (8, 16, 32 or 64) of `data` folded bit by bit, least significant first, into the 32-bit crc in
/// the low bits of `crc` with the reflected IEEE polynomial (0xEDB88320), or Castagnoli's
/// (0x82F63B78) for `castagnoli`; no inversions. The result is the u32.
pub fn crc32(bits: u8, castagnoli: bool, crc: u64, data: u64) -> u64 {
    let poly = if castagnoli { 0x82F6_3B78 } else { 0xEDB8_8320u32 };
    let mut r = crc as u32;
    for i in 0..bits.min(64) as u32 {
        r ^= ((data >> i) & 1) as u32;
        r = (r >> 1) ^ (poly & 0u32.wrapping_sub(r & 1));
    }
    r as u64
}

pub fn fold_ibin(op: IOp, it: IntTy, a: i64, b: i64) -> Option<i64> {
    let r = match op {
        IOp::Crc32B | IOp::Crc32H | IOp::Crc32W | IOp::Crc32X | IOp::Crc32CB | IOp::Crc32CH | IOp::Crc32CW | IOp::Crc32CX => {
            let (bits, castagnoli) = op.crc32()?;
            crc32(bits, castagnoli, a as u64, b as u64) as i64
        }
        IOp::Add => a.wrapping_add(b),
        IOp::Sub => a.wrapping_sub(b),
        IOp::Mul => a.wrapping_mul(b),
        IOp::And => a & b,
        IOp::Or => a | b,
        IOp::Xor => a ^ b,
        IOp::Shl => a.wrapping_shl((b & 63) as u32),
        IOp::Shr => {
            if it.signed {
                a.wrapping_shr((b & 63) as u32)
            } else {
                ((a as u64) >> (b & 63)) as i64
            }
        }
        IOp::Rotl => rotl(it.bits, a as u64, b as u64) as i64,
        IOp::Bzhi => {
            let n = (b & 63) as u32;
            if n == 0 {
                0
            } else {
                a & (u64::MAX >> (64 - n)) as i64
            }
        }
        IOp::MulHi => {
            if it.signed {
                ((a as i128 * b as i128) >> 64) as i64
            } else {
                ((a as u64 as u128 * b as u64 as u128) >> 64) as i64
            }
        }
        IOp::Div | IOp::Rem => {
            if b == 0 || (it.signed && b == -1) {
                return None;
            }
            if it.signed {
                if op == IOp::Div {
                    a / b
                } else {
                    a % b
                }
            } else if op == IOp::Div {
                ((a as u64) / (b as u64)) as i64
            } else {
                ((a as u64) % (b as u64)) as i64
            }
        }
    };
    Some(ext(r, it))
}

pub fn cmp_i(c: Cond, signed: bool, a: i64, b: i64) -> bool {
    if signed {
        match c {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => a < b,
            Cond::Le => a <= b,
            Cond::Gt => a > b,
            Cond::Ge => a >= b,
        }
    } else {
        let (a, b) = (a as u64, b as u64);
        match c {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => a < b,
            Cond::Le => a <= b,
            Cond::Gt => a > b,
            Cond::Ge => a >= b,
        }
    }
}

pub fn fval(bits: u64, w: bool) -> f64 {
    if w {
        f64::from_bits(bits)
    } else {
        f32::from_bits(bits as u32) as f64
    }
}

pub fn fold_fbin(op: FOp, w: bool, a: u64, b: u64) -> u64 {
    // min/max of equal operands (`0.0` and `-0.0`): what the back end's instruction gives, never
    // the choice of the compiler that built this one -- x64's general form gives b (minsd a, b:
    // x64.rs), AArch64's fminnm orders -0.0 below 0.0 -- so a folded min/max answers as the
    // same one run does (Rust leaves the sign unspecified; the tiers must not differ)
    if matches!(op, FOp::Min | FOp::Max) && fval(a, w) == fval(b, w) {
        return if cfg!(target_arch = "aarch64") { if op == FOp::Min { a | b } else { a & b } } else { b };
    }
    // select forms return an operand's exact bits
    if op == FOp::MinLt || op == FOp::MaxGt {
        let (x, y) = (fval(a, w), fval(b, w));
        let pick_a = if op == FOp::MinLt { x < y } else { x > y };
        return if pick_a { a } else { b };
    }
    if w {
        let (x, y) = (f64::from_bits(a), f64::from_bits(b));
        let r = match op {
            FOp::Add => x + y,
            FOp::Sub => x - y,
            FOp::Mul => x * y,
            FOp::Div => x / y,
            FOp::Min => x.min(y),
            FOp::Max => x.max(y),
            FOp::MinLt | FOp::MaxGt => 0.0,
        };
        r.to_bits()
    } else {
        let (x, y) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
        let r = match op {
            FOp::Add => x + y,
            FOp::Sub => x - y,
            FOp::Mul => x * y,
            FOp::Div => x / y,
            FOp::Min => x.min(y),
            FOp::Max => x.max(y),
            FOp::MinLt | FOp::MaxGt => 0.0,
        };
        r.to_bits() as u64
    }
}

pub fn fold_fun(op: FUn, w: bool, a: u64) -> u64 {
    if w {
        let x = f64::from_bits(a);
        let r = match op {
            FUn::Neg => -x,
            FUn::Abs => x.abs(),
            FUn::Sqrt => x.sqrt(),
            FUn::Floor => x.floor(),
            FUn::Ceil => x.ceil(),
            FUn::Trunc => x.trunc(),
            FUn::RoundEven => x.round_ties_even(),
            FUn::RoundAway => x.round(),
        };
        r.to_bits()
    } else {
        let x = f32::from_bits(a as u32);
        let r = match op {
            FUn::Neg => -x,
            FUn::Abs => x.abs(),
            FUn::Sqrt => x.sqrt(),
            FUn::Floor => x.floor(),
            FUn::Ceil => x.ceil(),
            FUn::Trunc => x.trunc(),
            FUn::RoundEven => x.round_ties_even(),
            FUn::RoundAway => x.round(),
        };
        r.to_bits() as u64
    }
}

pub fn cmp_f(c: Cond, a: f64, b: f64) -> bool {
    match c {
        Cond::Eq => a == b,
        Cond::Ne => a != b,
        Cond::Lt => a < b,
        Cond::Le => a <= b,
        Cond::Gt => a > b,
        Cond::Ge => a >= b,
    }
}

pub fn f_to_int(x: f64, it: IntTy) -> i64 {
    let v = match (it.bits, it.signed) {
        (8, true) => x as i8 as i64,
        (8, false) => x as u8 as i64,
        (16, true) => x as i16 as i64,
        (16, false) => x as u16 as i64,
        (32, true) => x as i32 as i64,
        (32, false) => x as u32 as i64,
        (_, true) => x as i64,
        (_, false) => x as u64 as i64,
    };
    v
}

pub fn fold_conv(c: Conv, k: K) -> Option<K> {
    Some(match (c, k) {
        (Conv::IntToInt(it), K::I(v)) => K::I(ext(v, it)),
        (Conv::IntToF(from, w), K::I(v)) => {
            let x = if from.bits == 64 && !from.signed { (v as u64) as f64 } else { v as f64 };
            if w {
                K::F(x.to_bits(), true)
            } else {
                // single rounding to f32
                let y = if from.bits == 64 && !from.signed { (v as u64) as f32 } else { v as f32 };
                K::F(y.to_bits() as u64, false)
            }
        }
        (Conv::FToInt(w, it), K::F(b, _)) => K::I(f_to_int(fval(b, w), it)),
        (Conv::F32ToF64, K::F(b, _)) => K::F((f32::from_bits(b as u32) as f64).to_bits(), true),
        (Conv::F64ToF32, K::F(b, _)) => K::F((f64::from_bits(b) as f32).to_bits() as u64, false),
        (Conv::BitsToF(w), K::I(v)) => K::F(if w { v as u64 } else { v as u32 as u64 }, w),
        (Conv::FToBits(w), K::F(b, _)) => K::I(if w { b as i64 } else { b as u32 as i64 }),
        _ => return None,
    })
}

pub fn swap_cond(c: Cond) -> Cond {
    match c {
        Cond::Lt => Cond::Gt,
        Cond::Le => Cond::Ge,
        Cond::Gt => Cond::Lt,
        Cond::Ge => Cond::Le,
        x => x,
    }
}

// VX and VX3 (including SHA) only define their result. No scalar constant folding
// or lane-wise algebra applies to the SHA operations.
pub fn is_pure(i: &Inst) -> bool {
    !is_mem_effect(i) && !matches!(i, Inst::Coverage(_))
}

/// Expand trace effects only after the program's memory optimisations. The
/// atomic OR preserves simultaneous hits in different bits of the same word.
pub fn lower_coverage(f: &Func) -> Option<Func> {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Coverage(_)))) {
        return None;
    }
    let mut out = f.clone();
    for bi in 0..out.blocks.len() {
        let mut k = 0;
        while k < out.blocks.insts(bi).len() {
            let Inst::Coverage(cov) = out.blocks.insts(bi)[k] else {
                k += 1;
                continue;
            };
            let CoverageBit { word, mask, disabled } = out.ops.coverage(cov);
            let addr = out.vreg(Cls::I);
            let bits = out.vreg(Cls::I);
            let old = out.vreg(Cls::I);
            let gate_addr = out.vreg(Cls::I);
            let gate = out.vreg(Cls::I);
            let enabled = out.vreg(Cls::I);
            let active_bits = out.vreg(Cls::I);
            let mut b = out.blocks.at_mut(bi);
            let pos = b.pos().at(k);
            b.splice(k..=k, [
                Inst::Iconst(addr, word as i64),
                Inst::Iconst(bits, mask as i64),
                Inst::TlsAddr(gate_addr, disabled),
                Inst::Load(Mem::Int(8, false), gate, gate_addr, 0),
                Inst::INot(U64, enabled, gate),
                Inst::IBin(IOp::And, U64, active_bits, bits, enabled),
                Inst::AtomicRmw(RmwOp::Or, Mem::Int(8, false), AtomOrd::Relaxed, old, addr, active_bits),
            ], pos);
            k += 7;
        }
    }
    Some(out)
}

/// The summary a pass may use of the direct call at `blocks[bi].insts[k]` (`Func::call_summaries`)
/// or of the `asm!` block there (`asm_summary`). Unknown for anything else.
pub fn site_summary(f: &Func, bi: usize, k: usize) -> IpSummary {
    f.ops.as_call(&f.blocks.insts(bi)[k]).map_or(IpSummary::UNKNOWN, |c| callee_summary(f, c.callee))
}

fn callee_summary(f: &Func, callee: Callee) -> IpSummary {
    match callee {
        Callee::Asm(a) => asm_summary(f.ops.asm(a)),
        Callee::Fn(c) => f.call_summary(c),
        _ => IpSummary::UNKNOWN,
    }
}

/// What the passes may assume of a call of `asm!` block `a` (Reference [asm.options]). It never
/// unwinds (lowering refuses `may_unwind`). `nomem` and `readonly` write no memory, nor does an
/// audited block whose contract names no written input (`AsmMemContract`, checked against its
/// bytes): a caller's loads stand, and without an output to hand one back in, no pointer it is
/// given is kept. `pure` returns; with `nomem` its outputs are a function of its inputs, and
/// register arithmetic alone (`ASM_REGISTER_ONLY`) may run where the program would not run it.
/// Black_box's block holds no instruction and is opaque: nothing is known of it, nor of a
/// noreturn block. RELAX_OPT=-asmopt: nothing.
pub fn asm_summary(a: &AsmBlock) -> IpSummary {
    if a.code.is_empty() || a.opts & ASM_NORETURN != 0 || crate::stats::opt_env_off("-asmopt") {
        return IpSummary::UNKNOWN;
    }
    let mut flags = IP_VALID | IP_NOUNWIND;
    let nomem = a.opts & ASM_NOMEM != 0;
    if nomem || a.opts & ASM_READONLY != 0 || a.mem.present && a.mem.writes_mask == 0 {
        flags |= IP_READONLY;
    }
    if a.opts & ASM_PURE != 0 || a.mem.present && a.mem.bounded {
        flags |= IP_WILLRETURN;
    }
    if a.opts & ASM_PURE != 0 {
        if nomem {
            flags |= IP_PURE;
            if a.opts & ASM_REGISTER_ONLY != 0 && a.fixups.is_empty() {
                flags |= IP_SPECULATABLE;
            }
        }
    }
    let mut nocapture_mask = 0;
    if a.outs.is_empty() {
        if flags & IP_READONLY != 0 {
            nocapture_mask = u32::MAX;
        } else if a.mem.present {
            nocapture_mask = a.mem.nocapture_mask;
        }
    }
    IpSummary { flags, nocapture_mask, ..IpSummary::UNKNOWN }
}

/// The audited contract of the `asm!` call `i` and the call's inputs, when the passes may use it
/// (`asm_summary` knows the block).
fn asm_contract<'a>(ops: &'a OpPool, i: &'a Inst) -> Option<(&'a AsmMemContract, &'a [VReg])> {
    let Some(CallRef { callee: Callee::Asm(a), args, .. }) = ops.as_call(i) else { return None };
    let a = ops.asm(a);
    (a.mem.present && asm_summary(a).is_valid()).then_some((&a.mem, args))
}

/// Input `j` of an audited `asm!` call may be written through (beyond the masks: always).
fn asm_writes(c: &AsmMemContract, j: usize) -> bool {
    j >= 32 || c.writes_mask >> j & 1 != 0
}

/// The function may hold a call `site_summary` knows something of: summaries of its direct
/// callees, or an `asm!` block (`IrFeature::InlineAsm`, which lowering and inlining keep).
fn site_facts(f: &Func) -> bool {
    !f.aux().call_summaries.is_empty() || f.used_features & IrFeature::InlineAsm.bit() != 0
}

/// The distinct `pure, nomem` asm blocks of `f`: local_cse and gvn number a call of one by its
/// index here, so two calls share a key only when their blocks are equal.
fn pure_asm_blocks(f: &Func) -> Vec<AsmBlock> {
    let mut v: Vec<AsmBlock> = Vec::new();
    if f.used_features & IrFeature::InlineAsm.bit() == 0 {
        return v;
    }
    for i in f.blocks.insts_with(op::CALL) {
        if let Some(CallRef { callee: Callee::Asm(a), .. }) = f.ops.as_call(i) {
            let a = f.ops.asm(a);
            if asm_summary(a).is_pure() && !v.contains(a) {
                v.push(a.clone());
            }
        }
    }
    v
}

/// The instruction at `blocks[bi].insts[k]` is the call of its block's `Term::Invoke`: it stays
/// the block's last instruction, whatever is known of its callee.
fn invoke_call(f: &Func, bi: usize, k: usize) -> bool {
    k + 1 == f.blocks.insts(bi).len() && matches!(f.blocks[bi].term, Term::Invoke(..))
}

/// Per block, its direct calls with a usable summary: (instruction index, `site_summary`, the
/// call may be moved, merged or removed: `!invoke_call`). For the passes that rewrite a block in
/// place while they hold it. Empty without summaries.
fn block_summaries(f: &Func) -> Vec<Vec<(u32, IpSummary, bool)>> {
    if !site_facts(f) {
        return Vec::new();
    }
    (0..f.blocks.len())
        .map(|bi| {
            let mut v = Vec::new();
            if !f.blocks[bi].may_have(op::CALL) { return v; }
            for (k, i) in f.blocks.insts(bi).iter().enumerate() {
                if !i.is_call() { continue; }
                let s = site_summary(f, bi, k);
                if s.has_facts() {
                    v.push((k as u32, s, !invoke_call(f, bi, k)));
                }
            }
            v
        })
        .collect()
}

/// local_cse's key of a call of a pure callee (`IP_PURE`) with at most two arguments: apart from
/// every `cse_key` (tags 1..=19 in the low byte), and a missing argument apart from `VReg(0)`.
fn pure_call_key(c: u32, args: &[VReg]) -> [u64; 3] {
    [0xFEu64 | ((args.len() as u64) << 8) | ((c as u64) << 16), args.first().map_or(u64::MAX, |r| r.0 as u64), args.get(1).map_or(u64::MAX, |r| r.0 as u64)]
}

/// `pure_call_key` of a call of the `pure, nomem` asm block numbered `id` (`pure_asm_blocks`).
fn pure_asm_key(id: usize, args: &[VReg]) -> [u64; 3] {
    [0xFDu64 | ((args.len() as u64) << 8) | ((id as u64) << 16), args.first().map_or(u64::MAX, |r| r.0 as u64), args.get(1).map_or(u64::MAX, |r| r.0 as u64)]
}

/// Instructions passes keep in place and in order: memory writes, calls, ordering, and masked
/// vector accesses (a masked load reads what its mask selects: never moved, merged or removed).
pub fn is_mem_effect(i: &Inst) -> bool {
    matches!(i, any_call!() | Inst::Store(..) | Inst::StoreX(..) | Inst::Copy(..) | Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) | Inst::VStore(..) | Inst::VStoreX(..) | Inst::VMaskLoad(..) | Inst::VMaskStore(..))
}

pub fn const_inst(d: VReg, k: K) -> Inst {
    match k {
        K::I(v) => Inst::Iconst(d, v),
        K::F(b, w) => Inst::Fconst(d, b, w),
        K::A(a) => Inst::Addr(d, a),
    }
}

/// Folding, copy propagation, immediates, branch folding and DCE.
/// `ro` answers constant loads (symbol + offset) from immutable data: they fold to their value,
/// or to a symbolic address for a pointer word (`RoReader`).
/// Narrow integer results whose upper register bits nobody reads: per vreg, whether it has one
/// definition by a narrow (< 64-bit) Add / Sub / Mul / And / Or / Xor / Neg / Not / shift-left or
/// integer cast, and every use reads only its low `bits`: a store of at most that width, a narrow
/// wrapping operation (add, sub, mul, neg, not -- re-extended -- or an and / or / xor whose own
/// result reads only its low bits) of at most that width -- whose result's low bits depend only
/// on its operands' low bits --, a cast to at most that width, or (with at least 8
/// bits) the count of a 64-bit shift (the hardware reads the count's low 6 bits). The backends then skip the
/// result's re-extension (movzx / sxtw after every u8 / i32 operation): the bit reader's
/// `bits_left -= n` (u8, stored back as a byte) and its `entry as u8` (a shift count).
/// RELAX_OPT=-lowbits: none (bisection).
pub fn low_bits_only(options: &relax_session::Options, f: &Func) -> Vec<bool> {
    let nv = f.vregs.len();
    if crate::stats::opt_off(options, "-lowbits") {
        return vec![false; nv];
    }
    // the narrow operations whose result's upper bits may go unread
    let narrow = |i: &Inst| match *i {
        Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::And | IOp::Or | IOp::Xor, it, d, _, _) | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::And | IOp::Or | IOp::Xor, it, d, _, _) | Inst::INeg(it, d, _) | Inst::INot(it, d, _) | Inst::Conv(Conv::IntToInt(it), d, _) if it.bits < 64 => Some((d, it.bits)),
        _ => None,
    };
    if !any_inst(f, |i| narrow(i).is_some()) {
        return vec![false; nv];
    }
    let mut bits = vec![0u8; nv];
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 2;
    }
    for b in &f.blocks {
        for i in b.insts {
            crate::regalloc::for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Some((d, n)) = narrow(i) {
                bits[d.0 as usize] = n;
            }
        }
    }
    let mut ok: Vec<bool> = (0..nv).map(|v| bits[v] != 0 && ndef[v] == 1 && f.vregs[v].cls() == Cls::I).collect();
    // no narrow single-definition result: the fixed point below can only clear (most cold code)
    if !ok.contains(&true) {
        return ok;
    }
    let narrow_wrap = |op: IOp| matches!(op, IOp::Add | IOp::Sub | IOp::Mul);
    // And / Or / Xor results are never re-extended (their operands' upper bits pass through to
    // the result: 64-bit forms on x64): an operand of one reads only its low bits when the result
    // does -- a fixed point, since clearing one result can clear its operands
    let bitwise = |op: IOp| matches!(op, IOp::And | IOp::Or | IOp::Xor);
    // per and / or / xor result still standing, the standing operands that hold only while it does
    let mut held: Vec<(u32, u32)> = Vec::new();
    // results cleared whose operands in `held` are still to go
    let mut cleared: Vec<u32> = Vec::new();
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            // the uses that read only low bits: (vreg, how many)
            let mut low: [(u32, u8); 2] = [(u32::MAX, 0); 2];
            // the result those uses depend on (an and / or / xor)
            let mut on = u32::MAX;
            match *i {
                Inst::Store(Mem::Int(n, _), base, _, v) if base != v => low[0] = (v.0, 8 * n),
                Inst::StoreX(Mem::Int(n, _), base, idx, _, _, v) if base != v && idx != v => low[0] = (v.0, 8 * n),
                Inst::IBin(op, it, d, x, y) if it.bits < 64 && (narrow_wrap(op) || bitwise(op) && ok[d.0 as usize]) => {
                    low[0] = (x.0, it.bits);
                    low[1] = (y.0, it.bits);
                    if bitwise(op) {
                        on = d.0;
                    }
                }
                Inst::IBinI(op, it, d, x, _) if it.bits < 64 && (narrow_wrap(op) || bitwise(op) && ok[d.0 as usize]) => {
                    low[0] = (x.0, it.bits);
                    if bitwise(op) {
                        on = d.0;
                    }
                }
                Inst::INeg(it, _, x) | Inst::INot(it, _, x) if it.bits < 64 => low[0] = (x.0, it.bits),
                Inst::Conv(Conv::IntToInt(it), _, x) => low[0] = (x.0, it.bits),
                // a 64-bit shift's count: the hardware reads its low 6 bits
                Inst::IBin(IOp::Shl | IOp::Shr, IntTy { bits: 64, .. }, _, x, y) if x != y => low[0] = (y.0, 8),
                _ => {}
            }
            crate::regalloc::for_uses(&f.ops, i, |u| {
                let u = u.0 as usize;
                if ok[u] {
                    if !low.iter().any(|&(v, n)| v as usize == u && n > 0 && n <= bits[u]) {
                        ok[u] = false;
                        cleared.push(u as u32);
                    } else if on != u32::MAX {
                        held.push((on, u as u32));
                    }
                }
            });
        }
        // a terminator reads the whole register (a fused compare-and-branch included): a
        // clear here can clear the operands of an and / or / xor before it (else a bitwise
        // chain ending in a branch kept its operands' upper bits unextended:
        // `x.checked_add(y)?`'s sign test of (x ^ r) & (y ^ r) read the zero-extended sum, so
        // two negative operands overflowed)
        crate::regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            if ok[u.0 as usize] {
                ok[u.0 as usize] = false;
                cleared.push(u.0);
            }
        }
    }
    if !held.is_empty() {
        held.sort_unstable();
        while let Some(d) = cleared.pop() {
            let from = held.partition_point(|h| h.0 < d);
            for &(_, u) in held[from..].iter().take_while(|h| h.0 == d) {
                if std::mem::replace(&mut ok[u as usize], false) {
                    cleared.push(u);
                }
            }
        }
    }
    ok
}

/// A cast to `it` of a value whose register is zero above `z` bits (zero_above; 0 unknown) is the
/// value itself: a zero-extension from `it.bits` when z <= bits, a sign-extension only when z < bits
/// (bit bits - 1 is then zero too).
pub fn cast_is_move(z: u8, it: IntTy) -> bool {
    z > 0 && (z < it.bits || (!it.signed && z == it.bits))
}

/// Values whose register is known zero above some bit: per vreg (over all its definitions and copies), that bit count
/// (0: unknown): an unsigned narrow load (`ldrb` / movzx), an And with a non-negative mask, an
/// unsigned cast that keeps its extension (`low`: passes::low_bits_only, whose casts leave the
/// upper bits as they were). A cast of such a value to a wider type is a plain move: zero- and
/// sign-extension of a value whose upper bits are zero are the value itself (Paeth's
/// `i32::from(u8)` was ldrb + sxtw per pixel byte).
/// RELAX_OPT=-zeroabove: none (bisection).
pub fn zero_above(options: &relax_session::Options, f: &Func, low: &[bool]) -> Vec<u8> {
    let nv = f.vregs.len();
    if crate::stats::opt_off(options, "-zeroabove") {
        return vec![0; nv];
    }
    // per vreg the widest of its definitions (0: some definition unknown, absorbing); copies take
    // their source's, to a fixed point (a loop variable copied around its loop: optimistic, as
    // every value enters the cycle from a definition outside it)
    const NONE: u8 = 255;
    let mut z = vec![NONE; nv];
    for p in &f.params {
        z[p.vreg.0 as usize] = 0;
    }
    let mut copies: Vec<(u32, u32)> = Vec::new();
    let merge = |z: &mut [u8], d: usize, k: u8| {
        z[d] = if z[d] == NONE { k } else if z[d] == 0 || k == 0 { 0 } else { z[d].max(k) };
    };
    for b in &f.blocks {
        for i in b.insts {
            match *i {
                Inst::Load(Mem::Int(n, false), d, _, _) | Inst::LoadX(Mem::Int(n, false), d, _, _, _, _) if n < 8 => merge(&mut z, d.0 as usize, 8 * n),
                Inst::IBinI(IOp::And, _, d, _, m) if m >= 0 => merge(&mut z, d.0 as usize, (64 - (m as u64).leading_zeros()).max(1) as u8),
                Inst::Conv(Conv::IntToInt(IntTy { bits, signed: false }), d, _) if bits < 64 && !low[d.0 as usize] => merge(&mut z, d.0 as usize, bits),
                Inst::Iconst(d, k) if k >= 0 && f.cls(d) == Cls::I => merge(&mut z, d.0 as usize, (64 - (k as u64).leading_zeros()).max(1) as u8),
                Inst::Mov(d, s) if f.cls(d) == Cls::I => copies.push((d.0, s.0)),
                // A 32-bit destination clears the high word even when only low bits are read.
                Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr | IOp::Rotl | IOp::Div | IOp::Rem, IntTy { bits: 32, signed: false }, d, _, _)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr | IOp::Rotl, IntTy { bits: 32, signed: false }, d, _, _) => merge(&mut z, d.0 as usize, 32),
                Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::Shr | IOp::Rotl | IOp::Div | IOp::Rem, it, d, _, _)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::Shr | IOp::Rotl, it, d, _, _)
                    if !it.signed && it.bits < 32 && !low[d.0 as usize] => merge(&mut z, d.0 as usize, it.bits),
                Inst::INeg(it, d, _) | Inst::INot(it, d, _) if !it.signed && it.bits < 64 && !low[d.0 as usize] => merge(&mut z, d.0 as usize, it.bits),
                Inst::ICmp(_, _, d, _, _) | Inst::ICmpI(_, _, d, _, _) | Inst::FCmp(_, _, d, _, _) => merge(&mut z, d.0 as usize, 1),
                _ => crate::regalloc::for_defs(&f.ops, i, |d| z[d.0 as usize] = 0),
            }
        }
    }
    // a worklist over the copies by source: each change re-merges the copies of that value only
    // (linear-ish; a sweep to a fixed point was quadratic in long copy chains)
    if !copies.is_empty() {
        // (flat: source s's destinations are `to[off[s]..off[s + 1]]`)
        let mut off = vec![0u32; nv + 1];
        for &(_, s) in &copies {
            off[s as usize + 1] += 1;
        }
        for i in 0..nv {
            off[i + 1] += off[i];
        }
        let mut fill = off.clone();
        let mut to = vec![0u32; copies.len()];
        for &(d, s) in &copies {
            to[fill[s as usize] as usize] = d;
            fill[s as usize] += 1;
        }
        let mut in_work = vec![false; nv];
        let mut work: Vec<u32> = Vec::new();
        for &(_, s) in &copies {
            let si = s as usize;
            if z[si] != NONE && !in_work[si] {
                in_work[si] = true;
                work.push(s);
            }
        }
        while let Some(s) = work.pop() {
            let si = s as usize;
            in_work[si] = false;
            let k = z[si];
            if k == NONE {
                continue;
            }
            for &d in &to[off[si] as usize..off[si + 1] as usize] {
                let di = d as usize;
                let old = z[di];
                merge(&mut z, di, k);
                if z[di] != old && !in_work[di] {
                    in_work[di] = true;
                    work.push(d);
                }
            }
        }
    }
    // RELAX_OPT=-zeromulti: single-definition values only, no copies (bisection)
    let single = crate::stats::opt_off(options, "-zeromulti");
    let mut ndef = vec![0u32; if single { nv } else { 0 }];
    if single {
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 2;
        }
        for b in &f.blocks {
            for i in b.insts {
                crate::regalloc::for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
                if let Inst::Mov(d, _) | Inst::Iconst(d, _) = *i {
                    ndef[d.0 as usize] += 2;
                }
            }
        }
    }
    for v in 0..nv {
        if z[v] == NONE || z[v] >= 64 || f.vregs[v].cls() != Cls::I || (single && ndef[v] != 1) {
            z[v] = 0;
        }
    }
    z
}

/// Renumbers the vregs a function still mentions densely (0..n): lowering allocates many that
/// later passes delete, and every pass sizes its per-vreg tables by `f.vregs.len()` -- at
/// twice the instruction count that table work dominated the optimiser.
pub fn compact_vregs(f: &mut Func) {
    compact_vregs_with_flags(f, false, &mut Vec::new());
}

#[inline(never)]
fn compact_vregs_with_flags(f: &mut Func, lazy: bool, map: &mut Vec<u32>) -> FuncFlags {
    let mut flags = FuncFlags::default();
    let nv = f.vregs.len();
    const NONE: u32 = u32::MAX;
    // Explicit compaction always makes a dense table. Between rounds, avoid
    // touching operands at all for small functions and rewriting near-dense ones.
    if lazy && nv <= 64 {
        flags.has_branch = f.blocks.headers().iter().any(|b| matches!(b.term, Term::Branch(..)));
        flags.has_slot_addr = any_inst_of(f, op::SLOT_ADDR, |i| matches!(i, Inst::SlotAddr(..)));
        return flags;
    }
    reset_vec(map, nv, NONE);
    let mut n = 0u32;
    let mut note = |v: VReg, n: &mut u32| {
        let i = v.0 as usize;
        if i < map.len() && map[i] == NONE {
            map[i] = *n;
            *n += 1;
        }
    };
    let dense = |n: u32| n as usize == nv || (lazy && nv <= 4096 && n as usize * 4 >= nv * 3);
    for v in f.param_vregs().chain(f.sret()) { note(v, &mut n); }
    for b in &f.blocks {
        flags.has_branch |= matches!(b.term, Term::Branch(..));
        // Enough registers seen to leave the table alone: only the flags are open.
        if dense(n) {
            flags.has_slot_addr = flags.has_slot_addr || b.may_have(op::SLOT_ADDR) && b.insts.iter().any(|i| matches!(i, Inst::SlotAddr(..)));
            continue;
        }
        for i in b.insts {
            flags.has_slot_addr |= matches!(i, Inst::SlotAddr(..));
            for_uses(&f.ops, i, |v| note(v, &mut n));
            for_defs(&f.ops, i, |v| note(v, &mut n));
        }
        b.term.for_uses(&f.ops, |v| note(v, &mut n));
    }
    if dense(n) { return flags; }
    for (k, i) in f.vregs.iter().enumerate() {
        if i.has(NOALIAS | OWNED | HAS_DEREF) { note(VReg(k as u32), &mut n); }
    }
    if dense(n) { return flags; }
    let n = n as usize;
    let m = |v: VReg| VReg(map[v.0 as usize]);
    for bi in 0..f.blocks.len() {
        f.blocks.at_mut(bi).rename_all(&mut f.ops, |v| *v = m(*v));
    }
    // (the declared parameter types follow their vregs: a stale number names another parameter, and
    // the wasm backend narrows a declared <= 32-bit one to i32 -- a u64 LiveId lost its high half)
    f.map_vreg_facts(n, |v| map.get(v.0 as usize).filter(|x| **x != NONE).map(|x| VReg(*x)));
    f.compact_ops();
    flags
}

// Process state: the string is leaked in the kept heap.
pub static T: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();

pub fn trace_opt(f: &Func, tag: &str) {
    let t = T.get_or_init(|| {
        let _k = relax_session::phase::kept();
        std::env::var("RELAX_TRACE_OPT").ok().map(|s| &*Box::leak(s.into_boxed_str()))
    });
    if let Some(t) = t {
        if f.name().contains(*t) {
            eprintln!("=== {} {}\n{}", tag, f.name(), f.dump());
        }
    }
}

/// Lane-op peepholes for intrinsic chains: redundant mask expansion, widening,
/// and vectors round-tripped through scalar registers. `ndef` counts the definitions in the blocks
/// of `reach`; a definition in any other block is not the one it counted.
pub fn vx_peep(f: &mut Func, reach: &[bool], ndef: &[u32]) {
    let nv = f.vregs.len();
    let (mut byte_compares, mut lanes, mut low_reads) = (false, false, false);
    let mut zero = vec![false; nv];
    let mut def: Vec<Option<(VX, VReg)>> = vec![None; nv];
    // single-def scalar results (zero-extended lanes) and their lane width
    let mut lane_bits = vec![0u8; nv];
    // single-def integer constants
    let mut ik: Vec<Option<i64>> = vec![None; nv];
    // single-def bit patterns of a single-def f32 (`x.to_bits()`, zero-extended): the float
    let mut f32_bits: Vec<Option<VReg>> = vec![None; nv];
    for (b, _) in f.blocks.iter().zip(reach).filter(|(_, live)| **live) {
        for i in b.insts {
            match *i {
                Inst::Conv(Conv::FToBits(false), d, x) if ndef[d.0 as usize] == 1 && ndef[x.0 as usize] == 1 => f32_bits[d.0 as usize] = Some(x),
                Inst::Conv(Conv::IntToInt(t), d, x) if ndef[d.0 as usize] == 1 && !t.signed && t.bits >= 32 => f32_bits[d.0 as usize] = f32_bits[x.0 as usize],
                _ => {}
            }
            if let Inst::VConst(d, 0) = i {
                zero[d.0 as usize] = ndef[d.0 as usize] == 1;
            }
            if let Inst::Iconst(d, k) = i {
                if ndef[d.0 as usize] == 1 {
                    ik[d.0 as usize] = Some(*k);
                }
            }
            if let Inst::VX(op, d, a, _) = i {
                byte_compares |= matches!(op, VX::CmpGtS(VW::B));
                low_reads |= matches!(op, VX::Extract(w, lane) if (*lane as u32 + 1) * w.bits() <= 64);
                if ndef[d.0 as usize] == 1 && ndef[a.0 as usize] == 1 {
                    def[d.0 as usize] = Some((*op, *a));
                }
                if ndef[d.0 as usize] == 1 {
                    if let VX::Extract(w, _) | VX::AddAcross(w) | VX::MaxAcrossU(w) = op {
                        lane_bits[d.0 as usize] = w.bits() as u8;
                        lanes = true;
                    }
                }
            }
        }
    }
    let masks = if byte_compares { vector_byte_masks(f) } else { Vec::new() };
    // vectors whose every use reads only their low 64 bits (lane extracts there), and the lane-wise
    // results only such extracts read: the operands of those may be any vector with the same low
    // half (NEON 8-byte group compares widened to 16-byte vectors: `FromLo64(Extract(D, 0, v))`)
    let mut uses = vec![0u32; if low_reads { nv } else { 0 }];
    let mut low_uses = vec![0u32; uses.len()];
    for b in f.blocks.iter().filter(|_| low_reads) {
        for i in b.insts {
            crate::regalloc::for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
            if let Inst::VX(VX::Extract(w, lane), _, a, _) = *i {
                if (lane as u32 + 1) * w.bits() <= 64 {
                    low_uses[a.0 as usize] += 1;
                }
            }
        }
        let mut t = Vec::new();
        crate::regalloc::term_uses(&f.ops, &b.term, &mut t);
        for u in t {
            uses[u.0 as usize] += 1;
        }
    }
    let low_only = |v: VReg| low_reads && uses[v.0 as usize] > 0 && uses[v.0 as usize] == low_uses[v.0 as usize];
    // the vector whose low 64 bits `x` holds
    let low = |x: VReg| -> VReg {
        if let Some((VX::FromLo64, t)) = def[x.0 as usize] {
            if let Some((VX::Extract(VW::D, 0), y)) = def[t.0 as usize] {
                return y;
            }
        }
        x
    };
    for bi in (0..f.blocks.len()).filter(|&bi| reach[bi]) {
        let b = f.blocks.at(bi);
        // (only vector operations and conversions of their lanes change)
        if !b.may_have(op::VEC) && !(lanes && b.insts.iter().any(|i| matches!(i, Inst::Conv(..)))) { continue; }
        let mut b = f.blocks.at_mut(bi);
        for i in &mut *b.insts_mut() {
            // the splat of a constant whose lanes repeat a 32-bit word: a pool constant (zero:
            // xorps / movi), not a GPR move and a shuffle (`_mm_setzero_ps`, `_mm_set1_epi8(k)`)
            if let Inst::VX(VX::Splat(w), d, a, _) = *i {
                if let Some(k) = ik[a.0 as usize] {
                    let k = k as u64;
                    let word = match w {
                        VW::B => Some((k & 0xff) as u32 * 0x0101_0101),
                        VW::H => Some((k & 0xffff) as u32 * 0x0001_0001),
                        VW::S => Some(k as u32),
                        VW::D => ((k >> 32) as u32 == k as u32).then_some(k as u32),
                    };
                    if let Some(word) = word {
                        *i = Inst::VConst(d, word);
                        continue;
                    }
                }
            }
            // a splat of a float's bits splats the float register itself (no round trip
            // through an integer register): `_mm_set1_ps(x)`, `vdupq_n_f32(x)`
            if let Inst::VX(VX::Splat(VW::S), d, a, _) = *i {
                if let Some(x) = f32_bits[a.0 as usize] {
                    *i = Inst::VSplat(d, x);
                    continue;
                }
            }
            if let Inst::VX(VX::CmpGtS(VW::B), d, a, b) = *i {
                // Expanding an already canonical comparison mask's sign bits
                // is an identity (the lowering of blendv_epi8 does this).
                if zero[a.0 as usize] && masks[b.0 as usize] {
                    *i = Inst::Mov(d, b);
                    continue;
                }
            }
            // the zero extension a lane extract already did
            if let Inst::Conv(Conv::IntToInt(t), d, x) = *i {
                let lb = lane_bits[x.0 as usize];
                if lb != 0 && !t.signed && lb <= t.bits {
                    *i = Inst::Mov(d, x);
                }
                continue;
            }
            if let Inst::VX(op, d, a, bb) = i {
                match *op {
                    VX::WidenLoU(w) | VX::WidenLoS(w) => {
                        let y = low(*a);
                        let signed = matches!(op, VX::WidenLoS(_));
                        if let Some((VX::BytesShrI(8), z)) = def[y.0 as usize] {
                            *op = if signed { VX::WidenHiS(w) } else { VX::WidenHiU(w) };
                            *a = z;
                        } else {
                            *a = y;
                        }
                        *bb = *a;
                    }
                    VX::ZipLo(VW::D) => {
                        *a = low(*a);
                        *bb = low(*bb);
                        // the low halves of two lane shuffles of one vector: one shuffle
                        // (`_mm_shuffle_ps(a, a, m)` = pshufd a, m; cross products, dot splats)
                        let src = |v: VReg| match def[v.0 as usize] {
                            Some((VX::ShufS(k), x)) => (x, k),
                            _ => (v, 0b11_10_01_00),
                        };
                        let ((x, k1), (y, k2)) = (src(*a), src(*bb));
                        if x == y {
                            *op = VX::ShufS((k1 & 0x0f) | ((k2 & 0x0f) << 4));
                            *a = x;
                            *bb = x;
                        }
                    }
                    VX::Extract(w, lane) if (lane as u32 + 1) * w.bits() <= 64 => {
                        *a = low(*a);
                        *bb = *a;
                        // lane 0 of [x, 0] is x
                        if let (VX::Extract(VW::D, 0), Some((VX::FromLo64, x))) = (*op, def[a.0 as usize]) {
                            let d = *d;
                            *i = Inst::Mov(d, x);
                            continue;
                        }
                    }
                    // lane-wise ops whose result is only read in its low half: so are their operands
                    VX::CmpEq(_) | VX::CmpGtS(_) | VX::And | VX::Or | VX::Xor | VX::AndNot | VX::Add(_) | VX::Sub(_) if low_only(*d) => {
                        *a = low(*a);
                        *bb = low(*bb);
                    }
                    _ => {}
                }
            }
        }
    }
}

// Deferred edits keep the definition tables and the current folding walk's indices valid.
#[derive(Default)]
pub struct FoldEdits {
    edits: Vec<FoldEdit>,
    /// the new instructions of every edit, in the order the edits were made
    insts: Vec<Inst>,
}

#[derive(Clone, Copy)]
struct FoldEdit {
    pos: u64,
    block: u32,
    at: u32,
    remove: u32,
    /// its part of `FoldEdits::insts`
    first: u32,
    len: u32,
}

const _: () = assert!(size_of::<FoldEdit>() <= 32 && !std::mem::needs_drop::<FoldEdit>());

impl FoldEdits {
    fn ready(&mut self) {
        scratch_ready(&mut self.edits, 1);
        scratch_ready(&mut self.insts, 1);
    }

    fn push(&mut self, block: usize, at: usize, remove: usize, insts: &[Inst], pos: u64) {
        let first = self.insts.len();
        self.insts.extend_from_slice(insts);
        self.close(block, at, remove, first, pos);
    }

    /// An edit of the instructions added to `insts` since it held `first`.
    fn close(&mut self, block: usize, at: usize, remove: usize, first: usize, pos: u64) {
        let len = (self.insts.len() - first) as u32;
        self.edits.push(FoldEdit { pos, block: block as u32, at: at as u32, remove: remove as u32, first: first as u32, len });
    }

    pub fn apply(&mut self, f: &mut Func) {
        // edits of one place stay in the order they were made, which `first` and `len` tell
        // (an empty one shares its `first` with the next)
        self.edits.sort_unstable_by_key(|e| (e.block, e.at, e.first, e.len));
        for e in self.edits.drain(..).rev() {
            let (at, first) = (e.at as usize, e.first as usize);
            f.blocks.at_mut(e.block as usize).splice(at..at + e.remove as usize, self.insts[first..first + e.len as usize].iter().copied(), e.pos);
        }
        self.insts.clear();
    }
}

pub fn fold_insert(f: &Func, edits: &mut FoldEdits, block: usize, after: usize, inst: Inst) {
    edits.push(block, after + 1, 0, &[inst], f.blocks.pos(block).at(after));
}

/// Outcome set over {less, equal, greater} for an integer compare.
fn cond_set(c: Cond) -> u8 {
    match c {
        Cond::Lt => 0b100,
        Cond::Eq => 0b010,
        Cond::Gt => 0b001,
        Cond::Le => 0b110,
        Cond::Ge => 0b011,
        Cond::Ne => 0b101,
    }
}

/// The one compare equal to `k1 || k2` for two compares of the same operands (same signedness;
/// the second may name them swapped), when there is one (`Lt | Eq` = `Le`, `Lt | Gt` = `Ne`).
fn cond_union(k1: (Cond, bool, VReg, i64, bool), k2: (Cond, bool, VReg, i64, bool)) -> Option<Cond> {
    let (c1, s1, a1, b1, i1) = k1;
    let (c2, s2, a2, b2, i2) = k2;
    if s1 != s2 || i1 != i2 {
        return None;
    }
    let m2 = if a2 == a1 && b2 == b1 {
        cond_set(c2)
    } else if !i1 && a2.0 as i64 == b1 && b2 == a1.0 as i64 {
        cond_set(swap_cond(c2))
    } else {
        return None;
    };
    match cond_set(c1) | m2 {
        0b100 => Some(Cond::Lt),
        0b010 => Some(Cond::Eq),
        0b001 => Some(Cond::Gt),
        0b110 => Some(Cond::Le),
        0b011 => Some(Cond::Ge),
        0b101 => Some(Cond::Ne),
        _ => None,
    }
}

/// Where each vreg is defined, (block, instruction), in code order. Two flat buffers: a list per
/// vreg would keep an allocation each, which the trim of kept scratch could not see.
#[derive(Default)]
pub struct DefSites {
    /// per vreg: the end of its part of `sites`, which starts where the one before it ends
    ends: Vec<u32>,
    sites: Vec<(usize, usize)>,
}

impl DefSites {
    /// `sites`: (vreg, block, instruction) in code order, of vregs below `nv`.
    pub fn fill(&mut self, nv: usize, sites: &[(VReg, u32, u32)]) {
        reset_vec(&mut self.ends, nv + 1, 0);
        for &(v, ..) in sites { self.ends[v.0 as usize + 1] += 1; }
        for v in 0..nv { self.ends[v + 1] += self.ends[v]; }
        // each entry is its vreg's start here, and its end once the sites are placed
        reset_vec(&mut self.sites, sites.len(), (0, 0));
        for &(v, b, i) in sites {
            let at = &mut self.ends[v.0 as usize];
            self.sites[*at as usize] = (b as usize, i as usize);
            *at += 1;
        }
        self.ends.truncate(nv);
    }

    /// v's sites; none for a vreg made after them
    fn of(&self, v: VReg) -> &[(usize, usize)] {
        let v = v.0 as usize;
        let Some(&end) = self.ends.get(v) else { return &[] };
        let start = if v == 0 { 0 } else { self.ends[v - 1] };
        &self.sites[start as usize..end as usize]
    }
}

/// All definitions must be constants or copies of such values. Params and copy cycles
/// fail too; at most four copy edges are followed.
pub fn const_phi(f: &Func, def_at: &DefSites, ndef: &[u32], v: VReg, depth: u32) -> bool {
    let ds = def_at.of(v);
    if depth > 4 || ds.is_empty() || ds.len() != ndef[v.0 as usize] as usize {
        return false;
    }
    ds.iter().all(|&(bi, ii)| match f.blocks.insts(bi)[ii] {
        Inst::Iconst(..) => true,
        Inst::Mov(_, x) => const_phi(f, def_at, ndef, x, depth + 1),
        Inst::Sel(_, _, a, b) => sel_const(f, def_at, ndef, a).is_some() && sel_const(f, def_at, ndef, b).is_some(),
        _ => false,
    })
}

/// The constant a select operand holds: a single-def vreg defined by an Iconst.
fn sel_const(f: &Func, def_at: &DefSites, ndef: &[u32], v: VReg) -> Option<i64> {
    let ds = def_at.of(v);
    if ds.len() != 1 || ndef[v.0 as usize] != 1 {
        return None;
    }
    match f.blocks.insts(ds[0].0)[ds[0].1] {
        Inst::Iconst(_, k) => Some(k),
        _ => None,
    }
}

// Targets of DFS back edges, as in loop_depths. These include natural loop headers
// and conservatively cover cycles in irreducible flow too; block order is irrelevant.
pub fn loop_headers(f: &Func, depth: &[u32]) -> Vec<bool> {
    if depth.iter().all(|&d| d == 0) { return vec![false; f.blocks.len()]; }
    back_edge_targets(f)
}

pub(crate) fn back_edge_targets(f: &Func) -> Vec<bool> {
    let mut header = vec![false; f.blocks.len()];
    let mut state = vec![0u8; f.blocks.len()];
    let mut work = vec![(0usize, false)];
    while let Some((b, done)) = work.pop() {
        if done {
            state[b] = 2;
            continue;
        }
        match state[b] {
            1 => header[b] = true,
            2 => {}
            _ => {
                state[b] = 1;
                work.push((b, true));
                let at = work.len();
                work.extend(f.blocks[b].term.succs(&f.ops).map(|s| (s as usize, false)));
                work[at..].reverse();
            }
        }
    }
    header
}

// In a loop, every definition must precede the read within this iteration: no
// path from a definition may reach a loop header without first passing the read.
// Header reads/defs and definitions after a same-block read are left alone.
pub fn defs_in_same_iteration(f: &Func, depth: &[u32], header: &[bool], defs: &[(usize, usize)], at: (usize, usize)) -> bool {
    if defs.iter().any(|&(b, _)| depth[b] != depth[at.0]) { return false; }
    if depth[at.0] == 0 { return true; }
    if header[at.0] || defs.iter().any(|&(b, i)| header[b] || (b == at.0 && i >= at.1)) { return false; }
    let mut seen = vec![false; f.blocks.len()];
    seen[at.0] = true;
    let mut work: Vec<usize> = defs.iter().map(|&(b, _)| b).collect();
    while let Some(b) = work.pop() {
        if seen[b] { continue; }
        if header[b] { return false; }
        seen[b] = true;
        work.extend(f.blocks[b].term.succs(&f.ops).map(|s| s as usize));
    }
    true
}

// const_phi has already bounded/validated the copy graph. Check each copied value
// at its read, since a copy can itself capture a value from the previous iteration.
pub fn phi_in_same_iteration(
    f: &Func, def_at: &DefSites, kn: &[Option<K>], v: VReg,
    at: (usize, usize), depth: &[u32], header: &[bool],
) -> bool {
    let defs = def_at.of(v);
    defs_in_same_iteration(f, depth, header, defs, at) && defs.iter().all(|&(b, i)| {
        match f.blocks.insts(b)[i] {
            // A known constant needs no boolean shadow at its source definition.
            Inst::Mov(_, x) if !matches!(kn[x.0 as usize], Some(K::I(_))) => {
                phi_in_same_iteration(f, def_at, kn, x, (b, i), depth, header)
            }
            _ => true,
        }
    })
}

/// Shadow each assignment with its comparison result. A copy of another multi-def
/// value copies its boolean shadow at the same point, preserving the value it read.
pub fn phi_compare(
    f: &mut Func, def_at: &DefSites, kn: &[Option<K>], v: VReg,
    cc: Cond, signed: bool, k: i64, narrow: Option<IntTy>,
    shadows: &mut Vec<(VReg, VReg)>, edits: &mut FoldEdits,
) -> VReg {
    if let Some(&(_, b)) = shadows.iter().find(|(x, _)| *x == v) {
        return b;
    }
    let b = f.vreg(Cls::I);
    shadows.push((v, b));
    let cmp = |x| cmp_i(cc, signed, narrow.map_or(x, |t| ext(x, t)), k) as i64;
    for &(bi, ii) in def_at.of(v) {
        let inst = match f.blocks.insts(bi)[ii] {
            Inst::Iconst(_, x) => Inst::Iconst(b, cmp(x)),
            Inst::Mov(_, x) => match kn[x.0 as usize] {
                Some(K::I(kx)) => Inst::Iconst(b, cmp(kx)),
                _ => Inst::Mov(b, phi_compare(f, def_at, kn, x, cc, signed, k, narrow, shadows, edits)),
            },
            // c ? ka : kb compares as c ? cmp(ka) : cmp(kb) (read where the select read c)
            Inst::Sel(_, c, x, y) => {
                // const_phi checked both operands: single-def, defined by an Iconst
                let konst = |v: VReg| match def_at.of(v).first().map(|&(b2, i2)| &f.blocks.insts(b2)[i2]) {
                    Some(Inst::Iconst(_, k)) => *k,
                    _ => unreachable!(),
                };
                let (kx, ky) = (konst(x), konst(y));
                let (tx, ty) = (f.vreg(Cls::I), f.vreg(Cls::I));
                let pos = f.blocks.pos(bi).at(ii);
                edits.push(bi, ii + 1, 0, &[Inst::Iconst(tx, cmp(kx)), Inst::Iconst(ty, cmp(ky)), Inst::Sel(b, c, tx, ty)], pos);
                continue;
            }
            _ => unreachable!(),
        };
        fold_insert(f, edits, bi, ii, inst);
    }
    b
}

pub fn unchanged_between(f: &Func, ndef: &[u32], v: VReg, from: (usize, usize), to: (usize, usize)) -> bool {
    if ndef[v.0 as usize] == 1 {
        return true;
    }
    if from.0 != to.0 || from.1 >= to.1 {
        return false;
    }
    !f.blocks.insts(from.0)[from.1 + 1..to.1].iter().any(|i| {
        let mut writes = false;
        for_defs(&f.ops, i, |d| writes |= d == v);
        writes
    })
}

/// `unchanged_between` across blocks: also when `to`'s block is reached from `from`'s only, through
/// a few blocks of one predecessor each (the bounds checks between a range's end and its length).
/// `from` is the one definition of `def`; edits may have moved it within an earlier block.
fn unchanged_since(f: &Func, ndef: &[u32], v: VReg, def: VReg, from: (usize, usize), to: (usize, usize)) -> bool {
    if ndef[v.0 as usize] == 1 || from.0 == to.0 {
        return unchanged_between(f, ndef, v, from, to);
    }
    let writes = |insts: &[Inst], r: VReg| insts.iter().rposition(|i| {
        let mut w = false;
        for_defs(&f.ops, i, |d| w |= d == r);
        w
    });
    let (mut b, mut end) = (to.0, to.1);
    for _ in 0..8 {
        if b == 0 || writes(&f.blocks.insts(b)[..end], v).is_some() { return false; }
        let mut preds = f.blocks.iter().enumerate().filter(|(_, p)| p.term.succs(&f.ops).any(|s| s == b as u32));
        let (Some((p, block)), None) = (preds.next(), preds.next()) else { return false };
        if p == from.0 { return writes(&block.insts, def).is_some_and(|at| writes(&block.insts[at..], v).is_none()); }
        (b, end) = (p, block.insts.len());
    }
    false
}

/// Whether some instruction of some block satisfies `p`: the passes below ask first whether `f`
/// holds anything they act on, before they build their tables (most functions are small and hold
/// none of it).
#[inline]
fn any_inst(f: &Func, mut p: impl FnMut(&Inst) -> bool) -> bool {
    f.blocks.iter().any(|b| b.insts.iter().any(&mut p))
}

/// `any_inst` for a `p` that holds only for instructions of the kinds `bits`.
fn any_inst_of(f: &Func, bits: u16, p: impl FnMut(&Inst) -> bool) -> bool {
    f.blocks.insts_with(bits).any(p)
}

/// A vreg defined only by `SlotAddr`s of one slot, more than once (inlining and sinking
/// duplicate a slot address into each path), holds one value everywhere: it gets a single
/// definition at the entry instead. The slot passes then follow it (slot_scan reads a slot
/// address only through single-def vregs and takes a multi-def one as escaping: reconcile's
/// 152-byte `Option<MirrorEntry>` temporaries were never forwarded) and the allocator
/// rematerialises it. Not in baseline bodies, whose SlotAddr positions mark slot lifetimes
/// (Slot::born), nor for call arguments, which the allocator does not rematerialise (see
/// unify_slot_addrs).
pub fn merge_slot_addr_defs(f: &mut Func) -> bool {
    // (without a slot no instruction takes a slot's address)
    if f.slots.is_empty() {
        return false;
    }
    if f.baseline() || f.blocks.is_empty() {
        return false;
    }
    #[derive(Copy, Clone)]
    enum Addr { Unseen, One(u32), Repeated(u32), Reject }
    // First look for duplicates in the blocks that can define an address.
    // Only then do other definitions and call arguments need inspecting.
    let mut slot = vec![Addr::Unseen; f.vregs.len()];
    let mut any = false;
    for i in f.blocks.insts_with(op::SLOT_ADDR) {
        let Inst::SlotAddr(d, s) = *i else { continue };
        let v = &mut slot[d.0 as usize];
        *v = match *v {
            Addr::Unseen => Addr::One(s),
            Addr::One(t) | Addr::Repeated(t) if t == s => {
                any = true;
                Addr::Repeated(s)
            }
            _ => Addr::Reject,
        };
    }
    if !any { return false; }
    for p in &f.params { slot[p.vreg.0 as usize] = Addr::Reject; }
    for i in f.blocks.all_insts() {
        if matches!(i, Inst::SlotAddr(..)) { continue; }
        for_defs(&f.ops, i, |d| slot[d.0 as usize] = Addr::Reject);
        if i.is_call() {
            for a in f.ops.as_call(i).unwrap().args { slot[a.0 as usize] = Addr::Reject; }
        }
    }
    if !slot.iter().any(|a| matches!(a, Addr::Repeated(_))) { return false; }
    let mut hoist = Vec::new();
    let mut moved = vec![false; f.vregs.len()];
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].may_have(op::SLOT_ADDR) { continue; }
        let mut b = f.blocks.at_mut(bi);
        b.retain(|_, i| {
            if let Inst::SlotAddr(d, s) = *i {
                let v = d.0 as usize;
                if matches!(slot[v], Addr::Repeated(_)) {
                    if !moved[v] {
                        moved[v] = true;
                        hoist.push((d, s));
                    }
                    return false;
                }
            }
            true
        });
    }
    let p0 = f.blocks.pos(0).first().unwrap_or(f.blocks.term_pos(0));
    f.blocks.at_mut(0).splice(0..0, hoist.iter().map(|&(d, s2)| Inst::SlotAddr(d, s2)), p0);
    true
}

/// A per-vreg table most vregs have no entry in: four bytes per vreg and the entries in a list,
/// instead of one wide zeroed `Option<T>` per vreg per table per round of `simplify`.
struct DefTab<T> {
    /// the vregs the table covers
    nv: usize,
    /// per vreg: 1 + its entry's index in `items` (0: none); empty until the first entry
    at: Vec<u32>,
    items: Vec<T>,
}

impl<T> Default for DefTab<T> {
    fn default() -> Self {
        Self { nv: 0, at: Vec::new(), items: Vec::new() }
    }
}

impl<T: Copy> DefTab<T> {
    fn reset(&mut self, nv: usize) -> &mut Self {
        self.nv = nv;
        self.at.clear();
        self.items.clear();
        self
    }
    /// v's entry; none for a vreg past the table (made after it)
    #[inline]
    fn get(&self, v: VReg) -> Option<T> {
        match self.at.get(v.0 as usize) {
            Some(&k) if k != 0 => Some(self.items[k as usize - 1]),
            _ => None,
        }
    }
    #[inline]
    fn set(&mut self, v: VReg, x: T) {
        if self.at.is_empty() && self.nv != 0 {
            scratch_ready(&mut self.at, self.nv);
            scratch_ready(&mut self.items, 1);
            self.at.resize(self.nv, 0);
        }
        let k = &mut self.at[v.0 as usize];
        if *k == 0 {
            self.items.push(x);
            *k = self.items.len() as u32;
        } else {
            self.items[*k as usize - 1] = x;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct FuncFlags {
    has_slot_addr: bool,
    has_branch: bool,
    has_div_rem: bool,
    needs_zw: bool,
}

#[derive(Default)]
struct SimplifyScratch {
    slot_free: Vec<bool>,
    reach: Vec<bool>,
    stack: Vec<u32>,
    phi_defs: DefSites,
    phi_sites: Vec<(VReg, u32, u32)>,
    edits: FoldEdits,
    /// the nodes of the outcome tree at hand
    tree: Vec<OTree>,
    /// `phi_compare`'s: a value and its comparison result
    shadows: Vec<(VReg, VReg)>,
    /// (block, instruction)
    fact_sites: Vec<(u32, u32)>,
    moves: Vec<(usize, usize, u32)>,
    ndef: Vec<u32>,
    kn: Vec<Option<K>>,
    alias: Vec<u32>,
    outcome: Vec<bool>,
    phi_count: Vec<u32>,
    phi_nuse: Vec<u32>,
    arith_read: Vec<bool>,
    zw: Vec<u8>,
    width_rules: Vec<(VReg, WidthRule)>,
    fn_def: DefTab<u32>,
    def_inst: DefTab<(IOp, VReg, i64)>,
    cmp_def: DefTab<(Cond, bool, VReg, i64, bool)>,
    feq_def: DefTab<(Cond, bool, VReg, VReg)>,
    sel_def: DefTab<(VReg, VReg, VReg)>,
    xor1_def: DefTab<VReg>,
    conv_def: DefTab<(IntTy, VReg, usize, usize)>,
    bin_def: DefTab<(IOp, IntTy, VReg, i64, usize, usize)>,
}

// These are the transient parts of slot analysis only. The SlotScan returned
// to the caller owns its facts until the next mutation of the function.
#[derive(Default)]
struct SlotScratch {
    ndef: Vec<u32>,
    addr: Vec<(u32, i64)>,
    slot_defs: Vec<(u32, u32)>,
    relevant: Vec<(u32, u32)>,
    other_uses: Vec<VReg>,
    pending: Vec<(VReg, VReg, i64)>,
    addrs: Vec<(VReg, u32)>,
    first: Vec<u32>,
    derived: Vec<(i64, VReg, u32)>,
    sroa: SroaScratch,
}

#[derive(Default)]
struct SroaScratch {
    ok: Vec<bool>,
    root: Vec<u32>,
    delta: Vec<i64>,
    group_cells: Vec<SroaCell>,
    group_range: Vec<(u32, u32)>,
    depth: Vec<u32>,
    bad: Vec<Option<SroaReject>>,
    cells: Vec<(u32, i64, Mem)>,
    has_in: Vec<bool>,
    has_out: Vec<bool>,
    access_depth: Vec<u32>,
    copies: Vec<(u32, i64, i64, u32, bool)>,
    slot_regs: Vec<(usize, usize, u32)>,
    dirty: Vec<bool>,
    insts: Vec<Inst>,
    pos: Vec<u64>,
}

/// What `dce_with_reach` knows of a vreg, together: a walk over the operands touches one line each.
#[derive(Clone, Copy)]
struct ValueUse {
    uses: u32,
    /// the one block that reads it, or `NONE` / `MANY`
    use_block: u32,
    /// where its one definition in a reachable block is: the block (or `NONE` / `MANY`) ..
    def_block: u32,
    /// .. and the instruction
    def_at: u32,
}

const _: () = assert!(size_of::<ValueUse>() == 16 && !std::mem::needs_drop::<ValueUse>());

impl ValueUse {
    const NONE: u32 = u32::MAX;
    const MANY: u32 = u32::MAX - 1;
    const UNSEEN: ValueUse = ValueUse { uses: 0, use_block: Self::NONE, def_block: Self::NONE, def_at: 0 };

    #[inline]
    fn read_in(&mut self, block: u32) {
        self.use_block = if self.use_block == Self::NONE || self.use_block == block { block } else { Self::MANY };
    }
    #[inline]
    fn count_in(&mut self, block: u32) {
        self.uses += 1;
        self.read_in(block);
    }
    /// Its one definition's block and instruction.
    #[inline]
    fn def(&self) -> Option<(u32, u32)> {
        (self.def_block < Self::MANY).then_some((self.def_block, self.def_at))
    }
}

#[derive(Default)]
struct DceScratch {
    reach: Vec<bool>,
    stack: Vec<u32>,
    cnt: Vec<u32>,
    ndef: Vec<u32>,
    vals: Vec<ValueUse>,
    start: Vec<usize>,
    removed: Vec<bool>,
    work: Vec<(u32, u32)>,
    sink: SinkPlan,
    mask: Vec<u64>,
    live_in: Vec<u64>,
    // live_dce: per vreg its bit in the sets or the block that holds it, and when it was last live there
    idx: Vec<u32>,
    local_live: Vec<u32>,
    gen: Vec<u64>,
    kill: Vec<u64>,
    live: Vec<u64>,
    touches: Vec<Touch>,
    ends: Vec<u32>,
}

/// An instruction of `live_dce`'s that reads or writes tracked values, as bits of one word.
#[derive(Clone, Copy)]
struct Touch {
    inputs: u64,
    defs: u64,
    at: u32,
    /// every result is tracked
    only_multi: bool,
}

const _: () = assert!(size_of::<Touch>() == 24 && !std::mem::needs_drop::<Touch>());

#[derive(Default)]
struct CopyScratch {
    map_src: Vec<VReg>,
    map_ver: Vec<u32>,
    src_head: Vec<u32>,
    src_ver: Vec<u32>,
    readers: Vec<(u32, u32)>,
    /// the last stamp given out: the tables keep older ones from one body to the next
    ep: u32,
}

type ScratchSlot<T> = std::cell::Cell<Option<Box<T>>>;

relax_session::memo_local! {
    static SIMPLIFY_SCRATCH: ScratchSlot<SimplifyScratch>;
    static SLOT_SCRATCH: ScratchSlot<SlotScratch>;
    static DCE_SCRATCH: ScratchSlot<DceScratch>;
    static COPY_SCRATCH: ScratchSlot<CopyScratch>;
    static CSE_SCRATCH: ScratchSlot<CseScratch>;
    static FEATURE_DEFS: ScratchSlot<Vec<bool>>;
}

// Take the buffers out of TLS so a recursive compilation can borrow its own.
// Seed each retained Vec with scratch_ready: its allocation must outlive the
// compiler arena. Only the capacity is reused, never facts from a prior body.
struct Scratch<T: Default + ScratchBuffers + 'static> {
    slot: relax_session::memo_local::MemoLocal<ScratchSlot<T>>,
    value: Option<Box<T>>,
    keep: bool,
}

impl<T: Default + ScratchBuffers> Scratch<T> {
    fn take(slot: relax_session::memo_local::MemoLocal<ScratchSlot<T>>, keep: bool) -> Self {
        let value = if keep { slot.try_with(|s| s.take()).ok().flatten() } else { None };
        let value = value.unwrap_or_else(|| relax_base::zone_alloc::kept_with(Box::default));
        Self { slot, value: Some(value), keep }
    }

    fn get(&mut self, n: usize) -> &mut T {
        self.keep &= n <= 65536;
        self.value.as_deref_mut().unwrap()
    }
}

impl<T: Default + ScratchBuffers> Drop for Scratch<T> {
    fn drop(&mut self) {
        if self.keep && !std::thread::panicking() {
            if let Some(v) = &mut self.value {
                // (whatever the phase now: the run phase that filled a buffer may have ended)
                v.leave_domain();
                v.trim();
            }
            let _ = self.slot.try_with(|s| s.set(self.value.take()));
        }
    }
}

/// What one kept scratch may hold between functions. Lists of instructions, accesses and cells grow
/// with the body, not with its vregs and blocks: past this the buffers over SCRATCH_KEEP_LARGE
/// go, so a giant function leaves nothing pinned on each worker.
const SCRATCH_KEEP_BYTES: usize = 512 << 10;
const SCRATCH_KEEP_LARGE: usize = 16 << 10;

/// The buffers of a kept scratch.
trait ScratchBuffers {
    /// their capacity
    fn bytes(&self) -> usize;
    /// frees each buffer of more than SCRATCH_KEEP_LARGE bytes
    fn free_large(&mut self);
    /// frees each buffer a program domain holds: its heap ends before the thread does
    fn leave_domain(&mut self);
    fn trim(&mut self) {
        if self.bytes() > SCRATCH_KEEP_BYTES { self.free_large(); }
    }
}

impl<T> ScratchBuffers for Vec<T> {
    #[inline]
    fn bytes(&self) -> usize {
        self.capacity() * std::mem::size_of::<T>()
    }
    fn free_large(&mut self) {
        if self.bytes() > SCRATCH_KEEP_LARGE { *self = Vec::new(); }
    }
    fn leave_domain(&mut self) {
        if self.capacity() != 0 && relax_base::zone_alloc::domain_owns(self.as_ptr().cast()) { *self = Vec::new(); }
    }
}

/// `ScratchBuffers` of a struct, which names every field: its buffers, then what is none.
macro_rules! scratch_buffers {
    ($t:ty $([$($g:tt)*])? { $($f:ident),* $(; $($plain:ident),*)? }) => {
        impl $(<$($g)*>)? ScratchBuffers for $t {
            fn bytes(&self) -> usize {
                let Self { $($f,)* $($($plain: _,)*)? } = self;
                0 $(+ $f.bytes())*
            }
            fn free_large(&mut self) {
                let Self { $($f,)* $($($plain: _,)*)? } = self;
                $($f.free_large();)*
            }
            fn leave_domain(&mut self) {
                let Self { $($f,)* $($($plain: _,)*)? } = self;
                $($f.leave_domain();)*
            }
        }
    };
}
scratch_buffers!(DefTab<T> [T] { at, items; nv });
scratch_buffers!(DefSites { ends, sites });
scratch_buffers!(FoldEdits { edits, insts });
scratch_buffers!(SimplifyScratch {
    slot_free, reach, stack, phi_defs, phi_sites, edits, tree, shadows, fact_sites, moves, ndef, kn, alias, outcome, phi_count, phi_nuse, arith_read, fn_def,
    zw, width_rules, def_inst, cmp_def, feq_def, sel_def, xor1_def, conv_def, bin_def
});
scratch_buffers!(SlotScratch { ndef, addr, slot_defs, relevant, other_uses, pending, addrs, first, derived, sroa });
scratch_buffers!(SroaScratch {
    ok, root, delta, group_cells, group_range, depth, bad, cells, has_in, has_out, access_depth, copies, slot_regs, dirty, insts, pos
});
scratch_buffers!(DceScratch { reach, stack, cnt, ndef, vals, start, removed, work, sink, mask, live_in, idx, local_live, gen, kill, live, touches, ends });
scratch_buffers!(SinkPlan { npred, written, cand, remove; forward });
scratch_buffers!(CopyScratch { map_src, map_ver, src_head, src_ver, readers; ep });
scratch_buffers!(CseScratch { state, facts, work, runs, def_sites, is_header, npred, pad, counts, shared });
scratch_buffers!(ScopedCse {
    avail, vreg_avail_count, copies, vreg_copy_count, copy_source, undo;
    fifo_head, fifo_tail, bucket_head, bucket_tail, live_count, load_head, load_tail, recording
});
scratch_buffers!(Facts { fact, ub, lb, rel, undo, multi, multi_undo });

/// At least `len` entries, those there before as they were: for a table whose entries count only
/// under a stamp of their own.
fn stamped_vec<T: Clone>(v: &mut Vec<T>, len: usize, value: T) {
    if v.len() < len {
        relax_base::zone_alloc::kept_with(|| v.resize(len, value));
    }
}

fn reset_vec<T: Clone>(v: &mut Vec<T>, len: usize, value: T) -> &mut Vec<T> {
    scratch_ready(v, len);
    v.resize(len, value);
    v
}

// Include register operands which the immediate combiner rewrites before the width checks.
fn consumes_zero_width(i: &Inst, imm: bool) -> bool {
    match *i {
        Inst::Sel(..) | Inst::ICmpI(_, false, ..) => true,
        Inst::ICmp(_, false, ..) | Inst::IBin(IOp::And, ..) if imm => true,
        Inst::Conv(Conv::IntToInt(t), ..) if !t.signed => true,
        Inst::IBinI(IOp::And, _, _, _, m) if m > 0 && (m as u64 + 1).is_power_of_two() => true,
        Inst::IBin(IOp::Div | IOp::Rem, it, ..) if !it.signed => true,
        _ => false,
    }
}

// A width that can grow when another definition is reached.
#[derive(Clone, Copy)]
enum WidthRule {
    Min(VReg, VReg),
    Max(VReg, VReg),
    Cap(VReg, u8),
    Floor(VReg, u8),
    Div(VReg, u8),
}

impl WidthRule {
    #[inline]
    fn bits(self, zw: &[u8]) -> u8 {
        let w = |v: VReg| zw[v.0 as usize];
        match self {
            Self::Min(x, y) => w(x).min(w(y)),
            Self::Max(x, y) => w(x).max(w(y)),
            Self::Cap(x, bits) => w(x).min(bits),
            Self::Floor(x, bits) => w(x).max(bits),
            Self::Div(x, shift) => w(x).saturating_sub(shift),
        }
    }
}

// Zero means no definition seen. Widths only grow and include every reachable definition.
fn zero_widths(f: &Func, reach: &[bool], w32: bool, zw: &mut [u8], div_kn: Option<&[Option<K>]>, rules: &mut Vec<(VReg, WidthRule)>) {
    scratch_ready(rules, 1);
    for p in &f.params {
        let reference = w32 && f.has(p.vreg, NONNULL | HAS_DEREF);
        zw[p.vreg.0 as usize] = if reference { 32 } else { 64 };
    }
    // Apply each definition in program order. Only input-dependent
    // widths can change on subsequent sweeps.
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] { continue; }
        for i in b.insts {
            let mut rule = |d: VReg, r: WidthRule| {
                let bits = r.bits(zw);
                if bits < 64 { rules.push((d, r)); }
                (d, bits)
            };
            let (d, bits) = match *i {
                Inst::Load(Mem::Int(n, false), d, ..) | Inst::LoadX(Mem::Int(n, false), d, ..) => (d, (n * 8).min(64)),
                // wasm32 slot addresses are offsets into the 4 GB linear memory.
                Inst::SlotAddr(d, _) if w32 => (d, 32),
                // Lowering leaves divisors in registers until div_by_const
                // expands them. Record the bound before that rewrite.
                Inst::IBin(op @ (IOp::Div | IOp::Rem), U64, d, x, _)
                | Inst::IBinI(op @ (IOp::Div | IOp::Rem), U64, d, x, _) if div_kn.is_some() => {
                    let k = match *i {
                        Inst::IBinI(_, _, _, _, k) => k,
                        Inst::IBin(_, _, _, _, y) => match div_kn.unwrap()[y.0 as usize] {
                            Some(K::I(k)) => k,
                            _ => 0,
                        },
                        _ => unreachable!(),
                    };
                    match op {
                        IOp::Rem if k > 0 => (d, (64 - (k as u64 - 1).leading_zeros()) as u8),
                        IOp::Div if k > 1 => rule(d, WidthRule::Div(x, k.ilog2() as u8)),
                        _ => (d, 64),
                    }
                }
                // an unsigned narrow op's result is re-extended to its type
                Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::Shr | IOp::Div | IOp::Rem | IOp::Rotl, it, d, ..)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl | IOp::Shr | IOp::Div | IOp::Rem | IOp::Rotl, it, d, ..)
                | Inst::INeg(it, d, _) | Inst::INot(it, d, _) if !it.signed && it.bits < 64 => (d, it.bits),
                Inst::IBin(IOp::And, _, d, x, y) => rule(d, WidthRule::Min(x, y)),
                Inst::IBin(IOp::Or | IOp::Xor, _, d, x, y) | Inst::Sel(d, _, x, y) => rule(d, WidthRule::Max(x, y)),
                Inst::Conv(Conv::IntToInt(t), d, x) if !t.signed => rule(d, WidthRule::Cap(x, t.bits)),
                Inst::IBinI(IOp::And, _, d, x, m) if m >= 0 => rule(d, WidthRule::Cap(x, (64 - m.leading_zeros()) as u8)),
                Inst::IBinI(IOp::Shr, U64, d, x, k) if (0..64).contains(&k) => rule(d, WidthRule::Cap(x, 64 - k as u8)),
                Inst::IBinI(IOp::Xor | IOp::Or, _, d, x, k) if k >= 0 => rule(d, WidthRule::Floor(x, (64 - k.leading_zeros()) as u8)),
                Inst::Iconst(d, v) if v >= 0 => (d, (64 - v.leading_zeros()) as u8),
                Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) => (d, 1),
                Inst::Mov(d, x) => rule(d, WidthRule::Cap(x, 64)),
                _ => {
                    for_defs(&f.ops, i, |d| zw[d.0 as usize] = 64);
                    continue;
                }
            };
            let width = &mut zw[d.0 as usize];
            *width = (*width).max(bits);
        }
    }
    for _ in 1..8 {
        let mut grew = false;
        for &(d, rule) in rules.iter() {
            let bits = rule.bits(zw);
            let width = &mut zw[d.0 as usize];
            if bits > *width {
                *width = bits;
                grew = true;
            }
        }
        if !grew { return; }
    }
    // Still growing after eight sweeps: nothing is known.
    zw.fill(64);
}

/// Features used to skip passes that cannot match this body. A backwards edge is
/// necessary for a cycle in any block numbering (and can conservatively mark a DAG).
#[derive(Clone, Copy, Default, Debug)]
pub struct FuncFeatureMask(pub u32);

impl FuncFeatureMask {
    pub const HAS_LOOP: u32 = 1 << 0;
    pub const HAS_SLOTS: u32 = 1 << 1;
    pub const HAS_SLOT_COPY: u32 = 1 << 2;
    pub const HAS_FLOAT: u32 = 1 << 3;
    pub const HAS_VEC: u32 = 1 << 4;
    pub const HAS_CALL: u32 = 1 << 5;
    pub const HAS_MULTI_DEF: u32 = 1 << 6;
    pub const HAS_BYTE_STORE: u32 = 1 << 7;
    pub const HAS_NARROW_LOAD: u32 = 1 << 8;

    /// The features the body has now.
    pub fn scan(f: &Func) -> Self {
        let mut mask = Self::of_blocks(f, |b| b.insts.iter().fold(0, |m, i| m | op_mask_of(i)));
        let mut scratch = Scratch::take(FEATURE_DEFS, true);
        let defined = reset_vec(scratch.get(f.vregs.len()), f.vregs.len(), false);
        let mut define = |v: VReg| std::mem::replace(&mut defined[v.0 as usize], true);
        let mut repeated = f.param_vregs().any(&mut define);
        if !repeated {
            for i in f.blocks.iter().flat_map(|b| b.insts) {
                i.for_defs(&f.ops, |v| repeated |= define(v));
                if repeated { break; }
            }
        }
        if !repeated { mask.0 &= !Self::HAS_MULTI_DEF; }
        mask
    }

    /// `scan` from the blocks' operation masks, without reading an instruction: it may keep a
    /// feature whose last instruction is gone. The pipeline never gates on single definitions:
    /// HAS_MULTI_DEF stays set, which avoids constructing a definition table.
    pub fn conservative(f: &Func) -> Self {
        Self::of_blocks(f, |b| b.op_mask())
    }

    fn of_blocks(f: &Func, ops: impl Fn(BlockRef<'_>) -> u16) -> Self {
        let mut bits = Self::HAS_MULTI_DEF;
        for cls in &f.vregs {
            bits |= match cls.cls() {
                Cls::F32 | Cls::F64 => Self::HAS_FLOAT,
                // every vector operation has a vector-class operand or result
                Cls::V128 | Cls::V256 | Cls::V512 => Self::HAS_VEC,
                Cls::I => 0,
            };
        }
        let mut kinds = 0;
        for (bi, b) in f.blocks.iter().enumerate() {
            if b.term.succs(&f.ops).any(|s| s as usize <= bi) { bits |= Self::HAS_LOOP; }
            kinds |= ops(b);
        }
        for (kind, feature) in [(op::SLOT_ADDR, Self::HAS_SLOTS), (op::COPY, Self::HAS_SLOT_COPY), (op::CALL, Self::HAS_CALL),
            (op::FLOAT, Self::HAS_FLOAT), (op::NARROW_STORE, Self::HAS_BYTE_STORE), (op::NARROW_LOAD, Self::HAS_NARROW_LOAD)] {
            if kinds & kind != 0 { bits |= feature; }
        }
        if f.slots.is_empty() { bits &= !Self::HAS_SLOTS; }
        Self(bits)
    }

    /// A cached mask may keep features a rewrite removed. Verify every negative gate
    /// against the current body when pass verification is enabled.
    pub fn allows(self, f: &Func, bits: u32) -> bool {
        let present = self.has(bits);
        if !present && crate::rir::verify_passes_on() {
            assert!(!Self::scan(f).has(bits), "stale feature mask skipping {bits:#x} in {}", f.name());
        }
        present
    }

    pub fn has(self, bits: u32) -> bool { self.0 & bits == bits }
}

/// Whether arithmetic of type `t` is full-width address arithmetic (64-bit). Narrower results
/// truncate/wrap to `t`, which neither RIR's 64-bit memory offsets nor `Sym` addends do (32-bit
/// Wasm address folding happens in `wasm.rs` directly on wrapping `i32.add`).
#[inline]
fn pointer_wide(t: IntTy) -> bool {
    t.bits == 64
}

// Record a single definition during the caller's walk.
#[inline]
fn fold_fact(i: &Inst, ndef: &[u32],
             kn: &mut [Option<K>], alias: &mut [u32], def_inst: &mut DefTab<(IOp, VReg, i64)>) -> bool {
    let single = |v: VReg| ndef[v.0 as usize] == 1;
    match *i {
        Inst::Iconst(d, v) if single(d) => kn[d.0 as usize] = Some(K::I(v)),
        Inst::Fconst(d, v, w) if single(d) => kn[d.0 as usize] = Some(K::F(v, w)),
        Inst::Addr(d, a) if single(d) => kn[d.0 as usize] = Some(K::A(a)),
        Inst::Mov(d, s) if single(d) && single(s) => {
            alias[d.0 as usize] = s.0;
            return true;
        }
        Inst::IBinI(IOp::Add, t, d, a, k) if pointer_wide(t) && single(d) && single(a) => def_inst.set(d, (IOp::Add, a, k)),
        _ => {}
    }
    false
}

fn resolve_copies(alias: &mut [u32], kn: &mut [Option<K>]) {
    let nv = alias.len();
    // resolve alias chains
    for v in 0..nv {
        let mut r = alias[v];
        let mut guard = 0;
        while alias[r as usize] != r && guard < 64 {
            r = alias[r as usize];
            guard += 1;
        }
        alias[v] = r;
    }
    for v in 0..nv {
        if alias[v] != v as u32 && kn[v].is_none() {
            kn[v] = kn[alias[v] as usize];
        }
    }
}

// fold_fact aliases only single-definition Mov destinations. In reachable
// instructions every other definition therefore maps to itself, including
// call results. Leave the Mov destination alone too.
fn rename_copies(ops: &mut OpPool, inst: &mut Inst, alias: &[u32]) -> bool {
    let mut changed = false;
    let mut replace = |v: &mut VReg| {
        let r = alias[v.0 as usize];
        if v.0 != r {
            v.0 = r;
            changed = true;
        }
    };
    match inst {
        Inst::Mov(_, x) => replace(x),
        _ => inst.vregs_mut(ops, replace),
    }
    changed
}

fn salvage_folded_debug(f: &mut Func, ndef: &[u32], kn: &[Option<K>], alias: &[u32]) {
    let nv = alias.len();
    let single = |v: VReg| ndef[v.0 as usize] == 1;
    if !f.aux().dbg.is_empty() {
        // the debug table follows the renaming (and keeps folded constants)
        // (only the named vregs this round renames or knows, collected without a list of
        // every name: `Func::dbg_vregs` allocates per debug entry)
        let folds = |v: usize| v < nv && (alias[v] != v as u32 || ndef[v] == 1 && matches!(kn[v], Some(K::I(_) | K::F(..))));
        let mut named: Vec<u32> = Vec::new();
        for d in &f.aux().dbg {
            let leaves = match &d.loc {
                DbgLoc::Regs(r) => &r[..],
                DbgLoc::Mem(a, _) => std::slice::from_ref(a),
                DbgLoc::Slot(..) => &[],
            };
            named.extend(leaves.iter().filter(|v| **v != DBG_NONE && folds(v.0 as usize)).map(|v| v.0));
        }
        named.sort_unstable();
        named.dedup();
        let copies: Vec<(VReg, VReg)> = named.iter().filter(|&&v| alias[v as usize] != v).map(|&v| (VReg(v), VReg(alias[v as usize]))).collect();
        let consts: Vec<(VReg, i64)> = named.iter().filter(|&&v| single(VReg(v))).filter_map(|&v| match kn[v as usize] {
            Some(K::I(k)) => Some((VReg(v), k)),
            Some(K::F(bits, _)) => Some((VReg(v), bits as i64)),
            _ => None,
        }).collect();
        f.dbg_salvage(&copies, &consts);
    }
}

/// Whether the floating-point control/status register affects or observes `i` (rounding,
/// flush-to-zero, denormals-are-zero, or sticky MXCSR status flags). Sign operations and bit
/// casts touch raw bits alone.
fn reads_fp_env(i: &Inst) -> bool {
    matches!(i, Inst::FBin(..) | Inst::FCmp(..) | Inst::Conv(Conv::IntToF(..) | Conv::FToInt(..) | Conv::F32ToF64 | Conv::F64ToF32, ..))
        || matches!(i, Inst::FUnary(op, ..) if !matches!(op, FUn::Neg | FUn::Abs))
}

/// Matching predicate on `cse_expression`'s packed key.
#[inline]
fn cse_key_reads_fp_env(key: [u64; 3]) -> bool {
    match key[0] & 0xff {
        9 | 11 => true,
        10 => {
            let op = (key[0] >> 8) & 0xff;
            op != FUn::Neg as u64 && op != FUn::Abs as u64
        }
        12 => matches!((key[0] >> 8) & 0xff, 2..=5),
        _ => false,
    }
}

/// `fp_env`: the body writes the floating-point control register, so this compiler's own float
/// arithmetic does not tell what the body's gives.
fn fold_exact(inst: &Inst, kn: &[Option<K>], ro: Option<RoReader>, fp_env: bool) -> Option<(VReg, K)> {
    if fp_env && reads_fp_env(inst) { return None; }
    let kv = |v: VReg| kn[v.0 as usize];
    match inst {
        Inst::Mov(d, s) => kv(*s).map(|k| (*d, k)),
        Inst::IBin(op, it, d, x, y) => match (kv(*x), kv(*y)) {
            (Some(K::I(p)), Some(K::I(q))) => fold_ibin(*op, *it, p, q).map(|r| (*d, K::I(r))),
            (Some(K::A(p)), Some(K::I(q))) if *op == IOp::Add && pointer_wide(*it) => Some((*d, K::A(p.plus(q)))),
            (Some(K::I(p)), Some(K::A(q))) if *op == IOp::Add && pointer_wide(*it) => Some((*d, K::A(q.plus(p)))),
            _ => None,
        },
        Inst::IBinI(op, it, d, x, q) => match kv(*x) {
            Some(K::I(p)) => fold_ibin(*op, *it, p, *q).map(|r| (*d, K::I(r))),
            Some(K::A(p)) if *op == IOp::Add && pointer_wide(*it) => Some((*d, K::A(p.plus(*q)))),
            // x & 0, x * 0
            _ if *q == 0 && matches!(op, IOp::And | IOp::Mul) => Some((*d, K::I(0))),
            _ => None,
        },
        Inst::INeg(it, d, x) => match kv(*x) {
            Some(K::I(p)) => Some((*d, K::I(ext(p.wrapping_neg(), *it)))),
            _ => None,
        },
        Inst::IBit(o, d, x) => match kv(*x) {
            Some(K::I(p)) => Some((*d, K::I(bit_op(*o, p as u64) as i64))),
            _ => None,
        },
        Inst::INot(it, d, x) => match kv(*x) {
            Some(K::I(p)) => Some((*d, K::I(ext(!p, *it)))),
            _ => None,
        },
        Inst::ICmp(c, s, d, x, y) => match (kv(*x), kv(*y)) {
            (Some(K::I(p)), Some(K::I(q))) => Some((*d, K::I(cmp_i(*c, *s, p, q) as i64))),
            _ => None,
        },
        Inst::ICmpI(c, s, d, x, q) => match kv(*x) {
            Some(K::I(p)) => Some((*d, K::I(cmp_i(*c, *s, p, *q) as i64))),
            _ => None,
        },
        Inst::FBin(op, w, d, x, y) => match (kv(*x), kv(*y)) {
            (Some(K::F(p, _)), Some(K::F(q, _))) => Some((*d, K::F(fold_fbin(*op, *w, p, q), *w))),
            _ => None,
        },
        Inst::FUnary(op, w, d, x) => match kv(*x) {
            Some(K::F(p, _)) => Some((*d, K::F(fold_fun(*op, *w, p), *w))),
            _ => None,
        },
        Inst::Sel(d, c, x, y) => match kv(*c) {
            Some(K::I(p)) => kv(if p != 0 { *x } else { *y }).map(|k| (*d, k)),
            _ => None,
        },
        Inst::FCmp(c, w, d, x, y) => match (kv(*x), kv(*y)) {
            (Some(K::F(p, _)), Some(K::F(q, _))) => Some((*d, K::I(cmp_f(*c, fval(p, *w), fval(q, *w)) as i64))),
            _ => None,
        },
        Inst::Conv(c, d, x) => match kv(*x) {
            Some(K::A(p)) => matches!(c, Conv::IntToInt(t) if pointer_wide(*t)).then_some((*d, K::A(p))),
            Some(k) => fold_conv(*c, k).map(|r| (*d, r)),
            None => None,
        },
        Inst::Load(m, d, b, off) => match kv(*b) {
            Some(K::A(addr)) => {
                let at = addr.plus(*off as i64);
                let n = match m {
                    Mem::Int(n, _) => *n as u32,
                    Mem::F32 => 4,
                    Mem::F64 => 8,
                };
                match ro.map_or(RoRead::No, |rd| rd.read(at, n)) {
                    RoRead::Bytes(raw) => {
                        let k = match m {
                            Mem::Int(1, s) => K::I(if *s { raw as u8 as i8 as i64 } else { raw as u8 as i64 }),
                            Mem::Int(2, s) => K::I(if *s { raw as u16 as i16 as i64 } else { raw as u16 as i64 }),
                            Mem::Int(4, s) => K::I(if *s { raw as u32 as i32 as i64 } else { raw as u32 as i64 }),
                            Mem::Int(_, _) => K::I(raw as i64),
                            Mem::F32 => K::F(raw as u32 as u64, false),
                            Mem::F64 => K::F(raw, true),
                        };
                        Some((*d, k))
                    }
                    // The reader only returns Ptr for an exact
                    // pointer-width read. wasm32's unsigned pointer
                    // loads are symbolic addresses too; a signed
                    // 32-bit integer read still needs sign extension.
                    RoRead::Ptr(p) if matches!(m, Mem::Int(8, _) | Mem::Int(4, false)) => Some((*d, K::A(p))),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn fold_address_or_immediate(inst: Inst, kn: &[Option<K>], def_inst: &DefTab<(IOp, VReg, i64)>, imm: bool) -> Inst {
    match inst {
        Inst::Load(m, d, b, off) => match def_inst.get(b) {
            Some((IOp::Add, x, k)) if (i128::from(off) + i128::from(k)).abs() < (1 << 30) => Inst::Load(m, d, x, (off as i64 + k) as i32),
            _ => Inst::Load(m, d, b, off),
        },
        Inst::Store(m, b, off, s) => match def_inst.get(b) {
            Some((IOp::Add, x, k)) if (i128::from(off) + i128::from(k)).abs() < (1 << 30) => Inst::Store(m, x, (off as i64 + k) as i32, s),
            _ => Inst::Store(m, b, off, s),
        },
        Inst::IBin(op, it, d, x, y) if imm && op != IOp::Div && op != IOp::Rem && op != IOp::MulHi => {
            let fits = |k: Option<K>| match k {
                Some(K::I(v)) if v >= i32::MIN as i64 && v <= i32::MAX as i64 => Some(v),
                _ => None,
            };
            let commutative = matches!(op, IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor);
            if let Some(v) = fits(kn[y.0 as usize]) {
                Inst::IBinI(op, it, d, x, v)
            } else if commutative && fits(kn[x.0 as usize]).is_some() {
                Inst::IBinI(op, it, d, y, fits(kn[x.0 as usize]).unwrap())
            } else {
                Inst::IBin(op, it, d, x, y)
            }
        }
        Inst::ICmp(c, s, d, x, y) if imm => {
            let fits = |k: Option<K>| match k {
                Some(K::I(v)) if v >= i32::MIN as i64 && v <= i32::MAX as i64 => Some(v),
                _ => None,
            };
            if let Some(v) = fits(kn[y.0 as usize]) {
                Inst::ICmpI(c, s, d, x, v)
            } else if let Some(v) = fits(kn[x.0 as usize]) {
                Inst::ICmpI(swap_cond(c), s, d, y, v)
            } else {
                Inst::ICmp(c, s, d, x, y)
            }
        }
        other => other,
    }
}

/// One round between narrow rewrites. Keep debug names and the CFG in step with folded values.
pub fn simplify_fold_dce(f: &mut Func, ro: Option<RoReader>, imm: bool) -> bool {
    let nv = f.vregs.len();
    let mut guard = Scratch::take(SIMPLIFY_SCRATCH, !crate::stats::opt_env_off("-simplifyscratch"));
    let s = guard.get(nv.max(f.blocks.len()));
    scratch_ready(&mut s.reach, f.blocks.len());
    scratch_ready(&mut s.stack, f.blocks.len());
    let reach = &mut s.reach;
    reachable_into(f, reach, &mut s.stack);
    let ndef = reset_vec(&mut s.ndef, nv, 0u32);
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    for (b, _) in f.blocks.iter().zip(reach.iter()).filter(|(_, live)| **live) {
        for i in b.insts { i.for_defs(&f.ops, |d| ndef[d.0 as usize] += 1); }
    }
    let kn = reset_vec(&mut s.kn, nv, None);
    let alias = &mut s.alias;
    scratch_ready(alias, nv);
    alias.extend(0..nv as u32);
    let def_inst = s.def_inst.reset(nv);
    let (mut copies, mut fp_env) = (false, false);
    for (b, _) in f.blocks.iter().zip(reach.iter()).filter(|(_, live)| **live) {
        for i in b.insts {
            copies |= fold_fact(i, ndef, kn, alias, def_inst);
            fp_env |= matches!(i, Inst::FpEnv(true, _));
        }
    }
    if copies { resolve_copies(alias, kn); }
    let resolve = |v: VReg| VReg(alias[v.0 as usize]);
    let mut changed = false;
    for bi in (0..f.blocks.len()).filter(|&bi| reach[bi]) {
        let mut b = f.blocks.at_mut(bi);
        for inst in &mut *b.insts_mut() {
            if matches!(inst, any_call!()) {
                if copies { changed |= rename_copies(&mut f.ops, inst, alias); }
                continue;
            }
            let mut interesting = false;
            inst.for_uses(&f.ops, |v| interesting |= kn[resolve(v).0 as usize].is_some() || def_inst.get(resolve(v)).is_some());
            if !interesting && !matches!(inst, Inst::IBinI(IOp::And | IOp::Mul, _, _, _, 0)) {
                if copies { changed |= rename_copies(&mut f.ops, inst, alias); }
                continue;
            }
            let renamed = rename(&mut f.ops, inst, &resolve);
            let new = if let Some((d, k)) = fold_exact(&renamed, &kn, ro, fp_env) {
                if ndef[d.0 as usize] == 1 { kn[d.0 as usize] = Some(k); }
                const_inst(d, k)
            } else {
                fold_address_or_immediate(renamed, &kn, &def_inst, imm)
            };
            if let Inst::IBinI(IOp::Add, t, d, x, k) = new {
                if pointer_wide(t) && ndef[d.0 as usize] == 1 && ndef[x.0 as usize] == 1 { def_inst.set(d, (IOp::Add, x, k)); }
            }
            if *inst != new { *inst = new; changed = true; }
        }
        b.term.vregs_mut(&mut f.ops, |v| {
            let new = resolve(*v);
            changed |= *v != new;
            *v = new;
        });
        if let Term::Branch(c, t, e) = b.term {
            if let Some(K::I(k)) = kn[c.0 as usize] {
                b.term = Term::Jump(if k != 0 { t } else { e });
                changed = true;
            }
        }
    }
    salvage_folded_debug(f, ndef, kn, alias);
    changed |= local_copy_prop(f);
    changed |= dce(f);
    changed |= thread_jumps(f);
    changed | merge_blocks(f)
}

pub fn simplify(options: &relax_session::Options, f: &mut Func, ro: Option<RoReader>, imm: bool, cse: bool) {
    simplify_core(options, f, ro, imm, cse, 2);
    simplify_tail_combine(options, f);
}

/// Intermediate cleanup. Run the target-oriented combiners once after the last round.
pub fn simplify_core(options: &relax_session::Options, f: &mut Func, ro: Option<RoReader>, imm: bool, cse: bool, max_rounds: u8) {
    if verify_passes_on() {
        // (with its report checked)
        simplify_core_mut(options, f, ro, imm, cse, max_rounds);
    } else {
        simplify_core_in(options, f, ro, imm, cse, max_rounds);
    }
}

/// `simplify_core`, reporting what it changed for the analyses cached over `f`. Most of its
/// passes only say that they changed something, so the blocks' terminators before and after
/// decide between `InstsOnly` and `Cfg`.
pub fn simplify_core_mut(options: &relax_session::Options, f: &mut Func, ro: Option<RoReader>, imm: bool, cse: bool, max_rounds: u8) -> PassMut {
    let edges: Vec<u32> = cfg_shape(f).collect();
    let before = verify_passes_on().then(|| f.clone());
    let changed = simplify_core_in(options, f, ro, imm, cse, max_rounds);
    if !changed {
        if let Some(b) = before {
            assert!(same_body(&b, f), "relax: simplify changed {} and did not report it\n{}\n{}", f.name(), b.dump(), f.dump());
        }
        PassMut::Unchanged
    } else if cfg_shape(f).eq(edges) {
        PassMut::InstsOnly
    } else {
        PassMut::Cfg
    }
}

/// What the control-flow analyses read of `f`: per block its terminator's kind and successor
/// count, then the successors in order.
fn cfg_shape(f: &Func) -> impl Iterator<Item = u32> + '_ {
    f.blocks.iter().flat_map(|b| {
        let kind = match b.term {
            any_ret!() => 0,
            Term::Unreachable => 1,
            Term::Resume => 2,
            Term::Invoke(..) => 3,
            Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..) => 4,
        };
        std::iter::once(kind | (b.term.succs(&f.ops).count() as u32) << 3).chain(b.term.succs(&f.ops))
    })
}

/// The same registers, instructions and terminators.
fn same_body(a: &Func, b: &Func) -> bool {
    a.vregs.iter().map(|i| i.cls()).eq(b.vregs.iter().map(|i| i.cls())) && a.param_vregs().eq(b.param_vregs()) && a.blocks.len() == b.blocks.len()
        && a.blocks.iter().zip(&b.blocks).all(|(x, y)| {
            x.insts.len() == y.insts.len() && x.insts.iter().zip(y.insts).all(|(i, j)| a.ops.inst(i) == b.ops.inst(j)) && a.ops.term(&x.term) == b.ops.term(&y.term)
        })
}

/// Returns whether the registers, instructions or terminators changed.
fn simplify_core_in(options: &relax_session::Options, f: &mut Func, ro: Option<RoReader>, imm: bool, cse: bool, max_rounds: u8) -> bool {
    // (wider than a round's `changed`, which decides whether another round runs)
    let mut mutated = false;
    let nv_before = f.vregs.len();
    let tc = pass_clock();
    let mut guard = Scratch::take(SIMPLIFY_SCRATCH, !opt_off(options, "-simplifyscratch"));
    let scratch = guard.get(f.vregs.len().max(f.blocks.len()));
    // A slot's escape facts belong to this body and its active capture oracle.
    scratch.slot_free.clear();
    let initial_flags = compact_vregs_with_flags(f, !opt_off(options, "-compactskip"), &mut scratch.alias);
    // (a renumbered body has fewer registers)
    mutated |= f.vregs.len() != nv_before;
    if initial_flags.has_slot_addr {
        mutated |= merge_slot_addr_defs(f);
    }
    pass_time(14, tc);
    trace_opt(f, "simplify-start");
    let ic = !opt_off(options, "-ic");
    let (ic_conv, ic_phi, ic_sink, ic_nn) = (ic && !opt_off(options, "-icconv"), ic && !opt_off(options, "-icphi"), ic && !opt_off(options, "-icsink"), ic && !opt_off(options, "-icnn"));
    let int_to_f = !opt_off(options, "-inttof");
    let div_width = !opt_off(options, "-divwidth");
    let fast = !opt_off(options, "-foldfast");
    let subk = ic && !opt_off(options, "-subk");
    let sel01 = !opt_off(options, "-sel01");
    let notfold = !opt_off(options, "-notfold");
    let boolsel = !opt_off(options, "-boolsel");
    let selfold = !opt_off(options, "-selfold");
    let w32 = options.check_target.web() == Some(relax_session::options::PtrWidth::W32);
    // two rounds: a third and fourth changed code size by < 0.1% on the counter (6,941 vs
    // 6,945 KB) at ~25% of the optimiser's time
    let mut next_reach = None;
    // The graph's facts, over the stages and rounds that keep it: whatever changes a block or an
    // edge below drops them.
    let mut graph = FuncAnalysis::new();
    // A round is four stages. Each depends on the body alone, so once every stage after the last
    // one that changed it has seen this very body, the rest of the next round would not either.
    // RELAX_OPT=-roundcut: every round to its end (the differential test).
    let whole_rounds = opt_off(options, "-roundcut");
    let mut last_stage = u8::MAX;
    for _round in 0..max_rounds {
        // passes in a round may add vregs (div_by_const)
        let nv = f.vregs.len();
        let mutated_before = std::mem::take(&mut mutated);
        let tf = pass_clock();
        let scratch = guard.get(nv.max(f.blocks.len()));
        let reach = if let Some(reach) = &next_reach {
            reach
        } else {
            scratch_ready(&mut scratch.reach, f.blocks.len());
            scratch_ready(&mut scratch.stack, f.blocks.len());
            reachable_into(f, &mut scratch.reach, &mut scratch.stack);
            &scratch.reach
        };
        let mut has_vx = false;
        let mut has_sel = false;
        let mut has_cmp = false;
        let mut has_phi = false;
        let mut has_mov = false;
        let mut has_byte_store = false;
        let mut has_store = false;
        let mut fp_env = false;
        let mut loads = 0usize;
        let mut all_defs = true;
        let mut flags = initial_flags;
        let widths = |i: &Inst| consumes_zero_width(i, imm) || int_to_f && matches!(i, Inst::Conv(Conv::IntToF(U64, _), ..));
        // definition counts (params count as a definition)
        let ndef = reset_vec(&mut scratch.ndef, nv, 0u32);
        // known constants: of single-def vregs, and of those every definition of which is the same
        // integer constant (an Option's `None` tag, built on several paths)
        let kn = reset_vec(&mut scratch.kn, nv, None);
        // the instructions whose facts also need the final definition counts, in code order
        let fact_sites = &mut scratch.fact_sites;
        scratch_ready(fact_sites, 1);
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 1;
        }
        // another definition takes back what the first one told
        #[inline(always)]
        fn define(ndef: &mut [u32], kn: &mut [Option<K>], d: VReg) {
            let n = &mut ndef[d.0 as usize];
            if *n != 0 { kn[d.0 as usize] = None; }
            *n += 1;
        }
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] {
                all_defs &= b.insts.is_empty();
                flags.has_div_rem |= b.may_have(op::DIV_REM) && b.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::Div | IOp::Rem, ..)));
                continue;
            }
            for (ii, i) in b.insts.iter().enumerate() {
                let mut fact = false;
                // The feature checks already identify the result of these operations.
                let d = match *i {
                    Inst::Iconst(d, v) => {
                        let (n, k) = (&mut ndef[d.0 as usize], &mut kn[d.0 as usize]);
                        if *n == 0 {
                            *k = Some(K::I(v));
                        } else {
                            has_phi = true;
                            if *k != Some(K::I(v)) { *k = None; }
                        }
                        *n += 1;
                        continue;
                    }
                    Inst::Fconst(d, v, w) => {
                        if ndef[d.0 as usize] == 0 { kn[d.0 as usize] = Some(K::F(v, w)); }
                        d
                    }
                    Inst::Addr(d, a) => {
                        if ndef[d.0 as usize] == 0 { kn[d.0 as usize] = Some(K::A(a)); }
                        d
                    }
                    Inst::VX(_, d, ..) => { has_vx = true; fact = true; d }
                    Inst::Mov(d, _) => {
                        has_phi |= ndef[d.0 as usize] != 0;
                        has_mov = true;
                        fact = true;
                        d
                    }
                    Inst::Sel(d, ..) => {
                        has_phi |= ndef[d.0 as usize] != 0;
                        has_sel = true;
                        flags.needs_zw = true;
                        fact = true;
                        d
                    }
                    Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) => {
                        has_cmp = true;
                        flags.needs_zw = flags.needs_zw || widths(i);
                        fact = true;
                        d
                    }
                    Inst::IBin(op, _, d, ..) => {
                        flags.has_div_rem |= matches!(op, IOp::Div | IOp::Rem);
                        flags.needs_zw = flags.needs_zw || widths(i);
                        d
                    }
                    Inst::IBinI(op, _, d, _, k) => {
                        flags.needs_zw = flags.needs_zw || widths(i);
                        fact = matches!(op, IOp::Add | IOp::Sub | IOp::And) || op == IOp::Xor && k == 1;
                        d
                    }
                    Inst::Conv(c, d, _) => {
                        flags.needs_zw = flags.needs_zw || widths(i);
                        fact = matches!(c, Conv::IntToInt(_));
                        d
                    }
                    Inst::FnAddr(d, _) | Inst::FCmp(_, _, d, ..) => { fact = true; d }
                    Inst::Load(_, d, ..) => { loads += 1; d }
                    Inst::Store(m, ..) => {
                        has_store = true;
                        has_byte_store |= matches!(m, Mem::Int(1, _));
                        continue;
                    }
                    Inst::FpEnv(true, _) => { fp_env = true; continue; }
                    _ => {
                        if !has_store && matches!(i, Inst::CallExt(_)) { has_store = asm_contract(&f.ops, i).is_some(); }
                        for_defs(&f.ops, i, |d| define(ndef, kn, d));
                        continue;
                    }
                };
                define(ndef, kn, d);
                // (a vector operation's: vx_peep may make a copy of it)
                if fact { fact_sites.push((bi as u32, ii as u32)); }
            }
        }
        if has_vx {
            vx_peep(f, reach, ndef);
            // (it does not say what it changed)
            mutated = true;
            flags.needs_zw = f.blocks.iter().zip(reach).any(|(b, live)| *live && b.insts.iter().any(widths));
        }
        let single = |v: VReg, ndef: &Vec<u32>| ndef[v.0 as usize] == 1;
        let devirt = ro.is_some() && !crate::stats::opt_off(options, "-devirt");
        // copy aliases of single-def vregs
        let alias = &mut scratch.alias;
        scratch_ready(alias, nv);
        alias.extend(0..nv as u32);
        let def_inst = scratch.def_inst.reset(nv);
        // single-def integer compares: (cond, signed, a, b-or-imm, is_imm); operands must be
        // single-def too so the copy reads the same values
        let cmp_def = scratch.cmp_def.reset(nv);
        // single-def float `==` / `!=` of single-def operands: (cond, f64?, a, b). Only these two
        // negate each other on floats (`!=` is true when unordered; `!(a < b)` is not `a >= b`).
        let feq_def = scratch.feq_def.reset(nv);
        // single-def compare results (integer or float): 0 or 1. Only an integer compare asks
        let outcome = reset_vec(&mut scratch.outcome, if has_cmp { nv } else { 0 }, false);
        // single-def selects of single-def operands: (cond, a, b)
        let sel_def = scratch.sel_def.reset(nv);
        // `d = a ^ 1` (single defs): a compare outcome's negation, seen through by the select-tree fold
        let xor1_def = scratch.xor1_def.reset(nv);
        // IntToInt definitions also retain their source location: RIR operands can be
        // reassigned between the inner conversion and its use.
        let conv_def = scratch.conv_def.reset(if ic { nv } else { 0 });
        let bin_def = scratch.bin_def.reset(if ic { nv } else { 0 });
        // An eligible phi ends in an Iconst, Mov or Sel with an earlier
        // definition. Vector folding can introduce another Mov.
        let may_phi = ic_phi && has_cmp && (has_phi || has_vx);
        let phi_count = reset_vec(&mut scratch.phi_count, if may_phi { nv } else { 0 }, 0u32);
        let phi_sites = &mut scratch.phi_sites;
        scratch_ready(phi_sites, usize::from(may_phi));
        // uses per vreg (profitability of the phi-compare fold: only when the phi dies)
        let phi_nuse = reset_vec(&mut scratch.phi_nuse, if may_phi { nv } else { 0 }, 0u32);
        // Only build loop information when a constant-phi compare is otherwise eligible.
        let mut phi_loops = None;
        // vregs read only by arithmetic and stores (not by copies, compares, selects or
        // terminators, where a select of constants feeds the Ordering / phi folds): a 0/1 select
        // of them becomes its condition
        let arith_read = reset_vec(&mut scratch.arith_read, if has_sel { nv } else { 0 }, true);
        // single-def function addresses (devirtualised calls)
        let fn_def = scratch.fn_def.reset(nv);
        // uses and arithmetic reads, in the unreachable blocks too
        for (bi, b) in f.blocks.iter().enumerate().filter(|_| may_phi || has_sel) {
            b.term.for_uses(&f.ops, |u| {
                if may_phi { phi_nuse[u.0 as usize] += 1; }
                if has_sel { arith_read[u.0 as usize] = false; }
            });
            if !may_phi && !b.may_have(op::MOV | op::CMP | op::SEL) { continue; }
            let live = reach[bi];
            for (ii, i) in b.insts.iter().enumerate() {
                let nonarith = has_sel && matches!(i, Inst::Mov(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Sel(..));
                if may_phi || nonarith {
                    for_uses(&f.ops, i, |u| {
                        if may_phi { phi_nuse[u.0 as usize] += 1; }
                        if nonarith { arith_read[u.0 as usize] = false; }
                    });
                }
                if may_phi && live {
                    if let Inst::Iconst(d, _) | Inst::Mov(d, _) | Inst::Sel(d, ..) = *i {
                        phi_count[d.0 as usize] += 1;
                        phi_sites.push((d, bi as u32, ii as u32));
                    }
                }
            }
        }
        let mut copies = false;
        for &(bi, ii) in fact_sites.iter() {
            let (bi, ii) = (bi as usize, ii as usize);
            match f.blocks.insts(bi)[ii] {
                Inst::Mov(d, x) if single(d, ndef) && single(x, ndef) => {
                    alias[d.0 as usize] = x.0;
                    copies = true;
                }
                Inst::IBinI(op @ (IOp::Add | IOp::Sub | IOp::And), t, d, x, k) if single(d, ndef) => {
                    if op == IOp::Add && pointer_wide(t) && single(x, ndef) { def_inst.set(d, (op, x, k)); }
                    if ic { bin_def.set(d, (op, t, x, k, bi, ii)); }
                }
                Inst::IBinI(IOp::Xor, _, d, a, 1) if single(d, ndef) && single(a, ndef) => xor1_def.set(d, a),
                Inst::Conv(Conv::IntToInt(t), d, x) if ic && single(d, ndef) => conv_def.set(d, (t, x, bi, ii)),
                Inst::FnAddr(d, id) if id != u32::MAX && single(d, ndef) => fn_def.set(d, id),
                Inst::FCmp(c, w, d, a, b2) if has_cmp && single(d, ndef) => {
                    outcome[d.0 as usize] = true;
                    if !fp_env && matches!(c, Cond::Eq | Cond::Ne) && single(a, ndef) && single(b2, ndef) { feq_def.set(d, (c, w, a, b2)); }
                }
                Inst::ICmpI(c, sg, d, a, k) if single(d, ndef) => {
                    outcome[d.0 as usize] = true;
                    if single(a, ndef) { cmp_def.set(d, (c, sg, a, k, true)); }
                }
                Inst::ICmp(c, sg, d, a, b2) if single(d, ndef) => {
                    outcome[d.0 as usize] = true;
                    if single(a, ndef) && single(b2, ndef) { cmp_def.set(d, (c, sg, a, b2.0 as i64, false)); }
                }
                Inst::Sel(d, c, a, b2) if single(d, ndef) && single(c, ndef) && single(a, ndef) && single(b2, ndef) => sel_def.set(d, (c, a, b2)),
                _ => {}
            }
        }
        // Most multi-definition values are never compared. Keep the
        // original sites until the first eligible comparison actually
        // needs them, including the sources of any intervening copies.
        let phi_defs = &mut scratch.phi_defs;
        let mut have_phi_defs = false;
        if copies { resolve_copies(alias, kn); }
        let zw = reset_vec(&mut scratch.zw, if flags.needs_zw { nv } else { 0 }, 0);
        if flags.needs_zw {
            zero_widths(f, reach, w32, zw, div_width.then_some(kn), &mut scratch.width_rules);
        }
        salvage_folded_debug(f, ndef, kn, alias);
        let selfold = selfold && !sel_def.items.is_empty();
        let mut changed = false;
        let mut edges_changed = false;
        let edits = &mut scratch.edits;
        edits.ready();
        let (tree, shadows) = (&mut scratch.tree, &mut scratch.shadows);
        // memmoves of a known small size, expanded after the walk: (block, index, size)
        let moves = &mut scratch.moves;
        scratch_ready(moves, 1);
        let mut sret_slots = None;
        let a = |v: VReg| VReg(alias[v.0 as usize]);
        for bi in 0..f.blocks.len() {
            if !reach[bi] {
                continue;
            }
            for ii in 0..f.blocks.insts(bi).len() {
                let mut inst = f.blocks.insts(bi)[ii];
                if matches!(inst, any_call!()) {
                    if copies && rename_copies(&mut f.ops, &mut inst, alias) {
                        f.blocks.at_mut(bi).set(ii, inst);
                        changed = true;
                    }
                    if matches!(inst, Inst::CallFn(..)) { continue; }
                    let Some(CallRef { callee, args, rets, .. }) = f.ops.as_call(&inst) else { unreachable!() };
                    match callee {
                        Callee::Indirect(v) => {
                            // Only a FnAddr or a pointer read from immutable
                            // data is stable. A direct slot still follows edits.
                            let known = fn_def.get(v).or_else(|| match kn[v.0 as usize] {
                                Some(K::A(p)) if devirt && p.off == 0 => ro.and_then(|rd| rd.fn_slot(p)),
                                _ => None,
                            });
                            if let Some(id) = known {
                                f.used_features |= IrFeature::DevirtIc.bit();
                                // (what one call tells of the slot holds of every call to it)
                                let sret = sret_slots.get_or_insert_with(|| f.sret_slots()).contains(&id);
                                let inst = &mut *f.blocks.inst_mut(bi, ii);
                                f.ops.set_callee(inst, Callee::Fn(id));
                                if sret { f.ops.set_call_flags(inst, CALL_SRET); }
                                changed = true;
                            }
                        }
                        Callee::Host(m) if rets.is_empty() && args.len() == 3 => {
                            if let Some(K::I(n)) = kn[args[2].0 as usize] {
                                if (0..=INLINE_COPY_MAX).contains(&n) {
                                    if let Some((copy, mov)) = mem_fns() {
                                        if m == copy {
                                            f.blocks.at_mut(bi).set(ii, Inst::Copy(args[0], args[1], n as u32));
                                            changed = true;
                                        } else if m == mov {
                                            // All loads must precede any store on overlap.
                                            moves.push((bi, ii, n as u32));
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                // A copy alone only needs a rename, not the fold rules.
                let candidate = match inst {
                    Inst::IBin(op, _, _, x, y) => !fast || op == IOp::Sub && subk
                        || kn[a(x).0 as usize].is_some() || kn[a(y).0 as usize].is_some(),
                    Inst::ICmp(_, _, _, x, y) => !fast || a(x) == a(y)
                        || kn[a(x).0 as usize].is_some() || kn[a(y).0 as usize].is_some(),
                    Inst::IBinI(op, _, _, x, k) => !fast || kn[a(x).0 as usize].is_some()
                        || matches!(op, IOp::And | IOp::Mul) || k == 0 || k == 1 && matches!(op, IOp::Xor | IOp::Div),
                    Inst::Conv(c, _, x) => !fast || kn[a(x).0 as usize].is_some() || matches!(c, Conv::IntToInt(_) | Conv::IntToF(U64, _)),
                    Inst::ICmpI(..) | Inst::Sel(..) => true,
                    Inst::Mov(_, x) | Inst::INeg(_, _, x) | Inst::INot(_, _, x) | Inst::IBit(_, _, x)
                    | Inst::FUnary(_, _, _, x) => kn[a(x).0 as usize].is_some(),
                    Inst::Load(_, _, x, _) => def_inst.get(a(x)).is_some() || matches!(kn[a(x).0 as usize], Some(K::A(_))),
                    Inst::Store(_, x, ..) => def_inst.get(a(x)).is_some(),
                    // No reads to rename. Only single-definition moves have aliases.
                    Inst::SlotAddr(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..)
                    | Inst::VConst(..) => continue,
                    Inst::Copy(..) => false,
                    _ => {
                        let mut interesting = false;
                        for_uses(&f.ops, &inst, |u| interesting |= kn[a(u).0 as usize].is_some() || def_inst.get(a(u)).is_some());
                        interesting
                    }
                };
                if !candidate {
                    if copies && rename_copies(&mut f.ops, &mut inst, alias) {
                        f.blocks.at_mut(bi).set(ii, inst);
                        changed = true;
                    }
                    continue;
                }
                let mut new = inst;
                if copies {
                    match inst {
                        Inst::Mov(..) | Inst::IBin(..) | Inst::IBinI(..) | Inst::ICmp(..) | Inst::ICmpI(..)
                        | Inst::Sel(..) | Inst::Conv(..) | Inst::Load(..) | Inst::Store(..) => {
                            rename_copies(&mut f.ops, &mut new, alias);
                        }
                        _ => new = rename(&mut f.ops, &inst, &a),
                    }
                }
                let folded = match new {
                    Inst::ICmpI(_, _, _, x, _) | Inst::Conv(_, _, x) | Inst::Sel(_, x, ..) if kn[x.0 as usize].is_none() => None,
                    Inst::Store(..) => None,
                    _ => fold_exact(&new, kn, ro, fp_env),
                };
                if let Some((d, k)) = folded {
                    if matches!(new, Inst::Load(..)) { loads = loads.saturating_sub(1); }
                    new = const_inst(d, k);
                    if single(d, ndef) && kn[d.0 as usize].is_none() {
                        kn[d.0 as usize] = Some(k);
                    }
                } else {
                    // address arithmetic into load/store offsets; immediates
                    new = match new {
                        Inst::Sel(d, c, x, y) if matches!(kn[c.0 as usize], Some(K::I(_))) => match kn[c.0 as usize] {
                            Some(K::I(p)) if p != 0 => Inst::Mov(d, x),
                            _ => Inst::Mov(d, y),
                        },
                        Inst::Sel(d, _, x, y) if x == y => Inst::Mov(d, x),
                        // c ? 1 : 0 of a 0/1 value (a compare): c itself, c ? 0 : 1 is c ^ 1
                        // (`count += is_less as usize` after an Ordering became a select)
                        Inst::Sel(d, c, x, y)
                            if zw[c.0 as usize] == 1 && arith_read[d.0 as usize] && f.cls(d) == Cls::I && sel01 && matches!((kn[x.0 as usize], kn[y.0 as usize]), (Some(K::I(1)), Some(K::I(0))) | (Some(K::I(0)), Some(K::I(1)))) =>
                        {
                            if kn[x.0 as usize] == Some(K::I(1)) {
                                Inst::Mov(d, c)
                            } else {
                                Inst::IBinI(IOp::Xor, U64, d, c, 1)
                            }
                        }
                        i @ (Inst::IBin(..) | Inst::ICmp(..) | Inst::Load(..) | Inst::Store(..)) => fold_address_or_immediate(i, kn, def_inst, imm),
                        other => other,
                    };
                    // Each rule sees what the ones before it left. A rule turns its instruction into another
                    // kind only for the later stages: the first match may leave a select's compare to the
                    // second, and that one a negation to the last.
                    match new {
                        // (x + k) - x -> k and x - (x + k) -> -k (wrapping 64-bit arithmetic, x one
                        // value; LLVM InstSimplify): `data[i..i + 8]` is 8 long, so `try_into::<[u8; 8]>`
                        // is always Ok -- the Err path, its tag store and reload and the default's fill
                        // stayed in every BitReader::peek
                        Inst::IBin(IOp::Sub, it, d, a, b) if subk => {
                            let off = |s: VReg, x: VReg| match bin_def.get(s) {
                                Some((op @ (IOp::Add | IOp::Sub), t, y, k, sb, si)) if y == x && t.bits == 64 && unchanged_since(f, ndef, x, s, (sb, si), (bi, ii)) => Some(if op == IOp::Add { k } else { k.wrapping_neg() }),
                                _ => None,
                            };
                            let k = if it.bits != 64 { None } else if let Some(k) = off(a, b) { Some(k) } else { off(b, a).map(|k| k.wrapping_neg()) };
                            if let Some(k) = k {
                                new = Inst::Iconst(d, k);
                                if single(d, ndef) {
                                    kn[d.0 as usize] = Some(K::I(k));
                                }
                            }
                        }
                        // x * 1.0, 1.0 * x, x / 1.0, x - 0.0, x + -0.0, -0.0 + x: x itself (exact in
                        // IEEE arithmetic, a NaN's payload aside, which Rust leaves unspecified;
                        // LLVM's instsimplify does the same) -- `Vec4 { w: 1.0, .. }` through a matrix
                        // (not under Options::nan_exact: the op quiets a signaling NaN, the fold would not;
                        // nor in a body that writes the control register: the op flushes a denormal)
                        Inst::FBin(op, w, d, x, y) if !options.nan_exact && !fp_env => {
                            let kf = |v: VReg| match kn[v.0 as usize] {
                                Some(K::F(b, _)) => Some(b),
                                _ => None,
                            };
                            let (one, nz) = if w { (1.0f64.to_bits(), (-0.0f64).to_bits()) } else { (1.0f32.to_bits() as u64, (-0.0f32).to_bits() as u64) };
                            let same = match op {
                                FOp::Mul | FOp::Div if kf(y) == Some(one) => Some(x),
                                FOp::Mul if kf(x) == Some(one) => Some(y),
                                FOp::Sub if kf(y) == Some(0) => Some(x),
                                FOp::Add if kf(y) == Some(nz) => Some(x),
                                FOp::Add if kf(x) == Some(nz) => Some(y),
                                _ => None,
                            };
                            if let Some(v) = same {
                                new = Inst::Mov(d, v);
                            }
                        }
                        // With a clear sign bit the signed conversion has the same
                        // result, including rounding, for both float widths.
                        Inst::Conv(Conv::IntToF(U64, wide), d, x) if int_to_f && (1..=63).contains(&zw[x.0 as usize]) => new = Inst::Conv(Conv::IntToF(I64, wide), d, x),
                        // a zero-extension or mask of a value already that narrow
                        Inst::Conv(Conv::IntToInt(t), d, x) => {
                            if !t.signed && zw[x.0 as usize] <= t.bits {
                                new = Inst::Mov(d, x);
                            } else if ic_conv {
                                if let Some((t1, y, cb, ci)) = conv_def.get(x) {
                                    if t == t1 {
                                        new = Inst::Mov(d, x);
                                    } else if t.bits <= t1.bits && unchanged_between(f, ndef, y, (cb, ci), (bi, ii)) {
                                        new = Inst::Conv(Conv::IntToInt(t), d, y);
                                    }
                                }
                            }
                        }
                        // such a mask, or a compare result (0 / 1) masked with 1
                        Inst::IBinI(IOp::And, _, d, x, m) => {
                            if m > 0 && (m as u64 + 1).is_power_of_two() && zw[x.0 as usize] as u32 <= 64 - (m as u64).leading_zeros() || m == 1 && cmp_def.get(x).is_some() {
                                new = Inst::Mov(d, x);
                            }
                        }
                        // `(y ^ 1) ^ 1`: y
                        Inst::IBinI(IOp::Xor, _, d, x, 1) => {
                            if let Some(y) = xor1_def.get(x) {
                                new = Inst::Mov(d, y);
                            }
                        }
                        // x <=> x
                        Inst::ICmp(c, _, d, x, y) if x == y => {
                            let v = matches!(c, Cond::Eq | Cond::Le | Cond::Ge) as i64;
                            new = Inst::Iconst(d, v);
                            if single(d, ndef) {
                                kn[d.0 as usize] = Some(K::I(v));
                            }
                        }
                        Inst::ICmpI(..) => {
                            // an unsigned compare of a narrow value with a constant beyond its range
                            if let Inst::ICmpI(c, false, d, x, k) = new {
                                let wx = zw[x.0 as usize];
                                if wx < 63 && k >= 0 {
                                    let max = (1u64 << wx) - 1;
                                    let r = match c {
                                        Cond::Lt if max < k as u64 => Some(1),
                                        Cond::Le if max <= k as u64 => Some(1),
                                        Cond::Ge if max < k as u64 => Some(0),
                                        Cond::Gt if max <= k as u64 => Some(0),
                                        Cond::Eq if max < k as u64 => Some(0),
                                        Cond::Ne if max < k as u64 => Some(1),
                                        _ => None,
                                    };
                                    if let Some(v) = r {
                                        new = Inst::Iconst(d, v);
                                        if single(d, ndef) {
                                            kn[d.0 as usize] = Some(K::I(v));
                                        }
                                    }
                                }
                            }
                            // unsigned compares with 0 / 1 that are equality tests
                            if let Inst::ICmpI(c, false, d, x, k) = new {
                                new = match (c, k) {
                                    (Cond::Le, 0) | (Cond::Lt, 1) => Inst::ICmpI(Cond::Eq, false, d, x, 0),
                                    (Cond::Gt, 0) | (Cond::Ge, 1) => Inst::ICmpI(Cond::Ne, false, d, x, 0),
                                    _ => new,
                                };
                            }
                            // a compare outcome tested against 0 / 1: the outcome itself, or its negation
                            // as one compare (`!(a < b)` is `a >= b`; `!!c` is c)
                            if let (Inst::ICmpI(cc @ (Cond::Eq | Cond::Ne), _, d, x, k @ (0 | 1)), true) = (&new, notfold) {
                                let (cc, d, x, k) = (*cc, *d, *x, *k);
                                if outcome[x.0 as usize] {
                                    let inner = match cmp_def.get(x) {
                                        Some((Cond::Eq, _, y, 0, true)) if outcome[y.0 as usize] => Some(y),
                                        _ => None,
                                    };
                                    if (cc == Cond::Ne) == (k == 0) {
                                        new = Inst::Mov(d, x);
                                    } else if let Some(y) = inner {
                                        new = Inst::Mov(d, y);
                                    } else if let Some((c, sg, a, b2, imm)) = cmp_def.get(x) {
                                        new = if imm { Inst::ICmpI(c.not(), sg, d, a, b2) } else { Inst::ICmp(c.not(), sg, d, a, VReg(b2 as u32)) };
                                    } else if let Some((c, w, a, b2)) = feq_def.get(x) {
                                        new = Inst::FCmp(c.not(), w, d, a, b2);
                                    }
                                }
                            }
                        }
                        Inst::Sel(..) => {
                            // a select on a negated (or re-tested) outcome selects on the outcome itself
                            if let (Inst::Sel(d, x, p, q), true) = (&new, notfold) {
                                let (d, x, p, q) = (*d, *x, *p, *q);
                                if let Some((cc @ (Cond::Eq | Cond::Ne), _, c, 0, true)) = cmp_def.get(x) {
                                    if outcome[c.0 as usize] {
                                        new = if cc == Cond::Eq { Inst::Sel(d, c, q, p) } else { Inst::Sel(d, c, p, q) };
                                    }
                                }
                            }
                            // a boolean select of two compares of the same operands is one compare:
                            // `c1 ? 0 : c2` is `!c1 && c2`, `c1 ? c2 : 0` is `c1 && c2`, `c1 ? 1 : c2` is
                            // `c1 || c2`, `c1 ? c2 : 1` is `!c1 || c2` (`a < b ? Less : (a != b)` read as
                            // `== Greater` is `a > b`)
                            if let (Inst::Sel(d, c1, x, y), true) = (&new, boolsel) {
                                let (d, c1, x, y) = (*d, *c1, *x, *y);
                                let kv = |v: VReg| match kn[v.0 as usize] {
                                    Some(K::I(k @ (0 | 1))) => Some(k),
                                    _ => None,
                                };
                                let arm = match (kv(x), kv(y)) {
                                    (Some(k), None) => Some((true, k, y)),
                                    (None, Some(k)) => Some((false, k, x)),
                                    _ => None,
                                };
                                if let (Some((const_first, k, c2)), Some(k1)) = (arm, cmp_def.get(c1)) {
                                    if let Some(k2) = cmp_def.get(c2) {
                                        let not = |t: (Cond, bool, VReg, i64, bool)| (t.0.not(), t.1, t.2, t.3, t.4);
                                        // the constant 1 makes an `or` of the terms, 0 an `and` (the
                                        // negation of the `or` of the negations); c1 is negated when
                                        // the constant's arm is not the one the operator reads it in
                                        let or = k == 1;
                                        let c1_term = if const_first == or { k1 } else { not(k1) };
                                        let u = if or { cond_union(c1_term, k2) } else { cond_union(not(c1_term), not(k2)).map(Cond::not) };
                                        if let Some(u) = u {
                                            let (_, sg, a, b2, imm) = k1;
                                            new = if imm { Inst::ICmpI(u, sg, d, a, b2) } else { Inst::ICmp(u, sg, d, a, VReg(b2 as u32)) };
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    match new {
                        Inst::ICmpI(..) => {
                            // a compare of a two-level select tree of constants and compare outcomes (an
                            // Ordering made branch-free: `c1 ? -1 : (c2 ? 0 : 1)` or `lt ? -1 : ne`, maybe
                            // narrowed to i8 by a conversion or a low mask), against a constant: the tree
                            // of the compare's outcomes, each a constant 0 / 1, an outcome or its negation
                            // (LLVM foldICmpSelect); the select folds below merge it into one compare
                            // (`ord == Greater` -> `!(a <= b)`), a tree of equal outcomes is a constant
                            // (`(lt ? -1 : ne) as u8 != 254`, Option<Ordering>'s niche test)
                            if let (Inst::ICmpI(cc, sg, d, x, k), true) = (&new, selfold) {
                                let (cc, sg, d, x, k) = (*cc, *sg, *d, *x, *k);
                                let low_mask = |m: i64| m > 0 && (m as u64 + 1).is_power_of_two();
                                // the narrowing steps between the select and the compare (innermost last):
                                // conversions below 64 bits and low masks (`ord as i8 as u8`)
                                let mut narrow = [U64; 4];
                                let mut len = 0;
                                let mut root = x;
                                while len < narrow.len() && single(root, ndef) {
                                    match (conv_def.get(root), bin_def.get(root)) {
                                        (Some((t, y, _, _)), _) if t.bits < 64 => {
                                            narrow[len] = t;
                                            root = y;
                                        }
                                        (_, Some((IOp::And, _, y, m, _, _))) if low_mask(m) => {
                                            narrow[len] = IntTy { bits: (64 - (m as u64).leading_zeros()) as u8, signed: false };
                                            root = y;
                                        }
                                        _ => break,
                                    }
                                    len += 1;
                                }
                                let narrow = &narrow[..len];
                                // a leaf's outcome: Ok(0 / 1) a constant, Err((v, negated)) the 0 / 1 value v
                                // (a compare result) or its negation
                                let cmp_k = |kv: i64| cmp_i(cc, sg, narrow.iter().rev().fold(kv, |v, t| crate::bitops::ext(v, *t)), k) as i64;
                                let leaf = |v: VReg| -> Option<Result<i64, (VReg, bool)>> {
                                    match kn[v.0 as usize] {
                                        Some(K::I(kv)) => Some(Ok(cmp_k(kv))),
                                        _ if zw[v.0 as usize] == 1 && single(v, ndef) => {
                                            // `y ^ 1` of an outcome y: y, negated
                                            let (v, neg) = match xor1_def.get(v) {
                                                Some(y) if zw[y.0 as usize] == 1 => (y, true),
                                                _ => (v, false),
                                            };
                                            match (cmp_k(0), cmp_k(1)) {
                                                (o0, o1) if o0 == o1 => Some(Ok(o0)),
                                                (0, _) => Some(Err((v, neg))),
                                                _ => Some(Err((v, !neg))),
                                            }
                                        }
                                        _ => None,
                                    }
                                };
                                if let Some((_, a1, b1)) = sel_def.get(root).filter(|_| single(root, ndef)) {
                                    let konst = |v: VReg| matches!(kn[v.0 as usize], Some(K::I(_)));
                                    scratch_ready(tree, OTREE_NODES);
                                    match otree(root, 4, sel_def, ndef, &leaf, tree).map(|t| (t, tree[t as usize])) {
                                        // every outcome the same: a constant
                                        Some((_, OTree::L(Ok(kv)))) => {
                                            new = Inst::Iconst(d, kv);
                                            if single(d, ndef) {
                                                kn[d.0 as usize] = Some(K::I(kv));
                                            }
                                        }
                                        // a select of two constants: the select-of-constants folds below (and
                                        // the phi distribution) take it
                                        Some((t, _)) if !(konst(a1) && konst(b1)) => {
                                            let first = edits.insts.len();
                                            let top = emit_otree(f, &mut edits.insts, tree, t);
                                            edits.close(bi, ii, 0, first, f.blocks.pos(bi).at(ii));
                                            new = Inst::Mov(d, top);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            // `(c ? k1 : k2) == k` with constants k1 != k2: c itself (or !c); c is a
                            // compare result (0 / 1)
                            if let Inst::ICmpI(cc @ (Cond::Eq | Cond::Ne), _, d, x, k) = new {
                                if let Some((c, a, b)) = sel_def.get(x) {
                                    if let (Some(K::I(ka)), Some(K::I(kb)), Some(_)) = (kn[a.0 as usize], kn[b.0 as usize], cmp_def.get(c)) {
                                        if ka != kb && (k == ka || k == kb) {
                                            let is_c = (k == ka) == (cc == Cond::Eq);
                                            new = if is_c { Inst::Mov(d, c) } else { Inst::IBinI(IOp::Xor, U64, d, c, 1) };
                                        }
                                    }
                                }
                            }
                            if ic_phi {
                                // A compare of an Ordering-like phi of constants, optionally
                                // narrowed first: distribute the compare over its assignments.
                                if let Inst::ICmpI(cc, signed, d, x, k) = new {
                                    let (root, narrow, snapshot) = match conv_def.get(x) {
                                        Some((t, y, cb, ci)) if t.bits < 64 => (y, Some(t), Some((cb, ci))),
                                        _ => (x, None, None),
                                    };
                                    // only when the phi has no other use: otherwise its constants stay
                                    // live next to the compare's (markdown +5%, splash_parse +2% at O1)
                                    let dies = (root.0 as usize) < phi_nuse.len() && phi_nuse[root.0 as usize] == 1 && (narrow.is_none() || phi_nuse.get(x.0 as usize) == Some(&1));
                                    let eligible = dies && ndef[root.0 as usize] > 1 && phi_count[root.0 as usize] == ndef[root.0 as usize];
                                    if eligible && !have_phi_defs {
                                        phi_defs.fill(nv, phi_sites);
                                        have_phi_defs = true;
                                    }
                                    if eligible && const_phi(f, phi_defs, ndef, root, 0) {
                                        let (depth, header) = phi_loops.get_or_insert_with(|| {
                                            let (depth, header) = graph.loop_shape(f);
                                            (depth.to_vec(), header.to_vec())
                                        });
                                        let at = snapshot.unwrap_or((bi, ii));
                                        // Loop-carried shadows add assignments/register pressure in the
                                        // hot loop (llm_host). Keep only per-iteration Ordering-like phis.
                                        if (snapshot.is_none() || defs_in_same_iteration(f, depth, header, &[at], (bi, ii)))
                                            && phi_in_same_iteration(f, phi_defs, kn, root, at, depth, header)
                                        {
                                            scratch_ready(shadows, 1);
                                            let mut b = phi_compare(f, phi_defs, kn, root, cc, signed, k, narrow, shadows, edits);
                                            if let Some((cb, ci)) = snapshot {
                                                let saved = f.vreg(Cls::I);
                                                fold_insert(f, edits, cb, ci, Inst::Mov(saved, b));
                                                b = saved;
                                            }
                                            new = Inst::Mov(d, b);
                                        }
                                    }
                                }
                                // ((x - c1) & (2^n - 1)) == 0 -> (x & (2^n - 1)) == (c1 & mask).
                                if let Inst::ICmpI(cc @ (Cond::Eq | Cond::Ne), signed, d, a, 0) = new {
                                    if let Some((IOp::And, mt, s, m, _, _)) = bin_def.get(a) {
                                        if m > 0 && (m as u64 + 1).is_power_of_two() {
                                            if let Some((op @ (IOp::Add | IOp::Sub), st, x, c, sb, si)) = bin_def.get(s) {
                                                let bits = (64 - (m as u64).leading_zeros()) as u8;
                                                if bits <= mt.bits && bits <= st.bits {
                                                    let a2 = f.vreg(Cls::I);
                                                    // Capture x where the subtraction read it; x itself may be mutable.
                                                    fold_insert(f, edits, sb, si, Inst::IBinI(IOp::And, U64, a2, x, m));
                                                    let c1 = if op == IOp::Add { c.wrapping_neg() } else { c };
                                                    new = Inst::ICmpI(cc, signed, d, a2, c1 & m);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Inst::Sel(..) => {
                            // a select on `c ? k1 : k2` (constants, one of them 0): a select on c, the
                            // arms swapped when k1 is the 0
                            if let (Inst::Sel(d, x, p, q), true) = (&new, selfold) {
                                let (d, x, p, q) = (*d, *x, *p, *q);
                                if let Some((c, a, b)) = sel_def.get(x) {
                                    if let (Some(K::I(ka)), Some(K::I(kb)), Some(_)) = (kn[a.0 as usize], kn[b.0 as usize], cmp_def.get(c)) {
                                        if ka == 0 && kb != 0 {
                                            new = Inst::Sel(d, c, q, p);
                                        } else if kb == 0 && ka != 0 {
                                            new = Inst::Sel(d, c, p, q);
                                        }
                                    }
                                }
                            }
                            // `c1 ? v : (c2 ? v : w)` with c1, c2 compares of the same two operands:
                            // `(c1 | c2) ? v : w`, the union one compare (`a < b || a == b` is `a <= b`:
                            // an `Ordering` tested for one outcome, binary_search's step)
                            if let (Inst::Sel(d, c1, v1, x), true) = (&new, selfold) {
                                let (d, c1, v1, x) = (*d, *c1, *v1, *x);
                                if let Some((v2, w, k1, k2)) = sel_def.get(x).and_then(|(c2, v2, w)| Some((v2, w, cmp_def.get(c1)?, cmp_def.get(c2)?))) {
                                    let same_v = v1 == v2 || matches!((kn[v1.0 as usize], kn[v2.0 as usize]), (Some(K::I(p)), Some(K::I(q))) if p == q);
                                    if same_v && single(x, ndef) {
                                        if let Some(cu) = cond_union(k1, k2) {
                                            let cm = f.vreg(Cls::I);
                                            let (cc, sg, a, bk, imm) = k1;
                                            let _ = cc;
                                            let ci = if imm { Inst::ICmpI(cu, sg, cm, a, bk) } else { Inst::ICmp(cu, sg, cm, a, VReg(bk as u32)) };
                                            edits.push(bi, ii, 0, &[ci], f.blocks.pos(bi).at(ii));
                                            new = Inst::Sel(d, cm, v1, w);
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    if matches!(new, Inst::IBinI(..)) {
                        if let Inst::IBinI(IOp::Xor, _, d, x, 1) = new {
                            // !cmp -> the inverted integer compare
                            if single(x, ndef) {
                                if let Some((c, sg, a, kk, is_imm)) = cmp_def.get(x) {
                                    let inv = match c {
                                        Cond::Eq => Cond::Ne,
                                        Cond::Ne => Cond::Eq,
                                        Cond::Lt => Cond::Ge,
                                        Cond::Ge => Cond::Lt,
                                        Cond::Le => Cond::Gt,
                                        Cond::Gt => Cond::Le,
                                    };
                                    new = if is_imm { Inst::ICmpI(inv, sg, d, a, kk) } else { Inst::ICmp(inv, sg, d, a, VReg(kk as u32)) };
                                }
                            }
                        }
                        if let Inst::IBinI(op, it, d, x, k) = new {
                            let ident = match op {
                                IOp::Add | IOp::Sub | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr => k == 0,
                                IOp::Mul | IOp::Div => k == 1,
                                _ => false,
                            };
                            // narrow types: typed operands are already extended, except 64-bit symbol addresses
                            let keep_narrow = it.bits == 64 || !matches!(kn[x.0 as usize], Some(K::A(_)));
                            if k == 0 && matches!(op, IOp::And | IOp::Mul) {
                                new = Inst::Iconst(d, 0);
                                if single(d, ndef) {
                                    kn[d.0 as usize] = Some(K::I(0));
                                }
                            } else if ident && keep_narrow {
                                new = Inst::Mov(d, x);
                            } else if op == IOp::And && k == -1 && keep_narrow {
                                new = Inst::Mov(d, x);
                            } else if op == IOp::Mul && k > 1 && (k & (k - 1)) == 0 && k < (1 << 30) {
                                new = Inst::IBinI(IOp::Shl, it, d, x, k.trailing_zeros() as i64);
                            }
                        }
                        if let Inst::IBinI(IOp::Add, t, d, x, k) = new {
                            if pointer_wide(t) && single(d, ndef) && single(x, ndef) {
                                def_inst.set(d, (IOp::Add, x, k));
                            }
                        }
                    }
                }
                // These folds create scalar instructions. For pooled operands rename
                // keeps the original index unless an operand actually changes.
                if inst != new {
                    changed = true;
                    f.blocks.at_mut(bi).set(ii, new);
                }
            }
            // terminator (renamed in place)
            match &mut f.blocks[bi].term {
                Term::Branch(c, x, y) => {
                    let c2 = a(*c);
                    mutated |= c2 != *c;
                    let (x, y) = (*x, *y);
                    f.blocks[bi].term = match kn[c2.0 as usize] {
                        Some(K::I(v)) => {
                            edges_changed = true;
                            graph.invalidate_cfg();
                            Term::Jump(if v != 0 { x } else { y })
                        }
                        _ => Term::Branch(c2, x, y),
                    };
                }
                t @ any_ret!() => t.vregs_mut(&mut f.ops, |x| {
                    mutated |= a(*x) != *x;
                    *x = a(*x);
                }),
                _ => {}
            }
        }
        changed |= !moves.is_empty();
        for &(bi, ii, n) in moves.iter().rev() {
            let Some(CallRef { args, .. }) = f.ops.as_call(&f.blocks.insts(bi)[ii]) else { unreachable!() };
            let (d, s2) = (args[0], args[1]);
            // 8-byte words, the tail as one overlapping word; under 8 bytes, 4/2/1 pieces
            let first = edits.insts.len();
            let mut load = |w: u32, o: u32| edits.insts.push(Inst::Load(Mem::Int(w as u8, false), f.vreg(Cls::I), s2, o as i32));
            if n >= 8 {
                for j in 0..n / 8 { load(8, j * 8); }
                if n % 8 != 0 { load(8, n - 8); }
            } else {
                let mut o = 0;
                for w in [4u32, 2, 1] {
                    if (n - o) >= w {
                        load(w, o);
                        o += w;
                    }
                }
            }
            for k in first..edits.insts.len() {
                let Inst::Load(m, t, _, o) = edits.insts[k] else { unreachable!() };
                edits.insts.push(Inst::Store(m, d, o, t));
            }
            edits.close(bi, ii, 1, first, f.blocks.pos(bi).at(ii));
        }
        // The scalar folds preserve their destinations. Counts for all
        // blocks are reusable until a sequence replaces an instruction.
        all_defs &= edits.edits.is_empty() && !flags.has_div_rem && !has_vx;
        edits.apply(f);
        if flags.has_div_rem {
            // `x % c == 0` (unsigned, c constant): one multiply by c's inverse and a compare
            if !crate::stats::opt_off(options, "-remzero") {
                changed |= rem_eq_zero(f, kn, nv);
            }
            // unsigned division / remainder by a constant: multiply-high and shifts
            // RELAX_OPT=-narrowdiv: no dividend widths (bisection)
            changed |= div_by_const(f, kn, nv, (flags.needs_zw && !opt_off(options, "-narrowdiv")).then_some(&zw[..]));
            if !crate::stats::opt_off(options, "-divrem") {
                changed |= div_rem_pairs(f);
            }
        }
        pass_time(0, tf);
        let t = pass_clock();
        trace_opt(f, "fold");
        if !all_defs || changed || has_mov {
            let (again, term_renamed) = local_copy_prop_mut(f);
            changed |= again;
            mutated |= term_renamed;
        }
        if (!all_defs || has_byte_store && loads != 0) && forward_narrow_stores(f) {
            changed = true;
            all_defs = false;
        }
        trace_opt(f, "lcopy");
        pass_time(2, t);
        let t = pass_clock();
        // CSE runs in the first round of each call: later rounds fold what it exposed; a
        // second CSE pass found next to nothing (counter: same code size) for 15% of opt
        if cse && _round == 0 {
            if cse_can_change(f) {
                let tree = graph.dom(f);
                let prior = all_defs.then_some((&ndef[..], loads != 0, has_store));
                let (cse_changed, cfg_changed, term_renamed) = local_cse_with_dom(options, f, Some(tree), &mut scratch.slot_free, prior);
                changed |= cse_changed;
                edges_changed |= cfg_changed;
                mutated |= term_renamed;
                if cfg_changed { graph.invalidate_cfg(); }
            }
            trace_opt(f, "cse");
            if flags.has_branch && flags.has_slot_addr && (!all_defs || has_store && loads != 0)
                && !opt_off(options, "-diamondfwd") {
                if diamond_slots(f, (!edges_changed).then_some(reach)) {
                    changed = true;
                    all_defs = false;
                }
                trace_opt(f, "diamondfwd");
            }
        }
        let mut stage = u8::from(changed || edges_changed || mutated || f.vregs.len() != nv);
        mutated |= mutated_before;
        if stage == 0 && last_stage <= 1 { break; }
        pass_time(1, t);
        let t = pass_clock();
        let sink = if !ic_sink { Sink::Off } else if all_defs { Sink::Counted(&ndef[..]) } else { Sink::Count };
        let moved = dce_with_reach(f, (!edges_changed).then_some(reach), sink, &mut graph);
        changed |= moved;
        pass_time(3, t);
        if moved { stage = 2; }
        if stage == 0 && last_stage <= 2 { break; }
        let t = pass_clock();
        let nv = f.vregs.len();
        let (again, jumps) = simplify_jump_targets(options, f, ic_nn, &mut graph);
        changed |= again;
        mutated |= jumps;
        let tt = pass_clock();
        // None of the round's passes can introduce a branch into a branch-free function.
        let threaded = flags.has_branch && thread_on(options) && thread_known_in(f, &mut graph);
        pass_time(15, tt);
        trace_opt(f, "thread");
        changed |= threaded;
        let equal_arms = flags.has_branch && thread_on(options) && !opt_off(options, "-eqarms") && fold_equal_arms(f);
        changed |= equal_arms;
        if equal_arms { graph.invalidate_cfg(); }
        if again || jumps || threaded || equal_arms || f.vregs.len() != nv { stage = 3; }
        if stage == 0 && last_stage <= 3 { break; }
        let nv = f.vregs.len();
        let mut converted = false;
        let mut edges = None;
        if flags.has_branch && if_conv_on(options) {
            converted = if_convert_with_edges(f, !opt_off(options, "-ifspec"), !opt_off(options, "-ifchain"), &mut edges);
        }
        // The remaining passes only edit instructions. Block merging
        // already knows which blocks the next round can reach.
        let (merged, after) = merge_blocks_with_edges(f, edges);
        if converted || merged { graph.invalidate_cfg(); }
        next_reach = after;
        let sunk = thread_on(options) && !opt_off(options, "-phisel") && phi_selects(f, next_reach.as_deref());
        trace_opt(f, "merge");
        pass_time(4, t);
        let mut dead = false;
        if threaded {
            let t = pass_clock();
            dead = live_dce(f);
            pass_time(3, t);
        }
        if converted || merged || sunk || dead || f.vregs.len() != nv { stage = 4; }
        last_stage = if whole_rounds { u8::MAX } else { stage };
        changed |= converted || merged || sunk || dead;
        mutated |= changed || edges_changed;
        if !changed {
            break;
        }
    }
    mutated || f.vregs.len() != nv_before
}

/// The memory a load cell of `forward_loads` is in.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CellBase {
    /// a tracked object (`forward_loads`' `objs`): offsets from its start
    Obj(u8),
    /// whatever this register, set by one instruction, points at
    Reg(VReg),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CellKind {
    Scalar(Mem),
    Vector(Cls),
}

/// What an instruction does to the cells, in program order.
#[derive(Clone, Copy)]
enum CellEvent {
    /// forgets the cells of the set at this index of the kill arena
    Kill(u32),
    /// loads the cell
    Load(u16),
    /// a load with a value available on every incoming path
    Redundant(u16),
    /// stores the whole cell (from this register)
    Store(u16, VReg),
}

/// Loads of memory whose value is already in a register on every way to them, across blocks and
/// around loops (LLVM's GVN): a binary search's key, captured by reference and read through the
/// closure in every step; a struct field read again after a join; a vector written to a local
/// array and read back past a branch. local_cse does this down the dominator tree and forgets
/// every load at a join.
///
/// A cell is one address and access kind some load reads. Its value is available where every path
/// loaded it or stored all of it since the last instruction that might have changed it. Registers
/// are mutable here, so a value lives in one new register per cell that each such load or store
/// sets (the loaded register itself when there is only the one load).
///
/// A write reaches a cell of a stack slot or `noalias` parameter only through an address computed
/// from the slot's or parameter's own, or once such an address was stored or handed to a call that
/// may keep it: until then no other pointer can hold it. That is asked at each instruction, so a
/// slot lent to a call after a loop is still private in the loop.
///
/// A call forgets float and vector cells: no register keeps them over it.
/// RELAX_OPT=-loadforward.
pub fn forward_loads(options: &relax_session::Options, f: &mut Func) -> bool {
    const MAX_CELLS: usize = 512;
    // (without a load there is no cell to forward to)
    if opt_off(options, "-loadforward") || f.blocks.len() < 3 || f.blocks.op_mask() & op::LOAD == 0 { return false; }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    // the copies and constant offsets an address can go through
    let mut steps: Vec<(VReg, VReg, i64)> = Vec::new();
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        match *i {
            Inst::Mov(d, x) => steps.push((d, x, 0)),
            Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, x, k) => steps.push((d, x, k)),
            Inst::IBinI(IOp::Sub, IntTy { bits: 64, .. }, d, x, k) => steps.push((d, x, k.wrapping_neg())),
            _ => {}
        }
    }
    let single = |v: VReg| ndef[v.0 as usize] == 1;
    // the objects: slots by number, then parameters
    let mut objs: Vec<Result<u32, VReg>> = Vec::new();
    let mut obj_of_slot = vec![u8::MAX; f.slots.len()];
    // an address at a known offset into an object
    let mut at: Vec<Option<(u8, i64)>> = vec![None; nv];
    if !no_noalias(options) {
        for p in f.noalias().filter(|p| single(*p)).take(32) {
            at[p.0 as usize] = Some((objs.len() as u8, 0));
            objs.push(Err(p));
        }
    }
    // slots past the last tracked one
    let mut untracked = false;
    for i in f.blocks.insts_with(op::SLOT_ADDR) {
        let Inst::SlotAddr(d, s) = *i else { continue };
        let o = &mut obj_of_slot[s as usize];
        if *o == u8::MAX {
            if objs.len() == 128 { untracked = true; continue; }
            *o = objs.len() as u8;
            objs.push(Ok(s));
        }
        if single(d) { at[d.0 as usize] = Some((*o, 0)); }
    }
    if untracked { return false; }
    steps.retain(|s| single(s.0));
    while !objs.is_empty() {
        let before = steps.len();
        steps.retain(|&(d, x, k)| {
            if at[d.0 as usize].is_some() { return false; }
            let Some((o, off)) = at[x.0 as usize] else { return true };
            at[d.0 as usize] = Some((o, off.wrapping_add(k)));
            false
        });
        if steps.len() == before { break; }
    }
    // an access of `n` bytes at `off` from `b`, inside the object it is known to be in
    let place = |b: VReg, off: i64, n: i64| -> Option<(CellBase, i64)> {
        if let Some((o, base)) = at[b.0 as usize] {
            let off = base.checked_add(off)?;
            return match objs[o as usize] {
                Ok(s) if off < 0 || off + n > f.slots[s as usize].size as i64 => None,
                _ => Some((CellBase::Obj(o), off)),
            };
        }
        single(b).then_some((CellBase::Reg(b), off))
    };
    let load_cell = |i: &Inst| -> Option<(CellBase, i64, CellKind)> {
        match *i {
            Inst::Load(m, _, b, off) => place(b, off as i64, mem_size(m) as i64).map(|(c, o)| (c, o, CellKind::Scalar(m))),
            Inst::VLoad(d, b, off) => place(b, off as i64, vec_bytes(&f.vregs, d)).map(|(c, o)| (c, o, CellKind::Vector(f.cls(d)))),
            _ => None,
        }
    };
    // the cells, numbered in program order; those loaded once and never stored whole do not count
    let reach = reachable(f);
    let with = |bits: u16| f.blocks.iter().zip(&reach).filter(move |(b, r)| **r && b.may_have(bits)).flat_map(|x| x.0.insts);
    let mut uses: FxHashMap<(CellBase, i64, CellKind), (u32, Option<u16>)> = FxHashMap::default();
    for i in with(op::LOAD) {
        if let Some(c) = load_cell(i) { uses.entry(c).or_default().0 += 1; }
    }
    if uses.is_empty() { return false; }
    // the cells a store sets
    let stored = |i: &Inst| -> Option<(VReg, [Option<(CellBase, i64, CellKind)>; 2])> {
        match *i {
            Inst::Store(m, b, off, s) => {
                let (c, o) = place(b, off as i64, mem_size(m) as i64)?;
                Some((s, match m {
                    Mem::Int(n, _) => [Some((c, o, CellKind::Scalar(Mem::Int(n, false)))), Some((c, o, CellKind::Scalar(Mem::Int(n, true))))],
                    m => [Some((c, o, CellKind::Scalar(m))), None],
                }))
            }
            Inst::VStore(b, off, s) => {
                let (c, o) = place(b, off as i64, vec_bytes(&f.vregs, s))?;
                Some((s, [Some((c, o, CellKind::Vector(f.cls(s)))), None]))
            }
            _ => None,
        }
    };
    for i in with(op::STORE) {
        for c in stored(i).into_iter().flat_map(|s| s.1).flatten() {
            if let Some(u) = uses.get_mut(&c) { u.0 += 1; }
        }
    }
    let mut cells: Vec<(CellBase, i64, i64, CellKind)> = Vec::new();
    for i in with(op::LOAD) {
        let Some(c) = load_cell(i) else { continue };
        let (count, number) = uses.get_mut(&c).unwrap();
        if *count < 2 || number.is_some() { continue; }
        *number = Some(cells.len() as u16);
        let n = match c.2 {
            CellKind::Scalar(m) => mem_size(m) as i64,
            CellKind::Vector(Cls::V512) => 64,
            CellKind::Vector(Cls::V256) => 32,
            CellKind::Vector(_) => 16,
        };
        cells.push((c.0, c.1, n, c.2));
        if cells.len() == MAX_CELLS { break; }
    }
    if cells.is_empty() { return false; }
    let number = |c| uses.get(&c).and_then(|u| u.1);
    // the objects a register's value was computed from (any arithmetic, no matter how)
    let mut held = vec![0u128; nv];
    for (o, obj) in objs.iter().enumerate() {
        if let Err(p) = obj { held[p.0 as usize] = 1 << o; }
    }
    for i in f.blocks.insts_with(op::SLOT_ADDR) {
        if let Inst::SlotAddr(d, s) = *i { held[d.0 as usize] |= 1 << obj_of_slot[s as usize]; }
    }
    while !objs.is_empty() {
        let mut changed = false;
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            // memory holds none of these addresses before one is stored, which is when it escapes
            if matches!(i, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..)
                | Inst::VMaskLoad(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::AtomicLoad(..)) { continue; }
            let mut m = 0;
            for_uses(&f.ops, i, |u| m |= held[u.0 as usize]);
            if m == 0 { continue; }
            for_defs(&f.ops, i, |d| {
                changed |= m & !held[d.0 as usize] != 0;
                held[d.0 as usize] |= m;
            });
        }
        if !changed { break; }
    }
    let w = cells.len().div_ceil(64);
    let set = |s: &mut [u64], c: usize| s[c >> 6] |= 1 << (c & 63);
    let mut of_obj = vec![vec![0u64; w]; objs.len()];
    let mut through = vec![0u64; w];
    let mut at_call = vec![0u64; w];
    // A definition kills every cell based on its register. Link the cells
    // by register so this check costs one indexed read per definition.
    let mut by_reg = vec![u16::MAX; nv];
    let mut next = vec![u16::MAX; cells.len()];
    for (k, c) in cells.iter().enumerate() {
        match c.0 {
            CellBase::Obj(o) => set(&mut of_obj[o as usize], k),
            CellBase::Reg(v) => {
                set(&mut through, k);
                next[k] = std::mem::replace(&mut by_reg[v.0 as usize], k as u16);
            }
        }
        if !matches!(c.3, CellKind::Scalar(Mem::Int(..))) { set(&mut at_call, k); }
    }
    // the objects whose address each instruction lets out
    let ips = site_facts(f);
    let keeps = |bi: usize, ii: usize, c: &CallRef<'_>, k: usize| !keeps_none(f, bi, ii, c.callee, k, ips)
        && !(k == 0 && matches!(c.callee, Callee::Fn(_)) && c.sret());
    let lets_out = |bi: usize, ii: usize, i: &Inst| -> u128 {
        let mut m = 0;
        match i {
            any_call!() if let Some(call @ CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                for (k, a) in args.iter().enumerate() {
                    let h = held[a.0 as usize];
                    if h & !m != 0 && keeps(bi, ii, &call, k) { m |= h; }
                }
                if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c { m |= held[v.0 as usize]; }
            }
            Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v) | Inst::VStoreX(_, _, _, _, v)
            | Inst::AtomicStore(_, _, _, v) | Inst::AtomicRmw(_, _, _, _, _, v) => m = held[v.0 as usize],
            Inst::VMaskStore(_, _, v, _, k) => m = held[v.0 as usize] | held[k.0 as usize],
            Inst::AtomicCas(_, _, _, _, _, e, n) => m = held[e.0 as usize] | held[n.0 as usize],
            _ => {}
        }
        m
    };
    let has_reg_cells = through.iter().any(|&bits| bits != 0);
    let mut out: Vec<Vec<(u32, u128)>> = vec![Vec::new(); nb];
    let preds = PredGraph::new(f, &reach);
    for (bi, b) in f.blocks.iter().enumerate().filter(|x| reach[x.0]) {
        if objs.is_empty() || !b.may_have(op::CALL | op::STORE | op::ATOMIC) { continue; }
        for (ii, i) in b.insts.iter().enumerate() {
            let m = lets_out(bi, ii, i);
            if m != 0 { out[bi].push((ii as u32, m)); }
        }
    }
    let mut escaped = vec![0u128; nb];
    let mut work: Vec<usize> = (0..nb).filter(|&b| !out[b].is_empty()).collect();
    while let Some(b) = work.pop() {
        let m = out[b].iter().fold(escaped[b], |m, x| m | x.1);
        for s in f.blocks[b].term.succs(&f.ops) {
            if m & !escaped[s as usize] != 0 {
                escaped[s as usize] |= m;
                work.push(s as usize);
            }
        }
    }
    // each block's events
    let mut kills: Vec<u64> = Vec::new();
    let mut events = Vec::new();
    let mut starts = Vec::with_capacity(nb + 1);
    let mut kill = vec![0u64; w];
    for (bi, b) in f.blocks.iter().enumerate() {
        starts.push(events.len());
        if !reach[bi] { continue; }
        let mut esc = escaped[bi];
        let mut let_out = out[bi].iter().peekable();
        for (ii, i) in b.insts.iter().enumerate() {
            if let Some(x) = let_out.next_if(|x| x.0 == ii as u32) { esc |= x.1; }
            let objects = |kill: &mut [u64], mut bits: u128| {
                while bits != 0 {
                    bit_or_assign(kill, &of_obj[bits.trailing_zeros() as usize]);
                    bits &= bits - 1;
                }
            };
            // every cell another pointer may reach: not the private objects'
            let elsewhere = |kill: &mut [u64]| {
                bit_or_assign(kill, &through);
                objects(kill, esc);
            };
            // `n` bytes (None: any number) written at `off` from `b`
            let write = |kill: &mut [u64], b: VReg, off: i64, n: Option<i64>, more: u128| {
                let known = n.and_then(|n| place(b, off, n).map(|p| (p, n)));
                let object = at[b.0 as usize].filter(|x| more & !(1 << x.0) == 0);
                match (known, object) {
                    (known, Some((o, _))) => {
                        // inside the one object
                        for (k, c) in cells.iter().enumerate() {
                            let hit = match c.0 {
                                CellBase::Obj(x) if x == o => match known {
                                    Some(((_, off), n)) => c.1 < off + n && off < c.1 + c.2,
                                    None => true,
                                },
                                CellBase::Obj(_) => false,
                                CellBase::Reg(v) => (held[v.0 as usize] | esc) >> o & 1 != 0,
                            };
                            if hit { set(kill, k); }
                        }
                    }
                    (known, None) => {
                        elsewhere(kill);
                        objects(kill, held[b.0 as usize] | more);
                        if let Some(((CellBase::Reg(v), off), n)) = known {
                            // through the same address, beside it
                            let mut k = by_reg[v.0 as usize];
                            while k != u16::MAX {
                                let c = &cells[k as usize];
                                if c.1 >= off + n || off >= c.1 + c.2 { kill[k as usize >> 6] &= !(1 << (k & 63)); }
                                k = next[k as usize];
                            }
                        }
                    }
                }
            };
            match i {
                Inst::Store(m, b, off, _) => write(&mut kill, *b, *off as i64, Some(mem_size(*m) as i64), 0),
                Inst::VStore(b, off, s) => write(&mut kill, *b, *off as i64, Some(vec_bytes(&f.vregs, *s)), 0),
                Inst::VMaskStore(b, off, s, ..) => write(&mut kill, *b, *off as i64, Some(vec_bytes(&f.vregs, *s)), 0),
                Inst::Copy(_, _, 0) => {}
                Inst::Copy(b, _, n) => write(&mut kill, *b, 0, Some(*n as i64), 0),
                Inst::StoreX(_, b, x, ..) | Inst::VStoreX(b, x, ..) => write(&mut kill, *b, 0, None, held[x.0 as usize]),
                any_call!() if let Some(CallRef { args, .. }) = f.ops.as_call(i) => {
                    if !(ips && site_summary(f, bi, ii).is_readonly()) {
                        elsewhere(&mut kill);
                        let m = args.iter().fold(0, |m, a| m | held[a.0 as usize]);
                        objects(&mut kill, m);
                    }
                    bit_or_assign(&mut kill, &at_call);
                }
                Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) => {
                    elsewhere(&mut kill);
                    let mut m = 0;
                    for_uses(&f.ops, i, |u| m |= held[u.0 as usize]);
                    for (o, cells) in of_obj.iter().enumerate() {
                        if m >> o & 1 != 0 || objs[o].is_err() { bit_or_assign(&mut kill, cells); }
                    }
                }
                _ => {}
            }
            let mut push_kill = |events: &mut Vec<_>, kill: &mut [u64]| {
                if kill.iter().any(|k| *k != 0) {
                    events.push((ii as u32, CellEvent::Kill((kills.len() / w) as u32)));
                    kills.extend_from_slice(kill);
                    kill.fill(0);
                }
            };
            if is_mem_effect(i) { push_kill(&mut events, &mut kill); }
            if let Some((s, cs)) = stored(i) {
                for c in cs.into_iter().flatten() {
                    if let Some(k) = number(c) { events.push((ii as u32, CellEvent::Store(k, s))); }
                }
            } else if let Some(k) = load_cell(i).and_then(number) {
                events.push((ii as u32, CellEvent::Load(k)));
            }
            // Address redefinitions take effect after the access.
            if !has_reg_cells { continue; }
            let mut moved = false;
            for_defs(&f.ops, i, |d| {
                let mut k = by_reg[d.0 as usize];
                while k != u16::MAX {
                    moved = true;
                    set(&mut kill, k as usize);
                    k = next[k as usize];
                }
            });
            if moved { push_kill(&mut events, &mut kill); }
        }
    }
    starts.push(events.len());
    let range = |b: usize| starts[b]..starts[b + 1];
    let killed = |k: u32| &kills[k as usize * w..][..w];
    let has = |s: &[u64], c: u16| s[c as usize >> 6] >> (c & 63) & 1 != 0;
    // One contiguous table per fact and one transfer buffer for all iterations.
    let row = |b: usize| b * w..(b + 1) * w;
    let mut gen = vec![0u64; nb * w];
    let mut keep = vec![u64::MAX; nb * w];
    for b in 0..nb {
        let (g, k) = (&mut gen[row(b)], &mut keep[row(b)]);
        for &(_, e) in &events[range(b)] {
            match e {
                CellEvent::Kill(id) => {
                    bit_and_not_assign(g, killed(id));
                    bit_and_not_assign(k, killed(id));
                }
                CellEvent::Load(c) | CellEvent::Store(c, _) => set(g, c as usize),
                CellEvent::Redundant(_) => unreachable!(),
            }
        }
    }
    // On a DAG reverse postorder is topological. Both transfers
    // settle in one walk, even with edges to lower-numbered blocks.
    let (order, acyclic) = reverse_postorder(f);
    let mut avail = vec![u64::MAX; nb * w];
    avail[row(0)].fill(0);
    let mut now = vec![0u64; w];
    loop {
        let mut changed = false;
        for &b in order.iter().filter(|b| **b != 0) {
            now.fill(u64::MAX);
            for &p in &preds[b] {
                let p = row(p as usize);
                bit_and_transfer_assign(&mut now, &avail[p.clone()], &gen[p.clone()], &keep[p]);
            }
            if now != avail[row(b)] {
                avail[row(b)].copy_from_slice(&now);
                changed = true;
            }
        }
        if acyclic || !changed { break; }
    }
    // the loads whose value is at hand
    let mut any = false;
    for &b in &order {
        now.copy_from_slice(&avail[row(b)]);
        for (_, e) in &mut events[range(b)] {
            match *e {
                CellEvent::Kill(k) => bit_and_not_assign(&mut now, killed(k)),
                CellEvent::Store(c, _) => set(&mut now, c as usize),
                CellEvent::Load(c) => {
                    if has(&now, c) {
                        *e = CellEvent::Redundant(c);
                        any = true;
                    }
                    set(&mut now, c as usize);
                }
                CellEvent::Redundant(_) => unreachable!(),
            }
        }
    }
    if !any { return false; }
    // Reuse the availability table for the backwards demand analysis.
    let mut wanted = avail;
    wanted.fill(0);
    let back = |b: usize, wanted: &[u64], now: &mut [u64], mut site: Option<&mut Vec<(usize, u32, CellEvent)>>| {
        now.fill(0);
        for s in f.blocks[b].term.succs(&f.ops) {
            bit_or_assign(now, &wanted[row(s as usize)]);
        }
        for &(ii, e) in events[range(b)].iter().rev() {
            match e {
                CellEvent::Kill(_) => {}
                CellEvent::Redundant(c) => set(now, c as usize),
                CellEvent::Load(c) | CellEvent::Store(c, _) => {
                    if has(now, c) { if let Some(site) = &mut site { site.push((b, ii, e)); } }
                    now[c as usize >> 6] &= !(1 << (c & 63));
                }
            }
        }
    };
    loop {
        let mut changed = false;
        for &b in order.iter().rev() {
            back(b, &wanted, &mut now, None);
            if now != wanted[row(b)] {
                wanted[row(b)].copy_from_slice(&now);
                changed = true;
            }
        }
        if acyclic || !changed { break; }
    }
    let mut sources = Vec::new();
    for &b in &order {
        back(b, &wanted, &mut now, Some(&mut sources));
    }
    let mut count = vec![0u32; cells.len()];
    for s in &sources { if let CellEvent::Load(c) | CellEvent::Store(c, _) = s.2 { count[c as usize] += 1; } }
    // whether `v` is what a load of `n` bytes gives for its low ones: values set once, by an
    // instruction whose result is small
    let mut stored_defs: FxHashMap<u32, Option<(u32, bool)>> = FxHashMap::default();
    for s in &sources { if let CellEvent::Store(_, v) = s.2 { if single(v) { stored_defs.insert(v.0, None); } } }
    for p in &f.params {
        if let (Some((n, signed)), Some(x)) = (p.int(), stored_defs.get_mut(&p.vreg.0)) { *x = Some((8 * n as u32, signed)); }
    }
    if !stored_defs.is_empty() {
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            for_defs(&f.ops, i, |d| if let Some(x) = stored_defs.get_mut(&d.0) {
                *x = match *i {
                    Inst::Load(Mem::Int(n, signed), ..) | Inst::LoadX(Mem::Int(n, signed), ..) => Some((8 * n as u32, signed)),
                    Inst::Conv(Conv::IntToInt(it), ..) => Some((it.bits as u32, it.signed)),
                    Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) => Some((1, false)),
                    Inst::Iconst(_, k) | Inst::IBinI(IOp::And, _, _, _, k) if k >= 0 => Some((64 - k.leading_zeros(), false)),
                    _ => None,
                };
            });
        }
    }
    let mut again = vec![false; if acyclic || stored_defs.is_empty() { 0 } else { nv }];
    if !again.is_empty() {
        let cyclic = in_scc_cycle(f, &reach);
        for (_, b) in f.blocks.iter().enumerate().filter(|x| cyclic[x.0]) {
            for i in b.insts { for_defs(&f.ops, i, |d| again[d.0 as usize] = true); }
        }
    }
    let once = |v: VReg| acyclic || !again[v.0 as usize];
    let fits = |v: VReg, n: u8, signed: bool| stored_defs.get(&v.0).copied().flatten().is_some_and(|(bits, from)| {
        let to = 8 * n as u32;
        if from == signed { bits <= to } else { !from && bits < to }
    });
    // each cell's register, and the copies that set it
    let mut reg: Vec<Option<VReg>> = vec![None; cells.len()];
    let mut news: Vec<Cls> = Vec::new();
    let mut copies: Vec<(usize, u32, Inst)> = Vec::new();
    let mut source_loads: Vec<(usize, VReg)> = Vec::new();
    for &(b, ii, e) in &sources {
        let (c, s, load) = match e {
            CellEvent::Load(c) => {
                let mut d = VReg(0);
                for_defs(&f.ops, &f.blocks.insts(b)[ii as usize], |x| d = x);
                source_loads.push((c as usize, d));
                (c as usize, d, true)
            }
            CellEvent::Store(c, s) => (c as usize, s, false),
            CellEvent::Kill(_) | CellEvent::Redundant(_) => unreachable!(),
        };
        // the one register, when it is set once while the value is wanted: by this load, or (a
        // store's) once in the whole run
        let whole = match cells[c].3 {
            CellKind::Scalar(Mem::Int(n, signed)) => n == 8 || fits(s, n, signed),
            _ => true,
        };
        if count[c] == 1 && single(s) && (load || whole && once(s)) {
            reg[c] = Some(s);
            continue;
        }
        let t = *reg[c].get_or_insert_with(|| {
            news.push(f.cls(s));
            VReg((nv + news.len() - 1) as u32)
        });
        copies.push((b, ii, match cells[c].3 {
            // the stored register may hold more than the bytes stored
            CellKind::Scalar(Mem::Int(n, signed)) if !load && n < 8 && !fits(s, n, signed) => Inst::Conv(Conv::IntToInt(IntTy { bits: 8 * n, signed }), t, s),
            _ => Inst::Mov(t, s),
        }));
    }
    let mut moves: Vec<(usize, u32, usize, VReg)> = Vec::new();
    for &b in &order {
        for &(ii, e) in &events[range(b)] {
            if let CellEvent::Redundant(c) = e {
                let Some(t) = reg[c as usize] else { debug_assert!(false, "a value without a source"); return false };
                moves.push((b, ii, c as usize, t));
            }
        }
    }
    for c in news { f.vreg(c); }
    let mut shared: Vec<(VReg, VReg)> = Vec::new();
    let check_marks = f.any_marked(NONNULL) || !f.aux().ranged.is_empty();
    for (b, ii, c, t) in moves {
        let mut d = VReg(0);
        for_defs(&f.ops, &f.blocks.insts(b)[ii as usize], |x| d = x);
        if check_marks {
            for &(sc, s) in &source_loads {
                if sc == c { shared.push((d, s)); }
            }
        }
        f.blocks.at_mut(b).set(ii as usize, Inst::Mov(d, t));
    }
    intersect_nonnull(f, &shared);
    intersect_ranges(f, &shared);
    // from the back of each block: earlier places stay
    copies.sort_by_key(|c| (c.0, std::cmp::Reverse(c.1)));
    for group in copies.chunk_by(|x, y| x.0 == y.0) {
        insert_copies(f.blocks.at_mut(group[0].0), group);
    }
    true
}

/// Puts each copy `(_, ii, inst)` right after the block's instruction `ii`, at its source
/// position. The indices descend; of the copies after one instruction the last comes first.
/// One pass over the instructions behind the first of them, however many copies there are.
fn insert_copies(mut b: BlockMut<'_>, copies: &[(usize, u32, Inst)]) {
    if let [(_, ii, copy)] = copies {
        let at = *ii as usize;
        b.insert(at + 1, copy.clone(), b.pos().at(at));
        return;
    }
    b.insert_after(copies.iter().map(|c| (c.1 as usize, c.2)));
}

/// The reachable blocks in reverse postorder and whether the graph is acyclic.
fn reverse_postorder(f: &Func) -> (Vec<usize>, bool) {
    // White, on the DFS stack, finished.
    let mut state = vec![0u8; f.blocks.len()];
    let mut acyclic = true;
    let mut post = Vec::with_capacity(f.blocks.len());
    let mut open = vec![(0u32, f.blocks[0].term.succs(&f.ops))];
    state[0] = 1;
    while let Some((b, left)) = open.last_mut() {
        match left.next_back() {
            Some(s) => match state[s as usize] {
                0 => {
                    state[s as usize] = 1;
                    open.push((s, f.blocks[s as usize].term.succs(&f.ops)));
                }
                1 => acyclic = false,
                _ => {}
            }
            None => {
                state[*b as usize] = 2;
                post.push(*b as usize);
                open.pop();
            }
        }
    }
    post.reverse();
    (post, acyclic)
}

/// Late combinations for instruction selection. Only load combining can
/// introduce a candidate for another combiner (a pair of word copies).
pub fn simplify_tail_combine(options: &relax_session::Options, f: &mut Func) {
    simplify_tail_combine_with_analysis(options, f, &mut FuncAnalysis::new());
}

/// The combiners rewrite instructions; a branch on a compare swaps its targets (the blocks'
/// successor order).
pub fn simplify_tail_combine_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let _time = crate::stats::pass_timer(crate::stats::TAIL_COMBINE);
    let fused = !opt_off(options, "-tailfuse");
    let forwarded = forward_loads(options, f);
    if forwarded {
        local_copy_prop(f);
        dce(f);
        live_dce(f);
    }
    let seen = TailSeen::of(f);
    let mut tail_changed = false;
    let mut insts = forwarded;
    let mut cleanup = |f: &mut Func| {
        insts = true;
        if fused { tail_changed = true; } else { dce(f); }
    };
    let mut word_pair = seen.has_load4_store4;
    // narrow loads (1/2/4 bytes) assembled into a wider value (after the rounds: it adds vregs; the next simplify folds around it)
    if seen.narrow_load && seen.or {
        let mut guard = Scratch::take(SIMPLIFY_SCRATCH, !opt_off(options, "-simplifyscratch"));
        let nd = reset_vec(&mut guard.get(f.vregs.len()).ndef, f.vregs.len(), 0u32);
        for p in &f.params {
            nd[p.vreg.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in b.insts {
                for_defs(&f.ops, i, |d| nd[d.0 as usize] += 1);
            }
        }
        if combine_loads(f, nd) {
            word_pair = true;
            cleanup(f);
        }
    }
    // two 32-bit words copied to two consecutive words: one 8-byte load and store
    if word_pair && !opt_off(options, "-wordpair") && pair_word_copies(f) {
        cleanup(f);
    }
    // four 32-bit lane loads of consecutive addresses inserted into one vector: one 16-byte load
    if seen.vinsert && !opt_off(options, "-lanevload") && combine_lane_loads(f) {
        cleanup(f);
    }
    // x << k | x >> (w - k): one rotate (rol / ror)
    if seen.or && combine_rotates(f) {
        cleanup(f);
    }
    // the high word of `a as i128 * b as i128`: one signed high multiply (imul / smulh)
    if seen.umulhi && !opt_off(options, "-smulh") && signed_mulhi(f) {
        cleanup(f);
    }
    // x / 2^k: x * 2^-k (adds vregs, so after the rounds)
    if seen.fdiv && recip_pow2_div(f) {
        cleanup(f);
    }
    // branch on `c == 0` / `c != 0` / `c ^ 1` of a compare c: branch on c (swapping the targets)
    let swapped = seen.has_branch && branch_on_compare(f);
    if swapped {
        cleanup(f);
    }
    if tail_changed {
        dce(f);
    }
    // a float load read only as its bits: an integer load (and the reverse)
    if seen.bit_conv && !opt_off(options, "-loadbits") {
        insts |= load_bits(f);
    }
    if seen.math_call {
        insts |= fuse_sincos(f);
    }
    a.apply(if swapped { PassMut::Cfg } else if insts { PassMut::InstsOnly } else { PassMut::Unchanged });
    swapped || insts
}

// Update the CFG and the facts cached over it together. As before, threading an
// empty jump alone does not request another whole simplify round: (request one, threaded a jump).
fn simplify_jump_targets(options: &relax_session::Options, f: &mut Func, ic_nn: bool, graph: &mut FuncAnalysis) -> (bool, bool) {
    let jumps = thread_jumps(f);
    if jumps { graph.invalidate_cfg(); }
    trace_opt(f, "dce+jumps");
    // This fold rewrites comparisons in place. thread_known handles any resulting constant branch.
    let folded = ic_nn && fold_nonnull_in(f, options.check_target.web() == Some(relax_session::options::PtrWidth::W32), graph);
    let unfolded = !opt_off(options, "-unfoldsel") && unfold_branch_selects(f);
    if unfolded { graph.invalidate_cfg(); }
    (folded || unfolded, jumps)
}

/// Which instructions `f` holds that the combiners after `simplify`'s rounds start from.
#[derive(Default)]
struct TailSeen {
    narrow_load: bool,
    has_load4_store4: bool,
    has_branch: bool,
    vinsert: bool,
    or: bool,
    umulhi: bool,
    fdiv: bool,
    bit_conv: bool,
    math_call: bool,
}

impl TailSeen {
    fn of(f: &Func) -> TailSeen {
        let mut s = TailSeen::default();
        for b in &f.blocks {
            s.has_branch |= matches!(b.term, Term::Branch(..));
            let (mut loads, mut stores) = (0usize, 0usize);
            for i in b.insts {
                match i {
                    Inst::Load(m @ (Mem::F32 | Mem::Int(4, _)), ..) => {
                        loads += 1;
                        s.narrow_load |= matches!(m, Mem::Int(4, false));
                    }
                    Inst::Store(Mem::F32 | Mem::Int(4, _), ..) => stores += 1,
                    Inst::Load(Mem::Int(1 | 2, false), ..) | Inst::LoadX(Mem::Int(1 | 2 | 4, false), ..) => s.narrow_load = true,
                    Inst::VInsert(..) => s.vinsert = true,
                    Inst::IBin(IOp::Or, ..) => s.or = true,
                    Inst::IBin(IOp::MulHi, IntTy { signed: false, .. }, ..) => s.umulhi = true,
                    Inst::FBin(FOp::Div, ..) => s.fdiv = true,
                    Inst::Conv(Conv::FToBits(_) | Conv::BitsToF(_) | Conv::IntToInt(_), ..) => s.bit_conv = true,
                    any_call!() if let Some(CallRef { callee: Callee::CHost(_, sig), .. }) = f.ops.as_call(i) && f.ops.csig(sig).math => s.math_call = true,
                    _ => {}
                }
            }
            s.has_load4_store4 |= loads >= 2 && stores >= 2;
        }
        s
    }
}

/// Per width (f32, f64): libm's `sin` and `cos` symbol ids and the combined `sincos` routine. The
/// embedder registers them only for targets whose rustc build combines the pair: LLVM's
/// SelectionDAG turns an FSIN and an FCOS of the same value into one call of Darwin's
/// `__sincosf_stret` / `__sincos_stret` (a two-float HFA on arm64), and its results are not always
/// those of separate `sinf`/`cosf` calls (1 ulp in 127 of 4000 arguments), so a program's floats
/// only match a rustc build's if we combine them too.
pub static SINCOS: relax_session::sync::Mutex<[Option<(u32, u32, Sym)>; 2]> = relax_session::sync::Mutex::new([None, None]);

/// `sin(x)` and `cos(x)` of the same value in one block become one combined call, as LLVM's
/// legalizer does (LegalizeDAG: `useSinCos` / `ExpandSinCosLibCall`: an FSIN and an FCOS with the
/// same operand in one DAG, i.e. one basic block). Runs at the end of `simplify`, when inlining has
/// exposed the libm calls and the block splits of bounds checks and invokes are gone, as they are
/// by the time LLVM selects instructions. The call goes where the earlier of the two was; the
/// later's result is defined there too, so it must be neither read nor written in between (RIR
/// vregs are mutable).
///
/// The same value is the same as LLVM's GVN makes it: two loads of one address with nothing that
/// may write memory between them read one value, and `llvm.sin` / `llvm.cos` write none (rustc
/// emits them for f32/f64 `sin` / `cos`), where here the libm calls count as writes. So a closure
/// that reads its captured angle for a cos and again for a sin is paired as rustc pairs it, in its
/// own build and inlined alike: unpaired in the one, paired in the other, a program's floats
/// changed in the last bit when its code tiered up (a patchmatch normal on arm64). A store, an
/// unknown call or an opaque value between the loads keeps them apart, as it does for LLVM. Only
/// the float methods' calls pair (CSig::math): LLVM keeps a `sin` and a `cos` the program
/// declares itself as calls, which may write errno, and pairs them nowhere.
pub fn fuse_sincos(f: &mut Func) -> bool {
    let tab = *SINCOS.lock().unwrap_or_else(|e| e.into_inner());
    if tab.iter().all(|t| t.is_none()) {
        return false;
    }
    // a float method's sin or cos (CSig::math): a C `sin` the program declares itself is a call
    // that may write errno for LLVM, neither paired nor read through
    let kind = |ops: &OpPool, i: &Inst| -> Option<(usize, bool, VReg, VReg)> {
        let Some(CallRef { callee: Callee::CHost(s, sig), args, rets, .. }) = ops.as_call(i) else { return None };
        if args.len() != 1 || rets.len() != 1 || !ops.csig(sig).math {
            return None;
        }
        (0..2).find_map(|w| {
            let (sn, cs, _) = tab[w]?;
            if s.id == sn { Some((w, true, args[0], rets[0])) } else if s.id == cs { Some((w, false, args[0], rets[0])) } else { None }
        })
    };
    // the value an operand holds at instruction `at`: followed back through `Mov` copies within
    // the block to (vreg, index of its defining instruction or none for a value live into the block)
    let def = |ops: &OpPool, insts: &[Inst], at: usize, v: VReg| -> (VReg, Option<usize>) {
        let (mut v, mut at) = (v, at);
        loop {
            let def = (0..at).rev().find(|&k| {
                let mut hit = false;
                for_defs(ops, &insts[k], |d| hit |= d == v);
                hit
            });
            match def {
                Some(k) => match insts[k] {
                    Inst::Mov(_, y) => {
                        v = y;
                        at = k;
                    }
                    _ => return (v, Some(k)),
                },
                None => return (v, None),
            }
        }
    };
    // instructions that leave memory as it was: pure ones, loads, and the libm calls the pairing
    // knows (memory(none) in LLVM), lone or already paired
    let quiet = |ops: &OpPool, i: &Inst| {
        is_pure(i)
            || kind(ops, i).is_some()
            || matches!(ops.as_call(i), Some(CallRef { callee: Callee::Host(s), args: a, rets: r, .. }) if a.len() == 1 && r.len() == 2 && tab.iter().flatten().any(|t| t.2.id == s.id))
    };
    // whether operand `a` at instruction `at_a` and `b` at `at_b` hold one value: one definition, or
    // loads of one address (the same kind and offset from one base value) with only quiet
    // instructions between them, the bases compared alike
    let same = |ops: &OpPool, insts: &[Inst], (mut at_a, mut a): (usize, VReg), (mut at_b, mut b): (usize, VReg)| -> bool {
        loop {
            let (da, db) = (def(ops, insts, at_a, a), def(ops, insts, at_b, b));
            if da == db {
                return true;
            }
            let (Some(ka), Some(kb)) = (da.1, db.1) else { return false };
            let (Inst::Load(ma, _, base_a, off_a), Inst::Load(mb, _, base_b, off_b)) = (&insts[ka], &insts[kb]) else { return false };
            let (lo, hi) = (ka.min(kb), ka.max(kb));
            if ma != mb || off_a != off_b || !insts[lo + 1..hi].iter().all(|i| quiet(ops, i)) {
                return false;
            }
            (at_a, a, at_b, b) = (ka, *base_a, kb, *base_b);
        }
    };
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut n = 0;
        while n < f.blocks.insts(bi).len() {
            let found = (|| {
                let insts = f.blocks.insts(bi);
                let (w, is_sin, x, r1) = kind(&f.ops, &insts[n])?;
                let both = tab[w]?.2;
                for m in n + 1..insts.len() {
                    if let Some((w2, s2, x2, r2)) = kind(&f.ops, &insts[m]) {
                        if w2 == w && s2 != is_sin && same(&f.ops, insts, (n, x), (m, x2)) {
                            let touched = |v: VReg| {
                                insts[n + 1..m].iter().any(|i| {
                                    let mut t = false;
                                    for_uses(&f.ops, i, |u| t |= u == v);
                                    for_defs(&f.ops, i, |d| t |= d == v);
                                    t
                                })
                            };
                            let (rs, rc) = if is_sin { (r1, r2) } else { (r2, r1) };
                            if rs == rc {
                                return None;
                            }
                            // at the earlier call (reading its operand) or at the later one
                            if !touched(r2) {
                                return Some((m, n, rs, rc, both, x));
                            }
                            if !touched(r1) {
                                return Some((m, m, rs, rc, both, x2));
                            }
                            return None;
                        }
                    }
                }
                None
            })();
            if let Some((m, at, rs, rc, both, x)) = found {
                let mut b = f.blocks.at_mut(bi);
                b.set(at, f.ops.call(Callee::Host(both), [x], [rs, rc]));
                let drop = if at == n { m } else { n };
                b.remove(drop);
                changed = true;
            }
            n += 1;
        }
    }
    changed
}

pub fn branch_on_compare(f: &mut Func) -> bool {
    // a block ending in the test the branch would drop
    let tests = |b: BlockRef| matches!(b.term, Term::Branch(d, t, e) if t != e && matches!(b.insts.last(), Some(Inst::ICmpI(Cond::Eq | Cond::Ne, _, x, _, 0) | Inst::IBinI(IOp::Xor, _, x, _, 1)) if *x == d));
    if !f.blocks.iter().any(tests) {
        return false;
    }
    let nv = f.vregs.len();
    let mut cmp_only = vec![true; nv];
    let mut uses = vec![0u32; nv];
    for p in &f.params {
        cmp_only[p.vreg.0 as usize] = false;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| {
                if !matches!(i, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..)) {
                    cmp_only[d.0 as usize] = false;
                }
            });
            for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
        }
        tu.clear();
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let Term::Branch(d, t, e) = f.blocks[bi].term else { continue };
        if t == e || uses[d.0 as usize] != 1 {
            continue;
        }
        let Some(last) = f.blocks.insts(bi).last() else { continue };
        let (c, invert) = match *last {
            Inst::ICmpI(Cond::Eq, _, dd, c, 0) if dd == d => (c, true),
            Inst::ICmpI(Cond::Ne, _, dd, c, 0) if dd == d => (c, false),
            Inst::IBinI(IOp::Xor, _, dd, c, 1) if dd == d => (c, true),
            _ => continue,
        };
        // c is not redefined by the removed instruction itself, and holds a 0 / 1 compare
        if c == d || !cmp_only[c.0 as usize] || uses[c.0 as usize] != 1 {
            continue;
        }
        let mut b = f.blocks.at_mut(bi);
        b.pop();
        b.term = if invert { Term::Branch(c, e, t) } else { Term::Branch(c, t, e) };
        changed = true;
    }
    changed
}

/// The reciprocal of a power-of-two float constant (`bits` of an f32 / f64) when that is itself
/// a finite non-zero power of two, normal or subnormal: then `x / c` and `x * (1 / c)` are the
/// correctly rounded value of the same real number for every x (NaN, inf, zero and signs
/// included; an overflow or underflow of `x * r` rounds identically in both). Zero, inf, NaN and
/// non-powers of two have none; 1 / c rounds when it is not representable, which the power-of-two
/// check on the result rejects (an overflow gives inf, an underflow 0).
pub fn exact_recip(w: bool, bits: u64) -> Option<u64> {
    if w {
        let pow2 = |b: u64| {
            let m = b & ((1u64 << 52) - 1);
            let e = (b >> 52) & 0x7ff;
            e != 0x7ff && if e == 0 { m.count_ones() == 1 } else { m == 0 }
        };
        if !pow2(bits) {
            return None;
        }
        let r = (1.0 / f64::from_bits(bits)).to_bits();
        pow2(r).then_some(r)
    } else {
        let pow2 = |b: u32| {
            let m = b & ((1u32 << 23) - 1);
            let e = (b >> 23) & 0xff;
            e != 0xff && if e == 0 { m.count_ones() == 1 } else { m == 0 }
        };
        let bits = bits as u32;
        if !pow2(bits) {
            return None;
        }
        let r = (1.0 / f32::from_bits(bits)).to_bits();
        pow2(r).then_some(r as u64)
    }
}

/// `x / c` for a single-definition float constant c = +-2^k with an exact reciprocal becomes
/// `x * c^-1` (LLVM does the same for exact reciprocals; a multiply is far cheaper than a divide).
/// Not in a body that writes the floating-point control register: one of c and its reciprocal may
/// be a denormal, which reads as 0 there.
pub fn recip_pow2_div(f: &mut Func) -> bool {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::FBin(FOp::Div, ..)))) || any_inst(f, |i| matches!(i, Inst::FpEnv(true, _))) {
        return false;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut kf: Vec<Option<u64>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::Fconst(d, bits, _) = i {
                kf[d.0 as usize] = Some(*bits);
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut out: Vec<Inst> = Vec::new();
        let mut pos: Vec<_> = Vec::new();
        let (old, old_pos) = f.blocks.at_mut(bi).take();
        for (i, p) in old.into_iter().zip(old_pos) {
            if let Inst::FBin(FOp::Div, w, d, x, y) = i {
                if ndef[y.0 as usize] == 1 {
                    if let Some(r) = kf[y.0 as usize].and_then(|b| exact_recip(w, b)) {
                        let c = f.vreg(if w { Cls::F64 } else { Cls::F32 });
                        out.push(Inst::Fconst(c, r, w));
                        out.push(Inst::FBin(FOp::Mul, w, d, x, c));
                        pos.push(p);
                        pos.push(p);
                        changed = true;
                        continue;
                    }
                }
            }
            out.push(i);
            pos.push(p);
        }
        f.blocks.at_mut(bi).replace(&out, &pos);
    }
    changed
}

/// Rotates: `d = (x << k) | (x >> (w - k))` (either operand order) with both shifts by
/// `x << k | x >> (w - k)` (or in either operand order) for constant `k` in `1..w` on unsigned
/// 32-bit or 64-bit types becomes `d = x rotl k` (the shifts stay for DCE when nothing else
/// reads them). Supports loop-carried / multi-def `x` when both shifts are in the same block as
/// the `Or` and no instruction between the earlier shift and the `Or` redefines `x`.
pub fn combine_rotates(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut def_at: Vec<(u32, u32)> = vec![(u32::MAX, 0); nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k as u32);
            });
        }
    }
    let mut local_def: Vec<(u32, u32)> = vec![(u32::MAX, 0); nv];
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for k in 0..f.blocks.insts(bi).len() {
            if let Inst::IBin(IOp::Or, it, d, p, q) = f.blocks.insts(bi)[k] {
                let w = it.bits as i64;
                if w == 64 || (w == 32 && !it.signed) {
                    let find_shift = |v: VReg| -> Option<(IOp, IntTy, VReg, i64, u32, usize)> {
                        let (sb, sk) = if local_def[v.0 as usize].0 == bi as u32 {
                            (bi as u32, local_def[v.0 as usize].1 as usize)
                        } else if ndef[v.0 as usize] == 1 && def_at[v.0 as usize].0 != u32::MAX {
                            let (sb, sk) = def_at[v.0 as usize];
                            if sb == bi as u32 && sk as usize >= k {
                                return None;
                            }
                            (sb, sk as usize)
                        } else {
                            return None;
                        };
                        match f.blocks.insts(sb as usize)[sk] {
                            Inst::IBinI(op @ (IOp::Shl | IOp::Shr), sit, _, x, c) => Some((op, sit, x, c, sb, sk)),
                            _ => None,
                        }
                    };
                    if let (Some(a), Some(b)) = (find_shift(p), find_shift(q)) {
                        let (l, r) = if a.0 == IOp::Shl { (a, b) } else { (b, a) };
                        if l.0 == IOp::Shl
                            && r.0 == IOp::Shr
                            && l.2 == r.2
                            && !r.1.signed
                            && l.1.bits as i64 == w
                            && r.1.bits as i64 == w
                            && (1..w).contains(&l.3)
                            && l.3 + r.3 == w
                        {
                            let x = l.2;
                            let x_ok = if ndef[x.0 as usize] == 1 {
                                true
                            } else if l.4 == bi as u32 && r.4 == bi as u32 {
                                let lo = l.5.min(r.5);
                                let mut redef = false;
                                for inst in &f.blocks.insts(bi)[lo..k] {
                                    for_defs(&f.ops, inst, |def| redef |= def == x);
                                    if redef {
                                        break;
                                    }
                                }
                                !redef
                            } else {
                                false
                            };
                            if x_ok {
                                f.blocks.at_mut(bi).set(k, Inst::IBinI(IOp::Rotl, IntTy { bits: w as u8, signed: false }, d, x, l.3));
                                changed = true;
                            }
                        }
                    }
                }
            }
            for_defs(&f.ops, &f.blocks.insts(bi)[k], |d| {
                local_def[d.0 as usize] = (bi as u32, k as u32);
            });
        }
    }
    changed
}

/// The high word of a product of two sign-extended 64-bit values (`a as i128 * b as i128`) as one
/// signed high multiply. lower.rs (wide_arith) builds a 128-bit product's high word as
/// `umulh(x, y) + x * hi(y) + hi(x) * y`; when each high word is its low word's sign (`v >> 63`,
/// arithmetic) that sum is `smulh(x, y)` (mod 2^64), which LLVM selects as one `imul` (x64) /
/// `smulh` (arm64). Geometry's i128 cross products, orientations and sort keys (the slicer's clip:
/// `cross`, `dot`, `orient`) paid two shifts, three multiplies and two adds per product, and the
/// registers they hold. The chain must be one block's (as lowering emits it) and every vreg in it
/// defined once, so each reads the values the high multiply reads. Returns whether anything changed.
pub fn signed_mulhi(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut def_at: Vec<(u32, u32)> = vec![(u32::MAX, 0); nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k as u32);
            });
        }
    }
    // v's only definition, when it is in block `bi`
    let def_in = |f: &Func, v: VReg, bi: usize| -> Option<Inst> {
        if ndef[v.0 as usize] != 1 || def_at[v.0 as usize].0 as usize != bi {
            return None;
        }
        Some(f.blocks.insts(bi)[def_at[v.0 as usize].1 as usize].clone())
    };
    // v = x >> 63 (arithmetic, 64 bits): x's sign word
    let sign_of = |f: &Func, v: VReg| -> Option<VReg> {
        if ndef[v.0 as usize] != 1 {
            return None;
        }
        let (bi, k) = def_at[v.0 as usize];
        if bi == u32::MAX {
            return None;
        }
        let x = match f.blocks.insts(bi as usize)[k as usize] {
            Inst::IBinI(IOp::Shr, IntTy { bits: 64, signed: true }, _, x, 63) => x,
            // (before immediates are folded in) the count a constant 63
            Inst::IBin(IOp::Shr, IntTy { bits: 64, signed: true }, _, x, c) if ndef[c.0 as usize] == 1 && def_at[c.0 as usize].0 != u32::MAX => {
                let (cb, ck) = def_at[c.0 as usize];
                match f.blocks.insts(cb as usize)[ck as usize] {
                    Inst::Iconst(_, 63) => x,
                    _ => return None,
                }
            }
            _ => return None,
        };
        (ndef[x.0 as usize] == 1).then_some(x)
    };
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for k in 0..f.blocks.insts(bi).len() {
            let (d, p, q) = match f.blocks.insts(bi)[k] {
                Inst::IBin(IOp::Add, IntTy { bits: 64, .. }, d, p, q) => (d, p, q),
                _ => continue,
            };
            // the three addends: one operand is itself an add of two
            let terms = [(p, q), (q, p)].into_iter().find_map(|(inner, outer)| match def_in(f, inner, bi) {
                Some(Inst::IBin(IOp::Add, IntTy { bits: 64, .. }, _, t1, t2)) => Some([t1, t2, outer]),
                _ => None,
            });
            let Some(terms) = terms else { continue };
            let found = (0..3).find_map(|h| {
                let Some(Inst::IBin(IOp::MulHi, IntTy { bits: 64, signed: false }, _, x, y)) = def_in(f, terms[h], bi) else { return None };
                if ndef[x.0 as usize] != 1 || ndef[y.0 as usize] != 1 {
                    return None;
                }
                // the other two: x * sign(y) and sign(x) * y, either operand order
                let (mut xs, mut sy) = (false, false);
                for t in (0..3).filter(|&t| t != h) {
                    let Some(Inst::IBin(IOp::Mul, IntTy { bits: 64, .. }, _, a, b)) = def_in(f, terms[t], bi) else { return None };
                    let is = |v: VReg, s: VReg, of: VReg| v == of && sign_of(f, s) == Some(if of == x { y } else { x });
                    if !xs && (is(a, b, x) || is(b, a, x)) {
                        xs = true;
                    } else if !sy && (is(a, b, y) || is(b, a, y)) {
                        sy = true;
                    } else {
                        return None;
                    }
                }
                (xs && sy).then_some((x, y))
            });
            if let Some((x, y)) = found {
                f.blocks.at_mut(bi).set(k, Inst::IBin(IOp::MulHi, I64, d, x, y));
                changed = true;
            }
        }
    }
    changed
}

/// Float loads read only as their bits (`f32::to_bits` of a loaded float: `total_cmp`, float
/// hashing and radix keys) load the integer directly: `Load(F32, x); FToBits(d, x)` ->
/// `Load(Int(4), t); Mov(d, t)` (F64: Int(8)), and integer loads read only through `BitsToF`
/// load the float. One definition and one use of x; the load stays where it was, so no store
/// can come between. Returns whether anything changed.
pub fn load_bits(f: &mut Func) -> bool {
    // a load changes kind only for a conversion that reads it
    if !any_inst(f, |i| matches!(i, Inst::Conv(Conv::FToBits(_) | Conv::BitsToF(_) | Conv::IntToInt(IntTy { bits: 8 | 16 | 32, .. }), ..))) {
        return false;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    // x -> the memory kind its one reader wants
    let mut want: Vec<Option<Mem>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::Conv(c, _, x) = *i {
                let m = match c {
                    Conv::FToBits(w) => Mem::Int(if w { 8 } else { 4 }, false),
                    Conv::BitsToF(w) => if w { Mem::F64 } else { Mem::F32 },
                    // a narrow integer load re-extended at its own width: the load extends
                    // (`to_bits() as i32` of a loaded f32: movsxd from memory)
                    Conv::IntToInt(t) if matches!(t.bits, 8 | 16 | 32) => Mem::Int(t.bits / 8, t.signed),
                    _ => continue,
                };
                if ndef[x.0 as usize] == 1 && nuse[x.0 as usize] == 1 {
                    want[x.0 as usize] = Some(m);
                }
            }
        }
    }
    // the loads that qualify: x -> its replacement t (of the reader's class)
    let mut repl: Vec<Option<VReg>> = vec![None; nv];
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for ii in 0..f.blocks.insts(bi).len() {
            let Inst::Load(m, x, base, off) = f.blocks.insts(bi)[ii] else { continue };
            let Some(w) = want[x.0 as usize] else { continue };
            let ok = matches!((m, w), (Mem::F32, Mem::Int(4, _)) | (Mem::F64, Mem::Int(8, _)) | (Mem::Int(4, _), Mem::F32) | (Mem::Int(8, _), Mem::F64))
                || matches!((m, w), (Mem::Int(a, _), Mem::Int(b, _)) if a == b && a < 8);
            if !ok {
                continue;
            }
            let cls = if matches!(w, Mem::Int(..)) { Cls::I } else if w == Mem::F32 { Cls::F32 } else { Cls::F64 };
            let t = f.vreg(cls);
            repl.resize(f.vregs.len(), None);
            repl[x.0 as usize] = Some(t);
            f.blocks.at_mut(bi).set(ii, Inst::Load(w, t, base, off));
            changed = true;
        }
    }
    if !changed {
        return false;
    }
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in b.insts_mut().iter_mut() {
            if let Inst::Conv(Conv::FToBits(_) | Conv::BitsToF(_) | Conv::IntToInt(_), d, x) = *i {
                if let Some(Some(t)) = repl.get(x.0 as usize) {
                    *i = Inst::Mov(d, *t);
                }
            }
        }
    }
    true
}

/// Removes pure instructions whose results are dead by liveness: the definitions `dce`'s use
/// counts cannot see because the vreg has several (SROA cells' entry zeros overwritten before
/// any read, instructions `thread_known` copied whose values are not needed on that path).
pub fn live_dce(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    if nb == 0 {
        return false;
    }
    // only multi-def vregs take part (a single-def dead vreg is dce's, by use counts)
    let mut guard = Scratch::take(DCE_SCRATCH, !crate::stats::opt_env_off("-dcescratch"));
    let scratch = guard.get(nv.max(nb));
    let ndef = reset_vec(&mut scratch.cnt, nv, 0u32);
    let mut multi = 0;
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| {
                let count = &mut ndef[d.0 as usize];
                multi += usize::from(*count == 1);
                *count += 1;
            });
        }
    }
    for p in &f.params {
        let count = &mut ndef[p.vreg.0 as usize];
        multi -= usize::from(*count > 1);
        *count = 0;
    }
    if multi == 0 { return false; }
    scratch_ready(&mut scratch.reach, nb);
    scratch_ready(&mut scratch.stack, nb);
    let reach = &mut scratch.reach;
    reachable_into(f, reach, &mut scratch.stack);
    let mut ng = 0u32;
    // When all multiply-defined values fit one word, classifying local
    // ones cannot save a word unless every one of them is local. A local
    // value is killed before its first read, so its live-in is empty.
    let packed = multi <= 64;
    let idx = reset_vec(&mut scratch.idx, if packed { 0 } else { nv }, u32::MAX);
    let mask = reset_vec(&mut scratch.mask, if packed { nv } else { 0 }, 0u64);
    if packed {
        for (v, &n) in ndef.iter().enumerate() {
            if n > 1 {
                mask[v] = 1u64 << ng;
                ng += 1;
            }
        }
    } else {
        // A local value's first mention must be a definition, and all
        // subsequent mentions must be in that same block.
        const GLOBAL: u32 = u32::MAX - 1;
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] { continue; }
            let read = |u: VReg, idx: &mut [u32]| {
                let v = u.0 as usize;
                if ndef[v] > 1 && idx[v] != bi as u32 { idx[v] = GLOBAL; }
            };
            for i in b.insts {
                i.for_uses(&f.ops, |u| read(u, idx));
                i.for_defs(&f.ops, |d| {
                    let v = d.0 as usize;
                    if ndef[v] > 1 && idx[v] != bi as u32 {
                        idx[v] = if idx[v] == u32::MAX { bi as u32 } else { GLOBAL };
                    }
                });
            }
            b.term.for_uses(&f.ops, |u| read(u, idx));
        }
        let mut any_cand = false;
        for x in idx.iter_mut() {
            any_cand |= *x != u32::MAX;
            if *x == GLOBAL {
                *x = ng;
                ng += 1;
            } else {
                *x = u32::MAX;
            }
        }
        if !any_cand { return false; }
    }
    let operands = |i: &Inst, ops: &OpPool| {
        let (mut inputs, mut defs, mut only_multi) = (0, 0, true);
        i.for_uses_defs(ops, |u| inputs |= mask[u.0 as usize], |d| {
            let bit = mask[d.0 as usize];
            only_multi &= bit != 0;
            defs |= bit;
        });
        (inputs, defs, only_multi)
    };
    if packed && crate::regalloc::forward_edges(f, reach) {
        // Successors are complete when we reach a block. Propagate its
        // original reads to predecessors, even for instructions deleted
        // here. Only the local dead-write test sees those reads disappear.
        relax_base::zone_alloc::pass_checkpoint();
        let live_in = reset_vec(&mut scratch.live_in, nb, 0u64);
        let keep = &mut scratch.removed;
        scratch_ready(keep, 1);
        let mut any = false;
        for bi in (0..nb).rev() {
            if !reach[bi] { continue; }
            let mut b = f.blocks.at_mut(bi);
            let mut live = 0;
            for t in b.term.succs(&f.ops) { live |= live_in[t as usize]; }
            b.term.for_uses(&f.ops, |u| live |= mask[u.0 as usize]);
            let mut original = live;
            keep.clear();
            for (k, i) in b.insts().iter().enumerate().rev() {
                let (inputs, defs, only_multi) = operands(i, &f.ops);
                original = (original & !defs) | inputs;
                if defs != 0 && only_multi && live & defs == 0 && is_pure(i) && !i.is_call() {
                    if keep.is_empty() { keep.resize(b.insts().len(), true); }
                    keep[k] = false;
                } else {
                    live = (live & !defs) | inputs;
                }
            }
            live_in[bi] = original;
            if !keep.is_empty() {
                any = true;
                b.retain(|k, _| keep[k]);
            }
        }
        return any;
    }
    let words = (ng as usize + 63) / 64;
    // Keep the masks only for instructions that touch a tracked value.
    // The reverse walk then visits those instructions directly.
    let touches = &mut scratch.touches;
    scratch_ready(touches, 1);
    let ends = reset_vec(&mut scratch.ends, if packed { nb } else { 0 }, 0u32);
    let live_in = &mut scratch.live_in;
    if words > 0 {
        let gen = reset_vec(&mut scratch.gen, nb * words, 0u64);
        let kill = reset_vec(&mut scratch.kill, nb * words, 0u64);
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            if packed {
                let (mut g, mut k) = (0, 0);
                for (ii, i) in b.insts.iter().enumerate() {
                    let (inputs, defs, only_multi) = operands(i, &f.ops);
                    if inputs | defs == 0 { continue; }
                    // A read-modify-write reads the previous definition.
                    g |= inputs & !k;
                    k |= defs;
                    touches.push(Touch { inputs, defs, at: ii as u32, only_multi });
                }
                ends[bi] = touches.len() as u32;
                b.term.for_uses(&f.ops, |u| g |= mask[u.0 as usize] & !k);
                gen[bi] = g;
                kill[bi] = k;
                continue;
            }
            let g = &mut gen[bi * words..(bi + 1) * words];
            let k = &mut kill[bi * words..(bi + 1) * words];
            for i in b.insts {
                for_uses(&f.ops, i, |u| {
                    let x = idx[u.0 as usize];
                    if x != u32::MAX && k[x as usize >> 6] & (1u64 << (x & 63)) == 0 {
                        g[x as usize >> 6] |= 1u64 << (x & 63);
                    }
                });
                for_defs(&f.ops, i, |d| {
                    let x = idx[d.0 as usize];
                    if x != u32::MAX {
                        k[x as usize >> 6] |= 1u64 << (x & 63);
                    }
                });
            }
            b.term.for_uses(&f.ops, |u| {
                let x = idx[u.0 as usize];
                if x != u32::MAX && k[x as usize >> 6] & (1u64 << (x & 63)) == 0 {
                    g[x as usize >> 6] |= 1u64 << (x & 63);
                }
            });
        }
        reset_vec(live_in, nb * words, 0u64);
        crate::regalloc::solve_live_in(f, reach, words, gen, kill, live_in);
    }
    let mut any = false;
    let live = reset_vec(&mut scratch.live, words, 0u64);
    let loc_live = reset_vec(&mut scratch.local_live, if packed { 0 } else { nv }, 0u32);
    let mut ep = 0u32;
    let keep = &mut scratch.removed;
    scratch_ready(keep, 1);
    let mut start = 0;
    for bi in 0..nb {
        if !reach[bi] || f.blocks.insts(bi).is_empty() {
            continue;
        }
        if ep == u32::MAX {
            loc_live.fill(0);
            ep = 0;
        }
        ep += 1;
        let cur_ep = ep;
        if words > 0 {
            live.fill(0);
            for t in f.blocks[bi].term.succs(&f.ops) {
                let base = t as usize * words;
                bit_or_assign(live, &live_in[base..base + words]);
            }
        }
        let mut b = f.blocks.at_mut(bi);
        b.term.for_uses(&f.ops, |u| {
            let vi = u.0 as usize;
            if packed {
                live[0] |= mask[vi];
                return;
            }
            let x = idx[vi];
            if x != u32::MAX {
                live[x as usize >> 6] |= 1u64 << (x & 63);
            } else if ndef[vi] > 1 {
                loc_live[vi] = cur_ep;
            }
        });
        keep.clear();
        let mut discard = |k: usize| {
            if keep.is_empty() { keep.resize(b.insts().len(), true); }
            keep[k] = false;
        };
        if packed {
            let mut word = live[0];
            let end = ends[bi] as usize;
            for &Touch { inputs, defs, at, only_multi } in touches[start..end].iter().rev() {
                let k = at as usize;
                if defs != 0 && only_multi && word & defs == 0 && is_pure(&b.insts()[k]) && !matches!(b.insts()[k], any_call!()) {
                    discard(k);
                } else {
                    word = (word & !defs) | inputs;
                }
            }
            start = end;
        }
        let count = if packed { 0 } else { b.insts().len() };
        for k in (0..count).rev() {
            let i = &b.insts()[k];
            let mut has_def = false;
            let mut all_dead = true;
            // Clearing an already-dead definition has no effect, even
            // when the instruction itself is then discarded.
            for_defs(&f.ops, i, |d| {
                has_def = true;
                let vi = d.0 as usize;
                let x = idx[vi];
                if x != u32::MAX {
                    let word = &mut live[x as usize >> 6];
                    let bit = 1u64 << (x & 63);
                    all_dead &= *word & bit == 0;
                    *word &= !bit;
                } else if ndef[vi] <= 1 {
                    all_dead = false;
                } else {
                    all_dead &= loc_live[vi] != cur_ep;
                    loc_live[vi] = 0;
                }
            });
            if has_def && all_dead && is_pure(i) && !matches!(i, any_call!()) {
                discard(k);
                continue;
            }
            for_uses(&f.ops, i, |u| {
                let vi = u.0 as usize;
                let x = idx[vi];
                if x != u32::MAX {
                    live[x as usize >> 6] |= 1u64 << (x & 63);
                } else if ndef[vi] > 1 {
                    loc_live[vi] = cur_ep;
                }
            });
        }
        if !keep.is_empty() {
            any = true;
            b.retain(|k, _| keep[k]);
        }
    }
    any
}

pub fn no_noalias(options: &relax_session::Options) -> bool {
    options.no_noalias
}

/// Largest constant-size memcpy turned into an inline `Copy`.
pub const INLINE_COPY_MAX: i64 = 64;

pub static MEM_FNS: std::sync::OnceLock<(Sym, Sym)> = std::sync::OnceLock::new();

pub fn mem_fns() -> Option<(Sym, Sym)> {
    MEM_FNS.get().copied()
}

static MEMSET: std::sync::OnceLock<Sym> = std::sync::OnceLock::new();

/// The host memset (the runtime registers it once): like memcpy and memmove, it keeps no copy of
/// the address it fills.
pub fn set_memset(memset: Sym) {
    let _ = MEMSET.set(memset);
}

/// Most instructions a branch block may have to be copied into a predecessor by `thread_known`.
pub const THREAD_MAX_INSTS: usize = 8;

/// Jump threading over values known on an edge: a predecessor P that ends in `Jump(B)` and
/// knows (from its own constants, or its single-predecessor chain's) the values B's branch
/// condition is computed from, jumps straight to the branch's target. This is the
/// construct-then-match of small enums after inlining (`Some(x)` built, then `is_some` /
/// `?` / `match` on it): the tag is a constant on each incoming edge. The path's
/// instructions are copied into P (RIR is not SSA: a vreg may have several definitions);
/// `live_dce` then removes the copies this path does not need.
#[inline(never)]
/// `p == 0` / `p != 0` of a pointer that cannot be null become constants: the Option<&T> /
/// Option<NonNull<T>> niche tests a slice iterator's next() leaves per element (rustc knows
/// the pointers are nonnull). Non-null: stack slot, symbol and function addresses, loads
/// lowering marked (Func::nonnull: a field whose type excludes 0), dereferenceable params,
/// in-bounds pointer offsets (`add` / `sub` / `offset`: an add or subtract whose result
/// lowering marked, its only definition) from a non-null base, and a vreg all of whose
/// definitions are non-null (a loop's pointer cell: start, then +4). Any other arithmetic may
/// reach 0 (`wrapping_add`, integers). A test of `c ? p : 0` with p non-null (an Option<&T> built
/// from a bounds check) becomes a test of c.
pub fn fold_nonnull(f: &mut Func) -> bool {
    fold_nonnull_for(f, false)
}

/// Whether the last definition of `x` in front of instruction `k` of its block (looked for a
/// few instructions back, through copies) is one `fold_nonnull` calls possibly null. One such
/// definition is enough: `false` leaves the question open.
fn maybe_null_before(f: &Func, bi: usize, k: usize, mut x: VReg, w32: bool) -> bool {
    const BACK: usize = 32;
    let insts = f.blocks.insts(bi);
    for at in (k.saturating_sub(BACK)..k).rev() {
        let i = &insts[at];
        let mut hit = false;
        for_defs(&f.ops, i, |d| hit |= d == x);
        if !hit { continue; }
        match *i {
            Inst::Mov(_, from) => x = from,
            Inst::Sel(..) => return false,
            _ => return !gives_nonnull(f, bi, at, i, w32),
        }
    }
    false
}

/// Whether instruction `k` of block `bi` may give `fold_nonnull` a non-null pointer, its inputs
/// willing (copies and selects apart).
fn gives_nonnull(f: &Func, bi: usize, k: usize, i: &Inst, w32: bool) -> bool {
    match *i {
        Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) => true,
        any_call!() if let Some(CallRef { callee: Callee::Fn(_), rets, .. }) = f.ops.as_call(i) && rets.len() == 1 => site_summary(f, bi, k).is_nonnull_ret(),
        Inst::Load(Mem::Int(8 | 4, _), d, ..) | Inst::LoadX(Mem::Int(8 | 4, _), d, ..) => f.has(d, NONNULL),
        Inst::IBinI(IOp::Add | IOp::Sub, it, d, ..) | Inst::IBin(IOp::Add | IOp::Sub, it, d, ..) =>
            f.has(d, NONNULL) && (it.bits == 64 || w32 && it.bits == 32 && !it.signed),
        _ => false,
    }
}

/// fold_nonnull; `w32`: pointers are 32-bit (wasm32), so 32-bit unsigned address arithmetic
/// (the pointer's width) keeps a non-null base non-null as 64-bit arithmetic does.
pub fn fold_nonnull_for(f: &mut Func, w32: bool) -> bool {
    fold_nonnull_in(f, w32, &mut FuncAnalysis::new())
}

fn fold_nonnull_in(f: &mut Func, w32: bool, graph: &mut FuncAnalysis) -> bool {
    // (only a compare with zero folds)
    // Most tests read a boolean or an integer computed just in front of them: a definition there
    // that may be null decides the test. The tables are for the others (`open`, `left` of them).
    let nv = f.vregs.len();
    let mut open: Vec<bool> = Vec::new();
    let mut left = 0usize;
    for (bi, b) in f.blocks.iter().enumerate().filter(|(_, b)| b.may_have(op::CMP_ZERO)) {
        for (k, i) in b.insts.iter().enumerate() {
            let Inst::ICmpI(Cond::Eq | Cond::Ne, _, _, x, 0) = *i else { continue };
            if open.get(x.0 as usize) == Some(&true) || maybe_null_before(f, bi, k, x, w32) { continue; }
            if open.is_empty() { open.resize(nv, false); }
            open[x.0 as usize] = true;
            left += 1;
        }
    }
    // A tested register with one definition that may be null, wherever it is, is settled too.
    for p in &f.params {
        if left > 0 && !f.has(p.vreg, NONNULL | HAS_DEREF) && std::mem::take(&mut open[p.vreg.0 as usize]) { left -= 1; }
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        if left == 0 { return false; }
        for (k, i) in b.insts.iter().enumerate() {
            let mut tested = false;
            for_defs(&f.ops, i, |d| tested |= open[d.0 as usize]);
            if tested && !matches!(i, Inst::Mov(..) | Inst::Sel(..)) && !gives_nonnull(f, bi, k, i, w32) {
                for_defs(&f.ops, i, |d| left -= std::mem::take(&mut open[d.0 as usize]) as usize);
            }
        }
    }
    if left == 0 { return false; }
    // optimistic: every vreg some definition could make non-null starts as such; a definition
    // that is not removes it, to a fixpoint
    let mut nn = vec![true; nv];
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
        if !f.has(p.vreg, NONNULL | HAS_DEREF) {
            nn[p.vreg.0 as usize] = false;
        }
    }
    // A definition can revoke non-nullness only once. Link the dependent
    // destinations of copies, selects and in-bounds offsets to their sources.
    let mut head = vec![usize::MAX; nv];
    let mut edges = Vec::new();
    let mut dependent = |src: VReg, d: VReg| {
        let next = std::mem::replace(&mut head[src.0 as usize], edges.len());
        edges.push((d, next));
    };
    let mut offsets = Vec::new();
    let mut tests = Vec::new();
    let mut sels = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            let can = match *i {
                Inst::Mov(d, x) => { dependent(x, d); true }
                Inst::Sel(d, _, x, y) => { dependent(x, d); dependent(y, d); sels.push((bi as u32, k)); true }
                Inst::IBinI(IOp::Add | IOp::Sub, _, d, x, _) | Inst::IBin(IOp::Add | IOp::Sub, _, d, x, _) => {
                    let can = gives_nonnull(f, bi, k, i, w32);
                    if can {
                        offsets.push(d);
                        dependent(x, d);
                    }
                    can
                }
                Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), _, d, x, 0) => {
                    tests.push((bi, k, c, d, x));
                    false
                }
                _ => gives_nonnull(f, bi, k, i, w32),
            };
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                nn[d.0 as usize] &= can;
            });
        }
    }
    // A second definition of a marked offset need not be in bounds.
    for d in offsets {
        nn[d.0 as usize] &= ndef[d.0 as usize] == 1;
    }
    let mut work = Vec::new();
    for v in 0..nv {
        nn[v] &= ndef[v] > 0;
        if !nn[v] && head[v] != usize::MAX { work.push(head[v]); }
    }
    let picks = null_selects(f, &sels, &ndef, &nn);
    if !tests.iter().any(|&(_, _, _, _, x)| nn[x.0 as usize] || picks.get(x.0 as usize).is_some_and(|p| p.is_some())) { return false; }
    while let Some(mut at) = work.pop() {
        while at != usize::MAX {
            let (d, next) = edges[at];
            let v = d.0 as usize;
            if std::mem::replace(&mut nn[v], false) && head[v] != usize::MAX {
                work.push(head[v]);
            }
            at = next;
        }
    }
    let mut folded = false;
    for (bi, k, test) in tested_selects(f, &tests, &picks, &ndef, &nn, w32, graph) {
        f.blocks.at_mut(bi).set(k, test);
        folded = true;
    }
    for (bi, k, c, d, x) in tests {
        if nn[x.0 as usize] {
            f.blocks.at_mut(bi).set(k, Inst::Iconst(d, (c == Cond::Ne) as i64));
            folded = true;
        }
    }
    folded
}

/// A select `x = c ? p : q`: where it is, c, p and q.
type NullSelect = ((u32, usize), VReg, VReg, VReg);

/// Per value, the select that makes it, when one arm may be non-null (`nn`) and the other not. The
/// value and the condition have one definition each. Empty without any.
fn null_selects(f: &Func, sels: &[(u32, usize)], ndef: &[u32], nn: &[bool]) -> Vec<Option<NullSelect>> {
    let mut made_by = Vec::new();
    for &(sb, sk) in sels {
        let Inst::Sel(x, c, p, q) = f.blocks.insts(sb as usize)[sk] else { continue };
        if ndef[x.0 as usize] == 1 && ndef[c.0 as usize] == 1 && nn[p.0 as usize] != nn[q.0 as usize] {
            if made_by.is_empty() { made_by.resize(f.vregs.len(), None); }
            made_by[x.0 as usize] = Some(((sb, sk), c, p, q));
        }
    }
    made_by
}

/// The null tests of `x = c ? p : 0` (or `c ? 0 : p`) with the test of c that replaces each where
/// p is non-null: (block, instruction, that test); and the select itself with a copy of p, when
/// only what a test's finding p leads to reads x. c's definition is in front of x's and x's in
/// front of the test on every path: c still holds what x was made from. p is non-null by `nn`, or
/// an in-bounds offset of a pointer that every path to the offset has tested (a page of a table
/// of `Option<Box<_>>`).
fn tested_selects(f: &Func, tests: &[(usize, usize, Cond, VReg, VReg)], picks: &[Option<NullSelect>], ndef: &[u32], nn: &[bool], w32: bool, graph: &mut FuncAnalysis) -> Vec<(usize, usize, Inst)> {
    if picks.is_empty() || !tests.iter().any(|t| picks[t.4.0 as usize].is_some()) { return Vec::new(); }
    // the arms that are 0 at every definition, and where each value is made
    let mut zeros = vec![0u32; f.vregs.len()];
    let mut made = vec![None; f.vregs.len()];
    let mut npred = vec![0u32; f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            if let Inst::Iconst(d, 0) = *i { zeros[d.0 as usize] += 1; }
            for_defs(&f.ops, i, |d| made[d.0 as usize] = Some((bi as u32, k)));
        }
        for t in b.term.succs(&f.ops) { npred[t as usize] += 1; }
    }
    let once = |v: VReg| ndef[v.0 as usize] == 1;
    let zero = |v: VReg| ndef[v.0 as usize] > 0 && zeros[v.0 as usize] == ndef[v.0 as usize];
    let dom = graph.dom(f);
    let before = |a: (u32, usize), b: (u32, usize)| if a.0 == b.0 { a.1 < b.1 } else { dom.reaches_and_dominates(a.0, b.0) };
    // (a parameter is written in front of everything)
    let made_before = |v: VReg, at: (u32, usize)| once(v) && made[v.0 as usize].is_none_or(|d| before(d, at));
    // Whether every path to block `b` last came through a branch that found x non-null. The walk
    // up the dominator tree is short: the test stands next to the access it guards.
    let tested = |x: VReg, mut b: u32| {
        const UP: usize = 16;
        for _ in 0..UP {
            let p = dom.idom(b);
            if p == u32::MAX || p == b { return false; }
            if let (1, &Term::Branch(t, yes, no)) = (npred[b as usize], &f.blocks[p as usize].term) {
                let found = t == x && yes == b || made[t.0 as usize].is_some_and(|at| match f.blocks.insts(at.0 as usize)[at.1] {
                    Inst::ICmpI(cond @ (Cond::Eq | Cond::Ne), _, _, y, 0) => y == x && (cond == Cond::Ne) == (yes == b) && made_before(x, at) && before(at, (p, usize::MAX)),
                    _ => false,
                });
                if yes != no && found && once(t) && made_before(x, (p, usize::MAX)) { return true; }
            }
            b = p;
        }
        false
    };
    let nonnull = |p: VReg| nn[p.0 as usize] || once(p) && made[p.0 as usize].is_some_and(|at| {
        let i = &f.blocks.insts(at.0 as usize)[at.1];
        match *i {
            Inst::IBinI(IOp::Add | IOp::Sub, _, _, x, _) | Inst::IBin(IOp::Add | IOp::Sub, _, _, x, _) =>
                gives_nonnull(f, at.0 as usize, at.1, i, w32) && made_before(x, at) && tested(x, at.0),
            _ => false,
        }
    });
    let mut edits = Vec::new();
    // per value: the select's place and p, the test, and the block that only its finding p leads to
    let mut reads: FxHashMap<VReg, ((u32, usize), VReg, (u32, usize), u32)> = Default::default();
    for &(bi, k, cond0, d, x) in tests {
        let Some((sel, c, p, q)) = picks[x.0 as usize] else { continue };
        let at = (bi as u32, k);
        let (p, cond) = if zero(q) { (p, cond0) } else if zero(p) { (q, if cond0 == Cond::Eq { Cond::Ne } else { Cond::Eq }) } else { continue };
        if !(made_before(c, sel) && before(sel, at) && nonnull(p)) { continue; }
        edits.push((bi, k, Inst::ICmpI(cond, false, d, c, 0)));
        if let (true, &Term::Branch(t, yes, no)) = (once(d), &f.blocks[bi].term) {
            let to = if cond0 == Cond::Ne { yes } else { no };
            // (the function's entry is one more way into block 0)
            if t == d && yes != no && to != 0 && npred[to as usize] == 1 { reads.entry(x).or_insert((sel, p, at, to)); }
        }
    }
    // x read only where the test found p: the select is a copy of p
    if !reads.is_empty() {
        for (bi, b) in f.blocks.iter().enumerate() {
            let elsewhere = |v: VReg, k: usize, reads: &mut FxHashMap<_, _>| {
                if reads.get(&v).is_some_and(|&(_, _, at, to)| at != (bi as u32, k) && !dom.reaches_and_dominates(to, bi as u32)) { reads.remove(&v); }
            };
            for (k, i) in b.insts.iter().enumerate() { for_uses(&f.ops, i, |v| elsewhere(v, k, &mut reads)); }
            b.term.for_uses(&f.ops, |v| elsewhere(v, usize::MAX, &mut reads));
        }
        edits.extend(reads.into_iter().map(|(x, ((sb, sk), p, ..))| (sb as usize, sk, Inst::Mov(x, p))));
    }
    edits
}

#[derive(Default)]
struct SinkPlan {
    npred: Vec<u32>,
    forward: bool,
    written: Vec<u32>,
    cand: Vec<(usize, usize)>,
    remove: Vec<bool>,
}

impl SinkPlan {
    fn prepare(&mut self, f: &Func) -> bool {
        let nb = f.blocks.len();
        if nb <= 1 { return false; }
        let npred = reset_vec(&mut self.npred, nb, 0);
        self.forward = true;
        for (bi, b) in f.blocks.iter().enumerate() {
            b.term.for_succs(&f.ops, |s| {
                self.forward &= s as usize > bi;
                npred[s as usize] += 1;
            });
        }
        f.blocks.iter().enumerate().any(|(bi, b)| !b.insts.is_empty() && matches!(b.term, Term::Branch(..) | Term::Jump(..))
            && b.term.succs(&f.ops).any(|s| Self::target(npred, bi, s as usize)))
    }

    fn target(npred: &[u32], bi: usize, s: usize) -> bool {
        s != bi && s != 0 && npred[s] == 1
    }
}

/// Move a result used in just one successor onto that edge. Decisions use the original
/// use blocks, and arrivals are installed only at the end: one sweep, without cascading.
pub fn sink_to_successor(f: &mut Func) -> bool {
    let mut guard = Scratch::take(DCE_SCRATCH, !crate::stats::opt_env_off("-dcescratch"));
    let scratch = guard.get(f.vregs.len().max(f.blocks.len()));
    let plan = &mut scratch.sink;
    if !plan.prepare(f) { return false; }
    let ndef = reset_vec(&mut scratch.ndef, f.vregs.len(), 0u32);
    let vals = reset_vec(&mut scratch.vals, f.vregs.len(), ValueUse::UNSEEN);
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut read = |u: VReg| vals[u.0 as usize].read_in(bi as u32);
        for i in b.insts {
            i.for_uses_defs(&f.ops, &mut read, |d| ndef[d.0 as usize] += 1);
        }
        b.term.for_uses(&f.ops, read);
    }
    sink_with_counts(f, ndef, vals, plan, None, &mut FuncAnalysis::new())
}

// Move selected instructions and positions in program order. Compact
// the source once, even if a large fraction of a loop body moves.
fn take_selected(b: &mut BlockMut<'_>, selected: &[bool], mut take: impl FnMut(Inst, u64)) {
    for (k, i) in b.insts().iter().enumerate().filter(|&(k, _)| selected[k]) {
        take(*i, b.pos().at(k));
    }
    b.retain(|k, _| !selected[k]);
}

/// `sink_to_successor` over `vals`' reading blocks. With `reach`, the definitions in reachable
/// blocks that move keep their place in `vals`.
fn sink_with_counts(f: &mut Func, ndef: &[u32], vals: &mut [ValueUse], plan: &mut SinkPlan, reach: Option<&[bool]>, graph: &mut FuncAnalysis) -> bool {
    // Both ends of a move have equal reachability: the destination is
    // a non-entry block whose only predecessor is the source.
    let reindex = |ops: &OpPool, bi: usize, b: BlockRef<'_>, vals: &mut [ValueUse]| {
        if !reach.is_some_and(|r| r[bi]) { return; }
        for (k, i) in b.insts.iter().enumerate() {
            i.for_defs(ops, |d| {
                let v = &mut vals[d.0 as usize];
                if v.def_block < ValueUse::MANY { (v.def_block, v.def_at) = (bi as u32, k as u32); }
            });
        }
    };
    let nb = f.blocks.len();
    let mut arrivals: Vec<Vec<(Inst, u64)>> = Vec::new();
    let written = reset_vec(&mut plan.written, f.vregs.len(), u32::MAX);
    let mut changed = false;
    let cand = &mut plan.cand;
    let remove = &mut plan.remove;
    scratch_ready(cand, 1);
    scratch_ready(remove, 1);
    let target = |bi: usize, s: usize| SinkPlan::target(&plan.npred, bi, s);
    for bi in 0..nb {
        // Do not move work into an unwind pad or across an invoke's final call.
        if !matches!(f.blocks[bi].term, Term::Branch(..) | Term::Jump(..)) {
            continue;
        }
        if !f.blocks[bi].term.succs(&f.ops).any(|s| target(bi, s as usize)) {
            continue;
        }
        let b = f.blocks.at(bi);
        cand.clear();
        let mut memory_effect = false;
        for (ii, i) in b.insts.iter().enumerate().rev() {
            // A candidate has no use in this block, so its result cannot
            // also be an input. Record definitions before checking inputs.
            let mut dest = None;
            let mut multiple = false;
            for_defs(&f.ops, i, |d| {
                multiple |= dest.replace(d).is_some();
                written[d.0 as usize] = bi as u32;
            });
            if let Some(d) = dest.filter(|d| !multiple && ndef[d.0 as usize] == 1) {
                let s = vals[d.0 as usize].use_block as usize;
                if s < nb && target(bi, s) && b.term.succs(&f.ops).any(|t| t as usize == s)
                    && (!memory_effect || !matches!(i, Inst::Load(..))) && is_pure(i)
                    && !matches!(i, Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..))
                {
                    let mut overwritten = false;
                    for_uses(&f.ops, i, |v| overwritten |= written[v.0 as usize] == bi as u32);
                    if overwritten { continue; }
                    // Counted loops need their header intact. Byte-map widening
                    // needs loads and ALU operations on the linear loop chain.
                    if !plan.forward {
                        let (depth, header) = graph.loop_shape(f);
                        if !header[bi] && depth[bi] == depth[s] { cand.push((ii, s)); }
                    } else {
                        cand.push((ii, s));
                    }
                }
            }
            memory_effect |= is_mem_effect(i);
            if matches!(i, Inst::FpEnv(..)) { break; }
        }
        if cand.is_empty() { continue; }
        // A block left with only its branch compare is what jump threading duplicates into a
        // predecessor: an iterator `next` whose element copy left its guard block, once inlined
        // into a loop, became a header that threading copied into the latch (png's byte-add
        // loop lost loops.rs's "store; jump header" shape and its vectorization: 2.2x
        // instructions). Copies save nothing by moving, so they stay when the block would
        // otherwise be emptied down to its terminator's compare.
        if b.insts.len() - cand.len() <= 1 {
            cand.retain(|&(ii, _)| !matches!(b.insts[ii], Inst::Mov(..)));
            if cand.is_empty() { continue; }
        }
        remove.clear();
        remove.resize(b.insts.len(), false);
        if arrivals.is_empty() { arrivals.resize_with(nb, Vec::new); }
        for &(ii, _) in cand.iter() { remove[ii] = true; }
        let mut b = f.blocks.at_mut(bi);
        take_selected(&mut b, remove, |i, p| {
            let (_, target) = cand.pop().unwrap();
            arrivals[target].push((i, p));
        });
        changed = true;
        reindex(&f.ops, bi, f.blocks.at(bi), vals);
    }
    for (bi, incoming) in arrivals.into_iter().enumerate() {
        if !incoming.is_empty() {
            let (insts, pos): (Vec<Inst>, Vec<u64>) = incoming.into_iter().unzip();
            f.blocks.at_mut(bi).splice_with(0..0, &insts, &pos);
            reindex(&f.ops, bi, f.blocks.at(bi), vals);
        }
    }
    changed
}

static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Keep the process-wide bisection setting at its registered restart-fixture path.
mod thread_known {
    pub(super) static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
}

pub fn thread_known(f: &mut Func) -> bool {
    thread_known_in(f, &mut FuncAnalysis::new())
}

fn last_definition(ops: &OpPool, insts: &[Inst], v: VReg) -> Option<usize> {
    insts.iter().rposition(|i| {
        let mut hit = false;
        i.for_defs(ops, |d| hit |= d == v);
        hit
    })
}

/// A branch block `thread_known` may copy into a predecessor: a few pure instructions.
fn thread_target(f: &Func, b: usize) -> bool {
    let b = f.blocks.at(b);
    matches!(b.term, Term::Branch(..)) && b.insts.len() <= THREAD_MAX_INSTS && b.insts.iter().all(is_pure)
}

/// `thread_known` over the facts of `f`'s graph, which it leaves true of `f`.
fn thread_known_in(f: &mut Func, graph: &mut FuncAnalysis) -> bool {
    let n = f.blocks.len();
    let nv = f.vregs.len();
    // a branch on a vreg whose last definition in its own block is a constant (multi-def drop
    // flags, `Iconst(c, 0); ...; Branch(c)`): a jump
    let mut folded = false;
    let mut jump_const = false;
    for bi in 0..f.blocks.len() {
        if let Term::Branch(c, t, e) = f.blocks[bi].term {
            let insts = f.blocks.insts(bi);
            if let Some(Inst::Iconst(_, k)) = last_definition(&f.ops, insts, c).map(|k| &insts[k]) {
                f.blocks[bi].term = Term::Jump(if *k != 0 { t } else { e });
                folded = true;
                jump_const = true;
            }
        } else if !jump_const && matches!(f.blocks[bi].term, Term::Jump(_)) {
            jump_const = f.blocks.insts(bi).iter().any(|i| matches!(i, Inst::Iconst(..)));
        }
    }
    if folded {
        graph.invalidate_cfg();
    }
    // Every predecessor chain evaluated below consists solely of jump
    // blocks and must produce an integer constant before reaching the path.
    if !jump_const { return folded; }
    // The final edge into a candidate must itself be a jump. (Threading rewrites blocks that end in
    // a jump: a candidate stays one.)
    if !f.blocks.headers().iter().any(|b| matches!(b.term, Term::Jump(t) if thread_target(f, t as usize))) {
        return folded;
    }
    // Only the predecessor of a single incoming edge can extend the chain.
    let mut pred = vec![usize::MAX; n];
    let mut forward = true;
    for (bi, b) in f.blocks.headers().iter().enumerate() {
        b.term.for_succs(&f.ops, |t| {
            forward &= t as usize > bi;
            let p = &mut pred[t as usize];
            *p = if *p == usize::MAX { bi } else { n };
        });
    }
    // Epoch-stamped dense known-value table (reused across all predecessors: zero FxHashMap alloc/hashing).
    struct KnTab {
        val: Vec<i64>,
        ver: Vec<u32>,
        ep: u32,
        cnt: usize,
    }
    impl KnTab {
        #[inline]
        fn reset(&mut self) {
            if self.ep == u32::MAX {
                self.ver.fill(0);
                self.ep = 0;
            }
            self.ep += 1;
            self.cnt = 0;
        }
        #[inline]
        fn get(&self, v: VReg) -> Option<i64> {
            (self.ver[v.0 as usize] == self.ep).then(|| self.val[v.0 as usize])
        }
        #[inline]
        fn set(&mut self, v: VReg, x: i64) {
            let i = v.0 as usize;
            if self.ver[i] != self.ep {
                self.ver[i] = self.ep;
                self.cnt += 1;
            }
            self.val[i] = x;
        }
        #[inline]
        fn clear(&mut self, v: VReg) {
            let i = v.0 as usize;
            if self.ver[i] == self.ep {
                self.ver[i] = 0;
                self.cnt -= 1;
            }
        }
    }
    fn eval(ops: &OpPool, i: &Inst, kn: &mut KnTab) {
        let (d, val) = match i {
            Inst::Iconst(d, v) => (*d, Some(*v)),
            Inst::Mov(d, a) => (*d, kn.get(*a)),
            Inst::IBinI(op, it, d, a, k) => (*d, kn.get(*a).and_then(|x| fold_ibin(*op, *it, x, *k))),
            Inst::IBin(op, it, d, a, b) => (*d, match (kn.get(*a), kn.get(*b)) {
                (Some(x), Some(y)) => fold_ibin(*op, *it, x, y),
                _ => None,
            }),
            Inst::ICmpI(c, sg, d, a, k) => (*d, kn.get(*a).map(|x| cmp_i(*c, *sg, x, *k) as i64)),
            Inst::ICmp(c, sg, d, a, b) => (*d, match (kn.get(*a), kn.get(*b)) {
                (Some(x), Some(y)) => Some(cmp_i(*c, *sg, x, y) as i64),
                _ => None,
            }),
            Inst::Conv(c @ Conv::IntToInt(_), d, a) => (*d, kn.get(*a).and_then(|x| match fold_conv(*c, K::I(x)) {
                Some(K::I(v)) => Some(v),
                _ => None,
            })),
            _ => {
                if kn.cnt == 0 {
                    return;
                }
                for_defs(ops, i, |d| kn.clear(d));
                return;
            }
        };
        match val {
            Some(v) => kn.set(d, v),
            None => kn.clear(d),
        }
    }
    // loop headers (blocks with a predecessor they dominate): a path may not pass through
    // one, or P would enter its loop past the header (irreducible flow, which the dominator-
    // based passes -- CSE's join rules, LICM -- assume away)
    let mut preds: Option<PredGraph> = None;
    // (a loop's header is the target of a back edge of any depth-first walk)
    let mut back_target: Option<Vec<bool>> = None;
    // the blocks threaded so far and where they jumped: both are of the graph before that
    let mut threaded: Vec<(usize, u32)> = Vec::new();
    let mut loop_body: FxHashMap<usize, Vec<bool>> = FxHashMap::default();
    // (made for the first path whose start knows a constant)
    let mut kn: Option<KnTab> = None;
    let mut path: Vec<usize> = Vec::with_capacity(4);
    let mut chain: Vec<usize> = Vec::with_capacity(4);
    let mut changed = false;
    for p in 0..n {
        // the path P jumps along: blocks of few pure instructions ending in Jump, then a branch
        path.clear();
        let mut ninst = 0;
        let mut x = match f.blocks[p].term {
            Term::Jump(b) => b as usize,
            _ => continue,
        };
        loop {
            if x == p || path.contains(&x) || path.len() >= 3 {
                break;
            }
            let blk = f.blocks.at(x);
            ninst += blk.insts.len();
            if ninst > THREAD_MAX_INSTS || !matches!(blk.term, Term::Jump(_) | Term::Branch(..)) || !blk.insts.iter().all(is_pure) {
                break;
            }
            path.push(x);
            match blk.term {
                Term::Jump(y) => x = y as usize,
                _ => break,
            }
        }
        let b = match path.last() {
            Some(&b) if matches!(f.blocks[b].term, Term::Branch(..)) => b,
            _ => continue,
        };
        // known values at P's end: walk up P's single-predecessor chain (bounded). The function's own
        // entry is one more way into block 0.
        chain.clear();
        chain.push(p);
        let mut q = p;
        while q != 0 && chain.len() < 4 && pred[q] < n && !chain.contains(&pred[q]) && matches!(f.blocks[pred[q]].term, Term::Jump(_)) {
            q = pred[q];
            chain.push(q);
        }
        let mut insts = chain.iter().rev().flat_map(|&c| f.blocks.insts(c));
        let Some(&Inst::Iconst(d, k)) = insts.find(|i| matches!(i, Inst::Iconst(..))) else { continue };
        let kn = kn.get_or_insert_with(|| KnTab { val: vec![0; nv], ver: vec![0; nv], ep: 0, cnt: 0 });
        kn.reset();
        kn.set(d, k);
        for i in insts {
            if kn.cnt != 0 || matches!(i, Inst::Iconst(..)) { eval(&f.ops, i, kn); }
        }
        if kn.cnt == 0 {
            continue;
        }
        for &pb in &path {
            for i in f.blocks.insts(pb) {
                eval(&f.ops, i, kn);
            }
        }
        let (c, t, e) = match f.blocks[b].term {
            Term::Branch(c, t, e) => (c, t, e),
            _ => continue,
        };
        let cv = match kn.get(c) {
            Some(x) => x,
            None => continue,
        };
        let target = if cv != 0 { t } else { e };
        if path.contains(&(target as usize)) {
            continue;
        }
        // A shortcut through forward edges is itself forward, so this
        // graph stays acyclic throughout threading.
        if !forward && path.iter().any(|&x| back_target.get_or_insert_with(|| back_edge_targets(f))[x]) {
            if preds.is_none() {
                let mut swap_edges = |f: &mut Func| for (p, t) in &mut threaded {
                    if let Term::Jump(now) = &mut f.blocks[*p].term { std::mem::swap(now, t); }
                };
                swap_edges(f);
                graph.dom(f);
                // (a path may start in an unreachable block: its edges count here)
                preds = Some(PredGraph::new(f, &vec![true; n]));
                swap_edges(f);
            }
            let pr = preds.as_ref().unwrap();
            // the tree of the graph before any threading, as `preds` is
            let dom = graph.built_dom().unwrap();
            let latches = |x: usize| pr[x].iter().copied().filter(move |&b| dom.reaches_and_dominates(x as u32, b));
            // a path through a loop header is fine when it leaves that loop (the target is outside the
            // header's natural loop: a latch whose flag says "done" exits straight away, as rotation
            // leaves it); anything else would enter the loop past its header
            let mut through_header = false;
            for &x in &path {
                if latches(x).next().is_none() {
                    continue;
                }
                if crate::stats::opt_env_off("-threadhdr") {
                    through_header = true;
                    break;
                }
                // the header's natural loop, once per header
                let inl = loop_body.entry(x).or_insert_with(|| {
                    let mut inl = vec![false; n];
                    inl[x] = true;
                    let mut work: Vec<u32> = latches(x).collect();
                    while let Some(y) = work.pop() {
                        if inl[y as usize] {
                            continue;
                        }
                        inl[y as usize] = true;
                        work.extend(pr[y as usize].iter().copied());
                    }
                    inl
                });
                if inl[target as usize] {
                    through_header = true;
                    break;
                }
            }
            if through_header {
                continue;
            }
        }
        {
            // RELAX_THREAD_MAX=n: only the first n threads of the process (bisection)
            let m = *thread_known::MAX.get_or_init(|| std::env::var("RELAX_THREAD_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(u64::MAX));
            if m != u64::MAX {
                let k = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if k >= m {
                    continue;
                }
                if k + 1 == m {
                    eprintln!("thread #{} in {}: b{} -> path {:?} -> b{}\n{}", k, f.name(), p, path, target, f.dump());
                }
            }
        }
        let tp = f.blocks.term_pos(b);
        // all of the path's instructions (any of them may be read later, also by the same
        // block through a loop); live_dce drops the ones this path does not need
        for &pb in &path {
            f.blocks.append_copy(p, pb);
        }
        if !forward && preds.is_none() { threaded.push((p, path[0] as u32)); }
        f.blocks[p].term = Term::Jump(target);
        f.blocks.set_term_pos(p, tp);
        changed = true;
    }
    if changed { graph.invalidate_cfg(); }
    changed || folded
}

/// RELAX_OPT=-selfstate: no state self-loop specialization (bisection).
pub fn self_state_on(options: &relax_session::Options) -> bool {
    !opt_off(options, "-selfstate")
}

/// Most instructions the guarded header chain of `specialize_state_self_loops` may hold.
const SELF_STATE_INSTS: usize = 18;
/// Most blocks that chain may have (`B_0..B_m`, m <= 2).
const SELF_STATE_CHAIN: usize = 3;
/// Most `(header, state)` clones per header and per function.
const SELF_STATE_PER_HEADER: usize = 12;
const SELF_STATE_PER_FUNC: usize = 24;

/// Every retreating edge of a depth-first walk from the entry goes to a block that dominates
/// its source: each cycle has one entry (a natural loop).
pub fn is_reducible(f: &Func) -> bool {
    let n = f.blocks.len();
    if n == 0 {
        return true;
    }
    let dom = analysis::DomTree::build(f);
    // 0 new, 1 on the walk's stack, 2 done
    let mut state = vec![0u8; n];
    state[0] = 1;
    let succs = |b: usize| f.blocks[b].term.succs(&f.ops);
    let mut stack = vec![(0usize, succs(0))];
    while let Some((b, it)) = stack.last_mut() {
        let b = *b;
        let Some(t) = it.next() else {
            state[b] = 2;
            stack.pop();
            continue;
        };
        let t = t as usize;
        match state[t] {
            0 => {
                state[t] = 1;
                stack.push((t, succs(t)));
            }
            1 if !dom.dominates(t as u32, b as u32) => return false,
            _ => {}
        }
    }
    true
}

/// The compare of a vreg against a constant that `b`'s branch reads, the vreg unchanged from
/// there to the branch (constants hoisted into a header may follow the compare):
/// (the vreg, condition, signed, constant, flag).
fn state_test(ops: &OpPool, b: BlockRef<'_>) -> Option<(VReg, Cond, bool, i64, VReg)> {
    let Term::Branch(c, _, _) = b.term else { return None };
    let defines = |i: &Inst, v: VReg| {
        let mut d = false;
        for_defs(ops, i, |x| d |= x == v);
        d
    };
    let at = b.insts.iter().rposition(|i| defines(i, c))?;
    let (x, cond, signed, k) = match b.insts[at] {
        Inst::ICmpI(cond, signed, _, x, k) => (x, cond, signed, k),
        // a constant too wide for an immediate: this block's own `Iconst` before the compare
        Inst::ICmp(cond, signed, _, x, y) if x != y => match b.insts[..at].iter().rev().find(|i| defines(i, y)) {
            Some(&Inst::Iconst(_, k)) => (x, cond, signed, k),
            _ => return None,
        },
        _ => return None,
    };
    (x != c && !b.insts[at + 1..].iter().any(|i| defines(i, x))).then_some((x, cond, signed, k, c))
}

/// The constants `b`'s `Iconst`s and moves leave in vregs, on top of `known`.
fn state_consts(ops: &OpPool, b: BlockRef<'_>, known: &mut FxHashMap<u32, i64>) {
    for i in b.insts {
        match *i {
            Inst::Iconst(d, k) => {
                known.insert(d.0, k);
            }
            Inst::Mov(d, a) => match known.get(&a.0).copied() {
                Some(k) => {
                    known.insert(d.0, k);
                }
                None => {
                    known.remove(&d.0);
                }
            },
            _ => for_defs(ops, i, |d| {
                known.remove(&d.0);
            }),
        }
    }
}

/// The copy `x = y` of a state's latch copy that stores what `x` holds already: (index in the
/// chain, instruction). Holds when every way into the arm `target` proves `x == state` (a test
/// `x == state` taken, or `x != state` not taken) and nothing from the arm to the redirected
/// `preds` writes `x`: the loop through the copy then keeps it, and the chain's only write is
/// that copy of the same value.
fn state_copy_redundant(f: &Func, into: &PredGraph, state: i64, x: VReg, path: &StatePath, preds: &[usize]) -> Option<(usize, usize)> {
    let writes = |b: usize| f.blocks.insts(b).iter().any(|i| {
        let mut d = false;
        for_defs(&f.ops, i, |v| d |= v == x);
        d
    });
    // the chain writes `x` once, by a move (of the state: the dispatch saw `x == state`)
    let mut copy = None;
    for (n, &b) in path.chain.iter().enumerate() {
        for (k, i) in f.blocks.insts(b).iter().enumerate() {
            let mut d = false;
            for_defs(&f.ops, i, |v| d |= v == x);
            if d && (copy.is_some() || !matches!(i, Inst::Mov(..))) {
                return None;
            }
            if d {
                copy = Some((n, k));
            }
        }
    }
    let arm = path.target;
    let proven = into[arm].iter().all(|&q| {
        let q = f.blocks.at(q as usize);
        let Some((y, cond, _, k, _)) = state_test(&f.ops, q) else { return false };
        let Term::Branch(_, t, e) = q.term else { return false };
        y == x && k == state && t != e && match cond {
            Cond::Eq => t as usize == arm,
            Cond::Ne => e as usize == arm,
            _ => false,
        }
    });
    if !proven || writes(arm) {
        return None;
    }
    // back from the predecessors to the arm, which dominates them
    let mut seen = vec![false; f.blocks.len()];
    seen[arm] = true;
    let mut work: Vec<usize> = preds.to_vec();
    while let Some(b) = work.pop() {
        if std::mem::replace(&mut seen[b], true) {
            continue;
        }
        if writes(b) {
            return None;
        }
        work.extend(into[b].iter().map(|&q| q as usize));
    }
    copy
}

/// One guarded header chain a state takes: `chain` is `B_0..B_m`, and the dispatch starting at
/// B_m's branch ends at `target` for that state.
struct StatePath {
    chain: Vec<usize>,
    target: usize,
}

/// State machines in loops (a tokenizer: `st = K` in an arm, then the loop's shared latch and
/// header, then the compare chain dispatching on `st` back to the same arm). For a block `P` that
/// ends `y = K; jump H`, a short guarded chain `H = B_0 -> .. -> B_m` of at most
/// `SELF_STATE_INSTS` instructions ends at the dispatch on a value that is `K` there; when its
/// arm `T_K` strictly dominates `P` (the state loops on itself), `P` goes to a copy of the chain
/// whose last branch is `jump T_K`. Every other edge keeps the original chain.
///
/// Only edges from blocks `T_K` dominates are redirected, so the copy is dominated by `T_K` and
/// its jump there is the back edge of a new inner natural loop: the flow stays reducible (each
/// redirect is checked, and undone if it would not). The copy keeps every instruction and every
/// exit branch, so values live out of an exit are as before; the copy's write of the state the
/// loop keeps already goes (`state_copy_redundant`), and later `live_dce` drops what the
/// copy's path does not read. Runs last in O3 (loops are final by then; `lower_switches` turns
/// the dispatch left behind into its jump table). Returns whether anything changed.
pub fn specialize_state_self_loops(f: &mut Func) -> bool {
    let n = f.blocks.len();
    // a loop's state needs an edge back
    if n < 4 || forward_only(f) {
        return false;
    }
    let mut nuse = vec![0u32; f.vregs.len()];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    // a block of the dispatch that holds only its test: skipping it loses nothing read elsewhere
    let lone = |b: BlockRef, x: VReg| -> Option<(Cond, bool, i64)> {
        let (y, cond, signed, k, c) = state_test(&f.ops, b)?;
        let only = match b.insts {
            [_] => true,
            [Inst::Iconst(kv, _), Inst::ICmp(..)] => nuse[kv.0 as usize] == 1,
            _ => false,
        };
        (y == x && only && nuse[c.0 as usize] == 1).then_some((cond, signed, k))
    };
    // the chain from `b` (reached with `known`) to a dispatch; `found` collects every one
    fn walk(
        f: &Func,
        lone: &dyn Fn(BlockRef<'_>, VReg) -> Option<(Cond, bool, i64)>,
        b: usize,
        mut known: FxHashMap<u32, i64>,
        insts: usize,
        chain: &mut Vec<usize>,
        found: &mut Vec<StatePath>,
    ) {
        let blk = f.blocks.at(b);
        let insts = insts + blk.insts.len();
        let barred = |i: &Inst| {
            matches!(i, any_call!() | Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) | Inst::Coverage { .. })
        };
        if chain.contains(&b) || insts > SELF_STATE_INSTS || blk.insts.iter().any(barred) {
            return;
        }
        if !matches!(blk.term, Term::Jump(_) | Term::Branch(..)) {
            return;
        }
        chain.push(b);
        state_consts(&f.ops, blk, &mut known);
        let dispatch = state_test(&f.ops, blk).and_then(|(x, cond, signed, k, _)| {
            let value = known.get(&x.0).copied()?;
            let Term::Branch(_, t, e) = blk.term else { return None };
            // a chain of tests on x, not a lone flag
            if lone(f.blocks.at(t as usize), x).is_none() && lone(f.blocks.at(e as usize), x).is_none() {
                return None;
            }
            let mut at = if cmp_i(cond, signed, value, k) { t } else { e } as usize;
            for _ in 0..f.blocks.len() {
                let Some((cond, signed, k)) = lone(f.blocks.at(at), x) else { return Some(at) };
                let Term::Branch(_, t, e) = f.blocks[at].term else { return None };
                at = if cmp_i(cond, signed, value, k) { t } else { e } as usize;
            }
            None
        });
        if let Some(target) = dispatch {
            // the other edges of the chain's blocks leave it
            let exits_leave = chain.iter().enumerate().all(|(i, &c)| {
                let next = chain.get(i + 1);
                c == b || f.blocks[c].term.succs(&f.ops).all(|s| Some(&(s as usize)) == next || !chain.contains(&(s as usize)))
            });
            if exits_leave && !chain.contains(&target) {
                found.push(StatePath { chain: chain.clone(), target });
            }
        } else if chain.len() < SELF_STATE_CHAIN {
            for s in blk.term.succs(&f.ops) {
                walk(f, lone, s as usize, known.clone(), insts, chain, found);
            }
        }
        chain.pop();
    }

    let reach = reachable(f);
    let cold = crate::dom::cold_blocks(f, &reach);
    let dom = analysis::DomTree::build(f);
    // per (header, state): the chain, its arm and the predecessors to redirect
    let mut groups: Vec<(usize, i64, StatePath, Vec<usize>)> = Vec::new();
    let mut group_of: FxHashMap<(usize, i64, usize), usize> = FxHashMap::default();
    for p in 0..n {
        let Term::Jump(h) = f.blocks[p].term else { continue };
        let h = h as usize;
        if h == p || !reach[p] || cold[p] || f.blocks.count(p) == 0.0 {
            continue;
        }
        let mut known = FxHashMap::default();
        state_consts(&f.ops, f.blocks.at(p), &mut known);
        if known.is_empty() {
            continue;
        }
        let mut found = Vec::new();
        walk(f, &lone, h, known.clone(), 0, &mut Vec::new(), &mut found);
        // two ways to a dispatch: not one guarded chain
        if found.len() != 1 {
            continue;
        }
        let path = found.pop().unwrap();
        let t = path.target;
        if t == p || !dom.reaches_and_dominates(t as u32, p as u32) || path.chain.contains(&p) || path.chain.iter().any(|&b| cold[b]) {
            continue;
        }
        // the state: the dispatched value at the end of the chain
        for &b in &path.chain {
            state_consts(&f.ops, f.blocks.at(b), &mut known);
        }
        let Some((x, ..)) = state_test(&f.ops, f.blocks.at(*path.chain.last().unwrap())) else { continue };
        let Some(&state) = known.get(&x.0) else { continue };
        match group_of.get(&(h, state, t)) {
            Some(&g) if groups[g].2.chain == path.chain => groups[g].3.push(p),
            Some(_) => {}
            None => {
                group_of.insert((h, state, t), groups.len());
                groups.push((h, state, path, vec![p]));
            }
        }
    }
    if groups.is_empty() || !is_reducible(f) {
        return false;
    }
    // per group, on the flow as it is now: the latch copy's write of the state it keeps
    let into = crate::regalloc::preds_of(f, &reach);
    let kept: Vec<Option<(usize, usize)>> = groups.iter().map(|(_, state, path, preds)| {
        let (x, ..) = state_test(&f.ops, f.blocks.at(*path.chain.last()?))?;
        state_copy_redundant(f, &into, *state, x, path, preds)
    }).collect();
    // the hottest states first where the caps bite (unknown counts keep block order)
    let heat = |g: &(usize, i64, StatePath, Vec<usize>)| g.3.iter().map(|&p| f.blocks.count(p).max(0.0)).sum::<f32>();
    let mut heats: Vec<(usize, f32)> = groups.iter().enumerate().map(|(i, g)| (i, heat(g))).collect();
    heats.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut per_header: FxHashMap<usize, usize> = FxHashMap::default();
    // blocks whose terminator a redirect changed
    let mut moved = vec![false; n];
    let mut made = 0;
    for (g, _) in heats {
        let (h, _, path, preds) = &groups[g];
        let used = per_header.entry(*h).or_insert(0);
        if made == SELF_STATE_PER_FUNC {
            break;
        }
        if *used == SELF_STATE_PER_HEADER || path.chain.iter().any(|&b| moved[b]) {
            continue;
        }
        let base = f.blocks.len() as u32;
        for (i, &b) in path.chain.iter().enumerate() {
            let mut copy = f.blocks.at(b).to_buf();
            match path.chain.get(i + 1) {
                Some(&next) => copy.term.map_succs(&mut f.ops, |s| if s as usize == next { base + i as u32 + 1 } else { s }),
                None => copy.term = Term::Jump(path.target as u32),
            }
            f.blocks.push(copy);
        }
        if let Some((i, k)) = kept[g] {
            let mut copy = f.blocks.at_mut(base as usize + i);
            copy.remove(k);
        }
        for &p in preds {
            f.blocks[p].term = Term::Jump(base);
        }
        if !is_reducible(f) {
            f.blocks.truncate(base as usize);
            for &p in preds {
                f.blocks[p].term = Term::Jump(*h as u32);
            }
            continue;
        }
        // the copies run as often as the redirected predecessors, and the originals less
        let counted = preds.iter().all(|&p| f.blocks.count(p) >= 0.0);
        let taken: f32 = preds.iter().map(|&p| f.blocks.count(p).max(0.0)).sum();
        for (i, &b) in path.chain.iter().enumerate() {
            let was = f.blocks.count(b);
            let copy = if !counted { -1.0 } else if was >= 0.0 { taken.min(was) } else { taken };
            f.blocks.set_count(base as usize + i, copy);
            if was >= 0.0 {
                f.blocks.set_count(b, if counted { (was - copy).max(0.0) } else { was });
            }
        }
        for &p in preds {
            moved[p] = true;
        }
        *used += 1;
        made += 1;
    }
    if made == 0 {
        return false;
    }
    // each copy next to the block that enters it
    relayout(f);
    true
}

pub fn rename(ops: &mut OpPool, i: &Inst, a: &dyn Fn(VReg) -> VReg) -> Inst {
    // operands only: definitions keep their vreg
    match i {
        any_call!() => {
            let mut out = *i;
            rename_uses(ops, &mut out, a);
            out
        }
        Inst::Mov(d, s) => Inst::Mov(*d, a(*s)),
        Inst::IBin(o, t, d, x, y) => Inst::IBin(*o, *t, *d, a(*x), a(*y)),
        Inst::IBinI(o, t, d, x, k) => Inst::IBinI(*o, *t, *d, a(*x), *k),
        Inst::INeg(t, d, x) => Inst::INeg(*t, *d, a(*x)),
        Inst::INot(t, d, x) => Inst::INot(*t, *d, a(*x)),
        Inst::IBit(o, d, x) => Inst::IBit(*o, *d, a(*x)),
        Inst::ICmp(c, s, d, x, y) => Inst::ICmp(*c, *s, *d, a(*x), a(*y)),
        Inst::ICmpI(c, s, d, x, k) => Inst::ICmpI(*c, *s, *d, a(*x), *k),
        Inst::FBin(o, w, d, x, y) => Inst::FBin(*o, *w, *d, a(*x), a(*y)),
        Inst::FUnary(o, w, d, x) => Inst::FUnary(*o, *w, *d, a(*x)),
        Inst::FCmp(c, w, d, x, y) => Inst::FCmp(*c, *w, *d, a(*x), a(*y)),
        Inst::Conv(c, d, x) => Inst::Conv(*c, *d, a(*x)),
        Inst::Load(m, d, b, o) => Inst::Load(*m, *d, a(*b), *o),
        Inst::Store(m, b, o, s) => Inst::Store(*m, a(*b), *o, a(*s)),
        Inst::Copy(x, y, n) => Inst::Copy(a(*x), a(*y), *n),
        Inst::AtomicLoad(k, o, d, x) => Inst::AtomicLoad(*k, *o, *d, a(*x)),
        Inst::AtomicStore(k, o, x, v) => Inst::AtomicStore(*k, *o, a(*x), a(*v)),
        Inst::AtomicRmw(op, k, o, d, x, v) => Inst::AtomicRmw(*op, *k, *o, *d, a(*x), a(*v)),
        Inst::AtomicCas(k, o1, o2, d, x, e, n) => Inst::AtomicCas(*k, *o1, *o2, *d, a(*x), a(*e), a(*n)),
        Inst::Sel(d, c, x, y) => Inst::Sel(*d, a(*c), a(*x), a(*y)),
        Inst::VSel(d, k, x, y) => Inst::VSel(*d, a(*k), a(*x), a(*y)),
        Inst::VFma(np, na, keep, w, d, x, y, z) => Inst::VFma(*np, *na, *keep, *w, *d, a(*x), a(*y), a(*z)),
        Inst::VSplat(d, x) => Inst::VSplat(*d, a(*x)),
        Inst::VExtract(d, x, l) => Inst::VExtract(*d, a(*x), *l),
        Inst::VInsert(d, v, l, x) => Inst::VInsert(*d, a(*v), *l, a(*x)),
        Inst::VLoad(d, b, o) => Inst::VLoad(*d, a(*b), *o),
        Inst::VStore(b, o, v) => Inst::VStore(a(*b), *o, a(*v)),
        Inst::VMaskLoad(d, b, o, w, m) => Inst::VMaskLoad(*d, a(*b), *o, *w, a(*m)),
        Inst::VMaskStore(b, o, v, w, m) => Inst::VMaskStore(a(*b), *o, a(*v), *w, a(*m)),
        Inst::VAny(d, x) => Inst::VAny(*d, a(*x)),
        Inst::VGather(d, b, i) => Inst::VGather(*d, a(*b), a(*i)),
        Inst::VTbl(d, b, i, n) => Inst::VTbl(*d, a(*b), a(*i), *n),
        Inst::VShuffle(d, x, y, k) => Inst::VShuffle(*d, a(*x), a(*y), *k),
        Inst::VX(op, d, x, y) => Inst::VX(*op, *d, a(*x), a(*y)),
        Inst::VX3(op, d, x, y, z) => Inst::VX3(*op, *d, a(*x), a(*y), a(*z)),
        Inst::FMulAdd(np, na, w, d, x, y, z) => Inst::FMulAdd(*np, *na, *w, *d, a(*x), a(*y), a(*z)),
        Inst::FpEnv(true, x) => Inst::FpEnv(true, a(*x)),
        Inst::Cpuid(vs) => {
            let &[d0, d1, d2, d3, x, y] = ops.vregs(*vs) else { unreachable!() };
            let (nx, ny) = (a(x), a(y));
            if (nx, ny) == (x, y) { *i } else { ops.cpuid([d0, d1, d2, d3], nx, ny) }
        }
        Inst::Xgetbv(d, x) => Inst::Xgetbv(*d, a(*x)),
        other => other.clone(),
    }
}

/// Renames the reads of `i` in place. Returns whether one changed.
fn rename_uses(ops: &mut OpPool, i: &mut Inst, lookup: &dyn Fn(VReg) -> VReg) -> bool {
    let (target, args) = match i {
        Inst::CallFn(_, n, _, vs) => (None, &mut vs[..call_counts(*n).0]),
        Inst::CallInd(_, n, t, vs) => (Some(t), &mut vs[..call_counts(*n).0]),
        Inst::CallExt(id) => {
            let c = ops.ext_call(*id);
            if c.args.iter().chain(c.target().as_ref()).all(|v| lookup(*v) == *v) { return false; }
            ops.edit_call(i, |c, args, _| {
                if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c { *v = lookup(*v); }
                args.iter_mut().for_each(|v| *v = lookup(*v));
            });
            return true;
        }
        _ => {
            let new = rename(ops, i, lookup);
            if *i == new { return false; }
            *i = new;
            return true;
        }
    };
    let mut changed = false;
    for v in target.into_iter().chain(args) {
        let to = lookup(*v);
        changed |= to != *v;
        *v = to;
    }
    changed
}

/// Removes pure instructions whose results are unused (and `Mov(x, x)`), with a
/// worklist: removing an instruction decrements its operands' use counts.
#[inline(never)]
pub fn dce(f: &mut Func) -> bool {
    dce_with_reach(f, None, Sink::Off, &mut FuncAnalysis::new())
}

/// Whether `dce_with_reach` also moves results into their one successor (`sink_to_successor`),
/// and where the definition counts of the whole body, parameters included, come from.
#[derive(Clone, Copy)]
enum Sink<'a> {
    Off,
    Counted(&'a [u32]),
    /// Counted during the walk over the uses.
    Count,
}

fn dce_with_reach(f: &mut Func, known: Option<&[bool]>, sink: Sink, graph: &mut FuncAnalysis) -> bool {
    let nv = f.vregs.len();
    let mut guard = Scratch::take(DCE_SCRATCH, !crate::stats::opt_env_off("-dcescratch"));
    let s = guard.get(nv.max(f.blocks.len()));
    let reach = if let Some(reach) = known {
        reach
    } else {
        scratch_ready(&mut s.reach, f.blocks.len());
        scratch_ready(&mut s.stack, f.blocks.len());
        reachable_into(f, &mut s.reach, &mut s.stack);
        &s.reach
    };
    let vals = reset_vec(&mut s.vals, nv, ValueUse::UNSEEN);
    let plan = &mut s.sink;
    let sinking = !matches!(sink, Sink::Off) && plan.prepare(f);
    let counting = sinking && matches!(sink, Sink::Count);
    let ndef = reset_vec(&mut s.ndef, if counting { nv } else { 0 }, 0u32);
    if counting {
        for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    }
    let mut total = 0usize;
    let mut self_move = false;
    let mut multi = false;
    // a call that may go once its results are unused: its callee is pure, never unwinds and
    // returns (`Func::call_summaries`). Never an Invoke's call.
    let dead_call = |f: &Func, bi: usize, k: usize| -> bool {
        let s = site_summary(f, bi, k);
        s.is_pure() && s.is_nounwind() && s.is_willreturn() && !invoke_call(f, bi, k)
    };
    // (a removable call without results: no unused definition announces it below)
    let mut dead_pure_call = false;
    let facts = site_facts(f);
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            // Sinking considers uses in every block, even a branch arm
            // that just became unreachable during folding.
            if sinking {
                for i in b.insts {
                    i.for_uses(&f.ops, |u| vals[u.0 as usize].read_in(bi as u32));
                    if counting { i.for_defs(&f.ops, |d| ndef[d.0 as usize] += 1); }
                }
                b.term.for_uses(&f.ops, |u| vals[u.0 as usize].read_in(bi as u32));
            }
            continue;
        }
        total += b.insts.len();
        for (k, i) in b.insts.iter().enumerate() {
            self_move |= matches!(i, Inst::Mov(d, s) if d == s);
            if facts && i.is_call() {
                dead_pure_call |= matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(_) | Callee::Asm(_), rets, .. }) if rets.is_empty()) && dead_call(f, bi, k);
            }
            i.for_uses(&f.ops, |u| vals[u.0 as usize].count_in(bi as u32));
            i.for_defs(&f.ops, |d| {
                let v = &mut vals[d.0 as usize];
                (v.def_block, v.def_at) = if v.def_block == ValueUse::NONE { (bi as u32, k as u32) } else { multi = true; (ValueUse::MANY, 0) };
                if counting { ndef[d.0 as usize] += 1; }
            });
        }
        b.term.for_uses(&f.ops, |u| vals[u.0 as usize].count_in(bi as u32));
    }
    // Counts and call positions survive a move, but the cascade needs fresh indices.
    let ndef = if let Sink::Counted(ndef) = sink { ndef } else { &ndef[..] };
    let moved = sinking && sink_with_counts(f, ndef, vals, plan, Some(reach), graph);
    // (a dead instruction is a self-move or one whose results are all unused: without either,
    // as in most calls after the first, there is none)
    if total == 0 || !self_move && !dead_pure_call && vals.iter().all(|v| v.def_block == ValueUse::NONE || v.uses != 0) {
        return moved;
    }
    // an instruction is dead when it is a self-move or pure with every result unused; its
    // removal can make its operands' definitions dead (the set is the same fixpoint the
    // per-instruction worklist reached)
    // One contiguous bitmap, with a slice only for blocks that lose instructions.
    let start = reset_vec(&mut s.start, f.blocks.len(), usize::MAX);
    let removed = &mut s.removed;
    let work = &mut s.work;
    scratch_ready(removed, 1);
    scratch_ready(work, 1);
    let is_dead = |bi: usize, k: usize, i: &Inst, vals: &[ValueUse]| -> bool {
        match i {
            Inst::Mov(d, s) if d == s => true,
            any_call!() => facts && matches!(f.ops.as_call(i),
                Some(CallRef { callee: Callee::Fn(_) | Callee::Asm(_), rets, .. }) if rets.iter().all(|d| vals[d.0 as usize].uses == 0))
                && dead_call(f, bi, k),
            i if is_pure(i) => {
                let mut nd = 0;
                let mut used = false;
                for_defs(&f.ops, i, |d| {
                    nd += 1;
                    used |= vals[d.0 as usize].uses != 0;
                });
                nd > 0 && !used
            }
            _ => false,
        }
    };
    let mut drain = |work: &mut Vec<(u32, u32)>, vals: &mut [ValueUse]| {
        while let Some((wb, wk)) = work.pop() {
            let (wb, wk) = (wb as usize, wk as usize);
            if start[wb] != usize::MAX && removed[start[wb] + wk] {
                continue;
            }
            let i = &f.blocks.insts(wb)[wk];
            if !is_dead(wb, wk, i, vals) {
                continue;
            }
            if start[wb] == usize::MAX {
                start[wb] = removed.len();
                removed.resize(removed.len() + f.blocks.insts(wb).len(), false);
            }
            removed[start[wb] + wk] = true;
            for_uses(&f.ops, i, |u| {
                let v = &mut vals[u.0 as usize];
                v.uses -= 1;
                if v.uses == 0 { work.extend(v.def()); }
            });
        }
    };
    if !multi && !self_move && !dead_pure_call {
        // Every newly dead result has a unique definition on the worklist.
        // Seed it directly from the counts, bypassing a second body scan.
        for v in vals.iter().filter(|v| v.uses == 0) { work.extend(v.def()); }
        drain(work, vals);
    } else {
        // Last instruction first, draining each cascade before advancing.
        // A multi-def operand is not revisited, so the order matters.
        for bi in (0..f.blocks.len()).rev() {
            if !reach[bi] { continue; }
            for k in (0..f.blocks.insts(bi).len()).rev() {
                if is_dead(bi, k, &f.blocks.insts(bi)[k], vals) {
                    work.push((bi as u32, k as u32));
                    drain(work, vals);
                }
            }
        }
    }
    let any = !removed.is_empty();
    if any && !f.aux().dbg.is_empty() {
        // removed copies / constants of single-definition values the debug table names: the
        // table keeps their value (side metadata)
        let named = f.dbg_vregs();
        let single = |v: VReg| match vals[v.0 as usize].def_block {
            ValueUse::NONE => f.is_param(v),
            b => b < ValueUse::MANY && !f.is_param(v),
        };
        let (mut copies, mut consts) = (Vec::new(), Vec::new());
        for (bi, &at) in start.iter().enumerate() {
            if at == usize::MAX { continue; }
            for (k, r) in removed[at..at + f.blocks.insts(bi).len()].iter().enumerate() {
                if !*r {
                    continue;
                }
                match &f.blocks.insts(bi)[k] {
                    Inst::Mov(d, s) if d != s && named.binary_search(&d.0).is_ok() && single(*d) && single(*s) => copies.push((*d, *s)),
                    Inst::Iconst(d, v) if named.binary_search(&d.0).is_ok() && single(*d) => consts.push((*d, *v)),
                    Inst::Fconst(d, bits, _) if named.binary_search(&d.0).is_ok() && single(*d) => consts.push((*d, *bits as i64)),
                    _ => {}
                }
            }
        }
        f.dbg_salvage(&copies, &consts);
    }
    if any {
        for bi in 0..f.blocks.len() {
            let mut b = f.blocks.at_mut(bi);
            if start[bi] == usize::MAX { continue; }
            let rs = &removed[start[bi]..];
            b.retain(|k, _| !rs[k]);
        }
    }
    any || moved
}

/// Redirects jumps through empty `Jump` blocks.
#[inline(never)]
pub fn thread_jumps(f: &mut Func) -> bool {
    // (a target changes only past an empty jump block, a branch only when its targets are equal)
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Jump(_)) && b.insts.is_empty() || matches!(b.term, Term::Branch(_, t, e) if t == e)) {
        return false;
    }
    let n = f.blocks.len();
    if n <= 1 {
        return false;
    }
    let mut target: Vec<u32> = (0..n as u32).collect();
    for b in 0..n {
        let mut t = b as u32;
        let mut guard = 0;
        while guard < 16 {
            let blk = f.blocks.at(t as usize);
            match blk.term {
                Term::Jump(x) if blk.insts.is_empty() && x != t => t = x,
                _ => break,
            }
            guard += 1;
        }
        target[b] = t;
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        match b.term {
            Term::Jump(x) if target[x as usize] != x => {
                b.term = Term::Jump(target[x as usize]);
                changed = true;
            }
            Term::Branch(c, x, y) => {
                let (t, e) = (target[x as usize], target[y as usize]);
                if t == e {
                    b.term = Term::Jump(t);
                    changed = true;
                } else if (t, e) != (x, y) {
                    b.term = Term::Branch(c, t, e);
                    changed = true;
                }
            }
            _ => {}
        }
    }
    changed
}

/// Reorders reachable blocks so a block's jump/false-branch target follows it, drops
/// unreachable blocks and puts panic paths (blocks ending in `Unreachable`) last.
pub fn relayout(f: &mut Func) {
    relayout_order(f);
}

/// Numbers the blocks in reverse postorder from the entry (unreachable ones after, in index
/// order). Inlining appends each body's blocks in the order sites were taken, so the same code
/// reached by a different inline order had different block numbers, and the passes and the
/// allocator that visit blocks by index (relayout's next seed, ties) made different code from it
/// (html_parse process_entity: identical RIR up to numbering, 2% more instructions).
pub fn renumber_rpo(f: &mut Func) {
    let order = crate::frame::block_rpo(f);
    crate::dom::reorder_blocks(f, &order);
}

/// Drop dead blocks while numbering in reverse postorder. Run only
/// after discarding all analyses and indices into the old CFG.
pub fn compact_reachable(f: &mut Func) {
    let order = crate::frame::reachable_rpo(f).0;
    crate::dom::reorder_blocks(f, &order);
}

/// Appends a block's single-predecessor jump target to it (straight-line code after
/// inlining and branch folding), so compares end up next to their branches.
#[inline(never)]
/// libdivide's unsigned 64-bit magic for d > 1 not a power of two: (magic, shift, add)
/// A remainder of operands a block also divides (`x / n` and `x % n`: an index split into row
/// and column) is `a - (a / b) * b` from that quotient: one division instead of two (LLVM's
/// DivRemPairs; x64 `div` and arm64 `udiv` are tens of cycles, the multiply and subtract a few).
/// The division moves up to the remainder when it comes later and nothing between needs it moved.
pub fn div_rem_pairs(f: &mut Func) -> bool {
    let mut changed = false;
    let (mut us, mut ds) = (Vec::new(), Vec::new());
    for bi in 0..f.blocks.len() {
        if !f.blocks.insts(bi).iter().any(|i| matches!(i, Inst::IBin(IOp::Rem, ..))) {
            continue;
        }
        let mut k = 0;
        while k < f.blocks.insts(bi).len() {
            let Inst::IBin(IOp::Rem, it, r, a, b) = f.blocks.insts(bi)[k] else {
                k += 1;
                continue;
            };
            let insts = f.blocks.insts(bi);
            // touches(i, v): i defines v; reads(i, v): i reads v
            let mut defines = |i: &Inst, v: VReg| {
                crate::regalloc::uses_defs(&f.ops, i, &mut us, &mut ds);
                ds.contains(&v)
            };
            // an earlier division of the same operands, its quotient still there
            let mut q = None;
            for j in (0..k).rev() {
                if let Inst::IBin(IOp::Div, it2, q2, a2, b2) = insts[j] {
                    if it2 == it && a2 == a && b2 == b && q2 != a && q2 != b {
                        q = Some((j, q2));
                        break;
                    }
                }
                if defines(&insts[j], a) || defines(&insts[j], b) {
                    break;
                }
            }
            let mut hoist = None;
            if let Some((j, q2)) = q {
                if insts[j + 1..k].iter().any(|i| {
                    crate::regalloc::uses_defs(&f.ops, i, &mut us, &mut ds);
                    ds.contains(&q2)
                }) {
                    q = None;
                }
            } else if r != a && r != b {
                // a later one: it moves up to just before the remainder when its quotient is
                // neither read nor written in between (nor is a or b written)
                for m in k + 1..insts.len() {
                    if let Inst::IBin(IOp::Div, it2, q2, a2, b2) = insts[m] {
                        if it2 == it && a2 == a && b2 == b && q2 != a && q2 != b && q2 != r {
                            let clear = insts[k + 1..m].iter().all(|i| {
                                crate::regalloc::uses_defs(&f.ops, i, &mut us, &mut ds);
                                !us.contains(&q2) && !ds.contains(&q2)
                            });
                            if clear {
                                hoist = Some((m, q2));
                            }
                            break;
                        }
                    }
                    crate::regalloc::uses_defs(&f.ops, &insts[m], &mut us, &mut ds);
                    if ds.contains(&a) || ds.contains(&b) {
                        break;
                    }
                }
            }
            let qv = match (q, hoist) {
                (Some((_, q2)), _) => q2,
                (None, Some((m, q2))) => {
                    let mut blk = f.blocks.at_mut(bi);
                    blk.move_inst(m, k);
                    k += 1;
                    q2
                }
                _ => {
                    k += 1;
                    continue;
                }
            };
            let t = f.vreg(Cls::I);
            let mut blk = f.blocks.at_mut(bi);
            blk.set(k, Inst::IBin(IOp::Mul, it, t, qv, b));
            blk.insert(k + 1, Inst::IBin(IOp::Sub, it, r, a, t), blk.pos().at(k));
            changed = true;
            k += 2;
        }
    }
    changed
}

pub fn udiv_magic(d: u64) -> (u64, u32, bool) {
    let l = 63 - d.leading_zeros();
    let num: u128 = 1u128 << (64 + l);
    let mut m = (num / d as u128) as u64;
    let rem = (num % d as u128) as u64;
    let e = d - rem;
    if e < (1u64 << l) {
        (m.wrapping_add(1), l, false)
    } else {
        m = m.wrapping_add(m);
        let twice = rem.wrapping_add(rem);
        if twice >= d || twice < rem {
            m = m.wrapping_add(1);
        }
        (m.wrapping_add(1), l, true)
    }
}

/// `udiv_magic` for a dividend below 2^`bits`: (magic, shift, add). `m = ceil(2^(64+l) / d)` with
/// `l = log2(d)` gives `floor(x * m / 2^(64+l)) == x / d` for every x with `e * x < 2^(64+l)`,
/// `e = m * d - 2^(64+l)`; a bound on x proves it where the full 64-bit range needs the 65-bit
/// magic's add fix-up (every dividend below 2^63 does). d > 1, not a power of two.
pub fn udiv_magic_bounded(d: u64, bits: u8) -> (u64, u32, bool) {
    if bits < 64 {
        let l = 63 - d.leading_zeros();
        let p = 1u128 << (64 + l);
        let m = p / d as u128 + 1;
        let e = m * d as u128 - p;
        let max = (1u128 << bits) - 1;
        if m <= u64::MAX as u128 && e.checked_mul(max).is_some_and(|v| v < p) {
            return (m as u64, l, false);
        }
    }
    udiv_magic(d)
}

/// Divisibility tests: `x % c == 0` / `!= 0` for an unsigned 32- or 64-bit x and a constant c (not a
/// power of two) whose remainder only these compares read. With c = c0 << s (c0 odd) and
/// inv = c0^-1 mod 2^w, `x % c == 0` exactly when `rotr(x * inv, s) <= (2^w - 1) / c` (Granlund and
/// Montgomery; LLVM's urem-seteq fold): one multiply (and a rotate) instead of a multiply-high
/// division sequence (Vec::retain(|x| x % 3 != 0)).
pub fn rem_eq_zero(f: &mut Func, kn: &[Option<K>], nv: usize) -> bool {
    if !any_inst_of(f, op::DIV_REM, |i| matches!(i, Inst::IBin(IOp::Rem, ..))) {
        return false;
    }
    let mut uses = vec![0u32; f.vregs.len()];
    let mut cmp_uses = vec![0u32; f.vregs.len()];
    let mut ndef = vec![0u32; f.vregs.len()];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::ICmpI(Cond::Eq | Cond::Ne, _, _, r, 0) = i {
                cmp_uses[r.0 as usize] += 1;
            }
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in tu.drain(..) {
            uses[u.0 as usize] += 1;
        }
    }
    // candidates: r = x % c (unsigned 32 / 64 bits, c > 1 not a power of two), r single-def, read
    // only by `r == 0` / `r != 0`
    let mut plan: Vec<(VReg, u64, u8)> = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::IBin(IOp::Rem, it, r, _, y) = *i {
                if it.signed || !(it.bits == 32 || it.bits == 64) || (y.0 as usize) >= nv {
                    continue;
                }
                let Some(K::I(c)) = kn[y.0 as usize] else { continue };
                let c = c as u64;
                if c < 3 || c.is_power_of_two() || (it.bits == 32 && c >> 32 != 0) {
                    continue;
                }
                if ndef[r.0 as usize] == 1 && uses[r.0 as usize] > 0 && uses[r.0 as usize] == cmp_uses[r.0 as usize] {
                    plan.push((r, c, it.bits));
                }
            }
        }
    }
    if plan.is_empty() {
        return false;
    }
    for bi in 0..f.blocks.len() {
        let mut k = 0;
        while k < f.blocks.insts(bi).len() {
            match f.blocks.insts(bi)[k] {
                Inst::IBin(IOp::Rem, it, r, x, _) if plan.iter().any(|p| p.0 == r) => {
                    let &(_, c, bits) = plan.iter().find(|p| p.0 == r).unwrap();
                    let s = c.trailing_zeros();
                    let c0 = c >> s;
                    // Newton's iteration for the inverse of an odd c0 mod 2^64 (5 steps: 3 -> 96 bits)
                    let mut inv: u64 = c0;
                    for _ in 0..5 {
                        inv = inv.wrapping_mul(2u64.wrapping_sub(c0.wrapping_mul(inv)));
                    }
                    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                    let inv = inv & mask;
                    let pos = f.blocks.pos(bi).at(k);
                    let kv = f.vreg(Cls::I);
                    let mut seq = vec![Inst::Iconst(kv, inv as i64)];
                    if s == 0 {
                        seq.push(Inst::IBin(IOp::Mul, it, r, x, kv));
                    } else {
                        let m = f.vreg(Cls::I);
                        seq.push(Inst::IBin(IOp::Mul, it, m, x, kv));
                        seq.push(Inst::IBinI(IOp::Rotl, it, r, m, (bits - s as u8) as i64));
                    }
                    let n = seq.len();
                    f.blocks.at_mut(bi).splice(k..k + 1, seq, pos);
                    k += n;
                }
                Inst::ICmpI(cc @ (Cond::Eq | Cond::Ne), _, d, r, 0) if plan.iter().any(|p| p.0 == r) => {
                    let &(_, c, bits) = plan.iter().find(|p| p.0 == r).unwrap();
                    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                    let lim = mask / c;
                    let pos = f.blocks.pos(bi).at(k);
                    let lv = f.vreg(Cls::I);
                    let seq = vec![Inst::Iconst(lv, lim as i64), Inst::ICmp(if cc == Cond::Eq { Cond::Le } else { Cond::Gt }, false, d, r, lv)];
                    f.blocks.at_mut(bi).splice(k..k + 1, seq, pos);
                    k += 2;
                }
                _ => k += 1,
            }
        }
    }
    true
}

/// Per vreg with exactly one definition, a 64-bit unsigned right shift by an immediate k: the
/// 64 - k bits its value fits in; 64 for every other vreg.
fn shifted_widths(f: &Func) -> Vec<u8> {
    let mut ndef = vec![0u32; f.vregs.len()];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut w = vec![64u8; f.vregs.len()];
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::IBinI(IOp::Shr, it, d, _, k @ 0..=63) = *i {
                if !it.signed && it.bits == 64 {
                    w[d.0 as usize] = 64 - k as u8;
                }
            }
        }
    }
    for (w, n) in w.iter_mut().zip(ndef) {
        if n != 1 {
            *w = 64;
        }
    }
    w
}

/// `x / c` and `x % c` for an unsigned x and a constant c > 1: a power of two becomes a shift
/// / mask, anything else multiply-high and shifts (libdivide's u64 algorithm, exact for every
/// 64-bit x, so also for narrower zero-extended values). `zero_above[x]`, the bits x is known to
/// fit in, picks the shorter sequence where the bound allows it, as does a dividend whose one
/// definition is a right shift by an immediate (lowering masks a shift count, so the round that
/// expands the division is often the one that made the count immediate, after the widths were
/// taken); None: no dividend widths. A divide takes 20-40 cycles.
pub fn div_by_const(f: &mut Func, kn: &[Option<K>], nv: usize, zero_above: Option<&[u8]>) -> bool {
    let mut changed = false;
    // per dividend of the shorter sequence, built at the first one: the bits left by its
    // defining shift (64 when it has another definition or none)
    let mut shifted: Option<Vec<u8>> = None;
    for bi in 0..f.blocks.len() {
        let mut k = 0;
        while k < f.blocks.insts(bi).len() {
            // by 1: x / 1 is x, x % 1 is 0 (any signedness; `len / size_of::<T>()` of byte
            // slices, `n / step` of a step of 1)
            if let Inst::IBin(op @ (IOp::Div | IOp::Rem), _, d, x, y) = f.blocks.insts(bi)[k] {
                if (y.0 as usize) < nv && kn[y.0 as usize] == Some(K::I(1)) {
                    f.blocks.at_mut(bi).set(k, if op == IOp::Div { Inst::Mov(d, x) } else { Inst::Iconst(d, 0) });
                    changed = true;
                    k += 1;
                    continue;
                }
            }
            // signed by a power of two 2^s (s < 31): bias = (x >>a 63) >>u (64 - s) is 2^s - 1 for
            // negative x, else 0; t = x + bias; quotient t >>a s, remainder x - (t & -2^s) (x is
            // sign-extended to 64 bits, so 64-bit steps are exact; the last step re-extends)
            if let Inst::IBin(op @ (IOp::Div | IOp::Rem), it, d, x, y) = f.blocks.insts(bi)[k] {
                if it.signed && (y.0 as usize) < nv {
                    if let Some(K::I(c)) = kn[y.0 as usize] {
                        if c > 1 && (c as u64).is_power_of_two() && c.trailing_zeros() < 31 && c < (1i64 << (it.bits.min(64) - 1)) {
                            let sh = c.trailing_zeros() as i64;
                            let pos = f.blocks.pos(bi).at(k);
                            let (sg, bias, t) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                            let mut seq = vec![
                                Inst::IBinI(IOp::Shr, I64, sg, x, 63),
                                Inst::IBinI(IOp::Shr, U64, bias, sg, 64 - sh),
                                Inst::IBin(IOp::Add, I64, t, x, bias),
                            ];
                            if op == IOp::Div {
                                seq.push(Inst::IBinI(IOp::Shr, it, d, t, sh));
                            } else {
                                let m = f.vreg(Cls::I);
                                seq.push(Inst::IBinI(IOp::And, I64, m, t, -c));
                                seq.push(Inst::IBin(IOp::Sub, it, d, x, m));
                            }
                            let n = seq.len();
                            f.blocks.at_mut(bi).splice(k..k + 1, seq, pos);
                            k += n;
                            changed = true;
                            continue;
                        }
                    }
                }
            }
            let (op, it, d, x, c) = match f.blocks.insts(bi)[k] {
                Inst::IBin(op @ (IOp::Div | IOp::Rem), it, d, x, y) if !it.signed && (y.0 as usize) < nv => match kn[y.0 as usize] {
                    Some(K::I(c)) if c > 1 && (it.bits == 64 || (c as u64) < (1u64 << it.bits)) => (op, it, d, x, c as u64),
                    _ => {
                        k += 1;
                        continue;
                    }
                },
                _ => {
                    k += 1;
                    continue;
                }
            };
            let pos = f.blocks.pos(bi).at(k);
            let mut seq: Vec<Inst> = Vec::new();
            let q = if op == IOp::Div { d } else { f.vreg(Cls::I) };
            if c.is_power_of_two() {
                if op == IOp::Div {
                    seq.push(Inst::IBinI(IOp::Shr, U64, q, x, c.trailing_zeros() as i64));
                } else {
                    if c - 1 <= i32::MAX as u64 {
                        seq.push(Inst::IBinI(IOp::And, U64, d, x, (c - 1) as i64));
                    } else {
                        let mk = f.vreg(Cls::I);
                        seq.push(Inst::Iconst(mk, (c - 1) as i64));
                        seq.push(Inst::IBin(IOp::And, U64, d, x, mk));
                    }
                }
            } else {
                let known = zero_above.map_or(64, |zw| {
                    let widths = shifted.get_or_insert_with(|| shifted_widths(f));
                    // (0: no definition seen, a vreg this round made: nothing known)
                    let fits = |w: &[u8]| w.get(x.0 as usize).copied().filter(|&w| w > 0).unwrap_or(64);
                    fits(zw).min(fits(widths))
                });
                let (m, sh, add) = udiv_magic_bounded(c, known);
                let mk = f.vreg(Cls::I);
                seq.push(Inst::Iconst(mk, m as i64));
                let hi = f.vreg(Cls::I);
                seq.push(Inst::IBin(IOp::MulHi, U64, hi, x, mk));
                if add {
                    let t = f.vreg(Cls::I);
                    seq.push(Inst::IBin(IOp::Sub, U64, t, x, hi));
                    let t2 = f.vreg(Cls::I);
                    seq.push(Inst::IBinI(IOp::Shr, U64, t2, t, 1));
                    let t3 = f.vreg(Cls::I);
                    seq.push(Inst::IBin(IOp::Add, U64, t3, t2, hi));
                    seq.push(Inst::IBinI(IOp::Shr, U64, q, t3, sh as i64));
                } else {
                    seq.push(Inst::IBinI(IOp::Shr, U64, q, hi, sh as i64));
                }
                if op == IOp::Rem {
                    let p = f.vreg(Cls::I);
                    if c <= i32::MAX as u64 {
                        seq.push(Inst::IBinI(IOp::Mul, U64, p, q, c as i64));
                    } else {
                        let ck = f.vreg(Cls::I);
                        seq.push(Inst::Iconst(ck, c as i64));
                        seq.push(Inst::IBin(IOp::Mul, U64, p, q, ck));
                    }
                    seq.push(Inst::IBin(IOp::Sub, U64, d, x, p));
                }
            }
            if op == IOp::Rem && c.is_power_of_two() {
                // (the mask above is the whole sequence)
            }
            let _ = it;
            let n = seq.len();
            f.blocks.at_mut(bi).splice(k..k + 1, seq, pos);
            k += n;
            changed = true;
        }
    }
    changed
}

/// A vector built lane by lane from four 32-bit loads of consecutive addresses (`VInsert` chain
/// over lanes 0..3 whose sources are `Load`s of `[base + off + 4 * lane]`: a `Quat` / `[f32; 4]`
/// moved through SROA-promoted fields) becomes one 16-byte `VLoad` of `[base + off]` (x64: one
/// movups for a movss + 3 vinsertps; arm64: one ldr q for a ldr + 3 ins). The chain's
/// intermediate vectors and the loaded lanes must have no other use, every vreg one definition,
/// and no memory write or call may lie between the first load and the last insert (all in one
/// block). The VLoad replaces the last insert; dce removes the rest.
pub fn combine_lane_loads(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    let mut changed = false;
    let mut at: DenseVRegMap<usize> = DenseVRegMap::default();
    for bi in 0..f.blocks.len() {
        if !f.blocks.insts(bi).iter().any(|i| matches!(i, Inst::VInsert(..))) {
            continue;
        }
        // single-def vregs defined in this block: their index
        at.clear();
        for (k, i) in f.blocks.insts(bi).iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                if ndef[d.0 as usize] == 1 {
                    at.insert(d, k);
                }
            });
        }
        let mut edits: Vec<(usize, Inst)> = Vec::new();
        'chains: for k in 0..f.blocks.insts(bi).len() {
            let insts = f.blocks.insts(bi);
            let Inst::VInsert(d, _, _, _) = insts[k] else { continue };
            if ndef[d.0 as usize] != 1 {
                continue;
            }
            // walk the chain back from its last insert; its head may be a VSplat of the lane the
            // inserts leave (`movss` + `pshufd` + 3 `vinsertps`)
            let mut lanes: [Option<(VReg, i32, usize)>; 4] = [None; 4];
            let mut cur = k;
            let mut first = k;
            let lane_load = |s: VReg, before: usize| -> Option<(VReg, i32, usize)> {
                if ndef[s.0 as usize] != 1 || nuse[s.0 as usize] != 1 {
                    return None;
                }
                let li = *at.get(s)?;
                match insts[li] {
                    Inst::Load(Mem::F32 | Mem::Int(4, _), _, base, off) if li < before => Some((base, off, li)),
                    _ => None,
                }
            };
            loop {
                let (v, lane, s) = match insts[cur] {
                    Inst::VInsert(_, v, lane, s) => (v, lane, s),
                    _ => continue 'chains,
                };
                if lane > 3 || lanes[lane as usize].is_some() {
                    continue 'chains;
                }
                let Some(x) = lane_load(s, cur) else { continue 'chains };
                lanes[lane as usize] = Some(x);
                first = first.min(x.2);
                if lanes.iter().all(|x| x.is_some()) {
                    break;
                }
                // the vector inserted into is the previous link: one definition, used only here
                if ndef[v.0 as usize] != 1 || nuse[v.0 as usize] != 1 {
                    continue 'chains;
                }
                let Some(&p) = at.get(v) else { continue 'chains };
                if p >= cur {
                    continue 'chains;
                }
                match insts[p] {
                    Inst::VInsert(..) => cur = p,
                    Inst::VSplat(_, s) if lanes.iter().filter(|x| x.is_none()).count() == 1 => {
                        let Some(x) = lane_load(s, p) else { continue 'chains };
                        let l = lanes.iter().position(|x| x.is_none()).unwrap();
                        lanes[l] = Some(x);
                        first = first.min(x.2);
                        break;
                    }
                    _ => continue 'chains,
                }
            }
            let Some((base, off0, _)) = lanes[0] else { continue };
            if ndef[base.0 as usize] != 1 || !lanes.iter().enumerate().all(|(l, x)| x.is_some_and(|(b, o, _)| b == base && o as i64 == off0 as i64 + 4 * l as i64)) {
                continue;
            }
            if insts[first..k].iter().any(is_mem_effect) {
                continue;
            }
            edits.push((k, Inst::VLoad(d, base, off0)));
        }
        for (k, i) in edits {
            f.blocks.at_mut(bi).set(k, i);
            changed = true;
        }
    }
    changed
}

/// Whether `i` reads or writes memory (any load, store, call or copy).
fn touches_mem(i: &Inst) -> bool {
    is_mem_effect(i) || matches!(i, Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VGather(..) | Inst::VTbl(..))
}

/// Paired word copies: two 32-bit values loaded from `[a + o]` and `[a + o + 4]` and stored only to
/// `[b + p]` and `[b + p + 4]` (a `Vec3` / `Vec2` field move, f32 or integer lanes) become one
/// 8-byte load and one 8-byte store (x64 has no load/store pair: 2 x movss each way became one mov
/// each way; arm64 makes the same ldp/stp of it either way). The second load and the later store
/// keep their places: no memory write may lie between the loads, and no memory access between the
/// stores (all in one block); each loaded value has one definition and that one use, and the
/// bases one definition. The 8-byte accesses need no alignment on either target.
pub fn pair_word_copies(f: &mut Func) -> bool {
    // a pair needs two word stores in one block
    let word_stores = |b: BlockRef| b.insts.iter().filter(|i| matches!(i, Inst::Store(Mem::F32 | Mem::Int(4, _), ..))).take(2).count();
    if !f.blocks.iter().any(|b| b.insts.len() >= 4 && word_stores(b) == 2) {
        return false;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    let word = |m: Mem| matches!(m, Mem::F32 | Mem::Int(4, _));
    let mut changed = false;
    let mut store_of: DenseVRegMap<usize> = DenseVRegMap::default();
    for bi in 0..f.blocks.len() {
        let n = f.blocks.insts(bi).len();
        if n < 4 {
            continue;
        }
        // per single-use loaded word: the index of its store in this block
        store_of.clear();
        let mut stores = 0;
        for (k, i) in f.blocks.insts(bi).iter().enumerate() {
            if let Inst::Store(m, _, _, s) = i {
                if word(*m) && nuse[s.0 as usize] == 1 {
                    store_of.insert(*s, k);
                    stores += 1;
                }
            }
        }
        if stores < 2 {
            continue;
        }
        let mut dead = vec![false; n];
        // instructions a pair took (removed or replaced)
        let mut taken = vec![false; n];
        // (load index, store index) -> replacement
        let mut repl: Vec<(usize, Inst)> = Vec::new();
        for i in 0..n {
            if taken[i] {
                continue;
            }
            let Inst::Load(m0, x0, a, o) = f.blocks.insts(bi)[i] else { continue };
            if !word(m0) || ndef[x0.0 as usize] != 1 || ndef[a.0 as usize] != 1 {
                continue;
            }
            let Some(&k0) = store_of.get(x0) else { continue };
            // the partner load: the next instruction that touches memory, a word at o + 4
            let mut j = i + 1;
            while j < n && !touches_mem(&f.blocks.insts(bi)[j]) {
                j += 1;
            }
            if j >= n || taken[j] {
                continue;
            }
            let Inst::Load(m1, x1, a1, o1) = f.blocks.insts(bi)[j] else { continue };
            if a1 != a || o1 as i64 != o as i64 + 4 || !word(m1) || ndef[x1.0 as usize] != 1 || x1 == x0 {
                continue;
            }
            let Some(&k1) = store_of.get(x1) else { continue };
            let (Inst::Store(_, b0, p0, _), Inst::Store(_, b1, p1, _)) = (&f.blocks.insts(bi)[k0], &f.blocks.insts(bi)[k1]) else { continue };
            if b0 != b1 || *p1 as i64 != *p0 as i64 + 4 || ndef[b0.0 as usize] != 1 || k0 <= j || k1 <= j || taken[k0] || taken[k1] {
                continue;
            }
            let (lo, hi) = (k0.min(k1), k0.max(k1));
            if f.blocks.insts(bi)[lo + 1..hi].iter().any(touches_mem) {
                continue;
            }
            let (b, p) = (*b0, *p0);
            let t = f.vreg(Cls::I);
            for x in [i, j, k0, k1] {
                taken[x] = true;
            }
            dead[i] = true;
            dead[lo] = true;
            repl.push((j, Inst::Load(Mem::Int(8, false), t, a, o)));
            repl.push((hi, Inst::Store(Mem::Int(8, false), b, p, t)));
        }
        if repl.is_empty() {
            continue;
        }
        for (k, i) in repl {
            f.blocks.at_mut(bi).set(k, i);
        }
        let mut blk = f.blocks.at_mut(bi);
        blk.retain(|k, _| !dead[k]);
        changed = true;
    }
    changed
}

/// Load combining: a value assembled from byte loads of consecutive addresses (`b0 | b1 << 8`,
/// four or eight bytes the same way; little- or big-endian order: `read_u16_le`,
/// `u16::from_be_bytes([p[0], p[1]])`) becomes one wide load (plus a byte swap for big
/// endian), as LLVM's load combining does. The wide load replaces the root `Or`, so the
/// bytes' loads must reach it with no memory write, call or block merge in between (the
/// root's block, then single-predecessor blocks back up to the loads), and no memory effect
/// or redefinition of any address register sits between the loads / address defs and the root.
pub fn combine_loads(f: &mut Func, ndef: &[u32]) -> bool {
    let mut any_changed = false;
    let mut nd_owned: Vec<u32>;
    let mut cur_ndef = ndef;
    for round in 0..2 {
        if round > 0 {
            nd_owned = vec![0u32; f.vregs.len()];
            for p in &f.params {
                nd_owned[p.vreg.0 as usize] += 1;
            }
            for b in &f.blocks {
                for i in b.insts {
                    for_defs(&f.ops, i, |d| nd_owned[d.0 as usize] += 1);
                }
            }
            cur_ndef = &nd_owned;
        }
        if !combine_loads_round(f, cur_ndef) {
            break;
        }
        any_changed = true;
    }
    any_changed
}

fn combine_loads_round(f: &mut Func, ndef: &[u32]) -> bool {
    let nv = f.vregs.len();
    // single-def defining instruction per vreg: (block, index)
    let mut def_at: Vec<(u32, u32)> = vec![(u32::MAX, 0); nv];
    let mut has_or = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                if ndef[d.0 as usize] == 1 {
                    def_at[d.0 as usize] = (bi as u32, k as u32);
                }
            });
            has_or |= matches!(i, Inst::IBin(IOp::Or, ..));
        }
    }
    if !has_or {
        return false;
    }
    let n = f.blocks.len();
    let mut npred = vec![0u32; n];
    let mut pred1 = vec![u32::MAX; n];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs(&f.ops) {
            npred[t as usize] += 1;
            pred1[t as usize] = bi as u32;
        }
    }
    // (byte index within the value, bytes (a 1-, 2- or 4-byte load: little endian), address
    // key: the sorted registers summed into the address, its displacement, the load's location)
    type Lane = (u32, u32, Vec<u32>, i64, (u32, u32));
    struct Ctx<'a> {
        f: &'a Func,
        ndef: &'a [u32],
        def_at: &'a [(u32, u32)],
        local_def: &'a [(u32, u32)],
        root_bi: u32,
    }
    impl<'a> Ctx<'a> {
        fn resolve(&self, v: VReg, use_bi: u32, use_k: u32) -> Option<(u32, u32)> {
            let idx = v.0 as usize;
            if use_bi == self.root_bi {
                if let Some(&(lb, lk)) = self.local_def.get(idx) {
                    if lb == use_bi {
                        if lk < use_k {
                            return Some((use_bi, lk));
                        }
                        let insts = self.f.blocks.insts(use_bi as usize);
                        for j in (0..use_k as usize).rev() {
                            let mut hit = false;
                            for_defs(&self.f.ops, &insts[j], |d| hit |= d == v);
                            if hit {
                                return Some((use_bi, j as u32));
                            }
                        }
                        return None;
                    }
                }
            }
            if self.ndef.get(idx).copied().unwrap_or(0) == 1 {
                let (db, dk) = self.def_at[idx];
                if db != u32::MAX && (db != use_bi || dk < use_k) {
                    return Some((db, dk));
                }
            }
            None
        }
    }
    // an address as a sum of registers plus a constant (`p + i + 1` == `(p + i) + 1`)
    fn canon(
        ctx: &Ctx<'_>,
        use_bi: u32,
        use_k: u32,
        v: VReg,
        regs: &mut Vec<u32>,
        canon_defs: &mut Vec<(u32, u32)>,
        depth: u32,
    ) -> Option<i64> {
        if depth > 6 || regs.len() > 4 {
            return None;
        }
        if let Some((bi, k)) = ctx.resolve(v, use_bi, use_k) {
            if bi == use_bi {
                match ctx.f.blocks.insts(bi as usize)[k as usize] {
                    Inst::IBinI(IOp::Add, it, _, x, c) if it.bits == 64 => {
                        canon_defs.push((bi, k));
                        return Some(canon(ctx, bi, k, x, regs, canon_defs, depth + 1)? + c);
                    }
                    Inst::Mov(_, x) => {
                        canon_defs.push((bi, k));
                        return canon(ctx, bi, k, x, regs, canon_defs, depth + 1);
                    }
                    Inst::IBin(IOp::Add, it, _, a, b) if it.bits == 64 => {
                        canon_defs.push((bi, k));
                        let c1 = canon(ctx, bi, k, a, regs, canon_defs, depth + 1)?;
                        return Some(c1 + canon(ctx, bi, k, b, regs, canon_defs, depth + 1)?);
                    }
                    _ => {}
                }
            } else {
                // Cross-block single-def expansion: sound only when every resulting leaf
                // register is single-def (immutable across the function).
                let mut sub_regs = Vec::new();
                let mut sub_defs = Vec::new();
                let expanded = match ctx.f.blocks.insts(bi as usize)[k as usize] {
                    Inst::IBinI(IOp::Add, it, _, x, c) if it.bits == 64 => {
                        canon(ctx, bi, k, x, &mut sub_regs, &mut sub_defs, depth + 1).map(|v| v + c)
                    }
                    Inst::Mov(_, x) => canon(ctx, bi, k, x, &mut sub_regs, &mut sub_defs, depth + 1),
                    Inst::IBin(IOp::Add, it, _, a, b) if it.bits == 64 => {
                        canon(ctx, bi, k, a, &mut sub_regs, &mut sub_defs, depth + 1)
                            .and_then(|c1| canon(ctx, bi, k, b, &mut sub_regs, &mut sub_defs, depth + 1).map(|c2| c1 + c2))
                    }
                    _ => None,
                };
                if let Some(c) = expanded {
                    if regs.len() + sub_regs.len() <= 4
                        && sub_regs.iter().all(|&r| ctx.ndef.get(r as usize).copied().unwrap_or(0) == 1)
                    {
                        regs.extend(sub_regs);
                        return Some(c);
                    }
                }
            }
        }
        regs.push(v.0);
        Some(0)
    }
    fn lanes(
        ctx: &Ctx<'_>,
        use_bi: u32,
        use_k: u32,
        v: VReg,
        shift: u32,
        out: &mut Vec<Lane>,
        canon_defs: &mut Vec<(u32, u32)>,
        depth: u32,
    ) -> bool {
        if depth > 12 || out.len() > 8 {
            return false;
        }
        let Some((bi, k)) = ctx.resolve(v, use_bi, use_k) else {
            return false;
        };
        match ctx.f.blocks.insts(bi as usize)[k as usize] {
            Inst::Load(Mem::Int(w @ (1 | 2 | 4), false), _, base, off) => {
                let mut regs = Vec::new();
                match canon(ctx, bi, k, base, &mut regs, canon_defs, 0) {
                    Some(c) => {
                        regs.sort_unstable();
                        out.push((shift, w as u32, regs, off as i64 + c, (bi, k)));
                        true
                    }
                    None => false,
                }
            }
            Inst::LoadX(Mem::Int(w @ (1 | 2 | 4), false), _, base, idx, 0, off) => {
                let mut regs = Vec::new();
                let c1 = canon(ctx, bi, k, base, &mut regs, canon_defs, 0);
                let c2 = canon(ctx, bi, k, idx, &mut regs, canon_defs, 0);
                match (c1, c2) {
                    (Some(a), Some(b)) => {
                        regs.sort_unstable();
                        out.push((shift, w as u32, regs, off as i64 + a + b, (bi, k)));
                        true
                    }
                    _ => false,
                }
            }
            // every lane's bytes must survive the node's width (a narrowing conversion or shift
            // drops the bytes above it); lane indices here are relative to `shift`
            Inst::Conv(Conv::IntToInt(t), _, x) if !t.signed && t.bits >= 8 => {
                let at = out.len();
                lanes(ctx, bi, k, x, shift, out, canon_defs, depth + 1)
                    && out[at..].iter().all(|l| l.0 - shift + l.1 <= t.bits as u32 / 8)
            }
            Inst::IBinI(IOp::Shl, it, _, x, sh) if sh % 8 == 0 && sh >= 0 && sh < 64 => {
                let at = out.len();
                lanes(ctx, bi, k, x, shift + sh as u32 / 8, out, canon_defs, depth + 1)
                    && out[at..].iter().all(|l| l.0 - shift + l.1 <= it.bits as u32 / 8)
            }
            Inst::Mov(_, x) => lanes(ctx, bi, k, x, shift, out, canon_defs, depth + 1),
            Inst::IBin(IOp::Or, it, _, x, y) => {
                let at = out.len();
                lanes(ctx, bi, k, x, shift, out, canon_defs, depth + 1)
                    && lanes(ctx, bi, k, y, shift, out, canon_defs, depth + 1)
                    && out[at..].iter().all(|l| l.0 - shift + l.1 <= it.bits as u32 / 8)
            }
            _ => false,
        }
    }
    let mut local_def: Vec<(u32, u32)> = vec![(u32::MAX, 0); nv];
    let mut changed = false;
    for bi in 0..n {
        let mut k = 0;
        let mut block_inserted = false;
        while k < f.blocks.insts(bi).len() {
            let (it, d, root) = match f.blocks.insts(bi)[k] {
                Inst::IBin(IOp::Or, it, d, x, y) => (it, d, (x, y)),
                _ => {
                    for_defs(&f.ops, &f.blocks.insts(bi)[k], |d| {
                        let idx = d.0 as usize;
                        if idx < local_def.len() {
                            local_def[idx] = (bi as u32, k as u32);
                        }
                    });
                    k += 1;
                    continue;
                }
            };
            let mut ls: Vec<Lane> = Vec::new();
            let mut canon_defs: Vec<(u32, u32)> = Vec::new();
            let ok = {
                let ctx = Ctx { f, ndef, def_at: &def_at, local_def: &local_def, root_bi: bi as u32 };
                lanes(&ctx, bi as u32, k as u32, root.0, 0, &mut ls, &mut canon_defs, 0)
                    && lanes(&ctx, bi as u32, k as u32, root.1, 0, &mut ls, &mut canon_defs, 0)
            };
            let nb: usize = ls.iter().map(|l| l.1 as usize).sum();
            if !ok || !(nb == 2 || nb == 4 || nb == 8) || (it.bits as usize) < nb * 8 {
                local_def[d.0 as usize] = (bi as u32, k as u32);
                k += 1;
                continue;
            }
            let key = ls[0].2.clone();
            // every byte of the value from exactly one lane
            let mut lanes_ok = ls.iter().all(|l| l.2 == key) && {
                let mut seen = vec![false; nb];
                ls.iter().all(|l| (l.0 + l.1) as usize <= nb && (l.0..l.0 + l.1).all(|b| !std::mem::replace(&mut seen[b as usize], true)))
            };
            // a lane at byte i sits at disp0 + i (little endian; wider lanes are little-endian
            // loads themselves) or, single bytes only, at disp0 + (n-1-i) (big endian)
            let disp_of = |i: u32| ls.iter().find(|l| l.0 == i).map(|l| l.3);
            let mut big = false;
            let mut disp0 = 0;
            if lanes_ok {
                disp0 = disp_of(0).unwrap_or(i64::MIN);
                if disp_of(0).is_some() && ls.iter().all(|l| l.3 == disp0 + l.0 as i64) {
                } else if ls.iter().all(|l| l.1 == 1) && (0..nb as u32).all(|i| disp_of(i).is_some() && disp_of(i) == disp_of(0).map(|d| d - i as i64)) {
                    big = true;
                    disp0 = disp_of(nb as u32 - 1).unwrap();
                } else {
                    lanes_ok = false;
                }
            }
            // Result width/signedness soundness: Bswap + Shr always zero-extends.
            if big && !((it.bits as usize) > nb * 8 || !it.signed) {
                lanes_ok = false;
            }
            if !lanes_ok {
                local_def[d.0 as usize] = (bi as u32, k as u32);
                k += 1;
                continue;
            }
            // the wide load uses the lowest byte's own address operands
            let low = ls.iter().find(|l| l.3 == disp0).unwrap().4;
            let (low_base, low_idx) = match f.blocks.insts(low.0 as usize)[low.1 as usize] {
                Inst::Load(_, _, base, _) => (base, None),
                Inst::LoadX(_, _, base, idx, _, _) => (base, Some(idx)),
                _ => unreachable!(),
            };
            // Reject if any lane load itself overwrites an address register in key or low_base/low_idx.
            let mut load_clobbers_addr = false;
            for l in &ls {
                for_defs(&f.ops, &f.blocks.insts(l.4 .0 as usize)[l.4 .1 as usize], |ld| {
                    if key.contains(&ld.0) || ld == low_base || Some(ld) == low_idx {
                        load_clobbers_addr = true;
                    }
                });
            }
            if load_clobbers_addr {
                local_def[d.0 as usize] = (bi as u32, k as u32);
                k += 1;
                continue;
            }
            // the narrow loads and intra-block address defs reach the root without a memory effect
            // or address register redefinition in between: walk back through single-predecessor blocks
            let mut need: Vec<(u32, u32)> = ls.iter().map(|l| l.4).collect();
            for cd in canon_defs {
                if !need.contains(&cd) {
                    need.push(cd);
                }
            }
            let mut safe = true;
            let mut cb = bi as u32;
            let mut upto = k;
            let mut steps = 0;
            'walk: loop {
                for j in (0..upto).rev() {
                    if let Some(p) = need.iter().position(|x| *x == (cb, j as u32)) {
                        need.swap_remove(p);
                        if need.is_empty() {
                            break 'walk;
                        }
                    }
                    let inst = &f.blocks.insts(cb as usize)[j];
                    if is_mem_effect(inst) {
                        safe = false;
                        break 'walk;
                    }
                    let mut clobbered = false;
                    for_defs(&f.ops, inst, |def| {
                        if key.contains(&def.0) || def == low_base || Some(def) == low_idx {
                            clobbered = true;
                        }
                    });
                    if clobbered {
                        safe = false;
                        break 'walk;
                    }
                }
                steps += 1;
                if steps > 4 || npred[cb as usize] != 1 || cb == 0 {
                    safe = false;
                    break;
                }
                cb = pred1[cb as usize];
                upto = f.blocks.insts(cb as usize).len();
            }
            if !safe {
                local_def[d.0 as usize] = (bi as u32, k as u32);
                k += 1;
                continue;
            }
            let mem = if !big && it.signed && (it.bits as usize) == nb * 8 {
                Mem::Int(nb as u8, true)
            } else {
                Mem::Int(nb as u8, false)
            };
            let pos = f.blocks.pos(bi).at(k);
            if big {
                let t = f.vreg(Cls::I);
                let s2 = f.vreg(Cls::I);
                let load = match f.blocks.insts(low.0 as usize)[low.1 as usize] {
                    Inst::Load(_, _, base, off) => Inst::Load(mem, t, base, off),
                    Inst::LoadX(_, _, base, x, sh, off) => Inst::LoadX(mem, t, base, x, sh, off),
                    _ => unreachable!(),
                };
                local_def.resize(f.vregs.len(), (u32::MAX, 0));
                f.blocks.at_mut(bi).set(k, Inst::IBinI(IOp::Shr, U64, d, s2, 64 - 8 * nb as i64));
                f.blocks.at_mut(bi).insert(k, Inst::IBit(BitOp::Bswap, s2, t), pos);
                f.blocks.at_mut(bi).insert(k, load, pos);
                local_def[t.0 as usize] = (bi as u32, k as u32);
                local_def[s2.0 as usize] = (bi as u32, (k + 1) as u32);
                local_def[d.0 as usize] = (bi as u32, (k + 2) as u32);
                block_inserted = true;
                k += 3;
            } else {
                let load = match f.blocks.insts(low.0 as usize)[low.1 as usize] {
                    Inst::Load(_, _, base, off) => Inst::Load(mem, d, base, off),
                    Inst::LoadX(_, _, base, x, sh, off) => Inst::LoadX(mem, d, base, x, sh, off),
                    _ => unreachable!(),
                };
                f.blocks.at_mut(bi).set(k, load);
                local_def[d.0 as usize] = (bi as u32, k as u32);
                k += 1;
            }
            changed = true;
        }
        if block_inserted {
            // Keep single-def `def_at` positions in `bi` accurate for later blocks.
            for (j, inst) in f.blocks.insts(bi).iter().enumerate() {
                for_defs(&f.ops, inst, |d| {
                    let idx = d.0 as usize;
                    if idx < def_at.len() && ndef[idx] == 1 {
                        def_at[idx] = (bi as u32, j as u32);
                    }
                });
            }
        }
    }
    changed
}

/// If-conversion of branches that only choose values: `if c { x = a } else { x = b }`
/// (a diamond whose arms are a few register copies, or a triangle with one such arm) becomes
/// `x = c ? a : b` (Sel: cmov / csel) and a jump to the join -- no branch to mispredict
/// (rustc / LLVM SimplifyCFG speculates such arms into selects). The arms must have the
/// branch as their only predecessor, copy into distinct registers and read none of them.
/// Where an if-converted arm's result comes from: a register, a constant, or a speculated compare /
/// select (computed into a fresh temporary before the select).
#[derive(Clone)]
enum ArmSrc {
    V(VReg),
    K(i64),
    I(Inst),
}

/// With `chain` (RELAX_OPT=-ifchain turns it off) a lexicographic comparison of keys in memory (a
/// tuple's or a derived `Ord`'s `a.0 < b.0 || a.0 == b.0 && a.1 < b.1 ..`) becomes one block.
/// The wider rules hold for a branch on `==` or a strict order of two loaded values that the
/// function compares both ways, whose arms order another pair and compare no constant:
/// conversions repeat until none applies, so each inner choice becomes an arm of the one around
/// it; an arm of copies may have other predecessors (the exit two levels share); copies through
/// an arm's own temporaries are followed; and an arm may load what is shown readable at the
/// branch (`readable_at`). Every other branch keeps the narrow rules: with the wider ones,
/// ladders of compares with constants (character classes), equality-only chains (hash keys) and
/// one-key compares and range checks ran 8 to 23% slower in lexer, glyph cache and shaping loops.
pub fn if_convert(f: &mut Func, spec_on: bool, chain: bool) -> bool {
    if_convert_with_edges(f, spec_on, chain, &mut None)
}

/// One cheap integer operation that cannot trap: what a branch around it (`if a > b { n += 1 }`)
/// may compute on both ways.
fn cheap_int(i: &Inst) -> bool {
    matches!(i, Inst::IBin(IOp::Add | IOp::Sub | IOp::Or | IOp::And | IOp::Xor, ..) | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Or | IOp::And | IOp::Xor, ..))
}

fn if_convert_with_edges(f: &mut Func, spec_on: bool, chain: bool, edges: &mut Option<(Vec<bool>, Vec<u32>)>) -> bool {
    let chain = chain && spec_on;
    let mut changed = false;
    // a round that converts removes a branch: this ends. Later rounds only continue a chain
    let mut first = true;
    loop {
        let (any, chained) = if_convert_round(f, spec_on, chain, first, edges);
        changed |= any;
        if !chained {
            return changed;
        }
        first = false;
    }
}

/// A read of `[base + at, +len)` bounds the wanted `[base + off, +size)`: (from below, from
/// above). Both together, on reads of one base value, show it readable: memory is unmapped in
/// whole pages of at least 4096 bytes, and a span from the lower read's first byte to the upper
/// one's last that is shorter than a page has no page of its own in between.
fn read_bounds(off: i64, size: i64, at: i64, len: i64) -> (bool, bool) {
    const NEAR: i64 = 2000;
    let (end, want) = (at + len, off + size);
    (at <= off && off - at < NEAR, end >= want && end - want < NEAR)
}

/// What an instruction reads through a base register at a constant offset: (base, offset, bytes).
fn base_read(f: &Func, i: &Inst) -> Option<(VReg, i64, i64)> {
    match *i {
        Inst::Load(m, _, a, o) => Some((a, o as i64, mem_size(m) as i64)),
        Inst::VLoad(d, a, o) => Some((a, o as i64, vec_bytes(&f.vregs, d))),
        Inst::Copy(_, a, len) if len > 0 => Some((a, 0, len as i64)),
        _ => None,
    }
}

/// Memory read before one of these may be unmapped after it: a call (it may free), or an access
/// that orders this thread with others (one of them may then free).
fn may_unmap(i: &Inst) -> bool {
    matches!(i, any_call!() | Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..))
}

/// Whether `[base + off, +size)` may be read at the end of block `bi`, whose two ways lead
/// straight to `j` through blocks that write no memory and call nothing:
/// - `base` is a parameter dereferenceable that far for the whole call;
/// - `j` reads it whatever way was taken, before anything that could unmap it;
/// - on every path to the end of `bi` it was read (`read_bounds`) since the last instruction that
///   could unmap it, through `base` or through the register `base` is only ever a copy of.
fn readable_at(f: &Func, bi: usize, j: usize, base: VReg, off: i64, size: i64) -> bool {
    let end = off + size;
    let deref = |v: VReg| off >= 0 && f.deref_of(v).is_some_and(|sz| end <= sz as i64);
    // a parameter no instruction assigns: the value `deref` speaks of
    let single_param = |v: VReg| f.is_param(v) && !f.blocks.iter().any(|b| b.insts.iter().any(|i| { let mut d = false; for_defs(&f.ops, i, |x| d |= x == v); d }));
    if deref(base) && single_param(base) {
        return true;
    }
    let (mut lo, mut hi) = (false, false);
    for i in f.blocks.insts(j) {
        if may_unmap(i) {
            break;
        }
        if let Some((a, at, len)) = base_read(f, i) {
            if a == base {
                let (l, h) = read_bounds(off, size, at, len);
                lo |= l;
                hi |= h;
                if lo && hi {
                    return true;
                }
            }
        }
        let mut redefined = false;
        for_defs(&f.ops, i, |d| redefined |= d == base);
        if redefined {
            break;
        }
    }
    // `base`'s source, when every definition of it is a copy of that one register
    let mut source: Option<Option<VReg>> = if f.is_param(base) { Some(None) } else { None };
    for b in &f.blocks {
        for i in b.insts {
            let mut d = false;
            for_defs(&f.ops, i, |x| d |= x == base);
            if d {
                let s = match *i {
                    Inst::Mov(_, s) if s != base => Some(s),
                    _ => None,
                };
                source = Some(match source {
                    None => s,
                    Some(old) if old == s => s,
                    Some(_) => None,
                });
            }
        }
    }
    let source = source.flatten();
    // a must-dataflow: the two registers hold one value; each has a lower / upper read bound
    const EQ: u8 = 1;
    const BASE: u8 = 2 | 4;
    const SRC: u8 = 8 | 16;
    let transfer = |mut s: u8, block: BlockRef<'_>| -> u8 {
        for i in block.insts {
            if may_unmap(i) {
                s &= EQ;
            } else if let Some((a, at, len)) = base_read(f, i) {
                let (l, h) = read_bounds(off, size, at, len);
                let bits = l as u8 | (h as u8) << 1;
                if a == base {
                    s |= bits << 1;
                    if s & EQ != 0 {
                        s |= bits << 3;
                    }
                } else if Some(a) == source {
                    s |= bits << 3;
                    if s & EQ != 0 {
                        s |= bits << 1;
                    }
                }
            }
            for_defs(&f.ops, i, |d| {
                if Some(d) == source {
                    s &= !(EQ | SRC);
                } else if d == base {
                    s = match *i {
                        Inst::Mov(_, from) if Some(from) == source => (s & SRC) | (s & SRC) >> 2 | EQ,
                        _ => s & !(EQ | BASE),
                    };
                }
            });
        }
        s
    };
    let reach = reachable(f);
    let n = f.blocks.len();
    let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (k, b) in f.blocks.iter().enumerate() {
        if reach[k] {
            for t in b.term.succs(&f.ops) {
                preds[t as usize].push(k as u32);
            }
        }
    }
    // at entry only a dereferenceable parameter the source names is known
    let entry = match source {
        Some(s) if deref(s) && single_param(s) => SRC,
        _ => 0,
    };
    let mut out = vec![EQ | BASE | SRC; n];
    let mut queued = reach.clone();
    let mut work: Vec<usize> = (0..n).rev().filter(|&k| reach[k]).collect();
    while let Some(k) = work.pop() {
        queued[k] = false;
        let start = if k == 0 { entry } else { EQ | BASE | SRC };
        let input = preds[k].iter().fold(start, |s, &p| s & out[p as usize]);
        let s = transfer(input, f.blocks.at(k));
        if s != out[k] {
            out[k] = s;
            for t in f.blocks[k].term.succs(&f.ops) {
                if !queued[t as usize] {
                    queued[t as usize] = true;
                    work.push(t as usize);
                }
            }
        }
    }
    out[bi] & BASE == BASE
}

/// One pass over the branches: (converted any, converted one under the chain rules). The first
/// round converts under either set of rules, a later one under the chain's only.
fn if_convert_round(f: &mut Func, spec_on: bool, chain: bool, first: bool, edges: &mut Option<(Vec<bool>, Vec<u32>)>) -> (bool, bool) {
    const MAX_MOVS: usize = 3;
    // cheap pure instructions an arm may compute into its own temporaries (speculated: they run on
    // both paths): an `Ordering` built from a compare (`if a < b { -1 } else { (a != b) as i8 }`)
    const MAX_SPEC: usize = 6;
    // a comparison chain's compares, selects and key loads (three keys: about 12), and its loads
    const MAX_CHAIN: usize = 16;
    const MAX_LOADS: usize = 4;
    let max_arm = MAX_MOVS + if chain { MAX_CHAIN } else { MAX_SPEC };
    let n = f.blocks.len();
    if n < 3 {
        return (false, false);
    }
    // The first conversion needs a nonempty arm and a common join.
    // Reject impossible shapes before building global def/use counts.
    let short = |x: u32, other: u32| {
        let a = f.blocks.at(x as usize);
        let Term::Jump(j) = a.term else { return false };
        j != x && (j == other || matches!(f.blocks[other as usize].term, Term::Jump(t) if t == j))
            && !a.insts.is_empty() && a.insts.len() <= max_arm
            && a.insts.iter().all(|i| cheap_int(i) || matches!(i, Inst::Mov(..) | Inst::Iconst(..) | Inst::ICmp(..)
                | Inst::ICmpI(..) | Inst::Sel(..) | Inst::FUnary(FUn::Neg, ..) | Inst::Load(..)))
    };
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(_, t, e) if t != e && (short(t, e) || short(e, t)))) {
        return (false, false);
    }
    // the chain rules need a pair of values compared both for equality and strictly: without one
    // (most functions) none of their work below is done
    let pair = |a: VReg, b: VReg| (a.0.min(b.0), a.0.max(b.0));
    let ordered = |cc: Cond| match cc {
        Cond::Eq | Cond::Ne => 1,
        Cond::Lt | Cond::Gt => 2,
        Cond::Le | Cond::Ge => 0,
    };
    let (reach, mut npred) = reachable_pred_counts(f);
    let nv = f.vregs.len();
    // Collect only reachable comparisons.
    // A chain needs both kinds on the same pair of loaded values.
    let mut comparisons = Vec::new();
    let mut kinds = 0u8;
    if chain {
        for (_, b) in f.blocks.iter().enumerate().filter(|(bi, b)| reach[*bi] && b.may_have(op::CMP)) {
            for i in b.insts {
                if let Inst::ICmp(cc, _, d, a, b) = *i {
                    let kind = ordered(cc);
                    if kind != 0 {
                        kinds |= kind;
                        comparisons.push((d, pair(a, b), kind));
                    }
                }
            }
        }
    }
    let mut compared: FxHashMap<(u32, u32), u8> = Default::default();
    let mut chain = false;
    if kinds == 3 {
        for &(_, pair, kind) in &comparisons {
            let both = compared.entry(pair).or_default();
            *both |= kind;
            chain |= *both == 3;
        }
    }
    // Without a chain each arm has the branch as its one way in and loads nothing.
    let narrow = |x: u32| {
        let a = f.blocks.at(x as usize);
        npred[x as usize] == 1 && a.insts.len() <= MAX_MOVS + MAX_SPEC && a.insts.iter().all(|i| !matches!(i, Inst::Load(..)))
    };
    let choice = |x: u32, other: u32| short(x, other) && narrow(x)
        && (matches!(f.blocks[x as usize].term, Term::Jump(j) if j == other) || narrow(other));
    if !chain && (!first || !f.blocks.iter().zip(&reach).any(|(b, r)| *r && matches!(b.term, Term::Branch(_, t, e) if t != e && (choice(t, e) || choice(e, t))))) {
        *edges = Some((reach, npred));
        return (false, false);
    }
    // Most arms are judged without the counts: they are made when first asked for, and in any
    // case before the first conversion.
    let tables = std::cell::OnceCell::new();
    let counts = |f: &Func| tables.get_or_init(|| {
        let (mut ndef, mut nuse) = (vec![0u32; nv], vec![0u32; nv]);
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 1;
        }
        // integer constants (single definitions): a threaded branch may compare the choice to them
        let mut const_vreg = vec![false; nv];
        for b in &f.blocks {
            for i in b.insts {
                i.for_uses_defs(&f.ops, |u| nuse[u.0 as usize] += 1, |d| ndef[d.0 as usize] += 1);
                if let Inst::Iconst(d, _) = i { const_vreg[d.0 as usize] = true; }
            }
            b.term.for_uses(&f.ops, |u| nuse[u.0 as usize] += 1);
        }
        for (c, &n) in const_vreg.iter_mut().zip(&ndef) { *c &= n == 1; }
        (ndef, nuse, const_vreg)
    });
    // (a block an earlier round left dead no longer counts for a chain)
    let (mut cdef, mut cuse) = if chain { let c = counts(f); (c.0.clone(), c.1.clone()) } else { (Vec::new(), Vec::new()) };
    for (bi, b) in f.blocks.iter().enumerate() {
        if !chain || reach[bi] {
            continue;
        }
        for i in b.insts {
            i.for_uses_defs(&f.ops, |u| cuse[u.0 as usize] -= 1, |d| cdef[d.0 as usize] -= 1);
        }
        b.term.for_uses(&f.ops, |u| cuse[u.0 as usize] -= 1);
    }
    // compare outcomes (single definitions): a chain's copies of them are part of the choice;
    // `keys`, the pair of a compare a chain may branch on: two loaded values that the function
    // compares for equality and strictly
    let constant_compare = |f: &Func, i: &Inst| matches!(i, Inst::ICmpI(..)) || matches!(i, Inst::ICmp(_, _, _, a, b) if [a, b].iter().any(|v| counts(f).2.get(v.0 as usize) == Some(&true)));
    let chain_nv = if chain { nv } else { 0 };
    let (mut outcome, mut keys, mut loaded) = (vec![false; chain_nv], vec![None; chain_nv], vec![false; chain_nv]);
    if chain {
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] { continue; }
            for i in b.insts {
                match *i {
                    Inst::Load(_, d, ..) | Inst::LoadX(_, d, ..) => loaded[d.0 as usize] = cdef[d.0 as usize] == 1,
                    Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) => outcome[d.0 as usize] = cdef[d.0 as usize] == 1,
                    _ => {}
                }
            }
        }
        for (d, p, _) in comparisons {
            if outcome[d.0 as usize] && loaded[p.0 as usize] && loaded[p.1 as usize] && compared[&p] == 3 {
                keys[d.0 as usize] = Some(p);
            }
        }
    }
    // compares and selects only: the arms of a value choice (an Ordering), not general arithmetic
    // (speculating sums cost iterator loops more instructions than their branches: iter_chain +27%);
    // one cheap sum alone is judged below
    // A float negation too: `if x < 0.0 { -x } else { x }` (box3d's scalar abs_v: -0.0 and NaN keep
    // their sign, so no fabs) is fcmp + fneg + fcsel, not a branch around one fneg per lane
    // (rustc's arm64 test_bounds_triangle_overlap has no such branches)
    let speculatable = |i: &Inst| matches!(i, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Sel(..) | Inst::FUnary(FUn::Neg, ..));
    // an arm: (speculated temporaries, copies (dest, source or constant), join) when block x is
    // cheap temporaries (single-def, read only in x) then copies / constants into its results and a
    // jump, entered only from the branch (with chains, an arm of copies alone may have other
    // predecessors: it stays for them)
    let arm = |f: &Func, npred: &[u32], x: u32, chain: bool| -> Option<(Vec<Inst>, Vec<(VReg, ArmSrc)>, u32)> {
        let max_arm = MAX_MOVS + if chain { MAX_CHAIN } else { MAX_SPEC };
        let b = f.blocks.at(x as usize);
        let shared = chain && npred[x as usize] > 1;
        if (npred[x as usize] != 1 && !shared) || b.insts.len() > max_arm {
            return None;
        }
        let j = match b.term {
            Term::Jump(j) if j != x => j,
            _ => return None,
        };
        // a block an earlier conversion rewrote holds its fresh temporaries (vregs made after the
        // def / use counts): no counts to judge it by, so it is no arm this time (ndef[d] was out
        // of bounds: O3 panic compiling wasm::Fx::expr under counted frequencies)
        let mut local_uses: Vec<(VReg, u32)> = Vec::new();
        for i in b.insts {
            let (mut new_use, mut new_def) = (false, false);
            i.for_uses_defs(&f.ops, |u| {
                new_use |= u.0 as usize >= nv;
                match local_uses.iter_mut().find(|e| e.0 == u) {
                    Some(e) => e.1 += 1,
                    None => local_uses.push((u, 1)),
                }
            }, |d| new_def |= d.0 as usize >= nv);
            if new_use || new_def { return None; }
        }
        let mut spec = Vec::new();
        let mut mv = Vec::new();
        // copies into the arm's own temporaries, followed to their sources: (temporary, source)
        let mut forwarded: Vec<(VReg, VReg)> = Vec::new();
        for (k, i) in b.insts.iter().enumerate() {
            let followed;
            let i = if forwarded.is_empty() {
                i
            } else {
                // (a forwarded temporary has one definition, the copy: only reads of it change)
                let mut x = i.clone();
                x.own_vregs_mut(|v| *v = forwarded.iter().find(|e| e.0 == *v).map_or(*v, |e| e.1));
                followed = x;
                &followed
            };
            // Every admissible arm instruction has one destination.
            let d = match *i {
                Inst::Mov(d, _) | Inst::Iconst(d, _) | Inst::Sel(d, ..) | Inst::Load(_, d, ..)
                | Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FUnary(FUn::Neg, _, d, _) => d,
                Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..) if !chain && cheap_int(i) => d,
                _ => return None,
            };
            let temp = local_uses.iter().find(|e| e.0 == d).is_some_and(|e| {
                let (ndef, nuse) = if chain { (&cdef, &cuse) } else { let c = counts(f); (&c.0, &c.1) };
                ndef[d.0 as usize] == 1 && e.1 == nuse[d.0 as usize]
            });
            if chain {
                if let Inst::Mov(d, s) = *i {
                    if matches!(f.cls(d), Cls::I | Cls::F32 | Cls::F64) {
                        let reads = |u: &Inst| { let mut r = false; for_uses(&f.ops, u, |v| r |= v == d); r };
                        // a source a later instruction writes would change under the reader
                        let kept = !b.insts[k + 1..].iter().any(|u| { let mut w = false; for_defs(&f.ops, u, |v| w |= v == s); w });
                        if temp && kept && b.insts[..k].iter().all(|u| !reads(u)) {
                            forwarded.push((d, s));
                        } else if d != s {
                            mv.push((d, ArmSrc::V(s)));
                        }
                        continue;
                    }
                }
            }
            match i {
                _ if temp && (speculatable(i) || cheap_int(i)) && mv.is_empty() => spec.push(i.clone()),
                Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..) if mv.is_empty() => mv.push((*d, ArmSrc::I(i.clone()))),
                Inst::Load(..) if chain && temp && mv.is_empty() => spec.push(i.clone()),
                Inst::Iconst(..) if temp && mv.is_empty() => spec.push(i.clone()),
                Inst::Mov(d, s) if d != s && matches!(f.cls(*d), Cls::I | Cls::F32 | Cls::F64) => mv.push((*d, ArmSrc::V(*s))),
                Inst::Iconst(d, k) if f.cls(*d) == Cls::I => mv.push((*d, ArmSrc::K(*k))),
                // a result computed by a select / compare (the phi machinery's boolean shadow):
                // speculated into a fresh temporary, then copied (Spec)
                Inst::Sel(d, ..) | Inst::ICmp(_, _, d, _, _) | Inst::ICmpI(_, _, d, _, _) if f.cls(*d) == Cls::I && { let mut clean = true; for_uses(&f.ops, i, |u| clean &= !mv.iter().any(|(md, _)| *md == u)); clean } => mv.push((*d, ArmSrc::I(i.clone()))),
                _ => return None,
            }
        }
        if spec.len() > if chain { MAX_CHAIN } else { MAX_SPEC } || mv.len() > MAX_MOVS || (!spec_on && (!spec.is_empty() || mv.iter().any(|(_, s)| !matches!(s, ArmSrc::V(_))))) {
            return None;
        }
        // a shared arm stays: its loads would run twice on the ways that still enter it
        if shared && spec.iter().any(|i| matches!(i, Inst::Load(..))) {
            return None;
        }
        Some((spec, mv, j))
    };
    // the narrow rules' predecessor counts: an arm taken stays counted out, a join keeps its own
    let mut narrow_pred = npred.clone();
    let (mut changed, mut chained_any) = (false, false);
    for bi in 0..n {
        if !reach[bi] {
            continue;
        }
        let (c, t, e) = match f.blocks[bi].term {
            Term::Branch(c, t, e) if t != e && t as usize != bi && e as usize != bi => (c, t, e),
            _ => continue,
        };
        let shape = |chain: bool| {
            let counts = if chain { &npred } else { &narrow_pred };
            match (arm(f, counts, t, chain), arm(f, counts, e, chain)) {
                (Some((st, mt, jt)), Some((se, me, je))) if jt == je => Some((st, mt, se, me, jt)),
                (Some((st, mt, jt)), _) if jt == e => Some((st, mt, Vec::new(), Vec::new(), e)),
                (_, Some((se, me, je))) if je == t => Some((Vec::new(), Vec::new(), se, me, t)),
                _ => None,
            }
        };
        // the chain rules: a branch on one key's compare whose arms order another pair, and no
        // constant compare moved
        let wide = keys.get(c.0 as usize).copied().flatten().and_then(|key| {
            shape(true).filter(|(st, mt, se, me, _)| {
                let computed = || st.iter().chain(se.iter()).chain(mt.iter().chain(me.iter()).filter_map(|(_, s)| if let ArmSrc::I(i) = s { Some(i) } else { None }));
                !computed().any(|i| constant_compare(f, i)) && computed().any(|i| matches!(*i, Inst::ICmp(Cond::Lt | Cond::Gt, _, _, a, b) if pair(a, b) != key))
            })
        });
        let chain = wide.is_some();
        if !chain && !first {
            continue;
        }
        let Some((st, mt0, se, me0, j)) = wide.or_else(|| shape(false)) else { continue };
        if mt0.is_empty() && me0.is_empty() {
            continue;
        }
        let konst = |m: &Vec<(VReg, ArmSrc)>| m.iter().filter(|(_, s)| !matches!(s, ArmSrc::V(_))).count();
        // speculation only for a choice between constants and compare outcomes (an Ordering-like
        // value): an arm that also copies values keeps its branch (iterator loops: position / any /
        // count arms speculated cost iter_chain +26% instructions)
        let speculated = !st.is_empty() || !se.is_empty() || konst(&mt0) + konst(&me0) > 0;
        let loads = st.iter().chain(se.iter()).filter(|i| matches!(i, Inst::Load(..))).count();
        // a copied value must be computed in an arm (not loaded there) or be a compare outcome
        if speculated && mt0.iter().chain(me0.iter()).any(|(_, s)| matches!(s, ArmSrc::V(v) if !(chain && outcome.get(v.0 as usize) == Some(&true)) && !st.iter().chain(se.iter()).any(|i| { let mut d = false; if !matches!(i, Inst::Load(..)) { for_defs(&f.ops, i, |x| d |= x == *v) }; d }))) {
            continue;
        }
        // integer arithmetic runs on both ways only as the one operation of a one-armed branch
        // that sets one value (`if a > b { n += 1 }`): longer sums cost more than their branch
        let computed = || st.iter().chain(se.iter()).chain(mt0.iter().chain(me0.iter()).filter_map(|(_, s)| if let ArmSrc::I(i) = s { Some(i) } else { None }));
        let sum = computed().any(cheap_int);
        if sum && (computed().count() != 1 || mt0.len() + me0.len() != 1 || crate::stats::opt_env_off("-ifarith")) {
            continue;
        }
        // a chain of compares, selects and loads has the larger budget
        let chained = chain && st.iter().chain(se.iter()).all(|i| matches!(i, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Sel(..) | Inst::FUnary(FUn::Neg, ..) | Inst::Load(..) | Inst::Iconst(..)));
        if st.len() + se.len() + konst(&mt0) + konst(&me0) > if chained { MAX_CHAIN } else { MAX_SPEC } || loads > MAX_LOADS {
            continue;
        }
        let as_movs = |m: &Vec<(VReg, ArmSrc)>| -> Vec<(VReg, VReg)> { m.iter().map(|(d, s)| (*d, if let ArmSrc::V(v) = s { *v } else { *d })).collect() };
        let (mt, me) = (as_movs(&mt0), as_movs(&me0));
        // destinations, each once per arm; sources and the condition are not among them
        let mut dests: Vec<VReg> = Vec::new();
        let mut ok = true;
        for arm_movs in [&mt, &me] {
            for (k, (d, _)) in arm_movs.iter().enumerate() {
                if arm_movs[..k].iter().any(|x| x.0 == *d) {
                    ok = false;
                }
                if !dests.contains(d) {
                    dests.push(*d);
                }
            }
        }
        if !ok || dests.contains(&c) || mt0.iter().chain(me0.iter()).any(|(_, s)| match s { ArmSrc::V(v) => dests.contains(v), ArmSrc::I(_) if sum => false, ArmSrc::I(i) => { let mut r = false; for_uses(&f.ops, i, |u| r |= dests.contains(&u)); r } ArmSrc::K(_) => false }) {
            continue;
        }
        // a choice the join then branches on stays a branch: the branch can be threaded to
        // its known outcome on each arm (an Option's Some / None test after a select would
        // turn a threadable branch into a select plus a test). Threadable means computed from
        // the choice and constants by what thread_known evaluates (integer moves, arithmetic,
        // compares): a branch on a distance computed from a `min` of two loaded coordinates
        // and a point (a float compare) cannot be threaded, and the `min` stayed a branch that
        // mispredicts half the time (painted slicing's nearest-segment walk: its bounding-box
        // test, `a.y.min(b.y)`, once per segment; rustc's code has a csel). Nor can a sum's: its
        // arm knows no constant (one it knew would have folded the sum)
        if !sum {
            let mut taint = dests.clone();
            let mut seen = Vec::new();
            let mut at = j;
            let mut feeds_branch = false;
            loop {
                if seen.contains(&at) {
                    break;
                }
                seen.push(at);
                for i in f.blocks.insts(at as usize) {
                    if !matches!(i, Inst::Mov(..) | Inst::IBinI(..) | Inst::IBin(..) | Inst::ICmpI(..) | Inst::ICmp(..) | Inst::Conv(Conv::IntToInt(_), ..)) { continue; }
                    let (mut hit, mut others) = (false, [None; 2]);
                    for_uses(&f.ops, i, |u| if taint.contains(&u) { hit = true } else { others[others[0].is_some() as usize] = Some(u) });
                    if hit && others.iter().flatten().all(|u| counts(f).2.get(u.0 as usize) == Some(&true)) {
                        for_defs(&f.ops, i, |d| taint.push(d));
                    }
                }
                match f.blocks[at as usize].term {
                    Term::Jump(next) => at = next,
                    Term::Branch(jc, ..) => {
                        feeds_branch = taint.contains(&jc);
                        break;
                    }
                    _ => break,
                }
            }
            if feeds_branch {
                continue;
            }
        }
        // a load runs on both ways now: its base must be there before the arms, and the bytes
        // readable on either
        if loads > 0 {
            let in_arm = |v: VReg| dests.contains(&v) || st.iter().chain(se.iter()).any(|i| { let mut d = false; for_defs(&f.ops, i, |x| d |= x == v); d });
            let safe = st.iter().chain(se.iter()).all(|i| match *i {
                Inst::Load(m, _, base, off) => !in_arm(base) && readable_at(f, bi, j as usize, base, off as i64, mem_size(m) as i64),
                _ => true,
            });
            if !safe {
                continue;
            }
        }
        counts(f);
        // a shared arm stays for its other predecessors: its temporaries get new names here
        let (mut st, mut se, mut mt0, mut me0) = (st, se, mt0, me0);
        for (x, spec, movs) in [(t, &mut st, &mut mt0), (e, &mut se, &mut me0)] {
            if x == j || npred[x as usize] < 2 {
                continue;
            }
            let mut names: Vec<(VReg, VReg)> = Vec::new();
            let renamed = |i: &mut Inst, names: &[(VReg, VReg)]| i.own_vregs_mut(|v| *v = names.iter().find(|n| n.0 == *v).map_or(*v, |n| n.1));
            for i in spec.iter_mut() {
                renamed(i, &names);
                let mut def = None;
                for_defs(&f.ops, i, |d| def = Some(d));
                if let Some(d) = def {
                    let new = f.vreg(f.cls(d));
                    names.push((d, new));
                    renamed(i, &names);
                }
            }
            for (_, source) in movs.iter_mut() {
                match source {
                    ArmSrc::V(v) => *v = names.iter().find(|n| n.0 == *v).map_or(*v, |n| n.1),
                    ArmSrc::I(i) => renamed(i, &names),
                    ArmSrc::K(_) => {}
                }
            }
        }
        let pos = f.blocks.term_pos(bi);
        // the speculated temporaries run here, both arms' (they only define arm-local values);
        // an arm's constant goes through a fresh temporary
        let (mut mt, mut me) = (as_movs(&mt0), as_movs(&me0));
        for i in st.iter().chain(se.iter()) {
            f.blocks.at_mut(bi).push(i.clone(), pos);
            // (an offset is in bounds only where the arm ran)
            if let Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..) = *i { f.vregs[d.0 as usize].clear(NONNULL); }
        }
        for (src, dst) in [(&mt0, &mut mt), (&me0, &mut me)] {
            for (k, (d, s2)) in src.iter().enumerate() {
                let hoisted = match s2 {
                    ArmSrc::V(_) => continue,
                    ArmSrc::K(kv) => {
                        let tmp = f.vreg(f.cls(*d));
                        (Inst::Iconst(tmp, *kv), tmp)
                    }
                    ArmSrc::I(i) => {
                        let tmp = f.vreg(f.cls(*d));
                        let i2 = match i.clone() {
                            Inst::Sel(_, c2, a2, b2) => Inst::Sel(tmp, c2, a2, b2),
                            Inst::ICmp(cc, sg, _, a2, b2) => Inst::ICmp(cc, sg, tmp, a2, b2),
                            Inst::ICmpI(cc, sg, _, a2, k2) => Inst::ICmpI(cc, sg, tmp, a2, k2),
                            Inst::IBin(op, it, _, a2, b2) => Inst::IBin(op, it, tmp, a2, b2),
                            Inst::IBinI(op, it, _, a2, k2) => Inst::IBinI(op, it, tmp, a2, k2),
                            other => other,
                        };
                        (i2, tmp)
                    }
                };
                f.blocks.at_mut(bi).push(hoisted.0, pos);
                dst[k] = (*d, hoisted.1);
            }
        }
        for d in dests {
            let a = mt.iter().find(|x| x.0 == d).map_or(d, |x| x.1);
            let b = me.iter().find(|x| x.0 == d).map_or(d, |x| x.1);
            // the same value on both paths: a plain copy (none if it is d's own)
            let i = if a == b { Inst::Mov(d, a) } else { Inst::Sel(d, c, a, b) };
            if a == d && b == d {
                continue;
            }
            f.blocks.at_mut(bi).push(i, pos);
        }
        f.blocks[bi].term = Term::Jump(j);
        // the edges to both ways are one edge to the join; an arm nothing else enters is dead
        npred[t as usize] = npred[t as usize].saturating_sub(1);
        npred[e as usize] = npred[e as usize].saturating_sub(1);
        npred[j as usize] += 1;
        for x in [t, e] {
            if x != j && npred[x as usize] == 0 {
                npred[j as usize] = npred[j as usize].saturating_sub(1);
            }
        }
        narrow_pred[t as usize] = 0;
        narrow_pred[e as usize] = narrow_pred[e as usize].saturating_sub(1);
        changed = true;
        chained_any |= chain;
    }
    // The following merge needs exactly these counts. A conversion
    // can orphan an entire arm, invalidating both reach and counts.
    if !changed { *edges = Some((reach, npred)); }
    (changed, chained_any)
}

/// A compare's outcome over a select tree (simplify's select-tree fold): a leaf (Ok: constant 0 / 1,
/// Err: a 0 / 1 value or its negation) or a select on a condition.
#[derive(Clone, Copy, PartialEq)]
enum OTree {
    L(Result<i64, (VReg, bool)>),
    /// the condition and both arms, as indices of their nodes
    N(VReg, u8, u8),
}

/// The most nodes a tree of four select levels has.
const OTREE_NODES: usize = (1 << 5) - 1;

const _: () = assert!(size_of::<OTree>() <= 24 && !std::mem::needs_drop::<OTree>());

/// The outcome tree of `v`, `depth` levels at most (`partial_cmp` of floats is three); equal
/// subtrees collapse. Equal nodes share one entry of `tree`, so equal trees have equal indices.
fn otree(v: VReg, depth: u32, sel_def: &DefTab<(VReg, VReg, VReg)>, ndef: &[u32], leaf: &dyn Fn(VReg) -> Option<Result<i64, (VReg, bool)>>, tree: &mut Vec<OTree>) -> Option<u8> {
    let node = if let Some(l) = leaf(v) {
        OTree::L(l)
    } else {
        if depth == 0 {
            return None;
        }
        let (c, a, b) = sel_def.get(v).filter(|_| ndef[v.0 as usize] == 1)?;
        let (ta, tb) = (otree(a, depth - 1, sel_def, ndef, leaf, tree)?, otree(b, depth - 1, sel_def, ndef, leaf, tree)?);
        if ta == tb {
            return Some(ta);
        }
        OTree::N(c, ta, tb)
    };
    let at = tree.iter().position(|n| *n == node).unwrap_or_else(|| {
        tree.push(node);
        tree.len() - 1
    });
    Some(at as u8)
}

/// Adds the instructions that compute node `t`, a shared one again at each place, and gives their result.
fn emit_otree(f: &mut Func, insts: &mut Vec<Inst>, tree: &[OTree], t: u8) -> VReg {
    let d = f.vreg(Cls::I);
    let i = match tree[t as usize] {
        OTree::L(Ok(kv)) => Inst::Iconst(d, kv),
        OTree::L(Err((v, false))) => Inst::Mov(d, v),
        OTree::L(Err((v, true))) => Inst::IBinI(IOp::Xor, U64, d, v, 1),
        OTree::N(c, a, b) => {
            let (ta, tb) = (emit_otree(f, insts, tree, a), emit_otree(f, insts, tree, b));
            Inst::Sel(d, c, ta, tb)
        }
    };
    insts.push(i);
    d
}

/// A branch on a select of constants and compare outcomes (`c ? k : x`, what if-conversion of a
/// callee's `Ordering` / `Option<Ordering>` leaves once the caller tests it) branches on c, then
/// on the chosen arm (LLVM JumpThreading's select unfolding): the arms' compares become branches
/// edge facts and threading can decide (`a < b` re-tested on the other path). The select must be
/// read only by the branch; a constant arm goes straight to its target.
pub fn unfold_branch_selects(f: &mut Func) -> bool {
    // a branch on a select made in its own block
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(v, t, e) if t != e && b.insts.iter().any(|i| matches!(i, Inst::Sel(d, ..) if *d == v)))) {
        return false;
    }
    let nv = f.vregs.len();
    let (mut ndef, mut nuse) = (vec![0u32; nv], vec![0u32; nv]);
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    // single definitions: 0 = other, 1 = compare outcome, 2 = constant (value in kv)
    let mut kind = vec![0u8; nv];
    let mut kv = vec![0i64; nv];
    let mut sel: Vec<Option<(usize, VReg, VReg, VReg)>> = vec![None; nv];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
            i.for_uses_defs(&f.ops, |u| nuse[u.0 as usize] += 1, |d| ndef[d.0 as usize] += 1);
            match *i {
                Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) => kind[d.0 as usize] = 1,
                Inst::Iconst(d, k) => {
                    kind[d.0 as usize] = 2;
                    kv[d.0 as usize] = k;
                }
                Inst::Sel(d, c, a, x) if f.cls(d) == Cls::I => sel[d.0 as usize] = Some((bi, c, a, x)),
                _ => {}
            }
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in tu.drain(..) {
            nuse[u.0 as usize] += 1;
        }
    }
    let reach = reachable(f);
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        if !reach.get(bi).copied().unwrap_or(false) {
            continue;
        }
        let (v, t, e) = match f.blocks[bi].term {
            Term::Branch(v, t, e) if t != e => (v, t, e),
            _ => continue,
        };
        let Some((sb, c, a, x)) = sel[v.0 as usize] else { continue };
        let ok = |w: VReg| ndef[w.0 as usize] == 1 && kind[w.0 as usize] != 0;
        if sb != bi || ndef[v.0 as usize] != 1 || nuse[v.0 as usize] != 1 || ndef[c.0 as usize] != 1 || !ok(a) || !ok(x) {
            continue;
        }
        let pos = f.blocks.term_pos(bi);
        let target = |f: &mut Func, w: VReg| -> u32 {
            if kind[w.0 as usize] == 2 {
                return if kv[w.0 as usize] != 0 { t } else { e };
            }
            let nb = f.block();
            f.blocks[nb as usize].term = Term::Branch(w, t, e);
            f.blocks.set_term_pos(nb as usize, pos);
            nb
        };
        let ta = target(f, a);
        let tx = target(f, x);
        f.blocks[bi].term = Term::Branch(c, ta, tx);
        changed = true;
    }
    changed
}

/// A branch whose two arms assign the same value on one of its edges: with `c` testing a compare
/// outcome r (or a copy or integer conversion of it) against 0, the zero edge's block `d = 0` and
/// the other's `d = s`, s another copy of r, agree where r is 0. The zero edge goes to the copy
/// (`if x as i8 == 0 { Equal } else { x }`, an inlined `Ordering` match; the branch goes).
pub fn fold_equal_arms(f: &mut Func) -> bool {
    // Track a copy chain backwards. Searching only the prefix before
    // each definition keeps the walk linear even with redefinitions.
    fn origin(ops: &OpPool, mut insts: &[Inst], mut v: VReg) -> Option<usize> {
        loop {
            let k = last_definition(ops, insts, v)?;
            match insts[k] {
                Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) => return Some(k),
                Inst::Mov(_, s) | Inst::Conv(Conv::IntToInt(_), _, s) => v = s,
                _ => return None,
            }
            insts = &insts[..k];
        }
    }
    let mut changed = false;
    for p in 0..f.blocks.len() {
        let Term::Branch(c, t, e) = f.blocks[p].term else { continue };
        if t == e {
            continue;
        }
        // an arm `d = 0` / `d = s` ending in a jump
        let arm = |b: u32| match (&f.blocks.insts(b as usize)[..], &f.blocks[b as usize].term) {
            ([Inst::Iconst(d, 0)], Term::Jump(j)) => Some((*d, None, *j)),
            ([Inst::Mov(d, s)], Term::Jump(j)) => Some((*d, Some(*s), *j)),
            _ => None,
        };
        let (Some((dt, st, jt)), Some((de, se, je))) = (arm(t), arm(e)) else { continue };
        if jt != je || dt != de { continue; }
        let insts = f.blocks.insts(p);
        let Some(k) = last_definition(&f.ops, insts, c) else { continue };
        let Inst::ICmpI(cc, _, _, y, 0) = insts[k] else { continue };
        let (s, to) = match (cc, st, se) {
            (Cond::Eq, None, Some(s)) => (s, e),
            (Cond::Ne, Some(s), None) => (s, t),
            _ => continue,
        };
        let Some(r) = origin(&f.ops, &insts[..k], y) else { continue };
        if origin(&f.ops, insts, s) == Some(r) {
            f.blocks[p].term = Term::Jump(to);
            changed = true;
        }
    }
    changed
}

/// A join that starts with a select on a value every predecessor sets to a constant (an inlined
/// callee's found / not-found flag): each predecessor makes its own choice, `d = a` or `d = b`,
/// and the join's select goes. No block is copied and no instruction added to any path.
pub fn sink_phi_selects(f: &mut Func) -> bool {
    phi_selects(f, None)
}

/// `sink_phi_selects`, over the reachable blocks when the caller holds them.
fn phi_selects(f: &mut Func, reach: Option<&[bool]>) -> bool {
    let n = f.blocks.len();
    if !f.blocks.iter().skip(1).any(|b| matches!(b.insts.first(), Some(Inst::Sel(..)))) {
        return false;
    }
    let owned;
    let reach = if let Some(r) = reach { r } else { owned = reachable(f); &owned };
    let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (bi, b) in f.blocks.iter().enumerate() {
        if reach[bi] {
            for t in b.term.succs(&f.ops) {
                if matches!(f.blocks.insts(t as usize).first(), Some(Inst::Sel(..))) {
                    preds[t as usize].push(bi as u32);
                }
            }
        }
    }
    let joins: Vec<_> = (1..n).filter(|&j| reach[j] && preds[j].len() >= 2
        && preds[j].iter().all(|&p| p as usize != j && matches!(f.blocks[p as usize].term, Term::Jump(_)))).collect();
    if joins.is_empty() { return false; }
    // vregs every definition of which is the same integer constant (one definition, or one per
    // path that builds the same flag): Ok(None) no definition seen, Err: not such a vreg
    let mut seen: Vec<Result<Option<i64>, ()>> = vec![Ok(None); f.vregs.len()];
    for p in &f.params {
        seen[p.vreg.0 as usize] = Err(());
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| {
                let e = &mut seen[d.0 as usize];
                *e = match (i, *e) {
                    (&Inst::Iconst(_, k), Ok(None)) => Ok(Some(k)),
                    (&Inst::Iconst(_, k), Ok(Some(w))) if w == k => Ok(Some(k)),
                    _ => Err(()),
                };
            });
        }
    }
    let mut changed = false;
    for j in joins {
        let Some(&Inst::Sel(d, c, a, b)) = f.blocks.insts(j).first() else { continue };
        // c at each predecessor's end: its last definition there
        let choice: Option<Vec<VReg>> = preds[j]
            .iter()
            .map(|&p| {
                let insts = f.blocks.insts(p as usize);
                let k = match insts[last_definition(&f.ops, insts, c)?] {
                    Inst::Iconst(_, k) => k,
                    Inst::Mov(_, s) => seen[s.0 as usize].ok().flatten()?,
                    _ => return None,
                };
                Some(if k != 0 { a } else { b })
            })
            .collect();
        let Some(choice) = choice else { continue };
        for (&p, from) in preds[j].iter().zip(choice) {
            if from != d {
                let mut blk = f.blocks.at_mut(p as usize);
                blk.push(Inst::Mov(d, from), blk.term_pos());
            }
        }
        f.blocks.at_mut(j).remove(0);
        changed = true;
    }
    changed
}

pub fn merge_blocks(f: &mut Func) -> bool {
    merge_blocks_with_edges(f, None).0
}

fn merge_blocks_with_edges(f: &mut Func, edges: Option<(Vec<bool>, Vec<u32>)>) -> (bool, Option<Vec<bool>>) {
    let n = f.blocks.len();
    if n <= 1 || !f.blocks.headers().iter().enumerate().any(|(bi, b)| matches!(b.term, Term::Jump(t) if t as usize != bi)) {
        return (false, edges.map(|(reach, _)| reach));
    }
    let (mut reach, mut preds) = edges.unwrap_or_else(|| reachable_pred_counts(f));
    preds[0] += 1; // entry
    let mut changed = false;
    for bi in 0..n {
        if !reach[bi] {
            continue;
        }
        loop {
            let t = match f.blocks[bi].term {
                Term::Jump(t) if t as usize != bi && preds[t as usize] == 1 => t as usize,
                _ => break,
            };
            f.blocks.append(bi, t);
            f.blocks[bi].term = std::mem::replace(&mut f.blocks[t].term, Term::Unreachable);
            f.blocks.set_term_pos(bi, f.blocks.term_pos(t));
            f.blocks.set_term_pos(t, 0);
            f.blocks.set_count(t, -1.0);
            preds[t] = 0;
            reach[t] = false;
            changed = true;
        }
    }
    (changed, Some(reach))
}

// Count incoming edges while discovering reachable blocks. Neither
// if-conversion nor block merging counts edges from unreachable blocks.
fn reachable_pred_counts(f: &Func) -> (Vec<bool>, Vec<u32>) {
    let mut reach = vec![false; f.blocks.len()];
    let mut preds = vec![0u32; f.blocks.len()];
    let mut stack = Vec::new();
    if !reach.is_empty() {
        reach[0] = true;
        stack.push(0usize);
    }
    while let Some(b) = stack.pop() {
        f.blocks[b].term.for_succs(&f.ops, |t| {
            let t = t as usize;
            preds[t] += 1;
            if !reach[t] {
                reach[t] = true;
                stack.push(t);
            }
        });
    }
    (reach, preds)
}

/// Blocks belonging to any directed cycle (natural or irreducible loop):
/// either an SCC of size >= 2 or a self-loop `b -> b`.
fn in_scc_cycle(f: &Func, reach: &[bool]) -> Vec<bool> {
    let nb = f.blocks.len();
    let mut in_cyc = vec![false; nb];
    let mut index = vec![u32::MAX; nb];
    let mut low = vec![0u32; nb];
    let mut on_stack = vec![false; nb];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut next_idx = 0u32;
    let mut dfs = Vec::new();
    for start in 0..nb {
        if !reach[start] || index[start] != u32::MAX {
            continue;
        }
        index[start] = next_idx;
        low[start] = next_idx;
        next_idx += 1;
        on_stack[start] = true;
        tarjan_stack.push(start);
        dfs.push((start, f.blocks[start].term.succs(&f.ops)));
        while let Some((v, succs)) = dfs.last_mut() {
            let v = *v;
            if let Some(w) = succs.next() {
                let w = w as usize;
                if w == v {
                    in_cyc[v] = true;
                }
                if !reach[w] {
                    continue;
                }
                if index[w] == u32::MAX {
                    index[w] = next_idx;
                    low[w] = next_idx;
                    next_idx += 1;
                    on_stack[w] = true;
                    tarjan_stack.push(w);
                    dfs.push((w, f.blocks[w].term.succs(&f.ops)));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                let lv = low[v];
                let iv = index[v];
                dfs.pop();
                if let Some((parent, _)) = dfs.last() {
                    low[*parent] = low[*parent].min(lv);
                }
                if lv == iv {
                    let pos = tarjan_stack.iter().rposition(|&w| w == v).unwrap();
                    let cyc = tarjan_stack.len() - pos >= 2;
                    for &w in &tarjan_stack[pos..] {
                        on_stack[w] = false;
                        if cyc {
                            in_cyc[w] = true;
                        }
                    }
                    tarjan_stack.truncate(pos);
                }
            }
        }
    }
    in_cyc
}

/// Moves single-use constant definitions next to their use in the same block, so
/// constants do not occupy registers across long expressions.
pub fn sink_consts(f: &mut Func) {
    if !any_inst(f, |i| matches!(i, Inst::Fconst(..) | Inst::Iconst(..) | Inst::Addr(..)
        | Inst::FnAddr(..) | Inst::SlotAddr(..) | Inst::INot(..))) { return; }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    let mut uses = Vec::new();
    // whether a constant or a slot address moved: the counts above no longer hold
    let mut moved = false;
    // constants used only on a cold path (a panic: a block ending in Unreachable, or the
    // invoke of a panic call in a function with cleanups) or in depth-0 exit blocks move there
    let nb = f.blocks.len();
    let sink_exit = !crate::stats::opt_env_off("-sinkexit");
    let reach = if nb > 1 { reachable(f) } else { Vec::new() };
    let cold = if nb > 1 { crate::dom::cold_blocks(f, &reach) } else { Vec::new() };
    let any_cold = cold.contains(&true);
    let has_back_edge = nb > 1 && sink_exit && f.blocks.iter().enumerate().any(|(bi, b)| reach[bi] && b.term.succs(&f.ops).any(|t| t as usize <= bi));
    let depth = if has_back_edge { crate::regalloc::loop_depths(f, &reach) } else { Vec::new() };
    let in_cycle = if has_back_edge { in_scc_cycle(f, &reach) } else { Vec::new() };
    let is_depth0 = |bi: usize| sink_exit && (!has_back_edge || depth[bi] == 0 && !in_cycle[bi]);
    let has_loop_or_call = nb > 1
        && sink_exit
        && (depth.iter().any(|&d| d > 0)
            || f.blocks.iter().enumerate().any(|(bi, b)| reach[bi] && !cold[bi] && b.may_have(op::CALL) && b.insts.iter().any(|i| matches!(i, any_call!()))));
    let do_cross = nb > 1 && (any_cold || has_loop_or_call);
    let mut use_block = vec![u32::MAX; if do_cross { nv } else { 0 }]; // u32::MAX-1: several blocks
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut note = |u: VReg| {
            nuse[u.0 as usize] += 1;
            if !do_cross { return; }
            let ub = &mut use_block[u.0 as usize];
            if *ub == u32::MAX { *ub = bi as u32; }
            else if *ub != bi as u32 { *ub = u32::MAX - 1; }
        };
        for i in b.insts {
            i.for_uses_defs(&f.ops, &mut note, |d| ndef[d.0 as usize] += 1);
        }
        b.term.for_uses(&f.ops, note);
    }
    // Rule 1: single-use-block sinking (move, zero duplication) into cold or depth-0 non-cycle blocks.
    for bi in 0..if do_cross { nb } else { 0 } {
        let mut k = 0;
        while k < f.blocks.insts(bi).len() {
            let d = match &f.blocks.insts(bi)[k] {
                Inst::Fconst(d, _, _) | Inst::Iconst(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) if ndef[d.0 as usize] == 1 => *d,
                _ => {
                    k += 1;
                    continue;
                }
            };
            let ub = use_block[d.0 as usize];
            if ub < nb as u32 && ub != bi as u32 && (cold[ub as usize] || (reach[ub as usize] && is_depth0(ub as usize))) {
                // Moving a definition between blocks leaves both counts intact.
                let p = f.blocks.pos(bi).at(k);
                let i = f.blocks.at_mut(bi).remove(k);
                f.blocks.at_mut(ub as usize).insert(0, i, p);
            } else {
                k += 1;
            }
        }
    }
    // Rule 2: used in several blocks (2..=8), all cold or (when function has a loop/non-cold call)
    // depth-0 return exits: clone into each under a fresh vreg.
    let mut several: Vec<(VReg, usize, usize)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate().take(if do_cross { nb } else { 0 }) {
        for (j, i) in b.insts.iter().enumerate() {
            if let Inst::Fconst(d, _, _) | Inst::Iconst(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) = i {
                if ndef[d.0 as usize] == 1 && use_block[d.0 as usize] == u32::MAX - 1 {
                    several.push((*d, bi, j));
                }
            }
        }
    }
    if !several.is_empty() {
        let mut at = vec![u32::MAX; nv];
        for (k, (d, _, _)) in several.iter().enumerate() {
            at[d.0 as usize] = k as u32;
        }
        // per candidate: its use blocks (None once one is not eligible)
        let mut ubs: Vec<Option<Vec<u32>>> = vec![Some(Vec::new()); several.len()];
        for (bi, b) in f.blocks.iter().enumerate() {
            let ok_block = cold[bi] || (has_loop_or_call && reach[bi] && is_depth0(bi) && matches!(b.term, any_ret!()));
            let mut note = |u: VReg| {
                let k = at[u.0 as usize];
                if k != u32::MAX {
                    let e = &mut ubs[k as usize];
                    match e {
                        Some(v) if ok_block => {
                            if v.last() != Some(&(bi as u32)) {
                                v.push(bi as u32);
                            }
                        }
                        _ => *e = None,
                    }
                }
            };
            for i in b.insts {
                for_uses(&f.ops, i, &mut note);
            }
            b.term.for_uses(&f.ops, note);
        }
        // last first: removing a definition leaves the indices of the earlier ones as they are;
        // no copy goes into a block holding a candidate (nor into the constant's own block)
        let mut holds = vec![false; nb];
        for &(_, bi, _) in &several {
            holds[bi] = true;
        }
        for (k, &(d, bi, j)) in several.iter().enumerate().rev() {
            let Some(blocks) = ubs[k].take() else { continue };
            if blocks.len() < 2 || blocks.len() > 8 || blocks.iter().any(|&ub| holds[ub as usize]) {
                continue;
            }
            moved = true;
            let p = f.blocks.pos(bi).at(j);
            let i = f.blocks.at_mut(bi).remove(j);
            for ub in blocks {
                let nd = f.vreg(f.cls(d));
                let mut c = i.clone();
                c.vregs_mut(&mut f.ops, |v| *v = nd);
                let mut b = f.blocks.at_mut(ub as usize);
                for x in b.insts_mut().iter_mut() {
                    x.vregs_mut(&mut f.ops, |v| if *v == d { *v = nd });
                }
                b.term.vregs_mut(&mut f.ops, |v| if *v == d { *v = nd });
                b.insert(0, c, p);
            }
        }
    }
    // a stack slot's address used in other blocks is computed again where it is used (a
    // frame-pointer add): one long-lived register per escaping slot from the entry block
    // (SROA's write-back addresses, lowering's slots) spilled and reloaded otherwise
    let mut slot_of: Vec<u32> = Vec::new();
    let mut def_block = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !b.may_have(op::SLOT_ADDR) { continue; }
        for i in b.insts {
            if let Inst::SlotAddr(d, sl) = i {
                if ndef[d.0 as usize] == 1 {
                    if slot_of.is_empty() {
                        slot_of.resize(nv, u32::MAX);
                        def_block.resize(nv, u32::MAX);
                    }
                    slot_of[d.0 as usize] = *sl;
                    def_block[d.0 as usize] = bi as u32;
                }
            }
        }
    }
    if !slot_of.is_empty() {
        let mut still_used = vec![false; nv];
        let mut map: Vec<(VReg, VReg)> = Vec::new();
        let mut need: Vec<VReg> = Vec::new();
        for bi in 0..nb {
            map.clear();
            let mut k = 0;
            while k < f.blocks.insts(bi).len() {
                let mut rename = false;
                for_uses(&f.ops, &f.blocks.insts(bi)[k], |u| {
                    let v = u.0 as usize;
                    if v >= nv || slot_of[v] == u32::MAX { return; }
                    if def_block[v] == bi as u32 {
                        still_used[v] = true;
                    } else {
                        rename = true;
                        if !need.contains(&u) && !map.iter().any(|x| x.0 == u) { need.push(u); }
                    }
                });
                for u in need.drain(..) {
                    moved = true;
                    let nvr = f.vreg(Cls::I);
                    let p = f.blocks.pos(bi).at(k);
                    f.blocks.at_mut(bi).insert(k, Inst::SlotAddr(nvr, slot_of[u.0 as usize]), p);
                    k += 1;
                    map.push((u, nvr));
                }
                if rename {
                    f.blocks.inst_mut(bi, k).vregs_mut(&mut f.ops, |v| {
                        if let Some(x) = map.iter().find(|x| x.0 == *v) {
                            *v = x.1;
                        }
                    });
                }
                k += 1;
            }
            term_uses(&f.ops, &f.blocks[bi].term, &mut uses);
            for &u in &uses {
                if !slot_of.get(u.0 as usize).map_or(false, |x| *x != u32::MAX) {
                    continue;
                }
                if def_block[u.0 as usize] == bi as u32 {
                    still_used[u.0 as usize] = true;
                    continue;
                }
                let nvr = match map.iter().find(|x| x.0 == u) {
                    Some(x) => x.1,
                    None => {
                        moved = true;
                        let nvr = f.vreg(Cls::I);
                        let at = if matches!(f.blocks[bi].term, Term::Invoke(..)) && !f.blocks.insts(bi).is_empty() { f.blocks.insts(bi).len() - 1 } else { f.blocks.insts(bi).len() };
                        let p = f.blocks.term_pos(bi);
                        f.blocks.at_mut(bi).insert(at, Inst::SlotAddr(nvr, slot_of[u.0 as usize]), p);
                        map.push((u, nvr));
                        nvr
                    }
                };
                match &mut f.blocks[bi].term {
                    Term::Branch(c, _, _) if *c == u => *c = nvr,
                    t @ any_ret!() => t.vregs_mut(&mut f.ops, |v| {
                        if *v == u {
                            *v = nvr
                        }
                    }),
                    _ => {}
                }
            }
        }
        // definitions nothing in their own block reads any more
        for bi in 0..f.blocks.len() {
            if !f.blocks[bi].may_have(op::SLOT_ADDR) { continue; }
            f.blocks.at_mut(bi).retain(|_, i| !matches!(i, Inst::SlotAddr(d, _)
                if (d.0 as usize) < nv && slot_of[d.0 as usize] != u32::MAX && !still_used[d.0 as usize]));
        }
    }
    if moved {
        let nv = f.vregs.len();
        nuse = vec![0u32; nv];
        ndef = vec![0u32; nv];
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in b.insts {
                i.for_uses_defs(&f.ops, |u| nuse[u.0 as usize] += 1, |d| ndef[d.0 as usize] += 1);
            }
            b.term.for_uses(&f.ops, |u| nuse[u.0 as usize] += 1);
        }
    }
    let mut out = Vec::new();
    let mut out_pos = Vec::new();
    // Pending single-use definitions and the optional source an INot still needs.
    let mut held: Vec<(VReg, Option<VReg>, Inst, u64)> = Vec::new();
    let mut defs = Vec::new();
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        let movable = |i: &Inst| match i {
            Inst::Fconst(d, _, _) | Inst::Iconst(d, _) | Inst::Addr(d, _) | Inst::SlotAddr(d, _) => ndef[d.0 as usize] == 1 && nuse[d.0 as usize] == 1,
            Inst::INot(it, d, a) if (it.bits == 64 || *it == U32) && *d != *a => ndef[d.0 as usize] == 1 && nuse[d.0 as usize] == 1,
            _ => false,
        };
        // (nothing to hold back: the block is rebuilt as it is)
        if !b.insts().iter().any(movable) {
            continue;
        }
        out.clear();
        out_pos.clear();
        out.reserve(b.insts().len());
        out_pos.reserve(b.insts().len());
        let mut has_not = false;
        for (&i, p) in b.insts().iter().zip(b.pos()) {
            let pending = !held.is_empty();
            // Each held register has just one definition. Emit in operand order.
            let mut emit = |u: VReg| {
                if let Some(j) = held.iter().position(|h| h.0 == u) {
                    let (_, _, hi, hp) = held.remove(j);
                    out.push(hi);
                    out_pos.push(hp);
                }
            };
            if movable(&i) {
                let (d, src) = match i {
                    Inst::Fconst(d, _, _) | Inst::Iconst(d, _) | Inst::Addr(d, _) | Inst::SlotAddr(d, _) => (d, None),
                    Inst::INot(_, d, a) => {
                        emit(a);
                        has_not = true;
                        (d, Some(a))
                    }
                    _ => unreachable!(),
                };
                held.push((d, src, i, p));
                continue;
            }
            if pending {
                for_uses(&f.ops, &i, emit);
            }
            // Emit pending INots before an instruction overwrites their source.
            if has_not && !held.is_empty() {
                defs.clear();
                for_defs(&f.ops, &i, |d| defs.push(d));
                if !defs.is_empty() {
                    held.retain(|&(_, src, hi, hp)| {
                        if src.is_some_and(|a| defs.contains(&a)) {
                            out.push(hi);
                            out_pos.push(hp);
                            return false;
                        }
                        true
                    });
                    has_not = held.iter().any(|h| h.1.is_some());
                }
            }
            out.push(i);
            out_pos.push(p);
        }
        // the rest are used by the terminator or in other blocks (before an invoked call,
        // which stays last)
        let at = if matches!(b.term, Term::Invoke(..)) && !out.is_empty() { out.len() - 1 } else { out.len() };
        for (k, (_, _, hi, hp)) in held.drain(..).enumerate() {
            out.insert(at + k, hi);
            out_pos.insert(at + k, hp);
        }
        b.replace(&out, &out_pos);
    }
}

/// Within a block, uses of `a` after `Mov(a, b)` read `b` directly until either is
/// redefined (handles copies of multi-definition vregs that global propagation skips).
#[inline(never)]
/// Forward little-endian words assembled by byte stores. Track the current values of
/// mutable RIR registers, and analyse all replacements before changing instruction indices.
pub fn forward_narrow_stores(f: &mut Func) -> bool {
    // a word is forwarded only from byte stores earlier in its own block
    let candidate = |b: BlockRef| {
        let mut bytes = 0;
        b.may_have(op::NARROW_STORE) && b.may_have(op::LOAD) && b.insts.iter().any(|i| {
            match i {
                Inst::Store(Mem::Int(1, _), ..) => bytes += 1,
                Inst::Store(..) => {}
                Inst::Load(m, ..) => return bytes >= mem_size(*m) && matches!(mem_size(*m), 2 | 4 | 8),
                _ if is_mem_effect(i) => bytes = 0,
                _ => {}
            }
            false
        })
    };
    if !f.blocks.iter().any(candidate) {
        return false;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut defs = vec![None; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut preds = vec![Vec::new(); f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs(&f.ops) {
            preds[t as usize].push(bi);
        }
        for (ii, inst) in b.insts.iter().enumerate() {
            for_defs(&f.ops, inst, |d| {
                ndef[d.0 as usize] += 1;
                defs[d.0 as usize] = Some((bi, ii));
            });
        }
    }
    // Resolve simple address derivations. Unknown provenance must not justify moving
    // a load across stores: it might point back into the destination slot.
    fn root(f: &Func, defs: &[Option<(usize, usize)>], ndef: &[u32], v: VReg, depth: usize) -> Option<(bool, u32)> {
        if depth > 32 || ndef[v.0 as usize] != 1 {
            return None;
        }
        let Some((bi, ii)) = defs[v.0 as usize] else { return Some((false, v.0)) };
        match f.blocks.insts(bi)[ii] {
            Inst::SlotAddr(_, sl) => Some((true, sl)),
            Inst::Mov(_, a) | Inst::IBinI(IOp::Add | IOp::Sub, IntTy { bits: 64, .. }, _, a, _) => root(f, defs, ndef, a, depth + 1),
            _ => None,
        }
    }
    let mut sc = None;
    // a base address: the slot for a SlotAddr (several SlotAddr vregs of one slot are one base),
    // else the vreg
    let canon = |v: VReg| -> (bool, u32) {
        if ndef[v.0 as usize] == 1 {
            if let Some((bi, ii)) = defs[v.0 as usize] {
                if let Inst::SlotAddr(_, sl) = f.blocks.insts(bi)[ii] {
                    return (true, sl);
                }
            }
        }
        (false, v.0)
    };
    // (value, store index, value version)
    type Byte = (VReg, usize, u32);
    let mut edits = Vec::new();
    let mut versions = vec![0u32; nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        if !candidate(b) { continue; }
        let mut base = None;
        let mut bytes = FxHashMap::<i64, Byte>::default();
        for (li, inst) in b.insts.iter().enumerate() {
            if let Inst::Load(m, d, a, off) = *inst {
                let n = mem_size(m) as usize;
                if matches!(n, 2 | 4 | 8) && base == Some(canon(a)) {
                    let lanes: Option<Vec<Byte>> = (0..n).map(|i| bytes.get(&(off as i64 + i as i64)).copied()).collect();
                    if let Some(lanes) = lanes {
                        if lanes.iter().all(|&(v, _, ver)| versions[v.0 as usize] == ver) {
                            let direct = (|| {
                                let mut loads = Vec::new();
                                let mut source = None;
                                for (i, &(v, si, _)) in lanes.iter().enumerate() {
                                    if ndef[v.0 as usize] != 1 { return None; }
                                    let loc = defs[v.0 as usize]?;
                                    let Inst::Load(Mem::Int(1, false), _, p, k) = f.blocks.insts(loc.0)[loc.1] else { return None };
                                    let key = (p, k as i64 - i as i64);
                                    if source.is_some_and(|s| s != key) || (loc.0 == bi && loc.1 >= si) { return None; }
                                    source = Some(key);
                                    loads.push(loc);
                                }
                                let (p, k) = source?;
                                // the word's source may be anything (a loop's pointer) when the
                                // destination is a stack slot whose address goes nowhere but load /
                                // store bases: nothing else can point into it
                                let br = root(f, &defs, &ndef, a, 0)?;
                                let pr = match root(f, &defs, &ndef, p, 0) {
                                    Some(r) => r,
                                    None if br.0 && !sc.get_or_insert_with(|| slot_scan(f)).esc[br.1 as usize] => (false, u32::MAX),
                                    None => return None,
                                };
                                if pr == br || !(pr.0 || br.0 || f.has(p, NOALIAS) || f.has(a, NOALIAS)) { return None; }
                                // Follow single-predecessor blocks (a Branch may have another
                                // successor, but the next block has just one entry).
                                let mut chain = vec![bi];
                                while !loads.iter().all(|l| chain.contains(&l.0)) {
                                    let cur = *chain.last()?;
                                    if cur == 0 || preds[cur].len() != 1 { return None; }
                                    let pred = preds[cur][0];
                                    if chain.contains(&pred) || !matches!(f.blocks[pred].term, Term::Jump(_) | Term::Branch(..)) { return None; }
                                    chain.push(pred);
                                }
                                chain.reverse();
                                let first = loads.iter().map(|&(lb, ii)| (chain.iter().position(|&c| c == lb).unwrap(), ii)).min()?;
                                for (ci, &cb) in chain.iter().enumerate().skip(first.0) {
                                    let start = if ci == first.0 { first.1 } else { 0 };
                                    let end = if cb == bi { li } else { f.blocks.insts(cb).len() };
                                    for ii in start..end {
                                        if is_mem_effect(&f.blocks.insts(cb)[ii]) && !(cb == bi && lanes.iter().any(|l| l.1 == ii)) { return None; }
                                    }
                                }
                                Some(Inst::Load(m, d, p, i32::try_from(k).ok()?))
                            })();
                            edits.push((bi, li, m, d, lanes, direct));
                        }
                    }
                }
            }
            match *inst {
                Inst::Store(m, a, off, v) => {
                    if base != Some(canon(a)) {
                        bytes.clear();
                        base = Some(canon(a));
                    }
                    for i in 0..mem_size(m) {
                        bytes.remove(&(off as i64 + i as i64));
                    }
                    if matches!(m, Mem::Int(1, _)) {
                        bytes.insert(off as i64, (v, li, versions[v.0 as usize]));
                    }
                }
                _ if is_mem_effect(inst) => bytes.clear(),
                _ => {}
            }
            for_defs(&f.ops, inst, |d| {
                versions[d.0 as usize] += 1;
                if base == Some((false, d.0)) { bytes.clear(); }
            });
        }
    }
    let changed = !edits.is_empty();
    for (bi, li, m, d, lanes, direct) in edits.into_iter().rev() {
        let mut ins = Vec::new();
        if let Some(load) = direct {
            ins.push(load);
        } else {
            let ty = IntTy { bits: mem_size(m) as u8 * 8, signed: false };
            let mut acc = None;
            for (i, (v, _, _)) in lanes.into_iter().enumerate() {
                // A byte store discards all high bits, even for signed or wide inputs.
                let byte = f.vreg(Cls::I);
                ins.push(Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), byte, v));
                let shifted = if i == 0 { byte } else {
                    let t = f.vreg(Cls::I);
                    ins.push(Inst::IBinI(IOp::Shl, ty, t, byte, (8 * i) as i64));
                    t
                };
                acc = Some(if let Some(prev) = acc {
                    let t = f.vreg(Cls::I);
                    ins.push(Inst::IBin(IOp::Or, ty, t, prev, shifted));
                    t
                } else { shifted });
            }
            let conv = match m {
                Mem::Int(n, signed) => Conv::IntToInt(IntTy { bits: n * 8, signed }),
                Mem::F32 => Conv::BitsToF(false),
                Mem::F64 => Conv::BitsToF(true),
            };
            ins.push(Inst::Conv(conv, d, acc.unwrap()));
        }
        let mut b = f.blocks.at_mut(bi);
        let pos = b.pos().at(li);
        b.splice(li..=li, ins, pos);
    }
    changed
}

pub fn local_copy_prop(f: &mut Func) -> bool {
    local_copy_prop_mut(f).0
}

/// `local_copy_prop`; the second result reports a renamed terminator operand, which the first
/// leaves out.
fn local_copy_prop_mut(f: &mut Func) -> (bool, bool) {
    let nv = f.vregs.len();
    // A block's prefix before the first copy has no live mapping.
    let from = |f: &Func, bi: usize| f.blocks[bi].may_have(op::MOV).then(|| f.blocks.insts(bi).iter().position(|i| matches!(i, Inst::Mov(d, s) if d != s))).flatten();
    let Some(first) = (0..f.blocks.len()).find(|&bi| from(f, bi).is_some()) else { return (false, false) };
    let (mut changed, mut term_renamed) = (false, false);
    // Dense epoch-stamped copy map: map_ver[a] == ep => a holds copy of map_src[a].
    // Each copy joins its source's list of readers. When that source
    // changes, invalidate only its readers that still name it. A stale
    // record costs one check over the lifetime of the block.
    let mut scratch = Scratch::take(COPY_SCRATCH, true);
    let CopyScratch { map_src, map_ver, src_head, src_ver, readers, ep } = scratch.get(nv);
    stamped_vec(map_src, nv, VReg(0));
    stamped_vec(map_ver, nv, 0);
    stamped_vec(src_head, nv, u32::MAX);
    stamped_vec(src_ver, nv, 0);
    scratch_ready(readers, 1);
    for bi in first..f.blocks.len() {
        let Some(start) = from(f, bi) else { continue };
        let mut b = f.blocks.at_mut(bi);
        if *ep == u32::MAX {
            map_ver.fill(0);
            src_ver.fill(0);
            *ep = 0;
        }
        *ep += 1;
        let cur = *ep;
        readers.clear();
        let mut live_count = 0usize;
        for k in start..b.insts().len() {
            if live_count > 0 {
                let mut copied = false;
                for_uses(&f.ops, &b.insts()[k], |u| copied |= map_ver[u.0 as usize] == cur);
                // (`rename` also maps the second operand a one-operand vector op ignores)
                if let Inst::VX(_, _, _, y) = b.insts()[k] {
                    copied |= map_ver[y.0 as usize] == cur;
                }
                if copied {
                    let look = |v: VReg| -> VReg {
                        if map_ver[v.0 as usize] == cur { map_src[v.0 as usize] } else { v }
                    };
                    changed |= rename_uses(&mut f.ops, &mut b.inst_mut(k), &look);
                }
                for_defs(&f.ops, &b.insts()[k], |d| {
                    let di = d.0 as usize;
                    if map_ver[di] == cur {
                        map_ver[di] = 0;
                        live_count -= 1;
                    }
                    if src_ver[di] == cur {
                        let mut at = src_head[di];
                        while at != u32::MAX {
                            let (dest, next) = readers[at as usize];
                            let ai = dest as usize;
                            if map_ver[ai] == cur && map_src[ai] == d {
                                map_ver[ai] = 0;
                                live_count -= 1;
                            }
                            at = next;
                        }
                        src_ver[di] = 0;
                    }
                });
            }
            if let Inst::Mov(d, s) = b.insts()[k] {
                if d != s {
                    let (di, si) = (d.0 as usize, s.0 as usize);
                    // d was just cleared above if it had an active mapping
                    map_ver[di] = cur;
                    map_src[di] = s;
                    live_count += 1;
                    let next = if src_ver[si] == cur { src_head[si] } else { u32::MAX };
                    src_ver[si] = cur;
                    src_head[si] = readers.len() as u32;
                    readers.push((d.0, next));
                }
            }
        }
        if live_count > 0 {
            let mut rename = |v: &mut VReg| {
                // (a mapping never names its own register)
                if map_ver[v.0 as usize] == cur {
                    *v = map_src[v.0 as usize];
                    term_renamed = true;
                }
            };
            match &mut b.term {
                Term::Branch(c, _, _) => rename(c),
                t @ any_ret!() => t.vregs_mut(&mut f.ops, rename),
                _ => {}
            }
        }
    }
    (changed, term_renamed)
}

type RelCmp = (Cond, bool, VReg, VReg);

enum FactUndo {
    Set(u8, u32, Option<i64>),
    PopRel,
    RestoreRel(usize, RelCmp),
}

/// Path state of the CSE walk kept in per-vreg arrays (set and cleared with an undo log,
/// so entering and leaving a dominator subtree costs only what it changed).
#[derive(Default)]
pub struct Facts {
    /// branch facts: vreg has this value
    pub fact: Vec<Option<i64>>,
    /// unsigned upper bound: vreg <u bound (the tightest known)
    pub ub: Vec<Option<i64>>,
    /// unsigned lower bound: vreg >u bound (the tightest known)
    pub lb: Vec<Option<i64>>,
    /// Two-register comparisons known true on the current path.
    rel: Vec<RelCmp>,
    undo: Vec<FactUndo>,
    /// multi-definition vregs with a fact set on the current path (a join re-checks them)
    pub multi: Vec<u32>,
    /// undo length -> multi length marks
    pub multi_undo: Vec<(usize, usize)>,
}

impl Facts {
    fn reset(&mut self, nv: usize) {
        reset_vec(&mut self.fact, nv, None);
        reset_vec(&mut self.ub, nv, None);
        reset_vec(&mut self.lb, nv, None);
        scratch_ready(&mut self.rel, 1);
        scratch_ready(&mut self.undo, 1);
        scratch_ready(&mut self.multi, 1);
        scratch_ready(&mut self.multi_undo, 1);
    }

    fn arr(&mut self, k: u8) -> &mut Vec<Option<i64>> {
        match k {
            0 => &mut self.fact,
            1 => &mut self.ub,
            _ => &mut self.lb,
        }
    }
    fn set(&mut self, k: u8, v: VReg, x: Option<i64>, multi: bool) {
        let old = self.arr(k)[v.0 as usize];
        if old == x {
            return;
        }
        self.undo.push(FactUndo::Set(k, v.0, old));
        self.arr(k)[v.0 as usize] = x;
        if multi && x.is_some() {
            self.multi_undo.push((self.undo.len(), self.multi.len()));
            self.multi.push(v.0);
        }
    }
    fn tighten_ub(&mut self, v: VReg, b: i64, multi: bool) {
        match self.ub[v.0 as usize] {
            Some(o) if (o as u64) <= (b as u64) => {}
            _ => self.set(1, v, Some(b), multi),
        }
    }
    fn tighten_lb(&mut self, v: VReg, b: i64, multi: bool) {
        match self.lb[v.0 as usize] {
            Some(o) if (o as u64) >= (b as u64) => {}
            _ => self.set(2, v, Some(b), multi),
        }
    }
    fn clear(&mut self, v: VReg) {
        for k in 0..3 {
            if self.arr(k)[v.0 as usize].is_some() {
                self.set(k, v, None, false);
            }
        }
    }
    fn forget_rel(&mut self, changed: impl Fn(VReg) -> bool) {
        for i in (0..self.rel.len()).rev() {
            let (_, _, x, y) = self.rel[i];
            if changed(x) || changed(y) {
                self.undo.push(FactUndo::RestoreRel(i, self.rel.swap_remove(i)));
            }
        }
    }
    fn known_rel(&self, cc: Cond, signed: bool, a: VReg, b: VReg) -> Option<bool> {
        let mut possible = 0b111;
        for &(c, sg, x, y) in self.rel.iter().rev() {
            let mut c = if (a, b) == (x, y) { c }
                else if (a, b) == (y, x) { swap_cond(c) }
                else { continue };
            // Only equality and inequality survive a change of signedness.
            if sg != signed {
                c = match c {
                    Cond::Lt | Cond::Gt => Cond::Ne,
                    Cond::Le | Cond::Ge => continue,
                    _ => c,
                };
            }
            possible &= cond_set(c);
            if possible & cond_set(cc) == 0 { return Some(false); }
            if possible & !cond_set(cc) == 0 { return Some(true); }
        }
        None
    }
    fn rewind(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self.undo.pop().unwrap() {
                FactUndo::Set(k, v, old) => self.arr(k)[v as usize] = old,
                FactUndo::PopRel => { self.rel.pop(); }
                FactUndo::RestoreRel(i, cmp) => {
                    let last = self.rel.len();
                    self.rel.push(cmp);
                    self.rel.swap(i, last);
                }
            }
        }
        while let Some(&(u, m)) = self.multi_undo.last() {
            if u <= mark {
                break;
            }
            self.multi.truncate(m);
            self.multi_undo.pop();
        }
    }
}

const CSE_NONE: u32 = u32::MAX;
const CSE_BUCKETS: usize = 128;

#[inline]
fn cse_bucket(key: [u64; 3]) -> u8 {
    let h = key[0].wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ key[1].wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ key[2].wrapping_mul(0x94D0_49BB_1331_11EB);
    (h >> (64 - CSE_BUCKETS.ilog2())) as u8
}

#[derive(Clone, Copy)]
struct AvailEntry {
    key: [u64; 3],
    val: VReg,
    ops: [VReg; 2],
    fifo_prev: u32,
    fifo_next: u32,
    bkt_prev: u32,
    bkt_next: u32,
    load_prev: u32,
    load_next: u32,
    bucket: u8,
    is_load: bool,
}

#[derive(Default)]
struct CseMark {
    entries: usize,
    undo: usize,
}

enum CseUndo {
    RestoreAvail { slot: u32, entries: u32 },
    PopCopy,
    RestoreCopy { idx: u32, entry: (VReg, VReg) },
}

struct ScopedCse {
    avail: Vec<AvailEntry>,
    fifo_head: u32,
    fifo_tail: u32,
    bucket_head: [u32; CSE_BUCKETS],
    bucket_tail: [u32; CSE_BUCKETS],
    live_count: u32,
    load_head: u32,
    load_tail: u32,
    vreg_avail_count: Vec<u16>,
    copies: Vec<(VReg, VReg)>,
    vreg_copy_count: Vec<u8>,
    copy_source: Vec<VReg>,
    recording: bool,
    undo: Vec<CseUndo>,
}

impl Default for ScopedCse {
    fn default() -> Self {
        Self {
            avail: Vec::new(), fifo_head: CSE_NONE, fifo_tail: CSE_NONE,
            bucket_head: [CSE_NONE; CSE_BUCKETS], bucket_tail: [CSE_NONE; CSE_BUCKETS],
            live_count: 0, load_head: CSE_NONE, load_tail: CSE_NONE, vreg_avail_count: Vec::new(),
            copies: Vec::new(), vreg_copy_count: Vec::new(), copy_source: Vec::new(),
            recording: true, undo: Vec::new(),
        }
    }
}

impl ScopedCse {
    fn reset(&mut self, nv: usize) {
        self.fifo_head = CSE_NONE;
        self.fifo_tail = CSE_NONE;
        self.bucket_head.fill(CSE_NONE);
        self.bucket_tail.fill(CSE_NONE);
        self.live_count = 0;
        self.load_head = CSE_NONE;
        self.load_tail = CSE_NONE;
        self.recording = true;
        scratch_ready(&mut self.avail, CSE_AVAIL);
        scratch_ready(&mut self.undo, 1);
        scratch_ready(&mut self.copies, 1);
        reset_vec(&mut self.vreg_avail_count, nv, 0);
        reset_vec(&mut self.vreg_copy_count, nv, 0);
        reset_vec(&mut self.copy_source, nv, VReg(CSE_NONE));
    }

    #[inline]
    fn lookup(&self, key: [u64; 3], want_cls: Cls, vregs: &[VRegInfo]) -> Option<(VReg, bool)> {
        let mut cur = self.bucket_head[cse_bucket(key) as usize];
        while cur != CSE_NONE {
            let e = &self.avail[cur as usize];
            if e.key == key && vregs[e.val.0 as usize].cls() == want_cls {
                return Some((e.val, e.is_load && e.ops[1] == e.val));
            }
            cur = e.bkt_next;
        }
        None
    }

    fn sub_avail_counts(&mut self, val: VReg, ops: [VReg; 2]) {
        self.vreg_avail_count[val.0 as usize] -= 1;
        for v in ops {
            if v.0 != CSE_NONE {
                self.vreg_avail_count[v.0 as usize] -= 1;
            }
        }
    }

    fn add_avail_counts(&mut self, val: VReg, ops: [VReg; 2]) {
        self.vreg_avail_count[val.0 as usize] += 1;
        for v in ops {
            if v.0 != CSE_NONE {
                self.vreg_avail_count[v.0 as usize] += 1;
            }
        }
    }

    // Only the neighbours change. The removed entry remembers both positions until rewind.
    #[inline]
    fn detach(&mut self, e: AvailEntry) {
        if e.fifo_prev == CSE_NONE { self.fifo_head = e.fifo_next; }
        else { self.avail[e.fifo_prev as usize].fifo_next = e.fifo_next; }
        if e.fifo_next == CSE_NONE { self.fifo_tail = e.fifo_prev; }
        else { self.avail[e.fifo_next as usize].fifo_prev = e.fifo_prev; }
        if e.bkt_prev == CSE_NONE { self.bucket_head[e.bucket as usize] = e.bkt_next; }
        else { self.avail[e.bkt_prev as usize].bkt_next = e.bkt_next; }
        if e.bkt_next == CSE_NONE { self.bucket_tail[e.bucket as usize] = e.bkt_prev; }
        else { self.avail[e.bkt_next as usize].bkt_prev = e.bkt_prev; }
        self.live_count -= 1;
        if e.is_load {
            if e.load_prev == CSE_NONE { self.load_head = e.load_next; }
            else { self.avail[e.load_prev as usize].load_next = e.load_next; }
            if e.load_next == CSE_NONE { self.load_tail = e.load_prev; }
            else { self.avail[e.load_next as usize].load_prev = e.load_prev; }
        }
        self.sub_avail_counts(e.val, e.ops);
    }

    #[inline]
    fn link(&mut self, slot: u32) {
        let e = self.avail[slot as usize];
        if e.fifo_prev == CSE_NONE { self.fifo_head = slot; }
        else { self.avail[e.fifo_prev as usize].fifo_next = slot; }
        if e.fifo_next == CSE_NONE { self.fifo_tail = slot; }
        else { self.avail[e.fifo_next as usize].fifo_prev = slot; }
        if e.bkt_prev == CSE_NONE { self.bucket_head[e.bucket as usize] = slot; }
        else { self.avail[e.bkt_prev as usize].bkt_next = slot; }
        if e.bkt_next == CSE_NONE { self.bucket_tail[e.bucket as usize] = slot; }
        else { self.avail[e.bkt_next as usize].bkt_prev = slot; }
        self.live_count += 1;
        if e.is_load {
            if e.load_prev == CSE_NONE { self.load_head = slot; }
            else { self.avail[e.load_prev as usize].load_next = slot; }
            if e.load_next == CSE_NONE { self.load_tail = slot; }
            else { self.avail[e.load_next as usize].load_prev = slot; }
        }
        self.add_avail_counts(e.val, e.ops);
    }

    fn unlink_avail(&mut self, slot: u32) {
        self.detach(self.avail[slot as usize]);
        if self.recording {
            self.undo.push(CseUndo::RestoreAvail { slot, entries: self.avail.len() as u32 });
        }
    }

    #[inline]
    fn push_avail(&mut self, key: [u64; 3], val: VReg, ops: [VReg; 2], is_load: bool, keep_full: bool) {
        if self.live_count as usize >= CSE_AVAIL {
            if keep_full { return; }
            self.unlink_avail(self.fifo_head);
        }
        let bucket = cse_bucket(key);
        let slot = self.avail.len() as u32;
        self.avail.push(AvailEntry {
            key, val, ops, is_load, bucket,
            fifo_prev: self.fifo_tail, fifo_next: CSE_NONE,
            bkt_prev: self.bucket_tail[bucket as usize], bkt_next: CSE_NONE,
            load_prev: self.load_tail, load_next: CSE_NONE,
        });
        self.link(slot);
    }

    fn retain_avail(&mut self, mut keep: impl FnMut(&AvailEntry) -> bool) {
        let mut cur = self.fifo_head;
        while cur != CSE_NONE {
            let next = self.avail[cur as usize].fifo_next;
            if !keep(&self.avail[cur as usize]) { self.unlink_avail(cur); }
            cur = next;
        }
    }

    // Stores and calls invalidate memory facts alone. Visit them in FIFO
    // order, preserving the order of the undo log across sibling blocks.
    fn retain_loads(&mut self, mut keep: impl FnMut(&AvailEntry) -> bool) {
        let mut cur = self.load_head;
        while cur != CSE_NONE {
            let next = self.avail[cur as usize].load_next;
            if !keep(&self.avail[cur as usize]) { self.unlink_avail(cur); }
            cur = next;
        }
    }

    fn add_copy_counts(&mut self, (x, y): (VReg, VReg)) {
        // Every definition invalidates the previous copy before insertion.
        debug_assert_eq!(self.copy_source[x.0 as usize].0, CSE_NONE);
        self.copy_source[x.0 as usize] = y;
        self.vreg_copy_count[x.0 as usize] += 1;
        self.vreg_copy_count[y.0 as usize] += 1;
    }

    fn sub_copy_counts(&mut self, (x, y): (VReg, VReg)) {
        self.copy_source[x.0 as usize] = VReg(CSE_NONE);
        self.vreg_copy_count[x.0 as usize] -= 1;
        self.vreg_copy_count[y.0 as usize] -= 1;
    }

    fn push_copy(&mut self, d: VReg, s: VReg) {
        if self.copies.len() < 32 {
            self.copies.push((d, s));
            self.add_copy_counts((d, s));
            if self.recording { self.undo.push(CseUndo::PopCopy); }
        }
    }

    fn remove_copy(&mut self, i: usize) {
        let entry = self.copies.swap_remove(i);
        self.sub_copy_counts(entry);
        if self.recording { self.undo.push(CseUndo::RestoreCopy { idx: i as u32, entry }); }
    }

    fn retain_copies(&mut self, mut keep: impl FnMut((VReg, VReg)) -> bool) {
        let mut i = 0;
        while i < self.copies.len() {
            if keep(self.copies[i]) { i += 1; }
            else { self.remove_copy(i); }
        }
    }

    fn invalidate_vreg(&mut self, d: VReg) {
        let v = d.0 as usize;
        let mut cur = self.fifo_head;
        while self.vreg_avail_count[v] > 0 && cur != CSE_NONE {
            let e = self.avail[cur as usize];
            if e.val == d || e.ops.contains(&d) { self.unlink_avail(cur); }
            cur = e.fifo_next;
        }
        debug_assert_eq!(self.vreg_avail_count[v], 0);
        let mut i = 0;
        while self.vreg_copy_count[v] > 0 && i < self.copies.len() {
            let (x, y) = self.copies[i];
            if x == d || y == d { self.remove_copy(i); }
            else { i += 1; }
        }
        debug_assert_eq!(self.vreg_copy_count[v], 0);
    }

    fn mark(&self) -> CseMark {
        CseMark { entries: self.avail.len(), undo: self.undo.len() }
    }

    // Entries append in FIFO order. Only removals need logging: discard
    // later appends before restoring a removed entry between its neighbours.
    fn pop_to(&mut self, entries: usize) {
        while self.avail.len() > entries {
            let e = self.avail.pop().unwrap();
            debug_assert_eq!((e.fifo_next, e.bkt_next), (CSE_NONE, CSE_NONE));
            self.detach(e);
        }
    }

    fn rewind(&mut self, mark: CseMark) {
        while self.undo.len() > mark.undo {
            match self.undo.pop().unwrap() {
                CseUndo::RestoreAvail { slot, entries } => {
                    self.pop_to(entries as usize);
                    self.link(slot);
                }
                CseUndo::PopCopy => {
                    let entry = self.copies.pop().unwrap();
                    self.sub_copy_counts(entry);
                }
                CseUndo::RestoreCopy { idx, entry } => {
                    let last = self.copies.len();
                    self.copies.push(entry);
                    self.copies.swap(idx as usize, last);
                    self.add_copy_counts(entry);
                }
            }
        }
        self.pop_to(mark.entries);
    }
}

enum CseWork {
    Enter(u32, Option<Option<(VReg, i64, Option<Cmp>)>>, u32),
    Leave(usize, CseMark),
}

#[derive(Default)]
struct CseScratch {
    state: ScopedCse,
    facts: Facts,
    work: Vec<CseWork>,
    runs: Vec<(u32, u32)>,
    def_sites: Vec<(u32, u32)>,
    is_header: Vec<bool>,
    npred: Vec<u32>,
    pad: Vec<bool>,
    counts: Vec<u32>,
    shared: Vec<(VReg, VReg)>,
}

/// CSE over the dominator tree. A block entered through its only predecessor keeps all
/// state of that predecessor plus the branch fact of the edge (`c` true/false, and for an
/// unsigned `x < k` compare the bound `x <u k`). A block reached from its immediate
/// dominator through a join keeps only state about single-definition vregs (their values
/// cannot change on the way). Repeated compares fold, so bounds checks implied by a loop
/// condition (also through copies of the loop variable) disappear.
/// A relational query, redefinition of a multi-def vreg, or join also visits the active
/// comparisons on the dominator path.
/// Whether local_cse can change anything: it replaces an expression whose key an earlier
/// one (or a store, for a load) produced, renames uses of `Mov` copies, and folds with
/// facts that only branches create. Without a branch, a copy or a repeated key it is a no-op.
pub fn cse_can_change(f: &Func) -> bool {
    if f.blocks.iter().any(|b| matches!(b.term, Term::Branch(..))) { return true; }
    let mut keys: Vec<[u64; 3]> = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            match i {
                Inst::Mov(..) => return true,
                Inst::Store(m, base, off, _) => {
                    if let Some(k) = cse_key(&Inst::Load(*m, VReg(0), *base, *off)) {
                        keys.push(k);
                    }
                }
                Inst::SlotAddr(..) => {}
                // a pure callee's call is an expression (`pure_call_key`)
                any_call!() if let Some(CallRef { callee: Callee::Fn(c), args, rets, .. }) = f.ops.as_call(i) && rets.len() == 1 && args.len() <= 2 && f.call_summary(c).is_pure() && f.call_summary(c).is_nounwind() => keys.push(pure_call_key(c, args)),
                // (a pure asm block's call may be another's twin)
                any_call!() if let Some(CallRef { callee: Callee::Asm(a), rets, .. }) = f.ops.as_call(i) && rets.len() == 1 && asm_summary(f.ops.asm(a)).is_pure() => return true,
                i if is_mem_effect(i) => {}
                _ => {
                    if let Some(k) = cse_key(i) {
                        keys.push(k);
                    }
                }
            }
        }
    }
    keys.sort_unstable();
    keys.windows(2).any(|w| w[0] == w[1])
}

/// The pointer roots local_cse and licm ask alias questions with. `ndef` is the def count per
/// vreg (params counted). Returns, per vreg, `1<<40 | p` for an address derived from noalias
/// param p by address arithmetic, LOADED_ROOT for a pointer not derived from any noalias param
/// (other params, loaded pointers, call results: it may point anywhere except into a noalias
/// param's memory -- rustc marks `&mut T` (T: Unpin) and frozen `&T` params LLVM `noalias`:
/// rustc_ty_utils/src/abi.rs, `no_alias`; LLVM's "based on" does not pass through memory),
/// 1+slot for a stack slot, 0 unknown; then the noalias params whose address this function
/// stores or returns (captured: left alone, cheap insurance for unsafe code in our own std);
/// then per vreg the noalias param whose address it may hold through any def, to a fixpoint
/// (u32::MAX: none; call arguments). Params in `f.noalias` only: withheld ones (code that runs
/// before its borrow-check verdict) get no roots, so nothing is concluded from them.
pub const LOADED_ROOT: u64 = 3u64 << 40;

pub fn noalias_roots(f: &Func, ndef: &[u32]) -> (Vec<u64>, Vec<u32>, Vec<u32>) {
    const LOADED: u64 = LOADED_ROOT;
    let nv = f.vregs.len();
    let single = |v: VReg| ndef[v.0 as usize] == 1;
    let mut root = vec![0u64; nv];
    for p in f.noalias() {
        if ndef[p.0 as usize] == 1 {
            root[p.0 as usize] = (1u64 << 40) | p.0 as u64;
        }
    }
    for p in &f.params {
        if ndef[p.vreg.0 as usize] == 1 && root[p.vreg.0 as usize] == 0 {
            root[p.vreg.0 as usize] = LOADED;
        }
    }
    // Keep only the address operations for subsequent sweeps. The first
    // sweep seeds direct roots in instruction order, as before. Binary adds
    // need revisiting even when one operand already supplied a root.
    let track = f.any_marked(NOALIAS);
    let mut addr = Vec::new();
    let mut stored = Vec::new();
    let propagate = |root: &mut [u64], d: VReg, x: VReg, y: VReg| {
        let a = root[x.0 as usize];
        let b = if y == x { 0 } else { root[y.0 as usize] };
        root[d.0 as usize] = if a == 0 || b == 0 { a | b } else { 0 };
    };
    for block in &f.blocks {
        for i in block.insts {
            let (d, x, y, affine) = match *i {
                Inst::Mov(d, x) | Inst::IBinI(IOp::Add | IOp::Sub, _, d, x, _) => (d, x, x, true),
                // x+x never has exactly one rooted operand.
                Inst::IBin(IOp::Add, _, d, x, y) => (d, x, y, x != y),
                Inst::Conv(_, d, x) if track => (d, x, x, false),
                Inst::IBin(IOp::Sub, _, d, x, y) | Inst::Sel(d, _, x, y) if track => (d, x, y, false),
                _ => {
                    match i {
                        Inst::SlotAddr(d, sl) if single(*d) => root[d.0 as usize] = 1 + *sl as u64,
                        Inst::Load(Mem::Int(8, _), d, _, _) if single(*d) => root[d.0 as usize] = LOADED,
                        any_call!() if let Some(CallRef { rets, .. }) = f.ops.as_call(i) => {
                            for r in rets {
                                if single(*r) { root[r.0 as usize] = LOADED; }
                            }
                        }
                        Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::AtomicStore(_, _, _, v)
                        | Inst::AtomicRmw(_, _, _, _, _, v) | Inst::AtomicCas(_, _, _, _, _, _, v) if track => stored.push(*v),
                        Inst::VMaskStore(_, _, v, _, m) if track => stored.extend([*m, *v]),
                        _ => {}
                    }
                    continue;
                }
            };
            let rooted = affine && single(d);
            if rooted { propagate(&mut root, d, x, y); }
            if rooted || track { addr.push((d, x, y, rooted)); }
        }
        if track {
            if let Some(vs) = f.ops.as_ret(&block.term) { stored.extend_from_slice(vs); }
        }
    }
    let mut captured = Vec::new();
    let mut taint = vec![u32::MAX; nv];
    for p in f.noalias() { taint[p.0 as usize] = p.0; }
    // Finish the second root sweep alongside the first taint sweep. As
    // before, a multi-definition vreg retains the first taint it sees.
    for round in 0..8 {
        let mut changed = false;
        for &(d, x, y, rooted) in &addr {
            if round == 0 && rooted { propagate(&mut root, d, x, y); }
            if !track || taint[d.0 as usize] != u32::MAX { continue; }
            let t = taint[x.0 as usize];
            let t = if t != u32::MAX { t } else { taint[y.0 as usize] };
            if t != u32::MAX {
                taint[d.0 as usize] = t;
                changed = true;
            }
        }
        if !changed { break; }
        if round == 7 {
            // Did not settle: treat every noalias param as captured.
            captured.extend(f.noalias().map(|p| p.0));
        }
    }
    for v in stored {
        let t = taint[v.0 as usize];
        if t != u32::MAX { captured.push(t); }
    }
    (root, captured, taint)
}

/// An instruction whose destination's non-null mark (`Func::nonnull`) fold_nonnull reads: a
/// load, an add or a subtract.
fn carries_nonnull(i: &Inst) -> bool {
    matches!(i, Inst::Load(..) | Inst::LoadX(..) | Inst::IBin(IOp::Add | IOp::Sub, ..) | Inst::IBinI(IOp::Add | IOp::Sub, ..))
}

/// Value numbering made each `d` of `shared` a copy of `e`: e's mark stands only if d was
/// marked too. A mark holds where the program takes that value as a reference or an in-bounds
/// offset; hoisting may have put it on paths where only d's unmarked twin runs (LICM lifting a
/// typed read out of one arm next to a raw read of the same word in the other).
fn intersect_nonnull(f: &mut Func, shared: &[(VReg, VReg)]) {
    if shared.is_empty() || !f.any_marked(NONNULL) {
        return;
    }
    let mut marked = vec![false; f.vregs.len()];
    for v in f.marked(NONNULL) {
        marked[v.0 as usize] = true;
    }
    let mut dropped = false;
    for &(d, e) in shared {
        if !marked[d.0 as usize] && marked[e.0 as usize] {
            marked[e.0 as usize] = false;
            dropped = true;
        }
    }
    if dropped {
        for (i, keep) in f.vregs.iter_mut().zip(&marked) {
            if !keep { i.clear(NONNULL); }
        }
    }
}

/// The same for the ranges a loaded type promises (`FuncAux::ranged`). A vreg may have one for
/// several widths: each of e's stands only if d's of that width (the last one, as `ranges.rs`
/// reads them) promised at least as much.
fn intersect_ranges(f: &mut Func, shared: &[(VReg, VReg)]) {
    if f.aux().ranged.is_empty() {
        return;
    }
    let ranged = &f.aux().ranged;
    let mut dropped = Vec::new();
    for &(d, e) in shared {
        if !f.has(e, HAS_RANGE) { continue; }
        for r in ranged.iter().filter(|r| r.0 == e) {
            let twin = ranged.iter().rfind(|t| t.0 == d && t.1 == r.1);
            if !twin.is_some_and(|t| t.2 >= r.2 && t.3 <= r.3) {
                dropped.push(*r);
            }
        }
    }
    if !dropped.is_empty() {
        f.retain_ranges(|r| !dropped.contains(r));
    }
}

/// Per vreg, the stack slot it points into when that slot is private to the function's own loads
/// and stores: every pointer made from the slot's address (copies, sums with one other operand,
/// differences from it) only ever serves as the base of a load or a store or makes another such
/// pointer, and has no definition from anywhere else. Such a slot is reached through these vregs
/// alone: no call and no other pointer reads or writes it. None for every other vreg.
fn private_slot_pointers(f: &Func) -> Vec<Option<u32>> {
    let nv = f.vregs.len();
    let mut of: Vec<Option<u32>> = vec![None; nv];
    let mut escaped: Vec<bool> = f.slots.iter().map(|s| s.arg()).collect();
    // the slot a definition derives its result from
    let derives = |i: &Inst, of: &[Option<u32>]| -> Option<(VReg, u32)> {
        match *i {
            Inst::SlotAddr(d, s) => Some((d, s)),
            Inst::Mov(d, a) => of[a.0 as usize].map(|s| (d, s)),
            Inst::IBinI(IOp::Add | IOp::Sub, t, d, a, _) if t.bits == 64 => of[a.0 as usize].map(|s| (d, s)),
            Inst::IBin(IOp::Add, t, d, a, b) if t.bits == 64 => of[a.0 as usize].or(of[b.0 as usize]).map(|s| (d, s)),
            Inst::IBin(IOp::Sub, t, d, a, _) if t.bits == 64 => of[a.0 as usize].map(|s| (d, s)),
            _ => None,
        }
    };
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in b.insts {
                if let Some((d, s)) = derives(i, &of) {
                    match of[d.0 as usize] {
                        None => {
                            of[d.0 as usize] = Some(s);
                            grew = true;
                        }
                        Some(t) if t != s => {
                            escaped[s as usize] = true;
                            escaped[t as usize] = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }
    let leak = |v: VReg, escaped: &mut Vec<bool>| {
        if let Some(s) = of[v.0 as usize] {
            escaped[s as usize] = true;
        }
    };
    for p in &f.params {
        leak(p.vreg, &mut escaped);
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            // a definition of a slot pointer by anything else mixes it with an unknown value
            let made = derives(i, &of);
            for_defs(&f.ops, i, |d| {
                if made.map(|m| m.0) != Some(d) {
                    leak(d, &mut escaped);
                }
            });
            // the one operand each form may take as a slot pointer; every other use leaks it
            let allowed = match *i {
                Inst::Mov(_, a) => Some(a),
                Inst::IBinI(IOp::Add | IOp::Sub, t, _, a, _) if t.bits == 64 => Some(a),
                Inst::IBin(IOp::Add, t, _, a, b) if t.bits == 64 && (of[a.0 as usize].is_none() || of[b.0 as usize].is_none()) => Some(if of[a.0 as usize].is_some() { a } else { b }),
                Inst::IBin(IOp::Sub, t, _, a, b) if t.bits == 64 && of[b.0 as usize].is_none() => Some(a),
                Inst::Load(_, _, base, _) => Some(base),
                Inst::Store(_, base, _, v) if base != v => Some(base),
                Inst::LoadX(_, _, base, idx, ..) if base != idx => Some(base),
                Inst::StoreX(_, base, idx, _, _, v) if base != idx && base != v => Some(base),
                _ => None,
            };
            for_uses(&f.ops, i, |u| {
                if allowed != Some(u) {
                    leak(u, &mut escaped);
                }
            });
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in tu.drain(..) {
            leak(u, &mut escaped);
        }
    }
    for p in of.iter_mut() {
        if p.is_some_and(|s| escaped[s as usize]) {
            *p = None;
        }
    }
    of
}

/// A store to a private slot whose value is still in the slot: `at` is (block, instruction).
#[derive(Clone, Copy)]
struct SlotStore {
    slot: u32,
    base: VReg,
    off: i64,
    mem: Mem,
    src: VReg,
    at: (usize, usize),
}

/// Stores a path keeps (the oldest forgotten first: a later load of it just stays a load).
const SLOT_STORES: usize = 64;

/// Instruction `at` over `known`: its writes drop what they may change; with `record`, a store to
/// a private slot is added.
fn slot_stores_through(ops: &OpPool, of: &[Option<u32>], at: (usize, usize), i: &Inst, known: &mut Vec<SlotStore>, record: bool) {
    // a redefined base names another address
    for_defs(ops, i, |d| known.retain(|k| k.base != d));
    let write = match *i {
        Inst::Store(m, base, off, _) => Some((base, Some((off as i64, mem_size(m) as i64)))),
        Inst::StoreX(_, base, ..) => Some((base, None)),
        // (every other writer of memory takes no private slot pointer: it would have leaked it)
        _ => None,
    };
    let Some((base, range)) = write else { return };
    let Some(slot) = of[base.0 as usize] else { return };
    known.retain(|k| {
        k.slot != slot
            || match range {
                // the same base: disjoint bytes keep their value; another pointer into the
                // slot may name any of them
                Some((off, len)) => k.base == base && (k.off + mem_size(k.mem) as i64 <= off || off + len <= k.off),
                None => false,
            }
    });
    if let (true, Inst::Store(mem, base, off, src)) = (record, i) {
        // (the copy that forwards the value runs right after the store, where src still holds it)
        if known.len() == SLOT_STORES {
            known.remove(0);
        }
        known.push(SlotStore { slot, base: *base, off: *off as i64, mem: *mem, src: *src, at });
    }
}

/// Store-to-load forwarding into the join of a diamond (`P -> A, B -> J`) or a triangle
/// (`P -> A -> J`, `P -> J`) for private stack slots (`private_slot_pointers`): a load in J reads a
/// value both paths know they stored at the same address, size and kind -- one store in P that
/// neither path overwrites, or a store per path, which then meet in a new vreg (the phi: a copy
/// after each store). Writes through other pointers and calls cannot reach such a slot. The load
/// becomes a copy; its destination keeps its own marks, and none move to another vreg.
pub fn forward_diamond_slots(f: &mut Func) -> bool {
    diamond_slots(f, None)
}

/// `forward_diamond_slots`, over the reachable blocks when the caller holds them.
fn diamond_slots(f: &mut Func, reach: Option<&[bool]>) -> bool {
    let n = f.blocks.len();
    if n < 3 || f.slots.is_empty() || !any_inst_of(f, op::LOAD, |i| matches!(i, Inst::Load(..))) {
        return false;
    }
    let owned;
    let reach = if let Some(r) = reach { r } else { owned = reachable(f); &owned };
    #[derive(Copy, Clone)]
    enum Preds { Empty, Arm(usize), Join(usize, usize), Other }
    let mut preds = vec![Preds::Empty; n];
    for (bi, b) in f.blocks.iter().enumerate() {
        if reach[bi] {
            for t in b.term.succs(&f.ops) {
                let p = &mut preds[t as usize];
                *p = match *p {
                    Preds::Empty => Preds::Arm(bi),
                    Preds::Arm(a) => Preds::Join(a, bi),
                    _ => Preds::Other,
                };
            }
        }
    }
    // joins and their two paths: (join, head, arm of each path or None for the direct edge)
    let mut joins: Vec<(usize, usize, [Option<usize>; 2])> = Vec::new();
    for j in 1..n {
        let Preds::Join(a, b) = preds[j] else { continue };
        if a == b || a == j || b == j || !f.blocks[j].may_have(op::LOAD) || !f.blocks.insts(j).iter().any(|i| matches!(i, Inst::Load(..))) {
            continue;
        }
        // x as an arm: entered from one block only, leaving only to j
        let arm_of = |x: usize| match (preds[x], &f.blocks[x].term) {
            (Preds::Arm(p), Term::Jump(t)) if *t as usize == j && p != x && p != j => Some(p),
            _ => None,
        };
        let head = |p: usize| matches!(f.blocks[p].term, Term::Branch(_, t, e) if t != e);
        match (arm_of(a), arm_of(b)) {
            (_, Some(p)) if p == a && head(a) => joins.push((j, a, [None, Some(b)])),
            (Some(p), _) if p == b && head(b) => joins.push((j, b, [Some(a), None])),
            (Some(p), Some(q)) if p == q && head(p) => joins.push((j, p, [Some(a), Some(b)])),
            _ => {}
        }
    }
    let same_kind = |a: Mem, b: Mem| match (a, b) {
        (Mem::Int(a, _), Mem::Int(b, _)) => a == b,
        (a, b) => a == b,
    };
    // each path needs a store: one in the head serves both
    let stores = |b: usize| f.blocks[b].may_have(op::STORE);
    joins.retain(|&(_, head, arms)| stores(head) || arms.iter().all(|a| a.is_some_and(stores)));
    // and the join a load of the same bytes: only then are the slots' uses looked at. Looking for
    // them stays linear in the function: past that the join is kept.
    let mut budget = 4 * f.blocks.iter().map(|b| b.insts.len()).sum::<usize>();
    let stored = |b: usize, m: Mem, base: VReg, off: i32| stores(b) && f.blocks.insts(b).iter().any(|i| matches!(*i, Inst::Store(k, to, at, _) if to == base && at == off && same_kind(k, m)));
    joins.retain(|&(j, head, arms)| {
        let writers = arms.iter().flatten().chain([&head]).filter(|b| stores(**b)).map(|b| f.blocks.insts(*b).len()).sum::<usize>();
        f.blocks.insts(j).iter().any(|i| match *i {
            Inst::Load(m, _, base, off) => {
                if budget < writers { return true; }
                budget -= writers;
                stored(head, m, base, off) || arms.iter().all(|a| a.is_some_and(|a| stored(a, m, base, off)))
            }
            _ => false,
        })
    });
    if joins.is_empty() {
        return false;
    }
    let of = private_slot_pointers(f);
    if of.iter().all(|p| p.is_none()) {
        return false;
    }
    // loads to replace: (join, instruction, the two stores)
    let mut loads: Vec<(usize, usize, [SlotStore; 2])> = Vec::new();
    for &(j, p, arms) in &joins {
        let mut head = Vec::new();
        for (ii, i) in f.blocks.insts(p).iter().enumerate() {
            slot_stores_through(&f.ops, &of, (p, ii), i, &mut head, true);
        }
        if head.is_empty() && arms.iter().any(|a| a.is_none()) {
            continue;
        }
        let mut paths = arms.map(|arm| {
            let mut known = head.clone();
            if let Some(a) = arm {
                for (ii, i) in f.blocks.insts(a).iter().enumerate() {
                    slot_stores_through(&f.ops, &of, (a, ii), i, &mut known, true);
                }
            }
            known
        });
        for (ii, i) in f.blocks.insts(j).iter().enumerate() {
            if let Inst::Load(m, d, base, off) = *i {
                let find = |known: &Vec<SlotStore>| {
                    known.iter().rev().find(|k| {
                        k.base == base && k.off == off as i64 && same_kind(k.mem, m) && f.cls(k.src) == f.cls(d)
                    }).copied()
                };
                if let (Some(x), Some(y)) = (find(&paths[0]), find(&paths[1])) {
                    loads.push((j, ii, [x, y]));
                }
            }
            for known in paths.iter_mut() {
                slot_stores_through(&f.ops, &of, (j, ii), i, known, false);
            }
        }
    }
    if loads.is_empty() {
        return false;
    }
    // one forwarding vreg per pair of stores; its copies go after those stores
    let mut made: FxHashMap<[(usize, usize); 2], VReg> = Default::default();
    let mut copies: Vec<(usize, usize, Inst)> = Vec::new();
    for (j, ii, from) in loads {
        let key = [from[0].at, from[1].at];
        let phi = match made.get(&key) {
            Some(&v) => v,
            None => {
                let v = f.vreg(f.cls(from[0].src));
                copies.push((from[0].at.0, from[0].at.1, Inst::Mov(v, from[0].src)));
                if from[1].at != from[0].at {
                    copies.push((from[1].at.0, from[1].at.1, Inst::Mov(v, from[1].src)));
                }
                made.insert(key, v);
                v
            }
        };
        let Inst::Load(m, d, ..) = f.blocks.insts(j)[ii] else { unreachable!() };
        // a narrow load reads the stored low bytes, extended as the load says (the stored
        // register may hold more)
        f.blocks.at_mut(j).set(ii, match m {
            Mem::Int(size, signed) if size < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: 8 * size, signed }), d, phi),
            _ => Inst::Mov(d, phi),
        });
    }
    // from the back of each block: earlier indices stay valid
    copies.sort_by_key(|c| (c.0, c.1));
    for (bi, ii, copy) in copies.into_iter().rev() {
        let mut b = f.blocks.at_mut(bi);
        let pos = b.pos().at(ii);
        b.insert(ii + 1, copy, pos);
    }
    true
}

/// The summary, build facts or inline snapshot must exclude both capture and return.
fn keeps_none(f: &Func, bi: usize, ii: usize, c: Callee, k: usize, ips: bool) -> bool {
    (ips && site_summary(f, bi, ii).arg_nocapture(k))
        || f.nocapture_of(c, k).any(|x| !x.2)
        || sroa_nocapture(c, k)
}

/// Whether argument `k` of a call leaves no copy of itself in memory: at most the call's register
/// results hold it. (memset's fill byte ends in memory; the address it fills does not.)
pub(crate) fn keeps_no_copy(f: &Func, call: CallRef, k: usize) -> bool {
    callee_summary(f, call.callee).arg_nocapture(k)
        || f.nocapture_of(call.callee, k).any(|x| !x.2 || !call.sret())
        || sroa_nocapture(call.callee, k)
        || matches!(call.callee, Callee::Host(m) if mem_fns().is_some_and(|(copy, mov)| m == copy || m == mov) || k == 0 && MEMSET.get() == Some(&m))
}

/// Slot addresses used only as memory bases, copied or offset, or passed to
/// calls that neither retain nor return them cannot appear in a loaded pointer.
fn uncaptured_slots<'a>(f: &'a Func, sc: &'a SlotScan, ips: bool) -> impl Iterator<Item = bool> + 'a {
    sc.call_args.iter().enumerate().map(move |(s, args)| {
        !sc.esc_other[s] && args.iter().all(|&(b, i, k)| {
            matches!(f.ops.as_call(&f.blocks.insts(b)[i]), Some(CallRef { callee: c, .. }) if keeps_none(f, b, i, c, k as usize, ips))
        })
    })
}

/// Expressions local_cse keeps available along a dominator path (oldest forgotten first).
const CSE_AVAIL: usize = 48;

pub fn local_cse(options: &relax_session::Options, f: &mut Func) -> bool {
    cse_can_change(f) && local_cse_with_dom(options, f, None, &mut Vec::new(), None).0
}

// Caller has checked cse_can_change. The second result reports a changed CFG, the third a
// renamed terminator operand, which the first leaves out.
fn local_cse_with_dom(options: &relax_session::Options, f: &mut Func, dom: Option<&analysis::DomTree>, slot_free: &mut Vec<bool>, prior: Option<(&[u32], bool, bool)>) -> (bool, bool, bool) {
    let owned;
    let dom = match dom {
        Some(d) => d,
        None => {
            owned = analysis::DomTree::build(f);
            &owned
        }
    };
    let children = &dom.children;
    // RELAX_OPT=-cseevict: a full table takes nothing new (bisection)
    let keep_full = crate::stats::opt_off(options, "-cseevict");
    let rel_cmp = !opt_off(options, "-cserel");
    // what is known of the direct callees (RELAX_OPT=-ipsummary: nothing): a readonly one leaves
    // the loads standing, a pure one's call is an expression like any other
    let summaries = !opt_off(options, "-ipsummary") && site_facts(f);
    let pure_asm = if !summaries { Vec::new() } else { pure_asm_blocks(f) };
    let n = f.blocks.len();
    let nv = f.vregs.len();
    let mut guard = Scratch::take(CSE_SCRATCH, true);
    let scratch = guard.get(nv.max(n));
    let shared = &mut scratch.shared;
    scratch_ready(shared, 1);
    let (ndef, has_load, has_store) = if let Some(prior) = prior {
        prior
    } else {
        let counts = reset_vec(&mut scratch.counts, nv, 0u32);
        for p in &f.params {
            counts[p.vreg.0 as usize] += 1;
        }
        // store forwarding / load invalidation needs pointer roots only when both occur (an audited
        // asm leaf writes through the inputs its contract names, as a store does)
        let (mut has_load, mut has_store) = (false, false);
        for b in &f.blocks {
            for i in b.insts {
                match i {
                    Inst::Load(..) => has_load = true,
                    Inst::Store(..) => has_store = true,
                    Inst::CallExt(_) if !has_store && asm_contract(&f.ops, i).is_some() => has_store = true,
                    _ => {}
                }
                for_defs(&f.ops, i, |d| counts[d.0 as usize] += 1);
            }
        }
        (&counts[..], has_load, has_store)
    };
    let single = |v: VReg| ndef[v.0 as usize] == 1;
    // pointer roots (see noalias_roots); only store forwarding / load invalidation needs them
    const LOADED: u64 = LOADED_ROOT;
    let (root, captured, _) = if has_load && has_store && (!f.slots.is_empty() || f.noalias().next().is_some()) {
        noalias_roots(f, ndef)
    } else {
        (vec![0u64; nv], Vec::new(), Vec::new())
    };
    // Reserve each multi-def value's run in a common table on first use.
    // The def count includes parameters, so a run may end one entry early.
    let has_multi = ndef.iter().any(|&count| count > 1);
    let runs = reset_vec(&mut scratch.runs, if has_multi { nv } else { 0 }, (0, 0));
    let def_sites = &mut scratch.def_sites;
    scratch_ready(def_sites, 1);
    let dominates = |a: u32, b: u32| dom.reaches_and_dominates(a, b);
    // loop headers: blocks with a predecessor they dominate
    let is_header = reset_vec(&mut scratch.is_header, n, false);
    let npred = reset_vec(&mut scratch.npred, n, 0u32);
    // Skip unwind pads and their dominator subtrees.
    let pad = reset_vec(&mut scratch.pad, n, false);
    let mut forward = true;
    for (bi, b) in f.blocks.iter().enumerate() {
        if let Term::Invoke(_, u) = b.term { pad[u as usize] = true; }
        if dom.idom(bi as u32) == u32::MAX { continue; }
        for t in b.term.succs(&f.ops) {
            npred[t as usize] += 1;
            forward &= t as usize > bi;
            if dominates(t, bi as u32) {
                is_header[t as usize] = true;
            }
        }
    }
    let has_header = is_header.iter().any(|&h| h);
    let mut sub_defs = FxHashMap::default();
    // Only bases used by CSE's load table can need a slot-vs-loaded comparison.
    // In particular, an unused slot or an integer parameter alone is no reason
    // to scan the entire body for escapes and query callees.
    let mut has_slot_addr = false;
    let mut has_loaded_root = false;
    if has_multi || has_header || (has_load && has_store && !f.slots.is_empty()) {
        for (bi, b) in f.blocks.iter().enumerate() {
            if !has_multi && !has_header && !b.may_have(op::LOAD | op::STORE) { continue; }
            for (k, i) in b.insts.iter().enumerate() {
                if let Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::Store(_, base, ..) = i {
                    let r = root[base.0 as usize];
                    has_slot_addr |= r != 0 && r <= f.slots.len() as u64;
                    has_loaded_root |= r == LOADED;
                }
                if let Inst::IBinI(IOp::Sub, it, wd, x, c) = i {
                    if has_header && !it.signed && *c > 0 {
                        sub_defs.entry((*wd, *x)).or_insert((bi as u32, *c));
                    }
                }
                if !has_multi { continue; }
                for_defs(&f.ops, i, |d| {
                    let count = ndef[d.0 as usize];
                    if count > 1 {
                        let (start, end) = &mut runs[d.0 as usize];
                        if *end == 0 {
                            *start = def_sites.len() as u32;
                            *end = *start;
                            def_sites.resize(def_sites.len() + count as usize, (0, 0));
                        }
                        def_sites[*end as usize] = (bi as u32, k as u32);
                        *end += 1;
                    }
                });
            }
        }
    }
    let cache = !opt_off(options, "-cseslotcache");
    let mut uncached = Vec::new();
    let slot_free = if cache { slot_free } else { &mut uncached };
    let need_slots = if cache { has_slot_addr && has_loaded_root } else { root.contains(&LOADED) };
    if need_slots && has_load && has_store && !f.slots.is_empty() && slot_free.is_empty() && !opt_off(options, "-cseslot") {
        if cache { scratch_ready(slot_free, f.slots.len()); }
        slot_free.extend(uncaptured_slots(f, &scan_slots::<false>(f, false, Some(ndef)), summaries));
    }
    let may_alias = |a: VReg, b: VReg| -> bool {
        if a == b {
            return true;
        }
        let (ra, rb) = (root[a.0 as usize], root[b.0 as usize]);
        // an uncaptured noalias param's memory vs a pointer not derived from it
        let na_vs_loaded = |x: u64, y: u64| x >> 40 == 1 && y == LOADED && !captured.contains(&((x & 0xffff_ffff) as u32));
        if (na_vs_loaded(ra, rb) || na_vs_loaded(rb, ra)) && !no_noalias(options) {
            return false;
        }
        let slot_vs_loaded = |x: u64, y: u64| y == LOADED && x != 0 && x <= slot_free.len() as u64 && slot_free[(x - 1) as usize];
        if slot_vs_loaded(ra, rb) || slot_vs_loaded(rb, ra) {
            return false;
        }
        // otherwise LOADED is just unknown
        let (ra, rb) = (if ra == LOADED { 0 } else { ra }, if rb == LOADED { 0 } else { rb });
        !(ra != 0 && rb != 0 && ra != rb)
    };
    // Loop header `h` entered from `d`: is `v` only ever decreased inside the loop (each
    // in-loop definition is `v = w` with `w = v - c`, c > 0, guarded by `v > c-1`)? Then an
    // upper bound known when entering the loop holds at the header on every iteration.
    let sites = |v: VReg| {
        let (start, end) = runs.get(v.0 as usize).copied().unwrap_or_default();
        &def_sites[start as usize..end as usize]
    };
    let non_increasing = |blocks: &InstSlab, v: VReg, d: u32, h: u32| -> bool {
        for &(db, dk) in sites(v) {
            if dominates(db, d) {
                continue;
            }
            if !dominates(h, db) {
                return false;
            }
            let w = match blocks.insts(db as usize)[dk as usize] {
                Inst::Mov(_, w) => w,
                _ => return false,
            };
            // w's definition `w = v - c` with a guard on v dominating it
            let mut ok = false;
            if let Some(&(bi2, c)) = sub_defs.get(&(w, v)) {
                // a block on the dominator chain of bi2 entered by the true edge of
                // `v > k` (k >= c-1) or `v != 0` (c == 1)
                let mut xb = bi2;
                let mut guard = 0;
                while xb != h && guard < 1000 {
                    let p = dom.idom(xb);
                    if p == u32::MAX || p == xb {
                        break;
                    }
                    if npred[xb as usize] == 1 {
                        if let Term::Branch(cv, tt, _) = blocks[p as usize].term {
                            if tt == xb {
                                for i3 in blocks.insts(p as usize) {
                                    match i3 {
                                        Inst::ICmpI(Cond::Gt, false, cd, cx, k) if *cd == cv && *cx == v && *k >= c - 1 => ok = true,
                                        Inst::ICmpI(Cond::Ne, _, cd, cx, 0) if *cd == cv && *cx == v && c == 1 => ok = true,
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    xb = p;
                    guard += 1;
                }
            }
            if !ok {
                return false;
            }
        }
        true
    };
    let fx = &mut scratch.facts;
    fx.reset(nv);
    let mut changed = false;
    let mut cfg_changed = false;
    let mut term_renamed = false;
    let st = &mut scratch.state;
    st.reset(nv);
    let work = &mut scratch.work;
    scratch_ready(work, 1);
    work.push(CseWork::Enter(0, None, u32::MAX));
    // Reachability cache shared across all join blocks in the function (bitsets, never rebuilt per join).
    let rwords = (n + 63) / 64;
    let reaches_memo: std::cell::RefCell<FxHashMap<u32, Vec<u64>>> = Default::default();
    let mut has_fp_env: Option<bool> = None;
    while let Some(wk) = work.pop() {
        let (bi, edge, parent) = match wk {
            CseWork::Leave(mark, cse_mark) => {
                fx.rewind(mark);
                st.rewind(cse_mark);
                continue;
            }
            CseWork::Enter(b, e, p) => (b as usize, e, p),
        };
        // Only a sibling needs the state at this depth. A last child can
        // unwind straight to the next ancestor with an outstanding sibling.
        if matches!(work.last(), Some(CseWork::Enter(..))) {
            work.push(CseWork::Leave(fx.undo.len(), st.mark()));
        }
        st.recording = !work.is_empty();
        match edge {
            Some(None) => {}
            Some(Some((c, val, cmp))) => {
                // the branch fact of the edge, and range facts of an unsigned compare
                fx.set(0, c, Some(val), !single(c));
                if let Some(Cmp::R(cc, sg, x, y)) = cmp {
                    fx.rel.push((if val == 1 { cc } else { cc.not() }, sg, x, y));
                    fx.undo.push(FactUndo::PopRel);
                }
                if let Some(Cmp::K(cc, false, x, k)) = cmp {
                    let m = !single(x);
                    if (cc == Cond::Eq && val == 1) || (cc == Cond::Ne && val == 0) {
                        fx.set(0, x, Some(k), m);
                    }
                    // x <u k on the true edge of `x < k`, the false edge of `x >= k`
                    if (cc == Cond::Lt && val == 1) || (cc == Cond::Ge && val == 0) {
                        fx.tighten_ub(x, k, m);
                    }
                    if k != -1 && ((cc == Cond::Le && val == 1) || (cc == Cond::Gt && val == 0)) {
                        fx.tighten_ub(x, k.wrapping_add(1), m);
                    }
                    // x >u k on the true edge of `x > k`, the false edge of `x <= k`
                    if (cc == Cond::Gt && val == 1) || (cc == Cond::Le && val == 0) {
                        fx.tighten_lb(x, k, m);
                    }
                    if k != 0 && ((cc == Cond::Ge && val == 1) || (cc == Cond::Lt && val == 0)) {
                        fx.tighten_lb(x, k.wrapping_sub(1), m);
                    }
                    if k == 0 && ((cc == Cond::Ne && val == 1) || (cc == Cond::Eq && val == 0)) {
                        fx.tighten_lb(x, 0, m);
                    }
                }
            }
            None if parent != u32::MAX => {
                // a join: keep what cannot change on the way from the dominator `parent`
                let header = is_header[bi];
                // blocks reachable from a definition block (memoised across all joins): a definition
                // that `bi` dominates still reaches `bi` again when both sit in a loop, so it lies
                // on a path from `parent`
                let reaches_bi = |db: u32| -> bool {
                    if forward && db as usize >= bi { return false; }
                    let mut memo = reaches_memo.borrow_mut();
                    let seen = memo.entry(db).or_insert_with(|| {
                        let blocks = &f.blocks;
                        let mut seen = vec![0u64; rwords];
                        let mut stack: Vec<u32> = blocks[db as usize].term.succs(&f.ops).collect();
                        while let Some(x) = stack.pop() {
                            let xi = x as usize;
                            if seen[xi >> 6] & (1u64 << (xi & 63)) == 0 {
                                seen[xi >> 6] |= 1u64 << (xi & 63);
                                stack.extend(blocks[xi].term.succs(&f.ops));
                            }
                        }
                        seen
                    });
                    seen[bi >> 6] & (1u64 << (bi & 63)) != 0
                };
                let stable = |v: VReg| -> bool {
                    if v.0 == u32::MAX || single(v) {
                        return true;
                    }
                    if header {
                        return false;
                    }
                    let blocks = &f.blocks;
                    let mut prev = u32::MAX;
                    for &(db, _) in sites(v) {
                        if db == prev { continue; }
                        prev = db;
                        // a latch that only jumps back to the dominator redefines v before
                        // the next pass through there: the last pass to the join sees no def
                        let latch_to_here = matches!(blocks[db as usize].term, Term::Jump(t) if t == parent);
                        if !(dominates(db, parent) || (dominates(bi as u32, db) && !reaches_bi(db)) || latch_to_here) {
                            return false;
                        }
                    }
                    true
                };
                let fp_barrier = *has_fp_env.get_or_insert_with(|| any_inst(f, |i| matches!(i, Inst::FpEnv(true, _))));
                if has_multi || header {
                    st.retain_avail(|e| !e.is_load && (!fp_barrier || !cse_key_reads_fp_env(e.key)) && stable(e.val) && stable(e.ops[0]) && stable(e.ops[1]));
                    st.retain_copies(|(x, y)| stable(x) && stable(y));
                } else if fp_barrier {
                    st.retain_avail(|e| !e.is_load && !cse_key_reads_fp_env(e.key));
                } else {
                    st.retain_loads(|_| false);
                }
                fx.forget_rel(|v| !single(v));
                for idx in 0..fx.multi.len() {
                    let v = VReg(fx.multi[idx]);
                    if stable(v) {
                        continue;
                    }
                    fx.set(0, v, None, false);
                    fx.set(2, v, None, false);
                    if !(header && fx.ub[v.0 as usize].is_some() && non_increasing(&f.blocks, v, parent, bi as u32)) {
                        fx.set(1, v, None, false);
                    }
                }
            }
            None => {}
        }
        for k in 0..f.blocks[bi].n_insts() {
            let mut inst = f.blocks.insts(bi)[k];
            let mut ops = [VReg(CSE_NONE); 2];
            let mut copied = false;
            let look = |v: VReg| {
                let src = st.copy_source[v.0 as usize];
                if src.0 == CSE_NONE { v } else { src }
            };
            let mut inputs = ops.iter_mut();
            let expr = cse_expression(&inst, |v| {
                let src = look(v);
                copied |= src != v;
                *inputs.next().unwrap() = src;
                src
            });
            let mut multiple = false;
            let (dest, mut key) = if let Some((d, key)) = expr {
                (Some(d), Some(key))
            } else {
                if !st.copies.is_empty() {
                    inst.for_uses(&f.ops, |u| copied |= look(u) != u);
                }
                let mut dest = None;
                inst.for_defs(&f.ops, |d| multiple |= dest.replace(d).is_some());
                (dest, None)
            };
            let mut edited = copied && rename_uses(&mut f.ops, &mut inst, &look);
            let mut readonly = false;
            if inst.is_call() {
                let CallRef { callee, args, rets, .. } = f.ops.as_call(&inst).unwrap();
                // Only a live load or a possible pure call needs a summary.
                let small = rets.len() == 1 && args.len() <= 2;
                let summary = if summaries && (small || st.load_head != CSE_NONE) {
                    callee_summary(f, callee)
                } else {
                    IpSummary::UNKNOWN
                };
                readonly = summary.is_readonly();
                // A checked slice length is constant on the successful equality edge.
                if let Callee::Host(a) = callee {
                    if rets.is_empty() && args.len() == 3 && Some(a) == mem_fns().map(|m| m.0) {
                        if let Some(n) = fx.fact[args[2].0 as usize] {
                            if (0..=INLINE_COPY_MAX).contains(&n) {
                                inst = Inst::Copy(args[0], args[1], n as u32);
                                edited = true;
                            }
                        }
                    }
                } else if small && summary.is_pure() && summary.is_nounwind() && !invoke_call(f, bi, k) && !args.contains(&rets[0]) {
                    // The first call already ran, so it need not be speculatable.
                    ops[..args.len()].copy_from_slice(args);
                    key = match callee {
                        Callee::Fn(c) => Some(pure_call_key(c, args)),
                        Callee::Asm(a) => pure_asm.iter().position(|x| x == f.ops.asm(a)).map(|id| pure_asm_key(id, args)),
                        _ => None,
                    };
                }
            }
            if let Inst::ICmp(cc, sg, d, x, y) = inst {
                if let Some(result) = fx.known_rel(cc, sg, x, y) {
                    inst = Inst::Iconst(d, result as i64);
                    edited = true;
                    ops = [VReg(CSE_NONE); 2];
                    key = cse_key(&inst);
                }
            }
            // Both edges of a guard constrain the unsigned range. In particular,
            // the success edge of `len >= n` also proves a later `len < n` false.
            if let Inst::ICmpI(cc, false, d, y, k2) = inst {
                let lo = fx.lb[y.0 as usize].and_then(|b| (b as u64).checked_add(1)).unwrap_or(0);
                let hi = fx.ub[y.0 as usize].and_then(|b| (b as u64).checked_sub(1)).unwrap_or(u64::MAX);
                let k2 = k2 as u64;
                let result = match cc {
                    Cond::Lt if hi < k2 => Some(true),
                    Cond::Lt if lo >= k2 => Some(false),
                    Cond::Le if hi <= k2 => Some(true),
                    Cond::Le if lo > k2 => Some(false),
                    Cond::Gt if lo > k2 => Some(true),
                    Cond::Gt if hi <= k2 => Some(false),
                    Cond::Ge if lo >= k2 => Some(true),
                    Cond::Ge if hi < k2 => Some(false),
                    Cond::Eq | Cond::Ne if k2 < lo || k2 > hi => Some(cc == Cond::Ne),
                    Cond::Eq | Cond::Ne if lo == hi && lo == k2 => Some(cc == Cond::Eq),
                    _ => None,
                };
                if let Some(result) = result {
                    inst = Inst::Iconst(d, result as i64);
                    edited = true;
                    ops = [VReg(CSE_NONE); 2];
                    key = cse_key(&inst);
                }
            }
            let is_load = matches!(inst, Inst::Load(..) | Inst::VLoad(..));
            let cand = dest.filter(|d| !ops.contains(d));
            let mut replaced = false;
            if let (Some(d), Some(key)) = (cand, key) {
                // the same key with another result class is another value: a VExtract of one
                // lane as an integer (sign-extended) and as an f32
                if let Some((e, stored)) = st.lookup(key, f.vregs[d.0 as usize].cls(), &f.vregs) {
                    if e != d {
                        // (a stored value forwarded to a load is the loaded value itself)
                        if !stored && carries_nonnull(&inst) {
                            shared.push((d, e));
                        }
                        inst = match (fx.fact[e.0 as usize], &inst) {
                            // a narrow load of a value a store just wrote: the load reads only the
                            // stored low bytes, extended as the load says (the stored register may
                            // hold more: `store u8 [p], x; load u8 [p]` is `x as u8`, FUZZ
                            // f880dbd780695b33)
                            (_, Inst::Load(Mem::Int(n, sg), ..)) if stored && *n < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: 8 * *n, signed: *sg }), d, e),
                            (Some(x), _) => Inst::Iconst(d, x),
                            (None, _) => Inst::Mov(d, e),
                        };
                        edited = true;
                        replaced = true;
                    }
                }
            }
            match &inst {
                // a readonly callee writes no memory and runs no atomic access: the loads stand
                any_call!() if readonly => {}
                // an audited asm leaf writes only through the inputs its contract names: a load
                // of memory none of them can reach stands, as it would past stores through them
                i @ Inst::CallExt(_) if st.load_head != CSE_NONE && summaries && let Some((c, args)) = asm_contract(&f.ops, i) => {
                    st.retain_loads(|e| !args.iter().enumerate().any(|(j, &w)| asm_writes(c, j) && may_alias(e.ops[0], w)));
                }
                Inst::Store(m, base, off, v) => {
                    let (base, off, v, m) = (*base, *off as i64, *v, *m);
                    let sz = mem_size(m) as i64;
                    if st.load_head != CSE_NONE {
                        st.retain_loads(|e| {
                            let lb = e.ops[0];
                            if !may_alias(lb, base) {
                                return true;
                            }
                            if lb == base {
                                // same base: disjoint byte ranges survive
                                let lo = e.key[2] as i64;
                                let lsz = load_key_size(e.key[0]);
                                return lo + lsz <= off || off + sz <= lo;
                            }
                            false
                        });
                    }
                    // forward the stored value to later loads of the same cell (a full table
                    // forgets its oldest entry: the nearest expressions are the likely repeats)
                    let key = cse_key(&Inst::Load(m, VReg(0), base, off as i32)).unwrap();
                    st.push_avail(key, v, [base, v], true, keep_full);
                }
                Inst::FpEnv(true, _) => st.retain_avail(|e| !e.is_load && !cse_key_reads_fp_env(e.key)),
                i if st.load_head != CSE_NONE && is_mem_effect(i) => st.retain_loads(|_| false),
                _ => {}
            }
            // Replacements keep the destination.
            let mut invalidate = |d: VReg| {
                fx.clear(d);
                if !single(d) {
                    fx.forget_rel(|v| v == d);
                }
                st.invalidate_vreg(d);
            };
            if multiple {
                for_defs(&f.ops, &inst, invalidate);
            } else if let Some(d) = dest {
                invalidate(d);
            }
            if let Inst::IBinI(IOp::Sub, it, d, x, c) = inst {
                if !it.signed && c > 0 && fx.lb[x.0 as usize].is_some_and(|lb| lb >= c - 1) {
                    if let Some(bnd) = fx.ub[x.0 as usize] {
                        fx.tighten_ub(d, bnd, !single(d));
                    }
                }
            }
            if let Inst::Mov(d, s2) = inst {
                if d != s2 {
                    st.push_copy(d, s2);
                    // a copy inherits the source's bound (snapshot of the same value)
                    if let Some(bound) = fx.ub[s2.0 as usize] {
                        fx.tighten_ub(d, bound, !single(d));
                    }
                    if let Some(bound) = fx.lb[s2.0 as usize] {
                        fx.tighten_lb(d, bound, !single(d));
                    }
                }
            }
            if let (Some(d), false, Some(key)) = (cand, replaced, key) {
                st.push_avail(key, d, ops, is_load, keep_full);
            }
            if edited {
                f.blocks.at_mut(bi).set(k, inst);
                changed = true;
            }
        }
        let mut b = f.blocks.at_mut(bi);
        if !st.copies.is_empty() {
            let mut rename = |v: &mut VReg| {
                let src = st.copy_source[v.0 as usize];
                if src.0 != CSE_NONE {
                    term_renamed = true;
                    *v = src;
                }
            };
            match &mut b.term {
                Term::Branch(c, ..) => rename(c),
                t @ any_ret!() => t.vregs_mut(&mut f.ops, rename),
                _ => {}
            }
        }
        if let Term::Branch(c, t, e) = b.term {
            if let Some(x) = fx.fact[c.0 as usize] {
                b.term = Term::Jump(if x != 0 { t } else { e });
                cfg_changed = true;
                changed = true;
            }
        }
        // A compare is usually the last instruction. Only definitions
        // after it can invalidate the operands described by the edge.
        let cmp_of_cond = if let Term::Branch(c, _, _) = b.term {
            last_definition(&f.ops, b.insts(), c).and_then(|k| {
                let (_, cmp) = Cmp::of(&b.insts()[k])?;
                if cmp.reads(c) || !(matches!(cmp, Cmp::K(_, false, ..)) || rel_cmp && matches!(cmp, Cmp::R(..))) {
                    return None;
                }
                let mut overwritten = false;
                for i in &b.insts()[k + 1..] {
                    i.for_defs(&f.ops, |d| overwritten |= cmp.reads(d));
                }
                (!overwritten).then_some(cmp)
            })
        } else { None };
        for &ch in children[bi].iter().rev() {
            if pad[ch as usize] {
                continue;
            }
            let edge = if npred[ch as usize] == 1 {
                match b.term {
                    Term::Branch(c, t, e) if t != e && (ch == t || ch == e) => Some(Some((c, if ch == t { 1 } else { 0 }, cmp_of_cond))),
                    _ => Some(None),
                }
            } else {
                None
            };
            work.push(CseWork::Enter(ch, edge, bi as u32));
        }
    }
    intersect_nonnull(f, shared);
    intersect_ranges(f, shared);
    // A long sequence of stores can grow the history even with few registers.
    let history = st.avail.len().max(st.undo.len());
    guard.get(history);
    (changed, cfg_changed, term_renamed)
}

/// Compact CSE key of a pure single-result instruction (dest excluded).
/// Byte size of the load encoded in a `cse_key` tag word.
pub fn load_key_size(k0: u64) -> i64 {
    let mk = k0 >> 8;
    if mk & (1 << 16) != 0 {
        4
    } else if mk & (2 << 16) != 0 {
        8
    } else if mk & (4 << 16) != 0 {
        64
    } else {
        (mk & 0xff) as i64
    }
}

/// Value numbering of pure values over the dominator tree, without local_cse's bounded table
/// (48 values per path, sized for Rust functions): an instruction with a `cse_key` that is no load
/// and no constant, whose result and operands each have one definition, becomes a copy of the
/// result of an instruction with the same key and result class above it in the dominator tree
/// (simplify's copy propagation then removes the copy). Constants stay: they are rematerialised
/// and sunk to their uses. For generated code with long runs of repeated pure values: a Splash
/// kernel's lane extracts, which LICM gathers in the element loop's preheader (an app's largest x4
/// kernel extracted each lane of one product 216 times, all live through its 14k blocks).
/// Vector ops (VX, VX3, VFma, VSel, VShuffle) are numbered too, their constant operands by value
/// (each use has its own constant: a table's byte indices `h * splat(0x04040404) + splat(..)` of
/// two lookups were made twice). Returns whether anything changed.
pub fn gvn_pure(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut has_fp_env = false;
    for b in &f.blocks {
        for i in b.insts {
            has_fp_env |= matches!(i, Inst::FpEnv(true, _));
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    // vector ops are numbered with their constant operands by value: each use has its own
    // (rematerialised) constant, so `x * splat(k)` made twice reads two equal constants
    let mut konst: Vec<Option<u64>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
            match *i {
                Inst::VConst(d, k) if ndef[d.0 as usize] == 1 => konst[d.0 as usize] = Some(1 << 62 | k as u64),
                Inst::Iconst(d, k) if ndef[d.0 as usize] == 1 => konst[d.0 as usize] = Some(k as u64),
                _ => {}
            }
        }
    }
    // the calls of pure callees that cannot unwind (`Func::call_summaries`) are numbered too,
    // their constant arguments by value
    let site_sums = block_summaries(f);
    let pure_asm = if site_sums.is_empty() { Vec::new() } else { pure_asm_blocks(f) };
    let mut karg: Vec<Option<GvnArg>> = Vec::new();
    if !site_sums.is_empty() {
        karg = vec![None; nv];
        for b in &f.blocks {
            for i in b.insts {
                match *i {
                    Inst::Iconst(d, k) if ndef[d.0 as usize] == 1 => karg[d.0 as usize] = Some(GvnArg::IConst(k as u64)),
                    Inst::Fconst(d, k, w) if ndef[d.0 as usize] == 1 => karg[d.0 as usize] = Some(GvnArg::FConst(w, k)),
                    Inst::VConst(d, k) if ndef[d.0 as usize] == 1 => karg[d.0 as usize] = Some(GvnArg::VConst(k as u64)),
                    _ => {}
                }
            }
        }
    }
    let (_, kids) = crate::dom::dom_nodes(&crate::dom::idoms(f));
    let (blocks, vregs) = (&mut f.blocks, &f.vregs);
    let mut table: FxHashMap<(GvnKey, Cls), VReg> = FxHashMap::default();
    let mut undo: Vec<(GvnKey, Cls)> = Vec::new();
    // a numbered value's equal: its uses (all below it in the dominator tree) read the leader, so
    // the values made from it number equal too (`h * k` then `h * k + c`, twice)
    let mut leader: Vec<u32> = (0..nv as u32).collect();
    let mut marks: Vec<usize> = Vec::new();
    let (mut uses, mut defs) = (Vec::new(), Vec::new());
    let mut changed = false;
    let mut shared: Vec<(VReg, VReg)> = Vec::new();
    // (block, entering): a block's values are dropped when it is left, after its subtree
    let mut work: Vec<(u32, bool)> = vec![(0, true)];
    while let Some((bi, enter)) = work.pop() {
        if !enter {
            let m = marks.pop().unwrap_or(0);
            for k in undo.drain(m..) {
                table.remove(&k);
            }
            continue;
        }
        marks.push(undo.len());
        work.push((bi, false));
        let sums: &[(u32, IpSummary, bool)] = site_sums.get(bi as usize).map_or(&[], |v| v.as_slice());
        let mut b = blocks.at_mut(bi as usize);
        for k in 0..b.insts().len() {
            let mut stale = false;
            for_uses(&f.ops, &b.insts()[k], |u| stale |= leader[u.0 as usize] != u.0);
            if stale {
                b.set(k, rename(&mut f.ops, &b.insts()[k], &|r| VReg(leader[r.0 as usize])));
                changed = true;
            }
            let i = &b.insts()[k];
            if matches!(i, Inst::Load(..) | Inst::VLoad(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::VConst(..) | Inst::Addr(..) | Inst::FnAddr(..))
                || (has_fp_env && (reads_fp_env(i) || matches!(i, Inst::VFma(..) | Inst::VX(..) | Inst::VX3(..))))
            {
                continue;
            }
            // an operand: its constant (Iconst / VConst operands differ by value: tagged) or its vreg
            let o = |r: VReg| match konst[r.0 as usize] {
                Some(k) if vregs[r.0 as usize].cls() == Cls::V128 => (1u64 << 63) | k,
                _ => r.0 as u64,
            };
            let key = match *i {
                any_call!() if let Some(CallRef { callee: Callee::Fn(c), args, rets, .. }) = f.ops.as_call(i) => match sums.iter().find(|x| x.0 as usize == k) {
                    Some(&(_, s, true)) if rets.len() == 1 && s.is_pure() && s.is_nounwind() => GvnKey::PureCall(c, args.iter().map(|a| karg[a.0 as usize].unwrap_or(GvnArg::Reg(a.0))).collect()),
                    _ => continue,
                },
                any_call!() if let Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) = f.ops.as_call(i) => match (sums.iter().find(|x| x.0 as usize == k), pure_asm.iter().position(|x| x == f.ops.asm(a))) {
                    (Some(&(_, s, true)), Some(id)) if rets.len() == 1 && s.is_pure() && s.is_nounwind() => GvnKey::PureAsm(id as u32, args.iter().map(|a| karg[a.0 as usize].unwrap_or(GvnArg::Reg(a.0))).collect()),
                    _ => continue,
                },
                Inst::VX(op, _, a, b) => GvnKey::X(op, o(a), o(b), 0),
                Inst::VX3(op, _, a, b, c) => GvnKey::X(op, o(a), o(b), o(c)),
                Inst::VFma(np, na, keep, w, _, a, b, c) => GvnKey::Fma(np, na, keep, w, o(a), o(b), o(c)),
                Inst::VSel(_, m, a, b) => GvnKey::Sel(o(m), o(a), o(b)),
                Inst::VShuffle(_, a, b, k) => GvnKey::Shuf(o(a), o(b), *f.ops.shuffle(k)),
                _ => match cse_key(i) {
                    Some(k) => GvnKey::K(k),
                    None => continue,
                },
            };
            uses_defs(&f.ops, i, &mut uses, &mut defs);
            if defs.len() != 1 {
                continue;
            }
            let d = defs[0];
            if ndef[d.0 as usize] != 1 || uses.iter().any(|u| *u == d || ndef[u.0 as usize] != 1) {
                continue;
            }
            let key = (key, vregs[d.0 as usize].cls());
            match table.get(&key) {
                Some(&e) => {
                    if carries_nonnull(&b.insts()[k]) {
                        shared.push((d, e));
                    }
                    b.set(k, Inst::Mov(d, e));
                    leader[d.0 as usize] = e.0;
                    changed = true;
                }
                None => {
                    table.insert(key.clone(), d);
                    undo.push(key);
                }
            }
        }
        for &c in kids[bi as usize].iter().rev() {
            work.push((c, true));
        }
    }
    intersect_nonnull(f, &shared);
    changed
}

/// gvn_pure's value key: cse_key's, or a vector op with its operands (constants by value)
#[derive(Clone, PartialEq, Eq, Hash)]
enum GvnKey {
    /// a call of a pure callee: its slot and its arguments
    PureCall(u32, Box<[GvnArg]>),
    /// a call of a `pure, nomem` asm block: its number (`pure_asm_blocks`) and its inputs
    PureAsm(u32, Box<[GvnArg]>),
    K([u64; 3]),
    X(VX, u64, u64, u64),
    Fma(bool, bool, bool, bool, u64, u64, u64),
    Sel(u64, u64, u64),
    Shuf(u64, u64, [u8; 16]),
}

/// An argument of a `GvnKey::PureCall`: a vreg, or the constant a single-definition vreg holds
/// (each kind apart: an integer constant uses all 64 bits).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GvnArg {
    Reg(u32),
    IConst(u64),
    FConst(bool, u64),
    VConst(u64),
}

#[inline]
pub fn cse_key(i: &Inst) -> Option<[u64; 3]> {
    cse_expression(i, |v| v).map(|(_, key)| key)
}

// A numbered expression has one result and at most two register inputs.
// Visit those inputs in operand order while forming the key.
#[inline]
fn cse_expression(i: &Inst, mut read: impl FnMut(VReg) -> VReg) -> Option<(VReg, [u64; 3])> {
    fn it(t: &IntTy) -> u64 {
        t.bits as u64 | ((t.signed as u64) << 8)
    }
    fn cond(c: &Cond) -> u64 {
        *c as u64
    }
    let mut v = |r: &VReg| read(*r).0 as u64;
    let (d, key) = match i {
        Inst::Iconst(d, x) => (d, [1, *x as u64, 0]),
        Inst::Fconst(d, x, w) => (d, [2 | ((*w as u64) << 8), *x, 0]),
        Inst::IBin(o, t, d, a, b) => (d, [3 | ((*o as u64) << 8) | (it(t) << 16), v(a), v(b)]),
        Inst::IBinI(o, t, d, a, k) => (d, [4 | ((*o as u64) << 8) | (it(t) << 16), v(a), *k as u64]),
        Inst::INeg(t, d, a) => (d, [5 | (it(t) << 16), v(a), 0]),
        Inst::INot(t, d, a) => (d, [6 | (it(t) << 16), v(a), 0]),
        Inst::IBit(o, d, a) => (d, [19 | ((*o as u64) << 8), v(a), 0]),
        Inst::ICmp(c, s2, d, a, b) => (d, [7 | (cond(c) << 8) | ((*s2 as u64) << 16), v(a), v(b)]),
        Inst::ICmpI(c, s2, d, a, k) => (d, [8 | (cond(c) << 8) | ((*s2 as u64) << 16), v(a), *k as u64]),
        Inst::FBin(o, w, d, a, b) => (d, [9 | ((*o as u64) << 8) | ((*w as u64) << 16), v(a), v(b)]),
        Inst::FUnary(o, w, d, a) => (d, [10 | ((*o as u64) << 8) | ((*w as u64) << 16), v(a), 0]),
        Inst::FCmp(c, w, d, a, b) => (d, [11 | (cond(c) << 8) | ((*w as u64) << 16), v(a), v(b)]),
        Inst::Conv(c, d, a) => {
            let ck = match c {
                Conv::IntToInt(t) => 1 | (it(t) << 8),
                Conv::IntToF(t, w) => 2 | (it(t) << 8) | ((*w as u64) << 24),
                Conv::FToInt(w, t) => 3 | (it(t) << 8) | ((*w as u64) << 24),
                Conv::F32ToF64 => 4,
                Conv::F64ToF32 => 5,
                Conv::BitsToF(w) => 6 | ((*w as u64) << 8),
                Conv::FToBits(w) => 7 | ((*w as u64) << 8),
            };
            (d, [12 | (ck << 8), v(a), 0])
        }
        Inst::Load(m, d, b, o) => {
            let mk = match m {
                Mem::Int(n, s2) => *n as u64 | ((*s2 as u64) << 8),
                Mem::F32 => 1 << 16,
                Mem::F64 => 2 << 16,
            };
            (d, [13 | (mk << 8), v(b), *o as i64 as u64])
        }
        // a vector load (16, 32 or 64 bytes: load_key_size takes 64); the result class tells V128,
        // V256 and V512 apart where local_cse matches keys
        Inst::VLoad(d, b, o) => (d, [13 | ((4 << 16) << 8), v(b), *o as i64 as u64]),
        Inst::Addr(d, x) => (d, [14, x.id as u64, x.off as u64]),
        Inst::FnAddr(d, x) => (d, [15, *x as u64, 0]),
        Inst::VExtract(d, a, l) => (d, [16 | ((*l as u64) << 8), v(a), 0]),
        Inst::VConst(d, x) => (d, [17, *x as u64, 0]),
        Inst::VSplat(d, a) => (d, [18, v(a), 0]),
        _ => return None,
    };
    Some((*d, key))
}

/// Scalar replacement of stack slots. A slot qualifies when every use of its address -- the
/// SlotAddr vreg or an address derived from it by adding a constant (a field, an enum
/// payload) -- is the base of a load or store, an operand of a `Copy`, or another such
/// derivation. Its accessed cells (offset, kind) become vregs. Slots joined by copies form a
/// group with one cell layout in the group's coordinates (a copy of slot B at offset 4 into
/// slot A at offset 1 puts B's offset x at A's x - 3), so the chains of small aggregates
/// lowering makes (an Option built in one slot, copied to a temporary, its payload copied
/// into a field of the result) become register moves. A copy between a group and other
/// memory (a call's result slot, an out-pointer, a slice's bytes) becomes per-cell loads or
/// stores. Overlapping accesses become one unsigned integer cell only when every access
/// has the same offset and size, with different kinds handled by bit reinterpretation
/// or integer extension. Overlaps with different offsets or sizes stay in memory.
/// Groups with both incoming and outgoing memory copies tile unnamed bytes of each copied
/// range (at most 64 bytes) with integer cells, preserving padding through the copies.
/// Copies must not cut cells; these groups get a 16-cell copy budget instead of eight.
/// Most cells a group joined by copies may have (scalar pairs, Option/Result of a few fields).
pub const SROA_COPY_CELLS: usize = 8;

pub const SROA_COPY_IN_OUT_CELLS: usize = 16;

fn sroa_gap_piece(offset: i64, remaining: i64) -> u8 {
    let mut n = 8u8;
    while offset % i64::from(n) != 0 || i64::from(n) > remaining {
        n /= 2;
    }
    n
}

/// A 128-bit vector cell (VLoad/VStore) in sroa's cell table (no integer access is 16 bytes)
pub const SROA_V128: Mem = Mem::Int(16, false);

/// Bytes a vector load or store of `v` moves: 64 for a V512 value, 32 for a V256, else 16.
pub fn vec_bytes(vregs: &[VRegInfo], v: VReg) -> i64 {
    match vregs[v.0 as usize].cls() {
        Cls::V512 => 64,
        Cls::V256 => 32,
        _ => 16,
    }
}

#[derive(Clone, Copy)]
pub struct SroaCell {
    pub off: i64,
    pub mem: Mem,
    // Different kinds at the same offset and size share unsigned integer bits.
    pub widened: bool,
    // A 16-byte vector cell also accessed as its 32-bit lanes (f32 / 4-byte integer loads and
    // stores at lane offsets): those become VExtract / VInsert of the vector (LLVM SROA's vector
    // promotion; core::arch `_mm_setr_ps` / lane setters build a vector through memory).
    pub lanes: bool,
    // An integer cell (2, 4 or 8 bytes) also accessed in parts: narrower integer or float accesses
    // at offsets inside it (enum payloads: `Result<u64, String>`'s Ok word over the Err's three
    // u32 fields). A part reads as a shift and a narrowing of the cell, writes as a masked merge
    // (LLVM SROA's integer widening of an alloca slice).
    pub sub: bool,
}

// Group cells are disjoint and sorted. At most the two neighbours
// of the contained cells can straddle a boundary of [lo, hi).
fn sroa_cell_range(cells: &[SroaCell], lo: i64, hi: i64) -> (std::ops::Range<usize>, bool) {
    let first = cells.partition_point(|c| c.off < lo);
    let end = |c: &SroaCell| c.off + mem_size(c.mem) as i64;
    let past = first + cells[first..].partition_point(|c| end(c) <= hi);
    let cut = first != 0 && end(&cells[first - 1]) > lo || past < cells.len() && cells[past].off < hi;
    (first..past, cut)
}

#[derive(Clone, Copy)]
pub enum SroaReject {
    Escape,
    Overlap,
    KindMix,
    CopyCut,
    CopyCells,
    CopyInOut,
    Other,
}

#[derive(Default)]
pub struct SroaStats {
    // Early rejects are singleton candidates; copies coalesce the remaining candidates.
    pub candidates: usize,
    pub promoted: usize,
    pub rejects: [usize; 7],
}

pub fn sroa_reject_slot(ok: &mut [bool], sl: usize, why: SroaReject, stats: &mut Option<&mut SroaStats>) {
    if ok[sl] {
        ok[sl] = false;
        if let Some(s) = stats {
            s.rejects[why as usize] += 1;
        }
    }
}

relax_session::memo_local! {
    /// sroa's answer to "does this call keep or return a pointer passed as argument k?":
    /// set by the O3 driver from the callees' RIR (param_nocapture), None elsewhere
    static SROA_NOCAP: std::cell::RefCell<Option<Box<dyn Fn(Callee, usize) -> bool>>>;
}

pub fn sroa_nocapture(c: Callee, k: usize) -> bool {
    SROA_NOCAP.try_with(|q| q.borrow().as_ref().map_or(false, |f| f(c, k))).unwrap_or(false)
}

pub fn sroa(f: &mut Func) -> bool {
    sroa_with(f, false)
}

pub fn sroa_with(f: &mut Func, tile: bool) -> bool {
    sroa_with_scan(f, tile, None)
}

pub fn sroa_with_scan(f: &mut Func, tile: bool, scan: Option<&SlotScan>) -> bool {
    static STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let mut stats = STATS.get_or_init(|| std::env::var("RELAX_SROA_STATS").map_or(false, |v| v == "1"))
        .then(|| SroaStats { candidates: f.slots.len(), ..SroaStats::default() });
    let changed = sroa_from_scan(f, stats.as_mut(), tile, scan);
    if let Some(s) = stats {
        eprintln!("sroa {}: candidates={} promoted={} escape={} overlap={} kind-mix={} copy-cut={} copy-cells={} copy-in+out={} other={}",
            f.name(), s.candidates, s.promoted, s.rejects[0], s.rejects[1], s.rejects[2], s.rejects[3], s.rejects[4], s.rejects[5], s.rejects[6]);
    }
    changed
}

/// The escape call sites an escaped slot may have and still be promoted (each last-use site
/// costs a reachability walk).
const SROA_ESC_SITES: u32 = 12;

pub fn sroa_inner(f: &mut Func, stats: Option<&mut SroaStats>, tile: bool) -> bool {
    sroa_from_scan(f, stats, tile, None)
}

fn sroa_from_scan(f: &mut Func, mut stats: Option<&mut SroaStats>, tile: bool, scan: Option<&SlotScan>) -> bool {
    let scan = scan.filter(|sc| sc.sroa_compatible && stats.is_none());
    let nv = f.vregs.len();
    let ns = f.slots.len();
    if ns == 0 || scan.is_some_and(|sc| sc.accesses.is_empty())
        || scan.is_none() && stats.is_none() && !any_inst_of(f, op::SLOT_ADDR, |i| matches!(i, Inst::SlotAddr(..))) {
        return false;
    }
    // the cells' zero definitions go at the top of the entry block: it must not be a loop head
    let mut ops = 0;
    for b in f.blocks.headers() {
        ops |= b.op_mask();
        match b.term {
            Term::Jump(0) | Term::Branch(_, 0, _) | Term::Branch(_, _, 0) => {
                if let Some(s) = &mut stats {
                    s.rejects[SroaReject::Other as usize] = ns;
                }
                return false;
            }
            _ => {}
        }
    }
    if stats.is_none() && ops & (op::LOAD | op::STORE | op::COPY) == 0 { return false; }
    let mut guard = Scratch::take(SLOT_SCRATCH, true);
    let scratch = guard.get(nv.max(f.blocks.len()));
    let rel = &mut scratch.relevant;
    let other_uses = &mut scratch.other_uses;
    scratch_ready(rel, 1);
    scratch_ready(other_uses, 1);
    // A compatible scan resolved all addresses in program order and
    // recorded every slot access. Other uses are in its escape mask.
    let addr: &[(u32, i64)] = if let Some(sc) = scan {
        rel.extend_from_slice(&sc.accesses);
        &sc.vs
    } else {
        let ndef = reset_vec(&mut scratch.ndef, nv, 0u32);
        for p in &f.params {
            ndef[p.vreg.0 as usize] += 1;
        }
        // vreg -> (slot, offset) of the address it holds (SlotAddr / SlotAddr + k; a vreg defined
        // several times only by SlotAddr of one slot -- copies made by jump threading -- counts)
        const NO: (u32, i64) = (u32::MAX, 0);
        let addr = reset_vec(&mut scratch.addr, nv, NO);
        let slot_defs = reset_vec(&mut scratch.slot_defs, nv, (u32::MAX, 0)); // (slot, SlotAddr def count)
        // one scan: the instructions the phases below look at (`rel`, in block order) and the
        // operands of all the others and of the terminators (an address used there escapes)
        for (bi, b) in f.blocks.iter().enumerate() {
            for (k, i) in b.insts.iter().enumerate() {
                for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
                match i {
                    Inst::SlotAddr(d, sl) => {
                        let e = &mut slot_defs[d.0 as usize];
                        if e.0 == u32::MAX || e.0 == *sl {
                            *e = (*sl, e.1 + 1);
                        } else {
                            *e = (u32::MAX - 1, e.1 + 1);
                        }
                        rel.push((bi as u32, k as u32));
                    }
                    Inst::IBinI(IOp::Add, ..) | Inst::Mov(..) | Inst::Load(..) | Inst::VLoad(..) | Inst::Store(..) | Inst::VStore(..) | Inst::Copy(..) | any_call!() => rel.push((bi as u32, k as u32)),
                    _ => for_uses(&f.ops, i, |u| other_uses.push(u)),
                }
            }
            b.term.for_uses(&f.ops, |u| other_uses.push(u));
        }
        // Resolve in the original order. Only moves and offsets still missing
        // their base can gain information on either of the next two sweeps.
        let pending = &mut scratch.pending;
        scratch_ready(pending, 1);
        for &(bi, k) in rel.iter() {
            let (d, x, add) = match f.blocks.insts(bi as usize)[k as usize] {
                Inst::SlotAddr(d, sl) => {
                    if slot_defs[d.0 as usize] == (sl, ndef[d.0 as usize]) { addr[d.0 as usize] = (sl, 0); }
                    continue;
                }
                Inst::IBinI(IOp::Add, it, d, x, add) if it.bits == 64 => (d, x, add),
                Inst::Mov(d, x) if f.cls(d) == Cls::I => (d, x, 0),
                _ => continue,
            };
            if ndef[d.0 as usize] != 1 { continue; }
            let (sl, off) = addr[x.0 as usize];
            if sl == u32::MAX {
                pending.push((d, x, add));
            } else {
                addr[d.0 as usize] = (sl, off + add);
            }
        }
        for _ in 1..3 {
            let before = pending.len();
            pending.retain(|&(d, x, add)| {
                let (sl, off) = addr[x.0 as usize];
                if sl == u32::MAX { return true; }
                addr[d.0 as usize] = (sl, off + add);
                false
            });
            if pending.len() == before { break; }
        }
        addr
    };
    let at = |v: VReg| addr[v.0 as usize];
    // a slot qualifies when its addresses are only bases, copy operands or derivations
    let buf = &mut scratch.sroa;
    let ok = reset_vec(&mut buf.ok, ns, true);
    if let Some(sc) = scan {
        for (ok, &escaped) in ok.iter_mut().zip(&sc.esc_other) { *ok = !escaped; }
    }
    // slots whose address is passed to calls that are their last uses (an iterator handed
    // to its drop after the loop): the cells live in registers and are written back to the
    // slot right before such a call. Nothing touches the slot after it on any path, so no
    // pointer the callee may keep can see stale cells.
    struct Escape {
        sites: Vec<(u32, u32)>,
        last_access: Vec<(u32, u32)>,
    }
    let mut esc = Vec::new();
    let mut escapes: Vec<Escape> = Vec::new();
    let mut touched = false;
    let mut has_copy = false;
    // Keep just the accesses the remaining sweeps can act on.
    let mut kept = 0;
    for j in 0..rel.len() {
        let (bi, k) = rel[j];
        {
            let i = &f.blocks.insts(bi as usize)[k as usize];
            match i {
                Inst::Load(_, _, base, off) | Inst::VLoad(_, base, off) if at(*base).0 != u32::MAX => {
                    touched = true;
                    // an access outside the slot (a branch that is dead for this instance:
                    // the second word of a thin pointer) keeps the slot in memory, and so does a
                    // 32- or 64-byte vector access (a cell is at most 16 bytes)
                    let n = match *i {
                        Inst::Load(m, ..) => mem_size(m) as i64,
                        Inst::VLoad(d, ..) => vec_bytes(&f.vregs, d),
                        _ => unreachable!(),
                    };
                    let (sl, o) = at(*base);
                    if n > 16 || o + (*off as i64) < 0 || o + *off as i64 + n > f.slots[sl as usize].size as i64 {
                        sroa_reject_slot(ok, sl as usize, SroaReject::Other, &mut stats);
                    }
                }
                Inst::Store(_, base, off, v) | Inst::VStore(base, off, v) => {
                    if at(*base).0 != u32::MAX {
                        touched = true;
                        let n = if let Inst::Store(m, ..) = i { mem_size(*m) as i64 } else { vec_bytes(&f.vregs, *v) };
                        let (sl, o) = at(*base);
                        if n > 16 || o + (*off as i64) < 0 || o + *off as i64 + n > f.slots[sl as usize].size as i64 {
                            sroa_reject_slot(ok, sl as usize, SroaReject::Other, &mut stats);
                        }
                    }
                    // the stored value must not be an address itself
                    if at(*v).0 != u32::MAX {
                        sroa_reject_slot(ok, at(*v).0 as usize, SroaReject::Escape, &mut stats);
                    }
                    if at(*base).0 == u32::MAX { continue; }
                }
                Inst::Copy(d, s2, n) => {
                    if at(*d).0 == u32::MAX && at(*s2).0 == u32::MAX { continue; }
                    has_copy = true;
                    for v in [*d, *s2] {
                        let (sl, o) = at(v);
                        if sl != u32::MAX {
                            touched = true;
                            if o < 0 || o + *n as i64 > f.slots[sl as usize].size as i64 {
                                sroa_reject_slot(ok, sl as usize, SroaReject::Other, &mut stats);
                            }
                        }
                    }
                }
                Inst::SlotAddr(..) => continue,
                Inst::IBinI(IOp::Add, it, d, a, _) if it.bits == 64 && at(*d).0 != u32::MAX || at(*a).0 == u32::MAX => continue,
                Inst::Mov(d, a) if at(*d).0 != u32::MAX || at(*a).0 == u32::MAX => continue,
                any_call!() if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                    for u in args {
                        let sl = at(*u).0;
                        if sl == u32::MAX { continue; }
                        if esc.is_empty() { esc.resize(ns, usize::MAX); }
                        let index = &mut esc[sl as usize];
                        if *index == usize::MAX {
                            *index = escapes.len();
                            escapes.push(Escape { sites: Vec::new(), last_access: Vec::new() });
                        }
                        let e = &mut escapes[*index];
                        // Several arguments can name one slot at this call.
                        if e.sites.last() != Some(&(bi, k)) {
                            e.sites.push((bi, k));
                        }
                    }
                    if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                        if at(v).0 != u32::MAX {
                            sroa_reject_slot(ok, at(v).0 as usize, SroaReject::Escape, &mut stats);
                        }
                    }
                    continue;
                }
                _ => {
                    for_uses(&f.ops, i, |u| {
                        if at(u).0 != u32::MAX {
                            sroa_reject_slot(ok, at(u).0 as usize, SroaReject::Escape, &mut stats);
                        }
                    });
                    continue;
                }
            }
        }
        rel[kept] = (bi, k);
        kept += 1;
    }
    rel.truncate(kept);
    for u in other_uses.iter() {
        if at(*u).0 != u32::MAX {
            sroa_reject_slot(ok, at(*u).0 as usize, SroaReject::Escape, &mut stats);
        }
    }
    if has_copy && !esc.is_empty() {
        // An escaped slot stays out of copies: a copy is no access the last-use test below sees.
        for &(bi, k) in rel.iter() {
            if let Inst::Copy(d, s2, _) = &f.blocks.insts(bi as usize)[k as usize] {
                for v in [*d, *s2] {
                    let sl = at(v).0;
                    if sl != u32::MAX && esc[sl as usize] != usize::MAX {
                        sroa_reject_slot(ok, sl as usize, SroaReject::Escape, &mut stats);
                    }
                }
            }
        }
    }
    if !touched || !ok.iter().any(|x| *x) {
        if let Some(s) = &mut stats {
            s.rejects[SroaReject::Other as usize] += ok.iter().filter(|x| **x).count();
        }
        return false;
    }
    let mem_key = |m: Mem| -> u32 {
        match m {
            Mem::Int(n, sg) => n as u32 * 2 + sg as u32,
            Mem::F32 => 100,
            Mem::F64 => 101,
        }
    };
    // groups: union-find with offsets (slot offset x = root offset x + delta[slot])
    let root = &mut buf.root;
    scratch_ready(root, ns);
    root.extend(0..ns as u32);
    let delta = reset_vec(&mut buf.delta, ns, 0i64);
    // each group's cells are a range of one table
    let gcells = &mut buf.group_cells;
    scratch_ready(gcells, 1);
    let grange = reset_vec(&mut buf.group_range, ns, (0u32, 0u32));
    let in_group = |r: (u32, u32)| r.0 as usize..r.1 as usize;
    let has_esc = esc.iter().enumerate().any(|(sl, &index)| ok[sl] && index != usize::MAX);
    let forward = (has_copy || has_esc) && forward_only(f);
    let loop_depths;
    let depth = if forward {
        &reset_vec(&mut buf.depth, f.blocks.len(), 0)[..]
    } else if has_copy || has_esc {
        loop_depths = crate::regalloc::loop_depths(f, &crate::regalloc::reachable(f));
        &loop_depths[..]
    } else {
        &[]
    };
    let bad = reset_vec(&mut buf.bad, ns, None);
    let cells = &mut buf.cells;
    scratch_ready(cells, 1);
    let has_in = reset_vec(&mut buf.has_in, ns, false);
    let has_out = reset_vec(&mut buf.has_out, ns, false);
    let access_depth = reset_vec(&mut buf.access_depth, ns, 0u32);
    // (group, lo, hi, depth, internal): an internal copy becomes register moves.
    let copies = &mut buf.copies;
    scratch_ready(copies, 1);
    {
        fn find(p: &mut [u32], dl: &mut [i64], x: u32) -> (u32, i64) {
            // Accumulate the offset, then give every visited slot its
            // remaining distance to the root. No temporary path per lookup.
            let mut r = x;
            let mut acc = 0i64;
            while p[r as usize] != r {
                acc += dl[r as usize];
                r = p[r as usize];
            }
            let (mut y, mut remaining) = (x, acc);
            while p[y as usize] != r {
                let next = p[y as usize];
                let step = dl[y as usize];
                dl[y as usize] = remaining;
                remaining -= step;
                p[y as usize] = r;
                y = next;
            }
            (r, acc)
        }
        if has_copy {
            for &(bi, k) in rel.iter() {
                let i = &f.blocks.insts(bi as usize)[k as usize]; {
                    if let Inst::Copy(d, s2, _) = i {
                        let ((a, ao), (c, co)) = (at(*d), at(*s2));
                        if a != u32::MAX && c != u32::MAX && ok[a as usize] && ok[c as usize] {
                            // byte ao + x of a is byte co + x of c: pos_a(y) = pos_c(y - ao + co)
                            let (ra, da) = find(root, delta, a);
                            let (rc, dc) = find(root, delta, c);
                            // root coords: a's y -> y + da; c's z -> z + dc; need ao + da == co + dc
                            if ra == rc {
                                if ao + da != co + dc {
                                    bad[ra as usize] = Some(SroaReject::Other);
                                }
                            } else {
                                // hang ra under rc: ra's coords shift by k so that ao + da + k == co + dc
                                root[ra as usize] = rc;
                                delta[ra as usize] = co + dc - ao - da;
                                if let Some(s) = &mut stats {
                                    s.candidates -= 1;
                                }
                            }
                        }
                    }
                }
            }
            for sl in 0..ns {
                find(root, delta, sl as u32);
            }
            for sl in 0..ns {
                if let Some(why) = bad[sl] {
                    bad[root[sl] as usize] = Some(why);
                }
            }
        }
        // per group root: cells in root coordinates, copies in from / out to memory
        let okat = |v: VReg| -> Option<(u32, i64)> {
            let (sl, o) = at(v);
            if sl != u32::MAX && ok[sl as usize] {
                Some((sl, o))
            } else {
                None
            }
        };
        for &(bi, k) in rel.iter() {
            let i = &f.blocks.insts(bi as usize)[k as usize]; {
                match i {
                    Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) => {
                        if let Some((sl, o)) = okat(*base) {
                            cells.push((root[sl as usize], o + *off as i64 + delta[sl as usize], *m));
                            access_depth[root[sl as usize] as usize] = access_depth[root[sl as usize] as usize].max(depth.get(bi as usize).copied().unwrap_or(0));
                        }
                    }
                    Inst::VLoad(_, base, off) | Inst::VStore(base, off, _) => {
                        if let Some((sl, o)) = okat(*base) {
                            cells.push((root[sl as usize], o + *off as i64 + delta[sl as usize], SROA_V128));
                            access_depth[root[sl as usize] as usize] = access_depth[root[sl as usize] as usize].max(depth.get(bi as usize).copied().unwrap_or(0));
                        }
                    }
                    Inst::Copy(d, s2, n) => {
                        let (ga, gc) = (okat(*d), okat(*s2));
                        let internal = matches!((ga, gc), (Some((x, _)), Some((y, _))) if root[x as usize] == root[y as usize]);
                        if let Some((sl, o)) = ga {
                            let lo = o + delta[sl as usize];
                            copies.push((root[sl as usize], lo, lo + *n as i64, depth[bi as usize], internal));
                            if gc.is_none() {
                                has_in[root[sl as usize] as usize] = true;
                            }
                        }
                        if let Some((sl, o)) = gc {
                            let lo = o + delta[sl as usize];
                            copies.push((root[sl as usize], lo, lo + *n as i64, depth[bi as usize], internal));
                            if ga.is_none() {
                                has_out[root[sl as usize] as usize] = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        cells.sort_unstable_by_key(|c| (c.0, c.1, mem_key(c.2)));
        cells.dedup_by(|b, a| a.0 == b.0 && a.1 == b.1 && mem_key(a.2) == mem_key(b.2));
        // Maximal overlapping components, including different kinds at the same offset.
        // Adjacent (but disjoint) cells stay separate.
        let mut start = 0;
        while start < cells.len() {
            let (g, lo, m) = cells[start];
            let mut hi = lo + mem_size(m) as i64;
            let mut end = start + 1;
            let mut kind_mix = false;
            while end < cells.len() && cells[end].0 == g && cells[end].1 < hi {
                kind_mix |= cells[end].1 == cells[end - 1].1;
                hi = hi.max(cells[end].1 + mem_size(cells[end].2) as i64);
                end += 1;
            }
            let widened = end > start + 1;
            let size = hi - lo;
            // pure: every access is at lo with the cell's size (only the kind differs: bitcasts)
            let pure = cells[start..end].iter().all(|c| c.1 == lo && mem_size(c.2) as i64 == size);
            // lanes: one 16-byte vector access at lo, every other access a 32-bit lane of it
            let lanes = !pure
                && size == 16
                && cells[start..end].iter().any(|c| c.1 == lo && c.2 == SROA_V128)
                && cells[start..end].iter().all(|c| (c.1 == lo && c.2 == SROA_V128) || ((c.1 - lo) % 4 == 0 && matches!(c.2, Mem::F32 | Mem::Int(4, _))));
            // sub: an integer word of 2, 4 or 8 bytes at lo with every access (integer or float)
            // inside it, the word itself among them or not
            let sub = !pure && !lanes && matches!(size, 2 | 4 | 8)
                && cells[start..end].iter().all(|c| c.2 != SROA_V128 && c.1 >= lo && c.1 + mem_size(c.2) as i64 <= hi);
            let first = gcells.len() as u32;
            if lanes {
                gcells.push(SroaCell { off: lo, mem: SROA_V128, widened: false, lanes: true, sub: false });
            } else if sub {
                gcells.push(SroaCell { off: lo, mem: Mem::Int(size as u8, false), widened: true, lanes: false, sub: true });
            } else if !pure {
                bad[g as usize].get_or_insert(if kind_mix { SroaReject::KindMix } else { SroaReject::Overlap });
            } else {
                gcells.push(SroaCell { off: lo, mem: if widened { Mem::Int(size as u8, false) } else { m }, widened, lanes: false, sub: false });
            }
            let range = &mut grange[g as usize];
            if range.0 == range.1 { range.0 = first; }
            range.1 = gcells.len() as u32;
            start = end;
        }
        copies.sort_unstable();
        copies.dedup();
        // A group copied both ways must preserve even bytes that no scalar access names.
        // Split gaps at every copy endpoint so tiling itself never introduces a copy cut.
        let mut ci = 0;
        while ci < copies.len() {
            let g = copies[ci].0 as usize;
            let mut ce = ci + 1;
            while ce < copies.len() && copies[ce].0 as usize == g {
                ce += 1;
            }
            if has_in[g] && has_out[g] && bad[g].is_none() && !tile {
                bad[g] = Some(SroaReject::CopyInOut);
            } else if has_in[g] && has_out[g] && bad[g].is_none() {
                if copies[ci..ce].iter().any(|c| c.2 - c.1 > 64) {
                    bad[g] = Some(SroaReject::CopyInOut);
                } else {
                    let mut bounds: Vec<i64> = copies[ci..ce].iter().flat_map(|c| [c.1, c.2]).collect();
                    bounds.sort_unstable();
                    bounds.dedup();
                    let mut gaps = Vec::new();
                    let group = &gcells[in_group(grange[g])];
                    let mut k = 0;
                    let mut range = ci;
                    let mut covered_hi = i64::MIN;
                    for w in bounds.windows(2) {
                        let (lo, hi) = (w[0], w[1]);
                        while range < ce && copies[range].1 <= lo {
                            covered_hi = covered_hi.max(copies[range].2);
                            range += 1;
                        }
                        if hi > covered_hi {
                            continue;
                        }
                        let mut off = lo;
                        while off < hi {
                            while k < group.len() && group[k].off + mem_size(group[k].mem) as i64 <= off {
                                k += 1;
                            }
                            if k < group.len() && group[k].off <= off {
                                off = hi.min(group[k].off + mem_size(group[k].mem) as i64);
                                continue;
                            }
                            let end = group.get(k).map_or(hi, |c| hi.min(c.off));
                            while off < end {
                                let n = sroa_gap_piece(off, end - off);
                                gaps.push(SroaCell { off, mem: Mem::Int(n, false), widened: false, lanes: false, sub: false });
                                off += n as i64;
                            }
                        }
                    }
                    if !gaps.is_empty() {
                        // the filled group moves to the end of the table
                        let first = gcells.len();
                        gcells.extend_from_within(in_group(grange[g]));
                        gcells.extend(gaps);
                        gcells[first..].sort_unstable_by_key(|c| c.off);
                        grange[g] = (first as u32, gcells.len() as u32);
                    }
                    let group = &gcells[in_group(grange[g])];
                    // Each copy of a tiled group becomes one load or store per cell: narrow
                    // cells (a 16-byte group read bytewise) turn a two-word copy into 16 byte
                    // moves per copy (brotli ProcessCommandsInternal: +28% instructions). Keep
                    // the group in memory unless every copied range has at most two cells per
                    // 8-byte word (plus two for an unaligned tail).
                    let dense = copies[ci..ce].iter().all(|&(_, lo, hi, _, _)| {
                        let start = group.partition_point(|c| c.off < lo);
                        let n = group[start..].partition_point(|c| c.off < hi) as i64;
                        n <= (hi - lo + 7) / 8 * 2 + 2
                    });
                    if !dense {
                        bad[g] = Some(SroaReject::CopyCells);
                    }
                }
            }
            ci = ce;
        }
        // A copy may not cut a cell in two. Keep large copies intact unless
        // promotion removes accesses in a deeper loop: initialization of a
        // compound iterator should not keep its state in memory per element.
        for &(g, lo, hi, copy_depth, internal) in copies.iter() {
            let g = g as usize;
            let (range, cut) = sroa_cell_range(&gcells[in_group(grange[g])], lo, hi);
            if cut { bad[g].get_or_insert(SroaReject::CopyCut); }
            let cnt = range.len();
            let limit = if has_in[g] && has_out[g] { SROA_COPY_IN_OUT_CELLS } else { SROA_COPY_CELLS };
            // a copy inside the group becomes one register move per cell (coalesced away mostly):
            // only copies to or from memory cost a load / store per cell
            if !internal && cnt > limit && copy_depth >= access_depth[g] {
                bad[g].get_or_insert(SroaReject::CopyCells);
            }
        }
        // a sub-word cell lies whole inside every member slot that accesses a part of it (a
        // group member shorter than the cell -- a 12-byte slot reading 4 bytes of a word the
        // group holds at 8..16 -- has no register for it)
        if gcells.iter().any(|c| c.sub) {
            for &(bi, k) in rel.iter() {
                let (Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _)) = &f.blocks.insts(bi as usize)[k as usize] else { continue };
                let Some((sl, o)) = okat(*base) else { continue };
                let g = root[sl as usize] as usize;
                let roff = o + *off as i64 + delta[sl as usize];
                let group = &gcells[in_group(grange[g])];
                let past = group.partition_point(|c| c.off <= roff);
                let Some(c) = group[..past].last() else { continue };
                if !c.sub || roff + mem_size(*m) as i64 > c.off + mem_size(c.mem) as i64 { continue; }
                let lo = c.off - delta[sl as usize];
                if lo < 0 || lo + mem_size(c.mem) as i64 > f.slots[sl as usize].size as i64 {
                    bad[g].get_or_insert(SroaReject::KindMix);
                }
            }
        }
        if let Some(s) = &mut stats {
            for g in 0..ns {
                if ok[g] && root[g] as usize == g {
                    if let Some(why) = bad[g] {
                        s.rejects[why as usize] += 1;
                    }
                }
            }
        }
        // A copy between two candidates joined them above. Rejection
        // removes an entire connected component, so neither the cells nor
        // the external copies of a surviving group can change.
        for sl in 0..ns {
            if bad[root[sl] as usize].is_some() { ok[sl] = false; }
        }
    }
    // escaped slots: every escaping call must be a last use (no access of the slot after it,
    // on any path, the call's own block included)
    let mut esc_slots: Vec<u32> = Vec::new();
    #[derive(Clone, Copy)]
    enum CallAction { Flush, FlushReload }
    // (block, instruction, index into esc_slots, action), sorted into rewrite order below.
    let mut call_sites: Vec<(u32, u32, usize, CallAction)> = Vec::new();
    if has_esc {
        // Only the last access in each block matters. Calls also count as accesses,
        // but only loads and stores set the loop depth for the reload decision.
        for &(bi, k) in rel.iter() {
            let (Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _)) =
                &f.blocks.insts(bi as usize)[k as usize] else { continue };
            let sl = at(*base).0 as usize;
            if !ok[sl] { continue; }
            let Some(e) = escapes.get_mut(esc[sl]) else { continue };
            if let Some((b, last)) = e.last_access.last_mut() {
                if *b == bi {
                    *last = k;
                    continue;
                }
            }
            e.last_access.push((bi, k));
        }
        let nb = f.blocks.len();
        let mut last = vec![(u32::MAX, 0u32); nb];
        let mut seen = vec![u32::MAX; nb];
        let mut stack = Vec::new();
        for sl in 0..ns {
            if !ok[sl] { continue; }
            let Some(e) = escapes.get(esc[sl]) else { continue };
            // few escape sites only (each last-use site costs a reachability walk; no-capture
            // sites are cheap: a Vec's push loop has a few grow calls)
            if e.sites.len() > SROA_ESC_SITES as usize {
                sroa_reject_slot(ok, sl, SroaReject::Escape, &mut stats);
                continue;
            }
            let mut acc_depth = 0;
            for &(bi, k) in &e.last_access {
                last[bi as usize] = (sl as u32, k);
                acc_depth = acc_depth.max(depth[bi as usize]);
            }
            for &(bi, k) in &e.sites {
                let access = &mut last[bi as usize];
                if access.0 != sl as u32 || access.1 < k {
                    *access = (sl as u32, k);
                }
            }
            // With forward edges, no path past this block can reach another access.
            let last_block = if forward {
                e.sites.last().unwrap().0.max(e.last_access.last().map_or(0, |a| a.0)) as usize
            } else { nb };
            let mut good = true;
            let start = call_sites.len();
            'sites: for &(bi, k) in &e.sites {
                let (bi, k) = (bi as usize, k as usize);
                // a call that keeps no pointer to the slot (O3: proven from the callee's
                // RIR): the cells are written back before it and read again after it, so the
                // slot may be used afterwards (the iterator / Vec handed to a non-inlined
                // spec_extend ahead of the loop that then runs on registers)
                // ... and only when the call runs less often than the slot's accesses: a flush and
                // reload per call in the slot's own loop costs more than the memory traffic it
                // saves (bench_rt sort_ints / shape got slower with calls inside the hot loop)
                let nocap = depth[bi] < acc_depth
                    && match &f.blocks.insts(bi)[k] {
                        _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(&f.blocks.insts(bi)[k]) => args.iter().enumerate().all(|(j, a)| at(*a).0 != sl as u32 || (at(*a).1 == 0 && sroa_nocapture(c, j))),
                        _ => false,
                    };
                if nocap {
                    call_sites.push((bi as u32, k as u32, esc_slots.len(), CallAction::FlushReload));
                    continue;
                }
                call_sites.push((bi as u32, k as u32, esc_slots.len(), CallAction::Flush));
                if last[bi].1 as usize > k {
                    good = false;
                    break 'sites;
                }
                if bi == last_block { continue; }
                // A finished walk for this slot found no reachable access, so later
                // sites can skip it. An edge back to the call itself must still fail.
                stack.clear();
                stack.extend(f.blocks[bi].term.succs(&f.ops));
                while let Some(x) = stack.pop() {
                    let x = x as usize;
                    if last[x].0 == sl as u32 {
                        good = false;
                        break 'sites;
                    }
                    if x > last_block || seen[x] == sl as u32 { continue; }
                    seen[x] = sl as u32;
                    stack.extend(f.blocks[x].term.succs(&f.ops));
                }
            }
            if good {
                esc_slots.push(sl as u32);
            } else {
                sroa_reject_slot(ok, sl, SroaReject::Escape, &mut stats);
                call_sites.truncate(start);
            }
        }
    }
    drop((escapes, esc));
    if let Some(s) = &mut stats {
        s.promoted = (0..ns).filter(|&sl| ok[sl] && root[sl] as usize == sl).count();
    }
    if !ok.iter().any(|x| *x) {
        return false;
    }
    // Cells are disjoint and sorted, so the cells contained in a member
    // slot form one contiguous interval, with consecutive registers.
    let slot_regs = reset_vec(&mut buf.slot_regs, ns, (0usize, 0usize, 0u32));
    let base = f.vregs.len() as u32;
    for sl in 0..ns {
        if !ok[sl] {
            continue;
        }
        let g = root[sl] as usize;
        let lo = delta[sl];
        let hi = delta[sl] + f.slots[sl].size as i64;
        let cells = &gcells[in_group(grange[g])];
        let (range, _) = sroa_cell_range(cells, lo, hi);
        slot_regs[sl] = (range.start, range.len(), f.vregs.len() as u32);
        for c in &cells[range] {
            if c.sub { f.used_features |= IrFeature::SroaSubCell.bit(); }
            f.vreg(match c.mem {
                SROA_V128 => Cls::V128,
                Mem::F32 => Cls::F32,
                Mem::F64 => Cls::F64,
                Mem::Int(..) => Cls::I,
            });
        }
    }
    let ncell = f.vregs.len() - base as usize;
    let registers = |sl: u32| {
        let (start, count, first) = slot_regs[sl as usize];
        let g = root[sl as usize] as usize;
        gcells[in_group(grange[g])][start..start + count].iter().zip((first..).map(VReg))
    };
    let esc_addr: Vec<(u32, VReg)> = esc_slots.into_iter().map(|sl| (sl, f.vreg(Cls::I))).collect();
    let cell_reg = |sl: u32, k: usize| {
        let (start, count, first) = slot_regs[sl as usize];
        assert!(k.wrapping_sub(start) < count, "sroa cell outside its slot");
        VReg(first + (k - start) as u32)
    };
    // Every promoted access names an entire cell, including mixed-kind scalar accesses.
    let cell_at = |sl: u32, roff: i64| -> (VReg, SroaCell) {
        let g = root[sl as usize] as usize;
        // a lane access names the vector cell that contains it
        let group = &gcells[in_group(grange[g])];
        let k = match group.binary_search_by_key(&roff, |c| c.off) {
            Ok(k) => k,
            Err(k) if k > 0 && group[k - 1].lanes && roff < group[k - 1].off + 16 => k - 1,
            Err(k) if k > 0 && group[k - 1].sub && roff < group[k - 1].off + mem_size(group[k - 1].mem) as i64 => k - 1,
            Err(_) => panic!("sroa cell"),
        };
        (cell_reg(sl, k), group[k])
    };
    let cell = |sl, roff| cell_at(sl, roff).0;
    let okat = |v: VReg| -> Option<(u32, i64)> {
        let (sl, o) = at(v);
        if sl != u32::MAX && ok[sl as usize] {
            Some((sl, o + delta[sl as usize]))
        } else {
            None
        }
    };
    // only blocks with an access of a replaced slot are rebuilt
    let touches = |i: &Inst| -> bool {
        match i {
            Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::Store(_, base, _, _) | Inst::VStore(base, _, _) => okat(*base).is_some(),
            Inst::Copy(d, s2, _) => okat(*d).is_some() || okat(*s2).is_some(),
            _ => false,
        }
    };
    let dirty = reset_vec(&mut buf.dirty, f.blocks.len(), false);
    // Visit each call's slots once in slot order, preserving flush and reload order.
    call_sites.sort_unstable_by_key(|&(bi, k, index, _)| (bi, k, index));
    let mut next_site = 0;
    for &(bi, ..) in &call_sites {
        dirty[bi as usize] = true;
    }
    for &(bi, k) in rel.iter() {
        if !dirty[bi as usize] && touches(&f.blocks.insts(bi as usize)[k as usize]) {
            dirty[bi as usize] = true;
        }
    }
    // a reload site's cells, read back from the slot after the call (as many as the flush wrote)
    let reload = |sl: u32, a: VReg, out: &mut Vec<Inst>| {
        for (&SroaCell { off, mem: m, .. }, r) in registers(sl) {
            let o = (off - delta[sl as usize]) as i32;
            out.push(if m == SROA_V128 { Inst::VLoad(r, a, o) } else { Inst::Load(m, r, a, o) });
        }
    };
    // invoked reload sites: the reloads go on both edges (blocks made below)
    let mut edge_reloads: Vec<(usize, u32, VReg)> = Vec::new();
    // Integer temporaries of sub-cell accesses and record fills, added after the rewrite.
    let nv0 = f.vregs.len() as u32;
    let mut tmps = Vec::new();
    let mut tmp = || {
        let r = VReg(nv0 + tmps.len() as u32);
        tmps.push(Cls::I);
        r
    };
    #[derive(Clone, Copy)]
    enum SubPackStep {
        Start { acc: VReg },
        Mid { acc_in: VReg, acc_out: VReg },
        Finish { acc_in: VReg, acc_out: VReg },
    }
    let use_sroapack = !crate::stats::opt_env_off("-sroapack");
    let any_sub = use_sroapack && gcells.iter().any(|c| c.sub && matches!(mem_size(c.mem), 2 | 4 | 8));
    let (out, pos) = (&mut buf.insts, &mut buf.pos);
    scratch_ready(out, 1);
    scratch_ready(pos, 1);
    let mut pack_steps: Vec<Option<SubPackStep>> = Vec::new();
    for bi in (0..f.blocks.len()).filter(|&bi| dirty[bi]) {
        let mut b = f.blocks.at_mut(bi);
        // Identify runs of disjoint partial stores that cover all bytes [0..W) of a c.sub cell
        // without any intervening read, flush, call, or trap.
        pack_steps.clear();
        if any_sub {
            let mut trackers: Vec<(VReg, u8, Vec<usize>)> = Vec::new();
            for (k, i) in b.insts().iter().enumerate() {
                match i {
                    any_call!() | Inst::Fence(..) => trackers.clear(),
                    Inst::Copy(d, s2, _) if okat(*d).is_some() || okat(*s2).is_some() => trackers.clear(),
                    Inst::Load(_, _, base, off) if okat(*base).is_some() => {
                        let (sl, o) = okat(*base).unwrap();
                        let (r, _) = cell_at(sl, o + *off as i64);
                        trackers.retain(|t| t.0 != r);
                    }
                    Inst::VLoad(_, base, off) | Inst::VStore(base, off, _) if okat(*base).is_some() => {
                        let (sl, o) = okat(*base).unwrap();
                        let r = cell(sl, o + *off as i64);
                        trackers.retain(|t| t.0 != r);
                    }
                    Inst::Store(m, base, off, _) if okat(*base).is_some() => {
                        let (sl, o) = okat(*base).unwrap();
                        let (r, c) = cell_at(sl, o + *off as i64);
                        let cell_w = mem_size(c.mem) as u32;
                        if !c.lanes && c.sub && matches!(cell_w, 2 | 4 | 8) && (o + *off as i64 != c.off || mem_size(*m) != mem_size(c.mem)) {
                            let k_off = (o + *off as i64 - c.off) as u32;
                            let n = mem_size(*m) as u32;
                            let bm = (((1u16 << n) - 1) << k_off) as u8;
                            let full = ((1u16 << cell_w) - 1) as u8;
                            let idx = match trackers.iter().position(|t| t.0 == r) {
                                Some(idx) => {
                                    if trackers[idx].1 & bm != 0 {
                                        trackers[idx].1 = 0;
                                        trackers[idx].2.clear();
                                    }
                                    idx
                                }
                                None => {
                                    trackers.push((r, 0, Vec::new()));
                                    trackers.len() - 1
                                }
                            };
                            trackers[idx].1 |= bm;
                            trackers[idx].2.push(k);
                            if trackers[idx].1 == full && trackers[idx].2.len() >= 2 {
                                let (_, _, indices) = trackers.swap_remove(idx);
                                if pack_steps.is_empty() {
                                    pack_steps.resize(b.insts().len(), None);
                                }
                                let m = indices.len();
                                let mut accs = Vec::with_capacity(m);
                                for _ in 0..m {
                                    accs.push(tmp());
                                }
                                pack_steps[indices[0]] = Some(SubPackStep::Start { acc: accs[0] });
                                for j in 1..m - 1 {
                                    pack_steps[indices[j]] = Some(SubPackStep::Mid { acc_in: accs[j - 1], acc_out: accs[j] });
                                }
                                pack_steps[indices[m - 1]] = Some(SubPackStep::Finish { acc_in: accs[m - 2], acc_out: accs[m - 1] });
                            }
                        } else {
                            trackers.retain(|t| t.0 != r);
                        }
                    }
                    _ => {}
                }
            }
        }
        let ninst = b.insts().len();
        out.clear();
        pos.clear();
        out.reserve(ninst);
        pos.reserve(ninst);
        for (k, (&i, p)) in b.insts().iter().zip(b.pos()).enumerate() {
            match &i {
                Inst::Load(m, d, base, off) if okat(*base).is_some() => {
                    let (sl, o) = okat(*base).unwrap();
                    let (r, c) = cell_at(sl, o + *off as i64);
                    if c.lanes {
                        let lane = ((o + *off as i64 - c.off) / 4) as u8;
                        out.push(Inst::VExtract(*d, r, lane));
                        if *m == Mem::Int(4, false) {
                            pos.push(p);
                            out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: 32, signed: false }), *d, *d));
                        }
                    } else if c.sub && (o + *off as i64 != c.off || mem_size(*m) != mem_size(c.mem)) {
                        // a part: the cell shifted down to it, narrowed to its width
                        let k = (o + *off as i64 - c.off) as u32;
                        let n = mem_size(*m) as u8;
                        let t = if k == 0 { r } else {
                            let t = tmp();
                            out.push(Inst::IBinI(IOp::Shr, IntTy { bits: 64, signed: false }, t, r, 8 * k as i64));
                            pos.push(p);
                            t
                        };
                        match *m {
                            Mem::Int(_, signed) => out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: n * 8, signed }), *d, t)),
                            Mem::F32 | Mem::F64 => {
                                let u = tmp();
                                out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: n * 8, signed: false }), u, t));
                                pos.push(p);
                                out.push(Inst::Conv(Conv::BitsToF(*m == Mem::F64), *d, u));
                            }
                        }
                    } else if c.widened {
                        out.push(match *m {
                            Mem::Int(n, signed) if n < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: n * 8, signed }), *d, r),
                            Mem::Int(..) => Inst::Mov(*d, r),
                            Mem::F32 | Mem::F64 => Inst::Conv(Conv::BitsToF(*m == Mem::F64), *d, r),
                        });
                    } else {
                        out.push(Inst::Mov(*d, r));
                    }
                    pos.push(p);
                }
                Inst::VLoad(d, base, off) if okat(*base).is_some() => {
                    let (sl, o) = okat(*base).unwrap();
                    out.push(Inst::Mov(*d, cell(sl, o + *off as i64)));
                    pos.push(p);
                }
                Inst::VStore(base, off, v) if okat(*base).is_some() => {
                    let (sl, o) = okat(*base).unwrap();
                    out.push(Inst::Mov(cell(sl, o + *off as i64), *v));
                    pos.push(p);
                }
                Inst::Store(m, base, off, v) if okat(*base).is_some() => {
                    let (sl, o) = okat(*base).unwrap();
                    let (r, c) = cell_at(sl, o + *off as i64);
                    if c.lanes {
                        out.push(Inst::VInsert(r, r, ((o + *off as i64 - c.off) / 4) as u8, *v));
                    } else if c.sub && (o + *off as i64 != c.off || mem_size(*m) != mem_size(c.mem)) {
                        // a part: its bits merged into the cell, the rest of the cell kept
                        let k_off = (o + *off as i64 - c.off) as u32;
                        let n = mem_size(*m) as u32;
                        let bits = match m {
                            Mem::F32 | Mem::F64 => { let b = tmp(); out.push(Inst::Conv(Conv::FToBits(*m == Mem::F64), b, *v)); pos.push(p); b }
                            Mem::Int(..) => *v,
                        };
                        if let Some(step) = pack_steps.get(k).copied().flatten() {
                            match step {
                                SubPackStep::Start { acc } => {
                                    if k_off == 0 {
                                        out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: (n * 8) as u8, signed: false }), acc, bits));
                                    } else {
                                        let z = tmp();
                                        out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: (n * 8) as u8, signed: false }), z, bits));
                                        pos.push(p);
                                        out.push(Inst::IBinI(IOp::Shl, IntTy { bits: 64, signed: false }, acc, z, 8 * k_off as i64));
                                    }
                                }
                                SubPackStep::Mid { acc_in, acc_out } => {
                                    let z = tmp();
                                    out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: (n * 8) as u8, signed: false }), z, bits));
                                    pos.push(p);
                                    let sh = if k_off == 0 { z } else { let t = tmp(); out.push(Inst::IBinI(IOp::Shl, IntTy { bits: 64, signed: false }, t, z, 8 * k_off as i64)); pos.push(p); t };
                                    out.push(Inst::IBin(IOp::Or, IntTy { bits: 64, signed: false }, acc_out, acc_in, sh));
                                }
                                SubPackStep::Finish { acc_in, acc_out } => {
                                    let z = tmp();
                                    out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: (n * 8) as u8, signed: false }), z, bits));
                                    pos.push(p);
                                    let sh = if k_off == 0 { z } else { let t = tmp(); out.push(Inst::IBinI(IOp::Shl, IntTy { bits: 64, signed: false }, t, z, 8 * k_off as i64)); pos.push(p); t };
                                    out.push(Inst::IBin(IOp::Or, IntTy { bits: 64, signed: false }, acc_out, acc_in, sh));
                                    pos.push(p);
                                    out.push(Inst::Mov(r, acc_out));
                                }
                            }
                        } else {
                            let z = tmp();
                            out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: (n * 8) as u8, signed: false }), z, bits));
                            pos.push(p);
                            let sh = if k_off == 0 { z } else { let t = tmp(); out.push(Inst::IBinI(IOp::Shl, IntTy { bits: 64, signed: false }, t, z, 8 * k_off as i64)); pos.push(p); t };
                            let mask = !((((1u128 << (8 * n)) - 1) << (8 * k_off)) as u64);
                            let mk = tmp();
                            out.push(Inst::Iconst(mk, mask as i64));
                            pos.push(p);
                            let kept = tmp();
                            out.push(Inst::IBin(IOp::And, IntTy { bits: 64, signed: false }, kept, r, mk));
                            pos.push(p);
                            out.push(Inst::IBin(IOp::Or, IntTy { bits: 64, signed: false }, r, kept, sh));
                        }
                    } else if c.widened {
                        out.push(match m {
                            Mem::F32 | Mem::F64 => Inst::Conv(Conv::FToBits(*m == Mem::F64), r, *v),
                            Mem::Int(..) => Inst::Mov(r, *v),
                        });
                    } else {
                        out.push(match m {
                            Mem::Int(n, sg) if *n < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: *n * 8, signed: *sg }), r, *v),
                            _ => Inst::Mov(r, *v),
                        });
                    }
                    pos.push(p);
                }
                Inst::Copy(d, s2, n) if okat(*d).is_some() || okat(*s2).is_some() => {
                    let (da, sa) = (okat(*d), okat(*s2));
                    // the group's cells inside the copied range, in root coordinates
                    let (g, lo) = match (da, sa) {
                        (Some((sl, o)), _) => (root[sl as usize] as usize, o),
                        (None, Some((sl, o))) => (root[sl as usize] as usize, o),
                        _ => unreachable!(),
                    };
                    // The union step aligned both ends of internal copies
                    // in group coordinates. Each uses the same cell index.
                    debug_assert!(sa.is_none_or(|(sl, o)| root[sl as usize] as usize == g && o == lo));
                    let end = lo + i64::from(*n);
                    let (range, _) = sroa_cell_range(&gcells[in_group(grange[g])], lo, end);
                    for j in range {
                        let SroaCell { off, mem: m, .. } = gcells[in_group(grange[g])][j];
                        let rel = off - lo; // byte offset inside the copied range
                        out.push(match (da, sa) {
                            (Some((dsl, _)), Some((ssl, _))) => Inst::Mov(cell_reg(dsl, j), cell_reg(ssl, j)),
                            (Some((dsl, _)), None) if m == SROA_V128 => Inst::VLoad(cell_reg(dsl, j), *s2, rel as i32),
                            (None, Some((ssl, _))) if m == SROA_V128 => Inst::VStore(*d, rel as i32, cell_reg(ssl, j)),
                            (Some((dsl, _)), None) => Inst::Load(m, cell_reg(dsl, j), *s2, rel as i32),
                            (None, Some((ssl, _))) => Inst::Store(m, *d, rel as i32, cell_reg(ssl, j)),
                            _ => unreachable!(),
                        });
                        pos.push(p);
                    }
                }
                any_call!() if next_site < call_sites.len() => {
                    let start = next_site;
                    while let Some(&(sb, sk, ..)) = call_sites.get(next_site) {
                        if sb as usize != bi || sk as usize != k { break; }
                        next_site += 1;
                    }
                    let sites = &call_sites[start..next_site];
                    for &(_, _, index, _) in sites {
                        let (sl, a) = esc_addr[index];
                        for (&SroaCell { off, mem: m, .. }, r) in registers(sl) {
                            let o = (off - delta[sl as usize]) as i32;
                            out.push(if m == SROA_V128 { Inst::VStore(a, o, r) } else { Inst::Store(m, a, o, r) });
                            pos.push(p);
                        }
                    }
                    out.push(i);
                    pos.push(p);
                    for &(_, _, index, action) in sites {
                        if matches!(action, CallAction::Flush) { continue; }
                        let (sl, a) = esc_addr[index];
                        if k + 1 == ninst && matches!(b.term, Term::Invoke(..)) {
                            edge_reloads.push((bi, sl, a));
                        } else {
                            let n0 = out.len();
                            reload(sl, a, out);
                            pos.extend(std::iter::repeat(p).take(out.len() - n0));
                        }
                    }
                }
                _ => {
                    out.push(i);
                    pos.push(p);
                }
            }
        }
        b.replace(out, pos);
    }
    debug_assert_eq!(next_site, call_sites.len());
    f.vregs.extend(tmps.into_iter().map(VRegInfo::from));
    // an invoked no-capture call: its normal and unwind successors each get a block that
    // reloads the cells first (the callee may have written the slot before unwinding)
    for sls in edge_reloads.chunk_by(|a, b| a.0 == b.0) {
        let bi = sls[0].0;
        let Term::Invoke(n, u) = f.blocks[bi].term else { continue };
        let p = f.blocks.term_pos(bi);
        let mut targets = [n, u];
        for t in targets.iter_mut() {
            let mut insts = Vec::new();
            for &(_, sl, a) in sls {
                reload(sl, a, &mut insts);
            }
            let np = insts.len();
            let nb = f.blocks.len() as u32;
            f.blocks.push(BlockBuf { insts, pos: vec![p; np], term: Term::Jump(*t), term_pos: p, count: -1.0 });
            *t = nb;
        }
        f.blocks[bi].term = Term::Invoke(targets[0], targets[1]);
    }
    if !esc_addr.is_empty() {
        let mut b0 = f.blocks.at_mut(0);
        let p0 = b0.pos().first().unwrap_or(0);
        b0.splice(0..0, esc_addr.iter().map(|&(sl, v)| Inst::SlotAddr(v, sl)), p0);
    }
    sroa_late_zeros(f, base, ncell, dirty);
    true
}

/// sroa's cells read zero until written, as if zeroed at the entry, but each zero is defined only
/// where it is needed: on the edges where a path that wrote the cell nowhere meets the cell live
/// and written on another path (at the end of the unwritten predecessor), and right before a read
/// that no write can reach on any path (on a vreg of its own). Every read sees what it saw with
/// the zeros at the entry, and every path to a read still defines the cell, but its live range
/// starts at its writes and those edges. Zeros at the entry kept each cell live from there to its
/// last read: a call writes all of a result's cells and the error
/// return copies them out whole, so every padding cell of every such result was live through
/// the function, spilled, and zero-filled by each call's prologue (`KnotVector::find_span`: 80
/// cells, 78 stack words). Only rewritten blocks and newly added reload
/// edges can mention the fresh cell registers.
fn sroa_late_zeros(f: &mut Func, base: u32, nc: usize, dirty: &[bool]) {
    if nc == 0 {
        return;
    }
    let zero = |v: VReg, cls: Cls| match cls {
        Cls::I => Inst::Iconst(v, 0),
        Cls::F32 | Cls::F64 => Inst::Fconst(v, 0, cls == Cls::F64),
        Cls::V128 => Inst::VConst(v, 0),
        _ => unreachable!(),
    };
    // What each block writes, and what it reads before its first write there. A cell written
    // before it is read in every block needs no zero: only the others, usually few, are followed
    // from block to block.
    let nb = f.blocks.len();
    let mut followed = vec![false; nc];
    // the block (plus one) that wrote the cell last
    let last: Vec<std::cell::Cell<u32>> = vec![std::cell::Cell::new(0); nc];
    let (mut writes, mut reads_first): (Vec<(u32, u32)>, Vec<(u32, u32)>) = Default::default();
    let mut needs_positions = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if dirty.get(bi) == Some(&false) { continue; }
        let at = bi as u32 + 1;
        let mut reads = false;
        let mut read = |v: VReg| {
            let k = v.0.wrapping_sub(base) as usize;
            if k < nc {
                reads = true;
                if last[k].get() != at {
                    followed[k] = true;
                    reads_first.push((bi as u32, k as u32));
                }
            }
        };
        for i in b.insts {
            // (an instruction that reads and writes a cell reads it first)
            let seen = writes.len();
            i.for_uses_defs(&f.ops, &mut read, |v| {
                let k = v.0.wrapping_sub(base) as usize;
                if k < nc && last[k].get() != at { writes.push((bi as u32, k as u32)); }
            });
            for &(_, k) in &writes[seen..] { last[k as usize].set(at); }
        }
        b.term.for_uses(&f.ops, read);
        if reads && b.pos().len() != b.insts.len() { needs_positions.push(bi); }
    }
    if needs_positions.is_empty() && reads_first.is_empty() { return; }
    // the followed cells, numbered in register order
    let mut number = vec![u32::MAX; nc];
    let mut cells: Vec<u32> = Vec::new();
    for k in (0..nc).filter(|&k| followed[k]) {
        number[k] = cells.len() as u32;
        cells.push(k as u32);
    }
    let cell_of = |v: VReg| number.get(v.0.wrapping_sub(base) as usize).copied().unwrap_or(u32::MAX);
    let reg = |k: u32| VReg(base + cells[k as usize]);
    let nw = cells.len().div_ceil(64);
    let bit = |set: &mut [u64], k: u32| set[k as usize / 64] |= 1 << (k % 64);
    let has = |set: &[u64], k: u32| set[k as usize / 64] & (1 << (k % 64)) != 0;
    // (the zeros made below are on vregs past the cells: not cells)
    let each_cell = |ops: &OpPool, i: &Inst, defs: bool, g: &mut dyn FnMut(u32)| {
        let mut h = |x: VReg| {
            let k = cell_of(x);
            if k != u32::MAX {
                g(k);
            }
        };
        if defs { for_defs(ops, i, &mut h) } else { for_uses(ops, i, &mut h) }
    };
    let term_cells = |ops: &OpPool, t: &Term| -> Vec<u32> {
        let mut v: Vec<u32> = Vec::new();
        t.for_uses(ops, |x| {
            let k = cell_of(x);
            if k != u32::MAX && !v.contains(&k) {
                v.push(k);
            }
        });
        v
    };
    let mut gen = vec![0u64; nb * nw];
    let mut upward = vec![0u64; nb * nw];
    for (set, of) in [(&mut gen, &writes), (&mut upward, &reads_first)] {
        for &(b, k) in of {
            let k = number[k as usize];
            if k != u32::MAX { bit(&mut set[b as usize * nw..], k); }
        }
    }
    let mut written_in = vec![0u64; nb * nw];
    // Without a backward edge, one sweep in block order reaches the fixpoint.
    let forward = forward_only(f);
    let mut queued: Vec<bool> = if forward { Vec::new() } else { gen.chunks_exact(nw).map(|row| row.iter().any(|&w| w != 0)).collect() };
    let mut work: Vec<usize> = (0..queued.len()).rev().filter(|&bi| queued[bi]).collect();
    let mut next = 0;
    while let Some(bi) = if forward { (next < nb).then_some(next) } else { work.pop() } {
        next += 1;
        if !forward { queued[bi] = false; }
        let (from, writes) = (bi * nw, &gen[bi * nw..(bi + 1) * nw]);
        if (0..nw).all(|w| written_in[from + w] | writes[w] == 0) { continue; }
        f.blocks[bi].term.for_succs(&f.ops, |t| {
            let t = t as usize;
            let (row, rows) = split_row(&mut written_in, t * nw, nw);
            let grew = if t == bi { bit_or_assign_changed(row, writes) } else { bit_or2_assign_changed(row, rows.at(from), writes) };
            if grew && !forward && !queued[t] {
                queued[t] = true;
                work.push(t);
            }
        });
    }
    // A read no write reaches: a zero of its own right before it.
    let fresh = |f: &mut Func, k: u32| -> (VReg, Inst) {
        let cls = f.cls(reg(k));
        let v = f.vreg(cls);
        (v, zero(v, cls))
    };
    let mut cur = vec![0u64; nw];
    let mut swap: Vec<(VReg, VReg)> = Vec::new();
    for bi in 0..nb {
        let written = &written_in[bi * nw..(bi + 1) * nw];
        let up = &mut upward[bi * nw..(bi + 1) * nw];
        if up.iter().zip(written).all(|(&r, &w)| r & !w == 0) && needs_positions.binary_search(&bi).is_err() {
            continue;
        }
        cur.copy_from_slice(written);
        let (b, pos) = f.blocks.at_mut(bi).take();
        let mut insts = Vec::with_capacity(b.len());
        let mut npos = Vec::with_capacity(b.len());
        for (ii, i) in b.into_iter().enumerate() {
            let p = pos.get(ii).copied().unwrap_or(0);
            swap.clear();
            for_uses(&f.ops, &i, |u| {
                let k = cell_of(u);
                if k != u32::MAX && !has(&cur, k) && !swap.iter().any(|s| s.0 == u) {
                    swap.push((u, u));
                }
            });
            for (u, to) in &mut swap {
                let (v, z) = fresh(f, cell_of(*u));
                *to = v;
                insts.push(z);
                npos.push(p);
            }
            let i = if swap.is_empty() { i } else { rename(&mut f.ops, &i, &|u| swap.iter().find(|s| s.0 == u).map_or(u, |s| s.1)) };
            each_cell(&f.ops, &i, true, &mut |k| bit(&mut cur, k));
            insts.push(i);
            npos.push(p);
        }
        swap.clear();
        for k in term_cells(&f.ops, &f.blocks[bi].term) {
            if !has(&cur, k) {
                let (v, z) = fresh(f, k);
                swap.push((reg(k), v));
                insts.push(z);
                npos.push(f.blocks.term_pos(bi));
            }
        }
        if !swap.is_empty() {
            f.blocks[bi].term.vregs_mut(&mut f.ops, |x| {
                if let Some(s) = swap.iter().find(|s| s.0 == *x) {
                    *x = s.1;
                }
            });
        }
        f.blocks.at_mut(bi).replace(&insts, &npos);
        // Only a rewritten block can have lost upward-exposed reads.
        up.fill(0);
        let b = f.blocks.at(bi);
        for k in term_cells(&f.ops, &b.term) { bit(up, k); }
        for i in b.insts.iter().rev() {
            each_cell(&f.ops, i, true, &mut |k| up[k as usize / 64] &= !(1 << (k % 64)));
            each_cell(&f.ops, i, false, &mut |k| bit(up, k));
        }
    }
    // A live cell needs a zero on edges into its first possible write.
    if upward.iter().all(|&x| x == 0) { return; }
    let mut live_in = upward;
    if forward {
        for bi in (0..nb).rev() {
            for t in f.blocks[bi].term.succs(&f.ops) {
                // (an edge to the block itself adds nothing)
                if t as usize == bi { continue; }
                let (row, rows) = split_row(&mut live_in, bi * nw, nw);
                bit_or_and_not_assign(row, rows.at(t as usize * nw), &gen[bi * nw..(bi + 1) * nw]);
            }
        }
    } else {
        let preds = analysis::PredGraph::new(f, &vec![true; nb]);
        for (b, row) in live_in.chunks_exact(nw).enumerate() {
            queued[b] = row.iter().any(|&w| w != 0);
            if queued[b] { work.push(b); }
        }
        while let Some(t) = work.pop() {
            queued[t] = false;
            for &p in &preds[t] {
                let p = p as usize;
                // (an edge to the block itself adds nothing)
                if p == t { continue; }
                let (row, rows) = split_row(&mut live_in, p * nw, nw);
                let grew = bit_or_and_not_assign_changed(row, rows.at(t * nw), &gen[p * nw..(p + 1) * nw]);
                if grew && !queued[p] {
                    queued[p] = true;
                    work.push(p);
                }
            }
        }
    }
    let mut need = vec![0u64; nw];
    for bi in 0..nb {
        need.fill(0);
        for t in f.blocks[bi].term.succs(&f.ops) {
            let t = t as usize * nw..(t as usize + 1) * nw;
            bit_or_and_assign(&mut need, &live_in[t.clone()], &written_in[t]);
        }
        bit_and_not_assign(&mut need, &written_in[bi * nw..(bi + 1) * nw]);
        bit_and_not_assign(&mut need, &gen[bi * nw..(bi + 1) * nw]);
        if need.iter().all(|w| *w == 0) {
            continue;
        }
        let tp = f.blocks.term_pos(bi);
        // before an invoked call, which ends its block
        let at = if matches!(f.blocks[bi].term, Term::Invoke(..)) { f.blocks.insts(bi).len().saturating_sub(1) } else { f.blocks.insts(bi).len() };
        let mut add: Vec<Inst> = Vec::new();
        for (w, &word) in need.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let v = reg(64 * w as u32 + bits.trailing_zeros());
                add.push(zero(v, f.cls(v)));
                bits &= bits - 1;
            }
        }
        f.blocks.at_mut(bi).splice(at..at, add, tp);
    }
}

pub fn mem_size(m: Mem) -> i32 {
    match m {
        Mem::Int(n, _) => n as i32,
        Mem::F32 => 4,
        Mem::F64 => 8,
    }
}

/// Loop-invariant code motion: pure, non-trapping, single-definition instructions inside a
/// natural loop whose operands come from outside it (or from other hoisted instructions)
/// move to the loop's preheader: the end of its single outside predecessor when that ends in a
/// jump to the header, else a new block on the edges entering it (jumps and branches; made only
/// when something hoists). Loads stay (stores/calls in the loop) unless nothing in the loop can
/// write what they read (noalias params' memory, stack slots no pointer to which is kept: see
/// `licm`), integer div/rem stay (trap).
/// No edge goes to the same or an earlier block: the CFG has no cycle, so no loop.
pub fn forward_only(f: &Func) -> bool {
    f.blocks.iter().enumerate().all(|(bi, b)| b.term.succs(&f.ops).all(|t| t as usize > bi))
}

/// The natural loops (header, member flags) of every header, the entry's included, inner loops
/// (fewer blocks) first, in header order among equals: from the reachable blocks' predecessors
/// and their dominator tree (`FuncAnalysis::header_loops`).
pub fn header_loops(preds: &PredGraph, dom: &analysis::DomTree) -> Vec<(u32, Vec<bool>)> {
    let n = preds.len();
    let dominates = |a: u32, b: u32| dom.reaches_and_dominates(a, b);
    // natural loops per header
    let mut loops: Vec<(u32, Vec<bool>)> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    for h in 0..n {
        stack.clear();
        for &p in &preds[h] {
            if dominates(h as u32, p) {
                stack.push(p);
            }
        }
        if stack.is_empty() {
            continue;
        }
        let mut body = vec![false; n];
        body[h] = true;
        while let Some(x) = stack.pop() {
            if body[x as usize] {
                continue;
            }
            body[x as usize] = true;
            for &p in &preds[x as usize] {
                stack.push(p);
            }
        }
        loops.push((h as u32, body));
    }
    // inner loops first
    loops.sort_by_cached_key(|l| l.1.iter().filter(|x| **x).count());
    loops
}

/// Predecessors of the reachable blocks and `header_loops`.
pub fn natural_loops(f: &Func) -> (PredGraph, Vec<(u32, Vec<bool>)>) {
    let preds = crate::regalloc::preds_of(f, &reachable(f));
    let loops = header_loops(&preds, &analysis::DomTree::build(f));
    (preds, loops)
}

/// Loop-invariant reassociation (C2's `reassociate_invariants`): in a loop, `t1 = a + b; t2 = t1 + c`
/// with a and c invariant, b not, and t1 read only by t2 becomes `t1 = a + c; t2 = t1 + b`, so the
/// invariant half hoists (a 2-D index `row + x + k`: `row + k` once per row). Integer adds wrap in
/// their type, so the regrouping is exact. Runs at the start of licm. Returns whether any changed.
/// RELAX_OPT=-reassoc: off (bisection).
pub fn reassociate_invariants(options: &relax_session::Options, f: &mut Func) -> bool {
    reassociate_invariants_with_analysis(options, f, &mut FuncAnalysis::new())
}

/// The regrouping rewrites instructions only.
pub fn reassociate_invariants_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if opt_off(options, "-reassoc") { return false; }
    let loops = a.header_loops(f);
    if loops.is_empty() { return false; }
    let (changed, ..) = prepare_licm(f, loops, true);
    a.apply_if(changed, PassMut::InstsOnly)
}

// Reassociation changes only operands. The definition counts and
// locations collected for it remain valid for the hoisting walk.
fn prepare_licm(f: &mut Func, loops: &[(u32, Vec<bool>)], reassoc: bool) -> (bool, Vec<u32>, Vec<u32>) {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut def_block = vec![u32::MAX; nv];
    let mut nuse = vec![0u32; if reassoc { nv } else { 0 }];
    let mut def_index = vec![0usize; nuse.len()];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    let mut has_add = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            has_add |= matches!(i, Inst::IBin(IOp::Add, ..));
            i.for_uses_defs(&f.ops, |u| {
                if reassoc { nuse[u.0 as usize] += 1; }
            }, |d| {
                ndef[d.0 as usize] += 1;
                def_block[d.0 as usize] = bi as u32;
                if reassoc { def_index[d.0 as usize] = k; }
            });
        }
        if reassoc {
            term_uses(&f.ops, &b.term, &mut tu);
            for u in &tu { nuse[u.0 as usize] += 1; }
        }
    }
    if !reassoc || !has_add { return (false, ndef, def_block); }
    let mut changed = false;
    let mut inl = vec![false; nv];
    for (_, body) in loops {
        // defined in the loop (not invariant)
        inl.fill(false);
        for (bi, b) in f.blocks.iter().enumerate() {
            if body[bi] {
                for i in b.insts {
                    for_defs(&f.ops, i, |d| inl[d.0 as usize] = true);
                }
            }
        }
        for bi in 0..f.blocks.len() {
            if !body[bi] {
                continue;
            }
            for k in 0..f.blocks.insts(bi).len() {
                // t2 = t1 + c (c invariant or a constant)
                let (it2, t2, t1, c) = match f.blocks.insts(bi)[k] {
                    Inst::IBin(IOp::Add, it, t2, x, y) if !inl[y.0 as usize] && inl[x.0 as usize] => (it, t2, x, Some(y)),
                    Inst::IBin(IOp::Add, it, t2, x, y) if !inl[x.0 as usize] && inl[y.0 as usize] => (it, t2, y, Some(x)),
                    Inst::IBinI(IOp::Add, it, t2, x, _) if inl[x.0 as usize] => (it, t2, x, None),
                    _ => continue,
                };
                if t1 == t2 || ndef[t1.0 as usize] != 1 || nuse[t1.0 as usize] != 1 {
                    continue;
                }
                // t1 = a + b in this block before, a invariant, b not; b unchanged up to t2
                let j = def_index[t1.0 as usize];
                if def_block[t1.0 as usize] != bi as u32 || j >= k { continue; }
                let Inst::IBin(IOp::Add, it1, _, a0, b0) = f.blocks.insts(bi)[j] else { continue };
                if it1 != it2 {
                    continue;
                }
                let (a, b) = if !inl[a0.0 as usize] && inl[b0.0 as usize] {
                    (a0, b0)
                } else if !inl[b0.0 as usize] && inl[a0.0 as usize] {
                    (b0, a0)
                } else {
                    continue;
                };
                if b == t2 || f.blocks.insts(bi)[j + 1..k].iter().any(|i| {
                    let mut d = false;
                    for_defs(&f.ops, i, |x| d |= x == b);
                    d
                }) {
                    continue;
                }
                let (new1, new2) = match (&f.blocks.insts(bi)[k], c) {
                    (Inst::IBin(..), Some(c)) => (Inst::IBin(IOp::Add, it1, t1, a, c), Inst::IBin(IOp::Add, it2, t2, t1, b)),
                    (Inst::IBinI(_, _, _, _, kk), None) => (Inst::IBinI(IOp::Add, it1, t1, a, *kk), Inst::IBin(IOp::Add, it2, t2, t1, b)),
                    _ => continue,
                };
                f.blocks.at_mut(bi).set(j, new1);
                f.blocks.at_mut(bi).set(k, new2);
                // t1 is invariant now (licm hoists it); t2 still is not
                changed = true;
            }
        }
    }
    (changed, ndef, def_block)
}

/// The 8-bit FMOV immediate for a float, when it has one: +-(16..31)/16 * 2^(-3..4).
pub(crate) fn fp_imm8(bits: u64, f64_: bool) -> Option<u32> {
    let (sign, exp, frac, ebias, fbits) = if f64_ {
        ((bits >> 63) as u32, ((bits >> 52) & 0x7ff) as i32, bits & ((1u64 << 52) - 1), 1023, 52)
    } else {
        (((bits >> 31) & 1) as u32, ((bits >> 23) & 0xff) as i32, bits & ((1u64 << 23) - 1), 127, 23)
    };
    // only the top 4 fraction bits may be set
    if frac & ((1u64 << (fbits - 4)) - 1) != 0 {
        return None;
    }
    let e = exp - ebias;
    if !(-3..=4).contains(&e) {
        return None;
    }
    // imm8 = a:b:cd:efgh with exponent = NOT(b):cc..c:de (3 bits used: b, cd)
    let e3 = ((e + 3) as u32) ^ 0b100; // b = NOT(top bit) encoding of e in -3..4
    let top4 = (frac >> (fbits - 4)) as u32;
    Some(sign << 7 | e3 << 4 | top4)
}

pub(crate) fn a64_fmov_imm(bits: u64, f64_: bool) -> bool {
    fp_imm8(bits, f64_).is_some()
}

const MAX_HOISTED_ADDR: usize = 4;
const MAX_HOISTED_FCONST: usize = 3;

pub fn licm(options: &relax_session::Options, f: &mut Func) -> bool {
    licm_with_analysis(options, f, &mut FuncAnalysis::new())
}

/// Hoisting into existing jump preheaders moves instructions only; a new preheader changes the
/// blocks.
pub fn licm_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if forward_only(f) {
        return false;
    }
    let nb = f.blocks.len();
    let changed = licm_in(options, f, a);
    a.apply_if(changed, if f.blocks.len() != nb { PassMut::Cfg } else { PassMut::InstsOnly })
}

fn licm_in(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let loops = a.header_loops(f);
    if loops.is_empty() { return false; }
    let (reassoc, ndef, mut def_block) = prepare_licm(f, loops, !opt_off(options, "-reassoc"));
    a.apply_if(reassoc, PassMut::InstsOnly);
    let n = f.blocks.len();
    let nv = f.vregs.len();
    let mut uses = Vec::new();
    let mut defs = Vec::new();
    let mut changed = false;
    // loads of a noalias param's memory (`&mut self` fields) are invariant in a loop whose stores
    // go through pointers not derived from that param and whose calls are not handed it, when
    // nothing kept the param before or during the loop, or the loop writes nothing through a
    // loaded pointer and calls nothing that may write: rustc's `noalias`, with local_cse's roots.
    // Params withheld until the borrow check's verdict are not in `f.noalias`, so they hoist
    // nothing.
    let na = if !f.any_marked(NOALIAS) || no_noalias(options) { None } else { Some(noalias_roots(f, &ndef)) };
    // what is known of the direct callees and asm blocks (`site_summary`; RELAX_OPT=-ipsummary:
    // nothing)
    let ips = !opt_off(options, "-ipsummary") && site_facts(f);
    // per block, the params its calls may keep: a param handed to a call may be kept by it (then
    // reached later through a loaded pointer, which the roots take as not derived from the
    // param), unless the callee provably keeps no pointer it gets there (`f1.decode(&mut r,
    // &self.setup.codebooks, y)` left every `self.spectra` load in decode_spectra's loops). Only
    // the calls of blocks that can reach a loop's header capture for that loop: one that cannot
    // runs neither before nor during its iterations (`if !self.have { return self.factor(vals) }`
    // in front of refactor_dirty's loops).
    let mut call_caps: Vec<Vec<u32>> = vec![Vec::new(); if na.is_some() { n } else { 0 }];
    if let Some((_, _, taint)) = na.as_ref() {
        for (bi, b) in f.blocks.iter().enumerate() {
            for (ii, i) in b.insts.iter().enumerate() {
                if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) {
                    let ind = match c {
                        Callee::Indirect(x) | Callee::CIndirect(x, _) => Some(x),
                        _ => None,
                    };
                    let caps = &mut call_caps[bi];
                    for (k, a) in args.iter().copied().enumerate() {
                        let t = taint[a.0 as usize];
                        if t != u32::MAX && !caps.contains(&t) && !(keeps_none(f, bi, ii, c, k, ips) && !opt_off(options, "-licmnocap")) {
                            caps.push(t);
                        }
                    }
                    if let Some(x) = ind {
                        let t = taint[x.0 as usize];
                        if t != u32::MAX && !caps.contains(&t) {
                            caps.push(t);
                        }
                    }
                }
            }
        }
    }
    let any_call_caps = call_caps.iter().any(|c| !c.is_empty());
    // stack slots no pointer to which is kept: the address is only a load / store / copy base,
    // moved or offset by constants, or passed to calls that provably keep no copy and do not
    // return it (`keeps_none`) -- never stored, returned, an indirect callee or another operand.
    // Only pointers derived from the slot's address reach its memory, so a loop that writes
    // none through them and hands none to a call reads the same value every iteration (LLVM's
    // LICM, an alloca's capture tracking: nearest_with inlined into nearest_region read a
    // local SegGrid's `nx` and cell vectors' pointers and lengths from the frame in each step
    // of its cell walk). (per vreg: slot and offset of the address it holds; per slot: kept by
    // no one; slot sizes)
    let slot_kept: Option<(Vec<(u32, i64)>, Vec<bool>, Vec<u32>)> = if f.slots.is_empty() || opt_off(options, "-licmslot") {
        None
    } else {
        let sc = a.slot_scan(f);
        let free: Vec<bool> = uncaptured_slots(f, sc, ips).collect();
        free.iter().any(|&x| x).then(|| (sc.vs.clone(), free, f.slots.iter().map(|s| s.size).collect()))
    };
    let licm_const = !opt_off(options, "-licmconst");
    // makepad inspect `remarks` (a build that collects them): the loads each loop keeps and why,
    // the slot each address holds when no slot is free (else slot_kept's)
    let rk = crate::remark::on();
    let slot_vs: Option<Vec<(u32, i64)>> = if rk && slot_kept.is_none() && !f.slots.is_empty() { Some(a.slot_scan(f).vs.clone()) } else { None };
    // Only a new preheader that a later loop might visit needs a private CFG.
    let (preds, loops) = a.preds_header_loops(f);
    let mut preds = std::borrow::Cow::Borrowed(preds);
    let mut loops = std::borrow::Cow::Borrowed(loops);
    let mut members = Vec::new();
    let mut def_in_loop = vec![false; nv];
    let mut needed = vec![false; nv];
    let mut remove = Vec::new();
    // (inner loops first: a preheader made for one joins the outer loops it sits in, so they hoist
    // from it in turn)
    for li in 0..loops.len() {
        let h = loops[li].0;
        let body = &loops[li].1;
        // (preheaders made for earlier loops included)
        let n = f.blocks.len();
        debug_assert_eq!(body.len(), n);
        // the entries: jumps and branches into the header (an Invoke's normal edge or a switch
        // case: left alone). One jump: the hoisted code goes at its end; else a new preheader
        // block on the entry edges takes it, made only when something hoists: it runs exactly
        // when the loop is entered, so nothing runs on a path that skips the loop (`for i in
        // a..b` behind its `a < b` test)
        let outside: Vec<u32> = preds[h as usize].iter().copied().filter(|p| !body[*p as usize]).collect();
        let lpos = if rk { crate::remark::head_pos(f, h as usize) } else { 0 };
        if outside.is_empty() || !outside.iter().all(|&p| matches!(f.blocks[p as usize].term, Term::Jump(_) | Term::Branch(..))) {
            // (a loop with a load from an address it does not change)
            if rk && body.iter().zip(&f.blocks).any(|(&inside, b)| inside && b.insts.iter().any(|i| matches!(i, Inst::Load(_, _, base, _) if body.get(def_block[base.0 as usize] as usize) != Some(&true)))) {
                crate::remark::note_licm(crate::remark::LicmRemark { pos: lpos, loop_pos: lpos, reason: crate::remark::LicmReason::NoPreheader, blocker_pos: 0 });
            }
            continue;
        }
        let jump_pre = outside.len() == 1 && matches!(f.blocks[outside[0] as usize].term, Term::Jump(_));
        // (the new block's index: the hoisted values' definition block from here on)
        let pre = if jump_pre { outside[0] } else { n as u32 };
        members.clear();
        members.extend((0..n).filter(|&b| body[b]));
        let loop_has_call = licm_const && members.iter()
            .any(|&b| f.blocks.insts(b).iter().any(|i| matches!(i, any_call!())));
        let mut hoisted_addr = 0;
        let mut hoisted_fconst = 0;
        let mut hoisted: Vec<(Inst, u64)> = Vec::new();
        // the noalias params whose memory the loop may write (None: any memory, or unknown), and
        // whether it may write through a pointer from elsewhere: a store through a loaded
        // pointer, or a call that may write (either may reach a param a call kept before)
        let na_clob: Option<(Vec<u32>, bool)> = na.as_ref().and_then(|(root, _, taint)| {
            let mut cl: Vec<u32> = Vec::new();
            let mut writes_loaded = false;
            for &bi in &members {
                for (k, i) in f.blocks.insts(bi).iter().enumerate() {
                    // (a write through `base`: the param it is derived from, a pointer from
                    // elsewhere, or false for one of unknown root)
                    let mut write = |base: VReg| -> bool {
                        let r = root[base.0 as usize];
                        if r >> 40 == 1 {
                            cl.push((r & 0xffff_ffff) as u32);
                        } else if r == LOADED_ROOT {
                            writes_loaded = true;
                        } else if !(r != 0 && r < (1u64 << 40)) {
                            return false;
                        }
                        true
                    };
                    match i {
                        // a readonly callee writes nothing, whatever it is handed
                        any_call!() if ips && site_summary(f, bi, k).is_readonly() => {}
                        Inst::Store(_, base, ..) | Inst::StoreX(_, base, ..) | Inst::VStore(base, ..) | Inst::Copy(base, ..) => {
                            if !write(*base) {
                                // a store through a pointer of unknown root
                                return None;
                            }
                        }
                        // an audited asm leaf writes only through the inputs its contract names,
                        // each as a store through it would
                        i if ips && asm_contract(&f.ops, i).is_some() => {
                            let (c, args) = asm_contract(&f.ops, i).unwrap();
                            for (j, a) in args.iter().enumerate() {
                                if asm_writes(c, j) && !write(*a) {
                                    return None;
                                }
                            }
                        }
                        any_call!() if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                            writes_loaded = true;
                            let callee = match c {
                                Callee::Indirect(x) | Callee::CIndirect(x, _) => Some(x),
                                _ => None,
                            };
                            for a in args.iter().chain(callee.iter()) {
                                if taint[a.0 as usize] != u32::MAX {
                                    cl.push(taint[a.0 as usize]);
                                }
                            }
                        }
                        // a read of memory: the param's memory is ours alone, nothing orders against it
                        Inst::AtomicLoad(..) => {}
                        // atomics, fences, FP env: ordering points and writes the roots do not model
                        i if is_mem_effect(i) => return None,
                        _ => {}
                    }
                }
            }
            Some((cl, writes_loaded))
        });
        // the params kept before or during the loop: stored or returned anywhere (the roots), or
        // handed to a keeping call in a block that can reach the header
        let cap: Vec<u32> = match &na {
            Some((_, kept, _)) if na_clob.as_ref().is_some_and(|c| c.1) => {
                let mut cap = kept.clone();
                if any_call_caps {
                    let mut reach = vec![false; n];
                    reach[h as usize] = true;
                    let mut work = vec![h];
                    while let Some(b) = work.pop() {
                        for &p in &preds[b as usize] {
                            if !reach[p as usize] {
                                reach[p as usize] = true;
                                work.push(p);
                            }
                        }
                    }
                    for (caps, _) in call_caps.iter().zip(&reach).filter(|x| *x.1) {
                        for t in caps {
                            if !cap.contains(t) {
                                cap.push(*t);
                            }
                        }
                    }
                }
                cap
            }
            _ => Vec::new(),
        };
        // a loop that writes no memory and calls nothing but readonly callees: loads from
        // dereferenceable params read the same value on every iteration and may run before it
        let read_only = members.iter().all(|&bi| f.blocks.insts(bi).iter().enumerate().all(|(k, i)| !is_mem_effect(i) || (ips && site_summary(f, bi, k).is_readonly())) && matches!(f.blocks[bi].term, Term::Jump(_) | Term::Branch(..) | any_ret!() | Term::Unreachable));
        // the slots kept by no one that this loop only reads: their addresses in it are load
        // and copy-source bases (and address arithmetic), nothing else
        let slot_rd: Vec<bool> = match &slot_kept {
            None => Vec::new(),
            Some((vs, free, _)) => {
                let mut r = free.clone();
                for &bi in &members {
                    for (k, i) in f.blocks.insts(bi).iter().enumerate() {
                        let rd = match i {
                            Inst::Load(_, _, b, _) | Inst::VLoad(_, b, _) | Inst::LoadX(_, _, b, ..) | Inst::VLoadX(_, b, ..) | Inst::Copy(_, b, _) => Some(*b),
                            Inst::Mov(..) | Inst::IBinI(IOp::Add, ..) => continue,
                            // a readonly callee only reads the slot it is handed (and keeps no
                            // pointer to it: `free`)
                            any_call!() if ips && site_summary(f, bi, k).is_readonly() => continue,
                            // an audited asm leaf writes only the inputs its contract names
                            i if ips && asm_contract(&f.ops, i).is_some() => {
                                let (c, args) = asm_contract(&f.ops, i).unwrap();
                                for (j, u) in args.iter().enumerate() {
                                    let s = vs[u.0 as usize].0;
                                    if s != u32::MAX && asm_writes(c, j) {
                                        r[s as usize] = false;
                                    }
                                }
                                continue;
                            }
                            _ => None,
                        };
                        for_uses(&f.ops, i, |u| {
                            let s = vs[u.0 as usize].0;
                            if s != u32::MAX && Some(u) != rd {
                                r[s as usize] = false;
                            }
                        });
                    }
                    term_uses(&f.ops, &f.blocks[bi].term, &mut uses);
                    for u in &uses {
                        let s = vs[u.0 as usize].0;
                        if s != u32::MAX {
                            r[s as usize] = false;
                        }
                    }
                }
                r
            }
        };
        // a load inside such a slot: the same value every iteration; frame memory, so safe
        // to run before the loop
        let slot_load = |i: &Inst| -> bool {
            match (i, &slot_kept) {
                (Inst::Load(m, _, base, off), Some((vs, _, size))) => {
                    let (s, o) = vs[base.0 as usize];
                    let at = o + *off as i64;
                    s != u32::MAX && slot_rd[s as usize] && at >= 0 && at + mem_size(*m) as i64 <= size[s as usize] as i64
                }
                _ => false,
            }
        };
        // vregs with a definition inside the loop (multi-def ones never become invariant
        // through hoisting: only single-def instructions move)
        def_in_loop.fill(false);
        for &bi in &members {
            for i2 in f.blocks.insts(bi) {
                for_defs(&f.ops, i2, |d| def_in_loop[d.0 as usize] = true);
            }
        }
        let mut progress = true;
        while progress {
            progress = false;
            // constants some invariant user needs: a pure, single-def user in the loop whose
            // only in-loop operand is the constant (computed once per sweep: it was a scan of
            // the whole loop per constant)
            needed.fill(false);
            for &b2 in &members {
                for (k2, i2) in f.blocks.insts(b2).iter().enumerate() {
                    // (a speculatable call hoists below: the constants it is called with go along)
                    if matches!(i2, Inst::Load(..) | Inst::Store(..) | any_call!() | Inst::Copy(..) | Inst::Mov(..)) && !slot_load(i2) && !(ips && site_summary(f, b2, k2).is_speculatable()) {
                        continue;
                    }
                    uses_defs(&f.ops, i2, &mut uses, &mut defs);
                    if !(defs.len() == 1 && ndef[defs[0].0 as usize] == 1) {
                        continue;
                    }
                    let mut inloop: Option<VReg> = None;
                    let mut ok = true;
                    for u in &uses {
                        let db = def_block[u.0 as usize];
                        if body.get(db as usize) == Some(&true) {
                            match inloop {
                                None => inloop = Some(*u),
                                Some(x) if x == *u => {}
                                Some(_) => ok = false,
                            }
                        }
                    }
                    if let (true, Some(v)) = (ok, inloop) {
                        needed[v.0 as usize] = true;
                    }
                }
            }
            for &bi in &members {
                remove.clear();
                for k in 0..f.blocks.insts(bi).len() {
                    let i = &f.blocks.insts(bi)[k];
                    let pure = match i {
                        Inst::IBin(IOp::Div | IOp::Rem, ..) | Inst::IBinI(IOp::Div | IOp::Rem, ..) => false,
                        Inst::Load(m, _, base, off) if read_only && *off >= 0 && ndef[base.0 as usize] == 1 && f.deref_of(*base).is_some_and(|sz| (*off as i64 + mem_size(*m) as i64) <= sz as i64) => true,
                        i if slot_load(i) => true,
                        // a load of an uncaptured noalias param's own dereferenceable memory that
                        // the loop never writes: same value every iteration, and safe to run
                        // before the loop (the param is dereferenceable for the whole call)
                        Inst::Load(m, _, base, off)
                            if *off >= 0
                                && ndef[base.0 as usize] == 1
                                && f.has(*base, NOALIAS)
                                && f.deref_of(*base).is_some_and(|sz| (*off as i64 + mem_size(*m) as i64) <= sz as i64)
                                && na_clob.as_ref().is_some_and(|(cl, _)| !cl.contains(&base.0))
                                && !cap.contains(&base.0) =>
                        {
                            true
                        }
                        Inst::Load(..) | Inst::VLoad(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::Mov(..) => false,
                        // a call of a callee that may run where the program would not have called
                        // it (`IP_SPECULATABLE`: pure, no unwind, returns, traps nowhere): with
                        // invariant arguments, the same value every iteration
                        _ if let Some(CallRef { callee: Callee::Fn(_) | Callee::Asm(_), rets, .. }) = f.ops.as_call(i) && ips && rets.len() == 1 && !invoke_call(f, bi, k) && site_summary(f, bi, k).is_speculatable() => true,
                        i if is_mem_effect(i) => false,
                        _ => true,
                    };
                    if !pure {
                        continue;
                    }
                    uses_defs(&f.ops, i, &mut uses, &mut defs);
                    let mut inv = defs.len() == 1 && ndef[defs[0].0 as usize] == 1;
                    for u in &uses {
                        let db = def_block[u.0 as usize];
                        // (a value hoisted into the preheader still to be made: outside)
                        let in_loop = body.get(db as usize) == Some(&true);
                        // multi-def operands are invariant only if no definition is in the loop
                        if in_loop || (ndef[u.0 as usize] > 1 && def_in_loop[u.0 as usize]) {
                            inv = false;
                        }
                    }
                    // Keep a few expensive standalone constants live across a hot loop. Constants
                    // required by an invariant instruction still move with their user.
                    let is_const = matches!(i, Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::SlotAddr(..) | Inst::VConst(..));
                    if inv && is_const && !needed[defs[0].0 as usize] {
                        inv = licm_const && f.blocks.count(bi) != 0.0 && match i {
                            Inst::Addr(..) if hoisted_addr < MAX_HOISTED_ADDR => {
                                hoisted_addr += 1;
                                true
                            }
                            Inst::Fconst(_, bits, w) if !loop_has_call && hoisted_fconst < MAX_HOISTED_FCONST
                                && *bits != 0 && !(cfg!(target_arch = "aarch64") && a64_fmov_imm(*bits, *w)) => {
                                hoisted_fconst += 1;
                                true
                            }
                            _ => false,
                        };
                    }
                    if inv {
                        if remove.is_empty() { remove.resize(f.blocks.insts(bi).len(), false); }
                        remove[k] = true;
                        if rk && matches!(i, Inst::Load(..)) {
                            crate::remark::note_licm(crate::remark::LicmRemark { pos: f.blocks.pos(bi).at(k), loop_pos: lpos, reason: crate::remark::LicmReason::Hoisted, blocker_pos: 0 });
                        }
                        def_block[defs[0].0 as usize] = pre;
                    }
                }
                if !remove.is_empty() {
                    take_selected(&mut f.blocks.at_mut(bi), &remove, |i, p| hoisted.push((i, p)));
                    progress = true;
                    changed = true;
                }
            }
        }
        if rk {
            licm_remarks(options, f, body, &preds, lpos, &LicmGates { ndef: &ndef, def_block: &def_block, read_only, na: na.as_ref(), na_clob: na_clob.as_ref(), cap: &cap, slot_vs: slot_kept.as_ref().map(|s| &s.0).or(slot_vs.as_ref()), ips });
        }
        if hoisted.is_empty() {
            continue;
        }
        if jump_pre {
            for (i, p) in hoisted {
                f.blocks.at_mut(pre as usize).push(i, p);
            }
            continue;
        }
        // the preheader: every entry edge goes through it (it runs at most as often as they do)
        let count = if f.blocks.count(h as usize) >= 0.0 && outside.iter().all(|&p| f.blocks.count(p as usize) >= 0.0) {
            outside.iter().map(|&p| f.blocks.count(p as usize)).sum::<f32>().min(f.blocks.count(h as usize))
        } else {
            -1.0
        };
        let (insts, pos): (Vec<Inst>, Vec<u64>) = hoisted.into_iter().unzip();
        let term_pos = f.blocks.term_pos(h as usize);
        f.blocks.push(BlockBuf { insts, pos, term: Term::Jump(h), term_pos, count });
        for &p in &outside {
            f.blocks[p as usize].term.map_succs(&mut f.ops, |s| if s == h { pre } else { s });
        }
        if li + 1 == loops.len() { break; }
        preds.to_mut().add_preheader(h, &outside);
        // a loop holding the header holds its preheader (the later loops: other headers)
        for (_, b2) in loops.to_mut()[li + 1..].iter_mut() {
            let inside = b2[h as usize];
            b2.push(inside);
        }
    }
    changed || reassoc
}

/// What licm_in decided its load gates from, per loop (makepad inspect `remarks`).
struct LicmGates<'a> {
    ndef: &'a [u32],
    def_block: &'a [u32],
    read_only: bool,
    /// (roots, kept, taint): noalias_roots
    na: Option<&'a (Vec<u64>, Vec<u32>, Vec<u32>)>,
    /// (noalias params the loop may write, writes through loaded pointers): None, any memory
    na_clob: Option<&'a (Vec<u32>, bool)>,
    cap: &'a [u32],
    /// per vreg, the stack slot (and offset) its address is in
    slot_vs: Option<&'a Vec<(u32, i64)>>,
    ips: bool,
}

/// The loads licm left in the loop `body` whose base the loop does not change (element loads
/// `a[i]` are not that), each with the first of licm's gates it failed and what blocked it.
fn licm_remarks(options: &relax_session::Options, f: &Func, body: &[bool], preds: &PredGraph, lpos: u64, g: &LicmGates) {
    use crate::remark::LicmReason as R;
    let inside = || (0..body.len()).filter(|&b| body[b]);
    // the position of the loop's first instruction `hit` takes
    let first_in_loop = |hit: &dyn Fn(usize, usize, &Inst) -> bool| -> u64 {
        inside().find_map(|b| f.blocks.insts(b).iter().enumerate().find(|(k, i)| hit(b, *k, i)).map(|(k, _)| f.blocks.pos(b).get(k).unwrap_or(0))).unwrap_or(0)
    };
    for bi in inside() {
        for (k, i) in f.blocks.insts(bi).iter().enumerate() {
            let Inst::Load(m, d, base, off) = *i else { continue };
            let b = base.0 as usize;
            if body.get(g.def_block[b] as usize) == Some(&true) || g.ndef[b] != 1 || g.ndef[d.0 as usize] != 1 {
                continue;
            }
            let deref = off >= 0 && f.deref_of(base).is_some_and(|sz| (off as i64 + mem_size(m) as i64) <= sz as i64);
            let (reason, blocker) = if g.slot_vs.is_some_and(|vs| vs[b].0 != u32::MAX) {
                (R::SlotEscapedOrWritten, 0)
            } else if g.read_only {
                if deref {
                    continue;
                }
                (R::NotDereferenceable, 0)
            } else if g.na.is_none() || !f.has(base, NOALIAS) {
                (R::MissingNoalias, first_in_loop(&|b2, k2, i2| is_mem_effect(i2) && !(g.ips && site_summary(f, b2, k2).is_readonly())))
            } else if !deref {
                (R::NotDereferenceable, 0)
            } else if g.na_clob.is_none_or(|(cl, _)| cl.contains(&base.0)) {
                let (root, _, taint) = g.na.unwrap();
                let mine = (1u64 << 40) | base.0 as u64;
                let clobbers = |p: VReg| {
                    let r = root[p.0 as usize];
                    r == mine || !(r >> 40 == 1 || r == LOADED_ROOT || (r != 0 && r < (1u64 << 40)))
                };
                (R::NoaliasClobbered, first_in_loop(&|b2, k2, i2| match i2 {
                    any_call!() if g.ips && site_summary(f, b2, k2).is_readonly() => false,
                    Inst::Store(_, p, ..) | Inst::StoreX(_, p, ..) | Inst::VStore(p, ..) | Inst::Copy(p, ..) => clobbers(*p),
                    i2 if g.ips && asm_contract(&f.ops, i2).is_some() => {
                        let (c, args) = asm_contract(&f.ops, i2).unwrap();
                        args.iter().enumerate().any(|(j, p)| asm_writes(c, j) && clobbers(*p))
                    }
                    _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i2) => args.iter().chain(match c {
                        Callee::Indirect(ref x) | Callee::CIndirect(ref x, _) => Some(x),
                        _ => None,
                    }).any(|a| taint[a.0 as usize] == base.0),
                    Inst::AtomicLoad(..) => false,
                    i2 => is_mem_effect(i2),
                }))
            } else if g.cap.contains(&base.0) {
                // the call that may keep it, in a block that can reach the header (0: the param is
                // stored or returned)
                let (_, kept, taint) = g.na.unwrap();
                let mut reach = vec![false; body.len()];
                let mut work: Vec<usize> = inside().collect();
                while let Some(x) = work.pop() {
                    for &p in preds.get(x).unwrap_or(&[]) {
                        if !reach[p as usize] && !body[p as usize] {
                            reach[p as usize] = true;
                            work.push(p as usize);
                        }
                    }
                }
                let nocap = !opt_off(options, "-licmnocap");
                let at = if kept.contains(&base.0) {
                    0
                } else {
                    (0..body.len()).filter(|&x| reach[x] || body[x]).find_map(|x| f.blocks.insts(x).iter().enumerate().find(|(k2, i2)| match i2 {
                        _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i2) => args.iter().enumerate().any(|(a, v)| taint[v.0 as usize] == base.0 && !(nocap && keeps_none(f, x, *k2, c, a, g.ips)))
                            || matches!(c, Callee::Indirect(v) | Callee::CIndirect(v, _) if taint[v.0 as usize] == base.0),
                        _ => false,
                    }).map(|(k2, _)| f.blocks.pos(x).get(k2).unwrap_or(0))).unwrap_or(0)
                };
                (R::ParamCaptured, at)
            } else {
                continue;
            };
            let pos = f.blocks.pos(bi).get(k).unwrap_or(0);
            crate::remark::note_licm(crate::remark::LicmRemark { pos, loop_pos: lpos, reason, blocker_pos: blocker });
        }
    }
}

/// 64-bit shifts by a register take the count mod 64 on both backends (x64 shl/shr/sar/shlx,
/// arm64 lslv/lsrv/asrv): `s = y & 63` feeding only such a shift, in the same block, goes.
pub fn fold_shift_masks(f: &mut Func) {
    if !any_inst(f, |i| matches!(i, Inst::IBin(IOp::Shl | IOp::Shr, it, ..) if it.bits == 64)) {
        return;
    }
    let nv = f.vregs.len();
    let mut nuse = vec![0u32; nv];
    let mut uses = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut uses);
        for u in &uses {
            nuse[u.0 as usize] += 1;
        }
    }
    let mut defs = Vec::new();
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        let n = b.insts().len();
        let mut dead = vec![false; n];
        for k in 0..n {
            let (s0, it) = match b.insts()[k] {
                Inst::IBin(IOp::Shl | IOp::Shr, it, _, _, s0) if it.bits == 64 => (s0, it),
                _ => continue,
            };
            let _ = it;
            if nuse[s0.0 as usize] != 1 {
                continue;
            }
            // the mask: defined earlier in this block, its source not redefined since
            let mut found = None;
            for j in (0..k).rev() {
                let mut defines = false;
                for_defs(&f.ops, &b.insts()[j], |d| defines |= d == s0);
                if defines {
                    if let Inst::IBinI(IOp::And, mt, _, y, 63) = b.insts()[j] {
                        if mt.bits == 64 {
                            found = Some((j, y));
                        }
                    }
                    break;
                }
            }
            let (j, y) = match found {
                Some(x) => x,
                None => continue,
            };
            let mut ok = true;
            for m in j + 1..k {
                defs.clear();
                for_defs(&f.ops, &b.insts()[m], |d| defs.push(d));
                if defs.contains(&y) {
                    ok = false;
                }
            }
            if !ok {
                continue;
            }
            if let Inst::IBin(_, _, _, _, s1) = &mut *b.inst_mut(k) {
                *s1 = y;
            }
            dead[j] = true;
        }
        if dead.iter().any(|x| *x) {
            b.retain(|k, _| !dead[k]);
        }
    }
}

/// One address per stack slot (backend preparation, before addr_modes): lowering and constant
/// sinking leave a `SlotAddr(v, s)` next to each access; they become one value defined at the
/// entry, which the allocator keeps in a register, folds into the access (x64 [rbp + ..], arm64
/// [sp + ..]) or recomputes where it has no register (Alloc::remat), instead of an add per access.
pub fn unify_slot_addrs(f: &mut Func) {
    // (two slot-address definitions at least)
    if f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::SlotAddr(..))).take(2).count() < 2 {
        return;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut n_slot_defs = 0usize;
    // a call argument cannot be recomputed at its use (Alloc::remat excludes call arguments): an
    // entry definition of one stays live through the whole function and, in a large function, is
    // computed and spilled on every entry (a large interpreter's opcode(): ~245 slot addresses, 1238
    // instructions per call); such a SlotAddr keeps its own definition next to the call
    let mut call_arg = vec![false; nv];
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if matches!(i, Inst::SlotAddr(..)) {
                n_slot_defs += 1;
            }
            if let Some(CallRef { args, .. }) = f.ops.as_call(i) {
                for a in args {
                    call_arg[a.0 as usize] = true;
                }
            }
        }
    }
    if n_slot_defs < 2 {
        return;
    }
    let mut canon: FxHashMap<u32, VReg> = FxHashMap::default();
    let mut map: Vec<u32> = (0..nv as u32).collect();
    let mut order: Vec<u32> = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::SlotAddr(d, s) = i {
                if ndef[d.0 as usize] == 1 && !call_arg[d.0 as usize] {
                    let c = *canon.entry(*s).or_insert_with(|| {
                        order.push(*s);
                        VReg(u32::MAX)
                    });
                    let _ = c;
                }
            }
        }
    }
    if order.is_empty() {
        return;
    }
    for &s in &order {
        let v = f.vreg(Cls::I);
        canon.insert(s, v);
    }
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::SlotAddr(d, s) = i {
                if ndef[d.0 as usize] == 1 && !call_arg[d.0 as usize] {
                    map[d.0 as usize] = canon[s].0;
                }
            }
        }
    }
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        let mut k = 0;
        let mut keep = Vec::with_capacity(b.insts().len());
        for i in b.insts() {
            keep.push(!matches!(i, Inst::SlotAddr(d, _) if ndef[d.0 as usize] == 1 && !call_arg[d.0 as usize]));
        }
        b.retain(|_, _| {
            k += 1;
            keep[k - 1]
        });
        for i in b.insts_mut().iter_mut() {
            i.vregs_mut(&mut f.ops, |r| {
                if (r.0 as usize) < nv {
                    r.0 = map[r.0 as usize];
                }
            });
        }
        match &mut b.term {
            Term::Branch(c, _, _) => {
                if (c.0 as usize) < nv {
                    c.0 = map[c.0 as usize];
                }
            }
            t @ any_ret!() => t.vregs_mut(&mut f.ops, |v| {
                if (v.0 as usize) < nv {
                    v.0 = map[v.0 as usize];
                }
            }),
            _ => {}
        }
    }
    let p0 = f.blocks.pos(0).first().unwrap_or(f.blocks.term_pos(0));
    let defs: Vec<Inst> = order.iter().map(|s| Inst::SlotAddr(canon[s], *s)).collect();
    f.blocks.at_mut(0).splice(0..0, defs, p0);
}

/// Backend address modes (run on the codegen copy only, after every IR pass): a load or
/// store whose base is `p + (i << k)` (k <= 3) or `p + i`, computed in the same block for
/// this access only, becomes LoadX/StoreX and the address arithmetic disappears.
/// Copies of 1, 2, 4, 8 or 16 bytes become integer loads then stores, so address modes can fold
/// their addresses (a stable-partition step `copy(sel + count * 8, src, 8)` keeps `count << 3` and
/// the add as temporaries otherwise; as [base + index * 8] it is one store).
/// A small copy whose source was just loaded whole (same block, or the end of its one
/// predecessor, no write or call between): a store of that value. `retain`'s
/// `if keep(&v[i]) { v[j] = v[i] }` reads the element once.
fn copies_from_loaded(f: &mut Func) {
    if !any_inst_of(f, op::COPY, |i| matches!(i, Inst::Copy(_, _, 1 | 2 | 4 | 8))) {
        return;
    }
    let n = f.blocks.len();
    let mut npred = vec![0u32; n];
    let mut pred = vec![u32::MAX; n];
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs(&f.ops) {
            npred[t as usize] += 1;
            pred[t as usize] = bi as u32;
        }
    }
    // single-def `v = b + k`: accesses at [b + k] read the same bytes as at [v]
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let mut add_def: Vec<Option<(VReg, i64)>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::IBinI(IOp::Add, it, d, x, c) = *i {
                if it.bits == 64 && ndef[d.0 as usize] == 1 && ndef[x.0 as usize] == 1 && c.abs() < 1 << 30 {
                    add_def[d.0 as usize] = Some((x, c));
                }
            }
        }
    }
    for bi in 0..n {
        for k in 0..f.blocks.insts(bi).len() {
            let Inst::Copy(d, src, sz @ (1 | 2 | 4 | 8)) = f.blocks.insts(bi)[k] else { continue };
            let (sb, sk) = add_def[src.0 as usize].unwrap_or((src, 0));
            let at = |base: VReg, off: i32| -> Option<i64> {
                if base == src {
                    Some(sk + off as i64)
                } else if base == sb {
                    Some(off as i64)
                } else {
                    None
                }
            };
            let mut seen: Vec<VReg> = Vec::new();
            let mut found = None;
            let (mut b, mut end) = (bi, k);
            'scan: for hop in 0..2 {
                for j in (0..end).rev() {
                    let i = &f.blocks.insts(b)[j];
                    if let Inst::Load(Mem::Int(w, _), v, base, off) = *i {
                        if at(base, off) == Some(sk) && w as u32 == sz && !seen.contains(&v) {
                            found = Some(v);
                            break 'scan;
                        }
                    }
                    // a store through the source's own base beside the copied bytes leaves them
                    let beside = matches!(*i, Inst::Store(m, base, off, _) if at(base, off).is_some_and(|o| o >= sk + sz as i64 || o + mem_size(m) as i64 <= sk));
                    if !beside && matches!(i, Inst::Store(..) | Inst::StoreX(..) | Inst::VStore(..) | Inst::VStoreX(..) | Inst::VMaskStore(..) | Inst::Copy(..) | any_call!() | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..)) {
                        break 'scan;
                    }
                    let mut hit_src = false;
                    for_defs(&f.ops, i, |x| {
                        hit_src |= x == src || x == sb;
                        seen.push(x);
                    });
                    if hit_src {
                        break 'scan;
                    }
                }
                if hop == 1 || b == 0 || npred[b] != 1 || pred[b] == u32::MAX || pred[b] as usize == b || matches!(f.blocks[pred[b] as usize].term, Term::Invoke(..)) {
                    break;
                }
                b = pred[b] as usize;
                end = f.blocks.insts(b).len();
            }
            if let Some(v) = found {
                f.blocks.at_mut(bi).set(k, Inst::Store(Mem::Int(sz as u8, false), d, 0, v));
            }
        }
    }
}

pub fn expand_small_copies(f: &mut Func) {
    copies_from_loaded(f);
    for bi in 0..f.blocks.len() {
        if !f.blocks.insts(bi).iter().any(|i| matches!(i, Inst::Copy(_, _, 1 | 2 | 4 | 8 | 16))) {
            continue;
        }
        let (old, oldp) = f.blocks.at_mut(bi).take();
        let mut ins = Vec::with_capacity(old.len() + 4);
        let mut pos = Vec::with_capacity(old.len() + 4);
        for (i, p) in old.into_iter().zip(oldp) {
            match i {
                Inst::Copy(d, s2, n @ (1 | 2 | 4 | 8 | 16)) => {
                    let (w, k) = if n == 16 { (8u8, 2) } else { (n as u8, 1) };
                    let m = Mem::Int(w, false);
                    let ts: Vec<VReg> = (0..k).map(|_| f.vreg(Cls::I)).collect();
                    // every load before any store, as one memcpy reads its source
                    for (j, t) in ts.iter().enumerate() {
                        ins.push(Inst::Load(m, *t, s2, j as i32 * w as i32));
                        pos.push(p);
                    }
                    for (j, t) in ts.iter().enumerate() {
                        ins.push(Inst::Store(m, d, j as i32 * w as i32, *t));
                        pos.push(p);
                    }
                }
                other => {
                    ins.push(other);
                    pos.push(p);
                }
            }
        }
        f.blocks.at_mut(bi).replace(&ins, &pos);
    }
}

/// Late: `c ? 1 : 0` / `c ? 0 : 1` of a compare result c (0 / 1) is c / !c (setcc instead of
/// two constants and a cmov: `count += is_less as usize` after an Ordering became a select).
/// !c is the opposite compare made again when each of its operands has one definition, which runs
/// before the compare on every path (they hold the same values here: `setge` instead of
/// `setl; xor 1`), else c ^ 1. Runs after the last simplify, whose Ordering / phi folds read
/// selects of constants.
pub fn bool_selects(f: &mut Func) {
    if !any_inst_of(f, op::SEL, |i| matches!(i, Inst::Sel(..))) {
        return;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut k01: Vec<Option<i64>> = vec![None; nv];
    let mut cmp: Vec<Option<Cmp>> = vec![None; nv];
    let mut def_at = vec![(u32::MAX, 0usize); nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k);
            });
            match *i {
                Inst::Iconst(d, k @ (0 | 1)) => k01[d.0 as usize] = Some(k),
                _ => {
                    if let Some((d, c)) = Cmp::of(i) {
                        cmp[d.0 as usize] = Some(c);
                    }
                }
            }
        }
    }
    let one = |v: VReg, ndef: &[u32]| ndef[v.0 as usize] == 1;
    let negs = f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(*i, Inst::Sel(_, c, x, y) if cmp[c.0 as usize].is_some() && k01[x.0 as usize] == Some(0) && k01[y.0 as usize] == Some(1))));
    let dom = negs.then(|| crate::dom::Dom::new(f));
    let held = |cc: Cmp, at: (u32, usize)| {
        let mut h = dom.is_some();
        cc.uses(|o| {
            let d = def_at[o.0 as usize];
            h &= one(o, &ndef) && (d.0 == u32::MAX || dom.as_ref().is_some_and(|dm| dm.before(d, at)));
        });
        h
    };
    let vregs = &f.vregs;
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in b.insts_mut().iter_mut() {
            if let Inst::Sel(d, c, x, y) = *i {
                let Some(cc) = cmp[c.0 as usize] else { continue };
                if !one(c, &ndef) || !one(x, &ndef) || !one(y, &ndef) || vregs[d.0 as usize].cls() != Cls::I {
                    continue;
                }
                let held = k01[x.0 as usize] == Some(0) && held(cc, def_at[c.0 as usize]);
                match (k01[x.0 as usize], k01[y.0 as usize]) {
                    (Some(1), Some(0)) => *i = Inst::Mov(d, c),
                    (Some(0), Some(1)) => {
                        *i = match cc.not() {
                            Some(n) if held => n.inst(d),
                            _ => Inst::IBinI(IOp::Xor, U64, d, c, 1),
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Copies that only stand in for a loop counter: rotation leaves `t = i` in a range loop's entry
/// test and again in the latch's copy of that test, after `i += 1` (`let n = self.start` of an
/// inlined `Range::next` in the header), and the body reads t. Wherever t is read it holds i's
/// value, yet both live in registers of their own and every iteration moves one into the other
/// (`add r12, 1; mov rbx, r12`); LLVM's phi is one register. A vreg t (no parameter) whose two or
/// more definitions are all `t = x` of one x (itself no such copy) is read as x where x still
/// holds t's value on every path to the read: a forward must-analysis, a copy sets it, any other
/// definition of x clears it. When that holds at every read of t, its reads take x and its
/// copies go. A step of x above reads of t (`Range::next` moves on before the body runs) first
/// moves below them. RELAX_OPT=-ivcopy: off (bisection). Returns whether anything changed.
pub fn fold_iv_copies(f: &mut Func) -> bool {
    if crate::stats::opt_env_off("-ivcopy") {
        return false;
    }
    let nv = f.vregs.len();
    const NONE: u32 = u32::MAX;
    const MIXED: u32 = u32::MAX - 1;
    // per vreg: the source of every definition so far (NONE: no definition, MIXED: other
    // definitions), and the definition count
    let mut src = vec![NONE; nv];
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        src[p.vreg.0 as usize] = MIXED;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| {
                let s = match *i {
                    Inst::Mov(dd, x) if dd == d && x != d && f.cls(x) == f.vregs[d.0 as usize].cls() => x.0,
                    _ => MIXED,
                };
                let at = &mut src[d.0 as usize];
                *at = if *at == NONE || *at == s { s } else { MIXED };
                ndef[d.0 as usize] += 1;
            });
        }
    }
    // the candidates (t, x), by t and by x
    let is_copy_of = |v: usize| ndef[v] >= 2 && src[v] < MIXED;
    let cand: Vec<(VReg, VReg)> = (0..nv).filter(|&v| is_copy_of(v) && !is_copy_of(src[v] as usize)).map(|v| (VReg(v as u32), VReg(src[v]))).collect();
    if cand.is_empty() {
        return false;
    }
    let nc = cand.len();
    let w = nc.div_ceil(64);
    let mut by_t = vec![NONE; nv];
    let mut by_x: Vec<Vec<u32>> = vec![Vec::new(); nv];
    for (c, &(t, x)) in cand.iter().enumerate() {
        by_t[t.0 as usize] = c as u32;
        by_x[x.0 as usize].push(c as u32);
    }
    let sunk = sink_counter_steps(f, &cand, &by_t, &by_x, &ndef);
    let bit = |s: &[u64], c: usize| s[c / 64] >> (c % 64) & 1 != 0;
    // one instruction's effect: a copy (t's only kind of definition) sets its bit, a definition
    // of x clears the bits of x's copies
    let step = |s: &mut [u64], i: &Inst| {
        for_defs(&f.ops, i, |d| {
            let c = by_t[d.0 as usize];
            if c != NONE {
                s[c as usize / 64] |= 1 << (c % 64);
            }
            for &c in &by_x[d.0 as usize] {
                s[c as usize / 64] &= !(1 << (c % 64));
            }
        });
    };
    let nb = f.blocks.len();
    let reach = reachable(f);
    let preds = crate::regalloc::preds_of(f, &reach);
    let order = crate::frame::block_rpo(f);
    let mut inn = vec![!0u64; nb * w];
    let mut out = vec![!0u64; nb * w];
    let mut cur = vec![0u64; w];
    let mut again = true;
    while again {
        again = false;
        for &b in &order {
            let bi = b as usize;
            if !reach[bi] {
                continue;
            }
            // (at the entry t holds nothing yet)
            cur.fill(if bi == 0 { 0 } else { !0 });
            for &p in &preds[bi] {
                bit_and_assign(&mut cur, &out[p as usize * w..][..w]);
            }
            inn[bi * w..bi * w + w].copy_from_slice(&cur);
            for i in f.blocks.insts(bi) {
                step(&mut cur, i);
            }
            if out[bi * w..bi * w + w] != cur[..] {
                out[bi * w..bi * w + w].copy_from_slice(&cur);
                again = true;
            }
        }
    }
    // every read of t where x holds its value (and none in a block the entry does not reach)
    let mut ok = vec![true; nc];
    let mut uses = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut check = |cur: &[u64], u: VReg| {
            let c = by_t[u.0 as usize];
            if c != NONE && !(reach[bi] && bit(cur, c as usize)) {
                ok[c as usize] = false;
            }
        };
        if reach[bi] {
            cur.copy_from_slice(&inn[bi * w..bi * w + w]);
        }
        for i in b.insts {
            for_uses(&f.ops, i, |u| check(&cur, u));
            step(&mut cur, i);
        }
        term_uses(&f.ops, &b.term, &mut uses);
        for &u in &uses {
            check(&cur, u);
        }
    }
    if !ok.contains(&true) {
        return sunk;
    }
    // t's copies go; every other instruction holds t as an operand only
    let to = |v: VReg| -> Option<VReg> {
        let c = by_t[v.0 as usize];
        (c != NONE && ok[c as usize]).then(|| cand[c as usize].1)
    };
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        let mut k = 0;
        while k < b.insts().len() {
            if let Inst::Mov(d, _) = b.insts()[k] {
                if to(d).is_some() {
                    b.remove(k);
                    continue;
                }
            }
            b.inst_mut(k).vregs_mut(&mut f.ops, |r| {
                if let Some(x) = to(*r) {
                    *r = x;
                }
            });
            k += 1;
        }
        b.term.vregs_mut(&mut f.ops, |r| {
            if let Some(x) = to(*r) {
                *r = x;
            }
        });
    }
    true
}

/// Moves a counter's step `x = x + K` (or `u = x + K; x = u`, u read there alone) down its block to
/// the next access of x, when a copy t of x (`cand`) is read on the way: t and x then agree at
/// those reads. The step may add to a copy of x.
fn sink_counter_steps(f: &mut Func, cand: &[(VReg, VReg)], by_t: &[u32], by_x: &[Vec<u32>], ndef: &[u32]) -> bool {
    let copies = |v: VReg, x: VReg| by_t[v.0 as usize] != u32::MAX && cand[by_t[v.0 as usize] as usize].1 == x;
    let mut nuse: Option<Vec<u32>> = None;
    let mut sunk = false;
    for bi in 0..f.blocks.len() {
        let mut k = f.blocks.insts(bi).len();
        while k > 0 {
            k -= 1;
            let insts = f.blocks.insts(bi);
            // the step (type, x, what it adds to, K), and the add a move of its result completes
            let (it, x, from, by, add) = match insts[k] {
                Inst::IBinI(IOp::Add, it, x, from, by) if !by_x[x.0 as usize].is_empty() => (it, x, from, by, None),
                Inst::Mov(x, u) if !by_x[x.0 as usize].is_empty() && ndef[u.0 as usize] == 1 => {
                    let Some(j) = insts[..k].iter().rposition(|i| matches!(*i, Inst::IBinI(IOp::Add, _, d, ..) if d == u)) else { continue };
                    let Inst::IBinI(_, it, _, from, by) = insts[j] else { unreachable!() };
                    let mut moved = false;
                    for i in &insts[j..k] { for_defs(&f.ops, i, |d| moved |= d == from); }
                    if moved { continue; }
                    (it, x, from, by, Some((j, u)))
                }
                _ => continue,
            };
            if from != x && !copies(from, x) { continue; }
            let (mut read, mut to) = (false, None);
            for (m, i) in insts.iter().enumerate().skip(k + 1) {
                let mut stop = false;
                for_uses(&f.ops, i, |u| stop |= u == x);
                for_defs(&f.ops, i, |d| stop |= d == x || d == from);
                if stop { to = Some(m); break; }
                for_uses(&f.ops, i, |u| read |= copies(u, x));
            }
            let Some(to) = to.filter(|_| read) else { continue };
            if let Some((_, u)) = add {
                let nuse = nuse.get_or_insert_with(|| {
                    let (mut n, mut uses) = (vec![0u32; f.vregs.len()], Vec::new());
                    for b in &f.blocks {
                        for i in b.insts { for_uses(&f.ops, i, |u| n[u.0 as usize] += 1); }
                        term_uses(&f.ops, &b.term, &mut uses);
                        for u in &uses { n[u.0 as usize] += 1; }
                    }
                    n
                });
                if nuse[u.0 as usize] != 1 { continue; }
            }
            let mut b = f.blocks.at_mut(bi);
            b.set(k, Inst::IBinI(IOp::Add, it, x, from, by));
            b.move_inst(k, to - 1);
            if let Some((j, _)) = add {
                b.remove(j);
                k -= 1;
            }
            sunk = true;
        }
    }
    sunk
}

pub fn addr_modes(f: &mut Func) {
    fold_iv_copies(f);
    bool_selects(f);
    unify_slot_addrs(f);
    fold_shift_masks(f);
    expand_small_copies(f);
    // an access folds only a base that a 64-bit add of its own block defines
    let adds = |b: BlockRef| b.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::Add, it, ..) if it.bits == 64)) && b.insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..) | Inst::VLoad(..) | Inst::VStore(..)));
    if !f.blocks.iter().any(adds) {
        return;
    }
    let nv = f.vregs.len();
    let mut uses = Vec::new();
    let mut defs = Vec::new();
    let mut nuse = vec![0u32; nv];
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| {
                nuse[u.0 as usize] += 1;
            });
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
            });
        }
        term_uses(&f.ops, &b.term, &mut uses);
        for u in &uses {
            nuse[u.0 as usize] += 1;
        }
    }
    // index of the defining inst in this block for single-def vregs (an entry of an earlier
    // block does not count: `stamp` is the block's number from 1)
    let mut def_in: Vec<(u32, u32)> = vec![(0, 0); nv];
    let mut blk_base: DenseVRegMap<u32> = DenseVRegMap::default();
    for bn in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bn);
        if !adds(b.as_ref()) {
            continue;
        }
        let stamp = bn as u32 + 1;
        let n = b.insts().len();
        let mut dead = vec![false; n];
        // x64: uses of a vreg as an access's base in this block; an address every use of which is
        // such an access folds into each of them (SIB with any scale and displacement is free),
        // so the add and shift go (lomuto partition: one element loaded and stored through
        // [v + i*4])
        blk_base.clear();
        if cfg!(target_arch = "x86_64") {
            let bases = || b.insts().iter().filter_map(|i| match i {
                Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _) => Some(*base),
                _ => None,
            });
            for v in bases() {
                *blk_base.or_insert(v, 0) += 1;
            }
            for v in bases() {
                if blk_base.get(v).is_some_and(|c| *c != nuse[v.0 as usize]) { blk_base.remove(v); }
            }
        }
        for k in 0..n {
            let (m, base, off) = match &b.insts()[k] {
                Inst::Load(m, _, base, off) => (*m, *base, *off),
                Inst::Store(m, base, off, _) => (*m, *base, *off),
                // vectors too: movups takes any SIB form; arm64's ldr q an unscaled or x16-scaled
                // register (other shifts: one shifted add instead of a shift and an add)
                Inst::VLoad(_, base, off) | Inst::VStore(base, off, _) => (Mem::Int(8, false), *base, *off),
                i => {
                    for_defs(&f.ops, i, |d| {
                        if ndef[d.0 as usize] == 1 {
                            def_in[d.0 as usize] = (stamp, k as u32);
                        }
                    });
                    continue;
                }
            };
            // arm64: an address read by several accesses (a load and a store of one element) is
            // folded into each one that needs no displacement ([x, x{, lsl #size}] is free); the
            // add stays for the others and goes with its last use
            let def_at = |v: VReg| def_in.get(v.0 as usize).filter(|e| e.0 == stamp).map(|e| e.1 as usize);
            let ai = match def_at(base) {
                Some(ai) if (nuse[base.0 as usize] == 1 || cfg!(target_arch = "aarch64") || blk_base.contains(base)) && !dead[ai] => ai,
                _ => continue,
            };
            let shared_add = nuse[base.0 as usize] > 1;
            let (p, q) = match b.insts()[ai] {
                Inst::IBin(IOp::Add, it, _, p, q) if it.bits == 64 => (p, q),
                _ => continue,
            };
            // which operand is the scaled index
            // arm64: the access's own scale (q: 16, else its size) is free in the register-offset
            // form, so a shift shared by several accesses (a load and a store of one element) is
            // folded into each; it goes when its last use does
            let vector = matches!(b.insts()[k], Inst::VLoad(..) | Inst::VStore(..));
            let natural = if vector {
                4
            } else {
                match m {
                    Mem::Int(n, _) => n.trailing_zeros() as i64,
                    Mem::F32 => 2,
                    Mem::F64 => 3,
                }
            };
            let mut found: Option<(VReg, VReg, u8, Option<usize>)> = None;
            for (pp, qq) in [(p, q), (q, p)] {
                if let Some(si) = def_at(qq) {
                    if let Inst::IBinI(IOp::Shl, it, _, idx, sh) = b.insts()[si] {
                        let shared_ok = cfg!(target_arch = "aarch64") && sh == natural;
                        if (nuse[qq.0 as usize] == 1 || shared_ok) && !dead[si] {
                            // scaled index: x86-64 scales 1..8; arm64 vector accesses also 16
                            let max_sh = if cfg!(target_arch = "aarch64") && vector { 4 } else { 3 };
                            if it.bits == 64 && sh <= max_sh {
                                found = Some((pp, idx, sh as u8, Some(si)));
                                break;
                            }
                        }
                    }
                }
            }
            let (pp, idx, sh, si) = match found {
                Some(x) => x,
                None => (p, q, 0, None),
            };
            // `idx = x +- c` computed in this block for this access only: index by x, fold c into
            // the offset (the add goes). When idx is used elsewhere too it is computed anyway:
            // indexing by it is free and keeps arm64's register-offset form.
            let idx_orig = idx;
            let mut idx = idx;
            let mut extra: i64 = 0;
            let mut fold_at: Option<usize> = None;
            let mut dec_idx: Option<(VReg, VReg)> = None;
            // a shift that stays for other uses keeps reading idx: no folding through it
            let shift_stays = shared_add || si.is_some_and(|si| matches!(b.insts()[si], Inst::IBinI(_, _, sv, _, _) if nuse[sv.0 as usize] > 1));
            if shared_add && cfg!(target_arch = "aarch64") && (off != 0 || !(sh == 0 || sh as i64 == natural)) {
                continue;
            }
            if let Some(ii) = def_at(idx).filter(|_| !shift_stays) {
                // x64: the displacement is free in every form, so an index used elsewhere too is
                // still replaced by its operand here (`a[j - 1]` reads [b + j*4 - 4]; the subtract
                // stays for its other uses and can then sink to them); arm64 keeps the
                // register-offset form instead
                let shared_ok = cfg!(target_arch = "x86_64") && !dead[ii];
                if (nuse[idx.0 as usize] == 1 && !dead[ii]) || shared_ok {
                    let xc = match b.insts()[ii] {
                        Inst::IBinI(IOp::Add, it, _, x, c) if it.bits == 64 && c.abs() < (1 << 20) => Some((x, c)),
                        Inst::IBinI(IOp::Sub, it, _, x, c) if it.bits == 64 && c.abs() < (1 << 20) => Some((x, -c)),
                        _ => None,
                    };
                    if let Some((x, c)) = xc {
                        let mut ok2 = true;
                        for j in ii + 1..k {
                            uses_defs(&f.ops, &b.insts()[j], &mut uses, &mut defs);
                            if defs.contains(&x) {
                                ok2 = false;
                            }
                        }
                        if ok2 {
                            idx = x;
                            extra = c << sh;
                            if nuse[idx_orig.0 as usize] == 1 {
                                fold_at = Some(ii);
                            } else {
                                dec_idx = Some((idx_orig, x));
                            }
                        }
                    }
                }
            }
            // operands must not be redefined between their use in the arithmetic and here: the base
            // after the add, the index after the shift (or the add, unscaled); a def before its use
            // (a SlotAddr / constant made right before the add) is fine
            let idx_from = si.unwrap_or(ai);
            let mut clobbered = false;
            for j in idx_from.min(ai) + 1..k {
                uses_defs(&f.ops, &b.insts()[j], &mut uses, &mut defs);
                if (j > ai && defs.contains(&pp)) || (j > idx_from && defs.contains(&idx)) {
                    clobbered = true;
                }
            }
            if clobbered {
                continue;
            }
            if let Some((old, new)) = dec_idx {
                nuse[old.0 as usize] -= 1;
                nuse[new.0 as usize] += 1;
            }
            b.set(k, match b.insts()[k] {
                Inst::Load(m, d, _, off2) => Inst::LoadX(m, d, pp, idx, sh, off2 + extra as i32),
                Inst::Store(m, _, off2, v) => Inst::StoreX(m, pp, idx, sh, off2 + extra as i32, v),
                Inst::VLoad(d, _, off2) => Inst::VLoadX(d, pp, idx, sh, off2 + extra as i32),
                Inst::VStore(_, off2, v) => Inst::VStoreX(pp, idx, sh, off2 + extra as i32, v),
                ref other => other.clone(),
            });
            if shared_add {
                nuse[base.0 as usize] -= 1;
                if nuse[base.0 as usize] > 0 {
                    // the add stays (with its shift): the access reads its operands too
                    nuse[pp.0 as usize] += 1;
                    nuse[idx.0 as usize] += 1;
                    continue;
                }
            }
            dead[ai] = true;
            if let Some(ii) = fold_at {
                dead[ii] = true;
            }
            if let Some(si) = si {
                // a shared shift (arm64) stays for its other uses; the access reads its operand
                let sv = match b.insts()[si] {
                    Inst::IBinI(_, _, sv, _, _) => sv,
                    _ => unreachable!(),
                };
                nuse[sv.0 as usize] -= 1;
                if nuse[sv.0 as usize] == 0 {
                    dead[si] = true;
                } else {
                    nuse[idx.0 as usize] += 1;
                }
            }
        }
        if dead.iter().any(|x| *x) {
            b.retain(|k, _| !dead[k]);
        }
    }
}

/// Loop rotation on the codegen copy: a latch ending in `jump H` to a loop header whose
/// block is only a short compare-and-branch gets a copy of that test, so each iteration
/// runs one conditional branch at the bottom instead of a jump plus the header test.
/// A latch whose branch goes back to the header on its false edge (`if skip { continue }`)
/// gets the copy as a new block laid out after it: the latch falls into the test instead of
/// jumping to the header. One that goes back on its true edge gets such a block too (a branch
/// target of its own), so the edge stays inside the rotated loop. Header values used only in the header get fresh vregs in the copy;
/// a header value the loop reads elsewhere (`let i = it.start` of a range's `next`, a loaded length) keeps its
/// vreg -- the copy is the very code the jump would have run, so it defines the same values.
pub fn rotate_loops(f: &mut Func) {
    rotate_loops_with_analysis(f, &mut FuncAnalysis::new());
}

pub fn rotate_loops_with_analysis(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let changed = rotate_loops_in(f, a);
    // The counter copies the rotated tests left: the loop passes that follow see one recurrence.
    if changed { fold_iv_copies(f); }
    a.apply_if(changed, PassMut::Cfg)
}

fn rotate_loops_in(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if forward_only(f) {
        return false;
    }
    let n = f.blocks.len();
    let (dom, loops) = a.dom_header_loops(f);
    let dominates = |a: u32, b: u32| dom.reaches_and_dominates(a, b);
    let mut uses = Vec::new();
    let mut defs = Vec::new();
    let mut nuse = vec![0u32; f.vregs.len()];
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut uses);
        for u in &uses {
            nuse[u.0 as usize] += 1;
        }
    }
    // the blocks' counts as they came (a counted build's): a header's copy runs at most as often
    // as its latch and its header's iterations
    let counts: Vec<f32> = f.blocks.iter().map(|b| b.count()).collect();
    // latches ending in a branch whose false edge goes to the header get a new block with the
    // header's copy there (laid out after the latch below)
    let mut added = false;
    let mut changed = false;
    // the blocks added below (index n + k): the (latch, header) edge each one sits on
    let mut made: Vec<(u32, u32)> = Vec::new();
    // small scratch for header-local use counts (hb.insts.len() <= 4 -> <= 12 uses, no O(nv) alloc!)
    let mut local_uses: Vec<(VReg, u32)> = Vec::with_capacity(12);
    for l in 0..n {
        // (header, the latch is a branch, its true edge is the back edge)
        let (h, branch_latch, true_edge) = match f.blocks[l].term {
            Term::Jump(h) if dom.idom(l as u32) != u32::MAX && dominates(h, l as u32) => (h as usize, false, false),
            Term::Branch(_, t, e) if t != e && e as usize != l && dom.idom(l as u32) != u32::MAX && dominates(e, l as u32) => (e as usize, true, false),
            // `if skip { continue }` written as a branch back on its true edge (a `continue 'outer`
            // from a test in the body, a filter's early `continue`): without its own copy the
            // edge leaves the rotated loop for the original header, and the code placed between
            // that header and the rotated body (the preheader's copies and invariant set-up)
            // runs again on every such continue
            Term::Branch(_, t, e) if t != e && t as usize != l && dom.idom(l as u32) != u32::MAX && dominates(t, l as u32) => (t as usize, true, true),
            _ => continue,
        };
        if f.blocks.insts(h).len() > 4 || !matches!(f.blocks[h].term, Term::Branch(..)) {
            continue;
        }
        let hb = f.blocks.at(h).to_buf();
        // only a header that exits its loop (LLVM LoopRotate: `L->isLoopExiting(OrigHeader)`):
        // when both of its edges stay inside (inflate's block loop tests `in_len - in_pos >= 8`
        // for a fast or a slow refill), the latch's copy enters the loop at either target, the
        // loop has two entries and is no natural loop any more -- the loop splitter, the
        // cold-call split and loop depths no longer see it
        let Term::Branch(_, ht, he) = hb.term else { unreachable!() };
        // (a header whose own branch an earlier latch rotation sent to a new block: that block
        // sits on the edge latch -> outer header, inside a loop when both ends are)
        let inside = |m: &[bool], x: u32| -> bool {
            match (x as usize).checked_sub(n) {
                None => m[x as usize],
                Some(k) => m[made[k].0 as usize] && m[made[k].1 as usize],
            }
        };
        match loops.iter().find(|(x, _)| *x as usize == h) {
            Some((_, m)) if inside(m, ht) != inside(m, he) => {}
            _ if crate::stats::opt_env_off("-rotexit") => {}
            _ => continue,
        }
        // header defs must be used only inside the header (they get fresh copies)
        let mut ok = true;
        local_uses.clear();
        let mut bump_local = |u: VReg| {
            if let Some(e) = local_uses.iter_mut().find(|x| x.0 == u) {
                e.1 += 1;
            } else {
                local_uses.push((u, 1));
            }
        };
        for i in &hb.insts {
            match i {
                Inst::Iconst(..) | Inst::Fconst(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::IBinI(..) | Inst::IBin(..) | Inst::Mov(..) | Inst::Conv(..) | Inst::Load(..) => {}
                _ => ok = false,
            }
            for_uses(&f.ops, i, &mut bump_local);
        }
        term_uses(&f.ops, &hb.term, &mut uses);
        for &u in &uses {
            bump_local(u);
        }
        // (header def, its copy's vreg): u32::MAX = a fresh one, the def itself when the loop
        // reads it outside the header
        let mut map: Vec<(VReg, VReg)> = Vec::new();
        for i in &hb.insts {
            uses_defs(&f.ops, i, &mut uses, &mut defs);
            if matches!(i, Inst::IBin(IOp::Div | IOp::Rem, ..)) {
                ok = false;
            }
            for d in &defs {
                let loc_cnt = local_uses.iter().find(|x| x.0 == *d).map_or(0, |x| x.1);
                let keep = nuse[d.0 as usize] != loc_cnt;
                map.push((*d, if keep { *d } else { VReg(u32::MAX) }));
            }
        }
        // a header def read in the header before it is (re)defined carries its value around
        // the loop (`n = n - 1`): the copy must update the real vreg, not a fresh one
        let mut seen_def: Vec<VReg> = Vec::new();
        for i in &hb.insts {
            uses_defs(&f.ops, i, &mut uses, &mut defs);
            if uses.iter().any(|u| map.iter().any(|(a, b)| a == u && a != b) && !seen_def.contains(u)) {
                ok = false;
            }
            seen_def.extend(defs.iter().cloned());
        }
        if !ok {
            continue;
        }
        changed = true;
        for m in map.iter_mut() {
            if m.1 == VReg(u32::MAX) {
                let c = f.cls(m.0);
                m.1 = f.vreg(c);
            }
        }
        let look = |v: VReg| -> VReg {
            for (a, b) in &map {
                if *a == v {
                    return *b;
                }
            }
            v
        };
        let insts: Vec<Inst> = hb.insts.iter().map(|i| map_inst(&mut f.ops, i, &look, 0)).collect();
        let term = match hb.term {
            Term::Branch(c, t, e) => Term::Branch(look(c), t, e),
            t => t,
        };
        let lc = counts[l];
        if branch_latch {
            let nb = f.blocks.len() as u32;
            let count = if counts[h] >= 0.0 && lc >= 0.0 { counts[h].min(lc) } else { hb.count };
            f.blocks.push(BlockBuf { insts, pos: hb.pos.clone(), term, term_pos: hb.term_pos, count });
            made.push((l as u32, h as u32));
            if let Term::Branch(_, ref mut t, ref mut e) = f.blocks[l].term {
                if true_edge {
                    *t = nb;
                } else {
                    *e = nb;
                }
            }
            added = true;
        } else {
            f.blocks.at_mut(l).extend_with(&insts, &hb.pos);
            f.blocks[l].term = term;
            f.blocks.set_term_pos(l, hb.term_pos);
        }
        // the header now runs on entry (and on the edges into it not rotated), its copy each
        // iteration: the latch's count leaves the header's (LLVM LoopRotate moves the header's
        // weight the same way). A header that kept its loop's count looked as hot as the loop to
        // a counted build's layout and loop alignment (x64 loop_heads): its fall-in kept the
        // rotated loop's head from its padding, and the head landed wherever the code before it
        // ended (zz_position_loop of relax-bench-rt: 0.73 or 1.27 ms by where its O3 code sat).
        // (A branch latch sends back at most its count: the header's count may come out low,
        // never high.) RELAX_OPT=-rotcount: the header keeps its count.
        if f.blocks.count(h) >= 0.0 && lc >= 0.0 && !crate::stats::opt_env_off("-rotcount") {
            f.blocks.set_count(h, (f.blocks.count(h) - lc).max(0.0));
        }
    }
    // the header copies follow their latches (a branch's false target is laid out next)
    if added {
        relayout(f);
    }
    changed
}

/// The stack slots' addresses and uses: `vs[v]` = (slot, offset) of a vreg holding a slot
/// address (single-definition SlotAddr, adds and moves of it; slot u32::MAX = none); a slot
/// escapes when its address goes anywhere but a load / store / copy base or a copy source.
#[derive(PartialEq)]
pub struct SlotScan {
    pub vs: Vec<(u32, i64)>,
    pub esc: Vec<bool>,
    pub writes: Vec<u32>,
    pub reads: Vec<u32>,
    /// end of the furthest byte read
    pub rd_end: Vec<i64>,
    /// a copy into the slot's start from a bounded range of another slot: (block, inst, source slot)
    pub whole: Vec<Option<(usize, usize, u32)>>,
    /// Copies with a known source slot, in program order. Both forwarding
    /// and coalescing inspect their offsets before doing control-flow work.
    pub copies: Vec<(usize, usize)>,
    /// Slot accesses and calls with slot arguments in instruction order.
    pub accesses: Vec<(u32, u32)>,
    /// An address added to a runtime offset can seed a dynamic read.
    pub dynamic: bool,
    /// The unrestricted address closure also meets SROA's narrower derivation rules.
    sroa_compatible: bool,
    /// A ret slot escaping only into one call's arguments: (block, inst). `esc` stays
    /// conservative for the other passes; forwarding counts this call as a write.
    pub ret_call: Vec<Option<(usize, usize)>>,
    /// The call arguments a slot's address (or an address inside it) is passed as: (block, inst,
    /// argument index), direct and host callees only.
    pub call_args: Vec<Vec<(usize, usize, u32)>>,
    /// The slot escapes otherwise than as such a call argument (stored, returned, an indirect
    /// callee, an address defined more than once, ...): `esc` without the call arguments.
    pub esc_other: Vec<bool>,
}

pub fn slot_scan(f: &Func) -> SlotScan {
    slot_scan_inner(f, false)
}

pub fn slot_scan_inner(f: &Func, terminal_calls: bool) -> SlotScan {
    scan_slots::<true>(f, terminal_calls, None)
}

/// `FULL` off: only `vs`, `call_args` and `esc_other` are filled in; the rest stays empty.
fn scan_slots<const FULL: bool>(f: &Func, terminal_calls: bool, prior: Option<&[u32]>) -> SlotScan {
    let ns = f.slots.len();
    let nv = f.vregs.len();
    // no instruction takes a slot's address: nothing points into a slot
    if ns == 0 || !any_inst_of(f, op::SLOT_ADDR, |i| matches!(i, Inst::SlotAddr(..))) {
        return SlotScan { vs: vec![(u32::MAX, 0); nv], esc: vec![false; ns], writes: vec![0; ns], reads: vec![0; ns], rd_end: vec![0; ns], whole: vec![None; ns], copies: Vec::new(), accesses: Vec::new(), dynamic: false, sroa_compatible: false, ret_call: vec![None; ns], call_args: vec![Vec::new(); ns], esc_other: vec![false; ns] };
    }
    let mut guard = Scratch::take(SLOT_SCRATCH, true);
    let scratch = guard.get(nv.max(f.blocks.len()));
    let counts = reset_vec(&mut scratch.ndef, if prior.is_some() { 0 } else { nv }, 0u32);
    if prior.is_none() {
        for p in &f.params { counts[p.vreg.0 as usize] += 1; }
    }
    const NONE: u32 = u32::MAX;
    // Link each move and offset to its source. A derived address can
    // have only one definition, so its root reaches it at most once.
    let first = reset_vec(&mut scratch.first, nv, NONE);
    let derived = &mut scratch.derived;
    let addrs = &mut scratch.addrs;
    scratch_ready(derived, 1);
    scratch_ready(addrs, 1);
    for b in &f.blocks {
        for i in b.insts {
            if prior.is_none() { for_defs(&f.ops, i, |d| counts[d.0 as usize] += 1); }
            let (d, x, k) = match *i {
                Inst::SlotAddr(d, s) => { addrs.push((d, s)); continue; }
                Inst::Mov(d, x) => (d, x, 0),
                Inst::IBinI(IOp::Add, t, d, x, k) if pointer_wide(t) => (d, x, k),
                _ => continue,
            };
            let next = std::mem::replace(&mut first[x.0 as usize], derived.len() as u32);
            derived.push((k, d, next));
        }
    }
    let ndef = prior.unwrap_or(counts);
    let mut vs: Vec<(u32, i64)> = vec![(NONE, 0); nv];
    let mut multi = vec![false; ns];
    let mut sroa_compatible = !terminal_calls;
    while let Some((v, sl)) = addrs.pop() {
        if ndef[v.0 as usize] != 1 {
            multi[sl as usize] = true;
            sroa_compatible = false;
            continue;
        }
        vs[v.0 as usize].0 = sl;
        let off = vs[v.0 as usize].1;
        let mut at = first[v.0 as usize];
        while at != NONE {
            let (k, d, next) = derived[at as usize];
            at = next;
            if ndef[d.0 as usize] != 1 { continue; }
            // An unrepresentable offset breaks the chain. The escape scan
            // below then rejects this use of the source address.
            let Some(sum) = off.checked_add(k) else { sroa_compatible = false; continue };
            vs[d.0 as usize] = (sl, sum);
            if first[d.0 as usize] != NONE { addrs.push((d, sl)); }
        }
    }
    // per slot: escaped, write count, the one whole copy (block, inst, source slot)
    // Poison a potential result-buffer call on any other escape or a second call.
    const BAD_CALL: (usize, usize) = (usize::MAX, usize::MAX);
    let nf = if FULL { ns } else { 0 };
    let mut ret_call = multi[..nf].iter().map(|&m| m.then_some(BAD_CALL)).collect::<Vec<_>>();
    let mut esc = multi;
    let mut writes = vec![0u32; nf];
    // end of the furthest byte read (a copy of fewer bytes than the slot holds -- its tail
    // padding -- still covers every read)
    let mut rd_end = vec![0i64; nf];
    let mut call_args: Vec<Vec<(usize, usize, u32)>> = vec![Vec::new(); ns];
    let mut whole: Vec<Option<(usize, usize, u32)>> = vec![None; nf];
    let mut copies = Vec::new();
    let mut accesses = Vec::new();
    let mut dynamic = false;
    let mut reads = vec![0u32; nf];
    let sl = |v: VReg| vs[v.0 as usize].0;
    let leak = |s: u32, esc: &mut [bool], ret_call: &mut [Option<(usize, usize)>]| {
        if s != NONE {
            esc[s as usize] = true;
            if FULL { ret_call[s as usize] = Some(BAD_CALL); }
        }
    };
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            match i {
                Inst::Load(m, _, base, off) => {
                    if FULL && sl(*base) != NONE {
                        accesses.push((bi as u32, ii as u32));
                        reads[sl(*base) as usize] += 1;
                        let e = &mut rd_end[sl(*base) as usize];
                        *e = (*e).max(vs[base.0 as usize].1.saturating_add(*off as i64 + mem_size(*m) as i64));
                    }
                }
                Inst::VLoad(d, base, off) => {
                    if FULL && sl(*base) != NONE {
                        accesses.push((bi as u32, ii as u32));
                        reads[sl(*base) as usize] += 1;
                        let e = &mut rd_end[sl(*base) as usize];
                        *e = (*e).max(vs[base.0 as usize].1.saturating_add(*off as i64 + vec_bytes(&f.vregs, *d)));
                    }
                }
                Inst::LoadX(_, _, base, x, _, _) | Inst::VLoadX(_, base, x, _, _) => {
                    if FULL && sl(*base) != NONE {
                        accesses.push((bi as u32, ii as u32));
                        reads[sl(*base) as usize] += 1;
                        rd_end[sl(*base) as usize] = i64::MAX;
                    }
                    leak(sl(*x), &mut esc, &mut ret_call);
                }
                Inst::Store(_, base, _, src) | Inst::VStore(base, _, src) => {
                    if FULL && sl(*base) != NONE {
                        accesses.push((bi as u32, ii as u32));
                        writes[sl(*base) as usize] += 1;
                    }
                    leak(sl(*src), &mut esc, &mut ret_call);
                }
                Inst::StoreX(_, base, x, _, _, src) | Inst::VStoreX(base, x, _, _, src) => {
                    if FULL && sl(*base) != NONE {
                        accesses.push((bi as u32, ii as u32));
                        writes[sl(*base) as usize] += 1;
                    }
                    leak(sl(*x), &mut esc, &mut ret_call);
                    leak(sl(*src), &mut esc, &mut ret_call);
                }
                Inst::Copy(..) if !FULL => {}
                Inst::Copy(d, s, n) => {
                    if sl(*d) != NONE || sl(*s) != NONE {
                        accesses.push((bi as u32, ii as u32));
                    }
                    if sl(*s) != NONE {
                        copies.push((bi, ii));
                        reads[sl(*s) as usize] += 1;
                        let e = &mut rd_end[sl(*s) as usize];
                        *e = (*e).max(vs[s.0 as usize].1.saturating_add(*n as i64));
                    }
                    let ds = sl(*d);
                    if ds != NONE {
                        writes[ds as usize] += 1;
                        let ss = sl(*s);
                        let off = vs[s.0 as usize].1;
                        if vs[d.0 as usize].1 == 0 && *n <= f.slots[ds as usize].size && ss != NONE && ss != ds
                            && off >= 0 && off <= i64::from(f.slots[ss as usize].size) - i64::from(*n) {
                            whole[ds as usize] = Some((bi, ii, ss));
                        }
                    }
                }
                // Vector promotion materializes the cells before entering a
                // terminal block; calls there may observe or retain the address.
                any_call!() if terminal_calls && matches!(b.term, Term::Unreachable) => {}
                any_call!() => {
                    let CallRef { callee: c, args, .. } = f.ops.as_call(i).unwrap();
                    let mut recorded = false;
                    for (k, arg) in args.iter().enumerate() {
                        let s = sl(*arg);
                        if s != NONE {
                            if FULL && !recorded {
                                accesses.push((bi as u32, ii as u32));
                                recorded = true;
                            }
                            if matches!(c, Callee::Fn(_) | Callee::Host(_)) {
                                call_args[s as usize].push((bi, ii, k as u32));
                            } else {
                                // SROA examines last-use escapes at indirect calls too.
                                sroa_compatible = false;
                                esc[s as usize] = true;
                            }
                            if !FULL { continue; }
                            let call = &mut ret_call[s as usize];
                            *call = Some(match *call {
                                None => (bi, ii),
                                Some(at) if at == (bi, ii) => at,
                                _ => BAD_CALL,
                            });
                        }
                    }
                    if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                        leak(sl(v), &mut esc, &mut ret_call);
                    }
                }
                // Every source of a derivation had a nonempty child list.
                // Mark definitions as we pass them to detect backward references.
                Inst::SlotAddr(d, _) => first[d.0 as usize] = NONE,
                Inst::Mov(d, s) | Inst::IBinI(IOp::Add, _, d, s, _) => {
                    let source = sl(*s);
                    if source == NONE { continue; }
                    if sl(*d) != source {
                        leak(source, &mut esc, &mut ret_call);
                        continue;
                    }
                    sroa_compatible &= first[s.0 as usize] == NONE && match i {
                        Inst::Mov(..) => f.cls(*d) == Cls::I,
                        Inst::IBinI(_, it, ..) => it.bits == 64,
                        _ => unreachable!(),
                    };
                    first[d.0 as usize] = NONE;
                }
                Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::VConst(..) => {}
                _ => {
                    if let Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) = i {
                        if FULL && sl(*base) != NONE { accesses.push((bi as u32, ii as u32)); }
                    }
                    if let Inst::IBin(IOp::Add, IntTy { bits: 64, .. }, d, x, y) = *i {
                        dynamic |= ndef[d.0 as usize] == 1 && (sl(x) != NONE) != (sl(y) != NONE);
                    }
                    for_uses(&f.ops, i, |v| leak(sl(v), &mut esc, &mut ret_call));
                }
            }
        }
        b.term.for_uses(&f.ops, |v| leak(sl(v), &mut esc, &mut ret_call));
    }
    for (s, call) in ret_call.iter_mut().enumerate() {
        if !f.slots[s].ret() || *call == Some(BAD_CALL) {
            *call = None;
        }
    }
    if !FULL {
        return SlotScan { vs, esc: Vec::new(), writes, reads, rd_end, whole, copies, accesses, dynamic: false, sroa_compatible: false, ret_call, call_args, esc_other: esc };
    }
    let esc_other = esc.clone();
    for (s, c) in call_args.iter().enumerate() {
        if !c.is_empty() {
            esc[s] = true;
        }
    }
    SlotScan { vs, esc, writes, reads, rd_end, whole, copies, accesses, dynamic, sroa_compatible, ret_call, call_args, esc_other }
}
/// Installs (Some) or removes (None) sroa's no-capture oracle for this thread.
pub fn set_sroa_nocapture(q: Option<Box<dyn Fn(Callee, usize) -> bool>>) {
    // (try_with: the JIT compiles on threads whose thread-locals are being destroyed)
    let _ = SROA_NOCAP.try_with(|c| *c.borrow_mut() = q);
}

/// A branch on `x & y` or `x | y` of two compares of its block, each read only there, becomes a
/// branch on `x` and, in a new block, a branch on `y` (LLVM CodeGenPrepare splitBranchCondition):
/// two compare-and-branch pairs instead of materialising both flags and combining them
/// (`setbe; movzx; setbe; movzx; and; test; je`, `cset; cset; and; cbz`). The compares have no
/// effects, so evaluating `y` only when `x` does not decide is the same branch. Version guards
/// (`lo <= hi & hi <= len`) and selects folded into `&` of conditions take this shape.
/// One of the two may be a flag computed elsewhere (a compare's result, defined once: a signed
/// division's `b == -1`, hoisted out of a loop, `&` the `a == MIN` of its block): the branch
/// tests the flag first and the block's compare moves to the new block, which runs only when
/// the flag does not decide (`test; jne` instead of `cmp; sete; movzx; and; test; jne`).
/// RELAX_OPT=-splitbr off. Returns whether anything changed.
pub fn split_branch_conditions(options: &relax_session::Options, f: &mut Func) -> bool {
    if crate::stats::opt_off(options, "-splitbr") || !f.blocks.iter().any(|b| {
        matches!(b.term, Term::Branch(c, t, e) if t != e && b.insts.iter().any(|i|
            matches!(i, Inst::IBin(IOp::And | IOp::Or, _, d, ..) if *d == c)))
    }) {
        return false;
    }
    let nv = f.vregs.len();
    let (mut nuse, mut ndef) = (vec![0u32; nv], vec![0u32; nv]);
    let mut tu: Vec<VReg> = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
        tu.clear();
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let once = |v: VReg| nuse[v.0 as usize] == 1 && ndef[v.0 as usize] == 1;
    let is_cmp = |i: &Inst, v: VReg| matches!(*i, Inst::ICmp(_, _, d, _, _) | Inst::ICmpI(_, _, d, _, _) | Inst::FCmp(_, _, d, _, _) if d == v);
    // a flag: the result of a compare, its only definition (0 or 1 wherever it is read)
    let mut flag = vec![false; nv];
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::ICmp(_, _, d, _, _) | Inst::ICmpI(_, _, d, _, _) | Inst::FCmp(_, _, d, _, _) = *i {
                flag[d.0 as usize] = ndef[d.0 as usize] == 1;
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let Term::Branch(c, t, e) = f.blocks[bi].term else { continue };
        if t == e || !once(c) {
            continue;
        }
        let b = f.blocks.at(bi);
        let Some(k) = b.insts.iter().rposition(|i| { let mut d = false; for_defs(&f.ops, i, |x| d |= x == c); d }) else { continue };
        let (or, x, y) = match b.insts[k] {
            Inst::IBin(IOp::And, _, _, x, y) => (false, x, y),
            Inst::IBin(IOp::Or, _, _, x, y) => (true, x, y),
            _ => continue,
        };
        if x == y {
            continue;
        }
        let (px, py) = (b.insts[..k].iter().position(|i| is_cmp(i, x)), b.insts[..k].iter().position(|i| is_cmp(i, y)));
        // one compare of this block read only here, the other operand a flag from elsewhere (or
        // read elsewhere too): the flag is tested as it is, the compare moves to the new block
        let lone = match (px.filter(|_| once(x)), py.filter(|_| once(y))) {
            (Some(_), Some(_)) => None,
            (None, Some(q)) if flag[x.0 as usize] => Some((x, y, q)),
            (Some(q), None) if flag[y.0 as usize] => Some((y, x, q)),
            _ => continue,
        };
        if let Some((fl, y, py)) = lone {
            let mut ops: Vec<VReg> = Vec::new();
            for_uses(&f.ops, &b.insts[py], |u| ops.push(u));
            if b.insts[py + 1..].iter().any(|i| { let mut w = false; for_defs(&f.ops, i, |d| w |= ops.contains(&d)); w }) {
                continue;
            }
            let ycmp = b.insts[py].clone();
            let ypos = b.pos().at(py);
            let (term_pos, count) = (b.term_pos(), b.count());
            let nb = f.blocks.len() as u32;
            let mut b = f.blocks.at_mut(bi);
            b.remove(k);
            b.remove(py);
            // `fl & y`: fl false decides (e); `fl | y`: fl true decides (t)
            b.term = if or { Term::Branch(fl, t, nb) } else { Term::Branch(fl, nb, e) };
            f.blocks.push(BlockBuf { insts: vec![ycmp], pos: vec![ypos], term: Term::Branch(y, t, e), term_pos, count });
            changed = true;
            continue;
        }
        let (Some(px), Some(py)) = (px, py) else { continue };
        // y's compare moves to the new block: its operands must keep their values from py to
        // the end of the block (and x's compare must not read y)
        let mut ops: Vec<VReg> = Vec::new();
        for_uses(&f.ops, &b.insts[py], |u| ops.push(u));
        let clobbered = b.insts[py + 1..].iter().any(|i| { let mut w = false; for_defs(&f.ops, i, |d| w |= ops.contains(&d)); w });
        if clobbered || px == py {
            continue;
        }
        // the new block is the branch's false target (relayout lays it out next): for `&`, x's
        // compare is negated (`!x -> e`); of float compares only `==` / `!=` negate each other
        // (`!=` is true for NaN), so `&` of an ordered float x is left alone
        let neg = |c: Cond| match c {
            Cond::Eq => Cond::Ne,
            Cond::Ne => Cond::Eq,
            Cond::Lt => Cond::Ge,
            Cond::Ge => Cond::Lt,
            Cond::Le => Cond::Gt,
            Cond::Gt => Cond::Le,
        };
        let xneg = match b.insts[px] {
            Inst::ICmp(cc, sg, d, a1, a2) => Inst::ICmp(neg(cc), sg, d, a1, a2),
            Inst::ICmpI(cc, sg, d, a1, k1) => Inst::ICmpI(neg(cc), sg, d, a1, k1),
            Inst::FCmp(cc @ (Cond::Eq | Cond::Ne), w, d, a1, a2) => Inst::FCmp(neg(cc), w, d, a1, a2),
            _ if !or => continue,
            _ => b.insts[px].clone(),
        };
        let ycmp = b.insts[py].clone();
        let ypos = b.pos().at(py);
        let (term_pos, count) = (b.term_pos(), b.count());
        let nb = f.blocks.len() as u32;
        let mut b = f.blocks.at_mut(bi);
        if !or {
            b.set(px, xneg);
        }
        // remove the `&`/`|` (k > py) first, then y's compare
        b.remove(k);
        b.remove(py);
        b.term = if or { Term::Branch(x, t, nb) } else { Term::Branch(x, e, nb) };
        f.blocks.push(BlockBuf { insts: vec![ycmp], pos: vec![ypos], term: Term::Branch(y, t, e), term_pos, count });
        changed = true;
    }
    if changed {
        relayout(f);
    }
    changed
}

#[cfg(test)]
#[path = "../tests/wasm_rt/mod.rs"]
mod wasm_rt;

#[cfg(test)]
mod tests {
    use super::*;

    /// A body of few vregs and one long block grows the lists of instructions and accesses far past
    /// what its vregs and blocks tell: the thread keeps none of that.
    #[test]
    fn a_giant_block_leaves_no_large_scratch() {
        let run = |n: usize| {
            let mut f = Func::new("giant".into(), 0);
            let x = f.vreg(Cls::I);
            f.set_params([x]);
            let s = f.slot(16, 8);
            let [a, r] = [(); 2].map(|_| f.vreg(Cls::I));
            let b = f.block() as usize;
            let mut insts = vec![Inst::SlotAddr(a, s)];
            for k in 0..n {
                insts.push(Inst::Store(Mem::Int(8, false), a, 8 * (k as i32 % 2), x));
            }
            insts.push(Inst::Load(Mem::Int(8, false), r, a, 8));
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = Term::Ret1(r);
            f.push_ret(Cls::I);
            f.verify().unwrap();
            assert!(sroa(&mut f));
            dce(&mut f);
            assert!(!f.blocks.insts(b).iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        };
        fn kept<T: Default + ScratchBuffers>(slot: relax_session::memo_local::MemoLocal<ScratchSlot<T>>) -> (usize, usize) {
            slot.with(|s| {
                let v = s.take().expect("the thread keeps its buffers");
                let at = (v.as_ref() as *const T as usize, v.bytes());
                s.set(Some(v));
                at
            })
        }
        run(100);
        let small = (kept(SLOT_SCRATCH), kept(DCE_SCRATCH));
        assert!(small.0.1 > 0 && small.1.1 > 0);
        run(100);
        assert_eq!((kept(SLOT_SCRATCH), kept(DCE_SCRATCH)), small, "small bodies reuse the same buffers");
        run(100_000);
        let big = (kept(SLOT_SCRATCH), kept(DCE_SCRATCH));
        assert!(big.0.1 <= SCRATCH_KEEP_BYTES && big.1.1 <= SCRATCH_KEEP_BYTES, "{big:?}");
        assert_eq!((big.0.0, big.1.0), (small.0.0, small.1.0), "the scratch itself stays");
        // each buffer is freed for its own size, those nested in another struct too
        let mut s = SlotScratch::default();
        s.sroa.insts.reserve_exact(1 << 20);
        s.sroa.depth.reserve_exact(16);
        s.trim();
        assert_eq!((s.sroa.insts.capacity(), s.sroa.depth.capacity()), (0, 16));
        let mut d = DceScratch::default();
        d.ndef.reserve_exact(1 << 20);
        d.sink.cand.reserve_exact(1 << 20);
        d.trim();
        assert_eq!(d.bytes(), 0);
    }

    /// A pass in a program domain's run phase leaves none of that heap's buffers with the thread,
    /// those nested in another struct too, and keeps the ones of the kept heap; also when the phase
    /// ends before the pass hands its scratch back.
    #[test]
    fn a_domain_keeps_its_scratch() {
        use relax_base::zone_alloc::{compiler_arena_enabled, domain_owns};
        if !compiler_arena_enabled() { return; }
        for run_ends_first in [false, true] { crate::regalloc::in_a_domain(|| {
            let mut guard = Scratch::take(SLOT_SCRATCH, true);
            scratch_ready(&mut guard.get(1).ndef, 100);
            let kept = guard.get(1).ndef.as_ptr();
            drop(guard);
            {
                let run = relax_session::phase::run();
                let mut guard = Scratch::take(SLOT_SCRATCH, true);
                let s = guard.get(1);
                s.addrs.reserve_exact(16);
                s.sroa.insts.reserve_exact(16);
                assert!(s.ndef.as_ptr() == kept && !domain_owns(kept.cast()));
                assert!(domain_owns(s.addrs.as_ptr().cast()) && domain_owns(s.sroa.insts.as_ptr().cast()));
                if run_ends_first {
                    drop(run);
                    assert!(!relax_session::phase::in_run());
                    drop(guard);
                }
            }
            let s = SLOT_SCRATCH.with(|s| s.take()).unwrap();
            assert_eq!((s.addrs.capacity(), s.sroa.insts.capacity()), (0, 0));
            assert!(s.ndef.as_ptr() == kept && s.ndef.capacity() >= 100);
        }) }
    }

    /// Bodies with other kinds of facts about the same vregs, one after the other on one kept scratch,
    /// come out as they do on a fresh one; and once each was seen the scratch grows no more.
    #[test]
    fn simplify_facts_end_with_their_body() {
        let body = |insts: &dyn Fn(&mut Func, [VReg; 10]) -> Vec<Inst>| {
            let mut f = Func::new("facts".into(), 0);
            let r: [VReg; 10] = std::array::from_fn(|k| f.vreg(if k < 8 { Cls::I } else { Cls::F64 }));
            f.set_params([r[0], r[1], r[8], r[9]]);
            f.set_rets([Cls::I]);
            let b = f.block();
            let insts = insts(&mut f, r);
            fill(&mut f, b, insts, Term::Ret1(r[7]));
            f.verify().unwrap();
            f
        };
        let word = Mem::Int(8, false);
        let bodies = [
            // an Ordering's select tree, compared: its outcomes are added as an edit
            body(&|_, [x, y, lt, ne, less, s, one, d, ..]| vec![
                Inst::ICmp(Cond::Lt, true, lt, x, y), Inst::ICmp(Cond::Ne, true, ne, x, y), Inst::Iconst(less, -1),
                Inst::Sel(s, lt, less, ne), Inst::Iconst(one, 1), Inst::ICmp(Cond::Eq, true, d, s, one),
            ]),
            // a negated float compare
            body(&|_, [_, _, eq, .., d, a, b]| vec![Inst::FCmp(Cond::Eq, true, eq, a, b), Inst::ICmpI(Cond::Eq, false, d, eq, 0)]),
            // the same registers tested with nothing known of them
            body(&|_, [x, y, a, b, c, e, _, d, ..]| vec![
                Inst::Load(word, a, x, 0), Inst::Load(word, b, y, 0), Inst::IBinI(IOp::Xor, U64, c, a, 1), Inst::IBinI(IOp::And, U64, e, b, 1),
                Inst::ICmpI(Cond::Eq, false, d, c, 0), Inst::Store(word, x, 8, e),
            ]),
            // no compare at all
            body(&|_, [x, y, a, b, _, _, _, d, ..]| vec![Inst::IBinI(IOp::Add, U64, a, x, 8), Inst::Load(word, b, a, 0), Inst::IBin(IOp::Or, U64, d, b, y)]),
            // a known callee, then the same register loaded
            body(&|f, [x, _, g, .., d, _, _]| vec![Inst::FnAddr(g, 77), f.ops.call(Callee::Indirect(g), [x], [d])]),
            body(&|f, [x, _, g, .., d, _, _]| vec![Inst::Load(word, g, x, 0), f.ops.call(Callee::Indirect(g), [x], [d])]),
            // constants on several definitions: agreeing, not agreeing, and one that is no constant
            body(&|f, [x, _, k, m, n, .., d, _, _]| {
                let call = f.ops.call(Callee::Fn(7), [k, m, n], [d]);
                vec![Inst::Iconst(k, 3), Inst::Iconst(k, 3), Inst::Iconst(m, 3), Inst::Iconst(m, 4), Inst::Iconst(m, 3),
                    Inst::Iconst(n, 3), Inst::Load(word, n, x, 0), Inst::Iconst(n, 3), call]
            }),
        ];
        let run = |f: &Func, o: &relax_session::Options| {
            let mut f = f.clone();
            simplify_core(o, &mut f, None, true, true, 2);
            f.verify().unwrap();
            f.dump()
        };
        let (kept, fresh) = (opts(&[]), opts(&["-simplifyscratch"]));
        let want: Vec<String> = bodies.iter().map(|f| run(f, &fresh)).collect();
        let calls = |k: usize| {
            let mut f = bodies[k].clone();
            simplify_core(&fresh, &mut f, None, true, true, 2);
            f.blocks.insts(0).iter().find_map(|i| f.ops.as_call(i)).unwrap().callee
        };
        assert!(matches!((calls(4), calls(5)), (Callee::Fn(77), Callee::Indirect(VReg(2)))));
        for (a, b) in (0..bodies.len()).flat_map(|a| (0..bodies.len()).map(move |b| (a, b))) {
            assert_eq!((run(&bodies[a], &kept), run(&bodies[b], &kept)), (want[a].clone(), want[b].clone()), "{a} then {b}");
        }
        let buffers = || SIMPLIFY_SCRATCH.with(|s| {
            let v = s.take().expect("the thread keeps its buffers");
            let at = (v.bytes(), v.ndef.as_ptr() as usize, v.kn.as_ptr() as usize, v.fact_sites.as_ptr() as usize,
                v.edits.edits.as_ptr() as usize, v.edits.insts.as_ptr() as usize, v.tree.as_ptr() as usize);
            assert!(v.edits.insts.capacity() > 0 && v.tree.capacity() >= OTREE_NODES, "a body made edits from a tree");
            s.set(Some(v));
            at
        });
        let warm = buffers();
        for (f, want) in bodies.iter().zip(&want) {
            assert_eq!(run(f, &kept), *want);
            assert_eq!(buffers(), warm);
        }
    }

    /// Equal parts of an outcome tree share a node, collapse a select of them, and are computed at
    /// each place that reads them.
    #[test]
    fn outcome_trees_share_nodes() {
        let [root, l, r, c0, c1, k0, v] = std::array::from_fn(|k| VReg(k as u32));
        let leaf = |x: VReg| if x == k0 { Some(Ok(0)) } else if x == v { Some(Err((v, true))) } else { None };
        let (mut sel_def, mut tree) = (DefTab::default(), Vec::new());
        let mut f = Func::new("tree".into(), 0);
        for _ in 0..7 { f.vreg(Cls::I); }
        sel_def.reset(7);
        sel_def.set(l, (c1, k0, v));
        sel_def.set(r, (c1, k0, v));
        sel_def.set(root, (c0, l, r));
        // both arms equal: the select goes
        let t = otree(root, 4, &sel_def, &[1; 7], &leaf, &mut tree).unwrap();
        assert!(tree.len() == 3 && tree[t as usize] == OTree::N(c1, 0, 1));
        sel_def.set(root, (c0, l, k0));
        tree.clear();
        let t = otree(root, 4, &sel_def, &[1; 7], &leaf, &mut tree).unwrap();
        assert_eq!(tree.len(), 4);
        let mut insts = Vec::new();
        assert_eq!(emit_otree(&mut f, &mut insts, &tree, t), VReg(7));
        let [top, arm, a, b, other] = std::array::from_fn(|k| VReg(7 + k as u32));
        assert_eq!(insts, [Inst::Iconst(a, 0), Inst::IBinI(IOp::Xor, U64, b, v, 1), Inst::Sel(arm, c1, a, b), Inst::Iconst(other, 0), Inst::Sel(top, c0, arm, other)]);
        tree.clear();
        assert!(otree(root, 1, &sel_def, &[1; 7], &leaf, &mut tree).is_none(), "deeper than asked");
    }

    /// Few vregs with very many definitions: the sites count towards what a thread may keep, and go.
    #[test]
    fn many_definitions_of_few_vregs_leave_no_large_scratch() {
        let sites: Vec<_> = (0..100_000).map(|k| (VReg(k % 3), k / 7, k % 7)).collect();
        let mut s = SimplifyScratch::default();
        s.phi_defs.fill(4, &sites);
        for v in 0..5 {
            let want: Vec<_> = sites.iter().filter(|x| x.0 == VReg(v)).map(|x| (x.1 as usize, x.2 as usize)).collect();
            assert_eq!(s.phi_defs.of(VReg(v)), want, "{v}");
        }
        assert!(s.bytes() >= sites.len() * std::mem::size_of::<(usize, usize)>());
        s.trim();
        assert!(s.bytes() <= SCRATCH_KEEP_LARGE, "{}", s.bytes());
        // a small body's sites stay
        s.phi_defs.fill(4, &sites[..100]);
        let kept = s.bytes();
        s.trim();
        assert_eq!(s.bytes(), kept);
    }

    #[test]
    fn promoted_cell_ranges_cover_only_whole_cells() {
        let cells = [(-8, 4), (0, 8), (8, 2), (16, 16)].map(|(off, n)| SroaCell {
            off, mem: Mem::Int(n, false), widened: false, lanes: false, sub: false,
        });
        for lo in -10..=34 {
            for hi in lo..=34 {
                let (range, cut) = sroa_cell_range(&cells, lo, hi);
                let mut straddles = false;
                for (j, c) in cells.iter().enumerate() {
                    let end = c.off + mem_size(c.mem) as i64;
                    assert_eq!(range.contains(&j), c.off >= lo && end <= hi);
                    straddles |= c.off < lo && end > lo || c.off < hi && end > hi;
                }
                assert_eq!(cut, straddles, "{lo}..{hi}");
            }
        }
    }

    #[test]
    fn late_zeros_keep_cell_classes_on_new_edges() {
        for cls in [Cls::F32, Cls::F64, Cls::V128] {
            let mut f = Func::new("zero_classes".into(), 0);
            let [entry, reload] = std::array::from_fn(|_| f.block());
            for _ in 0..64 { f.vreg(Cls::I); }
            let cell = f.vreg(cls);
            let out = f.vreg(cls);
            f.push_ret(cls);
            fill(&mut f, entry, vec![], Term::Jump(reload));
            fill(&mut f, reload, vec![Inst::Mov(out, cell)], Term::Ret1(out));
            sroa_late_zeros(&mut f, 0, 65, &[false]);
            f.verify().unwrap();
            let z = VReg(out.0 + 1);
            let zero = if cls == Cls::V128 { Inst::VConst(z, 0) } else { Inst::Fconst(z, 0, cls == Cls::F64) };
            assert_eq!(f.blocks.insts(1), [zero, Inst::Mov(out, z)]);
            assert_eq!(f.cls(z), cls);
        }
    }

    #[test]
    fn late_zeros_separate_unwritten_reads_from_partial_writes() {
        let mut f = Func::new("zero_join".into(), 0);
        let [cond, cell, first] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(cond.into());
        f.set_rets([Cls::I, Cls::I]);
        for _ in 0..4 { f.block(); }
        f.blocks.at_mut(0).push(Inst::Mov(first, cell), 7);
        f.blocks[0].term = Term::Branch(cond, 1, 2);
        f.blocks.at_mut(1).push(Inst::Iconst(cell, 42), 8);
        f.blocks[1].term = Term::Jump(3);
        f.blocks[2].term = Term::Jump(3);
        f.blocks.set_term_pos(2, 9);
        f.blocks[3].term = Term::Ret2([first, cell]);
        sroa_late_zeros(&mut f, cell.0, 1, &[true, true, false, true]);
        f.verify().unwrap();
        assert!(matches!(&f.blocks.insts(0)[..], [Inst::Iconst(z, 0), Inst::Mov(d, v)] if *d == first && z == v && *z != cell));
        assert_eq!(f.blocks.pos(0), [7, 7]);
        assert!(matches!(&f.blocks.insts(1)[..], [Inst::Iconst(d, 42)] if *d == cell));
        assert!(matches!(&f.blocks.insts(2)[..], [Inst::Iconst(d, 0)] if *d == cell));
        assert_eq!(f.blocks.pos(2), [9]);
        assert!(f.blocks.insts(3).is_empty());
    }

    #[test]
    fn late_zeros_follow_only_the_cells_read_before_a_write() {
        // 130 cells, all but two written in front of their reads
        let mut f = Func::new("zero_many".into(), 0);
        let cond = f.vreg(Cls::I);
        f.params.push(cond.into());
        f.set_rets([Cls::I, Cls::I]);
        let cells: Vec<VReg> = (0..130).map(|_| f.vreg(Cls::I)).collect();
        let (unwritten, partial) = (cells[100], cells[129]);
        let [out, copy] = std::array::from_fn(|_| f.vreg(Cls::I));
        for _ in 0..4 { f.block(); }
        let local: Vec<Inst> = cells.iter().filter(|&&c| c != unwritten && c != partial)
            .flat_map(|&c| [Inst::Iconst(c, 5), Inst::Mov(copy, c), Inst::IBinI(IOp::Add, U64, c, c, 1)]).collect();
        fill(&mut f, 0, local.clone(), Term::Branch(cond, 1, 2));
        fill(&mut f, 1, vec![Inst::Iconst(partial, 42)], Term::Jump(3));
        fill(&mut f, 2, vec![], Term::Jump(3));
        fill(&mut f, 3, vec![Inst::Mov(out, unwritten)], Term::Ret2([out, partial]));
        let mut settled = f.clone();
        sroa_late_zeros(&mut f, cells[0].0, cells.len(), &[]);
        f.verify().unwrap();
        assert_eq!(f.blocks.insts(0), local);
        assert_eq!(f.blocks.insts(1), [Inst::Iconst(partial, 42)]);
        assert_eq!(f.blocks.insts(2), [Inst::Iconst(partial, 0)]);
        let z = VReg(copy.0 + 1);
        assert_eq!(f.blocks.insts(3), [Inst::Iconst(z, 0), Inst::Mov(out, z)]);

        // with both written up front nothing is followed
        settled.blocks.at_mut(0).splice(0..0, [Inst::Iconst(unwritten, 1)], 0);
        fill(&mut settled, 3, vec![Inst::Iconst(partial, 2), Inst::Iconst(unwritten, 3), Inst::Mov(out, unwritten)], Term::Ret2([out, partial]));
        let before = settled.dump();
        sroa_late_zeros(&mut settled, cells[0].0, cells.len(), &[]);
        assert_eq!(settled.dump(), before);
    }

    #[test]
    fn late_zeros_enter_a_loop_that_reads_before_it_writes() {
        // b0 -> b3 -> b1 -> b2 -> b3, out of block order: the read in b1 is live through b3
        let mut f = Func::new("zero_loop".into(), 0);
        let [cond, cell, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(cond.into());
        f.set_rets([Cls::I]);
        for _ in 0..5 { f.block(); }
        fill(&mut f, 0, vec![], Term::Jump(3));
        fill(&mut f, 1, vec![Inst::Mov(out, cell)], Term::Branch(cond, 2, 4));
        fill(&mut f, 2, vec![Inst::Iconst(cell, 7)], Term::Jump(3));
        fill(&mut f, 3, vec![], Term::Jump(1));
        fill(&mut f, 4, vec![], Term::Ret1(out));
        sroa_late_zeros(&mut f, cell.0, 1, &[]);
        f.verify().unwrap();
        assert_eq!(f.blocks.insts(0), [Inst::Iconst(cell, 0)]);
        assert_eq!(f.blocks.insts(1), [Inst::Mov(out, cell)]);
        assert_eq!(f.blocks.insts(2), [Inst::Iconst(cell, 7)]);
        assert!(f.blocks.insts(3).is_empty() && f.blocks.insts(4).is_empty());
    }

    #[test]
    fn nonnull_tests_past_a_decided_one_still_fold() {
        for (copied, gap) in [(false, 0), (true, 0), (true, 40)] {
            let mut f = Func::new("nonnull_open".into(), 0);
            let [p, x, y, a, first, second] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p]);
            f.set_rets([Cls::I, Cls::I]);
            let slot = f.slot(8, 8);
            f.block();
            let tested = if copied { y } else { x };
            let mut insts = vec![Inst::Load(Mem::Int(8, false), x, p, 0), Inst::Mov(y, x), Inst::ICmpI(Cond::Eq, false, first, tested, 0)];
            fill(&mut f, 0, insts.clone(), Term::Ret2([first, first]));
            assert!(!fold_nonnull(&mut f));
            assert_eq!(f.blocks.insts(0), insts);
            // an address, the test of it further away than the look back
            insts.push(Inst::SlotAddr(a, slot));
            insts.extend((0..gap).map(|k| Inst::Iconst(f.vreg(Cls::I), k)));
            insts.push(Inst::ICmpI(Cond::Ne, false, second, a, 0));
            fill(&mut f, 0, insts.clone(), Term::Ret2([first, second]));
            assert!(fold_nonnull(&mut f));
            *insts.last_mut().unwrap() = Inst::Iconst(second, 1);
            assert_eq!(f.blocks.insts(0), insts);
            f.verify().unwrap();
        }
    }

    #[test]
    fn null_test_of_a_select_reads_its_condition() {
        let build = |swap: bool, cond: Cond, nonnull: bool, later: bool| {
            let mut f = Func::new("nonnull_select".into(), 0);
            let [i, p, c, zero, x, t] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([i, p]);
            f.set_rets([Cls::I]);
            if nonnull { f.mark(p, NONNULL); }
            f.block();
            f.block();
            let sel = if swap { Inst::Sel(x, c, zero, p) } else { Inst::Sel(x, c, p, zero) };
            let mut insts = vec![Inst::ICmpI(Cond::Lt, false, c, i, 9), Inst::Iconst(zero, 0), sel];
            let test = Inst::ICmpI(cond, false, t, x, 0);
            if !later { insts.push(test); }
            fill(&mut f, 0, insts, Term::Jump(1));
            fill(&mut f, 1, if later { vec![test] } else { vec![] }, Term::Ret1(t));
            f.verify().unwrap();
            (f, c, t)
        };
        for swap in [false, true] {
            for cond in [Cond::Eq, Cond::Ne] {
                for later in [false, true] {
                    let (mut f, c, t) = build(swap, cond, true, later);
                    assert!(fold_nonnull(&mut f));
                    let want = if (cond == Cond::Ne) != swap { Cond::Ne } else { Cond::Eq };
                    assert_eq!(*f.blocks.insts(later as usize).last().unwrap(), Inst::ICmpI(want, false, t, c, 0));
                    f.verify().unwrap();
                    assert!(!fold_nonnull(&mut build(swap, cond, false, later).0), "p may be null");
                }
            }
        }
    }

    #[test]
    fn null_test_of_a_select_trusts_a_tested_page() {
        // page = load; if page != 0 { x = i < 9 ? page + i : 0; x == 0 }: with the wrong edge, without
        // the offset's mark, past a join with the untested path, or with a page loaded again, it stays
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case { Ne, Eq, Direct, WrongEdge, Unmarked, Joined, Reloaded }
        use Case::*;
        for case in [Ne, Eq, Direct, WrongEdge, Unmarked, Joined, Reloaded] {
            let mut f = Func::new("tested_page".into(), 0);
            let [i, q, page, some, p, c, zero, x, t] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([i, q]);
            f.set_rets([Cls::I]);
            for _ in 0..4 { f.block(); }
            if case != Unmarked { f.mark(p, NONNULL); }
            let load = Inst::Load(Mem::Int(8, false), page, q, 0);
            let cond = if case == Eq { Cond::Eq } else { Cond::Ne };
            let (yes, no) = if matches!(case, Eq | WrongEdge) { (2, 1) } else { (1, 2) };
            fill(&mut f, 0, vec![load, Inst::Iconst(zero, 0), Inst::ICmpI(cond, false, some, page, 0)], Term::Branch(if case == Direct { page } else { some }, yes, no));
            fill(&mut f, 1, if case == Reloaded { vec![load] } else { vec![] }, Term::Jump(3));
            fill(&mut f, 2, vec![], if case == Joined { Term::Jump(3) } else { Term::Ret1(zero) });
            let test = Inst::ICmpI(Cond::Eq, false, t, x, 0);
            fill(&mut f, 3, vec![Inst::IBin(IOp::Add, U64, p, page, i), Inst::ICmpI(Cond::Lt, false, c, i, 9), Inst::Sel(x, c, p, zero), test], Term::Ret1(t));
            f.verify().unwrap();
            let folds = matches!(case, Ne | Eq | Direct);
            assert_eq!(fold_nonnull(&mut f), folds, "{case:?}");
            assert_eq!(f.blocks.insts(3)[3], if folds { Inst::ICmpI(Cond::Eq, false, t, c, 0) } else { test }, "{case:?}");
            f.verify().unwrap();
        }
    }

    #[test]
    fn a_tested_select_read_only_past_its_test_is_a_copy() {
        // x = i < 9 ? p : 0; if x == 0 / x != 0 { return x's field } else { return 1, or x }
        for cond in [Cond::Eq, Cond::Ne] {
            for elsewhere in [false, true] {
                let mut f = Func::new("read_past_test".into(), 0);
                let [i, p, c, zero, x, t, d, one] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([i, p]);
                f.set_rets([Cls::I]);
                f.mark(p, NONNULL);
                for _ in 0..3 { f.block(); }
                let (yes, no) = if cond == Cond::Ne { (1, 2) } else { (2, 1) };
                fill(&mut f, 0, vec![Inst::ICmpI(Cond::Lt, false, c, i, 9), Inst::Iconst(zero, 0), Inst::Sel(x, c, p, zero), Inst::ICmpI(cond, false, t, x, 0)], Term::Branch(t, yes, no));
                fill(&mut f, 1, vec![Inst::Load(Mem::Int(4, false), d, x, 4)], Term::Ret1(d));
                fill(&mut f, 2, vec![Inst::Iconst(one, 1)], Term::Ret1(if elsewhere { x } else { one }));
                f.verify().unwrap();
                assert!(fold_nonnull(&mut f));
                assert_eq!(f.blocks.insts(0)[2], if elsewhere { Inst::Sel(x, c, p, zero) } else { Inst::Mov(x, p) });
                assert_eq!(f.blocks.insts(0)[3], Inst::ICmpI(cond, false, t, c, 0));
                f.verify().unwrap();
            }
        }
    }

    #[test]
    fn a_tested_select_read_in_the_entry_block_stays() {
        // b0: x = c ? p : 0; *out = x; if x != 0 { goto b0 }: the found path leads to b0, which is
        // also entered from outside
        let mut f = Func::new("read_in_entry".into(), 0);
        let [c, p, out, zero, x, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([c, p, out]);
        f.mark(p, NONNULL);
        for _ in 0..2 { f.block(); }
        let sel = Inst::Sel(x, c, p, zero);
        fill(&mut f, 0, vec![Inst::Iconst(zero, 0), sel, Inst::ICmpI(Cond::Ne, false, d, x, 0), Inst::Store(Mem::Int(8, false), out, 0, x)], Term::Branch(d, 0, 1));
        fill(&mut f, 1, vec![], Term::Ret0);
        f.verify().unwrap();
        assert!(fold_nonnull(&mut f));
        assert_eq!(f.blocks.insts(0)[1], sel);
        assert_eq!(f.blocks.insts(0)[2], Inst::ICmpI(Cond::Ne, false, d, c, 0));
        f.verify().unwrap();
    }

    #[test]
    fn null_test_keeps_reading_a_select_of_an_earlier_condition() {
        // b1 tests the pass before's x: its condition c is made anew in front of the test, or the
        // test comes in front of both
        for made_first in [false, true] {
            let mut f = Func::new("select_loop".into(), 0);
            let [i, p, c, zero, x, t] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([i, p]);
            f.set_rets([Cls::I]);
            f.mark(p, NONNULL);
            for _ in 0..3 { f.block(); }
            let make = Inst::ICmpI(Cond::Lt, false, c, i, 9);
            let test = Inst::ICmpI(Cond::Eq, false, t, x, 0);
            fill(&mut f, 0, vec![Inst::Iconst(zero, 0)], Term::Jump(1));
            let head = if made_first { vec![make, test] } else { vec![test, make] };
            fill(&mut f, 1, [head, vec![Inst::Sel(x, c, p, zero)]].concat(), Term::Branch(t, 1, 2));
            fill(&mut f, 2, vec![], Term::Ret1(t));
            let before = f.dump();
            assert!(!fold_nonnull(&mut f));
            assert_eq!(f.dump(), before);
        }
    }

    #[test]
    fn sink_consts_keeps_source_reads_and_positions_in_order() {
        let mut f = Func::new("sink_positions".into(), 0);
        let [x, a, b, neg, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        f.set_rets([Cls::I, Cls::I, Cls::I]);
        f.block();
        let insts = [
            Inst::Iconst(a, 2), Inst::Iconst(b, 3), Inst::INot(U64, neg, x),
            Inst::Iconst(x, 4), Inst::IBin(IOp::Add, U64, sum, b, a),
        ];
        for (k, &i) in insts.iter().enumerate() { f.blocks.at_mut(0).push(i, k as u64 + 1); }
        f.blocks[0].term = Term::Ret3([neg, sum, x]);
        f.verify().unwrap();
        sink_consts(&mut f);
        for (k, j) in [2, 3, 1, 0, 4].into_iter().enumerate() {
            assert_eq!(f.blocks.insts(0)[k], insts[j]);
            assert_eq!(f.blocks.pos(0).at(k), j as u64 + 1);
        }
        f.verify().unwrap();
    }

    #[test]
    fn forward_loads_keeps_disjoint_cells_across_words() {
        let mut f = Func::new("load_words".into(), 0);
        let [base, value] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([base, value]);
        let [entry, store, exit] = std::array::from_fn(|_| f.block());
        let m = Mem::Int(8, false);
        let first: Vec<_> = (0..65).map(|_| f.vreg(Cls::I)).collect();
        let second: Vec<_> = (0..65).map(|_| f.vreg(Cls::I)).collect();
        let loads = |vs: &[VReg]| vs.iter().enumerate().map(|(i, &v)| Inst::Load(m, v, base, i as i32 * 8)).collect();
        fill(&mut f, entry, loads(&first), Term::Jump(store));
        fill(&mut f, store, vec![Inst::Store(m, base, 63 * 8, value)], Term::Jump(exit));
        fill(&mut f, exit, loads(&second), Term::Ret0);
        f.verify().unwrap();
        assert!(forward_loads(&opts(&[]), &mut f));
        for (i, &v) in second.iter().enumerate() {
            assert_eq!(f.blocks.insts(exit as usize)[i], Inst::Mov(v, if i == 63 { value } else { first[i] }));
        }
        f.verify().unwrap();
    }

    #[test]
    fn forward_loads_follows_offsets_defined_in_later_blocks() {
        // the address chain runs against the block order: b2 defines what b1 adds to
        let m = Mem::Int(8, false);
        let mut f = Func::new("forward_chain".into(), 0);
        let [p, k, step, at, base, direct, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, k]);
        f.mark(p, NOALIAS);
        f.set_deref(p, 32);
        f.set_rets([Cls::I, Cls::I]);
        for _ in 0..3 { f.block(); }
        fill(&mut f, 0, vec![Inst::Mov(base, p)], Term::Jump(2));
        fill(&mut f, 1, vec![
            Inst::IBinI(IOp::Sub, U64, at, step, 8), Inst::Load(m, x, at, 0),
            Inst::IBinI(IOp::Add, U64, direct, p, 8), Inst::Load(m, y, direct, 0),
        ], Term::Ret2([x, y]));
        fill(&mut f, 2, vec![Inst::IBinI(IOp::Add, U64, step, base, 16)], Term::Jump(1));
        f.verify().unwrap();
        assert!(forward_loads(&opts(&[]), &mut f));
        assert_eq!(f.blocks.insts(1)[3], Inst::Mov(y, x));
        f.verify().unwrap();
    }

    fn check_alu_widths(cases: &[(IOp, Option<i64>, u32)]) {
        for &(op, imm, _) in cases {
            let (f, t) = crate::rir::domain_and_u32_tests::cast_after_alu(op, imm);
            let options = relax_session::Options::default();
            let low = low_bits_only(&options, &f);
            assert!(low[t.0 as usize], "{op:?} {imm:?}: cast reads only the low word");
            let z = zero_above(&options, &f, &low)[t.0 as usize];
            assert_eq!(z, 32, "{op:?} {imm:?}");
            assert!(cast_is_move(z, U32));
        }
    }

    #[test]
    fn zero_above_elides_u32_to_u64_cast_after_u32_alu() { check_alu_widths(crate::rir::domain_and_u32_tests::XOR_CASES); }

    #[test]
    fn zero_above_u32_dirty_upper_bits_all_arm64_imm_forms() { check_alu_widths(crate::rir::domain_and_u32_tests::IMM_CASES); }

    const T64: IntTy = IntTy { bits: 64, signed: false };

    fn ip(flags: u16) -> IpSummary {
        IpSummary { flags: IP_VALID | flags, ..IpSummary::UNKNOWN }
    }

    fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
        f.blocks.at_mut(b as usize).set_insts(insts, 0);
        f.blocks[b as usize].term = term;
    }

    fn opts(opt: &[&str]) -> relax_session::Options {
        let mut o = relax_session::Options::default();
        o.opt = opt.iter().map(|t| t.to_string()).collect();
        o
    }

    fn calls(f: &Func, b: u32, slot: u32) -> usize {
        f.blocks.insts(b as usize).iter().filter(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(c), .. }) if c == slot)).count()
    }

    #[test]
    fn noalias_revisits_binary_roots_and_preserves_capture_order() {
        let mut f = Func::new("alias_roots".into(), 0);
        let [p, q, first, later, add, twice] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, q]);
        for v in [p, q] { f.mark(v, NOALIAS); }
        f.push_ret(Cls::I);
        let [entry, exit, defs] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![], Term::Jump(defs));
        fill(&mut f, exit, vec![
            Inst::Mov(first, later),
            Inst::IBin(IOp::Add, T64, add, p, later),
            Inst::IBin(IOp::Add, T64, twice, q, q),
            Inst::Store(Mem::Int(8, false), p, 0, first),
        ], Term::Ret1(add));
        fill(&mut f, defs, vec![Inst::Mov(later, q)], Term::Jump(exit));
        let (root, captured, taint) = noalias_roots(&f, &[1; 6]);
        assert_eq!(root[first.0 as usize], (1 << 40) | q.0 as u64);
        assert_eq!(root[add.0 as usize], 0);
        assert_eq!(root[twice.0 as usize], 0);
        assert_eq!(taint[twice.0 as usize], q.0);
        assert_eq!(captured, [q.0, p.0]);
    }

    #[test]
    fn local_copies_invalidate_only_current_readers() {
        let mut f = Func::new("copy_readers".into(), 0);
        let [a, b, x, y, z, p, q] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b]);
        f.set_rets([Cls::I, Cls::I]);
        let [first, next] = std::array::from_fn(|_| f.block());
        fill(&mut f, first, vec![
            Inst::Mov(x, a), Inst::Mov(y, a), Inst::Mov(x, b), Inst::Mov(z, b),
            Inst::Iconst(a, 0), Inst::IBin(IOp::Add, T64, p, x, y),
            Inst::Iconst(b, 1), Inst::IBin(IOp::Add, T64, q, x, z),
        ], Term::Jump(next));
        fill(&mut f, next, vec![Inst::Mov(x, p), Inst::Mov(y, q)], Term::Ret2([x, y]));
        assert!(local_copy_prop(&mut f));
        assert_eq!(f.blocks.insts(0)[5], Inst::IBin(IOp::Add, T64, p, b, y));
        assert_eq!(f.blocks.insts(0)[7], Inst::IBin(IOp::Add, T64, q, x, z));
        assert_eq!(f.blocks[1].term, Term::Ret2([p, q]));
        f.verify().unwrap();
        // the copies of one body mean nothing in the next one
        let mut g = Func::new("no_copies".into(), 0);
        for _ in 0..7 { g.vreg(Cls::I); }
        g.set_params([a, b]);
        g.push_ret(Cls::I);
        g.block();
        fill(&mut g, 0, vec![Inst::IBin(IOp::Add, T64, p, x, y)], Term::Ret1(p));
        assert!(!local_copy_prop(&mut g));
        assert_eq!(g.blocks.insts(0), [Inst::IBin(IOp::Add, T64, p, x, y)]);
    }

    #[test]
    fn equal_arms_follow_the_value_at_the_compare() {
        for overwrite in [false, true] {
            let mut f = Func::new("equal_arms".into(), 0);
            let [p, cmp, saved, cond, result] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(p.into());
            f.push_ret(Cls::I);
            let [entry, zero, copy, join] = std::array::from_fn(|_| f.block());
            let mut insts = vec![
                Inst::ICmpI(Cond::Lt, false, cmp, p, 5), Inst::Mov(saved, cmp),
                Inst::ICmpI(Cond::Eq, false, cond, saved, 0),
            ];
            if overwrite { insts.push(Inst::ICmpI(Cond::Lt, false, cmp, p, 9)); }
            fill(&mut f, entry, insts, Term::Branch(cond, zero, copy));
            fill(&mut f, zero, vec![Inst::Iconst(result, 0)], Term::Jump(join));
            fill(&mut f, copy, vec![Inst::Mov(result, cmp)], Term::Jump(join));
            fill(&mut f, join, vec![], Term::Ret1(result));
            assert_eq!(fold_equal_arms(&mut f), !overwrite);
            assert_eq!(f.blocks[0].term == Term::Jump(copy), !overwrite);
            f.verify().unwrap();
        }
    }

    #[test]
    fn fused_sink_and_dce_match_separate_walks() {
        for extra_use in [false, true] {
            let mut f = Func::new("sink_dce".into(), 0);
            let [p, a, b, c, d, e] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(p.into());
            f.push_ret(Cls::I);
            let [entry, middle, exit, unreachable] = std::array::from_fn(|_| f.block());
            fill(&mut f, entry, vec![
                Inst::Iconst(a, 2), Inst::Iconst(b, 3), Inst::Iconst(c, 4),
            ], Term::Jump(middle));
            fill(&mut f, middle, vec![
                Inst::IBin(IOp::Add, T64, d, a, p), Inst::IBin(IOp::Mul, T64, e, c, p),
            ], Term::Jump(exit));
            fill(&mut f, exit, vec![], Term::Ret1(d));
            fill(&mut f, unreachable, vec![], Term::Ret1(if extra_use { a } else { p }));
            f.blocks.at_mut(0).set_all_pos(vec![1, 2, 3]);
            f.blocks.at_mut(1).set_all_pos(vec![4, 5]);
            let mut separate = f.clone();
            assert!(sink_to_successor(&mut separate));
            assert!(dce(&mut separate));
            let reach = reachable(&f);
            let mut counting = f.clone();
            assert!(dce_with_reach(&mut counting, Some(&reach), Sink::Count, &mut FuncAnalysis::new()));
            assert!(dce_with_reach(&mut f, Some(&reach), Sink::Counted(&[1; 6]), &mut FuncAnalysis::new()));
            assert_eq!(f.dump(), separate.dump());
            assert_eq!(counting.dump(), separate.dump());
            for (b, expected) in counting.blocks.iter().zip(&separate.blocks) { assert_eq!(b.pos(), expected.pos()); }
            for (b, expected) in f.blocks.iter().zip(&separate.blocks) { assert_eq!(b.pos(), expected.pos()); }
            assert_eq!(f.blocks.insts(0).contains(&Inst::Iconst(a, 2)), extra_use);
            assert!(f.blocks.iter().all(|block| !block.insts.contains(&Inst::Iconst(c, 4))));
            f.verify().unwrap();
        }
    }

    #[test]
    fn single_definition_dce_cascades_and_keeps_side_effects() {
        let mut f = Func::new("sparse_dce".into(), 0);
        let [p, c, x, y, a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(p.into());
        let entry = f.block();
        let call = f.ops.call(Callee::Fn(7), [p], [a, b]);
        fill(&mut f, entry, vec![
            Inst::Iconst(c, 4), Inst::Mov(x, c), Inst::IBin(IOp::Add, T64, y, x, c), call.clone(),
        ], Term::Ret0);
        assert!(dce(&mut f));
        assert_eq!(f.blocks.insts(entry as usize), [call]);
        assert!(!dce(&mut f));
        f.verify().unwrap();
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x64_addr_modes_clobbered_shared_index_preserves_nuse() {
        let mut f = Func::new("shared_index".into(), 0);
        let [base, next, x, idx, first, second, val] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([base, next, x]);
        let m = Mem::Int(1, false);
        let index = Inst::IBinI(IOp::Add, T64, idx, x, 1);
        let b = f.block();
        fill(&mut f, b, vec![
            index.clone(), Inst::IBin(IOp::Add, T64, first, base, idx),
            Inst::Mov(base, next), Inst::Load(m, val, first, 0),
            Inst::IBin(IOp::Add, T64, second, base, idx), Inst::Store(m, second, 0, val),
        ], Term::Ret0);
        addr_modes(&mut f);
        let insts = f.blocks.insts(b as usize);
        assert!(insts.contains(&Inst::Load(m, val, first, 0)), "the first address uses the previous base");
        assert!(insts.contains(&Inst::StoreX(m, base, x, 0, 1, val)), "the second address folds x + 1");
        assert!(insts.contains(&index), "the first address still reads idx");
        f.verify().unwrap();
    }

    #[test]
    fn cse_discards_edge_facts_when_a_compare_input_changes() {
        let mut f = Func::new("edge_redefinition".into(), 0);
        let [p, cond, second] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        let [entry, small, other] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![
            Inst::ICmpI(Cond::Lt, false, cond, p, 4),
            Inst::IBinI(IOp::Add, T64, p, p, 16),
        ], Term::Branch(cond, small, other));
        let cmp = Inst::ICmpI(Cond::Lt, false, second, p, 8);
        fill(&mut f, small, vec![cmp.clone()], Term::Ret1(second));
        fill(&mut f, other, vec![], Term::Ret1(p));
        local_cse(&opts(&[]), &mut f);
        assert_eq!(f.blocks.insts(small as usize), [cmp]);
        f.verify().unwrap();
    }

    #[test]
    fn scoped_cse_restores_load_order_after_kills_and_eviction() {
        let mut st = ScopedCse::default();
        st.reset(CSE_AVAIL + 2);
        let push = |st: &mut ScopedCse, i: u32| {
            let v = VReg(i + 1);
            st.push_avail([i as u64, 0, 0], v, [VReg(0), VReg(CSE_NONE)], i % 2 == 0, false);
        };
        let loads = |st: &mut ScopedCse| {
            let mut order = Vec::new();
            st.retain_loads(|e| { assert!(e.is_load); order.push(e.val); true });
            order
        };
        for i in 0..CSE_AVAIL { push(&mut st, i as u32); }
        let before = loads(&mut st);
        let mark = st.mark();
        push(&mut st, CSE_AVAIL as u32);
        st.invalidate_vreg(before[3]);
        st.retain_loads(|e| e.val == before[1]);
        assert_eq!(loads(&mut st), [before[1]]);
        st.rewind(mark);
        assert_eq!(loads(&mut st), before);
        st.reset(2);
        assert!(loads(&mut st).is_empty());
        push(&mut st, 0);
        assert_eq!(loads(&mut st), [VReg(1)]);
    }

    #[test]
    fn scoped_cse_repeated_redef_and_copy_invalidation() {
        let (a, x) = (VReg(0), VReg(1));
        let none = VReg(CSE_NONE);
        let expr = |k| Inst::IBinI(IOp::Add, T64, x, a, k);
        let mut st = ScopedCse::default();
        st.reset(4);
        let classes = [Cls::I, Cls::I, Cls::F32, Cls::I].map(VRegInfo::from);
        for i in 0..512 {
            let key = cse_key(&expr(1 + i % 2)).unwrap();
            assert_eq!(st.lookup(key, Cls::I, &classes), None);
            st.invalidate_vreg(x);
            st.push_avail(key, x, [a, none], false, false);
            let b = cse_bucket(key) as usize;
            assert_eq!(st.live_count, 1);
            assert_eq!(st.bucket_head[b], st.bucket_tail[b], "a redefinition left a stale probe");
            assert_eq!(st.avail[st.bucket_head[b] as usize].bkt_next, CSE_NONE);
        }
        st.rewind(CseMark::default());
        // The two result classes of a lane extract have the same key. Lookups among
        // equal keys select the oldest result of the requested class, also after a kill.
        let key = cse_key(&Inst::VExtract(x, a, 0)).unwrap();
        for v in [VReg(2), x, VReg(3)] {
            st.push_avail(key, v, [a, none], false, false);
        }
        let mark = st.mark();
        assert_eq!(st.lookup(key, Cls::F32, &classes), Some((VReg(2), false)));
        st.invalidate_vreg(x);
        assert_eq!(st.lookup(key, Cls::I, &classes), Some((VReg(3), false)));
        st.rewind(mark);
        assert_eq!(st.lookup(key, Cls::I, &classes), Some((x, false)));
        st.rewind(CseMark::default());
        st.push_copy(a, x);
        assert_eq!(st.vreg_avail_count[x.0 as usize], 0);
        st.invalidate_vreg(x);
        assert!(st.copies.is_empty(), "redefining only a copy source must kill the copy");

        let mut f = Func::new("redefs".into(), 0);
        let (a, x, saved) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([a, x]);
        f.set_rets([Cls::I]);
        let b = f.block();
        let mut insts = vec![Inst::Mov(saved, x)];
        insts.extend((0..512).map(|i| Inst::IBinI(IOp::Add, T64, x, a, 1 + i % 2)));
        fill(&mut f, b, insts, Term::Ret1(saved));
        let expected = f.dump();
        local_cse(&opts(&[]), &mut f);
        assert_eq!(f.dump(), expected, "the return must read the pre-redefinition value");
        f.verify().unwrap();
    }

    #[test]
    fn scoped_cse_matches_cloned_cse_on_diamond_and_eviction() {
        let mut f = Func::new("cse_diamonds".into(), 0);
        let (p, x, c, c2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, x, c, c2]);
        let [entry, left, l1, l2, join, right, exit] = std::array::from_fn(|_| f.block());
        let [root, lload, after_call, sibling_load, join_load, right_load, stored] = std::array::from_fn(|_| f.vreg(Cls::I));
        let load = |d| Inst::Load(Mem::Int(8, false), d, p, 0);
        let mut root_insts = vec![load(root)];
        root_insts.extend((0..47).map(|k| Inst::IBinI(IOp::Add, T64, f.vreg(Cls::I), x, k)));
        fill(&mut f, entry, root_insts, Term::Branch(c, left, right));
        let mut left_insts: Vec<_> = (47..64).map(|k| Inst::IBinI(IOp::Add, T64, f.vreg(Cls::I), x, k)).collect();
        let repeat = left_insts.len();
        left_insts.extend([load(lload), f.ops.call(Callee::Fn(7), [p], []), load(after_call)]);
        fill(&mut f, left, left_insts, Term::Branch(c2, l1, l2));
        fill(&mut f, l1, vec![Inst::Store(Mem::Int(8, false), p, 0, x)], Term::Jump(join));
        fill(&mut f, l2, vec![load(sibling_load)], Term::Jump(join));
        fill(&mut f, join, vec![load(join_load)], Term::Jump(exit));
        fill(&mut f, right, vec![load(right_load), Inst::Store(Mem::Int(8, false), p, 0, x), load(stored)], Term::Jump(exit));
        fill(&mut f, exit, vec![], Term::Ret0);
        for keep_full in [false, true] {
            let mut expected = f.clone();
            if keep_full { expected.blocks.at_mut(left as usize).set(repeat, Inst::Mov(lload, root)); }
            expected.blocks.at_mut(l2 as usize).set(0, Inst::Mov(sibling_load, after_call));
            expected.blocks.at_mut(right as usize).set(0, Inst::Mov(right_load, root));
            expected.blocks.at_mut(right as usize).set(2, Inst::Mov(stored, x));
            let mut actual = f.clone();
            local_cse(&opts(if keep_full { &["-cseevict"] } else { &[] }), &mut actual);
            actual.verify().unwrap();
            assert_eq!(actual.dump(), expected.dump(), "FIFO, join, call and aliasing store, keep_full={keep_full}");
        }
    }

    #[test]
    fn shared_dom_invalidated_after_jump_thread() {
        let mut f = Func::new("jump_targets".into(), 0);
        let c = f.vreg(Cls::I);
        f.set_params([c]);
        let [entry, bridge, t, e] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![], Term::Branch(c, bridge, e));
        fill(&mut f, bridge, vec![], Term::Jump(t));
        fill(&mut f, t, vec![], Term::Ret0);
        fill(&mut f, e, vec![], Term::Ret0);
        let options = opts(&[]);
        let mut graph = FuncAnalysis::new();
        assert_eq!(graph.dom(&f).idom(t), bridge);
        simplify_jump_targets(&options, &mut f, true, &mut graph);
        assert!(graph.built_dom().is_none(), "threading the bridge must invalidate its dominance of the target");
        assert_eq!(f.blocks[entry as usize].term, Term::Branch(c, t, e));
        assert_eq!(graph.dom(&f).idom(t), entry);
        simplify_jump_targets(&options, &mut f, true, &mut graph);
        assert!(graph.built_dom().is_some(), "an unchanged jump keeps the tree eligible for reuse");
        assert!(!thread_known_in(&mut f, &mut graph));
    }

    #[test]
    fn shared_dom_invalidated_by_cse_and_thread_prefold() {
        let mut f = Func::new("dom_cse".into(), 0);
        let c = f.vreg(Cls::I);
        f.set_params([c]);
        let [entry, again, t, e] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![], Term::Branch(c, again, e));
        fill(&mut f, again, vec![], Term::Branch(c, t, e));
        fill(&mut f, t, vec![], Term::Ret0);
        fill(&mut f, e, vec![], Term::Ret0);
        let dom = analysis::DomTree::build(&f);
        assert_eq!(local_cse_with_dom(&opts(&[]), &mut f, Some(&dom), &mut Vec::new(), None), (true, true, false));
        assert_eq!(f.blocks[again as usize].term, Term::Jump(t));

        let mut f = Func::new("prefold_loop".into(), 0);
        let (gate, flag) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let [entry, pre, header, body, exit] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![Inst::Iconst(gate, 1)], Term::Branch(gate, pre, body));
        fill(&mut f, pre, vec![Inst::Iconst(flag, 1)], Term::Jump(header));
        fill(&mut f, header, vec![], Term::Branch(flag, body, exit));
        fill(&mut f, body, vec![Inst::IBinI(IOp::Xor, T64, flag, flag, 1)], Term::Jump(header));
        fill(&mut f, exit, vec![], Term::Ret0);
        let mut graph = FuncAnalysis::new();
        assert_eq!(graph.dom(&f).idom(body), entry, "the side entrance hides the loop header");
        assert!(thread_known_in(&mut f, &mut graph));
        assert_eq!(f.blocks[entry as usize].term, Term::Jump(pre));
        assert_eq!(f.blocks[pre as usize].term, Term::Jump(header), "pre-fold exposes the header; the known flag may not bypass it");
        assert_eq!(analysis::DomTree::build(&f).idom(body), header);
        f.verify().unwrap();
    }

    #[test]
    fn a_threaded_jump_leaves_the_next_paths_loop_header_in_place() {
        let mut f = Func::new("thread_then_header".into(), 0);
        let (known, flag) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let [entry, test, pre, header, body, exit] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![Inst::Iconst(known, 1)], Term::Jump(test));
        fill(&mut f, test, vec![], Term::Branch(known, pre, exit));
        fill(&mut f, pre, vec![Inst::Iconst(flag, 1)], Term::Jump(header));
        fill(&mut f, header, vec![], Term::Branch(flag, body, exit));
        fill(&mut f, body, vec![Inst::IBinI(IOp::Xor, T64, flag, flag, 1)], Term::Jump(header));
        fill(&mut f, exit, vec![], Term::Ret0);
        for shared in [false, true] {
            let mut f = f.clone();
            let mut graph = FuncAnalysis::new();
            if shared { graph.dom(&f); }
            assert!(thread_known_in(&mut f, &mut graph));
            assert!(graph.built_dom().is_none(), "the tree of the graph before the threads is gone");
            assert_eq!(f.blocks[entry as usize].term, Term::Jump(pre));
            assert_eq!(f.blocks[pre as usize].term, Term::Jump(header), "a known flag may not enter the loop past its header");
        }
    }

    #[test]
    fn simplify_slot_facts_expire_when_a_callee_can_return_the_address() {
        let mut f = Func::new("slot_capture".into(), 0);
        let [v, w, base, ptr, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([v, w]);
        f.set_rets([Cls::I]);
        let slot = f.slot(8, 8);
        let entry = f.block();
        let m = Mem::Int(8, false);
        let call = f.ops.call(Callee::Fn(7), [base], [ptr]);
        fill(&mut f, entry, vec![
            Inst::SlotAddr(base, slot), call,
            Inst::Store(m, base, 0, v), Inst::Store(m, ptr, 0, w), Inst::Load(m, result, base, 0),
        ], Term::Ret1(result));
        for returns in [false, true, false] {
            let mut body = f.clone();
            body.aux_mut().nocapture.push((Callee::Fn(7), 0, returns, None));
            simplify_core(&opts(&[]), &mut body, None, true, true, 2);
            body.verify().unwrap();
            assert_eq!(any_inst(&body, |i| matches!(i, Inst::Load(..))), returns, "{}", body.dump());
        }
    }

    #[test]
    fn simplify_renames_pooled_inputs_and_keeps_all_return_uses() {
        let mut f = Func::new("pooled".into(), 0);
        let [p, copy, zero, a, b, c, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p]);
        f.set_rets([Cls::I; 4]);
        let entry = f.block();
        let cpuid = f.ops.cpuid([a, b, c, d], copy, zero);
        let call = f.ops.call(Callee::Fn(7), [copy, zero, a, copy, b], []);
        let ret = f.ops.ret([a, b, c, d]);
        fill(&mut f, entry, vec![Inst::Mov(copy, p), Inst::Iconst(zero, 0), cpuid, call], ret);
        let options = opts(&[]);
        assert_eq!(simplify_core_mut(&options, &mut f, None, true, true, 2), PassMut::InstsOnly);
        f.verify().unwrap();
        let [Inst::Iconst(_, 0), Inst::Cpuid(span), call] = f.blocks.insts(0) else { panic!("{}", f.dump()) };
        assert_eq!(f.ops.vregs(*span), [a, b, c, d, p, zero]);
        assert_eq!(f.ops.as_call(call).unwrap().args, [p, zero, a, p, b]);
        assert_eq!(f.ops.as_ret(&f.blocks[0].term).unwrap(), [a, b, c, d]);
        assert_eq!(simplify_core_mut(&options, &mut f, None, true, true, 2), PassMut::Unchanged);
    }

    #[test]
    fn simplify_core_and_tail_match_with_sparse_registers() {
        let mut f = Func::new("core_tail".into(), 0);
        for _ in 0..8 { f.vreg(Cls::I); }
        let x = f.vreg(Cls::I);
        f.params.push(x.into());
        let mut insts = Vec::new();
        let mut src = x;
        for _ in 0..20 {
            let [l, r, d] = std::array::from_fn(|_| f.vreg(Cls::I));
            insts.extend([Inst::IBinI(IOp::Shl, U64, l, src, 9), Inst::IBinI(IOp::Shr, U64, r, src, 55),
                Inst::IBin(IOp::Or, U64, d, l, r)]);
            src = d;
        }
        let b = f.block();
        f.push_ret(Cls::I);
        fill(&mut f, b, insts, Term::Ret1(src));
        let mut split = f.clone();
        let o = opts(&[]);
        simplify_core(&o, &mut split, None, true, true, 2);
        split.verify().unwrap();
        assert_eq!(split.vregs.len(), f.vregs.len());
        assert!(split.blocks.insts(0).iter().any(|i| matches!(i, Inst::IBin(IOp::Or, ..))));
        simplify_tail_combine(&o, &mut split);
        split.verify().unwrap();
        assert_eq!(split.blocks.insts(0).len(), 20);
        let mut dense = f.clone();
        simplify(&o, &mut f, None, true, true);
        assert_eq!(split.dump(), f.dump());
        simplify(&opts(&["-compactskip", "-foldfast", "-tailfuse", "-simplifyscratch"]), &mut dense, None, true, true);
        dense.verify().unwrap();
        assert_eq!(dense.vregs.len(), 61);
        compact_vregs(&mut dense);
        compact_vregs(&mut f);
        assert_eq!(dense.dump(), f.dump());
    }

    #[test]
    fn int_to_float_needs_a_bound_on_every_definition() {
        for wide in [false, true] {
            let mut f = Func::new("bounded".into(), 0);
            let [x, k, v] = std::array::from_fn(|_| f.vreg(Cls::I));
            let cls = if wide { Cls::F64 } else { Cls::F32 };
            let d = f.vreg(cls);
            f.params.push(x.into());
            f.push_ret(cls);
            let b = f.block();
            for (op, value, bounded) in [(IOp::Rem, 7, true), (IOp::Div, 3, true), (IOp::And, i64::MAX, true),
                    (IOp::Or, i64::MIN, false), (IOp::Div, 1, false)] {
                for imm in [false, true] {
                    let calc = if imm { Inst::IBinI(op, U64, v, x, value) } else { Inst::IBin(op, U64, v, x, k) };
                    fill(&mut f, b, vec![Inst::Iconst(k, value), calc, Inst::Conv(Conv::IntToF(U64, wide), d, v)], Term::Ret1(d));
                    for enabled in [true, false] {
                        let mut g = f.clone();
                        let options = if enabled { opts(&[]) } else { opts(&["-inttof"]) };
                        simplify(&options, &mut g, None, true, true);
                        g.verify().unwrap();
                        let expected = if bounded && enabled { I64 } else { U64 };
                        assert!(matches!(g.blocks.insts(0).last(), Some(Inst::Conv(Conv::IntToF(t, w), ..)) if *t == expected && *w == wide),
                            "{op:?} imm={imm} enabled={enabled} {}", g.dump());
                    }
                }
            }
            let [low, high, join] = std::array::from_fn(|_| f.block());
            fill(&mut f, b, vec![], Term::Branch(x, low, high));
            fill(&mut f, low, vec![Inst::IBinI(IOp::And, U64, v, x, 127)], Term::Jump(join));
            fill(&mut f, high, vec![Inst::Iconst(v, i64::MIN)], Term::Jump(join));
            let conv = Inst::Conv(Conv::IntToF(U64, wide), d, v);
            fill(&mut f, join, vec![conv.clone()], Term::Ret1(d));
            simplify_core(&opts(&["-ifconv"]), &mut f, None, true, false, 1);
            f.verify().unwrap();
            assert!(f.blocks.iter().any(|b| b.insts.contains(&conv)), "{}", f.dump());
        }
    }

    #[test]
    fn merged_reachability_excludes_absorbed_blocks_and_dead_predecessors() {
        let mut f = Func::new("merge_reach".into(), 0);
        let [entry, exit, via, dead] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![], Term::Jump(via));
        fill(&mut f, via, vec![], Term::Jump(exit));
        fill(&mut f, dead, vec![], Term::Jump(exit));
        fill(&mut f, exit, vec![], Term::Ret0);
        let edges = reachable_pred_counts(&f);
        let (merged, reach) = merge_blocks_with_edges(&mut f, Some(edges));
        assert!(merged);
        assert_eq!(f.blocks[entry as usize].term, Term::Ret0);
        assert_eq!(reach.unwrap(), reachable(&f));
        f.verify().unwrap();
    }

    #[test]
    fn simplify_compares_a_narrowed_phi_only_at_its_sole_use() {
        for extra_read in [false, true] {
            let mut f = Func::new("narrow_compare".into(), 0);
            let [c, x, byte, one, result] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([c]);
            f.push_ret(Cls::I);
            let [entry, left, right, join] = std::array::from_fn(|_| f.block());
            fill(&mut f, entry, vec![], Term::Branch(c, left, right));
            fill(&mut f, left, vec![Inst::Iconst(x, 257)], Term::Jump(join));
            fill(&mut f, right, vec![Inst::Iconst(x, 258)], Term::Jump(join));
            fill(&mut f, join, vec![
                Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), byte, x),
                Inst::Iconst(one, 1),
                Inst::ICmp(Cond::Eq, false, result, byte, one),
            ], Term::Ret1(result));
            if extra_read {
                let dead = f.block();
                fill(&mut f, dead, vec![], Term::Ret1(x));
            }
            simplify_core(&opts(&["-thread", "-ifconv"]), &mut f, None, true, false, 1);
            f.verify().unwrap();
            assert_eq!(any_inst(&f, |i| matches!(i, Inst::ICmpI(..))), extra_read, "{}", f.dump());
            if !extra_read {
                assert!(matches!(f.blocks.insts(left as usize), [Inst::Iconst(_, 1)]));
                assert!(matches!(f.blocks.insts(right as usize), [Inst::Iconst(_, 0)]));
            }
        }
    }

    #[test]
    fn simplify_folds_masked_subtraction_without_a_phi() {
        let mut f = Func::new("masked_compare".into(), 0);
        let [x, sub, masked, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        f.push_ret(Cls::I);
        let entry = f.block();
        fill(&mut f, entry, vec![
            Inst::IBinI(IOp::Sub, U64, sub, x, 3),
            Inst::IBinI(IOp::And, U64, masked, sub, 15),
            Inst::ICmpI(Cond::Eq, false, result, masked, 0),
        ], Term::Ret1(result));
        simplify_core(&opts(&[]), &mut f, None, true, false, 1);
        assert!(matches!(f.blocks.insts(0), [
            Inst::IBinI(IOp::And, U64, a, src, 15),
            Inst::ICmpI(Cond::Eq, false, d, b, 3),
        ] if a == b && *src == x && *d == result));
        f.verify().unwrap();
    }

    #[test]
    fn simplify_zw_consumer_gate_and_imm_folds() {
        for and in [false, true] {
            let mut f = Func::new("wide_immediate".into(), 0);
            let (x, k, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([x]);
            f.set_rets([Cls::I]);
            let b = f.block();
            let op = if and { Inst::IBin(IOp::And, T64, d, x, k) } else { Inst::ICmp(Cond::Lt, false, d, x, k) };
            assert!(consumes_zero_width(&op, true));
            assert!(!consumes_zero_width(&op, false));
            fill(&mut f, b, vec![Inst::Iconst(k, 255), op], Term::Ret1(d));
            simplify(&opts(&[]), &mut f, None, true, false);
            let expected = if and { Inst::IBinI(IOp::And, T64, d, x, 255) } else { Inst::ICmpI(Cond::Lt, false, d, x, 255) };
            assert_eq!(f.blocks.insts(0), [expected], "the full-width parameter still needs its immediate operation");
            f.verify().unwrap();
        }
        let mut f = Func::new("no_width_consumer".into(), 0);
        let (x, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([x]);
        f.set_rets([Cls::I]);
        let b = f.block();
        fill(&mut f, b, vec![Inst::IBinI(IOp::Add, T64, d, x, 7)], Term::Ret1(d));
        assert!(!consumes_zero_width(&f.blocks.insts(0)[0], true));
        let before = f.dump();
        simplify(&opts(&[]), &mut f, None, true, false);
        assert_eq!(f.dump(), before);
    }

    #[test]
    fn simplify_flags_gate_div_and_narrow() {
        for bits in [8, 16] {
            let mut f = Func::new("narrow_div".into(), 0);
            let [x, v, masked, k, q] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([x]);
            f.set_rets([Cls::I]);
            let b = f.block();
            let ty = IntTy { bits, signed: false };
            fill(&mut f, b, vec![Inst::IBinI(IOp::Add, ty, v, x, 1),
                Inst::IBinI(IOp::And, T64, masked, v, (1 << bits) - 1), Inst::Iconst(k, 8),
                Inst::IBin(IOp::Div, T64, q, masked, k)], Term::Ret1(q));
            simplify(&opts(&[]), &mut f, None, true, false);
            assert_eq!(f.blocks.insts(0), [Inst::IBinI(IOp::Add, ty, v, x, 1), Inst::IBinI(IOp::Shr, T64, q, v, 3)],
                "the u{bits} add already fits its mask, and division by eight is a shift");
            f.verify().unwrap();
        }
    }

    #[test]
    fn zero_widths_follow_backward_copies_and_keep_the_retry_limit() {
        for n in [2, 7, 8] {
            let mut f = Func::new("widths".into(), 0);
            let values: Vec<_> = (0..n).map(|_| f.vreg(Cls::I)).collect();
            f.push_ret(Cls::I);
            for _ in 0..=n { f.block(); }
            fill(&mut f, 0, vec![], Term::Jump(n as u32));
            for k in 0..n {
                let i = if k + 1 == n { Inst::Iconst(values[k], 1) } else { Inst::Mov(values[k], values[k + 1]) };
                let term = if k == 0 { Term::Ret1(values[0]) } else { Term::Jump(k as u32) };
                fill(&mut f, k as u32 + 1, vec![i], term);
            }
            f.verify().unwrap();
            let mut widths = vec![0; n];
            zero_widths(&f, &reachable(&f), false, &mut widths, None, &mut Vec::new());
            assert_eq!(widths, vec![if n == 8 { 64 } else { 1 }; n]);
        }
    }

    /// `live_dce` against liveness by plain iteration, on random graphs with a word of values
    /// written more than once and with several: it removes exactly the dead writes of those.
    #[test]
    fn live_dce_matches_plain_liveness() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for round in 0..240 {
            let (nb, nv) = (1 + next(if round % 8 == 0 { 90 } else { 9 }), if round % 2 == 0 { 12 } else { 150 });
            let mut f = Func::new(format!("live{round}"), 0);
            let v: Vec<VReg> = (0..nv).map(|_| f.vreg(Cls::I)).collect();
            f.set_params([v[0]]);
            for _ in 0..nb { f.block(); }
            for b in 0..nb {
                let insts = (0..next(2 * nv / nb.min(4) + 2)).map(|_| {
                    let (d, x, y) = (v[next(nv)], v[next(nv)], v[next(nv)]);
                    match next(4) { 0 => Inst::Store(Mem::Int(8, false), x, 0, y), 1 => Inst::Iconst(d, 1), 2 => Inst::Mov(d, x), _ => Inst::IBin(IOp::Add, T64, d, x, y) }
                }).collect();
                let (c, t, e) = (v[next(nv)], next(nb) as u32, next(nb) as u32);
                fill(&mut f, b as u32, insts, match next(5) { 0 => Term::Ret0, 1 => Term::Ret1(c), 2 => Term::Jump(t), _ => Term::Branch(c, t, e) });
            }
            let reach = reachable(&f);
            let mut writes = vec![0; nv];
            for b in &f.blocks { for i in b.insts { for_defs(&f.ops, i, |d| writes[d.0 as usize] += 1); } }
            writes[0] = 0;
            let live_out = |live_in: &[Vec<bool>], b: usize| {
                let mut live = vec![false; nv];
                for t in f.blocks[b].term.succs(&f.ops) { for (l, x) in live.iter_mut().zip(&live_in[t as usize]) { *l |= x; } }
                f.blocks[b].term.for_uses(&f.ops, |u| live[u.0 as usize] = true);
                live
            };
            let step = |i: &Inst, live: &mut [bool]| {
                for_defs(&f.ops, i, |d| live[d.0 as usize] = false);
                for_uses(&f.ops, i, |u| live[u.0 as usize] = true);
            };
            let mut live_in = vec![vec![false; nv]; nb];
            loop {
                let mut grew = false;
                for b in (0..nb).rev().filter(|&b| reach[b]) {
                    let mut live = live_out(&live_in, b);
                    for i in f.blocks.insts(b).iter().rev() { step(i, &mut live); }
                    grew |= live != live_in[b];
                    live_in[b] = live;
                }
                if !grew { break; }
            }
            let want: Vec<Vec<Inst>> = (0..nb).map(|b| {
                let mut live = live_out(&live_in, b);
                let mut kept: Vec<Inst> = f.blocks.insts(b).iter().rev().filter(|i| {
                    let mut dead = reach[b];
                    let mut results = 0;
                    for_defs(&f.ops, i, |d| { results += 1; dead &= writes[d.0 as usize] > 1 && !live[d.0 as usize]; });
                    let dead = dead && results > 0;
                    if !dead { step(i, &mut live); }
                    !dead
                }).copied().collect();
                kept.reverse();
                kept
            }).collect();
            let removes = (0..nb).any(|b| want[b].len() != f.blocks.insts(b).len());
            let mut g = f.clone();
            assert_eq!(live_dce(&mut g), removes, "{}", f.dump());
            for b in 0..nb { assert_eq!(g.blocks.insts(b), want[b], "b{b} of {}", f.dump()); }
        }
    }

    #[test]
    fn live_dce_propagates_reads_before_removing_dead_writes() {
        for count in [1, 65] {
            let mut f = Func::new("live_inputs".into(), 0);
            let [entry, empty, exit] = std::array::from_fn(|_| f.block());
            let mut set = Vec::new();
            let mut read = Vec::new();
            for _ in 0..count {
                let [x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
                set.extend([Inst::Iconst(x, 1), Inst::Iconst(x, 2)]);
                read.extend([Inst::Mov(y, x), Inst::Iconst(y, 3)]);
            }
            fill(&mut f, entry, set, Term::Jump(empty));
            fill(&mut f, empty, vec![], Term::Jump(exit));
            fill(&mut f, exit, read, Term::Ret0);
            assert!(live_dce(&mut f));
            assert!(f.blocks.insts(exit as usize).is_empty());
            assert_eq!(f.blocks.insts(entry as usize).len(), count);
            assert!(f.blocks.insts(entry as usize).iter().all(|i| matches!(i, Inst::Iconst(_, 2))));
            f.verify().unwrap();
        }
    }

    #[test]
    fn live_dce_handles_local_and_global_writes_across_the_word_boundary() {
        for count in [1, 64, 65] {
            let mut f = Func::new("live_words".into(), 0);
            let [cond, value] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(cond.into());
            f.push_ret(Cls::I);
            let [entry, update, ret] = std::array::from_fn(|_| f.block());
            let mut insts = vec![Inst::Iconst(value, 7), Inst::Iconst(value, 8)];
            for _ in 1..count {
                let dead = f.vreg(Cls::I);
                insts.extend([Inst::Iconst(dead, 1), Inst::Iconst(dead, 2)]);
            }
            fill(&mut f, entry, insts, Term::Branch(cond, update, ret));
            fill(&mut f, update, vec![Inst::Iconst(value, 9)], Term::Jump(ret));
            fill(&mut f, ret, vec![], Term::Ret1(value));
            f.verify().unwrap();
            assert!(live_dce(&mut f));
            assert_eq!(f.blocks.insts(0), [Inst::Iconst(value, 8)]);
            assert_eq!(f.blocks.insts(1), [Inst::Iconst(value, 9)]);
            assert!(!live_dce(&mut f));
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_addresses_follow_backward_edges_and_reject_redefinitions() {
        let mut f = Func::new("slot_paths".into(), 0);
        let [base, off, copy, over, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        let slot = f.slot(16, 8);
        let [entry, exit, mid, start] = std::array::from_fn(|_| f.block());
        f.push_ret(Cls::I);
        fill(&mut f, entry, vec![], Term::Jump(start));
        fill(&mut f, start, vec![Inst::SlotAddr(base, slot)], Term::Jump(mid));
        fill(&mut f, mid, vec![Inst::IBinI(IOp::Add, T64, off, base, 8)], Term::Jump(exit));
        fill(&mut f, exit, vec![Inst::Mov(copy, off), Inst::Load(Mem::Int(8, false), d, copy, 0)], Term::Ret1(d));
        f.verify().unwrap();
        let clean = slot_scan(&f);
        assert!(!clean.sroa_compatible);
        assert_eq!(clean.accesses, [(exit, 1)]);
        assert_eq!(clean.vs[copy.0 as usize], (slot, 8));
        assert_eq!((clean.reads[0], clean.rd_end[0], clean.esc[0]), (1, 16, false));
        for extra in [Inst::IBinI(IOp::Add, T64, over, copy, i64::MAX), Inst::Iconst(off, 0)] {
            let mut g = f.clone();
            g.blocks.at_mut(exit as usize).push(extra, 0);
            let scan = slot_scan(&g);
            assert!(scan.esc[0]);
            assert_eq!(scan.vs[over.0 as usize].0, u32::MAX);
            assert!(slot_scan(&f) == clean);
        }
        let mut fast = f.clone();
        assert!(sroa_with_scan(&mut fast, false, Some(&clean)));
        assert!(sroa(&mut f));
        assert_eq!(fast.dump(), f.dump());
        assert!(!any_inst(&f, |i| matches!(i, Inst::Load(..))));
        f.verify().unwrap();
    }

    #[test]
    fn nonnull_revocation_propagates_through_a_loop() {
        let mut f = Func::new("nonnull_loop".into(), 0);
        let [cond, source, pointer, offset, check] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([cond, source]);
        f.mark(offset, NONNULL);
        f.push_ret(Cls::I);
        let [entry, head, body, exit] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![Inst::Mov(pointer, source)], Term::Jump(head));
        fill(&mut f, head, vec![Inst::ICmpI(Cond::Ne, false, check, pointer, 0)], Term::Branch(cond, body, exit));
        fill(&mut f, body, vec![Inst::IBinI(IOp::Add, T64, offset, pointer, 8), Inst::Mov(pointer, offset)], Term::Jump(head));
        fill(&mut f, exit, vec![], Term::Ret1(check));
        f.verify().unwrap();
        assert!(!fold_nonnull(&mut f));
        f.mark(source, NONNULL);
        let mut multi = f.clone();
        multi.blocks.at_mut(body as usize).push(Inst::Mov(offset, source), 0);
        assert!(!fold_nonnull(&mut multi));
        assert!(fold_nonnull(&mut f));
        assert_eq!(f.blocks.insts(head as usize)[0], Inst::Iconst(check, 1));
        f.verify().unwrap();
    }

    #[test]
    fn sroa_no_copy_no_esc_skips_depth_without_panic() {
        let mut f = Func::new("loop_cells".into(), 0);
        let (scalar, vector) = (f.vreg(Cls::I), f.vreg(Cls::V128));
        let (p, q, v, w) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V128));
        let (s, t) = (f.slot(8, 8), f.slot(16, 16));
        let [entry, body, exit] = std::array::from_fn(|_| f.block());
        f.set_params([scalar, vector]);
        f.set_rets([Cls::I, Cls::V128]);
        fill(&mut f, entry, vec![Inst::SlotAddr(p, s), Inst::SlotAddr(q, t)], Term::Jump(body));
        fill(&mut f, body, vec![Inst::Store(Mem::Int(8, false), p, 0, scalar), Inst::VStore(q, 0, vector),
            Inst::Load(Mem::Int(8, false), v, p, 0), Inst::VLoad(w, q, 0)], Term::Branch(v, body, exit));
        fill(&mut f, exit, vec![], Term::Ret2([v, w]));
        let mut expected = f.clone();
        let (sr, vr) = (expected.vreg(Cls::I), expected.vreg(Cls::V128));
        expected.blocks.at_mut(body as usize).set_insts(vec![Inst::Mov(sr, scalar), Inst::Mov(vr, vector), Inst::Mov(v, sr), Inst::Mov(w, vr)], 0);
        let mut stats = SroaStats { candidates: 2, ..Default::default() };
        assert!(sroa_inner(&mut f, Some(&mut stats), true));
        assert_eq!(f.dump(), expected.dump());
        assert_eq!((stats.candidates, stats.promoted, stats.rejects), (2, 2, [0; 7]));
        f.verify().unwrap();
    }

    #[test]
    fn sroa_no_copy_single_pass_parity() {
        for with_copy in [false, true] {
            let mut f = Func::new("partial_promotion".into(), 0);
            let [x, p, overlap, mixed, v] = std::array::from_fn(|_| f.vreg(Cls::I));
            let fp = f.vreg(Cls::F64);
            f.set_params([x, fp]);
            f.set_rets([Cls::I]);
            let [s, t, u] = std::array::from_fn(|_| f.slot(16, 8));
            let b = f.block();
            let word = Mem::Int(8, false);
            let mut insts = vec![Inst::SlotAddr(p, s), Inst::SlotAddr(overlap, t), Inst::SlotAddr(mixed, u),
                Inst::Store(word, overlap, 0, x), Inst::Store(word, overlap, 4, x),
                Inst::Store(word, mixed, 0, x), Inst::Store(Mem::F64, mixed, 0, fp), Inst::Store(word, mixed, 4, x)];
            if with_copy { insts.push(Inst::Copy(mixed, overlap, 16)); }
            let prefix = insts.len();
            insts.extend([Inst::Store(word, p, 0, x), Inst::Load(word, v, p, 0)]);
            fill(&mut f, b, insts, Term::Ret1(v));
            let mut expected = f.clone();
            let r = expected.vreg(Cls::I);
            expected.blocks.insts_mut(0)[prefix..].clone_from_slice(&[Inst::Mov(r, x), Inst::Mov(v, r)]);
            let mut stats = SroaStats { candidates: 3, ..Default::default() };
            assert!(sroa_inner(&mut f, Some(&mut stats), true));
            let mut rejects = [0; 7];
            rejects[SroaReject::KindMix as usize] = 1;
            rejects[SroaReject::Overlap as usize] = usize::from(!with_copy);
            assert_eq!((stats.candidates, stats.promoted, stats.rejects), (3 - usize::from(with_copy), 1, rejects));
            assert_eq!(f.dump(), expected.dump(), "only the independent word becomes a register, with_copy={with_copy}");
            f.verify().unwrap();
        }
    }

    #[test]
    fn licm_caps_standalone_addresses_and_pool_floats_per_loop() {
        let mut f = Func::new("licm_constants".into(), 0);
        let (pre, header, end) = (f.block(), f.block(), f.block());
        let again = f.vreg(Cls::I);
        f.params.push(again.into());
        fill(&mut f, pre, vec![], Term::Jump(header));
        let mut insts = Vec::new();
        // Keep the floats and addresses live at variant stores. Put the cheap floats
        // first so choosing one consumes a place that a pool constant could have used.
        let mut constants = vec![0.0f32, 1.0];
        constants.extend([0.9, 0.8, 0.7, 0.6, 0.1]);
        for (k, x) in constants.into_iter().enumerate() {
            let addr = f.vreg(Cls::I);
            let val = f.vreg(Cls::F32);
            insts.extend([Inst::Addr(addr, Sym::new(k as u32)), Inst::Fconst(val, x.to_bits() as u64, false),
                Inst::Store(Mem::F32, addr, 0, val)]);
        }
        fill(&mut f, header, insts, Term::Branch(again, header, end));
        fill(&mut f, end, vec![], Term::Ret0);
        for (with_call, count, opts_, naddr, nfloats) in [
            (false, 1.0, &[][..], 4, 3), (true, 1.0, &[][..], 4, 0),
            (false, 0.0, &[][..], 0, 0), (false, 1.0, &["-licmconst"][..], 0, 0),
        ] {
            let mut g = f.clone();
            g.blocks.set_count(header as usize, count);
            if with_call {
                g.blocks.at_mut(header as usize).push(g.ops.call(Callee::Fn(2), [], []), 0);
            }
            licm(&opts(opts_), &mut g);
            g.verify().unwrap();
            let moved = g.blocks.insts(pre as usize);
            assert_eq!(moved.iter().filter(|i| matches!(i, Inst::Addr(..))).count(), naddr);
            let floats: Vec<_> = moved.iter().filter_map(|i| match *i {
                Inst::Fconst(_, bits, w) => Some((bits, w)), _ => None,
            }).collect();
            assert_eq!(floats.len(), nfloats);
            assert!(floats.iter().all(|&(bits, w)| bits != 0 && !(cfg!(target_arch = "aarch64") && a64_fmov_imm(bits, w))));
        }
    }

    #[test]
    fn passes_licm_hoists_speculatable_call_and_preserves_readonly_loop() {
        // Why: a loop that calls a small function of another crate (not inlined) ran the call
        // every iteration though its arguments never change, and re-read `self` fields around a
        // call that only reads. The callee's summary (`Func::call_summaries`) says which calls
        // may run before the loop and which leave memory as it was.
        // The loop: b0 -> b1 (ten times) -> b2. `konst`: the call's argument is a constant made
        // in the loop, else the parameter.
        let spec_loop = |sum: Option<IpSummary>, opt: &[&str], konst: bool| -> (usize, usize, bool) {
            let mut f = Func::new("spec_loop".into(), 0);
            let (a, acc, i, r, c, k) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([a, acc]);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            fill(&mut f, b0, vec![Inst::Iconst(i, 0)], Term::Jump(b1));
            let mut body = vec![];
            if konst {
                body.push(Inst::Iconst(k, 42));
            }
            body.extend([f.ops.call(Callee::Fn(5), [if konst { k } else { a }], [r]), Inst::IBin(IOp::Add, T64, acc, acc, r), Inst::IBinI(IOp::Add, T64, i, i, 1), Inst::ICmpI(Cond::Lt, false, c, i, 10)]);
            fill(&mut f, b1, body, Term::Branch(c, b1, b2));
            fill(&mut f, b2, vec![], Term::Ret1(acc));
            f.aux_mut().call_summaries = sum.map(|s| (5, s)).into_iter().collect();
            f.verify().unwrap();
            licm(&opts(opt), &mut f);
            f.verify().unwrap();
            (calls(&f, b0, 5), calls(&f, b1, 5), f.blocks.insts(b0 as usize).iter().any(|x| matches!(x, Inst::Iconst(d, 42) if *d == k)))
        };
        let spec = ip(IP_PURE | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN | IP_SPECULATABLE);
        assert_eq!(spec_loop(Some(spec), &[], false), (1, 0, false), "a speculatable callee's call with invariant arguments runs once, before the loop");
        assert_eq!(spec_loop(Some(spec), &[], true), (1, 0, true), "the constant it is called with goes along");
        assert_eq!(spec_loop(Some(ip(IP_PURE | IP_READONLY | IP_NOUNWIND)), &[], false), (0, 1, false), "pure and nounwind alone: it may loop or trap, so it stays where the program calls it");
        assert_eq!(spec_loop(Some(ip(IP_PURE | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN)), &[], false), (0, 1, false), "nor without the speculatable fact");
        assert_eq!(spec_loop(None, &[], false), (0, 1, false), "no summary: any call");
        assert_eq!(spec_loop(Some(spec), &["-ipsummary"], false), (0, 1, false), "RELAX_OPT=-ipsummary");
        // the load of `[p]` (p dereferenceable) in a loop that calls slot 6 with p
        let ro_loop = |sum: Option<IpSummary>, opt: &[&str]| -> (bool, usize) {
            let mut f = Func::new("ro_loop".into(), 0);
            let (p, acc, i, v, t, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([p, acc]);
            f.set_deref(p, 8);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            fill(&mut f, b0, vec![Inst::Iconst(i, 0)], Term::Jump(b1));
            let call = f.ops.call(Callee::Fn(6), [p], [t]);
            fill(
                &mut f,
                b1,
                vec![
                    Inst::Load(Mem::Int(8, false), v, p, 0),
                    call,
                    Inst::IBin(IOp::Add, T64, acc, acc, v),
                    Inst::IBin(IOp::Add, T64, acc, acc, t),
                    Inst::IBinI(IOp::Add, T64, i, i, 1),
                    Inst::ICmpI(Cond::Lt, false, c, i, 10),
                ],
                Term::Branch(c, b1, b2),
            );
            fill(&mut f, b2, vec![], Term::Ret1(acc));
            f.aux_mut().call_summaries = sum.map(|s| (6, s)).into_iter().collect();
            f.verify().unwrap();
            licm(&opts(opt), &mut f);
            f.verify().unwrap();
            (f.blocks.insts(b0 as usize).iter().any(|x| matches!(x, Inst::Load(..))), calls(&f, b1, 6))
        };
        let ro = ip(IP_READONLY | IP_NOUNWIND | IP_WILLRETURN);
        assert_eq!(ro_loop(Some(ro), &[]), (true, 1), "a readonly callee writes nothing: the load runs once, the call every time");
        assert_eq!(ro_loop(Some(ip(IP_NOUNWIND | IP_WILLRETURN)), &[]), (false, 1), "a callee that may write keeps the load in the loop");
        assert_eq!(ro_loop(None, &[]), (false, 1), "no summary: any call");
        assert_eq!(ro_loop(Some(ro), &["-ipsummary"]), (false, 1), "RELAX_OPT=-ipsummary");
    }

    #[test]
    fn passes_licm_nocapture_summary_frees_the_loads_after_the_call() {
        // Why: a callee that may keep a copy of its pointer argument lets an opaque call in the
        // loop write through it, so the load after the call stays in the loop. A summary that
        // says it keeps none frees the load.
        // b0: `call 6(ptr)`, b1 (ten times): `v = [ptr]; call 7()`. `slot`: ptr is a stack
        // slot's address, else a noalias parameter. Whether the load left the loop.
        let hoisted = |slot: bool, sum: Option<IpSummary>, opt: &[&str]| -> bool {
            let mut f = Func::new("captured".into(), 0);
            let (p, acc, i, v, c, a) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([p, acc]);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            let ptr = if slot { a } else { p };
            let mut entry = vec![];
            if slot {
                let s = f.slot(8, 8);
                entry.extend([Inst::SlotAddr(a, s), Inst::Store(Mem::Int(8, false), a, 0, acc)]);
            } else {
                f.mark(p, NOALIAS);
                f.set_deref(p, 8);
            }
            entry.extend([f.ops.call(Callee::Fn(6), [ptr], []), Inst::Iconst(i, 0)]);
            fill(&mut f, b0, entry, Term::Jump(b1));
            let call = f.ops.call(Callee::Fn(7), [], []);
            fill(
                &mut f,
                b1,
                vec![Inst::Load(Mem::Int(8, false), v, ptr, 0), call, Inst::IBin(IOp::Add, T64, acc, acc, v), Inst::IBinI(IOp::Add, T64, i, i, 1), Inst::ICmpI(Cond::Lt, false, c, i, 10)],
                Term::Branch(c, b1, b2),
            );
            fill(&mut f, b2, vec![], Term::Ret1(acc));
            f.aux_mut().call_summaries = sum.map(|s| (6, s)).into_iter().collect();
            f.verify().unwrap();
            licm(&opts(opt), &mut f);
            f.verify().unwrap();
            !f.blocks.insts(b1 as usize).iter().any(|x| matches!(x, Inst::Load(..)))
        };
        let nocap = IpSummary { nocapture_mask: 1, ..ip(0) };
        for slot in [false, true] {
            let what = if slot { "a stack slot" } else { "a noalias parameter" };
            assert!(hoisted(slot, Some(nocap), &[]), "{what} handed to a callee that keeps no copy: the load runs once");
            assert!(!hoisted(slot, None, &[]), "{what}, no summary: the callee may keep it");
            assert!(!hoisted(slot, Some(nocap), &["-ipsummary"]), "{what}, RELAX_OPT=-ipsummary");
        }
    }

    #[test]
    fn passes_licm_hoists_noalias_fields_out_of_branch_entered_loops() {
        // Why: `for i in a..b` enters its loop from its `a < b` test, a branch: LICM hoisted
        // nothing out of such loops (no jump-ended preheader), and a call handed `self` on an
        // early return that never reaches the loop (`if !self.have { return self.factor(v) }`)
        // or anywhere before a loop that writes through no loaded pointer kept every
        // `self.*.len` read in it too, so version_bounds_loops saw no invariant length.
        // b0: `n == 0` -> b4 (`call 9(s)`, then return, or on into the loop) or b3, else b1;
        // b1: `i < n` -> b2 else b3; b2, the loop: `x = s.f8; acc += x; *q = acc` (q: a pointer
        // from elsewhere) or `*o = acc` (o: another noalias param); `i += 1; i < n` -> b2 else
        // b3; b3: return acc. `early`: Some(the call's block reaches the loop).
        let run = |early: Option<bool>, store_q: bool| -> (u32, Func) {
            let mut f = Func::new("guarded".into(), 0);
            let [s, q, o, n, i, acc, x, c0, c1, c2] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([s, q, o, n]);
            f.set_rets([Cls::I]);
            for v in [s, o] { f.mark(v, NOALIAS); }
            f.set_deref(s, 16); f.set_deref(o, 8);
            let [b0, b1, b2, b3, b4] = std::array::from_fn(|_| f.block());
            let zero_trip = if early.is_some() { b4 } else { b3 };
            fill(&mut f, b0, vec![Inst::Iconst(i, 0), Inst::Iconst(acc, 0), Inst::ICmpI(Cond::Eq, false, c0, n, 0)], Term::Branch(c0, zero_trip, b1));
            let call = f.ops.call(Callee::Fn(9), [s], []);
            fill(&mut f, b4, vec![call], if early == Some(true) { Term::Jump(b1) } else { Term::Ret1(acc) });
            fill(&mut f, b1, vec![Inst::ICmp(Cond::Lt, false, c1, i, n)], Term::Branch(c1, b2, b3));
            let store = if store_q { Inst::Store(Mem::Int(8, false), q, 0, acc) } else { Inst::Store(Mem::Int(8, false), o, 0, acc) };
            fill(
                &mut f,
                b2,
                vec![Inst::Load(Mem::Int(8, false), x, s, 8), Inst::IBin(IOp::Add, T64, acc, acc, x), store, Inst::IBinI(IOp::Add, T64, i, i, 1), Inst::ICmp(Cond::Lt, false, c2, i, n)],
                Term::Branch(c2, b2, b3),
            );
            fill(&mut f, b3, vec![], Term::Ret1(acc));
            f.verify().unwrap();
            licm(&opts(&[]), &mut f);
            f.verify().unwrap();
            let at = f.blocks.iter().position(|b| b.insts.iter().any(|i| matches!(i, Inst::Load(_, d, ..) if *d == x))).unwrap();
            (at as u32, f)
        };
        for (early, store_q, hoisted, why) in [
            (None, false, true, "nothing keeps s"),
            (None, true, true, "nothing keeps s: a loaded pointer cannot reach it"),
            (Some(false), true, true, "the call keeping s returns, never reaching the loop"),
            (Some(false), false, true, "the call keeping s never reaches the loop"),
            (Some(true), false, true, "s is kept before the loop, which writes only through o"),
            (Some(true), true, false, "s is kept before the loop, which writes through a loaded pointer that may be s"),
        ] {
            let (at, f) = run(early, store_q);
            assert_eq!(at != 2, hoisted, "{why}: load in b{at}\n{}", f.dump());
            if hoisted {
                // a preheader of its own on the loop's entry edge: the zero-trip path skips it
                assert_eq!(at, 5, "{why}\n{}", f.dump());
                assert_eq!(f.blocks[5].term, Term::Jump(2));
                assert!(matches!(f.blocks[1].term, Term::Branch(_, 5, 3)), "{why}\n{}", f.dump());
            }
        }
        // a second run: the loop is entered by its preheader's jump now, and nothing is left
        let (_, mut f) = run(None, false);
        let before = f.blocks.len();
        assert!(!licm(&opts(&[]), &mut f) && f.blocks.len() == before, "a second run finds nothing left");

        // the preheader made for an inner loop joins the outer loop, which hoists from it again:
        // b0 -> b1 (outer: `j < m`) -> b2 (`i = 0; i < n`) -> b3 (inner loop) -> b4 (`j += 1`) -> b1
        let mut f = Func::new("nested".into(), 0);
        let [s, o, n, m, i, j, acc, x, cj, c1, c2] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([s, o, n, m]);
        f.set_rets([Cls::I]);
        for v in [s, o] { f.mark(v, NOALIAS); }
        f.set_deref(s, 16); f.set_deref(o, 8);
        let [b0, b1, b2, b3, b4, b5] = std::array::from_fn(|_| f.block());
        fill(&mut f, b0, vec![Inst::Iconst(j, 0), Inst::Iconst(acc, 0)], Term::Jump(b1));
        fill(&mut f, b1, vec![Inst::ICmp(Cond::Lt, false, cj, j, m)], Term::Branch(cj, b2, b5));
        fill(&mut f, b2, vec![Inst::Iconst(i, 0), Inst::ICmp(Cond::Lt, false, c1, i, n)], Term::Branch(c1, b3, b4));
        fill(
            &mut f,
            b3,
            vec![Inst::Load(Mem::Int(8, false), x, s, 8), Inst::IBin(IOp::Add, T64, acc, acc, x), Inst::Store(Mem::Int(8, false), o, 0, acc), Inst::IBinI(IOp::Add, T64, i, i, 1), Inst::ICmp(Cond::Lt, false, c2, i, n)],
            Term::Branch(c2, b3, b4),
        );
        fill(&mut f, b4, vec![Inst::IBinI(IOp::Add, T64, j, j, 1)], Term::Jump(b1));
        fill(&mut f, b5, vec![], Term::Ret1(acc));
        assert!(licm(&opts(&[]), &mut f));
        f.verify().unwrap();
        assert!(f.blocks.insts(b0 as usize).iter().any(|i| matches!(i, Inst::Load(_, d, ..) if *d == x)), "the load leaves both loops\n{}", f.dump());
        assert!(matches!(f.blocks[b2 as usize].term, Term::Branch(_, 6, 4)) && f.blocks[6].term == Term::Jump(b3), "the inner loop's preheader\n{}", f.dump());
    }

    #[test]
    fn passes_fold_iv_copies_reads_the_counter() {
        // Why: a rotated `for i in a..b` copies its counter k into i in the entry test and again
        // in the latch's copy of it after `k = i + 1`; the body reads i. Two registers and a
        // `mov` every iteration (`add r12, 1; mov rbx, r12; cmp r12, r14`) where LLVM has one.
        // b0: `k = 0; s = 0` -> b1: `i = k; i < n` -> b2 else b3;
        // b2: `s += i; k = i + 1; [more]; i = k; i < n` -> b2 else b3; b3: return s, i.
        // `more` reads i once the counter moved on (the step sinks below it), as a zipped
        // iterator's body does with a step through a temporary, or reads k and then i (it stays).
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum More { No, Late, Temp, Both }
        let build = |more: More| -> Func {
            let mut f = Func::new("ivcopy".into(), 0);
            let [n, k, i, c, c2, s, u] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([n]);
            f.set_rets([Cls::I, Cls::I]);
            let [b0, b1, b2, b3] = std::array::from_fn(|_| f.block());
            fill(&mut f, b0, vec![Inst::Iconst(k, 0), Inst::Iconst(s, 0)], Term::Jump(b1));
            fill(&mut f, b1, vec![Inst::Mov(i, k), Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, b2, b3));
            let mut body = vec![Inst::IBin(IOp::Add, T64, s, s, i)];
            match more {
                More::Temp => body.extend([Inst::IBinI(IOp::Add, T64, u, k, 1), Inst::Mov(k, u)]),
                _ => body.push(Inst::IBinI(IOp::Add, T64, k, i, 1)),
            }
            if more == More::Both { body.push(Inst::IBin(IOp::Add, T64, s, s, k)); }
            if more != More::No { body.push(Inst::IBin(IOp::Add, T64, s, s, i)); }
            body.extend([Inst::Mov(i, k), Inst::ICmp(Cond::Lt, false, c2, i, n)]);
            fill(&mut f, b2, body, Term::Branch(c2, b2, b3));
            fill(&mut f, b3, vec![], Term::Ret2([s, i]));
            f.verify().unwrap();
            f
        };
        // the function's results for n (Iconst, Mov, adds, an unsigned compare, jumps)
        let eval = |f: &Func, n: u64| -> Vec<u64> {
            let mut r = vec![0u64; f.vregs.len()];
            r[f.params[0].vreg.0 as usize] = n;
            let mut b = 0usize;
            loop {
                for i in f.blocks.insts(b) {
                    match *i {
                        Inst::Iconst(d, v) => r[d.0 as usize] = v as u64,
                        Inst::Mov(d, x) => r[d.0 as usize] = r[x.0 as usize],
                        Inst::IBin(IOp::Add, _, d, x, y) => r[d.0 as usize] = r[x.0 as usize].wrapping_add(r[y.0 as usize]),
                        Inst::IBinI(IOp::Add, _, d, x, v) => r[d.0 as usize] = r[x.0 as usize].wrapping_add(v as u64),
                        Inst::ICmp(Cond::Lt, false, d, x, y) => r[d.0 as usize] = (r[x.0 as usize] < r[y.0 as usize]) as u64,
                        ref other => panic!("eval: {other:?}"),
                    }
                }
                match &f.blocks[b].term {
                    Term::Jump(t) => b = *t as usize,
                    Term::Branch(c, t, e) => b = if r[c.0 as usize] != 0 { *t as usize } else { *e as usize },
                    _ if let Some(vs) = f.ops.as_ret(&f.blocks[b].term) => return vs.iter().map(|v| r[v.0 as usize]).collect(),
                    t => panic!("eval: {t:?}"),
                }
            }
        };
        let copies = |f: &Func| f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::Mov(..))).count();
        for more in [More::No, More::Late, More::Temp, More::Both] {
            let orig = build(more);
            let mut f = orig.clone();
            assert_eq!(fold_iv_copies(&mut f), more != More::Both, "{more:?}\n{}", f.dump());
            f.verify().unwrap();
            for n in [0, 1, 2, 7] {
                assert_eq!(eval(&f, n), eval(&orig, n), "{more:?}, n {n}");
            }
            if more == More::Both {
                // i is read after k moved on and was read: the copies stay
                assert_eq!(f.dump(), orig.dump());
            } else {
                assert_eq!(copies(&f), 0, "no copy in the entry test or at the latch\n{}", f.dump());
                assert!(matches!(f.blocks.insts(2)[..], [.., Inst::IBin(IOp::Add, _, _, _, a), Inst::IBinI(IOp::Add, _, d, b, 1), Inst::ICmp(_, _, _, x, _)] if a == b && b == d && x == d), "{more:?}\n{}", f.dump());
            }
        }
    }

    /// `s[i..i + 16]` of a loop's own index is 16 long across the bounds checks in between, unless
    /// the index moves on first or the length's block has another way in.
    #[test]
    fn passes_range_length_of_a_loop_index_is_constant() {
        for (moved, joined, folds) in [(0, false, true), (1, false, false), (2, false, false), (0, true, false)] {
            let mut f = Func::new("len".into(), 0);
            let [n, i, e, c, d, l] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([n]);
            f.set_rets([Cls::I]);
            let [b0, head, check, body, exit] = std::array::from_fn(|_| f.block());
            fill(&mut f, b0, vec![Inst::Iconst(i, 0)], Term::Jump(head));
            fill(&mut f, head, vec![Inst::IBinI(IOp::Add, T64, e, i, 16), Inst::ICmp(Cond::Gt, false, c, e, n)], Term::Branch(c, exit, check));
            let step = Inst::IBinI(IOp::Add, T64, i, i, 1);
            if moved == 2 { f.blocks.at_mut(head as usize).insert(1, step.clone(), 0); }
            fill(&mut f, check, if moved == 1 { vec![step.clone()] } else { vec![] }, if joined { Term::Branch(n, body, head) } else { Term::Jump(body) });
            fill(&mut f, body, vec![Inst::IBin(IOp::Sub, T64, l, e, i), Inst::Store(Mem::Int(8, false), n, 0, l), step], Term::Jump(head));
            if joined { f.blocks[head as usize].term = Term::Branch(c, body, check); }
            fill(&mut f, exit, vec![Inst::Iconst(d, 0)], Term::Ret1(d));
            f.verify().unwrap();
            simplify_core(&opts(&[]), &mut f, None, true, true, 2);
            f.verify().unwrap();
            let subs = f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::IBin(IOp::Sub, ..))).count();
            assert_eq!(subs, !folds as usize, "moved {moved} joined {joined}\n{}", f.dump());
        }
    }

    #[test]
    fn passes_local_cse_and_gvn_pure_consume_ip_summary() {
        // Why: `[p]` read before and after a call that only reads was loaded twice, and two
        // calls of one pure function with the same arguments ran twice. local_cse keeps its
        // loads across a readonly callee and takes a pure callee's call (at most two arguments)
        // as an expression; gvn_pure numbers such calls of any arity over the dominator tree.
        let reload = |sum: Option<IpSummary>, opt: &[&str]| -> bool {
            let mut f = Func::new("reload".into(), 0);
            let (p, v1, t, v2, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([p]);
            f.set_rets([Cls::I]);
            let b0 = f.block();
            let call = f.ops.call(Callee::Fn(6), [p], [t]);
            fill(
                &mut f,
                b0,
                vec![
                    Inst::Load(Mem::Int(8, false), v1, p, 0),
                    call,
                    Inst::Load(Mem::Int(8, false), v2, p, 0),
                    Inst::IBin(IOp::Add, T64, s, v1, v2),
                    Inst::IBin(IOp::Add, T64, s, s, t),
                ],
                Term::Ret1(s),
            );
            f.aux_mut().call_summaries = sum.map(|s| (6, s)).into_iter().collect();
            f.verify().unwrap();
            local_cse(&opts(opt), &mut f);
            f.verify().unwrap();
            f.blocks.insts(0)[2] == Inst::Mov(v2, v1)
        };
        assert!(reload(Some(ip(IP_READONLY)), &[]), "a readonly callee leaves `[p]` as it was: the second load is the first");
        assert!(reload(Some(ip(IP_PURE | IP_READONLY)), &[]), "so does a pure one");
        assert!(!reload(Some(ip(IP_NOUNWIND | IP_WILLRETURN)), &[]), "a callee that may write keeps the second load");
        assert!(!reload(None, &[]), "no summary: any call");
        assert!(!reload(Some(ip(IP_READONLY)), &["-ipsummary"]), "RELAX_OPT=-ipsummary");
        // two calls of slot 7 in one block and nothing else (no branch, no copy: cse_can_change
        // must see the repeated call itself). `args2`: the second call's arguments.
        let twice = |sum: IpSummary, same: bool, invoke: bool| -> bool {
            let mut f = Func::new("twice".into(), 0);
            let (a, b, x1, x2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([a, b]);
            f.set_rets([Cls::I, Cls::I]);
            let b0 = f.block();
            let second = f.ops.call(Callee::Fn(7), if same { vec![a, b] } else { vec![b, a] }, [x2]);
            if invoke {
                let (b1, b2) = (f.block(), f.block());
                let call = f.ops.call(Callee::Fn(7), [a, b], [x1]);
                fill(&mut f, b0, vec![call, second], Term::Invoke(b1, b2));
                fill(&mut f, b1, vec![], Term::Ret2([x1, x2]));
                fill(&mut f, b2, vec![], Term::Resume);
            } else {
                let call1 = f.ops.call(Callee::Fn(7), [a, b], [x1]);
                fill(&mut f, b0, vec![call1, second], Term::Ret2([x1, x2]));
            }
            f.aux_mut().call_summaries = vec![(7, sum)];
            f.verify().unwrap();
            let changed = local_cse(&relax_session::Options::default(), &mut f);
            f.verify().unwrap();
            assert_eq!(changed, calls(&f, b0, 7) == 1);
            f.blocks.insts(0)[1] == Inst::Mov(x2, x1)
        };
        assert!(twice(ip(IP_PURE | IP_READONLY | IP_NOUNWIND), true, false), "the second call of a pure nounwind callee with the same arguments is the first's result");
        assert!(!twice(ip(IP_PURE | IP_READONLY | IP_NOUNWIND), false, false), "other arguments, another value");
        assert!(!twice(ip(IP_PURE | IP_READONLY), true, false), "a pure callee that may unwind keeps both calls");
        assert!(!twice(ip(IP_READONLY | IP_NOUNWIND), true, false), "a readonly callee is no function of its arguments");
        assert!(!twice(ip(IP_PURE | IP_READONLY | IP_NOUNWIND), true, true), "an Invoke's call stays the last instruction of its block");
        // a three-argument call in the entry and again in a block it dominates, its constant
        // argument made anew there (`k2`)
        let dominated = |sum: Option<IpSummary>, k2: i64| -> bool {
            let mut f = Func::new("dominated".into(), 0);
            let (a, b, k1, x1, kk, x2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([a, b]);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            let call = f.ops.call(Callee::Fn(8), [a, b, k1], [x1]);
            fill(&mut f, b0, vec![Inst::Iconst(k1, 42), call], Term::Branch(a, b1, b2));
            let call1 = f.ops.call(Callee::Fn(8), [a, b, kk], [x2]);
            fill(&mut f, b1, vec![Inst::Iconst(kk, k2), call1], Term::Ret1(x2));
            fill(&mut f, b2, vec![], Term::Ret1(x1));
            f.aux_mut().call_summaries = sum.map(|s| (8, s)).into_iter().collect();
            f.verify().unwrap();
            let changed = gvn_pure(&mut f);
            f.verify().unwrap();
            let merged = f.blocks.insts(b1 as usize)[1] == Inst::Mov(x2, x1);
            assert_eq!(changed, merged);
            merged
        };
        let pure = ip(IP_PURE | IP_READONLY | IP_NOUNWIND);
        assert!(dominated(Some(pure), 42), "gvn_pure: the dominated call with equal arguments (the constant by value) is the first's result");
        assert!(!dominated(Some(pure), 43), "another constant, another value");
        assert!(!dominated(Some(pure), -1), "an integer constant is compared whole (no tag bit shared with a vreg)");
        assert!(!dominated(Some(ip(IP_PURE | IP_READONLY)), 42), "a callee that may unwind keeps both calls");
        assert!(!dominated(None, 42), "no summary (RELAX_OPT=-ipsummary leaves none): any call");
    }

    #[test]
    fn copy_propagation_starts_at_the_first_move_in_each_block() {
        for _ in 0..2 {
            let mut f = Func::new("copies".into(), 0);
            let (a, b, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([a]);
            f.set_rets([Cls::I]);
            let (entry, next) = (f.block(), f.block());
            fill(&mut f, entry, vec![Inst::Iconst(b, 5), Inst::Mov(d, b)], Term::Jump(next));
            fill(&mut f, next, vec![Inst::Mov(b, a), Inst::Mov(a, d)], Term::Ret1(b));
            f.verify().unwrap();
            local_copy_prop(&mut f);
            f.verify().unwrap();
            assert_eq!(f.blocks.insts(next as usize)[1], Inst::Mov(a, d));
            assert_eq!(f.blocks[next as usize].term, Term::Ret1(b));
        }
    }

    #[test]
    fn passes_fold_nonnull_and_dce_consume_ip_summary() {
        // Why: `Option<&T>` / `NonNull` returned by a function of another crate was tested for
        // null after every call, and a call of a pure function whose result nobody reads still
        // ran. The callee's summary gives the non-null result and says when the call may go.
        let null_test = |sum: Option<IpSummary>| -> Option<i64> {
            let mut f = Func::new("null_test".into(), 0);
            let (r, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_rets([Cls::I]);
            let b0 = f.block();
            let call = f.ops.call(Callee::Fn(9), [], [r]);
            fill(&mut f, b0, vec![call, Inst::ICmpI(Cond::Eq, false, c, r, 0)], Term::Ret1(c));
            f.aux_mut().call_summaries = sum.map(|s| (9, s)).into_iter().collect();
            f.verify().unwrap();
            let changed = fold_nonnull(&mut f);
            f.verify().unwrap();
            let k = match f.blocks.insts(0)[1] {
                Inst::Iconst(d, k) if d == c => Some(k),
                _ => None,
            };
            assert_eq!(changed, k.is_some());
            k
        };
        assert_eq!(null_test(Some(ip(IP_NONNULL_RET))), Some(0), "`res == 0` of a callee that never returns null is false");
        assert_eq!(null_test(Some(ip(IP_PURE | IP_READONLY))), None, "without the fact the test stays");
        assert_eq!(null_test(None), None, "no summary");
        // an unused call of slot 10 (`rets`: with a result or without), then a used value
        let unused = |sum: Option<IpSummary>, rets: bool, invoke: bool| -> bool {
            let mut f = Func::new("unused".into(), 0);
            let (a, u, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([a]);
            f.set_rets([Cls::I]);
            let b0 = f.block();
            let call = f.ops.call(Callee::Fn(10), [a], if rets { vec![u] } else { vec![] });
            if invoke {
                let (b1, b2) = (f.block(), f.block());
                fill(&mut f, b0, vec![Inst::IBinI(IOp::Add, T64, x, a, 1), call], Term::Invoke(b1, b2));
                fill(&mut f, b1, vec![], Term::Ret1(x));
                fill(&mut f, b2, vec![], Term::Resume);
            } else {
                fill(&mut f, b0, vec![call, Inst::IBinI(IOp::Add, T64, x, a, 1)], Term::Ret1(x));
            }
            f.aux_mut().call_summaries = sum.map(|s| (10, s)).into_iter().collect();
            f.verify().unwrap();
            let changed = dce(&mut f);
            f.verify().unwrap();
            let gone = calls(&f, b0, 10) == 0;
            assert_eq!(changed, gone);
            gone
        };
        let dead = ip(IP_PURE | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN);
        assert!(unused(Some(dead), true, false), "an unused call of a pure callee that neither unwinds nor loops goes");
        assert!(unused(Some(dead), false, false), "also one without a result (no unused definition announces it)");
        assert!(!unused(Some(ip(IP_PURE | IP_READONLY | IP_NOUNWIND)), true, false), "a callee that may not return keeps its call");
        assert!(!unused(Some(ip(IP_PURE | IP_READONLY | IP_WILLRETURN)), true, false), "so does one that may unwind");
        assert!(!unused(Some(ip(IP_READONLY | IP_NOUNWIND | IP_WILLRETURN)), false, false), "and one that is only readonly");
        assert!(!unused(None, true, false), "no summary: any call");
        assert!(!unused(Some(dead), true, true), "an Invoke's call stays");
    }

    #[test]
    fn sin_and_cos_of_one_address_read_twice_pair_unless_memory_may_change_between() {
        // Why: a closure read its captured angle for a cos and again for a sin. The libm call
        // counted as a write, so in the closure's own build the reads stayed two values and the
        // calls two; inlined, the angle was one value and the calls one __sincos_stret, which
        // differs in the last bit: a patchmatch normal changed when its code tiered up (arm64).
        // rustc's LLVM reads the angle once (llvm.sin / llvm.cos write no memory) and pairs the
        // calls; a store or an unknown call between the reads keeps them two values, unpaired. A
        // sin and a cos the program declares itself (`extern "C"`) are calls that may write
        // errno for LLVM: never paired, never read through.
        let (sin, cos, both, other) = (Sym::new(u32::MAX - 20), Sym::new(u32::MAX - 21), Sym::new(u32::MAX - 22), Sym::new(u32::MAX - 23));
        SINCOS.lock().unwrap()[1] = Some((sin.id, cos.id, both));
        let user = |math: bool| CSig { conv: CConv::Host, args: vec![CArg::Scalar(Mem::F64)], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math };
        // the float methods' calls (core's libm: CSig::math)
        let sig = || user(true);
        // the angle at [env + 8] (nested: at [[env + 8]]), read for the cos, `between`, read again at
        // `off2` for the sin: whether the two calls became one. `math`: the calls are the float
        // methods' (else the program's own `extern "C"` sin and cos)
        let paired_as = |between: &dyn Fn(&mut Func, VReg, VReg) -> Vec<Inst>, nested: bool, off2: i32, math: bool| -> bool {
            let mut f = Func::new("sincos_reads".into(), 0);
            let env = f.vreg(Cls::I);
            f.set_params([env]);
            f.set_rets([Cls::F64, Cls::F64]);
            f.block();
            let read = |f: &mut Func, off: i32| -> (Vec<Inst>, VReg) {
                let v = f.vreg(Cls::F64);
                if nested {
                    let q = f.vreg(Cls::I);
                    (vec![Inst::Load(Mem::Int(8, false), q, env, 8), Inst::Load(Mem::F64, v, q, off)], v)
                } else {
                    (vec![Inst::Load(Mem::F64, v, env, off)], v)
                }
            };
            let (mut insts, a) = read(&mut f, 8);
            let (c, s) = (f.vreg(Cls::F64), f.vreg(Cls::F64));
            let sig = f.ops.new_csig(user(math));
            insts.push(f.ops.call(Callee::CHost(cos, sig), [a], [c]));
            insts.extend(between(&mut f, env, c));
            let (second, b) = read(&mut f, off2);
            insts.extend(second);
            insts.push(f.ops.call(Callee::CHost(sin, sig), [b], [s]));
            f.blocks.at_mut(0).set_insts(insts, 0);
            f.blocks[0].term = Term::Ret2([c, s]);
            f.verify().unwrap();
            fuse_sincos(&mut f);
            f.verify().unwrap();
            f.blocks.insts(0).iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Host(h), rets: r, .. }) if h == both && r.len() == 2))
        };
        let paired = |between: &dyn Fn(&mut Func, VReg, VReg) -> Vec<Inst>, nested: bool, off2: i32| paired_as(between, nested, off2, true);
        let nothing = |_: &mut Func, _: VReg, _: VReg| Vec::new();
        // other reads and float work between: memory as it was
        let reads = |f: &mut Func, env: VReg, c: VReg| {
            let (x, y) = (f.vreg(Cls::F64), f.vreg(Cls::F64));
            vec![Inst::Load(Mem::F64, x, env, 16), Inst::FBin(FOp::Mul, true, y, x, c)]
        };
        let store = |_: &mut Func, env: VReg, c: VReg| vec![Inst::Store(Mem::F64, env, 24, c)];
        let call = |f: &mut Func, _: VReg, c: VReg| {
            let t = f.vreg(Cls::F64);
            let sig = f.ops.new_csig(sig());
            vec![f.ops.call(Callee::CHost(other, sig), [c], [t])]
        };
        for nested in [false, true] {
            assert!(paired(&nothing, nested, 8), "one address read twice, nothing between (nested {nested}): one value, paired");
            assert!(paired(&reads, nested, 8), "reads and float work between (nested {nested}): paired");
            assert!(!paired(&store, nested, 8), "a store between (nested {nested}): two values, as LLVM's, unpaired");
            assert!(!paired(&call, nested, 8), "an unknown call between (nested {nested}): two values, unpaired");
            assert!(!paired(&nothing, nested, 16), "two addresses (nested {nested}): unpaired");
            assert!(!paired_as(&nothing, nested, 8, false), "the program's own extern \"C\" sin and cos (nested {nested}): calls, as LLVM keeps them, unpaired");
        }
        // ... nor read through: one between two reads may write (errno, for LLVM)
        let user_call = |f: &mut Func, _: VReg, c: VReg| {
            let t = f.vreg(Cls::F64);
            let sig = f.ops.new_csig(user(false));
            vec![f.ops.call(Callee::CHost(sin, sig), [c], [t])]
        };
        assert!(!paired(&user_call, false, 8), "the program's own sin between the reads: two values, unpaired");
    }

    #[test]
    fn sroa_preserves_memory_bytes_copied_through_a_slot_to_a_part_record() {
        use crate::wasm;
        let mut f = Func::new("record_copy".into(), 0);
        let (input, output, src, record, tag) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([input, output]);
        let (slot, rec) = (f.slot(16, 8), f.slot(16, 16));
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(src, slot), Inst::SlotAddr(record, rec), Inst::Copy(src, input, 16),
            Inst::Load(Mem::Int(1, false), tag, src, 8), Inst::Copy(record, src, 16),
            f.ops.call(Callee::Part(Some(0)), [record], []),
        ], 0);
        f.blocks[0].term = Term::Ret0;
        assert!(sroa_with(&mut f, true), "the two-way group should be tiled");
        f.verify().unwrap();
        let mut b = f.blocks.at_mut(0);
        assert!(!b.insts().iter().any(|i| matches!(i, Inst::Copy(..))), "both memory copies must expand");
        for i in b.insts() {
            if let Inst::Store(_, a, _, v) = i {
                assert_eq!(*a, record, "the tiled stores should target the record");
                assert!(b.insts().iter().any(|i| matches!(i, Inst::Load(_, d, p, _) if d == v && *p == input)),
                    "each stored value must come from an input load");
            }
        }

        // Part calls are native. At its call site, let the wasm interpreter observe the
        // exact bytes the rewritten host passes to the part.
        assert!(matches!(b.insts().last().and_then(|i| f.ops.as_call(i)), Some(CallRef { callee: Callee::Part(Some(0)), .. })));
        *b.insts_mut().last_mut().unwrap() = Inst::Copy(output, record, 16);
        struct NoSymbols;
        impl wasm::Link for NoSymbols {
            fn sym(&self, _: u32) -> u64 { unreachable!() }
            fn host(&self, _: u32) -> wasm::HostBind { unreachable!() }
        }
        let mut module = wasm::Module::new(wasm::Options { stack_size: 1024, heap_pages: 1, ..Default::default() });
        module.add_func(0, &f);
        module.export_func(0, "copy");
        let input = module.place(16, 8);
        let output = module.place(16, 8);
        let bytes: Vec<u8> = (1..=16).collect();
        module.data_at(input, bytes.clone());
        let image = module.finish(&relax_session::Options::default(), &NoSymbols);
        assert!(image.stats.failed.is_empty(), "interpreter fixture failed to lower: {:?}", image.stats.failed);
        let mut vm = wasm_rt::Instance::new(&image.bytes).unwrap();
        vm.call_export("copy", &[input, output]).unwrap();
        assert_eq!(&vm.mem[output as usize..output as usize + 16], bytes, "the part must receive every original byte");
    }

    /// lower.rs's high word of `x as i128 * y as i128`: umulh(x, y) + x * (y >> 63) + (x >> 63) * y
    fn wide_mul_high(signed_shift: bool) -> (Func, VReg, VReg, VReg) {
        let mut f = Func::new("wide_mul_high".into(), 0);
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        let (x, y, sx, sy, h0, c1, c2, h1) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]);
        let hi = f.vreg(Cls::I);
        f.set_params([x, y]);
        f.set_rets([Cls::I]);
        f.block();
        let sh = IntTy { bits: 64, signed: signed_shift };
        f.blocks.at_mut(0).set_insts(vec![
            Inst::IBinI(IOp::Shr, sh, sx, x, 63),
            Inst::IBinI(IOp::Shr, sh, sy, y, 63),
            Inst::IBin(IOp::MulHi, U64, h0, x, y),
            Inst::IBin(IOp::Mul, U64, c1, x, sy),
            Inst::IBin(IOp::Mul, U64, c2, sx, y),
            Inst::IBin(IOp::Add, U64, h1, h0, c1),
            Inst::IBin(IOp::Add, U64, hi, h1, c2),
        ], 0);
        f.blocks[0].term = Term::Ret1(hi);
        (f, x, y, hi)
    }

    #[test]
    fn the_high_word_of_a_sign_extended_product_is_one_signed_mulhi() {
        let (mut f, x, y, hi) = wide_mul_high(true);
        assert!(signed_mulhi(&mut f));
        assert_eq!(f.blocks.insts(0)[6], Inst::IBin(IOp::MulHi, I64, hi, x, y));
        f.verify().unwrap();
        // the identity it rests on (mod 2^64), signs and extremes included
        let vals = [0i64, 1, -1, 2, -2, 0x1234_5678_9abc, -0x7777_0000_1111, i64::MAX, i64::MIN, i64::MIN + 1];
        for &a in &vals {
            for &b in &vals {
                let u = fold_ibin(IOp::MulHi, U64, a, b).unwrap();
                let sum = u.wrapping_add(a.wrapping_mul(b >> 63)).wrapping_add((a >> 63).wrapping_mul(b));
                assert_eq!(sum, fold_ibin(IOp::MulHi, I64, a, b).unwrap(), "{a} {b}");
            }
        }
        // zero-extended high words (u64 as u128) are not signs: left alone
        let (mut g, ..) = wide_mul_high(false);
        let before = g.blocks.insts(0).to_vec();
        assert!(!signed_mulhi(&mut g));
        assert_eq!(g.blocks.insts(0), before);
    }

    /// A rotated three-state loop, the tokenizer's shape: `b1` is the shared latch (`x = y`, end
    /// test), `b2` the header (load, step, first test of the dispatch on `x`). State 0 goes to
    /// 1 on byte 1, 1 to 2 on byte 2, 2 to 0 on byte 0; every other byte stays. Returns
    /// (function, the arms of states 0, 1, 2, the blocks that stay in them, the transitions).
    fn state_loop() -> (Func, [u32; 3], [u32; 3], [u32; 3]) {
        let mut f = Func::new("states".into(), 0);
        let (end, x, y, p, ch, done) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([end]);
        f.set_rets([Cls::I, Cls::I]);
        let blocks: Vec<u32> = (0..14).map(|_| f.block()).collect();
        let [entry, latch, header, test1, exit] = [blocks[0], blocks[1], blocks[2], blocks[3], blocks[4]];
        let arms = [blocks[5], blocks[6], blocks[7]];
        let stays = [blocks[8], blocks[9], blocks[10]];
        let leaves = [blocks[11], blocks[12], blocks[13]];
        let put = |f: &mut Func, b: u32, insts: Vec<Inst>, term: Term| {
            let mut b = f.blocks.at_mut(b as usize);
            b.set_insts(insts, 0);
            b.term = term;
        };
        let c = f.vreg(Cls::I);
        put(&mut f, entry, vec![Inst::Iconst(x, 0), Inst::Iconst(p, 0), Inst::ICmp(Cond::Eq, false, c, p, end)], Term::Branch(c, exit, header));
        put(&mut f, latch, vec![Inst::Mov(x, y), Inst::ICmp(Cond::Eq, false, done, p, end)], Term::Branch(done, exit, header));
        let (d0, d1) = (f.vreg(Cls::I), f.vreg(Cls::I));
        put(&mut f, header, vec![Inst::Load(Mem::Int(1, false), ch, p, 0), Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, p, p, 1), Inst::ICmpI(Cond::Eq, false, d0, x, 0)], Term::Branch(d0, arms[0], test1));
        put(&mut f, test1, vec![Inst::ICmpI(Cond::Eq, false, d1, x, 1)], Term::Branch(d1, arms[1], arms[2]));
        put(&mut f, exit, vec![], Term::Ret2([x, p]));
        for k in 0..3 {
            let e = f.vreg(Cls::I);
            let leaving = [1, 2, 0][k];
            put(&mut f, arms[k], vec![Inst::ICmpI(Cond::Eq, false, e, ch, leaving)], Term::Branch(e, leaves[k], stays[k]));
            put(&mut f, stays[k], vec![Inst::Iconst(y, k as i64)], Term::Jump(latch));
            put(&mut f, leaves[k], vec![Inst::Iconst(y, leaving)], Term::Jump(latch));
        }
        f.verify().unwrap();
        (f, arms, stays, leaves)
    }

    /// Runs `state_loop`'s instructions over `input`.
    fn run_states(f: &Func, input: &[u8]) -> Vec<i64> {
        let mut r = vec![0i64; f.vregs.len()];
        r[f.params[0].vreg.0 as usize] = input.len() as i64;
        let (mut b, mut steps) = (0usize, 0);
        loop {
            for i in f.blocks.insts(b) {
                let (d, v) = match *i {
                    Inst::Iconst(d, k) => (d, k),
                    Inst::Mov(d, a) => (d, r[a.0 as usize]),
                    Inst::IBinI(IOp::Add, _, d, a, k) => (d, r[a.0 as usize] + k),
                    Inst::ICmpI(c, sg, d, a, k) => (d, cmp_i(c, sg, r[a.0 as usize], k) as i64),
                    Inst::ICmp(c, sg, d, a, o) => (d, cmp_i(c, sg, r[a.0 as usize], r[o.0 as usize]) as i64),
                    Inst::Load(_, d, a, _) => (d, input[r[a.0 as usize] as usize] as i64),
                    ref other => panic!("not in the test's loop: {other:?}"),
                };
                r[d.0 as usize] = v;
            }
            b = match f.blocks[b].term {
                Term::Jump(t) => t,
                Term::Branch(c, t, e) => if r[c.0 as usize] != 0 { t } else { e },
                _ if let Some(vs) = f.ops.as_ret(&f.blocks[b].term) => return vs.iter().map(|v| r[v.0 as usize]).collect(),
                ref other => panic!("not in the test's loop: {other:?}"),
            } as usize;
            steps += 1;
            assert!(steps < 1000, "the loop ends");
        }
    }

    #[test]
    fn a_state_that_loops_on_itself_goes_back_to_its_arm_past_the_dispatch() {
        // Why: a tokenizer's `st = Line` ran the latch, the header and the whole dispatch
        // before reaching the line comment's arm again (match_tokens, 2.2x rustc).
        let (before, arms, stays, leaves) = state_loop();
        assert!(is_reducible(&before));
        let mut f = before.clone();
        for b in stays.iter().chain(&leaves) {
            f.blocks.set_count(*b as usize, 10.0);
        }
        f.blocks.set_count(1, 60.0);
        assert!(specialize_state_self_loops(&mut f));
        f.verify().unwrap();
        assert!(is_reducible(&f), "{}", f.dump());
        // every input of up to 6 bytes: each state at the end of input, each transition
        let mut input = Vec::new();
        for len in 0..=6u32 {
            for n in 0..4u32.pow(len) {
                input.clear();
                input.extend((0..len).map(|k| (n / 4u32.pow(k) % 4) as u8));
                assert_eq!(run_states(&before, &input), run_states(&f, &input), "state and position at the end of {input:?}\n{}", f.dump());
            }
        }
        // blocks are renumbered by the layout: found by what they hold
        let find = |inst: &Inst| f.blocks.iter().position(|b| b.insts.contains(inst)).unwrap() as u32;
        let dom = crate::dom::Dom::new(&f);
        let jump = |b: u32| match f.blocks[b as usize].term {
            Term::Jump(t) => t,
            ref other => panic!("block {b} ends in {other:?}"),
        };
        let writes_state = |b: BlockRef| b.insts.iter().any(|i| matches!(i, Inst::Mov(..)));
        // the latch: the end test `p == end`
        let latch_of = |b: BlockRef| b.insts.iter().any(|i| matches!(i, Inst::ICmp(..)));
        let original = (0..f.blocks.len() as u32).find(|&b| writes_state(f.blocks.at(b as usize)) && f.blocks.count(b as usize) == 30.0).expect("the shared latch keeps the other edges' count");
        for k in 0..3 {
            let arm = find(&before.blocks.insts(arms[k] as usize)[0]);
            let y = before.blocks.insts(stays[k] as usize)[0].clone();
            let (mut own, mut other) = (0, 0);
            for (b, blk) in f.blocks.iter().enumerate() {
                if blk.insts != [y.clone()] {
                    continue;
                }
                let to = jump(b as u32);
                if dom.before((arm, 0), (b as u32, 0)) {
                    // the arm's own stay: the latch's copy, the header's copy, the arm
                    own += 1;
                    assert_ne!(to, original, "state {k}: its stay takes a copy");
                    let copy = f.blocks.at(to as usize);
                    assert!(latch_of(copy) && copy.count() == 10.0, "state {k}: the latch's copy runs as often as the stay");
                    // states 0 and 1 are reached by their own test taken: the copy's `x = y`
                    // writes what x holds. State 2 is the dispatch's default arm: nothing proves it
                    assert_eq!(writes_state(copy), k == 2, "state {k}: the latch copy's write of the state");
                    let Term::Branch(_, exit, head) = copy.term else { panic!("state {k}: the copy keeps the end test") };
                    assert!(matches!(f.blocks[exit as usize].term, any_ret!()), "state {k}: the copy's exit is the loop's, with x = y done");
                    assert_eq!(jump(head), arm, "state {k}: the header's copy jumps to the arm, no dispatch");
                } else {
                    other += 1;
                    assert_eq!(to, original, "state {k}: another state's edge to it keeps the dispatch");
                }
            }
            assert_eq!((own, other), (1, 1), "state {k}: one stay in the arm, one transition into it from another");
        }
        // an arm that writes the state keeps the copy's write
        let (mut rewritten, _, stays, _) = state_loop();
        let (x, junk) = (VReg(1), VReg(5));
        rewritten.blocks.at_mut(stays[0] as usize).insert(0, Inst::Mov(x, junk), 0);
        assert!(specialize_state_self_loops(&mut rewritten));
        let copies = rewritten.blocks.iter().filter(|b| b.insts.iter().any(|i| matches!(i, Inst::ICmp(..))) && matches!(b.term, Term::Branch(..)));
        // (the entry block has the end test too, after its constants)
        assert_eq!(copies.filter(|b| !b.insts.iter().any(|i| matches!(i, Inst::Mov(..) | Inst::Iconst(..)))).count(), 1, "state 1's copy alone drops the write:\n{}", rewritten.dump());
        // a header that may not be copied: nothing changes
        let (mut fenced, ..) = state_loop();
        fenced.blocks.at_mut(2).insert(0, Inst::Fence(AtomOrd::SeqCst, false), 0);
        assert!(!specialize_state_self_loops(&mut fenced), "a fence in the header: left alone");
    }

    #[test]
    fn a_value_shared_with_an_unmarked_twin_loses_its_nonnull_mark() {
        // Why: a loop read one word as `&u8` in one arm and as `*const u8` in the other. LICM
        // lifted both reads, CSE made the raw one a copy of the typed one, and its null test
        // folded: a null raw pointer read as non-null. The same holds for `p.add(n)` next to
        // `p.wrapping_add(n)`.
        let u64_ = IntTy { bits: 64, signed: false };
        for load in [true, false] {
            for twin_marked in [false, true] {
                let mut f = Func::new("twins".into(), 0);
                let (p, n, a, b, null) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                f.set_params([p, n]);
                f.set_rets([Cls::I, Cls::I]);
                f.block();
                let made = |d: VReg| if load { Inst::Load(Mem::Int(8, false), d, p, 0) } else { Inst::IBin(IOp::Add, u64_, d, p, n) };
                f.blocks.at_mut(0).set_insts(vec![made(a), made(b), Inst::ICmpI(Cond::Eq, false, null, b, 0)], 0);
                f.blocks[0].term = Term::Ret2([a, null]);
                // (a reference parameter: the offsets' base)
                for v in [p, a] { f.mark(v, NONNULL); }
                if twin_marked { f.mark(b, NONNULL); }
                assert!(local_cse(&relax_session::Options::default(), &mut f), "load {load}: the twin is shared");
                assert!(f.blocks.insts(0).contains(&Inst::Mov(b, a)), "load {load}:\n{}", f.dump());
                assert_eq!(f.has(a, NONNULL), twin_marked, "load {load}: the mark stands only with both");
                fold_nonnull(&mut f);
                assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::ICmpI(..))), !twin_marked, "load {load}, twin marked {twin_marked}: the null test\n{}", f.dump());
            }
        }
    }

    #[test]
    fn a_cycle_with_two_entries_is_not_reducible() {
        let mut f = Func::new("two_entries".into(), 0);
        let c = f.vreg(Cls::I);
        f.set_params([c]);
        for _ in 0..4 {
            f.block();
        }
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].term = Term::Jump(2);
        f.blocks[2].term = Term::Branch(c, 1, 3);
        f.blocks[3].term = Term::Ret0;
        assert!(!is_reducible(&f));
        f.blocks[0].term = Term::Jump(1);
        assert!(is_reducible(&f), "one entry: a natural loop");
    }

    /// A bounds check in a loop of a function with cleanups: its panic call is an invoke (it
    /// unwinds into the landing pad), so the panic block ends in Invoke, not Unreachable.
    /// b0 -> b1 (i < n?) -> b2 (check: panic b4 | ok b3) -> b3 (i += 1) -> b1; b4 calls the
    /// panic with the location's address, b5 Unreachable, b6 the pad (Resume), b7 returns.
    fn loop_with_invoked_panic() -> (Func, VReg) {
        let mut f = Func::new("bounds".into(), 0);
        let v: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
        let (n, len, i, c, ok, loc) = (v[0], v[1], v[2], v[3], v[4], v[5]);
        f.set_params([n, len]);
        for _ in 0..8 {
            f.block();
        }
        let b = &mut f.blocks;
        b.at_mut(0).set_insts(vec![Inst::Iconst(i, 0)], 0);
        b[0].term = Term::Jump(1);
        b.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Lt, false, c, i, n)], 0);
        b[1].term = Term::Branch(c, 2, 7);
        b.at_mut(2).set_insts(vec![Inst::Addr(loc, Sym::new(5)), Inst::ICmp(Cond::Ge, false, ok, i, len)], 0);
        b[2].term = Term::Branch(ok, 4, 3);
        b.at_mut(3).set_insts(vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], 0);
        b[3].term = Term::Jump(1);
        b.at_mut(4).set_insts(vec![f.ops.call(Callee::Fn(9), [i, len, loc], [])], 0);
        b[4].term = Term::Invoke(5, 6);
        b[5].term = Term::Unreachable;
        b[6].term = Term::Resume;
        b[7].term = Term::Ret0;
        (f, loc)
    }

    #[test]
    fn an_invoked_panic_is_a_cold_path() {
        let (f, loc) = loop_with_invoked_panic();
        f.verify().unwrap();
        let reach = reachable(&f);
        let cold = crate::dom::cold_blocks(&f, &reach);
        assert_eq!(cold, vec![false, false, false, false, true, true, true, false]);
        // the location's address moves out of the loop's check into the panic block
        let mut g = f.clone();
        sink_consts(&mut g);
        assert!(!g.blocks.insts(2).iter().any(|x| matches!(x, Inst::Addr(..))));
        assert_eq!(g.blocks.insts(4)[0], Inst::Addr(loc, Sym::new(5)));
        g.verify().unwrap();
        // layout: the check falls through to the loop's next step, the panic path goes last
        let order = relayout_order(&mut g);
        let at = |b: u32| order.iter().position(|x| *x == b).unwrap();
        assert!(at(3) == at(2) + 1, "{order:?}");
        assert!([4, 5, 6].iter().all(|&p| at(p) > at(7)), "{order:?}");
    }

    #[derive(Clone, Copy, PartialEq)]
    enum LicmCase {
        /// the loop stores through another pointer only
        OtherStore,
        /// the loop stores through the noalias param
        ParamStore,
        /// the param goes to a call in front of the loop, and the loop calls a writer
        Captured,
        /// the loop's only entry is a switch case
        SwitchEntry,
    }

    /// `fn(p: &mut S (noalias, 16 bytes), q, n, sel)`: `i = 0; [call(p)]; while i < n { x = p.8;
    /// <store or call>; i += 1 }`, entered by a jump or a switch. The LICM remarks of one build:
    /// (position, reason, blocker, loop). Positions: load 0x11, the loop's write 0x12, the call
    /// in front 0x13, the loop's head 0x14.
    fn licm_remarks_of(case: LicmCase) -> Vec<(u64, crate::remark::LicmReason, u64, u64)> {
        let mut f = Func::new("licm_remarks".into(), 0);
        let [p, q, n, sel, i, c, x, one] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, q, n, sel]);
        f.set_rets([Cls::I]);
        f.mark(p, NOALIAS);
        f.set_deref(p, 16);
        let [b0, b1, b2, b3] = std::array::from_fn(|_| f.block());
        let put = |f: &mut Func, b: u32, v: Vec<(Inst, u64)>, term: Term| {
            let (insts, pos): (Vec<Inst>, Vec<u64>) = v.into_iter().unzip();
            f.blocks.at_mut(b as usize).replace(&insts, &pos);
            f.blocks[b as usize].term = term;
        };
        let mut entry = vec![(Inst::Iconst(i, 0), 0x10)];
        if case == LicmCase::Captured {
            entry.push((f.ops.call(Callee::Fn(7), [p], []), 0x13));
        }
        let into = if case == LicmCase::SwitchEntry { Term::Switch(sel, f.ops.new_switch(SwitchTable::new(0, vec![b1], b3))) } else { Term::Jump(b1) };
        let write = match case {
            LicmCase::ParamStore => Inst::Store(Mem::Int(8, false), p, 0, i),
            LicmCase::Captured => f.ops.call(Callee::Fn(8), [q], []),
            _ => Inst::Store(Mem::Int(8, false), q, 0, x),
        };
        put(&mut f, b0, entry, into);
        put(&mut f, b1, vec![(Inst::ICmp(Cond::Lt, false, c, i, n), 0x14)], Term::Branch(c, b2, b3));
        put(&mut f, b2, vec![(Inst::Load(Mem::Int(8, false), x, p, 8), 0x11), (write, 0x12), (Inst::Iconst(one, 1), 0x15), (Inst::IBin(IOp::Add, T64, i, i, one), 0x15)], Term::Jump(b1));
        put(&mut f, b3, vec![], Term::Ret1(i));
        f.verify().unwrap();
        let rk = crate::remark::begin();
        licm(&opts(&[]), &mut f);
        f.verify().unwrap();
        crate::remark::take(rk).licm.iter().map(|r| (r.pos, r.reason, r.blocker_pos, r.loop_pos)).collect()
    }

    /// makepad inspect `remarks`: LICM names each load it hoists and, for a load whose address the
    /// loop does not change but that stays, the gate that kept it and the instruction that did.
    #[test]
    fn licm_remarks_name_hoists_and_their_blockers() {
        use crate::remark::LicmReason as R;
        assert_eq!(licm_remarks_of(LicmCase::OtherStore), [(0x11, R::Hoisted, 0, 0x14)]);
        assert_eq!(licm_remarks_of(LicmCase::ParamStore), [(0x11, R::NoaliasClobbered, 0x12, 0x14)]);
        assert_eq!(licm_remarks_of(LicmCase::Captured), [(0x11, R::ParamCaptured, 0x13, 0x14)]);
        assert_eq!(licm_remarks_of(LicmCase::SwitchEntry), [(0x14, R::NoPreheader, 0, 0x14)]);
    }

    /// A body `simplify_core_mut` leaves alone is `Unchanged`; every report holds for the analyses
    /// cached before the call, and the body is `simplify_core`'s.
    #[test]
    fn simplify_core_mut_reports_what_changed() {
        let o = opts(&[]);
        let m = Mem::Int(8, false);
        let run = |mut f: Func| {
            let mut plain = f.clone();
            simplify_core(&o, &mut plain, None, true, true, 2);
            let mut fa = FuncAnalysis::new();
            let warm = |fa: &mut FuncAnalysis, f: &Func| {
                fa.dom_header_loops(f);
                fa.natural_loops(f);
                fa.block_shape(f);
                fa.ndef(f);
                fa.slot_scan(f);
            };
            warm(&mut fa, &f);
            let r = simplify_core_mut(&o, &mut f, None, true, true, 2);
            assert_eq!(f.dump(), plain.dump());
            fa.apply(r);
            fa.verify_against(&f, "simplify_core_mut").unwrap();
            // a second call on the settled body has nothing left to do
            warm(&mut fa, &f);
            assert_eq!(simplify_core_mut(&o, &mut f, None, true, true, 2), PassMut::Unchanged, "{}", f.dump());
            assert_eq!(f.dump(), plain.dump());
            r
        };
        // entry: load, branch; two arms that both do something
        let shape = |entry: &dyn Fn(&mut Func, [VReg; 4]) -> (Vec<Inst>, VReg)| {
            let mut f = Func::new("report".into(), 0);
            let r: [VReg; 4] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([r[0], r[1]]);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            let (insts, c) = entry(&mut f, r);
            fill(&mut f, b0, insts, Term::Branch(c, b1, b2));
            let call = f.ops.call(Callee::Fn(7), [r[0]], []);
            fill(&mut f, b1, vec![Inst::Store(m, r[0], 0, r[1]), call], Term::Ret1(r[1]));
            let call1 = f.ops.call(Callee::Fn(8), [r[1]], []);
            fill(&mut f, b2, vec![call1], Term::Ret1(r[0]));
            f.verify().unwrap();
            f
        };
        assert_eq!(run(shape(&|_, [p, _, c, _]| (vec![Inst::Load(m, c, p, 0)], c))), PassMut::Unchanged);
        // only the branch's operand and a dead copy
        assert_eq!(run(shape(&|_, [p, _, c, d]| (vec![Inst::Load(m, c, p, 0), Inst::Mov(d, c)], d))), PassMut::InstsOnly);
        // an edge past an empty block, which alone does not ask for another round
        let mut past = shape(&|_, [p, _, c, _]| (vec![Inst::Load(m, c, p, 0)], c));
        let b = past.block();
        past.blocks[b as usize].term = Term::Jump(2);
        // (a second way into it, or the blocks merge)
        let tail = past.block();
        past.blocks[tail as usize].term = Term::Branch(VReg(1), b, 1);
        past.blocks[0].term = Term::Branch(VReg(2), tail, b);
        assert_eq!(run(past), PassMut::Cfg);
        // a branch on a constant
        assert_eq!(run(shape(&|_, [_, _, c, _]| (vec![Inst::Iconst(c, 1)], c))), PassMut::Cfg);
        // only a return's operand, renamed by copy propagation in the copy's own block or by CSE
        // in a block below it (the other arm sets the same register, so the copy stays)
        for copy_above in [false, true] {
            let mut f = Func::new("report_ret".into(), 0);
            let [p0, p1, v2] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p0, p1]);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            let copy = vec![Inst::Mov(v2, p1)];
            let (above, arm) = if copy_above { (copy, vec![]) } else { (vec![], copy) };
            fill(&mut f, b0, above, Term::Branch(p0, b1, b2));
            fill(&mut f, b1, arm, Term::Ret1(v2));
            fill(&mut f, b2, vec![Inst::Load(m, v2, p0, 0)], Term::Ret1(v2));
            f.verify().unwrap();
            assert_eq!(run(f), PassMut::InstsOnly, "copy_above {copy_above}");
        }
    }

    /// Copies placed in one pass land where inserting them one after the other put them.
    #[test]
    fn insert_copies_matches_single_inserts() {
        let inst = |k: i64| Inst::Iconst(VReg(0), k);
        for places in [&[4u32][..], &[0], &[9, 5, 1], &[9, 8, 7], &[3, 3, 3], &[9, 9, 4, 4, 4, 0, 0], &[9, 8, 7, 6, 5, 4, 3, 2, 1, 0]] {
            let mut want = BlockBuf { insts: (0..10).map(inst).collect(), pos: (100..110).collect(), term: Term::Unreachable, term_pos: 0, count: -1.0 };
            let mut got = InstSlab::from(vec![want.clone()]);
            let copies: Vec<(usize, u32, Inst)> = places.iter().enumerate().map(|(k, &ii)| (0, ii, inst(50 + k as i64))).collect();
            insert_copies(got.at_mut(0), &copies);
            for (_, ii, copy) in copies {
                let at = ii as usize;
                want.insts.insert(at + 1, copy);
                want.pos.insert(at + 1, want.pos[at]);
            }
            assert_eq!((got.insts(0), got.pos(0).to_vec()), (&want.insts[..], want.pos), "{places:?}");
        }
    }

    /// Forwarding a non-null or ranged load into an unmarked raw load drops the mark so
    /// fold_nonnull and range narrowing do not prove the raw load non-null or bounded.
    #[test]
    fn block_masks_hold_every_feature_of_the_body() {
        type M = FuncFeatureMask;
        let u32_ = IntTy { bits: 32, signed: false };
        for (class, i, feature) in [
            (Cls::I, Inst::SlotAddr(VReg(1), 0), M::HAS_SLOTS),
            (Cls::I, Inst::Copy(VReg(0), VReg(0), 8), M::HAS_SLOT_COPY),
            (Cls::I, Inst::CallFn(0, 0, 1, [VReg(0); 4]), M::HAS_CALL),
            (Cls::I, Inst::Store(Mem::Int(1, false), VReg(0), 0, VReg(0)), M::HAS_BYTE_STORE),
            (Cls::I, Inst::Load(Mem::Int(4, false), VReg(1), VReg(0), 0), M::HAS_NARROW_LOAD),
            (Cls::I, Inst::Store(Mem::F64, VReg(0), 0, VReg(0)), M::HAS_FLOAT),
            (Cls::F64, Inst::Fconst(VReg(1), 0, true), M::HAS_FLOAT),
            (Cls::I, Inst::IBinI(IOp::Add, u32_, VReg(1), VReg(0), 1), 0),
        ] {
            let mut f = Func::new("f".into(), 0);
            let (p, d) = (f.vreg(Cls::I), f.vreg(class));
            f.params.push(p.into());
            f.slot(8, 8);
            f.block();
            f.blocks.at_mut(0).push(i, 0);
            let (scan, masks) = (M::scan(&f), M::conservative(&f));
            assert_eq!(scan.0, feature, "{i:?}");
            assert_eq!(masks.0, feature | M::HAS_MULTI_DEF, "{i:?}");
            // an instruction that is gone may still count for the masks, never for `scan`
            f.blocks.at_mut(0).clear();
            f.blocks.at_mut(0).push(Inst::Iconst(p, 0), 0);
            assert_eq!(M::scan(&f).0 & !M::HAS_MULTI_DEF & !M::HAS_FLOAT, 0, "{i:?} {d:?}");
        }
    }

    #[test]
    fn forward_loads_intersects_nonnull_and_ranged_marks() {
        let mut f = Func::new("forward_nonnull".into(), 0);
        let [p, cond, s, d, cmp] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, cond]);
        f.set_rets([Cls::I]);
        f.mark(s, NONNULL);
        f.add_range(s, 8, 1, 10);
        let (b0, b1, b2) = (f.block(), f.block(), f.block());
        f.blocks.at_mut(b0 as usize).set_insts(vec![Inst::Load(Mem::Int(8, false), s, p, 0)], 1);
        f.blocks[b0 as usize].term = Term::Branch(cond, b1, b2);
        f.blocks.at_mut(b1 as usize).set_insts(vec![], 0);
        f.blocks[b1 as usize].term = Term::Ret1(s);
        f.blocks.at_mut(b2 as usize).replace(&vec![
            Inst::Load(Mem::Int(8, false), d, p, 0),
            Inst::ICmpI(Cond::Eq, false, cmp, d, 0),
        ], &vec![2, 3]);
        f.blocks[b2 as usize].term = Term::Ret1(cmp);
        f.verify().unwrap();
        assert!(forward_loads(&opts(&[]), &mut f));
        assert!(!f.has(s, NONNULL), "forwarding into unmarked load must drop source nonnull mark");
        assert!(f.aux().ranged.iter().all(|r| r.0 != s), "forwarding into unmarked load must drop source range mark");
        assert!(!fold_nonnull(&mut f), "raw null check must not fold to false after forwarding");
        f.verify().unwrap();
    }

    #[test]
    fn fnaddr_sentinel_id_stays_indirect() {
        let mut f = Func::new("fnaddr_sentinel".into(), 0);
        let [x, g, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        f.set_rets([Cls::I]);
        let b0 = f.block();
        let call = f.ops.call(Callee::Indirect(g), [x], [d]);
        f.blocks.at_mut(b0 as usize).set_insts(vec![Inst::FnAddr(g, u32::MAX), call], 1);
        f.blocks[b0 as usize].term = Term::Ret1(d);
        simplify_core(&relax_session::Options::default(), &mut f, None, true, false, 4);
        assert!(matches!(f.ops.as_call(&f.blocks.insts(0)[1]).map(|c| c.callee), Some(Callee::Indirect(v)) if v == g));
        assert_eq!(f.used_features & IrFeature::DevirtIc.bit(), 0);
    }

    /// A 32-bit sum wraps where an address does not: `0xffff_0000 + 0x2_0000` is `0x1_0000`, never the
    /// offset `0x2_0000` past `0xffff_0000`. The same for the address of a symbol.
    #[test]
    fn narrow_sums_are_no_address_offsets() {
        let word = Mem::Int(8, false);
        let mut web = opts(&[]);
        web.check_target = relax_session::options::CheckTarget::Web(relax_session::options::PtrWidth::W32);
        let host = opts(&[]);
        for (t, wasm32, folds) in [(U32, false, false), (I32, false, false), (U64, false, true), (I64, false, true), (U32, true, false), (I32, true, false)] {
            for (by_reg, dce_only) in [(false, false), (true, false), (false, true), (true, true)] {
                if wasm32 && dce_only { continue; }
                let mut f = Func::new("narrow_sum".into(), 0);
                let [x, k, p, d, s, q, n, z] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([x]);
                f.set_rets([Cls::I, Cls::I, Cls::I, Cls::I]);
                let b = f.block();
                let sum = |d, x| if by_reg { Inst::IBin(IOp::Add, t, d, x, k) } else { Inst::IBinI(IOp::Add, t, d, x, 0x2_0000) };
                let sym = Sym { id: 5, off: 0 };
                let ret = f.ops.ret([d, q, n, z]);
                fill(&mut f, b, vec![Inst::Iconst(k, 0x2_0000), sum(p, x), Inst::Load(word, d, p, 0), Inst::Store(word, p, 8, d),
                    Inst::Addr(s, sym), sum(q, s), Inst::Conv(Conv::IntToInt(t), n, s), Inst::IBinI(IOp::Add, t, z, s, 0)], ret);
                f.verify().unwrap();
                if dce_only { simplify_fold_dce(&mut f, None, true); } else { simplify(if wasm32 { &web } else { &host }, &mut f, None, true, true); }
                f.verify().unwrap();
                let has = |i: Inst| f.blocks.insts(0).contains(&i);
                let at = if folds { (x, 0x2_0000) } else { (p, 0) };
                assert!(has(Inst::Load(word, d, at.0, at.1)) && has(Inst::Store(word, at.0, at.1 + 8, d)), "{t:?} {wasm32}\n{}", f.dump());
                assert_eq!(has(Inst::Addr(q, sym.plus(0x2_0000))), folds, "{t:?} {wasm32}\n{}", f.dump());
                assert_eq!(has(Inst::Conv(Conv::IntToInt(t), n, s)), !folds, "{t:?} {wasm32}\n{}", f.dump());
                if !folds {
                    assert!(!has(Inst::Mov(z, s)), "narrow Add(sym, 0) must not drop truncation: {t:?} {wasm32}\n{}", f.dump());
                }
            }
        }
    }

    /// A body that writes the floating-point control register keeps the float operations it decides:
    /// with denormals flushed, `f32::from_bits(1) * 1.0` is 0.
    #[test]
    fn float_folds_need_the_default_fp_env() {
        for w in [false, true] {
            let bits = |x: f64| if w { x.to_bits() } else { (x as f32).to_bits() as u64 };
            // the operation, its constant, and whether the constant is its first operand
            let identities = [(FOp::Mul, 1.0, false), (FOp::Mul, 1.0, true), (FOp::Div, 1.0, false), (FOp::Sub, 0.0, false), (FOp::Add, -0.0, false), (FOp::Add, -0.0, true)];
            for (op, k, first) in identities {
                for env in [None, Some(false), Some(true)] {
                    let mut f = Func::new("identity".into(), 0);
                    let cls = if w { Cls::F64 } else { Cls::F32 };
                    let (x, c, d, e) = (f.vreg(cls), f.vreg(cls), f.vreg(cls), f.vreg(Cls::I));
                    f.set_params([x, e]);
                    f.set_rets([cls]);
                    let b = f.block();
                    let g = f.vreg(Cls::I);
                    let mut insts: Vec<Inst> = env.map(|write| Inst::FpEnv(write, if write { e } else { g })).into_iter().collect();
                    insts.extend([Inst::Fconst(c, bits(k), w), if first { Inst::FBin(op, w, d, c, x) } else { Inst::FBin(op, w, d, x, c) }]);
                    fill(&mut f, b, insts, Term::Ret1(d));
                    f.verify().unwrap();
                    simplify(&opts(&[]), &mut f, None, true, true);
                    assert_eq!(any_inst(&f, |i| matches!(i, Inst::FBin(..))), env == Some(true), "{op:?} {env:?}\n{}", f.dump());
                }
            }
            // constants: everything the register decides stays, signs and bit casts fold
            for (env, dce_only) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut f = Func::new("constants".into(), 0);
                let cls = if w { Cls::F64 } else { Cls::F32 };
                let e = f.vreg(Cls::I);
                let [x, y, sum, root, neg] = std::array::from_fn(|_| f.vreg(cls));
                let (lt, raw, int, f2i) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                let (conv, wide) = (f.vreg(cls), f.vreg(if w { Cls::F32 } else { Cls::F64 }));
                f.set_params([e]);
                f.set_rets([cls, cls, cls, Cls::I, Cls::I, Cls::I, cls, if w { Cls::F32 } else { Cls::F64 }]);
                let b = f.block();
                let mut insts = if env { vec![Inst::FpEnv(true, e)] } else { Vec::new() };
                insts.extend([Inst::Fconst(x, 1, w), Inst::Fconst(y, bits(3.0), w), Inst::Iconst(int, i64::MAX),
                    Inst::FBin(FOp::Div, w, sum, x, y), Inst::FUnary(FUn::Sqrt, w, root, y), Inst::FCmp(Cond::Lt, w, lt, x, y),
                    Inst::Conv(Conv::IntToF(I64, w), conv, int), Inst::Conv(Conv::FToInt(w, I32), f2i, y),
                    Inst::Conv(if w { Conv::F64ToF32 } else { Conv::F32ToF64 }, wide, x),
                    Inst::FUnary(FUn::Neg, w, neg, x), Inst::Conv(Conv::FToBits(w), raw, x)]);
                let ret = f.ops.ret([sum, root, neg, lt, raw, f2i, conv, wide]);
                fill(&mut f, b, insts, ret);
                f.verify().unwrap();
                if dce_only { simplify_fold_dce(&mut f, None, true); } else { simplify(&opts(&[]), &mut f, None, true, true); }
                let count = |p: fn(&Inst) -> bool| f.blocks.insts(0).iter().filter(|i| p(i)).count();
                assert_eq!(count(reads_fp_env), if env { 6 } else { 0 }, "{}", f.dump());
                assert_eq!(count(|i| matches!(i, Inst::FUnary(FUn::Neg, ..) | Inst::Conv(Conv::FToBits(_), ..))), 0, "{}", f.dump());
            }
            // x / 2^k: the reciprocal of a large 2^k is a denormal
            for env in [false, true] {
                let mut f = Func::new("reciprocal".into(), 0);
                let cls = if w { Cls::F64 } else { Cls::F32 };
                let (e, x, c, d) = (f.vreg(Cls::I), f.vreg(cls), f.vreg(cls), f.vreg(cls));
                f.set_params([e, x]);
                f.set_rets([cls]);
                let b = f.block();
                let mut insts = if env { vec![Inst::FpEnv(true, e)] } else { Vec::new() };
                insts.extend([Inst::Fconst(c, if w { 2f64.powi(1023).to_bits() } else { 2f32.powi(127).to_bits() as u64 }, w), Inst::FBin(FOp::Div, w, d, x, c)]);
                fill(&mut f, b, insts, Term::Ret1(d));
                assert_eq!(recip_pow2_div(&mut f), !env, "{}", f.dump());
            }
        }
        // feq_def must not sink FCmp past FpEnv(true, _), and CSE/GVN must not reuse FP ops across it
        {
            let mut f = Func::new("fp_env_barrier".into(), 0);
            let (a, b, r1, r2) = (f.vreg(Cls::F32), f.vreg(Cls::F32), f.vreg(Cls::F32), f.vreg(Cls::F32));
            let (e, c1, c2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([a, b, e]);
            f.set_rets([Cls::F32, Cls::F32, Cls::I]);
            let blk = f.block();
            let ret = f.ops.ret([r1, r2, c2]);
            fill(&mut f, blk, vec![
                Inst::FBin(FOp::Add, false, r1, a, b),
                Inst::FCmp(Cond::Eq, false, c1, a, b),
                Inst::FpEnv(true, e),
                Inst::FBin(FOp::Add, false, r2, a, b),
                Inst::IBinI(IOp::Xor, U32, c2, c1, 1),
            ], ret);
            f.verify().unwrap();
            simplify(&opts(&[]), &mut f, None, true, true);
            gvn_pure(&mut f);
            f.verify().unwrap();
            let adds = f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::FBin(FOp::Add, ..))).count();
            assert_eq!(adds, 2, "FP op must not CSE/GVN across FpEnv write\n{}", f.dump());
            let fpenv_pos = f.blocks.insts(0).iter().position(|i| matches!(i, Inst::FpEnv(true, _))).unwrap();
            let fcmp_pos = f.blocks.insts(0).iter().position(|i| matches!(i, Inst::FCmp(Cond::Eq, ..))).unwrap();
            assert!(fcmp_pos < fpenv_pos, "FCmp must not move past FpEnv write\n{}", f.dump());
        }
    }

    /// The one reachable definition of a register is the one its splat reads, whatever a block no path
    /// reaches writes to it.
    #[test]
    fn splats_ignore_definitions_in_unreachable_blocks() {
        let mut f = Func::new("dead_splat_constant".into(), 0);
        let (k, v) = (f.vreg(Cls::I), f.vreg(Cls::V128));
        f.set_rets([Cls::V128]);
        let (entry, dead) = (f.block(), f.block());
        fill(&mut f, entry, vec![Inst::Iconst(k, 0), Inst::VX(VX::Splat(VW::B), v, k, k)], Term::Ret1(v));
        fill(&mut f, dead, vec![Inst::Iconst(k, 1), Inst::VX(VX::Splat(VW::B), v, k, k)], Term::Ret1(v));
        f.verify().unwrap();
        simplify_core(&opts(&[]), &mut f, None, true, true, 2);
        f.verify().unwrap();
        assert!(f.blocks.insts(0).contains(&Inst::VConst(v, 0)), "{}", f.dump());
        assert!(f.blocks.insts(dead as usize).contains(&Inst::VX(VX::Splat(VW::B), v, k, k)), "{}", f.dump());
        assert!(!any_inst(&f, |i| matches!(i, Inst::VConst(_, 0x0101_0101))), "{}", f.dump());
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&SINCOS, relax_session::sync::Mutex::new([None, None]));
    reset(&MEM_FNS, std::sync::OnceLock::new());
    reset(&MEMSET, std::sync::OnceLock::new());
    reset(&N, std::sync::atomic::AtomicU64::new(0));
}
