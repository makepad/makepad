//! Inline/overflow property slot storage and `shape_flags` helpers for `JsObject`.

use crate::atom::Atom;
use crate::builtins::{object::{self, PropDesc}, proxy};
use crate::error::JsResult;
use crate::gc::AccessorPair;
use crate::object::{JsObject, ObjectKind, SlotValue};
use crate::shape::ShapeTable;
use crate::value::{JsValue, ObjId, ShapeId, StrId, UpvalueId};
use crate::vm::{JsContext, Vm};

/// Cold payload of `ObjectKind::ModuleNamespace`, boxed out of `ObjectKind`.
pub struct ModuleNamespaceData {
    pub module: crate::module::ModuleId,
    pub exports: Vec<(Atom, UpvalueId)>,
    pub deferred: bool,
}

/// Cold payload of `ObjectKind::RegExpStringIterator`, boxed out of `ObjectKind`.
#[derive(Clone)]
pub struct RegExpIterData {
    pub regexp: ObjId,
    pub string: StrId,
    pub global: bool,
    pub full_unicode: bool,
    pub done: bool,
}

/// Ordered entries retain their positions after deletion so existing cursors stay valid.
#[derive(Clone, Default)]
pub struct MapData {
    pub entries: Vec<Option<(JsValue, JsValue)>>,
    pub buckets: std::collections::HashMap<u64, Vec<usize>>,
    pub size: usize,
    pub active_for_each: u32,
}

impl MapData {
    pub fn compact(&mut self) {
        if self.size == 0 {
            self.entries = Vec::new();
            self.buckets = Default::default();
            return;
        }
        let mut remap = vec![0; self.entries.len()];
        let mut write = 0;
        for (read, index) in remap.iter_mut().enumerate() {
            if let Some(entry) = self.entries[read].take() {
                self.entries[write] = Some(entry);
                *index = write;
                write += 1;
            }
        }
        self.entries.truncate(write);
        if self.entries.capacity() > write.saturating_mul(4) {
            self.entries.shrink_to_fit();
        }
        for bucket in self.buckets.values_mut() {
            for index in bucket {
                *index = remap[*index];
            }
        }
    }
}

pub type SetData = MapData;

/// Number of 8-byte property slots stored directly inside `JsObject`.
pub const INLINE_SLOTS: usize = 4;

/// Packed into `JsObject::shape_flags: u32`.
pub const SHAPE_ID_MASK: u32 = 0x0FFF_FFFF; // low 28 bits (max 268M live shapes)
pub const OBJ_FLAG_EXTENSIBLE: u32 = 1 << 28;
pub const OBJ_FLAG_IS_PROTO: u32 = 1 << 29;
pub const OBJ_FLAG_EXOTIC: u32 = 1 << 30;
pub const OBJ_FLAG_DENSE_PACKED: u32 = 1 << 31;

/// Combined mask for OwnData / SetOwnWritable IC fast-path check:
/// `(obj.shape_flags & IC_OWN_MASK) == cached_shape.0` proves `shape == cached_shape && !EXOTIC`.
#[allow(dead_code)]
pub const IC_OWN_MASK: u32 = SHAPE_ID_MASK | OBJ_FLAG_EXOTIC;

/// Combined mask for SetTransitionAdd IC fast-path check:
/// `(obj.shape_flags & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)` proves
/// `shape == old_shape && extensible && !IS_PROTO && !EXOTIC` in ONE `u32` compare.
#[allow(dead_code)]
pub const IC_ADD_MASK: u32 = SHAPE_ID_MASK | OBJ_FLAG_EXTENSIBLE | OBJ_FLAG_IS_PROTO | OBJ_FLAG_EXOTIC;

#[inline]
pub fn kind_is_exotic(kind: &ObjectKind) -> bool {
    match kind {
        ObjectKind::Proxy { .. }
        | ObjectKind::ModuleNamespace(_)
        | ObjectKind::Array { .. }
        | ObjectKind::TypedArray { .. }
        | ObjectKind::Arguments { .. } => true,
        ObjectKind::BoxedPrimitive(v) => v.is_string(),
        _ => false,
    }
}

impl JsObject {
    #[inline]
    pub fn new(proto: Option<ObjId>, kind: ObjectKind) -> Self {
        let mut flags = ShapeTable::ROOT.0 | OBJ_FLAG_EXTENSIBLE;
        if kind_is_exotic(&kind) {
            flags |= OBJ_FLAG_EXOTIC;
        }
        if let ObjectKind::Array { elements, len, .. } = &kind {
            if elements.len() == *len as usize && !elements.iter().any(|v| v.is_hole()) {
                flags |= OBJ_FLAG_DENSE_PACKED;
            }
        }
        JsObject {
            proto_raw: proto.map_or(u32::MAX, |p| p.0),
            shape_flags: flags,
            inline_slots: [JsValue::UNDEFINED; INLINE_SLOTS],
            overflow: None,
            kind,
        }
    }

    #[inline]
    pub fn proto(&self) -> Option<ObjId> {
        (self.proto_raw != u32::MAX).then_some(ObjId(self.proto_raw))
    }

    #[inline]
    pub fn shape(&self) -> ShapeId {
        ShapeId(self.shape_flags & SHAPE_ID_MASK)
    }

    #[inline]
    pub fn set_shape(&mut self, shape: ShapeId) {
        debug_assert!(shape.0 <= SHAPE_ID_MASK);
        self.shape_flags = (self.shape_flags & !SHAPE_ID_MASK) | shape.0;
    }

    #[inline]
    pub fn extensible(&self) -> bool {
        (self.shape_flags & OBJ_FLAG_EXTENSIBLE) != 0
    }

    #[inline]
    pub fn set_extensible(&mut self, extensible: bool) {
        if extensible {
            self.shape_flags |= OBJ_FLAG_EXTENSIBLE;
        } else {
            self.shape_flags &= !OBJ_FLAG_EXTENSIBLE;
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn is_proto(&self) -> bool {
        (self.shape_flags & OBJ_FLAG_IS_PROTO) != 0
    }

    #[inline]
    pub fn is_exotic(&self) -> bool {
        (self.shape_flags & OBJ_FLAG_EXOTIC) != 0
    }

    #[inline]
    pub fn get_slot_raw(&self, idx: usize) -> JsValue {
        if idx < INLINE_SLOTS {
            self.inline_slots[idx]
        } else {
            self.overflow.as_deref().expect("overflow")[idx - INLINE_SLOTS]
        }
    }

    #[inline]
    pub fn set_slot_raw(&mut self, idx: usize, val: JsValue) {
        if idx < INLINE_SLOTS {
            self.inline_slots[idx] = val;
        } else {
            self.overflow.as_deref_mut().expect("overflow")[idx - INLINE_SLOTS] = val;
        }
    }

    #[inline]
    pub fn push_slot_raw(&mut self, slot_count_before: usize, val: JsValue) {
        if slot_count_before < INLINE_SLOTS {
            self.inline_slots[slot_count_before] = val;
        } else {
            self.overflow.get_or_insert_with(|| Box::new(Vec::with_capacity(4))).push(val);
        }
    }

    /// Fast initialization of a freshly allocated object with 2 inline data slots (`length`, `name`).
    #[inline]
    pub fn init_inline_2(&mut self, shape: ShapeId, v0: JsValue, v1: JsValue) {
        self.set_shape(shape);
        self.inline_slots[0] = v0;
        self.inline_slots[1] = v1;
    }

    /// Fast initialization of a freshly allocated object with 3 inline data slots (`length`, `name`, `prototype`).
    #[inline]
    pub fn init_inline_3(&mut self, shape: ShapeId, v0: JsValue, v1: JsValue, v2: JsValue) {
        self.set_shape(shape);
        self.inline_slots[0] = v0;
        self.inline_slots[1] = v1;
        self.inline_slots[2] = v2;
    }

    /// Removes slot `idx` (dictionary delete); shifts subsequent slots down and
    /// clears any vacated inline slot to `UNDEFINED` so dead objects are not retained.
    pub fn remove_slot_raw(&mut self, idx: usize, old_len: usize) {
        debug_assert!(idx < old_len);
        if old_len <= INLINE_SLOTS {
            for j in idx..old_len - 1 {
                self.inline_slots[j] = self.inline_slots[j + 1];
            }
            self.inline_slots[old_len - 1] = JsValue::UNDEFINED;
        } else if idx >= INLINE_SLOTS {
            let ov = self.overflow.as_deref_mut().expect("overflow");
            ov.remove(idx - INLINE_SLOTS);
            if ov.is_empty() {
                self.overflow = None;
            }
        } else {
            for j in idx..INLINE_SLOTS - 1 {
                self.inline_slots[j] = self.inline_slots[j + 1];
            }
            let ov = self.overflow.as_deref_mut().expect("overflow");
            self.inline_slots[INLINE_SLOTS - 1] = ov.remove(0);
            if ov.is_empty() {
                self.overflow = None;
            }
        }
    }

    #[inline]
    pub(crate) fn overflow_len(&self) -> usize {
        self.overflow.as_deref().map_or(0, Vec::len)
    }
}

impl Vm {
    #[inline]
    pub fn object_proto(&self, id: ObjId) -> Option<ObjId> {
        self.heap.obj(id).proto()
    }

    #[inline]
    pub fn set_object_proto(&mut self, id: ObjId, proto: Option<ObjId>) {
        let new_raw = proto.map_or(u32::MAX, |p| p.0);
        if let Some(p) = proto {
            self.heap.obj_mut(p).shape_flags |= OBJ_FLAG_IS_PROTO;
        }
        let obj = self.heap.obj_mut(id);
        if obj.proto_raw != new_raw {
            let was_proto = obj.is_proto();
            obj.proto_raw = new_raw;
            if was_proto {
                self.bump_proto_epoch();
            }
        }
    }

    #[inline]
    pub fn set_object_kind(&mut self, id: ObjId, kind: ObjectKind) {
        let exotic = kind_is_exotic(&kind);
        let obj = self.heap.obj_mut(id);
        let was_proto = obj.is_proto();
        if exotic {
            obj.shape_flags |= OBJ_FLAG_EXOTIC;
        } else {
            obj.shape_flags &= !OBJ_FLAG_EXOTIC;
        }
        obj.kind = kind;
        if was_proto {
            self.bump_proto_epoch();
        }
    }

    /// Materializes a closure's lazy default `.prototype` object (stored as `JsValue::HOLE`).
    /// Uses the function's own realm's `%Object.prototype%` and the prebuilt `ctor_proto_shape`.
    #[cold]
    #[inline(never)]
    pub(crate) fn materialize_fn_prototype(&mut self, fn_obj: ObjId, slot_idx: usize) -> JsValue {
        let fn_realm = self.fn_realm(fn_obj);
        let obj_proto = self.realm_ref(fn_realm).object_proto;
        let proto = self.alloc_object(Some(obj_proto), ObjectKind::Ordinary);
        let shape = self.realm.ctor_proto_shape;
        let o = self.heap.obj_mut(proto);
        o.set_shape(shape);
        o.inline_slots[0] = JsValue::from_obj(fn_obj);
        let val = JsValue::from_obj(proto);
        self.heap.obj_mut(fn_obj).set_slot_raw(slot_idx, val);
        val
    }

    #[inline]
    pub(crate) fn decode_slot(&self, raw: JsValue) -> SlotValue {
        if let Some(acc_id) = raw.as_accessor() {
            let pair = self.heap.accessor(acc_id);
            SlotValue::Accessor { get: pair.get, set: pair.set }
        } else {
            SlotValue::Data(raw)
        }
    }

    #[inline]
    pub(crate) fn encode_slot_new(&mut self, value: SlotValue) -> JsValue {
        match value {
            SlotValue::Data(v) => v,
            SlotValue::Accessor { get, set } => {
                let acc_id = self.heap.alloc_accessor(AccessorPair { get, set });
                JsValue::accessor(acc_id)
            }
        }
    }

    #[inline]
    pub(crate) fn write_slot_existing(&mut self, id: ObjId, idx: usize, value: SlotValue) {
        match value {
            SlotValue::Data(v) => self.heap.obj_mut(id).set_slot_raw(idx, v),
            SlotValue::Accessor { get, set } => {
                let cur = self.heap.obj(id).get_slot_raw(idx);
                if let Some(acc_id) = cur.as_accessor() {
                    self.heap.set_accessor(acc_id, AccessorPair { get, set });
                } else {
                    let acc_id = self.heap.alloc_accessor(AccessorPair { get, set });
                    self.heap.obj_mut(id).set_slot_raw(idx, JsValue::accessor(acc_id));
                }
            }
        }
    }
}

impl JsContext<'_> {
    /// Release temporary roots on both normal and abrupt completion.
    pub(crate) fn with_roots<T>(&mut self, f: impl FnOnce(&mut Self) -> JsResult<T>) -> JsResult<T> {
        let mark = self.root_mark();
        let result = f(self);
        self.root_reset(mark);
        result
    }

    pub fn property_key_for(&mut self, obj: ObjId, key: JsValue, own_only: bool) -> JsResult<Option<Atom>> {
        let key = if key.is_object() { self.to_primitive(key, crate::value::Hint::String)? } else { key };
        if (self.vm.has_proxies || self.vm.has_deferred_ns)
            && (if own_only { self.vm.is_proxy(obj) || self.vm.is_module_ns(obj) } else { self.vm.has_proxy_in_chain(obj) })
        {
            self.to_property_key(key).map(Some)
        } else {
            self.lookup_property_key(key)
        }
    }

    pub fn mop_get_proto(&mut self, obj: ObjId) -> JsResult<Option<ObjId>> {
        if self.vm.is_proxy(obj) { return proxy::proxy_get_proto(self, obj); }
        Ok(self.vm.heap.obj(obj).proto())
    }

    pub fn mop_set_proto(&mut self, obj: ObjId, proto: Option<ObjId>) -> JsResult<bool> {
        if self.vm.is_proxy(obj) { return proxy::proxy_set_proto(self, obj, proto); }
        Ok(object::ordinary_set_proto(self.vm, obj, proto))
    }

    pub fn mop_is_extensible(&mut self, obj: ObjId) -> JsResult<bool> {
        if self.vm.is_proxy(obj) { return proxy::proxy_is_extensible(self, obj); }
        Ok(self.vm.heap.obj(obj).extensible())
    }

    pub fn mop_prevent_extensions(&mut self, obj: ObjId) -> JsResult<bool> {
        if self.vm.is_proxy(obj) { return proxy::proxy_prevent_extensions(self, obj); }
        // A typed array whose length may change stays extensible (RAB or length-tracking GSAB).
        if let ObjectKind::TypedArray { buffer, .. } = self.vm.heap.obj(obj).kind {
            if self.vm.heap.max_byte_length(buffer).is_some()
                && (!self.vm.heap.is_shared(buffer) || self.vm.heap.length_tracking(buffer, obj))
            {
                return Ok(false);
            }
        }
        self.vm.heap.obj_mut(obj).set_extensible(false);
        Ok(true)
    }

    pub(crate) fn mop_get_own_prop(&mut self, obj: ObjId, key: Atom) -> JsResult<Option<PropDesc>> {
        if self.vm.is_module_ns(obj) { return crate::module::ns_get_own_prop(self, obj, key); }
        if self.vm.is_proxy(obj) { return proxy::proxy_get_own_prop(self, obj, key); }
        Ok(self.vm.get_own(obj, key).map(|(slot, flags)| PropDesc::from_slot(slot, flags)))
    }

    pub(crate) fn mop_define_own_prop(&mut self, obj: ObjId, key: Atom, desc: PropDesc) -> JsResult<bool> {
        if self.vm.is_module_ns(obj) { return crate::module::ns_define_own_prop(self, obj, key, desc); }
        if self.vm.is_proxy(obj) { return proxy::proxy_define_own_prop(self, obj, key, desc); }
        object::ordinary_define_own_prop(self, obj, key, desc)
    }

    pub fn mop_has(&mut self, obj: ObjId, key: Atom) -> JsResult<bool> {
        if !self.vm.has_proxies && !self.vm.has_deferred_ns { return Ok(self.vm.has_property(obj, key)); }
        let mut cur = Some(obj);
        while let Some(o) = cur {
            if self.vm.is_module_ns(o) { return crate::module::ns_has(self, o, key); }
            if self.vm.is_proxy(o) { return proxy::proxy_has(self, o, key); }
            if let Some(index) = self.vm.typed_index(o, key) { return Ok(index.is_some()); }
            if self.vm.own_flags(o, key).is_some() { return Ok(true); }
            cur = self.vm.heap.obj(o).proto();
        }
        Ok(false)
    }

    pub fn mop_delete(&mut self, obj: ObjId, key: Atom) -> JsResult<bool> {
        if self.vm.is_module_ns(obj) { return crate::module::ns_delete(self, obj, key); }
        if self.vm.is_proxy(obj) { return proxy::proxy_delete(self, obj, key); }
        Ok(self.vm.delete_own(obj, key))
    }

    pub fn mop_own_keys(&mut self, obj: ObjId) -> JsResult<Vec<Atom>> {
        if self.vm.is_module_ns(obj) { return crate::module::ns_own_keys(self, obj); }
        if self.vm.is_proxy(obj) { return proxy::proxy_own_keys(self, obj); }
        Ok(self.vm.own_keys(obj))
    }

    pub fn mop_is_array(&mut self, v: JsValue) -> JsResult<bool> {
        let Some(mut o) = v.as_obj() else { return Ok(false) };
        while let ObjectKind::Proxy { target, .. } = self.vm.heap.obj(o).kind {
            self.vm.tick()?;
            o = target.ok_or_else(|| self.vm.type_error("Cannot perform 'IsArray' on a proxy that has been revoked"))?;
        }
        Ok(self.vm.is_array(JsValue::from_obj(o)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::ShapeTransitions;
    use crate::value::{AccessorId, BigIntId, StrId, SymId};
    use crate::JsRuntime;

    #[test]
    fn inline_and_overflow_slot_growth_and_removal() {
        let mut obj = JsObject::new(None, ObjectKind::Ordinary);
        assert!(obj.overflow.is_none());
        // Grow 0 -> 4 (inline only, zero overflow allocation)
        for i in 0..4 {
            obj.push_slot_raw(i, JsValue::from_i32(10 + i as i32));
        }
        assert!(obj.overflow.is_none());
        // Grow 4 -> 12 (overflow allocated)
        for i in 4..12 {
            obj.push_slot_raw(i, JsValue::from_i32(10 + i as i32));
        }
        assert_eq!(obj.overflow_len(), 8);
        for i in 0..12 {
            assert_eq!(obj.get_slot_raw(i), JsValue::from_i32(10 + i as i32));
        }
        // Remove across inline/overflow boundary (idx=1 pulls overflow[0] into inline[3])
        obj.remove_slot_raw(1, 12);
        assert_eq!(obj.overflow_len(), 7);
        assert_eq!(obj.get_slot_raw(0), JsValue::from_i32(10));
        assert_eq!(obj.get_slot_raw(1), JsValue::from_i32(12));
        assert_eq!(obj.get_slot_raw(3), JsValue::from_i32(14));
        assert_eq!(obj.get_slot_raw(10), JsValue::from_i32(21));
        // Remove from overflow (idx=5)
        obj.remove_slot_raw(5, 11);
        assert_eq!(obj.overflow_len(), 6);
        assert_eq!(obj.get_slot_raw(5), JsValue::from_i32(17));
        // Shrink down to 4 -> overflow becomes None
        for len in (5..=10).rev() {
            obj.remove_slot_raw(0, len);
        }
        assert!(obj.overflow.is_none());
        // Remove remaining inline slots and verify vacated slots become UNDEFINED
        for len in (1..=4).rev() {
            obj.remove_slot_raw(0, len);
            assert_eq!(obj.inline_slots[len - 1], JsValue::UNDEFINED);
        }
        assert_eq!(obj.inline_slots, [JsValue::UNDEFINED; INLINE_SLOTS]);
    }

    #[test]
    fn value_branchless_tags_and_subtags() {
        let nums = [
            JsValue::from_i32(0),
            JsValue::from_i32(i32::MIN),
            JsValue::from_i32(i32::MAX),
            JsValue::from_f64(0.0),
            JsValue::from_f64(-0.0),
            JsValue::from_f64(f64::NAN),
            JsValue::from_f64(f64::INFINITY),
            JsValue::from_f64(f64::NEG_INFINITY),
            JsValue::from_f64(-1.5),
            JsValue::from_f64(1e308),
        ];
        for v in nums {
            assert!(v.is_number(), "{v:?} should be number");
            assert!(!v.needs_gc_mark(), "{v:?} should not need GC mark");
            assert_eq!(v.is_f64(), !v.is_int());
        }
        let non_nums = [
            JsValue::UNDEFINED,
            JsValue::NULL,
            JsValue::FALSE,
            JsValue::TRUE,
            JsValue::HOLE,
            JsValue::from_str_id(StrId(7)),
            JsValue::from_sym(SymId(9)),
            JsValue::from_bigint(BigIntId(3)),
            JsValue::from_obj(ObjId(42)),
            JsValue::catch_marker(11),
            JsValue::private_key(Atom(12)),
            JsValue::accessor(AccessorId(13)),
        ];
        for v in non_nums {
            assert!(!v.is_number(), "{v:?} must not be number");
            assert!(!v.is_f64(), "{v:?} must not be f64");
        }
        assert_eq!(JsValue::both_ints(JsValue::from_i32(-5), JsValue::from_i32(7)), Some((-5, 7)));
        assert_eq!(JsValue::both_ints(JsValue::from_i32(i32::MIN), JsValue::from_i32(i32::MAX)), Some((i32::MIN, i32::MAX)));
        assert_eq!(JsValue::both_ints(JsValue::from_i32(1), JsValue::from_f64(1.0)), None);
        assert_eq!(JsValue::both_ints(JsValue::from_f64(-0.0), JsValue::from_i32(0)), None);
        assert_eq!(JsValue::both_ints(JsValue::UNDEFINED, JsValue::from_i32(0)), None);
        assert!(JsValue::catch_marker(99).is_catch_marker());
        assert_eq!(JsValue::catch_marker(99).as_private_key(), None);
        assert_eq!(JsValue::catch_marker(99).as_accessor(), None);
        assert_eq!(JsValue::private_key(Atom(55)).as_private_key(), Some(Atom(55)));
        assert!(!JsValue::private_key(Atom(55)).is_catch_marker());
        assert_eq!(JsValue::private_key(Atom(55)).as_accessor(), None);
        assert_eq!(JsValue::accessor(AccessorId(77)).as_accessor(), Some(AccessorId(77)));
        assert!(!JsValue::accessor(AccessorId(77)).is_catch_marker());
        assert_eq!(JsValue::accessor(AccessorId(77)).as_private_key(), None);
    }

    #[test]
    fn accessor_gc_survival_and_collection_under_stress() {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(true);
        let base_accessors = rt.vm.heap.live_accessors();
        let v = rt
            .eval(
                r#"
                let total = 0;
                for (let i = 0; i < 40; i++) {
                    const tmp = {};
                    let hidden = i * 3;
                    Object.defineProperty(tmp, "v", {
                        get() { return hidden; },
                        set(x) { hidden = x + 1; },
                        configurable: true,
                    });
                    tmp.v = i * 5;
                    total += tmp.v;
                    if ((i & 1) === 0) delete tmp.v;
                }
                globalThis.kept = {};
                let keptVal = 123;
                Object.defineProperty(globalThis.kept, "k", {
                    get() { return keptVal; },
                    set(x) { keptVal = x; },
                    configurable: true,
                });
                globalThis.kept.k = 456;
                total + globalThis.kept.k;
                "#,
                "acc_gc.js",
            )
            .expect("eval");
        assert_eq!(v.as_int(), Some(40 * (39 * 5) / 2 + 40 + 456));
        rt.collect_garbage(None);
        assert_eq!(rt.vm.heap.live_accessors(), base_accessors + 1);
        rt.eval("delete globalThis.kept;", "acc_gc_del.js").expect("del");
        rt.collect_garbage(None);
        assert_eq!(rt.vm.heap.live_accessors(), base_accessors);
    }

    #[test]
    fn shape_transitions_compact_and_retain() {
        let mut tr = ShapeTransitions::Empty;
        assert!(tr.is_empty());
        tr.insert(Atom(1), 7, ShapeId(10));
        assert_eq!(tr.get(Atom(1), 7), Some(ShapeId(10)));
        tr.insert(Atom(2), 7, ShapeId(20));
        assert_eq!(tr.get(Atom(2), 7), Some(ShapeId(20)));
        tr.retain(|id| id == ShapeId(20));
        assert_eq!(tr.get(Atom(1), 7), None);
        assert_eq!(tr.get(Atom(2), 7), Some(ShapeId(20)));
        tr.insert(Atom(3), 7, ShapeId(30));
        tr.insert(Atom(4), 7, ShapeId(40));
        assert_eq!(tr.get(Atom(3), 7), Some(ShapeId(30)));
        assert_eq!(tr.get(Atom(4), 7), Some(ShapeId(40)));
        tr.retain(|_| false);
        assert!(tr.is_empty());
    }
}
