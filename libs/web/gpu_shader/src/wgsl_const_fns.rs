#![forbid(unsafe_code)]

//! The `@const` builtin functions of `wgsl_const`, applied to constant values.

use crate::wgsl_ast::WgslBinOp;
use crate::wgsl_const::{binary, convert, dot, fail, float_of, int_of, scalar_binary, unify, zip_n, CVal, Eval, Fault, Known, Sk};

/// `frexp` of one float: `fract` in [0.5, 1) with `x`'s sign and `x = fract * 2^exp`.
pub fn frexp_f64(x: f64) -> (f64, i64) {
    if x == 0.0 || !x.is_finite() {
        return (x, 0);
    }
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i64;
    if e == 0 {
        // A subnormal: normalise first.
        let (f, e) = frexp_f64(x * 2f64.powi(64));
        return (f, e - 64);
    }
    (f64::from_bits((bits & !(0x7ffu64 << 52)) | (1022u64 << 52)), e - 1022)
}

/// `x * 2^e`, correctly rounded, in constant time for any `e`: past the f64 range the result
/// is an infinity (overflow) or a signed zero.
pub fn ldexp_f64(x: f64, e: i64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let (f, ex) = frexp_f64(x);
    // x = f * 2^ex with f in [0.5, 1); the result is f * 2^t.
    let t = ex.saturating_add(e);
    if t > 1024 {
        return f * f64::INFINITY;
    }
    if t >= -1021 {
        // A normal result: (2f) * 2^(t - 1) with 2f in [1, 2) is exact.
        return (2.0 * f) * 2f64.powi((t - 1) as i32);
    }
    if t < -1075 {
        return f * 0.0;
    }
    // A subnormal result: one rounding to the multiples of 2^-1074. f * 2^(t + 1074) lies in
    // [2^-2, 2^53) and is exact; it rounds (ties to even) to the result's units of 2^-1074.
    let units = (f * 2f64.powi((t + 1074) as i32)).round_ties_even();
    units * f64::from_bits(1)
}

/// A float builtin applied componentwise; AbstractInt arguments become AbstractFloat.
fn float_fn(args: &[CVal], f: &mut impl FnMut(&[f64]) -> f64) -> Eval<CVal> {
    let (u, k) = unify(args)?;
    let k = if k == Sk::AInt { Sk::AFloat } else { k };
    if !k.is_float() {
        return Err(Fault::NotConst);
    }
    let u: Vec<CVal> = u.iter().map(|v| convert(v, k)).collect::<Eval<_>>()?;
    zip_n(&u, &mut |s| float_of(k, f(&s.iter().map(|v| v.as_f64()).collect::<Option<Vec<_>>>().known()?)))
}

/// `select(f, t, cond)`: a scalar condition picks a whole value; a vector condition picks
/// componentwise between vectors of its size (no scalar broadcast).
fn select(args: &[CVal]) -> Eval<CVal> {
    let (u, _) = unify(&args[..2])?;
    match &args[2] {
        CVal::Bool(c) => Ok(if *c { u[1].clone() } else { u[0].clone() }),
        CVal::Vec(cs) => {
            let (CVal::Vec(f), CVal::Vec(t)) = (&u[0], &u[1]) else { return Err(Fault::NotConst) };
            if f.len() != cs.len() || t.len() != cs.len() {
                return Err(Fault::NotConst);
            }
            let pick = |((c, f), t): ((&CVal, &CVal), &CVal)| match c {
                CVal::Bool(c) => Ok(if *c { t.clone() } else { f.clone() }),
                _ => Err(Fault::NotConst),
            };
            Ok(CVal::Vec(cs.iter().zip(f).zip(t).map(pick).collect::<Eval<_>>()?))
        }
        _ => Err(Fault::NotConst),
    }
}

/// `ldexp(e1, e2)`: `e2` above the type's bias + 1 (1024 for AbstractFloat, 128 for f32) is a
/// shader-creation error whatever `e1` is.
fn ldexp(args: &[CVal]) -> Eval<CVal> {
    let x = float_fn(&args[..1], &mut |x| x[0])?;
    let k = x.kind().known()?;
    let max: i128 = if k == Sk::AFloat { 1024 } else { 128 };
    zip_n(&[x, args[1].clone()], &mut |s| {
        if !matches!(s[1].kind(), Some(Sk::AInt | Sk::I32)) {
            return Err(Fault::NotConst);
        }
        let e = s[1].as_i128().known()?;
        if e > max {
            return fail(format!("ldexp exponent {e} exceeds {max} for {}", k.name()));
        }
        float_of(k, ldexp_f64(s[0].as_f64().known()?, e.max(i128::from(i64::MIN)) as i64))
    })
}

pub(crate) fn builtin(name: &str, args: &[CVal]) -> Eval<CVal> {
    use std::f64::consts::PI;
    let n = args.len();
    // The kind the arguments share decides between the integer and the float overloads.
    let k = if matches!(name, "select" | "ldexp" | "all" | "any") { None } else { unify(args).ok().map(|(_, k)| k) };
    let int = matches!(k, Some(Sk::AInt | Sk::I32 | Sk::U32));
    Ok(match (name, n) {
        ("abs", 1) if int => args[0].map(&mut |s| match *s {
            CVal::AInt(x) => Ok(CVal::AInt(x.wrapping_abs())),
            CVal::I32(x) => Ok(CVal::I32(x.wrapping_abs())),
            ref u => Ok(u.clone()),
        })?,
        ("min" | "max", 2) | ("clamp", 3) if int => {
            let (u, _) = unify(args)?;
            zip_n(&u, &mut |s| {
                let pick = |a: &CVal, b: &CVal, max: bool| {
                    let (x, y) = (a.as_i128().known()?, b.as_i128().known()?);
                    Ok(if (x < y) == max { b.clone() } else { a.clone() })
                };
                match name {
                    "min" => pick(&s[0], &s[1], false),
                    "max" => pick(&s[0], &s[1], true),
                    _ => pick(&pick(&s[0], &s[1], true)?, &s[2], false),
                }
            })?
        }
        ("sign", 1) if int => args[0].map(&mut |s| {
            let v = s.as_i128().known()?.signum();
            int_of(s.kind().known()?, if s.kind() == Some(Sk::U32) { v.max(0) } else { v })
        })?,
        ("select", 3) => select(args)?,
        ("all" | "any", 1) => {
            let c = args[0].components();
            let b: Option<Vec<bool>> = c.iter().map(|v| if let CVal::Bool(b) = v { Some(*b) } else { None }).collect();
            let b = b.known()?;
            CVal::Bool(if name == "all" { b.iter().all(|x| *x) } else { b.iter().any(|x| *x) })
        }
        ("dot", 2) => {
            let (u, _) = unify(args)?;
            dot(&u[0].components(), &u[1].components())?
        }
        ("length", 1) => {
            let v = float_fn(&[args[0].clone()], &mut |x| x[0])?;
            let c = v.components();
            float_of(v.kind().known()?, c.iter().map(|x| x.as_f64().map(|f| f * f)).sum::<Option<f64>>().known()?.sqrt())?
        }
        ("distance", 2) => builtin("length", &[binary(WgslBinOp::Sub, args[0].clone(), args[1].clone())?])?,
        ("normalize", 1) => {
            let len = builtin("length", args)?;
            binary(WgslBinOp::Div, float_fn(args, &mut |x| x[0])?, len)?
        }
        ("cross", 2) => {
            let (u, _) = unify(args)?;
            let (a, b) = (u[0].components(), u[1].components());
            if a.len() != 3 || b.len() != 3 {
                return Err(Fault::NotConst);
            }
            let m = |i: usize, j: usize| {
                let p = scalar_binary(WgslBinOp::Mul, &a[i], &b[j])?;
                let q = scalar_binary(WgslBinOp::Mul, &a[j], &b[i])?;
                scalar_binary(WgslBinOp::Sub, &p, &q)
            };
            CVal::Vec(vec![m(1, 2)?, m(2, 0)?, m(0, 1)?])
        }
        ("frexp", 1) => {
            let v = float_fn(args, &mut |x| x[0])?;
            let exp_kind = if v.kind().known()? == Sk::AFloat { Sk::AInt } else { Sk::I32 };
            let fract = v.map(&mut |s| float_of(s.kind().known()?, frexp_f64(s.as_f64().known()?).0))?;
            let exp = v.map(&mut |s| int_of(exp_kind, i128::from(frexp_f64(s.as_f64().known()?).1)))?;
            CVal::Struct(vec![("fract", fract), ("exp", exp)])
        }
        ("modf", 1) => {
            let whole = float_fn(args, &mut |x| x[0].trunc())?;
            let fract = float_fn(args, &mut |x| x[0] - x[0].trunc())?;
            CVal::Struct(vec![("fract", fract), ("whole", whole)])
        }
        ("ldexp", 2) => ldexp(args)?,
        ("abs", 1) => float_fn(args, &mut |x| x[0].abs())?,
        ("acos", 1) => float_fn(args, &mut |x| x[0].acos())?,
        ("acosh", 1) => float_fn(args, &mut |x| x[0].acosh())?,
        ("asin", 1) => float_fn(args, &mut |x| x[0].asin())?,
        ("asinh", 1) => float_fn(args, &mut |x| x[0].asinh())?,
        ("atan", 1) => float_fn(args, &mut |x| x[0].atan())?,
        ("atanh", 1) => float_fn(args, &mut |x| x[0].atanh())?,
        ("atan2", 2) => float_fn(args, &mut |x| x[0].atan2(x[1]))?,
        ("ceil", 1) => float_fn(args, &mut |x| x[0].ceil())?,
        ("cos", 1) => float_fn(args, &mut |x| x[0].cos())?,
        ("cosh", 1) => float_fn(args, &mut |x| x[0].cosh())?,
        ("degrees", 1) => float_fn(args, &mut |x| x[0] * (180.0 / PI))?,
        ("radians", 1) => float_fn(args, &mut |x| x[0] * (PI / 180.0))?,
        ("exp", 1) => float_fn(args, &mut |x| x[0].exp())?,
        ("exp2", 1) => float_fn(args, &mut |x| x[0].exp2())?,
        ("floor", 1) => float_fn(args, &mut |x| x[0].floor())?,
        ("fract", 1) => float_fn(args, &mut |x| x[0] - x[0].floor())?,
        ("inverseSqrt", 1) => float_fn(args, &mut |x| 1.0 / x[0].sqrt())?,
        ("log", 1) => float_fn(args, &mut |x| x[0].ln())?,
        ("log2", 1) => float_fn(args, &mut |x| x[0].log2())?,
        ("round", 1) => float_fn(args, &mut |x| x[0].round_ties_even())?,
        ("saturate", 1) => float_fn(args, &mut |x| x[0].clamp(0.0, 1.0))?,
        ("sign", 1) => float_fn(args, &mut |x| if x[0] > 0.0 { 1.0 } else if x[0] < 0.0 { -1.0 } else { 0.0 })?,
        ("sin", 1) => float_fn(args, &mut |x| x[0].sin())?,
        ("sinh", 1) => float_fn(args, &mut |x| x[0].sinh())?,
        ("sqrt", 1) => float_fn(args, &mut |x| x[0].sqrt())?,
        ("tan", 1) => float_fn(args, &mut |x| x[0].tan())?,
        ("tanh", 1) => float_fn(args, &mut |x| x[0].tanh())?,
        ("trunc", 1) => float_fn(args, &mut |x| x[0].trunc())?,
        ("max", 2) => float_fn(args, &mut |x| x[0].max(x[1]))?,
        ("min", 2) => float_fn(args, &mut |x| x[0].min(x[1]))?,
        ("pow", 2) => float_fn(args, &mut |x| x[0].powf(x[1]))?,
        ("step", 2) => float_fn(args, &mut |x| if x[1] >= x[0] { 1.0 } else { 0.0 })?,
        ("clamp", 3) => float_fn(args, &mut |x| x[0].max(x[1]).min(x[2]))?,
        ("fma", 3) => float_fn(args, &mut |x| x[0].mul_add(x[1], x[2]))?,
        ("mix", 3) => float_fn(args, &mut |x| x[0] * (1.0 - x[2]) + x[1] * x[2])?,
        ("smoothstep", 3) => float_fn(args, &mut |x| {
            let t = ((x[2] - x[0]) / (x[1] - x[0])).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        })?,
        _ => return Err(Fault::NotConst),
    })
}
