//! `makepad-js`: a pure-Rust JavaScript engine in the QuickJS architecture.
//!
//! Source goes through a lexer, an arena AST, a scope resolver and a bytecode
//! compiler, and runs on a stack VM over an arena heap with a precise
//! mark-and-sweep collector. It is all safe Rust with no dependency: values
//! are 8-byte NaN-boxed handles (`JsValue`) holding 32-bit arena indices, so
//! the engine runs the same natively and inside a Relax domain.
//!
//! The standard library includes collections, promises, typed arrays and a
//! fuel-metered regular expression engine.

#![forbid(unsafe_code)]
#![cfg_attr(relax, relax(hot))]

pub mod ast;
pub mod atom;
pub mod bench;
pub mod bigint;
mod builtins;
/// UAX #15, for hosts that need the engine's Unicode data (IDNA).
pub use builtins::normalize::normalized;
pub mod bytecode;
pub mod code_cache;
pub use code_cache::{
    code_cache_stats, process_code_cache, set_code_cache_dir, CachedScript, CodeCache, CodeCacheChoice, CodeCacheStats,
};
pub mod compiler;
pub mod conformance;
pub mod error;
pub(crate) mod fast_hash;
pub mod gc;
pub(crate) mod gc_pacing;
pub(crate) mod gc_sweep;
pub(crate) mod ic;
#[cfg(test)]
mod dod_mem_tests;
#[cfg(test)]
mod lazy_diff_tests;
#[cfg(test)]
mod ic_tests;
#[cfg(test)]
mod perf_tests;
#[cfg(test)]
mod perf_tests_s6_s7;
pub(crate) mod js_string;
pub(crate) mod paged_arena;
mod object_api;
mod object_class;
mod object_data;
#[cfg(test)]
mod paged_mem_tests;
pub mod jit;
pub mod lazy;
pub mod lexer;
pub mod module;
pub(crate) mod module_defer;
pub use module::{
    AttributedImportHook, DeferredImportHook, ImportPhase, ModuleHooks, ModuleId, ModuleType, SourceImportHook,
    TypedImportHook,
};
pub mod object;
pub(crate) mod object_slots;
pub mod parser;
pub mod reg_alloc;
pub mod reg_bytecode;
pub mod regexp;
pub mod scope;
pub mod shape;
pub mod token;
pub mod value;
pub mod vm;
pub(crate) mod wtf16;

pub use atom::Atom;
pub use builtins::shared_buffer::SharedBlock;
pub use bytecode::JsBudget;
pub use error::{BudgetLimit, ErrorKind, JsException};
pub use gc::{GcTracer, HeapStats, HostTraceHook};
pub use js_string::StrBuf;
pub use object::{DataViewInfo, HostClassDef, HostClassId, ObjectKind, PropFlags, ProxyInfo, TypedArrayInfo};
pub use object_class::ObjectClass;
pub use value::{JsValue, ObjId, StrId, SymId};
pub use vm::snapshot::VmTemplate;
pub use vm::{ClockHook, CompileStringsHook, ConsoleHook, GlobalLexTable, JsContext, NativeCallback, RealmId};

use vm::Vm;

/// Plain wasm targets have no system monotonic clock. Keep counting work
/// there without making script execution depend on a host timer.
struct StatsTimer(Option<std::time::Instant>);

impl StatsTimer {
    fn start() -> Self {
        Self((!cfg!(all(target_family = "wasm", target_os = "unknown"))).then(std::time::Instant::now))
    }

    fn elapsed(self) -> std::time::Duration {
        self.0.map_or(std::time::Duration::ZERO, |t| t.elapsed())
    }
}

/// Cumulative work in a runtime. Parse and compile cover scripts, modules,
/// eval and Function constructors. First calls (including their reparse)
/// and garbage collection are separate, non-overlapping intervals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParseStats {
    pub parse_ns: u64,
    pub compile_ns: u64,
    pub lazy_compile_ns: u64,
    pub lazy_compiles: u64,
    /// Bytes reparsed on first calls, excluding child spans skipped by seeking.
    pub lazy_reparsed_bytes: u64,
    pub stubs_made: u64,
    /// High-water mark of live expression, statement, class and function nodes.
    pub peak_ast_nodes: usize,
    /// Bodies for which bytecode was emitted, including first calls and
    /// bodies taken from the code cache.
    pub funcs_compiled: u64,
    pub gc_ns: u64,
    /// Scripts taken from the code cache (`code_cache.rs`) instead of
    /// parsed and compiled, and the time making them in this runtime.
    pub cache_hits: u64,
    pub cache_hydrate_ns: u64,
}

impl ParseStats {
    /// Work between two snapshots. The AST peak remains a lifetime high-water mark.
    pub fn since(self, before: Self) -> Self {
        Self {
            parse_ns: self.parse_ns - before.parse_ns,
            compile_ns: self.compile_ns - before.compile_ns,
            lazy_compile_ns: self.lazy_compile_ns - before.lazy_compile_ns,
            lazy_compiles: self.lazy_compiles - before.lazy_compiles,
            lazy_reparsed_bytes: self.lazy_reparsed_bytes - before.lazy_reparsed_bytes,
            stubs_made: self.stubs_made - before.stubs_made,
            peak_ast_nodes: self.peak_ast_nodes,
            funcs_compiled: self.funcs_compiled - before.funcs_compiled,
            gc_ns: self.gc_ns - before.gc_ns,
            cache_hits: self.cache_hits - before.cache_hits,
            cache_hydrate_ns: self.cache_hydrate_ns - before.cache_hydrate_ns,
        }
    }
}

impl Vm {
    fn parse_and_compile<T, U>(
        &mut self,
        parse: impl FnOnce(&mut atom::AtomTable) -> Result<T, token::ParseError>,
        compile: impl FnOnce(T, &atom::AtomTable, &mut gc::GcHeap) -> Result<U, token::ParseError>,
    ) -> Result<U, token::ParseError> {
        let start = StatsTimer::start();
        let parsed = parse(&mut self.atoms);
        self.heap.parse_stats.parse_ns += start.elapsed().as_nanos() as u64;
        let parsed = parsed?;
        let start = StatsTimer::start();
        let result = compile(parsed, &self.atoms, &mut self.heap);
        self.heap.parse_stats.compile_ns += start.elapsed().as_nanos() as u64;
        result
    }

    /// Parses and compiles script code, bypassing the code cache.
    pub(crate) fn compile_script_fresh(&mut self, source: &str, filename: StrId) -> Result<value::FuncId, token::ParseError> {
        let lazy = self.heap.lazy_functions;
        self.parse_and_compile(
            |atoms| parser::parse_script_with_lazy(source, atoms, lazy),
            |(ast, root), atoms, heap| compiler::compile_script(&ast, root, atoms, heap, filename),
        )
    }
}

/// The phase in which a script or module failed: an early (parse or
/// compile) error, a module linking error, or an exception while running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvalPhase {
    Parse,
    Resolution,
    Runtime,
}

/// Compiles `source` as a script into a closure over the global scope; an
/// early error is thrown as a `SyntaxError` (and kept as `last_exception`).
pub(crate) fn compile_script_closure(vm: &mut Vm, source: &str, filename: &str) -> Result<ObjId, JsException> {
    let source_name = vm.heap.alloc_string(std::rc::Rc::from(filename));
    let compiled = vm.compile_script(source, source_name);
    vm.charge_atoms();
    let func = match compiled {
        Ok(f) => f,
        Err(e) => {
            vm.exception_line = e.line;
            let message = format!("{} ({}:{})", e.message, filename, e.line);
            let exc = vm.throw_error(ErrorKind::SyntaxError, &message);
            if let JsException::Thrown(v) = exc {
                vm.last_exception = v;
            }
            return Err(exc);
        }
    };
    Ok(vm.alloc_script_closure(func))
}

/// The error type name of a thrown value: its `name`, else its
/// `constructor.name`; `None` for a primitive or an unnamed object.
pub(crate) fn error_name_of(cx: &mut JsContext<'_>, v: JsValue) -> Option<String> {
    if !v.is_object() {
        return None;
    }
    let name = cx.get_v(v, Atom::NAME).ok()?;
    if name.is_string() {
        return cx.to_string(name).ok().map(|s| s.to_string());
    }
    let ctor = cx.get_v(v, Atom::CONSTRUCTOR).ok()?;
    if !ctor.is_object() {
        return None;
    }
    let name = cx.get_v(ctor, Atom::NAME).ok()?;
    if name.is_string() { cx.to_string(name).ok().map(|s| s.to_string()) } else { None }
}

/// Detaches `obj` when it is an `ArrayBuffer`: its bytes are dropped and
/// every view over it reads as out of bounds.
pub(crate) fn detach_buffer(vm: &mut Vm, obj: ObjId) -> bool {
    if vm.heap.is_immutable(obj) || vm.heap.is_shared(obj) || vm.heap.has_detach_key(obj) {
        return false;
    }
    let Some(b) = vm.heap.obj_mut(obj).kind.buffer_mut() else { return false };
    b.data = Vec::new();
    b.detached = true;
    if let Some(state) = vm.heap.resizable.get_mut(&obj.0) { state.views = Vec::new(); }
    true
}

impl Vm {
    /// Detaches an `ArrayBuffer` (`GPUBuffer.unmap` / `$262.detachArrayBuffer`):
    /// its bytes are dropped and every view over it reads as detached.
    pub fn detach_array_buffer(&mut self, obj: ObjId) -> bool {
        detach_buffer(self, obj)
    }

    /// Promise brand check without observing a user-supplied then property.
    pub fn is_promise(&self, value: JsValue) -> bool {
        value.as_obj().is_some_and(|id| matches!(self.heap.obj(id).kind, crate::object::ObjectKind::Promise(_)))
    }

    /// Allocates an attached buffer with an embedder-owned detach key.
    pub fn new_array_buffer_with_detach_key(&mut self, data: Vec<u8>, key: u64) -> ObjId {
        let obj = self.new_array_buffer(data);
        self.heap.detach_keys.insert(obj.0, key);
        obj
    }

    /// Exchanges the backing allocation with its owner without copying bytes.
    pub fn swap_array_buffer_with_key(&mut self, obj: ObjId, key: u64, other: &mut Vec<u8>) -> bool {
        if self.heap.detach_key(obj) != Some(key) { return false; }
        assert!(other.len() <= crate::error::MAX_BUFFER_BYTES, "ArrayBuffer longer than MAX_BUFFER_BYTES");
        let Some(data) = self.heap.obj_mut(obj).kind.attached_bytes_mut() else { return false };
        std::mem::swap(data, other);
        true
    }

    /// Consumes the matching detach key and returns the attached buffer's allocation.
    pub fn detach_array_buffer_with_key(&mut self, obj: ObjId, key: u64) -> Option<Vec<u8>> {
        if self.heap.detach_key(obj) != Some(key) { return None; }
        let bytes = self.take_attached_buffer(obj)?;
        self.heap.detach_keys.remove(&obj.0);
        Some(bytes)
    }

    /// Whether this buffer can be transferred by ECMAScript, HTML, or Streams.
    pub fn is_transferable_array_buffer(&self, obj: ObjId) -> bool {
        self.heap.obj(obj).kind.attached_bytes().is_some()
            && !self.heap.is_shared(obj) && !self.heap.is_immutable(obj) && !self.heap.has_detach_key(obj)
    }

    /// Transfers eligible bytes and detaches the source in a single operation.
    pub fn take_transferable_array_buffer(&mut self, obj: ObjId) -> Option<Vec<u8>> {
        if !self.is_transferable_array_buffer(obj) { return None; }
        self.take_attached_buffer(obj)
    }

    fn take_attached_buffer(&mut self, obj: ObjId) -> Option<Vec<u8>> {
        let b = self.heap.obj_mut(obj).kind.buffer_mut().filter(|b| !b.detached)?;
        b.detached = true;
        let bytes = std::mem::take(&mut b.data);
        if let Some(state) = self.heap.resizable.get_mut(&obj.0) { state.views = Vec::new(); }
        Some(bytes)
    }
}

/// One JavaScript realm: heap, globals and built-ins.
///
/// A `JsValue` or `ObjId` the embedder holds is only kept alive by the
/// engine's own roots (a global, a property of a live object) or by the
/// embedder's `HostTraceHook`; anything else may be collected at the next
/// `eval`, `call_function` or `collect_garbage`.
pub struct JsRuntime {
    vm: Vm,
}

impl Default for JsRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl JsRuntime {
    pub fn set_jit_backend(&mut self, backend: Option<std::sync::Arc<dyn jit::JsJitBackend>>) {
        self.vm.set_jit_backend(backend);
    }

    pub fn jit_backend(&self) -> Option<&std::sync::Arc<dyn jit::JsJitBackend>> {
        self.vm.jit_backend()
    }

    /// Retained capacities of the optional per-function dispatch and inline-cache tables.
    pub fn jit_table_bytes(&self) -> usize {
        self.vm.jit_table_bytes()
    }

    pub fn new() -> Self {
        Self::with_budget(JsBudget::default())
    }

    /// A runtime whose every entry from the host (`eval`, `call_function`)
    /// gets `budget.ops_remaining` safepoints of fuel.
    pub fn with_budget(budget: JsBudget) -> Self {
        JsRuntime { vm: Vm::new(budget) }
    }

    /// Whether this thread's next runtime has the built-ins to install first, as its first two
    /// do: [`prepare_next`](Self::prepare_next) helps.
    pub fn next_is_unprepared() -> bool { vm::snapshot::is_unprepared() }

    /// Installs the built-ins of this thread's next runtime now, in time nobody waits for: the
    /// next [`with_budget`](Self::with_budget) takes them, whatever its budget.
    pub fn prepare_next() { vm::snapshot::prepare() }

    /// Captures a pristine snapshot of an idle runtime for fast cloning.
    pub fn capture_template(&self) -> Option<VmTemplate> {
        VmTemplate::capture(&self.vm)
    }

    /// Instantiates a fresh, completely isolated runtime from `template`.
    pub fn from_template(template: &VmTemplate, budget: JsBudget) -> Self {
        JsRuntime { vm: template.instantiate(budget) }
    }

    /// Runs `source` as a script; the result is its completion value (the
    /// value of its last expression statement).
    pub fn eval(&mut self, source: &str, filename: &str) -> Result<JsValue, JsException> {
        self.eval_inner(source, filename, None)
    }

    pub fn eval_with_host(
        &mut self,
        source: &str,
        filename: &str,
        host: &mut dyn HostTraceHook,
    ) -> Result<JsValue, JsException> {
        self.eval_inner(source, filename, Some(host))
    }

    /// One-based line of the error that escaped the last script evaluation, if known.
    pub fn exception_line(&self) -> u32 { self.vm.exception_line }

    fn eval_inner(
        &mut self,
        source: &str,
        filename: &str,
        host: Option<&mut dyn HostTraceHook>,
    ) -> Result<JsValue, JsException> {
        self.eval_phased_inner(source, filename, host).map_err(|(_, e)| e)
    }

    /// Runs `source` as a script like `eval`, tagging a failure with
    /// `EvalPhase::Parse` (an early error) or `EvalPhase::Runtime`.
    pub fn eval_script_phased(&mut self, source: &str, filename: &str) -> Result<JsValue, (EvalPhase, JsException)> {
        self.eval_phased_inner(source, filename, None)
    }

    pub(crate) fn eval_phased_inner(
        &mut self,
        source: &str,
        filename: &str,
        host: Option<&mut dyn HostTraceHook>,
    ) -> Result<JsValue, (EvalPhase, JsException)> {
        let mut host = host;
        self.collect_at_boundary(host.as_mut().map(|h| &mut **h));
        let vm = &mut self.vm;
        vm.fuel = vm.budget.ops_remaining;
        vm.run_deadline = vm.budget.max_run_time.map(|limit| std::time::Instant::now() + limit);
        vm.budget_limit = None;
        vm.exception_line = 0;
        let script = compile_script_closure(vm, source, filename).map_err(|e| (EvalPhase::Parse, e))?;
        let this = JsValue::from_obj(vm.global_this());
        self.enter(host, |cx| cx.call(JsValue::from_obj(script), this, &[])).map_err(|e| (EvalPhase::Runtime, e))
    }

    /// The ECMAScript error type name of a thrown value (`"TypeError"`,
    /// `"Test262Error"`): its `name`, else its `constructor.name`. `None`
    /// for `BudgetExceeded`, a primitive or an unnamed object.
    pub fn exception_error_name(&mut self, e: &JsException) -> Option<String> {
        let JsException::Thrown(v) = *e else { return None };
        self.enter(None, |cx| Ok(error_name_of(cx, v))).ok().flatten()
    }

    /// Detaches an `ArrayBuffer` (`$262.detachArrayBuffer`); true iff `obj`
    /// was one that can be detached (an immutable buffer cannot).
    pub fn detach_array_buffer(&mut self, obj: ObjId) -> bool {
        detach_buffer(&mut self.vm, obj)
    }

    /// Whether `obj` is a `SharedArrayBuffer`.
    pub fn is_shared_buffer(&self, obj: ObjId) -> bool {
        self.vm.heap.is_shared(obj)
    }

    /// A worker's termination flag: once set, script stops at its next abort check and `Atomics.wait` returns.
    pub fn set_abort_flag(&mut self, flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) {
        self.vm.wait_cancel = flag;
    }

    /// Configures `[[CanBlock]]` for this agent (`Atomics.wait`). Defaults to `false`.
    pub fn set_can_block(&mut self, can_block: bool) {
        self.vm.can_block = can_block;
    }

    /// Polls pending `Atomics.waitAsync` promises for wakeups or timeouts.
    pub fn poll_async_waiters(&mut self) -> bool {
        self.vm.poll_async_waiters()
    }

    /// Whether this runtime still has unsettled `Atomics.waitAsync` waiters.
    pub fn has_pending_atomic_waiters(&self) -> bool {
        !self.vm.atomic_waiters.is_empty()
    }

    /// Compiles a source text module and returns its distinct requests in source order.
    pub fn compile_module(&mut self, source: &str, url: &str) -> Result<(ModuleId, Vec<String>), JsException> {
        let id = compile_module_in(&mut self.vm, source, url)?;
        Ok((id, self.vm.module(id).requests.iter().map(|s| s.to_string()).collect()))
    }

    pub fn set_module_dependency(&mut self, module: ModuleId, req_idx: usize, dep: ModuleId) {
        assert!((dep.0 as usize) < self.vm.modules.len());
        let record = &mut self.vm.modules[module.0 as usize];
        if record.status == module::ModuleStatus::Unlinked { record.resolved_deps[req_idx] = Some(dep); }
    }

    pub fn module_requests(&self, module: ModuleId) -> &[std::rc::Rc<str>] {
        &self.vm.modules[module.0 as usize].requests
    }

    /// The `type` attribute of each of `module_requests`: a request for
    /// JSON, text or bytes is met with `json_module`, `text_module` or `bytes_module`.
    pub fn module_request_types(&self, module: ModuleId) -> &[ModuleType] {
        &self.vm.modules[module.0 as usize].request_types
    }

    /// The sorted `(key, value)` import attributes of each of `module_requests`.
    pub fn module_request_attributes(&self, module: ModuleId) -> &[Vec<(std::rc::Rc<str>, std::rc::Rc<str>)>] {
        &self.vm.modules[module.0 as usize].request_attributes
    }

    /// A module whose only export, `default`, is the value parsed from `json`
    /// (ECMA-262 §16.2.1.12 `ParseJSONModule`).
    pub fn json_module(&mut self, url: &str, json: &str) -> Result<ModuleId, JsException> {
        self.enter(None, |cx| module::json_module(cx, url, json))
    }

    /// A module whose only export, `default`, is the string `text`.
    pub fn text_module(&mut self, url: &str, text: &str) -> Result<ModuleId, JsException> {
        self.vm.check_string_len(text.len())?;
        let value = self.vm.new_string(text);
        module::default_export_module(&mut self.vm, url, value)
    }

    /// A module whose only export, `default`, is a `Uint8Array` of `bytes`
    /// on an immutable `ArrayBuffer`.
    pub fn bytes_module(&mut self, url: &str, bytes: Vec<u8>) -> Result<ModuleId, JsException> {
        let value = self.vm.immutable_bytes(bytes)?;
        module::default_export_module(&mut self.vm, url, value)
    }

    pub fn link_module(&mut self, root: ModuleId, host: Option<&mut dyn HostTraceHook>) -> Result<(), JsException> {
        self.enter(host, |cx| module::link_module(cx, root))
    }

    pub fn evaluate_module(&mut self, root: ModuleId, host: Option<&mut dyn HostTraceHook>) -> Result<ObjId, JsException> {
        self.enter(host, |cx| module::evaluate_module(cx, root))
    }

    pub fn module_namespace(&mut self, module: ModuleId) -> Result<ObjId, JsException> {
        self.enter(None, |cx| module::module_namespace(cx, module))
    }

    pub fn deferred_module_namespace(&mut self, module: ModuleId) -> Result<ObjId, JsException> {
        self.enter(None, |cx| module::deferred_module_namespace(cx, module))
    }

    pub fn set_module_hooks(&mut self, hooks: Option<ModuleHooks>) { self.vm.module_hooks = hooks; }

    /// The hook of `import()` with a `type` attribute; without one such an
    /// import is a TypeError.
    pub fn set_typed_import_hook(&mut self, hook: Option<TypedImportHook>) { self.vm.typed_import_hook = hook; }

    /// The hook of `import.defer()`.
    pub fn set_deferred_import_hook(&mut self, hook: Option<DeferredImportHook>) { self.vm.deferred_import_hook = hook; }

    /// The hook of `import.source()`.
    pub fn set_source_import_hook(&mut self, hook: Option<SourceImportHook>) { self.vm.source_import_hook = hook; }

    /// Full dynamic import hook receiving `(referrer, specifier, phase, attributes)`
    /// for all `import()` / `import.defer()` / `import.source()` calls, including
    /// host-defined import attributes such as `{ with: { type: "css" } }`.
    pub fn set_attributed_import_hook(&mut self, hook: Option<AttributedImportHook>) {
        self.vm.attributed_import_hook = hook;
    }

    pub fn observe_promise(&mut self, promise: ObjId, on_fulfilled: ObjId, on_rejected: ObjId) -> ObjId {
        JsContext::new(&mut self.vm, None).await_handlers(promise, on_fulfilled, Some(on_rejected)).as_obj().unwrap()
    }

    /// Calls a function object from the host.
    pub fn call_function(
        &mut self,
        callee: ObjId,
        this_val: JsValue,
        args: &[JsValue],
        host: Option<&mut dyn HostTraceHook>,
    ) -> Result<JsValue, JsException> {
        self.enter(host, |cx| cx.call(JsValue::from_obj(callee), this_val, args))
    }

    /// One entry from the host: refuels, runs `f`, and on failure drops
    /// whatever the aborted script left on the VM's stacks.
    fn enter<T>(
        &mut self,
        host: Option<&mut dyn HostTraceHook>,
        f: impl FnOnce(&mut JsContext<'_>) -> Result<T, JsException>,
    ) -> Result<T, JsException> {
        let vm = &mut self.vm;
        let (frames, stack) = (vm.frames.len(), vm.stack.len());
        let marker = 0u8;
        if frames == 0 {
            vm.fuel = vm.budget.ops_remaining;
            vm.run_deadline = vm.budget.max_run_time.map(|limit| std::time::Instant::now() + limit);
            vm.budget_limit = None;
            vm.last_exception = JsValue::UNDEFINED;
            vm.native_stack_base = std::ptr::addr_of!(marker) as usize;
        }
        let mut cx = JsContext::new(vm, host);
        // Native callbacks can panic after publishing nested frames. Restore
        // the host entry boundary before propagating the original payload.
        let target = cx.vm.native_new_target;
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut cx))) {
            Ok(result) => result,
            Err(payload) => {
                cx.vm.reset_to(frames, stack);
                cx.vm.native_new_target = target;
                if frames == 0 { cx.vm.kept_alive.clear(); }
                std::panic::resume_unwind(payload)
            }
        };
        if frames == 0 {
            // The job is over: what it kept alive for `WeakRef` is weak again.
            cx.vm.kept_alive.clear();
        }
        if let Err(e) = &result {
            cx.vm.reset_to(frames, stack);
            match e {
                JsException::Thrown(v) => cx.vm.last_exception = *v,
                // What the aborted script held is garbage now: the next
                // entry starts from the live heap, not from the overrun.
                JsException::BudgetExceeded if frames == 0 => {
                    cx.vm.microtasks.clear();
                    cx.collect_garbage();
                    cx.vm.heap.grant_limit_headroom(cx.vm.budget.max_heap_bytes);
                }
                JsException::BudgetExceeded => {}
            }
        }
        result
    }

    /// Drains the FIFO job queue, sharing one execution budget across the checkpoint.
    pub fn run_microtasks(&mut self, host: Option<&mut dyn HostTraceHook>) -> Result<usize,JsException> {
        let mut host = host;
        self.collect_at_boundary(host.as_mut().map(|h| &mut **h));
        self.enter(host, |cx| cx.drain_jobs())
    }

    /// Between host turns (no frame running), the last turn's garbage goes
    /// before the next turn allocates, when the pacing says so
    /// (`gc_pacing.rs`). Queued jobs are roots, so a checkpoint about to
    /// run them is such a boundary too.
    fn collect_at_boundary(&mut self, host: Option<&mut (dyn HostTraceHook + '_)>) {
        if self.vm.frames.is_empty() && self.vm.heap.wants_boundary_collection() {
            JsContext::new(&mut self.vm, host).collect_garbage();
        }
    }

    pub fn has_pending_microtasks(&self) -> bool { !self.vm.microtasks.is_empty() }

    /// Promise rejection tracking: `(newly_unhandled, handled_after_report)`
    /// since the last call, each as `(promise, reason)`. Every promise in the
    /// first list is marked reported, so a handler attached to it later puts
    /// it in the second list of a later call (`rejectionhandled`). A promise
    /// that got a handler before this call is in neither.
    pub fn take_promise_rejections(&mut self) -> (Vec<(ObjId, JsValue)>, Vec<(ObjId, JsValue)>) {
        self.vm.take_promise_rejections(false)
    }

    /// A host that dispatches notifications as tasks marks each outstanding
    /// promise with Vm::finish_rejection_report only after event delivery.
    pub fn defer_promise_rejections(&mut self) -> (Vec<(ObjId, JsValue)>, Vec<(ObjId, JsValue)>) {
        self.vm.take_promise_rejections(true)
    }

    pub fn has_pending_rejections(&self) -> bool {
        self.vm.unhandled_rejections.len() > self.vm.stale_rejections || !self.vm.handled_rejections.is_empty()
    }

    /// Drains at most `max_jobs` in one execution budget. Each popped job,
    /// including one that throws, counts towards the cap. The error reporter
    /// shares the host and fuel of the checkpoint. Exceeding the cap aborts
    /// the checkpoint and discards outstanding jobs.
    pub fn run_microtasks_bounded(
        &mut self,
        max_jobs: usize,
        host: Option<&mut dyn HostTraceHook>,
        on_throw: impl FnMut(&mut JsContext<'_>, JsValue) -> Result<(), JsException>,
    ) -> Result<usize, JsException> {
        let mut host = host;
        self.collect_at_boundary(host.as_mut().map(|h| &mut **h));
        self.enter(host, |cx| cx.drain_jobs_bounded(max_jobs, on_throw))
    }

    /// Drops all pending microtasks.
    pub fn clear_microtasks(&mut self) {
        self.vm.microtasks.clear();
    }

    /// A constant-time snapshot, including nested work and failed parses.
    pub fn parse_stats(&self) -> ParseStats {
        self.vm.heap.parse_stats
    }

    /// Safepoint operations consumed by the last top-level host entry.
    pub fn last_ops_used(&self) -> u64 {
        self.vm.budget.ops_remaining.saturating_sub(self.vm.fuel)
    }

    pub fn enqueue_microtask(&mut self, func: ObjId, this_val: JsValue, args: Vec<JsValue>) {
        self.vm.enqueue_call(func,this_val,args);
    }

    pub fn create_promise(&mut self) -> (ObjId,ObjId,ObjId) {
        self.vm.create_promise()
    }

    /// Runs `f` with a context, as a native function would get one. For
    /// embedders that build objects or read properties from Rust.
    pub fn with_context<T>(
        &mut self,
        host: Option<&mut dyn HostTraceHook>,
        f: impl FnOnce(&mut JsContext<'_>) -> Result<T, JsException>,
    ) -> Result<T, JsException> {
        self.enter(host, f)
    }

    /// A function object backed by `f`. It is not yet reachable from script:
    /// store it (`set_global`, a property) before the next collection.
    pub fn register_native_fn(&mut self, name: &str, length: u16, f: NativeCallback) -> ObjId {
        self.vm.new_native_fn(name, length, f, false)
    }

    pub fn register_host_class(&mut self, class: HostClassDef) -> HostClassId {
        self.vm.register_host_class(class)
    }

    /// A wrapper for the host object `data_id` of class `class_id`. The
    /// collector reports its tracing and its death to the `HostTraceHook`.
    pub fn create_host_object(&mut self, class_id: HostClassId, data_id: u64, proto: Option<ObjId>) -> ObjId {
        let proto = proto.unwrap_or(self.vm.realm.object_proto);
        self.vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id })
    }

    pub fn set_global(&mut self, name: &str, val: JsValue) {
        let key = self.vm.atoms.intern(name);
        self.vm.define_value(self.vm.global, key, val, PropFlags::DEFAULT);
    }

    /// The global `name`: a `let`/`const` binding or a property of the
    /// global object. `undefined` when there is none.
    pub fn get_global(&mut self, name: &str) -> JsValue {
        let Some(key) = self.vm.atoms.lookup(name) else { return JsValue::UNDEFINED };
        if let Some((v, _)) = self.vm.global_lex.get(&key) {
            return if v.is_hole() { JsValue::UNDEFINED } else { v };
        }
        let global = self.vm.global;
        self.enter(None, |cx| cx.get_prop(global, key, JsValue::from_obj(global))).unwrap_or(JsValue::UNDEFINED)
    }

    /// `String(val)` as a Rust string.
    pub fn to_rust_string(&mut self, val: JsValue) -> Result<String, JsException> {
        self.enter(None, |cx| {
            if let Some(sym) = val.as_sym() {
                let d = cx.vm.atoms.symbol_description(Atom(sym.0));
                return Ok(format!("Symbol({})", d.as_deref().unwrap_or("")));
            }
            cx.to_string(val).map(|s| s.to_string())
        })
    }

    /// A string value. Like every unrooted value, it lives until the next
    /// collection unless script or the host hook holds it. Panics when `s`
    /// is 4 GiB or longer: string lengths are `u32`.
    pub fn new_string(&mut self, s: &str) -> JsValue {
        self.vm.new_string(s)
    }

    /// A readable form of an exception: `TypeError: message` for an error
    /// object, the string form of any other thrown value.
    pub fn describe_exception(&mut self, e: &JsException) -> String {
        match *e {
            JsException::BudgetExceeded => "BudgetExceeded".to_string(),
            JsException::Thrown(v) => match self.to_rust_string(v) {
                Ok(s) => s,
                Err(_) => "uncaught exception".to_string(),
            },
        }
    }

    /// Releases the host's permanent root for a detached secondary realm.
    /// Its slot can be reused after GC. Discard the realm ID on success.
    pub fn drop_realm(&mut self, realm: RealmId) -> bool {
        self.vm.drop_realm(realm)
    }

    pub fn collect_garbage(&mut self, host: Option<&mut dyn HostTraceHook>) {
        let mut cx = JsContext::new(&mut self.vm, host);
        cx.collect_garbage();
    }

    /// Test mode: collect at every safepoint, so a missing root fails fast.
    pub fn set_stress_gc(&mut self, on: bool) {
        self.vm.stress_gc = on;
        if on { self.vm.heap.safepoint_threshold.set(u32::MAX); }
    }

    /// Bytes the heap budget has left, what is garbage by now not given back.
    /// Running script is held to it; a host that loads code without running
    /// any has to ask.
    pub fn heap_room(&self) -> usize {
        self.vm.budget.max_heap_bytes.saturating_sub(self.vm.heap.total_allocated_bytes())
    }

    pub fn heap_stats(&self) -> HeapStats {
        self.vm.heap.stats()
    }

    /// Function counts: all, stubs not yet compiled, stubs compiled on
    /// their first call (`lazy.rs`).
    pub fn lazy_func_stats(&self) -> lazy::LazyFuncStats {
        self.vm.heap.lazy_func_stats()
    }

    /// Whether code compiled from now on keeps inner functions as stubs
    /// until their first call (on by default).
    pub fn set_lazy_functions(&mut self, on: bool) {
        self.vm.heap.lazy_functions = on;
    }

    /// The compiled-script cache scripts of this runtime go through (the
    /// process cache by default).
    pub fn set_code_cache(&mut self, choice: CodeCacheChoice) {
        self.vm.heap.code_cache = choice;
    }

    /// A collection at a moment the host chooses (an idle frame, the end of
    /// a task), so the next one is less likely to fall inside a busy frame.
    /// Collects when a collection is due or at least `min_garbage_bytes`
    /// were allocated since the last one, and only between turns: never
    /// while script runs (a native callback's locals are not roots). The
    /// host's unrooted values die as at any collection. True if it collected.
    pub fn maybe_collect_idle(&mut self, host: Option<&mut dyn HostTraceHook>, min_garbage_bytes: usize) -> bool {
        let heap = &self.vm.heap;
        if !self.vm.frames.is_empty() || (!heap.gc_needed && heap.allocated_since_gc() < min_garbage_bytes) {
            return false;
        }
        self.collect_garbage(host);
        true
    }

    pub fn budget(&self) -> JsBudget {
        self.vm.budget
    }

    /// The limit behind the last `JsException::BudgetExceeded`, until the next entry from the host.
    pub fn last_budget_limit(&self) -> Option<BudgetLimit> {
        self.vm.budget_limit
    }

    pub fn set_budget(&mut self, budget: JsBudget) {
        self.vm.budget = budget;
        self.vm.heap.update_gc_threshold(budget.max_heap_bytes);
    }

    /// Supplies the current time to the realm.
    pub fn set_clock_hook(&mut self, hook: Option<ClockHook>) {
        self.vm.clock_hook = hook;
    }

    /// Sets the default locale for Intl and locale-aware string methods in
    /// every realm of this VM. Invalid or unsupported tags leave it unchanged.
    pub fn set_default_locale(&mut self, tag: &str) -> bool {
        use crate::builtins::intl::locale_tag::{best_available_locale, canonical_tag};
        let Some(locale) = canonical_tag(tag).and_then(|tag| best_available_locale(&tag)) else { return false };
        self.vm.default_locale = locale;
        true
    }

    pub fn set_timezone_iana(&mut self, name: &str) -> bool {
        if name.eq_ignore_ascii_case("UTC") || name.eq_ignore_ascii_case("Etc/UTC") {
            self.set_timezone_offset(0);
            return true;
        }
        let Some(zone) = crate::builtins::intl::tz_rules::lookup_tz(name) else { return false };
        self.vm.timezone_iana = Some(zone);
        let now = self.vm.clock_hook.as_mut().map_or_else(
            || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |t| t.as_millis() as f64),
            |clock| clock(),
        );
        self.vm.timezone_offset_east_minutes = self.vm.local_offset_east_minutes_at(now);
        true
    }

    pub fn set_safari_compat(&mut self, on: bool) { self.vm.safari_compat = on; }

    pub fn set_timezone_offset(&mut self, offset_east_minutes: i32) {
        self.vm.timezone_iana = None;
        self.vm.timezone_offset_east_minutes = offset_east_minutes;
    }

    /// Routes console output to the hook or buffers it for `take_console_output`.
    pub fn set_console_hook(&mut self, hook: Option<ConsoleHook>) {
        self.vm.console_hook = hook;
    }

    pub fn take_console_output(&mut self) -> Vec<String> {
        std::mem::take(&mut self.vm.console_lines)
    }
}

/// Compiles a source text module into `vm`'s module table; a source that
/// does not parse throws a SyntaxError naming `url`.
pub(crate) fn compile_module_in(vm: &mut vm::Vm, source: &str, url: &str) -> Result<ModuleId, JsException> {
    let id = ModuleId(vm.modules.len() as u32);
    let lazy = vm.heap.lazy_functions;
    let compiled = vm.parse_and_compile(
        |atoms| parser::parse_module_with_lazy(source, atoms, lazy),
        |p, atoms, heap| compiler::compile_module(p, id, url.into(), atoms, heap),
    );
    vm.charge_atoms();
    match compiled {
        Ok(module) => {
            vm.modules.push(module);
            vm.heap.note_alloc(std::mem::size_of::<module::ModuleRecord>());
            Ok(id)
        }
        Err(e) => {
            let exc = vm.throw_error(ErrorKind::SyntaxError, &format!("{} ({}:{})", e.message, url, e.line));
            if let JsException::Thrown(v) = exc { vm.last_exception = v; }
            Err(exc)
        }
    }
}

#[cfg(test)]
mod slice0_tests {
    use super::*;

    #[test]
    fn detach_keyed_array_buffer_blocks_transfer_and_keyless_detach() {
        let mut rt = JsRuntime::new();
        let bytes = vec![1, 2];
        let allocation = bytes.as_ptr();
        let obj = rt.vm.new_array_buffer_with_detach_key(bytes, 19);
        rt.set_global("ab", JsValue::from_obj(obj));
        rt.eval("new Uint8Array(ab)[1] = 3", "key.js").unwrap();
        for method in ["transfer", "transferToFixedLength", "transferToImmutable"] {
            let err = rt.eval(&format!("ab.{method}()"), "key.js").unwrap_err();
            assert_eq!(rt.exception_error_name(&err).as_deref(), Some("TypeError"), "{method}");
        }
        assert!(!rt.detach_array_buffer(obj));
        assert!(!rt.vm.is_transferable_array_buffer(obj));
        assert!(rt.vm.take_transferable_array_buffer(obj).is_none());
        let mut parked = Vec::new();
        assert!(!rt.vm.swap_array_buffer_with_key(obj, 20, &mut parked));
        assert!(rt.vm.detach_array_buffer_with_key(obj, 20).is_none());
        assert!(rt.vm.swap_array_buffer_with_key(obj, 19, &mut parked));
        assert_eq!(parked, [1, 3]);
        assert_eq!(parked.as_ptr(), allocation);
        assert!(rt.vm.swap_array_buffer_with_key(obj, 19, &mut parked));
        let bytes = rt.vm.detach_array_buffer_with_key(obj, 19).unwrap();
        assert_eq!(bytes.as_ptr(), allocation);
        assert_eq!(rt.eval("ab.byteLength", "key.js").unwrap().as_int(), Some(0));
        let dead = rt.vm.new_array_buffer_with_detach_key(vec![4], 20);
        rt.collect_garbage(None);
        assert!(!rt.vm.heap.has_detach_key(dead));
    }

    #[test]
    fn js_detach_array_buffer_invalidates_views() {
        let mut rt = JsRuntime::new();
        rt.eval(
            "globalThis.ab = new ArrayBuffer(16);
             globalThis.u8 = new Uint8Array(ab);
             u8[0] = 0xAA; u8[1] = 0x55;
             globalThis.f32 = new Float32Array(ab, 4, 2);
             globalThis.dv = new DataView(ab, 8, 8);",
            "detach.js",
        )
        .expect("setup buffers");

        let ab = rt.get_global("ab");
        let u8v = rt.get_global("u8");
        let f32v = rt.get_global("f32");
        let dv = rt.get_global("dv");
        let ab_obj = ab.as_obj().expect("ArrayBuffer object");

        rt.with_context(None, |cx| {
            assert_eq!(cx.vm.as_bytes_view(ab).map(|b| b.len()), Some(16));
            assert_eq!(cx.vm.as_bytes_view(u8v).map(|b| &b[..2]), Some(&[0xAA, 0x55][..]));
            assert_eq!(cx.vm.as_bytes_view(f32v).map(|b| b.len()), Some(8));
            assert_eq!(cx.vm.as_bytes_view(dv).map(|b| b.len()), Some(8));

            assert!(cx.vm.detach_array_buffer(ab_obj));

            assert!(cx.vm.as_bytes_view(ab).is_none());
            assert!(cx.vm.as_bytes_view(u8v).is_none());
            assert!(cx.vm.as_bytes_view(f32v).is_none());
            assert!(cx.vm.as_bytes_view(dv).is_none());
            Ok(())
        })
        .expect("detach check");

        let byte_len = rt.eval("ab.byteLength", "check.js").expect("byteLength");
        assert_eq!(byte_len.as_int(), Some(0));
    }
}
