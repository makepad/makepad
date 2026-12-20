//! Cold inline-cache miss and population handlers (`Slice 2`).

use super::*;
use crate::ic::{prim_kind_of, IcSite, ReceiverKind};
use crate::object::JsObject;
use crate::object_slots::{IC_ADD_MASK, OBJ_FLAG_EXTENSIBLE};

const MAX_IC_PROTO_HOPS: usize = 64;

fn non_numeric_typed_array_atom(atoms: &AtomTable, atom: Atom) -> bool {
    let Some(s) = atoms.as_str(atom) else { return false };
    matches!(s.as_bytes().first(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$'))
        && s != "Infinity"
        && s != "NaN"
}

#[inline]
fn proto_chain_exotic_ok(obj: &JsObject, atom: Atom, atoms: &AtomTable) -> bool {
    if !obj.is_exotic() {
        return true;
    }
    match obj.kind {
        ObjectKind::Array { .. } => atom != Atom::LENGTH && atoms.array_index(atom).is_none(),
        ObjectKind::TypedArray { .. } => non_numeric_typed_array_atom(atoms, atom),
        ObjectKind::BoxedPrimitive(v) if v.is_string() => atom != Atom::LENGTH && atoms.array_index(atom).is_none(),
        _ => false,
    }
}

enum ProtoLookup {
    Found(ObjId, u16),
    Absent,
}

/// Only reaching the end of a cacheable chain proves absence. A proxy,
/// indexed exotic or exhausted walk must still run the generic lookup.
fn lookup_proto(vm: &Vm, start_proto: Option<ObjId>, atom: Atom) -> Option<ProtoLookup> {
    let mut cur = start_proto;
    let mut marked = true;
    for _ in 0..MAX_IC_PROTO_HOPS {
        let Some(p) = cur else { return marked.then_some(ProtoLookup::Absent) };
        let po = vm.heap.obj(p);
        if !proto_chain_exotic_ok(po, atom, &vm.atoms) {
            return None;
        }
        let pshape = vm.heap.shapes.get(po.shape());
        if let Some(slot) = pshape.find(atom) {
            // A constructor can inspect its prototype before the first
            // instance marks it. Only a dictionary can move a slot in place.
            return ((!pshape.is_dictionary || po.is_proto())
                && slot <= u16::MAX as usize && !po.get_slot_raw(slot).is_hole())
                .then_some(ProtoLookup::Found(p, slot as u16));
        }
        marked &= po.is_proto();
        cur = po.proto();
    }
    None
}

pub(super) fn find_proto_holder(vm: &Vm, start_proto: Option<ObjId>, atom: Atom) -> Option<(ObjId, u16)> {
    let ProtoLookup::Found(id, slot) = lookup_proto(vm, start_proto, atom)? else { return None };
    Some((id, slot))
}

pub(super) fn proto_chain_clear_for_add(vm: &Vm, start_proto: Option<ObjId>, atom: Atom) -> bool {
    let mut cur = start_proto;
    for _ in 0..MAX_IC_PROTO_HOPS {
        let Some(p) = cur else { return true };
        let po = vm.heap.obj(p);
        if !proto_chain_exotic_ok(po, atom, &vm.atoms) {
            return false;
        }
        // The first inherited writable data property permits an own
        // property on the receiver. Descriptor changes bump proto_epoch.
        let shape = vm.heap.shapes.get(po.shape());
        if let Some(slot) = shape.find(atom) {
            let flags = shape.props[slot].flags;
            return !flags.accessor() && flags.writable() && !po.get_slot_raw(slot).is_hole();
        }
        cur = po.proto();
    }
    false
}

fn inherited_entry(vm: &Vm, obj: &JsObject, atom: Atom, write: bool) -> Option<IcSite> {
    let kind = if !obj.is_exotic() {
        ReceiverKind::Plain
    } else if proto_chain_exotic_ok(obj, atom, &vm.atoms) {
        match obj.kind {
            ObjectKind::Array(_) => ReceiverKind::Array,
            ObjectKind::TypedArray { .. } => ReceiverKind::TypedArray,
            _ => return None,
        }
    } else {
        return None;
    };
    let (receiver_shape, receiver_proto, epoch) = (obj.shape(), ObjId(obj.proto_raw), vm.proto_epoch);
    let ProtoLookup::Found(holder, holder_slot) = lookup_proto(vm, obj.proto(), atom)? else {
        return (!write).then_some(IcSite::Absent { receiver_shape, receiver_proto, epoch, kind });
    };
    if let Some(id) = vm.heap.obj(holder).get_slot_raw(holder_slot as usize).as_accessor() {
        // Function.prototype's restricted accessors have an additional
        // receiver-dependent sloppy-mode path in call_getter.
        if atom == Atom::ARGUMENTS || atom == vm.realm.caller_atom { return None; }
        let pair = vm.heap.accessor(id);
        return Some(if write {
            pair.set?;
            IcSite::ProtoSetter { receiver_shape, receiver_proto, epoch, kind, holder, holder_slot }
        } else {
            pair.get?;
            IcSite::ProtoGetter { receiver_shape, receiver_proto, epoch, kind, holder, holder_slot }
        });
    }
    if write { return None; }
    Some(if kind == ReceiverKind::Plain {
        IcSite::ProtoData { receiver_shape, receiver_proto, epoch, holder, holder_slot }
    } else {
        IcSite::ArrayProto { receiver_shape, receiver_proto, epoch, holder, holder_slot, kind }
    })
}

fn record_prop(vm: &mut Vm, func: FuncId, ic: u16, atom: Atom, base: JsValue, entry: IcSite, write: bool) {
    let site = vm.heap.ic_site(func, ic);
    // Reuse an existing shared table for additional negative rows without
    // allocating one for scripts with only a few property layouts.
    let extra = matches!(entry, IcSite::Absent { .. }) && vm.mega_cache.bytes() != 0
        && !site.is_stale(vm.proto_epoch, vm.global_epoch);
    let grown = if extra || matches!(site, IcSite::Megamorphic) {
        let Some(oid) = base.as_obj() else { return };
        vm.mega_cache.insert(vm.heap.obj(oid), atom, write, entry)
    } else {
        vm.heap.ic_site_mut(func, ic).insert(entry, vm.proto_epoch, vm.global_epoch)
    };
    if grown != 0 { vm.heap.note_alloc(grown); }
}

impl JsContext<'_> {
    #[cold]
    #[inline(never)]
    pub(super) fn ic_get_prop_miss(&mut self, func: FuncId, ic: u16, atom: Atom, base: JsValue) -> JsResult<JsValue> {
        // A data entry already resolved the property. Read its slot once,
        // leaving accessors and exotic lookups to the normal Get operation.
        if let Some(entry) = self.build_get_prop_entry(atom, base) {
            let vm = &*self.vm;
            let value = base.as_obj().and_then(|id| crate::ic::match_row(&vm.heap, &entry, vm.heap.obj(id), vm.proto_epoch));
            record_prop(self.vm, func, ic, atom, base, entry, false);
            if let Some(value) = value { return Ok(value); }
        }
        self.get_v(base, atom)
    }

    fn build_get_prop_entry(&self, atom: Atom, base: JsValue) -> Option<IcSite> {
        let vm = &*self.vm;
        if let Some(oid) = base.as_obj() {
            let obj = vm.heap.obj(oid);
            if atom == Atom::LENGTH && matches!(obj.kind, ObjectKind::Array(_)) {
                return Some(IcSite::ArrayLength);
            }
            let shape = obj.shape();
            let layout = vm.heap.shapes.get(shape);
            if let Some(i) = layout.find(atom) {
                if obj.is_exotic() || obj.get_slot_raw(i).is_hole() { return None; }
                if layout.is_dictionary {
                    let prop = layout.props[i];
                    return (!prop.flags.accessor()).then_some(IcSite::DictionaryData { atom, slot: prop.slot });
                }
                let slot = u16::try_from(i).ok()?;
                return Some(if layout.props[i].flags.accessor() {
                    IcSite::OwnAccessor { shape, slot }
                } else {
                    IcSite::OwnData { shape, slot }
                });
            }
            if layout.is_dictionary { return None; }
            inherited_entry(vm, obj, atom, false)
        } else if !base.is_nullish() {
            if base.is_string() && (atom == Atom::LENGTH || vm.atoms.array_index(atom).is_some()) {
                return None;
            }
            let proto = vm.proto_of_primitive(base)?;
            let (holder, holder_slot) = find_proto_holder(vm, Some(proto), atom)?;
            if vm.heap.obj(holder).get_slot_raw(holder_slot as usize).as_accessor().is_some() { return None; }
            Some(IcSite::PrimProto {
                prim_kind: prim_kind_of(base),
                realm: vm.current_realm.0,
                epoch: vm.proto_epoch,
                holder,
                holder_slot,
            })
        } else {
            None
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn ic_set_prop_miss(
        &mut self,
        func: FuncId,
        ic: u16,
        atom: Atom,
        obj_val: JsValue,
        val: JsValue,
    ) -> JsResult<()> {
        let gc_before = self.vm.heap.gc_runs;
        let pre = obj_val.as_obj().map(|oid| {
            let o = self.vm.heap.obj(oid);
            let old_shape = o.shape();
            let old_len = self.vm.heap.shapes.prop_count(old_shape);
            let old_is_dict = self.vm.heap.shapes.is_dictionary(old_shape);
            (oid, old_shape, o.shape_flags, o.proto_raw, old_len, old_is_dict)
        });
        self.put(obj_val, atom, val)?;
        let Some((oid, old_shape, old_flags, old_proto_raw, old_len, old_is_dict)) = pre else { return Ok(()) };
        if self.vm.heap.gc_runs != gc_before {
            return Ok(());
        }
        let vm = &mut *self.vm;
        let o = vm.heap.obj(oid);
        let new_shape = o.shape();
        let new_s = vm.heap.shapes.get(new_shape);
        if new_s.is_dictionary {
            return Ok(());
        }
        let entry = if new_shape == old_shape {
            if let Some(i) = new_s.find(atom) {
                let flags = new_s.props[i].flags;
                if o.is_exotic() || i > u16::MAX as usize {
                    None
                } else if flags.accessor() {
                    Some(IcSite::OwnAccessor { shape: new_shape, slot: i as u16 })
                } else if flags.writable() {
                    Some(IcSite::SetOwnWritable { shape: new_shape, slot: i as u16 })
                } else {
                    None
                }
            } else {
                inherited_entry(vm, o, atom, true)
            }
        } else if !old_is_dict && !o.is_exotic()
            && (old_flags & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)
            && o.proto_raw == old_proto_raw
            && !o.is_proto()
            && new_s.props.len() == old_len + 1
            && new_s.props[old_len].atom == atom
            && new_s.props[old_len].flags == PropFlags::DEFAULT
            && old_len <= u16::MAX as usize
            && proto_chain_clear_for_add(vm, o.proto(), atom)
        {
            Some(IcSite::SetTransitionAdd {
                old_shape,
                receiver_proto: ObjId(old_proto_raw),
                epoch: vm.proto_epoch,
                new_shape,
                slot: old_len as u16,
            })
        } else {
            None
        };
        if let Some(entry) = entry {
            record_prop(vm, func, ic, atom, obj_val, entry, true);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    pub(super) fn ic_define_prop_miss(&mut self, func: FuncId, ic: u16, atom: Atom, flags: u8, oid: ObjId, val: JsValue) {
        let (old_shape, old_flags, old_len, old_is_dict) = {
            let o = self.vm.heap.obj(oid);
            let s = o.shape();
            (s, o.shape_flags, self.vm.heap.shapes.prop_count(s), self.vm.heap.shapes.is_dictionary(s))
        };
        self.vm.define_value(oid, atom, val, PropFlags(flags));
        if (flags & PropFlags::WRITABLE) == 0 {
            return;
        }
        let vm = &mut *self.vm;
        let o = vm.heap.obj(oid);
        if o.is_exotic() {
            return;
        }
        let new_shape = o.shape();
        let new_s = vm.heap.shapes.get(new_shape);
        if new_s.is_dictionary {
            return;
        }
        let entry = if new_shape == old_shape {
            new_s.find(atom).and_then(|slot| {
                let pf = new_s.props[slot].flags;
                (pf.writable() && !pf.accessor() && slot <= u16::MAX as usize)
                    .then_some(IcSite::SetOwnWritable { shape: new_shape, slot: slot as u16 })
            })
        } else if !old_is_dict
            && (old_flags & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)
            && !o.is_proto()
            && new_s.props.len() == old_len + 1
            && new_s.props[old_len].atom == atom
            && new_s.props[old_len].flags == PropFlags(flags)
            && old_len <= u16::MAX as usize
        {
            Some(IcSite::SetTransitionAdd {
                old_shape,
                receiver_proto: ObjId::NONE,
                epoch: vm.proto_epoch,
                new_shape,
                slot: old_len as u16,
            })
        } else {
            None
        };
        if let Some(entry) = entry {
            let (pe, ge) = (vm.proto_epoch, vm.global_epoch);
            let grown = vm.heap.ic_site_mut(func, ic).insert(entry, pe, ge);
            if grown != 0 { vm.heap.note_alloc(grown); }
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn ic_get_global_miss(&mut self, func: FuncId, ic: u16, atom: Atom) -> JsResult<JsValue> {
        let val = self.get_global(atom)?;
        let vm = &mut *self.vm;
        let entry = build_global_entry(vm, atom, false);
        if let Some(entry) = entry {
            let (pe, ge) = (vm.proto_epoch, vm.global_epoch);
            let grown = vm.heap.ic_site_mut(func, ic).insert(entry, pe, ge);
            if grown != 0 { vm.heap.note_alloc(grown); }
        }
        Ok(val)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn ic_set_global_miss(&mut self, func: FuncId, ic: u16, atom: Atom, val: JsValue) -> JsResult<()> {
        self.set_global(atom, val)?;
        let vm = &mut *self.vm;
        if let Some(entry) = build_global_entry(vm, atom, true) {
            let (pe, ge) = (vm.proto_epoch, vm.global_epoch);
            vm.heap.ic_site_mut(func, ic).insert(entry, pe, ge);
        }
        Ok(())
    }
}

pub(super) fn build_global_entry(vm: &Vm, atom: Atom, require_writable: bool) -> Option<IcSite> {
    if let Some(lex_idx) = vm.global_lex.get_index(atom) {
        let (_, is_const) = vm.global_lex.get_slot(lex_idx);
        return (!require_writable || !is_const).then_some(IcSite::GlobalLex {
            epoch: vm.global_epoch,
            lex_idx,
            is_const,
        });
    }
    let go = vm.heap.obj(vm.global);
    if go.is_exotic() {
        return None;
    }
    let shape = vm.heap.shapes.get(go.shape());
    let slot = shape.find(atom)?;
    let pf = shape.props[slot].flags;
    if pf.accessor() || slot > u16::MAX as usize || (require_writable && !pf.writable()) {
        return None;
    }
    if !require_writable && go.get_slot_raw(slot).is_hole() {
        return None;
    }
    Some(IcSite::GlobalSlot {
        epoch: vm.global_epoch,
        slot: slot as u16,
        writable: pf.writable(),
    })
}
