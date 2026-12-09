//! Dynamic name references: `with` objects, `eval` variable environments
//! and their fall-back bindings.

use super::ops::TDZ_MESSAGE;
use super::*;

impl JsContext<'_> {
    /// `resolved` leaves the environments out: `ResolveWith` already found
    /// that none of them binds the name, and the reference stays with the
    /// static binding whatever was declared since.
    pub(super) fn dynamic_op(&mut self, op: Op, var: &crate::bytecode::DynamicVar, base: usize, resolved: bool) -> JsResult<()> {
        use crate::bytecode::{BindingKind, VarFallback};
        let strict = self.is_strict();
        let mut found = None;
        for env in var.envs.iter().filter(|_| !resolved) {
            self.vm.tick()?;
            let (desc, vm) = (env.desc, &mut *self.vm);
            let value = if desc.is_local { vm.stack[base + desc.index as usize] } else { vm.upvalue_value(desc.index) };
            let obj = value.as_obj().expect("dynamic environment");
            if !env.is_with {
                if let Some((SlotValue::Data(v), _)) = vm.get_own(obj, var.name) {
                    found = Some((obj, v));
                    break;
                }
                continue;
            }
            if self.with_binding(obj, var.name)? {
                return self.with_op(op, obj, var.name);
            }
        }
        let vm = &mut *self.vm;
        if matches!(op, Op::DeleteDynamic(_)) {
            let ok = match found {
                Some((obj, _)) => vm.delete_own(obj, var.name),
                None if var.fallback == VarFallback::Global => {
                    !vm.global_lex.contains_key(&var.name) && vm.delete_own(vm.global, var.name)
                }
                None => false,
            };
            vm.stack.push(JsValue::from_bool(ok));
            return Ok(());
        }
        let val = if let Some((obj, current)) = found {
            if matches!(op, Op::SetDynamic(_)) {
                vm.define_value(obj, var.name, *vm.stack.last().unwrap(), PropFlags::DEFAULT);
                return Ok(());
            }
            current
        } else if var.fallback == VarFallback::Global {
            if matches!(op, Op::SetDynamic(_)) {
                let v = *vm.stack.last().unwrap();
                return self.set_global(var.name, v);
            }
            if matches!(op, Op::TypeofDynamic(_))
                && !vm.global_lex.contains_key(&var.name)
                && !self.mop_has(self.vm.global, var.name)?
            {
                JsValue::UNDEFINED
            } else {
                self.get_global(var.name)?
            }
        } else {
            let (current, kind) = match var.fallback {
                VarFallback::Local { slot, kind } => (vm.stack[base + slot as usize], kind),
                VarFallback::Upvalue { index, kind } => (vm.upvalue_value(index), kind),
                VarFallback::Global => unreachable!(),
            };
            if current.is_hole() {
                return Err(vm.reference_error(TDZ_MESSAGE));
            }
            if matches!(op, Op::SetDynamic(_)) {
                if kind == BindingKind::Const {
                    return Err(
                        vm.type_error(&format!("Assignment to constant variable '{}'.", vm.atoms.to_rc(var.name)))
                    );
                }
                if kind == BindingKind::FuncName {
                    if strict {
                        let name = vm.atoms.to_rc(var.name);
                        return Err(vm.type_error(&format!("Assignment to constant variable '{name}'.")));
                    }
                    return Ok(());
                }
                let v = *vm.stack.last().unwrap();
                match var.fallback {
                    VarFallback::Local { slot, .. } => vm.stack[base + slot as usize] = v,
                    VarFallback::Upvalue { index, .. } => {
                        let id = vm.upvalue_id(index);
                        match vm.heap.upvalue(id) {
                            Upvalue::Open(slot) => vm.stack[slot] = v,
                            Upvalue::Closed(_) => vm.heap.set_upvalue(id, Upvalue::Closed(v)),
                        }
                    }
                    VarFallback::Global => unreachable!(),
                }
                return Ok(());
            }
            current
        };
        let vm = &mut *self.vm;
        vm.stack.push(if matches!(op, Op::TypeofDynamic(_)) {
            vm.realm.typeof_names[vm.typeof_index(val)]
        } else {
            val
        });
        if matches!(op, Op::GetDynamicCall(_)) {
            vm.stack.push(JsValue::UNDEFINED);
        }
        Ok(())
    }

    /// HasBinding of an object environment record with `withEnvironment`
    /// set: the name is present and `@@unscopables` does not block it.
    pub(super) fn with_binding(&mut self, obj: ObjId, name: Atom) -> JsResult<bool> {
        self.with_roots(|cx| {
            cx.root(JsValue::from_obj(obj));
            if !cx.mop_has(obj, name)? {
                return Ok(false);
            }
            let unscopables = cx.get_prop(obj, Atom::SYM_UNSCOPABLES, JsValue::from_obj(obj))?;
            if unscopables.is_object() {
                cx.root(unscopables);
                let blocked = cx.get_v(unscopables, name)?;
                if cx.vm.truthy(blocked) {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// `GetBindingValue` of a `with` object's environment record: the name
    /// is looked up again, and one that went away since the reference was
    /// resolved reads as `undefined`, or throws in strict code.
    fn with_value(&mut self, obj: ObjId, name: Atom) -> JsResult<JsValue> {
        if self.mop_has(obj, name)? {
            return self.get_prop(obj, name, JsValue::from_obj(obj));
        }
        if self.is_strict() {
            let text = self.vm.atoms.to_rc(name);
            return Err(self.vm.reference_error(&format!("{text} is not defined")));
        }
        Ok(JsValue::UNDEFINED)
    }

    /// A dynamic reference that resolved on a `with` object.
    pub(super) fn with_op(&mut self, op: Op, obj: ObjId, name: Atom) -> JsResult<()> {
        let this = JsValue::from_obj(obj);
        match op {
            Op::DeleteDynamic(_) => {
                let ok = self.mop_delete(obj, name)?;
                self.vm.stack.push(JsValue::from_bool(ok));
            }
            Op::SetDynamic(_) => {
                let v = *self.vm.stack.last().unwrap();
                self.with_roots(|cx| {
                    cx.root(this);
                    cx.put(this, name, v)
                })?;
            }
            _ => {
                let v = self.with_roots(|cx| {
                    cx.root(this);
                    cx.with_value(obj, name)
                })?;
                let vm = &mut *self.vm;
                match op {
                    Op::TypeofDynamic(_) => vm.stack.push(vm.realm.typeof_names[vm.typeof_index(v)]),
                    Op::GetDynamicCall(_) => {
                        vm.stack.push(v);
                        vm.stack.push(this);
                    }
                    _ => vm.stack.push(v),
                }
            }
        }
        Ok(())
    }
}

impl JsContext<'_> {
    /// A dynamic reference resolved once: `ResolveWith` finds the `with`
    /// object or the `eval` variable environment that binds the name
    /// (ECMA-262 §9.1.2.1), and `GetResolved`/`SetResolved` then read and
    /// write through it however the scope changed meanwhile.
    pub(super) fn resolved_op(&mut self, op: Op, var: &crate::bytecode::DynamicVar, base: usize) -> JsResult<()> {
        let name = var.name;
        // Whether the resolved environment `env` is one of the `with` objects.
        let is_with = |vm: &Vm, env: JsValue| {
            var.envs.iter().any(|e| {
                e.is_with && env == if e.desc.is_local { vm.stack[base + e.desc.index as usize] } else { vm.upvalue_value(e.desc.index) }
            })
        };
        match op {
            Op::ResolveWith(_) => {
                let mut found = JsValue::UNDEFINED;
                for env in &var.envs {
                    self.vm.tick()?;
                    let (desc, vm) = (env.desc, &mut *self.vm);
                    let value = if desc.is_local { vm.stack[base + desc.index as usize] } else { vm.upvalue_value(desc.index) };
                    let obj = value.as_obj().expect("dynamic environment");
                    let binds = if env.is_with { self.with_binding(obj, name)? } else { vm.get_own(obj, name).is_some() };
                    if binds {
                        found = value;
                        break;
                    }
                }
                if found.is_undefined()
                    && var.fallback == crate::bytecode::VarFallback::Global
                    && self.is_strict()
                {
                    let g = self.vm.global;
                    if !self.vm.global_lex.contains_key(&name) && !self.mop_has(g, name)? {
                        found = JsValue::HOLE;
                    }
                }
                self.vm.stack.push(found);
            }
            Op::GetResolved(_) => {
                let env = *self.vm.stack.last().expect("resolved environment");
                match env.as_obj() {
                    Some(obj) if is_with(self.vm, env) => {
                        let v = self.with_value(obj, name)?;
                        self.vm.stack.push(v);
                    }
                    Some(obj) => {
                        let v = match self.vm.get_own(obj, name) {
                            Some((SlotValue::Data(v), _)) => v,
                            _ => JsValue::UNDEFINED,
                        };
                        self.vm.stack.push(v);
                    }
                    None => self.dynamic_op(Op::GetDynamic(0), var, base, true)?,
                }
            }
            _ => {
                let len = self.vm.stack.len();
                let (env, v) = (self.vm.stack[len - 2], self.vm.stack[len - 1]);
                if env.is_hole() {
                    self.vm.stack.swap_remove(len - 2);
                    let text = self.vm.atoms.to_rc(name);
                    return Err(self.vm.reference_error(&format!("{text} is not defined")));
                }
                let Some(obj) = env.as_obj() else {
                    self.vm.stack.swap_remove(len - 2);
                    return self.dynamic_op(Op::SetDynamic(0), var, base, true);
                };
                if !is_with(self.vm, env) {
                    // A variable an `eval` declared: a plain data slot.
                    self.vm.define_value(obj, name, v, PropFlags::DEFAULT);
                    self.vm.stack.swap_remove(len - 2);
                    return Ok(());
                }
                // SetMutableBinding of an object environment record: the
                // object stays on the stack, rooted, while the traps run.
                let strict = self.is_strict();
                if !self.mop_has(obj, name)? && strict {
                    let text = self.vm.atoms.to_rc(name);
                    return Err(self.vm.reference_error(&format!("{text} is not defined")));
                }
                if !self.set_prop(obj, name, v, env)? && strict {
                    let text = self.vm.atoms.to_rc(name);
                    return Err(self.vm.type_error(&format!("Cannot assign to read only property '{text}'")));
                }
                self.vm.stack.swap_remove(len - 2);
            }
        }
        Ok(())
    }

    /// Annex B.3.3.2: copies a block function to its script-level `var`,
    /// unless a global lexical binding took the name and no `var` was made.
    pub(super) fn store_annex_b_global(&mut self, name: Atom) -> JsResult<()> {
        let vm = &mut *self.vm;
        let (g, v) = (vm.global, *vm.stack.last().expect("function"));
        if !vm.global_lex.contains_key(&name) && vm.own_flags(g, name).is_some() {
            self.set_prop(g, name, v, JsValue::from_obj(g))?;
        }
        Ok(())
    }
}

impl Vm {
    /// `GlobalDeclarationInstantiation` for the declarations a script or a
    /// sloppy `eval` opens with (ECMA-262 §16.1.7, §19.2.1.3): all of them
    /// are checked before the first binding is made.
    pub(super) fn declare_globals(&mut self, declarations: &[Op]) -> JsResult<()> {
        let global = self.global;
        let extensible = self.heap.obj(global).extensible();
        for &decl in declarations {
            let (name, lexical) = match decl {
                Op::DeclareGlobal(n, _) => (n, true),
                Op::DeclareGlobalVar(n, _) | Op::DeclareEvalGlobalVar(n, _) => (n, false),
                // A name a global lexical took is skipped, not an error.
                _ => continue,
            };
            if self.global_lex.contains_key(&name) || (lexical && self.own_flags(global, name).is_some_and(|f| !f.configurable())) {
                let text = format!("Identifier '{}' has already been declared", self.atoms.to_rc(name));
                return Err(self.throw_error(crate::error::ErrorKind::SyntaxError, &text));
            }
        }
        for &decl in declarations {
            // `CanDeclareGlobalFunction` and `CanDeclareGlobalVar`.
            let (Op::DeclareGlobalVar(name, function) | Op::DeclareEvalGlobalVar(name, function)) = decl else { continue };
            let allowed = match self.get_own(global, name) {
                None => extensible,
                Some((slot, flags)) => {
                    !function
                        || flags.configurable()
                        || (matches!(slot, SlotValue::Data(_)) && flags.writable() && flags.enumerable())
                }
            };
            if !allowed {
                let text = format!("Cannot declare global '{}'", self.atoms.to_rc(name));
                return Err(self.type_error(&text));
            }
        }
        let fixed = PropFlags(PropFlags::WRITABLE | PropFlags::ENUMERABLE);
        for &decl in declarations {
            match decl {
                Op::DeclareGlobal(name, is_const) => {
                    self.global_lex.insert(name, JsValue::HOLE, is_const);
                    self.bump_global_lex_epoch();
                }
                Op::DeclareGlobalVar(name, function) | Op::DeclareEvalGlobalVar(name, function) => {
                    // A function takes over a configurable property; the
                    // function itself is stored when the body starts.
                    let flags = if matches!(decl, Op::DeclareEvalGlobalVar(..)) { PropFlags::DEFAULT } else { fixed };
                    match self.get_own(global, name) {
                        Some((_, old)) if !(function && old.configurable()) => {}
                        _ => drop(self.define_own(global, name, SlotValue::Data(JsValue::UNDEFINED), flags)),
                    }
                }
                Op::DeclareGlobalAnnexB(name) => {
                    if !self.global_lex.contains_key(&name) && extensible && self.get_own(global, name).is_none() {
                        self.define_value(global, name, JsValue::UNDEFINED, fixed);
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }
}
