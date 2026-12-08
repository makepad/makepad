//! `Number` and `Boolean` (ECMA-262 §21.1, §20.3).

use super::{arg, constant, constructor, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{number_to_radix_string, number_to_string, JsValue};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.number_proto;
    vm.heap.obj_mut(proto).kind = ObjectKind::BoxedPrimitive(JsValue::ZERO);
    let ctor = constructor(vm, "Number", 1, number_ctor, proto);
    for (name, v) in [
        ("MAX_SAFE_INTEGER", 9007199254740991.0),
        ("MIN_SAFE_INTEGER", -9007199254740991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("EPSILON", f64::EPSILON),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("NaN", f64::NAN),
    ] {
        constant(vm, ctor, name, JsValue::from_f64(v));
    }
    methods(
        vm,
        ctor,
        &[
            ("isInteger", 1, is_integer),
            ("isSafeInteger", 1, is_safe_integer),
            ("isFinite", 1, is_finite),
            ("isNaN", 1, is_nan),
        ],
    );
    // One function object each, shared with the global (§21.1.2.12-13).
    vm.realm.parse_float_fn = vm.new_native_fn("parseFloat", 1, super::global::parse_float, false);
    vm.realm.parse_int_fn = vm.new_native_fn("parseInt", 2, super::global::parse_int, false);
    for (name, f) in [("parseFloat", vm.realm.parse_float_fn), ("parseInt", vm.realm.parse_int_fn)] {
        let key = vm.atoms.intern(name);
        vm.define_value(ctor, key, JsValue::from_obj(f), PropFlags::HIDDEN);
    }
    methods(
        vm,
        proto,
        &[
            ("toString", 1, to_string),
            ("toLocaleString", 0, to_locale_string),
            ("toFixed", 1, to_fixed),
            ("toExponential", 1, to_exponential),
            ("toPrecision", 1, to_precision),
            ("valueOf", 0, value_of),
        ],
    );

    let proto = vm.realm.boolean_proto;
    vm.heap.obj_mut(proto).kind = ObjectKind::BoxedPrimitive(JsValue::FALSE);
    constructor(vm, "Boolean", 1, boolean_ctor, proto);
    methods(vm, proto, &[("toString", 0, boolean_to_string), ("valueOf", 0, boolean_value_of)]);
}

/// Wraps `prim` for `new Number(..)`-style calls, or returns it for a plain
/// call.
pub(super) fn box_if_constructing(cx: &mut JsContext<'_>, prim: JsValue, default_proto: crate::value::ObjId) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Ok(prim);
    }
    cx.root(prim);
    let proto = cx.prototype_for_new(nt, default_proto)?;
    Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::BoxedPrimitive(prim))))
}

fn number_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let n = if args.is_empty() {
        0.0
    } else {
        let p = cx.to_primitive(args[0], crate::value::Hint::Number)?;
        match cx.vm.bigint_of(p) {
            Some(b) => b.to_f64(),
            None => cx.to_number(p)?,
        }
    };
    let proto = cx.vm.realm.number_proto;
    box_if_constructing(cx, JsValue::number(n), proto)
}

fn boolean_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let b = JsValue::from_bool(cx.vm.truthy(arg(args, 0)));
    let proto = cx.vm.realm.boolean_proto;
    box_if_constructing(cx, b, proto)
}

/// The primitive `this` is or wraps, when `accept` takes it.
fn this_primitive(cx: &mut JsContext<'_>, this: JsValue, accept: fn(JsValue) -> bool, what: &str) -> JsResult<JsValue> {
    if accept(this) {
        return Ok(this);
    }
    if let Some(o) = this.as_obj() {
        if let ObjectKind::BoxedPrimitive(p) = &cx.vm.heap.obj(o).kind {
            if accept(*p) {
                return Ok(*p);
            }
        }
    }
    Err(cx.vm.type_error(&format!("Receiver is not a {what}")))
}

fn this_number(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<f64> {
    let p = this_primitive(cx, this, |v| v.is_number(), "number")?;
    Ok(p.as_number().unwrap_or(f64::NAN))
}

fn is_integer(_cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(arg(args, 0).as_number().is_some_and(|n| n.is_finite() && n.fract() == 0.0)))
}

fn is_safe_integer(_cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ok = arg(args, 0).as_number().is_some_and(|n| n.is_finite() && n.fract() == 0.0 && n.abs() <= 9007199254740991.0);
    Ok(JsValue::from_bool(ok))
}

fn is_finite(_cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(arg(args, 0).as_number().is_some_and(f64::is_finite)))
}

fn is_nan(_cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(arg(args, 0).as_number().is_some_and(f64::is_nan)))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let n = this_number(cx, this)?;
    let radix = arg(args, 0);
    let radix = if radix.is_undefined() { 10.0 } else { cx.to_integer(radix)? };
    if !(2.0..=36.0).contains(&radix) {
        return Err(cx.vm.range_error("toString() radix must be between 2 and 36"));
    }
    let text = if radix == 10.0 { number_to_string(n) } else { number_to_radix_string(n, radix as u32) };
    Ok(cx.vm.new_string(&text))
}

/// `Number.prototype.toLocaleString(locales, options)`
fn to_locale_string(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let n = this_number(cx, this)?;
    super::intl::number::to_locale_string(cx, JsValue::number(n), args)
}

/// Every decimal digit of a finite `|n|`: its exact value, as `toFixed`
/// prints it when given all the fraction digits the double has.
pub(super) fn fixed_digits(n: f64) -> String {
    let exponent = ((n.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    format!("{:.*}", (52 - exponent).clamp(0, 1074) as usize, n.abs())
}

fn to_fixed(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let n = this_number(cx, this)?;
    let digits = cx.to_integer(arg(args, 0))?;
    if !(0.0..=100.0).contains(&digits) {
        return Err(cx.vm.range_error("toFixed() digits argument must be between 0 and 100"));
    }
    let text = if !n.is_finite() || n.abs() >= 1e21 {
        number_to_string(n)
    } else {
        // `format!` prints the exact decimal expansion and rounds an exact
        // tie to even; script rounds it away from zero (`(2.5).toFixed(0)` is
        // "3"). A double sits exactly on a tie at `digits` places only when
        // `|n| * 2^(digits + 1)` is an odd integer; the next double up then
        // rounds the right way.
        let t = n.abs() * 2f64.powi(digits as i32 + 1);
        let tie = t.is_finite() && t < 9007199254740992.0 && t.fract() == 0.0 && t % 2.0 == 1.0;
        let nudged = if tie { f64::from_bits(n.abs().to_bits() + 1).copysign(n) } else { n };
        let s = format!("{:.*}", digits as usize, nudged);
        if s.starts_with('-') && s[1..].bytes().all(|b| b == b'0' || b == b'.') {
            s[1..].to_string()
        } else {
            s
        }
    };
    Ok(cx.vm.new_string(&text))
}

fn to_precision(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let n = this_number(cx, this)?;
    if arg(args, 0).is_undefined() {
        return Ok(cx.vm.new_string(&number_to_string(n)));
    }
    // ToIntegerOrInfinity(precision) runs (and may throw) before the
    // non-finite early return (§21.1.3.5 steps 3-4).
    let p = cx.to_integer(arg(args, 0))?;
    if !n.is_finite() {
        return Ok(cx.vm.new_string(&number_to_string(n)));
    }
    if !(1.0..=100.0).contains(&p) {
        return Err(cx.vm.range_error("toPrecision() argument must be between 1 and 100"));
    }
    let p = p as usize;
    let sci = format!("{:.*e}", p - 1, n.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if n < 0.0 { "-" } else { "" };
    let text = if exp < -6 || exp >= p as i32 {
        format!("{sign}{mantissa}e{}{}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        format!("{sign}{:.*}", (p as i32 - 1 - exp).max(0) as usize, n.abs())
    };
    Ok(cx.vm.new_string(&text))
}

/// `Number.prototype.toExponential` (§21.1.3.2).
fn to_exponential(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let x = this_number(cx, this)?;
    let f = if arg(args, 0).is_undefined() { None } else { Some(cx.to_integer(arg(args, 0))?) };
    if !x.is_finite() {
        return Ok(cx.vm.new_string(&number_to_string(x)));
    }
    if f.is_some_and(|d| !(0.0..=100.0).contains(&d)) {
        return Err(cx.vm.range_error("toExponential() argument must be between 0 and 100"));
    }
    let sign = if x < 0.0 { "-" } else { "" };
    Ok(cx.vm.new_string(&format!("{sign}{}", exponential_digits(x.abs(), f.map(|d| d as usize)))))
}

/// `|x|` as `d[.ddd]e±n`: the shortest round-trip digits when `frac` is
/// `None`, else exactly `frac` fraction digits rounded half up (the spec
/// picks the larger `n` on a tie, where `format!` would round to even).
fn exponential_digits(a: f64, frac: Option<usize>) -> String {
    let (mut digits, mut exp): (Vec<u8>, i32) = if a == 0.0 {
        (vec![b'0'; frac.unwrap_or(0) + 1], 0)
    } else {
        let text = match frac { None => format!("{a:e}"), Some(_) => format!("{a:.108e}") };
        let (mantissa, e) = text.split_once('e').unwrap_or((&text, "0"));
        (mantissa.bytes().filter(u8::is_ascii_digit).collect(), e.parse().unwrap_or(0))
    };
    if let Some(d) = frac.filter(|_| a != 0.0) {
        let round_up = digits.get(d + 1).is_some_and(|&c| c >= b'5');
        digits.truncate(d + 1);
        if round_up {
            let mut i = d + 1;
            loop {
                if i == 0 {
                    digits.insert(0, b'1');
                    digits.truncate(d + 1);
                    exp += 1;
                    break;
                }
                i -= 1;
                if digits[i] == b'9' {
                    digits[i] = b'0';
                } else {
                    digits[i] += 1;
                    break;
                }
            }
        }
    }
    let mut out = String::with_capacity(digits.len() + 8);
    out.push(digits[0] as char);
    if digits.len() > 1 {
        out.push('.');
        out.extend(digits[1..].iter().map(|&c| c as char));
    }
    out.push_str(&format!("e{}{}", if exp < 0 { '-' } else { '+' }, exp.abs()));
    out
}

fn value_of(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::number(this_number(cx, this)?))
}

fn boolean_to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let b = this_primitive(cx, this, |v| v.is_bool(), "boolean")?;
    Ok(cx.vm.new_string(if b == JsValue::TRUE { "true" } else { "false" }))
}

fn boolean_value_of(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    this_primitive(cx, this, |v| v.is_bool(), "boolean")
}
