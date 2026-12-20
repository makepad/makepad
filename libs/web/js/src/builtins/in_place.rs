#![forbid(unsafe_code)]
//! Builtins in the plain case that hot code calls them in, where they run no script, throw
//! nothing and need no call.

use super::{arg, array, collections, global, number, object, regexp, string};
use crate::object::ObjectKind;
use crate::value::JsValue;
use crate::vm::{NativeCallback, Vm, MAX_NATIVE_DEPTH};

/// A builtin on `this` and its arguments, or None, with nothing changed, outside its plain case.
type InPlace = fn(&mut Vm, JsValue, &[JsValue]) -> Option<JsValue>;

const BUILTINS: &[(NativeCallback, InPlace)] = &[
    (array::push, array::push_dense),
    (array::pop, array::pop_dense),
    (array::is_array, is_array),
    (number::is_finite, is_finite),
    (global::is_finite, is_finite),
    (object::is, same_value),
    (object::has_own_property, object::plain_has_own_property),
    (object::create, object::plain_create),
    (string::starts_with, string::string_boundary::<false>),
    (string::ends_with, string::string_boundary::<true>),
    (string::includes, string::plain_includes),
    (string::to_case::<false>, string::ascii_case::<false>),
    (string::to_case::<true>, string::ascii_case::<true>),
    (string::char_code_at, string::ascii_code_at),
    (string::char_at, string::ascii_char_at),
    (string::from_char_code, string::from_ascii_code),
    (collections::has::<{collections::MAP}>, collections::plain_has::<{collections::MAP}>),
    (collections::has::<{collections::SET}>, collections::plain_has::<{collections::SET}>),
    (collections::get::<{collections::MAP}>, collections::plain_get::<{collections::MAP}>),
];

fn is_array(vm: &mut Vm, _: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let v = arg(args, 0);
    // IsArray walks proxies and must throw if any link was revoked.
    if v.as_obj().is_some_and(|o| vm.is_proxy(o)) { return None; }
    Some(JsValue::from_bool(vm.is_array(v)))
}

fn is_finite(_: &mut Vm, _: JsValue, args: &[JsValue]) -> Option<JsValue> {
    // The global and Number predicates agree only for numeric arguments.
    Some(JsValue::from_bool(arg(args, 0).as_number()?.is_finite()))
}

fn same_value(vm: &mut Vm, _: JsValue, args: &[JsValue]) -> Option<JsValue> {
    Some(JsValue::from_bool(vm.same_value(arg(args, 0), arg(args, 1))))
}

#[inline]
fn find(vm: &Vm, callee: JsValue) -> Option<InPlace> {
    let ObjectKind::NativeFn { func, .. } = vm.heap.obj(callee.as_obj()?).kind else { return None };
    let callback = vm.natives[func.0 as usize];
    BUILTINS.iter().find(|(f, _)| std::ptr::fn_addr_eq(*f, callback)).map(|&(_, f)| f)
}

pub(crate) fn array_method(vm: &Vm, callee: JsValue) -> Option<&'static str> {
    let f = find(vm, callee)?;
    if std::ptr::fn_addr_eq(f, array::push_dense as InPlace) { return Some("push"); }
    std::ptr::fn_addr_eq(f, array::pop_dense as InPlace).then_some("pop")
}

/// Whether `call_in_place` completes some calls of `callee`.
pub(crate) fn is_in_place(vm: &Vm, callee: JsValue) -> bool {
    callee == JsValue::from_obj(vm.realm.regexp_exec) || find(vm, callee).is_some()
        || regexp::is_string_match(vm, callee) || is_array_includes(vm, callee)
}

fn is_array_includes(vm: &Vm, callee: JsValue) -> bool {
    let Some(id) = callee.as_obj() else { return false };
    let ObjectKind::NativeFn { func, .. } = vm.heap.obj(id).kind else { return false };
    std::ptr::fn_addr_eq(vm.natives[func.0 as usize], array::includes as NativeCallback)
}

/// The result and the exact number of ticks for the caller to debit.
#[inline]
pub(crate) fn call_in_place(vm: &mut Vm, callee: JsValue, this: JsValue, args: &[JsValue], fuel: u64) -> Option<(JsValue, u8)> {
    let result = if callee == JsValue::from_obj(vm.realm.regexp_exec) {
        // A proven prefix miss needs neither a native frame nor an owned input.
        let &[input] = args else { return None };
        vm.jit_regexp_reject(callee, this, input).then_some((JsValue::NULL, 0))?
    } else if this.is_string() && args.len() == 1 && args[0].is_object() && regexp::is_string_match(vm, callee) {
        (fuel != 0 && regexp::reject_string_match(vm, this, args[0])).then_some((JsValue::NULL, 1))?
    } else {
        if vm.native_depth >= MAX_NATIVE_DEPTH { return None; }
        if let Some(f) = find(vm, callee) {
            (f(vm, this, args)?, 0)
        } else if is_array_includes(vm, callee) {
            let (value, ticks) = super::array_fast::plain_includes(vm, this, args)?;
            (fuel >= u64::from(ticks)).then_some((value, ticks))?
        } else {
            return None;
        }
    };
    vm.arm_pending_safepoint();
    Some(result)
}
