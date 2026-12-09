//! Monomorphic, 4-way polymorphic, and megamorphic inline caches (`Slice 2`).
//!
//! Mutable IC state lives in `GcHeap::ic_tables` (indexed by `FuncId`) and lazy
//! `Vm::mega_cache`, keeping `FunctionBytecode` immutable. `GcHeap::sweep`
//! weak-clears entries referencing unmarked `ShapeId`/`ObjId` BEFORE recycling IDs.

use crate::atom::Atom;
use crate::gc::GcHeap;
use crate::object::{JsObject, ObjectKind};
use crate::object_slots::{
    IC_ADD_MASK, IC_OWN_MASK, INLINE_SLOTS, OBJ_FLAG_EXOTIC, OBJ_FLAG_EXTENSIBLE, SHAPE_ID_MASK,
};
use crate::value::{FuncId, JsValue, ObjId, ShapeId};
use crate::vm::Vm;

pub const POLY_IC_LIMIT: usize = 4;

#[derive(Clone, Copy, Debug)]
pub enum IcEntry {
    Empty,
    /// Own non-exotic data property (`(obj.shape_flags & IC_OWN_MASK) == shape.0`).
    OwnData { shape: ShapeId, slot: u16 },
    /// Inherited data property on a prototype holder (`!exotic` receiver).
    ProtoData { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, holder: ObjId, holder_slot: u16 },
    /// Inherited property on an `Array` (`key != length` and not an array index).
    ArrayProto { receiver_shape: ShapeId, receiver_proto: ObjId, epoch: u64, holder: ObjId, holder_slot: u16 },
    /// Fast `Array.length` read (only populated at sites whose atom is `Atom::LENGTH`).
    ArrayLength,
    /// Inherited property lookup on a primitive (`0=Num, 1=Str, 2=Bool, 3=Sym, 4=BigInt`).
    PrimProto { prim_kind: u8, realm: u16, epoch: u64, holder: ObjId, holder_slot: u16 },
    /// Own writable non-accessor data property overwrite (`SetPropIC` / `DefinePropIC`).
    SetOwnWritable { shape: ShapeId, slot: u16 },
    /// Own new property via shared shape transition (`SetPropIC` / `DefinePropIC`).
    SetTransitionAdd { old_shape: ShapeId, receiver_proto: ObjId, epoch: u64, new_shape: ShapeId, slot: u16 },
    /// Script top-level lexical binding (`let`/`const`/`class`) in `Vm::global_lex`.
    GlobalLex { realm: u16, lex_epoch: u32, lex_idx: u32, is_const: bool },
    /// Global object own data property (`Math`, `Object`, `fib`, `var x`).
    GlobalSlot { realm: u16, global: ObjId, global_shape: ShapeId, lex_epoch: u32, slot: u16, writable: bool },
}

const _: () = assert!(std::mem::size_of::<IcEntry>() <= 24);

impl IcEntry {
    #[inline]
    pub fn is_empty(&self) -> bool { matches!(self, Self::Empty) }

    #[inline]
    pub fn is_stale(&self, proto_epoch: u64, lex_epoch: u32) -> bool {
        match *self {
            Self::ProtoData { epoch, .. } | Self::ArrayProto { epoch, .. }
            | Self::PrimProto { epoch, .. } | Self::SetTransitionAdd { epoch, .. } => epoch != proto_epoch,
            Self::GlobalLex { lex_epoch: le, .. } | Self::GlobalSlot { lex_epoch: le, .. } => le != lex_epoch,
            _ => false,
        }
    }

    #[inline]
    pub fn same_guard(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::OwnData { shape: a, .. }, Self::OwnData { shape: b, .. })
            | (Self::SetOwnWritable { shape: a, .. }, Self::SetOwnWritable { shape: b, .. }) => a == b,
            (Self::ProtoData { receiver_shape: sa, receiver_proto: pa, .. }, Self::ProtoData { receiver_shape: sb, receiver_proto: pb, .. })
            | (Self::ArrayProto { receiver_shape: sa, receiver_proto: pa, .. }, Self::ArrayProto { receiver_shape: sb, receiver_proto: pb, .. })
            | (Self::SetTransitionAdd { old_shape: sa, receiver_proto: pa, .. }, Self::SetTransitionAdd { old_shape: sb, receiver_proto: pb, .. }) => sa == sb && pa == pb,
            (Self::ArrayLength, Self::ArrayLength) => true,
            (Self::PrimProto { prim_kind: ka, realm: ra, .. }, Self::PrimProto { prim_kind: kb, realm: rb, .. }) => ka == kb && ra == rb,
            (Self::GlobalLex { realm: ra, .. }, Self::GlobalLex { realm: rb, .. }) => ra == rb,
            (Self::GlobalSlot { realm: ra, global: ga, .. }, Self::GlobalSlot { realm: rb, global: gb, .. }) => ra == rb && ga == gb,
            _ => false,
        }
    }

    #[inline]
    pub fn is_live(&self, shape_live: &dyn Fn(ShapeId) -> bool, obj_live: &dyn Fn(ObjId) -> bool) -> bool {
        match *self {
            Self::Empty | Self::ArrayLength | Self::GlobalLex { .. } => true,
            Self::OwnData { shape, .. } | Self::SetOwnWritable { shape, .. } => shape_live(shape),
            Self::ProtoData { receiver_shape, receiver_proto, holder, .. }
            | Self::ArrayProto { receiver_shape, receiver_proto, holder, .. } => {
                shape_live(receiver_shape) && (receiver_proto == ObjId::NONE || obj_live(receiver_proto)) && obj_live(holder)
            }
            Self::PrimProto { holder, .. } => obj_live(holder),
            Self::SetTransitionAdd { old_shape, receiver_proto, new_shape, .. } => {
                shape_live(old_shape) && shape_live(new_shape) && (receiver_proto == ObjId::NONE || obj_live(receiver_proto))
            }
            Self::GlobalSlot { global, global_shape, .. } => obj_live(global) && shape_live(global_shape),
        }
    }
}

/// 24 bytes inline; transitions `Empty -> Mono -> Poly(4) -> Megamorphic`.
#[derive(Clone, Debug)]
pub enum IcSite {
    Mono(IcEntry),
    Poly { len: u8, entries: Box<[IcEntry; POLY_IC_LIMIT]> },
    Megamorphic,
}

const _: () = assert!(std::mem::size_of::<IcSite>() <= 24);

impl Default for IcSite {
    #[inline]
    fn default() -> Self { Self::Mono(IcEntry::Empty) }
}

impl IcSite {
    /// Inserts `entry`; returns heap bytes newly allocated (on `Mono -> Poly`).
    pub fn insert(&mut self, entry: IcEntry, proto_epoch: u64, lex_epoch: u32) -> usize {
        match self {
            Self::Mono(cur) => {
                if cur.is_empty() || cur.is_stale(proto_epoch, lex_epoch) || cur.same_guard(&entry) {
                    *cur = entry;
                    0
                } else {
                    *self = Self::Poly { len: 2, entries: Box::new([*cur, entry, IcEntry::Empty, IcEntry::Empty]) };
                    std::mem::size_of::<[IcEntry; POLY_IC_LIMIT]>()
                }
            }
            Self::Poly { len, entries } => {
                let n = *len as usize;
                if let Some(s) = entries[..n].iter_mut().find(|s| s.same_guard(&entry)) { *s = entry; return 0; }
                if let Some(s) = entries[..n].iter_mut().find(|s| s.is_empty() || s.is_stale(proto_epoch, lex_epoch)) {
                    *s = entry;
                    return 0;
                }
                if n < POLY_IC_LIMIT { entries[n] = entry; *len = (n + 1) as u8; }
                else { *self = Self::Megamorphic; }
                0
            }
            Self::Megamorphic => 0,
        }
    }

    pub fn sweep(&mut self, shape_live: &dyn Fn(ShapeId) -> bool, obj_live: &dyn Fn(ObjId) -> bool) {
        match self {
            Self::Mono(entry) if !entry.is_empty() && !entry.is_live(shape_live, obj_live) => *entry = IcEntry::Empty,
            Self::Poly { len, entries } => {
                let mut write = 0usize;
                for i in 0..(*len as usize) {
                    let e = entries[i];
                    if !e.is_empty() && e.is_live(shape_live, obj_live) {
                        entries[write] = e;
                        write += 1;
                    }
                }
                match write {
                    0 => *self = Self::Mono(IcEntry::Empty),
                    1 => *self = Self::Mono(entries[0]),
                    _ => { entries[write..].fill(IcEntry::Empty); *len = write as u8; }
                }
            }
            _ => {}
        }
    }

    /// Out-of-line heap storage owned by this IC site (`Poly` box).
    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Poly { .. } => std::mem::size_of::<[IcEntry; POLY_IC_LIMIT]>(),
            _ => 0,
        }
    }
}

/// 1024-entry direct-mapped VM-wide cache, lazily allocated on first megamorphic insert.
pub const MEGA_CACHE_BITS: usize = 10;
pub const MEGA_CACHE_LEN: usize = 1 << MEGA_CACHE_BITS;
const MEGA_EMPTY_SHAPE: ShapeId = ShapeId(u32::MAX);

#[derive(Clone, Copy)]
pub struct MegaEntry {
    pub shape: ShapeId,
    pub atom: Atom,
    pub slot: u16,
    /// Bit 0: writable.
    pub flags: u8,
}

impl MegaEntry {
    const EMPTY: Self = Self { shape: MEGA_EMPTY_SHAPE, atom: Atom::EMPTY, slot: 0, flags: 0 };
}

#[derive(Default)]
pub struct MegaCache {
    entries: Option<Box<[MegaEntry; MEGA_CACHE_LEN]>>,
}

impl MegaCache {
    #[inline]
    pub fn new() -> Self { Self { entries: None } }

    #[inline(always)]
    fn idx(shape: ShapeId, atom: Atom) -> usize {
        (shape.0.wrapping_mul(0x9E37_79B1) ^ atom.0.wrapping_mul(0x85EB_CA77)) as usize & (MEGA_CACHE_LEN - 1)
    }

    #[inline(always)]
    pub fn get(&self, shape: ShapeId, atom: Atom) -> Option<(u16, u8)> {
        let e = self.entries.as_deref()?[Self::idx(shape, atom)];
        (e.shape == shape && e.atom == atom).then_some((e.slot, e.flags))
    }

    #[inline]
    pub fn insert(&mut self, shape: ShapeId, atom: Atom, slot: u16, writable: bool) -> usize {
        let mut grown = 0;
        let entries = self.entries.get_or_insert_with(|| {
            grown = std::mem::size_of::<[MegaEntry; MEGA_CACHE_LEN]>();
            Box::new([MegaEntry::EMPTY; MEGA_CACHE_LEN])
        });
        entries[Self::idx(shape, atom)] = MegaEntry { shape, atom, slot, flags: u8::from(writable) };
        grown
    }

    pub fn sweep(&mut self, shape_live: &dyn Fn(ShapeId) -> bool) {
        let Some(entries) = self.entries.as_deref_mut() else { return };
        for e in entries.iter_mut() {
            if e.shape != MEGA_EMPTY_SHAPE && !shape_live(e.shape) { e.shape = MEGA_EMPTY_SHAPE; }
        }
    }

    /// Heap bytes owned by the megamorphic cache table when allocated.
    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.entries.as_deref().map_or(0, std::mem::size_of_val)
    }
}

#[inline(always)]
pub(crate) fn prim_kind_of(v: JsValue) -> u8 {
    if v.is_number() { 0 } else if v.is_string() { 1 } else if v.is_bool() { 2 } else if v.is_symbol() { 3 } else { 4 }
}

#[inline(always)]
fn match_get_obj(heap: &GcHeap, entry: &IcEntry, obj: &JsObject, proto_epoch: u64) -> Option<JsValue> {
    match *entry {
        IcEntry::OwnData { shape, slot } if (obj.shape_flags & IC_OWN_MASK) == shape.0 => {
            let v = obj.get_slot_raw(slot as usize);
            (!v.is_hole()).then_some(v)
        }
        IcEntry::ProtoData { receiver_shape, receiver_proto, epoch, holder, holder_slot }
            if (obj.shape_flags & IC_OWN_MASK) == receiver_shape.0 && obj.proto_raw == receiver_proto.0 && epoch == proto_epoch =>
        {
            let v = heap.obj(holder).get_slot_raw(holder_slot as usize);
            (!v.is_hole()).then_some(v)
        }
        IcEntry::ArrayProto { receiver_shape, receiver_proto, epoch, holder, holder_slot }
            if obj.shape() == receiver_shape && obj.proto_raw == receiver_proto.0 && epoch == proto_epoch
                && matches!(obj.kind, ObjectKind::Array { .. }) =>
        {
            let v = heap.obj(holder).get_slot_raw(holder_slot as usize);
            (!v.is_hole()).then_some(v)
        }
        IcEntry::ArrayLength => match obj.kind {
            ObjectKind::Array(a) => Some(JsValue::number(heap.arrays.get_live(a.0).len as f64)),
            _ => None,
        },
        _ => None,
    }
}

#[cold]
#[inline(never)]
fn ic_get_prop_prim_or_mega(
    heap: &GcHeap,
    mega: &MegaCache,
    site: &IcSite,
    atom: Atom,
    base: JsValue,
    proto_epoch: u64,
    realm: u16,
) -> Option<JsValue> {
    if let Some(oid) = base.as_obj() {
        let obj = heap.obj(oid);
        if !obj.is_exotic() {
            if let Some((slot, _)) = mega.get(obj.shape(), atom) {
                let v = obj.get_slot_raw(slot as usize);
                if !v.is_hole() { return Some(v); }
            }
        }
        return None;
    }
    if base.is_nullish() { return None; }
    let pk = prim_kind_of(base);
    let check = |e: &IcEntry| match *e {
        IcEntry::PrimProto { prim_kind, realm: r, epoch, holder, holder_slot }
            if prim_kind == pk && r == realm && epoch == proto_epoch =>
        {
            let v = heap.obj(holder).get_slot_raw(holder_slot as usize);
            (!v.is_hole()).then_some(v)
        }
        _ => None,
    };
    match site {
        IcSite::Mono(e) => check(e),
        IcSite::Poly { len, entries } => entries[..(*len as usize)].iter().find_map(check),
        IcSite::Megamorphic => None,
    }
}

/// Fast-path probe for `Op::GetPropIC` and `Op::GetMethodIC`.
#[inline(always)]
pub(crate) fn ic_get_prop_fast(
    heap: &GcHeap,
    mega: &MegaCache,
    func: FuncId,
    ic: u16,
    ic_atoms: &[Atom],
    base: JsValue,
    proto_epoch: u64,
    realm: u16,
) -> Option<JsValue> {
    let site = heap.ic_site(func, ic);
    if let Some(oid) = base.as_obj() {
        let obj = heap.obj(oid);
        match site {
            IcSite::Mono(entry) => match_get_obj(heap, entry, obj, proto_epoch),
            IcSite::Poly { len, entries } => {
                entries[..(*len as usize)].iter().find_map(|e| match_get_obj(heap, e, obj, proto_epoch))
            }
            IcSite::Megamorphic => ic_get_prop_prim_or_mega(heap, mega, site, ic_atoms[ic as usize], base, proto_epoch, realm),
        }
    } else {
        ic_get_prop_prim_or_mega(heap, mega, site, ic_atoms[ic as usize], base, proto_epoch, realm)
    }
}

#[derive(Clone, Copy)]
enum SetAction {
    Overwrite(u16),
    TransitionAdd { new_shape: ShapeId, slot: u16 },
}

#[inline(always)]
fn apply_set(heap: &mut GcHeap, oid: ObjId, val: JsValue, action: Option<SetAction>) -> bool {
    match action {
        Some(SetAction::Overwrite(slot)) => { heap.obj_mut(oid).set_slot_raw(slot as usize, val); true }
        Some(SetAction::TransitionAdd { new_shape, slot }) => {
            let o = heap.obj_mut(oid);
            o.set_shape(new_shape);
            o.push_slot_raw(slot as usize, val);
            if (slot as usize) >= INLINE_SLOTS { heap.note_alloc(8); }
            true
        }
        None => false,
    }
}

#[inline(always)]
fn match_set_entry(entry: &IcEntry, sf: u32, pr: u32, pe: u64, check_proto: bool) -> Option<SetAction> {
    match *entry {
        IcEntry::SetOwnWritable { shape, slot } if (sf & IC_OWN_MASK) == shape.0 => Some(SetAction::Overwrite(slot)),
        IcEntry::SetTransitionAdd { old_shape, receiver_proto, epoch, new_shape, slot }
            if (sf & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)
                && (!check_proto || (pr == receiver_proto.0 && epoch == pe)) =>
        {
            Some(SetAction::TransitionAdd { new_shape, slot })
        }
        _ => None,
    }
}

#[inline(always)]
pub(crate) fn ic_set_prop_fast(
    heap: &mut GcHeap,
    mega: &MegaCache,
    func: FuncId,
    ic: u16,
    ic_atoms: &[Atom],
    obj_val: JsValue,
    val: JsValue,
    proto_epoch: u64,
) -> bool {
    let Some(oid) = obj_val.as_obj() else { return false };
    let (sf, pr) = { let o = heap.obj(oid); (o.shape_flags, o.proto_raw) };
    let action = match heap.ic_site(func, ic) {
        IcSite::Mono(e) => match_set_entry(e, sf, pr, proto_epoch, true),
        IcSite::Poly { len, entries } => entries[..(*len as usize)].iter().find_map(|e| match_set_entry(e, sf, pr, proto_epoch, true)),
        IcSite::Megamorphic => ((sf & OBJ_FLAG_EXOTIC) == 0)
            .then(|| mega.get(ShapeId(sf & SHAPE_ID_MASK), ic_atoms[ic as usize]))
            .flatten()
            .and_then(|(slot, flags)| (flags & 1 != 0).then_some(SetAction::Overwrite(slot))),
    };
    apply_set(heap, oid, val, action)
}

#[inline(always)]
pub(crate) fn ic_define_prop_fast(heap: &mut GcHeap, func: FuncId, ic: u16, oid: ObjId, val: JsValue) -> bool {
    let sf = heap.obj(oid).shape_flags;
    let action = match heap.ic_site(func, ic) {
        IcSite::Mono(e) => match_set_entry(e, sf, 0, 0, false),
        IcSite::Poly { len, entries } => entries[..(*len as usize)].iter().find_map(|e| match_set_entry(e, sf, 0, 0, false)),
        IcSite::Megamorphic => None,
    };
    apply_set(heap, oid, val, action)
}

#[inline(always)]
fn match_get_global(vm: &Vm, entry: &IcEntry) -> Option<JsValue> {
    match *entry {
        IcEntry::GlobalLex { realm, lex_epoch, lex_idx, .. }
            if realm == vm.current_realm.0 && lex_epoch == vm.global_lex_epoch =>
        {
            let (v, _) = vm.global_lex.get_slot(lex_idx);
            (!v.is_hole()).then_some(v)
        }
        IcEntry::GlobalSlot { realm, global, global_shape, lex_epoch, slot, .. }
            if realm == vm.current_realm.0 && global == vm.global && lex_epoch == vm.global_lex_epoch =>
        {
            let g = vm.heap.obj(global);
            if (g.shape_flags & IC_OWN_MASK) == global_shape.0 {
                let v = g.get_slot_raw(slot as usize);
                if !v.is_hole() { return Some(v); }
            }
            None
        }
        _ => None,
    }
}

#[inline(always)]
pub(crate) fn ic_get_global_fast(vm: &Vm, func: FuncId, ic: u16) -> Option<JsValue> {
    match vm.heap.ic_site(func, ic) {
        IcSite::Mono(e) => match_get_global(vm, e),
        IcSite::Poly { len, entries } => entries[..(*len as usize)].iter().find_map(|e| match_get_global(vm, e)),
        IcSite::Megamorphic => None,
    }
}

#[inline(always)]
fn match_set_global(vm: &Vm, entry: &IcEntry) -> Option<(Option<ObjId>, u32)> {
    match *entry {
        IcEntry::GlobalLex { realm, lex_epoch, lex_idx, is_const }
            if !is_const && realm == vm.current_realm.0 && lex_epoch == vm.global_lex_epoch =>
        {
            (!vm.global_lex.get_slot(lex_idx).0.is_hole()).then_some((None, lex_idx))
        }
        IcEntry::GlobalSlot { realm, global, global_shape, lex_epoch, slot, writable }
            if writable && realm == vm.current_realm.0 && global == vm.global && lex_epoch == vm.global_lex_epoch
                && (vm.heap.obj(global).shape_flags & IC_OWN_MASK) == global_shape.0 =>
        {
            Some((Some(global), slot as u32))
        }
        _ => None,
    }
}

#[inline(always)]
pub(crate) fn ic_set_global_fast(vm: &mut Vm, func: FuncId, ic: u16, val: JsValue) -> bool {
    let found = match vm.heap.ic_site(func, ic) {
        IcSite::Mono(e) => match_set_global(vm, e),
        IcSite::Poly { len, entries } => entries[..(*len as usize)].iter().find_map(|e| match_set_global(vm, e)),
        IcSite::Megamorphic => None,
    };
    match found {
        Some((None, idx)) => { vm.global_lex.set_slot(idx, val); true }
        Some((Some(global), slot)) => { vm.heap.obj_mut(global).set_slot_raw(slot as usize, val); true }
        None => false,
    }
}
