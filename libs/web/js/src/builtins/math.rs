//! `Math` (ECMA-262 §21.3).

use super::{arg, constant, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::PropFlags;
use crate::value::JsValue;
use crate::vm::{JsContext, Vm};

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
    methods(
        vm,
        math,
        &[
            ("abs", 1, abs),
            ("floor", 1, floor),
            ("ceil", 1, ceil),
            ("round", 1, round),
            ("trunc", 1, trunc),
            ("sign", 1, sign),
            ("sqrt", 1, sqrt),
            ("cbrt", 1, cbrt),
            ("exp", 1, exp),
            ("expm1", 1, expm1),
            ("log", 1, log),
            ("log2", 1, log2),
            ("log10", 1, log10),
            ("log1p", 1, log1p),
            ("sin", 1, sin),
            ("cos", 1, cos),
            ("tan", 1, tan),
            ("asin", 1, asin),
            ("acos", 1, acos),
            ("atan", 1, atan),
            ("sinh", 1, sinh),
            ("cosh", 1, cosh),
            ("tanh", 1, tanh),
            ("asinh", 1, asinh),
            ("acosh", 1, acosh),
            ("atanh", 1, atanh),
            ("fround", 1, fround),
            ("f16round", 1, f16round),
            ("clz32", 1, clz32),
            ("atan2", 2, atan2),
            ("pow", 2, pow),
            ("imul", 2, imul),
            ("hypot", 2, hypot),
            ("sumPrecise", 1, super::math_sum::sum_precise),
            ("max", 2, max),
            ("min", 2, min),
            ("random", 0, random),
        ],
    );
    let tag = vm.new_string("Math");
    vm.define_value(math, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let key = vm.atoms.intern("Math");
    vm.define_value(vm.global, key, JsValue::from_obj(math), PropFlags::HIDDEN);
}

macro_rules! unary {
    ($($name:ident => $f:expr,)*) => {
        $(fn $name(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
            let x = cx.to_number(arg(args, 0))?;
            let f: fn(f64) -> f64 = $f;
            Ok(JsValue::number(f(x)))
        })*
    };
}

unary! {
    abs => f64::abs,
    floor => f64::floor,
    ceil => f64::ceil,
    // Halves round towards +Infinity, unlike `f64::round`. `x - floor(x)`
    // is exact (Sterbenz), where `x + 0.5` would round first: 0.49999999999999994
    // rounds to 0, and (-0.5, 0) to -0.
    round => |x| {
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
    trunc => f64::trunc,
    sign => |x| if x.is_nan() || x == 0.0 { x } else { x.signum() },
    sqrt => f64::sqrt,
    cbrt => f64::cbrt,
    exp => f64::exp,
    expm1 => f64::exp_m1,
    log => f64::ln,
    log2 => f64::log2,
    log10 => f64::log10,
    log1p => f64::ln_1p,
    sin => f64::sin,
    cos => f64::cos,
    tan => f64::tan,
    asin => f64::asin,
    acos => f64::acos,
    atan => f64::atan,
    sinh => f64::sinh,
    cosh => f64::cosh,
    tanh => f64::tanh,
    asinh => f64::asinh,
    acosh => f64::acosh,
    atanh => |x| {
        let a = x.abs();
        if x.is_nan() || a > 1.0 { return f64::NAN; }
        if a == 1.0 { return f64::INFINITY.copysign(x); }
        if a == 0.0 { return x; }
        (0.5 * (2.0 * a / (1.0 - a)).ln_1p()).copysign(x)
    },
    fround => |x| x as f32 as f64,
    f16round => |x| super::array_buffer::f16_bits_to_f64(super::array_buffer::f64_to_f16_bits(x)),
}

fn clz32(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_i32(cx.to_uint32(arg(args, 0))?.leading_zeros() as i32))
}

fn atan2(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let y = cx.to_number(arg(args, 0))?;
    let x = cx.to_number(arg(args, 1))?;
    Ok(JsValue::number(y.atan2(x)))
}

fn pow(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let x = cx.to_number(arg(args, 0))?;
    let y = cx.to_number(arg(args, 1))?;
    if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) {
        return Ok(JsValue::NAN);
    }
    Ok(JsValue::number(x.powf(y)))
}

fn imul(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let a = cx.to_int32(arg(args, 0))?;
    let b = cx.to_int32(arg(args, 1))?;
    Ok(JsValue::from_i32(a.wrapping_mul(b)))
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

fn extreme(cx: &mut JsContext<'_>, args: &[JsValue], is_max: bool) -> JsResult<JsValue> {
    let mut best = if is_max { f64::NEG_INFINITY } else { f64::INFINITY };
    let mut nan = false;
    for &a in args {
        let x = cx.to_number(a)?;
        nan |= x.is_nan();
        // `max(-0, +0)` is `+0`, `min(+0, -0)` is `-0`.
        let better = if is_max {
            x > best || (x == best && best.is_sign_negative())
        } else {
            x < best || (x == best && x.is_sign_negative())
        };
        if better {
            best = x;
        }
    }
    Ok(JsValue::number(if nan { f64::NAN } else { best }))
}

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
