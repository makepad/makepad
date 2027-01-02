//! Equations: exact solutions, roots by iteration, and differential equations.

use crate::cas::calculus::{call, derivative};
use crate::cas::field::Field;
use crate::cas::poly::{Poly, Ratio};
use crate::cas::simplify::{polynomial_in, simplify, Assumptions};
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, sqrt, times};
use crate::expr::numeric::{to_complex, NumProg};
use crate::expr::value::is_constant;
use crate::expr::{Env, Expr, SymId};
use crate::num::Cx;

fn no_answer<T>(message: impl Into<String>) -> Result<T> {
    Err(MathsError::NoAnswer(message.into()))
}

fn int(n: i64) -> Expr {
    Expr::int(n)
}

/// `lhs - rhs` of an equation; an expression alone stands for `e == 0`.
pub fn residual(equation: &Expr) -> Result<Expr> {
    match equation.args_of("Equal") {
        Some([a, b]) => minus(a.clone(), b.clone()),
        Some(_) => Err(MathsError::Argument("an equation has two sides".into())),
        None => Ok(equation.clone()),
    }
}

/// One solution: a value for each variable that it fixes.
pub type Solution = Vec<(SymId, Expr)>;

/// The exact solutions of `f == 0` for `x`, each once.
pub fn roots(env: &mut Env, f: &Expr, x: SymId) -> Result<Vec<Expr>> {
    env.deeper(12, |env| roots_inside(env, f, x))
}

fn roots_inside(env: &mut Env, f: &Expr, x: SymId) -> Result<Vec<Expr>> {
    let mut field = Field::new(&[f]);
    let r = field.ratio(f, env)?;
    let mut out: Vec<Expr> = Vec::new();
    for (p, _) in r.num.factor(env)?.1 {
        // The one kernel through which this factor depends on x.
        let through: Vec<usize> = p.variables().into_iter().filter(|&v| !field.kernels()[v].is_free_of(x)).collect();
        let found = match &through[..] {
            [] => continue,
            &[v] => {
                let c = p.coefficients(v).iter().map(|c| field.poly_expr(c)).collect::<Result<Vec<_>>>()?;
                let u = field.kernels()[v].clone();
                let mut found = Vec::new();
                for value in polynomial_roots(env, &c)? {
                    if u.as_sym() == Some(x) { found.push(value) } else { found.extend(invert(env, &u, &value, x)?) }
                }
                found
            }
            _ => mixed(env, &field, &p, &through, x)?,
        };
        for value in found {
            let value = simplify(env, &value, &Assumptions::default(), false)?.0;
            if !out.contains(&value) && is_root(f, x, &value) {
                out.push(value);
            }
        }
    }
    order(&mut out);
    Ok(out)
}

/// Real roots by size, then the others; symbolic ones keep their order.
fn order(roots: &mut [Expr]) {
    if roots.iter().all(|r| to_complex(r).is_some()) {
        let key = |r: &Expr| to_complex(r).unwrap_or(Cx::real(f64::NAN));
        roots.sort_by(|a, b| {
            let (a, b) = (key(a), key(b));
            (a.im.abs() > 1e-12).cmp(&(b.im.abs() > 1e-12)).then(a.re.total_cmp(&b.re)).then(a.im.total_cmp(&b.im))
        });
    }
}

/// Whether a candidate satisfies `f`, for numbers; a symbolic one is taken from its derivation.
fn is_root(f: &Expr, x: SymId, value: &Expr) -> bool {
    let Some(z) = to_complex(value) else { return true };
    let Ok(program) = NumProg::compile(&[f.clone()], &[x]) else { return true };
    let y: Cx = program.eval(&[z]);
    let near: Cx = program.eval(&[z + Cx::new(1e-3, 2e-3)]);
    y.is_finite() && y.abs() <= 1e-7 * (1.0 + near.abs()) * 1e2
}

/// A factor with `x` and one of its roots, such as `x - sqrt(x + 2)`: the root isolated and squared away.
fn mixed(env: &mut Env, field: &Field, p: &Poly, through: &[usize], x: SymId) -> Result<Vec<Expr>> {
    for &v in through {
        let Some([base, n]) = field.kernels()[v].args_of("Power") else { continue };
        let Some(q) = n.as_rat().filter(|r| !r.is_integer()).and_then(|r| r.den().to_i64()) else { continue };
        let c = p.coefficients(v);
        // r^k = -c0 / ck, then both sides to the q-th power.
        let used: Vec<usize> = (1..c.len()).filter(|&k| !c[k].is_zero()).collect();
        let [k] = used[..] else { continue };
        let rest = field.ratio_expr(&Ratio::new(c[0].neg(), c[k].clone(), env)?)?;
        let next = minus(power(base.clone(), int(k as i64))?, power(rest, int(q))?)?;
        return roots(env, &next, x);
    }
    no_answer("no method solves this equation exactly")
}

/// The `x` with `u(x) == value`, for a function `u` with an inverse.
fn invert(env: &mut Env, u: &Expr, value: &Expr, x: SymId) -> Result<Vec<Expr>> {
    let mut targets: Vec<(Expr, Expr)> = Vec::new();
    match u.as_call() {
        Some(("Power", [base, n])) if n.is_free_of(x) => targets.push((base.clone(), power(value.clone(), power(n.clone(), int(-1))?)?)),
        Some(("Power", [base, n])) if base.is_free_of(x) => {
            if value.is_zero() {
                return Ok(Vec::new());
            }
            let ratio = divide(call(env, "Log", [value.clone()])?, call(env, "Log", [base.clone()])?)?;
            targets.push((n.clone(), ratio));
        }
        Some(("Log", [a])) => targets.push((a.clone(), power(Expr::sym("E"), value.clone())?)),
        Some((name @ ("Sin" | "Cos" | "Tan"), [a])) => {
            env.require(crate::expr::Condition::Note("angles repeat: one full turn is listed".into()));
            let first = call(env, match name { "Sin" => "ArcSin", "Cos" => "ArcCos", _ => "ArcTan" }, [value.clone()])?;
            targets.push((a.clone(), first.clone()));
            match name {
                "Sin" => targets.push((a.clone(), minus(Expr::sym("Pi"), first)?)),
                "Cos" => targets.push((a.clone(), negate(first))),
                _ => {}
            }
        }
        Some((name @ ("ArcSin" | "ArcCos" | "ArcTan"), [a])) => {
            let inverse = match name { "ArcSin" => "Sin", "ArcCos" => "Cos", _ => "Tan" };
            targets.push((a.clone(), call(env, inverse, [value.clone()])?));
        }
        Some(("Sinh", [a])) => {
            let root = sqrt(plus([power(value.clone(), int(2))?, Expr::one()])?)?;
            targets.push((a.clone(), call(env, "Log", [plus([value.clone(), root])?])?));
        }
        Some(("Cosh", [a])) => {
            let root = sqrt(minus(power(value.clone(), int(2))?, Expr::one())?)?;
            let up = call(env, "Log", [plus([value.clone(), root])?])?;
            targets.extend([(a.clone(), up.clone()), (a.clone(), negate(up))]);
        }
        Some(("Tanh", [a])) => {
            let ratio = divide(plus([Expr::one(), value.clone()])?, minus(Expr::one(), value.clone())?)?;
            targets.push((a.clone(), times([Expr::ratio(1, 2), call(env, "Log", [ratio])?])?));
        }
        Some(("Abs", [a])) => targets.extend([(a.clone(), value.clone()), (a.clone(), negate(value.clone()))]),
        _ => return no_answer(format!("{u} has no inverse here")),
    }
    let mut out = Vec::new();
    for (inner, value) in targets {
        out.extend(roots(env, &minus(inner, value)?, x)?);
    }
    Ok(out)
}

/// The roots of `c[0] + c[1] u + ...` in radicals, or as numbers where there are none and the coefficients are numbers.
fn polynomial_roots(env: &mut Env, c: &[Expr]) -> Result<Vec<Expr>> {
    let half = Expr::ratio(1, 2);
    // u^n == value, and polynomials in u^k.
    let step = (1..c.len()).filter(|&i| !c[i].is_zero()).fold(0, |g, i| {
        let (mut a, mut b) = (g, i);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    });
    if step > 1 {
        let inner: Vec<Expr> = c.iter().step_by(step).cloned().collect();
        let mut out = Vec::new();
        for value in polynomial_roots(env, &inner)? {
            out.extend(nth_roots(env, &value, step as i64)?);
        }
        return Ok(out);
    }
    match c {
        [] | [_] => Ok(Vec::new()),
        [b, a] => Ok(vec![negate(divide(b.clone(), a.clone())?)]),
        [c, b, a] => {
            let discriminant = minus(power(b.clone(), int(2))?, times([int(4), a.clone(), c.clone()])?)?;
            let discriminant = crate::cas::simplify::factor(env, &discriminant)?.0;
            let root = sqrt(discriminant)?;
            let below = power(times([int(2), a.clone()])?, int(-1))?;
            [negate(root.clone()), root].into_iter().map(|r| times([plus([negate(b.clone()), r])?, below.clone()])).collect()
        }
        [d, c, b, a] => {
            // Cardano, on t^3 + p t + q with u = t - b / 3.
            let (b, c, d) = (divide(b.clone(), a.clone())?, divide(c.clone(), a.clone())?, divide(d.clone(), a.clone())?);
            let p = minus(c.clone(), times([Expr::ratio(1, 3), power(b.clone(), int(2))?])?)?;
            let q = plus([times([Expr::ratio(2, 27), power(b.clone(), int(3))?])?, times([Expr::ratio(-1, 3), b.clone(), c])?, d])?;
            let (p, q) = (simplify(env, &p, &Assumptions::default(), false)?.0, simplify(env, &q, &Assumptions::default(), false)?.0);
            let shift = times([Expr::ratio(-1, 3), b])?;
            let inside = plus([times([Expr::ratio(1, 4), power(q.clone(), int(2))?])?, times([Expr::ratio(1, 27), power(p.clone(), int(3))?])?])?;
            let cube = plus([times([Expr::ratio(-1, 2), q])?, sqrt(inside)?])?;
            let first = power(cube, Expr::ratio(1, 3))?;
            let mut out = Vec::new();
            for turn in unit_roots(3)? {
                let one = times([first.clone(), turn])?;
                let other = divide(p.clone(), times([int(3), one.clone()])?)?;
                out.push(plus([shift.clone(), one, negate(other)])?);
            }
            Ok(out)
        }
        [e, d, c, b, a] => {
            // Ferrari, on y^4 + p y^2 + q y + r with u = y - b / 4.
            let [b, c, d, e] = [b, c, d, e].map(|k| divide(k.clone(), a.clone()));
            let (b, c, d, e) = (b?, c?, d?, e?);
            let sq = |e: &Expr, n: i64| power(e.clone(), int(n));
            let p = plus([c.clone(), times([Expr::ratio(-3, 8), sq(&b, 2)?])?])?;
            let q = plus([d.clone(), times([Expr::ratio(-1, 2), b.clone(), c.clone()])?, times([Expr::ratio(1, 8), sq(&b, 3)?])?])?;
            let r = plus([e, times([Expr::ratio(-1, 4), b.clone(), d])?, times([Expr::ratio(1, 16), sq(&b, 2)?, c])?, times([Expr::ratio(-3, 256), sq(&b, 4)?])?])?;
            let tidy = |env: &mut Env, e: &Expr| simplify(env, e, &Assumptions::default(), false).map(|s| s.0);
            let (p, q, r) = (tidy(env, &p)?, tidy(env, &q)?, tidy(env, &r)?);
            let shift = times([Expr::ratio(-1, 4), b])?;
            if q.is_zero() {
                let mut out = Vec::new();
                for y in polynomial_roots(env, &[r, Expr::zero(), p, Expr::zero(), Expr::one()])? {
                    out.push(plus([shift.clone(), y])?);
                }
                return Ok(out);
            }
            // 8 m^3 + 8 p m^2 + (2 p^2 - 8 r) m - q^2 has a root that is not 0.
            let resolvent = [negate(sq(&q, 2)?), minus(times([int(2), sq(&p, 2)?])?, times([int(8), r])?)?, times([int(8), p.clone()])?, int(8)];
            let Some(m) = polynomial_roots(env, &resolvent)?.into_iter().find(|m| to_complex(m).is_none_or(|z| z.abs() > 1e-9)) else {
                return no_answer("the quartic has no resolvent root");
            };
            let s = sqrt(times([int(2), m.clone()])?)?;
            let mut out = Vec::new();
            for sign in [1, -1] {
                let inside = plus([times([int(-2), p.clone()])?, times([int(-2), m.clone()])?, times([int(-2 * sign), divide(q.clone(), s.clone())?])?])?;
                let root = sqrt(inside)?;
                for side in [1, -1] {
                    out.push(plus([shift.clone(), times([half.clone(), plus([times([int(sign), s.clone()])?, times([int(side), root.clone()])?])?])?])?);
                }
            }
            Ok(out)
        }
        _ => {
            let Some(numbers) = c.iter().map(to_complex).collect::<Option<Vec<_>>>() else {
                return no_answer(format!("a polynomial of degree {} has no solution in radicals in general", c.len() - 1));
            };
            env.note(format!("degree {}: the roots are numeric", c.len() - 1));
            Ok(aberth(&numbers)?.into_iter().map(Expr::complex).collect())
        }
    }
}

/// `E^(2 Pi I k / n)` for each `k`.
fn unit_roots(n: i64) -> Result<Vec<Expr>> {
    let i = || Expr::sym("I");
    let half_root = |s: i64, k: i64| plus([Expr::ratio(k, 2), times([Expr::ratio(s, 2), i(), sqrt(int(3))?])?]);
    Ok(match n {
        1 => vec![Expr::one()],
        2 => vec![Expr::one(), int(-1)],
        3 => vec![Expr::one(), half_root(1, -1)?, half_root(-1, -1)?],
        4 => vec![Expr::one(), i(), int(-1), negate(i())],
        6 => vec![Expr::one(), half_root(1, 1)?, half_root(1, -1)?, int(-1), half_root(-1, -1)?, half_root(-1, 1)?],
        _ => (0..n).map(|k| power(Expr::sym("E"), times([Expr::ratio(2 * k, n), i(), Expr::sym("Pi")])?)).collect::<Result<_>>()?,
    })
}

fn nth_roots(env: &mut Env, value: &Expr, n: i64) -> Result<Vec<Expr>> {
    if value.is_zero() {
        return Ok(vec![Expr::zero()]);
    }
    // The real root of a negative number of odd degree comes first.
    let negative = n % 2 == 1 && value.is_negative();
    let size = if negative { negate(value.clone()) } else { value.clone() };
    let mut root = power(size, Expr::ratio(1, n))?;
    if negative {
        root = negate(root);
    }
    let mut out = Vec::new();
    for unit in unit_roots(n)? {
        env.charge(4)?;
        out.push(times([root.clone(), unit])?);
    }
    Ok(out)
}

/// The solutions of a system. Linear systems are solved exactly as a whole; others by solving one equation and
/// substituting into the rest.
pub fn solve(env: &mut Env, equations: &[Expr], variables: &[SymId]) -> Result<Vec<Solution>> {
    let system = equations.iter().map(residual).collect::<Result<Vec<_>>>()?;
    if let ([f], [x]) = (&system[..], variables) {
        if f.is_free_of(*x) {
            return if f.is_zero() { no_answer("every value is a solution") } else { Ok(Vec::new()) };
        }
        return Ok(roots(env, f, *x)?.into_iter().map(|v| vec![(*x, v)]).collect());
    }
    if let Some(solution) = linear_system(env, &system, variables)? {
        return Ok(solution);
    }
    let found = eliminate(env, &system, variables)?;
    let mut out: Vec<Solution> = Vec::new();
    for mut s in found {
        s.sort_by_key(|p| variables.iter().position(|v| *v == p.0));
        if !out.contains(&s) && system.iter().all(|f| satisfies(f, &s)) {
            out.push(s);
        }
    }
    Ok(out)
}

fn satisfies(f: &Expr, s: &Solution) -> bool {
    let (names, values): (Vec<_>, Vec<_>) = s.iter().cloned().unzip();
    let Some(z) = values.iter().map(to_complex).collect::<Option<Vec<_>>>() else { return true };
    NumProg::compile(&[f.clone()], &names).map_or(true, |p| p.eval(&z).abs() < 1e-6 * (1.0 + z.iter().map(|z| z.abs()).fold(0.0, f64::max).powi(2)))
}

/// Gauss' elimination over quotients of polynomials in the other symbols; `None` when the system is not linear.
fn linear_system(env: &mut Env, system: &[Expr], variables: &[SymId]) -> Result<Option<Vec<Solution>>> {
    let all: Vec<&Expr> = system.iter().collect();
    let mut field = Field::new(&all);
    let v: Vec<usize> = variables.iter().map(|x| field.kernel(&Expr::Sym(*x))).collect();
    let mut rows: Vec<Vec<Ratio>> = Vec::new();
    for f in system {
        let r = field.ratio(f, env)?;
        let hidden = r.num.variables().into_iter().any(|i| !v.contains(&i) && variables.iter().any(|x| !field.kernels()[i].is_free_of(*x)));
        if hidden || v.iter().any(|&i| r.den.has(i)) {
            return Ok(None);
        }
        let mut rest = r.num;
        let mut row = Vec::new();
        for &i in &v {
            let c = rest.coefficients(i);
            if c.len() > 2 || c.get(1).is_some_and(|c| v.iter().any(|&j| c.has(j))) {
                return Ok(None);
            }
            row.push(Ratio::poly(c.get(1).cloned().unwrap_or_default()));
            rest = c.first().cloned().unwrap_or_default();
        }
        row.push(Ratio::poly(rest.neg()));
        rows.push(row);
    }
    let n = v.len();
    let mut pivots = Vec::new();
    for column in 0..n {
        let Some(found) = (pivots.len()..rows.len()).find(|&r| !rows[r][column].is_zero()) else { continue };
        let at = pivots.len();
        rows.swap(at, found);
        let k = rows[at][column].recip(env)?;
        for c in &mut rows[at] {
            *c = c.mul(&k, env)?;
        }
        let pivot = rows[at].clone();
        for (r, row) in rows.iter_mut().enumerate() {
            if r != at && !row[column].is_zero() {
                let k = row[column].clone();
                for (c, p) in row.iter_mut().zip(&pivot) {
                    *c = c.sub(&k.mul(p, env)?, env)?;
                }
            }
        }
        pivots.push(column);
    }
    if rows[pivots.len()..].iter().any(|r| !r[n].is_zero()) {
        return Ok(Some(Vec::new()));
    }
    // Free variables stay in the solution as themselves.
    let mut out = Vec::new();
    for (row, &column) in rows.iter().zip(&pivots) {
        let mut terms = vec![field.ratio_expr(&row[n])?];
        for free in (0..n).filter(|c| !pivots.contains(c)) {
            terms.push(times([int(-1), field.ratio_expr(&row[free])?, Expr::Sym(variables[free])])?);
        }
        out.push((variables[column], plus(terms)?));
    }
    Ok(Some(vec![out]))
}

fn eliminate(env: &mut Env, system: &[Expr], variables: &[SymId]) -> Result<Vec<Solution>> {
    let open: Vec<&Expr> = system.iter().filter(|f| !f.is_zero()).collect();
    if open.iter().any(|f| f.variables().iter().all(|v| !variables.contains(v))) {
        return Ok(Vec::new());
    }
    if open.is_empty() || variables.is_empty() {
        return Ok(vec![Vec::new()]);
    }
    // The equation and variable of the lowest degree first.
    let mut choices = Vec::new();
    for (i, f) in open.iter().enumerate() {
        for x in variables.iter().filter(|x| !f.is_free_of(**x)) {
            let c = polynomial_in(env, f, &Expr::Sym(*x))?;
            let others = variables.iter().filter(|y| *y != x && !f.is_free_of(**y)).count();
            let degree = c.as_ref().map_or(99, Vec::len);
            let tangled = c.and_then(|c| c.last().map(|c| variables.iter().any(|v| !c.is_free_of(*v)))).unwrap_or(true);
            choices.push((usize::from(others > 0) + degree + usize::from(tangled) * 4, i, *x));
        }
    }
    choices.sort_by_key(|c| c.0);
    let mut failure = MathsError::NoAnswer("no method solves this system exactly".into());
    'choice: for (_, i, x) in choices {
        let values = match roots(env, open[i], x) {
            Ok(v) => v,
            Err(error) if error.is_stop() => return Err(error),
            Err(error) => {
                failure = error;
                continue;
            }
        };
        let rest: Vec<SymId> = variables.iter().copied().filter(|v| *v != x).collect();
        let mut out = Vec::new();
        for value in values {
            let mut next = Vec::new();
            for (_, f) in open.iter().enumerate().filter(|(j, _)| *j != i) {
                let g = env.substitute(f, x, &value)?;
                next.push(crate::cas::simplify::together(env, &g)?.0);
            }
            match eliminate(env, &next, &rest) {
                Ok(solutions) => {
                    for s in solutions {
                        let mut own = value.clone();
                        for (y, v) in &s {
                            own = env.substitute(&own, *y, v)?;
                        }
                        let own = simplify(env, &own, &Assumptions::default(), false)?.0;
                        let mut s = s;
                        s.push((x, own));
                        out.push(s);
                    }
                }
                Err(error) if error.is_stop() => return Err(error),
                Err(error) => {
                    failure = error;
                    continue 'choice;
                }
            }
        }
        return Ok(out);
    }
    Err(failure)
}

/// All roots of a polynomial at once, by the simultaneous iteration of Aberth and Ehrlich.
pub fn aberth(c: &[Cx]) -> Result<Vec<Cx>> {
    let zero = |z: &Cx| z.re == 0.0 && z.im == 0.0;
    let mut c = c.to_vec();
    while c.last().is_some_and(zero) {
        c.pop();
    }
    let mut out = Vec::new();
    while c.first().is_some_and(zero) {
        c.remove(0);
        out.push(Cx::real(0.0));
    }
    let n = c.len().saturating_sub(1);
    if n == 0 {
        return Ok(out);
    }
    let real = c.iter().all(|z| z.im == 0.0);
    // Value and Newton step; outside the unit circle through the reversed polynomial, so nothing overflows.
    let step = |z: Cx| -> (Cx, bool) {
        let (mut p, mut d, mut size) = (Cx::real(0.0), Cx::real(0.0), 0.0);
        if z.abs() <= 1.0 {
            for k in c.iter().rev() {
                d = d * z + p;
                p = p * z + *k;
                size = size * z.abs() + k.abs();
            }
            return (p / d, p.abs() <= 4.0 * f64::EPSILON * size);
        }
        let w = Cx::real(1.0) / z;
        for k in &c {
            d = d * w + p;
            p = p * w + *k;
            size = size * w.abs() + k.abs();
        }
        let below = (p.scale(n as f64) - w * d) * w;
        (p / below, p.abs() <= 4.0 * f64::EPSILON * size)
    };
    // Starts on circles between Cauchy's bounds, turned so that no symmetry traps the iteration.
    let lead = c[n].abs();
    let bound = (0..n).map(|i| (c[i].abs() / lead).powf(1.0 / (n - i) as f64)).fold(0.0, f64::max);
    let mut z: Vec<Cx> = (0..n).map(|k| Cx::polar(bound * (0.6 + 0.8 * k as f64 / n as f64), 2.0 * std::f64::consts::PI * k as f64 / n as f64 + 0.4)).collect();
    let mut done = vec![false; n];
    for _ in 0..500 {
        for i in 0..n {
            if done[i] {
                continue;
            }
            let (newton, small) = step(z[i]);
            if small || !newton.is_finite() {
                done[i] = small;
                if !small {
                    z[i] = z[i] + Cx::new(1e-6 * bound, 1e-6 * bound);
                }
                continue;
            }
            let repel = (0..n).filter(|&j| j != i).fold(Cx::real(0.0), |s, j| s + Cx::real(1.0) / (z[i] - z[j]));
            let shift = newton / (Cx::real(1.0) - newton * repel);
            if shift.is_finite() {
                z[i] = z[i] - shift;
                done[i] = shift.abs() <= f64::EPSILON * z[i].abs();
            }
        }
        if done.iter().all(|d| *d) {
            break;
        }
    }
    if z.iter().any(|z| !z.is_finite()) {
        return no_answer("the roots did not converge");
    }
    // A root this near the real axis of a real polynomial, without a partner across it, is real.
    if real {
        for i in 0..n {
            let partner = (0..n).any(|j| j != i && (z[j] - z[i].conj()).abs() < 1e-8 * bound && z[j].im * z[i].im < 0.0);
            if z[i].im.abs() < 1e-7 * bound && !partner || z[i].im.abs() <= 1e-14 * z[i].abs() {
                z[i].im = 0.0;
            }
        }
    }
    for z in &mut z {
        if z.re.abs() <= 1e-15 * z.im.abs() {
            z.re = 0.0;
        }
    }
    out.extend(z);
    out.sort_by(|a, b| (a.im != 0.0).cmp(&(b.im != 0.0)).then(a.re.total_cmp(&b.re)).then(a.im.total_cmp(&b.im)));
    Ok(out)
}

/// The numeric roots of an equation: all of a polynomial, else those exact methods find.
pub fn numeric_roots(env: &mut Env, f: &Expr, x: SymId) -> Result<Vec<Cx>> {
    let (top, _) = crate::cas::fraction_parts(&crate::cas::simplify::together(env, f)?.0)?;
    if let Some(c) = polynomial_in(env, &top, &Expr::Sym(x))? {
        if let Some(c) = c.iter().map(to_complex).collect::<Option<Vec<_>>>() {
            return aberth(&c);
        }
    }
    roots(env, f, x)?.iter().map(|r| to_complex(r).ok_or_else(|| MathsError::NoAnswer(format!("{r} is not a number")))).collect()
}

/// Solves `a x = b` in place by elimination with partial pivoting; false for a singular matrix. `a` is row-major.
fn linear_solve(a: &mut [f64], b: &mut [f64]) -> bool {
    let n = b.len();
    for k in 0..n {
        let pivot = (k..n).max_by(|&i, &j| a[i * n + k].abs().total_cmp(&a[j * n + k].abs())).unwrap_or(k);
        if a[pivot * n + k] == 0.0 || !a[pivot * n + k].is_finite() {
            return false;
        }
        if pivot != k {
            (0..n).for_each(|j| a.swap(k * n + j, pivot * n + j));
            b.swap(k, pivot);
        }
        for i in k + 1..n {
            let m = a[i * n + k] / a[k * n + k];
            for j in k..n {
                a[i * n + j] -= m * a[k * n + j];
            }
            b[i] -= m * b[k];
        }
    }
    for i in (0..n).rev() {
        let sum: f64 = (i + 1..n).map(|j| a[i * n + j] * b[j]).sum();
        b[i] = (b[i] - sum) / a[i * n + i];
    }
    true
}

/// Newton's method from a start, with symbolic derivatives where there are any, and steps halved until they help.
pub fn newton(env: &mut Env, system: &[Expr], variables: &[SymId], start: &[f64]) -> Result<Vec<f64>> {
    let n = variables.len();
    if system.len() != n || start.len() != n {
        return Err(MathsError::Argument("find_root needs as many equations as variables".into()));
    }
    let f = NumProg::compile(system, variables)?;
    let mut slopes = Vec::new();
    for g in system {
        for x in variables {
            slopes.push(derivative(env, g, *x)?);
        }
    }
    let symbolic = NumProg::compile(&slopes, variables).ok();
    let norm = |y: &[f64]| y.iter().map(|y| y * y).sum::<f64>().sqrt();
    let mut x = start.to_vec();
    let mut y = f.eval_all(&x);
    for _ in 0..200 {
        env.charge((f.ops.len() * (n + 1)) as u64)?;
        if norm(&y) == 0.0 {
            return Ok(x);
        }
        let mut jacobian = match &symbolic {
            Some(p) => p.eval_all(&x),
            None => (0..n * n).map(|k| NumProg::compile(&system[k / n..=k / n], variables).map(|p| p.derivative(&x, k % n).slope)).collect::<Result<_>>()?,
        };
        let mut step = y.clone();
        if !linear_solve(&mut jacobian, &mut step) {
            // Flat here: move a little and look again.
            x.iter_mut().for_each(|x| *x += 1e-3 * (1.0 + x.abs()));
            y = f.eval_all(&x);
            continue;
        }
        let mut k = 1.0;
        let (next, value) = loop {
            let next: Vec<f64> = x.iter().zip(&step).map(|(x, s)| x - k * s).collect();
            let value = f.eval_all(&next);
            if norm(&value) < norm(&y) || k < 1e-6 {
                break (next, value);
            }
            k *= 0.5;
        };
        let moved = next.iter().zip(&x).all(|(a, b)| (a - b).abs() <= 4.0 * f64::EPSILON * a.abs().max(1e-300));
        let settled = norm(&value) >= norm(&y);
        if !settled {
            (x, y) = (next, value);
        }
        if moved || settled {
            let scale = 1.0 + x.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            return if norm(&y) <= 1e-7 * scale { Ok(x) } else { no_answer("FindRoot did not converge: try another start") };
        }
    }
    no_answer("FindRoot did not converge: try another start")
}

/// Brent's method on a bracket whose ends differ in sign.
pub fn brent(f: &mut dyn FnMut(f64) -> f64, lo: f64, hi: f64) -> Result<f64> {
    let (mut a, mut b, mut fa, mut fb) = (lo, hi, f(lo), f(hi));
    if fa == 0.0 {
        return Ok(a);
    }
    if fb == 0.0 {
        return Ok(b);
    }
    if fa.is_nan() || fb.is_nan() || (fa > 0.0) == (fb > 0.0) {
        return no_answer("the function has the same sign at both ends");
    }
    // b is the best point, a the end across the root, c the previous b.
    let (mut c, mut fc, mut step, mut before) = (a, fa, b - a, b - a);
    for _ in 0..200 {
        if (fb > 0.0) == (fc > 0.0) {
            (c, fc) = (a, fa);
            step = b - a;
            before = step;
        }
        if fc.abs() < fb.abs() {
            (a, b, c) = (b, c, b);
            (fa, fb, fc) = (fb, fc, fb);
        }
        let tolerance = 2.0 * f64::EPSILON * b.abs() + f64::MIN_POSITIVE;
        let mid = 0.5 * (c - b);
        if mid.abs() <= tolerance || fb == 0.0 {
            return Ok(b);
        }
        let mut bisect = true;
        if before.abs() >= tolerance && fa.abs() > fb.abs() {
            let s = fb / fa;
            let (mut p, mut q) = if a == c {
                (2.0 * mid * s, 1.0 - s)
            } else {
                let (q, r) = (fa / fc, fb / fc);
                (s * (2.0 * mid * q * (q - r) - (b - a) * (r - 1.0)), (q - 1.0) * (r - 1.0) * (s - 1.0))
            };
            if p > 0.0 { q = -q } else { p = -p }
            if 2.0 * p < (3.0 * mid * q - (tolerance * q).abs()).min((before * q).abs()) {
                before = step;
                step = p / q;
                bisect = false;
            }
        }
        if bisect {
            step = mid;
            before = mid;
        }
        (a, fa) = (b, fb);
        b += if step.abs() > tolerance { step } else { tolerance.copysign(mid) };
        fb = f(b);
    }
    Ok(b)
}

/// The solution of a system of first-order equations at the steps the method took.
#[derive(Clone, Debug, PartialEq)]
pub struct Trajectory {
    pub t: Vec<f64>,
    /// The states, one after another.
    pub y: Vec<f64>,
    /// The slopes at the same times.
    pub slope: Vec<f64>,
    pub size: usize,
}

impl Trajectory {
    /// Component `i` at time `t`, by the cubic through values and slopes.
    pub fn at(&self, i: usize, t: f64) -> f64 {
        let column = |v: &[f64], k: usize| v[k * self.size + i];
        hermite(&self.t, &|k| (column(&self.y, k), column(&self.slope, k)), t)
    }
}

fn hermite(ts: &[f64], at: &dyn Fn(usize) -> (f64, f64), t: f64) -> f64 {
    let k = ts.partition_point(|s| *s <= t).clamp(1, ts.len().max(2) - 1);
    if ts.len() < 2 {
        return if ts.is_empty() { f64::NAN } else { at(0).0 };
    }
    let (h, ((a, da), (b, db))) = (ts[k] - ts[k - 1], (at(k - 1), at(k)));
    let s = (t - ts[k - 1]) / h;
    let r = 1.0 - s;
    a * (1.0 + 2.0 * s) * r * r + b * s * s * (3.0 - 2.0 * s) + h * s * r * (da * r - db * s)
}

/// How a system of differential equations is stepped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Dormand and Prince's pair of order 5(4), handing over to the implicit one when stability holds its steps back.
    Automatic,
    Explicit,
    /// The L-stable Rosenbrock method of order 2.
    Stiff,
}

/// Dormand-Prince coefficients: the nodes, the stages, and the difference of the two solutions.
const NODES: [f64; 7] = [0.0, 1.0 / 5.0, 3.0 / 10.0, 4.0 / 5.0, 8.0 / 9.0, 1.0, 1.0];
const STAGES: [&[f64]; 7] = [
    &[],
    &[1.0 / 5.0],
    &[3.0 / 40.0, 9.0 / 40.0],
    &[44.0 / 45.0, -56.0 / 15.0, 32.0 / 9.0],
    &[19372.0 / 6561.0, -25360.0 / 2187.0, 64448.0 / 6561.0, -212.0 / 729.0],
    &[9017.0 / 3168.0, -355.0 / 33.0, 46732.0 / 5247.0, 49.0 / 176.0, -5103.0 / 18656.0],
    &[35.0 / 384.0, 0.0, 500.0 / 1113.0, 125.0 / 192.0, -2187.0 / 6784.0, 11.0 / 84.0],
];
const ERRORS: [f64; 7] = [71.0 / 57600.0, 0.0, -71.0 / 16695.0, 71.0 / 1920.0, -17253.0 / 339200.0, 22.0 / 525.0, -1.0 / 40.0];

/// Integrates `y' = f(t, y)`. The program's inputs are `t`, then the state; its outputs the slopes.
pub fn integrate_ode(env: &mut Env, f: &NumProg, y0: &[f64], t0: f64, t1: f64, tolerance: f64, method: Method) -> Result<Trajectory> {
    let n = y0.len();
    let direction = (t1 - t0).signum();
    let mut out = Trajectory { t: vec![t0], y: y0.to_vec(), slope: Vec::new(), size: n };
    let mut scratch = Vec::new();
    let mut inputs = vec![0.0; n + 1];
    let mut slope = |t: f64, y: &[f64], out: &mut [f64]| {
        inputs[0] = t;
        inputs[1..].copy_from_slice(y);
        f.run(&inputs, &mut scratch, out);
    };
    let mut k = vec![vec![0.0; n]; 7];
    slope(t0, y0, &mut k[0]);
    out.slope.extend_from_slice(&k[0]);
    let (mut t, mut y) = (t0, y0.to_vec());
    let scaled = |e: &[f64], a: &[f64], b: &[f64]| {
        let sum: f64 = e.iter().zip(a).zip(b).map(|((e, a), b)| (e / (tolerance * (1e-3 + a.abs().max(b.abs())))).powi(2)).sum();
        (sum / n.max(1) as f64).sqrt()
    };
    let speed = k[0].iter().zip(&y).map(|(d, y)| d.abs() / (1e-3 + y.abs())).fold(0.0, f64::max);
    let mut h = (0.01 / speed.max(1e-6)).min((t1 - t0).abs() * 0.1);
    let mut stiff = method == Method::Stiff;
    let mut held_back = 0u32;
    while (t1 - t) * direction > 0.0 {
        env.charge((f.ops.len() * 7) as u64)?;
        if h < 1e-14 * t.abs().max((t1 - t0).abs() * 1e-3) || !h.is_finite() {
            return no_answer(format!("the solution has no finite value beyond t = {t}"));
        }
        let last = h >= (t1 - t).abs();
        let dt = if last { t1 - t } else { h * direction };
        let next = if last { t1 } else { t + dt };
        let (value, error, order) = if stiff {
            rosenbrock(f, t, &y, dt, &k[0], &mut slope)
        } else {
            let mut value = y.clone();
            for s in 1..7 {
                for i in 0..n {
                    value[i] = y[i] + dt * STAGES[s].iter().zip(&k).map(|(a, k)| a * k[i]).sum::<f64>();
                }
                let (_, rest) = k.split_at_mut(s);
                slope(t + NODES[s] * dt, &value, &mut rest[0]);
            }
            let error: Vec<f64> = (0..n).map(|i| dt * ERRORS.iter().zip(&k).map(|(e, k)| e * k[i]).sum::<f64>()).collect();
            (value, error, 5.0)
        };
        let size = scaled(&error, &y, &value);
        if size <= 1.0 && value.iter().all(|v| v.is_finite()) {
            if !stiff && method == Method::Automatic {
                // The last two stages are at one time: their quotient estimates the fastest rate.
                let (mut rate, mut gap) = (0.0, 0.0);
                for i in 0..n {
                    let before = y[i] + dt * STAGES[5].iter().zip(&k).map(|(a, k)| a * k[i]).sum::<f64>();
                    rate += (k[6][i] - k[5][i]).powi(2);
                    gap += (value[i] - before).powi(2);
                }
                // The pair is stable up to a product of rate and step of about 3.3.
                let at_the_limit = gap > 0.0 && (rate / gap).sqrt() * dt.abs() > 3.0;
                held_back = if at_the_limit { held_back + 1 } else { held_back.max(1) - 1 };
                if held_back > 15 {
                    stiff = true;
                }
            }
            t = next;
            y = value;
            let mut d = vec![0.0; n];
            slope(t, &y, &mut d);
            out.t.push(t);
            out.y.extend_from_slice(&y);
            out.slope.extend_from_slice(&d);
            k[0] = d;
        }
        let factor = if size.is_nan() { 0.1 } else { 0.9 * size.max(1e-10).powf(-1.0 / order) };
        h = dt.abs() * factor.clamp(0.1, 5.0);
    }
    Ok(out)
}

/// One step of the two-stage Rosenbrock method with `γ = 1 + 1/√2`; its error is the distance to the linearly implicit
/// Euler step.
fn rosenbrock(f: &NumProg, t: f64, y: &[f64], h: f64, f0: &[f64], slope: &mut dyn FnMut(f64, &[f64], &mut [f64])) -> (Vec<f64>, Vec<f64>, f64) {
    let n = y.len();
    let g = 1.0 + std::f64::consts::FRAC_1_SQRT_2;
    let inputs: Vec<f64> = std::iter::once(t).chain(y.iter().copied()).collect();
    let (mut w, mut ft) = (vec![0.0; n * n], vec![0.0; n]);
    for j in 0..=n {
        let duals: Vec<_> = inputs.iter().enumerate().map(|(i, &x)| crate::expr::numeric::Dual::new(x, if i == j { 1.0 } else { 0.0 })).collect();
        for (i, d) in f.eval_all(&duals).iter().enumerate() {
            if j == 0 { ft[i] = d.slope } else { w[i * n + j - 1] = f64::from(u8::from(i == j - 1)) - g * h * d.slope }
        }
    }
    let nan = || (vec![f64::NAN; n], vec![f64::NAN; n], 2.0);
    let mut k1: Vec<f64> = (0..n).map(|i| f0[i] + g * h * ft[i]).collect();
    if !linear_solve(&mut w.clone(), &mut k1) {
        return nan();
    }
    let middle: Vec<f64> = (0..n).map(|i| y[i] + h * k1[i]).collect();
    let mut f1 = vec![0.0; n];
    slope(t + h, &middle, &mut f1);
    let mut k2: Vec<f64> = (0..n).map(|i| f1[i] - 2.0 * k1[i] - g * h * ft[i]).collect();
    if !linear_solve(&mut w, &mut k2) {
        return nan();
    }
    let value = (0..n).map(|i| y[i] + h * (1.5 * k1[i] + 0.5 * k2[i])).collect();
    let error = (0..n).map(|i| 0.5 * h * (k1[i] + k2[i])).collect();
    (value, error, 2.0)
}

/// `ndsolve([x'(t) == ..., x(0) == ...], [x, ...], [t, a, b])`: for each function a rule to an `InterpolatingFunction`.
pub fn solve_ode(env: &mut Env, equations: &[Expr], functions: &[SymId], t: SymId, (a, b): (f64, f64), tolerance: f64, method: Method) -> Result<Expr> {
    // Order and symbol of f'' [t] or f[t0].
    let applied = |e: &Expr| -> Option<(SymId, usize, Expr)> {
        let Expr::Call(head, args) = e else { return None };
        let [at] = &args[..] else { return None };
        let (f, order) = match crate::syntax::printer::derivative_of(head) {
            Some((f, n)) => (f.as_sym()?, n),
            None => (head.as_sym()?, 0),
        };
        functions.contains(&f).then(|| (f, order, at.clone()))
    };
    fn visit(e: &Expr, f: &mut dyn FnMut(&Expr)) {
        f(e);
        if let Expr::Call(_, args) = e {
            args.iter().for_each(|a| visit(a, f));
        }
    }
    let mut orders: Vec<usize> = vec![0; functions.len()];
    let place = |f: SymId| functions.iter().position(|g| *g == f).unwrap_or(0);
    let (mut dynamics, mut starts) = (Vec::new(), Vec::new());
    for e in equations {
        let mut at_time = false;
        visit(e, &mut |p| {
            if let Some((f, order, at)) = applied(p) {
                if at.as_sym() == Some(t) {
                    at_time = true;
                    let known = &mut orders[place(f)];
                    *known = (*known).max(order);
                }
            }
        });
        if at_time { dynamics.push(residual(e)?) } else { starts.push(residual(e)?) }
    }
    if orders.contains(&0) || dynamics.len() != functions.len() {
        return Err(MathsError::Argument("NDSolve needs one differential equation for each function".into()));
    }
    // A symbol for each f, f', ... of the state, and for the highest derivatives.
    let mut state = Vec::new();
    for (f, order) in functions.iter().zip(&orders) {
        for k in 0..*order {
            state.push((*f, k, env.unique("y")));
        }
    }
    let highest: Vec<SymId> = functions.iter().map(|_| env.unique("d")).collect();
    let flat = |e: &Expr, at_start: bool| -> Expr {
        fn walk(e: &Expr, name: &dyn Fn(&Expr) -> Option<Expr>) -> Expr {
            name(e).unwrap_or_else(|| e.map_children(&mut |c| walk(c, name)))
        }
        let name = |p: &Expr| {
            let (f, order, at) = applied(p)?;
            if at_start == (at.as_sym() == Some(t)) {
                return None;
            }
            if order == orders[place(f)] {
                return Some(Expr::Sym(highest[place(f)]));
            }
            state.iter().find(|s| s.0 == f && s.1 == order).map(|s| Expr::Sym(s.2))
        };
        walk(e, &name)
    };
    let system = dynamics.iter().map(|e| env.evaluate(&flat(e, false))).collect::<Result<Vec<_>>>()?;
    let Some(solution) = linear_system(env, &system, &highest)?.and_then(|s| s.into_iter().next()).filter(|s| s.len() == highest.len()) else {
        return no_answer("the equations do not determine the highest derivatives");
    };
    // The initial state: each condition at one time, which must be an end of the range.
    let mut start_time = None;
    for e in &starts {
        visit(e, &mut |p| {
            if let Some((_, _, at)) = applied(p) {
                start_time = crate::expr::numeric::to_real(&at).or(start_time);
            }
        });
    }
    let symbols: Vec<SymId> = state.iter().map(|s| s.2).collect();
    let starts = starts.iter().map(|e| env.evaluate(&flat(e, true))).collect::<Result<Vec<_>>>()?;
    let Some(initial) = linear_system(env, &starts, &symbols)?.and_then(|s| s.into_iter().next()).filter(|s| s.len() == symbols.len()) else {
        return Err(MathsError::Argument(format!("NDSolve needs {} initial conditions", symbols.len())));
    };
    let y0 = initial
        .iter()
        .map(|(_, v)| crate::expr::numeric::to_real(v).ok_or_else(|| MathsError::Argument(format!("the initial value {v} is not a number"))))
        .collect::<Result<Vec<_>>>()?;
    let slopes: Vec<Expr> = state
        .iter()
        .map(|(f, k, _)| match state.iter().find(|s| s.0 == *f && s.1 == k + 1) {
            Some(next) => Expr::Sym(next.2),
            None => solution.iter().find(|s| s.0 == highest[place(*f)]).map_or_else(Expr::zero, |s| s.1.clone()),
        })
        .collect();
    let mut inputs = vec![t];
    inputs.extend(&symbols);
    if let Some(unknown) = slopes.iter().flat_map(Expr::variables).find(|v| !inputs.contains(v) && !is_constant(v.name())) {
        return Err(MathsError::Argument(format!("`{}` has no value", unknown.name())));
    }
    let program = NumProg::compile(&slopes, &inputs)?;
    let from = start_time.unwrap_or(a);
    let mut run = |to: f64| integrate_ode(env, &program, &y0, from, to, tolerance, method);
    // A start inside the range is integrated both ways.
    let whole = if from <= a {
        run(b)?
    } else {
        let mut back = run(a)?;
        let rows = |v: &[f64]| v.chunks(back.size).rev().flatten().copied().collect::<Vec<_>>();
        let (y, slope) = (rows(&back.y), rows(&back.slope));
        back.t.reverse();
        let mut whole = Trajectory { t: back.t, y, slope, size: back.size };
        if from < b {
            let forward = run(b)?;
            whole.t.extend(&forward.t[1..]);
            whole.y.extend(&forward.y[whole.size..]);
            whole.slope.extend(&forward.slope[whole.size..]);
        }
        whole
    };
    let ts = Expr::vector(whole.t.clone());
    let mut rules = Vec::new();
    for f in functions {
        let i = state.iter().position(|s| s.0 == *f).unwrap_or(0);
        let column = |v: &[f64]| Expr::vector(v.iter().skip(i).step_by(whole.size).copied().collect());
        rules.push(Expr::rule(Expr::Sym(*f), interpolating(ts.clone(), column(&whole.y), column(&whole.slope))));
    }
    Ok(Expr::list([Expr::list(rules)]))
}

/// `interpolating_function(times, values, slopes)`, which applies to a number.
fn interpolating(t: Expr, y: Expr, slope: Expr) -> Expr {
    Expr::call("InterpolatingFunction", [t, y, slope])
}

/// The value of an `InterpolatingFunction` at `t`; `None` outside its range.
pub fn interpolate(params: &[Expr], t: f64) -> Option<f64> {
    let [Expr::PackedF64(_, ts), Expr::PackedF64(_, y), Expr::PackedF64(_, slope)] = params else { return None };
    if ts.is_empty() || t < ts[0] || t > ts[ts.len() - 1] || y.len() != ts.len() || slope.len() != ts.len() {
        return None;
    }
    Some(hermite(ts, &|k| (y[k], slope[k]), t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aberth_finds_clustered_and_distant_roots() {
        // (x - 1)(x - 2)...(x - 8) and x^5 - 10^10.
        let mut c = vec![Cx::real(1.0)];
        for r in 1..=8 {
            let mut next = vec![Cx::real(0.0); c.len() + 1];
            for (i, k) in c.iter().enumerate() {
                next[i + 1] = next[i + 1] + *k;
                next[i] = next[i] - k.scale(f64::from(r));
            }
            c = next;
        }
        for (i, z) in aberth(&c).unwrap().iter().enumerate() {
            assert!((z.re - (i as f64 + 1.0)).abs() < 1e-9 && z.im == 0.0, "{z:?}");
        }
        let far = aberth(&[Cx::real(-1e10), Cx::real(0.0), Cx::real(0.0), Cx::real(0.0), Cx::real(0.0), Cx::real(1.0)]).unwrap();
        assert!((far[0].re - 100.0).abs() < 1e-10 && far[1..].iter().all(|z| (z.abs() - 100.0).abs() < 1e-10));
    }

    #[test]
    fn brent_brackets_to_the_last_digit() {
        let r = brent(&mut |x| x.cos() - x, 0.0, 1.0).unwrap();
        assert!((r - 0.7390851332151607).abs() < 1e-15);
        assert!(brent(&mut |x| x * x + 1.0, 0.0, 1.0).is_err());
    }

    /// `y' = -1000*(y - cos(t))` keeps an explicit method to steps of 0.003.
    #[test]
    fn a_stiff_system_hands_over() {
        let mut env = Env::new();
        let f = crate::syntax::formula("-1000*(y - cos(t))").unwrap();
        let program = NumProg::compile(&[f], &[SymId::new("t"), SymId::new("y")]).unwrap();
        let run = |env: &mut Env, m| integrate_ode(env, &program, &[0.0], 0.0, 100.0, 1e-3, m).unwrap();
        let (automatic, explicit) = (run(&mut env, Method::Automatic), run(&mut env, Method::Explicit));
        assert!(automatic.t.len() * 10 < explicit.t.len(), "{} {}", automatic.t.len(), explicit.t.len());
        assert!((automatic.at(0, 100.0) - 100f64.cos()).abs() < 2e-3);
    }
}
