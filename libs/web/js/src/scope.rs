//! Scope and closure resolution: where each name lives.
//!
//! Every function has a stack of block scopes holding its locals (stack
//! slots). A name not found in the running function is searched in the
//! enclosing ones and becomes an upvalue; a name found nowhere is a global.
//! Hoisting is prepared by the parser (`var` names) and by `lexical_decls`
//! (block-level `let`/`const`/`class`/`function`).

use crate::ast::{Ast, Stmt, StmtId, VarKind};
use crate::atom::Atom;
use crate::bytecode::UpvalueDesc;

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
}

impl FuncScope {
    fn find(&mut self, name: Atom) -> Option<&mut Local> {
        self.scopes
            .iter_mut()
            .rev()
            .filter(|s| !s.hidden)
            .flat_map(|s| s.locals.iter_mut().rev())
            .find(|l| l.name == name && l.kind != BindingKind::Temp)
    }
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
    eval_env_count: usize,
    /// The seeded env (of a direct eval's code) that is the caller's own
    /// eval variable environment.
    root_own_eval_env: Option<u16>,
}

impl ScopeChain {
    fn top(&mut self) -> &mut FuncScope {
        self.funcs.last_mut().expect("function scope")
    }

    pub fn push_func(&mut self) {
        self.funcs.push(FuncScope::default());
    }

    /// Leaves a function: its local slot count and upvalue descriptors.
    pub fn pop_func(&mut self) -> (u16, Vec<UpvalueDesc>) {
        let f = self.funcs.pop().expect("function scope");
        self.eval_env_count -= f.scopes.iter().filter(|s| s.dynamic_env.is_some()).count() + f.seeded_eval_envs;
        (f.max_slot, f.upvalues.into_iter().map(|u| u.desc).collect())
    }

    pub fn push_scope(&mut self, is_switch: bool) {
        let f = self.top();
        let first_slot = f.next_slot;
        f.scopes.push(Scope {
            locals: Vec::new(),
            dynamic_env: None,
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
        let scope = self.funcs.last()?.scopes.last()?;
        scope.locals.iter().find(|l| l.name == name && l.kind != BindingKind::Temp).copied()
    }

    /// Declares a local in the innermost scope. `None` when the function has
    /// run out of slots.
    pub fn declare(&mut self, name: Atom, kind: BindingKind) -> Option<u16> {
        let f = self.top();
        let slot = f.next_slot;
        f.next_slot = slot.checked_add(1)?;
        f.max_slot = f.max_slot.max(f.next_slot);
        let initialized = !kind.is_lexical();
        let scope = f.scopes.last_mut().expect("block scope");
        scope.locals.push(Local { name, slot, kind, captured: false, initialized });
        Some(slot)
    }

    /// Declares `name` at a slot already reserved below the scope's own
    /// (a parameter kept at its argument slot under a function-name scope).
    pub fn declare_at(&mut self, name: Atom, kind: BindingKind, slot: u16) {
        let initialized = !kind.is_lexical();
        let scope = self.top().scopes.last_mut().expect("block scope");
        scope.locals.push(Local { name, slot, kind, captured: false, initialized });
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
        let Some(f) = self.funcs.last() else { return false };
        let body = body_scope_depth.saturating_sub(1);
        f.scopes.iter().enumerate().skip(body).any(|(si, scope)| {
            !scope.hidden
                && scope.locals.iter().any(|l| {
                    l.name == name
                        && ((l.kind.is_lexical() && !scope.is_simple_catch) || (si > body && l.kind == BindingKind::Function))
                })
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
        let f = self.top();
        for scope in f.scopes.iter_mut().rev() {
            if let Some(l) = scope.locals.iter_mut().rev().find(|l| l.name == name) {
                if !scope.is_switch {
                    l.initialized = true;
                }
                return;
            }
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

    pub fn resolve(&mut self, name: Atom) -> Resolved {
        let top = self.funcs.len() - 1;
        let static_ref = self.resolve_static(name);
        if self.eval_env_count == 0 { return static_ref; }
        self.resolve_envs(name, top, static_ref)
    }

    pub fn resolve_static(&mut self, name: Atom) -> Resolved {
        let top = self.funcs.len() - 1;
        if let Some(l) = self.funcs[top].find(name) {
            Resolved::Local { slot: l.slot, kind: l.kind, check_tdz: l.kind.is_lexical() && !l.initialized }
        } else {
            match self.resolve_upvalue(top, name) {
                Some((index, kind)) => Resolved::Upvalue { index, kind },
                None => Resolved::Global,
            }
        }
    }

    fn resolve_envs(&mut self, name: Atom, top: usize, static_ref: Resolved) -> Resolved {
        let mut envs = Vec::new();
        let mut found = false;
        'outer: for fi in (0..=top).rev() {
            for si in (0..self.funcs[fi].scopes.len()).rev() {
                let scope = &self.funcs[fi].scopes[si];
                if scope.hidden { continue; }
                let binding = scope.locals.iter().rev().find(|l| l.kind != BindingKind::Temp && l.name == name);
                found = binding.is_some();
                if binding.is_some_and(|l| l.kind != BindingKind::FuncName) { break 'outer; }
                if let Some(env) = self.scope_env(fi, si, top) { envs.push(env); }
                if found { break 'outer; }
            }
        }
        if !found {
            let root = &self.funcs[0];
            let end = root.upvalues.iter().position(|u| u.key == UpvalueKey::Name(name))
                .map_or(root.seeded_eval_envs, |i| root.seeded_env_depths[i] as usize);
            for k in 0..end {
                let is_with = self.funcs[0].seeded_is_with[k];
                envs.push(DynamicEnv { desc: self.seed_env(k, top), is_with });
            }
        }
        if envs.is_empty() { return static_ref; }
        let fallback = match static_ref {
            Resolved::Local { slot, kind, .. } => VarFallback::Local { slot, kind },
            Resolved::Upvalue { index, kind } => VarFallback::Upvalue { index, kind },
            Resolved::Global => VarFallback::Global,
            Resolved::Dynamic(_) => unreachable!(),
        };
        Resolved::Dynamic(DynamicVar { name, envs, fallback })
    }

    /// Makes the innermost scope add the object in local `slot` to dynamic
    /// name lookups: an eval variable environment, or a `with` object.
    pub fn set_dynamic_env(&mut self, slot: u16, is_with: bool) {
        self.top().scopes.last_mut().expect("scope").dynamic_env = Some((slot, is_with));
        self.eval_env_count += 1;
    }

    pub fn seed_module(&mut self, bindings: &[(Atom, BindingKind)]) {
        let root = self.top();
        root.seeded_eval_envs = 0;
        root.seeded_is_with.clear();
        for (i, &(name, kind)) in bindings.iter().enumerate() {
            root.upvalues.push(UpvalueRef { key: UpvalueKey::Name(name), kind,
                desc: UpvalueDesc { is_local: false, index: i as u16 }, is_simple_catch: false });
            root.seeded_env_depths.push(0);
        }
    }

    /// Seeds a deferred compile's root (`lazy.rs`) with the upvalues its
    /// first compile resolved, at the same indices.
    pub fn seed_upvalues(&mut self, names: &[(Atom, BindingKind)], descs: &[UpvalueDesc]) {
        let root = self.top();
        for (&(name, kind), &desc) in names.iter().zip(descs) {
            root.upvalues.push(UpvalueRef { key: UpvalueKey::Name(name), kind, desc, is_simple_catch: false });
            root.seeded_env_depths.push(0);
        }
    }

    /// The innermost function's upvalue names and kinds, in index order;
    /// `None` when one is an environment rather than a name.
    pub fn upvalue_names(&self) -> Option<Vec<(Atom, BindingKind)>> {
        let f = self.funcs.last()?;
        f.upvalues.iter().map(|u| match u.key { UpvalueKey::Name(n) => Some((n, u.kind)), _ => None }).collect()
    }

    /// Resolves `name` as a free name of the innermost function, the way a
    /// reference to it in the function's own code first does.
    pub fn replay_capture(&mut self, name: Atom) -> Option<(u16, BindingKind)> {
        let top = self.funcs.len().checked_sub(1)?;
        self.resolve_upvalue(top, name)
    }

    /// Some scope in scope binds names dynamically (`with`, eval).
    pub fn has_dynamic_envs(&self) -> bool {
        self.eval_env_count != 0
    }

    pub fn seed_eval(&mut self, site: &DirectEvalSite) {
        self.root_own_eval_env = site.own_eval_env_index;
        self.eval_env_count += site.envs.len();
        let root = self.top();
        root.seeded_eval_envs = site.envs.len();
        for (k, env) in site.envs.iter().enumerate() {
            root.upvalues.push(UpvalueRef { key: UpvalueKey::SeededEvalEnv(k), kind: BindingKind::Temp, desc: env.desc, is_simple_catch: false });
            root.seeded_env_depths.push(0);
            root.seeded_is_with.push(env.is_with);
        }
        for b in &site.bindings {
            root.upvalues.push(UpvalueRef { key: UpvalueKey::Name(b.name), kind: b.kind,
                desc: UpvalueDesc { is_local: b.is_local, index: b.index }, is_simple_catch: b.is_simple_catch });
            root.seeded_env_depths.push(b.env_depth);
        }
    }

    fn thread_env(&mut self, key: UpvalueKey, owner: usize, top: usize, mut desc: UpvalueDesc) -> UpvalueDesc {
        for fi in owner + 1..=top {
            let ups = &mut self.funcs[fi].upvalues;
            let index = match ups.iter().position(|u| u.key == key) {
                Some(i) => i,
                None => {
                    let i = ups.len();
                    ups.push(UpvalueRef { key, kind: BindingKind::Temp, desc, is_simple_catch: false });
                    i
                }
            };
            desc = UpvalueDesc { is_local: false, index: index as u16 };
        }
        desc
    }

    fn mark_captured(&mut self, owner: usize, si: usize, slot: u16) {
        let scope = &mut self.funcs[owner].scopes[si];
        scope.locals.iter_mut().find(|l| l.slot == slot).expect("captured slot").captured = true;
    }

    fn scope_env(&mut self, owner: usize, si: usize, top: usize) -> Option<DynamicEnv> {
        let (index, is_with) = self.funcs[owner].scopes[si].dynamic_env?;
        if owner < top { self.mark_captured(owner, si, index); }
        let desc = self.thread_env(UpvalueKey::ScopeEvalEnv(owner, si), owner, top, UpvalueDesc { is_local: true, index });
        Some(DynamicEnv { desc, is_with })
    }

    fn seed_env(&mut self, k: usize, top: usize) -> UpvalueDesc {
        self.thread_env(UpvalueKey::SeededEvalEnv(k), 0, top, UpvalueDesc { is_local: false, index: k as u16 })
    }

    pub fn snapshot_eval_bindings(&mut self, in_function: bool, allow_super_call: bool) -> DirectEvalSite {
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
                        if let Some(env) = self.scope_env(fi, si, top) {
                            if fi == top { self.mark_captured(fi, si, env.desc.index); }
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
                            self.funcs[fi].scopes[si].locals[li].captured = true;
                            l.slot
                        } else { self.resolve_upvalue(top, l.name).expect("visible binding").0 };
                        bindings.push(EvalBinding { name: l.name, kind: l.kind, is_local: fi == top, index, env_depth: envs.len() as u16, is_simple_catch });
                    }
                }
            }
        }
        let inner_depth = envs.len() as u16;
        if top == 0 && own_eval_env_index.is_none() {
            own_eval_env_index = self.root_own_eval_env.map(|k| inner_depth + k);
        }
        for k in 0..self.funcs[0].seeded_eval_envs {
            let is_with = self.funcs[0].seeded_is_with[k];
            envs.push(DynamicEnv { desc: self.seed_env(k, top), is_with });
        }
        for i in 0..self.funcs[0].seeded_env_depths.len() {
            let UpvalueKey::Name(name) = self.funcs[0].upvalues[i].key else { continue };
            if name == Atom::ACTIVE_CTOR && !allow_super_call { continue; }
            if seen.insert(name) {
                let is_simple_catch = top == 0 && self.funcs[0].upvalues[i].is_simple_catch;
                let (index, kind) = self.resolve_upvalue(top, name).unwrap();
                bindings.push(EvalBinding { name, kind, index, is_local: false, env_depth: inner_depth + self.funcs[0].seeded_env_depths[i], is_simple_catch });
            }
        }
        DirectEvalSite { module_id: None, class_initializer: false, envs, bindings, in_function, allow_super_call,
            has_own_eval_env: own_eval_env_index.is_some(), own_eval_env_index }
    }

    /// Finds `name` in the functions enclosing `fi`, threading an upvalue
    /// through every function in between.
    fn resolve_upvalue(&mut self, fi: usize, name: Atom) -> Option<(u16, BindingKind)> {
        if let Some(i) = self.funcs[fi].upvalues.iter().position(|u| u.key == UpvalueKey::Name(name)) {
            return Some((i as u16, self.funcs[fi].upvalues[i].kind));
        }
        if fi == 0 { return None; }
        let (desc, kind) = match self.funcs[fi - 1].find(name) {
            Some(l) => {
                l.captured = true;
                (UpvalueDesc { is_local: true, index: l.slot }, l.kind)
            }
            None => {
                let (index, kind) = self.resolve_upvalue(fi - 1, name)?;
                (UpvalueDesc { is_local: false, index }, kind)
            }
        };
        let ups = &mut self.funcs[fi].upvalues;
        let index = u16::try_from(ups.len()).ok()?;
        ups.push(UpvalueRef { key: UpvalueKey::Name(name), kind, desc, is_simple_catch: false });
        Some((index, kind))
    }
}

/// The names a statement list declares in its own block scope: `let`,
/// `const`, `class` and function declarations, in source order.
pub fn lexical_decls(ast: &Ast, stmts: &[StmtId]) -> Vec<(Atom, BindingKind)> {
    let mut out = Vec::new();
    for &s in stmts {
        match ast.stmt(s) {
            Stmt::VarDecl(k, decls) if *k != VarKind::Var => {
                let kind = if *k == VarKind::Let {BindingKind::Let} else {BindingKind::Const};
                for (p,_) in decls {
                    let mut names=Vec::new(); p.names(&mut names);
                    out.extend(names.into_iter().map(|n|(n,kind)));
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
pub fn declared_function(ast: &Ast, mut s: StmtId) -> Option<crate::ast::FuncNodeId> {
    loop {
        match ast.stmt(s) {
            Stmt::Labeled(_, body) => s = *body,
            Stmt::FuncDecl(f) => return Some(*f),
            _ => return None,
        }
    }
}
