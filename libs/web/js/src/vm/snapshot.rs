#![forbid(unsafe_code)]
//! Pristine `Vm` snapshot template (`Slice 7a`).
//!
//! Captures a clean, idle `Vm` (post-`builtins::install`, or post-harness in
//! Test262 workers) and clones it into completely isolated `Vm` instances with
//! **zero shared mutable state** (`ic_tables`, `objects`, `shapes`, `atoms`,
//! `global_lex` are isolated). The frozen shape table and atom storage
//! detach on write. Immutable strings, bytecode and regular expressions
//! may also be shared.

use crate::atom::{Atom, AtomTable};
use crate::bigint::JsBigInt;
use crate::bytecode::{FunctionBytecode, JsBudget};
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::gc::{AccessorPair, BitSet, GcHeap, Upvalue, ROPE_NODE_BYTES};
use crate::ic::IcSite;
use crate::js_string::JsString;
use crate::object_data::ArrayStorage;
use crate::object::{ClosureData, HostClassDef, JsObject, ObjectKind};
use crate::paged_arena::PagedArena;
use crate::shape::ShapeTable;
use crate::value::{FuncId, ObjId, StrId};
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
        ObjectKind::Closure { inline, func, slots } => ObjectKind::Closure { inline: *inline, func: *func, slots: *slots },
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
    arrays: PagedArena<ArrayStorage>,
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
    immutable_protos: FastHashSet<ObjId>,
    always_extensible: FastHashSet<ObjId>,
    global_lex: GlobalLexTable,
    default_locale: &'static str,
    proto_epoch: u64,
    global_epoch: u64,
    error_stack_key: Atom,
    realm: Realm,
    natives: Vec<NativeCallback>,
    host_classes: Vec<HostClassDef>,
    has_proxies: bool,
    has_proxy_proto: bool,
    has_deferred_ns: bool,
    index_guards: bool,
    empty_str: StrId,
    ascii_chars: [StrId; 128],
    small_int_strs: [StrId; 256],
    /// The source heap's pacing (`gc_pacing.rs`), lazy-function and code-cache settings.
    live_after_gc: usize,
    next_gc_threshold: usize,
    gc_needed: bool,
    lazy_functions: bool,
    code_cache: crate::code_cache::CodeCacheChoice,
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
        let shapes = vm.heap.shapes.snapshot();
        // `Shape::clone` drops lazy lookup maps so the template starts lean;
        // keep `allocated_bytes` and `table_bytes` honest to the cloned tables.
        let omitted = vm.heap.shapes.live_bytes().saturating_sub(shapes.live_bytes()) + heap.ctor_cache.bytes();
        let table_bytes = vm.heap.table_bytes.saturating_sub(omitted);
        let allocated_bytes = vm.heap.allocated_bytes.saturating_sub(omitted).saturating_add(rope_growth);
        if rope_growth > 0 && allocated_bytes > vm.budget.max_heap_bytes {
            return None;
        }
        let objects = clone_objects(&vm.heap.objects)?;
        let strings = heap.strings.clone_with(|s| {
            let _ = s.as_str(heap);
            s.flattened_clone(&heap.ropes)
        });
        Some(VmTemplate {
            objects,
            alloc_objects: vm.heap.alloc_objects.clone(),
            strings,
            alloc_strings: vm.heap.alloc_strings.clone(),
            arrays: heap.arrays.clone_with(ArrayStorage::clone),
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
            immutable_protos: vm.immutable_protos.clone(),
            always_extensible: vm.always_extensible.clone(),
            global_lex: vm.global_lex.clone(),
            default_locale: vm.default_locale,
            proto_epoch: vm.proto_epoch,
            global_epoch: vm.global_epoch,
            error_stack_key: vm.error_stack_key,
            realm: vm.realm.clone(),
            natives: vm.natives.clone(),
            host_classes: vm.host_classes.clone(),
            has_proxies: vm.has_proxies,
            has_proxy_proto: vm.has_proxy_proto,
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
            code_cache: vm.heap.code_cache.clone(),
        })
    }

    /// Instantiates a fresh, completely isolated `Vm` from this template.
    pub(crate) fn instantiate(&self, budget: JsBudget) -> Vm {
        let mut heap = GcHeap {
            objects: clone_objects(&self.objects).expect("template objects are clonable").into(),
            alloc_objects: self.alloc_objects.clone(),
            strings: self.strings.clone_with(JsString::clone),
            alloc_strings: self.alloc_strings.clone(),
            arrays: self.arrays.clone_with(ArrayStorage::clone).into(),
            closures: self.closures.clone_with(ClosureData::clone).into(),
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
            allocated_bytes: self.allocated_bytes,
            table_bytes: self.table_bytes,
            live_after_gc: self.live_after_gc,
            lazy_functions: self.lazy_functions,
            code_cache: self.code_cache.clone(),
            ill_formed: self.ill_formed.clone(),
            ..GcHeap::with_shapes(self.shapes.instantiate())
        };
        // The source's garbage is the clone's too: the clone collects it
        // when the source would have, within its own budget.
        let cap = budget.max_heap_bytes.max(heap.allocated_bytes.saturating_add(1));
        heap.next_gc_threshold = self.next_gc_threshold.min(cap);
        heap.gc_needed = self.gc_needed || heap.allocated_bytes >= heap.next_gc_threshold;
        if heap.gc_needed {
            heap.safepoint_threshold.set(u32::MAX);
        }
        let mut vm = Vm {
            template_cache: self.template_cache.clone(),
            charged_atom_bytes: self.charged_atom_bytes,
            global_lex: self.global_lex.clone(),
            proto_epoch: self.proto_epoch,
            global_epoch: self.global_epoch,
            error_stack_key: self.error_stack_key,
            immutable_protos: self.immutable_protos.clone(),
            always_extensible: self.always_extensible.clone(),
            natives: self.natives.clone(),
            host_classes: self.host_classes.clone(),
            has_proxies: self.has_proxies,
            has_proxy_proto: self.has_proxy_proto,
            has_deferred_ns: self.has_deferred_ns,
            index_guards: self.index_guards,
            default_locale: self.default_locale,
            ..Vm::from_realm(heap, self.atoms.clone(), self.global, self.realm.clone(),
                (self.empty_str, self.ascii_chars, self.small_int_strs), budget)
        };
        if !budget.enable_shared_array_buffer {
            vm.set_shared_array_buffer_exposed(false);
        }
        vm
    }
}

/// What this thread has made so far of the pristine post-`builtins::install` realm.
enum Pristine {
    Unused,
    /// The first `Vm`, made ahead of its need ([`prepare`]).
    Prepared(Box<Vm>),
    /// One `Vm`, made directly: many threads never need another.
    Once,
    Template(VmTemplate),
}

thread_local! {
    static PRISTINE: RefCell<Pristine> = const { RefCell::new(Pristine::Unused) };
}

fn default_template() -> VmTemplate {
    VmTemplate::capture(&Vm::new_cold(JsBudget::default())).expect("pristine Vm must be capturable")
}

/// Whether the thread's next `Vm` installs the built-ins, which [`prepare`] does ahead.
pub(crate) fn is_unprepared() -> bool {
    PRISTINE.with_borrow(|pristine| matches!(pristine, Pristine::Unused | Pristine::Once))
}

/// Makes the thread's first `Vm` now, or the template of its later ones, for
/// [`new_from_default_template`] to hand out.
pub(crate) fn prepare() {
    PRISTINE.with_borrow_mut(|pristine| match pristine {
        Pristine::Unused => *pristine = Pristine::Prepared(Box::new(Vm::new_cold(JsBudget::default()))),
        Pristine::Once => *pristine = Pristine::Template(default_template()),
        Pristine::Prepared(_) | Pristine::Template(_) => {}
    });
}

/// Creates a fresh `Vm`: the thread's first directly or as [`prepare`]d, and each later one as a
/// clone of the template the second captures.
pub(crate) fn new_from_default_template(budget: JsBudget) -> Vm {
    PRISTINE.with(|cell| {
        let mut pristine = cell.borrow_mut();
        match &*pristine {
            Pristine::Unused | Pristine::Prepared(_) => {
                let mut vm = match std::mem::replace(&mut *pristine, Pristine::Once) {
                    Pristine::Prepared(vm) => *vm,
                    _ => Vm::new_cold(budget),
                };
                (vm.budget, vm.fuel) = (budget, budget.ops_remaining);
                vm.heap.update_gc_threshold(budget.max_heap_bytes);
                if !budget.enable_shared_array_buffer {
                    vm.set_shared_array_buffer_exposed(false);
                }
                // As a clone starts: what the built-ins asked for is done with.
                vm.heap.safepoint_threshold.set(if vm.safepoint_needed() { u32::MAX } else { 0 });
                vm
            }
            Pristine::Once => {
                let tmpl = default_template();
                let vm = tmpl.instantiate(budget);
                *pristine = Pristine::Template(tmpl);
                vm
            }
            Pristine::Template(tmpl) => tmpl.instantiate(budget),
        }
    })
}

#[cfg(test)]
mod tests {
    use crate::{JsBudget, JsRuntime};

    #[test]
    fn the_first_realm_of_a_thread_is_like_the_later_ones() {
        // A thread of its own has made no realm yet.
        std::thread::spawn(|| {
            let open = JsBudget::default();
            // The last has less room than the built-ins take.
            for (budget, runs) in [(open, true), (JsBudget { enable_shared_array_buffer: false, ..open }, true),
                (JsBudget { max_heap_bytes: 1 << 16, ..open }, false)] {
                let seen: Vec<_> = (0..4).map(|i| {
                    // Cold, made ahead, by a template made ahead, then by the same one.
                    if i < 2 { super::PRISTINE.set(super::Pristine::Unused); }
                    assert_eq!(JsRuntime::next_is_unprepared(), i < 3);
                    if i > 0 { JsRuntime::prepare_next(); }
                    let mut rt = JsRuntime::with_budget(budget);
                    let pending = rt.vm.heap.safepoint_threshold.get();
                    let names = rt.eval("Object.getOwnPropertyNames(globalThis).join() + typeof SharedArrayBuffer", "a.js")
                        .map(|names| rt.vm.str_of(names.as_str_id().unwrap()).to_owned()).map_err(|e| format!("{e:?}"));
                    (pending, rt.vm.budget.max_heap_bytes, names)
                }).collect();
                assert_eq!(seen[0], seen[1]);
                assert_eq!(seen[1], seen[2]);
                assert_eq!(seen[2], seen[3]);
                assert_eq!(seen[0].2.is_ok(), runs);
            }
        }).join().unwrap();
    }
}
