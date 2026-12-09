#![forbid(unsafe_code)]
use super::*;

const INLINE_NATIVE_ARGS: usize = 8;

impl JsContext<'_> {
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
                // Fast path for ordinary JS constructors (`ctor_shape` has `prototype` in slot 2).
                let o = self.vm.heap.obj(nt);
                if (o.shape_flags & crate::object_slots::IC_OWN_MASK) == self.vm.realm.ctor_shape.0 {
                    let raw = o.inline_slots[2];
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
        let callee = self.vm.stack[self.vm.stack.len() - argc - 2];
        match self.invoke(argc, construct.then_some(callee)) {
            Ok(pushed) => Ok(pushed),
            Err(e) => Err(self.call_site_error(e, callee, construct)),
        }
    }

    /// Proper tail call (ECMA-262 §15.10): reuses the current normal,
    /// non-construct frame when calling a non-class JS closure, leaving `Op::Return`
    /// untouched for fallback cases (natives, proxies, constructors, errors).
    pub(super) fn tail_call_op(&mut self, mut argc: usize) -> JsResult<()> {
        let can_reuse = self.vm.frames.last().is_some_and(|f| {
            f.kind == FrameKind::Normal && !f.is_construct && self.vm.try_stack.len() == f.try_base as usize
        });
        if !can_reuse {
            self.call_op(argc, false)?;
            return Ok(());
        }
        loop {
            let func_slot = self.vm.stack.len() - argc - 2;
            let callee = self.vm.stack[func_slot];
            let Some(oid) = callee.as_obj() else {
                self.call_op(argc, false)?;
                return Ok(());
            };
            match &self.vm.heap.obj(oid).kind {
                ObjectKind::BoundFn(b) => {
                    let (target, bound_this, bound_args) = (b.target, b.bound_this, b.bound_args.to_vec());
                    let vm = &mut *self.vm;
                    vm.stack[func_slot] = JsValue::from_obj(target);
                    vm.stack[func_slot + 1] = bound_this;
                    argc += bound_args.len();
                    vm.stack.splice(func_slot + 2..func_slot + 2, bound_args);
                }
                ObjectKind::Closure { func, .. } => {
                    let func = *func;
                    if self.vm.heap.func(func).ops.is_empty() {
                        self.vm.compile_lazy(func)?;
                    }
                    let (strict, is_arrow, fn_kind, is_async, is_generator, uses_arguments, param_count, local_count) = {
                        let c = self.vm.heap.func(func);
                        (c.strict(), c.is_arrow(), c.kind, c.is_async(), c.is_generator(), c.uses_arguments(), c.param_count, c.local_count)
                    };
                    if matches!(fn_kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor) {
                        self.call_op(argc, false)?;
                        return Ok(());
                    }
                    let caller_realm = self.vm.current_realm;
                    if !self.vm.realms.is_empty() {
                        let callee_realm = self.vm.fn_realm(oid);
                        self.vm.switch_realm(callee_realm);
                    }
                    let this = self.vm.stack[func_slot + 1];
                    let this_res = if strict || is_arrow || this.is_object() {
                        Ok(this)
                    } else if this.is_nullish() {
                        Ok(JsValue::from_obj(self.vm.global))
                    } else {
                        self.to_object(this).map(|obj| {
                            let boxed = JsValue::from_obj(obj);
                            self.vm.stack[func_slot + 1] = boxed;
                            boxed
                        })
                    };
                    let this_val = match this_res {
                        Ok(v) => v,
                        Err(e) => {
                            if !self.vm.realms.is_empty() {
                                self.vm.switch_realm(caller_realm);
                            }
                            return Err(e);
                        }
                    };
                    let vm = &mut *self.vm;
                    let old = vm.frames.pop().expect("frame");
                    vm.try_stack.truncate(old.try_base as usize);
                    if old.args_start != u32::MAX {
                        vm.saved_args.truncate(old.args_start as usize);
                    }
                    if !vm.open_upvalues.is_empty() {
                        vm.close_upvalues(old.base as usize);
                    }
                    let new_func_slot = old.base as usize - 2;
                    let call_len = argc + 2;
                    vm.stack.copy_within(func_slot..func_slot + call_len, new_func_slot);
                    vm.stack.truncate(new_func_slot + call_len);
                    let base = new_func_slot + 2;
                    let keep_args = uses_arguments
                        || (!strict
                            && fn_kind == FuncKind::Normal
                            && !is_arrow
                            && !is_async
                            && !is_generator);
                    let (args_start, args_len) = if keep_args {
                        let s = vm.saved_args.len() as u32;
                        vm.saved_args.extend_from_slice(&vm.stack[base..]);
                        (s, argc as u32)
                    } else {
                        (u32::MAX, 0)
                    };
                    vm.stack.resize(base + param_count as usize, JsValue::UNDEFINED);
                    vm.stack.resize(base + (local_count as usize).max(param_count as usize), JsValue::UNDEFINED);
                    let kind = if is_async && !is_generator {
                        FrameKind::Async { promise: vm.pending_promise(vm.realm.promise_proto), caller_waiting: true }
                    } else {
                        FrameKind::Normal
                    };
                    let try_base = vm.try_stack.len() as u32;
                    vm.heap.ensure_ic_table(func);
                    vm.frames.push(CallFrame {
                        kind,
                        func,
                        closure: oid,
                        caller_realm: old.caller_realm,
                        is_construct: false,
                        pc: 0,
                        base: base as u32,
                        try_base,
                        args_start,
                        args_len,
                        this_val,
                        new_target: JsValue::UNDEFINED,
                    });
                    return Ok(());
                }
                _ => {
                    self.call_op(argc, false)?;
                    return Ok(());
                }
            }
        }
    }

    pub(super) fn tail_direct_eval(&mut self, site_index: u16, argc: usize) -> JsResult<()> {
        let callee_slot = self.vm.stack.len() - argc - 2;
        if self.vm.stack[callee_slot].as_obj() != Some(self.vm.realm.eval_fn) {
            return self.tail_call_op(argc);
        }
        self.direct_eval(site_index, argc)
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
            .and_then(|f| self.vm.heap.func(f.func).callee_at(f.pc.saturating_sub(1) as usize, &self.vm.heap))
            .map(str::to_string)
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
                    let mut inline_buf = [JsValue::UNDEFINED; INLINE_NATIVE_ARGS];
                    let heap_buf: Vec<JsValue>;
                    let args: &[JsValue] = if argc <= INLINE_NATIVE_ARGS {
                        inline_buf[..argc].copy_from_slice(&self.vm.stack[func_slot + 2..]);
                        &inline_buf[..argc]
                    } else {
                        heap_buf = self.vm.stack[func_slot + 2..].to_vec();
                        &heap_buf
                    };
                    let v = match new_target {
                        Some(nt) if constructable => crate::builtins::proxy::proxy_construct(self, oid, args, nt)?,
                        Some(_) => return Err(self.not_callable(callee, "a constructor")),
                        None if callable => crate::builtins::proxy::proxy_apply(self, oid, this, args)?,
                        None => return Err(self.not_callable(callee, "a function")),
                    };
                    self.vm.stack.truncate(func_slot);
                    self.vm.stack.push(v);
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
                    let mut inline_buf = [JsValue::UNDEFINED; INLINE_NATIVE_ARGS];
                    let heap_buf: Vec<JsValue>;
                    let args: &[JsValue] = if argc <= INLINE_NATIVE_ARGS {
                        inline_buf[..argc].copy_from_slice(&self.vm.stack[func_slot + 2..]);
                        &inline_buf[..argc]
                    } else {
                        heap_buf = self.vm.stack[func_slot + 2..].to_vec();
                        &heap_buf
                    };
                    let v = crate::builtins::shadow_realm::call_wrapped(self, target, realm, args)?;
                    self.vm.stack.truncate(func_slot);
                    self.vm.stack.push(v);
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
                    // A stub carries the kind, flags and counts of its code.
                    let (strict, is_arrow, fn_kind, is_async, is_generator, is_ctor, uses_arguments, param_count, local_count, is_stub) = {
                        let c = self.vm.heap.func(func);
                        (c.strict(), c.is_arrow(), c.kind, c.is_async(), c.is_generator(), c.is_constructor(), c.uses_arguments(), c.param_count, c.local_count, c.ops.is_empty())
                    };
                    let is_class = matches!(fn_kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor);
                    if new_target.is_some() && !is_ctor {
                        return Err(self.not_callable(callee, "a constructor"));
                    }
                    let multi_realm = !self.vm.realms.is_empty();
                    let caller_realm = self.vm.current_realm;
                    if multi_realm {
                        let callee_realm = self.vm.fn_realm(oid);
                        self.vm.switch_realm(callee_realm);
                    }
                    if new_target.is_none() && is_class {
                        let err = self.vm.type_error("Class constructor cannot be invoked without 'new'");
                        if multi_realm {
                            self.vm.switch_realm(caller_realm);
                        }
                        return Err(err);
                    }
                    if self.vm.frames.len() >= self.vm.budget.max_call_depth {
                        let err = self.vm.range_error("Maximum call stack size exceeded");
                        if multi_realm {
                            self.vm.switch_realm(caller_realm);
                        }
                        return Err(err);
                    }
                    if is_stub {
                        // A stub's first call compiles its body (`lazy.rs`),
                        // once the call is known to go ahead.
                        if let Err(err) = self.vm.compile_lazy(func) {
                            if multi_realm {
                                self.vm.switch_realm(caller_realm);
                            }
                            return Err(err);
                        }
                    }
                    let this_res: JsResult<JsValue> = if let Some(nt) = new_target {
                        if fn_kind == FuncKind::DerivedConstructor {
                            Ok(JsValue::HOLE)
                        } else {
                            self.prototype_for_new(nt, self.vm.realm.object_proto).map(|proto| {
                                let this = JsValue::from_obj(self.vm.alloc_object(Some(proto), ObjectKind::Ordinary));
                                self.vm.stack[func_slot + 1] = this;
                                this
                            })
                        }
                    } else {
                        // OrdinaryCallBindThis: sloppy code sees the global for a
                        // nullish `this` and a wrapper object for a primitive one.
                        let this = self.vm.stack[func_slot + 1];
                        if strict || is_arrow || this.is_object() {
                            Ok(this)
                        } else if this.is_nullish() {
                            Ok(JsValue::from_obj(self.vm.global))
                        } else {
                            self.to_object(this).map(|obj| {
                                let boxed = JsValue::from_obj(obj);
                                self.vm.stack[func_slot + 1] = boxed;
                                boxed
                            })
                        }
                    };
                    let this_val = match this_res {
                        Ok(v) => v,
                        Err(e) => {
                            if multi_realm {
                                self.vm.switch_realm(caller_realm);
                            }
                            return Err(e);
                        }
                    };
                    let vm = &mut *self.vm;
                    let base = func_slot + 2;
                    let keep_args = uses_arguments
                        || (!strict
                            && fn_kind == FuncKind::Normal
                            && !is_arrow
                            && !is_async
                            && !is_generator);
                    let (args_start, args_len) = if keep_args {
                        let s = vm.saved_args.len() as u32;
                        vm.saved_args.extend_from_slice(&vm.stack[base..]);
                        (s, argc as u32)
                    } else {
                        (u32::MAX, 0)
                    };
                    vm.stack.resize(base + param_count as usize, JsValue::UNDEFINED);
                    vm.stack
                        .resize(base + (local_count as usize).max(param_count as usize), JsValue::UNDEFINED);
                    let kind = if is_async && !is_generator {
                        FrameKind::Async { promise: vm.pending_promise(vm.realm.promise_proto), caller_waiting: true }
                    } else {
                        FrameKind::Normal
                    };
                    let try_base = vm.try_stack.len() as u32;
                    vm.heap.ensure_ic_table(func);
                    vm.frames.push(CallFrame {
                        kind,
                        func,
                        closure: oid,
                        caller_realm,
                        is_construct: new_target.is_some(),
                        pc: 0,
                        base: base as u32,
                        try_base,
                        args_start,
                        args_len,
                        this_val,
                        new_target: new_target.unwrap_or(JsValue::UNDEFINED),
                    });
                    return Ok(true);
                }
                kind @ (ObjectKind::NativeFn { .. }
                | ObjectKind::PromiseResolver { .. }
                | ObjectKind::PromiseAllElement { .. }
                | ObjectKind::PromiseFinallyThunk { .. }
                | ObjectKind::AsyncResume { .. }
                | ObjectKind::PromiseValueThunk { .. }) => {
                    let (f, is_ctor, internal): (NativeCallback, bool, bool) = match kind {
                        ObjectKind::NativeFn { func, is_ctor, .. } => {
                            (self.vm.natives[func.0 as usize], *is_ctor, false)
                        }
                        ObjectKind::AsyncResume { .. } => (crate::vm::async_gen::resume_job, false, true),
                        _ => (crate::builtins::promise::invoke_internal, false, true),
                    };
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
                    let mut inline_buf = [JsValue::UNDEFINED; INLINE_NATIVE_ARGS];
                    let heap_buf: Vec<JsValue>;
                    let args: &[JsValue] = if argc <= INLINE_NATIVE_ARGS {
                        inline_buf[..argc].copy_from_slice(&self.vm.stack[func_slot + 2..]);
                        &inline_buf[..argc]
                    } else {
                        heap_buf = self.vm.stack[func_slot + 2..].to_vec();
                        &heap_buf
                    };
                    let multi_realm = !self.vm.realms.is_empty();
                    let caller_realm = self.vm.current_realm;
                    let saved_roots = self.vm.temp_roots.len();
                    let saved_nt =
                        std::mem::replace(&mut self.vm.native_new_target, new_target.unwrap_or(JsValue::UNDEFINED));
                    if saved_nt.is_object() {
                        self.root(saved_nt);
                    }
                    self.vm.native_depth += 1;
                    if multi_realm {
                        let callee_realm = self.vm.fn_realm(oid);
                        self.vm.switch_realm(callee_realm);
                    }
                    let result = f(self, this, args);
                    self.vm.arm_pending_safepoint();
                    if multi_realm {
                        self.vm.switch_realm(caller_realm);
                    }
                    self.vm.native_depth -= 1;
                    self.vm.native_new_target = saved_nt;
                    self.vm.temp_roots.truncate(saved_roots);
                    let v = result?;
                    self.vm.stack.truncate(func_slot);
                    self.vm.stack.push(v);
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
                    vm.stack.splice(func_slot + 2..func_slot + 2, bound_args);
                }
                _ => return Err(self.not_callable(callee, "a function")),
            }
        }
    }

    /// Runs frames until the one at depth `entry` returns.
    pub(crate) fn run(&mut self, entry: usize) -> JsResult<JsValue> {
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
        loop {
            let vm = &mut *self.vm;
            if vm.frames.len() <= entry {
                return Err(e);
            }
            let fi = vm.frames.len() - 1;
            let try_base = vm.frames[fi].try_base as usize;
            if let JsException::Thrown(v) = e {
                if vm.try_stack.len() > try_base {
                    let t = vm.try_stack.pop().unwrap();
                    vm.stack.truncate(t.stack_len as usize);
                    vm.stack.push(v);
                    if t.is_finally {
                        vm.stack.push(JsValue::from_i32(1));
                    }
                    vm.frames[fi].pc = t.handler_pc;
                    return Ok(None);
                }
            }
            let frame = vm.frames.pop().expect("frame");
            vm.try_stack.truncate(frame.try_base as usize);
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
                self.vm.stack.push(v);
                return Ok(None);
            }
        }
    }

    pub(super) fn make_closure(&mut self, func: FuncId) -> JsValue {
        let vm = &mut *self.vm;
        let code = vm.heap.func(func).clone();
        let frame = vm.frames.last().expect("frame");
        let (base, parent) = (frame.base as usize, frame.closure);
        let mut upvalues = Vec::with_capacity(code.upvalue_descs.len());
        for d in &code.upvalue_descs {
            let id = if d.is_local { vm.capture_upvalue(base + d.index as usize) } else { vm.upvalue_id(d.index) };
            upvalues.push(id);
        }
        let home_object = if code.is_arrow() { vm.heap.closure_home(parent) } else { None };
        self.closure_object(func, upvalues, home_object)
    }

    pub(crate) fn closure_object(
        &mut self,
        func: FuncId,
        upvalues: Vec<UpvalueId>,
        home_object: Option<ObjId>,
    ) -> JsValue {
        let vm = &mut *self.vm;
        let (is_async, is_generator, is_arrow, kind, formal_length, name_str) = {
            let c = vm.heap.func(func);
            (c.is_async(), c.is_generator(), c.is_arrow(), c.kind, c.formal_length, c.name_str)
        };
        let fn_proto = match (is_async, is_generator) {
            (true, true) => vm.realm.async_gen_fn_proto,
            (true, false) => vm.realm.async_fn_proto,
            (false, true) => vm.realm.gen_fn_proto,
            (false, false) => vm.realm.function_proto,
        };
        let extra = vm.heap.alloc_closure_data(upvalues, home_object);
        let obj = vm.alloc_object(Some(fn_proto), ObjectKind::Closure { func, extra, is_arrow });
        let length = JsValue::from_i32(formal_length as i32);
        let name = JsValue::from_str_id(name_str);
        if is_generator {
            let parent = if is_async { vm.realm.async_gen_proto } else { vm.realm.gen_proto };
            let proto = vm.alloc_object(Some(parent), ObjectKind::Ordinary);
            let ctor_shape = vm.realm.ctor_shape;
            vm.heap.obj_mut(obj).init_inline_3(ctor_shape, length, name, JsValue::from_obj(proto));
        } else if kind == FuncKind::Normal && !is_async {
            // Lazy `.prototype`: JsValue::HOLE in slot 2 is materialized on first read.
            let ctor_shape = vm.realm.ctor_shape;
            vm.heap.obj_mut(obj).init_inline_3(ctor_shape, length, name, JsValue::HOLE);
        } else {
            let fn_shape = vm.realm.fn_shape;
            vm.heap.obj_mut(obj).init_inline_2(fn_shape, length, name);
        }
        JsValue::from_obj(obj)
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
        let compiled = crate::parser::parse_eval_utf16(source, surrogates, &mut vm.atoms, strict, in_method)
            .and_then(|(ast, root)| crate::compiler::compile(&ast, root, &vm.atoms, &mut vm.heap, source_name, mode));
        vm.charge_atoms();
        compiled.map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &e.message))
    }

    pub(super) fn direct_eval(&mut self, site_index: u16, argc: usize) -> JsResult<()> {
        let vm = &mut *self.vm;
        let callee_slot = vm.stack.len() - argc - 2;
        if vm.stack[callee_slot].as_obj() != Some(vm.realm.eval_fn) {
            self.invoke(argc, None)?;
            return Ok(());
        }
        let arg = vm.stack.get(callee_slot + 2).copied().unwrap_or(JsValue::UNDEFINED);
        let source = match vm.compile_strings_hook {
            Some(hook) => hook(self, arg, "eval", true)?,
            None => arg.as_str_id(),
        };
        let vm = &mut *self.vm;
        let Some(string) = source else {
            vm.stack.truncate(callee_slot);
            vm.stack.push(arg);
            return Ok(());
        };
        let frame = vm.frames.last().unwrap();
        let caller_code = vm.heap.func(frame.func).clone();
        let (strict, base, this_val, new_target) =
            (caller_code.strict(), frame.base as usize, frame.this_val, frame.new_target);
        let home = vm.heap.closure_home(frame.closure);
        let site = &caller_code.eval_sites()[site_index as usize];
        if vm.frames.len() >= vm.budget.max_call_depth {
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        let func = self.compile_eval_id(string, strict, home.is_some(), crate::compiler::CompileMode::DirectEval(site))?;
        let vm = &mut *self.vm;
        let code = vm.heap.func(func).clone();
        let mut upvalues = Vec::with_capacity(code.upvalue_descs.len());
        for desc in &code.upvalue_descs {
            upvalues.push(if desc.is_local {
                vm.capture_upvalue(base + desc.index as usize)
            } else {
                vm.upvalue_id(desc.index)
            });
        }
        let closure = self.closure_object(func, upvalues, home).as_obj().unwrap();
        let vm = &mut *self.vm;
        vm.stack.truncate(callee_slot);
        vm.stack.push(JsValue::from_obj(closure));
        vm.stack.push(this_val);
        let base = vm.stack.len();
        vm.stack.resize(base + code.local_count as usize, JsValue::UNDEFINED);
        let try_base = vm.try_stack.len() as u32;
        vm.heap.ensure_ic_table(func);
        vm.frames.push(CallFrame {
            kind: FrameKind::Normal,
            func,
            closure,
            caller_realm: vm.current_realm,
            is_construct: false,
            pc: 0,
            base: base as u32,
            try_base,
            args_start: u32::MAX,
            args_len: 0,
            this_val,
            new_target,
        });
        Ok(())
    }
}
