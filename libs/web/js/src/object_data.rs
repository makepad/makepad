#![forbid(unsafe_code)]
//! Payloads of the object kinds that do not fit `ObjectKind`'s 16 bytes
//! (DOD-10B-b), so a `JsObject` is one 64-byte cache line.
//!
//! Arrays and closures, the hot ones, keep theirs in paged side arenas
//! (`GcHeap::arrays`, `GcHeap::closures`): no allocation per object, and
//! their pages are freed like the object arena's. A closure with no
//! upvalue, home object or field initialiser has no side entry at all
//! (`ClosureId::NONE`). The cold kinds box theirs. An object's side entry
//! is freed when the object is swept or its kind replaced
//! (`GcHeap::free_side_data`).

use crate::gc::GcHeap;
use crate::object::{DataViewInfo, HostClassId, IterKind, ObjectKind, PromiseElemMode, ProxyInfo, TypedArrayInfo, TypedArrayKind};
use crate::object_slots::OBJ_FLAG_DENSE_PACKED;
use crate::paged_arena::PagedArena;
use crate::value::{JsValue, ObjId, UpvalueId};
use crate::vm::Vm;
use std::cell::Cell;
use std::mem::size_of;
use std::rc::Rc;

/// Index of an `ArrayData` in `GcHeap::arrays`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArrayId(pub u32);

/// Index of a `ClosureData` in `GcHeap::closures`, or `NONE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClosureId(pub u32);

impl ClosureId {
    /// A closure with no upvalue, home object or field initialiser.
    pub const NONE: ClosureId = ClosureId(u32::MAX);
}

/// An array's indexed storage. `elements` is the dense prefix
/// (`JsValue::HOLE` marks a hole) and never longer than `len`. An array
/// whose shape is a dictionary keeps all its elements as ordinary index
/// properties and `elements` empty.
#[derive(Clone, Debug, Default)]
pub struct ArrayData {
    pub elements: Vec<JsValue>,
    pub len: u32,
    pub length_writable: bool,
}

/// What a closure captured: its upvalue cells, its class field
/// initialiser and its `super` home object (`ObjId::NONE` for none).
#[derive(Clone, Debug)]
pub struct ClosureData {
    pub upvalues: Box<[UpvalueId]>,
    pub field_init: ObjId,
    pub home_object: ObjId,
}

impl ClosureData {
    #[inline]
    pub fn home_object(&self) -> Option<ObjId> {
        (self.home_object != ObjId::NONE).then_some(self.home_object)
    }

    #[inline]
    pub fn field_init(&self) -> Option<ObjId> {
        (self.field_init != ObjId::NONE).then_some(self.field_init)
    }

    /// Bytes the entry holds: its arena slot and its upvalue list.
    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        CLOSURE_DATA_BYTES + self.upvalues.len() * size_of::<UpvalueId>()
    }
}

/// A host wrapper with internal slots (`ObjectKind::HostWithSlots`); one
/// without stays `ObjectKind::Host`, inline.
pub struct HostSlotsData {
    pub class_id: HostClassId,
    pub data_id: u64,
    pub internal: Vec<JsValue>,
}

/// An `ArrayBuffer`'s bytes (a `SharedArrayBuffer` keeps a placeholder
/// here and its bytes in its `SharedBlock`).
#[derive(Clone)]
pub struct ArrayBufferData {
    pub data: Vec<u8>,
    pub detached: bool,
}

/// A bound function's target, `this` and leading arguments.
#[derive(Clone)]
pub struct BoundFnData {
    pub target: ObjId,
    pub bound_this: JsValue,
    pub bound_args: Box<[JsValue]>,
}

/// The sync iterator an async-from-sync iterator adapts.
#[derive(Clone)]
pub struct AsyncFromSyncData {
    pub iterator: JsValue,
    pub next: JsValue,
}

/// One element function of `Promise.all` and its kin.
pub struct PromiseAllElemData {
    pub state: ObjId,
    pub index: usize,
    pub mode: PromiseElemMode,
    pub called: Rc<Cell<bool>>,
}

/// An array iterator; `target` is `None` once exhausted. The index stays a
/// `usize`: an array-like's length goes up to 2^53 - 1.
#[derive(Clone)]
pub struct ArrayIterData {
    pub target: Option<ObjId>,
    pub index: usize,
    pub kind: IterKind,
}

/// What one side-arena slot costs, so `allocated_bytes` tracks memory.
pub(crate) const ARRAY_DATA_BYTES: usize = size_of::<Option<ArrayData>>();
pub(crate) const CLOSURE_DATA_BYTES: usize = size_of::<Option<ClosureData>>();

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ArrayData>() == 32 && ARRAY_DATA_BYTES == 32);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ClosureData>() == 24 && CLOSURE_DATA_BYTES == 24);
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(size_of::<ArrayData>() <= 32 && ARRAY_DATA_BYTES <= 32 && size_of::<ClosureData>() <= 24 && CLOSURE_DATA_BYTES <= 24);

/// A typed array's or `DataView`'s byte offset or length as its `u32`
/// field. A view lies inside its buffer, and no buffer is longer than
/// `MAX_BUFFER_BYTES` (`u32::MAX`), so this never truncates: a range that
/// does not fit panics instead of aliasing another one.
#[inline]
pub(crate) fn view_u32(n: usize) -> u32 {
    const _: () = assert!(crate::error::MAX_BUFFER_BYTES <= u32::MAX as usize);
    u32::try_from(n).expect("a view range fits MAX_BUFFER_BYTES")
}

impl GcHeap {
    /// An array object's indexed storage; `None` for any other object.
    #[inline]
    pub(crate) fn array(&self, id: ObjId) -> Option<&ArrayData> {
        match self.obj(id).kind {
            ObjectKind::Array(a) => Some(self.arrays.get_live(a.0)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn array_mut(&mut self, id: ObjId) -> Option<&mut ArrayData> {
        match self.obj(id).kind {
            ObjectKind::Array(a) => Some(self.arrays.get_live_mut(a.0)),
            _ => None,
        }
    }

    /// Stores an array's storage in the side arena. Its elements are the
    /// caller's to count, as before the move.
    #[inline]
    pub(crate) fn alloc_array_data(&mut self, data: ArrayData) -> ArrayId {
        self.note_alloc(ARRAY_DATA_BYTES);
        ArrayId(self.arrays.insert(data))
    }

    /// A closure's side entry; `None` for a closure without one and for
    /// any other object.
    #[inline]
    pub(crate) fn closure_data(&self, id: ObjId) -> Option<&ClosureData> {
        match self.obj(id).kind {
            ObjectKind::Closure { extra, .. } if extra != ClosureId::NONE => Some(self.closures.get_live(extra.0)),
            _ => None,
        }
    }

    /// A closure's `super` home object.
    #[inline]
    pub(crate) fn closure_home(&self, id: ObjId) -> Option<ObjId> {
        self.closure_data(id).and_then(ClosureData::home_object)
    }

    /// A class constructor's field initialiser.
    #[inline]
    pub(crate) fn closure_field_init(&self, id: ObjId) -> Option<ObjId> {
        self.closure_data(id).and_then(ClosureData::field_init)
    }

    /// The side entry of what a closure captured, or `NONE` when it
    /// captured nothing.
    pub(crate) fn alloc_closure_data(&mut self, upvalues: Vec<UpvalueId>, home_object: Option<ObjId>) -> ClosureId {
        if upvalues.is_empty() && home_object.is_none() {
            return ClosureId::NONE;
        }
        let data = ClosureData {
            upvalues: upvalues.into_boxed_slice(),
            field_init: ObjId::NONE,
            home_object: home_object.unwrap_or(ObjId::NONE),
        };
        self.note_alloc(data.bytes());
        ClosureId(self.closures.insert(data))
    }

    /// A closure's side entry, made empty first if it has none; `None`
    /// for any other object.
    pub(crate) fn closure_data_mut(&mut self, id: ObjId) -> Option<&mut ClosureData> {
        let ObjectKind::Closure { extra, .. } = self.obj(id).kind else { return None };
        let extra = if extra == ClosureId::NONE {
            let data = ClosureData { upvalues: Box::new([]), field_init: ObjId::NONE, home_object: ObjId::NONE };
            self.note_alloc(data.bytes());
            let made = ClosureId(self.closures.insert(data));
            let ObjectKind::Closure { extra, .. } = &mut self.obj_mut(id).kind else { unreachable!() };
            *extra = made;
            made
        } else {
            extra
        };
        Some(self.closures.get_live_mut(extra.0))
    }

    /// Sets a closure's `super` home object; storing none makes no entry.
    pub(crate) fn set_closure_home(&mut self, id: ObjId, home: Option<ObjId>) {
        if home.is_some() || self.closure_data(id).is_some() {
            if let Some(d) = self.closure_data_mut(id) {
                d.home_object = home.unwrap_or(ObjId::NONE);
            }
        }
    }

    /// Sets a class constructor's field initialiser, as `set_closure_home`.
    pub(crate) fn set_closure_field_init(&mut self, id: ObjId, init: Option<ObjId>) {
        if init.is_some() || self.closure_data(id).is_some() {
            if let Some(d) = self.closure_data_mut(id) {
                d.field_init = init.unwrap_or(ObjId::NONE);
            }
        }
    }

    /// Frees the side-arena entry of a kind that leaves the heap: its
    /// object was swept, or its kind replaced.
    #[inline]
    pub(crate) fn free_side_data(&mut self, kind: &ObjectKind) {
        match *kind {
            ObjectKind::Array(a) => {
                self.arrays.remove(a.0);
            }
            ObjectKind::Closure { extra, .. } if extra != ClosureId::NONE => {
                self.closures.remove(extra.0);
            }
            _ => {}
        }
    }
}

impl Vm {
    /// An array object over `data` with prototype `proto`. Its slot is
    /// counted; its elements are the caller's to count. Marks it packed
    /// when `data` is dense without holes, as the fast paths expect.
    pub(crate) fn alloc_array(&mut self, proto: Option<ObjId>, data: ArrayData) -> ObjId {
        let packed = data.elements.len() == data.len as usize && !data.elements.iter().any(|v| v.is_hole());
        let a = self.heap.alloc_array_data(data);
        let id = self.alloc_object(proto, ObjectKind::Array(a));
        if packed {
            self.heap.obj_mut(id).shape_flags |= OBJ_FLAG_DENSE_PACKED;
        }
        id
    }

    /// An array's storage; `None` for any other object.
    #[inline]
    pub(crate) fn array_data(&self, id: ObjId) -> Option<&ArrayData> {
        self.heap.array(id)
    }

    #[inline]
    pub(crate) fn array_data_mut(&mut self, id: ObjId) -> Option<&mut ArrayData> {
        self.heap.array_mut(id)
    }
}

/// The side arenas an object's kind points into, as the collector reads
/// them while it walks the object arena.
#[derive(Clone, Copy)]
pub(crate) struct SideArenas<'a> {
    pub arrays: &'a PagedArena<ArrayData>,
    pub closures: &'a PagedArena<ClosureData>,
}

impl SideArenas<'_> {
    /// Bytes an object's side entry holds: its slot and what it owns.
    #[inline]
    pub(crate) fn bytes(&self, kind: &ObjectKind) -> usize {
        match *kind {
            ObjectKind::Array(a) => ARRAY_DATA_BYTES + self.arrays.get_live(a.0).elements.len() * size_of::<JsValue>(),
            ObjectKind::Closure { extra, .. } if extra != ClosureId::NONE => self.closures.get_live(extra.0).bytes(),
            _ => 0,
        }
    }
}

/// `ObjectKind::Proxy::flags`: callable as a function.
pub(crate) const PROXY_CALLABLE: u8 = 1;
/// `ObjectKind::Proxy::flags`: callable as a constructor.
pub(crate) const PROXY_CONSTRUCTABLE: u8 = 2;

#[inline]
fn some_obj(id: ObjId) -> Option<ObjId> {
    (id != ObjId::NONE).then_some(id)
}

impl ObjectKind {
    /// A typed array's kind, buffer and range, widened to `usize`.
    #[inline]
    pub(crate) fn typed_array(&self) -> Option<TypedArrayInfo> {
        match *self {
            ObjectKind::TypedArray { kind, buffer, byte_offset, len } => {
                Some(TypedArrayInfo { kind, buffer, byte_offset: byte_offset as usize, len: len as usize })
            }
            _ => None,
        }
    }

    /// A `DataView`'s buffer and range, widened to `usize`.
    #[inline]
    pub(crate) fn data_view(&self) -> Option<DataViewInfo> {
        match *self {
            ObjectKind::DataView { buffer, byte_offset, byte_len } => {
                Some(DataViewInfo { buffer, byte_offset: byte_offset as usize, byte_len: byte_len as usize })
            }
            _ => None,
        }
    }

    /// A proxy's target and handler (`None` once revoked) and call flags.
    #[inline]
    pub(crate) fn proxy(&self) -> Option<ProxyInfo> {
        match *self {
            ObjectKind::Proxy { target, handler, flags } => Some(ProxyInfo {
                target: some_obj(target),
                handler: some_obj(handler),
                callable: flags & PROXY_CALLABLE != 0,
                constructable: flags & PROXY_CONSTRUCTABLE != 0,
            }),
            _ => None,
        }
    }

    /// An `ArrayBuffer`'s (or `SharedArrayBuffer`'s placeholder) payload.
    #[inline]
    pub(crate) fn buffer(&self) -> Option<&ArrayBufferData> {
        match self {
            ObjectKind::ArrayBuffer(b) => Some(b),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn buffer_mut(&mut self) -> Option<&mut ArrayBufferData> {
        match self {
            ObjectKind::ArrayBuffer(b) => Some(b),
            _ => None,
        }
    }

    /// An attached `ArrayBuffer`'s bytes.
    #[inline]
    pub(crate) fn attached_bytes(&self) -> Option<&Vec<u8>> {
        self.buffer().filter(|b| !b.detached).map(|b| &b.data)
    }

    #[inline]
    pub(crate) fn attached_bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        self.buffer_mut().filter(|b| !b.detached).map(|b| &mut b.data)
    }

    /// A host wrapper's class and embedder record, with slots or without.
    #[inline]
    pub(crate) fn host_parts(&self) -> Option<(HostClassId, u64)> {
        match self {
            &ObjectKind::Host { class_id, data_id } => Some((class_id, data_id)),
            ObjectKind::HostWithSlots(h) => Some((h.class_id, h.data_id)),
            _ => None,
        }
    }

    /// A typed array over `len` elements of `buffer` from `byte_offset`.
    #[inline]
    pub(crate) fn new_typed_array(kind: TypedArrayKind, buffer: ObjId, byte_offset: usize, len: usize) -> Self {
        ObjectKind::TypedArray { kind, buffer, byte_offset: view_u32(byte_offset), len: view_u32(len) }
    }

    /// A `DataView` over `byte_len` bytes of `buffer` from `byte_offset`.
    #[inline]
    pub(crate) fn new_data_view(buffer: ObjId, byte_offset: usize, byte_len: usize) -> Self {
        ObjectKind::DataView { buffer, byte_offset: view_u32(byte_offset), byte_len: view_u32(byte_len) }
    }

    #[inline]
    pub(crate) fn new_proxy(target: Option<ObjId>, handler: Option<ObjId>, callable: bool, constructable: bool) -> Self {
        ObjectKind::Proxy {
            target: target.unwrap_or(ObjId::NONE),
            handler: handler.unwrap_or(ObjId::NONE),
            flags: u8::from(callable) * PROXY_CALLABLE | u8::from(constructable) * PROXY_CONSTRUCTABLE,
        }
    }

    /// An attached `ArrayBuffer` of `data`. Panics past
    /// `MAX_BUFFER_BYTES`, so every view range fits its `u32` fields.
    #[inline]
    pub(crate) fn new_array_buffer(data: Vec<u8>) -> Self {
        assert!(data.len() <= crate::error::MAX_BUFFER_BYTES, "ArrayBuffer longer than MAX_BUFFER_BYTES");
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData { data, detached: false }))
    }

    /// The box a kind holds outside its object, when its payload moved
    /// into one to keep `ObjectKind` at 16 bytes. Counted when the object
    /// is made or given the kind, and by each collection's recount.
    #[inline]
    pub(crate) fn box_bytes(&self) -> usize {
        match self {
            ObjectKind::ArrayBuffer(_) => size_of::<ArrayBufferData>(),
            ObjectKind::BoundFn(_) => size_of::<BoundFnData>(),
            ObjectKind::AsyncFromSync(_) => size_of::<AsyncFromSyncData>(),
            ObjectKind::PromiseAllElement(_) => size_of::<PromiseAllElemData>(),
            ObjectKind::ArrayIterator(_) => size_of::<ArrayIterData>(),
            ObjectKind::Arguments(_) => size_of::<Vec<Option<UpvalueId>>>(),
            ObjectKind::HostWithSlots(_) => size_of::<HostSlotsData>(),
            _ => 0,
        }
    }

    #[inline]
    pub(crate) fn new_bound_fn(target: ObjId, bound_this: JsValue, bound_args: Vec<JsValue>) -> Self {
        ObjectKind::BoundFn(Box::new(BoundFnData { target, bound_this, bound_args: bound_args.into_boxed_slice() }))
    }

    /// Sets a typed array's length or a `DataView`'s byte length.
    #[inline]
    pub(crate) fn set_view_len(&mut self, new_len: usize) {
        match self {
            ObjectKind::TypedArray { len, .. } | ObjectKind::DataView { byte_len: len, .. } => *len = view_u32(new_len),
            _ => unreachable!("a view"),
        }
    }
}
