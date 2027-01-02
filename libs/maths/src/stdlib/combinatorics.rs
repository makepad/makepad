//! Combinatorics over integers of any size: number sequences, partitions, and the lists of subsets, permutations and tuples.

use super::special::{digamma, inexact, real, small_int, EULER_GAMMA};
use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::functions::bad;
use crate::expr::numeric::NumericFn;
use crate::expr::{Attributes, Env, Expr, Registry};
use crate::num::{BigInt, BigRat, Cx};
use std::f64::consts::PI;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: NUMERIC, derivatives: &[("HarmonicNumber", harmonic_slope)], partials: &[] };

static NUMERIC: &[NumericFn] = &[
    NumericFn { name: "HarmonicNumber", arity: 1, real: |x| real(harmonic_at(Cx::real(x[0]))), complex: Some(|z| harmonic_at(z[0])), interval: None },
    NumericFn { name: "Fibonacci", arity: 1, real: |x| real(fibonacci_at(Cx::real(x[0]), 5f64.sqrt(), -1.0)), complex: Some(|z| fibonacci_at(z[0], 5f64.sqrt(), -1.0)), interval: None },
    NumericFn { name: "LucasL", arity: 1, real: |x| real(fibonacci_at(Cx::real(x[0]), 1.0, 1.0)), complex: Some(|z| fibonacci_at(z[0], 1.0, 1.0)), interval: None },
];

fn harmonic_at(z: Cx) -> Cx {
    digamma(z + Cx::real(1.0)) + Cx::real(EULER_GAMMA)
}

/// `zeta(2) - H(x, 2)`, the slope of the harmonic numbers.
fn harmonic_slope(x: &Expr) -> Result<Expr> {
    Ok(Expr::call("PolyGamma", [Expr::one(), crate::expr::arith::plus([x.clone(), Expr::one()])?]))
}

/// `(phi^z + sign cos(pi z) phi^-z) / scale`: Binet's formula between the whole numbers.
fn fibonacci_at(z: Cx, scale: f64, sign: f64) -> Cx {
    let log = 1.618_033_988_749_895f64.ln();
    let up = z.scale(log).exp();
    (up + z.scale(PI).cos().scale(sign) / up).scale(1.0 / scale)
}

fn whole(n: u64) -> BigInt {
    BigInt::from_u64(n)
}

pub(super) fn factorial(n: u64) -> BigInt {
    // Factors of like size meet: halves of the range, multiplied.
    fn range(a: u64, b: u64) -> BigInt {
        if b - a <= 8 {
            return (a..b).fold(BigInt::one(), |p, k| p * whole(k));
        }
        let middle = a + (b - a) / 2;
        range(a, middle) * range(middle, b)
    }
    range(1, n + 1)
}

/// `1 + 1/2^r + ... + 1/n^r`
pub(super) fn harmonic(n: u64, r: u32) -> BigRat {
    fn range(a: u64, b: u64, r: u32) -> (BigInt, BigInt) {
        if b - a == 1 {
            return (BigInt::one(), whole(a).pow(r));
        }
        let middle = a + (b - a) / 2;
        let ((p, q), (s, t)) = (range(a, middle, r), range(middle, b, r));
        (p * &t + s * &q, q * t)
    }
    if n == 0 {
        return BigRat::zero();
    }
    let (p, q) = range(1, n + 1, r);
    BigRat::new(p, q).unwrap_or_default()
}

/// The numbers `T(1..=n)` with `tan x = sum T(k) x^(2k-1)/(2k-1)!`, by additions and small products only.
fn tangent_numbers(n: usize) -> Vec<BigInt> {
    let mut t = vec![BigInt::one(); n + 1];
    for k in 2..=n {
        t[k] = &t[k - 1] * whole(k as u64 - 1);
    }
    for k in 2..=n {
        for j in k..=n {
            t[j] = &t[j - 1] * whole((j - k) as u64) + &t[j] * whole((j - k + 2) as u64);
        }
    }
    t
}

/// `B(0)..=B(n)`, with `B(1) = -1/2`.
pub(super) fn bernoullis(n: u64) -> Vec<BigRat> {
    let tangents = tangent_numbers(n as usize / 2);
    (0..=n as usize)
        .map(|k| match k {
            0 => BigRat::one(),
            1 => BigRat::from_ratio(-1, 2).unwrap_or_default(),
            _ if k % 2 == 1 => BigRat::zero(),
            _ => {
                // B(2m) = (-1)^(m-1) 2m T(m) / (4^m (4^m - 1))
                let power = BigInt::one() << k;
                let top = &tangents[k / 2] * whole(k as u64);
                BigRat::new(if k % 4 == 0 { -top } else { top }, &power * (&power - BigInt::one())).unwrap_or_default()
            }
        })
        .collect()
}

pub(super) fn bernoulli(n: u64) -> BigRat {
    bernoullis(n).pop().unwrap_or_default()
}

/// The `n`-th Euler number.
fn euler_number(n: usize) -> BigInt {
    if n % 2 == 1 {
        return BigInt::zero();
    }
    let m = n / 2;
    let mut s = vec![BigInt::one(); m + 1];
    for k in 1..=m {
        s[k] = &s[k - 1] * whole(k as u64);
    }
    for k in 1..=m {
        for j in k + 1..=m {
            s[j] = &s[j - 1] * whole((j - k) as u64) + &s[j] * whole((j - k + 1) as u64);
        }
    }
    let size = s.pop().unwrap_or_default();
    if m % 2 == 1 { -size } else { size }
}

/// `F(n)` and `F(n + 1)`, by doubling.
fn fibonacci_pair(n: u64) -> (BigInt, BigInt) {
    (0..64 - n.leading_zeros()).rev().fold((BigInt::zero(), BigInt::one()), |(a, b), i| {
        let twice = &a * ((&b << 1) - &a);
        let next = &a * &a + &b * &b;
        if n >> i & 1 == 1 { (next.clone(), twice + next) } else { (twice, next) }
    })
}

/// A whole number from 0 that an algorithm takes `cost(n)` fuel for.
fn sized(env: &mut Env, e: &Expr, cost: impl Fn(u64) -> u64) -> Result<Option<u64>> {
    let Expr::Int(n) = e else { return Ok(None) };
    if n.is_negative() {
        return Err(MathsError::Domain(format!("{n} is below 0")));
    }
    let n = n.to_u64().ok_or(MathsError::OutOfFuel)?;
    env.charge(cost(n).saturating_add(1))?;
    Ok(Some(n))
}

fn product(factors: &[u64]) -> u64 {
    factors.iter().fold(1, |p, f| p.saturating_mul(*f))
}

fn fibonacci(env: &mut Env, n: &Expr, lucas: bool) -> Outcome {
    let Expr::Int(n) = n else { return Ok(None) };
    let size = n.abs().to_u64().ok_or(MathsError::OutOfFuel)?;
    // 0.7 bits for each step, and one full multiplication of that length.
    env.charge(product(&[size / 46 + 1, size / 46 + 1]) / 4 + 1)?;
    let (a, b) = fibonacci_pair(size);
    let value = if lucas { (b << 1) - a } else { a };
    // F(-n) = (-1)^(n+1) F(n), L(-n) = (-1)^n L(n)
    Ok(Some(Expr::Int(if n.is_negative() && n.is_even() != lucas { -value } else { value })))
}

/// Euler's recurrence over the pentagonal numbers.
fn partitions_p(env: &mut Env, n: &Expr) -> Outcome {
    let Expr::Int(n) = n else { return Ok(None) };
    if n.is_negative() {
        return Ok(Some(Expr::zero()));
    }
    let n = n.to_u64().and_then(|n| usize::try_from(n).ok()).ok_or(MathsError::OutOfFuel)?;
    let mut p = vec![BigInt::one()];
    for m in 1..=n {
        let root = m.isqrt() as u64 + 1;
        env.charge(root * (4 + root / 8))?;
        let mut sum = BigInt::zero();
        for k in 1.. {
            let first = k * (3 * k - 1) / 2;
            if first > m {
                break;
            }
            let mut pair = p[m - first].clone();
            if first + k <= m {
                pair = pair + &p[m - first - k];
            }
            sum = if k % 2 == 1 { sum + pair } else { sum - pair };
        }
        p.push(sum);
    }
    Ok(p.pop().map(Expr::Int))
}

/// The entry `k` of row `n` in a triangle where each entry is the one before it in the row above plus `weight(row, column)`
/// times the one above.
fn triangle(env: &mut Env, n: &Expr, k: &Expr, weight: fn(u64, u64) -> BigInt) -> Outcome {
    let (Some(n), Some(k)) = (sized(env, n, |_| 1)?, sized(env, k, |_| 1)?) else { return Ok(None) };
    if k > n {
        return Ok(Some(Expr::zero()));
    }
    env.charge(product(&[n, k + 1, n / 16 + 4]) / 4)?;
    // Only the band of entries that lead to (n, k).
    let mut row = vec![BigInt::zero(); k as usize + 1];
    row[0] = BigInt::one();
    for m in 1..=n {
        for j in (1..=k.min(m) as usize).rev() {
            row[j] = &row[j - 1] + weight(m - 1, j as u64) * &row[j];
        }
        row[0] = weight(m - 1, 0) * &row[0];
    }
    Ok(row.pop().map(Expr::Int))
}

fn bell(env: &mut Env, n: &Expr) -> Outcome {
    let Some(n) = sized(env, n, |n| product(&[n, n, n / 16 + 4]) / 8)? else { return Ok(None) };
    let mut row = vec![BigInt::one()];
    for _ in 1..=n {
        let mut next = vec![row[row.len() - 1].clone()];
        for x in &row {
            next.push(&next[next.len() - 1] + x);
        }
        row = next;
    }
    Ok(Some(Expr::Int(row.swap_remove(0))))
}

/// How many elements a specification allows: `n` is up to n, `[n]` exactly n, `[a, b]` from a to b.
fn sizes(spec: Option<&Expr>, all: usize) -> Result<std::ops::RangeInclusive<usize>> {
    let count = |e: &Expr| match (e.is_sym("Infinity") || e.is_sym("All"), e.as_i64().and_then(|n| usize::try_from(n).ok())) {
        (true, _) => Ok(all),
        (_, Some(n)) => Ok(n.min(all + 1)),
        _ => bad(format!("{e} is not a number of elements")),
    };
    let Some(spec) = spec else { return Ok(0..=all) };
    Ok(match spec.items().as_deref() {
        None => 0..=count(spec)?.min(all),
        Some([n]) => count(n)?..=count(n)?.min(all),
        Some([a, b]) => count(a)?..=count(b)?.min(all),
        _ => return bad(format!("{spec} is not a number of elements")),
    })
}

fn elements(e: &Expr) -> Result<Vec<Expr>> {
    e.items().map_or_else(|| bad(format!("{e} is not a list")), |i| Ok(i.into_owned()))
}

/// Fuel for keeping one list of `n` elements.
fn keep_cost(n: usize) -> u64 {
    8 + 4 * n as u64
}

/// The subsets, the smaller first and each size in the order of the list.
fn subsets(env: &mut Env, list: &Expr, spec: Option<&Expr>) -> Outcome {
    let items = elements(list)?;
    let mut out = Vec::new();
    for size in sizes(spec, items.len())? {
        let mut chosen: Vec<usize> = (0..size).collect();
        loop {
            env.charge(keep_cost(size))?;
            out.push(Expr::list(chosen.iter().map(|&i| items[i].clone()).collect::<Vec<_>>()));
            // The last position that can still move on.
            let Some(at) = (0..size).rev().find(|&i| chosen[i] < items.len() - size + i) else { break };
            chosen[at] += 1;
            for i in at + 1..size {
                chosen[i] = chosen[i - 1] + 1;
            }
        }
    }
    Ok(Some(Expr::list(out)))
}

/// The different orders of the elements; equal elements do not count twice.
fn permutations(env: &mut Env, list: &Expr, spec: Option<&Expr>) -> Outcome {
    let items = elements(list)?;
    let sizes = if spec.is_none() { items.len()..=items.len() } else { sizes(spec, items.len())? };
    let mut kinds: Vec<(Expr, usize)> = Vec::new();
    let mut index = std::collections::HashMap::new();
    for x in items {
        let at = *index.entry(x.clone()).or_insert(kinds.len());
        match kinds.get_mut(at) {
            Some(k) => k.1 += 1,
            None => kinds.push((x, 1)),
        }
    }
    let mut out = Vec::new();
    for size in sizes {
        // The kinds chosen so far, and the first kind to try at the next place.
        let (mut chosen, mut from): (Vec<usize>, usize) = (Vec::new(), 0);
        loop {
            env.charge(1)?;
            let next = if chosen.len() < size { (from..kinds.len()).find(|&k| kinds[k].1 > 0) } else { None };
            if chosen.len() == size {
                env.charge(keep_cost(size))?;
                out.push(Expr::list(chosen.iter().map(|&k| kinds[k].0.clone()).collect::<Vec<_>>()));
            }
            match next {
                Some(k) => {
                    kinds[k].1 -= 1;
                    chosen.push(k);
                    from = 0;
                }
                None => {
                    let Some(k) = chosen.pop() else { break };
                    kinds[k].1 += 1;
                    from = k + 1;
                }
            }
        }
    }
    Ok(Some(Expr::list(out)))
}

/// One element of each list, the last fastest.
fn tuples(env: &mut Env, lists: &[Vec<Expr>]) -> Outcome {
    if lists.iter().any(Vec::is_empty) {
        return Ok(Some(Expr::list([])));
    }
    let mut at = vec![0; lists.len()];
    let mut out = Vec::new();
    loop {
        env.charge(keep_cost(lists.len()))?;
        out.push(Expr::list(at.iter().zip(lists).map(|(&i, l)| l[i].clone()).collect::<Vec<_>>()));
        let Some(place) = (0..lists.len()).rev().find(|&i| at[i] + 1 < lists[i].len()) else { break };
        at[place] += 1;
        at[place + 1..].fill(0);
    }
    Ok(Some(Expr::list(out)))
}

/// The partitions of `n` into parts, the largest first, with a number of parts in the range.
fn integer_partitions(env: &mut Env, n: u64, parts: std::ops::RangeInclusive<usize>) -> Outcome {
    let (least, most) = (*parts.start() as u64, *parts.end() as u64);
    let mut out = Vec::new();
    if n == 0 {
        return Ok(Some(Expr::list(if least == 0 { vec![Expr::list([])] } else { vec![] })));
    }
    if least > n || most == 0 || least > most {
        return Ok(Some(Expr::list(out)));
    }
    let mut chosen: Vec<u64> = Vec::new();
    let mut rest = n;
    loop {
        // The largest parts that fit, leaving a 1 for each part still owed.
        while rest > 0 {
            let owed = least.saturating_sub(chosen.len() as u64 + 1);
            let p = chosen.last().copied().unwrap_or(n).min(rest - owed);
            chosen.push(p);
            rest -= p;
        }
        env.charge(keep_cost(chosen.len()))?;
        out.push(Expr::list(chosen.iter().map(|&p| Expr::int(p as i64)).collect::<Vec<_>>()));
        // The last part that can shrink while the places after it still hold the rest.
        loop {
            env.charge(1)?;
            let Some(p) = chosen.pop() else { return Ok(Some(Expr::list(out))) };
            rest += p;
            let places = most - chosen.len() as u64;
            if p > 1 && (p - 1).saturating_mul(places) >= rest {
                chosen.push(p - 1);
                rest -= p - 1;
                break;
            }
        }
    }
}

const NUMBERS: Attributes = Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION);

fn register(r: &mut Registry) {
    r.with("Fibonacci", NUMBERS, "fibonacci(n): 0, 1, 1, 2, 3, 5, ...", |env, args| match (inexact(NUMERIC, "Fibonacci", args)?, args) {
        (None, [n]) => fibonacci(env, n, false),
        (found, _) => Ok(found),
    });
    r.with("LucasL", NUMBERS, "lucas_l(n): 2, 1, 3, 4, 7, 11, ...", |env, args| match (inexact(NUMERIC, "LucasL", args)?, args) {
        (None, [n]) => fibonacci(env, n, true),
        (found, _) => Ok(found),
    });
    r.with("HarmonicNumber", NUMBERS, "harmonic_number(n): 1 + 1/2 + ... + 1/n; harmonic_number(n, r): with the r-th powers", |env, args| {
        if let Some(value) = inexact(NUMERIC, "HarmonicNumber", args)? {
            return Ok(Some(value));
        }
        let (n, r) = match args {
            [n] => (n, 1),
            [n, r] => match small_int(r).and_then(|r| u32::try_from(r).ok()) {
                Some(r) => (n, r),
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        if matches!(n, Expr::Int(n) if n.is_negative()) && r > 0 {
            return Ok(Some(super::special::complex_infinity()));
        }
        // About 1.44 n r bits, reduced once.
        let Some(n) = sized(env, n, |n| product(&[n, n, u64::from(r), u64::from(r)]) / 128 + n)? else { return Ok(None) };
        Ok(Some(Expr::rat(harmonic(n, r))))
    });
    r.with("PartitionsP", Attributes::LISTABLE, "partitions_p(n): the number of ways to write n as a sum", |env, args| match args {
        [n] => partitions_p(env, n),
        _ => Ok(None),
    });
    r.with("StirlingS1", Attributes::LISTABLE, "stirling_s1(n, k): the coefficient of x**k in x*(x - 1)*...*(x - n + 1)", |env, args| match args {
        [n, k] => triangle(env, n, k, |row, _| -whole(row)),
        _ => Ok(None),
    });
    r.with("StirlingS2", Attributes::LISTABLE, "stirling_s2(n, k): the ways to split n things into k groups", |env, args| match args {
        [n, k] => triangle(env, n, k, |_, column| whole(column)),
        _ => Ok(None),
    });
    r.with("BellB", Attributes::LISTABLE, "bell_b(n): the ways to split n things into groups", |env, args| match args {
        [n] => bell(env, n),
        _ => Ok(None),
    });
    r.with("CatalanNumber", Attributes::LISTABLE, "catalan_number(n): binomial(2*n, n)/(n + 1)", |env, args| {
        let [n] = args else { return Ok(None) };
        let Some(n) = sized(env, n, |n| product(&[n, n]) / 64)? else { return Ok(None) };
        let value = (0..n).fold(BigInt::one(), |v, k| v * whole(2 * (2 * k + 1)) / whole(k + 2));
        Ok(Some(Expr::Int(value)))
    });
    r.with("BernoulliB", Attributes::LISTABLE, "bernoulli_b(n): the Bernoulli number; bernoulli_b(n, x): the Bernoulli polynomial", |env, args| match args {
        [n, more @ ..] if more.len() <= 1 => {
            let Some(n) = sized(env, n, |n| product(&[n, n, n / 64 + 4]) / 8)? else { return Ok(None) };
            match more {
                [x] => super::special::bernoulli_polynomial(n, x).map(Some),
                _ => Ok(Some(Expr::rat(bernoulli(n)))),
            }
        }
        _ => Ok(None),
    });
    r.with("EulerE", Attributes::LISTABLE, "euler_e(n): the Euler number", |env, args| {
        let [n] = args else { return Ok(None) };
        let Some(n) = sized(env, n, |n| product(&[n, n, n / 64 + 4]) / 8)? else { return Ok(None) };
        Ok(Some(Expr::Int(euler_number(n as usize))))
    });
    r.function("Subsets", "subsets(list): every subset; subsets(list, k): those of at most k elements, [k]: of exactly k", |env, args| match args {
        [list, spec @ ..] => subsets(env, list, spec.first()),
        _ => Ok(None),
    });
    r.function("Permutations", "permutations(list): every order; permutations(list, k): of at most k elements, [k]: of exactly k", |env, args| match args {
        [list, spec @ ..] => permutations(env, list, spec.first()),
        _ => Ok(None),
    });
    r.function("Tuples", "tuples(list, n): every row of n elements; tuples([list, ...]): one element of each", |env, args| match args {
        [list, n] => match n.as_i64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) => {
                env.charge(n as u64)?;
                tuples(env, &vec![elements(list)?; n])
            }
            None => Ok(None),
        },
        [lists] => tuples(env, &elements(lists)?.iter().map(elements).collect::<Result<Vec<_>>>()?),
        _ => Ok(None),
    });
    r.function("IntegerPartitions", "integer_partitions(n): the ways to write n as a sum; integer_partitions(n, k): with at most k parts, [k]: with exactly k", |env, args| {
        let Some(Expr::Int(n)) = args.first() else { return Ok(None) };
        if n.is_negative() {
            return Ok(Some(Expr::list([])));
        }
        let n = n.to_u64().ok_or(MathsError::OutOfFuel)?;
        integer_partitions(env, n, sizes(args.get(1), n as usize)?)
    });
}
