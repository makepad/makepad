use super::*;

use super::ops::{TDZ_MESSAGE, THIS_MESSAGE};

impl JsContext<'_> {
    pub(super) fn run_inner(&mut self, entry: usize) -> JsResult<JsValue> {
        loop {
            let vm = &mut *self.vm;
            let fi = vm.frames.len() - 1;
            let frame = &mut vm.frames[fi];
            let op = frame.code.ops[frame.pc];
            frame.pc += 1;
            let base = frame.base;
            match op {
                Op::PushConst(i) => {
                    let v = match &frame.code.consts[i as usize] {
                        ConstEntry::Num(n) => JsValue::from_f64(*n),
                        ConstEntry::Str(s) => JsValue::from_str_id(*s),
                        ConstEntry::BigInt(b) => JsValue::from_bigint(*b),
                        ConstEntry::RegExp(_) => unreachable!("regexp constant needs NewRegExp"),
                    };
                    vm.stack.push(v);
                }
                Op::BigIntFromStr => {
                    let top = vm.stack.len() - 1;
                    let text = vm.stack[top].as_str_id().map(|s| vm.heap.str(s).clone());
                    let Some(big) = vm.parse_bigint(text.as_deref().unwrap_or(""))? else {
                        return Err(vm.throw_error(ErrorKind::SyntaxError, "Invalid BigInt syntax"));
                    };
                    vm.stack[top] = vm.new_bigint(big)?;
                }
                Op::NewRegExp(i) => {
                    let ConstEntry::RegExp(re) = &frame.code.consts[i as usize] else { unreachable!() };
                    let re = re.clone();
                    let obj = crate::builtins::regexp::instance(vm, vm.realm.regexp_proto, re);
                    vm.stack.push(obj);
                }
                Op::PushI32(i) => vm.stack.push(JsValue::from_i32(i)),
                Op::PushUndefined => vm.stack.push(JsValue::UNDEFINED),
                Op::PushNull => vm.stack.push(JsValue::NULL),
                Op::PushTrue => vm.stack.push(JsValue::TRUE),
                Op::PushFalse => vm.stack.push(JsValue::FALSE),
                Op::PushHole => vm.stack.push(JsValue::HOLE),
                Op::PushThisRaw => vm.stack.push(frame.this_val),
                Op::CheckThis => {
                    if vm.stack.last().is_some_and(|v| v.is_hole()) {
                        return Err(vm.reference_error(THIS_MESSAGE));
                    }
                }
                Op::PushThis => {
                    let this = frame.this_val;
                    if this.is_hole() {
                        return Err(vm.reference_error(THIS_MESSAGE));
                    }
                    vm.stack.push(this);
                }
                Op::PushNewTarget => vm.stack.push(frame.new_target),
                Op::PushClosure => vm.stack.push(JsValue::from_obj(frame.closure)),
                Op::Pop => {
                    vm.stack.pop();
                }
                Op::Dup => {
                    let v = vm.stack[vm.stack.len() - 1];
                    vm.stack.push(v);
                }
                Op::Dup2 => {
                    let len = vm.stack.len();
                    let (a, b) = (vm.stack[len - 2], vm.stack[len - 1]);
                    vm.stack.push(a);
                    vm.stack.push(b);
                }
                Op::Swap => {
                    let len = vm.stack.len();
                    vm.stack.swap(len - 2, len - 1);
                }
                Op::Nop => {}
                Op::GetLocal(i) => {
                    let v = vm.stack[base + i as usize];
                    vm.stack.push(v);
                }
                Op::SetLocal(i) => {
                    vm.stack[base + i as usize] = vm.stack[vm.stack.len() - 1];
                }
                Op::GetLocalCheckTdz(i) => {
                    let v = vm.stack[base + i as usize];
                    if v.is_hole() {
                        return Err(vm.reference_error(TDZ_MESSAGE));
                    }
                    vm.stack.push(v);
                }
                Op::SetLocalCheckTdz(i) => {
                    if vm.stack[base + i as usize].is_hole() {
                        return Err(vm.reference_error(TDZ_MESSAGE));
                    }
                    vm.stack[base + i as usize] = vm.stack[vm.stack.len() - 1];
                }
                Op::GetUpvalue(i) | Op::GetUpvalueRaw(i) => {
                    let v = match vm.heap.upvalue(vm.upvalue_id(i)) {
                        Upvalue::Open(at) => vm.stack[at],
                        Upvalue::Closed(v) => v,
                    };
                    if matches!(op, Op::GetUpvalue(_)) && v.is_hole() {
                        return Err(vm.reference_error(TDZ_MESSAGE));
                    }
                    vm.stack.push(v);
                }
                Op::InitUpvalue(i) | Op::SetUpvalue(i) => {
                    let id = vm.upvalue_id(i);
                    let v = vm.stack[vm.stack.len() - 1];
                    let old = match vm.heap.upvalue(id) {
                        Upvalue::Open(at) => std::mem::replace(&mut vm.stack[at], v),
                        Upvalue::Closed(old) => {
                            vm.heap.set_upvalue(id, Upvalue::Closed(v));
                            old
                        }
                    };
                    if old.is_hole() && matches!(op, Op::SetUpvalue(_)) {
                        // The write is undone: the binding stays uninitialised.
                        match vm.heap.upvalue(id) {
                            Upvalue::Open(at) => vm.stack[at] = old,
                            Upvalue::Closed(_) => vm.heap.set_upvalue(id, Upvalue::Closed(old)),
                        }
                        return Err(vm.reference_error(TDZ_MESSAGE));
                    }
                }
                Op::ImportMeta => {
                    let mid = frame.code.module_id.expect("module");
                    let v = crate::module::exec_import_meta(self, mid)?;
                    self.vm.stack.push(v);
                }
                Op::DynamicImport(with_options) => {
                    let referrer = frame.code.module_id;
                    let options = if with_options { vm.stack.pop() } else { None };
                    let spec = *vm.stack.last().unwrap();
                    let v = crate::module::exec_dynamic_import(self, referrer, spec, options)?;
                    *self.vm.stack.last_mut().unwrap() = v;
                }
                Op::CloseUpvalue(i) => vm.close_upvalues(base + i as usize),
                Op::GetGlobal(name) => {
                    let v = self.get_global(name)?;
                    self.vm.stack.push(v);
                }
                Op::SetGlobal(name) => {
                    let v = vm.stack[vm.stack.len() - 1];
                    self.set_global(name, v)?;
                }
                Op::TypeofGlobal(name) => {
                    let known = vm.global_lex.contains_key(&name) || self.mop_has(self.vm.global, name)?;
                    let v = if known { self.get_global(name)? } else { JsValue::UNDEFINED };
                    let t = self.vm.realm.typeof_names[self.vm.typeof_index(v)];
                    self.vm.stack.push(t);
                }
                Op::DeleteGlobal(name) => {
                    let ok = !vm.global_lex.contains_key(&name) && vm.delete_own(vm.global, name);
                    vm.stack.push(JsValue::from_bool(ok));
                }
                Op::DeclareGlobal(..) | Op::DeclareGlobalVar(..) | Op::DeclareEvalGlobalVar(..) | Op::DeclareGlobalAnnexB(_) => {
                    // Validate the declaration prologue as a unit before installing any TDZ slots.
                    let code = frame.code.clone();
                    let start = frame.pc - 1;
                    while matches!(code.ops.get(frame.pc), Some(
                        Op::DeclareGlobal(..) | Op::DeclareGlobalVar(..) | Op::DeclareEvalGlobalVar(..) | Op::DeclareGlobalAnnexB(_)
                    )) {
                        frame.pc += 1;
                    }
                    let end = frame.pc;
                    vm.declare_globals(&code.ops[start..end])?;
                }
                Op::InitEvalEnv(slot) => {
                    let env = vm.alloc_object(None, ObjectKind::Ordinary);
                    vm.stack[base + slot as usize] = JsValue::from_obj(env);
                }
                Op::DeclareEvalVar(name) => {
                    let index = frame.code.eval_var_env_upvalue;
                    let env = vm.upvalue_value(index).as_obj().unwrap();
                    if vm.get_own(env, name).is_none() {
                        vm.define_value(env, name, JsValue::UNDEFINED, PropFlags::DEFAULT);
                    }
                }
                Op::GetDynamic(i)
                | Op::SetDynamic(i)
                | Op::TypeofDynamic(i)
                | Op::DeleteDynamic(i)
                | Op::GetDynamicCall(i) => {
                    let code = frame.code.clone();
                    self.dynamic_op(op, &code.dynamic_vars[i as usize], base, false)?;
                }
                Op::ResolveWith(i) | Op::GetResolved(i) | Op::SetResolved(i) => {
                    let code = frame.code.clone();
                    self.resolved_op(op, &code.dynamic_vars[i as usize], base)?;
                }
                Op::StoreAnnexBGlobal(name) => self.store_annex_b_global(name)?,
                Op::InitGlobal(name) => {
                    let v = vm.stack[vm.stack.len() - 1];
                    if let Some(entry) = vm.global_lex.get_mut(&name) {
                        entry.0 = v;
                    }
                }
                Op::BuildArguments(unmapped) => {
                    let v = self.build_arguments(unmapped);
                    self.vm.stack.push(v);
                }
                Op::NewObject => {
                    let o = vm.new_object();
                    vm.stack.push(JsValue::from_obj(o));
                }
                Op::NewArray(n) => {
                    let at = vm.stack.len() - n as usize;
                    let elements = vm.stack.split_off(at);
                    let a = vm.new_array(elements);
                    vm.stack.push(JsValue::from_obj(a));
                }
                Op::GetProp(name) => {
                    let obj = vm.stack[vm.stack.len() - 1];
                    let v = self.get_v(obj, name)?;
                    *self.vm.stack.last_mut().expect("operand") = v;
                }
                Op::SetProp(name) => {
                    let len = vm.stack.len();
                    let (obj, val) = (vm.stack[len - 2], vm.stack[len - 1]);
                    self.put(obj, name, val)?;
                    self.vm.stack.truncate(len - 1);
                    self.vm.stack[len - 2] = val;
                }
                Op::DeleteProp(name) => {
                    let obj = vm.stack[vm.stack.len() - 1];
                    let ok = self.delete(obj, name)?;
                    *self.vm.stack.last_mut().expect("operand") = JsValue::from_bool(ok);
                }
                Op::GetElem => self.get_elem()?,
                Op::SetElem => self.set_elem()?,
                Op::DeleteElem => {
                    let len = vm.stack.len();
                    let (obj, key) = (vm.stack[len - 2], vm.stack[len - 1]);
                    // RequireObjectCoercible(base) comes before ToPropertyKey(key).
                    if obj.is_nullish() {
                        return Err(vm.type_error("Cannot convert undefined or null to object"));
                    }
                    let atom = match obj.as_obj() {
                        Some(o) => self.property_key_for(o, key, true)?,
                        None => self.lookup_property_key(key)?,
                    };
                    let ok = match atom {
                        Some(atom) => self.delete(obj, atom)?,
                        None => true,
                    };
                    self.vm.stack.truncate(len - 1);
                    self.vm.stack[len - 2] = JsValue::from_bool(ok);
                }
                Op::PushKey(key) => vm.stack.push(JsValue::private_key(key)),
                Op::CheckDefined => {
                    if vm.stack.last().unwrap().is_nullish() {
                        return Err(vm.type_error("Cannot destructure undefined or null"));
                    }
                }
                Op::JumpIfNotUndefined(target) => {
                    if !vm.stack.pop().unwrap().is_undefined() {
                        frame.pc = target as usize;
                    }
                }
                Op::ToString => {
                    let v = *vm.stack.last().unwrap();
                    let s = self.to_string(v)?;
                    let v = self.vm.new_string_rc(s);
                    *self.vm.stack.last_mut().unwrap() = v;
                }
                Op::TaggedTemplate(i) => {
                    let key = (frame.func, i);
                    let obj = if let Some(&obj) = vm.template_cache.get(&key) {
                        obj
                    } else {
                        let (c, r) = &frame.code.template_sites[i as usize];
                        let cooked = c.iter().map(|s| s.map_or(JsValue::UNDEFINED, JsValue::from_str_id)).collect();
                        let raw = r.iter().copied().map(JsValue::from_str_id).collect();
                        let raw = vm.new_array(raw);
                        let cooked = vm.new_array(cooked);
                        vm.define_value(cooked, Atom::RAW, JsValue::from_obj(raw), PropFlags::NONE);
                        crate::builtins::object::lock(vm, raw, true);
                        crate::builtins::object::lock(vm, cooked, true);
                        vm.template_cache.insert(key, cooked);
                        cooked
                    };
                    vm.stack.push(JsValue::from_obj(obj));
                }
                Op::ToPropertyKey => {
                    let v = *vm.stack.last().unwrap();
                    let key = self.to_property_key(v)?;
                    *self.vm.stack.last_mut().unwrap() = JsValue::private_key(key);
                }
                Op::ToElemKey => {
                    // `o[k] op= v` converts `k` once, after checking `o`.
                    let len = vm.stack.len();
                    let (obj, key) = (vm.stack[len - 2], vm.stack[len - 1]);
                    if obj.is_nullish() {
                        return Err(self.nullish_base_error(obj, key, "read", "reading"));
                    }
                    let key = self.to_property_key(key)?;
                    *self.vm.stack.last_mut().unwrap() = JsValue::private_key(key);
                }
                Op::ToObject => {
                    let v = *vm.stack.last().unwrap();
                    let o = self.to_object(v)?;
                    *self.vm.stack.last_mut().unwrap() = JsValue::from_obj(o);
                }
                Op::DefineComputedMethod(flags) | Op::DefineComputedProp(flags) => {
                    let val = vm.stack.pop().unwrap();
                    let key = vm.stack.pop().unwrap().as_private_key().unwrap();
                    let obj = vm.stack.last().unwrap().as_obj().unwrap();
                    if matches!(op, Op::DefineComputedMethod(_)) {
                        vm.stack.push(val);
                        self.define_method(key, flags)?;
                    } else {
                        if flags & 0x80 != 0 {
                            // NamedEvaluation of an anonymous function or
                            // class by its computed key.
                            if let Some(fid) = val.as_obj().filter(|&f| vm.has_empty_name(f)) {
                                super::ops::set_function_name(vm, fid, key, None);
                            }
                        }
                        vm.define_value(obj, key, val, PropFlags(flags & 0x7f));
                    }
                }
                Op::DefineProp(name, flags) => {
                    let val = vm.stack.pop().expect("value");
                    let obj = vm.stack[vm.stack.len() - 1].as_obj().expect("literal object");
                    vm.define_value(obj, name, val, PropFlags(flags));
                }
                Op::SetPrototype => {
                    let val = vm.stack.pop().expect("prototype");
                    let obj = vm.stack.last().and_then(|v| v.as_obj()).expect("literal object");
                    if val.is_object() || val.is_null() {
                        self.mop_set_proto(obj, val.as_obj())?;
                    }
                }
                Op::DefineGetter(name) | Op::DefineSetter(name) => {
                    let f = vm.stack.pop().and_then(|v| v.as_obj()).expect("accessor function");
                    let obj = vm.stack[vm.stack.len() - 1].as_obj().expect("literal object");
                    let flags = PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE);
                    vm.define_accessor(obj, name, f, matches!(op, Op::DefineGetter(_)), flags);
                }
                Op::DefineMethod(name, kind) => self.define_method(name, kind)?,
                Op::DeleteSuper => return Err(vm.reference_error("Cannot delete a super property")),
                Op::SetSuperProp(_) | Op::SetSuperElem => {
                    let val = *vm.stack.last().unwrap();
                    let len = vm.stack.len();
                    let (key, at) = match op {
                        Op::SetSuperProp(k) => (k, len - 2),
                        _ => (vm.stack[len - 2].as_private_key().unwrap(), len - 3),
                    };
                    let receiver = vm.stack[at];
                    let Some(proto) = self.super_base()? else {
                        return Err(self.vm.type_error("Super prototype is null"));
                    };
                    if !self.set_prop(proto, key, val, receiver)? && self.is_strict() {
                        return Err(self.vm.type_error("Cannot assign to super property"));
                    }
                    self.vm.stack.truncate(at);
                    self.vm.stack.push(val);
                }
                Op::GetSuperElem => {
                    let at = vm.stack.len() - 2;
                    let receiver = vm.stack[at];
                    let key = vm.stack[at + 1].as_private_key().unwrap();
                    let Some(proto) = self.super_base()? else {
                        return Err(self.vm.type_error("Super prototype is null"));
                    };
                    let val = self.get_prop(proto, key, receiver)?;
                    self.vm.stack.truncate(at);
                    self.vm.stack.push(val);
                }
                Op::GetSuperProp(name) => {
                    let this = *vm.stack.last().expect("super receiver");
                    let v = match self.super_base()? {
                        Some(proto) => self.get_prop(proto, name, this)?,
                        None => return Err(self.vm.type_error("Super prototype is null")),
                    };
                    *self.vm.stack.last_mut().expect("super receiver") = v;
                }
                Op::MakeClass(_, has_super) => self.make_class(has_super)?,
                Op::Add | Op::Sub => {
                    let len = vm.stack.len();
                    let (a, b) = (vm.stack[len - 2], vm.stack[len - 1]);
                    let fast = match (a.as_int(), b.as_int()) {
                        (Some(x), Some(y)) if op == Op::Add => x.checked_add(y),
                        (Some(x), Some(y)) => x.checked_sub(y),
                        _ => None,
                    };
                    match fast {
                        Some(r) => {
                            vm.stack.truncate(len - 1);
                            vm.stack[len - 2] = JsValue::from_i32(r);
                        }
                        None => self.binary(op)?,
                    }
                }
                Op::Mul
                | Op::Div
                | Op::Rem
                | Op::Pow
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::Shl
                | Op::Shr
                | Op::UShr => self.binary(op)?,
                Op::Neg => {
                    let v = vm.stack[vm.stack.len() - 1];
                    match v.as_int() {
                        Some(i) if i != 0 && i != i32::MIN => {
                            *vm.stack.last_mut().expect("operand") = JsValue::from_i32(-i)
                        }
                        _ => self.unary_number(op, |n| -n)?,
                    }
                }
                Op::Pos | Op::ToNumeric => {
                    if !vm.stack[vm.stack.len() - 1].is_number() {
                        self.unary_number(op, |n| n)?;
                    }
                }
                Op::Inc | Op::Dec => {
                    let v = vm.stack[vm.stack.len() - 1];
                    let d = if op == Op::Inc { 1 } else { -1 };
                    match v.as_int().and_then(|i| i.checked_add(d)) {
                        Some(r) => *vm.stack.last_mut().expect("operand") = JsValue::from_i32(r),
                        None if op == Op::Inc => self.unary_number(op, |n| n + 1.0)?,
                        None => self.unary_number(op, |n| n - 1.0)?,
                    }
                }
                Op::BitNot => {
                    let v = vm.stack[vm.stack.len() - 1];
                    match v.as_int() {
                        Some(i) => *vm.stack.last_mut().expect("operand") = JsValue::from_i32(!i),
                        None => self.unary_number(op, |n| !f64_to_int32(n) as f64)?,
                    }
                }
                Op::Not => {
                    let v = vm.stack[vm.stack.len() - 1];
                    let b = !vm.truthy(v);
                    *vm.stack.last_mut().expect("operand") = JsValue::from_bool(b);
                }
                Op::Eq | Op::StrictEq | Op::Neq | Op::StrictNeq => self.equality(op)?,
                Op::Lt | Op::Le | Op::Gt | Op::Ge => self.compare(op)?,
                Op::Typeof => {
                    let v = vm.stack[vm.stack.len() - 1];
                    let t = vm.realm.typeof_names[vm.typeof_index(v)];
                    *vm.stack.last_mut().expect("operand") = t;
                }
                Op::Instanceof => {
                    let len = vm.stack.len();
                    let (v, target) = (vm.stack[len - 2], vm.stack[len - 1]);
                    let r = self.instance_of(v, target)?;
                    self.vm.stack.truncate(len - 1);
                    self.vm.stack[len - 2] = JsValue::from_bool(r);
                }
                Op::In => {
                    let len = vm.stack.len();
                    let (key, obj) = (vm.stack[len - 2], vm.stack[len - 1]);
                    let Some(o) = obj.as_obj() else {
                        return Err(vm.type_error("Cannot use 'in' operator to search for a key in a non-object"));
                    };
                    let r = match self.property_key_for(o, key, false)? {
                        Some(atom) => self.mop_has(o, atom)?, None => false,
                    };
                    self.vm.stack.truncate(len - 1);
                    self.vm.stack[len - 2] = JsValue::from_bool(r);
                }
                Op::Jump(target) => frame.pc = target as usize,
                Op::JumpIfNullish(target) | Op::JumpIfNotNullish(target) => {
                    let v = vm.stack.pop().unwrap();
                    if v.is_nullish() == matches!(op, Op::JumpIfNullish(_)) {
                        vm.frames[fi].pc = target as usize;
                    }
                }
                Op::JumpIfFalse(target) | Op::JumpIfTrue(target) => {
                    let v = vm.stack.pop().expect("condition");
                    let truthy = match v.as_bool() {
                        Some(b) => b,
                        None => vm.truthy(v),
                    };
                    if truthy == matches!(op, Op::JumpIfTrue(_)) {
                        vm.frames[fi].pc = target as usize;
                    }
                }
                Op::PushCatch(handler_pc) | Op::PushFinally(handler_pc) => {
                    let stack_len = vm.stack.len();
                    frame.try_stack.push(TryEntry {
                        handler_pc,
                        stack_len,
                        is_finally: matches!(op, Op::PushFinally(_)),
                    });
                }
                Op::PopTry => {
                    frame.try_stack.pop();
                }
                Op::Throw => {
                    let v = vm.stack.pop().expect("thrown value");
                    return Err(JsException::Thrown(v));
                }
                Op::ThrowConstAssign(name) => {
                    let text = vm.atoms.to_rc(name);
                    return Err(vm.type_error(&format!("Assignment to constant variable '{text}'.")));
                }
                Op::MakeClosure(func) => {
                    let v = self.make_closure(func);
                    self.vm.stack.push(v);
                }
                Op::DirectEvalSpread(_) | Op::CallSpread | Op::SuperCallSpread | Op::ConstructSpread => {
                    let arr = vm.stack.pop().unwrap().as_obj().unwrap();
                    let n = vm.dense_elements(arr).unwrap().len();
                    vm.check_alloc(n.saturating_mul(8))?;
                    let args = vm.dense_elements(arr).unwrap().clone();
                    vm.stack.extend(args);
                    match op {
                        Op::DirectEvalSpread(site) => self.direct_eval(site, n)?,
                        Op::SuperCallSpread => self.super_construct(n)?,
                        Op::ConstructSpread => self.call_op(n, true)?,
                        _ => self.call_op(n, false)?,
                    }
                }
                Op::RestArgs(start) => {
                    let args = frame.args.as_deref().unwrap_or(&[]).get(start as usize..).unwrap_or(&[]).to_vec();
                    let arr = vm.new_array(args);
                    vm.stack.push(JsValue::from_obj(arr));
                }
                Op::ArrayPush | Op::ArrayPushHole => {
                    let v = if op == Op::ArrayPush { vm.stack.pop().unwrap() } else { JsValue::HOLE };
                    let arr = vm.stack.last().unwrap().as_obj().unwrap();
                    vm.push_literal_item(arr, v)?;
                }
                Op::ArraySpread => {
                    let n = vm.stack.len();
                    let arr = vm.stack[n - 2].as_obj().unwrap();
                    let src = vm.stack[n - 1];
                    let method = self.get_v(src, Atom::SYM_ITERATOR)?;
                    crate::builtins::iterator::consume(self, src, method, |cx, v, _| cx.vm.push_literal_item(arr, v))?;
                    self.vm.stack.pop();
                }
                Op::CopyDataProps(count) => self.copy_data_props(count as usize)?,
                Op::DirectEval(site, argc) => self.direct_eval(site, argc as usize)?,
                Op::Call(argc) => self.call_op(argc as usize, false)?,
                Op::Construct(argc) => self.call_op(argc as usize, true)?,
                Op::NewPrivateKey(name) => {
                    let description = vm.atoms.to_rc(name);
                    let key = vm.atoms.new_private(description);
                    vm.stack.push(JsValue::private_key(key));
                }
                Op::SetHome => {
                    let len = vm.stack.len();
                    let home = vm.stack[len - 2].as_obj();
                    let f = vm.stack[len - 1].as_obj().unwrap();
                    if let ObjectKind::Closure { home_object, .. } = &mut vm.heap.obj_mut(f).kind {
                        *home_object = home;
                    }
                }
                Op::AttachFieldInit => {
                    let init = vm.stack.pop().unwrap().as_obj();
                    let ctor = vm.stack[vm.stack.len() - 2].as_obj().unwrap();
                    if let ObjectKind::Closure { field_init, .. } = &mut vm.heap.obj_mut(ctor).kind {
                        *field_init = init;
                    }
                }
                Op::HasPrivate => {
                    let target = vm.stack.pop().unwrap();
                    let obj = target.as_obj().ok_or_else(|| vm.type_error("Private brand check needs an object"))?;
                    let key = vm.stack.last().unwrap().as_private_key().unwrap();
                    *vm.stack.last_mut().unwrap() = JsValue::from_bool(vm.own_flags(obj, key).is_some());
                }
                Op::GetPrivate
                | Op::SetPrivate
                | Op::DefinePrivate
                | Op::DefineField
                | Op::DefinePrivateAccessor(_) => self.private_property(op)?,
                Op::GetSuperCtor => {
                    let ctor = vm.stack.last().unwrap().as_obj().unwrap();
                    let proto = self.mop_get_proto(ctor)?;
                    *self.vm.stack.last_mut().unwrap() = proto.map_or(JsValue::NULL, JsValue::from_obj);
                }
                Op::BindThisLocal(i) => {
                    let at = base + i as usize;
                    if !vm.stack[at].is_hole() {
                        return Err(vm.reference_error("Super constructor may only be called once"));
                    }
                    vm.stack[at] = *vm.stack.last().unwrap();
                }
                Op::BindThisUpvalue(i) => {
                    let id = vm.upvalue_id(i);
                    let value = *vm.stack.last().unwrap();
                    match vm.heap.upvalue(id) {
                        Upvalue::Open(at) if vm.stack[at].is_hole() => vm.stack[at] = value,
                        Upvalue::Closed(old) if old.is_hole() => vm.heap.set_upvalue(id, Upvalue::Closed(value)),
                        _ => return Err(vm.reference_error("Super constructor may only be called once")),
                    }
                }
                Op::InitInstanceFields => {
                    let ctor = vm.stack.pop().unwrap().as_obj().unwrap();
                    if let ObjectKind::Closure { field_init: Some(init), .. } = vm.heap.obj(ctor).kind {
                        let this = std::mem::replace(vm.stack.last_mut().unwrap(), JsValue::from_obj(init));
                        vm.stack.push(this);
                        self.invoke(0, None)?;
                    }
                }
                Op::SuperCall(argc) => self.super_construct(argc as usize)?,
                Op::SuperCallForward => {
                    let n = frame.args.as_ref().map_or(0, Vec::len);
                    vm.check_alloc(n.saturating_mul(8))?;
                    let args = vm.frames.last().unwrap().args.clone().unwrap_or_default();
                    vm.stack.extend_from_slice(&args);
                    self.super_construct(args.len())?;
                }
                Op::Return => {
                    let mut result = vm.stack.pop().expect("return value");
                    let frame = vm.frames.pop().expect("frame");
                    let this_val = frame.code.this_slot.map_or(frame.this_val, |i| vm.stack[frame.base + i as usize]);
                    vm.close_upvalues(frame.base);
                    vm.stack.truncate(frame.base - 2);
                    if frame.is_construct && !result.is_object() {
                        if frame.code.kind == FuncKind::DerivedConstructor && !result.is_undefined() {
                            return Err(vm.type_error("Derived constructors may only return object or undefined"));
                        }
                        if this_val.is_hole() {
                            return Err(vm.reference_error(THIS_MESSAGE));
                        }
                        result = this_val;
                    }
                    let result = self.finish_frame(frame.kind, result)?;
                    if self.vm.frames.len() == entry {
                        return Ok(result);
                    }
                    self.vm.stack.push(result);
                }
                Op::SuspendStart | Op::Yield | Op::YieldDelegate | Op::Await => {
                    let result = self.suspend_op(op)?;
                    if self.vm.frames.len() == entry {
                        return Ok(result);
                    }
                    self.vm.stack.push(result);
                }
                Op::CheckIteratorObject => {
                    if !vm.stack.last().unwrap().is_object() {
                        return Err(vm.type_error("Iterator result must be an object"));
                    }
                }
                Op::MissingDelegateThrow => return Err(vm.type_error("Delegated iterator has no throw method")),
                Op::GetAsyncIterator => self.get_async_iterator()?,
                Op::GetIterator => {
                    let source = *vm.stack.last().expect("iterable");
                    let method = self.get_v(source, Atom::SYM_ITERATOR)?;
                    let mark = self.root_mark();
                    let record = crate::builtins::iterator::IteratorRecord::from_method(self, source, method);
                    self.root_reset(mark);
                    let record = record?;
                    self.vm.stack.pop();
                    self.vm.stack.extend([record.object, record.next]);
                }
                Op::IteratorNext => {
                    let len = vm.stack.len();
                    let record = crate::builtins::iterator::IteratorRecord {
                        object: vm.stack[len - 2],
                        next: vm.stack[len - 1],
                    };
                    let item = record.step(self)?;
                    self.vm.stack.extend([item.unwrap_or(JsValue::UNDEFINED), JsValue::from_bool(item.is_none())]);
                }
                Op::IteratorRest => {
                    let len = vm.stack.len();
                    let record = crate::builtins::iterator::IteratorRecord {
                        object: vm.stack[len - 2],
                        next: vm.stack[len - 1],
                    };
                    let arr = vm.new_array(Vec::new());
                    vm.stack.push(JsValue::from_obj(arr));
                    while let Some(v) = record.step(self)? {
                        self.vm.push_literal_item(arr, v)?;
                    }
                    self.vm.stack.truncate(len - 2);
                    self.vm.stack.push(JsValue::from_obj(arr));
                }
                Op::IteratorClose(throwing) => {
                    let iter = *vm.stack.last().expect("iterator");
                    crate::builtins::iterator::close(self, iter, throwing)?;
                    self.vm.stack.pop();
                }
                Op::ForInInit => {
                    let v = vm.stack[vm.stack.len() - 1];
                    let keys = self.for_in_keys(v)?;
                    *self.vm.stack.last_mut().expect("operand") = keys;
                }
                Op::ForInNext(done) => {
                    let base = vm.stack.len() - 3;
                    let v = vm.stack[base];
                    let keys = vm.stack[base + 1].as_obj().unwrap();
                    let mut index = vm.stack[base + 2].as_int().unwrap_or(0) as usize;
                    let receiver = if v.is_nullish() { None } else { Some(self.to_object(v)?) };
                    let found = self.with_roots(|cx| {
                        if let Some(o) = receiver { cx.root(JsValue::from_obj(o)); }
                        loop {
                            cx.vm.tick()?;
                            let Some(k) = cx.vm.dense_elements(keys).and_then(|e| e.get(index)).copied() else { return Ok(None) };
                            index += 1;
                            if let Some(o) = receiver {
                                if cx.for_in_present(o, k)? { return Ok(Some(k)); }
                            }
                        }
                    })?;
                    self.vm.stack.truncate(base);
                    if let Some(k) = found { self.vm.stack.extend([k, JsValue::number(index as f64)]); }
                    else { self.vm.frames[fi].pc = done as usize; }
                }
                Op::UsingInit(slot) => vm.stack[base + slot as usize] = crate::builtins::disposable::new_resource_list(vm),
                Op::UsingAdd(slot, is_async) => self.using_add(base + slot as usize, is_async)?,
                Op::DisposeNext(slot) => self.dispose_next(base + slot as usize)?,
                Op::DisposeMerge(kind, value) => self.dispose_merge(base + kind as usize, base + value as usize),
                Op::CheckFuel => self.safepoint()?,
            }
        }
    }
}
