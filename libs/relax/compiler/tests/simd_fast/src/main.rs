use std::hint::black_box;

#[relax_api::simd(fast)]
#[inline(never)]
fn dot_f32(a: &[f32], b: &[f32], n: usize, mut acc: f32) -> f32 {
    for i in 0..n {
        acc += a[i] * b[i];
    }
    acc
}

#[relax_api::simd(fast)]
#[inline(never)]
fn dot_f64(a: &[f64], b: &[f64], n: usize, mut acc: f64) -> f64 {
    for i in 0..n {
        acc += a[i] * b[i];
    }
    acc
}

#[relax_api::simd(fast)]
#[inline(never)]
fn sum_sq_f32(a: &[f32], n: usize, mut acc: f32) -> f32 {
    for i in 0..n {
        acc += a[i] * a[i];
    }
    acc
}

#[relax_api::simd(fast)]
#[inline(never)]
fn two_sums(a: &[f32], b: &[f32], n: usize) -> (f32, f32) {
    let (mut sum, mut dot) = (1.5, -0.75);
    for i in 0..n {
        sum += a[i];
        dot -= a[i] * b[i];
    }
    (sum, dot)
}

#[relax_api::simd(fast)]
#[inline(never)]
fn fir_f32(samples: &[f32], taps: &[f32]) -> f32 {
    let mut acc = 0.125;
    for i in 0..taps.len() {
        acc += samples[i] * taps[i];
    }
    acc
}

#[relax_api::simd(fast)]
#[inline(never)]
fn fast_scalar(a: f64, b: f64, c: f64) -> f64 {
    a * b + c
}

#[relax_api::simd(fast)]
#[inline(never)]
fn reciprocal(x: f64) -> f64 {
    x / 3.0
}

#[inline(always)]
fn strict_helper(a: f64, b: f64, c: f64) -> f64 {
    a * b + c
}

#[relax_api::simd(fast)]
#[inline(never)]
fn calls_strict(a: f64, b: f64, c: f64) -> f64 {
    strict_helper(a, b, c)
}

#[inline(never)]
fn strict_ops(x: f64, y: f64, z: f64) -> [u64; 3] {
    [(x * y + z).to_bits(), (x / 3.0).to_bits(), (x * 0.0).to_bits()]
}

#[inline(never)]
fn strict_dot(a: &[f32], b: &[f32], n: usize, mut acc: f32) -> f32 {
    for i in 0..n {
        acc += a[i] * b[i];
    }
    acc
}

#[relax_api::simd(fast)]
#[inline(never)]
fn min_f32(a: &[f32], mut best: f32) -> f32 {
    for i in 0..a.len() {
        let x = a[i];
        best = if x < best { x } else { best };
    }
    best
}
#[relax_api::simd(fast)]
#[inline(never)]
fn max_f64(a: &[f64], mut best: f64) -> f64 {
    for i in 0..a.len() {
        best = best.max(a[i]);
    }
    best
}
#[relax_api::simd(fast)]
#[inline(never)]
fn minmax_f32(a: &[f32], mut lo: f32, mut hi: f32) -> (f32, f32) {
    for i in 0..a.len() {
        let x = a[i];
        lo = lo.min(x);
        hi = if hi < x { x } else { hi };
    }
    (lo, hi)
}

#[relax_api::simd(fast)]
#[inline(never)]
fn max_f32(a: &[f32], mut best: f32) -> f32 {
    for &x in a {
        best = if x > best { x } else { best };
    }
    best
}

#[relax_api::simd(fast)]
#[inline(never)]
fn min_f64(a: &[f64], mut best: f64) -> f64 {
    for &x in a {
        best = best.min(x);
    }
    best
}

#[inline(never)]
fn strict_min(a: f32, b: f32) -> f32 {
    if a < b {
        a
    } else {
        b
    }
}

#[relax_api::simd(fast)]
#[inline(never)]
fn fast_min(a: f32, b: f32) -> f32 {
    if a < b {
        a
    } else {
        b
    }
}

#[relax_api::simd(fast)]
#[inline(never)]
fn clamp_f32(src: &[f32], dst: &mut [f32], lo: f32, hi: f32) {
    for i in 0..src.len() {
        dst[i] = src[i].clamp(lo, hi);
    }
}

#[inline(never)]
fn strict_clamp(src: &[f32], dst: &mut [f32], lo: f32, hi: f32) {
    for i in 0..src.len() {
        dst[i] = src[i].clamp(lo, hi);
    }
}

#[relax_api::simd(fast)]
#[inline(never)]
fn nested_clamp_sum(src: &[f32], lo: f32, hi: f32) -> f32 {
    let mut sum = 0.0;
    for &x in src {
        sum += if x < lo { lo } else if x > hi { hi } else { x };
    }
    sum
}

const LENGTHS: &[usize] = &[0, 1, 2, 3, 4, 5, 7, 8, 15, 16, 17, 31, 33, 1025, 4097];

#[relax_api::simd(fast)]
#[inline(never)]
fn nested_value(x: f32, lo: f32, hi: f32) -> f32 {
    if x < lo { lo } else if x > hi { hi } else { x }
}

fn check_extrema() {
    let a: Vec<_> = (0..4097).map(|i| ((i * 83 + 7) % 997) as f32 - 492.5).collect();
    let d: Vec<_> = a.iter().map(|&x| x as f64).collect();
    let mut out = vec![f32::NAN; a.len() + 1];
    for &n in LENGTHS {
        for (lo, hi) in [(-5.5, 3.0), (7.0, -5.5)] {
            let mut expected = 0.0;
            for &x in &a[..n] {
                expected += if x < lo { lo } else if x > hi { hi } else { x };
            }
            assert_eq!(nested_clamp_sum(&a[..n], lo, hi), expected);
        }
        clamp_f32(&a[..n], &mut out, -5.5, 3.0);
        assert!(out[..n].iter().zip(&a).all(|(&r, &v)| r.to_bits() == v.clamp(-5.5, 3.0).to_bits()));
        assert!(out[n].is_nan());
        let (a, d) = (&a[..n], &d[..n]);
        for (low, high) in [(17.25, -3.0), (-900.0, 900.0)] {
            let (mut lo, mut hi) = (low, high);
            for &v in a {
                if v < lo {
                    lo = v;
                }
                if v > hi {
                    hi = v;
                }
            }
            assert_eq!(min_f32(a, low), lo);
            assert_eq!(max_f32(a, high), hi);
            assert_eq!(min_f64(d, low as f64), lo as f64);
            assert_eq!(max_f64(d, high as f64), hi as f64);
            assert_eq!(minmax_f32(a, low, high), (lo, hi));
        }
    }
    let nan = f32::from_bits(0x7fc0_0123);
    let inputs = [nan, -0.0, 0.0, f32::NEG_INFINITY, f32::INFINITY, -1.0, 1.0, nan, -0.0];
    for (lo, hi) in [(-0.0, 1.0), (1.0, -1.0), (nan, 1.0), (-1.0, nan)] {
        for &x in &inputs {
            let expected = if x < lo { lo } else if x > hi { hi } else { x };
            assert_eq!(nested_value(black_box(x), lo, hi).to_bits(), expected.to_bits());
        }
    }
    for clamp in [strict_clamp, clamp_f32] {
        for (lo, hi) in [(-0.0, 1.0), (-1.0, 0.0)] {
            clamp(&inputs, &mut out, lo, hi);
            for (i, &x) in inputs.iter().enumerate() {
                let expected = if x < lo { lo } else if x > hi { hi } else { x };
                assert_eq!(out[i].to_bits(), expected.to_bits());
            }
        }
    }
    for (a, b, want) in [(0.0, -0.0, -0.0), (-0.0, 0.0, 0.0), (nan, 1.0, 1.0), (1.0, nan, nan)] {
        assert_eq!(strict_min(black_box(a), black_box(b)).to_bits(), want.to_bits());
    }
    assert_eq!(fast_min(black_box(-1.0), 7.0), -1.0);
    let d = [f64::NAN, -3.0, f64::NAN, 4.0, -1.0, 2.0, f64::NAN, 1.0, 0.0];
    assert_eq!(min_f64(&d, black_box(f64::NAN)), -3.0);
    assert_eq!(max_f64(&d, black_box(-10.0)), 4.0);
}

fn check_results() -> u64 {
    check_extrema();
    let mut strict_bits = 0u64;
    let a: Vec<_> = (0..4097).map(|i| (i % 23 + 1) as f32 / 27.0).collect();
    let b: Vec<_> = (0..4097).map(|i| (i % 37 + 1) as f32 / 31.0).collect();
    let x: Vec<_> = a.iter().map(|&x| f64::from(x)).collect();
    let y: Vec<_> = b.iter().map(|&x| f64::from(x)).collect();
    let taps = [0.125, 0.75, -0.2, 0.5, 0.25, 0.4, 0.1, 0.375];
    for &n in LENGTHS {
        let mut d = 0.75f32;
        let mut dd = 0.75f64;
        let mut sq = -0.25;
        let (mut sum, mut neg) = (1.5, -0.75);
        for i in 0..n {
            let p = black_box(a[i] * b[i]);
            d += p;
            dd += black_box(x[i] * y[i]);
            sq += black_box(a[i] * a[i]);
            sum += a[i];
            neg -= p;
        }
        let near = |v: f32, r: f32| (v - r).abs() <= 1e-4 * r.abs();
        let dot_bits = strict_dot(&a, &b, n, 0.75).to_bits();
        assert_eq!(dot_bits, d.to_bits());
        strict_bits = strict_bits.rotate_left(11) ^ u64::from(dot_bits);
        assert!(near(dot_f32(&a, &b, n, 0.75), d));
        assert!((dot_f64(&x, &y, n, 0.75) - dd).abs() <= 1e-11 * dd.abs());
        assert!(near(sum_sq_f32(&a, n, -0.25), sq));
        let (s, t) = two_sums(&a, &b, n);
        assert!(near(s, sum) && near(t, neg));
    }
    let expect = (0..8).fold(0.125f32, |s, i| s + black_box(a[i] * taps[i]));
    assert!((fir_f32(&a, &taps) - expect).abs() <= 1e-4 * expect.abs());
    let (u, v) = (1.0 + f64::EPSILON, 1.0 - f64::EPSILON);
    assert_eq!(calls_strict(black_box(u), v, -1.0).to_bits(), 0);
    assert!(fast_scalar(u, v, -1.0).abs() <= f64::EPSILON);
    assert!((reciprocal(black_box(7.0)) - 7.0 / 3.0).abs() <= 1e-15);
    for x in [-0.0, 0.0, 1.0, u, f64::NAN, f64::INFINITY] {
        // A folded invalid operation can choose a different NaN sign than
        // the target instruction. Both sides here measure runtime arithmetic.
        let x = black_box(x);
        let separate = black_box(x * v) - 1.0;
        let bits = strict_ops(x, v, -1.0);
        assert_eq!(bits, [separate.to_bits(), (x / 3.0).to_bits(), (x * black_box(0.0)).to_bits()]);
        for word in bits {
            strict_bits = strict_bits.rotate_left(11) ^ word;
        }
    }
    strict_bits
}

fn main() {
    println!("| strict {:016x}", check_results());
}

#[test]
fn strict_and_opted_in_results() {
    check_results();
    let a = [1.0; 17];
    clamp_f32(&[], &mut [], 1.0, -1.0);
    for (lo, hi) in [(1.0, -1.0), (f32::NAN, 1.0), (-1.0, f32::NAN)] {
        assert!(std::panic::catch_unwind(|| clamp_f32(&a, &mut [0.0; 17], lo, hi)).is_err());
    }
    assert!(std::panic::catch_unwind(|| dot_f32(&a, &a[..16], 17, 0.0)).is_err());
}
