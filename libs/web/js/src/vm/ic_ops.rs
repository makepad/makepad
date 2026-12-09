//! Cold inline-cache miss and population handlers (`Slice 2`).

use super::*;
use crate::ic::{prim_kind_of, IcEntry, IcSite};
use crate::object::JsObject;
use crate::object_slots::{IC_ADD_MASK, OBJ_FLAG_EXTENSIBLE};

const MAX_IC_PROTO_HOPS: usize = 64;

#[inline]
fn proto_chain_exotic_ok(obj: &JsObject, atom: Atom, atoms: &AtomTable) -> bool {
    if !obj.is_exotic() {
        return true;
    }
    match obj.kind {
        ObjectKind::Array { .. } => atom != Atom::LENGTH && atoms.array_index(atom).is_none(),
        ObjectKind::BoxedPrimitive(v) if v.is_string() => atom != Atom::LENGTH && atoms.array_index(atom).is_none(),
        _ => false,
    }
}

fn find_proto_holder(vm: &Vm, start_proto: Option<ObjId>, atom: Atom) -> Option<(ObjId, u16)> {
    let mut cur = start_proto;
    for _ in 0..MAX_IC_PROTO_HOPS {
        let p = cur?;
        let po = vm.heap.obj(p);
        if !proto_chain_exotic_ok(po, atom, &vm.atoms) {
            return None;
        }
        let pshape = vm.heap.shapes.get(po.shape());
        if let Some(slot) = pshape.find(atom) {
            let prop = pshape.props[slot];
            return (!pshape.is_dictionary
                && !prop.flags.accessor()
                && slot <= u16::MAX as usize
                && !po.get_slot_raw(slot).is_hole())
            .then_some((p, slot as u16));
        }
        cur = po.proto();
    }
    None
}

fn proto_chain_clear_for_add(vm: &Vm, start_proto: Option<ObjId>, atom: Atom) -> bool {
    let mut cur = start_proto;
    for _ in 0..MAX_IC_PROTO_HOPS {
        let Some(p) = cur else { return true };
        let po = vm.heap.obj(p);
        if !proto_chain_exotic_ok(po, atom, &vm.atoms) || vm.heap.shapes.get(po.shape()).find(atom).is_some() {
            return false;
        }
        cur = po.proto();
    }
    false
}

impl JsContext<'_> {
    #[cold]
    #[inline(never)]
    pub(super) fn ic_get_prop_miss(&mut self, func: FuncId, ic: u16, atom: Atom, base: JsValue) -> JsResult<JsValue> {
        let val = self.get_v(base, atom)?;
        if let Some(entry) = self.build_get_prop_entry(func, ic, atom, base) {
            let (pe, le) = (self.vm.proto_epoch, self.vm.global_lex_epoch);
            let grown = self.vm.heap.ic_site_mut(func, ic).insert(entry, pe, le);
            if grown != 0 { self.vm.heap.note_alloc(grown); }
        }
        Ok(val)
    }

    fn build_get_prop_entry(&mut self, func: FuncId, ic: u16, atom: Atom, base: JsValue) -> Option<IcEntry> {
        let vm = &mut *self.vm;
        if let Some(oid) = base.as_obj() {
            let obj = vm.heap.obj(oid);
            if atom == Atom::LENGTH && matches!(obj.kind, ObjectKind::Array { .. }) {
                return Some(IcEntry::ArrayLength);
            }
            if !obj.is_exotic() {
                let shape_id = obj.shape();
                let shape = vm.heap.shapes.get(shape_id);
                if shape.is_dictionary {
                    return None;
                }
                if let Some(slot) = shape.find(atom) {
                    let prop = shape.props[slot];
                    if !prop.flags.accessor() && slot <= u16::MAX as usize && !obj.get_slot_raw(slot).is_hole() {
                        if matches!(vm.heap.ic_site(func, ic), IcSite::Megamorphic) {
                            let grown = vm.mega_cache.insert(shape_id, atom, slot as u16, prop.flags.writable());
                            if grown != 0 { vm.heap.note_alloc(grown); }
                        }
                        return Some(IcEntry::OwnData { shape: shape_id, slot: slot as u16 });
                    }
                    return None;
                }
                let receiver_proto = obj.proto()?;
                let (holder, holder_slot) = find_proto_holder(vm, Some(receiver_proto), atom)?;
                return Some(IcEntry::ProtoData {
                    receiver_shape: shape_id,
                    receiver_proto,
                    epoch: vm.proto_epoch,
                    holder,
                    holder_slot,
                });
            }
            if matches!(obj.kind, ObjectKind::Array { .. })
                && atom != Atom::LENGTH
                && vm.atoms.array_index(atom).is_none()
            {
                let shape_id = obj.shape();
                let shape = vm.heap.shapes.get(shape_id);
                if shape.is_dictionary || shape.find(atom).is_some() {
                    return None;
                }
                let receiver_proto = obj.proto()?;
                let (holder, holder_slot) = find_proto_holder(vm, Some(receiver_proto), atom)?;
                return Some(IcEntry::ArrayProto {
                    receiver_shape: shape_id,
                    receiver_proto,
                    epoch: vm.proto_epoch,
                    holder,
                    holder_slot,
                });
            }
            None
        } else if !base.is_nullish() {
            if base.is_string() && (atom == Atom::LENGTH || vm.atoms.array_index(atom).is_some()) {
                return None;
            }
            let proto = vm.proto_of_primitive(base)?;
            let (holder, holder_slot) = find_proto_holder(vm, Some(proto), atom)?;
            Some(IcEntry::PrimProto {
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
        if o.is_exotic() {
            return Ok(());
        }
        let new_shape = o.shape();
        let new_s = vm.heap.shapes.get(new_shape);
        if new_s.is_dictionary {
            return Ok(());
        }
        let entry = if new_shape == old_shape {
            let found = new_s.find(atom).map(|slot| (slot, new_s.props[slot].flags));
            if let Some((slot, flags)) = found {
                if flags.writable() && !flags.accessor() && slot <= u16::MAX as usize {
                    if matches!(vm.heap.ic_site(func, ic), IcSite::Megamorphic) {
                        let grown = vm.mega_cache.insert(new_shape, atom, slot as u16, true);
                        if grown != 0 { vm.heap.note_alloc(grown); }
                    }
                    Some(IcEntry::SetOwnWritable { shape: new_shape, slot: slot as u16 })
                } else {
                    None
                }
            } else {
                None
            }
        } else if !old_is_dict
            && (old_flags & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)
            && o.proto_raw == old_proto_raw
            && !o.is_proto()
            && new_s.props.len() == old_len + 1
            && new_s.props[old_len].atom == atom
            && new_s.props[old_len].flags == PropFlags::DEFAULT
            && old_len <= u16::MAX as usize
            && proto_chain_clear_for_add(vm, o.proto(), atom)
        {
            Some(IcEntry::SetTransitionAdd {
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
            let (pe, le) = (vm.proto_epoch, vm.global_lex_epoch);
            let grown = vm.heap.ic_site_mut(func, ic).insert(entry, pe, le);
            if grown != 0 { vm.heap.note_alloc(grown); }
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
                    .then_some(IcEntry::SetOwnWritable { shape: new_shape, slot: slot as u16 })
            })
        } else if !old_is_dict
            && (old_flags & IC_ADD_MASK) == (old_shape.0 | OBJ_FLAG_EXTENSIBLE)
            && !o.is_proto()
            && new_s.props.len() == old_len + 1
            && new_s.props[old_len].atom == atom
            && new_s.props[old_len].flags == PropFlags(flags)
            && old_len <= u16::MAX as usize
        {
            Some(IcEntry::SetTransitionAdd {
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
            let (pe, le) = (vm.proto_epoch, vm.global_lex_epoch);
            let grown = vm.heap.ic_site_mut(func, ic).insert(entry, pe, le);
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
            let (pe, le) = (vm.proto_epoch, vm.global_lex_epoch);
            let grown = vm.heap.ic_site_mut(func, ic).insert(entry, pe, le);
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
            let (pe, le) = (vm.proto_epoch, vm.global_lex_epoch);
            vm.heap.ic_site_mut(func, ic).insert(entry, pe, le);
        }
        Ok(())
    }
}

fn build_global_entry(vm: &Vm, atom: Atom, require_writable: bool) -> Option<IcEntry> {
    if let Some(lex_idx) = vm.global_lex.get_index(atom) {
        let (_, is_const) = vm.global_lex.get_slot(lex_idx);
        return (!require_writable || !is_const).then_some(IcEntry::GlobalLex {
            realm: vm.current_realm.0,
            lex_epoch: vm.global_lex_epoch,
            lex_idx,
            is_const,
        });
    }
    let g = vm.global;
    let go = vm.heap.obj(g);
    if go.is_exotic() {
        return None;
    }
    let gs = go.shape();
    let shape = vm.heap.shapes.get(gs);
    if shape.is_dictionary {
        return None;
    }
    let slot = shape.find(atom)?;
    let pf = shape.props[slot].flags;
    if pf.accessor() || slot > u16::MAX as usize || (require_writable && !pf.writable()) {
        return None;
    }
    if !require_writable && go.get_slot_raw(slot).is_hole() {
        return None;
    }
    Some(IcEntry::GlobalSlot {
        realm: vm.current_realm.0,
        global: g,
        global_shape: gs,
        lex_epoch: vm.global_lex_epoch,
        slot: slot as u16,
        writable: pf.writable(),
    })
}
