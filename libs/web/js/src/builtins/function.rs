//! `Function` and `Function.prototype` (ECMA-262 §20.2).

use super::{arg, array_like_to_vec, constructor, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.function_proto;
    let func = crate::object::NativeFnId(vm.natives.len() as u32);
    vm.natives.push(|_, _, _| Ok(JsValue::UNDEFINED));
    vm.heap.obj_mut(proto).kind = ObjectKind::NativeFn { func, name: Atom::EMPTY, length: 0, is_ctor: false };
    let flags = PropFlags(PropFlags::CONFIGURABLE);
    let empty = vm.new_string("");
    vm.define_value(proto, Atom::NAME, empty, flags);
    vm.define_value(proto, Atom::LENGTH, JsValue::from_i32(0), flags);
    vm.realm.function_ctor = constructor(vm, "Function", 1, function_ctor, proto);
    methods(vm, proto, &[("call", 1, call), ("apply", 2, apply), ("bind", 1, bind), ("toString", 0, to_string)]);
    let has_instance = vm.new_native_fn("[Symbol.hasInstance]", 1, has_instance, false);
    vm.define_value(proto, Atom::SYM_HAS_INSTANCE, JsValue::from_obj(has_instance), PropFlags::NONE);
    // %ThrowTypeError%: one frozen, nameless function per realm.
    let tte = vm.new_native_fn("", 0, throw_type_error, false);
    super::object::lock(vm, tte, true);
    vm.realm.throw_type_error = tte;
    let poison = SlotValue::Accessor { get: Some(tte), set: Some(tte) };
    let caller = vm.atoms.intern("caller");
    for key in [caller, Atom::ARGUMENTS] {
        vm.define_own(proto, key, poison, PropFlags(PropFlags::ACCESSOR | PropFlags::CONFIGURABLE));
    }
}

fn throw_type_error(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error(
        "'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them",
    ))
}

fn function_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proto = cx.vm.realm.function_proto;
    create_dynamic_function(cx, args, false, false, proto)
}

/// CreateDynamicFunction: the `Function`, `GeneratorFunction`,
/// `AsyncFunction` and `AsyncGeneratorFunction` constructors.
pub(crate) fn create_dynamic_function(
    cx: &mut JsContext<'_>,
    args: &[JsValue],
    is_async: bool,
    is_generator: bool,
    default_proto: ObjId,
) -> JsResult<JsValue> {
    let mut parts = Vec::new();
    for &arg in args { cx.vm.tick()?; parts.push(cx.to_string(arg)?); }
    let body = parts.pop().unwrap_or_else(|| std::rc::Rc::from(""));
    let params = parts.join(",");
    let vm = &mut *cx.vm;
    vm.check_alloc(params.len().saturating_add(body.len()))?;
    let filename = vm.heap.alloc_string(std::rc::Rc::from("<Function>"));
    let compiled = crate::parser::parse_function_flags(&params, &body, &mut vm.atoms, is_async, is_generator)
        .and_then(|(ast, root)| crate::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, filename));
    vm.charge_atoms();
    let func = compiled.map_err(|e| vm.throw_error(crate::error::ErrorKind::SyntaxError, &e.message))?;
    let value = cx.closure_object(func, Vec::new(), None);
    cx.root(value);
    if !cx.vm.native_new_target.is_undefined() {
        let proto = cx.prototype_for_new(cx.vm.native_new_target, default_proto)?;
        cx.vm.heap.obj_mut(value.as_obj().unwrap()).proto = Some(proto);
    }
    Ok(value)
}

fn call(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    cx.call(this, arg(args, 0), args.get(1..).unwrap_or(&[]))
}

fn apply(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if !cx.vm.is_callable(this) {
        return Err(cx.vm.type_error("Function.prototype.apply called on non-callable"));
    }
    let list = arg(args, 1);
    let list = if list.is_nullish() {
        Vec::new()
    } else if !list.is_object() {
        return Err(cx.vm.type_error("CreateListFromArrayLike called on non-object"));
    } else {
        array_like_to_vec(cx, list)?
    };
    cx.call(this, arg(args, 0), &list)
}

fn bind(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let Some(target) = this.as_obj().filter(|_| cx.vm.is_callable(this)) else {
        return Err(cx.vm.type_error("Bind must be called on a function"));
    };
    let bound_args: Vec<JsValue> = args.get(1..).unwrap_or(&[]).to_vec();
    let proto = cx.mop_get_proto(target)?;
    if let Some(p) = proto { cx.root(JsValue::from_obj(p)); }
    let target_len = if cx.mop_get_own_prop(target, Atom::LENGTH)?.is_some() {
        let v = cx.get_prop(target, Atom::LENGTH, this)?;
        v.as_number().filter(|n| !n.is_nan()).unwrap_or(0.0).trunc()
    } else { 0.0 };
    let name = cx.get_prop(target, Atom::NAME, this)?;
    let name = if name.is_string() { cx.to_string(name)?.to_string() } else { String::new() };
    let vm = &mut *cx.vm;
    let length = (target_len - bound_args.len() as f64).max(0.0);
    let obj = vm.alloc_object(
        proto,
        ObjectKind::BoundFn { target, bound_this: arg(args, 0), bound_args },
    );
    let name = vm.new_string(&format!("bound {name}"));
    let o = vm.heap.obj_mut(obj);
    o.shape = vm.realm.fn_shape;
    o.slots = vec![SlotValue::Data(JsValue::number(length)), SlotValue::Data(name)];
    Ok(JsValue::from_obj(obj))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    if !cx.vm.is_callable(this) {
        return Err(cx.vm.type_error("Function.prototype.toString requires that 'this' be a Function"));
    }
    if this.as_obj().is_some_and(|o| cx.vm.is_proxy(o)) { return Ok(cx.vm.new_string("function () { [native code] }")); }
    // Script functions answer with their exact source text.
    if let Some(ObjectKind::Closure { func, .. }) = this.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        if let Some(source) = cx.vm.heap.func(*func).source {
            let text = cx.vm.heap.str(source.text).clone();
            // A function that is its whole source needs no new string.
            if source.start == 0 && source.end as usize == text.len() {
                return Ok(JsValue::from_str_id(source.text));
            }
            if let Some(part) = text.get(source.start as usize..source.end as usize) {
                return Ok(cx.vm.new_string(part));
            }
        }
    }
    let name = cx.get_v(this, Atom::NAME)?;
    let name = if name.is_string() { cx.to_string(name)?.to_string() } else { String::new() };
    Ok(cx.vm.new_string(&format!("function {name}() {{ [native code] }}")))
}

fn has_instance(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(cx.ordinary_has_instance(this, arg(args, 0))?))
}
