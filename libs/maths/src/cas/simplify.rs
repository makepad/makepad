//! Equivalent forms of an expression, and the check that two expressions are equal.
//!
//! A transformation that only holds away from some points says so: the conditions come with the result.

use crate::cas::field::Field;
use crate::cas::poly::{over_ratios, Poly, Ratio};
use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, times};
use crate::expr::numeric::{enclose, NumProg};
use crate::expr::value::{split_coefficient, split_power};
use crate::expr::{Condition, Conditions, Env, EvalResult, Evidence, Expr, SymId};
use crate::num::{BigRat, Interval};

/// An expression and what it needs to equal the one it came from.
pub type Conditional = (Expr, Vec<Condition>);

/// `e` as one fraction in lowest terms.
pub fn together(env: &mut Env, e: &Expr) -> Result<Conditional> {
    let mut field = Field::new(&[e]);
    let r = field.ratio(e, env)?;
    let conditions = field.conditions(&r.den, env)?;
    Ok((field.ratio_expr(&r)?, conditions))
}

/// Each term of `e` in lowest terms.
pub fn cancel(env: &mut Env, e: &Expr) -> Result<Conditional> {
    let Some(terms) = e.args_of("Plus") else { return together(env, e) };
    let (mut out, mut conditions) = (Vec::new(), Vec::new());
    for t in terms {
        let (t, c) = together(env, t)?;
        out.push(t);
        conditions.extend(c);
    }
    Ok((plus(out)?, conditions))
}

/// Products and powers of sums multiplied out; denominators stay as they are.
pub fn expand(env: &mut Env, e: &Expr) -> Result<Expr> {
    env.charge(1)?;
    if let Some(items) = e.items() {
        return Ok(Expr::list(items.iter().map(|i| expand(env, i)).collect::<Result<Vec<_>>>()?));
    }
    if !matches!(e.as_call(), Some(("Plus" | "Times" | "Power" | "Equal", _))) {
        return Ok(e.clone());
    }
    if let Some(sides) = e.args_of("Equal") {
        return Ok(Expr::call("Equal", sides.iter().map(|s| expand(env, s)).collect::<Result<Vec<_>>>()?));
    }
    let mut field = Field::new(&[e]).with_opaque_inverses();
    let r = field.ratio(e, env)?;
    field.ratio_expr(&r)
}

/// The irreducible factors of numerator and denominator over the rationals.
pub fn factor(env: &mut Env, e: &Expr) -> Result<Conditional> {
    let mut field = Field::new(&[e]);
    let r = field.ratio(e, env)?;
    let conditions = field.conditions(&r.den, env)?;
    let mut out = Vec::new();
    for (p, sign) in [(&r.num, 1), (&r.den, -1)] {
        let (front, factors) = p.factor(env)?;
        out.push(power(Expr::rat(front), Expr::int(sign))?);
        for (f, n) in factors {
            out.push(power(field.poly_expr(&f)?, Expr::int(i64::from(n) * sign))?);
        }
    }
    Ok((times(out)?, conditions))
}

/// `e` as a polynomial in `x`, each power once.
pub fn collect(env: &mut Env, e: &Expr, x: &Expr) -> Result<Expr> {
    let mut field = Field::new(&[e]);
    let v = field.kernel(x);
    let r = field.ratio(e, env)?;
    if r.den.has(v) {
        return Ok(e.clone());
    }
    let mut terms = Vec::new();
    for (n, c) in r.num.coefficients(v).iter().enumerate() {
        let c = field.ratio_expr(&Ratio::new(c.clone(), r.den.clone(), env)?)?;
        terms.push(times([c, power(x.clone(), Expr::int(n as i64))?])?);
    }
    plus(terms)
}

/// The coefficients of `e` as a polynomial in `x`, from the constant up; `None` when it is none.
pub fn polynomial_in(env: &mut Env, e: &Expr, x: &Expr) -> Result<Option<Vec<Expr>>> {
    let mut field = Field::new(&[e]);
    let v = field.kernel(x);
    let r = field.ratio(e, env)?;
    let hidden = |k: &Expr| k != x && k.contains(x);
    if r.den.has(v) || r.num.variables().iter().chain(&r.den.variables()).any(|&i| hidden(&field.kernels()[i])) {
        return Ok(None);
    }
    let coefficients = r.num.coefficients(v).iter().map(|c| field.ratio_expr(&Ratio::new(c.clone(), r.den.clone(), env)?)).collect::<Result<_>>()?;
    Ok(Some(coefficients))
}

/// The partial fractions of `e` in `x`.
pub fn apart(env: &mut Env, e: &Expr, x: &Expr) -> Result<Expr> {
    let mut field = Field::new(&[e]);
    let v = field.kernel(x);
    let r = field.ratio(e, env)?;
    let (polynomial, parts) = partial_fractions(env, &r, v)?;
    let mut out = vec![dense_expr(&field, &polynomial, x)?];
    for (top, f, n) in parts {
        out.push(times([dense_expr(&field, &top, x)?, power(field.poly_expr(&f)?, Expr::int(-i64::from(n)))?])?);
    }
    plus(out)
}

pub(crate) fn dense_expr(field: &Field, p: &over_ratios::Dense, x: &Expr) -> Result<Expr> {
    plus(p.iter().enumerate().map(|(n, c)| times([field.ratio_expr(c)?, power(x.clone(), Expr::int(n as i64))?])).collect::<Result<Vec<_>>>()?)
}

/// A numerator over a power of an irreducible denominator.
pub(crate) type Part = (over_ratios::Dense, Poly, u32);

/// `r` as a polynomial in `v` and the numerators over the powers of each irreducible factor of its denominator.
pub(crate) fn partial_fractions(env: &mut Env, r: &Ratio, v: usize) -> Result<(over_ratios::Dense, Vec<Part>)> {
    use over_ratios::{div_rem, from_poly, inverse_mod, mul};
    let one = Poly::one();
    let (front, factors) = r.den.factor(env)?;
    // Factors without v scale the numerator.
    let mut scale = Poly::constant(front);
    let mut groups = Vec::new();
    for (f, n) in factors {
        if f.has(v) { groups.push((f, n)) } else { scale = scale.mul(&f.pow(n, env)?) }
    }
    let top = from_poly(&r.num, &scale, v, env)?;
    let mut whole = vec![Ratio::one()];
    for (f, n) in &groups {
        whole = mul(&whole, &from_poly(&f.pow(*n, env)?, &one, v, env)?, env)?;
    }
    let (polynomial, rest) = div_rem(&top, &whole, env)?;
    let mut parts = Vec::new();
    for (f, n) in groups {
        let base = from_poly(&f, &one, v, env)?;
        let own = from_poly(&f.pow(n, env)?, &one, v, env)?;
        let others = div_rem(&whole, &own, env)?.0;
        let inverse = inverse_mod(&others, &own, env)?;
        let mut numerator = div_rem(&mul(&rest, &inverse, env)?, &own, env)?.1;
        // The numerator in powers of f.
        for k in (1..=n).rev() {
            let (q, digit) = div_rem(&numerator, &base, env)?;
            if !digit.is_empty() {
                parts.push((digit, f.clone(), k));
            }
            numerator = q;
        }
    }
    Ok((polynomial, parts))
}

fn rewrite(env: &mut Env, e: &Expr, f: &mut dyn FnMut(&mut Env, &Expr) -> Result<Option<Expr>>) -> Result<Expr> {
    env.deeper(1, |env| rewrite_inside(env, e, f))
}

fn rewrite_inside(env: &mut Env, e: &Expr, f: &mut dyn FnMut(&mut Env, &Expr) -> Result<Option<Expr>>) -> Result<Expr> {
    env.charge(1)?;
    let mut failure = None;
    let inner = e.map_children(&mut |c| {
        rewrite(env, c, f).unwrap_or_else(|error| {
            failure = Some(error);
            c.clone()
        })
    });
    if let Some(error) = failure {
        return Err(error);
    }
    let rebuilt = rebuild(env, inner)?;
    Ok(f(env, &rebuilt)?.unwrap_or(rebuilt))
}

/// The canonical form after an argument changed.
fn rebuild(env: &mut Env, e: Expr) -> Result<Expr> {
    match e.as_call() {
        Some(("Plus", a)) => plus(a.to_vec()),
        Some(("Times", a)) => times(a.to_vec()),
        Some(("Power", [b, n])) => power(b.clone(), n.clone()),
        Some((_, args)) if !args.is_empty() => {
            let Expr::Call(head, args) = &e else { return Ok(e) };
            env.apply(head, args.to_vec())
        }
        _ => Ok(e),
    }
}

/// Sine and cosine of a sum of angles in those of its terms.
fn expand_angle(env: &mut Env, angle: &Expr) -> Result<(Expr, Expr)> {
    let sin_cos = |env: &mut Env, a: &Expr| Ok::<_, MathsError>((env.apply(&Expr::sym("Sin"), vec![a.clone()])?, env.apply(&Expr::sym("Cos"), vec![a.clone()])?));
    let add = |env: &mut Env, (s, c): &(Expr, Expr), (t, d): &(Expr, Expr)| {
        let sin = plus([times([s.clone(), d.clone()])?, times([c.clone(), t.clone()])?])?;
        let cos = minus(times([c.clone(), d.clone()])?, times([s.clone(), t.clone()])?)?;
        Ok::<_, MathsError>((expand(env, &sin)?, expand(env, &cos)?))
    };
    if let Some(terms) = angle.args_of("Plus") {
        let mut acc = (Expr::zero(), Expr::one());
        for t in terms {
            let next = expand_angle(env, t)?;
            acc = add(env, &acc, &next)?;
        }
        return Ok(acc);
    }
    if let (Some(Expr::Int(n)), rest) = split_coefficient(angle) {
        if let Some(n) = n.to_i64() {
            let base = times(rest.to_vec())?;
            let one = sin_cos(env, &base)?;
            let mut acc = one.clone();
            for _ in 1..n.unsigned_abs() {
                env.charge(16)?;
                acc = add(env, &acc, &one)?;
            }
            return Ok(if n < 0 { (negate(acc.0), acc.1) } else { acc });
        }
    }
    sin_cos(env, angle)
}

/// Functions of sums and multiples of angles in functions of the single angles.
pub fn trig_expand(env: &mut Env, e: &Expr) -> Result<Expr> {
    let e = rewrite(env, e, &mut |env, e| {
        Ok(match e.as_call() {
            Some(("Sin", [a])) => Some(expand_angle(env, a)?.0),
            Some(("Cos", [a])) => Some(expand_angle(env, a)?.1),
            Some(("Tan", [a])) if a.args_of("Plus").is_some() || split_coefficient(a).0.is_some() => {
                let (s, c) = expand_angle(env, a)?;
                Some(divide(s, c)?)
            }
            _ => None,
        })
    })?;
    expand(env, &e)
}

/// Products and powers of sines and cosines as sums over multiples of the angles.
pub fn trig_reduce(env: &mut Env, e: &Expr) -> Result<Expr> {
    let e = expand(env, e)?;
    let mut out = Vec::new();
    for term in e.args_of("Plus").unwrap_or(std::slice::from_ref(&e)) {
        // The term is a sum over (is it a sine, its angle) with coefficients, times the factors that are neither.
        let mut waves: Vec<(bool, Expr, BigRat)> = vec![(false, Expr::zero(), BigRat::one())];
        let mut rest = Vec::new();
        for f in term.args_of("Times").unwrap_or(std::slice::from_ref(term)) {
            let (base, n) = split_power(f);
            let n = n.map_or(Some(1), Expr::as_i64).filter(|n| *n > 0);
            let (is_sin, angle, n) = match (base.as_call(), n) {
                (Some(("Sin", [a])), Some(n)) => (true, a, n),
                (Some(("Cos", [a])), Some(n)) => (false, a, n),
                _ => {
                    rest.push(f.clone());
                    continue;
                }
            };
            for _ in 0..n {
                env.charge(waves.len() as u64 * 4)?;
                let mut next: Vec<(bool, Expr, BigRat)> = Vec::new();
                for (sin, a, k) in &waves {
                    let half = k * &BigRat::from_ratio(1, 2).unwrap_or_default();
                    let (sum, difference) = (plus([a.clone(), angle.clone()])?, minus(a.clone(), angle.clone())?);
                    let (kind, plus_sign, minus_sign) = match (sin, is_sin) {
                        (false, false) => (false, 1, 1),
                        (true, true) => (false, -1, 1),
                        (true, false) => (true, 1, 1),
                        (false, true) => (true, 1, -1),
                    };
                    for (angle, sign) in [(sum, plus_sign), (difference, minus_sign)] {
                        let k = &half * &BigRat::from_i64(sign);
                        match next.iter_mut().find(|w| w.0 == kind && w.1 == angle) {
                            Some(w) => w.2 = &w.2 + &k,
                            None => next.push((kind, angle, k)),
                        }
                    }
                }
                waves = next;
            }
        }
        for (is_sin, angle, k) in waves {
            let wave = env.apply(&Expr::sym(if is_sin { "Sin" } else { "Cos" }), vec![angle])?;
            out.push(times(rest.iter().cloned().chain([Expr::rat(k), wave]))?);
        }
    }
    plus(out)
}

/// Tangents and their reciprocals, hyperbolic functions and `E^(I x)` in sines, cosines and real exponentials.
fn to_sin_cos(env: &mut Env, e: &Expr) -> Result<Expr> {
    let exp = |x: &Expr, sign: i64| power(Expr::sym("E"), times([Expr::int(sign), x.clone()])?);
    rewrite(env, e, &mut |env, e| {
        let mut wave = |name: &str, x: &Expr| env.apply(&Expr::sym(name), vec![x.clone()]);
        let half = || Expr::ratio(1, 2);
        Ok(match e.as_call() {
            Some(("Tan", [x])) => Some(divide(wave("Sin", x)?, wave("Cos", x)?)?),
            Some(("Cot", [x])) => Some(divide(wave("Cos", x)?, wave("Sin", x)?)?),
            Some(("Sec", [x])) => Some(divide(Expr::one(), wave("Cos", x)?)?),
            Some(("Csc", [x])) => Some(divide(Expr::one(), wave("Sin", x)?)?),
            Some(("Sinh", [x])) => Some(times([half(), minus(exp(x, 1)?, exp(x, -1)?)?])?),
            Some(("Cosh", [x])) => Some(times([half(), plus([exp(x, 1)?, exp(x, -1)?])?])?),
            Some(("Tanh", [x])) => Some(divide(minus(exp(x, 1)?, exp(x, -1)?)?, plus([exp(x, 1)?, exp(x, -1)?])?)?),
            Some(("Power", [base, exponent])) if base.is_sym("E") => {
                let turn = exponent.args_of("Times").filter(|f| f.iter().any(|f| f.is_sym("I")));
                match turn {
                    Some(factors) => {
                        let angle = times(factors.iter().filter(|f| !f.is_sym("I")).cloned())?;
                        Some(plus([wave("Cos", &angle)?, times([Expr::sym("I"), wave("Sin", &angle)?])?])?)
                    }
                    None => None,
                }
            }
            Some(("Log", [Expr::Int(n)])) if n.is_positive() => log_of_primes(&BigRat::from_int(n.clone()))?,
            Some(("Log", [Expr::Rat(r)])) if !r.is_negative() => log_of_primes(r)?,
            _ => None,
        })
    })
}

fn log_of_primes(r: &BigRat) -> Result<Option<Expr>> {
    let mut out = Vec::new();
    for (n, sign) in [(r.num(), 1), (r.den(), -1)] {
        for (p, k) in crate::cas::field::radicand_parts(n) {
            out.push(times([Expr::int(i64::from(k) * sign), Expr::call("Log", [Expr::Int(p)])])?);
        }
    }
    if out.len() == 1 && r.is_integer() && out[0].args_of("Log").is_some() { Ok(None) } else { plus(out).map(Some) }
}

/// Whether exact algebra shows that `e` is zero wherever it is defined. `false` only says that this method does not.
pub fn is_identically_zero(env: &mut Env, e: &Expr) -> Result<bool> {
    Ok(zero_with_poles(env, e)?.is_some())
}

/// The conditions under which `e` is zero, when it is.
fn zero_with_poles(env: &mut Env, e: &Expr) -> Result<Option<Vec<Condition>>> {
    if e.is_zero() {
        return Ok(Some(Vec::new()));
    }
    let reduced = |env: &mut Env, e: &Expr| -> Result<Option<Vec<Condition>>> {
        let mut field = Field::new(&[e]).with_trig();
        match field.ratio(e, env) {
            Ok(r) if r.is_zero() => field.conditions(&Poly::one(), env).map(Some),
            Ok(_) => Ok(None),
            Err(error) if error.is_stop() => Err(error),
            Err(_) => Ok(None),
        }
    };
    if let Some(conditions) = reduced(env, e)? {
        return Ok(Some(conditions));
    }
    let answer = to_sin_cos(env, e).and_then(|w| trig_expand_deep(env, &w)).and_then(|w| reduced(env, &w));
    match answer {
        Err(error) if !error.is_stop() => Ok(None),
        other => other,
    }
}

/// Opens every angle without expanding products, so the denominators stay in sight.
fn trig_expand_deep(env: &mut Env, e: &Expr) -> Result<Expr> {
    rewrite(env, e, &mut |env, e| {
        Ok(match e.as_call() {
            Some(("Sin", [a])) => Some(expand_angle(env, a)?.0),
            Some(("Cos", [a])) => Some(expand_angle(env, a)?.1),
            _ => None,
        })
    })
}

/// What a reader told about the variables.
#[derive(Clone, Default)]
pub struct Assumptions {
    pub conditions: Vec<Condition>,
}

impl Assumptions {
    /// From `x > 0`, `x != a`, `[...]`, `p && q` and `element(x, "reals")`.
    pub fn new(e: &Expr) -> Assumptions {
        let mut out = Assumptions::default();
        out.read(e);
        out
    }

    fn read(&mut self, e: &Expr) {
        let mut pairs = |args: &[Expr], f: fn(Expr, Expr) -> Condition| self.conditions.extend(args.windows(2).map(|p| f(p[0].clone(), p[1].clone())));
        match e.as_call() {
            Some(("List" | "And", items)) => items.iter().for_each(|i| self.read(i)),
            Some(("Greater", args)) => pairs(args, Condition::Gt),
            Some(("GreaterEqual", args)) => pairs(args, Condition::Ge),
            Some(("Less", args)) => pairs(args, |a, b| Condition::Gt(b, a)),
            Some(("LessEqual", args)) => pairs(args, |a, b| Condition::Ge(b, a)),
            Some(("Unequal", args)) => pairs(args, Condition::Neq),
            Some(("Element", [x, Expr::Sym(set)])) => {
                for x in x.args_of("Alternatives").or(x.args_of("List")).unwrap_or(std::slice::from_ref(x)) {
                    self.conditions.push(Condition::InDomain(x.clone(), set.name().into()));
                }
            }
            _ => {}
        }
    }

    fn bound(&self, x: &Expr, strict: bool) -> bool {
        self.conditions.iter().any(|c| match c {
            Condition::Gt(a, b) => a == x && !b.is_negative() && b.to_f64().is_some(),
            Condition::Ge(a, b) => a == x && b.to_f64().is_some_and(|b| if strict { b > 0.0 } else { b >= 0.0 }),
            _ => false,
        })
    }

    pub fn is_positive(&self, e: &Expr) -> bool {
        if enclose(e).is_some_and(|i| i.lo() > 0.0) || self.bound(e, true) {
            return true;
        }
        match e.as_call() {
            Some(("Plus" | "Times", args)) => args.iter().all(|a| self.is_positive(a)),
            Some(("Power", [b, n])) => self.is_positive(b) && self.is_real(n),
            _ => false,
        }
    }

    pub fn is_nonnegative(&self, e: &Expr) -> bool {
        if self.is_positive(e) || self.bound(e, false) || e.is_zero() {
            return true;
        }
        match e.as_call() {
            Some(("Plus" | "Times", args)) => args.iter().all(|a| self.is_nonnegative(a)),
            Some(("Power", [b, Expr::Int(n)])) => n.is_even() && self.is_real(b) || self.is_nonnegative(b),
            Some(("Abs", [_])) => true,
            _ => false,
        }
    }

    pub fn is_real(&self, e: &Expr) -> bool {
        if enclose(e).is_some() {
            return true;
        }
        let stated = self.conditions.iter().any(|c| match c {
            Condition::Gt(a, b) | Condition::Ge(a, b) => a == e || b == e,
            Condition::InDomain(a, set) => a == e && matches!(&**set, "Reals" | "Integers" | "Rationals"),
            _ => false,
        });
        stated
            || match e.as_call() {
                Some(("Plus" | "Times" | "Sin" | "Cos", args)) => args.iter().all(|a| self.is_real(a)),
                Some(("Power", [b, Expr::Int(_)])) => self.is_real(b),
                _ => false,
            }
    }

    fn is_integer(&self, e: &Expr) -> bool {
        matches!(e, Expr::Int(_))
            || self.conditions.iter().any(|c| matches!(c, Condition::InDomain(a, set) if a == e && &**set == "Integers"))
            || matches!(e.as_call(), Some(("Plus" | "Times", args)) if args.iter().all(|a| self.is_integer(a)))
    }

    /// Whether the assumptions already say what `c` asks.
    pub fn imply(&self, env: &mut Env, c: &Condition) -> Result<bool> {
        if self.conditions.contains(c) {
            return Ok(true);
        }
        let Condition::Neq(a, b) = c else { return Ok(false) };
        let wanted = minus(a.clone(), b.clone())?;
        for known in &self.conditions {
            let (Condition::Neq(p, q) | Condition::Gt(p, q)) = known else { continue };
            let known = minus(p.clone(), q.clone())?;
            if is_identically_zero(env, &minus(wanted.clone(), known.clone())?)? || is_identically_zero(env, &plus([wanted.clone(), known])?)? {
                return Ok(true);
            }
        }
        Ok(self.is_positive(&wanted) || self.is_positive(&negate(wanted)))
    }
}

/// What the assumptions make simpler: roots of squares, absolute values, sines of whole turns.
fn refine(env: &mut Env, e: &Expr, a: &Assumptions) -> Result<Expr> {
    rewrite(env, e, &mut |env, e| {
        Ok(match e.as_call() {
            Some(("Power", [base, n])) if !matches!(n, Expr::Int(_)) => match base.as_call() {
                Some(("Power", [b, m])) if a.is_positive(b) && a.is_real(m) => Some(power(b.clone(), times([m.clone(), n.clone()])?)?),
                Some(("Power", [b, Expr::Int(m)])) if m.is_even() && a.is_real(b) => {
                    let size = env.apply(&Expr::sym("Abs"), vec![b.clone()])?;
                    Some(power(size, times([Expr::Int(m.clone()), n.clone()])?)?)
                }
                Some(("Times", factors)) => {
                    let (good, rest): (Vec<_>, Vec<_>) = factors.iter().cloned().partition(|f| a.is_nonnegative(f));
                    if good.is_empty() {
                        return Ok(None);
                    }
                    let mut out = good.into_iter().map(|f| refine(env, &power(f, n.clone())?, a)).collect::<Result<Vec<_>>>()?;
                    out.push(power(times(rest)?, n.clone())?);
                    Some(times(out)?)
                }
                _ => None,
            },
            Some(("Abs", [x])) if a.is_nonnegative(x) => Some(x.clone()),
            Some(("Abs", [x])) if a.is_nonnegative(&negate(x.clone())) => Some(negate(x.clone())),
            Some(("Log", [x])) if a.is_positive(x) && matches!(x.as_call(), Some(("Power" | "Times", _))) => Some(power_expand(env, e)?),
            Some((f @ ("Sin" | "Cos"), [x])) => {
                let turns = divide(x.clone(), Expr::sym("Pi"))?;
                match a.is_integer(&turns) && !turns.variables().is_empty() {
                    true if f == "Sin" => Some(Expr::zero()),
                    true => Some(power(Expr::int(-1), turns)?),
                    false => None,
                }
            }
            _ => None,
        })
    })
}

/// How much there is to read.
fn weight(e: &Expr) -> usize {
    match e {
        Expr::Int(n) => 1 + n.to_string().len() / 4 + usize::from(n.is_negative()),
        Expr::Rat(_) => 2,
        Expr::Call(head, args) => weight(head) + args.iter().map(weight).sum::<usize>(),
        _ => e.leaf_count(),
    }
}

/// The form with the least to read among the equivalents this module knows.
pub fn simplify(env: &mut Env, e: &Expr, assumptions: &Assumptions, full: bool) -> Result<Conditional> {
    env.deeper(6, |env| simplify_inside(env, e, assumptions, full))
}

fn simplify_inside(env: &mut Env, e: &Expr, assumptions: &Assumptions, full: bool) -> Result<Conditional> {
    env.charge(1)?;
    if let Some(items) = e.items() {
        let (mut out, mut conditions) = (Vec::new(), Vec::new());
        for i in items.iter() {
            let (i, c) = simplify(env, i, assumptions, full)?;
            out.push(i);
            conditions.extend(c);
        }
        return Ok((Expr::list(out), conditions));
    }
    if e.is_atom() {
        return Ok((e.clone(), Vec::new()));
    }
    // An equation or a rule simplifies in each side.
    if let Some((name @ ("Equal" | "Rule" | "Less" | "LessEqual" | "Greater" | "GreaterEqual" | "Unequal"), args)) = e.as_call() {
        let mut conditions = Vec::new();
        let mut out = Vec::new();
        for a in args {
            let (a, c) = simplify(env, a, assumptions, full)?;
            out.push(a);
            conditions.extend(c);
        }
        return Ok((env.apply(&Expr::sym(name), out)?, conditions));
    }
    let mut best = (refine(env, e, assumptions)?, Vec::new());
    let mut seen = vec![best.0.clone()];
    for _ in 0..4 {
        let before = best.clone();
        let mut steps: Vec<fn(&mut Env, &Expr) -> Result<Conditional>> = vec![
            simplify_arguments,
            together,
            cancel,
            factor,
            |env, e| Ok((expand(env, e)?, Vec::new())),
            |env, e| trig_squares(env, e, "Sin", "Cos"),
            |env, e| trig_squares(env, e, "Cos", "Sin"),
            |env, e| Ok((trig_reduce(env, e)?, Vec::new())),
            |env, e| {
                let w = to_sin_cos(env, e)?;
                trig_squares(env, &w, "Sin", "Cos")
            },
        ];
        if full {
            steps.push(|env, e| Ok((trig_expand(env, e)?, Vec::new())));
            steps.push(|env, e| {
                let w = trig_expand(env, e)?;
                trig_squares(env, &w, "Sin", "Cos")
            });
            steps.push(|env, e| {
                let w = to_sin_cos(env, e)?;
                let w = trig_expand_deep(env, &w)?;
                trig_squares(env, &w, "Sin", "Cos")
            });
        }
        for step in steps {
            let (form, conditions) = match step(env, &before.0) {
                Ok(found) => found,
                Err(error) if error.is_stop() => return Err(error),
                Err(_) => continue,
            };
            let form = refine(env, &form, assumptions)?;
            if weight(&form) < weight(&best.0) {
                let mut all = before.1.clone();
                all.extend(conditions);
                best = (form, all);
            }
        }
        if seen.contains(&best.0) {
            break;
        }
        seen.push(best.0.clone());
    }
    let mut conditions = Conditions::default();
    for c in best.1 {
        if !assumptions.imply(env, &c)? {
            conditions.add(c);
        }
    }
    Ok((best.0, conditions.0))
}

fn simplify_arguments(env: &mut Env, e: &Expr) -> Result<Conditional> {
    let Expr::Call(head, args) = e else { return Ok((e.clone(), Vec::new())) };
    if e.args_of("Plus").is_some() || e.args_of("Times").is_some() {
        // Only inside functions: the sum itself is what the other steps work on.
        let mut conditions = Vec::new();
        let args = args
            .iter()
            .map(|a| {
                let (a, c) = simplify_arguments(env, a)?;
                conditions.extend(c);
                Ok(a)
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok((rebuild(env, Expr::Call(head.clone(), args.into()))?, conditions));
    }
    let mut conditions = Vec::new();
    let args = args
        .iter()
        .map(|a| {
            let (a, c) = simplify(env, a, &Assumptions::default(), false)?;
            conditions.extend(c);
            Ok(a)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((rebuild(env, Expr::Call(head.clone(), args.into()))?, conditions))
}

/// Squares of `from` rewritten in `to` (`sin(x)**2` as `1 - cos(x)**2`), then factored if that is shorter.
fn trig_squares(env: &mut Env, e: &Expr, from: &str, to: &str) -> Result<Conditional> {
    let swapped = rewrite(env, e, &mut |_, e| {
        let Some([base, Expr::Int(n)]) = e.args_of("Power") else { return Ok(None) };
        let (Some([x]), Some(n)) = (base.args_of(from), n.to_i64().filter(|n| *n > 1)) else { return Ok(None) };
        let square = minus(Expr::one(), power(Expr::call(to, [x.clone()]), Expr::int(2))?)?;
        let odd = if n % 2 == 1 { base.clone() } else { Expr::one() };
        times([power(square, Expr::int(n / 2))?, odd]).map(Some)
    })?;
    let (flat, conditions) = together(env, &swapped)?;
    let (factored, more) = factor(env, &swapped)?;
    Ok(if weight(&factored) < weight(&flat) { (factored, more) } else { (flat, conditions) })
}

/// Powers and logarithms of products split up, as is right for positive bases.
pub fn power_expand(env: &mut Env, e: &Expr) -> Result<Expr> {
    rewrite(env, e, &mut |_, e| {
        Ok(match e.as_call() {
            Some(("Power", [base, n])) => match base.as_call() {
                Some(("Power", [b, m])) => Some(power(b.clone(), times([m.clone(), n.clone()])?)?),
                Some(("Times", factors)) => Some(times(factors.iter().map(|f| match f.args_of("Power") {
                    Some([b, m]) => power(b.clone(), times([m.clone(), n.clone()])?),
                    _ => power(f.clone(), n.clone()),
                }).collect::<Result<Vec<_>>>()?)?),
                _ => None,
            },
            Some(("Log", [x])) => {
                let mut terms = Vec::new();
                for f in x.args_of("Times").unwrap_or(std::slice::from_ref(x)) {
                    let (b, n) = split_power(f);
                    let log = if b.is_sym("E") { Expr::one() } else { Expr::call("Log", [b.clone()]) };
                    terms.push(times([n.cloned().unwrap_or_else(Expr::one), log])?);
                }
                Some(plus(terms)?).filter(|new| new != e)
            }
            _ => None,
        })
    })
}

/// Real and imaginary part, every variable real; `None` where a part has no closed form here.
pub fn rectangular(e: &Expr) -> Option<(Expr, Expr)> {
    let real = |e: Expr| Some((e, Expr::zero()));
    match e {
        Expr::Complex(re, im) => return Some((Expr::Real(*re), Expr::Real(*im))),
        Expr::Sym(s) if s.name() == "I" => return Some((Expr::zero(), Expr::one())),
        _ if e.is_atom() => return real(e.clone()),
        _ => {}
    }
    let product = |(a, b): (Expr, Expr), (c, d): (Expr, Expr)| {
        let re = minus(times([a.clone(), c.clone()]).ok()?, times([b.clone(), d.clone()]).ok()?).ok()?;
        Some((re, plus([times([a, d]).ok()?, times([b, c]).ok()?]).ok()?))
    };
    match e.as_call()? {
        ("Plus", terms) => {
            let parts = terms.iter().map(rectangular).collect::<Option<Vec<_>>>()?;
            let (re, im): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
            Some((plus(re).ok()?, plus(im).ok()?))
        }
        ("Times", factors) => factors.iter().map(rectangular).try_fold((Expr::one(), Expr::zero()), |acc, f| product(acc, f?)),
        ("Power", [base, n]) if base.is_sym("E") => {
            let (a, b) = rectangular(n)?;
            let size = power(base.clone(), a).ok()?;
            if b.is_zero() {
                return real(size);
            }
            Some((times([size.clone(), Expr::call("Cos", [b.clone()])]).ok()?, times([size, Expr::call("Sin", [b])]).ok()?))
        }
        ("Power", [base, Expr::Int(n)]) => {
            let z = rectangular(base)?;
            if z.1.is_zero() {
                return real(e.clone());
            }
            let n = n.to_i64().filter(|n| n.abs() <= 256)?;
            let mut out = (Expr::one(), Expr::zero());
            for _ in 0..n.abs() {
                out = product(out, z.clone())?;
            }
            if n > 0 {
                return Some(out);
            }
            let size = plus([power(out.0.clone(), Expr::int(2)).ok()?, power(out.1.clone(), Expr::int(2)).ok()?]).ok()?;
            Some((divide(out.0, size.clone()).ok()?, negate(divide(out.1, size).ok()?)))
        }
        ("Power", [base, n]) => {
            let ((a, b), (n, m)) = (rectangular(base)?, rectangular(n)?);
            if !b.is_zero() || !m.is_zero() {
                return None;
            }
            // A real power of a number whose sign is known.
            enclose(&a).filter(|i| i.lo() >= 0.0)?;
            real(power(a, n).ok()?)
        }
        (f @ ("Sin" | "Cos"), [x]) => {
            let (a, b) = rectangular(x)?;
            if b.is_zero() {
                return real(e.clone());
            }
            let call = |f: &str, x: &Expr| Expr::call(f, [x.clone()]);
            if f == "Sin" {
                return Some((times([call("Sin", &a), call("Cosh", &b)]).ok()?, times([call("Cos", &a), call("Sinh", &b)]).ok()?));
            }
            Some((times([call("Cos", &a), call("Cosh", &b)]).ok()?, negate(times([call("Sin", &a), call("Sinh", &b)]).ok()?)))
        }
        ("Tan" | "Sinh" | "Cosh" | "Tanh" | "ArcTan" | "Abs", args) => args.iter().all(|a| rectangular(a).is_some_and(|p| p.1.is_zero())).then(|| (e.clone(), Expr::zero())),
        ("Log", [x]) => {
            enclose(x).filter(|i| i.lo() > 0.0)?;
            real(e.clone())
        }
        _ => None,
    }
}

/// The verdict on a statement.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub evidence: Evidence,
    /// What a proof rests on.
    pub conditions: Vec<Condition>,
    /// A point where the statement fails.
    pub counterexample: Option<Vec<(SymId, Expr)>>,
}

impl Verdict {
    /// Of a statement without variables.
    pub fn settled(holds: bool) -> Verdict {
        Verdict::new(if holds { Evidence::Proved } else { Evidence::Refuted })
    }

    pub(crate) fn new(evidence: Evidence) -> Verdict {
        Verdict { evidence, conditions: Vec::new(), counterexample: None }
    }

    /// As an association for the reader, with the conditions and the counterexample where there are any.
    pub fn to_expr(&self) -> Expr {
        let mut pairs = vec![(Expr::string("evidence"), Expr::string(&format!("{:?}", self.evidence).to_lowercase()))];
        if !self.conditions.is_empty() {
            pairs.push((Expr::string("conditions"), Expr::list(self.conditions.iter().map(condition_expr).collect::<Vec<_>>())));
        }
        if let Some(point) = &self.counterexample {
            pairs.push((Expr::string("counterexample"), Expr::Assoc(point.iter().map(|(x, v)| (Expr::string(&crate::syntax::names::of_symbol(x.name())), v.clone())).collect::<Vec<_>>().into())));
        }
        Expr::Assoc(pairs.into())
    }
}

/// A condition as an expression.
pub fn condition_expr(c: &Condition) -> Expr {
    match c {
        Condition::Neq(a, b) => Expr::call("Unequal", [a.clone(), b.clone()]),
        Condition::Gt(a, b) => Expr::call("Greater", [a.clone(), b.clone()]),
        Condition::Ge(a, b) => Expr::call("GreaterEqual", [a.clone(), b.clone()]),
        Condition::InDomain(a, set) => Expr::call("Element", [a.clone(), Expr::sym(set)]),
        Condition::Note(text) => Expr::Str(text.clone()),
    }
}

/// Points to try a statement at: small exact numbers first, then ones no identity is special at.
fn samples(variables: &[SymId], assumptions: &Assumptions) -> Vec<Vec<BigRat>> {
    const VALUES: [(i64, i64); 12] = [(2, 1), (3, 1), (1, 1), (0, 1), (-1, 1), (1, 2), (-3, 1), (5, 7), (-13, 11), (17, 5), (29, 3), (-37, 9)];
    let mut out = Vec::new();
    for round in 0..40usize {
        let point: Vec<BigRat> = variables
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let (n, d) = VALUES[(round * (i + 1) + i * 5 + round / VALUES.len() * (i + 3)) % VALUES.len()];
                BigRat::from_ratio(n, d).unwrap_or_default()
            })
            .collect();
        if !out.contains(&point) && holds_at(assumptions, variables, &point) {
            out.push(point);
        }
    }
    out
}

fn at_point(e: &Expr, variables: &[SymId], point: &[BigRat]) -> Expr {
    variables.iter().zip(point).fold(e.clone(), |e, (x, v)| e.replace_sym(*x, &Expr::rat(v.clone())))
}

fn holds_at(a: &Assumptions, variables: &[SymId], point: &[BigRat]) -> bool {
    let bounds = |e: &Expr| enclose(&at_point(e, variables, point));
    a.conditions.iter().all(|c| match c {
        Condition::Neq(a, b) => bounds(a).zip(bounds(b)).is_none_or(|(a, b)| a.is_disjoint(&b)),
        Condition::Gt(a, b) => bounds(a).zip(bounds(b)).is_some_and(|(a, b)| a.lo() > b.hi()),
        Condition::Ge(a, b) => bounds(a).zip(bounds(b)).is_some_and(|(a, b)| a.lo() >= b.hi()),
        Condition::InDomain(x, set) => &**set != "Integers" || at_point(x, variables, point).as_i64().is_some(),
        Condition::Note(_) => true,
    })
}

fn named(variables: &[SymId], point: &[BigRat]) -> Vec<(SymId, Expr)> {
    variables.iter().copied().zip(point.iter().map(|v| Expr::rat(v.clone()))).collect()
}

/// Whether two expressions are equal wherever both are defined, under the assumptions.
pub fn verify_equal(env: &mut Env, lhs: &Expr, rhs: &Expr, assumptions: &Assumptions) -> Result<Verdict> {
    if let (Some(a), Some(b)) = (lhs.items(), rhs.items()) {
        if a.len() != b.len() {
            return Ok(Verdict::new(Evidence::Refuted));
        }
        let mut all = Verdict::new(Evidence::Proved);
        for (a, b) in a.iter().zip(b.iter()) {
            let one = verify_equal(env, a, b, assumptions)?;
            if one.evidence != Evidence::Proved {
                return Ok(one);
            }
            all.conditions.extend(one.conditions);
        }
        return Ok(all);
    }
    let difference = refine(env, &minus(lhs.clone(), rhs.clone())?, assumptions)?;
    // Subtracting may cancel a pole both sides have, so the conditions are read from the sides.
    if let Some(found) = zero_with_poles(env, &difference)? {
        let mut conditions = Conditions::default();
        for c in found.into_iter().chain(poles(env, lhs)?).chain(poles(env, rhs)?) {
            if !assumptions.imply(env, &c)? {
                conditions.add(c);
            }
        }
        return Ok(Verdict { conditions: conditions.0, ..Verdict::new(Evidence::Proved) });
    }
    let mut variables = lhs.variables();
    variables.extend(rhs.variables());
    variables.sort();
    variables.dedup();
    let Ok(program) = NumProg::compile(&[lhs.clone(), rhs.clone()], &variables) else { return Ok(Verdict::new(Evidence::Unknown)) };
    let mut agreed = 0;
    for point in samples(&variables, assumptions) {
        env.charge(program.ops.len() as u64 * 8)?;
        let bounds: Vec<Option<Interval>> = point.iter().map(|v| Some(Interval::from_rat(v))).collect();
        if let [Some(a), Some(b)] = program.eval_all(&bounds)[..] {
            if a.is_disjoint(&b) {
                return Ok(Verdict { counterexample: Some(named(&variables, &point)), ..Verdict::new(Evidence::Refuted) });
            }
            agreed += 1;
        }
    }
    // Overlapping enclosures at one point prove nothing about a single pair of numbers.
    Ok(Verdict::new(if agreed > 1 { Evidence::Sampled } else { Evidence::Unknown }))
}

/// Where an expression has no value: a condition for each pole.
fn poles(env: &mut Env, e: &Expr) -> Result<Vec<Condition>> {
    let mut field = Field::new(&[e]);
    match field.ratio(e, env) {
        Ok(_) => field.conditions(&Poly::one(), env),
        Err(error) if error.is_stop() => Err(error),
        Err(_) => Ok(Vec::new()),
    }
}

/// Whether an evaluated expression is a proper value.
fn is_defined(value: &Result<Expr>) -> bool {
    value.as_ref().is_ok_and(|v| !v.contains(&Expr::sym("Indeterminate")) && !v.contains(&Expr::sym("Infinity")))
}

/// A side of a statement: its value, and what evaluating it took for granted (`x ≠ a` where `(x - a)/(x - a)` became 1).
#[derive(Clone, Debug)]
pub struct Side {
    pub value: Expr,
    pub noted: Vec<Condition>,
}

impl From<EvalResult> for Side {
    fn from(r: EvalResult) -> Side {
        // A decimal is exact in a statement.
        fn exact(e: Expr) -> Expr {
            match (&e, e.items()) {
                (Expr::Real(x), _) => crate::splash::exact(*x).unwrap_or(e),
                (Expr::Call(..), Some(items)) => Expr::list(items.iter().cloned().map(exact).collect::<Vec<_>>()),
                _ => e,
            }
        }
        Side { value: exact(r.expr), noted: r.conditions.0 }
    }
}

impl Side {
    /// The poles that evaluating it cancelled.
    fn hidden(&self, env: &mut Env) -> Result<Vec<Condition>> {
        let mut hidden = Conditions::default();
        for c in &self.noted {
            match c {
                Condition::Neq(base, zero) if zero.is_zero() => poles(env, &Expr::call("Power", [base.clone(), Expr::int(-1)]))?.into_iter().for_each(|c| hidden.add(c)),
                other => hidden.add(other.clone()),
            }
        }
        Ok(hidden.0)
    }
}

/// Whether two sides are equal wherever both have a value: a step of a derivation.
pub fn check_step(env: &mut Env, lhs: &Side, rhs: &Side) -> Result<Verdict> {
    let (hidden, more) = (lhs.hidden(env)?, rhs.hidden(env)?);
    let mut verdict = verify_equal(env, &lhs.value, &rhs.value, &Assumptions::default())?;
    let mut conditions = Conditions(std::mem::take(&mut verdict.conditions));
    hidden.into_iter().chain(more).for_each(|c| conditions.add(c));
    Ok(Verdict { conditions: conditions.0, ..verdict })
}

/// [`check_claim`] of `head` between sides whose evaluation may have cancelled poles.
pub fn check_sides(env: &mut Env, head: &str, sides: &[Side], assumptions: &Assumptions) -> Result<Verdict> {
    let hidden = sides.iter().map(|s| s.hidden(env)).collect::<Result<Vec<_>>>()?;
    let claim = Expr::call(head, sides.iter().map(|s| s.value.clone()).collect::<Vec<_>>());
    if claim.variables().is_empty() {
        if let Expr::Bool(holds) = env.evaluate(&claim)? {
            return Ok(Verdict::settled(holds));
        }
    }
    let mut verdict = check_claim(env, &claim, assumptions)?;
    if verdict.evidence != Evidence::Proved {
        return Ok(verdict);
    }
    let mut conditions = Conditions(std::mem::take(&mut verdict.conditions));
    for (i, poles) in hidden.iter().enumerate() {
        for c in poles {
            if assumptions.imply(env, c)? {
                continue;
            }
            if let (Condition::Neq(Expr::Sym(x), at), true) = (c, head == "Equal" && sides.len() == 2) {
                // The other side goes on where this one has no value.
                let other = env.substitute(&sides[1 - i].value, *x, at);
                if other.as_ref().is_err_and(MathsError::is_stop) {
                    return other.map(|_| verdict);
                }
                if is_defined(&other) && !hidden[1 - i].contains(c) {
                    return Ok(Verdict { counterexample: Some(vec![(*x, at.clone())]), conditions: vec![c.clone()], evidence: Evidence::Refuted });
                }
            }
            conditions.add(c.clone());
        }
    }
    Ok(Verdict { conditions: conditions.0, ..verdict })
}

/// Whether a statement holds everywhere the assumptions allow. An equation fails where only one side has a value.
pub fn check_claim(env: &mut Env, claim: &Expr, assumptions: &Assumptions) -> Result<Verdict> {
    let (name, sides) = claim.as_call().ok_or_else(|| MathsError::Argument("a claim is an equation or an inequality".into()))?;
    match (name, sides) {
        ("Equal", [lhs, rhs]) => {
            let verdict = verify_equal(env, lhs, rhs, assumptions)?;
            if verdict.evidence != Evidence::Proved {
                return Ok(verdict);
            }
            for c in &verdict.conditions {
                let Condition::Neq(Expr::Sym(x), value) = c else { continue };
                let (a, b) = (env.substitute(lhs, *x, value), env.substitute(rhs, *x, value));
                if let Some(stop) = [&a, &b].into_iter().filter_map(|r| r.as_ref().err()).find(|e| e.is_stop()) {
                    return Err(stop.clone());
                }
                if is_defined(&a) != is_defined(&b) {
                    return Ok(Verdict { counterexample: Some(vec![(*x, value.clone())]), conditions: vec![c.clone()], evidence: Evidence::Refuted });
                }
            }
            Ok(verdict)
        }
        ("Greater" | "GreaterEqual" | "Less" | "LessEqual", [a, b]) => {
            let (a, b) = if name.starts_with("Less") { (b, a) } else { (a, b) };
            inequality(env, &minus(a.clone(), b.clone())?, !name.ends_with("Equal"), assumptions)
        }
        ("And" | "List", claims) => {
            let mut all = Verdict::new(Evidence::Proved);
            for c in claims {
                let one = check_claim(env, c, assumptions)?;
                if one.evidence != Evidence::Proved {
                    return Ok(one);
                }
                all.conditions.extend(one.conditions);
            }
            Ok(all)
        }
        _ => Err(MathsError::Argument(format!("{claim} is neither an equation nor an inequality"))),
    }
}

/// Whether `e > 0` (or `e >= 0`) for all real values.
fn inequality(env: &mut Env, e: &Expr, strict: bool, assumptions: &Assumptions) -> Result<Verdict> {
    let mut real = assumptions.clone();
    let variables = e.variables();
    real.conditions.extend(variables.iter().map(|x| Condition::InDomain(Expr::Sym(*x), "Reals".into())));
    let (factored, _) = factor(env, e)?;
    if [e, &factored].iter().any(|e| if strict { real.is_positive(e) } else { real.is_nonnegative(e) }) {
        return Ok(Verdict::new(Evidence::Proved));
    }
    let Ok(program) = NumProg::compile(&[e.clone()], &variables) else { return Ok(Verdict::new(Evidence::Unknown)) };
    let whole: Vec<Option<Interval>> = variables.iter().map(|x| Some(range(&Expr::Sym(*x), assumptions))).collect();
    if let Some(bounds) = program.eval(&whole) {
        if if strict { bounds.lo() > 0.0 } else { bounds.lo() >= 0.0 } {
            return Ok(Verdict::new(Evidence::Enclosed));
        }
    }
    let mut agreed = 0;
    for point in samples(&variables, assumptions) {
        env.charge(program.ops.len() as u64 * 4)?;
        let bounds: Vec<Option<Interval>> = point.iter().map(|v| Some(Interval::from_rat(v))).collect();
        let Some(bounds) = program.eval(&bounds) else { continue };
        if if strict { bounds.hi() <= 0.0 } else { bounds.hi() < 0.0 } {
            return Ok(Verdict { counterexample: Some(named(&variables, &point)), ..Verdict::new(Evidence::Refuted) });
        }
        agreed += 1;
    }
    Ok(Verdict::new(if agreed > 1 { Evidence::Sampled } else { Evidence::Unknown }))
}

/// The values the assumptions leave a variable.
fn range(x: &Expr, a: &Assumptions) -> Interval {
    a.conditions.iter().fold(Interval::ALL, |r, c| match c {
        Condition::Gt(l, b) | Condition::Ge(l, b) if l == x => enclose(b).and_then(|b| r.intersect(Interval::new(b.lo(), f64::INFINITY)?)).unwrap_or(r),
        Condition::Gt(b, l) | Condition::Ge(b, l) if l == x => enclose(b).and_then(|b| r.intersect(Interval::new(f64::NEG_INFINITY, b.hi())?)).unwrap_or(r),
        _ => r,
    })
}
