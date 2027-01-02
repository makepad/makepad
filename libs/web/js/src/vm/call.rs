#![forbid(unsafe_code)]
use super::*;
use crate::object::{ClosureData, JsObject};
use crate::reg_bytecode::{find_handler, NO_REG};

const INLINE_NATIVE_ARGS: usize = 8;

enum ClosureCall {
    Ordinary,
    Tail,
    Construct { target: JsValue, derived: bool },
}

impl Vm {
    #[inline]
    fn capture_bindings(&mut self, code: &FunctionBytecode, base: usize, private: bool) -> ClosureData {
        ClosureData::capture(code.upvalue_descs.iter().map(|d| {
            if !d.is_local { return self.upvalue_id(d.index); }
            let slot = base + d.index as usize;
            if private {
                self.heap.alloc_upvalue(Upvalue::Closed(self.stack[slot]))
            } else {
                self.capture_upvalue(slot)
            }
        }))
    }

    /// Ordinary constructors with the default shape keep prototype in slot 2.
    #[inline]
    pub(super) fn ordinary_constructor_slot(&self, obj: ObjId) -> Option<JsValue> {
        let o = self.heap.obj(obj);
        if (o.shape_flags & crate::object_slots::IC_OWN_MASK) != self.realm.ctor_shape.0 { return None; }
        Some(o.inline_slots[2])
    }

    /// Notes the `Function.prototype.call` and `apply` the realm just installed.
    pub(super) fn note_call_natives(&mut self) {
        let proto = self.realm.function_proto;
        for (slot, key) in [Atom::CALL, Atom::APPLY].into_iter().enumerate() {
            let Some((SlotValue::Data(f), _)) = self.get_own(proto, key) else { continue };
            if let Some(&ObjectKind::NativeFn { func, .. }) = f.as_obj().map(|o| &self.heap.obj(o).kind) {
                self.realm.call_natives[slot] = func;
            }
        }
    }

    /// Whether `callee` is the running realm's own `Function.prototype.call`, or `apply` for `which` 1.
    pub(super) fn is_forwarder(&self, callee: JsValue, which: usize) -> bool {
        callee.as_obj().is_some_and(|f| {
            matches!(self.heap.obj(f).kind, ObjectKind::NativeFn { func, .. } if func == self.realm.call_natives[which])
                && (self.realms.is_empty() || self.fn_realm(f) == self.current_realm)
        })
    }

    /// Whether calling `callee` calls its receiver, with the arguments after the first.
    pub fn jit_is_call_callee(&self, callee: JsValue) -> bool {
        self.is_forwarder(callee, 0)
    }

    /// Whether a call of `f` can take the place of the `call` or `apply` that makes it.
    fn forwards_to(&self, f: JsValue) -> bool {
        f.as_obj().is_some_and(|f| {
            matches!(self.heap.obj(f).kind, ObjectKind::Closure { .. } | ObjectKind::NativeFn { .. } | ObjectKind::BoundFn(_))
        })
    }

    /// Prepares the `ForwardCall` of frame `fi` whose window `[apply, f, this, _]` is at `at`,
    /// with the `arguments` local at `object`. The stack then ends with the window to call,
    /// whose argument count this returns: that of `f` itself while the object was not needed
    /// yet, or else of `apply`.
    pub fn forward_arguments(&mut self, fi: usize, at: usize, object: usize) -> usize {
        if self.stack[object].is_hole() {
            let frame = &self.frames[fi];
            let code = self.heap.func(frame.func);
            let strict = code.strict();
            // The object of a sloppy function follows its parameters.
            if (strict || !code.mutates_param()) && self.is_forwarder(self.stack[at], 1) && self.forwards_to(self.stack[at + 1]) {
                let (start, argc) = (frame.args_start as usize, frame.args_len as usize);
                let (base, args) = (frame.base as usize, at + 2);
                let this = self.stack[args];
                self.stack[at] = self.stack[at + 1];
                self.stack[at + 1] = this;
                self.stack.set_len(args + argc);
                if frame.args_start == u32::MAX {
                    self.stack.copy_within(base..base + argc, args);
                } else {
                    self.stack[args..].copy_from_slice(&self.saved_args[start..start + argc]);
                }
                return argc;
            }
            self.stack[object] = super::ops::build_frame_arguments(self, fi, strict, strict);
        }
        self.stack[at + 3] = self.stack[object];
        self.stack.truncate(at + 4);
        2
    }

    /// Pushes what `CreateListFromArrayLike` reads from an `arguments` object
    /// whose `length` and indices are own data properties; `false`, pushing
    /// nothing, when the read could run script or reach the prototype chain.
    fn push_arguments_list(&mut self, o: ObjId) -> bool {
        if !matches!(self.heap.obj(o).kind, ObjectKind::Arguments(_)) {
            return false;
        }
        let Some((SlotValue::Data(len), _)) = self.get_own(o, Atom::LENGTH) else { return false };
        let Some(len) = len.as_int().and_then(|n| u32::try_from(n).ok()) else { return false };
        let top = self.stack.len();
        for i in 0..len {
            match Atom::from_index(i).and_then(|key| self.get_own(o, key)) {
                Some((SlotValue::Data(v), _)) => self.stack.push(v),
                _ => {
                    self.stack.truncate(top);
                    return false;
                }
            }
        }
        true
    }
}

impl JsContext<'_> {
    #[cold]
    fn compile_lazy(&mut self, func: FuncId) -> JsResult<()> {
        self.vm.compile_lazy(func)?;
        self.vm.heap.remember_function(func);
        if let Some(hook) = self.vm.lazy_children_hook {
            if !self.vm.heap.func(func).children.is_empty() {
                hook(self, func);
            }
        }
        Ok(())
    }

    /// `callee.call(this, ...args)`
    pub fn call(&mut self, callee: JsValue, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
        self.call_or_construct(callee, this, args, None)
    }

    /// `new callee(...args)`, with `new_target` as `new.target`.
    pub fn construct(&mut self, callee: JsValue, args: &[JsValue], new_target: JsValue) -> JsResult<JsValue> {
        self.call_or_construct(callee, JsValue::UNDEFINED, args, Some(new_target))
    }

    fn call_or_construct(
        &mut self,
        callee: JsValue,
        this: JsValue,
        args: &[JsValue],
        new_target: Option<JsValue>,
    ) -> JsResult<JsValue> {
        // Each call from native code nests the interpreter on the native
        // stack: script that recurses through them overflows as a RangeError.
        if self.vm.native_stack_remaining() == 0 {
            return Err(self.vm.range_error("Maximum call stack size exceeded"));
        }
        let entry = self.vm.frames.len();
        // A builtin calling back into a simple function has its arguments
        // already in a slice. Reuse the interpreter's guarded leaf without
        // constructing a register window or starting a native chain.
        if self.vm.native_depth != 0 && new_target.is_none() && entry < self.vm.budget.max_call_depth {
            let callback = |vm: &Vm| {
                let oid = callee.as_obj()?;
                let func = vm.closure_func(oid)?;
                let leaf = vm.heap.func(func).leaf()?;
                vm.arm_pending_safepoint();
                leaf.result(vm, func, None, oid, this, args)
            };
            if let Some(crate::jit::LeafResult::Returned { value, entries }) = callback(self.vm) {
                self.vm.fuel -= u64::from(entries);
                return Ok(value);
            }
        }
        let sp = self.vm.stack.len();
        self.vm.stack.push(callee);
        self.vm.stack.push(this);
        self.vm.stack.extend_from_slice(args);
        let result = match self.invoke(args.len(), new_target) {
            Ok(true) => self.run(entry),
            Ok(false) => Ok(self.vm.stack.pop().unwrap_or(JsValue::UNDEFINED)),
            Err(e) => Err(e),
        };
        if result.is_err() {
            self.vm.stack.truncate(sp);
        }
        result
    }

    /// `GetFunctionRealm(obj)` (ECMA-262 §7.3.24): unwraps bound functions and
    /// proxies (throwing TypeError if revoked) and returns the target's realm.
    pub(crate) fn get_function_realm(&mut self, mut obj: ObjId) -> JsResult<super::realm::RealmId> {
        loop {
            self.vm.tick()?;
            match self.vm.heap.obj(obj).kind {
                ObjectKind::BoundFn(ref b) => obj = b.target,
                ObjectKind::WrappedFunction { realm, .. } => return Ok(realm),
                ObjectKind::Proxy { target, handler, .. } => {
                    if handler == ObjId::NONE {
                        return Err(self.vm.type_error("Cannot perform 'GetFunctionRealm' on a proxy that has been revoked"));
                    }
                    obj = target;
                }
                _ => return Ok(self.vm.fn_realm(obj)),
            }
        }
    }

    /// The prototype a constructor call gives its new object:
    /// `new_target.prototype`, or `fallback` translated to `GetFunctionRealm(new_target)`
    /// when `new_target.prototype` is not an object (ECMA-262 §10.1.14).
    pub fn prototype_for_new(&mut self, new_target: JsValue, fallback: ObjId) -> JsResult<ObjId> {
        match new_target.as_obj() {
            Some(nt) => {
                if let Some(raw) = self.vm.ordinary_constructor_slot(nt) {
                    if let Some(proto) = raw.as_obj() {
                        return Ok(proto);
                    }
                    if raw.is_hole() {
                        return Ok(self.vm.materialize_fn_prototype(nt, 2).as_obj().unwrap());
                    }
                }
                let p = self.get_prop(nt, Atom::PROTOTYPE, new_target)?;
                if let Some(proto) = p.as_obj() {
                    return Ok(proto);
                }
                let nt_realm = self.get_function_realm(nt)?;
                Ok(self.vm.translate_realm_proto(fallback, nt_realm))
            }
            None => Ok(fallback),
        }
    }

    pub(super) fn not_callable(&mut self, v: JsValue, what: &str) -> JsException {
        let shown = if v.is_object() {
            "object".to_string()
        } else {
            match self.to_string(v) {
                Ok(s) => s.to_string(),
                Err(e) => return e,
            }
        };
        self.vm.located_type_error(&format!("{shown} is not {what}"))
    }

    /// A call (or `new`) instruction: `invoke` on the `argc` arguments laid
    /// out on the stack, with the callee as `new.target` of a construction.
    /// Kept out of the interpreter loop's frame, which native recursion
    /// stacks up.
    #[inline]
    pub(super) fn call_op(&mut self, argc: usize, construct: bool) -> JsResult<bool> {
        let first = self.vm.stack.len() - argc;
        let callee = self.vm.stack[first - 2];
        if !construct && self.vm.native_depth < MAX_NATIVE_DEPTH {
            if let Some(value) = crate::builtins::math::numeric_call(self.vm, callee, &self.vm.stack[first..]) {
                self.vm.stack.truncate(first - 1);
                self.vm.stack[first - 2] = value;
                self.vm.arm_pending_safepoint();
                return Ok(false);
            }
        }
        match self.invoke(argc, construct.then_some(callee)) {
            Ok(pushed) => Ok(pushed),
            Err(e) => Err(self.call_site_error(e, callee, construct)),
        }
    }

    /// Bind `this` in the callee realm, then install the frame. A failed
    /// binding must leave the caller's frame, arguments and realm in place.
    fn enter_closure(
        &mut self,
        func: FuncId,
        closure: ObjId,
        func_slot: usize,
        caller: realm::RealmId,
        call: ClosureCall,
    ) -> JsResult<()> {
        // Parameter writes (including captures) and frame size are only
        // known after emitting the function's code.
        if self.vm.heap.func(func).call & crate::bytecode::CALL_CHECK_CAPTURES != 0 && !self.vm.jit_closure_ready(closure) {
            self.vm.heap.materialize_captures(closure);
        }
        let code = self.vm.heap.func(func);
        let argc = self.vm.stack.len() - func_slot - 2;
        let args = FrameArgs::for_call(code, argc);
        let (param_count, frame_size) = (code.param_count, code.frame_size);
        let async_frame = code.is_async() && !code.is_generator();
        let receiver = self.vm.stack[func_slot + 1];
        let (this, new_target) = match call {
            ClosureCall::Construct { target, derived } => {
                let value = if derived {
                    Ok(JsValue::HOLE)
                } else {
                    self.prototype_for_new(target, self.vm.realm.object_proto).map(|proto| {
                        JsValue::from_obj(self.vm.alloc_object(Some(proto), ObjectKind::Ordinary))
                    })
                };
                (value, Some(target))
            }
            // OrdinaryCallBindThis boxes primitives and substitutes the global object
            // for a nullish receiver only in sloppy, non-arrow functions.
            _ if code.strict() || code.is_arrow() || receiver.is_object() => (Ok(receiver), None),
            _ if receiver.is_nullish() => (Ok(JsValue::from_obj(self.vm.global_this())), None),
            _ => (self.to_object(receiver).map(JsValue::from_obj), None),
        };
        let vm = &mut *self.vm;
        vm.stack[func_slot + 1] = this.map_err(|err| {
            vm.switch_realm(caller);
            err
        })?;

        let (base, caller_realm) = if matches!(call, ClosureCall::Tail) {
            let old = vm.frames.pop().expect("frame");
            if old.args_start != u32::MAX {
                vm.saved_args.truncate(old.args_start as usize);
            }
            let base = old.base as usize;
            if !vm.open_upvalues.is_empty() {
                vm.close_upvalues(base);
            }
            vm.stack.copy_within(func_slot..func_slot + argc + 2, base - 2);
            vm.stack.truncate(base + argc);
            (base, old.caller_realm)
        } else {
            (func_slot + 2, caller)
        };
        let (args_start, args_len) = args.capture(vm, base);
        vm.stack.resize(base + param_count as usize, JsValue::UNDEFINED);
        vm.stack.resize(base + frame_size as usize, JsValue::UNDEFINED);
        vm.heap.func(func).load_const_regs(&mut vm.stack[base..]);
        let kind = if async_frame {
            FrameKind::Async { promise: vm.pending_promise(vm.realm.promise_proto), caller_waiting: true }
        } else {
            FrameKind::Normal
        };
        vm.heap.ensure_ic_table(func);
        vm.frames.push(CallFrame {
            kind,
            func,
            closure,
            caller_realm,
            is_construct: new_target.is_some(),
            native_retired: false,
            pc: 0,
            base: base as u32,
            frame_size,
            ret_reg: 0,
            args_start,
            args_len,
            new_target: new_target.unwrap_or(JsValue::UNDEFINED),
        });
        Ok(())
    }

    /// A compiled same-realm closure can reuse the current register window.
    /// On a miss, keep every operand intact for the full tail-call path.
    pub(super) fn try_window_tail_call(&mut self, slot: usize, argc: usize) -> JsResult<Option<FuncId>> {
        let vm = &mut *self.vm;
        let frame = vm.frames.last().expect("frame");
        if frame.kind != FrameKind::Normal || frame.is_construct { return Ok(None); }
        let Some(oid) = vm.stack[slot].as_obj() else { return Ok(None) };
        let ObjectKind::Closure { func, .. } = vm.heap.obj(oid).kind else { return Ok(None) };
        if !vm.heap.func(func).calls_inline() || vm.fn_realm(oid) != vm.current_realm { return Ok(None); }
        vm.stack.truncate(slot + 2 + argc);
        self.enter_closure(func, oid, slot, self.vm.current_realm, ClosureCall::Tail)?;
        Ok(Some(func))
    }

    /// Proper tail call (ECMA-262 §15.10) of the window that ends the
    /// stack. A non-class JS closure replaces the running normal,
    /// non-construct frame (`None`). Any other call runs to completion and
    /// its result is the value the running frame returns (`Some`).
    pub(super) fn tail_call_op(&mut self, mut argc: usize) -> JsResult<Option<JsValue>> {
        let can_reuse = self.vm.frames.last().is_some_and(|f| f.kind == FrameKind::Normal && !f.is_construct);
        if !can_reuse {
            return self.call_to_completion(argc, false);
        }
        loop {
            let func_slot = self.vm.stack.len() - argc - 2;
            let callee = self.vm.stack[func_slot];
            let Some(oid) = callee.as_obj() else {
                return self.call_to_completion(argc, false);
            };
            match &self.vm.heap.obj(oid).kind {
                ObjectKind::BoundFn(b) => {
                    let (target, bound_this, bound_args) = (b.target, b.bound_this, b.bound_args.to_vec());
                    let vm = &mut *self.vm;
                    vm.stack[func_slot] = JsValue::from_obj(target);
                    vm.stack[func_slot + 1] = bound_this;
                    argc += bound_args.len();
                    vm.stack.insert_slice(func_slot + 2, &bound_args);
                }
                ObjectKind::Closure { func, .. } => {
                    let func = *func;
                    if self.vm.heap.func(func).ops.is_empty() {
                        self.compile_lazy(func)?;
                    }
                    let kind = self.vm.heap.func(func).kind;
                    if matches!(kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor) {
                        return self.call_to_completion(argc, false);
                    }
                    let caller = self.vm.current_realm;
                    if !self.vm.realms.is_empty() {
                        self.vm.switch_realm(self.vm.fn_realm(oid));
                    }
                    self.enter_closure(func, oid, func_slot, caller, ClosureCall::Tail)?;
                    return Ok(None);
                }
                _ => return self.call_to_completion(argc, false),
            }
        }
    }

    /// Runs the call of the window that ends the stack to completion: the
    /// result of a tail call that cannot replace the running frame. A JS
    /// callee nests the interpreter, like a call from native code.
    fn call_to_completion(&mut self, argc: usize, eval: bool) -> JsResult<Option<JsValue>> {
        if self.vm.native_stack_remaining() == 0 {
            return Err(self.vm.range_error("Maximum call stack size exceeded"));
        }
        let entry = self.vm.frames.len();
        let pushed = if eval { self.direct_eval(argc)? } else { self.call_op(argc, false)? };
        if pushed {
            return self.run(entry).map(Some);
        }
        Ok(Some(self.vm.stack.pop().expect("call result")))
    }

    pub(super) fn tail_direct_eval(&mut self, argc: usize) -> JsResult<Option<JsValue>> {
        let callee_slot = self.vm.stack.len() - argc - 2;
        if self.vm.stack[callee_slot].as_obj() != Some(self.vm.realm.eval_fn) {
            return self.tail_call_op(argc);
        }
        self.call_to_completion(argc, true)
    }

    /// The error of a call instruction whose callee cannot be called (or
    /// constructed): `e`, or, when the compiler named the callee, a
    /// TypeError saying which expression it was and what it held.
    pub(super) fn call_site_error(&mut self, e: JsException, callee: JsValue, construct: bool) -> JsException {
        let usable = if construct { self.is_constructor(callee) } else { self.vm.is_callable(callee) };
        if usable || e == JsException::BudgetExceeded {
            return e;
        }
        let Some(name) = self
            .vm
            .frames
            .last()
            .and_then(|f| self.vm.heap.func(f.func).callee_name(f.pc.saturating_sub(1) as usize, &self.vm.heap))
        else {
            return e;
        };
        let held = if self.vm.is_callable(callee) {
            "a function".to_string()
        } else if callee.is_object() {
            "an object".to_string()
        } else if let Some(s) = callee.as_str_id() {
            let text: String = self.vm.heap.str(s).chars().take(32).collect();
            format!("the string \"{text}\"")
        } else {
            match self.to_string(callee) {
                Ok(s) => s.to_string(),
                Err(_) => "a symbol".to_string(),
            }
        };
        let what = if construct { "a constructor" } else { "a function" };
        self.vm.located_type_error(&format!("{name} is not {what} (it is {held})"))
    }

    /// The receiver and arguments are rooted by the caller. A property
    /// callback also needs to keep the callee alive if it deletes the descriptor.
    #[inline(always)]
    fn invoke_native<const ROOT_CALLEE: bool>(
        &mut self,
        oid: ObjId,
        f: NativeCallback,
        this: JsValue,
        args: &[JsValue],
        new_target: Option<JsValue>,
    ) -> JsResult<JsValue> {
        let multi_realm = !self.vm.realms.is_empty();
        let caller_realm = self.vm.current_realm;
        let saved_caller_realm = self.vm.native_caller_realm.replace(caller_realm);
        let saved_roots = self.vm.temp_roots.len();
        let saved_nt =
            std::mem::replace(&mut self.vm.native_new_target, new_target.unwrap_or(JsValue::UNDEFINED));
        if ROOT_CALLEE {
            self.root(JsValue::from_obj(oid));
        }
        if saved_nt.is_object() {
            self.root(saved_nt);
        }
        self.vm.native_depth += 1;
        if multi_realm {
            let callee_realm = self.vm.fn_realm(oid);
            self.vm.switch_realm(callee_realm);
        }
        let result = f(self, this, args);
        let vm = &mut *self.vm;
        vm.arm_pending_safepoint();
        if multi_realm {
            vm.switch_realm(caller_realm);
        }
        vm.native_caller_realm = saved_caller_realm;
        vm.native_depth -= 1;
        vm.native_new_target = saved_nt;
        if ROOT_CALLEE && vm.temp_roots.len() == saved_roots + 1 {
            vm.temp_roots.pop();
        } else {
            vm.temp_roots.truncate(saved_roots);
        }
        result
    }

    #[inline]
    fn plain_callback(&self, oid: ObjId) -> Option<NativeCallback> {
        let ObjectKind::NativeFn { func, .. } = self.vm.heap.obj(oid).kind else { return None };
        let [call, apply] = self.vm.realm.call_natives;
        if (self.vm.native_depth >= MAX_NATIVE_DEPTH) | (func == call) | (func == apply) {
            return None;
        }
        Some(self.vm.natives[func.0 as usize])
    }

    #[inline(never)]
    pub(super) fn call_native_window_interp(&mut self, slot: usize, argc: usize) -> Option<JsResult<JsValue>> {
        self.call_native_window(slot, argc)
    }

    #[inline(always)]
    fn native_accessor(&self, slot: JsValue, write: bool) -> Option<(ObjId, NativeCallback)> {
        let pair = self.vm.heap.accessor(slot.as_accessor()?);
        let callee = if write { pair.set? } else { pair.get? };
        Some((callee, self.plain_callback(callee)?))
    }

    /// The native caller has checked headroom and published the live window.
    #[inline(always)]
    pub fn jit_plain_accessor(&mut self, slot: JsValue, receiver: JsValue, value: Option<JsValue>) -> Option<JsResult<JsValue>> {
        self.jit_plain_accessors(slot, receiver, value, |_| None)
    }

    /// Run an adjacent getter with the existing root and activation if
    /// the setter left both intact. The continuation must recheck the
    /// live frame, receiver and binding. A miss refers to the current
    /// accessor, including when the continuation advanced to the getter.
    #[inline(always)]
    pub fn jit_plain_accessors(&mut self, slot: JsValue, receiver: JsValue, value: Option<JsValue>,
        next: impl FnOnce(&mut Vm) -> Option<(JsValue, JsValue)>,
    ) -> Option<JsResult<JsValue>> {
        let (callee, call) = self.native_accessor(slot, value.is_some())?;
        let vm = &mut *self.vm;
        if !vm.realms.is_empty() | vm.native_caller_realm.is_some() | !vm.native_new_target.is_undefined() {
            return None;
        }
        let realm = vm.current_realm;
        let roots = vm.temp_roots.len();
        vm.temp_roots.push(JsValue::from_obj(callee));
        vm.native_caller_realm = Some(realm);
        vm.native_depth += 1;
        let result = call(self, receiver, value.as_slice());
        self.vm.arm_pending_safepoint();
        let vm = &mut *self.vm;
        let result = if matches!(&result, Ok(v) if !v.is_hole())
            && (vm.temp_roots.len() == roots + 1) & vm.realms.is_empty()
            & (vm.current_realm == realm) & (vm.native_caller_realm == Some(realm))
            & vm.native_new_target.is_undefined()
        {
            if let Some((slot, receiver)) = next(vm) {
                self.native_accessor(slot, false).map(|(getter, call)| {
                    self.vm.temp_roots[roots] = JsValue::from_obj(getter);
                    let value = call(self, receiver, &[]);
                    self.vm.arm_pending_safepoint();
                    value
                })
            } else {
                Some(result)
            }
        } else {
            Some(result)
        };
        let vm = &mut *self.vm;
        vm.native_depth -= 1;
        vm.native_caller_realm = None;
        vm.native_new_target = JsValue::UNDEFINED;
        vm.temp_roots.truncate(roots);
        result
    }

    /// Keep a register call's window live in place while the callback runs.
    #[inline]
    pub fn call_native_window(&mut self, slot: usize, argc: usize) -> Option<JsResult<JsValue>> {
        if argc > INLINE_NATIVE_ARGS { return None; }
        let oid = self.vm.stack[slot].as_obj()?;
        let (oid, f, slot, argc) = if let Some(f) = self.plain_callback(oid) {
            if argc == 1 && oid == self.vm.realm.regexp_exec {
                if let Some(result) = self.vm.discarded_exec(slot, self.vm.frames.last()?.pc, f) {
                    return Some(result);
                }
            }
            (oid, f, slot, argc)
        } else {
            // f.call(receiver, ...args) already contains the complete
            // native window one slot later. Keep both callees rooted.
            if argc == 0 || !self.vm.jit_is_call_callee(self.vm.stack[slot]) { return None; }
            let target = self.vm.stack[slot + 1].as_obj()?;
            (target, self.plain_callback(target)?, slot + 1, argc - 1)
        };
        let this = self.vm.stack[slot + 1];
        if argc <= 2 {
            let end = slot + 2 + argc;
            let pair = [self.vm.stack[end - 2], self.vm.stack[end - 1]];
            return Some(self.invoke_native::<false>(oid, f, this, &pair[2 - argc..], None));
        }
        let mut args = [JsValue::UNDEFINED; INLINE_NATIVE_ARGS];
        args[..argc].copy_from_slice(&self.vm.stack[slot + 2..slot + 2 + argc]);
        Some(self.invoke_native::<false>(oid, f, this, &args[..argc], None))
    }

    #[inline(always)]
    pub(super) fn call_cached_accessor(&mut self, callee: ObjId, receiver: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
        let value = JsValue::from_obj(callee);
        if let Some(f) = self.plain_callback(callee) {
            if self.vm.native_stack_remaining() == 0 {
                return Err(self.vm.range_error("Maximum call stack size exceeded"));
            }
            return self.invoke_native::<true>(callee, f, receiver, args, None);
        }
        self.call(value, receiver, args)
    }

    /// Keep the arguments rooted on the VM stack, but copy them before handing
    /// control to a callback that may grow the stack. Only consume the call on success.
    #[inline]
    fn call_stack_args(
        &mut self,
        func_slot: usize,
        callback: impl FnOnce(&mut Self, &[JsValue]) -> JsResult<JsValue>,
    ) -> JsResult<()> {
        let source = &self.vm.stack[func_slot + 2..];
        let mut inline = [JsValue::UNDEFINED; INLINE_NATIVE_ARGS];
        let heap;
        let args = if source.len() <= INLINE_NATIVE_ARGS {
            inline[..source.len()].copy_from_slice(source);
            &inline[..source.len()]
        } else {
            heap = source.to_vec();
            &heap[..]
        };
        let value = callback(self, args)?;
        self.vm.stack.truncate(func_slot);
        self.vm.stack.push(value);
        Ok(())
    }

    /// Starts the call laid out on the stack as `[callee this a0 .. an-1]`.
    /// True: a frame was pushed and the interpreter must run it. False: a
    /// native function ran and its result replaced the call on the stack.
    pub(super) fn invoke(&mut self, mut argc: usize, mut new_target: Option<JsValue>) -> JsResult<bool> {
        loop {
            let func_slot = self.vm.stack.len() - argc - 2;
            let callee = self.vm.stack[func_slot];
            let Some(oid) = callee.as_obj() else {
                return Err(self.not_callable(callee, "a function"));
            };
            match &self.vm.heap.obj(oid).kind {
                &ObjectKind::Proxy { flags, .. } => {
                    let (callable, constructable) = (flags & crate::object_data::PROXY_CALLABLE != 0, flags & crate::object_data::PROXY_CONSTRUCTABLE != 0);
                    let this = self.vm.stack[func_slot + 1];
                    self.call_stack_args(func_slot, |cx, args| match new_target {
                        Some(nt) if constructable => crate::builtins::proxy::proxy_construct(cx, oid, args, nt),
                        Some(_) => Err(cx.not_callable(callee, "a constructor")),
                        None if callable => crate::builtins::proxy::proxy_apply(cx, oid, this, args),
                        None => Err(cx.not_callable(callee, "a function")),
                    })?;
                    return Ok(false);
                }
                ObjectKind::HtmlDda => {
                    if new_target.is_some() { return Err(self.not_callable(callee, "a constructor")); }
                    self.vm.stack.truncate(func_slot);
                    self.vm.stack.push(JsValue::NULL);
                    return Ok(false);
                }
                ObjectKind::WrappedFunction { target, realm } => {
                    if new_target.is_some() { return Err(self.not_callable(callee, "a constructor")); }
                    let (target, realm) = (*target, *realm);
                    self.call_stack_args(func_slot, |cx, args| {
                        crate::builtins::shadow_realm::call_wrapped(cx, target, realm, args)
                    })?;
                    return Ok(false);
                }
                ObjectKind::ProxyRevoker(proxy) => {
                    if new_target.is_some() { return Err(self.not_callable(callee, "a constructor")); }
                    let proxy = *proxy;
                    crate::builtins::proxy::revoke(self.vm, oid, proxy);
                    self.vm.stack.truncate(func_slot);
                    self.vm.stack.push(JsValue::UNDEFINED);
                    return Ok(false);
                }
                ObjectKind::Closure { func, .. } => {
                    let func = *func;
                    let (fn_kind, is_ctor, is_stub) = {
                        let c = self.vm.heap.func(func);
                        (c.kind, c.is_constructor(), c.ops.is_empty())
                    };
                    let is_class = matches!(fn_kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor);
                    if new_target.is_some() && !is_ctor {
                        return Err(self.not_callable(callee, "a constructor"));
                    }
                    let caller = self.vm.current_realm;
                    if !self.vm.realms.is_empty() {
                        self.vm.switch_realm(self.vm.fn_realm(oid));
                    }
                    let ready = if new_target.is_none() && is_class {
                        Err(self.vm.type_error("Class constructor cannot be invoked without 'new'"))
                    } else if self.vm.frames.len() >= self.vm.budget.max_call_depth {
                        Err(self.vm.range_error("Maximum call stack size exceeded"))
                    } else if is_stub {
                        self.compile_lazy(func)
                    } else {
                        Ok(())
                    };
                    if let Err(err) = ready {
                        self.vm.switch_realm(caller);
                        return Err(err);
                    }
                    let call = match new_target {
                        Some(target) => ClosureCall::Construct { target, derived: fn_kind == FuncKind::DerivedConstructor },
                        None => ClosureCall::Ordinary,
                    };
                    self.enter_closure(func, oid, func_slot, caller, call)?;
                    return Ok(true);
                }
                kind @ (ObjectKind::NativeFn { .. }
                | ObjectKind::PromiseResolver { .. }
                | ObjectKind::PromiseAllElement { .. }
                | ObjectKind::PromiseFinallyThunk { .. }
                | ObjectKind::AsyncResume { .. }
                | ObjectKind::PromiseValueThunk { .. }) => {
                    let mut forward = None;
                    let (f, is_ctor, internal): (NativeCallback, bool, bool) = match kind {
                        ObjectKind::NativeFn { func, is_ctor, .. } => {
                            forward = self.vm.realm.call_natives.iter().position(|n| n == func);
                            (self.vm.natives[func.0 as usize], *is_ctor, false)
                        }
                        ObjectKind::AsyncResume { .. } => (crate::vm::async_gen::resume_job, false, true),
                        _ => (crate::builtins::promise::invoke_internal, false, true),
                    };
                    if let (Some(which), None) = (forward, new_target) {
                        if (self.vm.realms.is_empty() || self.vm.fn_realm(oid) == self.vm.current_realm)
                            && self.forward_call(which == 1, func_slot, &mut argc)?
                        {
                            continue;
                        }
                    }
                    if new_target.is_some() && !is_ctor {
                        return Err(self.not_callable(callee, "a constructor"));
                    }
                    if self.vm.native_depth >= MAX_NATIVE_DEPTH {
                        return Err(self.vm.range_error("Maximum call stack size exceeded"));
                    }
                    let this = if internal {
                        callee
                    } else if new_target.is_some() {
                        JsValue::UNDEFINED
                    } else {
                        self.vm.stack[func_slot + 1]
                    };
                    self.call_stack_args(func_slot, |cx, args| {
                        cx.invoke_native::<false>(oid, f, this, args, new_target)
                    })?;
                    return Ok(false);
                }
                ObjectKind::BoundFn(b) => {
                    let (target, bound_this, bound_args) = (b.target, b.bound_this, b.bound_args.to_vec());
                    let vm = &mut *self.vm;
                    vm.stack[func_slot] = JsValue::from_obj(target);
                    match new_target {
                        Some(nt) if nt == callee => new_target = Some(JsValue::from_obj(target)),
                        Some(_) => {}
                        None => vm.stack[func_slot + 1] = bound_this,
                    }
                    argc += bound_args.len();
                    vm.stack.insert_slice(func_slot + 2, &bound_args);
                }
                _ => return Err(self.not_callable(callee, "a function")),
            }
        }
    }

    /// `Function.prototype.call`, or `apply` when `apply`, on a function:
    /// rewrites the stack into the target's own call for `invoke` to run in
    /// place of a nested native one. `false`, the stack untouched, leaves the
    /// native to raise its errors.
    fn forward_call(&mut self, apply: bool, func_slot: usize, argc: &mut usize) -> JsResult<bool> {
        let vm = &mut *self.vm;
        let target = vm.stack[func_slot + 1];
        if !vm.forwards_to(target) {
            return Ok(false);
        }
        let args = func_slot + 2;
        if !apply {
            vm.stack[func_slot] = target;
            if *argc == 0 {
                vm.stack[func_slot + 1] = JsValue::UNDEFINED;
            } else {
                vm.stack.remove_range(func_slot + 1..func_slot + 2);
                *argc -= 1;
            }
            return Ok(true);
        }
        let this = if *argc > 0 { vm.stack[args] } else { JsValue::UNDEFINED };
        let list = if *argc > 1 { vm.stack[args + 1] } else { JsValue::UNDEFINED };
        if list.is_nullish() {
            vm.stack.truncate(args);
        } else if let Some(o) = list.as_obj() {
            let top = vm.stack.len();
            if vm.push_arguments_list(o) {
                vm.stack.remove_range(args..top);
            } else {
                let saved_roots = vm.temp_roots.len();
                let items = crate::builtins::array_like_to_vec(self, list);
                let vm = &mut *self.vm;
                if let Ok(items) = &items {
                    vm.stack.truncate(args);
                    vm.stack.extend_from_slice(items);
                }
                vm.temp_roots.truncate(saved_roots);
                items?;
            }
        } else {
            return Ok(false);
        }
        let vm = &mut *self.vm;
        *argc = vm.stack.len() - args;
        vm.stack[func_slot] = target;
        vm.stack[func_slot + 1] = this;
        Ok(true)
    }

    /// Runs frames until the one at depth `entry` returns.
    pub(crate) fn run(&mut self, entry: usize) -> JsResult<JsValue> {
        self.vm.invalidate_jit_bindings();
        loop {
            match self.run_inner(entry) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if let Some(v) = self.unwind(e, entry)? {
                        return Ok(v);
                    }
                }
            }
        }
    }

    /// Finds the handler of a thrown value in the frames above `entry`, or
    /// pops them all and passes the exception on.
    pub(super) fn unwind(&mut self, e: JsException, entry: usize) -> JsResult<Option<JsValue>> {
        let mut origin = None;
        loop {
            let vm = &mut *self.vm;
            if vm.frames.len() <= entry {
                if let Some((func, pc)) = origin { vm.exception_line = vm.heap.func(func).line_at(pc); }
                return Err(e);
            }
            let fi = vm.frames.len() - 1;
            if let JsException::Thrown(v) = e {
                let frame = &vm.frames[fi];
                let code = vm.heap.func(frame.func);
                if let Some(h) = find_handler(code.handlers(), frame.pc.saturating_sub(1), false) {
                    let base = frame.base as usize;
                    vm.stack.resize(base + frame.frame_size as usize, JsValue::UNDEFINED);
                    vm.stack[base + h.val_reg as usize] = v;
                    if h.kind_reg != NO_REG {
                        vm.stack[base + h.kind_reg as usize] = JsValue::from_i32(1);
                    }
                    vm.frames[fi].pc = h.handler_pc;
                    return Ok(None);
                }
                origin.get_or_insert((frame.func, frame.pc.saturating_sub(1) as usize));
            }
            let frame = vm.frames.pop().expect("frame");
            if frame.args_start != u32::MAX {
                vm.saved_args.truncate(frame.args_start as usize);
            }
            if !vm.open_upvalues.is_empty() {
                vm.close_upvalues(frame.base as usize);
            }
            vm.stack.truncate(frame.base as usize - 2);
            let res = self.frame_exception(frame.kind, e);
            self.vm.switch_realm(frame.caller_realm);
            if let Some(v) = res? {
                if self.vm.frames.len() == entry {
                    return Ok(Some(v));
                }
                self.vm.deliver(v);
                return Ok(None);
            }
        }
    }

    pub(super) fn make_closure(&mut self, func: FuncId) -> JsValue {
        let vm = &mut *self.vm;
        let code = vm.heap.func(func).clone();
        let frame = vm.frames.last().expect("frame");
        let (base, parent) = (frame.base as usize, frame.closure);
        let descs = &code.upvalue_descs;
        let private = !descs.is_empty() && vm.heap.func(frame.func).call & crate::bytecode::CALL_PRIVATE_CAPTURES != 0;
        let data = if private && code.ops.is_empty() && code.is_arrow() && descs.len() > crate::object_data::INLINE_CAPTURES
            && descs.iter().filter(|d| d.is_local).count() * 4 > descs.len()
        {
            // The local values cost eight bytes each. A cell and its id
            // cost twenty, while inherited ids grow from four to eight.
            let mut values = Vec::with_capacity(descs.len());
            values.extend(descs.iter().filter(|d| d.is_local).map(|d| vm.stack[base + d.index as usize]));
            let locals = values.len() as u16;
            values.extend(descs.iter().filter(|d| !d.is_local).map(|d| JsValue::from_i32(vm.upvalue_id(d.index).0 as i32)));
            ClosureData::Deferred { locals, values: values.into_boxed_slice() }
        } else {
            vm.capture_bindings(&code, base, private)
        };
        let home_object = if code.is_arrow() { vm.heap.closure_home(parent) } else { None };
        self.alloc_closure(func, data, home_object)
    }

    pub(crate) fn closure_object(
        &mut self,
        func: FuncId,
        upvalues: Vec<UpvalueId>,
        home_object: Option<ObjId>,
    ) -> JsValue {
        self.alloc_closure(func, ClosureData::capture(upvalues.into_iter()), home_object)
    }

    fn alloc_closure(&mut self, func: FuncId, data: ClosureData, home_object: Option<ObjId>) -> JsValue {
        let vm = &mut *self.vm;
        let (is_async, is_generator, kind, formal_length, name_str) = {
            let c = vm.heap.func(func);
            (c.is_async(), c.is_generator(), c.kind, c.formal_length, c.name_str)
        };
        let fn_proto = match (is_async, is_generator) {
            (true, true) => vm.realm.async_gen_fn_proto,
            (true, false) => vm.realm.async_fn_proto,
            (false, true) => vm.realm.gen_fn_proto,
            (false, false) => vm.realm.function_proto,
        };
        let closure = vm.heap.closure_kind(func, data, home_object);
        let mut obj = JsObject::new(Some(fn_proto), closure);
        let length = JsValue::from_i32(formal_length as i32);
        let name = JsValue::from_str_id(name_str);
        if is_generator {
            let parent = if is_async { vm.realm.async_gen_proto } else { vm.realm.gen_proto };
            let proto = vm.alloc_object(Some(parent), ObjectKind::Ordinary);
            obj.init_inline_3(vm.realm.ctor_shape, length, name, JsValue::from_obj(proto));
        } else if kind == FuncKind::Normal && !is_async {
            // Lazy `.prototype`: JsValue::HOLE in slot 2 is materialized on first read.
            obj.init_inline_3(vm.realm.ctor_shape, length, name, JsValue::HOLE);
        } else {
            obj.init_inline_2(vm.realm.fn_shape, length, name);
        }
        JsValue::from_obj(vm.alloc_header(obj))
    }
}

impl JsContext<'_> {
    /// Compiles eval code. `in_method` says the caller of a direct eval has
    /// a home object: only then may the code hold a `super` property.
    pub(crate) fn compile_eval_id(
        &mut self,
        source: StrId,
        strict: bool,
        in_method: bool,
        mode: crate::compiler::CompileMode<'_>,
    ) -> JsResult<FuncId> {
        if let Some(units) = self.vm.heap.ill_formed.get(&source.0).cloned() {
            let (text, surrogates) = crate::wtf16::encode_source_utf16(&units);
            return self.compile_eval_with_surrogates(&text, &surrogates, strict, in_method, mode);
        }
        let text = self.vm.heap.str_buf(source);
        self.compile_eval_with_surrogates(&text, &[], strict, in_method, mode)
    }

    fn compile_eval_with_surrogates(
        &mut self,
        source: &str,
        surrogates: &[(usize, u16)],
        strict: bool,
        in_method: bool,
        mode: crate::compiler::CompileMode<'_>,
    ) -> JsResult<FuncId> {
        let vm = &mut *self.vm;
        vm.tick()?;
        vm.check_alloc(source.len())?;
        let source_name = vm.heap.alloc_string(Rc::from("<eval>"));
        let site = if let crate::compiler::CompileMode::DirectEval(site) = mode { Some(site) } else { None };
        let lazy = vm.heap.lazy_functions;
        let compiled = vm.parse_and_compile(
            |atoms| crate::parser::parse_eval_utf16(source, surrogates, atoms, strict, in_method, site, lazy),
            |(ast, root), atoms, heap| crate::compiler::compile(&ast, root, atoms, heap, source_name, mode),
        );
        vm.charge_atoms();
        compiled.map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &e.message))
    }

    /// A direct `eval` call of the window that ends the stack, at the
    /// running frame's `pc`. True: a frame was pushed. False: the result
    /// replaced the window.
    pub(super) fn direct_eval(&mut self, argc: usize) -> JsResult<bool> {
        let vm = &mut *self.vm;
        let callee_slot = vm.stack.len() - argc - 2;
        if vm.stack[callee_slot].as_obj() != Some(vm.realm.eval_fn) {
            return self.invoke(argc, None);
        }
        let arg = vm.stack.get(callee_slot + 2).copied().unwrap_or(JsValue::UNDEFINED);
        let source = match vm.compile_strings_hook {
            Some(hook) => hook(self, crate::vm::StringCompilation::Eval(arg))?,
            None => arg.as_str_id(),
        };
        let vm = &mut *self.vm;
        let Some(string) = source else {
            vm.stack.truncate(callee_slot);
            vm.stack.push(arg);
            return Ok(false);
        };
        let frame = vm.frames.last().unwrap();
        let caller_code = vm.heap.func(frame.func).clone();
        let (strict, base, new_target) = (caller_code.strict(), frame.base as usize, frame.new_target);
        let this = vm.stack[base - 1];
        let home = vm.heap.closure_home(frame.closure);
        let site = caller_code.eval_site_at(frame.pc as usize - 1).expect("direct eval site");
        if vm.frames.len() >= vm.budget.max_call_depth {
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        let func = self.compile_eval_id(string, strict, home.is_some(), crate::compiler::CompileMode::DirectEval(site))?;
        let vm = &mut *self.vm;
        let code = vm.heap.func(func).clone();
        let data = vm.capture_bindings(&code, base, false);
        let closure = self.alloc_closure(func, data, home).as_obj().unwrap();
        let vm = &mut *self.vm;
        vm.stack.truncate(callee_slot);
        vm.stack.push(JsValue::from_obj(closure));
        vm.stack.push(this);
        let base = vm.stack.len();
        vm.stack.resize(base + code.frame_size as usize, JsValue::UNDEFINED);
        code.load_const_regs(&mut vm.stack[base..]);
        vm.heap.ensure_ic_table(func);
        vm.frames.push(CallFrame {
            kind: FrameKind::Normal,
            func,
            closure,
            caller_realm: vm.current_realm,
            is_construct: false,
            native_retired: false,
            pc: 0,
            base: base as u32,
            frame_size: code.frame_size,
            ret_reg: 0,
            args_start: u32::MAX,
            args_len: 0,
            new_target,
        });
        Ok(true)
    }
}
