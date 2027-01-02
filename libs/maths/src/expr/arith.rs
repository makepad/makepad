//! `Plus`, `Times` and `Power` in canonical form: numbers combined, like terms and like bases collected, arguments sorted.
//! Everything that builds an expression goes through these, so equal sums and products are equal trees.

use crate::error::{MathsError, Result};
use crate::expr::numeric;
use crate::expr::value::{split_coefficient, split_power, Expr};
use crate::num::{BigInt, BigRat, Cx, Exponent, Interval, Quantity, ScalarVal};
use std::collections::HashMap;

/// An exact power whose result has more bits than this stays unevaluated.
const MAX_POWER_BITS: u64 = 1 << 27;

fn to_cx(e: &Expr) -> Option<Cx> {
    match e {
        Expr::Complex(a, b) => Some(Cx::new(*a, *b)),
        _ => e.to_f64().map(Cx::real),
    }
}

fn to_interval(e: &Expr) -> Option<Interval> {
    match e {
        Expr::Interval(i) => Some(*i),
        Expr::Real(x) => Some(Interval::point(*x)),
        _ => e.as_rat().map(|r| Interval::from_rat(&r)),
    }
}

pub fn to_quantity(e: &Expr) -> Option<Quantity> {
    let value = match e {
        Expr::Quantity(q) => return Some((**q).clone()),
        Expr::Real(x) => ScalarVal::Real(*x),
        Expr::Interval(i) => ScalarVal::Interval(*i),
        _ => ScalarVal::Exact(e.as_rat()?),
    };
    Some(Quantity::dimensionless(value))
}

/// Combines two numbers in the weakest of their kinds: exact, double, complex, enclosure, quantity.
fn combine(a: &Expr, b: &Expr, exact: fn(&BigRat, &BigRat) -> BigRat, real: fn(f64, f64) -> f64, complex: fn(Cx, Cx) -> Cx, interval: fn(Interval, Interval) -> Interval) -> Option<Expr> {
    if let (Some(x), Some(y)) = (a.as_rat(), b.as_rat()) {
        return Some(Expr::rat(exact(&x, &y)));
    }
    if matches!(a, Expr::Complex(..)) || matches!(b, Expr::Complex(..)) {
        return Some(Expr::complex(complex(to_cx(a)?, to_cx(b)?)));
    }
    if matches!(a, Expr::Interval(_)) || matches!(b, Expr::Interval(_)) {
        return Some(Expr::Interval(interval(to_interval(a)?, to_interval(b)?)));
    }
    Some(Expr::Real(real(a.to_f64()?, b.to_f64()?)))
}

/// The sum of two numbers or quantities; `None` when one is neither.
fn number_add(a: &Expr, b: &Expr) -> Option<Result<Expr>> {
    if let (Expr::Int(x), Expr::Int(y)) = (a, b) {
        return Some(Ok(Expr::Int(x + y)));
    }
    if matches!(a, Expr::Quantity(_)) || matches!(b, Expr::Quantity(_)) {
        return Some(to_quantity(a)?.add(&to_quantity(b)?).map(Expr::quantity));
    }
    combine(a, b, |x, y| x + y, |x, y| x + y, |x, y| x + y, |x, y| x + y).map(Ok)
}

fn number_mul(a: &Expr, b: &Expr) -> Option<Result<Expr>> {
    if let (Expr::Int(x), Expr::Int(y)) = (a, b) {
        return Some(Ok(Expr::Int(x * y)));
    }
    if a.is_one() || b.is_one() {
        return Some(Ok(if a.is_one() { b } else { a }.clone()));
    }
    if matches!(a, Expr::Quantity(_)) || matches!(b, Expr::Quantity(_)) {
        return Some(to_quantity(a)?.mul(&to_quantity(b)?).map(Expr::quantity));
    }
    // An exact zero annihilates a finite double too.
    if a.is_zero() && matches!(a, Expr::Int(_)) || b.is_zero() && matches!(b, Expr::Int(_)) {
        return Some(Ok(Expr::zero()));
    }
    combine(a, b, |x, y| x * y, |x, y| x * y, |x, y| x * y, |x, y| x * y).map(Ok)
}

fn is_numberlike(e: &Expr) -> bool {
    e.is_number() || matches!(e, Expr::Quantity(_))
}

/// The arguments with nested calls of `head` opened.
fn flatten(head: &str, args: impl IntoIterator<Item = Expr>) -> Vec<Expr> {
    let mut out = Vec::new();
    for a in args {
        match a.args_of(head) {
            Some(inner) => out.extend_from_slice(inner),
            None => out.push(a),
        }
    }
    out
}

/// `f(x)` over each element when an argument is a list, with the numbers repeated: `[1, 2] + 1`.
fn over_lists(args: &[Expr], f: fn(Vec<Expr>) -> Result<Expr>) -> Option<Result<Expr>> {
    let len = args.iter().find_map(|a| a.items().map(|i| i.len()))?;
    let lists: Vec<_> = args.iter().map(Expr::items).collect();
    if lists.iter().flatten().any(|l| l.len() != len) {
        return Some(Err(MathsError::Argument("lists of different lengths do not combine element by element".into())));
    }
    let rows = (0..len).map(|i| f(args.iter().zip(&lists).map(|(a, l)| l.as_ref().map_or_else(|| a.clone(), |l| l[i].clone())).collect()));
    Some(rows.collect::<Result<Vec<_>>>().map(Expr::list))
}

/// Elementwise arithmetic on packed doubles without leaving them.
fn over_packed(args: &[Expr], start: f64, op: fn(f64, f64) -> f64) -> Option<Expr> {
    let shape = args.iter().find_map(|a| if let Expr::PackedF64(s, _) = a { Some(s.clone()) } else { None })?;
    let mut out = vec![start; shape.iter().product()];
    for a in args {
        match a {
            Expr::PackedF64(s, d) if *s == shape => out.iter_mut().zip(d.iter()).for_each(|(o, x)| *o = op(*o, *x)),
            Expr::Int(_) | Expr::Rat(_) | Expr::Real(_) => {
                let x = a.to_f64()?;
                out.iter_mut().for_each(|o| *o = op(*o, x));
            }
            _ => return None,
        }
    }
    Some(Expr::PackedF64(shape, out.into()))
}

/// The canonical sum.
pub fn plus(args: impl IntoIterator<Item = Expr>) -> Result<Expr> {
    let args = flatten("Plus", args);
    if let Some(packed) = over_packed(&args, 0.0, |a, b| a + b) {
        return Ok(packed);
    }
    if let Some(list) = over_lists(&args, |a| plus(a)) {
        return list;
    }
    if args.iter().any(|a| a.is_sym("Indeterminate")) {
        return Ok(Expr::sym("Indeterminate"));
    }
    let mut number: Option<Expr> = None;
    // Terms by what multiplies their number, in order of first occurrence.
    let mut terms: Vec<(Expr, Expr)> = Vec::new();
    let mut index: HashMap<Expr, usize> = HashMap::new();
    for a in args {
        if is_numberlike(&a) {
            number = Some(match number {
                Some(n) => number_add(&n, &a).unwrap_or(Ok(a))?,
                None => a,
            });
            continue;
        }
        let (coefficient, rest) = split_coefficient(&a);
        let coefficient = coefficient.cloned().unwrap_or_else(Expr::one);
        let rest = product_of(rest.to_vec());
        match index.get(&rest) {
            Some(&i) => {
                let sum = number_add(&terms[i].1, &coefficient).unwrap_or(Ok(Expr::zero()))?;
                terms[i].1 = sum;
            }
            None => {
                index.insert(rest.clone(), terms.len());
                terms.push((rest, coefficient));
            }
        }
    }
    let infinite = |c: fn(&Expr) -> bool| terms.iter().any(|t| t.0.is_sym("Infinity") && c(&t.1));
    if index.contains_key(&Expr::sym("Infinity")) {
        return Ok(match (infinite(|c| c.is_negative()), infinite(|c| c.is_zero())) {
            (_, true) => Expr::sym("Indeterminate"),
            (true, _) => negate(Expr::sym("Infinity")),
            _ => Expr::sym("Infinity"),
        });
    }
    let mut out: Vec<Expr> = Vec::with_capacity(terms.len() + 1);
    if let Some(n) = number.filter(|n| !matches!(n, Expr::Int(i) if i.is_zero()) || terms.is_empty()) {
        out.push(n);
    }
    for (rest, coefficient) in terms {
        if matches!(&coefficient, Expr::Int(n) if n.is_zero()) {
            continue;
        }
        out.push(if coefficient.is_one() {
            rest
        } else {
            let mut factors = vec![coefficient];
            match rest.args_of("Times") {
                Some(inner) => factors.extend_from_slice(inner),
                None => factors.push(rest),
            }
            Expr::call("Times", factors)
        });
    }
    out.sort();
    Ok(match out.len() {
        0 => Expr::zero(),
        1 => out.remove(0),
        _ => Expr::call("Plus", out),
    })
}

/// Canonical factors back into one expression.
fn product_of(mut factors: Vec<Expr>) -> Expr {
    match factors.len() {
        0 => Expr::one(),
        1 => factors.remove(0),
        _ => Expr::call("Times", factors),
    }
}

/// The canonical product.
pub fn times(args: impl IntoIterator<Item = Expr>) -> Result<Expr> {
    let args = flatten("Times", args);
    if let Some(packed) = over_packed(&args, 1.0, |a, b| a * b) {
        return Ok(packed);
    }
    if let Some(list) = over_lists(&args, |a| times(a)) {
        return list;
    }
    if args.iter().any(|a| a.is_sym("Indeterminate")) {
        return Ok(Expr::sym("Indeterminate"));
    }
    let has_quantity = args.iter().any(|a| matches!(a, Expr::Quantity(_)));
    let mut number = Expr::one();
    let mut bases: Vec<(Expr, Vec<Expr>)> = Vec::new();
    let mut index: HashMap<Expr, usize> = HashMap::new();
    let mut queue = args;
    queue.reverse();
    while let Some(a) = queue.pop() {
        if is_numberlike(&a) {
            number = number_mul(&number, &a).unwrap_or(Ok(a))?;
            continue;
        }
        // A constant such as Pi cannot stay symbolic beside a measured magnitude.
        if has_quantity && a.variables().is_empty() {
            if let Some(x) = numeric::to_real(&a) {
                number = number_mul(&number, &Expr::Real(x)).unwrap_or(Ok(a))?;
                continue;
            }
        }
        let (base, exponent) = split_power(&a);
        let exponent = exponent.cloned().unwrap_or_else(Expr::one);
        match index.get(base) {
            Some(&i) => bases[i].1.push(exponent),
            None => {
                index.insert(base.clone(), bases.len());
                bases.push((base.clone(), vec![exponent]));
            }
        }
    }
    let mut factors = Vec::with_capacity(bases.len());
    let mut again = Vec::new();
    for (base, exponents) in bases {
        let collected = exponents.len() > 1;
        let p = if collected { power(base, plus(exponents)?)? } else { power_unchecked(base, exponents) };
        if is_numberlike(&p) {
            number = number_mul(&number, &p).unwrap_or(Ok(p))?;
        } else if collected && p.args_of("Times").is_some() {
            again.push(p);
        } else {
            factors.push(p);
        }
    }
    if !again.is_empty() {
        // A collected power opened into factors that may join the others.
        factors.extend(again);
        factors.push(number);
        return times(factors);
    }
    // Roots of numbers with one exponent are one root: Sqrt[2] Sqrt[3] is Sqrt[6].
    let mut roots: Vec<(BigRat, Expr)> = Vec::new();
    let mut merged = false;
    factors.retain(|f| match f.args_of("Power") {
        Some([base, exponent]) if base.as_rat().is_some_and(|b| !b.is_negative()) && matches!(exponent, Expr::Rat(_)) => {
            let base = base.as_rat().unwrap_or_else(BigRat::one);
            match roots.iter_mut().find(|r| r.1 == *exponent) {
                Some(r) => {
                    r.0 = &r.0 * &base;
                    merged = true;
                }
                None => roots.push((base, exponent.clone())),
            }
            false
        }
        _ => true,
    });
    for (base, exponent) in roots {
        let p = if merged { power(Expr::rat(base), exponent)? } else { Expr::call("Power", [Expr::rat(base), exponent]) };
        match p.args_of("Times") {
            Some(inner) => {
                for f in inner {
                    if is_numberlike(f) { number = number_mul(&number, f).unwrap_or(Ok(number))? } else { factors.push(f.clone()) }
                }
            }
            None if is_numberlike(&p) => number = number_mul(&number, &p).unwrap_or(Ok(number))?,
            None => factors.push(p),
        }
    }
    if factors.iter().any(|f| f.is_sym("Infinity")) {
        if number.is_zero() {
            return Ok(Expr::sym("Indeterminate"));
        }
        if factors.len() == 1 {
            return Ok(if number.is_negative() { Expr::call("Times", [Expr::int(-1), Expr::sym("Infinity")]) } else { Expr::sym("Infinity") });
        }
    }
    if matches!(&number, Expr::Int(n) if n.is_zero()) {
        return Ok(number);
    }
    factors.sort();
    // A number times one sum goes into the sum, as 2 (x + 1) is 2 + 2 x: sums then compare term by term.
    if factors.len() == 1 && !number.is_one() && number.is_number() {
        if let Some(terms) = factors[0].args_of("Plus") {
            return plus(terms.iter().map(|t| times([number.clone(), t.clone()])).collect::<Result<Vec<_>>>()?);
        }
    }
    if !number.is_one() || factors.is_empty() {
        factors.insert(0, number);
    }
    Ok(product_of(factors))
}

/// `base^exponent` for a factor that was canonical already.
fn power_unchecked(base: Expr, mut exponents: Vec<Expr>) -> Expr {
    let exponent = exponents.pop().unwrap_or_else(Expr::one);
    if exponent.is_one() { base } else { Expr::call("Power", [base, exponent]) }
}

/// The canonical power.
pub fn power(base: Expr, exponent: Expr) -> Result<Expr> {
    if exponent.is_one() {
        return Ok(base);
    }
    if base.is_list() || exponent.is_list() {
        if let (Expr::PackedF64(shape, data), Some(e)) = (&base, exponent.to_f64()) {
            if e.fract() == 0.0 || data.iter().all(|x| *x >= 0.0) {
                return Ok(Expr::PackedF64(shape.clone(), data.iter().map(|x| real_pow(*x, e)).collect()));
            }
        }
        return over_lists(&[base, exponent], |mut a| {
            let e = a.pop().unwrap_or_else(Expr::one);
            power(a.pop().unwrap_or_else(Expr::one), e)
        })
        .unwrap_or(Err(MathsError::Argument("a list has no such power".into())));
    }
    if matches!(&exponent, Expr::Int(n) if n.is_zero()) {
        return Ok(match &base {
            Expr::Sym(s) if matches!(s.name(), "Infinity" | "Indeterminate") => Expr::sym("Indeterminate"),
            Expr::Real(_) => Expr::Real(1.0),
            _ => Expr::one(),
        });
    }
    if base.is_one() {
        return Ok(base);
    }
    if let (Expr::Quantity(q), Some(e)) = (&base, exponent.as_rat()) {
        let e = Exponent::from_rat(&e).ok_or_else(|| MathsError::Domain("a quantity's power is out of range".into()))?;
        return Ok(Expr::quantity(q.pow(e)?));
    }
    if let Expr::Quantity(q) = &exponent {
        return Err(MathsError::Dimension { action: "raise to the power of", left: "an exponent [dimensionless]".into(), right: q.dim.to_string() });
    }
    if base.is_number() && exponent.is_number() {
        return number_power(&base, &exponent);
    }
    match (&base, base.args_of("Power"), base.args_of("Times")) {
        (Expr::Sym(s), ..) if s.name() == "I" => {
            if let Expr::Int(n) = &exponent {
                let turns = n.rem_euclid(&BigInt::from_i64(4)).to_i64().unwrap_or(0);
                return Ok(match turns {
                    0 => Expr::one(),
                    1 => base,
                    2 => Expr::int(-1),
                    _ => negate(base),
                });
            }
        }
        (Expr::Sym(s), ..) if s.name() == "Infinity" => {
            if exponent.is_number() {
                return Ok(if exponent.is_negative() { Expr::zero() } else { base });
            }
        }
        (Expr::Sym(s), ..) if s.name() == "E" => {
            if let Expr::Real(x) = exponent {
                return Ok(Expr::Real(x.exp()));
            }
            if let Expr::Complex(a, b) = exponent {
                return Ok(Expr::complex(Cx::new(a, b).exp()));
            }
            if let Expr::Interval(i) = exponent {
                return Ok(Expr::Interval(i.exp()));
            }
            if exponent.is_sym("Infinity") {
                return Ok(exponent);
            }
            if exponent == negate(Expr::sym("Infinity")) {
                return Ok(Expr::zero());
            }
            if let Some(value) = whole_turn(&exponent) {
                return Ok(value);
            }
            if let Some([x]) = exponent.args_of("Log") {
                return Ok(x.clone());
            }
            if let Some([c, log]) = exponent.args_of("Times") {
                if let Some([x]) = log.args_of("Log") {
                    return power(x.clone(), c.clone());
                }
            }
        }
        // (b^p)^n is b^(p n) for an integer n only: Sqrt[x^2] is not x.
        (_, Some([inner, p]), _) if matches!(exponent, Expr::Int(_)) => {
            return power(inner.clone(), times([p.clone(), exponent])?);
        }
        (_, _, Some(factors)) if matches!(exponent, Expr::Int(_)) => {
            return times(factors.iter().map(|f| power(f.clone(), exponent.clone())).collect::<Result<Vec<_>>>()?);
        }
        // A positive number leaves any root.
        (_, _, Some([c, rest @ ..])) if c.is_number() && !c.is_negative() && !matches!(c, Expr::Complex(..)) && exponent.is_number() => {
            return times([power(c.clone(), exponent.clone())?, Expr::call("Power", [product_of(rest.to_vec()), exponent])]);
        }
        _ => {}
    }
    Ok(Expr::call("Power", [base, exponent]))
}

/// `E^(I r Pi)` for a multiple `r` of 1/2.
fn whole_turn(exponent: &Expr) -> Option<Expr> {
    let (r, angle) = split_coefficient(exponent);
    let [i, pi] = angle else { return None };
    if !i.is_sym("I") || !pi.is_sym("Pi") {
        return None;
    }
    let quarters = r.map_or_else(|| Some(BigRat::one()), Expr::as_rat)? * BigRat::from_i64(2);
    if !quarters.is_integer() {
        return None;
    }
    power(Expr::sym("I"), Expr::Int(quarters.num().clone())).ok()
}

/// `x^e` over the doubles; NaN where it is not real.
pub fn real_pow(x: f64, e: f64) -> f64 {
    if e.fract() == 0.0 && e.abs() <= 64.0 {
        powi(x, e as i32)
    } else if x < 0.0 && e.fract() != 0.0 {
        // Also from -inf, which powf takes for +inf.
        f64::NAN
    } else {
        x.powf(e)
    }
}

/// Repeated squaring, the same bits on every target (libm's `pow` is not).
pub fn powi(x: f64, n: i32) -> f64 {
    let (mut base, mut acc, mut k) = (x, 1.0, n.unsigned_abs());
    while k > 0 {
        if k & 1 == 1 {
            acc *= base;
        }
        base *= base;
        k >>= 1;
    }
    if n < 0 { 1.0 / acc } else { acc }
}

fn number_power(base: &Expr, exponent: &Expr) -> Result<Expr> {
    if let (Some(b), Some(e)) = (base.as_rat(), exponent.as_rat()) {
        return exact_power(b, e);
    }
    if base.is_zero() && exponent.is_negative() {
        return Err(MathsError::DivisionByZero);
    }
    if matches!(base, Expr::Interval(_)) || matches!(exponent, Expr::Interval(_)) {
        let (Some(b), Some(e)) = (to_interval(base), to_interval(exponent)) else {
            return Err(MathsError::Domain("an enclosure has no complex power".into()));
        };
        if b.contains(0.0) && e.lo() < 0.0 {
            return Err(MathsError::DivisionByZero);
        }
        return Ok(Expr::Interval(b.pow(e)?));
    }
    if let (Some(b), Some(e)) = (base.to_f64(), exponent.to_f64()) {
        if b >= 0.0 || e.fract() == 0.0 {
            return Ok(Expr::Real(real_pow(b, e)));
        }
    }
    let (Some(b), Some(e)) = (to_cx(base), to_cx(exponent)) else {
        return Err(MathsError::Argument("not a number".into()));
    };
    Ok(Expr::complex(if e.im == 0.0 && e.re.fract() == 0.0 && e.re.abs() < 1e6 { b.powi(e.re as i32) } else { b.powc(e) }))
}

fn exact_power(b: BigRat, e: BigRat) -> Result<Expr> {
    if b.is_zero() {
        return if e.is_negative() { Err(MathsError::DivisionByZero) } else { Ok(Expr::zero()) };
    }
    if e.is_integer() {
        let (Some(n), bits) = (e.num().to_i64().and_then(|n| i32::try_from(n).ok()), b.bit_len() as u64) else {
            return Ok(if b.abs().is_one() {
                Expr::int(if b.is_negative() && !e.num().is_even() { -1 } else { 1 })
            } else {
                Expr::call("Power", [Expr::rat(b), Expr::rat(e)])
            });
        };
        if !b.abs().is_one() && bits.saturating_mul(n.unsigned_abs() as u64) > MAX_POWER_BITS {
            return Err(MathsError::OutOfFuel);
        }
        return Ok(Expr::rat(b.pow(n)?));
    }
    let (Some(p), Some(q)) = (e.num().to_i64(), e.den().to_u64().and_then(|q| u32::try_from(q).ok())) else {
        return Ok(Expr::call("Power", [Expr::rat(b), Expr::rat(e)]));
    };
    if b.is_negative() {
        // The principal root of a negative number: (-1)^(1/2) is I, others keep their unit root.
        let magnitude = exact_power(b.abs(), e.clone())?;
        let unit = if q == 2 {
            power(Expr::sym("I"), Expr::int(p))?
        } else {
            Expr::call("Power", [Expr::int(-1), Expr::rat(e)])
        };
        return if b.abs().is_one() { Ok(unit) } else { times([unit, magnitude]) };
    }
    // b^(p/q) = b^whole * b^(r/q) with 0 < r < q, then a power of a prime factor of each leaves the root.
    let whole = p.div_euclid(q as i64);
    let r = p.rem_euclid(q as i64) as u32;
    let outside = exact_power(b.clone(), BigRat::from_i64(whole))?;
    let (out_n, in_n) = extract_root(b.num(), q);
    let (out_d, in_d) = extract_root(b.den(), q);
    // Denominators leave the root: 1/2^(1/2) is 2^(1/2)/2.
    let radicand = BigRat::from_int(&in_n * in_d.pow(q - 1));
    let outer = BigRat::new(out_n, &out_d * &in_d)?.pow(r as i32)?;
    let mut factors = vec![outside, Expr::rat(outer)];
    if !radicand.is_one() {
        let e = BigRat::from_ratio(r as i64, q as i64).unwrap_or_else(BigRat::one);
        match radicand.root(q) {
            Some(root) => factors.push(Expr::rat(root.pow(r as i32)?)),
            None => {
                // 4^(1/4) is 2^(1/2).
                let smaller = (2..q).rev().filter(|k| q % k == 0).find_map(|k| Some((radicand.root(k)?, k)));
                match smaller {
                    Some((root, k)) => factors.push(exact_power(root, BigRat::from_ratio(r as i64, (q / k) as i64).unwrap_or(e))?),
                    None => {
                        let p = Expr::call("Power", [Expr::rat(radicand), Expr::rat(e)]);
                        let number = factors.iter().try_fold(Expr::one(), |n, f| number_mul(&n, f).unwrap_or(Ok(n)))?;
                        return Ok(if number.is_one() { p } else { Expr::call("Times", [number, p]) });
                    }
                }
            }
        }
    }
    times(factors)
}

/// `n = outside^q * inside`, with `inside` free of the `q`-th powers of small primes.
fn extract_root(n: &BigInt, q: u32) -> (BigInt, BigInt) {
    let (mut outside, mut inside) = (BigInt::one(), n.clone());
    if q > 64 {
        return (outside, inside);
    }
    if let Some(root) = crate::num::rat::int_root(n, q) {
        return (root, BigInt::one());
    }
    for p in 2..1000u64 {
        if (2..p).take_while(|d| d * d <= p).any(|d| p % d == 0) {
            continue;
        }
        let prime = BigInt::from_u64(p);
        let chunk = prime.pow(q);
        if chunk > inside {
            break;
        }
        loop {
            let (d, r) = inside.div_rem(&chunk);
            if !r.is_zero() {
                break;
            }
            inside = d;
            outside = outside * &prime;
        }
    }
    (outside, inside)
}

/// `-e`.
pub fn negate(e: Expr) -> Expr {
    times([Expr::int(-1), e.clone()]).unwrap_or(e)
}

pub fn minus(a: Expr, b: Expr) -> Result<Expr> {
    plus([a, times([Expr::int(-1), b])?])
}

pub fn divide(a: Expr, b: Expr) -> Result<Expr> {
    times([a, power(b, Expr::int(-1))?])
}

pub fn sqrt(e: Expr) -> Result<Expr> {
    power(e, Expr::ratio(1, 2))
}
