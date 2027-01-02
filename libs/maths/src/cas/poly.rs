//! Exact polynomials over the rationals in any number of variables, and quotients of them.
//!
//! [`Poly`] knows its variables by number only; [`Field`](super::field::Field) says which expression each stands for.

use crate::error::{MathsError, Result};
use crate::expr::Env;
use crate::num::{BigInt, BigRat};
use std::collections::BTreeMap;

/// Exponents by variable, without trailing zeros: equal monomials are equal vectors, and their order is lexicographic with
/// variable 0 the main one.
pub type Monomial = Vec<u32>;

fn exponent(m: &[u32], v: usize) -> u32 {
    m.get(v).copied().unwrap_or(0)
}

fn trimmed(mut m: Monomial) -> Monomial {
    while m.last() == Some(&0) {
        m.pop();
    }
    m
}

/// A sparse polynomial. No stored coefficient is zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Poly {
    terms: BTreeMap<Monomial, BigRat>,
}

impl Poly {
    pub fn zero() -> Poly {
        Poly::default()
    }

    pub fn one() -> Poly {
        Poly::constant(BigRat::one())
    }

    pub fn int(n: i64) -> Poly {
        Poly::constant(BigRat::from_i64(n))
    }

    pub fn constant(c: BigRat) -> Poly {
        Poly::term(Vec::new(), c)
    }

    pub fn var(v: usize) -> Poly {
        Poly::var_pow(v, 1)
    }

    pub fn var_pow(v: usize, n: u32) -> Poly {
        let mut m = vec![0; v + 1];
        m[v] = n;
        Poly::term(trimmed(m), BigRat::one())
    }

    fn term(m: Monomial, c: BigRat) -> Poly {
        let mut p = Poly::default();
        p.add_term(m, c);
        p
    }

    fn add_term(&mut self, m: Monomial, c: BigRat) {
        if c.is_zero() {
            return;
        }
        match self.terms.entry(m) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(c);
            }
            std::collections::btree_map::Entry::Occupied(mut e) => {
                let sum = e.get() + &c;
                if sum.is_zero() {
                    e.remove();
                } else {
                    *e.get_mut() = sum;
                }
            }
        }
    }

    /// The terms from the lowest monomial to the leading one.
    pub fn terms(&self) -> impl DoubleEndedIterator<Item = (&Monomial, &BigRat)> {
        self.terms.iter()
    }

    pub fn len(&self) -> usize {
        self.terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn is_zero(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn as_constant(&self) -> Option<BigRat> {
        match self.terms.len() {
            0 => Some(BigRat::zero()),
            1 => self.terms.get(&Vec::new()).cloned(),
            _ => None,
        }
    }

    pub fn is_constant(&self) -> bool {
        self.as_constant().is_some()
    }

    fn leading(&self) -> Option<(&Monomial, &BigRat)> {
        self.terms.last_key_value()
    }

    pub fn leading_coefficient(&self) -> BigRat {
        self.leading().map_or_else(BigRat::zero, |t| t.1.clone())
    }

    pub fn degree(&self, v: usize) -> u32 {
        self.terms.keys().map(|m| exponent(m, v)).max().unwrap_or(0)
    }

    pub fn has(&self, v: usize) -> bool {
        self.terms.keys().any(|m| exponent(m, v) > 0)
    }

    /// The variables that occur.
    pub fn variables(&self) -> Vec<usize> {
        let n = self.terms.keys().map(Vec::len).max().unwrap_or(0);
        (0..n).filter(|&v| self.has(v)).collect()
    }

    pub fn add(&self, o: &Poly) -> Poly {
        let (mut out, small) = if self.len() >= o.len() { (self.clone(), o) } else { (o.clone(), self) };
        small.terms.iter().for_each(|(m, c)| out.add_term(m.clone(), c.clone()));
        out
    }

    pub fn sub(&self, o: &Poly) -> Poly {
        self.add(&o.neg())
    }

    pub fn neg(&self) -> Poly {
        Poly { terms: self.terms.iter().map(|(m, c)| (m.clone(), -c.clone())).collect() }
    }

    pub fn scale(&self, k: &BigRat) -> Poly {
        if k.is_zero() {
            return Poly::zero();
        }
        Poly { terms: self.terms.iter().map(|(m, c)| (m.clone(), c * k)).collect() }
    }

    fn mul_term(&self, m: &[u32], k: &BigRat) -> Poly {
        let times = |a: &[u32]| (0..a.len().max(m.len())).map(|v| exponent(a, v) + exponent(m, v)).collect();
        Poly { terms: self.terms.iter().map(|(a, c)| (times(a), c * k)).collect() }
    }

    pub fn mul(&self, o: &Poly) -> Poly {
        let (few, many) = if self.len() <= o.len() { (self, o) } else { (o, self) };
        let mut out = Poly::zero();
        for (m, c) in &few.terms {
            for (n, d) in many.mul_term(m, c).terms {
                out.add_term(n, d);
            }
        }
        out
    }

    pub fn pow(&self, n: u32, env: &mut Env) -> Result<Poly> {
        let (mut base, mut out, mut k) = (self.clone(), Poly::one(), n);
        while k > 0 {
            if k & 1 == 1 {
                env.charge((out.len() * base.len()) as u64)?;
                out = out.mul(&base);
            }
            k >>= 1;
            if k > 0 {
                env.charge((base.len() * base.len()) as u64)?;
                base = base.mul(&base);
            }
        }
        Ok(out)
    }

    /// The coefficients by powers of `v`, from the constant up; empty for zero.
    pub fn coefficients(&self, v: usize) -> Vec<Poly> {
        if self.is_zero() {
            return Vec::new();
        }
        let mut out = vec![Poly::zero(); self.degree(v) as usize + 1];
        for (m, c) in &self.terms {
            let mut rest = m.clone();
            let e = exponent(m, v) as usize;
            if e > 0 {
                rest[v] = 0;
            }
            out[e].terms.insert(trimmed(rest), c.clone());
        }
        out
    }

    pub fn from_coefficients(coefficients: &[Poly], v: usize) -> Poly {
        let mut out = Poly::zero();
        for (n, c) in coefficients.iter().enumerate() {
            for (m, k) in c.mul(&Poly::var_pow(v, n as u32)).terms {
                out.add_term(m, k);
            }
        }
        out
    }

    pub fn derivative(&self, v: usize) -> Poly {
        let mut out = Poly::zero();
        for (m, c) in &self.terms {
            let e = exponent(m, v);
            if e > 0 {
                let mut m = m.clone();
                m[v] -= 1;
                out.add_term(trimmed(m), c * &BigRat::from_i64(i64::from(e)));
            }
        }
        out
    }

    /// `v` replaced by a polynomial.
    pub fn substitute(&self, v: usize, by: &Poly) -> Poly {
        self.coefficients(v).iter().rev().fold(Poly::zero(), |acc, c| acc.mul(by).add(c))
    }

    /// The quotient when `d` divides this without a remainder.
    pub fn div_exact(&self, d: &Poly) -> Option<Poly> {
        let (lead, k) = d.leading()?;
        let (mut rest, mut quotient) = (self.clone(), Poly::zero());
        while let Some((m, c)) = rest.leading() {
            let mut q = Vec::with_capacity(m.len());
            for v in 0..m.len().max(lead.len()) {
                q.push(exponent(m, v).checked_sub(exponent(lead, v))?);
            }
            let (q, c) = (trimmed(q), c.div(k).ok()?);
            for (m, x) in d.mul_term(&q, &-c.clone()).terms {
                rest.add_term(m, x);
            }
            quotient.add_term(q, c);
        }
        Some(quotient)
    }

    /// The rational factor that leaves coprime integer coefficients with a positive leading one.
    pub fn rational_content(&self) -> BigRat {
        let (mut num, mut den) = (BigInt::zero(), BigInt::one());
        for c in self.terms.values() {
            num = num.gcd(c.num());
            den = den.lcm(c.den());
        }
        let content = BigRat::new(num, den).unwrap_or_else(|_| BigRat::one());
        if content.is_zero() {
            BigRat::one()
        } else if self.leading_coefficient().is_negative() {
            -content
        } else {
            content
        }
    }

    /// Scaled to coprime integer coefficients with a positive leading one.
    pub fn normalized(&self) -> Poly {
        self.rational_content().recip().map_or_else(|_| self.clone(), |k| self.scale(&k))
    }

    /// The square root when this is the square of a polynomial.
    pub fn sqrt(&self) -> Option<Poly> {
        let Some((lead, c)) = self.leading() else { return Some(Poly::zero()) };
        if lead.iter().any(|e| e % 2 == 1) {
            return None;
        }
        let half: Monomial = lead.iter().map(|e| e / 2).collect();
        let mut root = Poly::term(half.clone(), c.root(2)?);
        let twice = c.root(2)? * BigRat::from_i64(2);
        let mut rest = self.sub(&root.mul(&root));
        while let Some((m, c)) = rest.leading() {
            let mut q = Vec::with_capacity(m.len());
            for v in 0..m.len().max(half.len()) {
                q.push(exponent(m, v).checked_sub(exponent(&half, v))?);
            }
            // The terms of the root go down: one that does not ends a search that would not.
            let q = trimmed(q);
            if root.terms.first_key_value().is_some_and(|t| *t.0 <= q) {
                return None;
            }
            let next = Poly::term(q, c.div(&twice).ok()?);
            rest = rest.sub(&next.mul(&root.scale(&BigRat::from_i64(2)).add(&next)));
            root = root.add(&next);
        }
        Some(root)
    }

    /// A greatest common divisor, normalized.
    pub fn gcd(&self, o: &Poly, env: &mut Env) -> Result<Poly> {
        if self.is_zero() || o.is_zero() {
            return Ok(if self.is_zero() { o } else { self }.normalized());
        }
        if self.is_constant() || o.is_constant() {
            return Ok(Poly::one());
        }
        if self == o {
            return Ok(self.normalized());
        }
        // A variable in only one of them: the divisor divides each of the coefficients there.
        let (va, vb) = (self.variables(), o.variables());
        for (p, vars, other, others) in [(self, &va, o, &vb), (o, &vb, self, &va)] {
            if let Some(v) = vars.iter().find(|v| !others.contains(v)) {
                let mut g = other.clone();
                for c in p.coefficients(*v).iter().filter(|c| !c.is_zero()) {
                    g = g.gcd(c, env)?;
                }
                return Ok(g);
            }
        }
        // The variable of least degree, by a primitive remainder sequence.
        let v = va.iter().copied().min_by_key(|&v| self.degree(v).max(o.degree(v))).unwrap_or(0);
        let (ca, cb) = (self.content(v, env)?, o.content(v, env)?);
        let content = ca.gcd(&cb, env)?;
        let divided = |p: &Poly, c: &Poly| p.div_exact(c).unwrap_or_else(|| p.clone()).normalized();
        let (mut a, mut b) = (divided(self, &ca), divided(o, &cb));
        if a.degree(v) < b.degree(v) {
            std::mem::swap(&mut a, &mut b);
        }
        while !b.is_zero() {
            if b.degree(v) == 0 {
                return Ok(content);
            }
            let r = pseudo_remainder(&a, &b, v, env)?;
            a = b;
            b = if r.is_zero() { r } else { divided(&r, &r.content(v, env)?) };
        }
        Ok(content.mul(&a).normalized())
    }

    /// The divisor common to the coefficients of the powers of `v`.
    pub fn content(&self, v: usize, env: &mut Env) -> Result<Poly> {
        let mut g = Poly::zero();
        for c in self.coefficients(v).iter().filter(|c| !c.is_zero()) {
            g = g.gcd(c, env)?;
            if g.is_constant() {
                break;
            }
        }
        Ok(g)
    }

    /// The irreducible factors over the rationals with their powers, and the rational number in front.
    pub fn factor(&self, env: &mut Env) -> Result<(BigRat, Vec<(Poly, u32)>)> {
        let front = self.rational_content();
        if self.is_constant() {
            return Ok((self.leading_coefficient(), Vec::new()));
        }
        let mut out: Vec<(Poly, u32)> = Vec::new();
        factor_into(&self.normalized(), 1, &mut out, env)?;
        out.sort_by(|a, b| (a.0.len(), a.0.terms.keys().next_back()).cmp(&(b.0.len(), b.0.terms.keys().next_back())).then_with(|| a.0.terms.cmp(&b.0.terms)));
        Ok((front, out))
    }

    /// The dense coefficients of a polynomial in `v` alone.
    pub fn univariate(&self, v: usize) -> Option<Vec<BigRat>> {
        self.coefficients(v).iter().map(Poly::as_constant).collect()
    }
}

fn pseudo_remainder(a: &Poly, b: &Poly, v: usize, env: &mut Env) -> Result<Poly> {
    let (n, lead) = (b.degree(v), b.coefficients(v).pop().unwrap_or_default());
    let mut r = a.clone();
    while !r.is_zero() && r.degree(v) >= n {
        env.charge((r.len() * lead.len() + b.len() * 4) as u64)?;
        let d = r.degree(v);
        let top = r.coefficients(v).pop().unwrap_or_default();
        let lower = top.mul(&Poly::var_pow(v, d - n));
        r = r.mul(&lead).sub(&b.mul(&lower));
    }
    Ok(r)
}

fn push_factor(out: &mut Vec<(Poly, u32)>, f: Poly, n: u32) {
    let f = f.normalized();
    match out.iter_mut().find(|o| o.0 == f) {
        Some(o) => o.1 += n,
        None if !f.is_constant() => out.push((f, n)),
        None => {}
    }
}

fn factor_into(p: &Poly, power: u32, out: &mut Vec<(Poly, u32)>, env: &mut Env) -> Result<()> {
    if p.is_constant() {
        return Ok(());
    }
    // Powers of the variables themselves.
    let mut p = p.clone();
    for v in p.variables() {
        let least = p.terms.keys().map(|m| exponent(m, v)).min().unwrap_or(0);
        if least > 0 {
            push_factor(out, Poly::var(v), least * power);
            p = p.div_exact(&Poly::var_pow(v, least)).unwrap_or(p);
        }
    }
    let Some(v) = p.variables().into_iter().min_by_key(|&v| p.degree(v)) else { return Ok(()) };
    let content = p.content(v, env)?;
    if !content.is_constant() {
        factor_into(&content, power, out, env)?;
        p = p.div_exact(&content).unwrap_or(p);
    }
    // Yun's square-free decomposition in v, in characteristic 0.
    let slope = p.derivative(v);
    let g = p.gcd(&slope, env)?;
    let exact = |a: &Poly, b: &Poly| a.div_exact(b).unwrap_or_default();
    let (mut w, mut y) = (exact(&p, &g), exact(&slope, &g));
    let mut n = 1;
    loop {
        let z = y.sub(&w.derivative(v));
        if z.is_zero() {
            for f in split_square_free(&w.normalized(), v, env)? {
                push_factor(out, f, n * power);
            }
            return Ok(());
        }
        let g = w.gcd(&z, env)?;
        for f in split_square_free(&g, v, env)? {
            push_factor(out, f, n * power);
        }
        w = exact(&w, &g);
        y = exact(&z, &g);
        n += 1;
    }
}

/// The irreducible factors of a square-free polynomial that is primitive in `v`.
fn split_square_free(p: &Poly, v: usize, env: &mut Env) -> Result<Vec<Poly>> {
    env.charge(p.len() as u64)?;
    let c = p.coefficients(v);
    match c.len() {
        0 | 1 => return Ok(Vec::new()),
        2 => return Ok(vec![p.clone()]),
        // A quadratic splits exactly when its discriminant is a square.
        3 => {
            let discriminant = c[1].mul(&c[1]).sub(&c[0].mul(&c[2]).scale(&BigRat::from_i64(4)));
            let Some(root) = discriminant.sqrt() else { return Ok(vec![p.clone()]) };
            let one = c[2].scale(&BigRat::from_i64(2)).mul(&Poly::var(v)).add(&c[1]).sub(&root);
            let g = one.gcd(p, env)?;
            let other = p.div_exact(&g).unwrap_or_else(Poly::one);
            return Ok([g, other].into_iter().filter(|f| !f.is_constant()).collect());
        }
        _ => {}
    }
    let variables = p.variables();
    if variables.len() == 1 {
        let dense = c.iter().filter_map(Poly::as_constant).map(|c| c.num().clone()).collect::<Vec<_>>();
        let factors = factor_integer(&dense, env)?;
        return Ok(factors.into_iter().map(|f| from_dense(&f, v)).collect());
    }
    // A homogeneous polynomial factors as it does with one variable set to 1.
    let total = |m: &Monomial| m.iter().sum::<u32>();
    let degree = p.terms.keys().next().map_or(0, total);
    if p.terms.keys().all(|m| total(m) == degree) {
        let last = *variables.iter().max_by_key(|&&u| (u != v, u)).unwrap_or(&v);
        let flat = p.substitute(last, &Poly::one());
        let mut factors = Vec::new();
        factor_into(&flat, 1, &mut factors, env)?;
        let raised = |f: &Poly| {
            let n = f.terms.keys().map(total).max().unwrap_or(0);
            let mut out = Poly::zero();
            for (m, c) in &f.terms {
                let mut m = m.clone();
                m.resize(m.len().max(last + 1), 0);
                m[last] += n - total(&trimmed(m.clone()));
                out.add_term(trimmed(m), c.clone());
            }
            out
        };
        return Ok(factors.iter().map(|f| raised(&f.0)).collect());
    }
    kronecker(p, &variables, env)
}

/// Factors through one variable: `x_i` becomes `x^(d^i)`, whose powers spell the exponents of the others in base `d`.
fn kronecker(p: &Poly, variables: &[usize], env: &mut Env) -> Result<Vec<Poly>> {
    let d = variables.iter().map(|&v| p.degree(v)).max().unwrap_or(0) as usize + 1;
    let size = d.checked_pow(variables.len() as u32).filter(|&n| n <= 4096);
    let Some(size) = size else {
        return Err(MathsError::NoAnswer("the polynomial is too large to factor".into()));
    };
    let mut dense = vec![BigInt::zero(); size];
    for (m, c) in &p.terms {
        let at: usize = variables.iter().rev().fold(0, |at, &v| at * d + exponent(m, v) as usize);
        dense[at] = c.num().clone();
    }
    trim(&mut dense);
    let back = |f: &[BigInt]| {
        let mut out = Poly::zero();
        for (i, c) in f.iter().enumerate() {
            let (mut rest, mut m) = (i, Vec::new());
            for &v in variables {
                if m.len() <= v {
                    m.resize(v + 1, 0);
                }
                m[v] = (rest % d) as u32;
                rest /= d;
            }
            out.add_term(trimmed(m), BigRat::from_int(c.clone()));
        }
        out.normalized()
    };
    // The image need not be square-free though p is.
    let mut images = Vec::new();
    let mut image = Vec::new();
    factor_into(&from_dense(&dense, 0), 1, &mut image, env)?;
    for (f, n) in image {
        let f: Vec<BigInt> = f.univariate(0).unwrap_or_default().iter().map(|c| c.num().clone()).collect();
        (0..n).for_each(|_| images.push(f.clone()));
    }
    let mut rest = p.clone();
    let mut out = Vec::new();
    let mut size = 1;
    while size * 2 <= images.len() {
        let mut found = None;
        for_subsets(images.len(), size, &mut |chosen| {
            env.charge(64)?;
            let product = chosen.iter().fold(vec![BigInt::one()], |acc, &i| dense_mul(&acc, &images[i]));
            let candidate = back(&product);
            if let Some(q) = (!candidate.is_constant()).then(|| rest.div_exact(&candidate)).flatten() {
                found = Some((candidate, q, chosen.to_vec()));
                return Ok(true);
            }
            Ok(false)
        })?;
        match found {
            Some((f, q, used)) => {
                out.push(f);
                rest = q;
                images = images.into_iter().enumerate().filter(|(i, _)| !used.contains(i)).map(|p| p.1).collect();
            }
            None => size += 1,
        }
    }
    if !rest.is_constant() {
        out.push(rest.normalized());
    }
    Ok(out)
}

/// Calls `f` with each `k`-subset of `0..n` until it answers true.
fn for_subsets(n: usize, k: usize, f: &mut dyn FnMut(&[usize]) -> Result<bool>) -> Result<()> {
    let mut at: Vec<usize> = (0..k).collect();
    if k > n {
        return Ok(());
    }
    loop {
        if f(&at)? {
            return Ok(());
        }
        let Some(i) = (0..k).rev().find(|&i| at[i] != i + n - k) else { return Ok(()) };
        at[i] += 1;
        for j in i + 1..k {
            at[j] = at[j - 1] + 1;
        }
    }
}

fn from_dense(c: &[BigInt], v: usize) -> Poly {
    let mut out = Poly::zero();
    for (n, c) in c.iter().enumerate() {
        out = out.add(&Poly::var_pow(v, n as u32).scale(&BigRat::from_int(c.clone())));
    }
    out
}

fn trim(p: &mut Vec<BigInt>) {
    while p.last().is_some_and(BigInt::is_zero) {
        p.pop();
    }
}

fn dense_mul(a: &[BigInt], b: &[BigInt]) -> Vec<BigInt> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![BigInt::zero(); a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            out[i + j] = &out[i + j] + &(x * y);
        }
    }
    out
}

/// Polynomials modulo a prime, dense from the constant up.
struct Modular {
    p: BigInt,
}

impl Modular {
    fn reduce(&self, mut a: Vec<BigInt>) -> Vec<BigInt> {
        for c in &mut a {
            *c = c.rem_euclid(&self.p);
        }
        trim(&mut a);
        a
    }

    fn inverse(&self, a: &BigInt) -> BigInt {
        a.extended_gcd(&self.p).1.rem_euclid(&self.p)
    }

    fn monic(&self, a: &[BigInt]) -> Vec<BigInt> {
        let Some(lead) = a.last() else { return Vec::new() };
        let k = self.inverse(lead);
        self.reduce(a.iter().map(|c| c * &k).collect())
    }

    fn div_rem(&self, a: &[BigInt], b: &[BigInt]) -> (Vec<BigInt>, Vec<BigInt>) {
        let (mut r, n) = (a.to_vec(), b.len());
        if r.len() < n {
            return (Vec::new(), r);
        }
        let k = self.inverse(&b[n - 1]);
        let mut q = vec![BigInt::zero(); r.len() - n + 1];
        for i in (0..q.len()).rev() {
            let c = (&r[i + n - 1] * &k).rem_euclid(&self.p);
            if !c.is_zero() {
                for (j, x) in b.iter().enumerate() {
                    r[i + j] = (&r[i + j] - &(&c * x)).rem_euclid(&self.p);
                }
            }
            q[i] = c;
        }
        trim(&mut r);
        (q, r)
    }

    fn mul_mod(&self, a: &[BigInt], b: &[BigInt], m: &[BigInt]) -> Vec<BigInt> {
        self.div_rem(&self.reduce(dense_mul(a, b)), m).1
    }

    fn gcd(&self, a: &[BigInt], b: &[BigInt]) -> Vec<BigInt> {
        let (mut a, mut b) = (a.to_vec(), b.to_vec());
        while !b.is_empty() {
            let r = self.div_rem(&a, &b).1;
            a = std::mem::replace(&mut b, r);
        }
        self.monic(&a)
    }

    fn pow_mod(&self, a: &[BigInt], e: &BigInt, m: &[BigInt], env: &mut Env) -> Result<Vec<BigInt>> {
        let mut out = vec![BigInt::one()];
        for i in (0..e.bit_len()).rev() {
            env.charge((m.len() * m.len()) as u64)?;
            out = self.mul_mod(&out, &out, m);
            let word = e.magnitude()[i / 32];
            if word >> (i % 32) & 1 == 1 {
                out = self.mul_mod(&out, a, m);
            }
        }
        Ok(out)
    }

    fn sub(&self, a: &[BigInt], b: &[BigInt]) -> Vec<BigInt> {
        let zero = BigInt::zero();
        self.reduce((0..a.len().max(b.len())).map(|i| a.get(i).unwrap_or(&zero) - b.get(i).unwrap_or(&zero)).collect())
    }

    /// The monic irreducible factors of a monic square-free polynomial (Cantor and Zassenhaus).
    fn factor(&self, f: &[BigInt], env: &mut Env) -> Result<Vec<Vec<BigInt>>> {
        let mut out = Vec::new();
        let mut rest = f.to_vec();
        let x = vec![BigInt::zero(), BigInt::one()];
        let mut power = x.clone();
        let mut d = 1;
        while rest.len() > 2 * d {
            power = self.pow_mod(&power, &self.p, &rest, env)?;
            let g = self.gcd(&rest, &self.sub(&power, &x));
            if g.len() > 1 {
                self.equal_degree(&g, d, &mut out, env)?;
                rest = self.div_rem(&rest, &g).0;
                power = self.div_rem(&power, &rest).1;
            }
            d += 1;
        }
        if rest.len() > 1 {
            out.push(self.monic(&rest));
        }
        Ok(out)
    }

    /// Splits a product of irreducible factors that all have degree `d`.
    fn equal_degree(&self, f: &[BigInt], d: usize, out: &mut Vec<Vec<BigInt>>, env: &mut Env) -> Result<()> {
        let mut pending = vec![f.to_vec()];
        let mut seed = 1i64;
        while let Some(f) = pending.pop() {
            if f.len() == d + 1 {
                out.push(f);
                continue;
            }
            loop {
                // Any polynomial splits f with a chance of one half; a fixed sequence keeps answers repeatable.
                seed += 1;
                let mut state = BigInt::from_i64(seed);
                let trial: Vec<BigInt> = (0..f.len() - 1)
                    .map(|_| {
                        state = (&(&state * &state) + &BigInt::from_i64(seed * 2 + 1)).rem_euclid(&self.p);
                        state.clone()
                    })
                    .collect();
                let trial = self.reduce(trial);
                // The exponent (p^d - 1) / 2 as the product of p^i, then (p - 1) / 2.
                let mut t = trial.clone();
                let mut conjugate = trial;
                for _ in 1..d {
                    conjugate = self.pow_mod(&conjugate, &self.p, &f, env)?;
                    t = self.mul_mod(&t, &conjugate, &f);
                }
                let half = &(&self.p - &BigInt::one()) >> 1usize;
                let t = self.pow_mod(&t, &half, &f, env)?;
                let g = self.gcd(&f, &self.sub(&t, &[BigInt::one()]));
                if g.len() > 1 && g.len() < f.len() {
                    pending.push(self.div_rem(&f, &g).0);
                    pending.push(g);
                    break;
                }
            }
        }
        Ok(())
    }
}

fn is_probable_prime(n: &BigInt) -> bool {
    let one = BigInt::one();
    let minus_one = n - &one;
    let twos = minus_one.trailing_zeros();
    let odd = &minus_one >> twos;
    [2i64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37].iter().all(|&a| {
        let a = BigInt::from_i64(a);
        if (n % &a).is_zero() {
            return *n == a;
        }
        let Some(mut x) = a.mod_pow(&odd, n) else { return false };
        if x == one || x == minus_one {
            return true;
        }
        (1..twos).any(|_| {
            x = (&x * &x).rem_euclid(n);
            x == minus_one
        })
    })
}

/// The irreducible factors of a square-free primitive integer polynomial of degree 1 or more.
fn factor_integer(f: &[BigInt], env: &mut Env) -> Result<Vec<Vec<BigInt>>> {
    let n = f.len() - 1;
    if n <= 1 {
        return Ok(vec![f.to_vec()]);
    }
    // Mignotte: a factor's coefficients stay below 2^n |f|, times the leading coefficient the search multiplies by.
    let norm = f.iter().fold(BigInt::zero(), |s, c| &s + &c.abs());
    let bound = &(&norm * &f[n].abs()) << (n + 2);
    // One prime beyond the bound does without lifting. Of a few, the one with the fewest factors.
    let mut best: Option<(Modular, Vec<Vec<BigInt>>)> = None;
    let mut candidate = &bound + &BigInt::from_i64(if bound.is_even() { 1 } else { 2 });
    let mut tried = 0;
    while tried < 3 {
        env.charge(candidate.bit_len() as u64)?;
        if is_probable_prime(&candidate) {
            let m = Modular { p: candidate.clone() };
            let g = m.monic(f);
            let slope = m.reduce(g.iter().enumerate().skip(1).map(|(i, c)| c * &BigInt::from_i64(i as i64)).collect());
            if g.len() == f.len() && m.gcd(&g, &slope).len() == 1 {
                let factors = m.factor(&g, env)?;
                tried += 1;
                if factors.len() == 1 {
                    return Ok(vec![f.to_vec()]);
                }
                if best.as_ref().is_none_or(|b| factors.len() < b.1.len()) {
                    best = Some((m, factors));
                }
            }
        }
        candidate = &candidate + &BigInt::from_i64(2);
    }
    let Some((m, mut parts)) = best else { return Ok(vec![f.to_vec()]) };
    let half = &m.p >> 1usize;
    let (mut rest, mut out) = (f.to_vec(), Vec::new());
    let mut size = 1;
    while size * 2 <= parts.len() {
        let mut found = None;
        let lead = rest[rest.len() - 1].clone();
        for_subsets(parts.len(), size, &mut |chosen| {
            env.charge((n * size) as u64)?;
            // The constant term rules out nearly every wrong choice.
            let symmetric = |c: BigInt| if c > half { &c - &m.p } else { c };
            let constant = symmetric(chosen.iter().fold(lead.clone(), |c, &i| (&c * &parts[i][0]).rem_euclid(&m.p)));
            if !constant.is_zero() && !(&(&rest[0] * &lead) % &constant).is_zero() {
                return Ok(false);
            }
            let product = chosen.iter().fold(vec![lead.clone()], |acc, &i| m.reduce(dense_mul(&acc, &parts[i])));
            let candidate = primitive(product.into_iter().map(symmetric).collect());
            if let Some(q) = integer_quotient(&rest, &candidate) {
                found = Some((candidate, q, chosen.to_vec()));
                return Ok(true);
            }
            Ok(false)
        })?;
        match found {
            Some((g, q, used)) => {
                out.push(g);
                rest = q;
                parts = parts.into_iter().enumerate().filter(|(i, _)| !used.contains(i)).map(|p| p.1).collect();
            }
            None => size += 1,
        }
    }
    if rest.len() > 1 {
        out.push(rest);
    }
    Ok(out)
}

fn primitive(mut p: Vec<BigInt>) -> Vec<BigInt> {
    trim(&mut p);
    let g = p.iter().fold(BigInt::zero(), |g, c| g.gcd(c));
    if g.is_zero() {
        return p;
    }
    let g = if p.last().is_some_and(BigInt::is_negative) { -g } else { g };
    p.iter().map(|c| c.div_rem(&g).0).collect()
}

fn integer_quotient(a: &[BigInt], b: &[BigInt]) -> Option<Vec<BigInt>> {
    let (mut r, n) = (a.to_vec(), b.len());
    if r.len() < n || n < 2 {
        return None;
    }
    let mut q = vec![BigInt::zero(); r.len() - n + 1];
    for i in (0..q.len()).rev() {
        let (c, left) = r[i + n - 1].div_rem(&b[n - 1]);
        if !left.is_zero() {
            return None;
        }
        for (j, x) in b.iter().enumerate() {
            r[i + j] = &r[i + j] - &(&c * x);
        }
        q[i] = c;
    }
    r.iter().all(BigInt::is_zero).then_some(q)
}

/// A quotient of polynomials in lowest terms; the denominator is normalized.
#[derive(Clone, Debug, PartialEq)]
pub struct Ratio {
    pub num: Poly,
    pub den: Poly,
}

impl Ratio {
    pub fn zero() -> Ratio {
        Ratio::poly(Poly::zero())
    }

    pub fn one() -> Ratio {
        Ratio::poly(Poly::one())
    }

    pub fn poly(num: Poly) -> Ratio {
        Ratio { num, den: Poly::one() }
    }

    pub fn new(num: Poly, den: Poly, env: &mut Env) -> Result<Ratio> {
        if den.is_zero() {
            return Err(MathsError::DivisionByZero);
        }
        if num.is_zero() {
            return Ok(Ratio::zero());
        }
        let g = num.gcd(&den, env)?;
        let (num, den) = match (num.div_exact(&g), den.div_exact(&g)) {
            (Some(n), Some(d)) => (n, d),
            _ => (num, den),
        };
        let k = den.rational_content().recip()?;
        Ok(Ratio { num: num.scale(&k), den: den.scale(&k) })
    }

    pub fn is_zero(&self) -> bool {
        self.num.is_zero()
    }

    pub fn add(&self, o: &Ratio, env: &mut Env) -> Result<Ratio> {
        if self.den == o.den {
            return Ratio::new(self.num.add(&o.num), self.den.clone(), env);
        }
        env.charge((self.num.len() * o.den.len() + o.num.len() * self.den.len()) as u64)?;
        Ratio::new(self.num.mul(&o.den).add(&o.num.mul(&self.den)), self.den.mul(&o.den), env)
    }

    pub fn neg(&self) -> Ratio {
        Ratio { num: self.num.neg(), den: self.den.clone() }
    }

    pub fn sub(&self, o: &Ratio, env: &mut Env) -> Result<Ratio> {
        self.add(&o.neg(), env)
    }

    pub fn mul(&self, o: &Ratio, env: &mut Env) -> Result<Ratio> {
        env.charge((self.num.len() * o.num.len() + o.den.len() * self.den.len()) as u64)?;
        Ratio::new(self.num.mul(&o.num), self.den.mul(&o.den), env)
    }

    pub fn recip(&self, env: &mut Env) -> Result<Ratio> {
        Ratio::new(self.den.clone(), self.num.clone(), env)
    }

    pub fn div(&self, o: &Ratio, env: &mut Env) -> Result<Ratio> {
        self.mul(&o.recip(env)?, env)
    }
}

/// Polynomials in one variable whose coefficients are quotients of polynomials in the others, from the constant up.
pub mod over_ratios {
    use super::*;

    pub type Dense = Vec<Ratio>;

    fn trimmed(mut p: Dense) -> Dense {
        while p.last().is_some_and(Ratio::is_zero) {
            p.pop();
        }
        p
    }

    /// `p` by powers of `v`, each coefficient over `den`.
    pub fn from_poly(p: &Poly, den: &Poly, v: usize, env: &mut Env) -> Result<Dense> {
        p.coefficients(v).into_iter().map(|c| Ratio::new(c, den.clone(), env)).collect()
    }

    pub fn add(a: &Dense, b: &Dense, env: &mut Env) -> Result<Dense> {
        let zero = Ratio::zero();
        let sum = (0..a.len().max(b.len())).map(|i| a.get(i).unwrap_or(&zero).add(b.get(i).unwrap_or(&zero), env)).collect::<Result<_>>()?;
        Ok(trimmed(sum))
    }

    pub fn mul(a: &Dense, b: &Dense, env: &mut Env) -> Result<Dense> {
        let mut out = vec![Ratio::zero(); (a.len() + b.len()).saturating_sub(1)];
        for (i, x) in a.iter().enumerate() {
            for (j, y) in b.iter().enumerate() {
                out[i + j] = out[i + j].add(&x.mul(y, env)?, env)?;
            }
        }
        Ok(trimmed(out))
    }

    pub fn div_rem(a: &Dense, b: &Dense, env: &mut Env) -> Result<(Dense, Dense)> {
        let Some(lead) = b.last() else { return Err(MathsError::DivisionByZero) };
        let (mut r, n) = (a.clone(), b.len());
        if r.len() < n {
            return Ok((Vec::new(), r));
        }
        let k = lead.recip(env)?;
        let mut q = vec![Ratio::zero(); r.len() - n + 1];
        for i in (0..q.len()).rev() {
            let c = r[i + n - 1].mul(&k, env)?;
            if !c.is_zero() {
                for (j, x) in b.iter().enumerate() {
                    r[i + j] = r[i + j].sub(&c.mul(x, env)?, env)?;
                }
            }
            q[i] = c;
        }
        Ok((trimmed(q), trimmed(r)))
    }

    /// `s` with `s a = 1` modulo `m`, for coprime `a` and `m`.
    pub fn inverse_mod(a: &Dense, m: &Dense, env: &mut Env) -> Result<Dense> {
        let (mut r0, mut r1) = (m.clone(), div_rem(a, m, env)?.1);
        let (mut s0, mut s1): (Dense, Dense) = (Vec::new(), vec![Ratio::one()]);
        while r1.len() > 1 {
            let (q, r) = div_rem(&r0, &r1, env)?;
            let step = mul(&q, &s1, env)?;
            let next = add(&s0, &step.iter().map(Ratio::neg).collect(), env)?;
            (r0, r1) = (r1, r);
            (s0, s1) = (s1, next);
        }
        let Some(k) = r1.first() else { return Err(MathsError::NoAnswer("the polynomials have a common factor".into())) };
        let k = k.recip(env)?;
        s1.iter().map(|c| c.mul(&k, env)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn x() -> Poly {
        Poly::var(0)
    }
    fn y() -> Poly {
        Poly::var(1)
    }
    fn n(k: i64) -> Poly {
        Poly::int(k)
    }

    #[test]
    fn factors_multiply_back() {
        let env = &mut Env::new();
        let cyclotomic = |k: u32| Poly::var_pow(0, k).sub(&n(1));
        // The Swinnerton-Dyer polynomial of 2 and 3 splits modulo every prime but not over the rationals.
        let stubborn = Poly::var_pow(0, 4).sub(&Poly::var_pow(0, 2).scale(&BigRat::from_i64(10))).add(&n(1));
        let cases = [
            (cyclotomic(12), 6),
            (cyclotomic(15), 4),
            (stubborn, 1),
            (x().mul(&x()).sub(&y().mul(&y())), 2),
            (Poly::var_pow(0, 6).sub(&Poly::var_pow(1, 6)), 4),
            (x().mul(&y()).add(&n(1)).mul(&Poly::var_pow(0, 3).add(&y()).add(&n(2))).mul(&x().add(&Poly::var_pow(1, 3)).add(&n(1))), 3),
        ];
        for (p, count) in cases {
            let (front, factors) = p.factor(env).unwrap();
            assert_eq!(factors.len(), count, "{factors:?}");
            let back = factors.iter().fold(Poly::constant(front), |acc, (f, k)| acc.mul(&f.pow(*k, env).unwrap()));
            assert_eq!(back, p);
        }
    }

    #[test]
    fn a_common_factor_is_found_in_several_variables() {
        let env = &mut Env::new();
        let g = x().mul(&y()).add(&n(3));
        let (a, b) = (g.mul(&x().sub(&y())), g.mul(&x().add(&y())).scale(&BigRat::from_i64(7)));
        assert_eq!(a.gcd(&b, env).unwrap(), g);
        assert_eq!(g.mul(&g).sqrt(), Some(g.clone()));
        assert_eq!(g.sqrt(), None);
    }

    #[test]
    fn repeated_factors_keep_their_powers() {
        let env = &mut Env::new();
        let p = x().sub(&n(1)).pow(3, env).unwrap().mul(&x().add(&n(2)).pow(2, env).unwrap()).scale(&BigRat::from_ratio(-3, 2).unwrap());
        let (front, factors) = p.factor(env).unwrap();
        assert_eq!(front, BigRat::from_ratio(-3, 2).unwrap());
        assert_eq!(factors.iter().map(|f| f.1).collect::<Vec<_>>(), [3, 2]);
    }
}
