//! AdvSIMD widening, narrowing, indexed arithmetic and immediate shifts.
use super::{
    exec_simd_int::{lane, mask, mul_high, number, pack, polynomial, right, saturate, Vector},
    Cpu,
};

fn long_product(op: u32, a: i128, b: i128, d: i128, width: u32, fpsr: &mut u32) -> i128 {
    let mut product = a * b;
    let doubling = op & 1 != 0;
    if doubling {
        // Saturation is observable even when the subsequent addition would
        // put the mathematical (unclamped) result back inside the lane.
        product = saturate(2 * product, width, false, fpsr);
    }
    let value = match op {
        8 | 9 => d + product,
        10 | 11 => d - product,
        _ => product,
    };
    if doubling {
        saturate(value, width, false, fpsr)
    } else {
        value
    }
}

pub(super) fn different(v: &Vector, op: u32, fpsr: &mut u32) -> u128 {
    let bits = 8 << v.size;
    let width = 2 * bits;
    let count = if v.scalar { 1 } else { 64 / bits };
    if op == 4 || op == 6 {
        // (R)ADDHN / (R)SUBHN
        return v.narrow(pack(bits, count, |i| {
            let a = i128::from(lane(v.n, width, i));
            let b = i128::from(lane(v.m, width, i));
            right(if op == 4 { a + b } else { a - b }, bits, v.u)
        }));
    }
    pack(width, count, |i| {
        let a = if matches!(op, 1 | 3) {
            number(lane(v.n, width, i), width, v.u)
        } else {
            number(lane(v.half(v.n), bits, i), bits, v.u)
        };
        let b = number(lane(v.half(v.m), bits, i), bits, v.u);
        let d = number(lane(v.d, width, i), width, v.u);
        match op {
            0 | 1 => a + b,
            2 | 3 => a - b,
            5 => d + (a - b).abs(),
            7 => (a - b).abs(),
            14 => polynomial(a as u8, b as u8),
            _ => long_product(op, a, b, d, width, fpsr),
        }
    })
}

/// H:L:M for halfwords (M is an index bit), H:L for words and H for doubles.
pub(super) fn indexed_element(cpu: &Cpu, w: u32, size: u32) -> u64 {
    let h = (w >> 11) & 1;
    let l = (w >> 21) & 1;
    let reg = (w >> 16) & 31;
    let (reg, index) = match size {
        1 => (reg & 15, (h << 2) | (l << 1) | (reg >> 4)),
        2 => (reg, (h << 1) | l),
        _ => (reg, h),
    };
    lane(cpu.v[reg as usize], 8 << size, index)
}

pub(super) fn indexed(cpu: &mut Cpu, v: &Vector, w: u32) -> u128 {
    let op = (w >> 12) & 15;
    let bits = 8 << v.size;
    let elem = indexed_element(cpu, w, v.size);
    if matches!(op, 2 | 3 | 6 | 7 | 10 | 11) {
        let wide_op = 8 + 2 * (op >> 2) + (op & 1);
        let b = number(elem, bits, v.u);
        return pack(2 * bits, if v.scalar { 1 } else { 64 / bits }, |i| {
            let a = number(lane(v.half(v.n), bits, i), bits, v.u);
            let d = number(lane(v.d, 2 * bits, i), 2 * bits, v.u);
            long_product(wide_op, a, b, d, 2 * bits, &mut cpu.fpsr)
        });
    }
    let b = number(elem, bits, false);
    pack(bits, v.lanes(bits), |i| {
        let a = number(lane(v.n, bits, i), bits, false);
        let d = i128::from(lane(v.d, bits, i));
        match op {
            0 => d + a * b,
            4 => d - a * b,
            8 => a * b,
            _ => mul_high(a, b, bits, op == 13, &mut cpu.fpsr),
        }
    })
}

pub(super) fn shift_imm(v: &Vector, w: u32, fpsr: &mut u32) -> u128 {
    let imm = (w >> 16) & 127; // immh:immb, immh != 0
    let bits = 1 << imm.ilog2();
    let left = imm - bits;
    let rshift = 2 * bits - imm;
    let op = (w >> 11) & 31;
    if op == 20 {
        // SSHLL / USHLL
        return pack(2 * bits, 64 / bits, |i| number(lane(v.half(v.n), bits, i), bits, v.u) << left);
    }
    if (16..=19).contains(&op) {
        let count = if v.scalar { 1 } else { 64 / bits };
        return v.narrow(pack(bits, count, |i| {
            let src = lane(v.n, 2 * bits, i);
            let value = right(number(src, 2 * bits, op >= 18 && v.u), rshift, op & 1 != 0);
            if op < 18 && !v.u {
                value
            } else {
                saturate(value, bits, v.u, fpsr)
            }
        }));
    }
    pack(bits, v.lanes(bits), |i| {
        let src = lane(v.n, bits, i);
        let d = i128::from(lane(v.d, bits, i));
        match op {
            0 | 2 | 4 | 6 => {
                let x = right(number(src, bits, v.u), rshift, op & 4 != 0);
                if op & 2 != 0 {
                    x + d
                } else {
                    x
                }
            }
            8 => {
                // SRI preserves the high rshift destination bits.
                let lo = i128::from(mask(bits)) >> rshift;
                (d & !lo) | (i128::from(src) >> rshift)
            }
            10 => {
                // SLI preserves the low left destination bits.
                let keep = if v.u { d & ((1i128 << left) - 1) } else { 0 };
                (i128::from(src) << left) | keep
            }
            _ => {
                let x = number(src, bits, op == 14 && v.u);
                saturate(x << left, bits, v.u, fpsr)
            }
        }
    })
}
