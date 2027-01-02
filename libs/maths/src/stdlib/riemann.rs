//! What the Riemann hypothesis is about: the zeros of zeta, the functions that show them, and the primes they count.
//!
//! The zeros come from Riemann's and Siegel's real function `Z(t)`: between Gram points of the right sign it has as many sign
//! changes as there are Gram intervals (Rosser's rule, which first fails beyond the 13 millionth zero), so the k-th zero is
//! found without those before it.

use super::numtheory::{primes_between, table, TABLE_LIMIT};
use super::special::{
    complex_infinity, cot_pi, digamma, inexact, lambert, ln_gamma, logarithms, numeric_fn, on_axis, whole, zeta, zeta_and_slope, Twofold, POLE, UNDEFINED,
};
use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, plus, power, times};
use crate::expr::numeric::NumericFn;
use crate::expr::{Attributes, Expr, Registry};
use crate::num::{Cx, Interval};
use std::f64::consts::{E, FRAC_PI_2, FRAC_PI_8, PI, TAU};
use std::sync::OnceLock;

const ONE: Cx = Cx::real(1.0);
const HALF: Cx = Cx::real(0.5);

// ---------------------------------------------------------------------------------------------------------------------
// The critical line

/// `ln t` for `t >= 1`, from the table and the ratio to its nearest entry.
fn twofold_ln(t: f64) -> Twofold {
    let logs = logarithms();
    let (mut m, mut halvings) = (t, 0.0);
    while m > 1000.0 {
        m *= 0.5;
        halvings += 1.0;
    }
    let n = m.round();
    // (m - n)/(m + n), whose top is exact.
    let (top, bottom) = (m - n, Twofold::sum(m, n));
    let q = top / bottom.0;
    let p = Twofold::product(q, bottom.0);
    let ratio = Twofold::sum(q, ((top - p.0) - p.1 - q * bottom.1) / bottom.0);
    logs[n as usize].plus(Twofold::ln_ratio(ratio)).plus(logs[2].times(Twofold(halvings, 0.0)))
}

/// Siegel's theta for a real `t >= 0`.
fn theta_twofold(t: f64) -> Twofold {
    if t < 30.0 {
        return Twofold(ln_gamma(Cx::new(0.25, 0.5 * t)).im - 0.5 * t * PI.ln(), 0.0);
    }
    // t/2 (ln(t/(2 pi)) - 1) - pi/8 and Stirling's series; what it leaves out falls like e^(-pi t).
    const LN_TAU: Twofold = Twofold(1.837_877_066_409_345_6, -7.756_588_316_134_483e-17);
    const EIGHTH: Twofold = Twofold(FRAC_PI_8, 1.530_808_498_934_191_5e-17);
    const REST: [f64; 5] = [1.0 / 48.0, 7.0 / 5760.0, 31.0 / 80640.0, 127.0 / 430080.0, 511.0 / 1216512.0];
    let minus = |a: Twofold| Twofold(-a.0, -a.1);
    let r2 = 1.0 / (t * t);
    let rest = REST.iter().rev().fold(0.0, |acc, c| acc * r2 + c) / t;
    twofold_ln(t).plus(minus(LN_TAU)).plus(Twofold(-1.0, 0.0)).times(Twofold(0.5 * t, 0.0)).plus(minus(EIGHTH)).plus(Twofold(rest, 0.0))
}

/// `theta(t)`: the angle of `Gamma(1/4 + i t/2) pi^(-i t/2)`, continuous over the real numbers.
fn theta(t: Cx) -> Cx {
    if t.im == 0.0 {
        let angle = theta_twofold(t.re.abs()).0;
        return Cx::real(if t.re < 0.0 { -angle } else { angle });
    }
    let w = Cx::I * t.scale(0.5);
    (ln_gamma(Cx::real(0.25) + w) - ln_gamma(Cx::real(0.25) - w)) * Cx::new(0.0, -0.5) - t.scale(0.5 * PI.ln())
}

/// `Z(t)` for a real `t`.
fn z_real(t: f64) -> f64 {
    let angle = theta_twofold(t.abs());
    (Cx::polar(1.0, angle.0) * Cx::new(1.0, angle.1) * zeta(Cx::new(0.5, t.abs()))).re
}

/// `Z(t) = e^(i theta(t)) zeta(1/2 + i t)`
fn siegel_z(t: Cx) -> Cx {
    if t.im == 0.0 { Cx::real(z_real(t.re)) } else { (Cx::I * theta(t)).exp() * zeta(HALF + Cx::I * t) }
}

// ---------------------------------------------------------------------------------------------------------------------
// Zeros

/// The Gram point `g(n)`, where `theta` is `n pi`, for `n >= -1`.
fn gram(n: i64) -> f64 {
    let n = n as f64;
    let mut t = TAU * (1.0 + lambert(Cx::real(0.0), Cx::real((8.0 * n + 1.0) / (8.0 * E))).re).exp();
    for _ in 0..20 {
        let step = (theta_twofold(t).0 - n * PI) / (0.5 * (t / TAU).ln());
        t -= step;
        if step.abs() < 1e-9 * t {
            break;
        }
    }
    t
}

/// The zero of `Z` between two points where its signs differ, to the last digit.
fn polish([mut a, mut b]: [f64; 2]) -> f64 {
    let (mut fa, mut fb) = (z_real(a), z_real(b));
    for turn in 0..200 {
        if fa == 0.0 || fb == 0.0 || b - a <= 2.0 * f64::EPSILON * b {
            break;
        }
        // The line between the ends, and every third time the middle: neither end stays for long.
        let t = if turn % 3 == 2 { 0.5 * (a + b) } else { a + (b - a) * (fa / (fa - fb)) };
        let t = t.clamp(a.next_up(), b.next_down());
        let y = z_real(t);
        if (y > 0.0) == (fa > 0.0) && y != 0.0 { (a, fa) = (t, y) } else { (b, fb) = (t, y) }
    }
    if fa.abs() < fb.abs() { a } else { b }
}

/// The height of the `k`-th zero above the real axis, from 1.
fn find_zero(k: i64) -> Option<f64> {
    // N(g(n)) = n + 1 at a Gram point where (-1)^n Z is positive.
    let is_good = |n: i64| (z_real(gram(n)) > 0.0) == (n % 2 == 0);
    let from = (-1..=k - 2).rev().find(|n| is_good(*n))?;
    let to = (k - 1..k + 100).find(|n| is_good(*n))?;
    let (lo, hi, expected) = (gram(from), gram(to), (to - from) as usize);
    // Two zeros close to each other show only on a finer grid.
    for halvings in 0..12 {
        let n = expected << halvings;
        let points: Vec<(f64, f64)> = (0..=n).map(|i| lo + (hi - lo) * i as f64 / n as f64).map(|t| (t, z_real(t))).collect();
        let changes: Vec<[f64; 2]> = points.windows(2).filter(|w| (w[0].1 > 0.0) != (w[1].1 > 0.0)).map(|w| [w[0].0, w[1].0]).collect();
        if changes.len() >= expected {
            return changes.get((k - 2 - from) as usize).map(|c| polish(*c));
        }
    }
    None
}

/// The zeros that are kept once they are found, and the most that [`explicit_psi`] sums over.
const KEPT: usize = 1000;
/// Zeta takes a sum as long as its argument is high: beyond this zero one more would take a noticeable time.
const MOST_ZEROS: i64 = 100_000;

/// The height of zero `k`; NaN outside `1..=MOST_ZEROS`.
fn zero_height(k: i64) -> f64 {
    static FOUND: [OnceLock<f64>; KEPT] = [const { OnceLock::new() }; KEPT];
    if !(1..=MOST_ZEROS).contains(&k) {
        return f64::NAN;
    }
    let find = || find_zero(k).unwrap_or(f64::NAN);
    FOUND.get(k as usize - 1).map_or_else(find, |slot| *slot.get_or_init(find))
}

/// The `k`-th zero up the critical line, and for a negative `k` the one as far below the axis.
fn zeta_zero(k: Cx) -> Cx {
    let Some(k) = whole(k) else { return UNDEFINED };
    let t = zero_height(k.saturating_abs());
    if t.is_nan() { UNDEFINED } else { Cx::new(0.5, if k < 0 { -t } else { t }) }
}

// ---------------------------------------------------------------------------------------------------------------------
// The completed function, and slopes

/// `ln(Gamma(s/2 + 1) pi^(-s/2))` and `(s - 1) zeta(s)`, whose product is `xi(s)`; for `Re s >= 1/2`.
fn xi_parts(s: Cx) -> (Cx, Cx) {
    let regular = if s == ONE { ONE } else { (s - ONE) * zeta(s) };
    (ln_gamma(s.scale(0.5) + ONE) - s.scale(0.5 * PI.ln()), regular)
}

/// The side of the critical line where zeta is a plain sum: `xi` is the same at `s` and `1 - s`.
fn right_side(s: Cx) -> Cx {
    if s.re < 0.5 { ONE - s } else { s }
}

/// `xi(s) = s (s - 1)/2 pi^(-s/2) Gamma(s/2) zeta(s)`
fn xi(s: Cx) -> Cx {
    let s = right_side(s);
    let (log, regular) = xi_parts(s);
    let value = log.exp() * regular;
    // Real on the critical line as on the real axis.
    if s.re == 0.5 && value.is_finite() { Cx::real(value.re) } else { on_axis(s, value) }
}

/// A logarithm of `xi`, for heights where `xi` itself is too small for a double.
fn ln_xi(s: Cx) -> Cx {
    let (log, regular) = xi_parts(right_side(s));
    log + regular.ln()
}

/// `zeta'(s)/zeta(s)`
fn log_slope(s: Cx) -> Cx {
    if s.re < 0.0 {
        // The functional equation: its large factors are gone from the quotient.
        if s.im == 0.0 && (0.5 * s.re).fract() == 0.0 {
            return POLE;
        }
        let t = ONE - s;
        return on_axis(s, Cx::real(TAU.ln()) + cot_pi(s.scale(0.5)).scale(FRAC_PI_2) - digamma(t) - log_slope(t));
    }
    let (value, slope) = zeta_and_slope(s);
    if value == POLE || value == Cx::default() { POLE } else { slope / value }
}

// ---------------------------------------------------------------------------------------------------------------------
// Primes

/// Where the largest argument of [`chebyshev_psi`] lies: one value beyond it would take a noticeable time.
const PSI_LIMIT: f64 = 1e7;

/// Each prime power below [`TABLE_LIMIT`] with psi from there on.
fn stairs() -> &'static [(u32, f64)] {
    static STAIRS: OnceLock<Vec<(u32, f64)>> = OnceLock::new();
    STAIRS.get_or_init(|| {
        let powers = |p: u32| std::iter::successors(Some(p), move |q| q.checked_mul(p)).take_while(|q| u64::from(*q) < TABLE_LIMIT).map(move |q| (q, f64::from(p).ln()));
        let mut all: Vec<(u32, f64)> = table().iter().flat_map(|p| powers(*p)).collect();
        all.sort_unstable_by_key(|s| s.0);
        let mut sum = Twofold(0.0, 0.0);
        for (_, height) in &mut all {
            sum = sum.plus(Twofold(*height, 0.0));
            *height = sum.0;
        }
        all
    })
}

/// The sum of `ln p` over the prime powers `p^m` up to `x`; NaN beyond [`PSI_LIMIT`].
fn chebyshev_psi(x: f64) -> f64 {
    if x < 2.0 {
        return 0.0;
    }
    if !(x <= PSI_LIMIT) {
        return f64::NAN;
    }
    let (stairs, n) = (stairs(), x as u64);
    let below = stairs.partition_point(|s| u64::from(s.0) <= n);
    let known = below.checked_sub(1).map_or(0.0, |i| stairs[i].1);
    if n < TABLE_LIMIT {
        return known;
    }
    let primes: f64 = primes_between(TABLE_LIMIT, n + 1).into_iter().map(|p| (p as f64).ln()).sum();
    let powers: f64 = table().iter().map(|p| u64::from(*p)).take_while(|p| p * p <= n).map(|p| {
        let count = std::iter::successors(Some(p * p), |q| Some(q * p)).take_while(|q| *q <= n).filter(|q| *q >= TABLE_LIMIT).count();
        count as f64 * (p as f64).ln()
    }).sum();
    known + primes + powers
}

/// Riemann's explicit formula for psi with the first `n` pairs of zeros, for `x > 1`. A `rogue` zero off the critical line adds
/// its own wave and that of its mirror image, which swell like `x^sigma` and not like `x^(1/2)`.
fn explicit_psi(x: f64, n: f64, rogue: Option<Cx>) -> f64 {
    if !(x > 1.0) || !x.is_finite() || !(0.0..=KEPT as f64).contains(&n) || n.fract() != 0.0 {
        return f64::NAN;
    }
    let log = x.ln();
    // x^rho/rho and its conjugate together are 2 sqrt(x) (cos/2 + t sin)/(1/4 + t^2).
    let waves: f64 = (1..=n as i64).map(zero_height).map(|t| {
        let (sin, cos) = (t * log).sin_cos();
        (0.5 * cos + t * sin) / (0.25 + t * t)
    }).sum();
    let pair = |rho: Cx| 2.0 * (rho.scale(log).exp() / rho).re;
    x - 2.0 * x.sqrt() * waves - rogue.map_or(0.0, |rho| pair(rho) + pair(ONE - rho)) - TAU.ln() - 0.5 * (-(-2.0 * log).exp()).ln_1p()
}

// ---------------------------------------------------------------------------------------------------------------------
// The functions as the language sees them

static NUMERIC: &[NumericFn] = &[
    numeric_fn!("RiemannSiegelTheta", |z: 1| theta(z[0])),
    numeric_fn!("RiemannSiegelZ", |z: 1| siegel_z(z[0])),
    numeric_fn!("RiemannXi", |z: 1| xi(z[0])),
    numeric_fn!("LogRiemannXi", |z: 1| ln_xi(z[0])),
    numeric_fn!("ZetaPrime", |z: 1| zeta_and_slope(z[0]).1),
    numeric_fn!("LogZetaDeriv", |z: 1| log_slope(z[0])),
    numeric_fn!("ZetaZero", |z: 1| zeta_zero(z[0])),
    NumericFn {
        name: "ChebyshevPsi",
        arity: 1,
        real: |x| chebyshev_psi(x[0]),
        complex: None,
        interval: Some(|x| {
            let room = Interval::point(1.0) + Interval::new(-1e-15, 1e-15)?;
            Some(Interval::new(chebyshev_psi(x[0].lo()), chebyshev_psi(x[0].hi()))? * room)
        }),
    },
    NumericFn { name: "ExplicitPsi", arity: 2, real: |x| explicit_psi(x[0], x[1], None), complex: None, interval: None },
    NumericFn { name: "ExplicitPsi", arity: 4, real: |x| explicit_psi(x[0], x[1], Some(Cx::new(x[2], x[3]))), complex: None, interval: None },
];

pub const MODULE: Module = Module { register, numeric: NUMERIC, derivatives: DERIVATIVES, partials: &[] };

fn call(name: &str, args: impl Into<std::sync::Arc<[Expr]>>) -> Expr {
    Expr::call(name, args)
}

fn ln_of(e: Expr) -> Expr {
    call("Log", [e])
}

fn half() -> Expr {
    Expr::ratio(1, 2)
}

fn register(r: &mut Registry) {
    macro_rules! function {
        ($name:literal, $help:literal, |$args:ident| $exact:expr) => {
            r.with($name, Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION), $help, |_, $args| match inexact(NUMERIC, $name, $args)? {
                Some(value) => Ok(Some(value)),
                None => $exact,
            });
        };
    }
    function!("RiemannSiegelTheta", "riemann_siegel_theta(t): the angle that turns zeta(1/2 + i*t) onto the real axis, without jumps", |args| match args {
        [t] if t.is_zero() => Ok(Some(Expr::zero())),
        _ => Ok(None),
    });
    function!("RiemannSiegelZ", "riemann_siegel_z(t): zeta(1/2 + i*t) turned onto the real axis; its sign changes are the zeros on the critical line", |args| match args {
        [t] if t.is_zero() => Ok(Some(call("Zeta", [half()]))),
        _ => Ok(None),
    });
    function!("RiemannXi", "riemann_xi(s): s*(s - 1)/2*pi**(-s/2)*gamma(s/2)*zeta(s), the same at s and 1 - s, without poles", |args| match args {
        [s] if s.is_zero() || s.is_one() => Ok(Some(half())),
        _ => Ok(None),
    });
    function!("LogRiemannXi", "log_riemann_xi(s): a logarithm of riemann_xi(s), also where that is too small or too large for a number", |_args| Ok(None));
    function!("ZetaPrime", "zeta_prime(s): the derivative of zeta(s)", |args| match args {
        [s] if s.is_zero() => times([Expr::ratio(-1, 2), ln_of(times([Expr::int(2), Expr::sym("Pi")])?)]).map(Some),
        [s] if s.is_one() => Ok(Some(complex_infinity())),
        _ => Ok(None),
    });
    function!("LogZetaDeriv", "log_zeta_deriv(s): zeta_prime(s)/zeta(s); around a rectangle it counts the zeros inside, less the pole", |args| match args {
        [s] if s.is_one() => Ok(Some(complex_infinity())),
        _ => Ok(None),
    });
    function!("ChebyshevPsi", "chebyshev_psi(x): the sum of ln(p) over the prime powers p**m up to x", |args| match args {
        [x] if crate::expr::numeric::enclose(x).is_some_and(|x| x.hi() < 2.0) => Ok(Some(Expr::zero())),
        _ => Ok(None),
    });
    function!("ExplicitPsi", "explicit_psi(x, n): chebyshev_psi(x) from the first n pairs of zeros; explicit_psi(x, n, s, t): with one more zero at s + i*t", |_args| Ok(None));
    r.with("ZetaZero", Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION), "zeta_zero(k): the k-th zero of Zeta up the critical line, as a number; below the real axis for a negative k", |_, args| {
        let [k] = args else { return Ok(None) };
        let Some(n) = k.to_f64() else { return Ok(None) };
        let zero = zeta_zero(Cx::real(n));
        if zero.is_finite() {
            return Ok(Some(Expr::complex(zero)));
        }
        Err(MathsError::Domain(format!("zeta_zero takes a whole number from 1 to {MOST_ZEROS}, or its negative, not {k}")))
    });
}

/// The slope of `RiemannSiegelTheta`: `(poly_gamma(1/4 + i*t/2) + poly_gamma(1/4 - i*t/2))/4 - ln(pi)/2`
fn theta_slope(t: &Expr) -> Result<Expr> {
    let side = |sign: i64| {
        let at = plus([Expr::ratio(1, 4), times([Expr::ratio(sign, 2), Expr::sym("I"), t.clone()])?])?;
        times([Expr::ratio(1, 4), call("PolyGamma", [at])])
    };
    plus([side(1)?, side(-1)?, times([Expr::ratio(-1, 2), ln_of(Expr::sym("Pi"))])?])
}

/// The slope of `LogRiemannXi`.
fn ln_xi_slope(s: &Expr) -> Result<Expr> {
    let over = |e: Expr| divide(Expr::one(), e);
    plus([
        over(s.clone())?,
        over(minus(s.clone(), Expr::one())?)?,
        times([Expr::ratio(-1, 2), ln_of(Expr::sym("Pi"))])?,
        times([half(), call("PolyGamma", [times([half(), s.clone()])?])])?,
        call("LogZetaDeriv", [s.clone()]),
    ])
}

const DERIVATIVES: &[(&str, super::Derivative)] = &[
    ("RiemannSiegelTheta", theta_slope),
    // I E^(I theta) (theta' Zeta + Zeta')
    ("RiemannSiegelZ", |t| {
        let i = || Expr::sym("I");
        let s = plus([half(), times([i(), t.clone()])?])?;
        let turn = power(Expr::sym("E"), times([i(), call("RiemannSiegelTheta", [t.clone()])])?)?;
        times([i(), turn, plus([times([theta_slope(t)?, call("Zeta", [s.clone()])])?, call("ZetaPrime", [s])])?])
    }),
    ("RiemannXi", |s| times([call("RiemannXi", [s.clone()]), ln_xi_slope(s)?])),
    ("LogRiemannXi", ln_xi_slope),
];
