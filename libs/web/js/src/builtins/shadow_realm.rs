//! `ShadowRealm` and Wrapped Function Exotic Objects (TC39 ShadowRealm proposal).

use super::typed_array::{proto, require_new};
use super::{arg, constructor, methods};
use crate::error::{ErrorKind, JsException, JsResult};
use crate::object::ObjectKind;
use crate::value::{JsValue, ObjId};
use crate::vm::realm::RealmId;
use crate::vm::{JsContext, NativeCallback, Vm};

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
    cx.reserve_realm()?;
    let (realm_id, _) = cx.vm.create_realm_id();
    let obj = cx.vm.alloc_object(Some(p), ObjectKind::ShadowRealm(realm_id));
    // Only this object and what escapes from the realm keep it alive.
    cx.vm.drop_realm(realm_id);
    Ok(JsValue::from_obj(obj))
}

/// Exceptions crossing a realm boundary become local TypeErrors. Execution
/// budget exhaustion must continue to escape both realms.
fn boundary_error(vm: &mut Vm, error: JsException, message: &str) -> JsException {
    match error {
        JsException::BudgetExceeded => error,
        _ => vm.type_error(message),
    }
}

/// `GetWrappedValue` and `WrappedFunctionCreate` (ShadowRealm §3.2.1, §3.1.2).
pub(crate) fn get_wrapped_value(cx: &mut JsContext<'_>, caller_realm: RealmId, value: JsValue) -> JsResult<JsValue> {
    let Some(target) = value.as_obj() else { return Ok(value) };
    let callable = cx.vm.is_callable(value);
    cx.in_realm(caller_realm, |cx| {
        if !callable {
            return Err(cx.vm.type_error("Cannot wrap non-callable object across ShadowRealm boundary"));
        }
        let copied = super::function::name_and_length(cx, target);
        cx.vm.switch_realm(caller_realm);
        let (name, length) = copied.map_err(|e| boundary_error(cx.vm, e, "Cannot create wrapped function"))?;
        let length = if length > 0.0 { length } else { 0.0 };
        let name = if name.is_string() { name } else { cx.vm.new_string("") };
        cx.root(name);
        let proto = cx.vm.realm.function_proto;
        let obj = cx.vm.alloc_object(Some(proto), ObjectKind::WrappedFunction { target, realm: caller_realm });
        let shape = cx.vm.realm.fn_shape;
        cx.vm.heap.obj_mut(obj).init_inline_2(shape, JsValue::number(length), name);
        Ok(JsValue::from_obj(obj))
    })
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
    cx.with_temp_roots(|cx| {
        cx.vm.native_depth += 1;
        let result = cx.in_realm(caller_realm, |cx| {
            let target_realm = cx.get_function_realm(target)
                .map_err(|e| boundary_error(cx.vm, e, "Cannot invoke wrapped function on revoked target"))?;
            let mut wrapped_args = Vec::with_capacity(args.len());
            for &arg in args {
                let wrapped = get_wrapped_value(cx, target_realm, arg)
                    .map_err(|e| boundary_error(cx.vm, e, "Cannot wrap argument across ShadowRealm boundary"))?;
                wrapped_args.push(cx.root(wrapped));
            }
            let called = cx.in_realm(target_realm, |cx| {
                cx.call(JsValue::from_obj(target), JsValue::UNDEFINED, &wrapped_args)
            });
            let value = called.map_err(|e| boundary_error(cx.vm, e, "Wrapped function threw an exception"))?;
            cx.root(value);
            get_wrapped_value(cx, caller_realm, value)
                .map_err(|e| boundary_error(cx.vm, e, "Cannot wrap return value across ShadowRealm boundary"))
        });
        cx.vm.native_depth -= 1;
        result
    })
}

/// `ShadowRealm.prototype.evaluate(sourceText)` (ShadowRealm §4.3.2).
fn evaluate(cx: &mut JsContext<'_>, this: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eval_realm = require_shadow_realm(cx, this)?;
    let source = arg(a, 0);
    let Some(str_id) = source.as_str_id() else {
        return Err(cx.vm.type_error("ShadowRealm.prototype.evaluate requires a string argument"));
    };
    let caller_realm = cx.vm.current_realm;
    // Keep compile and execution errors distinct until the caller's realm is active.
    let result = cx.in_realm(eval_realm, |cx| {
        let mode = crate::compiler::CompileMode::IndirectEval(None);
        let func = cx.compile_eval_id(str_id, false, false, mode)?;
        let closure = cx.closure_object(func, Vec::new(), None);
        Ok(cx.call(closure, JsValue::from_obj(cx.vm.global), &[]))
    });
    let value = match result {
        Ok(call) => call.map_err(|e| boundary_error(cx.vm, e, "ShadowRealm evaluation threw an error"))?,
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => return Err(cx.vm.throw_error(ErrorKind::SyntaxError, "Invalid ShadowRealm source text")),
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
    let outer = cx.vm.pending_promise(cx.vm.realm.promise_proto);
    let promise = cx.root(JsValue::from_obj(outer));
    let inner_res = match cx.vm.module_hooks {
        Some(h) => cx.in_realm(eval_realm, |cx| (h.dynamic_import)(cx, None, &specifier)),
        None => Err(cx.vm.type_error("No module loader available for ShadowRealm.prototype.importValue")),
    };

    let inner = match inner_res {
        Ok(p) => p,
        Err(JsException::BudgetExceeded) => return Err(JsException::BudgetExceeded),
        Err(_) => {
            let err = cx.vm.new_error(ErrorKind::TypeError, "ShadowRealm importValue failed");
            cx.vm.settle(outer, Err(JsValue::from_obj(err)));
            return Ok(promise);
        }
    };
    cx.root(JsValue::from_obj(inner));

    let fulfill = import_handler(cx.vm, import_value_fulfilled, &[export_name, promise]);
    let reject = import_handler(cx.vm, import_value_rejected, &[promise]);
    cx.await_handlers(inner, fulfill, Some(reject));
    Ok(promise)
}

fn import_handler(vm: &mut Vm, callback: NativeCallback, args: &[JsValue]) -> ObjId {
    let target = vm.new_native_fn("", 1, callback, false);
    vm.heap.note_alloc(std::mem::size_of_val(args));
    vm.helper(ObjectKind::new_bound_fn(target, JsValue::UNDEFINED, args.to_vec()), 1)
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
    vm.define_tag(proto, "ShadowRealm");
}
