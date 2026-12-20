//! The standard library: one module per global, installed into a new realm.

use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::PropFlags;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, NativeCallback, Vm};

mod array;
mod array_buffer;
pub(crate) mod array_fast;
mod array_iter;
pub(crate) mod async_driver;
pub(crate) mod atomics;
pub(crate) mod disposable;
pub(crate) mod resizable;
pub(crate) mod shadow_realm;
pub(crate) mod shared_buffer;
mod immutable;
mod json_raw;
mod json_stringify;
mod math_sum;
mod base64;
mod bigint;
mod collections;
mod date;
pub(crate) mod typed_array;
mod error;
pub(crate) mod function;
pub(crate) mod generator;
pub(crate) mod intl;
mod global;
pub(crate) mod iterator;
pub(crate) mod iterator_helpers;
mod iterator_more;
mod iterator_zip;
pub(crate) mod json;
pub(crate) mod in_place;
pub(crate) mod math;
mod set_methods;
pub(crate) mod promise;
pub(crate) mod normalize;
mod number;
pub(crate) mod object;
pub(crate) mod regexp;
mod regexp_legacy;
pub(crate) mod proxy;
mod string;
mod symbol;
pub(crate) mod temporal;
pub(crate) mod weak_ref;

pub(crate) fn install(vm: &mut Vm) {
    object::install(vm);
    proxy::install(vm);
    date::install(vm);
    function::install(vm);
    array::install(vm);
    string::install(vm);
    regexp::install(vm);
    regexp_legacy::install(vm);
    number::install(vm);
    bigint::install(vm);
    math::install(vm);
    json::install(vm);
    error::install(vm);
    promise::install(vm);
    symbol::install(vm);
    global::install(vm);
    iterator::install(vm);
    generator::install(vm);
    array_buffer::install(vm);
    shared_buffer::install(vm);
    typed_array::install(vm);
    atomics::install(vm);
    base64::install(vm);
    collections::install(vm);
    weak_ref::install(vm);
    async_driver::install(vm);
    disposable::install(vm);
    intl::install(vm);
    temporal::install(vm);
    shadow_realm::install(vm);
}

/// One row of a method table: name, `length`, implementation.
pub(crate) type MethodDef = (&'static str, u16, NativeCallback);

/// Defines built-in methods on `obj`: writable, configurable, not enumerable.
pub(crate) fn methods(vm: &mut Vm, obj: ObjId, defs: &[MethodDef]) {
    for &(name, length, f) in defs {
        let func = vm.new_native_fn(name, length, f, false);
        let key = vm.atoms.intern(name);
        vm.define_value(obj, key, JsValue::from_obj(func), PropFlags::HIDDEN);
    }
}

/// A global constructor `name` whose instances inherit from `proto`.
pub(crate) fn constructor(vm: &mut Vm, name: &str, length: u16, f: NativeCallback, proto: ObjId) -> ObjId {
    let ctor = vm.new_native_fn(name, length, f, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern(name);
    vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    ctor
}

/// A read-only, non-enumerable value property.
pub(crate) fn constant(vm: &mut Vm, obj: ObjId, name: &str, v: JsValue) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, v, PropFlags::NONE);
}

/// A getter-only accessor property.
pub(crate) fn getter(vm: &mut Vm, obj: ObjId, key: Atom, name: &str, f: NativeCallback) {
    let func = vm.new_native_fn(name, 0, f, false);
    vm.define_accessor(obj, key, func, true, PropFlags(PropFlags::CONFIGURABLE));
}

/// `get C[@@species]`, which returns `this`.
pub(crate) fn species(vm: &mut Vm, ctor: ObjId) {
    getter(vm, ctor, Atom::SYM_SPECIES, "get [Symbol.species]", |_, this, _| Ok(this));
}

/// The override in `SpeciesConstructor`, or `None` to use the intrinsic.
/// Callers keep a returned constructor rooted across subsequent user code.
fn species_override(
    cx: &mut JsContext,
    ctor: JsValue,
    invalid_ctor: &str,
    invalid_species: &str,
) -> JsResult<Option<JsValue>> {
    if ctor.is_undefined() {
        return Ok(None);
    }
    let Some(c) = ctor.as_obj() else { return Err(cx.vm.type_error(invalid_ctor)) };
    let value = cx.get_prop(c, Atom::SYM_SPECIES, ctor)?;
    if value.is_nullish() {
        Ok(None)
    } else if cx.is_constructor(value) {
        Ok(Some(value))
    } else {
        Err(cx.vm.type_error(invalid_species))
    }
}

/// Argument `i`, or `undefined` when the caller passed fewer.
#[inline]
pub(crate) fn arg(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

/// A relative index argument (`slice`, `at`, `splice`) clamped into
/// `0..=len`; `default` stands in for `undefined`.
pub(crate) fn relative_index(cx: &mut JsContext<'_>, v: JsValue, len: usize, default: usize) -> JsResult<usize> {
    if v.is_undefined() {
        return Ok(default);
    }
    let n = cx.to_integer(v)?;
    Ok(if n < 0.0 { (len as f64 + n).max(0.0) as usize } else { n.min(len as f64) as usize })
}

/// Slice arguments are coerced left to right against the original length.
fn slice_range(cx: &mut JsContext, args: &[JsValue], len: usize) -> JsResult<std::ops::Range<usize>> {
    let start = relative_index(cx, arg(args, 0), len, 0)?;
    let end = relative_index(cx, arg(args, 1), len, len)?;
    Ok(start..end)
}

/// The elements of an array-like value (`apply`, `Array.from`).
pub(crate) fn array_like_to_vec(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<Vec<JsValue>> {
    if let Some(o) = v.as_obj() {
        if let Some(elements) = cx.vm.dense_elements(o) {
            if !elements.iter().any(|e| e.is_hole()) {
                let items = elements.clone();
                cx.vm.temp_roots.extend_from_slice(&items);
                return Ok(items);
            }
        }
    }
    let len = cx.length_of(v)?;
    let mut out = Vec::with_capacity(len.min(1 << 16));
    for i in 0..len {
        cx.vm.tick()?;
        let e = cx.get_index(v, i)?;
        out.push(cx.root(e));
    }
    Ok(out)
}
