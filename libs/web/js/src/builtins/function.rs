#![forbid(unsafe_code)]
//! `Function` and `Function.prototype` (ECMA-262 §20.2).

use super::{arg, array_like_to_vec, constructor, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.function_proto;
    let func = vm.register_native(|_, _, _| Ok(JsValue::UNDEFINED));
    vm.set_object_kind(proto, ObjectKind::NativeFn { func, name: Atom::EMPTY, length: 0, is_ctor: false });
    vm.note_fn_realm(proto);
    let flags = PropFlags(PropFlags::CONFIGURABLE);
    let empty = vm.new_string("");
    vm.define_value(proto, Atom::LENGTH, JsValue::from_i32(0), flags);
    vm.define_value(proto, Atom::NAME, empty, flags);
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
    vm.realm.caller_atom = caller;
    for key in [caller, Atom::ARGUMENTS] {
        vm.define_own(proto, key, poison, PropFlags(PropFlags::ACCESSOR | PropFlags::CONFIGURABLE));
    }
}

/// Legacy web-compat `fn.caller` and `fn.arguments` on a sloppy ordinary
/// function when read through `Function.prototype` (`%ThrowTypeError%`).
/// Never leaks strict, async, generator, or top-level script frames.
pub(crate) fn sloppy_fn_prop(vm: &mut Vm, key: Atom, receiver: JsValue) -> Option<JsValue> {
    let is_caller = key == vm.realm.caller_atom;
    if !is_caller && key != Atom::ARGUMENTS {
        return None;
    }
    let callee = receiver.as_obj()?;
    let ObjectKind::Closure { func, .. } = vm.heap.obj(callee).kind else { return None };
    let code = vm.heap.func(func);
    if code.strict()
        || code.kind != crate::bytecode::FuncKind::Normal
        || code.is_arrow()
        || code.is_async()
        || code.is_generator()
    {
        return None;
    }
    let Some(mut i) = vm.frames.iter().rposition(|f| f.closure == callee) else {
        return Some(JsValue::NULL);
    };
    if !is_caller {
        return Some(crate::vm::ops::build_frame_arguments(vm, i, true, false));
    }
    while i > 0 {
        i -= 1;
        let caller = &vm.frames[i];
        let cc = vm.heap.func(caller.func);
        if cc.is_eval() && !cc.strict() {
            continue;
        }
        if cc.strict()
            || cc.is_async()
            || cc.is_generator()
            || matches!(cc.kind, crate::bytecode::FuncKind::Script | crate::bytecode::FuncKind::Module)
        {
            return Some(JsValue::NULL);
        }
        return Some(JsValue::from_obj(caller.closure));
    }
    Some(JsValue::NULL)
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
    let mut parts = Vec::with_capacity(args.len());
    let mut trusted = !args.is_empty();
    for &arg in args {
        cx.vm.tick()?;
        let source = match cx.vm.compile_strings_hook {
            Some(hook) => hook(cx, crate::vm::StringCompilation::FunctionArgument(arg))?,
            None => None,
        };
        parts.push(match source {
            Some(id) => cx.vm.heap.str_rc(id),
            None => { trusted = false; cx.to_string(arg)? }
        });
    }
    let (body, parameters) = parts.split_last().map_or(("", &parts[..]), |(body, params)| (&**body, params));
    let params = parameters.join(",");
    if let Some(hook) = cx.vm.compile_strings_hook {
        let source = crate::parser::function_source(&params, body, is_async, is_generator, None);
        hook(cx, crate::vm::StringCompilation::Function { trusted, source: &source })?;
    }
    let value = compile_function_parts(cx, "<Function>", None, &params, body, is_async, is_generator, &[])?;
    cx.root(value);
    if !cx.vm.native_new_target.is_undefined() {
        let proto = cx.prototype_for_new(cx.vm.native_new_target, default_proto)?;
        cx.vm.set_object_proto(value.as_obj().unwrap(), Some(proto));
    }
    Ok(value)
}

impl JsContext<'_> {
    /// Compile a host-provided function body in the global scope. The host checks
    /// its own script sink before calling this, e.g. when assigning an HTML handler.
    ///
    /// Its script location reads `<HostFunction>`, not the `<Function>` of code
    /// that script compiled, so a host can tell the two apart (HTML gives the
    /// latter the calling script's base URL, and a handler the document's).
    pub fn compile_function_body(&mut self, params: &str, body: &str) -> JsResult<JsValue> {
        self.vm.tick()?;
        compile_function_parts(self, "<HostFunction>", None, params, body, false, false, &[])
    }

    /// Like `compile_function_body`, with a host-supplied function name and signature.
    /// The name is metadata, never parsed as part of the function body.
    pub fn compile_named_function_body(&mut self, name: &str, params: &str, body: &str) -> JsResult<JsValue> {
        self.compile_scoped_function_body(name, params, body, &[])
    }

    /// Host-defined object environment records, innermost first, outside the
    /// function's own bindings. The function body keeps its own strictness.
    pub fn compile_scoped_function_body(&mut self, name: &str, params: &str, body: &str, scopes: &[ObjId]) -> JsResult<JsValue> {
        self.vm.tick()?;
        compile_function_parts(self, "<HostFunction>", Some(name), params, body, false, false, scopes)
    }
}

fn compile_function_parts(
    cx: &mut JsContext<'_>, source_name: &str, host_name: Option<&str>, params: &str, body: &str, is_async: bool, is_generator: bool, scopes: &[ObjId],
) -> JsResult<JsValue> {
    let vm = &mut *cx.vm;
    vm.check_alloc(params.len().saturating_add(body.len()).saturating_add(host_name.map_or(0, str::len)))?;
    let active_module = vm.frames.last().and_then(|f| vm.heap.func(f.func).module_id());
    let filename = vm.heap.alloc_str(source_name);
    let compiled = vm.parse_and_compile(
        |atoms| crate::parser::parse_function_flags(params, body, atoms, is_async, is_generator, host_name),
        |(ast, root), atoms, heap| crate::compiler::compile(
            &ast, root, atoms, heap, filename, crate::compiler::CompileMode::DynamicFunction(active_module, scopes.len()),
        ),
    );
    vm.charge_atoms();
    let func = compiled.map_err(|e| vm.throw_error(crate::error::ErrorKind::SyntaxError, &e.message))?;
    let captures = scopes.iter().map(|&obj| vm.heap.alloc_upvalue(crate::gc::Upvalue::Closed(JsValue::from_obj(obj)))).collect();
    Ok(cx.closure_object(func, captures, None))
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

/// Bound functions and ShadowRealm wrappers inspect own length before
/// reading name. Each caller applies its own length adjustment and name prefix.
pub(super) fn name_and_length(cx: &mut JsContext<'_>, target: ObjId) -> JsResult<(JsValue, f64)> {
    let this = JsValue::from_obj(target);
    let length = if cx.mop_get_own_prop(target, Atom::LENGTH)?.is_some() {
        let v = cx.get_prop(target, Atom::LENGTH, this)?;
        v.as_number().filter(|n| !n.is_nan()).unwrap_or(0.0).trunc()
    } else { 0.0 };
    let name = cx.get_prop(target, Atom::NAME, this)?;
    Ok((name, length))
}

fn bind(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let Some(target) = this.as_obj().filter(|_| cx.vm.is_callable(this)) else {
        return Err(cx.vm.type_error("Bind must be called on a function"));
    };
    let bound_args: Vec<JsValue> = args.get(1..).unwrap_or(&[]).to_vec();
    let proto = cx.mop_get_proto(target)?;
    if let Some(p) = proto { cx.root(JsValue::from_obj(p)); }
    let (name, target_len) = name_and_length(cx, target)?;
    let name = if name.is_string() { cx.to_string(name)?.to_string() } else { String::new() };
    let vm = &mut *cx.vm;
    let length = (target_len - bound_args.len() as f64).max(0.0);
    let obj = vm.alloc_bound_fn(proto, target, arg(args, 0), bound_args);
    let name = vm.new_string(&format!("bound {name}"));
    let fn_shape = vm.realm.fn_shape;
    vm.heap.obj_mut(obj).init_inline_2(fn_shape, JsValue::number(length), name);
    Ok(JsValue::from_obj(obj))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    if !cx.vm.is_callable(this) {
        return Err(cx.vm.type_error("Function.prototype.toString requires that 'this' be a Function"));
    }
    let body = if cx.vm.safari_compat { "{\n    [native code]\n}" } else { "{ [native code] }" };
    if this.as_obj().is_some_and(|o| cx.vm.is_proxy(o)) { return Ok(cx.vm.new_string(&format!("function () {body}"))); }
    // Script functions answer with their exact source text.
    if let Some(ObjectKind::Closure { func, .. }) = this.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        if let Some(source) = cx.vm.heap.func(*func).source() {
            let text = cx.vm.heap.str_buf(source.text);
            // A function that is its whole source needs no new string.
            if source.start == 0 && source.end as usize == text.len() {
                return Ok(JsValue::from_str_id(source.text));
            }
            if let Some(part) = text.get(source.start as usize..source.end as usize) {
                return Ok(cx.vm.new_string(part));
            }
        }
    }
    // The internal name, never the `name` property: no getter runs and a
    // redefined `name` does not show. A bound function has none.
    let atom = match this.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
        Some(&ObjectKind::NativeFn { name, .. }) => Some(name),
        Some(&ObjectKind::Closure { func, .. }) => Some(cx.vm.heap.func(func).name),
        _ => None,
    };
    let name = atom.map(|atom| cx.vm.atoms.to_rc(atom));
    let name = name.as_deref().filter(|n| is_valid_native_name(n)).unwrap_or("");
    Ok(cx.vm.new_string(&format!("function {name}() {body}")))
}

/// Whether `name` fits `NativeFunctionAccessor_opt PropertyName_opt` in
/// ECMA-262 `NativeFunction` syntax (so `function {name}() { [native code] }`
/// parses as a valid NativeFunction, e.g. excluding `get $&`).
fn is_valid_native_name(name: &str) -> bool {
    let rest = name.strip_prefix("get ").or_else(|| name.strip_prefix("set ")).unwrap_or(name);
    if rest.is_empty() {
        return true;
    }
    if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !inner.contains(['[', ']', '\n', '\r', '"', '\'']);
    }
    let mut chars = rest.chars();
    let Some(first) = chars.next() else { return true };
    (first.is_ascii_alphabetic() || matches!(first, '_' | '$'))
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
}

fn has_instance(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(cx.ordinary_has_instance(this, arg(args, 0))?))
}
