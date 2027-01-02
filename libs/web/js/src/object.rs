//! Objects, their kinds, and the property operations of ECMA-262 §10.1.

use crate::atom::Atom;
use crate::builtins::{object::PropDesc, proxy};
use crate::error::{ErrorKind, JsResult};
use crate::object_slots::{OverflowSlots, INLINE_SLOTS};
use crate::value::{FuncId, JsValue, ObjId, ShapeId, StrId, UpvalueId};
use crate::vm::{JsContext, Vm};
use std::rc::Rc;

pub use crate::object_slots::{MapData, ModuleNamespaceData, RegExpIterData, SetData};
pub use crate::object_api::{DataViewInfo, ProxyInfo, TypedArrayInfo};
pub use crate::object_class::ObjectClass;
pub(crate) use crate::object_data::{
    ArrayBufferData, ArrayData, ArrayId, ArrayIterData, AsyncFromSyncData, BoundFnData, ClosureData, ClosureId,
    HostSlotsData, PromiseAllElemData,
};
pub use crate::shape::PropFlags;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NativeFnId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostClassId(pub u32);

/// A class of host objects (a DOM interface, later). JS-S1 records the name;
/// binding ergonomics arrive with JS-S6.
#[derive(Clone, Debug)]
pub struct HostClassDef {
    pub name: String,
}

impl From<&str> for HostClassDef {
    fn from(name: &str) -> Self { Self { name: name.into() } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotValue {
    Data(JsValue),
    Accessor { get: Option<ObjId>, set: Option<ObjId> },
}

#[repr(C)]
pub struct JsObject {
    // --- First 48 bytes: ALL hot IC data fits inside ONE 64-byte cache line ---
    pub(crate) proto_raw: u32,
    pub(crate) shape_flags: u32,
    pub(crate) inline_slots: [JsValue; crate::object_slots::INLINE_SLOTS],
    pub(crate) overflow: Option<Box<OverflowSlots>>,
    // --- Bytes 48..64 ---
    pub(crate) kind: ObjectKind,
}

const _: () = assert!(std::mem::size_of::<ObjectKind>() <= 16);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<JsObject>() == 64 && std::mem::size_of::<Option<JsObject>>() == 64);
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(std::mem::size_of::<JsObject>() <= 64 && std::mem::size_of::<Option<JsObject>>() <= 64);
const _: () = assert!(std::mem::size_of::<Option<JsObject>>() == std::mem::size_of::<JsObject>());

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IterKind { Keys, Values, Entries }

pub use crate::builtins::typed_array::TypedArrayKind;

pub use crate::builtins::promise::{PromiseData,PromiseElemMode};

pub use crate::vm::async_gen::{GeneratorData,SuspendedFrame};
pub use crate::builtins::iterator_helpers::HelperData;
pub use crate::builtins::weak_ref::RegistryData;
pub use crate::builtins::intl::IntlObject;
pub use crate::builtins::{async_driver::AsyncState, disposable::DisposableData};
/// What kind of object a `JsObject` is, in 16 bytes so the object is one
/// 64-byte cache line. Payloads that do not fit live in side arenas
/// (arrays, closures) or boxes (`object_data.rs`).
///
/// Native code reads the tag, the kind's first byte, and an array's id, at byte 4.
#[repr(u8)]
pub enum ObjectKind {
    /// Its indexed storage is `GcHeap::arrays[id]` (`ArrayData`).
    Array(ArrayId) = ObjectKind::ARRAY_TAG,
    /// Annex B §B.3.6 `[[IsHTMLDDA]]` callable object (e.g. `document.all`).
    HtmlDda = ObjectKind::HTML_DDA_TAG,
    /// `ObjId::NONE` in both once revoked; `flags` holds
    /// `PROXY_CALLABLE` / `PROXY_CONSTRUCTABLE` (`ObjectKind::proxy`).
    Proxy { target: ObjId, handler: ObjId, flags: u8 } = ObjectKind::PROXY_TAG,
    /// With one or two inline cells the count fits beside the tag.
    /// Otherwise the two words hold the side id and the `super` home.
    Closure { inline: u8, func: FuncId, slots: [UpvalueId; 2] } = ObjectKind::CLOSURE_TAG,
    ModuleNamespace(Box<ModuleNamespaceData>),
    ProxyRevoker(ObjId),
    Generator(Box<GeneratorData>),
    AsyncContext { promise: ObjId, frame: Option<Box<SuspendedFrame>> },
    AsyncResume {target:ObjId,is_reject:bool},
    AsyncFromSync(Box<AsyncFromSyncData>),
    Promise(Box<PromiseData>),
    PromiseResolver { is_reject: bool, promise: ObjId, resolved: std::rc::Rc<std::cell::Cell<bool>> },
    PromiseAllElement(Box<PromiseAllElemData>),
    PromiseFinallyThunk { on_finally: ObjId, ctor: ObjId, is_reject: bool },
    PromiseValueThunk { is_throw: bool, value: JsValue },
    ArrayBuffer(Box<ArrayBufferData>),
    /// Ranges are `u32`: no buffer exceeds `MAX_BUFFER_BYTES`
    /// (`ObjectKind::data_view` widens them).
    DataView { buffer: ObjId, byte_offset: u32, byte_len: u32 },
    TypedArray { kind: TypedArrayKind, buffer: ObjId, byte_offset: u32, len: u32 },
    Date(f64),
    RegExp(Rc<crate::regexp::CompiledRegExp>),
    RegExpStringIterator(Box<RegExpIterData>),
    Map(Box<MapData>),
    Set(Box<SetData>),
    /// Keys are objects, held weakly, or unregistered symbols, which live
    /// as long as the collection.
    WeakMap(Box<crate::fast_hash::FastHashMap<JsValue, JsValue>>),
    WeakSet(Box<crate::fast_hash::FastHashSet<JsValue>>),
    /// `target` is `UNDEFINED` once the collector cleared it.
    WeakRef { target: JsValue },
    FinalizationRegistry(Box<RegistryData>),
    IteratorHelper(Box<HelperData>),
    Intl(Box<IntlObject>),
    /// A native async task in flight (`Array.fromAsync`, `disposeAsync`).
    NativeAsync(Box<AsyncState>),
    DisposableStack(Box<DisposableData>),
    /// What `JSON.rawJSON` makes: `stringify` writes its text as it is.
    RawJson,
    /// `target` is `ObjId::NONE` once exhausted.
    MapIterator { target: ObjId, index: u32, kind: IterKind },
    SetIterator { target: ObjId, index: u32, kind: IterKind },
    ArrayIterator(Box<ArrayIterData>),
    StringIterator { string: StrId, byte_offset: usize },
    Ordinary,
    NativeFn { func: NativeFnId, name: Atom, length: u16, is_ctor: bool },
    BoundFn(Box<BoundFnData>),
    /// `map[i]` links a mapped `arguments` index to its parameter's cell
    /// until the index is deleted, redefined as an accessor or made
    /// read-only; an unmapped object has an empty map.
    Arguments(Box<Vec<Option<UpvalueId>>>),
    /// `new Number/String/Boolean` and `Object(symbol)`.
    BoxedPrimitive(JsValue),
    /// Marks an error instance; `message` and `stack` are own properties.
    Error,
    ShadowRealm(crate::vm::realm::RealmId),
    WrappedFunction { target: ObjId, realm: crate::vm::realm::RealmId },
    ModuleSource(StrId),
    Temporal(Box<crate::builtins::temporal::TemporalObj>),
    /// A wrapper for an object the embedder owns (a DOM node, later),
    /// without internal slots; it becomes `HostWithSlots` when it gets some.
    Host { class_id: HostClassId, data_id: u64 },
    HostWithSlots(Box<HostSlotsData>),
}

impl ObjectKind {
    pub const ARRAY_TAG: u8 = 0;
    // Only these two can be falsy.
    pub const HTML_DDA_TAG: u8 = 1;
    pub const PROXY_TAG: u8 = 2;
    pub const CLOSURE_TAG: u8 = 3;
}

/// How far past the dense prefix an indexed write may land and still grow it.
pub(crate) const ARRAY_GROW_GAP: usize = 1024;

/// UTF-16 length of a string value.
pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    }
}

impl Vm {
    #[inline]
    pub fn alloc_object(&mut self, proto: Option<ObjId>, kind: ObjectKind) -> ObjId {
        self.alloc_header(JsObject::new(proto, kind))
    }

    #[inline]
    pub(crate) fn alloc_header(&mut self, object: JsObject) -> ObjId {
        if let Some(p) = object.proto() {
            if !self.heap.obj(p).is_proto() {
                self.mark_proto(p);
            }
        }
        let id = self.heap.alloc_object(object);
        self.note_fn_realm(id);
        id
    }

    /// `{}`
    pub fn new_object(&mut self) -> ObjId {
        self.alloc_object(Some(self.realm.object_proto), ObjectKind::Ordinary)
    }

    #[inline]
    pub fn new_array(&mut self, elements: Vec<JsValue>) -> ObjId {
        let len = u32::try_from(elements.len()).expect("an array's length fits u32");
        self.alloc_array(elements, len)
    }

    #[inline]
    pub fn str_of(&self, id: StrId) -> &str {
        self.heap.str(id)
    }

    /// The property key as a script value: a string, or the symbol itself.
    pub fn atom_to_value(&mut self, a: Atom) -> JsValue {
        if self.atoms.is_symbol(a) {
            JsValue::from_sym(crate::value::SymId(a.0))
        } else if let Some(u) = self.atoms.as_utf16(a).cloned() {
            self.new_string_utf16(&u)
        } else {
            let s = self.atoms.to_rc(a);
            self.new_string_rc(s)
        }
    }

    #[inline]
    pub fn is_html_dda(&self, o: ObjId) -> bool {
        match self.heap.obj(o).kind {
            ObjectKind::HtmlDda => true,
            ObjectKind::Proxy { flags, .. } => flags & crate::object_data::PROXY_HTML_DDA != 0,
            _ => false,
        }
    }

    pub fn is_callable(&self, v: JsValue) -> bool {
        v.as_obj().is_some_and(|o| {
            matches!(
                self.heap.obj(o).kind,
                ObjectKind::Proxy { flags, .. } if flags & crate::object_data::PROXY_CALLABLE != 0
            ) || matches!(
                self.heap.obj(o).kind,
                ObjectKind::ProxyRevoker(_) |
                ObjectKind::Closure { .. } | ObjectKind::NativeFn { .. } | ObjectKind::BoundFn { .. } | ObjectKind::PromiseResolver { .. } | ObjectKind::PromiseAllElement { .. } | ObjectKind::PromiseFinallyThunk { .. } | ObjectKind::AsyncResume {..} | ObjectKind::PromiseValueThunk { .. } | ObjectKind::HtmlDda | ObjectKind::WrappedFunction { .. }
            )
        })
    }

    #[inline]
    pub fn is_proxy(&self, id: ObjId) -> bool {
        matches!(self.heap.obj(id).kind, ObjectKind::Proxy { .. })
    }

    pub fn is_module_ns(&self, id: ObjId) -> bool {
        matches!(self.heap.obj(id).kind, ObjectKind::ModuleNamespace(_))
    }

    pub fn has_proxy_in_chain(&self, id: ObjId) -> bool {
        if !self.has_proxy_proto && !self.has_deferred_ns { return self.is_proxy(id); }
        let mut cur = Some(id);
        for _ in 0..=512 {
            let Some(o) = cur else { return false };
            if self.is_proxy(o) || matches!(&self.heap.obj(o).kind, ObjectKind::ModuleNamespace(ns) if ns.deferred) { return true; }
            cur = self.heap.obj(o).proto();
        }
        true // A long chain takes the general property-key path.
    }

    /// Whether a prototype of `id` holds one of the indices `start..end` as
    /// an accessor or a read-only property, so that a write of that element
    /// to `id` is not a plain new data property. O(chain x indices), and
    /// only once such a property exists anywhere (`index_guards`).
    pub(crate) fn proto_guards_index(&self, id: ObjId, start: usize, end: usize) -> bool {
        if !self.index_guards { return false; }
        let mut cur = self.heap.obj(id).proto();
        for _ in 0..=512 {
            let Some(p) = cur else { return false };
            // These prototypes can intercept [[Set]] even without an own descriptor.
            if matches!(self.heap.obj(p).kind, ObjectKind::TypedArray { .. } | ObjectKind::ModuleNamespace(_)) { return true; }
            for i in start..end {
                let Some(key) = u32::try_from(i).ok().and_then(Atom::from_index) else { return true };
                if self.own_flags(p, key).is_some_and(|flags| !flags.writable()) { return true; }
            }
            cur = self.heap.obj(p).proto();
        }
        true // A long chain takes the general path.
    }

    pub fn is_array(&self, v: JsValue) -> bool {
        v.as_obj().is_some_and(|o| matches!(self.heap.obj(o).kind, ObjectKind::Array { .. }))
    }

    /// The dense elements of an array without holes or slow index
    /// properties: the fast path of the array built-ins.
    pub fn dense_elements(&self, id: ObjId) -> Option<&Vec<JsValue>> {
        self.heap.array(id).filter(|a| a.elements.len() == a.len as usize).map(|a| &a.elements)
    }

    pub fn dense_elements_mut(&mut self, id: ObjId) -> Option<&mut Vec<JsValue>> {
        if self.heap.shapes.is_dictionary(self.heap.obj(id).shape()) { return None; }
        self.heap.array_mut(id).filter(|a| a.length_writable && a.elements.len() == a.len as usize).map(|a| &mut a.elements)
    }

    /// Keeps an array's `len` equal to its dense prefix after a fast-path edit.
    pub fn sync_array_len(&mut self, id: ObjId) {
        if let Some(a) = self.heap.array_mut(id) {
            a.len = u32::try_from(a.elements.len()).expect("an array's length fits u32");
        }
    }

    fn boxed_string_index(&self, id: ObjId, key: Atom) -> Option<(StrId, usize)> {
        let index = key.as_index()? as usize;
        if let ObjectKind::BoxedPrimitive(value) = self.heap.obj(id).kind {
            return Some((value.as_str_id()?, index));
        }
        None
    }

    /// Tests property attributes without allocating a string for a virtual index.
    pub fn own_flags(&self, id: ObjId, key: Atom) -> Option<PropFlags> {
        let o = self.heap.obj(id);
        if !o.is_exotic() {
            let shape = self.heap.shapes.get(o.shape());
            return shape.find(key).map(|i| shape.props[i].flags);
        }
        if let ObjectKind::ModuleNamespace(ns) = &o.kind {
            if key == Atom::SYM_TO_STRING_TAG { return Some(PropFlags::NONE); }
            if ns.deferred && key == Atom::THEN { return None; }
            return ns.exports.iter().any(|&(k, _)| k == key).then_some(PropFlags(PropFlags::WRITABLE | PropFlags::ENUMERABLE));
        }
        if let Some(i) = self.typed_index(id,key) { return i.map(|_| self.typed_element_flags(id)); }
        if let Some((s, i)) = self.boxed_string_index(id, key) {
            if i < self.heap.str_entry(s).utf16_len() {
                return Some(PropFlags(PropFlags::ENUMERABLE));
            }
        }
        self.stored_own(id, key).map(|(_, flags)| flags)
    }

    /// `[[GetOwnProperty]]` without running script.
    pub fn get_own(&mut self, id: ObjId, key: Atom) -> Option<(SlotValue, PropFlags)> {
        let o = self.heap.obj(id);
        if !o.is_exotic() {
            let shape = self.heap.shapes.get(o.shape());
            let i = shape.find(key)?;
            let flags = shape.props[i].flags;
            let raw = o.get_slot_raw(i);
            if raw.is_hole() {
                let v = self.materialize_fn_prototype(id, i);
                return Some((SlotValue::Data(v), flags));
            }
            return Some((self.decode_slot(raw), flags));
        }
        if let Some(i) = self.typed_index(id,key) {
            return i.and_then(|i| self.typed_get(id, i)).map(|v| (SlotValue::Data(v), self.typed_element_flags(id)));
        }
        if let Some((s, i)) = self.boxed_string_index(id, key) {
            if let Some(value) = self.string_char_at(s, i) {
                return Some((SlotValue::Data(value), PropFlags(PropFlags::ENUMERABLE)));
            }
        }
        self.stored_own(id, key)
    }

    fn stored_own(&self, id: ObjId, key: Atom) -> Option<(SlotValue, PropFlags)> {
        let o = self.heap.obj(id);
        match &o.kind {
            &ObjectKind::Array(a) => {
                let a = self.heap.arrays.get_live(a.0);
                if let Some(i) = key.as_index() {
                    if let Some(v) = a.elements.get(i as usize) {
                        if !v.is_hole() {
                            return Some((SlotValue::Data(*v), PropFlags::DEFAULT));
                        }
                    }
                } else if key == Atom::LENGTH {
                    let flags = if a.length_writable { PropFlags(PropFlags::WRITABLE) } else { PropFlags::NONE };
                    return Some((SlotValue::Data(JsValue::number(a.len as f64)), flags));
                }
            }
            ObjectKind::BoxedPrimitive(v) if key == Atom::LENGTH => {
                if let Some(s) = v.as_str_id() {
                    let n = self.heap.str_entry(s).utf16_len();
                    return Some((SlotValue::Data(JsValue::number(n as f64)), PropFlags::NONE));
                }
            }
            _ => {}
        }
        let shape = self.heap.shapes.get(o.shape());
        let (raw, flags) = shape.find(key).map(|i| (o.get_slot_raw(i), shape.props[i].flags))?;
        if let ObjectKind::Arguments(map) = &o.kind {
            if let Some(Some(up)) = key.as_index().and_then(|i| map.get(i as usize)) {
                return Some((SlotValue::Data(self.mapped_value(*up)), flags));
            }
        }
        Some((self.decode_slot(raw), flags))
    }

    /// The live value of a mapped `arguments` index: its parameter's cell.
    fn mapped_value(&self, up: UpvalueId) -> JsValue {
        match self.heap.upvalue(up) {
            crate::gc::Upvalue::Open(at) => self.stack[at],
            crate::gc::Upvalue::Closed(v) => v,
        }
    }

    /// Keeps a mapped `arguments` index and its parameter in step: a data
    /// write reaches the parameter; an accessor or a read-only value ends
    /// the link.
    fn write_mapped(&mut self, id: ObjId, key: Atom, value: SlotValue, flags: PropFlags) {
        let Some(i) = key.as_index().map(|i| i as usize) else { return };
        let ObjectKind::Arguments(map) = &mut self.heap.obj_mut(id).kind else { return };
        let Some(up) = map.get(i).copied().flatten() else { return };
        let unmap = match value {
            SlotValue::Accessor { .. } => true,
            SlotValue::Data(v) => {
                match self.heap.upvalue(up) {
                    crate::gc::Upvalue::Open(at) => self.stack[at] = v,
                    crate::gc::Upvalue::Closed(_) => self.heap.set_upvalue(up, crate::gc::Upvalue::Closed(v)),
                }
                !flags.writable()
            }
        };
        if unmap {
            if let ObjectKind::Arguments(map) = &mut self.heap.obj_mut(id).kind {
                map[i] = None;
            }
        }
    }

    /// Ends the link of a mapped `arguments` index.
    pub fn unmap_argument(&mut self, id: ObjId, key: Atom) {
        if let (ObjectKind::Arguments(map), Some(i)) = (&mut self.heap.obj_mut(id).kind, key.as_index()) {
            if let Some(entry) = map.get_mut(i as usize) {
                *entry = None;
            }
        }
    }

    /// Moves the object to a private dictionary shape. An array's elements
    /// become ordinary index properties.
    pub fn to_dictionary(&mut self, id: ObjId) -> ShapeId {
        let old = self.heap.obj(id).shape();
        let dict = self.heap.shapes.to_dictionary(old);
        if dict == old {
            return dict;
        }
        let o = self.heap.obj_mut(id);
        let was_proto = o.is_proto();
        o.set_shape(dict);
        o.shape_flags &= !crate::object_slots::OBJ_FLAG_DENSE_PACKED;
        let moved = match o.kind {
            ObjectKind::Array(a) => std::mem::take(&mut self.heap.arrays.get_live_mut(a.0).elements),
            _ => Vec::new(),
        };
        if was_proto {
            self.bump_proto_epoch();
        }
        for (i, v) in moved.into_iter().enumerate() {
            if v.is_hole() {
                continue;
            }
            if let Some(atom) = Atom::from_index(i as u32) {
                let old_len = self.heap.shapes.prop_count(dict);
                self.heap.shapes.add(dict, atom, PropFlags::DEFAULT);
                self.heap.obj_mut(id).push_slot_raw(old_len, v);
                if old_len >= INLINE_SLOTS {
                    self.heap.note_alloc(8);
                }
            }
        }
        dict
    }

    /// Creates or replaces an own property, whatever its current attributes.
    pub fn define_own(&mut self, id: ObjId, key: Atom, value: SlotValue, flags: PropFlags) -> bool {
        let is_proto = self.heap.obj(id).is_proto();
        let exotic = self.heap.obj(id).is_exotic();
        if exotic {
            if let Some(index) = self.typed_index(id, key) {
                if let (Some(i), SlotValue::Data(v)) = (index, value) {
                    if flags == PropFlags::DEFAULT && !self.immutable_view(id) {
                        if let Some(bits) = self.typed_own_bits(id, v) { self.typed_store(id, i, bits); return true; }
                    }
                }
                return false;
            }
        }
        let flags = match value {
            SlotValue::Accessor { .. } => PropFlags((flags.0 | PropFlags::ACCESSOR) & !PropFlags::WRITABLE),
            SlotValue::Data(_) => PropFlags(flags.0 & !PropFlags::ACCESSOR),
        };
        if !flags.writable() && key.as_index().is_some() {
            self.index_guards = true;
        }
        let mut index_key = None;
        if exotic {
            if let ObjectKind::BoxedPrimitive(v) = self.heap.obj(id).kind {
                if v.is_string() && (key == Atom::LENGTH || self.boxed_string_index(id, key)
                    .is_some_and(|(s, i)| i < self.heap.str_entry(s).utf16_len())) {
                    return true;
                }
            }
            if matches!(self.heap.obj(id).kind, ObjectKind::Arguments { .. }) {
                self.write_mapped(id, key, value, flags);
            }
            let is_dict = self.heap.shapes.is_dictionary(self.heap.obj(id).shape());
            if let ObjectKind::Array(array) = self.heap.obj(id).kind {
                let a = self.heap.arrays.get_live_mut(array.0);
                if key == Atom::LENGTH {
                    let SlotValue::Data(v) = value else { return false };
                    let n = v.as_number().unwrap_or(0.0) as u32;
                    if !a.length_writable {
                        return n == a.len && !flags.writable();
                    }
                    let success = self.set_array_length(id, n);
                    if let Some(a) = self.heap.array_mut(id) {
                        a.length_writable = flags.writable();
                    }
                    if is_proto { self.bump_proto_epoch(); }
                    return success;
                }
                if let Some(i) = self.atoms.array_index(key) {
                    if i >= a.len && !a.length_writable {
                        return false;
                    }
                    let i = i as usize;
                    if let (false, SlotValue::Data(v), true) = (is_dict, value, flags == PropFlags::DEFAULT) {
                        if v.needs_gc_mark() { a.has_gc_refs = true; }
                        if i < a.elements.len() {
                            a.elements[i] = v;
                            if v.is_hole() { self.heap.obj_mut(id).shape_flags &= !crate::object_slots::OBJ_FLAG_DENSE_PACKED; }
                            if is_proto { self.bump_proto_epoch(); }
                            return true;
                        }
                        if i <= a.elements.len() + ARRAY_GROW_GAP {
                            let grown = i + 1 - a.elements.len();
                            a.elements.resize(i, JsValue::HOLE);
                            a.elements.push(v);
                            a.len = a.len.max(i as u32 + 1);
                            if grown > 1 || v.is_hole() {
                                self.heap.obj_mut(id).shape_flags &= !crate::object_slots::OBJ_FLAG_DENSE_PACKED;
                            }
                            self.heap.note_alloc(grown * 8);
                            if is_proto { self.bump_proto_epoch(); }
                            return true;
                        }
                    }
                    index_key = Some(i as u32);
                }
            }
            if index_key.is_some() && !is_dict {
                self.to_dictionary(id);
            }
        }
        let shape_id = self.heap.obj(id).shape();
        let shape = self.heap.shapes.get(shape_id);
        match shape.find_existing(key) {
            Some(i) => {
                let flags_changed = shape.props[i].flags != flags;
                if flags_changed {
                    let dict = self.to_dictionary(id);
                    self.heap.shapes.dict_set_flags(dict, i, flags);
                }
                self.write_slot_existing(id, i, value);
                if flags_changed || matches!(value, SlotValue::Accessor { .. }) {
                    self.slots_changed(id);
                }
            }
            None => {
                // An automatic transition must move an array's dense indices
                // into slots just like an explicit descriptor change.
                let shape_id = if exotic && shape.becomes_dictionary() && matches!(self.heap.obj(id).kind, ObjectKind::Array(_)) {
                    self.to_dictionary(id)
                } else { shape_id };
                let raw = self.encode_slot_new(value);
                self.append_property(id, shape_id, key, flags, raw);
            }
        }
        if let Some(i) = index_key {
            if let Some(a) = self.heap.array_mut(id) {
                a.len = a.len.max(i + 1);
            }
        }
        true
    }

    pub fn define_value(&mut self, id: ObjId, key: Atom, v: JsValue, flags: PropFlags) {
        self.define_own(id, key, SlotValue::Data(v), flags);
    }

    /// The standard configurable, read-only `Symbol.toStringTag` data property.
    pub fn define_tag(&mut self, id: ObjId, name: &str) {
        let tag = self.new_string(name);
        self.define_value(id, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    }

    /// `array.length = n`: shrinking drops the elements past the new length.
    pub fn set_array_length(&mut self, id: ObjId, requested: u32) -> bool {
        let o = self.heap.obj(id);
        let Some(&ArrayData { len, length_writable: true, .. }) = self.heap.array(id) else { return false };
        let shape_id = o.shape();
        let shape = self.heap.shapes.get(shape_id);
        let shrink_dict = shape.is_dictionary && requested < len;
        // ArraySetLength deletes in descending index order, stopping at the first
        // non-configurable index. Compute that boundary before removing slots.
        let new_len = if shrink_dict {
            shape.props.iter().filter(|p| !p.flags.configurable()).filter_map(|p| self.atoms.array_index(p.atom))
                .fold(requested, |limit, i| limit.max(i + 1))
        } else {
            requested
        };
        if let Some(a) = self.heap.array_mut(id) {
            a.len = new_len;
            a.elements.truncate(new_len as usize);
        }
        if shrink_dict {
            let is_proto = self.heap.obj(id).is_proto();
            for i in (0..self.heap.shapes.prop_count(shape_id)).rev() {
                let key = self.heap.shapes.get(shape_id).props[i].atom;
                if self.atoms.array_index(key).is_some_and(|index| index >= new_len) {
                    let old_len = self.heap.shapes.prop_count(shape_id);
                    self.heap.shapes.dict_remove(shape_id, i);
                    self.heap.obj_mut(id).remove_slot_raw(i, old_len);
                }
            }
            if is_proto { self.bump_proto_epoch(); }
        }
        new_len == requested
    }

    /// The caller has proved that the property is new and may be added.
    #[inline]
    pub(crate) fn append_property(&mut self, id: ObjId, shape: ShapeId, key: Atom, flags: PropFlags, raw: JsValue) {
        let old_len = self.heap.shapes.prop_count(shape);
        let next = self.heap.shapes.add(shape, key, flags);
        let o = self.heap.obj_mut(id);
        let was_proto = o.is_proto();
        o.set_shape(next);
        o.push_slot_raw(old_len, raw);
        if old_len >= INLINE_SLOTS { self.heap.note_alloc(8); }
        if was_proto { self.bump_proto_epoch(); }
    }

    /// `[[Delete]]`: false when the property is not configurable.
    pub fn delete_own(&mut self, id: ObjId, key: Atom) -> bool {
        if self.is_module_ns(id) { return crate::module::ns_delete_raw(self, id, key); }
        if let Some(i) = self.typed_index(id,key) { return i.is_none(); }
        if matches!(self.heap.obj(id).kind, ObjectKind::BoxedPrimitive(_))
            && self.own_flags(id, key).is_some_and(|flags| !flags.configurable()) {
            return false;
        }
        let is_proto = self.heap.obj(id).is_proto();
        if let Some(a) = self.heap.array_mut(id) {
            if key == Atom::LENGTH {
                return false;
            }
            if let Some(slot) = key.as_index().and_then(|i| a.elements.get_mut(i as usize)) {
                *slot = JsValue::HOLE;
                if is_proto { self.bump_proto_epoch(); }
                return true;
            }
        }
        let shape = self.heap.shapes.get(self.heap.obj(id).shape());
        let Some(i) = shape.find(key) else { return true };
        if !shape.props[i].flags.configurable() {
            return false;
        }
        let dict = self.to_dictionary(id);
        let old_len = self.heap.shapes.prop_count(dict);
        self.heap.shapes.dict_remove(dict, i);
        self.heap.obj_mut(id).remove_slot_raw(i, old_len);
        self.unmap_argument(id, key);
        self.slots_changed(id);
        true
    }

    /// `[[OwnPropertyKeys]]`: indices ascending, then strings and symbols in
    /// insertion order.
    pub fn own_keys(&self, id: ObjId) -> Vec<Atom> {
        if self.is_module_ns(id) { return crate::module::ns_own_keys_raw(self, id); }
        let o = self.heap.obj(id);
        let mut indices: Vec<u32> = Vec::new();
        let mut large_indices = Vec::new();
        let mut strings = Vec::new();
        let mut symbols = Vec::new();
        let mut has_length = false;
        match &o.kind {
            ObjectKind::TypedArray { buffer,len,.. } if self.buffer_len(*buffer).is_some() => indices.extend(0..*len),
            &ObjectKind::Array(a) => {
                has_length = true;
                indices.extend(self.heap.arrays.get_live(a.0).elements.iter().enumerate().filter(|(_, v)| !v.is_hole()).map(|(i, _)| i as u32));
            }
            ObjectKind::BoxedPrimitive(v) => {
                if let Some(s) = v.as_str_id() {
                    has_length = true;
                    indices.extend(0..self.heap.str_entry(s).utf16_len() as u32);
                }
            }
            _ => {}
        }
        let dense = indices.len();
        for p in self.heap.shapes.get(o.shape()).props.iter() {
            if self.atoms.is_private(p.atom) { continue; }
            if let Some(i) = p.atom.as_index() {
                indices.push(i);
            } else if self.atoms.is_symbol(p.atom) {
                symbols.push(p.atom);
            } else if let Some(i) = self.atoms.array_index(p.atom) {
                large_indices.push((i, p.atom));
            } else {
                strings.push(p.atom);
            }
        }
        if indices.len() > dense {
            indices.sort_unstable();
        }
        let mut keys: Vec<Atom> = indices.into_iter().filter_map(Atom::from_index).collect();
        large_indices.sort_unstable_by_key(|&(i, _)| i);
        keys.extend(large_indices.into_iter().map(|(_, key)| key));
        if has_length {
            keys.push(Atom::LENGTH);
        }
        keys.extend(strings);
        keys.extend(symbols);
        keys
    }

    /// `[[HasProperty]]`
    pub fn has_property(&self, id: ObjId, key: Atom) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            if let Some(i) = self.typed_index(c,key) { return i.is_some(); }
            if self.own_flags(c, key).is_some() {
                return true;
            }
            cur = self.heap.obj(c).proto();
        }
        false
    }

    /// The prototype a primitive's properties are looked up on.
    pub fn proto_of_primitive(&self, v: JsValue) -> Option<ObjId> {
        if v.is_string() {
            Some(self.realm.string_proto)
        } else if v.is_number() {
            Some(self.realm.number_proto)
        } else if v.is_bool() {
            Some(self.realm.boolean_proto)
        } else if v.is_symbol() {
            Some(self.realm.symbol_proto)
        } else if v.is_bigint() {
            Some(self.realm.bigint_proto)
        } else {
            None
        }
    }
}

impl JsContext<'_> {
    /// `[[Get]]` on an object, running a getter with `receiver` as `this`.
    pub fn get_prop(&mut self, obj: ObjId, key: Atom, receiver: JsValue) -> JsResult<JsValue> {
        let mut cur = obj;
        loop {
            let o = self.vm.heap.obj(cur);
            if !o.is_exotic() {
                let shape = self.vm.heap.shapes.get(o.shape());
                if let Some(i) = shape.find(key) {
                    let raw = o.get_slot_raw(i);
                    if raw.is_hole() {
                        return Ok(self.vm.materialize_fn_prototype(cur, i));
                    }
                    if let Some(acc_id) = raw.as_accessor() {
                        let get = self.vm.heap.accessor(acc_id).get;
                        return self.call_getter(cur, key, receiver, get);
                    }
                    return Ok(raw);
                }
                match o.proto() {
                    Some(p) => { cur = p; continue; }
                    None => return Ok(JsValue::UNDEFINED),
                }
            }
            if self.vm.is_module_ns(cur) { return crate::module::ns_get(self, cur, key); }
            if self.vm.has_proxies && self.vm.is_proxy(cur) { return proxy::proxy_get(self, cur, key, receiver); }
            match self.vm.get_own(cur, key) {
                Some((SlotValue::Data(v), _)) => return Ok(v),
                Some((SlotValue::Accessor { get, .. }, _)) => return self.call_getter(cur, key, receiver, get),
                None if self.vm.typed_index(cur,key).is_some() => return Ok(JsValue::UNDEFINED),
                None => match self.vm.heap.obj(cur).proto() {
                    Some(p) => cur = p,
                    None => return Ok(JsValue::UNDEFINED),
                },
            }
        }
    }

    fn call_getter(&mut self, holder: ObjId, key: Atom, receiver: JsValue, get: Option<ObjId>) -> JsResult<JsValue> {
        match get {
            Some(g) => {
                if g == self.vm.realm.throw_type_error && holder == self.vm.realm.function_proto {
                    if let Some(v) = crate::builtins::function::sloppy_fn_prop(self.vm, key, receiver) {
                        return Ok(v);
                    }
                }
                self.call(JsValue::from_obj(g), receiver, &[])
            }
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// `base[key]` for any value (ECMA-262 §13.3.2: GetValue of a property
    /// reference).
    pub fn get_v(&mut self, base: JsValue, key: Atom) -> JsResult<JsValue> {
        if let Some(o) = base.as_obj() {
            return self.get_prop(o, key, base);
        }
        if let Some(s) = base.as_str_id() {
            if key == Atom::LENGTH {
                return Ok(JsValue::number(self.vm.heap.str_entry(s).utf16_len() as f64));
            }
            if let Some(i) = key.as_index() {
                return Ok(self.vm.string_char_at(s, i as usize).unwrap_or(JsValue::UNDEFINED));
            }
        }
        match self.vm.proto_of_primitive(base) {
            Some(proto) => self.get_prop(proto, key, base),
            None => {
                let name = self.vm.atoms.to_rc(key);
                Err(self.vm.nullish_prop_error(base, "read", "reading", Some(&name)))
            }
        }
    }

    /// `obj.name` with a Rust string key.
    pub fn get_named(&mut self, base: JsValue, name: &str) -> JsResult<JsValue> {
        let key = self.vm.atoms.intern(name);
        self.get_v(base, key)
    }

    /// `[[Set]]` (ECMA-262 `OrdinarySet`). False when the write was refused.
    pub fn set_prop(&mut self, obj: ObjId, key: Atom, val: JsValue, receiver: JsValue) -> JsResult<bool> {
        let mut cur = Some(obj);
        while let Some(c) = cur {
            let o = self.vm.heap.obj(c);
            if !o.is_exotic() {
                let shape = self.vm.heap.shapes.get(o.shape());
                if let Some(i) = shape.find(key) {
                    let flags = shape.props[i].flags;
                    let raw = o.get_slot_raw(i);
                    if let Some(acc_id) = raw.as_accessor() {
                        return match self.vm.heap.accessor(acc_id).set {
                            Some(s) => { self.call(JsValue::from_obj(s), receiver, &[val])?; Ok(true) }
                            None => Ok(false),
                        };
                    }
                    if !flags.writable() { return Ok(false); }
                    if receiver.as_obj() == Some(c) {
                        self.vm.heap.obj_mut(c).set_slot_raw(i, val);
                        return Ok(true);
                    }
                    break;
                }
                cur = o.proto();
                continue;
            }
            if self.vm.is_module_ns(c) { return Ok(false); }
            if self.vm.has_proxies && self.vm.is_proxy(c) { return proxy::proxy_set(self, c, key, val, receiver); }
            if let Some(i) = self.vm.typed_index(c,key) {
                // No element of an immutable buffer is assigned, by any receiver.
                if self.vm.immutable_view(c) { return Ok(false); }
                if receiver.as_obj() == Some(c) {
                    // The index is checked after the value's conversion,
                    // which may resize the buffer: `typed_store` does it.
                    let raw = self.vm.numeric_key(key).flatten();
                    self.typed_set(c, raw, val)?;
                    return Ok(true);
                }
                if i.is_none() { return Ok(true); }
            }
            if let Some((slot, flags)) = self.vm.get_own(c, key) {
                match slot {
                    SlotValue::Accessor { set, .. } => {
                        return match set {
                            Some(s) => {
                                self.call(JsValue::from_obj(s), receiver, &[val])?;
                                Ok(true)
                            }
                            None => Ok(false),
                        };
                    }
                    SlotValue::Data(_) => {
                        if !flags.writable() {
                            return Ok(false);
                        }
                        if receiver.as_obj() == Some(c) {
                            return self.store_own(c, key, val, flags);
                        }
                        break;
                    }
                }
            }
            cur = self.vm.heap.obj(c).proto();
        }
        let Some(r) = receiver.as_obj() else { return Ok(false) };
        if cur.is_none() && r == obj && !self.vm.heap.obj(r).is_exotic() {
            let o = self.vm.heap.obj(r);
            if !o.extensible() { return Ok(false); }
            self.vm.append_property(r, o.shape(), key, PropFlags::DEFAULT, val);
            return Ok(true);
        }
        if (self.vm.has_proxies && self.vm.is_proxy(r)) || self.vm.is_module_ns(r) || self.vm.typed_index(r, key).is_some() {
            return self.with_temp_roots(|cx| {
                cx.root(receiver);
                cx.root(val);
                cx.root_atom(key);
                let desc = match cx.mop_get_own_prop(r, key)? {
                    Some(d) if d.is_accessor() || d.writable != Some(true) => return Ok(false),
                    Some(_) => PropDesc { value: Some(val), ..PropDesc::default() },
                    None => PropDesc::data(val),
                };
                cx.mop_define_own_prop(r, key, desc)
            });
        }
        if let Some((slot, flags)) = self.vm.get_own(r, key) {
            if matches!(slot, SlotValue::Accessor { .. }) || !flags.writable() {
                return Ok(false);
            }
            return self.store_own(r, key, val, flags);
        }
        if !self.vm.heap.obj(r).extensible() {
            return Ok(false);
        }
        Ok(self.vm.define_own(r, key, SlotValue::Data(val), PropFlags::DEFAULT))
    }

    /// `base[key] = val` for any value. False when the write was refused; a
    /// nullish base throws.
    pub fn set_v(&mut self, base: JsValue, key: Atom, val: JsValue) -> JsResult<bool> {
        if let Some(o) = base.as_obj() {
            return self.set_prop(o, key, val, base);
        }
        match self.vm.proto_of_primitive(base) {
            Some(proto) => self.set_prop(proto, key, val, base),
            None => {
                let name = self.vm.atoms.to_rc(key);
                Err(self.vm.nullish_prop_error(base, "set", "setting", Some(&name)))
            }
        }
    }

    /// As `set_v`, throwing a TypeError when the write is refused.
    pub fn set_or_throw(&mut self, base: JsValue, key: Atom, val: JsValue) -> JsResult<()> {
        if self.set_v(base, key, val)? {
            Ok(())
        } else {
            let name = self.vm.atoms.to_rc(key);
            Err(self.vm.throw_error(ErrorKind::TypeError, &format!("Cannot assign to read only property '{name}'")))
        }
    }

    /// `ToObject(v).length` as an integer in `0..2^53`.
    pub fn length_of(&mut self, v: JsValue) -> JsResult<usize> {
        if let Some(o) = v.as_obj() {
            let once = self.vm.typed_length_once == Some(o);
            match &self.vm.heap.obj(o).kind {
                &ObjectKind::Array(a) => return Ok(self.vm.heap.arrays.get_live(a.0).len as usize),
                &ObjectKind::TypedArray { len, .. } if once => {
                    self.vm.typed_length_once = None;
                    return Ok(len as usize);
                }
                _ => {}
            }
        }
        let len = self.get_v(v, Atom::LENGTH)?;
        let n = self.to_number(len)?;
        Ok(if n.is_nan() || n <= 0.0 { 0 } else { n.min(9007199254740991.0) as usize })
    }

    pub fn lookup_index_key(&self, index: usize) -> Option<Atom> {
        self.vm.atoms.lookup_index(index)
    }

    pub fn get_index(&mut self, base: JsValue, index: usize) -> JsResult<JsValue> {
        match self.lookup_index_key(index) {
            Some(key) => self.get_v(base, key),
            None if base.is_nullish() || base.as_obj().or_else(|| self.vm.proto_of_primitive(base))
                .is_some_and(|o| self.vm.has_proxy_in_chain(o)) => {
                let key = self.index_key(index);
                self.get_v(base, key)
            }
            None => Ok(JsValue::UNDEFINED),
        }
    }

    /// The property key of an array index of any size.
    pub fn index_key(&mut self, index: usize) -> Atom {
        match u32::try_from(index).ok().and_then(Atom::from_index) {
            Some(a) => a,
            None => self.vm.atoms.intern(&index.to_string()),
        }
    }
}
