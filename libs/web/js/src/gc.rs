//! The arena heap and its precise mark-and-sweep collector.
//!
//! Allocation never collects: it only counts bytes and raises `gc_needed`.
//! The VM collects at its safepoints, where every live value is reachable
//! from a root it can name.

use crate::atom::{Atom, AtomTable};
use crate::bigint::JsBigInt;
use crate::bytecode::{ConstEntry, FunctionBytecode};
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::ic::{IcSite, MegaCache};
use crate::js_string::{JsString, RopeNode};
use crate::object::{HostClassId, JsObject, ObjectKind};
use crate::object_data::{ArrayData, ClosureData, ClosureId, SideArenas, ARRAY_DATA_BYTES, CLOSURE_DATA_BYTES};
use crate::paged_arena::PagedArena;
use crate::shape::ShapeTable;
use crate::value::{AccessorId, BigIntId, FuncId, JsValue, ObjId, ShapeId, StrId, UpvalueId};
use std::rc::Rc;

/// Out-of-line getter/setter pair stored in `GcHeap::accessors` so property
/// slots stay 8 bytes (`JsValue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessorPair {
    pub get: Option<ObjId>,
    pub set: Option<ObjId>,
}

/// A captured variable: still in its stack slot, or moved out of it.
#[derive(Clone, Copy, Debug)]
pub enum Upvalue {
    Open(usize),
    Closed(JsValue),
}

#[derive(Clone, Default)]
pub(crate) struct BitSet {
    pub(crate) words: Vec<u64>,
}

impl BitSet {
    pub(crate) fn reset(&mut self, bits: usize) {
        self.words.clear();
        self.words.resize(bits.div_ceil(64), 0);
    }

    /// Sets bit `i`, growing `words` if needed.
    #[inline]
    pub(crate) fn set_grow(&mut self, i: usize) {
        let w = i / 64;
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        self.words[w] |= 1u64 << (i % 64);
    }

    /// Sets bit `i`; true when it was clear.
    #[inline]
    pub(crate) fn set(&mut self, i: usize) -> bool {
        let (w, b) = (i / 64, 1u64 << (i % 64));
        match self.words.get_mut(w) {
            Some(word) if *word & b == 0 => {
                *word |= b;
                true
            }
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn get(&self, i: usize) -> bool {
        self.words.get(i / 64).is_some_and(|w| w & (1u64 << (i % 64)) != 0)
    }
}

#[derive(Default)]
pub(crate) struct Marks {
    pub(crate) atoms: BitSet,
    pub(crate) objects: BitSet,
    pub(crate) strings: BitSet,
    pub(crate) bigints: BitSet,
    pub(crate) upvalues: BitSet,
    pub(crate) funcs: BitSet,
    pub(crate) shapes: BitSet,
    pub(crate) accessors: BitSet,
}

#[derive(Default)]
pub(crate) struct GcScratch {
    pub(crate) iter_targets: FastHashSet<ObjId>,
    pub(crate) weak_maps: Vec<ObjId>,
    pub(crate) weak_sets: Vec<ObjId>,
    pub(crate) weak_cells: Vec<ObjId>,
    pub(crate) compact_maps: Vec<ObjId>,
    pub(crate) ephemeron_waiters: FastHashMap<u32, Vec<JsValue>>,
    pub(crate) regex_programs: FastHashSet<usize>,
}

#[derive(Clone, Copy)]
pub enum GcMarkItem {
    Obj(ObjId),
    Str(StrId),
    Upvalue(UpvalueId),
    Func(FuncId),
}

/// Handed to root providers and host hooks during the mark phase.
pub struct GcTracer<'a> {
    worklist: &'a mut Vec<GcMarkItem>,
    marks: &'a mut Marks,
    has_ropes: bool,
}

impl GcTracer<'_> {
    #[inline]
    pub fn mark_value(&mut self, v: JsValue) {
        if !v.needs_gc_mark() {
            return;
        }
        if let Some(id) = v.as_obj() {
            self.mark_obj(id);
        } else if let Some(id) = v.as_str_id() {
            self.mark_str(id);
        } else if let Some(id) = v.as_sym() {
            self.mark_atom(Atom(id.0));
        } else if let Some(atom) = v.as_private_key() {
            self.mark_atom(atom);
        } else if let Some(id) = v.as_bigint() {
            self.mark_bigint(id);
        }
    }

    #[inline]
    pub(crate) fn mark_accessor(&mut self, id: AccessorId) -> bool {
        self.marks.accessors.set(id.0 as usize)
    }

    /// A BigInt is a leaf: it has no worklist entry.
    pub fn mark_bigint(&mut self, id: BigIntId) {
        self.marks.bigints.set(id.0 as usize);
    }

    pub fn mark_atom(&mut self, atom: Atom) {
        if atom.as_index().is_none() {
            self.marks.atoms.set(atom.0 as usize);
        }
    }

    pub fn mark_obj(&mut self, id: ObjId) {
        if self.marks.objects.set(id.0 as usize) {
            self.worklist.push(GcMarkItem::Obj(id));
        }
    }

    pub fn mark_str(&mut self, id: StrId) {
        if self.marks.strings.set(id.0 as usize) && self.has_ropes {
            self.worklist.push(GcMarkItem::Str(id));
        }
    }

    pub fn mark_upvalue(&mut self, id: UpvalueId) {
        if self.marks.upvalues.set(id.0 as usize) {
            self.worklist.push(GcMarkItem::Upvalue(id));
        }
    }

    pub fn mark_func(&mut self, id: FuncId) {
        if self.marks.funcs.set(id.0 as usize) {
            self.worklist.push(GcMarkItem::Func(id));
        }
    }

    pub fn mark_shape(&mut self, id: ShapeId) {
        self.marks.shapes.set(id.0 as usize);
    }
}

/// Implemented by the embedder (`makepad-web-runtime`) to unify script and
/// DOM garbage collection without a dependency from this crate on the DOM.
pub trait HostTraceHook {
    /// Marks host-owned roots: the window, the document, live timer and
    /// event callbacks, and every wrapper attached to a live document.
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>);

    /// Called when the collector marks a host object. For a DOM node this
    /// marks the node's whole connected component, so a detached tree lives
    /// exactly as long as any wrapper inside it is reachable.
    fn trace_host_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>);

    /// Called during sweep when a host wrapper is collected.
    fn finalize_host_object(&mut self, class_id: HostClassId, data_id: u64);

    /// Optional access to a static embedder's state from a native callback.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// Optional typed extension lookup for decoupled host subsystems (e.g. WebGL, WebGPU).
    fn host_extension_mut(&mut self, _type_id: core::any::TypeId) -> Option<&mut dyn core::any::Any> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    pub objects: usize,
    pub strings: usize,
    pub bigints: usize,
    pub upvalues: usize,
    pub functions: usize,
    pub shapes: usize,
    pub allocated_bytes: usize,
    /// Of `allocated_bytes`, what the engine's own tables held at the last
    /// collection: live shapes with their lookup maps, and IC tables. They
    /// are caches that outlive the code that filled them.
    pub table_bytes: usize,
    pub gc_runs: u64,
    /// Memory of the resident pages of the object, string and rope arenas,
    /// live slots or not: what those arenas hold beyond `allocated_bytes`'
    /// count of their occupied slots.
    pub paged_bytes: usize,
}

use crate::gc_pacing::MIN_GC_THRESHOLD;
/// Room for a subsequent entry to clear globals when a script stops near the limit.
const MAX_LIMIT_HEADROOM: usize = 64 * 1024;
/// What one arena slot really costs, so `allocated_bytes` tracks memory.
pub(crate) const OBJECT_BYTES: usize = std::mem::size_of::<Option<JsObject>>();
pub(crate) const STRING_BYTES: usize = std::mem::size_of::<Option<JsString>>();
pub(crate) const ROPE_NODE_BYTES: usize = std::mem::size_of::<Option<RopeNode>>();
pub(crate) const BIGINT_BYTES: usize = std::mem::size_of::<Option<JsBigInt>>();
pub(crate) const UPVALUE_BYTES: usize = std::mem::size_of::<Option<Upvalue>>();
pub(crate) const ACCESSOR_BYTES: usize = std::mem::size_of::<Option<AccessorPair>>();

pub const HAS_SHARED: u8 = 1;
pub const HAS_RESIZABLE: u8 = 2;
pub const HAS_IMMUTABLE: u8 = 4;

pub struct GcHeap {
    /// Buffer side tables with live entries. Sweeping the last entry clears its bit.
    pub buffer_flags: u8,
    /// Zero for periodic polling, u32::MAX to service the next bytecode safepoint.
    pub(crate) safepoint_threshold: Rc<std::cell::Cell<u32>>,
    pub(crate) objects: PagedArena<JsObject>,
    pub(crate) alloc_objects: BitSet,
    pub(crate) strings: PagedArena<JsString>,
    pub(crate) alloc_strings: BitSet,
    /// One node per live `JsString::Rope`, freed when its string dies or
    /// is found flattened by a sweep.
    pub(crate) ropes: PagedArena<RopeNode>,
    pub(crate) has_ropes: bool,
    /// Array objects' indexed storage, by `ArrayId` (`object_data.rs`).
    pub(crate) arrays: PagedArena<ArrayData>,
    /// What closures captured, by `ClosureId` (`object_data.rs`).
    pub(crate) closures: PagedArena<ClosureData>,
    pub(crate) bigints: Vec<Option<JsBigInt>>,
    pub(crate) free_bigints: Vec<u32>,
    pub(crate) alloc_bigints: BitSet,
    pub(crate) upvalues: Vec<Option<Upvalue>>,
    pub(crate) free_upvalues: Vec<u32>,
    pub(crate) alloc_upvalues: BitSet,
    /// Retained executable code, layouts and JIT table capacities, separate from GC-traced bytes.
    pub(crate) jit_bytes: usize,
    pub(crate) jit_slots: Vec<crate::jit::JitFuncSlot>,
    pub(crate) jit_ic_caches: Vec<Vec<crate::jit::JitMonoIc>>,
    /// Sum of the retained capacities of the inner monomorphic IC rows, in bytes.
    pub(crate) jit_ic_row_bytes: usize,
    pub(crate) jit_mappings: crate::jit::JitMappingTable,
    pub(crate) funcs: Vec<Option<Rc<FunctionBytecode>>>,
    pub(crate) free_funcs: Vec<u32>,
    pub(crate) alloc_funcs: BitSet,
    pub(crate) ic_tables: Vec<Vec<IcSite>>,
    pub(crate) accessors: Vec<Option<AccessorPair>>,
    pub(crate) free_accessors: Vec<u32>,
    pub(crate) alloc_accessors: BitSet,
    pub shapes: ShapeTable,
    pub(crate) marks: Marks,
    pub(crate) worklist: Vec<GcMarkItem>,
    pub(crate) scratch: GcScratch,
    pub allocated_bytes: usize,
    /// Shape table and IC table bytes counted by the last sweep.
    pub(crate) table_bytes: usize,
    pub next_gc_threshold: usize,
    pub gc_needed: bool,
    pub gc_runs: u64,
    /// `allocated_bytes` right after the last collection (`gc_pacing.rs`).
    pub(crate) live_after_gc: usize,
    /// Inner functions are compiled on their first call (`lazy.rs`); off,
    /// every function is compiled with its enclosing code.
    pub lazy_functions: bool,
    /// Stubs compiled on their first call.
    pub(crate) lazy_compiled: u64,
    /// Registries the last collection gave dead cells; the VM queues their
    /// cleanup jobs.
    pub pending_registries: Vec<ObjId>,
    /// The resizable buffers, by object id (`builtins/resizable.rs`).
    pub(crate) resizable: FastHashMap<u32, crate::builtins::resizable::ResizableBuffer>,
    /// The immutable buffers, by object id (`builtins/immutable.rs`).
    pub(crate) immutable: FastHashSet<u32>,
    /// ECMA-262 [[ArrayBufferDetachKey]] for buffers owned by an embedder.
    pub(crate) detach_keys: FastHashMap<u32, u64>,
    /// The shared buffers, by object id (`builtins/shared_buffer.rs`).
    pub(crate) shared: FastHashMap<u32, std::sync::Arc<crate::builtins::shared_buffer::SharedBlock>>,
    /// Exact UTF-16 code units of strings containing unpaired surrogates, by
    /// `StrId` (`wtf16.rs`). Well-formed strings live only in `strings`.
    pub(crate) ill_formed: FastHashMap<u32, Rc<[u16]>>,
}

impl Default for GcHeap {
    fn default() -> Self {
        Self::new()
    }
}

fn arena_insert<T>(slots: &mut Vec<Option<T>>, free: &mut Vec<u32>, alloc: &mut BitSet, item: T) -> u32 {
    let idx = if let Some(i) = free.pop() {
        slots[i as usize] = Some(item);
        i
    } else {
        if slots.len() == slots.capacity() {
            crate::gc_pacing::grow_arena(slots);
        }
        slots.push(Some(item));
        slots.len() as u32 - 1
    };
    alloc.set_grow(idx as usize);
    idx
}

impl GcHeap {
    pub fn new() -> Self {
        GcHeap {
            buffer_flags: 0,
            safepoint_threshold: Default::default(),
            objects: PagedArena::new(),
            alloc_objects: BitSet::default(),
            strings: PagedArena::new(),
            alloc_strings: BitSet::default(),
            ropes: PagedArena::new(),
            has_ropes: false,
            arrays: PagedArena::new(),
            closures: PagedArena::new(),
            bigints: Vec::new(),
            free_bigints: Vec::new(),
            alloc_bigints: BitSet::default(),
            upvalues: Vec::new(),
            free_upvalues: Vec::new(),
            alloc_upvalues: BitSet::default(),
            jit_bytes: 0,
            jit_slots: Vec::new(),
            jit_ic_caches: Vec::new(),
            jit_ic_row_bytes: 0,
            jit_mappings: Default::default(),
            funcs: Vec::new(),
            free_funcs: Vec::new(),
            alloc_funcs: BitSet::default(),
            ic_tables: Vec::new(),
            accessors: Vec::new(),
            free_accessors: Vec::new(),
            alloc_accessors: BitSet::default(),
            shapes: ShapeTable::new(),
            marks: Marks::default(),
            worklist: Vec::new(),
            scratch: GcScratch::default(),
            allocated_bytes: 0,
            table_bytes: 0,
            next_gc_threshold: MIN_GC_THRESHOLD,
            gc_needed: false,
            gc_runs: 0,
            live_after_gc: 0,
            lazy_functions: true,
            lazy_compiled: 0,
            pending_registries: Vec::new(),
            resizable: Default::default(),
            immutable: Default::default(),
            detach_keys: Default::default(),
            shared: Default::default(),
            ill_formed: Default::default(),
        }
    }

    #[inline]
    pub(crate) fn has_detach_key(&self, buffer: ObjId) -> bool {
        !self.detach_keys.is_empty() && self.detach_keys.contains_key(&buffer.0)
    }

    #[inline]
    pub(crate) fn detach_key(&self, buffer: ObjId) -> Option<u64> {
        if self.detach_keys.is_empty() { None } else { self.detach_keys.get(&buffer.0).copied() }
    }

    pub(crate) fn total_allocated_bytes(&self) -> usize {
        self.allocated_bytes.saturating_add(self.jit_bytes)
    }

    /// Counts `bytes` of new allocation towards the next collection.
    #[inline]
    pub fn note_alloc(&mut self, bytes: usize) {
        self.allocated_bytes = self.allocated_bytes.saturating_add(bytes);
        if self.allocated_bytes >= self.next_gc_threshold {
            self.gc_needed = true;
            self.safepoint_threshold.set(u32::MAX);
        }
    }

    pub fn update_gc_threshold(&mut self, max_heap_bytes: usize) {
        let cap = max_heap_bytes.saturating_sub(self.jit_bytes).max(self.allocated_bytes.saturating_add(1));
        self.next_gc_threshold = crate::gc_pacing::paced_threshold(self.allocated_bytes).min(cap);
        self.gc_needed = self.allocated_bytes >= self.next_gc_threshold
            || (self.jit_bytes != 0 && self.total_allocated_bytes() > max_heap_bytes);
        if self.gc_needed { self.safepoint_threshold.set(u32::MAX); }
    }

    /// Grants one recovery headroom window after a top-level `BudgetExceeded`
    /// so a subsequent host entry can clear globals or inspect state.
    pub(crate) fn grant_limit_headroom(&mut self, max_heap_bytes: usize) {
        let headroom = (max_heap_bytes / 16).min(MAX_LIMIT_HEADROOM);
        let target = self.allocated_bytes.saturating_add(headroom);
        if target > self.next_gc_threshold {
            self.next_gc_threshold = target;
            self.gc_needed = false;
        }
    }

    pub fn alloc_object(&mut self, obj: JsObject) -> ObjId {
        self.note_alloc(OBJECT_BYTES + obj.kind.box_bytes());
        let idx = self.objects.insert(obj);
        self.alloc_objects.set_grow(idx as usize);
        ObjId(idx)
    }

    pub fn alloc_bigint(&mut self, b: JsBigInt) -> BigIntId {
        self.note_alloc(BIGINT_BYTES + b.byte_size());
        BigIntId(arena_insert(&mut self.bigints, &mut self.free_bigints, &mut self.alloc_bigints, b))
    }

    pub fn alloc_upvalue(&mut self, up: Upvalue) -> UpvalueId {
        self.note_alloc(UPVALUE_BYTES);
        UpvalueId(arena_insert(&mut self.upvalues, &mut self.free_upvalues, &mut self.alloc_upvalues, up))
    }

    pub fn alloc_func(&mut self, f: FunctionBytecode) -> FuncId {
        self.note_alloc(crate::gc_sweep::func_bytes(&f) + regex_constants(&f).map(|re| re.approx_bytes()).sum::<usize>());
        let idx = arena_insert(&mut self.funcs, &mut self.free_funcs, &mut self.alloc_funcs, Rc::new(f));
        // The IC table is made on first entry (`ensure_ic_table`): a closure
        // that never runs costs none.
        if (idx as usize) == self.ic_tables.len() {
            self.ic_tables.push(Vec::new());
        } else {
            self.ic_tables[idx as usize] = Vec::new();
        }
        FuncId(idx)
    }

    /// Makes `func`'s IC table if it has IC sites and none yet. Every frame
    /// push calls this, so the dispatch loop's `ic_site` stays branch-free.
    #[inline]
    pub(crate) fn ensure_ic_table(&mut self, func: FuncId) {
        let i = func.0 as usize;
        if self.ic_tables[i].is_empty() && !self.func(func).ic_atoms.is_empty() {
            self.alloc_ic_table(i);
        }
    }

    #[cold]
    #[inline(never)]
    fn alloc_ic_table(&mut self, i: usize) {
        let len = self.funcs[i].as_ref().expect("live function").ic_atoms.len();
        self.note_alloc(len * std::mem::size_of::<IcSite>());
        self.ic_tables[i] = vec![IcSite::default(); len];
    }

    #[inline(always)]
    pub(crate) fn ic_site(&self, func: FuncId, ic: u16) -> &IcSite {
        &self.ic_tables[func.0 as usize][ic as usize]
    }

    #[inline(always)]
    pub(crate) fn ic_site_mut(&mut self, func: FuncId, ic: u16) -> &mut IcSite {
        &mut self.ic_tables[func.0 as usize][ic as usize]
    }

    pub fn alloc_accessor(&mut self, pair: AccessorPair) -> AccessorId {
        self.note_alloc(ACCESSOR_BYTES);
        AccessorId(arena_insert(&mut self.accessors, &mut self.free_accessors, &mut self.alloc_accessors, pair))
    }

    #[inline]
    pub fn accessor(&self, id: AccessorId) -> AccessorPair {
        self.accessors[id.0 as usize].expect("live accessor")
    }

    #[inline]
    pub fn set_accessor(&mut self, id: AccessorId, pair: AccessorPair) {
        self.accessors[id.0 as usize] = Some(pair);
    }

    #[inline]
    pub fn live_accessors(&self) -> usize {
        self.accessors.len() - self.free_accessors.len()
    }

    #[inline]
    pub fn is_live_obj(&self, id: ObjId) -> bool {
        self.objects.is_live(id.0)
    }

    #[inline]
    pub fn obj(&self, id: ObjId) -> &JsObject {
        self.objects.get(id.0).expect("live object")
    }

    #[inline]
    pub(crate) fn obj_mut(&mut self, id: ObjId) -> &mut JsObject {
        self.objects.get_mut(id.0).expect("live object")
    }

    #[inline]
    pub fn bigint(&self, id: BigIntId) -> &JsBigInt {
        self.bigints[id.0 as usize].as_ref().expect("live bigint")
    }

    #[inline]
    pub fn upvalue(&self, id: UpvalueId) -> Upvalue {
        self.upvalues[id.0 as usize].expect("live upvalue")
    }

    #[inline]
    pub fn set_upvalue(&mut self, id: UpvalueId, up: Upvalue) {
        self.upvalues[id.0 as usize] = Some(up);
    }

    #[inline]
    pub fn func(&self, id: FuncId) -> &Rc<FunctionBytecode> {
        self.funcs[id.0 as usize].as_ref().expect("live function")
    }

    pub fn stats(&self) -> HeapStats {
        HeapStats {
            objects: self.objects.live_count(),
            strings: self.strings.live_count(),
            bigints: self.bigints.len() - self.free_bigints.len(),
            upvalues: self.upvalues.len() - self.free_upvalues.len(),
            functions: self.funcs.len() - self.free_funcs.len(),
            shapes: self.shapes.live_count(),
            allocated_bytes: self.total_allocated_bytes(),
            table_bytes: self.table_bytes,
            gc_runs: self.gc_runs,
            paged_bytes: self.objects.resident_slots() * OBJECT_BYTES
                + self.strings.resident_slots() * STRING_BYTES
                + self.ropes.resident_slots() * ROPE_NODE_BYTES
                + self.arrays.resident_slots() * ARRAY_DATA_BYTES
                + self.closures.resident_slots() * CLOSURE_DATA_BYTES,
        }
    }

    /// One full collection. `roots` marks everything the VM holds; the host
    /// hook adds its own roots and traces its objects.
    ///
    /// Cost: mark is O(live edges), sweep is O(arena slots).
    ///
    /// Marking is atomic on purpose. An incremental mark spread over
    /// safepoints would need a write barrier on every store of a reference
    /// into the heap, and the embedder stores references this collector
    /// cannot see: `HostTraceHook::trace_host_object` reports the DOM's own
    /// Rust structures, which change between turns without passing through
    /// the heap. A remark would have to re-trace every host object, which is
    /// the full mark again. Pauses are kept short instead by pacing
    /// (`gc_pacing.rs`) and by collecting at turn boundaries.
    pub fn collect(
        &mut self,
        atoms: &mut AtomTable,
        template_cache: &mut FastHashMap<(FuncId, u32), ObjId>,
        mega_cache: &mut MegaCache,
        roots: &mut dyn FnMut(&mut GcTracer<'_>),
        mut host: Option<&mut dyn HostTraceHook>,
    ) {
        self.marks.atoms.reset(atoms.slot_count());
        self.marks.objects.reset(self.objects.slot_bound());
        self.marks.strings.reset(self.strings.slot_bound());
        self.marks.bigints.reset(self.bigints.len());
        self.marks.upvalues.reset(self.upvalues.len());
        self.marks.funcs.reset(self.funcs.len());
        self.marks.shapes.reset(self.shapes.slot_count());
        self.marks.accessors.reset(self.accessors.len());
        self.worklist.clear();
        self.marks.shapes.set(ShapeTable::ROOT.0 as usize);

        let has_ropes = self.has_ropes;
        {
            let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, has_ropes };
            roots(&mut tracer);
            if let Some(h) = host.as_deref_mut() {
                h.mark_host_roots(&mut tracer);
            }
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.iter_targets.clear();
        scratch.weak_maps.clear();
        scratch.weak_sets.clear();
        scratch.weak_cells.clear();
        scratch.compact_maps.clear();
        scratch.ephemeron_waiters.clear();
        scratch.regex_programs.clear();
        let mut live_marked_bytes = 0usize;
        let mut scanned_weak_maps = 0usize;
        let mut scanned_weak_sets = 0usize;
        loop {
            while let Some(item) = self.worklist.pop() {
                let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, has_ropes };
                match item {
                    GcMarkItem::Obj(id) => {
                        if !scratch.ephemeron_waiters.is_empty() {
                            if let Some(vals) = scratch.ephemeron_waiters.remove(&id.0) {
                                for v in vals { tracer.mark_value(v); }
                            }
                        }
                        let Some(obj) = self.objects.get(id.0) else { continue };
                        let side = SideArenas { arrays: &self.arrays, closures: &self.closures };
                        live_marked_bytes += crate::gc_sweep::account_marked_obj(id, obj, side, &mut scratch);
                        trace_object(obj, &self.shapes, &self.accessors, side, &mut tracer);
                        if let Some((class_id, data_id)) = obj.kind.host_parts() {
                            if let Some(h) = host.as_deref_mut() {
                                h.trace_host_object(class_id, data_id, &mut tracer);
                            }
                        }
                    }
                    GcMarkItem::Str(id) => {
                        if let Some(s) = self.strings.get(id.0) {
                            if let Some((l, r)) = s.unflattened_rope(&self.ropes) {
                                tracer.mark_str(l);
                                tracer.mark_str(r);
                            }
                        }
                    }
                    GcMarkItem::Upvalue(id) => {
                        if let Some(Upvalue::Closed(v)) = self.upvalues[id.0 as usize] {
                            tracer.mark_value(v);
                        }
                    }
                    GcMarkItem::Func(id) => {
                        let Some(f) = self.funcs[id.0 as usize].as_ref() else { continue };
                        live_marked_bytes += crate::gc_sweep::func_bytes(f)
                            + regex_constants(f)
                                .map(|re| {
                                    if scratch.regex_programs.insert(Rc::as_ptr(re) as usize) {
                                        re.approx_bytes()
                                    } else {
                                        0
                                    }
                                })
                                .sum::<usize>();
                        for &atom in &f.gc_atoms {
                            tracer.marks.atoms.set(atom.0 as usize);
                        }
                        for (cooked, raw) in f.template_sites() {
                            for &s in cooked.iter().flatten().chain(raw) { tracer.mark_str(s); }
                        }
                        tracer.mark_str(f.source_name);
                        tracer.mark_str(f.name_str);
                        if let Some(source) = f.source() { tracer.mark_str(source.text); }
                        if let Some(text) = f.callee_src() { tracer.mark_str(text); }
                        for c in &f.consts {
                            match c {
                                ConstEntry::Str(s) => tracer.mark_str(*s),
                                ConstEntry::BigInt(b) => tracer.mark_bigint(*b),
                                _ => {}
                            }
                        }
                        for child in &f.children {
                            tracer.mark_func(*child);
                        }
                    }
                }
            }
            for &id in &scratch.weak_maps[scanned_weak_maps..] {
                let Some(obj) = self.objects.get(id.0) else { continue };
                let ObjectKind::WeakMap(entries) = &obj.kind else { unreachable!() };
                let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, has_ropes };
                for (&key, &value) in entries.iter() {
                    match key.as_obj() {
                        Some(k) => {
                            if tracer.marks.objects.get(k.0 as usize) {
                                tracer.mark_value(value);
                            } else {
                                scratch.ephemeron_waiters.entry(k.0).or_default().push(value);
                            }
                        }
                        // A symbol key is held strongly while its map lives.
                        None => { tracer.mark_value(key); tracer.mark_value(value); }
                    }
                }
            }
            scanned_weak_maps = scratch.weak_maps.len();
            for &id in &scratch.weak_sets[scanned_weak_sets..] {
                let Some(obj) = self.objects.get(id.0) else { continue };
                let ObjectKind::WeakSet(entries) = &obj.kind else { unreachable!() };
                let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, has_ropes };
                for key in entries.iter().filter(|key| !key.is_object()) { tracer.mark_value(*key); }
            }
            scanned_weak_sets = scratch.weak_sets.len();
            let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, has_ropes };
            for (&(func,_), &obj) in template_cache.iter() {
                if tracer.marks.funcs.get(func.0 as usize) { tracer.mark_obj(obj); }
            }
            if self.worklist.is_empty() { break; }
        }
        template_cache.retain(|(func,_),_| self.marks.funcs.get(func.0 as usize));
        // Complete parent chains for any directly-rooted shapes (`mark_shape`)
        // before atom tracing and sweep so no parent slot is ever recycled.
        self.shapes.mark_ancestors(&mut self.marks.shapes);
        // Marking is over. A symbol that is a key of a live shape is live, and
        // so is one every realm starts with.
        let marks = &mut self.marks;
        self.shapes.for_each_live_atom(|i| marks.shapes.get(i), |a| {
            if a.as_index().is_none() { marks.atoms.set(a.0 as usize); }
        });
        let marks = &self.marks;
        let live = |v: JsValue| match (v.as_obj(), v.as_sym()) {
            (Some(o), _) => marks.objects.get(o.0 as usize),
            (_, Some(s)) => AtomTable::is_predefined(Atom(s.0)) || marks.atoms.get(s.0 as usize),
            _ => true,
        };
        // Compact eligible Map/Set objects and account their post-compact bytes.
        for &id in &scratch.compact_maps {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            if !scratch.iter_targets.contains(&id) {
                if let ObjectKind::Map(data) | ObjectKind::Set(data) = &mut obj.kind {
                    data.compact();
                }
            }
            live_marked_bytes += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        // Dead targets: a WeakRef forgets its own, a registry moves the held
        // value to its queue. O(weak refs + registry cells).
        for &id in &scratch.weak_cells {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            match &mut obj.kind {
                ObjectKind::WeakRef { target } if !live(*target) => *target = JsValue::UNDEFINED,
                ObjectKind::FinalizationRegistry(registry) => {
                    let crate::object::RegistryData { cells, dead, .. } = &mut **registry;
                    cells.retain_mut(|cell| {
                        if !live(cell.target) {
                            dead.push_back(cell.held);
                            return false;
                        }
                        if !live(cell.token) { cell.token = JsValue::UNDEFINED; }
                        true
                    });
                    if !dead.is_empty() { self.pending_registries.push(id); }
                }
                _ => {}
            }
            live_marked_bytes += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        for &id in &scratch.weak_maps {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            if let ObjectKind::WeakMap(entries) = &mut obj.kind {
                entries.retain(|key, _| key.as_obj().is_none_or(|k| self.marks.objects.get(k.0 as usize)));
            }
            live_marked_bytes += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        for &id in &scratch.weak_sets {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            if let ObjectKind::WeakSet(entries) = &mut obj.kind {
                entries.retain(|key| key.as_obj().is_none_or(|k| self.marks.objects.get(k.0 as usize)));
            }
            live_marked_bytes += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        self.sweep_arenas(host, live_marked_bytes, mega_cache);
        scratch.iter_targets.clear();
        scratch.weak_maps.clear();
        scratch.weak_sets.clear();
        scratch.weak_cells.clear();
        scratch.compact_maps.clear();
        scratch.ephemeron_waiters.clear();
        scratch.regex_programs.clear();
        self.scratch = scratch;
        atoms.sweep(&|i| self.marks.atoms.get(i));
        self.allocated_bytes += atoms.estimated_bytes();
        self.gc_runs += 1;
        self.gc_needed = false;
        self.live_after_gc = self.allocated_bytes;
        self.next_gc_threshold = crate::gc_pacing::paced_threshold(self.allocated_bytes);
    }
}

pub(crate) fn regex_constants(f: &FunctionBytecode) -> impl Iterator<Item = &Rc<crate::regexp::CompiledRegExp>> {
    f.consts.iter().filter_map(|c| match c {
        ConstEntry::RegExp(re) => Some(re),
        _ => None,
    })
}

#[inline]
fn trace_slot(v: JsValue, accessors: &[Option<AccessorPair>], tracer: &mut GcTracer<'_>) {
    if !v.needs_gc_mark() {
        return;
    }
    if let Some(id) = v.as_accessor() {
        if tracer.mark_accessor(id) {
            if let Some(pair) = accessors[id.0 as usize] {
                if let Some(g) = pair.get {
                    tracer.mark_obj(g);
                }
                if let Some(s) = pair.set {
                    tracer.mark_obj(s);
                }
            }
        }
    } else {
        tracer.mark_value(v);
    }
}

fn trace_object(
    obj: &JsObject,
    shapes: &ShapeTable,
    accessors: &[Option<AccessorPair>],
    side: SideArenas<'_>,
    tracer: &mut GcTracer<'_>,
) {
    if let Some(p) = obj.proto() {
        tracer.mark_obj(p);
    }
    // A shared shape keeps its ancestors: transitions are found through them.
    let mut shape = Some(obj.shape());
    while let Some(id) = shape {
        if !tracer.marks.shapes.set(id.0 as usize) {
            break;
        }
        shape = shapes.parent_of(id);
    }
    for &v in &obj.inline_slots {
        trace_slot(v, accessors, tracer);
    }
    if let Some(overflow) = obj.overflow.as_deref() {
        for &v in overflow {
            trace_slot(v, accessors, tracer);
        }
    }
    match &obj.kind {
        ObjectKind::Map(data) | ObjectKind::Set(data) => {
            for &(k, v) in data.entries.iter().flatten() { tracer.mark_value(k); tracer.mark_value(v); }
        }
        &ObjectKind::Proxy { target, handler, .. } => {
            if target != ObjId::NONE { tracer.mark_obj(target); }
            if handler != ObjId::NONE { tracer.mark_obj(handler); }
        }
        ObjectKind::ModuleNamespace(ns) => for &(name, cell) in &ns.exports { tracer.mark_atom(name); tracer.mark_upvalue(cell); },
        ObjectKind::ProxyRevoker(proxy) => tracer.mark_obj(*proxy),
        ObjectKind::Generator(g)=>g.trace(tracer),
        ObjectKind::AsyncContext{promise,frame}=>{tracer.mark_obj(*promise);if let Some(f)=frame{f.trace(tracer);}},
        ObjectKind::AsyncResume{target,..}=>tracer.mark_obj(*target),
        ObjectKind::AsyncFromSync(d) => { tracer.mark_value(d.iterator); tracer.mark_value(d.next); }
        ObjectKind::Promise(data) => data.trace(tracer),
        ObjectKind::PromiseResolver{promise,..} => tracer.mark_obj(*promise),
        ObjectKind::PromiseAllElement(d) => tracer.mark_obj(d.state),
        ObjectKind::PromiseFinallyThunk{on_finally,ctor,..} => {tracer.mark_obj(*on_finally);tracer.mark_obj(*ctor);}
        ObjectKind::PromiseValueThunk{value,..} => tracer.mark_value(*value),
        ObjectKind::TypedArray { buffer,.. } | ObjectKind::DataView {buffer,..} => tracer.mark_obj(*buffer),
        ObjectKind::ArrayBuffer {..} | ObjectKind::RawJson | ObjectKind::WeakMap(_) | ObjectKind::WeakSet(_) | ObjectKind::WeakRef { .. } => {}
        // A registry holds its callback and held values, never a target or a token.
        ObjectKind::FinalizationRegistry(registry) => {
            tracer.mark_value(registry.cleanup);
            for v in registry.cells.iter().map(|cell| &cell.held).chain(&registry.dead) { tracer.mark_value(*v); }
        }
        ObjectKind::IteratorHelper(helper) => helper.trace(tracer),
        ObjectKind::Intl(object) => if let Some(bound) = object.bound { tracer.mark_obj(bound); },
        ObjectKind::NativeAsync(state) => state.trace(tracer),
        ObjectKind::DisposableStack(data) => data.entries.iter().for_each(|entry| entry.trace(tracer)),
        ObjectKind::ArrayIterator(it) => if let Some(obj) = it.target { tracer.mark_obj(obj); },
        &ObjectKind::MapIterator { target, .. } | &ObjectKind::SetIterator { target, .. } => {
            if target != ObjId::NONE { tracer.mark_obj(target); }
        }
        ObjectKind::RegExp(_) => {}
        ObjectKind::RegExpStringIterator(it) => {
            tracer.mark_obj(it.regexp);
            tracer.mark_str(it.string);
        }
        ObjectKind::StringIterator { string, .. } | ObjectKind::ModuleSource(string) => tracer.mark_str(*string),
        ObjectKind::NativeFn { name, .. } => tracer.mark_atom(*name),
        ObjectKind::Arguments(map) => for &cell in map.iter().flatten() { tracer.mark_upvalue(cell); },
        ObjectKind::Date(_) | ObjectKind::Ordinary | ObjectKind::Error | ObjectKind::HtmlDda | ObjectKind::ShadowRealm(_) | ObjectKind::Temporal(_) => {}
        ObjectKind::WrappedFunction { target, .. } => tracer.mark_obj(*target),
        &ObjectKind::Array(a) => side.arrays.get_live(a.0).elements.iter().for_each(|&v| tracer.mark_value(v)),
        &ObjectKind::Closure { func, extra, .. } => {
            tracer.mark_func(func);
            if extra != ClosureId::NONE {
                let data = side.closures.get_live(extra.0);
                if let Some(f) = data.field_init() { tracer.mark_obj(f); }
                for &u in data.upvalues.iter() { tracer.mark_upvalue(u); }
                if let Some(h) = data.home_object() { tracer.mark_obj(h); }
            }
        }
        ObjectKind::BoundFn(b) => {
            tracer.mark_obj(b.target);
            tracer.mark_value(b.bound_this);
            for &v in b.bound_args.iter() { tracer.mark_value(v); }
        }
        ObjectKind::BoxedPrimitive(v) => tracer.mark_value(*v),
        // The embedder traces what a host wrapper reaches (`trace_host_object`).
        ObjectKind::Host { .. } => {}
        ObjectKind::HostWithSlots(h) => h.internal.iter().for_each(|&v| tracer.mark_value(v)),
    }
}
