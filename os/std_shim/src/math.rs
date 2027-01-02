//! The libm functions the image's code calls: `log`, `log2`, `exp2`, `sincos`, `sin`, `cos`,
//! `tan`, `asin`, `atan2`, `exp`, `hypot`, `log10`, `pow`, and in single precision `sinf`,
//! `sincosf`, `tanf`, `acosf`, `atan2f`, `expf`, `hypotf`, `logf`, `powf`.
//!
//! Each is argument reduction plus a short series in double precision, good to within a few
//! units in the last place; `log2` of a power of two and `exp2` of a whole number are exact.
//! The single-precision ones compute in double precision and round once: within a unit in
//! the last place of the exact result over the whole single-precision range. `sinf` and
//! `sincosf` reduce arguments from 2^20 pi/2 on by Payne-Hanek against 256 bits of 2/pi.
//! `sincos` reduces by a three-part pi/2, which holds its accuracy up to about 1e9 and
//! loses it gradually beyond.
//!
//! A test build keeps their Rust names, so the host's libm stays the tests' reference.

use core::f64::consts::{LN_2, LOG2_E};

/// `x = m * 2^e` with `m` in [1/sqrt 2, sqrt 2), for a positive finite `x`.
fn split(x: f64) -> (f64, i32) {
    let mut bits = x.to_bits();
    let mut exponent = 0i32;
    if bits >> 52 == 0 {
        // Subnormal: bring the top bit up first.
        bits = (x * 18014398509481984.0).to_bits(); // 2^54
        exponent = -54;
    }
    exponent += ((bits >> 52) & 0x7FF) as i32 - 1023;
    let mut mantissa = f64::from_bits((bits & 0x000F_FFFF_FFFF_FFFF) | 0x3FF0_0000_0000_0000);
    if mantissa >= core::f64::consts::SQRT_2 {
        mantissa *= 0.5;
        exponent += 1;
    }
    (mantissa, exponent)
}

/// ln(m) for m in [1/sqrt 2, sqrt 2): 2 atanh(s) with s = (m - 1) / (m + 1), |s| < 0.1716.
fn ln_mantissa(m: f64) -> f64 {
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    // s^2 < 0.0295: the term in s^27 is below 1e-22.
    let mut sum = 1.0 / 27.0;
    let mut k = 25.0;
    while k >= 1.0 {
        sum = sum * s2 + 1.0 / k;
        k -= 2.0;
    }
    2.0 * s * sum
}

/// The special cases of a logarithm; `None` for a positive finite argument.
fn log_special(x: f64) -> Option<f64> {
    if x.is_nan() || x == f64::INFINITY {
        Some(x)
    } else if x == 0.0 {
        Some(f64::NEG_INFINITY)
    } else if x < 0.0 {
        Some(f64::NAN)
    } else {
        None
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log(x: f64) -> f64 {
    if let Some(special) = log_special(x) {
        return special;
    }
    // ln 2 in two parts: the first has zeros in its low bits, so `e * LN2_HI` is exact.
    const LN2_HI: f64 = 6.93147180369123816490e-01;
    const LN2_LO: f64 = 1.90821492927058770002e-10;
    let (m, e) = split(x);
    let e = f64::from(e);
    e * LN2_HI + (ln_mantissa(m) + e * LN2_LO)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log2(x: f64) -> f64 {
    if let Some(special) = log_special(x) {
        return special;
    }
    let (m, e) = split(x);
    f64::from(e) + ln_mantissa(m) * LOG2_E
}

/// `x * 2^n`, through subnormals and to infinity without a double rounding in between.
fn scale(x: f64, n: i32) -> f64 {
    let power = |n: i32| f64::from_bits(((n + 1023) as u64) << 52);
    if n > 1023 {
        x * power(1023) * power((n - 1023).min(1023))
    } else if n < -1022 {
        x * power(-969) * power((n + 969).max(-1022)) // 2^-969 keeps 53 bits until the last step
    } else {
        x * power(n)
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn exp2(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x >= 1024.0 {
        return f64::INFINITY;
    }
    if x <= -1075.0 {
        return 0.0;
    }
    // x = n + r with |r| <= 1/2; 2^r = e^(r ln 2), |r ln 2| < 0.347.
    let n = (x + if x < 0.0 { -0.5 } else { 0.5 }) as i32;
    let t = (x - f64::from(n)) * LN_2;
    // t^15 / 15! is below 1e-19.
    let mut sum = 1.0;
    let mut k = 14.0;
    while k >= 1.0 {
        sum = 1.0 + sum * t / k;
        k -= 1.0;
    }
    scale(sum, n)
}

/// sin and cos of `r` in [-pi/4, pi/4].
fn sin_cos_small(r: f64) -> (f64, f64) {
    let r2 = r * r;
    // r^2 < 0.617: the terms in r^19 and r^20 are below 1e-19.
    let mut sin = 1.0;
    let mut k = 17.0;
    while k >= 3.0 {
        sin = 1.0 - sin * r2 / (k * (k - 1.0));
        k -= 2.0;
    }
    let mut cos = 1.0;
    let mut k = 18.0;
    while k >= 2.0 {
        cos = 1.0 - cos * r2 / (k * (k - 1.0));
        k -= 2.0;
    }
    (r * sin, cos)
}

/// sin and cos of `n pi/2 + r` from sin and cos of `r`.
fn quadrant(n: u32, (s, c): (f64, f64)) -> (f64, f64) {
    match n & 3 {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

/// 2/pi to 256 bits after the binary point, most significant word first.
const TWO_OVER_PI_BITS: [u64; 4] = [
    0xA2F9_836E_4E44_1529,
    0xFC27_57D1_F534_DDC0,
    0xDB62_9599_3C43_9041,
    0xFE51_63AB_DEBB_C561,
];

/// Bit `j` of 2/pi scaled by 2^256: bit 255 is the first after the binary point; bits
/// outside 0..256 read as 0.
fn two_over_pi_bit(j: i32) -> u128 {
    if !(0..256).contains(&j) {
        return 0;
    }
    u128::from((TWO_OVER_PI_BITS[3 - (j / 64) as usize] >> (j % 64)) & 1)
}

/// Payne-Hanek reduction of a finite `x` with |x| >= 2^20 pi/2: `(n mod 4, r)` with
/// `x = n pi/2 + r` modulo 2 pi and |r| <= pi/4.
///
/// |x| = m 2^e with a 24-bit integer m, and x 2/pi = m T 2^(e - 256) for T = 2/pi 2^256.
/// The window W is the 128 bits of 2/pi weighing 2^-(e-1) .. 2^-(e+126): the bits above it
/// only add whole multiples of 4 quadrants, and so does the carry `wrapping_mul` drops. In
/// `P = m W` the quadrant is `P >> 126` and the rest is the fraction of a quarter turn; the
/// bits of 2/pi past the window add less than 2^-102 of a quarter turn.
fn rem_pio2_f32_large(x: f32) -> (u32, f64) {
    const FRAC: u32 = 126;
    let bits = x.to_bits();
    let m = u128::from((bits & 0x7F_FFFF) | 0x80_0000);
    let e = ((bits >> 23) & 0xFF) as i32 - 150;
    // The weight 2^-k is bit 256 - k of T.
    let top = 256 - (e - 1);
    let mut window = 0u128;
    for j in (top - 127..=top).rev() {
        window = (window << 1) | two_over_pi_bit(j);
    }
    let p = m.wrapping_mul(window);
    let mut n = (p >> FRAC) as u32 & 3;
    let mut f = p & ((1u128 << FRAC) - 1);
    // A fraction of a half turn or more rounds n up and leaves r negative.
    let above_half = f >> (FRAC - 1) != 0;
    if above_half {
        n = (n + 1) & 3;
        f = (1u128 << FRAC) - f;
    }
    // The top 64 significant bits of f, scaled to quarter turns, then to radians.
    let mut r = if f == 0 {
        0.0
    } else {
        let lz = f.leading_zeros() as i32;
        let top64 = ((f << lz) >> 64) as u64;
        let power = f64::from_bits(((64 - lz - FRAC as i32 + 1023) as u64) << 52);
        top64 as f64 * power * core::f64::consts::FRAC_PI_2
    };
    if above_half {
        r = -r;
    }
    if x < 0.0 {
        ((4 - n) & 3, -r)
    } else {
        (n, r)
    }
}

/// sin and cos of a single-precision argument, in double precision.
fn sin_cos_f32(x: f32) -> (f64, f64) {
    if x.is_finite() && f64::from(x.abs()) >= 1_048_576.0 * core::f64::consts::FRAC_PI_2 {
        let (n, r) = rem_pio2_f32_large(x);
        quadrant(n, sin_cos_small(r))
    } else {
        sin_cos(f64::from(x))
    }
}

fn sin_cos(x: f64) -> (f64, f64) {
    if !x.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    // pi/2 in three parts of 33 bits each: n times a part is exact while n is below 2^20.
    const PIO2_1: f64 = 1.57079632673412561417e+00;
    const PIO2_2: f64 = 6.07710050630396597660e-11;
    const PIO2_3: f64 = 2.02226624871116645580e-21;
    const TWO_OVER_PI: f64 = 6.36619772367581382433e-01;
    let turns = (x * TWO_OVER_PI + if x < 0.0 { -0.5 } else { 0.5 }) as i64;
    let n = turns as f64;
    let r = ((x - n * PIO2_1) - n * PIO2_2) - n * PIO2_3;
    quadrant((turns & 3) as u32, sin_cos_small(r))
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn sincos(x: f64, sin: *mut f64, cos: *mut f64) {
    let (s, c) = sin_cos(x);
    sin.write(s);
    cos.write(c);
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn sincosf(x: f32, sin: *mut f32, cos: *mut f32) {
    let (s, c) = sin_cos_f32(x);
    sin.write(s as f32);
    cos.write(c as f32);
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn sinf(x: f32) -> f32 {
    sin_cos_f32(x).0 as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn cosf(x: f32) -> f32 {
    sin_cos_f32(x).1 as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn logf(x: f32) -> f32 {
    log(f64::from(x)) as f32
}

/// `x^y` with C's special cases, as `2^(y log2|x|)` in double precision: the exponent's error
/// is below 1e-13 over the whole single-precision range, far inside half a unit of the result.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn powf(x: f32, y: f32) -> f32 {
    // Anything to the power 0 is 1, and 1 to any power is 1, NaN included.
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if x.is_nan() || y.is_nan() {
        return f32::NAN;
    }
    // Whether y is a whole number, and an odd one (from 2^24 on every f32 is even).
    let (whole, odd) = if y.abs() < 16_777_216.0 {
        let i = y as i64;
        (i as f32 == y, i & 1 != 0)
    } else {
        (true, false)
    };
    // The sign of the result: negative only for a negative base (-0 too) and an odd power.
    let negative = x.is_sign_negative() && whole && odd && !y.is_infinite();
    let signed = |v: f32| if negative { -v } else { v };
    let mag = x.abs();
    if mag == 0.0 {
        return signed(if y < 0.0 { f32::INFINITY } else { 0.0 });
    }
    if y.is_infinite() {
        // -1 to an infinite power is 1; otherwise the magnitude alone decides.
        return if mag == 1.0 {
            1.0
        } else if (mag > 1.0) == (y > 0.0) {
            f32::INFINITY
        } else {
            0.0
        };
    }
    if mag.is_infinite() {
        return signed(if y < 0.0 { 0.0 } else { f32::INFINITY });
    }
    if x < 0.0 && !whole {
        return f32::NAN;
    }
    signed(exp2(f64::from(y) * log2(f64::from(mag))) as f32)
}

// ---------------------------------------------------------------------------------------------
// The double-precision functions below carry their leading terms as double-doubles: a value
// held as the unevaluated sum `hi + lo`. Their one rounding to double at the end is most of
// their error, which stays within a unit in the last place.
// ---------------------------------------------------------------------------------------------

/// A double-double `hi + lo`.
type Dd = (f64, f64);

/// `a + b = s + e` exactly.
fn two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    let v = s - a;
    (s, (a - (s - v)) + (b - v))
}

/// `a + b = s + e` exactly, for |a| >= |b|.
fn fast_two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    (s, b - (s - a))
}

/// `a = hi + lo`, each half with 26 significant bits (Veltkamp), for |a| below 2^995.
fn halves(a: f64) -> Dd {
    let c = 134_217_729.0 * a; // 2^27 + 1
    let hi = c - (c - a);
    (hi, a - hi)
}

/// `a * b = p + e` exactly (Dekker's product: no FMA in the image), while nothing overflows
/// or underflows.
fn two_prod(a: f64, b: f64) -> Dd {
    let p = a * b;
    let (ah, al) = halves(a);
    let (bh, bl) = halves(b);
    (p, ((ah * bh - p) + ah * bl + al * bh) + al * bl)
}

fn dd_add((ah, al): Dd, (bh, bl): Dd) -> Dd {
    let (s, e) = two_sum(ah, bh);
    two_sum(s, e + (al + bl))
}

fn dd_neg((h, l): Dd) -> Dd {
    (-h, -l)
}

fn dd_mul((ah, al): Dd, (bh, bl): Dd) -> Dd {
    let (p, e) = two_prod(ah, bh);
    fast_two_sum(p, e + (ah * bl + al * bh))
}

fn dd_div((ah, al): Dd, (bh, bl): Dd) -> Dd {
    let q = ah / bh;
    let (p, e) = two_prod(q, bh);
    // ah - p is exact: q bh is within a rounding of ah.
    fast_two_sum(q, (((ah - p) - e) + al - q * bl) / bh)
}

/// pi, pi/2 and pi/4 as double-doubles.
const PI: Dd = (3.141592653589793, 1.2246467991473532e-16);
const PIO2: Dd = (1.5707963267948966, 6.123233995736766e-17);
const PIO4: Dd = (0.7853981633974483, 3.061616997868383e-17);
/// 3 pi/4 rounded.
const THREE_PIO4: f64 = 2.356194490192345;
/// ln 2 in two parts: the first has 32 significant bits, so `n * LN2_HI` is exact for |n| < 2^21.
const LN2_HI: f64 = 6.93147180369123816490e-01;
const LN2_LO: f64 = 1.90821492927058770002e-10;
/// 1 / ln 10 as a double-double.
const INV_LN10: Dd = (0.4342944819032518, 1.098319650216765e-17);

/// The binary exponent of a positive finite `x`: x = m 2^e with m in [1, 2).
fn exponent_of(x: f64) -> i32 {
    let biased = ((x.to_bits() >> 52) & 0x7FF) as i32;
    if biased == 0 {
        exponent_of(x * 18014398509481984.0) - 54 // 2^54: a subnormal
    } else {
        biased - 1023
    }
}

/// The square root of a non-negative finite `x`, correctly rounded (the image has no sqrt
/// instruction it may count on): the integer root of the significand, widened by 60 bits.
fn sqrt(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    let mut e = exponent_of(x);
    // x = m 2^(e - 52) with m a 53-bit integer.
    let mut m = scale(x, 52 - e) as u64;
    e -= 52;
    if e & 1 != 0 {
        m <<= 1;
        e -= 1;
    }
    // sqrt(m 2^60) has 57 bits: 53 kept, 4 and the remainder decide the rounding.
    let wide = u128::from(m) << 60;
    let root = wide.isqrt();
    let exact = root * root == wide;
    let kept = (root >> 4) as u64;
    let rest = (root & 0xF) as u64;
    let up = rest > 8 || (rest == 8 && (!exact || kept & 1 != 0));
    scale((kept + u64::from(up)) as f64, e / 2 - 26)
}

// The series coefficients, each the correctly rounded value of its exact rational.

/// (-1)^k / (2k+1)! for k = 1..=10: sin r = r + r^3 (SIN_C[0] + r^2 SIN_C[1] + ...).
const SIN_C: [f64; 10] = [
    -0.16666666666666666, 0.008333333333333333, -0.0001984126984126984,
    2.7557319223985893e-06, -2.505210838544172e-08, 1.6059043836821613e-10,
    -7.647163731819816e-13, 2.8114572543455206e-15, -8.22063524662433e-18,
    1.9572941063391263e-20,
];
/// (-1)^k / (2k)! for k = 2..=10: cos r = 1 - r^2/2 + r^4 (COS_C[0] + r^2 COS_C[1] + ...).
const COS_C: [f64; 9] = [
    0.041666666666666664, -0.001388888888888889, 2.48015873015873e-05,
    -2.755731922398589e-07, 2.08767569878681e-09, -1.1470745597729725e-11,
    4.779477332387385e-14, -1.5619206968586225e-16, 4.110317623312165e-19,
];
/// 1 / k! for k = 2..=17: e^r = 1 + r + r^2 (EXP_C[0] + r EXP_C[1] + ...).
const EXP_C: [f64; 16] = [
    0.5, 0.16666666666666666, 0.041666666666666664,
    0.008333333333333333, 0.001388888888888889, 0.0001984126984126984,
    2.48015873015873e-05, 2.7557319223985893e-06, 2.755731922398589e-07,
    2.505210838544172e-08, 2.08767569878681e-09, 1.6059043836821613e-10,
    1.1470745597729725e-11, 7.647163731819816e-13, 4.779477332387385e-14,
    2.8114572543455206e-15,
];
/// (2k)! / (4^k k!^2 (2k+1)) for k = 1..=26: asin s = s + s^3 (ASIN_C[0] + s^2 ASIN_C[1] + ...).
const ASIN_C: [f64; 26] = [
    0.16666666666666666, 0.075, 0.044642857142857144,
    0.030381944444444444, 0.022372159090909092, 0.017352764423076924,
    0.01396484375, 0.011551800896139705, 0.009761609529194078,
    0.008390335809616815, 0.0073125258735988454, 0.006447210311889649,
    0.005740037670841924, 0.005153309682319905, 0.004660143486915096,
    0.004240907093679363, 0.003880964558837669, 0.0035692053938259347,
    0.003297059503473485, 0.0030578216492580306, 0.002846178401108942,
    0.00265787063820729, 0.0024894486782468836, 0.002338091892111975,
    0.0022014739737101384, 0.0020776610325181676,
];
/// (-1)^k / (2k+1) for k = 1..=22: atan t = t + t^3 (ATAN_C[0] + t^2 ATAN_C[1] + ...).
const ATAN_C: [f64; 22] = [
    -0.3333333333333333, 0.2, -0.14285714285714285,
    0.1111111111111111, -0.09090909090909091, 0.07692307692307693,
    -0.06666666666666667, 0.058823529411764705, -0.05263157894736842,
    0.047619047619047616, -0.043478260869565216, 0.04,
    -0.037037037037037035, 0.034482758620689655, -0.03225806451612903,
    0.030303030303030304, -0.02857142857142857, 0.02702702702702703,
    -0.02564102564102564, 0.024390243902439025, -0.023255813953488372,
    0.022222222222222223,
];
/// 1 / (2k+1) for k = 4..=14, the tail of atanh s / s past its first three terms, which
/// `ln_dd` keeps as double-doubles.
const ATANH_C: [f64; 11] = [
    0.1111111111111111, 0.09090909090909091, 0.07692307692307693,
    0.06666666666666667, 0.058823529411764705, 0.05263157894736842,
    0.047619047619047616, 0.043478260869565216, 0.04,
    0.037037037037037035, 0.034482758620689655,
];
const THIRD: Dd = (0.3333333333333333, 1.850371707708594e-17);
const FIFTH: Dd = (0.2, -1.1102230246251566e-17);
const SEVENTH: Dd = (0.14285714285714285, 7.93016446160826e-18);

/// `c[0] + z c[1] + z^2 c[2] + ...`
fn horner(z: f64, c: &[f64]) -> f64 {
    c.iter().rev().fold(0.0, |sum, &k| sum * z + k)
}

/// 2/pi to 1280 bits after the binary point, most significant word first: enough for the
/// largest double's quarter turns and 190 bits of their fraction.
const TWO_OVER_PI_WORDS: [u64; 20] = [
    0xA2F9_836E_4E44_1529, 0xFC27_57D1_F534_DDC0, 0xDB62_9599_3C43_9041, 0xFE51_63AB_DEBB_C561,
    0xB724_6E3A_424D_D2E0, 0x0649_2EEA_09D1_921C, 0xFE1D_EB1C_B129_A73E, 0xE882_35F5_2EBB_4484,
    0xE99C_7026_B45F_7E41, 0x3991_D639_8353_39F4, 0x9C84_5F8B_BDF9_283B, 0x1FF8_97FF_DE05_980F,
    0xEF2F_118B_5A0A_6D1F, 0x6D36_7ECF_27CB_09B7, 0x4F46_3F66_9E5F_EA2D, 0x7527_BAC7_EBE5_F17B,
    0x3D07_39F7_8A52_92EA, 0x6BFB_5FB1_1F8D_5D08, 0x5603_3046_FC7B_6BAB, 0xF0CF_BC20_9AF4_361D,
];

/// The 64 bits of 2/pi weighing 2^-j down to 2^-(j+63); the bits at and above the binary
/// point (j <= 0) are 0.
fn two_over_pi_bits(j: i32) -> u64 {
    let word = |i: i32| if (0..20).contains(&i) { TWO_OVER_PI_WORDS[i as usize] } else { 0 };
    let start = j - 1; // bits after bit 1, the first after the point
    if start < 0 {
        if start <= -64 { 0 } else { word(0) >> -start }
    } else if start % 64 == 0 {
        word(start / 64)
    } else {
        (word(start / 64) << (start % 64)) | (word(start / 64 + 1) >> (64 - start % 64))
    }
}

/// Payne-Hanek reduction of a finite `x`: `(n mod 4, r)` with x = n pi/2 + r modulo 2 pi,
/// |r| <= pi/4, r a double-double.
///
/// |x| = m 2^e with a 53-bit integer m. The bits of 2/pi weighing 2^-(e-1) and above only
/// add whole multiples of 4 quarter turns, so the window W of the 192 bits from 2^-(e-1) on
/// gives x 2/pi mod 4 = (m W mod 2^192) 2^-190: the quadrant in the top 2 bits, 190 bits of
/// fraction below them. The bits of 2/pi past the window add less than 2^-137 of a quarter
/// turn, far below the smallest |r| of any double (about 2^-61).
fn rem_pio2(x: f64) -> (u32, Dd) {
    if x.abs() <= PIO4.0 {
        return (0, (x, 0.0));
    }
    let bits = x.to_bits();
    let m = u128::from((bits & 0x000F_FFFF_FFFF_FFFF) | 0x0010_0000_0000_0000);
    let e = ((bits >> 52) & 0x7FF) as i32 - 1075;
    let w = [two_over_pi_bits(e - 1), two_over_pi_bits(e + 63), two_over_pi_bits(e + 127)];
    // m W mod 2^192, three words from the low one up.
    let p2 = m * u128::from(w[2]);
    let p1 = m * u128::from(w[1]) + (p2 >> 64);
    let p0 = (m * u128::from(w[0]) + (p1 >> 64)) as u64;
    let mut n = (p0 >> 62) as u32;
    // The top 128 bits of the fraction, in units of 2^-128 quarter turns.
    let mut f = (u128::from(p0 & ((1 << 62) - 1)) << 66) | (u128::from(p1 as u64) << 2) | (p2 as u64 >> 62) as u128;
    // A fraction of a half turn or more rounds n up and leaves r negative.
    let above_half = f >> 127 != 0;
    if above_half {
        n = (n + 1) & 3;
        f = f.wrapping_neg();
    }
    let mut r = if f == 0 {
        (0.0, 0.0)
    } else {
        // f 2^-128 as a double-double: the top 53 bits exactly, the next 64 rounded.
        let lz = f.leading_zeros() as i32;
        let g = f << lz;
        let hi = scale((g >> 75) as u64 as f64, -53 - lz);
        let lo = scale(((g << 53) >> 64) as u64 as f64, -117 - lz);
        dd_mul(fast_two_sum(hi, lo), PIO2)
    };
    if above_half {
        r = dd_neg(r);
    }
    if x < 0.0 {
        ((4 - n) & 3, dd_neg(r))
    } else {
        (n, r)
    }
}

/// sin and cos of a double-double `r`, |r| <= pi/4 (and a rounding), as double-doubles.
fn sin_cos_dd((rh, rl): Dd) -> (Dd, Dd) {
    let (z, z_lo) = two_prod(rh, rh);
    // sin(rh + rl) = sin rh + rl cos rh, and cos rh = 1 - z/2 to the precision rl needs.
    let sine = fast_two_sum(rh, rh * z * horner(z, &SIN_C) + rl * (1.0 - 0.5 * z));
    // cos(rh + rl) = cos rh - rl sin rh; 1 - z/2 is carried exactly as w + its rounding.
    let half = 0.5 * z;
    let w = 1.0 - half;
    let rounding = (1.0 - w) - half;
    let cos_tail = z * z * horner(z, &COS_C);
    let cosine = fast_two_sum(w, rounding + (cos_tail - 0.5 * z_lo - rh * rl));
    (sine, cosine)
}

/// sin and cos of `x` as double-doubles; NaN for a NaN or an infinity.
fn sin_cos_full(x: f64) -> (Dd, Dd) {
    if !x.is_finite() {
        return ((f64::NAN, 0.0), (f64::NAN, 0.0));
    }
    let (n, r) = rem_pio2(x);
    let (s, c) = sin_cos_dd(r);
    match n {
        0 => (s, c),
        1 => (c, dd_neg(s)),
        2 => (dd_neg(s), dd_neg(c)),
        _ => (dd_neg(c), s),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn sin(x: f64) -> f64 {
    if x == 0.0 {
        return x; // keeps the sign of zero
    }
    let (sine, _) = sin_cos_full(x);
    sine.0
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn cos(x: f64) -> f64 {
    let (_, cosine) = sin_cos_full(x);
    cosine.0
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn tan(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    let (s, c) = sin_cos_full(x);
    dd_div(s, c).0
}

/// tan in double precision, rounded once to single: within a unit in the last place.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn tanf(x: f32) -> f32 {
    tan(f64::from(x)) as f32
}

/// `(d, n)` with e^(xh + xl) = (1 + d) 2^n for |xh| <= 746: n = round(xh / ln 2), and
/// d = e^r - 1 as a double-double for r = xh + xl - n ln 2, |r| <= 0.35. No 1 is ever added
/// and taken off again, so d keeps its relative precision down to the smallest r.
fn expm1_reduced((xh, xl): Dd) -> (Dd, i32) {
    let n = (xh * LOG2_E + if xh < 0.0 { -0.5 } else { 0.5 }) as i32;
    let nf = f64::from(n);
    // xh - n LN2_HI is exact: n LN2_HI is, and it lies within a factor 2 of xh.
    let (rh, r_lo) = two_sum(xh - nf * LN2_HI, -nf * LN2_LO);
    let rl = r_lo + xl;
    // e^(rh + rl) = e^rh (1 + rl) with e^rh = 1 + rh + tail; the term in rh^18 is below 2^-64.
    let tail = rh * rh * horner(rh, &EXP_C);
    // `pow` can bring an xl that leaves |rl| > |rh|.
    (two_sum(rh, tail + rl * (1.0 + rh + tail)), n)
}

/// e^x 2^k for |x| <= 746. Overflows to infinity and rounds through the subnormals to 0.
fn exp_dd(x: Dd, k: i32) -> f64 {
    let ((dh, dl), n) = expm1_reduced(x);
    let (one, rounding) = fast_two_sum(1.0, dh);
    scale(one + (rounding + dl), n + k)
}

/// e^x - 1 = m 2^n for -40 <= x <= 746, m a double-double.
fn expm1_dd(x: f64) -> (Dd, i32) {
    let (d, n) = expm1_reduced((x, 0.0));
    // (1 + d) 2^n - 1 = ((1 - 2^-n) + d) 2^n
    if n == 0 { (d, 0) } else { (dd_add(two_sum(1.0, -scale(1.0, -n)), d), n) }
}

/// e^a - 1 as a double-double for 0 <= a <= 2 COSH_IS_EXP.
fn expm1_small(a: f64) -> Dd {
    let ((h, l), n) = expm1_dd(a);
    (scale(h, n), scale(l, n))
}

/// From here on e^-a is below 2^-63 of e^a: sinh and cosh are e^a / 2, and tanh is 1.
const COSH_IS_EXP: f64 = 22.0;
/// 2^-28: below it the cubic terms of sinh and tanh are under 2^-57 of the argument.
const SINH_IS_X: f64 = 3.725290298461914e-09;

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn exp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 710.0 {
        return f64::INFINITY;
    }
    if x < -746.0 {
        return 0.0;
    }
    exp_dd((x, 0.0), 0)
}

/// e^x in double precision, rounded once to single: within a unit in the last place.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn expf(x: f32) -> f32 {
    exp(f64::from(x)) as f32
}

/// 2^x in double precision, rounded once to single.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn exp2f(x: f32) -> f32 {
    exp2(f64::from(x)) as f32
}

/// ln x as a double-double for a positive finite double-double `x`, to about 2^-70 of itself:
/// what `pow` needs for results up to 2^1024.
///
/// x = m 2^e with m in [1/sqrt 2, sqrt 2), ln m = 2 atanh s with s = (m - 1) / (m + 1),
/// |s| < 0.1716: 2 s (1 + s^2/3 + s^4/5 + ...), the first three terms of the series carried
/// as double-doubles.
fn ln_dd((xh, xl): Dd) -> Dd {
    let (m, e) = split(xh);
    let ml = scale(xl, -e);
    // m - 1 is exact: m lies within a factor 2 of 1.
    let s = dd_div(two_sum(m - 1.0, ml), dd_add((m, ml), (1.0, 0.0)));
    let s2 = dd_mul(s, s);
    let rest = horner(s2.0, &ATANH_C);
    let sum = dd_add(SEVENTH, dd_mul(s2, (rest, 0.0)));
    let sum = dd_add(FIFTH, dd_mul(s2, sum));
    let sum = dd_add(THIRD, dd_mul(s2, sum));
    let (lh, ll) = dd_mul(s, dd_add((1.0, 0.0), dd_mul(s2, sum)));
    // e LN2_HI is exact; e LN2_LO is good to 2^-75.
    let ef = f64::from(e);
    dd_add((ef * LN2_HI, ef * LN2_LO), (2.0 * lh, 2.0 * ll))
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log10(x: f64) -> f64 {
    if let Some(special) = log_special(x) {
        return special;
    }
    let (lh, ll) = ln_dd((x, 0.0));
    let (p, p_lo) = two_prod(lh, INV_LN10.0);
    p + (p_lo + (lh * INV_LN10.1 + ll * INV_LN10.0))
}

/// `x^y` with C's special cases, as e^(y ln|x|) with the exponent a double-double.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn pow(x: f64, y: f64) -> f64 {
    // Anything to the power 0 is 1, and 1 to any power is 1, NaN included.
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    // Whether y is a whole number, and an odd one (from 2^53 on every double is even).
    let (whole, odd) = if y.abs() < 9007199254740992.0 {
        let i = y as i64;
        (i as f64 == y, i & 1 != 0)
    } else {
        (true, false)
    };
    // The sign of the result: negative only for a negative base (-0 too) and an odd power.
    let negative = x.is_sign_negative() && whole && odd;
    let signed = |v: f64| if negative { -v } else { v };
    let mag = x.abs();
    if mag == 0.0 {
        return signed(if y < 0.0 { f64::INFINITY } else { 0.0 });
    }
    if y.is_infinite() {
        // -1 to an infinite power is 1; otherwise the magnitude alone decides.
        return if mag == 1.0 {
            1.0
        } else if (mag > 1.0) == (y > 0.0) {
            f64::INFINITY
        } else {
            0.0
        };
    }
    if mag.is_infinite() {
        return signed(if y < 0.0 { 0.0 } else { f64::INFINITY });
    }
    if x < 0.0 && !whole {
        return f64::NAN;
    }
    if mag == 1.0 {
        return signed(1.0);
    }
    // |ln|x|| >= 2^-53 here, so beyond 2^64 every |y ln|x|| is past the range of doubles.
    if y.abs() > 18446744073709551616.0 {
        return if (mag > 1.0) == (y > 0.0) { f64::INFINITY } else { 0.0 };
    }
    let (lh, ll) = ln_dd((mag, 0.0));
    let (eh, e_lo) = two_prod(y, lh);
    if eh > 710.0 {
        return signed(f64::INFINITY);
    }
    if eh < -746.0 {
        return signed(0.0);
    }
    signed(exp_dd(fast_two_sum(eh, e_lo + y * ll), 0))
}

/// asin of a double-double `s`, |s| <= 1/2, as a double-double.
fn asin_dd((sh, sl): Dd) -> Dd {
    // asin'(s) = 1 / sqrt(1 - s^2) = 1 + s^2/2 to the precision sl needs; s^2 <= 1/4, and
    // the term in s^55 is below 2^-61 of s.
    let z = sh * sh;
    fast_two_sum(sh, sh * z * horner(z, &ASIN_C) + sl * (1.0 + 0.5 * z))
}

/// asin of |x| <= 1, as a double-double: the series up to 1/2, and from there
/// pi/2 - 2 asin(sqrt((1 - |x|) / 2)).
fn asin_abs(a: f64) -> Dd {
    if a <= 0.5 {
        return asin_dd((a, 0.0));
    }
    if a == 1.0 {
        return PIO2;
    }
    let z = 0.5 * (1.0 - a); // exact
    let s = sqrt(z);
    // s + c = sqrt z to twice the precision.
    let (ss, ss_lo) = two_prod(s, s);
    let c = ((z - ss) - ss_lo) / (s + s);
    let (h, l) = asin_dd((s, c));
    dd_add(PIO2, (-2.0 * h, -2.0 * l))
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn asin(x: f64) -> f64 {
    let a = x.abs();
    if !(a <= 1.0) {
        return f64::NAN; // NaN, or |x| > 1
    }
    if a == 0.0 {
        return x;
    }
    let (h, l) = asin_abs(a);
    let r = h + l;
    if x < 0.0 { -r } else { r }
}

/// acos in double precision, rounded once to single: within a unit in the last place.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn acosf(x: f32) -> f32 {
    let x = f64::from(x);
    let a = x.abs();
    if !(a <= 1.0) {
        return f32::NAN;
    }
    // acos x = pi/2 - asin x; past |x| = 1/2 from the half-angle: 2 asin(sqrt((1 - |x|) / 2)).
    let r = if a <= 0.5 {
        let (h, l) = asin_dd((x, 0.0));
        dd_add(PIO2, (-h, -l))
    } else {
        let (h, l) = asin_dd((sqrt(0.5 * (1.0 - a)), 0.0));
        if x > 0.0 { (2.0 * h, 2.0 * l) } else { dd_add(PI, (-2.0 * h, -2.0 * l)) }
    };
    (r.0 + r.1) as f32
}

/// atan of a double-double `t`, |t| <= sqrt 2 - 1, as a double-double.
fn atan_series((th, tl): Dd) -> Dd {
    // atan'(t) = 1 / (1 + t^2); t^2 <= 0.1716, and the term in t^47 is below 2^-58 of t.
    let z = th * th;
    fast_two_sum(th, th * z * horner(z, &ATAN_C) + tl / (1.0 + z))
}

/// atan(num / den) for 0 < num <= den, both finite, as a double-double in [0, pi/4].
fn atan_ratio(num: f64, den: f64) -> Dd {
    let shift = exponent_of(den);
    if shift - exponent_of(num) > 60 {
        // atan q = q (1 - q^2/3 + ...), and q^2 < 2^-118.
        return (num / den, 0.0);
    }
    // Both scaled exactly to den in [1, 2): the quotient's remainder neither overflows nor
    // underflows.
    let q = dd_div((scale(num, -shift), 0.0), (scale(den, -shift), 0.0));
    if q.0 <= 0.41421356237309503 {
        atan_series(q)
    } else {
        // atan q = pi/4 + atan((q - 1) / (q + 1)), the argument in (-0.1716, 0].
        let t = dd_div(dd_add(q, (-1.0, 0.0)), dd_add(q, (1.0, 0.0)));
        dd_add(PIO4, atan_series(t))
    }
}

/// atan2 with C's special cases: the angle of (x, y) in [-pi, pi], its sign y's.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let signed = |v: f64| if y.is_sign_negative() { -v } else { v };
    let left = x.is_sign_negative();
    let (ax, ay) = (x.abs(), y.abs());
    if ay == 0.0 {
        return signed(if left { PI.0 } else { 0.0 });
    }
    if ax == 0.0 || (ay.is_infinite() && ax.is_finite()) {
        return signed(PIO2.0);
    }
    if ax.is_infinite() {
        return signed(match (ay.is_infinite(), left) {
            (true, true) => THREE_PIO4,
            (true, false) => PIO4.0,
            (false, true) => PI.0,
            (false, false) => 0.0,
        });
    }
    let mut angle = if ay > ax { dd_add(PIO2, dd_neg(atan_ratio(ax, ay))) } else { atan_ratio(ay, ax) };
    if left {
        angle = dd_add(PI, dd_neg(angle));
    }
    signed(angle.0 + angle.1)
}

/// atan2 in double precision, rounded once to single: within a unit in the last place.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn atan2f(y: f32, x: f32) -> f32 {
    atan2(f64::from(y), f64::from(x)) as f32
}

/// sqrt(x^2 + y^2) without overflow or underflow on the way: infinity if either is infinite
/// (a NaN in the other too), else NaN for a NaN.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn hypot(x: f64, y: f64) -> f64 {
    let (a, b) = (x.abs(), y.abs());
    if a.is_infinite() || b.is_infinite() {
        return f64::INFINITY;
    }
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    let (a, b) = if a < b { (b, a) } else { (a, b) };
    if b == 0.0 {
        return a;
    }
    let shift = exponent_of(a);
    if shift - exponent_of(b) > 60 {
        return a; // b^2 / a^2 < 2^-118
    }
    // a scaled exactly into [1, 2), b with it: their squares carried exactly.
    let (a, b) = (scale(a, -shift), scale(b, -shift));
    let (sh, sl) = dd_add(two_prod(a, a), two_prod(b, b));
    let root = sqrt(sh);
    let (rr, rr_lo) = two_prod(root, root);
    scale(root + (((sh - rr) - rr_lo) + sl) / (2.0 * root), shift)
}

/// hypot in double precision, rounded once to single: within a unit in the last place.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn hypotf(x: f32, y: f32) -> f32 {
    hypot(f64::from(x), f64::from(y)) as f32
}

/// Round a positive integer scaled by 2^-shift to nearest, ties to even.
fn round_fused(value: u128, shift: i32) -> u64 {
    if shift <= 0 {
        return (value << -shift) as u64;
    }
    if shift >= 128 {
        return u64::from(shift == 128 && value > (1 << 127));
    }
    let kept = (value >> shift) as u64;
    let half = 1u128 << (shift - 1);
    let discarded = value & ((half - 1) | half);
    kept + u64::from(discarded > half || (discarded == half && kept & 1 != 0))
}

/// IEEE binary interchange bits of a*b+c, rounded once. The exact product is at most
/// 106 bits. Align both terms at bit 126, leaving one carry bit above and at least 21
/// spare bits below. Alignment that loses bits implies exponents differ by at least 22:
/// cancellation can then lose at most one leading bit, so a sticky bit suffices.
fn fused_bits(a: u64, b: u64, c: u64, fraction: u32, exp_bits: u32) -> u64 {
    let one = 1u64 << fraction;
    let exp_mask = (1u64 << exp_bits) - 1;
    let bias = (exp_mask >> 1) as i32;
    let inf = exp_mask << fraction;
    let sign = (exp_mask + 1) << fraction;
    let prod_sign = (a ^ b) & sign;
    let c_sign = c & sign;
    let (a, b, c) = (a & !sign, b & !sign, c & !sign);
    for magnitude in [a, b, c] {
        if magnitude > inf {
            return magnitude | (one >> 1); // quiet NaN
        }
    }
    if a == inf || b == inf {
        if a == 0 || b == 0 || (c == inf && c_sign != prod_sign) {
            return inf | (one >> 1);
        }
        return prod_sign | inf;
    }
    if c == inf || a == 0 || b == 0 {
        // Opposite signed zeros add to positive zero in round-to-nearest.
        return if c == 0 { prod_sign & c_sign } else { c_sign | c };
    }

    // Unsigned significand and exponent of its least significant bit.
    let unpack = |bits: u64| {
        let exponent = (bits >> fraction) as i32;
        let significand = bits & (one - 1);
        (u128::from(if exponent == 0 { significand } else { one | significand }),
            exponent.max(1) - bias - fraction as i32)
    };
    let (ma, ea) = unpack(a);
    let (mb, eb) = unpack(b);
    let (mc, ec) = unpack(c);
    let product = ma * mb;
    let product_top = ea + eb + product.ilog2() as i32;
    let c_top = if mc == 0 { product_top } else { ec + mc.ilog2() as i32 };
    let top = product_top.max(c_top);
    let align = |mantissa: u128, exponent: i32| {
        let shift = 126 + exponent - top;
        if shift >= 0 {
            mantissa << shift
        } else if shift <= -128 {
            u128::from(mantissa != 0)
        } else {
            let high = mantissa >> -shift;
            high | u128::from((high << -shift) != mantissa)
        }
    };
    let p = align(product, ea + eb);
    let q = if mc == 0 { 0 } else { align(mc, ec) };
    let (magnitude, result_sign) = if prod_sign == c_sign {
        (p + q, prod_sign)
    } else if p == q {
        return 0;
    } else if p > q {
        (p - q, prod_sign)
    } else {
        (q - p, c_sign)
    };
    let unit_exp = top - 126;
    let result_exp = unit_exp + magnitude.ilog2() as i32;
    let lsb = result_exp.max(1 - bias) - fraction as i32;
    let rounded = round_fused(magnitude, lsb - unit_exp);
    // Adding the whole significand supplies the implicit leading bit, including
    // a rounding carry into the next exponent or from subnormal into normal.
    let exponent = (lsb + fraction as i32 + bias - 1) as u64;
    let bits = if exponent >= exp_mask { inf } else { ((exponent << fraction) + rounded).min(inf) };
    result_sign | bits
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fma(a: f64, b: f64, c: f64) -> f64 {
    f64::from_bits(fused_bits(a.to_bits(), b.to_bits(), c.to_bits(), 52, 11))
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fmaf(a: f32, b: f32, c: f32) -> f32 {
    f32::from_bits(fused_bits(a.to_bits().into(), b.to_bits().into(), c.to_bits().into(), 23, 8) as u32)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn acos(x: f64) -> f64 {
    let a = x.abs();
    if !(a <= 1.0) {
        return f64::NAN;
    }
    let r = if a <= 0.5 {
        let (h, l) = asin_dd((x, 0.0));
        dd_add(PIO2, (-h, -l))
    } else {
        let (h, l) = asin_dd((sqrt(0.5 * (1.0 - a)), 0.0));
        if x > 0.0 { (2.0 * h, 2.0 * l) } else { dd_add(PI, (-2.0 * h, -2.0 * l)) }
    };
    r.0 + r.1
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn asinf(x: f32) -> f32 {
    asin(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn atan(x: f64) -> f64 {
    atan2(x, 1.0)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn atanf(x: f32) -> f32 {
    atan2(f64::from(x), 1.0) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn expm1(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY || x == 0.0 {
        return x;
    }
    if x == f64::NEG_INFINITY {
        return -1.0;
    }
    if x > 710.0 {
        return f64::INFINITY;
    }
    if x < -40.0 {
        return -1.0; // e^-40 is below 2^-57
    }
    let ((h, l), n) = expm1_dd(x);
    scale(h + l, n)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn expm1f(x: f32) -> f32 {
    expm1(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log1p(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY || x == 0.0 {
        return x;
    }
    if x < -1.0 {
        return f64::NAN;
    }
    if x == -1.0 {
        return f64::NEG_INFINITY;
    }
    if x.abs() < 5.551115123125783e-17 {
        return x; // below 2^-54 the square is under half a unit
    }
    // two_sum keeps every bit of 1 + x.
    let (h, l) = ln_dd(two_sum(1.0, x));
    h + l
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log1pf(x: f32) -> f32 {
    log1p(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log2f(x: f32) -> f32 {
    log2(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn log10f(x: f32) -> f32 {
    log10(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn sinh(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    let mag = if a < SINH_IS_X {
        a
    } else if a > 711.0 {
        f64::INFINITY
    } else if a >= COSH_IS_EXP {
        exp_dd((a, 0.0), -1)
    } else {
        // t = e^a - 1: 2 sinh a = t + t / (1 + t)
        let t = expm1_small(a);
        let (h, l) = dd_add(t, dd_div(t, dd_add((1.0, 0.0), t)));
        0.5 * (h + l)
    };
    if x.is_sign_negative() { -mag } else { mag }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn sinhf(x: f32) -> f32 {
    sinh(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn cosh(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = x.abs();
    if !a.is_finite() {
        return f64::INFINITY;
    }
    if a > 711.0 {
        f64::INFINITY
    } else if a >= COSH_IS_EXP {
        exp_dd((a, 0.0), -1)
    } else {
        let e = dd_add((1.0, 0.0), expm1_small(a));
        let (h, l) = dd_add(e, dd_div((1.0, 0.0), e));
        0.5 * (h + l)
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn coshf(x: f32) -> f32 {
    cosh(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn tanh(x: f64) -> f64 {
    if x.is_nan() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    let mag = if a < SINH_IS_X {
        a
    } else if a >= COSH_IS_EXP {
        1.0
    } else {
        // t = e^2a - 1: tanh a = t / (2 + t)
        let t = expm1_small(2.0 * a);
        let (h, l) = dd_div(t, dd_add((2.0, 0.0), t));
        h + l
    };
    if x.is_sign_negative() { -mag } else { mag }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn tanhf(x: f32) -> f32 {
    tanh(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn asinh(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    let mag = if a < 1e-4 {
        let a2 = a * a;
        a * (1.0 - a2 * (1.0 / 6.0 - a2 * (3.0 / 40.0)))
    } else if a > 1e8 {
        log(a) + LN_2
    } else {
        log1p(a + (a * a) / (1.0 + hypot(1.0, a)))
    };
    if x.is_sign_negative() { -mag } else { mag }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn asinhf(x: f32) -> f32 {
    asinh(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn acosh(x: f64) -> f64 {
    if x.is_nan() || x < 1.0 {
        return f64::NAN;
    }
    if x == f64::INFINITY {
        return f64::INFINITY;
    }
    if x > 1e8 {
        log(x) + LN_2
    } else {
        let t = x - 1.0;
        log1p(t + sqrt(t * (x + 1.0)))
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn acoshf(x: f32) -> f32 {
    acosh(f64::from(x)) as f32
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn cbrtf(x: f32) -> f32 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let a = f64::from(x).abs();
    let mut y = exp(log(a) / 3.0);
    // Two Newton steps in f64 converge well past 24-bit f32 mantissa precision.
    for _ in 0..2 {
        y -= (y * y * y - a) / (3.0 * y * y);
    }
    let r = y as f32;
    if x.is_sign_negative() { -r } else { r }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn round(x: f64) -> f64 {
    const TWO_52: f64 = 4503599627370496.0;
    if !x.is_finite() {
        return x;
    }
    let a = x.abs();
    if a >= TWO_52 || a == 0.0 {
        return x;
    }
    let mut i = a as u64;
    if a - (i as f64) >= 0.5 {
        i += 1;
    }
    f64::from_bits((i as f64).to_bits() | (x.to_bits() & (1u64 << 63)))
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn roundf(x: f32) -> f32 {
    const TWO_23: f32 = 8388608.0;
    if !x.is_finite() {
        return x;
    }
    let a = x.abs();
    if a >= TWO_23 || a == 0.0 {
        return x;
    }
    let mut i = a as u32;
    if a - (i as f32) >= 0.5 {
        i += 1;
    }
    f32::from_bits((i as f32).to_bits() | (x.to_bits() & (1u32 << 31)))
}

/// Bit-exact IEEE-754 binary remainder (`fmod` / `fmodf`).
fn fmod_bits(x: u64, y: u64, frac: u32, exp_bits: u32) -> u64 {
    let sign_bit = 1u64 << (frac + exp_bits);
    let exp_mask = (1u64 << exp_bits) - 1;
    let frac_mask = (1u64 << frac) - 1;
    let sign = x & sign_bit;
    let mut ax = x & !sign_bit;
    let mut ay = y & !sign_bit;
    let ex = (ax >> frac) & exp_mask;
    let ey = (ay >> frac) & exp_mask;
    if ex == exp_mask || ey == exp_mask && (ay & frac_mask) != 0 || ay == 0 {
        return (exp_mask << frac) | (1u64 << (frac - 1)); // quiet NaN
    }
    if ax <= ay {
        return if ax == ay { sign } else { x };
    }
    // Unpack significands with explicit leading 1 for normals, normalize subnormals.
    let unpack = |bits: u64| -> (u64, i32) {
        let e = (bits >> frac) as i32;
        if e == 0 {
            let m = bits & frac_mask;
            let shift = (m.leading_zeros() as i32) - (63 - frac as i32);
            (m << shift, 1 - shift)
        } else {
            ((1u64 << frac) | (bits & frac_mask), e)
        }
    };
    let (mut mx, mut ix) = unpack(ax);
    let (my, iy) = unpack(ay);
    let mut n = ix - iy;
    while n > 0 {
        if mx >= my {
            mx -= my;
            if mx == 0 {
                return sign;
            }
        }
        mx <<= 1;
        n -= 1;
    }
    if mx >= my {
        mx -= my;
        if mx == 0 {
            return sign;
        }
    }
    ix = iy;
    while mx < (1u64 << frac) {
        mx <<= 1;
        ix -= 1;
    }
    let out = if ix > 0 {
        ((ix as u64) << frac) | (mx & frac_mask)
    } else {
        mx >> (1 - ix)
    };
    let _ = (&mut ax, &mut ay);
    sign | out
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fmod(x: f64, y: f64) -> f64 {
    f64::from_bits(fmod_bits(x.to_bits(), y.to_bits(), 52, 11))
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fmodf(x: f32, y: f32) -> f32 {
    f32::from_bits(fmod_bits(x.to_bits().into(), y.to_bits().into(), 23, 8) as u32)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fdim(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        f64::NAN
    } else if x > y {
        x - y
    } else {
        0.0
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fdimf(x: f32, y: f32) -> f32 {
    if x.is_nan() || y.is_nan() {
        f32::NAN
    } else if x > y {
        x - y
    } else {
        0.0
    }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;

    /// Distance in units in the last place between two finite floats of the same sign
    /// class (0 and -0 are one apart, as are the floats either side of 0).
    fn ulps(a: f32, b: f32) -> u32 {
        let key = |v: f32| {
            let bits = v.to_bits() as i32;
            if bits < 0 { i32::MIN - bits } else { bits }
        };
        key(a).abs_diff(key(b))
    }

    #[test]
    fn sinf_huge_arguments_match_host_within_one_ulp() {
        let mut xs = vec![1e17f32, 1e18, 1e22, f32::MAX];
        xs.extend((20..=127).map(|k| 2f32.powi(k)));
        // A spread of mantissas over every exponent the large reduction covers.
        let mut seed = 0x1234_5678u32;
        for exponent in 147u32..=254 {
            for _ in 0..64 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                xs.push(f32::from_bits(exponent << 23 | seed >> 9));
            }
        }
        for x in xs.iter().flat_map(|&x| [x, -x]) {
            let want_sin = f64::from(x).sin() as f32;
            let want_cos = f64::from(x).cos() as f32;
            let got_sin = sinf(x);
            let (mut s, mut c) = (0.0f32, 0.0f32);
            // SAFETY: both pointers are to live locals.
            unsafe { sincosf(x, &mut s, &mut c) };
            assert!(got_sin.abs() <= 1.0 && s.abs() <= 1.0 && c.abs() <= 1.0, "sin/cos of {x:e} past 1");
            assert!(ulps(got_sin, want_sin) <= 1, "sinf({x:e}) = {got_sin:e}, host {want_sin:e}");
            assert!(ulps(s, want_sin) <= 1, "sincosf({x:e}).sin = {s:e}, host {want_sin:e}");
            assert!(ulps(c, want_cos) <= 1, "sincosf({x:e}).cos = {c:e}, host {want_cos:e}");
        }
        // The small path still meets the large one at the threshold.
        let edge = (1_048_576.0 * core::f64::consts::FRAC_PI_2) as f32;
        for x in [f32::from_bits(edge.to_bits() - 1), edge, f32::from_bits(edge.to_bits() + 1)] {
            assert!(ulps(sinf(x), f64::from(x).sin() as f32) <= 1, "sinf({x:e}) at the threshold");
        }
    }

    /// The same distance for doubles.
    fn ulps64(a: f64, b: f64) -> u64 {
        let key = |v: f64| {
            let bits = v.to_bits() as i64;
            if bits < 0 { i64::MIN - bits } else { bits }
        };
        key(a).abs_diff(key(b))
    }

    /// The same value: both NaN, or the same bits (the sign of a zero included).
    fn same64(a: f64, b: f64) -> bool {
        (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
    }

    fn same32(a: f32, b: f32) -> bool {
        (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
    }

    #[test]
    fn fused_operations_round_once_like_host() {
        let check64 = |a: f64, b: f64, c: f64| {
            assert!(same64(fma(a, b, c), a.mul_add(b, c)), "fma({a:e}, {b:e}, {c:e})");
        };
        let check32 = |a: f32, b: f32, c: f32| {
            assert!(same32(fmaf(a, b, c), a.mul_add(b, c)), "fmaf({a:e}, {b:e}, {c:e})");
        };
        macro_rules! edges {
            ($f:ident, $check:ident) => {{
                let tiny = $f::from_bits(1);
                let eps = $f::EPSILON;
                let values = [0.0, -0.0, 0.5, 1.0, -1.0, 1.0 + eps, 1.0 - eps,
                    tiny, -tiny, $f::MIN_POSITIVE, $f::MAX, $f::INFINITY, $f::NEG_INFINITY, $f::NAN];
                for a in values { for b in values { for c in values { $check(a, b, c); } } }
                $check($f::MAX, 2.0, -$f::MAX);
                $check(1.0 + eps, 1.0 - eps, -1.0);
                $check(3.0 * tiny, 0.5, 0.0);
                $check(1.0 + eps, 1.5, -tiny);
                $check(1.0 + eps, 1.5, tiny);
            }};
        }
        edges!(f64, check64);
        edges!(f32, check32);
        let mut args = Args(0xc9a8_3b16_3e01_4a47);
        for _ in 0..10_000 {
            let [a, b, c] = [args.bits(), args.bits(), args.bits()];
            let [x, y, z] = [a, b, c].map(f64::from_bits);
            check64(x, y, z);
            check64(x, y, -(x * y));
            let [x, y, z] = [a, b, c].map(|w| f32::from_bits(w as u32));
            check32(x, y, z);
            check32(x, y, -(x * y));
        }
    }

    /// A fixed stream of test arguments (xorshift64*).
    struct Args(u64);

    impl Args {
        fn bits(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        /// Uniform in [lo, hi).
        fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
            lo + (hi - lo) * ((self.bits() >> 11) as f64 / 9007199254740992.0)
        }

        /// A random significand and sign with a binary exponent in `exponents`: every scale
        /// alike, subnormals included below -1022.
        fn scaled(&mut self, exponents: core::ops::RangeInclusive<i32>) -> f64 {
            let span = (exponents.end() - exponents.start() + 1) as u64;
            let e = exponents.start() + (self.bits() % span) as i32;
            let m = f64::from_bits(0x3FF0_0000_0000_0000 | (self.bits() >> 12));
            let v = scale(m, e);
            if self.bits() & 1 != 0 { -v } else { v }
        }
    }

    const SAMPLES: usize = 3000;

    /// The four functions a double-precision libm call should never miss by more than 2 ulps
    /// of: random arguments over every scale, the ranges' edges, and the arguments that
    /// cancel most (multiples of pi/2, ln 2 thresholds, 1 for asin, pole of tan).
    #[test]
    fn libm_f64_functions_match_host_within_two_ulps() {
        let mut args = Args(0x9E37_79B9_7F4A_7C15);
        let check1 = |name: &str, got: f64, want: f64, x: f64| {
            assert!(same64(got, want) || ulps64(got, want) <= 2, "{name}({x:e}) = {got:e}, host {want:e}");
        };
        let check2 = |name: &str, got: f64, want: f64, y: f64, x: f64| {
            assert!(same64(got, want) || ulps64(got, want) <= 2, "{name}({y:e}, {x:e}) = {got:e}, host {want:e}");
        };

        // sin, cos, tan: small, medium and every exponent; multiples of pi/2 and their
        // neighbours; the double closest to a multiple of pi/2 there is.
        let mut xs: Vec<f64> = (0..SAMPLES).map(|_| args.uniform(-10.0, 10.0)).collect();
        xs.extend((0..SAMPLES).map(|_| args.scaled(-30..=1023)));
        for k in 1..400 {
            let near = k as f64 * core::f64::consts::FRAC_PI_2;
            for d in -2i64..=2 {
                xs.push(f64::from_bits((near.to_bits() as i64 + d) as u64));
            }
        }
        xs.extend([6381956970095103.0 * 2f64.powi(797), 1e22, f64::MAX, f64::MIN_POSITIVE, 5e-324, 1e-300]);
        for x in xs.iter().flat_map(|&x| [x, -x]) {
            check1("sin", sin(x), x.sin(), x);
            check1("cos", cos(x), x.cos(), x);
            check1("tan", tan(x), x.tan(), x);
        }

        // asin: the whole domain, and close to 1/2 and 1 where the half-angle form takes over.
        let mut xs: Vec<f64> = (0..SAMPLES).map(|_| args.uniform(-1.0, 1.0)).collect();
        xs.extend((0..SAMPLES).map(|_| args.scaled(-1074..=-1)));
        for k in 1..=53 {
            xs.extend([1.0 - 2f64.powi(-k), 0.5 + 2f64.powi(-k - 1), 0.5 - 2f64.powi(-k - 1)]);
        }
        for x in xs.iter().flat_map(|&x| [x, -x]) {
            check1("asin", asin(x), x.asin(), x);
        }

        // exp: the whole range, both thresholds and the start of the subnormals.
        let mut xs: Vec<f64> = (0..SAMPLES).map(|_| args.uniform(-746.0, 710.0)).collect();
        xs.extend((0..SAMPLES).map(|_| args.scaled(-60..=9)));
        for edge in [709.782712893384, -708.3964185322641, -745.1332191019411, -745.1332191019412] {
            let bits = f64::to_bits(edge) as i64;
            xs.extend((-3..=3).map(|d| f64::from_bits((bits + d) as u64)));
        }
        for x in xs {
            check1("exp", exp(x), x.exp(), x);
        }

        // log10 over every positive double scale; powers of ten are exact.
        let xs: Vec<f64> = (0..SAMPLES).map(|_| args.scaled(-1074..=1023).abs()).collect();
        for x in xs {
            check1("log10", log10(x), x.log10(), x);
        }
        let mut power = 1.0;
        for k in 0..=22 {
            assert_eq!(log10(power), f64::from(k), "log10(1e{k})");
            power *= 10.0;
        }

        // atan2 in every quadrant and over every scale ratio; hypot the same, out to
        // overflow and down into the subnormals.
        for _ in 0..SAMPLES {
            let (y, x) = (args.uniform(-4.0, 4.0), args.uniform(-4.0, 4.0));
            check2("atan2", atan2(y, x), y.atan2(x), y, x);
            let (y, x) = (args.scaled(-1074..=1023), args.scaled(-1074..=1023));
            check2("atan2", atan2(y, x), y.atan2(x), y, x);
            check2("hypot", hypot(y, x), y.hypot(x), y, x);
            let (y, x) = (args.scaled(-40..=40), args.scaled(-40..=40));
            check2("atan2", atan2(y, x), y.atan2(x), y, x);
            check2("hypot", hypot(y, x), y.hypot(x), y, x);
            let (y, x) = (args.scaled(1000..=1023), args.scaled(1000..=1023));
            check2("hypot", hypot(y, x), y.hypot(x), y, x);
            let (y, x) = (args.scaled(-1074..=-1000), args.scaled(-1074..=-1000));
            check2("hypot", hypot(y, x), y.hypot(x), y, x);
        }

        // pow: ordinary bases and powers, bases near 1 to large powers, negative bases to
        // whole powers, results out to overflow and into the subnormals.
        for _ in 0..SAMPLES {
            let (x, y) = (args.scaled(-20..=20).abs(), args.uniform(-40.0, 40.0));
            check2("pow", pow(x, y), x.powf(y), x, y);
            let (x, y) = (1.0 + args.uniform(-1e-6, 1e-6), args.uniform(-1e8, 1e8));
            check2("pow", pow(x, y), x.powf(y), x, y);
            let (x, y) = (-args.uniform(0.0, 100.0), args.uniform(-150.0, 150.0).round());
            check2("pow", pow(x, y), x.powf(y), x, y);
            let x = args.uniform(1.5, 3.0);
            let y = args.uniform(-1075.0, 1024.0) / x.log2();
            check2("pow", pow(x, y), x.powf(y), x, y);
        }
        for (x, y) in [(2.0, 1023.0), (2.0, -1074.0), (10.0, 308.0), (10.0, -323.0), (-2.0, -1073.0), (1.0000001, 1e10)] {
            check2("pow", pow(x, y), x.powf(y), x, y);
        }
    }

    /// The single-precision ones round a double-precision result once: within 1 ulp.
    #[test]
    fn libm_f32_functions_match_host_within_one_ulp() {
        let mut args = Args(0xD1B5_4A32_D192_ED03);
        let check = |name: &str, got: f32, want: f32, x: f32| {
            assert!(same32(got, want) || ulps(got, want) <= 1, "{name}({x:e}) = {got:e}, host {want:e}");
        };
        for _ in 0..SAMPLES {
            let x = args.uniform(-1.0, 1.0) as f32;
            check("acosf", acosf(x), x.acos(), x);
            let x = args.scaled(-149..=127) as f32;
            check("tanf", tanf(x), x.tan(), x);
            let x = args.uniform(-12.0, 12.0) as f32;
            check("tanf", tanf(x), x.tan(), x);
            let x = args.uniform(-104.0, 89.0) as f32;
            check("expf", expf(x), x.exp(), x);
            let (y, x) = (args.scaled(-149..=127) as f32, args.scaled(-149..=127) as f32);
            assert!(same32(atan2f(y, x), y.atan2(x)) || ulps(atan2f(y, x), y.atan2(x)) <= 1, "atan2f({y:e}, {x:e})");
            assert!(same32(hypotf(x, y), x.hypot(y)) || ulps(hypotf(x, y), x.hypot(y)) <= 1, "hypotf({x:e}, {y:e})");
            let (y, x) = (args.scaled(110..=127) as f32, args.scaled(110..=127) as f32);
            assert!(same32(hypotf(x, y), x.hypot(y)) || ulps(hypotf(x, y), x.hypot(y)) <= 1, "hypotf({x:e}, {y:e})");
            let (y, x) = (args.scaled(-149..=-120) as f32, args.scaled(-149..=-120) as f32);
            assert!(same32(hypotf(x, y), x.hypot(y)) || ulps(hypotf(x, y), x.hypot(y)) <= 1, "hypotf({x:e}, {y:e})");
        }
        for x in [1.0f32, -1.0, 0.5, -0.5, 0.0, -0.0, 1.5, f32::NAN] {
            check("acosf", acosf(x), x.acos(), x);
        }
        for x in [0.0f32, -0.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 88.72284, 88.72285, -87.33655, -103.97208, -103.97209] {
            check("expf", expf(x), x.exp(), x);
        }
        for x in [0.0f32, -0.0, f32::INFINITY, f32::NAN, f32::MAX, 1.5707964, -1.5707964, 1e20] {
            check("tanf", tanf(x), x.tan(), x);
        }
    }

    /// C's special cases (NaN, infinities, signed zeros, quadrants, exact results) exactly
    /// as the host's libm gives them.
    #[test]
    fn libm_special_cases_match_host_exactly() {
        let inf = f64::INFINITY;
        let edges = [0.0, -0.0, 1.0, -1.0, 0.5, -0.5, 2.0, -2.0, 3.0, -3.0, inf, -inf, f64::NAN, 5e-324, -5e-324, f64::MAX, -f64::MAX];
        let powers = [0.0, -0.0, 1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 0.5, -0.5, inf, -inf, f64::NAN, 9007199254740994.0, -9007199254740994.0, 1e300, -1e300];
        // Exact where C pins the result (or it is exact), else within 2 ulps like any argument.
        let agree = |name: &str, got: f64, want: f64, pinned: bool, args: &str| {
            let ok = same64(got, want) || (!pinned && got.is_finite() && ulps64(got, want) <= 2);
            assert!(ok, "{name}({args}) = {got:e}, host {want:e}");
        };
        for &x in &edges {
            let ordinary = x.is_finite() && x != 0.0;
            agree("sin", sin(x), x.sin(), !ordinary, &format!("{x:e}"));
            agree("tan", tan(x), x.tan(), !ordinary, &format!("{x:e}"));
            agree("cos", cos(x), x.cos(), !x.is_finite(), &format!("{x:e}"));
            agree("asin", asin(x), x.asin(), !(ordinary && x.abs() < 1.0), &format!("{x:e}"));
            agree("exp", exp(x), x.exp(), !ordinary, &format!("{x:e}"));
            agree("log10", log10(x), x.log10(), !(ordinary && x > 0.0) || x == 1.0, &format!("{x:e}"));
            for &y in &edges {
                let pinned = !(ordinary && y.is_finite() && y != 0.0);
                agree("atan2", atan2(y, x), y.atan2(x), pinned, &format!("{y:e}, {x:e}"));
                agree("hypot", hypot(y, x), y.hypot(x), pinned, &format!("{y:e}, {x:e}"));
            }
            for &y in &powers {
                let pinned = !(ordinary && y.is_finite() && y != 0.0) || x.abs() == 1.0 || y.abs() == 1.0;
                agree("pow", pow(x, y), x.powf(y), pinned, &format!("{x:e}, {y:e}"));
            }
            let (xf, yf) = (x as f32, 0.75f32);
            // Within a unit: for atan2f(+-0, -0) one host's libm gives the float below pi, the
            // other (and this one) pi rounded to nearest.
            for (a, b) in [(xf, yf), (yf, xf), (xf, xf)] {
                let (got, want) = (atan2f(a, b), a.atan2(b));
                assert!(same32(got, want) || (got.is_finite() && ulps(got, want) <= 1), "atan2f({a:e}, {b:e}) = {got:e}, host {want:e}");
                let (got, want) = (hypotf(a, b), a.hypot(b));
                assert!(same32(got, want) || (got.is_finite() && ulps(got, want) <= 1), "hypotf({a:e}, {b:e}) = {got:e}, host {want:e}");
            }
        }
        // Exact results.
        assert_eq!(pow(2.0, 10.0), 1024.0);
        assert_eq!(pow(-3.0, 3.0), -27.0);
        assert_eq!(pow(-2.0, -3.0), -0.125);
        assert_eq!(pow(10.0, 15.0), 1e15);
        assert_eq!(hypot(3.0, 4.0), 5.0);
        assert_eq!(hypot(3e300, 4e300), 5e300);
        assert_eq!(asin(1.0), core::f64::consts::FRAC_PI_2);
        assert_eq!(atan2(1.0, 1.0), core::f64::consts::FRAC_PI_4);
        assert_eq!(atan2(-0.0, -1.0), -core::f64::consts::PI);
        assert_eq!(exp(1.0), core::f64::consts::E);
        assert_eq!(acosf(-1.0), core::f32::consts::PI);
        for v in [0.0, 1e-310, 2.25, 1e300, f64::MAX, 5e-324] {
            assert_eq!(sqrt(v), v.sqrt(), "sqrt({v:e})");
        }
    }

    /// `x` and the correctly rounded expm1, log1p, sinh, cosh and tanh of it, from 120-digit
    /// decimal arithmetic: small arguments, where adding 1 loses digits, the edges of the
    /// reductions, and the large ones.
    #[test]
    fn hyperbolic_family_is_within_one_ulp_of_the_exact_values() {
        let table: [(f64, [f64; 5]); 33] = [
            (1e-300, [1e-300, 1e-300, 1e-300, 1.0, 1e-300]),
            (1e-12, [1.0000000000005e-12, 9.999999999995e-13, 1e-12, 1.0, 1e-12]),
            (-1e-12, [-9.999999999995e-13, -1.0000000000005e-12, -1e-12, 1.0, -1e-12]),
            (1e-09, [1.0000000005000001e-09, 9.999999995e-10, 1e-09, 1.0, 1e-09]),
            (1e-07, [1.0000000500000016e-07, 9.999999500000033e-08, 1.0000000000000017e-07, 1.000000000000005, 9.999999999999966e-08]),
            (-1e-06, [-9.999995000001667e-07, -1.0000005000003334e-06, -1.0000000000001666e-06, 1.0000000000005, -9.999999999996666e-07]),
            (9.9e-06, [9.900049005161716e-06, 9.89995099532343e-06, 9.900000000161717e-06, 1.000000000049005, 9.899999999676567e-06]),
            (1.1e-05, [1.1000060500221833e-05, 1.0999939500443663e-05, 1.1000000000221833e-05, 1.0000000000605, 1.0999999999556332e-05]),
            (-0.0001, [-9.999500016666251e-05, -0.00010000500033335834, -0.00010000000016666667, 1.000000005, -9.999999966666667e-05]),
            (0.001, [0.0010005001667083417, 0.0009995003330835331, 0.001000000166666675, 1.0000005000000416, 0.0009999996666668]),
            (-0.01, [-0.009950166250831947, -0.010050335853501442, -0.010000166667500003, 1.0000500004166681, -0.00999966667999946]),
            (0.05, [0.05127109637602404, 0.04879016416943201, 0.050020835937655016, 1.001250260438369, 0.04995837495787998]),
            (0.1, [0.10517091807564763, 0.09531017980432487, 0.10016675001984403, 1.0050041680558035, 0.09966799462495582]),
            (-0.1, [-0.09516258196404043, -0.10536051565782631, -0.10016675001984403, 1.0050041680558035, -0.09966799462495582]),
            (0.25, [0.2840254166877415, 0.22314355131420976, 0.2526123168081683, 1.0314130998795732, 0.24491866240370913]),
            (0.3, [0.3498588075760031, 0.26236426446749106, 0.3045202934471426, 1.0453385141288605, 0.2913126124515909]),
            (-0.3465, [-0.2928411807127287, -0.4254127459178604, -0.35347533727154556, 1.0606341565588169, -0.33326791814661283]),
            (0.35, [0.41906754859325723, 0.30010459245033805, 0.3571897294372719, 1.0618778191559852, 0.3363755443363322]),
            (0.5, [0.6487212707001282, 0.4054651081081644, 0.5210953054937474, 1.1276259652063807, 0.46211715726000974]),
            (-0.5, [-0.3934693402873666, -0.6931471805599453, -0.5210953054937474, 1.1276259652063807, -0.46211715726000974]),
            (0.7, [1.0137527074704764, 0.5306282510621704, 0.7585837018395335, 1.255169005630943, 0.6043677771171635]),
            (1.0, [1.7182818284590453, 0.6931471805599453, 1.1752011936438014, 1.5430806348152437, 0.7615941559557649]),
            (-1.0, [-0.6321205588285577, f64::NEG_INFINITY, -1.1752011936438014, 1.5430806348152437, -0.7615941559557649]),
            (2.5, [11.182493960703473, 1.252762968495368, 6.0502044810397875, 6.132289479663686, 0.9866142981514303]),
            (-5.0, [-0.9932620530009145, f64::NAN, -74.20321057778875, 74.20994852478785, -0.9999092042625951]),
            (10.0, [22025.465794806718, 2.3978952727983707, 11013.232874703393, 11013.232920103323, 0.9999999958776927]),
            (19.5, [294267565.0415088, 3.0204248861443626, 147133783.0207544, 147133783.0207544, 1.0]),
            (21.9, [3243763282.5776477, 3.131136910560194, 1621881641.7888238, 1621881641.7888238, 1.0]),
            (22.5, [5910522062.023291, 3.1570004211501135, 2955261031.5116453, 2955261031.5116453, 1.0]),
            (36.0, [4311231547115194.0, 3.6109179126442243, 2155615773557597.5, 2155615773557597.5, 1.0]),
            (100.0, [2.6881171418161356e+43, 4.61512051684126, 1.3440585709080678e+43, 1.3440585709080678e+43, 1.0]),
            (-700.0, [-1.0, f64::NAN, -5.0711602736750225e+303, 5.0711602736750225e+303, -1.0]),
            (709.5, [1.3549863193146328e+308, 6.565968947537155, 6.774931596573164e+307, 6.774931596573164e+307, 1.0]),
        ];
        for (x, want) in table {
            let got = [expm1(x), log1p(x), sinh(x), cosh(x), tanh(x)];
            for ((name, got), want) in ["expm1", "log1p", "sinh", "cosh", "tanh"].into_iter().zip(got).zip(want) {
                assert!(same64(got, want) || ulps64(got, want) <= 1, "{name}({x:e}) = {got:e}, exact {want:e}");
            }
            let xf = x as f32;
            // The exact value at the single-precision argument, from the functions just checked.
            let got = [expm1f(xf), log1pf(xf), sinhf(xf), coshf(xf), tanhf(xf)];
            let xd = f64::from(xf);
            for (got, want) in got.into_iter().zip([expm1(xd), log1p(xd), sinh(xd), cosh(xd), tanh(xd)]) {
                assert!(same32(got, want as f32), "f32 of {xf:e} = {got:e}, exact {want:e}");
            }
        }
    }

    /// Every scale against the host's libm, itself within 1 unit for expm1 and log1p and 2 for
    /// the hyperbolics, and within 1 of its own single-precision ones.
    #[test]
    fn hyperbolic_family_matches_host_over_every_scale() {
        let mut args = Args(0xA24B_AED4_963E_E407);
        let mut xs: Vec<f64> = (0..SAMPLES).map(|_| args.uniform(-1.0, 1.0)).collect();
        xs.extend((0..SAMPLES).map(|_| args.uniform(-45.0, 45.0)));
        xs.extend((0..SAMPLES).map(|_| args.uniform(-712.0, 712.0)));
        xs.extend((0..SAMPLES).map(|_| args.scaled(-1074..=1023)));
        xs.extend((0..SAMPLES).map(|_| args.scaled(-41..=0)));
        for edge in [SINH_IS_X, 5.551115123125783e-17, 0.5 * LN_2, 1.5 * LN_2, 0.41421356237309503, -0.2928932188134524,
            COSH_IS_EXP, 709.782712893384, 710.4758600739439] {
            xs.extend((-3..=3).map(|d| f64::from_bits((edge.to_bits() as i64 + d) as u64)));
        }
        let check = |name: &str, x: f64, got: f64, want: f64, most: u64| {
            assert!(same64(got, want) || ulps64(got, want) <= most, "{name}({x:e}) = {got:e}, host {want:e}");
        };
        let check32 = |name: &str, x: f32, got: f32, want: f32| {
            assert!(same32(got, want) || ulps(got, want) <= 2, "{name}({x:e}) = {got:e}, host {want:e}");
        };
        for x in xs.iter().flat_map(|&x| [x, -x]) {
            check("expm1", x, expm1(x), x.exp_m1(), 2);
            check("log1p", x, log1p(x), x.ln_1p(), 2);
            check("sinh", x, sinh(x), x.sinh(), 3);
            check("cosh", x, cosh(x), x.cosh(), 3);
            check("tanh", x, tanh(x), x.tanh(), 3);
            let xf = x as f32;
            check32("expm1f", xf, expm1f(xf), xf.exp_m1());
            check32("log1pf", xf, log1pf(xf), xf.ln_1p());
            check32("sinhf", xf, sinhf(xf), xf.sinh());
            check32("coshf", xf, coshf(xf), xf.cosh());
            check32("tanhf", xf, tanhf(xf), xf.tanh());
        }
    }

    /// Rust's atanh has no C function of its own: Relax's `float_impls.rs` makes it of log1p,
    /// as here. Against the exact values, rounded from 120-digit decimal arithmetic.
    #[test]
    fn atanh_from_log1p_is_odd_and_precise_up_to_one() {
        let atanh = |x: f64| { let ax = x.abs(); (0.5 * log1p(2.0 * ax / (1.0 - ax))).copysign(x) };
        for (x, want) in [
            (0.0, 0.0), (5e-324, 5e-324), (1e-300, 1e-300), (1e-12, 1e-12), (1e-07, 1.0000000000000033e-07),
            (0.001, 0.0010000003333335333), (0.1, 0.10033534773107558), (0.25, 0.25541281188299536),
            (0.5, 0.5493061443340549), (0.75, 0.9729550745276566), (0.9, 1.4722194895832204),
            (0.99, 2.6466524123622457), (0.999999, 7.254328619247669), (0.9999999999, 11.859499013855018),
            (0.9999999999999998, 18.36840028483855), (0.9999999999999999, 18.714973875118524), (1.0, f64::INFINITY),
        ] {
            for (x, want) in [(x, want), (-x, -want)] {
                let got = atanh(x);
                assert!(same64(got, want) || ulps64(got, want) <= 2, "atanh({x:e}) = {got:e}, exact {want:e}");
            }
        }
        for x in [1.5, -1.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] { assert!(atanh(x).is_nan(), "{x}"); }
    }

    #[test]
    fn hyperbolic_family_special_cases_are_exact() {
        let inf = f64::INFINITY;
        for x in [0.0, -0.0, 5e-324, -5e-324, 1e-310, -1e-310] {
            for got in [expm1(x), log1p(x), sinh(x), tanh(x)] { assert!(same64(got, x), "{x:e}: {got:e}"); }
            let xf = x as f32;
            for got in [expm1f(xf), log1pf(xf), sinhf(xf), tanhf(xf)] { assert!(same32(got, xf), "{xf:e}: {got:e}"); }
            assert_eq!((cosh(x), coshf(xf)), (1.0, 1.0));
        }
        let tiny = f32::from_bits(1);
        for got in [expm1f(tiny), log1pf(tiny), sinhf(tiny), tanhf(tiny)] { assert!(same32(got, tiny)); }
        assert_eq!([expm1(inf), log1p(inf), sinh(inf), cosh(inf), tanh(inf)], [inf, inf, inf, inf, 1.0]);
        assert_eq!([expm1(-inf), sinh(-inf), cosh(-inf), tanh(-inf)], [-1.0, -inf, inf, -1.0]);
        assert_eq!([expm1(f64::MAX), sinh(f64::MAX), sinh(-f64::MAX), cosh(f64::MAX), tanh(-f64::MAX)], [inf, inf, -inf, inf, -1.0]);
        assert_eq!((log1p(-1.0), expm1(-f64::MAX)), (-inf, -1.0));
        for got in [log1p(-1.5), log1p(-inf), expm1(f64::NAN), log1p(f64::NAN), sinh(f64::NAN), cosh(f64::NAN), tanh(f64::NAN)] {
            assert!(got.is_nan());
        }
        for got in [log1pf(-1.5), expm1f(f32::NAN), log1pf(f32::NAN), sinhf(f32::NAN), coshf(f32::NAN), tanhf(f32::NAN)] {
            assert!(got.is_nan());
        }
    }

    #[test]
    fn extended_libm_functions_match_host() {
        for x in [-1.0f64, -0.75, -0.25, -1e-6, -0.0, 0.0, 1e-6, 0.25, 0.75, 1.0] {
            assert!((acos(x) - x.acos()).abs() < 1e-12, "acos({x})");
            assert!((atan(x) - x.atan()).abs() < 1e-12, "atan({x})");
            assert!((sinh(x) - x.sinh()).abs() < 1e-12, "sinh({x})");
            assert!((cosh(x) - x.cosh()).abs() < 1e-12, "cosh({x})");
            assert!((tanh(x) - x.tanh()).abs() < 1e-12, "tanh({x})");
            assert!((expm1(x) - x.exp_m1()).abs() < 1e-12, "expm1({x})");
            assert!((asinh(x) - x.asinh()).abs() < 1e-12, "asinh({x})");
            if x > -0.9 {
                assert!((log1p(x) - x.ln_1p()).abs() < 1e-12, "log1p({x})");
            }
            let xf = x as f32;
            assert!((asinf(xf) - xf.asin()).abs() < 1e-6, "asinf({xf})");
            assert!((atanf(xf) - xf.atan()).abs() < 1e-6, "atanf({xf})");
            assert!((cbrtf(xf) - xf.cbrt()).abs() < 1e-6, "cbrtf({xf})");
        }
        for x in [1.0f64, 1.0001, 2.5, 100.0, 1e9] {
            assert!((acosh(x) - x.acosh()).abs() < 1e-11, "acosh({x})");
            assert!((acoshf(x as f32) - (x as f32).acosh()).abs() < 1e-5, "acoshf({x})");
        }
        for x in [-2.5f64, -1.5, -0.5, -0.49, 0.0, 0.49, 0.5, 1.5, 2.5, 1e16] {
            assert_eq!(round(x).to_bits(), x.round().to_bits(), "round({x})");
            let xf = x as f32;
            assert_eq!(roundf(xf).to_bits(), xf.round().to_bits(), "roundf({xf})");
        }
        for (a, b) in [(5.3f64, 2.0), (-5.3, 2.0), (1e20, 3.0), (0.0, 1.0), (2.5, 2.5)] {
            assert_eq!(fmod(a, b).to_bits(), (a % b).to_bits(), "fmod({a}, {b})");
            assert_eq!(fmodf(a as f32, b as f32).to_bits(), ((a as f32) % (b as f32)).to_bits(), "fmodf({a}, {b})");
            assert_eq!(fdim(a, b), (a - b).max(0.0));
            assert_eq!(fdimf(a as f32, b as f32), (a as f32 - b as f32).max(0.0));
        }
    }
}
