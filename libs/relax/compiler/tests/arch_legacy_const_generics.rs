//! core::arch intrinsics with an immediate operand are called as stdarch spells them, with the
//! immediate as an argument (`rustc_legacy_const_generics`): aho-corasick's NEON Teddy calls
//! `vshrq_n_u8(v, BITS)` and `vextq_u8(a, b, N)` (relax issue 21). Each call is checked against
//! the turbofish form and a scalar model of the lanes.
#![allow(unused_unsafe)]

#[cfg(target_arch = "aarch64")]
#[test]
fn neon_shift_and_ext_immediates_are_arguments() {
    use std::arch::aarch64::*;
    use std::mem::transmute;
    let bytes: [u8; 16] = [0x80, 0x01, 0x7f, 0xff, 0x10, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc];
    let other: [u8; 16] = core::array::from_fn(|i| i as u8);
    unsafe {
        let u8s: uint8x16_t = transmute(bytes);
        let s8s: int8x16_t = transmute(bytes);
        let u16s: uint16x8_t = transmute(bytes);
        let s16s: int16x8_t = transmute(bytes);
        let u64s: uint64x2_t = transmute(bytes);
        let s64s: int64x2_t = transmute(bytes);
        let b8 = |v: [u8; 16]| v;
        assert_eq!(b8(transmute(vshrq_n_u8(u8s, 3))), b8(transmute(vshrq_n_u8::<3>(u8s))));
        assert_eq!(b8(transmute(vshrq_n_u8(u8s, 3))), bytes.map(|x| x >> 3));
        assert_eq!(b8(transmute(vshlq_n_u8(u8s, 2))), bytes.map(|x| x << 2));
        // relax issue 42: shift right and insert keeps the top N bits of the first operand
        let b: uint8x16_t = transmute(other);
        let sri = |n: u32| -> [u8; 16] { core::array::from_fn(|i| if n == 8 { bytes[i] } else { (bytes[i] & !(0xff >> n)) | (other[i] >> n) }) };
        assert_eq!(b8(transmute(vsriq_n_u8(u8s, b, 3))), sri(3));
        assert_eq!(b8(transmute(vsriq_n_u8(u8s, b, 3))), b8(transmute(vsriq_n_u8::<3>(u8s, b))));
        assert_eq!(b8(transmute(vsriq_n_u8(u8s, b, 1))), sri(1));
        assert_eq!(b8(transmute(vsriq_n_u8(u8s, b, 8))), sri(8));
        assert_eq!(b8(transmute(vshrq_n_s8(s8s, 2))), bytes.map(|x| ((x as i8) >> 2) as u8));
        assert_eq!(b8(transmute(vshlq_n_s8(s8s, 1))), bytes.map(|x| ((x as i8) << 1) as u8));
        let w16: [u16; 8] = transmute(bytes);
        let i16s: [i16; 8] = transmute(bytes);
        assert_eq!(transmute::<_, [u16; 8]>(vshrq_n_u16(u16s, 5)), w16.map(|x| x >> 5));
        assert_eq!(transmute::<_, [u16; 8]>(vshlq_n_u16(u16s, 4)), w16.map(|x| x << 4));
        assert_eq!(transmute::<_, [i16; 8]>(vshlq_n_s16(s16s, 3)), i16s.map(|x| x << 3));
        let w64: [u64; 2] = transmute(bytes);
        let i64s: [i64; 2] = transmute(bytes);
        assert_eq!(transmute::<_, [u64; 2]>(vshrq_n_u64(u64s, 9)), w64.map(|x| x >> 9));
        assert_eq!(transmute::<_, [u64; 2]>(vshlq_n_u64(u64s, 7)), w64.map(|x| x << 7));
        assert_eq!(transmute::<_, [i64; 2]>(vshrq_n_s64(s64s, 63)), i64s.map(|x| x >> 63));
        assert_eq!(transmute::<_, [i64; 2]>(vshlq_n_s64(s64s, 1)), i64s.map(|x| x << 1));
        let ext = |n: usize| -> [u8; 16] { core::array::from_fn(|i| if i + n < 16 { bytes[i + n] } else { other[i + n - 16] }) };
        assert_eq!(b8(transmute(vextq_u8(u8s, b, 0))), ext(0));
        assert_eq!(b8(transmute(vextq_u8(u8s, b, 1))), ext(1));
        assert_eq!(b8(transmute(vextq_u8(u8s, b, 15))), ext(15));
        assert_eq!(b8(transmute(vextq_u8(u8s, b, 15))), b8(transmute(vextq_u8::<15>(u8s, b))));
        assert_eq!(b8(transmute(vextq_s8(s8s, transmute(b), 7))), ext(7));
        let d: [u8; 8] = transmute(vext_u8(vget_low_u8(u8s), vget_low_u8(b), 3));
        assert_eq!(d, [bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], other[0], other[1], other[2]]);
        let q16: [u16; 8] = transmute(vextq_u16(u16s, transmute(b), 6));
        let o16: [u16; 8] = transmute(other);
        assert_eq!(q16, [w16[6], w16[7], o16[0], o16[1], o16[2], o16[3], o16[4], o16[5]]);
        let q64: [u64; 2] = transmute(vextq_u64(u64s, transmute(b), 1));
        let o64: [u64; 2] = transmute(other);
        assert_eq!(q64, [w64[1], o64[0]]);
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn sse2_and_avx512_arithmetic_shift_immediates_are_arguments() {
    use std::arch::x86_64::*;
    use std::mem::transmute;
    let words: [i16; 8] = [-32768, -1, 0, 1, 255, -256, 32767, -12345];
    unsafe {
        let v: __m128i = transmute(words);
        assert_eq!(transmute::<_, [i16; 8]>(_mm_srai_epi16(v, 3)), words.map(|x| x >> 3));
        assert_eq!(transmute::<_, [i16; 8]>(_mm_srai_epi16(v, 3)), transmute::<_, [i16; 8]>(_mm_srai_epi16::<3>(v)));
        if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl") {
            srai_epi64(transmute([i64::MIN + 5, 77]));
        }
    }
    #[target_feature(enable = "avx512f,avx512vl")]
    unsafe fn srai_epi64(v: std::arch::x86_64::__m128i) {
        use std::arch::x86_64::*;
        use std::mem::transmute;
        assert_eq!(transmute::<_, [i64; 2]>(_mm_srai_epi64(v, 2)), [(i64::MIN + 5) >> 2, 77 >> 2]);
    }
}

#[cfg(any(target_arch = "aarch64", relax))]
#[test]
fn neon_pairwise_add_and_lane_bits() {
    use core::arch::aarch64::*;
    use core::hint::black_box;
    use core::mem::transmute;

    // SAFETY: NEON is baseline on AArch64. Each array has the vector's lane layout.
    unsafe {
        let a: float32x4_t = transmute(black_box([1.5f32, 2.0, -0.0, -0.0]));
        let b: float32x4_t = transmute(black_box([8.0f32, -16.0, f32::from_bits(1), f32::from_bits(2)]));
        let p = vpaddq_f32(a, b);
        let expected = [3.5f32.to_bits(), (-0.0f32).to_bits(), (-8.0f32).to_bits(), 3];
        assert_eq!(transmute::<_, [u32; 4]>(p), expected);
        assert_eq!([
            vgetq_lane_f32(p, 0).to_bits(), vgetq_lane_f32::<1>(p).to_bits(),
            vgetq_lane_f32(p, 2).to_bits(), vgetq_lane_f32::<3>(p).to_bits(),
        ], expected);
        let half = vpadd_f32(vget_low_f32(a), vget_high_f32(b));
        assert_eq!(transmute::<_, [u32; 2]>(half), [expected[0], expected[3]]);
        let q = vsetq_lane_f32(f32::from_bits(0xffc0_1234), a, 2);
        assert_eq!(vgetq_lane_f32(vpaddq_f32(q, q), 1).to_bits(), 0xffc0_1234);
        assert_eq!(transmute::<_, [u32; 4]>(vdupq_laneq_f32(q, 2)), [0xffc0_1234; 4]);

        let x: float64x2_t = transmute(black_box([3.0f64, -4.0]));
        let y = vdupq_n_f64(black_box(-0.0));
        let sums = vpaddq_f64(x, y);
        assert_eq!(vgetq_lane_f64(sums, 0).to_bits(), (-1.0f64).to_bits());
        assert_eq!(vgetq_lane_f64(sums, 1).to_bits(), (-0.0f64).to_bits());
        let i: int32x4_t = transmute(black_box([i32::MAX, 1, i32::MIN, -1]));
        let j: int32x4_t = transmute(black_box([4i32, 5, 6, 7]));
        assert_eq!(transmute::<_, [i32; 4]>(vpaddq_s32(i, j)), [i32::MIN, i32::MAX, 9, 13]);
    }
}

#[cfg(any(target_arch = "x86_64", relax))]
#[test]
fn sse_scalar_arithmetic_and_horizontal_sum_bits() {
    use core::arch::x86_64::*;
    use core::hint::black_box;
    use core::mem::transmute;

    // SAFETY: SSE is baseline on x86-64. All four lanes are initialized.
    unsafe {
        let bits = black_box([6.0f32.to_bits(), 0x8000_0000, 0x7f80_1234, 0xffc0_abcd]);
        let a: __m128 = transmute(bits);
        let b: __m128 = transmute(black_box([2.0f32, 9.0, 0.0, f32::INFINITY]));
        for (result, low) in [
            (_mm_add_ss(a, b), 8.0f32), (_mm_sub_ss(a, b), 4.0),
            (_mm_mul_ss(a, b), 12.0), (_mm_div_ss(a, b), 3.0),
        ] {
            assert_eq!(transmute::<_, [u32; 4]>(result), [low.to_bits(), bits[1], bits[2], bits[3]]);
        }
        let nan: __m128 = transmute(black_box([0x7f80_4321u32, 1, 2, 3]));
        assert_eq!(transmute::<_, [u32; 4]>(_mm_add_ss(nan, b)), [0x7fc0_4321, 1, 2, 3]);
        // The instructions quiet a signaling NaN, also beside a constant that makes the operation
        // an identity. LLVM folds those to the operand itself, so rustc gets run-time values.
        let k = |x: f32| _mm_set_ss(if cfg!(relax) { x } else { black_box(x) });
        let quiet_nan: __m128 = transmute(black_box([0xffc0_5678u32, 4, 5, 6]));
        for (result, low) in [
            (_mm_sub_ss(nan, k(0.0)), 0x7fc0_4321u32), (_mm_div_ss(nan, k(1.0)), 0x7fc0_4321),
            (_mm_mul_ss(nan, k(1.0)), 0x7fc0_4321), (_mm_add_ss(nan, k(-0.0)), 0x7fc0_4321),
            (_mm_mul_ss(k(1.0), nan), 0x7fc0_4321), (_mm_add_ss(k(-0.0), nan), 0x7fc0_4321),
            (_mm_mul_ss(k(f32::INFINITY), k(0.0)), 0xffc0_0000), (_mm_div_ss(k(0.0), k(0.0)), 0xffc0_0000),
        ] {
            assert_eq!(_mm_cvtss_f32(result).to_bits(), low);
        }
        // Of two NaNs the first operand's payload wins; LLVM may swap the operands.
        if cfg!(relax) {
            assert_eq!(_mm_cvtss_f32(_mm_add_ss(nan, quiet_nan)).to_bits(), 0x7fc0_4321);
            assert_eq!(_mm_cvtss_f32(_mm_add_ss(quiet_nan, nan)).to_bits(), 0xffc0_5678);
        }
        let x: __m128 = transmute(black_box([16777216.0f32, 1.0, -16777216.0, 1.0]));
        let pairs = _mm_add_ps(x, _mm_shuffle_ps(x, x, 0xb1));
        let sum = _mm_add_ss(pairs, _mm_movehl_ps(pairs, pairs));
        assert_eq!(_mm_cvtss_f32(sum).to_bits(), 1.0f32.to_bits());
    }
}
