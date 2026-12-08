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
use crate::gc::{AccessorPair, BitSet, GcHeap, GcScratch, Marks, Upvalue};
use crate::ic::{IcSite, MegaCache};
use crate::js_string::JsString;
use crate::object::{HostClassDef, JsObject, ObjectKind};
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
        ObjectKind::Array { elements, len, length_writable } => ObjectKind::Array {
            elements: elements.clone(),
            len: *len,
            length_writable: *length_writable,
        },
        ObjectKind::NativeFn { func, name, length, is_ctor } => ObjectKind::NativeFn {
            func: *func,
            name: *name,
            length: *length,
            is_ctor: *is_ctor,
        },
        ObjectKind::Closure { field_init, func, upvalues, home_object, is_arrow } => ObjectKind::Closure {
            field_init: *field_init,
            func: *func,
            upvalues: upvalues.clone(),
            home_object: *home_object,
            is_arrow: *is_arrow,
        },
        ObjectKind::BoundFn { target, bound_this, bound_args } => ObjectKind::BoundFn {
            target: *target,
            bound_this: *bound_this,
            bound_args: bound_args.clone(),
        },
        ObjectKind::Arguments { map } => ObjectKind::Arguments { map: map.clone() },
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
        ObjectKind::ArrayBuffer { data, detached } => {
            ObjectKind::ArrayBuffer { data: data.clone(), detached: *detached }
        }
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
        ObjectKind::ArrayIterator { target, index, kind } => {
            ObjectKind::ArrayIterator { target: *target, index: *index, kind: *kind }
        }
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

fn clone_objects(src: &[Option<JsObject>]) -> Option<Vec<Option<JsObject>>> {
    let mut out = Vec::with_capacity(src.len());
    for slot in src {
        match slot {
            Some(obj) => out.push(Some(clone_js_object(obj)?)),
            None => out.push(None),
        }
    }
    Some(out)
}

/// Captured snapshot of a pristine idle `Vm` heap & realm state.
///
/// `!Send`/`!Sync` by design: kept in per-thread storage so immutable `Rc`s
/// never cross thread boundaries without atomic refcount overhead.
pub struct VmTemplate {
    objects: Vec<Option<JsObject>>,
    free_objects: Vec<u32>,
    alloc_objects: BitSet,
    strings: Vec<Option<JsString>>,
    free_strings: Vec<u32>,
    alloc_strings: BitSet,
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
        let objects = clone_objects(&vm.heap.objects)?;
        // Flatten any unflattened ropes in the source heap before cloning so
        // every cloned realm starts with `has_ropes == false`.
        if vm.heap.has_ropes {
            for s in vm.heap.strings.iter().flatten() {
                let _ = s.as_rc(&vm.heap.strings);
            }
        }
        Some(VmTemplate {
            objects,
            free_objects: vm.heap.free_objects.clone(),
            alloc_objects: vm.heap.alloc_objects.clone(),
            strings: vm.heap.strings.clone(),
            free_strings: vm.heap.free_strings.clone(),
            alloc_strings: vm.heap.alloc_strings.clone(),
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
            shapes: vm.heap.shapes.clone(),
            ill_formed: vm.heap.ill_formed.clone(),
            allocated_bytes: vm.heap.allocated_bytes,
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
            free_objects: self.free_objects.clone(),
            alloc_objects: self.alloc_objects.clone(),
            strings: self.strings.clone(),
            free_strings: self.free_strings.clone(),
            alloc_strings: self.alloc_strings.clone(),
            has_ropes: false,
            bigints: self.bigints.clone(),
            free_bigints: self.free_bigints.clone(),
            alloc_bigints: self.alloc_bigints.clone(),
            upvalues: self.upvalues.clone(),
            free_upvalues: self.free_upvalues.clone(),
            alloc_upvalues: self.alloc_upvalues.clone(),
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
            next_gc_threshold: 0,
            gc_needed: false,
            gc_runs: 0,
            pending_registries: Vec::new(),
            resizable: Default::default(),
            immutable: Default::default(),
            shared: Default::default(),
            detach_keys: Default::default(),
            ill_formed: self.ill_formed.clone(),
        };
        heap.update_gc_threshold(budget.max_heap_bytes);
        Vm {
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
