//! WebAssembly JavaScript API. Host handles and captured intrinsics never come from script-visible
//! properties. Streaming uses the Response body consumer and the realm's Promise machinery.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, with_host, HostClass, WebHost};
use crate::wasm_host::{bound, host, invoke, run, WasmHost, FUNCTION, GLOBAL, INSTANCE, MEMORY, MODULE, TABLE};
use makepad_js::bigint::JsBigInt;
use makepad_js::error::JsResult;
use makepad_js::object::{SlotValue, TypedArrayKind};
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};
use makepad_web_wasm::{compile, CompiledModule, ExternType, ExternVal, GlobalType, Limits, TableType, Val, ValType, WasmError, PAGE_SIZE};
use std::sync::Arc;

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let w = &mut h.sub.wasm;
    let ns = vm.new_object();
    let tag = vm.new_string("WebAssembly");
    vm.define_value(ns, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let key = vm.atoms.intern("WebAssembly");
    vm.define_value(vm.global, key, JsValue::from_obj(ns), PropFlags::HIDDEN);
    h.frames.intrinsic_keys.push(key);

    for kind in [MODULE, INSTANCE, MEMORY, TABLE, GLOBAL, FUNCTION] {
        w.classes.insert(kind, WebHost::register_dynamic_class(vm, kind));
    }
    let table: &[(&str, NativeCallback)] = &[
        (MODULE, |cx, _, a| { constructor(cx)?; compile_module(cx, arg(a, 0)) }),
        (INSTANCE, |cx, _, a| { constructor(cx)?; instantiate(cx, arg(a, 0), arg(a, 1)) }),
        (MEMORY, new_memory), (TABLE, new_table), (GLOBAL, new_global),
        ("CompileError", |cx, _, a| error_object(cx, a, "CompileError")),
        ("LinkError", |cx, _, a| error_object(cx, a, "LinkError")),
        ("RuntimeError", |cx, _, a| error_object(cx, a, "RuntimeError")),
    ];
    for &(kind, callback) in table {
        let is_error = kind.ends_with("Error");
        let parent = if is_error { vm.realm.error_protos[0] } else { vm.realm.object_proto };
        let proto = vm.alloc_object(Some(parent), ObjectKind::Ordinary);
        let ctor = vm.new_native_fn(kind, 1, callback, true);
        let name = vm.new_string(kind);
        if is_error {
            vm.define_value(proto, Atom::NAME, name, PropFlags::HIDDEN);
        } else {
            let tag = vm.new_string(&format!("WebAssembly.{kind}"));
            vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
        }
        let key = vm.atoms.intern(kind);
        vm.define_value(ns, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        w.protos.insert(kind, proto);
    }
    let module_ctor = own(vm, w.protos[MODULE], "constructor").as_obj().unwrap();
    method(vm, module_ctor, "imports", 1, |cx, _, a| describe(cx, arg(a, 0), true));
    method(vm, module_ctor, "exports", 1, |cx, _, a| describe(cx, arg(a, 0), false));
    method(vm, module_ctor, "customSections", 2, custom_sections);
    accessor(vm, w.protos[INSTANCE], "exports", Some(|cx, t, _| {
        require(cx, t, INSTANCE)?;
        Ok(internal(cx.vm, t, 0))
    }), None);
    accessor(vm, w.protos[MEMORY], "buffer", Some(|cx, t, _| {
        let i = require(cx, t, MEMORY)?;
        host(cx, |vm, w| Ok(JsValue::from_obj(w.buffer(vm, i))))
    }), None);
    method(vm, w.protos[MEMORY], "grow", 1, memory_grow);
    accessor(vm, w.protos[TABLE], "length", Some(|cx, t, _| {
        let i = require(cx, t, TABLE)?;
        host(cx, |_, w| Ok(JsValue::number(w.store.tables[i].elements.len() as f64)))
    }), None);
    method(vm, w.protos[TABLE], "get", 1, table_get);
    method(vm, w.protos[TABLE], "set", 2, table_set);
    method(vm, w.protos[TABLE], "grow", 1, table_grow);
    accessor(vm, w.protos[GLOBAL], "value", Some(global_get), Some(global_set));
    method(vm, w.protos[GLOBAL], "valueOf", 0, global_get);
    method(vm, ns, "validate", 1, |cx, _, a| Ok(JsValue::from_bool(decode(cx, arg(a, 0))?.is_ok())));
    method(vm, ns, "compile", 1, |cx, _, a| promised(cx, |cx| compile_module(cx, arg(a, 0))));
    method(vm, ns, "instantiate", 1, |cx, _, a| promised(cx, |cx| {
        let source = arg(a, 0);
        if host(cx, |vm, w| Ok(w.id(vm, source, MODULE).is_some()))? {
            let m = module(cx, source)?;
            let handles = imports(cx, &m, arg(a, 1))?;
            let saved = JsValue::from_obj(cx.vm.new_array(handles));
            defer(cx, "linkInstance", source, vec![saved])
        } else {
            // Snapshot/compile the bytes before returning. Look up imports and run the start
            // function after the caller has received its promise.
            let m = compile_module(cx, source)?;
            defer(cx, "instantiatePair", m, vec![arg(a, 1)])
        }
    }));
    method(vm, ns, "compileStreaming", 1, |cx, _, a| streaming(cx, a, false));
    method(vm, ns, "instantiateStreaming", 1, |cx, _, a| streaming(cx, a, true));
    w.intrinsics.insert("invoke", vm.new_native_fn("", 0, invoke, false));
    w.intrinsics.insert("linkInstance", vm.new_native_fn("", 0, |cx, source, a| {
        let m = module(cx, source)?;
        let ObjectKind::Array { elements, .. } = &cx.vm.heap.obj(a[0].as_obj().unwrap()).kind else { unreachable!() };
        link(cx, m, elements.clone())
    }, false));
    w.intrinsics.insert("instantiatePair", vm.new_native_fn("", 0, |cx, source, a| instance_pair(cx, source, a[0]), false));
    w.intrinsics.insert("responseBytes", vm.new_native_fn("", 1, response_bytes, false));
    w.intrinsics.insert("compileBytes", vm.new_native_fn("", 1, |cx, _, a| compile_module(cx, arg(a, 0)), false));
    w.intrinsics.insert("instantiateBytes", vm.new_native_fn("", 1, |cx, imports, a| instantiate_bytes(cx, arg(a, 0), imports), false));
    for (name, obj) in [("resolve", vm.realm.promise_ctor), ("then", vm.realm.promise_proto), ("arrayBuffer", h.protos["Response"])] {
        w.intrinsics.insert(name, own(vm, obj, name).as_obj().unwrap());
    }
    w.intrinsics.insert("Uint8Array", own(vm, vm.global, "Uint8Array").as_obj().unwrap());
    let response = h.protos["Response"];
    let typed = own(vm, vm.realm.typed_array_ctor, "prototype").as_obj().unwrap();
    for (receiver, key, saved) in [(response, "ok", "ok"), (response, "bodyUsed", "bodyUsed"),
        (response, "type", "type"), (typed, "byteLength", "typedLength"),
        (vm.realm.data_view_proto, "byteLength", "viewLength")] {
        let atom = vm.atoms.intern(key);
        let Some((SlotValue::Accessor { get: Some(f), .. }, _)) = vm.get_own(receiver, atom)
            else { unreachable!("built-in accessor missing during realm installation"); };
        w.intrinsics.insert(saved, f);
    }
}

fn constructor(cx: &mut JsContext) -> JsResult<()> {
    if cx.vm.native_new_target.is_undefined() { Err(cx.vm.type_error("WebAssembly constructor requires new")) }
    else { Ok(()) }
}

fn error_object(cx: &mut JsContext, args: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let message = if arg(args, 0).is_undefined() { String::new() } else { cx.to_string(args[0])?.to_string() };
    host(cx, |vm, w| Ok(JsValue::from_obj(vm.new_error_with_proto(w.protos[kind], kind, &message))))
}

fn require(cx: &mut JsContext, v: JsValue, kind: &str) -> JsResult<usize> {
    host(cx, |vm, w| w.id(vm, v, kind).ok_or_else(|| vm.type_error(&format!("Expected WebAssembly.{kind}"))))
}

fn decode(cx: &mut JsContext, v: JsValue) -> JsResult<Result<CompiledModule, WasmError>> {
    // Shared blocks keep their bytes outside the ArrayBuffer object's data vector. Snapshot
    // through the VM's intrinsic byte-array constructor so other agents can keep writing.
    let shared = v.as_obj().and_then(|obj| {
        let (buffer, offset, getter) = match cx.vm.heap.obj(obj).kind {
            ObjectKind::ArrayBuffer { .. } => (obj, 0, None),
            ObjectKind::TypedArray { buffer, byte_offset, .. } => (buffer, byte_offset, Some("typedLength")),
            ObjectKind::DataView { buffer, byte_offset, .. } => (buffer, byte_offset, Some("viewLength")),
            _ => return None,
        };
        Some((buffer, offset, getter, cx.vm.shared_block(buffer)?.byte_len()))
    });
    let v = if let Some((buffer, byte_offset, getter, byte_len)) = shared {
        let len = if let Some(key) = getter {
            let f = intrinsic(cx, key)?;
            cx.call(f, v, &[])?.as_number().unwrap() as usize
        } else { byte_len };
        if len > host(cx, |_, w| Ok(w.store.limits.max_module_bytes))? {
            return Ok(Err(WasmError::CompileError("module byte limit")));
        }
        let kind = TypedArrayKind::Uint8;
        let view = cx.vm.alloc_object(Some(cx.vm.realm.typed_protos[kind as usize]),
            ObjectKind::TypedArray { kind, buffer, byte_offset, len });
        let ctor = intrinsic(cx, "Uint8Array")?;
        cx.construct(ctor, &[JsValue::from_obj(view)], ctor)?
    } else { v };
    host(cx, |vm, w| {
        let Some(bytes) = vm.as_bytes_view(v) else { return Err(vm.type_error("Expected an attached BufferSource")); };
        Ok(compile(bytes, w.store.limits))
    })
}

fn compile_module(cx: &mut JsContext, v: JsValue) -> JsResult<JsValue> {
    let decoded = decode(cx, v)?;
    with_host(cx, |vm, h| {
        let id = h.fresh_id() as usize;
        let w = &mut h.sub.wasm;
        let module = decoded.map_err(|e| w.error(vm, e))?;
        w.modules.insert(id, Arc::new(module));
        Ok(JsValue::from_obj(w.handle(vm, MODULE, id, vec![])))
    })
}

fn module(cx: &mut JsContext, v: JsValue) -> JsResult<Arc<CompiledModule>> {
    let i = require(cx, v, MODULE)?;
    host(cx, |_, w| Ok(w.modules[&i].clone()))
}

fn describe(cx: &mut JsContext, source: JsValue, imports: bool) -> JsResult<JsValue> {
    let m = module(cx, source)?;
    let vm = &mut *cx.vm;
    let mut list = Vec::new();
    let mut add = |module: Option<&str>, name: &str, kind: &str| {
        let obj = vm.new_object();
        if let Some(m) = module { let text = vm.new_string(m); field(vm, obj, "module", text); }
        let name = vm.new_string(name);
        field(vm, obj, "name", name);
        let kind = vm.new_string(kind);
        field(vm, obj, "kind", kind);
        list.push(JsValue::from_obj(obj));
    };
    if imports {
        for i in m.imports() {
            add(Some(&i.module), &i.name, match i.ty { ExternType::Func(_) => "function", ExternType::Table(_) => "table",
                ExternType::Memory(_) => "memory", ExternType::Global(_) => "global" });
        }
    } else {
        for e in m.exports() { add(None, &e.name, ["function", "table", "memory", "global"][e.kind as usize]); }
    }
    Ok(JsValue::from_obj(vm.new_array(list)))
}

fn custom_sections(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let m = module(cx, arg(a, 0))?;
    let name = cx.to_string(arg(a, 1))?.to_string();
    let mut out = vec![];
    for section in m.custom_sections(&name) {
        cx.vm.check_alloc(section.len())?;
        out.push(JsValue::from_obj(cx.vm.new_array_buffer(section.to_vec())));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(out)))
}

pub(crate) fn from_js(cx: &mut JsContext, v: JsValue, ty: ValType) -> JsResult<Val> {
    Ok(match ty {
        ValType::I32 => Val::I32(cx.to_int32(v)?),
        ValType::I64 => {
            let b = cx.to_bigint(v)?;
            Val::I64(cx.vm.bigint_of(b).unwrap().to_i64_wrapping())
        }
        ValType::F32 => Val::F32(cx.to_number(v)? as f32),
        ValType::F64 => Val::F64(cx.to_number(v)?),
        ValType::V128 => return Err(cx.vm.type_error("v128 cannot cross the JavaScript boundary")),
        ValType::FuncRef => Val::FuncRef(if v.is_null() { None } else { Some(require(cx, v, FUNCTION)?) }),
        ValType::ExternRef if v.is_null() => Val::ExternRef(None),
        ValType::ExternRef => {
            // Trace every JS value (including primitives with a heap allocation) through one slot.
            let cell = cx.vm.alloc_object(None, ObjectKind::BoxedPrimitive(v));
            cx.root(JsValue::from_obj(cell));
            Val::ExternRef(Some(cell.0))
        }
    })
}

pub(crate) fn to_js(cx: &mut JsContext, v: Val) -> JsResult<JsValue> {
    Ok(match v {
        Val::I32(n) => JsValue::from_i32(n), Val::I64(n) => cx.vm.new_bigint(JsBigInt::from_i64(n))?,
        Val::F32(n) => JsValue::number(n as f64), Val::F64(n) => JsValue::number(n),
        Val::V128(_) => return Err(cx.vm.type_error("v128 cannot cross the JavaScript boundary")),
        Val::FuncRef(None) | Val::ExternRef(None) => JsValue::NULL,
        Val::FuncRef(Some(f)) => host(cx, |vm, w| Ok(JsValue::from_obj(w.external(vm, ExternVal::Func(f)))))?,
        Val::ExternRef(Some(i)) => {
            let ObjectKind::BoxedPrimitive(value) = cx.vm.heap.obj(ObjId(i)).kind else { unreachable!() };
            value
        }
    })
}

fn imports(cx: &mut JsContext, m: &CompiledModule, imports: JsValue) -> JsResult<Vec<JsValue>> {
    if !(imports.is_object() || imports.is_undefined() && m.imports().is_empty()) {
        return Err(cx.vm.type_error("Expected WebAssembly import object"));
    }
    let mut handles = Vec::with_capacity(m.imports().len());
    for import in m.imports() {
        let namespace = prop(cx, imports, &import.module)?;
        cx.root(namespace);
        if !namespace.is_object() { return Err(cx.vm.type_error("Expected WebAssembly import namespace")); }
        let v = prop(cx, namespace, &import.name)?;
        cx.root(v);
        let ext = match import.ty {
            ExternType::Func(ty) => host(cx, |vm, w| {
                if let Some(f) = w.id(vm, v, FUNCTION) { return Ok(ExternVal::Func(f)); }
                if !vm.is_callable(v) { return Err(w.error(vm, WasmError::LinkError("Expected callable import"))); }
                Ok(ExternVal::Func(w.store.add_host_func(m.signature(ty).unwrap().clone(), v.as_obj().unwrap().0 as u64)))
            })?,
            ExternType::Global(ty) if !ty.mutable && host(cx, |vm, w| Ok(w.id(vm, v, GLOBAL).is_none()))? => {
                if !ty.value.is_ref() && !(v.is_number() || v.is_bigint()) {
                    return host(cx, |vm, w| Err(w.error(vm, WasmError::LinkError("Expected numeric global import"))));
                }
                let val = from_js(cx, v, ty.value)?;
                host(cx, |vm, w| w.store.new_global(ty, val).map(ExternVal::Global).map_err(|e| w.error(vm, e)))?
            }
            ty => {
                let name = match ty { ExternType::Memory(_) => MEMORY, ExternType::Table(_) => TABLE, _ => GLOBAL };
                host(cx, |vm, w| {
                    let i = w.id(vm, v, name).ok_or_else(|| w.error(vm, WasmError::LinkError("Wrong Wasm import type")))?;
                    Ok(match ty { ExternType::Memory(_) => ExternVal::Memory(i), ExternType::Table(_) => ExternVal::Table(i), _ => ExternVal::Global(i) })
                })?
            }
        };
        let obj = host(cx, |vm, w| Ok(w.external(vm, ext)))?;
        handles.push(cx.root(JsValue::from_obj(obj)));
    }
    Ok(handles)
}

fn instantiate(cx: &mut JsContext, source: JsValue, input: JsValue) -> JsResult<JsValue> {
    let m = module(cx, source)?;
    let handles = imports(cx, &m, input)?;
    link(cx, m, handles)
}

fn link(cx: &mut JsContext, m: Arc<CompiledModule>, handles: Vec<JsValue>) -> JsResult<JsValue> {
    let (obj, start) = host(cx, |vm, w| {
        let values: Vec<_> = m.imports().iter().zip(&handles).map(|(import, &v)| {
            match import.ty {
                ExternType::Func(_) => ExternVal::Func(w.id(vm, v, FUNCTION).unwrap()),
                ExternType::Memory(_) => ExternVal::Memory(w.id(vm, v, MEMORY).unwrap()),
                ExternType::Table(_) => ExternVal::Table(w.id(vm, v, TABLE).unwrap()),
                ExternType::Global(_) => ExternVal::Global(w.id(vm, v, GLOBAL).unwrap()),
            }
        }).collect();
        w.check_alloc(vm, m.initial_memory_bytes())?;
        let i = w.in_store(vm, |store, _| store.link(m, &values))?.map_err(|e| w.error(vm, e))?;
        let obj = w.instance(vm, i, handles);
        w.in_store(vm, |store, _| store.initialize(i))?.map_err(|e| w.error(vm, e))?;
        Ok((obj, w.store.instances[i].start()))
    })?;
    let instance = cx.root(JsValue::from_obj(obj));
    if let Some(f) = start { run(cx, f, &[])?; }
    Ok(instance)
}

fn instantiate_bytes(cx: &mut JsContext, source: JsValue, imports: JsValue) -> JsResult<JsValue> {
    let m = compile_module(cx, source)?;
    cx.root(m);
    instance_pair(cx, m, imports)
}
fn instance_pair(cx: &mut JsContext, m: JsValue, imports: JsValue) -> JsResult<JsValue> {
    let i = instantiate(cx, m, imports)?;
    let obj = cx.vm.new_object();
    field(cx.vm, obj, "module", m);
    field(cx.vm, obj, "instance", i);
    Ok(JsValue::from_obj(obj))
}

fn index(cx: &mut JsContext, v: JsValue) -> JsResult<u32> {
    let n = cx.to_number(v)?.trunc();
    if !(0.0..=u32::MAX as f64).contains(&n) { return Err(cx.vm.type_error("Expected an unsigned 32-bit index")); }
    Ok(n as u32)
}
fn limits(cx: &mut JsContext, desc: JsValue, bound: u32) -> JsResult<Limits> {
    let initial = prop(cx, desc, "initial")?;
    let min = index(cx, initial)?;
    let maximum = prop(cx, desc, "maximum")?;
    let max = if maximum.is_undefined() { None } else { Some(index(cx, maximum)?) };
    if min > bound || max.is_some_and(|n| n < min || n > bound) { return Err(cx.vm.range_error("Invalid Wasm limits")); }
    Ok(Limits { min, max })
}
fn value_type(cx: &mut JsContext, v: JsValue) -> JsResult<ValType> {
    Ok(match cx.to_string(v)?.to_string().as_str() {
        "i32" => ValType::I32, "i64" => ValType::I64, "f32" => ValType::F32, "f64" => ValType::F64,
        "externref" => ValType::ExternRef, "anyfunc" | "funcref" => ValType::FuncRef,
        _ => return Err(cx.vm.type_error("Unknown Wasm value type")),
    })
}

fn new_memory(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let desc = arg(args, 0);
    let limits = limits(cx, desc, 65536)?;
    let shared = prop(cx, desc, "shared")?;
    if cx.vm.truthy(shared) { return Err(cx.vm.type_error("Shared Wasm memory is unsupported")); }
    host(cx, |vm, w| {
        check_initial_memory(vm, w, limits)?;
        let i = w.store.new_memory(limits).map_err(|_| vm.range_error("Cannot allocate Wasm memory"))?;
        Ok(JsValue::from_obj(w.external(vm, ExternVal::Memory(i))))
    })
}
fn check_initial_memory(vm: &mut Vm, w: &WasmHost, limits: Limits) -> JsResult<()> {
    if limits.min > w.store.limits.max_memory_pages { return Err(vm.range_error("Wasm memory limit exceeded")); }
    w.check_alloc(vm, (limits.min as usize).saturating_mul(PAGE_SIZE))
}
fn memory_grow(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, MEMORY)?;
    let delta = index(cx, arg(args, 0))?;
    host(cx, |vm, w| {
        let old = w.grow(vm, i, delta)?;
        old.map(|n| JsValue::number(n as f64)).ok_or_else(|| vm.range_error("Cannot grow Wasm memory"))
    })
}

fn default_value(cx: &mut JsContext, args: &[JsValue], at: usize, ty: ValType) -> JsResult<Val> {
    match args.get(at) {
        Some(&v) => from_js(cx, v, ty),
        None if ty == ValType::ExternRef => from_js(cx, JsValue::UNDEFINED, ty),
        None => Ok(ty.zero()),
    }
}
fn new_table(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let desc = arg(args, 0);
    let element = prop(cx, desc, "element")?;
    let element = value_type(cx, element)?;
    if !element.is_ref() { return Err(cx.vm.type_error("Expected reference element type")); }
    let limits = limits(cx, desc, u32::MAX)?;
    let val = default_value(cx, args, 1, element)?;
    host(cx, |vm, w| {
        let i = w.store.new_table(TableType { element, limits }, val).map_err(|_| vm.range_error("Cannot allocate Wasm table"))?;
        Ok(JsValue::from_obj(w.external(vm, ExternVal::Table(i))))
    })
}
fn table_get(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, TABLE)?;
    let at = index(cx, arg(a, 0))? as usize;
    let val = host(cx, |vm, w| w.store.tables[i].elements.get(at).copied().ok_or_else(|| vm.range_error("Wasm table index out of bounds")))?;
    to_js(cx, val)
}
fn table_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, TABLE)?;
    let at = index(cx, arg(a, 0))? as usize;
    let ty = host(cx, |_, w| Ok(w.store.tables[i].ty.element))?;
    let v = default_value(cx, a, 1, ty)?;
    host(cx, |vm, w| {
        *w.store.tables[i].elements.get_mut(at).ok_or_else(|| vm.range_error("Wasm table index out of bounds"))? = v;
        Ok(JsValue::UNDEFINED)
    })
}
fn table_grow(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, TABLE)?;
    let n = index(cx, arg(a, 0))?;
    let ty = host(cx, |_, w| Ok(w.store.tables[i].ty.element))?;
    let v = default_value(cx, a, 1, ty)?;
    host(cx, |vm, w| w.store.grow_table(i, n, v).map(|v| JsValue::number(v as f64))
        .ok_or_else(|| vm.range_error("Cannot grow Wasm table")))
}
fn new_global(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    constructor(cx)?;
    let desc = arg(args, 0);
    let mutable = prop(cx, desc, "mutable")?;
    let mutable = cx.vm.truthy(mutable);
    let value = prop(cx, desc, "value")?;
    let value = value_type(cx, value)?;
    let val = default_value(cx, args, 1, value)?;
    host(cx, |vm, w| {
        let i = w.store.new_global(GlobalType { value, mutable }, val).map_err(|e| w.error(vm, e))?;
        Ok(JsValue::from_obj(w.external(vm, ExternVal::Global(i))))
    })
}
fn global_get(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, GLOBAL)?;
    let v = host(cx, |_, w| Ok(w.store.globals[i].value))?;
    to_js(cx, v)
}
fn global_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let i = require(cx, t, GLOBAL)?;
    let ty = host(cx, |_, w| Ok(w.store.globals[i].ty))?;
    if !ty.mutable { return Err(cx.vm.type_error("Immutable Wasm global")); }
    let val = from_js(cx, arg(a, 0), ty.value)?;
    host(cx, |_, w| { w.store.globals[i].value = val; Ok(JsValue::UNDEFINED) })
}

fn promised(cx: &mut JsContext, op: impl FnOnce(&mut JsContext) -> JsResult<JsValue>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    cap.root(cx);
    let result = op(cx);
    cap.settle(cx, result)
}

fn defer(cx: &mut JsContext, name: &str, this: JsValue, args: Vec<JsValue>) -> JsResult<JsValue> {
    let f = intrinsic(cx, name)?.as_obj().unwrap();
    let callback = JsValue::from_obj(bound(cx.vm, f, this, args));
    cx.root(callback);
    let resolve = intrinsic(cx, "resolve")?;
    let turn = cx.call(resolve, JsValue::from_obj(cx.vm.realm.promise_ctor), &[])?;
    let then = intrinsic(cx, "then")?;
    cx.call(then, turn, &[callback])
}

fn intrinsic(cx: &mut JsContext, key: &str) -> JsResult<JsValue> {
    host(cx, |_, w| Ok(JsValue::from_obj(w.intrinsics[key])))
}
fn response_bytes(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let resp = arg(a, 0);
    with_host(cx, |vm, h| {
        h.receiver_id(vm, resp, HostClass::Response)?;
        let headers = h.receiver_id(vm, internal(vm, resp, 0), HostClass::Headers)?;
        let mut types = h.host_headers[&headers].list.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type"));
        let mime = types.next().map(|(_, v)| v.split(';').next().unwrap_or("").trim());
        if !mime.is_some_and(|s| s.eq_ignore_ascii_case("application/wasm")) || types.next().is_some() {
            return Err(vm.type_error("Expected application/wasm response"));
        }
        Ok(())
    })?;
    for (key, wanted) in [("ok", true), ("bodyUsed", false)] {
        let f = intrinsic(cx, key)?;
        let value = cx.call(f, resp, &[])?;
        if cx.vm.truthy(value) != wanted { return Err(cx.vm.type_error("Unusable WebAssembly response")); }
    }
    let f = intrinsic(cx, "type")?;
    let kind = cx.call(f, resp, &[])?;
    if !matches!(cx.to_string(kind)?.to_string().as_str(), "basic" | "cors" | "default") {
        return Err(cx.vm.type_error("Unusable WebAssembly response type"));
    }
    let f = intrinsic(cx, "arrayBuffer")?;
    cx.call(f, resp, &[])
}
fn streaming(cx: &mut JsContext, a: &[JsValue], instantiate: bool) -> JsResult<JsValue> {
    promised(cx, |cx| {
        let resolve = intrinsic(cx, "resolve")?;
        let then = intrinsic(cx, "then")?;
        let bytes = intrinsic(cx, "responseBytes")?;
        let ctor = JsValue::from_obj(cx.vm.realm.promise_ctor);
        let source = cx.call(resolve, ctor, &[arg(a, 0)])?;
        cx.root(source);
        let body = cx.call(then, source, &[bytes])?;
        cx.root(body);
        let cb = if instantiate {
            let f = intrinsic(cx, "instantiateBytes")?.as_obj().unwrap();
            JsValue::from_obj(bound(cx.vm, f, arg(a, 1), vec![]))
        } else { intrinsic(cx, "compileBytes")? };
        cx.call(then, body, &[cb])
    })
}
