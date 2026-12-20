//! Monomorphic, six-way polymorphic, and megamorphic inline caches.
//!
//! Mutable IC state lives in `GcHeap::ic_tables` (indexed by `FuncId`) and lazy
//! `Vm::mega_cache`, keeping `FunctionBytecode` immutable. `GcHeap::sweep`
//! weak-clears entries referencing unmarked `ShapeId`/`ObjId` BEFORE recycling IDs.

use crate::atom::Atom;
use crate::gc::GcHeap;
use crate::object::{JsObject, ObjectKind};
use crate::object_slots::{IC_ADD_MASK, IC_OWN_MASK, INLINE_SLOTS, OBJ_FLAG_EXTENSIBLE};
use crate::value::{FuncId, JsValue, ObjId, ShapeId};
use crate::vm::Vm;
use std::mem::size_of;

pub const POLY_IC_LIMIT: usize = 6;

/// A typed array and an array can have the same shape and prototype but
/// disagree about which properties they handle themselves (e.g. length).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiverKind {
    Plain,
    Array,
    TypedArray,
}

impl ReceiverKind {
    #[inline]
    fn matches(self, obj: &JsObject) -> bool {
        match self {
            Self::Plain => !obj.is_exotic(),
            Self::Array => matches!(obj.kind, ObjectKind::Array(_)),
            Self::TypedArray => matches!(obj.kind, ObjectKind::TypedArray { .. }),
        }
    }
}

/// One tag for every monomorphic case. Poly boxes contain only monomorphic
/// entries, and all three cache tiers use the same guards and weak sweep.
#[derive(Clone, Debug, Default)]
pub(crate) enum IcSite {
    #[default]
    Empty,
    OwnData { shape: ShapeId, slot: u16 },
    /// Dictionary edits can move slots without changing the shape ID.
    /// Keep a position hint and check the live descriptor on every use.
    DictionaryData { atom: Atom, slot: u32 },
    /// Unlike inherited accessors, two receivers with identical own layouts
    /// can have different functions. Always read the current pair at this slot.
    OwnAccessor { shape: ShapeId, slot: u16 },
    ProtoData { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, holder: ObjId, holder_slot: u16 },
    /// The entire chain was checked through its null prototype.
    Absent { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, kind: ReceiverKind },
    /// The pair itself is mutable, so load it through the guarded holder.
    ProtoGetter { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, holder: ObjId, holder_slot: u16, kind: ReceiverKind },
    ProtoSetter { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, holder: ObjId, holder_slot: u16, kind: ReceiverKind },
    ArrayProto { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, holder: ObjId, holder_slot: u16, kind: ReceiverKind },
    ArrayLength,
    PrimProto { prim_kind: u8, realm: u16, epoch: u64, holder: ObjId, holder_slot: u16 },
    SetOwnWritable { shape: ShapeId, slot: u16 },
    SetTransitionAdd { old_shape: ShapeId, receiver_proto: ObjId, epoch: u64, new_shape: ShapeId, slot: u16 },
    GlobalLex { epoch: u64, lex_idx: u32, is_const: bool },
    GlobalSlot { epoch: u64, slot: u16, writable: bool },
    Poly { len: u8, entries: Box<[IcSite; POLY_IC_LIMIT]> },
    Megamorphic,
}

const _: () = assert!(size_of::<IcSite>() <= 24);

impl IcSite {
    pub(crate) fn is_stale(&self, proto_epoch: u64, global_epoch: u64) -> bool {
        match *self {
            Self::ProtoData { epoch, .. } | Self::ArrayProto { epoch, .. } | Self::Absent { epoch, .. }
            | Self::ProtoGetter { epoch, .. } | Self::ProtoSetter { epoch, .. }
            | Self::PrimProto { epoch, .. } | Self::SetTransitionAdd { epoch, .. } => epoch != proto_epoch,
            Self::GlobalLex { epoch, .. } | Self::GlobalSlot { epoch, .. } => epoch != global_epoch,
            Self::Empty => true,
            _ => false,
        }
    }

    fn same_guard(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::OwnData { shape: a, .. }, Self::OwnData { shape: b, .. })
            | (Self::OwnAccessor { shape: a, .. }, Self::OwnAccessor { shape: b, .. })
            | (Self::SetOwnWritable { shape: a, .. }, Self::SetOwnWritable { shape: b, .. }) => a == b,
            (Self::DictionaryData { slot: a, .. }, Self::DictionaryData { slot: b, .. }) => a == b,
            (Self::ProtoData { receiver_shape: sa, receiver_proto: pa, .. }, Self::ProtoData { receiver_shape: sb, receiver_proto: pb, .. })
            | (Self::SetTransitionAdd { old_shape: sa, receiver_proto: pa, .. }, Self::SetTransitionAdd { old_shape: sb, receiver_proto: pb, .. }) => sa == sb && pa == pb,
            (Self::ProtoGetter { receiver_shape: sa, receiver_proto: pa, kind: ka, .. }, Self::ProtoGetter { receiver_shape: sb, receiver_proto: pb, kind: kb, .. })
            | (Self::ArrayProto { receiver_shape: sa, receiver_proto: pa, kind: ka, .. }, Self::ArrayProto { receiver_shape: sb, receiver_proto: pb, kind: kb, .. })
            | (Self::ProtoSetter { receiver_shape: sa, receiver_proto: pa, kind: ka, .. }, Self::ProtoSetter { receiver_shape: sb, receiver_proto: pb, kind: kb, .. }) => sa == sb && pa == pb && ka == kb,
            (Self::ArrayLength, Self::ArrayLength) => true,
            (Self::PrimProto { prim_kind: ka, realm: ra, .. }, Self::PrimProto { prim_kind: kb, realm: rb, .. }) => ka == kb && ra == rb,
            (Self::GlobalLex { .. } | Self::GlobalSlot { .. }, Self::GlobalLex { .. } | Self::GlobalSlot { .. }) => true,
            _ => false,
        }
    }

    fn is_live(&self, shape_live: &dyn Fn(ShapeId) -> bool, obj_live: &dyn Fn(ObjId) -> bool) -> bool {
        match *self {
            Self::OwnData { shape, .. } | Self::OwnAccessor { shape, .. } | Self::SetOwnWritable { shape, .. } => shape_live(shape),
            Self::ProtoData { receiver_shape, receiver_proto, holder, .. }
            | Self::ProtoGetter { receiver_shape, receiver_proto, holder, .. }
            | Self::ProtoSetter { receiver_shape, receiver_proto, holder, .. }
            | Self::ArrayProto { receiver_shape, receiver_proto, holder, .. } => {
                shape_live(receiver_shape) && obj_live(receiver_proto) && obj_live(holder)
            }
            Self::PrimProto { holder, .. } => obj_live(holder),
            Self::Absent { receiver_shape, receiver_proto, .. } => {
                shape_live(receiver_shape) && (receiver_proto == ObjId::NONE || obj_live(receiver_proto))
            }
            Self::SetTransitionAdd { old_shape, receiver_proto, new_shape, .. } => {
                shape_live(old_shape) && shape_live(new_shape) && (receiver_proto == ObjId::NONE || obj_live(receiver_proto))
            }
            _ => true,
        }
    }

    /// Heap bytes added on first promotion to a polymorphic site.
    pub fn insert(&mut self, entry: Self, proto_epoch: u64, global_epoch: u64) -> usize {
        debug_assert!(!matches!(entry, Self::Empty | Self::Poly { .. } | Self::Megamorphic));
        // A missing optional field has no slot to specialize. Keep a single
        // negative hint until a positive lookup supplies the site's shape.
        if matches!(self, Self::Absent { .. }) {
            *self = entry;
            return 0;
        }
        if matches!(entry, Self::Absent { .. }) && !self.is_stale(proto_epoch, global_epoch) {
            return 0;
        }
        match self {
            Self::Poly { len, entries } => {
                let n = *len as usize;
                if let Some(s) = entries[..n].iter_mut().find(|s| s.same_guard(&entry) || s.is_stale(proto_epoch, global_epoch)) {
                    *s = entry;
                } else if n < POLY_IC_LIMIT {
                    entries[n] = entry;
                    *len += 1;
                } else {
                    *self = Self::Megamorphic;
                }
            }
            Self::Megamorphic => {}
            _ if self.is_stale(proto_epoch, global_epoch) || self.same_guard(&entry) => *self = entry,
            _ => {
                let mut entries = Box::new([const { Self::Empty }; POLY_IC_LIMIT]);
                entries[0] = std::mem::take(self);
                entries[1] = entry;
                *self = Self::Poly { len: 2, entries };
                return size_of::<[Self; POLY_IC_LIMIT]>();
            }
        }
        0
    }

    pub fn sweep(&mut self, shape_live: &dyn Fn(ShapeId) -> bool, obj_live: &dyn Fn(ObjId) -> bool) {
        if let Self::Poly { len, entries } = self {
            let mut write = 0usize;
            for i in 0..*len as usize {
                if entries[i].is_live(shape_live, obj_live) {
                    entries.swap(write, i);
                    write += 1;
                }
            }
            match write {
                0 => *self = Self::Empty,
                1 => *self = std::mem::take(&mut entries[0]),
                _ => {
                    entries[write..*len as usize].fill(Self::Empty);
                    *len = write as u8;
                }
            }
        } else if !self.is_live(shape_live, obj_live) {
            *self = Self::Empty;
        }
    }

    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Poly { .. } => size_of::<[Self; POLY_IC_LIMIT]>(),
            _ => 0,
        }
    }
}

const MEGA_CACHE_BITS: usize = 12;
const MEGA_CACHE_LEN: usize = 1 << MEGA_CACHE_BITS;

#[derive(Clone)]
struct MegaEntry {
    atom: Atom,
    site: IcSite,
}

const _: () = assert!(size_of::<MegaEntry>() <= 32);

#[derive(Default)]
pub struct MegaCache {
    entries: Option<Box<[MegaEntry]>>,
}

impl MegaCache {
    #[inline]
    pub fn new() -> Self { Self::default() }

    // Hash the full receiver and direction so getters and setters can coexist
    // and different prototypes of the same shape need only one probe each.
    #[inline(always)]
    fn idx(shape: ShapeId, proto: u32, atom: Atom, write: bool) -> usize {
        let hash = shape.0.wrapping_mul(0x9E37_79B1) ^ atom.0.wrapping_mul(0x85EB_CA77)
            ^ proto.wrapping_mul(0xC2B2_AE3D) ^ ((write as u32) << 31);
        (hash >> (32 - MEGA_CACHE_BITS)) as usize
    }

    /// A candidate only. The caller checks the same guards as a local IC,
    /// including the epoch and both shape IDs of a transition on a write.
    #[inline]
    pub(crate) fn ic_entry(&self, obj: &JsObject, atom: Atom, write: bool) -> Option<&IcSite> {
        let e = &self.entries.as_deref()?[Self::idx(obj.shape(), obj.proto_raw, atom, write)];
        (e.atom == atom).then_some(&e.site)
    }

    /// Optional fields keep the local prediction for layouts that have
    /// the property. Other layouts can reuse an absence proved elsewhere.
    #[inline]
    pub(crate) fn missing(&self, heap: &GcHeap, obj: &JsObject, atom: Atom, epoch: u64) -> Option<JsValue> {
        let row @ IcSite::Absent { .. } = self.ic_entry(obj, atom, false)? else { return None };
        match_row(heap, row, obj, epoch)
    }

    pub(crate) fn insert(&mut self, obj: &JsObject, atom: Atom, write: bool, site: IcSite) -> usize {
        debug_assert!(!matches!(site, IcSite::Poly { .. } | IcSite::Megamorphic));
        let mut grown = 0;
        let entries = self.entries.get_or_insert_with(|| {
            grown = size_of::<MegaEntry>() * MEGA_CACHE_LEN;
            vec![MegaEntry { atom: Atom::EMPTY, site: IcSite::Empty }; MEGA_CACHE_LEN].into_boxed_slice()
        });
        let shape = match site {
            IcSite::SetTransitionAdd { old_shape, .. } => old_shape,
            _ => obj.shape(),
        };
        entries[Self::idx(shape, obj.proto_raw, atom, write)] = MegaEntry { atom, site };
        grown
    }

    pub fn sweep(&mut self, shape_live: &dyn Fn(ShapeId) -> bool, obj_live: &dyn Fn(ObjId) -> bool, atom_live: &dyn Fn(Atom) -> bool) {
        let Some(entries) = self.entries.as_deref_mut() else { return };
        for e in entries.iter_mut() {
            // A negative entry's key need not be held by any live shape.
            if !e.site.is_live(shape_live, obj_live) || !atom_live(e.atom) {
                e.site = IcSite::Empty;
            }
        }
    }

    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.entries.as_deref().map_or(0, std::mem::size_of_val)
    }
}

pub(crate) const STRING_KIND: u8 = 1;

#[inline(always)]
pub(crate) fn prim_kind_of(v: JsValue) -> u8 {
    if v.is_number() { 0 } else if v.is_string() { STRING_KIND } else if v.is_bool() { 2 } else if v.is_symbol() { 3 } else { 4 }
}

pub(crate) enum GetHit {
    Value(JsValue),
    Getter(ObjId),
}

pub(crate) enum SetHit {
    Stored,
    Setter(ObjId),
}

#[inline(always)]
fn match_data(heap: &GcHeap, entry: &IcSite, obj: &JsObject, proto_epoch: u64) -> Option<JsValue> {
    match entry {
        IcSite::Poly { len, entries } => match_rows(heap, &entries[..*len as usize], obj, proto_epoch),
        one => match_row(heap, one, obj, proto_epoch),
    }
}

#[inline(never)]
fn match_rows(heap: &GcHeap, rows: &[IcSite], obj: &JsObject, proto_epoch: u64) -> Option<JsValue> {
    rows.iter().find_map(|e| match_row(heap, e, obj, proto_epoch))
}

#[inline(always)]
pub(crate) fn match_row(heap: &GcHeap, entry: &IcSite, obj: &JsObject, proto_epoch: u64) -> Option<JsValue> {
    let v = match *entry {
        IcSite::OwnData { shape, slot } if (obj.shape_flags & IC_OWN_MASK) == shape.0 =>
            obj.slot_or_hole(slot.into()),
        IcSite::DictionaryData { atom, slot } if !obj.is_exotic() => {
            let prop = heap.shapes.get(obj.shape()).props.get(slot as usize)?;
            if prop.atom != atom || prop.flags.accessor() { return None; }
            obj.slot_or_hole(slot as usize)
        }
        IcSite::ProtoData { receiver_shape, receiver_proto, epoch, holder, holder_slot }
            if (obj.shape_flags & IC_OWN_MASK) == receiver_shape.0 && obj.proto_raw == receiver_proto.0 && epoch == proto_epoch =>
        {
            heap.objects.get(holder.0)?.slot_or_hole(holder_slot as usize)
        }
        IcSite::ArrayProto { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind }
            if obj.shape() == receiver_shape && obj.proto_raw == receiver_proto.0 && epoch == proto_epoch
                && kind.matches(obj) =>
        {
            heap.objects.get(holder.0)?.slot_or_hole(holder_slot as usize)
        }
        IcSite::Absent { receiver_shape, receiver_proto, epoch, kind }
            if obj.shape() == receiver_shape && obj.proto_raw == receiver_proto.0 && epoch == proto_epoch
                && kind.matches(obj) => JsValue::UNDEFINED,
        IcSite::ArrayLength => match obj.kind {
            ObjectKind::Array(a) => JsValue::from_u32(heap.arrays.get_live(a.0).len),
            _ => return None,
        },
        _ => return None,
    };
    (!v.is_hole()).then_some(v)
}

fn match_get_obj(heap: &GcHeap, entry: &IcSite, obj: &JsObject, proto_epoch: u64) -> Option<GetHit> {
    match *entry {
        IcSite::ProtoGetter { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind }
            if obj.shape() == receiver_shape && obj.proto_raw == receiver_proto.0 && epoch == proto_epoch && kind.matches(obj) =>
        {
            let id = heap.obj(holder).slot_or_hole(holder_slot as usize).as_accessor()?;
            heap.accessor(id).get.map(GetHit::Getter)
        }
        IcSite::OwnAccessor { shape, slot } if (obj.shape_flags & IC_OWN_MASK) == shape.0 => {
            let pair = heap.accessor(obj.get_slot_raw(slot as usize).as_accessor()?);
            pair.get.map(GetHit::Getter)
        }
        _ => match_row(heap, entry, obj, proto_epoch).map(GetHit::Value),
    }
}

#[inline(always)]
pub(crate) fn ic_get_prop_fast(heap: &GcHeap, sites: &[IcSite], ic: u16, base: JsValue, proto_epoch: u64) -> Option<JsValue> {
    let obj = heap.objects.get(base.as_obj()?.0)?;
    ic_get_object_fast(heap, sites, ic, obj, proto_epoch)
}

#[inline(always)]
pub(crate) fn ic_get_object_fast(heap: &GcHeap, sites: &[IcSite], ic: u16, obj: &JsObject, proto_epoch: u64) -> Option<JsValue> {
    match_data(heap, sites.get(ic as usize)?, obj, proto_epoch)
}

/// Primitive receivers and the VM-wide table need the atom as well as the site.
#[inline]
pub(crate) fn ic_get_prop_cached(vm: &Vm, func: FuncId, ic: u16, atom: Atom, base: JsValue) -> Option<GetHit> {
    let (heap, pe) = (&vm.heap, vm.proto_epoch);
    // A caller can try a leaf before its first frame has allocated the table.
    let site = heap.ic_tables.get(func.0 as usize)?.get(ic as usize)?;
    if let Some(oid) = base.as_obj() {
        let obj = heap.obj(oid);
        let check = |e: &IcSite| match_get_obj(heap, e, obj, pe);
        let hit = match site {
            IcSite::Megamorphic => return check(vm.mega_cache.ic_entry(obj, atom, false)?),
            IcSite::Poly { len, entries } => entries[..*len as usize].iter().find_map(check),
            _ => check(site),
        };
        return hit.or_else(|| vm.mega_cache.missing(heap, obj, atom, pe).map(GetHit::Value));
    }
    if base.is_nullish() { return None; }
    if let Some(s) = base.as_str_id().filter(|_| atom == Atom::LENGTH) {
        return Some(GetHit::Value(JsValue::number(heap.str_entry(s).utf16_len() as f64)));
    }
    let pk = prim_kind_of(base);
    let check = |e: &IcSite| match *e {
        IcSite::PrimProto { prim_kind, realm, epoch, holder, holder_slot }
            if prim_kind == pk && realm == vm.current_realm.0 && epoch == pe =>
        {
            let v = heap.obj(holder).get_slot_raw(holder_slot as usize);
            (!v.is_hole()).then_some(GetHit::Value(v))
        }
        _ => None,
    };
    match site {
        IcSite::Poly { len, entries } => entries[..*len as usize].iter().find_map(check),
        _ => check(site),
    }
}

enum SetAction {
    Overwrite(u16),
    TransitionAdd { new_shape: ShapeId, slot: u16 },
    Setter(ObjId, u16),
    OwnAccessor(u16),
}

#[inline(always)]
fn match_set_entry(entry: &IcSite, obj: &JsObject, pe: u64, define: bool) -> Option<SetAction> {
    let sf = obj.shape_flags;
    match *entry {
        IcSite::SetOwnWritable { shape, slot } if (sf & IC_OWN_MASK) == shape.0 => Some(SetAction::Overwrite(slot)),
        IcSite::SetTransitionAdd { old_shape, receiver_proto, epoch, new_shape, slot }
            if (sf & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)
                && (define || (obj.proto_raw == receiver_proto.0 && epoch == pe)) =>
        {
            Some(SetAction::TransitionAdd { new_shape, slot })
        }
        IcSite::ProtoSetter { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind }
            if !define && obj.shape() == receiver_shape && obj.proto_raw == receiver_proto.0 && epoch == pe && kind.matches(obj) =>
        {
            Some(SetAction::Setter(holder, holder_slot))
        }
        IcSite::OwnAccessor { shape, slot } if !define && (sf & IC_OWN_MASK) == shape.0 => Some(SetAction::OwnAccessor(slot)),
        _ => None,
    }
}

#[inline(always)]
fn apply_set(heap: &mut GcHeap, func: FuncId, ic: u16, oid: ObjId, val: JsValue, pe: u64, define: bool, mega: Option<(&MegaCache, Atom)>) -> Option<SetHit> {
    let site = heap.ic_tables.get(func.0 as usize)?.get(ic as usize)?;
    let obj = heap.objects.get_mut(oid.0)?;
    let action = match site {
        IcSite::Poly { len, entries } => entries[..*len as usize].iter().find_map(|e| match_set_entry(e, obj, pe, define)),
        IcSite::Megamorphic => {
            let (cache, atom) = mega?;
            match_set_entry(cache.ic_entry(obj, atom, true)?, obj, pe, define)
        }
        _ => match_set_entry(site, obj, pe, define),
    };
    match action? {
        SetAction::Overwrite(slot) => obj.set_slot_raw(slot as usize, val),
        SetAction::TransitionAdd { new_shape, slot } => {
            obj.set_shape(new_shape);
            obj.push_slot_raw(slot as usize, val);
            if (slot as usize) >= INLINE_SLOTS { heap.note_alloc(8); }
        }
        SetAction::Setter(holder, slot) => {
            let id = heap.obj(holder).slot_or_hole(slot as usize).as_accessor()?;
            return heap.accessor(id).set.map(SetHit::Setter);
        }
        SetAction::OwnAccessor(slot) => {
            let id = obj.get_slot_raw(slot as usize).as_accessor()?;
            return heap.accessor(id).set.map(SetHit::Setter);
        }
    }
    Some(SetHit::Stored)
}

#[inline(always)]
pub(crate) fn ic_set_prop_fast(heap: &mut GcHeap, func: FuncId, ic: u16, base: JsValue, val: JsValue) -> bool {
    let Some(oid) = base.as_obj() else { return false };
    let Some(site) = heap.ic_tables.get(func.0 as usize).and_then(|sites| sites.get(ic as usize)) else { return false };
    let Some(obj) = heap.objects.get_mut(oid.0) else { return false };
    let key = obj.shape_flags & IC_OWN_MASK;
    let check = |e: &IcSite| match *e {
        IcSite::SetOwnWritable { shape, slot } if shape.0 == key => Some(slot),
        _ => None,
    };
    let slot = match site {
        IcSite::Poly { len, entries } => entries[..*len as usize].iter().find_map(check),
        _ => check(site),
    };
    let Some(slot) = slot else { return false };
    obj.set_slot_raw(slot as usize, val);
    true
}

#[inline]
pub(crate) fn ic_set_prop_cached(vm: &mut Vm, func: FuncId, ic: u16, atom: Atom, base: JsValue, val: JsValue) -> Option<SetHit> {
    apply_set(&mut vm.heap, func, ic, base.as_obj()?, val, vm.proto_epoch, false, Some((&vm.mega_cache, atom)))
}

#[inline(never)]
pub(crate) fn ic_define_prop_fast(heap: &mut GcHeap, func: FuncId, ic: u16, oid: ObjId, val: JsValue) -> bool {
    apply_set(heap, func, ic, oid, val, 0, true, None).is_some()
}
/// The global a site names. All its entries share a guard, so it has one.
#[inline(always)]
pub(crate) fn ic_get_global_fast(heap: &GcHeap, lex: &crate::vm::GlobalLexTable, global: ObjId, global_epoch: u64, sites: &[IcSite], ic: u16) -> Option<JsValue> {
    let v = match *sites.get(ic as usize)? {
        IcSite::GlobalSlot { epoch, slot, .. } if epoch == global_epoch => heap.objects.get(global.0)?.slot_or_hole(slot as usize),
        IcSite::GlobalLex { epoch, lex_idx, .. } if epoch == global_epoch => lex.get_slot(lex_idx).0,
        _ => return None,
    };
    (!v.is_hole()).then_some(v)
}

#[inline(always)]
fn match_set_global(vm: &Vm, entry: &IcSite) -> Option<(Option<ObjId>, u32)> {
    match *entry {
        IcSite::GlobalLex { epoch, lex_idx, is_const: false } if epoch == vm.global_epoch => {
            (!vm.global_lex.get_slot(lex_idx).0.is_hole()).then_some((None, lex_idx))
        }
        IcSite::GlobalSlot { epoch, slot, writable: true } if epoch == vm.global_epoch => {
            Some((Some(vm.global), slot.into()))
        }
        _ => None,
    }
}

#[inline(always)]
pub(crate) fn ic_set_global_fast(vm: &mut Vm, func: FuncId, ic: u16, val: JsValue) -> bool {
    let found = match_set_global(vm, vm.heap.ic_site(func, ic));
    match found {
        Some((None, idx)) => { vm.global_lex.set_slot(idx, val); true }
        Some((Some(global), slot)) => { vm.heap.obj_mut(global).set_slot_raw(slot as usize, val); true }
        None => false,
    }
}
