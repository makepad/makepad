//! The arena heap and its precise mark-and-sweep collector.
//!
//! Allocation never collects: it only counts bytes and raises `gc_needed`.
//! The VM collects at its safepoints, where every live value is reachable
//! from a root it can name. A collection the allocation pacing calls for
//! may be a minor one that skips the old generation (`gc_gen.rs`).

use crate::atom::{Atom, AtomTable};
use crate::bigint::JsBigInt;
use crate::bytecode::FunctionBytecode;
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::ic::{IcSite, MegaCache};
use crate::js_string::{JsString, RopeNode};
use crate::object::{HostClassId, JsObject, ObjectKind};
use crate::object_data::{ArrayStorage, ClosureData, SideArenas, ARRAY_DATA_BYTES, CLOSURE_DATA_BYTES};
use crate::paged_arena::PagedArena;
use crate::shape::ShapeTable;
use crate::value::{AccessorId, BigIntId, FuncId, JsValue, ObjId, ShapeId, StrId, UpvalueId};
use std::rc::Rc;

#[path = "dom_gc.rs"]
mod dom_gc;
#[path = "gc_gen.rs"]
mod gc_gen;
pub(crate) use gc_gen::{GenState, RememberedArena};

/// Out-of-line getter/setter pair stored in `GcHeap::accessors` so property
/// slots stay 8 bytes (`JsValue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessorPair {
    pub get: Option<ObjId>,
    pub set: Option<ObjId>,
}

/// A captured variable, still in its stack slot or moved out of it.
#[repr(u64)]
#[derive(Clone, Copy, Debug)]
pub enum Upvalue {
    Open(usize) = 0,
    Closed(JsValue) = 1,
}


#[derive(Clone, Default)]
pub(crate) struct BitSet {
    pub(crate) words: Vec<u64>,
    /// Only allocation sets log changed words, and only between minor GCs.
    pub(super) nursery: Option<Vec<u32>>,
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
            self.grow_words(w + 1);
        }
        self.words[w] |= 1u64 << (i % 64);
        if let Some(log) = &mut self.nursery {
            if log.last() != Some(&(w as u32)) { log.push(w as u32); }
        }
    }

    /// Out of line, so `set_grow` inlines as a compare and an `or` into
    /// the allocation paths and the mark loop.
    #[cold]
    #[inline(never)]
    fn grow_words(&mut self, words: usize) {
        self.words.resize(words, 0);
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

    /// Covers at least `bits` bits, keeping every bit set.
    pub(crate) fn grow(&mut self, bits: usize) {
        let words = bits.div_ceil(64);
        if self.words.len() < words {
            self.words.resize(words, 0);
        }
    }

    /// Clears bit `i`.
    #[inline]
    pub(crate) fn unset(&mut self, i: usize) {
        if let Some(w) = self.words.get_mut(i / 64) {
            *w &= !(1u64 << (i % 64));
        }
    }
}

#[derive(Default)]
pub(crate) struct Marks {
    pub(crate) atoms: BitSet,
    pub(crate) objects: BitSet,
    /// Explicit references from ShadowRealm, wrapped functions and frames.
    realms: BitSet,
    /// The common case uses a stack of 32-bit handles without item tags.
    pending_objects: Vec<ObjId>,
    pub(crate) strings: BitSet,
    pub(crate) bigints: BitSet,
    pub(crate) upvalues: BitSet,
    pub(crate) funcs: BitSet,
    pub(crate) shapes: BitSet,
    pub(crate) accessors: BitSet,
    /// What the generational collector keeps between collections: the
    /// marks above stay set on the old generation (`gc_gen.rs`).
    pub(crate) gen: GenState,
}

impl Marks {
    /// Whether a weak reference to `v` holds. A `minor` collection frees no
    /// symbol, and the ones every realm starts with stay.
    fn weak_key_live(&self, v: JsValue, minor: bool) -> bool {
        match (v.as_obj(), v.as_sym()) {
            (Some(o), _) => self.objects.get(o.0 as usize),
            (_, Some(s)) => minor || AtomTable::is_predefined(Atom(s.0)) || self.atoms.get(s.0 as usize),
            _ => true,
        }
    }
}

#[derive(Default)]
pub(crate) struct GcScratch {
    pub(crate) literals: crate::object_data::LiteralCache,
    pub(crate) iter_targets: FastHashSet<ObjId>,
    pub(crate) weak_maps: Vec<ObjId>,
    pub(crate) weak_sets: Vec<ObjId>,
    pub(crate) weak_cells: Vec<ObjId>,
    pub(crate) compact_maps: Vec<ObjId>,
    pub(crate) ephemeron_waiters: FastHashMap<u32, Vec<JsValue>>,
    /// The same for the weak map keys that are symbols, by atom.
    symbol_waiters: FastHashMap<u32, Vec<JsValue>>,
    /// The atoms of `symbol_waiters`.
    waiting_atoms: BitSet,
    /// The shapes whose keys are marked already while symbols wait.
    keyed_shapes: BitSet,
    pub(crate) regex_programs: FastHashSet<usize>,
    /// Live ropes the mark found flattened: the sweep makes them flat.
    pub(crate) flat_ropes: Vec<StrId>,
}

impl GcScratch {
    fn clear(&mut self) {
        self.literals = Default::default();
        self.flat_ropes.clear();
        self.iter_targets.clear();
        self.weak_maps.clear();
        self.weak_sets.clear();
        self.weak_cells.clear();
        self.compact_maps.clear();
        self.ephemeron_waiters.clear();
        self.symbol_waiters.clear();
        self.waiting_atoms.words.clear();
        self.keyed_shapes.words.clear();
        self.regex_programs.clear();
    }

    /// Marks the values of weak map entries whose symbol key is live by now:
    /// some live value or function names it, or it is a key of a live shape.
    fn wake_symbol_waiters(&mut self, shapes: &ShapeTable, tracer: &mut GcTracer<'_>) {
        let Marks { shapes: marked, atoms, .. } = &mut *tracer.marks;
        self.keyed_shapes.grow(marked.words.len() * 64);
        shapes.mark_new_keys(marked, &mut self.keyed_shapes, |a| {
            if a.as_index().is_none() { atoms.set(a.0 as usize); }
        });
        for w in 0..self.waiting_atoms.words.len() {
            let mut live = self.waiting_atoms.words[w] & tracer.marks.atoms.words.get(w).copied().unwrap_or(0);
            self.waiting_atoms.words[w] &= !live;
            while live != 0 {
                let atom = (w * 64) as u32 + live.trailing_zeros();
                live &= live - 1;
                // Symbols have no worklist entry. Drain their chains here,
                // including keys in this word or one already scanned.
                let Some(mut pending) = self.symbol_waiters.remove(&atom) else { continue };
                while let Some(v) = pending.pop() {
                    tracer.mark_value(v);
                    let Some(s) = v.as_sym() else { continue };
                    if self.waiting_atoms.get(s.0 as usize) {
                        self.waiting_atoms.unset(s.0 as usize);
                        if let Some(values) = self.symbol_waiters.remove(&s.0) {
                            pending.extend(values);
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum GcMarkItem {
    Obj(ObjId),
    Host(ObjId),
    Str(StrId),
    Upvalue(UpvalueId),
    Func(FuncId),
}

/// Handed to root providers and host hooks during the mark phase.
pub struct GcTracer<'a> {
    worklist: &'a mut Vec<GcMarkItem>,
    marks: &'a mut Marks,
    /// Minor collections follow only young ropes. Full collections
    /// trace all marked strings together after the object graph.
    young_strings: Option<&'a PagedArena<JsString>>,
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

    #[inline]
    pub fn mark_obj(&mut self, id: ObjId) {
        if self.marks.objects.set(id.0 as usize) {
            self.marks.pending_objects.push(id);
        }
    }

    pub(crate) fn obj_marked(&self, id: ObjId) -> bool {
        self.marks.objects.get(id.0 as usize)
    }

    pub(crate) fn mark_realm(&mut self, id: crate::RealmId) {
        self.marks.realms.set_grow(id.0 as usize);
    }

    pub(crate) fn realm_marked(&self, id: crate::RealmId) -> bool {
        self.marks.realms.get(id.0 as usize)
    }

    #[inline]
    pub fn mark_str(&mut self, id: StrId) {
        if self.marks.strings.set(id.0 as usize) {
            if let Some(strings) = self.young_strings {
                if matches!(strings.get(id.0), Some(JsString::Rope { .. })) {
                    self.worklist.push(GcMarkItem::Str(id));
                }
            }
        }
    }

    pub fn mark_upvalue(&mut self, id: UpvalueId) {
        if self.marks.upvalues.set(id.0 as usize) {
            self.worklist.push(GcMarkItem::Upvalue(id));
        }
    }

    /// Open cells are already covered by the stack. A closed cell has
    /// just one edge and following it cannot recurse into another cell.
    #[inline]
    fn trace_cell(&mut self, cell: Option<Upvalue>) {
        if let Some(Upvalue::Closed(v)) = cell { self.mark_value(v); }
    }

    /// With the cell table at hand we can follow each newly reached
    /// capture without a round trip through the worklist.
    #[inline]
    fn trace_captures(&mut self, data: &ClosureData, cells: &[Option<Upvalue>]) {
        if let ClosureData::Deferred { locals, values } = data {
            let (locals, inherited) = values.split_at(*locals as usize);
            for &value in locals { self.mark_value(value); }
            for &id in inherited {
                let i = id.as_int().unwrap() as u32 as usize;
                if self.marks.upvalues.set(i) { self.trace_cell(cells[i]); }
            }
            return;
        }
        self.trace_cells(data.upvalues(), cells);
    }

    #[inline]
    fn trace_cells(&mut self, ids: &[UpvalueId], cells: &[Option<Upvalue>]) {
        for &id in ids {
            let i = id.0 as usize;
            if self.marks.upvalues.set(i) { self.trace_cell(cells[i]); }
        }
    }

    pub fn mark_func(&mut self, id: FuncId) {
        if self.marks.funcs.set(id.0 as usize) {
            self.worklist.push(GcMarkItem::Func(id));
        }
    }

    #[inline]
    pub fn mark_shape(&mut self, id: ShapeId) {
        if let Some(word) = self.marks.shapes.words.get_mut((id.0 >> 6) as usize) {
            *word |= 1u64 << (id.0 & 63);
        }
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

    /// Return true only if all changed external edges since the last
    /// collection have been reported. JS internal slots have their own
    /// barrier. Hosts without a barrier retain conservative tracing.
    fn drain_remembered_wrappers(&mut self, _visit: &mut dyn FnMut(ObjId)) -> bool { false }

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
    pub(crate) objects: RememberedArena<JsObject>,
    pub(crate) alloc_objects: BitSet,
    pub(crate) strings: PagedArena<JsString>,
    pub(crate) alloc_strings: BitSet,
    /// One node per live `JsString::Rope`, freed when its string dies or
    /// is found flattened by a sweep.
    pub(crate) ropes: PagedArena<RopeNode>,
    pub(crate) has_ropes: bool,
    /// Weak results of adjacent string additions, discarded before any id can be reused.
    pub(crate) recent_joins: [Option<(StrId, StrId, StrId)>; 2],
    /// Weak string ids for frequently repeated names supplied by the host.
    pub(crate) recent_names: [Option<StrId>; 32],
    /// Unit offsets of the non-ASCII strings indexed last, discarded likewise.
    pub(crate) unit_indexes: Vec<crate::js_string::UnitIndex>,
    /// False until a read caches text in a rope node. Only a full
    /// collection promotes every surviving cached node to a flat string.
    pub(crate) any_rope_flattened: std::cell::Cell<bool>,
    /// Array objects' indexed storage, by `ArrayId` (`object_data.rs`).
    pub(crate) arrays: RememberedArena<ArrayStorage>,
    /// What closures captured, by `ClosureId` (`object_data.rs`).
    pub(crate) closures: RememberedArena<ClosureData>,
    pub(crate) bigints: Vec<Option<JsBigInt>>,
    pub(crate) free_bigints: Vec<u32>,
    pub(crate) alloc_bigints: BitSet,
    pub(crate) upvalues: Vec<Option<Upvalue>>,
    pub(crate) free_upvalues: Vec<u32>,
    pub(crate) alloc_upvalues: BitSet,
    /// Retained executable code, layouts and JIT table capacities, separate from GC-traced bytes.
    pub(crate) jit_bytes: usize,
    pub(crate) jit_table: Vec<crate::jit::JitDispatchEntry>,
    pub(crate) jit_meta: Vec<crate::jit::JitFuncMeta>,
    pub(crate) jit_epoch: crate::jit::JitEpoch,
    pub(crate) jit_ic_caches: Vec<Vec<crate::jit::JitMonoIc>>,
    /// Sum of the retained capacities of the inner monomorphic IC rows, in bytes.
    pub(crate) jit_ic_row_bytes: usize,
    pub(crate) ctor_cache: crate::vm::ctor_cache::CtorCache,
    /// The rows of megamorphic sites (`jit::JIT_SHARED_ROWS`), once native code has any.
    pub(crate) jit_shared_rows: Vec<crate::jit::JitMonoIc>,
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
    /// The compiled-script cache `Vm::compile_script` consults (`code_cache.rs`).
    pub(crate) code_cache: crate::code_cache::CodeCacheChoice,
    pub(crate) parse_stats: crate::ParseStats,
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
        Self::with_shapes(ShapeTable::new())
    }

    #[inline]
    pub(crate) fn with_shapes(shapes: ShapeTable) -> Self {
        GcHeap {
            buffer_flags: 0,
            safepoint_threshold: Default::default(),
            objects: RememberedArena::default(),
            alloc_objects: BitSet::default(),
            strings: PagedArena::new(),
            alloc_strings: BitSet::default(),
            ropes: PagedArena::new(),
            has_ropes: false,
            recent_joins: [None; 2],
            recent_names: [None; 32],
            unit_indexes: Vec::new(),
            any_rope_flattened: Default::default(),
            arrays: RememberedArena::default(),
            closures: RememberedArena::default(),
            bigints: Vec::new(),
            free_bigints: Vec::new(),
            alloc_bigints: BitSet::default(),
            upvalues: Vec::new(),
            free_upvalues: Vec::new(),
            alloc_upvalues: BitSet::default(),
            jit_bytes: 0,
            jit_table: Vec::new(),
            jit_meta: Vec::new(),
            jit_epoch: Default::default(),
            jit_ic_caches: Vec::new(),
            jit_ic_row_bytes: 0,
            ctor_cache: Default::default(),
            jit_shared_rows: Vec::new(),
            funcs: Vec::new(),
            free_funcs: Vec::new(),
            alloc_funcs: BitSet::default(),
            ic_tables: Vec::new(),
            accessors: Vec::new(),
            free_accessors: Vec::new(),
            alloc_accessors: BitSet::default(),
            shapes,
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
            code_cache: crate::code_cache::CodeCacheChoice::Process,
            parse_stats: crate::ParseStats::default(),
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

    pub(crate) fn note_buffer_kind(&mut self, buffer: ObjId, flag: u8) {
        self.obj_mut(buffer).kind.buffer_mut().expect("ArrayBuffer").specialized = true;
        self.buffer_flags |= flag;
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

    /// Paces the next collection from what the last one left live. Hosts set the budget
    /// every turn: pacing from `allocated_bytes` would move the collection ahead of the
    /// garbage each turn left, so a page that allocates steadily would never collect
    /// before the heap limit.
    pub fn update_gc_threshold(&mut self, max_heap_bytes: usize) {
        let cap = max_heap_bytes.saturating_sub(self.jit_bytes).max(self.live_after_gc.saturating_add(1));
        self.note_gc_cap(cap);
        self.pace_next();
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
        let host = matches!(obj.kind, ObjectKind::Host { .. } | ObjectKind::HostWithSlots(_));
        let idx = self.objects.insert(obj);
        self.alloc_objects.set_grow(idx as usize);
        if host {
            self.marks.gen.wrappers.insert(ObjId(idx));
        }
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
        self.parse_stats.funcs_compiled += u64::from(f.lazy().is_none());
        self.parse_stats.stubs_made += u64::from(f.lazy().is_some());
        self.note_alloc(crate::gc_sweep::func_bytes(&f) + regex_constants(&f).map(|re| re.approx_bytes()).sum::<usize>());
        let idx = arena_insert(&mut self.funcs, &mut self.free_funcs, &mut self.alloc_funcs, Rc::new(f));
        self.remember_function(FuncId(idx));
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
        if self.objects.tracking() { self.marks.gen.dirty_ics.insert((func, ic)); }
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
        if self.objects.tracking() { self.marks.gen.dirty_accessors.insert(id.0 as usize); }
    }

    #[inline]
    pub fn live_accessors(&self) -> usize {
        self.accessors.len() - self.free_accessors.len()
    }

    #[inline]
    pub fn is_live_obj(&self, id: ObjId) -> bool {
        self.objects.is_live(id.0)
    }

    #[inline(always)]
    pub fn obj(&self, id: ObjId) -> &JsObject {
        self.objects.get(id.0).expect("live object")
    }

    #[inline(always)]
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
        // A young cell will be traced through its owner. Only a promoted
        // cell can hide a new edge from the next minor collection.
        let i = id.0 as usize;
        if self.objects.tracking() && self.marks.upvalues.get(i) && matches!(up, Upvalue::Closed(v) if v.needs_gc_mark()) {
            self.marks.gen.dirty_upvalues.insert(i);
        }
    }

    #[inline(always)]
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

    /// One collection. `roots` marks everything the VM holds; the host
    /// hook adds its own roots and traces its objects. When the pacing
    /// called for it (`gc_needed`, or a turn boundary's
    /// `wants_boundary_collection`) and minor collections pay for this heap,
    /// it is a minor collection of the cells made since the last one
    /// (`gc_gen.rs`); any other request is a full one.
    ///
    /// Cost: a full mark is O(live edges) and its sweep O(arena slots); a
    /// minor mark is O(roots + remembered cells + young survivors).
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
        host: Option<&mut dyn HostTraceHook>,
    ) {
        self.collect_with_ephemerons(atoms, template_cache, mega_cache, roots, &mut |_| {}, host);
    }

    /// Conditional VM roots (detached realms) participate in the same fixed
    /// point as weak maps before any object or string can be swept.
    pub(crate) fn collect_with_ephemerons(
        &mut self,
        atoms: &mut AtomTable,
        template_cache: &mut FastHashMap<(FuncId, u32), ObjId>,
        mega_cache: &mut MegaCache,
        roots: &mut dyn FnMut(&mut GcTracer<'_>),
        ephemerons: &mut dyn FnMut(&mut GcTracer<'_>),
        mut host: Option<&mut dyn HostTraceHook>,
    ) {
        self.recent_joins.fill(None);
        self.recent_names.fill(None);
        self.unit_indexes.clear();
        if self.minor_due() {
            let reborrow = match &mut host {
                Some(h) => Some(&mut **h as &mut dyn HostTraceHook),
                None => None,
            };
            self.collect_minor(template_cache, mega_cache, roots, ephemerons, reborrow);
            if !self.major_due_after_minor() {
                return;
            }
        }
        self.collect_major(atoms, template_cache, mega_cache, roots, ephemerons, host);
    }

    fn collect_major(
        &mut self,
        atoms: &mut AtomTable,
        template_cache: &mut FastHashMap<(FuncId, u32), ObjId>,
        mega_cache: &mut MegaCache,
        roots: &mut dyn FnMut(&mut GcTracer<'_>),
        ephemerons: &mut dyn FnMut(&mut GcTracer<'_>),
        mut host: Option<&mut dyn HostTraceHook>,
    ) {
        self.marks.realms.words.clear();
        self.marks.atoms.reset(atoms.slot_count());
        self.marks.objects.reset(self.objects.slot_bound());
        self.marks.strings.reset(self.strings.slot_bound());
        self.marks.bigints.reset(self.bigints.len());
        self.marks.upvalues.reset(self.upvalues.len());
        self.marks.funcs.reset(self.funcs.len());
        self.marks.shapes.reset(self.shapes.slot_count());
        self.marks.accessors.reset(self.accessors.len());
        self.marks.gen.begin_major(self.arrays.slot_bound(), self.closures.slot_bound());
        self.worklist.clear();
        self.marks.pending_objects.clear();
        self.marks.shapes.set(ShapeTable::ROOT.0 as usize);

        {
            let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, young_strings: None };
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
        let mut live_marked_bytes = self.drain_marks(&mut scratch, template_cache, ephemerons, reborrow, false);
        live_marked_bytes += self.trace_strings(&mut scratch);
        template_cache.retain(|(func,_),_| self.marks.funcs.get(func.0 as usize));
        // Complete parent chains once per marked shape before tracing atoms.
        self.shapes.mark_ancestors(&mut self.marks.shapes);
        // Marking is over. A symbol that is a key of a live shape is live, and
        // so is one every realm starts with.
        let marks = &mut self.marks;
        self.shapes.for_each_live_atom(|i| marks.shapes.get(i), |a| {
            if a.as_index().is_none() { marks.atoms.set(a.0 as usize); }
        });
        live_marked_bytes += self.finish_weak(&mut scratch, false);
        self.sweep_arenas(host, live_marked_bytes, mega_cache, &scratch);
        self.put_scratch(scratch);
        atoms.sweep(&|i| self.marks.atoms.get(i));
        self.allocated_bytes += atoms.estimated_bytes();
        self.end_collection(true);
    }

    /// The collector's scratch tables, empty.
    pub(crate) fn take_scratch(&mut self) -> GcScratch {
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        scratch
    }

    /// Gives the scratch tables back, emptied, keeping their capacity.
    pub(crate) fn put_scratch(&mut self, mut scratch: GcScratch) {
        scratch.clear();
        self.scratch = scratch;
    }

    /// Strings only reach other strings. Walk their marks in reverse
    /// allocation order so most rope children are still ahead of the
    /// scan. Slot reuse can put a child behind it, so visit those edges
    /// explicitly. Each newly marked child is visited exactly once.
    fn trace_strings(&mut self, scratch: &mut GcScratch) -> usize {
        let check_flat = self.any_rope_flattened.get();
        let mut flat_bytes = 0;
        let mut pending = Vec::new();
        let marks = &mut self.marks.strings;
        for w in (0..marks.words.len()).rev() {
            let mut bits = marks.words[w];
            while bits != 0 || !pending.is_empty() {
                let id = if let Some(id) = pending.pop() {
                    id
                } else {
                    let id = StrId((w * 64) as u32 + bits.trailing_zeros());
                    bits &= bits - 1;
                    id
                };
                match self.strings.get(id.0) {
                    Some(JsString::Flat { text, .. }) => flat_bytes += text.len(),
                    Some(s @ JsString::Rope { .. }) => {
                        if let Some(children) = s.unflattened_rope(&self.ropes, check_flat) {
                            for child in children {
                                if marks.set(child.0 as usize) {
                                    let word = (child.0 >> 6) as usize;
                                    if word == w {
                                        bits |= 1u64 << (child.0 & 63);
                                    } else if word > w {
                                        pending.push(child);
                                    }
                                }
                            }
                        } else {
                            scratch.flat_ropes.push(id);
                            flat_bytes += s.byte_len();
                        }
                    }
                    _ => {}
                }
            }
        }
        flat_bytes
    }

    /// Drains the worklists to a fixpoint: objects, upvalues, functions
    /// and young ropes, then the ephemerons of the weak maps found so far and
    /// the template objects of marked functions. Returns the bytes the
    /// objects and functions it traced hold.
    pub(crate) fn drain_marks(
        &mut self,
        scratch: &mut GcScratch,
        template_cache: &FastHashMap<(FuncId, u32), ObjId>,
        ephemerons: &mut dyn FnMut(&mut GcTracer<'_>),
        mut host: Option<&mut dyn HostTraceHook>,
        minor: bool,
    ) -> usize {
        let check_flat = self.any_rope_flattened.get();
        let young_strings = (minor && self.has_ropes).then_some(&self.strings);
        let mut live_marked_bytes = 0usize;
        let mut scanned_weak_maps = 0usize;
        let mut object = self.objects.page_lookup();
        let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks, young_strings };
        loop {
            loop {
                let mut next = None;
                while let Some(id) = next.take().or_else(|| tracer.marks.pending_objects.pop()) {
                    if !scratch.ephemeron_waiters.is_empty() {
                        if let Some(vals) = scratch.ephemeron_waiters.remove(&id.0) {
                            for v in vals { tracer.mark_value(v); }
                        }
                    }
                    let Some(obj) = object(id.0) else { continue };
                    next = trace_slots(obj, &self.accessors, &mut tracer);
                    match obj.kind {
                        ObjectKind::Ordinary => {
                            live_marked_bytes += OBJECT_BYTES + obj.overflow_len() * 8;
                            continue;
                        }
                        ObjectKind::Array(a) => {
                            tracer.marks.gen.old_arrays.set_grow(a.0 as usize);
                            let array = self.arrays.get_live(a.0);
                            live_marked_bytes += OBJECT_BYTES + obj.overflow_len() * 8
                                + ARRAY_DATA_BYTES + array.elements.len() * std::mem::size_of::<JsValue>();
                            for &v in array.trace_elements().iter().rev() { tracer.mark_value(v); }
                            continue;
                        }
                        ObjectKind::Closure { func, inline, ref slots } => {
                            live_marked_bytes += OBJECT_BYTES + obj.overflow_len() * 8;
                            tracer.mark_func(func);
                            if inline != 0 {
                                tracer.trace_cells(&slots[..inline as usize], &self.upvalues);
                                continue;
                            }
                            if let Some(home) = obj.kind.closure_home() { tracer.mark_obj(home); }
                            if let Some(extra) = obj.kind.closure_side() {
                                tracer.marks.gen.old_closures.set_grow(extra.0 as usize);
                                let data = self.closures.get_live(extra.0);
                                live_marked_bytes += data.bytes();
                                if let Some(f) = data.field_init() { tracer.mark_obj(f); }
                                tracer.trace_captures(data, &self.upvalues);
                            }
                            continue;
                        }
                        _ => {}
                    }
                    let side = SideArenas { arrays: &self.arrays, closures: &self.closures };
                    live_marked_bytes += crate::gc_sweep::account_marked_obj(id, obj, side, scratch);
                    trace_kind(&obj.kind, &mut tracer);
                    if let Some((class_id, data_id)) = obj.kind.host_parts() {
                        if let Some(h) = host.as_deref_mut() {
                            h.trace_host_object(class_id, data_id, &mut tracer);
                        }
                    }
                }
                let Some(item) = tracer.worklist.pop() else { break };
                match item {
                    GcMarkItem::Obj(id) => tracer.marks.pending_objects.push(id),
                    GcMarkItem::Host(id) => {
                        if let Some((class, data)) = self.objects.get(id.0).and_then(|o| o.kind.host_parts()) {
                            if let Some(h) = host.as_deref_mut() {
                                h.trace_host_object(class, data, &mut tracer);
                            }
                        }
                    }
                    GcMarkItem::Str(id) => {
                        let s = self.strings.get_live(id.0);
                        if let Some([l, r]) = s.unflattened_rope(&self.ropes, check_flat) {
                            tracer.mark_str(l);
                            tracer.mark_str(r);
                        }
                    }
                    GcMarkItem::Upvalue(id) => tracer.trace_cell(self.upvalues[id.0 as usize]),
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
                        if let Some(source) = f.compilation_source() { tracer.mark_str(source.text); }
                        if let Some(text) = f.callee_src() { tracer.mark_str(text); }
                        for &c in f.consts.iter() {
                            tracer.mark_value(c);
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
                for (&key, &value) in entries.iter() {
                    if tracer.marks.weak_key_live(key, minor) {
                        tracer.mark_value(value);
                    } else if let Some(k) = key.as_obj() {
                        scratch.ephemeron_waiters.entry(k.0).or_default().push(value);
                    } else if let Some(s) = key.as_sym() {
                        scratch.symbol_waiters.entry(s.0).or_default().push(value);
                        scratch.waiting_atoms.set_grow(s.0 as usize);
                    }
                }
            }
            scanned_weak_maps = scratch.weak_maps.len();
            for (&(func,_), &obj) in template_cache.iter() {
                if tracer.marks.funcs.get(func.0 as usize) { tracer.mark_obj(obj); }
            }
            ephemerons(&mut tracer);
            if !scratch.symbol_waiters.is_empty() { scratch.wake_symbol_waiters(&self.shapes, &mut tracer); }
            if tracer.worklist.is_empty() && tracer.marks.pending_objects.is_empty() { break; }
        }
        live_marked_bytes
    }

    /// After marking: compacts idle Map and Set tables, clears dead WeakRef
    /// targets, moves dead registry cells to their queues and drops the
    /// weak map and set entries of dead keys. A `minor` collection frees no
    /// symbol and compacts no table: an old iterator it did not trace may
    /// be walking one. Returns the bytes those objects hold.
    /// O(weak refs + registry cells + entries of the weak maps traced).
    pub(crate) fn finish_weak(&mut self, scratch: &mut GcScratch, minor: bool) -> usize {
        let mut live = 0usize;
        let marks = &self.marks;
        let is_live = |v: JsValue| marks.weak_key_live(v, minor);
        // Compact eligible Map/Set objects and account their post-compact bytes.
        for &id in &scratch.compact_maps {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            if !minor && !scratch.iter_targets.contains(&id) {
                if let ObjectKind::Map(data) | ObjectKind::Set(data) = &mut obj.kind {
                    data.compact();
                }
            }
            live += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        // Dead targets: a WeakRef forgets its own, a registry moves the held
        // value to its queue. O(weak refs + registry cells).
        for &id in &scratch.weak_cells {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            match &mut obj.kind {
                ObjectKind::WeakRef { target } if !is_live(*target) => *target = JsValue::UNDEFINED,
                ObjectKind::FinalizationRegistry(registry) => {
                    let crate::object::RegistryData { cells, dead, .. } = &mut **registry;
                    cells.retain_mut(|cell| {
                        if !is_live(cell.target) {
                            dead.push_back(cell.held);
                            return false;
                        }
                        if !is_live(cell.token) { cell.token = JsValue::UNDEFINED; }
                        true
                    });
                    if !dead.is_empty() { self.pending_registries.push(id); }
                }
                _ => {}
            }
            live += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        for &id in &scratch.weak_maps {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            if let ObjectKind::WeakMap(entries) = &mut obj.kind {
                entries.retain(|&key, _| is_live(key));
            }
            live += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        for &id in &scratch.weak_sets {
            let Some(obj) = self.objects.get_mut(id.0) else { continue };
            if let ObjectKind::WeakSet(entries) = &mut obj.kind {
                entries.retain(|&key| is_live(key));
            }
            live += crate::gc_sweep::non_ordinary_obj_bytes(obj, SideArenas { arrays: &self.arrays, closures: &self.closures }, &mut scratch.regex_programs);
        }
        live
    }
}

pub(crate) fn regex_constants(f: &FunctionBytecode) -> impl Iterator<Item = &Rc<crate::regexp::CompiledRegExp>> {
    f.regexps().iter()
}

#[inline(always)]
fn trace_slot(v: JsValue, accessors: &[Option<AccessorPair>], tracer: &mut GcTracer<'_>) {
    if !v.needs_gc_mark() {
        return;
    }
    if let Some(child) = v.as_obj() {
        tracer.mark_obj(child);
    } else if let Some(child) = v.as_str_id() {
        tracer.mark_str(child);
    } else {
        trace_other_slot(v, accessors, tracer);
    }
}

#[inline(never)]
fn trace_other_slot(v: JsValue, accessors: &[Option<AccessorPair>], tracer: &mut GcTracer<'_>) {
    let Some(id) = v.as_accessor() else {
        tracer.mark_value(v);
        return;
    };
    if tracer.mark_accessor(id) {
        if let Some(pair) = accessors[id.0 as usize] {
            if let Some(g) = pair.get { tracer.mark_obj(g); }
            if let Some(s) = pair.set { tracer.mark_obj(s); }
        }
    }
}

#[inline(always)]
fn trace_slots(obj: &JsObject, accessors: &[Option<AccessorPair>], tracer: &mut GcTracer<'_>) -> Option<ObjId> {
    if let Some(p) = obj.proto() {
        tracer.mark_obj(p);
    }
    // A full collection completes all parent chains together in mark_ancestors.
    tracer.mark_shape(obj.shape());
    // The worklist is LIFO. Push in reverse so a graph built in
    // property order is visited in allocation order.
    if let Some(overflow) = obj.overflow.as_deref() {
        for slot in overflow.as_slice().iter().rev() {
            trace_slot(slot.get(), accessors, tracer);
        }
    }
    for (i, &v) in obj.inline_slots.iter().enumerate().rev() {
        if let Some(child) = v.as_obj() {
            if tracer.marks.objects.set(child.0 as usize) {
                // An ordinary object has no further edges.
                if i == 0 && matches!(obj.kind, ObjectKind::Ordinary) { return Some(child); }
                tracer.marks.pending_objects.push(child);
            }
        } else {
            trace_slot(v, accessors, tracer);
        }
    }
    None
}

fn trace_kind(kind: &ObjectKind, tracer: &mut GcTracer<'_>) {
    match kind {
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
        ObjectKind::Intl(object) => object.trace(tracer),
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
        ObjectKind::Date(_) | ObjectKind::Error | ObjectKind::HtmlDda | ObjectKind::Temporal(_) => {}
        ObjectKind::ShadowRealm(realm) => tracer.mark_realm(*realm),
        ObjectKind::WrappedFunction { target, realm } => {
            tracer.mark_realm(*realm);
            tracer.mark_obj(*target);
        }
        ObjectKind::Ordinary | ObjectKind::Array(_) | ObjectKind::Closure { .. } => unreachable!(),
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
