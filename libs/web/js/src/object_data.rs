#![forbid(unsafe_code)]
//! Payloads of the object kinds that do not fit `ObjectKind`'s 16 bytes
//! (DOD-10B-b), so a `JsObject` is one 64-byte cache line.
//!
//! Arrays and closures, the hot ones, keep theirs in paged side arenas
//! (`GcHeap::arrays`, `GcHeap::closures`): no allocation per object, and
//! their pages are freed like the object arena's. A closure without
//! captures or a field initialiser, or with only inline cells, has no side entry
//! (`ClosureId::NONE`). The cold kinds box theirs. An object's side entry
//! is freed when the object is swept or its kind replaced
//! (`GcHeap::free_side_data`).

use crate::gc::GcHeap;
use crate::object::{DataViewInfo, HostClassId, IterKind, ObjectKind, PromiseElemMode, ProxyInfo, TypedArrayInfo, TypedArrayKind};
use crate::object_slots::OBJ_FLAG_DENSE_PACKED;
use crate::paged_arena::PagedArena;
use crate::value::{FuncId, JsValue, ObjId, UpvalueId};
use crate::vm::Vm;
use std::cell::Cell;
use std::mem::size_of;
use std::rc::Rc;

/// Index of an array's own storage slot in `GcHeap::arrays`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArrayId(pub u32);

/// Index of a `ClosureData` in `GcHeap::closures`, or `NONE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClosureId(pub u32);

impl ClosureId {
    /// A closure with no upvalue or field initialiser.
    pub const NONE: ClosureId = ClosureId(u32::MAX);
}

impl ObjectKind {
    #[inline]
    pub(crate) fn closure(func: FuncId, extra: ClosureId, home: ObjId) -> Self {
        Self::Closure { inline: 0, func, slots: [UpvalueId(extra.0), UpvalueId(home.0)] }
    }

    #[inline]
    pub(crate) fn closure_side(&self) -> Option<ClosureId> {
        let Self::Closure { inline: 0, slots, .. } = self else { return None };
        let extra = ClosureId(slots[0].0);
        (extra != ClosureId::NONE).then_some(extra)
    }

    #[inline]
    pub(crate) fn closure_home(&self) -> Option<ObjId> {
        let Self::Closure { inline: 0, slots, .. } = self else { return None };
        let home = ObjId(slots[1].0);
        (home != ObjId::NONE).then_some(home)
    }
}

/// An array's indexed storage. `elements` is the dense prefix
/// (`JsValue::HOLE` marks a hole) and never longer than `len`. An array
/// whose shape is a dictionary keeps all its elements as ordinary index
/// properties and `elements` empty.
#[repr(C)]
#[derive(Clone, Debug, Default)]
pub struct ArrayData {
    pub elements: Vec<JsValue>,
    pub len: u32,
    pub length_writable: bool,
    /// False proves no element holds a GC edge. A general mutable view
    /// (including a native writable pointer) turns this on permanently.
    pub(crate) has_gc_refs: bool,
}

/// Only immutable, packed arrays of immediate values may share their
/// backing. Each array still owns a separate side slot. A write detaches
/// before any mutable view escapes, including writes through native code.
#[derive(Clone)]
pub(crate) enum ArrayStorage {
    Owned(ArrayData),
    Shared(Rc<ArrayData>),
}

impl std::ops::Deref for ArrayStorage {
    type Target = ArrayData;

    #[inline]
    fn deref(&self) -> &ArrayData {
        match self {
            Self::Owned(data) => data,
            Self::Shared(data) => data,
        }
    }
}

impl std::ops::DerefMut for ArrayStorage {
    #[inline]
    fn deref_mut(&mut self) -> &mut ArrayData {
        if matches!(self, Self::Shared(_)) { self.detach(); }
        let Self::Owned(data) = self else { unreachable!() };
        data
    }
}

impl ArrayStorage {
    #[cold]
    fn detach(&mut self) {
        let Self::Shared(data) = std::mem::replace(self, Self::Owned(ArrayData::default())) else { unreachable!() };
        *self = Self::Owned(Rc::unwrap_or_clone(data));
    }
}

/// A prepared literal contains its dense prefix and its no-holes proof.
pub struct ArrayLiteral {
    data: ArrayStorage,
    packed: bool,
}

impl From<Vec<JsValue>> for ArrayLiteral {
    #[inline]
    fn from(elements: Vec<JsValue>) -> Self {
        let len = u32::try_from(elements.len()).expect("an array's length fits u32");
        Self::new(elements, len)
    }
}

impl ArrayLiteral {
    #[inline]
    fn new(elements: Vec<JsValue>, len: u32) -> Self {
        let mut packed = elements.len() == len as usize;
        let mut has_gc_refs = false;
        for &v in &elements {
            packed &= !v.is_hole();
            has_gc_refs |= v.needs_gc_mark();
        }
        let data = ArrayData { elements, len, length_writable: true, has_gc_refs };
        Self { data: ArrayStorage::Owned(data), packed }
    }
}

/// A weak hint for consecutive identical literals. It retains neither
/// dead element storage nor handles, and compares all bits including −0.
#[derive(Default)]
pub(crate) struct LiteralCache {
    last: Option<std::rc::Weak<ArrayData>>,
    hint: u64,
}

impl LiteralCache {
    #[inline]
    pub(crate) fn prepare(&mut self, values: &[JsValue]) -> ArrayLiteral {
        let Some((&first, tail)) = values.split_first() else { return ArrayLiteral::from(Vec::new()) };
        let hint = first.bits().rotate_left(17) ^ tail.last().unwrap_or(&first).bits() ^ values.len() as u64;
        if std::mem::replace(&mut self.hint, hint) != hint {
            self.last = None;
            return ArrayLiteral::from(values.to_vec());
        }
        if let Some(last) = &self.last {
            // An expired entry indicates an immediate detach. Avoid
            // another shared allocation until the hint changes or GC.
            if let Some(data) = last.upgrade().filter(|data| data.elements == values) {
                return ArrayLiteral { data: ArrayStorage::Shared(data), packed: true };
            }
            return ArrayLiteral::from(values.to_vec());
        }
        let literal = ArrayLiteral::from(values.to_vec());
        if literal.packed && !literal.data.has_gc_refs {
            let ArrayStorage::Owned(data) = literal.data else { unreachable!() };
            let shared = Rc::new(data);
            self.last = Some(Rc::downgrade(&shared));
            return ArrayLiteral { data: ArrayStorage::Shared(shared), packed: true };
        }
        literal
    }
}

impl ArrayStorage {
    #[inline]
    pub(crate) fn overwrite(&mut self, index: usize, val: JsValue) -> bool {
        // The shared literal is packed. Reject an absent index before detaching.
        if matches!(self, Self::Shared(data) if index >= data.elements.len()) { return false; }
        ArrayData::overwrite(self, index, val)
    }
}

impl ArrayData {
    #[inline]
    pub(crate) fn overwrite(&mut self, index: usize, val: JsValue) -> bool {
        let Some(slot) = self.elements.get_mut(index).filter(|v| !v.is_hole()) else { return false };
        if val.needs_gc_mark() { self.has_gc_refs = true; }
        *slot = val;
        true
    }

    #[inline]
    pub(crate) fn trace_elements(&self) -> &[JsValue] {
        if self.has_gc_refs {
            &self.elements
        } else {
            debug_assert!(self.elements.iter().all(|v| !v.needs_gc_mark()));
            &[]
        }
    }
}

/// Four cell ids fit in the same arena slot as a boxed slice.
pub(crate) const INLINE_CAPTURES: usize = 4;

/// A closure's captured cells and optional class field initialiser.
#[repr(u8)]
#[derive(Clone, Debug)]
pub enum ClosureData {
    Inline { len: u8, field_init: ObjId, cells: [UpvalueId; INLINE_CAPTURES] },
    Many { field_init: ObjId, cells: Box<[UpvalueId]> },
    /// A returned arrow owns its factory's final locals. The prefix holds
    /// those values, the suffix holds inherited cell ids as int32s.
    Deferred { locals: u16, values: Box<[JsValue]> },
}

impl ClosureData {
    #[inline]
    pub(crate) fn capture(ids: impl ExactSizeIterator<Item = UpvalueId>) -> Self {
        let len = ids.len();
        if len > INLINE_CAPTURES {
            return Self::Many { cells: ids.collect(), field_init: ObjId::NONE };
        }
        let mut cells = [UpvalueId(0); INLINE_CAPTURES];
        for (slot, id) in cells.iter_mut().zip(ids) { *slot = id; }
        Self::Inline { len: len as u8, cells, field_init: ObjId::NONE }
    }

    #[inline]
    pub(crate) fn upvalues(&self) -> &[UpvalueId] {
        match self {
            Self::Inline { len, cells, .. } => &cells[..*len as usize],
            Self::Many { cells, .. } => cells,
            Self::Deferred { .. } => unreachable!("a running closure has cells"),
        }
    }

    #[inline]
    pub fn field_init(&self) -> Option<ObjId> {
        let (Self::Inline { field_init, .. } | Self::Many { field_init, .. }) = *self else { return None };
        (field_init != ObjId::NONE).then_some(field_init)
    }

    /// Bytes the entry holds: its arena slot and its upvalue list.
    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => CLOSURE_DATA_BYTES,
            Self::Many { cells, .. } => CLOSURE_DATA_BYTES + cells.len() * size_of::<UpvalueId>(),
            Self::Deferred { values, .. } => CLOSURE_DATA_BYTES + std::mem::size_of_val(&**values),
        }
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
    /// Shared, resizable and immutable buffers use their specialized element operations.
    pub(crate) specialized: bool,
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
pub(crate) const ARRAY_DATA_BYTES: usize = size_of::<Option<ArrayStorage>>();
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
    /// Copy the literal's inputs without running JS or collecting. The
    /// caller keeps the source values rooted until the array is published.
    #[inline]
    pub fn prepare_array_literal(&mut self, values: &[JsValue]) -> ArrayLiteral {
        self.scratch.literals.prepare(values)
    }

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
        let ObjectKind::Array(a) = self.obj(id).kind else { return None };
        // An unrestricted borrow can introduce holes, including through
        // the public mutable vector API.
        self.obj_mut(id).shape_flags &= !OBJ_FLAG_DENSE_PACKED;
        let data = self.arrays.get_live_mut(a.0);
        data.has_gc_refs = true;
        Some(data)
    }

    /// A mutation whose only new element can be `val`.
    #[inline]
    pub(crate) fn array_mut_for_value(&mut self, id: ObjId, val: JsValue) -> Option<&mut ArrayData> {
        self.array_mut_for_values(id, &[val])
    }

    /// Keep a numeric array untraced and a packed array packed when possible.
    #[inline]
    pub(crate) fn array_mut_for_values(&mut self, id: ObjId, values: &[JsValue]) -> Option<&mut ArrayData> {
        let ObjectKind::Array(a) = self.obj(id).kind else { return None };
        if values.iter().any(|v| v.is_hole()) { self.obj_mut(id).shape_flags &= !OBJ_FLAG_DENSE_PACKED; }
        let data = self.arrays.get_live_mut(a.0);
        if !data.has_gc_refs { data.has_gc_refs = values.iter().any(|v| v.needs_gc_mark()); }
        Some(data)
    }

    #[inline]
    pub(crate) fn alloc_array_data(&mut self, elements: Vec<JsValue>, len: u32) -> (ArrayId, bool) {
        self.alloc_elements(ArrayLiteral::new(elements, len))
    }

    /// Charge every dense prefix in full before publication. A later
    /// detach therefore needs no additional budget or GC check.
    #[inline]
    fn alloc_elements(&mut self, literal: ArrayLiteral) -> (ArrayId, bool) {
        self.note_alloc(ARRAY_DATA_BYTES + literal.data.elements.len() * size_of::<JsValue>());
        let id = self.arrays.insert(literal.data);
        (ArrayId(id), literal.packed)
    }

    /// A closure's side entry; `None` for a closure without one and for
    /// any other object.
    #[inline]
    pub(crate) fn closure_data(&self, id: ObjId) -> Option<&ClosureData> {
        let extra = self.obj(id).kind.closure_side()?;
        Some(self.closures.get_live(extra.0))
    }

    #[inline(always)]
    pub(crate) fn capture_cells(&self, id: ObjId) -> &[UpvalueId] {
        let kind = &self.obj(id).kind;
        let ObjectKind::Closure { inline, slots, .. } = kind else { return &[] };
        if *inline != 0 { return &slots[..*inline as usize]; }
        let Some(extra) = kind.closure_side() else { return &[] };
        self.closures.get_live(extra.0).upvalues()
    }

    /// Materialize the private bindings once. Inherited cells can still
    /// be open in a more distant activation, so keep their exact ids.
    #[cold]
    pub(crate) fn materialize_captures(&mut self, id: ObjId) {
        let ObjectKind::Closure { func, .. } = self.obj(id).kind else { unreachable!() };
        let extra = self.obj(id).kind.closure_side().expect("deferred captures");
        let ClosureData::Deferred { locals, values } = self.closures.get_live_mut(extra.0) else { unreachable!() };
        let values = std::mem::take(values);
        let (locals, inherited) = values.split_at(*locals as usize);
        let (mut locals, mut inherited) = (locals.iter(), inherited.iter());
        let code = self.func(func).clone();
        let data = ClosureData::capture(code.upvalue_descs.iter().map(|d| {
            if d.is_local {
                self.alloc_upvalue(crate::gc::Upvalue::Closed(*locals.next().unwrap()))
            } else {
                UpvalueId(inherited.next().unwrap().as_int().unwrap() as u32)
            }
        }));
        self.allocated_bytes = self.allocated_bytes.saturating_sub(std::mem::size_of_val(&*values));
        self.note_alloc(data.bytes() - CLOSURE_DATA_BYTES);
        *self.closures.get_live_mut(extra.0) = data;
    }

    /// A closure's `super` home object.
    #[inline]
    pub(crate) fn closure_home(&self, id: ObjId) -> Option<ObjId> {
        self.obj(id).kind.closure_home()
    }

    /// A class constructor's field initialiser.
    #[inline]
    pub(crate) fn closure_field_init(&self, id: ObjId) -> Option<ObjId> {
        self.closure_data(id).and_then(ClosureData::field_init)
    }

    #[inline]
    pub(crate) fn closure_kind(&mut self, func: FuncId, data: ClosureData, home: Option<ObjId>) -> ObjectKind {
        if let (None, ClosureData::Inline { len: len @ 1..=2, cells, field_init: ObjId::NONE }) = (home, &data) {
            return ObjectKind::Closure { inline: *len, func, slots: [cells[0], cells[1]] };
        }
        ObjectKind::closure(func, self.alloc_closure_data(data), home.unwrap_or(ObjId::NONE))
    }

    #[inline]
    fn alloc_closure_data(&mut self, data: ClosureData) -> ClosureId {
        if matches!(data, ClosureData::Inline { len: 0, field_init: ObjId::NONE, .. }) { return ClosureId::NONE; }
        self.note_alloc(data.bytes());
        ClosureId(self.closures.insert(data))
    }

    /// Sets a closure's `super` home object.
    pub(crate) fn set_closure_home(&mut self, id: ObjId, home: Option<ObjId>) {
        let kind = &self.obj(id).kind;
        let ObjectKind::Closure { func, inline, slots } = *kind else { return };
        let extra = if inline == 0 {
            kind.closure_side().unwrap_or(ClosureId::NONE)
        } else {
            if home.is_none() { return; }
            self.alloc_closure_data(ClosureData::capture(slots[..inline as usize].iter().copied()))
        };
        self.obj_mut(id).kind = ObjectKind::closure(func, extra, home.unwrap_or(ObjId::NONE));
    }

    /// A constructor with no captures gets a side entry with its first field initialiser.
    pub(crate) fn set_closure_field_init(&mut self, id: ObjId, init: Option<ObjId>) {
        let kind = &self.obj(id).kind;
        let ObjectKind::Closure { func, inline, slots } = *kind else { return };
        if let Some(extra) = kind.closure_side() {
            let data = self.closures.get_live_mut(extra.0);
            let (ClosureData::Inline { field_init, .. } | ClosureData::Many { field_init, .. }) = data else {
                unreachable!("only constructors have field initialisers")
            };
            *field_init = init.unwrap_or(ObjId::NONE);
        } else if let Some(field_init) = init {
            let home = kind.closure_home().unwrap_or(ObjId::NONE);
            let mut cells = [UpvalueId(0); INLINE_CAPTURES];
            cells[..inline as usize].copy_from_slice(&slots[..inline as usize]);
            let extra = self.alloc_closure_data(ClosureData::Inline { len: inline, cells, field_init });
            self.obj_mut(id).kind = ObjectKind::closure(func, extra, home);
        }
    }

    /// Frees the side-arena entry of a kind that leaves the heap: its
    /// object was swept, or its kind replaced.
    #[inline]
    pub(crate) fn free_side_data(&mut self, kind: &ObjectKind) {
        match *kind {
            ObjectKind::Array(a) => {
                self.arrays.remove(a.0);
                self.marks.gen.old_arrays.unset(a.0 as usize);
            }
            ObjectKind::Closure { .. } => {
                if let Some(extra) = kind.closure_side() {
                    self.closures.remove(extra.0);
                    self.marks.gen.old_closures.unset(extra.0 as usize);
                }
            }
            _ => {}
        }
    }
}

impl Vm {
    /// Allocates an array with a dense prefix and logical length `len`.
    #[inline]
    pub(crate) fn alloc_array(&mut self, elements: Vec<JsValue>, len: u32) -> ObjId {
        self.alloc_literal(ArrayLiteral::new(elements, len), None)
    }

    #[inline]
    pub(crate) fn literal_from_regs(&mut self, at: usize, count: usize) -> ObjId {
        let literal = self.heap.prepare_array_literal(&self.stack[at..at + count]);
        self.alloc_literal(literal, None)
    }

    /// A reserved header is fresh and already charged. Its prototype
    /// is marked. All other headers go through the ordinary allocator.
    #[inline]
    pub(crate) fn alloc_literal(&mut self, literal: ArrayLiteral, reserved: Option<ObjId>) -> ObjId {
        let (a, packed) = self.heap.alloc_elements(literal);
        let mut object = crate::object::JsObject::new(Some(self.realm.array_proto), ObjectKind::Array(a));
        if packed { object.shape_flags |= OBJ_FLAG_DENSE_PACKED; }
        if let Some(id) = reserved {
            *self.heap.obj_mut(id) = object;
            id
        } else {
            self.alloc_header(object)
        }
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
    pub arrays: &'a PagedArena<ArrayStorage>,
    pub closures: &'a PagedArena<ClosureData>,
}

impl SideArenas<'_> {
    /// Bytes an object's side entry holds: its slot and what it owns.
    #[inline]
    pub(crate) fn bytes(&self, kind: &ObjectKind) -> usize {
        match *kind {
            ObjectKind::Array(a) => ARRAY_DATA_BYTES + self.arrays.get_live(a.0).elements.len() * size_of::<JsValue>(),
            ObjectKind::Closure { .. } => kind.closure_side().map_or(0, |extra| self.closures.get_live(extra.0).bytes()),
            _ => 0,
        }
    }
}

/// `ObjectKind::Proxy::flags`: callable as a function.
pub(crate) const PROXY_CALLABLE: u8 = 1;
/// `ObjectKind::Proxy::flags`: callable as a constructor.
pub(crate) const PROXY_CONSTRUCTABLE: u8 = 2;
/// `ObjectKind::Proxy::flags`: Annex B `[[IsHTMLDDA]]` exotic object (`document.all`).
pub(crate) const PROXY_HTML_DDA: u8 = 4;
/// `ObjectKind::Proxy::flags`: a host's exotic object (a Web IDL legacy platform object). Its
/// traps are its internal methods, so defining a property is not held to the Proxy invariants.
pub(crate) const PROXY_PLATFORM: u8 = 8;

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

    #[inline]
    pub(crate) fn new_platform_proxy(target: ObjId, handler: ObjId) -> Self {
        ObjectKind::Proxy { target, handler, flags: PROXY_PLATFORM }
    }

    #[inline]
    pub(crate) fn new_html_dda_proxy(target: Option<ObjId>, handler: Option<ObjId>) -> Self {
        ObjectKind::Proxy {
            target: target.unwrap_or(ObjId::NONE),
            handler: handler.unwrap_or(ObjId::NONE),
            flags: PROXY_CALLABLE | PROXY_HTML_DDA,
        }
    }

    /// An attached `ArrayBuffer` of `data`. Panics past
    /// `MAX_BUFFER_BYTES`, so every view range fits its `u32` fields.
    #[inline]
    pub(crate) fn new_array_buffer(data: Vec<u8>) -> Self {
        assert!(data.len() <= crate::error::MAX_BUFFER_BYTES, "ArrayBuffer longer than MAX_BUFFER_BYTES");
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData { data, detached: false, specialized: false }))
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
