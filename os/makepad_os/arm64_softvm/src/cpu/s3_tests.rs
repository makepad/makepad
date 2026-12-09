use super::{softfloat::*, softfloat_ext::*};
use crate::{
    s2_tests::{one, run_at, trap, vm, words},
    test_asm::{exception, mrs, msr, Exception},
    SoftVm, StepOutcome, PAGE_SIZE, RAM_BASE,
};

const INF: u32 = 0x7f80_0000;
const ONE: u32 = 0x3f80_0000;
const SIGN: u32 = 1 << 31;
const INF64: u64 = 0x7ff0_0000_0000_0000;
const ONE64: u64 = 0x3ff0_0000_0000_0000;
const SIGN64: u64 = 1 << 63;

#[test]
fn softfloat_deterministic_fpcr_fpsr_nan_sqrt_fma_and_f16() {
    let q = 0xffc0_1234;
    let s = 0x7f80_0017;
    let sentinel = FPSR_QC;
    let mut flags = sentinel;
    assert_eq!(add_f32(q, s, 0, &mut flags), s | 0x0040_0000);
    assert_eq!(flags, sentinel | FPSR_IOC);
    assert_eq!(abd_f32(q, ONE, 0, &mut flags), q & !SIGN);
    assert_eq!(sub_f32(ONE, q, 0, &mut flags), q);
    assert_eq!(fma_f32(s, q, s + 1, 0, &mut flags), (s + 1) | 0x0040_0000);
    assert_eq!(fma_f32(s, s + 1, q, 0, &mut flags), s | 0x0040_0000);
    assert_eq!(fma_f32(q, q + 1, q + 2, 0, &mut flags), q + 2);
    assert_eq!(add_f32(q, ONE, FPCR_DN, &mut flags), F32_DEFAULT_NAN);
    assert_eq!(div_f32(ONE, SIGN, 0, &mut flags), SIGN | INF);
    assert_eq!(mul_f32(INF - 1, 0x4000_0000, 0, &mut flags), INF);
    assert_eq!(add_f32(1, SIGN, FPCR_FZ, &mut flags), 0);
    assert_eq!(mul_f32(0x0080_0000, 0x3f00_0000, FPCR_FZ, &mut flags), 0);
    assert_eq!(flags, sentinel | FPSR_IOC | FPSR_DZC | FPSR_OFC | FPSR_IXC | FPSR_IDC | FPSR_UFC);

    for mode in 0..4 {
        let fpcr = mode << FPCR_RMODE_SHIFT;
        flags = 0;
        assert_eq!(add_f32(ONE, 0x3380_0000, fpcr, &mut flags), ONE + u32::from(mode == 1), "half ulp");
        assert_eq!(flags, FPSR_IXC);
        assert_eq!(sub_f32(ONE, ONE, fpcr, &mut flags), if mode == 2 { SIGN } else { 0 });
        assert_eq!(add_f32(SIGN, SIGN, fpcr, &mut flags), SIGN);
        for sign in [0, SIGN] {
            flags = 0;
            let to_inf = mode == 0 || (mode == 1 && sign == 0) || (mode == 2 && sign != 0);
            assert_eq!(mul_f32((INF - 1) | sign, 0x4000_0000, fpcr, &mut flags), sign | (INF - u32::from(!to_inf)));
            assert_eq!(flags, FPSR_OFC | FPSR_IXC);
        }
        flags = 0;
        // The exact square root of two lies between the adjacent encodings.
        assert_eq!(sqrt_f32(0x4000_0000, fpcr, &mut flags), 0x3fb5_04f3 + u32::from(mode == 1));
        assert_eq!(sqrt_f64(0x4000_0000_0000_0000, fpcr, &mut flags), 0x3ff6_a09e_667f_3bcd - u64::from(mode >= 2));
        assert_eq!(flags, FPSR_IXC);
        flags = 0;
        assert_eq!(fma_f64(ONE64 + 1, ONE64 - 2, SIGN64 | ONE64, fpcr, &mut flags), 0xb970_0000_0000_0000);
        // The product and addend cancel to exactly one least subnormal.
        assert_eq!(fma_f64(0x0010_0000_0000_0000, ONE64 + 1, 0x8010_0000_0000_0000, fpcr, &mut flags), 1);
        assert_eq!(flags, 0);
    }
    flags = 0;
    assert_eq!(mul_f32(0x8080_0000, 0x3f00_0000, FPCR_FZ, &mut flags), SIGN);
    assert_eq!(flags, FPSR_UFC, "output flush alone");
    flags = 0;
    assert_eq!(f64_to_f32(0x380f_ffff_e000_0000, 0, &mut flags), 0x0080_0000);
    assert_eq!(flags, FPSR_UFC | FPSR_IXC, "tiny before rounding to normal");
    flags = 0;
    assert_eq!(mul_f32(0x0080_0000, 0x3f00_0000, 0, &mut flags), 0x0040_0000);
    assert_eq!(sqrt_f32(SIGN, 0, &mut flags), SIGN);
    assert_eq!(sqrt_f64(0, 0, &mut flags), 0);
    assert_eq!(sqrt_f64(INF64, 0, &mut flags), INF64);
    assert_eq!(sqrt_f64(1, 0, &mut flags), 0x1e60_0000_0000_0000);
    assert_eq!(flags, 0);
    assert_eq!(sqrt_f32(SIGN | ONE, 0, &mut flags), F32_DEFAULT_NAN);
    assert_eq!(flags, FPSR_IOC);
    for fpcr in [0, FPCR_DN] {
        flags = 0;
        assert_eq!(fma_f32(0, INF, q, fpcr, &mut flags), F32_DEFAULT_NAN);
        assert_eq!(flags, FPSR_IOC);
        flags = 0;
        assert_eq!(
            fma_f32(0, INF, s, fpcr, &mut flags),
            if fpcr == 0 { s | 0x0040_0000 } else { F32_DEFAULT_NAN }
        );
        assert_eq!(flags, FPSR_IOC);
    }
    flags = 0;
    assert_eq!(minnm_f32(q, 1, FPCR_FZ, &mut flags), 0);
    assert_eq!(flags, FPSR_IDC);
    flags = 0;
    assert_eq!(maxnm_f32(q, q + 1, 0, &mut flags), q);
    assert_eq!(max_f32(SIGN, 0, 0, &mut flags), 0);
    assert_eq!(min_f32(0, SIGN, 0, &mut flags), SIGN);
    assert_eq!(cmp_f32(q, 0, false, 0, &mut flags), 0x3000_0000);
    assert_eq!(flags, 0);
    assert_eq!(cmp_f32(1, SIGN, false, FPCR_FZ, &mut flags), 0x6000_0000);
    assert_eq!(flags, FPSR_IDC);
    assert_eq!(cmp_f32(s, 0, false, 0, &mut flags), 0x3000_0000);
    assert_eq!(flags, FPSR_IOC | FPSR_IDC);

    for fpcr in [0, FPCR_AHP] {
        // Exponent boundaries, smallest/largest subnormals and payload bits.
        for h in [0, 1, 0x3ff, 0x400, 0x3555, 0x3c00, 0x7bff, 0x7c00, 0x7c01, 0x7e02, 0x7fff] {
            for sign in [0, 0x8000] {
                flags = 0;
                let half = sign | h;
                let nan = fpcr == 0 && h > 0x7c00;
                let expected = if nan { half | 0x200 } else { half };
                let f = f16_to_f32(half, fpcr | FPCR_FZ, &mut flags);
                let d = f16_to_f64(half, fpcr | FPCR_FZ, &mut flags);
                assert_eq!(f32_to_f16(f, fpcr | FPCR_FZ, &mut flags), expected);
                assert_eq!(f64_to_f16(d, fpcr | FPCR_FZ, &mut flags), expected);
                assert_eq!(flags, if nan && h & 0x200 == 0 { FPSR_IOC } else { 0 });
            }
        }
    }
    flags = 0;
    assert_eq!(f16_to_f32(1, FPCR_FZ, &mut flags), 0x3380_0000);
    assert_eq!(f16_to_f64(0x7fff, FPCR_AHP, &mut flags), 0x40ff_fc00_0000_0000);
    assert_eq!(f16_to_f32(0x7c00, FPCR_AHP, &mut flags), 0x4780_0000);
    assert_eq!(f32_to_f16(q, FPCR_DN, &mut flags), F16_DEFAULT_NAN);
    assert_eq!(flags, 0);
    for (x, expected) in [(q, 0x8000), (q & !SIGN, 0), (INF, 0x7fff), (SIGN | INF, 0xffff), (0x4800_0000, 0x7fff)] {
        flags = 0;
        assert_eq!(f32_to_f16(x, FPCR_AHP, &mut flags), expected);
        assert_eq!(flags, FPSR_IOC);
    }
    flags = 0;
    assert_eq!(f64_to_f32_round_odd(ONE64 + 1, 0, &mut flags), ONE + 1);
    assert_eq!(flags, FPSR_IXC);
    assert_eq!(f64_to_f32_round_odd(ONE64, 0, &mut flags), ONE, "preexisting IXC");
    flags = 0;
    assert_eq!(mulx_f32(SIGN, INF, 0, &mut flags), 0xc000_0000);
    assert_eq!(frecps_f32(0, INF, 0, &mut flags), 0x4000_0000);
    assert_eq!(frsqrts_f64(INF64, SIGN64, 0, &mut flags), 0x3ff8_0000_0000_0000);
    assert_eq!(frecpe_f32(ONE, 0, &mut flags), 0x3f7f_8000);
    assert_eq!(frsqrte_f32(ONE, 0, &mut flags), 0x3f7f_8000);
    assert_eq!(frsqrte_f32(0x4000_0000, 0, &mut flags), 0x3f34_8000);
    assert_eq!(frecpx_f32(SIGN | 1, 0, &mut flags), 0xff00_0000);
    assert_eq!(flags, 0);
    assert_eq!(frecps_f64(ONE64 + 1, (ONE64 - 2) + (1 << 52), 0, &mut flags), 0x3980_0000_0000_0000);
    assert_eq!(flags, 0, "fused reciprocal step cancels to an exact power of two");
    let large = 0x7fe0_0000_0000_0000; // 2^1023
    assert_eq!(frsqrts_f64(large, 0xc000_0000_0000_0000, 0, &mut flags), large);
    assert_eq!(flags, FPSR_IXC, "halving before rounding avoids intermediate overflow");
    flags = 0;
    assert_eq!(fma_f64(INF64, ONE64, SIGN64 | INF64, 0, &mut flags), F64_DEFAULT_NAN);
    assert_eq!(flags, FPSR_IOC);
    flags = 0;
    assert_eq!(add_f64(0xfff8_0000_0000_1234, ONE64, FPCR_DN, &mut flags), F64_DEFAULT_NAN);
    assert_eq!(f64_to_u64(ONE64 - 1, 64, RoundMode::Rz, 0, &mut flags), u64::MAX - 2047);
    assert_eq!(f32_to_i64(0xbf00_0000, 64, RoundMode::Rn, 0, &mut flags), i64::MIN);
    assert_eq!(flags, 0);
    assert_eq!(u64_to_f64(u64::MAX, 64, 0, &mut flags), ONE64);
    assert_eq!(u64_to_f64(u64::MAX, 64, 3 << FPCR_RMODE_SHIFT, &mut flags), ONE64 - 1);
    assert_eq!(f32_to_u32(0xbf00_0000, 0, RoundMode::Rz, 0, &mut flags), 0);
    assert_eq!(flags, FPSR_IXC);
    flags = 0;
    assert_eq!(f32_to_u32(0xbf00_0000, 0, RoundMode::Ra, 0, &mut flags), 0);
    assert_eq!(flags, FPSR_IOC);
    flags = 0;
    assert_eq!(frecpe_f32(1, 0, &mut flags), INF);
    assert_eq!(flags, FPSR_OFC | FPSR_IXC);
    flags = 0;
    assert_eq!(frecpe_f32(INF - 1, FPCR_FZ, &mut flags), 0);
    assert_eq!(flags, FPSR_UFC);
    flags = 0;
    assert_eq!(frsqrte_f32(SIGN | 1, FPCR_FZ, &mut flags), SIGN | INF);
    assert_eq!(flags, FPSR_IDC | FPSR_DZC);
    flags = 0;
    assert_eq!(frsqrte_f32(SIGN | ONE, 0, &mut flags), F32_DEFAULT_NAN);
    assert_eq!(flags, FPSR_IOC);
}

#[test]
fn cpacr_fpen_traps_at_el0_and_el1() {
    let mut v = vm();
    let data = RAM_BASE + PAGE_SIZE;
    let svc = exception(Exception::Svc, 0x1234);
    for el in [0, 1] {
        v.cpu.switch_el_sp(el, el);
        for fpen in 0..4 {
            v.cpu.cpacr_el1 = fpen << 20;
            let blocked = fpen == 0 || fpen == 2 || (fpen == 1 && el == 0);
            for word in [
                0x1e22_2820,
                0x1e26_0020, // FADD, FMOV
                0x3dc0_03e0,
                0x3d80_03e0,
                0xad40_07e0,
                0xad00_07e0, // LDR/STR/LDP/STP Q on SP
                0x4cdf_73e0,
                0x4c9f_73e0,
                0x4c40_83e0,
                0x4d40_c3e0, // LD1/ST1 post, LD2, LD1R
                0x4f00_e400, // MOVI V0.16B,#0
                0x6e22_8c20, // CMEQ V0.16B,V1.16B,V2.16B
                0x4e22_0c20, // SQADD V0.16B,V1.16B,V2.16B
                0x4e22_d420, // FADD V0.4S,V1.4S,V2.4S
                mrs(0, (3, 3, 4, 4, 0)),
                msr((3, 3, 4, 4, 0), 0),
                mrs(0, (3, 3, 4, 4, 1)),
                msr((3, 3, 4, 4, 1), 0),
            ] {
                for bad_sp in [false, true] {
                    let sp = if !blocked || !bad_sp { data } else { u64::MAX };
                    v.cpu.set_active_sp(sp);
                    v.cpu.sctlr_el1 |= 0x1a;
                    v.cpu.v = [u128::MAX; 32];
                    v.cpu.set_x(0, 0x1234);
                    v.cpu.fpcr = 0;
                    v.cpu.fpsr = FPSR_QC;
                    v.cpu.far_el1 = 0x3456;
                    v.ram.try_write_u128(data, 0x5678).unwrap();
                    let regs = v.cpu.regs;
                    let nzcv = v.cpu.nzcv;
                    words(&mut v, RAM_BASE, &[word, svc]);
                    let result = run_at(&mut v, RAM_BASE, 256);
                    if blocked {
                        assert_eq!(
                            result,
                            StepOutcome::Trapped { ec: 7, iss: 0x01e0_0000, pc: RAM_BASE },
                            "EL{el} FPEN {fpen} {word:08x}"
                        );
                        assert_eq!(v.cpu.esr_el1, (7 << 26) | (1 << 25) | 0x01e0_0000);
                        assert_eq!(v.cpu.elr_el1, RAM_BASE);
                        assert_eq!(v.cpu.regs, regs);
                        assert_eq!(v.cpu.v, [u128::MAX; 32]);
                        assert_eq!((v.cpu.nzcv, v.cpu.fpcr, v.cpu.fpsr, v.cpu.far_el1), (nzcv, 0, FPSR_QC, 0x3456));
                        assert_eq!(v.ram.try_read_u128(data).unwrap(), 0x5678);
                    } else {
                        assert_eq!(result, StepOutcome::Trapped { ec: 0x15, iss: 0x1234, pc: RAM_BASE + 4 });
                    }
                }
            }
            if blocked {
                v.cpu.set_active_sp(RAM_BASE + v.ram.size_bytes());
                trap(&mut v, 0x3dc0_03e0, 7, 0x01e0_0000); // aligned SP, unmapped PA
                trap(&mut v, 0x1ea2_2820, 0, 0); // unallocated FP encoding
            }
        }
    }
}

fn precision_word(value: u32, double: bool) -> u128 {
    if double {
        f32_to_f64(value, 0, &mut 0).into()
    } else {
        value.into()
    }
}

fn vector_result(v: &mut SoftVm, word: u32, expected: u128) {
    v.cpu.v[0] = u128::MAX;
    one(v, word);
    assert_eq!(v.cpu.v[0], expected, "scalar result and cleared high lanes for {word:08x}");
}

#[test]
fn scalar_fp_arith_cmp_cvt_and_fcsel() {
    let mut v = vm();
    v.cpu.cpacr_el1 = 3 << 20;
    for double in [false, true] {
        let size = u32::from(double) << 22;
        let scalar = |x| precision_word(x, double);
        let poison = u128::MAX << 64;
        v.cpu.v[1] = poison | scalar(0x4080_0000); // 4
        v.cpu.v[2] = poison | scalar(0x4000_0000); // 2
        v.cpu.v[3] = poison | scalar(ONE);
        let binary = 0x1e22_0820 | size;
        for (opcode, expected) in [
            (0, 0x4100_0000),
            (1, 0x4000_0000),
            (2, 0x40c0_0000),
            (3, 0x4000_0000),
            (4, 0x4080_0000),
            (5, 0x4000_0000),
            (6, 0x4080_0000),
            (7, 0x4000_0000),
            (8, 0xc100_0000),
        ] {
            vector_result(&mut v, binary | opcode << 12, scalar(expected));
        }
        for (control, expected) in
            [(0, 0x4110_0000), (1 << 15, 0xc0e0_0000), (1 << 21, 0xc110_0000), (1 << 21 | 1 << 15, 0x40e0_0000)]
        {
            vector_result(&mut v, 0x1f02_0c20 | size | control, scalar(expected));
        }
        let unary = 0x1e20_4020 | size;
        vector_result(&mut v, unary | 3 << 15, scalar(0x4000_0000));
        v.cpu.v[1] = poison | scalar(SIGN | ONE);
        for (opcode, expected) in [(0, SIGN | ONE), (1, ONE), (2, ONE)] {
            vector_result(&mut v, unary | opcode << 15, scalar(expected));
        }
        vector_result(&mut v, 0x1e2e_1000 | size, scalar(ONE)); // FMOV #1.0
        let nan = scalar(0xffc0_1234);
        v.cpu.v[1] = nan;
        for opcode in 4..=7 {
            vector_result(&mut v, binary | opcode << 12, if opcode < 6 { nan } else { scalar(0x4000_0000) });
        }
        for signal in [0, 16] {
            v.cpu.fpsr = 0;
            one(&mut v, 0x1e22_2020 | size | signal);
            assert_eq!((v.cpu.nzcv, v.cpu.fpsr), (0x3000_0000, u32::from(signal != 0)));
            v.cpu.fpsr = 0;
            one(&mut v, 0x1e22_0429 | size | signal); // FCCMP with EQ false on unordered
            assert_eq!((v.cpu.nzcv, v.cpu.fpsr), (0x9000_0000, 0));
            v.cpu.nzcv = 0x6000_0000;
            one(&mut v, 0x1e22_0429 | size | signal);
            assert_eq!((v.cpu.nzcv, v.cpu.fpsr), (0x3000_0000, u32::from(signal != 0)));
        }
        v.cpu.v[1] = scalar(SIGN | ONE);
        one(&mut v, 0x1e20_2028 | size); // FCMP #0
        assert_eq!(v.cpu.nzcv, 0x8000_0000);
        vector_result(&mut v, 0x1e22_bc20 | size, scalar(SIGN | ONE)); // LT
        vector_result(&mut v, 0x1e22_0c20 | size, scalar(0x4000_0000)); // EQ
        v.cpu.v[1] = scalar(0xc020_0000); // -2.5
        v.cpu.fpcr = 2 << FPCR_RMODE_SHIFT;
        for (opcode, expected) in [
            (8, 0xc000_0000),
            (9, 0xc000_0000),
            (10, 0xc040_0000),
            (11, 0xc000_0000),
            (12, 0xc040_0000),
            (14, 0xc040_0000),
            (15, 0xc040_0000),
        ] {
            v.cpu.fpsr = 0;
            vector_result(&mut v, unary | opcode << 15, scalar(expected));
            assert_eq!(v.cpu.fpsr, if opcode == 14 { FPSR_IXC } else { 0 });
        }
        v.cpu.fpcr = 0;
        v.cpu.v[1] = scalar(0xbf00_0000);
        vector_result(&mut v, unary | 11 << 15, scalar(SIGN)); // FRINTZ -0.5
        conversions(&mut v, double);
    }
    // ARMv8 FNMUL is FPNeg(FPMul(a, b)): rounding and DN happen before the sign flip.
    v.cpu.v[1] = (ONE + 1).into();
    v.cpu.v[2] = (ONE + 1).into();
    for (mode, expected) in [(1, 0xbf80_0003), (2, 0xbf80_0002)] {
        v.cpu.fpcr = mode << FPCR_RMODE_SHIFT;
        v.cpu.fpsr = 0;
        vector_result(&mut v, 0x1e22_8820, expected);
        assert_eq!(v.cpu.fpsr, FPSR_IXC);
    }
    v.cpu.fpcr = 1 << FPCR_RMODE_SHIFT;
    v.cpu.v[1] = (INF - 1).into();
    v.cpu.v[2] = 0x4000_0000;
    v.cpu.fpsr = 0;
    vector_result(&mut v, 0x1e22_8820, (SIGN | INF).into());
    assert_eq!(v.cpu.fpsr, FPSR_OFC | FPSR_IXC);
    v.cpu.fpcr = 0;
    v.cpu.v[1] = ONE.into();
    v.cpu.v[2] = 0x7fc0_1234;
    vector_result(&mut v, 0x1e22_8820, 0xffc0_1234);
    v.cpu.fpcr = FPCR_DN;
    v.cpu.v[1] = 0x7f80_1234;
    v.cpu.v[2] = (ONE + 1).into();
    v.cpu.fpsr = 0;
    vector_result(&mut v, 0x1e22_8820, (SIGN | F32_DEFAULT_NAN).into());
    assert_eq!(v.cpu.fpsr, FPSR_IOC);
    v.cpu.fpcr = 0;
    v.cpu.v[1] = 0x1234_5678_89ab_cdef;
    v.cpu.set_x(2, 0xfedc_ba98_7654_3210);
    one(&mut v, 0x9eaf_0041); // FMOV V1.D[1], X2
    assert_eq!(v.cpu.v[1], 0xfedc_ba98_7654_3210_1234_5678_89ab_cdef);
    one(&mut v, 0x9eae_0023);
    assert_eq!(v.cpu.x(3), v.cpu.x(2));
    vector_memory(&mut v);
}

fn conversions(v: &mut SoftVm, double: bool) {
    let scalar = |x| precision_word(x, double);
    let sz = u32::from(double) << 22;
    let int = 0x1e20_0020 | sz;
    for wide in [false, true] {
        let sf = u32::from(wide) << 31;
        let mask = if wide { u64::MAX } else { u64::from(u32::MAX) };
        let int = int | sf;
        v.cpu.v[1] = scalar(0x4020_0000);
        for (op, expected) in [(0, 2), (4, 3), (8, 3), (16, 2), (24, 2)] {
            for unsigned in [0, 1] {
                v.cpu.fpsr = 0;
                one(v, int | (op + unsigned) << 16);
                assert_eq!((v.cpu.x(0), v.cpu.fpsr), (expected, FPSR_IXC));
            }
        }
        for unsigned in [0, 1] {
            let op = int | (24 + unsigned) << 16;
            for (input, expected) in [
                (F32_DEFAULT_NAN, 0),
                (INF, mask >> u32::from(unsigned == 0)),
                (SIGN | INF, if unsigned == 0 { (mask >> 1) + 1 } else { 0 }),
                (0x7f00_0000, mask >> u32::from(unsigned == 0)),
            ] {
                v.cpu.v[1] = scalar(input);
                v.cpu.fpsr = 0;
                one(v, op);
                assert_eq!((v.cpu.x(0), v.cpu.fpsr), (expected, FPSR_IOC));
            }
            let fixed = (int & !(1 << 21)) | (62 << 10); // two fractional bits
            v.cpu.v[1] = scalar(0x3fc0_0000);
            one(v, fixed | (24 + unsigned) << 16);
            assert_eq!(v.cpu.x(0), 6);
            let negative = unsigned == 0;
            let six = if negative { (-6i64) as u64 } else { 6 };
            v.cpu.set_x(1, six);
            let sign = if negative { SIGN } else { 0 };
            vector_result(v, int | (2 + unsigned) << 16, scalar(sign | 0x40c0_0000));
            vector_result(v, fixed | (2 + unsigned) << 16, scalar(sign | 0x3fc0_0000));
        }
    }
    let gpr = int | u32::from(double) << 31;
    v.cpu.v[1] = u128::MAX;
    one(v, gpr | 6 << 16);
    assert_eq!(v.cpu.x(0), if double { u64::MAX } else { u32::MAX.into() });
    v.cpu.set_x(1, 0xffaa_bbcc_1234_5678);
    vector_result(v, gpr | 7 << 16, if double { 0xffaa_bbcc_1234_5678 } else { 0x1234_5678 });
    let unary = 0x1e20_4020;
    let target_op = if double { 5 } else { 4 };
    for ahp in [0, FPCR_AHP] {
        v.cpu.fpcr = ahp;
        v.cpu.v[1] = 0x7c00;
        vector_result(v, unary | 3 << 22 | target_op << 15, scalar(if ahp == 0 { INF } else { 0x4780_0000 }));
        v.cpu.v[1] = scalar(INF);
        v.cpu.fpsr = 0;
        vector_result(v, unary | sz | 7 << 15, if ahp == 0 { 0x7c00 } else { 0x7fff });
        assert_eq!(v.cpu.fpsr, if ahp == 0 { 0 } else { FPSR_IOC });
    }
    v.cpu.fpcr = 0;
    v.cpu.v[1] = precision_word(0x3fc0_0000, !double);
    vector_result(v, unary | (sz ^ (1 << 22)) | target_op << 15, scalar(0x3fc0_0000));
}

fn vector_memory(v: &mut SoftVm) {
    let base = RAM_BASE + 4 * PAGE_SIZE;
    let pattern = 0xffee_ddcc_bbaa_9988_7766_5544_3322_1100;
    for (size, width) in [(0, 1), (1, 2), (2, 4), (3, 8), (0, 16)] {
        let q = u32::from(width == 16) << 23;
        let mask = u128::MAX >> (128 - 8 * width);
        let store = size << 30 | q | 0x3c00_00a0; // V0, [X5]
        for (addr_mode, offset, wb) in [
            (1 << 24 | 2 << 10, 2 * width, 0),           // scaled imm12
            (0x1f0 << 12, -16, 0),                       // unscaled -16
            (0x1f0 << 12 | 3 << 10, -16, -16),           // pre-index
            (16 << 12 | 1 << 10, 0, 16),                 // post-index
            (1 << 21 | 2 << 16 | 0xd800, -2 * width, 0), // SXTW #scale
        ] {
            let at = base.wrapping_add_signed(offset.into());
            v.cpu.set_x(2, 0xffff_fffe);
            v.cpu.set_x(5, base);
            v.cpu.v[0] = pattern;
            v.ram.try_write_u128(at, 0).unwrap();
            one(v, store | addr_mode);
            assert_eq!(v.ram.try_read_u128(at).unwrap(), pattern & mask);
            assert_eq!(v.cpu.x(5), base.wrapping_add_signed(wb));
            v.cpu.set_x(5, base);
            vector_result(v, store | addr_mode | 1 << 22, pattern & mask);
        }
    }
    for (size, width) in [(0, 4), (1, 8), (2, 16)] {
        let mask = u128::MAX >> (128 - width * 8);
        v.ram.try_write_u128(RAM_BASE + 256, pattern).unwrap();
        vector_result(v, 0x1c00_0000 | size << 30 | 64 << 5, pattern & mask);
        for mode in 0..4 {
            let pair = 0x2c00_00a0 | size << 30 | mode << 23 | 1 << 15 | 1 << 10; // V0,V1,[X5]
            v.cpu.set_x(5, base);
            v.cpu.v[0] = pattern;
            v.cpu.v[1] = !pattern;
            one(v, pair);
            assert_eq!(v.cpu.x(5), base + if mode & 1 != 0 { width } else { 0 });
            let mut stored = [0; 32];
            let n = width as usize;
            v.ram.read_bytes(if mode == 1 { base } else { base + width }, &mut stored[..2 * n]).unwrap();
            assert_eq!(&stored[..n], &pattern.to_le_bytes()[..n]);
            assert_eq!(&stored[n..2 * n], &(!pattern).to_le_bytes()[..n]);
            v.cpu.set_x(5, base);
            v.cpu.v[0] = u128::MAX;
            v.cpu.v[1] = u128::MAX;
            one(v, pair | 1 << 22);
            assert_eq!((v.cpu.v[0], v.cpu.v[1]), (pattern & mask, !pattern & mask));
        }
    }
    structure_memory(v, base);
    v.cpu.sctlr_el1 |= 0xa;
    v.cpu.set_active_sp(base + 1);
    trap(v, 0x3dc0_03e0, 0x26, 0);
    v.cpu.set_x(5, base + 1);
    trap(v, 0x3dc0_00a0, 0x25, 0x21);
    trap(v, 0x4c00_84a0, 0x25, 0x61); // ST2 .8H alignment is two bytes.
    v.cpu.set_x(5, base + 2);
    one(v, 0x4c00_84a0);
    v.cpu.sctlr_el1 &= !2;
}

fn structure_memory(v: &mut SoftVm, base: u64) {
    let bytes: [u8; 64] = core::array::from_fn(|i| (i + 1) as u8);
    for q in 0..2 {
        let width = 8 << q;
        for (opcode, count, interleaved) in
            [(7, 1, false), (10, 2, false), (6, 3, false), (2, 4, false), (8, 2, true), (4, 3, true), (0, 4, true)]
        {
            let word = 0x0c9f_04bf | q << 30 | opcode << 12; // H, V31.., [X5], #imm
            let len = width * count;
            v.ram.write_bytes(base, &bytes).unwrap();
            v.cpu.set_x(5, base);
            v.cpu.v = [u128::MAX; 32];
            one(v, word | 1 << 22);
            assert_eq!(v.cpu.x(5), base + len as u64);
            for r in 0..count {
                let mut expected = [0; 16];
                for lane in 0..width / 2 {
                    let i = if interleaved { (lane * count + r) * 2 } else { r * width + 2 * lane };
                    expected[2 * lane..2 * lane + 2].copy_from_slice(&bytes[i..i + 2]);
                }
                assert_eq!(v.cpu.v[(31 + r) & 31].to_le_bytes(), expected);
            }
            v.cpu.set_x(5, base);
            v.cpu.set_x(2, 83);
            v.ram.write_bytes(base, &[0; 64]).unwrap();
            one(v, word & !(31 << 16) | 2 << 16);
            assert_eq!(v.cpu.x(5), base + 83);
            let mut stored = [0; 64];
            v.ram.read_bytes(base, &mut stored).unwrap();
            assert_eq!(stored[..len], bytes[..len]);
            assert_eq!(stored[len..], [0; 64][len..]);
        }
        // Single-element structures. Address the last lane of each width.
        for count in 1usize..=4 {
            let fields = (((count - 1) & 1) as u32) << 21 | (((count - 1) & 2) as u32) << 12;
            let single = 0x0d9f_00bf | (q << 30) | fields;
            for (size, selector) in [(1, 0x1c00), (2, 0x5800), (4, 0x9000), (8, 0x8400)] {
                v.ram.write_bytes(base, &bytes).unwrap();
                v.cpu.v = [u128::MAX; 32];
                v.cpu.set_x(5, base);
                one(v, single | 1 << 22 | selector);
                assert_eq!(v.cpu.x(5), base + (size * count) as u64);
                for r in 0..count {
                    let mut expected = [255; 16];
                    expected[width - size..width].copy_from_slice(&bytes[r * size..(r + 1) * size]);
                    assert_eq!(v.cpu.v[(31 + r) & 31].to_le_bytes(), expected);
                }
                v.cpu.set_x(5, base + 128);
                one(v, single | selector);
                let mut stored = [0; 32];
                v.ram.read_bytes(base + 128, &mut stored[..size * count]).unwrap();
                assert_eq!(stored[..size * count], bytes[..size * count]);
            }
            v.cpu.set_x(5, base);
            one(v, single | 1 << 22 | 0xc800); // LD1R..LD4R .2S/.4S
            assert_eq!(v.cpu.x(5), base + (count * 4) as u64);
            for r in 0..count {
                let expected: [u8; 16] = core::array::from_fn(|i| if i < width { bytes[4 * r + i % 4] } else { 0 });
                assert_eq!(v.cpu.v[(31 + r) & 31].to_le_bytes(), expected);
            }
        }
    }
}

pub(super) fn split_vector_faults(v: &mut SoftVm, data: u64) {
    // A block for code and two adjacent L3 pages for VA 0..8191. Only the
    // second page is read-only. Exercise failed write permission, failed
    // private-page allocation, and an unmapped read through the real MMU.
    let l1 = data + 4 * PAGE_SIZE;
    let l2 = l1 + PAGE_SIZE;
    let l3 = l2 + PAGE_SIZE;
    let first_end = data + PAGE_SIZE;
    let second = data + 3 * PAGE_SIZE;
    for (at, desc) in [(l1 + 8, RAM_BASE | 0x401), (l1, l2 | 3), (l2, l3 | 3), (l3, data | 0x403)] {
        v.ram.try_write_u64(at, desc).unwrap();
    }
    v.cpu.ttbr0_el1 = l1;
    v.cpu.tcr_el1 = 25 | (25 << 16) | (2 << 30) | (2 << 32);
    v.cpu.sctlr_el1 |= 1;
    let first_page: [u8; PAGE_SIZE as usize] = core::array::from_fn(|i| (i ^ (i >> 8)) as u8);
    v.ram.write_bytes(data, &first_page).unwrap();
    v.ram.write_bytes(second, &[0xab; 64]).unwrap();
    for (desc, fail_alloc, load, iss) in
        [(second | 0x483, false, false, 0x4f), (second | 0x403, true, false, 0x50), (0, false, true, 0x07)]
    {
        v.ram.try_write_u64(l3 + 8, desc).unwrap();
        v.mmu.flush_all(&mut v.cpu);
        v.bus.fail_preflight_page = fail_alloc.then_some(second);
        for store in [0x3c81_04a0, 0xac81_04a0, 0x4c9f_70a0, 0x4c9f_20a0, 0x4c9f_80a0, 0x4c9f_00a0] {
            // STR/STP Q, ST1 (one and four registers), ST2/ST4 post
            v.cpu.set_x(5, PAGE_SIZE - 8);
            v.cpu.v = [0x1234; 32];
            trap(v, store | u32::from(load) << 22, 0x25, iss);
            assert_eq!((v.cpu.far_el1, v.cpu.x(5)), (PAGE_SIZE, PAGE_SIZE - 8));
            assert_eq!(v.cpu.v, [0x1234; 32]);
            let mut actual = [0; PAGE_SIZE as usize];
            v.ram.read_bytes(data, &mut actual).unwrap();
            assert_eq!(actual, first_page, "first page changed on fault {store:08x}");
            v.ram.read_bytes(second, &mut actual[..64]).unwrap();
            assert_eq!(actual[..64], [0xab; 64]);
        }
    }
    v.bus.fail_preflight_page = None;
    v.ram.try_write_u64(l3 + 8, second | 0x403).unwrap();
    v.mmu.flush_all(&mut v.cpu);
    let bytes: [u8; 64] = core::array::from_fn(|i| i as u8);
    v.ram.write_bytes(first_end - 8, &bytes[..8]).unwrap();
    v.ram.write_bytes(second, &bytes[8..]).unwrap();
    v.cpu.set_x(5, PAGE_SIZE - 8);
    one(v, 0x4cdf_20a0); // LD1 {V0..V3}, [X5], #64
    for (reg, expected) in v.cpu.v.iter().zip(bytes.chunks_exact(16)) {
        assert_eq!(&reg.to_le_bytes(), expected);
    }
    assert_eq!(v.cpu.x(5), PAGE_SIZE + 56);
    v.cpu.v[..4].reverse();
    v.cpu.set_x(5, PAGE_SIZE - 8);
    one(v, 0x4c9f_20a0);
    let mut stored = [0; 64];
    v.ram.read_bytes(first_end - 8, &mut stored[..8]).unwrap();
    v.ram.read_bytes(second, &mut stored[8..]).unwrap();
    assert!(stored.chunks_exact(16).eq(bytes.chunks_exact(16).rev()));

    // The first page is now MMIO. A Q store uses two 8-byte bus writes.
    // Failing to prepare the following RAM page must suppress both writes.
    v.ram.try_write_u64(l3, 0x403).unwrap();
    v.mmu.flush_all(&mut v.cpu);
    v.cpu.set_x(5, PAGE_SIZE - 16);
    let before = v.bus.writes;
    one(v, 0x3d80_00a0);
    assert_eq!(v.bus.writes, before + 2);
    v.bus.fail_preflight_page = Some(second);
    trap(v, 0xac81_04a0, 0x25, 0x50); // STP Q0,Q1,[X5],#32
    assert_eq!((v.bus.writes, v.cpu.x(5), v.cpu.far_el1), (before + 2, PAGE_SIZE - 16, PAGE_SIZE));
    v.bus.fail_preflight_page = None;
}
