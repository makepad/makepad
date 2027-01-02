#![forbid(unsafe_code)]
//! Accessors for the object kinds embedders build and read (DOD-10B).
//!
//! Host wrappers, typed arrays, data views, buffers, arrays, proxies,
//! closures and bound functions, reached through `Vm` methods instead of
//! `ObjectKind` patterns, so the variants' layout can change without
//! touching the embedders. Every method is O(1) unless it says otherwise.

use crate::object::{ClosureId, HostClassDef, HostClassId, HostSlotsData, ObjectKind, TypedArrayKind};
use crate::object_data::{PROXY_CONSTRUCTABLE, PROXY_PLATFORM};
use crate::value::{FuncId, JsValue, ObjId, StrId};
use crate::vm::Vm;
use std::mem::size_of;
use std::rc::Rc;

/// A typed array's view of its buffer, in elements (`len`) and bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedArrayInfo {
    pub kind: TypedArrayKind,
    pub buffer: ObjId,
    pub byte_offset: usize,
    pub len: usize,
}

/// A `DataView`'s byte range of its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataViewInfo {
    pub buffer: ObjId,
    pub byte_offset: usize,
    pub byte_len: usize,
}

/// A proxy's target and handler (`None` once revoked) and what it can be
/// called as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxyInfo {
    pub target: Option<ObjId>,
    pub handler: Option<ObjId>,
    pub callable: bool,
    pub constructable: bool,
}

impl Vm {
    /// A string's text (`str_of` without the `Rc`). The first read of an
    /// unflattened rope flattens it: O(its length), once.
    #[inline]
    pub fn str_slice(&self, id: StrId) -> &str {
        self.heap.str(id)
    }

    /// A string's text as an owned handle (one refcount increment, after
    /// the first read's flatten, as for `str_slice`).
    #[inline]
    pub fn str_rc(&self, id: StrId) -> Rc<str> {
        self.heap.str_rc(id)
    }

    /// Each registration gets a distinct id, even for classes with the same name.
    pub fn register_host_class(&mut self, class: impl Into<HostClassDef>) -> HostClassId {
        let id = HostClassId(self.host_classes.len() as u32);
        self.host_classes.push(class.into());
        id
    }

    /// The first class registered with this name. Linear in the class count.
    pub fn find_host_class(&self, name: &str) -> Option<HostClassId> {
        self.host_classes.iter().position(|c| c.name == name).map(|i| HostClassId(i as u32))
    }

    /// A host wrapper; its internal slots count towards the heap (slots
    /// pushed later count from the next collection on). Without slots it
    /// is inline in its object (`ObjectKind::Host`), with some it boxes
    /// them (`HostWithSlots`).
    pub fn alloc_host_object(&mut self, proto: Option<ObjId>, class_id: HostClassId, data_id: u64, internal: Vec<JsValue>) -> ObjId {
        if internal.is_empty() {
            return self.alloc_object(proto, ObjectKind::Host { class_id, data_id });
        }
        self.heap.note_alloc(internal.len() * size_of::<JsValue>());
        self.alloc_object(proto, ObjectKind::HostWithSlots(Box::new(HostSlotsData { class_id, data_id, internal })))
    }

    pub fn is_host_object(&self, obj: ObjId) -> bool {
        matches!(self.heap.obj(obj).kind, ObjectKind::Host { .. } | ObjectKind::HostWithSlots(_))
    }

    pub fn host_data(&self, obj: ObjId) -> Option<(HostClassId, u64)> {
        self.heap.obj(obj).kind.host_parts()
    }

    /// Repoints a host wrapper at another embedder record; false if `obj`
    /// is not a host object.
    pub fn set_host_data_id(&mut self, obj: ObjId, data_id: u64) -> bool {
        match &mut self.heap.obj_mut(obj).kind {
            ObjectKind::Host { data_id: d, .. } => *d = data_id,
            ObjectKind::HostWithSlots(h) => h.data_id = data_id,
            _ => return false,
        }
        true
    }

    /// A host wrapper's internal slots (traced by the collector); empty
    /// for one that has none yet.
    #[inline]
    pub fn host_internal(&self, obj: ObjId) -> Option<&[JsValue]> {
        match &self.heap.obj(obj).kind {
            ObjectKind::Host { .. } => Some(&[]),
            ObjectKind::HostWithSlots(h) => Some(&h.internal),
            _ => None,
        }
    }

    /// A host wrapper's internal slots to change. A wrapper without any
    /// gets its box here, in place (one allocation, once).
    #[inline]
    pub fn host_internal_mut(&mut self, obj: ObjId) -> Option<&mut Vec<JsValue>> {
        if let ObjectKind::Host { class_id, data_id } = self.heap.obj(obj).kind {
            self.heap.obj_mut(obj).kind = ObjectKind::HostWithSlots(Box::new(HostSlotsData { class_id, data_id, internal: Vec::new() }));
            self.heap.note_alloc(size_of::<HostSlotsData>());
        }
        match &mut self.heap.obj_mut(obj).kind {
            ObjectKind::HostWithSlots(h) => Some(&mut h.internal),
            _ => None,
        }
    }

    /// Whether `len` elements of `width` bytes from `byte_offset` fit the
    /// bytes `buffer` has now (none once detached).
    fn view_fits(&self, buffer: ObjId, byte_offset: usize, width: usize, len: usize) -> bool {
        self.buffer_len(buffer).and_then(|size| size.checked_sub(byte_offset)).is_some_and(|room| len <= room / width)
    }

    /// A fixed-length typed array of `len` elements of `kind` over `buffer`
    /// from `byte_offset`, with the realm's prototype for `kind`; on a
    /// resizable buffer `resize` keeps it inside, as for one script made.
    /// Panics unless the range fits the buffer.
    pub fn alloc_typed_array(&mut self, kind: TypedArrayKind, buffer: ObjId, byte_offset: usize, len: usize) -> ObjId {
        assert!(self.view_fits(buffer, byte_offset, kind.elem_size(), len), "typed array range beyond its buffer");
        let proto = self.realm.typed_protos[kind as usize];
        self.alloc_view(proto, Some(kind), buffer, byte_offset, len, false)
    }

    pub fn typed_array_info(&self, obj: ObjId) -> Option<TypedArrayInfo> {
        self.heap.obj(obj).kind.typed_array()
    }

    /// Gives a fixed-length typed array `new_len` elements; false (and no
    /// change) unless `obj` is one whose new range fits its attached buffer.
    /// A length-tracking view follows its buffer and is refused.
    pub fn set_typed_array_len(&mut self, obj: ObjId, new_len: usize) -> bool {
        let Some(TypedArrayInfo { kind, buffer, byte_offset, .. }) = self.heap.obj(obj).kind.typed_array() else { return false };
        self.set_view_len(obj, buffer, byte_offset, kind.elem_size(), new_len)
    }

    /// A fixed-length `DataView` over `byte_len` bytes of `buffer` from
    /// `byte_offset`, with the realm's prototype; on a resizable buffer
    /// `resize` keeps it inside. Panics unless the range fits the buffer.
    pub fn alloc_data_view(&mut self, buffer: ObjId, byte_offset: usize, byte_len: usize) -> ObjId {
        assert!(self.view_fits(buffer, byte_offset, 1, byte_len), "DataView range beyond its buffer");
        let proto = self.realm.data_view_proto;
        self.alloc_view(proto, None, buffer, byte_offset, byte_len, false)
    }

    /// A typed array whose range is checked by its caller later, for a
    /// deserializer that makes views before their buffer holds its bytes
    /// (a worker shared-buffer marker). The caller MUST validate every view
    /// with `view_range_valid` before exposing the deserialized graph.
    pub fn alloc_typed_array_deferred(&mut self, kind: TypedArrayKind, buffer: ObjId, byte_offset: usize, len: usize) -> Option<ObjId> {
        if !matches!(self.heap.obj(buffer).kind, ObjectKind::ArrayBuffer(_))
            || (byte_offset % kind.elem_size()) != 0
        {
            return None;
        }
        let (byte_offset, len) = (u32::try_from(byte_offset).ok()?, u32::try_from(len).ok()?);
        let proto = self.realm.typed_protos[kind as usize];
        Some(self.alloc_object(Some(proto), ObjectKind::TypedArray { kind, buffer, byte_offset, len }))
    }

    /// A `DataView` made as `alloc_typed_array_deferred` makes a typed array.
    pub fn alloc_data_view_deferred(&mut self, buffer: ObjId, byte_offset: usize, byte_len: usize) -> Option<ObjId> {
        if !matches!(self.heap.obj(buffer).kind, ObjectKind::ArrayBuffer(_)) {
            return None;
        }
        let (byte_offset, byte_len) = (u32::try_from(byte_offset).ok()?, u32::try_from(byte_len).ok()?);
        let proto = self.realm.data_view_proto;
        Some(self.alloc_object(Some(proto), ObjectKind::DataView { buffer, byte_offset, byte_len }))
    }

    /// Fallibly allocates a typed array over `buffer` only when `buffer` is an
    /// attached buffer (`ArrayBuffer` or `SharedArrayBuffer`), `byte_offset`
    /// is element-aligned, and the full range fits inside `buffer`.
    pub fn try_alloc_typed_array(&mut self, kind: TypedArrayKind, buffer: ObjId, byte_offset: usize, len: usize) -> Option<ObjId> {
        let width = kind.elem_size();
        if (byte_offset % width) != 0 || !self.view_fits(buffer, byte_offset, width, len) {
            return None;
        }
        u32::try_from(byte_offset).ok()?;
        u32::try_from(len).ok()?;
        let proto = self.realm.typed_protos[kind as usize];
        Some(self.alloc_view(proto, Some(kind), buffer, byte_offset, len, false))
    }

    /// Fallibly allocates a `DataView` over `buffer` only when `buffer` is
    /// attached and `byte_offset..byte_offset + byte_len` fits inside `buffer`.
    pub fn try_alloc_data_view(&mut self, buffer: ObjId, byte_offset: usize, byte_len: usize) -> Option<ObjId> {
        if !self.view_fits(buffer, byte_offset, 1, byte_len) {
            return None;
        }
        u32::try_from(byte_offset).ok()?;
        u32::try_from(byte_len).ok()?;
        let proto = self.realm.data_view_proto;
        Some(self.alloc_view(proto, None, buffer, byte_offset, byte_len, false))
    }

    /// Whether a view follows the length of its resizable backing buffer.
    pub fn view_tracks_length(&self, buffer: ObjId, view: ObjId) -> bool {
        self.heap.length_tracking(buffer, view)
    }

    /// Restore a length-tracking view, deriving its current length from the buffer.
    pub fn try_alloc_tracking_view(&mut self, kind: Option<TypedArrayKind>, buffer: ObjId, byte_offset: usize) -> Option<ObjId> {
        self.heap.max_byte_length(buffer)?;
        let width = kind.map_or(1, |k| k.elem_size());
        if byte_offset % width != 0 { return None; }
        let len = self.buffer_len(buffer)?.checked_sub(byte_offset)? / width;
        u32::try_from(byte_offset).ok()?;
        u32::try_from(len).ok()?;
        let proto = kind.map_or(self.realm.data_view_proto, |k| self.realm.typed_protos[k as usize]);
        Some(self.alloc_view(proto, kind, buffer, byte_offset, len, true))
    }

    /// Checks that a view's backing buffer is currently attached and its
    /// aligned range fits inside that buffer.
    pub fn view_range_valid(&self, obj: ObjId) -> bool {
        match self.heap.obj(obj).kind {
            ObjectKind::TypedArray { kind, buffer, byte_offset, len } => {
                let width = kind.elem_size();
                (byte_offset as usize) % width == 0 && !self.heap.out_of_bounds(buffer, obj)
                    && self.view_fits(buffer, byte_offset as usize, width, len as usize)
            }
            ObjectKind::DataView { buffer, byte_offset, byte_len } => {
                !self.heap.out_of_bounds(buffer, obj) && self.view_fits(buffer, byte_offset as usize, 1, byte_len as usize)
            }
            _ => false,
        }
    }

    pub fn data_view_info(&self, obj: ObjId) -> Option<DataViewInfo> {
        self.heap.obj(obj).kind.data_view()
    }

    /// Gives a fixed-length `DataView` `new_len` bytes, as
    /// `set_typed_array_len` does for a typed array.
    pub fn set_data_view_byte_len(&mut self, obj: ObjId, new_len: usize) -> bool {
        let Some(DataViewInfo { buffer, byte_offset, .. }) = self.heap.obj(obj).kind.data_view() else { return false };
        self.set_view_len(obj, buffer, byte_offset, 1, new_len)
    }

    /// Stores a fixed view's new length in the view and, on a resizable
    /// buffer, in its record, so a later `resize` fits that length.
    fn set_view_len(&mut self, view: ObjId, buffer: ObjId, byte_offset: usize, width: usize, new_len: usize) -> bool {
        if !self.view_fits(buffer, byte_offset, width, new_len) || !self.heap.refix_view(buffer, view, new_len) {
            return false;
        }
        // It fits its buffer, so `MAX_BUFFER_BYTES`: no truncation.
        self.heap.obj_mut(view).kind.set_view_len(new_len);
        true
    }

    /// An `ArrayBuffer`; a `SharedArrayBuffer`, which has the same kind
    /// and keeps its bytes in its `shared_block`, is not one.
    pub fn is_array_buffer(&self, obj: ObjId) -> bool {
        !self.heap.is_shared(obj) && matches!(self.heap.obj(obj).kind, ObjectKind::ArrayBuffer { .. })
    }

    /// An `ArrayBuffer`, `SharedArrayBuffer`, typed array or `DataView`
    /// (WebIDL `AllowSharedBufferSource`), attached or not; `shared_block`
    /// tells the shared buffers apart.
    pub fn is_buffer_source(&self, obj: ObjId) -> bool {
        matches!(self.heap.obj(obj).kind, ObjectKind::ArrayBuffer { .. } | ObjectKind::TypedArray { .. } | ObjectKind::DataView { .. })
    }

    /// Whether `obj` is, or views, a resizable `ArrayBuffer` or a growable
    /// `SharedArrayBuffer`: what WebIDL refuses without `[AllowResizable]`.
    pub fn is_resizable_buffer_source(&self, obj: ObjId) -> bool {
        let buffer = match self.heap.obj(obj).kind {
            ObjectKind::ArrayBuffer { .. } => obj,
            ObjectKind::TypedArray { buffer, .. } | ObjectKind::DataView { buffer, .. } => buffer,
            _ => return false,
        };
        self.heap.max_byte_length(buffer).is_some()
    }

    /// The `maxByteLength` of a resizable `ArrayBuffer` or growable
    /// `SharedArrayBuffer`; `None` for a fixed-length buffer or another object.
    pub fn array_buffer_max_byte_length(&self, buffer: ObjId) -> Option<usize> {
        if !matches!(self.heap.obj(buffer).kind, ObjectKind::ArrayBuffer(_)) { return None; }
        self.heap.max_byte_length(buffer)
    }

    /// Makes a new attached `ArrayBuffer` without views resizable up to
    /// `max_len` bytes, as `new ArrayBuffer(len, { maxByteLength })` would.
    /// False, and no change, for a buffer longer than `max_len`, a shared,
    /// immutable or already resizable one, or a `max_len` beyond any block.
    pub fn make_array_buffer_resizable(&mut self, buffer: ObjId, max_len: usize) -> bool {
        let Some(len) = self.heap.obj(buffer).kind.attached_bytes().map(Vec::len) else { return false };
        if len > max_len || max_len > crate::error::MAX_BUFFER_BYTES || self.heap.is_shared(buffer)
            || self.heap.is_immutable(buffer) || self.heap.max_byte_length(buffer).is_some() {
            return false;
        }
        self.heap.make_resizable(buffer, max_len);
        true
    }

    /// An `ArrayBuffer`'s bytes and whether it is detached (a detached
    /// buffer has no bytes). `None` for a `SharedArrayBuffer`: read its
    /// `shared_block`.
    pub fn array_buffer_raw(&self, obj: ObjId) -> Option<(&[u8], bool)> {
        if self.heap.is_shared(obj) {
            return None;
        }
        self.heap.obj(obj).kind.buffer().map(|b| (&b.data[..], b.detached))
    }

    /// An attached `ArrayBuffer`'s bytes (not a `SharedArrayBuffer`'s).
    pub fn array_buffer_bytes(&self, obj: ObjId) -> Option<&[u8]> {
        self.array_buffer_raw(obj).and_then(|(data, detached)| (!detached).then_some(data))
    }

    /// An attached, writable `ArrayBuffer`'s bytes: not a
    /// `SharedArrayBuffer`'s or an immutable buffer's.
    pub fn array_buffer_bytes_mut(&mut self, obj: ObjId) -> Option<&mut [u8]> {
        if self.heap.is_shared(obj) || self.heap.is_immutable(obj) {
            return None;
        }
        self.heap.obj_mut(obj).kind.attached_bytes_mut().map(|d| &mut d[..])
    }

    /// An `ArrayBuffer`'s byte vector, attached or not, when the host may
    /// replace it: not for a `SharedArrayBuffer`, an immutable buffer, or
    /// a resizable one (only `resize` moves its views). An attached
    /// buffer's views read the range they were made with, so the caller
    /// keeps its length; growing it is the caller's to account
    /// (`GcHeap::note_alloc`).
    pub fn array_buffer_vec_mut(&mut self, obj: ObjId) -> Option<&mut Vec<u8>> {
        let heap = &self.heap;
        if heap.is_shared(obj) || heap.is_immutable(obj) || heap.max_byte_length(obj).is_some() {
            return None;
        }
        self.heap.obj_mut(obj).kind.buffer_mut().map(|b| &mut b.data)
    }

    /// `array_buffer_vec_mut` of an attached buffer.
    #[inline]
    pub fn attached_buffer_vec_mut(&mut self, obj: ObjId) -> Option<&mut Vec<u8>> {
        let b = self.heap.obj_mut(obj).kind.buffer_mut()?;
        (!b.detached && !b.specialized).then_some(&mut b.data)
    }

    /// A `SharedArrayBuffer`'s placeholder byte vector (unused by views;
    /// embedders can use it for structured-clone markers).
    pub fn shared_buffer_placeholder_mut(&mut self, obj: ObjId) -> Option<&mut Vec<u8>> {
        if !self.heap.is_shared(obj) {
            return None;
        }
        self.heap.obj_mut(obj).kind.buffer_mut().map(|b| &mut b.data)
    }

    /// Sets the detached flag of an `ArrayBuffer` that may be detached (not
    /// shared, immutable or held by a detach key) and forgets its views'
    /// records, as `detach_array_buffer` does, but keeps its bytes (a
    /// canary for a stale write). False, and no change, for anything else.
    pub fn mark_array_buffer_detached(&mut self, obj: ObjId) -> bool {
        let heap = &mut self.heap;
        if heap.is_shared(obj) || heap.is_immutable(obj) || heap.has_detach_key(obj) {
            return false;
        }
        let Some(b) = heap.obj_mut(obj).kind.buffer_mut() else { return false };
        b.detached = true;
        if let Some(state) = heap.resizable.get_mut(&obj.0) {
            state.views = Vec::new();
        }
        true
    }

    /// `new Array(len)`: `len` holes, no elements stored.
    pub fn new_array_with_len(&mut self, len: u32) -> ObjId {
        self.alloc_array(Vec::new(), len)
    }

    pub fn array_len(&self, obj: ObjId) -> Option<u32> {
        self.heap.array(obj).map(|a| a.len)
    }

    /// An array's dense prefix (`JsValue::HOLE` marks a hole; indices from
    /// its length up to `array_len` live elsewhere or are holes).
    pub fn array_elements(&self, obj: ObjId) -> Option<&[JsValue]> {
        self.heap.array(obj).map(|a| &a.elements[..])
    }

    /// A prototype needs cache invalidation and a dictionary stores indices in slots.
    #[inline]
    pub(crate) fn dense_append_target(&self, obj: ObjId) -> bool {
        let o = self.heap.obj(obj);
        o.extensible() && !o.is_proto() && !self.heap.shapes.is_dictionary(o.shape())
    }

    /// The VM-wide proof applies to any prototype chain.
    #[inline(always)]
    pub(crate) fn dense_append_ok(&self, obj: ObjId) -> bool {
        !self.has_proxy_proto && !self.index_guards && self.dense_append_target(obj)
    }

    /// A proxy or indexed setter elsewhere need not disable ordinary arrays.
    #[inline]
    pub(crate) fn can_extend_dense(&mut self, obj: ObjId) -> bool {
        if self.dense_append_ok(obj) { return true; }
        if self.heap.obj(obj).proto() != Some(self.realm.array_proto) || !self.dense_append_target(obj) { return false; }
        if let Some((realm, clean)) = self.array_proto_writes {
            if realm == self.current_realm { return clean; }
        }
        self.check_array_proto_writes()
    }

    // At most once per prototype epoch in the current realm. Dense prototype
    // elements are writable data. Only an indexed descriptor can intercept.
    fn check_array_proto_writes(&mut self) -> bool {
        let (array, object) = (self.realm.array_proto, self.realm.object_proto);
        self.mark_proto(array);
        self.mark_proto(object);
        let clean = self.object_proto(array) == Some(object) && self.object_proto(object).is_none()
            && [array, object].into_iter().all(|id| {
                let shape = self.heap.shapes.get(self.heap.obj(id).shape());
                !shape.props.iter().any(|p| (!p.flags.writable() || p.flags.accessor()) && self.atoms.array_index(p.atom).is_some())
            });
        self.array_proto_writes = Some((self.current_realm, clean));
        clean
    }

    /// Appends `val` to a dense array with a writable length where script's
    /// `a[a.length] = val` would just store it; false
    /// (and no change) otherwise, where the caller takes `set_prop`.
    pub fn array_push_dense(&mut self, obj: ObjId, val: JsValue) -> bool {
        self.can_extend_dense(obj) && self.extend_dense_elements(obj, &[val]).is_some()
    }

    /// Append after checking that indexed writes cannot be intercepted.
    #[inline]
    pub(crate) fn extend_dense_elements(&mut self, obj: ObjId, values: &[JsValue]) -> Option<u32> {
        let a = self.heap.array_mut_for_values(obj, values)?;
        if !a.length_writable || a.elements.len() != a.len as usize { return None; }
        let len = a.len.checked_add(u32::try_from(values.len()).ok()?)?;
        a.elements.extend_from_slice(values);
        a.len = len;
        self.heap.note_alloc(std::mem::size_of_val(values));
        Some(len)
    }

    /// Makes an array's `length` read-only, or keeps it as it is; false
    /// for anything but an array, and for making a read-only `length`
    /// writable again (as `defineProperty` refuses).
    pub fn set_array_length_writable(&mut self, obj: ObjId, writable: bool) -> bool {
        let is_proto = self.heap.obj(obj).is_proto();
        let Some(a) = self.heap.array_mut(obj) else { return false };
        if writable == a.length_writable {
            return true;
        }
        if writable {
            return false;
        }
        a.length_writable = false;
        if is_proto {
            self.bump_proto_epoch();
        }
        true
    }

    /// A proxy with no prototype of its own; turns on the proxy-aware paths.
    pub fn alloc_proxy(&mut self, target: Option<ObjId>, handler: Option<ObjId>, callable: bool, constructable: bool) -> ObjId {
        self.has_proxies = true;
        self.alloc_object(None, ObjectKind::new_proxy(target, handler, callable, constructable))
    }

    /// An exotic platform object made of its backing `target` and the `handler` that
    /// implements its internal methods.
    pub fn alloc_platform_proxy(&mut self, target: ObjId, handler: ObjId) -> ObjId {
        self.has_proxies = true;
        self.alloc_object(None, ObjectKind::new_platform_proxy(target, handler))
    }

    /// A callable proxy carrying Annex B `[[IsHTMLDDA]]` semantics (`document.all`).
    pub fn alloc_html_dda_proxy(&mut self, target: Option<ObjId>, handler: Option<ObjId>) -> ObjId {
        self.has_proxies = true;
        self.alloc_object(None, ObjectKind::new_html_dda_proxy(target, handler))
    }

    pub(crate) fn is_platform_proxy(&self, obj: ObjId) -> bool {
        matches!(self.heap.obj(obj).kind, ObjectKind::Proxy { flags, .. } if flags & PROXY_PLATFORM != 0)
    }

    pub fn proxy_info(&self, obj: ObjId) -> Option<ProxyInfo> {
        self.heap.obj(obj).kind.proxy()
    }

    /// A plain closure over compiled script `func`: no upvalues, home
    /// object or field initialiser.
    pub fn alloc_script_closure(&mut self, func: FuncId) -> ObjId {
        let kind = ObjectKind::closure(func, ClosureId::NONE, ObjId::NONE);
        self.alloc_object(Some(self.realm.function_proto), kind)
    }

    pub fn closure_func(&self, obj: ObjId) -> Option<FuncId> {
        match self.heap.obj(obj).kind {
            ObjectKind::Closure { func, .. } => Some(func),
            _ => None,
        }
    }

    pub fn alloc_bound_fn(&mut self, proto: Option<ObjId>, target: ObjId, bound_this: JsValue, bound_args: Vec<JsValue>) -> ObjId {
        self.heap.note_alloc(bound_args.len() * size_of::<JsValue>());
        self.alloc_object(proto, ObjectKind::new_bound_fn(target, bound_this, bound_args))
    }

    /// A bound function's target and `this`.
    pub fn bound_fn_parts(&self, obj: ObjId) -> Option<(ObjId, JsValue)> {
        match self.heap.obj(obj).kind {
            ObjectKind::BoundFn(ref b) => Some((b.target, b.bound_this)),
            _ => None,
        }
    }

    /// Sets whether own properties may be added to `obj`.
    #[inline]
    pub fn set_object_extensible(&mut self, obj: ObjId, extensible: bool) {
        self.heap.obj_mut(obj).set_extensible(extensible);
    }

    /// Entry count of a `WeakMap` (`None` for any other object).
    #[inline]
    pub fn weak_map_len(&self, obj: ObjId) -> Option<usize> {
        match &self.heap.obj(obj).kind {
            ObjectKind::WeakMap(entries) => Some(entries.len()),
            _ => None,
        }
    }

    /// ECMA-262 IsConstructor, through bound functions. O(bound chain).
    pub fn is_constructor(&self, v: JsValue) -> bool {
        let Some(mut o) = v.as_obj() else { return false };
        loop {
            match &self.heap.obj(o).kind {
                ObjectKind::Closure { func, .. } => return self.heap.func(*func).is_constructor(),
                ObjectKind::NativeFn { is_ctor, .. } => return *is_ctor,
                ObjectKind::Proxy { flags, .. } => return flags & PROXY_CONSTRUCTABLE != 0,
                ObjectKind::BoundFn(b) => o = b.target,
                _ => return false,
            }
        }
    }
}
