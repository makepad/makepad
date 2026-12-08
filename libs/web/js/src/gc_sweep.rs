//! Word-level `BitSet` sweep skipping 64-slot all-live & all-empty words (`Slice 7a`).

use crate::fast_hash::FastHashSet;
use crate::gc::{
    GcHeap, GcScratch, HostTraceHook, ACCESSOR_BYTES, BIGINT_BYTES, OBJECT_BYTES, STRING_BYTES, UPVALUE_BYTES,
};
use crate::ic::MegaCache;
use crate::object::{JsObject, ObjectKind};
use crate::value::{ObjId, ShapeId, UpvalueId};
use std::rc::Rc;

/// Records GC-special objects into `scratch` and returns immediate live byte
/// count for a marked object (called during mark while `obj` is hot in L1).
#[inline]
pub(crate) fn account_marked_obj(id: ObjId, obj: &JsObject, scratch: &mut GcScratch) -> usize {
    if matches!(obj.kind, ObjectKind::Ordinary) && obj.overflow.is_none() {
        return OBJECT_BYTES;
    }
    account_marked_obj_slow(id, obj, scratch)
}

#[cold]
#[inline(never)]
fn account_marked_obj_slow(id: ObjId, obj: &JsObject, scratch: &mut GcScratch) -> usize {
    match &obj.kind {
        ObjectKind::Map(data) | ObjectKind::Set(data) => {
            if data.active_for_each == 0 && data.entries.len() > data.size.saturating_mul(2).max(16) {
                scratch.compact_maps.push(id);
                return 0;
            }
            non_ordinary_obj_bytes(obj, &mut scratch.regex_programs)
        }
        ObjectKind::MapIterator { target: Some(target), .. }
        | ObjectKind::SetIterator { target: Some(target), .. } => {
            scratch.iter_targets.insert(*target);
            OBJECT_BYTES + obj.overflow_len() * 8
        }
        ObjectKind::WeakMap(_) => { scratch.weak_maps.push(id); 0 }
        ObjectKind::WeakSet(_) => { scratch.weak_sets.push(id); 0 }
        ObjectKind::WeakRef { .. } | ObjectKind::FinalizationRegistry(_) => { scratch.weak_cells.push(id); 0 }
        _ => non_ordinary_obj_bytes(obj, &mut scratch.regex_programs),
    }
}

/// Accounts bytes for any non-plain or overflow-bearing live object (called
/// during the mark phase while `obj` is already hot in L1 cache).
#[cold]
#[inline(never)]
pub(crate) fn non_ordinary_obj_bytes(obj: &JsObject, regex_programs: &mut FastHashSet<usize>) -> usize {
    let mut live = OBJECT_BYTES + obj.overflow_len() * 8;
    live += match &obj.kind {
        ObjectKind::Map(data) | ObjectKind::Set(data) => {
            data.entries.len() * std::mem::size_of::<Option<(crate::value::JsValue, crate::value::JsValue)>>()
                + data.size * std::mem::size_of::<usize>()
                + data.buckets.len() * std::mem::size_of::<(u64, Vec<usize>)>()
        }
        ObjectKind::WeakMap(entries) => {
            entries.len() * std::mem::size_of::<(crate::value::JsValue, crate::value::JsValue)>()
        }
        ObjectKind::WeakSet(entries) => entries.len() * std::mem::size_of::<crate::value::JsValue>(),
        ObjectKind::FinalizationRegistry(registry) => registry.bytes(),
        ObjectKind::IteratorHelper(_) => std::mem::size_of::<crate::object::HelperData>(),
        ObjectKind::Intl(_) => std::mem::size_of::<crate::object::IntlObject>(),
        ObjectKind::NativeAsync(state) => state.bytes(),
        ObjectKind::DisposableStack(data) => data.bytes(),
        ObjectKind::ModuleNamespace(ns) => ns.exports.capacity() * std::mem::size_of::<(crate::atom::Atom, UpvalueId)>(),
        ObjectKind::RegExp(re) => {
            if regex_programs.insert(Rc::as_ptr(re) as usize) {
                re.approx_bytes()
            } else {
                0
            }
        }
        ObjectKind::Generator(g) => g.bytes(),
        ObjectKind::AsyncContext { frame, .. } => frame.as_ref().map_or(0, |f| f.bytes()),
        ObjectKind::Promise(data) => data.reaction_bytes(),
        ObjectKind::ArrayBuffer { data, .. } => data.len(),
        ObjectKind::Array { elements, .. } => elements.len() * 8,
        ObjectKind::Arguments { map } => map.len() * std::mem::size_of::<Option<UpvalueId>>(),
        _ => 0,
    };
    live
}

impl GcHeap {
    pub(crate) fn sweep_arenas(
        &mut self,
        mut host: Option<&mut dyn HostTraceHook>,
        live_marked_bytes: usize,
        mega_cache: &mut MegaCache,
    ) {
        let mut live = live_marked_bytes;
        // Weak-invalidate IC entries referencing unmarked shapes or objects BEFORE
        // any freed ShapeId or ObjId is recycled (eliminates ABA aliasing).
        {
            let shape_marks = &self.marks.shapes;
            let obj_marks = &self.marks.objects;
            let func_marks = &self.marks.funcs;
            let shape_live = |s: ShapeId| shape_marks.get(s.0 as usize);
            let obj_live = |o: ObjId| obj_marks.get(o.0 as usize);
            for (i, table) in self.ic_tables.iter_mut().enumerate() {
                if table.is_empty() {
                    continue;
                }
                if func_marks.get(i) {
                    for site in table.iter_mut() {
                        site.sweep(&shape_live, &obj_live);
                    }
                } else {
                    *table = Vec::new();
                }
            }
            mega_cache.sweep(&shape_live);
        }
        // The records of dead buffers and views go before their ids are reused.
        if !self.resizable.is_empty() {
            let marks = &self.marks.objects;
            self.resizable.retain(|&buffer, state| {
                state.views.retain(|record| marks.get(record.view as usize));
                live += std::mem::size_of_val(state) + std::mem::size_of_val(&state.views[..]);
                marks.get(buffer as usize)
            });
        }
        if !self.immutable.is_empty() {
            let marks = &self.marks.objects;
            self.immutable.retain(|&buffer| marks.get(buffer as usize));
            live += self.immutable.len() * std::mem::size_of::<u64>();
        }
        if !self.shared.is_empty() {
            let marks = &self.marks.objects;
            self.shared.retain(|&buffer, block| {
                let keep = marks.get(buffer as usize);
                if keep {
                    live += std::mem::size_of::<u64>() + block.byte_len();
                }
                keep
            });
        }
        self.buffer_flags = u8::from(!self.shared.is_empty()) * crate::gc::HAS_SHARED
            | u8::from(!self.resizable.is_empty()) * crate::gc::HAS_RESIZABLE
            | u8::from(!self.immutable.is_empty()) * crate::gc::HAS_IMMUTABLE;
        if !self.detach_keys.is_empty() {
            let marks = &self.marks.objects;
            self.detach_keys.retain(|&buffer, _| marks.get(buffer as usize));
            live += self.detach_keys.len() * std::mem::size_of::<(u32, u64)>();
        }
        // Word-level sweep over objects: skips BOTH 64-slot all-empty AND 64-slot
        // all-live words in ONE branch (live object bytes were already accounted
        // during mark while each live object was hot in L1!).
        for (w, alloc_word) in self.alloc_objects.words.iter_mut().enumerate() {
            let alloc = *alloc_word;
            if alloc == 0 {
                continue;
            }
            let marked = self.marks.objects.words.get(w).copied().unwrap_or(0);
            let mut dead = alloc & !marked;
            if dead == 0 {
                continue;
            }
            *alloc_word = alloc & marked;
            while dead != 0 {
                let bit = dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let i = w * 64 + bit;
                if let Some(obj) = self.objects[i].take() {
                    if let ObjectKind::Host { class_id, data_id, .. } = obj.kind {
                        if let Some(h) = host.as_deref_mut() {
                            h.finalize_host_object(class_id, data_id);
                        }
                    }
                }
                self.free_objects.push(i as u32);
            }
        }
        // Word-level sweep over strings.
        let mut any_ropes = false;
        let has_ill = !self.ill_formed.is_empty();
        for (w, alloc_word) in self.alloc_strings.words.iter_mut().enumerate() {
            let alloc = *alloc_word;
            if alloc == 0 {
                continue;
            }
            let marked = self.marks.strings.words.get(w).copied().unwrap_or(0);
            let mut dead = alloc & !marked;
            let mut lb = alloc & marked;
            if dead != 0 {
                *alloc_word = lb;
                while dead != 0 {
                    let bit = dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    let i = w * 64 + bit;
                    self.strings[i] = None;
                    if has_ill {
                        self.ill_formed.remove(&(i as u32));
                    }
                    self.free_strings.push(i as u32);
                }
            }
            while lb != 0 {
                let bit = lb.trailing_zeros() as usize;
                lb &= lb - 1;
                if let Some(s) = self.strings[w * 64 + bit].as_ref() {
                    if s.is_flat() {
                        live += STRING_BYTES + s.byte_len();
                    } else {
                        any_ropes = true;
                        live += STRING_BYTES;
                    }
                }
            }
        }
        self.has_ropes = any_ropes;
        if !self.ill_formed.is_empty() {
            live += self.ill_formed.values().map(|u| u.len() * 2 + 16).sum::<usize>();
        }
        // Word-level sweep over bigints.
        for (w, alloc_word) in self.alloc_bigints.words.iter_mut().enumerate() {
            let alloc = *alloc_word;
            if alloc == 0 {
                continue;
            }
            let marked = self.marks.bigints.words.get(w).copied().unwrap_or(0);
            let mut dead = alloc & !marked;
            let mut lb = alloc & marked;
            if dead != 0 {
                *alloc_word = lb;
                while dead != 0 {
                    let bit = dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    let i = w * 64 + bit;
                    self.bigints[i] = None;
                    self.free_bigints.push(i as u32);
                }
            }
            while lb != 0 {
                let bit = lb.trailing_zeros() as usize;
                lb &= lb - 1;
                if let Some(b) = self.bigints[w * 64 + bit].as_ref() {
                    live += BIGINT_BYTES + b.byte_size();
                }
            }
        }
        // Word-level sweep over upvalues (64 live slots accounted in 1 popcnt).
        for (w, alloc_word) in self.alloc_upvalues.words.iter_mut().enumerate() {
            let alloc = *alloc_word;
            if alloc == 0 {
                continue;
            }
            let marked = self.marks.upvalues.words.get(w).copied().unwrap_or(0);
            let mut dead = alloc & !marked;
            let lb = alloc & marked;
            if dead != 0 {
                *alloc_word = lb;
                while dead != 0 {
                    let bit = dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    let i = w * 64 + bit;
                    self.upvalues[i] = None;
                    self.free_upvalues.push(i as u32);
                }
            }
            live += (lb.count_ones() as usize) * UPVALUE_BYTES;
        }
        // Word-level sweep over functions (skips all-live 64-slot words; live bytes
        // were already accounted during mark!).
        for (w, alloc_word) in self.alloc_funcs.words.iter_mut().enumerate() {
            let alloc = *alloc_word;
            if alloc == 0 {
                continue;
            }
            let marked = self.marks.funcs.words.get(w).copied().unwrap_or(0);
            let mut dead = alloc & !marked;
            if dead == 0 {
                continue;
            }
            *alloc_word = alloc & marked;
            while dead != 0 {
                let bit = dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let i = w * 64 + bit;
                self.funcs[i] = None;
                self.free_funcs.push(i as u32);
            }
        }
        // Word-level sweep over accessors (64 live slots accounted in 1 popcnt).
        for (w, alloc_word) in self.alloc_accessors.words.iter_mut().enumerate() {
            let alloc = *alloc_word;
            if alloc == 0 {
                continue;
            }
            let marked = self.marks.accessors.words.get(w).copied().unwrap_or(0);
            let mut dead = alloc & !marked;
            let lb = alloc & marked;
            if dead != 0 {
                *alloc_word = lb;
                while dead != 0 {
                    let bit = dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    let i = w * 64 + bit;
                    self.accessors[i] = None;
                    self.free_accessors.push(i as u32);
                }
            }
            live += (lb.count_ones() as usize) * ACCESSOR_BYTES;
        }
        let shape_marks = &self.marks.shapes;
        self.shapes.sweep(&|i| shape_marks.get(i));
        self.allocated_bytes = live;
    }
}
