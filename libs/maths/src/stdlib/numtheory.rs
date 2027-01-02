//! Number theory over integers of any size: primes, factors, arithmetic functions, congruences, digits, continued
//! fractions and Ulam's spiral.

use super::special::log_integral;
use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::arith::{plus, power, sqrt, times};
use crate::expr::functions::bad;
use crate::expr::numeric::NumericFn;
use crate::expr::{Attributes, Env, Expr, Registry};
use crate::num::rat::int_root;
use crate::num::{BigInt, BigRat, Cx, Interval};
use std::collections::HashMap;
use std::sync::OnceLock;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module {
    register,
    numeric: &[NumericFn { name: "PrimePi", arity: 1, real: |x| plotted_prime_pi(x[0]), complex: None, interval: Some(|x| Interval::new(plotted_prime_pi(x[0].lo()), plotted_prime_pi(x[0].hi()))) }],
    derivatives: &[],
    partials: &[],
};

fn big(n: i64) -> BigInt {
    BigInt::from_i64(n)
}

fn is_unit(n: &BigInt) -> bool {
    n.to_i64() == Some(1)
}

fn as_int(e: &Expr) -> Option<&BigInt> {
    if let Expr::Int(n) = e { Some(n) } else { None }
}

// ---------------------------------------------------------------------------------------------------------------------
// Sieves and counting

/// The primes up to `limit`.
fn sieve(limit: usize) -> Vec<u32> {
    // Odd numbers only: entry i stands for 2i + 1.
    let mut composite = vec![false; limit / 2 + 1];
    let mut i = 1;
    while (2 * i + 1) * (2 * i + 1) <= limit {
        if !composite[i] {
            let p = 2 * i + 1;
            (p * p / 2..composite.len()).step_by(p).for_each(|k| composite[k] = true);
        }
        i += 1;
    }
    let odd = (1..composite.len()).filter(|&i| !composite[i] && 2 * i < limit).map(|i| (2 * i + 1) as u32);
    (limit >= 2).then_some(2).into_iter().chain(odd).collect()
}

pub(super) const TABLE_LIMIT: u64 = 1 << 20;

/// The primes below [`TABLE_LIMIT`], sieved at the first use.
pub(super) fn table() -> &'static [u32] {
    static TABLE: OnceLock<Vec<u32>> = OnceLock::new();
    TABLE.get_or_init(|| sieve(TABLE_LIMIT as usize))
}

/// The primes in `lo..hi`, by a sieve over that stretch alone.
pub(super) fn primes_between(lo: u64, hi: u64) -> Vec<u64> {
    let lo = lo.max(2);
    if hi <= lo {
        return Vec::new();
    }
    let root = (hi - 1).isqrt();
    let own;
    let base = if root < TABLE_LIMIT {
        table()
    } else {
        own = sieve(root as usize);
        &own
    };
    let mut composite = vec![false; (hi - lo) as usize];
    for p in base.iter().map(|&p| u64::from(p)).take_while(|p| *p <= root) {
        let first = (p * p).max(lo.div_ceil(p) * p);
        let mut k = first - lo;
        while k < hi - lo {
            composite[k as usize] = true;
            k += p;
        }
    }
    (lo..hi).filter(|n| !composite[(n - lo) as usize]).collect()
}

/// The primes up to `x`: Legendre's count over the values `x / i`, in about `x^(3/4)` steps.
fn prime_count(x: u64) -> u64 {
    if x < TABLE_LIMIT {
        return table().partition_point(|&p| u64::from(p) <= x) as u64;
    }
    let r = x.isqrt() as usize;
    // Numbers up to v, or up to x/i, that no prime so far divides (and the primes themselves).
    let mut small: Vec<u64> = (0..=r as u64).map(|v| v.saturating_sub(1)).collect();
    let mut large: Vec<u64> = (0..=r as u64).map(|i| if i == 0 { 0 } else { x / i - 1 }).collect();
    for p in 2..=r {
        if small[p] == small[p - 1] {
            continue;
        }
        let (below, square) = (small[p - 1], (p * p) as u64);
        if square > x {
            break;
        }
        for i in 1..=r.min((x / square) as usize) {
            let rest = if i * p <= r { large[i * p] } else { small[(x / (i * p) as u64) as usize] };
            large[i] -= rest - below;
        }
        for v in (p * p..=r).rev() {
            small[v] -= small[v / p] - below;
        }
    }
    large[1]
}

/// The fuel [`prime_count`] takes.
fn count_cost(x: u64) -> u64 {
    if x < TABLE_LIMIT { 1 } else { (x as f64).powf(0.75) as u64 / 4 }
}

/// `PrimePi` for a sample of a curve, which has no fuel: NaN where one count would take a noticeable time.
fn plotted_prime_pi(x: f64) -> f64 {
    if x < 2.0 {
        0.0
    } else if x <= 1e10 {
        prime_count(x as u64) as f64
    } else {
        f64::NAN
    }
}

fn prime_pi(env: &mut Env, x: &BigInt) -> Result<u64> {
    if !x.is_positive() {
        return Ok(0);
    }
    let x = x.to_u64().ok_or(MathsError::OutOfFuel)?;
    env.charge(count_cost(x))?;
    Ok(prime_count(x))
}

/// The `n`-th prime.
fn nth_prime(env: &mut Env, n: u64) -> Result<u64> {
    if let Some(&p) = table().get(n as usize - 1) {
        return Ok(u64::from(p));
    }
    // li(x) = n lands near the prime; the exact count there says how far to go on.
    let target = n as f64;
    let mut x = target * target.ln();
    for _ in 0..50 {
        let step = (log_integral(Cx::real(x)).re - target) * x.ln();
        x -= step;
        if step.abs() < 1.0 {
            break;
        }
    }
    if x.is_nan() || x > 1e18 {
        return Err(MathsError::OutOfFuel);
    }
    let start = x as u64;
    env.charge(count_cost(start))?;
    let mut count = prime_count(start);
    let stretch = 1u64 << 18;
    let mut edge = start + 1;
    while count < n {
        env.charge(stretch)?;
        let found = primes_between(edge, edge + stretch);
        if let Some(&p) = found.get((n - count - 1) as usize) {
            return Ok(p);
        }
        count += found.len() as u64;
        edge += stretch;
    }
    // At least n primes lie below the edge.
    loop {
        env.charge(stretch)?;
        let from = edge.saturating_sub(stretch);
        let found = primes_between(from, edge);
        let before = count - found.len() as u64;
        if n > before {
            return Ok(found[(n - before - 1) as usize]);
        }
        (count, edge) = (before, from);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Primality and factors

/// The integers modulo `n`, as far as Pollard's method and the primality tests need them.
trait Ring {
    type El: Clone + PartialEq;
    fn of(&self, x: u64) -> Self::El;
    fn mul(&self, a: &Self::El, b: &Self::El) -> Self::El;
    fn add(&self, a: &Self::El, b: &Self::El) -> Self::El;
    fn sub(&self, a: &Self::El, b: &Self::El) -> Self::El;
    /// The greatest common divisor with the modulus.
    fn gcd(&self, a: &Self::El) -> BigInt;
    /// Fuel for one multiplication.
    fn cost(&self) -> u64;
}

/// An odd modulus below `2^127`, in Montgomery's form: no division.
struct Montgomery {
    n: u128,
    /// `-1/n` modulo `2^128`.
    inverse: u128,
    /// `2^128` and `2^256` modulo `n`.
    one: u128,
    square: u128,
}

fn wide_mul(a: u128, b: u128) -> (u128, u128) {
    const LOW: u128 = u64::MAX as u128;
    let (a1, a0, b1, b0) = (a >> 64, a & LOW, b >> 64, b & LOW);
    let (low, m1, m2) = (a0 * b0, a1 * b0, a0 * b1);
    let middle = (low >> 64) + (m1 & LOW) + (m2 & LOW);
    (a1 * b1 + (m1 >> 64) + (m2 >> 64) + (middle >> 64), low & LOW | middle << 64)
}

impl Montgomery {
    fn new(n: &BigInt) -> Option<Self> {
        let n = n.to_u128().filter(|n| n % 2 == 1 && *n > 1 && n >> 127 == 0)?;
        // Newton doubles the correct bits, 3 at the start.
        let inverse = (0..6).fold(n, |x, _| x.wrapping_mul(2u128.wrapping_sub(n.wrapping_mul(x))));
        let one = (u128::MAX % n + 1) % n;
        let square = (0..128).fold(one, |x, _| if 2 * x >= n { 2 * x - n } else { 2 * x });
        Some(Montgomery { n, inverse: inverse.wrapping_neg(), one, square })
    }

    fn product(&self, a: u128, b: u128) -> u128 {
        let (high, low) = wide_mul(a, b);
        let (carried, _) = wide_mul(low.wrapping_mul(self.inverse), self.n);
        let r = high + carried + u128::from(low != 0);
        if r >= self.n { r - self.n } else { r }
    }

    fn pow(&self, base: u128, e: u128) -> u128 {
        (0..128 - e.leading_zeros()).rev().fold(self.one, |acc, i| {
            let acc = self.product(acc, acc);
            if e >> i & 1 == 1 { self.product(acc, base) } else { acc }
        })
    }
}

impl Ring for Montgomery {
    type El = u128;
    fn of(&self, x: u64) -> u128 {
        self.product(u128::from(x) % self.n, self.square)
    }
    fn mul(&self, a: &u128, b: &u128) -> u128 {
        self.product(*a, *b)
    }
    fn add(&self, a: &u128, b: &u128) -> u128 {
        let r = a + b;
        if r >= self.n { r - self.n } else { r }
    }
    fn sub(&self, a: &u128, b: &u128) -> u128 {
        if a >= b { a - b } else { a + self.n - b }
    }
    fn gcd(&self, a: &u128) -> BigInt {
        BigInt::from_u128(*a).gcd(&BigInt::from_u128(self.n))
    }
    fn cost(&self) -> u64 {
        4
    }
}

/// Any modulus.
struct Residues(BigInt);

impl Ring for Residues {
    type El = BigInt;
    fn of(&self, x: u64) -> BigInt {
        BigInt::from_u64(x) % &self.0
    }
    fn mul(&self, a: &BigInt, b: &BigInt) -> BigInt {
        a * b % &self.0
    }
    fn add(&self, a: &BigInt, b: &BigInt) -> BigInt {
        let r = a + b;
        if r >= self.0 { r - &self.0 } else { r }
    }
    fn sub(&self, a: &BigInt, b: &BigInt) -> BigInt {
        if a >= b { a - b } else { a + &self.0 - b }
    }
    fn gcd(&self, a: &BigInt) -> BigInt {
        a.gcd(&self.0)
    }
    fn cost(&self) -> u64 {
        let limbs = self.0.bit_len() as u64 / 32 + 1;
        16 + limbs * limbs
    }
}

/// The bases that decide every number below [`DECIDED`] (Sorenson and Webster, 2015).
const BASES: [u64; 13] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41];
const DECIDED: u128 = 3_317_044_064_679_887_385_961_981;

/// Whether `n` is prime: proved below 3.3e24, beyond it by the Miller-Rabin test to 13 bases and a strong Lucas test, which
/// no composite number is known to pass.
fn is_prime(env: &mut Env, n: &BigInt) -> Result<bool> {
    env.charge(1)?;
    if let Some(small) = n.to_u64().filter(|n| *n < TABLE_LIMIT) {
        return Ok(table().binary_search(&(small as u32)).is_ok());
    }
    if !n.is_positive() || n.is_even() || BASES.iter().skip(1).any(|p| (n % BigInt::from_u64(*p)).is_zero()) {
        return Ok(false);
    }
    let limbs = n.bit_len() as u64 / 32 + 1;
    env.charge(13 * limbs * limbs * n.bit_len() as u64 / 64)?;
    let less_one = n - BigInt::one();
    let twos = less_one.trailing_zeros();
    if let Some(m) = Montgomery::new(n) {
        let odd = (m.n - 1) >> twos;
        let minus_one = m.n - m.one;
        let passes = |base: &u64| {
            let mut x = m.pow(m.of(*base), odd);
            if x == m.one || x == minus_one {
                return true;
            }
            (1..twos).any(|_| {
                x = m.product(x, x);
                x == minus_one
            })
        };
        return Ok(BASES.iter().all(passes) && (m.n < DECIDED || lucas(n)));
    }
    let odd = &less_one >> twos;
    for base in BASES {
        env.charge(limbs * limbs)?;
        let Some(mut x) = BigInt::from_u64(base).mod_pow(&odd, n) else { return Ok(false) };
        if is_unit(&x) || x == less_one {
            continue;
        }
        let mut passed = false;
        for _ in 1..twos {
            x = &x * &x % n;
            if x == less_one {
                passed = true;
                break;
            }
        }
        if !passed {
            return Ok(false);
        }
    }
    Ok(lucas(n))
}

/// The strong Lucas test with Selfridge's parameters, for an odd `n` without small factors.
fn lucas(n: &BigInt) -> bool {
    let mut d = 5i64;
    loop {
        match jacobi(&big(d), n) {
            -1 => break,
            0 if big(d.abs()) != *n => return false,
            _ => {}
        }
        d = if d > 0 { -d - 2 } else { -d + 2 };
        // A square has no such d.
        if d == 21 && n.isqrt().is_some_and(|r| &r * &r == *n) {
            return false;
        }
    }
    let modulo = |x: BigInt| x.rem_euclid(n);
    // Halves modulo the odd n.
    let half = |x: BigInt| {
        let x = modulo(x);
        if x.is_even() { x >> 1 } else { (x + n) >> 1 }
    };
    let (d, q) = (big(d), big((1 - d) / 4));
    let next = n + BigInt::one();
    let twos = next.trailing_zeros();
    let odd = &next >> twos;
    let (mut u, mut v, mut qk) = (BigInt::one(), BigInt::one(), modulo(q.clone()));
    for i in (0..odd.bit_len() - 1).rev() {
        u = modulo(&u * &v);
        v = modulo(&v * &v - (&qk << 1));
        qk = modulo(&qk * &qk);
        if !(&odd >> i).is_even() {
            (u, v) = (half(&u + &v), half(&d * &u + &v));
            qk = modulo(&qk * &q);
        }
    }
    if u.is_zero() || v.is_zero() {
        return true;
    }
    (1..twos).any(|_| {
        v = modulo(&v * &v - (&qk << 1));
        qk = modulo(&qk * &qk);
        v.is_zero()
    })
}

/// The Jacobi symbol for an odd positive `m`.
fn jacobi(n: &BigInt, m: &BigInt) -> i64 {
    let (mut a, mut m, mut sign) = (n.rem_euclid(m), m.clone(), 1);
    let low = |x: &BigInt| x.magnitude().first().copied().unwrap_or(0);
    while !a.is_zero() {
        let twos = a.trailing_zeros();
        a = a >> twos;
        if twos % 2 == 1 && matches!(low(&m) % 8, 3 | 5) {
            sign = -sign;
        }
        if low(&a) % 4 == 3 && low(&m) % 4 == 3 {
            sign = -sign;
        }
        (a, m) = (&m % &a, a);
    }
    if is_unit(&m) { sign } else { 0 }
}

/// A proper divisor of a composite number, by Brent's form of Pollard's method.
fn divisor<R: Ring>(env: &mut Env, ring: &R, n: &BigInt) -> Result<BigInt> {
    const BATCH: u64 = 128;
    for c in 1.. {
        let c = ring.of(c);
        let next = |x: &R::El| ring.add(&ring.mul(x, x), &c);
        let mut y = ring.of(2);
        let mut q = ring.of(1);
        let mut run = 1u64;
        let (mut from, mut before) = (y.clone(), y.clone());
        let mut g = BigInt::one();
        while is_unit(&g) {
            from = y.clone();
            env.charge(run * ring.cost())?;
            for _ in 0..run {
                y = next(&y);
            }
            let mut done = 0;
            while done < run && is_unit(&g) {
                before = y.clone();
                let batch = BATCH.min(run - done);
                env.charge(2 * batch * ring.cost() + 64)?;
                for _ in 0..batch {
                    y = next(&y);
                    q = ring.mul(&q, &ring.sub(&from, &y));
                }
                g = ring.gcd(&q);
                done += batch;
            }
            run *= 2;
        }
        // Several factors at once: the last batch again, step by step.
        if g == *n || g.is_zero() {
            loop {
                env.charge(ring.cost() + 16)?;
                before = next(&before);
                g = ring.gcd(&ring.sub(&from, &before));
                if !is_unit(&g) {
                    break;
                }
            }
        }
        if g != *n {
            return Ok(g);
        }
    }
    Err(MathsError::OutOfFuel)
}

/// The prime factors of a positive number with their exponents, smallest first.
fn factors(env: &mut Env, n: &BigInt) -> Result<Vec<(BigInt, u32)>> {
    let mut out: Vec<(BigInt, u32)> = Vec::new();
    let mut rest = n.clone();
    for &p in table().iter().take_while(|p| **p < 2000) {
        let p = BigInt::from_u64(u64::from(p));
        if &p * &p > rest {
            break;
        }
        env.charge(1 + rest.bit_len() as u64 / 64)?;
        let mut e = 0;
        loop {
            let (q, r) = rest.div_rem(&p);
            if !r.is_zero() {
                break;
            }
            env.charge(1 + rest.bit_len() as u64 / 64)?;
            rest = q;
            e += 1;
        }
        if e > 0 {
            out.push((p, e));
        }
    }
    let mut open = vec![(rest, 1u32)];
    let mut large: Vec<(BigInt, u32)> = Vec::new();
    while let Some((m, e)) = open.pop() {
        if is_unit(&m) {
            continue;
        }
        if is_prime(env, &m)? {
            match large.iter_mut().find(|f| f.0 == m) {
                Some(f) => f.1 += e,
                None => large.push((m, e)),
            }
            continue;
        }
        // Pollard's method does not split the power of a prime.
        if let Some((root, k)) = [2u32, 3, 5, 7, 11, 13].iter().find_map(|&k| Some((int_root(&m, k)?, k))) {
            open.push((root, e * k));
            continue;
        }
        let d = match Montgomery::new(&m) {
            Some(ring) => divisor(env, &ring, &m)?,
            None => divisor(env, &Residues(m.clone()), &m)?,
        };
        open.push((&m / &d, e));
        open.push((d, e));
    }
    large.sort();
    // A factor found by trial does not come back: all of it was divided out.
    out.extend(large);
    Ok(out)
}

/// The factors of an argument that has to be a whole number other than 0, of its absolute value.
fn factors_of(env: &mut Env, args: &[Expr]) -> Result<Option<Vec<(BigInt, u32)>>> {
    let [Expr::Int(n)] = args else { return Ok(None) };
    if n.is_zero() {
        return Err(MathsError::Domain("0 has no factorization".into()));
    }
    factors(env, &n.abs()).map(Some)
}

fn factor_integer(env: &mut Env, args: &[Expr]) -> Outcome {
    let [e] = args else { return Ok(None) };
    let Some(r) = e.as_rat() else { return Ok(None) };
    let pair = |p: BigInt, e: i64| Expr::list([Expr::Int(p), Expr::int(e)]);
    if r.is_zero() || r.is_one() {
        return Ok(Some(Expr::list([pair(r.num().clone(), 1)])));
    }
    let mut all: Vec<(BigInt, i64)> = factors(env, &r.num().abs())?.into_iter().map(|(p, e)| (p, i64::from(e))).collect();
    if !r.is_integer() {
        all.extend(factors(env, r.den())?.into_iter().map(|(p, e)| (p, -i64::from(e))));
        all.sort();
    }
    if r.is_negative() {
        all.insert(0, (big(-1), 1));
    }
    Ok(Some(Expr::list(all.into_iter().map(|(p, e)| pair(p, e)).collect::<Vec<_>>())))
}

/// The prime `k` places above `n`, below it for a negative `k`.
fn next_prime(env: &mut Env, n: &BigInt, k: i64) -> Outcome {
    let mut at = n.clone();
    let step = big(k.signum());
    for _ in 0..k.unsigned_abs() {
        loop {
            at = at + &step;
            if k < 0 && at < big(2) {
                return Err(MathsError::Domain("there is no prime below 2".into()));
            }
            if k > 0 && at < big(2) {
                at = big(2);
            }
            if is_prime(env, &at)? {
                break;
            }
        }
    }
    Ok(Some(Expr::Int(at)))
}

// ---------------------------------------------------------------------------------------------------------------------
// Arithmetic functions

fn divisors(env: &mut Env, args: &[Expr]) -> Outcome {
    let Some(factors) = factors_of(env, args)? else { return Ok(None) };
    let mut all = vec![BigInt::one()];
    for (p, e) in factors {
        env.charge(all.len() as u64 * u64::from(e + 1))?;
        let powers: Vec<BigInt> = std::iter::successors(Some(BigInt::one()), |x| Some(x * &p)).take(e as usize + 1).collect();
        all = powers.iter().flat_map(|q| all.iter().map(move |d| d * q)).collect();
    }
    all.sort();
    Ok(Some(Expr::list(all.into_iter().map(Expr::Int).collect::<Vec<_>>())))
}

/// The sum of the `k`-th powers of the divisors.
fn divisor_sigma(env: &mut Env, k: i64, n: &Expr) -> Outcome {
    let Some(factors) = factors_of(env, std::slice::from_ref(n))? else { return Ok(None) };
    let Ok(size) = u32::try_from(k.unsigned_abs()) else { return Err(MathsError::OutOfFuel) };
    let mut sum = BigInt::one();
    for (p, e) in factors {
        let bits = (p.bit_len() as u64).saturating_mul(u64::from(size)).saturating_mul(u64::from(e));
        env.charge((bits / 64).saturating_mul(bits / 64) / 4 + 1)?;
        let q = p.pow(size);
        sum = sum * (0..e).fold(BigInt::one(), |s, _| s * &q + BigInt::one());
    }
    if k >= 0 {
        return Ok(Some(Expr::Int(sum)));
    }
    // The divisors d and n/d trade places.
    let Expr::Int(n) = n else { return Ok(None) };
    Ok(Some(Expr::rat(BigRat::new(sum, n.abs().pow(size))?)))
}

fn euler_phi(factors: &[(BigInt, u32)]) -> BigInt {
    factors.iter().fold(BigInt::one(), |phi, (p, e)| phi * p.pow(e - 1) * (p - BigInt::one()))
}

/// The least exponent that takes every unit to 1.
fn carmichael(factors: &[(BigInt, u32)]) -> BigInt {
    factors.iter().fold(BigInt::one(), |acc, (p, e)| {
        let own = euler_phi(&[(p.clone(), *e)]);
        acc.lcm(&if p.is_even() && *e > 2 { own >> 1 } else { own })
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// Congruences

fn inverse(a: &BigInt, m: &BigInt) -> Result<BigInt> {
    let (g, x, _) = a.extended_gcd(m);
    if !is_unit(&g) {
        return Err(MathsError::Domain(format!("{a} has no inverse modulo {m}: both are multiples of {g}")));
    }
    Ok(x.rem_euclid(m))
}

fn modulus(m: &BigInt) -> Result<BigInt> {
    if m.is_zero() { Err(MathsError::DivisionByZero) } else { Ok(m.abs()) }
}

fn power_mod(env: &mut Env, a: &BigInt, b: &BigInt, m: &BigInt) -> Result<BigInt> {
    let m = modulus(m)?;
    let limbs = m.bit_len() as u64 / 32 + 1;
    env.charge((b.bit_len() as u64).saturating_mul(limbs * limbs) / 8 + 1)?;
    let base = if b.is_negative() { inverse(a, &m)? } else { a.clone() };
    base.mod_pow(&b.abs(), &m).ok_or(MathsError::DivisionByZero)
}

/// The least number with these remainders; the moduli may share factors as long as the remainders agree on them.
fn chinese_remainder(env: &mut Env, r: &[Expr], m: &[Expr]) -> Outcome {
    if r.len() != m.len() || r.is_empty() {
        return bad("chinese_remainder takes as many remainders as moduli");
    }
    let (mut x, mut all) = (BigInt::zero(), BigInt::one());
    for (r, m) in r.iter().zip(m) {
        let (Some(r), Some(m)) = (as_int(r), as_int(m)) else { return Ok(None) };
        let m = modulus(m)?;
        env.charge(1 + (all.bit_len() as u64 / 32).pow(2) / 8)?;
        let (g, p, _) = all.extended_gcd(&m);
        let (steps, off) = (r - &x).div_rem(&g);
        if !off.is_zero() {
            return Err(MathsError::NoAnswer("no number has all these remainders".into()));
        }
        let wide = &all / &g * &m;
        x = (x + &all * ((steps * p) % &m)).rem_euclid(&wide);
        all = wide;
    }
    Ok(Some(Expr::Int(x)))
}

// ---------------------------------------------------------------------------------------------------------------------
// Digits

fn base_of(base: Option<&Expr>) -> Result<Option<BigInt>> {
    match base {
        None => Ok(Some(big(10))),
        Some(Expr::Int(b)) if *b >= big(2) => Ok(Some(b.clone())),
        Some(Expr::Int(_)) => bad("a base is a whole number from 2"),
        _ => Ok(None),
    }
}

/// The digits of the absolute value, the first first.
fn digits(env: &mut Env, n: &BigInt, base: &BigInt) -> Result<Vec<BigInt>> {
    let limbs = n.bit_len() as u64 / 32 + 1;
    if let Some(radix) = base.to_u64().filter(|b| *b <= 36) {
        env.charge(limbs * limbs / 8 + n.bit_len() as u64)?;
        return Ok(n.abs().to_str_radix(radix as u32).chars().map(|c| BigInt::from_u64(u64::from(c.to_digit(36).unwrap_or(0)))).collect());
    }
    let (mut rest, mut out) = (n.abs(), Vec::new());
    loop {
        env.charge(1 + rest.bit_len() as u64 / 32)?;
        let (q, r) = rest.div_rem(base);
        out.push(r);
        rest = q;
        if rest.is_zero() {
            out.reverse();
            return Ok(out);
        }
    }
}

fn integer_digits(env: &mut Env, args: &[Expr]) -> Outcome {
    let [Expr::Int(n), more @ ..] = args else { return Ok(None) };
    let Some(base) = base_of(more.first())? else { return Ok(None) };
    let mut all = digits(env, n, &base)?;
    if let Some(length) = more.get(1) {
        let Some(length) = length.as_i64().and_then(|n| usize::try_from(n).ok()) else { return Ok(None) };
        env.charge(length as u64)?;
        let short = length.saturating_sub(all.len());
        all.drain(..all.len().saturating_sub(length));
        all.splice(..0, std::iter::repeat_n(BigInt::zero(), short));
    }
    Ok(Some(Expr::list(all.into_iter().map(Expr::Int).collect::<Vec<_>>())))
}

fn from_digits(env: &mut Env, args: &[Expr]) -> Outcome {
    let [list, more @ ..] = args else { return Ok(None) };
    let Some(items) = list.items() else { return Ok(None) };
    let base = more.first().cloned().unwrap_or_else(|| Expr::int(10));
    env.charge(items.len() as u64 * (1 + items.len() as u64 / 16))?;
    if let (Expr::Int(b), Some(d)) = (&base, items.iter().map(as_int).collect::<Option<Vec<_>>>()) {
        return Ok(Some(Expr::Int(d.into_iter().fold(BigInt::zero(), |acc, d| acc * b + d))));
    }
    items.iter().try_fold(Expr::zero(), |acc, d| plus([times([acc, base.clone()])?, d.clone()])).map(Some)
}

/// How often each digit occurs, from 1 up and 0 last.
fn digit_count(env: &mut Env, args: &[Expr]) -> Outcome {
    let [Expr::Int(n), more @ ..] = args else { return Ok(None) };
    let Some(base) = base_of(more.first())? else { return Ok(None) };
    let all = digits(env, n, &base)?;
    if let Some(Expr::Int(digit)) = more.get(1) {
        return Ok(Some(Expr::int(all.iter().filter(|d| *d == digit).count() as i64)));
    }
    let Some(base) = base.to_i64().filter(|b| *b <= 1 << 20) else { return Err(MathsError::OutOfFuel) };
    env.charge(base as u64)?;
    let mut counts = vec![0i64; base as usize];
    all.iter().filter_map(BigInt::to_i64).for_each(|d| counts[d as usize] += 1);
    counts.rotate_left(1);
    Ok(Some(Expr::PackedI64([counts.len()].into(), counts.into())))
}

// ---------------------------------------------------------------------------------------------------------------------
// Continued fractions

/// `p + q*sqrt(d)` for a whole `d` above 0.
#[derive(Clone)]
struct Surd {
    p: BigRat,
    q: BigRat,
    d: BigInt,
}

impl Surd {
    fn of(e: &Expr) -> Option<Surd> {
        if e.is_sym("GoldenRatio") {
            let half = BigRat::from_ratio(1, 2)?;
            return Some(Surd { p: half.clone(), q: half, d: big(5) });
        }
        if let Some([Expr::Int(d), h]) = e.args_of("Power") {
            return (*h == Expr::ratio(1, 2) && d.is_positive()).then(|| Surd { p: BigRat::zero(), q: BigRat::one(), d: d.clone() });
        }
        match e.as_call()? {
            ("Times", [c, root]) => {
                let (c, s) = (c.as_rat()?, Surd::of(root)?);
                Some(Surd { p: &s.p * &c, q: &s.q * &c, d: s.d })
            }
            ("Plus", [c, rest]) => {
                let (c, s) = (c.as_rat()?, Surd::of(rest)?);
                Some(Surd { p: &s.p + &c, ..s })
            }
            _ => None,
        }
    }

    fn to_expr(&self) -> Result<Expr> {
        plus([Expr::rat(self.p.clone()), times([Expr::rat(self.q.clone()), sqrt(Expr::Int(self.d.clone()))?])?])
    }
}

/// The partial quotients of a surd: `most` of them, or those before the period and the period.
fn surd_fraction(env: &mut Env, s: &Surd, most: Option<usize>) -> Result<(Vec<BigInt>, Vec<BigInt>)> {
    // As (a + sqrt(d))/c with c dividing d - a^2.
    let c = s.p.den().lcm(s.q.den());
    let scaled = |r: &BigRat| r.num() * (&c / r.den());
    let (a, b) = (scaled(&s.p), scaled(&s.q));
    let mut d = &b * &b * &s.d;
    let (mut a, mut c) = if b.is_negative() { (-a, -c) } else { (a, c) };
    if !((&d - &a * &a) % &c).is_zero() {
        let size = c.abs();
        a = a * &size;
        d = d * &size * &size;
        c = c * &size;
    }
    let root = d.isqrt().unwrap_or_default();
    let mut seen: HashMap<(BigInt, BigInt), usize> = HashMap::new();
    let mut out = Vec::new();
    loop {
        env.charge(4)?;
        if most == Some(out.len()) {
            return Ok((out, Vec::new()));
        }
        if most.is_none() {
            if let Some(&start) = seen.get(&(a.clone(), c.clone())) {
                let period = out.split_off(start);
                return Ok((out, period));
            }
            seen.insert((a.clone(), c.clone()), out.len());
        }
        // The root is irrational, so for a negative divisor the next whole number up decides the floor.
        let top = &a + &root;
        let q = floor_div(&if c.is_negative() { top + BigInt::one() } else { top }, &c);
        a = &q * &c - &a;
        c = (&d - &a * &a) / &c;
        out.push(q);
    }
}

fn floor_div(a: &BigInt, b: &BigInt) -> BigInt {
    let (q, r) = a.div_rem(b);
    if !r.is_zero() && r.is_negative() != b.is_negative() { q - BigInt::one() } else { q }
}

/// The partial quotients of a fraction.
fn rational_fraction(r: &BigRat, most: usize) -> Vec<BigInt> {
    let (mut a, mut b) = (r.num().clone(), r.den().clone());
    let mut out = Vec::new();
    while !b.is_zero() && out.len() < most {
        let q = floor_div(&a, &b);
        (a, b) = (b.clone(), a - &q * &b);
        out.push(q);
    }
    out
}

/// The partial quotients every number between two fractions shares.
fn shared_fraction(lo: &BigRat, hi: &BigRat, most: usize) -> Vec<BigInt> {
    let (a, b) = (rational_fraction(lo, most + 1), rational_fraction(hi, most + 1));
    let mut same: Vec<BigInt> = a.iter().zip(&b).take_while(|(x, y)| x == y).map(|(x, _)| x.clone()).collect();
    // The last quotient of a fraction that ends is not certain: it can also end one later.
    if same.len() == a.len().min(b.len()) && same.len() <= most {
        same.pop();
    }
    same.truncate(most);
    same
}

/// `Pi` or `E` to `bits` binary places, with an enclosure.
fn constant_bounds(name: &str, bits: usize) -> Option<(BigRat, BigRat)> {
    let one = BigInt::one() << bits;
    let value = match name {
        // Machin's formula.
        "Pi" => {
            let arctan = |n: i64| {
                let (mut term, square) = (&one / big(n), big(n * n));
                let (mut sum, mut k) = (term.clone(), 1);
                while !term.is_zero() {
                    term = term / &square;
                    k += 2;
                    let t = &term / big(k);
                    sum = if k % 4 == 1 { sum + t } else { sum - t };
                }
                sum
            };
            (arctan(5) << 4) - (arctan(239) << 2)
        }
        "E" => {
            let (mut term, mut sum, mut k) = (one.clone(), one.clone(), 1);
            while !term.is_zero() {
                term = term / big(k);
                sum = sum + &term;
                k += 1;
            }
            sum
        }
        _ => return None,
    };
    // Each term was rounded once, and there are fewer than 64 bits terms.
    let room = BigInt::from_u64(64 * bits as u64 + 64);
    Some((BigRat::new(&value - &room, one.clone()).ok()?, BigRat::new(value + room, one).ok()?))
}

fn continued_fraction(env: &mut Env, x: &Expr, most: Option<usize>) -> Outcome {
    let list = |q: Vec<BigInt>| Ok(Some(Expr::list(q.into_iter().map(Expr::Int).collect::<Vec<_>>())));
    env.charge(most.unwrap_or(1) as u64)?;
    if let Some(r) = x.as_rat() {
        env.charge((r.bit_len() as u64).pow(2) / 64)?;
        return list(rational_fraction(&r, most.unwrap_or(usize::MAX)));
    }
    if let Expr::Real(v) = x {
        let Some(r) = BigRat::from_f64(*v) else { return Ok(None) };
        // As many quotients as it takes to name this double.
        let all = rational_fraction(&r, usize::MAX);
        let enough = (1..=all.len()).find(|&n| convergent(&all[..n]).is_some_and(|c| c.to_f64() == *v)).unwrap_or(all.len());
        return list(all.into_iter().take(most.unwrap_or(usize::MAX).min(enough)).collect());
    }
    if let Some(s) = Surd::of(x) {
        let (start, period) = surd_fraction(env, &s, most)?;
        let mut out: Vec<Expr> = start.into_iter().map(Expr::Int).collect();
        if !period.is_empty() {
            out.push(Expr::list(period.into_iter().map(Expr::Int).collect::<Vec<_>>()));
        }
        return Ok(Some(Expr::list(out)));
    }
    let Some(most) = most else {
        return if x.variables().is_empty() { bad("this number's continued fraction does not end: say how many terms") } else { Ok(None) };
    };
    if let Some(name) = x.as_sym().map(|s| s.name()).filter(|n| matches!(*n, "Pi" | "E")) {
        // A quotient carries about 3.4 bits of the number.
        let mut bits = 64 + 4 * most;
        loop {
            env.charge((bits as u64 / 32).pow(2) * 2)?;
            let Some((lo, hi)) = constant_bounds(name, bits) else { return Ok(None) };
            let found = shared_fraction(&lo, &hi, most);
            if found.len() == most {
                return list(found);
            }
            bits *= 2;
        }
    }
    let Some(bounds) = crate::expr::numeric::enclose(x).filter(Interval::is_finite) else { return Ok(None) };
    let (Some(lo), Some(hi)) = (BigRat::from_f64(bounds.lo()), BigRat::from_f64(bounds.hi())) else { return Ok(None) };
    let found = shared_fraction(&lo, &hi, most);
    if found.len() < most {
        env.note(format!("only {} terms are certain in double precision", found.len()));
    }
    list(found)
}

fn convergent(q: &[BigInt]) -> Option<BigRat> {
    let (mut p, mut below) = ((BigInt::one(), BigInt::zero()), (BigInt::zero(), BigInt::one()));
    for a in q {
        (p, below) = ((a * &p.0 + &below.0, a * &p.1 + &below.1), p);
    }
    BigRat::new(p.0, p.1).ok()
}

fn from_continued_fraction(env: &mut Env, args: &[Expr]) -> Outcome {
    let [list] = args else { return Ok(None) };
    let Some(items) = list.items() else { return Ok(None) };
    let Some((last, start)) = items.split_last() else { return Ok(Some(Expr::sym("Infinity"))) };
    env.charge(items.len() as u64 * (1 + items.len() as u64 / 16))?;
    let whole = |items: &[Expr]| items.iter().map(|e| as_int(e).cloned()).collect::<Option<Vec<_>>>();
    if let Some(period) = last.items() {
        let (Some(start), Some(period)) = (whole(start), whole(&period)) else { return bad("a periodic continued fraction has whole numbers") };
        if period.is_empty() || period.iter().any(|q| !q.is_positive()) {
            return bad("the period of a continued fraction has positive numbers");
        }
        // The matrix of a run of quotients: x -> (a x + b)/(c x + d).
        let matrix = |q: &[BigInt]| {
            q.iter().fold([BigInt::one(), BigInt::zero(), BigInt::zero(), BigInt::one()], |[a, b, c, d], q| [&a * q + &b, a, &c * q + &d, c])
        };
        // The period maps its own value to itself: c y^2 + (d - a) y - b = 0.
        let [a, b, c, d] = matrix(&period);
        let (u, twice) = (&a - &d, &c << 1);
        let disc = &u * &u + (&b * &c << 2);
        let y = Surd { p: BigRat::new(u, twice.clone())?, q: BigRat::new(BigInt::one(), twice)?, d: disc };
        let [a, b, c, d] = matrix(&start).map(BigRat::from_int);
        // (a y + b)/(c y + d), made rational below by the conjugate.
        let (tp, tq) = (&(&a * &y.p) + &b, &a * &y.q);
        let (bp, bq) = (&(&c * &y.p) + &d, &c * &y.q);
        let root = BigRat::from_int(y.d.clone());
        let norm = &(&bp * &bp) - &(&(&bq * &bq) * &root);
        let p = (&(&tp * &bp) - &(&(&tq * &bq) * &root)).div(&norm)?;
        let q = (&(&tq * &bp) - &(&tp * &bq)).div(&norm)?;
        return Surd { p, q, d: y.d }.to_expr().map(Some);
    }
    if let Some(all) = whole(&items) {
        return match convergent(&all) {
            Some(r) => Ok(Some(Expr::rat(r))),
            None => Ok(Some(super::special::complex_infinity())),
        };
    }
    start.iter().rev().try_fold(last.clone(), |x, q| plus([q.clone(), power(x, Expr::int(-1))?])).map(Some)
}

// ---------------------------------------------------------------------------------------------------------------------

/// 1 where the numbers wound in a square spiral from the middle are prime: 2 lies right of 1, 3 above 2.
fn ulam_spiral(env: &mut Env, n: usize) -> Result<Expr> {
    let cells = (n as u64).saturating_mul(n as u64);
    env.charge(cells.saturating_mul(2))?;
    let mut grid = vec![0i64; cells as usize];
    let mut is_prime = vec![false; cells as usize + 1];
    for p in primes_between(2, cells + 1) {
        is_prime[p as usize] = true;
    }
    let (mut row, mut column) = ((n / 2) as i64, (n as i64 - 1) / 2);
    let mut at = 1u64;
    let mut put = |row: i64, column: i64, at: u64| grid[row as usize * n + column as usize] = i64::from(is_prime[at as usize]);
    if n > 0 {
        put(row, column, 1);
    }
    let mut length = 1;
    'walk: loop {
        for (rows, columns, side) in [(0, 1, length), (-1, 0, length), (0, -1, length + 1), (1, 0, length + 1)] {
            for _ in 0..side {
                at += 1;
                if at > cells {
                    break 'walk;
                }
                (row, column) = (row + rows, column + columns);
                put(row, column, at);
            }
        }
        length += 2;
    }
    Ok(Expr::PackedI64([n, n].into(), grid.into()))
}

fn register(r: &mut Registry) {
    let list = Attributes::LISTABLE;
    r.with("PrimeQ", list, "is_prime(n): whether n is prime, or minus a prime", |env, args| match args {
        [Expr::Int(n)] => Ok(Some(Expr::Bool(is_prime(env, &n.abs())?))),
        [_] => Ok(Some(Expr::Bool(false))),
        _ => Ok(None),
    });
    r.with("FactorInteger", list, "factor_integer(n): the primes in n with their exponents, [[p, e], ...]", factor_integer);
    r.with("NextPrime", list, "next_prime(n): the first prime above n; next_prime(n, k): the k-th, below n for a negative k", |env, args| {
        let (n, k) = match args {
            [n] => (n, 1),
            [n, k] => (n, match k.as_i64() {
                Some(k) => k,
                None => return Ok(None),
            }),
            _ => return Ok(None),
        };
        match n {
            Expr::Int(n) => next_prime(env, n, k),
            _ => match n.to_f64().and_then(|x| BigInt::from_f64(if k > 0 { x.floor() } else { x.ceil() })) {
                Some(n) => next_prime(env, &n, k),
                None => Ok(None),
            },
        }
    });
    r.with("Prime", list, "prime(n): the n-th prime", |env, args| match args {
        [Expr::Int(n)] => match n.to_u64() {
            Some(n) if n > 0 => Ok(Some(Expr::Int(BigInt::from_u64(nth_prime(env, n)?)))),
            _ if n.is_positive() => Err(MathsError::OutOfFuel),
            _ => Err(MathsError::Domain("the primes are counted from 1".into())),
        },
        _ => Ok(None),
    });
    r.with("PrimePi", list.with(Attributes::NUMERIC_FUNCTION), "prime_pi(x): how many primes are at most x", |env, args| {
        let [x] = args else { return Ok(None) };
        let floor = match x {
            Expr::Int(n) => n.clone(),
            _ => match crate::expr::numeric::enclose(x).map(|i| (i.lo().floor(), i.hi().floor())) {
                Some((a, b)) if a == b => match BigInt::from_f64(a) {
                    Some(n) => n,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            },
        };
        Ok(Some(Expr::Int(BigInt::from_u64(prime_pi(env, &floor)?))))
    });
    r.with("Divisors", list, "divisors(n): the positive divisors of n, smallest first", divisors);
    r.with("DivisorSigma", list, "divisor_sigma(k, n): the sum of the k-th powers of the divisors of n", |env, args| match args {
        [Expr::Int(k), n] => match k.to_i64() {
            Some(k) => divisor_sigma(env, k, n),
            None => Err(MathsError::OutOfFuel),
        },
        _ => Ok(None),
    });
    r.with("EulerPhi", list, "euler_phi(n): how many numbers up to n share no factor with it", |env, args| match args {
        [n] if n.is_zero() => Ok(Some(Expr::zero())),
        _ => Ok(factors_of(env, args)?.map(|f| Expr::Int(euler_phi(&f)))),
    });
    r.with("MoebiusMu", list, "moebius_mu(n): 0 for a multiple of a square, else 1 or -1 by the number of primes in n", |env, args| {
        Ok(factors_of(env, args)?.map(|f| Expr::int(if f.iter().any(|f| f.1 > 1) { 0 } else if f.len() % 2 == 0 { 1 } else { -1 })))
    });
    r.with("CarmichaelLambda", list, "carmichael_lambda(n): the least m with a**m = 1 modulo n for every a without a common factor", |env, args| {
        Ok(factors_of(env, args)?.map(|f| Expr::Int(carmichael(&f))))
    });
    r.with("ExtendedGCD", list, "extended_gcd(a, b): [g, [x, y]] with a*x + b*y = g, their greatest common divisor", |_, args| match args {
        [Expr::Int(a), Expr::Int(b)] => {
            let (g, x, y) = a.extended_gcd(b);
            Ok(Some(Expr::list([Expr::Int(g), Expr::list([Expr::Int(x), Expr::Int(y)])])))
        }
        _ => Ok(None),
    });
    r.with("PowerMod", list, "power_mod(a, b, m): a**b modulo m, with the inverse of a for a negative b", |env, args| match args {
        [Expr::Int(a), Expr::Int(b), Expr::Int(m)] => power_mod(env, a, b, m).map(|x| Some(Expr::Int(x))),
        _ => Ok(None),
    });
    r.with("ModularInverse", list, "modular_inverse(a, m): the x with a*x = 1 modulo m", |_, args| match args {
        [Expr::Int(a), Expr::Int(m)] => inverse(a, &modulus(m)?).map(|x| Some(Expr::Int(x))),
        _ => Ok(None),
    });
    r.function("ChineseRemainder", "chinese_remainder([r1, ...], [m1, ...]): the least x with x = r modulo each m", |env, args| {
        let [r, m] = args else { return Ok(None) };
        let (Some(r), Some(m)) = (r.items(), m.items()) else { return Ok(None) };
        chinese_remainder(env, &r, &m)
    });
    r.with("JacobiSymbol", list, "jacobi_symbol(n, m): Jacobi's symbol, for an odd positive m", |_, args| match args {
        [Expr::Int(n), Expr::Int(m)] if m.is_positive() && !m.is_even() => Ok(Some(Expr::int(jacobi(n, m)))),
        [Expr::Int(_), Expr::Int(_)] => Err(MathsError::Domain("jacobi_symbol takes an odd positive second number".into())),
        _ => Ok(None),
    });
    r.with("IntegerDigits", list, "integer_digits(n), integer_digits(n, base), integer_digits(n, base, length): the digits of n", integer_digits);
    r.function("FromDigits", "from_digits(digits), from_digits(digits, base): the number with these digits", from_digits);
    r.with("DigitCount", list, "digit_count(n), digit_count(n, base): how often the digits 1, 2, ..., 0 occur; digit_count(n, base, d): how often d does", digit_count);
    r.function("ContinuedFraction", "continued_fraction(x, n): the first n partial quotients; continued_fraction(x): all, with the period of a quadratic root as a list", |env, args| match args {
        [x] => continued_fraction(env, x, None),
        [x, n] => match n.as_i64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) => continued_fraction(env, x, Some(n)),
            None => Ok(None),
        },
        _ => Ok(None),
    });
    r.function("FromContinuedFraction", "from_continued_fraction([a, b, ...]): the number a + 1/(b + ...); a list at the end repeats for ever", from_continued_fraction);
    r.with("UlamSpiral", list, "ulam_spiral(n): an n by n matrix with 1 where the numbers wound around the middle are prime", |env, args| match args {
        [n] => match n.as_i64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) => ulam_spiral(env, n).map(Some),
            None => Ok(None),
        },
        _ => Ok(None),
    });
}
