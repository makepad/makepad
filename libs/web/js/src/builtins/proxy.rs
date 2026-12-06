//! Proxy exotic internal methods (§10.5) and the Reflect namespace (§28.1).

use super::{arg, array_like_to_vec, methods, object::PropDesc, regexp::get_method};
use crate::atom::Atom;
use crate::error::{JsException, JsResult};
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};
use std::collections::HashSet;

pub const MAX_PROXY_DEPTH: usize = 128;

fn object(cx: &mut JsContext, v: JsValue) -> JsResult<ObjId> {
    v.as_obj().ok_or_else(|| cx.vm.type_error("Expected an object"))
}

fn prototype(cx: &mut JsContext, v: JsValue) -> JsResult<Option<ObjId>> {
    if v.is_null() { Ok(None) } else { object(cx, v).map(Some) }
}

fn proto_value(proto: Option<ObjId>) -> JsValue { proto.map_or(JsValue::NULL, JsValue::from_obj) }

fn create(cx: &mut JsContext, args: &[JsValue]) -> JsResult<ObjId> {
    let (Some(t), Some(h)) = (arg(args, 0).as_obj(), arg(args, 1).as_obj()) else {
        return Err(cx.vm.type_error("Cannot create proxy with a non-object as target or handler"));
    };
    let kind = ObjectKind::Proxy {
        target: Some(t), handler: Some(h), callable: cx.vm.is_callable(args[0]), constructable: cx.is_constructor(args[0]),
    };
    cx.vm.has_proxies = true;
    Ok(cx.vm.alloc_object(None, kind))
}

fn ctor(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Proxy constructor requires 'new'")); }
    create(cx, args).map(JsValue::from_obj)
}

fn revocable(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proxy = create(cx, args)?;
    let vm = &mut *cx.vm;
    let revoke = vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::ProxyRevoker(proxy));
    let name = vm.new_string("");
    let f = vm.heap.obj_mut(revoke);
    f.shape = vm.realm.fn_shape;
    f.slots = vec![SlotValue::Data(JsValue::from_i32(0)), SlotValue::Data(name)];
    let pair = vm.new_object();
    vm.define_value(pair, Atom::PROXY, JsValue::from_obj(proxy), PropFlags::DEFAULT);
    vm.define_value(pair, Atom::REVOKE, JsValue::from_obj(revoke), PropFlags::DEFAULT);
    Ok(JsValue::from_obj(pair))
}

pub(crate) fn revoke(vm: &mut Vm, revoker: ObjId, proxy: ObjId) {
    if let ObjectKind::Proxy { target, handler, .. } = &mut vm.heap.obj_mut(proxy).kind {
        *target = None;
        *handler = None;
        // An inactive revoker has the same call behavior as Function.prototype.
        let ObjectKind::NativeFn { func, .. } = vm.heap.obj(vm.realm.function_proto).kind else { unreachable!() };
        vm.heap.obj_mut(revoker).kind = ObjectKind::NativeFn { func, name: Atom::EMPTY, length: 0, is_ctor: false };
    }
}

struct Trap {
    target: ObjId,
    handler: JsValue,
    method: Option<JsValue>,
    key: JsValue,
}

impl Trap {
    fn target(&self) -> JsValue { JsValue::from_obj(self.target) }

    fn call(&self, cx: &mut JsContext, args: &[JsValue]) -> JsResult<JsValue> {
        // A JS trap re-enters the interpreter on the native stack.
        if cx.vm.native_depth >= crate::vm::MAX_NATIVE_DEPTH { return Err(cx.vm.range_error("Maximum call stack size exceeded")); }
        cx.vm.native_depth += 1;
        let result = cx.call(self.method.unwrap(), self.handler, args);
        cx.vm.native_depth -= 1;
        result.map(|v| cx.root(v))
    }

    fn boolean(&self, cx: &mut JsContext, args: &[JsValue]) -> JsResult<bool> {
        let v = self.call(cx, args)?;
        Ok(cx.vm.truthy(v))
    }
}

fn invariant(cx: &mut JsContext, trap: Atom) -> JsException {
    let name = cx.vm.atoms.to_rc(trap);
    cx.vm.type_error(&format!("Proxy '{name}' trap violated a target invariant"))
}

fn with_proxy_depth<T>(cx: &mut JsContext, proxy: ObjId, name: Atom, key: Option<Atom>, roots: &[JsValue],
    f: impl FnOnce(&mut JsContext, Trap) -> JsResult<T>) -> JsResult<T> {
    if cx.vm.proxy_depth >= MAX_PROXY_DEPTH { return Err(cx.vm.range_error("Maximum call stack size exceeded")); }
    cx.vm.tick()?;
    let ObjectKind::Proxy { target: Some(t), handler: Some(h), .. } = cx.vm.heap.obj(proxy).kind else {
        let name = cx.vm.atoms.to_rc(name);
        return Err(cx.vm.type_error(&format!("Cannot perform '{name}' on a proxy that has been revoked")));
    };
    cx.vm.proxy_depth += 1;
    let result = cx.with_roots(|cx| {
        cx.root(JsValue::from_obj(proxy));
        cx.root(JsValue::from_obj(t));
        let handler = cx.root(JsValue::from_obj(h));
        cx.vm.temp_roots.extend_from_slice(roots);
        let key = if let Some(k) = key {
            cx.root_atom(k);
            let v = cx.vm.atom_to_value(k);
            cx.root(v)
        } else { JsValue::UNDEFINED };
        let method = get_method(cx, handler, name)?.map(|v| cx.root(v));
        f(cx, Trap { target: t, handler, method, key })
    });
    cx.vm.proxy_depth -= 1;
    result
}

pub(crate) fn proxy_get_proto(cx: &mut JsContext, p: ObjId) -> JsResult<Option<ObjId>> {
    with_proxy_depth(cx, p, Atom::GET_PROTOTYPE_OF, None, &[], |cx, t| {
        if t.method.is_none() { return cx.mop_get_proto(t.target); }
        let result = t.call(cx, &[t.target()])?;
        let proto = prototype(cx, result)?;
        if !cx.mop_is_extensible(t.target)? && proto != cx.mop_get_proto(t.target)? {
            return Err(invariant(cx, Atom::GET_PROTOTYPE_OF));
        }
        Ok(proto)
    })
}

pub(crate) fn proxy_set_proto(cx: &mut JsContext, p: ObjId, proto: Option<ObjId>) -> JsResult<bool> {
    let v = proto_value(proto);
    with_proxy_depth(cx, p, Atom::SET_PROTOTYPE_OF, None, &[v], |cx, t| {
        if t.method.is_none() { return cx.mop_set_proto(t.target, proto); }
        let ok = t.boolean(cx, &[t.target(), v])?;
        if ok && !cx.mop_is_extensible(t.target)? && proto != cx.mop_get_proto(t.target)? {
            return Err(invariant(cx, Atom::SET_PROTOTYPE_OF));
        }
        Ok(ok)
    })
}

pub(crate) fn proxy_is_extensible(cx: &mut JsContext, p: ObjId) -> JsResult<bool> {
    with_proxy_depth(cx, p, Atom::IS_EXTENSIBLE, None, &[], |cx, t| {
        if t.method.is_none() { return cx.mop_is_extensible(t.target); }
        let ok = t.boolean(cx, &[t.target()])?;
        if ok != cx.mop_is_extensible(t.target)? { return Err(invariant(cx, Atom::IS_EXTENSIBLE)); }
        Ok(ok)
    })
}

pub(crate) fn proxy_prevent_extensions(cx: &mut JsContext, p: ObjId) -> JsResult<bool> {
    with_proxy_depth(cx, p, Atom::PREVENT_EXTENSIONS, None, &[], |cx, t| {
        if t.method.is_none() { return cx.mop_prevent_extensions(t.target); }
        let ok = t.boolean(cx, &[t.target()])?;
        if ok && cx.mop_is_extensible(t.target)? { return Err(invariant(cx, Atom::PREVENT_EXTENSIONS)); }
        Ok(ok)
    })
}

/// A trap can hide an own property only if it is configurable and its target is extensible.
fn check_hidden(cx: &mut JsContext, target: ObjId, desc: Option<PropDesc>, name: Atom) -> JsResult<()> {
    if let Some(d) = desc {
        if d.configurable == Some(false) || !cx.mop_is_extensible(target)? { return Err(invariant(cx, name)); }
    }
    Ok(())
}

pub(crate) fn proxy_get_own_prop(cx: &mut JsContext, p: ObjId, key: Atom) -> JsResult<Option<PropDesc>> {
    let name = Atom::GET_OWN_PROPERTY_DESCRIPTOR;
    with_proxy_depth(cx, p, name, Some(key), &[], |cx, t| {
        if t.method.is_none() { return cx.mop_get_own_prop(t.target, key); }
        let result = t.call(cx, &[t.target(), t.key])?;
        if !result.is_undefined() && !result.is_object() { return Err(invariant(cx, name)); }
        let current = cx.mop_get_own_prop(t.target, key)?;
        if result.is_undefined() {
            check_hidden(cx, t.target, current, name)?;
            return Ok(None);
        }
        if let Some(d) = current { d.root(cx); }
        let extensible = cx.mop_is_extensible(t.target)?;
        let d = PropDesc::from_js_object(cx, result)?.complete();
        if !PropDesc::is_compatible(cx.vm, extensible, d, current) ||
            d.configurable == Some(false) && !current.is_some_and(|c| c.configurable == Some(false) &&
                !(d.writable == Some(false) && c.writable == Some(true))) {
            return Err(invariant(cx, name));
        }
        Ok(Some(d))
    })
}

pub(crate) fn proxy_define_own_prop(cx: &mut JsContext, p: ObjId, key: Atom, d: PropDesc) -> JsResult<bool> {
    cx.with_roots(|cx| {
        d.root(cx);
        with_proxy_depth(cx, p, Atom::DEFINE_PROPERTY, Some(key), &[], |cx, t| {
            if t.method.is_none() { return cx.mop_define_own_prop(t.target, key, d); }
            let desc = d.to_js_object(cx.vm);
            if !t.boolean(cx, &[t.target(), t.key, desc])? { return Ok(false); }
            let current = cx.mop_get_own_prop(t.target, key)?;
            if let Some(c) = current { c.root(cx); }
            let extensible = cx.mop_is_extensible(t.target)?;
            if !PropDesc::is_compatible(cx.vm, extensible, d, current) ||
                d.configurable == Some(false) && !current.is_some_and(|c| c.configurable == Some(false)) ||
                d.writable == Some(false) && current.is_some_and(|c| c.configurable == Some(false) && c.writable == Some(true)) {
                return Err(invariant(cx, Atom::DEFINE_PROPERTY));
            }
            Ok(true)
        })
    })
}

pub(crate) fn proxy_has(cx: &mut JsContext, p: ObjId, key: Atom) -> JsResult<bool> {
    with_proxy_depth(cx, p, Atom::HAS, Some(key), &[], |cx, t| {
        if t.method.is_none() { return cx.mop_has(t.target, key); }
        let ok = t.boolean(cx, &[t.target(), t.key])?;
        if !ok {
            let d = cx.mop_get_own_prop(t.target, key)?;
            check_hidden(cx, t.target, d, Atom::HAS)?;
        }
        Ok(ok)
    })
}

pub(crate) fn proxy_get(cx: &mut JsContext, p: ObjId, key: Atom, receiver: JsValue) -> JsResult<JsValue> {
    with_proxy_depth(cx, p, Atom::GET, Some(key), &[receiver], |cx, t| {
        if t.method.is_none() { return cx.get_prop(t.target, key, receiver); }
        let v = t.call(cx, &[t.target(), t.key, receiver])?;
        if let Some(d) = cx.mop_get_own_prop(t.target, key)?.filter(|d| d.configurable == Some(false)) {
            if d.writable == Some(false) && !cx.vm.same_value(d.value.unwrap(), v) || d.get == Some(None) && !v.is_undefined() {
                return Err(invariant(cx, Atom::GET));
            }
        }
        Ok(v)
    })
}

pub(crate) fn proxy_set(cx: &mut JsContext, p: ObjId, key: Atom, v: JsValue, receiver: JsValue) -> JsResult<bool> {
    with_proxy_depth(cx, p, Atom::SET, Some(key), &[v, receiver], |cx, t| {
        if t.method.is_none() { return cx.set_prop(t.target, key, v, receiver); }
        if !t.boolean(cx, &[t.target(), t.key, v, receiver])? { return Ok(false); }
        if let Some(d) = cx.mop_get_own_prop(t.target, key)?.filter(|d| d.configurable == Some(false)) {
            if d.writable == Some(false) && !cx.vm.same_value(d.value.unwrap(), v) || d.set == Some(None) {
                return Err(invariant(cx, Atom::SET));
            }
        }
        Ok(true)
    })
}

pub(crate) fn proxy_delete(cx: &mut JsContext, p: ObjId, key: Atom) -> JsResult<bool> {
    with_proxy_depth(cx, p, Atom::DELETE_PROPERTY, Some(key), &[], |cx, t| {
        if t.method.is_none() { return cx.mop_delete(t.target, key); }
        let ok = t.boolean(cx, &[t.target(), t.key])?;
        if ok {
            let d = cx.mop_get_own_prop(t.target, key)?;
            check_hidden(cx, t.target, d, Atom::DELETE_PROPERTY)?;
        }
        Ok(ok)
    })
}

pub(crate) fn proxy_own_keys(cx: &mut JsContext, p: ObjId) -> JsResult<Vec<Atom>> {
    with_proxy_depth(cx, p, Atom::OWN_KEYS, None, &[], |cx, t| {
        if t.method.is_none() { return cx.mop_own_keys(t.target); }
        let list = t.call(cx, &[t.target()])?;
        object(cx, list)?;
        let len = cx.length_of(list)?;
        let mut keys = Vec::new();
        let mut unchecked = HashSet::new();
        for i in 0..len {
            cx.vm.tick()?;
            let v = cx.get_index(list, i)?;
            if !v.is_string() && !v.is_symbol() { return Err(cx.vm.type_error("Expected a string or symbol property key")); }
            let k = cx.to_property_key(v)?;
            keys.push(cx.root_atom(k));
            unchecked.insert(k);
            cx.vm.check_alloc(keys.len().saturating_mul(16))?;
        }
        if keys.len() != unchecked.len() { return Err(cx.vm.type_error("Duplicate proxy ownKeys entry")); }
        let extensible = cx.mop_is_extensible(t.target)?;
        let target_keys = cx.mop_own_keys(t.target)?;
        cx.root_atoms(&target_keys);
        let mut missing = false;
        for k in target_keys {
            cx.vm.tick()?;
            let fixed = cx.mop_get_own_prop(t.target, k)?.is_some_and(|d| d.configurable == Some(false));
            if !unchecked.remove(&k) && (fixed || !extensible) { missing = true; }
        }
        if missing || !extensible && !unchecked.is_empty() { return Err(invariant(cx, Atom::OWN_KEYS)); }
        Ok(keys)
    })
}

pub(crate) fn proxy_apply(cx: &mut JsContext, p: ObjId, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    with_proxy_depth(cx, p, Atom::APPLY, None, &[this], |cx, t| {
        if t.method.is_none() { return cx.call(t.target(), this, args); }
        let list = JsValue::from_obj(cx.vm.new_array(args.to_vec()));
        t.call(cx, &[t.target(), this, list])
    })
}

pub(crate) fn proxy_construct(cx: &mut JsContext, p: ObjId, args: &[JsValue], nt: JsValue) -> JsResult<JsValue> {
    with_proxy_depth(cx, p, Atom::CONSTRUCT, None, &[nt], |cx, t| {
        if t.method.is_none() { return cx.construct(t.target(), args, nt); }
        let list = JsValue::from_obj(cx.vm.new_array(args.to_vec()));
        let v = t.call(cx, &[t.target(), list, nt])?;
        object(cx, v)?;
        Ok(v)
    })
}

fn reflect_apply(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(a, 0);
    if !cx.vm.is_callable(target) { return Err(cx.vm.type_error("Reflect.apply target must be callable")); }
    object(cx, arg(a, 2))?;
    let list = array_like_to_vec(cx, a[2])?;
    cx.call(target, a[1], &list)
}

fn reflect_construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(a, 0);
    let nt = a.get(2).copied().unwrap_or(target);
    if !cx.is_constructor(target) || !cx.is_constructor(nt) { return Err(cx.vm.type_error("Expected a constructor")); }
    object(cx, arg(a, 1))?;
    let list = array_like_to_vec(cx, a[1])?;
    cx.construct(target, &list, nt)
}

fn target_key(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(ObjId, Atom)> {
    let obj = object(cx, arg(a, 0))?;
    let key = cx.to_property_key(arg(a, 1))?;
    Ok((obj, cx.root_atom(key)))
}

fn reflect_define(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (obj, key) = target_key(cx, a)?;
    let desc = PropDesc::from_js_object(cx, arg(a, 2))?;
    cx.mop_define_own_prop(obj, key, desc).map(JsValue::from_bool)
}

fn reflect_delete(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (obj, key) = target_key(cx, a)?;
    cx.mop_delete(obj, key).map(JsValue::from_bool)
}

fn reflect_get(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (obj, key) = target_key(cx, a)?;
    cx.get_prop(obj, key, a.get(2).copied().unwrap_or(a[0]))
}

fn reflect_descriptor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (obj, key) = target_key(cx, a)?;
    Ok(cx.mop_get_own_prop(obj, key)?.map_or(JsValue::UNDEFINED, |d| d.to_js_object(cx.vm)))
}

fn reflect_get_proto(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = object(cx, arg(a, 0))?;
    cx.mop_get_proto(obj).map(proto_value)
}

fn reflect_has(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (obj, key) = target_key(cx, a)?;
    cx.mop_has(obj, key).map(JsValue::from_bool)
}

fn reflect_extensible(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = object(cx, arg(a, 0))?;
    cx.mop_is_extensible(obj).map(JsValue::from_bool)
}

fn reflect_keys(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = object(cx, arg(a, 0))?;
    let keys = cx.mop_own_keys(obj)?.into_iter().map(|k| cx.vm.atom_to_value(k)).collect();
    Ok(JsValue::from_obj(cx.vm.new_array(keys)))
}

fn reflect_prevent(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = object(cx, arg(a, 0))?;
    cx.mop_prevent_extensions(obj).map(JsValue::from_bool)
}

fn reflect_set(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (obj, key) = target_key(cx, a)?;
    cx.set_prop(obj, key, arg(a, 2), a.get(3).copied().unwrap_or(a[0])).map(JsValue::from_bool)
}

fn reflect_set_proto(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let obj = object(cx, arg(a, 0))?;
    let proto = prototype(cx, arg(a, 1))?;
    cx.mop_set_proto(obj, proto).map(JsValue::from_bool)
}

pub(super) fn install(vm: &mut Vm) {
    let proxy = vm.new_native_fn("Proxy", 2, ctor, true);
    let name = vm.atoms.intern("Proxy");
    vm.define_value(vm.global, name, JsValue::from_obj(proxy), PropFlags::HIDDEN);
    methods(vm, proxy, &[("revocable", 2, revocable)]);
    let reflect = vm.new_object();
    let tag = vm.new_string("Reflect");
    vm.define_value(reflect, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    vm.define_value(vm.global, Atom::REFLECT, JsValue::from_obj(reflect), PropFlags::HIDDEN);
    methods(vm, reflect, &[
        ("apply", 3, reflect_apply), ("construct", 2, reflect_construct), ("defineProperty", 3, reflect_define),
        ("deleteProperty", 2, reflect_delete), ("get", 2, reflect_get), ("getOwnPropertyDescriptor", 2, reflect_descriptor),
        ("getPrototypeOf", 1, reflect_get_proto), ("has", 2, reflect_has), ("isExtensible", 1, reflect_extensible),
        ("ownKeys", 1, reflect_keys), ("preventExtensions", 1, reflect_prevent), ("set", 3, reflect_set),
        ("setPrototypeOf", 2, reflect_set_proto),
    ]);
}
