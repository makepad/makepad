//! AArch64 machine code to bitvector terms, decoded straight from the 32-bit little-endian words
//! (never from disassembly text). Fail-closed: every encoding outside the modeled subset is
//! [`LiftErr::Unsupported`], including reserved and CONSTRAINED UNPREDICTABLE forms (writeback
//! onto the transfer register, `ldp` into one register twice).
//!
//! Modeled exactly: `x0..x30` / `w0..w30` (32-bit writes zero the upper half), register 31 as
//! `xzr` or `sp` as each encoding defines it, NZCV (carry is NOT borrow on subtraction), division
//! by zero giving 0, every load/store addressing mode of the subset (unsigned and unscaled offset,
//! register offset with extend, pre- and post-index, pairs) on pointers ([`Val::Ptr`]) with a
//! bounds obligation per access, NEON with 64-bit writes zeroing the upper half, and float
//! arithmetic as exact-IEEE [`FpOpKind`] atoms. `fmin`/`fmax`/`fminnm`/`fmaxnm` are pinned on
//! NaNs and signed zeros too, as the architecture defines them with FPCR.DN = 0 (the default of
//! Linux and macOS processes). Not modeled: calls, indirect branches, system instructions,
//! exclusives and atomics, literal loads, conversions between floats and integers.

use super::dag::{mask, BvId, Dag, FpOpKind, SymPtr};
use super::lift_x64::{byte_select, join, lanes, lanes1, lanes2, unordered};
use super::{explore, Flags, Leaf, LiftErr, LiftLimits, StepOutcome, SymState, Val, STACK_BYTES, VAR_CODE_BASE};
use crate::rir::Cond;

/// The stack pointer's slot in [`SymState::gpr`] (register number 31 where an encoding means sp)
pub const SP: usize = 31;
/// The link register
pub const LR: usize = 30;

/// The state on entry: fresh registers and flags, sp at the top of the stack region, the return
/// address in x30
pub fn entry_state(dag: &mut Dag) -> SymState {
    let mut st = SymState::fresh(dag, 32, 32, 0, SP, STACK_BYTES as u64);
    let Val::Bits(lr) = st.gpr[LR] else { unreachable!("x30 starts as a variable") };
    st.ret_addr = lr;
    st.flags.p = None;
    st
}

/// Every path from offset 0 to a `ret`
pub fn lift(dag: &mut Dag, entry: SymState, code: &[u8], limits: &LiftLimits) -> Result<Vec<Leaf>, LiftErr> {
    explore(dag, entry, code, limits, step)
}

/// Decodes and runs the instruction at `at`
pub fn step(dag: &mut Dag, st: &mut SymState, code: &[u8], at: usize) -> Result<StepOutcome, LiftErr> {
    if at % 4 != 0 {
        return Err(LiftErr::unsupported(at, "an instruction at an offset that is not a multiple of 4"));
    }
    let Some(b) = code.get(at..at + 4) else { return Err(LiftErr::Truncated { offset: at }) };
    let w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let mut a = A { dag, st, len: code.len(), at, w };
    Ok(a.insn()?.unwrap_or(StepOutcome::Next(at + 4)))
}

type Flow = Option<StepOutcome>;

struct A<'a> {
    dag: &'a mut Dag,
    st: &'a mut SymState,
    len: usize,
    at: usize,
    w: u32,
}

/// What a load or store moves
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ls {
    Store,
    /// Zero-extended into a general register
    Load,
    /// Sign-extended into a 32-bit (false) or 64-bit (true) general register
    LoadS(bool),
}

impl A<'_> {
    fn err<T>(&self, detail: impl Into<String>) -> Result<T, LiftErr> {
        Err(LiftErr::unsupported(self.at, format!("{} ({:08x})", detail.into(), self.w)))
    }

    /// `n` bits at `lo`
    fn f(&self, lo: u32, n: u32) -> u32 {
        (self.w >> lo) & ((1u32 << n) - 1)
    }

    fn bit(&self, b: u32) -> bool {
        self.w >> b & 1 == 1
    }

    fn k(&mut self, w: u16, v: u128) -> BvId {
        self.dag.mk_const(w, v & mask(w))
    }

    // ---- general registers

    /// Register `r` as a value; 31 is sp when `sp`, else xzr
    fn val(&mut self, r: u32, sp: bool) -> Val {
        if r == 31 && !sp {
            return Val::Bits(self.k(64, 0));
        }
        self.st.gpr[r as usize]
    }

    /// Register `r`'s low `w` (32 or 64) bits as an integer
    fn get(&mut self, r: u32, w: u16, sp: bool) -> Result<BvId, LiftErr> {
        match self.val(r, sp) {
            Val::Bits(v) if w == 64 => Ok(v),
            Val::Bits(v) => Ok(self.dag.mk_extract(v, 0, w)),
            Val::Ptr(_) => self.err(if r == 31 { "sp used as an integer".to_string() } else { format!("the pointer in x{} used as an integer", r) }),
        }
    }

    /// A `w`-bit operand that may be a pointer when 64 bits wide
    fn opnd(&mut self, r: u32, w: u16, sp: bool) -> Result<Val, LiftErr> {
        if w == 64 {
            Ok(self.val(r, sp))
        } else {
            Ok(Val::Bits(self.get(r, w, sp)?))
        }
    }

    /// Writes `v` (`w` bits; 32 is zero-extended) to register `r`; 31 is sp when `sp`, else
    /// the write is dropped
    fn set_val(&mut self, r: u32, w: u16, sp: bool, v: Val) -> Result<(), LiftErr> {
        if r == 31 && !sp {
            return Ok(());
        }
        let v = match v {
            Val::Bits(b) if w == 32 => Val::Bits(self.dag.mk_zext(b, 64)),
            Val::Ptr(_) if w == 32 => return self.err("a pointer narrowed to 32 bits"),
            v => v,
        };
        if r == 31 && !matches!(v, Val::Ptr(_)) {
            return self.err("sp set to something other than a stack pointer");
        }
        self.st.gpr[r as usize] = v;
        Ok(())
    }

    fn set(&mut self, r: u32, w: u16, v: BvId) -> Result<(), LiftErr> {
        self.set_val(r, w, false, Val::Bits(v))
    }

    fn sf(&self) -> u16 {
        if self.bit(31) {
            64
        } else {
            32
        }
    }

    // ---- flags

    fn flag(&self, f: Option<BvId>, name: &str) -> Result<BvId, LiftErr> {
        f.map_or_else(|| self.err(format!("reads {}, which an earlier instruction left undefined", name)), Ok)
    }

    fn cond(&mut self, cc: u32) -> Result<BvId, LiftErr> {
        let f = self.st.flags;
        let base = match cc >> 1 {
            0 => self.flag(f.z, "Z")?,
            1 => self.flag(f.c, "C")?,
            2 => self.flag(f.n, "N")?,
            3 => self.flag(f.v, "V")?,
            4 => {
                let (c, z) = (self.flag(f.c, "C")?, self.flag(f.z, "Z")?);
                let nz = self.dag.mk_not(z);
                self.dag.mk_and(c, nz)
            }
            5 => {
                let (n, v) = (self.flag(f.n, "N")?, self.flag(f.v, "V")?);
                let x = self.dag.mk_xor(n, v);
                self.dag.mk_not(x)
            }
            6 => {
                let (z, n, v) = (self.flag(f.z, "Z")?, self.flag(f.n, "N")?, self.flag(f.v, "V")?);
                let x = self.dag.mk_xor(n, v);
                let o = self.dag.mk_or(z, x);
                self.dag.mk_not(o)
            }
            _ => return Ok(self.dag.mk_bool(true)),
        };
        Ok(if cc & 1 == 1 { self.dag.mk_not(base) } else { base })
    }

    fn msb(&mut self, v: BvId) -> BvId {
        let w = self.dag.width(v);
        self.dag.mk_extract(v, w - 1, 1)
    }

    fn is_zero(&mut self, v: BvId) -> BvId {
        let z = self.k(self.dag.width(v), 0);
        self.dag.mk_eq(v, z)
    }

    fn set_nzcv(&mut self, r: BvId, c: BvId, v: BvId) {
        let (n, z) = (self.msb(r), self.is_zero(r));
        self.st.flags = Flags { n: Some(n), z: Some(z), c: Some(c), v: Some(v), p: None };
    }

    /// `a + b + cin` with NZCV when `setf`
    fn add_with_carry(&mut self, a: BvId, b: BvId, cin: BvId, setf: bool) -> BvId {
        let w = self.dag.width(a);
        let ci = self.dag.mk_zext(cin, w);
        let s = self.dag.mk_add(a, b);
        let r = self.dag.mk_add(s, ci);
        if setf {
            let (wa, wb, wc) = (self.dag.mk_zext(a, w + 1), self.dag.mk_zext(b, w + 1), self.dag.mk_zext(cin, w + 1));
            let t = self.dag.mk_add(wa, wb);
            let t = self.dag.mk_add(t, wc);
            let c = self.dag.mk_extract(t, w, 1);
            let (x1, x2) = (self.dag.mk_xor(a, r), self.dag.mk_xor(b, r));
            let o = self.dag.mk_and(x1, x2);
            let v = self.msb(o);
            self.set_nzcv(r, c, v);
        }
        r
    }

    /// `a ± b` on values: a pointer plus or minus an integer stays a pointer (flags undefined),
    /// pointers into one region subtract and compare exactly
    fn addsub(&mut self, sub: bool, setf: bool, a: Val, b: Val) -> Result<Val, LiftErr> {
        match (a, b) {
            (Val::Bits(a), Val::Bits(b)) => {
                let (b2, cin) = if sub { (self.dag.mk_not(b), self.dag.mk_bool(true)) } else { (b, self.dag.mk_bool(false)) };
                Ok(Val::Bits(self.add_with_carry(a, b2, cin, setf)))
            }
            (Val::Ptr(p), Val::Bits(x)) | (Val::Bits(x), Val::Ptr(p)) if !sub || matches!(a, Val::Ptr(_)) => {
                if setf {
                    self.st.flags = Flags::default();
                }
                let off = if sub { self.dag.mk_sub(p.off, x) } else { self.dag.mk_add(p.off, x) };
                Ok(Val::Ptr(SymPtr { region: p.region, off }))
            }
            (Val::Ptr(p), Val::Ptr(q)) if sub => {
                let Some((diff, below)) = self.st.ptr_diff(self.dag, p, q) else {
                    return self.err("pointers into different regions subtracted or compared");
                };
                if setf {
                    let (n, z) = (self.msb(diff), self.is_zero(diff));
                    let c = self.dag.mk_not(below);
                    // the signed overflow of two addresses depends on where the region is
                    self.st.flags = Flags { n: Some(n), z: Some(z), c: Some(c), v: None, p: None };
                }
                Ok(Val::Bits(diff))
            }
            _ => self.err("arithmetic on a pointer beyond adding or subtracting an offset"),
        }
    }

    fn ror_const(&mut self, v: BvId, r: u32) -> BvId {
        let w = self.dag.width(v) as u32;
        let r = r % w;
        if r == 0 {
            return v;
        }
        let (a, b) = (self.k(w as u16, r as u128), self.k(w as u16, (w - r) as u128));
        let lo = self.dag.mk_lshr(v, a);
        let hi = self.dag.mk_shl(v, b);
        self.dag.mk_or(lo, hi)
    }

    /// LSL / LSR / ASR / ROR by a constant
    fn shift_const(&mut self, v: BvId, kind: u32, amount: u32) -> BvId {
        let w = self.dag.width(v);
        let k = self.k(w, amount as u128);
        match kind {
            0 => self.dag.mk_shl(v, k),
            1 => self.dag.mk_lshr(v, k),
            2 => self.dag.mk_ashr(v, k),
            _ => self.ror_const(v, amount),
        }
    }

    /// An extended register operand (UXTB..SXTX) shifted left by `sh`, `w` bits; register 31 is
    /// xzr
    fn extend(&mut self, r: u32, option: u32, sh: u32, w: u16) -> Result<BvId, LiftErr> {
        let src_w: u16 = [8, 16, 32, 64][(option & 3) as usize];
        let v = self.get(r, 64, false)?;
        let part = self.dag.mk_extract(v, 0, src_w);
        let e = if option & 4 != 0 { self.dag.mk_sext(part, 64) } else { self.dag.mk_zext(part, 64) };
        let e = self.dag.mk_extract(e, 0, w);
        let s = self.k(w, sh as u128);
        Ok(self.dag.mk_shl(e, s))
    }

    // ---- decoding

    fn insn(&mut self) -> Result<Flow, LiftErr> {
        match self.f(25, 4) {
            0b1000 | 0b1001 => self.dp_imm(),
            0b1010 | 0b1011 => self.branch_sys(),
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.ldst(),
            0b0101 | 0b1101 => self.dp_reg(),
            0b0111 | 0b1111 => self.simd_fp(),
            _ => self.err("an unallocated or SVE/SME encoding"),
        }
    }

    fn branch_target(&self, rel: i64) -> Result<usize, LiftErr> {
        let t = self.at as isize + rel as isize;
        if t < 0 || t as usize >= self.len {
            return Err(LiftErr::InvalidBranchTarget { offset: self.at, target: t });
        }
        Ok(t as usize)
    }

    fn sext_field(&self, lo: u32, n: u32) -> i64 {
        let v = self.f(lo, n) as i64;
        (v << (64 - n)) >> (64 - n)
    }

    fn dp_imm(&mut self) -> Result<Flow, LiftErr> {
        let w = self.sf();
        let (rd, rn) = (self.f(0, 5), self.f(5, 5));
        match self.f(23, 3) {
            0b000 | 0b001 => {
                let imm = (self.sext_field(5, 19) << 2) | self.f(29, 2) as i64;
                let base = self.dag.mk_var(VAR_CODE_BASE, 64);
                let pcv = self.k(64, self.at as u128);
                let pc = self.dag.mk_add(base, pcv);
                let v = if self.bit(31) {
                    let m = self.k(64, !0xFFFu64 as u128);
                    let page = self.dag.mk_and(pc, m);
                    let off = self.k(64, ((imm << 12) as u64) as u128);
                    self.dag.mk_add(page, off)
                } else {
                    let off = self.k(64, (imm as u64) as u128);
                    self.dag.mk_add(pc, off)
                };
                self.set(rd, 64, v)?;
            }
            0b011 => return self.err("add/sub immediate with tags"),
            0b010 => {
                let (sub, setf) = (self.bit(30), self.bit(29));
                let imm = (self.f(10, 12) as u128) << (12 * self.f(22, 1));
                let a = self.opnd(rn, w, true)?;
                let b = Val::Bits(self.k(w, imm));
                let r = self.addsub(sub, setf, a, b)?;
                self.set_val(rd, w, !setf, r)?;
            }
            0b100 => {
                let (n, immr, imms) = (self.f(22, 1), self.f(16, 6), self.f(10, 6));
                if w == 32 && n == 1 {
                    return self.err("a 64-bit logical immediate in a 32-bit op");
                }
                let Some((imm, _)) = bit_masks(n, imms, immr, true, w as u32) else { return self.err("a reserved logical immediate") };
                let a = self.get(rn, w, false)?;
                let b = self.k(w, imm as u128);
                let opc = self.f(29, 2);
                let r = match opc {
                    0 | 3 => self.dag.mk_and(a, b),
                    1 => self.dag.mk_or(a, b),
                    _ => self.dag.mk_xor(a, b),
                };
                if opc == 3 {
                    let f = self.dag.mk_bool(false);
                    self.set_nzcv(r, f, f);
                    self.set(rd, w, r)?;
                } else {
                    self.set_val(rd, w, true, Val::Bits(r))?;
                }
            }
            0b101 => {
                let (opc, hw, imm) = (self.f(29, 2), self.f(21, 2), self.f(5, 16) as u128);
                if opc == 1 || (w == 32 && hw >= 2) {
                    return self.err("an unallocated move wide");
                }
                let sh = 16 * hw as u16;
                let v = match opc {
                    0 => self.k(w, !(imm << sh)),
                    2 => self.k(w, imm << sh),
                    _ => {
                        let old = self.get(rd, w, false)?;
                        let m = self.k(w, !(0xFFFF << sh));
                        let kept = self.dag.mk_and(old, m);
                        let ins = self.k(w, imm << sh);
                        self.dag.mk_or(kept, ins)
                    }
                };
                self.set(rd, w, v)?;
            }
            0b110 => {
                let (opc, n, immr, imms) = (self.f(29, 2), self.f(22, 1), self.f(16, 6), self.f(10, 6));
                if opc == 3 || n != (w == 64) as u32 || (w == 32 && (immr | imms) >= 32) {
                    return self.err("an unallocated bitfield move");
                }
                let Some((wmask, tmask)) = bit_masks(n, imms, immr, false, w as u32) else { return self.err("a reserved bitfield mask") };
                let src = self.get(rn, w, false)?;
                let rot = self.ror_const(src, immr);
                let (wm, tm) = (self.k(w, wmask as u128), self.k(w, tmask as u128));
                let (nwm, ntm) = (self.k(w, !wmask as u128), self.k(w, !tmask as u128));
                let rw = self.dag.mk_and(rot, wm);
                let r = match opc {
                    0 => {
                        let sb = self.dag.mk_extract(src, imms as u16, 1);
                        let top = self.dag.mk_sext(sb, w);
                        let t = self.dag.mk_and(top, ntm);
                        let b = self.dag.mk_and(rw, tm);
                        self.dag.mk_or(t, b)
                    }
                    1 => {
                        let dst = self.get(rd, w, false)?;
                        let dk = self.dag.mk_and(dst, nwm);
                        let bot = self.dag.mk_or(dk, rw);
                        let dt = self.dag.mk_and(dst, ntm);
                        let b = self.dag.mk_and(bot, tm);
                        self.dag.mk_or(dt, b)
                    }
                    _ => self.dag.mk_and(rw, tm),
                };
                self.set(rd, w, r)?;
            }
            _ => {
                let (op21, n, o0, imms) = (self.f(29, 2), self.f(22, 1), self.f(21, 1), self.f(10, 6));
                if op21 != 0 || o0 != 0 || n != (w == 64) as u32 || (w == 32 && imms >= 32) {
                    return self.err("an unallocated extract");
                }
                let (hi, lo) = (self.get(rn, w, false)?, self.get(self.f(16, 5), w, false)?);
                let c = self.dag.mk_concat(hi, lo);
                let r = self.dag.mk_extract(c, imms as u16, w);
                self.set(rd, w, r)?;
            }
        }
        Ok(None)
    }

    fn branch_sys(&mut self) -> Result<Flow, LiftErr> {
        let w = self.w;
        if w == 0xD503_201F {
            return Ok(None);
        }
        if w & 0xFF00_0010 == 0x5400_0000 {
            let t = self.branch_target(self.sext_field(5, 19) << 2)?;
            let cond = self.cond(w & 15)?;
            return Ok(Some(StepOutcome::Branch { cond, taken: t, fallthrough: self.at + 4 }));
        }
        if w & 0xFC00_0000 == 0x1400_0000 {
            let t = self.branch_target(self.sext_field(0, 26) << 2)?;
            return Ok(Some(StepOutcome::Jump(t)));
        }
        if w & 0x7E00_0000 == 0x3400_0000 {
            let t = self.branch_target(self.sext_field(5, 19) << 2)?;
            let v = self.get(self.f(0, 5), self.sf(), false)?;
            let z = self.is_zero(v);
            let cond = if self.bit(24) { self.dag.mk_not(z) } else { z };
            return Ok(Some(StepOutcome::Branch { cond, taken: t, fallthrough: self.at + 4 }));
        }
        if w & 0x7E00_0000 == 0x3600_0000 {
            let t = self.branch_target(self.sext_field(5, 14) << 2)?;
            let b = (self.f(31, 1) << 5 | self.f(19, 5)) as u16;
            let v = self.get(self.f(0, 5), 64, false)?;
            let bit = self.dag.mk_extract(v, b, 1);
            let cond = if self.bit(24) { bit } else { self.dag.mk_not(bit) };
            return Ok(Some(StepOutcome::Branch { cond, taken: t, fallthrough: self.at + 4 }));
        }
        if w & 0xFFFF_FC1F == 0xD65F_0000 {
            let rn = self.f(5, 5);
            if self.st.gpr[rn as usize] != Val::Bits(self.st.ret_addr) {
                return Err(LiftErr::MemoryFault(format!("ret at offset {} through x{}, which does not hold the return address", self.at, rn)));
            }
            let sp_ok = matches!(self.st.gpr[SP], Val::Ptr(p) if p.region == self.st.stack && self.dag.as_const(p.off) == Some(self.st.entry_sp as u128));
            if !sp_ok {
                return Err(LiftErr::MemoryFault(format!("sp is not restored at the ret at offset {}", self.at)));
            }
            return Ok(Some(StepOutcome::Ret));
        }
        self.err("a call, indirect branch, exception or system instruction")
    }

    // ---- loads and stores

    /// (bytes, kind, vector) of a single-register load/store; None when unallocated
    fn ls_kind(size: u32, v: bool, opc: u32) -> Option<(u8, Ls, bool)> {
        let bytes = 1u8 << size;
        Some(match (v, opc) {
            (false, 0) => (bytes, Ls::Store, false),
            (false, 1) => (bytes, Ls::Load, false),
            (false, 2) if size < 3 => (bytes, Ls::LoadS(true), false),
            (false, 3) if size < 2 => (bytes, Ls::LoadS(false), false),
            (true, 0) => (bytes, Ls::Store, true),
            (true, 1) => (bytes, Ls::Load, true),
            (true, 2) if size == 0 => (16, Ls::Store, true),
            (true, 3) if size == 0 => (16, Ls::Load, true),
            _ => return None,
        })
    }

    fn base(&mut self, rn: u32) -> Result<SymPtr, LiftErr> {
        match self.val(rn, true) {
            Val::Ptr(p) => Ok(p),
            Val::Bits(_) => self.err(format!("an address in x{} without pointer provenance", rn)),
        }
    }

    fn offset_ptr(&mut self, p: SymPtr, delta: BvId) -> SymPtr {
        SymPtr { region: p.region, off: self.dag.mk_add(p.off, delta) }
    }

    /// One register's transfer at `p`
    fn xfer(&mut self, p: SymPtr, rt: u32, bytes: u8, kind: Ls, vector: bool) -> Result<(), LiftErr> {
        let at = self.at;
        match (kind, vector) {
            (Ls::Store, false) => {
                let v = self.get(rt, (bytes as u16 * 8).max(32), false)?;
                let v = self.dag.mk_extract(v, 0, bytes as u16 * 8);
                self.st.store(self.dag, p, v, 1, at)
            }
            (Ls::Store, true) => {
                let v = self.dag.mk_extract(self.st.vec[rt as usize], 0, bytes as u16 * 8);
                self.st.store(self.dag, p, v, 1, at)
            }
            (Ls::Load, true) => {
                let v = self.st.load(self.dag, p, bytes, 1, at)?;
                self.st.vec[rt as usize] = self.dag.mk_zext(v, 128);
                Ok(())
            }
            (_, _) => {
                let v = self.st.load(self.dag, p, bytes, 1, at)?;
                let (w, x) = match kind {
                    Ls::LoadS(wide) => {
                        let w = if wide { 64 } else { 32 };
                        (w, self.dag.mk_sext(v, w))
                    }
                    _ => (64, self.dag.mk_zext(v, 64)),
                };
                self.set(rt, w, x)
            }
        }
    }

    fn ldst(&mut self) -> Result<Flow, LiftErr> {
        let w = self.w;
        let (rt, rn) = (self.f(0, 5), self.f(5, 5));
        let v = self.bit(26);
        if w & 0x3A00_0000 == 0x2800_0000 {
            return self.ldst_pair();
        }
        let (size, opc) = (self.f(30, 2), self.f(22, 2));
        let Some((bytes, kind, vector)) = Self::ls_kind(size, v, opc) else { return self.err("an unallocated load/store") };
        let scale = bytes.trailing_zeros();
        if w & 0x3B00_0000 == 0x3900_0000 {
            let p = self.base(rn)?;
            let off = self.k(64, (self.f(10, 12) as u128) << scale);
            let p = self.offset_ptr(p, off);
            self.xfer(p, rt, bytes, kind, vector)?;
            return Ok(None);
        }
        if w & 0x3B00_0000 != 0x3800_0000 {
            return self.err("a literal, exclusive or ordered load/store");
        }
        if self.bit(21) {
            if self.f(10, 2) != 2 {
                return self.err("an atomic or pointer-authenticated load/store");
            }
            let (rm, option, s) = (self.f(16, 5), self.f(13, 3), self.f(12, 1));
            if option & 2 == 0 {
                return self.err("a reserved register-offset extend");
            }
            let idx = self.extend(rm, option, s * scale, 64)?;
            let p = self.base(rn)?;
            let p = self.offset_ptr(p, idx);
            self.xfer(p, rt, bytes, kind, vector)?;
            return Ok(None);
        }
        let imm = self.sext_field(12, 9);
        let mode = self.f(10, 2);
        if mode == 2 {
            return self.err("an unprivileged load/store");
        }
        let wb = mode != 0;
        if wb && rn == rt && rn != 31 && !vector {
            return self.err("writeback onto the transfer register");
        }
        let base = self.base(rn)?;
        let off = self.k(64, imm as u64 as u128);
        let moved = self.offset_ptr(base, off);
        let p = if mode == 1 { base } else { moved };
        self.xfer(p, rt, bytes, kind, vector)?;
        if wb {
            self.st.gpr[rn as usize] = Val::Ptr(moved);
        }
        Ok(None)
    }

    fn ldst_pair(&mut self) -> Result<Flow, LiftErr> {
        let (rt, rn, rt2) = (self.f(0, 5), self.f(5, 5), self.f(10, 5));
        let (opc, vector, mode, load) = (self.f(30, 2), self.bit(26), self.f(23, 2), self.bit(22));
        let (bytes, kind) = match (vector, opc) {
            (false, 0) => (4, if load { Ls::Load } else { Ls::Store }),
            (false, 1) if load => (4, Ls::LoadS(true)),
            (false, 2) => (8, if load { Ls::Load } else { Ls::Store }),
            (true, 0) => (4, if load { Ls::Load } else { Ls::Store }),
            (true, 1) => (8, if load { Ls::Load } else { Ls::Store }),
            (true, 2) => (16, if load { Ls::Load } else { Ls::Store }),
            _ => return self.err("an unallocated load/store pair"),
        };
        if load && rt == rt2 {
            return self.err("a pair load into one register twice");
        }
        let wb = mode == 1 || mode == 3;
        if wb && !vector && rn != 31 && (rn == rt || rn == rt2) {
            return self.err("writeback onto a transfer register");
        }
        let imm = self.sext_field(15, 7) * bytes as i64;
        let base = self.base(rn)?;
        let off = self.k(64, imm as u64 as u128);
        let moved = self.offset_ptr(base, off);
        let p = if mode == 1 { base } else { moved };
        let step = self.k(64, bytes as u128);
        let p2 = self.offset_ptr(p, step);
        // 32-bit general loads land in the w view, zero-extended
        let gpr32 = !vector && bytes == 4 && kind == Ls::Load;
        for (reg, ptr) in [(rt, p), (rt2, p2)] {
            if gpr32 {
                let v = self.st.load(self.dag, ptr, 4, 1, self.at)?;
                self.set(reg, 32, v)?;
            } else {
                self.xfer(ptr, reg, bytes, kind, vector)?;
            }
        }
        if wb {
            self.st.gpr[rn as usize] = Val::Ptr(moved);
        }
        Ok(None)
    }

    // ---- data processing, registers

    fn dp_reg(&mut self) -> Result<Flow, LiftErr> {
        let w = self.w;
        let sf = self.sf();
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        if w & 0x1F00_0000 == 0x0A00_0000 {
            let (opc, shift, n, imm6) = (self.f(29, 2), self.f(22, 2), self.bit(21), self.f(10, 6));
            if sf == 32 && imm6 >= 32 {
                return self.err("a 32-bit shift of 32 or more");
            }
            // mov xd, xm keeps a pointer a pointer
            if opc == 1 && !n && rn == 31 && imm6 == 0 && sf == 64 {
                let v = self.val(rm, false);
                self.set_val(rd, 64, false, v)?;
                return Ok(None);
            }
            let a = self.get(rn, sf, false)?;
            let b = self.get(rm, sf, false)?;
            let b = self.shift_const(b, shift, imm6);
            let b = if n { self.dag.mk_not(b) } else { b };
            let r = match opc {
                0 | 3 => self.dag.mk_and(a, b),
                1 => self.dag.mk_or(a, b),
                _ => self.dag.mk_xor(a, b),
            };
            if opc == 3 {
                let f = self.dag.mk_bool(false);
                self.set_nzcv(r, f, f);
            }
            self.set(rd, sf, r)?;
            return Ok(None);
        }
        if w & 0x1F20_0000 == 0x0B00_0000 {
            let (sub, setf, shift, imm6) = (self.bit(30), self.bit(29), self.f(22, 2), self.f(10, 6));
            if shift == 3 || (sf == 32 && imm6 >= 32) {
                return self.err("a reserved add/sub shift");
            }
            let a = self.opnd(rn, sf, false)?;
            let b = if imm6 == 0 {
                self.opnd(rm, sf, false)?
            } else {
                let b = self.get(rm, sf, false)?;
                Val::Bits(self.shift_const(b, shift, imm6))
            };
            let r = self.addsub(sub, setf, a, b)?;
            self.set_val(rd, sf, false, r)?;
            return Ok(None);
        }
        if w & 0x1F20_0000 == 0x0B20_0000 {
            let (sub, setf, opt, option, imm3) = (self.bit(30), self.bit(29), self.f(22, 2), self.f(13, 3), self.f(10, 3));
            if opt != 0 || imm3 > 4 {
                return self.err("a reserved extended-register add/sub");
            }
            let a = self.opnd(rn, sf, true)?;
            let b = Val::Bits(self.extend(rm, option, imm3, sf)?);
            let r = self.addsub(sub, setf, a, b)?;
            self.set_val(rd, sf, !setf, r)?;
            return Ok(None);
        }
        if w & 0x1FE0_0000 == 0x1A00_0000 {
            if self.f(10, 6) != 0 {
                return self.err("an unallocated add/sub with carry");
            }
            let (sub, setf) = (self.bit(30), self.bit(29));
            let a = self.get(rn, sf, false)?;
            let b = self.get(rm, sf, false)?;
            let b = if sub { self.dag.mk_not(b) } else { b };
            let cin = self.flag(self.st.flags.c, "C")?;
            let r = self.add_with_carry(a, b, cin, setf);
            self.set(rd, sf, r)?;
            return Ok(None);
        }
        if w & 0x1FE0_0000 == 0x1A40_0000 {
            return self.ccmp();
        }
        if w & 0x1FE0_0000 == 0x1A80_0000 {
            let (op, s, op2) = (self.bit(30), self.bit(29), self.f(10, 2));
            if s || op2 > 1 {
                return self.err("an unallocated conditional select");
            }
            let c = self.cond(self.f(12, 4))?;
            let (a, b) = (self.opnd(rn, sf, false)?, self.opnd(rm, sf, false)?);
            let r = match (a, b, op, op2) {
                (Val::Ptr(p), Val::Ptr(q), false, 0) if p.region == q.region => Val::Ptr(SymPtr { region: p.region, off: self.dag.mk_ite(c, p.off, q.off) }),
                (Val::Bits(x), Val::Bits(y), _, _) => {
                    let y = match (op, op2) {
                        (false, 0) => y,
                        (false, _) => {
                            let one = self.k(sf, 1);
                            self.dag.mk_add(y, one)
                        }
                        (true, 0) => self.dag.mk_not(y),
                        (true, _) => self.dag.mk_neg(y),
                    };
                    Val::Bits(self.dag.mk_ite(c, x, y))
                }
                _ => return self.err("a conditional select between a pointer and an integer"),
            };
            self.set_val(rd, sf, false, r)?;
            return Ok(None);
        }
        if w & 0x1F00_0000 == 0x1B00_0000 {
            return self.dp3(sf);
        }
        if w & 0x5FE0_0000 == 0x1AC0_0000 {
            if self.bit(29) {
                return self.err("a flag-setting 2-source op");
            }
            let a = self.get(rn, sf, false)?;
            let b = self.get(rm, sf, false)?;
            let r = match self.f(10, 6) {
                2 | 3 => {
                    let zero = self.is_zero(b);
                    let q = if self.f(10, 6) == 2 { self.dag.mk_udiv(a, b) } else { self.dag.mk_sdiv(a, b) };
                    let z = self.k(sf, 0);
                    self.dag.mk_ite(zero, z, q)
                }
                op @ 8..=11 => {
                    let m = self.k(sf, (sf - 1) as u128);
                    let amt = self.dag.mk_and(b, m);
                    match op {
                        8 => self.dag.mk_shl(a, amt),
                        9 => self.dag.mk_lshr(a, amt),
                        10 => self.dag.mk_ashr(a, amt),
                        _ => {
                            let wk = self.k(sf, sf as u128);
                            let back = self.dag.mk_sub(wk, amt);
                            let lo = self.dag.mk_lshr(a, amt);
                            let hi = self.dag.mk_shl(a, back);
                            self.dag.mk_or(lo, hi)
                        }
                    }
                }
                _ => return self.err("a 2-source op outside the subset"),
            };
            self.set(rd, sf, r)?;
            return Ok(None);
        }
        if w & 0x5FE0_0000 == 0x5AC0_0000 {
            if self.bit(29) || self.f(16, 5) != 0 {
                return self.err("an unallocated 1-source op");
            }
            let a = self.get(rn, sf, false)?;
            let r = match (self.f(10, 6), sf) {
                (0, _) => self.dag.mk_bitrev(a),
                (1, _) => rev_in(self.dag, a, 16),
                (2, 32) | (3, 64) => self.dag.mk_bswap(a),
                (2, _) => rev_in(self.dag, a, 32),
                (4, _) => self.dag.mk_clz(a),
                (5, _) => {
                    let (hi, lo) = (self.dag.mk_extract(a, 1, sf - 1), self.dag.mk_extract(a, 0, sf - 1));
                    let x = self.dag.mk_xor(hi, lo);
                    let c = self.dag.mk_clz(x);
                    self.dag.mk_zext(c, sf)
                }
                _ => return self.err("a 1-source op outside the subset"),
            };
            self.set(rd, sf, r)?;
            return Ok(None);
        }
        self.err("a register data-processing op outside the subset")
    }

    /// ccmp / ccmn (register or immediate): the compare's flags when the condition holds, else
    /// the immediate NZCV
    fn ccmp(&mut self) -> Result<Flow, LiftErr> {
        if !self.bit(29) || self.bit(10) || self.bit(4) {
            return self.err("an unallocated conditional compare");
        }
        let sf = self.sf();
        let c = self.cond(self.f(12, 4))?;
        let a = self.get(self.f(5, 5), sf, false)?;
        let b = if self.bit(11) { self.k(sf, self.f(16, 5) as u128) } else { self.get(self.f(16, 5), sf, false)? };
        let sub = self.bit(30);
        let (b2, cin) = if sub { (self.dag.mk_not(b), self.dag.mk_bool(true)) } else { (b, self.dag.mk_bool(false)) };
        self.add_with_carry(a, b2, cin, true);
        let nzcv = self.f(0, 4);
        let f = self.st.flags;
        let mut pick = |x: Option<BvId>, bit: u32| {
            let imm = self.dag.mk_bool(nzcv >> bit & 1 == 1);
            Some(self.dag.mk_ite(c, x.expect("set by the compare"), imm))
        };
        let (n, z, cc, v) = (pick(f.n, 3), pick(f.z, 2), pick(f.c, 1), pick(f.v, 0));
        self.st.flags = Flags { n, z, c: cc, v, p: None };
        Ok(None)
    }

    fn dp3(&mut self, sf: u16) -> Result<Flow, LiftErr> {
        let (rd, rn, ra, rm) = (self.f(0, 5), self.f(5, 5), self.f(10, 5), self.f(16, 5));
        let (op54, op31, o0) = (self.f(29, 2), self.f(21, 3), self.bit(15));
        if op54 != 0 || (sf == 32 && op31 != 0) {
            return self.err("an unallocated 3-source op");
        }
        let r = match op31 {
            0 => {
                let (a, b, c) = (self.get(rn, sf, false)?, self.get(rm, sf, false)?, self.get(ra, sf, false)?);
                let p = self.dag.mk_mul(a, b);
                if o0 {
                    self.dag.mk_sub(c, p)
                } else {
                    self.dag.mk_add(c, p)
                }
            }
            1 | 5 => {
                let (a, b, c) = (self.get(rn, 32, false)?, self.get(rm, 32, false)?, self.get(ra, 64, false)?);
                let (a, b) = if op31 == 1 { (self.dag.mk_sext(a, 64), self.dag.mk_sext(b, 64)) } else { (self.dag.mk_zext(a, 64), self.dag.mk_zext(b, 64)) };
                let p = self.dag.mk_mul(a, b);
                if o0 {
                    self.dag.mk_sub(c, p)
                } else {
                    self.dag.mk_add(c, p)
                }
            }
            2 | 6 if !o0 && ra == 31 => {
                let (a, b) = (self.get(rn, 64, false)?, self.get(rm, 64, false)?);
                if op31 == 2 {
                    self.dag.mk_smulhi(a, b)
                } else {
                    self.dag.mk_umulhi(a, b)
                }
            }
            _ => return self.err("a 3-source op outside the subset"),
        };
        self.set(rd, sf, r)?;
        Ok(None)
    }

    // ---- SIMD and floating point

    fn vreg(&self, r: u32) -> BvId {
        self.st.vec[r as usize]
    }

    /// Writes a 64- or 128-bit vector result (64 bits zero the upper half)
    fn vset(&mut self, r: u32, v: BvId) {
        let v = if self.dag.width(v) < 128 { self.dag.mk_zext(v, 128) } else { v };
        self.st.vec[r as usize] = v;
    }

    /// Register `r`'s low 64 bits when `q` is clear, else all 128
    fn vin(&mut self, r: u32, q: bool) -> BvId {
        let v = self.vreg(r);
        if q {
            v
        } else {
            self.dag.mk_extract(v, 0, 64)
        }
    }

    fn simd_fp(&mut self) -> Result<Flow, LiftErr> {
        let w = self.w;
        if w & 0x5F20_0000 == 0x1E20_0000 && !self.bit(31) || w & 0x7F20_FC00 == 0x1E20_0000 {
            return self.fp_scalar();
        }
        if w & 0xFF00_0000 == 0x1F00_0000 {
            return self.fp_3src();
        }
        if w & 0xFFE0_FC00 == 0x5E00_0400 {
            // dup (element) to a scalar
            let (size, idx) = self.elem_index(self.f(16, 5))?;
            let l = 8 << size;
            let x = self.dag.mk_extract(self.vreg(self.f(5, 5)), idx * l, l);
            self.vset(self.f(0, 5), x);
            return Ok(None);
        }
        if w & 0xFFFF_FC00 == 0x5EF1_B800 {
            // addp (scalar): the two 64-bit lanes added, the upper half zeroed
            let v = self.vreg(self.f(5, 5));
            let (lo, hi) = (self.dag.mk_extract(v, 0, 64), self.dag.mk_extract(v, 64, 64));
            let s = self.dag.mk_add(lo, hi);
            self.vset(self.f(0, 5), s);
            return Ok(None);
        }
        if w & 0x8000_0000 != 0 {
            return self.err("a scalar SIMD op outside the subset");
        }
        let q = self.bit(30);
        if w & 0x9F20_FC00 == 0x0E00_9400 && self.f(22, 2) == 2 {
            return self.dot(q);
        }
        if w & 0x9F20_0400 == 0x0E20_0400 {
            return self.three_same(q);
        }
        if w & 0x9F20_0C00 == 0x0E20_0000 {
            return self.three_diff(q);
        }
        if w & 0x9F3E_0C00 == 0x0E20_0800 {
            return self.two_misc(q);
        }
        if w & 0x9F3E_0C00 == 0x0E30_0800 {
            return self.across(q);
        }
        if w & 0x9FE0_8400 == 0x0E00_0400 {
            return self.copy(q);
        }
        if w & 0xBF20_8C00 == 0x0E00_0800 {
            return self.permute(q);
        }
        if w & 0xBFE0_8400 == 0x2E00_0000 {
            let imm4 = self.f(11, 4) as usize;
            if !q && imm4 >= 8 {
                return self.err("ext of a 64-bit vector past its end");
            }
            let bytes = if q { 16 } else { 8 };
            let (n, m) = (self.vin(self.f(5, 5), q), self.vin(self.f(16, 5), q));
            let mut all = lanes(self.dag, n, 8);
            all.extend(lanes(self.dag, m, 8));
            let r = join(self.dag, &all[imm4..imm4 + bytes]);
            self.vset(self.f(0, 5), r);
            return Ok(None);
        }
        if w & 0xBFE0_8C00 == 0x0E00_0000 {
            return self.tbl(q, self.bit(12));
        }
        if w & 0x9FF8_0400 == 0x0F00_0400 {
            return self.mod_imm(q);
        }
        if w & 0x9F80_0400 == 0x0F00_0400 {
            return self.shift_imm(q);
        }
        self.err("a SIMD op outside the subset")
    }

    /// (size log2, index) of an `imm5` element selector
    fn elem_index(&self, imm5: u32) -> Result<(u32, u16), LiftErr> {
        if imm5 & 15 == 0 {
            return self.err("a reserved element selector");
        }
        let size = imm5.trailing_zeros();
        Ok((size, (imm5 >> (size + 1)) as u16))
    }

    fn fp_width(&self, ftype: u32) -> Result<u16, LiftErr> {
        match ftype {
            0 => Ok(32),
            1 => Ok(64),
            _ => self.err("a half-precision or reserved float type"),
        }
    }

    fn fp_scalar(&mut self) -> Result<Flow, LiftErr> {
        let w = self.w;
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        if w & 0x7F20_FC00 == 0x1E20_0000 {
            // fmov between general and float registers
            let (sf, ftype, rmode, opc) = (self.bit(31), self.f(22, 2), self.f(19, 2), self.f(16, 3));
            match (sf, ftype, rmode, opc) {
                (false, 0, 0, 6) | (true, 1, 0, 6) => {
                    let l = if sf { 64 } else { 32 };
                    let v = self.dag.mk_extract(self.vreg(rn), 0, l);
                    self.set(rd, l, v)?;
                }
                (false, 0, 0, 7) | (true, 1, 0, 7) => {
                    let l = if sf { 64 } else { 32 };
                    let v = self.get(rn, l, false)?;
                    self.vset(rd, v);
                }
                (true, 2, 1, 6) => {
                    let v = self.dag.mk_extract(self.vreg(rn), 64, 64);
                    self.set(rd, 64, v)?;
                }
                (true, 2, 1, 7) => {
                    let v = self.get(rn, 64, false)?;
                    let lo = self.dag.mk_extract(self.vreg(rd), 0, 64);
                    let r = self.dag.mk_concat(v, lo);
                    self.vset(rd, r);
                }
                _ => return self.err("a float/integer conversion"),
            }
            return Ok(None);
        }
        if self.bit(29) {
            return self.err("a reserved scalar float encoding");
        }
        let l = self.fp_width(self.f(22, 2))?;
        let x = self.dag.mk_extract(self.vreg(rn), 0, l);
        if w & 0xFF20_0C00 == 0x1E20_0800 {
            let y = self.dag.mk_extract(self.vreg(rm), 0, l);
            let r = match self.f(12, 4) {
                0 => self.dag.mk_fp(FpOpKind::FMul, l, &[x, y]),
                1 => self.dag.mk_fp(FpOpKind::FDiv, l, &[x, y]),
                2 => self.dag.mk_fp(FpOpKind::FAdd, l, &[x, y]),
                3 => self.dag.mk_fp(FpOpKind::FSub, l, &[x, y]),
                op @ 4..=7 => fminmax(self.dag, op - 4, x, y),
                8 => {
                    let p = self.dag.mk_fp(FpOpKind::FMul, l, &[x, y]);
                    self.dag.mk_fneg(p)
                }
                _ => return self.err("an unallocated float 2-source op"),
            };
            self.vset(rd, r);
            return Ok(None);
        }
        if w & 0xFF20_7C00 == 0x1E20_4000 {
            let r = match self.f(15, 6) {
                0 => x,
                1 => self.dag.mk_fabs(x),
                2 => self.dag.mk_fneg(x),
                3 => self.dag.mk_fp(FpOpKind::FSqrt, l, &[x]),
                _ => return self.err("a float 1-source op outside the subset"),
            };
            self.vset(rd, r);
            return Ok(None);
        }
        if w & 0xFF20_FC07 == 0x1E20_2000 {
            let y = if self.bit(3) {
                if rm != 0 {
                    return self.err("fcmp with zero and a non-zero Rm field");
                }
                self.k(l, 0)
            } else {
                self.dag.mk_extract(self.vreg(rm), 0, l)
            };
            let un = unordered(self.dag, x, y);
            let eq = self.dag.mk_fp(FpOpKind::FCmp(Cond::Eq), 1, &[x, y]);
            let lt = self.dag.mk_fp(FpOpKind::FCmp(Cond::Lt), 1, &[x, y]);
            let c = self.dag.mk_not(lt);
            self.st.flags = Flags { n: Some(lt), z: Some(eq), c: Some(c), v: Some(un), p: None };
            return Ok(None);
        }
        if w & 0xFF20_0C00 == 0x1E20_0C00 {
            let y = self.dag.mk_extract(self.vreg(rm), 0, l);
            let c = self.cond(self.f(12, 4))?;
            let r = self.dag.mk_ite(c, x, y);
            self.vset(rd, r);
            return Ok(None);
        }
        if w & 0xFF20_1FE0 == 0x1E20_1000 {
            let r = self.k(l, vfp_expand(self.f(13, 8), l));
            self.vset(rd, r);
            return Ok(None);
        }
        self.err("a scalar float op outside the subset")
    }

    fn fp_3src(&mut self) -> Result<Flow, LiftErr> {
        let l = self.fp_width(self.f(22, 2))?;
        let (rd, rn, ra, rm) = (self.f(0, 5), self.f(5, 5), self.f(10, 5), self.f(16, 5));
        let (o1, o0) = (self.bit(21), self.bit(15));
        let (n, m, a) = (self.dag.mk_extract(self.vreg(rn), 0, l), self.dag.mk_extract(self.vreg(rm), 0, l), self.dag.mk_extract(self.vreg(ra), 0, l));
        // fmadd a+n·m, fmsub a−n·m, fnmadd −a−n·m, fnmsub −a+n·m
        let kind = FpOpKind::Fma { neg_prod: o0 != o1, neg_add: o1 };
        let r = self.dag.mk_fp(kind, l, &[n, m, a]);
        self.vset(rd, r);
        Ok(None)
    }

    /// Lane width of a vector op's `size` field; refuses 64-bit lanes in a 64-bit vector
    fn lane_w(&self, q: bool, allow_d: bool) -> Result<u16, LiftErr> {
        let size = self.f(22, 2);
        if size == 3 && (!q || !allow_d) {
            return self.err("a reserved lane size");
        }
        Ok(8 << size)
    }

    fn three_same(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        let (u, opc) = (self.bit(29), self.f(11, 5));
        let (n, m) = (self.vin(rn, q), self.vin(rm, q));
        if opc >= 0b11000 {
            return self.fp_three_same(q, u, opc, n, m);
        }
        let d = self.vin(rd, q);
        let r = match (opc, u) {
            (0b00011, _) => {
                let size = self.f(22, 2);
                match (u, size) {
                    (false, 0) => self.dag.mk_and(n, m),
                    (false, 1) => {
                        let nm = self.dag.mk_not(m);
                        self.dag.mk_and(n, nm)
                    }
                    (false, 2) => self.dag.mk_or(n, m),
                    (false, _) => {
                        let nm = self.dag.mk_not(m);
                        self.dag.mk_or(n, nm)
                    }
                    (true, 0) => self.dag.mk_xor(n, m),
                    (true, sel) => {
                        // bsl: d selects n over m; bit: m selects n over d; bif: m selects d over n
                        let (s, a, b) = match sel {
                            1 => (d, n, m),
                            2 => (m, n, d),
                            _ => (m, d, n),
                        };
                        let ns = self.dag.mk_not(s);
                        let x = self.dag.mk_and(s, a);
                        let y = self.dag.mk_and(ns, b);
                        self.dag.mk_or(x, y)
                    }
                }
            }
            (0b00110 | 0b00111, _) => {
                let l = self.lane_w(q, true)?;
                let ge = opc == 0b00111;
                lanes2(self.dag, n, m, l, |d, x, y| {
                    let lt = if u { d.mk_ult(x, y) } else { d.mk_slt(x, y) };
                    let t = if ge {
                        d.mk_not(lt)
                    } else {
                        let le = if u { d.mk_ule(x, y) } else { d.mk_sle(x, y) };
                        d.mk_not(le)
                    };
                    d.mk_sext(t, l)
                })
            }
            (0b01100 | 0b01101, _) => {
                let l = self.lane_w(q, false)?;
                let min = opc == 0b01101;
                lanes2(self.dag, n, m, l, |d, x, y| {
                    let lt = if u { d.mk_ult(x, y) } else { d.mk_slt(x, y) };
                    if min {
                        d.mk_ite(lt, x, y)
                    } else {
                        d.mk_ite(lt, y, x)
                    }
                })
            }
            (0b10100 | 0b10101 | 0b10111, _) => {
                let l = self.lane_w(q, opc == 0b10111)?;
                if opc == 0b10111 && u {
                    return self.err("a pairwise op outside the subset");
                }
                let mut all = lanes(self.dag, n, l);
                all.extend(lanes(self.dag, m, l));
                let out: Vec<BvId> = all
                    .chunks(2)
                    .map(|p| match opc {
                        0b10111 => self.dag.mk_add(p[0], p[1]),
                        _ => {
                            let lt = if u { self.dag.mk_ult(p[0], p[1]) } else { self.dag.mk_slt(p[0], p[1]) };
                            if opc == 0b10101 {
                                self.dag.mk_ite(lt, p[0], p[1])
                            } else {
                                self.dag.mk_ite(lt, p[1], p[0])
                            }
                        }
                    })
                    .collect();
                join(self.dag, &out)
            }
            (0b10000, _) => {
                let l = self.lane_w(q, true)?;
                lanes2(self.dag, n, m, l, |d, x, y| if u { d.mk_sub(x, y) } else { d.mk_add(x, y) })
            }
            (0b10001, _) => {
                let l = self.lane_w(q, true)?;
                lanes2(self.dag, n, m, l, |d, x, y| {
                    let t = if u {
                        d.mk_eq(x, y)
                    } else {
                        let a = d.mk_and(x, y);
                        let z = d.mk_const(l, 0);
                        d.mk_ne(a, z)
                    };
                    d.mk_sext(t, l)
                })
            }
            (0b10010, _) => {
                let l = self.lane_w(q, false)?;
                let p = lanes2(self.dag, n, m, l, |d, x, y| d.mk_mul(x, y));
                lanes2(self.dag, d, p, l, |d, x, y| if u { d.mk_sub(x, y) } else { d.mk_add(x, y) })
            }
            (0b10011, false) => {
                let l = self.lane_w(q, false)?;
                lanes2(self.dag, n, m, l, |d, x, y| d.mk_mul(x, y))
            }
            _ => return self.err("a three-same op outside the subset"),
        };
        self.vset(rd, r);
        Ok(None)
    }

    fn fp_three_same(&mut self, q: bool, u: bool, opc: u32, n: BvId, m: BvId) -> Result<Flow, LiftErr> {
        let (a, sz) = (self.bit(23), self.bit(22));
        if sz && !q {
            return self.err("a 64-bit float lane in a 64-bit vector");
        }
        let l: u16 = if sz { 64 } else { 32 };
        let rd = self.f(0, 5);
        let d = self.vin(rd, q);
        let r = match (u, a, opc) {
            (false, false, 0b11010) => lanes2(self.dag, n, m, l, |d, x, y| d.mk_fp(FpOpKind::FAdd, l, &[x, y])),
            (false, true, 0b11010) => lanes2(self.dag, n, m, l, |d, x, y| d.mk_fp(FpOpKind::FSub, l, &[x, y])),
            (true, false, 0b11011) => lanes2(self.dag, n, m, l, |d, x, y| d.mk_fp(FpOpKind::FMul, l, &[x, y])),
            (true, false, 0b11111) => lanes2(self.dag, n, m, l, |d, x, y| d.mk_fp(FpOpKind::FDiv, l, &[x, y])),
            (false, _, 0b11110) => lanes2(self.dag, n, m, l, |d, x, y| fminmax(d, if a { 1 } else { 0 }, x, y)),
            (false, _, 0b11000) => lanes2(self.dag, n, m, l, |d, x, y| fminmax(d, if a { 3 } else { 2 }, x, y)),
            (false, _, 0b11001) => {
                let (ln, lm, ld) = (lanes(self.dag, n, l), lanes(self.dag, m, l), lanes(self.dag, d, l));
                let out: Vec<BvId> = (0..ln.len()).map(|i| self.dag.mk_fp(FpOpKind::Fma { neg_prod: a, neg_add: false }, l, &[ln[i], lm[i], ld[i]])).collect();
                join(self.dag, &out)
            }
            (_, _, 0b11100) => {
                let cond = match (u, a) {
                    (false, false) => Cond::Eq,
                    (true, false) => Cond::Ge,
                    (true, true) => Cond::Gt,
                    _ => return self.err("a float compare outside the subset"),
                };
                lanes2(self.dag, n, m, l, |d, x, y| {
                    let t = d.mk_fp(FpOpKind::FCmp(cond), 1, &[x, y]);
                    d.mk_sext(t, l)
                })
            }
            (true, false, 0b11010) => {
                let mut all = lanes(self.dag, n, l);
                all.extend(lanes(self.dag, m, l));
                let out: Vec<BvId> = all.chunks(2).map(|p| self.dag.mk_fp(FpOpKind::FAdd, l, &[p[0], p[1]])).collect();
                join(self.dag, &out)
            }
            _ => return self.err("a float three-same op outside the subset"),
        };
        self.vset(rd, r);
        Ok(None)
    }

    fn three_diff(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        let (u, opc) = (self.bit(29), self.f(12, 4));
        let size = self.f(22, 2);
        if size == 3 {
            return self.err("a reserved long-op lane size");
        }
        let l: u16 = 8 << size;
        let half = |x: &mut Self, r: u32| {
            let v = x.vreg(r);
            x.dag.mk_extract(v, if q { 64 } else { 0 }, 64)
        };
        let (n, m) = (half(self, rn), half(self, rm));
        let ext = move |d: &mut Dag, v: BvId| if u { d.mk_zext(v, 2 * l) } else { d.mk_sext(v, 2 * l) };
        let (ln, lm) = (lanes(self.dag, n, l), lanes(self.dag, m, l));
        let d = self.vreg(rd);
        let ld = lanes(self.dag, d, 2 * l);
        let out: Vec<BvId> = match opc {
            0b0000 | 0b0010 | 0b1100 | 0b1000 | 0b1010 => (0..ln.len())
                .map(|i| {
                    let (x, y) = (ext(self.dag, ln[i]), ext(self.dag, lm[i]));
                    match opc {
                        0b0000 => self.dag.mk_add(x, y),
                        0b0010 => self.dag.mk_sub(x, y),
                        0b1100 => self.dag.mk_mul(x, y),
                        0b1000 => {
                            let p = self.dag.mk_mul(x, y);
                            self.dag.mk_add(ld[i], p)
                        }
                        _ => {
                            let p = self.dag.mk_mul(x, y);
                            self.dag.mk_sub(ld[i], p)
                        }
                    }
                })
                .collect(),
            _ => return self.err("a three-different op outside the subset"),
        };
        let r = join(self.dag, &out);
        self.vset(rd, r);
        Ok(None)
    }

    fn two_misc(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn) = (self.f(0, 5), self.f(5, 5));
        let (u, size, opc) = (self.bit(29), self.f(22, 2), self.f(12, 5));
        let n = self.vin(rn, q);
        let r = match (u, opc) {
            (_, 0b00000) | (false, 0b00001) => {
                // rev64 (u0, op 0), rev32 (u1, op 0), rev16 (u0, op 1)
                let container: u16 = match (u, opc) {
                    (false, 0) => 64,
                    (true, _) => 32,
                    _ => 16,
                };
                let l: u16 = 8 << size;
                if l >= container {
                    return self.err("a reserved rev lane size");
                }
                rev_lanes(self.dag, n, l, container)
            }
            (_, 0b00010) => {
                let l = self.lane_w(true, false)?;
                let ln = lanes(self.dag, n, l);
                let out: Vec<BvId> = ln
                    .chunks(2)
                    .map(|p| {
                        let (a, b) = if u { (self.dag.mk_zext(p[0], 2 * l), self.dag.mk_zext(p[1], 2 * l)) } else { (self.dag.mk_sext(p[0], 2 * l), self.dag.mk_sext(p[1], 2 * l)) };
                        self.dag.mk_add(a, b)
                    })
                    .collect();
                join(self.dag, &out)
            }
            (false, 0b00101) if size == 0 => lanes1(self.dag, n, 8, |d, x| d.mk_popcnt(x)),
            (true, 0b00101) if size == 0 => self.dag.mk_not(n),
            (true, 0b00101) if size == 1 => lanes1(self.dag, n, 8, |d, x| d.mk_bitrev(x)),
            (_, 0b01011) => {
                let l = self.lane_w(q, true)?;
                lanes1(self.dag, n, l, |d, x| {
                    let neg = d.mk_neg(x);
                    if u {
                        neg
                    } else {
                        let z = d.mk_const(l, 0);
                        let lt = d.mk_slt(x, z);
                        d.mk_ite(lt, neg, x)
                    }
                })
            }
            (_, 0b01000 | 0b01001) | (false, 0b01010) => {
                let l = self.lane_w(q, true)?;
                lanes1(self.dag, n, l, |d, x| {
                    let z = d.mk_const(l, 0);
                    let t = match (u, opc) {
                        (false, 0b01000) => d.mk_slt(z, x),
                        (false, 0b01001) => d.mk_eq(x, z),
                        (false, _) => d.mk_slt(x, z),
                        (true, 0b01000) => d.mk_sle(z, x),
                        (true, _) => d.mk_sle(x, z),
                    };
                    d.mk_sext(t, l)
                })
            }
            (false, 0b10010) => {
                // xtn / xtn2: narrow each lane to its low half
                let l = self.lane_w(true, false)? * 2;
                let full = self.vreg(rn);
                let narrow: Vec<BvId> = lanes(self.dag, full, l).into_iter().map(|x| self.dag.mk_extract(x, 0, l / 2)).collect();
                let low = join(self.dag, &narrow);
                let r = if q {
                    let keep = self.dag.mk_extract(self.vreg(rd), 0, 64);
                    self.dag.mk_concat(low, keep)
                } else {
                    low
                };
                self.vset(rd, r);
                return Ok(None);
            }
            (_, 0b01111 | 0b11111) if size >= 2 => {
                let l: u16 = if size == 3 { 64 } else { 32 };
                if l == 64 && !q {
                    return self.err("a 64-bit float lane in a 64-bit vector");
                }
                match (u, opc) {
                    (false, 0b01111) => lanes1(self.dag, n, l, |d, x| d.mk_fabs(x)),
                    (true, 0b01111) => lanes1(self.dag, n, l, |d, x| d.mk_fneg(x)),
                    (true, _) => lanes1(self.dag, n, l, |d, x| d.mk_fp(FpOpKind::FSqrt, l, &[x])),
                    _ => return self.err("a float two-register op outside the subset"),
                }
            }
            _ => return self.err("a two-register op outside the subset"),
        };
        self.vset(rd, r);
        Ok(None)
    }

    fn across(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn) = (self.f(0, 5), self.f(5, 5));
        let (u, size, opc) = (self.bit(29), self.f(22, 2), self.f(12, 5));
        if size == 3 || (size == 2 && !q) {
            return self.err("a reserved across-lanes size");
        }
        let l: u16 = 8 << size;
        let n = self.vin(rn, q);
        let ln = lanes(self.dag, n, l);
        let r = match opc {
            0b11011 if !u => ln[1..].iter().fold(ln[0], |acc, &x| self.dag.mk_add(acc, x)),
            0b00011 => {
                let ext: Vec<BvId> = ln.iter().map(|&x| if u { self.dag.mk_zext(x, 2 * l) } else { self.dag.mk_sext(x, 2 * l) }).collect();
                ext[1..].iter().fold(ext[0], |acc, &x| self.dag.mk_add(acc, x))
            }
            0b01010 | 0b11010 => {
                let min = opc == 0b11010;
                ln[1..].iter().fold(ln[0], |acc, &x| {
                    let lt = if u { self.dag.mk_ult(acc, x) } else { self.dag.mk_slt(acc, x) };
                    if min {
                        self.dag.mk_ite(lt, acc, x)
                    } else {
                        self.dag.mk_ite(lt, x, acc)
                    }
                })
            }
            _ => return self.err("an across-lanes op outside the subset"),
        };
        self.vset(rd, r);
        Ok(None)
    }

    fn copy(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn) = (self.f(0, 5), self.f(5, 5));
        let (op, imm5, imm4) = (self.bit(29), self.f(16, 5), self.f(11, 4));
        let (size, idx) = self.elem_index(imm5)?;
        let l: u16 = 8 << size;
        let total: u16 = if q { 128 } else { 64 };
        match (op, imm4) {
            (false, 0) | (false, 1) => {
                if size == 3 && !q {
                    return self.err("dup of a 64-bit lane into a 64-bit vector");
                }
                let x = if imm4 == 0 {
                    if idx >= 128 / l {
                        return self.err("an element index past the vector");
                    }
                    self.dag.mk_extract(self.vreg(rn), idx * l, l)
                } else {
                    let g = self.get(rn, 64, false)?;
                    self.dag.mk_extract(g, 0, l)
                };
                let all = vec![x; (total / l) as usize];
                let r = join(self.dag, &all);
                self.vset(rd, r);
            }
            (false, 5) | (false, 7) => {
                let signed = imm4 == 5;
                let ok = if signed { size < 2 || (size == 2 && q) } else { (size < 3 && !q) || (size == 3 && q) };
                if !ok {
                    return self.err("a reserved smov/umov size");
                }
                let x = self.dag.mk_extract(self.vreg(rn), idx * l, l);
                let gw: u16 = if q { 64 } else { 32 };
                let v = if signed { self.dag.mk_sext(x, gw) } else { self.dag.mk_zext(x, gw) };
                self.set(rd, gw, v)?;
            }
            (false, 3) if q => {
                let g = self.get(rn, 64, false)?;
                let x = self.dag.mk_extract(g, 0, l);
                let r = insert_lane(self.dag, self.vreg(rd), x, idx, l);
                self.vset(rd, r);
            }
            (true, _) if q => {
                let src = (imm4 >> size) as u16;
                let x = self.dag.mk_extract(self.vreg(rn), src * l, l);
                let r = insert_lane(self.dag, self.vreg(rd), x, idx, l);
                self.vset(rd, r);
            }
            _ => return self.err("a copy op outside the subset"),
        }
        Ok(None)
    }

    fn permute(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        let l = self.lane_w(q, true)?;
        let (n, m) = (self.vin(rn, q), self.vin(rm, q));
        let (ln, lm) = (lanes(self.dag, n, l), lanes(self.dag, m, l));
        let k = ln.len();
        let out: Vec<BvId> = match self.f(12, 3) {
            1 | 5 => {
                let odd = self.f(12, 3) == 5;
                ln.iter().chain(&lm).copied().skip(odd as usize).step_by(2).collect()
            }
            2 | 6 => {
                let o = (self.f(12, 3) == 6) as usize;
                (0..k / 2).flat_map(|i| [ln[2 * i + o], lm[2 * i + o]]).collect()
            }
            3 | 7 => {
                let base = if self.f(12, 3) == 7 { k / 2 } else { 0 };
                (0..k / 2).flat_map(|i| [ln[base + i], lm[base + i]]).collect()
            }
            _ => return self.err("an unallocated permute"),
        };
        let r = join(self.dag, &out);
        self.vset(rd, r);
        Ok(None)
    }

    /// tbl / tbx: byte lookups in 1 to 4 consecutive table registers
    fn tbl(&mut self, q: bool, tbx: bool) -> Result<Flow, LiftErr> {
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        let regs = self.f(13, 2) + 1;
        let table: Vec<BvId> = (0..regs).map(|i| self.vreg((rn + i) % 32)).collect();
        let idx = self.vin(rm, q);
        let old = self.vin(rd, q);
        let (li, lo) = (lanes(self.dag, idx, 8), lanes(self.dag, old, 8));
        let out: Vec<BvId> = li
            .iter()
            .zip(&lo)
            .map(|(&i, &o)| {
                let mut r = if tbx { o } else { self.dag.mk_const(8, 0) };
                let low = self.dag.mk_extract(i, 0, 4);
                let hi = self.dag.mk_extract(i, 4, 4);
                for (j, &t) in table.iter().enumerate().rev() {
                    let sel = byte_select(self.dag, t, low);
                    let jk = self.dag.mk_const(4, j as u128);
                    let here = self.dag.mk_eq(hi, jk);
                    r = self.dag.mk_ite(here, sel, r);
                }
                r
            })
            .collect();
        let r = join(self.dag, &out);
        self.vset(rd, r);
        Ok(None)
    }

    /// movi / mvni / orr / bic (vector, immediate) and fmov (vector, immediate)
    fn mod_imm(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let rd = self.f(0, 5);
        let (op, cmode, o2) = (self.bit(29), self.f(12, 4), self.bit(11));
        if o2 {
            return self.err("an fmov of a half-precision immediate");
        }
        let imm8 = self.f(16, 3) << 5 | self.f(5, 5);
        let Some(imm) = simd_expand(op, cmode, imm8, q) else { return self.err("a reserved SIMD immediate") };
        let total: u16 = if q { 128 } else { 64 };
        let lane = self.k(64, imm as u128);
        let full = if q { self.dag.mk_concat(lane, lane) } else { lane };
        // orr / bic: cmode 0xx1 or 10x1
        let r = if cmode & 1 == 1 && cmode < 12 {
            let d = self.vin(rd, q);
            if op {
                let n = self.dag.mk_not(full);
                self.dag.mk_and(d, n)
            } else {
                self.dag.mk_or(d, full)
            }
        } else if op && cmode < 14 {
            self.dag.mk_not(full)
        } else {
            full
        };
        debug_assert_eq!(self.dag.width(r), total);
        self.vset(rd, r);
        Ok(None)
    }

    fn shift_imm(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn) = (self.f(0, 5), self.f(5, 5));
        let (u, immh, immb, opc) = (self.bit(29), self.f(19, 4), self.f(16, 3), self.f(11, 5));
        let size = 31 - immh.leading_zeros();
        let l: u16 = 8 << size;
        let raw = immh << 3 | immb;
        let (right, left) = (2 * l as u32 - raw, raw - l as u32);
        if opc == 0b10100 {
            if size == 3 {
                return self.err("a reserved shift-long size");
            }
            let v = self.vreg(rn);
            let half = self.dag.mk_extract(v, if q { 64 } else { 0 }, 64);
            let r = lanes1(self.dag, half, l, |d, x| {
                let e = if u { d.mk_zext(x, 2 * l) } else { d.mk_sext(x, 2 * l) };
                let k = d.mk_const(2 * l, left as u128);
                d.mk_shl(e, k)
            });
            self.vset(rd, r);
            return Ok(None);
        }
        if size == 3 && !q {
            return self.err("a 64-bit lane shift in a 64-bit vector");
        }
        let n = self.vin(rn, q);
        let r = match (u, opc) {
            (_, 0b00000) | (_, 0b00010) => {
                // ushr by the lane width gives 0, sshr gives the sign
                let sh = lanes1(self.dag, n, l, |d, x| {
                    if u {
                        let k = d.mk_const(l, right as u128);
                        d.mk_lshr(x, k)
                    } else {
                        let k = d.mk_const(l, right.min(l as u32 - 1) as u128);
                        d.mk_ashr(x, k)
                    }
                });
                if opc == 0b00010 {
                    let d = self.vin(rd, q);
                    lanes2(self.dag, d, sh, l, |d, x, y| d.mk_add(x, y))
                } else {
                    sh
                }
            }
            (false, 0b01010) => lanes1(self.dag, n, l, |d, x| {
                let k = d.mk_const(l, left as u128);
                d.mk_shl(x, k)
            }),
            _ => return self.err("a shift-by-immediate op outside the subset"),
        };
        self.vset(rd, r);
        Ok(None)
    }

    /// sdot / udot (vector): each 32-bit lane plus four byte products
    fn dot(&mut self, q: bool) -> Result<Flow, LiftErr> {
        let (rd, rn, rm) = (self.f(0, 5), self.f(5, 5), self.f(16, 5));
        let u = self.bit(29);
        let (n, m, d) = (self.vin(rn, q), self.vin(rm, q), self.vin(rd, q));
        let (ln, lm, ld) = (lanes(self.dag, n, 8), lanes(self.dag, m, 8), lanes(self.dag, d, 32));
        let out: Vec<BvId> = (0..ld.len())
            .map(|i| {
                let mut acc = ld[i];
                for k in 0..4 {
                    let (x, y) = (ln[4 * i + k], lm[4 * i + k]);
                    let (x, y) = if u { (self.dag.mk_zext(x, 32), self.dag.mk_zext(y, 32)) } else { (self.dag.mk_sext(x, 32), self.dag.mk_sext(y, 32)) };
                    let p = self.dag.mk_mul(x, y);
                    acc = self.dag.mk_add(acc, p);
                }
                acc
            })
            .collect();
        let r = join(self.dag, &out);
        self.vset(rd, r);
        Ok(None)
    }
}

/// DecodeBitMasks: (wmask, tmask) of `size` bits; `None` when reserved
fn bit_masks(n: u32, imms: u32, immr: u32, immediate: bool, size: u32) -> Option<(u64, u64)> {
    let combined = (n << 6) | (!imms & 0x3F);
    if combined < 2 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    let esize = 1u32 << len;
    if esize > size {
        return None;
    }
    let levels = esize - 1;
    if immediate && imms & levels == levels {
        return None;
    }
    let (s, r) = (imms & levels, immr & levels);
    let d = s.wrapping_sub(r) & levels;
    let ones = |k: u32| if k >= 64 { u64::MAX } else { (1u64 << k) - 1 };
    let ror = |x: u64, r: u32| if r == 0 { x } else { ((x >> r) | (x << (esize - r))) & ones(esize) };
    let rep = |x: u64| (0..size / esize).fold(0u64, |acc, i| acc | x << (i * esize));
    Some((rep(ror(ones(s + 1), r)), rep(ones(d + 1))))
}

/// VFPExpandImm
fn vfp_expand(imm8: u32, l: u16) -> u128 {
    let (sign, b6, b54, frac) = ((imm8 >> 7) as u128, (imm8 >> 6 & 1) as u128, (imm8 >> 4 & 3) as u128, (imm8 & 15) as u128);
    let e: u32 = if l == 32 { 8 } else { 11 };
    let f = l as u32 - e - 1;
    let rep = if b6 == 1 { (1u128 << (e - 3)) - 1 } else { 0 };
    let exp = (1 - b6) << (e - 1) | rep << 2 | b54;
    sign << (l - 1) | exp << f | frac << (f - 4)
}

/// AdvSIMDExpandImm: the 64-bit pattern; `None` when reserved
fn simd_expand(op: bool, cmode: u32, imm8: u32, q: bool) -> Option<u64> {
    let i = imm8 as u64;
    let rep32 = |x: u64| x | x << 32;
    let rep16 = |x: u64| rep32(x | x << 16);
    Some(match cmode >> 1 {
        0..=3 => rep32(i << (8 * (cmode >> 1))),
        4 | 5 => rep16(i << (8 * (cmode >> 1 & 1))),
        6 => rep32(if cmode & 1 == 0 { i << 8 | 0xFF } else { i << 16 | 0xFFFF }),
        _ => match (cmode & 1, op) {
            (0, false) => i * 0x0101_0101_0101_0101,
            (0, true) => (0..8).fold(0u64, |acc, b| acc | if i >> b & 1 == 1 { 0xFF << (8 * b) } else { 0 }),
            (_, false) => rep32(vfp_expand(imm8, 32) as u64),
            (_, true) if q => vfp_expand(imm8, 64) as u64,
            _ => return None,
        },
    })
}

/// Reverses the order of `l`-bit lanes inside each `container`-bit group
fn rev_lanes(d: &mut Dag, v: BvId, l: u16, container: u16) -> BvId {
    let ls = lanes(d, v, l);
    let per = (container / l) as usize;
    let out: Vec<BvId> = ls.chunks(per).flat_map(|c| c.iter().rev().copied().collect::<Vec<_>>()).collect();
    join(d, &out)
}

/// Byte-reverses each `container`-bit group of a scalar (rev16, rev32)
fn rev_in(d: &mut Dag, v: BvId, container: u16) -> BvId {
    let groups = lanes(d, v, container);
    let out: Vec<BvId> = groups.into_iter().map(|g| d.mk_bswap(g)).collect();
    join(d, &out)
}

/// `v` with lane `idx` (`l` bits) replaced by `x`
fn insert_lane(d: &mut Dag, v: BvId, x: BvId, idx: u16, l: u16) -> BvId {
    let mut ls = lanes(d, v, l);
    ls[idx as usize] = x;
    join(d, &ls)
}

/// Float bits: `(is NaN, is signalling NaN)`
fn nan_class(d: &mut Dag, x: BvId) -> (BvId, BvId) {
    let l = d.width(x);
    let mbits: u16 = if l == 32 { 23 } else { 52 };
    let abs = d.mk_fabs(x);
    let inf = d.mk_const(l, ((1u128 << (l - 1 - mbits)) - 1) << mbits);
    let nan = d.mk_ult(inf, abs);
    let quiet = d.mk_extract(x, mbits - 1, 1);
    let nq = d.mk_not(quiet);
    (nan, d.mk_and(nan, nq))
}

/// A NaN made quiet
fn quieten(d: &mut Dag, x: BvId) -> BvId {
    let l = d.width(x);
    let q = d.mk_const(l, 1u128 << (if l == 32 { 22 } else { 51 }));
    d.mk_or(x, q)
}

/// AArch64 `fmax` (0), `fmin` (1), `fmaxnm` (2), `fminnm` (3) with FPCR.DN = 0: a NaN operand
/// propagates (signalling ones first, made quiet), except that the "nm" forms treat a single
/// quiet NaN as missing; equal operands give `a & b` (max) or `a | b` (min), which picks +0 or −0
/// for two zeros; otherwise the exact ordered choice
fn fminmax(d: &mut Dag, op: u32, a: BvId, b: BvId) -> BvId {
    let (an, asn) = nan_class(d, a);
    let (bn, bsn) = nan_class(d, b);
    let (qa, qb) = (quieten(d, a), quieten(d, b));
    // FPProcessNaNs: a signalling NaN first (a before b), then a quiet one (a before b)
    let pick_b = d.mk_ite(an, qa, qb);
    let pick_bs = d.mk_ite(bsn, qb, pick_b);
    let nan_result = d.mk_ite(asn, qa, pick_bs);
    let min = op & 1 == 1;
    let eq = d.mk_fp(FpOpKind::FCmp(Cond::Eq), 1, &[a, b]);
    let tie = if min { d.mk_or(a, b) } else { d.mk_and(a, b) };
    let l = d.width(a);
    let ordered = match (op >= 2, min) {
        (false, false) => d.mk_fp(FpOpKind::FMaxGt, l, &[a, b]),
        (false, true) => d.mk_fp(FpOpKind::FMinLt, l, &[a, b]),
        (true, false) => d.mk_fp(FpOpKind::FMaxNum, l, &[a, b]),
        (true, true) => d.mk_fp(FpOpKind::FMinNum, l, &[a, b]),
    };
    let numeric = d.mk_ite(eq, tie, ordered);
    let any_nan = d.mk_or(an, bn);
    let r = d.mk_ite(any_nan, nan_result, numeric);
    if op < 2 {
        return r;
    }
    // a single quiet NaN gives the other operand
    let (aq, bq) = {
        let nas = d.mk_not(asn);
        let nbs = d.mk_not(bsn);
        (d.mk_and(an, nas), d.mk_and(bn, nbs))
    };
    let (nbn, nan_) = (d.mk_not(bn), d.mk_not(an));
    let only_a = d.mk_and(aq, nbn);
    let only_b = d.mk_and(bq, nan_);
    let r = d.mk_ite(only_b, a, r);
    d.mk_ite(only_a, b, r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bv::{BvNode, VAR_FREE};
    use std::collections::HashMap;

    const RET: u32 = 0xD65F_03C0;

    /// The words lifted with `x0` pointing at a 16-byte buffer when `buf` says whether it is
    /// writable
    fn lift_words(words: &[u32], buf: Option<bool>) -> Result<Vec<Leaf>, LiftErr> {
        let mut d = Dag::new();
        let mut st = entry_state(&mut d);
        if let Some(writable) = buf {
            let len = d.mk_const(64, 16);
            let r = st.add_region(&mut d, VAR_FREE, 16, len, writable, 16);
            st.gpr[0] = SymState::region_ptr(&mut d, r);
        }
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        lift(&mut d, st, &code, &LiftLimits::default())
    }

    #[track_caller]
    fn refused_at(words: &[u32], buf: Option<bool>, at: usize) {
        match lift_words(words, buf) {
            Err(LiftErr::Unsupported { offset, .. }) => assert_eq!(offset, at, "{:08x?}", words),
            other => panic!("{:08x?}: expected a refusal, got {:?}", words, other.map(|l| l.len())),
        }
    }

    /// `addp d0, v1.2d; fmov x0, d0`: both lanes of v1 added into x0 and d0, v0's upper half
    /// zeroed; on AArch64 the assembler agrees on the encoding (the processor's own answer is
    /// `superopt::tests`' Gate 2 run of a vector sum ending in it)
    #[test]
    fn scalar_addp_adds_the_two_lanes() {
        let words = [0x5EF1_B820, 0x9E66_0000, RET];
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        #[cfg(target_arch = "aarch64")]
        {
            use crate::asm;
            let out = asm::assemble(asm::Arch::host(), asm::Format::host(), asm::Kind::Global, &[asm::Piece::Text("addp d0, v1.2d\nfmov x0, d0\nret\n".to_string())], &[], false).unwrap();
            assert_eq!(out.sections.into_iter().find(|s| s.exec).unwrap().bytes, code);
        }
        let mut d = Dag::new();
        let st = entry_state(&mut d);
        let BvNode::Var { id: v1, .. } = d.node(st.vec[1]) else { panic!("v1 starts as a variable") };
        let leaves = lift(&mut d, st, &code, &LiftLimits::default()).unwrap();
        let [leaf] = leaves.as_slice() else { panic!("one path") };
        let Val::Bits(x0) = leaf.state.gpr[0] else { panic!("x0 holds bits") };
        let v0 = leaf.state.vec[0];
        let mut seed = 0x0123_4567_89ab_cdefu64;
        let mut cases: Vec<(u64, u64)> = vec![(0, 0), (u64::MAX, 1), (u64::MAX, u64::MAX), (1 << 63, 1 << 63), (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210)];
        for _ in 0..64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            cases.push((seed, seed.rotate_left(29) ^ 0x5555_5555_5555_5555));
        }
        for (lo, hi) in cases {
            let env: HashMap<u16, u128> = [(v1, (hi as u128) << 64 | lo as u128)].into_iter().collect();
            let got = d.eval(x0, &env);
            assert_eq!(got, Some(lo.wrapping_add(hi) as u128), "{:#x} + {:#x}", lo, hi);
            assert_eq!(d.eval(v0, &env), got);
        }
        // the other sizes are reserved
        refused_at(&[0x5EB1_B820, RET], None, 0);
        refused_at(&[0x5E31_B820, RET], None, 0);
    }

    #[test]
    fn fails_closed() {
        for w in [
            0x5800_0040, // ldr x0, <literal>
            0xC85F_7C20, // ldxr x0, [x1]
            0xD53B_4200, // mrs x0, nzcv
            0xD63F_0020, // blr x1
            0x9400_0001, // bl
            0x9E78_0000, // fcvtzs x0, d0
            0xF940_0000, // ldr x0, [x0] with x0 a plain integer
        ] {
            refused_at(&[w, RET], None, 0);
        }
        refused_at(&[0xD503_201F, 0xD503_201F, 0xD53B_4200, RET], None, 8);
        // CONSTRAINED UNPREDICTABLE forms: ldp x2, x2, [x0] and ldr x0, [x0], #8
        refused_at(&[0xA940_0802, RET], Some(false), 0);
        refused_at(&[0xF840_8400, RET], Some(false), 0);
        // cut words, running off the end, branches leaving the code
        let mut d = Dag::new();
        let st = entry_state(&mut d);
        assert_eq!(lift(&mut d, st, &[0x1F, 0x20, 0x03], &LiftLimits::default()).unwrap_err(), LiftErr::Truncated { offset: 0 });
        assert_eq!(lift_words(&[0xD503_201F], None).unwrap_err(), LiftErr::Truncated { offset: 4 });
        assert_eq!(lift_words(&[0x1400_0002, RET], None).unwrap_err(), LiftErr::InvalidBranchTarget { offset: 0, target: 8 });
        assert_eq!(lift_words(&[0x17FF_FFFF, RET], None).unwrap_err(), LiftErr::InvalidBranchTarget { offset: 0, target: -4 });
        // faults: ret through a register without the return address, sp not restored, a store
        // into a read-only buffer
        assert!(matches!(lift_words(&[0xD65F_0020], None), Err(LiftErr::MemoryFault(_))));
        assert!(matches!(lift_words(&[0xD100_43FF, RET], None), Err(LiftErr::MemoryFault(_))));
        assert!(matches!(lift_words(&[0xF900_0001, RET], Some(false)), Err(LiftErr::MemoryFault(_))));
        assert_eq!(lift_words(&[0xF900_0001, RET], Some(true)).unwrap().len(), 1);
        // a loop whose exit is never constant: subs x1, x1, #1; b.ne -4; ret
        assert!(matches!(lift_words(&[0xF100_0421, 0x54FF_FFE1, RET], None), Err(LiftErr::Unsupported { .. })));
    }
}
