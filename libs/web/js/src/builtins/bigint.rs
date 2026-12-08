//! `BigInt` (ECMA-262 §21.2).

use super::typed_array::index;
use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::bigint::{JsBigInt, MAX_BIGINT_BITS};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{number_to_string, Hint, JsValue};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.bigint_proto;
    let ctor = constructor(vm, "BigInt", 1, bigint_ctor, proto);
    methods(vm, ctor, &[("asIntN", 2, as_int_n), ("asUintN", 2, as_uint_n)]);
    methods(vm, proto, &[("toString", 0, to_string), ("toLocaleString", 0, to_locale_string), ("valueOf", 0, value_of)]);
    let tag = vm.new_string("BigInt");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
}

fn bigint_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if !cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("BigInt is not a constructor"));
    }
    let p = cx.to_primitive(arg(args, 0), Hint::Number)?;
    let Some(n) = p.as_number() else { return cx.to_bigint(p) };
    match JsBigInt::from_f64(n) {
        Some(b) => cx.vm.new_bigint(b),
        None => {
            let shown = number_to_string(n);
            Err(cx.vm.range_error(&format!("The number {shown} cannot be converted to a BigInt because it is not an integer")))
        }
    }
}

/// `BigInt.asIntN` and `BigInt.asUintN`: `ToIndex(bits)` first.
fn wrap(cx: &mut JsContext<'_>, args: &[JsValue], signed: bool) -> JsResult<JsValue> {
    let bits = index(cx, arg(args, 0))? as u64;
    let v = cx.to_bigint(arg(args, 1))?;
    let b = cx.vm.bigint_of(v).expect("bigint");
    if !signed && b.is_negative() && bits <= MAX_BIGINT_BITS {
        // A negative value wraps to a `bits` wide one.
        cx.vm.check_alloc((bits / 8) as usize)?;
    }
    let b = cx.vm.bigint_of(v).expect("bigint");
    match if signed { b.as_int_n(bits) } else { b.as_uint_n(bits) } {
        Ok(r) if r == *b => Ok(v),
        Ok(r) => cx.vm.new_bigint(r),
        Err(e) => Err(cx.vm.bigint_error(e)),
    }
}

fn as_int_n(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    wrap(cx, args, true)
}

fn as_uint_n(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    wrap(cx, args, false)
}

/// `thisBigIntValue`: a BigInt or the object that wraps one.
fn this_bigint(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<JsValue> {
    if this.is_bigint() {
        return Ok(this);
    }
    if let Some(o) = this.as_obj() {
        if let ObjectKind::BoxedPrimitive(p) = &cx.vm.heap.obj(o).kind {
            if p.is_bigint() {
                return Ok(*p);
            }
        }
    }
    Err(cx.vm.type_error("Receiver is not a BigInt"))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = this_bigint(cx, this)?;
    let radix = arg(args, 0);
    let radix = if radix.is_undefined() { 10.0 } else { cx.to_integer(radix)? };
    if !(2.0..=36.0).contains(&radix) {
        return Err(cx.vm.range_error("toString() radix must be between 2 and 36"));
    }
    let text = cx.vm.bigint_to_string(v, radix as u32)?;
    Ok(cx.vm.new_string(&text))
}

/// `BigInt.prototype.toLocaleString(locales, options)`
fn to_locale_string(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = this_bigint(cx, this)?;
    super::intl::number::to_locale_string(cx, v, args)
}

fn value_of(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    this_bigint(cx, this)
}
