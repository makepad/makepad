#![forbid(unsafe_code)]
//! The virtual machine: state, calls, safepoints and the interpreter loop.

use crate::atom::{Atom, AtomTable};
use crate::bytecode::{FuncKind, FunctionBytecode, JsBudget};
use crate::reg_bytecode::Opcode;
use crate::error::{ErrorKind, JsException, JsResult};
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::gc::{GcHeap, HostTraceHook, Upvalue};
use crate::object::{HostClassDef, NativeFnId, ObjectKind, PropFlags, SlotValue};
use crate::shape::ShapeTable;
use crate::value::{f64_to_int32, FuncId, JsValue, ObjId, ShapeId, StrId, UpvalueId, TYPEOF_NAMES};
use std::ops::{Deref, DerefMut};
use std::rc::Rc;

pub use realm::{GlobalLexTable, RealmId};

/// A native function: `(context, this, arguments) -> result`.
pub type NativeCallback = fn(&mut JsContext<'_>, JsValue, &[JsValue]) -> Result<JsValue, JsException>;

/// Receives `console` output: the level (`log`, `warn`, ...) and the line.
pub type ClockHook = Box<dyn FnMut() -> f64>;

/// Host permission and source conversion for eval and dynamic function construction.
pub enum StringCompilation<'a> {
    Eval(JsValue),
    /// Extract a trusted argument's internal string before ordinary ToString.
    FunctionArgument(JsValue),
    Function { trusted: bool, source: &'a str },
}
pub type CompileStringsHook = fn(&mut JsContext<'_>, StringCompilation<'_>) -> JsResult<Option<StrId>>;

pub type ConsoleHook = Box<dyn FnMut(&str, &str)>;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Normal = 0,
    Generator(ObjId),
    Async { caller_waiting: bool, promise: ObjId },
    AsyncGenerator(ObjId),
}

/// A running function. Native code pushes these too, so the layout is fixed.
#[repr(C)]
pub struct CallFrame {
    pub kind: FrameKind,
    pub func: FuncId,
    /// The function's register count.
    pub frame_size: u16,
    /// The register that receives the result of the call (or the value of
    /// the resumption) this frame is waiting on.
    pub ret_reg: u16,
    pub closure: ObjId,
    /// Index in `vm.stack` of register 0, the first argument. The closure and
    /// what the function sees as `this` sit just below it. While the frame
    /// runs, the stack ends at its last register, `base + frame_size`.
    pub base: u32,
    pub pc: u32,
    pub caller_realm: realm::RealmId,
    pub is_construct: bool,
    /// The native code this frame may run in was detached: it leaves that
    /// as soon as it gets control back.
    pub native_retired: bool,
    /// Start in `vm.saved_args`, or `u32::MAX` when no copy was made.
    pub args_start: u32,
    /// With no copy, only unmodified, in-bounds sloppy parameters have a nonzero length.
    pub args_len: u32,
    pub new_target: JsValue,
}

const _: () = assert!(std::mem::size_of::<CallFrame>() <= 48);

enum FrameArgs {
    Saved,
    Parameters,
    None,
}

impl FrameArgs {
    #[inline]
    fn for_call(code: &FunctionBytecode, argc: usize) -> Self {
        let need_saved_args = code.uses_arguments()
            || (code.keeps_args() && (argc > code.param_count as usize || code.mutates_param()));
        if need_saved_args {
            Self::Saved
        } else if code.keeps_args() {
            Self::Parameters
        } else {
            Self::None
        }
    }

    #[inline]
    fn capture(self, vm: &mut Vm, base: usize) -> (u32, u32) {
        let args = &vm.stack[base..];
        match self {
            Self::Saved => vm.save_args(base, args.len()),
            Self::Parameters => (u32::MAX, args.len() as u32),
            Self::None => (u32::MAX, 0),
        }
    }
}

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
    pub spans: [Option<(u32, u32)>; 11],
    /// Number of valid entries, including the full match.
    pub span_count: u8,
}

/// The intrinsic objects every script shares.
#[derive(Clone)]
pub struct Realm {
    /// Callback indices allocated by built-in installation, excluding host registrations.
    pub(crate) builtin_natives: std::ops::Range<usize>,
    pub(crate) math_native_start: usize,
    /// This realm's `Function.prototype.call` and `apply`, which `invoke`
    /// forwards to their target without a native call.
    pub(crate) call_natives: [NativeFnId; 2],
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
    /// What the embedder set with `Vm::set_global_this`; `None` leaves
    /// global `this` as the global object.
    pub(crate) global_this: Option<ObjId>,
    /// `%Error%`, whose `stackTraceLimit` bounds this realm's traces.
    pub(crate) error_ctor: ObjId,
    /// The `Intl` prototypes, indexed as `IntlData`.
    pub intl_protos: [ObjId; 12],
    /// The `Intl` constructors that check `OrdinaryHasInstance` for legacy `FallbackSymbol` (`NumberFormat`, `DateTimeFormat`).
    pub intl_ctors: [ObjId; 2],
    /// Per-realm `%Intl%.[[FallbackSymbol]]` (`Symbol("IntlLegacyConstructedSymbol")`).
    pub intl_fallback_symbol: Atom,
    /// The `Temporal` prototypes (`Instant..ZonedDateTime`).
    pub temporal_protos: [ObjId; crate::builtins::temporal::TYPE_COUNT],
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
    pub(crate) regexp_exec_callback: Option<NativeCallback>,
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
pub(crate) const MAX_NATIVE_DEPTH: usize = 256;

/// Native stack a host entry may use before a call from native code (a
/// getter, a conversion, a callback) reports a stack overflow instead. An
/// optimised build stays far below it at the deepest script recursion; an
/// unoptimised one, whose frames are several times larger, reaches it
/// before a 2 MB thread stack runs out.
pub(crate) const MAX_NATIVE_STACK_BYTES: usize = 1 << 20;

pub struct Vm {
    pub(crate) jit_rebind_seq: u64,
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
    /// How many of `unhandled_rejections` have a handler by now.
    pub(crate) stale_rejections: usize,
    pub template_cache: FastHashMap<(FuncId, u32), ObjId>,
    pub heap: GcHeap,
    pub atoms: AtomTable,
    charged_atom_bytes: usize,
    pub stack: Stack,
    pub frames: Vec<CallFrame>,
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
    /// Monotonic counter bumped whenever a name can come to mean another global binding:
    /// `global_lex` adds or swaps bindings, or `global` is replaced or a property of it
    /// changes its slot or attributes (`slots_changed`).
    pub(crate) global_epoch: u64,
    /// VM-wide direct-mapped cache for megamorphic property sites.
    pub(crate) mega_cache: crate::ic::MegaCache,
    /// Values native code holds across calls back into script. Truncated
    /// when the native function that pushed them returns.
    pub temp_roots: Vec<JsValue>,
    /// `KeepDuringJob`: the targets a WeakRef was made for or gave out in
    /// the running job. A root until the job ends.
    pub(crate) kept_alive: FastHashSet<JsValue>,
    /// The private key an error keeps its stack trace under: internal data,
    /// read by `get Error.prototype.stack` of any realm.
    pub(crate) error_stack_key: Atom,
    pub realm: Realm,
    pub(crate) current_realm: realm::RealmId,
    pub(crate) realms: Vec<Option<Realm>>,
    pub(crate) realm_globals: Vec<ObjId>,
    pub(crate) realm_global_lex: Vec<Option<GlobalLexTable>>,
    pub(crate) realm_slots: realm::RealmSlots,
    pub(crate) fn_realms: FastHashMap<ObjId, realm::RealmId>,
    /// Objects the embedder made immutable prototype exotic objects.
    pub(crate) immutable_protos: FastHashSet<ObjId>,
    /// The embedder's interface prototypes of secondary realms, by `(realm, primary-realm
    /// prototype)`, and each one's primary-realm prototype.
    pub(crate) host_protos: FastHashMap<(realm::RealmId, ObjId), ObjId>,
    pub(crate) host_proto_bases: FastHashMap<ObjId, ObjId>,
    /// Objects the embedder keeps extensible: `[[PreventExtensions]]` returns false.
    pub(crate) always_extensible: FastHashSet<ObjId>,
    /// Pending `Atomics.waitAsync` waiters for this VM.
    pub(crate) atomic_waiters: Vec<crate::builtins::shared_buffer::PendingAsyncWaiter>,
    /// Whether `Atomics.wait` is allowed to block this agent (`[[CanBlock]]`).
    pub(crate) can_block: bool,
    /// Optional cancellation flag checked by blocking `Atomics.wait` loops.
    pub(crate) wait_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// When the current entry from the host runs out of `JsBudget::max_run_time`.
    pub(crate) run_deadline: Option<std::time::Instant>,
    /// The limit behind the last `JsException::BudgetExceeded`.
    pub(crate) budget_limit: Option<crate::error::BudgetLimit>,
    pub natives: Vec<NativeCallback>,
    pub host_classes: Vec<HostClassDef>,
    pub budget: JsBudget,
    /// Safepoints left in the current entry from the host.
    pub fuel: u64,
    pub stress_gc: bool,
    pub(crate) gc_pauses: Option<Vec<std::time::Duration>>,
    pub has_proxies: bool,
    /// Set when a Proxy is installed as an object's prototype.
    pub has_proxy_proto: bool,
    pub has_deferred_ns: bool,
    /// Set when a non-writable index, accessor or indexed exotic prototype
    /// has appeared. Until then no non-proxy prototype can intercept an element
    /// write, and the array fast paths skip their prototype-chain check.
    pub(crate) index_guards: bool,
    /// The last realm whose standard array prototype chain was checked for indexed writes.
    pub(crate) array_proto_writes: Option<(realm::RealmId, bool)>,
    pub proxy_depth: usize,
    pub native_depth: usize,
    /// A job queue drain is running (HTML's "performing a microtask checkpoint").
    pub(crate) draining_jobs: bool,
    /// Where the native stack stood at the host's entry.
    pub(crate) native_stack_base: usize,
    /// `new.target` of the running native constructor call.
    pub native_new_target: JsValue,
    /// Caller's active realm immediately before entering the running `NativeFn`.
    /// Preserved across the realm switch in `call_value` so cross-realm Proxy traps
    /// and host callbacks can identify the calling realm.
    pub native_caller_realm: Option<realm::RealmId>,
    /// The typed array whose next `length_of` is its [[ArrayLength]]: set
    /// by a `%TypedArray%.prototype` method that runs `Array.prototype`'s.
    pub typed_length_once: Option<ObjId>,
    pub last_exception: JsValue,
    /// Source line of an exception escaping script, even when the value is a primitive.
    pub exception_line: u32,
    /// Called once when a deferred compile creates children for the host to tag.
    pub lazy_children_hook: Option<fn(&mut JsContext<'_>, FuncId)>,
    pub compile_strings_hook: Option<CompileStringsHook>,
    pub clock_hook: Option<ClockHook>,
    pub(crate) safari_compat: bool,
    pub(crate) default_locale: &'static str,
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
    #[inline]
    pub fn jit_backend(&self) -> Option<&std::sync::Arc<dyn crate::jit::JsJitBackend>> {
        self.jit_backend.as_ref()
    }

    /// Remaining native recursion allowance from the current host entry, shared
    /// by the interpreter's call guard and the native helper dispatch.
    #[inline]
    pub fn native_stack_remaining(&self) -> usize {
        let marker = 0u8;
        let used = self.native_stack_base.saturating_sub(std::hint::black_box(&marker) as *const u8 as usize);
        let limit = if self.budget.max_native_stack_bytes == 0 { MAX_NATIVE_STACK_BYTES } else { self.budget.max_native_stack_bytes };
        limit.saturating_sub(used)
    }

    #[inline]
    fn stay_in_window(&mut self, id: FuncId) -> bool {
        let Some(backend) = self.jit_backend.as_deref() else { return true };
        self.heap.jit_meta.get_mut(id.0 as usize).is_some_and(|meta| meta.warming(backend, self.heap.gc_runs))
    }

    pub(crate) fn hot_function(
        &mut self, id: FuncId, code: &Rc<FunctionBytecode>,
    ) -> Option<std::sync::Arc<dyn crate::jit::JsJitFunc>> {
        let backend = self.jit_backend.as_deref()?;
        let base = self.frames.last()?.base as usize;
        self.heap.hot_function(id, code, backend, self.budget.max_heap_bytes, &self.stack[base..])
    }

    pub fn jit_table_bytes(&self) -> usize {
        self.heap.jit_table_bytes()
    }

    pub fn set_jit_backend(&mut self, backend: Option<std::sync::Arc<dyn crate::jit::JsJitBackend>>) {
        if matches!((&self.jit_backend, &backend), (Some(a), Some(b)) if std::sync::Arc::ptr_eq(a, b)) {
            return;
        }
        self.invalidate_jit_bindings();
        self.heap.clear_jit_slots();
        self.jit_backend = backend;
        for frame in &mut self.frames {
            frame.native_retired = true;
        }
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
        let (array_proto_data, _) = heap.alloc_array_data(Vec::new(), 0);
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
        // Caches hold what these lend to arrays and primitives before an object inherits from them.
        for proto in [array_proto, string_proto, number_proto, boolean_proto, symbol_proto, bigint_proto] {
            heap.obj_mut(proto).shape_flags |= crate::object_slots::OBJ_FLAG_IS_PROTO;
        }
        let realm = Realm {
            builtin_natives: 0..0,
            math_native_start: usize::MAX,
            call_natives: [NativeFnId(u32::MAX); 2],
            regexp_last: None,
            regexp_legacy_valid: true,
            typed_species: function_proto,
            typed_ctors: [function_proto; 12],
            weak_protos: [object_proto; 2],
            registry_cleanup_fn: function_proto,
            iterator_intrinsics: [object_proto; 3],
            global_this: None,
            error_ctor: function_proto,
            intl_protos: [object_proto; 12],
            intl_ctors: [function_proto; 2],
            intl_fallback_symbol: Atom::EMPTY,
            temporal_protos: [object_proto; crate::builtins::temporal::TYPE_COUNT],
            intl_bound: [function_proto; 3],
            async_steps: [function_proto; 2],
            disposable_protos: [object_proto; 2],
            iter_result_fn: function_proto,
            iter_close_fn: function_proto,
            gen_proto: object_proto,
            async_gen_proto: object_proto,
            async_iterator_proto: object_proto,
            async_from_sync_proto: object_proto,
            regexp_proto, regexp_iter_proto, regexp_ctor: function_proto, regexp_exec: function_proto, regexp_exec_callback: None,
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
        let strings = crate::js_string::init_string_caches(&mut heap);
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
        let mut vm = Self::from_realm(heap, AtomTable::new(), global, realm, strings, budget);
        crate::builtins::install(&mut vm);
        vm.note_call_natives();
        vm.charge_atoms();
        // What the built-ins install is live: no garbage for a boundary to find.
        vm.heap.live_after_gc = vm.heap.allocated_bytes;
        vm.heap.update_gc_threshold(budget.max_heap_bytes);
        vm
    }

    /// Fresh execution state for both a cold realm and a pristine snapshot.
    #[inline]
    fn from_realm(
        heap: GcHeap,
        mut atoms: AtomTable,
        global: ObjId,
        realm: Realm,
        (empty_str, ascii_chars, small_int_strs): (StrId, [StrId; 128], [StrId; 256]),
        budget: JsBudget,
    ) -> Self {
        // Interrupts are shared within a runtime, never with the template.
        atoms.safepoint_threshold = heap.safepoint_threshold.clone();
        Self {
            jit_rebind_seq: 0,
            jit_backend: None,
            heap, atoms,
            charged_atom_bytes: 0,
            stack: Stack::default(),
            frames: Vec::new(),
            saved_args: Vec::new(),
            open_upvalues: Vec::new(),
            global,
            microtasks: Default::default(),
            template_cache: FastHashMap::default(),
            global_lex: GlobalLexTable::new(),
            proto_epoch: 1,
            global_epoch: 1,
            mega_cache: crate::ic::MegaCache::new(),
            temp_roots: Vec::new(),
            kept_alive: FastHashSet::default(),
            error_stack_key: Atom::EMPTY,
            realm,
            current_realm: realm::RealmId(0),
            realms: Vec::new(),
            realm_globals: Vec::new(),
            realm_global_lex: Vec::new(),
            realm_slots: Default::default(),
            fn_realms: FastHashMap::default(),
            immutable_protos: FastHashSet::default(),
            host_protos: FastHashMap::default(),
            host_proto_bases: FastHashMap::default(),
            always_extensible: FastHashSet::default(),
            atomic_waiters: Vec::new(),
            can_block: false,
            wait_cancel: None,
            run_deadline: None,
            budget_limit: None,
            natives: Vec::new(),
            host_classes: Vec::new(),
            budget,
            fuel: budget.ops_remaining,
            stress_gc: false,
            gc_pauses: None,
            has_proxies: false,
            has_proxy_proto: false,
            has_deferred_ns: false,
            index_guards: false,
            array_proto_writes: None,
            modules: Vec::new(), module_hooks: None, typed_import_hook: None, deferred_import_hook: None, source_import_hook: None, attributed_import_hook: None, module_eval_cb: None, async_eval_seq: 0,
            unhandled_rejections: Vec::new(), handled_rejections: Vec::new(), stale_rejections: 0,
            proxy_depth: 0,
            native_depth: 0,
            draining_jobs: false,
            native_stack_base: 0,
            native_new_target: JsValue::UNDEFINED,
            native_caller_realm: None,
            typed_length_once: None,
            last_exception: JsValue::UNDEFINED, exception_line: 0,
            lazy_children_hook: None,
            compile_strings_hook: None,
            clock_hook: None,
            timezone_offset_east_minutes: 0,
            default_locale: "en-US",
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
        }
    }

    /// Lazily verifies once per `proto_epoch` that neither `Object.prototype`
    /// nor `Array.prototype` has a `toJSON` property and no prototype is a Proxy.
    #[inline]
    pub(crate) fn json_fast_protos_clean(&mut self) -> bool {
        if self.has_proxy_proto || self.has_deferred_ns {
            return false;
        }
        if self.json_no_tojson_epoch == self.proto_epoch && self.json_no_tojson_realm == self.current_realm {
            return true;
        }
        self.mark_proto(self.realm.object_proto);
        self.mark_proto(self.realm.array_proto);
        let clean = !self.has_property(self.realm.object_proto, Atom::TO_JSON)
            && !self.has_property(self.realm.array_proto, Atom::TO_JSON);
        if clean {
            self.json_no_tojson_epoch = self.proto_epoch;
            self.json_no_tojson_realm = self.current_realm;
        }
        clean
    }

    /// A nested JS activation or an epoch change invalidates cached native
    /// bindings even if all backing allocations happen to stay in place.
    #[inline]
    pub(crate) fn invalidate_jit_bindings(&mut self) {
        self.jit_rebind_seq = self.jit_rebind_seq.wrapping_add(1);
    }

    #[inline]
    pub fn jit_rebind_seq(&self) -> u64 { self.jit_rebind_seq }

    #[inline]
    pub fn bump_proto_epoch(&mut self) {
        self.invalidate_jit_bindings();
        self.proto_epoch = self.proto_epoch.wrapping_add(1);
        self.array_proto_writes = None;
    }

    /// For a host that replaced `global` or `global_lex`.
    #[inline]
    pub fn bump_global_lex_epoch(&mut self) {
        self.invalidate_jit_bindings();
        self.global_epoch = self.global_epoch.wrapping_add(1);
    }

    /// Properties of `id` went or changed their attributes, or its kind changed: what was
    /// cached of them expires. A new property needs this only on a prototype.
    pub(crate) fn slots_changed(&mut self, id: ObjId) {
        if self.heap.obj(id).is_proto() {
            self.bump_proto_epoch();
        }
        if id == self.global {
            self.bump_global_lex_epoch();
        }
    }

    fn safepoint_needed(&self) -> bool {
        self.stress_gc || self.heap.gc_needed || self.atoms.unbilled_bytes != 0
    }

    // Embedders can also set the public stress or GC request directly.
    #[inline]
    pub(crate) fn arm_pending_safepoint(&self) {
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

    fn rest_args(&mut self, skip: usize) -> JsValue {
        let args = self.frame_args(self.frames.last().expect("frame")).get(skip..).unwrap_or(&[]).to_vec();
        JsValue::from_obj(self.new_array(args))
    }

    #[inline]
    pub(crate) fn frame_args(&self, frame: &CallFrame) -> &[JsValue] {
        if frame.args_start != u32::MAX {
            let s = frame.args_start as usize;
            &self.saved_args[s..s + frame.args_len as usize]
        } else if frame.args_len > 0 {
            let b = frame.base as usize;
            &self.stack[b..b + frame.args_len as usize]
        } else {
            &[]
        }
    }

    /// A native function object named `name`.
    pub fn new_native_fn(&mut self, name: &str, length: u16, f: NativeCallback, is_ctor: bool) -> ObjId {
        let id = self.register_native(f);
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

    /// Clones a `NativeFn` object into the currently active realm so its
    /// `[[Prototype]]` is this realm's `Function.prototype` and its `fn_realms`
    /// entry belongs to this realm.
    pub fn clone_native_fn_in_current_realm(&mut self, src: ObjId) -> Option<ObjId> {
        let ObjectKind::NativeFn { func, name, length, is_ctor } = self.heap.obj(src).kind else {
            return None;
        };
        let obj = self.alloc_object(
            Some(self.realm.function_proto),
            ObjectKind::NativeFn { func, name, length, is_ctor },
        );
        let name_str = self.atoms.to_rc(name);
        let name_val = self.new_string(&name_str);
        let fn_shape = self.realm.fn_shape;
        self.heap.obj_mut(obj).init_inline_2(fn_shape, JsValue::from_i32(length as i32), name_val);
        Some(obj)
    }

    /// Exposes or hides `SharedArrayBuffer` on the current realm's global object.
    pub fn set_shared_array_buffer_exposed(&mut self, enabled: bool) {
        let key = self.atoms.intern("SharedArrayBuffer");
        if enabled {
            let ctor = self.realm.shared_buffer_ctor;
            self.define_value(self.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        } else {
            self.delete_own(self.global, key);
        }
    }

    /// Copies the `argc` arguments at `base` aside: a frame's `args_start` and `args_len`.
    #[inline]
    fn save_args(&mut self, base: usize, argc: usize) -> (u32, u32) {
        let start = self.saved_args.len() as u32;
        self.saved_args.extend_from_slice(&self.stack.slots()[base..base + argc]);
        (start, argc as u32)
    }

    /// The upvalue aliasing stack slot `index`, shared by every closure that
    /// captures it.
    fn capture_upvalue(&mut self, index: usize) -> UpvalueId {
        let mut at = self.open_upvalues.len();
        if let Some(&(last, id)) = self.open_upvalues.last() {
            if last == index { return id; }
            // Bundle wrappers repeatedly capture their first few bindings
            // after thousands of later locals have been captured.
            if last > index {
                match self.open_upvalues[..at - 1].binary_search_by_key(&index, |&(slot, _)| slot) {
                    Ok(i) => return self.open_upvalues[i].1,
                    Err(i) => at = i,
                }
            }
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

    #[inline(always)]
    fn upvalue_id(&self, index: u16) -> UpvalueId {
        let frame = self.frames.last().expect("frame");
        self.heap.capture_cells(frame.closure)[index as usize]
    }

    /// Hands `v` to the innermost frame in the register its pending call
    /// (or suspension) result goes to. The registers above the finished
    /// call come back cleared.
    pub(crate) fn deliver(&mut self, v: JsValue) {
        let f = self.frames.last().expect("frame");
        let base = f.base as usize;
        let at = base + f.ret_reg as usize;
        self.stack.resize(base + f.frame_size as usize, JsValue::UNDEFINED);
        self.stack[at] = v;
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
            self.saved_args.clear();
        } else if let Some(first_args) = self.frames[frames.min(self.frames.len())..].iter().find(|f| f.args_start != u32::MAX) {
            self.saved_args.truncate(first_args.args_start as usize);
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
    #[inline]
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

    /// Drop any temporary roots added by `f` when it returns, including on error.
    /// The caller must root any returned live values before the next safepoint.
    #[inline]
    pub fn with_temp_roots<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let mark = self.root_mark();
        let result = f(self);
        self.root_reset(mark);
        result
    }

    /// A full garbage collection, here and now. Only at a safepoint: every
    /// live value must be on the VM stack, in a frame, or rooted.
    pub fn collect_garbage(&mut self) {
        self.vm.invalidate_jit_bindings();
        let started = crate::StatsTimer::start();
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
            error_stack_key,
            realm,
            realms,
            realm_globals,
            realm_global_lex,
            realm_slots,
            fn_realms,
            host_protos,
            native_depth,
            atomic_waiters,
            native_new_target,
            last_exception,
            empty_str,
            ascii_chars,
            small_int_strs,
            ..
        } = &mut *self.vm;
        stack.wipe();
        let mut roots = |t: &mut crate::gc::GcTracer<'_>| {
            t.mark_str(*empty_str);
            for &s in ascii_chars.iter() { t.mark_str(s); }
            for &s in small_int_strs.iter() { t.mark_str(s); }
            for module in modules.iter() { module.trace(t); }
            if let Some(cb) = *module_eval_cb { t.mark_obj(cb); }
            t.mark_atom(*error_stack_key);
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
            for f in frames.iter() {
                if f.caller_realm.0 != 0 { t.mark_realm(f.caller_realm); }
                match f.kind {
                    FrameKind::Normal => {}
                    FrameKind::Generator(o) | FrameKind::AsyncGenerator(o) | FrameKind::Async { promise: o, .. } => {
                        t.mark_obj(o)
                    }
                }
                t.mark_func(f.func);
                t.mark_obj(f.closure);
                t.mark_value(f.new_target);
            }
            for (_, id) in open_upvalues.iter() {
                t.mark_upvalue(*id);
            }
            t.mark_obj(*global);
            global_lex.trace(t);
            realm::mark_realm_roots(t, realm);
            for (i, r) in realms.iter().enumerate() {
                // A host can temporarily replace the active realm's global.
                if realm_globals[i] == ObjId::NONE { continue; }
                // Native callers can hold a saved realm on the Rust stack.
                if r.is_some() && *native_depth == 0 && realm_slots.detached.contains(&RealmId(i as u16)) {
                    continue;
                }
                t.mark_obj(realm_globals[i]);
                if let Some(r) = r {
                    realm_global_lex[i].as_ref().unwrap().trace(t);
                    realm::mark_realm_roots(t, r);
                }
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
        if realm_slots.detached.is_empty() {
            heap.collect(atoms, template_cache, mega_cache, &mut roots, host);
        } else {
            let mut detached = |t: &mut crate::gc::GcTracer<'_>| {
                realm_slots.trace_detached(t, realms, realm_globals, realm_global_lex, fn_realms, host_protos);
            };
            heap.collect_with_ephemerons(atoms, template_cache, mega_cache, &mut roots, &mut detached, host);
            self.vm.recycle_detached_realms();
        }
        self.vm.jit_mark_retired();
        if !self.vm.fn_realms.is_empty() {
            let heap = &self.vm.heap;
            self.vm.fn_realms.retain(|id, _| heap.is_live_obj(*id));
        }
        if !self.vm.immutable_protos.is_empty() {
            let heap = &self.vm.heap;
            self.vm.immutable_protos.retain(|id| heap.is_live_obj(*id));
        }
        if !self.vm.always_extensible.is_empty() {
            let heap = &self.vm.heap;
            self.vm.always_extensible.retain(|id| heap.is_live_obj(*id));
        }
        self.vm.heap.allocated_bytes += self.vm.microtasks.iter().map(|j| j.bytes()).sum::<usize>();
        self.vm.heap.allocated_bytes += self.vm.modules.len() * std::mem::size_of::<crate::module::ModuleRecord>();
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
        let elapsed = started.elapsed();
        self.vm.heap.parse_stats.gc_ns += elapsed.as_nanos() as u64;
        if let Some(pauses) = &mut self.vm.gc_pauses {
            pauses.push(elapsed);
        }
    }

    #[cold]
    fn handle_safepoint(&mut self) -> JsResult<()> {
        self.safepoint()?;
        self.vm.heap.safepoint_threshold.set(if self.vm.safepoint_needed() { u32::MAX } else { 0 });
        Ok(())
    }

    /// The fuel and collection check at a function entry or loop back-edge.
    pub(crate) fn safepoint(&mut self) -> JsResult<()> {
        self.vm.charge_atoms();
        use crate::error::BudgetLimit;
        let vm = &mut *self.vm;
        let limit = if vm.fuel == 0 {
            Some(BudgetLimit::Operations)
        } else if vm.fuel & SAFEPOINT_POLL_MASK != 0 {
            None
        } else if vm.wait_cancel.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)) {
            Some(BudgetLimit::Stopped)
        } else if vm.run_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            Some(BudgetLimit::RunTime)
        } else {
            None
        };
        if let Some(limit) = limit {
            vm.fuel = 0;
            return Err(vm.budget_exceeded(limit));
        }
        vm.fuel -= 1;
        if vm.stress_gc || vm.heap.gc_needed {
            self.collect_garbage();
            if self.vm.heap.total_allocated_bytes() > self.vm.budget.max_heap_bytes {
                return Err(self.vm.budget_exceeded(BudgetLimit::Heap));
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
pub(crate) mod ctor_cache;
mod dense;
mod exec;
pub(crate) use dense::DenseLoop;
pub(crate) use exec::{fast_arith, int_operands};
mod exec_cold;
mod ic_ops;
pub(crate) mod ops;
pub(crate) mod realm;
pub mod snapshot;
mod stack;
pub use stack::Stack;
