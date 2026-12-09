//! AdvSIMD register operations. Read all operands before writing Vd so that
//! overlapping registers (including the old destination) work for every lane.
use super::{exec_int::Flow, exec_simd_int_wide as wide, insn::DecodedInsn, softfloat::FPSR_QC, Cpu};

pub(super) struct Vector {
    pub scalar: bool,
    pub q: bool,
    pub u: bool,
    pub size: u32,
    pub d: u128,
    pub n: u128,
    pub m: u128,
}

impl Vector {
    pub fn read(cpu: &Cpu, w: u32) -> Self {
        Self {
            scalar: w & (1 << 28) != 0,
            q: w & (1 << 30) != 0,
            u: w & (1 << 29) != 0,
            size: (w >> 22) & 3,
            d: cpu.v[(w & 31) as usize],
            n: cpu.v[((w >> 5) & 31) as usize],
            m: cpu.v[((w >> 16) & 31) as usize],
        }
    }

    pub fn lanes(&self, bits: u32) -> u32 {
        if self.scalar {
            1
        } else {
            (if self.q { 128 } else { 64 }) / bits
        }
    }

    pub fn half(&self, value: u128) -> u128 {
        if self.q && !self.scalar {
            value >> 64
        } else {
            value
        }
    }

    pub fn narrow(&self, low: u128) -> u128 {
        if self.q && !self.scalar {
            (low << 64) | u128::from(self.d as u64)
        } else {
            low
        }
    }
}

pub(super) fn mask(bits: u32) -> u64 {
    u64::MAX >> (64 - bits)
}

pub(super) fn lane(v: u128, bits: u32, i: u32) -> u64 {
    (v >> (i * bits)) as u64 & mask(bits)
}

pub(super) fn number(x: u64, bits: u32, unsigned: bool) -> i128 {
    if unsigned {
        i128::from(x)
    } else {
        i128::from(((x << (64 - bits)) as i64) >> (64 - bits))
    }
}

// All callers supply at most one register of lanes, with widths B/H/S/D.
pub(super) fn pack(bits: u32, count: u32, mut elem: impl FnMut(u32) -> i128) -> u128 {
    let mask = u128::from(mask(bits));
    let mut result = 0;
    for i in 0..count {
        result |= (elem(i) as u128 & mask) << (i * bits);
    }
    result
}

pub(super) fn saturate(x: i128, bits: u32, unsigned: bool, fpsr: &mut u32) -> i128 {
    let top = 1i128 << (bits - u32::from(!unsigned));
    let clamped = x.clamp(if unsigned { 0 } else { -top }, top - 1);
    if clamped != x {
        *fpsr |= FPSR_QC;
    }
    clamped
}

pub(super) fn polynomial(a: u8, b: u8) -> i128 {
    let mut product = 0;
    for i in 0..8 {
        if b & (1 << i) != 0 {
            product ^= i128::from(a) << i;
        }
    }
    product
}

pub(super) fn mul_high(a: i128, b: i128, bits: u32, round: bool, fpsr: &mut u32) -> i128 {
    let product = 2 * a * b + (i128::from(round) << (bits - 1));
    saturate(product >> bits, bits, false, fpsr)
}

pub(super) fn right(x: i128, count: u32, round: bool) -> i128 {
    // At and beyond 128 bits even a rounded 64-bit lane is zero or sign-fill.
    if count >= 128 {
        return if round { 0 } else { x >> 127 };
    }
    (x >> count) + i128::from(round && count != 0 && x & (1i128 << (count - 1)) != 0)
}

fn shift(x: i128, count: i8, bits: u32, unsigned: bool, sat: bool, round: bool, fpsr: &mut u32) -> i128 {
    if count < 0 {
        return right(x, u32::from(count.unsigned_abs()), round);
    }
    let left = count as u32;
    if !sat {
        return if left >= bits { 0 } else { x << left };
    }
    let value = if left >= bits { x.signum() << bits } else { x << left };
    saturate(value, bits, unsigned, fpsr)
}

pub(super) fn imm8(w: u32) -> u8 {
    ((((w >> 16) & 7) << 5) | ((w >> 5) & 31)) as u8
}

fn modified_imm(w: u32) -> u128 {
    let imm = u64::from(imm8(w));
    let cmode = (w >> 12) & 15;
    let (bits, value) = match cmode {
        0..=7 => (32, imm << (8 * (cmode >> 1))),
        8..=11 => (16, imm << (8 * ((cmode >> 1) & 1))),
        12 => (32, (imm << 8) | 255),
        13 => (32, (imm << 16) | 65535),
        14 if w & (1 << 29) == 0 => (8, imm),
        _ => {
            let bytes = core::array::from_fn(|i| 0u8.wrapping_sub(((imm >> i) & 1) as u8));
            (64, u64::from_le_bytes(bytes))
        }
    };
    let lo = match bits {
        8 => value * 0x0101_0101_0101_0101,
        16 => value * 0x0001_0001_0001_0001,
        32 => value | (value << 32),
        _ => value,
    };
    if w & (1 << 30) != 0 {
        u128::from(lo) << 64 | u128::from(lo)
    } else {
        lo.into()
    }
}

pub(super) fn fast_movi(cpu: &mut Cpu, d: DecodedInsn, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    cpu.v[d.rd as usize] = modified_imm(d.aux);
    Flow::Next
}

pub(super) fn fast_cmeq(cpu: &mut Cpu, d: DecodedInsn, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    let v = Vector::read(cpu, d.aux);
    let bits = 8 << v.size;
    let m = if d.aux & (1 << 10) != 0 { v.m } else { 0 };
    cpu.v[d.rd as usize] = pack(bits, v.lanes(bits), |i| -i128::from(lane(v.n, bits, i) == lane(m, bits, i)));
    Flow::Next
}

#[inline(never)]
pub(super) fn slow(cpu: &mut Cpu, w: u32, pc: u64) -> Flow {
    if cpu.fp_trapped() {
        return cpu.fp_trap(pc);
    }
    let v = Vector::read(cpu, w);
    let result = if w & (1 << 24) != 0 {
        if w & (1 << 10) == 0 {
            wide::indexed(cpu, &v, w)
        } else if (w >> 19) & 15 != 0 {
            wide::shift_imm(&v, w, &mut cpu.fpsr)
        } else {
            let imm = modified_imm(w);
            let cmode = (w >> 12) & 15;
            let value = match (cmode < 12 && cmode & 1 != 0, v.u) {
                (true, false) => v.d | imm,
                (true, true) => v.d & !imm,
                _ => !imm, // MVNI
            };
            if v.q {
                value
            } else {
                u128::from(value as u64)
            }
        }
    } else if w & (1 << 21) != 0 {
        if w & (1 << 10) != 0 {
            three_same(&v, (w >> 11) & 31, &mut cpu.fpsr)
        } else if w & (1 << 11) == 0 {
            wide::different(&v, (w >> 12) & 15, &mut cpu.fpsr)
        } else if w & (1 << 20) != 0 {
            reduce(&v, (w >> 12) & 31)
        } else {
            two_misc(&v, (w >> 12) & 31, &mut cpu.fpsr)
        }
    } else if w & (1 << 10) != 0 {
        return copy(cpu, &v, w);
    } else {
        permute(cpu, &v, w)
    };
    cpu.v[(w & 31) as usize] = result;
    Flow::Next
}

fn copy(cpu: &mut Cpu, v: &Vector, w: u32) -> Flow {
    let imm5 = (w >> 16) & 31;
    let size = imm5.trailing_zeros();
    let bits = 8 << size;
    let idx = imm5 >> (size + 1);
    let rn = ((w >> 5) & 31) as u8;
    let rd = (w & 31) as u8;
    let op = (w >> 11) & 15;
    let elem = lane(v.n, bits, idx);
    let from_gpr = cpu.x(rn) & mask(bits);
    cpu.v[rd as usize] = if v.u || op == 3 {
        let input = if v.u { lane(v.n, bits, op >> size) } else { from_gpr };
        let pos = bits * idx;
        (v.d & !(u128::from(mask(bits)) << pos)) | (u128::from(input) << pos)
    } else if op == 0 || op == 1 {
        pack(bits, v.lanes(bits), |_| i128::from(if op == 0 { elem } else { from_gpr }))
    } else {
        let value = number(elem, bits, op == 7) as u64;
        if v.q {
            cpu.set_x(rd, value);
        } else {
            cpu.set_w(rd, value as u32);
        }
        return Flow::Next;
    };
    Flow::Next
}

fn permute(cpu: &Cpu, v: &Vector, w: u32) -> u128 {
    if v.u {
        let count = v.lanes(8);
        let offset = (w >> 11) & 15;
        return pack(8, count, |i| {
            let j = offset + i;
            lane(if j < count { v.n } else { v.m }, 8, j % count).into()
        });
    }
    if w & (1 << 11) == 0 {
        let tables = 1 + ((w >> 13) & 3);
        let rn = (w >> 5) & 31;
        return pack(8, v.lanes(8), |i| {
            let idx = lane(v.m, 8, i) as u32;
            if idx < tables * 16 {
                lane(cpu.v[((rn + idx / 16) & 31) as usize], 8, idx % 16).into()
            } else if w & (1 << 12) != 0 {
                lane(v.d, 8, i).into()
            } else {
                0
            }
        });
    }
    let bits = 8 << v.size;
    let count = v.lanes(bits);
    let part = (w >> 14) & 1;
    pack(bits, count, |i| {
        let (from_m, j) = match (w >> 12) & 3 {
            1 => (i >= count / 2, (i * 2 + part) % count), // UZP
            2 => (i & 1 != 0, (i & !1) + part),            // TRN
            _ => (i & 1 != 0, i / 2 + part * count / 2),   // ZIP
        };
        lane(if from_m { v.m } else { v.n }, bits, j).into()
    })
}

fn three_same(v: &Vector, op: u32, fpsr: &mut u32) -> u128 {
    if op == 3 {
        let value = match (v.u, v.size) {
            (false, 0) => v.n & v.m,
            (false, 1) => v.n & !v.m,
            (false, 2) => v.n | v.m,
            (false, _) => v.n | !v.m,
            (true, 0) => v.n ^ v.m,
            (true, 1) => (v.d & v.n) | (!v.d & v.m), // BSL
            (true, 2) => (v.m & v.n) | (!v.m & v.d), // BIT
            (true, _) => (!v.m & v.n) | (v.m & v.d), // BIF
        };
        return if v.q { value } else { u128::from(value as u64) };
    }
    let bits = 8 << v.size;
    let count = v.lanes(bits);
    pack(bits, count, |i| {
        let (a, b) = if matches!(op, 20 | 21 | 23) {
            let src = if i < count / 2 { v.n } else { v.m };
            let j = i * 2 % count;
            (lane(src, bits, j), lane(src, bits, j + 1))
        } else {
            (lane(v.n, bits, i), lane(v.m, bits, i))
        };
        // U selects rounding (not unsigned elements) for SQRDMULH.
        let unsigned = v.u && op != 22;
        let (a, b) = (number(a, bits, unsigned), number(b, bits, unsigned));
        let d = i128::from(lane(v.d, bits, i));
        match op {
            0 => (a + b) >> 1,
            1 => saturate(a + b, bits, v.u, fpsr),
            2 => (a + b + 1) >> 1,
            4 => (a - b) >> 1,
            5 => saturate(a - b, bits, v.u, fpsr),
            6 => -i128::from(a > b),
            7 => -i128::from(a >= b),
            8..=11 => shift(a, b as i8, bits, v.u, op & 1 != 0, op >= 10, fpsr),
            12 | 20 => a.max(b),
            13 | 21 => a.min(b),
            14 => (a - b).abs(),
            15 => d + (a - b).abs(),
            16 if v.u => a - b,
            16 | 23 => a + b,
            17 => -i128::from(a & b != 0),
            18 if v.u => d - a * b,
            18 => d + a * b,
            19 if v.u => polynomial(a as u8, b as u8),
            19 => a * b,
            _ => mul_high(a, b, bits, v.u, fpsr), // SQDMULH / SQRDMULH
        }
    })
}

fn unsigned_estimate(x: u32, rsqrt: bool) -> u32 {
    let index = x >> 23;
    if index < (if rsqrt { 128 } else { 256 }) {
        return u32::MAX;
    }
    let twice_estimate = if rsqrt {
        let midpoint = if index < 256 { 2 * index + 1 } else { 2 * ((index & !1) + 1) };
        (((1u32 << 28) - 1) / midpoint).isqrt()
    } else {
        (1 << 19) / (2 * index + 1)
    };
    twice_estimate.div_ceil(2) << 23
}

fn two_misc(v: &Vector, op: u32, fpsr: &mut u32) -> u128 {
    let bits = if op == 5 { 8 } else { 8 << v.size };
    let count = v.lanes(bits);
    if matches!(op, 2 | 6) {
        return pack(2 * bits, count / 2, |i| {
            let a = number(lane(v.n, bits, 2 * i), bits, v.u);
            let b = number(lane(v.n, bits, 2 * i + 1), bits, v.u);
            a + b + if op == 6 { i128::from(lane(v.d, 2 * bits, i)) } else { 0 }
        });
    }
    if matches!(op, 18 | 20) {
        let n = if v.scalar { 1 } else { 64 / bits };
        return v.narrow(pack(bits, n, |i| {
            let src = number(lane(v.n, 2 * bits, i), 2 * bits, op == 20 && v.u);
            if op == 18 && !v.u {
                src
            } else {
                saturate(src, bits, v.u, fpsr)
            }
        }));
    }
    if op == 19 {
        // SHLL
        return pack(2 * bits, 64 / bits, |i| i128::from(lane(v.half(v.n), bits, i)) << bits);
    }
    pack(bits, count, |i| {
        let x = lane(v.n, bits, i);
        let signed = number(x, bits, false);
        match op {
            0 | 1 => {
                let block = if op == 1 {
                    16
                } else if v.u {
                    32
                } else {
                    64
                };
                lane(v.n, bits, i ^ (block / bits - 1)).into()
            }
            3 => {
                let d = number(lane(v.d, bits, i), bits, v.u);
                saturate(d + number(x, bits, !v.u), bits, v.u, fpsr)
            }
            4 => {
                let value = if !v.u && signed < 0 { !x & mask(bits) } else { x };
                i128::from(value.leading_zeros() - (64 - bits) - u32::from(!v.u))
            }
            5 if !v.u => x.count_ones().into(),
            5 if v.size == 0 => (!x).into(),
            5 => (x as u8).reverse_bits().into(),
            7 => saturate(if v.u { -signed } else { signed.abs() }, bits, false, fpsr),
            8 => -i128::from(if v.u { signed >= 0 } else { signed > 0 }),
            9 => -i128::from(signed <= 0),
            10 => -i128::from(signed < 0),
            11 => {
                if v.u {
                    -signed
                } else {
                    signed.abs()
                }
            }
            _ => unsigned_estimate(x as u32, v.u).into(), // URECPE / URSQRTE
        }
    })
}

fn reduce(v: &Vector, op: u32) -> u128 {
    let bits = 8 << v.size;
    let count = if v.scalar { 2 } else { v.lanes(bits) };
    let elem = |i| number(lane(v.n, bits, i), bits, v.u);
    let value = (1..count).fold(elem(0), |acc, i| match op {
        10 => acc.max(elem(i)),
        26 => acc.min(elem(i)),
        _ => acc + elem(i),
    });
    value as u128 & u128::from(mask(if op == 3 { 2 * bits } else { bits }))
}
