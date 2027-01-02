//! Special functions, over the real and the complex numbers, with their exact values and derivatives. The formulas are
//! those of the DLMF, named by section where they are used.
//!
//! Each function has one complex form; its real form is that value where it is real, and NaN where it is not. A pole is
//! [`POLE`], which prints as `ComplexInfinity`.

use super::combinatorics::{bernoulli, bernoullis, factorial, harmonic};
use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, sqrt, times};
use crate::expr::numeric::NumericFn;
use crate::expr::{Attributes, Env, Expr, Registry};
use crate::num::{BigInt, BigRat, Cx, Interval};
use std::sync::OnceLock;
use std::f64::consts::{E, FRAC_PI_2, FRAC_PI_3, LN_2, PI, TAU};

type Outcome = Result<Option<Expr>>;

pub(super) const EULER_GAMMA: f64 = 0.577_215_664_901_532_9;
const SQRT_PI: f64 = 1.772_453_850_905_516;
const ONE: Cx = Cx::real(1.0);
const ZERO: Cx = Cx::real(0.0);
/// The value at a pole: no direction, so neither real nor finite.
pub(super) const POLE: Cx = Cx::new(f64::INFINITY, f64::INFINITY);
pub(super) const UNDEFINED: Cx = Cx::new(f64::NAN, f64::NAN);

fn re(x: f64) -> Cx {
    Cx::real(x)
}

/// A complex value as a real one, NaN where it is not real.
pub(super) fn real(z: Cx) -> f64 {
    if z.im == 0.0 { z.re } else { f64::NAN }
}

/// The whole number a real argument is.
pub(super) fn whole(z: Cx) -> Option<i64> {
    (z.im == 0.0 && z.re.fract() == 0.0 && z.re.abs() < 9e15).then_some(z.re as i64)
}

/// `f(z)` for a function that is real on the real axis: rounding leaves no imaginary part there.
pub(super) fn on_axis(z: Cx, value: Cx) -> Cx {
    if z.im == 0.0 && value.is_finite() { re(value.re) } else { value }
}

/// `f(conj z) = conj f(z)`: `f` is asked for the upper half plane only.
fn mirrored(z: Cx, f: impl Fn(Cx) -> Cx) -> Cx {
    if z.im < 0.0 { f(z.conj()).conj() } else { f(z) }
}

/// The logarithm with the negative axis seen from above, whatever the sign of its zero.
fn ln_above(z: Cx) -> Cx {
    if z.im == 0.0 { re(z.re).ln() } else { z.ln() }
}

fn pow(base: Cx, e: Cx) -> Cx {
    match whole(e) {
        Some(n) if n.abs() <= 64 => base.powi(n as i32),
        _ => base.powc(e),
    }
}

/// `sin(pi x)`, with the whole turns taken out before anything is rounded.
fn sin_pi(x: f64) -> f64 {
    let r = x - 2.0 * (x / 2.0).round();
    let r = if r > 0.5 { 1.0 - r } else if r < -0.5 { -1.0 - r } else { r };
    if r == 0.0 { 0.0 } else { (PI * r).sin() }
}

fn cos_pi(x: f64) -> f64 {
    let r = (x - 2.0 * (x / 2.0).round()).abs();
    if r == 0.5 { 0.0 } else if r < 0.5 { (PI * r).cos() } else { -(PI * (1.0 - r)).cos() }
}

fn sin_pi_cx(z: Cx) -> Cx {
    let y = PI * z.im;
    Cx::new(sin_pi(z.re) * y.cosh(), cos_pi(z.re) * y.sinh())
}

fn cos_pi_cx(z: Cx) -> Cx {
    let y = PI * z.im;
    Cx::new(cos_pi(z.re) * y.cosh(), -sin_pi(z.re) * y.sinh())
}

/// `e^(i pi x)`
fn turn(x: f64) -> Cx {
    Cx::new(cos_pi(x), sin_pi(x))
}

/// Sums terms until several in a row no longer count.
fn sum_series(mut term: impl FnMut(usize) -> Cx, most: usize) -> Cx {
    let (mut sum, mut quiet) = (ZERO, 0);
    for k in 0..most {
        let t = term(k);
        sum = sum + t;
        quiet = if t.abs() <= 1e-17 * sum.abs() { quiet + 1 } else { 0 };
        if quiet == 4 || !sum.is_finite() {
            break;
        }
    }
    sum
}

/// `a1/(b1 + a2/(b2 + ...))` by Lentz' method (DLMF 3.10); `part(k)` is `(a, b)` from `k = 1`.
fn continued_fraction(mut part: impl FnMut(usize) -> (Cx, Cx), most: usize) -> Cx {
    let tiny = re(1e-280);
    let or_tiny = |z: Cx| if z == ZERO { tiny } else { z };
    let (mut f, mut c, mut d) = (tiny, tiny, ZERO);
    for k in 1..=most {
        let (a, b) = part(k);
        d = ONE / or_tiny(b + a * d);
        c = or_tiny(b + a / c);
        let step = c * d;
        f = f * step;
        if (step - ONE).abs() < 2e-16 {
            break;
        }
    }
    f
}

// ---------------------------------------------------------------------------------------------------------------------
// Gamma and its relatives

/// `B(2k) / (2k (2k - 1))`, the coefficients of Stirling's series (DLMF 5.11.1).
const STIRLING: [f64; 9] = [
    1.0 / 12.0, -1.0 / 360.0, 1.0 / 1260.0, -1.0 / 1680.0, 1.0 / 1188.0, -691.0 / 360360.0, 1.0 / 156.0, -3617.0 / 122400.0, 43867.0 / 244188.0,
];

/// What Stirling's formula leaves over: `ln Gamma(w) - (w - 1/2) ln w + w - ln(2 pi)/2`.
fn stirling_rest(w: Cx) -> Cx {
    let r = ONE / w;
    let r2 = r * r;
    STIRLING.iter().rev().fold(ZERO, |acc, c| acc * r2 + re(*c)) * r
}

/// Whether Stirling's series still falls short at `w`.
fn needs_shift(w: Cx) -> bool {
    w.re < 9.0 && w.abs() < 16.0
}

fn gamma_real(x: f64) -> f64 {
    if x.fract() == 0.0 && x < 171.5 {
        return if x <= 0.0 { f64::NAN } else { (2..x as i64).fold(1.0, |p, k| p * k as f64) };
    }
    if x < 0.5 {
        // Reflection (DLMF 5.5.3).
        return PI / (sin_pi(x) * gamma_real(1.0 - x));
    }
    if x > 171.7 {
        return f64::INFINITY;
    }
    let (mut w, mut below) = (x, 1.0);
    while w < 10.0 {
        below *= w;
        w += 1.0;
    }
    // The power in two halves, so it does not overflow before the exponential brings it back.
    let half = w.powf(0.5 * (w - 0.5));
    half * (-w).exp() * half * TAU.sqrt() * stirling_rest(re(w)).re.exp() / below
}

fn gamma(z: Cx) -> Cx {
    if z.im == 0.0 {
        return if z.re <= 0.0 && z.re.fract() == 0.0 { POLE } else { re(gamma_real(z.re)) };
    }
    if z.re < 0.0 {
        return if z.im.abs() > 100.0 { ln_gamma(z).exp() } else { re(PI) / (sin_pi_cx(z) * gamma(ONE - z)) };
    }
    let (mut w, mut below) = (z, ONE);
    while needs_shift(w) {
        below = below * w;
        w = w + ONE;
    }
    ((w - re(0.5)) * w.ln() - w + stirling_rest(w)).exp().scale(TAU.sqrt()) / below
}

/// The logarithm of `sin(pi z)` that is continuous over the upper half plane, for `Im z >= 0`.
fn ln_sin_pi(z: Cx) -> Cx {
    let q = Cx::polar((-TAU * z.im).exp(), TAU * (z.re - z.re.round()));
    let far = Cx::new(PI * z.im - LN_2, FRAC_PI_2 - PI * z.re) + (ONE - q).ln();
    if z.im > 1.0 {
        return far;
    }
    let near = sin_pi_cx(z).ln();
    near + Cx::new(0.0, TAU * ((far.im - near.im) / TAU).round())
}

/// The logarithm of Gamma that is continuous away from the negative axis.
pub(super) fn ln_gamma(z: Cx) -> Cx {
    if z.im == 0.0 && z.re <= 0.0 && z.re.fract() == 0.0 {
        return POLE;
    }
    mirrored(z, |z| {
        if z.re < 0.0 {
            return re(PI.ln()) - ln_sin_pi(z) - ln_gamma(ONE - z);
        }
        let (mut w, mut below) = (z, ZERO);
        while needs_shift(w) {
            below = below + w.ln();
            w = w + ONE;
        }
        (w - re(0.5)) * w.ln() - w + re(0.5 * TAU.ln()) + stirling_rest(w) - below
    })
}

pub(super) fn digamma(z: Cx) -> Cx {
    if whole(z).is_some_and(|n| n <= 0) {
        return POLE;
    }
    if z.re < 0.0 {
        return digamma(ONE - z) - cot_pi(z).scale(PI);
    }
    let (mut w, mut below) = (z, ZERO);
    while needs_shift(w) {
        below = below + ONE / w;
        w = w + ONE;
    }
    // DLMF 5.11.2, its coefficients from those of Stirling's series.
    let r = ONE / w;
    let r2 = r * r;
    let rest = (0..STIRLING.len()).rev().fold(ZERO, |acc, k| acc * r2 + re(STIRLING[k] * (2 * k + 1) as f64)) * r2;
    w.ln() - r.scale(0.5) - rest - below
}

fn polygamma(n: Cx, z: Cx) -> Cx {
    match whole(n) {
        Some(0) => digamma(z),
        // DLMF 5.15.1 is this Hurwitz zeta value.
        Some(n) if n > 0 => {
            let zeta = hurwitz(re(n as f64 + 1.0), z);
            if zeta.is_finite() { zeta.scale(if n % 2 == 0 { -1.0 } else { 1.0 } * gamma_real(n as f64 + 1.0)) } else { zeta }
        }
        _ => UNDEFINED,
    }
}

/// `Gamma(a) Gamma(b) / Gamma(a + b)`
fn beta(a: Cx, b: Cx) -> Cx {
    let is_pole = |z: Cx| whole(z).is_some_and(|n| n <= 0);
    if is_pole(a) || is_pole(b) {
        return if is_pole(a + b) { UNDEFINED } else { POLE };
    }
    if is_pole(a + b) {
        return ZERO;
    }
    let direct = gamma(a) * gamma(b) / gamma(a + b);
    if direct.is_finite() && direct != ZERO {
        return direct;
    }
    if a.im == 0.0 && b.im == 0.0 && (a.re < 0.0 || b.re < 0.0) {
        return UNDEFINED;
    }
    (ln_gamma(a) + ln_gamma(b) - ln_gamma(a + b)).exp()
}

fn factorial_of(z: Cx) -> Cx {
    gamma(z + ONE)
}

/// `n (n-1) ... (n-k+1) / k!`, by Gamma functions where `k` is no small whole number.
fn binomial(n: Cx, k: Cx) -> Cx {
    if let Some(k) = whole(k) {
        if k < 0 {
            return if whole(n).is_some_and(|n| n < 0) { UNDEFINED } else { ZERO };
        }
        if k <= 1000 {
            return (0..k).fold(ONE, |p, i| p * (n - re(i as f64)).scale(1.0 / (i + 1) as f64));
        }
    }
    let is_pole = |z: Cx| whole(z).is_some_and(|n| n <= 0);
    if is_pole(n + ONE) {
        return POLE;
    }
    if is_pole(n - k + ONE) {
        return ZERO;
    }
    let direct = gamma(n + ONE) / (gamma(k + ONE) * gamma(n - k + ONE));
    if direct.is_finite() { direct } else { (ln_gamma(n + ONE) - ln_gamma(k + ONE) - ln_gamma(n - k + ONE)).exp() }
}

/// `a (a+1) ... (a+n-1)`
fn pochhammer(a: Cx, n: Cx) -> Cx {
    match whole(n) {
        Some(n) if (0..=1000).contains(&n) => (0..n).fold(ONE, |p, i| p * (a + re(i as f64))),
        _ => gamma(a + n) / gamma(a),
    }
}

/// The upper incomplete gamma function (DLMF 8.2.2).
fn gamma_upper(a: Cx, z: Cx) -> Cx {
    if z == ZERO {
        return gamma(a);
    }
    if let Some(n) = whole(a) {
        if (1..=100).contains(&n) {
            // DLMF 8.4.8
            let mut term = ONE;
            let sum = (1..n).fold(ONE, |s, k| {
                term = term * z.scale(1.0 / k as f64);
                s + term
            });
            return (-z).exp() * sum.scale(gamma_real(n as f64));
        }
        if (-1000..=0).contains(&n) {
            // From E1 down by DLMF 8.8.2, or directly where that would cancel.
            if z.re < 1.0 || z.abs() < 2.0 {
                let mut value = expint_e1(z);
                for k in 1..=-n {
                    value = (z.powi(-k as i32) * (-z).exp() - value).scale(1.0 / k as f64);
                }
                return value;
            }
        }
    }
    let front = (a * ln_above(z) - z).exp();
    if z.abs() < a.abs() + 1.0 || z.re < 0.0 && z.abs() + z.re < 4.0 {
        // DLMF 8.7.1: the lower function from its series.
        let mut term = ONE / a;
        let lower = sum_series(|k| {
            if k > 0 {
                term = term * z / (a + re(k as f64));
            }
            term
        }, 5000);
        return gamma(a) - front * lower;
    }
    // DLMF 8.9.2, contracted.
    front * continued_fraction(|k| {
        let j = (k - 1) as f64;
        (if k == 1 { ONE } else { (a - re(j)).scale(j) }, z + re(2.0 * j + 1.0) - a)
    }, 5000)
}

// ---------------------------------------------------------------------------------------------------------------------
// Zeta and polylogarithms

/// `B(2k) / (2k)!`, for the Euler-Maclaurin formula.
const EULER_MACLAURIN: [f64; 14] = [
    0.08333333333333333, -0.001388888888888889, 3.306878306878307e-05, -8.267195767195768e-07, 2.08767569878681e-08, -5.284190138687493e-10,
    1.3382536530684679e-11, -3.3896802963225827e-13, 8.586062056277845e-15, -2.174868698558062e-16, 5.5090028283602295e-18, -1.3954464685812522e-19,
    3.534707039629467e-21, -8.953517427037546e-23,
];

/// How far a zeta sum runs before the Euler-Maclaurin formula takes over: its terms fall by `|s + 2k| / (2 pi N)`.
fn zeta_cut(s: Cx) -> f64 {
    (12.0 + 0.6 * s.im.abs() + 0.1 * s.re.max(0.0)).ceil()
}

/// The terms of `sum 1/(w + k)^s` from `k = 0` on (DLMF 25.11.5), for `|w|` of at least [`zeta_cut`] and `first = w^-s`; with
/// `SLOPE` also their derivative by `s`, given `log = ln w`.
fn zeta_tail<const SLOPE: bool>(s: Cx, w: Cx, first: Cx, log: f64) -> (Cx, Cx) {
    let r2 = ONE / (w * w);
    let whole = first * w / (s - ONE);
    let mut term = first * s / w;
    let mut sum = whole + first.scale(0.5);
    let mut term_slope = first / w - term.scale(log);
    let mut slope = -(whole / (s - ONE)) - sum.scale(log);
    for (k, c) in EULER_MACLAURIN.iter().enumerate() {
        let j = 2.0 * k as f64;
        let (a, b) = (s + re(j + 1.0), s + re(j + 2.0));
        if SLOPE {
            slope = slope + term_slope.scale(*c);
            term_slope = (term_slope * a * b + term * (a + b)) * r2;
        }
        sum = sum + term.scale(*c);
        term = term * a * b * r2;
    }
    (sum, slope)
}

/// How far the tables for zeta sums go.
const TABLED: usize = 1024;

/// A number as the sum of two doubles, for twice the digits.
#[derive(Clone, Copy)]
pub(super) struct Twofold(pub f64, pub f64);

impl Twofold {
    /// `a + b` without an error.
    pub fn sum(a: f64, b: f64) -> Twofold {
        let s = a + b;
        let t = s - a;
        Twofold(s, (a - (s - t)) + (b - t))
    }

    /// `a b` without an error, by Dekker's splitting.
    pub fn product(a: f64, b: f64) -> Twofold {
        let split = |x: f64| {
            let c = 134_217_729.0 * x;
            let high = c - (c - x);
            (high, x - high)
        };
        let (p, (a1, a2), (b1, b2)) = (a * b, split(a), split(b));
        Twofold(p, ((a1 * b1 - p) + a1 * b2 + a2 * b1) + a2 * b2)
    }

    pub fn plus(self, o: Twofold) -> Twofold {
        let s = Twofold::sum(self.0, o.0);
        Twofold::sum(s.0, s.1 + self.1 + o.1)
    }

    pub fn times(self, o: Twofold) -> Twofold {
        let p = Twofold::product(self.0, o.0);
        Twofold::sum(p.0, p.1 + self.0 * o.1 + self.1 * o.0)
    }

    pub fn over(self, d: f64) -> Twofold {
        let q = self.0 / d;
        let p = Twofold::product(q, d);
        Twofold::sum(q, ((self.0 - p.0) - p.1 + self.1) / d)
    }

    /// `ln((1 + r)/(1 - r))`, for `|r|` up to 1/3.
    pub fn ln_ratio(r: Twofold) -> Twofold {
        let square = r.times(r);
        let (mut power, mut sum) = (r, r);
        for k in (3..).step_by(2) {
            power = power.times(square);
            if power.0.abs() <= 1e-34 * r.0.abs() {
                break;
            }
            sum = sum.plus(power.over(f64::from(k)));
        }
        Twofold(2.0 * sum.0, 2.0 * sum.1)
    }
}

/// The logarithms of the numbers below [`TABLED`]: a phase `t ln k` keeps its digits only with more than a double has.
pub(super) fn logarithms() -> &'static [Twofold; TABLED] {
    static TABLE: OnceLock<[Twofold; TABLED]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut out = [Twofold(0.0, 0.0); TABLED];
        for n in 2..TABLED {
            // ln n - ln(n - 1)
            out[n] = out[n - 1].plus(Twofold::ln_ratio(Twofold(1.0, 0.0).over(2.0 * n as f64 - 1.0)));
        }
        out
    })
}

/// The smallest prime factor of each number below [`TABLED`].
const LEAST_FACTOR: [u16; TABLED] = {
    let mut out = [0u16; TABLED];
    let mut n = 2;
    while n < TABLED {
        let mut d = 2;
        while n % d != 0 {
            d += 1;
        }
        out[n] = d as u16;
        n += 1;
    }
    out
};

/// Riemann's zeta function over the whole plane.
pub(super) fn zeta(s: Cx) -> Cx {
    if s == ONE {
        return POLE;
    }
    if !s.is_finite() || s.im.abs() > 1e7 {
        return if s.re == f64::INFINITY { ONE } else { UNDEFINED };
    }
    if s.re < 0.0 {
        // The functional equation (DLMF 25.4.1).
        let t = ONE - s;
        if whole(s).is_some_and(|n| n % 2 == 0) {
            return ZERO;
        }
        if s.im.abs() < 20.0 && t.re < 100.0 {
            return pow(re(TAU), -t) * sin_pi_cx(s.scale(0.5)) * gamma(t) * zeta(t).scale(2.0);
        }
        if s.im == 0.0 {
            let size = (ln_gamma(t) - t.scale(TAU.ln())).exp();
            return size * zeta(t).scale(2.0 * sin_pi(0.5 * s.re));
        }
        return mirrored(s, |s| {
            let t = ONE - s;
            (ln_gamma(t) - t.scale(TAU.ln()) + ln_sin_pi(s.scale(0.5))).exp() * zeta(t).scale(2.0)
        });
    }
    if s.re > 60.0 {
        return ONE + re(2.0).powc(-s);
    }
    zeta_sum::<false>(s).0
}

/// Zeta, and with `SLOPE` its derivative, for `Re s >= 0` and `s` not 1, by the Euler-Maclaurin formula.
fn zeta_sum<const SLOPE: bool>(s: Cx) -> (Cx, Cx) {
    let n = zeta_cut(s) as usize;
    let logs = logarithms();
    let log = |k: usize| logs.get(k).copied().unwrap_or_else(|| Twofold((k as f64).ln(), 0.0));
    // k^-s is multiplicative: only primes need an exponential.
    let mut powers = vec![ONE; n + 1];
    let (mut sum, mut slope) = (ONE, ZERO);
    for k in 2..=n {
        let p = LEAST_FACTOR.get(k).map_or(k, |&p| p as usize);
        powers[k] = if p == k {
            let l = log(k);
            let phase = Twofold::product(s.im, l.0);
            Cx::polar((-s.re * l.0).exp(), -phase.0) * Cx::new(1.0, -(phase.1 + s.im * l.1))
        } else {
            powers[p] * powers[k / p]
        };
        if k < n {
            sum = sum + powers[k];
            if SLOPE {
                slope = slope - powers[k].scale(log(k).0);
            }
        }
    }
    let (rest, rest_slope) = zeta_tail::<SLOPE>(s, re(n as f64), powers[n], log(n).0);
    (sum + rest, slope + rest_slope)
}

/// Zeta and its derivative over the whole plane.
pub(super) fn zeta_and_slope(s: Cx) -> (Cx, Cx) {
    if s == ONE {
        return (POLE, POLE);
    }
    if !s.is_finite() || s.im.abs() > 1e7 {
        return if s.re == f64::INFINITY { (ONE, ZERO) } else { (UNDEFINED, UNDEFINED) };
    }
    if s.re > 60.0 {
        let term = |k: f64| re(k).powc(-s).scale(-k.ln());
        return (zeta(s), term(2.0) + term(3.0) + term(4.0));
    }
    if s.re >= 0.0 {
        let (value, slope) = zeta_sum::<true>(s);
        return (on_axis(s, value), on_axis(s, slope));
    }
    // The functional equation (DLMF 25.4.1), differentiated: with t = 1 - s,
    // zeta = 2 (2 pi)^-t Gamma(t) sin(pi s/2) zeta(t).
    let whole_slope = |s: Cx| {
        let t = ONE - s;
        let (value, slope) = zeta_and_slope(t);
        (t, value, value * (re(TAU.ln()) - digamma(t)) - slope)
    };
    let slope = if s.im.abs() < 20.0 && s.re > -99.0 || s.im == 0.0 {
        let (t, value, rest) = whole_slope(s);
        let half = s.scale(0.5);
        let front = if t.re < 100.0 { pow(re(TAU), -t) * gamma(t) } else { (ln_gamma(t) - t.scale(TAU.ln())).exp() };
        front * (sin_pi_cx(half) * rest + cos_pi_cx(half) * value.scale(FRAC_PI_2)).scale(2.0)
    } else {
        mirrored(s, |s| {
            let (t, value, rest) = whole_slope(s);
            let half = s.scale(0.5);
            (ln_gamma(t) - t.scale(TAU.ln()) + ln_sin_pi(half)).exp() * (rest + cot_pi(half) * value.scale(FRAC_PI_2)).scale(2.0)
        })
    };
    (zeta(s), on_axis(s, slope))
}

/// `cot(pi z)`
pub(super) fn cot_pi(z: Cx) -> Cx {
    if z.im.abs() > 10.0 { Cx::new(0.0, -z.im.signum()) } else { cos_pi_cx(z) / sin_pi_cx(z) }
}

/// Left of `Re s = 0`, where summing the growing powers would cancel: the
/// series in `1 - a` (DLMF 25.11.10) after moving `a` to within 1/2 of 1.
fn hurwitz_near_one(s: Cx, a: Cx) -> Cx {
    let shift = a.re.round() - 1.0;
    let near = a - re(shift);
    let mut moved = ZERO;
    for k in 0..shift.abs() as usize {
        let w = if shift < 0.0 { a } else { near } + re(k as f64);
        if w != ZERO {
            moved = moved + pow(w, -s);
        }
    }
    let h = ONE - near;
    let mut c = ONE;
    let mut sum = ZERO;
    for n in 0..200 {
        let at = s + re(n as f64);
        if at == ONE {
            // The pole of Zeta meets the zero of the coefficient.
            let sign = if n % 2 == 0 { -1.0 } else { 1.0 };
            let mut power = re(sign / n as f64);
            for _ in 0..n {
                power = power * h;
            }
            sum = sum + power;
            break;
        }
        let term = c * zeta(at);
        sum = sum + term;
        if at.re > 2.0 && term.abs() <= 1e-18 * sum.abs() {
            break;
        }
        c = c * at * h.scale(1.0 / (n + 1) as f64);
    }
    if shift < 0.0 { sum + moved } else { sum - moved }
}

/// `sum 1/(a + k)^s` and its continuation. NaN where `s` lies so far left that the sum has no digits left.
fn hurwitz(s: Cx, a: Cx) -> Cx {
    if s == ONE || whole(a).is_some_and(|n| n <= 0) && s.re > 0.0 {
        return POLE;
    }
    if !s.is_finite() || !a.is_finite() || s.im.abs() > 1e7 || a.re < -1e7 {
        return UNDEFINED;
    }
    if a == ONE {
        return zeta(s);
    }
    let cut = zeta_cut(s);
    if s.re < 0.0 && s.im.abs() < 4.0 && a.im.abs() < 0.3 && a.re < cut {
        return hurwitz_near_one(s, a);
    }
    let (mut w, mut sum, mut largest) = (a, ZERO, 0f64);
    while w.re < 1.0 || w.abs() < cut {
        // Where a + k is 0, its term is left out.
        if w != ZERO {
            let t = pow(w, -s);
            largest = largest.max(t.abs());
            sum = sum + t;
        }
        w = w + ONE;
    }
    let first = pow(w, -s);
    let tail = zeta_tail::<false>(s, w, first, 0.0).0;
    largest = largest.max((first * w).abs());
    let value = sum + tail;
    if largest * 1e-16 > 1e-7 * value.abs() && s.re < -2.0 { UNDEFINED } else { value }
}

/// `Li_s(z)`, on its cut `z > 1` as seen from below.
fn polylog(s: Cx, z: Cx) -> Cx {
    let order = whole(s);
    match order {
        Some(0) => return if z == ONE { POLE } else { z / (ONE - z) },
        Some(1) => return if z == ONE { POLE } else { -ln_above(ONE - z) },
        _ => {}
    }
    if z == ZERO {
        return ZERO;
    }
    if z == ONE {
        return if s.re > 1.0 { zeta(s) } else { POLE };
    }
    let value = if z.abs() <= 0.5 {
        let mut p = ONE;
        sum_series(|k| {
            p = p * z;
            p * pow(re(k as f64 + 1.0), -s)
        }, 400)
    } else if z.abs() > 2.0 {
        let l = ln_above(-z);
        match order.filter(|n| *n > 0) {
            Some(n) => {
                // Inversion: the value at 1/z and a polynomial in ln(-z).
                let over_factorial = |k: i64| l.powi(k as i32).scale(1.0 / gamma_real(k as f64 + 1.0));
                let rest = (1..=n / 2).fold(ZERO, |sum, k| {
                    let at_minus_one = -(1.0 - 2f64.powi(1 - 2 * k as i32)) * zeta(re(2.0 * k as f64)).re;
                    sum + over_factorial(n - 2 * k).scale(2.0 * at_minus_one)
                });
                rest - over_factorial(n) - polylog(s, ONE / z).scale(if n % 2 == 0 { 1.0 } else { -1.0 })
            }
            None => {
                // DLMF 25.13.3 read backwards.
                let t = ONE - s;
                let x = l / Cx::new(0.0, TAU);
                let quarter = (Cx::new(0.0, FRAC_PI_2) * t).exp();
                gamma(t) * pow(re(TAU), -t) * (quarter * hurwitz(t, re(0.5) + x) + hurwitz(t, re(0.5) - x) / quarter)
            }
        }
    } else {
        // The expansion in mu = ln z (DLMF 25.12.12), which converges for |mu| < 2 pi.
        let mu = ln_above(z);
        let mut p = ONE;
        let near = match order.filter(|n| *n > 0) {
            Some(n) => {
                let h: f64 = (1..n).map(|k| 1.0 / k as f64).sum();
                mu.powi(n as i32 - 1).scale(1.0 / gamma_real(n as f64)) * (re(h) - ln_above(-mu))
            }
            None => gamma(ONE - s) * ((s - ONE) * ln_above(-mu)).exp(),
        };
        near + sum_series(|k| {
            if k > 0 {
                p = p * mu.scale(1.0 / k as f64);
            }
            if order == Some(k as i64 + 1) { ZERO } else { p * zeta(s - re(k as f64)) }
        }, 160)
    };
    if z.im == 0.0 && z.re < 1.0 && s.im == 0.0 { on_axis(z, value) } else { value }
}

// ---------------------------------------------------------------------------------------------------------------------
// Error functions and the integrals of exponentials, sines and cosines

/// `erf z` by its Maclaurin series, whose terms do not cancel near the imaginary axis (DLMF 7.6.1).
fn erf_series(z: Cx) -> Cx {
    let z2 = z * z;
    let mut p = z;
    sum_series(|n| {
        if n > 0 {
            p = -p * z2.scale(1.0 / n as f64);
        }
        p.scale(1.0 / (2 * n + 1) as f64)
    }, 4000).scale(2.0 / SQRT_PI)
}

/// `erfc z` for `Re z > 0` (DLMF 7.9.1).
fn erfc_fraction(z: Cx) -> Cx {
    (-z * z).exp().scale(1.0 / SQRT_PI) * continued_fraction(|k| (if k == 1 { ONE } else { re((k - 1) as f64 / 2.0) }, z), 2000)
}

fn erf(z: Cx) -> Cx {
    if z.re < 0.0 {
        return -erf(-z);
    }
    if z.re > 1.5 {
        return ONE - erfc_fraction(z);
    }
    if z.im == 0.0 {
        // All terms positive (DLMF 7.6.2).
        let x2 = z.re * z.re;
        let (mut p, mut sum) = (z.re, z.re);
        for n in 1..100 {
            p *= 2.0 * x2 / (2 * n + 1) as f64;
            sum += p;
        }
        return re(2.0 / SQRT_PI * (-x2).exp() * sum);
    }
    erf_series(z)
}

fn erfc(z: Cx) -> Cx {
    if z.re > 1.5 { erfc_fraction(z) } else { ONE - erf(z) }
}

fn erfi(z: Cx) -> Cx {
    if z.im == 0.0 && z.re.abs() > 26.8 {
        return re(z.re.signum() * f64::INFINITY);
    }
    // -i erf(i z)
    let w = erf(Cx::new(-z.im, z.re));
    on_axis(z, Cx::new(w.im, -w.re))
}

fn inverse_erf(y: f64) -> f64 {
    let a = y.abs();
    if a >= 1.0 || y == 0.0 {
        return if a == 1.0 { y * f64::INFINITY } else if y == 0.0 { y } else { f64::NAN };
    }
    // A start good to 2 digits, from the shape of erf far out; then Halley's method, on the side that keeps the digits.
    let l = (-y * y).ln_1p();
    let c = 2.0 / (PI * 0.147) + 0.5 * l;
    let mut x = ((c * c - l / 0.147).sqrt() - c).sqrt();
    for _ in 0..4 {
        let off = if a > 0.5 { (1.0 - a) - erfc(re(x)).re } else { erf(re(x)).re - a };
        let step = off * 0.5 * SQRT_PI * (x * x).exp();
        x -= step / (1.0 + x * step);
    }
    x.copysign(y)
}

/// `S(z)` and `C(z)`, for `sin(pi t^2/2)` and `cos(pi t^2/2)`.
fn fresnel(z: Cx) -> (Cx, Cx) {
    if z.re < 0.0 || z.re == 0.0 && z.im < 0.0 {
        let (s, c) = fresnel(-z);
        return (-s, -c);
    }
    if z.abs() < 1.7 {
        // DLMF 7.6.4 and 7.6.6
        let a = (z * z).scale(FRAC_PI_2);
        let series = |start: usize| {
            let mut p = if start == 1 { a } else { ONE };
            z * sum_series(|n| {
                if n > 0 {
                    let k = (2 * n + start) as f64;
                    p = -p * a * a.scale(1.0 / (k * (k - 1.0)));
                }
                p.scale(1.0 / (4 * n + 2 * start + 1) as f64)
            }, 60)
        };
        return (series(1), series(0));
    }
    // C ± i S are error functions on the diagonals (DLMF 7.5.8).
    let half = 0.5 * SQRT_PI;
    let plus_i = Cx::new(0.5, 0.5) * erf(Cx::new(half, -half) * z);
    let minus_i = if z.im == 0.0 { plus_i.conj() } else { Cx::new(0.5, -0.5) * erf(Cx::new(half, half) * z) };
    ((plus_i - minus_i) * Cx::new(0.0, -0.5), (plus_i + minus_i).scale(0.5))
}

/// `sum z^k / (k k!)`
fn ein_series(z: Cx) -> Cx {
    let mut p = ONE;
    sum_series(|k| {
        let k = (k + 1) as f64;
        p = p * z.scale(1.0 / k);
        p.scale(1.0 / k)
    }, 1000)
}

/// The exponential integral `E1`, on its cut as seen from above (DLMF 6.6.2, 6.9.1, 6.12.1).
fn expint_e1(z: Cx) -> Cx {
    let r = z.abs();
    if r == 0.0 {
        return POLE;
    }
    if r <= 2.0 || r <= 40.0 && r + z.re <= 4.0 {
        return -re(EULER_GAMMA) - ln_above(z) - ein_series(-z);
    }
    if r > 40.0 && z.re < 0.0 {
        let mut p = ONE;
        let mut sum = ONE;
        for k in 1..=(r as usize).min(60) {
            p = -p * re(k as f64) / z;
            sum = sum + p;
        }
        let value = (-z).exp() / z * sum;
        return if z.im == 0.0 { Cx::new(value.re, -PI) } else { value };
    }
    (-z).exp() * continued_fraction(|k| {
        let j = (k - 1) as f64;
        (re(if k == 1 { 1.0 } else { -j * j }), z + re(2.0 * j + 1.0))
    }, 3000)
}

fn expint_ei(z: Cx) -> Cx {
    if z == ZERO {
        return re(f64::NEG_INFINITY);
    }
    if z.abs() <= 2.0 {
        let log = if z.im == 0.0 { re(z.re.abs().ln()) } else { z.ln() };
        return re(EULER_GAMMA) + log + ein_series(z);
    }
    let value = -expint_e1(-z);
    if z.im == 0.0 { re(value.re) } else { value + Cx::new(0.0, PI * z.im.signum()) }
}

pub(super) fn log_integral(z: Cx) -> Cx {
    if z == ZERO {
        return ZERO;
    }
    if z.im == 0.0 && z.re < 0.0 {
        return expint_ei(z.ln());
    }
    expint_ei(ln_above(z))
}

/// `Si(z)` and `Ci(z)`.
fn sine_cosine_integral(z: Cx) -> (Cx, Cx) {
    if z == ZERO {
        return (ZERO, re(f64::NEG_INFINITY));
    }
    if z.re < 0.0 {
        let (si, ci) = sine_cosine_integral(-z);
        return (-si, ci + Cx::new(0.0, if z.im < 0.0 { -PI } else { PI }));
    }
    if z.abs() <= 4.0 {
        // The odd and even terms of the exponential series (DLMF 6.6.5, 6.6.6).
        let z2 = z * z;
        let series = |start: usize| {
            let mut p = if start == 1 { z } else { -z2.scale(0.5) };
            sum_series(|n| {
                let k = (2 * n + start) as f64;
                if n > 0 {
                    p = -p * z2.scale(1.0 / (k * (k - 1.0)));
                }
                p.scale(1.0 / k)
            }, 60)
        };
        return (series(1), re(EULER_GAMMA) + ln_above(z) + series(2));
    }
    // DLMF 6.5.5 and 6.5.6
    let up = expint_e1(Cx::new(-z.im, z.re));
    let down = if z.im == 0.0 { up.conj() } else { expint_e1(Cx::new(z.im, -z.re)) };
    (re(FRAC_PI_2) + (up - down) * Cx::new(0.0, -0.5), (up + down).scale(-0.5))
}

// ---------------------------------------------------------------------------------------------------------------------
// Bessel and Airy functions

/// `K` of order `mu` and `mu + 1`, for `0 <= mu < 1` and every `z` but 0; the sign of a zero imaginary part chooses the side
/// of the cut.
///
/// The integral of `e^(-z cosh t) cosh(mu t)` (DLMF 10.32.9) over a path that turns with `z`, where the trapezoidal rule
/// converges exponentially; Hankel's expansion (DLMF 10.40.2) for large `z`.
fn bessel_k_pair(mu: f64, z: Cx) -> (Cx, Cx) {
    if z.abs() >= 25.0 {
        let front = (re(FRAC_PI_2) / z).sqrt() * (-z).exp();
        let expansion = |nu: f64| {
            let mut p = ONE;
            let mut sum = ONE;
            for k in 1..60 {
                let odd = (2 * k - 1) as f64;
                let next = p.scale((4.0 * nu * nu - odd * odd) / (8.0 * k as f64)) / z;
                if next.abs() >= p.abs() || next == ZERO {
                    break;
                }
                p = next;
                sum = sum + p;
            }
            front * sum
        };
        return (expansion(mu), expansion(mu + 1.0));
    }
    const STEP: f64 = 0.04;
    let angle = z.arg();
    let mut sums = (ZERO, ZERO);
    for j in 0..2000 {
        let u = j as f64 * STEP;
        let bend = u.tanh();
        let t = Cx::new(u, -angle * bend);
        let (e, g) = (t.exp(), t.scale(mu).exp());
        let (ei, gi) = (ONE / e, ONE / g);
        let (cosh, sinh) = ((e + ei).scale(0.5), (e - ei).scale(0.5));
        let (cosh_mu, sinh_mu) = ((g + gi).scale(0.5), (g - gi).scale(0.5));
        let weight = (-z * cosh).exp() * Cx::new(1.0, -angle * (1.0 - bend * bend)).scale(if j == 0 { 0.5 * STEP } else { STEP });
        let (a, b) = (weight * cosh_mu, weight * (cosh_mu * cosh + sinh_mu * sinh));
        sums = (sums.0 + a, sums.1 + b);
        if u > 1.0 && b.abs() <= 1e-18 * sums.1.abs() && a.abs() <= 1e-18 * sums.0.abs() {
            break;
        }
    }
    sums
}

/// Orders beyond this take too many steps of a recurrence.
const MAX_ORDER: f64 = 1e6;

fn steps_of(nu: f64) -> (f64, usize) {
    (nu - nu.floor(), nu.floor() as usize)
}

/// `(z/2)^nu / Gamma(nu+1) * sum (sign z^2/4)^k / (k! (nu+1)_k)`: `J` for sign -1, `I` for sign 1 (DLMF 10.2.2, 10.25.2).
fn bessel_series(nu: f64, z: Cx, sign: f64) -> Cx {
    let q = (z * z).scale(0.25 * sign);
    let mut p = ONE;
    let sum = sum_series(|k| {
        if k > 0 {
            p = p * q.scale(1.0 / (k as f64 * (nu + k as f64)));
        }
        p
    }, 4000);
    let half = z.scale(0.5);
    if nu <= 60.0 {
        let front = if nu.fract() == 0.0 { half.powi(nu as i32) } else { half.powc(re(nu)) };
        if front != ZERO || z == ZERO {
            return front * sum.scale(1.0 / gamma_real(nu + 1.0));
        }
    }
    (half.ln().scale(nu) - ln_gamma(re(nu + 1.0))).exp() * sum
}

/// `J` and `Y` for `nu >= 0` and `Re z >= 0`, `z` not 0.
fn bessel_jy(nu: f64, z: Cx) -> (Cx, Cx) {
    let (mu, n) = steps_of(nu);
    // The Hankel functions of the two lowest orders (DLMF 10.27.8).
    let (k0, k1) = bessel_k_pair(mu, Cx::new(z.im, -z.re));
    let c = Cx::new(0.0, -2.0 / PI);
    let h1 = (c * turn(-0.5 * mu) * k0, c * turn(-0.5 * (mu + 1.0)) * k1);
    let h2 = if z.im == 0.0 {
        (h1.0.conj(), h1.1.conj())
    } else {
        let (l0, l1) = bessel_k_pair(mu, Cx::new(-z.im, z.re));
        (-c * turn(0.5 * mu) * l0, -c * turn(0.5 * (mu + 1.0)) * l1)
    };
    let part = |a: Cx, b: Cx| ((a + b).scale(0.5), (a - b) * Cx::new(0.0, -0.5));
    let ((j0, y0), (j1, y1)) = (part(h1.0, h2.0), part(h1.1, h2.1));
    let upwards = |first: Cx, second: Cx| {
        let (mut at, mut above) = (first, second);
        for k in 1..=n {
            (at, above) = (above, above * re(2.0 * (mu + k as f64)) / z - at);
        }
        at
    };
    let j = if z.abs() < 2.0 || z.abs() < 2.0 * (nu + 1.0).sqrt() {
        bessel_series(nu, z, -1.0)
    } else if n == 0 {
        j0
    } else {
        // J shrinks: from the ratio at the top (DLMF 10.10.1) down to the known ones.
        let ratio = continued_fraction(|k| (if k == 1 { ONE } else { -ONE }, re(2.0 * (nu + k as f64)) / z), 200_000);
        let (mut above, mut at, mut top) = (ratio, ONE, ONE);
        for k in (1..=n).rev() {
            (above, at) = (at, at * re(2.0 * (mu + k as f64)) / z - above);
            if at.abs() > 1e200 {
                (above, at, top) = (above.scale(1e-200), at.scale(1e-200), top.scale(1e-200));
            }
        }
        if at.abs() >= above.abs() { top * (j0 / at) } else { top * (j1 / above) }
    };
    // Upwards is stable for Y on the axis, and off it for the Hankel function
    // that decays there: it grows with the order from the start.
    if z.im == 0.0 {
        (re(j.re), re(upwards(y0, y1).re))
    } else if n == 0 {
        (j, y0)
    } else if z.im > 0.0 {
        (j, (upwards(h1.0, h1.1) - j) * Cx::new(0.0, -1.0))
    } else {
        (j, (upwards(h2.0, h2.1) - j) * Cx::new(0.0, 1.0))
    }
}

fn order_of(nu: Cx) -> Option<f64> {
    (nu.im == 0.0 && nu.re.abs() <= MAX_ORDER).then_some(nu.re)
}

/// `J` and `Y` of any real order.
fn bessel_jy_at(nu: f64, z: Cx) -> (Cx, Cx) {
    if nu < 0.0 {
        // DLMF 10.4.7, solved for the negative order.
        let (j, y) = bessel_jy_at(-nu, z);
        let (c, s) = (cos_pi(-nu), sin_pi(-nu));
        let mix = |a: Cx, x: f64, b: Cx, y: f64| if y == 0.0 { a.scale(x) } else if x == 0.0 { b.scale(y) } else { a.scale(x) + b.scale(y) };
        return (mix(j, c, y, -s), mix(y, c, j, s));
    }
    if z.re >= 0.0 {
        return bessel_jy(nu, z);
    }
    // Half a turn (DLMF 10.11.1, 10.11.2).
    let (j, y) = bessel_jy(nu, -z);
    let m = if z.im < 0.0 { -1.0 } else { 1.0 };
    let twist = Cx::new(0.0, 2.0 * m);
    if nu.fract() == 0.0 {
        let sign = if nu % 2.0 == 0.0 { 1.0 } else { -1.0 };
        return (j.scale(sign), (y + twist * j).scale(sign));
    }
    (turn(m * nu) * j, turn(-m * nu) * y + twist.scale(cos_pi(nu)) * j)
}

fn bessel_j(nu: Cx, z: Cx) -> Cx {
    match order_of(nu) {
        Some(nu) if z == ZERO => if nu == 0.0 { ONE } else if nu > 0.0 || nu.fract() == 0.0 { ZERO } else { POLE },
        Some(nu) if z.is_finite() => bessel_jy_at(nu, z).0,
        _ => UNDEFINED,
    }
}

fn bessel_y(nu: Cx, z: Cx) -> Cx {
    match order_of(nu) {
        Some(nu) if z == ZERO => if nu == 0.0 { re(f64::NEG_INFINITY) } else { POLE },
        Some(nu) if z.is_finite() => bessel_jy_at(nu, z).1,
        _ => UNDEFINED,
    }
}

fn bessel_k(nu: Cx, z: Cx) -> Cx {
    let Some(nu) = order_of(nu).map(f64::abs).filter(|_| z.is_finite()) else { return UNDEFINED };
    if z == ZERO {
        return POLE;
    }
    let (mu, n) = steps_of(nu);
    if n > 0 && z.re < 0.0 {
        // DLMF 10.34.2: the recurrence is only stable on the right.
        let m = if z.im < 0.0 { -1.0 } else { 1.0 };
        return turn(-m * nu) * bessel_k(re(nu), -z) - Cx::new(0.0, m * PI) * bessel_i(re(nu), -z);
    }
    let (mut a, mut b) = bessel_k_pair(mu, if z.im == 0.0 { re(z.re) } else { z });
    for k in 1..=n {
        (a, b) = (b, b * re(2.0 * (mu + k as f64)) / z + a);
    }
    if z.im == 0.0 && z.re > 0.0 { re(a.re) } else { a }
}

fn bessel_i(nu: Cx, z: Cx) -> Cx {
    let Some(nu) = order_of(nu).filter(|_| z.is_finite()) else { return UNDEFINED };
    if nu < 0.0 && nu.fract() == 0.0 {
        return bessel_i(re(-nu), z);
    }
    if z == ZERO {
        return if nu == 0.0 { ONE } else if nu > 0.0 { ZERO } else { POLE };
    }
    if nu < 0.0 {
        // DLMF 10.27.2
        return bessel_i(re(-nu), z) + bessel_k(re(nu), z).scale(2.0 / PI * sin_pi(-nu));
    }
    if z.im == 0.0 && (z.re > 0.0 || nu.fract() == 0.0) {
        // Nothing cancels on the axis.
        return on_axis(z, bessel_series(nu, z, 1.0));
    }
    // DLMF 10.27.6
    mirrored(z, |z| turn(0.5 * nu) * bessel_jy_at(nu, Cx::new(z.im, -z.re)).0)
}

/// `Ai(0)`, `-Ai'(0)`
const AIRY: (f64, f64) = (0.355_028_053_887_817_2, 0.258_819_403_792_806_8);

/// The two solutions of `w'' = z w` with `(w, w')` of `(1, 0)` and `(0, 1)` at 0, and their slopes (DLMF 9.4).
fn airy_series(z: Cx) -> [Cx; 4] {
    let z3 = z * z * z;
    let run = |start: f64, first: Cx, slope: bool| {
        let mut p = first;
        sum_series(|k| {
            let n = start + 3.0 * k as f64;
            if k > 0 {
                p = p * z3.scale(1.0 / if slope { (n - 1.0) * (n - 3.0).max(1.0) } else { n * (n - 1.0) });
            }
            p
        }, 40)
    };
    // The slopes term by term: z^n/(...) becomes n z^(n-1)/(...).
    let f = run(0.0, ONE, false);
    let g = run(1.0, z, false);
    let f1 = run(3.0, (z * z).scale(0.5), true);
    let g1 = {
        let mut p = ONE;
        sum_series(|k| {
            let n = 3.0 * k as f64;
            if k > 0 {
                p = p * z3.scale(1.0 / (n * (n - 2.0)));
            }
            p
        }, 40)
    };
    [f, g, f1, g1]
}

/// `Ai(z)` and `Ai'(z)`.
fn airy_ai(z: Cx) -> (Cx, Cx) {
    if z.abs() <= 1.5 {
        let [f, g, f1, g1] = airy_series(z);
        return (f.scale(AIRY.0) - g.scale(AIRY.1), f1.scale(AIRY.0) - g1.scale(AIRY.1));
    }
    if z.arg().abs() > 2.0 * FRAC_PI_3 + 1e-9 {
        // The three rotated solutions add up to 0 (DLMF 9.2.12).
        let (w, v) = (turn(2.0 / 3.0), turn(-2.0 / 3.0));
        let ((a, a1), (b, b1)) = if z.im == 0.0 {
            let (a, a1) = airy_ai(z * w);
            ((a, a1), (a.conj(), a1.conj()))
        } else {
            (airy_ai(z * w), airy_ai(z * v))
        };
        return (on_axis(z, -(w * a + v * b)), on_axis(z, -(v * a1 + w * b1)));
    }
    // DLMF 9.6.2 and 9.6.3
    let root = z.sqrt();
    let mut zeta = (z * root).scale(2.0 / 3.0);
    if zeta.re < 0.0 && zeta.im * z.im <= 0.0 {
        // On the cut of K, reached from the side of z.
        zeta = Cx::new(zeta.re, zeta.re.abs() * 1e-300f64.copysign(z.im));
    }
    let ai = (root.scale(1.0 / 3f64.sqrt()) * bessel_k_pair(1.0 / 3.0, zeta).0).scale(1.0 / PI);
    let slope = (z * bessel_k_pair(2.0 / 3.0, zeta).0).scale(-1.0 / (PI * 3f64.sqrt()));
    (on_axis(z, ai), on_axis(z, slope))
}

/// `Bi(z)` and `Bi'(z)`.
fn airy_bi(z: Cx) -> (Cx, Cx) {
    let root = 3f64.sqrt();
    if z.abs() <= 1.5 {
        let [f, g, f1, g1] = airy_series(z);
        return ((f.scale(AIRY.0) + g.scale(AIRY.1)).scale(root), (f1.scale(AIRY.0) + g1.scale(AIRY.1)).scale(root));
    }
    // DLMF 9.2.10
    let (w, v) = (turn(2.0 / 3.0), turn(-2.0 / 3.0));
    let (a, a1) = airy_ai(z * w);
    let (b, b1) = if z.im == 0.0 { (a.conj(), a1.conj()) } else { airy_ai(z * v) };
    let sixth = |n: f64| turn(n / 6.0);
    (on_axis(z, sixth(1.0) * a + sixth(-1.0) * b), on_axis(z, sixth(5.0) * a1 + sixth(-5.0) * b1))
}

// ---------------------------------------------------------------------------------------------------------------------
// Orthogonal polynomials and spherical harmonics

/// The degree of a polynomial that a recurrence reaches.
fn degree(n: Cx) -> Option<i64> {
    whole(n).filter(|n| (0..=1_000_000).contains(n))
}

/// `p(n)` from `p(0) = 1`, `p(1)` and `p(k+1) = (a(k) p(k) - b(k) p(k-1))`.
fn recurrence(n: i64, first: Cx, step: impl Fn(f64) -> (Cx, f64)) -> Cx {
    if n == 0 {
        return ONE;
    }
    let (mut below, mut p) = (ONE, first);
    for k in 1..n {
        let (a, b) = step(k as f64);
        (below, p) = (p, a * p - below.scale(b));
    }
    p
}

fn legendre(n: Cx, x: Cx) -> Cx {
    // The degrees n and -n-1 are the same function.
    let n = if n.re < -0.5 { -n - ONE } else { n };
    match degree(n) {
        Some(n) => recurrence(n, x, |k| (x.scale((2.0 * k + 1.0) / (k + 1.0)), k / (k + 1.0))),
        None => hypergeometric(-n, n + ONE, ONE, (ONE - x).scale(0.5)),
    }
}

fn chebyshev_t(n: Cx, x: Cx) -> Cx {
    match degree(if n.re < 0.0 { -n } else { n }) {
        Some(n) => recurrence(n, x, |_| (x.scale(2.0), 1.0)),
        None => on_unit(x, (n * arc_cos(x)).cos()),
    }
}

fn chebyshev_u(n: Cx, x: Cx) -> Cx {
    if n == re(-1.0) {
        return ZERO;
    }
    if n.re < -1.0 && whole(n).is_some() {
        return -chebyshev_u(-n - re(2.0), x);
    }
    match degree(n) {
        Some(n) => recurrence(n, x.scale(2.0), |_| (x.scale(2.0), 1.0)),
        None if x == ONE => n + ONE,
        None => {
            let angle = arc_cos(x);
            on_unit(x, ((n + ONE) * angle).sin() / angle.sin())
        }
    }
}

fn arc_cos(x: Cx) -> Cx {
    if x.im == 0.0 && x.re.abs() <= 1.0 {
        return re(x.re.acos());
    }
    let root = (ONE - x * x).sqrt();
    -Cx::I * (x + Cx::I * root).ln()
}

/// Functions of `arccos x` with a real value for `x > -1`.
fn on_unit(x: Cx, value: Cx) -> Cx {
    if x.re > -1.0 { on_axis(x, value) } else { value }
}

fn hermite(n: Cx, x: Cx) -> Cx {
    degree(n).map_or(UNDEFINED, |n| recurrence(n, x.scale(2.0), |k| (x.scale(2.0), 2.0 * k)))
}

fn laguerre(n: Cx, a: Cx, x: Cx) -> Cx {
    let Some(n) = degree(n) else { return UNDEFINED };
    if n == 0 {
        return ONE;
    }
    let (mut below, mut p) = (ONE, ONE + a - x);
    for k in 1..n {
        let k = k as f64;
        (below, p) = (p, ((re(2.0 * k + 1.0) + a - x) * p - (re(k) + a) * below).scale(1.0 / (k + 1.0)));
    }
    p
}

/// `P(l, m)` with `s = sqrt(1 - x^2)`, scaled so that its square integrates to `1/(2 pi)` over -1..1; the Condon-Shortley
/// sign is in it. Scaled values neither overflow nor vanish.
fn legendre_scaled(l: i64, m: i64, x: Cx, s: Cx) -> Cx {
    let mut p = re((1.0 / (4.0 * PI)).sqrt());
    for k in 1..=m {
        p = -p * s.scale((1.0 + 0.5 / k as f64).sqrt());
    }
    let mut below = ZERO;
    let m2 = (m * m) as f64;
    for l in m + 1..=l {
        let l2 = (l * l) as f64;
        let k2 = ((l - 1) * (l - 1)) as f64;
        let (a, b) = (((4.0 * l2 - 1.0) / (l2 - m2)).sqrt(), ((k2 - m2) / (4.0 * k2 - 1.0)).max(0.0).sqrt());
        (below, p) = (p, (x * p - below.scale(b)).scale(a));
    }
    p
}

fn orders(l: Cx, m: Cx) -> Option<(i64, i64)> {
    Some((degree(l).filter(|l| *l <= 100_000)?, whole(m)?))
}

/// The associated function of DLMF 14.3.1 with the Condon-Shortley sign, for `-1 <= x <= 1` and beyond.
fn legendre_associated(l: Cx, m: Cx, x: Cx) -> Cx {
    let Some((l, m)) = orders(l, m) else { return UNDEFINED };
    if m.abs() > l {
        return ZERO;
    }
    let value = legendre_scaled(l, m.abs(), x, (ONE - x * x).sqrt());
    let ratio = ln_gamma(re((l + m) as f64 + 1.0)).re - ln_gamma(re((l - m) as f64 + 1.0)).re;
    let sign = if m < 0 && m % 2 != 0 { -1.0 } else { 1.0 };
    value.scale(sign * (4.0 * PI / (2 * l + 1) as f64).sqrt() * (0.5 * ratio).exp())
}

fn spherical_harmonic(l: Cx, m: Cx, theta: Cx, phi: Cx) -> Cx {
    let Some((l, m)) = orders(l, m) else { return UNDEFINED };
    if m.abs() > l {
        return ZERO;
    }
    let p = legendre_scaled(l, m.abs(), theta.cos(), theta.sin());
    let sign = if m < 0 && m % 2 != 0 { -1.0 } else { 1.0 };
    (Cx::I * phi.scale(m as f64)).exp() * p.scale(sign)
}

// ---------------------------------------------------------------------------------------------------------------------
// Elliptic integrals, Lambert's W, the hypergeometric function

/// `K(m)` and `E(m)` by the arithmetic-geometric mean (DLMF 19.8).
fn elliptic(m: Cx) -> (Cx, Cx) {
    if m == ONE {
        return (POLE, ONE);
    }
    if m.re < 0.0 {
        // DLMF 19.7.2: a parameter whose digits do not cancel.
        let root = (ONE - m).sqrt();
        let (k, e) = elliptic(m / (m - ONE));
        return (k / root, e * root);
    }
    let (mut a, mut b) = (ONE, (ONE - m).sqrt());
    let (mut sum, mut weight) = (m.scale(0.5), 0.5);
    for _ in 0..40 {
        let c = (a - b).scale(0.5);
        (a, b) = ((a + b).scale(0.5), (a * b).sqrt());
        weight *= 2.0;
        sum = sum + (c * c).scale(weight);
        if c.abs() <= 1e-9 * a.abs() {
            break;
        }
    }
    let k = re(FRAC_PI_2) / (a + b).scale(0.5);
    (k, k * (ONE - sum))
}

/// Branch `k` of the inverse of `w e^w`, by Halley's method.
pub(super) fn lambert(k: Cx, z: Cx) -> Cx {
    let Some(k) = whole(k) else { return UNDEFINED };
    if z == ZERO {
        return if k == 0 { ZERO } else { re(f64::NEG_INFINITY) };
    }
    if !z.is_finite() {
        return if k == 0 && z.im == 0.0 && z.re > 0.0 { z } else { UNDEFINED };
    }
    let z = if z.im == 0.0 { re(z.re) } else { z };
    // The three branches that meet at -1/e share a square root there.
    let from_corner = z + re((-1f64).exp());
    let meets = k == 0 || k == -1 && z.im >= 0.0 || k == 1 && z.im < 0.0;
    let is_real = z.im == 0.0 && (k == 0 && from_corner.re >= 0.0 || k == -1 && from_corner.re >= 0.0 && z.re < 0.0);
    let mut w = if meets && from_corner.abs() < 0.3 {
        let p = from_corner.scale(2.0 * E).sqrt();
        let p = if k == 0 { p } else { -p };
        if p.abs() < 1e-8 {
            return p - ONE;
        }
        // 1/e is a double only nearly, so close by the series says more than the iteration.
        let series = -ONE + p - (p * p).scale(1.0 / 3.0) + (p * p * p).scale(11.0 / 72.0) - p.powi(4).scale(43.0 / 540.0) + p.powi(5).scale(769.0 / 17280.0);
        if p.abs() < 1e-3 {
            return if is_real { re(series.re) } else { series };
        }
        series
    } else if k == 0 && z.abs() < 3.0 {
        let l = (ONE + z).ln();
        if l.is_finite() { l * (ONE - (ONE + l).ln() / (re(2.0) + l)) } else { Cx::new(-0.3, 1.3) }
    } else {
        let l = z.ln() + Cx::new(0.0, TAU * k as f64);
        if is_real && k == -1 {
            // On (-1/e, 0) the lower branch is real: w = ln(-z) - ln(-w).
            let l = (-z.re).ln();
            re(l - (-l).ln())
        } else {
            l - l.ln()
        }
    };
    for _ in 0..60 {
        // Halley's step, divided by e^w so that nothing overflows.
        let off = w - z * (-w).exp();
        let w1 = w + ONE;
        let step = off / (w1 - (w + re(2.0)) * off / w1.scale(2.0));
        if !step.is_finite() {
            break;
        }
        w = w - step;
        if step.abs() <= 1e-16 * w.abs() {
            break;
        }
    }
    if is_real { re(w.re) } else { w }
}

/// Gauss' function: its series where that converges fast, and from there Taylor steps along a path to `z`, each from the
/// hypergeometric differential equation (DLMF 15.10.1). On the cut `z > 1` as seen from below.
fn hypergeometric(a: Cx, b: Cx, c: Cx, z: Cx) -> Cx {
    let nonpositive = |x: Cx| whole(x).filter(|n| *n <= 0);
    let length = nonpositive(a).into_iter().chain(nonpositive(b)).max();
    if nonpositive(c).is_some_and(|c| length.is_none_or(|n| n < c)) {
        return POLE;
    }
    let series = |z: Cx, a: Cx, most: usize| {
        let (mut p, mut q) = (ONE, ZERO);
        let value = sum_series(|k| {
            let j = re(k as f64);
            if k > 0 {
                let i = re((k - 1) as f64);
                p = p * (a + i) * (b + i) / ((c + i) * j) * z;
            }
            q = q + p * j;
            p
        }, most);
        (value, q / z)
    };
    if z == ZERO {
        return ONE;
    }
    if let Some(n) = length {
        let mut p = ONE;
        return (0..-n).fold(ONE, |sum, k| {
            let i = re(k as f64);
            p = p * (a + i) * (b + i) / ((c + i) * (i + ONE)) * z;
            sum + p
        });
    }
    let real_line = a.im == 0.0 && b.im == 0.0 && c.im == 0.0 && z.im == 0.0 && z.re <= 1.0;
    if z == ONE {
        // DLMF 15.4.20
        let d = c - a - b;
        return if d.re > 0.0 { gamma(c) * gamma(d) / (gamma(c - a) * gamma(c - b)) } else { POLE };
    }
    if z.re < 0.0 && z.abs() > 0.5 && z.re < z.im.abs() {
        // DLMF 15.8.1 brings the left half plane near.
        let y = z / (z - ONE);
        if y.abs() < 1.0 {
            let value = (-a * (ONE - z).ln()).exp() * hypergeometric(a, c - b, c, y);
            return if real_line { re(value.re) } else { value };
        }
    }
    if z.abs() <= 0.5 {
        let value = series(z, a, 2000).0;
        return if real_line { re(value.re) } else { value };
    }
    let angle = z.arg();
    let mut path = Vec::with_capacity(2);
    let start = if z.abs() > 0.95 && angle.abs() < 1.0 {
        // Around the singular point at 1, on the side of z.
        let side = if z.im > 0.0 { 1.0 } else { -1.0 };
        path.push(Cx::polar(z.abs(), side));
        Cx::polar(0.45, side)
    } else {
        z.scale(0.45 / z.abs())
    };
    path.push(z);
    let (mut at, (mut f, mut slope)) = (start, series(start, a, 2000));
    for target in path {
        while at != target {
            let reach = 0.45 * at.abs().min((at - ONE).abs());
            let left = target - at;
            let h = if left.abs() <= reach { left } else { left.scale(reach / left.abs()) };
            let (p0, p1) = (at * (ONE - at), ONE - at.scale(2.0));
            let (q0, ab1) = (c - (a + b + ONE) * at, a + b + ONE);
            // The coefficients of the Taylor series, with the powers of h in them.
            let (mut u, mut v) = (f, slope * h);
            let (mut sum, mut dsum) = (u + v, v);
            let mut quiet = 0;
            for k in 0..400 {
                let j = k as f64;
                let next = (v * h * (p1.scale(j) + q0).scale(j + 1.0) - u * h * h * (re(j * (j - 1.0)) + ab1.scale(j) + a * b)).scale(-1.0 / ((j + 1.0) * (j + 2.0))) / p0;
                (u, v) = (v, next);
                sum = sum + v;
                dsum = dsum + v.scale(j + 2.0);
                quiet = if v.abs() * (j + 2.0) <= 1e-17 * (sum.abs() + dsum.abs()) { quiet + 1 } else { 0 };
                if quiet == 3 {
                    break;
                }
            }
            (f, slope) = (sum, dsum / h);
            at = if h == left { target } else { at + h };
            if !f.is_finite() {
                return UNDEFINED;
            }
        }
    }
    if real_line { re(f.re) } else { f }
}

// ---------------------------------------------------------------------------------------------------------------------
// Enclosures

/// `x` with room for the error of the functions above, which is far below this.
fn around(x: f64) -> Option<Interval> {
    let room = 1e-12 * x.abs() + f64::MIN_POSITIVE;
    Interval::new(x - room, x + room)
}

/// The values of an increasing function; `f(hi)..f(lo)` for a decreasing one.
fn monotone(f: impl Fn(f64) -> f64, x: Interval) -> Option<Interval> {
    Some(around(f(x.lo()))?.hull(around(f(x.hi()))?))
}

/// The values of a function whose slope is at most 1: those at the middle and as far to both sides as the argument goes.
fn gentle(f: impl Fn(f64) -> f64, x: Interval, bound: f64) -> Option<Interval> {
    let (y, r) = (f(x.midpoint()), x.radius() * (1.0 + 1e-12) + 1e-11);
    let bounds = Interval::new(-bound, bound)?;
    if r.is_finite() && y.is_finite() { Interval::new(y - r, y + r)?.intersect(bounds) } else { Some(bounds) }
}

fn gamma_enclosure(x: Interval) -> Option<Interval> {
    // The one minimum on the positive axis.
    const LOWEST: (f64, f64) = (1.461_632_144_968_362_3, 0.885_603_194_410_888_7);
    if x.lo() <= 0.0 || x.hi() > 170.0 {
        return None;
    }
    let ends = monotone(gamma_real, x)?;
    if x.contains(LOWEST.0) { Some(ends.hull(around(LOWEST.1)?)) } else { Some(ends) }
}

fn on_real(f: fn(Cx) -> Cx) -> impl Fn(f64) -> f64 {
    move |x| real(f(re(x)))
}

// ---------------------------------------------------------------------------------------------------------------------
// The functions as the language sees them

macro_rules! numeric_fn {
    ($name:literal, |$z:ident: $n:literal| $body:expr) => {
        numeric_fn!($name, |$z: $n| $body, None)
    };
    ($name:literal, |$z:ident: $n:literal| $body:expr, $interval:expr) => {
        NumericFn {
            name: $name,
            arity: $n,
            real: |x| {
                let mut $z = [Cx::real(0.0); $n];
                $z.iter_mut().zip(x).for_each(|(z, x)| *z = Cx::real(*x));
                crate::stdlib::special::real($body)
            },
            complex: Some(|$z| $body),
            interval: $interval,
        }
    };
}

pub(super) use numeric_fn;

/// A name with two numbers of arguments has an entry for each.
static NUMERIC: &[NumericFn] = &[
    numeric_fn!("Gamma", |z: 1| gamma(z[0]), Some(|x| gamma_enclosure(x[0]))),
    numeric_fn!("Gamma", |z: 2| gamma_upper(z[0], z[1])),
    numeric_fn!("LogGamma", |z: 1| ln_gamma(z[0])),
    numeric_fn!("PolyGamma", |z: 1| digamma(z[0]), Some(|x| if x[0].lo() > 0.0 { monotone(on_real(digamma), x[0]).and_then(|y| Interval::new(y.lo() - 1e-12, y.hi() + 1e-12)) } else { None })),
    numeric_fn!("PolyGamma", |z: 2| polygamma(z[0], z[1])),
    numeric_fn!("Beta", |z: 2| beta(z[0], z[1])),
    numeric_fn!("Factorial", |z: 1| factorial_of(z[0]), Some(|x| gamma_enclosure(x[0] + Interval::point(1.0)))),
    numeric_fn!("Factorial2", |z: 1| factorial2(z[0])),
    numeric_fn!("Binomial", |z: 2| binomial(z[0], z[1])),
    numeric_fn!("Pochhammer", |z: 2| pochhammer(z[0], z[1])),
    numeric_fn!("Zeta", |z: 1| zeta(z[0])),
    numeric_fn!("Zeta", |z: 2| hurwitz(z[0], z[1])),
    numeric_fn!("HurwitzZeta", |z: 2| hurwitz(z[0], z[1])),
    numeric_fn!("PolyLog", |z: 2| polylog(z[0], z[1])),
    numeric_fn!("Erf", |z: 1| erf(z[0]), Some(|x| monotone(on_real(erf), x[0]))),
    numeric_fn!("Erfc", |z: 1| erfc(z[0]), Some(|x| monotone(on_real(erfc), x[0]))),
    numeric_fn!("Erfi", |z: 1| erfi(z[0])),
    NumericFn { name: "InverseErf", arity: 1, real: |x| inverse_erf(x[0]), complex: None, interval: None },
    numeric_fn!("FresnelS", |z: 1| fresnel(z[0]).0, Some(|x| gentle(on_real(|z| fresnel(z).0), x[0], 0.72))),
    numeric_fn!("FresnelC", |z: 1| fresnel(z[0]).1, Some(|x| gentle(on_real(|z| fresnel(z).1), x[0], 0.78))),
    numeric_fn!("SinIntegral", |z: 1| sine_cosine_integral(z[0]).0, Some(|x| gentle(on_real(|z| sine_cosine_integral(z).0), x[0], 1.852))),
    numeric_fn!("CosIntegral", |z: 1| sine_cosine_integral(z[0]).1),
    numeric_fn!("ExpIntegralEi", |z: 1| expint_ei(z[0])),
    numeric_fn!("LogIntegral", |z: 1| log_integral(z[0])),
    numeric_fn!("BesselJ", |z: 2| bessel_j(z[0], z[1]), Some(|x| {
        // |J_n| and its slope are at most 1 for a whole order.
        let n = x[0].lo();
        if n == x[0].hi() && n.fract() == 0.0 { gentle(|t| real(bessel_j(re(n), re(t))), x[1], 1.0) } else { None }
    })),
    numeric_fn!("BesselY", |z: 2| bessel_y(z[0], z[1])),
    numeric_fn!("BesselI", |z: 2| bessel_i(z[0], z[1])),
    numeric_fn!("BesselK", |z: 2| bessel_k(z[0], z[1])),
    numeric_fn!("AiryAi", |z: 1| airy_ai(z[0]).0),
    numeric_fn!("AiryBi", |z: 1| airy_bi(z[0]).0),
    numeric_fn!("AiryAiPrime", |z: 1| airy_ai(z[0]).1),
    numeric_fn!("AiryBiPrime", |z: 1| airy_bi(z[0]).1),
    numeric_fn!("LegendreP", |z: 2| legendre(z[0], z[1])),
    numeric_fn!("LegendreP", |z: 3| legendre_associated(z[0], z[1], z[2])),
    numeric_fn!("ChebyshevT", |z: 2| chebyshev_t(z[0], z[1])),
    numeric_fn!("ChebyshevU", |z: 2| chebyshev_u(z[0], z[1])),
    numeric_fn!("HermiteH", |z: 2| hermite(z[0], z[1])),
    numeric_fn!("LaguerreL", |z: 2| laguerre(z[0], ZERO, z[1])),
    numeric_fn!("LaguerreL", |z: 3| laguerre(z[0], z[1], z[2])),
    numeric_fn!("SphericalHarmonicY", |z: 4| spherical_harmonic(z[0], z[1], z[2], z[3])),
    numeric_fn!("EllipticK", |z: 1| elliptic(z[0]).0, Some(|x| if x[0].hi() < 1.0 { monotone(on_real(|m| elliptic(m).0), x[0]) } else { None })),
    numeric_fn!("EllipticE", |z: 1| elliptic(z[0]).1, Some(|x| if x[0].hi() <= 1.0 { monotone(on_real(|m| elliptic(m).1), x[0]) } else { None })),
    numeric_fn!("LambertW", |z: 1| lambert(ZERO, z[0]), Some(|x| if x[0].lo() >= 0.0 { monotone(on_real(|z| lambert(ZERO, z)), x[0]) } else { None })),
    numeric_fn!("LambertW", |z: 2| lambert(z[0], z[1])),
    numeric_fn!("Hypergeometric2F1", |z: 4| hypergeometric(z[0], z[1], z[2], z[3])),
];

pub const MODULE: Module = Module { register, numeric: NUMERIC, derivatives: DERIVATIVES, partials: PARTIALS };

/// `n!! = 2^(n/2 + (1 - cos(pi n))/4) pi^((cos(pi n) - 1)/4) Gamma(n/2 + 1)`
fn factorial2(z: Cx) -> Cx {
    if let Some(n) = whole(z).filter(|n| (-1..=310).contains(n)) {
        return re((1..=n).rev().step_by(2).fold(1.0, |p, k| p * k as f64));
    }
    let c = cos_pi_cx(z);
    let half = z.scale(0.5);
    let two = (half + (ONE - c).scale(0.25)).scale(LN_2).exp();
    let pi = ((c - ONE).scale(0.25 * PI.ln())).exp();
    let g = gamma(half + ONE);
    if g.is_finite() { on_axis(z, two * pi * g) } else { g }
}

/// A function value for a complex double.
fn from_cx(z: Cx) -> Option<Expr> {
    if z == POLE {
        return Some(complex_infinity());
    }
    (!z.re.is_nan() && !z.im.is_nan()).then(|| Expr::complex(z))
}

pub(super) fn complex_infinity() -> Expr {
    Expr::sym("ComplexInfinity")
}

/// The value for numbers of which one at least is inexact; `None` for exact and symbolic arguments.
pub(super) fn inexact(functions: &[NumericFn], name: &str, args: &[Expr]) -> Outcome {
    if !args.iter().all(Expr::is_number) || !args.iter().any(|a| matches!(a, Expr::Real(_) | Expr::Complex(..) | Expr::Interval(_))) {
        return Ok(None);
    }
    let Some(f) = functions.iter().find(|f| f.name == name && f.arity == args.len()) else { return Ok(None) };
    if args.iter().any(|a| matches!(a, Expr::Interval(_))) {
        let boxes: Option<Vec<Interval>> = args.iter().map(crate::expr::numeric::enclose).collect();
        return match boxes.zip(f.interval).and_then(|(boxes, f)| f(&boxes)) {
            Some(y) => Ok(Some(Expr::Interval(y))),
            None => Err(MathsError::Domain(format!("{name} has no enclosure over these arguments"))),
        };
    }
    if let Some(x) = args.iter().map(Expr::to_f64).collect::<Option<Vec<_>>>() {
        let y = (f.real)(&x);
        if !y.is_nan() {
            return Ok(Some(Expr::Real(y)));
        }
    }
    let z: Vec<Cx> = args.iter().map(|a| if let Expr::Complex(x, y) = a { Cx::new(*x, *y) } else { re(a.to_f64().unwrap_or(f64::NAN)) }).collect();
    Ok(f.complex.and_then(|f| from_cx(f(&z))))
}

fn call(name: &str, args: impl Into<std::sync::Arc<[Expr]>>) -> Expr {
    Expr::call(name, args)
}

fn pi() -> Expr {
    Expr::sym("Pi")
}

fn int(n: i64) -> Expr {
    Expr::int(n)
}

fn half() -> Expr {
    Expr::ratio(1, 2)
}

fn square(x: Expr) -> Result<Expr> {
    power(x, int(2))
}

fn exp(x: Expr) -> Result<Expr> {
    power(Expr::sym("E"), x)
}

fn is_infinity(x: &Expr) -> bool {
    x.is_sym("Infinity")
}

/// `-x`, for an `x` that is written with a minus.
fn flipped(x: &Expr) -> Option<Expr> {
    let negative = x.is_negative() || matches!(x.args_of("Times"), Some([c, ..]) if c.is_negative());
    negative.then(|| negate(x.clone()))
}

/// `f(-x) = -f(x)`, evaluated.
fn odd(env: &mut Env, name: &str, x: &Expr) -> Outcome {
    match flipped(x) {
        Some(y) => Ok(Some(negate(env.apply(&Expr::sym(name), vec![y])?))),
        None => Ok(None),
    }
}

pub(super) fn small_int(x: &Expr) -> Option<i64> {
    if let Expr::Int(n) = x { n.to_i64() } else { None }
}

/// `n` for `n + 1/2`.
fn half_integer(x: &Expr) -> Option<i64> {
    match x {
        Expr::Rat(r) if r.den().to_i64() == Some(2) => Some((r.num().to_i64()? - 1).div_euclid(2)),
        _ => None,
    }
}

/// `n!` with the fuel its size takes.
fn paid_factorial(env: &mut Env, n: i64) -> Result<Expr> {
    let n = n as u64;
    env.charge(n.saturating_mul(n) / 64 + 1)?;
    Ok(Expr::Int(factorial(n)))
}

fn rat(r: BigRat) -> Expr {
    Expr::rat(r)
}

fn exact_gamma(env: &mut Env, x: &Expr) -> Outcome {
    if is_infinity(x) {
        return Ok(Some(x.clone()));
    }
    if let Expr::Int(n) = x {
        return match n.to_i64() {
            _ if !n.is_positive() => Ok(Some(complex_infinity())),
            Some(n) => paid_factorial(env, n - 1).map(Some),
            None => Err(MathsError::OutOfFuel),
        };
    }
    let Some(n) = half_integer(x).filter(|n| n.abs() <= 10_000) else { return Ok(None) };
    // (1/2)(3/2)...(n - 1/2) times Sqrt[Pi], or divided by the factors from n + 1/2 up to -1/2.
    env.charge((n * n) as u64 / 64 + 1)?;
    let product = |from: i64, to: i64| (from..to).fold(BigInt::one(), |p, k| p * BigInt::from_i64(2 * k + 1));
    let two = BigInt::one() << n.unsigned_abs() as usize;
    let factor = if n >= 0 { BigRat::new(product(0, n), two)? } else { BigRat::new(two, product(n, 0))? };
    times([rat(factor), sqrt(pi())?]).map(Some)
}

fn exact_factorial2(env: &mut Env, x: &Expr) -> Outcome {
    let Expr::Int(n) = x else { return Ok(None) };
    if !n.is_positive() {
        return Ok(match n.to_i64() {
            Some(0 | -1) => Some(Expr::one()),
            _ if n.is_even() => Some(complex_infinity()),
            // (-n)!! = (-1)^((n-1)/2) / (n-2)!!
            Some(m) => {
                let below = env.apply(&Expr::sym("Factorial2"), vec![int(-m - 2)])?;
                Some(divide(int(if (-m - 1) / 2 % 2 == 0 { 1 } else { -1 }), below)?)
            }
            None => None,
        });
    }
    let n = n.to_i64().ok_or(MathsError::OutOfFuel)?;
    env.charge((n as u64).saturating_mul(n as u64) / 128 + 1)?;
    Ok(Some(Expr::Int((1..=n).rev().step_by(2).fold(BigInt::one(), |p, k| p * BigInt::from_i64(k)))))
}

/// `n (n-1) ... (n-k+1) / k!`
fn falling(env: &mut Env, n: &BigRat, k: i64) -> Result<Expr> {
    let bits = n.bit_len() as u64 + 32;
    env.charge((k as u64).saturating_mul(k as u64).saturating_mul(bits) / 2048 + 1)?;
    let mut value = BigRat::one();
    for i in 0..k {
        value = (&(&value * &(n - &BigRat::from_i64(i)))).div(&BigRat::from_i64(i + 1))?;
    }
    Ok(rat(value))
}

fn exact_binomial(env: &mut Env, n: &Expr, k: &Expr) -> Outcome {
    if let (Expr::Int(top), Expr::Int(bottom)) = (n, k) {
        if top.is_negative() {
            // Extended by its symmetries to negative rows.
            let (row, column, sign) = if !bottom.is_negative() {
                (bottom - top - BigInt::one(), bottom.clone(), bottom.is_even())
            } else if bottom <= top {
                (-bottom - BigInt::one(), top - bottom, (top - bottom).is_even())
            } else {
                return Ok(Some(Expr::zero()));
            };
            let value = exact_binomial(env, &Expr::Int(row), &Expr::Int(column))?;
            return Ok(value.map(|v| if sign { v } else { negate(v) }));
        }
        if bottom.is_negative() || bottom > top {
            return Ok(Some(Expr::zero()));
        }
        let k = bottom.clone().min(top - bottom).to_i64().ok_or(MathsError::OutOfFuel)?;
        env.charge((k as u64).saturating_mul(k as u64).saturating_mul(top.bit_len() as u64) / 2048 + 1)?;
        // Every partial product is itself a binomial coefficient, so each division is exact.
        let value = (0..k).fold(BigInt::one(), |v, i| v * (top - BigInt::from_i64(i)) / BigInt::from_i64(i + 1));
        return Ok(Some(Expr::Int(value)));
    }
    if n == k && !n.is_number() {
        return Ok(Some(Expr::one()));
    }
    let Some(k) = small_int(k) else { return Ok(None) };
    Ok(match k {
        _ if k < 0 => Some(Expr::zero()),
        0 => Some(Expr::one()),
        1 => Some(n.clone()),
        2 if n.as_rat().is_none() => Some(times([half(), n.clone(), minus(n.clone(), Expr::one())?])?),
        _ => match n.as_rat() {
            Some(n) => Some(falling(env, &n, k)?),
            None => None,
        },
    })
}

fn exact_pochhammer(env: &mut Env, a: &Expr, n: &Expr) -> Outcome {
    let Some(n) = small_int(n) else { return Ok(None) };
    if n < 0 {
        // 1/((a-1)(a-2)...(a+n))
        let start = plus([a.clone(), int(n)])?;
        let below = env.apply(&Expr::sym("Pochhammer"), vec![start, int(-n)])?;
        return Ok(Some(if below.is_zero() { complex_infinity() } else { divide(Expr::one(), below)? }));
    }
    env.charge((n as u64).saturating_mul(n as u64) / 64 + 1)?;
    if let Some(a) = a.as_rat() {
        return Ok(Some(rat((0..n).fold(BigRat::one(), |p, i| &p * &(&a + &BigRat::from_i64(i))))));
    }
    if n > 64 {
        return Ok(None);
    }
    let factors = (0..n).map(|i| plus([a.clone(), int(i)])).collect::<Result<Vec<_>>>()?;
    times(factors).map(Some)
}

fn exact_digamma(env: &mut Env, x: &Expr) -> Outcome {
    let gamma = || negate(Expr::sym("EulerGamma"));
    if let Expr::Int(n) = x {
        let Some(n) = n.to_i64().filter(|n| *n <= 100_000) else { return Ok(None) };
        if n <= 0 {
            return Ok(Some(complex_infinity()));
        }
        env.charge((n * n) as u64 / 256 + 1)?;
        return plus([gamma(), rat(harmonic(n as u64 - 1, 1))]).map(Some);
    }
    // psi(n + 1/2) from psi(1/2) = -EulerGamma - 2 Log[2]
    let Some(n) = half_integer(x).filter(|n| (0..=1000).contains(n)) else { return Ok(None) };
    let steps = (0..n).fold(BigRat::zero(), |s, k| BigRat::from_ratio(2, 2 * k + 1).map_or_else(BigRat::zero, |t| &s + &t));
    plus([gamma(), times([int(-2), call("Log", [int(2)])])?, rat(steps)]).map(Some)
}

fn exact_polygamma(env: &mut Env, n: &Expr, x: &Expr) -> Outcome {
    let Some(n) = small_int(n).filter(|n| (0..=1000).contains(n)) else { return Ok(None) };
    if n == 0 {
        return env.apply(&Expr::sym("PolyGamma"), vec![x.clone()]).map(Some);
    }
    let Some(m) = small_int(x).filter(|m| *m <= 1000) else { return Ok(None) };
    if m <= 0 {
        return Ok(Some(complex_infinity()));
    }
    // (-1)^(n+1) n! (Zeta[n+1] - the first m-1 terms)
    env.charge((m * n) as u64)?;
    let zeta = env.apply(&Expr::sym("Zeta"), vec![int(n + 1)])?;
    let rest = minus(zeta, rat(harmonic(m as u64 - 1, n as u32 + 1)))?;
    let size = paid_factorial(env, n)?;
    times([if n % 2 == 0 { negate(size) } else { size }, rest]).map(Some)
}

fn exact_beta(env: &mut Env, a: &Expr, b: &Expr) -> Outcome {
    let known = |x: &Expr| matches!(x, Expr::Int(n) if n.is_positive()) || half_integer(x).is_some();
    if !known(a) || !known(b) {
        return Ok(if a.is_one() { Some(power(b.clone(), int(-1))?) } else if b.is_one() { Some(power(a.clone(), int(-1))?) } else { None });
    }
    let sum = plus([a.clone(), b.clone()])?;
    if matches!(&sum, Expr::Int(n) if !n.is_positive()) {
        return Ok(Some(Expr::zero()));
    }
    let (Some(x), Some(y), Some(z)) = (exact_gamma(env, a)?, exact_gamma(env, b)?, exact_gamma(env, &sum)?) else { return Ok(None) };
    divide(times([x, y])?, z).map(Some)
}

/// Larger exact zeta values are left as they are: their digits say nothing.
const MAX_ZETA: i64 = 500;

fn exact_zeta(env: &mut Env, s: &Expr) -> Outcome {
    if is_infinity(s) {
        return Ok(Some(Expr::one()));
    }
    let Expr::Int(whole) = s else { return Ok(None) };
    if s.is_one() {
        return Ok(Some(complex_infinity()));
    }
    if whole.is_negative() && whole.is_even() {
        return Ok(Some(Expr::zero()));
    }
    let Some(n) = whole.to_i64().filter(|n| n.abs() <= MAX_ZETA) else { return Ok(None) };
    if n == 0 {
        return Ok(Some(Expr::ratio(-1, 2)));
    }
    env.charge((n * n) as u64)?;
    if n < 0 {
        // -B(k+1)/(k+1) at -k
        return Ok(Some(rat(bernoulli((1 - n) as u64).div(&BigRat::from_i64(n - 1))?)));
    }
    if n % 2 == 1 {
        return Ok(None);
    }
    // |B(n)| (2 Pi)^n / (2 n!)
    let c = &bernoulli(n as u64).abs() * &BigRat::new(BigInt::one() << (n as usize - 1), factorial(n as u64))?;
    times([rat(c), power(pi(), int(n))?]).map(Some)
}

/// `B(n, x) = sum Binomial(n, k) B(k) x^(n-k)`
pub(super) fn bernoulli_polynomial(n: u64, x: &Expr) -> Result<Expr> {
    let mut choose = BigInt::one();
    let mut terms = Vec::new();
    for (k, b) in (0..=n).zip(bernoullis(n)) {
        let c = &BigRat::from_int(choose.clone()) * &b;
        terms.push(times([rat(c), power(x.clone(), int((n - k) as i64))?])?);
        choose = choose * BigInt::from_u64(n - k) / BigInt::from_u64(k + 1);
    }
    plus(terms)
}

fn exact_hurwitz(env: &mut Env, s: &Expr, a: &Expr) -> Outcome {
    if a.is_one() {
        return env.apply(&Expr::sym("Zeta"), vec![s.clone()]).map(Some);
    }
    if s.is_one() {
        return Ok(Some(complex_infinity()));
    }
    let zeta = |env: &mut Env| env.apply(&Expr::sym("Zeta"), vec![s.clone()]);
    match small_int(s) {
        Some(n) if (-200..=0).contains(&n) => {
            env.charge(((1 - n) * (1 - n)) as u64)?;
            divide(bernoulli_polynomial((1 - n) as u64, a)?, int(n - 1)).map(Some)
        }
        Some(n) if (2..=MAX_ZETA).contains(&n) => {
            if *a == half() {
                let factor = minus(power(int(2), s.clone())?, Expr::one())?;
                let zeta = zeta(env)?;
                return times([factor, zeta]).map(Some);
            }
            match small_int(a).filter(|a| (2..=1000).contains(a)) {
                Some(a) => {
                    env.charge((a * n) as u64)?;
                    let zeta = zeta(env)?;
                    minus(zeta, rat(harmonic(a as u64 - 1, n as u32))).map(Some)
                }
                None => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

fn exact_polylog(env: &mut Env, s: &Expr, z: &Expr) -> Outcome {
    if z.is_zero() {
        return Ok(Some(Expr::zero()));
    }
    let one_minus = || minus(Expr::one(), z.clone());
    match small_int(s) {
        Some(1) => {
            if z.is_one() {
                return Ok(Some(Expr::sym("Infinity")));
            }
            let log = env.apply(&Expr::sym("Log"), vec![one_minus()?])?;
            return Ok(Some(negate(log)));
        }
        Some(n) if (-100..=0).contains(&n) => {
            if z.is_one() {
                return Ok(Some(complex_infinity()));
            }
            let n = -n as usize;
            env.charge((n * n) as u64 + 1)?;
            // Euler's numbers are the coefficients of the numerator.
            let mut row = vec![BigInt::one()];
            for m in 2..=n {
                let at = |k: usize| row.get(k).cloned().unwrap_or_else(BigInt::zero);
                row = (0..m).map(|k| at(k) * BigInt::from_u64(k as u64 + 1) + if k > 0 { at(k - 1) * BigInt::from_u64((m - k) as u64) } else { BigInt::zero() }).collect();
            }
            let top = row.into_iter().enumerate().map(|(k, c)| times([Expr::Int(c), power(z.clone(), int(k as i64 + 1))?])).collect::<Result<Vec<_>>>()?;
            return divide(plus(top)?, power(one_minus()?, int(n as i64 + 1))?).map(Some);
        }
        _ => {}
    }
    if z.is_one() {
        return env.apply(&Expr::sym("Zeta"), vec![s.clone()]).map(Some);
    }
    if small_int(z) == Some(-1) && small_int(s).is_some_and(|n| (2..=MAX_ZETA).contains(&n)) {
        let factor = minus(power(int(2), minus(Expr::one(), s.clone())?)?, Expr::one())?;
        let zeta = env.apply(&Expr::sym("Zeta"), vec![s.clone()])?;
        return times([factor, zeta]).map(Some);
    }
    if small_int(s) == Some(2) && *z == half() {
        return minus(times([Expr::ratio(1, 12), square(pi())?])?, times([half(), square(call("Log", [int(2)]))?])?).map(Some);
    }
    Ok(None)
}

/// The limits 0, 1 and -1 of an error function.
fn exact_erf(env: &mut Env, x: &Expr) -> Outcome {
    if x.is_zero() || is_infinity(x) {
        return Ok(Some(if x.is_zero() { Expr::zero() } else { Expr::one() }));
    }
    if let Some([y]) = x.args_of("InverseErf") {
        return Ok(Some(y.clone()));
    }
    odd(env, "Erf", x)
}

/// An odd function with a known value at infinity.
fn exact_odd(env: &mut Env, name: &str, x: &Expr, at_infinity: Expr) -> Outcome {
    if x.is_zero() || is_infinity(x) {
        return Ok(Some(if x.is_zero() { Expr::zero() } else { at_infinity }));
    }
    odd(env, name, x)
}

/// `sqrt(2/(pi*x))`
fn half_order_front(x: &Expr) -> Result<Expr> {
    times([sqrt(divide(int(2), pi())?)?, power(x.clone(), Expr::ratio(-1, 2))?])
}

fn exact_bessel(env: &mut Env, name: &'static str, nu: &Expr, x: &Expr) -> Outcome {
    if x.is_zero() {
        return Ok(match (name, nu) {
            ("BesselJ" | "BesselI", Expr::Int(n)) => Some(int(i64::from(n.is_zero()))),
            ("BesselJ" | "BesselI", _) if nu.is_number() && !nu.is_negative() => Some(Expr::zero()),
            ("BesselY" | "BesselK", Expr::Int(n)) if n.is_zero() => Some(if name == "BesselK" { Expr::sym("Infinity") } else { negate(Expr::sym("Infinity")) }),
            _ if nu.is_number() => Some(complex_infinity()),
            _ => None,
        });
    }
    if let Expr::Int(n) = nu {
        let sign = |e: Expr| if n.is_even() { e } else { negate(e) };
        if n.is_negative() {
            let value = env.apply(&Expr::sym(name), vec![Expr::Int(-n), x.clone()])?;
            return Ok(Some(if matches!(name, "BesselJ" | "BesselY") { sign(value) } else { value }));
        }
        if let Some(y) = flipped(x).filter(|_| matches!(name, "BesselJ" | "BesselI")) {
            return Ok(Some(sign(env.apply(&Expr::sym(name), vec![nu.clone(), y])?)));
        }
        return Ok(None);
    }
    // Half orders are elementary (DLMF 10.16.1, 10.39.2).
    let f = |f: &str| call(f, [x.clone()]);
    let twice = nu.as_rat().and_then(|r| (&r * &BigRat::from_i64(2)).num().to_i64()).filter(|_| half_integer(nu).is_some());
    let value = match (name, twice) {
        ("BesselJ", Some(1)) => f("Sin"),
        ("BesselJ", Some(-1)) => f("Cos"),
        ("BesselY", Some(1)) => negate(f("Cos")),
        ("BesselY", Some(-1)) => f("Sin"),
        ("BesselI", Some(1)) => f("Sinh"),
        ("BesselI", Some(-1)) => f("Cosh"),
        ("BesselK", Some(1 | -1)) => times([half(), pi(), exp(negate(x.clone()))?])?,
        _ => return Ok(None),
    };
    times([half_order_front(x)?, value]).map(Some)
}

/// `3^p / Gamma(q/3)`, times a sign.
fn airy_at_zero(p: Expr, q: i64, sign: i64) -> Result<Expr> {
    times([int(sign), power(int(3), p)?, power(call("Gamma", [Expr::ratio(q, 3)]), int(-1))?])
}

fn exact_airy(name: &str, x: &Expr) -> Outcome {
    if is_infinity(x) {
        return Ok(Some(if name.starts_with("AiryAi") { Expr::zero() } else { x.clone() }));
    }
    if !x.is_zero() {
        return Ok(None);
    }
    // DLMF 9.2.3 to 9.2.6
    let (p, q, sign) = match name {
        "AiryAi" => (Expr::ratio(-2, 3), 2, 1),
        "AiryAiPrime" => (Expr::ratio(-1, 3), 1, -1),
        "AiryBi" => (Expr::ratio(-1, 6), 2, 1),
        _ => (Expr::ratio(1, 6), 1, 1),
    };
    airy_at_zero(p, q, sign).map(Some)
}

#[derive(Clone, Copy, PartialEq)]
enum Family {
    Legendre,
    ChebyshevT,
    ChebyshevU,
    Hermite,
}

/// The coefficients of a polynomial of the family, from the constant up, by its recurrence.
fn coefficients(env: &mut Env, family: Family, n: usize) -> Result<Vec<BigRat>> {
    let first = if matches!(family, Family::ChebyshevU | Family::Hermite) { 2 } else { 1 };
    let mut below = vec![BigRat::one()];
    if n == 0 {
        return Ok(below);
    }
    let mut p = vec![BigRat::zero(), BigRat::from_i64(first)];
    for k in 1..n as i64 {
        env.charge(k as u64 * (1 + k as u64 / 32))?;
        let (a, b) = match family {
            Family::Legendre => (BigRat::from_ratio(2 * k + 1, k + 1), BigRat::from_ratio(k, k + 1)),
            Family::ChebyshevT | Family::ChebyshevU => (Some(BigRat::from_i64(2)), Some(BigRat::one())),
            Family::Hermite => (Some(BigRat::from_i64(2)), Some(BigRat::from_i64(2 * k))),
        };
        let (a, b) = (a.unwrap_or_default(), b.unwrap_or_default());
        let mut next = vec![BigRat::zero()];
        next.extend(p.iter().map(|c| c * &a));
        for (c, d) in next.iter_mut().zip(&below) {
            *c = &*c - &(d * &b);
        }
        (below, p) = (p, next);
    }
    Ok(p)
}

/// The sum of `c[k] x^k`: a number for a number, else the polynomial.
fn polynomial(c: &[BigRat], x: &Expr) -> Result<Expr> {
    if let Some(x) = x.as_rat() {
        return Ok(rat(c.iter().rev().fold(BigRat::zero(), |acc, c| &(&acc * &x) + c)));
    }
    plus(c.iter().enumerate().filter(|(_, c)| !c.is_zero()).map(|(k, c)| times([rat(c.clone()), power(x.clone(), int(k as i64))?])).collect::<Result<Vec<_>>>()?)
}

fn exact_polynomial(env: &mut Env, family: Family, n: &Expr, x: &Expr) -> Outcome {
    let Some(n) = small_int(n) else { return Ok(None) };
    let (n, sign) = match family {
        Family::Legendre if n < 0 => (-n - 1, 1),
        Family::ChebyshevT => (n.abs(), 1),
        Family::ChebyshevU if n == -1 => return Ok(Some(Expr::zero())),
        Family::ChebyshevU if n < 0 => (-n - 2, -1),
        _ => (n, 1),
    };
    if n < 0 {
        return Ok(None);
    }
    let c = coefficients(env, family, n as usize)?;
    let p = polynomial(&c, x)?;
    Ok(Some(if sign < 0 { negate(p) } else { p }))
}

/// `L(n, a, x) = sum (-1)^k Binomial(n + a, n - k) x^k / k!` (DLMF 18.5.12)
fn exact_laguerre(env: &mut Env, n: &Expr, a: &Expr, x: &Expr) -> Outcome {
    let Some(n) = small_int(n).filter(|n| *n >= 0) else { return Ok(None) };
    env.charge((n as u64).saturating_mul(n as u64).saturating_add(1))?;
    // From the leading coefficient (-1)^n/n! down: c(k) = -c(k+1) (k+1)(a+k+1)/(n-k).
    if let Some(a) = a.as_rat() {
        let mut c = vec![BigRat::new(BigInt::from_i64(if n % 2 == 0 { 1 } else { -1 }), factorial(n as u64))?];
        for k in (0..n).rev() {
            let step = &(&a + &BigRat::from_i64(k + 1)) * &BigRat::from_ratio(-(k + 1), n - k).unwrap_or_default();
            let next = &c[c.len() - 1] * &step;
            c.push(next);
        }
        c.reverse();
        return polynomial(&c, x).map(Some);
    }
    if n > 30 {
        return Ok(None);
    }
    let mut c = divide(int(if n % 2 == 0 { 1 } else { -1 }), Expr::Int(factorial(n as u64)))?;
    let mut terms = vec![times([c.clone(), power(x.clone(), int(n))?])?];
    for k in (0..n).rev() {
        c = times([c, plus([a.clone(), int(k + 1)])?, Expr::ratio(-(k + 1), n - k)])?;
        terms.push(times([c.clone(), power(x.clone(), int(k))?])?);
    }
    plus(terms).map(Some)
}

/// The `m`-th derivative of the Legendre polynomial of degree `l`, at `x`.
fn legendre_slope(env: &mut Env, l: i64, m: i64, x: &Expr) -> Result<Expr> {
    let mut c = coefficients(env, Family::Legendre, l as usize)?;
    for _ in 0..m {
        c = c.iter().enumerate().skip(1).map(|(k, c)| c * &BigRat::from_i64(k as i64)).collect();
    }
    polynomial(&c, x)
}

/// `(l + m)! / (l - m)!`
fn factorial_ratio(l: i64, m: i64) -> BigInt {
    (l - m + 1..=l + m).fold(BigInt::one(), |p, k| p * BigInt::from_i64(k))
}

fn exact_associated(env: &mut Env, l: &Expr, m: &Expr, x: &Expr) -> Outcome {
    let (Some(l), Some(m)) = (small_int(l).filter(|l| *l >= 0), small_int(m)) else { return Ok(None) };
    let k = m.abs();
    if k > l {
        return Ok(Some(Expr::zero()));
    }
    let p = legendre_slope(env, l, k, x)?;
    let sign = if m > 0 && m % 2 != 0 { -1 } else { 1 };
    let scale = if m < 0 { BigRat::new(BigInt::one(), factorial_ratio(l, k))? } else { BigRat::from_i64(sign) };
    let root = power(minus(Expr::one(), square(x.clone())?)?, Expr::ratio(k, 2))?;
    times([rat(scale), root, p]).map(Some)
}

fn exact_harmonic_y(env: &mut Env, args: &[Expr]) -> Outcome {
    let [l, m, theta, phi] = args else { return Ok(None) };
    let (Some(l), Some(m)) = (small_int(l).filter(|l| *l >= 0), small_int(m)) else { return Ok(None) };
    let k = m.abs();
    if k > l {
        return Ok(Some(Expr::zero()));
    }
    let cos = env.apply(&Expr::sym("Cos"), vec![theta.clone()])?;
    let sin = env.apply(&Expr::sym("Sin"), vec![theta.clone()])?;
    let p = legendre_slope(env, l, k, &cos)?;
    // Sqrt[(2l+1)/(4 Pi) (l-m)!/(l+m)!]
    let size = BigRat::new(BigInt::from_i64(2 * l + 1), factorial_ratio(l, k) * BigInt::from_i64(4))?;
    let norm = times([sqrt(rat(size))?, power(pi(), Expr::ratio(-1, 2))?])?;
    let sign = int(if m > 0 && m % 2 != 0 { -1 } else { 1 });
    let phase = exp(times([int(m), Expr::sym("I"), phi.clone()])?)?;
    times([sign, norm, phase, if k == 0 { Expr::one() } else { power(sin, int(k))? }, p]).map(Some)
}

fn exact_lambert(k: i64, z: &Expr) -> Outcome {
    let corner = negate(exp(int(-1))?);
    if *z == corner && (k == 0 || k == -1) {
        return Ok(Some(int(-1)));
    }
    if z.is_zero() {
        return Ok(Some(if k == 0 { Expr::zero() } else { negate(Expr::sym("Infinity")) }));
    }
    if k != 0 {
        return Ok(None);
    }
    if z.is_sym("E") {
        return Ok(Some(Expr::one()));
    }
    if is_infinity(z) {
        return Ok(Some(z.clone()));
    }
    // n E^n, for a rational n above -1.
    if let Some([n, e]) = z.args_of("Times") {
        if n.as_rat().is_some_and(|n| n > BigRat::from_i64(-1)) && matches!(e.args_of("Power"), Some([b, p]) if b.is_sym("E") && p == n) {
            return Ok(Some(n.clone()));
        }
    }
    Ok(None)
}

fn exact_hypergeometric(env: &mut Env, args: &[Expr]) -> Outcome {
    let [a, b, c, z] = args else { return Ok(None) };
    if z.is_zero() || a.is_zero() || b.is_zero() {
        return Ok(Some(Expr::one()));
    }
    let nonpositive = |x: &Expr| small_int(x).filter(|n| *n <= 0);
    let length = nonpositive(a).into_iter().chain(nonpositive(b)).max();
    if let Some(c) = nonpositive(c) {
        if length.is_none_or(|n| n < c) {
            return Ok(Some(complex_infinity()));
        }
    }
    if let (Some(n), Some(p), Some(q), Some(r)) = (length.filter(|n| *n >= -500), a.as_rat(), b.as_rat(), c.as_rat()) {
        env.charge((n * n) as u64)?;
        let mut coefficient = BigRat::one();
        let mut all = vec![coefficient.clone()];
        for i in 0..-n {
            let i = BigRat::from_i64(i);
            let top = &(&coefficient * &(&p + &i)) * &(&q + &i);
            coefficient = top.div(&(&(&r + &i) * &(&i + &BigRat::one())))?;
            all.push(coefficient.clone());
        }
        return polynomial(&all, z).map(Some);
    }
    // (1 - z)^-b
    for (x, y) in [(a, b), (b, a)] {
        if x == c {
            return power(minus(Expr::one(), z.clone())?, negate(y.clone())).map(Some);
        }
    }
    if z.is_one() {
        if let (Some(p), Some(q), Some(r)) = (a.as_rat(), b.as_rat(), c.as_rat()) {
            let d = &(&r - &p) - &q;
            if d.is_negative() || d.is_zero() {
                return Ok(Some(Expr::sym("Infinity")));
            }
            let mut gamma = |r: BigRat| env.apply(&Expr::sym("Gamma"), vec![rat(r)]);
            let (top, other) = (gamma(r.clone())?, gamma(d)?);
            let (below, last) = (gamma(&r - &p)?, gamma(&r - &q)?);
            return divide(times([top, other])?, times([below, last])?).map(Some);
        }
    }
    Ok(None)
}

const FUNCTION: Attributes = Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION);

fn register(r: &mut Registry) {
    macro_rules! function {
        ($name:literal, $help:literal, |$env:ident, $args:ident| $exact:expr) => {
            r.with($name, FUNCTION, $help, |$env, $args| match inexact(NUMERIC, $name, $args)? {
                Some(value) => Ok(Some(value)),
                None => $exact,
            });
        };
    }
    function!("Gamma", "gamma(z): Euler's gamma function; gamma(a, z): its integral from z to infinity", |env, args| match args {
        [x] => exact_gamma(env, x),
        [a, z] if z.is_zero() => env.apply(&Expr::sym("Gamma"), vec![a.clone()]).map(Some),
        [_, z] if is_infinity(z) => Ok(Some(Expr::zero())),
        [a, z] if a.is_one() => exp(negate(z.clone())).map(Some),
        _ => Ok(None),
    });
    function!("LogGamma", "log_gamma(z): the logarithm of gamma(z), continuous away from the negative axis", |env, args| match args {
        [x] if is_infinity(x) => Ok(Some(x.clone())),
        [Expr::Int(n)] if !n.is_positive() => Ok(Some(Expr::sym("Infinity"))),
        [Expr::Int(n)] => match n.to_i64().filter(|n| *n <= 20) {
            Some(n) => {
                let value = paid_factorial(env, n - 1)?;
                env.apply(&Expr::sym("Log"), vec![value]).map(Some)
            }
            None => Ok(None),
        },
        _ => Ok(None),
    });
    function!("PolyGamma", "poly_gamma(z): the slope of log_gamma(z); poly_gamma(n, z): its n-th derivative", |env, args| match args {
        [x] => exact_digamma(env, x),
        [n, x] => exact_polygamma(env, n, x),
        _ => Ok(None),
    });
    function!("Beta", "beta(a, b): gamma(a)*gamma(b)/gamma(a + b)", |env, args| match args {
        [a, b] => exact_beta(env, a, b),
        _ => Ok(None),
    });
    function!("Factorial", "factorial(n): the product 1 2 ... n, and gamma(n + 1) beyond the whole numbers", |env, args| match args {
        [Expr::Int(n)] => exact_gamma(env, &Expr::Int(n + BigInt::one())),
        [x @ Expr::Rat(_)] => exact_gamma(env, &plus([x.clone(), Expr::one()])?),
        _ => Ok(None),
    });
    function!("Factorial2", "factorial_2(n): n (n - 2) (n - 4) ...", |env, args| match args {
        [x] => exact_factorial2(env, x),
        _ => Ok(None),
    });
    function!("Binomial", "binomial(n, k): the ways to choose k of n", |env, args| match args {
        [n, k] => exact_binomial(env, n, k),
        _ => Ok(None),
    });
    function!("Pochhammer", "pochhammer(a, n): a*(a + 1)*...*(a + n - 1)", |env, args| match args {
        [a, n] => exact_pochhammer(env, a, n),
        _ => Ok(None),
    });
    function!("Zeta", "zeta(s): Riemann's zeta function; zeta(s, a): hurwitz_zeta(s, a)", |env, args| match args {
        [s] => exact_zeta(env, s),
        [s, a] => env.apply(&Expr::sym("HurwitzZeta"), vec![s.clone(), a.clone()]).map(Some),
        _ => Ok(None),
    });
    function!("HurwitzZeta", "hurwitz_zeta(s, a): the sum of 1/(k + a)**s for k from 0", |env, args| match args {
        [s, a] => exact_hurwitz(env, s, a),
        _ => Ok(None),
    });
    function!("PolyLog", "poly_log(s, z): the sum of z**k/k**s for k from 1", |env, args| match args {
        [s, z] => exact_polylog(env, s, z),
        _ => Ok(None),
    });
    function!("Erf", "erf(z): the error function", |env, args| match args {
        [x] => exact_erf(env, x),
        _ => Ok(None),
    });
    function!("Erfc", "erfc(z): 1 - erf(z), with all its digits", |_env, args| match args {
        [x] if x.is_zero() => Ok(Some(Expr::one())),
        [x] if is_infinity(x) => Ok(Some(Expr::zero())),
        [x] if *x == negate(Expr::sym("Infinity")) => Ok(Some(int(2))),
        _ => Ok(None),
    });
    function!("Erfi", "erfi(z): -i*erf(i*z)", |env, args| match args {
        [x] => exact_odd(env, "Erfi", x, Expr::sym("Infinity")),
        _ => Ok(None),
    });
    function!("InverseErf", "inverse_erf(y): the x with erf(x) = y", |env, args| match args {
        [x] if x.is_one() => Ok(Some(Expr::sym("Infinity"))),
        [x] if x.is_zero() => Ok(Some(Expr::zero())),
        [x] => odd(env, "InverseErf", x),
        _ => Ok(None),
    });
    function!("FresnelS", "fresnel_s(x): the integral of sin(pi*t**2/2) from 0 to x", |env, args| match args {
        [x] => exact_odd(env, "FresnelS", x, half()),
        _ => Ok(None),
    });
    function!("FresnelC", "fresnel_c(x): the integral of cos(pi*t**2/2) from 0 to x", |env, args| match args {
        [x] => exact_odd(env, "FresnelC", x, half()),
        _ => Ok(None),
    });
    function!("SinIntegral", "sin_integral(x): the integral of sin(t)/t from 0 to x", |env, args| match args {
        [x] => exact_odd(env, "SinIntegral", x, times([half(), pi()])?),
        _ => Ok(None),
    });
    function!("CosIntegral", "cos_integral(x): minus the integral of cos(t)/t from x to infinity", |_env, args| match args {
        [x] if x.is_zero() => Ok(Some(negate(Expr::sym("Infinity")))),
        [x] if is_infinity(x) => Ok(Some(Expr::zero())),
        _ => Ok(None),
    });
    function!("ExpIntegralEi", "exp_integral_ei(x): the principal value of the integral of e**t/t up to x", |_env, args| match args {
        [x] if x.is_zero() => Ok(Some(negate(Expr::sym("Infinity")))),
        [x] if is_infinity(x) => Ok(Some(x.clone())),
        [x] if *x == negate(Expr::sym("Infinity")) => Ok(Some(Expr::zero())),
        _ => Ok(None),
    });
    function!("LogIntegral", "log_integral(x): the principal value of the integral of 1/ln(t) from 0 to x", |_env, args| match args {
        [x] if x.is_zero() => Ok(Some(Expr::zero())),
        [x] if x.is_one() => Ok(Some(negate(Expr::sym("Infinity")))),
        [x] if is_infinity(x) => Ok(Some(x.clone())),
        _ => Ok(None),
    });
    macro_rules! bessel {
        ($name:literal, $help:literal) => {
            function!($name, $help, |env, args| match args {
                [n, x] => exact_bessel(env, $name, n, x),
                _ => Ok(None),
            });
        };
    }
    bessel!("BesselJ", "bessel_j(n, z): the Bessel function of the first kind");
    bessel!("BesselY", "bessel_y(n, z): the Bessel function of the second kind");
    bessel!("BesselI", "bessel_i(n, z): the modified Bessel function of the first kind");
    bessel!("BesselK", "bessel_k(n, z): the modified Bessel function of the second kind");
    macro_rules! airy {
        ($name:literal, $help:literal) => {
            function!($name, $help, |_env, args| match args {
                [x] => exact_airy($name, x),
                _ => Ok(None),
            });
        };
    }
    airy!("AiryAi", "airy_ai(z): the solution of w'' = z*w that vanishes at infinity");
    airy!("AiryBi", "airy_bi(z): the solution of w'' = z*w that grows at infinity");
    airy!("AiryAiPrime", "airy_ai_prime(z): the derivative of airy_ai(z)");
    airy!("AiryBiPrime", "airy_bi_prime(z): the derivative of airy_bi(z)");
    function!("LegendreP", "legendre_p(n, x): Legendre's polynomial; legendre_p(l, m, x): the associated function", |env, args| match args {
        [n, x] => exact_polynomial(env, Family::Legendre, n, x),
        [l, m, x] => exact_associated(env, l, m, x),
        _ => Ok(None),
    });
    function!("ChebyshevT", "chebyshev_t(n, x): cos(n*t) in terms of x = cos(t)", |env, args| match args {
        [n, x] => exact_polynomial(env, Family::ChebyshevT, n, x),
        _ => Ok(None),
    });
    function!("ChebyshevU", "chebyshev_u(n, x): sin((n + 1)*t)/sin(t) in terms of x = cos(t)", |env, args| match args {
        [n, x] => exact_polynomial(env, Family::ChebyshevU, n, x),
        _ => Ok(None),
    });
    function!("HermiteH", "hermite_h(n, x): Hermite's polynomial, for the weight e**(-x**2)", |env, args| match args {
        [n, x] => exact_polynomial(env, Family::Hermite, n, x),
        _ => Ok(None),
    });
    function!("LaguerreL", "laguerre_l(n, x), laguerre_l(n, a, x): Laguerre's polynomials", |env, args| match args {
        [n, x] => exact_laguerre(env, n, &Expr::zero(), x),
        [n, a, x] => exact_laguerre(env, n, a, x),
        _ => Ok(None),
    });
    function!("SphericalHarmonicY", "spherical_harmonic_y(l, m, theta, phi): the spherical harmonic of degree l and order m", |env, args| exact_harmonic_y(env, args));
    function!("EllipticK", "elliptic_k(m): the complete elliptic integral of the first kind, for the parameter m = k**2", |_env, args| match args {
        [x] if x.is_zero() => times([half(), pi()]).map(Some),
        [x] if x.is_one() => Ok(Some(complex_infinity())),
        [x] if *x == half() => divide(square(call("Gamma", [Expr::ratio(1, 4)]))?, times([int(4), sqrt(pi())?])?).map(Some),
        _ => Ok(None),
    });
    function!("EllipticE", "elliptic_e(m): the complete elliptic integral of the second kind, for the parameter m = k**2", |_env, args| match args {
        [x] if x.is_zero() => times([half(), pi()]).map(Some),
        [x] if x.is_one() => Ok(Some(Expr::one())),
        _ => Ok(None),
    });
    function!("LambertW", "lambert_w(z): the w with w*e**w = z; lambert_w(k, z): its branch k", |env, args| match args {
        [z] => exact_lambert(0, z),
        [k, z] => match small_int(k) {
            Some(0) => env.apply(&Expr::sym("LambertW"), vec![z.clone()]).map(Some),
            Some(k) => exact_lambert(k, z),
            None => Ok(None),
        },
        _ => Ok(None),
    });
    function!("Hypergeometric2F1", "hypergeometric_2f1(a, b, c, z): Gauss' hypergeometric function", |env, args| exact_hypergeometric(env, args));
}

// ---------------------------------------------------------------------------------------------------------------------
// Derivatives

/// `c*sqrt(pi)**p*e**(s*x**2)`
fn gaussian(c: Expr, p: i64, s: i64, x: &Expr) -> Result<Expr> {
    times([c, power(pi(), Expr::ratio(p, 2))?, exp(times([int(s), square(x.clone())?])?)?])
}

/// `f(Pi x^2/2)`
fn of_quarter_turns(f: &str, x: &Expr) -> Result<Expr> {
    Ok(call(f, [times([half(), pi(), square(x.clone())?])?]))
}

/// `(a + b)/2`, or `(a - b)/2` for a negative `sign`, of the Bessel functions next to `name[n, x]`.
fn neighbours(name: &str, args: &[Expr], front: Expr, sign: i64) -> Result<Expr> {
    let next = |by: i64| Ok(call(name, [plus([args[0].clone(), int(by)])?, args[1].clone()]));
    times([front, plus([next(-1)?, times([int(sign), next(1)?])?])?])
}

/// Derivatives by the last argument, and by both where the function is symmetric.
const PARTIALS: &[super::Partial] = &[
    super::Partial { name: "BesselJ", arity: 2, argument: 1, slope: |a| neighbours("BesselJ", a, half(), -1) },
    super::Partial { name: "BesselY", arity: 2, argument: 1, slope: |a| neighbours("BesselY", a, half(), -1) },
    super::Partial { name: "BesselI", arity: 2, argument: 1, slope: |a| neighbours("BesselI", a, half(), 1) },
    super::Partial { name: "BesselK", arity: 2, argument: 1, slope: |a| neighbours("BesselK", a, negate(half()), 1) },
    super::Partial { name: "PolyLog", arity: 2, argument: 1, slope: |a| divide(call("PolyLog", [minus(a[0].clone(), int(1))?, a[1].clone()]), a[1].clone()) },
    super::Partial { name: "HurwitzZeta", arity: 2, argument: 1, slope: |a| times([int(-1), a[0].clone(), call("HurwitzZeta", [plus([a[0].clone(), int(1)])?, a[1].clone()])]) },
    super::Partial { name: "LambertW", arity: 2, argument: 1, slope: |a| {
        let w = call("LambertW", a);
        divide(w.clone(), times([a[1].clone(), plus([Expr::one(), w])?])?)
    } },
    // -z^(a - 1) E^-z
    super::Partial { name: "Gamma", arity: 2, argument: 1, slope: |a| times([int(-1), power(a[1].clone(), minus(a[0].clone(), int(1))?)?, exp(negate(a[1].clone()))?]) },
    super::Partial { name: "PolyGamma", arity: 2, argument: 1, slope: |a| Ok(call("PolyGamma", [plus([a[0].clone(), int(1)])?, a[1].clone()])) },
    super::Partial { name: "Beta", arity: 2, argument: 0, slope: |a| beta_slope(a, 0) },
    super::Partial { name: "Beta", arity: 2, argument: 1, slope: |a| beta_slope(a, 1) },
    super::Partial { name: "ChebyshevT", arity: 2, argument: 1, slope: |a| times([a[0].clone(), call("ChebyshevU", [minus(a[0].clone(), int(1))?, a[1].clone()])]) },
    super::Partial { name: "HermiteH", arity: 2, argument: 1, slope: |a| times([int(2), a[0].clone(), call("HermiteH", [minus(a[0].clone(), int(1))?, a[1].clone()])]) },
    super::Partial { name: "LaguerreL", arity: 2, argument: 1, slope: |a| times([int(-1), call("LaguerreL", [minus(a[0].clone(), int(1))?, int(1), a[1].clone()])]) },
    super::Partial { name: "LaguerreL", arity: 3, argument: 2, slope: |a| times([int(-1), call("LaguerreL", [minus(a[0].clone(), int(1))?, plus([a[1].clone(), int(1)])?, a[2].clone()])]) },
    // n (x P(n) - P(n - 1))/(x^2 - 1)
    super::Partial { name: "LegendreP", arity: 2, argument: 1, slope: |a| {
        let (n, x) = (&a[0], &a[1]);
        let top = minus(times([x.clone(), call("LegendreP", a)])?, call("LegendreP", [minus(n.clone(), int(1))?, x.clone()]))?;
        divide(times([n.clone(), top])?, minus(square(x.clone())?, int(1))?)
    } },
];

/// `beta(a, b)*(poly_gamma(a) - poly_gamma(a + b))`, or the same for `b`.
fn beta_slope(args: &[Expr], i: usize) -> Result<Expr> {
    let whole = call("PolyGamma", [plus(args.to_vec())?]);
    times([call("Beta", args), minus(call("PolyGamma", [args[i].clone()]), whole)?])
}

const DERIVATIVES: &[(&str, super::Derivative)] = &[
    ("Zeta", |s| Ok(call("ZetaPrime", [s.clone()]))),
    ("Gamma", |x| times([call("Gamma", [x.clone()]), call("PolyGamma", [x.clone()])])),
    ("LogGamma", |x| Ok(call("PolyGamma", [x.clone()]))),
    ("PolyGamma", |x| Ok(call("PolyGamma", [Expr::one(), x.clone()]))),
    ("Factorial", |x| {
        let next = plus([x.clone(), Expr::one()])?;
        times([call("Gamma", [next.clone()]), call("PolyGamma", [next])])
    }),
    ("Erf", |x| gaussian(int(2), -1, -1, x)),
    ("Erfc", |x| gaussian(int(-2), -1, -1, x)),
    ("Erfi", |x| gaussian(int(2), -1, 1, x)),
    ("InverseErf", |x| gaussian(half(), 1, 1, &call("InverseErf", [x.clone()]))),
    ("FresnelS", |x| of_quarter_turns("Sin", x)),
    ("FresnelC", |x| of_quarter_turns("Cos", x)),
    ("SinIntegral", |x| Ok(call("Sinc", [x.clone()]))),
    ("CosIntegral", |x| divide(call("Cos", [x.clone()]), x.clone())),
    ("ExpIntegralEi", |x| divide(exp(x.clone())?, x.clone())),
    ("LogIntegral", |x| power(call("Log", [x.clone()]), int(-1))),
    ("AiryAi", |x| Ok(call("AiryAiPrime", [x.clone()]))),
    ("AiryBi", |x| Ok(call("AiryBiPrime", [x.clone()]))),
    ("AiryAiPrime", |x| times([x.clone(), call("AiryAi", [x.clone()])])),
    ("AiryBiPrime", |x| times([x.clone(), call("AiryBi", [x.clone()])])),
    // (E - (1 - m) K) / (2 m (1 - m))
    ("EllipticK", |m| {
        let rest = minus(Expr::one(), m.clone())?;
        let top = minus(call("EllipticE", [m.clone()]), times([rest.clone(), call("EllipticK", [m.clone()])])?)?;
        divide(top, times([int(2), m.clone(), rest])?)
    }),
    ("EllipticE", |m| divide(minus(call("EllipticE", [m.clone()]), call("EllipticK", [m.clone()]))?, times([int(2), m.clone()])?)),
    ("LambertW", |x| {
        let w = call("LambertW", [x.clone()]);
        divide(w.clone(), times([x.clone(), plus([Expr::one(), w])?])?)
    }),
];
