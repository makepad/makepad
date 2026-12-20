//! Strict decoder and diagnostic disassembly for VideoCore VII.

use alloc::{format, string::String};
use core::fmt::{Debug, Write};
use crate::{encode::{encode, key}, isa::*};

type Checked<T> = Result<T, &'static str>;

/// Reject reserved encodings and unused bits instead of dropping them silently.
pub fn decode(word: u64) -> Checked<Instruction> {
    let insn = if word >> 58 == 0 {
        if word >> 56 != 2 {
            return Err("invalid V3D 7.1 instruction tag");
        }
        let bdu = if word & (1 << 14) == 0 {
            None
        } else {
            Some(BranchTarget::try_from(((word >> 15) & 7) as u8)?)
        };
        Instruction::Branch(Branch {
            offset: (word as u32 & 0xff00_0000) | ((word >> 32) as u32 & 0x00ff_fff8),
            cond: BranchCond::try_from(((word >> 32) & 7) as u8)?,
            msfign: Msfign::try_from(((word >> 21) & 3) as u8)?,
            bdi: BranchTarget::try_from(((word >> 12) & 3) as u8)?,
            bdu,
            raddr_a: ((word >> 6) & 63) as u8,
        })
    } else {
        Instruction::Alu(decode_alu(word)?)
    };
    // Share all format constraints with the assembler, including selector
    // ranges, discarded operands, reserved magic addresses and branch padding.
    if encode(insn)? != word {
        return Err("noncanonical or reserved QPU encoding");
    }
    Ok(insn)
}

fn destination(magic: bool, address: u8) -> Checked<Dst> {
    Ok(if magic { Dst::Magic(Magic::try_from(address)?) } else { Dst::Rf(address) })
}

fn decode_alu(word: u64) -> Checked<Alu> {
    let sig = Sig::try_from(((word >> 53) & 31) as u8)?;
    let ctrl = ((word >> 46) & 127) as u8;
    let (cond, sig_dst) = if sig.writes_address() {
        (Cond::NONE, Some(destination(ctrl >= 64, ctrl & 63)?))
    } else {
        (Cond(ctrl), None)
    };
    let field = |shift: u32| ((word >> shift) & 63) as u8;
    let src = |shift, immediate| {
        if sig == immediate { Src::Imm(field(shift)) } else { Src::Rf(field(shift)) }
    };
    let mut add = decode_add((word >> 24) as u8, field(0), word & (1 << 44) != 0,
        field(32), src(6, Sig::SmallImmA), src(0, Sig::SmallImmB))?;
    let mut mul = decode_mul(field(58), field(12),
        destination(word & (1 << 45) != 0, field(38))?, src(18, Sig::SmallImmC), src(12, Sig::SmallImmD))?;
    if add.op.arity() < 2 { add.b = Src::None; }
    if add.op.arity() == 0 { add.a = Src::None; }
    if mul.op.arity() < 2 { mul.b = Src::None; }
    if mul.op.arity() == 0 { mul.a = Src::None; }
    Ok(Alu { add, mul, sig: if sig.immediate() { Sig::None } else { sig }, sig_dst, cond })
}

const FLOAT: [Unpack; 7] = [Unpack::Abs, Unpack::None, Unpack::Low, Unpack::High,
    Unpack::Sat, Unpack::Nsat, Unpack::Max0];
const INTEGER: [Unpack; 5] = [Unpack::None, Unpack::Ul, Unpack::Uh, Unpack::Il, Unpack::Ih];
const VECTOR: [Unpack; 5] = [Unpack::None, Unpack::Ff, Unpack::Ll, Unpack::Hh, Unpack::Swp];

fn mov_selector<T>(s: &mut Slot<T>, selector: u8, mov: T, fmov: T) -> Checked<()> {
    let i = (selector >> 2) as usize;
    if selector & 3 == 3 {
        s.op = mov;
        s.unpack_a = *INTEGER.get(i).ok_or("invalid mov selector")?;
    } else {
        s.op = fmov;
        s.unpack_a = *FLOAT.get(i).ok_or("invalid fmov selector")?;
        s.pack = Pack::try_from(selector & 3)?;
    }
    Ok(())
}

fn float_binary<T>(s: &mut Slot<T>, modifiers: u8) -> Checked<()> {
    s.unpack_a = FLOAT[((modifiers >> 2) & 3) as usize];
    s.unpack_b = FLOAT[(modifiers & 3) as usize];
    s.pack = Pack::try_from(modifiers >> 4)?;
    Ok(())
}

fn decode_add(op: u8, rb: u8, ma: bool, wa: u8, a: Src, b: Src) -> Checked<Slot<Add>> {
    use crate::isa::Add::*;
    let mut s = Slot::new(Nop, Dst::NONE, a, b);
    s.op = match op {
        0..=47 | 64..=111 | 128..=175 | 192..=207 => {
            float_binary(&mut s, op & 63)?;
            let descending = key(a, (op >> 2) & 3) > key(b, op & 3);
            match op >> 6 {
                0 if descending => Faddnf,
                0 => Fadd,
                1 => Fsub,
                2 if descending => Fmax,
                2 => Fmin,
                _ => Fcmp,
            }
        }
        48..=52 | 112..=116 | 176..=180 | 208..=212 | 240..=244 => {
            s.unpack_a = VECTOR[(op & 7) as usize];
            match op {
                48..=52 => Vfadd,
                112..=116 => Vfsub,
                176..=180 => Vfmin,
                208..=212 => Vfcmp,
                _ => Vfmax,
            }
        }
        53..=55 | 57..=59 | 61..=63 => {
            float_binary(&mut s, op & 15)?;
            Vfpack
        }
        187 if matches!(rb, 32..=34 | 36..=38) => {
            s.pack = Pack::try_from(rb & 3)?;
            if rb < 36 { Fxcd } else { Fycd }
        }
        188 if rb < 2 => match (rb, ma) {
            (0, false) => LdvpmvIn, (0, true) => LdvpmvOut,
            (_, false) => LdvpmdIn, (_, true) => LdvpmdOut,
        },
        189 => if ma { LdvpmgOut } else { LdvpmgIn },
        190 => match wa {
            0 => Stvpmv,
            1 => Stvpmd,
            2 => Stvpmp,
            _ => return Err("invalid VPM store selector"),
        },
        245 => {
            let mode = (rb >> 4) as usize;
            s.unpack_a = FLOAT[((rb >> 2) & 3) as usize];
            if rb & 3 == 3 {
                [Ftoin, Ftoiz, Ftouz, Ftoc][mode]
            } else {
                s.pack = Pack::try_from(rb & 3)?;
                [Fround, Ftrunc, Ffloor, Fceil][mode]
            }
        }
        246 if rb < 32 => {
            s.unpack_a = FLOAT[((rb >> 2) & 3) as usize];
            s.pack = Pack::try_from(rb & 3)?;
            if rb < 16 { Fdx } else { Fdy }
        }
        246 if rb < 40 => {
            s.pack = Pack::try_from(rb & 3)?;
            if rb < 36 { Itof } else { Utof }
        }
        249 => {
            mov_selector(&mut s, rb, Mov, Fmov)?;
            s.op
        }
        _ => crate::isa::Add::from_fixed(op, rb).ok_or("invalid Add opcode or selector")?,
    };
    if !s.op.vpm_store() {
        s.dst = destination(ma && !s.op.vpm_load(), wa)?;
    }
    Ok(s)
}

fn decode_mul(op: u8, rd: u8, dst: Dst, c: Src, d: Src) -> Checked<Slot<Mul>> {
    let mut s = Slot::new(Mul::Nop, dst, c, d);
    match op {
        4..=8 => {
            s.op = Mul::Vfmul;
            s.unpack_a = VECTOR[(op - 4) as usize];
        }
        14 if rd < 32 => mov_selector(&mut s, rd, Mul::Mov, Mul::Fmov)?,
        16..=63 => {
            s.op = Mul::Fmul;
            float_binary(&mut s, op - 16)?;
        }
        _ => s.op = Mul::from_fixed(op, rd).ok_or("invalid Mul opcode or selector")?,
    }
    Ok(s)
}

fn name(item: impl Debug) -> String {
    let mut out = String::new();
    for ch in format!("{item:?}").chars() {
        if ch.is_ascii_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

fn write_dst(out: &mut String, dst: Dst) {
    match dst {
        Dst::Rf(n) => write!(out, "rf{n}").unwrap(),
        Dst::NONE => out.push('-'),
        Dst::Magic(m) => out.push_str(&name(m)),
    }
}

fn write_slot<T: Debug>(out: &mut String, slot: Slot<T>, action: Action, has_dst: bool) {
    out.push_str(&name(slot.op));
    match action {
        Action::None => (),
        Action::If(pred) => write!(out, ".{}", name(pred)).unwrap(),
        Action::Set(flag) => write!(out, ".{}", name(flag)).unwrap(),
    }
    if has_dst {
        out.push(' ');
        write_dst(out, slot.dst);
        out.push_str(match slot.pack { Pack::None => "", Pack::Low => ".l", Pack::High => ".h" });
    }
    let mut comma = has_dst;
    for (src, unpack) in [(slot.a, slot.unpack_a), (slot.b, slot.unpack_b)] {
        if src == Src::None { continue; }
        out.push_str(if comma { ", " } else { " " });
        comma = true;
        match src {
            Src::Rf(n) => write!(out, "rf{n}").unwrap(),
            Src::Imm(i) => {
                let bits = small_imm(i).unwrap();
                if i < 32 {
                    write!(out, "{}", bits as i32).unwrap();
                } else {
                    write!(out, "{:?}", f32::from_bits(bits)).unwrap();
                }
            }
            Src::None => (),
        }
        match unpack {
            Unpack::None => (),
            Unpack::Low => out.push_str(".l"),
            Unpack::High => out.push_str(".h"),
            other => write!(out, ".{}", name(other)).unwrap(),
        }
    }
}

/// Render one instruction, preserving the original hex value on a decode error.
pub fn fmt_insn(word: u64) -> String {
    let mut out = String::new();
    match decode(word) {
        Ok(Instruction::Branch(b)) => {
            out.push('b');
            if b.cond != BranchCond::Always { write!(out, ".{}", name(b.cond)).unwrap(); }
            if b.msfign != Msfign::None { write!(out, ".{}", name(b.msfign)).unwrap(); }
            match b.bdi {
                BranchTarget::Abs => write!(out, " abs {:#x}", b.offset).unwrap(),
                BranchTarget::Rel => {
                    let bytes = b.offset as i32;
                    let sign = if bytes < 0 { '-' } else { '+' };
                    write!(out, " rel {sign}{:#x}", bytes.unsigned_abs()).unwrap();
                }
                BranchTarget::Lr => out.push_str(" lr"),
                BranchTarget::Regfile => write!(out, " rf{}", b.raddr_a).unwrap(),
            }
            if let Some(target) = b.bdu {
                if target == BranchTarget::Regfile {
                    write!(out, ", ub rf{}", b.raddr_a).unwrap();
                } else {
                    write!(out, ", ub {}", name(target)).unwrap();
                }
            }
        }
        Ok(Instruction::Alu(alu)) => {
            let (add, mul) = alu.cond.actions().unwrap();
            write_slot(&mut out, alu.add, add, alu.add.op.has_dst());
            out.push_str(" ; ");
            write_slot(&mut out, alu.mul, mul, alu.mul.op != Mul::Nop);
            if alu.sig != Sig::None {
                for signal in name(alu.sig).split('_') {
                    out.push_str(" ; ");
                    out.push_str(signal);
                    if let Some(dst) = alu.sig_dst {
                        if !matches!(signal, "thrsw" | "ldunif" | "wrtmuc") {
                            out.push(' ');
                            write_dst(&mut out, dst);
                        }
                    }
                }
            }
        }
        Err(error) => write!(out, ".word {word:#018x} ({error})").unwrap(),
    }
    out
}
