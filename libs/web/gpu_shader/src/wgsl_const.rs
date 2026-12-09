#![forbid(unsafe_code)]

//! WGSL const-expression evaluation: AbstractInt (i64) and AbstractFloat (f64) arithmetic
//! with the spec's automatic conversions, vectors, matrices, arrays, the `frexp` / `modf`
//! result structs, and the `@const` builtins.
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
use crate::wgsl_check::WgslType;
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
    /// Vector components, all of one scalar kind.
    Vec(Vec<CVal>),
    /// Matrix columns, each a `Vec`.
    Mat(Vec<CVal>),
    Array(Vec<CVal>),
    /// A builtin's result struct (`frexp`, `modf`), by field name.
    Struct(Vec<(&'static str, CVal)>),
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
}

impl Sk {
    fn of_scalar(s: IrScalar) -> Option<Sk> {
        Some(match s {
            IrScalar::Bool => Sk::Bool,
            IrScalar::I32 => Sk::I32,
            IrScalar::U32 => Sk::U32,
            IrScalar::F32 => Sk::F32,
            _ => return None,
        })
    }
    pub(crate) fn is_float(self) -> bool {
        matches!(self, Sk::AFloat | Sk::F32)
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Sk::Bool => "bool",
            Sk::AInt => "AbstractInt",
            Sk::AFloat => "AbstractFloat",
            Sk::I32 => "i32",
            Sk::U32 => "u32",
            Sk::F32 => "f32",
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
            CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c) => return c.first()?.kind(),
            CVal::Struct(_) => return None,
        })
    }

    pub fn is_abstract(&self) -> bool {
        match self {
            CVal::AInt(_) | CVal::AFloat(_) => true,
            CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c) => c.iter().any(CVal::is_abstract),
            CVal::Struct(f) => f.iter().any(|(_, v)| v.is_abstract()),
            _ => false,
        }
    }

    /// The scalars the value holds.
    pub fn leaves(&self) -> usize {
        match self {
            CVal::Vec(c) | CVal::Mat(c) | CVal::Array(c) => c.iter().map(CVal::leaves).sum(),
            CVal::Struct(f) => f.iter().map(|(_, v)| v.leaves()).sum(),
            _ => 1,
        }
    }

    pub(crate) fn map(&self, f: &mut impl FnMut(&CVal) -> Eval<CVal>) -> Eval<CVal> {
        Ok(match self {
            CVal::Vec(c) => CVal::Vec(c.iter().map(|x| x.map(f)).collect::<Eval<_>>()?),
            CVal::Mat(c) => CVal::Mat(c.iter().map(|x| x.map(f)).collect::<Eval<_>>()?),
            CVal::Array(c) => CVal::Array(c.iter().map(|x| x.map(f)).collect::<Eval<_>>()?),
            CVal::Struct(_) => return Err(Fault::NotConst),
            s => f(s)?,
        })
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        Some(match *self {
            CVal::AInt(v) => v as f64,
            CVal::AFloat(v) => v,
            CVal::I32(v) => f64::from(v),
            CVal::U32(v) => f64::from(v),
            CVal::F32(v) => f64::from(v),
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

    pub(crate) fn components(&self) -> Vec<CVal> {
        match self {
            CVal::Vec(c) => c.clone(),
            s => vec![s.clone()],
        }
    }
}

/// A float result of kind `k`; an infinity or a NaN is a shader-creation error.
pub(crate) fn float_of(k: Sk, v: f64) -> Eval<CVal> {
    match k {
        Sk::AFloat if v.is_finite() => Ok(CVal::AFloat(v)),
        Sk::F32 if (v as f32).is_finite() => Ok(CVal::F32(v as f32)),
        Sk::AFloat | Sk::F32 => fail(format!("{} result {v} is not finite", k.name())),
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
        (CVal::AInt(x), Sk::F32) => float_of(Sk::F32, *x as f64),
        (CVal::AFloat(x), Sk::F32) => float_of(Sk::F32, *x),
        _ => Err(Fault::NotConst),
    })
}

/// A float converted to an integer type: rounded toward zero and clamped to the range. An f32
/// clamps to the f32 values inside the range (WGSL: `u32(1e20f)` is 4294967040); an
/// AbstractFloat converts exactly (the CTS builds u32 words from `u32(ldexp(f, 53))`).
fn float_to_int(x: f64, to: Sk, from_f32: bool) -> CVal {
    let (lo, hi) = match (to, from_f32) {
        (Sk::I32, true) => (-2_147_483_648.0, 2_147_483_520.0),
        (Sk::I32, false) => (-2_147_483_648.0, 2_147_483_647.0),
        (_, true) => (0.0, 4_294_967_040.0),
        (_, false) => (0.0, 4_294_967_295.0),
    };
    let t = x.trunc().clamp(lo, hi);
    if to == Sk::I32 { CVal::I32(t as i32) } else { CVal::U32(t as u32) }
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
                CVal::F32(x) => x != 0.0,
                ref i => i.as_i128().known()? != 0,
            })),
            Sk::I32 | Sk::U32 => match *s {
                CVal::AFloat(x) => Ok(float_to_int(x, to, false)),
                CVal::F32(x) => Ok(float_to_int(f64::from(x), to, true)),
                CVal::AInt(x) => int_of(to, i128::from(x)),
                // i32 <-> u32 reinterpret the bits.
                CVal::I32(x) => Ok(CVal::U32(x as u32)),
                CVal::U32(x) => Ok(CVal::I32(x as i32)),
                CVal::Bool(b) => int_of(to, i128::from(b)),
                _ => Err(Fault::NotConst),
            },
            Sk::F32 | Sk::AFloat => match s {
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

fn splat(v: CVal, n: usize) -> CVal {
    match v {
        CVal::Vec(_) => v,
        s => CVal::Vec(vec![s; n]),
    }
}

/// Applies a scalar function componentwise over equally shaped vectors (scalars splat).
pub(crate) fn zip_n(args: &[CVal], f: &mut impl FnMut(&[CVal]) -> Eval<CVal>) -> Eval<CVal> {
    let n = args.iter().filter_map(|a| if let CVal::Vec(c) = a { Some(c.len()) } else { None }).max();
    let Some(n) = n else { return f(args) };
    let lanes: Vec<Vec<CVal>> = args.iter().map(|a| splat(a.clone(), n).components()).collect();
    if lanes.iter().any(|l| l.len() != n) {
        return Err(Fault::NotConst);
    }
    let out: Eval<Vec<CVal>> = (0..n).map(|i| f(&lanes.iter().map(|l| l[i].clone()).collect::<Vec<_>>())).collect();
    Ok(CVal::Vec(out?))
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
            Lt => Ok(CVal::Bool(x < y)),
            Le => Ok(CVal::Bool(x <= y)),
            Gt => Ok(CVal::Bool(x > y)),
            Ge => Ok(CVal::Bool(x >= y)),
            Eq => Ok(CVal::Bool(x == y)),
            Ne => Ok(CVal::Bool(x != y)),
            _ => Err(Fault::NotConst),
        };
    }
    let (x, y) = (a.as_i128().known()?, b.as_i128().known()?);
    let bits = |v: i128| v as i64 as u64;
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
            let r = match op { BitAnd => bits(x) & bits(y), BitOr => bits(x) | bits(y), _ => bits(x) ^ bits(y) };
            Ok(match k {
                Sk::AInt => CVal::AInt(r as i64),
                Sk::I32 => CVal::I32(r as u32 as i32),
                _ => CVal::U32(r as u32),
            })
        }
        Shl | Shr if !(0..width).contains(&y) => fail(format!("shift by {y} is not below the bit width {width}")),
        // The shift must keep every bit (WGSL: a const shift that overflows is an error).
        Shl => int_of(k, x << y),
        Shr => int_of(k, x >> y),
        Lt => Ok(CVal::Bool(x < y)),
        Le => Ok(CVal::Bool(x <= y)),
        Gt => Ok(CVal::Bool(x > y)),
        Ge => Ok(CVal::Bool(x >= y)),
        Eq => Ok(CVal::Bool(x == y)),
        Ne => Ok(CVal::Bool(x != y)),
        _ => Err(Fault::NotConst),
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

fn columns(m: &[CVal]) -> Eval<Vec<Vec<CVal>>> {
    m.iter().map(|c| if let CVal::Vec(c) = c { Ok(c.clone()) } else { Err(Fault::NotConst) }).collect()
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
        (Mul, CVal::Mat(x), CVal::Mat(y)) => {
            let lhs = CVal::Mat(x.clone());
            Ok(CVal::Mat(columns(y)?.into_iter().map(|c| mat_binary(Mul, &lhs, &CVal::Vec(c))).collect::<Eval<_>>()?))
        }
        _ => Err(Fault::NotConst),
    }
}

/// `a op b` with WGSL's conversions and vector/scalar broadcasting.
pub fn binary(op: WgslBinOp, a: CVal, b: CVal) -> Eval<CVal> {
    use WgslBinOp::*;
    if matches!(a, CVal::Mat(_)) || matches!(b, CVal::Mat(_)) {
        let (ua, ub) = match unify(&[a.clone(), b.clone()]) {
            Ok((u, _)) => (u[0].clone(), u[1].clone()),
            Err(_) => (a, b),
        };
        return mat_binary(op, &ua, &ub);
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
        (WgslUnaryOp::Neg, CVal::AInt(x)) => x.checked_neg().map(CVal::AInt).ok_or_else(|| Fault::Error(format!("-({x}) overflows AbstractInt"))),
        // Concrete integers wrap.
        (WgslUnaryOp::Neg, CVal::I32(x)) => Ok(CVal::I32(x.wrapping_neg())),
        (WgslUnaryOp::Neg, CVal::AFloat(x)) => Ok(CVal::AFloat(-x)),
        (WgslUnaryOp::Neg, CVal::F32(x)) => Ok(CVal::F32(-x)),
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
    let flat: Vec<CVal> = args.iter().flat_map(CVal::components).collect();
    (flat.len() == n).then_some(flat)
}

/// `matCxR(...)` from columns or from `c * r` scalars; `k` the element kind (`None`: inferred).
fn matrix(c: usize, r: usize, args: &[CVal], k: Option<Sk>) -> Eval<CVal> {
    let flat: Vec<CVal> = match args {
        [CVal::Mat(cols)] => cols.iter().flat_map(CVal::components).collect(),
        _ => args.iter().flat_map(CVal::components).collect(),
    };
    if flat.len() != c * r {
        return Err(Fault::NotConst);
    }
    let (flat, uk) = unify(&flat)?;
    let k = k.unwrap_or(if uk == Sk::AInt { Sk::AFloat } else { uk });
    let flat: Vec<CVal> = flat.iter().map(|v| cast(v, k)).collect::<Eval<_>>()?;
    Ok(CVal::Mat(flat.chunks(r).map(|col| CVal::Vec(col.to_vec())).collect()))
}

/// The automatic conversion of `v` to type `ty` (a typed `const` or an array element): a value
/// out of the type's range is an error, a value of another shape is not converted.
pub fn convert_to(v: &CVal, ty: &WgslType) -> Eval<CVal> {
    match (ty, v) {
        (WgslType::Scalar(s), v) if !matches!(v, CVal::Vec(_) | CVal::Mat(_) | CVal::Array(_) | CVal::Struct(_)) => {
            convert(v, Sk::of_scalar(*s).known()?)
        }
        (WgslType::Vec(n, s), CVal::Vec(c)) if c.len() == *n as usize => convert(v, Sk::of_scalar(*s).known()?),
        (WgslType::Mat(_, _, IrScalar::F32), CVal::Mat(_)) => convert(v, Sk::F32),
        (WgslType::Array(et, len), CVal::Array(es)) if len.is_none_or(|l| l as usize == es.len()) => {
            Ok(CVal::Array(es.iter().map(|e| convert_to(e, et)).collect::<Eval<_>>()?))
        }
        _ => Err(Fault::NotConst),
    }
}

/// The names and types the evaluated expression may refer to.
pub trait ConstScope {
    /// The value of a constant in scope; `None` for anything else (a runtime value).
    fn ident(&self, name: &str) -> Option<&CVal>;
    fn resolve(&self, ty: &WgslTypeExpr) -> Option<WgslType>;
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

/// The component index of swizzle letter `ch` and its set (`xyzw` 0, `rgba` 1).
fn swizzle_lane(ch: u8) -> Option<(usize, u8)> {
    Some(match ch {
        b'x' => (0, 0), b'y' => (1, 0), b'z' => (2, 0), b'w' => (3, 0),
        b'r' => (0, 1), b'g' => (1, 1), b'b' => (2, 1), b'a' => (3, 1),
        _ => return None,
    })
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
            WgslExprKind::F16Lit(_) => return Err(Fault::NotConst),
            WgslExprKind::Ident(_) => self.place(e)?.known()?.clone(),
            WgslExprKind::Unary(op, inner) => unary(*op, self.eval(inner)?)?,
            WgslExprKind::Binary(op, l, r) => binary(*op, self.eval(l)?, self.eval(r)?)?,
            WgslExprKind::Bitcast { ty, arg } => self.bitcast(ty, arg)?,
            WgslExprKind::TypeCall { ty, args } => {
                let ty = self.scope.resolve(ty).known()?;
                // A zero-value constructor (`T()`) is left to the runtime lowering.
                if args.is_empty() {
                    return Err(Fault::NotConst);
                }
                construct(&ty, &self.eval_all(args)?)?
            }
            WgslExprKind::Call { callee, args } => {
                if self.scope.user_fn(callee) {
                    return Err(Fault::NotConst);
                }
                let args = self.eval_all(args)?;
                self.call(callee, &args)?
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
                CVal::Struct(fields) => fields.into_iter().find(|(n, _)| *n == field.as_str()).known()?.1,
                CVal::Vec(c) => {
                    // One letter set per swizzle (`.xr` is not a swizzle), each within the vector.
                    let lanes: Vec<(usize, u8)> = field.bytes().map(swizzle_lane).collect::<Option<_>>().known()?;
                    if lanes.iter().any(|l| l.1 != lanes[0].1) {
                        return Err(Fault::NotConst);
                    }
                    let l: Vec<CVal> = lanes.iter().map(|(i, _)| c.get(*i).cloned()).collect::<Option<_>>().known()?;
                    match l.len() {
                        1 => l[0].clone(),
                        2..=4 => CVal::Vec(l),
                        _ => return Err(Fault::NotConst),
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
        let to_k = match self.scope.resolve(ty).known()? {
            WgslType::Scalar(s) | WgslType::Vec(_, s) => Sk::of_scalar(s).known()?,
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
        v.map(&mut |s| {
            let bits = match *s {
                CVal::I32(x) => x as u32,
                CVal::U32(x) => x,
                CVal::F32(x) => x.to_bits(),
                _ => return Err(Fault::NotConst),
            };
            match to_k {
                Sk::I32 => Ok(CVal::I32(bits as i32)),
                Sk::U32 => Ok(CVal::U32(bits)),
                Sk::F32 => float_of(Sk::F32, f64::from(f32::from_bits(bits))),
                _ => Err(Fault::NotConst),
            }
        })
    }

    fn call(&self, callee: &str, args: &[CVal]) -> Eval<CVal> {
        let ty = |s: IrScalar| WgslType::Scalar(s);
        match callee {
            "bool" => return construct(&ty(IrScalar::Bool), args),
            "i32" => return construct(&ty(IrScalar::I32), args),
            "u32" => return construct(&ty(IrScalar::U32), args),
            "f32" => return construct(&ty(IrScalar::F32), args),
            "array" => {
                let (elems, _) = unify(args)?;
                return Ok(CVal::Array(elems));
            }
            _ => {}
        }
        let b = callee.as_bytes();
        if callee.starts_with("vec") && (4..=5).contains(&b.len()) && (b'2'..=b'4').contains(&b[3]) {
            let n = (b[3] - b'0') as usize;
            let k = match b.get(4) {
                None => None,
                Some(b'f') => Some(Sk::F32),
                Some(b'i') => Some(Sk::I32),
                Some(b'u') => Some(Sk::U32),
                _ => return Err(Fault::NotConst),
            };
            let comps = vector_comps(n, args).known()?;
            return Ok(CVal::Vec(match k {
                Some(k) => comps.iter().map(|c| cast(c, k)).collect::<Eval<_>>()?,
                None => unify(&comps)?.0,
            }));
        }
        if callee.starts_with("mat") && (6..=7).contains(&b.len()) && b[4] == b'x' {
            let (c, r) = (b[3].wrapping_sub(b'0') as usize, b[5].wrapping_sub(b'0') as usize);
            if !(2..=4).contains(&c) || !(2..=4).contains(&r) {
                return Err(Fault::NotConst);
            }
            return match b.get(6) {
                None => matrix(c, r, args, None),
                Some(b'f') => matrix(c, r, args, Some(Sk::F32)),
                _ => Err(Fault::NotConst),
            };
        }
        builtin(callee, args)
    }
}
