//! `ShadowRealm` and Wrapped Function Exotic Objects (TC39 ShadowRealm proposal).

use super::typed_array::{proto, require_new};
use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsException, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::realm::RealmId;
use crate::vm::{JsContext, Vm};

fn require_shadow_realm(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<RealmId> {
    if let Some(id) = this.as_obj() {
        if let ObjectKind::ShadowRealm(realm_id) = cx.vm.heap.obj(id).kind {
            return Ok(realm_id);
        }
    }
    Err(cx.vm.type_error("Receiver must be a ShadowRealm"))
}

fn shadow_realm_ctor(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx)?;
    let p = proto(cx, cx.vm.realm.shadow_realm_proto)?;
    let (realm_id, _) = cx.vm.create_realm_id();
    let obj = cx.vm.alloc_object(Some(p), ObjectKind::ShadowRealm(realm_id));
    Ok(JsValue::from_obj(obj))
}

/// `CopyNameAndLength(F, Target)` (ShadowRealm §3.1.2).
fn copy_name_and_length(cx: &mut JsContext<'_>, target: ObjId) -> JsResult<(f64, JsValue)> {
    let target_val = JsValue::from_obj(target);
    let mut len = 0.0;
    if cx.mop_get_own_prop(target, Atom::LENGTH)?.is_some() {
        let target_len = cx.get_prop(target, Atom::LENGTH, target_val)?;
        if let Some(n) = target_len.as_number() {
            len = if n.is_infinite() && n.is_sign_positive() {
                f64::INFINITY
            } else if n.is_nan() || n.is_infinite() {
                0.0
            } else {
                let t = n.trunc().max(0.0);
                if t == 0.0 { 0.0 } else { t }
            };
        }
    }
    let target_name = cx.get_prop(target, Atom::NAME, target_val)?;
    let name = if target_name.is_string() { target_name } else { cx.vm.new_string("") };
    Ok((len, name))
}

/// `WrappedFunctionCreate(callerRealm, Target)` (ShadowRealm §3.1.2).
/// Errors thrown during creation are always `TypeError`s in `caller_realm`.
fn wrapped_function_create(cx: &mut JsContext<'_>, caller_realm: RealmId, target: ObjId) -> JsResult<JsValue> {
    let saved = cx.vm.current_realm;
    cx.vm.switch_realm(caller_realm);
    let copied = copy_name_and_length(cx, target);
    cx.vm.switch_realm(caller_realm);
    let (length, name) = match copied {
        Ok(pair) => pair,
        Err(JsException::BudgetExceeded) => {
            cx.vm.switch_realm(saved);
            return Err(JsException::BudgetExceeded);
        }
        Err(_) => {
            let err = cx.vm.type_error("Cannot create wrapped function");
            cx.vm.switch_realm(saved);
            return Err(err);
        }
    };
    cx.root(name);
    let fn_proto = cx.vm.realm.function_proto;
    let obj = cx.vm.alloc_object(Some(fn_proto), ObjectKind::WrappedFunction { target, realm: caller_realm });
    let fn_shape = cx.vm.realm.fn_shape;
    cx.vm.heap.obj_mut(obj).init_inline_2(fn_shape, JsValue::number(length), name);
    cx.vm.switch_realm(saved);
    Ok(JsValue::from_obj(obj))
}

/// `GetWrappedValue(callerRealm, value)` (ShadowRealm §3.2.1).
pub(crate) fn get_wrapped_value(cx: &mut JsContext<'_>, caller_realm: RealmId, value: JsValue) -> JsResult<JsValue> {
    if !value.is_object() {
        return Ok(value);
    }
    if !cx.vm.is_callable(value) {
        let saved = cx.vm.current_realm;
        cx.vm.switch_realm(caller_realm);
        let err = cx.vm.type_error("Cannot wrap non-callable object across ShadowRealm boundary");
        cx.vm.switch_realm(saved);
        return Err(err);
    }
    wrapped_function_create(cx, caller_realm, value.as_obj().unwrap())
}

/// `[[Call]]` for Wrapped Function Exotic Objects (ShadowRealm §3.1.1).
pub(crate) fn call_wrapped(
    cx: &mut JsContext<'_>,
    target: ObjId,
    caller_realm: RealmId,
    args: &[JsValue],
) -> JsResult<JsValue> {
    if cx.vm.native_depth >= crate::vm::MAX_NATIVE_DEPTH {
        return Err(cx.vm.range_error("Maximum call stack size exceeded"));
    }
    let outer_realm = cx.vm.current_realm;
    let saved_roots = cx.vm.temp_roots.len();
    cx.vm.native_depth += 1;
    cx.vm.switch_realm(caller_realm);

    let res = call_wrapped_inner(cx, target, caller_realm, args);

    cx.vm.switch_realm(outer_realm);
    cx.vm.native_depth -= 1;
    cx.vm.temp_roots.truncate(saved_roots);
    res
}

fn call_wrapped_inner(
    cx: &mut JsContext<'_>,
    target: ObjId,
    caller_realm: RealmId,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target_realm = match cx.get_function_realm(target) {
        Ok(r) => r,
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => {
            cx.vm.switch_realm(caller_realm);
            return Err(cx.vm.type_error("Cannot invoke wrapped function on revoked target"));
        }
    };
    let mut wrapped_args = Vec::with_capacity(args.len());
    for &a in args {
        match get_wrapped_value(cx, target_realm, a) {
            Ok(w) => {
                cx.root(w);
                wrapped_args.push(w);
            }
            Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
            Err(_) => {
                cx.vm.switch_realm(caller_realm);
                return Err(cx.vm.type_error("Cannot wrap argument across ShadowRealm boundary"));
            }
        }
    }
    cx.vm.switch_realm(target_realm);
    let call_res = cx.call(JsValue::from_obj(target), JsValue::UNDEFINED, &wrapped_args);
    cx.vm.switch_realm(caller_realm);
    let val = match call_res {
        Ok(v) => v,
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => return Err(cx.vm.type_error("Wrapped function threw an exception")),
    };
    cx.root(val);
    match get_wrapped_value(cx, caller_realm, val) {
        Ok(w) => Ok(w),
        Err(JsException::BudgetExceeded) => Err(JsException::BudgetExceeded),
        Err(_) => {
            cx.vm.switch_realm(caller_realm);
            Err(cx.vm.type_error("Cannot wrap return value across ShadowRealm boundary"))
        }
    }
}

/// `ShadowRealm.prototype.evaluate(sourceText)` (ShadowRealm §4.3.2).
fn evaluate(cx: &mut JsContext<'_>, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eval_realm = require_shadow_realm(cx, this)?;
    let source = arg(a, 0);
    let Some(str_id) = source.as_str_id() else {
        return Err(cx.vm.type_error("ShadowRealm.prototype.evaluate requires a string argument"));
    };
    let caller_realm = cx.vm.current_realm;
    cx.vm.switch_realm(eval_realm);
    let compiled = cx.compile_eval_id(str_id, false, false, crate::compiler::CompileMode::IndirectEval(None));
    let func = match compiled {
        Ok(f) => f,
        Err(JsException::BudgetExceeded) => {
            cx.vm.switch_realm(caller_realm);
            return Err(JsException::BudgetExceeded);
        }
        Err(_) => {
            cx.vm.switch_realm(caller_realm);
            return Err(cx.vm.throw_error(ErrorKind::SyntaxError, "Invalid ShadowRealm source text"));
        }
    };
    let closure = cx.closure_object(func, Vec::new(), None);
    let eval_res = cx.call(closure, JsValue::from_obj(cx.vm.global), &[]);
    cx.vm.switch_realm(caller_realm);
    let value = match eval_res {
        Ok(v) => v,
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => return Err(cx.vm.type_error("ShadowRealm evaluation threw an error")),
    };
    cx.root(value);
    get_wrapped_value(cx, caller_realm, value)
}

/// `ShadowRealm.prototype.importValue(specifier, exportName)` (ShadowRealm §4.3.3).
fn import_value(cx: &mut JsContext<'_>, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eval_realm = require_shadow_realm(cx, this)?;
    let specifier = cx.to_string(arg(a, 0))?;
    let export_name = arg(a, 1);
    if !export_name.is_string() {
        return Err(cx.vm.type_error("exportName must be a string"));
    }
    let caller_realm = cx.vm.current_realm;
    let outer = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    cx.root(JsValue::from_obj(outer));

    let hooks = cx.vm.module_hooks;
    let inner_res = match hooks {
        Some(h) => {
            cx.vm.switch_realm(eval_realm);
            let r = (h.dynamic_import)(cx, None, &specifier);
            cx.vm.switch_realm(caller_realm);
            r
        }
        None => Err(cx.vm.type_error("No module loader available for ShadowRealm.prototype.importValue")),
    };

    let inner = match inner_res {
        Ok(p) => p,
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => {
            let err = cx.vm.new_error(ErrorKind::TypeError, "ShadowRealm importValue failed");
            cx.vm.settle(outer, Err(JsValue::from_obj(err)));
            return Ok(JsValue::from_obj(outer));
        }
    };
    cx.root(JsValue::from_obj(inner));

    let fulfill_fn = cx.vm.new_native_fn("", 1, import_value_fulfilled, false);
    let fulfill = cx.vm.helper(
        ObjectKind::BoundFn {
            target: fulfill_fn,
            bound_this: JsValue::UNDEFINED,
            bound_args: vec![export_name, JsValue::from_obj(outer)],
        },
        1,
    );
    let reject_fn = cx.vm.new_native_fn("", 1, import_value_rejected, false);
    let reject = cx.vm.helper(
        ObjectKind::BoundFn {
            target: reject_fn,
            bound_this: JsValue::UNDEFINED,
            bound_args: vec![JsValue::from_obj(outer)],
        },
        1,
    );
    cx.await_handlers(inner, fulfill, Some(reject));
    Ok(JsValue::from_obj(outer))
}

fn import_value_fulfilled(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let export_name = arg(a, 0);
    let outer = arg(a, 1).as_obj().expect("outer promise");
    let ns = arg(a, 2);
    let caller_realm = cx.vm.current_realm;
    let wrapped = (|| -> JsResult<JsValue> {
        let Some(ns_obj) = ns.as_obj() else {
            return Err(cx.vm.type_error("Module namespace is not an object"));
        };
        let key = cx.to_property_key(export_name)?;
        if cx.mop_get_own_prop(ns_obj, key)?.is_none() {
            return Err(cx.vm.type_error("Requested export does not exist"));
        }
        let value = cx.get_prop(ns_obj, key, ns)?;
        cx.root(value);
        get_wrapped_value(cx, caller_realm, value)
    })();
    match wrapped {
        Ok(v) => cx.vm.settle(outer, Ok(v)),
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => {
            cx.vm.switch_realm(caller_realm);
            let err = cx.vm.new_error(ErrorKind::TypeError, "ShadowRealm importValue failed");
            cx.vm.settle(outer, Err(JsValue::from_obj(err)));
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn import_value_rejected(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let outer = arg(a, 0).as_obj().expect("outer promise");
    let err = cx.vm.new_error(ErrorKind::TypeError, "ShadowRealm importValue rejected");
    cx.vm.settle(outer, Err(JsValue::from_obj(err)));
    Ok(JsValue::UNDEFINED)
}

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.realm.shadow_realm_proto = proto;
    constructor(vm, "ShadowRealm", 0, shadow_realm_ctor, proto);
    methods(vm, proto, &[("evaluate", 1, evaluate), ("importValue", 2, import_value)]);
    let tag = vm.new_string("ShadowRealm");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
}
