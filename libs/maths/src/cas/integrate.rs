//! Integrals: antiderivatives by table, substitution, parts and partial fractions, each checked by differentiating it, and
//! adaptive quadrature.

use crate::cas::calculus::{call, derivative, has_no_zero, limit, real_bound, shown, Side};
use crate::cas::field::{fraction_parts, Field};
use crate::cas::simplify::{expand, is_identically_zero, partial_fractions, polynomial_in, trig_reduce};
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, sqrt, times};
use crate::expr::numeric::{to_real, NumProg};
use crate::expr::value::split_power;
use crate::expr::{Env, Expr, SymId};
use crate::num::{BigRat, Cx};
use std::collections::BinaryHeap;

fn no_answer<T>(e: &Expr) -> Result<T> {
    Err(MathsError::NoAnswer(format!("no antiderivative of {e} was found")))
}

fn int(n: i64) -> Expr {
    Expr::int(n)
}

/// An antiderivative of `f` in `x`, checked against `f` by differentiation.
pub fn indefinite(env: &mut Env, f: &Expr, x: SymId) -> Result<Expr> {
    let found = search(env, f, x, 0)?;
    let slope = derivative(env, &found, x)?;
    let difference = minus(slope, f.clone())?;
    if is_identically_zero(env, &difference)? || vanishes_at_samples(&difference, x) {
        return shown(env, &found).map(|s| without_constant(&s, x));
    }
    no_answer(f)
}

/// The numeric check for what the algebra cannot decide, at points with every other variable set too.
fn vanishes_at_samples(e: &Expr, x: SymId) -> bool {
    let mut names = e.variables();
    names.retain(|n| *n != x);
    names.insert(0, x);
    let Ok(program) = NumProg::compile(&[e.clone()], &names) else { return false };
    let mut agreed = 0;
    for k in 0..12 {
        let point: Vec<f64> = (0..names.len()).map(|i| 0.17 + 0.61 * ((k * (i + 2) + i) % 11) as f64).collect();
        let y = program.eval(&point);
        if y.is_nan() {
            continue;
        }
        if y.abs() > 1e-7 {
            return false;
        }
        agreed += 1;
    }
    agreed >= 3
}

/// Terms of a sum that do not depend on `x` say nothing in an antiderivative.
fn without_constant(e: &Expr, x: SymId) -> Expr {
    match e.args_of("Plus") {
        Some(terms) => plus(terms.iter().filter(|t| !t.is_free_of(x)).cloned()).unwrap_or_else(|_| e.clone()),
        None => e.clone(),
    }
}

/// `a` and `b` of `a x + b` with `a` not zero.
fn linear(env: &mut Env, u: &Expr, x: SymId) -> Result<Option<(Expr, Expr)>> {
    if u.as_sym() == Some(x) {
        return Ok(Some((Expr::one(), Expr::zero())));
    }
    Ok(match polynomial_in(env, u, &Expr::Sym(x))?.as_deref() {
        Some([b, a]) => Some((a.clone(), b.clone())),
        _ => None,
    })
}

fn search(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Expr> {
    if depth > 8 || !env.has_room(40) {
        return no_answer(f);
    }
    env.charge(200)?;
    env.deeper(6, |env| search_inside(env, f, x, depth))
}

fn search_inside(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Expr> {
    let var = Expr::Sym(x);
    if f.is_free_of(x) {
        return times([f.clone(), var]);
    }
    if let Some(terms) = f.args_of("Plus") {
        let mut out = Vec::new();
        for t in terms {
            out.push(search(env, t, x, depth)?);
        }
        return plus(out);
    }
    if let Some(factors) = f.args_of("Times") {
        let (constant, rest): (Vec<_>, Vec<_>) = factors.iter().cloned().partition(|g| g.is_free_of(x));
        if !constant.is_empty() {
            let inner = search(env, &times(rest)?, x, depth)?;
            return times([times(constant)?, inner]);
        }
    }
    let methods: [fn(&mut Env, &Expr, SymId, u32) -> Result<Option<Expr>>; 9] = [table, rational, exponential_wave, by_parts, root_of_linear, substitution, trigonometric, expanded, half_angle];
    for method in methods {
        match method(env, f, x, depth) {
            Ok(Some(found)) => return Ok(found),
            Ok(None) | Err(MathsError::NoAnswer(_) | MathsError::Argument(_) | MathsError::Domain(_) | MathsError::DivisionByZero) => {}
            Err(error) => return Err(error),
        }
    }
    no_answer(f)
}

/// Known functions of a linear argument, and roots of quadratics.
fn table(env: &mut Env, f: &Expr, x: SymId, _: u32) -> Result<Option<Expr>> {
    let (base, exponent) = split_power(f);
    if let Some(n) = exponent {
        if base.is_free_of(x) {
            let Some((a, _)) = linear(env, n, x)? else { return Ok(None) };
            let log = call(env, "Log", [base.clone()])?;
            return divide(f.clone(), times([a, log])?).map(Some);
        }
        if !n.is_free_of(x) {
            return Ok(None);
        }
        if let Some((a, _)) = linear(env, base, x)? {
            if *n == int(-1) {
                return divide(call(env, "Log", [base.clone()])?, a).map(Some);
            }
            let up = plus([n.clone(), Expr::one()])?;
            return divide(power(base.clone(), up.clone())?, times([a, up])?).map(Some);
        }
        if let Some((name, [u])) = base.as_call() {
            if let Some((a, _)) = linear(env, u, x)? {
                let value = match (name, n.as_i64()) {
                    ("Cos", Some(-2)) => Some(call(env, "Tan", [u.clone()])?),
                    ("Sin", Some(-2)) => Some(negate(call(env, "Cot", [u.clone()])?)),
                    ("Tan", Some(2)) => Some(minus(call(env, "Tan", [u.clone()])?, u.clone())?),
                    ("Cosh", Some(-2)) => Some(call(env, "Tanh", [u.clone()])?),
                    _ => None,
                };
                if let Some(v) = value {
                    return divide(v, a).map(Some);
                }
            }
        }
        let half = n.as_rat().map(|r| (r.num().to_i64(), r.den().to_i64()));
        if let (Some((Some(k), Some(2))), Some(c)) = (half, polynomial_in(env, base, &Expr::Sym(x))?.filter(|c| c.len() == 3)) {
            return root_of_quadratic(env, base, &c, k, x);
        }
        return Ok(None);
    }
    let Some((name, [u])) = f.as_call() else { return Ok(None) };
    let Some((a, _)) = linear(env, u, x)? else { return Ok(None) };
    let u = u.clone();
    let square = power(u.clone(), int(2))?;
    let log_of = |env: &mut Env, e: Expr| call(env, "Log", [e]);
    let value = match name {
        "Sin" => negate(call(env, "Cos", [u])?),
        "Cos" => call(env, "Sin", [u])?,
        "Tan" => {
            let c = call(env, "Cos", [u])?;
            negate(log_of(env, c)?)
        }
        "Cot" => {
            let s = call(env, "Sin", [u])?;
            log_of(env, s)?
        }
        "Sinh" => call(env, "Cosh", [u])?,
        "Cosh" => call(env, "Sinh", [u])?,
        "Tanh" => {
            let c = call(env, "Cosh", [u])?;
            log_of(env, c)?
        }
        "Log" => minus(times([u.clone(), f.clone()])?, u)?,
        "ArcTan" => {
            let l = log_of(env, plus([Expr::one(), square])?)?;
            minus(times([u, f.clone()])?, times([Expr::ratio(1, 2), l])?)?
        }
        "ArcSin" => plus([times([u, f.clone()])?, sqrt(minus(Expr::one(), square)?)?])?,
        "ArcCos" => minus(times([u, f.clone()])?, sqrt(minus(Expr::one(), square)?)?)?,
        _ => return Ok(None),
    };
    divide(value, a).map(Some)
}

/// `q^(k/2)` for a quadratic `q = c + b x + a x^2` and `k` of -3, -1 or 1.
fn root_of_quadratic(env: &mut Env, q: &Expr, c: &[Expr], k: i64, x: SymId) -> Result<Option<Expr>> {
    let (c, b, a) = (&c[0], &c[1], &c[2]);
    let slope = plus([times([int(2), a.clone(), Expr::Sym(x)])?, b.clone()])?;
    let gap = minus(times([int(4), a.clone(), c.clone()])?, power(b.clone(), int(2))?)?;
    let root = sqrt(q.clone())?;
    let reciprocal = |env: &mut Env| -> Result<Expr> {
        if a.is_negative() {
            let angle = divide(slope.clone(), sqrt(negate(gap.clone()))?)?;
            return Ok(negate(divide(call(env, "ArcSin", [angle])?, sqrt(negate(a.clone()))?)?));
        }
        let sum = plus([slope.clone(), times([int(2), sqrt(a.clone())?, root.clone()])?])?;
        divide(call(env, "Log", [sum])?, sqrt(a.clone())?)
    };
    Ok(Some(match k {
        -1 => reciprocal(env)?,
        1 => {
            let outer = divide(times([slope.clone(), root.clone()])?, times([int(4), a.clone()])?)?;
            plus([outer, times([divide(gap.clone(), times([int(8), a.clone()])?)?, reciprocal(env)?])?])?
        }
        -3 => divide(times([int(2), slope.clone()])?, times([gap, root])?)?,
        _ => return Ok(None),
    }))
}

/// Quotients of polynomials, by partial fractions.
fn rational(env: &mut Env, f: &Expr, x: SymId, _: u32) -> Result<Option<Expr>> {
    let var = Expr::Sym(x);
    let mut field = Field::new(&[f]);
    let v = field.kernel(&var);
    let r = field.ratio(f, env)?;
    let hidden = r.num.variables().into_iter().chain(r.den.variables()).any(|i| i != v && !field.kernels()[i].is_free_of(x));
    if hidden {
        return Ok(None);
    }
    let (polynomial, parts) = partial_fractions(env, &r, v)?;
    let mut out = Vec::new();
    for (n, c) in polynomial.iter().enumerate() {
        let n = n as i64 + 1;
        out.push(times([field.ratio_expr(c)?, Expr::ratio(1, n), power(var.clone(), int(n))?])?);
    }
    for (top, p, n) in parts {
        let base = field.poly_expr(&p)?;
        let c = p.coefficients(v).iter().map(|c| field.poly_expr(c)).collect::<Result<Vec<_>>>()?;
        let top = top.iter().map(|c| field.ratio_expr(c)).collect::<Result<Vec<_>>>()?;
        match &c[..] {
            [_, a] => {
                let k = divide(top[0].clone(), a.clone())?;
                out.push(if n == 1 {
                    times([k, call(env, "Log", [base])?])?
                } else {
                    let up = 1 - i64::from(n);
                    times([k, Expr::ratio(1, up), power(base, int(up))?])?
                });
            }
            [c, b, a] => {
                let zero = Expr::zero();
                let (e, d) = (top[0].clone(), top.get(1).unwrap_or(&zero).clone());
                out.push(quadratic_part(env, &var, (a, b, c), &d, &e, i64::from(n))?);
            }
            _ => return Ok(None),
        }
    }
    plus(out).map(Some)
}

/// `(d x + e) / (a x^2 + b x + c)^n`.
fn quadratic_part(env: &mut Env, x: &Expr, (a, b, c): (&Expr, &Expr, &Expr), d: &Expr, e: &Expr, n: i64) -> Result<Expr> {
    let q = plus([times([a.clone(), power(x.clone(), int(2))?])?, times([b.clone(), x.clone()])?, c.clone()])?;
    let slope = plus([times([int(2), a.clone(), x.clone()])?, b.clone()])?;
    // The numerator as k q' + rest.
    let k = divide(d.clone(), times([int(2), a.clone()])?)?;
    let rest = minus(e.clone(), times([k.clone(), b.clone()])?)?;
    let first = if n == 1 { times([k, call(env, "Log", [q.clone()])?])? } else { times([k, Expr::ratio(1, 1 - n), power(q.clone(), int(1 - n))?])? };
    let gap = minus(times([int(4), a.clone(), c.clone()])?, power(b.clone(), int(2))?)?;
    // The integral of 1/q, then up by the reduction formula.
    let negative = to_real(&gap).is_some_and(|g| g < 0.0);
    let mut j = if negative {
        let s = sqrt(negate(gap.clone()))?;
        let (l, m) = (call(env, "Log", [minus(slope.clone(), s.clone())?])?, call(env, "Log", [plus([slope.clone(), s.clone()])?])?);
        divide(minus(l, m)?, s)?
    } else {
        let s = sqrt(gap.clone())?;
        divide(times([int(2), call(env, "ArcTan", [divide(slope.clone(), s.clone())?])?])?, s)?
    };
    for m in 1..n {
        let outer = divide(slope.clone(), times([int(m), gap.clone(), power(q.clone(), int(m))?])?)?;
        j = plus([outer, times([divide(times([int(2 * (2 * m - 1)), a.clone()])?, times([int(m), gap.clone()])?)?, j])?])?;
    }
    plus([first, times([rest, j])?])
}

/// `E^(a x + b)` times a sine or cosine of `c x + d`.
fn exponential_wave(env: &mut Env, f: &Expr, x: SymId, _: u32) -> Result<Option<Expr>> {
    let Some([p, q]) = f.args_of("Times") else { return Ok(None) };
    for (exp, wave) in [(p, q), (q, p)] {
        let (base, Some(n)) = split_power(exp) else { continue };
        let Some((name @ ("Sin" | "Cos"), [u])) = wave.as_call() else { continue };
        if !base.is_free_of(x) {
            continue;
        }
        let (Some((a, _)), Some((c, _))) = (linear(env, n, x)?, linear(env, u, x)?) else { continue };
        let a = times([a, call(env, "Log", [base.clone()])?])?;
        let other = call(env, if name == "Sin" { "Cos" } else { "Sin" }, [u.clone()])?;
        let sign = if name == "Sin" { -1 } else { 1 };
        let inside = plus([times([a.clone(), wave.clone()])?, times([int(sign), c.clone(), other])?])?;
        let size = plus([power(a, int(2))?, power(c, int(2))?])?;
        return divide(times([exp.clone(), inside])?, size).map(Some);
    }
    Ok(None)
}

/// Whether a derivative makes the factor simpler: logarithms and inverse functions first, then polynomials.
fn part_rank(e: &Expr, x: SymId) -> Option<u8> {
    let (base, n) = split_power(e);
    let whole = n.is_none_or(|n| matches!(n, Expr::Int(n) if n.is_positive()));
    match base.as_call() {
        Some(("Log" | "ArcTan" | "ArcSin" | "ArcCos", _)) if whole => Some(0),
        _ if base.as_sym() == Some(x) && whole => Some(1),
        Some(("Plus", terms)) if whole && terms.iter().all(|t| t.is_free_of(x) || part_rank(t, x) == Some(1)) => Some(1),
        Some(("Times", fs)) if fs.iter().all(|t| t.is_free_of(x) || part_rank(t, x) == Some(1)) => Some(1),
        _ => None,
    }
}

fn by_parts(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Option<Expr>> {
    let factors = f.args_of("Times").unwrap_or(std::slice::from_ref(f));
    let Some((i, rank)) = factors.iter().enumerate().filter_map(|(i, g)| Some((i, part_rank(g, x)?))).min_by_key(|p| p.1) else { return Ok(None) };
    let rest = times(factors.iter().enumerate().filter(|(j, _)| *j != i).map(|p| p.1.clone()))?;
    // A polynomial alone or against another algebraic factor is no case for this rule.
    let transcendental = |e: &Expr| matches!(e.as_call(), Some(("Sin" | "Cos" | "Sinh" | "Cosh", _))) || matches!(split_power(e), (b, Some(n)) if b.is_free_of(x) && !n.is_free_of(x));
    if rank == 1 && !rest.args_of("Times").unwrap_or(std::slice::from_ref(&rest)).iter().all(transcendental) {
        return Ok(None);
    }
    let u = &factors[i];
    let v = search(env, &rest, x, depth + 1)?;
    let du = derivative(env, u, x)?;
    let next = expand(env, &times([v.clone(), du])?)?;
    let next = crate::cas::simplify::cancel(env, &next)?.0;
    let inner = search(env, &next, x, depth + 1)?;
    minus(times([u.clone(), v])?, inner).map(Some)
}

/// Rational in `x` and roots of one `a x + b`: `t` for the root leaves a rational function of `t`.
fn root_of_linear(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Option<Expr>> {
    /// The base of the roots and their common denominator; `false` where two bases differ.
    fn roots(e: &Expr, x: SymId, found: &mut Option<Expr>, m: &mut i64) -> bool {
        if let (base, Some(Expr::Rat(r))) = split_power(e) {
            let Some(d) = r.den().to_i64().filter(|d| *d <= 12) else { return false };
            if !base.is_free_of(x) {
                if found.get_or_insert_with(|| base.clone()) != base {
                    return false;
                }
                while *m % d != 0 {
                    *m += 1;
                }
                return true;
            }
        }
        !e.any_child(&mut |c| !roots(c, x, found, m))
    }
    fn rewrite(e: &Expr, base: &Expr, m: i64, t: &Expr) -> Result<Expr> {
        match split_power(e) {
            (b, Some(Expr::Rat(r))) if b == base => power(t.clone(), Expr::rat(&**r * &BigRat::from_i64(m))),
            _ => {
                let mut failed = None;
                let new = e.map_children(&mut |c| rewrite(c, base, m, t).unwrap_or_else(|error| {
                    failed = Some(error);
                    c.clone()
                }));
                failed.map_or(Ok(new), Err)
            }
        }
    }
    let (mut found, mut m) = (None, 1);
    if !roots(f, x, &mut found, &mut m) || m > 60 {
        return Ok(None);
    }
    let Some(base) = found else { return Ok(None) };
    let Some((a, b)) = linear(env, &base, x)? else { return Ok(None) };
    let name = env.unique("t");
    let t = Expr::Sym(name);
    let at = divide(minus(power(t.clone(), int(m))?, b)?, a.clone())?;
    let inside = rewrite(f, &base, m, &t)?.replace_sym(x, &at);
    let slope = divide(times([int(m), power(t.clone(), int(m - 1))?])?, a)?;
    let before = env.conditions.clone();
    let whole = env.evaluate(&Expr::call("Times", [inside, slope]));
    // What cancels here is about the root, not about the answer.
    env.conditions = before;
    let whole = whole?;
    let whole = crate::cas::simplify::cancel(env, &whole)?.0;
    let result = search(env, &whole, name, depth + 1)?;
    env.substitute(&result, name, &power(base, Expr::ratio(1, m))?).map(Some)
}

/// `g(u) u'` for each subexpression `u`.
fn substitution(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Option<Expr>> {
    fn collect(e: &Expr, x: SymId, out: &mut Vec<Expr>) {
        if e.is_atom() || e.is_free_of(x) {
            return;
        }
        if !out.contains(e) {
            out.push(e.clone());
        }
        // x^4 also offers x^2.
        if let (base, Some(Expr::Int(n))) = split_power(e) {
            if let Some(n) = n.to_i64().filter(|n| n.abs() > 2 && n % 2 == 0) {
                if let Ok(half) = power(base.clone(), int(n.abs() / 2)) {
                    out.push(half);
                }
            }
        }
        if let Expr::Call(_, args) = e {
            args.iter().for_each(|a| collect(a, x, out));
        }
    }
    let mut candidates = Vec::new();
    collect(f, x, &mut candidates);
    candidates.retain(|u| u != f && u.args_of("Times").is_none_or(|t| t.iter().filter(|t| !t.is_free_of(x)).count() > 1 || t.iter().any(|t| t.as_sym() != Some(x))));
    candidates.sort_by_key(|u| std::cmp::Reverse(u.leaf_count()));
    for u in candidates {
        env.charge(100)?;
        if linear(env, &u, x)?.is_some() && u.as_sym().is_none() && !matches!(u.as_call(), Some(("Plus", _))) {
            continue;
        }
        let du = derivative(env, &u, x)?;
        if du.is_zero() {
            continue;
        }
        let (quotient, _) = crate::cas::simplify::together(env, &divide(f.clone(), du)?)?;
        let t = env.unique("u");
        let replaced = replace(&quotient, &u, &Expr::Sym(t))?;
        if !replaced.is_free_of(x) || replaced == *f {
            continue;
        }
        match search(env, &replaced, t, depth + 1) {
            Ok(inner) => return env.substitute(&inner, t, &u).map(Some),
            Err(MathsError::NoAnswer(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// `e` with `u` replaced, also where it stands as a power of `u`'s base.
fn replace(e: &Expr, u: &Expr, by: &Expr) -> Result<Expr> {
    if e == u {
        return Ok(by.clone());
    }
    if let ((b, n), (c, Some(m))) = (split_power(e), split_power(u)) {
        if b == c {
            if let (Some(n), Some(m)) = (n.map_or_else(|| Expr::one().as_rat(), Expr::as_rat), m.as_rat()) {
                let ratio = n.div(&m)?;
                if ratio.is_integer() {
                    return power(by.clone(), Expr::rat(ratio));
                }
            }
        }
    }
    match e.as_call() {
        Some(("Plus", a)) => plus(a.iter().map(|a| replace(a, u, by)).collect::<Result<Vec<_>>>()?),
        Some(("Times", a)) => times(a.iter().map(|a| replace(a, u, by)).collect::<Result<Vec<_>>>()?),
        Some(("Power", [b, n])) => power(replace(b, u, by)?, replace(n, u, by)?),
        Some((name, a)) => Ok(Expr::call(name, a.iter().map(|a| replace(a, u, by)).collect::<Result<Vec<_>>>()?)),
        None => Ok(e.clone()),
    }
}

/// Products and powers of sines and cosines, as sums over multiples of the angles.
fn trigonometric(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Option<Expr>> {
    let reduced = trig_reduce(env, f)?;
    if reduced == *f || reduced.leaf_count() > 40 * f.leaf_count() {
        return Ok(None);
    }
    search(env, &reduced, x, depth + 1).map(Some)
}

fn expanded(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Option<Expr>> {
    let open = expand(env, f)?;
    if open == *f || open.args_of("Plus").is_none() {
        return Ok(None);
    }
    search(env, &open, x, depth + 1).map(Some)
}

/// Quotients of sines and cosines of one angle, through `t = tan(x/2)`.
fn half_angle(env: &mut Env, f: &Expr, x: SymId, depth: u32) -> Result<Option<Expr>> {
    let (s, c) = (Expr::call("Sin", [Expr::Sym(x)]), Expr::call("Cos", [Expr::Sym(x)]));
    if !f.contains(&s) && !f.contains(&c) {
        return Ok(None);
    }
    let t = env.unique("t");
    let tan = Expr::Sym(t);
    let below = power(plus([Expr::one(), power(tan.clone(), int(2))?])?, int(-1))?;
    let g = replace(f, &s, &times([int(2), tan.clone(), below.clone()])?)?;
    let g = replace(&g, &c, &times([minus(Expr::one(), power(tan, int(2))?)?, below.clone()])?)?;
    if !g.is_free_of(x) {
        return Ok(None);
    }
    let (g, _) = crate::cas::simplify::together(env, &times([g, int(2), below])?)?;
    let inner = search(env, &g, t, depth + 1)?;
    let half = call(env, "Tan", [times([Expr::ratio(1, 2), Expr::Sym(x)])?])?;
    env.substitute(&inner, t, &half).map(Some)
}

/// The integral of `f` over `x` from `a` to `b`.
pub fn definite(env: &mut Env, f: &Expr, x: SymId, a: &Expr, b: &Expr) -> Result<Expr> {
    if a == b {
        return Ok(Expr::zero());
    }
    if let Some(value) = gaussian(env, f, x, a, b)? {
        return Ok(value);
    }
    let bounds = real_bound(a).and_then(|a| Ok((a, real_bound(b)?))).ok();
    if let Some((lo, hi)) = bounds {
        if lo > hi {
            return definite(env, f, x, b, a).map(negate);
        }
    }
    let found = indefinite(env, f, x)?;
    // Through a pole the antiderivative says nothing. Without one between the ends, it may still jump: the numbers tell.
    let numeric = bounds.filter(|_| f.variables().iter().all(|v| *v == x));
    if let Some((lo, hi)) = numeric {
        let (_, below) = fraction_parts(f)?;
        let safe = below.is_free_of(x) || has_no_zero(env, &below, x, lo, hi)?;
        let area = quadrature(env, f, &[(x, lo, hi)], 1e-9);
        if !safe && area.is_err() {
            return Err(MathsError::NoAnswer(format!("the integral of {f} from {a} to {b} does not converge")));
        }
        let value = between(env, &found, x, a, b)?;
        let (value, _) = crate::cas::simplify::simplify(env, &value, &Default::default(), false)?;
        return match (to_real(&value), area) {
            (Some(v), Ok(area)) if (Cx::real(v) - area).abs() <= 1e-6 * (1.0 + area.abs()) => Ok(value),
            (Some(_), Err(_)) if safe => Ok(value),
            _ => no_answer(f),
        };
    }
    let value = between(env, &found, x, a, b)?;
    shown(env, &value)
}

fn between(env: &mut Env, found: &Expr, x: SymId, a: &Expr, b: &Expr) -> Result<Expr> {
    let upper = limit(env, found, x, b, Side::Below)?;
    let lower = limit(env, found, x, a, Side::Above)?;
    let value = minus(upper, lower)?;
    if value.contains(&Expr::sym("Infinity")) || value.contains(&Expr::sym("Indeterminate")) {
        return Err(MathsError::NoAnswer("the integral does not converge".into()));
    }
    Ok(value)
}

/// `E^(-a x^2 + b x + c)` over the whole line or half of it.
fn gaussian(env: &mut Env, f: &Expr, x: SymId, from: &Expr, to: &Expr) -> Result<Option<Expr>> {
    let half = from.is_zero();
    if !to.is_sym("Infinity") || !half && *from != negate(Expr::sym("Infinity")) {
        return Ok(None);
    }
    let factors = f.args_of("Times").unwrap_or(std::slice::from_ref(f));
    let (constant, rest): (Vec<_>, Vec<_>) = factors.iter().cloned().partition(|g| g.is_free_of(x));
    let [only] = &rest[..] else { return Ok(None) };
    let (base, Some(n)) = split_power(only) else { return Ok(None) };
    if !base.is_sym("E") {
        return Ok(None);
    }
    let Some(p) = polynomial_in(env, n, &Expr::Sym(x))? else { return Ok(None) };
    let [c, b, a] = &p[..] else { return Ok(None) };
    if half && !b.is_zero() {
        return Ok(None);
    }
    let a = negate(a.clone());
    match to_real(&a) {
        Some(v) if v <= 0.0 => return Err(MathsError::NoAnswer("the integral does not converge".into())),
        Some(_) => {}
        None => env.require(crate::expr::Condition::Gt(a.clone(), Expr::zero())),
    }
    let shift = plus([c.clone(), divide(power(b.clone(), int(2))?, times([int(4), a.clone()])?)?])?;
    let area = times([sqrt(divide(Expr::sym("Pi"), a)?)?, power(Expr::sym("E"), shift)?, if half { Expr::ratio(1, 2) } else { Expr::one() }])?;
    times(constant.into_iter().chain([area])).map(Some)
}

/// Nodes and weights of the 15-point Kronrod rule on [0, 1], and the weights of the 7-point Gauss rule within it.
const KRONROD: [(f64, f64, f64); 8] = [
    (0.991455371120812639206854697526329, 0.022935322010529224963732008058970, 0.0),
    (0.949107912342758524526189684047851, 0.063092092629978553290700663189204, 0.129484966168869693270611432679082),
    (0.864864423359769072789712788640926, 0.104790010322250183839876322541518, 0.0),
    (0.741531185599394439863864773280788, 0.140653259715525918745189590510238, 0.279705391489276667901467771423780),
    (0.586087235467691130294144188728258, 0.169004726639267902826583426598550, 0.0),
    (0.405845151377397166906606412076961, 0.190350578064785409913256402421014, 0.381830050505118944950369775488975),
    (0.207784955007898467600689403773245, 0.204432940075298892414161999234649, 0.0),
    (0.0, 0.209482141084727828012999174891714, 0.417959183673469387755102040816327),
];

/// A piece of the range with its estimate, the worst first.
struct Piece {
    lo: f64,
    hi: f64,
    area: Cx,
    error: f64,
}
impl PartialEq for Piece {
    fn eq(&self, o: &Self) -> bool {
        self.error.total_cmp(&o.error).is_eq()
    }
}
impl Eq for Piece {}
impl PartialOrd for Piece {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Piece {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.error.total_cmp(&o.error)
    }
}

type Integrand<'a> = &'a mut dyn FnMut(f64) -> Result<Cx>;

fn kronrod(f: Integrand, lo: f64, hi: f64) -> Result<Piece> {
    let (mid, half) = (0.5 * (lo + hi), 0.5 * (hi - lo));
    let (mut fine, mut coarse) = (Cx::default(), Cx::default());
    for &(x, w, g) in &KRONROD {
        let y = if x == 0.0 { f(mid)? } else { f(mid - half * x)? + f(mid + half * x)? };
        fine = fine + y.scale(w);
        coarse = coarse + y.scale(g);
    }
    Ok(Piece { lo, hi, area: fine.scale(half), error: (fine - coarse).scale(half).abs() })
}

/// A cut that no symmetry of an integrand shares: around a pole in the middle two infinite halves would cancel.
fn uneven_cut(lo: f64, hi: f64) -> f64 {
    lo + 0.381966 * (hi - lo)
}

/// Splits the piece with the largest error until the whole is within `tolerance` (relative).
fn adaptive(f: Integrand, lo: f64, hi: f64, tolerance: f64) -> Result<Cx> {
    let cut = uneven_cut(lo, hi);
    let (a, b) = (kronrod(f, lo, cut)?, kronrod(f, cut, hi)?);
    let (mut area, mut error) = (a.area + b.area, a.error + b.error);
    let mut pieces = BinaryHeap::from([a, b]);
    for _ in 0..2000 {
        if !area.is_finite() {
            break;
        }
        if error <= tolerance * area.abs() || error <= f64::EPSILON * 50.0 * area.abs().max(1e-300) || error < 1e-15 {
            return Ok(pieces.iter().fold(Cx::default(), |sum, p| sum + p.area));
        }
        let Some(worst) = pieces.pop() else { break };
        let mid = 0.5 * (worst.lo + worst.hi);
        if mid <= worst.lo || mid >= worst.hi {
            break;
        }
        let (a, b) = (kronrod(f, worst.lo, mid)?, kronrod(f, mid, worst.hi)?);
        area = area + (a.area + b.area - worst.area);
        error += a.error + b.error - worst.error;
        pieces.extend([a, b]);
    }
    Err(MathsError::NoAnswer("the integral did not converge".into()))
}

/// The double exponential rule: singularities at the ends do not hurt it.
fn tanh_sinh(f: Integrand, lo: f64, hi: f64, tolerance: f64) -> Result<Cx> {
    let half = 0.5 * (hi - lo);
    let mut at = |t: f64| -> Result<Cx> {
        let u = std::f64::consts::FRAC_PI_2 * t.sinh();
        // The distance from the nearer end, exact also where the point rounds to that end.
        let gap = (hi - lo) / (1.0 + (2.0 * u.abs()).exp());
        let x = if t < 0.0 { lo + gap } else { hi - gap };
        if x <= lo || x >= hi {
            return Ok(Cx::default());
        }
        let weight = std::f64::consts::FRAC_PI_2 * t.cosh() / u.cosh().powi(2);
        let y = f(x)?;
        Ok(if y.is_finite() { y.scale(weight) } else { Cx::default() })
    };
    let mut h = 1.0;
    let mut sum = at(0.0)?;
    for k in 1..=4 {
        sum = sum + at(f64::from(k))? + at(-f64::from(k))?;
    }
    let (mut previous, mut last_change) = (sum.scale(h * half), f64::INFINITY);
    for level in 1..=9 {
        h *= 0.5;
        let mut k = 1.0;
        while k * h <= 4.5 {
            sum = sum + at(k * h)? + at(-k * h)?;
            k += 2.0;
        }
        let area = sum.scale(h * half);
        let change = (area - previous).abs();
        if level > 2 && change <= tolerance.max(1e-14) * area.abs().max(1e-300) {
            return Ok(area);
        }
        // A divergent integral keeps growing.
        if level > 6 && change > 0.5 * last_change {
            break;
        }
        (previous, last_change) = (area, change);
    }
    Err(MathsError::NoAnswer("the integral did not converge".into()))
}

/// The integral over an interval that may be infinite.
fn over_line(f: Integrand, lo: f64, hi: f64, tolerance: f64) -> Result<Cx> {
    if lo > hi {
        return over_line(f, hi, lo, tolerance).map(|v| -v);
    }
    let run = |g: Integrand, lo: f64, hi: f64| match adaptive(g, lo, hi, tolerance) {
        Err(MathsError::NoAnswer(_)) => {
            let cut = uneven_cut(lo, hi);
            Ok(tanh_sinh(g, lo, cut, tolerance)? + tanh_sinh(g, cut, hi, tolerance)?)
        }
        other => other,
    };
    match (lo.is_finite(), hi.is_finite()) {
        (true, true) => run(f, lo, hi),
        // x = lo + t / (1 - t)
        (true, false) => run(&mut |t| Ok(finite(f(lo + t / (1.0 - t))?.scale(1.0 / ((1.0 - t) * (1.0 - t))))), 0.0, 1.0),
        (false, true) => run(&mut |t| Ok(finite(f(hi - t / (1.0 - t))?.scale(1.0 / ((1.0 - t) * (1.0 - t))))), 0.0, 1.0),
        // x = t / (1 - t^2)
        (false, false) => run(
            &mut |t| {
                let d = 1.0 - t * t;
                Ok(finite(f(t / d)?.scale((1.0 + t * t) / (d * d))))
            },
            -1.0,
            1.0,
        ),
    }
}

/// Far out a vanishing integrand times an overflowing weight is zero.
fn finite(y: Cx) -> Cx {
    let known = |x: f64| if x.is_nan() { 0.0 } else { x };
    Cx::new(known(y.re), known(y.im))
}

/// The numbers under a [`quadrature`] on the way from its ranges to the integrand.
struct Integral<'a> {
    env: &'a mut Env,
    program: NumProg,
    /// Whether the integrand needs complex numbers.
    complex: bool,
    point: Vec<f64>,
    scratch: (Vec<f64>, Vec<Cx>),
}

impl Integral<'_> {
    fn value(&mut self) -> Result<Cx> {
        self.env.charge(self.program.ops.len() as u64)?;
        if !self.complex {
            let mut y = [0.0];
            self.program.run(&self.point, &mut self.scratch.0, &mut y);
            // A library function may have a complex value for a real argument.
            if !y[0].is_nan() || !self.program.uses_external() {
                return Ok(Cx::real(y[0]));
            }
        }
        let z: Vec<Cx> = self.point.iter().map(|x| Cx::real(*x)).collect();
        let mut y = [Cx::default()];
        self.program.run(&z, &mut self.scratch.1, &mut y);
        Ok(y[0])
    }

    fn over(&mut self, ranges: &[(SymId, f64, f64)], tolerance: f64) -> Result<Cx> {
        let Some((&(_, lo, hi), rest)) = ranges.split_first() else { return self.value() };
        // Inner integrals are more accurate than the outer one that sums them.
        over_line(
            &mut |x| {
                self.point.push(x);
                let y = self.over(rest, tolerance * 0.1);
                self.point.pop();
                y
            },
            lo,
            hi,
            tolerance,
        )
    }
}

/// The integral of `f`, which may have complex values, over a box, the first range outermost.
pub fn quadrature(env: &mut Env, f: &Expr, ranges: &[(SymId, f64, f64)], tolerance: f64) -> Result<Cx> {
    let names: Vec<SymId> = ranges.iter().map(|r| r.0).collect();
    let program = NumProg::compile(&[f.clone()], &names)?;
    let complex = program.uses_imaginary();
    Integral { env, program, complex, point: Vec::new(), scratch: Default::default() }.over(ranges, tolerance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kronrod_rule_is_exact_for_its_degree() {
        for n in (0..=22).step_by(2) {
            let p = kronrod(&mut |x: f64| Ok(Cx::real(x.powi(n))), -1.0, 1.0).unwrap();
            assert!((p.area.re - 2.0 / (f64::from(n) + 1.0)).abs() < 1e-14, "{n}");
        }
    }

    #[test]
    fn hard_integrals_converge() {
        let mut env = Env::new();
        let mut area = |f: &str, lo: f64, hi: f64| {
            let f = crate::syntax::formula(f).unwrap();
            quadrature(&mut env, &f, &[(SymId::new("x"), lo, hi)], 1e-12).map(|z| z.re)
        };
        let inf = f64::INFINITY;
        assert!((area("ln(x)", 0.0, 1.0).unwrap() + 1.0).abs() < 1e-10);
        assert!((area("1/sqrt(x)", 0.0, 1.0).unwrap() - 2.0).abs() < 1e-7);
        assert!((area("exp(-x**2)", -inf, inf).unwrap() - std::f64::consts::PI.sqrt()).abs() < 1e-12);
        assert!((area("1/(1 + x**2)", 0.0, inf).unwrap() - std::f64::consts::FRAC_PI_2).abs() < 1e-12);
        assert!(area("1/x", 0.0, 1.0).is_err() && area("1/x", -1.0, 1.0).is_err());
    }
}
