//! Checked instruction assembly for the V3D 7.1 QPU.

use crate::isa::*;

type Checked<T> = Result<T, &'static str>;

pub fn encode(instruction: Instruction) -> Checked<u64> {
    match instruction {
        Instruction::Alu(alu) => encode_alu(alu),
        Instruction::Branch(branch) => encode_branch(branch),
    }
}

fn encode_branch(b: Branch) -> Checked<u64> {
    if b.offset & 7 != 0 {
        return Err("branch offset must be 8-byte aligned");
    }
    if matches!(b.bdi, BranchTarget::Lr | BranchTarget::Regfile) && b.offset != 0 {
        return Err("indirect branch with immediate offset");
    }
    if b.raddr_a >= 64 || (b.raddr_a != 0 && b.bdi != BranchTarget::Regfile
        && b.bdu != Some(BranchTarget::Regfile)) {
        return Err("invalid branch register");
    }
    let offset = b.offset as u64;
    let uniform = b.bdu.map_or(0, |mode| 1 << 14 | (mode as u64) << 15);
    Ok((2 << 56) | ((offset & 0x00ff_fff8) << 32) | (b.cond as u64) << 32
        | (offset & 0xff00_0000) | (b.msfign as u64) << 21 | uniform
        | (b.bdi as u64) << 12 | (b.raddr_a as u64) << 6)
}

fn destination(dst: Dst) -> Checked<(bool, u8)> {
    match dst {
        Dst::Rf(r) if r < 64 => Ok((false, r)),
        Dst::Magic(m) if !m.reserved() => Ok((true, m as u8)),
        _ => Err("invalid QPU destination"),
    }
}

fn source(src: Src, active: bool, selector: u8, sig: &mut Sig, imm: Sig) -> Checked<u8> {
    match (active, src) {
        (false, Src::None) => Ok(selector),
        (true, Src::Rf(r)) if r < 64 => Ok(r),
        (true, Src::Imm(i)) if small_imm(i).is_some() => {
            if *sig != Sig::None {
                return Err("small immediate conflicts with another signal");
            }
            *sig = imm;
            Ok(i)
        }
        _ => Err("missing, extra, or invalid QPU source"),
    }
}

fn encode_alu(mut alu: Alu) -> Checked<u64> {
    let mut sig = alu.sig;
    if sig.reserved() || sig.immediate() {
        return Err("reserved signal or explicit immediate signal (use Src::Imm)");
    }
    let cond = match (sig.writes_address(), alu.sig_dst) {
        (true, Some(dst)) if alu.cond == Cond::NONE => {
            let (magic, addr) = destination(dst)?;
            (magic as u8) << 6 | addr
        }
        (false, None) => {
            alu.cond.actions()?;
            alu.cond.0
        }
        _ => return Err("signal destination conflicts with ALU condition or signal"),
    };
    let (add, rb, ma, wa) = add_opcode(&mut alu.add)?;
    let (mul, rd) = mul_opcode(alu.mul)?;
    let (mm, wm) = destination(alu.mul.dst)?;
    let na = alu.add.op.arity();
    let nm = alu.mul.op.arity();
    let a = source(alu.add.a, na > 0, 0, &mut sig, Sig::SmallImmA)?;
    let b = source(alu.add.b, na > 1, rb, &mut sig, Sig::SmallImmB)?;
    let c = source(alu.mul.a, nm > 0, 0, &mut sig, Sig::SmallImmC)?;
    let d = source(alu.mul.b, nm > 1, rd, &mut sig, Sig::SmallImmD)?;
    Ok((mul as u64) << 58 | (sig as u64) << 53 | (cond as u64) << 46
        | (mm as u64) << 45 | (ma as u64) << 44 | (wm as u64) << 38 | (wa as u64) << 32
        | (add as u64) << 24 | (c as u64) << 18 | (d as u64) << 12
        | (a as u64) << 6 | b as u64)
}

fn plain<T>(s: &Slot<T>) -> Checked<()> {
    if s.pack != Pack::None || s.unpack_a != Unpack::None || s.unpack_b != Unpack::None {
        return Err("operation does not support modifiers");
    }
    Ok(())
}

fn float(unpack: Unpack, allow_abs: bool) -> Checked<u8> {
    match unpack {
        Unpack::Abs if allow_abs => Ok(0),
        Unpack::None => Ok(1),
        Unpack::Low => Ok(2),
        Unpack::High => Ok(3),
        _ => Err("invalid float input modifier"),
    }
}

fn vector<T>(s: &Slot<T>) -> Checked<u8> {
    if s.unpack_b != Unpack::None || s.pack != Pack::None {
        return Err("packed float operation allows unpack on first operand only");
    }
    match s.unpack_a {
        Unpack::None => Ok(0),
        Unpack::Ff => Ok(1),
        Unpack::Ll => Ok(2),
        Unpack::Hh => Ok(3),
        Unpack::Swp => Ok(4),
        _ => Err("invalid packed float modifier"),
    }
}

fn mov_selector<T>(s: &Slot<T>, integer: bool) -> Checked<u8> {
    if s.unpack_b != Unpack::None {
        return Err("move has only one source");
    }
    if integer {
        if s.pack != Pack::None {
            return Err("integer move cannot pack");
        }
        let u = match s.unpack_a {
            Unpack::None => 0,
            Unpack::Ul => 1,
            Unpack::Uh => 2,
            Unpack::Il => 3,
            Unpack::Ih => 4,
            _ => return Err("invalid integer input modifier"),
        };
        Ok(u << 2 | 3)
    } else {
        let u = match s.unpack_a {
            Unpack::Sat => 4,
            Unpack::Nsat => 5,
            Unpack::Max0 => 6,
            u => float(u, true)?,
        };
        Ok(u << 2 | s.pack as u8)
    }
}

pub(crate) fn key(src: Src, unpack: u8) -> u16 {
    (unpack as u16) * 64 + match src {
        Src::Rf(r) => r as u16,
        Src::Imm(i) => 256 + i as u16,
        Src::None => 0,
    }
}

fn float_binary(s: &mut Slot<Add>) -> Checked<u8> {
    use crate::isa::Add::*;
    let mut a = float(s.unpack_a, s.op != Vfpack)?;
    let mut b = float(s.unpack_b, s.op != Vfpack)?;
    if matches!(s.op, Fadd | Faddnf | Fmin | Fmax) {
        let (ka, kb) = (key(s.a, a), key(s.b, b));
        let descending = matches!(s.op, Faddnf | Fmax);
        if descending && ka == kb {
            return Err("identical float operands cannot encode faddnf or fmax");
        }
        if (ka > kb) != descending {
            core::mem::swap(&mut s.a, &mut s.b);
            core::mem::swap(&mut a, &mut b);
        }
    }
    let base = match s.op {
        Fadd | Faddnf => 0,
        Vfpack if s.pack == Pack::None => 48,
        Fsub => 64,
        Fmin | Fmax => 128,
        Fcmp if s.pack == Pack::None => 192,
        _ => return Err("invalid float output pack"),
    };
    Ok(base | (s.pack as u8) << 4 | a << 2 | b)
}

// Return the Add opcode, optional raddr_b selector and the two destination
// fields. VPM transfers repurpose one or both destination fields.
fn add_opcode(s: &mut Slot<Add>) -> Checked<(u8, u8, bool, u8)> {
    use crate::isa::Add::*;
    let (mut ma, mut wa) = destination(s.dst)?;
    if (s.op.vpm_load() || s.op.sfu()) && ma {
        return Err("VPM loads and SFU results require a register");
    }
    if !s.op.has_dst() && s.dst != Dst::NONE {
        return Err("Add operation has no destination");
    }
    if s.op.arity() < 2 && s.unpack_b != Unpack::None {
        return Err("cannot unpack a missing operand");
    }
    let p = s.pack as u8;
    let (op, selector) = match s.op {
        Fadd | Faddnf | Fsub | Fmin | Fmax | Fcmp | Vfpack => (float_binary(s)?, 0),
        Vfadd => (48 + vector(s)?, 0),
        Vfsub => (112 + vector(s)?, 0),
        Vfmin => (176 + vector(s)?, 0),
        Vfcmp => (208 + vector(s)?, 0),
        Vfmax => (240 + vector(s)?, 0),
        LdvpmvIn | LdvpmvOut | LdvpmdIn | LdvpmdOut | LdvpmgIn | LdvpmgOut => {
            plain(s)?;
            ma = matches!(s.op, LdvpmvOut | LdvpmdOut | LdvpmgOut);
            match s.op {
                LdvpmvIn | LdvpmvOut => (188, 0),
                LdvpmdIn | LdvpmdOut => (188, 1),
                _ => (189, 0),
            }
        }
        Stvpmv | Stvpmd | Stvpmp => {
            plain(s)?;
            ma = false;
            wa = match s.op { Stvpmv => 0, Stvpmd => 1, _ => 2 };
            (190, 0)
        }
        Fround | Ftrunc | Ffloor | Fceil | Ftoin | Ftoiz | Ftouz | Ftoc => {
            let base = match s.op {
                Fround | Ftoin => 0, Ftrunc | Ftoiz => 16,
                Ffloor | Ftouz => 32, _ => 48,
            };
            let mode = if matches!(s.op, Ftoin | Ftoiz | Ftouz | Ftoc) {
                if p != 0 {
                    return Err("float to integer conversion cannot pack");
                }
                3
            } else {
                p
            };
            (245, base | float(s.unpack_a, false)? << 2 | mode)
        }
        Fdx | Fdy => (246, ((s.op == Fdy) as u8) << 4 | float(s.unpack_a, false)? << 2 | p),
        Itof | Utof | Fxcd | Fycd => {
            if s.unpack_a != Unpack::None {
                return Err("operation has no float input");
            }
            let opcode = if matches!(s.op, Itof | Utof) { 246 } else { 187 };
            (opcode, 32 | (matches!(s.op, Utof | Fycd) as u8) << 2 | p)
        }
        Fmov | Mov => (249, mov_selector(s, s.op == Mov)?),
        _ => {
            plain(s)?;
            s.op.fixed().ok_or("invalid Add operation")?
        }
    };
    Ok((op, selector, ma, wa))
}

fn mul_opcode(s: Slot<Mul>) -> Checked<(u8, u8)> {
    use crate::isa::Mul::*;
    match s.op {
        Fmul => Ok((16 + ((s.pack as u8) << 4)
            + (float(s.unpack_a, true)? << 2) + float(s.unpack_b, true)?, 0)),
        Vfmul => Ok((4 + vector(&s)?, 0)),
        Mov | Fmov => Ok((14, mov_selector(&s, s.op == Mov)?)),
        _ => {
            if s.op == Nop && s.dst != Dst::NONE {
                return Err("Mul nop has no destination");
            }
            plain(&s)?;
            s.op.fixed().ok_or("invalid Mul operation")
        }
    }
}
