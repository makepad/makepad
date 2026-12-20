//! The cold opcodes (`HOT_OPCODES` and above), out of the dispatch loop so
//! it stays compact. Each runs with the frame state published: `pc` is past
//! the instruction and the stack ends at the frame's last register.

use super::dynamic::DynAccess;
use super::exec::Cold;
use super::ops::THIS_MESSAGE;
use super::*;
use crate::reg_bytecode::{
    array_append, class_op, convert, dispose_op, dynamic_op, dynamic_pair, global_read, global_write, import_flags,
    private_op, super_elem, throw_error, using_op, Insn, Opcode as O,
};

impl JsContext<'_> {
    /// Executes a cold instruction of the innermost frame `fi`.
    /// `Cold::Done` only when suspension completes the frame at `entry`.
    #[cold]
    #[inline(never)]
    pub(super) fn exec_cold(
        &mut self,
        insn: Insn,
        code: &Rc<FunctionBytecode>,
        fi: usize,
        base: usize,
        entry: usize,
    ) -> JsResult<Cold> {
        let Insn { op, a, b, c } = insn;
        let (ra, rb) = (base + a as usize, base + b as usize);
        let vm = &mut *self.vm;
        match op {
            O::TailCall | O::TailCallSpread => {
                let argc = self.call_window(op == O::TailCallSpread, rb, c as usize)?;
                return Ok(match self.tail_call_op(argc)? {
                    None => Cold::Next,
                    Some(v) => Cold::Return(v),
                });
            }
            O::TailDirectEval | O::TailDirectEvalSpread => {
                let argc = self.call_window(op == O::TailDirectEvalSpread, rb, c as usize)?;
                return Ok(match self.tail_direct_eval(argc)? {
                    None => Cold::Next,
                    Some(v) => Cold::Return(v),
                });
            }
            O::CallSpread | O::ConstructSpread | O::SuperCall | O::SuperCallSpread | O::DirectEval
            | O::DirectEvalSpread => {
                let spread = matches!(op, O::CallSpread | O::ConstructSpread | O::SuperCallSpread | O::DirectEvalSpread);
                let argc = self.call_window(spread, rb, if spread { 0 } else { c as usize })?;
                self.vm.frames[fi].ret_reg = a as u16;
                let pushed = match op {
                    O::CallSpread => self.call_op(argc, false)?,
                    O::ConstructSpread => self.call_op(argc, true)?,
                    O::SuperCall | O::SuperCallSpread => self.super_construct(argc)?,
                    _ => self.direct_eval(argc)?,
                };
                return Ok(self.called(pushed));
            }
            O::SuperCallForward => {
                let (start, n) = { let f = &vm.frames[fi]; (f.args_start, f.args_len as usize) };
                vm.check_alloc(n.saturating_mul(8))?;
                vm.stack.truncate(rb + 2);
                if start != u32::MAX {
                    let args = vm.saved_args[start as usize..start as usize + n].to_vec();
                    vm.stack.extend(args);
                }
                let argc = vm.stack.len() - rb - 2;
                vm.frames[fi].ret_reg = a as u16;
                let pushed = self.super_construct(argc)?;
                return Ok(self.called(pushed));
            }
            O::CheckThis => {
                if vm.stack[ra].is_hole() {
                    return Err(vm.reference_error(THIS_MESSAGE));
                }
            }
            O::GetUpvalRaw => vm.stack[ra] = vm.upvalue_value(b as u16),
            O::InitUpval => {
                let id = vm.upvalue_id(b as u16);
                let v = vm.stack[ra];
                match vm.heap.upvalue(id) {
                    Upvalue::Open(at) => vm.stack[at] = v,
                    Upvalue::Closed(_) => vm.heap.set_upvalue(id, Upvalue::Closed(v)),
                }
            }
            O::BindThisUpval => {
                let id = vm.upvalue_id(b as u16);
                let value = vm.stack[ra];
                match vm.heap.upvalue(id) {
                    Upvalue::Open(at) if vm.stack[at].is_hole() => vm.stack[at] = value,
                    Upvalue::Closed(old) if old.is_hole() => vm.heap.set_upvalue(id, Upvalue::Closed(value)),
                    _ => return Err(vm.reference_error("Super constructor may only be called once")),
                }
            }
            O::BuildArguments => {
                let v = self.build_arguments(b != 0);
                self.vm.stack[ra] = v;
            }
            O::RestArgs => vm.stack[ra] = vm.rest_args(b as usize),
            O::InitEvalEnv => {
                let env = vm.alloc_object(None, ObjectKind::Ordinary);
                vm.stack[ra] = JsValue::from_obj(env);
            }
            O::GetGlobal => {
                let v = self.get_global(code.cold_atom(b))?;
                self.vm.stack[ra] = v;
            }
            O::SetGlobal => {
                let v = vm.stack[ra];
                self.set_global(code.cold_atom(b), v)?;
            }
            O::GlobalRead => {
                let name = code.cold_atom(c);
                let lexical = vm.global_lex.contains_key(&name);
                let v = match b as u8 {
                    global_read::RESOLVE => JsValue::from_bool(lexical || self.mop_has(self.vm.global, name)?),
                    global_read::DELETE => JsValue::from_bool(!lexical && vm.delete_own(vm.global, name)),
                    _ => {
                        let known = lexical || self.mop_has(self.vm.global, name)?;
                        let v = if known { self.get_global(name)? } else { JsValue::UNDEFINED };
                        self.vm.realm.typeof_names[self.vm.typeof_index(v)]
                    }
                };
                self.vm.stack[ra] = v;
            }
            O::GlobalWrite => {
                let (name, v) = (code.cold_atom(c), vm.stack[ra]);
                match b as u8 {
                    global_write::INIT => {
                        if let Some((slot, _)) = vm.global_lex.get_mut(&name) {
                            *slot = v;
                        }
                    }
                    global_write::ANNEX_B_GLOBAL => self.store_annex_b_global(name, v)?,
                    _ => {
                        let env = vm.upvalue_value(code.eval_var_env_upvalue()).as_obj().unwrap();
                        vm.define_value(env, name, v, PropFlags::DEFAULT);
                    }
                }
            }
            O::SetGlobalResolved => {
                let name = code.cold_atom(c);
                let (v, resolved) = (vm.stack[ra], vm.stack[rb].as_bool().unwrap_or(false));
                if !resolved {
                    let t = vm.atoms.to_rc(name);
                    return Err(vm.reference_error(&format!("{t} is not defined")));
                }
                self.set_global(name, v)?;
            }
            O::DeclareGlobals => vm.declare_globals(&code.global_decls()[b as usize])?,
            O::DeclareEvalVar => {
                let name = code.cold_atom(b);
                let env = vm.upvalue_value(code.eval_var_env_upvalue()).as_obj().unwrap();
                if vm.get_own(env, name).is_none() {
                    vm.define_value(env, name, JsValue::UNDEFINED, PropFlags::DEFAULT);
                }
            }
            O::GetProp => {
                let obj = vm.stack[rb];
                let v = self.get_v(obj, code.cold_atom(c))?;
                self.vm.stack[ra] = v;
            }
            O::SetProp => {
                let (obj, val) = (vm.stack[ra], vm.stack[rb]);
                self.put(obj, code.cold_atom(c), val)?;
            }
            O::DeleteProp => {
                let obj = vm.stack[rb];
                let ok = self.delete(obj, code.cold_atom(c))?;
                self.vm.stack[ra] = JsValue::from_bool(ok);
            }
            O::DeleteElem => {
                let (obj, key) = (vm.stack[rb], vm.stack[base + c as usize]);
                let ok = self.delete_elem_val(obj, key)?;
                self.vm.stack[ra] = JsValue::from_bool(ok);
            }
            O::DefineProp => {
                let obj = vm.stack[ra].as_obj().expect("literal object");
                vm.define_value(obj, code.cold_atom(c), vm.stack[rb], PropFlags::DEFAULT);
            }
            O::DefineComputedProp => vm.define_computed_prop(ra, rb, c != 0),
            O::DefineMethod => {
                let (target, key, f) = (vm.stack[ra], vm.stack[rb].as_private_key().expect("method key"), vm.stack[rb + 1]);
                self.define_method(target, key, f, c as u8)?;
            }
            O::SetPrototype => {
                let (obj, proto) = (vm.stack[ra].as_obj().expect("literal object"), vm.stack[rb]);
                if proto.is_object() || proto.is_null() {
                    self.mop_set_proto(obj, proto.as_obj())?;
                }
            }
            O::CopyDataProps => {
                let excluded: Vec<Atom> =
                    vm.stack[rb + 1..rb + 1 + c as usize].iter().map(|k| k.as_private_key().expect("excluded key")).collect();
                let (target, source) = (vm.stack[ra], vm.stack[rb]);
                self.copy_data_props(target, source, &excluded)?;
            }
            O::ArrayAppend => {
                let arr = vm.stack[ra].as_obj().expect("array literal");
                match c as u8 {
                    array_append::VALUE => vm.push_literal_item(arr, vm.stack[rb])?,
                    array_append::HOLE => vm.push_literal_item(arr, JsValue::HOLE)?,
                    _ => {
                        let src = vm.stack[rb];
                        let method = self.get_v(src, Atom::SYM_ITERATOR)?;
                        crate::builtins::iterator::consume(self, src, method, |cx, v, _| cx.vm.push_literal_item(arr, v))?;
                    }
                }
            }
            O::MakeClass => {
                // `[heritage? ctor]` from `r[b]`: the stack form runs above
                // the frame, and the prototype goes to `r[a]`.
                let has_super = c != 0;
                let top = vm.stack.len();
                if has_super {
                    vm.stack.push(vm.stack[rb]);
                }
                vm.stack.push(vm.stack[rb + 1]);
                let made = self.make_class(has_super);
                let vm = &mut *self.vm;
                let proto = vm.stack.last().copied();
                vm.stack.truncate(top);
                made?;
                vm.stack[ra] = proto.expect("class prototype");
            }
            O::ApplyDecorator => {
                let top = vm.stack.len();
                vm.stack.extend_from_within(rb..rb + 4);
                let applied = self.apply_decorator(c as u8);
                let vm = &mut *self.vm;
                let out = vm.stack.last().copied();
                vm.stack.truncate(top);
                applied?;
                vm.stack[ra] = out.expect("decorated value");
            }
            O::RunDecorInitializers => {
                let top = vm.stack.len();
                vm.stack.extend_from_within(rb..rb + 3);
                let ran = self.run_decor_initializers();
                let vm = &mut *self.vm;
                let out = vm.stack.last().copied();
                vm.stack.truncate(top);
                ran?;
                vm.stack[ra] = out.expect("initialized value");
            }
            O::NewPrivateKey => {
                let description = vm.atoms.to_rc(code.cold_atom(b));
                let key = vm.atoms.new_private(description);
                vm.stack[ra] = JsValue::private_key(key);
            }
            O::LoadKey => vm.stack[ra] = JsValue::private_key(code.cold_atom(b)),
            O::PrivateOp => {
                let (receiver, key) = (vm.stack[rb], vm.stack[rb + 1]);
                let reads = matches!(c as u8, private_op::GET | private_op::HAS);
                let value = if reads { JsValue::UNDEFINED } else { vm.stack[rb + 2] };
                let v = self.private_op(c as u8, receiver, key, value)?;
                self.vm.stack[ra] = v;
            }
            O::ClassOp => match c as u8 {
                class_op::SET_HOME => {
                    let (home, f) = (vm.stack[ra].as_obj(), vm.stack[rb].as_obj().expect("method closure"));
                    vm.heap.set_closure_home(f, home);
                }
                class_op::ATTACH_FIELD_INIT => {
                    let (ctor, init) = (vm.stack[ra].as_obj().expect("class constructor"), vm.stack[rb].as_obj());
                    vm.heap.set_closure_field_init(ctor, init);
                }
                class_op::INIT_INSTANCE_FIELDS => {
                    let (this, ctor) = (vm.stack[ra], vm.stack[rb].as_obj().expect("class constructor"));
                    if let Some(init) = vm.heap.closure_field_init(ctor) {
                        self.call(JsValue::from_obj(init), this, &[])?;
                    }
                }
                class_op::BIND_THIS => {
                    if !vm.stack[ra].is_hole() {
                        return Err(vm.reference_error("Super constructor may only be called once"));
                    }
                    vm.stack[ra] = vm.stack[rb];
                }
                class_op::SUPER_CTOR => {
                    let ctor = vm.stack[rb].as_obj().expect("class constructor");
                    let proto = self.mop_get_proto(ctor)?;
                    self.vm.stack[ra] = proto.map_or(JsValue::NULL, JsValue::from_obj);
                }
                _ => {
                    let proto = self.super_base()?;
                    self.vm.stack[ra] = proto.map_or(JsValue::NULL, JsValue::from_obj);
                }
            },
            O::GetSuperProp => {
                let this = vm.stack[rb];
                let v = match self.super_base()? {
                    Some(proto) => self.get_prop(proto, code.cold_atom(c), this)?,
                    None => return Err(self.vm.type_error("Super prototype is null")),
                };
                self.vm.stack[ra] = v;
            }
            O::SetSuperProp => {
                let (receiver, val) = (vm.stack[ra], vm.stack[rb]);
                let Some(proto) = self.super_base()? else { return Err(self.vm.type_error("Super prototype is null")) };
                if !self.set_prop(proto, code.cold_atom(c), val, receiver)? && self.is_strict() {
                    return Err(self.vm.type_error("Cannot assign to super property"));
                }
            }
            O::SuperElemOp => {
                let (receiver, key_val, base_val) = (vm.stack[rb], vm.stack[rb + 1], vm.stack[rb + 2]);
                let Some(proto) = base_val.as_obj() else { return Err(vm.type_error("Super prototype is null")) };
                let key = match key_val.as_private_key() {
                    Some(k) => k,
                    None => self.to_property_key(key_val)?,
                };
                match c as u8 {
                    super_elem::SET => {
                        let val = self.vm.stack[rb + 3];
                        if !self.set_prop(proto, key, val, receiver)? && self.is_strict() {
                            return Err(self.vm.type_error("Cannot assign to super property"));
                        }
                        self.vm.stack[ra] = val;
                    }
                    sub => {
                        if sub == super_elem::GET_KEEP_KEY {
                            self.vm.stack[rb + 1] = JsValue::private_key(key);
                        }
                        let v = self.get_prop(proto, key, receiver)?;
                        self.vm.stack[ra] = v;
                    }
                }
            }
            O::DynamicOp => {
                let var = &code.dynamic_vars()[c as usize];
                let access = match b as u8 {
                    dynamic_op::RESOLVE_WITH => {
                        let env = self.resolve_with(var, base)?;
                        self.vm.stack[ra] = env;
                        return Ok(Cold::Next);
                    }
                    dynamic_op::GET => DynAccess::Get,
                    dynamic_op::SET => DynAccess::Set(vm.stack[ra]),
                    dynamic_op::TYPEOF => DynAccess::Typeof,
                    _ => DynAccess::Delete,
                };
                let (v, _) = self.dynamic_op(access, var, base, false)?;
                if !matches!(access, DynAccess::Set(_)) {
                    self.vm.stack[ra] = v;
                }
            }
            O::DynamicPairOp => {
                let var = &code.dynamic_vars()[c as usize];
                match b as u8 {
                    dynamic_pair::GET_CALL => {
                        let (callee, this) = self.dynamic_op(DynAccess::GetCall, var, base, false)?;
                        self.vm.stack[ra] = callee;
                        self.vm.stack[ra + 1] = this;
                    }
                    dynamic_pair::GET_RESOLVED => {
                        let env = vm.stack[ra];
                        let v = self.get_resolved(var, base, env)?;
                        self.vm.stack[ra + 1] = v;
                    }
                    _ => {
                        let (env, v) = (vm.stack[ra], vm.stack[ra + 1]);
                        self.set_resolved(var, base, env, v)?;
                        self.vm.stack[ra] = v;
                    }
                }
            }
            O::Pow => {
                let (x, y) = (vm.stack[rb], vm.stack[base + c as usize]);
                let v = self.binary_vals(op, x, y)?;
                self.vm.stack[ra] = v;
            }
            O::In => {
                let (key, obj) = (vm.stack[rb], vm.stack[base + c as usize]);
                let r = self.in_val(key, obj)?;
                self.vm.stack[ra] = JsValue::from_bool(r);
            }
            O::NewRegExp => {
                let re = code.regexps()[b as usize].clone();
                let obj = crate::builtins::regexp::instance(vm, vm.realm.regexp_proto, re);
                vm.stack[ra] = obj;
            }
            O::TaggedTemplate => {
                let key = (vm.frames[fi].func, b);
                let obj = if let Some(&obj) = vm.template_cache.get(&key) {
                    obj
                } else {
                    let (cooked, raw) = &code.template_sites()[b as usize];
                    let cooked = cooked.iter().map(|s| s.map_or(JsValue::UNDEFINED, JsValue::from_str_id)).collect();
                    let raw = vm.new_array(raw.iter().copied().map(JsValue::from_str_id).collect());
                    let cooked = vm.new_array(cooked);
                    vm.define_value(cooked, Atom::RAW, JsValue::from_obj(raw), PropFlags::NONE);
                    crate::builtins::object::lock(vm, raw, true);
                    crate::builtins::object::lock(vm, cooked, true);
                    vm.template_cache.insert(key, cooked);
                    cooked
                };
                vm.stack[ra] = JsValue::from_obj(obj);
            }
            O::Convert => {
                let v = vm.stack[rb];
                let out = match c as u8 {
                    convert::TO_STRING => self.to_string_value(v)?,
                    convert::TO_PROPERTY_KEY => JsValue::private_key(self.to_property_key(v)?),
                    convert::TO_OBJECT => JsValue::from_obj(self.to_object(v)?),
                    convert::CHECK_DEFINED => {
                        if v.is_nullish() {
                            return Err(vm.type_error("Cannot destructure undefined or null"));
                        }
                        v
                    }
                    convert::CHECK_ITERATOR_RESULT => {
                        if !v.is_object() {
                            return Err(vm.type_error("Iterator result must be an object"));
                        }
                        v
                    }
                    _ => {
                        let text = v.as_str_id().map(|s| vm.heap.str_buf(s));
                        let Some(big) = vm.parse_bigint(text.as_deref().unwrap_or(""))? else {
                            return Err(vm.throw_error(ErrorKind::SyntaxError, "Invalid BigInt syntax"));
                        };
                        vm.new_bigint(big)?
                    }
                };
                self.vm.stack[ra] = out;
            }
            O::Throw => return Err(JsException::Thrown(vm.stack[ra])),
            O::ThrowError => {
                return Err(match a as u8 {
                    throw_error::INVALID_LHS => {
                        vm.throw_error(ErrorKind::ReferenceError, "Invalid left-hand side in assignment")
                    }
                    throw_error::CONST_ASSIGN => {
                        let text = vm.atoms.to_rc(code.cold_atom(b));
                        vm.type_error(&format!("Assignment to constant variable '{text}'."))
                    }
                    throw_error::MISSING_DELEGATE_THROW => vm.type_error("Delegated iterator has no throw method"),
                    _ => vm.reference_error("Cannot delete a super property"),
                });
            }
            O::ForInInit => {
                let v = vm.stack[rb];
                let keys = self.for_in_keys(v)?;
                self.vm.stack[ra] = keys;
            }
            O::ForInNext => {
                // State `[object, keys, index]` from `r[b]`; the index
                // advances in place.
                let (v, keys) = (vm.stack[rb], vm.stack[rb + 1].as_obj().expect("for-in keys"));
                let mut index = vm.stack[rb + 2].as_int().unwrap_or(0) as usize;
                let receiver = if v.is_nullish() { None } else { Some(self.to_object(v)?) };
                let found = self.with_temp_roots(|cx| {
                    if let Some(o) = receiver {
                        cx.root(JsValue::from_obj(o));
                    }
                    loop {
                        cx.vm.tick()?;
                        let Some(k) = cx.vm.dense_elements(keys).and_then(|e| e.get(index)).copied() else { return Ok(None) };
                        index += 1;
                        if let Some(o) = receiver {
                            let key = k.as_private_key().expect("for-in key");
                            if cx.for_in_present(o, key)? {
                                return Ok(Some(cx.vm.atom_to_value(key)));
                            }
                        }
                    }
                })?;
                let vm = &mut *self.vm;
                vm.stack[rb + 2] = JsValue::number(index as f64);
                match found {
                    Some(k) => vm.stack[ra] = k,
                    None => vm.frames[fi].pc += c,
                }
            }
            O::GetIterator => {
                let source = vm.stack[rb];
                let (object, next) = if c != 0 {
                    let top = vm.stack.len();
                    vm.stack.push(source);
                    let got = self.get_async_iterator();
                    let vm = &mut *self.vm;
                    let pair = got.map(|()| (vm.stack[top], vm.stack[top + 1]));
                    vm.stack.truncate(top);
                    pair?
                } else {
                    let method = self.get_v(source, Atom::SYM_ITERATOR)?;
                    let record = self.with_temp_roots(|cx| {
                        crate::builtins::iterator::IteratorRecord::from_method(cx, source, method)
                    })?;
                    (record.object, record.next)
                };
                self.vm.stack[ra] = object;
                self.vm.stack[ra + 1] = next;
            }
            O::IteratorNext => {
                let record = crate::builtins::iterator::IteratorRecord { object: vm.stack[rb], next: vm.stack[rb + 1] };
                let item = record.step(self)?;
                self.vm.stack[ra] = item.unwrap_or(JsValue::UNDEFINED);
                self.vm.stack[ra + 1] = JsValue::from_bool(item.is_none());
            }
            O::IteratorRest => {
                let record = crate::builtins::iterator::IteratorRecord { object: vm.stack[rb], next: vm.stack[rb + 1] };
                let arr = vm.new_array(Vec::new());
                // The array fills rooted in a register above the frame.
                vm.stack.push(JsValue::from_obj(arr));
                let filled = (|| {
                    while let Some(v) = record.step(self)? {
                        self.vm.push_literal_item(arr, v)?;
                    }
                    Ok(())
                })();
                self.vm.stack.pop();
                filled?;
                self.vm.stack[ra] = JsValue::from_obj(arr);
            }
            O::IteratorClose => {
                let iter = vm.stack[ra];
                crate::builtins::iterator::close(self, iter, b != 0)?;
            }
            O::Suspend => {
                vm.frames[fi].ret_reg = a as u16;
                let value = vm.stack[rb];
                let result = self.suspend_op(c as u8, value)?;
                if self.vm.frames.len() == entry {
                    return Ok(Cold::Done(result));
                }
                self.vm.deliver(result);
            }
            O::UsingOp => match c as u8 {
                using_op::INIT => vm.stack[ra] = crate::builtins::disposable::new_resource_list(vm),
                sub => {
                    let value = vm.stack[rb];
                    self.using_add_val(ra, value, sub == using_op::ADD_ASYNC)?;
                }
            },
            O::DisposeOp => match c as u8 {
                dispose_op::NEXT => {
                    let [value, tag] = self.dispose_next_val(rb)?;
                    self.vm.stack[ra] = value;
                    self.vm.stack[ra + 1] = tag;
                }
                _ => {
                    let thrown = vm.stack[rb];
                    self.dispose_merge_val(ra, ra + 1, thrown);
                }
            },
            O::ImportMeta => {
                let v = crate::module::exec_import_meta(self, code.module_id().expect("module"))?;
                self.vm.stack[ra] = v;
            }
            O::DynamicImport => {
                let flags = c as u8;
                let spec = vm.stack[rb];
                let options = (flags & import_flags::HAS_OPTIONS != 0).then(|| vm.stack[rb + 1]);
                let phase = if flags & import_flags::PHASE_DEFER != 0 {
                    crate::module::ImportPhase::Defer
                } else if flags & import_flags::PHASE_SOURCE != 0 {
                    crate::module::ImportPhase::Source
                } else {
                    crate::module::ImportPhase::Evaluation
                };
                let v = crate::module::exec_dynamic_import(self, code.module_id(), spec, options, phase)?;
                self.vm.stack[ra] = v;
            }
            _ => unreachable!("hot opcode {op:?} handled in run_dispatch"),
        }
        Ok(Cold::Next)
    }

    /// Lays out the call window at `func_slot` as the end of the stack, a
    /// spread window's array (`[callee this array]`) expanded into its
    /// arguments. Returns the argument count.
    fn call_window(&mut self, spread: bool, func_slot: usize, argc: usize) -> JsResult<usize> {
        if spread { return self.spread_call_window(func_slot); }
        self.vm.stack.truncate(func_slot + 2 + argc);
        Ok(argc)
    }

    /// Expand the already evaluated argument array, leaving the same
    /// rooted window for interpreted and native callers.
    pub fn spread_call_window(&mut self, func_slot: usize) -> JsResult<usize> {
        let vm = &mut *self.vm;
        let arr = vm.stack[func_slot + 2].as_obj().expect("spread arguments");
        let n = vm.dense_elements(arr).expect("spread arguments").len();
        vm.check_alloc(n.saturating_mul(8))?;
        let args = &vm.heap.array(arr).expect("spread arguments").elements;
        vm.stack.truncate(func_slot + 2);
        vm.stack.extend_from_slice(args);
        Ok(n)
    }

    /// After a call laid out by `call_window`: a pushed frame runs next;
    /// otherwise the result that replaced the window goes to the
    /// destination register.
    fn called(&mut self, pushed: bool) -> Cold {
        if !pushed {
            let v = self.vm.stack.pop().expect("call result");
            self.vm.deliver(v);
        }
        Cold::Next
    }
}
