// Differential reference: rustc --edition 2021 --test -O simd_intrinsics.rs
// Run with --nocapture --test-threads=1 and compare the SIMD lines with makepad test.
// Every bridge wrapper is exercised, including its separately compiled body, across
// lane extrema, saturation boundaries, shuffle sign bits, NaNs and signed zero.
#![allow(unused_unsafe, non_snake_case)]

fn mix<T>(h: &mut u64, v: &T) {
    let bytes = unsafe {
        core::slice::from_raw_parts(v as *const T as *const u8, core::mem::size_of::<T>())
    };
    for &b in bytes {
        *h = (*h ^ b as u64).wrapping_mul(0x100000001b3);
    }
}

fn input<T: Copy>(n: usize) -> T {
    let edges = [
        0u64,
        u64::MAX,
        0x8080808080808080,
        0x7f7f7f7f7f7f7f7f,
        0x8000800080008000,
        0x7fff7fff7fff7fff,
        0x8000000080000000,
        0x7fffffff7fffffff,
        0x8000000000000000,
        0x7fffffffffffffff,
        0x00ff0100007f0080,
        0xffff00010000ffff,
        0x0000ffff00010000,
        0x000102030e0f1011,
        0x7f80ff1020304050,
        0x0123456789abcdef,
    ];
    let mut words = [0u64; 4];
    for i in 0..4 {
        words[i] = edges[(n + i * (n / 16)) % 16];
    }
    unsafe { core::ptr::read_unaligned(words.as_ptr() as *const T) }
}

fn float_input<T: Copy>(n: usize) -> T {
    // One quiet NaN payload, to avoid unspecified choices between two payloads
    // in commutative arithmetic; min/max still verify NaN and signed-zero bits.
    let bits = [
        0u32, 0x80000000, 0x3f800000, 0xbf800000, 0x7f800000, 0xff800000, 0x7fc00000, 1,
        0x7f7fffff, 0x00800000, 0x40800000, 0xc0800000,
    ];
    let mut words = [0u32; 4];
    for i in 0..4 {
        words[i] = bits[(n + i) % 12];
    }
    unsafe { core::ptr::read_unaligned(words.as_ptr() as *const T) }
}

// Exercise both NaN operands and signaling/quiet priority as well as signed zeros.
fn minmax_input<T: Copy>(n: usize) -> T {
    let bits = [
        0u32, 0x80000000, 0x3f800000, 0xbf800000, 0x7f800000, 0xff800000, 0x7fc12345, 0xffc54321,
        0x7f800001, 0xff800123, 1, 0x80000001, 0x7f7fffff, 0xff7fffff, 0x00800000, 0x80800000,
    ];
    let mut words = [0u32; 4];
    for i in 0..4 {
        words[i] = bits[(n + i) % 16];
    }
    unsafe { core::ptr::read_unaligned(words.as_ptr() as *const T) }
}

// One row per probe: its function, then the measured block in `simd_hashes`, in row order.
// A row is a call of the intrinsic with each operand's input, or a `load` / `store` through a
// pointer into an aligned buffer at the given byte offset. `$n` is the probe's input number.
macro_rules! probe {
    ($n:ident, $probe:ident, $op:ident()) => {
        #[inline(never)]
        unsafe fn $probe(_n: usize, h: &mut u64) {
            let out = $op();
            mix(h, &out);
        }
    };
    ($n:ident, $probe:ident, load $op:ident($ptr:ident: *const $to:ty, $at:literal)) => {
        #[inline(never)]
        unsafe fn $probe($n: usize, h: &mut u64) {
            #[repr(C, align(16))]
            struct Buffer([u8; 48]);
            let mut buf = Buffer([0xa5u8; 48]);
            let src: [u8; 16] = input($n);
            for i in 0..16 {
                buf.0[16 + i] = src[i];
            }
            let $ptr = buf.0.as_mut_ptr().add($at) as *const $to;
            let out = $op($ptr);
            mix(h, &out);
        }
    };
    ($n:ident, $probe:ident, store $op:ident($ptr:ident: *mut $to:ty, $at:literal, $v:ident: $ty:ty = $e:expr)) => {
        #[inline(never)]
        unsafe fn $probe($n: usize, h: &mut u64) {
            #[repr(C, align(16))]
            struct Buffer([u8; 48]);
            let mut buf = Buffer([0xa5u8; 48]);
            let src: [u8; 16] = input($n);
            for i in 0..16 {
                buf.0[16 + i] = src[i];
            }
            let $ptr = buf.0.as_mut_ptr().add($at) as *mut $to;
            let $v: $ty = $e;
            $op($ptr, $v);
            mix(h, &buf.0);
        }
    };
    ($n:ident, $probe:ident, $op:ident $(::<$imm:literal>)? ($($v:ident: $ty:ty = $e:expr),+)) => {
        #[inline(never)]
        unsafe fn $probe($n: usize, h: &mut u64) {
            $(let $v: $ty = $e;)+
            let out = $op $(::<$imm>)? ($($v),+);
            mix(h, &out);
        }
    };
}

macro_rules! probes {
    ($n:ident; $($probe:ident { $($row:tt)+ })+) => {
        $(probe!($n, $probe, $($row)+);)+

        #[test]
        fn simd_intrinsics() {
            // Warm every probe before the measured pass so asynchronous O3 builds
            // can finish while the other probes run. The printed hashes stay stable.
            simd_hashes(false);
            simd_hashes(true);
        }

        #[inline(never)]
        fn simd_hashes(report: bool) {
            $(
                let mut h = 0xcbf29ce484222325u64;
                for n in 0..512 {
                    unsafe {
                        $probe(core::hint::black_box(n), &mut h);
                    }
                }
                if report {
                    // The line names the intrinsic: the probe's name after "probe".
                    println!("SIMD {} {:016x}", &stringify!($probe)[5..], h);
                }
            )+
        }
    };
}

#[cfg(target_arch = "x86_64")]
mod x86_64 {
    use super::*;
    use core::arch::x86_64::*;

    probes! { n;
        probe_mm_abs_epi16 { _mm_abs_epi16(a: __m128i = input(n + 0)) }
        probe_mm_add_epi16 { _mm_add_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_add_epi32 { _mm_add_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_add_epi8 { _mm_add_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_and_si128 { _mm_and_si128(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_andnot_si128 { _mm_andnot_si128(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_avg_epu8 { _mm_avg_epu8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_blendv_epi8 { _mm_blendv_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5), mask: __m128i = input(n + 10)) }
        probe_mm_cmpeq_epi8 { _mm_cmpeq_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_cmpeq_epi16 { _mm_cmpeq_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_cmpgt_epi8 { _mm_cmpgt_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_load_si128 { load _mm_load_si128(mem_addr: *const __m128i, 16) }
        probe_mm_loadu_si128 { load _mm_loadu_si128(mem_addr: *const __m128i, 17) }
        probe_mm_madd_epi16 { _mm_madd_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_maddubs_epi16 { _mm_maddubs_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_min_epi16 { _mm_min_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_movemask_epi8 { _mm_movemask_epi8(a: __m128i = input(n + 0)) }
        probe_mm_or_si128 { _mm_or_si128(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_packus_epi16 { _mm_packus_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_sad_epu8 { _mm_sad_epu8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_set1_epi16 { _mm_set1_epi16(a: i16 = input(n + 0)) }
        probe_mm_set1_epi8 { _mm_set1_epi8(a: i8 = input(n + 0)) }
        probe_mm_setzero_si128 { _mm_setzero_si128() }
        probe_mm_shuffle_epi32_0 { _mm_shuffle_epi32::<0>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_1 { _mm_shuffle_epi32::<1>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_7 { _mm_shuffle_epi32::<7>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_15 { _mm_shuffle_epi32::<15>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_16 { _mm_shuffle_epi32::<16>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_31 { _mm_shuffle_epi32::<31>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_32 { _mm_shuffle_epi32::<32>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_63 { _mm_shuffle_epi32::<63>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_64 { _mm_shuffle_epi32::<64>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi32_255 { _mm_shuffle_epi32::<255>(a: __m128i = input(n + 0)) }
        probe_mm_shuffle_epi8 { _mm_shuffle_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_slli_epi32_0 { _mm_slli_epi32::<0>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_1 { _mm_slli_epi32::<1>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_7 { _mm_slli_epi32::<7>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_15 { _mm_slli_epi32::<15>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_16 { _mm_slli_epi32::<16>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_31 { _mm_slli_epi32::<31>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_32 { _mm_slli_epi32::<32>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_63 { _mm_slli_epi32::<63>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_64 { _mm_slli_epi32::<64>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi32_255 { _mm_slli_epi32::<255>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_0 { _mm_srli_si128::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_1 { _mm_srli_si128::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_7 { _mm_srli_si128::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_15 { _mm_srli_si128::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_16 { _mm_srli_si128::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_31 { _mm_srli_si128::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_32 { _mm_srli_si128::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_63 { _mm_srli_si128::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_64 { _mm_srli_si128::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srli_si128_255 { _mm_srli_si128::<255>(a: __m128i = input(n + 0)) }
        probe_mm_store_si128 { store _mm_store_si128(mem_addr: *mut __m128i, 16, a: __m128i = input(n + 5)) }
        probe_mm_storeu_si128 { store _mm_storeu_si128(mem_addr: *mut __m128i, 17, a: __m128i = input(n + 5)) }
        probe_mm_sub_epi16 { _mm_sub_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_sub_epi8 { _mm_sub_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpackhi_epi64 { _mm_unpackhi_epi64(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpackhi_epi8 { _mm_unpackhi_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpacklo_epi8 { _mm_unpacklo_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_xor_si128 { _mm_xor_si128(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_add_ps { _mm_add_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_and_ps { _mm_and_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_andnot_ps { _mm_andnot_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_cmpeq_epi32 { _mm_cmpeq_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_cmpeq_ps { _mm_cmpeq_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_cmpge_ps { _mm_cmpge_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_cmpgt_epi16 { _mm_cmpgt_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_cmpgt_epi32 { _mm_cmpgt_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_cmpgt_ps { _mm_cmpgt_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_cmple_ps { _mm_cmple_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_cmplt_ps { _mm_cmplt_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_div_ps { _mm_div_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_loadu_ps { load _mm_loadu_ps(mem_addr: *const f32, 17) }
        probe_mm_max_ps { _mm_max_ps(a: __m128 = minmax_input(n % 16), b: __m128 = minmax_input(n / 16)) }
        probe_mm_min_ps { _mm_min_ps(a: __m128 = minmax_input(n % 16), b: __m128 = minmax_input(n / 16)) }
        probe_mm_mul_ps { _mm_mul_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_or_ps { _mm_or_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_set1_ps { _mm_set1_ps(a: f32 = float_input(n + 0)) }
        probe_mm_slli_epi16_0 { _mm_slli_epi16::<0>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_1 { _mm_slli_epi16::<1>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_7 { _mm_slli_epi16::<7>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_15 { _mm_slli_epi16::<15>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_16 { _mm_slli_epi16::<16>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_31 { _mm_slli_epi16::<31>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_32 { _mm_slli_epi16::<32>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_63 { _mm_slli_epi16::<63>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_64 { _mm_slli_epi16::<64>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi16_255 { _mm_slli_epi16::<255>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_0 { _mm_slli_epi64::<0>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_1 { _mm_slli_epi64::<1>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_7 { _mm_slli_epi64::<7>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_15 { _mm_slli_epi64::<15>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_16 { _mm_slli_epi64::<16>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_31 { _mm_slli_epi64::<31>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_32 { _mm_slli_epi64::<32>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_63 { _mm_slli_epi64::<63>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_64 { _mm_slli_epi64::<64>(a: __m128i = input(n + 0)) }
        probe_mm_slli_epi64_255 { _mm_slli_epi64::<255>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_0 { _mm_srai_epi32::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_1 { _mm_srai_epi32::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_7 { _mm_srai_epi32::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_15 { _mm_srai_epi32::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_16 { _mm_srai_epi32::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_31 { _mm_srai_epi32::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_32 { _mm_srai_epi32::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_63 { _mm_srai_epi32::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_64 { _mm_srai_epi32::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi32_255 { _mm_srai_epi32::<255>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_0 { _mm_srli_epi16::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_1 { _mm_srli_epi16::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_7 { _mm_srli_epi16::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_15 { _mm_srli_epi16::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_16 { _mm_srli_epi16::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_31 { _mm_srli_epi16::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_32 { _mm_srli_epi16::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_63 { _mm_srli_epi16::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_64 { _mm_srli_epi16::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi16_255 { _mm_srli_epi16::<255>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_0 { _mm_srli_epi32::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_1 { _mm_srli_epi32::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_7 { _mm_srli_epi32::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_15 { _mm_srli_epi32::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_16 { _mm_srli_epi32::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_31 { _mm_srli_epi32::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_32 { _mm_srli_epi32::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_63 { _mm_srli_epi32::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_64 { _mm_srli_epi32::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi32_255 { _mm_srli_epi32::<255>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_0 { _mm_srli_epi64::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_1 { _mm_srli_epi64::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_7 { _mm_srli_epi64::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_15 { _mm_srli_epi64::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_16 { _mm_srli_epi64::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_31 { _mm_srli_epi64::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_32 { _mm_srli_epi64::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_63 { _mm_srli_epi64::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_64 { _mm_srli_epi64::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srli_epi64_255 { _mm_srli_epi64::<255>(a: __m128i = input(n + 0)) }
        probe_mm_sqrt_ps { _mm_sqrt_ps(a: __m128 = float_input(n + 0)) }
        probe_mm_storeu_ps { store _mm_storeu_ps(mem_addr: *mut f32, 17, a: __m128 = float_input(n + 5)) }
        probe_mm_sub_ps { _mm_sub_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_unpackhi_epi16 { _mm_unpackhi_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpackhi_epi32 { _mm_unpackhi_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpacklo_epi16 { _mm_unpacklo_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpacklo_epi32 { _mm_unpacklo_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_unpacklo_epi64 { _mm_unpacklo_epi64(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_xor_ps { _mm_xor_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_add_epi64 { _mm_add_epi64(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_sub_epi32 { _mm_sub_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_sub_epi64 { _mm_sub_epi64(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_adds_epi8 { _mm_adds_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_adds_epi16 { _mm_adds_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_adds_epu8 { _mm_adds_epu8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_adds_epu16 { _mm_adds_epu16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_subs_epi8 { _mm_subs_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_subs_epi16 { _mm_subs_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_subs_epu8 { _mm_subs_epu8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_subs_epu16 { _mm_subs_epu16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_min_epi8 { _mm_min_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_min_epi32 { _mm_min_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_min_epu8 { _mm_min_epu8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_min_epu16 { _mm_min_epu16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_min_epu32 { _mm_min_epu32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_max_epi8 { _mm_max_epi8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_max_epi16 { _mm_max_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_max_epi32 { _mm_max_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_max_epu8 { _mm_max_epu8(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_max_epu16 { _mm_max_epu16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_max_epu32 { _mm_max_epu32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_avg_epu16 { _mm_avg_epu16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_abs_epi8 { _mm_abs_epi8(a: __m128i = input(n + 0)) }
        probe_mm_abs_epi32 { _mm_abs_epi32(a: __m128i = input(n + 0)) }
        probe_mm_set1_epi32 { _mm_set1_epi32(a: i32 = input(n + 0)) }
        probe_mm_set1_epi64x { _mm_set1_epi64x(a: i64 = input(n + 0)) }
        probe_mm_packs_epi16 { _mm_packs_epi16(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_packs_epi32 { _mm_packs_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_packus_epi32 { _mm_packus_epi32(a: __m128i = input(n + 0), b: __m128i = input(n + 5)) }
        probe_mm_srai_epi16_0 { _mm_srai_epi16::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_1 { _mm_srai_epi16::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_7 { _mm_srai_epi16::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_15 { _mm_srai_epi16::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_16 { _mm_srai_epi16::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_31 { _mm_srai_epi16::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_32 { _mm_srai_epi16::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_63 { _mm_srai_epi16::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_64 { _mm_srai_epi16::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi16_255 { _mm_srai_epi16::<255>(a: __m128i = input(n + 0)) }
        probe_mm_cmpneq_ps { _mm_cmpneq_ps(a: __m128 = float_input(n + 0), b: __m128 = float_input(n + 5)) }
        probe_mm_srai_epi64_0 { _mm_srai_epi64::<0>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_1 { _mm_srai_epi64::<1>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_7 { _mm_srai_epi64::<7>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_15 { _mm_srai_epi64::<15>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_16 { _mm_srai_epi64::<16>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_31 { _mm_srai_epi64::<31>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_32 { _mm_srai_epi64::<32>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_63 { _mm_srai_epi64::<63>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_64 { _mm_srai_epi64::<64>(a: __m128i = input(n + 0)) }
        probe_mm_srai_epi64_255 { _mm_srai_epi64::<255>(a: __m128i = input(n + 0)) }
    }
}

#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use super::*;
    use core::arch::aarch64::*;

    probes! { n;
        probevaddq_s16 { vaddq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevaddq_s32 { vaddq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevaddq_u32 { vaddq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevdupq_n_s16 { vdupq_n_s16(value: i16 = input(n + 0)) }
        probevdupq_n_s32 { vdupq_n_s32(value: i32 = input(n + 0)) }
        probevdupq_n_u16 { vdupq_n_u16(value: u16 = input(n + 0)) }
        probevdupq_n_u32 { vdupq_n_u32(value: u32 = input(n + 0)) }
        probevdupq_n_u8 { vdupq_n_u8(value: u8 = input(n + 0)) }
        probevld1q_s16 { load vld1q_s16(ptr: *const i16, 16) }
        probevld1q_u16 { load vld1q_u16(ptr: *const u16, 16) }
        probevld1q_u32 { load vld1q_u32(ptr: *const u32, 16) }
        probevld1q_u8 { load vld1q_u8(ptr: *const u8, 16) }
        probevmaxq_s16 { vmaxq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevminq_s16 { vminq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevmulq_s16 { vmulq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevmulq_s32 { vmulq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevorrq_s32 { vorrq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevshlq_n_u32_1 { vshlq_n_u32::<1>(a: uint32x4_t = input(n + 0)) }
        probevshlq_n_u32_31 { vshlq_n_u32::<31>(a: uint32x4_t = input(n + 0)) }
        probevshrq_n_s16_1 { vshrq_n_s16::<1>(a: int16x8_t = input(n + 0)) }
        probevshrq_n_s16_15 { vshrq_n_s16::<15>(a: int16x8_t = input(n + 0)) }
        probevshrq_n_s16_16 { vshrq_n_s16::<16>(a: int16x8_t = input(n + 0)) }
        probevshrq_n_s32_1 { vshrq_n_s32::<1>(a: int32x4_t = input(n + 0)) }
        probevshrq_n_s32_31 { vshrq_n_s32::<31>(a: int32x4_t = input(n + 0)) }
        probevshrq_n_s32_32 { vshrq_n_s32::<32>(a: int32x4_t = input(n + 0)) }
        probevst1q_s16 { store vst1q_s16(ptr: *mut i16, 16, a: int16x8_t = input(n + 5)) }
        probevst1q_u32 { store vst1q_u32(ptr: *mut u32, 16, a: uint32x4_t = input(n + 5)) }
        probevsubq_s16 { vsubq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevsubq_s32 { vsubq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevzip1q_s16 { vzip1q_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevzip2q_s16 { vzip2q_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevabsq_s16 { vabsq_s16(a: int16x8_t = input(n + 0)) }
        probevabsq_s32 { vabsq_s32(a: int32x4_t = input(n + 0)) }
        probevabsq_s8 { vabsq_s8(a: int8x16_t = input(n + 0)) }
        probevaddq_f32 { vaddq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevaddq_s64 { vaddq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevaddq_s8 { vaddq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevaddq_u16 { vaddq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevaddq_u64 { vaddq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevaddq_u8 { vaddq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevandq_s16 { vandq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevandq_s32 { vandq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevandq_s64 { vandq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevandq_s8 { vandq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevandq_u16 { vandq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevandq_u32 { vandq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevandq_u64 { vandq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevandq_u8 { vandq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevbicq_u32 { vbicq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevceqq_f32 { vceqq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevceqq_s16 { vceqq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevceqq_s32 { vceqq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevceqq_s64 { vceqq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevceqq_s8 { vceqq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevceqq_u16 { vceqq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevceqq_u32 { vceqq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevceqq_u64 { vceqq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevceqq_u8 { vceqq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevcgtq_f32 { vcgtq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevcgtq_s16 { vcgtq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevcgtq_s32 { vcgtq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevcgtq_s64 { vcgtq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevcgtq_s8 { vcgtq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevcltq_f32 { vcltq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevcltq_s16 { vcltq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevcltq_s32 { vcltq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevcltq_s64 { vcltq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevcltq_s8 { vcltq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevdivq_f32 { vdivq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevdupq_n_f32 { vdupq_n_f32(value: f32 = float_input(n + 0)) }
        probevdupq_n_f64 { vdupq_n_f64(value: f64 = input(n + 0)) }
        probevdupq_n_s64 { vdupq_n_s64(value: i64 = input(n + 0)) }
        probevdupq_n_s8 { vdupq_n_s8(value: i8 = input(n + 0)) }
        probevdupq_n_u64 { vdupq_n_u64(value: u64 = input(n + 0)) }
        probeveorq_s16 { veorq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probeveorq_s32 { veorq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probeveorq_s64 { veorq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probeveorq_s8 { veorq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probeveorq_u16 { veorq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probeveorq_u32 { veorq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probeveorq_u64 { veorq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probeveorq_u8 { veorq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevld1q_f32 { load vld1q_f32(ptr: *const f32, 16) }
        probevld1q_f64 { load vld1q_f64(ptr: *const f64, 16) }
        probevld1q_s32 { load vld1q_s32(ptr: *const i32, 16) }
        probevld1q_s8 { load vld1q_s8(ptr: *const i8, 16) }
        probevmaxq_s8 { vmaxq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevmaxq_u16 { vmaxq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevmaxq_u32 { vmaxq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevmaxq_u8 { vmaxq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevminq_s32 { vminq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevminq_s8 { vminq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevminq_u16 { vminq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevminq_u32 { vminq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevminq_u8 { vminq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevmulq_f32 { vmulq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevmulq_u16 { vmulq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevmulq_u32 { vmulq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevorrq_s16 { vorrq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevorrq_s64 { vorrq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevorrq_s8 { vorrq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevorrq_u16 { vorrq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevorrq_u32 { vorrq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevorrq_u64 { vorrq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevorrq_u8 { vorrq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevqaddq_s16 { vqaddq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevqaddq_s8 { vqaddq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevqaddq_u16 { vqaddq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevqaddq_u8 { vqaddq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevqsubq_s16 { vqsubq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevqsubq_s8 { vqsubq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevqsubq_u16 { vqsubq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevqsubq_u8 { vqsubq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevshlq_n_s32_1 { vshlq_n_s32::<1>(a: int32x4_t = input(n + 0)) }
        probevshlq_n_s32_31 { vshlq_n_s32::<31>(a: int32x4_t = input(n + 0)) }
        probevshrq_n_u32_1 { vshrq_n_u32::<1>(a: uint32x4_t = input(n + 0)) }
        probevshrq_n_u32_31 { vshrq_n_u32::<31>(a: uint32x4_t = input(n + 0)) }
        probevshrq_n_u32_32 { vshrq_n_u32::<32>(a: uint32x4_t = input(n + 0)) }
        probevst1q_f32 { store vst1q_f32(ptr: *mut f32, 16, a: float32x4_t = float_input(n + 5)) }
        probevst1q_f64 { store vst1q_f64(ptr: *mut f64, 16, a: float64x2_t = input(n + 5)) }
        probevst1q_s32 { store vst1q_s32(ptr: *mut i32, 16, a: int32x4_t = input(n + 5)) }
        probevst1q_u8 { store vst1q_u8(ptr: *mut u8, 16, a: uint8x16_t = input(n + 5)) }
        probevsubq_f32 { vsubq_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevsubq_s64 { vsubq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevsubq_s8 { vsubq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevsubq_u16 { vsubq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevsubq_u32 { vsubq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevsubq_u64 { vsubq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevsubq_u8 { vsubq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevzip2q_u64 { vzip2q_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevqmovn_s32 { vqmovn_s32(a: int32x4_t = input(n + 0)) }
        probevqmovn_u16 { vqmovn_u16(a: uint16x8_t = input(n + 0)) }
        probevabsq_s64 { vabsq_s64(a: int64x2_t = input(n + 0)) }
        probevcgtq_u32 { vcgtq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevcgtq_u64 { vcgtq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevqmovn_s16 { vqmovn_s16(a: int16x8_t = input(n + 0)) }
        probevqmovun_s16 { vqmovun_s16(a: int16x8_t = input(n + 0)) }
        probevqtbl1q_s8 { vqtbl1q_s8(a: int8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevqtbl1q_u8 { vqtbl1q_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevcgtq_u8 { vcgtq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevcgtq_u16 { vcgtq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevcltq_u8 { vcltq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevcltq_u16 { vcltq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevcltq_u32 { vcltq_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevcltq_u64 { vcltq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevrhaddq_u8 { vrhaddq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevrhaddq_u16 { vrhaddq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevabsq_f32 { vabsq_f32(a: float32x4_t = float_input(n + 0)) }
        probevsqrtq_f32 { vsqrtq_f32(a: float32x4_t = float_input(n + 0)) }
        probevminq_f32 { vminq_f32(a: float32x4_t = minmax_input(n % 16), b: float32x4_t = minmax_input(n / 16)) }
        probevmaxq_f32 { vmaxq_f32(a: float32x4_t = minmax_input(n % 16), b: float32x4_t = minmax_input(n / 16)) }
        probevzip1q_f32 { vzip1q_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevzip2q_f32 { vzip2q_f32(a: float32x4_t = float_input(n + 0), b: float32x4_t = float_input(n + 5)) }
        probevbicq_s8 { vbicq_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevzip1q_s8 { vzip1q_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevzip2q_s8 { vzip2q_s8(a: int8x16_t = input(n + 0), b: int8x16_t = input(n + 5)) }
        probevshlq_n_s8_1 { vshlq_n_s8::<1>(a: int8x16_t = input(n + 0)) }
        probevshlq_n_s8_7 { vshlq_n_s8::<7>(a: int8x16_t = input(n + 0)) }
        probevshrq_n_s8_1 { vshrq_n_s8::<1>(a: int8x16_t = input(n + 0)) }
        probevshrq_n_s8_7 { vshrq_n_s8::<7>(a: int8x16_t = input(n + 0)) }
        probevshrq_n_s8_8 { vshrq_n_s8::<8>(a: int8x16_t = input(n + 0)) }
        probevst1q_s8 { store vst1q_s8(a: *mut i8, 16, b: int8x16_t = input(n + 5)) }
        probevbicq_s16 { vbicq_s16(a: int16x8_t = input(n + 0), b: int16x8_t = input(n + 5)) }
        probevshlq_n_s16_1 { vshlq_n_s16::<1>(a: int16x8_t = input(n + 0)) }
        probevshlq_n_s16_15 { vshlq_n_s16::<15>(a: int16x8_t = input(n + 0)) }
        probevbicq_s32 { vbicq_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevzip1q_s32 { vzip1q_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevzip2q_s32 { vzip2q_s32(a: int32x4_t = input(n + 0), b: int32x4_t = input(n + 5)) }
        probevbicq_s64 { vbicq_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevzip1q_s64 { vzip1q_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevzip2q_s64 { vzip2q_s64(a: int64x2_t = input(n + 0), b: int64x2_t = input(n + 5)) }
        probevshlq_n_s64_1 { vshlq_n_s64::<1>(a: int64x2_t = input(n + 0)) }
        probevshlq_n_s64_63 { vshlq_n_s64::<63>(a: int64x2_t = input(n + 0)) }
        probevshrq_n_s64_1 { vshrq_n_s64::<1>(a: int64x2_t = input(n + 0)) }
        probevshrq_n_s64_63 { vshrq_n_s64::<63>(a: int64x2_t = input(n + 0)) }
        probevshrq_n_s64_64 { vshrq_n_s64::<64>(a: int64x2_t = input(n + 0)) }
        probevld1q_s64 { load vld1q_s64(a: *const i64, 16) }
        probevst1q_s64 { store vst1q_s64(a: *mut i64, 16, b: int64x2_t = input(n + 5)) }
        probevbicq_u8 { vbicq_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevzip1q_u8 { vzip1q_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevzip2q_u8 { vzip2q_u8(a: uint8x16_t = input(n + 0), b: uint8x16_t = input(n + 5)) }
        probevshlq_n_u8_1 { vshlq_n_u8::<1>(a: uint8x16_t = input(n + 0)) }
        probevshlq_n_u8_7 { vshlq_n_u8::<7>(a: uint8x16_t = input(n + 0)) }
        probevshrq_n_u8_1 { vshrq_n_u8::<1>(a: uint8x16_t = input(n + 0)) }
        probevshrq_n_u8_7 { vshrq_n_u8::<7>(a: uint8x16_t = input(n + 0)) }
        probevshrq_n_u8_8 { vshrq_n_u8::<8>(a: uint8x16_t = input(n + 0)) }
        probevbicq_u16 { vbicq_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevzip1q_u16 { vzip1q_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevzip2q_u16 { vzip2q_u16(a: uint16x8_t = input(n + 0), b: uint16x8_t = input(n + 5)) }
        probevshlq_n_u16_1 { vshlq_n_u16::<1>(a: uint16x8_t = input(n + 0)) }
        probevshlq_n_u16_15 { vshlq_n_u16::<15>(a: uint16x8_t = input(n + 0)) }
        probevshrq_n_u16_1 { vshrq_n_u16::<1>(a: uint16x8_t = input(n + 0)) }
        probevshrq_n_u16_15 { vshrq_n_u16::<15>(a: uint16x8_t = input(n + 0)) }
        probevshrq_n_u16_16 { vshrq_n_u16::<16>(a: uint16x8_t = input(n + 0)) }
        probevst1q_u16 { store vst1q_u16(a: *mut u16, 16, b: uint16x8_t = input(n + 5)) }
        probevzip1q_u32 { vzip1q_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevzip2q_u32 { vzip2q_u32(a: uint32x4_t = input(n + 0), b: uint32x4_t = input(n + 5)) }
        probevbicq_u64 { vbicq_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevzip1q_u64 { vzip1q_u64(a: uint64x2_t = input(n + 0), b: uint64x2_t = input(n + 5)) }
        probevshlq_n_u64_1 { vshlq_n_u64::<1>(a: uint64x2_t = input(n + 0)) }
        probevshlq_n_u64_63 { vshlq_n_u64::<63>(a: uint64x2_t = input(n + 0)) }
        probevshrq_n_u64_1 { vshrq_n_u64::<1>(a: uint64x2_t = input(n + 0)) }
        probevshrq_n_u64_63 { vshrq_n_u64::<63>(a: uint64x2_t = input(n + 0)) }
        probevshrq_n_u64_64 { vshrq_n_u64::<64>(a: uint64x2_t = input(n + 0)) }
        probevld1q_u64 { load vld1q_u64(a: *const u64, 16) }
        probevst1q_u64 { store vst1q_u64(a: *mut u64, 16, b: uint64x2_t = input(n + 5)) }
        probevmaxq_s32 { vmaxq_s32(a: int32x4_t = input(n), b: int32x4_t = input(n + 5)) }
    }
}

// Inside a function with their target features the safe x86 intrinsics (stdarch's) are called
// without `unsafe`, as rustc's are; the implied features count (avx2 implies avx, ssse3, sse2).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,sse4.1,sse4.2")]
fn x86_safe_in_target_feature_fn(x: i32, c: u32) -> (i64, i32, u32, i32) {
    use core::arch::x86_64::*;
    let a = _mm_set1_epi32(x);
    let b = _mm_add_epi32(a, _mm_slli_epi32::<1>(a));
    let s = _mm_shuffle_epi8(b, _mm_setzero_si128());
    let w = _mm256_add_epi32(_mm256_set1_epi32(x), _mm256_set1_epi32(1));
    (_mm_cvtsi128_si64(b), _mm_extract_epi32::<2>(s), _mm_crc32_u32(c, 1), _mm256_extract_epi32::<7>(w))
}

#[cfg(target_arch = "x86_64")]
#[test]
fn x86_safe_in_target_feature() {
    if !(is_x86_feature_detected!("avx2") && is_x86_feature_detected!("sse4.1") && is_x86_feature_detected!("sse4.2")) {
        return;
    }
    let (lo, s, crc, w) = unsafe { x86_safe_in_target_feature_fn(core::hint::black_box(3), 7) };
    let mut r = 7u32;
    for i in 0..32 {
        r ^= (1u32 >> i) & 1;
        r = (r >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(r & 1));
    }
    assert_eq!((lo, s, crc, w), (0x0000_0009_0000_0009, 0x0909_0909, r, 4), "set1/slli/add, shuffle_epi8/extract, crc32_u32, avx2 add/extract");
    println!("x86 safe in target_feature fn: ok");
}
