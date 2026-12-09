#![forbid(unsafe_code)]
//! What embedders ask of an object without naming `ObjectKind` (DOD-10B).
//!
//! `ObjectClass` tells the kinds embedders handle apart (structured clone,
//! buffer sources, callables); the constructors and accessors here, with
//! those in `object_api.rs`, cover every kind an embedder builds or reads,
//! so `ObjectKind`'s layout stays the engine's own. Every method is O(1).

use crate::object::ObjectKind;
use crate::regexp::CompiledRegExp;
use crate::value::{JsValue, ObjId};
use crate::vm::Vm;
use std::rc::Rc;

/// The kind of an object, as embedders tell objects apart. Kinds only the
/// engine handles (promises, generators, iterators, ...) are `Other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectClass {
    Ordinary,
    Array,
    /// A script function (`closure_func`).
    Closure,
    NativeFn,
    /// A bound function (`bound_fn_parts`).
    BoundFn,
    /// A proxy (`proxy_info`).
    Proxy,
    /// An error instance (its `name` and `message` are properties).
    Error,
    /// A `Date` (`date_value`).
    Date,
    /// A `RegExp` (`regexp_compiled`).
    RegExp,
    /// A `Map` (`collection_entries`).
    Map,
    /// A `Set` (`collection_entries`).
    Set,
    /// `new Number/String/Boolean` or `Object(symbol)` (`boxed_primitive`).
    BoxedPrimitive,
    /// An `ArrayBuffer` or `SharedArrayBuffer` (`array_buffer_raw`).
    ArrayBuffer,
    /// A typed array (`typed_array_info`).
    TypedArray,
    /// A `DataView` (`data_view_info`).
    DataView,
    /// A host wrapper (`host_data`).
    Host,
    Other,
}

impl Vm {
    /// The kind of `obj`.
    pub fn object_class(&self, obj: ObjId) -> ObjectClass {
        match &self.heap.obj(obj).kind {
            ObjectKind::Ordinary => ObjectClass::Ordinary,
            ObjectKind::Array { .. } => ObjectClass::Array,
            ObjectKind::Closure { .. } => ObjectClass::Closure,
            ObjectKind::NativeFn { .. } => ObjectClass::NativeFn,
            ObjectKind::BoundFn { .. } => ObjectClass::BoundFn,
            ObjectKind::Proxy { .. } => ObjectClass::Proxy,
            ObjectKind::Error => ObjectClass::Error,
            ObjectKind::Date(_) => ObjectClass::Date,
            ObjectKind::RegExp(_) => ObjectClass::RegExp,
            ObjectKind::Map(_) => ObjectClass::Map,
            ObjectKind::Set(_) => ObjectClass::Set,
            ObjectKind::BoxedPrimitive(_) => ObjectClass::BoxedPrimitive,
            ObjectKind::ArrayBuffer { .. } => ObjectClass::ArrayBuffer,
            ObjectKind::TypedArray { .. } => ObjectClass::TypedArray,
            ObjectKind::DataView { .. } => ObjectClass::DataView,
            ObjectKind::Host { .. } | ObjectKind::HostWithSlots(_) => ObjectClass::Host,
            _ => ObjectClass::Other,
        }
    }

    /// A plain object with prototype `proto` (`Object.create(proto)`).
    pub fn alloc_ordinary(&mut self, proto: Option<ObjId>) -> ObjId {
        self.alloc_object(proto, ObjectKind::Ordinary)
    }

    /// A `Date` of time value `time` (ms since the epoch, NaN if invalid),
    /// with the realm's prototype.
    pub fn alloc_date(&mut self, time: f64) -> ObjId {
        self.alloc_object(Some(self.realm.date_proto), ObjectKind::Date(time))
    }

    /// A `Date`'s time value.
    pub fn date_value(&self, obj: ObjId) -> Option<f64> {
        match self.heap.obj(obj).kind {
            ObjectKind::Date(time) => Some(time),
            _ => None,
        }
    }

    /// A boxed primitive (`new Number(1)`, `Object(sym)`) of `value` with
    /// prototype `proto`. A string value makes the object exotic, as for
    /// `new String`.
    pub fn alloc_boxed_primitive(&mut self, proto: Option<ObjId>, value: JsValue) -> ObjId {
        self.alloc_object(proto, ObjectKind::BoxedPrimitive(value))
    }

    /// A boxed primitive's value.
    pub fn boxed_primitive(&self, obj: ObjId) -> Option<JsValue> {
        match self.heap.obj(obj).kind {
            ObjectKind::BoxedPrimitive(value) => Some(value),
            _ => None,
        }
    }

    /// An empty `Map` with prototype `proto`.
    pub fn alloc_map(&mut self, proto: Option<ObjId>) -> ObjId {
        self.alloc_object(proto, ObjectKind::Map(Default::default()))
    }

    /// An empty `Set` with prototype `proto`.
    pub fn alloc_set(&mut self, proto: Option<ObjId>) -> ObjId {
        self.alloc_object(proto, ObjectKind::Set(Default::default()))
    }

    /// A `Map`'s or `Set`'s entries in insertion order; `None` marks a
    /// deleted entry. O(1); iterating is O(entries).
    pub fn collection_entries(&self, obj: ObjId) -> Option<&[Option<(JsValue, JsValue)>]> {
        match &self.heap.obj(obj).kind {
            ObjectKind::Map(data) | ObjectKind::Set(data) => Some(&data.entries),
            _ => None,
        }
    }

    /// A `Map`'s or `Set`'s live entry count.
    pub fn collection_size(&self, obj: ObjId) -> Option<usize> {
        match &self.heap.obj(obj).kind {
            ObjectKind::Map(data) | ObjectKind::Set(data) => Some(data.size),
            _ => None,
        }
    }

    /// A `RegExp`'s compiled program, with its `pattern` and `flags_str`.
    pub fn regexp_compiled(&self, obj: ObjId) -> Option<&Rc<CompiledRegExp>> {
        match &self.heap.obj(obj).kind {
            ObjectKind::RegExp(re) => Some(re),
            _ => None,
        }
    }

    /// A `RegExp` of `re` with the realm's prototype and `lastIndex` 0, as
    /// `new RegExp` makes.
    pub fn alloc_regexp(&mut self, re: Rc<CompiledRegExp>) -> ObjId {
        let proto = self.realm.regexp_proto;
        crate::builtins::regexp::instance(self, proto, re).as_obj().expect("a RegExp object")
    }
}
