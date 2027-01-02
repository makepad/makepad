//! Derivatives, power series, limits, sums and products.

use crate::cas::simplify::{cancel, expand, is_identically_zero, polynomial_in, simplify, together, Assumptions};
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, times};
use crate::expr::numeric::{to_complex, NumProg};
use crate::expr::value::{split_coefficient, split_power};
use crate::expr::{Env, Expr, SymId};
use crate::num::{BigInt, BigRat, Interval};

fn bad<T>(message: impl Into<String>) -> Result<T> {
    Err(MathsError::Argument(message.into()))
}

fn no_answer<T>(message: impl Into<String>) -> Result<T> {
    Err(MathsError::NoAnswer(message.into()))
}

/// `name[x]`, evaluated.
pub(crate) fn call(env: &mut Env, name: &str, args: impl Into<Vec<Expr>>) -> Result<Expr> {
    env.apply(&Expr::sym(name), args.into())
}

fn two() -> Expr {
    Expr::int(2)
}

/// The derivative of a known function with respect to its argument `u`.
fn slope(env: &mut Env, f: &str, u: &Expr) -> Result<Option<Expr>> {
    let one = Expr::one;
    let square = |e: Expr| power(e, two());
    let u = || u.clone();
    Ok(Some(match f {
        "Sin" => call(env, "Cos", [u()])?,
        "Cos" => negate(call(env, "Sin", [u()])?),
        "Tan" => power(call(env, "Cos", [u()])?, Expr::int(-2))?,
        "Cot" => negate(power(call(env, "Sin", [u()])?, Expr::int(-2))?),
        "Sec" => times([call(env, "Sec", [u()])?, call(env, "Tan", [u()])?])?,
        "Csc" => negate(times([call(env, "Csc", [u()])?, call(env, "Cot", [u()])?])?),
        "ArcSin" => power(minus(one(), square(u())?)?, Expr::ratio(-1, 2))?,
        "ArcCos" => negate(power(minus(one(), square(u())?)?, Expr::ratio(-1, 2))?),
        "ArcTan" => divide(one(), plus([one(), square(u())?])?)?,
        "Sinh" => call(env, "Cosh", [u()])?,
        "Cosh" => call(env, "Sinh", [u()])?,
        "Tanh" => power(call(env, "Cosh", [u()])?, Expr::int(-2))?,
        "ArcSinh" => power(plus([one(), square(u())?])?, Expr::ratio(-1, 2))?,
        "ArcCosh" => times([power(minus(u(), one())?, Expr::ratio(-1, 2))?, power(plus([u(), one()])?, Expr::ratio(-1, 2))?])?,
        "ArcTanh" => divide(one(), minus(one(), square(u())?)?)?,
        "Log" => divide(one(), u())?,
        "Exp" => power(Expr::sym("E"), u())?,
        "CubeRoot" => times([Expr::ratio(1, 3), power(call(env, "CubeRoot", [u()])?, Expr::int(-2))?])?,
        "Abs" => call(env, "Sign", [u()])?,
        "Sign" | "Floor" | "Ceiling" | "Round" => Expr::zero(),
        _ => return Ok(crate::stdlib::derivative(f).map(|d| d(&u())).transpose()?),
    }))
}

/// The derivative of `e` with respect to `x`.
pub fn derivative(env: &mut Env, e: &Expr, x: SymId) -> Result<Expr> {
    env.deeper(1, |env| derivative_inside(env, e, x))
}

fn derivative_inside(env: &mut Env, e: &Expr, x: SymId) -> Result<Expr> {
    env.charge(1)?;
    if e.as_sym() == Some(x) {
        return Ok(Expr::one());
    }
    if e.is_free_of(x) {
        return Ok(Expr::zero());
    }
    if let Some(items) = e.items() {
        return Ok(Expr::list(items.iter().map(|i| derivative(env, i, x)).collect::<Result<Vec<_>>>()?));
    }
    let unknown = |e: &Expr| Expr::call("D", [e.clone(), Expr::Sym(x)]);
    let Expr::Call(head, args) = e else { return Ok(unknown(e)) };
    match (e.as_call().map_or("", |c| c.0), &args[..]) {
        ("Plus", terms) => plus(terms.iter().map(|t| derivative(env, t, x)).collect::<Result<Vec<_>>>()?),
        ("Equal", sides) => Ok(Expr::call("Equal", sides.iter().map(|t| derivative(env, t, x)).collect::<Result<Vec<_>>>()?)),
        ("Times", factors) => {
            let mut out = Vec::new();
            for (i, f) in factors.iter().enumerate() {
                let d = derivative(env, f, x)?;
                if !d.is_zero() {
                    out.push(times(factors.iter().enumerate().map(|(j, g)| if i == j { d.clone() } else { g.clone() }))?);
                }
            }
            plus(out)
        }
        ("Power", [base, n]) => {
            if n.is_free_of(x) {
                let d = derivative(env, base, x)?;
                return times([n.clone(), power(base.clone(), minus(n.clone(), Expr::one())?)?, d]);
            }
            let dn = derivative(env, n, x)?;
            if base.is_sym("E") {
                return times([e.clone(), dn]);
            }
            let log = call(env, "Log", [base.clone()])?;
            let db = derivative(env, base, x)?;
            times([e.clone(), plus([times([dn, log])?, times([n.clone(), db, power(base.clone(), Expr::int(-1))?])?])?])
        }
        ("Log", [b, u]) => {
            let quotient = divide(call(env, "Log", [u.clone()])?, call(env, "Log", [b.clone()])?)?;
            derivative(env, &quotient, x)
        }
        ("ArcTan", [a, b]) => {
            let (da, db) = (derivative(env, a, x)?, derivative(env, b, x)?);
            let size = plus([power(a.clone(), two())?, power(b.clone(), two())?])?;
            divide(minus(times([a.clone(), db])?, times([b.clone(), da])?)?, size)
        }
        ("Piecewise", [cases, rest @ ..]) => {
            let mut out = Vec::new();
            for case in cases.items().unwrap_or_default().iter() {
                let Some([value, test]) = case.args_of("List") else { return Ok(unknown(e)) };
                out.push(Expr::list([derivative(env, value, x)?, test.clone()]));
            }
            let mut all = vec![Expr::list(out)];
            all.extend(rest.iter().map(|r| derivative(env, r, x)).collect::<Result<Vec<_>>>()?);
            Ok(Expr::call("Piecewise", all))
        }
        ("If", [test, a, b]) => Ok(Expr::call("If", [test.clone(), derivative(env, a, x)?, derivative(env, b, x)?])),
        // The fundamental theorem, with Leibniz' rule for the limits.
        ("Integrate", [f, spec]) => match (spec.as_sym(), spec.args_of("List")) {
            (Some(t), _) if t == x => Ok(f.clone()),
            (_, Some([Expr::Sym(t), a, b])) if *t != x => {
                let inside = derivative(env, f, x)?;
                let inside = if inside.is_zero() { inside } else { Expr::call("Integrate", [inside, spec.clone()]) };
                let (da, db) = (derivative(env, a, x)?, derivative(env, b, x)?);
                let (fa, fb) = (env.substitute(f, *t, a)?, env.substitute(f, *t, b)?);
                plus([inside, times([fb, db])?, negate(times([fa, da])?)])
            }
            _ => Ok(unknown(e)),
        },
        (f, [u]) if !f.is_empty() => {
            let du = derivative(env, u, x)?;
            let outer = match slope(env, f, u)? {
                Some(d) => d,
                None => Expr::Call(Box::new(Expr::Call(Box::new(Expr::call("Derivative", [Expr::one()])), [Expr::sym(f)].into())), [u.clone()].into()),
            };
            times([outer, du])
        }
        // f'[u] and its successors.
        ("", [u]) => {
            let order = match &**head {
                Expr::Call(d, f) => d.args_of("Derivative").and_then(|n| n.first()?.as_i64()).zip(f.first().cloned()),
                _ => None,
            };
            let Some((n, f)) = order else { return Ok(unknown(e)) };
            let next = Expr::Call(Box::new(Expr::call("Derivative", [Expr::int(n + 1)])), [f].into());
            let du = derivative(env, u, x)?;
            times([Expr::Call(Box::new(next), [u.clone()].into()), du])
        }
        // An unknown function of several arguments: a partial derivative for each.
        (f, several) if !f.is_empty() && env.registry().get(SymId::new(f)).is_none() => {
            let mut out = Vec::new();
            for (i, u) in several.iter().enumerate() {
                let du = derivative(env, u, x)?;
                let orders: Vec<Expr> = (0..several.len()).map(|j| Expr::int(i64::from(i == j))).collect();
                let partial = Expr::Call(Box::new(Expr::call("Derivative", orders)), [Expr::sym(f)].into());
                out.push(times([Expr::Call(Box::new(partial), several.to_vec().into()), du])?);
            }
            plus(out)
        }
        // A library function of several arguments, if it has a rule for each one that changes.
        (f, several) if !f.is_empty() => {
            let mut out = Vec::new();
            for (i, u) in several.iter().enumerate().filter(|(_, u)| !u.is_free_of(x)) {
                let Some(partial) = crate::stdlib::partial(f, several.len(), i) else { return Ok(unknown(e)) };
                let outer = env.evaluate(&(partial.slope)(several)?)?;
                out.push(times([outer, derivative(env, u, x)?])?);
            }
            plus(out)
        }
        _ => Ok(unknown(e)),
    }
}

/// `diff(e, x)`, `diff(e, x, n)`, `grad(e, [x, y])`.
pub(crate) fn derivatives(env: &mut Env, e: &Expr, spec: &Expr) -> Result<Expr> {
    match (spec, spec.args_of("List")) {
        (Expr::Sym(x), _) => derivative(env, e, *x),
        (_, Some([Expr::Sym(x), n])) => {
            let Some(n) = n.as_i64().filter(|n| *n >= 0) else { return bad("the order of a derivative is a whole number") };
            let mut e = e.clone();
            for _ in 0..n {
                e = derivative(env, &e, *x)?;
            }
            Ok(e)
        }
        (_, Some([variables])) if variables.is_list() => {
            let all = variables.items().unwrap_or_default().iter().map(|x| derivatives(env, e, x)).collect::<Result<Vec<_>>>()?;
            Ok(Expr::list(all))
        }
        _ => bad(format!("{spec} is not a variable to differentiate by")),
    }
}

fn symbols(e: &Expr) -> Result<Vec<SymId>> {
    let items = e.items().map_or_else(|| vec![e.clone()], |i| i.into_owned());
    items.iter().map(|i| i.as_sym().ok_or_else(|| MathsError::Argument(format!("{i} is not a variable")))).collect()
}

fn components(e: &Expr) -> Result<Vec<Expr>> {
    e.items().map(|i| i.into_owned()).ok_or_else(|| MathsError::Argument(format!("{e} is not a vector")))
}

pub fn gradient(env: &mut Env, e: &Expr, x: &Expr) -> Result<Expr> {
    Ok(Expr::list(symbols(x)?.into_iter().map(|x| derivative(env, e, x)).collect::<Result<Vec<_>>>()?))
}

pub fn divergence(env: &mut Env, field: &Expr, x: &Expr) -> Result<Expr> {
    let (f, x) = (components(field)?, symbols(x)?);
    if f.len() != x.len() {
        return bad("a divergence needs as many components as variables");
    }
    plus(f.iter().zip(x).map(|(f, x)| derivative(env, f, x)).collect::<Result<Vec<_>>>()?)
}

pub fn curl(env: &mut Env, field: &Expr, x: &Expr) -> Result<Expr> {
    let (f, x) = (components(field)?, symbols(x)?);
    let mut turn = |i: usize, j: usize| minus(derivative(env, &f[j], x[i])?, derivative(env, &f[i], x[j])?);
    match (f.len(), x.len()) {
        (2, 2) => turn(0, 1),
        (3, 3) => Ok(Expr::list([turn(1, 2)?, turn(2, 0)?, turn(0, 1)?])),
        _ => bad("a curl needs two or three components and variables"),
    }
}

pub fn laplacian(env: &mut Env, e: &Expr, x: &Expr) -> Result<Expr> {
    let mut out = Vec::new();
    for x in symbols(x)? {
        let d = derivative(env, e, x)?;
        out.push(derivative(env, &d, x)?);
    }
    plus(out)
}

pub fn jacobian(env: &mut Env, field: &Expr, x: &Expr) -> Result<Expr> {
    Ok(Expr::list(components(field)?.iter().map(|f| gradient(env, f, x)).collect::<Result<Vec<_>>>()?))
}

pub fn hessian(env: &mut Env, e: &Expr, x: &Expr) -> Result<Expr> {
    let g = gradient(env, e, x)?;
    jacobian(env, &g, x)
}

/// `Σ c[k] t^((k + valuation) / step) + O(t^((c.len() + valuation) / step))` with coefficients free of `t`.
#[derive(Clone, Debug)]
struct Series {
    valuation: i64,
    c: Vec<Expr>,
}

/// Power series arithmetic in `t` to a number of terms.
struct Expansion<'a> {
    env: &'a mut Env,
    t: SymId,
    /// Terms kept beyond the leading one.
    terms: usize,
}

impl Expansion<'_> {
    /// Whether a coefficient is zero. Dividing by a hidden zero would give a wrong series.
    fn vanishes(&mut self, e: &Expr) -> Result<bool> {
        if e.is_zero() {
            return Ok(true);
        }
        if e.is_number() || e.as_sym().is_some() {
            return Ok(false);
        }
        is_identically_zero(self.env, e)
    }

    fn constant(&self, e: Expr) -> Series {
        let mut c = vec![Expr::zero(); self.terms];
        c[0] = e;
        Series { valuation: 0, c }
    }

    /// Drops leading zeros; an all-zero series has no terms left.
    fn normal(&mut self, mut s: Series) -> Result<Series> {
        let mut lead = 0;
        while lead < s.c.len() {
            let c = s.c[lead].clone();
            if !self.vanishes(&c)? {
                break;
            }
            lead += 1;
        }
        s.c.drain(..lead);
        s.valuation += lead as i64;
        Ok(s)
    }

    fn add(&mut self, a: &Series, b: &Series) -> Result<Series> {
        let low = a.valuation.min(b.valuation);
        let end = (a.valuation + a.c.len() as i64).min(b.valuation + b.c.len() as i64);
        let at = |s: &Series, k: i64| usize::try_from(k - s.valuation).ok().and_then(|i| s.c.get(i).cloned()).unwrap_or_else(Expr::zero);
        let c = (low..end.max(low)).map(|k| self.sum(vec![at(a, k), at(b, k)])).collect::<Result<_>>()?;
        self.normal(Series { valuation: low, c })
    }

    fn sum(&mut self, terms: Vec<Expr>) -> Result<Expr> {
        self.env.charge(terms.len() as u64)?;
        let e = plus(terms)?;
        if e.leaf_count() > 6 { expand(self.env, &e) } else { Ok(e) }
    }

    fn mul(&mut self, a: &Series, b: &Series) -> Result<Series> {
        let n = a.c.len().min(b.c.len());
        let mut c = Vec::with_capacity(n);
        for k in 0..n {
            let terms = (0..=k).filter(|&i| !a.c[i].is_zero() && !b.c[k - i].is_zero()).map(|i| times([a.c[i].clone(), b.c[k - i].clone()])).collect::<Result<_>>()?;
            c.push(self.sum(terms)?);
        }
        Ok(Series { valuation: a.valuation + b.valuation, c })
    }

    fn scale(&mut self, a: &Series, k: &Expr) -> Result<Series> {
        let c = a.c.iter().map(|c| times([c.clone(), k.clone()])).collect::<Result<_>>()?;
        Ok(Series { valuation: a.valuation, c })
    }

    /// `s^n` by the recurrence `s p' = n s' p` with a leading coefficient that is not zero.
    fn pow(&mut self, s: &Series, n: &Expr) -> Result<Series> {
        let Some(lead) = s.c.first().cloned() else {
            return if n.is_negative() { no_answer("the series needs more terms") } else { Ok(s.clone()) };
        };
        let valuation = match (s.valuation, n.as_rat()) {
            (0, _) => 0,
            (v, Some(r)) => {
                let v = &BigRat::from_i64(v) * &r;
                match v.num().to_i64().filter(|_| v.is_integer()) {
                    Some(v) => v,
                    None => return no_answer("the function has a branch point there"),
                }
            }
            _ => return no_answer("the function has a branch point there"),
        };
        let mut p = vec![power(lead.clone(), n.clone())?];
        let inverse = power(lead, Expr::int(-1))?;
        for k in 1..s.c.len() {
            let mut terms = Vec::new();
            for i in 1..=k {
                if s.c[i].is_zero() {
                    continue;
                }
                let weight = minus(times([n.clone(), Expr::int(i as i64)])?, Expr::int((k - i) as i64))?;
                terms.push(times([weight, s.c[i].clone(), p[k - i].clone()])?);
            }
            let sum = self.sum(terms)?;
            p.push(times([Expr::ratio(1, k as i64), inverse.clone(), sum])?);
        }
        Ok(Series { valuation, c: p })
    }

    /// `f(s)` from the derivatives of `f` at the constant term of `s`.
    fn compose(&mut self, f: &Expr, u: SymId, s: &Series) -> Result<Series> {
        if s.valuation < 0 {
            return no_answer("the function has an essential singularity there");
        }
        let at = if s.valuation == 0 { s.c.first().cloned().unwrap_or_else(Expr::zero) } else { Expr::zero() };
        let mut small = s.clone();
        if s.valuation == 0 && !small.c.is_empty() {
            small.c[0] = Expr::zero();
        }
        // Powers of the small part, against the derivatives.
        let mut out = self.constant(Expr::zero());
        out.c.truncate(self.terms.min((s.valuation as usize + s.c.len()).max(1)));
        let mut acc = self.constant(Expr::one());
        let mut d = f.clone();
        let mut factorial = BigInt::one();
        let small = self.normal(small)?;
        for k in 0..self.terms as i64 {
            if k > 0 {
                d = derivative(self.env, &d, u)?;
                factorial = &factorial * &BigInt::from_i64(k);
                acc = self.mul(&acc, &small)?;
            }
            if k * small.valuation.max(1) >= self.terms as i64 {
                break;
            }
            let value = self.env.substitute(&d, u, &at)?;
            if value.contains(&Expr::sym("Indeterminate")) || value.contains(&Expr::sym("Infinity")) {
                return no_answer("the function is not analytic there");
            }
            let value = times([value, Expr::rat(BigRat::new(BigInt::one(), factorial.clone())?)])?;
            if !value.is_zero() {
                let term = self.scale(&acc, &value)?;
                // Terms the truncated power does not know are beyond the order kept.
                let mut dense = vec![Expr::zero(); out.c.len()];
                for (i, c) in term.c.iter().enumerate() {
                    if let Some(slot) = usize::try_from(term.valuation + i as i64).ok().and_then(|i| dense.get_mut(i)) {
                        *slot = c.clone();
                    }
                }
                for (o, c) in out.c.iter_mut().zip(dense) {
                    *o = plus([o.clone(), c])?;
                }
            }
        }
        self.normal(out)
    }

    fn of(&mut self, e: &Expr) -> Result<Series> {
        let (t, terms) = (self.t, self.terms);
        self.env.deeper(2, |env| Expansion { env, t, terms }.of_inside(e))
    }

    fn of_inside(&mut self, e: &Expr) -> Result<Series> {
        self.env.charge(1)?;
        if e.as_sym() == Some(self.t) {
            let mut c = vec![Expr::zero(); self.terms];
            c[0] = Expr::one();
            return Ok(Series { valuation: 1, c });
        }
        if e.is_free_of(self.t) {
            let zero = self.vanishes(e)?;
            return Ok(if zero { Series { valuation: self.terms as i64, c: vec![] } } else { self.constant(e.clone()) });
        }
        let Some((name, args)) = e.as_call() else { return no_answer(format!("{e} has no series")) };
        match (name, args) {
            ("Plus", terms) => {
                let mut acc = self.of(&terms[0])?;
                for t in &terms[1..] {
                    let next = self.of(t)?;
                    acc = self.add(&acc, &next)?;
                }
                Ok(acc)
            }
            ("Times", factors) => {
                let mut acc = self.of(&factors[0])?;
                for f in &factors[1..] {
                    let next = self.of(f)?;
                    acc = self.mul(&acc, &next)?;
                }
                Ok(acc)
            }
            ("Power", [base, n]) if base.is_free_of(self.t) => {
                let s = self.of(n)?;
                let u = SymId::new("u$");
                self.compose(&Expr::call("Power", [base.clone(), Expr::Sym(u)]), u, &s)
            }
            ("Power", [base, n]) if n.is_free_of(self.t) => {
                let s = self.of(base)?;
                self.pow(&s, n)
            }
            ("Power", [base, n]) => {
                let log = call(self.env, "Log", [base.clone()])?;
                let s = self.of(&times([n.clone(), log])?)?;
                let u = SymId::new("u$");
                self.compose(&Expr::call("Power", [Expr::sym("E"), Expr::Sym(u)]), u, &s)
            }
            ("Tan" | "Cot" | "Sec" | "Csc", [x]) => {
                let (s, c) = (call(self.env, "Sin", [x.clone()])?, call(self.env, "Cos", [x.clone()])?);
                let quotient = match name {
                    "Tan" => divide(s, c),
                    "Cot" => divide(c, s),
                    "Sec" => divide(Expr::one(), c),
                    _ => divide(Expr::one(), s),
                }?;
                self.of(&quotient)
            }
            (_, [x]) => {
                let s = self.of(x)?;
                let u = SymId::new("u$");
                self.compose(&Expr::call(name, [Expr::Sym(u)]), u, &s)
            }
            _ => no_answer(format!("{e} has no series")),
        }
    }
}

/// The series of `e` around `x = a` up to `(x - a)^order`, as `series_data(x, a, [c, ...], min, max + 1, 1)`.
pub fn series(env: &mut Env, e: &Expr, x: SymId, a: &Expr, order: i64) -> Result<Expr> {
    let t = env.unique("t");
    let infinite = a.is_sym("Infinity") || *a == negate(Expr::sym("Infinity"));
    let at = if infinite { divide(Expr::one(), Expr::Sym(t))? } else { plus([a.clone(), Expr::Sym(t)])? };
    let inner = env.substitute(e, x, &at)?;
    // Cancelled leading terms cost terms: ask for more until the order is reached.
    let mut terms = order.max(0) as usize + 2;
    for _ in 0..8 {
        env.charge((terms * terms) as u64)?;
        let s = Expansion { env, t, terms }.of(&inner)?;
        let end = s.valuation + s.c.len() as i64;
        if end > order || s.valuation > order {
            let keep = (order + 1 - s.valuation).max(0) as usize;
            let c = s.c.into_iter().take(keep).map(|c| tidy(env, &c)).collect::<Result<Vec<_>>>()?;
            return Ok(Expr::call("SeriesData", [Expr::Sym(x), a.clone(), Expr::list(c), Expr::int(s.valuation.min(order + 1)), Expr::int(order + 1), Expr::one()]));
        }
        terms += (order + 1 - end).max(2) as usize;
    }
    no_answer(format!("{e} has no power series at {a}"))
}

fn tidy(env: &mut Env, e: &Expr) -> Result<Expr> {
    if e.leaf_count() < 4 { Ok(e.clone()) } else { simplify(env, e, &Assumptions::default(), false).map(|s| s.0) }
}

/// A series as an ordinary sum, without its order term (`Normal`).
pub fn series_normal(e: &Expr) -> Option<Expr> {
    let [x, a, c, low, _, _] = e.args_of("SeriesData")? else { return None };
    let infinite = a.is_sym("Infinity") || *a == negate(Expr::sym("Infinity"));
    let base = if infinite { power(x.clone(), Expr::int(-1)).ok()? } else { minus(x.clone(), a.clone()).ok()? };
    let low = low.as_i64()?;
    let terms = c.items()?.iter().enumerate().map(|(k, c)| times([c.clone(), power(base.clone(), Expr::int(low + k as i64)).ok()?]).ok()).collect::<Option<Vec<_>>>()?;
    plus(terms).ok()
}

/// From which side a limit is taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Both,
    Above,
    Below,
}

/// The limit of `e` as `x` goes to `a`.
pub fn limit(env: &mut Env, e: &Expr, x: SymId, a: &Expr, side: Side) -> Result<Expr> {
    // Rules that only make the question larger end here rather than at the bottom of the stack.
    if !env.has_room(3 * LIMIT_LEVELS) {
        return no_answer(format!("no limit was found at {a}"));
    }
    env.deeper(LIMIT_LEVELS, |env| limit_inside(env, e, x, a, side))
}

/// The depth one limit takes of an evaluation.
const LIMIT_LEVELS: u32 = 16;

fn limit_inside(env: &mut Env, e: &Expr, x: SymId, a: &Expr, side: Side) -> Result<Expr> {
    let infinity = Expr::sym("Infinity");
    if e.is_free_of(x) {
        return Ok(e.clone());
    }
    if let Some(items) = e.items() {
        return Ok(Expr::list(items.iter().map(|i| limit(env, i, x, a, side)).collect::<Result<Vec<_>>>()?));
    }
    if *a == infinity || *a == negate(infinity.clone()) {
        return at_infinity(env, e, x, a.is_sym("Infinity"));
    }
    if let Some(value) = continuous_value(env, e, x, a)? {
        return Ok(value);
    }
    // A removable singularity.
    if let Ok((reduced, _)) = together(env, e) {
        if let Some(value) = continuous_value(env, &reduced, x, a)? {
            return Ok(value);
        }
    }
    match leading_term(env, e, x, a) {
        Ok(Some((c, n))) => {
            return match n {
                0 => Ok(c),
                n if n > 0 => Ok(Expr::zero()),
                n => {
                    let sign = to_complex(&c).map(|z| z.re.signum());
                    match (sign, n % 2 == 0, side) {
                        (Some(s), true, _) | (Some(s), false, Side::Above) => signed(s),
                        (Some(s), false, Side::Below) => signed(-s),
                        (Some(_), false, Side::Both) => no_answer(format!("the limits from both sides at {a} differ")),
                        (None, ..) => no_answer(format!("the sign of {c} decides the limit")),
                    }
                }
            };
        }
        Err(error) if error.is_stop() => return Err(error),
        _ => {}
    }
    if let Some(value) = by_rules(env, e, x, a, side)? {
        return Ok(value);
    }
    squeeze(env, e, x, a, side)
}

fn signed(sign: f64) -> Result<Expr> {
    Ok(if sign < 0.0 { negate(Expr::sym("Infinity")) } else { Expr::sym("Infinity") })
}

/// The value at `a` where the expression is built from functions continuous there.
fn continuous_value(env: &mut Env, e: &Expr, x: SymId, a: &Expr) -> Result<Option<Expr>> {
    let steps = |e: &Expr| matches!(e.as_call(), Some(("Floor" | "Ceiling" | "Round" | "Sign" | "Piecewise" | "If" | "Mod", _)));
    fn any(e: &Expr, test: &dyn Fn(&Expr) -> bool) -> bool {
        test(e) || e.any_child(&mut |c| any(c, test))
    }
    if any(e, &|e| steps(e) && !e.is_free_of(x)) {
        return Ok(None);
    }
    match env.substitute(e, x, a) {
        Ok(v) if any(&v, &|e| e.is_sym("Indeterminate") || e.is_sym("Infinity") || matches!(e.as_call(), Some(("Log", [z])) if z.is_zero())) => Ok(None),
        // A denominator may be zero without showing it.
        Ok(v) => {
            let hidden = any(&v, &|e| matches!(split_power(e), (b, Some(n)) if n.is_negative() && !b.is_number() && b.variables().is_empty()));
            if hidden {
                let (_, d) = crate::cas::fraction_parts(&v)?;
                if is_identically_zero(env, &d)? {
                    return Ok(None);
                }
            }
            Ok(Some(v))
        }
        Err(error) if error.is_stop() => Err(error),
        Err(_) => Ok(None),
    }
}

/// The first term `c (x - a)^n` of the series at `a`.
fn leading_term(env: &mut Env, e: &Expr, x: SymId, a: &Expr) -> Result<Option<(Expr, i64)>> {
    let t = env.unique("t");
    let inner = env.substitute(e, x, &plus([a.clone(), Expr::Sym(t)])?)?;
    for terms in [3, 6, 12] {
        let s = Expansion { env, t, terms }.of(&inner)?;
        if let Some(c) = s.c.first() {
            return Ok(Some((tidy(env, c)?, s.valuation)));
        }
    }
    Ok(None)
}

fn is_infinite(e: &Expr) -> bool {
    e.contains(&Expr::sym("Infinity"))
}

/// Limits of sums, products and compositions whose parts have limits, with L'Hôpital's rule where they fight.
fn by_rules(env: &mut Env, e: &Expr, x: SymId, a: &Expr, side: Side) -> Result<Option<Expr>> {
    let Some((name, args)) = e.as_call() else { return Ok(None) };
    let part = |env: &mut Env, p: &Expr| -> Result<Option<Expr>> {
        match env.charge(50).and_then(|()| limit(env, p, x, a, side)) {
            Ok(v) => Ok(Some(v)),
            Err(error) if error.is_stop() => Err(error),
            Err(_) => Ok(None),
        }
    };
    match (name, args) {
        ("Log", [u]) => {
            let Some(v) = part(env, u)? else { return Ok(None) };
            Ok(if v.is_zero() { Some(negate(Expr::sym("Infinity"))) } else if v.is_sym("Infinity") { Some(v) } else { None })
        }
        ("ArcTan", [u]) => {
            let Some(v) = part(env, u)? else { return Ok(None) };
            let quarter = times([Expr::ratio(1, 2), Expr::sym("Pi")])?;
            Ok(if v.is_sym("Infinity") { Some(quarter) } else if is_infinite(&v) { Some(negate(quarter)) } else { None })
        }
        ("Power", [base, n]) => {
            if base.is_free_of(x) || n.is_free_of(x) {
                let changing = if base.is_free_of(x) { n } else { base };
                let Some(v) = part(env, changing)? else { return Ok(None) };
                let value = if base.is_free_of(x) { power(base.clone(), v) } else { power(v, n.clone()) };
                return Ok(value.ok().filter(|v| !v.contains(&Expr::sym("Indeterminate"))));
            }
            // f^g is E^(g Log f).
            let log = call(env, "Log", [base.clone()])?;
            let Some(v) = part(env, &times([n.clone(), log])?)? else { return Ok(None) };
            Ok(power(Expr::sym("E"), v).ok())
        }
        ("Plus", terms) => {
            let values = terms.iter().map(|t| part(env, t)).collect::<Result<Option<Vec<_>>>>()?;
            let Some(values) = values else { return Ok(None) };
            let sum = plus(values)?;
            Ok((!sum.is_sym("Indeterminate")).then_some(sum))
        }
        ("Times", factors) => {
            let values = factors.iter().map(|t| part(env, t)).collect::<Result<Option<Vec<_>>>>()?;
            let Some(values) = values else { return Ok(None) };
            let product = times(values.clone())?;
            if !product.is_sym("Indeterminate") {
                return Ok(Some(product));
            }
            lhopital(env, factors, &values, x, a, side)
        }
        _ => Ok(None),
    }
}

/// 0 times infinity as a quotient whose sides are differentiated; the simpler of the two ways to write it.
fn lhopital(env: &mut Env, factors: &[Expr], values: &[Expr], x: SymId, a: &Expr, side: Side) -> Result<Option<Expr>> {
    let (mut small, mut large) = (Vec::new(), Vec::new());
    for (f, v) in factors.iter().zip(values) {
        if is_infinite(v) { large.push(f.clone()) } else { small.push(f.clone()) }
    }
    let (small, large) = (times(small)?, times(large)?);
    let mut best: Option<Expr> = None;
    for (top, bottom) in [(small.clone(), power(large.clone(), Expr::int(-1))?), (large, power(small, Expr::int(-1))?)] {
        let (dt, db) = (derivative(env, &top, x)?, derivative(env, &bottom, x)?);
        let Ok(quotient) = divide(dt, db) else { continue };
        let quotient = tidy(env, &quotient)?;
        if best.as_ref().is_none_or(|b| quotient.leaf_count() < b.leaf_count()) {
            best = Some(quotient);
        }
    }
    let Some(next) = best else { return Ok(None) };
    env.charge(1000)?;
    match limit(env, &next, x, a, side) {
        Ok(v) => Ok(Some(v)),
        Err(error) if error.is_stop() => Err(error),
        Err(_) => Ok(None),
    }
}

/// A bounded factor times one that goes to 0.
fn squeeze(env: &mut Env, e: &Expr, x: SymId, a: &Expr, side: Side) -> Result<Expr> {
    if let Some(factors) = e.args_of("Times") {
        let bounded = |f: &Expr| matches!(split_power(f), (b, n) if matches!(b.as_call(), Some(("Sin" | "Cos" | "ArcTan" | "Tanh" | "Sign", _))) && !n.is_some_and(Expr::is_negative));
        let (tame, rest): (Vec<_>, Vec<_>) = factors.iter().cloned().partition(bounded);
        if !tame.is_empty() && !rest.is_empty() && limit(env, &times(rest)?, x, a, side)?.is_zero() {
            return Ok(Expr::zero());
        }
    }
    no_answer(format!("no limit of {e} was found at {a}"))
}

fn at_infinity(env: &mut Env, e: &Expr, x: SymId, positive: bool) -> Result<Expr> {
    if !positive {
        let mirrored = env.substitute(e, x, &negate(Expr::Sym(x)))?;
        return at_infinity(env, &mirrored, x, true);
    }
    if e.as_sym() == Some(x) {
        return Ok(Expr::sym("Infinity"));
    }
    if let (Some(k), rest) = split_coefficient(e) {
        if let [only] = rest {
            if only.as_sym() == Some(x) {
                return signed(k.to_f64().unwrap_or(1.0));
            }
        }
    }
    // The fastest exponential decides when the rest is algebraic.
    if let Some(v) = exponentials(env, e, x)? {
        return Ok(v);
    }
    let t = env.unique("t");
    let inner = env.substitute(e, x, &divide(Expr::one(), Expr::Sym(t))?)?;
    let inner = together(env, &inner).map_or(inner, |r| r.0);
    // Sqrt[1/t^2 + ...] opens into 1/t for the positive t the limit is over.
    let positive = Assumptions::new(&Expr::call("Greater", [Expr::Sym(t), Expr::zero()]));
    let inner = simplify(env, &inner, &positive, false).map_or(inner, |r| r.0);
    match limit(env, &inner, t, &Expr::zero(), Side::Above) {
        Ok(v) => Ok(v),
        Err(error) if error.is_stop() => Err(error),
        Err(error) => match by_rules(env, e, x, &Expr::sym("Infinity"), Side::Both)? {
            Some(v) => Ok(v),
            None => squeeze(env, e, x, &Expr::sym("Infinity"), Side::Both).map_err(|_| error),
        },
    }
}

/// The limit at infinity of a sum of `E^(polynomial)` times rational functions: the largest term wins.
fn exponentials(env: &mut Env, e: &Expr, x: SymId) -> Result<Option<Expr>> {
    let growing = |f: &Expr| matches!(split_power(f), (b, Some(n)) if b.is_free_of(x) && !n.is_free_of(x));
    let factors = e.args_of("Times").unwrap_or(std::slice::from_ref(e));
    let mut rate = Vec::new();
    let mut rest = Vec::new();
    for f in factors {
        if growing(f) {
            let (b, n) = split_power(f);
            let log = call(env, "Log", [b.clone()])?;
            rate.push(times([n.cloned().unwrap_or_else(Expr::one), log])?);
        } else {
            rest.push(f.clone());
        }
    }
    if rate.is_empty() {
        return Ok(None);
    }
    let rate = plus(rate)?;
    let Some(c) = polynomial_in(env, &rate, &Expr::Sym(x))?.filter(|c| c.len() > 1) else { return Ok(None) };
    let Some(sign) = to_complex(&c[c.len() - 1]).filter(|z| z.im == 0.0).map(|z| z.re) else { return Ok(None) };
    let rest = times(rest)?;
    let algebraic = polynomial_growth(env, &rest, x)?;
    if !algebraic {
        return Ok(None);
    }
    if sign < 0.0 {
        return Ok(Some(Expr::zero()));
    }
    let lead = if rest.is_free_of(x) { to_complex(&rest).map(|z| z.re) } else { NumProg::compile(&[rest], &[x]).ok().map(|p| p.eval(&[1e9])) };
    match lead {
        Some(k) if k != 0.0 && !k.is_nan() => signed(k).map(Some),
        _ => Ok(None),
    }
}

/// Whether a factor grows no faster than a power of `x`.
fn polynomial_growth(env: &mut Env, e: &Expr, x: SymId) -> Result<bool> {
    if e.is_free_of(x) || e.as_sym() == Some(x) {
        return Ok(true);
    }
    env.charge(1)?;
    Ok(match e.as_call() {
        Some(("Plus" | "Times", args)) => args.iter().try_fold(true, |all, a| Ok::<_, MathsError>(all && polynomial_growth(env, a, x)?))?,
        Some(("Power", [b, n])) => n.is_number() && polynomial_growth(env, b, x)?,
        Some(("Log", [u])) => polynomial_growth(env, u, x)?,
        _ => false,
    })
}

/// The sum of `f` for `i` from `a` to `b` in closed form; `None` when there is none here.
pub fn closed_sum(env: &mut Env, f: &Expr, i: SymId, a: &Expr, b: &Expr) -> Result<Option<Expr>> {
    let x = Expr::Sym(i);
    if f.is_free_of(i) {
        let count = plus([b.clone(), negate(a.clone()), Expr::one()])?;
        return times([f.clone(), count]).map(Some);
    }
    if b.is_sym("Infinity") {
        return infinite_sum(env, f, i, a);
    }
    let f = expand(env, f)?;
    if let Some(terms) = f.args_of("Plus") {
        let parts = terms.iter().map(|t| closed_sum(env, t, i, a, b)).collect::<Result<Option<Vec<_>>>>()?;
        return parts.map(plus).transpose();
    }
    // Polynomials by Faulhaber's formula: the polynomial through the first partial sums.
    if let Some(c) = polynomial_in(env, &f, &x)? {
        let up_to = |env: &mut Env, n: &Expr| -> Result<Expr> {
            let mut out = Vec::new();
            for (k, c) in c.iter().enumerate() {
                out.push(times([c.clone(), power_sum(env, k, n)?])?);
            }
            plus(out)
        };
        let below = minus(a.clone(), Expr::one())?;
        let whole = minus(up_to(env, b)?, up_to(env, &below)?)?;
        return Ok(Some(crate::cas::simplify::factor(env, &whole)?.0));
    }
    // Geometric: f(i + 1) / f(i) is free of i.
    let next = env.substitute(&f, i, &plus([x, Expr::one()])?)?;
    let (ratio, _) = simplify(env, &divide(next, f.clone())?, &Assumptions::default(), false)?;
    if ratio.is_free_of(i) && !ratio.is_one() {
        let (first, after) = (env.substitute(&f, i, a)?, env.substitute(&f, i, &plus([b.clone(), Expr::one()])?)?);
        let sum = divide(minus(after, first)?, minus(ratio.clone(), Expr::one())?)?;
        env.require(crate::expr::Condition::Neq(ratio, Expr::one()));
        return Ok(Some(sum));
    }
    telescope(env, &f, i, a, b)
}

/// `1^k + 2^k + ... + n^k` as a polynomial in `n`, by Bernoulli numbers.
fn power_sum(env: &mut Env, k: usize, n: &Expr) -> Result<Expr> {
    env.charge((k * k) as u64 + 1)?;
    // B_1 = +1/2 counts the last term.
    let mut bernoulli: Vec<BigRat> = Vec::new();
    let mut row: Vec<BigRat> = Vec::new();
    for m in 0..=k {
        row.push(BigRat::from_ratio(1, m as i64 + 1).unwrap_or_default());
        for j in (1..=m).rev() {
            row[j - 1] = (row[j - 1].clone() - row[j].clone()) * BigRat::from_i64(j as i64);
        }
        bernoulli.push(row[0].clone());
    }
    let (mut terms, mut binomial) = (Vec::new(), BigRat::one());
    for (j, b) in bernoulli.iter().enumerate() {
        let c = &(&binomial * b) * &BigRat::from_ratio(1, k as i64 + 1).unwrap_or_default();
        terms.push(times([Expr::rat(c), power(n.clone(), Expr::int((k + 1 - j) as i64))?])?);
        binomial = &binomial * &BigRat::from_ratio((k + 1 - j) as i64, j as i64 + 1).unwrap_or_default();
    }
    plus(terms)
}

/// Partial fractions whose shifted parts cancel: `1/(i (i + 1))`.
fn telescope(env: &mut Env, f: &Expr, i: SymId, a: &Expr, b: &Expr) -> Result<Option<Expr>> {
    let Ok(parts) = crate::cas::simplify::apart(env, f, &Expr::Sym(i)) else { return Ok(None) };
    let Some(terms) = parts.args_of("Plus") else { return Ok(None) };
    let Some(first) = terms.first() else { return Ok(None) };
    // Two terms g(i) and -g(i + n).
    let [_, second] = terms else { return Ok(None) };
    for (g, h) in [(first, second), (second, first)] {
        for n in 1..=16i64 {
            env.charge(32)?;
            let shifted = env.substitute(g, i, &plus([Expr::Sym(i), Expr::int(n)])?)?;
            if !is_identically_zero(env, &plus([shifted, h.clone()])?)? {
                continue;
            }
            let mut out = Vec::new();
            for k in 0..n {
                out.push(env.substitute(g, i, &plus([a.clone(), Expr::int(k)])?)?);
                out.push(negate(env.substitute(g, i, &plus([b.clone(), Expr::int(k + 1)])?)?));
            }
            let sum = plus(out)?;
            return Ok(Some(together(env, &sum)?.0));
        }
    }
    Ok(None)
}

fn infinite_sum(env: &mut Env, f: &Expr, i: SymId, a: &Expr) -> Result<Option<Expr>> {
    let x = Expr::Sym(i);
    let next = env.substitute(f, i, &plus([x.clone(), Expr::one()])?)?;
    let (ratio, _) = simplify(env, &divide(next, f.clone())?, &Assumptions::default(), false)?;
    if ratio.is_free_of(i) {
        let first = env.substitute(f, i, a)?;
        return match to_complex(&ratio) {
            Some(r) if r.abs() >= 1.0 => no_answer("the sum does not converge"),
            Some(_) => divide(first, minus(Expr::one(), ratio)?).map(Some),
            None => {
                let size = call(env, "Abs", [ratio.clone()])?;
                env.require(crate::expr::Condition::Gt(Expr::one(), size));
                divide(first, minus(Expr::one(), ratio)?).map(Some)
            }
        };
    }
    // Even powers of 1/i: Euler's values of zeta.
    let (k, rest) = split_coefficient(f);
    if let ([only], Some(from)) = (rest, a.as_i64()) {
        if let (base, Some(Expr::Int(n))) = split_power(only) {
            if let Some(s) = n.to_i64().map(|n| -n).filter(|s| *s > 0 && base.as_sym() == Some(i) && from >= 1) {
                if s == 1 {
                    return no_answer("the sum does not converge");
                }
                if s % 2 == 0 && s <= 64 {
                    let mut value = zeta_even(env, s)?;
                    for j in 1..from {
                        value = minus(value, power(Expr::int(j), Expr::int(-s))?)?;
                    }
                    return times([k.cloned().unwrap_or_else(Expr::one), value]).map(Some);
                }
            }
        }
    }
    if let Some(v) = exponential_series(env, f, i, a)? {
        return Ok(Some(v));
    }
    let n = env.unique("n");
    match telescope(env, f, i, a, &Expr::Sym(n))? {
        Some(partial) => limit(env, &partial, n, &Expr::sym("Infinity"), Side::Both).map(Some),
        None => Ok(None),
    }
}

/// `Σ z^i / i!` from 0 or 1.
fn exponential_series(env: &mut Env, f: &Expr, i: SymId, a: &Expr) -> Result<Option<Expr>> {
    let inverse = power(Expr::call("Factorial", [Expr::Sym(i)]), Expr::int(-1))?;
    let factors = f.args_of("Times").unwrap_or(std::slice::from_ref(f));
    if !factors.contains(&inverse) {
        return Ok(None);
    }
    let rest = times(factors.iter().filter(|g| **g != inverse).cloned())?;
    let (at0, at1) = (env.substitute(&rest, i, &Expr::zero())?, env.substitute(&rest, i, &Expr::one())?);
    let ratio = divide(at1, at0.clone())?;
    if !is_identically_zero(env, &minus(rest, times([at0.clone(), power(ratio.clone(), Expr::Sym(i))?])?)?)? {
        return Ok(None);
    }
    let whole = times([at0.clone(), power(Expr::sym("E"), ratio)?])?;
    match a.as_i64() {
        Some(0) => Ok(Some(whole)),
        Some(1) => minus(whole, at0).map(Some),
        _ => Ok(None),
    }
}

/// `ζ(s)` for even `s`: a rational multiple of `π^s`, by `(s + 1/2) ζ(s) = Σ ζ(2k) ζ(s - 2k)`.
fn zeta_even(env: &mut Env, s: i64) -> Result<Expr> {
    env.charge((s * s) as u64)?;
    let mut z = vec![BigRat::zero(), BigRat::from_ratio(1, 6).unwrap_or_default()];
    for n in 2..=(s / 2) as usize {
        let sum = (1..n).map(|k| &z[k] * &z[n - k]).fold(BigRat::zero(), |a, b| a + b);
        z.push(&sum * &BigRat::from_ratio(2, 2 * n as i64 + 1).unwrap_or_default());
    }
    times([Expr::rat(z[(s / 2) as usize].clone()), power(Expr::sym("Pi"), Expr::int(s))?])
}

/// The product of `f` for `i` from `a` to `b` in closed form.
pub fn closed_product(env: &mut Env, f: &Expr, i: SymId, a: &Expr, b: &Expr) -> Result<Option<Expr>> {
    let count = plus([b.clone(), negate(a.clone()), Expr::one()])?;
    if f.is_free_of(i) {
        return power(f.clone(), count).map(Some);
    }
    if f.as_sym() == Some(i) {
        let below = minus(a.clone(), Expr::one())?;
        return divide(call(env, "Factorial", [b.clone()])?, call(env, "Factorial", [below])?).map(Some);
    }
    if let Some(factors) = f.args_of("Times") {
        let parts = factors.iter().map(|g| closed_product(env, g, i, a, b)).collect::<Result<Option<Vec<_>>>>()?;
        return parts.map(times).transpose();
    }
    if let (base, Some(n)) = split_power(f) {
        if base.is_free_of(i) {
            return Ok(closed_sum(env, n, i, a, b)?.map(|s| power(base.clone(), s)).transpose()?);
        }
        if n.is_free_of(i) {
            return Ok(closed_product(env, base, i, a, b)?.map(|p| power(p, n.clone())).transpose()?);
        }
    }
    Ok(None)
}

/// The sum of a slowly converging series: partial sums at doubling lengths, extrapolated.
pub fn numeric_sum(env: &mut Env, f: &Expr, i: SymId, from: i64) -> Result<f64> {
    let program = NumProg::compile(&[f.clone()], &[i])?;
    let mut partial = 0.0;
    let mut at = from;
    // Levin's u-transform on the partial sums: good for alternating, linear and logarithmic convergence.
    let (mut numerators, mut denominators): (Vec<f64>, Vec<f64>) = (Vec::new(), Vec::new());
    let mut previous = f64::NAN;
    // Rounding grows with the order while the error falls: the estimate that moved least is the best one.
    let (mut best, mut least) = (f64::NAN, f64::INFINITY);
    for n in 0..60usize {
        env.charge(program.ops.len() as u64)?;
        let mut term = program.eval(&[at as f64]);
        at += 1;
        if term == 0.0 {
            // A zero term only moves the index.
            term = f64::MIN_POSITIVE;
        }
        if !term.is_finite() {
            return no_answer(format!("the term at {} has no finite value", at - 1));
        }
        partial += term;
        if term.abs() <= partial.abs() * 1e-17 {
            return Ok(partial);
        }
        // Remainder estimates (n+1) a_n, and the recursion for the k-th differences of (n+1)^(k-1) s/w.
        let next = n as f64 + 1.0;
        let weight = next * next * term;
        numerators.push(partial / weight);
        denominators.push(1.0 / weight);
        let mut c = 1.0 / next;
        for j in (0..n).rev() {
            let factor = (j as f64 + 1.0) * c;
            numerators[j] = numerators[j + 1] - factor * numerators[j];
            denominators[j] = denominators[j + 1] - factor * denominators[j];
            c *= n as f64 / next;
        }
        let estimate = numerators[0] / denominators[0];
        let moved = (estimate - previous).abs();
        if n > 6 && moved <= 1e-15 * estimate.abs() {
            return Ok(estimate);
        }
        if n > 6 && moved < least {
            (best, least) = (estimate, moved);
        }
        previous = estimate;
    }
    if least <= 1e-10 * best.abs() {
        return Ok(best);
    }
    no_answer("the sum did not converge")
}

/// `Sum` and `Product` over `[i, a, b]`; several ranges nest.
pub(crate) fn sum_or_product(env: &mut Env, args: &[Expr], is_sum: bool) -> Result<Option<Expr>> {
    let [f, outer @ .., spec] = args else { return Ok(None) };
    if !outer.is_empty() {
        let inner = [f.clone(), spec.clone()];
        let Some(value) = sum_or_product(env, &inner, is_sum)? else { return Ok(None) };
        let mut rest = vec![value];
        rest.extend_from_slice(outer);
        return sum_or_product(env, &rest, is_sum);
    }
    let (i, a, b) = match spec.args_of("List") {
        Some([Expr::Sym(i), b]) => (*i, Expr::one(), b),
        Some([Expr::Sym(i), a, b]) => (*i, env.evaluate(a)?, b),
        _ => return bad(format!("`{spec}` is not a range: write `from..=to`")),
    };
    let b = env.evaluate(b)?;
    let combine = |items: Vec<Expr>| if is_sum { plus(items) } else { times(items) };
    if let (Some(lo), Some(hi)) = (a.as_i64(), b.as_i64()) {
        // Long sums of a simple term go by the formula, exact all the same.
        if hi - lo > 1000 {
            let g = env.with_value(i, None, |env| env.evaluate(f))?;
            let closed = if is_sum { closed_sum(env, &g, i, &a, &b)? } else { None };
            if closed.is_some() {
                return Ok(closed);
            }
        }
        let mut out = Vec::new();
        for k in lo..=hi {
            env.charge(4)?;
            out.push(env.with_value(i, Some(Expr::int(k)), |env| env.evaluate(f))?);
            if out.len() == 256 {
                out = vec![combine(out)?];
            }
        }
        return combine(out).map(Some);
    }
    let g = env.with_value(i, None, |env| env.evaluate(f))?;
    if is_sum { closed_sum(env, &g, i, &a, &b) } else { closed_product(env, &g, i, &a, &b) }
}

/// The interval a definite integral or a plot covers, as doubles.
pub(crate) fn real_bound(e: &Expr) -> Result<f64> {
    if e.is_sym("Infinity") {
        return Ok(f64::INFINITY);
    }
    if *e == negate(Expr::sym("Infinity")) {
        return Ok(f64::NEG_INFINITY);
    }
    crate::expr::numeric::to_real(e).ok_or_else(|| MathsError::Argument(format!("{e} is not a real number")))
}

/// Whether `e` stays away from 0 for `x` within the bounds.
pub(crate) fn has_no_zero(env: &mut Env, e: &Expr, x: SymId, lo: f64, hi: f64) -> Result<bool> {
    let Ok(program) = NumProg::compile(&[e.clone()], &[x]) else { return Ok(false) };
    let mut pending = Interval::new(lo, hi).into_iter().map(|i| (i, 0)).collect::<Vec<_>>();
    while let Some((box_, depth)) = pending.pop() {
        env.charge(program.ops.len() as u64)?;
        if program.eval(&[Some(box_)]).is_some_and(|v: Interval| !v.contains(0.0)) {
            continue;
        }
        let mid = box_.midpoint();
        if depth > 40 || !mid.is_finite() || mid <= box_.lo() || mid >= box_.hi() {
            return Ok(false);
        }
        pending.extend([Interval::new(box_.lo(), mid), Interval::new(mid, box_.hi())].into_iter().flatten().map(|i| (i, depth + 1)));
    }
    Ok(true)
}

/// The reduced form a derivative or an integral is shown in.
pub(crate) fn shown(env: &mut Env, e: &Expr) -> Result<Expr> {
    let (a, _) = simplify(env, e, &Assumptions::default(), false)?;
    let (b, _) = cancel(env, e)?;
    Ok(if b.leaf_count() < a.leaf_count() { b } else { a })
}
