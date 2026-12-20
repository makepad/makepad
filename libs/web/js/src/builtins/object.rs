//! `Object` and `Object.prototype` (ECMA-262 §20.1).

use super::{arg, constructor, methods};
use crate::atom::Atom;
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags, SlotValue};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

pub(super) fn install(vm: &mut Vm) {
    let proto = vm.realm.object_proto;
    let ctor = constructor(vm, "Object", 1, object_ctor, proto);
    vm.realm.object_ctor = ctor;
    methods(
        vm,
        ctor,
        &[
            ("fromEntries", 1, from_entries),
            ("groupBy", 2, group_by),
            ("getOwnPropertySymbols", 1, get_own_property_symbols),
            ("getOwnPropertyDescriptors", 1, get_own_property_descriptors),
            ("defineProperties", 2, define_properties),
            ("keys", 1, keys),
            ("values", 1, |cx, _, args| values_or_entries(cx, arg(args, 0), false)),
            ("entries", 1, |cx, _, args| values_or_entries(cx, arg(args, 0), true)),
            ("assign", 2, assign),
            ("create", 2, create),
            ("getPrototypeOf", 1, get_prototype_of),
            ("setPrototypeOf", 2, set_prototype_of),
            ("defineProperty", 3, define_property),
            ("getOwnPropertyDescriptor", 2, get_own_property_descriptor),
            ("getOwnPropertyNames", 1, get_own_property_names),
            ("freeze", 1, |cx, _, args| set_integrity(cx, arg(args, 0), true)),
            ("isFrozen", 1, |cx, _, args| test_integrity(cx, arg(args, 0), true)),
            ("seal", 1, |cx, _, args| set_integrity(cx, arg(args, 0), false)),
            ("isSealed", 1, |cx, _, args| test_integrity(cx, arg(args, 0), false)),
            ("preventExtensions", 1, prevent_extensions),
            ("isExtensible", 1, is_extensible),
            ("is", 2, is),
            ("hasOwn", 2, has_own),
        ],
    );
    methods(
        vm,
        proto,
        &[
            ("hasOwnProperty", 1, has_own_property),
            ("isPrototypeOf", 1, is_prototype_of),
            ("propertyIsEnumerable", 1, property_is_enumerable),
            ("toString", 0, to_string),
            ("toLocaleString", 0, to_locale_string),
            ("valueOf", 0, value_of),
            ("__defineGetter__", 2, |cx, this, args| define_legacy_accessor(cx, this, args, true)),
            ("__defineSetter__", 2, |cx, this, args| define_legacy_accessor(cx, this, args, false)),
            ("__lookupGetter__", 1, |cx, this, args| lookup_legacy_accessor(cx, this, args, true)),
            ("__lookupSetter__", 1, |cx, this, args| lookup_legacy_accessor(cx, this, args, false)),
        ],
    );
    let get = vm.new_native_fn("get __proto__", 0, proto_getter, false);
    let set = vm.new_native_fn("set __proto__", 1, proto_setter, false);
    vm.define_own(
        proto,
        Atom::PROTO,
        SlotValue::Accessor { get: Some(get), set: Some(set) },
        PropFlags(PropFlags::CONFIGURABLE),
    );
}

fn object_ctor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let default = cx.vm.realm.object_proto;
    let nt = cx.vm.native_new_target;
    // A subclass (`new.target` other than %Object%) gets an ordinary object
    // from its own prototype, whatever the argument.
    if nt.as_obj().is_some_and(|id| id != cx.vm.realm.object_ctor) {
        let proto = cx.prototype_for_new(nt, default)?;
        return Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary)));
    }
    let v = arg(args, 0);
    if v.is_nullish() {
        return Ok(JsValue::from_obj(cx.vm.new_object()));
    }
    Ok(JsValue::from_obj(cx.to_object(v)?))
}

/// The own enumerable string keys of `obj`, in property order.
pub(crate) fn enumerable_keys_cx(cx: &mut JsContext<'_>, obj: ObjId) -> JsResult<Vec<Atom>> {
    let keys = cx.mop_own_keys(obj)?;
    if !cx.vm.is_proxy(obj) && !cx.vm.is_module_ns(obj) {
        return Ok(keys.into_iter().filter(|k| !cx.vm.atoms.is_symbol(*k) &&
            cx.vm.own_flags(obj, *k).is_some_and(|f| f.enumerable())).collect());
    }
    cx.root_atoms(&keys);
    let mut result = Vec::new();
    for k in keys {
        if !cx.vm.atoms.is_symbol(k) && cx.mop_get_own_prop(obj, k)?.is_some_and(|d| d.enumerable == Some(true)) {
            result.push(k);
        }
    }
    Ok(result)
}

fn keys(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(arg(args, 0))?;
    cx.root(JsValue::from_obj(obj));
    let keys = enumerable_keys_cx(cx, obj)?;
    let names = keys.into_iter().map(|k| cx.vm.atom_to_value(k)).collect();
    Ok(JsValue::from_obj(cx.vm.new_array(names)))
}

fn values_or_entries(cx: &mut JsContext<'_>, arg: JsValue, entries: bool) -> JsResult<JsValue> {
    let obj = cx.to_object(arg)?;
    let receiver = cx.root(JsValue::from_obj(obj));
    let mut out = Vec::new();
    let keys = cx.mop_own_keys(obj)?;
    cx.root_atoms(&keys);
    for k in keys {
        cx.vm.tick()?;
        if cx.vm.atoms.is_symbol(k) || !cx.mop_get_own_prop(obj, k)?.is_some_and(|d| d.enumerable == Some(true)) {
            continue;
        }
        let mut v = cx.get_prop(obj, k, receiver)?;
        if entries {
            let name = cx.vm.atom_to_value(k);
            v = JsValue::from_obj(cx.vm.new_array(vec![name, v]));
        }
        out.push(cx.root(v));
    }
    Ok(JsValue::from_obj(cx.vm.new_array(out)))
}

fn assign(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_object(arg(args, 0))?;
    let target_val = cx.root(JsValue::from_obj(target));
    for &source in args.iter().skip(1) {
        if source.is_nullish() {
            continue;
        }
        let from = cx.to_object(source)?;
        let from_val = cx.root(JsValue::from_obj(from));
        let keys = cx.mop_own_keys(from)?;
        cx.root_atoms(&keys);
        for k in keys {
            cx.vm.tick()?;
            if !cx.mop_get_own_prop(from, k)?.is_some_and(|d| d.enumerable == Some(true)) {
                continue;
            }
            let v = cx.get_prop(from, k, from_val)?;
            let mark = cx.root_mark();
            cx.root(v);
            cx.set_or_throw(target_val, k, v)?;
            cx.root_reset(mark);
        }
    }
    Ok(target_val)
}

pub(super) fn plain_create(vm: &mut Vm, _: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let proto = arg(args, 0);
    if !arg(args, 1).is_undefined() || !(proto.is_null() || proto.is_object()) { return None; }
    Some(JsValue::from_obj(vm.alloc_object(proto.as_obj(), ObjectKind::Ordinary)))
}

pub(super) fn create(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proto = arg(args, 0);
    if !proto.is_object() && !proto.is_null() {
        return Err(cx.vm.type_error("Object prototype may only be an Object or null"));
    }
    let obj = cx.vm.alloc_object(proto.as_obj(), ObjectKind::Ordinary);
    let result = cx.root(JsValue::from_obj(obj));
    let props = arg(args, 1);
    if !props.is_undefined() { define_many(cx, obj, props)?; }
    Ok(result)
}

fn get_prototype_of(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    let proto = match v.as_obj() {
        Some(o) => cx.mop_get_proto(o)?,
        None if v.is_nullish() => return Err(cx.vm.type_error("Cannot convert undefined or null to object")),
        None => cx.vm.proto_of_primitive(v),
    };
    Ok(proto.map_or(JsValue::NULL, JsValue::from_obj))
}

/// Sets `obj`'s prototype unless it is immutable or the chain would become
/// circular.
pub(crate) fn ordinary_set_proto(vm: &mut Vm, obj: ObjId, proto: Option<ObjId>) -> bool {
    if vm.heap.obj(obj).proto() == proto { return true; }
    if !vm.heap.obj(obj).extensible() || vm.has_immutable_prototype(obj) { return false; }
    let mut cur = proto;
    while let Some(p) = cur {
        if p == obj { return false; }
        if vm.is_proxy(p) { break; }
        cur = vm.heap.obj(p).proto();
    }
    vm.set_object_proto(obj, proto);
    true
}

fn set_proto(cx: &mut JsContext<'_>, obj: ObjId, proto: JsValue) -> JsResult<()> {
    if cx.mop_set_proto(obj, proto.as_obj())? { return Ok(()); }
    let msg = if !cx.vm.is_proxy(obj) && cx.vm.heap.obj(obj).extensible() && !cx.vm.has_immutable_prototype(obj) {
        "Cyclic __proto__ value"
    } else { "Cannot set prototype" };
    Err(cx.vm.type_error(msg))
}

fn set_prototype_of(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (v, proto) = (arg(args, 0), arg(args, 1));
    if v.is_nullish() { return Err(cx.vm.type_error("Cannot convert undefined or null to object")); }
    if !proto.is_object() && !proto.is_null() {
        return Err(cx.vm.type_error("Object prototype may only be an Object or null"));
    }
    if let Some(o) = v.as_obj() {
        set_proto(cx, o, proto)?;
    }
    Ok(v)
}

fn proto_getter(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    get_prototype_of(cx, JsValue::UNDEFINED, &[this])
}

fn proto_setter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let proto = arg(args, 0);
    if this.is_nullish() { return Err(cx.vm.type_error("Cannot convert undefined or null to object")); }
    if let (Some(o), true) = (this.as_obj(), proto.is_object() || proto.is_null()) {
        set_proto(cx, o, proto)?;
    }
    Ok(JsValue::UNDEFINED)
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PropDesc {
    pub value: Option<JsValue>,
    pub writable: Option<bool>,
    pub get: Option<Option<ObjId>>,
    pub set: Option<Option<ObjId>>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl PropDesc {
    pub fn is_accessor(self) -> bool { self.get.is_some() || self.set.is_some() }
    pub fn is_data(self) -> bool { self.value.is_some() || self.writable.is_some() }
    pub fn is_generic(self) -> bool { !self.is_data() && !self.is_accessor() }

    pub fn data(value: JsValue) -> Self {
        Self { value: Some(value), writable: Some(true), enumerable: Some(true), configurable: Some(true), ..Self::default() }
    }

    pub fn root(self, cx: &mut JsContext<'_>) {
        if let Some(v) = self.value { cx.root(v); }
        for f in [self.get.flatten(), self.set.flatten()].into_iter().flatten() { cx.root(JsValue::from_obj(f)); }
    }

    pub fn from_slot(slot: SlotValue, flags: PropFlags) -> Self {
        let mut d = Self { enumerable: Some(flags.enumerable()), configurable: Some(flags.configurable()), ..Self::default() };
        match slot {
            SlotValue::Data(v) => { d.value = Some(v); d.writable = Some(flags.writable()); }
            SlotValue::Accessor { get, set } => { d.get = Some(get); d.set = Some(set); }
        }
        d
    }

    /// Fill absent fields from a compatible existing descriptor, or the specification defaults.
    fn overlay(mut self, old: Self) -> Self {
        if self.is_accessor() || (self.is_generic() && old.is_accessor()) {
            self.get = self.get.or(old.get).or(Some(None));
            self.set = self.set.or(old.set).or(Some(None));
        } else {
            self.value = self.value.or(old.value).or(Some(JsValue::UNDEFINED));
            self.writable = self.writable.or(old.writable).or(Some(false));
        }
        self.enumerable = self.enumerable.or(old.enumerable).or(Some(false));
        self.configurable = self.configurable.or(old.configurable).or(Some(false));
        self
    }

    pub fn complete(self) -> Self { self.overlay(Self::default()) }

    pub fn to_js_object(self, vm: &mut Vm) -> JsValue {
        let obj = vm.new_object();
        let accessor = |f: Option<ObjId>| f.map_or(JsValue::UNDEFINED, JsValue::from_obj);
        for (k, v) in [(Atom::VALUE, self.value), (Atom::WRITABLE, self.writable.map(JsValue::from_bool)),
            (Atom::GET, self.get.map(accessor)), (Atom::SET, self.set.map(accessor)),
            (Atom::ENUMERABLE, self.enumerable.map(JsValue::from_bool)), (Atom::CONFIGURABLE, self.configurable.map(JsValue::from_bool))] {
            if let Some(v) = v { vm.define_value(obj, k, v, PropFlags::DEFAULT); }
        }
        JsValue::from_obj(obj)
    }

    pub fn from_js_object(cx: &mut JsContext<'_>, desc: JsValue) -> JsResult<Self> {
        let obj = desc.as_obj().ok_or_else(|| cx.vm.type_error("Property description must be an object"))?;
        cx.root(desc);
        let field = |cx: &mut JsContext<'_>, key| -> JsResult<Option<JsValue>> {
            if !cx.mop_has(obj, key)? { return Ok(None); }
            let v = cx.get_prop(obj, key, desc)?;
            Ok(Some(cx.root(v)))
        };
        let accessor = |cx: &mut JsContext<'_>, key| -> JsResult<Option<Option<ObjId>>> {
            let v = field(cx, key)?;
            if v.is_some_and(|v| !v.is_undefined() && !cx.vm.is_callable(v)) {
                return Err(cx.vm.type_error("Getter or setter must be a function"));
            }
            Ok(v.map(|v| v.as_obj()))
        };
        let d = Self {
            enumerable: field(cx, Atom::ENUMERABLE)?.map(|v| cx.vm.truthy(v)),
            configurable: field(cx, Atom::CONFIGURABLE)?.map(|v| cx.vm.truthy(v)),
            value: field(cx, Atom::VALUE)?,
            writable: field(cx, Atom::WRITABLE)?.map(|v| cx.vm.truthy(v)),
            get: accessor(cx, Atom::GET)?,
            set: accessor(cx, Atom::SET)?,
        };
        if d.is_accessor() && d.is_data() {
            return Err(cx.vm.type_error("Invalid property descriptor: both accessor and value or writable"));
        }
        Ok(d)
    }

    pub fn is_compatible(vm: &Vm, extensible: bool, d: Self, current: Option<Self>) -> bool {
        let Some(old) = current else { return extensible };
        if old.configurable == Some(true) { return true; }
        if d.configurable == Some(true) || (d.enumerable.is_some() && d.enumerable != old.enumerable) { return false; }
        if d.is_accessor() {
            return old.is_accessor() && (d.get.is_none() || d.get == old.get) && (d.set.is_none() || d.set == old.set);
        }
        if !d.is_data() { return true; }
        old.is_data() && (old.writable == Some(true) || (d.writable != Some(true)
            && d.value.is_none_or(|v| vm.same_value(v, old.value.unwrap()))))
    }
}

pub(crate) fn ordinary_define_own_prop(cx: &mut JsContext<'_>, obj: ObjId, key: Atom, mut d: PropDesc) -> JsResult<bool> {
    if let Some(index) = cx.vm.typed_index(obj, key) {
        let Some(i) = index else { return Ok(false) };
        // An element on an immutable buffer is `{writable: false, configurable: false}`
        // and only takes the value it has.
        let mutable = !cx.vm.immutable_view(obj);
        if d.is_accessor() || d.enumerable == Some(false) || [d.writable, d.configurable].contains(&Some(!mutable)) { return Ok(false); }
        match d.value {
            // `TypedArraySetElement`: a BigInt kind takes a BigInt.
            Some(v) if mutable => cx.typed_set(obj, Some(i), v)?,
            Some(v) => {
                let old = cx.vm.typed_get(obj, i).unwrap_or(JsValue::UNDEFINED);
                return Ok(cx.vm.same_value(v, old));
            }
            None => {}
        }
        return Ok(true);
    }
    if let Some(v) = d.value { d.value = Some(cx.array_length_value(obj, key, v)?); }
    let old = cx.vm.get_own(obj, key).map(|(slot, flags)| PropDesc::from_slot(slot, flags));
    if !PropDesc::is_compatible(cx.vm, cx.vm.heap.obj(obj).extensible(), d, old) { return Ok(false); }
    let d = d.overlay(old.unwrap_or_default());
    let mut flags = 0;
    if d.configurable == Some(true) { flags |= PropFlags::CONFIGURABLE; }
    if d.enumerable == Some(true) { flags |= PropFlags::ENUMERABLE; }
    if d.writable == Some(true) { flags |= PropFlags::WRITABLE; }
    let slot = if d.is_accessor() { SlotValue::Accessor { get: d.get.flatten(), set: d.set.flatten() } }
        else { SlotValue::Data(d.value.unwrap()) };
    Ok(cx.vm.define_own(obj, key, slot, PropFlags(flags)))
}

impl JsContext<'_> {
    /// `CreateDataPropertyOrThrow(obj, key, value)`.
    pub fn create_data_property_or_throw(&mut self, obj: ObjId, key: Atom, value: JsValue) -> JsResult<()> {
        let d = PropDesc { value: Some(value), writable: Some(true), enumerable: Some(true), configurable: Some(true), get: None, set: None };
        define_or_throw(self, obj, key, d)
    }
}

fn define_or_throw(cx: &mut JsContext<'_>, obj: ObjId, key: Atom, d: PropDesc) -> JsResult<()> {
    if cx.mop_define_own_prop(obj, key, d)? { return Ok(()); }
    let name = cx.vm.atoms.to_rc(key);
    Err(cx.vm.type_error(&format!("Cannot redefine property: {name}")))
}

fn define_property(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(args, 0);
    let Some(obj) = target.as_obj() else {
        return Err(cx.vm.type_error("Object.defineProperty called on non-object"));
    };
    let key = cx.to_property_key(arg(args, 1))?;
    cx.root_atom(key);
    let desc = PropDesc::from_js_object(cx, arg(args, 2))?;
    define_or_throw(cx, obj, key, desc)?;
    Ok(target)
}

fn get_own_property_descriptor(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(arg(args, 0))?;
    cx.root(JsValue::from_obj(obj));
    let Some(key) = cx.property_key_for(obj, arg(args, 1), true)? else { return Ok(JsValue::UNDEFINED) };
    Ok(cx.mop_get_own_prop(obj, key)?.map_or(JsValue::UNDEFINED, |d| d.to_js_object(cx.vm)))
}

fn get_own_property_names(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(arg(args, 0))?;
    let keys: Vec<Atom> = cx.mop_own_keys(obj)?.into_iter().filter(|k| !cx.vm.atoms.is_symbol(*k)).collect();
    let names = keys.into_iter().map(|k| cx.vm.atom_to_value(k)).collect();
    Ok(JsValue::from_obj(cx.vm.new_array(names)))
}

/// Clears `clear` from the flags of every own property (and the writable bit
/// of data properties when `freeze`), and makes the object non-extensible.
pub(crate) fn lock(vm: &mut Vm, obj: ObjId, freeze: bool) {
    if freeze {
        unmap_arguments(vm, obj);
    }
    if matches!(vm.heap.obj(obj).kind, ObjectKind::Closure { .. }) {
        let shape_id = vm.heap.obj(obj).shape();
        if let Some(i) = vm.heap.shapes.get(shape_id).find(Atom::PROTOTYPE) {
            if vm.heap.obj(obj).get_slot_raw(i).is_hole() {
                vm.materialize_fn_prototype(obj, i);
            }
        }
    }
    let dict = vm.to_dictionary(obj);
    let count = vm.heap.shapes.get(dict).props.len();
    for i in 0..count {
        let prop = &vm.heap.shapes.get(dict).props[i];
        if vm.atoms.is_private(prop.atom) { continue; }
        let mut flags = prop.flags.0 & !PropFlags::CONFIGURABLE;
        if freeze {
            flags &= !PropFlags::WRITABLE;
            vm.index_guards |= prop.atom.as_index().is_some();
        }
        vm.heap.shapes.dict_set_flags(dict, i, PropFlags(flags));
    }
    vm.heap.obj_mut(obj).set_extensible(false);
    if freeze {
        if let Some(array) = vm.array_data_mut(obj) {
            array.length_writable = false;
        }
    }
    vm.slots_changed(obj);
}

/// Freezing a mapped `arguments` object fixes each index at its
/// parameter's current value and ends the links.
fn unmap_arguments(vm: &mut Vm, obj: ObjId) {
    let ObjectKind::Arguments(map) = &vm.heap.obj(obj).kind else { return };
    let keys: Vec<Atom> =
        (0..map.len()).filter(|&i| map[i].is_some()).filter_map(|i| Atom::from_index(i as u32)).collect();
    let live: Vec<_> = keys.iter().map(|&k| (k, vm.get_own(obj, k))).collect();
    if let ObjectKind::Arguments(map) = &mut vm.heap.obj_mut(obj).kind {
        map.clear();
    }
    for (key, prop) in live {
        if let Some((value, flags)) = prop {
            vm.define_own(obj, key, value, flags);
        }
    }
}

fn has_typed_elements(vm: &Vm, obj: ObjId) -> bool {
    matches!(vm.heap.obj(obj).kind, ObjectKind::TypedArray { buffer, len: 1.., .. } if vm.buffer_len(buffer).is_some())
}

fn is_locked(vm: &Vm, obj: ObjId, frozen: bool) -> bool {
    let o = vm.heap.obj(obj);
    if o.extensible() || has_typed_elements(vm, obj) {
        return false;
    }
    if let Some(array) = vm.array_data(obj) {
        if (frozen && array.length_writable) || array.elements.iter().any(|v| !v.is_hole()) {
            return false;
        }
    }
    vm.heap.shapes.get(o.shape()).props.iter().all(|p| vm.atoms.is_private(p.atom) || (!p.flags.configurable() && !(frozen && p.flags.writable())))
}

fn set_integrity(cx: &mut JsContext<'_>, v: JsValue, frozen: bool) -> JsResult<JsValue> {
    let Some(o) = v.as_obj() else { return Ok(v) };
    let nonempty_view = has_typed_elements(cx.vm, o);
    let prevented = cx.mop_prevent_extensions(o)?;
    if nonempty_view {
        let message = if frozen { "Cannot freeze a nonempty typed array" } else { "Cannot seal a nonempty typed array" };
        return Err(cx.vm.type_error(message));
    }
    if !prevented { return Err(cx.vm.type_error("Cannot prevent extensions")); }
    if !cx.vm.is_proxy(o) && !cx.vm.is_module_ns(o) {
        lock(cx.vm, o, frozen);
        return Ok(v);
    }
    let keys = cx.mop_own_keys(o)?;
    cx.root_atoms(&keys);
    for k in keys {
        cx.vm.tick()?;
        let mut d = PropDesc { configurable: Some(false), ..PropDesc::default() };
        if frozen {
            let Some(current) = cx.mop_get_own_prop(o,k)? else { continue };
            if current.is_data() { d.writable = Some(false); }
        }
        define_or_throw(cx, o, k, d)?;
    }
    Ok(v)
}

fn test_integrity(cx: &mut JsContext<'_>, v: JsValue, frozen: bool) -> JsResult<JsValue> {
    let Some(o) = v.as_obj() else { return Ok(JsValue::TRUE) };
    if !cx.vm.is_proxy(o) && !cx.vm.is_module_ns(o) { return Ok(JsValue::from_bool(is_locked(cx.vm, o, frozen))); }
    if cx.mop_is_extensible(o)? { return Ok(JsValue::FALSE); }
    let keys = cx.mop_own_keys(o)?;
    cx.root_atoms(&keys);
    for k in keys {
        cx.vm.tick()?;
        if cx.mop_get_own_prop(o,k)?.is_some_and(|d| d.configurable == Some(true) || frozen && d.writable == Some(true)) {
            return Ok(JsValue::FALSE);
        }
    }
    Ok(JsValue::TRUE)
}

fn prevent_extensions(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if let Some(o) = arg(args, 0).as_obj() {
        if !cx.mop_prevent_extensions(o)? { return Err(cx.vm.type_error("Cannot prevent extensions")); }
    }
    Ok(arg(args, 0))
}

fn is_extensible(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let Some(o) = arg(args, 0).as_obj() else { return Ok(JsValue::FALSE) };
    Ok(JsValue::from_bool(cx.mop_is_extensible(o)?))
}

pub(super) fn is(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_bool(cx.vm.same_value(arg(args, 0), arg(args, 1))))
}

fn has_own(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(arg(args, 0))?;
    cx.root(JsValue::from_obj(obj));
    let Some(key) = cx.property_key_for(obj, arg(args, 1), true)? else { return Ok(JsValue::FALSE) };
    Ok(JsValue::from_bool(cx.mop_get_own_prop(obj, key)?.is_some()))
}

pub(super) fn plain_has_own_property(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> Option<JsValue> {
    let obj = this.as_obj()?;
    // Exotic descriptors can trap or read mapped arguments on the VM stack.
    let o = vm.heap.obj(obj);
    if o.is_exotic() && !matches!(o.kind, ObjectKind::Array(_)) { return None; }
    let key = arg(args, 0).lookup_key(&vm.heap, &vm.atoms)?;
    Some(JsValue::from_bool(key.is_some_and(|k| vm.own_flags(obj, k).is_some())))
}

pub(super) fn has_own_property(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let k = cx.to_primitive(arg(args, 0), crate::value::Hint::String)?;
    let obj = cx.to_object(this)?;
    cx.root(JsValue::from_obj(obj));
    let Some(key) = cx.property_key_for(obj, k, true)? else { return Ok(JsValue::FALSE) };
    Ok(JsValue::from_bool(cx.mop_get_own_prop(obj, key)?.is_some()))
}

fn is_prototype_of(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let Some(o) = arg(args, 0).as_obj() else { return Ok(JsValue::FALSE) };
    let me = cx.to_object(this)?;
    cx.root(JsValue::from_obj(me));
    Ok(JsValue::from_bool(cx.prototype_chain_contains(o, me)?))
}

fn property_is_enumerable(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let k = cx.to_primitive(arg(args, 0), crate::value::Hint::String)?;
    let obj = cx.to_object(this)?;
    cx.root(JsValue::from_obj(obj));
    let Some(key) = cx.property_key_for(obj, k, true)? else { return Ok(JsValue::FALSE) };
    Ok(JsValue::from_bool(cx.mop_get_own_prop(obj, key)?.is_some_and(|d| d.enumerable == Some(true))))
}

pub(super) fn to_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let tag = if this.is_undefined() {
        "Undefined".to_string()
    } else if this.is_null() {
        "Null".to_string()
    } else {
        let is_array = cx.mop_is_array(this)?;
        let custom = cx.get_v(this, Atom::SYM_TO_STRING_TAG)?;
        if custom.is_string() {
            cx.to_string(custom)?.to_string()
        } else {
            let builtin = match this.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
                _ if is_array => "Array",
                _ if cx.vm.is_callable(this) => "Function",
                Some(ObjectKind::Error) => "Error",
                Some(ObjectKind::Arguments(_)) => "Arguments",
                Some(ObjectKind::RegExp(_)) => "RegExp",
                Some(ObjectKind::Date(_)) => "Date",
                Some(ObjectKind::ArrayBuffer(_)) => "ArrayBuffer",
                Some(ObjectKind::DataView{..}) => "DataView",
                Some(ObjectKind::TypedArray{kind,..}) => kind.name(),
                Some(ObjectKind::BoxedPrimitive(p)) if p.is_string() => "String",
                Some(ObjectKind::BoxedPrimitive(p)) if p.is_number() => "Number",
                Some(ObjectKind::BoxedPrimitive(p)) if p.is_bool() => "Boolean",
                Some(_) => "Object",
                None if this.is_string() => "String",
                None if this.is_number() => "Number",
                None if this.is_bool() => "Boolean",
                None => "Object",
            };
            builtin.to_string()
        }
    };
    Ok(cx.vm.new_string(&format!("[object {tag}]")))
}

/// `Invoke(this, "toString")` (§20.1.3.5): the result is not coerced.
fn to_locale_string(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    let f = cx.get_v(this, Atom::TO_STRING)?;
    cx.call(f, this, &[])
}

/// Annex B `__defineGetter__` / `__defineSetter__` (§B.2.2.2-3).
fn define_legacy_accessor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_getter: bool) -> JsResult<JsValue> {
    let obj = cx.to_object(this)?;
    cx.root(JsValue::from_obj(obj));
    let f = arg(args, 1);
    let Some(fid) = f.as_obj().filter(|_| cx.vm.is_callable(f)) else {
        return Err(cx.vm.type_error("Object.prototype.__define[GS]etter__: Expecting function"));
    };
    let key = cx.to_property_key(arg(args, 0))?;
    cx.root_atom(key);
    let mut desc = PropDesc { enumerable: Some(true), configurable: Some(true), ..PropDesc::default() };
    if is_getter { desc.get = Some(Some(fid)) } else { desc.set = Some(Some(fid)) }
    define_or_throw(cx, obj, key, desc)?;
    Ok(JsValue::UNDEFINED)
}

/// Annex B `__lookupGetter__` / `__lookupSetter__` (§B.2.2.4-5): the first
/// own property along the prototype chain decides.
fn lookup_legacy_accessor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], is_getter: bool) -> JsResult<JsValue> {
    let obj = cx.to_object(this)?;
    cx.root(JsValue::from_obj(obj));
    let key = cx.to_property_key(arg(args, 0))?;
    cx.root_atom(key);
    let mut cur = Some(obj);
    while let Some(o) = cur {
        cx.vm.tick()?;
        if let Some(d) = cx.mop_get_own_prop(o, key)? {
            let f = if is_getter { d.get } else { d.set };
            return Ok(f.flatten().map_or(JsValue::UNDEFINED, JsValue::from_obj));
        }
        cur = cx.mop_get_proto(o)?;
        if let Some(p) = cur { cx.root(JsValue::from_obj(p)); }
    }
    Ok(JsValue::UNDEFINED)
}

fn value_of(cx: &mut JsContext<'_>, this: JsValue, _args: &[JsValue]) -> JsResult<JsValue> {
    Ok(JsValue::from_obj(cx.to_object(this)?))
}

fn define_many(cx: &mut JsContext<'_>, target: ObjId, props: JsValue) -> JsResult<()> {
    let props = cx.to_object(props)?;
    let source = cx.root(JsValue::from_obj(props));
    let keys = cx.mop_own_keys(props)?;
    cx.root_atoms(&keys);
    let mut definitions = Vec::new();
    for key in keys {
        cx.vm.tick()?;
        if cx.mop_get_own_prop(props, key)?.is_some_and(|d| d.enumerable == Some(true)) {
            let desc = cx.get_prop(props, key, source)?;
            cx.root(desc);
            definitions.push((key, PropDesc::from_js_object(cx, desc)?));
        }
    }
    for (key, fields) in definitions {
        cx.vm.tick()?;
        define_or_throw(cx, target, key, fields)?;
    }
    Ok(())
}

fn define_properties(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = arg(args, 0);
    let Some(obj) = target.as_obj() else { return Err(cx.vm.type_error("Expected an object")); };
    define_many(cx, obj, arg(args,1))?;
    Ok(target)
}

fn get_own_property_symbols(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(arg(args,0))?;
    let mut symbols = Vec::new();
    for k in cx.mop_own_keys(obj)? {
        cx.vm.tick()?;
        if cx.vm.atoms.is_symbol(k) { symbols.push(cx.vm.atom_to_value(k)); }
    }
    Ok(JsValue::from_obj(cx.vm.new_array(symbols)))
}

fn get_own_property_descriptors(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let obj = cx.to_object(arg(args,0))?;
    cx.root(JsValue::from_obj(obj));
    let out = cx.vm.new_object();
    cx.root(JsValue::from_obj(out));
    let keys = cx.mop_own_keys(obj)?;
    cx.root_atoms(&keys);
    for k in keys {
        cx.vm.tick()?;
        let Some(d) = cx.mop_get_own_prop(obj, k)? else { continue };
        let v = d.to_js_object(cx.vm);
        cx.vm.define_value(out, k, v, PropFlags::DEFAULT);
    }
    Ok(JsValue::from_obj(out))
}

fn from_entries(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let out = cx.vm.new_object();
    let value = cx.root(JsValue::from_obj(out));
    let items = arg(args,0);
    let method = cx.get_v(items,Atom::SYM_ITERATOR)?;
    super::iterator::consume(cx,items,method,|cx,entry,_| {
        if !entry.is_object() { return Err(cx.vm.type_error("Iterator value is not an entry object")); }
        let k = cx.get_index(entry,0)?;
        cx.root(k);
        let v = cx.get_index(entry,1)?;
        cx.root(v);
        let key = cx.to_property_key(k)?;
        cx.vm.define_value(out,key,v,PropFlags::DEFAULT);
        Ok(())
    })?;
    Ok(value)
}

fn group_by(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let items = arg(args,0);
    let callback = arg(args,1);
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("Expected a callable group selector")); }
    let out = cx.vm.alloc_object(None,ObjectKind::Ordinary);
    let value = cx.root(JsValue::from_obj(out));
    let method = cx.get_v(items,Atom::SYM_ITERATOR)?;
    super::iterator::consume(cx,items,method,|cx,elem,i| {
        let k = cx.call(callback,JsValue::UNDEFINED,&[elem,JsValue::number(i as f64)])?;
        let key = cx.to_property_key(k)?;
        let arr = match cx.vm.get_own(out,key) {
            Some((SlotValue::Data(v),_)) => v.as_obj().unwrap(),
            _ => {
                let arr = cx.vm.new_array(Vec::new());
                cx.vm.define_value(out,key,JsValue::from_obj(arr),PropFlags::DEFAULT);
                arr
            }
        };
        cx.vm.push_literal_item(arr,elem)
    })?;
    Ok(value)
}
