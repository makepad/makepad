//! Inline/overflow property slot storage and `shape_flags` helpers for `JsObject`.

use crate::atom::Atom;
use crate::builtins::{object::{self, PropDesc}, proxy};
use crate::error::JsResult;
use crate::gc::AccessorPair;
use crate::object::{JsObject, ObjectKind, ProxyInfo, SlotValue};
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

/// Map/Set storage: entries in insertion order, and a flat intrusive hash
/// table over them (no allocation per key or bucket). A deleted or cleared
/// entry stays as a `None` tombstone so live iterators and `forEach` keep
/// their positions; the collector compacts tombstones only when nothing
/// iterates the table (`GcHeap::collect`).
#[derive(Clone, Default)]
pub struct MapData {
    pub entries: Vec<Option<(JsValue, JsValue)>>,
    /// Power-of-two bucket heads: an index into `entries`, `NO_ENTRY` when
    /// empty. Empty while the table holds no key.
    pub heads: Vec<u32>,
    /// Beside each entry: its key's hash and the next entry of its bucket
    /// chain (`NO_ENTRY` ends it). Only live entries are on a chain.
    pub links: Vec<(u64, u32)>,
    pub size: usize,
    pub active_for_each: u32,
}

/// The end of a bucket chain, or an empty bucket.
pub const NO_ENTRY: u32 = u32::MAX;
/// Bucket count of a table's first key.
const MIN_HEADS: usize = 8;

impl MapData {
    #[inline]
    fn bucket(&self, hash: u64) -> usize {
        (hash as usize) & (self.heads.len() - 1)
    }

    /// The entry index holding a key whose hash is `hash` and for which
    /// `same` holds.
    pub fn find(&self, hash: u64, mut same: impl FnMut(JsValue) -> bool) -> Option<usize> {
        if self.heads.is_empty() {
            return None;
        }
        let mut at = self.heads[self.bucket(hash)];
        while at != NO_ENTRY {
            let (h, next) = self.links[at as usize];
            if h == hash {
                if let Some((k, _)) = self.entries[at as usize] {
                    if same(k) {
                        return Some(at as usize);
                    }
                }
            }
            at = next;
        }
        None
    }

    /// Appends a new key last; returns the bytes the table grew by.
    pub fn push(&mut self, hash: u64, key: JsValue, value: JsValue) -> usize {
        let mut grown = std::mem::size_of::<Option<(JsValue, JsValue)>>() + std::mem::size_of::<(u64, u32)>();
        if self.heads.is_empty() {
            self.heads.resize(MIN_HEADS, NO_ENTRY);
            grown += MIN_HEADS * std::mem::size_of::<u32>();
        } else if (self.size + 1) * 4 > self.heads.len() * 3 {
            let old = self.heads.len();
            self.rehash(old * 2);
            grown += (self.heads.len() - old) * std::mem::size_of::<u32>();
        }
        let at = u32::try_from(self.entries.len()).expect("a Map or Set holds fewer than 2^32 entries");
        let b = self.bucket(hash);
        self.entries.push(Some((key, value)));
        self.links.push((hash, self.heads[b]));
        self.heads[b] = at;
        self.size += 1;
        grown
    }

    /// Unlinks entry `at` from its chain and leaves a tombstone.
    pub fn remove_at(&mut self, at: usize) {
        let (hash, next) = self.links[at];
        let b = self.bucket(hash);
        if self.heads[b] == at as u32 {
            self.heads[b] = next;
        } else {
            let mut prev = self.heads[b];
            while self.links[prev as usize].1 != at as u32 {
                prev = self.links[prev as usize].1;
            }
            self.links[prev as usize].1 = next;
        }
        self.links[at].1 = NO_ENTRY;
        self.entries[at] = None;
        self.size -= 1;
    }

    /// Drops every key by walking only live bucket chains (`O(size + heads)`).
    /// Entries stay as tombstones so any live iterator still sees keys added
    /// after `clear()` (ECMA-262 §24.1.3.1).
    pub fn clear(&mut self) {
        if self.size == 0 {
            return;
        }
        let heads = std::mem::take(&mut self.heads);
        for mut at in heads {
            while at != NO_ENTRY {
                let next = self.links[at as usize].1;
                self.links[at as usize].1 = NO_ENTRY;
                self.entries[at as usize] = None;
                at = next;
            }
        }
        self.size = 0;
    }

    /// Rebuilds the chains over `n` buckets.
    fn rehash(&mut self, n: usize) {
        self.heads.clear();
        self.heads.resize(n, NO_ENTRY);
        for at in 0..self.entries.len() {
            if self.entries[at].is_some() {
                let b = self.bucket(self.links[at].0);
                self.links[at].1 = self.heads[b];
                self.heads[b] = at as u32;
            } else {
                self.links[at].1 = NO_ENTRY;
            }
        }
    }

    /// Drops the tombstones; only while no iterator or `forEach` holds a
    /// position in `entries`.
    pub fn compact(&mut self) {
        if self.size == 0 {
            *self = MapData { active_for_each: self.active_for_each, ..MapData::default() };
            return;
        }
        let mut write = 0;
        for read in 0..self.entries.len() {
            if let Some(entry) = self.entries[read].take() {
                self.entries[write] = Some(entry);
                self.links[write] = self.links[read];
                write += 1;
            }
        }
        self.entries.truncate(write);
        self.links.truncate(write);
        if self.entries.capacity() > write.saturating_mul(4) {
            self.entries.shrink_to_fit();
            self.links.shrink_to_fit();
        }
        let mut n = MIN_HEADS;
        while self.size * 4 > n * 3 {
            n *= 2;
        }
        self.heads = Vec::new();
        self.rehash(n);
    }

    /// Heap bytes the table holds.
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.entries.capacity() * std::mem::size_of::<Option<(JsValue, JsValue)>>()
            + self.links.capacity() * std::mem::size_of::<(u64, u32)>()
            + self.heads.capacity() * std::mem::size_of::<u32>()
    }
}

pub type SetData = MapData;

/// Number of 8-byte property slots stored directly inside `JsObject`.
pub const INLINE_SLOTS: usize = 4;
/// Minimum initialized backing, including unused cells. Native transitions
/// can fill these without changing a Rust vector or its allocation.
pub const OVERFLOW_SLOTS: usize = 4;

/// Overflow property slots with a C-ABI data pointer and length at known offsets
/// so JIT code can load/store slots `>= INLINE_SLOTS` directly. `Cell` interior
/// mutability keeps `ptr` (`SharedReadWrite`) valid across Rust slot reads/writes.
#[repr(C)]
pub struct OverflowSlots {
    pub ptr: *mut JsValue,
    pub len: u32,
    vec: Vec<std::cell::Cell<JsValue>>,
}

impl Clone for OverflowSlots {
    fn clone(&self) -> Self {
        let vec = self.vec.clone();
        Self { ptr: vec.as_ptr() as *mut JsValue, len: self.len, vec }
    }
}

impl OverflowSlots {
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        let mut vec = Vec::with_capacity(cap.max(OVERFLOW_SLOTS));
        vec.resize_with(OVERFLOW_SLOTS, || std::cell::Cell::new(JsValue::UNDEFINED));
        Self { ptr: vec.as_ptr() as *mut JsValue, len: 0, vec }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[std::cell::Cell<JsValue>] {
        &self.vec[..self.len()]
    }

    #[inline]
    pub fn get(&self, idx: usize) -> JsValue {
        debug_assert!(idx < self.len());
        self.vec[idx].get()
    }

    #[inline]
    pub fn set(&self, idx: usize, val: JsValue) {
        debug_assert!(idx < self.len());
        self.vec[idx].set(val);
    }

    #[inline]
    pub fn push(&mut self, val: JsValue) {
        if self.len() < OVERFLOW_SLOTS {
            self.vec[self.len()].set(val);
        } else {
            self.vec.push(std::cell::Cell::new(val));
            self.ptr = self.vec.as_ptr() as *mut JsValue;
        }
        self.len += 1;
    }

    #[inline]
    pub fn remove(&mut self, idx: usize) -> JsValue {
        assert!(idx < self.len());
        let v = self.vec.remove(idx).into_inner();
        self.len -= 1;
        if self.vec.len() < OVERFLOW_SLOTS {
            self.vec.push(std::cell::Cell::new(JsValue::UNDEFINED));
        }
        self.ptr = self.vec.as_ptr() as *mut JsValue;
        v
    }
}

/// Packed into `JsObject::shape_flags: u32`.
pub const SHAPE_ID_MASK: u32 = 0x0FFF_FFFF; // low 28 bits (max 268M live shapes)
pub const OBJ_FLAG_EXTENSIBLE: u32 = 1 << 28;
pub const OBJ_FLAG_IS_PROTO: u32 = 1 << 29;
pub const OBJ_FLAG_EXOTIC: u32 = 1 << 30;
pub const OBJ_FLAG_DENSE_PACKED: u32 = 1 << 31;

/// Combined mask for OwnData / SetOwnWritable IC fast-path check:
/// `(obj.shape_flags & IC_OWN_MASK) == cached_shape.0` proves `shape == cached_shape && !EXOTIC`.
pub const IC_OWN_MASK: u32 = SHAPE_ID_MASK | OBJ_FLAG_EXOTIC;

/// Combined mask for SetTransitionAdd IC fast-path check:
/// `(obj.shape_flags & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)` proves
/// `shape == old_shape && extensible && !IS_PROTO && !EXOTIC` in ONE `u32` compare.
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
    pub fn is_proto(&self) -> bool {
        (self.shape_flags & OBJ_FLAG_IS_PROTO) != 0
    }

    #[inline]
    pub fn is_exotic(&self) -> bool {
        (self.shape_flags & OBJ_FLAG_EXOTIC) != 0
    }

    #[inline(always)]
    pub fn get_slot_raw(&self, idx: usize) -> JsValue {
        if idx < INLINE_SLOTS {
            self.inline_slots[idx]
        } else {
            self.overflow.as_deref().expect("overflow").get(idx - INLINE_SLOTS)
        }
    }

    /// `get_slot_raw`, or a hole for a slot the object does not have.
    #[inline(always)]
    pub(crate) fn slot_or_hole(&self, idx: usize) -> JsValue {
        match self.inline_slots.get(idx) {
            Some(&v) => v,
            None => self.overflow.as_deref().filter(|o| idx - INLINE_SLOTS < o.len())
                .map_or(JsValue::HOLE, |o| o.get(idx - INLINE_SLOTS)),
        }
    }

    #[inline(always)]
    pub fn set_slot_raw(&mut self, idx: usize, val: JsValue) {
        if idx < INLINE_SLOTS {
            self.inline_slots[idx] = val;
        } else {
            self.overflow.as_deref().expect("overflow").set(idx - INLINE_SLOTS, val);
        }
    }

    /// Where slot `idx` lies until the object gains or loses a property.
    pub(crate) fn slot_ptr(&mut self, idx: usize) -> *mut JsValue {
        match idx.checked_sub(INLINE_SLOTS) {
            None => &mut self.inline_slots[idx],
            Some(idx) => {
                let overflow = self.overflow.as_deref().expect("overflow");
                assert!(idx < overflow.len());
                overflow.ptr.wrapping_add(idx)
            }
        }
    }

    #[inline]
    pub fn push_slot_raw(&mut self, slot_count_before: usize, val: JsValue) {
        if slot_count_before < INLINE_SLOTS {
            self.inline_slots[slot_count_before] = val;
        } else {
            self.overflow.get_or_insert_with(|| Box::new(OverflowSlots::with_capacity(OVERFLOW_SLOTS))).push(val);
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
    pub(crate) fn reserve_overflow(&mut self, slots: usize) {
        debug_assert!(self.overflow.is_none());
        self.overflow = Some(Box::new(OverflowSlots::with_capacity(slots)));
    }

    #[inline]
    pub(crate) fn overflow_len(&self) -> usize {
        self.overflow.as_deref().map_or(0, OverflowSlots::len)
    }
}

impl Vm {
    #[inline]
    pub(crate) fn mark_proto(&mut self, p: ObjId) {
        let po = self.heap.obj_mut(p);
        po.shape_flags |= OBJ_FLAG_IS_PROTO;
        match po.kind {
            ObjectKind::BoxedPrimitive(v) if v.is_string() => self.index_guards = true,
            ObjectKind::TypedArray { .. } | ObjectKind::ModuleNamespace(_) => self.index_guards = true,
            ObjectKind::Proxy { .. } => self.has_proxy_proto = true,
            _ => {}
        }
    }

    #[inline]
    pub fn object_proto(&self, id: ObjId) -> Option<ObjId> {
        self.heap.obj(id).proto()
    }

    #[inline]
    pub fn set_object_proto(&mut self, id: ObjId, proto: Option<ObjId>) {
        let new_raw = proto.map_or(u32::MAX, |p| p.0);
        if let Some(p) = proto {
            self.mark_proto(p);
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
    /// Gives `id` another kind. The old kind's side entry is freed; the
    /// new kind's box is counted. An array is made by `alloc_array` only.
    pub(crate) fn set_object_kind(&mut self, id: ObjId, kind: ObjectKind) {
        debug_assert!(!matches!(kind, ObjectKind::Array(_)), "arrays come from alloc_array");
        let exotic = kind_is_exotic(&kind);
        self.heap.note_alloc(kind.box_bytes());
        let old = std::mem::replace(&mut self.heap.obj_mut(id).kind, ObjectKind::Ordinary);
        self.heap.free_side_data(&old);
        let obj = self.heap.obj_mut(id);
        if exotic {
            obj.shape_flags |= OBJ_FLAG_EXOTIC;
        } else {
            obj.shape_flags &= !OBJ_FLAG_EXOTIC;
        }
        obj.kind = kind;
        self.slots_changed(id);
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
        if self.vm.always_extensible.contains(&obj) { return Ok(false); }
        self.vm.heap.obj_mut(obj).set_extensible(false);
        Ok(true)
    }

    pub(crate) fn mop_get_own_prop(&mut self, obj: ObjId, key: Atom) -> JsResult<Option<PropDesc>> {
        if self.vm.is_module_ns(obj) { return crate::module::ns_get_own_prop(self, obj, key); }
        if self.vm.is_proxy(obj) { return proxy::proxy_get_own_prop(self, obj, key); }
        let mut own = self.vm.get_own(obj, key);
        if matches!(own, Some((SlotValue::Accessor { .. }, flags)) if flags.0 & crate::PropFlags::LAZY_DATA != 0) {
            self.get_prop(obj, key, JsValue::from_obj(obj))?;
            own = self.vm.get_own(obj, key);
        }
        Ok(own.map(|(slot, flags)| PropDesc::from_slot(slot, flags)))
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
        while let Some(ProxyInfo { target, .. }) = self.vm.heap.obj(o).kind.proxy() {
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
