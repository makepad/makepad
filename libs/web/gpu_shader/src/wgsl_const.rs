#![forbid(unsafe_code)]

//! WGSL const-expression evaluation: AbstractInt (i64) and AbstractFloat (f64) arithmetic
//! with the spec's automatic conversions, vectors, matrices, arrays, structs, the `frexp` /
//! `modf` result structs, and the `@const` builtins.
//!
//! Lowering folds every expression this evaluates (`WgslCtx::try_fold`), so abstract values
//! keep their 64-bit range and precision and never reach a backend (MSL, HLSL and SPIR-V have
//! no 64-bit numbers). An evaluation ends in a value or a [`Fault`]: [`Fault::NotConst`] for an
//! expression this evaluator does not handle (a runtime value, an unsupported builtin or
//! shape), which the caller lowers as runtime code; [`Fault::Error`] for a const-expression
//! whose evaluation is a shader-creation error (an AbstractInt overflow, a division by zero, a
//! value outside its type, a NaN or infinity), which fails the compile.
//!
//! Evaluation is bounded: expression nesting by [`MAX_CONST_EVAL_DEPTH`], the scalars one value
//! holds by [`MAX_CONST_LEAVES`], and `ldexp` scales in constant time.

use std::cell::Cell;

use makepad_shader::shader_ir::IrScalar;

use crate::wgsl_ast::*;
use crate::wgsl_check::{CheckedWgslStruct, WgslType};
use crate::wgsl_const_fns::builtin;
pub use crate::wgsl_const_fns::{frexp_f64, ldexp_f64};

/// How deep the evaluator recurses into an expression (the parser bounds expression trees
/// well below this; the guard keeps evaluation itself bounded).
pub const MAX_CONST_EVAL_DEPTH: u32 = 2048;

/// The scalars one constant value may hold (a WGSL array holds at most 65 536 elements here).
/// Bounds what nested composite constants (`array(c, c, ..)` of arrays) can expand to.
pub const MAX_CONST_LEAVES: usize = 65_536;

#[derive(Clone, Debug, PartialEq)]
pub enum CVal {
    Bool(bool),
    AInt(i64),
    AFloat(f64),
    I32(i32),
    U32(u32),
    F32(f32),
    /// A value half precision holds exactly.
    F16(f32),
    /// Vector components, all of one scalar kind.
    Vec(Vec<CVal>),
    /// Matrix columns, each a `Vec`.
    Mat(Vec<CVal>),
    Array(Vec<CVal>),
    /// The fields of the module's struct of this index, in order.
    Struct(usize, Vec<CVal>),
    /// A builtin's result struct (`frexp`, `modf`), by field name.
    Result(Vec<(&'static str, CVal)>),
}

/// Why an expression has no constant value.
#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    /// Not a const-expression this evaluator handles: lowered as runtime code.
    NotConst,
    /// A const-expression whose evaluation is a shader-creation error.
    Error(String),
}

/// An evaluation result.
pub type Eval<T> = Result<T, Fault>;

/// `None` (an unknown value or shape) as [`Fault::NotConst`].
pub(crate) trait Known<T> {
    fn known(self) -> Eval<T>;
}

impl<T> Known<T> for Option<T> {
    fn known(self) -> Eval<T> {
        self.ok_or(Fault::NotConst)
    }
}

pub(crate) fn fail<T>(msg: impl Into<String>) -> Eval<T> {
    Err(Fault::Error(msg.into()))
}

/// The scalar kind of a value's components.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sk {
    Bool,
    AInt,
    AFloat,
    I32,
    U32,
    F32,
    F16,
}

impl Sk {
    fn of_scalar(s: IrScalar) -> Option<Sk> {
        Some(match s {
            IrScalar::Bool => Sk::Bool,
            IrScalar::I32 => Sk::I32,
            IrScalar::U32 => Sk::U32,
            IrScalar::F32 => Sk::F32,
            IrScalar::F16 => Sk::F16,
            _ => return None,
        })
    }
    pub(crate) fn is_float(self) -> bool {
        matches!(self, Sk::AFloat | Sk::F32 | Sk::F16)
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Sk::Bool => "bool",
            Sk::AInt => "AbstractInt",
            Sk::AFloat => "AbstractFloat",
            Sk::I32 => "i32",
            Sk::U32 => "u32",
            Sk::F32 => "f32",
            Sk::F16 => "f16",
        }
    }
}

impl CVal {
    /// The scalar kind of the components (the first leaf's); `None` for a struct.
    pub fn kind(&self) -> Option<Sk> {
        Some(match self {
            CVal::Bool(_) => Sk::Bool,
            CVal::AInt(_) => Sk::AInt,
            CVal::AFloat(_) => Sk::AFloat,
            CVal::I32(_) => Sk::I32,
            CVal::U32(_) => Sk::U32,
            CVal::F32(_) => Sk::F32,
            CVal::F16(_) => Sk::F16,
            CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c) => return c.first()?.kind(),
            CVal::Struct(..) | CVal::Result(_) => return None,
        })
    }

    pub fn is_abstract(&self) -> bool {
        match self {
            CVal::AInt(_) | CVal::AFloat(_) => true,
            CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c) => c.iter().any(CVal::is_abstract),
            CVal::Result(f) => f.iter().any(|(_, v)| v.is_abstract()),
            _ => false,
        }
    }

    /// The scalars the value holds.
    pub fn leaves(&self) -> usize {
        match self {
            CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c) | CVal::Struct(_, c) => c.iter().map(CVal::leaves).sum(),
            CVal::Result(f) => f.iter().map(|(_, v)| v.leaves()).sum(),
            _ => 1,
        }
    }

    pub(crate) fn map(&self, f: &mut impl FnMut(&CVal) -> Eval<CVal>) -> Eval<CVal> {
        Ok(match self {
            CVal::Vec(c) => CVal::Vec(c.iter().map(|x| x.map(f)).collect::<Eval<_>>()?),
            CVal::Mat(c) => CVal::Mat(c.iter().map(|x| x.map(f)).collect::<Eval<_>>()?),
            CVal::Array(c) => CVal::Array(c.iter().map(|x| x.map(f)).collect::<Eval<_>>()?),
            CVal::Result(_) => return Err(Fault::NotConst),
            // Its fields have types of their own.
            CVal::Struct(..) => self.clone(),
            s => f(s)?,
        })
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        Some(match *self {
            CVal::AInt(v) => v as f64,
            CVal::AFloat(v) => v,
            CVal::I32(v) => f64::from(v),
            CVal::U32(v) => f64::from(v),
            CVal::F32(v) | CVal::F16(v) => f64::from(v),
            _ => return None,
        })
    }

    pub(crate) fn as_i128(&self) -> Option<i128> {
        Some(match *self {
            CVal::AInt(v) => i128::from(v),
            CVal::I32(v) => i128::from(v),
            CVal::U32(v) => i128::from(v),
            CVal::Bool(b) => i128::from(b),
            _ => return None,
        })
    }

    pub(crate) fn components(&self) -> &[CVal] {
        match self {
            CVal::Vec(c) => c,
            s => std::slice::from_ref(s),
        }
    }
}

/// `v` rounded to half precision (ties to even), an infinity past its range.
pub(crate) fn round_f16(v: f64) -> f64 {
    // From 65520 on, halfway past the largest value 65504, a value rounds to infinity.
    if v.abs() >= 65520.0 {
        return v * f64::INFINITY;
    }
    // Eleven significant bits, in units no smaller than 2^-24.
    let (_, e) = crate::wgsl_const_fns::frexp_f64(v);
    let unit = 2f64.powi((e - 11).max(-24) as i32);
    (v / unit).round_ties_even() * unit
}

/// The bits of `v` rounded to half precision.
pub(crate) fn half_bits(v: f64) -> u16 {
    let v = round_f16(v);
    let sign = if v.is_sign_negative() { 0x8000 } else { 0 };
    let a = v.abs();
    sign | if !a.is_finite() {
        0x7c00
    } else if a < 2f64.powi(-14) {
        (a * 2f64.powi(24)) as u16
    } else {
        let (f, e) = crate::wgsl_const_fns::frexp_f64(a);
        (((e + 14) as u16) << 10) + (f * 2048.0) as u16 - 1024
    }
}

/// The value of the half-precision `bits`.
pub(crate) fn half_value(bits: u16) -> f64 {
    let (e, m) = (i32::from(bits >> 10 & 31), f64::from(bits & 1023));
    let a = match e {
        0 => m * 2f64.powi(-24),
        31 => if m == 0.0 { f64::INFINITY } else { f64::NAN },
        _ => (1024.0 + m) * 2f64.powi(e - 25),
    };
    if bits & 0x8000 != 0 { -a } else { a }
}

/// A float result of kind `k`; an infinity or a NaN is a shader-creation error.
pub(crate) fn float_of(k: Sk, v: f64) -> Eval<CVal> {
    match k {
        Sk::AFloat if v.is_finite() => Ok(CVal::AFloat(v)),
        Sk::F32 if (v as f32).is_finite() => Ok(CVal::F32(v as f32)),
        Sk::F16 if round_f16(v).is_finite() => Ok(CVal::F16(round_f16(v) as f32)),
        Sk::AFloat | Sk::F32 | Sk::F16 => fail(format!("{} result {v} is not finite", k.name())),
        _ => Err(Fault::NotConst),
    }
}

/// An integer result of kind `k`; out of its range is a shader-creation error.
pub(crate) fn int_of(k: Sk, v: i128) -> Eval<CVal> {
    let r = match k {
        Sk::AInt => i64::try_from(v).ok().map(CVal::AInt),
        Sk::I32 => i32::try_from(v).ok().map(CVal::I32),
        Sk::U32 => u32::try_from(v).ok().map(CVal::U32),
        _ => return Err(Fault::NotConst),
    };
    r.ok_or_else(|| Fault::Error(format!("value {v} does not fit {}", k.name())))
}

/// An arithmetic result: concrete integers wrap modulo 2^32 (WGSL), AbstractInt must fit.
fn int_wrapping(k: Sk, v: i128) -> Eval<CVal> {
    match k {
        Sk::I32 => Ok(CVal::I32(v as i32)),
        Sk::U32 => Ok(CVal::U32(v as u32)),
        _ => int_of(k, v),
    }
}

/// The automatic conversion of a scalar to kind `to` (WGSL §6.1.3): an abstract value to a
/// concrete type, or AbstractInt to AbstractFloat. A value out of the range is an error.
pub(crate) fn convert(v: &CVal, to: Sk) -> Eval<CVal> {
    v.map(&mut |s| match (s, to) {
        (s, to) if s.kind() == Some(to) => Ok(s.clone()),
        (CVal::AInt(x), Sk::AFloat) => Ok(CVal::AFloat(*x as f64)),
        (CVal::AInt(x), Sk::I32 | Sk::U32) => int_of(to, i128::from(*x)),
        (CVal::AInt(x), Sk::F32 | Sk::F16) => float_of(to, *x as f64),
        (CVal::AFloat(x), Sk::F32 | Sk::F16) => float_of(to, *x),
        _ => Err(Fault::NotConst),
    })
}

/// The first and last f32 values inside an i32 or u32, for constant folding
/// and the clamp emitted for runtime conversions.
pub(crate) fn f32_integer_bounds(signed: bool) -> [f32; 2] {
    if signed { [i32::MIN as f32, 2_147_483_520.0] } else { [0.0, 4_294_967_040.0] }
}

/// A float converted to an integer type: rounded toward zero and clamped to the range. An f32
/// clamps to the f32 values inside the range (WGSL: `u32(1e20f)` is 4294967040); an
/// AbstractFloat converts exactly (the CTS builds u32 words from `u32(ldexp(f, 53))`).
fn float_to_int(mut x: f64, to: Sk, from_f32: bool) -> CVal {
    let signed = to == Sk::I32;
    if from_f32 {
        let [lo, hi] = f32_integer_bounds(signed).map(f64::from);
        x = x.clamp(lo, hi);
    }
    // Rust's float-to-integer cast truncates and saturates.
    if signed { CVal::I32(x as i32) } else { CVal::U32(x as u32) }
}

/// The value constructor `T(e)` of a scalar (WGSL §17.1.2): numeric conversion.
fn cast(v: &CVal, to: Sk) -> Eval<CVal> {
    v.map(&mut |s| {
        if s.kind() == Some(to) {
            return Ok(s.clone());
        }
        match to {
            Sk::Bool => Ok(CVal::Bool(match *s {
                CVal::AFloat(x) => x != 0.0,
                CVal::F32(x) | CVal::F16(x) => x != 0.0,
                ref i => i.as_i128().known()? != 0,
            })),
            Sk::I32 | Sk::U32 => match *s {
                CVal::AFloat(x) => Ok(float_to_int(x, to, false)),
                CVal::F32(x) => Ok(float_to_int(f64::from(x), to, true)),
                CVal::F16(x) => Ok(float_to_int(f64::from(x), to, false)),
                CVal::AInt(x) => int_of(to, i128::from(x)),
                // i32 <-> u32 reinterpret the bits.
                CVal::I32(x) => Ok(CVal::U32(x as u32)),
                CVal::U32(x) => Ok(CVal::I32(x as i32)),
                CVal::Bool(b) => int_of(to, i128::from(b)),
                _ => Err(Fault::NotConst),
            },
            Sk::F32 | Sk::F16 | Sk::AFloat => match s {
                CVal::Bool(b) => float_of(to, if *b { 1.0 } else { 0.0 }),
                n => float_of(to, n.as_f64().known()?),
            },
            Sk::AInt => Err(Fault::NotConst),
        }
    })
}

/// The kind both operands convert to: the concrete one, else AbstractFloat over AbstractInt.
fn common_kind(a: Sk, b: Sk) -> Option<Sk> {
    Some(match (a, b) {
        _ if a == b => a,
        (Sk::AInt, Sk::AFloat) | (Sk::AFloat, Sk::AInt) => Sk::AFloat,
        (Sk::AInt | Sk::AFloat, k) | (k, Sk::AInt | Sk::AFloat) => {
            if matches!((a, b), (Sk::AFloat, Sk::I32 | Sk::U32) | (Sk::I32 | Sk::U32, Sk::AFloat)) {
                return None;
            }
            k
        }
        _ => return None,
    })
}

pub(crate) fn unify(vals: &[CVal]) -> Eval<(Vec<CVal>, Sk)> {
    let mut k = vals.first().known()?.kind().known()?;
    for v in &vals[1..] {
        k = common_kind(k, v.kind().known()?).known()?;
    }
    Ok((vals.iter().map(|v| convert(v, k)).collect::<Eval<_>>()?, k))
}

/// Applies a scalar function componentwise over equally shaped vectors (scalars splat).
pub(crate) fn zip_n(args: &[CVal], f: &mut impl FnMut(&[CVal]) -> Eval<CVal>) -> Eval<CVal> {
    let n = args.iter().find_map(|a| if let CVal::Vec(c) = a { Some(c.len()) } else { None });
    let Some(n) = n else { return f(args) };
    if args.iter().any(|a| matches!(a, CVal::Vec(c) if c.len() != n)) {
        return Err(Fault::NotConst);
    }
    let mut lane = Vec::with_capacity(args.len());
    let out = (0..n).map(|i| {
        lane.clear();
        lane.extend(args.iter().map(|a| if let CVal::Vec(c) = a { &c[i] } else { a }).cloned());
        f(&lane)
    }).collect::<Eval<_>>()?;
    Ok(CVal::Vec(out))
}

pub(crate) fn scalar_binary(op: WgslBinOp, a: &CVal, b: &CVal) -> Eval<CVal> {
    use WgslBinOp::*;
    let k = a.kind().known()?;
    if let (CVal::Bool(x), CVal::Bool(y)) = (a, b) {
        return Ok(CVal::Bool(match op {
            And | BitAnd => *x && *y,
            Or | BitOr => *x || *y,
            BitXor | Ne => x != y,
            Eq => x == y,
            _ => return Err(Fault::NotConst),
        }));
    }
    if k.is_float() {
        let (x, y) = (a.as_f64().known()?, b.as_f64().known()?);
        return match op {
            Add => float_of(k, x + y),
            Sub => float_of(k, x - y),
            Mul => float_of(k, x * y),
            Div => float_of(k, x / y),
            Rem => float_of(k, x % y),
            _ => op.compare(x, y).map(CVal::Bool).known(),
        };
    }
    let (x, y) = (a.as_i128().known()?, b.as_i128().known()?);
    let width: i128 = if k == Sk::AInt { 64 } else { 32 };
    match op {
        Add => int_wrapping(k, x + y),
        Sub => int_wrapping(k, x - y),
        Mul => int_wrapping(k, x * y),
        Div | Rem if y == 0 => fail("integer division by zero"),
        Div | Rem if k == Sk::I32 && x == i128::from(i32::MIN) && y == -1 => fail("i32 division overflows (i32 minimum / -1)"),
        Div => int_of(k, x / y),
        Rem => int_of(k, x % y),
        BitAnd | BitOr | BitXor => {
            let r = op.wrapping_i64(x as i64, y as i64).known()?;
            Ok(match k {
                Sk::AInt => CVal::AInt(r),
                Sk::I32 => CVal::I32(r as i32),
                _ => CVal::U32(r as u32),
            })
        }
        // An AbstractInt shifts by any amount: a left shift that drops a bit overflows, a right
        // shift past its width leaves the sign.
        Shl if k == Sk::AInt && x == 0 => Ok(CVal::AInt(0)),
        Shl if k == Sk::AInt && y >= width => fail(format!("{x} << {y} overflows an AbstractInt")),
        Shr if k == Sk::AInt => Ok(CVal::AInt((x >> y.min(width)) as i64)),
        Shl | Shr if !(0..width).contains(&y) => fail(format!("shift by {y} is not below the bit width {width}")),
        // The shift must keep every bit (WGSL: a const shift that overflows is an error).
        Shl => int_of(k, x << y),
        Shr => int_of(k, x >> y),
        _ => op.compare(x, y).map(CVal::Bool).known(),
    }
}

/// `a · b` of two equally long component lists.
pub(crate) fn dot(a: &[CVal], b: &[CVal]) -> Eval<CVal> {
    if a.len() != b.len() {
        return Err(Fault::NotConst);
    }
    let mut acc = scalar_binary(WgslBinOp::Mul, a.first().known()?, b.first().known()?)?;
    for (x, y) in a.iter().zip(b).skip(1) {
        acc = scalar_binary(WgslBinOp::Add, &acc, &scalar_binary(WgslBinOp::Mul, x, y)?)?;
    }
    Ok(acc)
}

pub(crate) fn columns(m: &[CVal]) -> Eval<Vec<&[CVal]>> {
    m.iter().map(|c| if let CVal::Vec(c) = c { Ok(c.as_slice()) } else { Err(Fault::NotConst) }).collect()
}

/// Matrix arithmetic; operand shapes must agree (`matCxR * vecC`, `vecR * matCxR`,
/// `matKxR * matCxK`, equal shapes for `+` / `-`).
fn mat_binary(op: WgslBinOp, a: &CVal, b: &CVal) -> Eval<CVal> {
    use WgslBinOp::*;
    match (op, a, b) {
        (Add | Sub, CVal::Mat(x), CVal::Mat(y)) if x.len() == y.len() => Ok(CVal::Mat(
            x.iter().zip(y).map(|(p, q)| binary(op, p.clone(), q.clone())).collect::<Eval<_>>()?,
        )),
        (Mul, CVal::Mat(m), s) | (Mul, s, CVal::Mat(m)) if !matches!(s, CVal::Vec(_) | CVal::Mat(_)) => {
            Ok(CVal::Mat(m.iter().map(|c| binary(Mul, c.clone(), s.clone())).collect::<Eval<_>>()?))
        }
        (Mul, CVal::Mat(m), CVal::Vec(v)) => {
            // Σ_c m[c] * v[c]
            let cols = columns(m)?;
            if cols.len() != v.len() {
                return Err(Fault::NotConst);
            }
            let rows = cols.first().known()?.len();
            (0..rows)
                .map(|r| dot(&cols.iter().map(|c| c.get(r).cloned().known()).collect::<Eval<Vec<_>>>()?, v))
                .collect::<Eval<Vec<_>>>()
                .map(CVal::Vec)
        }
        (Mul, CVal::Vec(v), CVal::Mat(m)) => Ok(CVal::Vec(columns(m)?.iter().map(|c| dot(v, c)).collect::<Eval<_>>()?)),
        (Mul, CVal::Mat(_), CVal::Mat(y)) if y.iter().all(|c| matches!(c, CVal::Vec(_))) => {
            Ok(CVal::Mat(y.iter().map(|column| mat_binary(Mul, a, column)).collect::<Eval<_>>()?))
        }
        _ => Err(Fault::NotConst),
    }
}

/// `a op b` with WGSL's conversions and vector/scalar broadcasting.
pub fn binary(op: WgslBinOp, a: CVal, b: CVal) -> Eval<CVal> {
    use WgslBinOp::*;
    if matches!(a, CVal::Mat(_)) || matches!(b, CVal::Mat(_)) {
        let args = [a, b];
        let converted = unify(&args);
        let pair = converted.as_ref().map_or(args.as_slice(), |(u, _)| u.as_slice());
        return mat_binary(op, &pair[0], &pair[1]);
    }
    if matches!(op, Shl | Shr) {
        // The shift count is a u32; the shifted value keeps its own kind.
        let b = convert(&b, Sk::U32)?;
        return zip_n(&[a, b], &mut |s| scalar_binary(op, &s[0], &s[1]));
    }
    let (u, _) = unify(&[a, b])?;
    zip_n(&u, &mut |s| scalar_binary(op, &s[0], &s[1]))
}

pub fn unary(op: WgslUnaryOp, v: CVal) -> Eval<CVal> {
    v.map(&mut |s| match (op, s) {
        // Integers wrap.
        (WgslUnaryOp::Neg, CVal::AInt(x)) => Ok(CVal::AInt(x.wrapping_neg())),
        (WgslUnaryOp::Neg, CVal::I32(x)) => Ok(CVal::I32(x.wrapping_neg())),
        (WgslUnaryOp::Neg, CVal::AFloat(x)) => Ok(CVal::AFloat(-x)),
        (WgslUnaryOp::Neg, CVal::F32(x)) => Ok(CVal::F32(-x)),
        (WgslUnaryOp::Neg, CVal::F16(x)) => Ok(CVal::F16(-x)),
        (WgslUnaryOp::Not, CVal::Bool(b)) => Ok(CVal::Bool(!b)),
        (WgslUnaryOp::BitNot, CVal::AInt(x)) => Ok(CVal::AInt(!x)),
        (WgslUnaryOp::BitNot, CVal::I32(x)) => Ok(CVal::I32(!x)),
        (WgslUnaryOp::BitNot, CVal::U32(x)) => Ok(CVal::U32(!x)),
        _ => Err(Fault::NotConst),
    })
}

/// Builds a value of type `ty` from constructor arguments (`vec3<f32>(...)`, `array<u32, 4>(...)`).
fn construct(ty: &WgslType, args: &[CVal]) -> Eval<CVal> {
    match ty {
        WgslType::Scalar(s) if args.is_empty() => cast(&CVal::AInt(0), Sk::of_scalar(*s).known()?),
        WgslType::Vec(n, s) if args.is_empty() => {
            Ok(CVal::Vec(vec![cast(&CVal::AInt(0), Sk::of_scalar(*s).known()?)?; *n as usize]))
        }
        WgslType::Scalar(s) if args.len() == 1 => cast(&args[0], Sk::of_scalar(*s).known()?),
        WgslType::Vec(n, s) => {
            let comps = vector_comps(*n as usize, args).known()?;
            let k = Sk::of_scalar(*s).known()?;
            Ok(CVal::Vec(comps.iter().map(|c| cast(c, k)).collect::<Eval<_>>()?))
        }
        WgslType::Mat(c, r, s) if *s == IrScalar::F32 => matrix(*c as usize, *r as usize, args, Some(Sk::F32)),
        WgslType::Array(et, len) if !args.is_empty() && len.is_none_or(|l| l as usize == args.len()) => {
            Ok(CVal::Array(args.iter().map(|a| convert_to(a, et)).collect::<Eval<_>>()?))
        }
        _ => Err(Fault::NotConst),
    }
}

fn vector_comps(n: usize, args: &[CVal]) -> Option<Vec<CVal>> {
    if let [s] = args {
        if !matches!(s, CVal::Vec(_)) {
            return Some(vec![s.clone(); n]);
        }
    }
    let flat: Vec<CVal> = args.iter().flat_map(CVal::components).cloned().collect();
    (flat.len() == n).then_some(flat)
}

/// `matCxR(...)` from columns or from `c * r` scalars; `k` the element kind (`None`: inferred).
fn matrix(c: usize, r: usize, args: &[CVal], k: Option<Sk>) -> Eval<CVal> {
    let values = if let [CVal::Mat(cols)] = args { cols.as_slice() } else { args };
    let flat: Vec<CVal> = values.iter().flat_map(CVal::components).cloned().collect();
    if flat.len() != c * r {
        return Err(Fault::NotConst);
    }
    let (flat, uk) = unify(&flat)?;
    // Half-precision matrices are lowered as runtime code.
    if uk == Sk::F16 {
        return Err(Fault::NotConst);
    }
    let k = k.unwrap_or(if uk == Sk::AInt { Sk::AFloat } else { uk });
    let columns = flat.chunks(r).map(|col| {
        col.iter().map(|v| cast(v, k)).collect::<Eval<_>>().map(CVal::Vec)
    });
    columns.collect::<Eval<_>>().map(CVal::Mat)
}

/// The automatic conversion of `v` to type `ty` (a typed `const` or an array element): a value
/// out of the type's range is an error, a value of another shape is not converted.
pub fn convert_to(v: &CVal, ty: &WgslType) -> Eval<CVal> {
    match (ty, v) {
        (WgslType::Scalar(s), v) if !matches!(v, CVal::Vec(_) | CVal::Mat(_) | CVal::Array(_) | CVal::Struct(..) | CVal::Result(_)) => {
            convert(v, Sk::of_scalar(*s).known()?)
        }
        (WgslType::Vec(n, s), CVal::Vec(c)) if c.len() == *n as usize => convert(v, Sk::of_scalar(*s).known()?),
        (WgslType::Mat(_, _, IrScalar::F32), CVal::Mat(_)) => convert(v, Sk::F32),
        (WgslType::Array(et, len), CVal::Array(es)) if len.is_none_or(|l| l as usize == es.len()) => {
            Ok(CVal::Array(es.iter().map(|e| convert_to(e, et)).collect::<Eval<_>>()?))
        }
        (WgslType::Struct(i), CVal::Struct(of, _)) if i == of => Ok(v.clone()),
        _ => Err(Fault::NotConst),
    }
}

/// The names and types the evaluated expression may refer to.
pub trait ConstScope {
    /// The value of a constant in scope; `None` for anything else (a runtime value).
    fn ident(&self, name: &str) -> Option<&CVal>;
    fn resolve(&self, ty: &WgslTypeExpr) -> Option<WgslType>;
    /// The module's struct of this index, once laid out.
    fn structure(&self, _index: usize) -> Option<&CheckedWgslStruct> {
        None
    }
    /// A user function of this name shadows a builtin.
    fn user_fn(&self, _name: &str) -> bool {
        false
    }
    /// `name` is a pipeline-overridable constant (its value is the pipeline's).
    fn is_override(&self, _name: &str) -> bool {
        false
    }
}

/// `v` with its abstract components concretised (AbstractInt to i32, AbstractFloat to f32).
pub fn concretize(v: &CVal) -> Eval<CVal> {
    v.map(&mut |s| match *s {
        CVal::AInt(x) => int_of(Sk::I32, i128::from(x)),
        CVal::AFloat(x) => float_of(Sk::F32, x),
        ref c => Ok(c.clone()),
    })
}

/// Element `i` of a vector, matrix or array; a constant index out of its bounds is an error.
fn element<'v>(base: &'v CVal, i: &CVal) -> Eval<&'v CVal> {
    let (CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c)) = base else { return Err(Fault::NotConst) };
    let i = i.as_i128().filter(|_| !matches!(i, CVal::Bool(_))).known()?;
    match usize::try_from(i).ok().and_then(|i| c.get(i)) {
        Some(v) => Ok(v),
        None => fail(format!("index {i} is out of bounds for {} elements", c.len())),
    }
}

/// Evaluates const-expressions; `abstract_seen` records whether an abstract number took part,
/// `const_seen` whether a named constant did, `override_seen` whether an override did.
pub struct ConstEval<'s> {
    scope: &'s dyn ConstScope,
    pub abstract_seen: Cell<bool>,
    pub const_seen: Cell<bool>,
    pub override_seen: Cell<bool>,
    /// The current recursion depth (see [`MAX_CONST_EVAL_DEPTH`]).
    depth: Cell<u32>,
}

impl<'s> ConstEval<'s> {
    pub fn new(scope: &'s dyn ConstScope) -> Self {
        Self {
            scope,
            abstract_seen: Cell::new(false),
            const_seen: Cell::new(false),
            override_seen: Cell::new(false),
            depth: Cell::new(0),
        }
    }

    pub fn eval(&self, e: &WgslExpr) -> Eval<CVal> {
        let depth = self.depth.get();
        if depth >= MAX_CONST_EVAL_DEPTH {
            return fail(format!("const-expression nests deeper than {MAX_CONST_EVAL_DEPTH} levels"));
        }
        self.depth.set(depth + 1);
        let v = self.eval_node(e);
        self.depth.set(depth);
        let v = v?;
        if v.leaves() > MAX_CONST_LEAVES {
            return fail(format!("constant value holds more than {MAX_CONST_LEAVES} scalars"));
        }
        if v.is_abstract() {
            self.abstract_seen.set(true);
        }
        Ok(v)
    }

    fn eval_node(&self, e: &WgslExpr) -> Eval<CVal> {
        Ok(match &e.kind {
            WgslExprKind::BoolLit(b) => CVal::Bool(*b),
            WgslExprKind::AbstractInt(v) => CVal::AInt(*v),
            WgslExprKind::AbstractFloat(v) => CVal::AFloat(*v),
            WgslExprKind::I32Lit(v) => CVal::I32(*v),
            WgslExprKind::U32Lit(v) => CVal::U32(*v),
            WgslExprKind::F32Lit(v) => CVal::F32(*v),
            WgslExprKind::F16Lit(v) => float_of(Sk::F16, f64::from(*v))?,
            WgslExprKind::Ident(_) => self.place(e)?.known()?.clone(),
            WgslExprKind::Unary(op, inner) => unary(*op, self.eval(inner)?)?,
            WgslExprKind::Binary(op, l, r) => match (op, self.eval(l)?) {
                // The left operand decides: the right one is not evaluated.
                (WgslBinOp::And, CVal::Bool(false)) => CVal::Bool(false),
                (WgslBinOp::Or, CVal::Bool(true)) => CVal::Bool(true),
                (op, l) => binary(*op, l, self.eval(r)?)?,
            },
            WgslExprKind::Bitcast { ty, arg } => self.bitcast(ty, arg)?,
            WgslExprKind::TypeCall { ty, args } => {
                let ty = self.scope.resolve(ty).known()?;
                self.construct(&ty, &self.eval_all(args)?)?
            }
            WgslExprKind::Call { callee, args } => {
                if self.scope.user_fn(callee) {
                    return Err(Fault::NotConst);
                }
                let args = self.eval_all(args)?;
                match self.call(callee, &args) {
                    // A struct or an alias has no meaning of its own here.
                    Err(Fault::NotConst) => {
                        let ty = self.scope.resolve(&WgslTypeExpr::Named(callee.clone())).known()?;
                        self.construct(&ty, &args)?
                    }
                    v => v?,
                }
            }
            WgslExprKind::Index(base, idx) => match self.place(e)? {
                // An element of a named constant: only the element is copied.
                Some(v) => v.clone(),
                None => {
                    let b = self.eval(base)?;
                    let i = self.eval(idx)?;
                    element(&b, &i)?.clone()
                }
            },
            WgslExprKind::Field(base, field) => match self.eval(base)? {
                CVal::Struct(of, mut values) => {
                    let fields = &self.scope.structure(of).known()?.fields;
                    values.swap_remove(fields.iter().position(|f| f.name == *field).known()?)
                }
                CVal::Result(fields) => fields.into_iter().find(|(n, _)| *n == field.as_str()).known()?.1,
                CVal::Vec(c) => {
                    // One letter set per swizzle (`.xr` is not a swizzle), each within the vector.
                    let (lanes, count) = crate::wgsl_ast::swizzle_lanes(field).known()?;
                    if count == 1 {
                        c.get(lanes[0] as usize).known()?.clone()
                    } else {
                        let values = lanes[..count as usize].iter()
                            .map(|&i| c.get(i as usize).cloned()).collect::<Option<_>>().known()?;
                        CVal::Vec(values)
                    }
                }
                _ => return Err(Fault::NotConst),
            },
        })
    }

    /// `e` borrowed from a named constant when it names one or indexes into one (`c`,
    /// `c[i][j]`); `None` for another expression.
    fn place(&self, e: &WgslExpr) -> Eval<Option<&'s CVal>> {
        Ok(match &e.kind {
            WgslExprKind::Ident(n) => {
                let v = self.scope.ident(n).known()?;
                self.const_seen.set(true);
                if self.scope.is_override(n) {
                    self.override_seen.set(true);
                }
                Some(v)
            }
            WgslExprKind::Index(base, idx) => match self.place(base)? {
                Some(b) => Some(element(b, &self.eval(idx)?)?),
                None => None,
            },
            _ => None,
        })
    }

    /// Evaluates call arguments, bounding the scalars they hold together.
    fn eval_all(&self, args: &[WgslExpr]) -> Eval<Vec<CVal>> {
        let mut total = 0usize;
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            let v = self.eval(a)?;
            total += v.leaves();
            if total > MAX_CONST_LEAVES {
                return fail(format!("constant value holds more than {MAX_CONST_LEAVES} scalars"));
            }
            out.push(v);
        }
        Ok(out)
    }

    fn bitcast(&self, ty: &WgslTypeExpr, arg: &WgslExpr) -> Eval<CVal> {
        let (lanes, to_k) = match self.scope.resolve(ty).known()? {
            WgslType::Scalar(s) => (1, Sk::of_scalar(s).known()?),
            WgslType::Vec(n, s) => (usize::from(n), Sk::of_scalar(s).known()?),
            _ => return Err(Fault::NotConst),
        };
        let v = self.eval(arg)?;
        // An AbstractInt converts to the integer type it is cast to (out of its range: an
        // error); other abstract values take their lowest-ranked concrete type (i32, f32).
        let v = match (v.kind().known()?, to_k) {
            (Sk::AInt, Sk::U32) => convert(&v, Sk::U32)?,
            (Sk::AInt, _) => convert(&v, Sk::I32)?,
            (Sk::AFloat, _) => convert(&v, Sk::F32)?,
            _ => v,
        };
        if v.kind() == Some(to_k) { return Ok(v); }
        let parts = v.components();
        let halves: Vec<u16> = parts.iter().filter_map(|s| if let CVal::F16(x) = *s { Some(half_bits(x.into())) } else { None }).collect();
        let words: Vec<u32> = if halves.is_empty() {
            parts.iter().map(|s| match *s {
                CVal::I32(x) => Ok(x as u32),
                CVal::U32(x) => Ok(x),
                CVal::F32(x) => Ok(x.to_bits()),
                _ => Err(Fault::NotConst),
            }).collect::<Eval<_>>()?
        } else {
            halves.chunks(2).map(|h| if let [low, high] = *h { Ok(u32::from(low) | u32::from(high) << 16) } else { Err(Fault::NotConst) }).collect::<Eval<_>>()?
        };
        let mut out = Vec::with_capacity(lanes);
        for bits in words {
            match to_k {
                Sk::I32 => out.push(CVal::I32(bits as i32)),
                Sk::U32 => out.push(CVal::U32(bits)),
                Sk::F32 => out.push(float_of(Sk::F32, f32::from_bits(bits).into())?),
                Sk::F16 => for h in [bits as u16, (bits >> 16) as u16] { out.push(float_of(Sk::F16, half_value(h))?); },
                _ => return Err(Fault::NotConst),
            }
        }
        match out.len() {
            n if n != lanes => Err(Fault::NotConst),
            1 => out.pop().known(),
            _ => Ok(CVal::Vec(out)),
        }
    }

    fn construct(&self, ty: &WgslType, args: &[CVal]) -> Eval<CVal> {
        let WgslType::Struct(index) = ty else { return construct(ty, args) };
        let fields = &self.scope.structure(*index).known()?.fields;
        if !args.is_empty() && args.len() != fields.len() {
            return Err(Fault::NotConst);
        }
        let values = fields.iter().enumerate().map(|(i, f)| match args.get(i) {
            Some(v) => convert_to(v, &f.ty),
            None => construct(&f.ty, &[]),
        });
        Ok(CVal::Struct(*index, values.collect::<Eval<_>>()?))
    }

    fn call(&self, callee: &str, args: &[CVal]) -> Eval<CVal> {
        if let Some(ty) = scalar_type(callee).or_else(|| predeclared_alias(callee)) {
            return construct(&ty, args);
        }
        if callee == "array" {
            return Ok(CVal::Array(unify(args)?.0));
        }
        if let Some(n) = vector_width(callee.as_bytes()) {
            if args.is_empty() {
                return Ok(CVal::Vec(vec![CVal::AInt(0); n as usize]));
            }
            let comps = vector_comps(n as usize, args).known()?;
            return Ok(CVal::Vec(unify(&comps)?.0));
        }
        if let Some((c, r)) = matrix_shape(callee.as_bytes()) {
            return matrix(c as usize, r as usize, args, None);
        }
        builtin(callee, args)
    }
}
