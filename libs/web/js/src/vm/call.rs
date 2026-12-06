use super::*;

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
        let marker = 0u8;
        if self.vm.native_stack_base.saturating_sub(std::ptr::addr_of!(marker) as usize) > MAX_NATIVE_STACK_BYTES {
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

    /// The prototype a constructor call gives its new object:
    /// `new_target.prototype`, or `fallback` when that is not an object.
    pub fn prototype_for_new(&mut self, new_target: JsValue, fallback: ObjId) -> JsResult<ObjId> {
        match new_target.as_obj() {
            Some(nt) => {
                let p = self.get_prop(nt, Atom::PROTOTYPE, new_target)?;
                Ok(p.as_obj().unwrap_or(fallback))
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
    pub(super) fn call_op(&mut self, argc: usize, construct: bool) -> JsResult<()> {
        let callee = self.vm.stack[self.vm.stack.len() - argc - 2];
        match self.invoke(argc, construct.then_some(callee)) {
            Ok(_) => Ok(()),
            Err(e) => Err(self.call_site_error(e, callee, construct)),
        }
    }

    /// The error of a call instruction whose callee cannot be called (or
    /// constructed): `e`, or, when the compiler named the callee, a
    /// TypeError saying which expression it was and what it held.
    pub(super) fn call_site_error(&mut self, e: JsException, callee: JsValue, construct: bool) -> JsException {
        let usable = if construct { self.is_constructor(callee) } else { self.vm.is_callable(callee) };
        if usable || e == JsException::BudgetExceeded {
            return e;
        }
        let Some(name) = self.vm.frames.last().and_then(|f| f.code.callee_at(f.pc.saturating_sub(1))).map(str::to_string) else {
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
                ObjectKind::Proxy { callable, constructable, .. } => {
                    let this = self.vm.stack[func_slot + 1];
                    let args = self.vm.stack[func_slot + 2..].to_vec();
                    let v = match new_target {
                        Some(nt) if *constructable => crate::builtins::proxy::proxy_construct(self, oid, &args, nt)?,
                        Some(_) => return Err(self.not_callable(callee, "a constructor")),
                        None if *callable => crate::builtins::proxy::proxy_apply(self, oid, this, &args)?,
                        None => return Err(self.not_callable(callee, "a function")),
                    };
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
                    let code = self.vm.heap.func(func).clone();
                    let is_class = matches!(code.kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor);
                    if new_target.is_some() && !code.is_constructor() {
                        return Err(self.not_callable(callee, "a constructor"));
                    }
                    if new_target.is_none() && is_class {
                        return Err(self.vm.type_error("Class constructor cannot be invoked without 'new'"));
                    }
                    if self.vm.frames.len() >= self.vm.budget.max_call_depth {
                        return Err(self.vm.range_error("Maximum call stack size exceeded"));
                    }
                    let this_val = if let Some(nt) = new_target {
                        if code.kind == FuncKind::DerivedConstructor {
                            JsValue::HOLE
                        } else {
                            let proto = self.prototype_for_new(nt, self.vm.realm.object_proto)?;
                            let this = JsValue::from_obj(self.vm.alloc_object(Some(proto), ObjectKind::Ordinary));
                            self.vm.stack[func_slot + 1] = this;
                            this
                        }
                    } else {
                        // OrdinaryCallBindThis: sloppy code sees the global for a
                        // nullish `this` and a wrapper object for a primitive one.
                        let this = self.vm.stack[func_slot + 1];
                        if code.strict || code.is_arrow || this.is_object() {
                            this
                        } else if this.is_nullish() {
                            JsValue::from_obj(self.vm.global)
                        } else {
                            let boxed = JsValue::from_obj(self.to_object(this)?);
                            self.vm.stack[func_slot + 1] = boxed;
                            boxed
                        }
                    };
                    let vm = &mut *self.vm;
                    let base = func_slot + 2;
                    let args = if code.uses_arguments { Some(vm.stack[base..].to_vec()) } else { None };
                    vm.stack.resize(base + code.param_count as usize, JsValue::UNDEFINED);
                    vm.stack
                        .resize(base + (code.local_count as usize).max(code.param_count as usize), JsValue::UNDEFINED);
                    let kind = if code.is_async && !code.is_generator {
                        FrameKind::Async { promise: vm.pending_promise(vm.realm.promise_proto), caller_waiting: true }
                    } else {
                        FrameKind::Normal
                    };
                    vm.frames.push(CallFrame {
                        kind,
                        func,
                        code,
                        closure: oid,
                        pc: 0,
                        base,
                        this_val,
                        new_target: new_target.unwrap_or(JsValue::UNDEFINED),
                        is_construct: new_target.is_some(),
                        try_stack: Vec::new(),
                        args,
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
                    let args: Vec<JsValue> = self.vm.stack[func_slot + 2..].to_vec();
                    let saved_roots = self.vm.temp_roots.len();
                    let saved_nt =
                        std::mem::replace(&mut self.vm.native_new_target, new_target.unwrap_or(JsValue::UNDEFINED));
                    self.root(saved_nt);
                    self.vm.native_depth += 1;
                    let result = f(self, this, &args);
                    self.vm.native_depth -= 1;
                    self.vm.native_new_target = saved_nt;
                    self.vm.temp_roots.truncate(saved_roots);
                    let v = result?;
                    self.vm.stack.truncate(func_slot);
                    self.vm.stack.push(v);
                    return Ok(false);
                }
                ObjectKind::BoundFn { target, bound_this, bound_args } => {
                    let (target, bound_this, bound_args) = (*target, *bound_this, bound_args.clone());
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
            if let JsException::Thrown(v) = e {
                if let Some(t) = vm.frames[fi].try_stack.pop() {
                    vm.stack.truncate(t.stack_len);
                    vm.stack.push(v);
                    if t.is_finally {
                        vm.stack.push(JsValue::from_i32(1));
                    }
                    vm.frames[fi].pc = t.handler_pc as usize;
                    return Ok(None);
                }
            }
            let frame = vm.frames.pop().expect("frame");
            vm.close_upvalues(frame.base);
            vm.stack.truncate(frame.base - 2);
            if let Some(v) = self.frame_exception(frame.kind, e)? {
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
        let (base, parent) = (frame.base, frame.closure);
        let mut upvalues = Vec::with_capacity(code.upvalue_descs.len());
        for d in &code.upvalue_descs {
            let id = if d.is_local { vm.capture_upvalue(base + d.index as usize) } else { vm.upvalue_id(d.index) };
            upvalues.push(id);
        }
        let home_object = if code.is_arrow {
            match &vm.heap.obj(parent).kind {
                ObjectKind::Closure { home_object, .. } => *home_object,
                _ => None,
            }
        } else {
            None
        };
        self.closure_object(func, upvalues, home_object)
    }

    pub(crate) fn closure_object(
        &mut self,
        func: FuncId,
        upvalues: Vec<UpvalueId>,
        home_object: Option<ObjId>,
    ) -> JsValue {
        let vm = &mut *self.vm;
        let code = vm.heap.func(func).clone();
        let fn_proto = match (code.is_async, code.is_generator) {
            (true, true) => vm.realm.async_gen_fn_proto,
            (true, false) => vm.realm.async_fn_proto,
            (false, true) => vm.realm.gen_fn_proto,
            (false, false) => vm.realm.function_proto,
        };
        let obj = vm.alloc_object(
            Some(fn_proto),
            ObjectKind::Closure { func, upvalues, home_object, field_init: None, is_arrow: code.is_arrow },
        );
        let length = SlotValue::Data(JsValue::from_i32(code.formal_length as i32));
        let name = SlotValue::Data(JsValue::from_str_id(code.name_str));
        if code.is_generator {
            let parent = if code.is_async { vm.realm.async_gen_proto } else { vm.realm.gen_proto };
            let proto = vm.alloc_object(Some(parent), ObjectKind::Ordinary);
            let o = vm.heap.obj_mut(obj);
            o.shape = vm.realm.ctor_shape;
            o.slots = vec![length, name, SlotValue::Data(JsValue::from_obj(proto))];
        } else if code.kind == FuncKind::Normal && !code.is_async {
            // An ordinary function can be a constructor: it gets a prototype
            // object pointing back at it.
            let proto = vm.new_object();
            vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(obj), PropFlags::HIDDEN);
            let o = vm.heap.obj_mut(obj);
            o.shape = vm.realm.ctor_shape;
            o.slots = vec![length, name, SlotValue::Data(JsValue::from_obj(proto))];
        } else {
            let o = vm.heap.obj_mut(obj);
            o.shape = vm.realm.fn_shape;
            o.slots = vec![length, name];
        }
        JsValue::from_obj(obj)
    }
}

impl JsContext<'_> {
    /// Compiles eval code. `in_method` says the caller of a direct eval has
    /// a home object: only then may the code hold a `super` property.
    pub(crate) fn compile_eval(
        &mut self,
        source: &str,
        strict: bool,
        in_method: bool,
        mode: crate::compiler::CompileMode<'_>,
    ) -> JsResult<FuncId> {
        let vm = &mut *self.vm;
        vm.tick()?;
        vm.check_alloc(source.len())?;
        let source_name = vm.heap.alloc_string(Rc::from("<eval>"));
        let compiled = crate::parser::parse_eval(source, &mut vm.atoms, strict, in_method)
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
        let Some(string) = arg.as_str_id() else {
            vm.stack.truncate(callee_slot);
            vm.stack.push(arg);
            return Ok(());
        };
        let source = vm.heap.str(string).clone();
        let frame = vm.frames.last().unwrap();
        let (strict, base, this_val, new_target) = (frame.code.strict, frame.base, frame.this_val, frame.new_target);
        let home = match vm.heap.obj(frame.closure).kind {
            ObjectKind::Closure { home_object, .. } => home_object,
            _ => None,
        };
        let caller_code = frame.code.clone();
        let site = &caller_code.eval_sites[site_index as usize];
        if vm.frames.len() >= vm.budget.max_call_depth {
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        let func = self.compile_eval(&source, strict, home.is_some(), crate::compiler::CompileMode::DirectEval(site))?;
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
        vm.frames.push(CallFrame {
            kind: FrameKind::Normal,
            func,
            code,
            closure,
            base,
            pc: 0,
            this_val,
            new_target,
            is_construct: false,
            try_stack: Vec::new(),
            args: None,
        });
        Ok(())
    }
}
