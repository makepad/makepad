#![forbid(unsafe_code)]

//! Shared `makepad-js` binding helpers, Promise capabilities, DOMException construction,
//! and zero-copy byte-view extraction for `makepad-web-webgpu`.

use std::any::TypeId;
use std::rc::Rc;

use makepad_js::error::{ErrorKind, JsResult};
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, ObjectClass, PropFlags};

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

/// Read-only WebGPU properties. The receiver check is unconditional.
/// Required backing objects reject a missing entry. Optional ones expose
/// the same defaults as a released resource.
macro_rules! getters {
    ($vm:expr, $proto:expr, $class:ident, $mode:ident $objects:ident, |$js:ident, $item:ident| {
        $($name:literal => $read:expr,)+
    }) => {
        $(
            $crate::helpers::accessor($vm, $proto, $name, Some(|cx, this, _| {
                $crate::helpers::with_state(cx, |$js, state| {
                    let class = $crate::HostClass::$class;
                    let id = state.receiver_id($js, this, class)?;
                    let $item = getters!(@$mode $js, class, state.$objects.get(&id));
                    Ok($read)
                })
            }), None);
        )+
    };
    (@optional $vm:ident, $class:ident, $entry:expr) => { $entry };
    (@required $vm:ident, $class:ident, $entry:expr) => {
        $entry.ok_or_else(|| $vm.type_error(&format!("Invalid {}", $class.name())))?
    };
}
pub(crate) use getters;

/// GPUObjectBase.label. Keep the receiver class and the backing field together:
/// a queue, for example, stores its label on the same device as GPUDevice.label.
macro_rules! label_accessor {
    ($vm:expr, $state:expr, $class:ident, $objects:ident$(.$field:ident)+) => {{
        const CLASS: $crate::HostClass = $crate::HostClass::$class;
        $crate::helpers::accessor(
            $vm, $state.proto(CLASS), "label",
            Some(|cx, this, _| {
                $crate::helpers::with_state(cx, |vm, state| {
                    let id = state.receiver_id(vm, this, CLASS)?;
                    let label = state.$objects.get(&id).map_or("", |obj| obj$(.$field)+.as_str());
                    Ok(vm.new_string(label))
                })
            }),
            Some(|cx, this, args| {
                let text = cx.to_string($crate::helpers::arg(args, 0))?;
                $crate::helpers::with_state(cx, |vm, state| {
                    let id = state.receiver_id(vm, this, CLASS)?;
                    if let Some(obj) = state.$objects.get_mut(&id) {
                        obj$(.$field)+ = text.to_string();
                    }
                    Ok(makepad_js::JsValue::UNDEFINED)
                })
            }),
        )
    }};
}
pub(crate) use label_accessor;

/// Keeps `value` alive as long as host object `holder` (in one of its internal slots): a pass,
/// encoder, command buffer or bundle names the resources its commands use only by backend id,
/// which finalizing the resource's object would free.
pub(crate) fn retain(vm: &mut Vm, holder: JsValue, value: JsValue) {
    let (Some(h), Some(_)) = (holder.as_obj(), value.as_obj()) else { return };
    if let Some(slots) = vm.host_internal_mut(h) {
        if slots.last() != Some(&value) {
            slots.push(value);
        }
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
    let obj = vm.alloc_ordinary(Some(state.proto(kind.class())));
    let msg = vm.new_string(message);
    define_readonly_field(vm, obj, "message", msg);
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

/// Read a dictionary member once. Only undefined selects the default.
pub(crate) fn optional_member<T>(
    cx: &mut JsContext<'_>,
    obj: JsValue,
    key: &str,
    convert: impl FnOnce(&mut JsContext<'_>, JsValue) -> JsResult<T>,
) -> JsResult<Option<T>> {
    let v = prop(cx, obj, key)?;
    (!v.is_undefined()).then(|| convert(cx, v)).transpose()
}

pub(crate) fn opt_str(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<String>> {
    optional_member(cx, obj, key, |cx, v| Ok(cx.to_string(v)?.to_string()))
}

pub(crate) fn opt_label(cx: &mut JsContext<'_>, obj: JsValue) -> JsResult<String> {
    Ok(opt_str(cx, obj, "label")?.unwrap_or_default())
}

pub(crate) fn opt_bool(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: bool) -> JsResult<bool> {
    Ok(optional_member(cx, obj, key, |cx, v| Ok(cx.vm.truthy(v)))?.unwrap_or(default))
}

/// An `[EnforceRange] unsigned long` member (`GPUSize32`, `GPUIndex32`, flags, ...) of `obj`.
pub(crate) fn opt_u32(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: u32) -> JsResult<u32> {
    Ok(opt_u32_opt(cx, obj, key)?.unwrap_or(default))
}

pub(crate) fn opt_u32_opt(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<u32>> {
    optional_member(cx, obj, key, |cx, v| to_u32_enforced(cx, v, key))
}

/// A required `[EnforceRange] unsigned long` member: missing is a TypeError.
pub(crate) fn req_u32(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<u32> {
    opt_u32_opt(cx, obj, key)?.ok_or_else(|| cx.vm.type_error(&format!("Required member {key} is missing")))
}

/// WebIDL `[EnforceRange] unsigned long`: the integer part of a finite number in `0..=u32::MAX`.
pub(crate) fn to_u32_enforced(cx: &mut JsContext<'_>, v: JsValue, name: &str) -> JsResult<u32> {
    let n = cx.to_number(v)?.trunc();
    if !n.is_finite() || !(0.0..=f64::from(u32::MAX)).contains(&n) {
        return Err(cx.vm.type_error(&format!("{name} must be an integer in 0..=4294967295")));
    }
    Ok(n as u32)
}

/// WebIDL `[EnforceRange] long`: the integer part of a finite number in `i32::MIN..=i32::MAX`.
pub(crate) fn to_i32_enforced(cx: &mut JsContext<'_>, v: JsValue, name: &str) -> JsResult<i32> {
    let n = cx.to_number(v)?.trunc();
    if !n.is_finite() || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n) {
        return Err(cx.vm.type_error(&format!("{name} must be an integer in -2147483648..=2147483647")));
    }
    Ok(n as i32)
}

pub(crate) fn opt_i32(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: i32) -> JsResult<i32> {
    Ok(optional_member(cx, obj, key, |cx, v| cx.to_int32(v))?.unwrap_or(default))
}

pub(crate) fn to_u64_enforced(cx: &mut JsContext<'_>, v: JsValue, name: &str) -> JsResult<u64> {
    let n = cx.to_number(v)?.trunc();
    if !n.is_finite() || !(0.0..=9_007_199_254_740_991.0).contains(&n) {
        return Err(cx.vm.type_error(&format!("{name} must be a non-negative integer")));
    }
    Ok(n as u64)
}

pub(crate) fn opt_u64(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: u64) -> JsResult<u64> {
    Ok(opt_u64_opt(cx, obj, key)?.unwrap_or(default))
}

pub(crate) fn opt_u64_opt(cx: &mut JsContext<'_>, obj: JsValue, key: &str) -> JsResult<Option<u64>> {
    optional_member(cx, obj, key, |cx, v| to_u64_enforced(cx, v, key))
}

pub(crate) fn opt_f32(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: f32) -> JsResult<f32> {
    Ok(optional_member(cx, obj, key, |cx, v| Ok(cx.to_number(v)? as f32))?.unwrap_or(default))
}

pub(crate) fn opt_f64(cx: &mut JsContext<'_>, obj: JsValue, key: &str, default: f64) -> JsResult<f64> {
    Ok(optional_member(cx, obj, key, |cx, v| cx.to_number(v))?.unwrap_or(default))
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
    match vm.object_class(oid) {
        ObjectClass::ArrayBuffer => vm.as_bytes_view(v).map(|_| 1),
        ObjectClass::DataView => Some(1),
        ObjectClass::TypedArray => vm.typed_array_info(oid).map(|view| view.kind.elem_size()),
        _ => None,
    }
}

/// A WebIDL record snapshots keys, then checks each own descriptor just
/// before reading it. An earlier getter may have deleted or hidden this key.
pub(crate) fn record_entry(cx: &mut JsContext<'_>, obj: ObjId, key: Atom) -> JsResult<Option<(Rc<str>, JsValue)>> {
    if cx.vm.atoms.is_symbol(key) || cx.vm.atoms.is_private(key)
        || !cx.vm.own_flags(obj, key).is_some_and(|f| f.enumerable())
    {
        return Ok(None);
    }
    let name = cx.vm.atoms.to_rc(key);
    let value = cx.get_prop(obj, key, JsValue::from_obj(obj))?;
    Ok(Some((name, value)))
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
        let Some((name, v)) = record_entry(cx, oid, key)? else { continue };
        let n = cx.to_number(v)?;
        if !n.is_finite() {
            return Err(cx.vm.type_error("pipeline constant must be a finite number"));
        }
        out.push((name.to_string(), n));
    }
    Ok(out)
}

pub(crate) fn type_error_val(vm: &mut Vm, msg: &str) -> JsValue {
    JsValue::from_obj(vm.new_error(ErrorKind::TypeError, msg))
}
