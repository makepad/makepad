//! The functions every term rests on: arithmetic, elementary functions, comparison, cases, inspection, units and `N`.

use crate::error::{MathsError, Result};
use crate::expr::arith::{divide, minus, negate, plus, power, sqrt, times, to_quantity};
use crate::expr::reduce::{Attributes, Builtin, Env, Registry};
use crate::expr::numeric::{enclose, to_complex, to_real, Field, SplashFn, F1};
use crate::expr::value::{is_constant, split_power, Condition, Expr, SymId};
use crate::num::{convert, uom, BigInt, BigRat, Cx, Interval, Quantity, UnitExpr};
use crate::syntax::printer;
use std::cmp::Ordering;

type Args<'a> = &'a [Expr];
type Outcome = Result<Option<Expr>>;

pub(crate) fn bad<T>(message: impl Into<String>) -> Result<T> {
    Err(MathsError::Argument(message.into()))
}

const HOLD: Attributes = Attributes::HOLD_ALL;
const NUMERIC: Attributes = Attributes::NUMERIC_FUNCTION.with(Attributes::LISTABLE);

fn chop(e: &Expr, least: f64) -> Expr {
    match e {
        Expr::Real(x) if x.abs() < least => Expr::int(0),
        // A decimal that became exact on its way here.
        Expr::Rat(r) if r.to_f64().abs() < least => Expr::int(0),
        Expr::Complex(re, im) if im.abs() < least => chop(&Expr::Real(*re), least),
        Expr::Complex(re, im) if re.abs() < least => Expr::Complex(0.0, *im),
        Expr::PackedF64(..) | Expr::PackedC64(..) => e.items().map_or_else(|| e.clone(), |items| Expr::list(items.iter().map(|x| chop(x, least)).collect::<Vec<_>>())),
        _ => e.map_children(&mut |x| chop(x, least)),
    }
}

pub fn register(r: &mut Registry) {
    arithmetic(r);
    elementary(r);
    comparison(r);
    cases(r);
    inspection(r);
    units(r);
    // Heads the evaluator only carries.
    for name in ["List", "Rule"] {
        r.add(Builtin { name, attributes: Attributes::NONE, run: None, apply: None, help: "" });
    }
}

fn arithmetic(r: &mut Registry) {
    let sum = Attributes::FLAT.with(Attributes::ORDERLESS).with(Attributes::NUMERIC_FUNCTION);
    r.with("Plus", sum, "plus(a, b, ...): the sum", |env, args| {
        env.charge(args.len() as u64)?;
        plus(args.iter().cloned()).map(Some)
    });
    r.with("Times", sum, "times(a, b, ...): the product", |env, args| {
        env.charge(args.len() as u64)?;
        let big: usize = args.iter().map(|a| if let Expr::Int(n) = a { n.bit_len() } else { 0 }).sum();
        env.charge((big as u64 / 64).pow(2) / 16)?;
        // A base that cancels between numerator and denominator leaves the condition that it is not 0.
        for a in args {
            let (base, exponent) = split_power(a);
            if exponent.is_some_and(Expr::is_negative) && !base.is_number() && !base.variables().is_empty() {
                let cancels = args.iter().any(|b| !std::ptr::eq(a, b) && split_power(b).0 == base && !split_power(b).1.is_some_and(Expr::is_negative));
                if cancels {
                    env.require(Condition::Neq(base.clone(), Expr::zero()));
                }
            }
        }
        times(args.iter().cloned()).map(Some)
    });
    r.with("Power", Attributes::NUMERIC_FUNCTION, "power(x, n): x to the n", |env, args| {
        let [base, exponent] = args else { return Ok(None) };
        if let (Some(b), Some(n)) = (base.as_rat(), exponent.as_i64()) {
            env.charge((b.bit_len() as u64 * n.unsigned_abs() / 64).saturating_pow(2) / 16)?;
        }
        power(base.clone(), exponent.clone()).map(Some)
    });
    r.with("Subtract", NUMERIC, "subtract(a, b): a - b", |_, args| match args {
        [a, b] => minus(a.clone(), b.clone()).map(Some),
        _ => Ok(None),
    });
    r.with("Divide", NUMERIC, "divide(a, b): a / b", |env, args| match args {
        // The product notes what cancels.
        [a, b] => {
            let inverse = power(b.clone(), Expr::int(-1))?;
            env.apply(&Expr::sym("Times"), vec![a.clone(), inverse]).map(Some)
        }
        _ => Ok(None),
    });
    r.with("Minus", NUMERIC, "minus(a): -a", |_, args| Ok(if let [a] = args { Some(negate(a.clone())) } else { None }));
    r.with("Sqrt", NUMERIC, "sqrt(x): the principal square root", |_, args| match args {
        [a] => sqrt(a.clone()).map(Some),
        _ => Ok(None),
    });
    r.with("Exp", NUMERIC, "exp(x): e**x", |_, args| match args {
        [Expr::Quantity(q)] => power(Expr::sym("E"), pure_number(q, "Exp")?).map(Some),
        [a] => power(Expr::sym("E"), a.clone()).map(Some),
        _ => Ok(None),
    });
    r.function("PlusMinus", "plus_minus(mid, rad): the interval mid ± rad", |_, args| {
        let [a, b] = args else { return Ok(None) };
        if let (Some(m), Some(rad)) = (a.as_rat(), b.as_rat()) {
            return Ok(Some(Expr::Interval(Interval::from_mid_radius(&m, &rad))));
        }
        let (Some(m), Some(rad)) = (enclose(a), enclose(b)) else { return Ok(None) };
        Ok(Some(Expr::Interval((m - rad.abs()).hull(m + rad.abs()))))
    });
    r.function("Interval", "interval([lo, hi]): every number between two", |_, args| {
        let [a] = args else { return Ok(None) };
        let Some([lo, hi]) = a.items().and_then(|i| <[Expr; 2]>::try_from(i.into_owned()).ok()) else { return Ok(None) };
        let (Some(lo), Some(hi)) = (enclose(&lo), enclose(&hi)) else { return Ok(None) };
        Ok(Some(Expr::Interval(lo.hull(hi))))
    });
    r.function("Complex", "complex(re, im): a complex number", |_, args| match args {
        [Expr::Real(a), b] if b.to_f64().is_some() => Ok(Some(Expr::complex(Cx::new(*a, b.to_f64().unwrap_or(0.0))))),
        [a, b] => plus([a.clone(), times([b.clone(), Expr::sym("I")])?]).map(Some),
        _ => Ok(None),
    });
}

/// The number a quantity without a dimension is; an error for one with a dimension.
fn pure_number(q: &Quantity, function: &str) -> Result<Expr> {
    if !q.dim.is_none() {
        return Err(MathsError::Domain(format!("{function} takes a number, not a quantity of dimension {}", q.dim)));
    }
    Ok(Expr::quantity(Quantity::dimensionless(q.base_value()?)))
}

/// An angle in radians as an exact multiple of Pi where it is one.
fn angle(q: &Quantity, function: &str) -> Result<Expr> {
    if q.dim.is_none() {
        return pure_number(q, function);
    }
    let degrees = UnitExpr::parse("deg").and_then(|deg| convert(q, &deg)).map_err(|_| MathsError::Domain(format!("{function} takes an angle, not a quantity of dimension {}", q.dim)))?;
    let written_in_radians = q.unit_hint.as_ref().is_none_or(|u| u.to_string().ends_with("rad"));
    if written_in_radians {
        return Ok(Expr::quantity(Quantity::dimensionless(q.base_value()?)));
    }
    times([Expr::quantity(Quantity::dimensionless(degrees.value)), Expr::ratio(1, 180), Expr::sym("Pi")])
}

/// `r` when the expression is `r Pi`.
fn over_pi(e: &Expr) -> Option<BigRat> {
    if e.is_zero() {
        return Some(BigRat::zero());
    }
    if e.is_sym("Pi") {
        return Some(BigRat::one());
    }
    match e.args_of("Times")? {
        [r, pi] if pi.is_sym("Pi") => r.as_rat(),
        _ => None,
    }
}

/// `sin(r Pi)` for the angles whose sine has only square roots.
fn sine_of(r: &BigRat) -> Option<Expr> {
    let twelfths = r * &BigRat::from_i64(12);
    if !twelfths.is_integer() {
        return None;
    }
    let k = twelfths.num().rem_euclid(&BigInt::from_i64(24)).to_i64()?;
    let (k, negative) = if k >= 12 { (k - 12, true) } else { (k, false) };
    let k = k.min(12 - k);
    let root = |n: i64| sqrt(Expr::int(n)).ok();
    let quarter = |a: Expr, b: Expr| times([Expr::ratio(1, 4), plus([a, b]).ok()?]).ok();
    let value = match k {
        0 => Expr::zero(),
        1 => quarter(root(6)?, negate(root(2)?))?,
        2 => Expr::ratio(1, 2),
        3 => times([Expr::ratio(1, 2), root(2)?]).ok()?,
        4 => times([Expr::ratio(1, 2), root(3)?]).ok()?,
        5 => quarter(root(6)?, root(2)?)?,
        _ => Expr::one(),
    };
    Some(if negative { negate(value) } else { value })
}

/// Whether the canonical form of an expression starts with a minus.
fn leads_negative(e: &Expr) -> bool {
    match e.as_call() {
        Some(("Times", [c, ..])) => c.is_negative(),
        Some(("Plus", terms)) => terms.iter().find(|t| !t.is_number()).is_some_and(leads_negative),
        _ => e.is_negative(),
    }
}

/// An elementary function: exact values first, then its symmetry, then a number for an inexact argument.
fn elementary_value(name: &'static str, f: F1, odd: Option<bool>, x: &Expr) -> Outcome {
    match x {
        Expr::Real(v) => {
            let y = f64::f1(f, *v);
            return Ok(Some(if y.is_nan() && !v.is_nan() { Expr::complex(Cx::f1(f, Cx::real(*v))) } else { Expr::Real(y) }));
        }
        Expr::Complex(a, b) => return Ok(Some(Expr::complex(Cx::f1(f, Cx::new(*a, *b))))),
        Expr::Interval(i) => {
            return match Option::<Interval>::f1(f, Some(*i)) {
                Some(y) => Ok(Some(Expr::Interval(y))),
                None => Err(MathsError::Domain(format!("{name} is not defined on all of {i}"))),
            }
        }
        _ => {}
    }
    if let Some(odd) = odd.filter(|_| leads_negative(x)) {
        let y = negate(x.clone());
        let y = elementary_value(name, f, Some(odd), &y)?.unwrap_or_else(|| Expr::call(name, [y]));
        return Ok(Some(if odd { negate(y) } else { y }));
    }
    Ok(None)
}

/// The function of a dimensionless quantity, or of an angle in any unit.
fn of_quantity(env: &mut Env, name: &str, f: F1, q: &Quantity) -> Outcome {
    let x = if matches!(f, F1::Sin | F1::Cos | F1::Tan) { angle(q, name)? } else { pure_number(q, name)? };
    env.apply(&Expr::sym(name), vec![x]).map(Some)
}

fn whole_cube_root(x: &Expr) -> Option<Expr> {
    let n = x.as_i64()?;
    let root = (n as f64).cbrt().round() as i64;
    (root.checked_pow(3) == Some(n)).then(|| Expr::int(root))
}

fn elementary(r: &mut Registry) {
    macro_rules! elementary {
        ($name:literal, $f:expr, $odd:expr, $help:literal, |$x:ident| $exact:expr) => {
            r.with($name, NUMERIC, $help, |env, args| {
                let [$x] = args else { return Ok(None) };
                if let Expr::Quantity(q) = $x {
                    return of_quantity(env, $name, $f, q);
                }
                let exact: Option<Expr> = $exact;
                match exact {
                    Some(value) => Ok(Some(value)),
                    None => elementary_value($name, $f, $odd, $x),
                }
            });
        };
    }
    elementary!("Sin", F1::Sin, Some(true), "sin(x)", |x| over_pi(x).and_then(|r| sine_of(&r)).or_else(|| undo(x, "ArcSin")));
    elementary!("Cos", F1::Cos, Some(false), "cos(x)", |x| over_pi(x).and_then(|r| sine_of(&(&r + &BigRat::from_ratio(1, 2)?))).or_else(|| undo(x, "ArcCos")));
    r.with("Tan", NUMERIC, "tan(x)", |env, args| {
        let [x] = args else { return Ok(None) };
        if let Expr::Quantity(q) = x {
            return of_quantity(env, "Tan", F1::Tan, q);
        }
        if let Some(r) = over_pi(x) {
            if let (Some(s), Some(c)) = (sine_of(&r), BigRat::from_ratio(1, 2).and_then(|h| sine_of(&(&r + &h)))) {
                if c.is_zero() {
                    return Err(MathsError::DivisionByZero);
                }
                // The angles of a twelfth turn keep nested sums; the others are single roots.
                if c.args_of("Plus").is_none() {
                    return divide(s, c).map(Some);
                }
            }
        }
        match undo(x, "ArcTan") {
            Some(y) => Ok(Some(y)),
            None => elementary_value("Tan", F1::Tan, Some(true), x),
        }
    });
    for name in ["Cot", "Sec", "Csc"] {
        r.with(name, NUMERIC, "the reciprocal of a trigonometric function", match name {
            "Cot" => |env, args| reciprocal(env, "Tan", args),
            "Sec" => |env, args| reciprocal(env, "Cos", args),
            _ => |env, args| reciprocal(env, "Sin", args),
        });
    }
    elementary!("ArcSin", F1::Asin, Some(true), "asin(x): the angle in [-pi/2, pi/2] with sine x", |x| arc_sine(x));
    elementary!("ArcCos", F1::Acos, None, "acos(x): the angle in [0, pi] with cosine x", |x| arc_sine(x).and_then(|a| minus(times([Expr::ratio(1, 2), Expr::sym("Pi")]).ok()?, a).ok()));
    r.with("ArcTan", NUMERIC, "atan(x), or atan(x, y): the angle of the point (x, y)", |_, args| match args {
        [x] => {
            let of_pi = |n, d| times([Expr::ratio(n, d), Expr::sym("Pi")]).map(Some);
            if x.is_zero() && matches!(x, Expr::Int(_)) {
                return Ok(Some(Expr::zero()));
            }
            for (tangent, n, d) in [(Expr::one(), 1, 4), (sqrt(Expr::int(3))?, 1, 3), (sqrt(Expr::ratio(1, 3))?, 1, 6), (Expr::sym("Infinity"), 1, 2)] {
                if *x == tangent {
                    return of_pi(n, d);
                }
            }
            elementary_value("ArcTan", F1::Atan, Some(true), x)
        }
        [x, y] => match (x, y) {
            (Expr::Real(_), _) | (_, Expr::Real(_)) => Ok(x.to_f64().zip(y.to_f64()).map(|(x, y)| Expr::Real(y.atan2(x)))),
            _ => Ok(None),
        },
        _ => Ok(None),
    });
    elementary!("CubeRoot", F1::Cbrt, Some(true), "cbrt(x): the real cube root, of negative numbers too", |x| whole_cube_root(x));
    elementary!("Sinh", F1::Sinh, Some(true), "sinh(x)", |x| zero_to(x, Expr::zero()));
    elementary!("Cosh", F1::Cosh, Some(false), "cosh(x)", |x| zero_to(x, Expr::one()));
    elementary!("Tanh", F1::Tanh, Some(true), "tanh(x)", |x| zero_to(x, Expr::zero()));
    r.with("Log", NUMERIC, "ln(x): the natural logarithm; ln(b, x): to base b", |_, args| match args {
        [x] => {
            if x.is_zero() {
                return Err(MathsError::Domain("the logarithm of 0 is not defined".into()));
            }
            if x.is_one() {
                return Ok(Some(Expr::zero()));
            }
            if x.is_sym("E") {
                return Ok(Some(Expr::one()));
            }
            if x.is_sym("Infinity") {
                return Ok(Some(x.clone()));
            }
            if let Some([base, e]) = x.args_of("Power") {
                // log(E^t) = t for real t only.
                if base.is_sym("E") && to_real(e).is_some() {
                    return Ok(Some(e.clone()));
                }
            }
            elementary_value("Log", F1::Ln, None, x)
        }
        [b, x] => {
            if let (Some(b), Some(x)) = (b.as_rat(), x.as_rat()) {
                if !b.is_negative() && !b.is_one() && !x.is_zero() && !x.is_negative() {
                    let guess = (x.to_f64().ln() / b.to_f64().ln()).round();
                    if guess.abs() < 1e6 && b.pow(guess as i32)? == x {
                        return Ok(Some(Expr::int(guess as i64)));
                    }
                }
            }
            if let (Expr::Real(_), Some(b), Some(x)) | (_, Some(b), Some(x)) = (x, b.to_f64(), x.to_f64()) {
                if !matches!(args, [Expr::Int(_) | Expr::Rat(_), Expr::Int(_) | Expr::Rat(_)]) {
                    return Ok(Some(Expr::Real(x.ln() / b.ln())));
                }
            }
            Ok(None)
        }
        _ => Ok(None),
    });
    r.with("Abs", NUMERIC, "abs(x): the absolute value", |_, args| {
        let [x] = args else { return Ok(None) };
        Ok(match x {
            Expr::Int(_) | Expr::Rat(_) => Some(if x.is_negative() { negate(x.clone()) } else { x.clone() }),
            Expr::Quantity(q) => Some(if x.is_negative() { Expr::quantity(q.neg()) } else { x.clone() }),
            // 5 of 3 + 4 i.
            _ if x.contains(&Expr::sym("I")) && x.variables().is_empty() => match crate::cas::simplify::rectangular(x).map(|(re, im)| (re.as_rat(), im.as_rat())) {
                Some((Some(re), Some(im))) => Some(sqrt(Expr::rat(re.clone() * re + im.clone() * im))?),
                _ => return elementary_value("Abs", F1::Abs, None, x),
            },
            _ if to_real(x).is_some() && x.is_atom() && !x.is_number() => Some(x.clone()),
            _ => match x.args_of("Times") {
                Some([c, rest @ ..]) if c.is_number() && c.is_negative() => {
                    let rest = times(rest.iter().cloned())?;
                    Some(times([negate(c.clone()), Expr::call("Abs", [rest])])?)
                }
                _ => return elementary_value("Abs", F1::Abs, None, x),
            },
        })
    });
    for name in ["Floor", "Ceiling", "Round", "Sign"] {
        r.with(name, NUMERIC, "a whole number near x, or its sign", match name {
            "Floor" => |_, args| whole("Floor", F1::Floor, args),
            "Ceiling" => |_, args| whole("Ceiling", F1::Ceil, args),
            "Round" => |_, args| whole("Round", F1::Round, args),
            _ => |_, args| whole("Sign", F1::Sign, args),
        });
    }
    r.with("Mod", NUMERIC, "modulo(a, b): a less the whole multiples of b below it", |_, args| {
        let [a, b] = args else { return Ok(None) };
        if let (Some(x), Some(y)) = (a.as_rat(), b.as_rat()) {
            let q = x.div(&y)?.floor();
            return Ok(Some(Expr::rat(&x - &(&y * &BigRat::from_int(q)))));
        }
        Ok(a.to_f64().zip(b.to_f64()).map(|(x, y)| Expr::Real(x - y * (x / y).floor())))
    });
    r.with("Quotient", NUMERIC, "quotient(a, b): how often b goes into a", |_, args| {
        let [a, b] = args else { return Ok(None) };
        match (a.as_rat(), b.as_rat()) {
            (Some(x), Some(y)) => Ok(Some(Expr::Int(x.div(&y)?.floor()))),
            _ => Ok(None),
        }
    });
    r.with("Re", NUMERIC, "re(z): the real part", |_, args| part_of(args, F1::Re));
    r.with("Im", NUMERIC, "im(z): the imaginary part", |_, args| part_of(args, F1::Im));
    r.with("Arg", NUMERIC, "arg(z): the angle of z", |_, args| part_of(args, F1::Arg));
    r.with("Conjugate", NUMERIC, "conj(z)", |_, args| part_of(args, F1::Conj));
    r.function("Chop", "chop(x), chop(x, d): x without real and imaginary parts smaller than d, or 1e-10", |_, args| {
        let (x, least) = match args {
            [x] => (x, 1e-10),
            [x, d] => (x, d.to_f64().ok_or_else(|| MathsError::Argument(format!("{d} is not a number")))?),
            _ => return Ok(None),
        };
        Ok(Some(chop(x, least)))
    });
    r.with("Factorial", NUMERIC, "factorial(n)", |env, args| {
        let [x] = args else { return Ok(None) };
        let Expr::Int(n) = x else { return Ok(None) };
        let Some(n) = n.to_i64().filter(|n| *n >= 0) else { return Err(MathsError::Domain("a factorial needs a whole number from 0".into())) };
        // n! has about n log2 n bits, each multiplied through once per factor.
        env.charge((n as u64).saturating_mul(n as u64) / 8 + 1)?;
        Ok(Some(Expr::Int((2..=n).fold(BigInt::one(), |acc, k| acc * BigInt::from_i64(k)))))
    });
    r.with("GCD", Attributes::FLAT.with(Attributes::ORDERLESS), "gcd(a, b, ...): the greatest common divisor", |_, args| integers(args, BigInt::gcd));
    r.with("LCM", Attributes::FLAT.with(Attributes::ORDERLESS), "lcm(a, b, ...): the least common multiple", |_, args| integers(args, BigInt::lcm));
    r.with("Max", Attributes::FLAT.with(Attributes::ORDERLESS), "max(a, b, ...)", |_, args| extreme(args, Ordering::Greater));
    r.with("Min", Attributes::FLAT.with(Attributes::ORDERLESS), "min(a, b, ...)", |_, args| extreme(args, Ordering::Less));
    r.with("Numerator", Attributes::LISTABLE, "numerator(e)", |_, args| fraction_side(args, false));
    r.with("Denominator", Attributes::LISTABLE, "denominator(e)", |_, args| fraction_side(args, true));
    for (name, odd) in [("EvenQ", false), ("OddQ", true)] {
        let _ = odd;
        r.with(name, Attributes::LISTABLE, "whether a number is even or odd", if name == "EvenQ" {
            |_, args| Ok(Some(Expr::Bool(matches!(args, [Expr::Int(n)] if n.is_even()))))
        } else {
            |_, args| Ok(Some(Expr::Bool(matches!(args, [Expr::Int(n)] if !n.is_even()))))
        });
    }
}

/// `f(arc f(x))` is x.
fn undo(x: &Expr, inverse: &str) -> Option<Expr> {
    x.args_of(inverse).filter(|a| a.len() == 1).map(|a| a[0].clone())
}

fn zero_to(x: &Expr, value: Expr) -> Option<Expr> {
    (matches!(x, Expr::Int(_)) && x.is_zero()).then_some(value)
}

fn reciprocal(env: &mut Env, of: &str, args: Args) -> Outcome {
    let [x] = args else { return Ok(None) };
    let y = env.apply(&Expr::sym(of), vec![x.clone()])?;
    power(y, Expr::int(-1)).map(Some)
}

fn arc_sine(x: &Expr) -> Option<Expr> {
    // Sixths and quarters of Pi, by their sines.
    (0..=6).find_map(|k| {
        let r = BigRat::from_ratio(k, 12)?;
        let s = sine_of(&r)?;
        let positive = s == *x;
        (positive || negate(s) == *x).then(|| times([Expr::rat(if positive { r } else { -r }), Expr::sym("Pi")]).ok())?
    })
}

fn whole(name: &'static str, f: F1, args: Args) -> Outcome {
    let [x] = args else { return Ok(None) };
    if let Some(r) = x.as_rat() {
        let half = BigRat::from_ratio(1, 2).unwrap_or_else(BigRat::one);
        let n = match f {
            F1::Floor => r.floor(),
            F1::Ceil => -(-r).floor(),
            F1::Sign => BigInt::from_i64(r.signum() as i64),
            _ => {
                // Halves go to the even neighbour.
                let up = (&r + &half).floor();
                if BigRat::from_int(up.clone()) == &r + &half && !up.is_even() { up - BigInt::one() } else { up }
            }
        };
        return Ok(Some(Expr::Int(n)));
    }
    if let Some(i) = enclose(x).filter(|_| x.variables().is_empty()) {
        // One whole number for the whole enclosure is exact.
        let (a, b) = (f64::f1(f, i.lo()), f64::f1(f, i.hi()));
        if a == b {
            if let Some(n) = BigInt::from_f64(a) {
                return Ok(Some(Expr::Int(n)));
            }
        }
    }
    match x {
        Expr::Interval(_) => elementary_value(name, f, None, x),
        _ => Ok(None),
    }
}

fn part_of(args: Args, f: F1) -> Outcome {
    let [x] = args else { return Ok(None) };
    if let Expr::Real(_) | Expr::Complex(..) = x {
        return Ok(to_complex(x).map(|z| Expr::complex(Cx::f1(f, z))));
    }
    if to_real(x).is_some() {
        return Ok(Some(match f {
            F1::Im => Expr::zero(),
            F1::Arg => if to_real(x).unwrap_or(0.0) < 0.0 { Expr::sym("Pi") } else { Expr::zero() },
            _ => x.clone(),
        }));
    }
    if x.variables().is_empty() && f != F1::Arg {
        if let Some((re, im)) = crate::cas::simplify::rectangular(x) {
            return match f {
                F1::Re => Ok(Some(re)),
                F1::Im => Ok(Some(im)),
                _ => minus(re, times([im, Expr::sym("I")])?).map(Some),
            };
        }
    }
    Ok(None)
}

fn integers(args: Args, f: fn(&BigInt, &BigInt) -> BigInt) -> Outcome {
    let mut acc: Option<BigInt> = None;
    for a in args {
        let Expr::Int(n) = a else { return Ok(None) };
        acc = Some(acc.map_or_else(|| n.abs(), |m| f(&m, n)));
    }
    Ok(acc.map(Expr::Int))
}

/// How two numbers or quantities compare; `None` when that is not known.
pub fn compare(a: &Expr, b: &Expr) -> Result<Option<Ordering>> {
    if let (Some(x), Some(y)) = (a.as_rat(), b.as_rat()) {
        return Ok(Some(x.cmp(&y)));
    }
    if let (Expr::Quantity(_), _) | (_, Expr::Quantity(_)) = (a, b) {
        return match (to_quantity(a), to_quantity(b)) {
            (Some(x), Some(y)) => x.compare(&y),
            _ => Ok(None),
        };
    }
    if let (Some(x), Some(y)) = (a.to_f64(), b.to_f64()) {
        if !matches!(a, Expr::Interval(_)) && !matches!(b, Expr::Interval(_)) {
            return Ok(x.partial_cmp(&y));
        }
    }
    if a == b && !matches!(a, Expr::Interval(_)) {
        return Ok(Some(Ordering::Equal));
    }
    let (Some(x), Some(y)) = (enclose(a), enclose(b)) else { return Ok(None) };
    Ok(x.is_disjoint(&y).then(|| x.lo().total_cmp(&y.lo())))
}

fn extreme(args: Args, wanted: Ordering) -> Outcome {
    let mut all = Vec::new();
    for a in args {
        match a.items() {
            Some(items) => all.extend(items.into_owned()),
            None => all.push(a.clone()),
        }
    }
    let Some(mut best) = all.pop() else {
        let infinity = Expr::sym("Infinity");
        return Ok(Some(if wanted == Ordering::Greater { negate(infinity) } else { infinity }));
    };
    for a in all {
        match compare(&a, &best)? {
            Some(order) if order == wanted => best = a,
            Some(_) => {}
            None => return Ok(None),
        }
    }
    Ok(Some(best))
}

fn fraction_side(args: Args, below: bool) -> Outcome {
    let [e] = args else { return Ok(None) };
    let (n, d) = crate::cas::fraction_parts(e)?;
    Ok(Some(if below { d } else { n }))
}

fn comparison(r: &mut Registry) {
    macro_rules! chain {
        ($name:literal, $help:literal, |$order:ident| $test:expr) => {
            r.function($name, $help, |env, args| {
                env.charge(args.len() as u64)?;
                let mut known = true;
                for pair in args.windows(2) {
                    match compare(&pair[0], &pair[1])? {
                        Some($order) => {
                            if !$test {
                                return Ok(Some(Expr::Bool(false)));
                            }
                        }
                        None => known = false,
                    }
                }
                Ok(known.then_some(Expr::Bool(true)))
            });
        };
    }
    chain!("Less", "a < b", |o| o.is_lt());
    chain!("LessEqual", "a <= b", |o| o.is_le());
    chain!("Greater", "a > b", |o| o.is_gt());
    chain!("GreaterEqual", "a >= b", |o| o.is_ge());
    r.function("Equal", "a == b: true or false where that is known", |env, args| equal(env, args));
    r.function("Unequal", "a != b", |env, args| {
        Ok(match equal(env, args)? {
            Some(Expr::Bool(b)) => Some(Expr::Bool(!b)),
            _ => None,
        })
    });
    r.with("And", HOLD, "and(p, q, ...), p && q", |env, args| logic(env, args, false));
    r.with("Or", HOLD, "or(p, q, ...), p || q", |env, args| logic(env, args, true));
    r.function("Not", "not(p), !p", |_, args| {
        let [p] = args else { return Ok(None) };
        let flipped = |name: &str, a: &[Expr]| Some(Expr::call(name, a.to_vec()));
        Ok(match p {
            Expr::Bool(b) => Some(Expr::Bool(!b)),
            _ => match p.as_call() {
                Some(("Not", [q])) => Some(q.clone()),
                Some(("Less", a @ [_, _])) => flipped("GreaterEqual", a),
                Some(("Greater", a @ [_, _])) => flipped("LessEqual", a),
                Some(("LessEqual", a @ [_, _])) => flipped("Greater", a),
                Some(("GreaterEqual", a @ [_, _])) => flipped("Less", a),
                Some(("Equal", a @ [_, _])) => flipped("Unequal", a),
                Some(("Unequal", a @ [_, _])) => flipped("Equal", a),
                _ => None,
            },
        })
    });
    r.function("NumberQ", "is_number(e): whether e is a number", |_, args| Ok(Some(Expr::Bool(matches!(args, [e] if e.is_number())))));
    r.function("NumericQ", "is_numeric(e): whether e has a numeric value", |_, args| Ok(Some(Expr::Bool(matches!(args, [e] if e.is_number() || to_complex(e).is_some())))));
    r.function("IntegerQ", "is_integer(e)", |_, args| Ok(Some(Expr::Bool(matches!(args, [Expr::Int(_)])))));
    r.function("ListQ", "is_list(e)", |_, args| Ok(Some(Expr::Bool(matches!(args, [e] if e.is_list())))));
    r.function("AtomQ", "is_atom(e)", |_, args| Ok(Some(Expr::Bool(matches!(args, [e] if e.is_atom())))));
    for (name, test) in [("PositiveQ", Ordering::Greater), ("NegativeQ", Ordering::Less)] {
        let _ = test;
        r.with(name, Attributes::LISTABLE, "the sign of a number, false where it is not known", if name == "PositiveQ" {
            |_, args| Ok(Some(Expr::Bool(matches!(args, [e] if compare(e, &Expr::zero())? == Some(Ordering::Greater)))))
        } else {
            |_, args| Ok(Some(Expr::Bool(matches!(args, [e] if compare(e, &Expr::zero())? == Some(Ordering::Less)))))
        });
    }
}

fn equal(env: &mut Env, args: Args) -> Outcome {
    let mut known = true;
    for pair in args.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a == b && !matches!(a, Expr::Interval(_)) {
            continue;
        }
        if let (Some(x), Some(y)) = (a.items(), b.items()) {
            if x.len() != y.len() {
                return Ok(Some(Expr::Bool(false)));
            }
            for (x, y) in x.iter().zip(y.iter()) {
                match equal(env, &[x.clone(), y.clone()])? {
                    Some(Expr::Bool(true)) => {}
                    Some(_) => return Ok(Some(Expr::Bool(false))),
                    None => known = false,
                }
            }
            continue;
        }
        if let (Expr::Str(_), Expr::Str(_)) | (Expr::Bool(_), Expr::Bool(_)) = (a, b) {
            return Ok(Some(Expr::Bool(false)));
        }
        if let (Expr::Complex(..), _) | (_, Expr::Complex(..)) = (a, b) {
            if let (Some(x), Some(y)) = (to_complex(a), to_complex(b)) {
                if x != y {
                    return Ok(Some(Expr::Bool(false)));
                }
                continue;
            }
        }
        match compare(a, b)? {
            Some(Ordering::Equal) => {}
            Some(_) => return Ok(Some(Expr::Bool(false))),
            // Two constants that may be equal: exact algebra decides.
            None if a.variables().is_empty() && b.variables().is_empty() && !a.is_list() && !b.is_list() => {
                match crate::cas::simplify::is_identically_zero(env, &minus(a.clone(), b.clone())?)? {
                    true => {}
                    false => known = false,
                }
            }
            None => known = false,
        }
    }
    Ok(known.then_some(Expr::Bool(true)))
}

fn logic(env: &mut Env, args: Args, stop: bool) -> Outcome {
    let mut open = Vec::new();
    for a in args {
        match env.evaluate(a)? {
            Expr::Bool(b) if b == stop => return Ok(Some(Expr::Bool(stop))),
            Expr::Bool(_) => {}
            other => {
                if !open.contains(&other) {
                    open.push(other);
                }
            }
        }
    }
    Ok(Some(match open.len() {
        0 => Expr::Bool(!stop),
        1 => open.remove(0),
        _ => Expr::call(if stop { "Or" } else { "And" }, open),
    }))
}

/// The pairs of a rule, an association or lists of them.
pub fn rules_of(e: &Expr) -> Result<Vec<(Expr, Expr)>> {
    if let Expr::Assoc(pairs) = e {
        return Ok(pairs.to_vec());
    }
    match e.as_call() {
        Some(("Rule", [lhs, rhs])) => Ok(vec![(lhs.clone(), rhs.clone())]),
        Some(("List", items)) => Ok(items.iter().map(rules_of).collect::<Result<Vec<_>>>()?.concat()),
        _ => bad(format!("{} is not a rule", printer::to_text(e))),
    }
}

/// `body` with each parameter replaced by its argument, all at once.
pub fn fill(body: &Expr, bindings: &[(SymId, Expr)]) -> Expr {
    match body {
        Expr::Sym(s) => bindings.iter().find(|b| b.0 == *s).map_or_else(|| body.clone(), |b| b.1.clone()),
        Expr::Call(head, args) => Expr::Call(Box::new(fill(head, bindings)), args.iter().map(|a| fill(a, bindings)).collect()),
        _ => body.map_children(&mut |c| fill(c, bindings)),
    }
}

fn cases(r: &mut Registry) {
    r.with("If", Attributes::HOLD_REST, "when(test, then, else)", |env, args| match args {
        [Expr::Bool(true), yes, ..] => env.evaluate(yes).map(Some),
        [Expr::Bool(false), _, no, ..] => env.evaluate(no).map(Some),
        _ => Ok(None),
    });
    r.with("Piecewise", HOLD, "piecewise([[value, test], ...], default)", |env, args| {
        let (cases, default) = match args {
            [cases] => (cases, Expr::zero()),
            [cases, default] => (cases, default.clone()),
            _ => return Ok(None),
        };
        let Some(cases) = cases.args_of("List") else { return Ok(None) };
        let mut open = Vec::new();
        for case in cases {
            let Some([value, test]) = case.args_of("List") else { return bad("a case of piecewise is [value, condition]") };
            match env.evaluate(test)? {
                Expr::Bool(false) => {}
                Expr::Bool(true) if open.is_empty() => return env.evaluate(value).map(Some),
                Expr::Bool(true) => {
                    let value = env.evaluate(value)?;
                    return Ok(Some(Expr::call("Piecewise", [Expr::list(open), value])));
                }
                test => {
                    // Only the case that holds has to have a value.
                    let value = env.evaluate(value).unwrap_or_else(|_| value.clone());
                    open.push(Expr::list([value, test]));
                }
            }
        }
        let default = env.evaluate(&default)?;
        Ok(Some(if open.is_empty() { default } else { Expr::call("Piecewise", [Expr::list(open), default]) }))
    });
    r.operator("Function", HOLD, "a function of named parameters, as a term", |env, params, args| {
        let [names, body] = params else { return Ok(None) };
        let names: Vec<SymId> = names.args_of("List").unwrap_or(std::slice::from_ref(names)).iter().filter_map(Expr::as_sym).collect();
        if args.len() < names.len() {
            return bad(format!("the function takes {} arguments, not {}", names.len(), args.len()));
        }
        env.evaluate(&fill(body, &names.into_iter().zip(args.iter().cloned()).collect::<Vec<_>>())).map(Some)
    });
    r.operator("Closure", Attributes::NONE, "a Splash function, called for each value", |env, params, args| match SplashFn::from_params(params) {
        Some(f) => {
            env.charge(8)?;
            crate::splash::call(f, args)
        }
        None => Ok(None),
    });
}

fn inspection(r: &mut Registry) {
    r.function("Tex", "tex(e): e as TeX", |_, args| Ok(args.first().map(|e| Expr::string(&printer::to_latex(e)))));
    r.function("ToString", "to_string(e): the text of e", |_, args| Ok(args.first().map(|e| match e {
        Expr::Str(_) => e.clone(),
        _ => Expr::string(&printer::to_text(e)),
    })));
    r.function("Depth", "depth(e): levels of e", |_, args| Ok(args.first().map(|e| Expr::int(e.depth() as i64))));
    r.function("LeafCount", "leaf_count(e): atoms in e", |_, args| Ok(args.first().map(|e| Expr::int(e.leaf_count() as i64))));
    r.function("Variables", "variables(e): the symbols e depends on", |_, args| {
        Ok(args.first().map(|e| Expr::list(e.variables().into_iter().map(Expr::Sym).collect::<Vec<_>>())))
    });
    r.function("N", "n(e): e with numbers as doubles", |env, args| {
        let Some(e) = args.first() else { return Ok(None) };
        numericize(env, e).map(Some)
    });
}

/// `e` with its exact numbers and constants as doubles; an enclosure stays one.
pub fn numericize(env: &mut Env, e: &Expr) -> Result<Expr> {
    env.charge(1)?;
    match e {
        Expr::Int(_) | Expr::Rat(_) => return Ok(Expr::Real(e.to_f64().unwrap_or(f64::NAN))),
        Expr::PackedI64(s, d) => return Ok(Expr::PackedF64(s.clone(), d.iter().map(|&n| n as f64).collect())),
        Expr::Quantity(q) => {
            let value = match &q.value {
                crate::num::ScalarVal::Exact(r) => crate::num::ScalarVal::Real(r.to_f64()),
                other => other.clone(),
            };
            return Ok(Expr::Quantity(Box::new(Quantity { value, ..(**q).clone() })));
        }
        Expr::Sym(s) if s.name() == "Infinity" => return Ok(e.clone()),
        _ if e.is_atom() && !is_constant(e.as_sym().map_or("", SymId::name)) || e.is_packed() => return Ok(e.clone()),
        _ => {}
    }
    if !e.is_list() && e.variables().is_empty() && !contains_interval(e) {
        // The whole constant at once: fewer roundings than part by part.
        if let Some(x) = to_real(e) {
            return Ok(Expr::Real(x));
        }
        if let Some(z) = to_complex(e) {
            return Ok(Expr::complex(z));
        }
    }
    if let Some(items) = e.items() {
        let values = items.iter().map(|a| numericize(env, a)).collect::<Result<Vec<_>>>()?;
        return Ok(crate::expr::collections::pack(values));
    }
    let mapped = match e.as_call() {
        // x^2 keeps its exponent: x^2. says something weaker.
        Some(("Power", [base, n @ Expr::Int(_)])) => Expr::call("Power", [numericize(env, base)?, n.clone()]),
        Some(("Rule", [lhs, rhs])) => return Ok(Expr::rule(lhs.clone(), numericize(env, rhs)?)),
        _ => {
            let Expr::Call(head, args) = e else { return Ok(e.clone()) };
            Expr::Call(head.clone(), args.iter().map(|a| numericize(env, a)).collect::<Result<_>>()?)
        }
    };
    env.evaluate(&mapped)
}

fn contains_interval(e: &Expr) -> bool {
    matches!(e, Expr::Interval(_)) || e.any_child(&mut contains_interval)
}

/// The unit an expression names: a quantity of 1, a symbol, a string, or their products and powers.
pub fn unit_of(e: &Expr) -> Result<UnitExpr> {
    match e {
        Expr::Str(text) => UnitExpr::parse(text),
        Expr::Sym(s) => UnitExpr::parse(s.name()),
        Expr::Quantity(q) => match &q.unit_hint {
            Some(unit) => Ok(unit.clone()),
            None => UnitExpr::parse(&q.dim.units()),
        },
        Expr::Int(_) if e.is_one() => Ok(UnitExpr::default()),
        _ => match e.as_call() {
            Some(("Times", factors)) => factors.iter().try_fold(UnitExpr::default(), |u, f| u.mul(&unit_of(f)?)),
            Some(("Power", [base, n])) => {
                let n = n.as_rat().and_then(|r| crate::num::Exponent::from_rat(&r)).ok_or_else(|| MathsError::Argument("a unit's power is a small fraction".into()))?;
                unit_of(base)?.pow(n)
            }
            _ => bad(format!("{} is not a unit", printer::to_text(e))),
        },
    }
}

/// A quantity for an expression that is a number, a quantity, or a constant times one.
fn quantity_of(env: &mut Env, e: &Expr) -> Result<Option<Quantity>> {
    if let Some(q) = to_quantity(e) {
        return Ok(Some(q));
    }
    let number = numericize(env, e)?;
    Ok(to_quantity(&number))
}

fn units(r: &mut Registry) {
    r.function("Quantity", "qty(x, \"unit\"): x of a unit", |_, args| {
        let (value, unit) = match args {
            [value, unit] => (value, unit_of(unit)?),
            [unit] => (&Expr::one(), unit_of(unit)?),
            _ => return Ok(None),
        };
        match to_quantity(value) {
            Some(q) if q.dim.is_none() => Ok(Some(Expr::quantity(Quantity::new(q.value, unit)?))),
            Some(q) => Ok(Some(Expr::quantity(q.mul(&Quantity::new(uom::ScalarVal::from_i64(1), unit)?)?))),
            None => match to_real(value) {
                Some(x) => Ok(Some(Expr::quantity(Quantity::new(uom::ScalarVal::Real(x), unit)?))),
                None => Ok(None),
            },
        }
    });
    r.function("UnitConvert", "convert(q, unit), q.to(unit)", |env, args| match args {
        [q] => Ok(match quantity_of(env, q)? {
            Some(q) => Some(Expr::quantity(q.to_base()?)),
            None => None,
        }),
        [q, unit] => {
            let unit = unit_of(unit)?;
            Ok(match quantity_of(env, q)? {
                Some(q) => Some(Expr::Quantity(Box::new(convert(&q, &unit)?))),
                None => None,
            })
        }
        _ => Ok(None),
    });
    r.with("QuantityMagnitude", Attributes::LISTABLE, "quantity_magnitude(q), or in a unit: quantity_magnitude(q, unit)", |env, args| {
        let Some(q) = args.first().map(|e| quantity_of(env, e)).transpose()?.flatten() else { return Ok(None) };
        let q = match args.get(1) {
            Some(unit) => convert(&q, &unit_of(unit)?)?,
            None => q,
        };
        Ok(Some(Expr::quantity(Quantity::dimensionless(q.value))))
    });
    r.with("QuantityUnit", Attributes::LISTABLE, "quantity_unit(q): its unit as text", |_, args| {
        let [Expr::Quantity(q)] = args else { return Ok(None) };
        Ok(Some(Expr::string(&q.unit_hint.as_ref().map_or_else(|| q.dim.units(), UnitExpr::to_string))))
    });
}
