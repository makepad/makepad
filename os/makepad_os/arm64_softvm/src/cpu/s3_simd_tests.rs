use super::{decode::decode_insn, insn::Op, s3_tests::split_vector_faults, softfloat::*};
use crate::{
    s2_tests::{one, run_at, vm, words, HLT},
    SoftVm, StepOutcome, PAGE_SIZE, RAM_BASE,
};

const Q: u32 = 1 << 30;
const U: u32 = 1 << 29;
const SCALAR: u32 = Q | 1 << 28;

// V0 = op(V1,V2). These constructors vary the architectural fields without
// sharing the interpreter's lane operations or the decoder's allocation maps.
fn same(flags: u32, size: u32, op: u32) -> u32 {
    0x0e22_0420 | flags | size << 22 | op << 11
}
fn misc(flags: u32, size: u32, op: u32) -> u32 {
    0x0e20_0820 | flags | size << 22 | op << 12
}
fn reduce(flags: u32, size: u32, op: u32) -> u32 {
    misc(flags, size, op) | 1 << 20
}
fn wide(flags: u32, size: u32, op: u32) -> u32 {
    0x0e22_0020 | flags | size << 22 | op << 12
}

fn halves(lo: u64, hi: u64) -> u128 {
    u128::from(lo) | u128::from(hi) << 64
}
fn singles(x: [u32; 4]) -> u128 {
    halves(u64::from(x[0]) | u64::from(x[1]) << 32, u64::from(x[2]) | u64::from(x[3]) << 32)
}
fn halfwords(x: [u16; 8]) -> u128 {
    x.into_iter().rev().fold(0, |v, x| v << 16 | u128::from(x))
}

fn check(v: &mut SoftVm, word: u32, expected: u128) {
    one(v, word);
    assert_eq!(v.cpu.v[0], expected, "word {word:08x}");
}

#[test]
fn simd_int_glibc_memcpy_memchr_permute_and_multipage_st1() {
    let mut v = vm();
    v.cpu.cpacr_el1 = 3 << 20;
    let src = RAM_BASE + 2 * PAGE_SIZE;
    let dst = src + 128;
    let ld = 0x4cdf_70a1; // LD1 {V1.16B},[X5],#16
    let st = 0x4c9f_70c1; // ST1 {V1.16B},[X6],#16
    let movi = 0x4f05_e4a2; // MOVI V2.16B,#0xa5
    let cmeq = 0x6e22_8c20;
    for (word, op) in [(ld, Op::SimdLd1), (st, Op::SimdSt1), (movi, Op::SimdMovi), (cmeq, Op::SimdCmeq)] {
        assert_eq!(decode_insn(word).op, op);
    }
    let bytes = core::array::from_fn::<_, 32, _>(|i| (17 * i) as u8);
    v.ram.write_bytes(src, &bytes).unwrap();
    v.cpu.set_x(5, src);
    v.cpu.set_x(6, dst);
    words(&mut v, RAM_BASE, &[ld, st, ld, st, HLT]);
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    let mut copied = [0; 32];
    v.ram.read_bytes(dst, &mut copied).unwrap();
    assert_eq!((copied, v.cpu.x(5), v.cpu.x(6)), (bytes, src + 32, dst + 32));

    // Pairwise minimum of inverted comparison bytes gives a zero byte for
    // each pair containing the needle. Locate the first pair and resolve
    // which of its two bytes matched. Return 16 if the block had no match.
    words(
        &mut v,
        RAM_BASE,
        &[
            ld,
            movi,
            cmeq,
            0x6e20_5800,
            0x6e20_ac03,
            0x4e08_3c64, // NOT, UMINP, UMOV X4
            0xaa24_03e4,
            0xdac0_0084,
            0xdac0_1084,
            0xd342_fc84, // MVN, RBIT, CLZ, LSR #2
            0xf100_409f,
            0x5400_0080,
            0x3864_6927,
            0x7102_94ff,
            0x9a84_0484,
            HLT,
        ],
    );
    for first in 0..=16 {
        let mut block = [0; 16];
        if first < 16 {
            block[first] = 0xa5;
            block[15] = 0xa5;
        }
        v.ram.write_bytes(dst, &block).unwrap();
        v.cpu.set_x(9, dst);
        v.cpu.set_x(5, dst);
        assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
        assert_eq!(v.cpu.x(4), first as u64);
    }

    copies_and_permutations(&mut v);
    integer_arithmetic(&mut v);
    narrowing_and_shift_boundaries(&mut v);
    // Warm the cache at the address ST1 will overwrite, then execute that
    // store and fall through to the replacement instruction in the same line.
    let nop = 0xd503_201f;
    words(&mut v, RAM_BASE, &[0x4c9f_70a0, nop, nop, nop, 0xd280_002a, HLT, nop, nop]);
    assert_eq!(run_at(&mut v, RAM_BASE + 16, 256), StepOutcome::Halted);
    assert_eq!(v.cpu.x(10), 1);
    v.cpu.v[0] = singles([0xd280_00ea, HLT, nop, nop]);
    v.cpu.set_x(5, RAM_BASE + 16);
    assert_eq!(run_at(&mut v, RAM_BASE, 256), StepOutcome::Halted);
    assert_eq!((v.cpu.x(10), v.cpu.x(5)), (7, RAM_BASE + 32));
    split_vector_faults(&mut v, RAM_BASE + 4 * PAGE_SIZE);
}

fn copies_and_permutations(v: &mut SoftVm) {
    let bytes = core::array::from_fn::<_, 16, _>(|i| i as u8);
    let a = u128::from_le_bytes(bytes);
    let b = u128::from_le_bytes(bytes.map(|i| i + 16));
    let old = 0x9182_7364_5546_3728_190a_fbec_ddce_bfb0;
    for count in 1..=4 {
        // Tables wrap from V31 through V0, which is also the destination.
        let index = [0, 15, 16, 31, 32, 47, 48, 63, 64, 255, 1, 17, 33, 49, 62, 7];
        for tbx in [false, true] {
            for q in [false, true] {
                for r in 0..4 {
                    v.cpu.v[(31 + r) & 31] = u128::from_le_bytes(bytes.map(|i| i + 16 * r as u8));
                }
                v.cpu.v[6] = u128::from_le_bytes(index);
                let expect = core::array::from_fn(|i| {
                    if !q && i >= 8 {
                        0
                    } else if index[i] < count * 16 {
                        index[i]
                    } else if tbx {
                        i as u8 + 16
                    } else {
                        0
                    }
                });
                check(
                    v,
                    0x0e06_03e0 | u32::from(q) << 30 | u32::from(count - 1) << 13 | u32::from(tbx) << 12,
                    u128::from_le_bytes(expect),
                );
            }
        }
    }
    v.cpu.v[1] = a;
    v.cpu.v[2] = b;
    for q in [false, true] {
        let count = if q { 16 } else { 8 };
        for (op, order) in [
            (1, [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30]), // UZP1
            (5, [1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29, 31]),
            (2, [0, 16, 2, 18, 4, 20, 6, 22, 8, 24, 10, 26, 12, 28, 14, 30]), // TRN1
            (6, [1, 17, 3, 19, 5, 21, 7, 23, 9, 25, 11, 27, 13, 29, 15, 31]),
            (3, [0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23]), // ZIP1
            (7, [8, 24, 9, 25, 10, 26, 11, 27, 12, 28, 13, 29, 14, 30, 15, 31]),
        ] {
            let expect = if q {
                order
            } else {
                let mut out = [0; 16];
                match op {
                    1 | 5 => {
                        out[..4].copy_from_slice(&order[..4]);
                        out[4..8].copy_from_slice(&order[8..12]);
                    }
                    7 => out[..8].copy_from_slice(&[4, 20, 5, 21, 6, 22, 7, 23]),
                    _ => out[..8].copy_from_slice(&order[..8]),
                }
                out
            };
            check(v, 0x0e02_0820 | u32::from(q) << 30 | op << 12, u128::from_le_bytes(expect));
        }
        let expect = core::array::from_fn(|i| {
            if i >= count {
                0
            } else if i == 0 {
                count as u8 - 1
            } else {
                15 + i as u8
            }
        });
        check(v, 0x2e02_0020 | u32::from(q) << 30 | ((count - 1) as u32) << 11, u128::from_le_bytes(expect));
    }
    for (flags, op, order) in
        [(0, 0, [7, 6, 5, 4, 3, 2, 1, 0]), (U, 0, [3, 2, 1, 0, 7, 6, 5, 4]), (0, 1, [1, 0, 3, 2, 5, 4, 7, 6])]
    {
        check(v, misc(flags, 0, op), u64::from_le_bytes(order).into());
    }
    check(v, misc(Q, 0, 5), u128::from_le_bytes(bytes.map(|i| i.count_ones() as u8)));
    check(v, misc(Q | U, 1, 5), u128::from_le_bytes(bytes.map(u8::reverse_bits)));
    for (size, expected) in [(1, (old & a) | (!old & b)), (2, (b & a) | (!b & old)), (3, (!b & a) | (b & old))] {
        v.cpu.v[0] = old;
        check(v, same(U, size, 3), (expected as u64).into());
    }
    check(v, 0x0e1e_0420, 0x0f0e_0f0e_0f0e_0f0e); // DUP from high H[7]
    check(v, 0x5e18_0420, a >> 64); // scalar DUP
    check(v, 0x0e04_0fe0, 0); // DUP WZR
    v.cpu.set_x(1, 0xcafe_f00d);
    v.cpu.v[0] = old;
    check(v, 0x4e14_1c20, (old & !(0xffff_ffffu128 << 64)) | (0xcafe_f00du128 << 64));
    v.cpu.v[0] = old;
    check(v, 0x6e0a_7420, (old & !(0xffffu128 << 32)) | (0x0f0eu128 << 32));
    v.cpu.v[1] = 0xffff_ffff_8123_4567_0000_0000_0000_8100;
    for (word, expect) in
        [(0x0e03_2c20, 0xffff_ff81), (0x4e14_2c20, 0xffff_ffff_8123_4567), (0x4e18_3c20, 0xffff_ffff_8123_4567)]
    {
        one(v, word);
        assert_eq!(v.cpu.x(0), expect);
    }
    check(v, 0x6f04_e720, halves(0xff00_00ff_ff00_00ff, 0xff00_00ff_ff00_00ff));
    check(v, 0x0f02_d440, 0x0042_ffff_0042_ffff);
    check(v, 0x2f02_c440, 0xffff_bd00_ffff_bd00);
    v.cpu.v[0] = old;
    check(v, 0x0f02_3440, u128::from(old as u64 | 0x4200_0000_4200));
    v.cpu.v[0] = old;
    check(v, 0x2f02_b440, u128::from(old as u64 & !0x4200_4200_4200_4200));
}

fn integer_arithmetic(v: &mut SoftVm) {
    let repeat = |b| u128::from_le_bytes([b; 16]);
    v.cpu.v[1] = repeat(0x83);
    v.cpu.v[2] = repeat(3);
    check(v, same(Q | U, 0, 19), repeat(0x85)); // PMUL: x XOR (x << 1)
    v.cpu.v[1] = halves(0x8383_8383_8383_8383, 0x0505_0505_0505_0505);
    for (q, product) in [(0, 0x185), (Q, 15)] {
        check(v, wide(q, 0, 14), halfwords([product; 8]));
    }
    for (word, a, b, expected) in [
        (same(Q, 0, 1), repeat(0x7f), repeat(1), repeat(0x7f)),
        (same(U, 0, 5), repeat(1), repeat(2), 0),
        (same(Q, 1, 22), halfwords([0x8000; 8]), halfwords([0x8000; 8]), halfwords([0x7fff; 8])),
        (same(SCALAR | U, 2, 22), 1 << 31, 1 << 31, 0x7fff_ffff),
        (misc(0, 0, 20), halfwords([0x7fff; 8]), 0, u64::from_le_bytes([0x7f; 8]).into()),
        (misc(U, 0, 20), halfwords([0x100; 8]), 0, u64::MAX.into()),
        (misc(Q | U, 0, 18), halfwords([0xffff; 8]), 0, 0x1234), // SQXTUN2
        (0x4f0d_9420, halfwords([0x7fff; 8]), 0, halves(0x1234, 0x7f7f_7f7f_7f7f_7f7f)),
        (0x7f7f_6420, 1u128 << 63, 0, 0), // SQSHLU signed negative -> zero
        (wide(SCALAR, 1, 9), 0x8000, 0x8000, 0x7fff_ffff), // product and add both saturate
    ] {
        v.cpu.v[..3].copy_from_slice(&[0x1234, a, b]);
        v.cpu.fpsr = FPSR_IDC;
        check(v, word, expected);
        assert_eq!(v.cpu.fpsr, FPSR_IDC | FPSR_QC, "QC {word:08x}");
    }
    // A saturated product contributes MAX even when the accumulator is -1.
    v.cpu.v[0] = u32::MAX.into();
    check(v, wide(SCALAR, 1, 9), 0x7fff_fffe);
    v.cpu.v[1] = halves(0x0101_0101_0101_0101, 0xffff_ffff_ffff_ffff);
    v.cpu.v[2] = repeat(3);
    for (q, sum, product, acc, ext) in [(0, 4, 3, 10, 8), (Q, 2, 765, 4, 0xfff8)] {
        check(v, wide(q, 0, 0), halfwords([sum; 8]));
        check(v, wide(q | U, 0, 12), halfwords([product; 8]));
        v.cpu.v[0] = halfwords([7; 8]);
        check(v, wide(q, 0, 8), halfwords([acc; 8]));
        check(v, 0x0f0b_a420 | q, halfwords([ext; 8]));
    }
    v.cpu.v[1] = halfwords([0x01ff; 8]);
    v.cpu.v[2] = halfwords([0x0101; 8]);
    check(v, wide(0, 0, 4), 0x0303_0303_0303_0303);
    v.cpu.v[0] = 0x1234;
    check(v, wide(Q, 0, 4), halves(0x1234, 0x0303_0303_0303_0303));
    check(v, 0x0f08_8c20, 0x0202_0202_0202_0202);
    v.cpu.v[0] = halfwords([1; 8]);
    v.cpu.v[1] = halfwords([3; 8]);
    v.cpu.v[2] = halfwords([0, 0, 0, 0, 0, 0, 0x8000, 7]);
    check(v, 0x6f72_0820, halfwords([22; 8]));
    v.cpu.v[1] = 0x8000;
    v.cpu.fpsr = 0;
    check(v, 0x5f62_c820, 0x7fff);
    assert_eq!(v.cpu.fpsr, FPSR_QC);
    v.cpu.v[18] = singles([0, 0, 0, 7]);
    v.cpu.v[1] = singles([1, 2, 3, u32::MAX]);
    check(v, 0x4fb2_a820, halves(21, (-7i64) as u64));

    // Signed byte shift counts, including both sides of the lane-width boundary.
    v.cpu.v[1] = repeat(0x81);
    v.cpu.v[2] = u128::from_le_bytes([0, 1, 7, 8, 127, 128, 247, 248, 249, 255, 0, 0, 0, 0, 0, 0]);
    for (flags, op, expected, qc) in [
        (0, 8, [129, 2, 128, 0, 0, 255, 255, 255], 0),
        (U, 8, [129, 2, 128, 0, 0, 0, 0, 0], 0),
        (0, 10, [129, 2, 128, 0, 0, 0, 0, 0], 0),
        (U, 10, [129, 2, 128, 0, 0, 0, 0, 1], 0),
        (0, 11, [129, 128, 128, 128, 128, 0, 0, 0], FPSR_QC),
        (U, 11, [129, 255, 255, 255, 255, 0, 0, 1], FPSR_QC),
    ] {
        v.cpu.fpsr = 0;
        check(v, same(flags, 0, op), u64::from_le_bytes(expected).into());
        assert_eq!(v.cpu.fpsr, qc);
    }
    v.cpu.v[1] = halves(0, 1);
    v.cpu.v[2] = halves(0, 2);
    for word in [same(SCALAR | U, 3, 17), misc(SCALAR, 3, 9)] {
        assert_eq!(decode_insn(word).op, Op::SimdCmeq);
        check(v, word, u64::MAX.into());
    }
    v.cpu.v[1] = singles([0xffff_ffff, 0x8000_0000, 0x4000_0000, 0]);
    check(v, misc(Q, 2, 28), singles([0x8000_0000, 0xff80_0000, u32::MAX, u32::MAX]));
    check(v, misc(Q | U, 2, 28), singles([0x8000_0000, 0xb480_0000, 0xff80_0000, u32::MAX]));
    v.cpu.v[1] = singles([1, 2, u32::MAX, 0x8000_0000]);
    for (word, expected) in [
        (reduce(Q, 2, 3), 0xffff_ffff_8000_0002),
        (reduce(Q | U, 2, 3), 0x1_8000_0002),
        (reduce(Q, 2, 10), 2),
        (reduce(Q, 2, 26), 0x8000_0000),
        (reduce(Q, 2, 27), 0x8000_0002),
    ] {
        check(v, word, expected);
    }
    v.cpu.v[1] = halves(u64::MAX, 3);
    check(v, reduce(SCALAR, 3, 27), 2);
}

fn narrowing_and_shift_boundaries(v: &mut SoftVm) {
    let keep = 0x8675_4321_fedc_ba09;
    let bytes = |x| u64::from_le_bytes([x; 8]);
    // Both halves of every immediate narrowing family. The rounded cases
    // see half a unit in the discarded bits. Only the *2 forms read Vd.
    for (u, op, source, byte, sat) in [
        (0, 16, 0x8180, 0x81, false),
        (0, 17, 0x8180, 0x82, false), // SHRN, RSHRN
        (U, 16, 0xffff, 0, true),
        (U, 17, 0x0080, 1, false), // SQSHRUN, SQRSHRUN
        (0, 18, 0x7fff, 127, false),
        (0, 19, 0x7fff, 127, true), // SQSHRN, SQRSHRN
        (U, 18, 0xffff, 255, false),
        (U, 19, 0xffff, 255, true), // UQSHRN, UQRSHRN
    ] {
        for q in [0, Q] {
            v.cpu.v[0] = halves(keep, !keep);
            v.cpu.v[1] = halfwords([source; 8]);
            v.cpu.fpsr = FPSR_IDC;
            let expected = if q == 0 { bytes(byte).into() } else { halves(keep, bytes(byte)) };
            check(v, 0x0f08_0420 | u | q | op << 11, expected);
            assert_eq!(v.cpu.fpsr, FPSR_IDC | if sat { FPSR_QC } else { 0 });
        }
    }
    for (u, op, source, byte, sat) in [
        (0, 18, 0x81fe, 0xfe, false),
        (U, 18, 0xffff, 0, true),
        (0, 20, 0xff78, 0x80, true),
        (U, 20, 0xff78, 255, true),
    ] {
        v.cpu.v[1] = halfwords([source; 8]);
        v.cpu.v[0] = halves(keep, !keep);
        v.cpu.fpsr = 0;
        check(v, misc(Q | u, 0, op), halves(keep, bytes(byte)));
        assert_eq!(v.cpu.fpsr, if sat { FPSR_QC } else { 0 });
    }
    // Destination-sign asymmetry of SUQADD and USQADD, and the signed
    // minimum for SQABS/SQNEG. Scalar B results clear all other bits.
    for (u, op, src, dst, expected, sat) in [
        (0, 3, 255, 128, 127, false),
        (0, 3, 255, 129, 127, true),
        (U, 3, 128, 127, 0, true),
        (U, 3, 128, 128, 0, false),
        (0, 7, 128, 0, 127, true),
        (U, 7, 128, 0, 127, true),
    ] {
        v.cpu.v[..2].copy_from_slice(&[(!255u128) | dst, src]);
        v.cpu.fpsr = 0;
        check(v, misc(SCALAR | u, 0, op), expected);
        assert_eq!(v.cpu.fpsr, if sat { FPSR_QC } else { 0 });
    }
    v.cpu.v[1] = halves(1 << 63, 7);
    for (u, op, expected) in [
        (0, 0, u64::MAX),
        (U, 0, 0), // SSHR/USHR #64
        (0, 2, keep - 1),
        (U, 2, keep), // SSRA/USRA
        (0, 4, 0),
        (U, 4, 1), // SRSHR/URSHR, signed minimum rounds to zero
        (0, 6, keep),
        (U, 6, keep + 1),
        (U, 8, keep), // SRSRA/URSRA and SRI
    ] {
        v.cpu.v[0] = halves(keep, !keep);
        check(v, 0x5f40_0420 | u | op << 11, expected.into());
    }
    // Only the low signed byte is a shift count, even for doubleword lanes.
    v.cpu.v[2] = halves(0x1234_5678_ffff_ffc0, 0x0000_0000_0000_8001);
    check(v, same(Q | U, 3, 10), halves(1, 14));
    v.cpu.v[0] = halves(keep, !keep);
    v.cpu.v[1] = halves(3, 5);
    check(v, 0x7f7f_5420, ((1 << 63) | (keep & !(1 << 63))).into()); // SLI D,#63
    for (u, op, expected) in [(0, 14, i64::MAX as u64), (U, 14, u64::MAX), (U, 12, u64::MAX)] {
        v.cpu.fpsr = 0;
        check(v, 0x5f7f_0420 | u | op << 11, expected.into());
        assert_eq!(v.cpu.fpsr, FPSR_QC);
    }
}

const S1: u32 = 0x3f80_0000;
const S2: u32 = 0x4000_0000;
const S3: u32 = 0x4040_0000;
const S4: u32 = 0x4080_0000;
const S6: u32 = 0x40c0_0000;
const D1: u64 = 0x3ff0_0000_0000_0000;
const D2: u64 = 0x4000_0000_0000_0000;
const D3: u64 = 0x4008_0000_0000_0000;
const D4: u64 = 0x4010_0000_0000_0000;

#[test]
fn simd_fp_vector_arith_pairwise_and_indexed_fma() {
    let mut v = vm();
    v.cpu.cpacr_el1 = 3 << 20;
    check(&mut v, 0x4f03_f700, singles([0x3fc0_0000; 4])); // FMOV #1.5
    check(&mut v, 0x6f04_f400, halves(D2 | 1 << 63, D2 | 1 << 63)); // FMOV #-2.0
    v.cpu.v[1] = singles([S1, S2, S3, S4]);
    v.cpu.v[2] = singles([S3, S4, S1, S2]);
    for (word, expected) in [
        (same(Q, 0, 26), singles([S4, S6, S4, S6])),                       // FADD
        (same(Q | U, 0, 27), singles([S3, 0x4100_0000, S3, 0x4100_0000])), // FMUL
        (same(Q | U, 2, 26), singles([S2; 4])),                            // FABD
        (same(Q | U, 0, 26), singles([S3, 0x40e0_0000, 0x40e0_0000, S3])), // FADDP
        (same(Q | U, 0, 30), singles([S2, S4, S4, S2])),                   // FMAXP
        (same(Q | U, 2, 30), singles([S1, S3, S3, S1])),                   // FMINP
        (same(Q | U, 0, 24), singles([S2, S4, S4, S2])),                   // FMAXNMP
        (same(Q | U, 2, 24), singles([S1, S3, S3, S1])),                   // FMINNMP
        (reduce(SCALAR | U, 0, 13), S3.into()),                            // FADDP S
        (reduce(SCALAR | U, 2, 12), S1.into()),                            // FMINNMP S
    ] {
        check(&mut v, word, expected);
    }
    for (size, expected) in [(0, S4), (2, S1)] {
        for op in [12, 15] {
            check(&mut v, reduce(Q | U, size, op), expected.into());
        }
    }
    // With a signaling NaN in the second pair, a sequential fold would
    // produce 2. ARM reduces each pair first, then combines 1 and a quiet NaN.
    v.cpu.fpsr = 0;
    v.cpu.v[1] = singles([S1, 0x7fc0_0010, 0x7f80_0020, S2]);
    check(&mut v, reduce(Q | U, 0, 12), S1.into());
    assert_eq!(v.cpu.fpsr, FPSR_IOC);

    v.cpu.v[1] = halves(D4, D2);
    v.cpu.v[2] = halves(D2, D4);
    for (word, expected) in [
        (same(Q, 3, 26), halves(D2, D2 | 1 << 63)),       // FSUB
        (same(Q | U, 1, 31), halves(D2, D1 - (1 << 52))), // FDIV
        (same(Q | U, 1, 26), halves(0x4018_0000_0000_0000, 0x4018_0000_0000_0000)),
        (reduce(SCALAR | U, 1, 13), 0x4018_0000_0000_0000), // FADDP D
    ] {
        check(&mut v, word, expected);
    }
    // Exact products cancel down to a single bit below double precision.
    v.cpu.v[1] = halves(D1 + 1, 0);
    v.cpu.v[2] = halves(D1 - 2, D4);
    v.cpu.v[18] = halves(D3, D1 - 2);
    for (word, sub) in [(same(Q, 1, 25), false), (0x4fd2_1820, false), (same(Q, 3, 25), true), (0x4fd2_5820, true)] {
        v.cpu.fpsr = 0;
        v.cpu.v[0] = halves(if sub { D1 } else { D1 | 1 << 63 }, D3);
        check(&mut v, word, halves(if sub { 0x3970_0000_0000_0000 } else { 0xb970_0000_0000_0000 }, D3));
        assert_eq!(v.cpu.fpsr, 0);
    }
    v.cpu.v[1] = singles([S2, S1, S1, S1]);
    v.cpu.v[18] = singles([S4, S4, S4, S3]);
    v.cpu.v[0] = singles([S1; 4]);
    check(&mut v, 0x5fb2_1820, 0x40e0_0000); // FMLA S0,S1,V18.S[3]
    for (flags, expected) in [(0, singles([S6, S3, 0, 0])), (Q, singles([S6, S3, S3, S3]))] {
        check(&mut v, 0x0fb2_9820 | flags, expected); // FMUL by S[3]
    }
    v.cpu.v[1] = singles([1 << 31, 0, 0, 0]);
    v.cpu.v[18] = singles([0, 0, 0, 0x7f80_0000]);
    v.cpu.fpsr = 0;
    check(&mut v, 0x7fb2_9820, 0xc000_0000); // FMULX S0,S1,V18.S[3]
    assert_eq!(v.cpu.fpsr, 0);
    fp_comparisons(&mut v);
    fp_estimates(&mut v);
    fp_conversions(&mut v);
    allocated_encoding_smoke(&mut v);
}

fn fp_comparisons(v: &mut SoftVm) {
    let nan = 0x7fc0_1234;
    let neg = 1u32 << 31;
    v.cpu.v[1] = singles([nan, S1 | neg, S2, neg]);
    v.cpu.v[2] = singles([S1, S1, S1, 0]);
    let yes = u32::MAX;
    for (word, expected, flags) in [
        (same(Q, 0, 28), [0, 0, 0, yes], 0),                // FCMEQ
        (same(Q | U, 0, 28), [0, 0, yes, yes], FPSR_IOC),   // FCMGE
        (same(Q | U, 2, 28), [0, 0, yes, 0], FPSR_IOC),     // FCMGT
        (same(Q | U, 0, 29), [0, yes, yes, yes], FPSR_IOC), // FACGE
        (same(Q | U, 2, 29), [0, 0, yes, 0], FPSR_IOC),     // FACGT
        (misc(Q, 2, 12), [0, 0, yes, 0], FPSR_IOC),         // FCMGT #0
        (misc(Q | U, 2, 12), [0, 0, yes, yes], FPSR_IOC),
        (misc(Q, 2, 13), [0, 0, 0, yes], 0),
        (misc(Q | U, 2, 13), [0, yes, 0, yes], FPSR_IOC),
        (misc(Q, 2, 14), [0, yes, 0, 0], FPSR_IOC),
    ] {
        v.cpu.fpsr = FPSR_QC;
        check(v, word, singles(expected));
        assert_eq!(v.cpu.fpsr, FPSR_QC | flags, "comparison {word:08x}");
    }
    v.cpu.v[1] = singles([0x7f80_4321, neg | 1, 0, 0]);
    v.cpu.fpsr = 0;
    v.cpu.fpcr = FPCR_FZ | FPCR_DN;
    check(v, misc(0, 2, 15), singles([0x7f80_4321, 1, 0, 0])); // FABS is bitwise
    check(v, misc(U, 2, 15), singles([0xff80_4321, 1, 0, 0])); // FNEG
    assert_eq!(v.cpu.fpsr, 0);
    check(v, misc(SCALAR, 2, 13), 0); // quiet comparison still signals on sNaN
    assert_eq!(v.cpu.fpsr, FPSR_IOC);
    v.cpu.fpcr = 0;
}

fn fp_estimates(v: &mut SoftVm) {
    let inf = 0x7f80_0000;
    let neg = 1 << 31;
    v.cpu.v[1] = singles([0, neg, inf, inf | neg]);
    v.cpu.v[2] = singles([inf, inf, 0, 0]);
    v.cpu.fpsr = 0;
    check(v, same(Q, 0, 27), singles([S2, S2 | neg, S2, S2 | neg])); // FMULX
    check(v, same(Q, 0, 31), singles([S2; 4])); // FRECPS
    check(v, same(Q, 2, 31), singles([0x3fc0_0000; 4])); // FRSQRTS
    assert_eq!(v.cpu.fpsr, 0);
    let mul = same(Q | U, 0, 27);
    for rsqrt in [false, true] {
        v.cpu.v[1] = singles([S1; 4]);
        check(v, misc(Q | if rsqrt { U } else { 0 }, 2, 29), singles([0x3f7f_8000; 4]));
        let estimate = v.cpu.v[0];
        v.cpu.v[2] = estimate;
        if rsqrt {
            v.cpu.v[1] = estimate;
            one(v, mul);
            v.cpu.v[2] = v.cpu.v[0];
            v.cpu.v[1] = singles([S1; 4]);
        }
        one(v, same(Q, if rsqrt { 2 } else { 0 }, 31));
        v.cpu.v[1] = estimate;
        v.cpu.v[2] = v.cpu.v[0];
        one(v, mul);
        let refined = v.cpu.v[0] as u32;
        assert!(refined.abs_diff(S1) < 128, "refined estimate {refined:08x}");
        assert_eq!(v.cpu.v[0], singles([refined; 4]));
    }
    v.cpu.v[1] = singles([S1, S4, 0, 0x8000_0000]);
    check(v, misc(Q | U, 2, 31), singles([S1, S2, 0, 0x8000_0000])); // FSQRT
    check(v, misc(SCALAR, 2, 31), S2.into()); // FRECPX(1)
}

fn fp_conversions(v: &mut SoftVm) {
    v.cpu.v[1] = halfwords([0x3c00, 0x4000, 0x4200, 0x4400, 0xc400, 0xc200, 0xc000, 0xbc00]);
    check(v, misc(0, 0, 23), singles([S1, S2, S3, S4]));
    check(v, misc(Q, 0, 23), singles([S4, S3, S2, S1].map(|x| x | 1 << 31)));
    v.cpu.v[1] = singles([S1, S2, S3, S4]);
    check(v, misc(0, 1, 23), halves(D1, D2));
    check(v, misc(Q, 1, 23), halves(D3, D4));
    let low = 0xdead_beef_0123_4567;
    for flags in [0, Q] {
        v.cpu.v[0] = u128::from(low);
        check(
            v,
            misc(flags, 0, 22),
            if flags == Q { halves(low, 0x4400_4200_4000_3c00) } else { 0x4400_4200_4000_3c00 },
        );
    }
    v.cpu.v[1] = halves(D1 + 1, D2);
    for flags in [0, Q, U, U | Q, SCALAR | U] {
        let single = S1 + u32::from(flags & U != 0);
        let pair = u64::from(single) | u64::from(S2) << 32;
        v.cpu.v[0] = u128::from(low);
        v.cpu.fpsr = 0;
        let expected = if flags & (1 << 28) != 0 {
            single.into()
        } else if flags & Q != 0 {
            halves(low, pair)
        } else {
            pair.into()
        };
        check(v, misc(flags, 1, 22), expected);
        assert_eq!(v.cpu.fpsr, FPSR_IXC);
    }
    let minus_two = S2 | 1 << 31;
    let minus_three = S3 | 1 << 31;
    v.cpu.v[1] = singles([0xc020_0000; 4]); // -2.5
    v.cpu.fpcr = 2 << FPCR_RMODE_SHIFT;
    for (u, size, op, expected, flags) in [
        (0, 0, 24, minus_two, 0),
        (0, 2, 24, minus_two, 0),
        (0, 0, 25, minus_three, 0),
        (0, 2, 25, minus_two, 0),
        (U, 0, 24, minus_three, 0),
        (U, 0, 25, minus_three, FPSR_IXC),
        (U, 2, 25, minus_three, 0),
    ] {
        v.cpu.fpsr = 0;
        check(v, misc(Q | u, size, op), singles([expected; 4]));
        assert_eq!(v.cpu.fpsr, flags);
    }
    v.cpu.fpcr = 0;
    for u in [0, U] {
        let input = if u == 0 { 0xc020_0000 } else { 0x4020_0000 };
        v.cpu.v[1] = singles([input; 4]);
        for (size, op, signed, unsigned) in
            [(0, 26, -2, 2), (2, 26, -2, 3), (0, 27, -3, 2), (2, 27, -2, 2), (0, 28, -3, 3)]
        {
            let val = if u == 0 { signed as u32 } else { unsigned };
            check(v, misc(Q | u, size, op), singles([val; 4]));
            check(v, misc(SCALAR | u, size, op), val.into());
        }
        let integer = if u == 0 { (-6i32) as u32 } else { 6 };
        let sign = if u == 0 { 1 << 31 } else { 0 };
        v.cpu.v[1] = singles([integer; 4]);
        for scalar in [false, true] {
            let q = if scalar { SCALAR } else { Q };
            let expect = |val: u32| if scalar { u128::from(val) } else { singles([val; 4]) };
            check(v, misc(q | u, 0, 29), expect(S6 | sign)); // SCVTF/UCVTF, integer
            check(v, 0x0f3e_e420 | q | u, expect(0x3fc0_0000 | sign)); // #2 fractional bits
            v.cpu.v[1] = v.cpu.v[0];
            check(v, 0x0f3e_fc20 | q | u, expect(integer)); // FCVTZS/FCVTZU #2
            v.cpu.v[1] = singles([integer; 4]);
        }
    }
    v.cpu.v[1] = halves(0x8000_0000_0000_0000, 0);
    check(v, 0x5f40_e420, 0xbfe0_0000_0000_0000); // SCVTF D,#64
    v.cpu.v[1] = halves(0xbfe0_0000_0000_0000, D2);
    v.cpu.fpsr = 0;
    check(v, 0x4f40_fc20, halves(1 << 63, i64::MAX as u64));
    assert_eq!(v.cpu.fpsr, FPSR_IOC);
}

/// Run representative words from every allocated arithmetic opcode/size row
/// through the fetch/decode loop. Semantic assertions above use independent
/// expected values. This sweep catches routing holes and debug-mode panics.
fn allocated_encoding_smoke(v: &mut SoftVm) {
    v.cpu.v[1] = 0xff80_0001_8000_7fff_0000_0001_7f80_0000;
    v.cpu.v[2] = 0xffff_ffff_ffff_ffff_8080_7f7f_8080_7f7f;
    let mut execute = |word| {
        if matches!(decode_insn(word).op, Op::SimdIntSlow | Op::SimdFpSlow | Op::SimdCmeq | Op::SimdMovi) {
            one(v, word);
        }
    };
    for flags in [0, Q, U, Q | U, SCALAR, SCALAR | U] {
        for op in 0..16 {
            execute(0x0f00_0420 | flags | op << 12); // modified immediate
        }
        for size in 0..4 {
            let last_lane = 32 - (1 << size);
            for field in 0..16 {
                execute(0x0e00_0420 | flags | last_lane << 16 | field << 11); // copy
                execute(0x0e02_0020 | flags | size << 22 | field << 11); // table, permute, extract
            }
            for op in 0..32 {
                execute(same(flags, size, op));
                execute(misc(flags, size, op));
                execute(reduce(flags, size, op));
                let bits = 8 << size;
                for imm in [bits, 2 * bits - 1] {
                    execute(0x0f00_0420 | flags | imm << 16 | op << 11);
                }
                if op < 16 {
                    execute(wide(flags, size, op));
                    execute(0x0f02_0020 | flags | size << 22 | op << 12);
                }
            }
        }
    }
}
