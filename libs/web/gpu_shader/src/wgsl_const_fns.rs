#![forbid(unsafe_code)]

//! The `@const` builtin functions of `wgsl_const`, applied to constant values.

use crate::wgsl_ast::{Packed4x8, WgslBinOp, WgslUnaryOp};
use crate::wgsl_const::{
    binary, columns, convert, dot, fail, float_of, half_bits, half_value, int_of, round_f16, scalar_binary, unary, unify, zip_n, CVal, Eval, Fault, Known, Sk,
};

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

/// The arguments of a float builtin as values of one kind: AbstractInt becomes AbstractFloat.
fn floats(args: &[CVal]) -> Eval<(Vec<CVal>, Sk)> {
    let (u, k) = unify(args)?;
    if k.is_float() {
        return Ok((u, k));
    }
    if k != Sk::AInt { return Err(Fault::NotConst); }
    Ok((u.iter().map(|v| convert(v, Sk::AFloat)).collect::<Eval<_>>()?, Sk::AFloat))
}

/// A float builtin applied componentwise.
fn float_fn<const N: usize>(args: &[CVal], f: fn([f64; N]) -> f64) -> Eval<CVal> {
    let (u, k) = floats(args)?;
    zip_n(&u, &mut |lane| {
        let lane: &[CVal; N] = lane.try_into().ok().known()?;
        let mut values = [0.0; N];
        for i in 0..N {
            values[i] = lane[i].as_f64().known()?;
        }
        float_of(k, f(values))
    })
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

/// `ldexp(e1, e2)`: `e2` above the type's bias + 1 (1024 for AbstractFloat, 128 for f32, 16 for f16) is a
/// shader-creation error whatever `e1` is.
fn ldexp(args: &[CVal]) -> Eval<CVal> {
    let x = float_fn::<1>(&args[..1], |[x]| x)?;
    let k = x.kind().known()?;
    let max: i128 = match k {
        Sk::AFloat => 1024,
        Sk::F16 => 16,
        _ => 128,
    };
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

fn packed(op: Packed4x8, args: &[CVal]) -> Eval<CVal> {
    if args.len() != op.arity() { return fail("wrong argument count for a packed integer builtin"); }
    let word = |v: &CVal| match convert(v, Sk::U32) {
        Ok(CVal::U32(x)) => Ok(x.to_le_bytes()),
        _ => fail("expected a packed u32"),
    };
    match op {
        Packed4x8::Pack { signed, clamp } => {
            let CVal::Vec(lanes) = &args[0] else { return fail("expected a four-component vector") };
            if lanes.len() != 4 { return fail("expected four components"); }
            let mut bytes = [0; 4];
            for (byte, lane) in bytes.iter_mut().zip(lanes) {
                *byte = match convert(lane, if signed { Sk::I32 } else { Sk::U32 }) {
                    Ok(CVal::I32(x)) => if clamp { x.clamp(-128, 127) as u8 } else { x as u8 },
                    Ok(CVal::U32(x)) => if clamp { x.min(255) as u8 } else { x as u8 },
                    _ => return fail("incorrect integer vector type for packing"),
                };
            }
            Ok(CVal::U32(u32::from_le_bytes(bytes)))
        }
        Packed4x8::Unpack { signed } => Ok(CVal::Vec(word(&args[0])?.into_iter().map(|b| {
            if signed { CVal::I32(i32::from(b as i8)) } else { CVal::U32(u32::from(b)) }
        }).collect())),
        Packed4x8::Dot { signed } => {
            let pairs = word(&args[0])?.into_iter().zip(word(&args[1])?);
            Ok(if signed {
                CVal::I32(pairs.map(|(a, b)| i32::from(a as i8) * i32::from(b as i8)).sum())
            } else {
                CVal::U32(pairs.map(|(a, b)| u32::from(a) * u32::from(b)).sum())
            })
        }
    }
}

/// Whether the fields of `pack4x8snorm` and the like are signed, and their bits.
fn fields(name: &str) -> (bool, u32) {
    (name.ends_with("snorm"), if name.contains("4x8") { 8 } else { 16 })
}

/// The floats `v` in the fields of one word, the first lowest.
fn pack(name: &str, v: &[CVal]) -> Eval<CVal> {
    let (signed, bits) = fields(name);
    if v.len() as u32 * bits != 32 { return Err(Fault::NotConst); }
    let mut word = 0;
    for (i, v) in v.iter().enumerate() {
        let x = v.as_f64().known()?;
        let field = if name == "pack2x16float" {
            // Values that only round into half precision are out of its range too.
            if x.abs() > 65504.0 { return fail("pack2x16float of a value out of half precision's range"); }
            half_bits(x).into()
        } else {
            let steps = f64::from((1u32 << (bits - u32::from(signed))) - 1);
            let n = (0.5 + steps * x.clamp(if signed { -1.0 } else { 0.0 }, 1.0)).floor() as i32;
            n as u32 & ((1 << bits) - 1)
        };
        word |= field << (bits * i as u32);
    }
    Ok(CVal::U32(word))
}

fn unpack(name: &str, word: u32) -> Eval<CVal> {
    let (signed, bits) = fields(name);
    let values = (0..32 / bits).map(|i| {
        let field = word >> (bits * i) & ((1 << bits) - 1);
        float_of(Sk::F32, if name == "unpack2x16float" {
            half_value(field as u16)
        } else if signed {
            // Shifted up and down again, its sign fills the bits above.
            let field = ((field << (32 - bits)) as i32) >> (32 - bits);
            (f64::from(field) / f64::from((1u32 << (bits - 1)) - 1)).max(-1.0)
        } else {
            f64::from(field) / f64::from((1u32 << bits) - 1)
        })
    });
    Ok(CVal::Vec(values.collect::<Eval<_>>()?))
}

/// The determinant of the square matrix `m`, along its first column.
fn determinant(m: &[Vec<f64>]) -> f64 {
    let [first, rest @ ..] = m else { return 1.0 };
    first.iter().enumerate().map(|(r, v)| {
        let minor: Vec<Vec<f64>> = rest.iter().map(|c| c.iter().enumerate().filter(|(i, _)| *i != r).map(|(_, v)| *v).collect()).collect();
        if r % 2 == 0 { v * determinant(&minor) } else { -v * determinant(&minor) }
    }).sum()
}

pub(crate) fn builtin(name: &str, args: &[CVal]) -> Eval<CVal> {
    use std::f64::consts::PI;
    if let Some(op) = Packed4x8::builtin(name) {
        return packed(op, args);
    }
    if name == "dot" {
        let [CVal::Vec(a), CVal::Vec(b)] = args else { return fail("dot requires two vectors") };
        if a.len() != b.len() || args[0].kind() == Some(Sk::Bool) || args[1].kind() == Some(Sk::Bool) {
            return fail("dot requires matching numeric vectors");
        }
        let u = match unify(args) {
            Ok((u, _)) => u,
            Err(Fault::NotConst) => return fail("dot requires matching numeric vectors"),
            Err(e) => return Err(e),
        };
        return dot(u[0].components(), u[1].components());
    }
    let n = args.len();
    // The kind the arguments share decides between the integer and the float overloads.
    let unified = match name {
        "abs" | "min" | "max" | "clamp" | "sign" | "determinant" => unify(args).ok(),
        _ => None,
    };
    let int = matches!(unified, Some((_, Sk::AInt | Sk::I32 | Sk::U32)));
    Ok(match (name, n) {
        ("abs", 1) if int => args[0].map(&mut |s| match *s {
            CVal::AInt(x) => Ok(CVal::AInt(x.wrapping_abs())),
            CVal::I32(x) => Ok(CVal::I32(x.wrapping_abs())),
            ref u => Ok(u.clone()),
        })?,
        ("min" | "max", 2) | ("clamp", 3) if int => {
            let (u, _) = unified.known()?;
            zip_n(&u, &mut |s| {
                let pick = |a: &CVal, b: &CVal, max: bool| {
                    let (x, y) = (a.as_i128().known()?, b.as_i128().known()?);
                    Ok(if (x < y) == max { b.clone() } else { a.clone() })
                };
                if name == "clamp" && s[1].as_i128() > s[2].as_i128() { return fail("clamp's low is above its high"); }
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
            let all = name == "all";
            CVal::Bool(args[0].components().iter().try_fold(all, |acc, v| match v {
                CVal::Bool(b) => Ok(if all { acc && *b } else { acc || *b }),
                _ => Err(Fault::NotConst),
            })?)
        }
        ("length", 1) => {
            let v = float_fn::<1>(args, |[x]| x.abs())?;
            if !matches!(v, CVal::Vec(_)) { return Ok(v); }
            let c = v.components();
            float_fn::<1>(&[dot(c, c)?], |[x]| x.sqrt())?
        }
        ("faceForward", 3) => {
            let (u, _) = floats(args)?;
            let d = dot(u[1].components(), u[2].components())?;
            if d.as_f64().known()? < 0.0 { u[0].clone() } else { unary(WgslUnaryOp::Neg, u[0].clone())? }
        }
        ("reflect", 2) => {
            let (u, k) = floats(args)?;
            let d = binary(WgslBinOp::Mul, float_of(k, 2.0)?, dot(u[1].components(), u[0].components())?)?;
            binary(WgslBinOp::Sub, u[0].clone(), binary(WgslBinOp::Mul, d, u[1].clone())?)?
        }
        ("refract", 3) => {
            let (u, k) = floats(args)?;
            let [a, b, c] = u.as_slice() else { return Err(Fault::NotConst) };
            let mul = |x: &CVal, y: &CVal| binary(WgslBinOp::Mul, x.clone(), y.clone());
            let rest = |x: CVal| binary(WgslBinOp::Sub, float_of(k, 1.0)?, x);
            let d = dot(b.components(), a.components())?;
            let left = rest(mul(&mul(c, c)?, &rest(mul(&d, &d)?)?)?)?;
            if left.as_f64().known()? < 0.0 { return mul(a, &float_of(k, 0.0)?); }
            let along = binary(WgslBinOp::Add, mul(c, &d)?, float_fn::<1>(&[left], |[x]| x.sqrt())?)?;
            binary(WgslBinOp::Sub, mul(c, a)?, mul(&along, b)?)?
        }
        ("distance", 2) => {
            let (u, _) = floats(args)?;
            builtin("length", &[binary(WgslBinOp::Sub, u[0].clone(), u[1].clone())?])?
        }
        ("normalize", 1) => {
            let len = builtin("length", args)?;
            binary(WgslBinOp::Div, float_fn::<1>(args, |[x]| x)?, len)?
        }
        ("cross", 2) => {
            let (u, _) = floats(args)?;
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
            let v = float_fn::<1>(args, |[x]| x)?;
            let exp_kind = if v.kind().known()? == Sk::AFloat { Sk::AInt } else { Sk::I32 };
            let fract = v.map(&mut |s| float_of(s.kind().known()?, frexp_f64(s.as_f64().known()?).0))?;
            let exp = v.map(&mut |s| int_of(exp_kind, i128::from(frexp_f64(s.as_f64().known()?).1)))?;
            CVal::Result(vec![("fract", fract), ("exp", exp)])
        }
        ("modf", 1) => {
            let whole = float_fn::<1>(args, |[x]| x.trunc())?;
            let fract = float_fn::<1>(args, |[x]| x - x.trunc())?;
            CVal::Result(vec![("fract", fract), ("whole", whole)])
        }
        ("ldexp", 2) => ldexp(args)?,
        ("atan2", 2) => float_fn::<2>(args, |[x, y]| x.atan2(y))?,
        ("max", 2) => float_fn::<2>(args, |[x, y]| x.max(y))?,
        ("min", 2) => float_fn::<2>(args, |[x, y]| x.min(y))?,
        ("pow", 2) => float_fn::<2>(args, |[x, y]| if x < 0.0 || x == 0.0 && y <= 0.0 { f64::NAN } else { x.powf(y) })?,
        ("step", 2) => float_fn::<2>(args, |[x, y]| if y >= x { 1.0 } else { 0.0 })?,
        ("clamp", 3) => float_fn::<3>(args, |[x, y, z]| if y > z { f64::NAN } else { x.max(y).min(z) })?,
        ("fma", 3) => float_fn::<3>(args, |[x, y, z]| x.mul_add(y, z))?,
        ("mix", 3) => {
            let (u, k) = floats(args)?;
            zip_n(&u, &mut |s| {
                let b = scalar_binary(WgslBinOp::Mul, &s[1], &s[2])?;
                let a = scalar_binary(WgslBinOp::Mul, &s[0], &scalar_binary(WgslBinOp::Sub, &float_of(k, 1.0)?, &s[2])?)?;
                scalar_binary(WgslBinOp::Add, &a, &b)
            })?
        }
        ("smoothstep", 3) => float_fn::<3>(args, |[low, high, x]| {
            if low == high { return f64::NAN; }
            let t = ((x - low) / (high - low)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        })?,
        ("transpose", 1) => {
            let CVal::Mat(m) = &args[0] else { return Err(Fault::NotConst) };
            let m = columns(m)?;
            CVal::Mat((0..m.first().known()?.len()).map(|r| CVal::Vec(m.iter().map(|c| c[r].clone()).collect())).collect())
        }
        ("determinant", 1) => {
            let (CVal::Mat(m), Some((_, k))) = (&args[0], unified) else { return Err(Fault::NotConst) };
            let m: Vec<Vec<f64>> = columns(m)?.iter().map(|c| c.iter().map(|v| v.as_f64().known()).collect()).collect::<Eval<_>>()?;
            if m.iter().any(|c| c.len() != m.len()) { return Err(Fault::NotConst); }
            float_of(k, determinant(&m))?
        }
        ("quantizeToF16", 1) => convert(&args[0], Sk::F32)?.map(&mut |s| {
            let v = s.as_f64().known()?;
            let rounded = round_f16(v);
            if rounded.is_infinite() { fail(format!("{v} is out of half precision's range")) } else { float_of(Sk::F32, rounded) }
        })?,
        ("pack2x16float" | "pack2x16unorm" | "pack2x16snorm" | "pack4x8unorm" | "pack4x8snorm", 1) => pack(name, convert(&args[0], Sk::F32)?.components())?,
        ("unpack2x16float" | "unpack2x16unorm" | "unpack2x16snorm" | "unpack4x8unorm" | "unpack4x8snorm", 1) => {
            let CVal::U32(word) = convert(&args[0], Sk::U32)? else { return Err(Fault::NotConst) };
            unpack(name, word)?
        }
        (name, 1) => {
            let op: fn(f64) -> f64 = match name {
                "acosh" => f64::acosh,
                "asinh" => f64::asinh,
                "atanh" => f64::atanh,
                "cosh" => f64::cosh,
                "degrees" => |x| x * (180.0 / PI),
                "radians" => |x| x * (PI / 180.0),
                "inverseSqrt" => |x| 1.0 / x.sqrt(),
                "round" => f64::round_ties_even,
                "saturate" => |x| x.clamp(0.0, 1.0),
                "sinh" => f64::sinh,
                "tanh" => f64::tanh,
                "trunc" => f64::trunc,
                _ => crate::operators::const_unary(name).known()?,
            };
            let (u, k) = floats(args)?;
            zip_n(&u, &mut |s| float_of(k, op(s[0].as_f64().known()?)))?
        }
        _ => return Err(Fault::NotConst),
    })
}
