//! Scope and closure resolution: where each name lives.
//!
//! Every function has a stack of block scopes holding its locals (stack
//! slots). A name not found in the running function is searched in the
//! enclosing ones and becomes an upvalue; a name found nowhere is a global.
//! Hoisting is prepared by the parser (`var` names) and by `lexical_decls`
//! (block-level `let`/`const`/`class`/`function`).

use crate::ast::{Ast, ForInHead, ForInit, FuncNodeId, Stmt, StmtId, VarKind};
use crate::atom::Atom;
use crate::bytecode::UpvalueDesc;
use crate::fast_hash::FastHashMap;

pub use crate::bytecode::BindingKind;
use crate::bytecode::{DirectEvalSite, DynamicEnv, DynamicVar, EvalBinding, VarFallback};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug)]
pub struct Local {
    pub name: Atom,
    pub slot: u16,
    pub kind: BindingKind,
    pub captured: bool,
    /// Its initialiser has been emitted, so later code in the same function
    /// needs no dead-zone check.
    pub initialized: bool,
}

pub struct Scope {
    pub locals: Vec<Local>,
    pub first_slot: u16,
    /// The slot of the object environment this scope adds to dynamic name
    /// lookups, and whether it is a `with` object (else an eval variable
    /// environment).
    pub dynamic_env: Option<(u16, bool)>,
    /// Slot numbers can differ from indices in `locals` (reserved parameters).
    dynamic_env_local: u32,
    /// A catch clause with a plain identifier parameter: a `var` of the same
    /// name in the clause is allowed (Annex B.3.5).
    pub is_simple_catch: bool,
    /// A `switch` body: a case may run without the declarations of the cases
    /// before it, so its locals are always checked.
    pub is_switch: bool,
    /// Skipped by name lookup while a `finally` block is compiled inline at a
    /// jump out of a deeper scope.
    pub hidden: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpvalueKey { Name(Atom), ScopeEvalEnv(usize, usize), SeededEvalEnv(usize) }

struct UpvalueRef {
    key: UpvalueKey,
    kind: BindingKind,
    desc: UpvalueDesc,
    is_simple_catch: bool,
}

#[derive(Default)]
struct FuncScope {
    scopes: Vec<Scope>,
    seeded_env_depths: Vec<u16>,
    seeded_eval_envs: usize,
    seeded_is_with: Vec<bool>,
    next_slot: u16,
    max_slot: u16,
    upvalues: Vec<UpvalueRef>,
    /// Large capture lists need an index both while seeding and on use.
    by_name: FastHashMap<Atom, u16>,
    /// Names nested functions capture (`compiler::emit::shared_names`).
    shared: crate::compiler::SharedNames,
    /// Per slot: the name declared there last is one other code can write.
    slot_shared: Vec<bool>,
    /// Slots a named binding has used, one bit each.
    named: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManyUpvalues;

impl FuncScope {
    const LINEAR: usize = 16;

    fn mark_named(&mut self, slot: u16) {
        let (word, bit) = (slot as usize / 64, slot % 64);
        if self.named.len() <= word {
            self.named.resize(word + 1, 0);
        }
        self.named[word] |= 1 << bit;
    }

    /// A named binding has used `slot` (temporaries never are reachable by name).
    fn named_slot(&self, slot: u16) -> bool {
        self.named.get(slot as usize / 64).is_some_and(|w| w >> (slot % 64) & 1 != 0)
    }

    fn upvalue_index(&self, name: Atom) -> Option<usize> {
        if self.upvalues.len() <= Self::LINEAR {
            self.upvalues.iter().position(|u| u.key == UpvalueKey::Name(name))
        } else {
            self.by_name.get(&name).copied().map(usize::from)
        }
    }

    fn push_upvalue(&mut self, upvalue: UpvalueRef) -> Result<u16, TooManyUpvalues> {
        let index = self.upvalues.len();
        if index >= u16::MAX as usize { return Err(TooManyUpvalues); }
        if index == Self::LINEAR {
            for (i, u) in self.upvalues.iter().enumerate() {
                if let UpvalueKey::Name(name) = u.key {
                    self.by_name.entry(name).or_insert(i as u16);
                }
            }
        }
        if index >= Self::LINEAR {
            if let UpvalueKey::Name(name) = upvalue.key {
                self.by_name.entry(name).or_insert(index as u16);
            }
        }
        self.upvalues.push(upvalue);
        Ok(index as u16)
    }
}

#[derive(Clone, Copy)]
struct Binding {
    func: u32,
    scope: u32,
    local: u32,
    /// Previous live declaration of the same name, or `u32::MAX`.
    shadowed: u32,
}

#[cfg(test)]
thread_local! {
    pub(crate) static SCOPE_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    Dynamic(DynamicVar),
    Local { slot: u16, kind: BindingKind, check_tdz: bool },
    Upvalue { index: u16, kind: BindingKind },
    Global,
}

#[derive(Default)]
pub struct ScopeChain {
    funcs: Vec<FuncScope>,
    /// Named locals in declaration order. Both scopes and functions pop LIFO.
    bindings: Vec<Binding>,
    head: FastHashMap<Atom, u32>,
    eval_env_count: usize,
    /// The seeded env (of a direct eval's code) that is the caller's own
    /// eval variable environment.
    root_own_eval_env: Option<u16>,
}

impl ScopeChain {
    /// All declarations of one name, innermost first, including hidden scopes.
    fn bindings_for(&self, name: Atom) -> impl Iterator<Item = Binding> + '_ {
        #[cfg(test)]
        SCOPE_PROBES.with(|p| p.set(p.get() + 1));
        let mut next = self.head.get(&name).copied().unwrap_or(u32::MAX);
        std::iter::from_fn(move || {
            if next == u32::MAX { return None; }
            #[cfg(test)]
            SCOPE_PROBES.with(|p| p.set(p.get() + 1));
            let b = self.bindings[next as usize];
            next = b.shadowed;
            Some(b)
        })
    }

    fn find_in(&self, fi: usize, name: Atom) -> Option<Binding> {
        self.bindings_for(name)
            .take_while(|b| b.func as usize >= fi)
            .find(|b| b.func as usize == fi && !self.funcs[fi].scopes[b.scope as usize].hidden)
    }

    fn top(&mut self) -> &mut FuncScope {
        self.funcs.last_mut().expect("function scope")
    }

    pub fn push_func(&mut self) {
        self.funcs.push(FuncScope::default());
    }

    /// Leaves a function: its local slot count and upvalue descriptors.
    pub fn pop_func(&mut self) -> (u16, Vec<UpvalueDesc>) {
        while self.scope_depth() != 0 { self.pop_scope(); }
        let f = self.funcs.pop().expect("function scope");
        self.eval_env_count -= f.seeded_eval_envs;
        (f.max_slot, f.upvalues.into_iter().map(|u| u.desc).collect())
    }

    pub fn push_scope(&mut self, is_switch: bool) {
        let f = self.top();
        let first_slot = f.next_slot;
        f.scopes.push(Scope {
            locals: Vec::new(),
            dynamic_env: None,
            dynamic_env_local: 0,
            is_simple_catch: false,
            first_slot,
            is_switch,
            hidden: false,
        });
    }

    pub fn push_catch_scope(&mut self, is_simple_catch: bool) {
        self.push_scope(false);
        self.top().scopes.last_mut().expect("scope").is_simple_catch = is_simple_catch;
    }

    /// Leaves a block scope and frees its slots.
    pub fn pop_scope(&mut self) -> Scope {
        let f = self.top();
        let scope = f.scopes.pop().expect("block scope");
        f.next_slot = scope.first_slot;
        for l in scope.locals.iter().rev() {
            if l.kind == BindingKind::Temp { continue; }
            let b = self.bindings.pop().expect("named local");
            if b.shadowed == u32::MAX {
                self.head.remove(&l.name);
            } else {
                self.head.insert(l.name, b.shadowed);
            }
        }
        self.eval_env_count -= usize::from(scope.dynamic_env.is_some());
        scope
    }

    /// Whether a closure captured a binding of the innermost scope.
    pub fn scope_captured(&self) -> bool {
        self.funcs.last().and_then(|f| f.scopes.last()).is_some_and(|s| s.locals.iter().any(|l| l.captured))
    }

    pub fn scope_depth(&self) -> usize {
        self.funcs.last().map_or(0, |f| f.scopes.len())
    }

    /// The first slot of the scope at `depth`, if the function is that deep.
    pub fn first_slot_at(&self, depth: usize) -> Option<u16> {
        self.funcs.last().and_then(|f| f.scopes.get(depth)).map(|s| s.first_slot)
    }

    pub fn next_slot(&self) -> u16 {
        self.funcs.last().map_or(0, |f| f.next_slot)
    }

    /// The local `name` of the innermost scope, if that scope declares it.
    pub fn declared_here(&self, name: Atom) -> Option<Local> {
        let fi = self.funcs.len().checked_sub(1)?;
        let si = self.funcs[fi].scopes.len().checked_sub(1)?;
        // Declaration checks use the first parameter of a repeated name.
        let b = self.bindings_for(name)
            .take_while(|b| b.func as usize == fi && b.scope as usize == si)
            .last()?;
        Some(self.funcs[fi].scopes[si].locals[b.local as usize])
    }

    /// Declares a local in the innermost scope. `None` when the function has
    /// run out of slots.
    pub fn declare(&mut self, name: Atom, kind: BindingKind) -> Option<u16> {
        let f = self.top();
        let slot = f.next_slot;
        f.next_slot = slot.checked_add(1)?;
        f.max_slot = f.max_slot.max(f.next_slot);
        self.declare_at(name, kind, slot);
        Some(slot)
    }

    /// Declares `name` at a slot already reserved below the scope's own
    /// (a parameter kept at its argument slot under a function-name scope).
    pub fn declare_at(&mut self, name: Atom, kind: BindingKind, slot: u16) {
        let initialized = !kind.is_lexical();
        let func = self.funcs.len() - 1;
        let scope = self.funcs[func].scopes.len() - 1;
        let locals = &mut self.funcs[func].scopes[scope].locals;
        if kind != BindingKind::Temp {
            let shadowed = self.head.insert(name, self.bindings.len() as u32).unwrap_or(u32::MAX);
            self.bindings.push(Binding { func: func as u32, scope: scope as u32, local: locals.len() as u32, shadowed });
        }
        locals.push(Local { name, slot, kind, captured: false, initialized });
        let f = &mut self.funcs[func];
        let shared = kind != BindingKind::Temp && f.shared.contains(name);
        if f.slot_shared.len() <= slot as usize {
            f.slot_shared.resize(slot as usize + 1, false);
        }
        f.slot_shared[slot as usize] = shared;
        if kind != BindingKind::Temp {
            f.mark_named(slot);
        }
    }

    /// The names the running function's nested functions capture; set
    /// before its first declaration.
    pub(crate) fn set_shared_names(&mut self, shared: crate::compiler::SharedNames) {
        self.top().shared = shared;
    }

    /// A nested function, a direct `eval` or `with` may write the local in
    /// `slot` (`dynamic`: the function has `with` or a direct `eval`).
    pub fn slot_shared(&self, slot: u16, dynamic: bool) -> bool {
        let Some(f) = self.funcs.last() else { return false };
        f.slot_shared.get(slot as usize).copied().unwrap_or(false) || (dynamic && f.named_slot(slot))
    }

    /// Every value the running function gives its local `name` is a
    /// primitive whose conversions run no code.
    pub(crate) fn primitive_name(&self, name: Atom) -> bool {
        self.funcs.last().is_some_and(|f| f.shared.primitive(name))
    }

    /// Keeps slots `0..count` out of later allocations.
    pub fn reserve_slots(&mut self, count: u16) {
        let f = self.top();
        f.next_slot = f.next_slot.max(count);
        f.max_slot = f.max_slot.max(f.next_slot);
    }

    /// A `var` of `name` would hoist across a lexical binding of the same
    /// name: a `let`/`const`/`class`, a destructured catch parameter, or a
    /// block-level function, in a scope from the body scope (number
    /// `body_scope_depth`) inwards.
    pub fn check_var_collision(&self, name: Atom, body_scope_depth: usize) -> bool {
        let Some(fi) = self.funcs.len().checked_sub(1) else { return false };
        let body = body_scope_depth.saturating_sub(1);
        self.bindings_for(name)
            .take_while(|b| b.func as usize == fi && b.scope as usize >= body)
            .any(|b| {
                let si = b.scope as usize;
                let scope = &self.funcs[fi].scopes[si];
                let kind = scope.locals[b.local as usize].kind;
                !scope.hidden && ((kind.is_lexical() && !scope.is_simple_catch) || (si > body && kind == BindingKind::Function))
            })
    }

    pub fn has_with_env(&self, var: &DynamicVar) -> bool {
        var.envs.iter().any(|e| e.is_with)
    }

    pub fn alloc_temp(&mut self) -> Option<u16> {
        self.declare(Atom::EMPTY, BindingKind::Temp)
    }

    /// Frees the most recent temporary of the innermost scope.
    pub fn free_temp(&mut self, slot: u16) {
        let f = self.top();
        let scope = f.scopes.last_mut().expect("block scope");
        if scope.locals.last().is_some_and(|l| l.slot == slot && l.kind == BindingKind::Temp) && f.next_slot == slot + 1 {
            scope.locals.pop();
            f.next_slot = slot;
        }
    }

    /// Records that the initialiser of `name` has run.
    pub fn mark_initialized(&mut self, name: Atom) {
        let Some(b) = self.bindings_for(name).next() else { return };
        if b.func as usize == self.funcs.len() - 1 {
            let scope = &mut self.funcs[b.func as usize].scopes[b.scope as usize];
            if !scope.is_switch { scope.locals[b.local as usize].initialized = true; }
        }
    }

    /// Hides (or shows again) the scopes deeper than `depth`; returns the
    /// indices it changed, to undo with `set_hidden(.., false)`.
    pub fn hide_from(&mut self, depth: usize) -> Vec<usize> {
        let f = self.top();
        let mut changed = Vec::new();
        for (i, s) in f.scopes.iter_mut().enumerate().skip(depth) {
            if !s.hidden {
                s.hidden = true;
                changed.push(i);
            }
        }
        changed
    }

    pub fn unhide(&mut self, indices: &[usize]) {
        let f = self.top();
        for &i in indices {
            if let Some(s) = f.scopes.get_mut(i) {
                s.hidden = false;
            }
        }
    }

    pub fn resolve(&mut self, name: Atom) -> Result<Resolved, TooManyUpvalues> {
        let top = self.funcs.len() - 1;
        let static_ref = self.resolve_static(name)?;
        if self.eval_env_count == 0 { return Ok(static_ref); }
        self.resolve_envs(name, top, static_ref)
    }

    pub fn resolve_static(&mut self, name: Atom) -> Result<Resolved, TooManyUpvalues> {
        let top = self.funcs.len() - 1;
        if let Some(b) = self.find_in(top, name) {
            let l = self.funcs[top].scopes[b.scope as usize].locals[b.local as usize];
            Ok(Resolved::Local { slot: l.slot, kind: l.kind, check_tdz: l.kind.is_lexical() && !l.initialized })
        } else {
            Ok(match self.resolve_upvalue(top, name)? {
                Some((index, kind)) => Resolved::Upvalue { index, kind },
                None => Resolved::Global,
            })
        }
    }

    fn resolve_envs(&mut self, name: Atom, top: usize, static_ref: Resolved) -> Result<Resolved, TooManyUpvalues> {
        let mut envs = Vec::new();
        let mut found = false;
        'outer: for fi in (0..=top).rev() {
            for si in (0..self.funcs[fi].scopes.len()).rev() {
                let scope = &self.funcs[fi].scopes[si];
                if scope.hidden { continue; }
                let binding = scope.locals.iter().rev().find(|l| l.kind != BindingKind::Temp && l.name == name);
                found = binding.is_some();
                if binding.is_some_and(|l| l.kind != BindingKind::FuncName) { break 'outer; }
                if let Some(env) = self.scope_env(fi, si, top, fi < top)? { envs.push(env); }
                if found { break 'outer; }
            }
        }
        if !found {
            let root = &self.funcs[0];
            let end = root.upvalue_index(name)
                .map_or(root.seeded_eval_envs, |i| root.seeded_env_depths[i] as usize);
            for k in 0..end {
                let is_with = self.funcs[0].seeded_is_with[k];
                envs.push(DynamicEnv { desc: self.seed_env(k, top)?, is_with });
            }
        }
        if envs.is_empty() { return Ok(static_ref); }
        let fallback = match static_ref {
            Resolved::Local { slot, kind, .. } => VarFallback::Local { slot, kind },
            Resolved::Upvalue { index, kind } => VarFallback::Upvalue { index, kind },
            Resolved::Global => VarFallback::Global,
            Resolved::Dynamic(_) => unreachable!(),
        };
        Ok(Resolved::Dynamic(DynamicVar { name, envs, fallback }))
    }

    /// Makes the innermost scope add the object in local `slot` to dynamic
    /// name lookups: an eval variable environment, or a `with` object.
    pub fn set_dynamic_env(&mut self, slot: u16, is_with: bool) {
        let scope = self.top().scopes.last_mut().expect("scope");
        scope.dynamic_env_local = scope.locals.iter().rposition(|l| l.slot == slot).expect("environment slot") as u32;
        scope.dynamic_env = Some((slot, is_with));
        self.eval_env_count += 1;
    }

    pub fn seed_module(&mut self, bindings: &[(Atom, BindingKind)]) -> Result<(), TooManyUpvalues> {
        let root = self.top();
        root.seeded_eval_envs = 0;
        root.seeded_is_with.clear();
        for (i, &(name, kind)) in bindings.iter().enumerate() {
            root.push_upvalue(UpvalueRef { key: UpvalueKey::Name(name), kind,
                desc: UpvalueDesc { is_local: false, index: i as u16 }, is_simple_catch: false })?;
            root.seeded_env_depths.push(0);
        }
        Ok(())
    }

    /// Seeds a deferred compile's root (`lazy.rs`) with the upvalues its
    /// enclosing compile resolved, at the same indices.
    pub fn seed_upvalues(&mut self, names: &[(Atom, BindingKind)], descs: &[UpvalueDesc]) -> Result<(), TooManyUpvalues> {
        let root = self.top();
        for (&(name, kind), &desc) in names.iter().zip(descs) {
            root.push_upvalue(UpvalueRef { key: UpvalueKey::Name(name), kind, desc, is_simple_catch: false })?;
            root.seeded_env_depths.push(0);
        }
        Ok(())
    }

    pub(crate) fn upvalue_count(&self) -> usize {
        self.funcs.last().map_or(0, |f| f.upvalues.len())
    }

    /// Resolves `name` as a free name of the innermost function, the way a
    /// reference to it in the function's own code first does.
    pub fn replay_capture(&mut self, name: Atom) -> Result<Option<(u16, BindingKind)>, TooManyUpvalues> {
        let Some(top) = self.funcs.len().checked_sub(1) else { return Ok(None) };
        self.resolve_upvalue(top, name)
    }

    /// Some scope in scope binds names dynamically (`with`, eval).
    pub fn has_dynamic_envs(&self) -> bool {
        self.eval_env_count != 0
    }

    pub fn seed_object_scopes(&mut self, count: usize) -> Result<(), TooManyUpvalues> {
        self.seed_environments((0..count).map(|k| DynamicEnv {
            desc: UpvalueDesc { is_local: false, index: k as u16 }, is_with: true,
        }))
    }

    fn seed_environments(&mut self, envs: impl ExactSizeIterator<Item = DynamicEnv>) -> Result<(), TooManyUpvalues> {
        self.eval_env_count += envs.len();
        let root = self.top();
        root.seeded_eval_envs = envs.len();
        for (k, env) in envs.enumerate() {
            root.push_upvalue(UpvalueRef { key: UpvalueKey::SeededEvalEnv(k), kind: BindingKind::Temp, desc: env.desc, is_simple_catch: false })?;
            root.seeded_env_depths.push(0);
            root.seeded_is_with.push(env.is_with);
        }
        Ok(())
    }

    pub fn seed_eval(&mut self, site: &DirectEvalSite) -> Result<(), TooManyUpvalues> {
        self.root_own_eval_env = site.own_eval_env_index;
        self.seed_environments(site.envs.iter().cloned())?;
        let root = self.top();
        for b in &site.bindings {
            root.push_upvalue(UpvalueRef { key: UpvalueKey::Name(b.name), kind: b.kind,
                desc: UpvalueDesc { is_local: b.is_local, index: b.index }, is_simple_catch: b.is_simple_catch })?;
            root.seeded_env_depths.push(b.env_depth);
        }
        Ok(())
    }

    fn thread_env(&mut self, key: UpvalueKey, owner: usize, top: usize, mut desc: UpvalueDesc) -> Result<UpvalueDesc, TooManyUpvalues> {
        for fi in owner + 1..=top {
            let f = &mut self.funcs[fi];
            let index = match f.upvalues.iter().position(|u| u.key == key) {
                Some(i) => i as u16,
                None => f.push_upvalue(UpvalueRef { key, kind: BindingKind::Temp, desc, is_simple_catch: false })?,
            };
            desc = UpvalueDesc { is_local: false, index };
        }
        Ok(desc)
    }

    fn mark_captured(&mut self, owner: usize, si: usize, li: usize) -> Local {
        let l = &mut self.funcs[owner].scopes[si].locals[li];
        l.captured = true;
        *l
    }

    fn scope_env(&mut self, owner: usize, si: usize, top: usize, capture: bool) -> Result<Option<DynamicEnv>, TooManyUpvalues> {
        let scope = &self.funcs[owner].scopes[si];
        let Some((index, is_with)) = scope.dynamic_env else { return Ok(None) };
        if capture { self.mark_captured(owner, si, scope.dynamic_env_local as usize); }
        let desc = self.thread_env(UpvalueKey::ScopeEvalEnv(owner, si), owner, top, UpvalueDesc { is_local: true, index })?;
        Ok(Some(DynamicEnv { desc, is_with }))
    }

    fn seed_env(&mut self, k: usize, top: usize) -> Result<UpvalueDesc, TooManyUpvalues> {
        self.thread_env(UpvalueKey::SeededEvalEnv(k), 0, top, UpvalueDesc { is_local: false, index: k as u16 })
    }

    pub fn snapshot_eval_bindings(&mut self, in_function: bool, allow_super_call: bool) -> Result<DirectEvalSite, TooManyUpvalues> {
        let top = self.funcs.len() - 1;
        let mut envs = Vec::new();
        let mut bindings = Vec::new();
        let mut seen = HashSet::new();
        let mut own_eval_env_index = None;
        for fi in (0..=top).rev() {
            for si in (0..self.funcs[fi].scopes.len()).rev() {
                if self.funcs[fi].scopes[si].hidden { continue; }
                for named_function in [false, true] {
                    if named_function {
                        if let Some(env) = self.scope_env(fi, si, top, true)? {
                            if fi == top && !env.is_with && own_eval_env_index.is_none() {
                                own_eval_env_index = Some(envs.len() as u16);
                            }
                            envs.push(env);
                        }
                    }
                    for li in (0..self.funcs[fi].scopes[si].locals.len()).rev() {
                        let l = self.funcs[fi].scopes[si].locals[li];
                        if l.name == Atom::ACTIVE_CTOR && !allow_super_call { continue; }
                        if l.kind == BindingKind::Temp || (l.kind == BindingKind::FuncName) != named_function || !seen.insert(l.name) { continue; }
                        let is_simple_catch = fi == top
                            && self.funcs[fi].scopes[si].is_simple_catch
                            && !self.funcs[fi].scopes[..si].iter().any(|s| {
                                !s.hidden && !s.is_simple_catch && s.locals.iter().any(|x| x.name == l.name && x.kind.is_lexical())
                            });
                        let index = if fi == top {
                            self.mark_captured(fi, si, li).slot
                        } else { self.resolve_upvalue(top, l.name)?.expect("visible binding").0 };
                        bindings.push(EvalBinding { name: l.name, kind: l.kind, is_local: fi == top, index, env_depth: envs.len() as u16, is_simple_catch });
                    }
                }
            }
        }
        if envs.len() + self.funcs[0].seeded_eval_envs > u16::MAX as usize { return Err(TooManyUpvalues); }
        let inner_depth = envs.len() as u16;
        if top == 0 && own_eval_env_index.is_none() {
            own_eval_env_index = self.root_own_eval_env.map(|k| inner_depth + k);
        }
        for k in 0..self.funcs[0].seeded_eval_envs {
            let is_with = self.funcs[0].seeded_is_with[k];
            envs.push(DynamicEnv { desc: self.seed_env(k, top)?, is_with });
        }
        for i in 0..self.funcs[0].seeded_env_depths.len() {
            let UpvalueKey::Name(name) = self.funcs[0].upvalues[i].key else { continue };
            if name == Atom::ACTIVE_CTOR && !allow_super_call { continue; }
            if seen.insert(name) {
                let is_simple_catch = top == 0 && self.funcs[0].upvalues[i].is_simple_catch;
                let (index, kind) = self.resolve_upvalue(top, name)?.expect("seeded binding");
                bindings.push(EvalBinding { name, kind, index, is_local: false, env_depth: inner_depth + self.funcs[0].seeded_env_depths[i], is_simple_catch });
            }
        }
        Ok(DirectEvalSite { module_id: None, class_initializer: false, envs, bindings, in_function, allow_super_call,
            has_own_eval_env: own_eval_env_index.is_some(), own_eval_env_index })
    }

    /// Finds `name` in the functions enclosing `fi`, threading an upvalue
    /// through every function in between.
    fn resolve_upvalue(&mut self, fi: usize, name: Atom) -> Result<Option<(u16, BindingKind)>, TooManyUpvalues> {
        if let Some(i) = self.funcs[fi].upvalue_index(name) {
            return Ok(Some((i as u16, self.funcs[fi].upvalues[i].kind)));
        }
        if fi == 0 { return Ok(None); }
        let (desc, kind) = match self.find_in(fi - 1, name) {
            Some(b) => {
                let l = self.mark_captured(fi - 1, b.scope as usize, b.local as usize);
                (UpvalueDesc { is_local: true, index: l.slot }, l.kind)
            }
            None => {
                let Some((index, kind)) = self.resolve_upvalue(fi - 1, name)? else { return Ok(None) };
                (UpvalueDesc { is_local: false, index }, kind)
            }
        };
        let index = self.funcs[fi].push_upvalue(UpvalueRef { key: UpvalueKey::Name(name), kind, desc, is_simple_catch: false })?;
        Ok(Some((index, kind)))
    }
}

/// The names a statement list declares in its own block scope: `let`,
/// `const`, `class` and function declarations, in source order.
pub fn lexical_decls(ast: &Ast, stmts: &[StmtId]) -> Vec<(Atom, BindingKind)> {
    let mut out = Vec::new();
    let mut names = Vec::new();
    for &s in stmts {
        match ast.stmt(s) {
            Stmt::VarDecl(k, decls) if *k != VarKind::Var => {
                let kind = if *k == VarKind::Let {BindingKind::Let} else {BindingKind::Const};
                for (p, _) in decls {
                    out.extend(p.bound_names(&mut names).iter().map(|&name| (name, kind)));
                }
            }
            Stmt::ClassDecl(c) => out.extend(ast.class(*c).name.map(|n| (n, BindingKind::Let))),
            Stmt::FuncDecl(_) | Stmt::Labeled(..) => {
                if let Some(f) = declared_function(ast, s) {
                    out.extend(ast.func(f).name.map(|n| (n, BindingKind::Function)));
                }
            }
            _ => {}
        }
    }
    out
}

/// The function a statement declares: `function f() {}`, also behind labels
/// (`l: function f() {}`, Annex B.3.2).
pub fn declared_function(ast: &Ast, s: StmtId) -> Option<FuncNodeId> {
    declared_function_stmt(ast, s).map(|(_, f)| f)
}

fn declared_function_stmt(ast: &Ast, mut s: StmtId) -> Option<(StmtId, FuncNodeId)> {
    loop {
        match ast.stmt(s) {
            Stmt::Labeled(_, body) => s = *body,
            Stmt::FuncDecl(f) => return Some((s, *f)),
            _ => return None,
        }
    }
}

/// Annex B.3.3: the plain function declarations nested in blocks of `stmts`
/// (a function or script body) that also get a function-scoped `var`. One
/// qualifies when a `var` of its name would hoist without an early error:
/// no enclosing block, loop head or destructured catch parameter declares
/// the name lexically, and `enclosing` (the body's own `let`/`const`/`class`
/// names) does not hold it.
pub(crate) fn collect_annex_b_functions(ast: &Ast, stmts: &[StmtId], enclosing: &mut Vec<Atom>, nested: bool, out: &mut Vec<(StmtId, Atom)>) {
    let mark = enclosing.len();
    if nested {
        // This block's own `let`/`const`/`class` names shadow its functions;
        // its functions shadow those of deeper blocks.
        let decls = lexical_decls(ast, stmts);
        enclosing.extend(decls.iter().filter_map(|&(n, k)| (k != BindingKind::Function).then_some(n)));
        for &s in stmts {
            if let Some((fn_stmt, f)) = declared_function_stmt(ast, s) {
                let node = ast.func(f);
                if let Some(name) = node.name.filter(|n| !node.is_async && !node.is_generator && !enclosing.contains(n)) {
                    out.push((fn_stmt, name));
                }
            }
        }
        enclosing.extend(decls.into_iter().filter_map(|(n, k)| (k == BindingKind::Function).then_some(n)));
    }
    for &s in stmts {
        collect_annex_b_stmt(ast, s, enclosing, out);
    }
    enclosing.truncate(mark);
}

fn collect_annex_b_stmt(ast: &Ast, mut s: StmtId, enclosing: &mut Vec<Atom>, out: &mut Vec<(StmtId, Atom)>) {
    while let Stmt::If(_, then, other) = *ast.stmt(s) {
        collect_annex_b_stmt(ast, then, enclosing, out);
        let Some(next) = other else { return };
        s = next;
    }
    let mark = enclosing.len();
    match ast.stmt(s) {
        Stmt::Block(list) => collect_annex_b_functions(ast, list, enclosing, true, out),
        Stmt::While(_, body) | Stmt::DoWhile(body, _) | Stmt::Labeled(_, body) | Stmt::With(_, body) => {
            collect_annex_b_stmt(ast, *body, enclosing, out)
        }
        Stmt::For { init, body, .. } => {
            if let Some(ForInit::Decl(d)) = init {
                match ast.stmt(*d) {
                    Stmt::VarDecl(kind, decls) if *kind != VarKind::Var => decls.iter().for_each(|(p, _)| p.names(enclosing)),
                    _ => {}
                }
            }
            collect_annex_b_stmt(ast, *body, enclosing, out);
        }
        Stmt::ForIn { head, body, .. } | Stmt::ForOf { head, body, .. } => {
            if let ForInHead::Decl(kind, pattern) = head {
                if *kind != VarKind::Var {
                    pattern.names(enclosing);
                }
            }
            collect_annex_b_stmt(ast, *body, enclosing, out);
        }
        Stmt::Try { block, param, handler, finalizer } => {
            collect_annex_b_stmt(ast, *block, enclosing, out);
            if let Some(h) = handler {
                if let Some(p) = param.as_ref().filter(|p| p.name().is_none()) {
                    p.names(enclosing);
                }
                collect_annex_b_stmt(ast, *h, enclosing, out);
                enclosing.truncate(mark);
            }
            if let Some(f) = finalizer {
                collect_annex_b_stmt(ast, *f, enclosing, out);
            }
        }
        Stmt::Switch(_, cases) => {
            let all: Vec<StmtId> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
            collect_annex_b_functions(ast, &all, enclosing, true, out);
        }
        _ => {}
    }
    enclosing.truncate(mark);
}
