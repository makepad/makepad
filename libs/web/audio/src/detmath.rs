//! Transcendental functions built from IEEE-754 `+ - * /` and `sqrt` only, so every machine
//! of one architecture computes the same bits. The platform math library may differ in the
//! last place between versions and operating systems, and rendered audio must not.

use std::f64::consts::{FRAC_PI_2, LN_10, LN_2, PI};

/// `pi/2` split in three parts whose products with a small integer are exact.
const PIO2_HI: f64 = f64::from_bits(0x3FF9_21FB_5440_0000);
const PIO2_MID: f64 = f64::from_bits(0x3DD0_B461_1A60_0000);
const PIO2_LO: f64 = f64::from_bits(0x3BA3_198A_2E00_0000);
/// `ln 2` split in two parts, the high one with trailing zero bits.
const LN2_HI: f64 = f64::from_bits(0x3FE6_2E42_FEE0_0000);
const LN2_LO: f64 = f64::from_bits(0x3DEA_39EF_3579_3C76);
/// Largest magnitude whose quadrant count the `pi/2` split reduces exactly.
const MAX_DIRECT_ARGUMENT: f64 = 1.0e6;
const EXP_TERMS: usize = 22;
const TRIG_TERMS: usize = 11;
const LN_TERMS: usize = 12;
const ATAN_TERMS: usize = 14;

/// `[1/0!, 1/1!, ...]`.
const fn inverse_factorials() -> [f64; EXP_TERMS] {
    let mut table = [1.0; EXP_TERMS];
    let mut n = 1;
    while n < EXP_TERMS {
        table[n] = table[n - 1] / n as f64;
        n += 1;
    }
    table
}

/// `(-1)^k / (2k + first)!` for the sine (`first = 1`) and cosine (`first = 0`) series.
const fn trig_series(first: usize) -> [f64; TRIG_TERMS] {
    let inv = inverse_factorials();
    let mut table = [0.0; TRIG_TERMS];
    let mut k = 0;
    while k < TRIG_TERMS {
        let term = inv[2 * k + first];
        table[k] = if k % 2 == 0 { term } else { -term };
        k += 1;
    }
    table
}

const EXP_COEFFS: [f64; EXP_TERMS] = inverse_factorials();
const SIN_COEFFS: [f64; TRIG_TERMS] = trig_series(1);
const COS_COEFFS: [f64; TRIG_TERMS] = trig_series(0);

#[inline]
fn horner(x: f64, coeffs: &[f64]) -> f64 {
    let mut acc = 0.0;
    for &c in coeffs.iter().rev() {
        acc = acc * x + c;
    }
    acc
}

/// `sin` and `cos` of `x`, each within about one unit in the last place.
pub fn sin_cos(x: f64) -> (f64, f64) {
    if !x.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    // `%` is the exact IEEE remainder: folding by one period costs only the constant's error.
    let x = if x.abs() > MAX_DIRECT_ARGUMENT { x % (2.0 * PI) } else { x };
    let quadrant = (x * (1.0 / FRAC_PI_2)).round();
    let r = ((x - quadrant * PIO2_HI) - quadrant * PIO2_MID) - quadrant * PIO2_LO;
    let r2 = r * r;
    let sin_r = r * horner(r2, &SIN_COEFFS);
    let cos_r = horner(r2, &COS_COEFFS);
    match quadrant.rem_euclid(4.0) as u8 {
        0 => (sin_r, cos_r),
        1 => (cos_r, -sin_r),
        2 => (-sin_r, -cos_r),
        _ => (-cos_r, sin_r),
    }
}

pub fn sin(x: f64) -> f64 {
    sin_cos(x).0
}

pub fn cos(x: f64) -> f64 {
    sin_cos(x).1
}

/// `2^k * v` for an integer `k`, in steps that cannot overflow the exponent field.
fn scale_pow2(mut v: f64, mut k: i64) -> f64 {
    while k > 1000 {
        v *= f64::from_bits((1000 + 1023) << 52);
        k -= 1000;
    }
    while k < -1000 {
        v *= f64::from_bits((1023 - 1000) << 52);
        k += 1000;
    }
    v * f64::from_bits(((k + 1023) as u64) << 52)
}

pub fn exp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 709.8 {
        return f64::INFINITY;
    }
    if x < -745.2 {
        return 0.0;
    }
    let k = (x * (1.0 / LN_2)).round();
    let r = (x - k * LN2_HI) - k * LN2_LO;
    scale_pow2(horner(r, &EXP_COEFFS), k as i64)
}

pub fn exp2(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 1024.0 {
        return f64::INFINITY;
    }
    if x < -1080.0 {
        return 0.0;
    }
    let k = x.round();
    scale_pow2(horner((x - k) * LN_2, &EXP_COEFFS), k as i64)
}

/// Natural logarithm; `NaN` below zero, `-inf` at zero.
pub fn ln(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return x;
    }
    // A subnormal is lifted by 2^54 so the exponent field is meaningful.
    let (x, lift) = if x < f64::MIN_POSITIVE { (x * 18_014_398_509_481_984.0, 54) } else { (x, 0) };
    let bits = x.to_bits();
    let mut exponent = ((bits >> 52) & 0x7ff) as i64 - 1023 - lift;
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | (1023u64 << 52));
    if m > std::f64::consts::SQRT_2 {
        m *= 0.5;
        exponent += 1;
    }
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let mut series = 0.0;
    for k in (0..LN_TERMS).rev() {
        series = series * s2 + 1.0 / (2 * k + 1) as f64;
    }
    let e = exponent as f64;
    (e * LN2_HI + 2.0 * s * series) + e * LN2_LO
}

pub fn log10(x: f64) -> f64 {
    ln(x) / LN_10
}

pub fn powf(x: f64, y: f64) -> f64 {
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if y.fract() == 0.0 && y.abs() <= 1024.0 {
        return x.powi(y as i32);
    }
    if x > 0.0 && x.is_finite() && y.is_finite() {
        return exp(y * ln(x));
    }
    x.powf(y)
}

fn atan_unit(x: f64) -> f64 {
    // atan(x) = 2 atan(x / (1 + sqrt(1 + x^2))), twice, brings |x| <= 1 under tan(pi/16).
    let t = x / (1.0 + (1.0 + x * x).sqrt());
    let t = t / (1.0 + (1.0 + t * t).sqrt());
    let t2 = t * t;
    let mut series = 0.0;
    for k in (0..ATAN_TERMS).rev() {
        let term = 1.0 / (2 * k + 1) as f64;
        series = series * t2 + if k % 2 == 0 { term } else { -term };
    }
    4.0 * t * series
}

pub fn atan(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x.abs() <= 1.0 {
        atan_unit(x)
    } else {
        FRAC_PI_2.copysign(x) - atan_unit(1.0 / x)
    }
}

pub fn atan2(y: f64, x: f64) -> f64 {
    if y.is_nan() || x.is_nan() || y.is_infinite() || x.is_infinite() || (x == 0.0 && y == 0.0) {
        return y.atan2(x);
    }
    if x == 0.0 {
        return FRAC_PI_2.copysign(y);
    }
    let a = atan(y / x);
    if x > 0.0 {
        a
    } else {
        a + PI.copysign(y)
    }
}

pub fn asin(x: f64) -> f64 {
    atan2(x, ((1.0 - x) * (1.0 + x)).sqrt())
}

pub fn acos(x: f64) -> f64 {
    atan2(((1.0 - x) * (1.0 + x)).sqrt(), x)
}

/// Method form of this module for `f64` and `f32`, so call sites keep their shape.
pub trait DetMath: Sized {
    fn det_sin(self) -> Self;
    fn det_cos(self) -> Self;
    fn det_exp(self) -> Self;
    fn det_exp2(self) -> Self;
    fn det_log10(self) -> Self;
    fn det_powf(self, y: Self) -> Self;
    fn det_atan2(self, x: Self) -> Self;
    fn det_asin(self) -> Self;
    fn det_acos(self) -> Self;
}

impl DetMath for f64 {
    fn det_sin(self) -> f64 { sin(self) }
    fn det_cos(self) -> f64 { cos(self) }
    fn det_exp(self) -> f64 { exp(self) }
    fn det_exp2(self) -> f64 { exp2(self) }
    fn det_log10(self) -> f64 { log10(self) }
    fn det_powf(self, y: f64) -> f64 { powf(self, y) }
    fn det_atan2(self, x: f64) -> f64 { atan2(self, x) }
    fn det_asin(self) -> f64 { asin(self) }
    fn det_acos(self) -> f64 { acos(self) }
}

impl DetMath for f32 {
    fn det_sin(self) -> f32 { sin(self as f64) as f32 }
    fn det_cos(self) -> f32 { cos(self as f64) as f32 }
    fn det_exp(self) -> f32 { exp(self as f64) as f32 }
    fn det_exp2(self) -> f32 { exp2(self as f64) as f32 }
    fn det_log10(self) -> f32 { log10(self as f64) as f32 }
    fn det_powf(self, y: f32) -> f32 { powf(self as f64, y as f64) as f32 }
    fn det_atan2(self, x: f32) -> f32 { atan2(self as f64, x as f64) as f32 }
    fn det_asin(self) -> f32 { asin(self as f64) as f32 }
    fn det_acos(self) -> f32 { acos(self as f64) as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, rel: f64, what: &str) {
        let tolerance = rel * b.abs().max(1e-300) + 1e-300;
        assert!((a - b).abs() <= tolerance, "{what}: {a} vs {b}");
    }

    #[test]
    fn functions_agree_with_the_platform_library_to_a_few_ulp() {
        for i in -4000..4000 {
            let x = i as f64 * 0.0371;
            let (s, c) = sin_cos(x);
            assert!((s - x.sin()).abs() < 4e-16, "sin {x}");
            assert!((c - x.cos()).abs() < 4e-16, "cos {x}");
            close(exp(x * 0.1), (x * 0.1).exp(), 4e-16, "exp");
            close(exp2(x * 0.1), (x * 0.1).exp2(), 4e-16, "exp2");
            let p = x.abs() + 1e-3;
            assert!((ln(p) - p.ln()).abs() < 4e-16 * p.ln().abs().max(1.0), "ln {p}");
            close(powf(p, 0.37), p.powf(0.37), 8e-16, "powf");
            assert!((atan(x) - x.atan()).abs() < 4e-16, "atan {x}");
            assert!((atan2(x, 1.3 - x) - x.atan2(1.3 - x)).abs() < 8e-16, "atan2 {x}");
        }
        for i in -100..=100 {
            let x = i as f64 * 0.01;
            assert!((asin(x) - x.asin()).abs() < 8e-16, "asin {x}");
            assert!((acos(x) - x.acos()).abs() < 8e-16, "acos {x}");
        }
        assert_eq!(powf(10.0, 2.0), 100.0);
        assert_eq!(powf(2.0, -3.0), 0.125);
        assert_eq!(ln(1.0), 0.0);
        assert!(ln(-1.0).is_nan() && ln(0.0) == f64::NEG_INFINITY);
        assert_eq!(exp(-800.0), 0.0);
        assert_eq!(exp(800.0), f64::INFINITY);
        close(sin(1.0e9), (1.0e9f64).sin(), 1e-6, "sin of a huge argument");
        close(ln(5e-324), 5e-324f64.ln(), 4e-16, "ln of a subnormal");
    }
}
