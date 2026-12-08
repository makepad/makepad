#![forbid(unsafe_code)]

//! Shared `makepad-js` binding helpers, Promise capabilities, DOMException construction,
//! and zero-copy byte-view extraction for `makepad-web-webgpu`.

use std::any::TypeId;

use makepad_js::error::{ErrorKind, JsResult};
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};

use crate::{GpuErrorKind, HostClass, WebGpuHostState};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Capability {
    pub promise: ObjId,
    pub resolve: ObjId,
    pub reject: ObjId,
}

impl Capability {
    pub(crate) fn trace(self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.promise);
        tr.mark_obj(self.resolve);
        tr.mark_obj(self.reject);
    }

    pub(crate) fn root(self, cx: &mut JsContext<'_>) {
        cx.root(JsValue::from_obj(self.promise));
        cx.root(JsValue::from_obj(self.resolve));
        cx.root(JsValue::from_obj(self.reject));
    }

    pub(crate) fn new(cx: &mut JsContext<'_>) -> JsResult<Self> {
        let f = with_state(cx, |_, s| Ok(s.intrinsics.promise_with_resolvers))?;
        let this = JsValue::from_obj(cx.vm.realm.promise_ctor);
        let obj = cx.call(JsValue::from_obj(f), this, &[])?;
        cx.root(obj);
        let oid = obj.as_obj().ok_or_else(|| cx.vm.type_error("Promise.withResolvers failed"))?;
        let promise = own(cx.vm, oid, "promise").as_obj().ok_or_else(|| cx.vm.type_error("missing promise"))?;
        let resolve = own(cx.vm, oid, "resolve").as_obj().ok_or_else(|| cx.vm.type_error("missing resolve"))?;
        let reject = own(cx.vm, oid, "reject").as_obj().ok_or_else(|| cx.vm.type_error("missing reject"))?;
        Ok(Self { promise, resolve, reject })
    }

    pub(crate) fn resolve_with(self, cx: &mut JsContext<'_>, val: JsValue) -> JsResult<JsValue> {
        cx.root(val);
        self.root(cx);
        cx.call(JsValue::from_obj(self.resolve), JsValue::UNDEFINED, &[val])?;
        Ok(JsValue::from_obj(self.promise))
    }

    pub(crate) fn reject_with(self, cx: &mut JsContext<'_>, err: JsValue) -> JsResult<JsValue> {
        cx.root(err);
        self.root(cx);
        cx.call(JsValue::from_obj(self.reject), JsValue::UNDEFINED, &[err])?;
        Ok(JsValue::from_obj(self.promise))
    }
}

pub(crate) fn resolved_promise(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<JsValue> {
    cx.root(val);
    let cap = Capability::new(cx)?;
    cap.resolve_with(cx, val)
}

pub(crate) fn rejected_promise(cx: &mut JsContext<'_>, err: JsValue) -> JsResult<JsValue> {
    cx.root(err);
    let cap = Capability::new(cx)?;
    cap.reject_with(cx, err)
}

pub(crate) fn enqueue_native_microtask(cx: &mut JsContext<'_>, callback: ObjId) -> JsResult<()> {
    let (p_resolve, p_then) = with_state(cx, |_, s| {
        Ok((s.intrinsics.promise_resolve, s.intrinsics.promise_then))
    })?;
    let this = JsValue::from_obj(cx.vm.realm.promise_ctor);
    let resolved = cx.call(JsValue::from_obj(p_resolve), this, &[JsValue::UNDEFINED])?;
    cx.root(resolved);
    cx.call(JsValue::from_obj(p_then), resolved, &[JsValue::from_obj(callback)])?;
    Ok(())
}

pub(crate) fn with_state<R>(
    cx: &mut JsContext<'_>,
    f: impl FnOnce(&mut Vm, &mut WebGpuHostState) -> JsResult<R>,
) -> JsResult<R> {
    let state = cx
        .host
        .as_deref_mut()
        .and_then(|h| h.host_extension_mut(TypeId::of::<WebGpuHostState>()))
        .and_then(|a| a.downcast_mut::<WebGpuHostState>())
        .ok_or_else(|| cx.vm.type_error("no active WebGPU host state"))?;
    f(cx.vm, state)
}

#[inline]
pub(crate) fn arg(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

pub(crate) fn own(vm: &mut Vm, obj: ObjId, key: &str) -> JsValue {
    let key = vm.atoms.intern(key);
    match vm.get_own(obj, key) {
        Some((SlotValue::Data(v), _)) => v,
        _ => JsValue::UNDEFINED,
    }
}

pub(crate) fn prop(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<JsValue> {
    if obj.is_nullish() {
        return Ok(JsValue::UNDEFINED);
    }
    let atom = cx.vm.atoms.intern(key);
    let v = cx.get_v(obj, atom)?;
    cx.root(v);
    Ok(v)
}

pub(crate) fn method(vm: &mut Vm, proto: ObjId, name: &str, len: u16, cb: NativeCallback) {
    let function = vm.new_native_fn(name, len, cb, false);
    let key = vm.atoms.intern(name);
    vm.define_value(proto, key, JsValue::from_obj(function), PropFlags::HIDDEN);
}

pub(crate) fn accessor(
    vm: &mut Vm,
    proto: ObjId,
    name: &str,
    get: Option<NativeCallback>,
    set: Option<NativeCallback>,
) {
    let key = vm.atoms.intern(name);
    let flags = PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE);
    if let Some(cb) = get {
        let f = vm.new_native_fn(name, 0, cb, false);
        vm.define_accessor(proto, key, f, true, flags);
    }
    if let Some(cb) = set {
        let f = vm.new_native_fn(name, 1, cb, false);
        vm.define_accessor(proto, key, f, false, flags);
    }
}

pub(crate) fn define_readonly_field(vm: &mut Vm, obj: ObjId, name: &str, value: JsValue) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, value, PropFlags(PropFlags::ENUMERABLE));
}

pub(crate) fn define_data_field(vm: &mut Vm, obj: ObjId, name: &str, value: JsValue) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, value, PropFlags::DEFAULT);
}

pub(crate) fn dom_exception_val(vm: &mut Vm, name: &str, message: &str) -> JsValue {
    let global = vm.global;
    let dom_exc_ctor = own(vm, global, "DOMException").as_obj();
    let proto = dom_exc_ctor
        .and_then(|c| own(vm, c, "prototype").as_obj())
        .unwrap_or(vm.realm.error_protos[0]);
    let obj = vm.new_error_with_proto(proto, name, message);
    let name_val = vm.new_string(name);
    let msg_val = vm.new_string(message);
    define_data_field(vm, obj, "name", name_val);
    define_data_field(vm, obj, "message", msg_val);
    let code = match name {
        "IndexSizeError" => 1,
        "NotFoundError" => 8,
        "NotSupportedError" => 9,
        "InvalidStateError" => 11,
        "SyntaxError" => 12,
        "InvalidAccessError" => 15,
        "SecurityError" => 18,
        "AbortError" => 20,
        "QuotaExceededError" => 22,
        "DataCloneError" => 25,
        _ => 0,
    };
    define_data_field(vm, obj, "code", JsValue::from_i32(code));
    JsValue::from_obj(obj)
}

pub(crate) fn throw_dom_exception(vm: &mut Vm, name: &str, message: &str) -> JsException {
    JsException::Thrown(dom_exception_val(vm, name, message))
}

pub(crate) fn gpu_error_object(vm: &mut Vm, state: &WebGpuHostState, kind: GpuErrorKind, message: &str) -> JsValue {
    let class = match kind {
        GpuErrorKind::Validation => HostClass::GpuValidationError,
        GpuErrorKind::OutOfMemory => HostClass::GpuOutOfMemoryError,
        GpuErrorKind::Internal => HostClass::GpuInternalError,
    };
    let proto = state.proto(class);
    let obj = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    let msg = vm.new_string(message);
    let msg_key = vm.atoms.intern("message");
    vm.define_value(obj, msg_key, msg, PropFlags(PropFlags::ENUMERABLE));
    JsValue::from_obj(obj)
}

pub(crate) fn pipeline_error_object(vm: &mut Vm, state: &WebGpuHostState, reason: &str, message: &str) -> JsValue {
    let proto = state.proto(HostClass::GpuPipelineError);
    let obj = vm.new_error_with_proto(proto, "GPUPipelineError", message);
    let name_val = vm.new_string("GPUPipelineError");
    let msg_val = vm.new_string(message);
    let reason_val = vm.new_string(reason);
    define_data_field(vm, obj, "name", name_val);
    define_data_field(vm, obj, "message", msg_val);
    define_readonly_field(vm, obj, "reason", reason_val);
    JsValue::from_obj(obj)
}

pub(crate) fn opt_str(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<String>> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        return Ok(None);
    }
    Ok(Some(cx.to_string(v)?.to_string()))
}

pub(crate) fn opt_label(cx: &mut JsContext<'_>, obj: JsValue) -> JsResult<String> {
    Ok(opt_str(cx, obj, "label")?.unwrap_or_default())
}

pub(crate) fn opt_bool(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: bool) -> JsResult<bool> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default)
    } else {
        Ok(cx.vm.truthy(v))
    }
}

pub(crate) fn opt_u32(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: u32) -> JsResult<u32> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default)
    } else {
        cx.to_uint32(v)
    }
}

pub(crate) fn opt_u32_opt(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<u32>> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(None)
    } else {
        Ok(Some(cx.to_uint32(v)?))
    }
}

pub(crate) fn opt_i32(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: i32) -> JsResult<i32> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default)
    } else {
        cx.to_int32(v)
    }
}

pub(crate) fn to_u64_enforced(cx: &mut JsContext<'_>, v: JsValue, name: &str) -> JsResult<u64> {
    let n = cx.to_number(v)?;
    if !n.is_finite() || n < 0.0 || n > 9_007_199_254_740_991.0 {
        return Err(cx.vm.type_error(&format!("{name} must be a non-negative integer")));
    }
    Ok(n.trunc() as u64)
}

pub(crate) fn opt_u64(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: u64) -> JsResult<u64> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default)
    } else {
        to_u64_enforced(cx, v, key)
    }
}

pub(crate) fn opt_u64_opt(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<u64>> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(None)
    } else {
        Ok(Some(to_u64_enforced(cx, v, key)?))
    }
}

pub(crate) fn opt_f32(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: f32) -> JsResult<f32> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default)
    } else {
        Ok(cx.to_number(v)? as f32)
    }
}

pub(crate) fn opt_f64(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: f64) -> JsResult<f64> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() {
        Ok(default)
    } else {
        cx.to_number(v)
    }
}

/// Collects elements from a JS array, TypedArray, or iterable sequence into a `Vec<JsValue>`.
pub(crate) fn collect_sequence(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Vec<JsValue>> {
    if val.is_nullish() {
        return Ok(Vec::new());
    }
    if let Some(oid) = val.as_obj() {
        if let Some(elems) = cx.vm.dense_elements(oid) {
            let out: Vec<JsValue> = elems
                .iter()
                .map(|&v| if v.is_hole() { JsValue::UNDEFINED } else { v })
                .collect();
            for &v in &out {
                cx.root(v);
            }
            return Ok(out);
        }
    }
    let iter_fn = cx.get_v(val, Atom::SYM_ITERATOR)?;
    if cx.vm.is_callable(iter_fn) {
        let iter = cx.call(iter_fn, val, &[])?;
        cx.root(iter);
        let next_fn = cx.get_named(iter, "next")?;
        cx.root(next_fn);
        let mut out = Vec::new();
        loop {
            cx.vm.tick()?;
            let step = cx.call(next_fn, iter, &[])?;
            cx.root(step);
            let done = cx.get_named(step, "done")?;
            if cx.vm.truthy(done) {
                break;
            }
            let item = cx.get_named(step, "value")?;
            cx.root(item);
            out.push(item);
        }
        return Ok(out);
    }
    let len = cx.length_of(val)?;
    let mut out = Vec::with_capacity(len.min(1024));
    for i in 0..len {
        cx.vm.tick()?;
        let item = cx.get_index(val, i)?;
        cx.root(item);
        out.push(item);
    }
    Ok(out)
}

/// Element byte size for a TypedArray, or `1` for ArrayBuffer/DataView (used by `queue.writeBuffer`).
pub(crate) fn buffer_source_element_size(vm: &Vm, v: JsValue) -> Option<usize> {
    let oid = v.as_obj()?;
    match &vm.heap.obj(oid).kind {
        ObjectKind::ArrayBuffer { detached: false, .. } => Some(1),
        ObjectKind::DataView { .. } => Some(1),
        ObjectKind::TypedArray { kind, .. } => Some(kind.elem_size()),
        _ => None,
    }
}

/// Reads an object's own enumerable string keys and values (`Record<USVString, double>` for shader `constants`).
pub(crate) fn read_number_record(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Vec<(String, f64)>> {
    if val.is_nullish() {
        return Ok(Vec::new());
    }
    let Some(oid) = val.as_obj() else {
        return Err(cx.vm.type_error("constants must be an object"));
    };
    let keys = cx.vm.own_keys(oid);
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if cx.vm.atoms.is_symbol(key) || cx.vm.atoms.is_private(key) {
            continue;
        }
        let Some(flags) = cx.vm.own_flags(oid, key) else { continue };
        if !flags.enumerable() {
            continue;
        }
        let name = cx.vm.atoms.to_rc(key).to_string();
        let v = cx.get_prop(oid, key, val)?;
        let n = cx.to_number(v)?;
        if !n.is_finite() {
            return Err(cx.vm.type_error("pipeline constant must be a finite number"));
        }
        out.push((name, n));
    }
    Ok(out)
}

pub(crate) fn type_error_val(vm: &mut Vm, msg: &str) -> JsValue {
    JsValue::from_obj(vm.new_error(ErrorKind::TypeError, msg))
}
