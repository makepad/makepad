//! Numeric evaluation: an expression becomes a flat list of operations, each shared subexpression once ([`NumProg`]), and
//! that list runs over doubles, complex numbers, enclosures or dual numbers (forward derivatives). `exec` lowers the same
//! list to compiled kernels.

use crate::error::{MathsError, Result};
use crate::expr::arith::{powi, real_pow};
use crate::expr::value::{Expr, SymId};
use crate::num::{Cx, Interval};
use std::collections::HashMap;

/// Functions of one argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum F1 {
    Neg,
    Sqrt,
    /// The real cube root, of negative numbers too.
    Cbrt,
    Exp,
    Ln,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Abs,
    Floor,
    Ceil,
    Round,
    Sign,
    Re,
    Im,
    Arg,
    Conj,
    /// 1 where the argument is 0, else 0.
    Not,
}

/// Functions of two arguments. Comparisons give 1 or 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum F2 {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Atan2,
    Hypot,
    Min,
    Max,
    /// `a - b floor(a / b)`.
    Mod,
    Lt,
    Le,
    Eq,
    And,
    Or,
}

/// A numeric function another module supplies (the hook of `stdlib`): it is evaluated, not compiled into kernels.
pub struct NumericFn {
    pub name: &'static str,
    pub arity: usize,
    pub real: fn(&[f64]) -> f64,
    pub complex: Option<fn(&[Cx]) -> Cx>,
    /// An enclosure of the values over the argument boxes; `None` where there is none.
    pub interval: Option<fn(&[Interval]) -> Option<Interval>>,
}

#[derive(Clone)]
pub enum NumOp {
    Const { value: f64, bounds: Interval },
    /// The imaginary unit.
    ImaginaryUnit,
    /// Argument `i`: the variables, then the parameters.
    Input(u32),
    F1(F1, u32),
    F2(F2, u32, u32),
    PowInt(u32, i32),
    /// `c != 0 ? a : b`.
    Select(u32, u32, u32),
    External(&'static NumericFn, Vec<u32>),
    /// A Splash function no formula stands for ([`crate::splash`]), called for each value.
    Closure(SplashFn, Vec<u32>),
}

/// A Splash function by its number, or one element of the list it gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplashFn {
    pub id: i64,
    pub part: Option<u32>,
}

impl SplashFn {
    /// `closure(id)(args, ...)`, `closure(id, part)(args, ...)`: the function and its arguments.
    fn of(e: &Expr) -> Option<(SplashFn, &[Expr])> {
        let Expr::Call(head, args) = e else { return None };
        let params = head.args_of("Closure")?;
        Some((SplashFn::from_params(params)?, args))
    }

    pub(crate) fn from_params(params: &[Expr]) -> Option<SplashFn> {
        Some(SplashFn { id: params.first()?.as_i64()?, part: params.get(1).and_then(Expr::as_i64).and_then(|n| u32::try_from(n).ok()) })
    }
}

/// A numeric function of its inputs: operations in order, each naming earlier ones; the outputs name results.
#[derive(Clone)]
pub struct NumProg {
    pub ops: Vec<NumOp>,
    pub outputs: Vec<u32>,
    pub inputs: usize,
}

/// The numbers a [`NumProg`] runs over.
pub trait Field: Copy {
    fn constant(value: f64, bounds: Interval) -> Self;
    /// `None` outside the complex numbers.
    fn imaginary_unit() -> Option<Self>;
    fn undefined() -> Self;
    fn f1(f: F1, a: Self) -> Self;
    fn f2(f: F2, a: Self, b: Self) -> Self;
    fn pow_int(a: Self, n: i32) -> Self;
    fn select(c: Self, a: Self, b: Self) -> Self;
    fn external(f: &NumericFn, args: &[Self]) -> Self;
    fn closure(f: SplashFn, args: &[Self]) -> Self;
}

fn truth(b: bool) -> f64 {
    if b { 1.0 } else { 0.0 }
}

impl Field for f64 {
    fn constant(value: f64, _: Interval) -> f64 {
        value
    }
    fn imaginary_unit() -> Option<f64> {
        None
    }
    fn undefined() -> f64 {
        f64::NAN
    }
    fn f1(f: F1, a: f64) -> f64 {
        match f {
            F1::Neg => -a,
            F1::Sqrt => a.sqrt(),
            F1::Cbrt => a.cbrt(),
            F1::Exp => a.exp(),
            F1::Ln => a.ln(),
            F1::Sin => a.sin(),
            F1::Cos => a.cos(),
            F1::Tan => a.tan(),
            F1::Asin => a.asin(),
            F1::Acos => a.acos(),
            F1::Atan => a.atan(),
            F1::Sinh => a.sinh(),
            F1::Cosh => a.cosh(),
            F1::Tanh => a.tanh(),
            F1::Abs => a.abs(),
            F1::Floor => a.floor(),
            F1::Ceil => a.ceil(),
            F1::Round => a.round_ties_even(),
            F1::Sign => {
                if a == 0.0 || a.is_nan() { a } else { a.signum() }
            }
            F1::Re | F1::Conj => a,
            F1::Im => 0.0,
            F1::Arg => 0f64.atan2(a),
            F1::Not => truth(a == 0.0),
        }
    }
    fn f2(f: F2, a: f64, b: f64) -> f64 {
        match f {
            F2::Add => a + b,
            F2::Sub => a - b,
            F2::Mul => a * b,
            F2::Div => a / b,
            F2::Pow => real_pow(a, b),
            F2::Atan2 => a.atan2(b),
            F2::Hypot => a.hypot(b),
            F2::Min => if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) },
            F2::Max => if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) },
            F2::Mod => a - b * (a / b).floor(),
            // An undefined side leaves the comparison undefined, as it would leave a sum.
            F2::Lt | F2::Le | F2::Eq if a.is_nan() || b.is_nan() => f64::NAN,
            F2::Lt => truth(a < b),
            F2::Le => truth(a <= b),
            F2::Eq => truth(a == b),
            F2::And => truth(a != 0.0 && b != 0.0),
            F2::Or => truth(a != 0.0 || b != 0.0),
        }
    }
    fn pow_int(a: f64, n: i32) -> f64 {
        powi(a, n)
    }
    fn select(c: f64, a: f64, b: f64) -> f64 {
        if c.is_nan() { c } else if c != 0.0 { a } else { b }
    }
    fn external(f: &NumericFn, args: &[f64]) -> f64 {
        (f.real)(args)
    }
    fn closure(f: SplashFn, args: &[f64]) -> f64 {
        let z = Cx::closure(f, &args.iter().map(|x| Cx::real(*x)).collect::<Vec<_>>());
        if z.im == 0.0 { z.re } else { f64::NAN }
    }
}

impl Field for Cx {
    fn constant(value: f64, _: Interval) -> Cx {
        Cx::real(value)
    }
    fn imaginary_unit() -> Option<Cx> {
        Some(Cx::I)
    }
    fn undefined() -> Cx {
        Cx::real(f64::NAN)
    }
    fn f1(f: F1, a: Cx) -> Cx {
        let one = Cx::real(1.0);
        match f {
            F1::Neg => -a,
            F1::Sqrt => a.sqrt(),
            F1::Cbrt => if a.im == 0.0 { Cx::real(a.re.cbrt()) } else { Self::undefined() },
            F1::Exp => a.exp(),
            F1::Ln => a.ln(),
            F1::Sin => a.sin(),
            F1::Cos => a.cos(),
            F1::Tan => a.sin() / a.cos(),
            // The principal branches, by their logarithms.
            F1::Asin => -Cx::I * (Cx::I * a + (one - a * a).sqrt()).ln(),
            F1::Acos => Cx::real(std::f64::consts::FRAC_PI_2) - Self::f1(F1::Asin, a),
            F1::Atan => Cx::new(0.0, 0.5) * ((one - Cx::I * a).ln() - (one + Cx::I * a).ln()),
            F1::Sinh => -Cx::I * (Cx::I * a).sin(),
            F1::Cosh => (Cx::I * a).cos(),
            F1::Tanh => Self::f1(F1::Sinh, a) / Self::f1(F1::Cosh, a),
            F1::Abs => Cx::real(a.abs()),
            F1::Re => Cx::real(a.re),
            F1::Im => Cx::real(a.im),
            F1::Arg => Cx::real(a.arg()),
            F1::Conj => a.conj(),
            F1::Sign => if a.abs() == 0.0 { a } else { a.scale(1.0 / a.abs()) },
            F1::Floor | F1::Ceil | F1::Round => Cx::new(f64::f1(f, a.re), f64::f1(f, a.im)),
            F1::Not => Cx::real(truth(a == Cx::default())),
        }
    }
    fn f2(f: F2, a: Cx, b: Cx) -> Cx {
        match f {
            F2::Add => a + b,
            F2::Sub => a - b,
            F2::Mul => a * b,
            F2::Div => a / b,
            F2::Pow => if b.im == 0.0 && b.re.fract() == 0.0 && b.re.abs() <= 64.0 { a.powi(b.re as i32) } else { a.powc(b) },
            F2::Eq => Cx::real(truth(a == b)),
            _ if a.im == 0.0 && b.im == 0.0 => Cx::real(f64::f2(f, a.re, b.re)),
            // No order on the complex numbers.
            _ => Self::undefined(),
        }
    }
    fn pow_int(a: Cx, n: i32) -> Cx {
        a.powi(n)
    }
    fn select(c: Cx, a: Cx, b: Cx) -> Cx {
        if c.re.is_nan() { c } else if c != Cx::default() { a } else { b }
    }
    fn external(f: &NumericFn, args: &[Cx]) -> Cx {
        match f.complex {
            Some(g) => g(args),
            None if args.iter().all(|a| a.im == 0.0) => Cx::real((f.real)(&args.iter().map(|a| a.re).collect::<Vec<_>>())),
            None => Self::undefined(),
        }
    }
    fn closure(f: SplashFn, args: &[Cx]) -> Cx {
        let args: Vec<Expr> = args.iter().map(|z| Expr::complex(*z)).collect();
        crate::splash::sample(f, &args).unwrap_or_else(Self::undefined)
    }
}

/// An enclosure of every value over the inputs' boxes, or `None` where some input in them has no value: a division by an
/// interval holding 0, a logarithm reaching 0.
impl Field for Option<Interval> {
    fn constant(_: f64, bounds: Interval) -> Self {
        Some(bounds)
    }
    fn imaginary_unit() -> Option<Self> {
        None
    }
    fn undefined() -> Self {
        None
    }
    fn f1(f: F1, a: Self) -> Self {
        let a = a?;
        let point = Interval::point;
        Some(match f {
            F1::Neg => -a,
            F1::Sqrt => (a.lo() >= 0.0).then(|| a.sqrt().ok())??,
            F1::Cbrt => {
                // Stepped outwards until the cubes enclose the argument.
                let (mut lo, mut hi) = (a.lo().cbrt(), a.hi().cbrt());
                while lo.is_finite() && point(lo).powi(3).hi() > a.lo() {
                    lo = lo.next_down();
                }
                while hi.is_finite() && point(hi).powi(3).lo() < a.hi() {
                    hi = hi.next_up();
                }
                Interval::new(lo, hi)?
            }
            F1::Exp => a.exp(),
            F1::Ln => (a.lo() > 0.0).then(|| a.ln().ok())??,
            F1::Sin => a.sin(),
            F1::Cos => a.cos(),
            F1::Tan => a.tan().ok()?,
            F1::Atan => a.atan(),
            // asin x = atan(x / sqrt(1 - x^2)) inside (-1, 1).
            F1::Asin | F1::Acos => {
                let inside = Self::f1(F1::Sqrt, Some(point(1.0) - a.powi(2)))?;
                let asin = a.div(inside).ok()?.atan();
                if f == F1::Asin { asin } else { Interval::pi() * point(0.5) - asin }
            }
            F1::Sinh => (a.exp() - (-a).exp()) * point(0.5),
            F1::Cosh => (a.exp() + (-a).exp()) * point(0.5),
            F1::Tanh => Self::f1(F1::Sinh, Some(a))?.div(Self::f1(F1::Cosh, Some(a))?).ok()?,
            F1::Abs => a.abs(),
            F1::Floor => a.floor(),
            F1::Ceil => a.ceil(),
            F1::Round => Interval::new(a.lo().round_ties_even(), a.hi().round_ties_even())?,
            F1::Sign => Interval::new(f64::f1(f, a.lo()), f64::f1(f, a.hi()))?,
            F1::Re | F1::Conj => a,
            F1::Im => point(0.0),
            F1::Arg => if a.lo() >= 0.0 { point(0.0) } else { point(0.0).hull(Interval::pi()) },
            F1::Not => if a == point(0.0) { point(1.0) } else if a.contains(0.0) { point(0.0).hull(point(1.0)) } else { point(0.0) },
        })
    }
    fn f2(f: F2, a: Self, b: Self) -> Self {
        let (a, b) = (a?, b?);
        let either = Interval::point(0.0).hull(Interval::point(1.0));
        let known = |yes: bool, no: bool| if yes { Interval::point(1.0) } else if no { Interval::point(0.0) } else { either };
        Some(match f {
            F2::Add => a + b,
            F2::Sub => a - b,
            F2::Mul => a * b,
            F2::Div => a.div(b).ok()?,
            F2::Pow => {
                let integer = b.lo() == b.hi() && b.lo().fract() == 0.0;
                if integer && b.lo() < 0.0 && a.contains(0.0) || !integer && a.lo() < 0.0 {
                    return None;
                }
                a.pow(b).ok()?
            }
            F2::Hypot => (a.powi(2) + b.powi(2)).sqrt().ok()?,
            F2::Atan2 if b.lo() > 0.0 => a.div(b).ok()?.atan(),
            F2::Atan2 => return None,
            F2::Min => a.min(b),
            F2::Max => a.max(b),
            F2::Mod => a - b * a.div(b).ok()?.floor(),
            F2::Lt => known(a.hi() < b.lo(), a.lo() >= b.hi()),
            F2::Le => known(a.hi() <= b.lo(), a.lo() > b.hi()),
            F2::Eq => known(a == b && a.lo() == a.hi(), a.is_disjoint(&b)),
            F2::And => a.min(b),
            F2::Or => a.max(b),
        })
    }
    fn pow_int(a: Self, n: i32) -> Self {
        a.filter(|a| n >= 0 || !a.contains(0.0)).map(|a| a.powi(n))
    }
    fn select(c: Self, a: Self, b: Self) -> Self {
        let c = c?;
        if !c.contains(0.0) {
            a
        } else if c == Interval::point(0.0) {
            b
        } else {
            Some(a?.hull(b?))
        }
    }
    fn external(f: &NumericFn, args: &[Self]) -> Self {
        (f.interval?)(&args.iter().copied().collect::<Option<Vec<_>>>()?)
    }
    fn closure(_: SplashFn, _: &[Self]) -> Self {
        None
    }
}

/// A value and its derivative along one direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dual {
    pub value: f64,
    pub slope: f64,
}

impl Dual {
    pub fn new(value: f64, slope: f64) -> Self {
        Dual { value, slope }
    }

    /// Central differences: a function from outside has no known derivative.
    fn by_differences(f: impl Fn(&[f64]) -> f64, args: &[Dual]) -> Dual {
        let at: Vec<f64> = args.iter().map(|a| a.value).collect();
        let slope = args.iter().enumerate().filter(|(_, a)| a.slope != 0.0).map(|(i, a)| {
            let h = 6e-6 * at[i].abs().max(1.0);
            let shifted = |by: f64| {
                let mut p = at.clone();
                p[i] += by;
                f(&p)
            };
            (shifted(h) - shifted(-h)) / (2.0 * h) * a.slope
        });
        Dual::new(f(&at), slope.sum())
    }
}

impl Field for Dual {
    fn constant(value: f64, _: Interval) -> Dual {
        Dual::new(value, 0.0)
    }
    fn imaginary_unit() -> Option<Dual> {
        None
    }
    fn undefined() -> Dual {
        Dual::new(f64::NAN, f64::NAN)
    }
    fn f1(f: F1, a: Dual) -> Dual {
        let x = a.value;
        let y = f64::f1(f, x);
        let slope = match f {
            F1::Neg => -1.0,
            F1::Sqrt => 0.5 / y,
            F1::Cbrt => 1.0 / (3.0 * y * y),
            F1::Exp => y,
            F1::Ln => 1.0 / x,
            F1::Sin => x.cos(),
            F1::Cos => -x.sin(),
            F1::Tan => 1.0 + y * y,
            F1::Asin => 1.0 / (1.0 - x * x).sqrt(),
            F1::Acos => -1.0 / (1.0 - x * x).sqrt(),
            F1::Atan => 1.0 / (1.0 + x * x),
            F1::Sinh => x.cosh(),
            F1::Cosh => x.sinh(),
            F1::Tanh => 1.0 - y * y,
            F1::Abs => x.signum(),
            F1::Re | F1::Conj => 1.0,
            F1::Floor | F1::Ceil | F1::Round | F1::Sign | F1::Im | F1::Arg | F1::Not => 0.0,
        };
        // A constant's slope stays 0 where the derivative is infinite.
        Dual::new(y, if a.slope == 0.0 { 0.0 } else { slope * a.slope })
    }
    fn f2(f: F2, a: Dual, b: Dual) -> Dual {
        let y = f64::f2(f, a.value, b.value);
        let slope = match f {
            F2::Add => a.slope + b.slope,
            F2::Sub => a.slope - b.slope,
            F2::Mul => a.slope * b.value + a.value * b.slope,
            F2::Div => (a.slope - y * b.slope) / b.value,
            F2::Pow => {
                let by_base = if a.slope == 0.0 { 0.0 } else { b.value * real_pow(a.value, b.value - 1.0) * a.slope };
                by_base + if b.slope == 0.0 { 0.0 } else { y * a.value.ln() * b.slope }
            }
            F2::Atan2 => (a.slope * b.value - a.value * b.slope) / (a.value * a.value + b.value * b.value),
            F2::Hypot => (a.value * a.slope + b.value * b.slope) / y,
            F2::Min => if a.value <= b.value { a.slope } else { b.slope },
            F2::Max => if a.value >= b.value { a.slope } else { b.slope },
            F2::Mod => a.slope - (a.value / b.value).floor() * b.slope,
            F2::Lt | F2::Le | F2::Eq | F2::And | F2::Or => 0.0,
        };
        Dual::new(y, slope)
    }
    fn pow_int(a: Dual, n: i32) -> Dual {
        Dual::new(powi(a.value, n), if a.slope == 0.0 || n == 0 { 0.0 } else { n as f64 * powi(a.value, n - 1) * a.slope })
    }
    fn select(c: Dual, a: Dual, b: Dual) -> Dual {
        if c.value.is_nan() { c } else if c.value != 0.0 { a } else { b }
    }
    fn external(f: &NumericFn, args: &[Dual]) -> Dual {
        Dual::by_differences(f.real, args)
    }
    fn closure(f: SplashFn, args: &[Dual]) -> Dual {
        Dual::by_differences(|x| f64::closure(f, x), args)
    }
}

impl NumProg {
    /// Compiles `exprs` as functions of `inputs` (the variables, then the parameters). Fails on a symbol that is no input
    /// and on a function without a numeric form.
    pub fn compile(exprs: &[Expr], inputs: &[SymId]) -> Result<NumProg> {
        let mut b = Builder { ops: Vec::new(), known: HashMap::new(), inputs };
        let outputs = exprs.iter().map(|e| b.expr(e, 0)).collect::<Result<_>>()?;
        Ok(NumProg { ops: b.ops, outputs, inputs: inputs.len() })
    }

    /// Runs over `T`. `scratch` is reused between calls; the results are at the front of it on return, one per output.
    pub fn run<T: Field>(&self, inputs: &[T], scratch: &mut Vec<T>, out: &mut [T]) {
        scratch.clear();
        for op in &self.ops {
            let at = |i: &u32| scratch[*i as usize];
            let value = match op {
                NumOp::Const { value, bounds } => T::constant(*value, *bounds),
                NumOp::ImaginaryUnit => T::imaginary_unit().unwrap_or_else(T::undefined),
                NumOp::Input(i) => inputs.get(*i as usize).copied().unwrap_or_else(T::undefined),
                NumOp::F1(f, a) => T::f1(*f, at(a)),
                NumOp::F2(f, a, b) => T::f2(*f, at(a), at(b)),
                NumOp::PowInt(a, n) => T::pow_int(at(a), *n),
                NumOp::Select(c, a, b) => T::select(at(c), at(a), at(b)),
                NumOp::External(f, args) => T::external(f, &args.iter().map(at).collect::<Vec<_>>()),
                NumOp::Closure(f, args) => T::closure(*f, &args.iter().map(at).collect::<Vec<_>>()),
            };
            scratch.push(value);
        }
        for (o, i) in out.iter_mut().zip(&self.outputs) {
            *o = scratch[*i as usize];
        }
    }

    /// The first output at one point.
    pub fn eval<T: Field>(&self, inputs: &[T]) -> T {
        let mut out = [T::undefined()];
        self.run(inputs, &mut Vec::with_capacity(self.ops.len()), &mut out);
        out[0]
    }

    /// Every output at one point.
    pub fn eval_all<T: Field>(&self, inputs: &[T]) -> Vec<T> {
        let mut out = vec![T::undefined(); self.outputs.len()];
        self.run(inputs, &mut Vec::with_capacity(self.ops.len()), &mut out);
        out
    }

    /// Value and derivative of the first output with respect to input `i`.
    pub fn derivative(&self, inputs: &[f64], i: usize) -> Dual {
        let duals: Vec<Dual> = inputs.iter().enumerate().map(|(k, &x)| Dual::new(x, truth(k == i))).collect();
        self.eval(&duals)
    }

    pub fn uses_external(&self) -> bool {
        self.ops.iter().any(|op| matches!(op, NumOp::External(..) | NumOp::Closure(..)))
    }

    pub fn uses_imaginary(&self) -> bool {
        self.ops.iter().any(|op| matches!(op, NumOp::ImaginaryUnit))
    }
}

/// The elementary function of one argument that a head names.
pub(crate) fn elementary(head: &str) -> Option<F1> {
    Some(match head {
        "Exp" => F1::Exp,
        "Sqrt" => F1::Sqrt,
        "CubeRoot" => F1::Cbrt,
        "Log" => F1::Ln,
        "Sin" => F1::Sin,
        "Cos" => F1::Cos,
        "Tan" => F1::Tan,
        "ArcSin" => F1::Asin,
        "ArcCos" => F1::Acos,
        "ArcTan" => F1::Atan,
        "Sinh" => F1::Sinh,
        "Cosh" => F1::Cosh,
        "Tanh" => F1::Tanh,
        "Abs" => F1::Abs,
        "Floor" => F1::Floor,
        "Ceiling" => F1::Ceil,
        "Round" => F1::Round,
        "Sign" => F1::Sign,
        "Re" => F1::Re,
        "Im" => F1::Im,
        "Arg" => F1::Arg,
        "Conjugate" => F1::Conj,
        "Not" => F1::Not,
        _ => return None,
    })
}

struct Builder<'a> {
    ops: Vec<NumOp>,
    /// Each compiled subexpression's operation: a repeated one compiles once.
    known: HashMap<Expr, u32>,
    inputs: &'a [SymId],
}

/// Deeper expressions than this are refused rather than risking the stack.
pub const MAX_DEPTH: usize = 200;

impl Builder<'_> {
    fn push(&mut self, op: NumOp) -> u32 {
        self.ops.push(op);
        self.ops.len() as u32 - 1
    }

    fn constant(&mut self, value: f64, bounds: Interval) -> u32 {
        self.push(NumOp::Const { value, bounds })
    }

    fn expr(&mut self, e: &Expr, depth: usize) -> Result<u32> {
        if depth > MAX_DEPTH {
            return Err(MathsError::TooDeep);
        }
        if let Some(&i) = self.known.get(e) {
            return Ok(i);
        }
        let i = self.fresh(e, depth + 1)?;
        self.known.insert(e.clone(), i);
        Ok(i)
    }

    fn fresh(&mut self, e: &Expr, depth: usize) -> Result<u32> {
        if let Some(r) = e.as_rat() {
            return Ok(self.constant(r.to_f64(), Interval::from_rat(&r)));
        }
        match e {
            Expr::Real(x) => Ok(self.constant(*x, Interval::point(*x))),
            Expr::Interval(i) => Ok(self.constant(i.midpoint(), *i)),
            Expr::Bool(b) => Ok(self.constant(truth(*b), Interval::point(truth(*b)))),
            Expr::Complex(re, im) => {
                let (re, im) = (self.constant(*re, Interval::point(*re)), self.constant(*im, Interval::point(*im)));
                let unit = self.push(NumOp::ImaginaryUnit);
                let im = self.push(NumOp::F2(F2::Mul, im, unit));
                Ok(self.push(NumOp::F2(F2::Add, re, im)))
            }
            Expr::Sym(s) => {
                if let Some(i) = self.inputs.iter().position(|v| v == s) {
                    return Ok(self.push(NumOp::Input(i as u32)));
                }
                let point = Interval::point;
                let (value, bounds) = match s.name() {
                    "Pi" => (std::f64::consts::PI, Interval::pi()),
                    "E" => (std::f64::consts::E, point(1.0).exp()),
                    "GoldenRatio" => (1.618033988749895, (point(5.0).sqrt()? + point(1.0)) * point(0.5)),
                    "EulerGamma" => (0.5772156649015329, Interval::new(0.5772156649015328, 0.577215664901533).unwrap_or(Interval::ALL)),
                    "Infinity" => (f64::INFINITY, Interval::new(f64::MAX, f64::INFINITY).unwrap_or(Interval::ALL)),
                    "I" => return Ok(self.push(NumOp::ImaginaryUnit)),
                    name => return Err(MathsError::Argument(format!("`{name}` has no numeric value"))),
                };
                Ok(self.constant(value, bounds))
            }
            Expr::Call(..) => self.call(e, depth),
            _ => Err(MathsError::Argument(format!("{} is not a number", e.head()))),
        }
    }

    fn fold(&mut self, f: F2, args: &[Expr], empty: f64, depth: usize) -> Result<u32> {
        let mut acc = None;
        for a in args {
            let x = self.expr(a, depth)?;
            acc = Some(match acc {
                Some(acc) => self.push(NumOp::F2(f, acc, x)),
                None => x,
            });
        }
        Ok(acc.unwrap_or_else(|| self.constant(empty, Interval::point(empty))))
    }

    /// `a / b` for a product with negative powers, so a quotient is rounded once.
    fn product(&mut self, args: &[Expr], depth: usize) -> Result<u32> {
        let (mut top, mut bottom) = (Vec::new(), Vec::new());
        for a in args {
            match a.args_of("Power") {
                Some([base, e]) if e.is_number() && e.is_negative() => bottom.push(Expr::call("Power", [base.clone(), crate::expr::arith::negate(e.clone())])),
                _ => top.push(a.clone()),
            }
        }
        if bottom.is_empty() {
            return self.fold(F2::Mul, &top, 1.0, depth);
        }
        let top = self.fold(F2::Mul, &top, 1.0, depth)?;
        let bottom = self.fold(F2::Mul, &bottom, 1.0, depth)?;
        Ok(self.push(NumOp::F2(F2::Div, top, bottom)))
    }

    fn power(&mut self, base: &Expr, exponent: &Expr, depth: usize) -> Result<u32> {
        if base.is_sym("E") {
            let x = self.expr(exponent, depth)?;
            return Ok(self.push(NumOp::F1(F1::Exp, x)));
        }
        let b = self.expr(base, depth)?;
        if let Some(n) = exponent.as_i64().filter(|n| n.abs() <= 1024) {
            return Ok(if n == 1 { b } else { self.push(NumOp::PowInt(b, n as i32)) });
        }
        if let Expr::Rat(r) = exponent {
            // Half powers are exact roots times whole powers.
            if let (Some(n), Some(2)) = (r.num().to_i64().filter(|n| n.abs() <= 64), r.den().to_i64()) {
                let root = self.push(NumOp::F1(F1::Sqrt, b));
                return Ok(if n == 1 { root } else { self.push(NumOp::PowInt(root, n as i32)) });
            }
        }
        let e = self.expr(exponent, depth)?;
        Ok(self.push(NumOp::F2(F2::Pow, b, e)))
    }

    fn chain(&mut self, args: &[Expr], depth: usize, compare: impl Fn(u32, u32) -> (F2, u32, u32, bool)) -> Result<u32> {
        let values = args.iter().map(|a| self.expr(a, depth)).collect::<Result<Vec<_>>>()?;
        let mut acc = None;
        for pair in values.windows(2) {
            let (f, a, b, negated) = compare(pair[0], pair[1]);
            let mut c = self.push(NumOp::F2(f, a, b));
            if negated {
                c = self.push(NumOp::F1(F1::Not, c));
            }
            acc = Some(match acc {
                Some(acc) => self.push(NumOp::F2(F2::And, acc, c)),
                None => c,
            });
        }
        Ok(acc.unwrap_or_else(|| self.constant(1.0, Interval::point(1.0))))
    }

    fn call(&mut self, e: &Expr, depth: usize) -> Result<u32> {
        if let Some((f, args)) = SplashFn::of(e) {
            let args = args.iter().map(|a| self.expr(a, depth)).collect::<Result<_>>()?;
            return Ok(self.push(NumOp::Closure(f, args)));
        }
        let Some((name, args)) = e.as_call() else { return Err(MathsError::Argument(format!("{e} has no numeric value"))) };
        let one = elementary(name).filter(|_| args.len() == 1);
        if let Some(f) = one {
            let x = self.expr(&args[0], depth)?;
            return Ok(self.push(NumOp::F1(f, x)));
        }
        let reciprocal = |f: F1, b: &mut Self| {
            let x = b.expr(&args[0], depth)?;
            let (one, y) = (b.constant(1.0, Interval::point(1.0)), b.push(NumOp::F1(f, x)));
            Ok(b.push(NumOp::F2(F2::Div, one, y)))
        };
        match (name, args) {
            ("Plus", _) => {
                // A negative term subtracts: x - 1 rounds once.
                let mut acc: Option<u32> = None;
                for a in args {
                    let (negative, term) = match a.args_of("Times") {
                        Some([c, rest @ ..]) if acc.is_some() && matches!(c, Expr::Int(n) if n.to_i64() == Some(-1)) => {
                            (true, if let [only] = rest { self.expr(only, depth)? } else { self.product(rest, depth)? })
                        }
                        _ if acc.is_some() && a.is_negative() => (true, self.expr(&crate::expr::arith::negate(a.clone()), depth)?),
                        _ => (false, self.expr(a, depth)?),
                    };
                    acc = Some(match acc {
                        Some(acc) => self.push(NumOp::F2(if negative { F2::Sub } else { F2::Add }, acc, term)),
                        None => term,
                    });
                }
                Ok(acc.unwrap_or_else(|| self.constant(0.0, Interval::point(0.0))))
            }
            ("Times", _) => self.product(args, depth),
            ("Power", [base, exponent]) if exponent.is_negative() && !base.is_sym("E") && exponent.as_i64().is_none() => self.product(std::slice::from_ref(e), depth),
            ("Power", [base, exponent]) => self.power(base, exponent, depth),
            ("Cot", [_]) => reciprocal(F1::Tan, self),
            ("Sec", [_]) => reciprocal(F1::Cos, self),
            ("Csc", [_]) => reciprocal(F1::Sin, self),
            ("Log", [base, x]) => {
                let (b, x) = (self.expr(base, depth)?, self.expr(x, depth)?);
                let (b, x) = (self.push(NumOp::F1(F1::Ln, b)), self.push(NumOp::F1(F1::Ln, x)));
                Ok(self.push(NumOp::F2(F2::Div, x, b)))
            }
            // ArcTan[x, y] is the angle of the point (x, y).
            ("ArcTan", [x, y]) => {
                let (x, y) = (self.expr(x, depth)?, self.expr(y, depth)?);
                Ok(self.push(NumOp::F2(F2::Atan2, y, x)))
            }
            ("Mod", [_, _]) => self.fold(F2::Mod, args, 0.0, depth),
            ("Min", [_, ..]) => self.fold(F2::Min, args, 0.0, depth),
            ("Max", [_, ..]) => self.fold(F2::Max, args, 0.0, depth),
            ("And", _) => self.fold(F2::And, args, 1.0, depth),
            ("Or", _) => self.fold(F2::Or, args, 0.0, depth),
            ("Less", [_, _, ..]) => self.chain(args, depth, |a, b| (F2::Lt, a, b, false)),
            ("Greater", [_, _, ..]) => self.chain(args, depth, |a, b| (F2::Lt, b, a, false)),
            ("LessEqual", [_, _, ..]) => self.chain(args, depth, |a, b| (F2::Le, a, b, false)),
            ("GreaterEqual", [_, _, ..]) => self.chain(args, depth, |a, b| (F2::Le, b, a, false)),
            ("Equal", [_, _, ..]) => self.chain(args, depth, |a, b| (F2::Eq, a, b, false)),
            ("Unequal", [_, _]) => self.chain(args, depth, |a, b| (F2::Eq, a, b, true)),
            ("If", [c, a, b]) => {
                let (c, a, b) = (self.expr(c, depth)?, self.expr(a, depth)?, self.expr(b, depth)?);
                Ok(self.push(NumOp::Select(c, a, b)))
            }
            ("Piecewise", [cases, rest @ ..]) if rest.len() <= 1 => {
                let mut acc = match rest {
                    [default] => self.expr(default, depth)?,
                    _ => self.constant(0.0, Interval::point(0.0)),
                };
                for case in cases.items().unwrap_or_default().iter().rev() {
                    let pair = case.items().filter(|p| p.len() == 2).ok_or_else(|| MathsError::Argument("a case of piecewise is [value, condition]".into()))?;
                    let (a, c) = (self.expr(&pair[0], depth)?, self.expr(&pair[1], depth)?);
                    acc = self.push(NumOp::Select(c, a, acc));
                }
                Ok(acc)
            }
            _ => match crate::stdlib::numeric_fn(name, args.len()) {
                Some(f) => {
                    let args = args.iter().map(|a| self.expr(a, depth)).collect::<Result<_>>()?;
                    Ok(self.push(NumOp::External(f, args)))
                }
                None => Err(MathsError::Argument(format!("`{name}` with {} arguments has no numeric form", args.len()))),
            },
        }
    }
}

/// The double a constant expression is, if it is real (`sqrt(2)*pi`); `None` for anything with a variable.
pub fn to_real(e: &Expr) -> Option<f64> {
    if let Some(x) = e.to_f64() {
        return Some(x);
    }
    let program = NumProg::compile(std::slice::from_ref(e), &[]).ok()?;
    let x = if program.uses_imaginary() {
        // `abs(1 + i)` is real all the same.
        let z = program.eval::<Cx>(&[]);
        if z.im != 0.0 {
            return None;
        }
        z.re
    } else {
        program.eval::<f64>(&[])
    };
    (!x.is_nan()).then_some(x)
}

/// The complex double a constant expression is.
pub fn to_complex(e: &Expr) -> Option<Cx> {
    let z = NumProg::compile(std::slice::from_ref(e), &[]).ok()?.eval::<Cx>(&[]);
    z.is_finite().then_some(z)
}

/// An enclosure of a constant real expression.
pub fn enclose(e: &Expr) -> Option<Interval> {
    NumProg::compile(std::slice::from_ref(e), &[]).ok()?.eval::<Option<Interval>>(&[])
}
