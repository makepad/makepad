//! Word-level `BitSet` sweep skipping 64-slot all-live & all-empty words (`Slice 7a`),
//! then arena tail truncation so a transient spike gives its memory back. The
//! paged object and string arenas sweep page by page, skip freed pages whole,
//! and free every page the sweep emptied (DOD-10B).

use crate::bytecode::{ConstEntry, FunctionBytecode, Op, UpvalueDesc};
use crate::fast_hash::FastHashSet;
use crate::gc::{
    BitSet, GcHeap, GcScratch, HostTraceHook, ACCESSOR_BYTES, BIGINT_BYTES, OBJECT_BYTES, ROPE_NODE_BYTES, STRING_BYTES,
    UPVALUE_BYTES,
};
use crate::ic::{IcSite, MegaCache};
use crate::js_string::JsString;
use crate::object::{JsObject, ObjectKind};
use crate::object_data::SideArenas;
use crate::paged_arena::{PAGE_SHIFT, PAGE_WORDS};
use crate::value::{FuncId, ObjId, ShapeId, UpvalueId};
use std::mem::size_of;
use std::rc::Rc;

/// Bytes a compiled function holds, its IC sites and regex programs aside:
/// the arena slot and IC table slot, the `Rc` box, its exact-fit arrays and
/// its cold metadata.
pub(crate) fn func_bytes(f: &FunctionBytecode) -> usize {
    size_of::<Option<Rc<FunctionBytecode>>>()
        + size_of::<Vec<IcSite>>()
        + 2 * size_of::<usize>()
        + size_of::<FunctionBytecode>()
        + f.ops.len() * size_of::<Op>()
        + f.consts.len() * size_of::<ConstEntry>()
        + (f.ic_atoms.len() + f.gc_atoms.len()) * size_of::<crate::atom::Atom>()
        + f.upvalue_descs.len() * size_of::<UpvalueDesc>()
        + f.children.len() * size_of::<FuncId>()
        + f.cold_bytes()
}

/// An arena whose capacity is mostly empty: worth giving back.
#[inline]
fn is_sparse(capacity: usize, len: usize) -> bool {
    capacity >= 4096 && capacity > len.saturating_mul(4).max(1024)
}

/// Pops an arena's trailing free slots and, once its capacity is mostly
/// empty, returns the spare capacity. True when it shrank the capacity.
///
/// No live handle names a trailing `None` slot: the sweep just freed it or it
/// was free already, and the weak tables (ICs, caches, buffer side tables)
/// dropped dead ids before this runs. `free` keeps exactly the free slots
/// below the new length; the bit sets keep `words.len() * 64 >= slots.len()`.
pub(crate) fn shrink_arena<T>(slots: &mut Vec<Option<T>>, free: &mut Vec<u32>, alloc_bits: &mut BitSet, marks_bits: &mut BitSet) -> bool {
    let old_len = slots.len();
    let mut new_len = old_len;
    while new_len > 0 && slots[new_len - 1].is_none() {
        new_len -= 1;
    }
    if new_len < old_len {
        slots.truncate(new_len);
        free.retain(|&i| (i as usize) < new_len);
        let words = new_len.div_ceil(64);
        alloc_bits.words.truncate(words);
        marks_bits.words.truncate(words);
    }
    if !is_sparse(slots.capacity(), new_len) {
        return false;
    }
    slots.shrink_to_fit();
    free.shrink_to_fit();
    alloc_bits.words.shrink_to_fit();
    marks_bits.words.shrink_to_fit();
    true
}

/// Cuts a paged arena's bit sets to its pages (`words` covering
/// `slot_bound` slots) and gives back their spare capacity once mostly empty.
fn trim_paged_bits(slot_bound: usize, alloc_bits: &mut BitSet, marks_bits: &mut BitSet) {
    let words = slot_bound.div_ceil(64);
    for bits in [alloc_bits, marks_bits] {
        bits.words.truncate(words);
        if bits.words.capacity() > (words * 4).max(PAGE_WORDS) {
            bits.words.shrink_to_fit();
        }
    }
}

/// Records GC-special objects into `scratch` and returns immediate live byte
/// count for a marked object (called during mark while `obj` is hot in L1).
#[inline]
pub(crate) fn account_marked_obj(id: ObjId, obj: &JsObject, side: SideArenas<'_>, scratch: &mut GcScratch) -> usize {
    if matches!(obj.kind, ObjectKind::Ordinary) && obj.overflow.is_none() {
        return OBJECT_BYTES;
    }
    account_marked_obj_slow(id, obj, side, scratch)
}

#[cold]
#[inline(never)]
fn account_marked_obj_slow(id: ObjId, obj: &JsObject, side: SideArenas<'_>, scratch: &mut GcScratch) -> usize {
    match &obj.kind {
        ObjectKind::Map(data) | ObjectKind::Set(data) => {
            if data.active_for_each == 0 && data.entries.len() > data.size.saturating_mul(2).max(16) {
                scratch.compact_maps.push(id);
                return 0;
            }
            non_ordinary_obj_bytes(obj, side, &mut scratch.regex_programs)
        }
        &ObjectKind::MapIterator { target, .. } | &ObjectKind::SetIterator { target, .. } if target != ObjId::NONE => {
            scratch.iter_targets.insert(target);
            OBJECT_BYTES + obj.overflow_len() * 8
        }
        ObjectKind::WeakMap(_) => { scratch.weak_maps.push(id); 0 }
        ObjectKind::WeakSet(_) => { scratch.weak_sets.push(id); 0 }
        ObjectKind::WeakRef { .. } | ObjectKind::FinalizationRegistry(_) => { scratch.weak_cells.push(id); 0 }
        _ => non_ordinary_obj_bytes(obj, side, &mut scratch.regex_programs),
    }
}

/// Accounts bytes for any non-plain or overflow-bearing live object (called
/// during the mark phase while `obj` is already hot in L1 cache).
#[cold]
#[inline(never)]
pub(crate) fn non_ordinary_obj_bytes(obj: &JsObject, side: SideArenas<'_>, regex_programs: &mut FastHashSet<usize>) -> usize {
    let mut live = OBJECT_BYTES + obj.overflow_len() * 8 + obj.kind.box_bytes() + side.bytes(&obj.kind);
    live += match &obj.kind {
        ObjectKind::Map(data) | ObjectKind::Set(data) => data.bytes(),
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
        ObjectKind::ArrayBuffer(b) => b.data.len(),
        ObjectKind::HostWithSlots(h) => h.internal.len() * size_of::<crate::value::JsValue>(),
        ObjectKind::BoundFn(b) => b.bound_args.len() * size_of::<crate::value::JsValue>(),
        ObjectKind::Arguments(map) => map.len() * std::mem::size_of::<Option<UpvalueId>>(),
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
        self.sweep_jit();
        let mut live = live_marked_bytes;
        // Weak-invalidate IC entries referencing unmarked shapes or objects BEFORE
        // any freed ShapeId or ObjId is recycled (eliminates ABA aliasing).
        {
            let shape_marks = &self.marks.shapes;
            let obj_marks = &self.marks.objects;
            let func_marks = &self.marks.funcs;
            let shape_live = |s: ShapeId| shape_marks.get(s.0 as usize);
            let obj_live = |o: ObjId| obj_marks.get(o.0 as usize);
            let mut live_sites = 0;
            let mut live_ic_heap = 0;
            for (i, table) in self.ic_tables.iter_mut().enumerate() {
                if table.is_empty() {
                    continue;
                }
                if func_marks.get(i) {
                    live_sites += table.len();
                    for site in table.iter_mut() {
                        site.sweep(&shape_live, &obj_live);
                        live_ic_heap += site.heap_bytes();
                    }
                } else {
                    *table = Vec::new();
                }
            }
            self.table_bytes = live_sites * size_of::<IcSite>() + live_ic_heap + mega_cache.bytes();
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
        // Word-level sweep over objects, page by page: a freed page is one
        // check; within a page, BOTH 64-slot all-empty AND all-live words take
        // one branch (live object bytes were accounted during mark while each
        // live object was hot in L1). Page `p` owns words `p * PAGE_WORDS..`.
        // Each dead bit clears with its slot, before the host finalizer runs:
        // a finalizer that unwinds leaves the bits and the arena agreeing.
        let words = self.alloc_objects.words.len();
        for p in 0..self.objects.page_count() {
            if !self.objects.has_page(p) {
                continue;
            }
            let w0 = p * PAGE_WORDS;
            for w in w0..(w0 + PAGE_WORDS).min(words) {
                let alloc = self.alloc_objects.words[w];
                if alloc == 0 {
                    continue;
                }
                let marked = self.marks.objects.words.get(w).copied().unwrap_or(0);
                let mut dead = alloc & !marked;
                if dead == 0 {
                    continue;
                }
                while dead != 0 {
                    let bit = dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    self.alloc_objects.words[w] &= !(1u64 << bit);
                    if let Some(obj) = self.objects.remove_in_page(p, (w - w0) * 64 + bit) {
                        self.free_side_data(&obj.kind);
                        if let Some((class_id, data_id)) = obj.kind.host_parts() {
                            if let Some(h) = host.as_deref_mut() {
                                h.finalize_host_object(class_id, data_id);
                            }
                        }
                    }
                }
            }
        }
        // Word-level sweep over strings, page by page. A dead rope frees its
        // node; a live rope already flattened becomes a flat string in place
        // and frees its node, so long-lived ropes cost no node after a sweep.
        let mut any_ropes = false;
        let has_ill = !self.ill_formed.is_empty();
        let words = self.alloc_strings.words.len();
        for p in 0..self.strings.page_count() {
            if !self.strings.has_page(p) {
                continue;
            }
            let w0 = p * PAGE_WORDS;
            for w in w0..(w0 + PAGE_WORDS).min(words) {
                let alloc = self.alloc_strings.words[w];
                if alloc == 0 {
                    continue;
                }
                let marked = self.marks.strings.words.get(w).copied().unwrap_or(0);
                let mut dead = alloc & !marked;
                let mut lb = alloc & marked;
                if dead != 0 {
                    self.alloc_strings.words[w] = lb;
                    while dead != 0 {
                        let bit = dead.trailing_zeros() as usize;
                        dead &= dead - 1;
                        if let Some(JsString::Rope { rope_idx, .. }) = self.strings.remove_in_page(p, (w - w0) * 64 + bit) {
                            self.ropes.remove(rope_idx);
                        }
                        if has_ill {
                            self.ill_formed.remove(&((w * 64 + bit) as u32));
                        }
                    }
                }
                while lb != 0 {
                    let bit = lb.trailing_zeros() as usize;
                    lb &= lb - 1;
                    let idx = (w * 64 + bit) as u32;
                    debug_assert_eq!(idx as usize >> PAGE_SHIFT, p);
                    let s = self.strings.get_live_mut(idx);
                    let (utf16_len, rope_idx) = match s {
                        JsString::Flat { text, .. } => {
                            live += STRING_BYTES + text.len();
                            continue;
                        }
                        JsString::Inline { .. } => {
                            live += STRING_BYTES;
                            continue;
                        }
                        JsString::Rope { utf16_len, rope_idx, .. } => (*utf16_len, *rope_idx),
                    };
                    if self.ropes.get_live(rope_idx).flat.get().is_none() {
                        any_ropes = true;
                        live += STRING_BYTES + ROPE_NODE_BYTES;
                        continue;
                    }
                    let text = self.ropes.remove(rope_idx).and_then(|node| node.flat.into_inner()).expect("flattened rope");
                    live += STRING_BYTES + text.len();
                    *s = JsString::Flat { utf16_len, text };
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
        self.table_bytes += self.shapes.sweep(&|i| shape_marks.get(i));
        self.shrink_arenas();
        self.allocated_bytes = live + self.table_bytes;
    }

    /// Frees the paged arenas' empty pages (`reclaim_empty_pages`) and
    /// truncates every other arena's tail (see `shrink_arena`); the IC
    /// tables follow `funcs` slot for slot.
    fn shrink_arenas(&mut self) {
        let m = &mut self.marks;
        self.objects.reclaim_empty_pages();
        trim_paged_bits(self.objects.slot_bound(), &mut self.alloc_objects, &mut m.objects);
        self.strings.reclaim_empty_pages();
        trim_paged_bits(self.strings.slot_bound(), &mut self.alloc_strings, &mut m.strings);
        self.ropes.reclaim_empty_pages();
        self.arrays.reclaim_empty_pages();
        self.closures.reclaim_empty_pages();
        shrink_arena(&mut self.bigints, &mut self.free_bigints, &mut self.alloc_bigints, &mut m.bigints);
        shrink_arena(&mut self.upvalues, &mut self.free_upvalues, &mut self.alloc_upvalues, &mut m.upvalues);
        shrink_arena(&mut self.accessors, &mut self.free_accessors, &mut self.alloc_accessors, &mut m.accessors);
        let shrunk = shrink_arena(&mut self.funcs, &mut self.free_funcs, &mut self.alloc_funcs, &mut m.funcs);
        self.ic_tables.truncate(self.funcs.len());
        if shrunk || is_sparse(self.ic_tables.capacity(), self.ic_tables.len()) {
            self.ic_tables.shrink_to_fit();
        }
    }
}
