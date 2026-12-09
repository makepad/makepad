//! AdvSIMD floating point. Lanes contain architectural bit patterns and all
//! arithmetic, rounding and exception handling use the scalar software formats.
use super::{
    exec_int::Flow,
    exec_simd_int::{imm8, lane, number, pack, Vector},
    exec_simd_int_wide::indexed_element,
    softfloat::{Binary, Format, RoundMode, DOUBLE, HALF, SINGLE},
    softfloat_ext::{self as ext, Fused},
    Cpu,
};

struct Float<'a> {
    fmt: Format,
    bits: u32,
    fpcr: u32,
    fpsr: &'a mut u32,
}

impl Float<'_> {
    fn binary(&mut self, op: Binary, a: u64, b: u64) -> u64 {
        self.fmt.binary(op, a, b, self.fpcr, self.fpsr)
    }

    fn fused(&mut self, op: Fused, a: u64, b: u64, d: u64) -> u64 {
        self.fmt.fused(op, a, b, d, self.fpcr, self.fpsr)
    }

    fn multiply_add(&mut self, sub: bool, a: u64, b: u64, d: u64) -> u64 {
        self.fused(Fused::Madd, if sub { a ^ self.fmt.sign() } else { a }, b, d)
    }

    fn compare(&mut self, a: u64, b: u64, relation: Relation) -> u64 {
        let flags = self.fmt.cmp(a, b, !matches!(relation, Relation::Eq), self.fpcr, self.fpsr);
        let yes = match relation {
            Relation::Eq => flags == 0x6000_0000,
            Relation::Ge => matches!(flags, 0x6000_0000 | 0x2000_0000),
            Relation::Gt => flags == 0x2000_0000,
        };
        0u64.wrapping_sub(u64::from(yes))
    }

    fn int_to_float(&mut self, x: u64, unsigned: bool, fbits: u32) -> u64 {
        let value = number(x, self.bits, unsigned) as u64;
        self.fmt.from_int(value, !unsigned, fbits, self.fpcr, self.fpsr)
    }

    fn float_to_int(&mut self, x: u64, unsigned: bool, fbits: u32, mode: RoundMode) -> u64 {
        self.fmt.to_int(x, self.bits, !unsigned, fbits, mode, self.fpcr, self.fpsr)
    }

    fn estimate(&mut self, x: u64, rsqrt: bool) -> u64 {
        match (self.bits, rsqrt) {
            (32, false) => ext::frecpe_f32(x as u32, self.fpcr, self.fpsr).into(),
            (32, true) => ext::frsqrte_f32(x as u32, self.fpcr, self.fpsr).into(),
            (_, false) => ext::frecpe_f64(x, self.fpcr, self.fpsr),
            (_, true) => ext::frsqrte_f64(x, self.fpcr, self.fpsr),
        }
    }
}

enum Relation {
    Eq,
    Ge,
    Gt,
}

fn min_max(min: bool, numeric: bool) -> Binary {
    match (min, numeric) {
        (false, false) => Binary::Max,
        (true, false) => Binary::Min,
        (false, true) => Binary::MaxNum,
        (true, true) => Binary::MinNum,
    }
}

#[inline(never)]
pub(super) fn slow(cpu: &mut Cpu, w: u32, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    let v = Vector::read(cpu, w);
    let shift_group = w & (1 << 24) != 0;
    let indexed = shift_group && w & (1 << 10) == 0;
    let index_value = if indexed { indexed_element(cpu, w, v.size) } else { 0 };
    let imm = (w >> 16) & 127;
    let bits = if indexed {
        8 << v.size
    } else if shift_group {
        if imm < 8 {
            32 << u32::from(v.u)
        } else {
            1 << imm.ilog2()
        }
    } else {
        32 << (v.size & 1)
    };
    let mut f = Float { fmt: if bits == 32 { SINGLE } else { DOUBLE }, bits, fpcr: cpu.fpcr, fpsr: &mut cpu.fpsr };
    let result = if indexed {
        let op = (w >> 12) & 15;
        pack(bits, v.lanes(bits), |i| {
            let a = lane(v.n, bits, i);
            let d = lane(v.d, bits, i);
            let result = if op == 9 {
                f.binary(if v.u { Binary::MulX } else { Binary::Mul }, a, index_value)
            } else {
                f.multiply_add(op == 5, a, index_value, d)
            };
            result.into()
        })
    } else if shift_group && imm < 8 {
        let value = ext::expand_imm(f.fmt, imm8(w));
        pack(bits, v.lanes(bits), |_| value.into())
    } else if shift_group {
        let fbits = 2 * bits - imm;
        pack(bits, v.lanes(bits), |i| {
            let x = lane(v.n, bits, i);
            let result = if (w >> 11) & 31 == 28 {
                f.int_to_float(x, v.u, fbits)
            } else {
                f.float_to_int(x, v.u, fbits, RoundMode::Rz)
            };
            result.into()
        })
    } else if w & (1 << 10) != 0 {
        three_same(&v, (w >> 11) & 31, &mut f)
    } else if w & (1 << 20) != 0 {
        reduce(&v, (w >> 12) & 31, &mut f)
    } else {
        two_misc(&v, (w >> 12) & 31, &mut f)
    };
    cpu.v[(w & 31) as usize] = result;
    Flow::Next
}

fn three_same(v: &Vector, op: u32, f: &mut Float<'_>) -> u128 {
    let bits = f.bits;
    let count = v.lanes(bits);
    let alt = v.size & 2 != 0;
    let pairwise = v.u && (matches!(op, 24 | 30) || (op == 26 && !alt));
    pack(bits, count, |i| {
        let (a, b) = if pairwise {
            let src = if i < count / 2 { v.n } else { v.m };
            let j = 2 * i % count;
            (lane(src, bits, j), lane(src, bits, j + 1))
        } else {
            (lane(v.n, bits, i), lane(v.m, bits, i))
        };
        let value = match op {
            24 | 30 => f.binary(min_max(alt, op == 24), a, b),
            25 => f.multiply_add(alt, a, b, lane(v.d, bits, i)),
            26 if !alt => f.binary(Binary::Add, a, b), // FADD / FADDP
            26 if v.u => f.binary(Binary::Abd, a, b),
            26 => f.binary(Binary::Sub, a, b),
            27 => f.binary(if v.u { Binary::Mul } else { Binary::MulX }, a, b),
            28 if !v.u => f.compare(a, b, Relation::Eq),
            28 => f.compare(a, b, if alt { Relation::Gt } else { Relation::Ge }),
            29 => f.compare(f.fmt.magnitude(a), f.fmt.magnitude(b), if alt { Relation::Gt } else { Relation::Ge }),
            _ if v.u => f.binary(Binary::Div, a, b),
            _ => f.fused(if alt { Fused::RSqrtStep } else { Fused::RecipStep }, a, b, 0),
        };
        value.into()
    })
}

fn precision(v: &Vector, widen: bool, f: &mut Float<'_>) -> u128 {
    let (src, dst, bits) = match (widen, v.size & 1) {
        (true, 0) => (HALF, SINGLE, 16),
        (true, _) => (SINGLE, DOUBLE, 32),
        (false, 0) => (SINGLE, HALF, 16),
        (false, _) => (DOUBLE, SINGLE, 32),
    };
    let n = if widen { v.half(v.n) } else { v.n };
    let count = if v.scalar { 1 } else { 64 / bits };
    let value = pack(if widen { 2 * bits } else { bits }, count, |i| {
        let x = lane(n, if widen { bits } else { 2 * bits }, i);
        src.convert(dst, x, !widen && v.u, f.fpcr, f.fpsr).into()
    });
    if widen {
        value
    } else {
        v.narrow(value)
    }
}

fn two_misc(v: &Vector, op: u32, f: &mut Float<'_>) -> u128 {
    if matches!(op, 22 | 23) {
        return precision(v, op == 23, f);
    }
    let bits = f.bits;
    let alt = v.size & 2 != 0;
    pack(bits, v.lanes(bits), |i| {
        let x = lane(v.n, bits, i);
        let value = match op {
            12 => f.compare(x, 0, if v.u { Relation::Ge } else { Relation::Gt }),
            13 if !v.u => f.compare(x, 0, Relation::Eq),
            13 => f.compare(0, x, Relation::Ge),
            14 => f.compare(0, x, Relation::Gt),
            15 if v.u => x ^ f.fmt.sign(),
            15 => f.fmt.magnitude(x),
            24 | 25 => {
                let mode = match (op, v.u, alt) {
                    (24, true, _) => RoundMode::Ra,
                    (24, false, false) => RoundMode::Rn,
                    (24, false, true) => RoundMode::Rp,
                    (_, true, _) => RoundMode::from_fpcr(f.fpcr),
                    (_, false, false) => RoundMode::Rm,
                    (_, false, true) => RoundMode::Rz,
                };
                f.fmt.round_int(x, mode, op == 25 && v.u && !alt, f.fpcr, f.fpsr)
            }
            26..=28 => {
                let mode = match (op, alt) {
                    (26, false) => RoundMode::Rn,
                    (26, true) => RoundMode::Rp,
                    (27, false) => RoundMode::Rm,
                    (27, true) => RoundMode::Rz,
                    _ => RoundMode::Ra,
                };
                f.float_to_int(x, v.u, 0, mode)
            }
            29 if !alt => f.int_to_float(x, v.u, 0),
            29 => f.estimate(x, v.u),
            _ if v.u => f.fmt.sqrt(x, f.fpcr, f.fpsr),
            _ if bits == 32 => ext::frecpx_f32(x as u32, f.fpcr, f.fpsr).into(),
            _ => ext::frecpx_f64(x, f.fpcr, f.fpsr),
        };
        value.into()
    })
}

fn reduce(v: &Vector, op: u32, f: &mut Float<'_>) -> u128 {
    let kind = if op == 13 { Binary::Add } else { min_max(v.size & 2 != 0, op == 12) };
    let elem = |i| lane(v.n, f.bits, i);
    let (a, b) = (elem(0), elem(1));
    if v.scalar {
        return f.binary(kind, a, b).into();
    }
    let (c, d) = (elem(2), elem(3));
    let lo = f.binary(kind, a, b);
    let hi = f.binary(kind, c, d);
    f.binary(kind, lo, hi).into()
}
