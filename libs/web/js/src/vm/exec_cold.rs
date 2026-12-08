//! Outlined cold opcode handler (`Slice 3`) keeping `run_inner` compact and I-cache friendly.

use super::*;

impl JsContext<'_> {
    /// Executes an infrequent opcode after `run_inner` has synced `pc` and `fuel`.
    /// Returns `Ok(Some(val))` only when suspension completes the frame at `entry`.
    #[cold]
    #[inline(never)]
    pub(super) fn exec_cold_op(
        &mut self,
        op: Op,
        code: &Rc<FunctionBytecode>,
        fi: usize,
        base: usize,
        entry: usize,
    ) -> JsResult<Option<JsValue>> {
        let vm = &mut *self.vm;
        match op {
            Op::BigIntFromStr => {
                let top = vm.stack.len() - 1;
                let text = vm.stack[top].as_str_id().map(|s| vm.heap.str(s).clone());
                let Some(big) = vm.parse_bigint(text.as_deref().unwrap_or(""))? else {
                    return Err(vm.throw_error(ErrorKind::SyntaxError, "Invalid BigInt syntax"));
                };
                vm.stack[top] = vm.new_bigint(big)?;
            }
            Op::NewRegExp(i) => {
                let ConstEntry::RegExp(re) = &code.consts[i as usize] else { unreachable!() };
                let obj = crate::builtins::regexp::instance(vm, vm.realm.regexp_proto, re.clone());
                vm.stack.push(obj);
            }
            Op::ImportMeta => { let v = crate::module::exec_import_meta(self, code.module_id.expect("module"))?; self.vm.stack.push(v); }
            Op::DynamicImport(flags) => {
                let options = if flags & 1 != 0 { vm.stack.pop() } else { None };
                let phase = match (flags >> 1) & 3 {
                    1 => crate::module::ImportPhase::Defer,
                    2 => crate::module::ImportPhase::Source,
                    _ => crate::module::ImportPhase::Evaluation,
                };
                let spec = *vm.stack.last().unwrap();
                let v = crate::module::exec_dynamic_import(self, code.module_id, spec, options, phase)?;
                *self.vm.stack.last_mut().unwrap() = v;
            }
            Op::GetGlobal(name) => { let v = self.get_global(name)?; self.vm.stack.push(v); }
            Op::SetGlobal(name) => { let v = vm.stack[vm.stack.len() - 1]; self.set_global(name, v)?; }
            Op::ResolveGlobal(name) => {
                let g = vm.global;
                let resolved = vm.global_lex.contains_key(&name) || self.mop_has(g, name)?;
                self.vm.stack.push(JsValue::from_bool(resolved));
            }
            Op::SetGlobalResolved(name) => {
                let len = vm.stack.len();
                let (resolved, v) = (vm.stack[len - 2].as_bool().unwrap_or(false), vm.stack[len - 1]);
                vm.stack.swap_remove(len - 2);
                if !resolved { let t = self.vm.atoms.to_rc(name); return Err(self.vm.reference_error(&format!("{t} is not defined"))); }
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
                let mut cur_pc = vm.frames[fi].pc as usize;
                let start = cur_pc - 1;
                while matches!(
                    code.ops.get(cur_pc),
                    Some(Op::DeclareGlobal(..) | Op::DeclareGlobalVar(..) | Op::DeclareEvalGlobalVar(..) | Op::DeclareGlobalAnnexB(_))
                ) { cur_pc += 1; }
                vm.frames[fi].pc = cur_pc as u32;
                vm.declare_globals(&code.ops[start..cur_pc])?;
            }
            Op::InitEvalEnv(slot) => { let env = vm.alloc_object(None, ObjectKind::Ordinary); vm.stack[base + slot as usize] = JsValue::from_obj(env); }
            Op::DeclareEvalVar(name) => {
                let env = vm.upvalue_value(code.eval_var_env_upvalue).as_obj().unwrap();
                if vm.get_own(env, name).is_none() { vm.define_value(env, name, JsValue::UNDEFINED, PropFlags::DEFAULT); }
            }
            Op::StoreAnnexBEvalVar(name) => {
                let env = vm.upvalue_value(code.eval_var_env_upvalue).as_obj().unwrap();
                let v = *vm.stack.last().unwrap();
                vm.define_value(env, name, v, PropFlags::DEFAULT);
            }
            Op::GetDynamic(i) | Op::SetDynamic(i) | Op::TypeofDynamic(i) | Op::DeleteDynamic(i) | Op::GetDynamicCall(i) => {
                self.dynamic_op(op, &code.dynamic_vars[i as usize], base, false)?;
            }
            Op::ResolveWith(i) | Op::GetResolved(i) | Op::SetResolved(i) => self.resolved_op(op, &code.dynamic_vars[i as usize], base)?,
            Op::StoreAnnexBGlobal(name) => self.store_annex_b_global(name)?,
            Op::InitGlobal(name) => {
                let v = vm.stack[vm.stack.len() - 1];
                if let Some((slot, _)) = vm.global_lex.get_mut(&name) { *slot = v; }
            }
            Op::BuildArguments(unmapped) => { let v = self.build_arguments(unmapped); self.vm.stack.push(v); }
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
            Op::DeleteElem => {
                let len = vm.stack.len();
                let (obj, key) = (vm.stack[len - 2], vm.stack[len - 1]);
                if obj.is_nullish() { return Err(vm.type_error("Cannot convert undefined or null to object")); }
                let atom = match obj.as_obj() {
                    Some(o) => self.property_key_for(o, key, true)?,
                    None => self.lookup_property_key(key)?,
                };
                let ok = match atom { Some(atom) => self.delete(obj, atom)?, None => true };
                self.vm.stack.truncate(len - 1);
                self.vm.stack[len - 2] = JsValue::from_bool(ok);
            }
            Op::PushKey(key) => vm.stack.push(JsValue::private_key(key)),
            Op::CheckDefined => {
                if vm.stack.last().unwrap().is_nullish() {
                    return Err(vm.type_error("Cannot destructure undefined or null"));
                }
            }
            Op::ToString => {
                let v = *vm.stack.last().unwrap();
                let s = self.to_string(v)?;
                let v = self.vm.new_string_rc(s);
                *self.vm.stack.last_mut().unwrap() = v;
            }
            Op::TaggedTemplate(i) => {
                let key = (vm.frames[fi].func, i);
                let obj = if let Some(&obj) = vm.template_cache.get(&key) {
                    obj
                } else {
                    let (c, r) = &code.template_sites[i as usize];
                    let cooked = c.iter().map(|s| s.map_or(JsValue::UNDEFINED, JsValue::from_str_id)).collect();
                    let raw = vm.new_array(r.iter().copied().map(JsValue::from_str_id).collect());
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
                let len = vm.stack.len();
                let (obj, key) = (vm.stack[len - 2], vm.stack[len - 1]);
                if obj.is_nullish() { return Err(self.nullish_base_error(obj, key, "read", "reading")); }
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
                if val.is_object() || val.is_null() { self.mop_set_proto(obj, val.as_obj())?; }
            }
            Op::DefineGetter(name) | Op::DefineSetter(name) => {
                let f = vm.stack.pop().and_then(|v| v.as_obj()).expect("accessor function");
                let obj = vm.stack[vm.stack.len() - 1].as_obj().expect("literal object");
                vm.define_accessor(obj, name, f, matches!(op, Op::DefineGetter(_)), PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
            }
            Op::DefineMethod(name, kind) => self.define_method(name, kind)?,
            Op::DeleteSuper => return Err(vm.reference_error("Cannot delete a super property")),
            Op::GetSuperBase => {
                let base_v = self.super_base()?.map_or(JsValue::NULL, JsValue::from_obj);
                self.vm.stack.push(base_v);
            }
            Op::SetSuperProp(k) => {
                let len = vm.stack.len();
                let (receiver, val) = (vm.stack[len - 2], vm.stack[len - 1]);
                let Some(proto) = self.super_base()? else { return Err(self.vm.type_error("Super prototype is null")); };
                if !self.set_prop(proto, k, val, receiver)? && self.is_strict() {
                    return Err(self.vm.type_error("Cannot assign to super property"));
                }
                self.vm.stack.truncate(len - 2);
                self.vm.stack.push(val);
            }
            Op::SetSuperElem => {
                let at = vm.stack.len() - 4;
                let (receiver, key_val, base_val, val) = (vm.stack[at], vm.stack[at + 1], vm.stack[at + 2], vm.stack[at + 3]);
                let Some(proto) = base_val.as_obj() else { return Err(self.vm.type_error("Super prototype is null")); };
                let key = match key_val.as_private_key() { Some(k) => k, None => self.to_property_key(key_val)? };
                if !self.set_prop(proto, key, val, receiver)? && self.is_strict() {
                    return Err(self.vm.type_error("Cannot assign to super property"));
                }
                self.vm.stack.truncate(at);
                self.vm.stack.push(val);
            }
            Op::GetSuperElem(keep) => {
                let at = vm.stack.len() - 3;
                let (receiver, key_val, base_val) = (vm.stack[at], vm.stack[at + 1], vm.stack[at + 2]);
                let Some(proto) = base_val.as_obj() else { return Err(self.vm.type_error("Super prototype is null")); };
                let key = match key_val.as_private_key() { Some(k) => k, None => self.to_property_key(key_val)? };
                if keep { self.vm.stack[at + 1] = JsValue::private_key(key); }
                let val = self.get_prop(proto, key, receiver)?;
                if !keep { self.vm.stack.truncate(at); }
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
            Op::ApplyDecorator(flags) => self.apply_decorator(flags)?,
            Op::RunDecorInitializers => self.run_decor_initializers()?,
            Op::Instanceof => {
                let len = vm.stack.len();
                let (a, b) = (vm.stack[len - 2], vm.stack[len - 1]);
                let r = self.instance_of(a, b)?;
                self.vm.stack.truncate(len - 1);
                self.vm.stack[len - 2] = JsValue::from_bool(r);
            }
            Op::In => {
                let len = vm.stack.len();
                let (key, obj) = (vm.stack[len - 2], vm.stack[len - 1]);
                let Some(o) = obj.as_obj() else {
                    return Err(vm.type_error("Cannot use 'in' operator to search for a key in a non-object"));
                };
                let r = match self.property_key_for(o, key, false)? { Some(a) => self.mop_has(o, a)?, None => false };
                self.vm.stack.truncate(len - 1);
                self.vm.stack[len - 2] = JsValue::from_bool(r);
            }
            Op::Throw => return Err(JsException::Thrown(vm.stack.pop().expect("thrown value"))),
            Op::ThrowInvalidLhs => return Err(vm.throw_error(ErrorKind::ReferenceError, "Invalid left-hand side in assignment")),
            Op::ThrowConstAssign(name) => {
                let text = vm.atoms.to_rc(name);
                return Err(vm.type_error(&format!("Assignment to constant variable '{text}'.")));
            }
            Op::DirectEvalSpread(_) | Op::TailDirectEvalSpread(_) | Op::CallSpread
            | Op::TailCallSpread | Op::SuperCallSpread | Op::ConstructSpread => {
                let arr = vm.stack.pop().unwrap().as_obj().unwrap();
                let n = vm.dense_elements(arr).unwrap().len();
                vm.check_alloc(n.saturating_mul(8))?;
                let args = vm.dense_elements(arr).unwrap().clone();
                vm.stack.extend(args);
                match op {
                    Op::DirectEvalSpread(site) => self.direct_eval(site, n)?,
                    Op::TailDirectEvalSpread(site) => self.tail_direct_eval(site, n)?,
                    Op::SuperCallSpread => self.super_construct(n)?,
                    Op::ConstructSpread => { self.call_op(n, true)?; }
                    Op::TailCallSpread => self.tail_call_op(n)?,
                    _ => { self.call_op(n, false)?; }
                }
            }
            Op::RestArgs(start) => {
                let args = vm.frame_args(&vm.frames[fi]).get(start as usize..).unwrap_or(&[]).to_vec();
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
                let (arr, src) = (vm.stack[n - 2].as_obj().unwrap(), vm.stack[n - 1]);
                let method = self.get_v(src, Atom::SYM_ITERATOR)?;
                crate::builtins::iterator::consume(self, src, method, |cx, v, _| cx.vm.push_literal_item(arr, v))?;
                self.vm.stack.pop();
            }
            Op::CopyDataProps(count) => self.copy_data_props(count as usize)?,
            Op::DirectEval(site, argc) => self.direct_eval(site, argc as usize)?,
            Op::TailDirectEval(site, argc) => self.tail_direct_eval(site, argc as usize)?,
            Op::NewPrivateKey(name) => {
                let description = vm.atoms.to_rc(name);
                let key = vm.atoms.new_private(description);
                vm.stack.push(JsValue::private_key(key));
            }
            Op::SetHome => {
                let len = vm.stack.len();
                let (home, f) = (vm.stack[len - 2].as_obj(), vm.stack[len - 1].as_obj().unwrap());
                if let ObjectKind::Closure { home_object, .. } = &mut vm.heap.obj_mut(f).kind { *home_object = home; }
            }
            Op::AttachFieldInit => {
                let init = vm.stack.pop().unwrap().as_obj();
                let ctor = vm.stack[vm.stack.len() - 2].as_obj().unwrap();
                if let ObjectKind::Closure { field_init, .. } = &mut vm.heap.obj_mut(ctor).kind { *field_init = init; }
            }
            Op::HasPrivate => {
                let target = vm.stack.pop().unwrap();
                let obj = target.as_obj().ok_or_else(|| vm.type_error("Private brand check needs an object"))?;
                let key = vm.stack.last().unwrap().as_private_key().unwrap();
                *vm.stack.last_mut().unwrap() = JsValue::from_bool(vm.own_flags(obj, key).is_some());
            }
            Op::GetPrivate | Op::SetPrivate | Op::DefinePrivate | Op::DefineField(_) | Op::DefinePrivateAccessor(_) => {
                self.private_property(op)?;
            }
            Op::GetSuperCtor => {
                let ctor = vm.stack.last().unwrap().as_obj().unwrap();
                let proto = self.mop_get_proto(ctor)?;
                *self.vm.stack.last_mut().unwrap() = proto.map_or(JsValue::NULL, JsValue::from_obj);
            }
            Op::BindThisLocal(i) => {
                let at = base + i as usize;
                if !vm.stack[at].is_hole() { return Err(vm.reference_error("Super constructor may only be called once")); }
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
                let (start, n) = { let f = &vm.frames[fi]; (f.args_start, f.args_len as usize) };
                vm.check_alloc(n.saturating_mul(8))?;
                if start != u32::MAX {
                    vm.stack.extend_from_slice(&vm.saved_args[start as usize..start as usize + n]);
                }
                self.super_construct(n)?;
            }
            Op::SuspendStart | Op::Yield | Op::YieldDelegate | Op::Await => {
                let result = self.suspend_op(op)?;
                if self.vm.frames.len() == entry { return Ok(Some(result)); }
                self.vm.stack.push(result);
            }
            Op::CheckIteratorObject => {
                if !vm.stack.last().unwrap().is_object() { return Err(vm.type_error("Iterator result must be an object")); }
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
                let record = crate::builtins::iterator::IteratorRecord { object: vm.stack[len - 2], next: vm.stack[len - 1] };
                let item = record.step(self)?;
                self.vm.stack.extend([item.unwrap_or(JsValue::UNDEFINED), JsValue::from_bool(item.is_none())]);
            }
            Op::IteratorRest => {
                let len = vm.stack.len();
                let record = crate::builtins::iterator::IteratorRecord { object: vm.stack[len - 2], next: vm.stack[len - 1] };
                let arr = vm.new_array(Vec::new());
                vm.stack.push(JsValue::from_obj(arr));
                while let Some(v) = record.step(self)? { self.vm.push_literal_item(arr, v)?; }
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
                let at = vm.stack.len() - 3;
                let (v, keys, mut index) = (vm.stack[at], vm.stack[at + 1].as_obj().unwrap(), vm.stack[at + 2].as_int().unwrap_or(0) as usize);
                let receiver = if v.is_nullish() { None } else { Some(self.to_object(v)?) };
                let found = self.with_roots(|cx| {
                    if let Some(o) = receiver { cx.root(JsValue::from_obj(o)); }
                    loop {
                        cx.vm.tick()?;
                        let Some(k) = cx.vm.dense_elements(keys).and_then(|e| e.get(index)).copied() else { return Ok(None); };
                        index += 1;
                        if let Some(o) = receiver {
                            if cx.for_in_present(o, k)? { return Ok(Some(k)); }
                        }
                    }
                })?;
                self.vm.stack.truncate(at);
                if let Some(k) = found { self.vm.stack.extend([k, JsValue::number(index as f64)]); }
                else { self.vm.frames[fi].pc = done; }
            }
            Op::UsingInit(slot) => vm.stack[base + slot as usize] = crate::builtins::disposable::new_resource_list(vm),
            Op::UsingAdd(slot, is_async) => self.using_add(base + slot as usize, is_async)?,
            Op::DisposeNext(slot) => self.dispose_next(base + slot as usize)?,
            Op::DisposeMerge(kind, value) => self.dispose_merge(base + kind as usize, base + value as usize),
            _ => unreachable!("hot opcode handled in run_inner"),
        }
        Ok(None)
    }
}
