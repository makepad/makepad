//! Dynamic name references: `with` objects, `eval` variable environments
//! and their fall-back bindings.

use super::ops::TDZ_MESSAGE;
use super::*;
use crate::bytecode::GlobalDecl;

/// What a dynamic reference does with the binding it resolves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DynAccess {
    Get,
    /// Its value and the `this` of a call through it.
    GetCall,
    Typeof,
    Delete,
    Set(JsValue),
}

impl JsContext<'_> {
    /// `resolved` leaves the environments out: `ResolveWith` already found
    /// that none of them binds the name, and the reference stays with the
    /// static binding whatever was declared since. Returns the value read
    /// (`undefined` for a write) and the `this` of a call.
    pub(super) fn dynamic_op(
        &mut self,
        access: DynAccess,
        var: &crate::bytecode::DynamicVar,
        base: usize,
        resolved: bool,
    ) -> JsResult<(JsValue, JsValue)> {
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
                return self.with_op(access, obj, var.name);
            }
        }
        let vm = &mut *self.vm;
        let none = (JsValue::UNDEFINED, JsValue::UNDEFINED);
        if access == DynAccess::Delete {
            let ok = match found {
                Some((obj, _)) => vm.delete_own(obj, var.name),
                None if var.fallback == VarFallback::Global => {
                    !vm.global_lex.contains_key(&var.name) && vm.delete_own(vm.global, var.name)
                }
                None => false,
            };
            return Ok((JsValue::from_bool(ok), JsValue::UNDEFINED));
        }
        let val = if let Some((obj, current)) = found {
            if let DynAccess::Set(v) = access {
                vm.define_value(obj, var.name, v, PropFlags::DEFAULT);
                return Ok(none);
            }
            current
        } else if var.fallback == VarFallback::Global {
            if let DynAccess::Set(v) = access {
                self.set_global(var.name, v)?;
                return Ok(none);
            }
            if access == DynAccess::Typeof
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
            if let DynAccess::Set(v) = access {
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
                    return Ok(none);
                }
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
                return Ok(none);
            }
            current
        };
        let vm = &mut *self.vm;
        let out = if access == DynAccess::Typeof { vm.realm.typeof_names[vm.typeof_index(val)] } else { val };
        Ok((out, JsValue::UNDEFINED))
    }

    /// HasBinding of an object environment record with `withEnvironment`
    /// set: the name is present and `@@unscopables` does not block it.
    pub(super) fn with_binding(&mut self, obj: ObjId, name: Atom) -> JsResult<bool> {
        self.with_temp_roots(|cx| {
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
    pub(super) fn with_op(&mut self, access: DynAccess, obj: ObjId, name: Atom) -> JsResult<(JsValue, JsValue)> {
        let this = JsValue::from_obj(obj);
        match access {
            DynAccess::Delete => {
                let ok = self.mop_delete(obj, name)?;
                Ok((JsValue::from_bool(ok), JsValue::UNDEFINED))
            }
            DynAccess::Set(v) => {
                self.with_temp_roots(|cx| {
                    cx.root(this);
                    cx.root(v);
                    cx.put(this, name, v)
                })?;
                Ok((JsValue::UNDEFINED, JsValue::UNDEFINED))
            }
            _ => {
                let v = self.with_temp_roots(|cx| {
                    cx.root(this);
                    cx.with_value(obj, name)
                })?;
                let vm = &mut *self.vm;
                Ok(match access {
                    DynAccess::Typeof => (vm.realm.typeof_names[vm.typeof_index(v)], JsValue::UNDEFINED),
                    DynAccess::GetCall => (v, this),
                    _ => (v, JsValue::UNDEFINED),
                })
            }
        }
    }
}

impl JsContext<'_> {
    /// `ResolveWith`: the `with` object or the `eval` variable environment
    /// that binds the name (ECMA-262 §9.1.2.1), `undefined` for the static
    /// binding, or a hole for an unresolvable strict reference.
    /// `GetResolved`/`SetResolved` then read and write through it however
    /// the scope changed meanwhile.
    pub(super) fn resolve_with(&mut self, var: &crate::bytecode::DynamicVar, base: usize) -> JsResult<JsValue> {
        let name = var.name;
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
        if found.is_undefined() && var.fallback == crate::bytecode::VarFallback::Global && self.is_strict() {
            let g = self.vm.global;
            if !self.vm.global_lex.contains_key(&name) && !self.mop_has(g, name)? {
                found = JsValue::HOLE;
            }
        }
        Ok(found)
    }

    /// Whether the resolved environment `env` is one of the `with` objects.
    fn is_with_env(&self, var: &crate::bytecode::DynamicVar, base: usize, env: JsValue) -> bool {
        let vm = &*self.vm;
        var.envs.iter().any(|e| {
            e.is_with && env == if e.desc.is_local { vm.stack[base + e.desc.index as usize] } else { vm.upvalue_value(e.desc.index) }
        })
    }

    /// Reads the name through the environment `ResolveWith` found.
    pub(super) fn get_resolved(&mut self, var: &crate::bytecode::DynamicVar, base: usize, env: JsValue) -> JsResult<JsValue> {
        match env.as_obj() {
            Some(obj) if self.is_with_env(var, base, env) => self.with_value(obj, var.name),
            Some(obj) => Ok(match self.vm.get_own(obj, var.name) {
                Some((SlotValue::Data(v), _)) => v,
                _ => JsValue::UNDEFINED,
            }),
            None => Ok(self.dynamic_op(DynAccess::Get, var, base, true)?.0),
        }
    }

    /// Writes `v` to the name through the environment `ResolveWith` found.
    /// Both stay in their registers, rooted, while the traps run.
    pub(super) fn set_resolved(&mut self, var: &crate::bytecode::DynamicVar, base: usize, env: JsValue, v: JsValue) -> JsResult<()> {
        let name = var.name;
        if env.is_hole() {
            let text = self.vm.atoms.to_rc(name);
            return Err(self.vm.reference_error(&format!("{text} is not defined")));
        }
        let Some(obj) = env.as_obj() else {
            return self.dynamic_op(DynAccess::Set(v), var, base, true).map(drop);
        };
        if !self.is_with_env(var, base, env) {
            // A variable an `eval` declared: a plain data slot.
            self.vm.define_value(obj, name, v, PropFlags::DEFAULT);
            return Ok(());
        }
        // SetMutableBinding of an object environment record.
        let strict = self.is_strict();
        if !self.mop_has(obj, name)? && strict {
            let text = self.vm.atoms.to_rc(name);
            return Err(self.vm.reference_error(&format!("{text} is not defined")));
        }
        if !self.set_prop(obj, name, v, env)? && strict {
            let text = self.vm.atoms.to_rc(name);
            return Err(self.vm.type_error(&format!("Cannot assign to read only property '{text}'")));
        }
        Ok(())
    }

    /// Annex B.3.3.2: copies a block function to its script-level `var`,
    /// unless a global lexical binding took the name and no `var` was made.
    pub(super) fn store_annex_b_global(&mut self, name: Atom, v: JsValue) -> JsResult<()> {
        let vm = &mut *self.vm;
        let g = vm.global;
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
    pub(super) fn declare_globals(&mut self, declarations: &[GlobalDecl]) -> JsResult<()> {
        let global = self.global;
        let extensible = self.heap.obj(global).extensible();
        for &decl in declarations {
            let (name, lexical) = match decl {
                GlobalDecl::Lexical { name, .. } => (name, true),
                GlobalDecl::Var { name, .. } | GlobalDecl::EvalVar { name, .. } => (name, false),
                // A name a global lexical took is skipped, not an error.
                GlobalDecl::AnnexB { .. } => continue,
            };
            if self.global_lex.contains_key(&name) || (lexical && self.own_flags(global, name).is_some_and(|f| !f.configurable())) {
                let text = format!("Identifier '{}' has already been declared", self.atoms.to_rc(name));
                return Err(self.throw_error(crate::error::ErrorKind::SyntaxError, &text));
            }
        }
        for &decl in declarations {
            // `CanDeclareGlobalFunction` and `CanDeclareGlobalVar`.
            let (GlobalDecl::Var { name, function } | GlobalDecl::EvalVar { name, function }) = decl else { continue };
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
                GlobalDecl::Lexical { name, is_const } => {
                    self.global_lex.insert(name, JsValue::HOLE, is_const);
                    self.bump_global_lex_epoch();
                }
                GlobalDecl::Var { name, function } | GlobalDecl::EvalVar { name, function } => {
                    // A function takes over a configurable property; the
                    // function itself is stored when the body starts.
                    let flags = if matches!(decl, GlobalDecl::EvalVar { .. }) { PropFlags::DEFAULT } else { fixed };
                    match self.get_own(global, name) {
                        Some((_, old)) if !(function && old.configurable()) => {}
                        _ => drop(self.define_own(global, name, SlotValue::Data(JsValue::UNDEFINED), flags)),
                    }
                }
                GlobalDecl::AnnexB { name } => {
                    if !self.global_lex.contains_key(&name) && extensible && self.get_own(global, name).is_none() {
                        self.define_value(global, name, JsValue::UNDEFINED, fixed);
                    }
                }
            }
        }
        Ok(())
    }
}
