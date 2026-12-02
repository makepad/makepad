// Differential fixture. The lane reductions keep each scalar update in source order.
use std::hint::black_box;

#[inline(never)]
fn dot_plain(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        for l in 0..8 {
            acc[l] += x[l] * y[l];
        }
    }
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]))
}

// Select a float at the boundary, so each promoted accumulator stays a
// float. The caller checks the returned bits for every possible lane.
macro_rules! doubles {
    ($name:ident, $n:expr, $($lane:expr),+) => {
        #[inline(never)]
        fn $name(a: &[f64], b: &[f64], seed: f64, lane: usize) -> f64 {
            let mut sums = [seed; $n];
            for (x, y) in a.chunks_exact($n).zip(b.chunks_exact($n)) {
                for i in 0..$n { sums[i] -= x[i] * y[i]; }
            }
            match lane { $($lane => sums[$lane],)+ _ => seed }
        }
    };
}
doubles!(doubles_two, 2, 0, 1);
doubles!(doubles_four, 4, 0, 1, 2, 3);

#[inline(never)]
fn mul_add_map(out: &mut [f32], a: &[f32], b: &[f32], c: &[f32]) {
    for i in 0..out.len() { out[i] = a[i].mul_add(b[i], c[i]); }
}

#[inline(never)]
fn muladd_plain(out: &mut [f32], a: &[f32], k: f32) {
    for (o, &v) in out.iter_mut().zip(a) { *o += v * k; }
}

// The standalone test harness has only std. The warmed package run supplies
// relax-api and exercises this same recurrence with the fast reduction hint.
#[cfg_attr(all(relax, not(test)), relax_api::simd(fast))]
#[inline(never)]
fn fused_dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s = 3.0f32;
    for i in 0..a.len() { s = a[i].mul_add(b[i], s); }
    s
}

#[inline(never)]
fn dot_i32(a: &[i32], b: &[i32], mut s: i32) -> i32 {
    for i in 0..a.len() { s = s.wrapping_add(a[i].wrapping_mul(b[i])); }
    s
}

macro_rules! reduce {
    ($name:ident, $ty:ty, $operation:expr) => {
        #[inline(never)]
        fn $name(a: &[$ty], mut s: $ty) -> $ty {
            for &x in a { s = ($operation)(s, x); }
            s
        }
    };
}
reduce!(add_i32, i32, i32::wrapping_add);
reduce!(add_u32, u32, u32::wrapping_add);
reduce!(sub_i32, i32, i32::wrapping_sub);
reduce!(xor_u32, u32, |a, b| a ^ b);
reduce!(or_u32, u32, |a, b| a | b);
reduce!(and_u32, u32, |a, b| a & b);
reduce!(sub_u64, u64, u64::wrapping_sub);
reduce!(xor_i64, i64, |a, b| a ^ b);

#[test]
fn ieee_lanes_and_fused_rounding() {
    // An unfused multiply rounds the first product to one, losing its residual.
    let x = f32::from_bits(0x3f800001);
    let y = f32::from_bits(0x3f7ffffe);
    let a = [x, -0.0, f32::from_bits(1), f32::from_bits(0x7fc01234),
             f32::MAX, 1.0, -2.5, x].repeat(4);
    let b = [y, 2.0, 1.0, 1.0, 2.0, -3.0, 4.0, y].repeat(4);
    let c = [-1.0, -0.0, 0.0, 0.0, 1.0, 4.0, -1.0, -1.0].repeat(4);
    for (src, dst) in [(0, 32), (32, 0), (15, 17), (32, 17), (32, 32)] {
        let mut out = [-1.0; 34];
        muladd_plain(&mut out[1..1 + dst], &a[..src], black_box(y));
        for (i, &v) in out.iter().enumerate() {
            let expected = if i > 0 && i <= src.min(dst) { -1.0 + black_box(a[i - 1] * y) } else { -1.0 };
            assert_eq!(v.to_bits(), expected.to_bits());
        }
    }
    for n in [0, 3, 8, 19, 32] {
        let mut out = [13.0; 34];
        mul_add_map(&mut out[1..1 + n], black_box(&a), &b, &c);
        for i in 0..n {
            assert_eq!(out[1 + i].to_bits(), black_box(a[i]).mul_add(b[i], c[i]).to_bits());
        }
        assert_eq!((out[0], out[n + 1]), (13.0, 13.0));
        let mut sums = [0.0f32; 8];
        for i in 0..(n / 8 * 8) { sums[i % 8] += black_box(a[i] * b[i]); }
        let expected = ((sums[0] + sums[4]) + (sums[1] + sums[5])) + ((sums[2] + sums[6]) + (sums[3] + sums[7]));
        assert_eq!(dot_plain(&a[..n], &b).to_bits(), expected.to_bits());
    }
    let a = [-0.0, f64::from_bits(1), f64::from_bits(0x7ff8000000000123), 1.25].repeat(5);
    let b = [1.0; 20];
    let init = [black_box(-0.0); 4];
    for n in [0, 1, 3, 4, 7, 17, 20] {
        let mut two = [init[0], init[1]];
        let mut four = init;
        for i in 0..n / 2 * 2 { two[i % 2] = black_box(two[i % 2]) - black_box(a[i] * b[i]); }
        for i in 0..n / 4 * 4 { four[i % 4] = black_box(four[i % 4]) - black_box(a[i] * b[i]); }
        for (i, &v) in two.iter().enumerate() {
            assert_eq!(doubles_two(&a[..n], &b, init[0], i).to_bits(), v.to_bits());
        }
        for (i, &v) in four.iter().enumerate() {
            assert_eq!(doubles_four(&a[..n], &b, init[0], i).to_bits(), v.to_bits());
        }
    }
    let exact = [1.0, -3.0, 2.0, 5.0].repeat(8);
    assert_eq!(fused_dot(&exact, &exact), 315.0);
}

#[test]
fn integer_seeds_and_tails() {
    let a: Vec<u32> = (0..1024).map(|i| (i as u32).wrapping_mul(0x9e3779b9) ^ 0x80000000).collect();
    let b: Vec<i32> = a.iter().map(|&i| i as i32).collect();
    let c: Vec<i32> = a.iter().map(|&i| !i as i32).collect();
    let d: Vec<u64> = a.iter().map(|&i| (u64::from(i) << 32) | u64::from(!i)).collect();
    let e: Vec<i64> = d.iter().map(|&i| i as i64).collect();
    for n in [0, 1, 3, 4, 7, 15, 17, 1024] {
        let (mut add, mut sub, mut xor, mut or, mut and, mut dot) = (u32::MAX, 0x80000000u32, 3u32, 4u32, u32::MAX, i32::MIN);
        let (mut sub64, mut xor64) = (0xdeadbeef00000001u64, i64::MIN);
        for i in 0..n {
            let x = black_box(a[i]);
            add = add.wrapping_add(x);
            sub = sub.wrapping_sub(x);
            xor ^= x;
            or |= x;
            and &= x;
            dot = dot.wrapping_add(black_box(b[i].wrapping_mul(c[i])));
            sub64 = sub64.wrapping_sub(black_box(d[i]));
            xor64 ^= black_box(e[i]);
        }
        assert_eq!(add_i32(&b[..n], -1), add as i32);
        assert_eq!(add_u32(&a[..n], u32::MAX), add);
        assert_eq!(sub_i32(&b[..n], i32::MIN), sub as i32);
        assert_eq!(xor_u32(&a[..n], 3), xor);
        assert_eq!(or_u32(&a[..n], 4), or);
        assert_eq!(and_u32(&a[..n], u32::MAX), and);
        assert_eq!(dot_i32(&b[..n], &c, i32::MIN), dot);
        assert_eq!(sub_u64(&d[..n], 0xdeadbeef00000001), sub64);
        assert_eq!(xor_i64(&e[..n], i64::MIN), xor64);
    }
    let fixed = [0x80000003u32; 17];
    assert_eq!(and_u32(black_box(&fixed), 0x80000005), 0x80000001);
    assert_eq!(or_u32(black_box(&fixed), 4), 0x80000007);
    // Reassociation would hide the overflow at the second element.
    let mut cancellation = [0i32; 17];
    cancellation[..3].copy_from_slice(&[i32::MAX, 1, -1]);
    assert_eq!(black_box(&cancellation).iter().copied().try_fold(0i32, i32::checked_add), None);
}
