//! Probability distributions, descriptive statistics and reproducible random numbers.
//!
//! A distribution is an ordinary expression such as `normal_distribution(0, 1)`. Its row in [`FAMILIES`] holds the closed forms as
//! source text in the parameters `a`, `b` and the argument `x`, for symbols and exact numbers, and functions of doubles for
//! accurate values far out in the tails.

use super::fft::{count, number};
use super::linalg::{Data, Tensor};
use super::Module;
use crate::cas::simplify::together;
use crate::cas::solve::brent;
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, plus, power, sqrt, times, to_quantity};
use crate::expr::functions::{bad, fill};
use crate::expr::collections::pack;
use crate::expr::numeric::{to_real, NumericFn};
use crate::expr::{Attributes, Env, Expr, Registry, SymId};
use crate::num::BigRat;
use std::f64::consts::PI;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module {
    register,
    numeric: &[
        NumericFn { name: "GammaRegularized", arity: 2, real: |x| incomplete_gamma(x[0], x[1]).1, complex: None, interval: None },
        NumericFn { name: "BetaRegularized", arity: 3, real: |x| incomplete_beta(x[0], 1.0 - x[0], x[1], x[2]).0, complex: None, interval: None },
    ],
    derivatives: &[],
    partials: &[],
};

// The special functions behind the distributions

/// Stirling's series for `x > 0`: `(y, product, series)` with `y = x + n` large and `product = x (x + 1) ... (y - 1)`.
fn stirling(x: f64) -> (f64, f64, f64) {
    let (mut y, mut product) = (x, 1.0);
    while y < 12.0 {
        product *= y;
        y += 1.0;
    }
    let w = 1.0 / (y * y);
    (y, product, (1.0 / 12.0 - w * (1.0 / 360.0 - w * (1.0 / 1260.0 - w * (1.0 / 1680.0 - w * (1.0 / 1188.0 - w * 691.0 / 360360.0))))) / y)
}

/// `ln Gamma(x)` for `x > 0`.
fn ln_gamma(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return f64::NAN;
    }
    let (y, product, series) = stirling(x);
    (y - 0.5) * y.ln() - y + 0.5 * (2.0 * PI).ln() + series - product.ln()
}

/// `Gamma(x)` for `x > 0`, by powers instead of a logarithm, which would lose digits.
fn gamma(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return f64::NAN;
    }
    if whole(x) && x <= 171.0 {
        return (2..x as u32).map(f64::from).product();
    }
    let (y, product, series) = stirling(x);
    let half = y.powf(0.5 * y - 0.25);
    half * (-y).exp() * half * (2.0 * PI).sqrt() * series.exp() / product
}

/// `x^a e^-x / Gamma(a)`.
fn gamma_front(a: f64, x: f64) -> f64 {
    if a < 100.0 && x < 500.0 && x > 1e-3 { x.powf(a) * (-x).exp() / gamma(a) } else { (a * x.ln() - x - ln_gamma(a)).exp() }
}

/// `x^a y^b / B(a, b)`.
fn beta_front(x: f64, y: f64, a: f64, b: f64) -> f64 {
    if a + b < 100.0 && x.min(y) > 1e-3 { gamma(a + b) / gamma(a) / gamma(b) * x.powf(a) * y.powf(b) } else { (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * y.ln()).exp() }
}

/// Terms of a series or a fraction before it is taken as it stands.
const TERMS: usize = 100_000;

/// `b1 + a1/(b2 + a2/(b3 + ...))` by Lentz's method, with `step(n)` giving `(a(n), b(n + 1))`.
fn continued_fraction(b: f64, step: impl Fn(f64) -> (f64, f64)) -> f64 {
    let tiny = 1e-300;
    let mut f = if b == 0.0 { tiny } else { b };
    let (mut c, mut d) = (f, 0.0);
    for n in 1..TERMS {
        let (a, b) = step(n as f64);
        d = b + a * d;
        d = 1.0 / if d == 0.0 { tiny } else { d };
        c = b + a / c;
        c = if c == 0.0 { tiny } else { c };
        f *= c * d;
        if (c * d - 1.0).abs() < f64::EPSILON {
            break;
        }
    }
    f
}

/// The regularized incomplete gamma functions: the share of `t^(a-1) e^-t` below `x`, and above.
fn incomplete_gamma(a: f64, x: f64) -> (f64, f64) {
    if a.is_nan() || x.is_nan() || a <= 0.0 || x < 0.0 {
        return (f64::NAN, f64::NAN);
    }
    if x == 0.0 {
        return (0.0, 1.0);
    }
    if x == f64::INFINITY {
        return (1.0, 0.0);
    }
    let front = gamma_front(a, x);
    if x < a + 1.0 {
        let (mut term, mut sum) = (1.0 / a, 1.0 / a);
        for n in 1..TERMS {
            term *= x / (a + n as f64);
            sum += term;
            if term < sum * f64::EPSILON * 0.5 {
                break;
            }
        }
        let low = (front * sum).min(1.0);
        return (low, 1.0 - low);
    }
    let high = front / continued_fraction(x + 1.0 - a, |n| (n * (a - n), x + 2.0 * n + 1.0 - a));
    (1.0 - high, high)
}

/// The regularized incomplete beta function at `x`, and its complement; `y` is `1 - x`.
fn incomplete_beta(x: f64, y: f64, a: f64, b: f64) -> (f64, f64) {
    if !(a > 0.0 && b > 0.0 && (0.0..=1.0).contains(&x)) {
        return (f64::NAN, f64::NAN);
    }
    if x == 0.0 || y == 0.0 {
        return if x == 0.0 { (0.0, 1.0) } else { (1.0, 0.0) };
    }
    if x > (a + 1.0) / (a + b + 2.0) {
        let (low, high) = incomplete_beta_near(y, x, b, a);
        return (high, low);
    }
    incomplete_beta_near(x, y, a, b)
}

fn incomplete_beta_near(x: f64, y: f64, a: f64, b: f64) -> (f64, f64) {
    let front = beta_front(x, y, a, b) / a;
    let fraction = continued_fraction(1.0, |n| {
        let m = (n / 2.0).floor();
        let d = if n % 2.0 == 0.0 { m * (b - m) * x / ((a + 2.0 * m - 1.0) * (a + 2.0 * m)) } else { -(a + m) * (a + b + m) * x / ((a + 2.0 * m) * (a + 2.0 * m + 1.0)) };
        (d, 1.0)
    });
    let low = (front / fraction).min(1.0);
    (low, 1.0 - low)
}

/// The share of the standard normal distribution below `z`.
fn normal_below(z: f64) -> f64 {
    let tail = 0.5 * incomplete_gamma(0.5, 0.5 * z * z).1;
    if z < 0.0 { tail } else { 1.0 - tail }
}

fn normal_density(z: f64) -> f64 {
    (-0.5 * z * z).exp() / (2.0 * PI).sqrt()
}

/// Where a share `p` of the standard normal distribution lies below.
fn normal_inverse(p: f64) -> f64 {
    if p > 0.5 {
        return -normal_inverse(1.0 - p);
    }
    if p == 0.0 {
        return f64::NEG_INFINITY;
    }
    if p == 0.5 {
        return 0.0;
    }
    // Newton on the logarithm of the share, which is concave: from below the root it never passes it.
    let mut z = -(-2.0 * p.ln()).sqrt();
    for _ in 0..100 {
        let below = normal_below(z);
        let step = (below / p).ln() * below / normal_density(z);
        z -= step;
        if step.abs() <= 2.0 * f64::EPSILON * z.abs() {
            break;
        }
    }
    z
}

/// The `u` where the increasing `share(u)` reaches `p`.
fn invert(share: &dyn Fn(f64) -> f64, p: f64) -> f64 {
    let (mut lo, mut hi, mut step) = (0.0, 0.0, 1.0);
    while share(lo) > p && step < 1e4 {
        lo -= step;
        step *= 2.0;
    }
    step = 1.0;
    while share(hi) < p && step < 1e4 {
        hi += step;
        step *= 2.0;
    }
    brent(&mut |u| share(u) - p, lo, hi).unwrap_or(f64::NAN)
}

/// The least whole number from `least` on with a share of at least `p` up to it.
fn invert_whole(share: &dyn Fn(f64) -> f64, p: f64, least: f64, guess: f64) -> f64 {
    // A share that misses `p` by rounding has reached it.
    let enough = |k: f64| share(k) * (1.0 + 1e-14) >= p;
    let (mut lo, mut hi, mut step) = (guess.floor().max(least), guess.floor().max(least), 1.0);
    while lo > least && enough(lo) {
        (hi, lo) = (lo, (lo - step).max(least));
        step *= 2.0;
    }
    if enough(lo) {
        return lo;
    }
    step = 1.0;
    while !enough(hi) {
        (lo, hi) = (hi, hi + step);
        step *= 2.0;
        if step > 1e300 {
            return f64::INFINITY;
        }
    }
    while hi - lo > 1.0 {
        let mid = ((lo + hi) * 0.5).floor();
        if mid <= lo || mid >= hi {
            break;
        }
        if enough(mid) { hi = mid } else { lo = mid }
    }
    hi
}

// Random numbers

/// Steele, Lea and Flood's SplitMix64: the same numbers from the same seed on every machine.
pub(crate) struct Random {
    state: u64,
}

impl Random {
    pub fn new(seed: u64) -> Self {
        Random { state: seed }
    }

    pub fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// From 0 up to 1, without 1.
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Between 0 and 1, never either.
    fn inside(&mut self) -> f64 {
        ((self.next() >> 12) as f64 + 0.5) / (1u64 << 52) as f64
    }

    /// A whole number below `n`, each as likely; any 64 bits for 0.
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            return self.next();
        }
        // The last, incomplete run of n numbers is drawn again.
        let end = u64::MAX - (u64::MAX % n + 1) % n;
        loop {
            let x = self.next();
            if x <= end {
                return x % n;
            }
        }
    }

    /// Box and Muller's transform.
    fn normal(&mut self) -> f64 {
        (-2.0 * self.inside().ln()).sqrt() * (2.0 * PI * self.unit()).cos()
    }

    fn exponential(&mut self) -> f64 {
        -self.inside().ln()
    }

    /// Marsaglia and Tsang's method for a gamma variate of scale 1.
    fn gamma(&mut self, a: f64) -> f64 {
        if a < 1.0 {
            return self.gamma(a + 1.0) * (self.inside().ln() / a).exp();
        }
        let d = a - 1.0 / 3.0;
        let c = 1.0 / (9.0 * d).sqrt();
        loop {
            let x = self.normal();
            let v = (1.0 + c * x).powi(3);
            if v > 0.0 && self.inside().ln() < 0.5 * x * x + d - d * v + d * v.ln() {
                return d * v;
            }
        }
    }

    fn beta(&mut self, a: f64, b: f64) -> f64 {
        let (x, y) = (self.gamma(a), self.gamma(b));
        if x + y == 0.0 { 0.5 } else { x / (x + y) }
    }

    /// Knuth's product of uniform numbers, after gamma variates have taken the bulk of a large mean.
    fn poisson(&mut self, mut mean: f64) -> f64 {
        let mut k = 0.0;
        while mean > 16.0 {
            let m = (mean * 0.875).floor();
            let x = self.gamma(m);
            if x > mean {
                return k + self.binomial(m - 1.0, mean / x);
            }
            k += m;
            mean -= x;
        }
        let end = (-mean).exp();
        let mut product = self.inside();
        while product > end {
            k += 1.0;
            product *= self.inside();
        }
        k
    }

    /// Coins, after the median of all their uniform numbers has halved a large count.
    fn binomial(&mut self, mut n: f64, mut p: f64) -> f64 {
        let mut k = 0.0;
        while n > 32.0 {
            let a = 1.0 + (n / 2.0).floor();
            let x = self.beta(a, n + 1.0 - a);
            if x >= p {
                n = a - 1.0;
                p /= x;
            } else {
                k += a;
                n -= a;
                p = (p - x) / (1.0 - x);
            }
        }
        k + (0..n as u32).filter(|_| self.unit() < p).count() as f64
    }
}

/// Runs `f` with the session's random numbers.
pub(crate) fn with_random<T>(env: &mut Env, f: impl FnOnce(&mut Env, &mut Random) -> Result<T>) -> Result<T> {
    let mut random = Random::new(env.random);
    let result = f(env, &mut random);
    env.random = random.state;
    result
}

fn seed(args: &[Expr], env: &mut Env) -> Outcome {
    let state = match args {
        [] => 0,
        // FNV-1a over the digits or the letters.
        [e @ (Expr::Int(_) | Expr::Str(_))] => e.to_string().bytes().fold(0xCBF2_9CE4_8422_2325, |h: u64, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3)),
        _ => return bad("seed_random takes a whole number or a text"),
    };
    env.random = state;
    Ok(Some(Expr::sym("Null")))
}

/// The shape a count or a list of counts asks for: none for one value.
fn shape_of(e: Option<&Expr>, env: &mut Env) -> Result<Vec<usize>> {
    let shape = match e.map(|e| (e, e.items())) {
        None => Vec::new(),
        Some((_, Some(dims))) => dims.iter().map(count).collect::<Result<_>>()?,
        Some((n, None)) => vec![count(n)?],
    };
    let total = shape.iter().fold(1u64, |t, n| t.saturating_mul(*n as u64));
    env.charge(total)?;
    Ok(shape)
}

fn drawn(shape: Vec<usize>, env: &mut Env, mut draw: impl FnMut(&mut Random) -> f64) -> Result<Expr> {
    let values = with_random(env, |_, random| Ok((0..shape.iter().product()).map(|_| draw(random)).collect::<Vec<_>>()))?;
    Ok(if shape.is_empty() { Expr::Real(values[0]) } else { Expr::PackedF64(shape.into(), values.into()) })
}

fn drawn_whole(shape: Vec<usize>, env: &mut Env, mut draw: impl FnMut(&mut Random) -> i64) -> Result<Expr> {
    let values = with_random(env, |_, random| Ok((0..shape.iter().product()).map(|_| draw(random)).collect::<Vec<_>>()))?;
    Ok(if shape.is_empty() { Expr::int(values[0]) } else { Expr::PackedI64(shape.into(), values.into()) })
}

fn random_real(args: &[Expr], env: &mut Env) -> Outcome {
    let (range, dims) = (args.first(), args.get(1));
    let (a, b) = match range.map(|r| (r, r.items())) {
        None => (0.0, 1.0),
        Some((_, Some(ends))) if ends.len() == 2 => (number(&ends[0])?, number(&ends[1])?),
        Some((end, None)) => (0.0, number(end)?),
        _ => return bad("random_real takes a..b"),
    };
    let shape = shape_of(dims, env)?;
    drawn(shape, env, |r| a + (b - a) * r.unit()).map(Some)
}

fn random_integer(args: &[Expr], env: &mut Env) -> Outcome {
    let whole = |e: &Expr| e.as_i64().ok_or_else(|| MathsError::Argument(format!("`{e}` is not a whole number of 64 bits")));
    let (a, b) = match args.first().map(|r| (r, r.items())) {
        None => (0, 1),
        Some((_, Some(ends))) if ends.len() == 2 => (whole(&ends[0])?, whole(&ends[1])?),
        Some((end, None)) => (0, whole(end)?),
        _ => return bad("random_integer takes [from, to]"),
    };
    let (a, b) = (a.min(b), a.max(b));
    let shape = shape_of(args.get(1), env)?;
    let span = (b.wrapping_sub(a) as u64).wrapping_add(1);
    drawn_whole(shape, env, |r| a.wrapping_add(r.below(span) as i64)).map(Some)
}

// Distributions

/// Functions of a double and the parameters.
type OfReal = fn(f64, &[f64]) -> f64;

struct Family {
    name: &'static str,
    help: &'static str,
    /// How many parameters; two of a `range` stand in one list.
    parameters: usize,
    range: bool,
    /// What the parameters are when none are given.
    standard: Option<(i64, i64)>,
    discrete: bool,
    valid: fn(&[f64]) -> bool,
    /// Closed forms: density, share up to `x`, its inverse at `x`. Empty where there is none.
    pdf: &'static str,
    cdf: &'static str,
    quantile: &'static str,
    /// Mean, variance, skewness, kurtosis, entropy.
    moments: [&'static str; 5],
    density: OfReal,
    below: OfReal,
    inverse: OfReal,
    draw: fn(&mut Random, &[f64]) -> f64,
}

fn whole(x: f64) -> bool {
    x.fract() == 0.0
}

static FAMILIES: &[Family] = &[
    Family {
        name: "NormalDistribution",
        help: "normal_distribution(mean, deviation)",
        parameters: 2,
        range: false,
        standard: Some((0, 1)),
        discrete: false,
        valid: |p| p[1] > 0.0,
        pdf: "e**(-(x - a)**2/(2*b**2))/(sqrt(2*pi)*b)",
        cdf: "erfc((a - x)/(sqrt(2)*b))/2",
        quantile: "a + sqrt(2)*b*inverse_erf(2*x - 1)",
        moments: ["a", "b**2", "0", "3", "1/2 + ln(2*pi*b**2)/2"],
        density: |x, p| normal_density((x - p[0]) / p[1]) / p[1],
        below: |x, p| normal_below((x - p[0]) / p[1]),
        inverse: |q, p| p[0] + p[1] * normal_inverse(q),
        draw: |r, p| p[0] + p[1] * r.normal(),
    },
    Family {
        name: "UniformDistribution",
        help: "uniform_distribution([least, greatest])",
        parameters: 2,
        range: true,
        standard: Some((0, 1)),
        discrete: false,
        valid: |p| p[0] < p[1],
        pdf: "piecewise([[1/(b - a), a <= x <= b]], 0)",
        cdf: "piecewise([[0, x < a], [(x - a)/(b - a), x <= b]], 1)",
        quantile: "a + (b - a)*x",
        moments: ["(a + b)/2", "(b - a)**2/12", "0", "9/5", "ln(b - a)"],
        density: |x, p| if (p[0]..=p[1]).contains(&x) { 1.0 / (p[1] - p[0]) } else { 0.0 },
        below: |x, p| ((x - p[0]) / (p[1] - p[0])).clamp(0.0, 1.0),
        inverse: |q, p| p[0] + q * (p[1] - p[0]),
        draw: |r, p| p[0] + (p[1] - p[0]) * r.unit(),
    },
    Family {
        name: "ExponentialDistribution",
        help: "exponential_distribution(rate)",
        parameters: 1,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0,
        pdf: "piecewise([[a*e**(-a*x), x >= 0]], 0)",
        cdf: "piecewise([[1 - e**(-a*x), x >= 0]], 0)",
        quantile: "-ln(1 - x)/a",
        moments: ["1/a", "1/a**2", "2", "9", "1 - ln(a)"],
        density: |x, p| if x >= 0.0 { p[0] * (-p[0] * x).exp() } else { 0.0 },
        below: |x, p| if x > 0.0 { -(-p[0] * x).exp_m1() } else { 0.0 },
        inverse: |q, p| -(-q).ln_1p() / p[0],
        draw: |r, p| r.exponential() / p[0],
    },
    Family {
        name: "PoissonDistribution",
        help: "poisson_distribution(mean)",
        parameters: 1,
        range: false,
        standard: None,
        discrete: true,
        valid: |p| p[0] > 0.0,
        pdf: "piecewise([[a**x*e**(-a)/factorial(x), x >= 0]], 0)",
        cdf: "piecewise([[gamma_regularized(floor(x) + 1, a), x >= 0]], 0)",
        quantile: "",
        moments: ["a", "a", "1/sqrt(a)", "3 + 1/a", ""],
        density: |x, p| if x >= 0.0 && whole(x) { (x * p[0].ln() - p[0] - ln_gamma(x + 1.0)).exp() } else { 0.0 },
        below: |x, p| if x >= 0.0 { incomplete_gamma(x.floor() + 1.0, p[0]).1 } else { 0.0 },
        inverse: |q, p| if q == 1.0 { f64::INFINITY } else { invert_whole(&|k| incomplete_gamma(k + 1.0, p[0]).1, q, 0.0, p[0] + p[0].sqrt() * normal_inverse(q).max(-1e9)) },
        draw: |r, p| r.poisson(p[0]),
    },
    Family {
        name: "BinomialDistribution",
        help: "binomial_distribution(trials, chance)",
        parameters: 2,
        range: false,
        standard: None,
        discrete: true,
        valid: |p| p[0] >= 0.0 && whole(p[0]) && (0.0..=1.0).contains(&p[1]),
        pdf: "piecewise([[factorial(a)/(factorial(x)*factorial(a - x))*b**x*(1 - b)**(a - x), 0 <= x <= a]], 0)",
        cdf: "piecewise([[0, x < 0], [beta_regularized(1 - b, a - floor(x), floor(x) + 1), x < a]], 1)",
        quantile: "",
        moments: ["a*b", "a*b*(1 - b)", "(1 - 2*b)/sqrt(a*b*(1 - b))", "3 + (1 - 6*b*(1 - b))/(a*b*(1 - b))", ""],
        density: |x, p| {
            let (n, q) = (p[0], p[1]);
            let times_ln = |k: f64, x: f64| if k == 0.0 { 0.0 } else { k * x };
            if !(0.0..=n).contains(&x) || !whole(x) { 0.0 } else { (ln_gamma(n + 1.0) - ln_gamma(x + 1.0) - ln_gamma(n - x + 1.0) + times_ln(x, q.ln()) + times_ln(n - x, (-q).ln_1p())).exp() }
        },
        below: |x, p| if x < 0.0 { 0.0 } else if x >= p[0] { 1.0 } else { incomplete_beta(1.0 - p[1], p[1], p[0] - x.floor(), x.floor() + 1.0).0 },
        inverse: |q, p| {
            let share = |k: f64| if k >= p[0] { 1.0 } else { incomplete_beta(1.0 - p[1], p[1], p[0] - k, k + 1.0).0 };
            invert_whole(&share, q, 0.0, (p[0] * p[1] + (p[0] * p[1] * (1.0 - p[1])).sqrt() * normal_inverse(q).clamp(-40.0, 40.0)).min(p[0])).min(p[0])
        },
        draw: |r, p| r.binomial(p[0], p[1]),
    },
    Family {
        name: "GammaDistribution",
        help: "gamma_distribution(shape, scale)",
        parameters: 2,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0 && p[1] > 0.0,
        pdf: "piecewise([[x**(a - 1)*e**(-x/b)/(b**a*gamma(a)), x > 0]], 0)",
        cdf: "piecewise([[1 - gamma_regularized(a, x/b), x > 0]], 0)",
        quantile: "",
        moments: ["a*b", "a*b**2", "2/sqrt(a)", "3 + 6/a", "a + ln(b) + log_gamma(a) + (1 - a)*poly_gamma(a)"],
        density: |x, p| gamma_density(x, p[0], p[1]),
        below: |x, p| if x > 0.0 { incomplete_gamma(p[0], x / p[1]).0 } else { 0.0 },
        inverse: |q, p| p[1] * gamma_inverse(q, p[0]),
        draw: |r, p| p[1] * r.gamma(p[0]),
    },
    Family {
        name: "BetaDistribution",
        help: "beta_distribution(a, b)",
        parameters: 2,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0 && p[1] > 0.0,
        pdf: "piecewise([[x**(a - 1)*(1 - x)**(b - 1)*gamma(a + b)/(gamma(a)*gamma(b)), 0 < x < 1]], 0)",
        cdf: "piecewise([[0, x <= 0], [beta_regularized(x, a, b), x < 1]], 1)",
        quantile: "",
        moments: [
            "a/(a + b)", "a*b/((a + b)**2*(a + b + 1))", "2*(b - a)*sqrt(a + b + 1)/((a + b + 2)*sqrt(a*b))",
            "3 + 6*((a - b)**2*(a + b + 1) - a*b*(a + b + 2))/(a*b*(a + b + 2)*(a + b + 3))",
            "log_gamma(a) + log_gamma(b) - log_gamma(a + b) - (a - 1)*poly_gamma(a) - (b - 1)*poly_gamma(b) + (a + b - 2)*poly_gamma(a + b)",
        ],
        density: |x, p| if x > 0.0 && x < 1.0 { (ln_gamma(p[0] + p[1]) - ln_gamma(p[0]) - ln_gamma(p[1]) + (p[0] - 1.0) * x.ln() + (p[1] - 1.0) * (-x).ln_1p()).exp() } else { 0.0 },
        below: |x, p| if x <= 0.0 { 0.0 } else { incomplete_beta(x.min(1.0), 1.0 - x.min(1.0), p[0], p[1]).0 },
        inverse: |q, p| {
            if q == 0.0 || q == 1.0 {
                return q;
            }
            // x = 1/(1 + e^-u), so both ends are far away.
            let u = invert(&|u| incomplete_beta(1.0 / (1.0 + (-u).exp()), 1.0 / (1.0 + u.exp()), p[0], p[1]).0, q);
            1.0 / (1.0 + (-u).exp())
        },
        draw: |r, p| r.beta(p[0], p[1]),
    },
    Family {
        name: "ChiSquareDistribution",
        help: "chi_square_distribution(freedom)",
        parameters: 1,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0,
        pdf: "piecewise([[x**(a/2 - 1)*e**(-x/2)/(2**(a/2)*gamma(a/2)), x > 0]], 0)",
        cdf: "piecewise([[1 - gamma_regularized(a/2, x/2), x > 0]], 0)",
        quantile: "",
        moments: ["a", "2*a", "2*sqrt(2/a)", "3 + 12/a", "a/2 + ln(2) + log_gamma(a/2) + (1 - a/2)*poly_gamma(a/2)"],
        density: |x, p| gamma_density(x, 0.5 * p[0], 2.0),
        below: |x, p| if x > 0.0 { incomplete_gamma(0.5 * p[0], 0.5 * x).0 } else { 0.0 },
        inverse: |q, p| 2.0 * gamma_inverse(q, 0.5 * p[0]),
        draw: |r, p| 2.0 * r.gamma(0.5 * p[0]),
    },
    Family {
        name: "StudentTDistribution",
        help: "student_t_distribution(freedom)",
        parameters: 1,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0,
        pdf: "gamma((a + 1)/2)/(sqrt(a*pi)*gamma(a/2))*(1 + x**2/a)**(-(a + 1)/2)",
        cdf: "piecewise([[beta_regularized(a/(a + x**2), a/2, 1/2)/2, x <= 0]], 1 - beta_regularized(a/(a + x**2), a/2, 1/2)/2)",
        quantile: "",
        moments: [
            "piecewise([[0, a > 1]], nan)", "piecewise([[a/(a - 2), a > 2], [inf, a > 1]], nan)", "piecewise([[0, a > 3]], nan)",
            "piecewise([[3 + 6/(a - 4), a > 4], [inf, a > 2]], nan)",
            "(a + 1)/2*(poly_gamma((a + 1)/2) - poly_gamma(a/2)) + ln(a*pi)/2 + log_gamma(a/2) - log_gamma((a + 1)/2)",
        ],
        density: |x, p| (ln_gamma(0.5 * (p[0] + 1.0)) - ln_gamma(0.5 * p[0]) - 0.5 * (p[0] * PI).ln() - 0.5 * (p[0] + 1.0) * (x * x / p[0]).ln_1p()).exp(),
        below: |x, p| {
            let tail = student_tail(x.abs(), p[0]);
            if x <= 0.0 { tail } else { 1.0 - tail }
        },
        inverse: |q, p| {
            if q == 0.5 {
                return 0.0;
            }
            let tail = q.min(1.0 - q);
            let t = if tail == 0.0 { f64::INFINITY } else { invert(&|u| -student_tail(u.exp(), p[0]), -tail).exp() };
            if q < 0.5 { -t } else { t }
        },
        draw: |r, p| r.normal() / (2.0 * r.gamma(0.5 * p[0]) / p[0]).sqrt(),
    },
    Family {
        name: "CauchyDistribution",
        help: "cauchy_distribution(centre, width)",
        parameters: 2,
        range: false,
        standard: Some((0, 1)),
        discrete: false,
        valid: |p| p[1] > 0.0,
        pdf: "1/(pi*b*(1 + ((x - a)/b)**2))",
        cdf: "1/2 + atan((x - a)/b)/pi",
        quantile: "a + b*tan(pi*(x - 1/2))",
        moments: ["nan", "nan", "nan", "nan", "ln(4*pi*b)"],
        density: |x, p| 1.0 / (PI * p[1] * (1.0 + ((x - p[0]) / p[1]).powi(2))),
        // By the angle from the far side, which keeps its digits in the lower tail.
        below: |x, p| 1f64.atan2((p[0] - x) / p[1]) / PI,
        inverse: |q, p| if q == 0.0 || q == 1.0 { (q - 0.5) * f64::INFINITY } else if q == 0.5 { p[0] } else { p[0] - p[1] / (PI * q).tan() },
        draw: |r, p| p[0] + p[1] * (PI * (r.inside() - 0.5)).tan(),
    },
    Family {
        name: "LogNormalDistribution",
        help: "log_normal_distribution(mean, deviation), of the logarithm",
        parameters: 2,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[1] > 0.0,
        pdf: "piecewise([[e**(-(ln(x) - a)**2/(2*b**2))/(sqrt(2*pi)*b*x), x > 0]], 0)",
        cdf: "piecewise([[erfc((a - ln(x))/(sqrt(2)*b))/2, x > 0]], 0)",
        quantile: "e**(a + sqrt(2)*b*inverse_erf(2*x - 1))",
        moments: ["e**(a + b**2/2)", "(e**(b**2) - 1)*e**(2*a + b**2)", "(e**(b**2) + 2)*sqrt(e**(b**2) - 1)", "e**(4*b**2) + 2*e**(3*b**2) + 3*e**(2*b**2) - 3", "a + 1/2 + ln(2*pi*b**2)/2"],
        density: |x, p| if x > 0.0 { normal_density((x.ln() - p[0]) / p[1]) / (p[1] * x) } else { 0.0 },
        below: |x, p| if x > 0.0 { normal_below((x.ln() - p[0]) / p[1]) } else { 0.0 },
        inverse: |q, p| (p[0] + p[1] * normal_inverse(q)).exp(),
        draw: |r, p| (p[0] + p[1] * r.normal()).exp(),
    },
    Family {
        name: "WeibullDistribution",
        help: "weibull_distribution(shape, scale)",
        parameters: 2,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0 && p[1] > 0.0,
        pdf: "piecewise([[a/b*(x/b)**(a - 1)*e**(-(x/b)**a), x > 0]], 0)",
        cdf: "piecewise([[1 - e**(-(x/b)**a), x > 0]], 0)",
        quantile: "b*(-ln(1 - x))**(1/a)",
        moments: [
            "b*gamma(1 + 1/a)", "b**2*(gamma(1 + 2/a) - gamma(1 + 1/a)**2)",
            "(2*gamma(1 + 1/a)**3 - 3*gamma(1 + 1/a)*gamma(1 + 2/a) + gamma(1 + 3/a))/(gamma(1 + 2/a) - gamma(1 + 1/a)**2)**(3/2)",
            "(-3*gamma(1 + 1/a)**4 + 6*gamma(1 + 1/a)**2*gamma(1 + 2/a) - 4*gamma(1 + 1/a)*gamma(1 + 3/a) + gamma(1 + 4/a))/(gamma(1 + 2/a) - gamma(1 + 1/a)**2)**2",
            "euler_gamma*(1 - 1/a) + ln(b/a) + 1",
        ],
        density: |x, p| if x > 0.0 { p[0] / p[1] * (x / p[1]).powf(p[0] - 1.0) * (-(x / p[1]).powf(p[0])).exp() } else { 0.0 },
        below: |x, p| if x > 0.0 { -(-(x / p[1]).powf(p[0])).exp_m1() } else { 0.0 },
        inverse: |q, p| p[1] * (-(-q).ln_1p()).powf(1.0 / p[0]),
        draw: |r, p| p[1] * r.exponential().powf(1.0 / p[0]),
    },
    Family {
        name: "ParetoDistribution",
        help: "pareto_distribution(least, shape)",
        parameters: 2,
        range: false,
        standard: None,
        discrete: false,
        valid: |p| p[0] > 0.0 && p[1] > 0.0,
        pdf: "piecewise([[b*a**b*x**(-b - 1), x >= a]], 0)",
        cdf: "piecewise([[1 - (a/x)**b, x >= a]], 0)",
        quantile: "a*(1 - x)**(-1/b)",
        moments: [
            "piecewise([[a*b/(b - 1), b > 1]], inf)", "piecewise([[a**2*b/((b - 1)**2*(b - 2)), b > 2], [inf, b > 1]], nan)",
            "piecewise([[2*(b + 1)/(b - 3)*sqrt((b - 2)/b), b > 3]], nan)", "piecewise([[3 + 6*(b**3 + b**2 - 6*b - 2)/(b*(b - 3)*(b - 4)), b > 4]], nan)",
            "ln(a/b) + 1/b + 1",
        ],
        density: |x, p| if x >= p[0] { p[1] / x * (p[0] / x).powf(p[1]) } else { 0.0 },
        below: |x, p| if x > p[0] { -(p[1] * (p[0] / x).ln()).exp_m1() } else { 0.0 },
        inverse: |q, p| p[0] * (-(-q).ln_1p() / p[1]).exp(),
        draw: |r, p| p[0] * (r.exponential() / p[1]).exp(),
    },
    Family {
        name: "GeometricDistribution",
        help: "geometric_distribution(chance): failures before the first success",
        parameters: 1,
        range: false,
        standard: None,
        discrete: true,
        valid: |p| p[0] > 0.0 && p[0] <= 1.0,
        pdf: "piecewise([[a*(1 - a)**x, x >= 0]], 0)",
        cdf: "piecewise([[1 - (1 - a)**(floor(x) + 1), x >= 0]], 0)",
        quantile: "",
        moments: ["1/a - 1", "(1 - a)/a**2", "(2 - a)/sqrt(1 - a)", "9 + a**2/(1 - a)", "-((1 - a)*ln(1 - a) + a*ln(a))/a"],
        density: |x, p| if x >= 0.0 && whole(x) { p[0] * (1.0 - p[0]).powf(x) } else { 0.0 },
        below: |x, p| if x >= 0.0 { -((x.floor() + 1.0) * (-p[0]).ln_1p()).exp_m1() } else { 0.0 },
        inverse: |q, p| if q == 1.0 { f64::INFINITY } else { invert_whole(&|k| -((k + 1.0) * (-p[0]).ln_1p()).exp_m1(), q, 0.0, (-q).ln_1p() / (-p[0]).ln_1p()) },
        draw: |r, p| if p[0] == 1.0 { 0.0 } else { (-r.exponential() / (-p[0]).ln_1p()).floor() },
    },
    Family {
        name: "DiscreteUniformDistribution",
        help: "discrete_uniform_distribution([least, greatest])",
        parameters: 2,
        range: true,
        standard: Some((0, 1)),
        discrete: true,
        valid: |p| p[0] <= p[1] && whole(p[0]) && whole(p[1]),
        pdf: "piecewise([[1/(b - a + 1), a <= x <= b]], 0)",
        cdf: "piecewise([[0, x < a], [(floor(x) - a + 1)/(b - a + 1), x < b]], 1)",
        quantile: "a - 1 + max(1, ceil(x*(b - a + 1)))",
        moments: ["(a + b)/2", "((b - a + 1)**2 - 1)/12", "0", "3 - 6*((b - a + 1)**2 + 1)/(5*((b - a + 1)**2 - 1))", "ln(b - a + 1)"],
        density: |x, p| if (p[0]..=p[1]).contains(&x) && whole(x) { 1.0 / (p[1] - p[0] + 1.0) } else { 0.0 },
        below: |x, p| ((x.floor() - p[0] + 1.0) / (p[1] - p[0] + 1.0)).clamp(0.0, 1.0),
        inverse: |q, p| p[0] - 1.0 + (q * (p[1] - p[0] + 1.0)).ceil().max(1.0),
        draw: |r, p| p[0] + r.below((p[1] - p[0]) as u64 + 1) as f64,
    },
];

fn gamma_density(x: f64, shape: f64, scale: f64) -> f64 {
    if x > 0.0 { ((shape - 1.0) * (x / scale).ln() - x / scale - ln_gamma(shape)).exp() / scale } else { 0.0 }
}

fn gamma_inverse(q: f64, shape: f64) -> f64 {
    if q == 0.0 || q == 1.0 {
        return q * f64::MAX * 2.0;
    }
    invert(&|u| incomplete_gamma(shape, u.exp()).0, q).exp()
}

/// The share of Student's distribution above `t >= 0`.
fn student_tail(t: f64, freedom: f64) -> f64 {
    let all = freedom + t * t;
    if all == f64::INFINITY { 0.0 } else { 0.5 * incomplete_beta(freedom / all, t * t / all, 0.5 * freedom, 0.5).0 }
}

/// A distribution with its parameters, which have been checked where they are numbers.
struct Distribution {
    family: &'static Family,
    parameters: Vec<Expr>,
    /// The parameters as doubles, when all are numbers.
    numbers: Option<Vec<f64>>,
}

impl Distribution {
    fn read(e: &Expr) -> Result<Option<Distribution>> {
        let Some((name, args)) = e.as_call() else { return Ok(None) };
        let Some(family) = FAMILIES.iter().find(|f| f.name == name) else { return Ok(None) };
        let parameters = match (args, family.standard) {
            ([], Some((a, b))) => vec![Expr::int(a), Expr::int(b)],
            ([range], _) if family.range => range.items().map(|i| i.into_owned()).unwrap_or_default(),
            _ => args.to_vec(),
        };
        if parameters.len() != family.parameters {
            return bad(format!("write {}", family.help));
        }
        let numbers: Option<Vec<f64>> = parameters.iter().map(to_real).collect();
        if numbers.as_ref().is_some_and(|p| !p.iter().all(|x| x.is_finite()) || !(family.valid)(p)) {
            return Err(MathsError::Domain(format!("{e}: a parameter is out of its range")));
        }
        Ok(Some(Distribution { family, parameters, numbers }))
    }

    /// A closed form with the parameters, and `x`, in place.
    fn formula(&self, source: &str, x: Option<&Expr>, env: &mut Env) -> Result<Expr> {
        let e = crate::syntax::formula(source)?;
        let names = ["a", "b"].iter().zip(&self.parameters).map(|(n, p)| (*n, p));
        let values: Vec<(SymId, Expr)> = names.chain(x.map(|x| ("x", x))).map(|(n, e)| (SymId::new(n), e.clone())).collect();
        env.evaluate(&fill(&e, &values))
    }

    /// `[distribution, x]`: exact where there is a closed form, else a double.
    fn at(&self, x: &Expr, source: &str, f: OfReal, env: &mut Env) -> Outcome {
        if let Some(items) = x.items() {
            env.charge(items.len() as u64)?;
            let values = items.iter().map(|x| self.at(x, source, f, env)).collect::<Result<Option<Vec<_>>>>()?;
            return Ok(values.map(pack));
        }
        let at = to_real(x);
        let inexact = |e: &Expr| matches!(e, Expr::Real(_));
        if let (Some(p), Some(x), true) = (&self.numbers, at, inexact(x) || self.parameters.iter().any(inexact)) {
            return Ok(Some(real(f(x, p))));
        }
        if source.is_empty() {
            return Ok(self.numbers.as_ref().zip(at).map(|(p, x)| real(f(x, p))));
        }
        let e = self.formula(source, Some(x), env)?;
        match (&self.numbers, at) {
            (Some(p), Some(x)) if has_special(&e) => Ok(Some(real(f(x, p)))),
            _ => Ok(Some(e)),
        }
    }

    fn moment(&self, i: usize, env: &mut Env) -> Outcome {
        let source = self.family.moments[i];
        if source.is_empty() {
            // The entropy of a whole number of events: a sum until the rest is nothing.
            let Some(p) = &self.numbers else { return Ok(None) };
            let (mut sum, mut k) = (0.0, 0.0);
            loop {
                env.charge(1)?;
                let share = (self.family.density)(k, p);
                sum -= if share > 0.0 { share * share.ln() } else { 0.0 };
                k += 1.0;
                if 1.0 - (self.family.below)(k - 1.0, p) < 1e-15 {
                    return Ok(Some(Expr::Real(sum)));
                }
            }
        }
        self.formula(source, None, env).map(Some)
    }
}

fn real(x: f64) -> Expr {
    match x {
        f64::INFINITY => Expr::sym("Infinity"),
        f64::NEG_INFINITY => crate::expr::arith::negate(Expr::sym("Infinity")),
        _ => Expr::Real(x),
    }
}

/// Functions whose doubles, taken by the closed forms, would lose the tails.
fn has_special(e: &Expr) -> bool {
    matches!(e.as_call(), Some(("InverseErf" | "GammaRegularized" | "BetaRegularized", _))) || e.any_child(&mut has_special)
}

fn quantile_of(d: &Distribution, q: &Expr, env: &mut Env) -> Outcome {
    let outside = |e: &Expr| to_real(e).is_some_and(|q| !(0.0..=1.0).contains(&q));
    if outside(q) || q.items().is_some_and(|i| i.iter().any(outside)) {
        return Err(MathsError::Domain(format!("{q} is not a share between 0 and 1")));
    }
    // The ends of an unbounded range have no closed form.
    let end = to_real(q).is_some_and(|q| q == 0.0 || q == 1.0);
    let answer = d.at(q, if end { "" } else { d.family.quantile }, d.family.inverse, env)?;
    // The values of a discrete distribution are whole numbers.
    let exact = |e: &Expr| to_real(e).filter(|x| whole(*x) && x.abs() < 1e15).map(|x| Expr::int(x as i64));
    Ok(answer.map(|a| match a.items() {
        _ if !d.family.discrete => a,
        Some(items) => pack(items.iter().map(|e| exact(e).unwrap_or_else(|| e.clone())).collect()),
        None => exact(&a).unwrap_or(a),
    }))
}

// Data

/// The values of a list; `None` for anything else, or an empty one.
fn values(e: &Expr) -> Option<Vec<Expr>> {
    e.items().filter(|i| !i.is_empty()).map(|i| i.into_owned())
}

/// The doubles of a list whose values are doubles, not exact.
fn reals(e: &Expr) -> Option<Vec<f64>> {
    match Tensor::read(e)? {
        Tensor { shape, data: Data::Real(v) } if shape.len() == 1 && !v.is_empty() => Some(v),
        _ => None,
    }
}

fn mean_of_reals(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

/// The sum over a list divided by `n`, in lowest terms where it has symbols.
fn share(terms: Vec<Expr>, n: usize, env: &mut Env) -> Result<Expr> {
    env.charge(terms.len() as u64)?;
    let e = divide(plus(terms)?, Expr::int(n as i64))?;
    if e.is_list() || e.variables().is_empty() { Ok(e) } else { Ok(together(env, &e)?.0) }
}

fn mean(list: Vec<Expr>, env: &mut Env) -> Result<Expr> {
    let n = list.len();
    share(list, n, env)
}

fn deviations(list: &[Expr], env: &mut Env) -> Result<Vec<Expr>> {
    let middle = mean(list.to_vec(), env)?;
    list.iter().map(|x| minus(x.clone(), middle.clone())).collect()
}

/// The sum of products of deviations over `n - 1`; the second one conjugated.
fn covariance(x: &Expr, y: &Expr, env: &mut Env) -> Outcome {
    if let (Some(x), Some(y)) = (reals(x), reals(y)) {
        if x.len() == y.len() && x.len() > 1 {
            let (mx, my) = (mean_of_reals(&x), mean_of_reals(&y));
            return Ok(Some(Expr::Real(x.iter().zip(&y).map(|(x, y)| (x - mx) * (y - my)).sum::<f64>() / (x.len() - 1) as f64)));
        }
    }
    let (Some(x), Some(y)) = (values(x), values(y)) else { return Ok(None) };
    if x.len() != y.len() || x.len() < 2 {
        return bad("at least two values are needed, as many in each list");
    }
    let (dx, mut dy) = (deviations(&x, env)?, deviations(&y, env)?);
    if dy.iter().any(|d| matches!(d, Expr::Complex(..)) || d.contains(&Expr::sym("I"))) {
        dy = dy.into_iter().map(|d| env.apply(&Expr::sym("Conjugate"), vec![d])).collect::<Result<_>>()?;
    }
    let products = dx.into_iter().zip(dy).map(|(a, b)| times([a, b])).collect::<Result<Vec<_>>>()?;
    share(products, x.len() - 1, env).map(Some)
}

fn correlation(x: &Expr, y: &Expr, env: &mut Env) -> Outcome {
    let (Some(xy), Some(xx), Some(yy)) = (covariance(x, y, env)?, covariance(x, x, env)?, covariance(y, y, env)?) else { return Ok(None) };
    if xx.is_zero() || yy.is_zero() {
        return Ok(Some(Expr::sym("Indeterminate")));
    }
    divide(xy, sqrt(times([xx, yy])?)?).map(Some)
}

/// `f` of two lists, or of each pair of columns of a matrix.
fn on_pairs(args: &[Expr], f: fn(&Expr, &Expr, &mut Env) -> Outcome, env: &mut Env) -> Outcome {
    match args {
        [x, y] => f(x, y, env),
        [m] => {
            if !values(m).is_some_and(|rows| rows[0].is_list()) {
                return Ok(None);
            }
            let Some(columns) = env.apply(&Expr::sym("Transpose"), vec![m.clone()])?.items().map(|c| c.into_owned()) else { return Ok(None) };
            let rows = columns.iter().map(|x| columns.iter().map(|y| f(x, y, env)).collect::<Result<Option<Vec<_>>>>()).collect::<Result<Option<Vec<_>>>>()?;
            Ok(rows.map(|r| pack(r.into_iter().map(pack).collect())))
        }
        _ => Ok(None),
    }
}

/// The mean of the `k`-th powers of the deviations over that of their squares to the power `k/2`.
fn standard_moment(list: Vec<Expr>, k: i64, env: &mut Env) -> Outcome {
    let d = deviations(&list, env)?;
    let mut moment = |k: i64| share(d.iter().map(|d| power(d.clone(), Expr::int(k))).collect::<Result<Vec<_>>>()?, d.len(), env);
    let (top, spread) = (moment(k)?, moment(2)?);
    if spread.is_zero() {
        return Ok(Some(Expr::sym("Indeterminate")));
    }
    divide(top, power(spread, Expr::ratio(k, 2))?).map(Some)
}

/// The list in order of size; `None` when a value has none.
fn sorted(list: Vec<Expr>, env: &mut Env) -> Result<Option<Vec<Expr>>> {
    env.charge(list.len() as u64 * 4)?;
    let size = |e: &Expr| match to_quantity(e).filter(|q| !q.dim.is_none()) {
        Some(q) => Ok(Some(q.base_value()?.to_f64())),
        None => Ok(to_real(e)),
    };
    let Some(sizes) = list.iter().map(size).collect::<Result<Option<Vec<_>>>>()? else { return Ok(None) };
    let mut keyed: Vec<(f64, Expr)> = sizes.into_iter().zip(list).collect();
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(Some(keyed.into_iter().map(|k| k.1).collect()))
}

fn quantile_in(sorted: &[Expr], q: &Expr, [a, b, c, d]: &[BigRat; 4]) -> Result<Expr> {
    let exact = q.as_rat().or_else(|| BigRat::from_f64(number(q).ok()?)).filter(|q| !q.is_negative() && *q <= BigRat::one());
    let Some(q) = exact else { return Err(MathsError::Domain(format!("{q} is not a share between 0 and 1"))) };
    let n = sorted.len() as i64;
    let at = a + &(&(&BigRat::from_i64(n) + b) * &q);
    let floor = at.floor();
    let rest = &at - &BigRat::from_int(floor.clone());
    let element = |i: i64| sorted[(i.clamp(1, n) - 1) as usize].clone();
    let i = floor.to_i64().unwrap_or(0);
    let low = element(i);
    let high = element(if rest.is_zero() { i } else { i + 1 });
    if low == high {
        return Ok(low);
    }
    let part = c + &(d * &rest);
    if part.is_one() {
        return Ok(high);
    }
    plus([low.clone(), times([Expr::rat(part), minus(high, low)?])?])
}

fn quantile(args: &[Expr], env: &mut Env) -> Outcome {
    let (e, q, rule) = match args {
        [e, q] => (e, q, None),
        [e, q, rule] => (e, q, Some(rule)),
        _ => return Ok(None),
    };
    if let Some(d) = Distribution::read(e)? {
        return quantile_of(&d, q, env);
    }
    let rule = match rule {
        None => [BigRat::zero(), BigRat::zero(), BigRat::one(), BigRat::zero()],
        Some(rule) => match Tensor::read(rule) {
            Some(Tensor { shape, data: Data::Exact(v) }) if shape == [2, 2] => v.try_into().map_err(|_| MathsError::Argument("quantile takes [[a, b], [c, d]]".into()))?,
            _ => return bad("quantile takes [[a, b], [c, d]]"),
        },
    };
    let Some(list) = values(e) else { return Ok(None) };
    let Some(list) = sorted(list, env)? else { return Ok(None) };
    match q.items() {
        Some(all) => all.iter().map(|q| quantile_in(&list, q, &rule)).collect::<Result<Vec<_>>>().map(|v| Some(pack(v))),
        None => quantile_in(&list, q, &rule).map(Some),
    }
}

fn median(list: Vec<Expr>, env: &mut Env) -> Outcome {
    let Some(list) = sorted(list, env)? else { return Ok(None) };
    let n = list.len();
    if n % 2 == 1 { Ok(Some(list[n / 2].clone())) } else { mean(list[n / 2 - 1..=n / 2].to_vec(), env).map(Some) }
}

/// `[edges, counts]`: the last bin holds its upper edge too.
fn histogram(args: &[Expr], env: &mut Env) -> Outcome {
    let Some(list) = args.first().filter(|_| args.len() <= 2) else { return Ok(None) };
    let Some(mut data) = list.items().filter(|i| !i.is_empty()).and_then(|i| i.iter().map(to_real).collect::<Option<Vec<_>>>()) else { return Ok(None) };
    env.charge(data.len() as u64 * 4)?;
    data.sort_by(f64::total_cmp);
    let (lo, hi) = (data[0], data[data.len() - 1]);
    if !lo.is_finite() || !hi.is_finite() {
        return bad("histogram_list takes finite values");
    }
    let even = |lo: f64, hi: f64, n: usize| (0..=n).map(|i| if i == n { hi } else { lo + (hi - lo) * i as f64 / n as f64 }).collect::<Vec<_>>();
    let spread = |lo: f64, hi: f64| if hi > lo { (lo, hi) } else { (lo - 0.5, hi + 0.5) };
    let steps = |a: f64, b: f64, d: f64, env: &mut Env| {
        if d <= 0.0 || b <= a {
            return bad("the bins need a width above 0 and a range");
        }
        // A last bin that misses the end by rounding is none.
        let n = ((b - a) / d - 1e-9).ceil().max(1.0);
        env.charge(n as u64)?;
        Ok((0..=n as usize).map(|i| a + d * i as f64).collect::<Vec<_>>())
    };
    let aligned = |d: f64, env: &mut Env| {
        let first = (lo / d).floor() * d;
        steps(first, if hi >= first + d { ((hi / d).floor() + 1.0) * d } else { first + d }, d, env)
    };
    let edges = match args.get(1).map(|s| (s, s.items())) {
        None => {
            // Freedman and Diaconis: twice the middle half of the data over the cube root of their number.
            let at = |q: f64| data[((data.len() - 1) as f64 * q).round() as usize];
            let width = 2.0 * (at(0.75) - at(0.25)) / (data.len() as f64).cbrt();
            let n = if width > 0.0 { ((hi - lo) / width).ceil().clamp(1.0, data.len() as f64) } else { (data.len() as f64).log2().ceil() + 1.0 };
            let (lo, hi) = spread(lo, hi);
            even(lo, hi, n as usize)
        }
        Some((n, None)) => {
            let n = count(n)?;
            env.charge(n as u64)?;
            let (lo, hi) = spread(lo, hi);
            even(lo, hi, n)
        }
        Some((_, Some(spec))) => match spec.as_ref() {
            [edges] if edges.is_list() => {
                let edges = edges.to_f64s().unwrap_or_default();
                if edges.len() < 2 || edges.windows(2).any(|w| w[0] >= w[1]) {
                    return bad("the edges of the bins must rise");
                }
                edges
            }
            [d] => aligned(number(d)?, env)?,
            [a, b, d] => steps(number(a)?, number(b)?, number(d)?, env)?,
            _ => return bad("histogram_list takes a number of bins, [width], [from, to, width] or [[edge, ...]]"),
        },
    };
    let mut counts = vec![0i64; edges.len() - 1];
    for x in data {
        let i = edges.partition_point(|e| *e <= x);
        if i > 0 && i < edges.len() {
            counts[i - 1] += 1;
        } else if i == edges.len() && x == edges[i - 1] {
            counts[i - 2] += 1;
        }
    }
    Ok(Some(Expr::list([Expr::vector(edges), Expr::PackedI64([counts.len()].into(), counts.into())])))
}

/// `-p*ln(p)` summed over the shares of the different elements.
fn entropy(list: Vec<Expr>, env: &mut Env) -> Result<Expr> {
    env.charge(list.len() as u64)?;
    let mut counts: std::collections::HashMap<&Expr, i64> = std::collections::HashMap::new();
    list.iter().for_each(|x| *counts.entry(x).or_default() += 1);
    let mut counts: Vec<i64> = counts.into_values().collect();
    counts.sort_unstable();
    let n = list.len() as i64;
    let log = |k: i64, env: &mut Env| env.apply(&Expr::sym("Log"), vec![Expr::int(k)]);
    let mut terms = vec![log(n, env)?];
    for k in counts {
        terms.push(times([Expr::ratio(-k, n), log(k, env)?])?);
    }
    plus(terms)
}

/// Moment `i` of a distribution, or `f` of a list.
fn describe(args: &[Expr], i: usize, f: fn(Vec<Expr>, &mut Env) -> Outcome, env: &mut Env) -> Outcome {
    let [e] = args else { return Ok(None) };
    if let Some(d) = Distribution::read(e)? {
        return d.moment(i, env);
    }
    match values(e) {
        Some(list) => f(list, env),
        None => Ok(None),
    }
}

fn variance(list: Vec<Expr>, env: &mut Env) -> Outcome {
    if list[0].is_list() {
        // Each column by itself.
        let Some(columns) = env.apply(&Expr::sym("Transpose"), vec![pack(list)])?.items().map(|c| c.into_owned()) else { return Ok(None) };
        return Ok(columns.into_iter().map(|c| covariance(&c, &c, env)).collect::<Result<Option<Vec<_>>>>()?.map(pack));
    }
    let list = pack(list);
    covariance(&list, &list, env)
}

fn register(r: &mut Registry) {
    // Heads that stay as they are.
    for f in FAMILIES {
        r.function(f.name, f.help, |_, _| Ok(None));
    }
    macro_rules! of_distribution {
        ($name:literal, $help:literal, $source:ident, $f:ident) => {
            r.function($name, $help, |env, args| {
                let [d, x] = args else { return Ok(None) };
                let Some(d) = Distribution::read(d)? else { return Ok(None) };
                // Between whole numbers a discrete distribution has nothing.
                let between = d.family.discrete && $name == "PDF" && to_real(x).is_some_and(|x| !whole(x));
                if between { Ok(Some(Expr::zero())) } else { d.at(x, d.family.$source, d.family.$f, env) }
            });
        };
    }
    of_distribution!("PDF", "pdf(distribution, x): the density at x, or the chance of x", pdf, density);
    of_distribution!("CDF", "cdf(distribution, x): the chance of at most x", cdf, below);
    r.function("InverseCDF", "inverse_cdf(distribution, p): the least x with a chance of p up to it", |env, args| {
        let [d, q] = args else { return Ok(None) };
        match Distribution::read(d)? {
            Some(d) => quantile_of(&d, q, env),
            None => Ok(None),
        }
    });
    r.function("Mean", "mean(list), mean(distribution)", |env, args| describe(args, 0, |l, env| mean(l, env).map(Some), env));
    r.function("Variance", "variance(list), variance(distribution): of a list, over its length less 1", |env, args| describe(args, 1, variance, env));
    r.function("StandardDeviation", "standard_deviation(list), standard_deviation(distribution)", |env, args| match describe(args, 1, variance, env)? {
        Some(v) => sqrt(v).map(Some),
        None => Ok(None),
    });
    r.function("Skewness", "skewness(list), skewness(distribution)", |env, args| describe(args, 2, |l, env| standard_moment(l, 3, env), env));
    r.function("Kurtosis", "kurtosis(list), kurtosis(distribution): 3 for a normal distribution", |env, args| describe(args, 3, |l, env| standard_moment(l, 4, env), env));
    r.function("Entropy", "entropy(list), entropy(distribution): in natural units", |env, args| describe(args, 4, |l, env| entropy(l, env).map(Some), env));
    r.function("Median", "median(list), median(distribution)", |env, args| {
        let [e] = args else { return Ok(None) };
        if let Some(d) = Distribution::read(e)? {
            return quantile_of(&d, &Expr::ratio(1, 2), env);
        }
        match values(e) {
            Some(list) => median(list, env),
            None => Ok(None),
        }
    });
    r.function("Quantile", "quantile(list, q), quantile(distribution, q), quantile(list, q, [[a, b], [c, d]])", |env, args| quantile(args, env));
    r.function("Covariance", "covariance(x, y), covariance(m): of two lists, or of the columns of a matrix", |env, args| on_pairs(args, covariance, env));
    r.function("Correlation", "correlation(x, y), correlation(m): from -1 to 1", |env, args| on_pairs(args, correlation, env));
    r.function("HistogramList", "histogram_list(data, n), histogram_list(data, [width]), histogram_list(data, [from, to, width]): [edges, counts]", |env, args| histogram(args, env));
    r.function("SeedRandom", "seed_random(seed): starts the random numbers that belong to a seed", |env, args| seed(args, env));
    r.function("RandomReal", "random_real(), random_real([a, b]), random_real([a, b], n), random_real([a, b], [m, n])", |env, args| random_real(args, env));
    r.function("RandomInteger", "random_integer(), random_integer([a, b]), random_integer([a, b], n): both ends included", |env, args| random_integer(args, env));
    r.function("RandomVariate", "random_variate(distribution), random_variate(distribution, n)", |env, args| {
        let (d, dims) = match args {
            [d] => (d, None),
            [d, n] => (d, Some(n)),
            _ => return Ok(None),
        };
        let Some(Distribution { family, numbers: Some(p), .. }) = Distribution::read(d)? else { return Ok(None) };
        let shape = shape_of(dims, env)?;
        if family.discrete { drawn_whole(shape, env, |r| (family.draw)(r, &p) as i64) } else { drawn(shape, env, |r| (family.draw)(r, &p)) }.map(Some)
    });
    r.with("GammaRegularized", Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION), "gamma_regularized(a, x): the share of a gamma distribution of shape a above x", |_, args| {
        let [_, x] = args else { return Ok(None) };
        if x.is_zero() {
            return Ok(Some(Expr::one()));
        }
        Ok(evaluated(args).map(|v| Expr::Real(incomplete_gamma(v[0], v[1]).1)))
    });
    r.with("BetaRegularized", Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION), "beta_regularized(x, a, b): the share of a beta distribution below x", |_, args| {
        let [x, _, _] = args else { return Ok(None) };
        if matches!(x, Expr::Int(_)) && (x.is_zero() || x.is_one()) {
            return Ok(Some(x.clone()));
        }
        Ok(evaluated(args).map(|v| Expr::Real(incomplete_beta(v[0], 1.0 - v[0], v[1], v[2]).0)))
    });
}

/// The arguments as doubles, when all are numbers and one is a double.
fn evaluated(args: &[Expr]) -> Option<Vec<f64>> {
    args.iter().any(|a| matches!(a, Expr::Real(_))).then(|| args.iter().map(to_real).collect())?
}
