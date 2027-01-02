//! x86-64 machine code to bitvector terms, decoded straight from the bytes (never from
//! disassembly text). Fail-closed: every prefix, opcode, VEX field, addressing mode or flag
//! effect outside the modeled subset is [`LiftErr::Unsupported`], and so is a flag an earlier
//! instruction left undefined when something reads it.
//!
//! Modeled exactly: 8/16/32/64-bit register views (32-bit writes zero the upper half, 8- and
//! 16-bit writes keep it, `ah`..`bh` without REX); CF ZF SF OF PF of the ALU, shift, rotate,
//! multiply, bit-count and BMI instructions as the SDM defines them (a shift or rotate by a
//! masked count of 0 changes no flag; OF after a multi-bit shift, SF/ZF/PF after `imul`, and
//! the like are undefined); memory operands as `base + index·scale + disp` on a pointer
//! ([`Val::Ptr`]) with a bounds (and, for aligned forms, alignment) obligation per access; SSE2
//! to SSE4.1, AVX and AVX2 (legacy encodings keep bits 128..256 of the destination, VEX.128
//! zeroes them) with float arithmetic as exact-IEEE [`FpOpKind`] atoms. Not modeled: EVEX, x87,
//! MMX, string ops, calls, indirect jumps, `div`, conversions, rip-relative operands.

use super::dag::{mask, BvId, Dag, FpOpKind, SymPtr};
use super::{explore, Leaf, LiftErr, LiftLimits, StepOutcome, SymState, Val, STACK_BYTES};
use crate::rir::Cond;

/// rsp's encoding number
pub const RSP: usize = 4;
pub const RBP: usize = 5;

/// The state on entry: fresh registers and flags, rsp 8 bytes below the top of the stack region,
/// where the return address is
pub fn entry_state(dag: &mut Dag) -> SymState {
    let mut st = SymState::fresh(dag, 16, 16, 16, RSP, STACK_BYTES as u64 - 8);
    let Val::Ptr(sp) = st.gpr[RSP] else { unreachable!("the stack pointer is a pointer") };
    st.ret_addr = dag.mk_load(st.mem, sp, 8);
    st
}

/// Every path from offset 0 to a `ret`
pub fn lift(dag: &mut Dag, entry: SymState, code: &[u8], limits: &LiftLimits) -> Result<Vec<Leaf>, LiftErr> {
    explore(dag, entry, code, limits, step)
}

/// Decodes and runs the instruction at `at`
pub fn step(dag: &mut Dag, st: &mut SymState, code: &[u8], at: usize) -> Result<StepOutcome, LiftErr> {
    let mut x = X { dag, st, d: Dec { code, at, pos: at }, rex: 0, osz: false, rep: 0, seg: false, dup: false, vex: None };
    let flow = x.insn()?;
    if x.d.pos - at > 15 {
        return Err(LiftErr::unsupported(at, "an instruction longer than 15 bytes"));
    }
    Ok(flow.unwrap_or(StepOutcome::Next(x.d.pos)))
}

const REG64: [&str; 16] = ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"];

struct Dec<'a> {
    code: &'a [u8],
    at: usize,
    pos: usize,
}

impl Dec<'_> {
    fn peek(&self) -> Result<u8, LiftErr> {
        self.code.get(self.pos).copied().ok_or(LiftErr::Truncated { offset: self.at })
    }

    fn u8(&mut self) -> Result<u8, LiftErr> {
        let b = self.peek()?;
        self.pos += 1;
        Ok(b)
    }

    /// `n` (1, 2, 4 or 8) little-endian bytes, sign-extended
    fn imm(&mut self, n: usize) -> Result<i64, LiftErr> {
        let mut v = 0u64;
        for k in 0..n {
            v |= (self.u8()? as u64) << (8 * k);
        }
        let s = 64 - 8 * n as u32;
        Ok(((v << s) as i64) >> s)
    }
}

#[derive(Clone, Copy)]
struct Vex {
    r: bool,
    x: bool,
    b: bool,
    w: bool,
    /// The extra source register (already un-inverted; 0 when unused)
    vvvv: u8,
    l: bool,
}

#[derive(Clone, Copy)]
struct Mem {
    base: Option<u8>,
    index: Option<u8>,
    scale: u8,
    disp: i64,
    rip: bool,
}

#[derive(Clone, Copy)]
enum Rm {
    Reg(u8),
    Mem(Mem),
}

/// How a vector instruction writes its destination
#[derive(Clone, Copy, PartialEq, Eq)]
enum Enc {
    /// Legacy SSE: bits 0..128, the rest kept
    Legacy,
    /// VEX.128: bits 0..128, the rest zeroed
    V128,
    /// VEX.256: all 256 bits
    V256,
}

/// A 128-bit integer operation applied lane by lane (per 128-bit half on VEX.256)
#[derive(Clone, Copy)]
enum IOp {
    Add(u16),
    Sub(u16),
    AddSat(u16, bool),
    SubSat(u16, bool),
    MulLo(u16),
    MulHi(bool),
    MulUdq,
    Min(u16, bool),
    Max(u16, bool),
    And,
    AndN,
    Or,
    Xor,
    CmpEq(u16),
    CmpGt(u16),
    Avg(u16),
    UnpL(u16),
    UnpH(u16),
    Pack(u16, bool),
    Shufb,
    Maddwd,
    Maddubsw,
    Sadbw,
    Abs(u16),
}

struct X<'a, 'c> {
    dag: &'a mut Dag,
    st: &'a mut SymState,
    d: Dec<'c>,
    rex: u8,
    osz: bool,
    rep: u8,
    seg: bool,
    dup: bool,
    vex: Option<Vex>,
}

type Flow = Option<StepOutcome>;

impl X<'_, '_> {
    fn err<T>(&self, detail: impl Into<String>) -> Result<T, LiftErr> {
        Err(LiftErr::unsupported(self.d.at, detail))
    }

    fn k(&mut self, w: u16, v: u128) -> BvId {
        self.dag.mk_const(w, v)
    }

    fn rex_w(&self) -> bool {
        self.vex.map_or(self.rex & 8 != 0, |v| v.w)
    }

    fn ext_r(&self) -> u8 {
        self.vex.map_or(self.rex >> 2 & 1, |v| v.r as u8)
    }

    fn ext_x(&self) -> u8 {
        self.vex.map_or(self.rex >> 1 & 1, |v| v.x as u8)
    }

    fn ext_b(&self) -> u8 {
        self.vex.map_or(self.rex & 1, |v| v.b as u8)
    }

    /// The operand size of a non-byte integer instruction
    fn osize(&self) -> u16 {
        if self.rex_w() {
            64
        } else if self.osz {
            16
        } else {
            32
        }
    }

    /// Refuses the prefixes only a nop may carry
    fn plain(&self) -> Result<(), LiftErr> {
        if self.seg || self.dup {
            return self.err("a segment or repeated prefix");
        }
        Ok(())
    }

    fn modrm(&mut self) -> Result<(u8, Rm), LiftErr> {
        let m = self.d.u8()?;
        let (md, reg, rm) = (m >> 6, (m >> 3) & 7, m & 7);
        let reg = reg | self.ext_r() << 3;
        if md == 3 {
            return Ok((reg, Rm::Reg(rm | self.ext_b() << 3)));
        }
        let mut mem = Mem { base: None, index: None, scale: 1, disp: 0, rip: false };
        if rm == 4 {
            let sib = self.d.u8()?;
            let (ss, idx, base) = (sib >> 6, (sib >> 3) & 7 | self.ext_x() << 3, sib & 7);
            if idx != 4 {
                mem.index = Some(idx);
                mem.scale = 1 << ss;
            }
            if base == 5 && md == 0 {
                mem.disp = self.d.imm(4)?;
            } else {
                mem.base = Some(base | self.ext_b() << 3);
            }
        } else if rm == 5 && md == 0 {
            mem.rip = true;
            mem.disp = self.d.imm(4)?;
        } else {
            mem.base = Some(rm | self.ext_b() << 3);
        }
        match md {
            1 => mem.disp = self.d.imm(1)?,
            2 => mem.disp = self.d.imm(4)?,
            _ => {}
        }
        Ok((reg, Rm::Mem(mem)))
    }

    fn modrm_reg_only(&mut self) -> Result<(u8, u8), LiftErr> {
        match self.modrm()? {
            (reg, Rm::Reg(rm)) => Ok((reg, rm)),
            _ => self.err("a memory operand where only a register is encodable"),
        }
    }

    // ---- addresses and general registers

    /// `base + index·scale + disp`: a pointer when one of them is
    fn ea(&mut self, m: &Mem) -> Result<Val, LiftErr> {
        if m.rip {
            return self.err("a rip-relative operand");
        }
        let mut ptr: Option<u16> = None;
        let mut sum = self.k(64, m.disp as u64 as u128);
        for (reg, scale) in [(m.base, 1u8), (m.index, m.scale)] {
            let Some(r) = reg else { continue };
            let term = match self.st.gpr[r as usize] {
                Val::Bits(v) => v,
                Val::Ptr(p) if scale == 1 && ptr.is_none() => {
                    ptr = Some(p.region);
                    p.off
                }
                Val::Ptr(_) => return self.err(format!("a pointer in {} scaled or added to another pointer", REG64[r as usize])),
            };
            let s = self.k(64, scale as u128);
            let t = self.dag.mk_mul(term, s);
            sum = self.dag.mk_add(sum, t);
        }
        Ok(match ptr {
            Some(region) => Val::Ptr(SymPtr { region, off: sum }),
            None => Val::Bits(sum),
        })
    }

    fn addr(&mut self, m: &Mem) -> Result<SymPtr, LiftErr> {
        match self.ea(m)? {
            Val::Ptr(p) => Ok(p),
            Val::Bits(_) => self.err("an address without pointer provenance"),
        }
    }

    fn bits64(&self, r: u8) -> Result<BvId, LiftErr> {
        match self.st.gpr[r as usize] {
            Val::Bits(v) => Ok(v),
            Val::Ptr(_) => self.err(format!("the pointer in {} used as an integer", REG64[r as usize])),
        }
    }

    /// (register holding it, low bit) of an 8-bit register number: `ah`..`bh` without REX
    fn byte_reg(&self, r: u8) -> (u8, u16) {
        if self.rex == 0 && self.vex.is_none() && (4..8).contains(&r) {
            (r - 4, 8)
        } else {
            (r, 0)
        }
    }

    fn get(&mut self, r: u8, bits: u16) -> Result<BvId, LiftErr> {
        let (r, lo) = if bits == 8 { self.byte_reg(r) } else { (r, 0) };
        let v = self.bits64(r)?;
        Ok(if bits == 64 { v } else { self.dag.mk_extract(v, lo, bits) })
    }

    fn set(&mut self, r: u8, bits: u16, v: BvId) -> Result<(), LiftErr> {
        let new = match bits {
            64 => v,
            32 => self.dag.mk_zext(v, 64),
            _ => {
                let (r2, lo) = if bits == 8 { self.byte_reg(r) } else { (r, 0) };
                let old = self.bits64(r2)?;
                let hi_w = 64 - lo - bits;
                let hi = self.dag.mk_extract(old, lo + bits, hi_w);
                let mut x = self.dag.mk_concat(hi, v);
                if lo > 0 {
                    let low = self.dag.mk_extract(old, 0, lo);
                    x = self.dag.mk_concat(x, low);
                }
                self.st.gpr[r2 as usize] = Val::Bits(x);
                return Ok(());
            }
        };
        self.st.gpr[r as usize] = Val::Bits(new);
        Ok(())
    }

    fn load(&mut self, m: &Mem, bytes: u8, align: u32) -> Result<BvId, LiftErr> {
        let p = self.addr(m)?;
        self.st.load(self.dag, p, bytes, align, self.d.at)
    }

    fn store(&mut self, m: &Mem, v: BvId, align: u32) -> Result<(), LiftErr> {
        let p = self.addr(m)?;
        self.st.store(self.dag, p, v, align, self.d.at)
    }

    fn read(&mut self, rm: Rm, bits: u16) -> Result<BvId, LiftErr> {
        match rm {
            Rm::Reg(r) => self.get(r, bits),
            Rm::Mem(m) => self.load(&m, (bits / 8) as u8, 1),
        }
    }

    fn write(&mut self, rm: Rm, bits: u16, v: BvId) -> Result<(), LiftErr> {
        match rm {
            Rm::Reg(r) => self.set(r, bits, v),
            Rm::Mem(m) => self.store(&m, v, 1),
        }
    }

    /// A 64-bit register as it is (a pointer stays one); other sizes and memory as bits
    fn read_val(&mut self, rm: Rm, bits: u16) -> Result<Val, LiftErr> {
        match rm {
            Rm::Reg(r) if bits == 64 => Ok(self.st.gpr[r as usize]),
            _ => Ok(Val::Bits(self.read(rm, bits)?)),
        }
    }

    fn write_val(&mut self, rm: Rm, bits: u16, v: Val) -> Result<(), LiftErr> {
        match (rm, v) {
            (Rm::Reg(r), _) if bits == 64 => {
                self.st.gpr[r as usize] = v;
                Ok(())
            }
            (_, Val::Bits(b)) => self.write(rm, bits, b),
            (_, Val::Ptr(_)) => self.err("a pointer stored to memory or narrowed"),
        }
    }

    fn sp(&self) -> Result<SymPtr, LiftErr> {
        match self.st.gpr[RSP] {
            Val::Ptr(p) => Ok(p),
            Val::Bits(_) => self.err("rsp lost its stack provenance"),
        }
    }

    fn set_sp(&mut self, p: SymPtr, delta: i64) {
        let d = self.k(64, delta as u64 as u128);
        let off = self.dag.mk_add(p.off, d);
        self.st.gpr[RSP] = Val::Ptr(SymPtr { region: p.region, off });
    }

    fn imm_z(&mut self, bits: u16) -> Result<i64, LiftErr> {
        self.d.imm(if bits == 16 { 2 } else { 4 })
    }

    fn branch_target(&mut self, rel: i64) -> Result<usize, LiftErr> {
        let t = self.d.pos as isize + rel as isize;
        if t < 0 || t as usize >= self.d.code.len() {
            return Err(LiftErr::InvalidBranchTarget { offset: self.d.at, target: t });
        }
        Ok(t as usize)
    }

    // ---- flags

    fn flag(&self, f: Option<BvId>, name: &str) -> Result<BvId, LiftErr> {
        f.map_or_else(|| self.err(format!("reads {}, which an earlier instruction left undefined", name)), Ok)
    }

    fn msb(&mut self, v: BvId) -> BvId {
        let w = self.dag.width(v);
        self.dag.mk_extract(v, w - 1, 1)
    }

    fn bit0(&mut self, v: BvId) -> BvId {
        self.dag.mk_extract(v, 0, 1)
    }

    fn is_zero(&mut self, v: BvId) -> BvId {
        let z = self.k(self.dag.width(v), 0);
        self.dag.mk_eq(v, z)
    }

    /// PF: the low byte has an even number of ones
    fn parity(&mut self, v: BvId) -> BvId {
        let b = self.dag.mk_extract(v, 0, 8);
        let n = self.dag.mk_popcnt(b);
        let odd = self.bit0(n);
        self.dag.mk_not(odd)
    }

    fn set_szp(&mut self, r: BvId) {
        let z = self.is_zero(r);
        let n = self.msb(r);
        let p = self.parity(r);
        self.st.flags.z = Some(z);
        self.st.flags.n = Some(n);
        self.st.flags.p = Some(p);
    }

    fn set_arith(&mut self, r: BvId, c: BvId, v: BvId) {
        self.st.flags.c = Some(c);
        self.st.flags.v = Some(v);
        self.set_szp(r);
    }

    fn set_logic(&mut self, r: BvId) {
        let f = self.dag.mk_bool(false);
        self.set_arith(r, f, f);
    }

    /// Condition code `cc` (0..16) of the current flags
    fn cond(&mut self, cc: u8) -> Result<BvId, LiftErr> {
        let f = self.st.flags;
        let base = match cc >> 1 {
            0 => self.flag(f.v, "OF")?,
            1 => self.flag(f.c, "CF")?,
            2 => self.flag(f.z, "ZF")?,
            3 => {
                let (c, z) = (self.flag(f.c, "CF")?, self.flag(f.z, "ZF")?);
                self.dag.mk_or(c, z)
            }
            4 => self.flag(f.n, "SF")?,
            5 => self.flag(f.p, "PF")?,
            6 => {
                let (n, v) = (self.flag(f.n, "SF")?, self.flag(f.v, "OF")?);
                self.dag.mk_xor(n, v)
            }
            _ => {
                let (z, n, v) = (self.flag(f.z, "ZF")?, self.flag(f.n, "SF")?, self.flag(f.v, "OF")?);
                let lt = self.dag.mk_xor(n, v);
                self.dag.mk_or(z, lt)
            }
        };
        Ok(if cc & 1 == 1 { self.dag.mk_not(base) } else { base })
    }

    // ---- integer arithmetic

    /// The group-1 operation `op` (add or adc sbb and sub xor cmp) on two integers, flags set
    fn alu(&mut self, op: u8, a: BvId, b: BvId) -> Result<BvId, LiftErr> {
        let w = self.dag.width(a);
        let r = match op {
            0 | 2 => {
                let mut r = self.dag.mk_add(a, b);
                let c = if op == 2 {
                    let cin = self.flag(self.st.flags.c, "CF")?;
                    let ci = self.dag.mk_zext(cin, w);
                    r = self.dag.mk_add(r, ci);
                    let (wa, wb, wc) = (self.dag.mk_zext(a, w + 1), self.dag.mk_zext(b, w + 1), self.dag.mk_zext(cin, w + 1));
                    let s = self.dag.mk_add(wa, wb);
                    let s = self.dag.mk_add(s, wc);
                    self.dag.mk_extract(s, w, 1)
                } else {
                    self.dag.mk_ult(r, a)
                };
                let (x1, x2) = (self.dag.mk_xor(a, r), self.dag.mk_xor(b, r));
                let o = self.dag.mk_and(x1, x2);
                let v = self.msb(o);
                self.set_arith(r, c, v);
                r
            }
            3 | 5 | 7 => {
                let mut r = self.dag.mk_sub(a, b);
                let c = if op == 3 {
                    let cin = self.flag(self.st.flags.c, "CF")?;
                    let ci = self.dag.mk_zext(cin, w);
                    r = self.dag.mk_sub(r, ci);
                    let (wa, wb, wc) = (self.dag.mk_zext(a, w + 1), self.dag.mk_zext(b, w + 1), self.dag.mk_zext(cin, w + 1));
                    let need = self.dag.mk_add(wb, wc);
                    self.dag.mk_ult(wa, need)
                } else {
                    self.dag.mk_ult(a, b)
                };
                let (x1, x2) = (self.dag.mk_xor(a, b), self.dag.mk_xor(a, r));
                let o = self.dag.mk_and(x1, x2);
                let v = self.msb(o);
                self.set_arith(r, c, v);
                r
            }
            _ => {
                let r = match op {
                    1 => self.dag.mk_or(a, b),
                    4 => self.dag.mk_and(a, b),
                    _ => self.dag.mk_xor(a, b),
                };
                self.set_logic(r);
                r
            }
        };
        Ok(r)
    }

    /// [`X::alu`] on register values: a pointer plus or minus an integer stays a pointer (its
    /// flags undefined), two pointers into one region subtract and compare exactly
    fn alu_val(&mut self, op: u8, a: Val, b: Val) -> Result<Val, LiftErr> {
        let undefined = |x: &mut Self| x.st.flags = super::Flags::default();
        match (a, b) {
            (Val::Bits(a), Val::Bits(b)) => Ok(Val::Bits(self.alu(op, a, b)?)),
            (Val::Ptr(p), Val::Bits(x)) | (Val::Bits(x), Val::Ptr(p)) if op == 0 => {
                undefined(self);
                let off = self.dag.mk_add(p.off, x);
                Ok(Val::Ptr(SymPtr { region: p.region, off }))
            }
            (Val::Ptr(p), Val::Bits(x)) if op == 5 => {
                undefined(self);
                let off = self.dag.mk_sub(p.off, x);
                Ok(Val::Ptr(SymPtr { region: p.region, off }))
            }
            (Val::Ptr(p), Val::Ptr(q)) if op == 5 || op == 7 => {
                let Some((diff, below)) = self.st.ptr_diff(self.dag, p, q) else {
                    return self.err("pointers into different regions subtracted or compared");
                };
                self.set_szp(diff);
                self.st.flags.c = Some(below);
                // the signed overflow of two addresses depends on where the region is
                self.st.flags.v = None;
                Ok(Val::Bits(diff))
            }
            _ => self.err("arithmetic on a pointer beyond adding or subtracting an offset"),
        }
    }

    /// `op` (group 1) of `rm` and `src`, written back unless it is `cmp`
    fn alu_rm(&mut self, op: u8, rm: Rm, bits: u16, src: Val) -> Result<(), LiftErr> {
        let a = self.read_val(rm, bits)?;
        let r = self.alu_val(op, a, src)?;
        if op != 7 {
            self.write_val(rm, bits, r)?;
        }
        Ok(())
    }

    /// Shift or rotate `op` (group 2) of `rm` by `count` (8 bits, masked here)
    fn shift(&mut self, op: u8, rm: Rm, w: u16, count: BvId) -> Result<(), LiftErr> {
        if op == 2 || op == 3 {
            return self.err("rcl / rcr");
        }
        let a = self.read(rm, w)?;
        let m = self.k(8, if w == 64 { 63 } else { 31 });
        let cnt = self.dag.mk_and(count, m);
        let kc = self.dag.as_const(cnt);
        let cw = self.dag.mk_zext(cnt, w);
        let one = self.k(w, 1);
        let cm1 = self.dag.mk_sub(cw, one);
        // CF of shl/shr is undefined once the count reaches an 8- or 16-bit operand's width
        let c_defined = w >= 32 || kc.is_some_and(|k| k < w as u128);
        let (r, c_new, o_new, szp) = match op {
            0 | 1 => {
                let wm = self.k(w, (w - 1) as u128);
                let rot = self.dag.mk_and(cw, wm);
                let ww = self.k(w, w as u128);
                let back = self.dag.mk_sub(ww, rot);
                let (l, rr) = if op == 0 { (rot, back) } else { (back, rot) };
                let hi = self.dag.mk_shl(a, l);
                let lo = self.dag.mk_lshr(a, rr);
                let r = self.dag.mk_or(hi, lo);
                let c = if op == 0 { self.bit0(r) } else { self.msb(r) };
                let o = if kc == Some(1) {
                    let top = self.msb(r);
                    let other = if op == 0 { c } else { self.dag.mk_extract(r, w - 2, 1) };
                    Some(self.dag.mk_xor(top, other))
                } else {
                    None
                };
                (r, Some(c), o, false)
            }
            4 | 6 => {
                let r = self.dag.mk_shl(a, cw);
                let ww = self.k(w, w as u128);
                let back = self.dag.mk_sub(ww, cw);
                let out = self.dag.mk_lshr(a, back);
                let c = self.bit0(out);
                let o = if kc == Some(1) {
                    let top = self.msb(r);
                    Some(self.dag.mk_xor(top, c))
                } else {
                    None
                };
                (r, c_defined.then_some(c), o, true)
            }
            5 => {
                let r = self.dag.mk_lshr(a, cw);
                let out = self.dag.mk_lshr(a, cm1);
                let c = self.bit0(out);
                let o = (kc == Some(1)).then(|| self.msb(a));
                (r, c_defined.then_some(c), o, true)
            }
            7 => {
                let r = self.dag.mk_ashr(a, cw);
                let out = self.dag.mk_ashr(a, cm1);
                let c = self.bit0(out);
                let o = (kc == Some(1)).then(|| self.dag.mk_bool(false));
                (r, Some(c), o, true)
            }
            _ => return self.err("shift group /5 alias"),
        };
        self.write(rm, w, r)?;
        let zero = self.k(8, 0);
        let is0 = self.dag.mk_eq(cnt, zero);
        let pick = |x: &mut Self, old: Option<BvId>, new: Option<BvId>| match kc {
            Some(0) => old,
            Some(_) => new,
            None => match (old, new) {
                (Some(o), Some(n)) => Some(x.dag.mk_ite(is0, o, n)),
                _ => None,
            },
        };
        let old = self.st.flags;
        self.st.flags.c = pick(self, old.c, c_new);
        self.st.flags.v = pick(self, old.v, o_new);
        if szp {
            let (z, n, p) = (self.is_zero(r), self.msb(r), self.parity(r));
            self.st.flags.z = pick(self, old.z, Some(z));
            self.st.flags.n = pick(self, old.n, Some(n));
            self.st.flags.p = pick(self, old.p, Some(p));
        }
        Ok(())
    }

    /// `mul` / `imul` with one operand: the double-width product into the accumulator pair
    fn mul_wide(&mut self, signed: bool, rm: Rm, w: u16) -> Result<(), LiftErr> {
        let b = self.read(rm, w)?;
        let a = self.get(0, w)?;
        let ext = |x: &mut Self, v: BvId| if signed { x.dag.mk_sext(v, 2 * w) } else { x.dag.mk_zext(v, 2 * w) };
        let (ea, eb) = (ext(self, a), ext(self, b));
        let p = self.dag.mk_mul(ea, eb);
        let lo = self.dag.mk_extract(p, 0, w);
        let hi = self.dag.mk_extract(p, w, w);
        let fits = if signed {
            let back = self.dag.mk_sext(lo, 2 * w);
            self.dag.mk_eq(back, p)
        } else {
            self.is_zero(hi)
        };
        let over = self.dag.mk_not(fits);
        if w == 8 {
            self.set(0, 16, p)?;
        } else {
            self.set(0, w, lo)?;
            self.set(2, w, hi)?;
        }
        self.st.flags = super::Flags { c: Some(over), v: Some(over), ..super::Flags::default() };
        Ok(())
    }

    /// `imul` with two or three operands: the low half, CF = OF = it lost the signed product
    fn imul_trunc(&mut self, dst: u8, a: BvId, b: BvId) -> Result<(), LiftErr> {
        let w = self.dag.width(a);
        let (sa, sb) = (self.dag.mk_sext(a, 2 * w), self.dag.mk_sext(b, 2 * w));
        let p = self.dag.mk_mul(sa, sb);
        let lo = self.dag.mk_extract(p, 0, w);
        let back = self.dag.mk_sext(lo, 2 * w);
        let fits = self.dag.mk_eq(back, p);
        let over = self.dag.mk_not(fits);
        self.set(dst, w, lo)?;
        self.st.flags = super::Flags { c: Some(over), v: Some(over), ..super::Flags::default() };
        Ok(())
    }

    // ---- decoding

    fn insn(&mut self) -> Result<Flow, LiftErr> {
        loop {
            let b = self.d.peek()?;
            match b {
                0x66 => {
                    self.dup |= self.osz;
                    self.osz = true;
                }
                0xF2 | 0xF3 => {
                    self.dup |= self.rep != 0;
                    self.rep = b;
                }
                0x2E | 0x3E => self.seg = true,
                0x26 | 0x36 | 0x64 | 0x65 => return self.err("a segment override"),
                0x67 => return self.err("an address-size prefix"),
                0xF0 => return self.err("a lock prefix"),
                _ => break,
            }
            self.d.pos += 1;
        }
        let mut op = self.d.u8()?;
        if (0x40..=0x4F).contains(&op) {
            self.rex = op;
            op = self.d.u8()?;
        }
        match op {
            0xC4 | 0xC5 => {
                if self.rex != 0 || self.osz || self.rep != 0 || self.seg {
                    return self.err("a prefix before VEX");
                }
                self.vex_insn(op)
            }
            0x62 => self.err("EVEX (AVX-512)"),
            0x0F => {
                let op2 = self.d.u8()?;
                if op2 == 0x1F && self.rep == 0 {
                    // multi-byte nop: decodes its operand, touches nothing
                    let (reg, _) = self.modrm()?;
                    return if reg & 7 == 0 { Ok(None) } else { self.err("0f 1f with a non-zero reg field") };
                }
                self.plain()?;
                if op2 == 0x1E && self.rep == 0xF3 && self.d.peek()? == 0xFA {
                    // endbr64
                    self.d.pos += 1;
                    return Ok(None);
                }
                match op2 {
                    0x38 => {
                        let op3 = self.d.u8()?;
                        let pp = self.legacy_pp()?;
                        self.simd(2, op3, pp)
                    }
                    0x3A => {
                        let op3 = self.d.u8()?;
                        let pp = self.legacy_pp()?;
                        self.simd(3, op3, pp)
                    }
                    _ => self.map0f(op2),
                }
            }
            0x90 if self.rex & 1 == 0 && self.rep == 0 && !self.seg => Ok(None),
            _ => {
                self.plain()?;
                if self.rep != 0 && !(op == 0xC3 && self.rep == 0xF3) {
                    return self.err(format!("a rep prefix on opcode {:02x}", op));
                }
                self.map1(op)
            }
        }
    }

    /// The mandatory prefix of a legacy SSE instruction: 0 none, 1 66, 2 F3, 3 F2
    fn legacy_pp(&self) -> Result<u8, LiftErr> {
        match (self.osz, self.rep) {
            (false, 0) => Ok(0),
            (true, 0) => Ok(1),
            (false, 0xF3) => Ok(2),
            (false, _) => Ok(3),
            (true, _) => self.err("both 66 and a rep prefix on a vector instruction"),
        }
    }

    fn map1(&mut self, op: u8) -> Result<Flow, LiftErr> {
        match op {
            0x00..=0x3F if op & 7 < 6 => {
                let alu = op >> 3;
                match op & 7 {
                    0..=3 => {
                        let bits = if op & 1 == 0 { 8 } else { self.osize() };
                        let (reg, rm) = self.modrm()?;
                        if op & 2 == 0 {
                            if let (Rm::Reg(r), 5 | 6) = (rm, alu) {
                                if r == reg {
                                    return self.zero_idiom(alu, r, bits);
                                }
                            }
                            let src = self.read_val(Rm::Reg(reg), bits)?;
                            self.alu_rm(alu, rm, bits, src)?;
                        } else {
                            if let (Rm::Reg(r), 5 | 6) = (rm, alu) {
                                if r == reg {
                                    return self.zero_idiom(alu, r, bits);
                                }
                            }
                            let src = self.read_val(rm, bits)?;
                            self.alu_rm(alu, Rm::Reg(reg), bits, src)?;
                        }
                    }
                    _ => {
                        let bits = if op & 1 == 0 { 8 } else { self.osize() };
                        let imm = if bits == 8 { self.d.imm(1)? } else { self.imm_z(bits)? };
                        let v = self.k(bits, imm as u64 as u128 & mask(bits));
                        self.alu_rm(alu, Rm::Reg(0), bits, Val::Bits(v))?;
                    }
                }
                Ok(None)
            }
            0x50..=0x57 => {
                if self.osz {
                    return self.err("a 16-bit push");
                }
                let r = (op & 7) | (self.rex & 1) << 3;
                let v = match self.st.gpr[r as usize] {
                    Val::Bits(v) => v,
                    Val::Ptr(_) => return self.err("a pointer pushed to the stack"),
                };
                let sp = self.sp()?;
                self.set_sp(sp, -8);
                let sp = self.sp()?;
                self.st.store(self.dag, sp, v, 1, self.d.at)?;
                Ok(None)
            }
            0x58..=0x5F => {
                if self.osz {
                    return self.err("a 16-bit pop");
                }
                let r = (op & 7) | (self.rex & 1) << 3;
                if r as usize == RSP {
                    return self.err("pop rsp");
                }
                self.pop(r as usize)
            }
            // leave: mov rsp, rbp; pop rbp
            0xC9 => {
                if self.osz {
                    return self.err("a 16-bit leave");
                }
                self.st.gpr[RSP] = self.st.gpr[RBP];
                self.pop(RBP)
            }
            0x63 => {
                if !self.rex_w() {
                    return self.err("movsxd without REX.W");
                }
                let (reg, rm) = self.modrm()?;
                let v = self.read(rm, 32)?;
                let s = self.dag.mk_sext(v, 64);
                self.set(reg, 64, s)?;
                Ok(None)
            }
            0x69 | 0x6B => {
                let bits = self.osize();
                let (reg, rm) = self.modrm()?;
                let a = self.read(rm, bits)?;
                let imm = if op == 0x6B { self.d.imm(1)? } else { self.imm_z(bits)? };
                let b = self.k(bits, imm as u64 as u128 & mask(bits));
                self.imul_trunc(reg, a, b)?;
                Ok(None)
            }
            0x70..=0x7F => {
                let rel = self.d.imm(1)?;
                self.jcc(op & 15, rel)
            }
            0x80 | 0x81 | 0x83 => {
                let bits = if op == 0x80 { 8 } else { self.osize() };
                let (alu, rm) = self.modrm()?;
                let imm = if op == 0x81 { self.imm_z(bits)? } else { self.d.imm(1)? };
                let v = self.k(bits, imm as u64 as u128 & mask(bits));
                self.alu_rm(alu & 7, rm, bits, Val::Bits(v))?;
                Ok(None)
            }
            0x84 | 0x85 => {
                let bits = if op == 0x84 { 8 } else { self.osize() };
                let (reg, rm) = self.modrm()?;
                let (a, b) = (self.read(rm, bits)?, self.get(reg, bits)?);
                self.alu(4, a, b)?;
                Ok(None)
            }
            0x86 | 0x87 => {
                let bits = if op == 0x86 { 8 } else { self.osize() };
                let (reg, rm) = self.modrm()?;
                let a = self.read_val(rm, bits)?;
                let b = self.read_val(Rm::Reg(reg), bits)?;
                self.write_val(rm, bits, b)?;
                self.write_val(Rm::Reg(reg), bits, a)?;
                Ok(None)
            }
            0x88..=0x8B => {
                let bits = if op & 1 == 0 { 8 } else { self.osize() };
                let (reg, rm) = self.modrm()?;
                let (dst, src) = if op & 2 == 0 { (rm, Rm::Reg(reg)) } else { (Rm::Reg(reg), rm) };
                let v = self.read_val(src, bits)?;
                self.write_val(dst, bits, v)?;
                Ok(None)
            }
            0x8D => {
                let bits = self.osize();
                let (reg, rm) = self.modrm()?;
                let Rm::Mem(m) = rm else { return self.err("lea of a register") };
                let v = self.ea(&m)?;
                match v {
                    Val::Ptr(_) if bits == 64 => self.st.gpr[reg as usize] = v,
                    Val::Ptr(_) => return self.err("a pointer narrowed by lea"),
                    Val::Bits(b) => {
                        let b = self.dag.mk_extract(b, 0, bits);
                        self.set(reg, bits, b)?;
                    }
                }
                Ok(None)
            }
            0x91..=0x97 | 0x90 => {
                let bits = self.osize();
                let r = (op & 7) | (self.rex & 1) << 3;
                let a = self.read_val(Rm::Reg(0), bits)?;
                let b = self.read_val(Rm::Reg(r), bits)?;
                self.write_val(Rm::Reg(0), bits, b)?;
                self.write_val(Rm::Reg(r), bits, a)?;
                Ok(None)
            }
            0x98 => {
                let w = self.osize();
                let v = self.get(0, w / 2)?;
                let s = self.dag.mk_sext(v, w);
                self.set(0, w, s)?;
                Ok(None)
            }
            0x99 => {
                let w = self.osize();
                let v = self.get(0, w)?;
                let sh = self.k(w, (w - 1) as u128);
                let s = self.dag.mk_ashr(v, sh);
                self.set(2, w, s)?;
                Ok(None)
            }
            0xA8 | 0xA9 => {
                let bits = if op == 0xA8 { 8 } else { self.osize() };
                let imm = if bits == 8 { self.d.imm(1)? } else { self.imm_z(bits)? };
                let b = self.k(bits, imm as u64 as u128 & mask(bits));
                let a = self.get(0, bits)?;
                self.alu(4, a, b)?;
                Ok(None)
            }
            0xB0..=0xB7 => {
                let r = (op & 7) | (self.rex & 1) << 3;
                let imm = self.d.imm(1)?;
                let v = self.k(8, imm as u64 as u128 & 0xff);
                self.set(r, 8, v)?;
                Ok(None)
            }
            0xB8..=0xBF => {
                let r = (op & 7) | (self.rex & 1) << 3;
                let bits = self.osize();
                let imm = self.d.imm((bits / 8) as usize)?;
                let v = self.k(bits, imm as u64 as u128 & mask(bits));
                self.set(r, bits, v)?;
                Ok(None)
            }
            0xC0 | 0xC1 | 0xD0..=0xD3 => {
                let bits = if op & 1 == 0 { 8 } else { self.osize() };
                let (g, rm) = self.modrm()?;
                let count = match op {
                    0xC0 | 0xC1 => {
                        let i = self.d.imm(1)?;
                        self.k(8, i as u64 as u128 & 0xff)
                    }
                    0xD0 | 0xD1 => self.k(8, 1),
                    _ => self.get(1, 8)?,
                };
                self.shift(g & 7, rm, bits, count)?;
                Ok(None)
            }
            0xC3 => {
                let sp = self.sp()?;
                if self.dag.as_const(sp.off) != Some(self.st.entry_sp as u128) || sp.region != self.st.stack {
                    return Err(LiftErr::MemoryFault(format!("rsp is not restored at the ret at offset {}", self.d.at)));
                }
                let ra = self.st.load(self.dag, sp, 8, 1, self.d.at)?;
                if ra != self.st.ret_addr {
                    return Err(LiftErr::MemoryFault(format!("the return address is overwritten at the ret at offset {}", self.d.at)));
                }
                self.set_sp(sp, 8);
                Ok(Some(StepOutcome::Ret))
            }
            0xC6 | 0xC7 => {
                let bits = if op == 0xC6 { 8 } else { self.osize() };
                let (g, rm) = self.modrm()?;
                if g & 7 != 0 {
                    return self.err("c6/c7 with a non-zero reg field");
                }
                let imm = if bits == 8 { self.d.imm(1)? } else { self.imm_z(bits)? };
                let v = self.k(bits, imm as u64 as u128 & mask(bits));
                self.write(rm, bits, v)?;
                Ok(None)
            }
            0xE9 | 0xEB => {
                if self.osz {
                    return self.err("a 16-bit jmp");
                }
                let rel = self.d.imm(if op == 0xEB { 1 } else { 4 })?;
                let t = self.branch_target(rel)?;
                Ok(Some(StepOutcome::Jump(t)))
            }
            0xF6 | 0xF7 => {
                let bits = if op == 0xF6 { 8 } else { self.osize() };
                let (g, rm) = self.modrm()?;
                match g & 7 {
                    0 => {
                        let a = self.read(rm, bits)?;
                        let imm = if bits == 8 { self.d.imm(1)? } else { self.imm_z(bits)? };
                        let b = self.k(bits, imm as u64 as u128 & mask(bits));
                        self.alu(4, a, b)?;
                    }
                    2 => {
                        let a = self.read(rm, bits)?;
                        let r = self.dag.mk_not(a);
                        self.write(rm, bits, r)?;
                    }
                    3 => {
                        let a = self.read(rm, bits)?;
                        let z = self.k(bits, 0);
                        let r = self.alu(5, z, a)?;
                        self.write(rm, bits, r)?;
                    }
                    4 | 5 => self.mul_wide(g & 7 == 5, rm, bits)?,
                    _ => return self.err("test alias, div or idiv"),
                }
                Ok(None)
            }
            0xFE | 0xFF => {
                let bits = if op == 0xFE { 8 } else { self.osize() };
                let (g, rm) = self.modrm()?;
                if g & 7 > 1 {
                    return self.err("an indirect call, jmp or push");
                }
                let a = self.read(rm, bits)?;
                let c = self.st.flags.c;
                let one = self.k(bits, 1);
                let r = self.alu(if g & 7 == 0 { 0 } else { 5 }, a, one)?;
                self.st.flags.c = c;
                self.write(rm, bits, r)?;
                Ok(None)
            }
            _ => self.err(format!("opcode {:02x}", op)),
        }
    }

    fn pop(&mut self, r: usize) -> Result<Flow, LiftErr> {
        let sp = self.sp()?;
        let v = self.st.load(self.dag, sp, 8, 1, self.d.at)?;
        self.set_sp(sp, 8);
        self.st.gpr[r] = Val::Bits(v);
        Ok(None)
    }

    /// `xor r, r` / `sub r, r`: zero whatever the register held
    fn zero_idiom(&mut self, alu: u8, r: u8, bits: u16) -> Result<Flow, LiftErr> {
        let z = self.k(bits, 0);
        let v = self.alu(alu, z, z)?;
        self.set(r, bits, v)?;
        Ok(None)
    }

    fn jcc(&mut self, cc: u8, rel: i64) -> Result<Flow, LiftErr> {
        if self.osz {
            return self.err("a 16-bit jcc");
        }
        let taken = self.branch_target(rel)?;
        let cond = self.cond(cc)?;
        Ok(Some(StepOutcome::Branch { cond, taken, fallthrough: self.d.pos }))
    }

    fn map0f(&mut self, op: u8) -> Result<Flow, LiftErr> {
        let int_rep_ok = matches!(op, 0xB8 | 0xBC | 0xBD);
        if !int_rep_ok && self.rep != 0 && !is_sse_0f(op) {
            return self.err(format!("a rep prefix on 0f {:02x}", op));
        }
        match op {
            0x40..=0x4F => {
                let bits = self.osize();
                let (reg, rm) = self.modrm()?;
                let c = self.cond(op & 15)?;
                let src = self.read_val(rm, bits)?;
                let dst = self.read_val(Rm::Reg(reg), bits)?;
                let r = match (src, dst) {
                    (Val::Bits(s), Val::Bits(d)) => Val::Bits(self.dag.mk_ite(c, s, d)),
                    (Val::Ptr(s), Val::Ptr(d)) if s.region == d.region => Val::Ptr(SymPtr { region: s.region, off: self.dag.mk_ite(c, s.off, d.off) }),
                    _ => return self.err("cmov between a pointer and an integer"),
                };
                self.write_val(Rm::Reg(reg), bits, r)?;
                Ok(None)
            }
            0x80..=0x8F => {
                let rel = self.d.imm(4)?;
                self.jcc(op & 15, rel)
            }
            0x90..=0x9F => {
                let (_, rm) = self.modrm()?;
                let c = self.cond(op & 15)?;
                let v = self.dag.mk_zext(c, 8);
                self.write(rm, 8, v)?;
                Ok(None)
            }
            0xAF => {
                let bits = self.osize();
                let (reg, rm) = self.modrm()?;
                let (a, b) = (self.get(reg, bits)?, self.read(rm, bits)?);
                self.imul_trunc(reg, a, b)?;
                Ok(None)
            }
            0xB6 | 0xB7 | 0xBE | 0xBF => {
                let bits = self.osize();
                let sb = if op & 1 == 0 { 8 } else { 16 };
                let (reg, rm) = self.modrm()?;
                let v = self.read(rm, sb)?;
                let r = if op < 0xB8 { self.dag.mk_zext(v, bits) } else { self.dag.mk_sext(v, bits) };
                self.set(reg, bits, r)?;
                Ok(None)
            }
            0xB8 | 0xBC | 0xBD => self.bit_count(op),
            0xC8..=0xCF => {
                let r = (op & 7) | (self.rex & 1) << 3;
                let bits = self.osize();
                if bits == 16 {
                    return self.err("a 16-bit bswap");
                }
                let v = self.get(r, bits)?;
                let s = self.dag.mk_bswap(v);
                self.set(r, bits, s)?;
                Ok(None)
            }
            _ if is_sse_0f(op) => {
                let pp = self.legacy_pp()?;
                self.simd(1, op, pp)
            }
            _ => self.err(format!("opcode 0f {:02x}", op)),
        }
    }

    /// popcnt, lzcnt, tzcnt (F3), bsf, bsr
    fn bit_count(&mut self, op: u8) -> Result<Flow, LiftErr> {
        let bits = self.osize();
        let (reg, rm) = self.modrm()?;
        let src = self.read(rm, bits)?;
        let src0 = self.is_zero(src);
        let f = self.dag.mk_bool(false);
        match (op, self.rep) {
            (0xB8, 0xF3) => {
                let r = self.dag.mk_popcnt(src);
                self.set(reg, bits, r)?;
                self.st.flags = super::Flags { c: Some(f), z: Some(src0), n: Some(f), v: Some(f), p: Some(f) };
            }
            (0xBC | 0xBD, 0xF3) => {
                let r = if op == 0xBD { self.dag.mk_clz(src) } else { self.dag.mk_ctz(src) };
                self.set(reg, bits, r)?;
                let z = self.is_zero(r);
                self.st.flags = super::Flags { c: Some(src0), z: Some(z), ..super::Flags::default() };
            }
            (0xBC | 0xBD, 0) if bits == 32 => return self.err("a 32-bit bsf/bsr (a zero source leaves the upper half as it was on some processors, zeroed on others)"),
            (0xBC | 0xBD, 0) => {
                // a zero source leaves the destination as it was
                let r = if op == 0xBC {
                    self.dag.mk_ctz(src)
                } else {
                    let clz = self.dag.mk_clz(src);
                    let top = self.k(bits, (bits - 1) as u128);
                    self.dag.mk_sub(top, clz)
                };
                let old = self.bits64(reg)?;
                let new = if bits == 16 {
                    let hi = self.dag.mk_extract(old, 16, 48);
                    self.dag.mk_concat(hi, r)
                } else {
                    r
                };
                let v = self.dag.mk_ite(src0, old, new);
                self.st.gpr[reg as usize] = Val::Bits(v);
                self.st.flags = super::Flags { z: Some(src0), ..super::Flags::default() };
            }
            _ => return self.err(format!("opcode 0f {:02x} with this prefix", op)),
        }
        Ok(None)
    }

    // ---- VEX

    fn vex_insn(&mut self, first: u8) -> Result<Flow, LiftErr> {
        let b1 = self.d.u8()?;
        let (map, pp, vex) = if first == 0xC5 {
            (1, b1 & 3, Vex { r: b1 & 0x80 == 0, x: false, b: false, w: false, vvvv: (!b1 >> 3) & 15, l: b1 & 4 != 0 })
        } else {
            let b2 = self.d.u8()?;
            (b1 & 0x1F, b2 & 3, Vex { r: b1 & 0x80 == 0, x: b1 & 0x40 == 0, b: b1 & 0x20 == 0, w: b2 & 0x80 != 0, vvvv: (!b2 >> 3) & 15, l: b2 & 4 != 0 })
        };
        self.vex = Some(vex);
        let op = self.d.u8()?;
        match (map, op) {
            (2, 0xF2 | 0xF3 | 0xF5 | 0xF7) | (3, 0xF0) => self.bmi(map, op, pp),
            (1..=3, _) => self.simd(map, op, pp),
            _ => self.err(format!("VEX map {}", map)),
        }
    }

    fn vex(&self) -> Vex {
        self.vex.expect("a VEX instruction")
    }

    /// BMI1/BMI2 general-register instructions (VEX.LZ)
    fn bmi(&mut self, map: u8, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        let v = self.vex();
        if v.l {
            return self.err("a BMI instruction with VEX.L set");
        }
        let w = if v.w { 64 } else { 32 };
        let (reg, rm) = self.modrm()?;
        let src = self.read(rm, w)?;
        let f = self.dag.mk_bool(false);
        match (map, op, pp) {
            (2, 0xF2, 0) => {
                let a = self.get(v.vvvv, w)?;
                let na = self.dag.mk_not(a);
                let r = self.dag.mk_and(na, src);
                self.set(reg, w, r)?;
                let (z, n) = (self.is_zero(r), self.msb(r));
                self.st.flags = super::Flags { c: Some(f), z: Some(z), n: Some(n), v: Some(f), p: None };
            }
            (2, 0xF3, 0) if (1..=3).contains(&(reg & 7)) => {
                let one = self.k(w, 1);
                let r = match reg & 7 {
                    1 => {
                        let m1 = self.dag.mk_sub(src, one);
                        self.dag.mk_and(src, m1)
                    }
                    2 => {
                        let m1 = self.dag.mk_sub(src, one);
                        self.dag.mk_xor(src, m1)
                    }
                    _ => {
                        let n = self.dag.mk_neg(src);
                        self.dag.mk_and(src, n)
                    }
                };
                self.set(v.vvvv, w, r)?;
                let s0 = self.is_zero(src);
                let c = if reg & 7 == 3 { self.dag.mk_not(s0) } else { s0 };
                let z = if reg & 7 == 2 { f } else { self.is_zero(r) };
                let n = self.msb(r);
                self.st.flags = super::Flags { c: Some(c), z: Some(z), n: Some(n), v: Some(f), p: None };
            }
            (2, 0xF5, 0) => {
                let idx = self.get(v.vvvv, 8)?;
                let n = self.dag.mk_zext(idx, w);
                let ones = self.k(w, mask(w));
                let sh = self.dag.mk_shl(ones, n);
                let m = self.dag.mk_not(sh);
                let r = self.dag.mk_and(src, m);
                self.set(reg, w, r)?;
                let top = self.k(8, (w - 1) as u128);
                let c = self.dag.mk_ult(top, idx);
                let (z, s) = (self.is_zero(r), self.msb(r));
                self.st.flags = super::Flags { c: Some(c), z: Some(z), n: Some(s), v: Some(f), p: None };
            }
            (2, 0xF7, 1..=3) => {
                let cnt = self.get(v.vvvv, w)?;
                let m = self.k(w, (w - 1) as u128);
                let c = self.dag.mk_and(cnt, m);
                let r = match pp {
                    1 => self.dag.mk_shl(src, c),
                    2 => self.dag.mk_ashr(src, c),
                    _ => self.dag.mk_lshr(src, c),
                };
                self.set(reg, w, r)?;
            }
            (3, 0xF0, 3) => {
                if v.vvvv != 0 {
                    return self.err("rorx with VEX.vvvv in use");
                }
                let imm = self.d.imm(1)? as u128 & (w - 1) as u128;
                let (l, rr) = (self.k(w, (w as u128 - imm) % w as u128), self.k(w, imm));
                let hi = self.dag.mk_shl(src, l);
                let lo = self.dag.mk_lshr(src, rr);
                let r = self.dag.mk_or(hi, lo);
                self.set(reg, w, r)?;
            }
            _ => return self.err(format!("VEX map {} opcode {:02x} pp {}", map, op, pp)),
        }
        Ok(None)
    }

    // ---- vectors

    fn enc(&self) -> Enc {
        match self.vex {
            None => Enc::Legacy,
            Some(v) if v.l => Enc::V256,
            Some(_) => Enc::V128,
        }
    }

    fn no_vvvv(&self) -> Result<(), LiftErr> {
        if self.vex.is_some_and(|v| v.vvvv != 0) {
            return self.err("VEX.vvvv in use where the instruction has no such operand");
        }
        Ok(())
    }

    fn not_256(&self) -> Result<(), LiftErr> {
        if self.enc() == Enc::V256 {
            return self.err("VEX.256 where only 128 bits are encodable");
        }
        Ok(())
    }

    fn xreg(&self, r: u8) -> [BvId; 2] {
        [self.st.vec[r as usize], self.st.vec_hi[r as usize]]
    }

    /// The first source of a two-source vector op: the destination (legacy) or VEX.vvvv
    fn src1(&self, dst: u8) -> u8 {
        self.vex.map_or(dst, |v| v.vvvv)
    }

    /// A vector source: a register, or 16 (32 on VEX.256) bytes of memory; `align` is what the
    /// encoding demands of the address (1 for nothing)
    fn vsrc(&mut self, rm: Rm, align: u32) -> Result<[BvId; 2], LiftErr> {
        match rm {
            Rm::Reg(r) => Ok(self.xreg(r)),
            Rm::Mem(m) => {
                let lo = self.load(&m, 16, align)?;
                let hi = if self.enc() == Enc::V256 {
                    let m2 = Mem { disp: m.disp + 16, ..m };
                    self.load(&m2, 16, 1)?
                } else {
                    self.st.vec_hi[0]
                };
                Ok([lo, hi])
            }
        }
    }

    /// Legacy SSE m128 operands fault unless 16-byte aligned; VEX ones need not be
    fn sse_align(&self) -> u32 {
        if self.vex.is_none() {
            16
        } else {
            1
        }
    }

    fn vset(&mut self, r: u8, v: [BvId; 2]) {
        self.vset_enc(r, v, self.enc());
    }

    fn vset_enc(&mut self, r: u8, v: [BvId; 2], enc: Enc) {
        self.st.vec[r as usize] = v[0];
        match enc {
            Enc::Legacy => {}
            Enc::V128 => self.st.vec_hi[r as usize] = self.dag.mk_const(128, 0),
            Enc::V256 => self.st.vec_hi[r as usize] = v[1],
        }
    }

    fn vstore(&mut self, m: &Mem, v: [BvId; 2], align: u32) -> Result<(), LiftErr> {
        self.store(m, v[0], align)?;
        if self.enc() == Enc::V256 {
            let m2 = Mem { disp: m.disp + 16, ..*m };
            self.store(&m2, v[1], 1)?;
        }
        Ok(())
    }

    /// `f` on each 128-bit half the encoding covers
    fn halves(&mut self, a: [BvId; 2], b: [BvId; 2], mut f: impl FnMut(&mut Dag, BvId, BvId) -> BvId) -> [BvId; 2] {
        let lo = f(self.dag, a[0], b[0]);
        let hi = if self.enc() == Enc::V256 { f(self.dag, a[1], b[1]) } else { a[1] };
        [lo, hi]
    }

    /// A low scalar lane of `bits` from memory (zero-extended to 128) or a register's low 128
    fn scalar_src(&mut self, rm: Rm, bits: u16) -> Result<BvId, LiftErr> {
        match rm {
            Rm::Reg(r) => Ok(self.st.vec[r as usize]),
            Rm::Mem(m) => {
                let v = self.load(&m, (bits / 8) as u8, 1)?;
                Ok(self.dag.mk_zext(v, 128))
            }
        }
    }

    fn simd(&mut self, map: u8, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        let vex = self.vex.is_some();
        if map == 1 {
            match (op, pp) {
                (0x10 | 0x11 | 0x28 | 0x29, 0 | 1) | (0x6F | 0x7F, 1 | 2) => return self.vmov(op, pp),
                (0x10 | 0x11, 2 | 3) => return self.movs(op, pp),
                (0x6E | 0x7E | 0xD6, 1) | (0x7E, 2) => return self.movdq(op, pp),
                (0x58 | 0x59 | 0x5C | 0x5D | 0x5E | 0x5F | 0x51 | 0xC2, _) => return self.fp_arith(op, pp),
                (0x54..=0x57 | 0x14 | 0x15 | 0xC6, 0 | 1) => return self.fp_bits(op, pp),
                (0x2E | 0x2F, 0 | 1) => return self.comis(pp),
                (0x70, 1..=3) => return self.pshuf(pp),
                (0x71..=0x73, 1) => return self.shift_imm(op),
                (0xD7, 1) => return self.pmovmskb(),
                (0x77, 0) if vex => {
                    self.no_vvvv()?;
                    let z = self.dag.mk_const(128, 0);
                    if self.vex().l {
                        self.st.vec.iter_mut().for_each(|v| *v = z);
                    }
                    self.st.vec_hi.iter_mut().for_each(|v| *v = z);
                    return Ok(None);
                }
                _ => {}
            }
        }
        if map == 2 && pp == 1 {
            match op {
                0x10 if !vex => return self.blendv(None),
                0x17 => return self.ptest(),
                0x18 | 0x19 | 0x58 | 0x59 | 0x78 | 0x79 if vex => return self.broadcast(op),
                0x96..=0xBF if vex => return self.fma(op),
                _ => {}
            }
        }
        if map == 3 && pp == 1 {
            match op {
                0x0F => return self.palignr(),
                0x18 | 0x19 | 0x38 | 0x39 if vex => return self.lane128(op),
                0x4C if vex => {
                    if self.vex().w {
                        return self.err("vpblendvb with VEX.W1");
                    }
                    return self.blendv(Some(()));
                }
                _ => {}
            }
        }
        let Some(iop) = (if pp == 1 { int_op(map, op) } else { None }) else {
            return self.err(format!("vector opcode map {} {:02x} pp {}", map, op, pp));
        };
        let (reg, rm) = self.modrm()?;
        let b = self.vsrc(rm, self.sse_align())?;
        let r = if let IOp::Abs(l) = iop {
            self.no_vvvv()?;
            let z = [b[0], b[1]];
            self.halves(z, z, |d, x, _| lanes1(d, x, l, |d, v| {
                let neg = d.mk_neg(v);
                let zero = d.mk_const(l, 0);
                let lt = d.mk_slt(v, zero);
                d.mk_ite(lt, neg, v)
            }))
        } else {
            let a = self.xreg(self.src1(reg));
            self.halves(a, b, |d, x, y| int_bin(d, iop, x, y))
        };
        self.vset(reg, r);
        Ok(None)
    }

    /// movups/movupd/movaps/movapd/movdqa/movdqu and their VEX forms: loads, stores, moves
    fn vmov(&mut self, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        let (reg, rm) = self.modrm()?;
        let aligned = matches!(op, 0x28 | 0x29) || (matches!(op, 0x6F | 0x7F) && pp == 1);
        let align = if !aligned {
            1
        } else if self.enc() == Enc::V256 {
            32
        } else {
            16
        };
        let store = matches!(op, 0x11 | 0x29 | 0x7F);
        if !store {
            let v = self.vsrc(rm, align)?;
            self.vset(reg, v);
            return Ok(None);
        }
        let v = self.xreg(reg);
        match rm {
            Rm::Reg(r) => self.vset(r, v),
            Rm::Mem(m) => self.vstore(&m, v, align)?,
        }
        Ok(None)
    }

    /// movss / movsd (F3 / F2 0F 10, 11)
    fn movs(&mut self, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        let l: u16 = if pp == 2 { 32 } else { 64 };
        let (reg, rm) = self.modrm()?;
        let enc = if self.vex.is_some() { Enc::V128 } else { Enc::Legacy };
        let zero = self.dag.mk_const(128, 0);
        match (op, rm) {
            (0x10, Rm::Mem(m)) => {
                self.no_vvvv()?;
                let v = self.load(&m, (l / 8) as u8, 1)?;
                let z = self.dag.mk_zext(v, 128);
                self.vset_enc(reg, [z, zero], enc);
            }
            (_, Rm::Mem(m)) => {
                self.no_vvvv()?;
                let v = self.dag.mk_extract(self.st.vec[reg as usize], 0, l);
                self.store(&m, v, 1)?;
            }
            (_, Rm::Reg(r)) => {
                let (dst, src) = if op == 0x10 { (reg, r) } else { (r, reg) };
                let upper = self.st.vec[self.src1(dst) as usize];
                let v = merge_low(self.dag, upper, self.st.vec[src as usize], l);
                self.vset_enc(dst, [v, zero], enc);
            }
        }
        Ok(None)
    }

    /// movd / movq between general registers, memory and xmm
    fn movdq(&mut self, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        self.not_256()?;
        let (reg, rm) = self.modrm()?;
        let zero = self.dag.mk_const(128, 0);
        let enc = self.enc();
        match (op, pp) {
            (0x6E, _) => {
                let w = if self.rex_w() { 64 } else { 32 };
                let v = self.read(rm, w)?;
                let z = self.dag.mk_zext(v, 128);
                self.vset_enc(reg, [z, zero], enc);
            }
            (0x7E, 1) => {
                let w = if self.rex_w() { 64 } else { 32 };
                let v = self.dag.mk_extract(self.st.vec[reg as usize], 0, w);
                self.write(rm, w, v)?;
            }
            (0x7E, _) => {
                let v = self.scalar_src(rm, 64)?;
                let lo = self.dag.mk_extract(v, 0, 64);
                let z = self.dag.mk_zext(lo, 128);
                self.vset_enc(reg, [z, zero], enc);
            }
            _ => {
                let lo = self.dag.mk_extract(self.st.vec[reg as usize], 0, 64);
                match rm {
                    Rm::Mem(m) => self.store(&m, lo, 1)?,
                    Rm::Reg(r) => {
                        let z = self.dag.mk_zext(lo, 128);
                        self.vset_enc(r, [z, zero], enc);
                    }
                }
            }
        }
        Ok(None)
    }

    /// Packed and scalar float arithmetic, min/max, sqrt and compare (0F 58..5F, 51, C2)
    fn fp_arith(&mut self, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        let (reg, rm) = self.modrm()?;
        let l: u16 = if pp == 1 || pp == 3 { 64 } else { 32 };
        let pred = if op == 0xC2 { Some(self.d.imm(1)? as u8) } else { None };
        if pred.is_some_and(|p| p > 7) {
            return self.err("a compare predicate above 7");
        }
        let f = move |d: &mut Dag, x: BvId, y: BvId| fp_lane(d, op, pred, l, x, y);
        if pp >= 2 {
            // scalar: the low lane, the rest from the first source; VEX zeroes bits 128..
            let src2 = self.scalar_src(rm, l)?;
            let up = self.st.vec[self.src1(reg) as usize];
            let (x, y) = (self.dag.mk_extract(up, 0, l), self.dag.mk_extract(src2, 0, l));
            let lane = if op == 0x51 { self.dag.mk_fp(FpOpKind::FSqrt, l, &[y]) } else { f(self.dag, x, y) };
            let v = merge_low(self.dag, up, lane, l);
            let zero = self.dag.mk_const(128, 0);
            let enc = if self.vex.is_some() { Enc::V128 } else { Enc::Legacy };
            self.vset_enc(reg, [v, zero], enc);
            return Ok(None);
        }
        let b = self.vsrc(rm, self.sse_align())?;
        let r = if op == 0x51 {
            self.no_vvvv()?;
            self.halves(b, b, |d, x, _| lanes1(d, x, l, |d, v| d.mk_fp(FpOpKind::FSqrt, l, &[v])))
        } else {
            let a = self.xreg(self.src1(reg));
            self.halves(a, b, |d, x, y| lanes2(d, x, y, l, f))
        };
        self.vset(reg, r);
        Ok(None)
    }

    /// and/andn/or/xor, unpcklp/unpckhp, shufp on ps (pp 0) or pd (pp 1)
    fn fp_bits(&mut self, op: u8, pp: u8) -> Result<Flow, LiftErr> {
        let (reg, rm) = self.modrm()?;
        let l: u16 = if pp == 0 { 32 } else { 64 };
        let b = self.vsrc(rm, self.sse_align())?;
        let a = self.xreg(self.src1(reg));
        let r = match op {
            0x54 => self.halves(a, b, |d, x, y| int_bin(d, IOp::And, x, y)),
            0x55 => self.halves(a, b, |d, x, y| int_bin(d, IOp::AndN, x, y)),
            0x56 => self.halves(a, b, |d, x, y| int_bin(d, IOp::Or, x, y)),
            0x57 => self.halves(a, b, |d, x, y| int_bin(d, IOp::Xor, x, y)),
            0x14 => self.halves(a, b, |d, x, y| int_bin(d, IOp::UnpL(l), x, y)),
            0x15 => self.halves(a, b, |d, x, y| int_bin(d, IOp::UnpH(l), x, y)),
            _ => {
                let imm = self.d.imm(1)? as u8;
                let lo = shufp(self.dag, a[0], b[0], l, imm);
                let hi = if self.enc() == Enc::V256 { shufp(self.dag, a[1], b[1], l, if l == 32 { imm } else { imm >> 2 }) } else { a[1] };
                [lo, hi]
            }
        };
        self.vset(reg, r);
        Ok(None)
    }

    /// ucomiss/ucomisd/comiss/comisd: ZF PF CF from an exact compare, OF SF cleared
    fn comis(&mut self, pp: u8) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        let l: u16 = if pp == 0 { 32 } else { 64 };
        let (reg, rm) = self.modrm()?;
        let b = self.scalar_src(rm, l)?;
        let x = self.dag.mk_extract(self.st.vec[reg as usize], 0, l);
        let y = self.dag.mk_extract(b, 0, l);
        let un = unordered(self.dag, x, y);
        let eq = self.dag.mk_fp(FpOpKind::FCmp(Cond::Eq), 1, &[x, y]);
        let lt = self.dag.mk_fp(FpOpKind::FCmp(Cond::Lt), 1, &[x, y]);
        let (z, c) = (self.dag.mk_or(eq, un), self.dag.mk_or(lt, un));
        let f = self.dag.mk_bool(false);
        self.st.flags = super::Flags { c: Some(c), z: Some(z), n: Some(f), v: Some(f), p: Some(un) };
        Ok(None)
    }

    /// pshufd (66), pshufhw (F3), pshuflw (F2)
    fn pshuf(&mut self, pp: u8) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        let (reg, rm) = self.modrm()?;
        let s = self.vsrc(rm, self.sse_align())?;
        let imm = self.d.imm(1)? as u8;
        let r = self.halves(s, s, |d, x, _| match pp {
            1 => {
                let ls = lanes(d, x, 32);
                let pick: Vec<BvId> = (0..4).map(|i| ls[(imm >> (2 * i) & 3) as usize]).collect();
                join(d, &pick)
            }
            _ => {
                let ls = lanes(d, x, 16);
                let base = if pp == 2 { 4 } else { 0 };
                let mut out = ls.clone();
                for i in 0..4 {
                    out[base + i] = ls[base + (imm >> (2 * i) & 3) as usize];
                }
                join(d, &out)
            }
        });
        self.vset(reg, r);
        Ok(None)
    }

    /// psrlw/psraw/psllw, psrld/psrad/pslld, psrlq/psrldq/psllq/pslldq by an immediate
    fn shift_imm(&mut self, op: u8) -> Result<Flow, LiftErr> {
        let (g, src) = self.modrm_reg_only()?;
        let imm = self.d.imm(1)? as u8 as u16;
        let dst = self.vex.map_or(src, |v| v.vvvv);
        let l: u16 = match op {
            0x71 => 16,
            0x72 => 32,
            _ => 64,
        };
        let kind = match (op, g & 7) {
            (_, 2) => 0,
            (0x71 | 0x72, 4) => 1,
            (_, 6) => 2,
            (0x73, 3) => 3,
            (0x73, 7) => 4,
            _ => return self.err("a vector shift group member"),
        };
        let s = self.xreg(src);
        let r = self.halves(s, s, |d, x, _| match kind {
            3 | 4 => {
                let bytes = lanes(d, x, 8);
                let zero = d.mk_const(8, 0);
                let out: Vec<BvId> = (0..16i32)
                    .map(|i| {
                        let j = if kind == 3 { i + imm as i32 } else { i - imm as i32 };
                        if (0..16).contains(&j) {
                            bytes[j as usize]
                        } else {
                            zero
                        }
                    })
                    .collect();
                join(d, &out)
            }
            _ => lanes1(d, x, l, |d, v| match kind {
                0 => {
                    let k = d.mk_const(l, imm.min(l) as u128);
                    d.mk_lshr(v, k)
                }
                1 => {
                    let k = d.mk_const(l, imm.min(l - 1) as u128);
                    d.mk_ashr(v, k)
                }
                _ => {
                    let k = d.mk_const(l, imm.min(l) as u128);
                    d.mk_shl(v, k)
                }
            }),
        });
        self.vset(dst, r);
        Ok(None)
    }

    fn pmovmskb(&mut self) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        let (reg, src) = self.modrm_reg_only()?;
        let s = self.xreg(src);
        let mut bits = Vec::new();
        let halves = if self.enc() == Enc::V256 { 2 } else { 1 };
        for h in s.iter().take(halves) {
            for i in 0..16 {
                bits.push(self.dag.mk_extract(*h, 8 * i + 7, 1));
            }
        }
        let m = join(self.dag, &bits);
        let z = self.dag.mk_zext(m, 32);
        self.set(reg, 32, z)?;
        Ok(None)
    }

    /// ptest / vptest: ZF = a & b is zero, CF = !a & b is zero, the rest cleared
    fn ptest(&mut self) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        let (reg, rm) = self.modrm()?;
        let b = self.vsrc(rm, self.sse_align())?;
        let a = self.xreg(reg);
        let n = if self.enc() == Enc::V256 { 2 } else { 1 };
        let (mut zs, mut cs) = (Vec::new(), Vec::new());
        for h in 0..n {
            let and = self.dag.mk_and(a[h], b[h]);
            let na = self.dag.mk_not(a[h]);
            let andn = self.dag.mk_and(na, b[h]);
            zs.push(self.is_zero(and));
            cs.push(self.is_zero(andn));
        }
        let (mut z, mut c) = (zs[0], cs[0]);
        if n == 2 {
            z = self.dag.mk_and(z, zs[1]);
            c = self.dag.mk_and(c, cs[1]);
        }
        let f = self.dag.mk_bool(false);
        self.st.flags = super::Flags { c: Some(c), z: Some(z), n: Some(f), v: Some(f), p: Some(f) };
        Ok(None)
    }

    /// pblendvb (mask xmm0) or vpblendvb (mask register in imm8[7:4])
    fn blendv(&mut self, is4: Option<()>) -> Result<Flow, LiftErr> {
        let (reg, rm) = self.modrm()?;
        let b = self.vsrc(rm, self.sse_align())?;
        let a = self.xreg(self.src1(reg));
        let m = match is4 {
            None => self.xreg(0),
            Some(()) => {
                let i = self.d.imm(1)? as u8;
                if i & 0x0F != 0 {
                    return self.err("vpblendvb with imm8[3:0] set");
                }
                self.xreg(i >> 4)
            }
        };
        let mut out = [a[0], a[1]];
        let n = if self.enc() == Enc::V256 { 2 } else { 1 };
        for h in 0..n {
            let (la, lb, lm) = (lanes(self.dag, a[h], 8), lanes(self.dag, b[h], 8), lanes(self.dag, m[h], 8));
            let r: Vec<BvId> = (0..16)
                .map(|i| {
                    let s = self.dag.mk_extract(lm[i], 7, 1);
                    self.dag.mk_ite(s, lb[i], la[i])
                })
                .collect();
            out[h] = join(self.dag, &r);
        }
        self.vset(reg, out);
        Ok(None)
    }

    /// vpbroadcastb/w/d/q, vbroadcastss/sd
    fn broadcast(&mut self, op: u8) -> Result<Flow, LiftErr> {
        self.no_vvvv()?;
        if self.vex().w {
            return self.err("a broadcast with VEX.W1");
        }
        let l: u16 = match op {
            0x78 => 8,
            0x79 => 16,
            0x58 | 0x18 => 32,
            _ => 64,
        };
        if op == 0x19 && self.enc() != Enc::V256 {
            return self.err("vbroadcastsd to 128 bits");
        }
        let (reg, rm) = self.modrm()?;
        let src = self.scalar_src(rm, l)?;
        let lane = self.dag.mk_extract(src, 0, l);
        let all: Vec<BvId> = vec![lane; (128 / l) as usize];
        let v = join(self.dag, &all);
        self.vset(reg, [v, v]);
        Ok(None)
    }

    /// vinserti128/vinsertf128 (38/18) and vextracti128/vextractf128 (39/19)
    fn lane128(&mut self, op: u8) -> Result<Flow, LiftErr> {
        let v = self.vex();
        if !v.l || v.w {
            return self.err("a 128-bit lane insert/extract that is not VEX.256.W0");
        }
        let (reg, rm) = self.modrm()?;
        if op & 1 == 1 {
            self.no_vvvv()?;
            let imm = self.d.imm(1)? as usize & 1;
            let half = self.xreg(reg)[imm];
            match rm {
                Rm::Mem(m) => self.store(&m, half, 1)?,
                Rm::Reg(r) => {
                    let zero = self.dag.mk_const(128, 0);
                    self.vset_enc(r, [half, zero], Enc::V128);
                }
            }
        } else {
            let ins = match rm {
                Rm::Reg(r) => self.st.vec[r as usize],
                Rm::Mem(m) => self.load(&m, 16, 1)?,
            };
            let imm = self.d.imm(1)? as usize & 1;
            let mut out = self.xreg(v.vvvv);
            out[imm] = ins;
            self.vset(reg, out);
        }
        Ok(None)
    }

    /// palignr: each 128-bit half of `src1:src2` shifted right by imm8 bytes
    fn palignr(&mut self) -> Result<Flow, LiftErr> {
        let (reg, rm) = self.modrm()?;
        let b = self.vsrc(rm, self.sse_align())?;
        let a = self.xreg(self.src1(reg));
        let imm = self.d.imm(1)? as u8 as usize;
        let r = self.halves(a, b, |d, x, y| {
            let mut bytes = lanes(d, y, 8);
            bytes.extend(lanes(d, x, 8));
            let zero = d.mk_const(8, 0);
            let out: Vec<BvId> = (0..16).map(|i| bytes.get(i + imm).copied().unwrap_or(zero)).collect();
            join(d, &out)
        });
        self.vset(reg, r);
        Ok(None)
    }

    /// vfmadd / vfmsub / vfnmadd / vfnmsub in the 132, 213 and 231 operand orders
    fn fma(&mut self, op: u8) -> Result<Flow, LiftErr> {
        let (order, kind) = (op >> 4, op & 15);
        if !(9..=11).contains(&order) || kind < 8 {
            return self.err("fmaddsub / fmsubadd");
        }
        let l: u16 = if self.vex().w { 64 } else { 32 };
        let (neg_prod, neg_add) = match kind >> 1 {
            4 => (false, false),
            5 => (false, true),
            6 => (true, false),
            _ => (true, true),
        };
        let fk = FpOpKind::Fma { neg_prod, neg_add };
        let scalar = kind & 1 == 1;
        let (reg, rm) = self.modrm()?;
        let v2 = self.vex().vvvv;
        let lane = move |d: &mut Dag, o1: BvId, o2: BvId, o3: BvId| {
            let (a, b, c) = match order {
                9 => (o1, o3, o2),
                10 => (o2, o1, o3),
                _ => (o2, o3, o1),
            };
            d.mk_fp(fk, l, &[a, b, c])
        };
        if scalar {
            let o3 = self.scalar_src(rm, l)?;
            let (o1, o2) = (self.st.vec[reg as usize], self.st.vec[v2 as usize]);
            let (x1, x2, x3) = (self.dag.mk_extract(o1, 0, l), self.dag.mk_extract(o2, 0, l), self.dag.mk_extract(o3, 0, l));
            let r = lane(self.dag, x1, x2, x3);
            let v = merge_low(self.dag, o1, r, l);
            let zero = self.dag.mk_const(128, 0);
            self.vset_enc(reg, [v, zero], Enc::V128);
            return Ok(None);
        }
        let o3 = self.vsrc(rm, 1)?;
        let (o1, o2) = (self.xreg(reg), self.xreg(v2));
        let n = if self.enc() == Enc::V256 { 2 } else { 1 };
        let mut out = o1;
        for h in 0..n {
            let (l1, l2, l3) = (lanes(self.dag, o1[h], l), lanes(self.dag, o2[h], l), lanes(self.dag, o3[h], l));
            let r: Vec<BvId> = (0..l1.len()).map(|i| lane(self.dag, l1[i], l2[i], l3[i])).collect();
            out[h] = join(self.dag, &r);
        }
        self.vset(reg, out);
        Ok(None)
    }
}

/// The 0F opcodes routed to the vector decoder
fn is_sse_0f(op: u8) -> bool {
    matches!(op, 0x10 | 0x11 | 0x14 | 0x15 | 0x28 | 0x29 | 0x2E | 0x2F | 0x51 | 0x54..=0x5F | 0x60..=0x7F | 0xC2 | 0xC6 | 0xD1..=0xFE)
}

/// The lane-wise integer op of a 66-prefixed (or VEX.66) opcode
fn int_op(map: u8, op: u8) -> Option<IOp> {
    use IOp::*;
    Some(match (map, op) {
        (1, 0x60) => UnpL(8),
        (1, 0x61) => UnpL(16),
        (1, 0x62) => UnpL(32),
        (1, 0x63) => Pack(16, true),
        (1, 0x64) => CmpGt(8),
        (1, 0x65) => CmpGt(16),
        (1, 0x66) => CmpGt(32),
        (1, 0x67) => Pack(16, false),
        (1, 0x68) => UnpH(8),
        (1, 0x69) => UnpH(16),
        (1, 0x6A) => UnpH(32),
        (1, 0x6B) => Pack(32, true),
        (1, 0x6C) => UnpL(64),
        (1, 0x6D) => UnpH(64),
        (1, 0x74) => CmpEq(8),
        (1, 0x75) => CmpEq(16),
        (1, 0x76) => CmpEq(32),
        (1, 0xD4) => Add(64),
        (1, 0xD5) => MulLo(16),
        (1, 0xD8) => SubSat(8, false),
        (1, 0xD9) => SubSat(16, false),
        (1, 0xDA) => Min(8, false),
        (1, 0xDB) => And,
        (1, 0xDC) => AddSat(8, false),
        (1, 0xDD) => AddSat(16, false),
        (1, 0xDE) => Max(8, false),
        (1, 0xDF) => AndN,
        (1, 0xE0) => Avg(8),
        (1, 0xE3) => Avg(16),
        (1, 0xE4) => MulHi(false),
        (1, 0xE5) => MulHi(true),
        (1, 0xE8) => SubSat(8, true),
        (1, 0xE9) => SubSat(16, true),
        (1, 0xEA) => Min(16, true),
        (1, 0xEB) => Or,
        (1, 0xEC) => AddSat(8, true),
        (1, 0xED) => AddSat(16, true),
        (1, 0xEE) => Max(16, true),
        (1, 0xEF) => Xor,
        (1, 0xF4) => MulUdq,
        (1, 0xF5) => Maddwd,
        (1, 0xF6) => Sadbw,
        (1, 0xF8) => Sub(8),
        (1, 0xF9) => Sub(16),
        (1, 0xFA) => Sub(32),
        (1, 0xFB) => Sub(64),
        (1, 0xFC) => Add(8),
        (1, 0xFD) => Add(16),
        (1, 0xFE) => Add(32),
        (2, 0x00) => Shufb,
        (2, 0x04) => Maddubsw,
        (2, 0x1C) => Abs(8),
        (2, 0x1D) => Abs(16),
        (2, 0x1E) => Abs(32),
        (2, 0x29) => CmpEq(64),
        (2, 0x2B) => Pack(32, false),
        (2, 0x37) => CmpGt(64),
        (2, 0x38) => Min(8, true),
        (2, 0x39) => Min(32, true),
        (2, 0x3A) => Min(16, false),
        (2, 0x3B) => Min(32, false),
        (2, 0x3C) => Max(8, true),
        (2, 0x3D) => Max(32, true),
        (2, 0x3E) => Max(16, false),
        (2, 0x3F) => Max(32, false),
        (2, 0x40) => MulLo(32),
        _ => return None,
    })
}

/// `v`'s `l`-bit lanes, lowest first
pub(crate) fn lanes(d: &mut Dag, v: BvId, l: u16) -> Vec<BvId> {
    (0..d.width(v) / l).map(|i| d.mk_extract(v, i * l, l)).collect()
}

/// Lanes (lowest first) joined into one value
pub(crate) fn join(d: &mut Dag, ls: &[BvId]) -> BvId {
    let (&top, rest) = ls.split_last().expect("at least one lane");
    rest.iter().rev().fold(top, |acc, &l| d.mk_concat(acc, l))
}

pub(crate) fn lanes1(d: &mut Dag, a: BvId, l: u16, mut f: impl FnMut(&mut Dag, BvId) -> BvId) -> BvId {
    let la = lanes(d, a, l);
    let r: Vec<BvId> = la.into_iter().map(|x| f(d, x)).collect();
    join(d, &r)
}

pub(crate) fn lanes2(d: &mut Dag, a: BvId, b: BvId, l: u16, mut f: impl FnMut(&mut Dag, BvId, BvId) -> BvId) -> BvId {
    let (la, lb) = (lanes(d, a, l), lanes(d, b, l));
    let r: Vec<BvId> = la.into_iter().zip(lb).map(|(x, y)| f(d, x, y)).collect();
    join(d, &r)
}

/// `upper` with its low `l` bits replaced by `low`'s
fn merge_low(d: &mut Dag, upper: BvId, low: BvId, l: u16) -> BvId {
    let hi = d.mk_extract(upper, l, 128 - l);
    let lo = d.mk_extract(low, 0, l);
    d.mk_concat(hi, lo)
}

/// 1 when either float is a NaN
pub(crate) fn unordered(d: &mut Dag, x: BvId, y: BvId) -> BvId {
    let xn = d.mk_fp(FpOpKind::FCmp(Cond::Ne), 1, &[x, x]);
    let yn = d.mk_fp(FpOpKind::FCmp(Cond::Ne), 1, &[y, y]);
    d.mk_or(xn, yn)
}

/// One float lane of an x86 arithmetic, min/max or compare op
fn fp_lane(d: &mut Dag, op: u8, pred: Option<u8>, l: u16, x: BvId, y: BvId) -> BvId {
    let kind = match op {
        0x58 => FpOpKind::FAdd,
        0x59 => FpOpKind::FMul,
        0x5C => FpOpKind::FSub,
        0x5E => FpOpKind::FDiv,
        // the second operand when unordered or both zero, as `minps` returns it
        0x5D => FpOpKind::FMinLt,
        0x5F => FpOpKind::FMaxGt,
        _ => {
            let t = match pred.unwrap_or(0) {
                0 => d.mk_fp(FpOpKind::FCmp(Cond::Eq), 1, &[x, y]),
                1 => d.mk_fp(FpOpKind::FCmp(Cond::Lt), 1, &[x, y]),
                2 => d.mk_fp(FpOpKind::FCmp(Cond::Le), 1, &[x, y]),
                3 => unordered(d, x, y),
                4 => d.mk_fp(FpOpKind::FCmp(Cond::Ne), 1, &[x, y]),
                5 => {
                    let lt = d.mk_fp(FpOpKind::FCmp(Cond::Lt), 1, &[x, y]);
                    d.mk_not(lt)
                }
                6 => {
                    let le = d.mk_fp(FpOpKind::FCmp(Cond::Le), 1, &[x, y]);
                    d.mk_not(le)
                }
                _ => {
                    let u = unordered(d, x, y);
                    d.mk_not(u)
                }
            };
            return d.mk_sext(t, l);
        }
    };
    d.mk_fp(kind, l, &[x, y])
}

/// shufps / shufpd on one 128-bit half
fn shufp(d: &mut Dag, a: BvId, b: BvId, l: u16, imm: u8) -> BvId {
    let (la, lb) = (lanes(d, a, l), lanes(d, b, l));
    let out: Vec<BvId> = if l == 32 {
        vec![la[(imm & 3) as usize], la[(imm >> 2 & 3) as usize], lb[(imm >> 4 & 3) as usize], lb[(imm >> 6 & 3) as usize]]
    } else {
        vec![la[(imm & 1) as usize], lb[(imm >> 1 & 1) as usize]]
    };
    join(d, &out)
}

/// `x` clamped to the `to`-bit signed (or unsigned) range, as `to` bits; `x` is a wider signed value
fn saturate(d: &mut Dag, x: BvId, to: u16, signed: bool) -> BvId {
    let w = d.width(x);
    let (lo, hi) = if signed { ((-(1i128 << (to - 1))) as u128 & mask(w), (1u128 << (to - 1)) - 1) } else { (0, mask(to)) };
    let (lo, hi) = (d.mk_const(w, lo), d.mk_const(w, hi));
    let below = d.mk_slt(x, lo);
    let above = d.mk_slt(hi, x);
    let c = d.mk_ite(above, hi, x);
    let c = d.mk_ite(below, lo, c);
    d.mk_extract(c, 0, to)
}

/// One 128-bit half of an integer vector op; `a` is the first source
fn int_bin(d: &mut Dag, op: IOp, a: BvId, b: BvId) -> BvId {
    match op {
        IOp::Add(l) => lanes2(d, a, b, l, |d, x, y| d.mk_add(x, y)),
        IOp::Sub(l) => lanes2(d, a, b, l, |d, x, y| d.mk_sub(x, y)),
        IOp::AddSat(l, s) | IOp::SubSat(l, s) => lanes2(d, a, b, l, |d, x, y| {
            let (wx, wy) = if s { (d.mk_sext(x, l + 2), d.mk_sext(y, l + 2)) } else { (d.mk_zext(x, l + 2), d.mk_zext(y, l + 2)) };
            let r = if matches!(op, IOp::AddSat(..)) { d.mk_add(wx, wy) } else { d.mk_sub(wx, wy) };
            saturate(d, r, l, s)
        }),
        IOp::MulLo(l) => lanes2(d, a, b, l, |d, x, y| d.mk_mul(x, y)),
        IOp::MulHi(s) => lanes2(d, a, b, 16, |d, x, y| if s { d.mk_smulhi(x, y) } else { d.mk_umulhi(x, y) }),
        IOp::MulUdq => lanes2(d, a, b, 64, |d, x, y| {
            let (x, y) = (d.mk_extract(x, 0, 32), d.mk_extract(y, 0, 32));
            let (x, y) = (d.mk_zext(x, 64), d.mk_zext(y, 64));
            d.mk_mul(x, y)
        }),
        IOp::Min(l, s) | IOp::Max(l, s) => lanes2(d, a, b, l, |d, x, y| {
            let lt = if s { d.mk_slt(x, y) } else { d.mk_ult(x, y) };
            if matches!(op, IOp::Min(..)) {
                d.mk_ite(lt, x, y)
            } else {
                d.mk_ite(lt, y, x)
            }
        }),
        IOp::And => d.mk_and(a, b),
        IOp::AndN => {
            let na = d.mk_not(a);
            d.mk_and(na, b)
        }
        IOp::Or => d.mk_or(a, b),
        IOp::Xor => d.mk_xor(a, b),
        IOp::CmpEq(l) => lanes2(d, a, b, l, |d, x, y| {
            let e = d.mk_eq(x, y);
            d.mk_sext(e, l)
        }),
        IOp::CmpGt(l) => lanes2(d, a, b, l, |d, x, y| {
            let g = d.mk_slt(y, x);
            d.mk_sext(g, l)
        }),
        IOp::Avg(l) => lanes2(d, a, b, l, |d, x, y| {
            let (x, y) = (d.mk_zext(x, l + 1), d.mk_zext(y, l + 1));
            let one = d.mk_const(l + 1, 1);
            let s = d.mk_add(x, y);
            let s = d.mk_add(s, one);
            d.mk_extract(s, 1, l)
        }),
        IOp::UnpL(l) | IOp::UnpH(l) => {
            let (la, lb) = (lanes(d, a, l), lanes(d, b, l));
            let n = la.len() / 2;
            let base = if matches!(op, IOp::UnpH(_)) { n } else { 0 };
            let out: Vec<BvId> = (0..n).flat_map(|i| [la[base + i], lb[base + i]]).collect();
            join(d, &out)
        }
        IOp::Pack(l, s) => {
            let mut out: Vec<BvId> = lanes(d, a, l);
            out.extend(lanes(d, b, l));
            let out: Vec<BvId> = out.into_iter().map(|x| saturate(d, x, l / 2, s)).collect();
            join(d, &out)
        }
        IOp::Shufb => {
            let lb = lanes(d, b, 8);
            let zero = d.mk_const(8, 0);
            let out: Vec<BvId> = lb
                .into_iter()
                .map(|idx| {
                    let off = d.mk_extract(idx, 0, 4);
                    let sel = byte_select(d, a, off);
                    let top = d.mk_extract(idx, 7, 1);
                    d.mk_ite(top, zero, sel)
                })
                .collect();
            join(d, &out)
        }
        IOp::Maddwd => {
            let (la, lb) = (lanes(d, a, 16), lanes(d, b, 16));
            let out: Vec<BvId> = (0..4)
                .map(|i| {
                    let p: Vec<BvId> = (0..2)
                        .map(|k| {
                            let (x, y) = (d.mk_sext(la[2 * i + k], 32), d.mk_sext(lb[2 * i + k], 32));
                            d.mk_mul(x, y)
                        })
                        .collect();
                    d.mk_add(p[0], p[1])
                })
                .collect();
            join(d, &out)
        }
        IOp::Maddubsw => {
            let (la, lb) = (lanes(d, a, 8), lanes(d, b, 8));
            let out: Vec<BvId> = (0..8)
                .map(|i| {
                    let p: Vec<BvId> = (0..2)
                        .map(|k| {
                            let (x, y) = (d.mk_zext(la[2 * i + k], 32), d.mk_sext(lb[2 * i + k], 32));
                            d.mk_mul(x, y)
                        })
                        .collect();
                    let s = d.mk_add(p[0], p[1]);
                    saturate(d, s, 16, true)
                })
                .collect();
            join(d, &out)
        }
        IOp::Sadbw => {
            let (la, lb) = (lanes(d, a, 8), lanes(d, b, 8));
            let out: Vec<BvId> = (0..2)
                .map(|h| {
                    let mut acc = d.mk_const(64, 0);
                    for i in 0..8 {
                        let (x, y) = (la[8 * h + i], lb[8 * h + i]);
                        let lt = d.mk_ult(x, y);
                        let (xy, yx) = (d.mk_sub(x, y), d.mk_sub(y, x));
                        let ad = d.mk_ite(lt, yx, xy);
                        let ad = d.mk_zext(ad, 64);
                        acc = d.mk_add(acc, ad);
                    }
                    acc
                })
                .collect();
            join(d, &out)
        }
        IOp::Abs(_) => unreachable!("abs is unary"),
    }
}

/// Byte `idx` (a symbolic 4-bit index, or wider) of `v`, by a shift of the whole value
pub(crate) fn byte_select(d: &mut Dag, v: BvId, idx: BvId) -> BvId {
    let w = d.width(v);
    let i = d.mk_zext(idx, w);
    let eight = d.mk_const(w, 8);
    let sh = d.mk_mul(i, eight);
    let s = d.mk_lshr(v, sh);
    d.mk_extract(s, 0, 8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bv::VAR_FREE;

    /// `code` lifted with `rdi` pointing at a 16-byte buffer, writable or not
    fn lift_with_buf(code: &[u8], writable: bool) -> Result<Vec<Leaf>, LiftErr> {
        let mut d = Dag::new();
        let mut st = entry_state(&mut d);
        let len = d.mk_const(64, 16);
        let buf = st.add_region(&mut d, VAR_FREE, 16, len, writable, 16);
        st.gpr[7] = SymState::region_ptr(&mut d, buf);
        lift(&mut d, st, code, &LiftLimits::default())
    }

    fn lift_plain(code: &[u8]) -> Result<Vec<Leaf>, LiftErr> {
        let mut d = Dag::new();
        let st = entry_state(&mut d);
        lift(&mut d, st, code, &LiftLimits::default())
    }

    #[track_caller]
    fn refused_at(code: &[u8], at: usize) {
        match lift_plain(code) {
            Err(LiftErr::Unsupported { offset, .. }) => assert_eq!(offset, at, "{:02x?}", code),
            other => panic!("{:02x?}: expected a refusal, got {:?}", code, other.map(|l| l.len())),
        }
    }

    #[test]
    fn fails_closed() {
        for code in [
            &[0xF0, 0x48, 0x01, 0xF8, 0xC3][..],       // lock add rax, rdi
            &[0x62, 0xF1, 0x7C, 0x48, 0x58, 0xC1, 0xC3], // vaddps zmm0, zmm0, zmm1 (EVEX)
            &[0x48, 0x8B, 0x05, 0, 0, 0, 0, 0xC3],     // mov rax, [rip]
            &[0x64, 0x48, 0x8B, 0x07, 0xC3],           // mov rax, fs:[rdi]
            &[0x48, 0xF7, 0xF1, 0xC3],                 // div rcx
            &[0xE8, 0, 0, 0, 0, 0xC3],                 // call
            &[0xFF, 0xE0],                             // jmp rax
            &[0xD1, 0xD0, 0xC3],                       // rcl eax, 1
            &[0x0F, 0xBC, 0xC1, 0xC3],                 // bsf eax, ecx (a zero source: vendors differ)
            &[0x48, 0x8B, 0x07, 0xC3],                 // mov rax, [rdi] with rdi a plain integer
        ] {
            refused_at(code, 0);
        }
        // at the offending instruction, after a nop
        refused_at(&[0x90, 0x48, 0xF7, 0xF1, 0xC3], 1);
        // a flag the instruction before left undefined: imul rax, rcx; sete al
        refused_at(&[0x48, 0x0F, 0xAF, 0xC1, 0x0F, 0x94, 0xC0, 0xC3], 4);
        // a loop whose exit is never constant runs into the path limit: dec rcx; jnz -5; ret
        assert!(matches!(lift_plain(&[0x48, 0xFF, 0xC9, 0x75, 0xFB, 0xC3]), Err(LiftErr::Unsupported { .. })));
        // cut inside an instruction, running off the end, a branch leaving the code
        assert_eq!(lift_plain(&[0x48, 0x8B]).unwrap_err(), LiftErr::Truncated { offset: 0 });
        assert_eq!(lift_plain(&[0x90]).unwrap_err(), LiftErr::Truncated { offset: 1 });
        assert_eq!(lift_plain(&[0xEB, 0x10, 0xC3]).unwrap_err(), LiftErr::InvalidBranchTarget { offset: 0, target: 18 });
        assert_eq!(lift_plain(&[0x74, 0xFC, 0xC3]).unwrap_err(), LiftErr::InvalidBranchTarget { offset: 0, target: -2 });
        // faults: rsp not restored (push rax; ret), the return address overwritten
        // (mov [rsp], rdi; ret), a store into a read-only buffer (mov [rdi], rax; ret)
        assert!(matches!(lift_plain(&[0x50, 0xC3]), Err(LiftErr::MemoryFault(_))));
        assert!(matches!(lift_plain(&[0x48, 0x89, 0x3C, 0x24, 0xC3]), Err(LiftErr::MemoryFault(_))));
        assert!(matches!(lift_with_buf(&[0x48, 0x89, 0x07, 0xC3], false), Err(LiftErr::MemoryFault(_))));
        // ... which a writable buffer takes, with a bounds obligation that is constant here
        let leaves = lift_with_buf(&[0x48, 0x89, 0x07, 0xC3], true).unwrap();
        assert_eq!(leaves.len(), 1);
        // movdqa xmm0, [rdi + 8] demands 16-byte alignment: an obligation that cannot hold
        let mut d = Dag::new();
        let mut st = entry_state(&mut d);
        let len = d.mk_const(64, 32);
        let buf = st.add_region(&mut d, VAR_FREE, 32, len, false, 16);
        st.gpr[7] = SymState::region_ptr(&mut d, buf);
        let leaves = lift(&mut d, st, &[0x66, 0x0F, 0x6F, 0x47, 0x08, 0xC3], &LiftLimits::default()).unwrap();
        assert!(leaves[0].state.mem_safety.iter().any(|&s| d.as_const(s) == Some(0)));
    }

    /// `leave` restores what `lea rsp, [rbp]; pop rbp` does, and pops through the same checks.
    #[test]
    fn leave_is_the_long_epilogue() {
        // push rbp; mov rbp, rsp; sub rsp, 32; mov [rbp - 8], rdi; mov rax, [rbp - 8]
        let body = [0x55, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0x7D, 0xF8, 0x48, 0x8B, 0x45, 0xF8];
        let mut d = Dag::new();
        let entry = entry_state(&mut d);
        let ends = [&[0xC9, 0xC3][..], &[0x48, 0x8D, 0x65, 0x00, 0x5D, 0xC3]].map(|tail| {
            let leaves = lift(&mut d, entry.clone(), &[&body[..], tail].concat(), &LiftLimits::default()).unwrap();
            assert_eq!(leaves.len(), 1);
            leaves[0].state.gpr.clone()
        });
        assert_eq!(ends[0], ends[1]);
        assert_eq!((ends[0][RBP], ends[0][0]), (entry.gpr[RBP], entry.gpr[7]));
        // rbp still the caller's plain integer: no stack to go back to; a 16-bit leave
        refused_at(&[0xC9, 0xC3], 0);
        refused_at(&[0x66, 0xC9, 0xC3], 0);
    }
}
