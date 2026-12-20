#![forbid(unsafe_code)]
//! Generational collection over sticky mark bits.
//!
//! The collector never moves a cell, so the young generation is a state,
//! not a space: a cell is old when its mark bit is set. A full collection
//! leaves exactly the live cells marked, and the bits stay set until the
//! next full collection resets them. A minor collection marks from the
//! roots and the remembered cells, never descends into an old cell, and
//! frees the allocated cells it left unmarked: the young ones that died.
//! Marking a young cell promotes it.
//!
//! The remembered set is every old cell written since the last
//! collection. Remembered arenas set a dirty bit on every `&mut` they hand
//! out to potentially old cells and the `GcHeap` setters of upvalues and
//! accessors set theirs here, so safe Rust cannot store a young reference
//! into an old cell unseen. Arenas track writes while minors may run.
//! Array and closure data are traced with their
//! owner object; `old_arrays` and `old_closures` say whose owner is old.
//!
//! Native stores acquire their descriptors through the same mutable
//! borrows. External edges use the embedder's wrapper barrier. Functions
//! are retained until a full collection and queued on creation or reparse.
//!
//! Weak references need nothing more. A weak map, `WeakRef` or registry
//! written since the last collection is remembered and processed as a full
//! collection would; one not written holds only old keys and targets,
//! which a minor collection keeps.
//!
//! Minor collections pay where a full mark is long and most young cells
//! die: a large old generation (`MIN_MINOR_OLD`) and a nursery that
//! frees at least half its bytes. A minor collection that frees less turns
//! them off for the next one, two, four, then eight full collections; a
//! smaller heap is paced exactly as with full collections alone.
//!
//! A minor collection frees no shape, atom or function and compacts no
//! `Map` (an old iterator it does not trace may be walking it). Its byte
//! count subtracts what the dead young cells were charged; the old garbage
//! it leaves is counted until the next full collection.

use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::paged_arena::PagedArena;
use crate::gc::{
    BitSet, GcHeap, GcMarkItem, GcTracer, HostTraceHook, ACCESSOR_BYTES, BIGINT_BYTES,
    STRING_BYTES, UPVALUE_BYTES,
};
use crate::gc_pacing::{paced_threshold, MIN_GC_THRESHOLD};
use crate::ic::MegaCache;
use crate::js_string::JsString;
use crate::object::ObjectKind;
use crate::object_data::{ArrayStorage, SideArenas};
use crate::value::{FuncId, ObjId};
use std::cell::Cell;


/// Standard nursery. Large heaps can hold two such batches between
/// collections without consuming more than half the major headroom.
const NURSERY: usize = 8 * 1024 * 1024;
/// Minor collections run once a full collection leaves this much live.
const MIN_MINOR_OLD: usize = 16 * 1024 * 1024;
/// The most full collections a poor minor collection skips minors for.
const MAX_BACKOFF: u32 = 8;

/// What the generational collector keeps between collections.
pub(crate) struct GenState {
    /// A major collection established the old generation.
    old_valid: bool,
    /// Array data slots whose owner object is old.
    pub(crate) old_arrays: BitSet,
    /// Closure data slots whose owner object is old.
    pub(crate) old_closures: BitSet,
    /// Upvalues set since the last collection.
    pub(crate) dirty_upvalues: FastHashSet<usize>,
    /// Accessor pairs set since the last collection.
    pub(crate) dirty_accessors: FastHashSet<usize>,
    pub(super) wrappers: super::dom_gc::Wrappers,
    funcs: FastHashSet<FuncId>,
    pub(crate) dirty_ics: FastHashSet<(FuncId, u16)>,
    pub(crate) dirty_jit: FastHashSet<usize>,
    pub(crate) dirty_shared_rows: FastHashSet<usize>,
    /// `live_after_gc` after the last full collection.
    major_live: usize,
    /// The old generation is collected once a minor collection leaves
    /// `allocated_bytes` at or above this.
    major_trigger: usize,
    /// The heap limit the host last paced with (`update_gc_threshold`).
    cap: usize,
    /// The last collection was minor.
    last_minor: bool,
    /// Full collections to run before minor ones resume.
    skip_majors: u32,
    /// What the next poor minor collection sets `skip_majors` to, halved
    /// by every good one.
    backoff: u32,
    /// `wants_boundary_collection` said yes: the turn boundary's
    /// collection that follows is a paced one.
    pub(crate) boundary_due: Cell<bool>,
    /// Tests: every allocation asks for a collection, and every fourth is
    /// full.
    stress: bool,
    minor_runs: u64,
}

impl Default for GenState {
    fn default() -> Self {
        Self {
            old_valid: false,
            old_arrays: BitSet::default(),
            old_closures: BitSet::default(),
            dirty_upvalues: Default::default(),
            dirty_accessors: Default::default(),
            wrappers: Default::default(),
            funcs: Default::default(),
            dirty_ics: Default::default(),
            dirty_jit: Default::default(),
            dirty_shared_rows: Default::default(),
            major_live: 0,
            major_trigger: MIN_GC_THRESHOLD,
            cap: usize::MAX,
            last_minor: false,
            skip_majors: 0,
            backoff: 0,
            boundary_due: Cell::new(false),
            stress: false,
            minor_runs: 0,
        }
    }
}

impl GenState {
    /// A full collection starts: array and closure owners are found old
    /// again as they are traced.
    pub(crate) fn begin_major(&mut self, arrays: usize, closures: usize) {
        self.old_arrays.reset(arrays);
        self.old_closures.reset(closures);
    }

    /// Give transient graphs longer to die when scanning a large old
    /// generation's roots. The full collection and heap limits still win.
    fn nursery(&self) -> usize {
        let headroom = self.major_trigger.saturating_sub(self.major_live);
        let batch = (headroom / 2).clamp(NURSERY, 2 * NURSERY);
        (self.major_live / 2).clamp(MIN_GC_THRESHOLD, batch)
    }

    /// Whether paced collections are minor for now.
    fn minors_on(&self) -> bool {
        self.old_valid && self.skip_majors == 0 && self.major_live >= MIN_MINOR_OLD
    }
}

/// A word is on the sparse list exactly when one of its bits is set.
/// Empty while minors are off. Pages added since the last collection
/// contain only young cells and do not need a barrier yet.
#[derive(Default)]
struct DirtySlots {
    words: Vec<u64>,
    touched: Vec<u32>,
}

impl DirtySlots {
    #[inline]
    fn record(&mut self, id: u32) {
        let w = id >> 6;
        if let Some(word) = self.words.get_mut(w as usize) {
            if *word == 0 { self.touched.push(w); }
            *word |= 1u64 << (id & 63);
        }
    }

    fn contains(&self, id: ObjId) -> bool {
        self.words.get((id.0 >> 6) as usize).is_some_and(|word| word & (1u64 << (id.0 & 63)) != 0)
    }
}

/// Read-only arena operations dereference directly. There is
/// deliberately no DerefMut: every writable view runs the barrier.
pub(crate) struct RememberedArena<T> {
    slots: PagedArena<T>,
    dirty: DirtySlots,
    track: bool,
}

impl<T> From<PagedArena<T>> for RememberedArena<T> {
    fn from(slots: PagedArena<T>) -> Self { Self { slots, dirty: DirtySlots::default(), track: false } }
}

impl<T> Default for RememberedArena<T> {
    fn default() -> Self { PagedArena::new().into() }
}

impl<T> std::ops::Deref for RememberedArena<T> {
    type Target = PagedArena<T>;
    fn deref(&self) -> &Self::Target { &self.slots }
}

impl<T> RememberedArena<T> {
    #[inline(always)]
    pub(crate) fn insert(&mut self, value: T) -> u32 { self.slots.insert(value) }
    pub(crate) fn insert_resident(&mut self, ids: &mut [u32], make: impl Fn() -> T) {
        self.slots.insert_resident(ids, make);
    }
    pub(crate) fn remove(&mut self, id: u32) -> Option<T> { self.slots.remove(id) }
    pub(crate) fn reclaim_empty_pages(&mut self) -> usize { self.slots.reclaim_empty_pages() }
    pub(crate) fn sweep(&mut self, alloc: &mut [u64], marks: &[u64], dead: impl FnMut(&T)) {
        self.slots.sweep(alloc, marks, dead);
    }
    pub(crate) fn sweep_side(&mut self, marks: &[u64]) { self.slots.sweep_side(marks); }

    #[inline]
    pub(crate) fn tracking(&self) -> bool {
        self.track
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, id: u32) -> Option<&mut T> {
        let slot = self.slots.get_mut(id)?;
        self.dirty.record(id);
        Some(slot)
    }

    #[inline]
    pub(crate) fn get_live_mut(&mut self, id: u32) -> &mut T {
        let slot = self.slots.get_live_mut(id);
        self.dirty.record(id);
        slot
    }

    // Every surviving young cell is now old. Clear the sparse set and
    // cover the current pages before handing out writable views again.
    fn track_writes(&mut self, on: bool, major: bool) {
        let bound = self.slots.slot_bound() / 64;
        let DirtySlots { words, touched } = &mut self.dirty;
        if major {
            words.clear();
            touched.clear();
        } else {
            for w in touched.drain(..) { words[w as usize] = 0; }
        }
        words.resize(if on { bound } else { 0 }, 0);
        if major && words.capacity() > (bound * 4).max(crate::paged_arena::PAGE_WORDS) {
            words.shrink_to_fit();
            touched.shrink_to_fit();
        }
        self.track = on;
    }

    fn for_each_old(&self, marks: &BitSet, mut visit: impl FnMut(usize)) {
        for &word in &self.dirty.touched {
            let w = word as usize;
            let mut bits = self.dirty.words[w] & marks.words.get(w).copied().unwrap_or(0);
            while bits != 0 {
                visit(w * 64 + bits.trailing_zeros() as usize);
                bits &= bits - 1;
            }
        }
    }
}

impl RememberedArena<ArrayStorage> {
    /// Two distinct live arrays. Use `ArrayStorage::overwrite` for element
    /// writes to preserve the hole check and the no-GC-edges proof.
    #[inline]
    pub(crate) fn array_pair(&mut self, write: u32, read: u32) -> Option<(&mut ArrayStorage, &ArrayStorage)> {
        let pair = self.slots.get_mut_and_ref(write, read)?;
        self.dirty.record(write);
        Some(pair)
    }
}

impl BitSet {
    // All old slots are marked. A revisited word, even after returning
    // and reusing a JIT reservation, loses each dead slot exactly once.
    fn sweep_words(&mut self, marks: &BitSet, mut release: impl FnMut(usize, u64)) {
        for word in self.nursery.as_mut().expect("minor without allocation log").drain(..) {
            let w = word as usize;
            let dead = self.words[w] & !marks.words[w];
            if dead != 0 {
                self.words[w] &= !dead;
                release(w, dead);
            }
        }
    }

    fn sweep_pages<T>(&mut self, marks: &BitSet, arena: &mut PagedArena<T>, mut dead: impl FnMut(u32, &T)) {
        self.sweep_words(marks, |word, bits| arena.remove_word(word, bits, &mut dead));
    }

    fn sweep_nursery(&mut self, marks: &BitSet, mut dead: impl FnMut(u32)) {
        self.sweep_words(marks, |w, mut bits| {
            while bits != 0 {
                dead((w * 64) as u32 + bits.trailing_zeros());
                bits &= bits - 1;
            }
        });
    }
}

impl GcHeap {
    /// Minor collections run so far.
    pub fn minor_gc_runs(&self) -> u64 {
        self.marks.gen.minor_runs
    }

    /// Tests and fuzzing: every allocation asks for a collection, three of
    /// four of them minor at any heap size. Off restores the pacing.
    pub fn stress_minor_gc(&mut self, on: bool) {
        self.marks.gen.stress = on;
        self.pace_next();
        self.gc_needed = self.allocated_bytes >= self.next_gc_threshold;
        if self.gc_needed {
            self.safepoint_threshold.set(u32::MAX);
        }
    }

    /// The heap limit the pacing keeps under, from `update_gc_threshold`.
    pub(crate) fn note_gc_cap(&mut self, cap: usize) {
        self.marks.gen.cap = cap;
    }

    /// Sets the next collection's threshold from what the last one left
    /// (`live_after_gc`). A full collection paces the next full one
    /// (`paced_threshold`). While minor collections run, the next one comes
    /// a nursery later, but never past the full trigger: the heap peaks
    /// where it would with full collections alone. Never past the limit.
    pub(crate) fn pace_next(&mut self) {
        let live = self.live_after_gc;
        let gen = &mut self.marks.gen;
        if !gen.last_minor {
            gen.major_live = live;
            gen.major_trigger = paced_threshold(live);
        }
        self.next_gc_threshold = if gen.stress {
            0
        } else if gen.minors_on() {
            live.saturating_add(gen.nursery()).min(gen.major_trigger).min(gen.cap)
        } else {
            gen.major_trigger.min(gen.cap)
        };
    }

    /// Makes the next safepoint run a full collection.
    pub(crate) fn request_full_gc(&mut self) {
        self.gc_needed = true;
        self.marks.gen.old_valid = false;
    }

    /// Decides whether this collection can be minor: the pacing asked for it (the
    /// allocation trigger or a turn boundary), a full collection made the
    /// marks the old generation, and all writes were tracked since then.
    pub(crate) fn minor_due(&mut self) -> bool {
        let gen = &self.marks.gen;
        let paced = self.gc_needed || gen.boundary_due.get() || gen.stress;
        // Every arena tracked every write since the last collection.
        paced && gen.old_valid && self.objects.tracking() && (gen.minors_on() || gen.stress)
    }

    /// After a minor collection: whether the old generation is due. It is
    /// once less than a quarter nursery is left below the full trigger (or
    /// the limit): minor collections would come ever faster and free less.
    pub(crate) fn major_due_after_minor(&self) -> bool {
        let gen = &self.marks.gen;
        let stress_major = gen.stress && gen.minor_runs % 4 == 0;
        stress_major || self.allocated_bytes.saturating_add(gen.nursery() / 4) >= gen.major_trigger.min(gen.cap)
    }

    /// One minor collection: marks the young cells reachable from the roots
    /// and the remembered set, and frees the young cells it did not reach.
    /// Visits roots, touched cards and nursery allocations. Only majors
    /// trim arenas, so freed slots can be reused by the next nursery.
    pub(crate) fn collect_minor(
        &mut self,
        template_cache: &mut FastHashMap<(FuncId, u32), ObjId>,
        mega_cache: &mut MegaCache,
        roots: &mut dyn FnMut(&mut GcTracer<'_>),
        ephemerons: &mut dyn FnMut(&mut GcTracer<'_>),
        mut host: Option<&mut dyn HostTraceHook>,
    ) {
        let allocated = self.allocated_bytes.saturating_sub(self.live_after_gc);
        let marks = &mut self.marks;
        marks.objects.grow(self.objects.slot_bound());
        marks.strings.grow(self.strings.slot_bound());
        marks.bigints.grow(self.bigints.len());
        marks.upvalues.grow(self.upvalues.len());
        marks.accessors.grow(self.accessors.len());
        marks.funcs.grow(self.funcs.len());
        self.worklist.clear();
        marks.pending_objects.clear();
        self.remember(&mut host);
        {
            let young_strings = self.has_ropes.then_some(&self.strings);
            let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, young_strings };
            roots(&mut tracer);
            if let Some(h) = host.as_deref_mut() {
                h.mark_host_roots(&mut tracer);
            }
        }
        let mut scratch = self.take_scratch();
        let reborrow = match &mut host {
            Some(h) => Some(&mut **h as &mut dyn HostTraceHook),
            None => None,
        };
        self.drain_marks(&mut scratch, template_cache, ephemerons, reborrow, true);
        self.finish_weak(&mut scratch, true);
        self.put_scratch(scratch);
        let freed = self.sweep_young(host, mega_cache);
        self.allocated_bytes = self.allocated_bytes.saturating_sub(freed);
        let gen = &mut self.marks.gen;
        gen.minor_runs += 1;
        if freed.saturating_mul(2) < allocated {
            gen.backoff = (gen.backoff * 2).clamp(1, MAX_BACKOFF);
            gen.skip_majors = gen.backoff;
        } else {
            gen.backoff /= 2;
        }
        self.end_collection(false);
    }

    pub(crate) fn remember_function(&mut self, id: FuncId) {
        if self.objects.tracking() { self.marks.gen.funcs.insert(id); }
    }

    pub fn remembered_words(&self) -> usize {
        self.objects.dirty.touched.len() + self.arrays.dirty.touched.len() + self.closures.dirty.touched.len()
            + self.marks.gen.dirty_upvalues.len() + self.marks.gen.dirty_accessors.len()
            + self.marks.gen.dirty_ics.len() + self.marks.gen.dirty_jit.len()
            + self.marks.gen.dirty_shared_rows.len() + self.marks.gen.funcs.len()
    }

    fn remember(&mut self, host: &mut Option<&mut dyn HostTraceHook>) {
        let marks = &mut self.marks;
        let worklist = &mut self.worklist;
        self.objects.for_each_old(&marks.objects, |i| worklist.push(GcMarkItem::Obj(ObjId(i as u32))));
        if let Some(h) = host.as_deref_mut() {
            marks.gen.wrappers.remember(h, &marks.objects, worklist, |id| self.objects.dirty.contains(id));
        }
        for &func in &marks.gen.funcs {
            marks.funcs.set_grow(func.0 as usize);
            worklist.push(GcMarkItem::Func(func));
        }
        // Children of written old cells that are not objects. Each list is
        // taken out of `marks` while a tracer borrows it.
        let old_arrays = std::mem::take(&mut marks.gen.old_arrays);
        let old_closures = std::mem::take(&mut marks.gen.old_closures);
        let dirty_upvalues = std::mem::take(&mut marks.gen.dirty_upvalues);
        let dirty_accessors = std::mem::take(&mut marks.gen.dirty_accessors);
        {
            let mut tracer = GcTracer { worklist, marks, young_strings: self.has_ropes.then_some(&self.strings) };
            self.arrays.for_each_old(&old_arrays, |i| {
                for &v in self.arrays.get_live(i as u32).trace_elements() {
                    tracer.mark_value(v);
                }
            });
            self.closures.for_each_old(&old_closures, |i| {
                let data = self.closures.get_live(i as u32);
                if let Some(f) = data.field_init() { tracer.mark_obj(f); }
                tracer.trace_captures(data, &self.upvalues);
            });
            for &i in &dirty_upvalues {
                if tracer.marks.upvalues.get(i) {
                    tracer.trace_cell(self.upvalues[i]);
                }
            }
            for &i in &dirty_accessors {
                if tracer.marks.accessors.get(i) {
                    if let Some(pair) = self.accessors[i] {
                        if let Some(g) = pair.get { tracer.mark_obj(g); }
                        if let Some(s) = pair.set { tracer.mark_obj(s); }
                    }
                }
            }
        }
        let gen = &mut self.marks.gen;
        gen.old_arrays = old_arrays;
        gen.old_closures = old_closures;
        gen.dirty_upvalues = dirty_upvalues;
        gen.dirty_accessors = dirty_accessors;
    }

    /// Frees the young cells the minor mark left unmarked: objects, strings,
    /// bigints, upvalues and accessors. Old cells are all marked. Weak IC
    /// entries naming a dead object go first; shapes all stay. Returns the
    /// bytes the dead cells were charged.
    fn sweep_young(&mut self, host: Option<&mut dyn HostTraceHook>, mega_cache: &mut MegaCache) -> usize {
        self.sweep_young_jit();
        let live = |id: ObjId| self.marks.objects.get(id.0 as usize);
        for &(func, ic) in &self.marks.gen.dirty_ics {
            self.ic_tables[func.0 as usize][ic as usize].sweep(&|_| true, &live);
        }
        mega_cache.sweep(&|_| true, &live, &|_| true);
        self.ctor_cache.sweep(&|_| true, &live);
        let mut freed = 0;
        let mut finalize = Vec::new();
        let mut prune_views = FastHashSet::default();
        self.alloc_objects.sweep_pages(&self.marks.objects, &mut self.objects.slots, |id, obj| {
            let side = SideArenas { arrays: &self.arrays, closures: &self.closures };
            freed += crate::gc_sweep::dead_obj_bytes(obj, side);
            match obj.kind {
                ObjectKind::Array(a) => { self.arrays.remove(a.0); }
                ObjectKind::Closure { .. } => {
                    if let Some(extra) = obj.kind.closure_side() { self.closures.remove(extra.0); }
                }
                ObjectKind::ArrayBuffer(_) => {
                    self.resizable.remove(&id);
                    self.shared.remove(&id);
                    self.immutable.remove(&id);
                    self.detach_keys.remove(&id);
                }
                ObjectKind::DataView { buffer, .. } | ObjectKind::TypedArray { buffer, .. }
                    if self.resizable.contains_key(&buffer.0) => { prune_views.insert(buffer.0); }
                ref kind => {
                    if let Some(parts) = kind.host_parts() { finalize.push(parts); }
                }
            }
        });
        for id in prune_views {
            if let Some(state) = self.resizable.get_mut(&id) {
                state.views.retain(|v| self.marks.objects.get(v.view as usize));
            }
        }
        self.buffer_flags = u8::from(!self.shared.is_empty()) * crate::gc::HAS_SHARED
            | u8::from(!self.resizable.is_empty()) * crate::gc::HAS_RESIZABLE
            | u8::from(!self.immutable.is_empty()) * crate::gc::HAS_IMMUTABLE;
        self.alloc_strings.sweep_pages(&self.marks.strings, &mut self.strings, |id, s| {
            freed += STRING_BYTES + s.text_bytes();
            if let JsString::Rope { rope_idx, .. } = s { self.ropes.remove(*rope_idx); }
            self.ill_formed.remove(&id);
        });
        self.alloc_bigints.sweep_nursery(&self.marks.bigints, |id| {
            let b = self.bigints[id as usize].take().expect("allocated bigint");
            freed += BIGINT_BYTES + b.byte_size();
            self.free_bigints.push(id);
        });
        self.alloc_upvalues.sweep_nursery(&self.marks.upvalues, |id| {
            self.upvalues[id as usize] = None;
            self.free_upvalues.push(id);
            freed += UPVALUE_BYTES;
        });
        self.alloc_accessors.sweep_nursery(&self.marks.accessors, |id| {
            self.accessors[id as usize] = None;
            self.free_accessors.push(id);
            freed += ACCESSOR_BYTES;
        });
        if let Some(h) = host {
            for (class, data) in finalize { h.finalize_host_object(class, data); }
        }
        freed
    }

    /// The end of every collection: the marks are now the old generation,
    /// so the write barrier starts over; the pacing sets the next one.
    pub(crate) fn end_collection(&mut self, major: bool) {
        self.gc_runs += 1;
        self.gc_needed = false;
        self.live_after_gc = self.allocated_bytes;
        let gen = &mut self.marks.gen;
        gen.boundary_due.set(false);
        gen.dirty_upvalues.clear();
        gen.dirty_accessors.clear();
        gen.funcs.clear();
        gen.dirty_ics.clear();
        gen.dirty_jit.clear();
        gen.dirty_shared_rows.clear();
        gen.wrappers.finish(major, &self.marks.objects);
        gen.last_minor = !major;
        if major {
            gen.old_valid = true;
            gen.skip_majors = gen.skip_majors.saturating_sub(1);
        }
        self.pace_next();
        // The barrier starts over for the next collection.
        let gen = &self.marks.gen;
        let track = gen.stress || gen.minors_on();
        for alloc in [&mut self.alloc_objects, &mut self.alloc_strings, &mut self.alloc_bigints,
            &mut self.alloc_upvalues, &mut self.alloc_accessors] {
            if track { alloc.nursery.get_or_insert_default().clear(); }
            else { alloc.nursery = None; }
        }
        self.objects.track_writes(track, major);
        self.arrays.track_writes(track, major);
        self.closures.track_writes(track, major);
    }
}

#[cfg(test)]
mod tests {
    use crate::{JsRuntime, JsValue};

    #[test]
    fn nursery_uses_major_headroom_without_moving_the_heap_limit() {
        let mib = 1024 * 1024;
        let mut heap = super::GcHeap::new();
        heap.marks.gen.old_valid = true;
        for (live, batch) in [(16, 8), (64, 8), (96, 12), (128, 16), (512, 16)] {
            heap.live_after_gc = live * mib;
            heap.pace_next();
            assert_eq!(heap.next_gc_threshold, (live + batch) * mib);
        }
        heap.note_gc_cap(515 * mib);
        heap.pace_next();
        assert_eq!(heap.next_gc_threshold, 515 * mib);
        heap.allocated_bytes = 514 * mib;
        assert!(heap.major_due_after_minor());
    }

    #[test]
    fn nursery_words_reclaim_each_slot_once_across_page_and_reservation_reuse() {
        use super::{BitSet, PagedArena};
        use crate::paged_arena::PAGE_SIZE;
        let mut arena = PagedArena::new();
        let mut alloc = BitSet::default();
        let mut marks = BitSet::default();
        alloc.nursery = Some(Vec::new());
        for i in 0..PAGE_SIZE + 64 {
            assert_eq!(arena.insert(i) as usize, i);
            alloc.set_grow(i);
        }
        assert_eq!(alloc.nursery.as_ref().unwrap().len(), PAGE_SIZE / 64 + 1);
        for id in [2, 65] {
            assert_eq!(arena.remove(id), Some(id as usize));
            alloc.unset(id as usize);
        }
        assert_eq!(arena.insert(2), 2);
        alloc.set_grow(2);
        marks.grow(arena.slot_bound());
        for i in [3, 64, PAGE_SIZE - 1] { marks.set(i); }
        let mut seen = vec![false; PAGE_SIZE + 64];
        alloc.sweep_pages(&marks, &mut arena, |id, &item| {
            assert_eq!(item, id as usize);
            assert!(!std::mem::replace(&mut seen[item], true));
        });
        for (i, &freed) in seen.iter().enumerate() {
            assert_eq!(freed, !marks.get(i) && i != 65);
            assert_eq!(alloc.get(i), marks.get(i));
        }
        arena.check("nursery", false, |i| marks.get(i));
        assert_eq!(arena.insert(0), 0);
        alloc.set_grow(0);
        alloc.sweep_pages(&marks, &mut arena, |id, _| assert_eq!(id, 0));
        arena.check("reused", false, |i| marks.get(i));
    }

    #[test]
    fn array_pair_remembers_only_a_valid_destination() {
        use crate::paged_arena::{PAGE_SIZE, PAGE_WORDS};
        let mut arrays = super::RememberedArena::<super::ArrayStorage>::default();
        let next = PAGE_SIZE as u32;
        for id in 0..=next {
            let mut data = crate::object_data::ArrayData::default();
            if id < 2 || id == next {
                data.elements.push(JsValue::from_i32(id as i32));
                data.len = 1;
            }
            assert_eq!(arrays.insert(super::ArrayStorage::Owned(data)), id);
        }
        arrays.remove(2).unwrap();
        arrays.track_writes(true, true);
        for (dst, src) in [(0, 0), (2, 0), (1, 2), (0, next + 1), (next + 1, 0),
            (u32::MAX, 1), (next, u32::MAX)] {
            assert!(arrays.array_pair(dst, src).is_none());
        }
        assert!(arrays.dirty.touched.is_empty());

        let (dst, src) = arrays.array_pair(1, 0).unwrap();
        assert!(dst.overwrite(0, src.elements[0]));
        assert!(!dst.has_gc_refs);
        assert_eq!(arrays.dirty.touched, [0]);
        assert_eq!(arrays.dirty.words[0], 2);

        arrays.track_writes(true, false);
        let (dst, src) = arrays.array_pair(next, 1).unwrap();
        assert_eq!(src.elements[0], JsValue::from_i32(0));
        assert!(dst.overwrite(0, JsValue::from_obj(super::ObjId(1))));
        assert!(dst.has_gc_refs);
        assert!(!src.has_gc_refs);
        assert_eq!(arrays.dirty.touched, [PAGE_WORDS as u32]);
        assert_eq!(arrays.dirty.words[PAGE_WORDS], 1);
        assert_eq!(arrays.dirty.words[0], 0);
    }

    #[test]
    fn shared_array_pair_keeps_its_borrowed_input_during_writes() {
        let shared = super::ArrayStorage::Shared(std::rc::Rc::new(crate::object_data::ArrayData {
            elements: vec![JsValue::ZERO], len: 1, length_writable: true, has_gc_refs: false,
        }));
        let mut arrays = super::RememberedArena::default();
        let write = arrays.insert(shared.clone());
        let read = arrays.insert(shared);
        arrays.track_writes(true, true);
        let (dst, src) = arrays.array_pair(write, read).unwrap();
        let input = &src.elements[..];
        assert!(dst.overwrite(0, JsValue::from_obj(super::ObjId(1))));
        assert_eq!(input, [JsValue::ZERO]);
        assert!(dst.has_gc_refs && !src.has_gc_refs);
        assert_eq!(arrays.dirty.words[0], 1 << write);
    }

    #[test]
    fn new_pages_join_the_write_barrier_on_promotion() {
        let mut rt = JsRuntime::new();
        let root = rt.vm.new_array(Vec::new());
        rt.set_global("root", JsValue::from_obj(root));
        rt.vm.heap.stress_minor_gc(true);
        rt.collect_garbage(None);
        let bound = rt.vm.heap.objects.slot_bound();
        for _ in 0..crate::paged_arena::PAGE_SIZE {
            rt.vm.new_array(Vec::new());
        }
        let row = rt.vm.new_array(Vec::new());
        let holder = rt.vm.new_object();
        assert!(row.0 as usize >= bound);
        assert!(rt.vm.array_push_dense(root, JsValue::from_obj(row)));
        assert!(rt.vm.array_push_dense(root, JsValue::from_obj(holder)));
        for n in 1..=3 {
            let child = rt.vm.new_object();
            assert!(rt.vm.array_push_dense(row, JsValue::from_obj(child)));
            let prototype = rt.vm.new_object();
            rt.vm.set_object_proto(holder, Some(prototype));
            rt.collect_garbage(None);
            assert_eq!(rt.vm.heap.minor_gc_runs(), n);
            assert_eq!(rt.vm.heap.remembered_words(), 0);
            assert!(rt.vm.heap.is_live_obj(child));
            assert!(rt.vm.heap.is_live_obj(prototype));
        }
    }

    /// Runs `src` with a minor collection at nearly every safepoint, and
    /// returns the result as a string with the minor collection count.
    fn run_stressed(src: &str) -> (String, u64) {
        let mut rt = JsRuntime::new();
        rt.vm.heap.stress_minor_gc(true);
        let v = rt.eval(src, "gen.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
        let s = rt.to_rust_string(v).unwrap();
        rt.vm.heap.stress_minor_gc(false);
        (s, rt.vm.heap.minor_gc_runs())
    }

    #[test]
    fn young_survivors_reached_only_through_old_cells() {
        let (out, minors) = run_stressed(r#"
            var old = { inline: null, a: 1, b: 2, c: 3, d: 4, e: 5, over: null };
            var arr = [0, 0, 0];
            var map = new Map();
            var weak = new WeakMap();
            var key = {};
            function counter() { var n = 0; return { inc() { n = { v: (n && n.v || 0) + 1 }; return n.v; }, get() { return n.v; } }; }
            var c = counter();
            var acc = {};
            for (let i = 0; i < 3000; i++) {
                old.inline = { i, s: "s" + i };
                old.over = [i, "t" + i];
                arr[i % 3] = { i };
                map.set(i % 7, { i });
                weak.set(key, { i });
                c.inc();
                Object.defineProperty(acc, "x", { get: function () { return i; }, configurable: true });
                let junk = []; for (let j = 0; j < 20; j++) junk.push({ j });
            }
            [old.inline.i, old.inline.s, old.over[1], arr[0].i + arr[1].i + arr[2].i,
             map.get(3).i, weak.get(key).i, c.get(), acc.x].join()
        "#);
        assert_eq!(out, "2999,s2999,t2999,8994,2999,2999,3000,2999");
        assert!(minors > 100, "minor collections ran: {minors}");
    }

    #[test]
    fn minor_collections_clear_dead_weak_targets_and_keep_live_ones() {
        let (out, minors) = run_stressed(r#"
            var keep = {};
            var w = new WeakMap(); var ws = new WeakSet();
            var refs = [];
            w.set(keep, "kept"); ws.add(keep);
            for (let i = 0; i < 2000; i++) {
                let k = { i };
                w.set(k, { v: i });
                ws.add(k);
                if (i % 500 == 0) refs.push(new WeakRef({ i }));
            }
            let live = new WeakRef(keep);
            for (let i = 0; i < 2000; i++) { let junk = { i }; }
            [w.get(keep), ws.has(keep), live.deref() === keep, typeof refs[0]].join()
        "#);
        assert_eq!(out, "kept,true,true,object");
        assert!(minors > 50, "minor collections ran: {minors}");
    }
}
