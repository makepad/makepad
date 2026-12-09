//! Word encoders and a two-pass label assembler. Register 31 has its
//! architectural meaning for each encoding. Transfer offsets in the encoded
//! fields are in elements for scaled forms and bytes for unscaled forms.
use alloc::vec::Vec;

#[derive(Clone, Copy)]
pub enum Width {
    W,
    X,
}
impl Width {
    fn sf(self) -> u32 {
        (self as u32) << 31
    }
}

#[derive(Clone, Copy)]
pub enum AddSub {
    Add,
    Adds,
    Sub,
    Subs,
}
impl AddSub {
    fn bits(self) -> u32 {
        (self as u32) << 29
    }
}

#[derive(Clone, Copy)]
pub enum Logic {
    And,
    Orr,
    Eor,
    Ands,
}
#[derive(Clone, Copy)]
pub enum Shift {
    Lsl,
    Lsr,
    Asr,
    Ror,
}
#[derive(Clone, Copy)]
pub enum Extend {
    Uxtb,
    Uxth,
    Uxtw,
    Uxtx,
    Sxtb,
    Sxth,
    Sxtw,
    Sxtx,
}
#[derive(Clone, Copy)]
pub enum MoveWide {
    Movn = 0,
    Movz = 2,
    Movk = 3,
}
#[derive(Clone, Copy)]
pub enum Bitfield {
    Sbfm,
    Bfm,
    Ubfm,
}
#[derive(Clone, Copy)]
pub enum Select {
    Csel,
    Csinc,
    Csinv,
    Csneg,
}
#[derive(Clone, Copy)]
pub enum Unary {
    Rbit,
    Rev16,
    RevWord,
    RevX,
    Clz,
    Cls,
}
#[derive(Clone, Copy)]
pub enum Binary {
    Udiv = 2,
    Sdiv = 3,
    Lslv = 8,
    Lsrv = 9,
    Asrv = 10,
    Rorv = 11,
}
#[derive(Clone, Copy)]
pub enum Multiply {
    Madd,
    Msub,
    Smaddl,
    Smsubl,
    Smulh,
    Umaddl,
    Umsubl,
    Umulh,
}

fn reg(r: u8) -> u32 {
    u32::from(r & 31)
}
fn regs(rd: u8, rn: u8, rm: u8) -> u32 {
    reg(rd) | reg(rn) << 5 | reg(rm) << 16
}

pub fn add_imm(w: Width, op: AddSub, rd: u8, rn: u8, imm12: u16, shift12: bool) -> u32 {
    0x11000000 | w.sf() | op.bits() | regs(rd, rn, 0) | (u32::from(imm12) & 4095) << 10 | u32::from(shift12) << 22
}
pub fn add_shift(w: Width, op: AddSub, rd: u8, rn: u8, rm: u8, shift: Shift, amount: u8) -> u32 {
    0x0b000000 | w.sf() | op.bits() | regs(rd, rn, rm) | (shift as u32) << 22 | (u32::from(amount) & 63) << 10
}
pub fn add_ext(w: Width, op: AddSub, rd: u8, rn: u8, rm: u8, ext: Extend, amount: u8) -> u32 {
    0x0b200000 | w.sf() | op.bits() | regs(rd, rn, rm) | (ext as u32) << 13 | (u32::from(amount) & 7) << 10
}
pub fn carry(w: Width, op: AddSub, rd: u8, rn: u8, rm: u8) -> u32 {
    0x1a000000 | w.sf() | op.bits() | regs(rd, rn, rm)
}
pub fn logical_imm(w: Width, op: Logic, rd: u8, rn: u8, n: bool, immr: u8, imms: u8) -> u32 {
    0x12000000
        | w.sf()
        | (op as u32) << 29
        | regs(rd, rn, 0)
        | u32::from(n) << 22
        | (u32::from(immr) & 63) << 16
        | (u32::from(imms) & 63) << 10
}
pub fn logical_shift(w: Width, op: Logic, invert: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amount: u8) -> u32 {
    0x0a000000
        | w.sf()
        | (op as u32) << 29
        | u32::from(invert) << 21
        | regs(rd, rn, rm)
        | (shift as u32) << 22
        | (u32::from(amount) & 63) << 10
}
pub fn mov_wide(w: Width, op: MoveWide, rd: u8, imm: u16, hw: u8) -> u32 {
    0x12800000 | w.sf() | (op as u32) << 29 | (u32::from(hw) & 3) << 21 | u32::from(imm) << 5 | reg(rd)
}
pub fn bitfield(w: Width, op: Bitfield, rd: u8, rn: u8, immr: u8, imms: u8) -> u32 {
    0x13000000
        | w.sf()
        | w.sf() >> 9
        | (op as u32) << 29
        | regs(rd, rn, 0)
        | (u32::from(immr) & 63) << 16
        | (u32::from(imms) & 63) << 10
}
pub fn extr(w: Width, rd: u8, rn: u8, rm: u8, lsb: u8) -> u32 {
    0x13800000 | w.sf() | w.sf() >> 9 | regs(rd, rn, rm) | (u32::from(lsb) & 63) << 10
}
pub fn ccmp(w: Width, sub: bool, rn: u8, operand: u8, immediate: bool, flags: u8, cond: u8) -> u32 {
    0x3a400000
        | w.sf()
        | u32::from(sub) << 30
        | regs(flags & 15, rn, operand)
        | u32::from(cond & 15) << 12
        | u32::from(immediate) << 11
}
pub fn csel(w: Width, op: Select, rd: u8, rn: u8, rm: u8, cond: u8) -> u32 {
    let code = op as u32;
    0x1a800000 | w.sf() | (code >> 1) << 30 | (code & 1) << 10 | regs(rd, rn, rm) | u32::from(cond & 15) << 12
}
pub fn unary(w: Width, op: Unary, rd: u8, rn: u8) -> u32 {
    0x5ac00000 | w.sf() | (op as u32) << 10 | regs(rd, rn, 0)
}
pub fn binary(w: Width, op: Binary, rd: u8, rn: u8, rm: u8) -> u32 {
    0x1ac00000 | w.sf() | (op as u32) << 10 | regs(rd, rn, rm)
}
pub fn multiply(w: Width, op: Multiply, rd: u8, rn: u8, rm: u8, ra: u8) -> u32 {
    use Multiply::*;
    let (group, sub, acc) = match op {
        Madd => (0, 0, ra),
        Msub => (0, 1, ra),
        Smaddl => (1, 0, ra),
        Smsubl => (1, 1, ra),
        Smulh => (2, 0, 31),
        Umaddl => (5, 0, ra),
        Umsubl => (5, 1, ra),
        Umulh => (6, 0, 31),
    };
    0x1b000000 | w.sf() | group << 21 | sub << 15 | reg(acc) << 10 | regs(rd, rn, rm)
}

#[derive(Clone, Copy)]
pub enum Transfer {
    Strb,
    Ldrb,
    LdrsbX,
    LdrsbW,
    Strh,
    Ldrh,
    LdrshX,
    LdrshW,
    StrW,
    LdrW,
    Ldrsw,
    StrX,
    LdrX,
    Prfm,
}
impl Transfer {
    fn bits(self) -> u32 {
        use Transfer::*;
        let (size, opc) = match self {
            Strb => (0, 0),
            Ldrb => (0, 1),
            LdrsbX => (0, 2),
            LdrsbW => (0, 3),
            Strh => (1, 0),
            Ldrh => (1, 1),
            LdrshX => (1, 2),
            LdrshW => (1, 3),
            StrW => (2, 0),
            LdrW => (2, 1),
            Ldrsw => (2, 2),
            StrX => (3, 0),
            LdrX => (3, 1),
            Prfm => (3, 2),
        };
        size << 30 | opc << 22
    }
}
#[derive(Clone, Copy)]
pub enum Index {
    Offset,
    Post,
    Unprivileged,
    Pre,
}
#[derive(Clone, Copy)]
pub enum PairMode {
    NonTemporal,
    Post,
    Offset,
    Pre,
}
#[derive(Clone, Copy)]
pub enum PairSize {
    Word,
    SignedWord,
    Double,
}

pub fn scaled(op: Transfer, rt: u8, rn: u8, elements: u16) -> u32 {
    0x39000000 | op.bits() | regs(rt, rn, 0) | (u32::from(elements) & 4095) << 10
}
pub fn unscaled(op: Transfer, rt: u8, rn: u8, bytes: i16, mode: Index) -> u32 {
    0x38000000 | op.bits() | regs(rt, rn, 0) | ((bytes as u32) & 511) << 12 | (mode as u32) << 10
}
pub fn reg_offset(op: Transfer, rt: u8, rn: u8, rm: u8, ext: Extend, scaled: bool) -> u32 {
    0x38200800 | op.bits() | regs(rt, rn, rm) | (ext as u32) << 13 | u32::from(scaled) << 12
}
pub fn pair(size: PairSize, load: bool, mode: PairMode, rt: u8, rt2: u8, rn: u8, elements: i8) -> u32 {
    0x28000000
        | (size as u32) << 30
        | (mode as u32) << 23
        | u32::from(load) << 22
        | ((elements as u32) & 127) << 15
        | reg(rt2) << 10
        | regs(rt, rn, 0)
}
#[derive(Clone, Copy)]
pub enum Indirect {
    Br,
    Blr,
    Ret,
}
pub fn indirect(op: Indirect, rn: u8) -> u32 {
    0xd61f0000 | (op as u32) << 21 | reg(rn) << 5
}
#[derive(Clone, Copy)]
pub enum Exception {
    Svc,
    Hvc,
    Brk,
    Hlt,
}
pub fn exception(op: Exception, imm: u16) -> u32 {
    let base = match op {
        Exception::Svc => 0xd4000001,
        Exception::Hvc => 0xd4000002,
        Exception::Brk => 0xd4200000,
        Exception::Hlt => 0xd4400000,
    };
    base | u32::from(imm) << 5
}
pub const NOP: u32 = 0xd503201f;
pub const WFI: u32 = 0xd503207f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label(usize);
#[derive(Clone, Copy)]
pub enum Literal {
    Word,
    Double,
    SignedWord,
    Prefetch,
}
#[derive(Clone, Copy)]
pub enum Relative {
    B,
    Bl,
    Cond(u8),
    Compare { width: Width, nonzero: bool, rt: u8 },
    Test { nonzero: bool, bit: u8, rt: u8 },
    Adr(u8),
    Adrp(u8),
    Ldr(Literal, u8),
}
impl Relative {
    fn encode(self, pc: u64, target: u64) -> Result<u32, &'static str> {
        use Relative::*;
        let delta = i128::from(target) - i128::from(pc);
        let field = |value: i128, bits: u32| {
            let bound = 1i128 << (bits - 1);
            if (-bound..bound).contains(&value) {
                Ok(value as u32 & ((1 << bits) - 1))
            } else {
                Err("label displacement out of range")
            }
        };
        let words = delta / 4;
        Ok(match self {
            Adr(rd) | Adrp(rd) => {
                let pages = matches!(self, Adrp(_));
                let offset = if pages { i128::from(target >> 12) - i128::from(pc >> 12) } else { delta };
                let imm = field(offset, 21)?;
                0x10000000 | u32::from(pages) << 31 | (imm & 3) << 29 | (imm >> 2) << 5 | reg(rd)
            }
            B | Bl => 0x14000000 | u32::from(matches!(self, Bl)) << 31 | field(words, 26)?,
            Cond(cond) => 0x54000000 | field(words, 19)? << 5 | u32::from(cond & 15),
            Compare { width, nonzero, rt } => {
                0x34000000 | width.sf() | u32::from(nonzero) << 24 | field(words, 19)? << 5 | reg(rt)
            }
            Test { nonzero, bit, rt } => {
                0x36000000
                    | u32::from(bit & 32) << 26
                    | u32::from(bit & 31) << 19
                    | u32::from(nonzero) << 24
                    | field(words, 14)? << 5
                    | reg(rt)
            }
            Ldr(kind, rt) => 0x18000000 | (kind as u32) << 30 | field(words, 19)? << 5 | reg(rt),
        })
    }
}

#[derive(Default)]
pub struct Asm {
    words: Vec<u32>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, Relative, Label)>,
}
impl Asm {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn emit(&mut self, word: u32) {
        self.words.push(word);
    }
    pub fn label(&mut self) -> Label {
        let label = Label(self.labels.len());
        self.labels.push(None);
        label
    }
    pub fn bind(&mut self, label: Label) -> Result<(), &'static str> {
        let entry = self.labels.get_mut(label.0).ok_or("unknown label")?;
        if entry.is_some() {
            return Err("duplicate label");
        }
        *entry = Some(self.words.len());
        Ok(())
    }
    pub fn relative(&mut self, op: Relative, label: Label) {
        self.fixups.push((self.words.len(), op, label));
        self.emit(0);
    }
    pub fn finish(mut self, base: u64) -> Result<Vec<u8>, &'static str> {
        let addr = |i: usize| (i as u64).checked_mul(4).and_then(|n| base.checked_add(n)).ok_or("address overflow");
        if base & 3 != 0 {
            return Err("unaligned code");
        }
        addr(self.words.len())?;
        for (i, op, label) in self.fixups {
            let target = self.labels.get(label.0).copied().flatten().ok_or("unbound label")?;
            self.words[i] = op.encode(addr(i)?, addr(target)?)?;
        }
        Ok(self.words.into_iter().flat_map(u32::to_le_bytes).collect())
    }
}

/// Exclusive and ordered load/store encodings. Size is log2(bytes per register).
fn exclusive(
    size: u8,
    load: bool,
    ordered: bool,
    pair: bool,
    acquire_release: bool,
    rs: u8,
    rt2: u8,
    rn: u8,
    rt: u8,
) -> u32 {
    0x0800_0000
        | (u32::from(size & 3) << 30)
        | (u32::from(ordered) << 23)
        | (u32::from(load) << 22)
        | (u32::from(pair) << 21)
        | (reg(rs) << 16)
        | (u32::from(acquire_release) << 15)
        | (reg(rt2) << 10)
        | (reg(rn) << 5)
        | reg(rt)
}

pub fn ldxr(size: u8, acquire: bool, rt: u8, rn: u8) -> u32 {
    exclusive(size, true, false, false, acquire, 31, 31, rn, rt)
}
pub fn stxr(size: u8, release: bool, rs: u8, rt: u8, rn: u8) -> u32 {
    exclusive(size, false, false, false, release, rs, 31, rn, rt)
}
pub fn ldxp(size: u8, acquire: bool, rt: u8, rt2: u8, rn: u8) -> u32 {
    exclusive(size, true, false, true, acquire, 31, rt2, rn, rt)
}
pub fn stxp(size: u8, release: bool, rs: u8, rt: u8, rt2: u8, rn: u8) -> u32 {
    exclusive(size, false, false, true, release, rs, rt2, rn, rt)
}
pub fn ldar(size: u8, rt: u8, rn: u8) -> u32 {
    exclusive(size, true, true, false, true, 31, 31, rn, rt)
}
pub fn stlr(size: u8, rt: u8, rn: u8) -> u32 {
    exclusive(size, false, true, false, true, 31, 31, rn, rt)
}
pub fn clrex(imm: u8) -> u32 {
    0xd503_305f | u32::from(imm & 15) << 8
}
pub fn cas(size: u8, acquire: bool, release: bool, rs: u8, rt: u8, rn: u8) -> u32 {
    exclusive(size, acquire, true, true, release, rs, 31, rn, rt)
}
pub fn casp(width: Width, acquire: bool, release: bool, rs: u8, rt: u8, rn: u8) -> u32 {
    exclusive(width as u8, acquire, false, true, release, rs, 31, rn, rt)
}

#[derive(Clone, Copy, Debug)]
pub enum Lse {
    Add,
    Clr,
    Eor,
    Set,
    Smax,
    Smin,
    Umax,
    Umin,
    Swp,
}
pub fn lse(size: u8, op: Lse, acquire: bool, release: bool, rs: u8, rt: u8, rn: u8) -> u32 {
    0x3820_0000
        | (u32::from(size & 3) << 30)
        | (u32::from(acquire) << 23)
        | (u32::from(release) << 22)
        | (reg(rs) << 16)
        | ((op as u32) << 12)
        | (reg(rn) << 5)
        | reg(rt)
}
pub fn crc32(size: u8, castagnoli: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    let size = u32::from(size & 3);
    0x1ac0_4000 | (u32::from(size == 3) << 31) | (u32::from(castagnoli) << 12) | (size << 10) | regs(rd, rn, rm)
}

pub type SysReg = (u8, u8, u8, u8, u8);
fn system(read: bool, (op0, op1, crn, crm, op2): SysReg, rt: u8) -> u32 {
    0xd500_0000
        | (u32::from(read) << 21)
        | (u32::from(op0 & 3) << 19)
        | (u32::from(op1 & 7) << 16)
        | (u32::from(crn & 15) << 12)
        | (u32::from(crm & 15) << 8)
        | (u32::from(op2 & 7) << 5)
        | reg(rt)
}
pub fn mrs(rt: u8, key: SysReg) -> u32 {
    system(true, key, rt)
}
pub fn msr(key: SysReg, rt: u8) -> u32 {
    system(false, key, rt)
}
pub fn sys(op1: u8, crn: u8, crm: u8, op2: u8, rt: u8) -> u32 {
    system(false, (1, op1, crn, crm, op2), rt)
}
pub fn spsel(sel: u8) -> u32 {
    0xd500_40bf | (u32::from(sel & 1) << 8)
}
pub fn daifset(mask: u8) -> u32 {
    0xd503_40df | (u32::from(mask & 15) << 8)
}
pub fn daifclr(mask: u8) -> u32 {
    0xd503_40ff | (u32::from(mask & 15) << 8)
}
pub const ERET: u32 = 0xd69f_03e0;
