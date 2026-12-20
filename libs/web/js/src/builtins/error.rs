//! `Error` and its subclasses (ECMA-262 §20.5).

use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::error::{ErrorKind, JsResult};
use crate::object::{ObjectKind, PropFlags};
use crate::value::JsValue;
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    const CTORS: [(crate::vm::NativeCallback, u16); 9] = [(error, 1), (type_error, 1), (range_error, 1), (reference_error, 1),
        (syntax_error, 1), (eval_error, 1), (uri_error, 1), (aggregate_error, 2), (suppressed_error, 3)];
    let mut base = None;
    for (kind, (f, length)) in ErrorKind::ALL.into_iter().zip(CTORS) {
        let proto = vm.realm.error_protos[kind as usize];
        let ctor = constructor(vm, kind.name(), length, f, proto);
        let name = vm.new_string(kind.name());
        vm.define_value(proto, Atom::NAME, name, PropFlags::HIDDEN);
        let empty = vm.new_string("");
        vm.define_value(proto, Atom::MESSAGE, empty, PropFlags::HIDDEN);
        match base {
            // `TypeError.__proto__ === Error`, so statics are inherited.
            Some(b) => vm.set_object_proto(ctor, Some(b)),
            None => base = Some(ctor),
        }
    }
    let base = base.expect("Error");
    methods(vm, base, &[("isError", 1, is_error), ("captureStackTrace", 2, capture_stack_trace)]);
    vm.realm.error_ctor = base;
    let limit = vm.atoms.intern("stackTraceLimit");
    vm.define_value(base, limit, JsValue::from_i32(crate::error::DEFAULT_STACK_TRACE_LIMIT), PropFlags::DEFAULT);
    let proto = vm.realm.error_protos[0];
    methods(vm, proto, &[("toString", 0, to_string)]);
    // One key for the VM, so a trace reads back through any realm's getter.
    if vm.current_realm() == crate::vm::realm::RealmId(0) {
        vm.error_stack_key = vm.atoms.new_private("stack".into());
    }
    let flags = PropFlags(PropFlags::CONFIGURABLE);
    let get = vm.new_native_fn("get stack", 0, stack, false);
    vm.define_accessor(proto, Atom::STACK, get, true, flags);
    let set = vm.new_native_fn("set stack", 1, set_stack, false);
    vm.define_accessor(proto, Atom::STACK, set, false, flags);
}

/// `get Error.prototype.stack`: the trace an error was made with; no
/// other object has one.
fn stack(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let Some(obj) = this.as_obj() else {
        return Err(cx.vm.type_error("Error.prototype.stack requires that 'this' be an Object"));
    };
    if !matches!(cx.vm.heap.obj(obj).kind, ObjectKind::Error) {
        return Ok(JsValue::UNDEFINED);
    }
    Ok(cx.vm.error_stack(obj).unwrap_or_else(|| cx.vm.new_string("")))
}

/// `set Error.prototype.stack`: any value becomes an own `stack` data property
/// of the receiver, never of `Error.prototype`.
fn set_stack(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let value = arg(args, 0);
    if !this.is_object() {
        return Err(cx.vm.type_error("Error.prototype.stack requires that 'this' be an Object"));
    }
    let home = cx.vm.realm.error_protos[0];
    super::iterator_helpers::set_ignoring_prototype(cx, this, home, Atom::STACK, value)
}

fn construct(cx: &mut JsContext<'_>, kind: ErrorKind, args: &[JsValue]) -> JsResult<JsValue> {
    let default = cx.vm.realm.error_protos[kind as usize];
    let nt = cx.vm.native_new_target;
    let proto = cx.prototype_for_new(nt, default)?;
    cx.root(JsValue::from_obj(proto));
    let message = arg(args, 0);
    let message = if message.is_undefined() { String::new() } else { cx.to_string(message)?.to_string() };
    // A subclass shows its own name in the stack header.
    let name = if cx.vm.safari_compat { kind.name().to_string() } else {
        let name = cx.get_prop(proto, Atom::NAME, JsValue::from_obj(proto))?;
        if name.is_string() { cx.to_string(name)?.to_string() } else { kind.name().to_string() }
    };
    let obj = cx.vm.new_error_with_proto(proto, &name, &message);
    if arg(args, 0).is_undefined() {
        cx.vm.delete_own(obj, Atom::MESSAGE);
    }
    if let Some(options) = arg(args, 1).as_obj() {
        cx.root(JsValue::from_obj(obj));
        if cx.mop_has(options, Atom::CAUSE)? {
            let cause = cx.get_prop(options, Atom::CAUSE, arg(args, 1))?;
            cx.vm.define_value(obj, Atom::CAUSE, cause, PropFlags::HIDDEN);
        }
    }
    Ok(JsValue::from_obj(obj))
}

pub(super) fn aggregate_error(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let error = construct(cx, ErrorKind::AggregateError, args.get(1..).unwrap_or_default())?;
    cx.root(error);
    let list = cx.vm.new_array(Vec::new());
    cx.root(JsValue::from_obj(list));
    let items = arg(args, 0);
    let method = cx.get_v(items,Atom::SYM_ITERATOR)?;
    super::iterator::consume(cx,items,method,|cx,v,_| cx.push_literal_item(list,v))?;
    cx.vm.define_value(error.as_obj().unwrap(),Atom::ERRORS,JsValue::from_obj(list),PropFlags::HIDDEN);
    Ok(error)
}

/// `SuppressedError(error, suppressed, message)`
fn suppressed_error(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let error = construct(cx, ErrorKind::SuppressedError, &[arg(args, 2)])?;
    let obj = error.as_obj().expect("error object");
    for (name, v) in [("error", arg(args, 0)), ("suppressed", arg(args, 1))] {
        let key = cx.vm.atoms.intern(name);
        cx.vm.define_value(obj, key, v, PropFlags::HIDDEN);
    }
    Ok(error)
}

/// `Error.isError(v)`: an error instance, and never a Proxy of one.
fn is_error(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let is = arg(args, 0).as_obj().is_some_and(|o| matches!(cx.vm.heap.obj(o).kind, ObjectKind::Error));
    Ok(JsValue::from_bool(is))
}

/// `Error.captureStackTrace(obj, ctorOpt)`: a `stack` built as an error's is,
/// without the frames of `ctorOpt` and those it called.
fn capture_stack_trace(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(args, 0);
    let Some(obj) = target.as_obj() else { return Err(cx.vm.type_error("Error.captureStackTrace requires an object")) };
    let header = to_string(cx, target, &[])?;
    let header = cx.to_string(header)?;
    let above = arg(args, 1);
    let above = above.as_obj().filter(|_| cx.vm.is_callable(above));
    let text = format!("{}\n{}", header, cx.vm.capture_stack_above(above));
    let desc = super::object::PropDesc {
        value: Some(cx.vm.new_string(&text)), writable: Some(true), enumerable: Some(false), configurable: Some(true),
        ..Default::default()
    };
    if !cx.mop_define_own_prop(obj, Atom::STACK, desc)? {
        return Err(cx.vm.type_error("Cannot define property stack"));
    }
    Ok(JsValue::UNDEFINED)
}

macro_rules! error_ctors {
    ($($f:ident => $kind:ident,)*) => {
        $(fn $f(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
            construct(cx, ErrorKind::$kind, args)
        })*
    };
}

error_ctors! {
    error => Error,
    type_error => TypeError,
    range_error => RangeError,
    reference_error => ReferenceError,
    syntax_error => SyntaxError,
    eval_error => EvalError,
    uri_error => UriError,
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    if !this.is_object() {
        return Err(cx.vm.type_error("Error.prototype.toString requires that 'this' be an Object"));
    }
    let name = cx.get_v(this, Atom::NAME)?;
    let name = if name.is_undefined() { "Error".into() } else { cx.to_string(name)? };
    let message = cx.get_v(this, Atom::MESSAGE)?;
    let message = if message.is_undefined() { "".into() } else { cx.to_string(message)? };
    let text = if name.is_empty() {
        message.to_string()
    } else if message.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {message}")
    };
    Ok(cx.vm.new_string(&text))
}
