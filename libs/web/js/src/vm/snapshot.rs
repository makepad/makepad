#![forbid(unsafe_code)]
//! Pristine `Vm` snapshot template (`Slice 7a`).
//!
//! Captures a clean, idle `Vm` (post-`builtins::install`, or post-harness in
//! Test262 workers) and clones it into completely isolated `Vm` instances with
//! **zero shared mutable state** (`ic_tables`, `objects`, `shapes`, `atoms`,
//! `global_lex` are deep-cloned; only immutable `Rc<str>`, `Rc<[u16]>`,
//! `Rc<FunctionBytecode>`, and `Rc<CompiledRegExp>` are shared).

use crate::atom::AtomTable;
use crate::bigint::JsBigInt;
use crate::bytecode::{FunctionBytecode, JsBudget};
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::gc::{AccessorPair, BitSet, GcHeap, GcScratch, Marks, Upvalue, ROPE_NODE_BYTES};
use crate::ic::{IcSite, MegaCache};
use crate::js_string::JsString;
use crate::object::{ArrayData, ClosureData, HostClassDef, JsObject, ObjectKind};
use crate::paged_arena::PagedArena;
use crate::shape::ShapeTable;
use crate::value::{FuncId, JsValue, ObjId, StrId};
use crate::vm::realm::{GlobalLexTable, RealmId};
use crate::vm::{NativeCallback, Realm, Vm};
use std::cell::RefCell;
use std::rc::Rc;

/// Deep-clones an `ObjectKind` guaranteed to carry zero shared interior
/// mutability (`Cell`/`RefCell`/host handles). Returns `None` for runtime-only
/// kinds that cannot appear in a pristine snapshot.
fn clone_object_kind(kind: &ObjectKind) -> Option<ObjectKind> {
    Some(match kind {
        ObjectKind::Ordinary => ObjectKind::Ordinary,
        // The side arenas are cloned slot for slot, so their ids stay.
        ObjectKind::Array(a) => ObjectKind::Array(*a),
        ObjectKind::NativeFn { func, name, length, is_ctor } => ObjectKind::NativeFn {
            func: *func,
            name: *name,
            length: *length,
            is_ctor: *is_ctor,
        },
        ObjectKind::Closure { func, extra, is_arrow } => ObjectKind::Closure { func: *func, extra: *extra, is_arrow: *is_arrow },
        ObjectKind::BoundFn(b) => ObjectKind::BoundFn(b.clone()),
        ObjectKind::Arguments(map) => ObjectKind::Arguments(map.clone()),
        ObjectKind::BoxedPrimitive(v) => ObjectKind::BoxedPrimitive(*v),
        ObjectKind::Error => ObjectKind::Error,
        ObjectKind::HtmlDda => ObjectKind::HtmlDda,
        ObjectKind::Date(t) => ObjectKind::Date(*t),
        ObjectKind::RegExp(re) => ObjectKind::RegExp(re.clone()),
        ObjectKind::RegExpStringIterator(it) => ObjectKind::RegExpStringIterator(it.clone()),
        ObjectKind::Map(data) => ObjectKind::Map(data.clone()),
        ObjectKind::Set(data) => ObjectKind::Set(data.clone()),
        ObjectKind::WeakMap(entries) => ObjectKind::WeakMap(entries.clone()),
        ObjectKind::WeakSet(entries) => ObjectKind::WeakSet(entries.clone()),
        ObjectKind::WeakRef { target } => ObjectKind::WeakRef { target: *target },
        ObjectKind::RawJson => ObjectKind::RawJson,
        ObjectKind::ArrayBuffer(b) => ObjectKind::ArrayBuffer(b.clone()),
        ObjectKind::DataView { buffer, byte_offset, byte_len } => ObjectKind::DataView {
            buffer: *buffer,
            byte_offset: *byte_offset,
            byte_len: *byte_len,
        },
        ObjectKind::TypedArray { kind, buffer, byte_offset, len } => ObjectKind::TypedArray {
            kind: *kind,
            buffer: *buffer,
            byte_offset: *byte_offset,
            len: *len,
        },
        ObjectKind::MapIterator { target, index, kind } => {
            ObjectKind::MapIterator { target: *target, index: *index, kind: *kind }
        }
        ObjectKind::SetIterator { target, index, kind } => {
            ObjectKind::SetIterator { target: *target, index: *index, kind: *kind }
        }
        ObjectKind::ArrayIterator(it) => ObjectKind::ArrayIterator(it.clone()),
        ObjectKind::StringIterator { string, byte_offset } => {
            ObjectKind::StringIterator { string: *string, byte_offset: *byte_offset }
        }
        ObjectKind::ModuleSource(s) => ObjectKind::ModuleSource(*s),
        _ => return None,
    })
}

fn clone_js_object(obj: &JsObject) -> Option<JsObject> {
    Some(JsObject {
        proto_raw: obj.proto_raw,
        shape_flags: obj.shape_flags,
        inline_slots: obj.inline_slots,
        overflow: obj.overflow.clone(),
        kind: clone_object_kind(&obj.kind)?,
    })
}

fn clone_objects(src: &PagedArena<JsObject>) -> Option<PagedArena<JsObject>> {
    src.try_clone_with(clone_js_object)
}

/// Captured snapshot of a pristine idle `Vm` heap & realm state.
///
/// `!Send`/`!Sync` by design: kept in per-thread storage so immutable `Rc`s
/// never cross thread boundaries without atomic refcount overhead.
pub struct VmTemplate {
    objects: PagedArena<JsObject>,
    alloc_objects: BitSet,
    /// Flat strings only: the template keeps no rope nodes.
    strings: PagedArena<JsString>,
    alloc_strings: BitSet,
    arrays: PagedArena<ArrayData>,
    closures: PagedArena<ClosureData>,
    bigints: Vec<Option<JsBigInt>>,
    free_bigints: Vec<u32>,
    alloc_bigints: BitSet,
    upvalues: Vec<Option<Upvalue>>,
    free_upvalues: Vec<u32>,
    alloc_upvalues: BitSet,
    funcs: Vec<Option<Rc<FunctionBytecode>>>,
    free_funcs: Vec<u32>,
    alloc_funcs: BitSet,
    ic_tables: Vec<Vec<IcSite>>,
    accessors: Vec<Option<AccessorPair>>,
    free_accessors: Vec<u32>,
    alloc_accessors: BitSet,
    shapes: ShapeTable,
    ill_formed: FastHashMap<u32, Rc<[u16]>>,
    allocated_bytes: usize,
    table_bytes: usize,
    atoms: AtomTable,
    charged_atom_bytes: usize,
    template_cache: FastHashMap<(FuncId, u32), ObjId>,
    global: ObjId,
    global_lex: GlobalLexTable,
    proto_epoch: u64,
    global_lex_epoch: u32,
    realm: Realm,
    natives: Vec<NativeCallback>,
    host_classes: Vec<HostClassDef>,
    has_proxies: bool,
    has_deferred_ns: bool,
    index_guards: bool,
    empty_str: StrId,
    ascii_chars: [StrId; 128],
    small_int_strs: [StrId; 256],
    /// The source heap's pacing (`gc_pacing.rs`) and lazy-function setting.
    live_after_gc: usize,
    next_gc_threshold: usize,
    gc_needed: bool,
    lazy_functions: bool,
}

impl VmTemplate {
    /// Captures a pristine snapshot of `vm` if it is idle and contains only
    /// cleanly deep-clonable objects (zero shared mutable state).
    pub(crate) fn capture(vm: &Vm) -> Option<Self> {
        if !vm.frames.is_empty()
            || !vm.stack.is_empty()
            || !vm.open_upvalues.is_empty()
            || !vm.microtasks.is_empty()
            || !vm.modules.is_empty()
            || !vm.realms.is_empty()
            || !vm.fn_realms.is_empty()
            || !vm.atomic_waiters.is_empty()
            || vm.current_realm != RealmId(0)
            || !vm.heap.resizable.is_empty()
            || !vm.heap.immutable.is_empty()
            || !vm.heap.shared.is_empty()
            || !vm.heap.detach_keys.is_empty()
            || !vm.heap.pending_registries.is_empty()
        {
            return None;
        }
        let heap = &vm.heap;
        // Every rope slot, live or garbage, becomes a flat string of its own
        // text, so every cloned realm starts with no rope nodes and
        // `has_ropes == false`. In the sweep's convention that slot then
        // counts its text instead of a rope node (`rope_growth`). A chain of
        // prefixes flattens to the sum of their lengths, so a capture that
        // would put the template past the heap budget is refused before any
        // rope is flattened. The source counts the texts it caches here at
        // its next sweep, as for any read.
        let rope_growth: usize = heap
            .strings
            .iter()
            .filter_map(|(_, s)| matches!(s, JsString::Rope { .. }).then(|| s.byte_len().saturating_sub(ROPE_NODE_BYTES)))
            .sum();
        let shapes = vm.heap.shapes.clone();
        // `Shape::clone` drops lazy lookup maps so the template starts lean;
        // keep `allocated_bytes` and `table_bytes` honest to the cloned tables.
        let shape_diff = vm.heap.shapes.live_bytes().saturating_sub(shapes.live_bytes());
        let table_bytes = vm.heap.table_bytes.saturating_sub(shape_diff);
        let allocated_bytes = vm.heap.allocated_bytes.saturating_sub(shape_diff).saturating_add(rope_growth);
        if rope_growth > 0 && allocated_bytes > vm.budget.max_heap_bytes {
            return None;
        }
        let objects = clone_objects(&vm.heap.objects)?;
        let strings = heap.strings.clone_with(|s| {
            let _ = s.as_str(&heap.strings, &heap.ropes);
            s.flattened_clone(&heap.ropes)
        });
        Some(VmTemplate {
            objects,
            alloc_objects: vm.heap.alloc_objects.clone(),
            strings,
            alloc_strings: vm.heap.alloc_strings.clone(),
            arrays: heap.arrays.clone_with(ArrayData::clone),
            closures: heap.closures.clone_with(ClosureData::clone),
            bigints: vm.heap.bigints.clone(),
            free_bigints: vm.heap.free_bigints.clone(),
            alloc_bigints: vm.heap.alloc_bigints.clone(),
            upvalues: vm.heap.upvalues.clone(),
            free_upvalues: vm.heap.free_upvalues.clone(),
            alloc_upvalues: vm.heap.alloc_upvalues.clone(),
            funcs: vm.heap.funcs.clone(),
            free_funcs: vm.heap.free_funcs.clone(),
            alloc_funcs: vm.heap.alloc_funcs.clone(),
            ic_tables: vm.heap.ic_tables.clone(),
            accessors: vm.heap.accessors.clone(),
            free_accessors: vm.heap.free_accessors.clone(),
            alloc_accessors: vm.heap.alloc_accessors.clone(),
            shapes,
            ill_formed: vm.heap.ill_formed.clone(),
            allocated_bytes,
            table_bytes,
            atoms: vm.atoms.clone(),
            charged_atom_bytes: vm.charged_atom_bytes,
            template_cache: vm.template_cache.clone(),
            global: vm.global,
            global_lex: vm.global_lex.clone(),
            proto_epoch: vm.proto_epoch,
            global_lex_epoch: vm.global_lex_epoch,
            realm: vm.realm.clone(),
            natives: vm.natives.clone(),
            host_classes: vm.host_classes.clone(),
            has_proxies: vm.has_proxies,
            has_deferred_ns: vm.has_deferred_ns,
            index_guards: vm.index_guards,
            empty_str: vm.empty_str,
            ascii_chars: vm.ascii_chars,
            small_int_strs: vm.small_int_strs,
            // The ropes' growth moves the last collection's mark and the
            // trigger alike, so the clone keeps the source's pending garbage
            // and headroom.
            live_after_gc: vm.heap.live_after_gc.saturating_add(rope_growth).min(allocated_bytes),
            next_gc_threshold: vm.heap.next_gc_threshold.saturating_add(rope_growth),
            gc_needed: vm.heap.gc_needed,
            lazy_functions: vm.heap.lazy_functions,
        })
    }

    /// Instantiates a fresh, completely isolated `Vm` from this template.
    pub(crate) fn instantiate(&self, budget: JsBudget) -> Vm {
        let mut atoms = self.atoms.clone();
        // Each runtime owns its interrupt state, including clones of the realm template.
        atoms.safepoint_threshold = Default::default();
        let mut heap = GcHeap {
            buffer_flags: 0,
            safepoint_threshold: atoms.safepoint_threshold.clone(),
            objects: clone_objects(&self.objects).expect("template objects are clonable"),
            alloc_objects: self.alloc_objects.clone(),
            strings: self.strings.clone_with(JsString::clone),
            alloc_strings: self.alloc_strings.clone(),
            ropes: PagedArena::new(),
            has_ropes: false,
            arrays: self.arrays.clone_with(ArrayData::clone),
            closures: self.closures.clone_with(ClosureData::clone),
            bigints: self.bigints.clone(),
            free_bigints: self.free_bigints.clone(),
            alloc_bigints: self.alloc_bigints.clone(),
            upvalues: self.upvalues.clone(),
            free_upvalues: self.free_upvalues.clone(),
            alloc_upvalues: self.alloc_upvalues.clone(),
            jit_bytes: 0,
            jit_slots: Vec::new(),
            jit_ic_caches: Vec::new(),
            jit_ic_row_bytes: 0,
            jit_mappings: Default::default(),
            funcs: self.funcs.clone(),
            free_funcs: self.free_funcs.clone(),
            alloc_funcs: self.alloc_funcs.clone(),
            ic_tables: self.ic_tables.clone(),
            accessors: self.accessors.clone(),
            free_accessors: self.free_accessors.clone(),
            alloc_accessors: self.alloc_accessors.clone(),
            shapes: self.shapes.clone(),
            marks: Marks::default(),
            worklist: Vec::new(),
            scratch: GcScratch::default(),
            allocated_bytes: self.allocated_bytes,
            table_bytes: self.table_bytes,
            next_gc_threshold: 0,
            gc_needed: false,
            gc_runs: 0,
            live_after_gc: self.live_after_gc,
            lazy_functions: self.lazy_functions,
            lazy_compiled: 0,
            pending_registries: Vec::new(),
            resizable: Default::default(),
            immutable: Default::default(),
            shared: Default::default(),
            detach_keys: Default::default(),
            ill_formed: self.ill_formed.clone(),
        };
        // The source's garbage is the clone's too: the clone collects it
        // when the source would have, within its own budget.
        let cap = budget.max_heap_bytes.max(heap.allocated_bytes.saturating_add(1));
        heap.next_gc_threshold = self.next_gc_threshold.min(cap);
        heap.gc_needed = self.gc_needed || heap.allocated_bytes >= heap.next_gc_threshold;
        if heap.gc_needed {
            heap.safepoint_threshold.set(u32::MAX);
        }
        Vm {
            jit_backend: None,
            modules: Vec::new(),
            module_hooks: None,
            typed_import_hook: None,
            deferred_import_hook: None,
            source_import_hook: None,
            attributed_import_hook: None,
            module_eval_cb: None,
            async_eval_seq: 0,
            microtasks: Default::default(),
            unhandled_rejections: Vec::new(),
            handled_rejections: Vec::new(),
            template_cache: self.template_cache.clone(),
            heap,
            atoms,
            charged_atom_bytes: self.charged_atom_bytes,
            stack: Vec::with_capacity(256),
            frames: Vec::new(),
            try_stack: Vec::new(),
            saved_args: Vec::new(),
            open_upvalues: Vec::new(),
            global: self.global,
            global_lex: self.global_lex.clone(),
            proto_epoch: self.proto_epoch,
            global_lex_epoch: self.global_lex_epoch,
            mega_cache: MegaCache::new(),
            temp_roots: Vec::new(),
            kept_alive: FastHashSet::default(),
            realm: self.realm.clone(),
            current_realm: RealmId(0),
            realms: Vec::new(),
            realm_globals: Vec::new(),
            realm_global_lex: Vec::new(),
            fn_realms: FastHashMap::default(),
            atomic_waiters: Vec::new(),
            can_block: false,
            wait_cancel: None,
            natives: self.natives.clone(),
            host_classes: self.host_classes.clone(),
            budget,
            fuel: budget.ops_remaining,
            stress_gc: false,
            has_proxies: self.has_proxies,
            has_deferred_ns: self.has_deferred_ns,
            index_guards: self.index_guards,
            proxy_depth: 0,
            native_depth: 0,
            native_stack_base: 0,
            native_new_target: JsValue::UNDEFINED,
            typed_length_once: None,
            last_exception: JsValue::UNDEFINED,
            compile_strings_hook: None,
            clock_hook: None,
            timezone_offset_east_minutes: 0,
            timezone_iana: None,
            safari_compat: false,
            console_hook: None,
            console_lines: Vec::new(),
            rng_state: 0x9E37_79B9_7F4A_7C15,
            join_stack: Vec::new(),
            empty_str: self.empty_str,
            ascii_chars: self.ascii_chars,
            small_int_strs: self.small_int_strs,
            json_no_tojson_epoch: 0,
            json_no_tojson_realm: RealmId(0),
            regexp_scratch: Default::default(),
        }
    }
}

thread_local! {
    static DEFAULT_TEMPLATE: RefCell<Option<VmTemplate>> = const { RefCell::new(None) };
}

/// Creates a fresh `Vm` by cloning the thread-local pristine post-`builtins::install`
/// template (bootstrapping it lazily on first call per thread).
pub(crate) fn new_from_default_template(budget: JsBudget) -> Vm {
    DEFAULT_TEMPLATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some(tmpl) = guard.as_ref() {
            return tmpl.instantiate(budget);
        }
        let cold = Vm::new_cold(JsBudget::default());
        let tmpl = VmTemplate::capture(&cold).expect("pristine Vm must be capturable");
        let vm = tmpl.instantiate(budget);
        *guard = Some(tmpl);
        vm
    })
}
