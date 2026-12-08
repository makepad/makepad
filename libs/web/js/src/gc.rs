//! The arena heap and its precise mark-and-sweep collector.
//!
//! Allocation never collects: it only counts bytes and raises `gc_needed`.
//! The VM collects at its safepoints, where every live value is reachable
//! from a root it can name.

use crate::atom::{Atom, AtomTable};
use crate::bigint::JsBigInt;
use crate::bytecode::{ConstEntry, FunctionBytecode};
use crate::object::{HostClassId, JsObject, ObjectKind, SlotValue};
use crate::shape::ShapeTable;
use crate::value::{BigIntId, FuncId, JsValue, ObjId, ShapeId, StrId, UpvalueId};
use std::rc::Rc;

/// A captured variable: still in its stack slot, or moved out of it.
#[derive(Clone, Copy, Debug)]
pub enum Upvalue {
    Open(usize),
    Closed(JsValue),
}

#[derive(Default)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn reset(&mut self, bits: usize) {
        self.words.clear();
        self.words.resize(bits.div_ceil(64), 0);
    }

    /// Sets bit `i`; true when it was clear.
    #[inline]
    fn set(&mut self, i: usize) -> bool {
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
    fn get(&self, i: usize) -> bool {
        self.words.get(i / 64).is_some_and(|w| w & (1u64 << (i % 64)) != 0)
    }
}

#[derive(Default)]
struct Marks {
    atoms: BitSet,
    objects: BitSet,
    strings: BitSet,
    bigints: BitSet,
    upvalues: BitSet,
    funcs: BitSet,
    shapes: BitSet,
}

#[derive(Clone, Copy)]
pub enum GcMarkItem {
    Obj(ObjId),
    Upvalue(UpvalueId),
    Func(FuncId),
}

/// Handed to root providers and host hooks during the mark phase.
pub struct GcTracer<'a> {
    worklist: &'a mut Vec<GcMarkItem>,
    marks: &'a mut Marks,
}

impl GcTracer<'_> {
    pub fn mark_value(&mut self, v: JsValue) {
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
        self.marks.strings.set(id.0 as usize);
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
    pub gc_runs: u64,
}

const MIN_GC_THRESHOLD: usize = 2 * 1024 * 1024;
/// Room for a subsequent entry to clear globals when a script stops near the limit.
const MAX_LIMIT_HEADROOM: usize = 64 * 1024;
pub(crate) const OBJECT_BYTES: usize = 64;
pub(crate) const STRING_BYTES: usize = 24;
pub(crate) const BIGINT_BYTES: usize = 32;
const UPVALUE_BYTES: usize = 16;

pub struct GcHeap {
    objects: Vec<Option<JsObject>>,
    free_objects: Vec<u32>,
    strings: Vec<Option<Rc<str>>>,
    free_strings: Vec<u32>,
    bigints: Vec<Option<JsBigInt>>,
    free_bigints: Vec<u32>,
    upvalues: Vec<Option<Upvalue>>,
    free_upvalues: Vec<u32>,
    funcs: Vec<Option<Rc<FunctionBytecode>>>,
    free_funcs: Vec<u32>,
    pub shapes: ShapeTable,
    marks: Marks,
    worklist: Vec<GcMarkItem>,
    pub allocated_bytes: usize,
    pub next_gc_threshold: usize,
    pub gc_needed: bool,
    pub gc_runs: u64,
    /// Registries the last collection gave dead cells; the VM queues their
    /// cleanup jobs.
    pub pending_registries: Vec<ObjId>,
    /// The resizable buffers, by object id (`builtins/resizable.rs`).
    pub(crate) resizable: std::collections::HashMap<u32, crate::builtins::resizable::ResizableBuffer>,
    /// The immutable buffers, by object id (`builtins/immutable.rs`).
    pub(crate) immutable: std::collections::HashSet<u32>,
}

impl Default for GcHeap {
    fn default() -> Self {
        Self::new()
    }
}

fn arena_insert<T>(slots: &mut Vec<Option<T>>, free: &mut Vec<u32>, item: T) -> u32 {
    if let Some(i) = free.pop() {
        slots[i as usize] = Some(item);
        i
    } else {
        slots.push(Some(item));
        slots.len() as u32 - 1
    }
}

impl GcHeap {
    pub fn new() -> Self {
        GcHeap {
            objects: Vec::new(),
            free_objects: Vec::new(),
            strings: Vec::new(),
            free_strings: Vec::new(),
            bigints: Vec::new(),
            free_bigints: Vec::new(),
            upvalues: Vec::new(),
            free_upvalues: Vec::new(),
            funcs: Vec::new(),
            free_funcs: Vec::new(),
            shapes: ShapeTable::new(),
            marks: Marks::default(),
            worklist: Vec::new(),
            allocated_bytes: 0,
            next_gc_threshold: MIN_GC_THRESHOLD,
            gc_needed: false,
            gc_runs: 0,
            pending_registries: Vec::new(),
            resizable: Default::default(),
            immutable: Default::default(),
        }
    }

    /// Counts `bytes` of new allocation towards the next collection.
    #[inline]
    pub fn note_alloc(&mut self, bytes: usize) {
        self.allocated_bytes = self.allocated_bytes.saturating_add(bytes);
        if self.allocated_bytes >= self.next_gc_threshold {
            self.gc_needed = true;
        }
    }

    pub fn update_gc_threshold(&mut self, max_heap_bytes: usize) {
        let headroom = (max_heap_bytes / 16).min(MAX_LIMIT_HEADROOM);
        let cap = if self.allocated_bytes.saturating_add(headroom) <= max_heap_bytes {
            max_heap_bytes
        } else {
            max_heap_bytes.saturating_add(headroom)
        };
        let min_threshold = MIN_GC_THRESHOLD.min(max_heap_bytes);
        self.next_gc_threshold = self.allocated_bytes.saturating_mul(2).max(min_threshold).min(cap);
        self.gc_needed = self.allocated_bytes >= self.next_gc_threshold;
    }

    pub fn alloc_object(&mut self, obj: JsObject) -> ObjId {
        self.note_alloc(OBJECT_BYTES);
        ObjId(arena_insert(&mut self.objects, &mut self.free_objects, obj))
    }

    pub fn alloc_string(&mut self, s: Rc<str>) -> StrId {
        self.note_alloc(STRING_BYTES + s.len());
        StrId(arena_insert(&mut self.strings, &mut self.free_strings, s))
    }

    pub fn alloc_bigint(&mut self, b: JsBigInt) -> BigIntId {
        self.note_alloc(BIGINT_BYTES + b.byte_size());
        BigIntId(arena_insert(&mut self.bigints, &mut self.free_bigints, b))
    }

    pub fn alloc_upvalue(&mut self, up: Upvalue) -> UpvalueId {
        self.note_alloc(UPVALUE_BYTES);
        UpvalueId(arena_insert(&mut self.upvalues, &mut self.free_upvalues, up))
    }

    pub fn alloc_func(&mut self, f: FunctionBytecode) -> FuncId {
        self.note_alloc(f.ops.len() * 8 + regex_constants(&f).map(|re| re.approx_bytes()).sum::<usize>());
        FuncId(arena_insert(&mut self.funcs, &mut self.free_funcs, Rc::new(f)))
    }

    #[inline]
    pub fn obj(&self, id: ObjId) -> &JsObject {
        self.objects[id.0 as usize].as_ref().expect("live object")
    }

    #[inline]
    pub fn obj_mut(&mut self, id: ObjId) -> &mut JsObject {
        self.objects[id.0 as usize].as_mut().expect("live object")
    }

    #[inline]
    pub fn str(&self, id: StrId) -> &Rc<str> {
        self.strings[id.0 as usize].as_ref().expect("live string")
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
            objects: self.objects.len() - self.free_objects.len(),
            strings: self.strings.len() - self.free_strings.len(),
            bigints: self.bigints.len() - self.free_bigints.len(),
            upvalues: self.upvalues.len() - self.free_upvalues.len(),
            functions: self.funcs.len() - self.free_funcs.len(),
            shapes: self.shapes.live_count(),
            allocated_bytes: self.allocated_bytes,
            gc_runs: self.gc_runs,
        }
    }

    /// One full collection. `roots` marks everything the VM holds; the host
    /// hook adds its own roots and traces its objects.
    ///
    /// Cost: mark is O(live edges), sweep is O(arena slots).
    pub fn collect(
        &mut self,
        atoms: &mut AtomTable,
        template_cache: &mut std::collections::HashMap<(FuncId,u32),ObjId>,
        roots: &mut dyn FnMut(&mut GcTracer<'_>),
        mut host: Option<&mut dyn HostTraceHook>,
    ) {
        self.marks.atoms.reset(atoms.slot_count());
        self.marks.objects.reset(self.objects.len());
        self.marks.strings.reset(self.strings.len());
        self.marks.bigints.reset(self.bigints.len());
        self.marks.upvalues.reset(self.upvalues.len());
        self.marks.funcs.reset(self.funcs.len());
        self.marks.shapes.reset(self.shapes.slot_count());
        self.worklist.clear();
        self.marks.shapes.set(ShapeTable::ROOT.0 as usize);

        {
            let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks };
            roots(&mut tracer);
            if let Some(h) = host.as_deref_mut() {
                h.mark_host_roots(&mut tracer);
            }
        }
        let mut iter_targets = std::collections::HashSet::new();
        let mut weak_maps = Vec::new();
        let mut weak_sets = Vec::new();
        let mut weak_cells = Vec::new();
        loop {
            while let Some(item) = self.worklist.pop() {
                let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks };
                match item {
                    GcMarkItem::Obj(id) => {
                        let Some(obj) = self.objects[id.0 as usize].as_ref() else { continue };
                        match obj.kind {
                            ObjectKind::MapIterator { target: Some(target), .. }
                            | ObjectKind::SetIterator { target: Some(target), .. } => { iter_targets.insert(target); }
                            ObjectKind::WeakMap(_) => weak_maps.push(id),
                            ObjectKind::WeakSet(_) => weak_sets.push(id),
                            ObjectKind::WeakRef { .. } | ObjectKind::FinalizationRegistry(_) => weak_cells.push(id),
                            _ => {}
                        }
                        trace_object(obj, &self.shapes, &mut tracer);
                        if let ObjectKind::Host { class_id, data_id, .. } = obj.kind {
                            if let Some(h) = host.as_deref_mut() {
                                h.trace_host_object(class_id, data_id, &mut tracer);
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
                        tracer.mark_atom(f.name);
                        for (cooked, raw) in &f.template_sites {
                            for &s in cooked.iter().flatten().chain(raw) { tracer.mark_str(s); }
                        }
                        for site in &f.eval_sites {
                            for binding in &site.bindings { tracer.mark_atom(binding.name); }
                        }
                        for var in &f.dynamic_vars { tracer.mark_atom(var.name); }
                        for op in &f.ops {
                            if let Some(atom) = op.atom() { tracer.mark_atom(atom); }
                        }
                        tracer.mark_str(f.source_name);
                        tracer.mark_str(f.name_str);
                        if let Some(source) = f.source { tracer.mark_str(source.text); }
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
            for id in &weak_maps {
                let Some(obj) = &self.objects[id.0 as usize] else { continue };
                let ObjectKind::WeakMap(entries) = &obj.kind else { unreachable!() };
                let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks };
                for &(key, value) in entries {
                    match key.as_obj() {
                        Some(k) => if tracer.marks.objects.get(k.0 as usize) { tracer.mark_value(value); },
                        // A symbol key is held strongly while its map lives.
                        None => { tracer.mark_value(key); tracer.mark_value(value); }
                    }
                }
            }
            for id in &weak_sets {
                let Some(obj) = &self.objects[id.0 as usize] else { continue };
                let ObjectKind::WeakSet(entries) = &obj.kind else { unreachable!() };
                let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks };
                for key in entries.iter().filter(|key| !key.is_object()) { tracer.mark_value(*key); }
            }
            let mut tracer = GcTracer { worklist: &mut self.worklist, marks: &mut self.marks };
            for (&(func,_), &obj) in template_cache.iter() {
                if tracer.marks.funcs.get(func.0 as usize) { tracer.mark_obj(obj); }
            }
            if self.worklist.is_empty() { break; }
        }
        template_cache.retain(|(func,_),_| self.marks.funcs.get(func.0 as usize));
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
        // Dead targets: a WeakRef forgets its own, a registry moves the held
        // value to its queue. O(weak refs + registry cells).
        for id in weak_cells {
            let Some(obj) = &mut self.objects[id.0 as usize] else { continue };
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
        }
        for id in weak_maps {
            let Some(obj) = &mut self.objects[id.0 as usize] else { continue };
            if let ObjectKind::WeakMap(entries) = &mut obj.kind {
                entries.retain(|(key, _)| key.as_obj().is_none_or(|k| self.marks.objects.get(k.0 as usize)));
            }
        }
        for id in weak_sets {
            let Some(obj) = &mut self.objects[id.0 as usize] else { continue };
            if let ObjectKind::WeakSet(entries) = &mut obj.kind {
                entries.retain(|key| key.as_obj().is_none_or(|k| self.marks.objects.get(k.0 as usize)));
            }
        }
        self.sweep(host, &iter_targets);
        atoms.sweep(&|i| self.marks.atoms.get(i));
        self.allocated_bytes += atoms.estimated_bytes();
        self.gc_runs += 1;
        self.gc_needed = false;
        self.next_gc_threshold = self.allocated_bytes.saturating_mul(2).max(MIN_GC_THRESHOLD);
    }

    fn sweep(&mut self, mut host: Option<&mut dyn HostTraceHook>, iter_targets: &std::collections::HashSet<ObjId>) {
        let mut live = 0usize;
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
        // Literal instances and bytecode constants share the compiled program.
        let mut programs = std::collections::HashSet::new();
        let mut regex_bytes = |re: &Rc<crate::regexp::CompiledRegExp>| {
            if programs.insert(Rc::as_ptr(re)) { re.approx_bytes() } else { 0 }
        };
        for i in 0..self.objects.len() {
            let Some(obj) = self.objects[i].as_mut() else { continue };
            if self.marks.objects.get(i) {
                if let ObjectKind::Map(data) | ObjectKind::Set(data) = &mut obj.kind {
                    if data.active_for_each == 0 && data.entries.len() > data.size.saturating_mul(2).max(16)
                        && !iter_targets.contains(&ObjId(i as u32)) {
                        data.compact();
                    }
                }
                live += OBJECT_BYTES + obj.slots.len() * 16;
                live += match &obj.kind {
                    ObjectKind::Map(data) | ObjectKind::Set(data) => data.entries.len() * std::mem::size_of::<Option<(JsValue, JsValue)>>()
                        + data.size * std::mem::size_of::<usize>() + data.buckets.len() * std::mem::size_of::<(u64, Vec<usize>)>(),
                    ObjectKind::WeakMap(entries) => entries.len() * std::mem::size_of::<(JsValue, JsValue)>(),
                    ObjectKind::WeakSet(entries) => entries.len() * std::mem::size_of::<JsValue>(),
                    ObjectKind::FinalizationRegistry(registry) => registry.bytes(),
                    ObjectKind::IteratorHelper(_) => std::mem::size_of::<crate::object::HelperData>(),
                    ObjectKind::Intl(_) => std::mem::size_of::<crate::object::IntlObject>(),
                    ObjectKind::NativeAsync(state) => state.bytes(),
                    ObjectKind::DisposableStack(data) => data.bytes(),
                    ObjectKind::ModuleNamespace { exports } => exports.capacity() * std::mem::size_of::<(Atom, UpvalueId)>(),
                    ObjectKind::RegExp(re) => regex_bytes(re),
                    ObjectKind::Generator(g) => g.bytes(),
                    ObjectKind::AsyncContext{frame,..}=>frame.as_ref().map_or(0,|f|f.bytes()),
                    ObjectKind::Promise(data) => data.reaction_bytes(),
                    ObjectKind::ArrayBuffer {data,..} => data.len(),
                    ObjectKind::Array { elements, .. } => elements.len() * 8,
                    ObjectKind::Arguments { map } => map.len() * std::mem::size_of::<Option<UpvalueId>>(),
                    _ => 0,
                };
                continue;
            }
            if let ObjectKind::Host { class_id, data_id, .. } = obj.kind {
                if let Some(h) = host.as_deref_mut() {
                    h.finalize_host_object(class_id, data_id);
                }
            }
            self.objects[i] = None;
            self.free_objects.push(i as u32);
        }
        for i in 0..self.strings.len() {
            let Some(s) = self.strings[i].as_ref() else { continue };
            if self.marks.strings.get(i) {
                live += STRING_BYTES + s.len();
            } else {
                self.strings[i] = None;
                self.free_strings.push(i as u32);
            }
        }
        for i in 0..self.bigints.len() {
            let Some(b) = self.bigints[i].as_ref() else { continue };
            if self.marks.bigints.get(i) {
                live += BIGINT_BYTES + b.byte_size();
            } else {
                self.bigints[i] = None;
                self.free_bigints.push(i as u32);
            }
        }
        for i in 0..self.upvalues.len() {
            if self.upvalues[i].is_none() {
                continue;
            }
            if self.marks.upvalues.get(i) {
                live += UPVALUE_BYTES;
            } else {
                self.upvalues[i] = None;
                self.free_upvalues.push(i as u32);
            }
        }
        for i in 0..self.funcs.len() {
            let Some(f) = self.funcs[i].as_ref() else { continue };
            if self.marks.funcs.get(i) {
                live += f.ops.len() * 8 + regex_constants(f).map(&mut regex_bytes).sum::<usize>();
            } else {
                self.funcs[i] = None;
                self.free_funcs.push(i as u32);
            }
        }
        let shape_marks = &self.marks.shapes;
        self.shapes.sweep(&|i| shape_marks.get(i));
        self.allocated_bytes = live;
    }
}

fn regex_constants(f: &FunctionBytecode) -> impl Iterator<Item = &Rc<crate::regexp::CompiledRegExp>> {
    f.consts.iter().filter_map(|c| match c {
        ConstEntry::RegExp(re) => Some(re),
        _ => None,
    })
}

fn trace_object(obj: &JsObject, shapes: &ShapeTable, tracer: &mut GcTracer<'_>) {
    if let Some(p) = obj.proto {
        tracer.mark_obj(p);
    }
    // A shared shape keeps its ancestors: transitions are found through them.
    let mut shape = Some(obj.shape);
    while let Some(id) = shape {
        if !tracer.marks.shapes.set(id.0 as usize) {
            break;
        }
        shape = shapes.parent_of(id);
    }
    for slot in &obj.slots {
        match *slot {
            SlotValue::Data(v) => tracer.mark_value(v),
            SlotValue::Accessor { get, set } => {
                if let Some(g) = get {
                    tracer.mark_obj(g);
                }
                if let Some(s) = set {
                    tracer.mark_obj(s);
                }
            }
        }
    }
    match &obj.kind {
        ObjectKind::Map(data) | ObjectKind::Set(data) => {
            for &(k, v) in data.entries.iter().flatten() { tracer.mark_value(k); tracer.mark_value(v); }
        }
        ObjectKind::Proxy { target, handler, .. } => {
            if let Some(o) = target { tracer.mark_obj(*o); }
            if let Some(o) = handler { tracer.mark_obj(*o); }
        }
        ObjectKind::ModuleNamespace { exports } => for &(name, cell) in exports { tracer.mark_atom(name); tracer.mark_upvalue(cell); },
        ObjectKind::ProxyRevoker(proxy) => tracer.mark_obj(*proxy),
        ObjectKind::Generator(g)=>g.trace(tracer),
        ObjectKind::AsyncContext{promise,frame}=>{tracer.mark_obj(*promise);if let Some(f)=frame{f.trace(tracer);}},
        ObjectKind::AsyncResume{target,..}=>tracer.mark_obj(*target),
        ObjectKind::AsyncFromSync{iterator,next}=>{tracer.mark_value(*iterator);tracer.mark_value(*next);},
        ObjectKind::Promise(data) => data.trace(tracer),
        ObjectKind::PromiseResolver{promise,..} => tracer.mark_obj(*promise),
        ObjectKind::PromiseAllElement{state,..} => tracer.mark_obj(*state),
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
        ObjectKind::ArrayIterator { target, .. } | ObjectKind::MapIterator { target, .. } | ObjectKind::SetIterator { target, .. } => {
            if let Some(obj) = target { tracer.mark_obj(*obj); }
        }
        ObjectKind::RegExp(_) => {}
        ObjectKind::RegExpStringIterator { regexp, string, .. } => {
            tracer.mark_obj(*regexp);
            tracer.mark_str(*string);
        }
        ObjectKind::StringIterator { string, .. } => tracer.mark_str(*string),
        ObjectKind::NativeFn { name, .. } => tracer.mark_atom(*name),
        ObjectKind::Arguments { map } => for &cell in map.iter().flatten() { tracer.mark_upvalue(cell); },
        ObjectKind::Date(_) | ObjectKind::Ordinary | ObjectKind::Error => {}
        ObjectKind::Array { elements, .. } => {
            for v in elements {
                tracer.mark_value(*v);
            }
        }
        ObjectKind::Closure { func, upvalues, field_init, home_object, .. } => {
            if let Some(f) = field_init { tracer.mark_obj(*f); }
            tracer.mark_func(*func);
            for u in upvalues {
                tracer.mark_upvalue(*u);
            }
            if let Some(h) = home_object {
                tracer.mark_obj(*h);
            }
        }
        ObjectKind::BoundFn { target, bound_this, bound_args } => {
            tracer.mark_obj(*target);
            tracer.mark_value(*bound_this);
            for v in bound_args {
                tracer.mark_value(*v);
            }
        }
        ObjectKind::BoxedPrimitive(v) => tracer.mark_value(*v),
        ObjectKind::Host { internal, .. } => {
            for v in internal {
                tracer.mark_value(*v);
            }
        }
    }
}
