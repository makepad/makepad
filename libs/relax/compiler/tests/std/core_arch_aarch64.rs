#![cfg(target_arch = "aarch64")]
#![allow(non_snake_case)]
include!("arch/common.rs");
use core::arch::aarch64 as real;

const NEON_CASES: usize = RANDOM_CASES + 64 + 24 * 24 * 24;
const SAMPLE_CASES: usize = RANDOM_CASES + 17;
// Each row supplies the original test name, native operation and operand generators.
macro_rules! arch_test {
    ($test:ident, $op:ident, $feature:tt, $cases:expr, $sample:ident; $($p:ident: $ty:ty => ($($arg:literal),+)),+) => {
        #[test]
        fn $test() {
            let mut d = Digest::new();
            let mut rng = Rng(0x9e3779b97f4a7c15);
            unsafe {
                assert!(std::arch::is_aarch64_feature_detected!($feature),
                    concat!("required native ", $feature, " coverage unavailable"));
                for case in 0..$cases {
                    $(let $p: $ty = $sample(&mut rng, case, $($arg),+);)+
                    let expected = real::$op($($p),+);
                    d.add(bytes(&expected));
                }
            }
            d.line(stringify!($op), "none");
        }
    };
}

macro_rules! lane_test {
    ($test:ident, $op:ident, $cases:expr, $a:ty, $b:ty, $width:literal; $($lane:tt),+) => {
        #[test]
        fn $test() {
            unsafe fn compare<const N: i32>(a: $a, b: $b, d: &mut Digest) {
                d.add(bytes(&N));
                let expected = real::$op::<N>(a, b);
                d.add(bytes(&expected));
            }
            let mut d = Digest::new();
            let mut rng = Rng(0x9e3779b97f4a7c15);
            unsafe {
                assert!(std::arch::is_aarch64_feature_detected!("neon"), "required native neon coverage unavailable");
                for case in 0..$cases {
                    let a: $a = neon_sample(&mut rng, case, 0, $width);
                    let b: $b = neon_sample(&mut rng, case, 1, $width);
                    $(compare::<$lane>(a, b, &mut d);)+
                }
            }
            d.line(stringify!($op), &[$(stringify!($lane)),+].join(","));
        }
    };
}

macro_rules! layout_test {
    ($test:ident, $ty:ident, $width:literal) => {
        #[test]
        fn $test() {
            let mut d = Digest::new();
            d.add(bytes(&size_of::<real::$ty>()));
            d.add(bytes(&std::mem::align_of::<real::$ty>()));
            let mut rng = Rng(0x9e3779b97f4a7c15);
            unsafe {
                for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
                    let got: real::$ty = neon_sample(&mut rng, case, 0, $width);
                    let expected: real::$ty = got;
                    d.add(bytes(&expected));
                }
            }
            d.line(stringify!($ty), "none");
        }
    };
}

arch_test!(a001___crc32b, __crc32b, "crc", SAMPLE_CASES, sample; p0: u32 => (0), p1: u8 => (1));
arch_test!(a002___crc32d, __crc32d, "crc", SAMPLE_CASES, sample; p0: u32 => (0), p1: u64 => (1));
arch_test!(a003_vaddq_s16, vaddq_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a004_vaddq_s32, vaddq_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a005_vaddq_u32, vaddq_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint32x4_t => (1));
arch_test!(a006_vaddvq_u32, vaddvq_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0));
arch_test!(a007_vaddw_u8, vaddw_u8, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0), p1: real::uint8x8_t => (1));
arch_test!(a008_vcombine_s16, vcombine_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x4_t => (0), p1: real::int16x4_t => (1));
arch_test!(a009_vcombine_u16, vcombine_u16, "neon", SAMPLE_CASES, sample; p0: real::uint16x4_t => (0), p1: real::uint16x4_t => (1));
arch_test!(a010_vcombine_u8, vcombine_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x8_t => (0), p1: real::uint8x8_t => (1));
arch_test!(a011_vcreate_s16, vcreate_s16, "neon", SAMPLE_CASES, sample; p0: u64 => (0));
arch_test!(a012_vdupq_n_s16, vdupq_n_s16, "neon", SAMPLE_CASES, sample; p0: i16 => (0));
arch_test!(a013_vdupq_n_s32, vdupq_n_s32, "neon", SAMPLE_CASES, sample; p0: i32 => (0));
arch_test!(a014_vdupq_n_u16, vdupq_n_u16, "neon", SAMPLE_CASES, sample; p0: u16 => (0));
arch_test!(a015_vdupq_n_u32, vdupq_n_u32, "neon", SAMPLE_CASES, sample; p0: u32 => (0));
arch_test!(a016_vdupq_n_u8, vdupq_n_u8, "neon", SAMPLE_CASES, sample; p0: u8 => (0));
arch_test!(a017_vget_high_u16, vget_high_u16, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0));
arch_test!(a018_vget_high_u32, vget_high_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0));
arch_test!(a019_vget_high_u8, vget_high_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0));

#[test]
fn a020_vget_lane_u32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::uint32x2_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vget_lane_u32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::uint32x2_t = sample(&mut rng, case, 0);
            immediate_cases!(compare, (p0, case, &mut d), [0, 1]);
        }
    }
    d.line("vget_lane_u32", "0,1");
}

arch_test!(a021_vget_low_s16, vget_low_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0));
arch_test!(a022_vget_low_u16, vget_low_u16, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0));
arch_test!(a023_vget_low_u32, vget_low_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0));
arch_test!(a024_vget_low_u8, vget_low_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0));

#[test]
fn a025_vgetq_lane_u32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::uint32x4_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vgetq_lane_u32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::uint32x4_t = sample(&mut rng, case, 0);
            immediate_cases!(compare, (p0, case, &mut d), [0, 1, 2, 3]);
        }
    }
    d.line("vgetq_lane_u32", "0,1,2,3");
}

#[test]
fn a026_vld1_u16() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1_u16(p0.0.as_ptr().add((case % 4) * 2).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1_u16", "none");
}

#[test]
fn a027_vld1q_s16() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1q_s16(p0.0.as_ptr().add((case % 4) * 2).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_s16", "none");
}

#[test]
fn a028_vld1q_s16_x2() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1q_s16_x2(p0.0.as_ptr().add((case % 4) * 2).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_s16_x2", "none");
}

#[test]
fn a029_vld1q_s32_x2() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1q_s32_x2(p0.0.as_ptr().add((case % 4) * 4).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_s32_x2", "none");
}

#[test]
fn a030_vld1q_u16() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1q_u16(p0.0.as_ptr().add((case % 4) * 2).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_u16", "none");
}

#[test]
fn a031_vld1q_u32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1q_u32(p0.0.as_ptr().add((case % 4) * 4).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_u32", "none");
}

#[test]
fn a032_vld1q_u8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1q_u8(p0.0.as_ptr().add((case % 4) * 1).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_u8", "none");
}

arch_test!(a033_vmaxq_s16, vmaxq_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a034_vmaxvq_u32, vmaxvq_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0));
arch_test!(a035_vminq_s16, vminq_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));

#[test]
fn a036_vmlal_high_laneq_s16() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, p1, p2, _case, d): (real::int32x4_t, real::int16x8_t, real::int16x8_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vmlal_high_laneq_s16::<N>(p0, p1, p2);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::int32x4_t = sample(&mut rng, case, 0);
            let p1: real::int16x8_t = sample(&mut rng, case, 1);
            let p2: real::int16x8_t = sample(&mut rng, case, 2);
            immediate_cases!(compare, (p0, p1, p2, case, &mut d), [0, 1, 2, 3, 4, 5, 6, 7]);
        }
    }
    d.line("vmlal_high_laneq_s16", "0,1,2,3,4,5,6,7");
}

arch_test!(a037_vmlal_high_u16, vmlal_high_u16, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint16x8_t => (1), p2: real::uint16x8_t => (2));

#[test]
fn a038_vmlal_laneq_s16() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, p1, p2, _case, d): (real::int32x4_t, real::int16x4_t, real::int16x8_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vmlal_laneq_s16::<N>(p0, p1, p2);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::int32x4_t = sample(&mut rng, case, 0);
            let p1: real::int16x4_t = sample(&mut rng, case, 1);
            let p2: real::int16x8_t = sample(&mut rng, case, 2);
            immediate_cases!(compare, (p0, p1, p2, case, &mut d), [0, 1, 2, 3, 4, 5, 6, 7]);
        }
    }
    d.line("vmlal_laneq_s16", "0,1,2,3,4,5,6,7");
}

arch_test!(a039_vmlal_u16, vmlal_u16, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint16x4_t => (1), p2: real::uint16x4_t => (2));
arch_test!(a040_vmulq_s16, vmulq_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a041_vmulq_s32, vmulq_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a042_vorrq_s32, vorrq_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a043_vpadalq_u16, vpadalq_u16, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint16x8_t => (1));
arch_test!(a044_vpadalq_u8, vpadalq_u8, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0), p1: real::uint8x16_t => (1));
arch_test!(a045_vpadd_u32, vpadd_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x2_t => (0), p1: real::uint32x2_t => (1));
arch_test!(a046_vpaddlq_u8, vpaddlq_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0));
arch_test!(a047_vqmovn_s32, vqmovn_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0));
arch_test!(a048_vqmovn_u16, vqmovn_u16, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0));

#[test]
fn a049_vqshlq_n_u32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::uint32x4_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vqshlq_n_u32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::uint32x4_t = sample(&mut rng, case, 0);
            immediate_cases!(
                compare,
                (p0, case, &mut d),
                [
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
                    22, 23, 24, 25, 26, 27, 28, 29, 30, 31
                ]
            );
        }
    }
    d.line("vqshlq_n_u32", "0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31");
}

#[test]
fn a050_vqshrun_n_s32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::int32x4_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vqshrun_n_s32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::int32x4_t = sample(&mut rng, case, 0);
            immediate_cases!(
                compare,
                (p0, case, &mut d),
                [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
            );
        }
    }
    d.line("vqshrun_n_s32", "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16");
}

arch_test!(a051_vreinterpretq_s32_s64, vreinterpretq_s32_s64, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0));
arch_test!(a052_vreinterpretq_s32_u32, vreinterpretq_s32_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0));
arch_test!(a053_vreinterpretq_s64_s32, vreinterpretq_s64_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0));
arch_test!(a054_vreinterpretq_u32_s32, vreinterpretq_u32_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0));
arch_test!(a055_vreinterpretq_u32_u8, vreinterpretq_u32_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0));
arch_test!(a056_vrev32q_u8, vrev32q_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0));

#[test]
fn a057_vsetq_lane_u32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, p1, _case, d): (u32, real::uint32x4_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vsetq_lane_u32::<N>(p0, p1);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: u32 = sample(&mut rng, case, 0);
            let p1: real::uint32x4_t = sample(&mut rng, case, 1);
            immediate_cases!(compare, (p0, p1, case, &mut d), [0, 1, 2, 3]);
        }
    }
    d.line("vsetq_lane_u32", "0,1,2,3");
}

arch_test!(a058_vsha1cq_u32, vsha1cq_u32, "sha2", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: u32 => (1), p2: real::uint32x4_t => (2));
arch_test!(a059_vsha1h_u32, vsha1h_u32, "sha2", SAMPLE_CASES, sample; p0: u32 => (0));
arch_test!(a060_vsha1mq_u32, vsha1mq_u32, "sha2", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: u32 => (1), p2: real::uint32x4_t => (2));
arch_test!(a061_vsha1pq_u32, vsha1pq_u32, "sha2", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: u32 => (1), p2: real::uint32x4_t => (2));
arch_test!(a062_vsha1su0q_u32, vsha1su0q_u32, "sha2", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint32x4_t => (1), p2: real::uint32x4_t => (2));
arch_test!(a063_vsha1su1q_u32, vsha1su1q_u32, "sha2", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint32x4_t => (1));

#[test]
fn a064_vshlq_n_u32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::uint32x4_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vshlq_n_u32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::uint32x4_t = sample(&mut rng, case, 0);
            immediate_cases!(
                compare,
                (p0, case, &mut d),
                [
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
                    22, 23, 24, 25, 26, 27, 28, 29, 30, 31
                ]
            );
        }
    }
    d.line("vshlq_n_u32", "0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31");
}

#[test]
fn a065_vshrq_n_s16() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::int16x8_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vshrq_n_s16::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::int16x8_t = sample(&mut rng, case, 0);
            immediate_cases!(
                compare,
                (p0, case, &mut d),
                [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
            );
        }
    }
    d.line("vshrq_n_s16", "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16");
}

#[test]
fn a066_vshrq_n_s32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::int32x4_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vshrq_n_s32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::int32x4_t = sample(&mut rng, case, 0);
            immediate_cases!(
                compare,
                (p0, case, &mut d),
                [
                    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
                    23, 24, 25, 26, 27, 28, 29, 30, 31, 32
                ]
            );
        }
    }
    d.line("vshrq_n_s32", "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32");
}

#[test]
fn a067_vst1q_s16() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let mut p0: Buffer = sample(&mut rng, case, 0);
            let p1: real::int16x8_t = sample(&mut rng, case, 1);
            real::vst1q_s16(p0.0.as_mut_ptr().add((case % 4) * 2).cast(), p1);
            d.add(&p0.0);
        }
    }
    d.line("vst1q_s16", "none");
}

#[test]
fn a068_vst1q_s16_x2() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let mut p0: Buffer = sample(&mut rng, case, 0);
            let p1: real::int16x8x2_t = sample(&mut rng, case, 1);
            real::vst1q_s16_x2(p0.0.as_mut_ptr().add((case % 4) * 2).cast(), p1);
            d.add(&p0.0);
        }
    }
    d.line("vst1q_s16_x2", "none");
}

#[test]
fn a069_vst1q_u32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let mut p0: Buffer = sample(&mut rng, case, 0);
            let p1: real::uint32x4_t = sample(&mut rng, case, 1);
            real::vst1q_u32(p0.0.as_mut_ptr().add((case % 4) * 4).cast(), p1);
            d.add(&p0.0);
        }
    }
    d.line("vst1q_u32", "none");
}

#[test]
fn a070_vst3q_u8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let mut p0: Buffer = sample(&mut rng, case, 0);
            let p1: real::uint8x16x3_t = sample(&mut rng, case, 1);
            real::vst3q_u8(p0.0.as_mut_ptr().add((case % 4) * 1).cast(), p1);
            d.add(&p0.0);
        }
    }
    d.line("vst3q_u8", "none");
}

#[test]
fn a071_vst4q_u8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let mut p0: Buffer = sample(&mut rng, case, 0);
            let p1: real::uint8x16x4_t = sample(&mut rng, case, 1);
            real::vst4q_u8(p0.0.as_mut_ptr().add((case % 4) * 1).cast(), p1);
            d.add(&p0.0);
        }
    }
    d.line("vst4q_u8", "none");
}

arch_test!(a072_vsubq_s16, vsubq_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a073_vsubq_s32, vsubq_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a074_vtrn1q_s64, vtrn1q_s64, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0), p1: real::int64x2_t => (1));
arch_test!(a075_vtrn2q_s64, vtrn2q_s64, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0), p1: real::int64x2_t => (1));
arch_test!(a076_vtrnq_s32, vtrnq_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a077_vzip1q_s16, vzip1q_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a078_vzip2q_s16, vzip2q_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a083_vceq_u8, vceq_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x8_t => (0), p1: real::uint8x8_t => (1));
arch_test!(a084_vdup_n_u8, vdup_n_u8, "neon", SAMPLE_CASES, sample; p0: u8 => (0));

#[test]
fn a085_vget_lane_u64() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>((p0, _case, d): (real::uint64x1_t, usize, &mut Digest)) {
        d.add(bytes(&N));
        let expected = real::vget_lane_u64::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: real::uint64x1_t = sample(&mut rng, case, 0);
            immediate_cases!(compare, (p0, case, &mut d), [0]);
        }
    }
    d.line("vget_lane_u64", "0");
}

#[test]
fn a086_vld1_u8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let p0: Buffer = sample(&mut rng, case, 0);
            let expected = real::vld1_u8(p0.0.as_ptr().add(case % 8).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1_u8", "none");
}

arch_test!(a087_vorr_u8, vorr_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x8_t => (0), p1: real::uint8x8_t => (1));
arch_test!(a088_vreinterpret_s8_u8, vreinterpret_s8_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x8_t => (0));
arch_test!(a089_vreinterpret_u64_u8, vreinterpret_u64_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x8_t => (0));

#[test]
fn a090_vst1_u8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 17 {
            let mut p0: Buffer = sample(&mut rng, case, 0);
            let p1: real::uint8x8_t = sample(&mut rng, case, 1);
            real::vst1_u8(p0.0.as_mut_ptr().add(case % 8).cast(), p1);
            d.add(&p0.0);
        }
    }
    d.line("vst1_u8", "none");
}

arch_test!(a091_vcgez_s8, vcgez_s8, "neon", SAMPLE_CASES, sample; p0: real::int8x8_t => (0));
arch_test!(a092_vcltz_s8, vcltz_s8, "neon", SAMPLE_CASES, sample; p0: real::int8x8_t => (0));

// Lane and duplicate pointer intrinsics use scalar-aligned addresses, as required
// by stdarch. Full-vector loads/stores also exercise byte-unaligned addresses.
// Raw float bits include quiet/signaling NaNs, infinities, signed zeros,
// subnormals, rounding ties and cancellation. The edge cases include the Cartesian
// product of all 24 patterns for up to three operands. Random cases retain all bits.
unsafe fn neon_sample<T: Copy>(rng: &mut Rng, case: usize, arg: usize, width: usize) -> T {
    if width == 0 || case >= 64 + 24 * 24 * 24 {
        return sample(rng, case, arg);
    }
    let mut value = MaybeUninit::<T>::uninit();
    let ptr = value.as_mut_ptr().cast::<u8>();
    for lane in 0..size_of::<T>() / width {
        let index = if case >= 64 {
            ((case - 64) / 24usize.pow(arg as u32)) % 24
        } else if case < 24 {
            case
        } else {
            (case + lane + arg * 7) % 24
        };
        if width == 4 {
            let bits: [u32; 24] = [
                0, 0x80000000, 0x7f800000, 0xff800000, 0x7fc00001, 0xffc12345, 0x7f800001,
                0xff812345, 1, 0x80000001, 0x007fffff, 0x00800000, 0x7f7fffff, 0xff7fffff,
                0x3f800000, 0xbf800000, 0x3f800001, 0x3f7fffff, 0x3f000000, 0xbf000000, 0x3fc00000,
                0xbfc00000, 0x4b800000, 0xcb800000,
            ];
            std::ptr::write_unaligned(ptr.add(lane * width).cast::<u32>(), bits[index]);
        } else {
            let bits: [u64; 24] = [
                0,
                0x8000000000000000,
                0x7ff0000000000000,
                0xfff0000000000000,
                0x7ff8000000000001,
                0xfff8123456789abc,
                0x7ff0000000000001,
                0xfff0123456789abc,
                1,
                0x8000000000000001,
                0x000fffffffffffff,
                0x0010000000000000,
                0x7fefffffffffffff,
                0xffefffffffffffff,
                0x3ff0000000000000,
                0xbff0000000000000,
                0x3ff0000000000001,
                0x3fefffffffffffff,
                0x3fe0000000000000,
                0xbfe0000000000000,
                0x3ff8000000000000,
                0xbff8000000000000,
                0x4340000000000000,
                0xc340000000000000,
            ];
            std::ptr::write_unaligned(ptr.add(lane * width).cast::<u64>(), bits[index]);
        }
    }
    value.assume_init()
}

layout_test!(a093_float32x2_t, float32x2_t, 4);
layout_test!(a094_float32x2x2_t, float32x2x2_t, 4);
layout_test!(a095_float32x2x3_t, float32x2x3_t, 4);
layout_test!(a096_float32x2x4_t, float32x2x4_t, 4);
layout_test!(a097_float32x4_t, float32x4_t, 4);
layout_test!(a098_float32x4x2_t, float32x4x2_t, 4);
layout_test!(a099_float32x4x3_t, float32x4x3_t, 4);
layout_test!(a100_float32x4x4_t, float32x4x4_t, 4);
layout_test!(a101_float64x1_t, float64x1_t, 8);
layout_test!(a102_float64x1x2_t, float64x1x2_t, 8);
layout_test!(a103_float64x1x3_t, float64x1x3_t, 8);
layout_test!(a104_float64x1x4_t, float64x1x4_t, 8);
layout_test!(a105_float64x2_t, float64x2_t, 8);
layout_test!(a106_float64x2x2_t, float64x2x2_t, 8);
layout_test!(a107_float64x2x3_t, float64x2x3_t, 8);
layout_test!(a108_float64x2x4_t, float64x2x4_t, 8);
layout_test!(a109_int16x4x2_t, int16x4x2_t, 0);
layout_test!(a110_int16x4x3_t, int16x4x3_t, 0);
layout_test!(a111_int16x4x4_t, int16x4x4_t, 0);
layout_test!(a112_int16x8x3_t, int16x8x3_t, 0);
layout_test!(a113_int16x8x4_t, int16x8x4_t, 0);
layout_test!(a114_int32x2x2_t, int32x2x2_t, 0);
layout_test!(a115_int32x2x3_t, int32x2x3_t, 0);
layout_test!(a116_int32x2x4_t, int32x2x4_t, 0);
layout_test!(a117_int32x4x3_t, int32x4x3_t, 0);
layout_test!(a118_int32x4x4_t, int32x4x4_t, 0);
layout_test!(a119_int64x1_t, int64x1_t, 0);
layout_test!(a120_int64x1x2_t, int64x1x2_t, 0);
layout_test!(a121_int64x1x3_t, int64x1x3_t, 0);
layout_test!(a122_int64x1x4_t, int64x1x4_t, 0);
layout_test!(a123_int64x2x2_t, int64x2x2_t, 0);
layout_test!(a124_int64x2x3_t, int64x2x3_t, 0);
layout_test!(a125_int64x2x4_t, int64x2x4_t, 0);
layout_test!(a126_int8x16_t, int8x16_t, 0);
layout_test!(a127_int8x16x2_t, int8x16x2_t, 0);
layout_test!(a128_int8x16x3_t, int8x16x3_t, 0);
layout_test!(a129_int8x16x4_t, int8x16x4_t, 0);
layout_test!(a130_int8x8x2_t, int8x8x2_t, 0);
layout_test!(a131_int8x8x3_t, int8x8x3_t, 0);
layout_test!(a132_int8x8x4_t, int8x8x4_t, 0);
layout_test!(a133_poly16x4_t, poly16x4_t, 0);
layout_test!(a134_poly16x4x2_t, poly16x4x2_t, 0);
layout_test!(a135_poly16x4x3_t, poly16x4x3_t, 0);
layout_test!(a136_poly16x4x4_t, poly16x4x4_t, 0);
layout_test!(a137_poly16x8_t, poly16x8_t, 0);
layout_test!(a138_poly16x8x2_t, poly16x8x2_t, 0);
layout_test!(a139_poly16x8x3_t, poly16x8x3_t, 0);
layout_test!(a140_poly16x8x4_t, poly16x8x4_t, 0);
layout_test!(a141_poly64x1_t, poly64x1_t, 0);
layout_test!(a142_poly64x1x2_t, poly64x1x2_t, 0);
layout_test!(a143_poly64x1x3_t, poly64x1x3_t, 0);
layout_test!(a144_poly64x1x4_t, poly64x1x4_t, 0);
layout_test!(a145_poly64x2_t, poly64x2_t, 0);
layout_test!(a146_poly64x2x2_t, poly64x2x2_t, 0);
layout_test!(a147_poly64x2x3_t, poly64x2x3_t, 0);
layout_test!(a148_poly64x2x4_t, poly64x2x4_t, 0);
layout_test!(a149_poly8x16_t, poly8x16_t, 0);
layout_test!(a150_poly8x16x2_t, poly8x16x2_t, 0);
layout_test!(a151_poly8x16x3_t, poly8x16x3_t, 0);
layout_test!(a152_poly8x16x4_t, poly8x16x4_t, 0);
layout_test!(a153_poly8x8_t, poly8x8_t, 0);
layout_test!(a154_poly8x8x2_t, poly8x8x2_t, 0);
layout_test!(a155_poly8x8x3_t, poly8x8x3_t, 0);
layout_test!(a156_poly8x8x4_t, poly8x8x4_t, 0);
layout_test!(a157_uint16x4x2_t, uint16x4x2_t, 0);
layout_test!(a158_uint16x4x3_t, uint16x4x3_t, 0);
layout_test!(a159_uint16x4x4_t, uint16x4x4_t, 0);
layout_test!(a160_uint16x8x2_t, uint16x8x2_t, 0);
layout_test!(a161_uint16x8x3_t, uint16x8x3_t, 0);
layout_test!(a162_uint16x8x4_t, uint16x8x4_t, 0);
layout_test!(a163_uint32x2x2_t, uint32x2x2_t, 0);
layout_test!(a164_uint32x2x3_t, uint32x2x3_t, 0);
layout_test!(a165_uint32x2x4_t, uint32x2x4_t, 0);
layout_test!(a166_uint32x4x2_t, uint32x4x2_t, 0);
layout_test!(a167_uint32x4x3_t, uint32x4x3_t, 0);
layout_test!(a168_uint32x4x4_t, uint32x4x4_t, 0);
layout_test!(a169_uint64x1x2_t, uint64x1x2_t, 0);
layout_test!(a170_uint64x1x3_t, uint64x1x3_t, 0);
layout_test!(a171_uint64x1x4_t, uint64x1x4_t, 0);
layout_test!(a172_uint64x2x2_t, uint64x2x2_t, 0);
layout_test!(a173_uint64x2x3_t, uint64x2x3_t, 0);
layout_test!(a174_uint64x2x4_t, uint64x2x4_t, 0);
layout_test!(a175_uint8x16x2_t, uint8x16x2_t, 0);
layout_test!(a176_uint8x8x2_t, uint8x8x2_t, 0);
layout_test!(a177_uint8x8x3_t, uint8x8x3_t, 0);
layout_test!(a178_uint8x8x4_t, uint8x8x4_t, 0);
arch_test!(a179_vabsq_f32, vabsq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a180_vabsq_f64, vabsq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a181_vabsq_s16, vabsq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a182_vabsq_s32, vabsq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a183_vabsq_s64, vabsq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0));
arch_test!(a184_vabsq_s8, vabsq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0));
arch_test!(a185_vaddq_f32, vaddq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a186_vaddq_f64, vaddq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a187_vaddq_s64, vaddq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a188_vaddq_s8, vaddq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a189_vaddq_u16, vaddq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a190_vaddq_u64, vaddq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a191_vaddq_u8, vaddq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));

#[test]
fn a192_vaddvq_f32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float32x4_t = neon_sample(&mut rng, case, 0, 4);
            let expected = real::vaddvq_f32(p0);
            d.add(bytes(&expected));
        }
    }
    unsafe {
        for a in [
            [16777216.0, 1.0, -16777216.0, 1.0],
            [1.0e30, -1.0e30, 1.0, 1.0],
            [-0.0, -0.0, -0.0, -0.0],
        ] {
            let a: [f32; 4] = std::hint::black_box(a);
            let expected = real::vaddvq_f32(cast(a));
            d.add(bytes(&expected));
        }
    }
    d.line("vaddvq_f32", "none");
}

arch_test!(a193_vaddvq_s16, vaddvq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a194_vaddvq_s32, vaddvq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a195_vaddvq_u16, vaddvq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0));
arch_test!(a196_vandq_s16, vandq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a197_vandq_s32, vandq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a198_vandq_s64, vandq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a199_vandq_s8, vandq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a200_vandq_u16, vandq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a201_vandq_u32, vandq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a202_vandq_u64, vandq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a203_vandq_u8, vandq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a204_vbicq_u32, vbicq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a205_vbslq_f32, vbslq_f32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::float32x4_t => (1, 4), p2: real::float32x4_t => (2, 4));
arch_test!(a206_vbslq_s16, vbslq_s16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::int16x8_t => (1, 0), p2: real::int16x8_t => (2, 0));
arch_test!(a207_vbslq_s32, vbslq_s32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::int32x4_t => (1, 0), p2: real::int32x4_t => (2, 0));
arch_test!(a208_vbslq_s64, vbslq_s64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::int64x2_t => (1, 0), p2: real::int64x2_t => (2, 0));
arch_test!(a209_vbslq_s8, vbslq_s8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::int8x16_t => (1, 0), p2: real::int8x16_t => (2, 0));
arch_test!(a210_vbslq_u16, vbslq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0), p2: real::uint16x8_t => (2, 0));
arch_test!(a211_vbslq_u32, vbslq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0), p2: real::uint32x4_t => (2, 0));
arch_test!(a212_vbslq_u64, vbslq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0), p2: real::uint64x2_t => (2, 0));
arch_test!(a213_vbslq_u8, vbslq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0), p2: real::uint8x16_t => (2, 0));
arch_test!(a214_vceqq_f32, vceqq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a215_vceqq_f64, vceqq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a216_vceqq_s16, vceqq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a217_vceqq_s32, vceqq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a218_vceqq_s64, vceqq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a219_vceqq_s8, vceqq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a220_vceqq_u16, vceqq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a221_vceqq_u32, vceqq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a222_vceqq_u64, vceqq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a223_vceqq_u8, vceqq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a224_vcgeq_f32, vcgeq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a225_vcgeq_f64, vcgeq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a226_vcgtq_f32, vcgtq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a227_vcgtq_f64, vcgtq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a228_vcgtq_s16, vcgtq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a229_vcgtq_s32, vcgtq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a230_vcgtq_s64, vcgtq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a231_vcgtq_s8, vcgtq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a232_vcgtq_u32, vcgtq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a233_vcgtq_u64, vcgtq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a234_vcleq_f32, vcleq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a235_vcleq_f64, vcleq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a236_vcltq_f32, vcltq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a237_vcltq_f64, vcltq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a238_vcltq_s16, vcltq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a239_vcltq_s32, vcltq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a240_vcltq_s64, vcltq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a241_vcltq_s8, vcltq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a242_vcombine_s8, vcombine_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x8_t => (0, 0), p1: real::int8x8_t => (1, 0));
arch_test!(a243_vcombine_u32, vcombine_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x2_t => (0, 0), p1: real::uint32x2_t => (1, 0));
arch_test!(a244_vcvtnq_s32_f32, vcvtnq_s32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a245_vcvtq_f32_s32, vcvtq_f32_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a246_vcvtq_f64_s64, vcvtq_f64_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0));
arch_test!(a247_vcvtq_s32_f32, vcvtq_s32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a248_vdivq_f32, vdivq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a249_vdivq_f64, vdivq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));

#[test]
fn a250_vdupq_laneq_f32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>(p0: real::float32x4_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&N));
        let expected = real::vdupq_laneq_f32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float32x4_t = neon_sample(&mut rng, case, 0, 4);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
        }
    }
    d.line("vdupq_laneq_f32", "0,1,2,3");
}

arch_test!(a251_vdupq_n_f32, vdupq_n_f32, "neon", NEON_CASES, neon_sample; p0: f32 => (0, 4));
arch_test!(a252_vdupq_n_f64, vdupq_n_f64, "neon", NEON_CASES, neon_sample; p0: f64 => (0, 8));
arch_test!(a253_vdupq_n_s64, vdupq_n_s64, "neon", NEON_CASES, neon_sample; p0: i64 => (0, 0));
arch_test!(a254_vdupq_n_s8, vdupq_n_s8, "neon", NEON_CASES, neon_sample; p0: i8 => (0, 0));
arch_test!(a255_vdupq_n_u64, vdupq_n_u64, "neon", NEON_CASES, neon_sample; p0: u64 => (0, 0));

#[test]
fn a256_vdups_laneq_f32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>(p0: real::float32x4_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&N));
        let expected = real::vdups_laneq_f32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float32x4_t = neon_sample(&mut rng, case, 0, 4);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
        }
    }
    d.line("vdups_laneq_f32", "0,1,2,3");
}

arch_test!(a257_veorq_s16, veorq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a258_veorq_s32, veorq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a259_veorq_s64, veorq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a260_veorq_s8, veorq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a261_veorq_u16, veorq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a262_veorq_u32, veorq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a263_veorq_u64, veorq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a264_veorq_u8, veorq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
lane_test!(a265_vextq_f32, vextq_f32, NEON_CASES, real::float32x4_t, real::float32x4_t, 4; 0, 1, 2, 3);
lane_test!(a266_vextq_u32, vextq_u32, NEON_CASES, real::uint32x4_t, real::uint32x4_t, 0; 0, 1, 2, 3);

arch_test!(a267_vfmaq_f32, vfmaq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4), p2: real::float32x4_t => (2, 4));
arch_test!(a268_vfmaq_f64, vfmaq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8), p2: real::float64x2_t => (2, 8));

#[test]
fn a269_vfmaq_laneq_f32() {
    let mut d = Digest::new();
    unsafe fn compare<const LANE: i32>(
        p0: real::float32x4_t,
        p1: real::float32x4_t,
        p2: real::float32x4_t,
        _case: usize, d: &mut Digest) {
        d.add(bytes(&LANE));
        let expected = real::vfmaq_laneq_f32::<LANE>(p0, p1, p2);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float32x4_t = neon_sample(&mut rng, case, 0, 4);
            let p1: real::float32x4_t = neon_sample(&mut rng, case, 1, 4);
            let p2: real::float32x4_t = neon_sample(&mut rng, case, 2, 4);
            compare::<0>(p0, p1, p2, case, &mut d);
            compare::<1>(p0, p1, p2, case, &mut d);
            compare::<2>(p0, p1, p2, case, &mut d);
            compare::<3>(p0, p1, p2, case, &mut d);
        }
    }
    d.line("vfmaq_laneq_f32", "0,1,2,3");
}

#[test]
fn a270_vfmaq_laneq_f64() {
    let mut d = Digest::new();
    unsafe fn compare<const LANE: i32>(
        p0: real::float64x2_t,
        p1: real::float64x2_t,
        p2: real::float64x2_t,
        _case: usize, d: &mut Digest) {
        d.add(bytes(&LANE));
        let expected = real::vfmaq_laneq_f64::<LANE>(p0, p1, p2);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float64x2_t = neon_sample(&mut rng, case, 0, 8);
            let p1: real::float64x2_t = neon_sample(&mut rng, case, 1, 8);
            let p2: real::float64x2_t = neon_sample(&mut rng, case, 2, 8);
            compare::<0>(p0, p1, p2, case, &mut d);
            compare::<1>(p0, p1, p2, case, &mut d);
        }
    }
    d.line("vfmaq_laneq_f64", "0,1");
}

arch_test!(a271_vfmsq_f32, vfmsq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4), p2: real::float32x4_t => (2, 4));
arch_test!(a272_vget_high_s16, vget_high_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a273_vget_high_s32, vget_high_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a274_vget_high_s8, vget_high_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0));
arch_test!(a275_vget_low_s32, vget_low_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a276_vget_low_s8, vget_low_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0));

#[test]
fn a277_vgetq_lane_f32() {
    let mut d = Digest::new();
    unsafe fn compare<const IMM5: i32>(p0: real::float32x4_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&IMM5));
        let expected = real::vgetq_lane_f32::<IMM5>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float32x4_t = neon_sample(&mut rng, case, 0, 4);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
        }
    }
    d.line("vgetq_lane_f32", "0,1,2,3");
}

#[test]
fn a278_vgetq_lane_f64() {
    let mut d = Digest::new();
    unsafe fn compare<const IMM5: i32>(p0: real::float64x2_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&IMM5));
        let expected = real::vgetq_lane_f64::<IMM5>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float64x2_t = neon_sample(&mut rng, case, 0, 8);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
        }
    }
    d.line("vgetq_lane_f64", "0,1");
}

#[test]
fn a279_vgetq_lane_s64() {
    let mut d = Digest::new();
    unsafe fn compare<const IMM5: i32>(p0: real::int64x2_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&IMM5));
        let expected = real::vgetq_lane_s64::<IMM5>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::int64x2_t = neon_sample(&mut rng, case, 0, 0);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
        }
    }
    d.line("vgetq_lane_s64", "0,1");
}

#[test]
fn a280_vgetq_lane_u64() {
    let mut d = Digest::new();
    unsafe fn compare<const IMM5: i32>(p0: real::uint64x2_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&IMM5));
        let expected = real::vgetq_lane_u64::<IMM5>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::uint64x2_t = neon_sample(&mut rng, case, 0, 0);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
        }
    }
    d.line("vgetq_lane_u64", "0,1");
}

#[test]
fn a281_vld1_s8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 0);
            let expected = real::vld1_s8(p0.0.as_ptr().add(case % 16).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1_s8", "none");
}

#[test]
fn a282_vld1q_dup_f32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 4);
            let expected = real::vld1q_dup_f32(p0.0.as_ptr().add((case % 4) * 4).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_dup_f32", "none");
}

#[test]
fn a283_vld1q_dup_f64() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 8);
            let expected = real::vld1q_dup_f64(p0.0.as_ptr().add((case % 4) * 8).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_dup_f64", "none");
}

#[test]
fn a284_vld1q_f32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 4);
            let expected = real::vld1q_f32(p0.0.as_ptr().add(case % 16).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_f32", "none");
}

#[test]
fn a285_vld1q_f64() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 8);
            let expected = real::vld1q_f64(p0.0.as_ptr().add(case % 16).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_f64", "none");
}

#[test]
fn a286_vld1q_lane_f32() {
    let mut d = Digest::new();
    unsafe fn compare<const LANE: i32>(p0: Buffer, p1: real::float32x4_t, case: usize, d: &mut Digest) {
        d.add(bytes(&LANE));
        let expected =
            real::vld1q_lane_f32::<LANE>(p0.0.as_ptr().add((case % 4) * 4).cast(), p1);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 4);
            let p1: real::float32x4_t = neon_sample(&mut rng, case, 1, 4);
            compare::<0>(p0, p1, case, &mut d);
            compare::<1>(p0, p1, case, &mut d);
            compare::<2>(p0, p1, case, &mut d);
            compare::<3>(p0, p1, case, &mut d);
        }
    }
    d.line("vld1q_lane_f32", "0,1,2,3");
}

#[test]
fn a287_vld1q_lane_f64() {
    let mut d = Digest::new();
    unsafe fn compare<const LANE: i32>(p0: Buffer, p1: real::float64x2_t, case: usize, d: &mut Digest) {
        d.add(bytes(&LANE));
        let expected =
            real::vld1q_lane_f64::<LANE>(p0.0.as_ptr().add((case % 4) * 8).cast(), p1);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 8);
            let p1: real::float64x2_t = neon_sample(&mut rng, case, 1, 8);
            compare::<0>(p0, p1, case, &mut d);
            compare::<1>(p0, p1, case, &mut d);
        }
    }
    d.line("vld1q_lane_f64", "0,1");
}

#[test]
fn a288_vld1q_s32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 0);
            let expected = real::vld1q_s32(p0.0.as_ptr().add(case % 16).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_s32", "none");
}

#[test]
fn a289_vld1q_s8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 0);
            let expected = real::vld1q_s8(p0.0.as_ptr().add(case % 16).cast());
            d.add(bytes(&expected));
        }
    }
    d.line("vld1q_s8", "none");
}

arch_test!(a290_vmaxnmq_f32, vmaxnmq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a291_vmaxnmq_f64, vmaxnmq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a292_vmaxnmvq_f32, vmaxnmvq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a293_vmaxq_f32, vmaxq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a294_vmaxq_f64, vmaxq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a295_vmaxq_s8, vmaxq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a296_vmaxq_u16, vmaxq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a297_vmaxq_u32, vmaxq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a298_vmaxq_u8, vmaxq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a299_vmaxvq_s16, vmaxvq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a300_vmaxvq_s32, vmaxvq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a301_vmaxvq_s8, vmaxvq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0));
arch_test!(a302_vminnmq_f32, vminnmq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a303_vminnmq_f64, vminnmq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a304_vminnmvq_f32, vminnmvq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a305_vminq_f32, vminq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a306_vminq_f64, vminq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a307_vminq_s32, vminq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a308_vminq_s8, vminq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a309_vminq_u16, vminq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a310_vminq_u32, vminq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a311_vminq_u8, vminq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a312_vminvq_s16, vminvq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a313_vminvq_s32, vminvq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a314_vminvq_s8, vminvq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0));
arch_test!(a315_vminvq_u16, vminvq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0));
arch_test!(a316_vminvq_u32, vminvq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0));
arch_test!(a317_vminvq_u8, vminvq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0));
arch_test!(a318_vmlaq_s32, vmlaq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0), p2: real::int32x4_t => (2, 0));
arch_test!(a319_vmlsq_f32, vmlsq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4), p2: real::float32x4_t => (2, 4));
arch_test!(a320_vmovl_s16, vmovl_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x4_t => (0, 0));
arch_test!(a321_vmovl_s32, vmovl_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x2_t => (0, 0));
arch_test!(a322_vmovl_s8, vmovl_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x8_t => (0, 0));
arch_test!(a323_vmovq_n_f32, vmovq_n_f32, "neon", NEON_CASES, neon_sample; p0: f32 => (0, 4));
arch_test!(a324_vmovq_n_f64, vmovq_n_f64, "neon", NEON_CASES, neon_sample; p0: f64 => (0, 8));
arch_test!(a325_vmovq_n_s16, vmovq_n_s16, "neon", NEON_CASES, neon_sample; p0: i16 => (0, 0));
arch_test!(a326_vmovq_n_s32, vmovq_n_s32, "neon", NEON_CASES, neon_sample; p0: i32 => (0, 0));
arch_test!(a327_vmovq_n_s64, vmovq_n_s64, "neon", NEON_CASES, neon_sample; p0: i64 => (0, 0));
arch_test!(a328_vmovq_n_u32, vmovq_n_u32, "neon", NEON_CASES, neon_sample; p0: u32 => (0, 0));
arch_test!(a329_vmull_high_s16, vmull_high_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a330_vmull_s16, vmull_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x4_t => (0, 0), p1: real::int16x4_t => (1, 0));
arch_test!(a331_vmull_s32, vmull_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x2_t => (0, 0), p1: real::int32x2_t => (1, 0));
arch_test!(a332_vmull_u16, vmull_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x4_t => (0, 0), p1: real::uint16x4_t => (1, 0));
arch_test!(a333_vmull_u32, vmull_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x2_t => (0, 0), p1: real::uint32x2_t => (1, 0));
arch_test!(a334_vmulq_f32, vmulq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a335_vmulq_f64, vmulq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
lane_test!(a336_vmulq_laneq_f32, vmulq_laneq_f32, NEON_CASES, real::float32x4_t, real::float32x4_t, 4; 0, 1, 2, 3);

arch_test!(a337_vmulq_n_f32, vmulq_n_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: f32 => (1, 4));
arch_test!(a338_vmulq_n_f64, vmulq_n_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: f64 => (1, 8));
arch_test!(a339_vmulq_u16, vmulq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a340_vmulq_u32, vmulq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
lane_test!(a341_vmuls_laneq_f32, vmuls_laneq_f32, NEON_CASES, f32, real::float32x4_t, 4; 0, 1, 2, 3);

arch_test!(a342_vmvnq_u32, vmvnq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0));
arch_test!(a343_vnegq_f32, vnegq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a344_vnegq_s32, vnegq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a345_vorrq_s16, vorrq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a346_vorrq_s64, vorrq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a347_vorrq_s8, vorrq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a348_vorrq_u16, vorrq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a349_vorrq_u32, vorrq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a350_vorrq_u64, vorrq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a351_vorrq_u8, vorrq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a352_vpaddlq_s16, vpaddlq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));

#[test]
fn a353_vpaddq_f32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::float32x4_t = neon_sample(&mut rng, case, 0, 4);
            let p1: real::float32x4_t = neon_sample(&mut rng, case, 1, 4);
            let expected = real::vpaddq_f32(p0, p1);
            d.add(bytes(&expected));
        }
    }
    unsafe {
        let a: [f32; 4] = std::hint::black_box([16777216.0, 1.0, -16777216.0, 1.0]);
        let b: [f32; 4] = std::hint::black_box([1.0e30, -1.0e30, -0.0, -0.0]);
        let expected = real::vpaddq_f32(cast(a), cast(b));
        d.add(bytes(&expected));
    }
    d.line("vpaddq_f32", "none");
}

arch_test!(a354_vpaddq_s32, vpaddq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a355_vpmaxq_u8, vpmaxq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a356_vqaddq_s16, vqaddq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a357_vqaddq_s8, vqaddq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a358_vqaddq_u16, vqaddq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a359_vqaddq_u8, vqaddq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a360_vqmovn_s16, vqmovn_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a361_vqmovun_s16, vqmovun_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a362_vqrdmulhq_n_s16, vqrdmulhq_n_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: i16 => (1, 0));
arch_test!(a363_vqrdmulhq_s16, vqrdmulhq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a364_vqsubq_s16, vqsubq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a365_vqsubq_s8, vqsubq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a366_vqsubq_u16, vqsubq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a367_vqsubq_u8, vqsubq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a368_vqtbl1q_s8, vqtbl1q_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a369_vqtbl1q_u8, vqtbl1q_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a370_vqtbl4q_u8, vqtbl4q_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16x4_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a371_vreinterpretq_f32_s32, vreinterpretq_f32_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a372_vreinterpretq_f32_u32, vreinterpretq_f32_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0));
arch_test!(a373_vreinterpretq_f32_u64, vreinterpretq_f32_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0));
arch_test!(a374_vreinterpretq_f32_u8, vreinterpretq_f32_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0));
arch_test!(a375_vreinterpretq_f64_u32, vreinterpretq_f64_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0));
arch_test!(a376_vreinterpretq_f64_u64, vreinterpretq_f64_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0));
arch_test!(a377_vreinterpretq_s16_s32, vreinterpretq_s16_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a378_vreinterpretq_s16_u16, vreinterpretq_s16_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0));
arch_test!(a379_vreinterpretq_s32_f32, vreinterpretq_s32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a380_vreinterpretq_s32_s16, vreinterpretq_s32_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a381_vreinterpretq_s64_u64, vreinterpretq_s64_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0));
arch_test!(a382_vreinterpretq_s8_u8, vreinterpretq_s8_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0));
arch_test!(a383_vreinterpretq_u16_s16, vreinterpretq_u16_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0));
arch_test!(a384_vreinterpretq_u16_s32, vreinterpretq_u16_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a385_vreinterpretq_u16_u32, vreinterpretq_u16_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0));
arch_test!(a386_vreinterpretq_u16_u8, vreinterpretq_u16_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0));
arch_test!(a387_vreinterpretq_u32_f32, vreinterpretq_u32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a388_vreinterpretq_u32_f64, vreinterpretq_u32_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a389_vreinterpretq_u64_f32, vreinterpretq_u64_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a390_vreinterpretq_u64_f64, vreinterpretq_u64_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a391_vreinterpretq_u64_s64, vreinterpretq_u64_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0));
arch_test!(a392_vreinterpretq_u64_u8, vreinterpretq_u64_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0));
arch_test!(a393_vreinterpretq_u8_s32, vreinterpretq_u8_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0));
arch_test!(a394_vreinterpretq_u8_s8, vreinterpretq_u8_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0));
arch_test!(a395_vrev64q_f32, vrev64q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a396_vrndmq_f32, vrndmq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a397_vrndmq_f64, vrndmq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a398_vrndnq_f32, vrndnq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a399_vrndpq_f32, vrndpq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a400_vrndpq_f64, vrndpq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a401_vrndq_f32, vrndq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
lane_test!(a402_vsetq_lane_f32, vsetq_lane_f32, NEON_CASES, f32, real::float32x4_t, 4; 0, 1, 2, 3);
lane_test!(a403_vsetq_lane_u64, vsetq_lane_u64, NEON_CASES, u64, real::uint64x2_t, 0; 0, 1);

#[test]
fn a404_vshlq_n_s32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>(p0: real::int32x4_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&N));
        let expected = real::vshlq_n_s32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::int32x4_t = neon_sample(&mut rng, case, 0, 0);
            compare::<0>(p0, case, &mut d);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
            compare::<4>(p0, case, &mut d);
            compare::<5>(p0, case, &mut d);
            compare::<6>(p0, case, &mut d);
            compare::<7>(p0, case, &mut d);
            compare::<8>(p0, case, &mut d);
            compare::<9>(p0, case, &mut d);
            compare::<10>(p0, case, &mut d);
            compare::<11>(p0, case, &mut d);
            compare::<12>(p0, case, &mut d);
            compare::<13>(p0, case, &mut d);
            compare::<14>(p0, case, &mut d);
            compare::<15>(p0, case, &mut d);
            compare::<16>(p0, case, &mut d);
            compare::<17>(p0, case, &mut d);
            compare::<18>(p0, case, &mut d);
            compare::<19>(p0, case, &mut d);
            compare::<20>(p0, case, &mut d);
            compare::<21>(p0, case, &mut d);
            compare::<22>(p0, case, &mut d);
            compare::<23>(p0, case, &mut d);
            compare::<24>(p0, case, &mut d);
            compare::<25>(p0, case, &mut d);
            compare::<26>(p0, case, &mut d);
            compare::<27>(p0, case, &mut d);
            compare::<28>(p0, case, &mut d);
            compare::<29>(p0, case, &mut d);
            compare::<30>(p0, case, &mut d);
            compare::<31>(p0, case, &mut d);
        }
    }
    d.line("vshlq_n_s32", "0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31");
}

arch_test!(a405_vshlq_s16, vshlq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a406_vshlq_s32, vshlq_s32, "neon", NEON_CASES, neon_sample; p0: real::int32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a407_vshlq_s64, vshlq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a408_vshlq_u16, vshlq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a409_vshlq_u32, vshlq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::int32x4_t => (1, 0));
arch_test!(a410_vshlq_u64, vshlq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));

#[test]
fn a411_vshrn_n_u16() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>(p0: real::uint16x8_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&N));
        let expected = real::vshrn_n_u16::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::uint16x8_t = neon_sample(&mut rng, case, 0, 0);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
            compare::<4>(p0, case, &mut d);
            compare::<5>(p0, case, &mut d);
            compare::<6>(p0, case, &mut d);
            compare::<7>(p0, case, &mut d);
            compare::<8>(p0, case, &mut d);
        }
    }
    d.line("vshrn_n_u16", "1,2,3,4,5,6,7,8");
}

#[test]
fn a412_vshrn_n_u64() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>(p0: real::uint64x2_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&N));
        let expected = real::vshrn_n_u64::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::uint64x2_t = neon_sample(&mut rng, case, 0, 0);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
            compare::<4>(p0, case, &mut d);
            compare::<5>(p0, case, &mut d);
            compare::<6>(p0, case, &mut d);
            compare::<7>(p0, case, &mut d);
            compare::<8>(p0, case, &mut d);
            compare::<9>(p0, case, &mut d);
            compare::<10>(p0, case, &mut d);
            compare::<11>(p0, case, &mut d);
            compare::<12>(p0, case, &mut d);
            compare::<13>(p0, case, &mut d);
            compare::<14>(p0, case, &mut d);
            compare::<15>(p0, case, &mut d);
            compare::<16>(p0, case, &mut d);
            compare::<17>(p0, case, &mut d);
            compare::<18>(p0, case, &mut d);
            compare::<19>(p0, case, &mut d);
            compare::<20>(p0, case, &mut d);
            compare::<21>(p0, case, &mut d);
            compare::<22>(p0, case, &mut d);
            compare::<23>(p0, case, &mut d);
            compare::<24>(p0, case, &mut d);
            compare::<25>(p0, case, &mut d);
            compare::<26>(p0, case, &mut d);
            compare::<27>(p0, case, &mut d);
            compare::<28>(p0, case, &mut d);
            compare::<29>(p0, case, &mut d);
            compare::<30>(p0, case, &mut d);
            compare::<31>(p0, case, &mut d);
            compare::<32>(p0, case, &mut d);
        }
    }
    d.line("vshrn_n_u64", "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32");
}

#[test]
fn a413_vshrq_n_u32() {
    let mut d = Digest::new();
    unsafe fn compare<const N: i32>(p0: real::uint32x4_t, _case: usize, d: &mut Digest) {
        d.add(bytes(&N));
        let expected = real::vshrq_n_u32::<N>(p0);
        d.add(bytes(&expected));
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: real::uint32x4_t = neon_sample(&mut rng, case, 0, 0);
            compare::<1>(p0, case, &mut d);
            compare::<2>(p0, case, &mut d);
            compare::<3>(p0, case, &mut d);
            compare::<4>(p0, case, &mut d);
            compare::<5>(p0, case, &mut d);
            compare::<6>(p0, case, &mut d);
            compare::<7>(p0, case, &mut d);
            compare::<8>(p0, case, &mut d);
            compare::<9>(p0, case, &mut d);
            compare::<10>(p0, case, &mut d);
            compare::<11>(p0, case, &mut d);
            compare::<12>(p0, case, &mut d);
            compare::<13>(p0, case, &mut d);
            compare::<14>(p0, case, &mut d);
            compare::<15>(p0, case, &mut d);
            compare::<16>(p0, case, &mut d);
            compare::<17>(p0, case, &mut d);
            compare::<18>(p0, case, &mut d);
            compare::<19>(p0, case, &mut d);
            compare::<20>(p0, case, &mut d);
            compare::<21>(p0, case, &mut d);
            compare::<22>(p0, case, &mut d);
            compare::<23>(p0, case, &mut d);
            compare::<24>(p0, case, &mut d);
            compare::<25>(p0, case, &mut d);
            compare::<26>(p0, case, &mut d);
            compare::<27>(p0, case, &mut d);
            compare::<28>(p0, case, &mut d);
            compare::<29>(p0, case, &mut d);
            compare::<30>(p0, case, &mut d);
            compare::<31>(p0, case, &mut d);
            compare::<32>(p0, case, &mut d);
        }
    }
    d.line("vshrq_n_u32", "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32");
}

arch_test!(a414_vsqrtq_f32, vsqrtq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a415_vsqrtq_f64, vsqrtq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));

#[test]
fn a416_vst1q_f32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let mut p0: Buffer = neon_sample(&mut rng, case, 0, 4);
            let p1: real::float32x4_t = neon_sample(&mut rng, case, 1, 4);
            let expected = real::vst1q_f32(p0.0.as_mut_ptr().add(case % 16).cast(), p1);
            d.add(bytes(&expected));
            d.add(&p0.0);
        }
    }
    d.line("vst1q_f32", "none");
}

#[test]
fn a417_vst1q_f64() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let mut p0: Buffer = neon_sample(&mut rng, case, 0, 8);
            let p1: real::float64x2_t = neon_sample(&mut rng, case, 1, 8);
            let expected = real::vst1q_f64(p0.0.as_mut_ptr().add(case % 16).cast(), p1);
            d.add(bytes(&expected));
            d.add(&p0.0);
        }
    }
    d.line("vst1q_f64", "none");
}

#[test]
fn a418_vst1q_lane_f32() {
    let mut d = Digest::new();
    unsafe fn compare<const LANE: i32>(mut p0: Buffer, p1: real::float32x4_t, case: usize, d: &mut Digest) {
        d.add(bytes(&LANE));
        let expected =
            real::vst1q_lane_f32::<LANE>(p0.0.as_mut_ptr().add((case % 4) * 4).cast(), p1);
        d.add(bytes(&expected));
        d.add(&p0.0);
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 4);
            let p1: real::float32x4_t = neon_sample(&mut rng, case, 1, 4);
            compare::<0>(p0, p1, case, &mut d);
            compare::<1>(p0, p1, case, &mut d);
            compare::<2>(p0, p1, case, &mut d);
            compare::<3>(p0, p1, case, &mut d);
        }
    }
    d.line("vst1q_lane_f32", "0,1,2,3");
}

#[test]
fn a419_vst1q_lane_f64() {
    let mut d = Digest::new();
    unsafe fn compare<const LANE: i32>(mut p0: Buffer, p1: real::float64x2_t, case: usize, d: &mut Digest) {
        d.add(bytes(&LANE));
        let expected =
            real::vst1q_lane_f64::<LANE>(p0.0.as_mut_ptr().add((case % 4) * 8).cast(), p1);
        d.add(bytes(&expected));
        d.add(&p0.0);
    }
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let p0: Buffer = neon_sample(&mut rng, case, 0, 8);
            let p1: real::float64x2_t = neon_sample(&mut rng, case, 1, 8);
            compare::<0>(p0, p1, case, &mut d);
            compare::<1>(p0, p1, case, &mut d);
        }
    }
    d.line("vst1q_lane_f64", "0,1");
}

#[test]
fn a420_vst1q_s32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let mut p0: Buffer = neon_sample(&mut rng, case, 0, 0);
            let p1: real::int32x4_t = neon_sample(&mut rng, case, 1, 0);
            let expected = real::vst1q_s32(p0.0.as_mut_ptr().add(case % 16).cast(), p1);
            d.add(bytes(&expected));
            d.add(&p0.0);
        }
    }
    d.line("vst1q_s32", "none");
}

#[test]
fn a421_vst1q_u8() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let mut p0: Buffer = neon_sample(&mut rng, case, 0, 0);
            let p1: real::uint8x16_t = neon_sample(&mut rng, case, 1, 0);
            let expected = real::vst1q_u8(p0.0.as_mut_ptr().add(case % 16).cast(), p1);
            d.add(bytes(&expected));
            d.add(&p0.0);
        }
    }
    d.line("vst1q_u8", "none");
}

#[test]
fn a422_vst3q_f32() {
    let mut d = Digest::new();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    unsafe {
        assert!(
            std::arch::is_aarch64_feature_detected!("neon"),
            "required native neon coverage unavailable"
        );
        for case in 0..RANDOM_CASES + 64 + 24 * 24 * 24 {
            let mut p0: Buffer = neon_sample(&mut rng, case, 0, 4);
            let p1: real::float32x4x3_t = neon_sample(&mut rng, case, 1, 4);
            let expected = real::vst3q_f32(p0.0.as_mut_ptr().add(case % 16).cast(), p1);
            d.add(bytes(&expected));
            d.add(&p0.0);
        }
    }
    d.line("vst3q_f32", "none");
}

arch_test!(a423_vsubq_f32, vsubq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a424_vsubq_f64, vsubq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a425_vsubq_s64, vsubq_s64, "neon", NEON_CASES, neon_sample; p0: real::int64x2_t => (0, 0), p1: real::int64x2_t => (1, 0));
arch_test!(a426_vsubq_s8, vsubq_s8, "neon", NEON_CASES, neon_sample; p0: real::int8x16_t => (0, 0), p1: real::int8x16_t => (1, 0));
arch_test!(a427_vsubq_u16, vsubq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a428_vsubq_u32, vsubq_u32, "neon", NEON_CASES, neon_sample; p0: real::uint32x4_t => (0, 0), p1: real::uint32x4_t => (1, 0));
arch_test!(a429_vsubq_u64, vsubq_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a430_vsubq_u8, vsubq_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x16_t => (0, 0), p1: real::uint8x16_t => (1, 0));
arch_test!(a431_vtrn1q_f32, vtrn1q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a432_vtrn2q_f32, vtrn2q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a433_vtrnq_s16, vtrnq_s16, "neon", NEON_CASES, neon_sample; p0: real::int16x8_t => (0, 0), p1: real::int16x8_t => (1, 0));
arch_test!(a434_vuzp1q_f32, vuzp1q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a435_vuzp2q_f32, vuzp2q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a436_vuzpq_u16, vuzpq_u16, "neon", NEON_CASES, neon_sample; p0: real::uint16x8_t => (0, 0), p1: real::uint16x8_t => (1, 0));
arch_test!(a437_vzip1q_f32, vzip1q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a438_vzip2q_f32, vzip2q_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4), p1: real::float32x4_t => (1, 4));
arch_test!(a439_vzip2q_u64, vzip2q_u64, "neon", NEON_CASES, neon_sample; p0: real::uint64x2_t => (0, 0), p1: real::uint64x2_t => (1, 0));
arch_test!(a440_vzip_u8, vzip_u8, "neon", NEON_CASES, neon_sample; p0: real::uint8x8_t => (0, 0), p1: real::uint8x8_t => (1, 0));
lane_test!(a441_vext_s8, vext_s8, RANDOM_CASES + 64, real::int8x8_t, real::int8x8_t, 0; 0, 1, 2, 3, 4, 5, 6, 7);
lane_test!(a442_vextq_s8, vextq_s8, RANDOM_CASES + 64, real::int8x16_t, real::int8x16_t, 0; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
lane_test!(a443_vext_u8, vext_u8, RANDOM_CASES + 64, real::uint8x8_t, real::uint8x8_t, 0; 0, 1, 2, 3, 4, 5, 6, 7);
lane_test!(a444_vextq_u8, vextq_u8, RANDOM_CASES + 64, real::uint8x16_t, real::uint8x16_t, 0; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
lane_test!(a445_vext_p8, vext_p8, RANDOM_CASES + 64, real::poly8x8_t, real::poly8x8_t, 0; 0, 1, 2, 3, 4, 5, 6, 7);
lane_test!(a446_vextq_p8, vextq_p8, RANDOM_CASES + 64, real::poly8x16_t, real::poly8x16_t, 0; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
lane_test!(a447_vext_s16, vext_s16, RANDOM_CASES + 64, real::int16x4_t, real::int16x4_t, 0; 0, 1, 2, 3);
lane_test!(a448_vextq_s16, vextq_s16, RANDOM_CASES + 64, real::int16x8_t, real::int16x8_t, 0; 0, 1, 2, 3, 4, 5, 6, 7);
lane_test!(a449_vext_u16, vext_u16, RANDOM_CASES + 64, real::uint16x4_t, real::uint16x4_t, 0; 0, 1, 2, 3);
lane_test!(a450_vextq_u16, vextq_u16, RANDOM_CASES + 64, real::uint16x8_t, real::uint16x8_t, 0; 0, 1, 2, 3, 4, 5, 6, 7);
lane_test!(a451_vext_p16, vext_p16, RANDOM_CASES + 64, real::poly16x4_t, real::poly16x4_t, 0; 0, 1, 2, 3);
lane_test!(a452_vextq_p16, vextq_p16, RANDOM_CASES + 64, real::poly16x8_t, real::poly16x8_t, 0; 0, 1, 2, 3, 4, 5, 6, 7);
lane_test!(a453_vext_s32, vext_s32, RANDOM_CASES + 64, real::int32x2_t, real::int32x2_t, 0; 0, 1);
lane_test!(a454_vextq_s32, vextq_s32, RANDOM_CASES + 64, real::int32x4_t, real::int32x4_t, 0; 0, 1, 2, 3);
lane_test!(a455_vext_u32, vext_u32, RANDOM_CASES + 64, real::uint32x2_t, real::uint32x2_t, 0; 0, 1);
lane_test!(a456_vext_f32, vext_f32, RANDOM_CASES + 64, real::float32x2_t, real::float32x2_t, 0; 0, 1);
lane_test!(a457_vext_s64, vext_s64, RANDOM_CASES + 64, real::int64x1_t, real::int64x1_t, 0; 0);
lane_test!(a458_vextq_s64, vextq_s64, RANDOM_CASES + 64, real::int64x2_t, real::int64x2_t, 0; 0, 1);
lane_test!(a459_vext_u64, vext_u64, RANDOM_CASES + 64, real::uint64x1_t, real::uint64x1_t, 0; 0);
lane_test!(a460_vextq_u64, vextq_u64, RANDOM_CASES + 64, real::uint64x2_t, real::uint64x2_t, 0; 0, 1);
lane_test!(a461_vext_f64, vext_f64, RANDOM_CASES + 64, real::float64x1_t, real::float64x1_t, 0; 0);
lane_test!(a462_vextq_f64, vextq_f64, RANDOM_CASES + 64, real::float64x2_t, real::float64x2_t, 0; 0, 1);
lane_test!(a463_vext_p64, vext_p64, RANDOM_CASES + 64, real::poly64x1_t, real::poly64x1_t, 0; 0);
lane_test!(a464_vextq_p64, vextq_p64, RANDOM_CASES + 64, real::poly64x2_t, real::poly64x2_t, 0; 0, 1);

#[test]
fn a465_sha256_scalar_reference() {
    let mut d = Digest::new();
    assert!(std::arch::is_aarch64_feature_detected!("sha2"), "SHA256 coverage requires sha2");
    let mut rng = Rng(0x735a2d97e6481bcf);
    unsafe {
        for case in 0..RANDOM_CASES + 17 {
            let a: [u32; 4] = sample(&mut rng, case, 0);
            let b: [u32; 4] = sample(&mut rng, case, 1);
            let c: [u32; 4] = sample(&mut rng, case, 2);
            let got: [u32; 4] = cast(real::vsha256su0q_u32(cast(a), cast(b)));
            d.add(bytes(&got));
            for (x, y, z) in [(a, b, c), (a, a, c), (a, b, a), (a, b, b), (a, a, a)] {
                let got: [u32; 4] = cast(real::vsha256hq_u32(cast(x), cast(y), cast(z)));
                d.add(bytes(&got));
                let got: [u32; 4] = cast(real::vsha256h2q_u32(cast(x), cast(y), cast(z)));
                d.add(bytes(&got));
                let got: [u32; 4] = cast(real::vsha256su1q_u32(cast(x), cast(y), cast(z)));
                d.add(bytes(&got));
            }
        }
    }
    d.line("sha256_scalar_reference", "none");
}

arch_test!(a466_vtrn1q_f64, vtrn1q_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a467_vtrn2q_f64, vtrn2q_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8), p1: real::float64x2_t => (1, 8));
arch_test!(a468_vtrn1q_u64, vtrn1q_u64, "neon", SAMPLE_CASES, sample; p0: real::uint64x2_t => (0), p1: real::uint64x2_t => (1));
arch_test!(a469_vtrn2q_u64, vtrn2q_u64, "neon", SAMPLE_CASES, sample; p0: real::uint64x2_t => (0), p1: real::uint64x2_t => (1));
arch_test!(a470_vuzp1q_s64, vuzp1q_s64, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0), p1: real::int64x2_t => (1));
arch_test!(a471_vuzp2q_s64, vuzp2q_s64, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0), p1: real::int64x2_t => (1));
arch_test!(a472_vuzp1q_u64, vuzp1q_u64, "neon", SAMPLE_CASES, sample; p0: real::uint64x2_t => (0), p1: real::uint64x2_t => (1));
arch_test!(a473_vuzp2q_u64, vuzp2q_u64, "neon", SAMPLE_CASES, sample; p0: real::uint64x2_t => (0), p1: real::uint64x2_t => (1));
arch_test!(a474_vtrn1q_s8, vtrn1q_s8, "neon", SAMPLE_CASES, sample; p0: real::int8x16_t => (0), p1: real::int8x16_t => (1));
arch_test!(a475_vtrn2q_s8, vtrn2q_s8, "neon", SAMPLE_CASES, sample; p0: real::int8x16_t => (0), p1: real::int8x16_t => (1));
arch_test!(a476_vtrn1q_u8, vtrn1q_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0), p1: real::uint8x16_t => (1));
arch_test!(a477_vtrn2q_u8, vtrn2q_u8, "neon", SAMPLE_CASES, sample; p0: real::uint8x16_t => (0), p1: real::uint8x16_t => (1));
arch_test!(a478_vtrn1q_s16, vtrn1q_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a479_vtrn2q_s16, vtrn2q_s16, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int16x8_t => (1));
arch_test!(a480_vtrn1q_u16, vtrn1q_u16, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0), p1: real::uint16x8_t => (1));
arch_test!(a481_vtrn2q_u16, vtrn2q_u16, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0), p1: real::uint16x8_t => (1));
arch_test!(a482_vtrn1q_s32, vtrn1q_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a483_vtrn2q_s32, vtrn2q_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1));
arch_test!(a484_vtrn1q_u32, vtrn1q_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint32x4_t => (1));
arch_test!(a485_vtrn2q_u32, vtrn2q_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint32x4_t => (1));
lane_test!(a486_vmulq_laneq_f64, vmulq_laneq_f64, NEON_CASES, real::float64x2_t, real::float64x2_t, 8; 0, 1);
lane_test!(a487_vmul_lane_f32, vmul_lane_f32, NEON_CASES, real::float32x2_t, real::float32x2_t, 4; 0, 1);
lane_test!(a488_vmul_laneq_f32, vmul_laneq_f32, NEON_CASES, real::float32x2_t, real::float32x4_t, 4; 0, 1, 2, 3);
lane_test!(a489_vmulq_lane_f32, vmulq_lane_f32, NEON_CASES, real::float32x4_t, real::float32x2_t, 4; 0, 1);
lane_test!(a490_vmul_lane_f64, vmul_lane_f64, NEON_CASES, real::float64x1_t, real::float64x1_t, 8; 0);
lane_test!(a491_vmul_laneq_f64, vmul_laneq_f64, NEON_CASES, real::float64x1_t, real::float64x2_t, 8; 0, 1);
lane_test!(a492_vmulq_lane_f64, vmulq_lane_f64, NEON_CASES, real::float64x2_t, real::float64x1_t, 8; 0);

arch_test!(a493_vmlal_s8, vmlal_s8, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int8x8_t => (1), p2: real::int8x8_t => (2));
arch_test!(a494_vmlsl_s8, vmlsl_s8, "neon", SAMPLE_CASES, sample; p0: real::int16x8_t => (0), p1: real::int8x8_t => (1), p2: real::int8x8_t => (2));
arch_test!(a495_vmlsl_s16, vmlsl_s16, "neon", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int16x4_t => (1), p2: real::int16x4_t => (2));
arch_test!(a496_vmlal_s32, vmlal_s32, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0), p1: real::int32x2_t => (1), p2: real::int32x2_t => (2));
arch_test!(a497_vmlsl_s32, vmlsl_s32, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0), p1: real::int32x2_t => (1), p2: real::int32x2_t => (2));
arch_test!(a498_vmlal_u8, vmlal_u8, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0), p1: real::uint8x8_t => (1), p2: real::uint8x8_t => (2));
arch_test!(a499_vmlsl_u8, vmlsl_u8, "neon", SAMPLE_CASES, sample; p0: real::uint16x8_t => (0), p1: real::uint8x8_t => (1), p2: real::uint8x8_t => (2));
arch_test!(a500_vmlsl_u16, vmlsl_u16, "neon", SAMPLE_CASES, sample; p0: real::uint32x4_t => (0), p1: real::uint16x4_t => (1), p2: real::uint16x4_t => (2));
arch_test!(a501_vmlsl_u32, vmlsl_u32, "neon", SAMPLE_CASES, sample; p0: real::uint64x2_t => (0), p1: real::uint32x2_t => (1), p2: real::uint32x2_t => (2));
arch_test!(a502_vqmovun_s64, vqmovun_s64, "neon", SAMPLE_CASES, sample; p0: real::int64x2_t => (0));
arch_test!(a503_vcvta_s32_f32, vcvta_s32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a504_vcvtaq_s32_f32, vcvtaq_s32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a505_vcvta_u32_f32, vcvta_u32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a506_vcvta_s64_f64, vcvta_s64_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x1_t => (0, 8));
arch_test!(a507_vcvtaq_s64_f64, vcvtaq_s64_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a508_vcvta_u64_f64, vcvta_u64_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x1_t => (0, 8));
arch_test!(a509_vcvtaq_u64_f64, vcvtaq_u64_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a510_vqrdmlah_s32, vqrdmlah_s32, "rdm", SAMPLE_CASES, sample; p0: real::int32x2_t => (0), p1: real::int32x2_t => (1), p2: real::int32x2_t => (2));
arch_test!(a511_vqrdmlsh_s32, vqrdmlsh_s32, "rdm", SAMPLE_CASES, sample; p0: real::int32x2_t => (0), p1: real::int32x2_t => (1), p2: real::int32x2_t => (2));
arch_test!(a512_vqrdmlshq_s32, vqrdmlshq_s32, "rdm", SAMPLE_CASES, sample; p0: real::int32x4_t => (0), p1: real::int32x4_t => (1), p2: real::int32x4_t => (2));
arch_test!(a513_vbsl_f64, vbsl_f64, "neon", NEON_CASES, neon_sample; p0: real::uint64x1_t => (0, 0), p1: real::float64x1_t => (1, 8), p2: real::float64x1_t => (2, 8));
arch_test!(a514_vcvt_f32_s32, vcvt_f32_s32, "neon", SAMPLE_CASES, sample; p0: real::int32x2_t => (0));
arch_test!(a515_vcvt_f32_u32, vcvt_f32_u32, "neon", SAMPLE_CASES, sample; p0: real::uint32x2_t => (0));
arch_test!(a516_vcvtq_f64_u64, vcvtq_f64_u64, "neon", SAMPLE_CASES, sample; p0: real::uint64x2_t => (0));
arch_test!(a517_vcvt_s32_f32, vcvt_s32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a518_vcvt_u32_f32, vcvt_u32_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a519_vcvtq_u64_f64, vcvtq_u64_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a520_vfma_f32, vfma_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4), p1: real::float32x2_t => (1, 4), p2: real::float32x2_t => (2, 4));
arch_test!(a521_vfms_f32, vfms_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4), p1: real::float32x2_t => (1, 4), p2: real::float32x2_t => (2, 4));
arch_test!(a522_vrndiq_f32, vrndiq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a523_vrndxq_f32, vrndxq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a524_vrndiq_f64, vrndiq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a525_vrndxq_f64, vrndxq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a526_vmaxnmv_f32, vmaxnmv_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a527_vmaxnmvq_f64, vmaxnmvq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a528_vmaxv_f32, vmaxv_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a529_vmaxvq_f32, vmaxvq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a530_vmaxvq_f64, vmaxvq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a531_vminnmv_f32, vminnmv_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a532_vminnmvq_f64, vminnmvq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
arch_test!(a533_vminv_f32, vminv_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x2_t => (0, 4));
arch_test!(a534_vminvq_f32, vminvq_f32, "neon", NEON_CASES, neon_sample; p0: real::float32x4_t => (0, 4));
arch_test!(a535_vminvq_f64, vminvq_f64, "neon", NEON_CASES, neon_sample; p0: real::float64x2_t => (0, 8));
