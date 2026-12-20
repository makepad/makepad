//! Word-level `BitSet` sweep skipping 64-slot all-live & all-empty words (`Slice 7a`),
//! then arena tail truncation so a transient spike gives its memory back. The
//! paged object and string arenas sweep page by page, skip freed pages whole,
//! and free every page the sweep emptied (DOD-10B).

use crate::bytecode::{FunctionBytecode, UpvalueDesc};
use crate::reg_bytecode::RegOp;
use crate::fast_hash::FastHashSet;
use crate::gc::{
    BitSet, GcHeap, GcScratch, HostTraceHook, ACCESSOR_BYTES, BIGINT_BYTES, OBJECT_BYTES, ROPE_NODE_BYTES, STRING_BYTES,
    UPVALUE_BYTES,
};
use crate::ic::{IcSite, MegaCache};
use crate::js_string::JsString;
use crate::object::{JsObject, ObjectKind};
use crate::object_data::SideArenas;
use crate::paged_arena::PAGE_WORDS;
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
        + f.ops.len() * size_of::<RegOp>()
        + f.consts.len() * size_of::<crate::value::JsValue>()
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
pub(crate) fn account_marked_obj(id: ObjId, obj: &JsObject, side: SideArenas<'_>, scratch: &mut GcScratch) -> usize {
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
        ObjectKind::Intl(object) => object.bytes(regex_programs),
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

/// What a dead object was charged for, as far as it is cheap to tell: its
/// slot, out-of-line slots, boxed kind and array or closure data. Never
/// more than its allocation and growth counted (`note_alloc`), so a minor
/// collection's byte count stays at or above the live bytes.
#[inline]
pub(crate) fn dead_obj_bytes(obj: &JsObject, side: SideArenas<'_>) -> usize {
    if matches!(obj.kind, ObjectKind::Ordinary) && obj.overflow.is_none() {
        return OBJECT_BYTES;
    }
    OBJECT_BYTES + obj.overflow_len() * 8 + obj.kind.box_bytes() + side.bytes(&obj.kind)
}

impl GcHeap {
    pub(crate) fn sweep_arenas(
        &mut self,
        host: Option<&mut dyn HostTraceHook>,
        live_marked_bytes: usize,
        mega_cache: &mut MegaCache,
        scratch: &GcScratch,
    ) {
        self.sweep_jit();
        let mut live = live_marked_bytes;
        self.sweep_ics(mega_cache, false);
        live += self.sweep_buffer_tables();
        self.sweep_objects::<false>(host);
        // The mark counted flat text. Slot and node totals come from
        // the arenas after reclamation, so only dead strings need a visit.
        self.sweep_strings::<false>();
        for &id in &scratch.flat_ropes {
            let s = self.strings.get_live_mut(id.0);
            let JsString::Rope { utf16_len, rope_idx, .. } = *s else { continue };
            let text = self.ropes.remove(rope_idx).and_then(|node| node.flat.into_inner()).expect("flattened rope");
            *s = JsString::Flat { utf16_len, text };
        }
        self.has_ropes = self.ropes.live_count() != 0;
        self.any_rope_flattened.set(false);
        live += self.strings.live_count() * STRING_BYTES + self.ropes.live_count() * ROPE_NODE_BYTES;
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

    /// Weak-invalidates IC entries naming a dead shape or object before any
    /// freed `ShapeId` or `ObjId` is recycled (no ABA aliasing), and drops
    /// the IC tables of dead functions. Recounts `table_bytes` from the IC
    /// tables and the megamorphic cache. With `shapes_kept` every shape
    /// counts as live. O(IC sites of live functions).
    pub(crate) fn sweep_ics(&mut self, mega_cache: &mut MegaCache, shapes_kept: bool) {
        let shape_marks = &self.marks.shapes;
        let shape_live = |s: ShapeId| shapes_kept || shape_marks.get(s.0 as usize);
        let obj_marks = &self.marks.objects;
        let func_marks = &self.marks.funcs;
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
        mega_cache.sweep(&shape_live, &obj_live, &|atom| {
            atom.as_index().is_some() || crate::atom::AtomTable::is_predefined(atom) || self.marks.atoms.get(atom.0 as usize)
        });
        self.ctor_cache.sweep(&shape_live, &obj_live);
        self.table_bytes += self.ctor_cache.bytes();
    }

    /// Drops the records of dead buffers and views before their ids are
    /// reused. Returns the bytes the remaining records hold.
    pub(crate) fn sweep_buffer_tables(&mut self) -> usize {
        let mut live = 0;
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
        live
    }

    /// Major and minor collection both free dead strings and their
    /// rope nodes. Only a minor needs the bytes released.
    pub(crate) fn sweep_strings<const FREED: bool>(&mut self) -> usize {
        let mut freed = 0;
        let marks = &self.marks.strings;
        let ropes = &mut self.ropes;
        let check_flat = self.any_rope_flattened.get();
        self.strings.sweep(&mut self.alloc_strings.words, &marks.words, |s| {
            if FREED {
                freed += STRING_BYTES + s.text_bytes();
            }
            if let JsString::Rope { rope_idx, .. } = s {
                let node = ropes.remove(*rope_idx);
                if !check_flat {
                    // Clearing the slot tag suffices. No node owns text,
                    // so the payload need not be loaded or dropped.
                    debug_assert!(node.as_ref().is_some_and(|node| node.flat.get().is_none()));
                    std::mem::forget(node);
                }
            }
        });
        if !self.ill_formed.is_empty() {
            self.ill_formed.retain(|&id, _| marks.get(id as usize));
        }
        freed
    }

    /// Frees every allocated, unmarked object: word by word, page by page.
    /// A freed page is one check; within a page, a 64-slot word with no
    /// dead object is one branch (live bytes were counted during mark).
    /// Page `p` owns words `p * PAGE_WORDS..`. Host finalizers run after
    /// the sweep, so one that unwinds leaves the bits and the arena
    /// agreeing. With `FREED`, returns the bytes the dead objects held
    /// (`dead_obj_bytes`); else 0.
    pub(crate) fn sweep_objects<const FREED: bool>(&mut self, host: Option<&mut dyn HostTraceHook>) -> usize {
        let mut freed = 0;
        let mut finalize = Vec::new();
        let (arrays, closures) = (&mut self.arrays, &mut self.closures);
        self.objects.sweep(&mut self.alloc_objects.words, &self.marks.objects.words, |obj| {
            if FREED {
                freed += dead_obj_bytes(obj, SideArenas { arrays, closures });
            }
            if let Some(parts) = obj.kind.host_parts() { finalize.push(parts); }
        });
        // A major mark rebuilt the side bits from exactly the surviving
        // owners. Sweep in slot order and free each dead word at once.
        arrays.sweep_side(&self.marks.gen.old_arrays.words);
        closures.sweep_side(&self.marks.gen.old_closures.words);
        if let Some(h) = host {
            for (class_id, data_id) in finalize {
                h.finalize_host_object(class_id, data_id);
            }
        }
        freed
    }

    /// Frees the paged arenas' empty pages (`reclaim_empty_pages`) and
    /// truncates every other arena's tail (see `shrink_arena`); the IC
    /// tables follow `funcs` slot for slot.
    pub(crate) fn shrink_arenas(&mut self) {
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
