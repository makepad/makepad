use super::{
    cond_holds,
    exec_int::{Flow, Mem},
    exec_simd_mem,
    insn::DecodedInsn,
    softfloat::{Binary, Format, RoundMode, DOUBLE, HALF, SINGLE},
    softfloat_ext::{expand_imm, Fused},
    Cpu,
};

fn format(ty: u32) -> Format {
    match ty {
        0 => SINGLE,
        3 => HALF,
        _ => DOUBLE,
    }
}

/// Read the addressed scalar, ignoring all higher lanes of its V register.
fn scalar(cpu: &Cpu, reg: u8, fmt: Format) -> u64 {
    cpu.v[reg as usize] as u64 & (fmt.sign() | (fmt.sign() - 1))
}

#[inline(never)]
pub(super) fn slow(cpu: &mut Cpu, mem: &mut Mem, d: DecodedInsn, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    let w = d.aux;
    if matches!((w >> 25) & 15, 4 | 6 | 12 | 14) {
        return exec_simd_mem::slow_fp_mem(cpu, mem, d, pc);
    }
    let fmt = format((w >> 22) & 3);
    let scale = (w >> 10) & 63;
    let fpcr = cpu.fpcr;
    let a = scalar(cpu, d.rn, fmt);
    let b = scalar(cpu, d.rm, fmt);
    let result = if w & (1 << 24) != 0 {
        let c = scalar(cpu, ((w >> 10) & 31) as u8, fmt);
        let neg_sum = w & (1 << 21) != 0;
        let sub = w & (1 << 15) != 0;
        let a = if sub ^ neg_sum { a ^ fmt.sign() } else { a };
        let c = if neg_sum { c ^ fmt.sign() } else { c };
        fmt.fused(Fused::Madd, a, b, c, fpcr, &mut cpu.fpsr)
    } else if w & (1 << 21) == 0 || scale == 0 {
        return integer(cpu, d, fmt, a, pc);
    } else if scale & 31 == 16 {
        let op = (w >> 15) & 63;
        match op {
            0 => a,
            1 => fmt.magnitude(a),
            2 => a ^ fmt.sign(),
            3 => fmt.sqrt(a, fpcr, &mut cpu.fpsr),
            4 | 5 | 7 => fmt.convert(format(op - 4), a, false, fpcr, &mut cpu.fpsr),
            8..=12 | 14 | 15 => {
                let mode = match op {
                    8 => RoundMode::Rn,
                    9 => RoundMode::Rp,
                    10 => RoundMode::Rm,
                    11 => RoundMode::Rz,
                    12 => RoundMode::Ra,
                    _ => RoundMode::from_fpcr(fpcr),
                };
                fmt.round_int(a, mode, op == 14, fpcr, &mut cpu.fpsr)
            }
            _ => return cpu.fault(pc, 0, 0, None),
        }
    } else {
        let cond = (w >> 12) as u8 & 15;
        match scale & 3 {
            1 => {
                cpu.nzcv = if cond_holds(cpu.nzcv, cond) {
                    fmt.cmp(a, b, w & 16 != 0, fpcr, &mut cpu.fpsr)
                } else {
                    (w & 15) << 28
                };
                return Flow::Next;
            }
            3 => {
                if cond_holds(cpu.nzcv, cond) {
                    a
                } else {
                    b
                }
            }
            2 => {
                let op = match cond {
                    0 | 8 => Binary::Mul,
                    1 => Binary::Div,
                    2 => Binary::Add,
                    3 => Binary::Sub,
                    4 => Binary::Max,
                    5 => Binary::Min,
                    6 => Binary::MaxNum,
                    7 => Binary::MinNum,
                    _ => return cpu.fault(pc, 0, 0, None),
                };
                let value = fmt.binary(op, a, b, fpcr, &mut cpu.fpsr);
                if cond == 8 {
                    value ^ fmt.sign()
                } else {
                    value
                }
            }
            _ if scale == 8 => {
                cpu.nzcv = fmt.cmp(a, if w & 8 == 0 { b } else { 0 }, w & 16 != 0, fpcr, &mut cpu.fpsr);
                return Flow::Next;
            }
            _ => expand_imm(fmt, (w >> 13) as u8),
        }
    };
    cpu.v[d.rd as usize] = result.into();
    Flow::Next
}

fn integer(cpu: &mut Cpu, d: DecodedInsn, fmt: Format, a: u64, pc: u64) -> Flow {
    let w = d.aux;
    let op = (w >> 16) & 31;
    let wide = w >> 31 != 0;
    let fbits = if w & (1 << 21) == 0 { 64 - ((w >> 10) & 63) } else { 0 };
    let signed = op & 1 == 0;
    let gpr = cpu.x(d.rn);
    let rd = d.rd as usize;
    match op {
        2 | 3 => {
            let input = if wide {
                gpr
            } else if signed {
                gpr as i32 as u64
            } else {
                gpr as u32 as u64
            };
            cpu.v[rd] = fmt.from_int(input, signed, fbits, cpu.fpcr, &mut cpu.fpsr).into();
        }
        6 => cpu.set_x(d.rd, a),
        7 => cpu.v[rd] = if wide { gpr.into() } else { u128::from(gpr as u32) },
        14 => cpu.set_x(d.rd, (cpu.v[d.rn as usize] >> 64) as u64),
        15 => cpu.v[rd] = (u128::from(gpr) << 64) | u128::from(cpu.v[rd] as u64),
        _ => {
            let mode = match op {
                0 | 1 => RoundMode::Rn,
                4 | 5 => RoundMode::Ra,
                8 | 9 => RoundMode::Rp,
                16 | 17 => RoundMode::Rm,
                24 | 25 => RoundMode::Rz,
                _ => return cpu.fault(pc, 0, 0, None),
            };
            let value = fmt.to_int(a, if wide { 64 } else { 32 }, signed, fbits, mode, cpu.fpcr, &mut cpu.fpsr);
            if wide {
                cpu.set_x(d.rd, value);
            } else {
                cpu.set_w(d.rd, value as u32);
            }
        }
    }
    Flow::Next
}
