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

pub mod ast;
pub mod atom;
pub mod bigint;
mod builtins;
pub mod bytecode;
pub mod compiler;
pub mod conformance;
pub mod error;
pub mod gc;
pub mod lexer;
pub mod module;
pub use module::{ModuleHooks, ModuleId, ModuleType, TypedImportHook};
pub mod object;
pub mod parser;
pub mod regexp;
pub mod scope;
pub mod shape;
pub mod token;
pub mod value;
pub mod vm;

pub use atom::Atom;
pub use bytecode::JsBudget;
pub use error::{ErrorKind, JsException};
pub use gc::{GcTracer, HeapStats, HostTraceHook};
pub use object::{HostClassDef, HostClassId, ObjectKind, PropFlags};
pub use value::{JsValue, ObjId, StrId, SymId};
pub use vm::{ClockHook, ConsoleHook, JsContext, NativeCallback};

use vm::Vm;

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
    let compiled = parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, source_name));
    vm.charge_atoms();
    let func = match compiled {
        Ok(f) => f,
        Err(e) => {
            let message = format!("{} ({}:{})", e.message, filename, e.line);
            let exc = vm.throw_error(ErrorKind::SyntaxError, &message);
            if let JsException::Thrown(v) = exc {
                vm.last_exception = v;
            }
            return Err(exc);
        }
    };
    Ok(vm.alloc_object(
        Some(vm.realm.function_proto),
        ObjectKind::Closure { func, upvalues: Vec::new(), home_object: None, field_init: None, is_arrow: false },
    ))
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
    // An immutable buffer is never detached.
    if vm.heap.is_immutable(obj) {
        return false;
    }
    match &mut vm.heap.obj_mut(obj).kind {
        ObjectKind::ArrayBuffer { data, detached } => {
            *data = Vec::new();
            *detached = true;
            true
        }
        _ => false,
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
    pub fn new() -> Self {
        Self::with_budget(JsBudget::default())
    }

    /// A runtime whose every entry from the host (`eval`, `call_function`)
    /// gets `budget.ops_remaining` safepoints of fuel.
    pub fn with_budget(budget: JsBudget) -> Self {
        JsRuntime { vm: Vm::new(budget) }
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
        let vm = &mut self.vm;
        vm.fuel = vm.budget.ops_remaining;
        let script = compile_script_closure(vm, source, filename).map_err(|e| (EvalPhase::Parse, e))?;
        let this = JsValue::from_obj(vm.global);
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
    /// text or bytes is met with `text_module` or `bytes_module`.
    pub fn module_request_types(&self, module: ModuleId) -> &[ModuleType] {
        &self.vm.modules[module.0 as usize].request_types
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

    pub fn set_module_hooks(&mut self, hooks: Option<ModuleHooks>) { self.vm.module_hooks = hooks; }

    /// The hook of `import()` with a `type` attribute; without one such an
    /// import is a SyntaxError.
    pub fn set_typed_import_hook(&mut self, hook: Option<TypedImportHook>) { self.vm.typed_import_hook = hook; }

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
            vm.last_exception = JsValue::UNDEFINED;
            vm.native_stack_base = std::ptr::addr_of!(marker) as usize;
        }
        let mut cx = JsContext::new(vm, host);
        let result = f(&mut cx);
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
                JsException::BudgetExceeded if frames == 0 => { cx.vm.microtasks.clear(); cx.collect_garbage(); },
                JsException::BudgetExceeded => {}
            }
        }
        result
    }

    /// Drains the FIFO job queue, sharing one execution budget across the checkpoint.
    pub fn run_microtasks(&mut self, host: Option<&mut dyn HostTraceHook>) -> Result<usize,JsException> {
        self.enter(host, |cx| cx.drain_jobs())
    }

    pub fn has_pending_microtasks(&self) -> bool { !self.vm.microtasks.is_empty() }

    /// Promise rejection tracking: `(newly_unhandled, handled_after_report)`
    /// since the last call, each as `(promise, reason)`. Every promise in the
    /// first list is marked reported, so a handler attached to it later puts
    /// it in the second list of a later call (`rejectionhandled`). A promise
    /// that got a handler before this call is in neither.
    pub fn take_promise_rejections(&mut self) -> (Vec<(ObjId, JsValue)>, Vec<(ObjId, JsValue)>) {
        self.vm.take_promise_rejections()
    }

    pub fn has_pending_rejections(&self) -> bool {
        !self.vm.unhandled_rejections.is_empty() || !self.vm.handled_rejections.is_empty()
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
        self.enter(host, |cx| cx.drain_jobs_bounded(max_jobs, on_throw))
    }

    /// Drops all pending microtasks.
    pub fn clear_microtasks(&mut self) {
        self.vm.microtasks.clear();
    }

    /// Safepoint operations consumed by the last top-level host entry.
    pub fn last_ops_used(&self) -> u64 {
        self.vm.budget.ops_remaining.saturating_sub(self.vm.fuel)
    }

    pub fn enqueue_microtask(&mut self, func: ObjId, this_val: JsValue, args: Vec<JsValue>) {
        self.vm.enqueue_call(func,this_val,args);
    }

    pub fn create_promise(&mut self) -> (ObjId,ObjId,ObjId) {
        let p=self.vm.pending_promise(self.vm.realm.promise_proto);
        let (resolve,reject)=self.vm.resolving_functions(p);
        (p,resolve,reject)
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
        self.vm.host_classes.push(class);
        HostClassId(self.vm.host_classes.len() as u32 - 1)
    }

    /// A wrapper for the host object `data_id` of class `class_id`. The
    /// collector reports its tracing and its death to the `HostTraceHook`.
    pub fn create_host_object(&mut self, class_id: HostClassId, data_id: u64, proto: Option<ObjId>) -> ObjId {
        let proto = proto.unwrap_or(self.vm.realm.object_proto);
        self.vm.alloc_object(Some(proto), ObjectKind::Host { class_id, data_id, internal: Vec::new() })
    }

    pub fn set_global(&mut self, name: &str, val: JsValue) {
        let key = self.vm.atoms.intern(name);
        self.vm.define_value(self.vm.global, key, val, PropFlags::DEFAULT);
    }

    /// The global `name`: a `let`/`const` binding or a property of the
    /// global object. `undefined` when there is none.
    pub fn get_global(&mut self, name: &str) -> JsValue {
        let Some(key) = self.vm.atoms.lookup(name) else { return JsValue::UNDEFINED };
        if let Some(&(v, _)) = self.vm.global_lex.get(&key) {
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
    /// collection unless script or the host hook holds it.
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

    pub fn collect_garbage(&mut self, host: Option<&mut dyn HostTraceHook>) {
        let mut cx = JsContext::new(&mut self.vm, host);
        cx.collect_garbage();
    }

    /// Test mode: collect at every safepoint, so a missing root fails fast.
    pub fn set_stress_gc(&mut self, on: bool) {
        self.vm.stress_gc = on;
    }

    pub fn heap_stats(&self) -> HeapStats {
        self.vm.heap.stats()
    }

    pub fn budget(&self) -> JsBudget {
        self.vm.budget
    }

    pub fn set_budget(&mut self, budget: JsBudget) {
        self.vm.budget = budget;
        self.vm.heap.update_gc_threshold(budget.max_heap_bytes);
    }

    /// Supplies the current time to the realm.
    pub fn set_clock_hook(&mut self, hook: Option<ClockHook>) {
        self.vm.clock_hook = hook;
    }

    pub fn set_timezone_offset(&mut self, offset_east_minutes: i32) {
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
    let compiled = parser::parse_module(source, &mut vm.atoms)
        .and_then(|p| compiler::compile_module(p, id, url.into(), &vm.atoms, &mut vm.heap));
    vm.charge_atoms();
    match compiled {
        Ok(module) => {
            vm.modules.push(module);
            Ok(id)
        }
        Err(e) => {
            let exc = vm.throw_error(ErrorKind::SyntaxError, &format!("{} ({}:{})", e.message, url, e.line));
            if let JsException::Thrown(v) = exc { vm.last_exception = v; }
            Err(exc)
        }
    }
}
