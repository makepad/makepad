#![forbid(unsafe_code)]
//! The virtual machine: state, calls, safepoints and the interpreter loop.

use crate::atom::{Atom, AtomTable};
use crate::bytecode::{ConstEntry, FuncKind, FunctionBytecode, JsBudget, Op};
use crate::error::{ErrorKind, JsException, JsResult};
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::gc::{GcHeap, HostTraceHook, Upvalue};
use crate::object::{HostClassDef, NativeFnId, ObjectKind, PropFlags, SlotValue};
use crate::shape::ShapeTable;
use crate::value::{f64_to_int32, FuncId, JsValue, ObjId, ShapeId, StrId, UpvalueId, TYPEOF_NAMES};
use std::ops::{Deref, DerefMut};
use std::rc::Rc;

pub use realm::GlobalLexTable;

/// A native function: `(context, this, arguments) -> result`.
pub type NativeCallback = fn(&mut JsContext<'_>, JsValue, &[JsValue]) -> Result<JsValue, JsException>;

/// Receives `console` output: the level (`log`, `warn`, ...) and the line.
pub type ClockHook = Box<dyn FnMut() -> f64>;

/// Host permission and source conversion for eval and dynamic function construction.
pub type CompileStringsHook = fn(&mut JsContext<'_>, JsValue, &'static str, bool) -> JsResult<Option<StrId>>;

pub type ConsoleHook = Box<dyn FnMut(&str, &str)>;

#[derive(Clone, Copy, Debug)]
pub struct TryEntry {
    pub handler_pc: u32,
    pub stack_len: u32,
    pub is_finally: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Normal,
    Generator(ObjId),
    Async { promise: ObjId, caller_waiting: bool },
    AsyncGenerator(ObjId),
}

pub struct CallFrame {
    pub kind: FrameKind,
    pub func: FuncId,
    pub closure: ObjId,
    pub caller_realm: realm::RealmId,
    pub is_construct: bool,
    pub pc: u32,
    /// Index in `vm.stack` of the first argument; the callee and `this`
    /// slots sit just below it.
    pub base: u32,
    /// Watermark in `vm.try_stack` on frame entry.
    pub try_base: u32,
    /// Start index in `vm.saved_args` (`u32::MAX` when this frame kept no args).
    pub args_start: u32,
    pub args_len: u32,
    pub this_val: JsValue,
    pub new_target: JsValue,
}

const _: () = assert!(std::mem::size_of::<CallFrame>() <= 56);

/// The last successful built-in RegExp match, behind the legacy static
/// properties (`RegExp.$1`, `RegExp.lastMatch`, ...).
#[derive(Clone)]
pub struct LegacyMatch {
    /// What `RegExp.input` reads; script may replace it.
    pub input: StrId,
    /// The matched string, which `spans` index in UTF-16 units.
    pub text: StrId,
    /// 0 is the match and 1..=9 the groups; a pattern with more groups adds
    /// its last one (`RegExp.lastParen`).
    pub spans: Vec<Option<(u32, u32)>>,
}

/// The intrinsic objects every script shares.
#[derive(Clone)]
pub struct Realm {
    pub regexp_last: Option<LegacyMatch>,
    /// False after a match by a RegExp with another prototype (a subclass).
    pub regexp_legacy_valid: bool,
    /// `%TypedArray%`'s built-in `@@species` getter, and the constructors by kind.
    pub typed_species: ObjId,
    pub typed_ctors: [ObjId; 12],
    /// `%WeakRef.prototype%` and `%FinalizationRegistry.prototype%`.
    pub weak_protos: [ObjId; 2],
    /// The job that calls a FinalizationRegistry's cleanup callback.
    pub registry_cleanup_fn: ObjId,
    /// `%IteratorHelperPrototype%`, `%WrapForValidIteratorPrototype%` and `%Iterator%`.
    pub iterator_intrinsics: [ObjId; 3],
    /// The private key an error keeps its stack trace under: internal
    /// data, read by `get Error.prototype.stack`.
    pub error_stack_key: Atom,
    /// The `Intl` prototypes, indexed as `IntlData`.
    pub intl_protos: [ObjId; 12],
    /// The `Intl` constructors that check `OrdinaryHasInstance` for legacy `FallbackSymbol` (`NumberFormat`, `DateTimeFormat`).
    pub intl_ctors: [ObjId; 2],
    /// Per-realm `%Intl%.[[FallbackSymbol]]` (`Symbol("IntlLegacyConstructedSymbol")`).
    pub intl_fallback_symbol: Atom,
    /// The `Temporal` prototypes (`Instant..ZonedDateTime`).
    pub temporal_protos: [ObjId; 8],
    /// The natives behind every bound `NumberFormat` `format`, `Collator` `compare`, and `DateTimeFormat` `format`.
    pub intl_bound: [ObjId; 3],
    /// The fulfilled and rejected continuations of a native async task.
    pub async_steps: [ObjId; 2],
    /// `%DisposableStack.prototype%` and `%AsyncDisposableStack.prototype%`.
    pub disposable_protos: [ObjId; 2],
    pub iter_result_fn: ObjId,
    /// Closes the sync iterator `this` and throws its argument on.
    pub iter_close_fn: ObjId,
    pub gen_proto: ObjId,
    pub async_gen_proto: ObjId,
    pub async_iterator_proto: ObjId,
    pub async_from_sync_proto: ObjId,
    pub regexp_proto: ObjId,
    pub regexp_iter_proto: ObjId,
    pub regexp_ctor: ObjId,
    pub regexp_exec: ObjId,
    pub promise_proto: ObjId,
    pub promise_ctor: ObjId,
    pub capability_executor: ObjId,
    pub collection_protos: [ObjId; 4],
    pub collection_iter_protos: [ObjId; 2],
    pub iterator_proto: ObjId,
    pub array_iter_proto: ObjId,
    pub string_iter_proto: ObjId,
    pub buffer_proto: ObjId,
    /// `%ArrayBuffer%`, for the species check of `slice`.
    pub buffer_ctor: ObjId,
    pub shared_buffer_proto: ObjId,
    pub shared_buffer_ctor: ObjId,
    pub shadow_realm_proto: ObjId,
    pub abstract_module_source_ctor: ObjId,
    pub abstract_module_source_proto: ObjId,
    pub data_view_proto: ObjId,
    pub typed_protos: [ObjId; 12],
    /// `%TypedArray%`
    pub typed_array_ctor: ObjId,
    /// The `Array.prototype` functions behind `%TypedArray%.prototype`'s
    /// generic methods.
    pub typed_generics: [ObjId; 19],
    /// `%Array%` and its built-in `@@species` getter.
    pub array_ctor: ObjId,
    pub array_species: ObjId,
    pub date_proto: ObjId,
    pub array_values: ObjId,
    pub eval_fn: ObjId,
    /// `%ThrowTypeError%`: the frozen poison accessor of strict
    /// `arguments.callee` and `Function.prototype.{caller,arguments}`.
    pub throw_type_error: ObjId,
    /// Interned `"caller"` atom for fast legacy sloppy-caller dispatch.
    pub caller_atom: Atom,
    /// `%Object%`, for `new.target` checks in subclass construction.
    pub object_ctor: ObjId,
    /// The one `parseInt` / `parseFloat` shared by the global and `Number`.
    pub parse_int_fn: ObjId,
    pub parse_float_fn: ObjId,
    pub object_proto: ObjId,
    pub function_proto: ObjId,
    /// `%Function%`, and the prototypes of generator, async and async
    /// generator functions.
    pub function_ctor: ObjId,
    pub gen_fn_proto: ObjId,
    pub async_fn_proto: ObjId,
    pub async_gen_fn_proto: ObjId,
    pub array_proto: ObjId,
    pub string_proto: ObjId,
    pub number_proto: ObjId,
    pub boolean_proto: ObjId,
    pub symbol_proto: ObjId,
    pub bigint_proto: ObjId,
    /// Indexed by `ErrorKind`.
    pub error_protos: [ObjId; 9],
    /// Shape of a function object: `length`, `name`.
    pub fn_shape: ShapeId,
    /// Shape of a constructor function: `length`, `name`, `prototype`.
    pub ctor_shape: ShapeId,
    /// Prebuilt shape of a materialized function `.prototype` object (`constructor`).
    pub ctor_proto_shape: ShapeId,
    /// Prebuilt shape of a `RegExp` instance (`lastIndex`).
    pub regexp_shape: ShapeId,
    /// Prebuilt shape of a `RegExp.prototype.exec` result array (`index`, `input`, `groups`).
    pub regexp_match_shape: ShapeId,
    /// The strings `typeof` answers with, indexed as `TYPEOF_NAMES`.
    pub typeof_names: [JsValue; 8],
}

/// Native calls nested inside each other (a callback calling a built-in that
/// calls a callback ...) before the engine reports a stack overflow.
pub(crate) const MAX_NATIVE_DEPTH: usize = 48;

/// Native stack a host entry may use before a call from native code (a
/// getter, a conversion, a callback) reports a stack overflow instead. An
/// optimised build stays far below it at the deepest script recursion; an
/// unoptimised one, whose frames are several times larger, reaches it
/// before a 2 MB thread stack runs out.
pub(crate) const MAX_NATIVE_STACK_BYTES: usize = 1 << 20;

pub struct Vm {
    jit_backend: Option<std::sync::Arc<dyn crate::jit::JsJitBackend>>,
    pub modules: Vec<crate::module::ModuleRecord>,
    pub module_hooks: Option<crate::module::ModuleHooks>,
    pub typed_import_hook: Option<crate::module::TypedImportHook>,
    pub deferred_import_hook: Option<crate::module::DeferredImportHook>,
    pub source_import_hook: Option<crate::module::SourceImportHook>,
    pub attributed_import_hook: Option<crate::module::AttributedImportHook>,
    pub(crate) module_eval_cb: Option<ObjId>,
    pub(crate) async_eval_seq: u64,
    pub(crate) microtasks: std::collections::VecDeque<crate::builtins::promise::Microtask>,
    /// Promises rejected with no handler, not yet taken by the host.
    pub(crate) unhandled_rejections: Vec<(ObjId, JsValue)>,
    /// Reported-unhandled promises that got a handler later.
    pub(crate) handled_rejections: Vec<(ObjId, JsValue)>,
    pub template_cache: FastHashMap<(FuncId, u32), ObjId>,
    pub heap: GcHeap,
    pub atoms: AtomTable,
    charged_atom_bytes: usize,
    pub stack: Vec<JsValue>,
    pub frames: Vec<CallFrame>,
    /// Flat exception-handler stack shared across all active `CallFrame`s.
    pub try_stack: Vec<TryEntry>,
    /// Flat saved-arguments arena for sloppy / `uses_arguments` frames.
    pub saved_args: Vec<JsValue>,
    /// Open upvalues, ordered by the stack slot they alias.
    pub open_upvalues: Vec<(usize, UpvalueId)>,
    pub global: ObjId,
    /// Script-level `let`/`const`/`class` bindings: dense table indexed by Atom.
    pub global_lex: GlobalLexTable,
    /// Monotonic counter bumped whenever any `OBJ_FLAG_IS_PROTO` object undergoes
    /// a shape, prototype, accessor, delete, or lock mutation.
    pub(crate) proto_epoch: u64,
    /// Monotonic counter bumped whenever `global_lex` adds, clears, or swaps bindings.
    pub(crate) global_lex_epoch: u32,
    /// VM-wide 1024-entry direct-mapped cache for megamorphic own-data property sites.
    pub(crate) mega_cache: crate::ic::MegaCache,
    /// Values native code holds across calls back into script. Truncated
    /// when the native function that pushed them returns.
    pub temp_roots: Vec<JsValue>,
    /// `KeepDuringJob`: the targets a WeakRef was made for or gave out in
    /// the running job. A root until the job ends.
    pub(crate) kept_alive: FastHashSet<JsValue>,
    pub realm: Realm,
    pub(crate) current_realm: realm::RealmId,
    pub(crate) realms: Vec<Option<Realm>>,
    pub(crate) realm_globals: Vec<ObjId>,
    pub(crate) realm_global_lex: Vec<Option<GlobalLexTable>>,
    pub(crate) fn_realms: FastHashMap<ObjId, realm::RealmId>,
    /// Pending `Atomics.waitAsync` waiters for this VM.
    pub(crate) atomic_waiters: Vec<crate::builtins::shared_buffer::PendingAsyncWaiter>,
    /// Whether `Atomics.wait` is allowed to block this agent (`[[CanBlock]]`).
    pub(crate) can_block: bool,
    /// Optional cancellation flag checked by blocking `Atomics.wait` loops.
    pub(crate) wait_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub natives: Vec<NativeCallback>,
    pub host_classes: Vec<HostClassDef>,
    pub budget: JsBudget,
    /// Safepoints left in the current entry from the host.
    pub fuel: u64,
    pub stress_gc: bool,
    pub has_proxies: bool,
    pub has_deferred_ns: bool,
    /// Set once any object has an index-keyed property that is an accessor
    /// or not writable. Until then no prototype can intercept an element
    /// write, and the array fast paths skip their prototype-chain check.
    pub(crate) index_guards: bool,
    pub proxy_depth: usize,
    pub native_depth: usize,
    /// Where the native stack stood at the host's entry.
    pub(crate) native_stack_base: usize,
    /// `new.target` of the running native constructor call.
    pub native_new_target: JsValue,
    /// The typed array whose next `length_of` is its [[ArrayLength]]: set
    /// by a `%TypedArray%.prototype` method that runs `Array.prototype`'s.
    pub typed_length_once: Option<ObjId>,
    pub last_exception: JsValue,
    pub compile_strings_hook: Option<CompileStringsHook>,
    pub clock_hook: Option<ClockHook>,
    pub(crate) safari_compat: bool,
    pub(crate) timezone_iana: Option<crate::builtins::intl::tz_rules::TzRecord>,
    pub timezone_offset_east_minutes: i32,
    pub console_hook: Option<ConsoleHook>,
    pub console_lines: Vec<String>,
    pub rng_state: u64,
    /// Arrays `Array.prototype.join` is in the middle of (cycle guard).
    pub join_stack: Vec<ObjId>,
    /// Permanent rooted string caches (`Slice 5`): `""`, ASCII 1-char, and `"0".."255"`.
    pub(crate) empty_str: StrId,
    pub(crate) ascii_chars: [StrId; 128],
    pub(crate) small_int_strs: [StrId; 256],
    /// Lazily verified `(proto_epoch, realm)` where neither `Object.prototype`
    /// nor `Array.prototype` has a `toJSON` property (`Slice 6`).
    pub(crate) json_no_tojson_epoch: u64,
    pub(crate) json_no_tojson_realm: realm::RealmId,
    /// Reusable RegExp execution scratch buffers (`Slice 6`).
    pub(crate) regexp_scratch: crate::regexp::exec::RegExpScratch,
}

/// What a native function sees: the VM plus the host's GC hook for the
/// duration of one entry from the host.
pub struct JsContext<'a> {
    pub vm: &'a mut Vm,
    pub host: Option<&'a mut dyn HostTraceHook>,
}

impl<'a> JsContext<'a> {
    /// A context over `vm` for one entry from the host.
    pub fn new(vm: &'a mut Vm, host: Option<&'a mut (dyn HostTraceHook + '_)>) -> Self {
        // Shortens the trait object's own lifetime to the borrow's.
        let host: Option<&'a mut (dyn HostTraceHook + 'a)> = match host {
            Some(h) => Some(h),
            None => None,
        };
        JsContext { vm, host }
    }
}

impl Deref for JsContext<'_> {
    type Target = Vm;
    fn deref(&self) -> &Vm {
        self.vm
    }
}

impl DerefMut for JsContext<'_> {
    fn deref_mut(&mut self) -> &mut Vm {
        self.vm
    }
}

impl Vm {
    pub fn jit_backend(&self) -> Option<&std::sync::Arc<dyn crate::jit::JsJitBackend>> {
        self.jit_backend.as_ref()
    }

    /// Remaining native recursion allowance from the current host entry, shared
    /// by the interpreter's call guard and the native helper dispatch.
    #[inline]
    pub fn native_stack_remaining(&self) -> usize {
        let marker = 0u8;
        let used = self.native_stack_base.saturating_sub(std::hint::black_box(&marker) as *const u8 as usize);
        MAX_NATIVE_STACK_BYTES.saturating_sub(used)
    }

    pub(crate) fn hot_function(
        &mut self, id: FuncId, code: &Rc<FunctionBytecode>,
    ) -> Option<std::sync::Arc<dyn crate::jit::JsJitFunc>> {
        let backend = self.jit_backend.as_deref()?;
        self.heap.hot_function(id, code, backend, self.budget.max_heap_bytes)
    }

    pub fn jit_table_bytes(&self) -> usize {
        self.heap.jit_table_bytes()
    }

    pub fn set_jit_backend(&mut self, backend: Option<std::sync::Arc<dyn crate::jit::JsJitBackend>>) {
        if matches!((&self.jit_backend, &backend), (Some(a), Some(b)) if std::sync::Arc::ptr_eq(a, b)) {
            return;
        }
        self.heap.clear_jit_slots();
        self.jit_backend = backend;
    }

    pub fn freeze_object(&mut self, obj: ObjId) { crate::builtins::object::lock(self, obj, true); }

    pub(crate) fn local_offset_east_minutes_at(&self, epoch_ms: f64) -> i32 {
        if let Some(zone) = self.timezone_iana.filter(|_| epoch_ms.is_finite()) {
            let ns = (epoch_ms.trunc() as i128).saturating_mul(1_000_000);
            crate::builtins::intl::tz_rules::offset_and_dst_at(zone, ns).0 / 60
        } else {
            self.timezone_offset_east_minutes
        }
    }

    pub(crate) fn local_wall_to_utc_ms(&self, wall_ms: f64) -> f64 {
        if !wall_ms.is_finite() { return f64::NAN; }
        let offset = f64::from(self.local_offset_east_minutes_at(wall_ms));
        let estimate = wall_ms - offset * 60_000.0;
        wall_ms - f64::from(self.local_offset_east_minutes_at(estimate)) * 60_000.0
    }

    fn alloc_realm_shell(
        heap: &mut GcHeap,
        fn_shape: ShapeId,
        ctor_shape: ShapeId,
        ctor_proto_shape: ShapeId,
        regexp_shape: ShapeId,
        regexp_match_shape: ShapeId,
        typeof_names: [JsValue; 8],
    ) -> (ObjId, Realm) {
        let array_proto_data =
            heap.alloc_array_data(crate::object::ArrayData { elements: Vec::new(), len: 0, length_writable: true });
        let mut alloc = |proto: Option<ObjId>, kind: ObjectKind| {
            if let Some(p) = proto {
                heap.obj_mut(p).shape_flags |= crate::object_slots::OBJ_FLAG_IS_PROTO;
            }
            // The empty `Array.prototype` is packed, as `alloc_array` marks it.
            let packed = matches!(kind, ObjectKind::Array(_));
            let id = heap.alloc_object(crate::object::JsObject::new(proto, kind));
            if packed {
                heap.obj_mut(id).shape_flags |= crate::object_slots::OBJ_FLAG_DENSE_PACKED;
            }
            id
        };
        let object_proto = alloc(None, ObjectKind::Ordinary);
        let function_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let array_proto =
            alloc(Some(object_proto), ObjectKind::Array(array_proto_data));
        let string_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let number_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let boolean_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let symbol_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let bigint_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let error_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let mut error_protos = [error_proto; 9];
        for p in error_protos.iter_mut().skip(1) {
            *p = alloc(Some(error_proto), ObjectKind::Ordinary);
        }
        let global = alloc(Some(object_proto), ObjectKind::Ordinary);
        let iterator_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let regexp_proto = alloc(Some(object_proto), ObjectKind::Ordinary);
        let regexp_iter_proto = alloc(Some(iterator_proto), ObjectKind::Ordinary);
        let array_iter_proto = alloc(Some(iterator_proto), ObjectKind::Ordinary);
        let string_iter_proto = alloc(Some(iterator_proto), ObjectKind::Ordinary);
        let collection_protos = std::array::from_fn(|_| alloc(Some(object_proto), ObjectKind::Ordinary));
        let collection_iter_protos = std::array::from_fn(|_| alloc(Some(iterator_proto), ObjectKind::Ordinary));
        heap.obj_mut(array_proto).shape_flags |= crate::object_slots::OBJ_FLAG_IS_PROTO;
        let realm = Realm {
            regexp_last: None,
            regexp_legacy_valid: true,
            typed_species: function_proto,
            typed_ctors: [function_proto; 12],
            weak_protos: [object_proto; 2],
            registry_cleanup_fn: function_proto,
            iterator_intrinsics: [object_proto; 3],
            error_stack_key: Atom::EMPTY,
            intl_protos: [object_proto; 12],
            intl_ctors: [function_proto; 2],
            intl_fallback_symbol: Atom::EMPTY,
            temporal_protos: [object_proto; 8],
            intl_bound: [function_proto; 3],
            async_steps: [function_proto; 2],
            disposable_protos: [object_proto; 2],
            iter_result_fn: function_proto,
            iter_close_fn: function_proto,
            gen_proto: object_proto,
            async_gen_proto: object_proto,
            async_iterator_proto: object_proto,
            async_from_sync_proto: object_proto,
            regexp_proto, regexp_iter_proto, regexp_ctor: function_proto, regexp_exec: function_proto,
            promise_proto: object_proto,
            promise_ctor: function_proto,
            capability_executor: function_proto,
            collection_protos,
            collection_iter_protos,
            iterator_proto,
            array_iter_proto,
            string_iter_proto,
            buffer_proto: object_proto,
            buffer_ctor: function_proto,
            shared_buffer_proto: object_proto,
            shared_buffer_ctor: function_proto,
            shadow_realm_proto: object_proto,
            abstract_module_source_ctor: function_proto,
            abstract_module_source_proto: object_proto,
            data_view_proto: object_proto,
            typed_protos: [object_proto; 12],
            typed_array_ctor: function_proto,
            typed_generics: [function_proto; 19],
            array_ctor: function_proto,
            array_species: function_proto,
            date_proto: object_proto,
            array_values: function_proto,
            eval_fn: function_proto,
            throw_type_error: function_proto,
            caller_atom: Atom::EMPTY,
            object_ctor: function_proto,
            parse_int_fn: function_proto,
            parse_float_fn: function_proto,
            object_proto,
            function_proto,
            function_ctor: function_proto,
            gen_fn_proto: function_proto,
            async_fn_proto: function_proto,
            async_gen_fn_proto: function_proto,
            array_proto,
            string_proto,
            number_proto,
            boolean_proto,
            symbol_proto,
            bigint_proto,
            error_protos,
            fn_shape,
            ctor_shape,
            ctor_proto_shape,
            regexp_shape,
            regexp_match_shape,
            typeof_names,
        };
        (global, realm)
    }

    pub fn new(budget: JsBudget) -> Vm {
        snapshot::new_from_default_template(budget)
    }

    pub(crate) fn new_cold(budget: JsBudget) -> Vm {
        let mut heap = GcHeap::new();
        let (empty_str, ascii_chars, small_int_strs) = crate::js_string::init_string_caches(&mut heap);
        let readonly = PropFlags(PropFlags::CONFIGURABLE);
        let fn_shape = heap.shapes.add(ShapeTable::ROOT, Atom::LENGTH, readonly);
        let fn_shape = heap.shapes.add(fn_shape, Atom::NAME, readonly);
        let ctor_shape = heap.shapes.add(fn_shape, Atom::PROTOTYPE, PropFlags(PropFlags::WRITABLE));
        let ctor_proto_shape = heap.shapes.add(ShapeTable::ROOT, Atom::CONSTRUCTOR, PropFlags::HIDDEN);
        let regexp_shape = heap.shapes.add(ShapeTable::ROOT, Atom::LAST_INDEX, PropFlags(PropFlags::WRITABLE));
        let ms = heap.shapes.add(ShapeTable::ROOT, Atom::INDEX, PropFlags::DEFAULT);
        let ms = heap.shapes.add(ms, Atom::INPUT, PropFlags::DEFAULT);
        let regexp_match_shape = heap.shapes.add(ms, Atom::GROUPS, PropFlags::DEFAULT);
        let typeof_names = TYPEOF_NAMES.map(|s| JsValue::from_str_id(heap.alloc_string(Rc::from(s))));
        let (global, realm) =
            Self::alloc_realm_shell(&mut heap, fn_shape, ctor_shape, ctor_proto_shape, regexp_shape, regexp_match_shape, typeof_names);
        let fuel = budget.ops_remaining;
        let mut atoms = AtomTable::new();
        atoms.safepoint_threshold = heap.safepoint_threshold.clone();
        let mut vm = Vm {
            jit_backend: None,
            heap, atoms,
            charged_atom_bytes: 0,
            stack: Vec::with_capacity(1024),
            frames: Vec::new(),
            try_stack: Vec::new(),
            saved_args: Vec::new(),
            open_upvalues: Vec::new(),
            global,
            microtasks: Default::default(),
            template_cache: FastHashMap::default(),
            global_lex: GlobalLexTable::new(),
            proto_epoch: 1,
            global_lex_epoch: 1,
            mega_cache: crate::ic::MegaCache::new(),
            temp_roots: Vec::new(),
            kept_alive: FastHashSet::default(),
            realm,
            current_realm: realm::RealmId(0),
            realms: Vec::new(),
            realm_globals: Vec::new(),
            realm_global_lex: Vec::new(),
            fn_realms: FastHashMap::default(),
            atomic_waiters: Vec::new(),
            can_block: false,
            wait_cancel: None,
            natives: Vec::new(),
            host_classes: Vec::new(),
            budget,
            fuel,
            stress_gc: false,
            has_proxies: false,
            has_deferred_ns: false,
            index_guards: false,
            modules: Vec::new(), module_hooks: None, typed_import_hook: None, deferred_import_hook: None, source_import_hook: None, attributed_import_hook: None, module_eval_cb: None, async_eval_seq: 0,
            unhandled_rejections: Vec::new(), handled_rejections: Vec::new(),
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
            empty_str,
            ascii_chars,
            small_int_strs,
            json_no_tojson_epoch: 0,
            json_no_tojson_realm: realm::RealmId(0),
            regexp_scratch: Default::default(),
        };
        crate::builtins::install(&mut vm);
        vm.charge_atoms();
        // What the built-ins install is live: no garbage for a boundary to find.
        vm.heap.live_after_gc = vm.heap.allocated_bytes;
        vm.heap.update_gc_threshold(budget.max_heap_bytes);
        vm
    }

    /// Lazily verifies once per `proto_epoch` that neither `Object.prototype`
    /// nor `Array.prototype` has a `toJSON` property and no proxies exist.
    #[inline]
    pub(crate) fn json_fast_protos_clean(&mut self) -> bool {
        if self.has_proxies || self.has_deferred_ns {
            return false;
        }
        if self.json_no_tojson_epoch == self.proto_epoch && self.json_no_tojson_realm == self.current_realm {
            return true;
        }
        self.heap.obj_mut(self.realm.object_proto).shape_flags |= crate::object_slots::OBJ_FLAG_IS_PROTO;
        self.heap.obj_mut(self.realm.array_proto).shape_flags |= crate::object_slots::OBJ_FLAG_IS_PROTO;
        let clean = !self.has_property(self.realm.object_proto, Atom::TO_JSON)
            && !self.has_property(self.realm.array_proto, Atom::TO_JSON);
        if clean {
            self.json_no_tojson_epoch = self.proto_epoch;
            self.json_no_tojson_realm = self.current_realm;
        }
        clean
    }

    #[inline]
    pub fn bump_proto_epoch(&mut self) {
        self.proto_epoch = self.proto_epoch.wrapping_add(1);
    }

    #[inline]
    pub fn bump_global_lex_epoch(&mut self) {
        self.global_lex_epoch = self.global_lex_epoch.wrapping_add(1);
    }

    fn safepoint_needed(&self) -> bool {
        self.stress_gc || self.heap.gc_needed || self.atoms.unbilled_bytes != 0
    }

    // Embedders can also set the public stress or GC request directly.
    fn arm_pending_safepoint(&self) {
        // New atoms arm the shared cell in alloc_slot. These two fields are also
        // writable by embedders, so sample them together at the native boundary.
        if self.stress_gc | self.heap.gc_needed { self.heap.safepoint_threshold.set(u32::MAX); }
    }

    /// Parser and host code can intern several names before returning to the VM.
    #[inline]
    pub(crate) fn charge_atoms(&mut self) {
        if self.atoms.unbilled_bytes != 0 {
            self.charge_atoms_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn charge_atoms_slow(&mut self) {
        self.atoms.unbilled_bytes = 0;
        let bytes = self.atoms.estimated_bytes();
        self.heap.note_alloc(bytes.saturating_sub(self.charged_atom_bytes));
        self.charged_atom_bytes = bytes;
    }

    #[inline]
    pub(crate) fn frame_args(&self, frame: &CallFrame) -> &[JsValue] {
        if frame.args_start == u32::MAX {
            &[]
        } else {
            let s = frame.args_start as usize;
            &self.saved_args[s..s + frame.args_len as usize]
        }
    }

    /// A native function object named `name`.
    pub fn new_native_fn(&mut self, name: &str, length: u16, f: NativeCallback, is_ctor: bool) -> ObjId {
        let id = NativeFnId(self.natives.len() as u32);
        self.natives.push(f);
        let atom = self.atoms.intern(name);
        let obj = self.alloc_object(
            Some(self.realm.function_proto),
            ObjectKind::NativeFn { func: id, name: atom, length, is_ctor },
        );
        let name_val = self.new_string(name);
        let fn_shape = self.realm.fn_shape;
        self.heap.obj_mut(obj).init_inline_2(fn_shape, JsValue::from_i32(length as i32), name_val);
        obj
    }

    /// The upvalue aliasing stack slot `index`, shared by every closure that
    /// captures it.
    fn capture_upvalue(&mut self, index: usize) -> UpvalueId {
        let mut at = self.open_upvalues.len();
        while at > 0 && self.open_upvalues[at - 1].0 >= index {
            if self.open_upvalues[at - 1].0 == index {
                return self.open_upvalues[at - 1].1;
            }
            at -= 1;
        }
        let id = self.heap.alloc_upvalue(Upvalue::Open(index));
        self.open_upvalues.insert(at, (index, id));
        id
    }

    /// Moves every captured variable at stack slot `from` or above off the
    /// stack.
    pub(crate) fn close_upvalues(&mut self, from: usize) {
        while let Some(&(index, id)) = self.open_upvalues.last() {
            if index < from {
                break;
            }
            self.open_upvalues.pop();
            let v = self.stack.get(index).copied().unwrap_or(JsValue::UNDEFINED);
            self.heap.set_upvalue(id, Upvalue::Closed(v));
        }
    }

    fn upvalue_id(&self, index: u16) -> UpvalueId {
        let frame = self.frames.last().expect("frame");
        self.heap.closure_data(frame.closure).expect("frame closure captured upvalues").upvalues[index as usize]
    }

    /// Emits one line of `console` output.
    pub fn console_write(&mut self, level: &str, line: &str) {
        match self.console_hook.as_mut() {
            Some(hook) => hook(level, line),
            None => self.console_lines.push(line.to_string()),
        }
    }

    /// Drops every frame and operand above the given marks (after an error
    /// crossed the host boundary).
    pub(crate) fn reset_to(&mut self, frames: usize, stack: usize) {
        if frames == 0 {
            self.try_stack.clear();
            self.saved_args.clear();
        } else if let Some(first_dropped) = self.frames.get(frames) {
            self.try_stack.truncate(first_dropped.try_base as usize);
            if let Some(first_args) = self.frames[frames..].iter().find(|f| f.args_start != u32::MAX) {
                self.saved_args.truncate(first_args.args_start as usize);
            }
        }
        self.frames.truncate(frames);
        self.close_upvalues(stack);
        self.stack.truncate(stack);
        self.temp_roots.clear();
        self.join_stack.clear();
        self.native_depth = 0;
        self.proxy_depth = 0;
    }
}

impl<'a> JsContext<'a> {
    /// Keeps `v` alive until the running native function returns.
    pub fn root(&mut self, v: JsValue) -> JsValue {
        self.vm.temp_roots.push(v);
        v
    }

    pub fn root_atom(&mut self, a: Atom) -> Atom {
        if a.as_index().is_none() {
            self.root(JsValue::private_key(a));
        }
        a
    }

    pub fn root_atoms(&mut self, atoms: &[Atom]) {
        for &a in atoms {
            self.root_atom(a);
        }
    }

    #[inline]
    pub fn root_mark(&self) -> usize {
        self.vm.temp_roots.len()
    }

    #[inline]
    pub fn root_reset(&mut self, mark: usize) {
        self.vm.temp_roots.truncate(mark);
    }

    /// A full garbage collection, here and now. Only at a safepoint: every
    /// live value must be on the VM stack, in a frame, or rooted.
    pub fn collect_garbage(&mut self) {
        let Vm {
            modules, module_eval_cb,
            microtasks, unhandled_rejections, handled_rejections,
            template_cache,
            atoms,
            heap,
            stack,
            frames,
            saved_args,
            open_upvalues,
            global,
            global_lex,
            mega_cache,
            temp_roots,
            kept_alive,
            realm,
            realms,
            realm_globals,
            realm_global_lex,
            atomic_waiters,
            native_new_target,
            last_exception,
            empty_str,
            ascii_chars,
            small_int_strs,
            ..
        } = &mut *self.vm;
        let mut roots = |t: &mut crate::gc::GcTracer<'_>| {
            t.mark_str(*empty_str);
            for &s in ascii_chars.iter() { t.mark_str(s); }
            for &s in small_int_strs.iter() { t.mark_str(s); }
            for module in modules.iter() { module.trace(t); }
            if let Some(cb) = *module_eval_cb { t.mark_obj(cb); }
            for job in microtasks.iter() {
                job.trace(t);
            }
            for &(o, v) in unhandled_rejections.iter().chain(handled_rejections.iter()) {
                t.mark_obj(o);
                t.mark_value(v);
            }
            for v in stack.iter().chain(saved_args.iter()).chain(temp_roots.iter()).chain(kept_alive.iter()) {
                t.mark_value(*v);
            }
            if let Some(last) = &realm.regexp_last {
                t.mark_str(last.input);
                t.mark_str(last.text);
            }
            for f in frames.iter() {
                match f.kind {
                    FrameKind::Normal => {}
                    FrameKind::Generator(o) | FrameKind::AsyncGenerator(o) | FrameKind::Async { promise: o, .. } => {
                        t.mark_obj(o)
                    }
                }
                t.mark_func(f.func);
                t.mark_obj(f.closure);
                t.mark_value(f.this_val);
                t.mark_value(f.new_target);
            }
            for (_, id) in open_upvalues.iter() {
                t.mark_upvalue(*id);
            }
            t.mark_obj(*global);
            for &g in realm_globals.iter() {
                t.mark_obj(g);
            }
            global_lex.trace(t);
            for lex in realm_global_lex.iter().flatten() {
                lex.trace(t);
            }
            realm::mark_realm_roots(t, realm);
            for r in realms.iter().flatten() {
                if let Some(last) = &r.regexp_last {
                    t.mark_str(last.input);
                    t.mark_str(last.text);
                }
                realm::mark_realm_roots(t, r);
            }
            for w in atomic_waiters.iter() {
                t.mark_obj(w.buffer);
                t.mark_obj(w.promise);
            }
            t.mark_value(*native_new_target);
            t.mark_value(*last_exception);
        };
        let host: Option<&mut dyn HostTraceHook> = match &mut self.host {
            Some(h) => Some(&mut **h),
            None => None,
        };
        heap.collect(atoms, template_cache, mega_cache, &mut roots, host);
        if !self.vm.fn_realms.is_empty() {
            let heap = &self.vm.heap;
            self.vm.fn_realms.retain(|id, _| heap.is_live_obj(*id));
        }
        self.vm.heap.allocated_bytes += self.vm.microtasks.iter().map(|j| j.bytes()).sum::<usize>();
        // One cleanup job per registry with dead cells; a queued job stands.
        let pending = std::mem::take(&mut self.vm.heap.pending_registries);
        if !pending.is_empty() {
            let cleanup = self.vm.realm.registry_cleanup_fn;
            let queued: FastHashSet<JsValue> = self.vm.microtasks.iter().filter_map(|job| job.receiver_of(cleanup)).collect();
            for registry in pending.into_iter().map(JsValue::from_obj).filter(|r| !queued.contains(r)) {
                self.vm.enqueue_call(cleanup, registry, Vec::new());
            }
        }
        self.vm.charged_atom_bytes = self.vm.atoms.estimated_bytes();
        self.vm.atoms.unbilled_bytes = 0;
        // The live baseline includes the queued jobs that survived: they are
        // not new allocation for the next boundary check (`gc_pacing.rs`).
        self.vm.heap.live_after_gc = self.vm.heap.allocated_bytes;
        self.vm.heap.update_gc_threshold(self.vm.budget.max_heap_bytes);
    }

    #[cold]
    fn handle_safepoint(&mut self) -> JsResult<()> {
        self.safepoint()?;
        self.vm.heap.safepoint_threshold.set(if self.vm.safepoint_needed() { u32::MAX } else { 0 });
        Ok(())
    }

    /// The fuel and collection check of `Op::CheckFuel`.
    pub(crate) fn safepoint(&mut self) -> JsResult<()> {
        self.vm.charge_atoms();
        let aborted = self.vm.fuel & SAFEPOINT_POLL_MASK == 0 && self.vm.wait_cancel.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed));
        if self.vm.fuel == 0 || aborted { self.vm.fuel = 0; return Err(JsException::BudgetExceeded); }
        self.vm.fuel -= 1;
        if self.vm.stress_gc || self.vm.heap.gc_needed {
            self.collect_garbage();
            if self.vm.heap.total_allocated_bytes() > self.vm.budget.max_heap_bytes {
                return Err(JsException::BudgetExceeded);
            }
        }
        Ok(())
    }
}

/// The interpreter enters `safepoint` when the fuel's low bits are all zero, so it reads the abort flag (a worker's
/// `terminate()`, `JsRuntime::set_abort_flag`) every 4096 safepoints.
pub(crate) const SAFEPOINT_POLL_MASK: u64 = 0xFFF;

impl Vm {
    /// The block behind a `SharedArrayBuffer`, and every live one of this heap, to share with another agent.
    pub fn shared_block(&self, buffer: ObjId) -> Option<std::sync::Arc<crate::SharedBlock>> { self.heap.shared_block(buffer).cloned() }
    pub fn shared_buffers(&self) -> Vec<ObjId> { self.heap.shared.keys().map(|&i| ObjId(i)).collect() }
    /// Turns the fresh `ArrayBuffer` `buffer` into a `SharedArrayBuffer` over `block`, from another agent.
    pub fn adopt_shared_block(&mut self, buffer: ObjId, block: std::sync::Arc<crate::SharedBlock>) {
        self.heap.note_alloc(block.byte_len());
        if let Some(max) = block.max_byte_length() { self.heap.make_resizable(buffer, max); }
        self.set_object_kind(buffer, ObjectKind::new_array_buffer(Vec::new()));
        self.heap.set_shared_block(buffer, block);
        let proto = self.realm.shared_buffer_proto;
        self.set_object_proto(buffer, Some(proto));
    }

    /// Sets one half of an accessor property, keeping the other half.
    pub fn define_accessor(&mut self, obj: ObjId, key: Atom, f: ObjId, is_getter: bool, flags: PropFlags) {
        let (mut get, mut set) = match self.get_own(obj, key) {
            Some((SlotValue::Accessor { get, set }, _)) => (get, set),
            _ => (None, None),
        };
        if is_getter {
            get = Some(f);
        } else {
            set = Some(f);
        }
        self.define_own(obj, key, SlotValue::Accessor { get, set }, flags);
    }
}

pub(crate) mod async_gen;
mod call;
mod dynamic;
mod numeric;
mod dispose;
mod exec;
mod exec_cold;
mod ic_ops;
pub(crate) mod ops;
pub(crate) mod realm;
pub mod snapshot;
