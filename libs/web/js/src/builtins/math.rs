//! `Math` (ECMA-262 §21.3).

use super::{constant, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{f64_to_int32, JsValue};
use crate::vm::{JsContext, NativeCallback, Vm};

/// What a function computes of plain numbers, without a call.
#[derive(Clone, Copy)]
enum Numeric {
    Generic,
    Unary(fn(f64) -> f64),
    Binary(fn(f64, f64) -> f64),
}
use Numeric::*;

/// The already-resolved callee must be one of this realm's registered Math
/// natives, with its original callback and primitive Number operands.
#[inline]
pub(crate) fn numeric_call(vm: &Vm, callee: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let value = match (numeric_op(vm, callee)?, args) {
        (Unary(f), [x]) => f(x.as_number()?),
        (Binary(f), [x, y]) => f(x.as_number()?, y.as_number()?),
        _ => return None,
    };
    Some(JsValue::number(value))
}

/// Whether `numeric_call` computes `callee` for some arguments.
pub(crate) fn is_numeric(vm: &Vm, callee: JsValue) -> bool {
    !matches!(numeric_op(vm, callee), None | Some(Generic))
}

#[inline]
fn numeric_op(vm: &Vm, callee: JsValue) -> Option<Numeric> {
    let ObjectKind::NativeFn { func, .. } = vm.heap.obj(callee.as_obj()?).kind else { return None };
    let i = func.0 as usize;
    let &(_, _, callback, op) = METHODS.get(i.checked_sub(vm.realm.math_native_start)?)?;
    std::ptr::fn_addr_eq(vm.natives[i], callback).then_some(op)
}

/// Identify only the current realm's original implementation.
pub(crate) fn numeric_name(vm: &Vm, callee: JsValue) -> Option<&'static str> {
    numeric_op(vm, callee)?;
    let ObjectKind::NativeFn { func, .. } = vm.heap.obj(callee.as_obj()?).kind else { return None };
    Some(METHODS[func.0 as usize - vm.realm.math_native_start].0)
}

pub(super) fn install(vm: &mut Vm) {
    let math = vm.new_object();
    for (name, v) in [
        ("PI", std::f64::consts::PI),
        ("E", std::f64::consts::E),
        ("LN2", std::f64::consts::LN_2),
        ("LN10", std::f64::consts::LN_10),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("SQRT2", std::f64::consts::SQRT_2),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
    ] {
        constant(vm, math, name, JsValue::from_f64(v));
    }
    vm.realm.math_native_start = vm.next_native_index();
    for &(name, length, callback, _) in METHODS {
        methods(vm, math, &[(name, length, callback)]);
    }
    vm.define_tag(math, "Math");
    let key = vm.atoms.intern("Math");
    vm.define_value(vm.global, key, JsValue::from_obj(math), PropFlags::HIDDEN);
}

/// Register each numeric operation once, with its native argument conversion
/// and the bare operation used when the operands are already numbers.
macro_rules! numeric {
    (@entry $name:ident($x:ident)) => {
        (stringify!($name), 1, $name, Unary(numeric::$name))
    };
    (@entry $name:ident($x:ident, $y:ident)) => {
        (stringify!($name), 2, $name, Binary(numeric::$name))
    };
    ($($name:ident($($x:ident),+) => $f:expr,)*) => {
        const METHODS: &[(&str, u16, NativeCallback, Numeric)] = &[
            $(numeric!(@entry $name($($x),+)),)*
            ("hypot", 2, hypot, Generic),
            ("sumPrecise", 1, super::math_sum::sum_precise, Generic),
            ("max", 2, max, Binary(|x, y| extreme_pair(x, y, true))),
            ("min", 2, min, Binary(|x, y| extreme_pair(x, y, false))),
            ("random", 0, random, Generic),
        ];

        mod numeric {
            use super::*;
            $(pub(super) fn $name($($x: f64),+) -> f64 { $f })*
        }
        $(fn $name(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
            let mut args = args.iter();
            $(let $x = cx.to_number(args.next().copied().unwrap_or(JsValue::UNDEFINED))?;)+
            Ok(JsValue::number(numeric::$name($($x),+)))
        })*
    };
}

numeric! {
    abs(x) => x.abs(),
    floor(x) => x.floor(),
    ceil(x) => x.ceil(),
    // Halves round towards +Infinity, unlike `f64::round`. `x - floor(x)`
    // is exact (Sterbenz), where `x + 0.5` would round first: 0.49999999999999994
    // rounds to 0, and (-0.5, 0) to -0.
    round(x) => {
        if !x.is_finite() || x == 0.0 || x.fract() == 0.0 {
            return x;
        }
        if x > 0.0 && x < 0.5 {
            return 0.0;
        }
        if x < 0.0 && x >= -0.5 {
            return -0.0;
        }
        let fl = x.floor();
        if x - fl >= 0.5 { fl + 1.0 } else { fl }
    },
    trunc(x) => x.trunc(),
    sign(x) => if x.is_nan() || x == 0.0 { x } else { x.signum() },
    sqrt(x) => x.sqrt(),
    cbrt(x) => x.cbrt(),
    exp(x) => x.exp(),
    expm1(x) => x.exp_m1(),
    log(x) => x.ln(),
    log2(x) => x.log2(),
    log10(x) => x.log10(),
    log1p(x) => x.ln_1p(),
    sin(x) => x.sin(),
    cos(x) => x.cos(),
    tan(x) => x.tan(),
    asin(x) => x.asin(),
    acos(x) => x.acos(),
    atan(x) => x.atan(),
    sinh(x) => x.sinh(),
    cosh(x) => x.cosh(),
    tanh(x) => x.tanh(),
    asinh(x) => x.asinh(),
    acosh(x) => x.acosh(),
    atanh(x) => {
        let a = x.abs();
        if x.is_nan() || a > 1.0 { return f64::NAN; }
        if a == 1.0 { return f64::INFINITY.copysign(x); }
        if a == 0.0 { return x; }
        (0.5 * (2.0 * a / (1.0 - a)).ln_1p()).copysign(x)
    },
    fround(x) => x as f32 as f64,
    f16round(x) => crate::builtins::array_buffer::f16_bits_to_f64(crate::builtins::array_buffer::f64_to_f16_bits(x)),
    clz32(x) => f64::from((f64_to_int32(x) as u32).leading_zeros()),
    atan2(y, x) => y.atan2(x),
    pow(x, y) => if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) { f64::NAN } else { x.powf(y) },
    imul(a, b) => f64::from(f64_to_int32(a).wrapping_mul(f64_to_int32(b))),
}

/// Scaled by the largest magnitude, so neither `1e200` overflows nor
/// `1e-200` underflows on the way to the root.
fn hypot(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut vals = Vec::with_capacity(args.len());
    for &a in args {
        vals.push(cx.to_number(a)?);
    }
    if vals.iter().any(|v| v.is_infinite()) {
        return Ok(JsValue::number(f64::INFINITY));
    }
    if vals.iter().any(|v| v.is_nan()) {
        return Ok(JsValue::NAN);
    }
    let max = vals.iter().copied().map(f64::abs).fold(0.0_f64, f64::max);
    if max == 0.0 {
        return Ok(JsValue::ZERO);
    }
    let sum: f64 = vals.iter().map(|&v| { let q = v / max; q * q }).sum();
    Ok(JsValue::number(max * sum.sqrt()))
}

fn extreme_pair(best: f64, x: f64, is_max: bool) -> f64 {
    if best.is_nan() || x.is_nan() { return f64::NAN; }
    let better = if is_max {
        x > best || (x == best && best.is_sign_negative())
    } else {
        x < best || (x == best && x.is_sign_negative())
    };
    if better { x } else { best }
}

fn extreme(cx: &mut JsContext<'_>, args: &[JsValue], is_max: bool) -> JsResult<JsValue> {
    let mut best = if is_max { f64::NEG_INFINITY } else { f64::INFINITY };
    for &a in args {
        best = extreme_pair(best, cx.to_number(a)?, is_max);
    }
    Ok(JsValue::number(best))
}

// `numeric_op` identifies natives by address, so each needs exactly one
// non-generic definition.
fn max(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    extreme(cx, args, true)
}

fn min(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    extreme(cx, args, false)
}

/// xorshift64*: fast, deterministic per runtime, not for cryptography.
fn random(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let mut x = cx.vm.rng_state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    cx.vm.rng_state = x;
    let bits = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
    Ok(JsValue::from_f64(bits as f64 / (1u64 << 53) as f64))
}
