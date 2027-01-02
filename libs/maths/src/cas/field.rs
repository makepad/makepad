//! Expressions as quotients of polynomials: what is not a sum, a product or a whole power becomes a variable (a kernel),
//! with the relations it obeys (`sqrt(2)**2` is 2, `I^2` is -1).

use crate::cas::poly::{Poly, Ratio};
use crate::error::Result;
use crate::expr::arith::{divide, plus, power, times};
use crate::expr::value::{is_constant, split_coefficient, split_power};
use crate::expr::{Condition, Env, Expr};
use crate::num::{BigInt, BigRat};
use std::collections::HashMap;

/// `kernel^degree` is `num / den`.
#[derive(Clone)]
struct Relation {
    kernel: usize,
    degree: u32,
    num: Poly,
    den: Poly,
}

/// The kernels of the expressions read so far, by number.
#[derive(Default)]
pub struct Field {
    kernels: Vec<Expr>,
    index: HashMap<Expr, usize>,
    relations: Vec<Relation>,
    /// For a base and a symbolic exponent (or none): the common denominator of the exponents they occur with.
    roots: HashMap<(Expr, Option<Expr>), i64>,
    /// Whether `sin(x)**2` reduces to `1 - cos(x)**2`.
    trig: bool,
    /// Whether a denominator is a kernel of its own instead of part of the quotient.
    opaque_inverses: bool,
    /// Each denominator met on the way, also one that cancelled later.
    poles: Vec<Poly>,
}

fn lcm(a: i64, b: i64) -> i64 {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    (a / x.max(1)).saturating_mul(b)
}

/// The rational number and the symbolic rest of each term of an exponent.
fn exponent_terms(e: &Expr) -> Vec<(BigRat, Option<Expr>)> {
    let terms = e.args_of("Plus").unwrap_or(std::slice::from_ref(e));
    terms
        .iter()
        .map(|t| match (t.as_rat(), split_coefficient(t)) {
            (Some(r), _) => (r, None),
            (None, (Some(c), rest)) => match c.as_rat() {
                Some(r) => (r, Some(if let [only] = rest { only.clone() } else { Expr::call("Times", rest.to_vec()) })),
                None => (BigRat::one(), Some(t.clone())),
            },
            _ => (BigRat::one(), Some(t.clone())),
        })
        .collect()
}

/// The prime factors of a small radicand, and what is left of a large one: roots of different primes are independent.
pub(crate) fn radicand_parts(n: &BigInt) -> Vec<(BigInt, u32)> {
    let (mut rest, mut out) = (n.clone(), Vec::new());
    for p in 2..1000i64 {
        let prime = BigInt::from_i64(p);
        if &prime * &prime > rest {
            break;
        }
        let mut k = 0;
        loop {
            let (q, r) = rest.div_rem(&prime);
            if !r.is_zero() {
                break;
            }
            rest = q;
            k += 1;
        }
        if k > 0 {
            out.push((prime, k));
        }
    }
    if rest != BigInt::one() {
        out.push((rest, 1));
    }
    out
}

impl Field {
    /// A field that knows the roots in `exprs`, so `x^(1/2)` and `x^(1/3)` are powers of one kernel.
    pub fn new(exprs: &[&Expr]) -> Field {
        let mut f = Field::default();
        exprs.iter().for_each(|e| f.scan(e));
        f
    }

    /// Also reduces squares of sines, for deciding whether an expression is zero.
    pub fn with_trig(mut self) -> Field {
        self.trig = true;
        self
    }

    /// Leaves denominators alone: every quotient is a polynomial.
    pub fn with_opaque_inverses(mut self) -> Field {
        self.opaque_inverses = true;
        self
    }

    fn scan(&mut self, e: &Expr) {
        if let Some([base, exponent]) = e.args_of("Power") {
            for (r, symbolic) in exponent_terms(exponent) {
                let den = r.den().to_i64().unwrap_or(1);
                let mut note = |base: Expr| {
                    let known = self.roots.entry((base, symbolic.clone())).or_insert(1);
                    *known = lcm(*known, den);
                };
                match base {
                    Expr::Int(n) if n.is_positive() => radicand_parts(n).into_iter().for_each(|p| note(Expr::Int(p.0))),
                    _ => note(base.clone()),
                }
            }
        }
        e.any_child(&mut |c| {
            self.scan(c);
            false
        });
    }

    pub fn kernels(&self) -> &[Expr] {
        &self.kernels
    }

    /// The number of the variable that stands for `e`.
    pub fn kernel(&mut self, e: &Expr) -> usize {
        if let Some(&i) = self.index.get(e) {
            return i;
        }
        let i = self.kernels.len();
        self.kernels.push(e.clone());
        self.index.insert(e.clone(), i);
        if e.is_sym("I") {
            self.relations.push(Relation { kernel: i, degree: 2, num: Poly::int(-1), den: Poly::one() });
        }
        if let Some([x]) = e.args_of("Sin").filter(|_| self.trig) {
            let c = self.kernel(&Expr::call("Cos", [x.clone()]));
            self.relations.push(Relation { kernel: i, degree: 2, num: Poly::one().sub(&Poly::var_pow(c, 2)), den: Poly::one() });
        }
        i
    }

    pub fn find(&self, e: &Expr) -> Option<usize> {
        self.index.get(e).copied()
    }

    /// The expression as a quotient in lowest terms.
    pub fn ratio(&mut self, e: &Expr, env: &mut Env) -> Result<Ratio> {
        env.deeper(2, |env| self.ratio_inside(e, env))
    }

    fn ratio_inside(&mut self, e: &Expr, env: &mut Env) -> Result<Ratio> {
        env.charge(1)?;
        if let Some(r) = e.as_rat() {
            return Ok(Ratio::poly(Poly::constant(r)));
        }
        if let Some(terms) = e.args_of("Plus") {
            let mut sum = Ratio::zero();
            for t in terms {
                sum = sum.add(&self.ratio(t, env)?, env)?;
            }
            return self.reduce(sum, env);
        }
        if let Some(factors) = e.args_of("Times") {
            let mut product = Ratio::one();
            for f in factors {
                product = product.mul(&self.ratio(f, env)?, env)?;
            }
            return self.reduce(product, env);
        }
        let Some([base, exponent]) = e.args_of("Power") else {
            return Ok(Ratio::poly(Poly::var(self.kernel(e))));
        };
        let mut out = Ratio::one();
        for (r, symbolic) in exponent_terms(exponent) {
            let bases = match base {
                Expr::Int(n) if n.is_positive() && !(r.is_integer() && symbolic.is_none()) => radicand_parts(n),
                _ => vec![(BigInt::zero(), 1)],
            };
            for (part, multiplicity) in bases {
                let base = if part.is_zero() { base.clone() } else { Expr::Int(part) };
                let q = self.roots.get(&(base.clone(), symbolic.clone())).copied().unwrap_or(1).max(r.den().to_i64().unwrap_or(1));
                let times = &(&r * &BigRat::from_i64(q)) * &BigRat::from_i64(i64::from(multiplicity));
                let Some(n) = Some(&times).filter(|t| t.is_integer()).and_then(|t| t.num().to_i64()).filter(|n| n.abs() < 1 << 20) else {
                    let whole = Poly::var(self.kernel(e));
                    return Ok(Ratio::poly(whole));
                };
                if n < 0 && symbolic.is_none() && self.opaque_inverses {
                    let inverse = power(base.clone(), Expr::ratio(-1, q))?;
                    let Some(c) = inverse.as_rat() else {
                        let kernel = Poly::var(self.kernel(&inverse));
                        out = out.mul(&Ratio::poly(kernel.pow(n.unsigned_abs() as u32, env)?), env)?;
                        continue;
                    };
                    out = out.mul(&Ratio::poly(Poly::constant(c.pow(-n as i32)?)), env)?;
                    continue;
                }
                let root = if q == 1 && symbolic.is_none() { self.ratio(&base, env)? } else { Ratio::poly(Poly::var(self.root(&base, symbolic.as_ref(), q, env)?)) };
                let raised = Ratio { num: root.num.pow(n.unsigned_abs() as u32, env)?, den: root.den.pow(n.unsigned_abs() as u32, env)? };
                let raised = if n < 0 {
                    self.pole(&root.num);
                    raised.recip(env)?
                } else {
                    raised
                };
                let raised = self.reduce(raised, env)?;
                out = out.mul(&raised, env)?;
            }
        }
        self.reduce(out, env)
    }

    /// The kernel `base^(symbolic / q)`.
    fn root(&mut self, base: &Expr, symbolic: Option<&Expr>, q: i64, env: &mut Env) -> Result<usize> {
        let part = Expr::ratio(1, q);
        let exponent = match symbolic {
            Some(s) => times([part, s.clone()])?,
            None => part,
        };
        let e = Expr::call("Power", [base.clone(), exponent]);
        if let Some(i) = self.find(&e) {
            return Ok(i);
        }
        let i = self.kernel(&e);
        if symbolic.is_none() {
            let value = self.ratio(base, env)?;
            self.relations.push(Relation { kernel: i, degree: q as u32, num: value.num, den: value.den });
        }
        Ok(i)
    }

    fn pole(&mut self, p: &Poly) {
        if !p.is_constant() && !self.poles.contains(p) {
            self.poles.push(p.clone());
        }
    }

    /// Applies the relations until no kernel stands to a power it has a value for.
    fn reduce(&mut self, r: Ratio, env: &mut Env) -> Result<Ratio> {
        if self.relations.is_empty() {
            return Ok(r);
        }
        let (mut num, mut den) = (r.num, r.den);
        let mut changed = false;
        loop {
            let mut again = false;
            for relation in &self.relations {
                for side in 0..2 {
                    let p = if side == 0 { &num } else { &den };
                    if p.degree(relation.kernel) < relation.degree {
                        continue;
                    }
                    let (value, scale) = apply(p, relation, env)?;
                    // The scale moves to the other side.
                    if side == 0 {
                        (num, den) = (value, den.mul(&scale));
                    } else {
                        (num, den) = (num.mul(&scale), value);
                    }
                    again = true;
                }
            }
            if !again {
                break;
            }
            changed = true;
        }
        if changed { Ratio::new(num, den, env) } else { Ok(Ratio { num, den }) }
    }

    pub fn poly_expr(&self, p: &Poly) -> Result<Expr> {
        plus(p.terms().map(|(m, c)| self.term_expr(m, c)).collect::<Result<Vec<_>>>()?)
    }

    fn term_expr(&self, m: &[u32], c: &BigRat) -> Result<Expr> {
        let mut factors = vec![Expr::rat(c.clone())];
        for (v, &n) in m.iter().enumerate().filter(|p| *p.1 > 0) {
            factors.push(power(self.kernels[v].clone(), Expr::int(i64::from(n)))?);
        }
        times(factors)
    }

    pub fn ratio_expr(&self, r: &Ratio) -> Result<Expr> {
        divide(self.poly_expr(&r.num)?, self.poly_expr(&r.den)?)
    }

    /// Conditions for every pole met that the final denominator does not show.
    pub fn conditions(&self, den: &Poly, env: &mut Env) -> Result<Vec<Condition>> {
        let mut out = Vec::new();
        for pole in &self.poles {
            for (f, _) in pole.factor(env)?.1 {
                if den.div_exact(&f).is_none() {
                    let condition = self.nonzero(&f)?;
                    if !out.contains(&condition) {
                        out.push(condition);
                    }
                }
            }
        }
        Ok(out)
    }

    /// `f ≠ 0`, as `x ≠ a` when `f` is linear in a variable.
    pub fn nonzero(&self, f: &Poly) -> Result<Condition> {
        let linear = f
            .variables()
            .into_iter()
            .filter(|&v| f.degree(v) == 1 && matches!(&self.kernels[v], Expr::Sym(s) if !is_constant(s.name())))
            .filter_map(|v| Some((v, f.coefficients(v)[1].as_constant()?)))
            .max_by(|a, b| self.kernels[a.0].cmp(&self.kernels[b.0]));
        match linear {
            Some((v, k)) => {
                let value = f.coefficients(v)[0].scale(&-k.recip()?);
                Ok(Condition::Neq(self.kernels[v].clone(), self.poly_expr(&value)?))
            }
            None => Ok(Condition::Neq(self.poly_expr(f)?, Expr::zero())),
        }
    }
}

/// `p` with `kernel^degree` replaced, times `den^k` for the returned `den^k`.
fn apply(p: &Poly, r: &Relation, env: &mut Env) -> Result<(Poly, Poly)> {
    let c = p.coefficients(r.kernel);
    let most = (c.len() as u32 - 1) / r.degree;
    let mut out = Poly::zero();
    for (n, c) in c.iter().enumerate().filter(|c| !c.1.is_zero()) {
        let (whole, rest) = (n as u32 / r.degree, n as u32 % r.degree);
        let term = c.mul(&r.num.pow(whole, env)?).mul(&r.den.pow(most - whole, env)?).mul(&Poly::var_pow(r.kernel, rest));
        env.charge(term.len() as u64)?;
        out = out.add(&term);
    }
    Ok((out, r.den.pow(most, env)?))
}

/// Numerator and denominator as the expression shows them, without cancelling.
pub fn fraction_parts(e: &Expr) -> Result<(Expr, Expr)> {
    if let Expr::Rat(r) = e {
        return Ok((Expr::Int(r.num().clone()), Expr::Int(r.den().clone())));
    }
    let (mut over, mut under) = (Vec::new(), Vec::new());
    for f in e.args_of("Times").unwrap_or(std::slice::from_ref(e)) {
        if let Expr::Rat(r) = f {
            over.push(Expr::Int(r.num().clone()));
            under.push(Expr::Int(r.den().clone()));
            continue;
        }
        match split_power(f) {
            (base, Some(n)) if n.is_negative() || split_coefficient(n).0.is_some_and(Expr::is_negative) => under.push(power(base.clone(), crate::expr::arith::negate(n.clone()))?),
            _ => over.push(f.clone()),
        }
    }
    Ok((times(over)?, times(under)?))
}
